//! Lexical environments (scope chains) for the interpreter: the global
//! environment, module environments, and the environments of bytecode-VM code
//! that uses dynamic scoping (direct `eval`, `with`), which the VM holds as
//! `Cell::Env` values.
//!
//! A `Scope` is a reference-counted frame of `name → `[`NanBox`] bindings with
//! a link to its enclosing scope; resolution walks the parent chain
//! inner-first.
//!
//! Bindings hold only [`NanBox`] values (heap references are handles), so a
//! scope is `'static` and the GC can trace a closure's captured handles via
//! `Scope::for_each_handle`.
//!
//! [`NanBox`]: crate::nanbox::NanBox
//!
//! Pure, safe `alloc`-only Rust.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// [`Binding`] flag: a `const` binding (reassignment is a TypeError).
const B_CONST: u8 = 1;
/// [`Binding`] flag: a *soft* immutable binding — a named function
/// expression's own name (strict reassignment throws, sloppy is a no-op).
const B_SOFT_CONST: u8 = 2;
/// [`Binding`] flag: a global `var`/function binding whose global-object
/// property is non-writable (`Object.defineProperty(globalThis, x, {writable:
/// false})`, `Object.freeze(globalThis)`): a write is the failed `[[Set]]` of
/// that property — strict code throws a TypeError, sloppy code drops it.
const B_READONLY: u8 = 4;

/// One binding of a frame: its value and its kind flags (`B_*`).
#[derive(Clone, Copy)]
struct Binding {
    value: NanBox,
    flags: u8,
    /// Listed in its frame's [`WriteLog::slots`] (each slot once).
    logged: bool,
}

/// A root scope's **write log** for the minor collector (see
/// [`Scope::for_each_handle_minor`]): which of its bindings may hold a young
/// object, so that a minor collection roots those and not every binding (a
/// script with tens of thousands of global functions made every minor
/// collection walk them all).
///
/// After any collection every surviving object is old, so a binding can then
/// hold a young object only through a write since. Every Rust write of a
/// heap handle into the frame lists its slot (`slots`). Compiled code stores
/// through a validated binding address ([`Scope::jit_binding_ptr`]) without
/// running Rust: its slot is listed when the address is handed out for
/// writing (`jit`), with the global binding epoch it was validated under.
/// Compiled code uses the address only while that epoch is current, so the
/// entry stays until a collection that scanned it finds that epoch can never
/// be current again: a *change* since ([`stamp_may_recur`]). A realm switch
/// alone does not do: it moves only the epoch's realm part, which the next
/// switch back restores (see [`crate::object::SwitchEpoch`]).
struct WriteLog {
    /// The slots a heap handle was written into since the last collection.
    slots: Vec<u32>,
    /// Slots whose write address compiled code may hold, each with the
    /// global binding epoch it was validated under.
    jit: BTreeMap<u32, u64>,
    /// Whether the next minor root walk must visit every binding: the log is
    /// new (writes before it went unrecorded) or the bindings were relocated.
    all: bool,
}

/// Whether root scopes keep a [`WriteLog`] for the minor collector:
/// `KATAAN_GC_GLOBAL_LOG=0` turns it off (every minor collection then walks
/// every global binding). Read once per process.
fn write_log_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_GC_GLOBAL_LOG").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// The source of frame *generations* (`ScopeData::generation`): unique across every
/// scope, so an inline cache can never confuse two frames (or one frame before
/// and after a deletion).
static NEXT_GEN: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// The **global binding epoch**: bumped whenever a root scope's (the global
/// scope's, a module's) set of bindings, their slot storage, their `const`
/// marks or their initialization may have changed, and whenever a global
/// object's own keys may have (see `crate::object::JIT_FLAG_GLOBAL`). The
/// compiled tier keeps validated global binding addresses across calls while
/// it holds an unchanged value (`jit_helper_global_ref`'s facts are about
/// exactly these things). Process-wide, so a change on any thread merely
/// retires every cached address. Never reaches `u64::MAX` (the compiled
/// tier's "nothing validated" mark). The running realm is part of the value
/// (see [`crate::object::SwitchEpoch`]): a call into another realm and back
/// keeps the addresses validated in the caller's realm.
static GLOBAL_BINDING_EPOCH: crate::object::SwitchEpoch = crate::object::SwitchEpoch::new();

/// The current global binding epoch (see [`bump_global_binding_epoch`]).
#[inline]
#[must_use]
pub(crate) fn global_binding_epoch() -> u64 {
    GLOBAL_BINDING_EPOCH.get()
}

/// Retires every global binding address the compiled tier validated (see
/// [`global_binding_epoch_addr`]).
#[inline]
pub(crate) fn bump_global_binding_epoch() {
    GLOBAL_BINDING_EPOCH.bump();
}

/// Moves the global binding epoch to the realm `realm`
/// (`Realm::running_realm`'s numbering), the interpreter `owner` switching
/// to it with that realm's own global scope (see
/// [`crate::object::SwitchEpoch::switch_to`]).
pub(crate) fn global_binding_epoch_switch(realm: u32, owner: u64) {
    GLOBAL_BINDING_EPOCH.switch_to(realm, owner);
}

