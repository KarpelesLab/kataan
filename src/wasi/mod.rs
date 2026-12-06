//! WASI `wasi_snapshot_preview1` over `std` (ROADMAP §2.2): the system
//! interface real `.wasm` command-line programs (compiled by `rustc --target
//! wasm32-wasip1`, wasi-sdk's clang, AssemblyScript, …) import.
//!
//! [`Wasi`](crate::wasi::Wasi) is one program's view of the system — its arguments, environment,
//! descriptor table and standard streams — and [`Wasi::call`](crate::wasi::Wasi::call) performs one
//! preview1 call against a linear memory given as a byte slice. That keeps
//! the implementation independent of who owns the memory: the
//! [`run`](crate::wasi::run) driver calls it from the engine's own store (the `kataan wasm`
//! command), and `node:wasi` calls it from JS host functions over a
//! `WebAssembly.Memory`'s buffer.
//!
//! # Capabilities
//!
//! A program reaches only what it is given: the arguments and environment in
//! its [`WasiConfig`](crate::wasi::WasiConfig) (never the host's), its three standard streams, and the
//! directories explicitly preopened (`--dir host::guest`). Paths resolve
//! beneath a directory descriptor only — absolute paths, `..` past the
//! descriptor, and symbolic links pointing outside are refused with
//! `ENOTCAPABLE` (see the `path` module). Descriptors carry preview1 rights,
//! which only ever shrink.
//!
//! Sockets beyond the four preview1 calls (which report `ENOTSOCK` /
//! `EBADF`, as no socket is ever handed in) and `proc_raise` (`ENOSYS`) are
//! not provided.

mod abi;
mod fs;
mod path;
pub mod run;

use abi::*;
use std::boxed::Box;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::string::String;
use std::vec::Vec;

pub use run::{RunError, run_module};

use crate::wasm_rt::{FuncType, Val, ValType};

/// Where a program's standard input comes from.
pub enum WasiInput {
    /// The host process's standard input.
    Inherit,
    /// These bytes, then end of file.
    Bytes(Vec<u8>),
}

/// Where a program's standard output or error goes.
pub enum WasiOutput {
    /// The host process's stream (flushed after every write).
    Inherit,
    /// Kept in memory ([`Wasi::take_stdout`] / [`Wasi::take_stderr`]).
    Capture,
    /// Dropped.
    Discard,
    /// Handed to a callback, one `fd_write` at a time.
    Callback(OutputFn),
}

/// A callback that receives a program's output.
pub type OutputFn = Box<dyn FnMut(&[u8])>;

/// What a program is given: arguments, environment, preopened directories
/// and standard streams.
pub struct WasiConfig {
    /// `argv` (the first is conventionally the program name).
    pub args: Vec<String>,
    /// The environment, as `(name, value)` pairs.
    pub env: Vec<(String, String)>,
    /// Preopened directories, as `(guest name, host directory)`; they become
    /// descriptors 3, 4, … in this order.
    pub preopens: Vec<(String, PathBuf)>,
    /// Standard input.
    pub stdin: WasiInput,
    /// Standard output.
    pub stdout: WasiOutput,
    /// Standard error.
    pub stderr: WasiOutput,
}

impl Default for WasiConfig {
    fn default() -> Self {
        WasiConfig {
            args: Vec::new(),
            env: Vec::new(),
            preopens: Vec::new(),
            stdin: WasiInput::Inherit,
            stdout: WasiOutput::Inherit,
            stderr: WasiOutput::Inherit,
        }
    }
}

/// `proc_exit` was called with this exit code: the caller must unwind the
/// guest (the call never returns to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit(pub i32);

