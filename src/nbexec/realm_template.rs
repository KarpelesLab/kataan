//! **Realms copied from a template** (`ROADMAP.md` §5.1): a new realm — a
//! `node:vm` context, a `ShadowRealm`, `$262.createRealm()` — is a copy of
//! a pristine realm this interpreter built once, instead of a fresh run of
//! `install_globals`.
//!
//! The template is built by the first `Interp::create_realm_env`, the
//! ordinary way (`Interp::build_realm`), and kept: its cells (the heap's
//! allocation mark lists them) and the side-table entries keyed by them
//! (`crate::realm::CellTemplate`), its global scope, its global object
//! and the captures a build leaves (its intrinsic slots, `%RegExp.prototype%`,
//! its `Intl` and `Temporal` prototypes, its `%Array.prototype.values%`).
//! A program that makes no other realm never builds one.
//!
//! Each realm is then made by copying: every mutable cell is copied and its
//! handles forwarded to the copies (layouts, native function ids and
//! property tables come along in bulk; strings and symbols are shared), the
//! global scope is forked with forwarded values, and the captures are
//! forwarded. Everything after — the realm's number, its default-prototype
//! records, its functions' realm tags — is done for a copy exactly as for a
//! built realm (`create_realm_env`).
//!
//! The template stays pristine: nothing it holds is handed out (the build's
//! side effects on the interpreter — the `Temporal` prototypes, the array
//! iteration records, the lazily shared prototypes — are undone after it),
//! no code ever runs in it, and its cells are roots while it is kept.
//!
//! `KATAAN_REALM_TEMPLATE=0` turns copying off (every realm is built), for
//! comparison. A template the heap cannot copy faithfully (see
//! `Realm::cell_template_since`) is refused, and realms are built.

use super::*;
use crate::realm::CellTemplate;

/// What a realm's build (or copy) leaves: its global environment and the
/// captures `create_realm_env` records.
pub(super) struct BuiltRealm {
    pub(super) global_scope: Scope,
    pub(super) global_this: NanBox,
    pub(super) intrinsics: RealmIntrinsics,
    pub(super) regexp_proto: Option<Handle>,
    pub(super) intl_protos: alloc::collections::BTreeMap<u16, Handle>,
    pub(super) temporal_protos: Vec<Option<Handle>>,
    /// The function cells it made (raw handles).
    pub(super) fns: Vec<u64>,
    /// Whether `fns` is complete (no sweep during the build).
    pub(super) fns_known: bool,
    /// The allocation mark the build started at.
    pub(super) mark: crate::heap::AllocMark,
}

/// The pristine realm (see the module docs).
pub(crate) struct RealmTemplate {
    cells: CellTemplate,
    global_scope: Scope,
    global_this: NanBox,
    intrinsics: RealmIntrinsics,
    regexp_proto: Option<Handle>,
    intl_protos: alloc::collections::BTreeMap<u16, Handle>,
    temporal_protos: Vec<Option<Handle>>,
    /// Its `%Array.prototype.values%` (each realm's is recorded for the
    /// VM's array iteration).
    values_fn: Option<Handle>,
    /// `own_stack` when it was built (it decides whether `Error.prototype`
    /// has a `stack`): a template built otherwise is rebuilt.
    own_stack: bool,
    /// Every cell is known old (ages only grow, and nothing writes the
    /// template's cells): minor collections need not root them.
    old: core::cell::Cell<bool>,
}

impl RealmTemplate {
    /// Every handle the template keeps alive.
    pub(super) fn roots(&self, out: &mut Vec<Handle>) {
        out.extend(self.cells.roots());
        self.global_scope.for_each_handle(&mut |h| out.push(h));
    }

    /// Whether every one of the template's cells is old, so that a minor
    /// collection (which presumes old cells alive) need not root them.
    pub(super) fn all_old(&self, realm: &crate::realm::Realm) -> bool {
        if !self.old.get() && realm.all_old(self.cells.roots()) {
            self.old.set(true);
        }
        self.old.get()
    }

    /// Whether `h` is one of the template's cells.
    #[cfg(test)]
    pub(crate) fn holds(&self, h: Handle) -> bool {
        self.cells.holds(h)
    }

    /// Whether `h` is one of the template's copied (not shared) cells.
    #[cfg(test)]
    pub(crate) fn copies(&self, h: Handle) -> bool {
        self.cells.copies(h)
    }
}

#[cfg(test)]
impl Interp {
    /// Hands the template's global object to the collecting loop's kept
    /// values, as a leak would (the leak check's own test).
    pub(crate) fn leak_realm_template_for_test(&mut self) {
        if let Some(g) = self.realm_template.as_ref().map(|t| t.global_this) {
            self.loop_keep.push(g);
        }
    }
}

/// Whether realms are copied from a template (`KATAAN_REALM_TEMPLATE`,
/// or this thread's [`set_thread_copying`]).
fn template_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        OVERRIDE.with(core::cell::Cell::get).unwrap_or_else(|| {
            *ON.get_or_init(|| {
                !matches!(std::env::var("KATAAN_REALM_TEMPLATE").as_deref(), Ok("0"))
            })
        })
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

#[cfg(feature = "std")]
std::thread_local! {
    static OVERRIDE: core::cell::Cell<Option<bool>> = const { core::cell::Cell::new(None) };
}