/// Whether a binding address validated under the global binding epoch
/// `stamp` may be used again while the epoch is `now`: no change counted
/// between the two. Their realm parts may differ: a realm switch (this
/// interpreter's into another realm, or the owner's on another thread, see
/// [`crate::object::SwitchEpoch`]) moves only that part, and the switch back
/// makes `stamp` current again with no revalidation. Changes only ever add up,
/// so a stamp of an older count is retired for good.
#[inline]
const fn stamp_may_recur(stamp: u64, now: u64) -> bool {
    const BITS: u32 = crate::object::SwitchEpoch::SLOT_BITS;
    stamp >> BITS == now >> BITS
}

/// The address of the global binding epoch counter, which compiled code reads
/// with a plain load (an `AtomicU64` has `u64`'s layout).
#[must_use]
#[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
pub(crate) fn global_binding_epoch_addr() -> usize {
    GLOBAL_BINDING_EPOCH.addr()
}

/// A per-instruction inline cache over a frame's bindings: the frame
/// generation it was filled under and the slot its name lives in. A hit is a
/// generation compare and a slot load instead of a by-name search. A frame's
/// generation is issued on first use and reissued whenever a slot is freed
/// (`delete`), so a cached slot is valid exactly while the generations match.
#[derive(Debug, Default)]
pub struct SlotCache {
    generation: Cell<u64>,
    slot: Cell<u32>,
}

impl Clone for SlotCache {
    fn clone(&self) -> Self {
        SlotCache {
            generation: Cell::new(self.generation.get()),
            slot: Cell::new(self.slot.get()),
        }
    }
}

/// A reference-counted lexical scope: its own bindings plus a link to the
/// enclosing scope. Cloning shares the same frame (closures capture by sharing).
#[derive(Clone)]
pub struct Scope(Rc<RefCell<ScopeData>>);

struct ScopeData {
    /// This frame's names, each mapped to its slot in `slots`. A slot stays put
    /// for the binding's lifetime (redeclaring reuses it), so a [`SlotCache`]
    /// can address it directly.
    names: BTreeMap<String, u32>,
    /// The bindings, indexed by slot. A `const` binding carries `B_CONST`
    /// (reassignment is a TypeError); a named function expression's own name
    /// carries `B_SOFT_CONST` (reassignment throws in strict mode but is a
    /// silent no-op in sloppy mode, per SetMutableBinding on an immutable
    /// binding). A deleted binding's slot is cleared and listed in `free`.
    slots: Vec<Binding>,
    /// Slots freed by `delete_local`, reused by the next new binding.
    free: Vec<u32>,
    /// The generation [`SlotCache`]s over this frame are filled under; `0`
    /// until one is first needed, and reset to `0` when a slot is freed.
    generation: u64,
    parent: Option<Scope>,
    /// Names in this frame created as *deletable* bindings — a sloppy `eval`'s
    /// `var`/function declaration hoisted into a non-global variable environment
    /// (EvalDeclarationInstantiation's `CreateMutableBinding(name, true)`). Unlike
    /// an ordinary `var`/function binding, `delete name` removes these and returns
    /// `true`. `None` until the first one is recorded (ordinary frames stay lean).
    deletable: Option<alloc::collections::BTreeSet<String>>,
    /// Set ONLY on the child scope introduced by a `catch (param)` clause. Per
    /// Annex B.3.4, a sloppy `var`/function declaration (including one inside a
    /// direct `eval`) is permitted to redeclare a catch parameter, so the
    /// EvalDeclarationInstantiation lexical-collision walk skips catch frames.
    catch_scope: bool,
    /// The object environment record of a `with (obj)` statement, set ONLY on the
    /// child scope that the `with` body runs in (`None` on every other frame).
    /// Resolution interleaves this frame's object with the surrounding lexical
    /// frames (see `Interp::with_binding`), so an inner local binding shadows the
    /// object and the object shadows an outer binding. Because the body runs in
    /// this child, a closure created inside a `with` captures the object
    /// naturally — `with` is *lexically* scoped: a function defined elsewhere and
    /// merely *called* inside the `with` does not see the object.
    with_obj: Option<NanBox>,
    /// Set ONLY on a module's top-level scope: that module's import-alias table
    /// (`local name → (exporting module scope, exported local name)`). Code
    /// whose environment chain reaches this frame (a direct `eval` inside the
    /// module) restores the module's `module_imports` from it — even when
    /// reached from *another* module — by walking to the nearest module frame
    /// (`Scope::module_imports`). `None` on ordinary frames.
    #[allow(clippy::type_complexity)]
    module_imports: Option<Rc<BTreeMap<String, (Scope, String)>>>,
    /// Set ONLY on a module's top-level scope: that module's `import.meta`
    /// object. `import.meta` is *per module*, not per running context, so a
    /// function defined in module A and called from module B must still see A's
    /// meta object — found by walking the environment chain to the nearest
    /// module frame. `None` on ordinary frames.
    module_meta: Option<NanBox>,
    /// Names declared *lexically* (`let`/`const`/`class`) at the top level of the
    /// function/eval/program body whose variable environment this frame is. In
    /// this engine a function body's lexical environment and variable environment
    /// share a single frame; this set records which of the frame's names came from
    /// a top-level lexical declaration (as opposed to a `var`, parameter or
    /// hoisted function). It is read only by EvalDeclarationInstantiation, so a
    /// sloppy direct `eval("var x")` can reject a `var` that collides with a
    /// like-named top-level `let`/`const`/`class` (which the spec keeps in a
    /// distinct lexical Environment Record). `None` on frames that carry none.
    lexical: Option<alloc::collections::BTreeSet<String>>,
    /// A root scope's write log for the minor collector (see [`WriteLog`]);
    /// `None` until a minor collection first roots the frame.
    log: Option<alloc::boxed::Box<WriteLog>>,
}

