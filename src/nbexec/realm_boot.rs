//! **Realm boot from a template** (`ROADMAP.md` §2.3): a new interpreter
//! copied from an initialized one instead of building its ~3,400 intrinsic
//! cells again.
//!
//! The first time a thread needs it, a *template* — a pristine interpreter,
//! built the ordinary way (`Interp::new_fresh`) and never run — is made and
//! kept for that thread (one per distinct [`Limits`], since `install_globals`
//! reads some of them). Booting then forks it (`Interp::fork_template`): the
//! realm is copied slot for slot (`Realm::fork`: every handle names the same
//! object in the copy), the global scope gets storage of its own
//! (`Scope::fork_root`), a function table holding prelude code is copied
//! (its inline caches are per runtime), and everything else a runtime keeps
//! for itself — its random state, timers, job queues, WebAssembly store,
//! caches — starts as in a fresh interpreter. A template that holds anything
//! a copy may not share makes the fork return `None`, and the caller builds
//! the interpreter afresh: booting from the template is never the only way.
//!
//! **Policy** — `KATAAN_REALM_BOOT`:
//!
//! - unset (the default, `auto`): a thread's first interpreter is built
//!   afresh (a one-runtime process pays nothing extra); from its second on,
//!   interpreters boot from the template.
//! - `template` (or `1`): every interpreter boots from the template — what
//!   the conformance runs use to check that a template-booted realm passes
//!   the same tests.
//! - `fresh` (or `0`): never.
//!
//! The template is per thread (an interpreter is not `Send`) and is leaked,
//! not dropped, when its thread exits: dropping a realm runs code that may
//! need thread-local state already torn down by then.

use super::Interp;
use crate::limits::Limits;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::mem::ManuallyDrop;

/// How interpreters of this process boot (see the module docs).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootPolicy {
    /// From the second interpreter of a thread on.
    Auto,
    /// Always from the template.
    Template,
    /// Never from the template.
    Fresh,
}

fn policy() -> BootPolicy {
    static POLICY: std::sync::OnceLock<BootPolicy> = std::sync::OnceLock::new();
    *POLICY.get_or_init(|| match std::env::var("KATAAN_REALM_BOOT").as_deref() {
        Ok("template" | "snapshot" | "1") => BootPolicy::Template,
        Ok("fresh" | "0") => BootPolicy::Fresh,
        _ => BootPolicy::Auto,
    })
}

/// This thread's templates and how many interpreters it has made.
struct Templates {
    made: u32,
    by_limits: Vec<(Limits, ManuallyDrop<Box<Interp>>)>,
    /// A limits value whose template could not be forked: built afresh.
    refused: Vec<Limits>,
}

std::thread_local! {
    static TEMPLATES: RefCell<Templates> = const {
        RefCell::new(Templates { made: 0, by_limits: Vec::new(), refused: Vec::new() })
    };
    /// A per-thread override of the policy (tests, embedders).
    static OVERRIDE: core::cell::Cell<Option<BootPolicy>> = const { core::cell::Cell::new(None) };
}

/// Sets this thread's realm-boot policy, overriding `KATAAN_REALM_BOOT`
/// (`None` restores the environment's).
pub fn set_thread_boot_policy(p: Option<BootPolicy>) {
    OVERRIDE.with(|o| o.set(p));
}

/// How many interpreters this thread booted from its template so far.
#[must_use]
pub fn template_boots() -> u64 {
    BOOTS.with(core::cell::Cell::get)
}