/// Sets whether this thread's interpreters copy new realms from a template
/// (`Some(false)`: every realm is built by `install_globals`), overriding
/// `KATAAN_REALM_TEMPLATE`; `None` restores the environment's choice. For
/// tests and embedders comparing the two.
#[cfg(feature = "std")]
pub fn set_thread_copying(on: Option<bool>) {
    OVERRIDE.with(|o| o.set(on));
}

impl Interp {
    /// A new realm copied from the template (built first when there is
    /// none yet), or `None` when the template is off or refused: the caller
    /// builds the realm.
    pub(super) fn realm_from_template(&mut self) -> Option<BuiltRealm> {
        if self.realm_template_refused || !template_enabled() {
            return None;
        }
        if self
            .realm_template
            .as_ref()
            .is_some_and(|t| t.own_stack != self.own_stack)
        {
            self.realm_template = None;
        }
        if self.realm_template.is_none() {
            match self.build_realm_template() {
                Ok(()) => {}
                // (The build is an ordinary realm: it is this one.)
                Err(built) => {
                    self.realm_template_refused = true;
                    return Some(*built);
                }
            }
        }
        let t = self.realm_template.take()?;
        let made = self.copy_realm_template(&t);
        self.realm_template = Some(t);
        if made.is_none() {
            self.realm_template_refused = true;
        }
        made
    }

    /// Builds the template: an ordinary realm build, kept pristine (see the
    /// module docs). `Err` with the realm built when the heap cannot copy
    /// it, which then serves as the realm asked for.
    fn build_realm_template(&mut self) -> Result<(), alloc::boxed::Box<BuiltRealm>> {
        // What the build may change on the interpreter beyond its own
        // realm's records, put back after it so the template's objects stay
        // unreachable: the lazily made shared prototypes, the array
        // iteration records.
        let iter_protos = self.builtin_iter_protos.clone();
        let array_iter = self.realm.vm_array_iter_mut().clone();
        let built = self.build_realm();
        let values_fn = self
            .realm
            .vm_array_iter_mut()
            .values_fns
            .last()
            .copied()
            .filter(|h| !array_iter.values_fns.contains(h));
        self.builtin_iter_protos = iter_protos;
        *self.realm.vm_array_iter_mut() = array_iter;
        let Some(cells) = self.realm.cell_template_since(built.mark) else {
            // (The realm is used as built: its records go back.)
            if let Some(v) = values_fn {
                self.realm.vm_array_iter_mut().values_fns.push(v);
            }
            return Err(alloc::boxed::Box::new(built));
        };
        self.realm_template = Some(alloc::boxed::Box::new(RealmTemplate {
            cells,
            global_scope: built.global_scope,
            global_this: built.global_this,
            intrinsics: built.intrinsics,
            regexp_proto: built.regexp_proto,
            intl_protos: built.intl_protos,
            temporal_protos: built.temporal_protos,
            values_fn,
            own_stack: self.own_stack,
            old: core::cell::Cell::new(false),
        }));
        Ok(())
    }

    /// A copy of the template `t` (see the module docs), or `None` when its
    /// cells no longer copy.
    fn copy_realm_template(&mut self, t: &RealmTemplate) -> Option<BuiltRealm> {
        let mark = self.realm.alloc_mark();
        let new = self.realm.clone_cell_template(&t.cells)?;
        let c = &t.cells;
        let fwd = |h: Handle| c.forward(&new, h);
        let fwd_opt = |h: Option<Handle>| h.map(fwd);
        let global_scope = t.global_scope.fork_root()?;
        global_scope.relocate_handles(&fwd);
        let i = &t.intrinsics;
        let intrinsics = RealmIntrinsics {
            default_object_proto: fwd_opt(i.default_object_proto),
            array_proto: fwd_opt(i.array_proto),
            promise_proto: fwd_opt(i.promise_proto),
            function_proto: fwd_opt(i.function_proto),
            symbol_proto: fwd_opt(i.symbol_proto),
            string_proto: fwd_opt(i.string_proto),
            bigint_proto: fwd_opt(i.bigint_proto),
            number_proto: fwd_opt(i.number_proto),
            boolean_proto: fwd_opt(i.boolean_proto),
            typed_array: fwd_opt(i.typed_array),
            array_buffer_proto: fwd_opt(i.array_buffer_proto),
            throw_type_error: fwd_opt(i.throw_type_error),
            realm: i.realm,
            // (Other slots than the template's: a stamp of their own.)
            stamp: crate::realm::mint_intrinsics_stamp(),
        };
        if let Some(v) = t.values_fn {
            let v = fwd(v);
            self.realm.vm_array_iter_mut().values_fns.push(v);
        }
        let fns = c.functions(&new).collect();
        Some(BuiltRealm {
            global_scope,
            global_this: c.forward_value(&new, t.global_this),
            intrinsics,
            regexp_proto: fwd_opt(t.regexp_proto),
            intl_protos: t.intl_protos.iter().map(|(k, v)| (*k, fwd(*v))).collect(),
            temporal_protos: t.temporal_protos.iter().map(|p| fwd_opt(*p)).collect(),
            fns,
            fns_known: true,
            mark,
        })
    }
}
