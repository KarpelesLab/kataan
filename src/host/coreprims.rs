//! Native primitives behind `node:console`'s `Console`, `node:tty` and
//! `node:v8` (`src/host/js/{console,tty,v8}.js`), added to the host object
//! of [`super::nodelib::install`].
//!
//! **Terminals.** Whether a standard stream is a terminal comes from
//! `std::io::IsTerminal`. Its window size and raw mode have no portable std
//! API, so they are platform calls, each in a scoped `#[allow(unsafe_code)]`
//! with its SAFETY argument (as the CLI's `getrlimit` call does):
//!
//! - Unix: `ioctl(fd, TIOCGWINSZ)` for the size, `tcgetattr` / `tcsetattr`
//!   for raw mode (libuv's raw mode: no echo, no line buffering, no signal
//!   keys, output processing kept), on Linux and the Apple / BSD layouts
//!   whose `termios` this file knows;
//! - Windows: `GetConsoleScreenBufferInfo` for the size,
//!   `GetConsoleMode` / `SetConsoleMode` for raw mode.
//!
//! Elsewhere, or when the call fails, the size falls back to the `COLUMNS`
//! / `LINES` environment variables, and raw mode reports `ENOTSUP`.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// The standard stream number `v` is (0, 1 or 2), if it is one.
fn std_fd(cx: &mut Ctx<'_>, v: NanBox) -> Option<i32> {
    let n = cx.to_number(v).ok()?;
    (n == 0.0 || n == 1.0 || n == 2.0).then_some(n as i32)
}

/// Whether standard stream `fd` is a terminal.
fn is_tty(fd: i32) -> bool {
    use std::io::IsTerminal;
    match fd {
        0 => std::io::stdin().is_terminal(),
        1 => std::io::stdout().is_terminal(),
        2 => std::io::stderr().is_terminal(),
        _ => false,
    }
}

/// `COLUMNS` / `LINES`, when both are positive numbers.
fn env_size() -> Option<(u16, u16)> {
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|&n| n > 0)
    };
    Some((get("COLUMNS")?, get("LINES")?))
}

#[cfg(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ),
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
mod term {
    //! The Unix terminal calls.
    use core::ffi::{c_int, c_ulong};
    use std::sync::Mutex;

    #[cfg(target_os = "linux")]
    const TIOCGWINSZ: c_ulong = 0x5413;
    #[cfg(not(target_os = "linux"))]
    const TIOCGWINSZ: c_ulong = 0x4008_7468;

    #[repr(C)]
    #[derive(Default)]
    struct WinSize {
        row: u16,
        col: u16,
        xpixel: u16,
        ypixel: u16,
    }

    /// Room for the platform's `struct termios` (60 bytes on Linux, 72 on
    /// the Apple and BSD layouts), aligned for its widest field.
    #[repr(C, align(8))]
    #[derive(Clone, Copy)]
    struct Termios([u8; 128]);

