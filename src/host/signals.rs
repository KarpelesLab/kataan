//! OS signals: the native side of `process.on('SIGINT', ...)` and
//! `process.kill` (`src/host/js/process.js`).
//!
//! **Delivery.** A signal's handler is installed only while `process` has a
//! listener for it (`signalStart` / `signalStop`, which the
//! `newListener` / `removeListener` hooks call); without one the signal keeps
//! the disposition the process had, so as in Node an unhandled SIGINT or
//! SIGTERM kills the process and the parent sees it killed by that signal.
//!
//! - Unix (Linux and Apple; elsewhere listeners are accepted but never
//!   fire): `sigaction` installs [`unix::on_signal`], which is
//!   async-signal-safe: it bumps the signal's pending counter (a lock-free
//!   atomic) and `write`s one byte to a non-blocking self-pipe. A reader
//!   thread wakes on the byte and hands the pending counts to the event loop
//!   through an event source. Removing the last listener restores the
//!   disposition saved when the handler went in.
//! - Windows: `SetConsoleCtrlHandler`, installed while SIGINT, SIGBREAK or
//!   SIGHUP has a listener, maps Ctrl+C to SIGINT, Ctrl+Break to SIGBREAK and
//!   closing the console to SIGHUP. The handler runs on a thread the OS
//!   creates, so it hands the event over directly.
//!
//! The event source is unref'd, as Node's signal handles are: a listener
//! alone does not keep the process running. Only the main thread's `process`
//! receives signals (workers' listeners are plain events).
//!
//! **`process.kill`.** Unix: `kill(2)`. Windows: SIGINT, SIGTERM, SIGKILL and
//! SIGQUIT terminate the target outright (exit code 1), signal 0 checks that
//! it exists, and any other signal fails with `ENOSYS`, as libuv does there.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use super::timers::LoopSender;

/// Signal numbers handled are `1..NSIG` (Linux's real-time signals end at
/// 64).
const NSIG: usize = 65;

/// Per signal, how many deliveries the loop has not seen yet. Bumped by the
/// signal handler (only a lock-free atomic add, async-signal-safe).
static PENDING: [AtomicU32; NSIG] = [const { AtomicU32::new(0) }; NSIG];

/// The current event source into the main thread's loop (replaced when a
/// new runtime starts watching).
static SENDER: Mutex<Option<LoopSender>> = Mutex::new(None);

/// Hands every pending delivery to the loop (from the reader thread, or the
/// Windows console handler's thread — never from a signal handler).
fn deliver() {
    let mut batch: Vec<(i32, u32)> = Vec::new();
    for (sig, p) in PENDING.iter().enumerate() {
        let n = p.swap(0, Ordering::AcqRel);
        if n > 0 {
            batch.push((sig as i32, n));
        }
    }
    if batch.is_empty() {
        return;
    }
    let s = SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(s) = s {
        s.send(Box::new(batch));
    }
}

/// A failed OS call: libuv's (negative) errno and its code.
type SysError = (i32, &'static str);

/// `EINVAL`, as libuv numbers it here.
#[cfg(windows)]
const EINVAL: SysError = (-4071, "EINVAL");
#[cfg(not(windows))]
const EINVAL: SysError = (-22, "EINVAL");

#[cfg(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64"
        )
    ),
    target_vendor = "apple"
))]
mod unix {
    //! `sigaction` and the self-pipe.
    use super::{NSIG, PENDING, SysError};
    use core::ffi::{c_int, c_void};
    use core::sync::atomic::{AtomicI32, Ordering};
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::{Mutex, OnceLock, PoisonError};

