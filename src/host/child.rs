//! Asynchronous child processes for `node:child_process` (`spawn`, and
//! `exec` / `execFile` over it) — ROADMAP §4.5.
//!
//! A child's output is read on threads of its own and delivered into the
//! event loop through a source ([`super::timers::open_source`]) as it
//! arrives: chunks of stdout / stderr, their ends, and the exit status. Its
//! stdin is fed by a writer thread from a queue the loop thread fills. The
//! JavaScript `ChildProcess` (in `js/child_process.js`) turns these into
//! streams and `exit` / `close` events.
//!
//! A pipe's reader thread reads one chunk at a time and then waits for a
//! **credit** from the loop thread, which the JavaScript side grants while
//! the stream wants more data (its buffer is under the high-water mark): a
//! paused, full stream stops the reads, the pipe fills, and the child blocks
//! in its write — as in Node.
//!
//! `fork`'s **IPC channel** is a local socket rather than an inherited file
//! descriptor (std cannot map an extra fd into a child without `unsafe`): a
//! Unix-domain socket in the temporary directory on Unix, a loopback TCP
//! socket elsewhere. The parent listens, passes the address and a random
//! token in the `KATAAN_IPC` environment variable, and accepts the one
//! connection that presents the token. Messages are newline-delimited JSON,
//! as Node's `'json'` serialization frames them. Only a kataan child
//! understands the channel (a `node` child would look for `NODE_CHANNEL_FD`).
//!
//! **No sandbox**: like Node without `--permission`, any program may run.

use super::node::make_buffer;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp, Serialized};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

/// What the child's threads report.
enum ChildEvent {
    /// A chunk of fd 1 or 2.
    Data(u8, Vec<u8>),
    /// fd 1 or 2 reached its end.
    End(u8),
    /// The exit code, or the terminating signal.
    Exit(Option<i32>, Option<String>),
    /// One IPC message (a line of JSON).
    Message(String),
    /// The IPC channel closed.
    Disconnect,
}

std::thread_local! {
    /// The stdin queues of the running children, by source id.
    static STDIN: RefCell<HashMap<u64, Sender<Vec<u8>>>> = RefCell::new(HashMap::new());
    /// The read credits of the children's stdout / stderr readers, by
    /// (source id, fd).
    static CREDITS: RefCell<HashMap<(u64, u8), Sender<()>>> = RefCell::new(HashMap::new());
    /// The open IPC channels' outgoing sides, by source id (a forked
    /// child's, in the parent; the channel to the parent, in a child).
    static IPC: RefCell<HashMap<u64, IpcOut>> = RefCell::new(HashMap::new());
}

/// The outgoing side of an IPC channel.
enum IpcOut {
    /// A forked child's, in the parent: a queue its writer thread drains
    /// (messages sent before the child connected wait there).
    Queue(Sender<Vec<u8>>),
    /// The channel to the parent, in a child: written at once, so a message
    /// sent just before the program ends is not lost with the process.
    Direct(IpcStream),
}

/// Whether this process already claimed the channel to its parent (only
/// the first interpreter does: not a worker thread's).
static IPC_CLAIMED: AtomicBool = AtomicBool::new(false);

/// The process is exiting: closes this child's channel to its parent
/// gracefully. A socket closed with unread incoming data is reset, and a
/// reset can make the parent drop what it has not read yet — the messages
/// this child sent just before exiting (a TCP channel on Windows lost a
/// worker's `'online'` that way). So the write side is half-closed (a FIN
/// after the data), then what the parent sent is read and dropped until its
/// end or a short deadline, before the process closes the socket.
pub(super) fn close_parent_channel_for_exit() {
    let streams: Vec<IpcStream> = IPC.with(|m| {
        let mut m = m.borrow_mut();
        let ids: Vec<u64> = m
            .iter()
            .filter(|(_, o)| matches!(o, IpcOut::Direct(_)))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| match m.remove(&id) {
                Some(IpcOut::Direct(s)) => Some(s),
                _ => None,
            })
            .collect()
    });
    for mut s in streams {
        s.shutdown_write();
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        s.set_read_timeout(Duration::from_millis(20));
        let mut buf = [0u8; 4096];
        while std::time::Instant::now() < deadline {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
    }
}

/// Set (to `advanced`) in a forked child whose channel uses the structured
/// clone (`serialization: 'advanced'`) instead of JSON.
const IPC_SERIALIZATION_ENV: &str = "KATAAN_IPC_SERIALIZATION";