std::thread_local! {
    static BOOTS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// A new interpreter booted from this thread's template for `limits`, when
/// the policy asks for one and the template forks; `None` means "build it
/// afresh".
pub(super) fn boot(limits: Limits) -> Option<Interp> {
    let policy = OVERRIDE.with(core::cell::Cell::get).unwrap_or_else(policy);
    if policy == BootPolicy::Fresh {
        return None;
    }
    TEMPLATES
        .try_with(|t| {
            let mut t = t.try_borrow_mut().ok()?;
            t.made = t.made.saturating_add(1);
            if policy == BootPolicy::Auto && t.made < 2 {
                return None;
            }
            if t.refused.contains(&limits) {
                return None;
            }
            if !t.by_limits.iter().any(|(l, _)| *l == limits) {
                let template = Box::new(Interp::new_fresh(limits));
                t.by_limits.push((limits, ManuallyDrop::new(template)));
            }
            let (_, template) = t.by_limits.iter().find(|(l, _)| *l == limits)?;
            match template.fork_template(limits) {
                Some(i) => {
                    BOOTS.with(|b| b.set(b.get() + 1));
                    Some(i)
                }
                None => {
                    t.refused.push(limits);
                    None
                }
            }
        })
        .ok()
        .flatten()
}

impl Interp {
    /// An independent interpreter copied from this pristine one (see the
    /// module docs), or `None` when this one holds state no copy may share.
    pub(crate) fn fork_template(&self, limits: Limits) -> Option<Interp> {
        // Every field is named here (no `..`), so a field added to `Interp`
        // does not compile until someone decides whether a fork copies it.
        let Interp {
            realm,
            json_lone_base,
            realm_spares: _,
            current,
            var_scope,
            eval_var_scope,
            script_eval_globals: _,
            annexb_block_fns: _,
            builtin_iter_protos,
            #[cfg(feature = "intl")]
            default_collator,
            #[cfg(feature = "intl")]
            collator_memo,
            temporal_protos,
            new_target_in_scope: _,
            super_call_in_scope: _,
            eval_depth: _,
            rng_state: _,
            this_val,
            new_target: _,
            reflect_new_target: _,
            array_proto_generic,
            regexp_pattern_is_regexp,
            join_stack: _,
            json_shape_memo: _,
            json_proofs: _,
            json_out_hint: _,
            json_parse_memo: _,
            array_like_present: _,
            wasm: _,
            symbol_registry,
            symbol_registry_keys,
            well_known_symbols,
            has_instance_key,
            tagged_template_cache: _,
            string_symbol_checked,
            date_method_resolved,
            eval_site_epoch: _,
            eval_site_counter: _,
            regexp_proto,
            main_regexp_proto,
            regexp_ctor,
            module_source_intrinsic,
            #[cfg(feature = "intl")]
            intl_intern,
            current_home_object: _,
            in_field_initializer: _,
            eval_param_names: _,
            microtasks,
            async_context: _,
            async_saved: _,
            promise_hook: _,
            in_promise_hook: _,
            rejection_tracker: _,
            clone_hooks,
            async_batch: _,
            async_batch_gc: _,
            job_gc: _,
            call_serial: _,
            run_gc: _,
            loop_keep: _,
            promise_ctor_ic: _,
            promise_then_ic: _,
            promise_intrinsics: _,
            macrotasks: _,
            timer_next_id: _,
            timer_seq: _,
            virtual_now: _,
            strict,
            global_this,
            output: _,
            global_scope,
            created_realms,
            // (Refused below while a realm was made: no template then.)
            realm_template: _,
            realm_template_refused: _,
            fn_realm,
            env_realm,
            free_realms: _,
            realm_guards,
            held_envs,
            cur_realm,
            main_global_this,
            main_global_scope,
            main_intrinsics,
            eval_programs: _,
            #[cfg(all(feature = "module", feature = "std"))]
                modules: _,
            #[cfg(all(feature = "module", feature = "std"))]
            module_imports,
            #[cfg(all(feature = "module", feature = "std"))]
                import_meta: _,
            #[cfg(all(feature = "module", feature = "std"))]
                script_import_base: _,
            #[cfg(all(feature = "module", feature = "std"))]
                dyn_import_referrer: _,
            #[cfg(all(feature = "module", feature = "std"))]
            module_namespaces,
            #[cfg(all(feature = "module", feature = "std"))]
                deferred_namespaces: _,
            #[cfg(all(feature = "module", feature = "std"))]
                active_module_key: _,
            host_fns,
            agent: _,
            subject_units_cache: _,
            lean_units: _,
            lean_spans: _,
            regexp_exec_lookup: _,
            regexp_flags_proof: _,
            #[cfg(feature = "regex")]
                regexp_proto_proof: _,
            #[cfg(feature = "regex")]
                regexp_split_memo: _,
            regexp_symbol_lookup: _,
            str_iter_site: _,
            #[cfg(feature = "regex")]
                exec_mirror_tries: _,
            iter_symbol_key: _,
            regexp_symbol_keys: _,
            #[cfg(feature = "regex")]
                match_array_shape: _,
            #[cfg(feature = "regex")]
                match_array_shape_d: _,
            #[cfg(feature = "regex")]
                indices_array_shape: _,
            arg_maps,
            vm_table,
            vm_ext_table,
            vm_realm_guards,
            glob_epoch_keys: _,
            vm_eval_cache: _,
            hoist_skip_fns: _,
            vm_eval_home: _,
            vm_eval_privates: _,
            vm_eval_derived: _,
            // Per-run stack-trace state: a fork starts with none.
            script_origin: _,
            in_prepare_stack: _,
            own_stack: _,
            stack_pair: _,
            #[cfg(all(feature = "module", feature = "std"))]
                module_syntax_note: _,
            error_ctor_cache: _,
            source_maps: _,
            error_ctor_skip: _,
        } = self;

        // What a pristine interpreter never holds; refuse rather than share.
        let one_scope = current.ptr_eq(global_scope)
            && var_scope.ptr_eq(global_scope)
            && main_global_scope.ptr_eq(global_scope);
        #[cfg(all(feature = "module", feature = "std"))]
        let modules_clear = module_namespaces.is_empty();
        #[cfg(not(all(feature = "module", feature = "std")))]
        let modules_clear = true;
        if !one_scope
            || eval_var_scope.is_some()
            || !created_realms.is_empty()
            || !host_fns.is_empty()
            // Host clone hooks are persistent slots into this heap; a fork
            // starts without them (the host installs its own).
            || !clone_hooks.is_empty()
            || !microtasks.is_empty()
            || !arg_maps.is_empty()
            || !vm_realm_guards.is_empty()
            || !realm_guards.is_empty()
            || !held_envs.is_empty()
            || !env_realm.is_empty()
            || !modules_clear
        {
            return None;
        }

        let scope = global_scope.fork_root()?;
        let realm = realm.fork(limits)?;
        let mut f = Interp::bare(limits);
        f.realm = Box::new(realm);
        f.json_lone_base = *json_lone_base;
        f.current = scope.clone();
        f.var_scope = scope.clone();
        f.global_scope = scope.clone();
        f.main_global_scope = scope;
        f.builtin_iter_protos = builtin_iter_protos.clone();
        #[cfg(feature = "intl")]
        {
            f.default_collator = default_collator.clone();
            f.collator_memo = collator_memo.clone();
            f.intl_intern = intl_intern.clone();
        }
        f.temporal_protos = temporal_protos.clone();
        f.this_val = *this_val;
        f.array_proto_generic = *array_proto_generic;
        f.regexp_pattern_is_regexp = *regexp_pattern_is_regexp;
        f.symbol_registry = symbol_registry.clone();
        f.symbol_registry_keys = symbol_registry_keys.clone();
        f.well_known_symbols = well_known_symbols.clone();
        f.has_instance_key = has_instance_key.clone();
        f.string_symbol_checked = *string_symbol_checked;
        f.date_method_resolved = *date_method_resolved;
        f.regexp_proto = *regexp_proto;
        f.main_regexp_proto = *main_regexp_proto;
        f.regexp_ctor = *regexp_ctor;
        f.module_source_intrinsic = *module_source_intrinsic;
        f.strict = *strict;
        f.global_this = *global_this;
        f.fn_realm = fn_realm.clone();
        f.cur_realm = *cur_realm;
        f.main_global_this = *main_global_this;
        f.main_intrinsics = *main_intrinsics;
        #[cfg(all(feature = "module", feature = "std"))]
        {
            f.module_imports = module_imports.clone();
        }
        // Prelude code: a table of its own (a function's inline caches and
        // compiled tier belong to one runtime; a clone starts them empty).
        f.vm_table = vm_table
            .as_ref()
            .map(|t| crate::nbvm::FnTable::from(t.to_vec()));
        f.vm_ext_table = vm_ext_table
            .as_ref()
            .map(|t| crate::nbvm::FnTable::from(t.to_vec()));
        Some(f)
    }
}