impl ScopeData {
    /// Whether changes to this frame's bindings retire compiled code's
    /// validated binding addresses ([`bump_global_binding_epoch`]): a root
    /// scope's, and a module's top-level scope's (compiled module code
    /// reads and writes its own bindings through such addresses, see
    /// `jit_helper_global_ref`).
    fn epoch_tracked(&self) -> bool {
        self.parent.is_none() || self.module_imports.is_some()
    }

    /// The write barrier of the binding at slot `i`, just assigned `value`:
    /// lists the slot in the frame's write log, when it keeps one, if
    /// `value` is a heap handle.
    #[inline(always)]
    fn note_write(&mut self, i: u32, value: NanBox) {
        if let Some(log) = self.log.as_deref_mut()
            && value.is_handle()
            && let Some(b) = self.slots.get_mut(i as usize)
            && !b.logged
        {
            b.logged = true;
            log.slots.push(i);
        }
    }

    fn slot_of(&self, name: &str) -> Option<&Binding> {
        self.names.get(name).map(|&i| &self.slots[i as usize])
    }

    fn slot_of_mut(&mut self, name: &str) -> Option<&mut Binding> {
        match self.names.get(name) {
            Some(&i) => Some(&mut self.slots[i as usize]),
            None => None,
        }
    }

    /// Binds `name` to `value` in this frame, keeping an existing binding's slot
    /// and flags; returns the binding.
    fn bind(&mut self, name: &str, value: NanBox) -> &mut Binding {
        if self.epoch_tracked() {
            // A new binding (its storage may move), a redeclaration (back in
            // its temporal dead zone, say) or a kind change to follow.
            bump_global_binding_epoch();
        }
        let i = match self.names.get(name) {
            Some(&i) => i,
            None => {
                let mut b = Binding {
                    value,
                    flags: 0,
                    logged: false,
                };
                let i = match self.free.pop() {
                    Some(i) => {
                        // (A freed slot keeps its place in the write log.)
                        b.logged = self.slots[i as usize].logged;
                        self.slots[i as usize] = b;
                        i
                    }
                    None => {
                        self.slots.push(b);
                        (self.slots.len() - 1) as u32
                    }
                };
                self.names.insert(String::from(name), i);
                i
            }
        };
        self.slots[i as usize].value = value;
        self.note_write(i, value);
        &mut self.slots[i as usize]
    }

    /// The slot of `name` in this frame through `cache`, filling it on a miss.
    fn cached_slot(&mut self, name: &str, cache: &SlotCache) -> Option<u32> {
        if self.generation != 0 && cache.generation.get() == self.generation {
            return Some(cache.slot.get());
        }
        let i = *self.names.get(name)?;
        if self.generation == 0 {
            self.generation = NEXT_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        cache.generation.set(self.generation);
        cache.slot.set(i);
        Some(i)
    }
}

impl Scope {
    /// An independent copy of this **root** scope — same names, slots and
    /// flags, its own storage — for a forked realm (the realm boot template):
    /// the values are copied as they are, which is right because the fork
    /// keeps every heap handle. The copy takes a fresh generation on first use
    /// (so no inline cache filled against this frame validates against it),
    /// and its write log asks the next minor collection to walk every binding.
    /// `None` for a frame with a parent, a `with` object or module bindings.
    pub(crate) fn fork_root(&self) -> Option<Scope> {
        let d = self.0.borrow();
        if d.parent.is_some()
            || d.with_obj.is_some()
            || d.module_imports.is_some()
            || d.module_meta.is_some()
        {
            return None;
        }
        let log = d.log.as_ref().map(|l| {
            alloc::boxed::Box::new(WriteLog {
                slots: l.slots.clone(),
                jit: BTreeMap::new(),
                all: true,
            })
        });
        Some(Scope(Rc::new(RefCell::new(ScopeData {
            names: d.names.clone(),
            slots: d.slots.clone(),
            free: d.free.clone(),
            generation: 0,
            parent: None,
            deletable: d.deletable.clone(),
            catch_scope: d.catch_scope,
            with_obj: None,
            module_imports: None,
            module_meta: None,
            lexical: d.lexical.clone(),
            log,
        }))))
    }

    /// A new root scope (no parent). It keeps a write log from the start (see
    /// [`WriteLog`]), so no write, and no write address handed to compiled
    /// code, ever goes unlisted.
    #[must_use]
    pub fn root() -> Self {
        let log = write_log_enabled().then(|| {
            alloc::boxed::Box::new(WriteLog {
                slots: Vec::new(),
                jit: BTreeMap::new(),
                all: false,
            })
        });
        Scope(Rc::new(RefCell::new(ScopeData {
            names: BTreeMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            generation: 0,
            parent: None,
            deletable: None,
            catch_scope: false,
            with_obj: None,
            module_imports: None,
            module_meta: None,
            lexical: None,
            log,
        })))
    }