// ------------------------------------------------------------ IPC sockets

/// One end of an IPC channel.
enum IpcStream {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    Tcp(std::net::TcpStream),
}

impl IpcStream {
    fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }

    fn shutdown(&self) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            Self::Tcp(s) => {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Half-closes the channel for writing: a FIN follows what was
    /// written.
    fn shutdown_write(&self) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            Self::Tcp(s) => {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
        }
    }

    fn set_read_timeout(&self, t: Duration) {
        self.set_read_timeout_opt(Some(t));
    }

    /// Sets (`Some`) or clears (`None`) the read timeout.
    fn set_read_timeout_opt(&self, t: Option<Duration>) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_read_timeout(t);
            }
            Self::Tcp(s) => {
                let _ = s.set_read_timeout(t);
            }
        }
    }

    fn set_blocking(&self) {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => {
                let _ = s.set_nonblocking(false);
            }
            Self::Tcp(s) => {
                let _ = s.set_nonblocking(false);
                let _ = s.set_nodelay(true);
            }
        }
    }

    /// Connects to the address `KATAAN_IPC` names (`unix:PATH` /
    /// `tcp:HOST:PORT`).
    fn connect(addr: &str) -> std::io::Result<Self> {
        if let Some(a) = addr.strip_prefix("tcp:") {
            return std::net::TcpStream::connect(a).map(Self::Tcp);
        }
        #[cfg(unix)]
        if let Some(p) = addr.strip_prefix("unix:") {
            return std::os::unix::net::UnixStream::connect(p).map(Self::Unix);
        }
        Err(std::io::Error::other("bad IPC address"))
    }
}

impl Read for IpcStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for IpcStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

/// The listening side, in the parent.
enum IpcListener {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener, std::path::PathBuf),
    Tcp(std::net::TcpListener),
}

impl IpcListener {
    /// Listens on a fresh local address; returns it with its `KATAAN_IPC`
    /// spelling.
    fn bind() -> std::io::Result<(Self, String)> {
        #[cfg(unix)]
        {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let name = alloc::format!(
                "kataan-ipc-{}-{}-{:x}.sock",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
                random_u64() & 0xffff_ffff
            );
            let path = std::env::temp_dir().join(name);
            // (A socket path longer than sockaddr_un allows falls back to TCP.)
            if let Ok(l) = std::os::unix::net::UnixListener::bind(&path) {
                l.set_nonblocking(true)?;
                let addr = alloc::format!("unix:{}", path.display());
                return Ok((Self::Unix(l, path), addr));
            }
        }
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        l.set_nonblocking(true)?;
        let addr = alloc::format!("tcp:{}", l.local_addr()?);
        Ok((Self::Tcp(l), addr))
    }

    fn accept(&self) -> std::io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(l, _) => l.accept().map(|(s, _)| IpcStream::Unix(s)),
            Self::Tcp(l) => l.accept().map(|(s, _)| IpcStream::Tcp(s)),
        }
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Self::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 64 random bits from the standard library's per-process hash keys (an
/// IPC token: it only has to be unguessable by other local programs).
fn random_u64() -> u64 {
    use core::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    h.finish()
}

/// Reads newline-delimited messages from `stream` into `s` until the
/// channel closes, then reports the disconnect.
fn ipc_reader(stream: IpcStream, s: &super::timers::LoopSender) {
    let mut r = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                let text = String::from_utf8_lossy(&line).into_owned();
                if !s.send(Box::new(ChildEvent::Message(text))) {
                    return;
                }
            }
        }
    }
    s.send(Box::new(ChildEvent::Disconnect));
}

/// Writes the queued messages to `stream` until the queue's sender is
/// dropped (`disconnect()`), then shuts the channel down.
fn ipc_writer(mut stream: IpcStream, rx: &Receiver<Vec<u8>>) {
    for msg in rx {
        if stream.write_all(&msg).is_err() {
            break;
        }
    }
    stream.shutdown();
}

/// How long a connection to a forked child's IPC listener may take to present
/// its token before it is dropped.
const IPC_TOKEN_TIMEOUT: Duration = Duration::from_secs(5);