    /// glibc's and musl's `struct sigaction` on these architectures:
    /// handler, a 1024-bit mask, flags, restorer (which the C library fills
    /// in itself).
    #[cfg(target_os = "linux")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct SigAction {
        handler: usize,
        mask: [u32; 32],
        flags: c_int,
        restorer: usize,
    }
    #[cfg(target_os = "linux")]
    const SA_RESTART: c_int = 0x1000_0000;
    #[cfg(target_os = "linux")]
    impl SigAction {
        const EMPTY: Self = Self {
            handler: 0,
            mask: [0; 32],
            flags: 0,
            restorer: 0,
        };
        fn handling(handler: usize) -> Self {
            Self {
                handler,
                flags: SA_RESTART,
                ..Self::EMPTY
            }
        }
    }

    /// Apple's `struct sigaction`: handler, a 32-bit mask, flags.
    #[cfg(target_vendor = "apple")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct SigAction {
        handler: usize,
        mask: u32,
        flags: c_int,
    }
    #[cfg(target_vendor = "apple")]
    const SA_RESTART: c_int = 0x0002;
    #[cfg(target_vendor = "apple")]
    impl SigAction {
        const EMPTY: Self = Self {
            handler: 0,
            mask: 0,
            flags: 0,
        };
        fn handling(handler: usize) -> Self {
            Self {
                handler,
                flags: SA_RESTART,
                ..Self::EMPTY
            }
        }
    }

    // (Declarations only: each call site states its own SAFETY.)
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn sigaction(sig: c_int, act: *const SigAction, old: *mut SigAction) -> c_int;
        fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
        fn kill(pid: i32, sig: c_int) -> c_int;
        #[cfg_attr(target_os = "linux", link_name = "__errno_location")]
        #[cfg_attr(target_vendor = "apple", link_name = "__error")]
        fn errno_location() -> *mut c_int;
    }

    /// The self-pipe's (non-blocking) write end, or -1 before it exists.
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    /// The signal handler.
    #[allow(unsafe_code)]
    extern "C" fn on_signal(sig: c_int) {
        // SAFETY: `errno_location` returns this thread's `errno` slot, valid
        // for the thread's life; the handler saves it and puts it back, so
        // the `write` below cannot clobber the interrupted code's errno.
        let saved = unsafe { *errno_location() };
        if let Ok(i) = usize::try_from(sig)
            && i < NSIG
        {
            PENDING[i].fetch_add(1, Ordering::AcqRel);
        }
        let fd = WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte = sig as u8;
            // SAFETY: `write(2)` is async-signal-safe (POSIX lists it); it
            // reads one byte from a live local. The descriptor is a
            // non-blocking socket kept open for the process's life, so the
            // call never blocks; when the pipe is full the byte is dropped,
            // which is harmless (the bytes queued already wake the reader,
            // and it drains every pending counter).
            let _ = unsafe { write(fd, (&raw const byte).cast::<c_void>(), 1) };
        }
        // SAFETY: as above.
        unsafe { *errno_location() = saved };
    }

    /// Creates the self-pipe and its reader thread, once per process.
    fn ensure_pipe() -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| {
            // (A socket pair is close-on-exec; `std` opens it so.)
            let Ok((mut reader, writer)) = UnixStream::pair() else {
                return false;
            };
            if writer.set_nonblocking(true).is_err() {
                return false;
            }
            let spawned = std::thread::Builder::new()
                .name("kataan-signals".into())
                .spawn(move || {
                    let mut buf = [0u8; 64];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(_) => super::deliver(),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => break,
                        }
                    }
                });
            if spawned.is_err() {
                return false;
            }
            // The write end stays open for the process's life.
            WRITE_FD.store(writer.into_raw_fd(), Ordering::Release);
            true
        })
    }

    /// The dispositions replaced by our handler, to put back.
    static SAVED: Mutex<[Option<SigAction>; NSIG]> = Mutex::new([None; NSIG]);

    fn os_error() -> SysError {
        let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
        super::errno_code(raw)
    }

    /// Installs the handler for `sig`.
    #[allow(unsafe_code)]
    pub(super) fn start(sig: i32) -> Result<(), SysError> {
        let Ok(slot) = usize::try_from(sig) else {
            return Err(super::EINVAL);
        };
        if slot == 0 || slot >= NSIG {
            return Err(super::EINVAL);
        }
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        if saved[slot].is_some() {
            return Ok(());
        }
        if !ensure_pipe() {
            return Err((-24, "EMFILE"));
        }
        let act = SigAction::handling(on_signal as extern "C" fn(c_int) as usize);
        let mut old = SigAction::EMPTY;
        // SAFETY: `sigaction` reads one `struct sigaction` from `act` and
        // writes one to `old`, both live locals of this platform's layout.
        // The handler it installs is async-signal-safe (see `on_signal`).
        // SIGKILL / SIGSTOP are refused with EINVAL.
        if unsafe { sigaction(sig, &raw const act, &raw mut old) } != 0 {
            return Err(os_error());
        }
        saved[slot] = Some(old);
        Ok(())
    }

    /// Puts back the disposition `sig` had before [`start`].
    #[allow(unsafe_code)]
    pub(super) fn stop(sig: i32) {
        let Ok(slot) = usize::try_from(sig) else {
            return;
        };
        if slot >= NSIG {
            return;
        }
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(old) = saved[slot].take() {
            // SAFETY: `old` is the `struct sigaction` the kernel handed back
            // when our handler went in; `sigaction` reads it, writes nothing.
            let _ = unsafe { sigaction(sig, &raw const old, core::ptr::null_mut()) };
        }
    }

    /// `kill(pid, sig)`.
    #[allow(unsafe_code)]
    pub(super) fn send(pid: i32, sig: i32) -> Result<(), SysError> {
        // SAFETY: `kill(2)` takes two integers and touches no memory.
        if unsafe { kill(pid, sig) } == 0 {
            Ok(())
        } else {
            Err(os_error())
        }
    }
}

