//! Off-thread host I/O completing into the event loop.
//!
//! Blocking work (a `fetch`'s network transfer) runs on a worker thread; the
//! worker never touches the interpreter. Instead it posts **completions** —
//! `Send` closures that run on the loop's thread with `&mut Interp` — through
//! an [`IoHandle`]. Each handle counts as one pending operation until it is
//! finished (or dropped, e.g. by a panicking worker), and
//! [`timers::run_event_loop`](super::timers::run_event_loop) keeps the process
//! alive while any operation is pending, sleeping on the completion channel
//! (bounded by the next timer's delay) instead of spinning.
//!
//! The queue is per thread (the engine is single-threaded) and is reset by
//! [`reset`], which host installers call so completions minted for one
//! interpreter never run on another.

use alloc::boxed::Box;
use core::cell::RefCell;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use crate::nbexec::{ExecError, Interp};

/// Work to run on the event-loop thread.
pub(crate) type Completion = Box<dyn FnOnce(&mut Interp) -> Result<(), ExecError> + Send>;

/// A message from a worker: a completion, and whether it is the operation's
/// last (which retires it from the pending count).
struct Msg {
    run: Option<Completion>,
    last: bool,
}

struct Queue {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pending: usize,
}

impl Queue {
    fn new() -> Self {
        let (tx, rx) = channel();
        Queue { tx, rx, pending: 0 }
    }
}

std::thread_local! {
    static QUEUE: RefCell<Queue> = RefCell::new(Queue::new());
}

/// Drop every queued completion and pending count (a fresh interpreter).
pub(crate) fn reset() {
    QUEUE.with(|q| *q.borrow_mut() = Queue::new());
}

/// The worker side of one pending operation. `Send`: move it into the thread.
pub(crate) struct IoHandle {
    tx: Sender<Msg>,
    finished: bool,
}

impl IoHandle {
    /// Queue an intermediate completion (the operation stays pending).
    pub(crate) fn post(&self, run: Completion) {
        let _ = self.tx.send(Msg {
            run: Some(run),
            last: false,
        });
    }

    /// Queue the final completion and retire the operation.
    pub(crate) fn finish(mut self, run: Completion) {
        self.finished = true;
        let _ = self.tx.send(Msg {
            run: Some(run),
            last: true,
        });
    }
}

impl Drop for IoHandle {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.tx.send(Msg {
                run: None,
                last: true,
            });
        }
    }
}

/// Register a new pending operation on this thread's loop.
pub(crate) fn begin() -> IoHandle {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        q.pending += 1;
        IoHandle {
            tx: q.tx.clone(),
            finished: false,
        }
    })
}

/// Whether any operation is still pending.
pub(crate) fn has_pending() -> bool {
    QUEUE.with(|q| q.borrow().pending > 0)
}

/// Take one message: without blocking (`None`), or waiting up to `wait`
/// (`Some(None)` = forever).
fn take(wait: Option<Option<Duration>>) -> Option<Msg> {
    QUEUE.with(|q| {
        let q = q.borrow();
        match wait {
            None => q.rx.try_recv().ok(),
            Some(None) => q.rx.recv().ok(),
            Some(Some(d)) => match q.rx.recv_timeout(d) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
            },
        }
    })
}

fn run(interp: &mut Interp, msg: Msg) -> Result<(), ExecError> {
    if msg.last {
        QUEUE.with(|q| {
            let mut q = q.borrow_mut();
            q.pending = q.pending.saturating_sub(1);
        });
    }
    match msg.run {
        Some(f) => f(interp),
        None => Ok(()),
    }
}

/// Run every completion that is ready now. Returns whether any ran.
///
/// # Errors
/// The first error a completion returns (an uncaught exception).
pub(crate) fn poll(interp: &mut Interp) -> Result<bool, ExecError> {
    let mut ran = false;
    while let Some(m) = take(None) {
        ran = true;
        run(interp, m)?;
    }
    Ok(ran)
}

/// Block until a completion arrives (at most `timeout`, if given), run it and
/// anything else already queued. Returns whether any ran. Returns at once when
/// nothing is pending.
///
/// # Errors
/// The first error a completion returns (an uncaught exception).
pub(crate) fn wait(interp: &mut Interp, timeout: Option<Duration>) -> Result<bool, ExecError> {
    if !has_pending() {
        return Ok(false);
    }
    let Some(m) = take(Some(timeout)) else {
        return Ok(false);
    };
    run(interp, m)?;
    poll(interp)?;
    Ok(true)
}