/// The parent's side of a forked child's channel: waits (polling, so a
/// child that never connects cannot leak the thread past its exit) for the
/// connection that presents `token`, then reads and writes it.
fn ipc_serve(
    listener: IpcListener,
    token: String,
    gone: &Arc<AtomicBool>,
    s: super::timers::LoopSender,
    rx: &Receiver<Vec<u8>>,
) {
    let stream = loop {
        // (`gone` is checked only once no connection is pending: a child
        // that connects, sends and exits within one poll interval still has
        // its messages read.)
        let exited = gone.load(Ordering::Acquire);
        match listener.accept() {
            Ok(st) => {
                st.set_blocking();
                let Ok(mut reader) = st.try_clone() else {
                    continue;
                };
                // The first line is the token. Any local program can connect
                // (notably on the loopback-TCP fallback), so the token must
                // arrive within a deadline: a client that connects and stays
                // silent is dropped, and the loop goes back to accepting the
                // real child, instead of blocking this thread forever.
                let deadline = std::time::Instant::now() + IPC_TOKEN_TIMEOUT;
                let mut got = Vec::new();
                let mut byte = [0u8; 1];
                while got.len() <= token.len() {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    st.set_read_timeout(left);
                    match reader.read(&mut byte) {
                        Ok(1) if byte[0] != b'\n' => got.push(byte[0]),
                        _ => break,
                    }
                }
                if got == token.as_bytes() {
                    // The channel itself blocks without a timeout.
                    st.set_read_timeout_opt(None);
                    break st;
                }
                st.shutdown();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if exited {
                    s.send(Box::new(ChildEvent::Disconnect));
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                s.send(Box::new(ChildEvent::Disconnect));
                return;
            }
        }
    };
    drop(listener);
    let Ok(read_half) = stream.try_clone() else {
        s.send(Box::new(ChildEvent::Disconnect));
        return;
    };
    std::thread::spawn(move || ipc_reader(read_half, &s));
    ipc_writer(stream, rx);
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// `spawnAsync(file, args, { cwd, env, stdio }, onEvent)` — starts a child
/// and returns `{ pid, id }` (`id` names it for `childWrite` / `childEnd` /
/// `refSource`), or `{ error }` when it could not start. `onEvent` is called
/// on the loop thread as `("data", fd, buffer)`, `("end", fd)` and
/// `("exit", code, signal)`.
fn spawn_async(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    super::permission::check(cx, super::permission::Scope::ChildProcess)?;
    let file = cx.to_string(arg(args, 0))?;
    let list = arg(args, 1);
    let opts = arg(args, 2);
    let on_event = arg(args, 3);
    let mut cmd = Command::new(&file);
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        cmd.arg(cx.to_string(v)?);
    }
    let get = |cx: &mut Ctx<'_>, k: &str| -> NanBox {
        if cx.is_object(opts) {
            cx.get(opts, k).unwrap_or(NanBox::undefined())
        } else {
            NanBox::undefined()
        }
    };
    let cwd = get(cx, "cwd");
    if !cwd.is_undefined() && !cwd.is_null() {
        cmd.current_dir(cx.to_string(cwd)?);
    }
    // The channel to our own parent is not a grandchild's.
    cmd.env_remove(super::IPC_ENV);
    cmd.env_remove(IPC_SERIALIZATION_ENV);
    let env = get(cx, "env");
    if cx.is_array(env) {
        cmd.env_clear();
        for i in 0..cx.array_len(env).unwrap_or(0) {
            let pair = cx.array_get(env, i);
            let k = cx.array_get(pair, 0);
            let v = cx.array_get(pair, 1);
            let (k, v) = (cx.to_string(k)?, cx.to_string(v)?);
            cmd.env(k, v);
        }
    }
    let stdio = get(cx, "stdio");
    let mut modes = [
        String::from("pipe"),
        String::from("pipe"),
        String::from("pipe"),
    ];
    for (i, m) in modes.iter_mut().enumerate() {
        let v = cx.array_get(stdio, i);
        if !v.is_undefined() && !v.is_null() {
            *m = cx.to_string(v)?;
        }
    }
    let pick = |m: &str| match m {
        "inherit" => Stdio::inherit(),
        "ignore" => Stdio::null(),
        _ => Stdio::piped(),
    };
    cmd.stdin(pick(&modes[0]));
    cmd.stdout(pick(&modes[1]));
    cmd.stderr(pick(&modes[2]));
    if modes.iter().any(|m| m == "inherit") {
        // The child writes to the real stdio: what the program printed so
        // far goes first.
        let out = cx.take_output();
        super::stdio::write_stdout(out.as_bytes());
        super::stdio::flush();
    }
    // `fork`: listen for the child's IPC connection.
    let ipc = get(cx, "ipc");
    let ipc = if cx.to_boolean(ipc) {
        match IpcListener::bind() {
            Ok((listener, addr)) => {
                let token = alloc::format!("{:016x}{:016x}", random_u64(), random_u64());
                cmd.env(super::IPC_ENV, alloc::format!("{token}@{addr}"));
                let advanced = get(cx, "ipcSerialization");
                if cx.to_string(advanced).is_ok_and(|m| m == "advanced") {
                    cmd.env(IPC_SERIALIZATION_ENV, "advanced");
                }
                Some((listener, token))
            }
            Err(e) => return Err(super::fs::spawn_error(cx, &e, &file)),
        }
    } else {
        None
    };
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let res = cx.new_object();
            let err = super::fs::spawn_error(cx, &e, &file);
            cx.set(res, "error", err);
            return Ok(res);
        }
    };
    let pid = child.id();
    let cb = cx.persist(on_event);
    let sender = super::timers::open_source_job_as(cx, "PROCESSWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(ev) = b.downcast::<ChildEvent>() else {
                return Ok(None);
            };
            let f = cx.persistent(cb);
            let call_args = match *ev {
                ChildEvent::Data(fd, bytes) => {
                    let kind = cx.string("data");
                    let buf = make_buffer(cx, bytes)?;
                    alloc::vec![kind, NanBox::number(f64::from(fd)), buf]
                }
                ChildEvent::End(fd) => {
                    let kind = cx.string("end");
                    alloc::vec![kind, NanBox::number(f64::from(fd))]
                }
                ChildEvent::Exit(code, signal) => {
                    let kind = cx.string("exit");
                    let code = code.map_or(NanBox::null(), |c| NanBox::number(f64::from(c)));
                    let sig = match signal {
                        Some(s) => cx.string(&s),
                        None => NanBox::null(),
                    };
                    alloc::vec![kind, code, sig]
                }
                ChildEvent::Message(text) => {
                    let kind = cx.string("message");
                    alloc::vec![kind, cx.string(&text)]
                }
                ChildEvent::Disconnect => alloc::vec![cx.string("disconnect")],
            };
            Ok(Some(super::timers::JobCall::new(f, call_args)))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(None)
        }
    });
    let id = sender.id();

    // stdout / stderr readers, each paced by its credits.
    fn pump(
        mut r: impl Read + Send + 'static,
        fd: u8,
        s: super::timers::LoopSender,
        credit: Receiver<()>,
    ) {
        std::thread::spawn(move || {
            let mut buf = alloc::vec![0u8; 65536];
            let mut paced = true;
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !s.send(Box::new(ChildEvent::Data(fd, buf[..n].to_vec()))) {
                            return;
                        }
                        // Wait until the stream wants more (a dropped credit
                        // sender: unpaced from now on).
                        if paced && credit.recv().is_err() {
                            paced = false;
                        }
                    }
                }
            }
            s.send(Box::new(ChildEvent::End(fd)));
        });
    }
    let pipe = |r: Option<Box<dyn Read + Send>>, fd: u8| {
        if let Some(r) = r {
            let (tx, rx) = mpsc::channel::<()>();
            CREDITS.with(|m| m.borrow_mut().insert((id, fd), tx));
            pump(r, fd, sender.clone(), rx);
        }
    };
    pipe(
        child
            .stdout
            .take()
            .map(|o| Box::new(o) as Box<dyn Read + Send>),
        1,
    );
    pipe(
        child
            .stderr
            .take()
            .map(|o| Box::new(o) as Box<dyn Read + Send>),
        2,
    );
    // The IPC channel.
    let gone = Arc::new(AtomicBool::new(false));
    if let Some((listener, token)) = ipc {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        IPC.with(|m| m.borrow_mut().insert(id, IpcOut::Queue(tx)));
        let (s, gone) = (sender.clone(), gone.clone());
        std::thread::spawn(move || ipc_serve(listener, token, &gone, s, &rx));
    }
    // stdin writer.
    if let Some(mut sin) = child.stdin.take() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        STDIN.with(|m| m.borrow_mut().insert(id, tx));
        std::thread::spawn(move || {
            for chunk in rx {
                if sin.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
    }
    // The waiter.
    std::thread::spawn(move || {
        let status = child.wait();
        let (code, signal) = match status {
            Ok(st) => {
                #[cfg(unix)]
                let sig = {
                    use std::os::unix::process::ExitStatusExt;
                    st.signal().map(super::fs::signal_name)
                };
                #[cfg(not(unix))]
                let sig: Option<String> = None;
                (st.code(), sig)
            }
            Err(_) => (None, None),
        };
        gone.store(true, Ordering::Release);
        sender.send(Box::new(ChildEvent::Exit(code, signal)));
    });

    let res = cx.new_object();
    cx.set(res, "pid", NanBox::number(f64::from(pid)));
    cx.set(res, "id", NanBox::number(id as f64));
    Ok(res)
}

/// `childWrite(id, data)` — queues bytes for the child's stdin; `false` when
/// its stdin is closed.
fn child_write(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    let v = arg(args, 1);
    let data = if cx.type_of(v) == "string" {
        cx.to_string(v)?.into_bytes()
    } else {
        super::node::read_bytes(cx, v)
    };
    let ok = STDIN.with(|m| m.borrow().get(&id).is_some_and(|tx| tx.send(data).is_ok()));
    Ok(NanBox::boolean(ok))
}

/// `childEnd(id)` — closes the child's stdin once what is queued is written.
fn child_end(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    STDIN.with(|m| m.borrow_mut().remove(&id));
    Ok(NanBox::undefined())
}

/// `childFlow(id, fd, more)` — `more`: let the reader of the child's `fd`
/// read its next chunk; otherwise stop pacing it (its stream is gone:
/// drain the pipe so the child never blocks on it).
fn child_flow(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    let fd = cx.to_number(arg(args, 1))? as u8;
    let more = cx.to_boolean(arg(args, 2));
    CREDITS.with(|m| {
        let mut m = m.borrow_mut();
        if more {
            if let Some(tx) = m.get(&(id, fd))
                && tx.send(()).is_err()
            {
                m.remove(&(id, fd));
            }
        } else {
            m.remove(&(id, fd));
        }
    });
    Ok(NanBox::undefined())
}

/// `ipcSend(id, text)` — queues one message (a line of JSON) on IPC
/// channel `id`; `false` once it is closed.
fn ipc_send(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    let mut line = cx.to_string(arg(args, 1))?.into_bytes();
    line.push(b'\n');
    let ok = IPC.with(|m| match m.borrow_mut().get_mut(&id) {
        Some(IpcOut::Queue(tx)) => tx.send(line).is_ok(),
        Some(IpcOut::Direct(stream)) => stream.write_all(&line).is_ok(),
        None => false,
    });
    Ok(NanBox::boolean(ok))
}

/// `ipcPack(value)` — `value` in `fork`'s `'advanced'` serialization: the
/// engine's structured clone in its byte form, base64 on one line.
fn ipc_pack(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let s = cx.serialize(arg(args, 0), NanBox::undefined())?;
    let Some(bytes) = s.to_bytes() else {
        let g = cx.global();
        let ctor = cx.get(g, "DOMException")?;
        let m = cx.string("A SharedArrayBuffer could not be serialized for another process.");
        let n = cx.string("DataCloneError");
        return Err(cx.construct(ctor, &[m, n])?);
    };
    let text = super::web::b64_encode(&bytes);
    Ok(cx.string(&text))
}

/// `ipcUnpack(text)` — the value an `'advanced'` message line carries
/// (`undefined` when the line is malformed).
fn ipc_unpack(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let text = cx.to_string(arg(args, 0))?;
    let Some(s) = super::support::b64_decode(text.trim()).and_then(|b| Serialized::from_bytes(&b))
    else {
        return Ok(NanBox::undefined());
    };
    cx.deserialize(s)
}

/// `ipcClose(id)` — `disconnect()`: closes IPC channel `id` once what is
/// queued is written.
fn ipc_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    if let Some(IpcOut::Direct(stream)) = IPC.with(|m| m.borrow_mut().remove(&id)) {
        stream.shutdown();
    }
    Ok(NanBox::undefined())
}

