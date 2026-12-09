//! The interpreter's half of a garbage collection during a hosted bytecode-VM
//! run (`ROADMAP.md` §2.0): what the interpreter keeps alive, and when its own
//! state is simple enough for a collection to be sound.
//!
//! [`Realm::collect`](crate::realm::Realm::collect) is a non-moving mark-sweep:
//! it frees only what the root set cannot reach, and surviving [`Handle`]s stay
//! valid. So the *only* correctness question is whether the root set is
//! complete at the moment it runs.
//!
//! The VM decides *when*: its safepoint (`vm_safepoint` in `crate::nbvm`)
//! collects only while every Rust frame between the outermost VM activation
//! and the current one has published its registers — a descent through a
//! native, a getter, a `valueOf` or an iterator step does not publish, so the
//! VM declines. It then hands its live registers to
//! [`collect_with_roots`](Interp::collect_with_roots) (through
//! `VmHost::collect_garbage`), which adds everything the interpreter keeps
//! alive ([`gc_roots`](Interp::gc_roots)): the global, module and eval
//! environments, ambient values, intrinsics, registries and job queues.
//!
//! [`gc_world_is_simple`](Interp::gc_world_is_simple) refuses to collect at
//! all while the program has state this pass does not trace — pending
//! jobs/timers, extra realms, modules, a WASM call in flight, or `$262.agent`
//! workers. Those are conservative bail-outs, not claims that collection
//! would be wrong: each one is a root source that would have to be
//! enumerated first.
//!
//! # Host functions
//!
//! Registered host functions (`Interp::register_fn` / `register_constructor`,
//! the C ABI's `kt_register_function`) do **not** stop collection. What an
//! embedder can hold across a collection, and why each is safe:
//!
//! - **The closures themselves** live in `Interp::host_fns`, outside the
//!   heap; a `Cell::HostFn` names one by index. They can only reach engine
//!   values across calls through **persistent handles** (`Ctx::persist`, the
//!   realm's `host_persistent` table), which are roots of every collection
//!   (`Realm::gc_roots`) and forwarded by the compacting one. A bare `NanBox`
//!   stashed in a closure is documented as invalid after the call returns.
//! - **The C ABI's handle table** (`kt_value`s, the pending exception,
//!   `kt_ref`s, `kt_deferred` tokens) is nothing but persistent slots.
//! - **Native state** (`Ctx::set_native_state`, `kt_wrap`) is weak: it does
//!   not keep its object alive, and is dropped — its finalizer run — when a
//!   collection frees the object. A C finalizer may not re-enter the engine
//!   (`KtCtx::in_finalizer` refuses it).
//! - **Values inside an in-flight host call** — its `this`, its arguments
//!   slice, whatever the closure built and keeps in Rust locals — are not
//!   rooted, and need not be: **no collection runs while a host closure's
//!   frame is on the stack.** The only collecting contexts are the outermost
//!   hosted run (`Interp::run` with no VM activation and no host function
//!   call live: a script the host runs from inside one — a lazily installed
//!   global's prelude, a bundled module — neither collects nor drains the
//!   jobs, see `nbvm::run_program_hosted`), the collecting
//!   event loop between jobs, a nested VM entry a root scope armed
//!   (`crate::realm::host_roots`), and a script run from inside a host call
//!   that vouched for its frame (`Interp::run_rooted`, which a scoped
//!   function's `HostScope::run_script` uses: the closure holds nothing but
//!   locals, persistent handles and the values it passes to be rooted)
//!   while the call is in an active position — made from a VM call site of
//!   a fully published context, or relayed to — so everything below it is
//!   rooted as for an armed entry. A host closure runs under a call number
//!   of its own (`Interp::call_host_fn`), so it never counts as a built-in
//!   "first called since the crossing", and no root scope can become active
//!   — nothing can be armed — anywhere between it and the code it re-enters;
//!   a VM run it re-enters is not the outermost, so collection is off there.
//!   (So a host function registered this way that loops calling back into JS
//!   does not collect until it returns.)
//! - **Scoped host functions** (`Interp::register_scoped_fn`, `HostScope`)
//!   hold no bare values at all: `this`, the arguments and everything they
//!   obtain are `Local`s, indices into the realm's handle stack
//!   (`HostRoots::handles`, a root of every collection, forwarded by the
//!   compacting one). When such a call is the first host call since a
//!   linked crossing (or a built-in relayed to it) — exactly when a
//!   built-in's root scope would be active — it runs under an active scope
//!   over that crossing: its `call` / `construct` of a VM function enters it
//!   with collection on, and the host frame is itself a safepoint before each
//!   one (`host_scope_safepoint`: the linked contexts' frames, the root
//!   stack, the handle stack and the interpreter's own roots), so even a loop
//!   of calls to a loop-free JS function collects. The frames between the
//!   crossing and the closure (`call_with_this`, `call_host_fn`) use nothing
//!   they hold after it returns but the result. `new` of a scoped host
//!   constructor qualifies the same way: the closure runs under the
//!   construction's own call number, and the fresh instance the construction
//!   returns afterwards is held in a handle slot meanwhile.
//! - **C ABI callbacks** (`kt_register_function` and friends) are registered
//!   as scoped host calls (`Ctx::register_rooted_fn`): every value C holds is
//!   a persistent slot of the context's handle table, so their `kt_call` /
//!   `kt_construct` (`Ctx::call_rooted`) collect exactly as a scoped
//!   function's `call` does.
//! - **Top-level `Interp::with_ctx` values** are bare handles valid until the
//!   next collecting run (`Interp::run`): an embedder persists what it keeps.