    // (Declarations only: each call site states its own SAFETY.)
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
        fn tcgetattr(fd: c_int, t: *mut Termios) -> c_int;
        fn tcsetattr(fd: c_int, action: c_int, t: *const Termios) -> c_int;
    }

    /// `(columns, rows)` of the terminal on `fd`.
    #[allow(unsafe_code)]
    pub(super) fn window_size(fd: i32) -> Option<(u16, u16)> {
        let mut ws = WinSize::default();
        // SAFETY: TIOCGWINSZ writes one `struct winsize` (four `unsigned
        // short`s, the layout of `WinSize`) through the pointer, which
        // points at a live, writable `WinSize`; on a non-terminal it fails
        // without writing.
        let r = unsafe { ioctl(fd, TIOCGWINSZ, &raw mut ws) };
        (r == 0 && ws.col > 0 && ws.row > 0).then_some((ws.col, ws.row))
    }

    /// The flag words' offsets and widths, and the flag bits raw mode
    /// changes, of this platform's `termios`.
    #[cfg(target_os = "linux")]
    mod layout {
        pub(super) const WORD: usize = 4;
        pub(super) const CC: usize = 17;
        pub(super) const VMIN: usize = 6;
        pub(super) const VTIME: usize = 5;
        pub(super) const IFLAG_OFF: u64 = 0o2 | 0o400 | 0o20 | 0o40 | 0o2000;
        pub(super) const ONLCR: u64 = 0o4;
        pub(super) const CS8: u64 = 0o60;
        pub(super) const LFLAG_OFF: u64 = 0o10 | 0o2 | 0o100000 | 0o1;
    }
    #[cfg(not(target_os = "linux"))]
    mod layout {
        /// `tcflag_t`: `unsigned long` on Apple platforms, `unsigned int`
        /// on the BSDs.
        #[cfg(target_vendor = "apple")]
        pub(super) const WORD: usize = core::mem::size_of::<core::ffi::c_ulong>();
        #[cfg(not(target_vendor = "apple"))]
        pub(super) const WORD: usize = 4;
        pub(super) const CC: usize = 4 * WORD;
        pub(super) const VMIN: usize = 16;
        pub(super) const VTIME: usize = 17;
        pub(super) const IFLAG_OFF: u64 = 0x2 | 0x100 | 0x10 | 0x20 | 0x200;
        pub(super) const ONLCR: u64 = 0x2;
        pub(super) const CS8: u64 = 0x300;
        pub(super) const LFLAG_OFF: u64 = 0x8 | 0x100 | 0x400 | 0x80;
    }

    fn word(t: &Termios, i: usize) -> u64 {
        let at = i * layout::WORD;
        let mut b = [0u8; 8];
        b[..layout::WORD].copy_from_slice(&t.0[at..at + layout::WORD]);
        if layout::WORD == 4 {
            u64::from(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        } else {
            u64::from_ne_bytes(b)
        }
    }

    fn set_word(t: &mut Termios, i: usize, v: u64) {
        let at = i * layout::WORD;
        if layout::WORD == 4 {
            t.0[at..at + 4].copy_from_slice(&(v as u32).to_ne_bytes());
        } else {
            t.0[at..at + 8].copy_from_slice(&v.to_ne_bytes());
        }
    }

    /// Each fd's mode before raw mode, to restore.
    static SAVED: Mutex<[Option<Termios>; 3]> = Mutex::new([None; 3]);

    #[allow(unsafe_code)]
    fn get(fd: i32) -> Result<Termios, i32> {
        let mut t = Termios([0; 128]);
        // SAFETY: `tcgetattr` writes one `struct termios` through the
        // pointer; `Termios` is larger than it on every platform this module
        // builds for, suitably aligned, and live.
        if unsafe { tcgetattr(fd, &raw mut t) } == 0 {
            Ok(t)
        } else {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(25))
        }
    }

    #[allow(unsafe_code)]
    fn set(fd: i32, t: &Termios) -> Result<(), i32> {
        // SAFETY: `tcsetattr` reads one `struct termios` from the pointer,
        // which points at a live `Termios` filled by `tcgetattr` (and only
        // its flag words / control characters changed since).
        if unsafe { tcsetattr(fd, 0, t) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(25))
        }
    }

    /// Switches the terminal on `fd` (0..=2) into or out of raw mode; the
    /// error is an errno.
    pub(super) fn set_raw(fd: i32, raw: bool) -> Result<(), i32> {
        let slot = fd as usize;
        let mut saved = SAVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !raw {
            return match saved[slot].take() {
                Some(orig) => set(fd, &orig),
                None => Ok(()),
            };
        }
        let orig = get(fd)?;
        let mut t = orig;
        let w = word(&t, 0) & !layout::IFLAG_OFF;
        set_word(&mut t, 0, w);
        let w = word(&t, 1) | layout::ONLCR;
        set_word(&mut t, 1, w);
        let w = word(&t, 2) | layout::CS8;
        set_word(&mut t, 2, w);
        let w = word(&t, 3) & !layout::LFLAG_OFF;
        set_word(&mut t, 3, w);
        t.0[layout::CC + layout::VMIN] = 1;
        t.0[layout::CC + layout::VTIME] = 0;
        set(fd, &t)?;
        if saved[slot].is_none() {
            saved[slot] = Some(orig);
        }
        Ok(())
    }

    /// Restores every terminal left in raw mode.
    pub(super) fn reset() {
        let mut saved = SAVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (fd, s) in saved.iter_mut().enumerate() {
            if let Some(orig) = s.take() {
                let _ = set(fd as i32, &orig);
            }
        }
    }
}

#[cfg(windows)]
mod term {
    //! The Windows console calls.
    use core::ffi::c_void;
    use std::sync::Mutex;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct SmallRect {
        left: i16,
        top: i16,
        right: i16,
        bottom: i16,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ScreenBufferInfo {
        size: Coord,
        cursor: Coord,
        attributes: u16,
        window: SmallRect,
        max_window: Coord,
    }

    // (Declarations only: each call site states its own SAFETY.)
    #[allow(unsafe_code)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetConsoleScreenBufferInfo(h: *mut c_void, info: *mut ScreenBufferInfo) -> i32;
        fn GetConsoleMode(h: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: *mut c_void, mode: u32) -> i32;
    }

    #[allow(unsafe_code)]
    fn std_handle(fd: i32) -> *mut c_void {
        // STD_INPUT_HANDLE / STD_OUTPUT_HANDLE / STD_ERROR_HANDLE.
        let which = (-10 - fd) as u32;
        // SAFETY: `GetStdHandle` takes a constant and returns a handle (or
        // null / INVALID_HANDLE_VALUE); it touches no memory of ours.
        unsafe { GetStdHandle(which) }
    }

    #[allow(unsafe_code)]
    pub(super) fn window_size(fd: i32) -> Option<(u16, u16)> {
        let h = std_handle(fd);
        let mut info = ScreenBufferInfo::default();
        // SAFETY: the call writes one CONSOLE_SCREEN_BUFFER_INFO (the
        // layout of `ScreenBufferInfo`) through the pointer, which points at
        // a live one; an invalid handle makes it fail without writing.
        let ok = unsafe { GetConsoleScreenBufferInfo(h, &raw mut info) } != 0;
        let cols = i32::from(info.window.right) - i32::from(info.window.left) + 1;
        let rows = i32::from(info.window.bottom) - i32::from(info.window.top) + 1;
        (ok && cols > 0 && rows > 0).then_some((cols as u16, rows as u16))
    }