    /// [`for_each_handle`](Self::for_each_handle) for a **minor** collection's
    /// roots: a root scope with a write log visits only the bindings it lists
    /// (every other binding holds an old object or none: see [`WriteLog`]).
    /// Every other frame of the chain is visited whole. After the collection
    /// ran, [`gc_log_reset`](Self::gc_log_reset) must be called on the chain.
    pub fn for_each_handle_minor(&self, visit: &mut dyn FnMut(Handle)) {
        let data = self.0.borrow();
        if let Some(log) = data.log.as_deref()
            && !log.all
        {
            let mut one = |i: u32| {
                if let Some(raw) = data.slots.get(i as usize).and_then(|b| b.value.as_handle()) {
                    visit(Handle::from_raw(raw));
                }
            };
            for &i in &log.slots {
                one(i);
            }
            for &i in log.jit.keys() {
                one(i);
            }
            for v in [data.with_obj, data.module_meta].into_iter().flatten() {
                if let Some(raw) = v.as_handle() {
                    visit(Handle::from_raw(raw));
                }
            }
            if let Some(p) = &data.parent {
                p.for_each_handle_minor(visit);
            }
            return;
        }
        for b in &data.slots {
            if let Some(raw) = b.value.as_handle() {
                visit(Handle::from_raw(raw));
            }
        }
        for v in [data.with_obj, data.module_meta].into_iter().flatten() {
            if let Some(raw) = v.as_handle() {
                visit(Handle::from_raw(raw));
            }
        }
        if let Some(p) = &data.parent {
            p.for_each_handle_minor(visit);
        }
    }

    /// After a collection (minor or full) that rooted this scope chain
    /// ([`for_each_handle_minor`](Self::for_each_handle_minor) or
    /// [`for_each_handle`](Self::for_each_handle)): every object its bindings
    /// hold is now old, so the write logs start over. A compiled-code write
    /// address stays listed while the epoch it was validated under may be
    /// current again (compiled code may still store through it: see
    /// [`stamp_may_recur`]).
    pub fn gc_log_reset(&self) {
        self.gc_log_reset_at(global_binding_epoch());
    }

    /// [`gc_log_reset`](Self::gc_log_reset) with the global binding epoch at
    /// `epoch`.
    fn gc_log_reset_at(&self, epoch: u64) {
        let mut cur = Some(self.clone());
        while let Some(s) = cur {
            let mut data = s.0.borrow_mut();
            let ScopeData { slots, log, .. } = &mut *data;
            if let Some(log) = log.as_deref_mut() {
                for &i in &log.slots {
                    if let Some(b) = slots.get_mut(i as usize) {
                        b.logged = false;
                    }
                }
                log.slots.clear();
                log.jit.retain(|_, e| stamp_may_recur(*e, epoch));
                log.all = false;
            }
            cur = data.parent.clone();
        }
    }

    /// Under `KATAAN_GC_VERIFY`, before a minor collection: the first binding
    /// of this chain's write-logged root scopes that holds an object `young`
    /// reports young without being listed (a write that missed the barrier).
    #[must_use]
    pub fn gc_log_violation(&self, young: &dyn Fn(Handle) -> bool) -> Option<(String, Handle)> {
        let data = self.0.borrow();
        if let Some(log) = data.log.as_deref()
            && !log.all
        {
            for (name, &i) in &data.names {
                let Some(b) = data.slots.get(i as usize) else {
                    continue;
                };
                if let Some(raw) = b.value.as_handle() {
                    let h = Handle::from_raw(raw);
                    if young(h) && !b.logged && !log.jit.contains_key(&i) {
                        return Some((name.clone(), h));
                    }
                }
            }
        }
        data.parent.as_ref().and_then(|p| p.gc_log_violation(young))
    }

    /// A new child scope nested inside `self`.
    #[must_use]
    pub fn child(&self) -> Self {
        Scope(Rc::new(RefCell::new(ScopeData {
            names: BTreeMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            generation: 0,
            parent: Some(self.clone()),
            deletable: None,
            catch_scope: false,
            with_obj: None,
            module_imports: None,
            module_meta: None,
            lexical: None,
            log: None,
        })))
    }

    /// A new child scope that enters a `with (obj)` object environment. The body
    /// of a `with` statement runs in this child so the object is captured
    /// lexically by any closure created inside it.
    #[must_use]
    pub fn child_with(&self, obj: NanBox) -> Self {
        let child = self.child();
        child.0.borrow_mut().with_obj = Some(obj);
        child
    }

    /// A new child scope introduced by a `catch (param)` clause (marked so the
    /// EvalDeclarationInstantiation lexical-collision walk can skip it — a sloppy
    /// `var` may redeclare a catch parameter, Annex B.3.4).
    #[must_use]
    pub fn child_catch(&self) -> Self {
        let child = self.child();
        child.0.borrow_mut().catch_scope = true;
        child
    }

    /// Whether this frame is a `catch (param)` environment.
    #[must_use]
    pub fn is_catch(&self) -> bool {
        self.0.borrow().catch_scope
    }

    /// Records `name` as a top-level *lexical* (`let`/`const`/`class`) declaration
    /// of the body whose variable environment this frame is. Read only by
    /// EvalDeclarationInstantiation (see the `lexical` field).
    pub fn mark_lexical(&self, name: &str) {
        self.0
            .borrow_mut()
            .lexical
            .get_or_insert_with(alloc::collections::BTreeSet::new)
            .insert(String::from(name));
    }

