//! Handle scopes for host code (`ROADMAP.md` §4.0): the Rust counterpart of
//! N-API's `napi_handle_scope`, which lets the collector run **inside** a host
//! function that calls back into JS.
//!
//! A host closure registered with [`Interp::register_fn`] receives and builds
//! bare [`NanBox`] values. The collector cannot see them, so nothing collects
//! while such a closure is on the stack (see "Host functions" in `gc`) — a host
//! function that loops calling a JS allocator grows the heap until it returns.
//!
//! A **scoped** host function ([`Interp::register_scoped_fn`] and friends)
//! never holds a bare value. Everything it receives (`this`, the arguments) or
//! obtains (a new object, a property read, a call's result, a thrown value)
//! is a [`Local`]: an index into the realm's **handle stack**
//! (`HostRoots::handles`), which is a root of every collection and is
//! forwarded by the compacting collector, so a `Local` keeps naming its value
//! wherever the value lives. Immediates (numbers, booleans, `undefined`,
//! `null`) are kept in the `Local` itself and cost no slot. The closure works
//! through a [`HostScope`], whose methods take and return `Local`s; slots are
//! released when the scope closes — the host call's own when it returns, or a
//! nested one ([`HostScope::scope`]) a loop opens per iteration so its
//! garbage does not pile up in the stack.
//!
//! Because the closure's frame holds nothing the collector cannot see, a
//! scoped host function's [`call`](HostScope::call) /
//! [`construct`](HostScope::construct) of a VM function may collect, exactly
//! as a built-in's callback under an active root scope does
//! (`crate::realm::host_roots`): when the host function was called straight
//! from a VM frame that published its registers (or from a built-in relaying
//! to it), its call opens an active scope over its crossing, and its calls
//! arm the nested VM entry. Everything else it does that runs user code (a
//! getter behind [`get`](HostScope::get), a `valueOf` behind
//! [`to_number`](HostScope::to_number), ...) stays uncollectable, as before.
//!
//! A `Local<'s>` is branded with its scope's lifetime: the closures take
//! scopes for *every* `'s` (`for<'s>`), so a local cannot leave the scope that
//! made it — not in the closure's captured state, not in a nested scope's
//! result (use [`scope_escape`](HostScope::scope_escape) to carry one out).
//! Methods accept locals of enclosing scopes too, which stay valid while an
//! inner scope runs.

use super::{Ctx, ExecError, Interp};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use alloc::string::String;
use alloc::vec::Vec;
use core::marker::PhantomData;

/// The longest argument list a host call passes without allocating (its
/// locals, and their values, are gathered on the stack).
const SHORT_ARGS: usize = 8;

/// The invariant lifetime brand of a scope and its locals.
type Brand<'s> = PhantomData<fn(&'s ()) -> &'s ()>;

/// A JS value held by host code through a [`HostScope`] (see the module
/// docs): valid until the scope `'s` closes, and kept alive — and up to date —
/// across any collection meanwhile. `Copy`; compare two with
/// [`HostScope::strict_equals`] (two locals of one object need not be equal
/// as Rust values).
#[derive(Clone, Copy)]
pub struct Local<'s> {
    repr: Repr,
    _brand: Brand<'s>,
}

#[derive(Clone, Copy, Debug)]
enum Repr {
    /// A value that is not a heap reference (number, boolean, `undefined`,
    /// `null`): nothing to root.
    Imm(NanBox),
    /// A heap reference, at this index of the handle stack.
    Slot(u32),
}

impl core::fmt::Debug for Local<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.repr {
            Repr::Imm(v) => write!(f, "Local({:?})", v.unpack()),
            Repr::Slot(i) => write!(f, "Local(#{i})"),
        }
    }
}

impl<'s> Local<'s> {
    const fn imm(v: NanBox) -> Self {
        Local {
            repr: Repr::Imm(v),
            _brand: PhantomData,
        }
    }

    /// The Number this local holds, if it is one.
    #[must_use]
    pub fn as_number(self) -> Option<f64> {
        match self.repr {
            Repr::Imm(v) => v.as_number(),
            Repr::Slot(_) => None,
        }
    }

    /// The Boolean this local holds, if it is one.
    #[must_use]
    pub fn as_boolean(self) -> Option<bool> {
        match self.repr {
            Repr::Imm(v) => v.as_boolean(),
            Repr::Slot(_) => None,
        }
    }

    /// Whether this local is `undefined`.
    #[must_use]
    pub fn is_undefined(self) -> bool {
        matches!(self.repr, Repr::Imm(v) if v.is_undefined())
    }

    /// Whether this local is `null`.
    #[must_use]
    pub fn is_null(self) -> bool {
        matches!(self.repr, Repr::Imm(v) if v.is_null())
    }
}