/// The preview1 imports: name, parameter types (`i` = i32, `I` = i64), and
/// whether it returns an errno.
const FUNCS: &[(&str, &str, bool)] = &[
    ("args_get", "ii", true),
    ("args_sizes_get", "ii", true),
    ("environ_get", "ii", true),
    ("environ_sizes_get", "ii", true),
    ("clock_res_get", "ii", true),
    ("clock_time_get", "iIi", true),
    ("fd_advise", "iIIi", true),
    ("fd_allocate", "iII", true),
    ("fd_close", "i", true),
    ("fd_datasync", "i", true),
    ("fd_fdstat_get", "ii", true),
    ("fd_fdstat_set_flags", "ii", true),
    ("fd_fdstat_set_rights", "iII", true),
    ("fd_filestat_get", "ii", true),
    ("fd_filestat_set_size", "iI", true),
    ("fd_filestat_set_times", "iIIi", true),
    ("fd_pread", "iiiIi", true),
    ("fd_prestat_get", "ii", true),
    ("fd_prestat_dir_name", "iii", true),
    ("fd_pwrite", "iiiIi", true),
    ("fd_read", "iiii", true),
    ("fd_readdir", "iiiIi", true),
    ("fd_renumber", "ii", true),
    ("fd_seek", "iIii", true),
    ("fd_sync", "i", true),
    ("fd_tell", "ii", true),
    ("fd_write", "iiii", true),
    ("path_create_directory", "iii", true),
    ("path_filestat_get", "iiiii", true),
    ("path_filestat_set_times", "iiiiIIi", true),
    ("path_link", "iiiiiii", true),
    ("path_open", "iiiiiIIii", true),
    ("path_readlink", "iiiiii", true),
    ("path_remove_directory", "iii", true),
    ("path_rename", "iiiiii", true),
    ("path_symlink", "iiiii", true),
    ("path_unlink_file", "iii", true),
    ("poll_oneoff", "iiii", true),
    ("proc_exit", "i", false),
    ("proc_raise", "i", true),
    ("sched_yield", "", true),
    ("random_get", "ii", true),
    ("sock_accept", "iii", true),
    ("sock_recv", "iiiiii", true),
    ("sock_send", "iiiii", true),
    ("sock_shutdown", "ii", true),
];

/// The module name preview1 imports live under.
pub const MODULE: &str = "wasi_snapshot_preview1";

/// The index of preview1 function `name` (what [`Wasi::call`] takes).
#[must_use]
pub fn func_index(name: &str) -> Option<u32> {
    FUNCS.iter().position(|f| f.0 == name).map(|i| i as u32)
}

/// The names of every preview1 function, in index order.
pub fn func_names() -> impl Iterator<Item = &'static str> {
    FUNCS.iter().map(|f| f.0)
}

/// The wasm type of preview1 function `index`.
#[must_use]
pub fn func_type(index: u32) -> Option<FuncType> {
    let (_, params, ret) = FUNCS.get(index as usize)?;
    Some(FuncType {
        params: params
            .bytes()
            .map(|c| {
                if c == b'I' {
                    ValType::I64
                } else {
                    ValType::I32
                }
            })
            .collect(),
        results: if *ret {
            std::vec![ValType::I32]
        } else {
            Vec::new()
        },
    })
}

/// Bounds-checked little-endian access to a guest's linear memory.
pub(crate) struct Mem<'a>(pub(crate) &'a mut [u8]);