use super::{Interp, Job, Timer};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use alloc::vec::Vec;

impl Interp {
    /// Runs a collection now (if allocation pressure warrants one and the
    /// interpreter's world is simple), rooting everything the interpreter keeps
    /// alive plus `extra` — the live values of a hosted bytecode-VM run
    /// (`ROADMAP.md` §2.0), which only the VM can enumerate. Returns whether the
    /// interpreter's state allowed it.
    ///
    /// Only sound when no interpreter frame holds unpublished values: a VM
    /// safepoint whose descent is fully published (no delegated host call in
    /// flight).
    pub(crate) fn collect_with_roots(&mut self, extra: &[Handle]) -> bool {
        self.collect_with_roots_in(extra, false)
    }

    /// [`collect_with_roots`](Self::collect_with_roots) from inside a VM
    /// resumption job the collecting event loop ran straight from the loop
    /// (`VmHost::collect_garbage_in_job`): pending jobs and timers are rooted,
    /// and the job half run is the VM's, whose state `extra` holds.
    pub(crate) fn collect_with_roots_in_job(&mut self, extra: &[Handle]) -> bool {
        self.collect_with_roots_in(extra, true)
    }

    /// [`collect_with_roots`](Self::collect_with_roots), where `jobs_rooted`
    /// says the caller is the event loop between two jobs: pending jobs and
    /// timers are then no reason to decline (they are rooted, see
    /// [`gc_roots`](Self::gc_roots), and no job is half run).
    fn collect_with_roots_in(&mut self, extra: &[Handle], jobs_rooted: bool) -> bool {
        if !self.gc_world_is_simple(jobs_rooted) {
            return false;
        }
        if !self.realm.gc_due() {
            return true;
        }
        // A minor collection roots only the global bindings written since the
        // last collection (`env::WriteLog`); a full one roots them all.
        let minor = !self.realm.next_collection_is_major();
        if minor && self.realm.gc_verify() {
            self.verify_scope_logs();
        }
        let mut roots: Vec<Handle> = extra.to_vec();
        self.gc_roots(&mut roots, minor);
        // `arg_maps` and `fn_realm` are keyed by an object handle and are **weak**:
        // an entry lives only while its arguments object / callable does. Moved out
        // for the cycle so the realm can run them through the ephemeron fixpoint
        // while it holds `&mut self.realm`.
        // (`RefCell` because the expand hook reads the table and the prune hook
        // rewrites it, and both are handed to the collector at once.)
        let arg_maps = core::cell::RefCell::new(core::mem::take(&mut self.arg_maps));
        let fn_realm = core::cell::RefCell::new(core::mem::take(&mut self.fn_realm));
        // The WebAssembly store is traced with its JS wrappers (and freed
        // where they are dead): see `wasm::WasmGc`.
        let wasm = core::cell::RefCell::new(super::wasm::WasmGc::new(&mut self.wasm));
        let ran = self.realm.maybe_collect_with(
            &roots,
            &mut |marked, extra| {
                wasm.borrow_mut().expand(marked, extra);
                // A *live* mapped-`arguments` object keeps the parameter scope it
                // aliases alive; a dead one keeps nothing (and is pruned below).
                for (key, map) in arg_maps.borrow().iter() {
                    if marked.contains(&Handle::from_raw(*key)) {
                        map.scope.for_each_handle(&mut |h| extra.push(h));
                    }
                }
            },
            &mut |marked| {
                wasm.borrow_mut().prune(marked);
                arg_maps
                    .borrow_mut()
                    .retain(|key, _| marked.contains(&Handle::from_raw(*key)));
                fn_realm
                    .borrow_mut()
                    .retain(|key, _| marked.contains(&Handle::from_raw(*key)));
            },
        );
        self.arg_maps = arg_maps.into_inner();
        self.fn_realm = fn_realm.into_inner();
        if ran.is_some() {
            for s in self.rooted_scopes().into_iter().flatten() {
                s.gc_log_reset();
            }
            // The store's own linear memories (those JS never saw), now that
            // the collection freed the unreachable ones.
            let offheap = self.wasm.store_memory_bytes();
            self.realm.set_external_offheap(offheap);
        }
        true
    }