    /// Whether `name` was recorded as a top-level lexical declaration of this
    /// frame's body (see [`Scope::mark_lexical`]).
    #[must_use]
    pub fn has_lexical(&self, name: &str) -> bool {
        self.0
            .borrow()
            .lexical
            .as_ref()
            .is_some_and(|l| l.contains(name))
    }

    /// Declares `name` in *this* frame as a *deletable* binding (a sloppy `eval`'s
    /// `var`/function declaration in a non-global variable environment).
    pub fn declare_deletable(&self, name: &str, value: NanBox) {
        let mut data = self.0.borrow_mut();
        data.bind(name, value);
        data.deletable
            .get_or_insert_with(alloc::collections::BTreeSet::new)
            .insert(String::from(name));
    }

    /// Whether `name` is bound in *this* frame as a deletable binding.
    #[must_use]
    pub fn is_local_deletable(&self, name: &str) -> bool {
        self.0
            .borrow()
            .deletable
            .as_ref()
            .is_some_and(|d| d.contains(name))
    }

    /// Removes `name` from *this* frame (its value and all binding-kind marks).
    /// Returns whether a binding was present. Used to implement `delete name` for
    /// a deletable binding.
    pub fn delete_local(&self, name: &str) -> bool {
        let mut data = self.0.borrow_mut();
        if data.epoch_tracked() {
            bump_global_binding_epoch();
        }
        let removed = match data.names.remove(name) {
            Some(i) => {
                // Clear the slot (it must hold no handle) and retire every cache
                // that addresses this frame before the slot can be reused.
                let logged = data.slots[i as usize].logged;
                data.slots[i as usize] = Binding {
                    value: NanBox::undefined(),
                    flags: 0,
                    logged,
                };
                data.free.push(i);
                data.generation = 0;
                true
            }
            None => false,
        };
        if let Some(d) = data.deletable.as_mut() {
            d.remove(name);
        }
        removed
    }

    /// The `with` object introduced *at this frame* (`None` unless this is the
    /// child scope of a `with` statement).
    #[must_use]
    pub fn with_obj(&self) -> Option<NanBox> {
        self.0.borrow().with_obj
    }

    /// Records this frame as a module's top-level scope carrying `imports` (its
    /// import-alias table). Set once, at link time.
    #[allow(clippy::type_complexity)]
    pub fn set_module_imports(&self, imports: Rc<BTreeMap<String, (Scope, String)>>) {
        // (Its bindings' changes are tracked from now on.)
        bump_global_binding_epoch();
        self.0.borrow_mut().module_imports = Some(imports);
    }

    /// The import-alias table of the nearest enclosing module scope (this frame or
    /// an ancestor), or `None` if this scope chain is not inside a module — used to
    /// restore `module_imports` when a module function runs (so a named import read
    /// inside it resolves even when it is called from another module).
    #[must_use]
    #[allow(clippy::type_complexity)]
    pub fn module_imports(&self) -> Option<Rc<BTreeMap<String, (Scope, String)>>> {
        let data = self.0.borrow();
        if let Some(mi) = &data.module_imports {
            return Some(mi.clone());
        }
        let parent = data.parent.clone();
        drop(data);
        parent.and_then(|p| p.module_imports())
    }

    /// Records this frame as a module's top-level scope carrying `meta` (its
    /// `import.meta` object). Set once, at link time.
    pub fn set_module_meta(&self, meta: NanBox) {
        self.0.borrow_mut().module_meta = Some(meta);
    }

    /// The `import.meta` object of the nearest enclosing module scope (this frame
    /// or an ancestor), or `None` outside module code — used to restore
    /// `import.meta` when a module function runs, so a function defined in one
    /// module and called from another still sees *its own* module's meta object.
    #[must_use]
    pub fn module_meta(&self) -> Option<NanBox> {
        let data = self.0.borrow();
        if let Some(m) = data.module_meta {
            return Some(m);
        }
        let parent = data.parent.clone();
        drop(data);
        parent.and_then(|p| p.module_meta())
    }

    /// Declares (or redeclares) `name` in *this* scope.
    pub fn declare(&self, name: &str, value: NanBox) {
        self.0.borrow_mut().bind(name, value);
    }

    /// Declares `name` as a `const` binding in *this* scope (reassignment fails).
    pub fn declare_const(&self, name: &str, value: NanBox) {
        self.0.borrow_mut().bind(name, value).flags |= B_CONST;
    }

    /// Marks an already-declared binding of `name` in *this* scope immutable —
    /// for the names a `const` *destructuring* pattern introduces, which are
    /// bound by the generic pattern walker and only then known to be `const`.
    pub fn mark_const(&self, name: &str) {
        let mut data = self.0.borrow_mut();
        if data.epoch_tracked() {
            bump_global_binding_epoch();
        }
        if let Some(b) = data.slot_of_mut(name) {
            b.flags |= B_CONST;
        }
    }

    /// Whether the nearest binding of `name` was declared `const`.
    #[must_use]
    pub fn is_const(&self, name: &str) -> bool {
        let data = self.0.borrow();
        if let Some(b) = data.slot_of(name) {
            return b.flags & B_CONST != 0;
        }
        data.parent.as_ref().is_some_and(|p| p.is_const(name))
    }

