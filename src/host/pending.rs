//! Off-thread host I/O completing into the event loop.
//!
//! Blocking work (a `fetch`'s network transfer) runs on a worker thread; the
//! worker never touches the interpreter. Instead it posts **completions** —
//! `Send` closures that run on the loop's thread with `&mut Interp` — through
//! an [`IoHandle`]. Each handle counts as one pending operation until it is
//! finished (or dropped, e.g. by a panicking worker), and
//! [`timers::run_event_loop`](super::timers::run_event_loop) keeps the process
//! alive while any operation is pending: completions arrive on the loop's
//! own event channel (its poll phase), next to timers and event sources.
//!
//! The pending count lives in the loop's per-thread store, which
//! [`timers::install`](super::timers::install) resets, so completions minted
//! for one interpreter never run on another.

pub(crate) use super::timers::Completion;
use super::timers::IoSender;

/// The worker side of one pending operation. `Send`: move it into the thread.
pub(crate) struct IoHandle {
    tx: IoSender,
    finished: bool,
}

impl IoHandle {
    /// Queue an intermediate completion (the operation stays pending).
    pub(crate) fn post(&self, run: Completion) {
        self.tx.send(Some(run), false);
    }

    /// Queue the final completion and retire the operation.
    pub(crate) fn finish(mut self, run: Completion) {
        self.finished = true;
        self.tx.send(Some(run), true);
    }
}

impl Drop for IoHandle {
    fn drop(&mut self) {
        if !self.finished {
            self.tx.send(None, true);
        }
    }
}

/// Register a new pending operation on this thread's loop.
pub(crate) fn begin() -> IoHandle {
    IoHandle {
        tx: super::timers::io_begin(),
        finished: false,
    }
}