    /// The scope chains [`gc_roots`](Self::gc_roots) roots.
    fn rooted_scopes(&self) -> [Option<&crate::env::Scope>; 5] {
        [
            Some(&self.current),
            Some(&self.var_scope),
            Some(&self.global_scope),
            Some(&self.main_global_scope),
            self.eval_var_scope.as_ref(),
        ]
    }

    /// `KATAAN_GC_VERIFY`, before a minor collection: every young object a
    /// write-logged global binding holds must be listed in its log (else a
    /// write path missed the barrier, and the minor collection would free a
    /// live object).
    fn verify_scope_logs(&self) {
        for s in self.rooted_scopes().into_iter().flatten() {
            if let Some((name, h)) = s.gc_log_violation(&|h| self.realm.is_young(h)) {
                self.realm.report_gc_violation(format_args!(
                    "global binding `{name}` holds young {h:?} outside its write log"
                ));
            }
        }
    }

    /// Whether the interpreter's state is confined to what [`gc_roots`](Self::gc_roots)
    /// enumerates. Each `false` case names a root source this pass does not trace;
    /// refusing to collect is the safe answer, and the memory is reclaimed later
    /// (or not at all) rather than incorrectly.
    fn gc_world_is_simple(&self, jobs_rooted: bool) -> bool {
        // Pending jobs and timers hold handler/value pairs (rooted, but only
        // the event loop knows no job is half run); extra realms hold a
        // whole second set of globals and intrinsics.
        if (!jobs_rooted && (!self.microtasks.is_empty() || !self.macrotasks.is_empty()))
            || !self.created_realms.is_empty()
        {
            return false;
        }
        // (Registered host functions are *not* a reason to decline: see
        // "Host functions" in the module docs.) The WebAssembly world is fully
        // enumerated — see `WasmState::gc_roots` — but a wasm call in flight
        // holds `externref` tokens on its stack.
        if self.wasm.busy() {
            return false;
        }
        // `$262.agent`: reports, broadcasts and waiters are cross-agent state.
        if !self.agent.reports.is_empty()
            || !self.agent.broadcasts.is_empty()
            || !self.agent.waiters.is_empty()
        {
            return false;
        }
        #[cfg(feature = "std")]
        if self.agent.pool.is_some() || !self.agent.pool_waiters.is_empty() {
            return false;
        }
        // Module graphs: namespace objects, live import aliases and the registry
        // itself all hold scopes outside the ordinary chain.
        #[cfg(all(feature = "module", feature = "std"))]
        if !self.module_imports.is_empty()
            || !self.module_namespaces.is_empty()
            || !self.deferred_namespaces.is_empty()
            || self.import_meta.is_some()
            || self.active_module_key.is_some()
            || !self.modules.is_empty()
        {
            return false;
        }
        true
    }

    /// The event loop's safepoint, between two jobs of the outermost loop of a
    /// hosted script run (`run_event_loop_collecting`): no VM activation and
    /// no job is in flight, so the live values are the interpreter's own
    /// ([`gc_roots`](Self::gc_roots), pending jobs and timers included), the
    /// suspended frames those reach, and `keep` (the script's completion
    /// value). Without it nothing was ever collected once a job was pending,
    /// and an async program's whole history stayed on the heap.
    pub(crate) fn event_loop_safepoint(&mut self, keep: &[NanBox]) {
        if self.realm.gc_pressure() < self.realm.gc_next_threshold() {
            return;
        }
        let mut roots: Vec<Handle> = Vec::new();
        for v in keep
            .iter()
            .chain(self.realm.vm_callee_stack.iter())
            .chain(self.realm.vm_args_buf.iter())
            .chain(
                self.realm
                    .vm_frames
                    .iter()
                    .flat_map(|f| [&f.this, &f.callee]),
            )
        {
            if let Some(raw) = v.as_handle() {
                roots.push(Handle::from_raw(raw));
            }
        }
        // (Not the bytecode constants, as the VM's safepoint does not.)
        self.collect_with_roots_in(&roots, true);
    }

