//! OS signals: the native side of `process.on('SIGINT', ...)` and
//! `process.kill` (`src/host/js/process.js`).
//!
//! **Delivery.** A signal's handler is installed only while `process` has a
//! listener for it (`signalStart` / `signalStop`, which the
//! `newListener` / `removeListener` hooks call); without one the signal keeps
//! the disposition the process had, so as in Node an unhandled SIGINT or
//! SIGTERM kills the process and the parent sees it killed by that signal.
//!
//! - Unix: `sigaction` installs `unix::on_signal`, which is
//!   async-signal-safe: it bumps the signal's pending counter (a lock-free
//!   atomic) and, unless one is already waiting, `write`s one byte to a
//!   non-blocking self-pipe. A reader thread wakes on the byte and hands the
//!   pending counts to the event loop through an event source. Removing the
//!   last listener restores the disposition saved when the handler went in.
//!   The C library's `struct sigaction` is written out per platform: glibc
//!   and musl on Linux x86 / x86-64 / ARM / AArch64 / RISC-V 64 /
//!   LoongArch 64 / PowerPC, Apple systems, FreeBSD, DragonFly, NetBSD and
//!   OpenBSD (`sigaction_abi` in `build.rs`). On any other Unix (Linux on
//!   MIPS, SPARC or s390x, Android, illumos, ...) adding a signal listener
//!   throws `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` rather than accepting a
//!   listener that would never fire; `process.kill` works everywhere.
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
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use super::timers::LoopSender;

/// Signal numbers handled are `1..NSIG` (Linux's real-time signals end at
/// 64).
#[cfg(any(sigaction_abi, windows))]
const NSIG: usize = 65;

/// Per signal, how many deliveries the loop has not seen yet. Bumped by the
/// signal handler (only a lock-free atomic add, async-signal-safe).
#[cfg(any(sigaction_abi, windows))]
static PENDING: [core::sync::atomic::AtomicU32; NSIG] =
    [const { core::sync::atomic::AtomicU32::new(0) }; NSIG];

/// The current event source into the main thread's loop (replaced when a
/// new runtime starts watching).
static SENDER: Mutex<Option<LoopSender>> = Mutex::new(None);

/// Per signal, whether a JS listener has its handler in (Unix).
#[cfg(sigaction_abi)]
static WATCHED: [AtomicBool; NSIG] = [const { AtomicBool::new(false) }; NSIG];

/// Per signal, whether our handler stands in for its default action, to
/// write buffered stdout out first ([`guard_buffered_output`]).
#[cfg(sigaction_abi)]
static FATAL: [AtomicBool; NSIG] = [const { AtomicBool::new(false) }; NSIG];

/// Hands every pending delivery to the loop (from the reader thread, or the
/// Windows console handler's thread — never from a signal handler). A
/// signal no listener wants that stands for a default action ends the
/// process here ([`die_of`]).
#[cfg(any(sigaction_abi, windows))]
fn deliver() {
    let mut batch: Vec<(i32, u32)> = Vec::new();
    for (sig, p) in PENDING.iter().enumerate() {
        let n = p.swap(0, Ordering::AcqRel);
        if n == 0 {
            continue;
        }
        #[cfg(sigaction_abi)]
        if !WATCHED[sig].load(Ordering::Acquire) {
            if FATAL[sig].load(Ordering::Acquire) {
                die_of(sig as i32);
            }
            continue;
        }
        batch.push((sig as i32, n));
    }
    if batch.is_empty() {
        return;
    }
    let s = SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(s) = s {
        s.send(alloc::boxed::Box::new(batch));
    }
}

/// Ends the process by `sig`'s default action, after writing out what is
/// buffered for stdout (waiting at most two seconds for it: a stdout nobody
/// reads must not keep the process alive).
#[cfg(sigaction_abi)]
fn die_of(sig: i32) -> ! {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let flushing = std::thread::Builder::new()
        .name("kataan-exit-flush".into())
        .spawn(move || {
            super::stdio::flush();
            let _ = done.send(());
        });
    if flushing.is_ok() {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
    }
    sys::raise_default(sig);
    loop {
        std::thread::park();
    }
}

