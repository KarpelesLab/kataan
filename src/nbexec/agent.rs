//! The Test262 `$262.agent` host hooks and `Atomics.waitAsync`.
//!
//! # The agent model
//!
//! With the `std` feature, `$262.agent.start(src)` spawns a **real OS thread
//! running its own [`Interp`]** — its own heap, realm and intrinsics, matching
//! the spec's agent isolation. The agents share only what the spec says they
//! share, all of it owned by the [`AgentPool`](super::agent_pool::AgentPool):
//! the Shared Data Blocks of broadcast `SharedArrayBuffer`s, the report queue,
//! and the `(block, byte index)` waiter lists. A single execution baton means at
//! most one Test262 agent runs JS at a time, so the interleaving is
//! deterministic; a host's `worker_threads` agents share the waiter lists but
//! not the baton, and run in parallel (the blocks are race-safe either way);
//! see `agent_pool` for the full argument.
//!
//! That buys the thing a cooperative single-stack model cannot express: a worker
//! can **block inside `Atomics.wait`**, mid-callback, and be resumed later by
//! another agent's `Atomics.notify`.
//!
//! - **`start(src)`** spawns the agent and returns once it has evaluated `src`
//!   and reached its first blocking point (so a `broadcast` issued next is never
//!   lost).
//! - **`broadcast(sab)` / `safeBroadcast(sab)`** hands the buffer's Shared Data
//!   Block to every worker, which re-materializes a `SharedArrayBuffer` object
//!   over the *same* block in its own heap and invokes its `receiveBroadcast`
//!   callback.
//! - **`report(msg)` / `getReport()`** are the pool's shared FIFO.
//! - **`Atomics.wait`** parks the calling agent on the pool's waiter list;
//!   **`Atomics.notify`** wakes up to `count` of them in FIFO order;
//!   **`Atomics.waitAsync`** adds a waiter its owner settles a promise for when
//!   its event loop next runs.
//!
//! Without `std` there are no threads: `$262.agent.start` keeps the older
//! cooperative approximation (the worker runs eagerly to completion in a fresh
//! realm of the *same* `Interp`), which lands every test that does not need a
//! worker to block.

use super::*;

/// How [`Interp::atomics_park_async_shared`] went.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AsyncPark {
    /// No cross-agent waiter list applies: park on the agent's own.
    NoPool,
    /// Another agent changed the element meanwhile.
    NotEqual,
    /// Parked on the pool's list.
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    Parked,
}

/// Stops one agent's blocking `Atomics.wait` from another thread (see
/// [`Interp::agent_canceller`]).
#[cfg(feature = "std")]
#[cfg_attr(not(feature = "host"), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct AgentCanceller {
    pool: alloc::sync::Arc<super::agent_pool::AgentPool>,
    id: usize,
}

#[cfg(feature = "std")]
#[cfg_attr(not(feature = "host"), allow(dead_code))]
impl AgentCanceller {
    /// Makes the agent's current and future waits return at once.
    pub(crate) fn cancel(&self) {
        self.pool.cancel(self.id);
    }
}

/// The worker-side JS prelude `$262.agent.start` prepends to the worker source,
/// building a `$262.agent` bound to the host natives installed in every realm.
const WORKER_AGENT_PRELUDE: &str = r#"
var $262 = {
  global: this,
  agent: {
    report: function (m) { $262_agent_report(m); },
    receiveBroadcast: function (f) { $262_agent_receiveBroadcast(f); },
    leaving: function () {},
    sleep: function (ms) { $262_agent_sleep(ms); },
    monotonicNow: function () { return $262_agent_monotonicNow(); }
  }
};
"#;

/// Native stack for a worker agent's thread. A worker runs a full `Interp`
/// (whose bytecode compiler recurses per AST node), so it needs real
/// headroom — but the
/// reservation counts against the process's *address space*, and a program may
/// start many agents, so this is deliberately well below what an embedder gives
/// the main thread.
#[cfg(feature = "std")]
const WORKER_STACK_BYTES: usize = 64 * 1024 * 1024;

