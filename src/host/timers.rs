//! §4.1 — the event loop & timer scheduling (`ROADMAP.md` §4.1).
//!
//! This is the **macrotask / timer / I/O** layer of the host runtime, built
//! entirely on the §4.0 embedding API ([`Interp::register_global_fn`], `Ctx`,
//! and the `Ctx::persist` / [`Interp::persistent`] /
//! [`Interp::release_persistent`] handle-scope so a moving GC cannot drop a
//! pinned callback). The engine already owns a Promise **microtask** queue;
//! here we add:
//!
//! * `setTimeout` / `setInterval` / `setImmediate` (returning a numeric id) and
//!   `clearTimeout` / `clearInterval` / `clearImmediate` (cancel by id),
//! * `queueMicrotask` (enqueues onto the engine's existing promise-job queue via
//!   `Promise.resolve().then(cb)` — the same queue promise reactions use),
//! * `process.nextTick` (a separate queue drained *before* microtasks each turn),
//! * `AbortController` / `AbortSignal` (with `AbortSignal.timeout` / `.abort`),
//! * **event sources** ([`open_source`], [`spawn_blocking`]): work running on
//!   other threads (file I/O on a small pool, child processes, watchers, an
//!   embedder's own network code) completes *into* the loop, whose thread runs
//!   the JavaScript callbacks,
//!
//! and the drain loop [`run_event_loop`].
//!
//! # The loop model
//!
//! A `TimerStore` lives in a thread-local (the engine is single-threaded, so a
//! thread-local is a natural side table keyed by the running thread's `Interp`).
//! Each scheduled callback and its extra arguments are pinned with
//! `Ctx::persist`, so the store holds only stable `u32` persistent-handle
//! indices — never a bare `NanBox` the GC could relocate.
//!
//! Time is real (a monotonic clock): [`run_event_loop`] turns like Node's
//! loop, one iteration being
//!
//! 1. **timers** — every timer due by the iteration's (cached) loop time, in
//!    due order;
//! 2. **poll** — wait for an event from a source (no longer than until the
//!    next timer is due; not at all when immediates are pending), then run
//!    the callbacks of every event that arrived;
//! 3. **check** — the `setImmediate` callbacks queued before this phase began.
//!
//! After every callback, the `process.nextTick` queue and then the microtask
//! queue run to a joint fixpoint (nextTick first). The loop ends when no
//! *ref'd* timer, immediate or source is left (`unref` lets a program exit
//! with a timer or watcher still pending, as in Node). Every callback is
//! invoked through the engine's own call path, so the engine's
//! `max_call_depth` limit guard applies unchanged.
//!
//! # Event sources (for host modules)
//!
//! [`open_source`] registers a handler that runs on the loop thread and
//! returns a [`LoopSender`] that any thread may use to [`LoopSender::send`]
//! payloads to it. The source keeps the loop alive (while ref'd, see
//! [`set_source_ref`]) until every clone of its sender is dropped, after which
//! the handler sees [`SourceEvent::Closed`] once and is dropped, or until the
//! loop thread calls [`close_source`]. [`spawn_blocking`] is the one-shot form:
//! run a closure on the I/O pool, then a completion on the loop thread.

use crate::nbexec::{ExecError, Interp};

#[cfg(all(feature = "std", feature = "module"))]
pub(crate) use imp::install_async;
#[cfg(feature = "std")]
pub(crate) use imp::{
    Completion, IoSender, enable_node_handles, io_begin, rejection_hook, set_rejection_hook,
};
#[cfg(feature = "std")]
pub use imp::{
    HandlerResult, JobCall, LoopSender, SourceEvent, close_source, handle_uncaught, is_alive,
    open_source, open_source_as, open_source_in, open_source_job, open_source_job_as,
    refresh_timer, restore_with_timers, run_ticks, set_next_timer_resource, set_source_ref,
    set_timer_ref, set_virtual_time, snapshot_with_timers, spawn_blocking, spawn_blocking_as,
    spawn_blocking_in, spawn_pool, timer_has_ref, update_loop_time,
};

/// Ends the process with `code`, as `std::process::exit` does, first
/// telling the thread-local destructors that still run that the process is
/// going away. On Windows the exit runs this thread's destructors after the
/// OS has killed every other thread, possibly mid-way through holding a
/// lock: an event source's sender closing then must not wake the loop (its
/// channel's lock may be held by a dead thread, and the loop is ending
/// anyway).
#[cfg(feature = "std")]
pub fn exit_process(code: i32) -> ! {
    imp::PROCESS_EXITING.store(true, core::sync::atomic::Ordering::SeqCst);
    // (A terminal `tty.ReadStream#setRawMode` left raw is restored, as
    // Node's exit does.)
    #[cfg(feature = "module")]
    super::coreprims::reset_terminal();
    // (A forked child's channel to its parent closes gracefully, so the
    // messages it sent last are not lost to a reset.)
    #[cfg(feature = "module")]
    super::child::close_parent_channel_for_exit();
    std::process::exit(code)
}

/// Installs the timer / event-loop globals (and `AbortController` /
/// `AbortSignal`, `process.nextTick`) into `interp`. Additive: an existing
/// `process` object is extended, not replaced.
pub fn install(interp: &mut Interp) {
    #[cfg(feature = "std")]
    {
        imp::install(interp);
        imp::install_abort(interp);
    }
    #[cfg(not(feature = "std"))]
    let _ = interp;
}

/// [`install`] without `AbortController` / `AbortSignal` (which
/// [`install_abort`] adds): the CLI installs those on first use
/// (`super::lazy`).
#[cfg(feature = "std")]
pub(crate) fn install_without_abort(interp: &mut Interp) {
    imp::install(interp);
}

/// Defines the `AbortController` / `AbortSignal` globals.
#[cfg(feature = "std")]
pub(crate) fn install_abort(interp: &mut Interp) {
    imp::install_abort(interp);
}

/// Runs the host event loop until nothing ref'd is left: nextTick jobs and
/// microtasks after every callback; timers by the real clock; I/O completions
/// from event sources; `setImmediate` callbacks. Intervals are rescheduled; a
/// runaway (never-cleared) interval is bounded by an internal safety cap.
///
/// # Errors
/// Propagates the first uncaught [`ExecError`] a callback throws (mirroring an
/// uncaught exception aborting the loop).
pub fn run_event_loop(interp: &mut Interp) -> Result<(), ExecError> {
    #[cfg(feature = "std")]
    {
        imp::run_event_loop(interp)
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = interp;
        Ok(())
    }
}

#[cfg(feature = "std")]
mod imp {
    use super::{ExecError, Interp};
    use crate::NanBox;
    use crate::heap::Handle;
    use crate::nbexec::Ctx;
    use crate::parser::Parser;
    use alloc::boxed::Box;
    use alloc::collections::{BTreeMap, VecDeque};
    use alloc::rc::Rc;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;
    use core::any::Any;
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::{Duration, Instant};

    /// Set by [`super::exit_process`]: the process is exiting.
    pub(super) static PROCESS_EXITING: AtomicBool = AtomicBool::new(false);

    /// A guard against a never-cleared `setInterval` hanging the loop forever.
    /// Far above any realistic program's macrotask count; a conformant loop
    /// with a live interval genuinely never terminates, so this is a safety
    /// valve (like a fuel budget), not a semantic limit.
    const SAFETY_CAP: u64 = 50_000_000;

    /// At most this many source events run per poll phase, so a flood of
    /// completions cannot starve timers and immediates.
    const POLL_BATCH: usize = 1024;

    /// A scheduled timer: `setTimeout` (`period == None`) or `setInterval`
    /// (`period == Some(ms)`). `cb` / `args` are persistent-handle indices
    /// (`Ctx::persist`).
    struct TimerEntry {
        id: u64,
        /// Loop time (ms since the store's origin) at which it is due.
        due: f64,
        /// Insertion order, breaking ties between equal-`due` timers (FIFO).
        seq: u64,
        cb: u32,
        args: Vec<u32>,
        /// The (clamped) delay, for `refresh()`.
        delay: f64,
        /// `Some(ms)` for an interval (rescheduled `ms` after it fires).
        period: Option<f64>,
        /// Whether it keeps the loop alive (`unref()` clears it).
        refed: bool,
        /// Whether its `Timeout`'s primitive (`+timeout`) was taken: what
        /// lets `clearTimeout` cancel it by that number in a Node-shaped
        /// runtime ([`enable_node_handles`]), as in Node.
        primitive: bool,
        origin: Origin,
    }

    /// A queued `setImmediate` callback.
    struct Immediate {
        cb: u32,
        args: Vec<u32>,
        refed: bool,
        origin: Origin,
    }

    /// A queued `process.nextTick` callback (persistent-handle indices).
    struct Tick {
        cb: u32,
        args: Vec<u32>,
        origin: Origin,
    }

    /// Where a callback was scheduled from, restored while it runs: the
    /// engine's async context then current (`Interp::async_context`, pinned;
    /// `None` when there was none, so a program without an
    /// `AsyncLocalStorage` pins nothing), and the async ids `node:async_hooks`
    /// reports: the callback's own and the one current at scheduling.
    /// `res`: the resource object `node:async_hooks` reports for it, when
    /// the JS side made one (a `Timeout` / `Immediate`; pinned).
    #[derive(Clone, Copy)]
    struct Origin {
        ctx: Option<u32>,
        id: f64,
        trigger: f64,
        res: Option<u32>,
    }

    /// What kind of resource an [`Origin`] is, as `node:async_hooks` names it.
    #[derive(Clone, Copy)]
    enum Kind {
        Timeout,
        Immediate,
        Tick,
        /// An event source or pool job, with its provider type (`TCPWRAP`,
        /// `FSREQCALLBACK`, `GETADDRINFOREQWRAP`, …).
        Source(&'static str),
    }

    impl Kind {
        fn name(self) -> &'static str {
            match self {
                Kind::Timeout => "Timeout",
                Kind::Immediate => "Immediate",
                Kind::Tick => "TickObject",
                Kind::Source(t) => t,
            }
        }
    }

    /// The provider type of a source opened with no other.
    const DEFAULT_SOURCE: &str = "FSREQCALLBACK";

    /// What a source's handler receives on the loop thread.
    pub enum SourceEvent {
        /// A payload some thread sent with [`LoopSender::send`].
        Data(Box<dyn Any + Send>),
        /// Every sender is gone: the last event, after which the handler is
        /// dropped.
        Closed,
    }

    /// The JS call a source's handler hands back to the loop
    /// ([`open_source_job_as`], [`spawn_blocking_in`]): `f(…args)` with
    /// `this` undefined, made by the loop **after** the handler has
    /// returned, as a job of the collecting loop (`Interp::call_job`), so
    /// the callback may collect garbage as it runs.
    ///
    /// This is what lets an I/O callback collect without auditing what its
    /// handler holds: by the time of the call the handler's frame is gone,
    /// and the callee and arguments are rooted for the call's duration;
    /// what a handler keeps across events (its captured state) is
    /// persistent handles already, as any collection between two events
    /// demands.
    pub struct JobCall {
        f: NanBox,
        args: Vec<NanBox>,
        /// Work the loop does once the call has returned normally (none
        /// after a throw): Rust-side only, it holds no JS value.
        after: Option<Box<dyn FnOnce()>>,
    }

    impl JobCall {
        /// The call `f(…args)` (`this` undefined).
        #[must_use]
        pub fn new(f: NanBox, args: Vec<NanBox>) -> Self {
            JobCall {
                f,
                args,
                after: None,
            }
        }

        /// This call, then `after` once it has returned normally (before
        /// the microtask checkpoint that follows the event): a TLS reply
        /// held until the `'handshakestart'` handlers ran.
        #[must_use]
        pub fn then(mut self, after: impl FnOnce() + 'static) -> Self {
            self.after = Some(Box::new(after));
            self
        }
    }

    /// What a source's handler returns: the callback to call as a job, if
    /// any.
    pub type HandlerResult = Result<Option<JobCall>, NanBox>;

