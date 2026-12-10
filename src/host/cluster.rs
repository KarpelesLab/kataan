//! The connection hand-off of `node:cluster` (ROADMAP §4.5).
//!
//! Node's primary accepts a shared server's connections and passes each
//! socket's descriptor to a worker over the IPC channel. std has no
//! descriptor passing (`SCM_RIGHTS` / `WSADuplicateSocket`) and no
//! `SO_REUSEPORT` without OS bindings, so Kataan's primary **proxies**
//! instead:
//!
//! - a worker's `server.listen(port)` binds a private listener on
//!   `127.0.0.1:0` ([`cluster_worker_listen`]) and asks the primary for the
//!   shared `port`; the primary binds that once (a plain `netListen`) and
//!   adds the worker to the port's round-robin list;
//! - for each connection the primary accepts, it connects to the next
//!   worker's private port, sends a one-line preamble naming the client's
//!   and the server's real addresses (and the worker's secret token), then
//!   splices bytes both ways on two threads ([`cluster_forward`]);
//! - the worker's listener checks the token, reads the preamble and hands
//!   the connection to the worker's `Server` as though accepted on the
//!   shared port from the real client (`remoteAddress` / `localPort` are
//!   the client's and the shared port's).
//!
//! Every byte crosses the primary once more than in Node, and socket
//! options a worker sets (`setNoDelay`, half-close timing) apply to its
//! leg of the proxy, not the client's socket.

use super::net::{arg, id_arg, register_tcp_server, stash_accepted_tcp, take_accepted_tcp};
use super::timers::SourceEvent;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const STACK: usize = 128 * 1024;
/// How long a worker waits for a connection's preamble.
const PREAMBLE_WAIT: Duration = Duration::from_secs(5);
const PREAMBLE_MAX: usize = 256;

/// A connection a worker's private listener took, preamble read.
struct Incoming {
    stream: TcpStream,
    local: SocketAddr,
    remote: SocketAddr,
}

fn spawn(f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(f)
        .map(|_| ())
}

/// A fresh secret (the per-listener token the primary's preamble carries).
fn token() -> String {
    use core::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        out.push_str(&alloc::format!("{:016x}", h.finish()));
    }
    out
}

/// Reads the preamble `KCL1 <token> <remote ip> <remote port> <local ip>
/// <local port>\n` off `s`; `None` when it is missing or the token is not
/// `want`.
fn read_preamble(s: &mut TcpStream, want: &str) -> Option<(SocketAddr, SocketAddr)> {
    let _ = s.set_read_timeout(Some(PREAMBLE_WAIT));
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) if line.len() < PREAMBLE_MAX => line.push(b[0]),
            _ => return None,
        }
    }
    let _ = s.set_read_timeout(None);
    let text = core::str::from_utf8(&line).ok()?;
    let parts: Vec<&str> = text.split(' ').collect();
    if parts.len() != 6 || parts[0] != "KCL1" || parts[1] != want {
        return None;
    }
    let addr = |ip: &str, port: &str| -> Option<SocketAddr> {
        Some(SocketAddr::new(ip.parse().ok()?, port.parse().ok()?))
    };
    Some((addr(parts[2], parts[3])?, addr(parts[4], parts[5])?))
}

/// `{ address, family, port }` of `a`.
fn addr_value(cx: &mut Ctx<'_>, a: &SocketAddr) -> NanBox {
    let o = cx.new_object();
    let ip = cx.string(&a.ip().to_string());
    cx.set(o, "address", ip);
    let f = cx.string(if a.is_ipv4() { "IPv4" } else { "IPv6" });
    cx.set(o, "family", f);
    cx.set(o, "port", NanBox::number(f64::from(a.port())));
    o
}

