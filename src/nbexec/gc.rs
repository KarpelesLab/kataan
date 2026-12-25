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
//! jobs/timers outside the event loop, a module's import aliases swapped in
//! (a loaded graph is rooted whole, `ModuleRegistry::gc_roots`, while it is
//! being evaluated too), a WASM call in flight, or `$262.agent` workers. Those are conservative bail-outs, not claims that
//! collection would be wrong: each one is a root source that would have to
//! be enumerated first.
//!
//! # Realms
//!
//! Created realms (`$262.createRealm`, `ShadowRealm`, `node:vm` contexts:
//! `Interp::created_realms`) share the one heap. Each one's state outside
//! the heap — its global scope's bindings, global object, global `this`
//! value (a context's proxy), intrinsic slots, `%RegExp.prototype%`, `Intl`
//! prototypes and owner object — is what [`created_realm_roots`] lists.
//!
//! - **What keeps a realm alive.** A realm is *in use* while it is pinned
//!   (an agent worker's, or one a module graph was loaded into), running
//!   (`cur_realm`), or named by a Rust frame that will return to it: an
//!   [`Interp::enter_realm`] guard (whose saved state — the caller's
//!   scopes, global object and intrinsics — lives on the interpreter,
//!   `Interp::realm_guards`, not in the frame) or a [`HeldEnv`] a frame
//!   that swaps environments by hand holds (`vm_run_script`,
//!   `eval_source_in_realm`, a `ShadowRealm`'s evaluation, realm creation).
//!   In use, its roots are roots. Otherwise it lives while one of its
//!   **keys** is reachable, found in the ephemeron fixpoint of a full
//!   collection ([`expand_live_realms`]): its owner object (the
//!   `$262.createRealm()` realm object, the `ShadowRealm` instance), its
//!   global object (a context's contextified sandbox), its global `this`
//!   value, any function of it (the per-slot realm table,
//!   `Realm::created_fns`, or `fn_realm` for a realm numbered past it:
//!   everything its `install_globals` made, and every closure its code
//!   creates), any array or collection carrying its tag (whose marking
//!   marks its global object, `Realm::realm_defaults`) or any environment
//!   value over its global scope (`env_realm`). Everything that names a realm by
//!   index derives it from one of those (or is in use), so a realm none of
//!   them reaches can never be entered again.
//! - **Minor collections** root every realm (the young objects its global
//!   bindings' write log lists, the rest), so the generational invariant
//!   holds as for the main realm's global scope; only a full collection
//!   decides that a realm is dead.
//! - **Freeing.** After a full collection, a dead realm's slot is emptied
//!   (its scope dropped, its values forgotten — the objects themselves were
//!   just swept, as nothing reached them) and kept for reuse by the next
//!   realm made; the trailing empty slots are dropped, so a program back to
//!   one realm is a single-realm program again.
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

use super::{CreatedRealm, Interp, Job, Timer};
use crate::env::Scope;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::RealmIntrinsics;
use alloc::vec::Vec;

/// What a Rust frame that swaps the running environment by hand saved (its
/// caller's scopes, `this`, realm…), held on the interpreter
/// ([`Interp::hold_env`]) for as long as the swap lasts, so that a
/// collection made meanwhile — a run the swap starts may collect — roots
/// it, and keeps the realm it names. [`Interp::enter_realm`] keeps its own
/// saved state the same way (`Interp::realm_guards`).
#[derive(Default)]
pub(crate) struct HeldEnv {
    /// The realm the frame will restore as the running one.
    pub(crate) realm: Option<usize>,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) vals: Vec<NanBox>,
    pub(crate) handles: Vec<Handle>,
}