/// `ipcOpen(onEvent)` — in a child `fork` started, connects to the parent's
/// channel and returns its id (a source, unref'd: the caller refs it while
/// `process` has `message` listeners), or `null` without one. `onEvent`
/// gets `("message", text)` and `("disconnect")`.
fn ipc_open(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let Ok(spec) = std::env::var(super::IPC_ENV) else {
        return Ok(NanBox::null());
    };
    if IPC_CLAIMED.swap(true, Ordering::AcqRel) {
        return Ok(NanBox::null());
    }
    let Some((token, addr)) = spec.split_once('@') else {
        return Ok(NanBox::null());
    };
    let Ok(mut stream) = IpcStream::connect(addr) else {
        return Ok(NanBox::null());
    };
    if stream
        .write_all(alloc::format!("{token}\n").as_bytes())
        .is_err()
    {
        return Ok(NanBox::null());
    }
    let Ok(read_half) = stream.try_clone() else {
        return Ok(NanBox::null());
    };
    let cb = cx.persist(arg(args, 0));
    let sender = super::timers::open_source_job_as(cx, "PIPEWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(ev) = b.downcast::<ChildEvent>() else {
                return Ok(None);
            };
            let f = cx.persistent(cb);
            let call_args = match *ev {
                ChildEvent::Message(text) => alloc::vec![cx.string("message"), cx.string(&text)],
                ChildEvent::Disconnect => alloc::vec![cx.string("disconnect")],
                _ => return Ok(None),
            };
            Ok(Some(super::timers::JobCall::new(f, call_args)))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(None)
        }
    });
    let id = sender.id();
    super::timers::set_source_ref(id, false);
    IPC.with(|m| m.borrow_mut().insert(id, IpcOut::Direct(stream)));
    std::thread::spawn(move || ipc_reader(read_half, &sender));
    Ok(NanBox::number(id as f64))
}

