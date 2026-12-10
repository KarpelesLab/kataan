use super::*;

/// A default-on optimisation switch read once from the environment variable
/// `name` (`0` turns it off); always on without `std`.
macro_rules! await_toggle {
    ($(#[$m:meta])* $fn_name:ident, $var:literal) => {
        $(#[$m])*
        #[cfg(feature = "std")]
        pub(crate) fn $fn_name() -> bool {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| std::env::var_os($var).is_none_or(|v| v != "0"))
        }
        $(#[$m])*
        #[cfg(not(feature = "std"))]
        pub(crate) fn $fn_name() -> bool {
            true
        }
    };
}

await_toggle!(
    /// Whether an `await` resumes its frame by a reaction naming the frame's
    /// holder itself, with no resume functions made (`KATAAN_AWAIT_DIRECT`).
    await_direct_on,
    "KATAAN_AWAIT_DIRECT"
);

await_toggle!(
    /// Whether a hot async function resumed with a fulfilled value runs in
    /// place on its frame cell's registers (`KATAAN_AWAIT_LEAN`).
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    await_lean_on,
    "KATAAN_AWAIT_LEAN"
);

await_toggle!(
    /// Whether a call of a hot async function enters its compiled body
    /// directly (`KATAAN_ASYNC_CALL`).
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    async_call_lean_on,
    "KATAAN_ASYNC_CALL"
);

await_toggle!(
    /// Whether an async function's result promise is made, and fulfilled
    /// with a primitive while unwatched, without the host
    /// (`KATAAN_AWAIT_SETTLE`).
    await_settle_on,
    "KATAAN_AWAIT_SETTLE"
);

await_toggle!(
    /// Whether `Promise.all` / `allSettled` subscribe to a plain promise
    /// without a derived promise or named element functions, and their
    /// element jobs run without the call machinery (`KATAAN_PALL_LEAN`).
    pall_lean_on,
    "KATAAN_PALL_LEAN"
);

await_toggle!(
    /// Whether a promise known to own nothing and to have the default
    /// `[[Prototype]]` (`PromiseState::tainted`) skips the side-table
    /// lookups that would prove it (`KATAAN_AWAIT_PLAIN`).
    await_plain_on,
    "KATAAN_AWAIT_PLAIN"
);

/// A `PromiseCapability` record: the dependent promise plus its resolve/reject
/// functions, as produced by `NewPromiseCapability(C)`.
#[derive(Clone, Copy)]
pub(crate) struct PromiseCapability {
    pub promise: NanBox,
    pub resolve: NanBox,
    pub reject: NanBox,
}

/// The intrinsic `Promise` machinery as start-up made it, for the fast paths
/// that skip a `[[Get]]` or a call whose outcome they prove (see
/// [`Interp::promise_fast`]): each is taken only while the live value still
/// is the captured one.
pub(crate) struct PromiseIntrinsics {
    /// `%Promise%`.
    ctor: Handle,
    /// `%Promise.prototype.then%`.
    then_fn: Handle,
    /// The getter of `%Promise%[@@species]` (returns its receiver).
    species_get: Handle,
    /// The property key of `@@species`.
    species_key: alloc::rc::Rc<str>,
}

impl PromiseIntrinsics {
    /// The handles it names (roots of a created realm's).
    pub(crate) fn handles(&self) -> [Handle; 3] {
        [self.ctor, self.then_fn, self.species_get]
    }
}

impl Interp {
    /// Records [`PromiseIntrinsics`] (once `Promise`, its prototype methods
    /// and `@@species` exist).
    pub(crate) fn capture_promise_intrinsics(&mut self) {
        let scope = self.current.clone();
        let proto = self.realm.promise_proto_intrinsic();
        if let Some(p) = self.promise_intrinsics_of(&scope, proto) {
            self.promise_intrinsics = Some(p);
        }
    }

    /// The [`PromiseIntrinsics`] of the realm whose global scope is `scope`
    /// and whose `%Promise.prototype%` is `proto`, as its build left them.
    pub(crate) fn promise_intrinsics_of(
        &mut self,
        scope: &Scope,
        proto: Option<Handle>,
    ) -> Option<PromiseIntrinsics> {
        let ctor = scope
            .get("Promise")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)?;
        let then_fn = proto
            .and_then(|p| self.realm.plain_own_data(p, "then"))
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)?;
        let sym = self.well_known_symbol("species");
        let species_key: alloc::rc::Rc<str> = self.member_key(sym).into();
        let species_get = self
            .realm
            .accessor(ctor, &species_key)
            .and_then(|(g, _)| g.as_handle())
            .map(Handle::from_raw)?;
        Some(PromiseIntrinsics {
            ctor,
            then_fn,
            species_get,
            species_key,
        })
    }

    /// The running realm's captured [`PromiseIntrinsics`] (each realm has a
    /// `Promise` of its own): the main realm's, or a created realm's while
    /// it runs.
    fn promise_fast(&self) -> Option<&PromiseIntrinsics> {
        if !self.running_realm_settled() {
            return None;
        }
        match self.cur_realm {
            None => self.promise_intrinsics.as_ref(),
            Some(i) => self
                .created_realms
                .get(i)
                .and_then(|r| r.promise_intrinsics.as_ref()),
        }
    }

    /// Whether `c` is the intrinsic `%Promise%` (with only the main realm).
    fn is_intrinsic_promise_ctor(&self, c: NanBox) -> bool {
        self.promise_fast()
            .is_some_and(|pi| c.as_handle() == Some(pi.ctor.to_raw()))
    }

    /// `SpeciesConstructor(o, %Promise%)` when it runs no code and is
    /// `%Promise%`: `o` is a plain promise (see
    /// `Realm::plain_promise_constructor`) whose `constructor` is
    /// `%Promise%`, which still owns its intrinsic `@@species` accessor.
    fn promise_species_fast(&mut self, o: Handle) -> Option<NanBox> {
        let pi = self.promise_fast()?;
        let (ctor, getter, key) = (
            pi.ctor,
            pi.species_get,
            alloc::rc::Rc::clone(&pi.species_key),
        );
        let c = self
            .realm
            .plain_promise_constructor(o, &mut self.promise_ctor_ic)?;
        if c.as_handle() != Some(ctor.to_raw()) {
            return None;
        }
        let (g, _) = self.realm.accessor(ctor, &key)?;
        (g.as_handle() == Some(getter.to_raw())).then_some(c)
    }

    /// Whether `Get(p, "then")` runs no code and is the intrinsic
    /// `%Promise.prototype.then%` (see `Realm::plain_promise_then`).
    pub(crate) fn has_intrinsic_then(&mut self, p: Handle) -> bool {
        let Some(then_fn) = self.promise_fast().map(|pi| pi.then_fn) else {
            return false;
        };
        self.realm
            .plain_promise_then(p, &mut self.promise_then_ic)
            .and_then(|v| v.as_handle())
            == Some(then_fn.to_raw())
    }

    /// Whether `f` is the intrinsic `%Promise.prototype.then%` (with only the
    /// main realm).
    pub(crate) fn is_intrinsic_then(&self, f: NanBox) -> bool {
        self.promise_fast()
            .is_some_and(|pi| f.as_handle() == Some(pi.then_fn.to_raw()))
    }

    /// `%Promise.prototype.then%` called on the promise `h` with `args`.
    pub(crate) fn promise_then_call(
        &mut self,
        h: Handle,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        self.perform_promise_then_method(h, arg(0), arg(1))
    }

    /// `Promise.resolve(x)` called with `this` = `%Promise%` when `callee`
    /// is the intrinsic static: PromiseResolve(%Promise%, x) itself.
    pub(crate) fn promise_resolve_call_fast(
        &mut self,
        callee: NanBox,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Option<Result<NanBox, ExecError>> {
        if !self.is_intrinsic_promise_ctor(this_val) || !self.is_intrinsic_promise_resolve(callee) {
            return None;
        }
        let x = args.first().copied().unwrap_or(NanBox::undefined());
        Some(
            self.promise_resolve_checked(x)
                .map(|p| NanBox::handle(p.to_raw())),
        )
    }

    /// Whether `f` is the intrinsic `Promise.resolve` (the static method of
    /// `%Promise%`, with only the main realm).
    fn is_intrinsic_promise_resolve(&self, f: NanBox) -> bool {
        let Some(pi) = self.promise_fast() else {
            return false;
        };
        let Some((id, target)) = f
            .as_handle()
            .and_then(|r| self.realm.bound_native_at(Handle::from_raw(r)))
        else {
            return false;
        };
        if id != N_STATIC_METHOD {
            return false;
        }
        let Some(pair) = self.realm.array_elements(target) else {
            return false;
        };
        pair.first().and_then(|c| c.as_handle()) == Some(pi.ctor.to_raw())
            && pair
                .get(1)
                .and_then(|n| n.as_handle())
                .and_then(|n| self.realm.string_leaf_bytes(Handle::from_raw(n)))
                == Some(b"resolve".as_slice())
    }

    /// Builds an iterator object over a generator's eagerly-collected `values`:
    /// a hidden buffer array plus a `next()` cursor, recognized by `for-of`,
    /// spread, and a `next()` method.
    pub(crate) fn make_generator(&mut self, values: Vec<NanBox>) -> NanBox {
        self.make_generator_with_return(values, NanBox::undefined())
    }

    /// Like [`make_generator`], but with the generator's `return` value (surfaced
    /// once, with `done: true`, after the yields are exhausted).
    pub(crate) fn make_generator_with_return(
        &mut self,
        values: Vec<NanBox>,
        ret: NanBox,
    ) -> NanBox {
        let obj = self.realm.new_object();
        let buf = self.realm.new_array(values);
        self.realm
            .set_hidden_property(obj, GEN_BUF, NanBox::handle(buf.to_raw()));
        self.realm
            .set_hidden_property(obj, GEN_IDX, NanBox::number(0.0));
        self.realm.set_hidden_property(obj, GEN_RET, ret);
        // Expose `next`/`return` as real (non-enumerable) methods so the iterator
        // is a valid GetIteratorDirect target — readable once and callable by the
        // lazy ES2025 iterator helpers — and `typeof gen.next === "function"`.
        let next = self.realm.new_native(N_GEN_ITER_NEXT);
        self.realm
            .set_property(obj, "next", NanBox::handle(next.to_raw()));
        self.realm.mark_hidden(obj, "next");
        let ret_fn = self.realm.new_native(N_GEN_ITER_RETURN);
        self.realm
            .set_property(obj, "return", NanBox::handle(ret_fn.to_raw()));
        self.realm.mark_hidden(obj, "return");
        // Link the iterator's `[[Prototype]]` to `%IteratorPrototype%` so it is an
        // `instanceof Iterator`, inherits the helper methods and `Symbol.dispose`,
        // and `Object.getPrototypeOf(arrayIterator)`'s chain reaches it (reflection
        // tests). Falls back to the default object proto before Iterator is set up.
        if let Some(iter_proto) = self
            .intrinsic_global("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_object_proto(obj, Some(iter_proto));
        }
        NanBox::handle(obj.to_raw())
    }

    /// The lazily-created built-in iterator prototype for `@@toStringTag` `tag`
    /// (`"Array Iterator"`, `"String Iterator"`, `"Map Iterator"`,
    /// `"Set Iterator"`, `"RegExp String Iterator"`). It chains to
    /// `%IteratorPrototype%` and carries an inherited `next` (the shared eager
    /// iterator advance) plus the tag — so a built-in iterator's prototype is the
    /// real `%XIteratorPrototype%` with `next` *on the prototype*, not the
    /// instance (per spec / reflection tests).
    pub(crate) fn builtin_iterator_proto(&mut self, tag: &'static str) -> Handle {
        if let Some(&p) = self.builtin_iter_protos.get(tag) {
            return p;
        }
        let proto = self.realm.new_object();
        // Chain to `%IteratorPrototype%` (so the helper methods, `@@iterator`,
        // and `@@dispose` are inherited).
        if let Some(iter_proto) = self
            .intrinsic_global("Iterator")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_object_proto(proto, Some(iter_proto));
        }
        // `next` lives on the prototype (length 0, non-enumerable, writable,
        // configurable) and reads the receiver's buffer/index slots.
        let next = self.realm.new_native(N_GEN_ITER_NEXT);
        self.install_fn_name_length(next, "next", 0);
        self.realm
            .set_property(proto, "next", NanBox::handle(next.to_raw()));
        self.realm.mark_hidden(proto, "next");
        // `Class.prototype[Symbol.toStringTag] = tag` (non-writable, non-enumerable,
        // configurable) — `Object.prototype.toString` and the tests read it.
        self.install_to_string_tag(proto, tag);
        self.builtin_iter_protos.insert(tag, proto);
        // Recorded for the bytecode VM's by-index array iteration.
        if tag == "Array Iterator" {
            let ai = self.realm.vm_array_iter_mut();
            ai.iter_proto = Some(proto);
            ai.next_fn = Some(next);
        }
        // And for the VM's Map/Set iterator creation (`native_call`).
        if tag == "Set Iterator" {
            self.realm.vm_array_iter_mut().set_iter_proto = Some(proto);
        }
        if tag == "Map Iterator" {
            self.realm.vm_array_iter_mut().map_iter_proto = Some(proto);
        }
        // And for the VM's by-index string iteration (`iter_fast`).
        if tag == "String Iterator" {
            let ai = self.realm.vm_array_iter_mut();
            ai.str_iter_proto = Some(proto);
            ai.str_next_fn = Some(next);
        }
        proto
    }

    /// A **live** Set/Map iterator over the collection at `coll` (`kind`: 0 keys,
    /// 1 values, 2 entries). Unlike [`make_builtin_iterator`], it holds no
    /// snapshot — each `next()` re-reads the collection, so entries added or
    /// removed during iteration are observed (per spec `%MapIteratorPrototype%`).
    pub(crate) fn make_live_collection_iterator(
        &mut self,
        coll: Handle,
        kind: u8,
        tag: &'static str,
    ) -> NanBox {
        let proto = self.builtin_iterator_proto(tag);
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        self.realm
            .set_hidden_property(obj, GEN_COLL, NanBox::handle(coll.to_raw()));
        let state = self.realm.collection_iter_state(coll, kind);
        self.realm
            .set_hidden_property(obj, GEN_CSTATE, NanBox::handle(state.to_raw()));
        NanBox::handle(obj.to_raw())
    }

    /// A **live** typed-array iterator over `ta` (`kind`: 0 keys, 1 values, 2
    /// entries). Each `next()` re-reads the live length and elements, so a
    /// resizable-buffer grow/shrink or an element write mid-iteration is observed.
    pub(crate) fn make_live_typed_iterator(&mut self, ta: Handle, kind: u8) -> NanBox {
        let proto = self.builtin_iterator_proto("Array Iterator");
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        self.realm
            .set_hidden_property(obj, GEN_TA, NanBox::handle(ta.to_raw()));
        self.realm
            .set_hidden_property(obj, GEN_KIND, NanBox::number(f64::from(kind)));
        self.realm
            .set_hidden_property(obj, GEN_IDX, NanBox::number(0.0));
        NanBox::handle(obj.to_raw())
    }

    /// A **live** plain-array iterator over `arr` (`kind`: 0 keys, 1 values, 2
    /// entries). Each `next()` re-reads the array's current `length` and `Get`s the
    /// element at the cursor, so elements appended/assigned after the iterator was
    /// created are observed (per spec `CreateArrayIterator`).
    pub(crate) fn make_live_array_iterator(&mut self, arr: Handle, kind: u8) -> NanBox {
        let proto = self.builtin_iterator_proto("Array Iterator");
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        self.realm
            .set_hidden_property(obj, GEN_ARR, NanBox::handle(arr.to_raw()));
        self.realm
            .set_hidden_property(obj, GEN_KIND, NanBox::number(f64::from(kind)));
        self.realm
            .set_hidden_property(obj, GEN_IDX, NanBox::number(0.0));
        NanBox::handle(obj.to_raw())
    }

    /// A lazy `%StringIteratorPrototype%` iterator over the string `s` (a flat
    /// string value): its `next` decodes one code point per step at a byte
    /// cursor (see `GEN_STR`), yielding exactly what the snapshot of
    /// `crate::wtf8::code_points` would — a lone surrogate as its own
    /// one-unit string.
    pub(crate) fn make_string_iterator(&mut self, s: NanBox) -> NanBox {
        let proto = self.builtin_iterator_proto("String Iterator");
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        self.realm.set_hidden_property(obj, GEN_STR, s);
        self.realm
            .set_hidden_property(obj, GEN_IDX, NanBox::number(0.0));
        NanBox::handle(obj.to_raw())
    }

    /// Builds a built-in iterator over `values` (a snapshot) whose `[[Prototype]]`
    /// is the `%XIteratorPrototype%` for `tag` (so `next` is inherited, not an own
    /// property). The receiver carries the same buffer/index slots a generator
    /// uses, so the shared `next` (`gen_iter_next`) advances it.
    pub(crate) fn make_builtin_iterator(
        &mut self,
        values: Vec<NanBox>,
        tag: &'static str,
    ) -> NanBox {
        let proto = self.builtin_iterator_proto(tag);
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        let buf = self.realm.new_array(values);
        self.realm
            .set_hidden_property(obj, GEN_BUF, NanBox::handle(buf.to_raw()));
        self.realm
            .set_hidden_property(obj, GEN_IDX, NanBox::number(0.0));
        self.realm
            .set_hidden_property(obj, GEN_RET, NanBox::undefined());
        NanBox::handle(obj.to_raw())
    }

    // --- promises ---

    /// Settles the promise at `handle` (no-op if already settled), queuing its
    /// reactions as microtasks.
    pub(crate) fn settle(&mut self, handle: Handle, value: NanBox, fulfilled: bool) {
        use crate::cell::PromiseStatus::{Fulfilled, Pending, Rejected};
        let Some(s) = self.realm.promise_state_mut(handle) else {
            return;
        };
        let reactions = {
            if s.status != Pending {
                return;
            }
            s.status = if fulfilled { Fulfilled } else { Rejected };
            s.value = value;
            core::mem::take(&mut s.reactions)
        };
        if self.promise_hook.is_some() {
            self.emit_promise_hook("resolve", handle, NanBox::undefined());
        }
        // HostPromiseRejectionTracker(promise, "reject").
        if !fulfilled
            && self.rejection_tracker.is_some()
            && !self
                .realm
                .promise_state(handle)
                .is_some_and(|s| s.is_handled)
        {
            self.track_rejection(handle, false);
        }
        for r in reactions {
            let handler = if fulfilled {
                r.on_fulfilled
            } else {
                r.on_rejected
            };
            self.microtasks.push_back(Job {
                handler,
                value,
                result: r.result,
                fulfilled,
                finally: r.finally,
                resume: r.resume,
                thenable: None,
                cap: r.cap,
                ctx: r.ctx,
            });
        }
    }

    /// Resolves `handle` with `value`, adopting it if `value` is itself a
    /// promise/thenable (chain on its settlement). Mirrors the Promise Resolve
    /// Function (25.6.1.3.2).
    pub(crate) fn resolve_with(&mut self, handle: Handle, value: NanBox) {
        // Self-resolution: resolving a promise with itself is a TypeError
        // rejection ("Chaining cycle detected").
        if value.as_handle() == Some(handle.to_raw()) {
            let m = self.new_str("Chaining cycle detected for promise");
            let e = self.make_error(N_TYPE_ERROR, Some(m));
            self.settle(handle, e, false);
            return;
        }
        // A non-object resolution value fulfills directly.
        let Some(vh) = value.as_handle().map(Handle::from_raw) else {
            self.settle(handle, value, true);
            return;
        };
        // An iterator result (an async generator's settled request) with no
        // `then` anywhere on its chain, proved without running code: the
        // `Get` below would answer `undefined`.
        if self.realm.iter_result_thenless(vh) {
            self.settle(handle, value, true);
            return;
        }
        // `Let then = Get(resolution, "then")` — through `read_member` so a `then`
        // *accessor* getter runs (and a throwing getter rejects the promise).
        let then = match self.read_member(vh, "then") {
            Ok(t) => t,
            Err(ExecError::Throw(e)) => {
                self.settle(handle, e, false);
                return;
            }
            // A non-throw abrupt completion: settle to avoid leaving it pending.
            Err(_) => {
                self.settle(handle, value, true);
                return;
            }
        };
        // A non-callable `then` fulfills with the value as-is.
        if !self.is_callable_value(then) {
            self.settle(handle, value, true);
            return;
        }
        // A thenable (any object with a callable `then`): EnqueuePromiseResolve-
        // ThenableJob — call `then(resolve, reject)` as a microtask so ordering
        // matches the spec (one extra tick before the thenable's `then` runs).
        // NewPromiseResolveThenableJob creates a *fresh* pair of resolving
        // functions via CreateResolvingFunctions: each is an anonymous built-in
        // with `length` 1 and `name` "" (observable when the thenable's `then`
        // inspects the arguments it is handed).
        let record = self.realm.new_object();
        self.realm
            .set_hidden_property(record, THENABLE_PROMISE, NanBox::handle(handle.to_raw()));
        let on_f = self.realm.new_bound_native(N_THENABLE_RESOLVE, record);
        let on_r = self.realm.new_bound_native(N_THENABLE_REJECT, record);
        self.install_fn_name_length(on_f, "", 1);
        self.install_fn_name_length(on_r, "", 1);
        self.microtasks.push_back(Job {
            handler: then,
            value,
            result: handle,
            fulfilled: true,
            finally: false,
            resume: false,
            thenable: Some((NanBox::handle(on_f.to_raw()), NanBox::handle(on_r.to_raw()))),
            cap: None,
            ctx: self.async_context,
        });
    }

    /// `PromiseResolve(%Promise%, value)` (27.2.4.7.1): if `value` is already a
    /// promise **whose `constructor` is `%Promise%`**, return it unchanged (same
    /// identity); otherwise wrap it in a fresh promise resolved with `value`
    /// (adopting a thenable). Used by `Await` to obtain the promise whose
    /// settlement resumes an async coroutine.
    ///
    /// Step 1.a is an observable `Get(x, "constructor")` — a throwing accessor
    /// there makes the whole abstract operation (and so the enclosing `Await`)
    /// complete abruptly, and a foreign constructor forces the extra wrapper
    /// promise (one more tick). Both are load-bearing for `for await` /
    /// async-generator tick accounting, hence the `Result`.
    pub(crate) fn promise_resolve_checked(&mut self, value: NanBox) -> Result<Handle, ExecError> {
        if let Some(raw) = value.as_handle()
            && self.realm.is_promise(Handle::from_raw(raw))
        {
            let h = Handle::from_raw(raw);
            let ctor = match self
                .realm
                .plain_promise_constructor(h, &mut self.promise_ctor_ic)
            {
                Some(c) => c,
                None => self.read_member(h, "constructor")?,
            };
            // (With a single realm, its `Promise` constructor is the only
            // function cell of that native.)
            if self.in_main_realm(Some(ctor))
                && ctor
                    .as_handle()
                    .and_then(|c| self.realm.native_at(Handle::from_raw(c)))
                    == Some(N_PROMISE)
            {
                return Ok(h);
            }
            let default_c = self
                .intrinsic_global("Promise")
                .unwrap_or(NanBox::undefined());
            if self.realm.same_value(ctor, default_c) {
                return Ok(h);
            }
        }
        let p = self.fresh_promise();
        self.resolve_with(p, value);
        Ok(p)
    }

    /// [`Self::promise_resolve_checked`] for callers with nowhere to route an
    /// abrupt `constructor` lookup (host entry points): a throwing getter falls
    /// back to the identity result rather than being swallowed into a pending
    /// promise.
    pub(crate) fn promise_resolve(&mut self, value: NanBox) -> Handle {
        match self.promise_resolve_checked(value) {
            Ok(p) => p,
            Err(_) => value
                .as_handle()
                .map(Handle::from_raw)
                .filter(|h| self.realm.is_promise(*h))
                .unwrap_or_else(|| {
                    let p = self.fresh_promise();
                    self.resolve_with(p, value);
                    p
                }),
        }
    }

    /// `SpeciesConstructor(O, %Promise%)` — the constructor used by `then`/`finally`
    /// to build their result promise. Reads `O.constructor`; if `undefined`, uses
    /// `%Promise%`; then reads `[Symbol.species]` (using the constructor itself when
    /// that is `undefined`/`null`). A non-constructor result is a `TypeError`.
    pub(crate) fn promise_species_constructor(&mut self, o: Handle) -> Result<NanBox, ExecError> {
        let default_c = self
            .intrinsic_global("Promise")
            .unwrap_or(NanBox::undefined());
        let ctor = self.read_member(o, "constructor")?;
        if matches!(ctor.unpack(), Unpacked::Undefined) {
            return Ok(default_c);
        }
        if !self.is_object_value(ctor) {
            return Err(self.type_error("Promise constructor is not an object"));
        }
        let ch = ctor.as_handle().map(Handle::from_raw).unwrap();
        let species_sym = self.well_known_symbol("species");
        let key = self.member_key(species_sym);
        let species = self.read_member(ch, &key)?;
        if matches!(species.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(default_c);
        }
        if !self.is_constructor(species) {
            return Err(self.type_error("Promise [Symbol.species] is not a constructor"));
        }
        Ok(species)
    }

    /// Dispatches `Promise.prototype.{then,catch,finally}` on the *raw* receiver
    /// `recv` (a primitive number/boolean/string/symbol or an object), used by the
    /// `N_ARRAY_PROTO_FN` fast-path so these Promise-specific methods are not
    /// intercepted by the generic array-like / primitive-wrapper handlers.
    pub(crate) fn promise_proto_dispatch(
        &mut self,
        name: &str,
        recv: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        match name {
            // `then` brand-checks `IsPromise(this)`; a non-promise (incl. any
            // primitive) is a `TypeError`.
            "then" => {
                let h = recv
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|h| self.realm.is_promise(*h));
                match h {
                    Some(h) => self.perform_promise_then_method(h, arg(0), arg(1)),
                    None => Err(self.type_error("Promise.prototype.then called on a non-promise")),
                }
            }
            // `catch` is `return Invoke(this, "then", [undefined, onRejected])`.
            // `GetV` does `ToObject(this)` for the property lookup (so a primitive
            // receiver with a `then` on its wrapper-prototype is honored), then
            // `Call(then, this, …)` uses the *original* receiver as `this`.
            "catch" => {
                let obj = self.coerce_to_object(recv);
                let objh = obj.as_handle().map(Handle::from_raw).ok_or_else(|| {
                    self.type_error("Promise.prototype.catch called on null or undefined")
                })?;
                let then = self.read_member(objh, "then")?;
                self.call_with_this(then, recv, &[NanBox::undefined(), arg(0)])
            }
            // `finally` requires an Object receiver (SpeciesConstructor reads
            // `this.constructor`); a primitive is a `TypeError`.
            "finally" => {
                let h = recv.as_handle().map(Handle::from_raw).filter(|_| {
                    // `is_object_value` excludes primitive-string handles etc.
                    self.is_object_value(recv)
                });
                match h {
                    Some(h) => self.promise_finally(h, recv, arg(0)),
                    None => {
                        Err(self.type_error("Promise.prototype.finally called on a non-object"))
                    }
                }
            }
            _ => Ok(NanBox::undefined()),
        }
    }

    /// `Promise.prototype.then(onFulfilled, onRejected)` — the brand-checked,
    /// species-aware spec algorithm. `this` must be a promise (else a `TypeError`);
    /// the result promise is built from `SpeciesConstructor(this, %Promise%)`.
    pub(crate) fn perform_promise_then_method(
        &mut self,
        handle: Handle,
        on_f: NanBox,
        on_r: NanBox,
    ) -> Result<NanBox, ExecError> {
        // Brand check: `this` must have a `[[PromiseState]]` internal slot.
        if !self.realm.is_promise(handle) {
            return Err(self.type_error("Promise.prototype.then called on a non-promise"));
        }
        // (A plain promise of the intrinsic species: the reads run no code.)
        if self.promise_species_fast(handle).is_some() {
            let result = self.register_then(handle, on_f, on_r, false);
            return Ok(NanBox::handle(result.to_raw()));
        }
        let c = self.promise_species_constructor(handle)?;
        // Fast path: the species is the intrinsic Promise — use the cheap reaction
        // registration that returns a native promise directly.
        if self.intrinsic_global("Promise").and_then(|v| v.as_handle()) == c.as_handle() {
            let result = self.register_then(handle, on_f, on_r, false);
            return Ok(NanBox::handle(result.to_raw()));
        }
        // Foreign species: build its capability (so the user's `C`-built
        // promise is what `then` returns, observing its constructor/executor);
        // the reaction job itself hands the handler's outcome to the
        // capability's resolve/reject (no intermediate promise, no extra tick).
        let cap = self.new_promise_capability(c)?;
        self.register_reaction(handle, on_f, on_r, false, Some((cap.resolve, cap.reject)));
        Ok(cap.promise)
    }

    pub(crate) fn register_then(
        &mut self,
        handle: Handle,
        on_f: NanBox,
        on_r: NanBox,
        finally: bool,
    ) -> Handle {
        self.register_reaction(handle, on_f, on_r, finally, None)
    }

    /// PerformPromiseThen: registers (or, on a settled promise, queues) the
    /// reaction; its outcome settles the returned fresh promise, or goes to
    /// `cap`'s `(resolve, reject)` when given.
    fn register_reaction(
        &mut self,
        handle: Handle,
        on_f: NanBox,
        on_r: NanBox,
        finally: bool,
        cap: Option<(NanBox, NanBox)>,
    ) -> Handle {
        let result = self.fresh_promise();
        if self.promise_hook.is_some() {
            self.emit_promise_hook("init", result, NanBox::handle(handle.to_raw()));
        }
        self.add_reaction(handle, on_f, on_r, finally, cap, result, false);
        result
    }

    /// Await's PerformPromiseThen(`handle`, `on_f`, `on_r`), which has no
    /// result capability: the reaction's `result` is `sink`, a handle that is
    /// not a promise (the resume reaction itself), so the job's settling of
    /// it is a no-op and no throwaway promise is made. `resume`: a direct
    /// resumption (see [`crate::cell::Reaction::resume`]), whose handlers
    /// and `sink` are the suspended frame's holder.
    pub(crate) fn register_await_reaction(
        &mut self,
        handle: Handle,
        on_f: NanBox,
        on_r: NanBox,
        sink: Handle,
        resume: bool,
    ) {
        debug_assert!(!self.realm.is_promise(sink));
        self.add_reaction(handle, on_f, on_r, false, None, sink, resume);
    }

    /// Registers (or, on a settled promise, queues) a reaction whose outcome
    /// goes to `result` (or `cap`).
    #[allow(clippy::too_many_arguments)]
    fn add_reaction(
        &mut self,
        handle: Handle,
        on_f: NanBox,
        on_r: NanBox,
        finally: bool,
        cap: Option<(NanBox, NanBox)>,
        result: Handle,
        resume: bool,
    ) {
        use crate::cell::PromiseStatus::{Fulfilled, Pending};
        let ctx = self.async_context;
        let s = self.realm.promise_state_mut(handle).expect("a promise");
        let first_handler = !core::mem::replace(&mut s.is_handled, true);
        let settled = match s.status {
            Pending => None,
            status => Some((status == Fulfilled, s.value)),
        };
        match settled {
            None => s.reactions.push(crate::cell::Reaction {
                on_fulfilled: on_f,
                on_rejected: on_r,
                result,
                finally,
                resume,
                cap,
                ctx,
            }),
            Some((fulfilled, value)) => {
                // HostPromiseRejectionTracker(promise, "handle").
                if !fulfilled && first_handler && self.rejection_tracker.is_some() {
                    self.track_rejection(handle, true);
                }
                let handler = if fulfilled { on_f } else { on_r };
                self.microtasks.push_back(Job {
                    handler,
                    value,
                    result,
                    fulfilled,
                    finally,
                    resume,
                    thenable: None,
                    cap,
                    ctx,
                });
            }
        }
    }

    /// Drains the microtask queue (the event loop), running each promise
    /// reaction to completion.
    pub(crate) fn drain_microtasks(&mut self) -> Result<(), ExecError> {
        let outer = core::mem::replace(&mut self.async_batch, true);
        let outer_gc = core::mem::replace(&mut self.async_batch_gc, false);
        let mut r = Ok(());
        while r.is_ok() && !self.microtasks.is_empty() {
            r = self.run_one_microtask();
        }
        self.async_batch = outer;
        self.async_batch_gc = outer_gc;
        r
    }

    /// Validates `setTimeout`/`setInterval`'s arguments and returns the delay:
    /// a non-callable callback is a TypeError at scheduling time (as in Node;
    /// it used to be queued and then crash the event loop when it fired), the
    /// delay goes through the full `ToNumber` (so an object's `valueOf` runs),
    /// and a delay past the 32-bit timer range (> 2^31 - 1 ms) is the minimum
    /// delay, as Node and WebIDL's `long` conversion both make it.
    pub(crate) fn timer_delay_arg(
        &mut self,
        callback: NanBox,
        delay: NanBox,
    ) -> Result<f64, ExecError> {
        if !self.is_callable_value(callback) {
            return Err(self.type_error("The timer callback must be a function"));
        }
        let d = if delay.is_undefined() {
            0.0
        } else {
            let n = self.coerce_to_number(delay)?;
            self.realm.to_number(n)
        };
        Ok(if d.is_finite() && d > 0.0 && d <= 2_147_483_647.0 {
            d
        } else {
            0.0
        })
    }

    /// Queues a macrotask (a `setTimeout`-style callback) on the virtual clock and
    /// returns its timer id (for `clearTimeout`). The fire-time is
    /// `at = virtual_now + max(delay, TICK)`: the `TICK` floor guarantees the clock
    /// advances on every dispatch, so a self-rescheduling `setTimeout(fn, 0)` (the
    /// Test262 `$262.agent.tryYield`/`getReportAsync` polling idiom) cannot starve a
    /// later timer (a parked `waitAsync` timeout) forever — the clock ticks past it.
    ///
    /// With `repeat` (`setInterval`) the timer is re-queued `max(delay, TICK)`
    /// after each firing, keeping its id, until it is cleared.
    pub(crate) fn schedule_timer(
        &mut self,
        delay: f64,
        callback: NanBox,
        args: Vec<NanBox>,
        repeat: bool,
    ) -> u64 {
        // Minimum virtual advance per timer dispatch (a la the HTML nested-timeout
        // clamp): keeps `virtual_now` strictly increasing across dispatches.
        const TICK: f64 = 1.0;
        let delay = if delay.is_finite() {
            delay.max(0.0)
        } else {
            0.0
        };
        let at = self.virtual_now + delay.max(TICK);
        let id = self.timer_next_id;
        self.timer_next_id += 1;
        let seq = self.timer_seq;
        self.timer_seq += 1;
        self.macrotasks.push(Timer {
            id,
            at,
            seq,
            callback,
            args,
            period: repeat.then_some(delay.max(TICK)),
        });
        id
    }

    /// Runs the earliest-due `setTimeout` macrotask (least virtual fire-time `at`,
    /// ties by insertion order), advancing the virtual clock to that fire-time. A
    /// no-op when none are pending.
    pub(crate) fn run_one_macrotask(&mut self) -> Result<(), ExecError> {
        self.run_one_macrotask_in(false)
    }

    /// [`Self::run_one_macrotask`]; `gc`: the collecting event loop runs it
    /// straight, so the callback runs under a scope of the loop's (over the
    /// timer's callback and arguments, which nothing else holds once it is
    /// dequeued) and may collect (see `host_roots`).
    fn run_one_macrotask_in(&mut self, gc: bool) -> Result<(), ExecError> {
        let Some(t) = self.macrotasks.pop() else {
            return Ok(());
        };
        // Advance the virtual clock to this timer's fire-time (never backwards).
        if t.at > self.virtual_now {
            self.virtual_now = t.at;
        }
        // An interval is re-queued (same id, next fire-time) *before* its
        // callback runs, so a `clearInterval` from inside the callback wins.
        if let Some(period) = t.period {
            let seq = self.timer_seq;
            self.timer_seq += 1;
            self.macrotasks.push(Timer {
                id: t.id,
                at: t.at + period,
                seq,
                callback: t.callback,
                args: t.args.clone(),
                period: t.period,
            });
        }
        if gc {
            let mut sc = self.root_scope_loop(&[t.callback]);
            for a in &t.args {
                sc.hold(*a);
            }
            sc.call_cb(t.callback, NanBox::undefined(), &t.args)?;
            return Ok(());
        }
        self.call(t.callback, &t.args)?;
        Ok(())
    }

    /// Runs the first owed `FinalizationRegistry` cleanup: the registry's
    /// callback called with the held value. `gc` as for
    /// [`Self::run_one_macrotask_in`].
    fn run_one_finalization(&mut self, gc: bool) -> Result<(), ExecError> {
        let Some((registry, held)) = self.realm.pop_finalization() else {
            return Ok(());
        };
        let Some(cb) = self
            .realm
            .get_property(registry, super::FINREG_TAG)
            .filter(|cb| self.is_callable_value(*cb))
        else {
            return Ok(());
        };
        if gc {
            let mut sc = self.root_scope_loop(&[cb]);
            sc.hold(held);
            sc.call_cb(cb, NanBox::undefined(), &[held])?;
            return Ok(());
        }
        self.call(cb, &[held])?;
        Ok(())
    }

    /// Runs the event loop to quiescence: drain all microtasks, then run the
    /// earliest-due `setTimeout` macrotask (draining microtasks after each), until
    /// both queues are empty.
    pub(crate) fn run_event_loop(&mut self) -> Result<(), ExecError> {
        self.event_loop(None)
    }

    /// [`Self::run_event_loop`] as the outermost loop of a hosted script run
    /// (the only live value outside the interpreter being `keep`): it may
    /// collect between jobs (see `event_loop_safepoint`).
    pub(crate) fn run_event_loop_collecting(&mut self, keep: &[NanBox]) -> Result<(), ExecError> {
        self.event_loop(Some(keep))
    }

    /// The collecting event loop's microtask checkpoint: runs promise jobs
    /// until none is left, each one a job of the loop's own (the last one
    /// over, `ClearKeptObjects`; a collection between two when due; a VM
    /// resumption collecting inside its body), `keep` rooted throughout.
    fn drain_microtasks_collecting(&mut self, keep: &[NanBox]) -> Result<(), ExecError> {
        let outer = core::mem::replace(&mut self.async_batch, true);
        let outer_gc = core::mem::replace(&mut self.async_batch_gc, true);
        // A VM resumption job run from here may collect inside its
        // body (`job_gc`), with `keep` rooted (`loop_keep`).
        let outer_keep = core::mem::replace(&mut self.loop_keep, keep.to_vec());
        let mut r = Ok(());
        while r.is_ok() && !self.microtasks.is_empty() {
            // A job is over (the script's, the last one's):
            // `ClearKeptObjects`.
            self.realm.clear_kept_objects();
            self.event_loop_safepoint(keep);
            self.job_gc = true;
            r = self.run_one_microtask();
            self.job_gc = false;
        }
        self.loop_keep = outer_keep;
        self.async_batch = outer;
        self.async_batch_gc = outer_gc;
        r
    }

    /// Whether nothing of the engine is on the Rust stack: no VM activation,
    /// no host function call, no crossing — an embedder's own event loop
    /// between two of its callbacks, where a job may run as the collecting
    /// event loop runs its own.
    pub(crate) fn at_top_level(&self) -> bool {
        let hr = &self.realm.host_roots;
        self.realm.vm_total_depth == 0 && hr.host_calls == 0 && hr.crossings == 0 && hr.scope == 0
    }

    /// Runs the engine's own job queues to quiescence: promise jobs, the
    /// engine's timers (`setTimeout` without a host runtime) and the
    /// `FinalizationRegistry` cleanups owed, each cleanup a job of its own
    /// (what `HostEnqueueFinalizationRegistryCleanupJob` asks of a host).
    ///
    /// [`run`](Self::run) does this itself once its script returns. An
    /// embedder with no event loop of its own calls it again whenever it
    /// wants the work queued since to happen — after calling into JS from
    /// Rust (a resolved deferred, a callback), or periodically in a
    /// long-lived process: a collection made meanwhile may have found
    /// registered targets dead, and their cleanups run only from here.
    /// Called with nothing of the engine on the stack (not from inside a
    /// host function), it collects garbage between jobs and inside them, as
    /// `run`'s own loop does. (An embedder that runs its own loop instead
    /// takes the cleanups one at a time with
    /// [`run_finalization_cleanup`](Self::run_finalization_cleanup).)
    ///
    /// # Errors
    /// The first uncaught throw of a job (the jobs after it stay queued), or
    /// a host interrupt.
    pub fn run_jobs(&mut self) -> Result<(), ExecError> {
        if self.at_top_level() {
            self.run_event_loop_collecting(&[])
        } else {
            self.run_event_loop()
        }
    }

    /// Whether any engine job is queued: a promise job, an engine timer, or
    /// a `FinalizationRegistry` cleanup owed (see [`run_jobs`](Self::run_jobs)).
    #[must_use]
    pub fn has_pending_jobs(&self) -> bool {
        !self.microtasks.is_empty()
            || !self.macrotasks.is_empty()
            || self.realm.finalizations_pending()
    }

    /// Whether a `FinalizationRegistry` cleanup is owed: a collection found
    /// a registered target dead, and its registry's callback has not been
    /// called for it yet (see
    /// [`run_finalization_cleanup`](Self::run_finalization_cleanup)).
    #[must_use]
    pub fn finalization_cleanups_pending(&self) -> bool {
        self.realm.finalizations_pending()
    }

    /// Runs the first `FinalizationRegistry` cleanup owed as a job of its
    /// own — the registry's callback called with the held value — for an
    /// embedder that runs its own event loop: the engine's half of
    /// `HostEnqueueFinalizationRegistryCleanupJob`, which leaves *when* to
    /// the host. Run it as a task of the loop (Node runs them as tasks of
    /// their own), the promise jobs it queues drained after it. Returns
    /// whether one ran; a throw from the callback is the error, and the
    /// other cleanups stay owed.
    ///
    /// Called with nothing of the engine on the stack, the cleanup is a job
    /// of the collecting loop's kind (the last job over, a collection first
    /// when one is due, the callback collecting inside).
    ///
    /// # Errors
    /// The callback's throw, or a host interrupt.
    pub fn run_finalization_cleanup(&mut self) -> Result<bool, ExecError> {
        if !self.realm.finalizations_pending() {
            return Ok(false);
        }
        if self.at_top_level() {
            self.realm.clear_kept_objects();
            self.event_loop_safepoint(&[]);
            self.run_one_finalization(true)?;
        } else {
            self.run_one_finalization(false)?;
        }
        Ok(true)
    }

    /// `Call(f, this, args)` of a callback an embedder's own event loop runs
    /// as a job (a timer, an I/O completion, a `nextTick`): at the top level
    /// (nothing of the engine on the stack: no run, no host function call
    /// in progress), a job the way the
    /// collecting event loop runs its own — the last job over
    /// (`ClearKeptObjects`), a collection made first when one is due, and a
    /// VM `f` run with collection on, `f`, `this` and `args` rooted.
    /// Elsewhere the plain call.
    ///
    /// What an embedder with an event loop of its own calls its callbacks
    /// with (the host runtime's timers do), rather than a plain call from
    /// [`with_ctx`](Self::with_ctx), which never collects: then a
    /// long-lived process collects in its callbacks, and the
    /// `FinalizationRegistry` cleanups that owes are taken with
    /// [`run_finalization_cleanup`](Self::run_finalization_cleanup) (or
    /// [`run_jobs`](Self::run_jobs), with the promise jobs). The values the
    /// embedder holds across it are persistent handles
    /// ([`persist`](Self::persist)): a bare handle from before it may name a
    /// freed object afterwards.
    ///
    /// # Errors
    /// What `f` throws, or a host interrupt.
    pub fn call_job(
        &mut self,
        f: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        if !self.at_top_level() {
            return self.call_with_this(f, this, args);
        }
        self.realm.clear_kept_objects();
        // (The call's own values survive the collection made first: an
        // embedder may pass a fresh object as an argument.)
        let mut keep = Vec::with_capacity(args.len() + 2);
        keep.extend_from_slice(&[f, this]);
        keep.extend_from_slice(args);
        self.event_loop_safepoint(&keep);
        let mut sc = self.root_scope_loop(&[f, this]);
        for a in args {
            sc.hold(*a);
        }
        sc.call_cb(f, this, args)
    }

    /// The microtask checkpoint of an embedder's own event loop: drains the
    /// promise jobs, at the top level as the collecting event loop runs them
    /// (each a job of its own that may collect).
    #[cfg(feature = "host")]
    pub(crate) fn drain_microtasks_job(&mut self) -> Result<(), ExecError> {
        if self.at_top_level() {
            self.drain_microtasks_collecting(&[])
        } else {
            self.drain_microtasks()
        }
    }

    fn event_loop(&mut self, keep: Option<&[NanBox]>) -> Result<(), ExecError> {
        loop {
            match keep {
                None => self.drain_microtasks()?,
                Some(keep) => self.drain_microtasks_collecting(keep)?,
            }
            // An `Atomics.waitAsync` promise another agent has notified settles
            // here, queueing the microtasks its `await`/`then` continuation runs.
            #[cfg(feature = "std")]
            if self.agent_settle_async_wakes() {
                continue;
            }
            // A `FinalizationRegistry` cleanup a collection queued runs as a
            // job of its own (`HostEnqueueFinalizationRegistryCleanupJob`).
            if self.realm.finalizations_pending() {
                if let Some(keep) = keep {
                    self.realm.clear_kept_objects();
                    self.event_loop_safepoint(keep);
                    let outer_keep = core::mem::replace(&mut self.loop_keep, keep.to_vec());
                    let r = self.run_one_finalization(true);
                    self.loop_keep = outer_keep;
                    r?;
                } else {
                    self.run_one_finalization(false)?;
                }
                continue;
            }
            if !self.macrotasks.is_empty() {
                if let Some(keep) = keep {
                    self.realm.clear_kept_objects();
                    self.event_loop_safepoint(keep);
                    // (`keep` is rooted while the timer runs, as for a job.)
                    let outer_keep = core::mem::replace(&mut self.loop_keep, keep.to_vec());
                    let r = self.run_one_macrotask_in(true);
                    self.loop_keep = outer_keep;
                    r?;
                } else {
                    self.run_one_macrotask()?;
                }
                // A timer-driven poll loop (`$262.agent.getReportAsync`) must let
                // the other agents run, or the report it waits for never arrives.
                self.agent_tick()?;
                continue;
            }
            // Nothing left to run, but a cross-agent `waitAsync` is still parked:
            // block until it is notified or times out rather than declaring the
            // event loop finished.
            #[cfg(feature = "std")]
            if self.agent_idle_for_waiters() {
                continue;
            }
            break;
        }
        Ok(())
    }

    /// The suspended VM frame `target` holds: a VM async function's frame
    /// cell, its own controller (`Some(Ok(Some(target)))`), or a VM async
    /// generator (`Some(Err(()))`).
    pub(crate) fn async_frame_of(&self, target: Handle) -> Option<Result<Option<Handle>, ()>> {
        if self.realm.vm_frame(target).is_some() {
            return Some(Ok(Some(target)));
        }
        self.realm
            .get_property(target, crate::nbvm::VM_AGEN)
            .map(|_| Err(()))
    }

    /// Await's resume reaction `id` (`N_ASYNC_RESUME_FULFILL` /
    /// `N_ASYNC_RESUME_REJECT`, bound to `target`) called with the settled
    /// `value`: resumes the suspended VM frame `target` holds. `false`, having
    /// done nothing, when it holds none. `gc`: the job is the collecting
    /// event loop's own, run straight from it (see `Interp::job_gc`), so the
    /// resumed body may collect.
    pub(crate) fn run_async_resume(
        &mut self,
        id: u16,
        target: Handle,
        value: NanBox,
        gc: bool,
    ) -> Result<bool, ExecError> {
        self.resume_async_target(target, id == N_ASYNC_RESUME_FULFILL, value, gc)
    }

    /// [`Self::run_async_resume`] with the settlement as `fulfilled`.
    pub(crate) fn resume_async_target(
        &mut self,
        target: Handle,
        fulfilled: bool,
        value: NanBox,
        gc: bool,
    ) -> Result<bool, ExecError> {
        let Some(frame) = self.async_frame_of(target) else {
            return Ok(false);
        };
        let Some(table) = self.vm_table.clone() else {
            return Ok(true);
        };
        let t = NanBox::handle(target.to_raw());
        match frame {
            Ok(state) => crate::nbvm::resume_vm_async(self, &table, t, state, fulfilled, value, gc),
            Err(()) => crate::nbvm::resume_vm_agen(self, &table, t, fulfilled, value, gc),
        }
        .map_err(super::vm_to_exec)?;
        Ok(true)
    }

    /// Runs the next queued promise reaction.
    pub(crate) fn run_one_microtask(&mut self) -> Result<(), ExecError> {
        // (Taken first: a job run from inside this one is never the loop's.)
        let gc = core::mem::take(&mut self.job_gc);
        let Some(job) = self.microtasks.pop_front() else {
            return Ok(());
        };
        // The job runs in the async context its reaction captured; the one
        // around it comes back after (also when a batch of resumptions the
        // job ran switched it, `VmHost::pop_job`).
        let outer = core::mem::replace(&mut self.async_context, job.ctx);
        // (Rooted meanwhile: the job may collect, and nothing else holds it.)
        let pinned = outer.as_handle().is_some();
        if pinned {
            self.async_saved.push(outer);
        }
        let hooked = self.promise_hook.is_some()
            && !job.resume
            && job.cap.is_none()
            && job.thenable.is_none()
            && self.realm.is_promise(job.result);
        let result = job.result;
        if hooked {
            self.emit_promise_hook("before", result, NanBox::undefined());
        }
        let r = self.run_dequeued(job, gc);
        if hooked {
            self.emit_promise_hook("after", result, NanBox::undefined());
        }
        if pinned {
            self.async_saved.pop();
        }
        self.async_context = outer;
        r
    }

    /// Calls the host's promise hook (see [`Ctx::set_promise_hook`]) with
    /// `event` for the promise `p`, unless it is running already. A throw
    /// from it is dropped.
    #[cold]
    #[inline(never)]
    pub(crate) fn emit_promise_hook(&mut self, event: &str, p: Handle, parent: NanBox) {
        if self.in_promise_hook {
            return;
        }
        let Some(f) = self.promise_hook.and_then(|i| self.realm.persistent(i)) else {
            return;
        };
        self.in_promise_hook = true;
        let e = self.new_str(event);
        let _ = self.call(f, &[e, NanBox::handle(p.to_raw()), parent]);
        self.in_promise_hook = false;
    }

    /// [`Self::run_one_microtask`]'s run of the dequeued `job` (`gc`: the
    /// collecting loop's).
    #[inline]
    fn run_dequeued(&mut self, job: Job, gc: bool) -> Result<(), ExecError> {
        // Await's reaction (which has no result capability): the resume of
        // the suspended frame, without the call machinery. A throw out of it
        // ends the job, as the ordinary path's settling of the reaction's
        // (unobservable) result does.
        if job.resume {
            let Some(target) = job.handler.as_handle().map(Handle::from_raw) else {
                return Ok(());
            };
            return match self.resume_async_target(target, job.fulfilled, job.value, gc) {
                Ok(_) | Err(ExecError::Throw(_)) => Ok(()),
                Err(other) => Err(other),
            };
        }
        if job.thenable.is_none()
            && !job.finally
            && job.cap.is_none()
            && let Some(h) = job.handler.as_handle().map(Handle::from_raw)
            && let Some((id, target)) = self.realm.bound_native_at(h)
            && matches!(id, N_ASYNC_RESUME_FULFILL | N_ASYNC_RESUME_REJECT)
        {
            match self.run_async_resume(id, target, job.value, gc) {
                Ok(true) | Err(ExecError::Throw(_)) => return Ok(()),
                Ok(false) => {}
                Err(other) => return Err(other),
            }
        }
        // An async module's continuation the collecting loop runs: the
        // module bodies it runs (its ancestors now unblocked) collect.
        #[cfg(all(feature = "module", feature = "std"))]
        if gc
            && job.thenable.is_none()
            && job.cap.is_none()
            && !job.finally
            && let Some(h) = job.handler.as_handle().map(Handle::from_raw)
            && let Some((id, state)) = self.realm.bound_native_at(h)
            && matches!(id, super::N_MODULE_FULFILLED | super::N_MODULE_REJECTED)
            && let Some(key) = self.realm.string_value(state)
        {
            let vals = [job.handler, job.value, NanBox::handle(job.result.to_raw())];
            self.with_module_body_gc(&vals, |this| {
                if id == super::N_MODULE_FULFILLED {
                    this.async_module_execution_fulfilled(&key);
                } else {
                    this.async_module_execution_rejected(&key, job.value);
                }
            });
            return self.job_settle(&job, NanBox::undefined(), true);
        }
        // The collecting loop's own job runs under a scope of the loop's,
        // over everything the job uses after its handler returns: a VM
        // handler may collect inside, a built-in continuation (an
        // `Array.fromAsync` step...) may open an active scope (see
        // `crate::realm::host_roots`).
        // (Only for a handler that can use it: a VM function, which may then
        // collect, an `Array.fromAsync` continuation, which steps the
        // iterator under a scope of its own, or a deferred dynamic import,
        // whose graph's bodies collect under one.)
        if gc
            && let Some(h) = job.handler.as_handle().map(Handle::from_raw)
            && (self.realm.is_vm_function(h)
                || self
                    .realm
                    .bound_native_at(h)
                    .is_some_and(|(id, _)| scoped_job_native(id)))
        {
            let u = NanBox::undefined();
            let (t0, t1) = job.thenable.unwrap_or((u, u));
            let (c0, c1) = job.cap.unwrap_or((u, u));
            let vals = [
                job.handler,
                job.value,
                NanBox::handle(job.result.to_raw()),
                t0,
                t1,
                c0,
                c1,
            ];
            let mut sc = self.root_scope_loop(&vals);
            return sc.run_job(&job);
        }
        self.run_job(&job)
    }

    /// [`Self::run_one_microtask`]'s run of the dequeued reaction `job`; its
    /// handler is called through `call_cb`.
    #[inline(always)]
    fn run_job(&mut self, job: &Job) -> Result<(), ExecError> {
        // PromiseResolveThenableJob: `handler` is the thenable's `then` method;
        // call `then.call(thenable, resolve, reject)`. A throw rejects via the
        // job's `reject` (the bound resolve/reject of `result`).
        if let Some((resolve, reject)) = job.thenable {
            // `PromiseResolveThenableJob` (25.6.2.2): the pair is a *fresh* set
            // of resolving functions with their own `[[AlreadyResolved]]` flag
            // (see `N_THENABLE_RESOLVE`); an abrupt `then` calls its reject,
            // a no-op once `then` has resolved.
            let args = [resolve, reject];
            if let Err(ExecError::Throw(e)) = self.call_cb(job.handler, job.value, &args) {
                self.call(reject, &[e])?;
            }
            return Ok(());
        }
        // A combinator's element function (`Promise.all` resolve element…):
        // its body, without the call machinery.
        if pall_lean_on()
            && !job.finally
            && let Some(h) = job.handler.as_handle().map(Handle::from_raw)
            && let Some((id, state)) = self.realm.bound_native_at(h)
            && let Some(r) = self.combinator_element(id, state, job.value)
        {
            return match r {
                Ok(v) => self.job_settle(job, v, true),
                Err(ExecError::Throw(e)) => self.job_settle(job, e, false),
                Err(other) => Err(other),
            };
        }
        if job.finally
            && job
                .handler
                .as_handle()
                .map(Handle::from_raw)
                .is_some_and(|h| self.is_callable(h))
        {
            // `finally`: run the callback (no args), then pass the original
            // value/rejection through (a throw from the callback overrides it).
            match self.call_cb(job.handler, NanBox::undefined(), &[]) {
                Ok(_) => {
                    if job.fulfilled {
                        self.job_settle(job, job.value, true)?;
                    } else {
                        self.job_settle(job, job.value, false)?;
                    }
                }
                Err(ExecError::Throw(e)) => self.job_settle(job, e, false)?,
                Err(other) => return Err(other),
            }
        } else if job
            .handler
            .as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.is_callable(h))
        {
            match self.call_cb(job.handler, NanBox::undefined(), &[job.value]) {
                Ok(v) => self.job_settle(job, v, true)?,
                Err(ExecError::Throw(e)) => self.job_settle(job, e, false)?,
                Err(other) => return Err(other),
            }
        } else if job.fulfilled {
            // Passthrough: settle with the same status/value.
            self.job_settle(job, job.value, true)?;
        } else {
            self.job_settle(job, job.value, false)?;
        }
        Ok(())
    }

    /// Hands a reaction job's outcome on: resolves (`ok`) or rejects the
    /// job's capability when it has one — a throw from its functions ends the
    /// job and is not reported further — else its `result` promise.
    fn job_settle(&mut self, job: &Job, v: NanBox, ok: bool) -> Result<(), ExecError> {
        match job.cap {
            Some((resolve, reject)) => match self.call(if ok { resolve } else { reject }, &[v]) {
                Ok(_) | Err(ExecError::Throw(_)) => Ok(()),
                Err(other) => Err(other),
            },
            None if ok => {
                self.resolve_with(job.result, v);
                Ok(())
            }
            None => {
                self.settle(job.result, v, false);
                Ok(())
            }
        }
    }

    /// `await value` — for a promise, drains microtasks until it settles (this
    /// model has no timers, so all promises settle via the queue), then yields
    /// its value or throws its rejection. A non-promise passes through.
    pub(crate) fn await_value(&mut self, value: NanBox) -> Result<NanBox, ExecError> {
        use crate::cell::PromiseStatus::{Fulfilled, Pending, Rejected};
        // `Await(value)` is `PromiseResolve(%Promise%, value)` then drive to
        // settlement. A real promise is awaited directly; a *thenable* (an object
        // with a callable `then`) is adopted — its `then` is called (one extra
        // tick) and we await the result; a primitive passes straight through. Only
        // objects are wrapped, so the common primitive await stays allocation-free.
        let promise = match value.as_handle().map(Handle::from_raw) {
            Some(h) if self.realm.is_promise(h) => h,
            // A potential thenable: PromiseResolve adopts it (reading `.then`
            // exactly once via `resolve_with`); a non-thenable object fulfills
            // synchronously, so this adds no microtask for the ordinary case.
            Some(_) => self.promise_resolve(value),
            None => return Ok(value), // a primitive
        };
        let status = |this: &Self| {
            this.realm
                .promise_state(promise)
                .map_or(Pending, |s| s.status)
        };
        // Make progress on the event loop until the promise settles: drain
        // microtasks first, then run a `setTimeout` macrotask if still pending (so an
        // `await` / `Promise.all` on a timer-backed promise observes its value).
        // (Job by job: the wait ends as soon as the promise settles.)
        let outer = core::mem::replace(&mut self.async_batch, false);
        let outer_gc = core::mem::replace(&mut self.async_batch_gc, false);
        let mut r = Ok(());
        while r.is_ok()
            && status(self) == Pending
            && (!self.microtasks.is_empty() || !self.macrotasks.is_empty())
        {
            r = if self.microtasks.is_empty() {
                self.run_one_macrotask()
            } else {
                self.run_one_microtask()
            };
        }
        self.async_batch = outer;
        self.async_batch_gc = outer_gc;
        r?;
        match self
            .realm
            .promise_state(promise)
            .map(|s| (s.status, s.value))
        {
            Some((Fulfilled, v)) => Ok(v),
            Some((Rejected, v)) => {
                // Awaited: the rejection is handled here.
                self.mark_promise_handled(promise);
                Err(ExecError::Throw(v))
            }
            _ => Ok(NanBox::undefined()), // never settles
        }
    }

    /// Records a rejection-tracker event for `promise` (`handled`: a handler
    /// was added to an already rejected promise; otherwise it was rejected
    /// with none).
    fn track_rejection(&mut self, promise: Handle, handled: bool) {
        if self.rejection_tracker.is_none() {
            return;
        }
        let idx = self.realm.persist(NanBox::handle(promise.to_raw()));
        // (A rejection's async context, for the host: Node's domains.)
        let ctx = self.async_context;
        let ctx = (!handled && !ctx.is_undefined()).then(|| self.realm.persist(ctx));
        if let Some(t) = self.rejection_tracker.as_mut() {
            t.push((idx, handled, ctx));
        }
    }

    /// Sets `promise`'s `[[PromiseIsHandled]]` for an engine path that
    /// consumes a rejection directly (a synchronous wait, a module's
    /// evaluation promise), telling the rejection tracker if it was rejected.
    pub(crate) fn mark_promise_handled(&mut self, promise: Handle) {
        use crate::cell::PromiseStatus::Rejected;
        let Some(s) = self.realm.promise_state_mut(promise) else {
            return;
        };
        if core::mem::replace(&mut s.is_handled, true) {
            return;
        }
        if s.status == Rejected && self.rejection_tracker.is_some() {
            self.track_rejection(promise, true);
        }
    }

    /// `NewPromiseCapability(C)` — produces `{ promise, resolve, reject }` where
    /// `promise` is `new C(executor)` and `executor(resolve, reject)` captured the
    /// pair. For the intrinsic `%Promise%` this is the fast path (a fresh promise
    /// plus its bound resolve/reject natives); for any other constructor `C` it
    /// runs the full spec algorithm so a subclass / custom thenable participates.
    ///
    /// `C` must be a constructor (else a `TypeError`); the executor must be called
    /// exactly once with two callable arguments (else a `TypeError`).
    pub(crate) fn new_promise_capability(
        &mut self,
        c: NanBox,
    ) -> Result<PromiseCapability, ExecError> {
        // Fast path: `C` is the realm's own `Promise` constructor.
        if self.intrinsic_global("Promise").and_then(|v| v.as_handle()) == c.as_handle() {
            let promise = self.fresh_promise();
            let resolve = self.realm.new_bound_native(N_RESOLVE, promise);
            let reject = self.realm.new_bound_native(N_REJECT, promise);
            // A Promise resolve/reject function has `length: 1`, `name: ""`.
            self.install_fn_name_length(resolve, "", 1);
            self.install_fn_name_length(reject, "", 1);
            return Ok(PromiseCapability {
                promise: NanBox::handle(promise.to_raw()),
                resolve: NanBox::handle(resolve.to_raw()),
                reject: NanBox::handle(reject.to_raw()),
            });
        }
        // `C` must be a constructor.
        if !self.is_constructor(c) {
            return Err(self.type_error("Promise capability requires a constructor"));
        }
        // Build a GetCapabilitiesExecutor bound to a fresh state object, then
        // `new C(executor)`. The executor stores `(resolve, reject)` into the state.
        let state = self.realm.new_object();
        let executor = self
            .realm
            .new_bound_native(N_PROMISE_CAPABILITY_EXECUTOR, state);
        // GetCapabilitiesExecutor is an anonymous function of length 2.
        self.install_fn_name_length(executor, "", 2);
        let promise = self.construct(c, &[NanBox::handle(executor.to_raw())])?;
        let resolve = self
            .realm
            .get_property(state, PCAP_RESOLVE)
            .unwrap_or(NanBox::undefined());
        let reject = self
            .realm
            .get_property(state, PCAP_REJECT)
            .unwrap_or(NanBox::undefined());
        // The executor must have set both to callable values (10.2.x: a capability
        // whose resolve/reject is not callable is a TypeError).
        if !self.is_callable_value(resolve) || !self.is_callable_value(reject) {
            return Err(self.type_error("Promise resolve or reject function is not callable"));
        }
        Ok(PromiseCapability {
            promise,
            resolve,
            reject,
        })
    }

    /// Calls a capability's resolve/reject with `arg`.
    pub(crate) fn capability_resolve(
        &mut self,
        cap: &PromiseCapability,
        arg: NanBox,
    ) -> Result<(), ExecError> {
        self.call(cap.resolve, &[arg])?;
        Ok(())
    }
    pub(crate) fn capability_reject(
        &mut self,
        cap: &PromiseCapability,
        arg: NanBox,
    ) -> Result<(), ExecError> {
        self.call(cap.reject, &[arg])?;
        Ok(())
    }

    /// `Invoke(promise, "then", [onFulfilled, onRejected])` — the spec hook used
    /// by the combinators (so a subclassed/foreign promise's own `then` runs).
    pub(crate) fn invoke_then(
        &mut self,
        promise: NanBox,
        on_f: NanBox,
        on_r: NanBox,
    ) -> Result<(), ExecError> {
        let Some(h) = promise.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Promise.then called on a non-object"));
        };
        // (`then` read without running code, and the intrinsic: its call.)
        if self.has_intrinsic_then(h) {
            self.perform_promise_then_method(h, on_f, on_r)?;
            return Ok(());
        }
        let then = self.read_member(h, "then")?;
        self.call_with_this(then, promise, &[on_f, on_r])?;
        Ok(())
    }

    // --- Promise combinators (spec-faithful: NewPromiseCapability + per-element
    // resolve closures + Invoke(C,"resolve")/Invoke(p,"then")). ---

    /// Reads `Get(C, "resolve")` and requires it callable (else a `TypeError`).
    /// Shared by every combinator (PerformPromiseAll step "Let promiseResolve …").
    fn combinator_resolve_fn(&mut self, c: NanBox) -> Result<NanBox, ExecError> {
        let Some(ch) = c.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Promise combinator called on a non-object"));
        };
        let resolve = self.read_member(ch, "resolve")?;
        if !self.is_callable_value(resolve) {
            return Err(self.type_error("Promise.resolve is not a function"));
        }
        Ok(resolve)
    }

    /// Allocates a per-element state object holding the shared accounting (a
    /// remaining-count cell, the values/result container, the capability) plus this
    /// element's index. `extra` keys (e.g. an errors array) are added by the caller.
    fn combinator_state(
        &mut self,
        remaining: Handle,
        container: NanBox,
        cap: &PromiseCapability,
        index: NanBox,
    ) -> Handle {
        // (Slots `PCOMB_*`.)
        self.realm.new_array(alloc::vec![
            NanBox::handle(remaining.to_raw()),
            container,
            cap.promise,
            cap.resolve,
            cap.reject,
            index,
            NanBox::boolean(false),
        ])
    }

    /// Slot `i` (`PCOMB_*`) of an element state.
    fn state_slot(&self, state: Handle, i: usize) -> NanBox {
        self.realm
            .array_elements(state)
            .and_then(|e| e.get(i).copied())
            .unwrap_or(NanBox::undefined())
    }

    /// Builds a combinator resolve/reject element function (a bound native over the
    /// element `state`), with the spec-mandated `length: 1` and `name: ""` own
    /// properties (a Promise resolve/reject function has length 1).
    fn make_element_fn(&mut self, id: u16, state: Handle) -> NanBox {
        let f = self.realm.new_bound_native(id, state);
        self.install_fn_name_length(f, "", 1);
        NanBox::handle(f.to_raw())
    }

    /// A mutable single-element "remaining count" cell (a one-element array used as
    /// a boxed integer the element closures share and decrement).
    fn count_cell(&mut self, initial: f64) -> Handle {
        self.realm.new_array(alloc::vec![NanBox::number(initial)])
    }
    fn cell_get(&mut self, cell: Handle) -> f64 {
        self.realm.get_element(cell, 0).as_number().unwrap_or(0.0)
    }
    fn cell_set(&mut self, cell: Handle, v: f64) {
        if pall_lean_on() {
            self.realm.internal_array_set(cell, 0, NanBox::number(v));
        } else {
            self.realm.set_element(cell, 0, NanBox::number(v));
        }
    }

    /// The call of the combinator element function `id` (bound to `state`)
    /// with `value` while one realm exists: its body. `None` for another
    /// function.
    fn combinator_element(
        &mut self,
        id: u16,
        state: Handle,
        value: NanBox,
    ) -> Option<Result<NanBox, ExecError>> {
        if !self.in_main_realm(None) {
            return None;
        }
        Some(match id {
            N_PROMISE_ALL_ELEMENT => self.promise_all_element(state, value),
            N_PROMISE_ALLSETTLED_FULFILL => self.promise_allsettled_element(state, value, true),
            N_PROMISE_ALLSETTLED_REJECT => self.promise_allsettled_element(state, value, false),
            N_PROMISE_ANY_ELEMENT => self.promise_any_element(state, value),
            _ => return None,
        })
    }

    /// Reads the shared parts of an element-state object.
    fn state_parts(&mut self, state: Handle) -> (Handle, NanBox, PromiseCapability, usize) {
        // (Every slot from one look at the state's elements.)
        if pall_lean_on()
            && let Some(e) = self.realm.array_elements(state)
            && e.len() > PCOMB_INDEX
            && let Some(remaining) = e[PCOMB_REMAINING].as_handle().map(Handle::from_raw)
        {
            let cap = PromiseCapability {
                promise: e[PCOMB_CAP],
                resolve: e[PCOMB_RESOLVE],
                reject: e[PCOMB_REJECT],
            };
            let index = e[PCOMB_INDEX].as_number().unwrap_or(0.0) as usize;
            return (remaining, e[PCOMB_VALUES], cap, index);
        }
        let remaining = self
            .state_slot(state, PCOMB_REMAINING)
            .as_handle()
            .map(Handle::from_raw)
            .expect("remaining cell");
        let container = self.state_slot(state, PCOMB_VALUES);
        let cap = PromiseCapability {
            promise: self.state_slot(state, PCOMB_CAP),
            resolve: self.state_slot(state, PCOMB_RESOLVE),
            reject: self.state_slot(state, PCOMB_REJECT),
        };
        let index = self
            .state_slot(state, PCOMB_INDEX)
            .as_number()
            .unwrap_or(0.0) as usize;
        (remaining, container, cap, index)
    }

    /// Whether the element closure at `state` has already been called (each
    /// resolve/reject element function runs its body at most once).
    fn element_already_called(&mut self, state: Handle) -> bool {
        if self.state_slot(state, PCOMB_CALLED).as_boolean() == Some(true) {
            return true;
        }
        if pall_lean_on() {
            self.realm
                .internal_array_set(state, PCOMB_CALLED, NanBox::boolean(true));
        } else {
            self.realm
                .set_element(state, PCOMB_CALLED, NanBox::boolean(true));
        }
        false
    }

    /// `Promise.all` Resolve Element.
    pub(crate) fn promise_all_element(
        &mut self,
        state: Handle,
        value: NanBox,
    ) -> Result<NanBox, ExecError> {
        if self.element_already_called(state) {
            return Ok(NanBox::undefined());
        }
        let (remaining, container, cap, index) = self.state_parts(state);
        if let Some(arr) = container.as_handle().map(Handle::from_raw) {
            if pall_lean_on() {
                self.realm.internal_array_set(arr, index, value);
            } else {
                self.realm.set_element(arr, index, value);
            }
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(&cap, container)?;
        }
        Ok(NanBox::undefined())
    }

    /// `Promise.allSettled` Resolve/Reject Element (`fulfilled` selects which).
    pub(crate) fn promise_allsettled_element(
        &mut self,
        state: Handle,
        value: NanBox,
        fulfilled: bool,
    ) -> Result<NanBox, ExecError> {
        if self.element_already_called(state) {
            return Ok(NanBox::undefined());
        }
        let (remaining, container, cap, index) = self.state_parts(state);
        let obj = self.realm.new_object();
        if fulfilled {
            let s = self.new_str("fulfilled");
            self.realm.set_property(obj, "status", s);
            self.realm.set_property(obj, "value", value);
        } else {
            let s = self.new_str("rejected");
            self.realm.set_property(obj, "status", s);
            self.realm.set_property(obj, "reason", value);
        }
        if let Some(arr) = container.as_handle().map(Handle::from_raw) {
            self.realm
                .set_element(arr, index, NanBox::handle(obj.to_raw()));
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(&cap, container)?;
        }
        Ok(NanBox::undefined())
    }

    /// `Promise.any` Reject Element.
    pub(crate) fn promise_any_element(
        &mut self,
        state: Handle,
        reason: NanBox,
    ) -> Result<NanBox, ExecError> {
        if self.element_already_called(state) {
            return Ok(NanBox::undefined());
        }
        let (remaining, container, cap, index) = self.state_parts(state);
        // `container` is the errors array for `any`.
        if let Some(arr) = container.as_handle().map(Handle::from_raw) {
            self.realm.set_element(arr, index, reason);
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            let agg = self.make_aggregate_error(container);
            self.capability_reject(&cap, agg)?;
        }
        Ok(NanBox::undefined())
    }

    /// `Promise.allKeyed` Resolve Element: stores `value` at the captured key of
    /// the result object (pre-created, so order is preserved).
    pub(crate) fn promise_all_keyed_element(
        &mut self,
        state: Handle,
        value: NanBox,
    ) -> Result<NanBox, ExecError> {
        if self.element_already_called(state) {
            return Ok(NanBox::undefined());
        }
        let (remaining, container, cap, _) = self.state_parts(state);
        let key = self.state_slot(state, PCOMB_INDEX);
        if let Some(obj) = container.as_handle().map(Handle::from_raw) {
            let name = self.member_key(key);
            self.set_or_throw(obj, key, &name, value)?;
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(&cap, container)?;
        }
        Ok(NanBox::undefined())
    }

    /// `Promise.allSettledKeyed` Fulfill / Reject Element: stores a
    /// `{status, value|reason}` record at the captured key.
    pub(crate) fn promise_allsettled_keyed_element(
        &mut self,
        state: Handle,
        value: NanBox,
        fulfilled: bool,
    ) -> Result<NanBox, ExecError> {
        if self.element_already_called(state) {
            return Ok(NanBox::undefined());
        }
        let (remaining, container, cap, _) = self.state_parts(state);
        let key = self.state_slot(state, PCOMB_INDEX);
        let record = self.realm.new_object();
        if fulfilled {
            let s = self.new_str("fulfilled");
            self.realm.set_property(record, "status", s);
            self.realm.set_property(record, "value", value);
        } else {
            let s = self.new_str("rejected");
            self.realm.set_property(record, "status", s);
            self.realm.set_property(record, "reason", value);
        }
        if let Some(obj) = container.as_handle().map(Handle::from_raw) {
            let name = self.member_key(key);
            self.set_or_throw(obj, key, &name, NanBox::handle(record.to_raw()))?;
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(&cap, container)?;
        }
        Ok(NanBox::undefined())
    }

    /// Builds an `AggregateError` whose `errors` is `errors_arr`.
    fn make_aggregate_error(&mut self, errors_arr: NanBox) -> NanBox {
        let msg = self.new_str("All promises were rejected");
        // Use the realm's AggregateError constructor when present so the prototype
        // chain and `instanceof AggregateError` are correct.
        if let Some(ctor) = self.intrinsic_global("AggregateError") {
            let empty = self.realm.new_array(Vec::new());
            if let Ok(e) = self.construct(ctor, &[NanBox::handle(empty.to_raw()), msg]) {
                if let Some(eh) = e.as_handle().map(Handle::from_raw) {
                    self.realm.set_property(eh, "errors", errors_arr);
                }
                return e;
            }
        }
        let agg = self.realm.new_object();
        let name = self.new_str("AggregateError");
        self.realm.set_property(agg, "name", name);
        let msg = self.new_str("All promises were rejected");
        self.realm.set_property(agg, "message", msg);
        self.realm.set_property(agg, "errors", errors_arr);
        NanBox::handle(agg.to_raw())
    }

    /// `Promise.all(iterable)` (this = `C`).
    pub(crate) fn perform_promise_all(
        &mut self,
        c: NanBox,
        iterable: NanBox,
    ) -> Result<NanBox, ExecError> {
        let cap = self.new_promise_capability(c)?;
        let result = self.perform_promise_all_inner(c, iterable, &cap, false);
        self.finish_combinator(cap, result)
    }

    /// `Promise.allSettled(iterable)` (this = `C`).
    pub(crate) fn perform_promise_all_settled(
        &mut self,
        c: NanBox,
        iterable: NanBox,
    ) -> Result<NanBox, ExecError> {
        let cap = self.new_promise_capability(c)?;
        let result = self.perform_promise_all_inner(c, iterable, &cap, true);
        self.finish_combinator(cap, result)
    }

    /// `Promise.allKeyed(obj)` / `Promise.allSettledKeyed(obj)` (this = `C`) —
    /// the *await-dictionary* proposal. Like `all` / `allSettled`, but the input
    /// is an object whose own *enumerable* keys (String then Symbol, in
    /// `[[OwnPropertyKeys]]` order) name the results: the returned promise
    /// fulfils with a **null-prototype** object carrying the same keys.
    pub(crate) fn perform_promise_all_keyed(
        &mut self,
        c: NanBox,
        obj: NanBox,
        settled: bool,
    ) -> Result<NanBox, ExecError> {
        let cap = self.new_promise_capability(c)?;
        let result = self.perform_promise_all_keyed_inner(c, obj, &cap, settled);
        self.finish_combinator(cap, result)
    }

    fn perform_promise_all_keyed_inner(
        &mut self,
        c: NanBox,
        obj: NanBox,
        cap: &PromiseCapability,
        settled: bool,
    ) -> Result<NanBox, ExecError> {
        let promise_resolve = self.combinator_resolve_fn(c)?;
        if !self.is_object_value(obj) {
            return Err(self.type_error("Promise.allKeyed called on a non-object"));
        }
        let oh = obj.as_handle().map(Handle::from_raw).unwrap();
        // `[[OwnPropertyKeys]]` (String then Symbol order; a proxy `ownKeys` trap
        // is honored), then `[[GetOwnProperty]]` per key — skip a key reported
        // absent or non-enumerable.
        let mut entries: Vec<(NanBox, String)> = Vec::new();
        for key in self.own_property_keys_values(oh)? {
            let name = self.member_key(key);
            let desc = self.descriptor_of(oh, &name)?;
            if matches!(desc.unpack(), Unpacked::Undefined) {
                continue;
            }
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                .is_some_and(|v| self.realm.truthy(v));
            if enumerable {
                entries.push((key, name));
            }
        }
        // The result is a fresh null-prototype object. Pre-create every key (in
        // input order) so a later out-of-order settlement updates the value in
        // place without disturbing key order.
        let result = self.realm.new_object_with_proto(None);
        let result_box = NanBox::handle(result.to_raw());
        for (key, name) in &entries {
            self.set_or_throw(result, *key, name, NanBox::undefined())?;
        }
        let remaining = self.count_cell((entries.len() + 1) as f64);
        for (key, name) in entries {
            let value = self.read_member(oh, &name)?;
            let next = self.call_with_this(promise_resolve, c, &[value])?;
            let state = self.combinator_state(remaining, result_box, cap, key);
            if settled {
                let on_f = self.make_element_fn(N_PROMISE_ALLSETTLEDKEYED_FULFILL, state);
                let on_r = self.make_element_fn(N_PROMISE_ALLSETTLEDKEYED_REJECT, state);
                self.invoke_then(next, on_f, on_r)?;
            } else {
                let on_f = self.make_element_fn(N_PROMISE_ALLKEYED_ELEMENT, state);
                self.invoke_then(next, on_f, cap.reject)?;
            }
        }
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(cap, result_box)?;
        }
        Ok(cap.promise)
    }

    /// Shared `all` / `allSettled` body. On an abrupt completion the caller
    /// rejects the capability (IfAbruptRejectPromise).
    fn perform_promise_all_inner(
        &mut self,
        c: NanBox,
        iterable: NanBox,
        cap: &PromiseCapability,
        settled: bool,
    ) -> Result<NanBox, ExecError> {
        let promise_resolve = self.combinator_resolve_fn(c)?;
        // Iterate LAZILY (spec PerformPromiseAll): the per-element `promiseResolve`
        // call and `then` invocation are interleaved with `IteratorStep`, so an
        // abrupt completion there must `IteratorClose` the still-open iterator.
        let values = self.realm.new_array(alloc::vec![]);
        let values_box = NanBox::handle(values.to_raw());
        let remaining = self.count_cell(1.0);
        // A plain array iterated by the built-in iterator: its steps by index
        // (the iterator object is made only to close it).
        if let Some(arr) = iterable.as_handle().map(Handle::from_raw)
            && crate::nbvm::array_iteration_is_plain(&mut self.realm, iterable)
        {
            // (`c` and `promiseResolve` are the same for every element, and
            // being the intrinsics depends on nothing user code can change.)
            let intrinsic_resolve = pall_lean_on().then(|| {
                self.is_intrinsic_promise_ctor(c)
                    && self.is_intrinsic_promise_resolve(promise_resolve)
            });
            let mut i = 0usize;
            while let Some(len) = self.realm.array_length(arr)
                && i < len
            {
                let item = self.get_index(arr, i)?;
                if pall_lean_on() {
                    self.realm
                        .internal_array_set(values, i, NanBox::undefined());
                } else {
                    self.realm.set_element(values, i, NanBox::undefined());
                }
                let cur = self.cell_get(remaining);
                self.cell_set(remaining, cur + 1.0);
                let step = self.perform_promise_all_element(
                    c,
                    promise_resolve,
                    item,
                    remaining,
                    values_box,
                    cap,
                    i,
                    settled,
                    intrinsic_resolve,
                );
                if let Err(e) = step {
                    // IteratorClose of the iterator this stood in for, past
                    // the element just taken.
                    let it = self.make_live_array_iterator(arr, 1);
                    if let Some(ih) = it.as_handle().map(Handle::from_raw) {
                        self.realm
                            .set_hidden_property(ih, GEN_IDX, NanBox::number((i + 1) as f64));
                        let _ = self.iterator_close(ih);
                    }
                    return Err(e);
                }
                i += 1;
            }
            let n = self.cell_get(remaining) - 1.0;
            self.cell_set(remaining, n);
            if n == 0.0 {
                self.capability_resolve(cap, values_box)?;
            }
            return Ok(cap.promise);
        }
        let it = self.get_iter_object(iterable)?;
        let next_m = self.read_member(it, "next")?;
        // The combinator's state and the iterator record are rooted across
        // each step (see `host_roots`).
        let mut sc = self.root_scope(&[
            c,
            iterable,
            promise_resolve,
            values_box,
            NanBox::handle(remaining.to_raw()),
            cap.promise,
            cap.resolve,
            cap.reject,
            NanBox::handle(it.to_raw()),
            next_m,
        ]);
        let mut i = 0usize;
        while let Some(item) = sc.step(it, next_m)? {
            sc.realm.set_element(values, i, NanBox::undefined());
            let cur = sc.cell_get(remaining);
            sc.cell_set(remaining, cur + 1.0);
            let step = sc.perform_promise_all_element(
                c,
                promise_resolve,
                item,
                remaining,
                values_box,
                cap,
                i,
                settled,
                None,
            );
            if let Err(e) = step {
                let _ = sc.iterator_close(it);
                return Err(e);
            }
            i += 1;
        }
        drop(sc);
        // Decrement the initial +1: if every input already settled synchronously
        // (count back to 0) resolve now.
        let n = self.cell_get(remaining) - 1.0;
        self.cell_set(remaining, n);
        if n == 0.0 {
            self.capability_resolve(cap, values_box)?;
        }
        Ok(cap.promise)
    }

    /// One element of `all`/`allSettled`: `promiseResolve(item)` then subscribe the
    /// element resolve/reject functions. Split out so the iterator can be closed on
    /// an abrupt completion here.
    #[allow(clippy::too_many_arguments)]
    fn perform_promise_all_element(
        &mut self,
        c: NanBox,
        promise_resolve: NanBox,
        item: NanBox,
        remaining: Handle,
        values_box: NanBox,
        cap: &PromiseCapability,
        i: usize,
        settled: bool,
        intrinsic_resolve: Option<bool>,
    ) -> Result<(), ExecError> {
        // (`%Promise%.resolve` of `%Promise%`: PromiseResolve itself. The
        // caller may have found that out once for every element.)
        let intrinsic = match intrinsic_resolve {
            Some(b) => b,
            None => {
                self.is_intrinsic_promise_ctor(c)
                    && self.is_intrinsic_promise_resolve(promise_resolve)
            }
        };
        let next = if intrinsic {
            NanBox::handle(self.promise_resolve_checked(item)?.to_raw())
        } else {
            self.call_with_this(promise_resolve, c, &[item])?
        };
        let state = self.combinator_state(remaining, values_box, cap, NanBox::number(i as f64));
        // `Invoke(next, "then", …)` of a plain promise whose `then` is the
        // intrinsic and whose species is `%Promise%`: PerformPromiseThen,
        // whose derived promise nothing can reach, so none is made (the
        // reaction's result is the element function, whose settling is a
        // no-op); and as the element functions reach no code but the
        // reaction job's, they get no `length` / `name` either.
        if let Some(h) = next
            .as_handle()
            .map(Handle::from_raw)
            .filter(|h| pall_lean_on() && self.has_intrinsic_then(*h))
            .filter(|h| self.promise_species_fast(*h).is_some())
        {
            let (fid, rid) = if settled {
                (N_PROMISE_ALLSETTLED_FULFILL, N_PROMISE_ALLSETTLED_REJECT)
            } else {
                (N_PROMISE_ALL_ELEMENT, 0)
            };
            let on_f = self.realm.new_bound_native(fid, state);
            let on_r = if settled {
                NanBox::handle(self.realm.new_bound_native(rid, state).to_raw())
            } else {
                cap.reject
            };
            self.register_await_reaction(h, NanBox::handle(on_f.to_raw()), on_r, on_f, false);
            return Ok(());
        }
        if settled {
            let on_f = self.make_element_fn(N_PROMISE_ALLSETTLED_FULFILL, state);
            let on_r = self.make_element_fn(N_PROMISE_ALLSETTLED_REJECT, state);
            self.invoke_then(next, on_f, on_r)?;
        } else {
            let on_f = self.make_element_fn(N_PROMISE_ALL_ELEMENT, state);
            self.invoke_then(next, on_f, cap.reject)?;
        }
        Ok(())
    }

    /// `Promise.race(iterable)` (this = `C`).
    pub(crate) fn perform_promise_race(
        &mut self,
        c: NanBox,
        iterable: NanBox,
    ) -> Result<NanBox, ExecError> {
        let cap = self.new_promise_capability(c)?;
        let result = self.perform_promise_race_inner(c, iterable, &cap);
        self.finish_combinator(cap, result)
    }

    fn perform_promise_race_inner(
        &mut self,
        c: NanBox,
        iterable: NanBox,
        cap: &PromiseCapability,
    ) -> Result<NanBox, ExecError> {
        let promise_resolve = self.combinator_resolve_fn(c)?;
        // A plain array iterated by the built-in iterator: its steps by index
        // (the iterator object is made only to close it), as `all` takes it.
        if pall_lean_on()
            && let Some(arr) = iterable.as_handle().map(Handle::from_raw)
            && crate::nbvm::array_iteration_is_plain(&mut self.realm, iterable)
        {
            let intrinsic = self.is_intrinsic_promise_ctor(c)
                && self.is_intrinsic_promise_resolve(promise_resolve);
            let mut i = 0usize;
            while let Some(len) = self.realm.array_length(arr)
                && i < len
            {
                let item = self.get_index(arr, i)?;
                let step = if intrinsic {
                    self.perform_promise_race_element_lean(item, cap)
                } else {
                    self.perform_promise_race_element(c, promise_resolve, item, cap)
                };
                if let Err(e) = step {
                    // IteratorClose of the iterator this stood in for, past
                    // the element just taken.
                    let it = self.make_live_array_iterator(arr, 1);
                    if let Some(ih) = it.as_handle().map(Handle::from_raw) {
                        self.realm
                            .set_hidden_property(ih, GEN_IDX, NanBox::number((i + 1) as f64));
                        let _ = self.iterator_close(ih);
                    }
                    return Err(e);
                }
                i += 1;
            }
            return Ok(cap.promise);
        }
        // Lazy iteration + IteratorClose on an abrupt `promiseResolve`/`then`.
        let it = self.get_iter_object(iterable)?;
        let next_m = self.read_member(it, "next")?;
        // The combinator's state and the iterator record are rooted across
        // each step (see `host_roots`).
        let mut sc = self.root_scope(&[
            c,
            iterable,
            promise_resolve,
            cap.promise,
            cap.resolve,
            cap.reject,
            NanBox::handle(it.to_raw()),
            next_m,
        ]);
        while let Some(item) = sc.step(it, next_m)? {
            if let Err(e) = sc.perform_promise_race_element(c, promise_resolve, item, cap) {
                let _ = sc.iterator_close(it);
                return Err(e);
            }
        }
        Ok(cap.promise)
    }

    /// One element of `race`: `promiseResolve(item)` then forward directly to the
    /// capability's resolve/reject (the first to settle wins).
    fn perform_promise_race_element(
        &mut self,
        c: NanBox,
        promise_resolve: NanBox,
        item: NanBox,
        cap: &PromiseCapability,
    ) -> Result<(), ExecError> {
        let next = self.call_with_this(promise_resolve, c, &[item])?;
        self.invoke_then(next, cap.resolve, cap.reject)?;
        Ok(())
    }

    /// [`perform_promise_race_element`](Self::perform_promise_race_element)
    /// with `C` = `%Promise%` and `promiseResolve` its intrinsic
    /// `Promise.resolve` (PromiseResolve itself). `Invoke(next, "then", …)` of
    /// a plain promise whose `then` is the intrinsic and whose species is
    /// `%Promise%` is PerformPromiseThen, whose derived promise nothing can
    /// reach (the capability's resolving functions never throw), so none is
    /// made: the reaction's result is a sink that is not a promise (the
    /// resolve function itself), whose settling is a no-op.
    fn perform_promise_race_element_lean(
        &mut self,
        item: NanBox,
        cap: &PromiseCapability,
    ) -> Result<(), ExecError> {
        let next = NanBox::handle(self.promise_resolve_checked(item)?.to_raw());
        if let Some(h) = next
            .as_handle()
            .map(Handle::from_raw)
            .filter(|h| self.has_intrinsic_then(*h))
            .filter(|h| self.promise_species_fast(*h).is_some())
            && let Some(sink) = cap
                .resolve
                .as_handle()
                .map(Handle::from_raw)
                .filter(|s| !self.realm.is_promise(*s))
        {
            self.register_await_reaction(h, cap.resolve, cap.reject, sink, false);
            return Ok(());
        }
        self.invoke_then(next, cap.resolve, cap.reject)
    }

    /// `Promise.any(iterable)` (this = `C`).
    pub(crate) fn perform_promise_any(
        &mut self,
        c: NanBox,
        iterable: NanBox,
    ) -> Result<NanBox, ExecError> {
        let cap = self.new_promise_capability(c)?;
        let result = self.perform_promise_any_inner(c, iterable, &cap);
        self.finish_combinator(cap, result)
    }

    fn perform_promise_any_inner(
        &mut self,
        c: NanBox,
        iterable: NanBox,
        cap: &PromiseCapability,
    ) -> Result<NanBox, ExecError> {
        let promise_resolve = self.combinator_resolve_fn(c)?;
        // Lazy iteration + IteratorClose on an abrupt `promiseResolve`/`then`.
        let errors = self.realm.new_array(alloc::vec![]);
        let errors_box = NanBox::handle(errors.to_raw());
        let remaining = self.count_cell(1.0);
        let it = self.get_iter_object(iterable)?;
        let next_m = self.read_member(it, "next")?;
        // The combinator's state and the iterator record are rooted across
        // each step (see `host_roots`).
        let mut sc = self.root_scope(&[
            c,
            iterable,
            promise_resolve,
            errors_box,
            NanBox::handle(remaining.to_raw()),
            cap.promise,
            cap.resolve,
            cap.reject,
            NanBox::handle(it.to_raw()),
            next_m,
        ]);
        let mut i = 0usize;
        while let Some(item) = sc.step(it, next_m)? {
            sc.realm.set_element(errors, i, NanBox::undefined());
            let cur = sc.cell_get(remaining);
            sc.cell_set(remaining, cur + 1.0);
            let step = sc.perform_promise_any_element(
                c,
                promise_resolve,
                item,
                remaining,
                errors_box,
                cap,
                i,
            );
            if let Err(e) = step {
                let _ = sc.iterator_close(it);
                return Err(e);
            }
            i += 1;
        }
        let n = sc.cell_get(remaining) - 1.0;
        sc.cell_set(remaining, n);
        if n == 0.0 {
            let agg = sc.make_aggregate_error(errors_box);
            sc.capability_reject(cap, agg)?;
        }
        Ok(cap.promise)
    }

    /// One element of `any`: `promiseResolve(item)` then subscribe fulfillment to
    /// the capability resolve (first wins) and rejection to the any-element fn.
    #[allow(clippy::too_many_arguments)]
    fn perform_promise_any_element(
        &mut self,
        c: NanBox,
        promise_resolve: NanBox,
        item: NanBox,
        remaining: Handle,
        errors_box: NanBox,
        cap: &PromiseCapability,
        i: usize,
    ) -> Result<(), ExecError> {
        let next = self.call_with_this(promise_resolve, c, &[item])?;
        let state = self.combinator_state(remaining, errors_box, cap, NanBox::number(i as f64));
        let on_r = self.make_element_fn(N_PROMISE_ANY_ELEMENT, state);
        self.invoke_then(next, cap.resolve, on_r)?;
        Ok(())
    }

    /// `Promise.prototype.finally(onFinally)` — species-aware. When `onFinally`
    /// is not callable the call degenerates to `then(onFinally, onFinally)`. When
    /// it is callable, two thunks (Then Finally / Catch Finally) run it on either
    /// settlement and then re-thread the original value/reason through
    /// `C.resolve(result).then(valueThunk)`.
    pub(crate) fn promise_finally(
        &mut self,
        handle: Handle,
        recv: NanBox,
        on_finally: NanBox,
    ) -> Result<NanBox, ExecError> {
        // `this` must be an Object (the spec's RequireInternalSlot-free `finally`
        // still does `Let C = SpeciesConstructor(promise, %Promise%)`, which reads
        // `promise.constructor` and so needs an object receiver).
        if !self.is_object_value(recv) {
            return Err(self.type_error("Promise.prototype.finally called on a non-object"));
        }
        let c = self.promise_species_constructor(handle)?;
        let then = self.read_member(handle, "then")?;
        if !self.is_callable_value(on_finally) {
            // Non-callable: pass it through as both handlers.
            return self.call_with_this(then, recv, &[on_finally, on_finally]);
        }
        // Build the two finally closures over a shared state (onFinally + C).
        let state = self.realm.new_object();
        self.realm
            .set_hidden_property(state, PFIN_ONFINALLY, on_finally);
        self.realm.set_hidden_property(state, PFIN_CTOR, c);
        let then_finally = self.realm.new_bound_native(N_PROMISE_THEN_FINALLY, state);
        let catch_finally = self.realm.new_bound_native(N_PROMISE_CATCH_FINALLY, state);
        self.install_fn_name_length(then_finally, "", 1);
        self.install_fn_name_length(catch_finally, "", 1);
        self.call_with_this(
            then,
            recv,
            &[
                NanBox::handle(then_finally.to_raw()),
                NanBox::handle(catch_finally.to_raw()),
            ],
        )
    }

    /// A `finally` Then/Catch closure body: run `onFinally()`, then build
    /// `promise = C.resolve(result)` and return `promise.then(valueThunk)`
    /// (`thenmode` selects whether the thunk returns the value or re-throws it).
    pub(crate) fn promise_finally_thunk(
        &mut self,
        state: Handle,
        value: NanBox,
        then_mode: bool,
    ) -> Result<NanBox, ExecError> {
        let on_finally = self
            .realm
            .get_property(state, PFIN_ONFINALLY)
            .unwrap_or(NanBox::undefined());
        let c = self
            .realm
            .get_property(state, PFIN_CTOR)
            .unwrap_or(NanBox::undefined());
        let result = self.call(on_finally, &[])?;
        // `promise = PromiseResolve(C, result)` via `C.resolve(result)`.
        let resolve = self.combinator_resolve_fn(c)?;
        let promise = self.call_with_this(resolve, c, &[result])?;
        // `valueThunk = () => value` (Then Finally) or `() => { throw value }`
        // (Catch Finally), bound to a state object carrying the captured value.
        let thunk_state = self.realm.new_object();
        self.realm
            .set_hidden_property(thunk_state, PFIN_VALUE, value);
        let id = if then_mode {
            N_PROMISE_VALUE_THUNK
        } else {
            N_PROMISE_THROW_THUNK
        };
        let thunk = self.realm.new_bound_native(id, thunk_state);
        self.install_fn_name_length(thunk, "", 0);
        // `return Invoke(promise, "then", [valueThunk])`.
        let Some(ph) = promise.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("Promise.resolve did not return an object"));
        };
        let then = self.read_member(ph, "then")?;
        self.call_with_this(then, promise, &[NanBox::handle(thunk.to_raw())])
    }

    /// IfAbruptRejectPromise: a synchronous throw during a combinator's body
    /// rejects the capability and returns its promise instead of propagating.
    fn finish_combinator(
        &mut self,
        cap: PromiseCapability,
        result: Result<NanBox, ExecError>,
    ) -> Result<NanBox, ExecError> {
        match result {
            Ok(p) => Ok(p),
            Err(ExecError::Throw(e)) => {
                self.capability_reject(&cap, e)?;
                Ok(cap.promise)
            }
            Err(other) => Err(other),
        }
    }

    /// Allocates a fresh pending promise whose `[[Prototype]]` is the realm's
    /// `Promise.prototype` (so `getPrototypeOf(p) === Promise.prototype`,
    /// `p instanceof Promise`, and the inherited `Symbol.toStringTag` resolve).
    pub(crate) fn fresh_promise(&mut self) -> Handle {
        let p = self.realm.new_promise();
        // The **intrinsic** `%Promise.prototype%`, captured at install time — not
        // whatever the live `Promise` binding names now. `NewPromiseCapability(
        // %Promise%)` is specified against the intrinsic, so replacing the global
        // `Promise` must not change the prototype of a promise the engine creates
        // for `import()`, an async function, or a reaction job.
        if let Some(proto) = self.realm.promise_proto_intrinsic().or_else(|| {
            self.intrinsic_global("Promise")
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
                .and_then(|c| self.realm.get_property(c, "prototype"))
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
        }) {
            self.realm.link_promise_proto(p, proto);
        }
        p
    }
}