/// The body of a worker agent's thread: build an `Interp` of its own, evaluate
/// the worker source in it, then serve broadcasts until the pool shuts down.
///
/// Nothing from the parent agent crosses the thread boundary except the pool
/// `Arc` and the source text — the `Interp`, its heap and every `NanBox` are
/// created and dropped here.
#[cfg(feature = "std")]
fn worker_main(
    pool: alloc::sync::Arc<super::agent_pool::AgentPool>,
    id: usize,
    source: String,
    limits: crate::limits::Limits,
) {
    pool.acquire();
    // `program` must outlive `interp` (which borrows it); locals drop in reverse
    // declaration order, so declaring it first is what makes this compile.
    let program = match crate::parser::Parser::parse_program(&source) {
        Ok(p) => p,
        Err(_) => {
            pool.finish(id);
            pool.release();
            return;
        }
    };
    // The parent's limits, so the worker gets the same host hooks (the
    // `$262_agent_*` natives its prelude binds) and resource caps.
    let mut interp = Interp::new_with_limits(limits);
    interp.agent.pool = Some(pool.clone());
    interp.agent.id = id;
    // The worker's VM loop back-edges are scheduling points too: a worker that
    // spins on shared memory must hand the baton on like the main agent does.
    interp.realm.agents_active = true;
    // A throw escaping the worker source is the worker's own business — a real
    // agent runs independently and the main agent observes it only as a missing
    // report. The source runs on the hosted bytecode VM, like the main script.
    let _ = interp.run(&program);
    // Serve broadcasts. `recv_broadcast` releases the baton while idle and
    // returns `None` once the pool is shutting down.
    while let Some(block) = pool.recv_broadcast(id) {
        let _ = interp.agent_receive_block(block);
    }
    pool.finish(id);
}

impl Interp {
    /// The shared scheduler, creating it (and taking the baton) on first use.
    /// Only the main agent reaches the creating branch: a worker's `Interp` is
    /// handed the pool before it runs any code.
    #[cfg(feature = "std")]
    fn agent_pool(&mut self) -> alloc::sync::Arc<super::agent_pool::AgentPool> {
        if let Some(p) = &self.agent.pool {
            return p.clone();
        }
        let pool = alloc::sync::Arc::new(super::agent_pool::AgentPool::new());
        // The main agent runs as agent 0 and must hold the baton like any other.
        pool.acquire();
        self.agent.pool = Some(pool.clone());
        self.agent.id = 0;
        self.realm.agents_active = true;
        pool
    }

    /// A scheduling point: hand the baton to the next agent in line, then take it
    /// back. Called on every loop back-edge and after each macrotask, so an agent
    /// that spins on shared memory (`$262.agent.waitUntil`, or a worker's
    /// `while (Atomics.load(…) === 0);`) still lets the others run. A no-op — one
    /// `Option` test — until a `$262.agent` has actually been started.
    ///
    /// # Errors
    /// Returns [`ExecError::Unsupported`] once the pool is shutting down, which
    /// unwinds the agent's whole stack (a `catch` never sees it) so its thread
    /// can exit even from an unbounded spin loop.
    #[inline]
    /// Observes a host interrupt at a loop back-edge (see [`crate::interrupt`]).
    ///
    /// Returns the non-catchable [`ExecError::Interrupted`], so a `try`/`catch`
    /// around the loop body cannot swallow the deadline. Costs a null test on an
    /// `Option` when no watchdog is installed.
    pub(crate) fn check_interrupt(&self) -> Result<(), ExecError> {
        if self
            .realm
            .interrupt
            .as_ref()
            .is_some_and(crate::interrupt::Interrupt::is_tripped)
        {
            return Err(ExecError::Interrupted);
        }
        Ok(())
    }

    pub(crate) fn agent_tick(&mut self) -> Result<(), ExecError> {
        self.check_interrupt()?;
        #[cfg(feature = "std")]
        if let Some(pool) = &self.agent.pool
            && pool.yield_baton()
        {
            return Err(ExecError::Unsupported("$262.agent shutdown"));
        }
        Ok(())
    }

