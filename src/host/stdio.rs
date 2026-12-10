//! Streaming process stdio for the CLI (ROADMAP §4.5).
//!
//! By default the host captures program output in the interpreter
//! (`Interp::output`), which suits embedders and tests. A command-line
//! runtime instead calls [`enable_streaming`]: from then on `console.log`,
//! `process.stdout.write` and `fs.writeSync(1, …)` go to the real stdout as
//! they happen, and `console.error` / `console.warn` / `process.stderr` to
//! the real stderr.
//!
//! - On a **terminal**, every write is written through at once (as Node
//!   writes to a TTY).
//! - On a **pipe or file**, writes collect in a buffer that a background
//!   flusher thread writes out within a couple of milliseconds — so output
//!   streams while the program runs, yet a tight `console.log` loop costs one
//!   `write(2)` per batch rather than per line. A buffer past 1 MiB is
//!   written by the writer itself (backpressure, as a blocking pipe would).
//!   The flusher starts with the first write, so a program that prints
//!   nothing never pays for the thread.
//!
//! Stderr is written through immediately, after first flushing what is
//! buffered for stdout, so the two interleave in program order.
//! [`flush`] runs before the process exits or hands its stdio to a child,
//! and — in the CLI, on Unix — before a signal's default action ends the
//! process (`signals::cli_startup`), so no output written before the signal
//! is lost (Node writes to pipes and files synchronously).

#[cfg(feature = "std")]
pub use imp::{enable_streaming, flush, is_streaming, stdout_is_tty, write_stderr, write_stdout};

#[cfg(feature = "std")]
mod imp {
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::io::{IsTerminal, Write};
    use std::sync::{Condvar, Mutex, MutexGuard, Once};
    use std::time::Duration;

    /// Past this many buffered bytes the writer flushes synchronously.
    const HIGH_WATER: usize = 1 << 20;
    /// How long the flusher lets output accumulate before writing it.
    const LINGER: Duration = Duration::from_millis(2);

    static STREAMING: AtomicBool = AtomicBool::new(false);
    static TTY: AtomicBool = AtomicBool::new(false);
    /// The not-yet-written stdout bytes.
    static BUF: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    /// Signalled when `BUF` goes from empty to non-empty.
    static READY: Condvar = Condvar::new();
    /// Serialises the actual writes, so batches reach the fd in order.
    static IO: Mutex<()> = Mutex::new(());
    /// Starts the flusher thread (on the first buffered write).
    static FLUSHER: Once = Once::new();

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Switches the host's stdio to streaming mode (idempotent).
    pub fn enable_streaming() {
        if STREAMING.swap(true, Ordering::AcqRel) {
            return;
        }
        let tty = std::io::stdout().is_terminal();
        TTY.store(tty, Ordering::Release);
    }

    /// Whether [`enable_streaming`] was called.
    #[must_use]
    pub fn is_streaming() -> bool {
        STREAMING.load(Ordering::Acquire)
    }

    /// Whether the process stdout is a terminal (as of [`enable_streaming`]).
    #[must_use]
    pub fn stdout_is_tty() -> bool {
        TTY.load(Ordering::Acquire)
    }

    fn flusher() {
        loop {
            {
                let mut b = lock(&BUF);
                while b.is_empty() {
                    b = READY
                        .wait(b)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            std::thread::sleep(LINGER);
            flush();
        }
    }

    /// Writes `bytes` to stdout (see the module docs for the policy).
    pub fn write_stdout(bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if TTY.load(Ordering::Relaxed) {
            let _io = lock(&IO);
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(bytes);
            let _ = out.flush();
            return;
        }
        FLUSHER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("kataan-stdout".into())
                .spawn(flusher);
            // (A signal that kills the process writes the buffer out first.)
            #[cfg(feature = "module")]
            crate::host::signals::guard_buffered_output();
        });
        let mut b = lock(&BUF);
        let was_empty = b.is_empty();
        b.extend_from_slice(bytes);
        if b.len() >= HIGH_WATER {
            drop(b);
            flush();
        } else if was_empty {
            READY.notify_one();
        }
    }

    /// Writes `bytes` to stderr, after flushing buffered stdout.
    pub fn write_stderr(bytes: &[u8]) {
        flush();
        let _io = lock(&IO);
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(bytes);
        let _ = err.flush();
    }

    /// Writes out everything buffered for stdout now.
    pub fn flush() {
        let _io = lock(&IO);
        let data = core::mem::take(&mut *lock(&BUF));
        let mut out = std::io::stdout().lock();
        if !data.is_empty() {
            let _ = out.write_all(&data);
        }
        let _ = out.flush();
    }
}