/// What a created realm weighs for the collector's external-memory
/// trigger (`Realm::adjust_external_memory`): roughly the memory its
/// built-ins and global environment take. Only a full collection frees a
/// realm (a minor one roots them all), so making realms has to bring one
/// about: once the realms made since the last full collection weigh as much
/// as the live ones (at least `GC_EXTERNAL_MIN`, 32 MB: some 64 realms),
/// the next safepoint runs a full collection.
pub(crate) const REALM_EXTERNAL_BYTES: usize = 512 << 10;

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
        // Created realms (see "Realms" in the module docs): a minor collection
        // roots them all; a full one roots those in use now and lets the
        // others' keys decide, in the ephemeron fixpoint below.
        let live = core::cell::RefCell::new(self.realms_in_use());
        for (r, &on) in self.created_realms.iter().zip(live.borrow().iter()) {
            if !r.freed && (minor || on) {
                created_realm_roots(r, minor, &mut roots);
            }
        }
        // `arg_maps`, `fn_realm` and `env_realm` are keyed by an object handle
        // and are **weak**: an entry lives only while its key does. Moved out
        // for the cycle so the realm can run them through the ephemeron
        // fixpoint while it holds `&mut self.realm`.
        // (`RefCell` because the expand hook reads the table and the prune hook
        // rewrites it, and both are handed to the collector at once.)
        let arg_maps = core::cell::RefCell::new(core::mem::take(&mut self.arg_maps));
        let fn_realm = core::cell::RefCell::new(core::mem::take(&mut self.fn_realm));
        let env_realm = core::cell::RefCell::new(core::mem::take(&mut self.env_realm));
        let realms = &self.created_realms;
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
                if !minor {
                    expand_live_realms(
                        realms,
                        &mut live.borrow_mut(),
                        &fn_realm.borrow(),
                        &env_realm.borrow(),
                        marked,
                        extra,
                    );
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
                env_realm
                    .borrow_mut()
                    .retain(|key, _| marked.contains(&Handle::from_raw(*key)));
            },
        );
        self.arg_maps = arg_maps.into_inner();
        // (The per-slot realm table dropped its dead functions itself.)
        self.fn_realm = fn_realm.into_inner();
        self.env_realm = env_realm.into_inner();
        if ran.is_some() {
            for s in self.rooted_scopes().into_iter().flatten() {
                s.gc_log_reset();
            }
            for r in &self.created_realms {
                r.global_scope.gc_log_reset();
            }
            if !minor {
                self.free_dead_realms(&live.into_inner());
            }
            // The store's own linear memories (those JS never saw), now that
            // the collection freed the unreachable ones; and the created
            // realms still alive (see `REALM_EXTERNAL_BYTES`).
            let realms = self.created_realms.iter().filter(|r| !r.freed).count();
            let offheap = self
                .wasm
                .store_memory_bytes()
                .saturating_add(realms.saturating_mul(REALM_EXTERNAL_BYTES));
            self.realm.set_external_offheap(offheap);
        }
        true
    }

    /// Which created realms are in use now, by index: pinned ones, the
    /// running one, and every one a Rust frame will return to (a realm
    /// guard's, a held environment's, the running `$262.agent` worker's).
    /// Their roots are roots of every collection; the other realms live
    /// only while something reaches them (see "Realms" in the module docs).
    fn realms_in_use(&self) -> Vec<bool> {
        let mut on: Vec<bool> = self.created_realms.iter().map(|r| r.pinned).collect();
        let used = self
            .realm_guards
            .iter()
            .map(|g| g.realm)
            .chain(self.held_envs.iter().map(|h| h.realm))
            .chain([self.cur_realm, self.agent.current_agent_realm]);
        for i in used.flatten() {
            if let Some(b) = on.get_mut(i) {
                *b = true;
            }
        }
        on
    }

    /// After a full collection: frees every created realm the marking left
    /// dead (`live[i]` false). Nothing reachable names it any more — its
    /// keys (owner object, global object, global `this`, every function and
    /// environment of it) are swept, and their per-slot / `fn_realm` /
    /// `env_realm` entries pruned — so its slot is emptied (its
    /// default-prototype records forgotten) and kept for reuse; the slots
    /// at the end are dropped.
    fn free_dead_realms(&mut self, live: &[bool]) {
        let mut freed_any = false;
        for (i, r) in self.created_realms.iter_mut().enumerate() {
            if r.freed || live.get(i).copied().unwrap_or(true) {
                continue;
            }
            *r = CreatedRealm::freed();
            self.realm.set_realm_defaults(i + 1, None);
            self.free_realms.push(i);
            freed_any = true;
        }
        if !freed_any {
            return;
        }
        while self.created_realms.last().is_some_and(|r| r.freed) {
            self.created_realms.pop();
        }
        let n = self.created_realms.len();
        self.free_realms.retain(|&i| i < n);
        // (Compiled code keeps global binding addresses per epoch: none of a
        // freed realm's may stay valid.)
        crate::env::bump_global_binding_epoch();
    }

    /// Whether the running realm is one whose records the interpreter and
    /// the realm agree on: the main realm, or the created realm both
    /// [`Interp::cur_realm`] and `Realm::running_realm` name (not a realm
    /// being built, nor a swap of intrinsics alone).
    pub(crate) fn running_realm_settled(&self) -> bool {
        match self.cur_realm {
            None => !self.realm.in_created_realm,
            Some(i) => self.realm.running_realm as usize == i + 1,
        }
    }

    /// Whether the main realm is the running one (no created realm's code
    /// runs): the single-realm fast paths' condition, with `callee` (when
    /// given) a function no created realm owns.
    pub(crate) fn in_main_realm(&self, callee: Option<NanBox>) -> bool {
        self.cur_realm.is_none()
            && !self.realm.in_created_realm
            && callee
                .and_then(|c| c.as_handle())
                .is_none_or(|h| !self.realm.is_created_fn(Handle::from_raw(h)))
    }

    /// Records that the function at `raw` (a handle's raw bits) belongs to
    /// created realm `idx` (`GetFunctionRealm`), for the host and for the
    /// main realm's fast paths (`Realm::is_created_fn`).
    /// The per-slot table (`Realm::created_fns`) is the record for a realm
    /// numbered below [`Realm::FN_REALM_FAR`](crate::realm::Realm::FN_REALM_FAR);
    /// `fn_realm` holds the functions of the realms past it.
    pub(crate) fn note_fn_realm(&mut self, raw: u64, idx: usize) {
        if crate::realm::Realm::fn_realm_byte(idx) == crate::realm::Realm::FN_REALM_FAR {
            self.fn_realm.insert(raw, idx);
        } else {
            self.fn_realm.remove(&raw);
        }
        self.realm.note_created_fn(raw, idx);
    }

    /// Notes the built-in function `f`, made on first use (a lazily built
    /// prototype's method), as the running realm's: what a realm's own
    /// build notes of every function it makes, so a call of it from its
    /// realm enters none, and its errors and `[[Prototype]]` are its
    /// realm's.
    pub(crate) fn note_lazy_builtin(&mut self, f: Handle) {
        if let Some(idx) = self.cur_realm {
            self.note_fn_realm(f.to_raw(), idx);
        }
    }

    /// [`note_fn_realm`](Self::note_fn_realm) unless `raw` already has a
    /// realm.
    pub(crate) fn note_fn_realm_once(&mut self, raw: u64, idx: usize) {
        if self.fn_realm_of(raw).is_none() {
            self.note_fn_realm(raw, idx);
        }
    }

    /// The created realm (`created_realms` index) the function at `raw` (a
    /// handle's raw bits) was noted in, if any: the per-slot table's entry,
    /// or `fn_realm`'s for a realm numbered past it.
    pub(crate) fn fn_realm_of(&self, raw: u64) -> Option<usize> {
        match self.realm.fn_realm_no(Handle::from_raw(raw)) {
            0 => None,
            crate::realm::Realm::FN_REALM_FAR => self.fn_realm.get(&raw).copied(),
            n => Some(usize::from(n) - 1),
        }
    }

    /// How many created realms are alive (not freed), and how many slots
    /// `created_realms` has (a test probe).
    #[cfg(test)]
    pub(crate) fn realm_counts(&self) -> (usize, usize) {
        let live = self.created_realms.iter().filter(|r| !r.freed).count();
        (live, self.created_realms.len())
    }

    /// Holds `env` until [`release_env`](Self::release_env) with the mark
    /// returned (see [`HeldEnv`]).
    pub(crate) fn hold_env(&mut self, env: HeldEnv) -> usize {
        self.held_envs.push(env);
        self.held_envs.len() - 1
    }

    /// Releases what [`hold_env`](Self::hold_env) held at `mark` (and
    /// anything held after it).
    pub(crate) fn release_env(&mut self, mark: usize) {
        self.held_envs.truncate(mark);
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
        let realm_scopes = self.created_realms.iter().map(|r| &r.global_scope);
        for s in self
            .rooted_scopes()
            .into_iter()
            .flatten()
            .chain(realm_scopes)
        {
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
        // the event loop knows no job is half run). (Created realms are no
        // reason to decline: see "Realms" in the module docs.)
        if !jobs_rooted && (!self.microtasks.is_empty() || !self.macrotasks.is_empty()) {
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
        // Module graphs are rooted whole (`ModuleRegistry::gc_roots`), while
        // one is being evaluated too (`Evaluate()`'s frames hold module keys
        // only; whether a module body may collect is the root-scope
        // protocol's call: `ModuleRegistry::body_gc`), but not while a frame
        // has a module's import aliases swapped in.
        #[cfg(all(feature = "module", feature = "std"))]
        if !self.module_imports.is_empty()
            || self.import_meta.is_some()
            || self.active_module_key.is_some()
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
        // only field naming the main realm's.
        out.extend(intrinsic_handles(&self.main_intrinsics));
        // What Rust frames swapping the running realm or environment saved
        // (`enter_realm`'s guards, `hold_env`): the caller's scopes, global
        // object, `this` and intrinsics, restored when the frame returns.
        // (Every realm a guard names is in use: rooted by the caller.)
        for g in &self.realm_guards {
            push(out, g.global_this);
            for s in [&g.global_scope, &g.current] {
                s.for_each_handle(&mut |h| out.push(h));
            }
            if let Some(i) = &g.intrinsics {
                out.extend(intrinsic_handles(i));
            }
        }
        for h in &self.held_envs {
            for s in &h.scopes {
                s.for_each_handle(&mut |x| out.push(x));
            }
            for v in &h.vals {
                push(out, *v);
            }
            out.extend(h.handles.iter().copied());
        }
        out.extend(self.builtin_iter_protos.values().copied());
        // The pristine realm new realms are copied from: once its cells are
        // old (it never changes), a minor collection presumes them alive.
        if let Some(t) = &self.realm_template
            && (!minor || !t.all_old(&self.realm))
        {
            t.roots(out);
        }
        // `%AbstractModuleSource%` + its prototype: memoized on the interpreter,
        // so they must stay live even after the program drops every reference the
        // host hook handed out.
        if let Some((ctor, proto)) = self.module_source_intrinsic {
            out.push(ctor);
            out.push(proto);
        }
        out.extend(self.temporal_protos.iter().copied().flatten());
        self.wasm.gc_roots(out);
        // The module graph (see `gc_world_is_simple`).
        #[cfg(all(feature = "module", feature = "std"))]
        {
            self.modules.gc_roots(out);
            for (s, _) in self
                .module_imports
                .values()
                .chain(self.module_namespaces.values().flat_map(|m| m.values()))
            {
                s.for_each_handle(&mut |h| out.push(h));
            }
        }

        // --- interned/registry values ---
        for v in self
            .symbol_registry
            .values()
            .chain(self.well_known_symbols.values())
            .chain(
                self.tagged_template_cache
                    .values()
                    .flat_map(|bucket| bucket.iter().map(|(_, v)| v)),
            )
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

impl Interp {
    /// The references into the realm template's copied cells from outside
    /// it (test-only; see `realm_template`): from every root the
    /// interpreter has besides the template, every created realm's roots,
    /// and every other live cell. A pristine template has none (only its
    /// shared strings and symbols are reached from outside).
    #[cfg(test)]
    pub(crate) fn realm_template_leaks(&mut self) -> Vec<alloc::string::String> {
        let Some(t) = self.realm_template.take() else {
            return Vec::new();
        };
        let copied = |h: Handle| t.copies(h);
        let mut leaks = Vec::new();
        let mut roots = Vec::new();
        self.gc_roots(&mut roots, false);
        for r in &self.created_realms {
            if !r.freed {
                created_realm_roots(r, false, &mut roots);
            }
        }
        for h in roots {
            if copied(h) {
                leaks.push(alloc::format!("root -> {h:?}"));
            }
        }
        self.realm.for_each_edge(|from, to| {
            if copied(to) && !copied(from) && !t.holds(from) {
                leaks.push(alloc::format!("{from:?} -> {to:?}"));
            }
        });
        self.realm.for_each_side_edge(|from, to| {
            if copied(to) && !copied(from) {
                leaks.push(alloc::format!("side {from:?} -> {to:?}"));
            }
        });
        self.realm_template = Some(t);
        leaks
    }

    /// Whether this interpreter holds a realm template.
    #[cfg(test)]
    pub(crate) fn has_realm_template(&self) -> bool {
        self.realm_template.is_some()
    }
}

/// Roots one pending promise-reaction job.
pub(crate) fn gc_root_job(j: &Job, out: &mut Vec<Handle>) {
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

/// The handles a realm's intrinsic slots hold.
pub(crate) fn intrinsic_handles(m: &RealmIntrinsics) -> impl Iterator<Item = Handle> {
    [
        m.default_object_proto,
        m.array_proto,
        m.promise_proto,
        m.function_proto,
        m.symbol_proto,
        m.string_proto,
        m.bigint_proto,
        m.number_proto,
        m.boolean_proto,
        m.typed_array,
        m.array_buffer_proto,
        m.throw_type_error,
    ]
    .into_iter()
    .flatten()
}

/// Everything created realm `r` keeps alive while it lives: its global
/// scope's bindings (for a `minor` collection, those its write log lists),
/// its global object and global `this` value, its intrinsics, its owner.
fn created_realm_roots(r: &CreatedRealm, minor: bool, out: &mut Vec<Handle>) {
    if minor {
        r.global_scope.for_each_handle_minor(&mut |h| out.push(h));
    } else {
        r.global_scope.for_each_handle(&mut |h| out.push(h));
    }
    for v in core::iter::once(r.global_this).chain(r.this_value) {
        if let Some(raw) = v.as_handle() {
            out.push(Handle::from_raw(raw));
        }
    }
    out.extend(intrinsic_handles(&r.intrinsics));
    out.extend(r.regexp_proto);
    out.extend(r.regexp_ctor);
    if let Some(p) = &r.promise_intrinsics {
        out.extend(p.handles());
    }
    out.extend(r.intl_protos.values().copied());
    out.extend(r.temporal_protos.iter().copied().flatten());
    out.extend(r.owner);
}

/// A full collection's ephemeron step for the created realms not known to be
/// alive yet: one becomes alive — its roots pushed to `extra` — once one of
/// its keys is marked: its owner object, its global object, its global
/// `this` value, or any function (the per-slot table `marked` hands over,
/// [`crate::gc::LiveSet::created_fns`], or `fn_realm`) or environment
/// (`env_realm`) of it. A realm whose keys all stay unmarked is dead.
fn expand_live_realms(
    realms: &[CreatedRealm],
    live: &mut [bool],
    fn_realm: &alloc::collections::BTreeMap<u64, usize>,
    env_realm: &alloc::collections::BTreeMap<u64, usize>,
    marked: &dyn crate::gc::LiveSet,
    extra: &mut Vec<Handle>,
) {
    let pending = |live: &[bool]| {
        realms
            .iter()
            .zip(live.iter())
            .any(|(r, &on)| !on && !r.freed)
    };
    if !pending(live) {
        return;
    }
    let is_marked = |v: NanBox| {
        v.as_handle()
            .is_some_and(|raw| marked.contains(&Handle::from_raw(raw)))
    };
    let wake = |i: usize, live: &mut [bool], extra: &mut Vec<Handle>| {
        if let (Some(on), Some(r)) = (live.get_mut(i), realms.get(i))
            && !*on
            && !r.freed
        {
            *on = true;
            created_realm_roots(r, false, extra);
        }
    };
    for (i, r) in realms.iter().enumerate() {
        if live[i] || r.freed {
            continue;
        }
        let keyed = is_marked(r.global_this)
            || r.this_value.is_some_and(is_marked)
            || r.owner.is_some_and(|h| marked.contains(&h));
        if keyed {
            wake(i, live, extra);
        }
    }
    if !pending(live) {
        return;
    }
    for (&key, &i) in fn_realm.iter().chain(env_realm.iter()) {
        if !live.get(i).copied().unwrap_or(true) && marked.contains(&Handle::from_raw(key)) {
            wake(i, live, extra);
        }
    }
    // The functions of the realms numbered below `FN_REALM_FAR`, by slot.
    for (slot, &b) in marked.created_fns().iter().enumerate() {
        if b != 0 && b != crate::realm::Realm::FN_REALM_FAR {
            let i = usize::from(b) - 1;
            if !live.get(i).copied().unwrap_or(true) && marked.contains_index(slot) {
                wake(i, live, extra);
            }
        }
    }
}