/// Whether the CLI asked for [`guard_buffered_output`] ([`cli_startup`]).
static GUARD_ARMED: AtomicBool = AtomicBool::new(false);

/// The signals whose default action ends the process and that a terminal,
/// a supervisor or a user commonly sends.
#[cfg(unix)]
const FATAL_SIGNALS: [&str; 7] = [
    "SIGHUP", "SIGINT", "SIGQUIT", "SIGTERM", "SIGUSR1", "SIGUSR2", "SIGALRM",
];

/// The `kataan` CLI's signal setup, before anything runs:
///
/// - As Node does at startup, each of signals 1–31 inherited as ignored
///   (say SIGHUP under `nohup`, SIGINT from a shell's background job) goes
///   back to its default action — a handler someone installed stays — and
///   SIGPIPE and SIGXFSZ are ignored (a write then fails with `EPIPE` /
///   `EFBIG` instead of killing the process). (Unlike libuv, `std` does not
///   reset SIGXFSZ for children, which inherit it ignored.)
/// - Stdout written to a pipe or file is buffered for a moment
///   (`stdio.rs`); once it is, a signal with a default action that ends the
///   process (SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGALRM)
///   first writes that buffer out, then ends the process by that same
///   action, so the parent still sees it killed by the signal and no output
///   is lost (Node writes to pipes and files synchronously).
///
/// Unix only (with a known `struct sigaction`, see `build.rs`); elsewhere a
/// no-op.
pub fn cli_startup() {
    #[cfg(unix)]
    sys::reset_inherited();
    GUARD_ARMED.store(true, Ordering::Release);
}

/// Called by `stdio.rs` when stdout output starts being buffered: arms the
/// flush-before-dying handler of [`cli_startup`] (once it asked for it).
pub(super) fn guard_buffered_output() {
    #[cfg(unix)]
    if GUARD_ARMED.load(Ordering::Acquire) {
        let sigs: Vec<i32> = FATAL_SIGNALS.iter().filter_map(|n| number(n)).collect();
        sys::guard_fatal(&sigs);
    }
}