/// `execPath()` — the running executable's absolute path.
fn exec_path(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = std::env::current_exe()
        .map(|p| super::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| String::from("kataan"));
    Ok(cx.string(&p))
}

/// `childKill(pid, signal)` — sends `signal` (a name such as `"SIGTERM"`, or
/// a number) to process `pid`; returns `0`, or `[errno, code]` when it could
/// not be sent (an unknown name is `EINVAL`).
fn child_kill(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let pid = cx.to_number(arg(args, 0))?;
    let sig = arg(args, 1);
    let num = if sig.is_undefined() || sig.is_null() {
        super::signals::number("SIGTERM")
    } else if sig.is_number() {
        let n = cx.to_number(sig)?;
        (n.fract() == 0.0 && (0.0..=f64::from(i32::MAX)).contains(&n)).then_some(n as i32)
    } else {
        let s = cx.to_string(sig)?;
        super::signals::number(&s)
    };
    let res = match num {
        Some(num) if pid >= 1.0 && pid.fract() == 0.0 && pid <= f64::from(i32::MAX) => {
            child_signal(pid as i32, num)
        }
        _ => Err((if cfg!(windows) { -4071 } else { -22 }, "EINVAL")),
    };
    Ok(match res {
        Ok(()) => NanBox::number(0.0),
        Err((errno, code)) => {
            let c = cx.string(code);
            cx.new_array(alloc::vec![NanBox::number(f64::from(errno)), c])
        }
    })
}