#[cfg(all(
    unix,
    not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64",
                target_arch = "loongarch64"
            )
        ),
        target_vendor = "apple"
    ))
))]
mod unix {
    //! Unix without a known `struct sigaction` layout: listeners are
    //! accepted but never fire; `kill` still works.
    use super::SysError;
    use core::ffi::c_int;

    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn kill(pid: i32, sig: c_int) -> c_int;
    }

    pub(super) fn start(_sig: i32) -> Result<(), SysError> {
        Ok(())
    }
    pub(super) fn stop(_sig: i32) {}

    #[allow(unsafe_code)]
    pub(super) fn send(pid: i32, sig: i32) -> Result<(), SysError> {
        // SAFETY: `kill(2)` takes two integers and touches no memory.
        if unsafe { kill(pid, sig) } == 0 {
            Ok(())
        } else {
            let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
            Err(super::errno_code(raw))
        }
    }
}

#[cfg(unix)]
use unix as sys;

#[cfg(windows)]
mod win {
    //! The console control handler, and `process.kill`'s emulation.
    use super::{NSIG, PENDING, SysError};
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicBool, Ordering};

    // libuv's error numbers on Windows.
    const UV_EPERM: SysError = (-4048, "EPERM");
    const UV_ESRCH: SysError = (-4040, "ESRCH");
    const UV_ENOSYS: SysError = (-4054, "ENOSYS");

    const SIGHUP: usize = 1;
    const SIGINT: usize = 2;
    const SIGBREAK: usize = 21;

    type CtrlHandler = extern "system" fn(u32) -> i32;

    // (Declarations only: each call site states its own SAFETY.)
    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<CtrlHandler>, add: i32) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn TerminateProcess(process: *mut c_void, code: u32) -> i32;
        fn GetExitCodeProcess(process: *mut c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    static WANTED: [AtomicBool; NSIG] = [const { AtomicBool::new(false) }; NSIG];
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    /// The console control handler (on a thread the OS starts for it).
    extern "system" fn on_ctrl(kind: u32) -> i32 {
        let sig = match kind {
            0 => SIGINT,   // CTRL_C_EVENT
            1 => SIGBREAK, // CTRL_BREAK_EVENT
            2 => SIGHUP,   // CTRL_CLOSE_EVENT
            _ => return 0,
        };
        if !WANTED[sig].load(Ordering::Acquire) {
            return 0;
        }
        PENDING[sig].fetch_add(1, Ordering::AcqRel);
        super::deliver();
        if kind == 2 {
            // Returning from a close event ends the process at once; parked,
            // the loop gets to run the listeners until Windows ends it.
            loop {
                std::thread::park();
            }
        }
        1
    }

    fn console_wanted() -> bool {
        [SIGHUP, SIGINT, SIGBREAK]
            .iter()
            .any(|&s| WANTED[s].load(Ordering::Acquire))
    }

    #[allow(unsafe_code)]
    fn set_handler(add: bool) {
        // SAFETY: registers / unregisters a function of the documented
        // `PHANDLER_ROUTINE` signature; no memory of ours is passed.
        let _ = unsafe { SetConsoleCtrlHandler(Some(on_ctrl), i32::from(add)) };
    }

    pub(super) fn start(sig: i32) -> Result<(), SysError> {
        let Some(slot) = usize::try_from(sig).ok().filter(|&s| s > 0 && s < NSIG) else {
            return Err(super::EINVAL);
        };
        WANTED[slot].store(true, Ordering::Release);
        if console_wanted() && !INSTALLED.swap(true, Ordering::AcqRel) {
            set_handler(true);
        }
        Ok(())
    }

    pub(super) fn stop(sig: i32) {
        let Some(slot) = usize::try_from(sig).ok().filter(|&s| s > 0 && s < NSIG) else {
            return;
        };
        WANTED[slot].store(false, Ordering::Release);
        if !console_wanted() && INSTALLED.swap(false, Ordering::AcqRel) {
            set_handler(false);
        }
    }

    /// `process.kill(pid, sig)` as libuv emulates it.
    #[allow(unsafe_code)]
    pub(super) fn send(pid: i32, sig: i32) -> Result<(), SysError> {
        const PROCESS_TERMINATE: u32 = 0x0001;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        let terminate = match sig {
            0 => false,
            2 | 3 | 9 | 15 => true,
            _ => return Err(UV_ENOSYS),
        };
        let Ok(pid) = u32::try_from(pid) else {
            return Err(UV_ESRCH);
        };
        let access =
            PROCESS_QUERY_LIMITED_INFORMATION | if terminate { PROCESS_TERMINATE } else { 0 };
        // SAFETY: takes integers and returns a handle (or null).
        let h = unsafe { OpenProcess(access, 0, pid) };
        if h.is_null() {
            let raw = std::io::Error::last_os_error().raw_os_error();
            return Err(if raw == Some(ERROR_INVALID_PARAMETER) {
                UV_ESRCH
            } else {
                UV_EPERM
            });
        }
        let mut code = 0u32;
        // SAFETY: `h` is the live process handle opened above; the call
        // writes one DWORD into a live local.
        let alive = unsafe { GetExitCodeProcess(h, &raw mut code) } != 0 && code == STILL_ACTIVE;
        let res = if !alive {
            Err(UV_ESRCH)
        } else if terminate {
            if pid == std::process::id() {
                super::super::stdio::flush();
            }
            // SAFETY: `h` was opened with PROCESS_TERMINATE.
            if unsafe { TerminateProcess(h, 1) } != 0 {
                Ok(())
            } else {
                Err(UV_EPERM)
            }
        } else {
            Ok(())
        };
        // SAFETY: closes the handle opened above, once.
        let _ = unsafe { CloseHandle(h) };
        res
    }
}