/// `clusterWorkerListen(onEvent)` — a worker's private listener on
/// `127.0.0.1:0`; returns `{ id, port, token }` or `{ error }`. `onEvent`
/// gets `("connection", acceptId, local, remote)` (as `netListen`'s does)
/// and, once stopped (`netServerClose(id)`), `("close")`.
fn cluster_worker_listen(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let res = cx.new_object();
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) {
        Ok(l) => l,
        Err(e) => {
            let msg = cx.string(&e.to_string());
            cx.set(res, "error", msg);
            return Ok(res);
        }
    };
    let Ok(local) = listener.local_addr() else {
        let msg = cx.string("no local address");
        cx.set(res, "error", msg);
        return Ok(res);
    };
    let secret = token();
    let slot = cx.persist(arg(args, 0));
    let ev = super::timers::open_source_job(move |cx, e| {
        let f = cx.persistent(slot);
        let call = match e {
            SourceEvent::Data(b) => {
                let Ok(inc) = b.downcast::<Incoming>() else {
                    return Ok(None);
                };
                let Incoming {
                    stream,
                    local,
                    remote,
                } = *inc;
                let aid = stash_accepted_tcp(stream, local, remote);
                let k = cx.string("connection");
                let l = addr_value(cx, &local);
                let r = addr_value(cx, &remote);
                alloc::vec![k, NanBox::number(aid as f64), l, r]
            }
            SourceEvent::Closed => {
                cx.release_persistent(slot);
                alloc::vec![cx.string("close")]
            }
        };
        // (Called by the loop, as a job that may collect.)
        Ok(Some(super::timers::JobCall::new(f, call)))
    });
    let id = ev.id();
    let closed = Arc::new(AtomicBool::new(false));
    register_tcp_server(id, closed.clone(), local);
    let want = secret.clone();
    let started = spawn(move || {
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    let (ev, want) = (ev.clone(), want.clone());
                    // (A thread per preamble: a stalled peer holds up
                    // nobody else.)
                    let _ = spawn(move || {
                        if let Some((remote, local)) = read_preamble(&mut stream, &want) {
                            let _ = ev.send(Box::new(Incoming {
                                stream,
                                local,
                                remote,
                            }));
                        }
                    });
                }
                Err(e) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    if e.kind() != io::ErrorKind::Interrupted
                        && e.kind() != io::ErrorKind::ConnectionAborted
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    });
    if started.is_err() {
        let msg = cx.string("cannot start a thread");
        cx.set(res, "error", msg);
        return Ok(res);
    }
    cx.set(res, "id", NanBox::number(id as f64));
    cx.set(res, "port", NanBox::number(f64::from(local.port())));
    let t = cx.string(&secret);
    cx.set(res, "token", t);
    Ok(res)
}

/// Copies `from` to `to` until the end, then ends `to`'s write side.
fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = alloc::vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    let _ = from.shutdown(Shutdown::Read);
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                // (A reset: pass it on as an abrupt close.)
                let _ = to.shutdown(Shutdown::Both);
                return;
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// `clusterForward(acceptId, port, token)` — hands the connection the
/// primary accepted to the worker listening privately on `port`.
fn cluster_forward(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let aid = id_arg(cx, args)?;
    let port = cx.to_number(arg(args, 1))? as u16;
    let secret = cx.to_string(arg(args, 2))?;
    let Some((client, ends)) = take_accepted_tcp(aid) else {
        return Ok(NanBox::boolean(false));
    };
    let fallback = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0);
    let (local, remote) = ends.unwrap_or((fallback, fallback));
    let started = spawn(move || {
        let to = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
        let Ok(mut worker) = TcpStream::connect_timeout(&to, Duration::from_secs(5)) else {
            let _ = client.shutdown(Shutdown::Both);
            return;
        };
        let _ = worker.set_nodelay(true);
        let line = alloc::format!(
            "KCL1 {secret} {} {} {} {}\n",
            remote.ip(),
            remote.port(),
            local.ip(),
            local.port()
        );
        if worker.write_all(line.as_bytes()).is_err() {
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
        let (Ok(c2), Ok(w2)) = (client.try_clone(), worker.try_clone()) else {
            let _ = client.shutdown(Shutdown::Both);
            let _ = worker.shutdown(Shutdown::Both);
            return;
        };
        if spawn(move || pump(c2, w2)).is_err() {
            let _ = client.shutdown(Shutdown::Both);
            let _ = worker.shutdown(Shutdown::Both);
            return;
        }
        pump(worker, client);
    });
    Ok(NanBox::boolean(started.is_ok()))
}

/// Adds the `node:cluster` primitives to the host object `h` (on its
/// first load).
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 2] = [
        ("clusterWorkerListen", 1, cluster_worker_listen),
        ("clusterForward", 3, cluster_forward),
    ];
    let h = NanBox::handle(h.to_raw());
    for (name, len, f) in prims {
        let v = cx.register_fn(name, len, move |cx, _t, args| f(cx, args));
        cx.set(h, name, v);
    }
}