    type Handler = Box<dyn FnMut(&mut Ctx<'_>, SourceEvent) -> HandlerResult>;

    struct Source {
        /// `None` while the handler is running (it is taken out of the table so
        /// it may itself open or close sources).
        handler: Option<Handler>,
        refed: bool,
        closed: Arc<AtomicBool>,
        /// Where it was opened from ([`open_source_in`]), restored while its
        /// handler runs.
        origin: Option<Origin>,
        /// Its provider type ([`open_source_as`]).
        kind: &'static str,
    }

    /// One message on the loop's channel.
    enum Wake {
        Data(u64, Box<dyn Any + Send>),
        Closed(u64),
        /// A completion of a pending operation (`super::pending`), and
        /// whether it is the operation's last.
        Io(Option<Completion>, bool),
    }

    /// Work a pending operation runs on the loop thread.
    pub(crate) type Completion = Box<dyn FnOnce(&mut Interp) -> Result<(), ExecError> + Send>;

    /// The sending side of one pending operation (see `super::pending`).
    pub(crate) struct IoSender(Sender<Wake>);

    impl IoSender {
        /// Queues `run` (if any) for the loop thread; `last` retires the
        /// operation.
        pub(crate) fn send(&self, run: Option<Completion>, last: bool) {
            let _ = self.0.send(Wake::Io(run, last));
        }
    }

    /// Registers a pending operation that keeps the loop alive until its last
    /// completion arrives.
    pub(crate) fn io_begin() -> IoSender {
        with_store(|s| {
            s.pending_io += 1;
            IoSender(s.tx.clone())
        })
    }

    /// The host timer store — a side table for the running thread's interpreter.
    ///
    /// A timer's or an immediate's id is its async id (`Origin::id`, from
    /// `last_async_id`; 0 is never handed out).
    struct TimerStore {
        /// Monotonic insertion counter for equal-`due` tie-breaking.
        seq: u64,
        /// The clock's origin.
        origin: Instant,
        /// Virtual time added to the clock ([`set_virtual_time`]).
        skew: f64,
        /// Whether idle waits for a timer jump the clock instead of sleeping.
        virtual_time: bool,
        /// The cached loop time (ms since `origin`), refreshed at the start of
        /// each iteration and after each poll, as libuv's loop time is.
        now: f64,
        /// Pending timers by id (so clearing one is O(log n)).
        timers: BTreeMap<u64, TimerEntry>,
        /// The same timers in firing order: `(due, seq)` to id.
        order: BTreeMap<DueKey, u64>,
        /// How many pending timers are ref'd.
        refed_timers: usize,
        /// Pending immediates by id, and their FIFO order.
        immediates: BTreeMap<u64, Immediate>,
        immediate_order: VecDeque<u64>,
        refed_immediates: usize,
        ticks: VecDeque<Tick>,
        /// Event sources by id.
        sources: HashMap<u64, Source>,
        refed_sources: usize,
        next_source: u64,
        /// Pending operations of `super::pending` (always ref'd).
        pending_io: usize,
        /// `process`'s uncaught-exception handler (a persistent handle), when
        /// one is installed: called as `(error, fromPromise)`, it either
        /// handles the error or ends the process.
        uncaught_hook: Option<u32>,
        /// `process`'s rejection-tracking handler, called with an array of
        /// `[promise, reason, handled]` after each nextTick / microtask
        /// checkpoint that saw rejection-tracker events.
        rejection_hook: Option<u32>,
        /// The async id of the callback running now and the one current
        /// when it was scheduled (`executionAsyncId()` / `triggerAsyncId()`:
        /// the main program is 1, scheduled from 0).
        exec_id: f64,
        trigger_id: f64,
        /// The provider type of the callback running now ("" for none: the
        /// main program, a promise job) and its resource object, if it has
        /// one (`executionAsyncResource()`; a pinned handle the callback's
        /// origin owns).
        exec_kind: &'static str,
        exec_res: Option<u32>,
        /// The resource object the next timer / immediate gets
        /// ([`set_next_timer_resource`]; pinned).
        next_res: Option<u32>,
        /// The last async id handed out.
        last_async_id: f64,
        /// Whether the timer functions hand out Node's `Timeout` /
        /// `Immediate` objects ([`enable_node_handles`]) rather than bare
        /// ids.
        node_handles: bool,
        /// Their classes, once the first such handle was made.
        node_classes: Option<Rc<NodeClasses>>,
        /// The `id` of the next `TimersList` a `Timeout` shows.
        list_ids: u64,
        /// `node:async_hooks`' dispatcher (a persistent handle) while a hook
        /// is enabled: called as `(event, asyncId, type, triggerAsyncId)`
        /// for the timers, immediates, nextTicks and sources here.
        async_hook: Option<u32>,
        /// The time the loop spent waiting for events (ms), for
        /// `performance.eventLoopUtilization()`.
        idle_ms: f64,
        /// When the loop started turning (after the main program).
        loop_start: Option<Instant>,
        /// Pinned async contexts of sources closed from outside a callback
        /// ([`close_source`]), released at the next checkpoint.
        orphans: Vec<u32>,
        tx: Sender<Wake>,
        rx: Receiver<Wake>,
    }

    impl Default for TimerStore {
        fn default() -> Self {
            let (tx, rx) = mpsc::channel();
            Self {
                seq: 0,
                origin: Instant::now(),
                skew: 0.0,
                virtual_time: false,
                now: 0.0,
                timers: BTreeMap::new(),
                order: BTreeMap::new(),
                refed_timers: 0,
                immediates: BTreeMap::new(),
                immediate_order: VecDeque::new(),
                refed_immediates: 0,
                ticks: VecDeque::new(),
                sources: HashMap::new(),
                refed_sources: 0,
                next_source: 0,
                pending_io: 0,
                uncaught_hook: None,
                rejection_hook: None,
                exec_id: 1.0,
                trigger_id: 0.0,
                exec_kind: "",
                exec_res: None,
                next_res: None,
                last_async_id: 1.0,
                node_handles: false,
                node_classes: None,
                list_ids: 0,
                async_hook: None,
                idle_ms: 0.0,
                loop_start: None,
                orphans: Vec::new(),
                tx,
                rx,
            }
        }
    }

    /// A timer's place in firing order: earliest `due`, ties by `seq`.
    #[derive(Clone, Copy)]
    struct DueKey {
        due: f64,
        seq: u64,
    }

    impl Ord for DueKey {
        fn cmp(&self, other: &Self) -> core::cmp::Ordering {
            self.due
                .total_cmp(&other.due)
                .then(self.seq.cmp(&other.seq))
        }
    }

    impl PartialOrd for DueKey {
        fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    impl PartialEq for DueKey {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other).is_eq()
        }
    }

    impl Eq for DueKey {}

    impl TimerStore {
        fn insert(&mut self, t: TimerEntry) {
            self.order.insert(
                DueKey {
                    due: t.due,
                    seq: t.seq,
                },
                t.id,
            );
            if t.refed {
                self.refed_timers += 1;
            }
            self.timers.insert(t.id, t);
        }

        fn remove(&mut self, id: u64) -> Option<TimerEntry> {
            let t = self.timers.remove(&id)?;
            self.order.remove(&DueKey {
                due: t.due,
                seq: t.seq,
            });
            if t.refed {
                self.refed_timers -= 1;
            }
            Some(t)
        }

        fn remove_immediate(&mut self, id: u64) -> Option<Immediate> {
            let i = self.immediates.remove(&id)?;
            if i.refed {
                self.refed_immediates -= 1;
            }
            Some(i)
        }

        /// The id and due time of the timer due first.
        fn first(&self) -> Option<(u64, f64)> {
            self.order.first_key_value().map(|(k, id)| (*id, k.due))
        }

        /// The real time now, in ms since the origin.
        fn real_now(&self) -> f64 {
            self.origin.elapsed().as_secs_f64() * 1000.0 + self.skew
        }

        fn update_now(&mut self) {
            self.now = self.real_now();
        }

        fn next_seq(&mut self) -> u64 {
            let s = self.seq;
            self.seq += 1;
            s
        }

        /// Whether anything ref'd is pending.
        fn alive(&self) -> bool {
            self.refed_timers > 0
                || self.refed_immediates > 0
                || self.refed_sources > 0
                || self.pending_io > 0
        }
    }

    std::thread_local! {
        static STORE: RefCell<TimerStore> = RefCell::new(TimerStore::default());
    }

    fn with_store<R>(f: impl FnOnce(&mut TimerStore) -> R) -> R {
        STORE.with(|s| f(&mut s.borrow_mut()))
    }

    // ------------------------------------------------------------- sources

    /// The sending side of an event source: `Send` and cheap to clone, so any
    /// number of threads may feed one source. The source closes when the last
    /// clone is dropped.
    #[derive(Clone)]
    pub struct LoopSender {
        inner: Arc<SenderInner>,
    }

    struct SenderInner {
        id: u64,
        tx: Sender<Wake>,
        closed: Arc<AtomicBool>,
    }

    impl Drop for SenderInner {
        fn drop(&mut self) {
            // At process exit, a dead thread may hold the channel's lock.
            if PROCESS_EXITING.load(Ordering::SeqCst) {
                return;
            }
            let _ = self.tx.send(Wake::Closed(self.id));
        }
    }

    impl LoopSender {
        /// The source's id (for [`set_source_ref`] / [`close_source`] on the
        /// loop thread).
        #[must_use]
        pub fn id(&self) -> u64 {
            self.inner.id
        }

        /// Queues `payload` for the source's handler. Returns `false` once the
        /// loop side has closed the source (the payload is then dropped), so a
        /// producer thread knows to stop.
        pub fn send(&self, payload: Box<dyn Any + Send>) -> bool {
            if self.is_closed() {
                return false;
            }
            self.inner
                .tx
                .send(Wake::Data(self.inner.id, payload))
                .is_ok()
        }

        /// Whether the loop side closed the source ([`close_source`]).
        #[must_use]
        pub fn is_closed(&self) -> bool {
            self.inner.closed.load(Ordering::Acquire)
        }
    }