#[cfg(windows)]
use win as sys;

#[cfg(not(any(unix, windows)))]
mod sys {
    //! No signals on this platform.
    use super::SysError;
    pub(super) fn start(_sig: i32) -> Result<(), SysError> {
        Ok(())
    }
    pub(super) fn stop(_sig: i32) {}
    pub(super) fn send(_pid: i32, _sig: i32) -> Result<(), SysError> {
        Err((-38, "ENOSYS"))
    }
}

/// libuv's errno and code for a Unix errno.
#[cfg(unix)]
fn errno_code(raw: i32) -> SysError {
    let code = match raw {
        1 => "EPERM",
        3 => "ESRCH",
        22 => "EINVAL",
        24 => "EMFILE",
        _ => "UNKNOWN",
    };
    (-raw, code)
}

/// The number of signal `name` here (`SIGINT` → 2), if the platform has it.
pub(super) fn number(name: &str) -> Option<i32> {
    super::osconst::signals()
        .into_iter()
        .find(|&(n, _)| n == name)
        .map(|(_, v)| v)
}

/// Sends signal `sig` to process `pid`: `kill(2)` on Unix, the emulation on
/// Windows. Output still buffered is written first when the target is this
/// process.
pub(super) fn kill(pid: i32, sig: i32) -> Result<(), (i32, &'static str)> {
    #[cfg(unix)]
    if sig != 0 && (pid == 0 || u32::try_from(pid).is_ok_and(|p| p == std::process::id())) {
        super::stdio::flush();
    }
    sys::send(pid, sig)
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// `0`, or `[errno, code]` of a failure.
fn status(cx: &mut Ctx<'_>, r: Result<(), SysError>) -> NanBox {
    match r {
        Ok(()) => NanBox::number(0.0),
        Err((errno, code)) => {
            let c = cx.string(code);
            cx.new_array(alloc::vec![NanBox::number(f64::from(errno)), c])
        }
    }
}

/// The signal number argument `i`, or `None` when it is not an integer.
fn sig_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<Option<i32>, NanBox> {
    let n = cx.to_number(arg(args, i))?;
    Ok((n.fract() == 0.0 && n.abs() <= f64::from(i32::MAX)).then_some(n as i32))
}

/// `signalWatch(onSignal)` — routes signals to `onSignal(signum)`, called
/// on this (the main) thread's loop once per delivery.
fn signal_watch(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let cb = cx.persist(arg(args, 0));
    let sender = super::timers::open_source_as(cx, "SIGNALWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(batch) = b.downcast::<Vec<(i32, u32)>>() else {
                return Ok(());
            };
            let f = cx.persistent(cb);
            for &(sig, n) in batch.iter() {
                for _ in 0..n {
                    cx.call(f, NanBox::undefined(), &[NanBox::number(f64::from(sig))])?;
                }
            }
            Ok(())
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(())
        }
    });
    // (Listening for a signal does not keep the process alive.)
    super::timers::set_source_ref(sender.id(), false);
    let old = SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(sender);
    drop(old);
    Ok(NanBox::undefined())
}