    static SAVED: Mutex<[Option<u32>; 3]> = Mutex::new([None; 3]);

    #[allow(unsafe_code)]
    fn set_mode(fd: i32, mode: u32) -> Result<(), i32> {
        // SAFETY: `SetConsoleMode` takes the handle and a flag word by value.
        if unsafe { SetConsoleMode(std_handle(fd), mode) } != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(1))
        }
    }

    #[allow(unsafe_code)]
    pub(super) fn set_raw(fd: i32, raw: bool) -> Result<(), i32> {
        const PROCESSED_INPUT: u32 = 0x1;
        const LINE_INPUT: u32 = 0x2;
        const ECHO_INPUT: u32 = 0x4;
        const VIRTUAL_TERMINAL_INPUT: u32 = 0x200;
        let slot = fd as usize;
        let mut saved = SAVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !raw {
            return match saved[slot].take() {
                Some(orig) => set_mode(fd, orig),
                None => Ok(()),
            };
        }
        let mut mode = 0u32;
        // SAFETY: `GetConsoleMode` writes one DWORD through the pointer,
        // which points at a live `u32`.
        if unsafe { GetConsoleMode(std_handle(fd), &raw mut mode) } == 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(1));
        }
        let rawm = (mode & !(PROCESSED_INPUT | LINE_INPUT | ECHO_INPUT)) | VIRTUAL_TERMINAL_INPUT;
        set_mode(fd, rawm)?;
        if saved[slot].is_none() {
            saved[slot] = Some(mode);
        }
        Ok(())
    }

    pub(super) fn reset() {
        let mut saved = SAVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (fd, s) in saved.iter_mut().enumerate() {
            if let Some(orig) = s.take() {
                let _ = set_mode(fd as i32, orig);
            }
        }
    }
}

#[cfg(not(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "riscv64",
            target_arch = "loongarch64",
            target_arch = "s390x"
        )
    ),
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    windows
)))]
mod term {
    //! No terminal calls on this platform.
    pub(super) fn window_size(_fd: i32) -> Option<(u16, u16)> {
        None
    }
    pub(super) fn set_raw(_fd: i32, _raw: bool) -> Result<(), i32> {
        Err(95)
    }
    pub(super) fn reset() {}
}

/// Restores any standard stream a script left in raw mode (before the
/// process exits).
pub(crate) fn reset_terminal() {
    term::reset();
}

/// Adds the primitives to the host object `h`.
pub(super) fn install(interp: &mut Interp, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 4] = [
        // `console.table`'s text for `(data, properties)`, or `null` when
        // `data` is not tabular.
        ("consoleTable", 2, |cx, args| {
            Ok(
                match super::inspect::table(cx, arg(args, 0), arg(args, 1))? {
                    Some(t) => cx.string(&t),
                    None => NanBox::null(),
                },
            )
        }),
        // `tty.isatty(fd)`: only the standard streams can be terminals here
        // (other descriptors are the host's own file ids).
        ("ttyIsatty", 1, |cx, args| {
            let fd = std_fd(cx, arg(args, 0));
            Ok(NanBox::boolean(fd.is_some_and(is_tty)))
        }),
        // `[columns, rows]` of the terminal on standard stream `fd`, or
        // `undefined`.
        ("ttyWindowSize", 1, |cx, args| {
            let Some(fd) = std_fd(cx, arg(args, 0)) else {
                return Ok(NanBox::undefined());
            };
            let size = if is_tty(fd) {
                term::window_size(fd).or_else(env_size)
            } else {
                None
            };
            Ok(match size {
                Some((c, r)) => cx.new_array(alloc::vec![
                    NanBox::number(f64::from(c)),
                    NanBox::number(f64::from(r)),
                ]),
                None => NanBox::undefined(),
            })
        }),
        // Raw mode on (`true`) / off for standard stream `fd`: 0, or the
        // errno of the failure.
        ("ttySetRawMode", 2, |cx, args| {
            let Some(fd) = std_fd(cx, arg(args, 0)) else {
                return Ok(NanBox::number(9.0));
            };
            let raw = cx.to_boolean(arg(args, 1));
            Ok(NanBox::number(match term::set_raw(fd, raw) {
                Ok(()) => 0.0,
                Err(e) => f64::from(e),
            }))
        }),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
    // `[live objects, heap slots]`, for `v8.getHeapStatistics()`.
    let v = interp.register_fn("heapCounts", 0, |cx, _t, _args| {
        let (live, slots) = {
            let realm = cx.interp_mut().realm();
            (realm.object_count(), realm.heap_high_water())
        };
        Ok(cx.new_array(alloc::vec![
            NanBox::number(live as f64),
            NanBox::number(slots as f64),
        ]))
    });
    interp.realm_mut().set_property(h, "heapCounts", v);
}