impl Mem<'_> {
    fn range(&self, ptr: u32, len: u32) -> Result<core::ops::Range<usize>, Errno> {
        let start = ptr as usize;
        let end = start.checked_add(len as usize).ok_or(EFAULT)?;
        if end > self.0.len() {
            return Err(EFAULT);
        }
        Ok(start..end)
    }
    pub(crate) fn get(&self, ptr: u32, len: u32) -> Result<&[u8], Errno> {
        let r = self.range(ptr, len)?;
        Ok(&self.0[r])
    }
    pub(crate) fn get_mut(&mut self, ptr: u32, len: u32) -> Result<&mut [u8], Errno> {
        let r = self.range(ptr, len)?;
        Ok(&mut self.0[r])
    }
    pub(crate) fn u16_at(&self, ptr: u32) -> Result<u16, Errno> {
        let b = self.get(ptr, 2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    pub(crate) fn u32_at(&self, ptr: u32) -> Result<u32, Errno> {
        let b = self.get(ptr, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub(crate) fn u64_at(&self, ptr: u32) -> Result<u64, Errno> {
        let b = self.get(ptr, 8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
    pub(crate) fn put(&mut self, ptr: u32, bytes: &[u8]) -> Result<(), Errno> {
        self.get_mut(ptr, bytes.len() as u32)?
            .copy_from_slice(bytes);
        Ok(())
    }
    pub(crate) fn put_u32(&mut self, ptr: u32, v: u32) -> Result<(), Errno> {
        self.put(ptr, &v.to_le_bytes())
    }
    pub(crate) fn put_u64(&mut self, ptr: u32, v: u64) -> Result<(), Errno> {
        self.put(ptr, &v.to_le_bytes())
    }
    /// The `(buf, len)` pairs of an iovec array.
    pub(crate) fn iovs(&self, ptr: u32, n: u32) -> Result<Vec<(u32, u32)>, Errno> {
        let total = n.checked_mul(8).ok_or(EFAULT)?;
        self.get(ptr, total)?;
        (0..n)
            .map(|i| Ok((self.u32_at(ptr + i * 8)?, self.u32_at(ptr + i * 8 + 4)?)))
            .collect()
    }
}

/// One open descriptor.
pub(crate) struct FdEntry {
    pub(crate) kind: fs::Kind,
    pub(crate) base: u64,
    pub(crate) inh: u64,
    pub(crate) flags: u16,
    /// The guest name of a preopened directory.
    pub(crate) preopen: Option<String>,
}

/// One program's WASI state: what it was given and its descriptor table.
pub struct Wasi {
    args: Vec<Vec<u8>>,
    env: Vec<Vec<u8>>,
    pub(crate) fds: BTreeMap<u32, FdEntry>,
    stdin: WasiInput,
    stdin_pos: usize,
    stdout: WasiOutput,
    stderr: WasiOutput,
    out_buf: Vec<u8>,
    err_buf: Vec<u8>,
    exit: Option<i32>,
    start: std::time::Instant,
}

impl Wasi {
    /// A context for `cfg`.
    ///
    /// # Errors
    /// A preopened directory that does not exist or is not a directory.
    pub fn new(cfg: WasiConfig) -> Result<Wasi, String> {
        let mut fds = BTreeMap::new();
        for (fd, kind) in [fs::Kind::Stdin, fs::Kind::Stdout, fs::Kind::Stderr]
            .into_iter()
            .enumerate()
        {
            fds.insert(
                fd as u32,
                FdEntry {
                    kind,
                    base: RIGHTS_TTY,
                    inh: 0,
                    flags: 0,
                    preopen: None,
                },
            );
        }
        for (i, (guest, host)) in cfg.preopens.into_iter().enumerate() {
            match std::fs::metadata(&host) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(std::format!("{}: not a directory", host.display())),
                Err(e) => return Err(std::format!("{}: {e}", host.display())),
            }
            // Symlinks in the preopen's own host path are the host's choice;
            // resolve them once. (Windows keeps the path as given: its
            // canonical form is a verbatim `\\?\` path.)
            #[cfg(not(windows))]
            let host = std::fs::canonicalize(&host).unwrap_or(host);
            fds.insert(
                3 + i as u32,
                FdEntry {
                    kind: fs::Kind::Dir(fs::DirState::new(host)),
                    base: RIGHTS_DIR,
                    inh: RIGHTS_DIR | RIGHTS_FILE,
                    flags: 0,
                    preopen: Some(guest),
                },
            );
        }
        let env = cfg
            .env
            .into_iter()
            .map(|(k, v)| std::format!("{k}={v}").into_bytes())
            .collect();
        Ok(Wasi {
            args: cfg.args.into_iter().map(String::into_bytes).collect(),
            env,
            fds,
            stdin: cfg.stdin,
            stdin_pos: 0,
            stdout: cfg.stdout,
            stderr: cfg.stderr,
            out_buf: Vec::new(),
            err_buf: Vec::new(),
            exit: None,
            start: std::time::Instant::now(),
        })
    }

    /// The exit code `proc_exit` recorded, if it was called.
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        self.exit
    }

    /// The captured standard output ([`WasiOutput::Capture`]), emptied.
    pub fn take_stdout(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out_buf)
    }

    /// The captured standard error ([`WasiOutput::Capture`]), emptied.
    pub fn take_stderr(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.err_buf)
    }

    /// Performs preview1 call `func` ([`func_index`]) with `args` (typed as
    /// [`func_type`] says) against linear memory `mem`. Returns the call's
    /// results (its errno, for all but `proc_exit`).
    ///
    /// # Errors
    /// [`Exit`] when the guest called `proc_exit`.
    pub fn call(&mut self, func: u32, args: &[Val], mem: &mut [u8]) -> Result<Vec<Val>, Exit> {
        let Some(&(name, sig, _)) = FUNCS.get(func as usize) else {
            return Ok(std::vec![Val::I32(i32::from(ENOSYS))]);
        };
        if args.len() != sig.len() {
            return Ok(std::vec![Val::I32(i32::from(EINVAL))]);
        }
        let mut m = Mem(mem);
        let a = Args(args);
        if name == "proc_exit" {
            let code = a.u32(0) as i32;
            self.exit = Some(code);
            return Err(Exit(code));
        }
        let r = self.dispatch(name, &a, &mut m);
        let errno = match r {
            Ok(()) => SUCCESS,
            Err(e) => e,
        };
        Ok(std::vec![Val::I32(i32::from(errno))])
    }

    fn dispatch(&mut self, name: &str, a: &Args, m: &mut Mem) -> Result<(), Errno> {
        match name {
            "args_get" => strings_get(&self.args, m, a.u32(0), a.u32(1)),
            "args_sizes_get" => strings_sizes(&self.args, m, a.u32(0), a.u32(1)),
            "environ_get" => strings_get(&self.env, m, a.u32(0), a.u32(1)),
            "environ_sizes_get" => strings_sizes(&self.env, m, a.u32(0), a.u32(1)),
            "clock_res_get" => {
                let res = clock_res(a.u32(0))?;
                m.put_u64(a.u32(1), res)
            }
            "clock_time_get" => {
                let t = self.clock_now(a.u32(0))?;
                m.put_u64(a.u32(2), t)
            }
            "poll_oneoff" => self.poll_oneoff(m, a.u32(0), a.u32(1), a.u32(2), a.u32(3)),
            "proc_raise" => Err(ENOSYS),
            "sched_yield" => {
                std::thread::yield_now();
                Ok(())
            }
            "random_get" => {
                let buf = m.get_mut(a.u32(0), a.u32(1))?;
                fill_random(buf);
                Ok(())
            }
            "sock_accept" | "sock_recv" | "sock_send" | "sock_shutdown" => {
                if self.fds.contains_key(&a.u32(0)) {
                    Err(ENOTSOCK)
                } else {
                    Err(EBADF)
                }
            }
            _ => self.dispatch_fs(name, a, m),
        }
    }

    /// The current time of clock `id`, in nanoseconds.
    fn clock_now(&self, id: u32) -> Result<u64, Errno> {
        match id {
            CLOCK_REALTIME => Ok(std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64)),
            CLOCK_MONOTONIC => Ok(monotonic_now()),
            // CPU time is approximated by the program's elapsed time.
            CLOCK_PROCESS_CPUTIME | CLOCK_THREAD_CPUTIME => {
                Ok(self.start.elapsed().as_nanos() as u64 + 1)
            }
            _ => Err(EINVAL),
        }
    }

    /// Writes `bytes` to standard output (`err` false) or error.
    pub(crate) fn write_stdio(&mut self, err: bool, bytes: &[u8]) -> Result<(), Errno> {
        use std::io::Write;
        let (out, buf) = if err {
            (&mut self.stderr, &mut self.err_buf)
        } else {
            (&mut self.stdout, &mut self.out_buf)
        };
        match out {
            WasiOutput::Inherit => {
                let r = if err {
                    let mut s = std::io::stderr().lock();
                    s.write_all(bytes).and_then(|()| s.flush())
                } else {
                    let mut s = std::io::stdout().lock();
                    s.write_all(bytes).and_then(|()| s.flush())
                };
                r.map_err(|e| from_io(&e))
            }
            WasiOutput::Capture => {
                buf.extend_from_slice(bytes);
                Ok(())
            }
            WasiOutput::Discard => Ok(()),
            WasiOutput::Callback(f) => {
                f(bytes);
                Ok(())
            }
        }
    }

    /// Reads standard input into `buf`, returning the byte count (0 at end).
    pub(crate) fn read_stdin(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        use std::io::Read;
        match &self.stdin {
            WasiInput::Inherit => std::io::stdin().lock().read(buf).map_err(|e| from_io(&e)),
            WasiInput::Bytes(b) => {
                let rest = b.get(self.stdin_pos..).unwrap_or(&[]);
                let n = rest.len().min(buf.len());
                buf[..n].copy_from_slice(&rest[..n]);
                self.stdin_pos += n;
                Ok(n)
            }
        }
    }

    /// `poll_oneoff`: descriptor subscriptions are reported ready at once
    /// (regular files always are; the standard streams are treated as
    /// ready); otherwise the call sleeps until the earliest clock
    /// subscription expires.
    fn poll_oneoff(
        &mut self,
        m: &mut Mem,
        sin: u32,
        sout: u32,
        n: u32,
        nevents: u32,
    ) -> Result<(), Errno> {
        if n == 0 {
            return Err(EINVAL);
        }
        m.get(sin, n.checked_mul(48).ok_or(EFAULT)?)?;
        m.get(sout, n.checked_mul(32).ok_or(EFAULT)?)?;
        // (userdata, error, type, nbytes)
        let mut ready: Vec<(u64, Errno, u8, u64)> = Vec::new();
        // (userdata, deadline in monotonic ns)
        let mut clocks: Vec<(u64, u64, Errno)> = Vec::new();
        let now_mono = monotonic_now();
        for i in 0..n {
            let s = sin + i * 48;
            let userdata = m.u64_at(s)?;
            let tag = m.get(s + 8, 1)?[0];
            match tag {
                EVENT_CLOCK => {
                    let id = m.u32_at(s + 16)?;
                    let timeout = m.u64_at(s + 24)?;
                    let flags = m.u16_at(s + 40)?;
                    match self.clock_now(id) {
                        Ok(now) => {
                            let wait = if flags & SUBCLOCK_ABSTIME != 0 {
                                timeout.saturating_sub(now)
                            } else {
                                timeout
                            };
                            clocks.push((userdata, now_mono.saturating_add(wait), SUCCESS));
                        }
                        Err(e) => ready.push((userdata, e, EVENT_CLOCK, 0)),
                    }
                }
                EVENT_FD_READ | EVENT_FD_WRITE => {
                    let fd = m.u32_at(s + 16)?;
                    let (err, nbytes) = match self.fds.get_mut(&fd) {
                        None => (EBADF, 0),
                        Some(e) if e.base & R_POLL_FD_READWRITE == 0 && e.base & R_FD_READ == 0 => {
                            (ENOTCAPABLE, 0)
                        }
                        Some(e) => (SUCCESS, fs::readable_bytes(&mut e.kind, tag)),
                    };
                    ready.push((userdata, err, tag, nbytes));
                }
                _ => return Err(EINVAL),
            }
        }
        if ready.is_empty() && !clocks.is_empty() {
            let first = clocks.iter().map(|c| c.1).min().unwrap_or(now_mono);
            let now = monotonic_now();
            if first > now {
                std::thread::sleep(std::time::Duration::from_nanos(first - now));
            }
            let now = monotonic_now();
            for c in &clocks {
                if c.1 <= now {
                    ready.push((c.0, c.2, EVENT_CLOCK, 0));
                }
            }
        }
        for (i, (userdata, err, ty, nbytes)) in ready.iter().enumerate() {
            let e = sout + i as u32 * 32;
            m.get_mut(e, 32)?.fill(0);
            m.put_u64(e, *userdata)?;
            m.put(e + 8, &err.to_le_bytes())?;
            m.put(e + 10, &[*ty])?;
            if *ty != EVENT_CLOCK {
                m.put_u64(e + 16, *nbytes)?;
            }
        }
        m.put_u32(nevents, ready.len() as u32)
    }
}