/// Sends signal `num` to child `pid`: `kill(2)` on Unix.
#[cfg(not(windows))]
fn child_signal(pid: i32, num: i32) -> Result<(), (i32, &'static str)> {
    super::signals::kill(pid, num)
}

/// Windows has no signals: signal 0 checks the child exists, and any other
/// ends it with its process tree (`taskkill`).
#[cfg(windows)]
fn child_signal(pid: i32, num: i32) -> Result<(), (i32, &'static str)> {
    if num == 0 {
        return super::signals::kill(pid, 0);
    }
    let ok = Command::new("taskkill")
        .args(["/PID", &alloc::format!("{pid}"), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err((-4040, "ESRCH")) }
}

/// Adds the asynchronous child-process primitives to the host object `h`.
pub(super) fn install(interp: &mut Interp, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 11] = [
        ("spawnAsync", 4, spawn_async),
        ("childWrite", 2, child_write),
        ("childEnd", 1, child_end),
        ("childKill", 2, child_kill),
        ("childFlow", 3, child_flow),
        ("ipcSend", 2, ipc_send),
        ("ipcClose", 1, ipc_close),
        ("ipcPack", 1, ipc_pack),
        ("ipcUnpack", 1, ipc_unpack),
        ("ipcOpen", 1, ipc_open),
        ("execPath", 0, exec_path),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}