    /// Makes this interpreter an agent of the host's shared waiter lists (one
    /// [parallel](super::agent_pool::AgentPool::parallel) pool per process;
    /// the `worker_threads` agents that share memory), so its
    /// `Atomics.wait` / `notify` reach the other agents. The agents keep
    /// running in parallel — a shared block is race-safe by construction —
    /// so joining costs the VM nothing (its back-edges stay free of
    /// scheduling points). Called before a shared block crosses to or from
    /// another thread; a no-op once joined. Returns this agent's id in the
    /// pool.
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn join_host_agents(&mut self) -> usize {
        if self.agent.pool.is_some() {
            return self.agent.id;
        }
        static HOST_POOL: std::sync::OnceLock<alloc::sync::Arc<super::agent_pool::AgentPool>> =
            std::sync::OnceLock::new();
        let pool = HOST_POOL
            .get_or_init(|| alloc::sync::Arc::new(super::agent_pool::AgentPool::parallel()))
            .clone();
        let id = pool.register();
        self.agent.pool = Some(pool);
        self.agent.id = id;
        id
    }

    /// Whether this interpreter is an agent of a scheduler.
    #[cfg(feature = "std")]
    #[must_use]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn in_agent_pool(&self) -> bool {
        self.agent.pool.is_some()
    }

    /// Runs `f` (a host's blocking wait outside JS: its event loop's poll)
    /// with the baton released, so the other agents run meanwhile.
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn agent_blocking<R>(&self, f: impl FnOnce() -> R) -> R {
        let Some(pool) = &self.agent.pool else {
            return f();
        };
        pool.release();
        let r = f();
        pool.acquire();
        r
    }

    /// This host agent's thread is ending: leave the scheduler.
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn leave_host_agents(&mut self) {
        if let Some(pool) = self.agent.pool.take() {
            pool.leave(self.agent.id);
            self.realm.agents_active = false;
        }
    }

    /// A handle that stops this agent's blocking waits from another thread
    /// (`worker.terminate()`): `None` until it joined a scheduler.
    #[cfg(feature = "std")]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn agent_canceller(&self) -> Option<AgentCanceller> {
        Some(AgentCanceller {
            pool: self.agent.pool.clone()?,
            id: self.agent.id,
        })
    }

    /// Whether `Atomics.waitAsync` promises of this agent wait on the
    /// scheduler (a host's event loop then polls them).
    #[cfg(feature = "std")]
    #[must_use]
    #[cfg_attr(not(feature = "host"), allow(dead_code))]
    pub(crate) fn has_pool_waiters(&self) -> bool {
        !self.agent.pool_waiters.is_empty()
    }

    /// `$262.agent.start(src)` — spawn a worker agent.
    pub(crate) fn agent_start(&mut self, src: NanBox) -> Result<NanBox, ExecError> {
        let source = self.coerce_to_string(src)?;
        #[cfg(feature = "std")]
        let started = self.agent_start_threaded(&source);
        #[cfg(not(feature = "std"))]
        let started = self.agent_start_cooperative(&source);
        started
    }

    /// `$262.agent.start` with threads: the agent gets its own OS thread and its
    /// own `Interp`, and `start` returns only once it has evaluated `source` and
    /// reached its first blocking point — a host delivers a later `broadcast` to
    /// every agent already `start`ed, so returning before it registered
    /// `receiveBroadcast` would drop that broadcast on the floor.
    #[cfg(feature = "std")]
    fn agent_start_threaded(&mut self, source: &str) -> Result<NanBox, ExecError> {
        let pool = self.agent_pool();
        let id = pool.register();
        let full = alloc::format!("{WORKER_AGENT_PRELUDE}{source}");
        let worker_pool = pool.clone();
        let limits = self.realm.limits;
        match std::thread::Builder::new()
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                crate::stack::set_thread_stack_size(WORKER_STACK_BYTES);
                worker_main(worker_pool, id, full, limits);
            }) {
            Ok(h) => self.agent.workers.push(h),
            Err(_) => return Err(self.type_error("$262.agent.start: cannot spawn an agent")),
        }
        pool.await_started(id);
        Ok(NanBox::undefined())
    }

    /// `$262.agent.start` without threads: run the worker eagerly to completion
    /// in a fresh realm of this same `Interp`. A worker that only registers
    /// `receiveBroadcast` defers its work to `broadcast`; one that would *block*
    /// in `Atomics.wait` cannot be expressed at all on this path.
    #[cfg(not(feature = "std"))]
    fn agent_start_cooperative(&mut self, source: &str) -> Result<NanBox, ExecError> {
        let idx = self.create_realm_env();
        // (Its broadcasts name it by index: never freed.)
        self.created_realms[idx].pinned = true;
        let full = alloc::format!("{WORKER_AGENT_PRELUDE}{source}");
        let saved = self.agent.current_agent_realm;
        self.agent.current_agent_realm = Some(idx);
        let result = self.eval_source_in_realm(idx, &full);
        self.agent.current_agent_realm = saved;
        match result {
            Ok(_) | Err(ExecError::Throw(_)) => Ok(NanBox::undefined()),
            Err(other) => Err(other),
        }
    }

    /// `$262.agent.broadcast(sab)` / `safeBroadcast(sab)` — deliver `sab` to every
    /// worker agent's registered `receiveBroadcast` callback.
    pub(crate) fn agent_broadcast(&mut self, sab: NanBox) -> Result<NanBox, ExecError> {
        #[cfg(feature = "std")]
        if let Some(pool) = self.agent.pool.clone() {
            // Hand over the buffer's Shared Data Block, not the object: each agent
            // builds its own `SharedArrayBuffer` over the same bytes.
            // A shared `WebAssembly.Memory` travels as its block plus its
            // maximum: each worker gets a Memory of its own over the bytes.
            let h = sab.as_handle().map(Handle::from_raw);
            if let Some((block, max)) = h.and_then(|h| self.wasm_shared_memory_parts(h)) {
                pool.broadcast(&super::agent_pool::Broadcast {
                    block,
                    wasm_memory_max: Some(max),
                });
            } else if let Some(block) = h.and_then(|h| self.shared_block_of_buffer(h)) {
                pool.broadcast(&super::agent_pool::Broadcast {
                    block,
                    wasm_memory_max: None,
                });
            }
            // Give the workers a first slice immediately, so the usual
            // `waitUntil(…)` spin that follows has something to observe.
            self.agent_tick()?;
            return Ok(NanBox::undefined());
        }
        let cbs = core::mem::take(&mut self.agent.broadcasts);
        for (idx, cb) in cbs {
            if idx < self.created_realms.len() {
                let saved_intrinsics = self.realm.intrinsics_snapshot();
                let saved_gt = self.global_this;
                self.realm
                    .restore_intrinsics(self.created_realms[idx].intrinsics);
                self.global_this = self.created_realms[idx].global_this;
                let child_intl = core::mem::take(&mut self.created_realms[idx].intl_protos);
                let saved_intl = self.realm.replace_intl_protos(child_intl);
                let held = self.hold_env(super::gc::HeldEnv {
                    realm: self.cur_realm,
                    vals: alloc::vec![saved_gt, cb, sab],
                    handles: saved_intl
                        .values()
                        .copied()
                        .chain(super::gc::intrinsic_handles(&saved_intrinsics))
                        .collect(),
                    ..Default::default()
                });
                // A worker callback is an independent agent: its faults are only
                // ever observed by the main agent through (missing) reports.
                let _ = self.call(cb, &[sab]);
                self.release_env(held);
                self.created_realms[idx].intl_protos = self.realm.replace_intl_protos(saved_intl);
                self.realm.restore_intrinsics(saved_intrinsics);
                self.global_this = saved_gt;
            } else {
                let _ = self.call(cb, &[sab]);
            }
        }
        Ok(NanBox::undefined())
    }

    /// The receiving half of a broadcast, in a worker agent: build a
    /// `SharedArrayBuffer` over the broadcast block *in this agent's own heap*
    /// and run every registered `receiveBroadcast` callback with it, then drain
    /// this agent's event loop (an `async` callback parks on `await` and finishes
    /// there).
    #[cfg(feature = "std")]
    pub(crate) fn agent_receive_block(
        &mut self,
        msg: super::agent_pool::Broadcast,
    ) -> Result<(), ExecError> {
        let obj = match msg.wasm_memory_max {
            Some(max) => self.wasm_memory_over_shared(msg.block, max),
            None => self.make_array_buffer_over_shared(msg.block),
        };
        let arg = NanBox::handle(obj.to_raw());
        for (_, cb) in core::mem::take(&mut self.agent.broadcasts) {
            // As above: a worker's throw is not the main agent's to observe.
            match self.call(cb, &[arg]) {
                Ok(_) | Err(ExecError::Throw(_)) => {}
                Err(other) => return Err(other),
            }
        }
        self.run_event_loop()
    }

    /// The Shared Data Block backing the `ArrayBuffer` object `buffer`, if it has
    /// one (i.e. it is a `SharedArrayBuffer`).
    #[cfg(feature = "std")]
    fn shared_block_of_buffer(
        &self,
        buffer: Handle,
    ) -> Option<alloc::sync::Arc<crate::cell::SharedBlock>> {
        // A typed array stands in for its `[[ViewedArrayBuffer]]`: `broadcast` is
        // documented to take the buffer, but hosts accept the view too.
        let buffer = match self.realm.typed_array_object(buffer) {
            Some(b) => b,
            None => buffer,
        };
        let bytes = self
            .realm
            .get_property(buffer, ARRAY_BUFFER_BYTES)?
            .as_handle()
            .map(Handle::from_raw)?;
        self.realm.shared_block_at(bytes)
    }

    /// `$262.agent.report(msg)` — push `ToString(msg)` onto the shared queue.
    pub(crate) fn agent_report(&mut self, msg: NanBox) -> Result<NanBox, ExecError> {
        let s = self.coerce_to_string(msg)?;
        #[cfg(feature = "std")]
        if let Some(pool) = &self.agent.pool {
            pool.push_report(s);
            return Ok(NanBox::undefined());
        }
        self.agent.reports.push_back(s);
        Ok(NanBox::undefined())
    }

    /// `$262.agent.getReport()` — pop the front of the shared queue, or `null`.
    pub(crate) fn agent_get_report(&mut self) -> NanBox {
        #[cfg(feature = "std")]
        if let Some(pool) = self.agent.pool.clone() {
            return match pool.pop_report() {
                Some(s) => self.new_str(&s),
                None => NanBox::null(),
            };
        }
        match self.agent.reports.pop_front() {
            Some(s) => self.new_str(&s),
            None => NanBox::null(),
        }
    }

    /// `$262.agent.getReportAsync()` — the report (string / `null`), in a promise.
    pub(crate) fn agent_get_report_async(&mut self) -> Result<NanBox, ExecError> {
        let v = self.agent_get_report();
        let p = self.fresh_promise();
        self.resolve_with(p, v);
        Ok(NanBox::handle(p.to_raw()))
    }

    /// `$262.agent.receiveBroadcast(cb)` — register `cb` to receive the next
    /// `broadcast`.
    pub(crate) fn agent_receive_broadcast(&mut self, cb: NanBox) -> Result<NanBox, ExecError> {
        let idx = self.agent.current_agent_realm.unwrap_or(usize::MAX);
        self.agent.broadcasts.push((idx, cb));
        Ok(NanBox::undefined())
    }

    /// `$262.agent.sleep(ms)` — yield to the other agents for `ms`.
    ///
    /// With a pool this is a *real* sleep with the baton released, so the agents
    /// it is meant to let run actually run (`$262.agent.tryYield` and the
    /// `getReport` poll loop are built on it). The virtual clock advances by at
    /// least `ms` either way, so `monotonicNow()` sees the sleep.
    pub(crate) fn agent_sleep(&mut self, ms: f64) {
        let ms = if ms.is_finite() && ms > 0.0 { ms } else { 0.0 };
        #[cfg(feature = "std")]
        if let Some(pool) = self.agent.pool.clone() {
            let elapsed = pool.sleep(ms);
            self.virtual_now += elapsed.max(ms);
            return;
        }
        self.virtual_now += ms;
    }

    /// `$262.agent.monotonicNow()` — reads the virtual clock (ms). It advances
    /// when macrotasks (timeouts) fire and, with a pool, by the real time an
    /// agent spends sleeping or parked in `Atomics.wait`/`waitAsync` — so a
    /// worker that measures `monotonicNow()` around a wait observes the block.
    pub(crate) fn agent_monotonic_now(&mut self) -> f64 {
        self.virtual_now
    }

    // --- Atomics.wait / notify / waitAsync ---

    /// The wait-location key `(backing-buffer handle, absolute byte index)` for
    /// element `idx` of the waitable typed array `ta`.
    fn atomics_wait_key(&self, ta: Handle, idx: usize, kind: u8) -> (u64, usize) {
        let buffer = self.realm.typed_array_object(ta).map_or(0, |h| h.to_raw());
        let (_, byte_index) = self.atomics_byte_index(ta, idx, kind);
        (buffer, byte_index)
    }

    /// The absolute byte offset of element `idx` of `ta` within its buffer, plus
    /// the element size — the spec's `indexedPosition = (i × elementSize) + offset`.
    fn atomics_byte_index(&self, ta: Handle, idx: usize, kind: u8) -> (usize, usize) {
        let size = if crate::nbexec::is_bigint_kind(kind) {
            8
        } else {
            4
        };
        let offset = self.realm.typed_byte_offset(ta).unwrap_or(0);
        (size, offset + idx * size)
    }

    /// The pool wait-location key `(Shared Data Block identity, byte index)` —
    /// the spec's `GetWaiterList(block, i)` pair — or `None` when this agent has
    /// no pool or the buffer is not a shared one.
    #[cfg(feature = "std")]
    fn atomics_pool_key(&self, ta: Handle, idx: usize, kind: u8) -> Option<(usize, usize)> {
        let (_, block, byte_index, _) = self.atomics_pool_location(ta, idx, kind)?;
        Some((block, byte_index))
    }

    /// [`Interp::atomics_pool_key`] plus the block itself and the element
    /// size: `(block, block id, byte index, size)`.
    #[cfg(feature = "std")]
    fn atomics_pool_location(
        &self,
        ta: Handle,
        idx: usize,
        kind: u8,
    ) -> Option<(
        alloc::sync::Arc<crate::cell::SharedBlock>,
        usize,
        usize,
        usize,
    )> {
        let buffer = self.realm.typed_array_object(ta)?;
        let block = self.shared_block_of_buffer(buffer)?;
        let (size, byte_index) = self.atomics_byte_index(ta, idx, kind);
        let id = super::agent_pool::block_id(&block);
        Some((block, id, byte_index, size))
    }

    /// A blocking `Atomics.wait` whose value comparison already succeeded:
    /// re-check the element against `expected` (its raw little-endian bits)
    /// under the waiter-list lock — another thread may have stored to it
    /// since (`"not-equal"`) — then park on the pool's waiter list until a
    /// matching `Atomics.notify` (`"ok"`) or the timeout (`"timed-out"`).
    /// Returns `None` when there is no pool or the buffer is not shared,
    /// leaving the caller on the single-agent model.
    #[cfg(feature = "std")]
    pub(crate) fn atomics_wait_blocking(
        &mut self,
        ta: Handle,
        idx: usize,
        kind: u8,
        timeout: f64,
        expected: u64,
    ) -> Option<&'static str> {
        let pool = self.agent.pool.clone()?;
        let (shared, block, byte_index, size) = self.atomics_pool_location(ta, idx, kind)?;
        let still = || shared.atomic_load(byte_index, size) == Some(expected);
        let Some((outcome, elapsed)) = pool.wait(self.agent.id, block, byte_index, timeout, still)
        else {
            return Some("not-equal");
        };
        // A completed timeout must be visible on the virtual clock even if the
        // condvar returned a hair early.
        self.virtual_now += match outcome {
            super::agent_pool::WaitOutcome::TimedOut if timeout.is_finite() => elapsed.max(timeout),
            _ => elapsed,
        };
        Some(match outcome {
            super::agent_pool::WaitOutcome::Ok => "ok",
            super::agent_pool::WaitOutcome::TimedOut => "timed-out",
        })
    }

    /// `Atomics.notify(view, idx, count)` core: wake up to `count` waiters parked
    /// on this location and return the number woken. With a pool that is the
    /// cross-agent waiter list (blocking `wait` *and* `waitAsync` waiters, in
    /// FIFO order); the same-agent list below is the no-pool path.
    pub(crate) fn atomics_notify(&mut self, ta: Handle, idx: usize, kind: u8, count: f64) -> usize {
        #[cfg(feature = "std")]
        if let Some(pool) = self.agent.pool.clone()
            && let Some((block, byte_index)) = self.atomics_pool_key(ta, idx, kind)
        {
            return pool.notify(block, byte_index, count);
        }
        let (buffer, byte_index) = self.atomics_wait_key(ta, idx, kind);
        let mut to_resolve = Vec::new();
        let mut remaining = count;
        let mut i = 0;
        while i < self.agent.waiters.len() {
            if remaining <= 0.0 {
                break;
            }
            let w = &self.agent.waiters[i];
            if w.buffer == buffer && w.byte_index == byte_index {
                to_resolve.push(self.agent.waiters.remove(i).promise);
                remaining -= 1.0;
            } else {
                i += 1;
            }
        }
        let woken = to_resolve.len();
        for p in to_resolve {
            let ok = self.new_str("ok");
            self.settle(p, ok, true);
        }
        woken
    }

    /// Adds an `Atomics.waitAsync` waiter to the *pool's* waiter list, where
    /// every agent's `Atomics.notify` can see it, keeping only the `waiter id →
    /// promise` mapping here — once the element, re-read under the waiter-list
    /// lock, still holds `expected`. `NoPool` (no pool, or a non-shared
    /// buffer) leaves the caller on the same-agent waiter list.
    #[cfg(feature = "std")]
    fn atomics_park_async_shared(
        &mut self,
        ta: Handle,
        idx: usize,
        kind: u8,
        timeout: f64,
        expected: u64,
        promise: Handle,
    ) -> AsyncPark {
        let Some(pool) = self.agent.pool.clone() else {
            return AsyncPark::NoPool;
        };
        let Some((shared, block, byte_index, size)) = self.atomics_pool_location(ta, idx, kind)
        else {
            return AsyncPark::NoPool;
        };
        let still = || shared.atomic_load(byte_index, size) == Some(expected);
        let Some(id) = pool.park_async(self.agent.id, block, byte_index, timeout, still) else {
            return AsyncPark::NotEqual;
        };
        self.agent.pool_waiters.push((id, promise));
        AsyncPark::Parked
    }

    /// Without threads there is no cross-agent waiter list to park on.
    #[cfg(not(feature = "std"))]
    fn atomics_park_async_shared(
        &mut self,
        _ta: Handle,
        _idx: usize,
        _kind: u8,
        _timeout: f64,
        _expected: u64,
        _promise: Handle,
    ) -> AsyncPark {
        AsyncPark::NoPool
    }

    /// `Atomics.waitAsync(view, idx, value, timeout)` core (after validation and
    /// the `value`/`timeout` coercions). Returns the spec `{ async, value }`
    /// result object: a value mismatch is `{ false, "not-equal" }`, a non-positive
    /// timeout `{ false, "timed-out" }`, otherwise `{ true, <promise> }` parked
    /// until a matching `notify` (→ `"ok"`) or the timeout (→ `"timed-out"`).
    pub(crate) fn atomics_wait_async(
        &mut self,
        ta: Handle,
        idx: usize,
        kind: u8,
        equal: bool,
        timeout: f64,
        expected: u64,
    ) -> NanBox {
        let result = self.realm.new_object();
        let resolved = |slf: &mut Self, s: &str| -> NanBox {
            let v = slf.new_str(s);
            slf.realm
                .set_property(result, "async", NanBox::boolean(false));
            slf.realm.set_property(result, "value", v);
            NanBox::handle(result.to_raw())
        };
        if !equal {
            return resolved(self, "not-equal");
        }
        // ToNumber(timeout) with NaN → +Infinity, negatives clamped to 0.
        let t = if timeout.is_nan() {
            f64::INFINITY
        } else {
            timeout.max(0.0)
        };
        if t <= 0.0 {
            return resolved(self, "timed-out");
        }
        let promise = self.fresh_promise();
        let park = self.atomics_park_async_shared(ta, idx, kind, t, expected, promise);
        if park == AsyncPark::NotEqual {
            return resolved(self, "not-equal");
        }
        if park == AsyncPark::NoPool {
            let (buffer, byte_index) = self.atomics_wait_key(ta, idx, kind);
            self.agent.waiters.push(AtomicsWaiter {
                buffer,
                byte_index,
                promise,
            });
            // A finite timeout eventually times out: schedule a macrotask (which
            // runs after the microtask queue drains, so a synchronous `notify`
            // wins first).
            if t.is_finite() {
                let cb = self
                    .realm
                    .new_bound_native(N_ATOMICS_ASYNC_TIMEOUT, promise);
                self.schedule_timer(t, NanBox::handle(cb.to_raw()), Vec::new(), false);
            }
        }
        self.realm
            .set_property(result, "async", NanBox::boolean(true));
        self.realm
            .set_property(result, "value", NanBox::handle(promise.to_raw()));
        NanBox::handle(result.to_raw())
    }

    /// A finite-timeout waiter's macrotask fired: if `promise` is still parked,
    /// remove it and settle `"timed-out"` (a prior `notify` would have removed it,
    /// making this a no-op). No-pool path only.
    pub(crate) fn atomics_wait_async_timeout(&mut self, promise: Handle) {
        if let Some(pos) = self.agent.waiters.iter().position(|w| w.promise == promise) {
            self.agent.waiters.remove(pos);
            let v = self.new_str("timed-out");
            self.settle(promise, v, true);
        }
    }

    /// Settles every `Atomics.waitAsync` promise the pool has woken (or retired)
    /// for this agent. Returns whether any settled — the event loop then drains
    /// the microtasks they queued before deciding it has nothing left to do.
    #[cfg(feature = "std")]
    pub(crate) fn agent_settle_async_wakes(&mut self) -> bool {
        let Some(pool) = self.agent.pool.clone() else {
            return false;
        };
        let wakes = pool.take_async_wakes(self.agent.id);
        if wakes.is_empty() {
            return false;
        }
        for w in wakes {
            let Some(pos) = self.agent.pool_waiters.iter().position(|(i, _)| *i == w.id) else {
                continue;
            };
            let (_, promise) = self.agent.pool_waiters.remove(pos);
            let v = self.new_str(if w.ok { "ok" } else { "timed-out" });
            self.settle(promise, v, true);
        }
        true
    }

    /// This agent's event loop is out of work but still has `Atomics.waitAsync`
    /// promises parked: release the baton and block until one is woken or its
    /// timeout expires. Returns whether it is worth looping again.
    #[cfg(feature = "std")]
    pub(crate) fn agent_idle_for_waiters(&mut self) -> bool {
        let Some(pool) = self.agent.pool.clone() else {
            return false;
        };
        if self.agent.pool_waiters.is_empty() {
            return false;
        }
        let (elapsed, progressed) = pool.idle(self.agent.id);
        self.virtual_now += elapsed;
        progressed
    }
}