/// The typed arguments of one call.
pub(crate) struct Args<'a>(&'a [Val]);

impl Args<'_> {
    pub(crate) fn u32(&self, i: usize) -> u32 {
        match self.0.get(i) {
            Some(Val::I32(v)) => *v as u32,
            Some(Val::I64(v)) => *v as u32,
            _ => 0,
        }
    }
    pub(crate) fn u64(&self, i: usize) -> u64 {
        match self.0.get(i) {
            Some(Val::I64(v)) => *v as u64,
            Some(Val::I32(v)) => u64::from(*v as u32),
            _ => 0,
        }
    }
}

/// `args_get` / `environ_get`: the pointer array, then NUL-terminated bytes.
fn strings_get(list: &[Vec<u8>], m: &mut Mem, ptrs: u32, buf: u32) -> Result<(), Errno> {
    let mut at = buf;
    for (i, s) in list.iter().enumerate() {
        m.put_u32(ptrs + (i as u32) * 4, at)?;
        m.put(at, s)?;
        m.put(at + s.len() as u32, &[0])?;
        at += s.len() as u32 + 1;
    }
    Ok(())
}

/// `args_sizes_get` / `environ_sizes_get`.
fn strings_sizes(list: &[Vec<u8>], m: &mut Mem, count: u32, size: u32) -> Result<(), Errno> {
    let total: usize = list.iter().map(|s| s.len() + 1).sum();
    m.put_u32(count, list.len() as u32)?;
    m.put_u32(size, total as u32)
}

fn clock_res(id: u32) -> Result<u64, Errno> {
    match id {
        CLOCK_REALTIME | CLOCK_MONOTONIC | CLOCK_PROCESS_CPUTIME | CLOCK_THREAD_CPUTIME => Ok(1000),
        _ => Err(EINVAL),
    }
}

/// Monotonic nanoseconds since a process-wide anchor (never zero).
fn monotonic_now() -> u64 {
    static ANCHOR: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let a = ANCHOR.get_or_init(std::time::Instant::now);
    a.elapsed().as_nanos() as u64 + 1_000_000_000
}

/// Fills `buf` from the OS CSPRNG.
fn fill_random(buf: &mut [u8]) {
    use purecrypto::rng::{OsRng, RngCore};
    OsRng.fill_bytes(buf);
}