    /// Declares `name` as a *soft* immutable binding in *this* scope — a named
    /// function expression's own name (strict reassignment throws, sloppy is a
    /// no-op).
    pub fn declare_soft_const(&self, name: &str, value: NanBox) {
        self.0.borrow_mut().bind(name, value).flags |= B_SOFT_CONST;
    }

    /// Whether the nearest binding of `name` is a soft immutable binding.
    #[must_use]
    pub fn is_soft_const(&self, name: &str) -> bool {
        let data = self.0.borrow();
        if let Some(b) = data.slot_of(name) {
            return b.flags & B_SOFT_CONST != 0;
        }
        data.parent.as_ref().is_some_and(|p| p.is_soft_const(name))
    }

    /// Marks (or clears) *this* frame's binding of `name` as backed by a
    /// non-writable global-object property (see `B_READONLY`): a write to it
    /// fails like a `[[Set]]` of that property. No binding, no change.
    pub fn set_readonly_var(&self, name: &str, on: bool) {
        let mut data = self.0.borrow_mut();
        let root = data.parent.is_none();
        if let Some(b) = data.slot_of_mut(name) {
            let flags = if on {
                b.flags | B_READONLY
            } else {
                b.flags & !B_READONLY
            };
            if flags != b.flags {
                b.flags = flags;
                if root {
                    // Compiled code holds validated "plain binding" addresses
                    // under the epoch.
                    bump_global_binding_epoch();
                }
            }
        }
    }

    /// Whether the nearest binding of `name` is backed by a non-writable
    /// global-object property (see [`set_readonly_var`](Self::set_readonly_var)).
    #[must_use]
    pub fn is_readonly_var(&self, name: &str) -> bool {
        let data = self.0.borrow();
        if let Some(b) = data.slot_of(name) {
            return b.flags & B_READONLY != 0;
        }
        data.parent
            .as_ref()
            .is_some_and(|p| p.is_readonly_var(name))
    }

    /// Whether `name` is bound in *this* scope (not the enclosing chain).
    #[must_use]
    pub fn has_local(&self, name: &str) -> bool {
        self.0.borrow().names.contains_key(name)
    }

    /// The scope frame that currently binds `name` (the innermost one whose own
    /// bindings include it), walking outward. `None` if no lexical frame binds it
    /// (e.g. it lives only as a global-object property). Used to capture a
    /// declarative reference *before* a side-effecting RHS, so a binding created
    /// mid-RHS (by direct `eval`) cannot hijack the write target.
    #[must_use]
    pub fn owner_frame(&self, name: &str) -> Option<Scope> {
        if self.has_local(name) {
            return Some(self.clone());
        }
        self.parent().and_then(|p| p.owner_frame(name))
    }

    /// Whether `name`, looked up from this scope, reaches the enclosing module's
    /// import binding: no frame between here and the module environment binds it.
    /// (Below the module environment a local shadows the import; the import in
    /// turn shadows the global environment outside it.)
    #[must_use]
    pub fn reaches_module_import(&self, name: &str) -> bool {
        let data = self.0.borrow();
        if data.module_imports.is_some() {
            return true;
        }
        if data.slot_of(name).is_some() {
            return false;
        }
        data.parent
            .as_ref()
            .is_some_and(|p| p.reaches_module_import(name))
    }

    /// Looks up `name`, walking outward through enclosing scopes.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<NanBox> {
        let data = self.0.borrow();
        if let Some(b) = data.slot_of(name) {
            return Some(b.value);
        }
        data.parent.as_ref().and_then(|p| p.get(name))
    }

    /// Assigns to the nearest existing binding of `name`; returns `false` if it
    /// is not declared anywhere in the chain.
    pub fn set(&self, name: &str, value: NanBox) -> bool {
        let mut data = self.0.borrow_mut();
        if let Some(&i) = data.names.get(name) {
            if value.is_tdz() {
                // Back into the temporal dead zone: no longer readable.
                bump_global_binding_epoch();
            }
            data.slots[i as usize].value = value;
            data.note_write(i, value);
            return true;
        }
        match &data.parent {
            Some(p) => p.set(name, value),
            None => false,
        }
    }

    /// The value of `name` bound in *this* frame (not the enclosing chain),
    /// found through `cache` — the bytecode VM's global-read fast path.
    #[must_use]
    pub fn cached_get_local(&self, name: &str, cache: &SlotCache) -> Option<NanBox> {
        let mut data = self.0.borrow_mut();
        let i = data.cached_slot(name, cache)?;
        Some(data.slots[i as usize].value)
    }

    /// Assigns `value` to `name` in *this* frame through `cache` when it is a
    /// plain mutable binding: bound here, initialized (not in its temporal dead
    /// zone), and neither `const` nor soft-`const`. Returns `false`, changing
    /// nothing, for anything else (the caller takes the general path).
    pub fn cached_set_plain_local(&self, name: &str, cache: &SlotCache, value: NanBox) -> bool {
        let mut data = self.0.borrow_mut();
        let Some(i) = data.cached_slot(name, cache) else {
            return false;
        };
        let b = &mut data.slots[i as usize];
        if b.flags != 0 || b.value.is_tdz() {
            return false;
        }
        b.value = value;
        data.note_write(i, value);
        true
    }