    /// Opens an event source on this (the loop's) thread: `handler` runs on
    /// the loop thread for each payload sent through the returned
    /// [`LoopSender`], then once with [`SourceEvent::Closed`]. A ref'd source
    /// (the default) keeps `run_event_loop` running until it closes.
    pub fn open_source<F>(mut handler: F) -> LoopSender
    where
        F: FnMut(&mut Ctx<'_>, SourceEvent) -> Result<(), NanBox> + 'static,
    {
        open_source_job(move |cx, ev| handler(cx, ev).map(|()| None))
    }

    /// [`open_source`] whose handler hands its JS callback back to the loop
    /// as a [`JobCall`] rather than calling it, so the callback runs as a
    /// collecting job.
    pub fn open_source_job<F>(handler: F) -> LoopSender
    where
        F: FnMut(&mut Ctx<'_>, SourceEvent) -> HandlerResult + 'static,
    {
        let closed = Arc::new(AtomicBool::new(false));
        with_store(|s| {
            s.next_source += 1;
            let id = s.next_source;
            s.sources.insert(
                id,
                Source {
                    handler: Some(Box::new(handler)),
                    refed: true,
                    closed: closed.clone(),
                    origin: None,
                    kind: DEFAULT_SOURCE,
                },
            );
            s.refed_sources += 1;
            LoopSender {
                inner: Arc::new(SenderInner {
                    id,
                    tx: s.tx.clone(),
                    closed,
                }),
            }
        })
    }

    /// [`open_source`] from a host call: the handler runs in the async
    /// context current now (see `Interp::async_context`), as Node runs an
    /// I/O callback in the context its operation started in.
    pub fn open_source_in<F>(cx: &mut Ctx<'_>, handler: F) -> LoopSender
    where
        F: FnMut(&mut Ctx<'_>, SourceEvent) -> Result<(), NanBox> + 'static,
    {
        open_source_as(cx, DEFAULT_SOURCE, handler)
    }

    /// [`open_source_in`] for a resource of the `node:async_hooks` provider
    /// type `kind` (`TCPWRAP`, `GETADDRINFOREQWRAP`, …), whose `init` hook
    /// runs now.
    pub fn open_source_as<F>(cx: &mut Ctx<'_>, kind: &'static str, mut handler: F) -> LoopSender
    where
        F: FnMut(&mut Ctx<'_>, SourceEvent) -> Result<(), NanBox> + 'static,
    {
        open_source_job_as(cx, kind, move |cx, ev| handler(cx, ev).map(|()| None))
    }

    /// [`open_source_as`] whose handler hands its JS callback back to the
    /// loop as a [`JobCall`] (see [`open_source_job`]).
    pub fn open_source_job_as<F>(cx: &mut Ctx<'_>, kind: &'static str, handler: F) -> LoopSender
    where
        F: FnMut(&mut Ctx<'_>, SourceEvent) -> HandlerResult + 'static,
    {
        let origin = capture(cx);
        let sender = open_source_job(handler);
        let id = sender.id();
        with_store(|s| {
            if let Some(src) = s.sources.get_mut(&id) {
                src.origin = Some(origin);
                src.kind = kind;
            }
        });
        // (A throwing `init` hook does not undo the operation.)
        let _ = announce(cx, origin, Kind::Source(kind));
        sender
    }

    /// The [`Origin`] of a callback scheduled now (a fresh async id).
    fn capture(cx: &mut Ctx<'_>) -> Origin {
        let v = cx.async_context();
        let ctx = if v.is_undefined() {
            None
        } else {
            Some(cx.persist(v))
        };
        with_store(|s| {
            s.last_async_id += 1.0;
            Origin {
                ctx,
                id: s.last_async_id,
                trigger: s.exec_id,
                res: None,
            }
        })
    }

    /// `nextTimerResource(obj)`: the `Timeout` / `Immediate` object the next
    /// `setTimeout` / `setInterval` / `setImmediate` reports as its
    /// resource (its hooks' and `executionAsyncResource()`'s). The base
    /// timers' only: in a Node-shaped runtime (the CLI's, or one with
    /// `process`'s Node half) the timers make their own objects and drop
    /// this one.
    pub fn set_next_timer_resource(cx: &mut Ctx<'_>, obj: NanBox) {
        let idx = cx.is_object(obj).then(|| cx.persist(obj));
        if let Some(old) = with_store(|s| core::mem::replace(&mut s.next_res, idx)) {
            cx.release_persistent(old);
        }
    }

    /// The resource object set for the timer / immediate scheduled now.
    fn take_next_res() -> Option<u32> {
        with_store(|s| s.next_res.take())
    }

    /// Tells `node:async_hooks`' dispatcher, if one is enabled, about
    /// `event` of the resource `o` of kind `kind`.
    fn emit_hook(cx: &mut Ctx<'_>, event: &str, o: Origin, kind: Kind) -> Result<(), NanBox> {
        let Some(f) = with_store(|s| s.async_hook) else {
            return Ok(());
        };
        let f = cx.persistent(f);
        let e = cx.string(event);
        let t = cx.string(kind.name());
        let res = o.res.map_or(NanBox::undefined(), |i| cx.persistent(i));
        let args = [e, NanBox::number(o.id), t, NanBox::number(o.trigger), res];
        cx.call(f, NanBox::undefined(), &args).map(|_| ())
    }

    /// The `init` hook of a resource scheduled now.
    fn announce(cx: &mut Ctx<'_>, o: Origin, kind: Kind) -> Result<(), NanBox> {
        if with_store(|s| s.async_hook.is_some()) {
            emit_hook(cx, "init", o, kind)?;
        }
        Ok(())
    }

    /// What [`enter`] replaced, for [`leave`]: the async context (pinned
    /// when there was one) and ids around a callback.
    struct Outer {
        ctx: Option<u32>,
        id: f64,
        trigger: f64,
        kind: &'static str,
        res: Option<u32>,
        hooked: bool,
    }

    /// Makes the async context and ids of `o` current for its callback (and
    /// runs the `before` hook).
    fn enter(interp: &mut Interp, o: Origin, kind: Kind) -> Result<Outer, ExecError> {
        let ctx = o
            .ctx
            .and_then(|i| interp.persistent(i))
            .unwrap_or(NanBox::undefined());
        let outer_ctx = interp.async_context();
        // (Pinned: the callback may collect, and nothing else holds it.)
        let outer_ctx = (!outer_ctx.is_undefined()).then(|| interp.persist(outer_ctx));
        interp.set_async_context(ctx);
        let (id, trigger, outer_kind, res, hooked) = with_store(|s| {
            let outer = (
                s.exec_id,
                s.trigger_id,
                s.exec_kind,
                s.exec_res,
                s.async_hook.is_some(),
            );
            s.exec_id = o.id;
            s.trigger_id = o.trigger;
            s.exec_kind = kind.name();
            s.exec_res = o.res;
            outer
        });
        let outer = Outer {
            ctx: outer_ctx,
            id,
            trigger,
            kind: outer_kind,
            res,
            hooked,
        };
        if hooked && let Err(e) = interp.with_ctx(|cx| emit_hook(cx, "before", o, kind)) {
            leave_quietly(interp, outer);
            return Err(ExecError::Throw(e));
        }
        Ok(outer)
    }

    /// Ends what [`enter`] began: the `after` hook (when the callback
    /// returned), then the async context and ids around it.
    fn leave(
        interp: &mut Interp,
        o: Origin,
        kind: Kind,
        outer: Outer,
        ok: bool,
    ) -> Result<(), ExecError> {
        let r = if outer.hooked && ok {
            interp
                .with_ctx(|cx| emit_hook(cx, "after", o, kind))
                .map_err(ExecError::Throw)
        } else {
            Ok(())
        };
        leave_quietly(interp, outer);
        r
    }

    fn leave_quietly(interp: &mut Interp, outer: Outer) {
        with_store(|s| {
            s.exec_id = outer.id;
            s.trigger_id = outer.trigger;
            s.exec_kind = outer.kind;
            s.exec_res = outer.res;
        });
        let ctx = match outer.ctx {
            Some(i) => {
                let v = interp.persistent(i).unwrap_or(NanBox::undefined());
                interp.release_persistent(i);
                v
            }
            None => NanBox::undefined(),
        };
        interp.set_async_context(ctx);
    }

    /// The end of the resource `o`: its context unpinned, and its `destroy`
    /// hook.
    fn retire(cx: &mut Ctx<'_>, o: Origin, kind: Kind) -> Result<(), NanBox> {
        if let Some(i) = o.ctx {
            cx.release_persistent(i);
        }
        let r = announce_end(cx, o, kind);
        if let Some(i) = o.res {
            cx.release_persistent(i);
        }
        r
    }

    fn announce_end(cx: &mut Ctx<'_>, o: Origin, kind: Kind) -> Result<(), NanBox> {
        if with_store(|s| s.async_hook.is_some()) {
            emit_hook(cx, "destroy", o, kind)?;
        }
        Ok(())
    }

    /// The async-context primitives of `node:async_hooks` (and
    /// `performance.eventLoopUtilization`'s idle time), installed on the
    /// `host` object its module gets.
    pub(crate) fn install_async(cx: &mut Ctx<'_>, host: NanBox) {
        let get = cx.register_fn("asyncContext", 0, |cx, _t, _a| Ok(cx.async_context()));
        let set = cx.register_fn("setAsyncContext", 1, |cx, _t, a| {
            cx.set_async_context(a.first().copied().unwrap_or(NanBox::undefined()));
            Ok(NanBox::undefined())
        });
        // `asyncIds()`: `[executionAsyncId, triggerAsyncId, type, resource]`,
        // the last two those of the callback running now ("" / undefined
        // when it is none, or has no resource object).
        let ids = cx.register_fn("asyncIds", 0, |cx, _t, _a| {
            let (e, t, k, r) = with_store(|s| (s.exec_id, s.trigger_id, s.exec_kind, s.exec_res));
            let k = cx.string(k);
            let r = r.map_or(NanBox::undefined(), |i| cx.persistent(i));
            Ok(cx.new_array(alloc::vec![NanBox::number(e), NanBox::number(t), k, r]))
        });
        let set_ids = cx.register_fn("setAsyncIds", 2, |_cx, _t, a| {
            let e = a.first().and_then(|v| v.as_number()).unwrap_or(0.0);
            let t = a.get(1).and_then(|v| v.as_number()).unwrap_or(0.0);
            with_store(|s| {
                s.exec_id = e;
                s.trigger_id = t;
            });
            Ok(NanBox::undefined())
        });
        let new_id = cx.register_fn("newAsyncId", 0, |_cx, _t, _a| {
            Ok(NanBox::number(with_store(|s| {
                s.last_async_id += 1.0;
                s.last_async_id
            })))
        });
        // `setAsyncHook(dispatcher | undefined)`: the timers, immediates,
        // nextTicks and sources here, and the engine's promise jobs, report
        // to it.
        let set_hook = cx.register_fn("setAsyncHook", 1, |cx, _t, a| {
            let f = a.first().copied().filter(|v| cx.is_callable(*v));
            let idx = f.map(|v| cx.persist(v));
            if let Some(old) = with_store(|s| core::mem::replace(&mut s.async_hook, idx)) {
                cx.release_persistent(old);
            }
            cx.set_promise_hook(f);
            Ok(NanBox::undefined())
        });
        // `loopTiming()`: `[idleMs, msSinceLoopStart]`, the second -1 while
        // the loop has not started (the main program is running).
        let timing = cx.register_fn("loopTiming", 0, |cx, _t, _a| {
            let (idle, since) = with_store(|s| {
                let since = s
                    .loop_start
                    .map_or(-1.0, |t| t.elapsed().as_secs_f64() * 1000.0);
                (s.idle_ms, since)
            });
            Ok(cx.new_array(alloc::vec![NanBox::number(idle), NanBox::number(since)]))
        });
        for (k, v) in [
            ("asyncContext", get),
            ("setAsyncContext", set),
            ("asyncIds", ids),
            ("setAsyncIds", set_ids),
            ("newAsyncId", new_id),
            ("setAsyncHook", set_hook),
            ("loopTiming", timing),
        ] {
            cx.set(host, k, v);
        }
    }

    /// Sets whether source `id` keeps the loop alive (`ref()` / `unref()`).
    pub fn set_source_ref(id: u64, refed: bool) {
        with_store(|s| {
            if let Some(src) = s.sources.get_mut(&id)
                && src.refed != refed
            {
                src.refed = refed;
                if refed {
                    s.refed_sources += 1;
                } else {
                    s.refed_sources -= 1;
                }
            }
        });
    }

    /// Closes source `id` from the loop thread: its handler is dropped at once
    /// (it sees no further events) and its senders report
    /// [`LoopSender::is_closed`].
    pub fn close_source(id: u64) {
        let gone = with_store(|s| {
            let src = s.sources.remove(&id)?;
            src.closed.store(true, Ordering::Release);
            if src.refed {
                s.refed_sources -= 1;
            }
            // (Its pinned context is released at the next checkpoint, where
            // the interpreter is at hand.)
            if let Some(i) = src.origin.and_then(|o| o.ctx) {
                s.orphans.push(i);
            }
            Some(src)
        });
        drop(gone);
    }

    /// Runs `work` on the I/O thread pool, then `done` with its result on the
    /// loop thread (as a ref'd source, so the loop waits for it), then the
    /// [`JobCall`] `done` hands back, if any, as a collecting job.
    pub fn spawn_blocking<T, W, D>(work: W, done: D)
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        D: FnOnce(&mut Ctx<'_>, T) -> HandlerResult + 'static,
    {
        spawn_blocking_with(None, work, done);
    }

    /// [`spawn_blocking`] from a host call: `done` runs in the async context
    /// current now (see [`open_source_in`]).
    pub fn spawn_blocking_in<T, W, D>(cx: &mut Ctx<'_>, work: W, done: D)
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        D: FnOnce(&mut Ctx<'_>, T) -> HandlerResult + 'static,
    {
        spawn_blocking_with(Some((cx, DEFAULT_SOURCE)), work, done);
    }

    /// [`spawn_blocking_in`] for a request of the `node:async_hooks`
    /// provider type `kind` (`ZLIB`, `GETADDRINFOREQWRAP`, …).
    pub fn spawn_blocking_as<T, W, D>(cx: &mut Ctx<'_>, kind: &'static str, work: W, done: D)
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        D: FnOnce(&mut Ctx<'_>, T) -> HandlerResult + 'static,
    {
        spawn_blocking_with(Some((cx, kind)), work, done);
    }

    fn spawn_blocking_with<T, W, D>(cx: Option<(&mut Ctx<'_>, &'static str)>, work: W, done: D)
    where
        T: Send + 'static,
        W: FnOnce() -> T + Send + 'static,
        D: FnOnce(&mut Ctx<'_>, T) -> HandlerResult + 'static,
    {
        let mut done = Some(done);
        let handler = move |cx: &mut Ctx<'_>, ev| match ev {
            SourceEvent::Data(b) => match (b.downcast::<T>(), done.take()) {
                (Ok(v), Some(d)) => d(cx, *v),
                _ => Ok(None),
            },
            SourceEvent::Closed => Ok(None),
        };
        let sender = match cx {
            Some((cx, kind)) => open_source_job_as(cx, kind, handler),
            None => open_source_job(handler),
        };
        spawn_pool(move || {
            let v = work();
            sender.send(Box::new(v));
        });
    }

    // ---------------------------------------------------------- the pool

    type Job = Box<dyn FnOnce() + Send>;

    /// The I/O pool: a few worker threads sharing one job queue (like libuv's
    /// threadpool, 4 threads), started on first use.
    static POOL: Mutex<Option<Sender<Job>>> = Mutex::new(None);
    const POOL_THREADS: usize = 4;

    /// Runs `job` on the shared I/O thread pool (for short blocking work: a
    /// job that may block indefinitely — waiting on a child process, a
    /// socket — wants a thread of its own).
    pub fn spawn_pool(job: impl FnOnce() + Send + 'static) {
        let mut guard = match POOL.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if guard.is_none() {
            let (tx, rx) = mpsc::channel::<Job>();
            let rx = Arc::new(Mutex::new(rx));
            for i in 0..POOL_THREADS {
                let rx = rx.clone();
                let _ = std::thread::Builder::new()
                    .name(alloc::format!("kataan-io-{i}"))
                    .spawn(move || {
                        loop {
                            let job = match rx.lock() {
                                Ok(r) => r.recv(),
                                Err(_) => return,
                            };
                            match job {
                                Ok(job) => job(),
                                Err(_) => return,
                            }
                        }
                    });
            }
            *guard = Some(tx);
        }
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(Box::new(job));
        }
    }

    // ------------------------------------------------------ timer controls

    /// Sets whether timer / immediate `id` keeps the loop alive. Returns
    /// whether `id` names a pending one.
    pub fn set_timer_ref(id: u64, refed: bool) -> bool {
        with_store(|s| {
            if let Some(t) = s.timers.get_mut(&id) {
                if t.refed != refed {
                    t.refed = refed;
                    if refed {
                        s.refed_timers += 1;
                    } else {
                        s.refed_timers -= 1;
                    }
                }
                return true;
            }
            if let Some(i) = s.immediates.get_mut(&id) {
                if i.refed != refed {
                    i.refed = refed;
                    if refed {
                        s.refed_immediates += 1;
                    } else {
                        s.refed_immediates -= 1;
                    }
                }
                return true;
            }
            false
        })
    }

    /// Whether timer / immediate `id` is pending and ref'd.
    #[must_use]
    pub fn timer_has_ref(id: u64) -> bool {
        with_store(|s| {
            s.timers
                .get(&id)
                .map(|t| t.refed)
                .or_else(|| s.immediates.get(&id).map(|i| i.refed))
                .unwrap_or(false)
        })
    }

    /// `timeout.refresh()`: reschedules pending timer `id` its delay from
    /// now. Returns whether it was pending.
    pub fn refresh_timer(id: u64) -> bool {
        with_store(|s| {
            let Some(mut t) = s.remove(id) else {
                return false;
            };
            t.due = s.real_now().max(s.now) + t.delay;
            t.seq = s.next_seq();
            s.insert(t);
            true
        })
    }

    /// Opts this thread's loop into **virtual time** (for tests and embedders
    /// that want timers without the wait): when the loop would sleep only for
    /// a timer — no event source or pending operation in flight — its clock
    /// jumps to that timer instead. Timers still fire in due order. Off by
    /// default (real time, as in Node); [`install`](super::install) resets it.
    pub fn set_virtual_time(enabled: bool) {
        with_store(|s| s.virtual_time = enabled);
    }

    /// Refreshes the loop's cached time to now. A host calls it once its
    /// runtime is set up, right before the main program runs, so the
    /// program's first timers count from its start (as libuv's loop time
    /// does), not from when the timers were installed.
    pub fn update_loop_time() {
        with_store(TimerStore::update_now);
    }

    /// Whether the loop has anything ref'd left (a timer, an immediate, an
    /// open source) or a queued nextTick.
    #[must_use]
    pub fn is_alive() -> bool {
        with_store(|s| s.alive() || !s.ticks.is_empty())
    }

    // ------------------------------------------------- timers in snapshots

    /// [`Interp::snapshot`] with this thread's **pending timers** captured
    /// too — the host's opt-in (a plain `Interp::snapshot` leaves them out,
    /// silently: they live in this store, not in the heap).
    ///
    /// Every pending `setTimeout` / `setInterval` is captured in firing order
    /// (so timers due at the same time keep their order) with its callback,
    /// extra arguments, id, ref'd state, (clamped) delay, interval period,
    /// and what was left of its delay at this moment — a *relative* time,
    /// re-armed against the target's clock by [`restore_with_timers`].
    /// Callbacks and arguments are heap values captured with the rest of the
    /// graph: a callback must be something a snapshot can carry (a script
    /// closure; an embedder function is [`SnapError::Unsupported`](crate::snapshot::SnapError::Unsupported)).
    ///
    /// Not captured: event sources and pending I/O (threads and OS handles
    /// of this process — a restore could not resume them; they are left out
    /// as in a plain snapshot).
    ///
    /// # Errors
    /// [`SnapError::PendingJobs`](crate::snapshot::SnapError::PendingJobs) while `setImmediate` callbacks or
    /// `process.nextTick` jobs are queued (as for queued microtasks: take the
    /// snapshot between loop turns), and whatever
    /// [`Interp::snapshot_with_timers`] refuses.
    ///
    /// [`Interp::snapshot`]: crate::nbexec::Interp::snapshot
    /// [`Interp::snapshot_with_timers`]: crate::nbexec::Interp::snapshot_with_timers
    pub fn snapshot_with_timers(
        interp: &mut Interp,
        roots: &[NanBox],
    ) -> Result<Vec<u8>, crate::snapshot::SnapError> {
        let pending = with_store(|s| {
            if !s.immediates.is_empty() || !s.ticks.is_empty() {
                return Err(crate::snapshot::SnapError::PendingJobs);
            }
            let now = s.real_now().max(s.now);
            Ok(s.order
                .values()
                .filter_map(|id| s.timers.get(id))
                .map(|t| {
                    (
                        t.id,
                        (t.due - now).max(0.0),
                        t.delay,
                        t.period,
                        t.refed,
                        t.cb,
                        t.args.clone(),
                    )
                })
                .collect::<Vec<_>>())
        })?;
        let timers: Vec<crate::snapshot::HostTimer> = pending
            .into_iter()
            .map(|(id, remaining, delay, period, refed, cb, args)| {
                let val = |i: u32| interp.persistent(i).unwrap_or_else(NanBox::undefined);
                crate::snapshot::HostTimer {
                    id,
                    remaining,
                    delay,
                    period,
                    refed,
                    callback: val(cb),
                    args: args.iter().map(|a| val(*a)).collect(),
                }
            })
            .collect();
        interp.snapshot_with_timers(roots, &timers)
    }

    /// [`Interp::restore_snapshot`] that also **re-arms** the snapshot's
    /// timers (from [`snapshot_with_timers`]) in this thread's loop — call it
    /// after [`install`](super::install), which resets the store. Each timer
    /// is due its captured remaining delay from now (the loop's clock), in
    /// the captured order, with the same callback, arguments, period, ref'd
    /// state and **id**: the restored heap holds the numeric ids the program
    /// kept (the base timers'), so `clearTimeout` / `clearInterval` from
    /// restored code cancels the re-armed timer. (The `Timeout` objects of a
    /// Node-shaped runtime (the CLI's) are not recognized as
    /// handles after a restore.) Ids this loop hands out afterwards start above them.
    /// A snapshot without timers restores exactly as `restore_snapshot`.
    ///
    /// # Errors
    /// As [`Interp::restore_snapshot`];
    /// [`SnapError::BadValue`](crate::snapshot::SnapError::BadValue) when a
    /// captured id names a timer or immediate already pending here (ids live
    /// in the restored heap as plain numbers, so they cannot be remapped) —
    /// checked before anything is restored.
    ///
    /// [`Interp::restore_snapshot`]: crate::nbexec::Interp::restore_snapshot
    pub fn restore_with_timers(
        interp: &mut Interp,
        bytes: &[u8],
    ) -> Result<Vec<NanBox>, crate::snapshot::SnapError> {
        let snap = crate::snapshot::deserialize(bytes)?;
        let clash = with_store(|s| {
            snap.timers
                .iter()
                .any(|t| s.timers.contains_key(&t.id) || s.immediates.contains_key(&t.id))
        });
        let mut ids = alloc::collections::BTreeSet::new();
        if clash || !snap.timers.iter().all(|t| t.id != 0 && ids.insert(t.id)) {
            return Err(crate::snapshot::SnapError::BadValue("timer id in use"));
        }
        let (roots, timers) = interp.restore_parsed_snapshot_with_timers(&snap)?;
        for t in timers {
            let args: Vec<u32> = t.args.iter().map(|a| interp.persist(*a)).collect();
            let cb = interp.persist(t.callback);
            with_store(|s| {
                let due = s.real_now().max(s.now) + t.remaining;
                let seq = s.next_seq();
                // (Ids are async ids: new ones continue above these.)
                s.last_async_id = s.last_async_id.max(t.id as f64);
                s.insert(TimerEntry {
                    id: t.id,
                    due,
                    seq,
                    cb,
                    args,
                    delay: t.delay,
                    period: t.period,
                    refed: t.refed,
                    primitive: false,
                    // (A restored timer runs outside any async context.)
                    origin: Origin {
                        ctx: None,
                        id: t.id as f64,
                        trigger: 0.0,
                        res: None,
                    },
                });
            });
        }
        Ok(roots)
    }

    /// The `process.nextTick` wiring: what the script
    ///
    /// ```js
    /// var proc = globalThis.process;
    /// if (!proc || typeof proc !== 'object') { proc = {}; globalThis.process = proc; }
    /// proc.nextTick = nextTick;
    /// Object.defineProperty(proc, Symbol.for('kataan.runTicks'), { value: runTicks, configurable: true });
    /// Object.defineProperty(proc, Symbol.for('kataan.loopHooks'), { value: loopHooks, configurable: true });
    /// ```
    ///
    /// does, done natively: parsing, compiling and running that script was
    /// ~7% of an empty program's instructions. `process` is extended, never
    /// clobbered; `runTicks` runs the queued nextTicks now (the CommonJS
    /// loader calls it once the main module returns, so they run before that
    /// script's microtasks, as in Node); `loopHooks` is where `process` (the
    /// node: runtime) installs its uncaught-exception and rejection handlers.
    fn wire_process(interp: &mut Interp, next_tick: NanBox, run_ticks: NanBox, loop_hooks: NanBox) {
        let Some(g) = interp.global_object() else {
            return;
        };
        let g = NanBox::handle(g.to_raw());
        let proc = interp.with_ctx(|cx| {
            let proc = cx.get(g, "process").unwrap_or_else(|_| NanBox::undefined());
            let proc = if proc.is_null() || cx.type_of(proc) != "object" {
                let fresh = cx.new_object();
                let _ = cx.set_property(g, "process", fresh);
                fresh
            } else {
                proc
            };
            let _ = cx.set_property(proc, "nextTick", next_tick);
            proc
        });
        let Some(h) = proc.as_handle().map(crate::heap::Handle::from_raw) else {
            return;
        };
        let run_key = interp.symbol_for("kataan.runTicks");
        interp.define_symbol_constant(h, run_key, run_ticks);
        let hooks_key = interp.symbol_for("kataan.loopHooks");
        interp.define_symbol_constant(h, hooks_key, loop_hooks);
        // (`process`'s Node half turns the Node-shaped timer objects on.)
        let node_timers = interp.register_fn("nodeTimers", 0, |_cx, _this, _args| {
            enable_node_handles();
            Ok(NanBox::undefined())
        });
        let timers_key = interp.symbol_for("kataan.nodeTimers");
        interp.define_symbol_constant(h, timers_key, node_timers);
    }

    /// The `AbortController` / `AbortSignal` classes. `AbortSignal` extends
    /// the global `EventTarget` (`js/messaging.js`; reading it installs it
    /// when it is deferred, `super::lazy`). Where it is not defined yet (the
    /// embedder's `install_all` installs the timers first), a minimal
    /// stand-in named `EventTarget` takes its place, and `js/messaging.js`
    /// moves `AbortSignal` onto the real one when it installs.
    const ABORT_PRELUDE: &str = r#"
(function (unrefTimer) {
  'use strict';
  var g = globalThis;
  var defineProperty = Object.defineProperty;
  var CUSTOM = Symbol.for('nodejs.util.inspect.custom');

  function makeError(msg, name) {
    if (typeof g.DOMException === 'function') return new g.DOMException(msg, name);
    var e = new Error(msg);
    e.name = name;
    return e;
  }
  function codeError(Ctor, msg, code) {
    var e = new Ctor(msg);
    e.code = code;
    return e;
  }

  // (The stand-in base until the real EventTarget installs.)
  var StandIn = typeof g.EventTarget === 'function' ? null : (function () {
    var LISTENERS = new WeakMap();
    class EventTarget {
      addEventListener(type, cb) {
        if (typeof cb !== 'function' && (cb === null || typeof cb !== 'object')) return;
        var m = LISTENERS.get(this);
        if (!m) { m = new Map(); LISTENERS.set(this, m); }
        var l = m.get(String(type));
        if (!l) { l = []; m.set(String(type), l); }
        if (l.indexOf(cb) < 0) l.push(cb);
      }
      removeEventListener(type, cb) {
        var m = LISTENERS.get(this);
        var l = m && m.get(String(type));
        var i = l ? l.indexOf(cb) : -1;
        if (i >= 0) l.splice(i, 1);
      }
      dispatchEvent(ev) {
        var m = LISTENERS.get(this);
        var l = m && m.get(ev.type);
        if (!l) return true;
        l = l.slice();
        for (var i = 0; i < l.length; i++) {
          try {
            if (typeof l[i] === 'function') l[i].call(this, ev);
            else if (typeof l[i].handleEvent === 'function') l[i].handleEvent(ev);
          } catch (e) { /* (no reporting before the real EventTarget) */ }
        }
        return true;
      }
    }
    return EventTarget;
  })();
  var Base = StandIn || g.EventTarget;

  function newEvent(target) {
    if (typeof g.Event === 'function' && !(StandIn && target instanceof StandIn)) return new g.Event('abort');
    return { type: 'abort', target: target, currentTarget: target };
  }

  // Node's web-class inspection: `Name { ...fields }`, one level deeper.
  // (`inspect` is the one `util.inspect` passes its custom inspectors.)
  function inspectAs(self, fields, depth, options, inspect) {
    if (typeof depth === 'number' && depth < 0) return self;
    if (typeof inspect !== 'function') return self;
    var opts = Object.assign({}, options);
    opts.depth = options == null || options.depth == null ? null : options.depth - 1;
    return self.constructor.name + ' ' + inspect(fields, opts);
  }

  // How a bad argument is shown in a Node error message.
  function describe(v) {
    if (v == null) return String(v);
    if (typeof v === 'function') return 'function ' + v.name;
    if (typeof v === 'object') {
      var c = v.constructor;
      return c && c.name ? 'an instance of ' + c.name : 'an instance of Object';
    }
    var shown = typeof v === 'string' ? "'" + (v.length > 25 ? v.slice(0, 25) + '...' : v) + "'" : String(v);
    return 'type ' + typeof v + ' (' + shown + ')';
  }

  var KEY = {};
  function checkThis(s) {
    if (!isSignal(s)) {
      throw codeError(TypeError, 'Value of "this" must be of type AbortSignal', 'ERR_INVALID_THIS');
    }
  }
  // (Set in the class body.)
  var abortSignal; // (s, reason): aborts `s`
  var isSignal; // (x): whether `x` is an AbortSignal

  class AbortSignal extends Base {
    #aborted = false;
    #reason = undefined;
    #handler = null;
    #listener = null;
    constructor() {
      if (arguments[0] !== KEY) throw codeError(TypeError, 'Illegal constructor', 'ERR_ILLEGAL_CONSTRUCTOR');
      super();
    }
    get aborted() { checkThis(this); return this.#aborted; }
    get reason() { checkThis(this); return this.#reason; }
    get onabort() { checkThis(this); return this.#handler; }
    set onabort(fn) {
      checkThis(this);
      if (this.#listener !== null) this.removeEventListener('abort', this.#listener);
      this.#handler = null;
      this.#listener = null;
      if (typeof fn === 'function' || (fn !== null && typeof fn === 'object')) {
        this.#handler = fn;
        this.#listener = function (ev) { if (typeof fn === 'function') return fn.call(this, ev); };
        this.addEventListener('abort', this.#listener);
      }
    }
    throwIfAborted() {
      checkThis(this);
      if (this.#aborted) throw this.#reason;
    }
    [CUSTOM](depth, options) {
      // (Below depth 0, what Node's raw formatting prints for its signals.)
      if (depth < 0 && options != null && typeof options.stylize === 'function') {
        return options.stylize('[' + this.constructor.name + ']', 'special');
      }
      return inspectAs(this, { aborted: this.aborted }, depth, options, arguments[2]);
    }
    static abort(reason = undefined) {
      var s = new AbortSignal(KEY);
      s.#aborted = true;
      s.#reason = reason !== undefined ? reason : makeError('This operation was aborted', 'AbortError');
      return s;
    }
    static timeout(delay) {
      if (typeof delay !== 'number' || !(delay >= 0 && delay <= 4294967295) || delay !== Math.floor(delay)) {
        if (typeof delay !== 'number') {
          throw codeError(TypeError, 'The "delay" argument must be of type number. Received ' +
            describe(delay), 'ERR_INVALID_ARG_TYPE');
        }
        throw codeError(RangeError, 'The value of "delay" is out of range. It must be ' +
          (delay !== Math.floor(delay) ? 'an integer' : '>= 0 && <= 4294967295') +
          '. Received ' + String(delay), 'ERR_OUT_OF_RANGE');
      }
      var s = new AbortSignal(KEY);
      var t = g.setTimeout(function () {
        s.#abort(makeError('The operation was aborted due to timeout', 'TimeoutError'));
      }, delay);
      // (As in Node, the timer does not keep the process alive: the base
      // timers hand back a numeric id, the CLI's a `Timeout`.)
      if (typeof t === 'number') unrefTimer(t);
      else if (t != null && typeof t.unref === 'function') t.unref();
      return s;
    }
    static any(signals) {
      if (signals == null || typeof signals[Symbol.iterator] !== 'function') {
        throw codeError(TypeError, 'The "signals" argument must be an instance of Array.' +
          ' Received ' + (signals === null ? 'null' : typeof signals), 'ERR_INVALID_ARG_TYPE');
      }
      var list = Array.from(signals);
      for (var i = 0; i < list.length; i++) {
        var x = list[i];
        if (!isSignal(x)) {
          throw codeError(TypeError, 'The "signals[' + i + ']" argument must be an instance of AbortSignal.',
            'ERR_INVALID_ARG_TYPE');
        }
      }
      var s = new AbortSignal(KEY);
      for (var j = 0; j < list.length; j++) {
        if (list[j].#aborted) {
          s.#aborted = true;
          s.#reason = list[j].#reason;
          return s;
        }
      }
      var follow = function () {
        for (var k = 0; k < list.length; k++) {
          if (list[k].#aborted) { s.#abort(list[k].#reason); return; }
        }
      };
      for (var k = 0; k < list.length; k++) list[k].addEventListener('abort', follow, { once: true });
      return s;
    }
    #abort(reason) {
      if (this.#aborted) return;
      this.#aborted = true;
      this.#reason = reason !== undefined ? reason : makeError('This operation was aborted', 'AbortError');
      this.dispatchEvent(newEvent(this));
    }
    static {
      abortSignal = function (s, reason) { s.#abort(reason); };
      isSignal = function (x) { return x !== null && typeof x === 'object' && #aborted in x; };
    }
  }

  class AbortController {
    #signal = new AbortSignal(KEY);
    get signal() {
      if (!(this !== null && typeof this === 'object' && #signal in this)) {
        throw codeError(TypeError, 'Value of "this" must be of type AbortController', 'ERR_INVALID_THIS');
      }
      return this.#signal;
    }
    abort(reason = undefined) {
      abortSignal(this.#signal, reason);
    }
    [CUSTOM](depth, options) {
      return inspectAs(this, { signal: this.signal }, depth, options, arguments[2]);
    }
  }

  function enumerable(proto, names) {
    for (var i = 0; i < names.length; i++) defineProperty(proto, names[i], { enumerable: true });
  }
  enumerable(AbortSignal.prototype, ['aborted', 'onabort']);
  enumerable(AbortController.prototype, ['signal', 'abort']);
  defineProperty(AbortSignal.prototype, Symbol.toStringTag, { value: 'AbortSignal', configurable: true });
  defineProperty(AbortController.prototype, Symbol.toStringTag, { value: 'AbortController', configurable: true });

  // (A global the script defined before a deferred install keeps its own
  // value: src/host/lazy.rs.)
  var own = Object.prototype.hasOwnProperty;
  if (!own.call(g, 'AbortSignal')) {
    defineProperty(g, 'AbortSignal', { value: AbortSignal, writable: true, configurable: true });
  }
  if (!own.call(g, 'AbortController')) {
    defineProperty(g, 'AbortController', { value: AbortController, writable: true, configurable: true });
  }
})
"#;

    /// Installs `f` as the loop's promise-rejection handler (replacing any)
    /// and turns rejection tracking on — what `process` does when its Node
    /// half installs; the CLI's deferred install (`super::lazy`) puts a
    /// stand-in there that installs `process` on the first rejection.
    pub(crate) fn set_rejection_hook(cx: &mut Ctx<'_>, f: NanBox) {
        let r = cx.persist(f);
        cx.track_promise_rejections(true);
        if let Some(old) = with_store(|s| s.rejection_hook.replace(r)) {
            cx.release_persistent(old);
        }
    }

    /// The loop's promise-rejection handler, if one is installed.
    pub(crate) fn rejection_hook(cx: &Ctx<'_>) -> Option<NanBox> {
        with_store(|s| s.rejection_hook).map(|i| cx.persistent(i))
    }

    pub(super) fn install_abort(interp: &mut Interp) {
        let boxed = Box::new(
            Parser::parse_program(ABORT_PRELUDE).expect("kataan abort prelude must parse"),
        );
        let leaked = Box::leak(boxed);
        // (Installed on first use from a deferred trigger, `crate::host::lazy`,
        // whose call roots what it holds: the run may collect.)
        // The prelude evaluates to its setup function, which takes the
        // native that unrefs `AbortSignal.timeout`'s timer.
        let unref = interp.register_fn("unrefTimer", 1, |_cx, _this, args| {
            if let Some(id) = args.first().and_then(|v| v.as_number()) {
                set_timer_ref(id as u64, false);
            }
            Ok(NanBox::undefined())
        });
        let setup = interp
            .run_rooted(leaked, &[unref])
            .expect("kataan abort prelude must evaluate");
        interp
            .call_with_this(setup, NanBox::undefined(), &[unref])
            .expect("kataan abort prelude must evaluate");
    }

    pub(super) fn install(interp: &mut Interp) {
        // Fresh store per install: persistent-handle indices are only valid for
        // the interpreter that minted them, so never carry them across installs.
        // (Sources of an earlier interpreter on this thread are dropped too.)
        let old = STORE.with(|s| core::mem::take(&mut *s.borrow_mut()));
        drop(old);

        // (Node's lengths.)
        interp.register_global_fn("setTimeout", 5, |cx, _this, args| {
            schedule_timer(cx, args, false)
        });
        interp.register_global_fn("setInterval", 5, |cx, _this, args| {
            schedule_timer(cx, args, true)
        });
        interp.register_global_fn("setImmediate", 4, |cx, _this, args| {
            schedule_immediate(cx, args)
        });
        interp.register_global_fn("clearTimeout", 1, |cx, _this, args| {
            clear_timer(cx, args, Clear::Timeout)
        });
        interp.register_global_fn("clearInterval", 1, |cx, _this, args| {
            clear_timer(cx, args, Clear::Timeout)
        });
        interp.register_global_fn("clearImmediate", 1, |cx, _this, args| {
            clear_timer(cx, args, Clear::Immediate)
        });
        interp.register_global_fn("queueMicrotask", 1, |cx, _this, args| {
            queue_microtask(cx, args)
        });
        // The `process` primitives are not globals: `wire_process` hands
        // them to `process` (their `name`s are what the script-visible
        // functions have always reported).
        let next_tick_fn = interp.register_fn("__kataan_next_tick", 1, |cx, _this, args| {
            next_tick(cx, args)
        });
        let run_ticks_fn = interp.register_fn("__kataan_run_ticks", 0, |cx, _this, _args| {
            run_ticks(cx)?;
            // (The end of the CommonJS main module: its promise jobs, which
            // run next, and the loop outside callbacks have async ids 0, as
            // in Node.)
            with_store(|s| {
                s.exec_id = 0.0;
                s.trigger_id = 0.0;
            });
            Ok(NanBox::undefined())
        });
        // `loopHooks(onUncaught, onRejections)`: `process` installs its
        // uncaught-exception and rejection handlers (through
        // `process[Symbol.for("kataan.loopHooks")]`).
        let loop_hooks_fn = interp.register_fn("__kataan_loop_hooks", 2, |cx, _this, args| {
            let uncaught = args.first().copied().filter(|v| cx.is_callable(*v));
            let rejections = args.get(1).copied().filter(|v| cx.is_callable(*v));
            let u = uncaught.map(|v| cx.persist(v));
            let r = rejections.map(|v| cx.persist(v));
            cx.track_promise_rejections(r.is_some());
            let old = with_store(|s| {
                let old = (s.uncaught_hook.take(), s.rejection_hook.take());
                s.uncaught_hook = u;
                s.rejection_hook = r;
                old
            });
            for idx in [old.0, old.1].into_iter().flatten() {
                cx.release_persistent(idx);
            }
            Ok(NanBox::undefined())
        });
        wire_process(interp, next_tick_fn, run_ticks_fn, loop_hooks_fn);
    }

    /// A delay as Node clamps it: at least 1ms, and one that is not a number
    /// in (0, 2^31 - 1] is 1ms (so `setTimeout(a, 1); setTimeout(b, 0)` runs
    /// `a` first).
    fn clamp_delay(delay: f64) -> f64 {
        if (1.0..=2_147_483_647.0).contains(&delay) {
            delay
        } else {
            1.0
        }
    }

    /// `setTimeout(cb, delay?, ...args)` / `setInterval(cb, delay?, ...args)`.
    /// Returns the numeric timer id, or Node's `Timeout` object in a
    /// Node-shaped runtime ([`enable_node_handles`]).
    fn schedule_timer(
        cx: &mut Ctx<'_>,
        args: &[NanBox],
        is_interval: bool,
    ) -> Result<NanBox, NanBox> {
        if with_store(|s| s.node_handles) {
            return schedule_node_timer(cx, args, is_interval);
        }
        let cb = args.first().copied().unwrap_or_else(|| cx.undefined());
        // A non-callable callback is a TypeError now, as in Node (it used to
        // be queued and then fail the whole event loop when it fired).
        if !cx.is_callable(cb) {
            return Err(cx.type_error("The timer callback must be a function"));
        }
        let delay = match args.get(1).copied() {
            Some(v) => cx.to_number(v)?,
            None => 0.0,
        };
        let delay = clamp_delay(delay);
        let mut origin = capture(cx);
        origin.res = take_next_res();
        let id = arm_timer(
            cx,
            cb,
            &args[2.min(args.len())..],
            delay,
            is_interval,
            origin,
        );
        announce(cx, origin, Kind::Timeout)?;
        Ok(cx.number(id as f64))
    }

    /// Pins `cb` and `extra` and schedules them `delay` ms from the loop's
    /// cached time (and every `delay` ms when `is_interval`), as the timer
    /// `origin` (whose async id is its id). Returns the id.
    fn arm_timer(
        cx: &mut Ctx<'_>,
        cb: NanBox,
        extra: &[NanBox],
        delay: f64,
        is_interval: bool,
        origin: Origin,
    ) -> u64 {
        let period = if is_interval { Some(delay) } else { None };
        let extra: Vec<u32> = extra.iter().map(|v| cx.persist(*v)).collect();
        let cb_idx = cx.persist(cb);
        let id = origin.id as u64;
        with_store(|s| {
            let seq = s.next_seq();
            // Counted from the loop's cached time, as Node counts it.
            let due = s.now + delay;
            s.insert(TimerEntry {
                id,
                due,
                seq,
                cb: cb_idx,
                args: extra,
                delay,
                period,
                refed: true,
                primitive: false,
                origin,
            });
        });
        id
    }

    /// `setImmediate(cb, ...args)` — runs in the loop's check phase.
    fn schedule_immediate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
        if with_store(|s| s.node_handles) {
            return schedule_node_immediate(cx, args);
        }
        let cb = args.first().copied().unwrap_or_else(|| cx.undefined());
        if !cx.is_callable(cb) {
            return Err(cx.type_error("The immediate callback must be a function"));
        }
        let mut origin = capture(cx);
        origin.res = take_next_res();
        let id = queue_immediate(cx, cb, &args[1.min(args.len())..], origin);
        announce(cx, origin, Kind::Immediate)?;
        Ok(cx.number(id as f64))
    }

    /// Pins `cb` and `extra` and queues them for the check phase as the
    /// immediate `origin`. Returns its id.
    fn queue_immediate(cx: &mut Ctx<'_>, cb: NanBox, extra: &[NanBox], origin: Origin) -> u64 {
        let extra: Vec<u32> = extra.iter().map(|v| cx.persist(*v)).collect();
        let cb_idx = cx.persist(cb);
        let id = origin.id as u64;
        with_store(|s| {
            s.immediates.insert(
                id,
                Immediate {
                    cb: cb_idx,
                    args: extra,
                    refed: true,
                    origin,
                },
            );
            s.refed_immediates += 1;
            s.immediate_order.push_back(id);
        });
        id
    }

    /// Which of the clearing functions was called.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Clear {
        /// `clearTimeout` / `clearInterval` (and `timeout.close()`).
        Timeout,
        /// `clearImmediate`.
        Immediate,
    }

    /// `clearTimeout` / `clearInterval` / `clearImmediate` — cancel by id and
    /// release the pinned callback + argument handles. In a Node-shaped
    /// runtime they take the `Timeout` / `Immediate` object (or, for a
    /// `Timeout`, the number its primitive gave), as Node's do.
    fn clear_timer(cx: &mut Ctx<'_>, args: &[NanBox], which: Clear) -> Result<NanBox, NanBox> {
        let v = args.first().copied().unwrap_or(NanBox::undefined());
        if with_store(|s| s.node_handles) {
            return clear_node_timer(cx, v, which);
        }
        let Some(id) = v.as_number() else {
            return Ok(cx.undefined());
        };
        let Some(id) = timer_id(id) else {
            return Ok(cx.undefined());
        };
        cancel(cx, id, None)?;
        Ok(cx.undefined())
    }

    /// `n` as a timer id, if it can be one (a small positive integer).
    fn timer_id(n: f64) -> Option<u64> {
        ((0.0..9_007_199_254_740_992.0).contains(&n) && (n as u64) as f64 == n).then_some(n as u64)
    }

    /// Cancels timer / immediate `id` (only of the kind `which`, when
    /// given): releases what it pinned and retires it. Returns whether it
    /// was pending.
    fn cancel(cx: &mut Ctx<'_>, id: u64, which: Option<Clear>) -> Result<bool, NanBox> {
        let removed = with_store(|s| {
            let timer = || which != Some(Clear::Immediate);
            let immediate = || which != Some(Clear::Timeout);
            (if timer() { s.remove(id) } else { None })
                .map(|t| (t.cb, t.args, t.origin, Kind::Timeout))
                .or_else(|| {
                    (if immediate() {
                        s.remove_immediate(id)
                    } else {
                        None
                    })
                    .map(|i| (i.cb, i.args, i.origin, Kind::Immediate))
                })
        });
        let Some((cb, args, origin, kind)) = removed else {
            return Ok(false);
        };
        cx.release_persistent(cb);
        for a in args {
            cx.release_persistent(a);
        }
        retire(cx, origin, kind)?;
        Ok(true)
    }

    // ------------------------------------------------- Node's timer objects
    //
    // `Timeout` / `Immediate` objects as Node's (own properties, symbols,
    // prototype methods), made natively: the classes are built on the first
    // timer, without any JS to parse or compile. A timer's id is its async id
    // (`[Symbol(asyncId)]`): what `+timeout` gives and `clearTimeout` takes.

    /// The prototypes (persistent handles) and the property keys of the
    /// objects' private symbols.
    struct NodeClasses {
        timeout_proto: u32,
        immediate_proto: u32,
        list_proto: u32,
        /// `Symbol(refed)`, `Symbol(kHasPrimitive)`, `Symbol(asyncId)`,
        /// `Symbol(triggerId)`, `Symbol(kAsyncContextFrame)`.
        refed: String,
        has_primitive: String,
        async_id: String,
        trigger_id: String,
        frame: String,
    }

    /// Makes the timer functions hand out Node's `Timeout` / `Immediate`
    /// objects from now on (what `process`'s Node half, or the CLI's host
    /// runtime from the start, asks for). Their classes are built on the
    /// first timer scheduled after this, not now.
    pub(crate) fn enable_node_handles() {
        with_store(|s| s.node_handles = true);
    }

    /// The classes, if they were built.
    fn classes() -> Option<Rc<NodeClasses>> {
        with_store(|s| s.node_classes.clone())
    }

    /// The handle of `v`, if it is an object (or function).
    fn handle_of(v: NanBox) -> Option<Handle> {
        v.as_handle().map(Handle::from_raw)
    }

    /// Own property `key` (an internal key: a symbol's) of `v`.
    fn own(cx: &mut Ctx<'_>, v: NanBox, key: &str) -> Option<NanBox> {
        let h = handle_of(v)?;
        cx.interp_mut().realm().get_property(h, key)
    }

    fn put(cx: &mut Ctx<'_>, v: NanBox, key: &str, value: NanBox) {
        if let Some(h) = handle_of(v) {
            cx.interp_mut().realm_mut().set_property(h, key, value);
        }
    }

    /// Whether `v`'s prototype is the persistent `proto`.
    fn is_instance(cx: &mut Ctx<'_>, v: NanBox, proto: u32) -> bool {
        let Some(h) = handle_of(v) else {
            return false;
        };
        let p = cx.persistent(proto).as_handle();
        cx.interp_mut().realm().object_proto(h).map(Handle::to_raw) == p
    }

    /// Builds the classes (once).
    fn node_classes(cx: &mut Ctx<'_>) -> Rc<NodeClasses> {
        if let Some(c) = classes() {
            return c;
        }
        let interp = cx.interp_mut();
        let mut key = |desc: &str| {
            let d = crate::realm::user_key_wtf8_owned(desc.as_bytes().to_vec());
            let sym = NanBox::handle(interp.realm_mut().new_symbol(&d).to_raw());
            interp.member_key(sym)
        };
        let (refed, has_primitive, async_id, trigger_id, frame) = (
            key("refed"),
            key("kHasPrimitive"),
            key("asyncId"),
            key("triggerId"),
            key("kAsyncContextFrame"),
        );
        let custom = interp.symbol_for("nodejs.util.inspect.custom");
        let custom = interp.member_key(custom);
        let dispose = interp.well_known_symbol("dispose");
        let dispose = interp.member_key(dispose);
        let to_primitive = interp.well_known_symbol("toPrimitive");
        let to_primitive = interp.member_key(to_primitive);
        let class = |interp: &mut Interp, name: &'static str| {
            let proto = interp.realm_mut().new_object();
            let ctor = interp.register_fn(name, 0, move |cx, _this, _args| {
                let e = cx.type_error("Illegal constructor");
                let code = cx.string("ERR_ILLEGAL_CONSTRUCTOR");
                cx.set(e, "code", code);
                Err(e)
            });
            if let Some(c) = handle_of(ctor) {
                interp.install_fn_prototype(c, proto, true);
            }
            interp
                .realm_mut()
                .set_hidden_property(proto, "constructor", ctor);
            proto
        };
        let timeout = class(interp, "Timeout");
        let immediate = class(interp, "Immediate");
        let list = class(interp, "TimersList");
        let methods = |interp: &mut Interp, proto: Handle, list: &[(&str, &str, u32, Method)]| {
            for &(key, name, len, m) in list {
                let f =
                    interp.register_fn(name, len, move |cx, this, args| method(cx, m, this, args));
                interp.realm_mut().set_hidden_property(proto, key, f);
            }
        };
        methods(
            interp,
            timeout,
            &[
                ("refresh", "refresh", 0, Method::Refresh),
                ("unref", "unref", 0, Method::Unref),
                ("ref", "ref", 0, Method::Ref),
                ("hasRef", "hasRef", 0, Method::HasRef),
                ("close", "close", 0, Method::Close),
                (&custom, "[nodejs.util.inspect.custom]", 3, Method::Inspect),
                (&dispose, "[Symbol.dispose]", 0, Method::Close),
                (
                    &to_primitive,
                    "[Symbol.toPrimitive]",
                    0,
                    Method::ToPrimitive,
                ),
            ],
        );
        methods(
            interp,
            immediate,
            &[
                ("ref", "ref", 0, Method::Ref),
                ("unref", "unref", 0, Method::Unref),
                ("hasRef", "hasRef", 0, Method::HasRef),
                (&dispose, "[Symbol.dispose]", 0, Method::DisposeImmediate),
            ],
        );
        let c = Rc::new(NodeClasses {
            timeout_proto: interp.persist(NanBox::handle(timeout.to_raw())),
            immediate_proto: interp.persist(NanBox::handle(immediate.to_raw())),
            list_proto: interp.persist(NanBox::handle(list.to_raw())),
            refed,
            has_primitive,
            async_id,
            trigger_id,
            frame,
        });
        with_store(|s| s.node_classes = Some(c.clone()));
        c
    }

    /// A prototype method of the classes.
    #[derive(Clone, Copy)]
    enum Method {
        Refresh,
        Unref,
        Ref,
        HasRef,
        Close,
        DisposeImmediate,
        Inspect,
        ToPrimitive,
    }

    fn method(
        cx: &mut Ctx<'_>,
        m: Method,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, NanBox> {
        let Some(c) = classes() else {
            return Ok(NanBox::undefined());
        };
        let id = own(cx, this, &c.async_id)
            .and_then(|v| v.as_number())
            .and_then(timer_id);
        match m {
            Method::Ref | Method::Unref => {
                let on = matches!(m, Method::Ref);
                let refed = own(cx, this, &c.refed).is_some_and(|v| cx.to_boolean(v));
                if refed != on {
                    put(cx, this, &c.refed, NanBox::boolean(on));
                    if let Some(id) = id {
                        set_timer_ref(id, on);
                    }
                }
                Ok(this)
            }
            Method::HasRef => {
                let refed = own(cx, this, &c.refed).is_some_and(|v| cx.to_boolean(v));
                Ok(NanBox::boolean(refed))
            }
            Method::Close => {
                clear_node_timer(cx, this, Clear::Timeout)?;
                Ok(this)
            }
            Method::DisposeImmediate => clear_node_timer(cx, this, Clear::Immediate),
            Method::ToPrimitive => {
                let v = own(cx, this, &c.async_id).unwrap_or(NanBox::undefined());
                let taken = own(cx, this, &c.has_primitive).is_some_and(|v| cx.to_boolean(v));
                if !taken && handle_of(this).is_some() {
                    put(cx, this, &c.has_primitive, NanBox::boolean(true));
                    if let Some(id) = id {
                        with_store(|s| {
                            if let Some(t) = s.timers.get_mut(&id) {
                                t.primitive = true;
                            }
                        });
                    }
                }
                Ok(v)
            }
            // `inspect(this, { ...options, depth: 0, customInspect: false })`.
            Method::Inspect => {
                let options = args.get(1).copied().unwrap_or(NanBox::undefined());
                let inspect = args.get(2).copied().unwrap_or(NanBox::undefined());
                if !cx.is_callable(inspect) {
                    return Ok(NanBox::undefined());
                }
                let opts = cx.new_object();
                if cx.is_object(options) {
                    for k in cx.own_keys(options) {
                        let v = cx.get(options, &k)?;
                        cx.set(opts, &k, v);
                    }
                }
                cx.set(opts, "depth", NanBox::number(0.0));
                cx.set(opts, "customInspect", NanBox::boolean(false));
                let u = cx.undefined();
                cx.call(inspect, u, &[this, opts])
            }
            Method::Refresh => {
                if let Some(id) = id
                    && refresh_timer(id)
                {
                    let start = with_store(|s| s.real_now().max(s.now).floor());
                    cx.set_property(this, "_idleStart", NanBox::number(start))?;
                    return Ok(this);
                }
                // Fired already: armed again, as a new async resource.
                let after = cx.get(this, "_idleTimeout")?.as_number().unwrap_or(-1.0);
                let cb = cx.get(this, "_onTimeout")?;
                if after >= 0.0 && cx.is_callable(cb) && handle_of(this).is_some() {
                    rearm(cx, &c, this, cb, after)?;
                }
                Ok(this)
            }
        }
    }

    /// Schedules the `Timeout` `t` that fired again (`refresh()`).
    fn rearm(
        cx: &mut Ctx<'_>,
        c: &NodeClasses,
        t: NanBox,
        cb: NanBox,
        after: f64,
    ) -> Result<(), NanBox> {
        let is_interval = cx.get(t, "_repeat")?.as_number().is_some();
        let list = cx.get(t, "_timerArgs")?;
        let extra: Vec<NanBox> = match cx.array_len(list) {
            Some(n) => (0..n).map(|i| cx.array_get(list, i)).collect(),
            None => Vec::new(),
        };
        let refed = own(cx, t, &c.refed).is_some_and(|v| cx.to_boolean(v));
        let primitive = own(cx, t, &c.has_primitive).is_some_and(|v| cx.to_boolean(v));
        let mut origin = capture(cx);
        origin.res = Some(cx.persist(t));
        let id = arm_timer(cx, cb, &extra, clamp_delay(after), is_interval, origin);
        with_store(|s| {
            if let Some(e) = s.timers.get_mut(&id) {
                e.primitive = primitive;
            }
        });
        if !refed {
            set_timer_ref(id, false);
        }
        cx.set_property(t, "_destroyed", NanBox::boolean(false))?;
        put(cx, t, &c.async_id, NanBox::number(origin.id));
        put(cx, t, &c.trigger_id, NanBox::number(origin.trigger));
        link(cx, c, t, after);
        announce(cx, origin, Kind::Timeout)
    }

    /// Links the `Timeout` `t` (of delay `after`) into a fresh one-timer
    /// `TimersList`, as its `_idlePrev` / `_idleNext` (from now).
    fn link(cx: &mut Ctx<'_>, c: &NodeClasses, t: NanBox, after: f64) {
        let start = with_store(|s| {
            s.list_ids += 1;
            (s.now.floor(), s.list_ids - 1)
        });
        let proto = cx
            .persistent(c.list_proto)
            .as_handle()
            .map(Handle::from_raw);
        let l = cx.interp_mut().realm_mut().new_object_with_proto(proto);
        let l = NanBox::handle(l.to_raw());
        cx.set(l, "_idleNext", t);
        cx.set(l, "_idlePrev", t);
        cx.set(l, "expiry", NanBox::number(start.0 + after));
        cx.set(l, "id", NanBox::number(start.1 as f64));
        cx.set(l, "msecs", NanBox::number(after));
        cx.set(l, "priorityQueuePosition", NanBox::number(1.0));
        cx.set(t, "_idleStart", NanBox::number(start.0));
        cx.set(t, "_idlePrev", l);
        cx.set(t, "_idleNext", l);
    }

    /// How Node's `ERR_INVALID_ARG_TYPE` shows the received `v`.
    fn received(cx: &mut Ctx<'_>, v: NanBox) -> String {
        if v.is_undefined() || v.is_null() {
            return alloc::format!(" Received {}", cx.interp_mut().display(v));
        }
        let ty = cx.type_of(v);
        if ty == "function" {
            let name = cx
                .get(v, "name")
                .ok()
                .map(|n| cx.interp_mut().display(n))
                .filter(|n| !n.is_empty());
            return alloc::format!(
                " Received function {}",
                name.as_deref().unwrap_or("<anonymous>")
            );
        }
        if cx.is_object(v) {
            let ctor = cx.get(v, "constructor").ok().filter(|c| cx.is_callable(*c));
            let name = ctor
                .and_then(|c| cx.get(c, "name").ok())
                .map(|n| cx.interp_mut().display(n))
                .filter(|n| !n.is_empty());
            return match name {
                Some(n) => alloc::format!(" Received an instance of {n}"),
                None => " Received [object Object]".into(),
            };
        }
        let shown = cx.interp_mut().display(v);
        let mut s = match ty {
            "string" => alloc::format!("'{shown}'"),
            "bigint" => alloc::format!("{shown}n"),
            _ => shown,
        };
        if s.chars().count() > 28 {
            s = s.chars().take(25).collect::<String>() + "...";
        }
        alloc::format!(" Received type {ty} ({s})")
    }

    /// Node's `validateFunction(callback, 'callback')`.
    fn validate_callback(cx: &mut Ctx<'_>, cb: NanBox) -> Result<(), NanBox> {
        if cx.is_callable(cb) {
            return Ok(());
        }
        let msg = alloc::format!(
            "The \"callback\" argument must be of type function.{}",
            received(cx, cb)
        );
        let e = cx.type_error(&msg);
        let code = cx.string("ERR_INVALID_ARG_TYPE");
        cx.set(e, "code", code);
        Err(e)
    }

    /// Node's `Timeout` delay: `after * 1`, and 1 for one that is not in
    /// [1, 2^31 - 1] (with a `TimeoutOverflowWarning` above it).
    fn timeout_delay(cx: &mut Ctx<'_>, after: NanBox) -> Result<f64, NanBox> {
        let d = cx.to_number(after)?;
        if d > 2_147_483_647.0 {
            let g = cx.global();
            let process = cx.get(g, "process")?;
            let emit = if cx.is_object(process) {
                cx.get(process, "emitWarning")?
            } else {
                NanBox::undefined()
            };
            if cx.is_callable(emit) {
                let shown = cx.interp_mut().display(NanBox::number(d));
                let msg = cx.string(&alloc::format!(
                    "{shown} does not fit into a 32-bit signed integer.\nTimeout duration was set to 1."
                ));
                let ty = cx.string("TimeoutOverflowWarning");
                cx.call(emit, process, &[msg, ty])?;
            }
        }
        Ok(clamp_delay(d))
    }

    /// Drops a resource object set for the next timer (the Node-shaped
    /// timers make their own).
    fn drop_next_res(cx: &mut Ctx<'_>) {
        if let Some(old) = take_next_res() {
            cx.release_persistent(old);
        }
    }

    /// The extra arguments of a timer, as its `_timerArgs` / `_argv`.
    fn rest_args(cx: &mut Ctx<'_>, extra: &[NanBox]) -> NanBox {
        if extra.is_empty() {
            NanBox::undefined()
        } else {
            cx.new_array(extra.to_vec())
        }
    }

    /// [`schedule_timer`] handing out a `Timeout`.
    fn schedule_node_timer(
        cx: &mut Ctx<'_>,
        args: &[NanBox],
        is_interval: bool,
    ) -> Result<NanBox, NanBox> {
        let cb = args.first().copied().unwrap_or(NanBox::undefined());
        validate_callback(cx, cb)?;
        let after = timeout_delay(cx, args.get(1).copied().unwrap_or(NanBox::undefined()))?;
        let extra = &args[2.min(args.len())..];
        let c = node_classes(cx);
        drop_next_res(cx);
        let mut origin = capture(cx);
        let proto = cx
            .persistent(c.timeout_proto)
            .as_handle()
            .map(Handle::from_raw);
        let t = cx.interp_mut().realm_mut().new_object_with_proto(proto);
        let t = NanBox::handle(t.to_raw());
        let timer_args = rest_args(cx, extra);
        let repeat = if is_interval {
            NanBox::number(after)
        } else {
            NanBox::null()
        };
        cx.set(t, "_idleTimeout", NanBox::number(after));
        cx.set(t, "_idlePrev", NanBox::null());
        cx.set(t, "_idleNext", NanBox::null());
        cx.set(t, "_idleStart", NanBox::null());
        cx.set(t, "_onTimeout", cb);
        cx.set(t, "_timerArgs", timer_args);
        cx.set(t, "_repeat", repeat);
        cx.set(t, "_destroyed", NanBox::boolean(false));
        put(cx, t, &c.refed, NanBox::boolean(true));
        put(cx, t, &c.has_primitive, NanBox::boolean(false));
        put(cx, t, &c.async_id, NanBox::number(origin.id));
        put(cx, t, &c.trigger_id, NanBox::number(origin.trigger));
        put(cx, t, &c.frame, NanBox::undefined());
        link(cx, &c, t, after);
        origin.res = Some(cx.persist(t));
        arm_timer(cx, cb, extra, after, is_interval, origin);
        announce(cx, origin, Kind::Timeout)?;
        Ok(t)
    }

    /// [`schedule_immediate`] handing out an `Immediate`.
    fn schedule_node_immediate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
        let cb = args.first().copied().unwrap_or(NanBox::undefined());
        validate_callback(cx, cb)?;
        let extra = &args[1.min(args.len())..];
        let c = node_classes(cx);
        drop_next_res(cx);
        let mut origin = capture(cx);
        let proto = cx
            .persistent(c.immediate_proto)
            .as_handle()
            .map(Handle::from_raw);
        let i = cx.interp_mut().realm_mut().new_object_with_proto(proto);
        let i = NanBox::handle(i.to_raw());
        let argv = rest_args(cx, extra);
        cx.set(i, "_idleNext", NanBox::null());
        cx.set(i, "_idlePrev", NanBox::null());
        cx.set(i, "_onImmediate", cb);
        cx.set(i, "_argv", argv);
        cx.set(i, "_destroyed", NanBox::boolean(false));
        put(cx, i, &c.refed, NanBox::boolean(true));
        put(cx, i, &c.async_id, NanBox::number(origin.id));
        put(cx, i, &c.trigger_id, NanBox::number(origin.trigger));
        put(cx, i, &c.frame, NanBox::undefined());
        origin.res = Some(cx.persist(i));
        queue_immediate(cx, cb, extra, origin);
        announce(cx, origin, Kind::Immediate)?;
        Ok(i)
    }

    /// How a `Timeout` / `Immediate` ended.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum End {
        /// It ran (a one-shot).
        Fired,
        /// `clearTimeout` / `clearInterval` / `close()`.
        ClearTimeout,
        /// `clearImmediate`.
        ClearImmediate,
    }

    /// Updates the `Timeout` / `Immediate` `t` as Node's at its end: a
    /// cleared `Timeout` loses its callback and delay; one that ended is
    /// `_destroyed` and off its list.
    fn settle(cx: &mut Ctx<'_>, c: &NodeClasses, t: NanBox, end: End) -> Result<(), NanBox> {
        if is_instance(cx, t, c.timeout_proto) {
            if end == End::ClearImmediate {
                return Ok(());
            }
            if end == End::ClearTimeout {
                let cb = cx.get(t, "_onTimeout")?;
                if !cx.to_boolean(cb) {
                    return Ok(());
                }
                cx.set_property(t, "_onTimeout", NanBox::null())?;
                if cx.get(t, "_destroyed").is_ok_and(|d| cx.to_boolean(d)) {
                    return Ok(());
                }
                cx.set_property(t, "_idleTimeout", NanBox::number(-1.0))?;
            }
            cx.set_property(t, "_destroyed", NanBox::boolean(true))?;
            cx.set_property(t, "_idlePrev", NanBox::null())?;
            cx.set_property(t, "_idleNext", NanBox::null())?;
        } else if end != End::ClearTimeout && is_instance(cx, t, c.immediate_proto) {
            cx.set_property(t, "_destroyed", NanBox::boolean(true))?;
            cx.set_property(t, "_onImmediate", NanBox::null())?;
        }
        Ok(())
    }

    /// [`clear_timer`] in a Node-shaped runtime.
    fn clear_node_timer(cx: &mut Ctx<'_>, v: NanBox, which: Clear) -> Result<NanBox, NanBox> {
        // (No object of ours before the classes exist.)
        let Some(c) = classes() else {
            return Ok(cx.undefined());
        };
        let (id, obj) = if cx.is_object(v) {
            let id = own(cx, v, &c.async_id)
                .and_then(|n| n.as_number())
                .and_then(timer_id);
            let Some(id) = id else {
                return Ok(cx.undefined());
            };
            (id, Some(v))
        } else {
            // A `Timeout`'s primitive (a number, or its string), once taken.
            if which != Clear::Timeout {
                return Ok(cx.undefined());
            }
            let id = match v.as_number() {
                Some(n) => timer_id(n),
                None if cx.type_of(v) == "string" => {
                    let s = cx.to_string(v)?;
                    s.parse::<u64>().ok().filter(|n| alloc::format!("{n}") == s)
                }
                None => None,
            };
            let Some(id) = id else {
                return Ok(cx.undefined());
            };
            (id, None)
        };
        // The pending entry, if it is this object's (or the primitive's).
        let res = with_store(|s| match which {
            Clear::Timeout => s
                .timers
                .get(&id)
                .filter(|t| obj.is_some() || t.primitive)
                .and_then(|t| t.origin.res),
            Clear::Immediate => s.immediates.get(&id).and_then(|i| i.origin.res),
        });
        let res = res.map(|r| cx.persistent(r));
        let pending = match (res, obj) {
            (Some(r), Some(o)) => r.as_handle() == o.as_handle(),
            (Some(_), None) => true,
            _ => false,
        };
        if let Some(t) = obj.or(res.filter(|_| pending)) {
            let end = match which {
                Clear::Timeout => End::ClearTimeout,
                Clear::Immediate => End::ClearImmediate,
            };
            settle(cx, &c, t, end)?;
        }
        if pending {
            cancel(cx, id, Some(which))?;
        }
        Ok(cx.undefined())
    }

    /// Marks the `Timeout` / `Immediate` `res` of a one-shot that ran as
    /// ended, as Node's are.
    fn settle_fired(interp: &mut Interp, res: u32) -> Result<(), ExecError> {
        let Some(c) = classes() else {
            return Ok(());
        };
        let Some(t) = interp.persistent(res) else {
            return Ok(());
        };
        interp
            .with_ctx(|cx| settle(cx, &c, t, End::Fired))
            .map_err(ExecError::Throw)
    }

    /// `queueMicrotask(cb)` — schedule `cb` onto the engine's existing promise-job
    /// (microtask) queue by adopting `Promise.resolve().then(cb)`.
    fn queue_microtask(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
        let cb = args.first().copied().unwrap_or_else(|| cx.undefined());
        if !cx.is_callable(cb) {
            return Err(cx.type_error("queueMicrotask requires a callable callback"));
        }
        let undef = cx.undefined();
        let promise = cx.resolved_promise(undef);
        let then = cx.get(promise, "then")?;
        cx.call(then, promise, &[cb])?;
        Ok(cx.undefined())
    }

    /// `process.nextTick(cb, ...args)` — enqueue onto the nextTick queue, drained
    /// before microtasks each turn.
    fn next_tick(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
        let cb = args.first().copied().unwrap_or_else(|| cx.undefined());
        if !cx.is_callable(cb) {
            return Err(cx.type_error("process.nextTick requires a callable callback"));
        }
        let extra: Vec<u32> = args.iter().skip(1).map(|v| cx.persist(*v)).collect();
        let cb_idx = cx.persist(cb);
        let origin = capture(cx);
        with_store(|s| {
            s.ticks.push_back(Tick {
                cb: cb_idx,
                args: extra,
                origin,
            });
        });
        announce(cx, origin, Kind::Tick)?;
        Ok(cx.undefined())
    }

    /// Runs the queued `process.nextTick` callbacks (and the ones they queue)
    /// from inside a host call — without draining microtasks.
    ///
    /// # Errors
    /// The first value a callback throws.
    pub fn run_ticks(cx: &mut Ctx<'_>) -> Result<(), NanBox> {
        while let Some(tick) = with_store(|s| s.ticks.pop_front()) {
            let callee = cx.persistent(tick.cb);
            let call_args: Vec<NanBox> = tick.args.iter().map(|i| cx.persistent(*i)).collect();
            let outer = enter(cx.interp_mut(), tick.origin, Kind::Tick);
            let outer = match outer {
                Ok(o) => o,
                Err(e) => return Err(cx.interp_mut().exec_error_value(e)),
            };
            let outcome = cx.call(callee, NanBox::undefined(), &call_args);
            let left = leave(
                cx.interp_mut(),
                tick.origin,
                Kind::Tick,
                outer,
                outcome.is_ok(),
            );
            cx.release_persistent(tick.cb);
            for i in &tick.args {
                cx.release_persistent(*i);
            }
            let retired = retire(cx, tick.origin, Kind::Tick);
            outcome?;
            if let Err(e) = left {
                return Err(cx.interp_mut().exec_error_value(e));
            }
            retired?;
        }
        Ok(())
    }

    /// Calls the pinned `cb` with the pinned `args` in the async context and
    /// with the async ids of `origin`, releasing them afterwards (and
    /// retiring the resource) when `release` (a one-shot).
    fn fire(
        interp: &mut Interp,
        cb: u32,
        args: &[u32],
        release: bool,
        origin: Origin,
        kind: Kind,
    ) -> Result<(), ExecError> {
        let callee = interp.persistent(cb).unwrap_or_else(NanBox::undefined);
        let call_args: Vec<NanBox> = args
            .iter()
            .map(|i| interp.persistent(*i).unwrap_or_else(NanBox::undefined))
            .collect();
        // A `Timeout` / `Immediate` object's callback runs with it as `this`,
        // as in Node.
        let this = match (kind, origin.res) {
            (Kind::Timeout | Kind::Immediate, Some(r)) => {
                interp.persistent(r).unwrap_or_else(NanBox::undefined)
            }
            _ => NanBox::undefined(),
        };
        let outer = enter(interp, origin, kind)?;
        // (A job of the loop's: from the top level, it may collect. What
        // this frame holds is persistent.)
        let outcome = interp.call_job(callee, this, &call_args);
        let left = leave(interp, origin, kind, outer, outcome.is_ok());
        let mut retired = Ok(());
        if release && let (Kind::Timeout | Kind::Immediate, Some(r)) = (kind, origin.res) {
            retired = settle_fired(interp, r);
        }
        if release {
            interp.release_persistent(cb);
            for i in args {
                interp.release_persistent(*i);
            }
            let r = interp
                .with_ctx(|cx| retire(cx, origin, kind))
                .map_err(ExecError::Throw);
            retired = retired.and(r);
        }
        outcome?;
        left?;
        retired
    }

    /// Runs every timer due by the cached loop time (each followed by the
    /// nextTick / microtask checkpoint). Returns how many fired.
    fn run_timers(interp: &mut Interp) -> Result<u64, ExecError> {
        let now = with_store(|s| s.now);
        let mut fired = 0;
        loop {
            // Pull the earliest due timer out. An interval is rescheduled *in
            // place* before firing, so a `clearInterval(id)` from within the
            // callback (which removes the entry) wins over the reschedule.
            let next = with_store(|s| {
                let (id, due) = s.first()?;
                if due > now {
                    return None;
                }
                let mut entry = s.remove(id)?;
                match entry.period {
                    Some(period) => {
                        // From when it ran (not when it was due), as Node does.
                        entry.due = now.max(due) + period;
                        entry.seq = s.next_seq();
                        let out = (entry.cb, entry.args.clone(), false, entry.origin);
                        s.insert(entry);
                        Some(out)
                    }
                    None => Some((entry.cb, entry.args, true, entry.origin)),
                }
            });
            let Some((cb, args, one_shot, origin)) = next else {
                break;
            };
            let r = fire(interp, cb, &args, one_shot, origin, Kind::Timeout)
                .and_then(|()| drain_jobs(interp));
            recover(interp, r)?;
            fired += 1;
            if fired >= SAFETY_CAP {
                break;
            }
        }
        Ok(fired)
    }

    /// Runs the immediates queued before the check phase began.
    fn run_immediates(interp: &mut Interp) -> Result<u64, ExecError> {
        let batch = with_store(|s| s.immediate_order.len());
        let mut fired = 0;
        for _ in 0..batch {
            let next = with_store(|s| {
                let id = s.immediate_order.pop_front()?;
                Some(s.remove_immediate(id))
            });
            let Some(next) = next else { break };
            // `None`: it was cleared.
            let Some(imm) = next else { continue };
            let r = fire(interp, imm.cb, &imm.args, true, imm.origin, Kind::Immediate)
                .and_then(|()| drain_jobs(interp));
            recover(interp, r)?;
            fired += 1;
        }
        Ok(fired)
    }

    /// Delivers one source event to its handler (then the checkpoint).
    fn dispatch(interp: &mut Interp, wake: Wake) -> Result<(), ExecError> {
        let (id, ev) = match wake {
            Wake::Data(id, b) => (id, SourceEvent::Data(b)),
            Wake::Closed(id) => (id, SourceEvent::Closed),
            Wake::Io(run, last) => {
                if last {
                    with_store(|s| s.pending_io = s.pending_io.saturating_sub(1));
                }
                let r = match run {
                    Some(f) => f(interp).and_then(|()| drain_jobs(interp)),
                    None => drain_jobs(interp),
                };
                return recover(interp, r);
            }
        };
        let closing = matches!(ev, SourceEvent::Closed);
        let handler = with_store(|s| {
            let src = s.sources.get_mut(&id)?;
            let h = src.handler.take();
            let origin = src.origin.map(|o| (o, src.kind));
            if closing {
                let src = s.sources.remove(&id)?;
                if src.refed {
                    s.refed_sources -= 1;
                }
            }
            h.map(|h| (h, origin))
        });
        let Some((mut handler, origin)) = handler else {
            return Ok(());
        };
        let r = match origin {
            None => run_handler(interp, &mut handler, ev),
            Some((o, kind)) => {
                let kind = Kind::Source(kind);
                let outer = enter(interp, o, kind)?;
                let r = run_handler(interp, &mut handler, ev);
                leave(interp, o, kind, outer, r.is_ok())?;
                if closing {
                    interp
                        .with_ctx(|cx| retire(cx, o, kind))
                        .map_err(ExecError::Throw)?;
                }
                r
            }
        };
        if !closing {
            // Put it back unless the handler closed its own source.
            with_store(|s| {
                if let Some(src) = s.sources.get_mut(&id) {
                    src.handler = Some(handler);
                }
            });
        }
        let r = r.and_then(|()| drain_jobs(interp));
        recover(interp, r)
    }

    /// Runs a source's handler, then the [`JobCall`] it handed back as a job
    /// of the loop's: from the top level it may collect, with nothing of the
    /// handler's on the stack any more (`call_job` roots the callee and the
    /// arguments; what the handler keeps is persistent).
    fn run_handler(
        interp: &mut Interp,
        handler: &mut Handler,
        ev: SourceEvent,
    ) -> Result<(), ExecError> {
        match interp.with_ctx(|cx| handler(cx, ev)) {
            Ok(Some(c)) => {
                interp.call_job(c.f, NanBox::undefined(), &c.args)?;
                if let Some(after) = c.after {
                    after();
                }
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(e) => Err(ExecError::Throw(e)),
        }
    }

    /// Hands an uncaught throw in `r` to `process`'s uncaught-exception
    /// handler when one is installed (Node's `uncaughtException`), then
    /// finishes the interrupted checkpoint. Without a handler, or when the
    /// handler itself throws, the error propagates.
    fn recover(interp: &mut Interp, mut r: Result<(), ExecError>) -> Result<(), ExecError> {
        loop {
            match r {
                Err(ExecError::Throw(v)) => {
                    // (Not while the program is being stopped from outside:
                    // a terminated worker unwinds.)
                    let stopping = interp
                        .realm()
                        .interrupt
                        .as_ref()
                        .is_some_and(crate::interrupt::Interrupt::is_tripped);
                    let hook = with_store(|s| s.uncaught_hook).filter(|_| !stopping);
                    let Some(hook) = hook else {
                        return Err(ExecError::Throw(v));
                    };
                    let f = interp.persistent(hook).unwrap_or_else(NanBox::undefined);
                    interp.call_with_this(f, NanBox::undefined(), &[v, NanBox::boolean(false)])?;
                    r = drain_jobs(interp);
                }
                other => return other,
            }
        }
    }

    /// Reports `error`, uncaught by the program (its main module threw), to
    /// `process`'s uncaught-exception handler — Node's `uncaughtException` /
    /// `uncaughtExceptionMonitor` — which either handles it (`Ok`: the
    /// program carries on with its event loop) or prints it and ends the
    /// process. Without a handler installed (no `node:` runtime) the error
    /// comes back.
    ///
    /// # Errors
    /// `error` when nothing handled it, or a throw from the handler.
    /// `from_promise`: the error is an ES module graph's evaluation failure
    /// (Node reports those with origin `unhandledRejection`).
    pub fn handle_uncaught(
        interp: &mut Interp,
        error: ExecError,
        from_promise: bool,
    ) -> Result<(), ExecError> {
        if from_promise
            && let ExecError::Throw(v) = error
            && let Some(hook) = with_store(|s| s.uncaught_hook)
        {
            let f = interp.persistent(hook).unwrap_or_else(NanBox::undefined);
            interp.call_with_this(f, NanBox::undefined(), &[v, NanBox::boolean(true)])?;
            let r = drain_jobs(interp);
            return recover(interp, r);
        }
        recover(interp, Err(error))
    }

    /// Passes the rejection-tracker events to `process`'s handler (as
    /// `[promise, reason, handled, asyncContext]`, the last the async
    /// context of a rejection, where `node:domain` finds its domain),
    /// releasing their handles.
    fn report_rejections(
        interp: &mut Interp,
        events: Vec<(u32, bool, Option<u32>)>,
    ) -> Result<(), ExecError> {
        let hook = with_store(|s| s.rejection_hook);
        let list: Vec<(NanBox, bool, NanBox)> = events
            .iter()
            .map(|&(idx, handled, ctx)| {
                (
                    interp.persistent(idx).unwrap_or_else(NanBox::undefined),
                    handled,
                    ctx.and_then(|c| interp.persistent(c))
                        .unwrap_or_else(NanBox::undefined),
                )
            })
            .collect();
        let r = match hook {
            Some(hook) => {
                let f = interp.persistent(hook).unwrap_or_else(NanBox::undefined);
                let mut items = Vec::with_capacity(list.len());
                for (p, handled, ctx) in &list {
                    let reason = interp
                        .promise_result(*p)
                        .map_or(NanBox::undefined(), |(_, v)| v);
                    let triple = interp.with_ctx(|cx| {
                        cx.new_array(alloc::vec![*p, reason, NanBox::boolean(*handled), *ctx])
                    });
                    items.push(triple);
                }
                let arr = interp.with_ctx(|cx| cx.new_array(items));
                interp
                    .call_with_this(f, NanBox::undefined(), &[arr])
                    .map(|_| ())
            }
            None => Ok(()),
        };
        for (idx, _, ctx) in events {
            interp.release_persistent(idx);
            if let Some(c) = ctx {
                interp.release_persistent(c);
            }
        }
        r
    }

    pub(super) fn run_event_loop(interp: &mut Interp) -> Result<(), ExecError> {
        let mut budget = 0u64;
        with_store(|s| {
            if s.loop_start.is_none() {
                s.loop_start = Some(Instant::now());
            }
        });
        let r = drain_jobs(interp);
        recover(interp, r)?;
        loop {
            // 1. timers
            with_store(TimerStore::update_now);
            budget += run_timers(interp)?;

            // `Atomics.waitAsync` promises parked on the agents' scheduler
            // (a `worker_threads` agent sharing memory) settle here, and keep
            // the loop alive meanwhile.
            let async_waits = interp.has_pool_waiters();
            if async_waits && interp.agent_settle_async_wakes() {
                let r = drain_jobs(interp);
                recover(interp, r)?;
            }

            // 2. poll: wait for I/O (no longer than the next timer; not at all
            // with immediates pending), then run what arrived.
            let wait = with_store(|s| {
                if !s.alive() && !async_waits {
                    return None;
                }
                if !s.immediate_order.is_empty() {
                    return Some(Some(0.0));
                }
                let next = s.first().map(|(_, due)| (due - s.real_now()).max(0.0));
                if async_waits {
                    return Some(Some(next.map_or(5.0, |ms| ms.min(5.0))));
                }
                Some(next)
            });
            let Some(wait) = wait else { break };
            // (A `$262.agent` releases the scheduler's baton while it blocks
            // here.)
            let idle_from = wait.is_none_or(|ms| ms > 0.0).then(Instant::now);
            let first = interp.agent_blocking(|| {
                with_store(|s| match wait {
                    Some(ms) if ms <= 0.0 => s.rx.try_recv().ok(),
                    // Virtual time with nothing else in flight: jump to the timer.
                    Some(ms) if s.virtual_time && s.refed_sources == 0 && s.pending_io == 0 => {
                        s.skew += ms;
                        s.rx.try_recv().ok()
                    }
                    Some(ms) => s.rx.recv_timeout(Duration::from_secs_f64(ms / 1000.0)).ok(),
                    None => s.rx.recv().ok(),
                })
            });
            with_store(|s| {
                if let Some(t) = idle_from {
                    s.idle_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
                s.update_now();
            });
            if let Some(w) = first {
                dispatch(interp, w)?;
                for _ in 1..POLL_BATCH {
                    let Some(w) = with_store(|s| s.rx.try_recv().ok()) else {
                        break;
                    };
                    dispatch(interp, w)?;
                }
            }

            // 3. check
            budget += run_immediates(interp)?;

            budget += 1;
            if budget >= SAFETY_CAP {
                break;
            }
        }
        Ok(())
    }

    /// Drains the nextTick queue (highest priority) and then the microtask queue,
    /// repeating until both are empty — a nextTick may enqueue microtasks and a
    /// microtask may enqueue nextTicks, so this runs to a joint fixpoint with
    /// nextTick always taking precedence.
    fn drain_jobs(interp: &mut Interp) -> Result<(), ExecError> {
        for i in with_store(|s| core::mem::take(&mut s.orphans)) {
            interp.release_persistent(i);
        }
        loop {
            // All currently-queued nextTicks (draining ones they enqueue too).
            while let Some(tick) = with_store(|s| s.ticks.pop_front()) {
                fire(interp, tick.cb, &tick.args, true, tick.origin, Kind::Tick)?;
            }
            // Then the promise-job (microtask) queue, outside any callback
            // (a promise job's async ids are 0 unless a hook gives it its
            // own, as in Node).
            let outer = with_store(|s| {
                let o = (s.exec_id, s.trigger_id, s.exec_kind, s.exec_res);
                s.exec_id = 0.0;
                s.trigger_id = 0.0;
                s.exec_kind = "";
                s.exec_res = None;
                o
            });
            let drained = interp.drain_microtasks_job();
            with_store(|s| {
                (s.exec_id, s.trigger_id, s.exec_kind, s.exec_res) = outer;
            });
            drained?;
            // If a microtask enqueued a nextTick, loop; otherwise process the
            // promise rejections this checkpoint left unhandled (or handled
            // late), whose listeners may queue more work.
            if with_store(|s| s.ticks.is_empty()) {
                let events = interp.take_promise_rejections_in_context();
                if !events.is_empty() {
                    report_rejections(interp, events)?;
                    continue;
                }
                // A `FinalizationRegistry` cleanup a collection queued runs
                // as a task of its own, its jobs drained after it (as in
                // Node: `HostEnqueueFinalizationRegistryCleanupJob`) — from the
                // loop itself, never a checkpoint inside a call.
                if !interp.at_top_level() || !interp.run_finalization_cleanup()? {
                    break;
                }
            }
        }
        Ok(())
    }
}