    /// Every [`Handle`] the interpreter itself keeps alive, for the safepoint's
    /// root set. Over-approximates freely — a spurious root only delays
    /// reclamation, a missing one frees a live object.
    ///
    /// Only sound in combination with [`gc_world_is_simple`](Self::gc_world_is_simple),
    /// which rules out the state deliberately not enumerated here.
    ///
    /// For a `minor` collection a write-logged root scope (the global
    /// environment) contributes only the bindings written since the last
    /// collection (`Scope::for_each_handle_minor`).
    fn gc_roots(&self, out: &mut Vec<Handle>, minor: bool) {
        let push = |out: &mut Vec<Handle>, v: NanBox| {
            if let Some(raw) = v.as_handle() {
                out.push(Handle::from_raw(raw));
            }
        };

        // --- scope chains (each walks to its root, so enclosing frames are covered) ---
        for s in self.rooted_scopes().into_iter().flatten() {
            if minor {
                s.for_each_handle_minor(&mut |h| out.push(h));
            } else {
                s.for_each_handle(&mut |h| out.push(h));
            }
        }

        // --- the collecting event loop's kept values ---
        for v in &self.loop_keep {
            push(out, *v);
        }

        // --- ambient values ---
        for v in [
            self.this_val,
            self.new_target,
            self.global_this,
            self.main_global_this,
        ] {
            push(out, v);
        }
        if let Some(v) = self.reflect_new_target {
            push(out, v);
        }
        // A VM direct eval's context (see `vm_env`).
        for v in self
            .vm_eval_home
            .into_iter()
            .chain(self.vm_eval_privates.iter().map(|(_, k)| *k))
            .chain(self.vm_eval_derived.into_iter().flat_map(|(a, b)| [a, b]))
        {
            push(out, v);
        }
        out.extend(
            [
                self.regexp_proto,
                self.main_regexp_proto,
                self.regexp_ctor,
                self.current_home_object,
            ]
            .into_iter()
            .flatten(),
        );
        // The main realm's intrinsic slots. While a cross-realm call is running,
        // `Realm`'s own slots hold the *callee* realm's, so this snapshot is the
        // only field naming the main realm's — trace it rather than rely on them
        // also being reachable from `main_global_scope`. (Today `gc_world_is_simple`
        // refuses to collect at all once a second realm exists, so this is
        // belt-and-braces for when it stops doing so.)
        let m = &self.main_intrinsics;
        out.extend(
            [
                m.default_object_proto,
                m.array_proto,
                m.promise_proto,
                m.function_proto,
                m.symbol_proto,
                m.bigint_proto,
                m.typed_array,
                m.throw_type_error,
            ]
            .into_iter()
            .flatten(),
        );
        out.extend(self.builtin_iter_protos.values().copied());
        // `%AbstractModuleSource%` + its prototype: memoized on the interpreter,
        // so they must stay live even after the program drops every reference the
        // host hook handed out.
        if let Some((ctor, proto)) = self.module_source_intrinsic {
            out.push(ctor);
            out.push(proto);
        }
        out.extend(self.temporal_protos.iter().copied().flatten());
        self.wasm.gc_roots(out);

        // --- interned/registry values ---
        for v in self
            .symbol_registry
            .values()
            .chain(self.well_known_symbols.values())
            .chain(self.tagged_template_cache.values())
        {
            push(out, *v);
        }

        // --- the current async context, and the job queues (empty at a
        // real safepoint; rooted anyway) ---
        push(out, self.async_context);
        for v in &self.async_saved {
            push(out, *v);
        }
        for j in &self.microtasks {
            gc_root_job(j, out);
        }
        for t in self.macrotasks.iter() {
            gc_root_timer(t, out);
        }
    }
}

/// Roots one pending promise-reaction job.
fn gc_root_job(j: &Job, out: &mut Vec<Handle>) {
    for v in [j.handler, j.value] {
        if let Some(raw) = v.as_handle() {
            out.push(Handle::from_raw(raw));
        }
    }
    out.push(j.result);
    if let Some(raw) = j.ctx.as_handle() {
        out.push(Handle::from_raw(raw));
    }
    for (a, b) in j.thenable.into_iter().chain(j.cap) {
        for v in [a, b] {
            if let Some(raw) = v.as_handle() {
                out.push(Handle::from_raw(raw));
            }
        }
    }
}

/// Roots one pending `setTimeout` macrotask.
fn gc_root_timer(t: &Timer, out: &mut Vec<Handle>) {
    for v in core::iter::once(t.callback).chain(t.args.iter().copied()) {
        if let Some(raw) = v.as_handle() {
            out.push(Handle::from_raw(raw));
        }
    }
}