    /// The address of the value of `name`'s binding in *this* frame, found
    /// through `cache`, when it is initialized (not in its temporal dead zone)
    /// and — with `plain` — neither `const` nor soft-`const`: exactly when
    /// [`cached_get_local`](Self::cached_get_local) would return the value (and,
    /// with `plain`, [`cached_set_plain_local`](Self::cached_set_plain_local)
    /// would assign it). For the JIT, which reads/writes the binding through the
    /// address only while no Rust code runs (nothing can then add or free a
    /// binding, moving or retiring the slot storage).
    #[must_use]
    pub fn jit_binding_ptr(
        &self,
        name: &str,
        cache: &SlotCache,
        plain: bool,
    ) -> Option<*mut NanBox> {
        let mut data = self.0.borrow_mut();
        let i = data.cached_slot(name, cache)?;
        let b = data.slots.get(i as usize)?;
        if b.value.is_tdz() || (plain && b.flags != 0) {
            return None;
        }
        // A write address (`plain`: the only kind compiled code stores
        // through) is listed for the minor collector under the epoch it is
        // valid in (see `WriteLog::jit`).
        if plain && let Some(log) = data.log.as_deref_mut() {
            log.jit.insert(i, global_binding_epoch());
        }
        let b = data.slots.get_mut(i as usize)?;
        Some(core::ptr::from_mut(&mut b.value))
    }

    /// Whether `name` is bound in *this* frame, through `cache`.
    #[must_use]
    pub fn cached_has_local(&self, name: &str, cache: &SlotCache) -> bool {
        self.0.borrow_mut().cached_slot(name, cache).is_some()
    }

    /// This frame's own `(name, value, is_const)` bindings (not the parent
    /// chain) — for snapshotting a closure's captured environment.
    #[must_use]
    pub fn local_bindings(&self) -> alloc::vec::Vec<(String, NanBox, bool)> {
        let data = self.0.borrow();
        data.names
            .iter()
            .map(|(k, &i)| {
                let b = data.slots[i as usize];
                (k.clone(), b.value, b.flags & B_CONST != 0)
            })
            .collect()
    }

    /// This scope's enclosing scope, if any.
    #[must_use]
    pub fn parent(&self) -> Option<Scope> {
        self.0.borrow().parent.clone()
    }

    /// Whether `self` and `other` are the *same* scope record (identity, not
    /// contents) — used to detect when execution is running directly in the
    /// global scope (so a `var`/`function` declaration there also publishes a
    /// property on the global object).
    #[must_use]
    pub fn ptr_eq(&self, other: &Scope) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// The scope record's identity, as an address ([`Scope::ptr_eq`]'s
    /// notion of sameness while the record lives).
    #[must_use]
    pub(crate) fn id(&self) -> usize {
        Rc::as_ptr(&self.0) as *const () as usize
    }

    /// The topmost (parentless) scope of this chain — a function's captured
    /// scope roots at its defining realm's global scope, so comparing this
    /// against each `$262.createRealm()` realm's global scope identifies the
    /// realm a closure belongs to (`GetFunctionRealm` for eval-created closures
    /// that are not otherwise tagged).
    #[must_use]
    pub fn root_scope(&self) -> Scope {
        let mut cur = self.clone();
        loop {
            let parent = cur.0.borrow().parent.clone();
            match parent {
                Some(p) => cur = p,
                None => return cur,
            }
        }
    }

    /// Visits every heap [`Handle`] reachable from this scope chain's bindings
    /// (for GC tracing of a closure's captured values).
    pub fn for_each_handle(&self, visit: &mut dyn FnMut(Handle)) {
        let data = self.0.borrow();
        for b in &data.slots {
            if let Some(raw) = b.value.as_handle() {
                visit(Handle::from_raw(raw));
            }
        }
        // A `with` object is rooted by the scope that introduced it.
        if let Some(obj) = &data.with_obj
            && let Some(raw) = obj.as_handle()
        {
            visit(Handle::from_raw(raw));
        }
        // A module scope roots its `import.meta` object.
        if let Some(meta) = &data.module_meta
            && let Some(raw) = meta.as_handle()
        {
            visit(Handle::from_raw(raw));
        }
        if let Some(p) = &data.parent {
            p.for_each_handle(visit);
        }
    }