/// A scoped host function's view of the engine (see the module docs): the
/// [`Ctx`] surface over [`Local`]s.
///
/// ```
/// use kataan::Interp;
/// let mut interp = Interp::new();
/// // `sumOf(f, n)`: f(0) + ... + f(n - 1), collecting inside `f` as needed.
/// interp.register_global_scoped_fn("sumOf", 2, |s, _this, args| {
///     let (f, n) = (args[0], s.to_number(args[1])? as u32);
///     let mut sum = 0.0;
///     for i in 0..n {
///         // (A throw from `f` comes back as `Err` and is rethrown.)
///         let r = s.scope_escape(|s| {
///             let (undef, i) = (s.undefined(), s.number(f64::from(i)));
///             s.call(f, undef, &[i])
///         })?;
///         sum += s.to_number(r)?;
///     }
///     Ok(s.number(sum))
/// });
/// let program = kataan::parser::Parser::parse_program(
///     "sumOf(function (i) { return [i, { i }][1].i; }, 1000)",
/// )
/// .unwrap();
/// let v = interp.run(&program).unwrap();
/// assert_eq!(v.as_number(), Some(499_500.0));
/// ```
///
/// A local cannot outlive its scope — not in state that outlives the
/// closure:
///
/// ```compile_fail
/// use kataan::{Interp, Local};
/// let mut interp = Interp::new();
/// let mut leaked: Option<Local<'static>> = None;
/// interp.with_scope(|s| leaked = Some(s.new_object()));
/// ```
///
/// nor as a nested scope's result (that is what `scope_escape` is for):
///
/// ```compile_fail
/// use kataan::Interp;
/// let mut interp = Interp::new();
/// interp.with_scope(|s| {
///     let inner = s.scope(|t| t.new_object());
///     s.is_object(inner)
/// });
/// ```
pub struct HostScope<'s> {
    interp: &'s mut Interp,
    /// The handle stack's length when the scope opened: its locals are the
    /// slots from here on.
    base: usize,
    _brand: Brand<'s>,
}

/// The boxed closure of a scoped host function.
pub(crate) type ScopedCallback = alloc::boxed::Box<
    dyn for<'s> FnMut(&mut HostScope<'s>, Local<'s>, &[Local<'s>]) -> Result<Local<'s>, Local<'s>>,
>;

impl<'s> HostScope<'s> {
    /// Opens a scope over `interp` at the handle stack's current top.
    pub(crate) fn open(interp: &'s mut Interp) -> Self {
        let base = interp.realm.host_roots.handles.len();
        HostScope {
            interp,
            base,
            _brand: PhantomData,
        }
    }

    /// Releases this scope's slots (its locals must not be used afterwards,
    /// which their brand ensures for code outside the engine).
    pub(crate) fn close(self) {
        self.interp.realm.host_roots.handles.truncate(self.base);
    }