/// Whether a job whose handler is the bound native `id` runs under a scope
/// of the collecting loop's (see `Interp::run_dequeued`): an `Array.fromAsync`
/// continuation, or a deferred dynamic import's load / link / evaluate.
fn scoped_job_native(id: u16) -> bool {
    #[cfg(all(feature = "module", feature = "std"))]
    if id == N_DYNAMIC_IMPORT_JOB {
        return true;
    }
    matches!(id, N_FROM_ASYNC_STEP | N_FROM_ASYNC_THROW)
}

/// The `Promise` combinator a reaction's handlers belong to, for a stack
/// trace's `at async Promise.all (index i)` frame: the combinator (0
/// `all`, 1 `allSettled`, 2 `any`), the promise it settles and the
/// element's index. `None` for any other reaction.
pub(crate) fn combinator_of_reaction(
    realm: &crate::realm::Realm,
    on_fulfilled: NanBox,
    on_rejected: NanBox,
) -> Option<(u8, NanBox, u32)> {
    let element = |v: NanBox| {
        v.as_handle()
            .and_then(|h| realm.bound_native_at(Handle::from_raw(h)))
    };
    let (kind, state) = match element(on_fulfilled) {
        Some((N_PROMISE_ALL_ELEMENT, s)) => (0, s),
        Some((N_PROMISE_ALLSETTLED_FULFILL, s)) => (1, s),
        _ => match element(on_rejected) {
            Some((N_PROMISE_ANY_ELEMENT, s)) => (2, s),
            _ => return None,
        },
    };
    let e = realm.array_elements(state)?;
    let index = e.get(PCOMB_INDEX)?.as_number()?;
    Some((kind, *e.get(PCOMB_CAP)?, index as u32))
}

/// The promise a reaction's fulfill handler resolves, when it is the resolve
/// function a `PromiseResolveThenableJob` handed a promise's `then` (the
/// promise was resolved with that one, as an async function returning a
/// promise resolves its own): a stack trace continues its async chain there.
pub(crate) fn resolved_by_reaction(
    realm: &crate::realm::Realm,
    on_fulfilled: NanBox,
) -> Option<NanBox> {
    let h = Handle::from_raw(on_fulfilled.as_handle()?);
    match realm.bound_native_at(h) {
        Some((N_THENABLE_RESOLVE, record)) => realm.get_property(record, THENABLE_PROMISE),
        _ => None,
    }
}