    /// Rewrites every handle binding in this scope chain through `forward` — the
    /// mutating mirror of [`for_each_handle`](Scope::for_each_handle), for a
    /// moving collector. (A shared parent is visited once per referrer, which is
    /// idempotent: `forward` maps an already-forwarded handle to itself.)
    pub fn relocate_handles(&self, forward: &dyn Fn(Handle) -> Handle) {
        let mut data = self.0.borrow_mut();
        // (A compaction keeps ages: any relocated binding may hold a young
        // object.)
        if let Some(log) = data.log.as_deref_mut() {
            log.all = true;
        }
        for b in &mut data.slots {
            if let Some(raw) = b.value.as_handle() {
                b.value = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
            }
        }
        if let Some(obj) = &mut data.with_obj
            && let Some(raw) = obj.as_handle()
        {
            *obj = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
        }
        if let Some(meta) = &mut data.module_meta
            && let Some(raw) = meta.as_handle()
        {
            *meta = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
        }
        if let Some(p) = &data.parent {
            p.relocate_handles(forward);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declare_and_resolve_inner_first() {
        let root = Scope::root();
        root.declare("x", NanBox::number(1.0));
        root.declare("y", NanBox::number(2.0));
        let child = root.child();
        child.declare("x", NanBox::number(99.0)); // shadows

        assert_eq!(child.get("x").unwrap().as_number(), Some(99.0)); // inner
        assert_eq!(child.get("y").unwrap().as_number(), Some(2.0)); // from parent
        assert_eq!(root.get("x").unwrap().as_number(), Some(1.0)); // parent unaffected
        assert!(child.get("z").is_none());
    }

    #[test]
    fn set_targets_the_nearest_binding() {
        let root = Scope::root();
        root.declare("x", NanBox::number(1.0));
        let child = root.child();
        // No local `x`: assignment reaches the parent's binding.
        assert!(child.set("x", NanBox::number(5.0)));
        assert_eq!(root.get("x").unwrap().as_number(), Some(5.0));
        // A local shadow captures the assignment.
        child.declare("x", NanBox::number(10.0));
        assert!(child.set("x", NanBox::number(20.0)));
        assert_eq!(child.get("x").unwrap().as_number(), Some(20.0));
        assert_eq!(root.get("x").unwrap().as_number(), Some(5.0)); // parent unchanged
        // Assigning an undeclared name fails.
        assert!(!child.set("nope", NanBox::number(0.0)));
    }

    #[test]
    fn captured_scope_outlives_and_shares() {
        // A child keeps its parent alive and sees the parent's later mutations
        // (the closure-capture property).
        let captured = {
            let outer = Scope::root();
            outer.declare("count", NanBox::number(0.0));
            let inner = outer.child();
            outer.set("count", NanBox::number(7.0)); // mutate after capture
            inner // `outer` drops here, but `inner` holds an Rc to it
        };
        assert_eq!(captured.get("count").unwrap().as_number(), Some(7.0));
    }

    #[test]
    fn for_each_handle_visits_chain() {
        let root = Scope::root();
        root.declare("a", NanBox::handle(1));
        root.declare("n", NanBox::number(5.0)); // not a handle
        let child = root.child();
        child.declare("b", NanBox::handle(2));

        let mut seen = alloc::vec::Vec::new();
        child.for_each_handle(&mut |h| seen.push(h.to_raw()));
        seen.sort_unstable();
        assert_eq!(seen, alloc::vec![1, 2]);
    }

    #[test]
    fn slot_cache_tracks_bindings_and_deletion() {
        let s = Scope::root();
        s.declare("a", NanBox::number(1.0));
        s.declare_deletable("b", NanBox::number(2.0));
        let (ca, cb) = (SlotCache::default(), SlotCache::default());
        assert_eq!(s.cached_get_local("a", &ca).unwrap().as_number(), Some(1.0));
        assert_eq!(s.cached_get_local("b", &cb).unwrap().as_number(), Some(2.0));
        assert!(s.cached_set_plain_local("a", &ca, NanBox::number(5.0)));
        assert_eq!(s.get("a").unwrap().as_number(), Some(5.0));
        // Deleting `b` frees its slot; a new binding reusing it must not be read
        // through `b`'s stale cache.
        assert!(s.delete_local("b"));
        s.declare("c", NanBox::number(3.0));
        assert!(s.cached_get_local("b", &cb).is_none());
        assert_eq!(s.cached_get_local("a", &ca).unwrap().as_number(), Some(5.0));
        // Immutable and uninitialized bindings refuse the plain write.
        s.declare_const("k", NanBox::number(7.0));
        s.declare_soft_const("f", NanBox::number(8.0));
        s.declare("t", NanBox::tdz());
        for n in ["k", "f", "t"] {
            assert!(!s.cached_set_plain_local(n, &SlotCache::default(), NanBox::number(0.0)));
        }
        assert!(s.is_const("k") && s.is_soft_const("f"));
        // Redeclaring keeps the binding's kind (as the former name sets did).
        s.declare("k", NanBox::number(9.0));
        assert!(s.is_const("k"));
    }

    /// A write address handed to compiled code stays listed across a
    /// collection that runs while the epoch's realm part is another realm's
    /// (a call into a `ShadowRealm`, or another thread's interpreter switching
    /// realms): switching back makes the address valid again without
    /// revalidation, and compiled code then stores through it unlogged. Only
    /// a counted change retires it.
    #[test]
    fn a_jit_write_address_outlives_a_realm_switch_not_a_change() {
        const ONE: u64 = 1 << crate::object::SwitchEpoch::SLOT_BITS;
        if !write_log_enabled() {
            return;
        }
        let s = Scope::root();
        s.declare("t", NanBox::number(0.0));
        let cache = SlotCache::default();
        assert!(s.jit_binding_ptr("t", &cache, true).is_some());
        let listed = || {
            let data = s.0.borrow();
            let log = data.log.as_deref().expect("a root scope's write log");
            log.jit.values().copied().collect::<Vec<u64>>()
        };
        let [stamp] = listed()[..] else {
            panic!("the write address is listed once");
        };
        // The same count, another realm part: collected while elsewhere.
        let elsewhere = (stamp | crate::object::SwitchEpoch::SLOT_MASK) ^ 1;
        assert_ne!(elsewhere, stamp);
        s.gc_log_reset_at(elsewhere);
        assert_eq!(listed(), [stamp], "dropped while its epoch can return");
        s.gc_log_reset_at(stamp);
        assert_eq!(listed(), [stamp]);
        // A change since: never current again.
        s.gc_log_reset_at(stamp + ONE);
        assert!(listed().is_empty(), "kept past a change");
    }
}