/// A failed OS call: libuv's (negative) errno and its code.
type SysError = (i32, &'static str);

/// `EINVAL`, as libuv numbers it here.
#[cfg(windows)]
const EINVAL: SysError = (-4071, "EINVAL");
#[cfg(not(windows))]
const EINVAL: SysError = (-22, "EINVAL");

#[cfg(unix)]
mod unix {
    //! `sigaction` and the self-pipe.
    use super::SysError;
    #[cfg(sigaction_abi)]
    use super::{NSIG, PENDING};
    use core::ffi::c_int;
    #[cfg(sigaction_abi)]
    use core::ffi::c_void;
    #[cfg(sigaction_abi)]
    use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    #[cfg(sigaction_abi)]
    use std::io::Read;
    #[cfg(sigaction_abi)]
    use std::os::fd::IntoRawFd;
    #[cfg(sigaction_abi)]
    use std::os::unix::net::UnixStream;
    #[cfg(sigaction_abi)]
    use std::sync::{Mutex, OnceLock, PoisonError};

    // ---- `struct sigaction`, per C library. Each `SigAction` is
    // `#[repr(C)]` with the C type's fields in order; the mask is written
    // as the 32-bit words `sigset_t` is made of (it is only ever zeroed or
    // copied whole). `SA_RESTART` is the platform's value.

    /// glibc's and musl's `struct sigaction` on these architectures:
    /// handler, a 1024-bit mask, flags, restorer (which the C library fills
    /// in itself). (MIPS, SPARC and s390x order the fields differently and
    /// are left out.)
    #[cfg(all(sigaction_abi, target_os = "linux"))]
    mod abi {
        use core::ffi::c_int;
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(in super::super) struct SigAction {
            pub(super) handler: usize,
            mask: [u32; 32],
            flags: c_int,
            restorer: usize,
        }
        impl SigAction {
            pub(super) const fn new(handler: usize, flags: c_int) -> Self {
                Self {
                    handler,
                    mask: [0; 32],
                    flags,
                    restorer: 0,
                }
            }
        }
        pub(super) const SA_RESTART: c_int = 0x1000_0000;
    }

    /// Apple's and OpenBSD's `struct sigaction`: handler, a 32-bit mask,
    /// flags.
    #[cfg(all(sigaction_abi, any(target_vendor = "apple", target_os = "openbsd")))]
    mod abi {
        use core::ffi::c_int;
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(in super::super) struct SigAction {
            pub(super) handler: usize,
            mask: u32,
            flags: c_int,
        }
        impl SigAction {
            pub(super) const fn new(handler: usize, flags: c_int) -> Self {
                Self {
                    handler,
                    mask: 0,
                    flags,
                }
            }
        }
        pub(super) const SA_RESTART: c_int = 0x0002;
    }

    /// FreeBSD's and DragonFly's `struct sigaction`: handler, flags, a
    /// 128-bit mask.
    #[cfg(all(sigaction_abi, any(target_os = "freebsd", target_os = "dragonfly")))]
    mod abi {
        use core::ffi::c_int;
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(in super::super) struct SigAction {
            pub(super) handler: usize,
            flags: c_int,
            mask: [u32; 4],
        }
        impl SigAction {
            pub(super) const fn new(handler: usize, flags: c_int) -> Self {
                Self {
                    handler,
                    flags,
                    mask: [0; 4],
                }
            }
        }
        pub(super) const SA_RESTART: c_int = 0x0002;
    }

    /// NetBSD's `struct sigaction` (the one `__sigaction14` takes):
    /// handler, a 128-bit mask, flags.
    #[cfg(all(sigaction_abi, target_os = "netbsd"))]
    mod abi {
        use core::ffi::c_int;
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(in super::super) struct SigAction {
            pub(super) handler: usize,
            mask: [u32; 4],
            flags: c_int,
        }
        impl SigAction {
            pub(super) const fn new(handler: usize, flags: c_int) -> Self {
                Self {
                    handler,
                    mask: [0; 4],
                    flags,
                }
            }
        }
        pub(super) const SA_RESTART: c_int = 0x0002;
    }

    #[cfg(sigaction_abi)]
    use abi::{SA_RESTART, SigAction};

    /// `SIG_DFL` / `SIG_IGN`, as handler values.
    #[cfg(sigaction_abi)]
    const SIG_DFL: usize = 0;
    #[cfg(sigaction_abi)]
    const SIG_IGN: usize = 1;

    // (Declarations only: each call site states its own SAFETY.)
    #[allow(unsafe_code)]
    unsafe extern "C" {
        #[cfg(sigaction_abi)]
        #[cfg_attr(target_os = "netbsd", link_name = "__sigaction14")]
        fn sigaction(sig: c_int, act: *const SigAction, old: *mut SigAction) -> c_int;
        #[cfg(sigaction_abi)]
        fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
        fn kill(pid: i32, sig: c_int) -> c_int;
        #[cfg(all(sigaction_abi, not(target_os = "dragonfly")))]
        #[cfg_attr(target_os = "linux", link_name = "__errno_location")]
        #[cfg_attr(
            any(target_vendor = "apple", target_os = "freebsd"),
            link_name = "__error"
        )]
        #[cfg_attr(
            any(target_os = "netbsd", target_os = "openbsd"),
            link_name = "__errno"
        )]
        fn errno_location() -> *mut c_int;
    }

    /// The self-pipe's (non-blocking) write end, or -1 before it exists.
    #[cfg(sigaction_abi)]
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    /// Whether a byte is in the self-pipe that the reader has not taken
    /// yet: the handler writes only when there is none, so the pipe never
    /// fills and its `write` never fails (nor sets `errno`).
    #[cfg(sigaction_abi)]
    static WOKEN: AtomicBool = AtomicBool::new(false);

    /// The signal handler.
    #[cfg(sigaction_abi)]
    #[allow(unsafe_code)]
    extern "C" fn on_signal(sig: c_int) {
        // SAFETY: `errno_location` returns this thread's `errno` slot, valid
        // for the thread's life; the handler saves it and puts it back, so
        // the `write` below cannot clobber the interrupted code's errno.
        // (DragonFly has no such function to call; there the one-byte
        // `write` below cannot fail, see `WOKEN`.)
        #[cfg(not(target_os = "dragonfly"))]
        let saved = unsafe { *errno_location() };
        if let Ok(i) = usize::try_from(sig)
            && i < NSIG
        {
            PENDING[i].fetch_add(1, Ordering::AcqRel);
        }
        let fd = WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 && !WOKEN.swap(true, Ordering::AcqRel) {
            let byte = sig as u8;
            // SAFETY: `write(2)` is async-signal-safe (POSIX lists it); it
            // reads one byte from a live local. The descriptor is a
            // non-blocking socket kept open for the process's life, holding
            // at most this byte (`WOKEN`), so the call neither blocks nor
            // fails.
            let _ = unsafe { write(fd, (&raw const byte).cast::<c_void>(), 1) };
        }
        // SAFETY: as above.
        #[cfg(not(target_os = "dragonfly"))]
        unsafe {
            *errno_location() = saved;
        }
    }

    /// Creates the self-pipe and its reader thread, once per process.
    #[cfg(sigaction_abi)]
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
                            Ok(_) => {
                                // (Re-armed before the counters are read: a
                                // signal from now on writes again.)
                                WOKEN.store(false, Ordering::Release);
                                super::deliver();
                            }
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

    /// The dispositions replaced by a JS listener's handler, to put back.
    #[cfg(sigaction_abi)]
    static SAVED: Mutex<[Option<SigAction>; NSIG]> = Mutex::new([None; NSIG]);

    #[cfg(sigaction_abi)]
    fn os_error() -> SysError {
        let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(22);
        super::errno_code(raw)
    }

    /// `sig`'s slot in the per-signal tables, when it is a signal number.
    #[cfg(sigaction_abi)]
    fn slot_of(sig: i32) -> Option<usize> {
        usize::try_from(sig).ok().filter(|&s| s > 0 && s < NSIG)
    }

    /// Sets `sig`'s disposition to `act`, returning the one it had.
    #[cfg(sigaction_abi)]
    #[allow(unsafe_code)]
    fn set_action(sig: i32, act: &SigAction) -> Result<SigAction, SysError> {
        let mut old = SigAction::new(SIG_DFL, 0);
        // SAFETY: `sigaction` reads one `struct sigaction` from `act` and
        // writes one to `old`, both live values of this platform's layout
        // (`abi`). A handler it installs is `on_signal`, which is
        // async-signal-safe. SIGKILL / SIGSTOP are refused with EINVAL.
        if unsafe { sigaction(sig, act, &raw mut old) } != 0 {
            return Err(os_error());
        }
        Ok(old)
    }

    /// `sig`'s current disposition.
    #[cfg(sigaction_abi)]
    #[allow(unsafe_code)]
    fn get_action(sig: i32) -> Option<SigAction> {
        let mut old = SigAction::new(SIG_DFL, 0);
        // SAFETY: with a null `act`, `sigaction` only writes the current
        // `struct sigaction` (this platform's layout) to the live `old`.
        (unsafe { sigaction(sig, core::ptr::null(), &raw mut old) } == 0).then_some(old)
    }

    /// Our handler, as an action.
    #[cfg(sigaction_abi)]
    fn handling() -> SigAction {
        SigAction::new(on_signal as extern "C" fn(c_int) as usize, SA_RESTART)
    }

    /// Installs the handler for `sig` (a JS listener wants it).
    #[cfg(sigaction_abi)]
    pub(super) fn start(sig: i32) -> Result<(), SysError> {
        let Some(slot) = slot_of(sig) else {
            return Err(super::EINVAL);
        };
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        if saved[slot].is_none() {
            if !ensure_pipe() {
                return Err((-24, "EMFILE"));
            }
            saved[slot] = Some(set_action(sig, &handling())?);
        }
        super::WATCHED[slot].store(true, Ordering::Release);
        Ok(())
    }

    /// Puts back the disposition `sig` had before [`start`].
    #[cfg(sigaction_abi)]
    pub(super) fn stop(sig: i32) {
        let Some(slot) = slot_of(sig) else {
            return;
        };
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        super::WATCHED[slot].store(false, Ordering::Release);
        if let Some(old) = saved[slot].take() {
            let _ = set_action(sig, &old);
        }
    }

    /// Node's startup reset: each of signals 1–31 the process inherited as
    /// ignored goes back to its default (SIGKILL / SIGSTOP cannot be
    /// touched; a handler someone installed is left alone), and SIGPIPE /
    /// SIGXFSZ are ignored (a write fails with `EPIPE` / `EFBIG` rather than
    /// killing the process).
    #[cfg(sigaction_abi)]
    pub(super) fn reset_inherited() {
        let ignored = [super::number("SIGPIPE"), super::number("SIGXFSZ")];
        for sig in 1..32 {
            if ignored.contains(&Some(sig)) {
                let _ = set_action(sig, &SigAction::new(SIG_IGN, 0));
            } else if get_action(sig).is_some_and(|a| a.handler == SIG_IGN) {
                let _ = set_action(sig, &SigAction::new(SIG_DFL, 0));
            }
        }
    }

    /// Puts our handler in for each of `sigs` whose disposition is the
    /// default, so its delivery can write buffered stdout out before the
    /// default action ([`super::die_of`]). A signal a JS listener holds
    /// gets it as the disposition to go back to.
    #[cfg(sigaction_abi)]
    pub(super) fn guard_fatal(sigs: &[i32]) {
        if !ensure_pipe() {
            return;
        }
        let mut saved = SAVED.lock().unwrap_or_else(PoisonError::into_inner);
        for &sig in sigs {
            let Some(slot) = slot_of(sig) else {
                continue;
            };
            match &mut saved[slot] {
                Some(old) if old.handler == SIG_DFL => *old = handling(),
                Some(_) => continue,
                None => {
                    if get_action(sig).is_none_or(|a| a.handler != SIG_DFL)
                        || set_action(sig, &handling()).is_err()
                    {
                        continue;
                    }
                }
            }
            super::FATAL[slot].store(true, Ordering::Release);
        }
    }

    /// Ends the process by `sig`'s default action: the default disposition
    /// back, then the signal again (`kill` to this process).
    #[cfg(sigaction_abi)]
    pub(super) fn raise_default(sig: i32) {
        let _ = set_action(sig, &SigAction::new(SIG_DFL, 0));
        let _ = send(std::process::id() as i32, sig);
    }

    // ---- Unix without a known `struct sigaction` layout: adding a
    // listener fails (`ENOSYS`, which `process.on` reports as
    // `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`); `kill` still works.

    #[cfg(not(sigaction_abi))]
    pub(super) fn start(_sig: i32) -> Result<(), SysError> {
        Err((-38, "ENOSYS"))
    }
    #[cfg(not(sigaction_abi))]
    pub(super) fn stop(_sig: i32) {}
    #[cfg(not(sigaction_abi))]
    pub(super) fn reset_inherited() {}
    #[cfg(not(sigaction_abi))]
    pub(super) fn guard_fatal(_sigs: &[i32]) {}

    /// `kill(pid, sig)`.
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

/// `signalWatch(onSignals)` — routes signals to `onSignals(signums)`,
/// called on this (the main) thread's loop with each batch's deliveries in
/// order (a signal delivered twice is in it twice).
fn signal_watch(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let cb = cx.persist(arg(args, 0));
    let sender = super::timers::open_source_job_as(cx, "SIGNALWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(batch) = b.downcast::<Vec<(i32, u32)>>() else {
                return Ok(None);
            };
            let mut list = Vec::new();
            for &(sig, n) in batch.iter() {
                for _ in 0..n {
                    list.push(NanBox::number(f64::from(sig)));
                }
            }
            if list.is_empty() {
                return Ok(None);
            }
            let list = cx.new_array(list);
            let f = cx.persistent(cb);
            // (Called by the loop, as a job that may collect.)
            Ok(Some(super::timers::JobCall::new(f, alloc::vec![list])))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(None)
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