/// Adds the signal primitives to the host object `h`.
pub(super) fn install(interp: &mut Interp, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 6] = [
        ("signalWatch", 1, signal_watch),
        // Whether this thread's `process` receives signals (the main one).
        ("signalMain", 0, |_cx, _args| {
            Ok(NanBox::boolean(!super::worker::on_worker_thread()))
        }),
        // `{ SIGHUP: 1, ... }`: this platform's signals.
        ("signalTable", 0, |cx, _args| {
            let o = cx.new_object();
            for (name, n) in super::osconst::signals() {
                cx.set(o, name, NanBox::number(f64::from(n)));
            }
            Ok(o)
        }),
        // `signalStart(signum)` / `signalStop(signum)`: the handler in or
        // out; `signalStart` returns `0` or `[errno, code]`.
        ("signalStart", 1, |cx, args| {
            let r = match sig_arg(cx, args, 0)? {
                Some(sig) => sys::start(sig),
                None => Err(EINVAL),
            };
            Ok(status(cx, r))
        }),
        ("signalStop", 1, |cx, args| {
            if let Some(sig) = sig_arg(cx, args, 0)? {
                sys::stop(sig);
            }
            Ok(NanBox::undefined())
        }),
        // `processKill(pid, signum)`: `0` or `[errno, code]`.
        ("processKill", 2, |cx, args| {
            let pid = sig_arg(cx, args, 0)?;
            let sig = sig_arg(cx, args, 1)?;
            let r = match (pid, sig) {
                (Some(pid), Some(sig)) => kill(pid, sig),
                _ => Err(EINVAL),
            };
            Ok(status(cx, r))
        }),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}