    /// Roots `v` in this scope.
    pub(crate) fn local(&mut self, v: NanBox) -> Local<'s> {
        if v.as_handle().is_none() {
            return Local::imm(v);
        }
        let handles = &mut self.interp.realm.host_roots.handles;
        let i = u32::try_from(handles.len()).expect("handle stack overflow");
        handles.push(v);
        Local {
            repr: Repr::Slot(i),
            _brand: PhantomData,
        }
    }

    /// The value `l` names now.
    ///
    /// # Panics
    /// If `l`'s scope has closed (only engine-internal code can get there).
    pub(crate) fn value(&self, l: Local<'_>) -> NanBox {
        match l.repr {
            Repr::Imm(v) => v,
            Repr::Slot(i) => *self
                .interp
                .realm
                .host_roots
                .handles
                .get(i as usize)
                .expect("a Local used after its handle scope closed"),
        }
    }

    fn values(&self, ls: &[Local<'_>]) -> Vec<NanBox> {
        ls.iter().map(|&l| self.value(l)).collect()
    }

    /// Runs `f` over the current values of `ls` — gathered on the stack for
    /// a short list (a host call's arguments), so no vector is allocated.
    fn with_values<R>(&mut self, ls: &[Local<'_>], f: impl FnOnce(&mut Self, &[NanBox]) -> R) -> R {
        if ls.len() <= SHORT_ARGS {
            let mut buf = [NanBox::undefined(); SHORT_ARGS];
            for (v, &l) in buf.iter_mut().zip(ls) {
                *v = self.value(l);
            }
            return f(self, &buf[..ls.len()]);
        }
        let vals = self.values(ls);
        f(self, &vals)
    }

    fn result(&mut self, r: Result<NanBox, NanBox>) -> Result<Local<'s>, Local<'s>> {
        match r {
            Ok(v) => Ok(self.local(v)),
            Err(e) => Err(self.local(e)),
        }
    }

    fn exec_result(&mut self, r: Result<NanBox, ExecError>) -> Result<Local<'s>, Local<'s>> {
        let r = r.map_err(|e| self.interp.exec_error_value(e));
        self.result(r)
    }

    fn cx(&mut self) -> Ctx<'_> {
        Ctx {
            interp: &mut *self.interp,
        }
    }

    /// `l` — a local of this scope or of an enclosing one — branded as this
    /// scope's, for a slice that mixes it with this scope's own locals
    /// (`&[s.adopt(outer), inner]`). No slot is taken: an enclosing scope's
    /// local stays valid for as long as this one is open.
    #[must_use]
    pub fn adopt(&self, l: Local<'_>) -> Local<'s> {
        Local {
            repr: l.repr,
            _brand: PhantomData,
        }
    }

    /// How many slots this scope holds (its locals that name heap values).
    #[must_use]
    pub fn slots(&self) -> usize {
        self.interp.realm.host_roots.handles.len() - self.base
    }

    /// Live heap objects now (for tests that watch collection happen).
    #[cfg(test)]
    pub(crate) fn live_objects(&self) -> usize {
        self.interp.realm.object_count()
    }

    /// How many collections have run (a test probe).
    #[cfg(test)]
    pub(crate) fn interp_cycles(&self) -> u32 {
        self.interp.realm.gc_cycle_count()
    }

    /// Runs `f` in a nested scope, whose locals are released when it returns
    /// (a loop body opens one per iteration so its temporaries do not pile
    /// up). `f`'s result cannot carry the nested scope's locals out; see
    /// [`scope_escape`](Self::scope_escape).
    pub fn scope<R>(&mut self, f: impl for<'t> FnOnce(&mut HostScope<'t>) -> R) -> R {
        let mut inner = HostScope::open(&mut *self.interp);
        let r = f(&mut inner);
        inner.close();
        r
    }

    /// [`scope`](Self::scope) whose result — a value or a thrown value — is
    /// carried out into this scope (N-API's escapable scope).
    pub fn scope_escape(
        &mut self,
        f: impl for<'t> FnOnce(&mut HostScope<'t>) -> Result<Local<'t>, Local<'t>>,
    ) -> Result<Local<'s>, Local<'s>> {
        let mut inner = HostScope::open(&mut *self.interp);
        let r = f(&mut inner);
        let r = match r {
            Ok(l) => Ok(inner.value(l)),
            Err(l) => Err(inner.value(l)),
        };
        inner.close();
        self.result(r)
    }

    /// Runs `f` with a plain [`Ctx`] (for the parts of the host API that
    /// have no scoped form), passing it the current values of `args` and
    /// rooting the value (or thrown value) it returns here. Nothing collects
    /// while `f` runs, so the bare values it handles stay valid; none may be
    /// kept past it.
    pub fn with_ctx(
        &mut self,
        args: &[Local<'_>],
        f: impl FnOnce(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>,
    ) -> Result<Local<'s>, Local<'s>> {
        let vals = self.values(args);
        let hr = &mut self.interp.realm.host_roots;
        // (No active scope: what `f` re-enters cannot be armed, nor a script
        // it runs collect.)
        let prev = core::mem::take(&mut hr.scope);
        let prev_run = core::mem::take(&mut self.interp.run_gc);
        let r = f(&mut self.cx(), &vals);
        self.interp.run_gc = prev_run;
        self.interp.realm.host_roots.scope = prev;
        self.result(r)
    }

    /// `undefined`.
    #[must_use]
    pub fn undefined(&self) -> Local<'s> {
        Local::imm(NanBox::undefined())
    }

    /// `null`.
    #[must_use]
    pub fn null(&self) -> Local<'s> {
        Local::imm(NanBox::null())
    }

    /// A Number.
    #[must_use]
    pub fn number(&self, n: f64) -> Local<'s> {
        Local::imm(NanBox::number(n))
    }

    /// A Boolean.
    #[must_use]
    pub fn boolean(&self, b: bool) -> Local<'s> {
        Local::imm(NanBox::boolean(b))
    }

    /// A String.
    pub fn string(&mut self, s: &str) -> Local<'s> {
        let v = self.interp.new_str(s);
        self.local(v)
    }

    /// A fresh empty ordinary object.
    pub fn new_object(&mut self) -> Local<'s> {
        let v = self.cx().new_object();
        self.local(v)
    }

    /// A fresh dense array of `elements`.
    pub fn new_array(&mut self, elements: &[Local<'_>]) -> Local<'s> {
        let vals = self.values(elements);
        let v = self.cx().new_array(vals);
        self.local(v)
    }

    /// The global object.
    pub fn global(&mut self) -> Local<'s> {
        let v = self.interp.global_this;
        self.local(v)
    }

    /// `obj[key]` (ordinary `[[Get]]`; see [`Ctx::get`]).
    ///
    /// # Errors
    /// The thrown value, if a getter or proxy trap throws.
    pub fn get(&mut self, obj: Local<'_>, key: &str) -> Result<Local<'s>, Local<'s>> {
        let o = self.value(obj);
        let r = self.cx().get(o, key);
        self.result(r)
    }

    /// Writes an own data property (see [`Ctx::set`]).
    pub fn set(&mut self, obj: Local<'_>, key: &str, value: Local<'_>) {
        let (o, v) = (self.value(obj), self.value(value));
        self.cx().set(o, key, v);
    }

    /// Full `[[Set]]` (see [`Ctx::set_property`]).
    ///
    /// # Errors
    /// The thrown value, if a setter or proxy trap throws.
    pub fn set_property(
        &mut self,
        obj: Local<'_>,
        key: &str,
        value: Local<'_>,
    ) -> Result<(), Local<'s>> {
        let (o, v) = (self.value(obj), self.value(value));
        match self.cx().set_property(o, key, v) {
            Ok(()) => Ok(()),
            Err(e) => Err(self.local(e)),
        }
    }

    /// `HasProperty(obj, key)` (see [`Ctx::has`]).
    pub fn has(&mut self, obj: Local<'_>, key: &str) -> bool {
        let o = self.value(obj);
        self.cx().has(o, key)
    }

    /// Whether `obj` has an own property `key`.
    #[must_use]
    pub fn has_own(&self, obj: Local<'_>, key: &str) -> bool {
        let o = self.value(obj);
        o.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.interp.realm.has_own(h, key))
    }

    /// `delete obj[key]` (see [`Ctx::delete`]).
    pub fn delete(&mut self, obj: Local<'_>, key: &str) -> bool {
        let o = self.value(obj);
        self.cx().delete(o, key)
    }

    /// The own string-keyed property names of `obj` (see [`Ctx::own_keys`]).
    #[must_use]
    pub fn own_keys(&self, obj: Local<'_>) -> Vec<String> {
        let o = self.value(obj);
        o.as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.interp.realm.own_property_names(h))
            .unwrap_or_default()
    }

    /// Whether `v` is an Array.
    #[must_use]
    pub fn is_array(&self, v: Local<'_>) -> bool {
        self.value(v)
            .as_handle()
            .is_some_and(|h| self.interp.realm.is_array(Handle::from_raw(h)))
    }

    /// The `length` of the Array `arr` (`None`: not an Array).
    #[must_use]
    pub fn array_len(&self, arr: Local<'_>) -> Option<usize> {
        self.value(arr)
            .as_handle()
            .and_then(|h| self.interp.realm.array_length(Handle::from_raw(h)))
    }

    /// Element `i` of the Array `arr` (see [`Ctx::array_get`]).
    pub fn array_get(&mut self, arr: Local<'_>, i: usize) -> Local<'s> {
        let a = self.value(arr);
        let v = self.cx().array_get(a, i);
        self.local(v)
    }

    /// Sets element `i` of the Array `arr` (see [`Ctx::array_set`]).
    pub fn array_set(&mut self, arr: Local<'_>, i: usize, value: Local<'_>) -> bool {
        let (a, v) = (self.value(arr), self.value(value));
        self.cx().array_set(a, i, v)
    }

    /// A `TypeError` with `message` (return it as `Err` to throw it).
    pub fn type_error(&mut self, message: &str) -> Local<'s> {
        let v = self.cx().type_error(message);
        self.local(v)
    }

    /// A `RangeError` with `message`.
    pub fn range_error(&mut self, message: &str) -> Local<'s> {
        let v = self.cx().range_error(message);
        self.local(v)
    }

    /// A plain `Error` with `message`.
    pub fn error(&mut self, message: &str) -> Local<'s> {
        let v = self.cx().error(message);
        self.local(v)
    }

    /// `ToNumber(v)`.
    ///
    /// # Errors
    /// The thrown value, if the coercion throws.
    pub fn to_number(&mut self, v: Local<'_>) -> Result<f64, Local<'s>> {
        if let Some(n) = v.as_number() {
            return Ok(n);
        }
        let v = self.value(v);
        match self.cx().to_number(v) {
            Ok(n) => Ok(n),
            Err(e) => Err(self.local(e)),
        }
    }

    /// `ToString(v)`.
    ///
    /// # Errors
    /// The thrown value, if the coercion throws.
    pub fn to_string(&mut self, v: Local<'_>) -> Result<String, Local<'s>> {
        let v = self.value(v);
        match self.cx().to_string(v) {
            Ok(s) => Ok(s),
            Err(e) => Err(self.local(e)),
        }
    }

    /// `ToBoolean(v)`.
    #[must_use]
    pub fn to_boolean(&self, v: Local<'_>) -> bool {
        self.interp.realm.truthy(self.value(v))
    }

    /// `typeof v`.
    #[must_use]
    pub fn type_of(&self, v: Local<'_>) -> &'static str {
        self.interp.realm.type_of_value(self.value(v))
    }

    /// Whether `v` is callable.
    #[must_use]
    pub fn is_callable(&self, v: Local<'_>) -> bool {
        self.interp.is_callable_value(self.value(v))
    }

    /// Whether `v` is a constructor.
    #[must_use]
    pub fn is_constructor(&self, v: Local<'_>) -> bool {
        self.interp.is_constructor_value(self.value(v))
    }

    /// Whether `v` is an object.
    #[must_use]
    pub fn is_object(&self, v: Local<'_>) -> bool {
        self.interp.is_object_value(self.value(v))
    }

    /// Whether `v` is a promise.
    #[must_use]
    pub fn is_promise(&self, v: Local<'_>) -> bool {
        self.value(v)
            .as_handle()
            .is_some_and(|h| self.interp.realm.is_promise(Handle::from_raw(h)))
    }

    /// `a === b`.
    #[must_use]
    pub fn strict_equals(&self, a: Local<'_>, b: Local<'_>) -> bool {
        self.interp
            .realm
            .strict_equals(self.value(a), self.value(b))
    }

    /// `Call(callee, this, args)`, re-entering the engine. A VM function
    /// called this way may collect (see the module docs); every local stays
    /// valid across it.
    ///
    /// # Errors
    /// The thrown value, if `callee` is not callable or the call throws.
    pub fn call(
        &mut self,
        callee: Local<'_>,
        this: Local<'_>,
        args: &[Local<'_>],
    ) -> Result<Local<'s>, Local<'s>> {
        let (f, t) = (self.value(callee), self.value(this));
        let a = self.values(args);
        let r = self.interp.scope_call(f, t, &a);
        self.exec_result(r)
    }

    /// Runs `program` as a script ([`Interp::run`]: its global declarations
    /// join the global environment, its completion value is returned) from
    /// inside this scoped call. When the call qualifies (see
    /// [`call`](Self::call)), the script's own loops may collect garbage, as
    /// `call`'s callee may: everything below is rooted (the locals of this
    /// and every enclosing scope included). A script run from inside a call
    /// leaves pending promise jobs and timers queued for the event loop that
    /// runs them. As with [`Interp::run`], the program must outlive the
    /// functions it defines.
    ///
    /// # Errors
    /// What the script throws (an early error included).
    pub fn run_script(&mut self, program: &crate::ast::Program) -> Result<Local<'s>, Local<'s>> {
        let r = self.interp.run_rooted(program, &[]);
        self.exec_result(r)
    }

    /// `Construct(callee, args)` (`new callee(...args)`). A VM constructor
    /// may collect, as [`call`](Self::call)'s callee may.
    ///
    /// # Errors
    /// A `TypeError` if `callee` is not a constructor, or the thrown value.
    pub fn construct(
        &mut self,
        callee: Local<'_>,
        args: &[Local<'_>],
    ) -> Result<Local<'s>, Local<'s>> {
        let f = self.value(callee);
        let a = self.values(args);
        let r = self.interp.scope_construct(f, &a);
        self.exec_result(r)
    }

    /// `Promise.resolve(value)`.
    pub fn resolved_promise(&mut self, value: Local<'_>) -> Local<'s> {
        let v = self.value(value);
        let p = self.cx().resolved_promise(v);
        self.local(p)
    }

    /// `Promise.reject(reason)`.
    pub fn rejected_promise(&mut self, reason: Local<'_>) -> Local<'s> {
        let v = self.value(reason);
        let p = self.cx().rejected_promise(v);
        self.local(p)
    }

    /// A deferred promise and its settlement token (see [`Ctx::deferred`]).
    ///
    /// # Errors
    /// A failure building the promise capability.
    pub fn deferred(&mut self) -> Result<(Local<'s>, u32), Local<'s>> {
        match self.cx().deferred() {
            Ok((p, token)) => Ok((self.local(p), token)),
            Err(e) => Err(self.local(e)),
        }
    }

    /// Pins `value` as a persistent handle (see [`Ctx::persist`]).
    pub fn persist(&mut self, value: Local<'_>) -> u32 {
        let v = self.value(value);
        self.interp.realm.persist(v)
    }

    /// The value of the persistent handle `idx` (`undefined` if released).
    pub fn persistent(&mut self, idx: u32) -> Local<'s> {
        let v = self
            .interp
            .realm
            .persistent(idx)
            .unwrap_or(NanBox::undefined());
        self.local(v)
    }

    /// Releases the persistent handle `idx`.
    pub fn release_persistent(&mut self, idx: u32) {
        self.interp.realm.release_persistent(idx);
    }

    /// Attaches native state to `obj` (see [`Ctx::set_native_state`]).
    pub fn set_native_state<T: core::any::Any>(&mut self, obj: Local<'_>, state: T) {
        let o = self.value(obj);
        self.cx().set_native_state(o, state);
    }

    /// The native state attached to `obj`, as a `T`.
    #[must_use]
    pub fn native_state<T: core::any::Any>(&self, obj: Local<'_>) -> Option<&T> {
        self.value(obj)
            .as_handle()
            .and_then(|h| self.interp.realm.native_state::<T>(Handle::from_raw(h)))
    }

    /// A fresh `ArrayBuffer` holding `bytes` (a `Vec<u8>` is moved in, not
    /// copied; see [`Ctx::new_array_buffer`]).
    pub fn new_array_buffer(&mut self, bytes: impl Into<Vec<u8>>) -> Local<'s> {
        let v = self.cx().new_array_buffer(bytes);
        self.local(v)
    }

    /// A fresh `Uint8Array` holding `bytes` (see [`Ctx::new_uint8_array`]).
    pub fn new_uint8_array(&mut self, bytes: impl Into<Vec<u8>>) -> Local<'s> {
        let v = self.cx().new_uint8_array(bytes);
        self.local(v)
    }

    /// Which kind of `BufferSource` `v` is (see [`Ctx::buffer_kind`]).
    #[must_use]
    pub fn buffer_kind(&self, v: Local<'_>) -> Option<super::BufferKind> {
        self.interp.byte_window(self.value(v)).map(|w| w.kind)
    }

    /// How many bytes `v` exposes (see [`Ctx::byte_length`]).
    #[must_use]
    pub fn byte_length(&self, v: Local<'_>) -> Option<usize> {
        self.interp.byte_window(self.value(v)).map(|w| w.len)
    }

    /// Runs `f` over the bytes `v` exposes (see [`Ctx::with_bytes`]). The
    /// scope is borrowed while `f` runs, so nothing can collect or run JS —
    /// the slice never spans a safepoint.
    pub fn with_bytes<R>(&mut self, v: Local<'_>, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let v = self.value(v);
        self.cx().with_bytes(v, f)
    }

    /// Runs `f` over the bytes `v` exposes, mutably (see
    /// [`Ctx::with_bytes_mut`]).
    pub fn with_bytes_mut<R>(&mut self, v: Local<'_>, f: impl FnOnce(&mut [u8]) -> R) -> Option<R> {
        let v = self.value(v);
        self.cx().with_bytes_mut(v, f)
    }

    /// A copy of the bytes `v` exposes (see [`Ctx::copy_bytes`]).
    pub fn copy_bytes(&mut self, v: Local<'_>) -> Option<Vec<u8>> {
        let v = self.value(v);
        self.cx().copy_bytes(v)
    }

    /// Appends `text` to the captured program output.
    pub fn write_output(&mut self, text: &str) {
        self.interp.output.push_str(text);
    }

    /// Registers a scoped host function (see
    /// [`Interp::register_scoped_fn`]).
    pub fn register_fn<F>(&mut self, name: &str, length: u32, f: F) -> Local<'s>
    where
        F: for<'t> FnMut(
                &mut HostScope<'t>,
                Local<'t>,
                &[Local<'t>],
            ) -> Result<Local<'t>, Local<'t>>
            + 'static,
    {
        let v = self.interp.register_scoped_fn(name, length, f);
        self.local(v)
    }

    /// Registers a scoped host constructor (see
    /// [`Interp::register_scoped_constructor`]).
    pub fn register_constructor<F>(&mut self, name: &str, length: u32, f: F) -> Local<'s>
    where
        F: for<'t> FnMut(
                &mut HostScope<'t>,
                Local<'t>,
                &[Local<'t>],
            ) -> Result<Local<'t>, Local<'t>>
            + 'static,
    {
        let v = self.interp.register_scoped_constructor(name, length, f);
        self.local(v)
    }
}

// (Used by the C ABI, the host runtime (`crate::host::nodelib`) and tests.)
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
impl Ctx<'_> {
    /// [`Ctx::call`] made the way a scoped host function's
    /// [`HostScope::call`] is: inside a host call running under an active
    /// scope, the safepoint and an armed re-entry, so the callee may collect
    /// (elsewhere exactly `Ctx::call`). For engine-internal hosts whose frame
    /// holds nothing but rooted values across it — the C ABI, whose values
    /// are all persistent slots.
    pub(crate) fn call_rooted(
        &mut self,
        callee: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, NanBox> {
        let r = self.interp.scope_call(callee, this, args);
        r.map_err(|e| self.interp.exec_error_value(e))
    }

    /// Registers a host function (a constructor when `constructor`) whose
    /// closure sees a [`Ctx`] and bare values, like [`Ctx::register_fn`], but
    /// runs as a **scoped** host call: when its call qualifies, the scope is
    /// active and its [`call_rooted`](Self::call_rooted) /
    /// [`construct_rooted`](Self::construct_rooted) may collect. The closure
    /// must therefore hold no bare heap value across those calls — only
    /// persistent slots (the C ABI's handle table) — and must not use
    /// `this` / `args` after the first of them.
    pub(crate) fn register_rooted_fn<F>(
        &mut self,
        name: &str,
        length: u32,
        constructor: bool,
        mut f: F,
    ) -> NanBox
    where
        F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> Result<NanBox, NanBox> + 'static,
    {
        // (Names the closure's higher-ranked signature, which a `let` alone
        // would not infer.)
        fn scoped<G>(g: G) -> G
        where
            G: for<'s> FnMut(
                &mut HostScope<'s>,
                Local<'s>,
                &[Local<'s>],
            ) -> Result<Local<'s>, Local<'s>>,
        {
            g
        }
        let scoped = scoped(move |s, this, args| {
            let this = s.value(this);
            let r = s.with_values(args, |s, args| f(&mut s.cx(), this, args));
            s.result(r)
        });
        if constructor {
            self.interp
                .register_scoped_constructor(name, length, scoped)
        } else {
            self.interp.register_scoped_fn(name, length, scoped)
        }
    }

    /// [`call_rooted`](Self::call_rooted)'s `Construct(callee, args)`.
    pub(crate) fn construct_rooted(
        &mut self,
        callee: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, NanBox> {
        let r = self.interp.scope_construct(callee, args);
        r.map_err(|e| self.interp.exec_error_value(e))
    }
}

impl Interp {
    /// A scoped host call's `Call(f, this, args)`: the safepoint, then the
    /// callback call an active scope arms (see the module docs). Whatever
    /// the caller holds across it must be rooted (a handle-stack or a
    /// persistent slot) — `f`, `this` and `args` included: the safepoint
    /// may collect before the call roots them.
    pub(crate) fn scope_call(
        &mut self,
        f: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        self.host_scope_safepoint();
        // (`call_cb` roots what it passes in the root stack when it needs
        // to; the caller's values are rooted already, so drop that afterwards.)
        let mark = self.realm.host_roots.vals.len();
        let r = self.call_cb(f, this, args);
        self.realm.host_roots.vals.truncate(mark);
        r
    }

    /// [`scope_call`](Self::scope_call)'s `Construct(f, args)`.
    pub(crate) fn scope_construct(
        &mut self,
        f: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        self.host_scope_safepoint();
        let mark = self.realm.host_roots.vals.len();
        let r = self.construct_cb(f, args);
        self.realm.host_roots.vals.truncate(mark);
        r
    }

    /// A scoped host function's safepoint, before it re-enters JS: when its
    /// scope is active (every frame below it is a published or lending VM
    /// frame, or a host frame that rooted what it holds, and the host
    /// function itself holds only locals) and the collector is due, collect
    /// now, rooting the linked VM contexts' frames as an armed nested entry
    /// would (`crate::realm::host_roots`). The callee itself may be too short
    /// to reach a safepoint of its own (a loop-free function), so a host loop
    /// calling it would otherwise never collect.
    fn host_scope_safepoint(&mut self) {
        let hr = &self.realm.host_roots;
        if !hr.live() || self.realm.gc_pressure() < self.realm.gc_next_threshold() {
            return;
        }
        let mut roots: Vec<Handle> = Vec::new();
        crate::nbvm::link_roots_of(&hr.links, &mut roots);
        for v in self
            .realm
            .vm_callee_stack
            .iter()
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
        // (As a nested entry an active scope armed collects: pending jobs and
        // timers are rooted, and no host frame below holds a dequeued one.)
        self.collect_with_roots_in_job(&roots);
    }

    /// Runs `f` with a [`HostScope`] over this interpreter **outside** any
    /// host call — the scoped counterpart of [`with_ctx`](Self::with_ctx).
    /// Its locals are released when `f` returns (persist what must outlive
    /// it). Nothing collects inside it.
    pub fn with_scope<R>(&mut self, f: impl for<'s> FnOnce(&mut HostScope<'s>) -> R) -> R {
        let prev = core::mem::take(&mut self.realm.host_roots.scope);
        let mut s = HostScope::open(self);
        let r = f(&mut s);
        s.close();
        self.realm.host_roots.scope = prev;
        r
    }

    /// Registers a **scoped** host function: like
    /// [`register_fn`](Self::register_fn), but the closure works through a
    /// [`HostScope`] on [`Local`]s instead of bare values, so the JS it calls
    /// back into may collect garbage (see [`HostScope`]'s module docs). The
    /// same non-re-entrancy rule applies.
    pub fn register_scoped_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: for<'s> FnMut(
                &mut HostScope<'s>,
                Local<'s>,
                &[Local<'s>],
            ) -> Result<Local<'s>, Local<'s>>
            + 'static,
    {
        self.register_host_call(
            name,
            length,
            false,
            super::HostCall::Scoped(alloc::boxed::Box::new(f)),
        )
    }

    /// [`register_constructor`](Self::register_constructor) for a scoped
    /// closure ([`register_scoped_fn`](Self::register_scoped_fn)).
    pub fn register_scoped_constructor<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: for<'s> FnMut(
                &mut HostScope<'s>,
                Local<'s>,
                &[Local<'s>],
            ) -> Result<Local<'s>, Local<'s>>
            + 'static,
    {
        let ctor = self.register_host_call(
            name,
            length,
            true,
            super::HostCall::Scoped(alloc::boxed::Box::new(f)),
        );
        self.give_host_ctor_prototype(ctor);
        ctor
    }

    /// [`register_scoped_fn`](Self::register_scoped_fn) plus
    /// [`declare_global`](Self::declare_global).
    pub fn register_global_scoped_fn<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: for<'s> FnMut(
                &mut HostScope<'s>,
                Local<'s>,
                &[Local<'s>],
            ) -> Result<Local<'s>, Local<'s>>
            + 'static,
    {
        let v = self.register_scoped_fn(name, length, f);
        self.declare_global(name, v);
        v
    }

    /// [`register_scoped_constructor`](Self::register_scoped_constructor)
    /// plus [`declare_global`](Self::declare_global).
    pub fn register_global_scoped_constructor<F>(&mut self, name: &str, length: u32, f: F) -> NanBox
    where
        F: for<'s> FnMut(
                &mut HostScope<'s>,
                Local<'s>,
                &[Local<'s>],
            ) -> Result<Local<'s>, Local<'s>>
            + 'static,
    {
        let v = self.register_scoped_constructor(name, length, f);
        self.declare_global(name, v);
        v
    }

    /// Runs the scoped host closure `f` for a call with `this` and `args`
    /// (`call_host_fn`, already numbered under a call number of its own;
    /// `active` is the crossing an active scope opened for the call would
    /// have, or 0). Its frame holds nothing but locals, so the scope it runs
    /// in is active when the call qualifies: its `call`s may collect.
    pub(crate) fn run_scoped_host_fn(
        &mut self,
        f: &mut ScopedCallback,
        active: u32,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, NanBox> {
        let hr = &mut self.realm.host_roots;
        let (prev_scope, prev_relay, prev_audit) = (hr.scope, hr.relay, hr.audit);
        let vals_mark = hr.vals.len();
        hr.scope = active;
        hr.relay = None;
        hr.audit = 0;
        let mut s = HostScope::open(self);
        let this = s.local(this);
        // (The arguments' locals on the stack for a short list.)
        let mut short = [Local::imm(NanBox::undefined()); SHORT_ARGS];
        let long: Vec<Local<'_>>;
        let locals: &[Local<'_>] = if args.len() <= SHORT_ARGS {
            for (l, &a) in short.iter_mut().zip(args) {
                *l = s.local(a);
            }
            &short[..args.len()]
        } else {
            long = args.iter().map(|&a| s.local(a)).collect();
            &long
        };
        let r = match f(&mut s, this, locals) {
            Ok(l) => Ok(s.value(l)),
            Err(l) => Err(s.value(l)),
        };
        s.close();
        let hr = &mut self.realm.host_roots;
        hr.vals.truncate(vals_mark);
        hr.scope = prev_scope;
        hr.relay = prev_relay;
        hr.audit = prev_audit;
        hr.armed = 0;
        r
    }

    /// Undoes what [`run_scoped_host_fn`](Self::run_scoped_host_fn) leaves
    /// behind when its closure panics (the handle stack from `base` on, the
    /// root scope state as it was): the host-call boundary calls it after
    /// catching the panic.
    pub(crate) fn unwind_scoped_host_fn(&mut self, saved: ScopedSaved) {
        let hr = &mut self.realm.host_roots;
        hr.handles.truncate(saved.handles);
        hr.vals.truncate(saved.vals);
        hr.scope = saved.scope;
        hr.relay = saved.relay;
        hr.audit = saved.audit;
        hr.armed = 0;
        // The realms the closure entered (innermost first), and what the
        // frames it unwound held (see `gc::HeldEnv`).
        self.vm_realm_guards.truncate(saved.vm_realm_guards);
        while self.realm_guards.len() > saved.realm_guards {
            let depth = self.realm_guards.len() - 1;
            self.leave_realm(super::call::RealmGuard::Swapped(depth));
        }
        self.held_envs.truncate(saved.held_envs);
    }

    /// The root-scope state a scoped host call restores if it panics.
    pub(crate) fn scoped_saved(&self) -> ScopedSaved {
        let hr = &self.realm.host_roots;
        ScopedSaved {
            handles: hr.handles.len(),
            vals: hr.vals.len(),
            scope: hr.scope,
            relay: hr.relay,
            audit: hr.audit,
            realm_guards: self.realm_guards.len(),
            vm_realm_guards: self.vm_realm_guards.len(),
            held_envs: self.held_envs.len(),
        }
    }
}

/// See [`Interp::scoped_saved`].
#[derive(Clone, Copy)]
pub(crate) struct ScopedSaved {
    handles: usize,
    vals: usize,
    scope: u32,
    relay: Option<(u32, u32)>,
    audit: u32,
    realm_guards: usize,
    vm_realm_guards: usize,
    held_envs: usize,
}
