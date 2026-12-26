use super::*;

/// The token [`Interp::enter_realm`] returns and [`Interp::leave_realm`]
/// consumes. `Unchanged` is the fast path (a same-realm call): it carries
/// nothing and restores nothing. `Swapped(depth)` names the entry of
/// `Interp::realm_guards` holding the running realm's saved state: kept on
/// the interpreter rather than in the caller's Rust frame, so a collection
/// that runs while the realm is entered roots it (`gc::Interp::gc_roots`).
pub(crate) enum RealmGuard {
    Unchanged,
    Swapped(usize),
}

/// The running-realm state [`Interp::enter_realm`] saves (see [`RealmGuard`]).
pub(crate) struct SavedRealm {
    pub(crate) realm: Option<usize>,
    pub(crate) global_this: NanBox,
    pub(crate) global_scope: Scope,
    /// The caller's lexical environment: a function of another realm never
    /// sees it, so its global references resolve in its own realm.
    pub(crate) current: Scope,
    /// The caller realm's realm-wide intrinsic slots (`%Object.prototype%`,
    /// `%Symbol.prototype%`, `%ThrowTypeError%`, …), which live in one set of
    /// `Realm` fields rather than per-realm ones — `None` when they are the
    /// very ones the interpreter records for that realm (`main_intrinsics`,
    /// `CreatedRealm::intrinsics`: the same stamp), which leaving restores
    /// (a switch then copies no snapshot around).
    pub(crate) intrinsics: Option<alloc::boxed::Box<RealmIntrinsics>>,
}

impl Interp {
    /// The intrinsics the interpreter records for realm `realm` (`None`:
    /// the main realm's) — what entering it restores.
    #[inline]
    fn realm_intrinsics_record(&self, realm: Option<usize>) -> &RealmIntrinsics {
        match realm {
            Some(idx) if idx < self.created_realms.len() => &self.created_realms[idx].intrinsics,
            _ => &self.main_intrinsics,
        }
    }
}

impl Interp {
    pub(crate) fn is_callable(&self, handle: Handle) -> bool {
        self.realm.native_at(handle).is_some()
            || self.realm.host_fn_at(handle).is_some()
            || self.realm.bound_native_at(handle).is_some()
            // A bytecode-VM function value, while a VM run is hosted here.
            || (self.vm_table.is_some() && self.realm.is_vm_function_value(handle))
            // `%Function.prototype%` is itself a callable function object (its
            // `[[Call]]` returns `undefined`), even though it is an ordinary
            // object cell rather than a native.
            || self.realm.is_function_proto_intrinsic(handle)
            // An [[IsHTMLDDA]] exotic object (`document.all`) has a `[[Call]]`.
            || self.realm.is_html_dda(handle)
            // A bound function (`fn.bind(...)`) is callable.
            || self.realm.get_property(handle, BOUND_TARGET).is_some()
            // A proxy is callable iff its target is.
            || self
                .realm
                .proxy_at(handle)
                .is_some_and(|(t, _)| self.is_callable(t))
    }

    /// `IsCallable(v)` for a [`NanBox`] value: true iff `v` is a callable object.
    pub(crate) fn is_callable_value(&self, v: NanBox) -> bool {
        v.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| self.is_callable(h))
    }

    /// Throws a `TypeError` unless `v` is callable (`number 1 is not a
    /// function`, V8's description of the value: `Realm::message_value_desc`);
    /// the upfront IsCallable guard the iteration built-ins (`forEach`/`map`/
    /// `reduce`/`find`/…) apply to their callback before any element processing.
    pub(crate) fn require_callable(&mut self, v: NanBox) -> Result<(), ExecError> {
        if self.is_callable_value(v) {
            Ok(())
        } else {
            let m = alloc::format!("{} is not a function", self.realm.message_value_desc(v));
            Err(self.type_error(&m))
        }
    }

    /// A built-in's call outcome `r`: a constructor that only constructs
    /// (the generic `is not a function` of its dispatch) fails as V8's
    /// does, `Constructor Map requires 'new'` (`Promise constructor cannot
    /// be invoked without 'new'`).
    fn native_call_outcome(
        &mut self,
        f: Handle,
        r: Result<NanBox, ExecError>,
    ) -> Result<NanBox, ExecError> {
        let Err(ExecError::Throw(e)) = &r else {
            return r;
        };
        let generic = e
            .as_handle()
            .and_then(|h| self.realm.plain_own_data(Handle::from_raw(h), "message"))
            .and_then(|m| m.as_handle())
            .and_then(|m| self.realm.string_value(Handle::from_raw(m)))
            .is_some_and(|m| m == "is not a function");
        if !generic || !self.is_constructor_value(NanBox::handle(f.to_raw())) {
            return r;
        }
        let name = self
            .read_member(f, "name")
            .ok()
            .and_then(|n| n.as_handle())
            .and_then(|n| self.realm.string_value(Handle::from_raw(n)))
            .unwrap_or_default();
        let m = if name == "Promise" {
            String::from("Promise constructor cannot be invoked without 'new'")
        } else {
            alloc::format!("Constructor {name} requires 'new'")
        };
        Err(self.type_error(&m))
    }

    /// The `TypeError` of a `sort` comparator `cmp` that is neither a function
    /// nor `undefined`.
    pub(crate) fn comparefn_error(&mut self, cmp: NanBox) -> ExecError {
        let m = alloc::format!(
            "The comparison function must be either a function or undefined: {}",
            self.realm.message_object_text(cmp)
        );
        self.type_error(&m)
    }

    /// The abstract operation `IsConstructor(value)` — whether `value` has a
    /// `[[Construct]]` internal method (i.e. `new value` / `Reflect.construct`
    /// would dispatch rather than throw "is not a constructor"). Mirrors the
    /// acceptance set of [`Self::construct`].
    pub(crate) fn is_constructor_value(&self, value: NanBox) -> bool {
        let Some(handle) = value.as_handle().map(Handle::from_raw) else {
            return false;
        };
        // A bound function constructs iff its target does.
        if let Some(target) = self.realm.get_property(handle, BOUND_TARGET) {
            return self.is_constructor_value(target);
        }
        // A proxy constructs iff its target does.
        if let Some((target, _)) = self.realm.proxy_at(handle) {
            return self.is_constructor_value(NanBox::handle(target.to_raw()));
        }
        // A bytecode-VM function constructs iff the VM marked it constructible.
        if self.vm_table.is_some() && self.realm.is_vm_function(handle) {
            return self
                .realm
                .get_property(handle, crate::nbvm::VM_CTOR)
                .is_some();
        }
        // `Object` / `Array` are namespace objects callable as constructors
        // (including a cross-realm `Object`/`Array`).
        if self.is_object_ctor(value) || self.is_array_ctor(value) {
            return true;
        }
        // A built-in native: constructs iff its dispatch id is a recognised
        // constructor (the abstract `%TypedArray%` intrinsic and all method/utility
        // natives are *not* constructors).
        if let Some(id) = self.realm.native_at(handle) {
            // The abstract `%TypedArray%` intrinsic *is* a constructor
            // (`IsConstructor(%TypedArray%)` is true): it has a `[[Construct]]` that
            // throws when invoked. So `%TypedArray%.from`/`of` (step 2 IsConstructor)
            // and `SpeciesConstructor` accept it; the throw happens only if it is
            // actually constructed (handled in the construct path).
            if id == N_TYPED_ARRAY_ABSTRACT {
                return true;
            }
            return is_native_constructor(id);
        }
        // A registered host function constructs iff it was `register_constructor`ed.
        if let Some(id) = self.realm.host_fn_at(handle) {
            return self.host_fn_is_constructor(id);
        }
        false
    }

    /// `IsConstructor(value)` — alias for [`Self::is_constructor_value`], kept for
    /// call sites that use this shorter name.
    pub(crate) fn is_constructor(&self, value: NanBox) -> bool {
        self.is_constructor_value(value)
    }

    /// Whether `value` is *an* `Object` constructor — the current realm's
    /// `%Object%`, or any other realm's (`$262.createRealm().global.Object`), which
    /// is a distinct heap cell carrying the same `N_BASE_OBJECT` native id. Used
    /// so the `Object(...)` / `new Object(...)` dispatch honors cross-realm
    /// `Object`, not only the binding installed in the active scope.
    pub(crate) fn is_object_ctor(&self, value: NanBox) -> bool {
        // Every realm's intrinsic carries the native id; the live global
        // binding is not consulted (a script may rebind `Object`).
        value
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.native_at(h))
            == Some(N_BASE_OBJECT)
    }

    /// Whether `value` is *an* `Array` constructor — the current realm's
    /// `%Array%` or any other realm's (see [`Self::is_object_ctor`]).
    pub(crate) fn is_array_ctor(&self, value: NanBox) -> bool {
        // Every realm's intrinsic carries the native id; the live global
        // binding is not consulted (a script may rebind `Array`).
        value
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.native_at(h))
            == Some(N_BASE_ARRAY)
    }

    /// Builds a bound function (`Function.prototype.bind`): an object recording
    /// the target, the bound `this`, and the leading bound arguments under
    /// reserved hidden keys. Calling it forwards to the target.
    pub(crate) fn make_bound_function(
        &mut self,
        target: NanBox,
        this_val: NanBox,
        bound: Vec<NanBox>,
    ) -> Result<NanBox, ExecError> {
        let obj = self.realm.new_object();
        // A bound function's `[[Prototype]]` is the target function's
        // `[[Prototype]]` (ordinarily `%Function.prototype%`), not
        // `Object.prototype` (which `new_object` defaults to).
        let target_h = target.as_handle().map(Handle::from_raw);
        // BoundFunctionCreate step 1 is `? target.[[GetPrototypeOf]]()`, so a
        // proxy target fires its `getPrototypeOf` trap (and a throw propagates).
        let target_proto = match target_h {
            Some(t) if self.realm.proxy_at(t).is_some() => {
                self.get_proto_of(t)?.as_handle().map(Handle::from_raw)
            }
            _ => target_h.and_then(|t| self.realm.object_proto(t)),
        };
        self.realm.set_object_proto(obj, target_proto);
        self.realm.set_hidden_property(obj, BOUND_TARGET, target);
        self.realm.set_hidden_property(obj, BOUND_THIS, this_val);
        let arg_count = bound.len();
        let arr = self.realm.new_array(bound);
        self.realm
            .set_hidden_property(obj, BOUND_ARGS, NanBox::handle(arr.to_raw()));
        let l = self.bound_function_length(target_h, arg_count)?;
        self.realm.set_property(obj, "length", NanBox::number(l));
        self.realm.mark_hidden(obj, "length");
        self.realm.set_readonly_property(obj, "length");
        // SetFunctionName(F, targetName, "bound"): read `target.name` (an abrupt
        // getter completion propagates); a non-String name is treated as the
        // empty string, so the bound name is `"bound " + targetName`.
        let target_name = match target_h {
            Some(t) => self.read_member(t, "name")?,
            None => NanBox::undefined(),
        };
        // The concatenation is a rope join, not a copy: re-binding a bound
        // function `n` times would otherwise copy `"bound bound …"` names of
        // every length up to `6n` (quadratic), and it keeps a lone surrogate
        // in the target's name intact.
        let prefix = NanBox::handle(self.realm.new_string("bound ").to_raw());
        let bound_name = match target_name.as_handle().map(Handle::from_raw) {
            Some(nh) if self.realm.typeof_is_string(nh) => {
                match self.realm.add_checked(prefix, target_name) {
                    Some(joined) => joined,
                    None => {
                        let m = self.new_str("Invalid string length");
                        return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                    }
                }
            }
            _ => prefix,
        };
        self.realm.set_property(obj, "name", bound_name);
        self.realm.mark_hidden(obj, "name");
        self.realm.set_readonly_property(obj, "name");
        Ok(NanBox::handle(obj.to_raw()))
    }

    /// Calls `callee` with an explicit `this` (a method receiver, or `undefined`
    /// for a plain call).
    ///
    /// Establishes the *running realm* for the duration of the call: the callee's
    /// `GetFunctionRealm` becomes `cur_realm` (`None` for the main realm), so a
    /// cross-realm intrinsic throws *that realm's* `%TypeError%` (see `make_error`)
    /// and `ArraySpeciesCreate` sees the correct current Realm Record — regardless
    /// of which of the many dispatch branches (native / bound-native / host /
    /// VM function) ultimately runs the body.
    pub(crate) fn call_with_this(
        &mut self,
        callee: NanBox,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // Each host call takes the next serial number (see
        // `crate::realm::host_roots`).
        let outer = self.call_serial;
        let hr = &mut self.realm.host_roots;
        hr.serial = hr.serial.wrapping_add(1);
        self.call_serial = hr.serial;
        let r = self.call_with_this_serial(callee, this_val, args);
        self.call_serial = outer;
        r
    }

    /// Runs `f` numbered as a host call, as [`call_with_this`](Self::call_with_this)
    /// numbers one: for a VM operation the host performs as a built-in would
    /// (an `%AsyncFromSyncIteratorPrototype%.next` of a `for await` step), so
    /// a root scope it opens may be active (see `crate::realm::host_roots`).
    pub(crate) fn as_host_call<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer = self.call_serial;
        let hr = &mut self.realm.host_roots;
        hr.serial = hr.serial.wrapping_add(1);
        self.call_serial = hr.serial;
        let r = f(self);
        self.call_serial = outer;
        r
    }

    /// [`call_with_this`](Self::call_with_this) once numbered.
    fn call_with_this_serial(
        &mut self,
        callee: NanBox,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // One realm only (none was ever created): every function's realm is
        // the running one, so there is nothing to enter. Nor is there for a
        // host function or VM closure no created realm owns, called from the
        // main realm.
        let one_realm = self.created_realms.is_empty();
        if one_realm
            || (self.cur_realm.is_none()
                && callee.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    !self.realm.is_created_fn(h)
                        && (self.realm.is_vm_function(h) || self.realm.host_fn_at(h).is_some())
                }))
        {
            // A host function (`register_fn`): no frame of its own in stack
            // traces, nothing to enter — straight to its closure (what
            // `call_with_this_dispatch` would reach for it).
            if let Some(id) = callee
                .as_handle()
                .and_then(|raw| self.realm.host_fn_at(Handle::from_raw(raw)))
            {
                if crate::stack::exhausted() {
                    return Err(self.stack_exhausted());
                }
                return self.call_host_fn(id, this_val, args);
            }
            // A VM closure — a built-in's callback — is the VM's to run: taken
            // here, ahead of the general dispatch below (whose frame alone
            // costs more than a compiled callee's body).
            if let Some(table) = self.vm_table.as_ref()
                && let Some(h) = callee.as_handle().map(Handle::from_raw)
                && self.realm.is_vm_function(h)
            {
                // (Before a nested context is set up on what is left of it.)
                if crate::stack::exhausted() {
                    return Err(self.stack_exhausted());
                }
                let table = table.clone();
                return crate::nbvm::call_vm_function(self, &table, callee, this_val, args)
                    .map_err(super::vm_to_exec);
            }
            if one_realm {
                return self.call_with_this_inner(callee, this_val, args);
            }
        }
        let callee_h = callee.as_handle().map(Handle::from_raw);
        // A Proxy's `[[Call]]` pushes no execution context of its own — the `apply`
        // trap (or, trapless, the target's own `[[Call]]`, both re-entered through
        // this same function) establishes the running realm, so the proxy step
        // stays in the *caller's*. Entering the target's realm here would build the
        // `argArray` of `CreateArrayFromList(argumentsList)` in the wrong realm,
        // which the spec fixes to "the Realm of the current execution context" —
        // and would make a revoked proxy throw the target's `%TypeError%` instead
        // of the running context's.
        // Nor does calling a non-callable: its `TypeError` is the running
        // realm's.
        let realm = match callee_h {
            Some(h) if self.realm.proxy_at(h).is_some() => self.cur_realm,
            Some(h) => match self.get_function_realm(h) {
                None if self.cur_realm.is_some() && !self.is_callable(h) => self.cur_realm,
                r => r,
            },
            None => self.cur_realm,
        };
        let guard = self.enter_realm(realm);
        let r = self.call_with_this_inner(callee, this_val, args);
        self.leave_realm(guard);
        r
    }

    /// Enters `realm` (a `$262.createRealm()` index, or `None` for the main realm):
    /// makes it the *running realm* (`cur_realm`) and swaps in its global object +
    /// global (root) lexical scope, so a cross-realm function's indirect `eval`,
    /// `Function`-constructor body, sloppy-`this` binding, and global-object
    /// identifier fallback all resolve against *that realm's* globals. Returns a
    /// guard to hand back to [`leave_realm`](Self::leave_realm). A no-op fast path
    /// when the realm is unchanged (the overwhelming common case — a same-realm
    /// call), so it never clones a scope or perturbs the hot call path.
    pub(crate) fn enter_realm(&mut self, realm: Option<usize>) -> RealmGuard {
        if realm == self.cur_realm {
            return RealmGuard::Unchanged;
        }
        let (gt, gs) = match realm {
            Some(idx) if idx < self.created_realms.len() => (
                self.created_realms[idx].global_this,
                self.created_realms[idx].global_scope.clone(),
            ),
            _ => (self.main_global_this, self.main_global_scope.clone()),
        };
        let depth = self.realm_guards.len();
        let left = self.cur_realm;
        let out = (self.global_scope.id(), self.global_this.to_bits());
        // (The caller's intrinsics: its record's, when they are — by the
        // stamp — else a snapshot.)
        let rec = self.realm_intrinsics_record(left);
        let intrinsics = (rec.stamp == 0
            || rec.stamp != self.realm.intrinsics_stamp()
            || rec.realm != self.realm.running_realm)
            .then(|| alloc::boxed::Box::new(self.realm.intrinsics_snapshot()));
        // (The caller's scopes moved into the guard, not cloned.)
        let current = core::mem::replace(&mut self.current, gs.clone());
        self.realm_guards.push(SavedRealm {
            realm: left,
            global_this: core::mem::replace(&mut self.global_this, gt),
            global_scope: core::mem::replace(&mut self.global_scope, gs),
            current,
            intrinsics,
        });
        let guard = RealmGuard::Swapped(depth);
        self.cur_realm = realm;
        // (Compiled code keeps global read addresses per scope epoch.)
        self.switch_global_epoch(left, out);
        // The realm-wide intrinsic slots are a *single* set of `Realm` fields, so
        // entering a realm must swap them: they are what a primitive's
        // `[[Prototype]]` (`%Symbol.prototype%`, `%BigInt.prototype%`), an ordinary
        // object literal's proto, and the one-per-realm `%ThrowTypeError%` resolve
        // through — none of which take a realm parameter. Leaving them pinned to
        // whichever realm was built last is what made `ToObject(sym)` inside a
        // cross-realm `eval` reach the *main* realm's `%Symbol.prototype%`.
        // (The record by reference: the fields apart from the realm.)
        let intr = match realm {
            Some(idx) if idx < self.created_realms.len() => &self.created_realms[idx].intrinsics,
            _ => &self.main_intrinsics,
        };
        self.realm.restore_intrinsics_ref(intr);
        guard
    }

    /// Moves the global binding epoch from the realm `left` (whose global
    /// scope and `this` were just swapped out) to the running one
    /// ([`Interp::cur_realm`], its global scope and `this` just swapped in):
    /// to that realm's own value when it last ran with the very same global
    /// scope and `this` and nothing changed since, so the global reads
    /// compiled code validated in it stay validated; a change otherwise.
    fn switch_global_epoch(&mut self, left: Option<usize>, out: (usize, u64)) {
        let key = |r: Option<usize>| r.map_or(0, |i| i + 1);
        let (l, c) = (key(left), key(self.cur_realm));
        // (One bounds check for both records.)
        let need = l.max(c) + 1;
        if self.glob_epoch_keys.len() < need {
            self.glob_epoch_keys.resize(need, (0, 0));
        }
        self.glob_epoch_keys[l] = out;
        let into = (self.global_scope.id(), self.global_this.to_bits());
        if core::mem::replace(&mut self.glob_epoch_keys[c], into) != into {
            crate::env::bump_global_binding_epoch();
        }
        let realm = u32::try_from(c).unwrap_or(u32::MAX);
        crate::env::global_binding_epoch_switch(realm, self.realm.epoch_owner);
    }

    /// Restores the running realm + globals saved by [`enter_realm`](Self::enter_realm).
    pub(crate) fn leave_realm(&mut self, guard: RealmGuard) {
        if let RealmGuard::Swapped(depth) = guard
            && let Some(SavedRealm {
                realm,
                global_this,
                global_scope,
                current,
                intrinsics,
            }) = (depth < self.realm_guards.len())
                .then(|| {
                    self.realm_guards.truncate(depth + 1);
                    self.realm_guards.pop()
                })
                .flatten()
        {
            let left = self.cur_realm;
            let out = (self.global_scope.id(), self.global_this.to_bits());
            self.cur_realm = realm;
            self.global_this = global_this;
            self.global_scope = global_scope;
            // (Compiled code keeps global read addresses per scope epoch.)
            self.switch_global_epoch(left, out);
            self.current = current;
            match intrinsics {
                Some(i) => self.realm.restore_intrinsics_ref(&i),
                None => {
                    let rec = match realm {
                        Some(idx) if idx < self.created_realms.len() => {
                            &self.created_realms[idx].intrinsics
                        }
                        _ => &self.main_intrinsics,
                    };
                    self.realm.restore_intrinsics_ref(rec);
                }
            }
        }
    }

    /// A callable proxy's `[[Call]]` (its `apply` trap, else the target's
    /// call), once the proxy is checked live and callable.
    fn proxy_apply(
        &mut self,
        target: Handle,
        handler: Handle,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // `GetMethod(handler, "apply")` is a full `[[Get]]` — the handler may
        // itself be a proxy (its `get` trap must observe the "apply" read) or
        // expose the trap through an inherited accessor. A present but
        // non-callable trap is a TypeError.
        if let Some(trap) = self.proxy_trap(handler, "apply")? {
            let arr = self.realm.new_array(args.to_vec());
            let handler_box = NanBox::handle(handler.to_raw());
            return self.call_audited(
                trap,
                handler_box,
                &[
                    NanBox::handle(target.to_raw()),
                    this_val,
                    NanBox::handle(arr.to_raw()),
                ],
            );
        }
        self.call_with_this(NanBox::handle(target.to_raw()), this_val, args)
    }

    /// The name of the method a bound native of family `id`, bound to its
    /// name string `target`, was made for: its family's static name by the
    /// cell's `entry` code (`native_entry::entry_name`), with no copy of the
    /// string; else (no entry) the string's text.
    #[inline]
    fn bound_method_name(
        &self,
        id: u16,
        target: Handle,
        entry: u16,
    ) -> alloc::borrow::Cow<'static, str> {
        match super::native_entry::entry_name(id, entry) {
            Some(n) => alloc::borrow::Cow::Borrowed(n),
            None => alloc::borrow::Cow::Owned(self.realm.string_value(target).unwrap_or_default()),
        }
    }

    /// [`call_with_this`](Self::call_with_this)'s call of `callee`, once in
    /// its realm: a built-in called while VM code runs is an activation of
    /// its own in stack traces (`at Array.map (<anonymous>)`).
    #[inline]
    fn call_with_this_inner(
        &mut self,
        callee: NanBox,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        if self.realm.vm_frames.is_empty() || !self.builtin_has_frame(callee) {
            return self.call_with_this_dispatch(callee, this_val, args);
        }
        let mark = self.realm.push_native_frame(callee, this_val, false);
        let r = self.call_with_this_dispatch(callee, this_val, args);
        self.realm.pop_native_frame(mark);
        r
    }

    /// The body of [`call_with_this_inner`](Self::call_with_this_inner).
    fn call_with_this_dispatch(
        &mut self,
        callee: NanBox,
        this_val: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // Every call a built-in makes passes here, so this one check bounds
        // the native recursion user data can drive through built-ins
        // (`String(nestedArray)`: ToPrimitive → `toString` → `join` → ToString
        // → …) with a catchable `RangeError` instead of a stack overflow.
        if crate::stack::exhausted() {
            return Err(self.stack_exhausted());
        }
        let Some(raw) = callee.as_handle() else {
            // Calling a non-object (a primitive `undefined`/`null`/number/…) is a
            // JS `TypeError` — catchable by user `try/catch` — not an internal
            // engine error.
            let m = self.new_str("is not a function");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        };
        let handle = Handle::from_raw(raw);
        // A `RegExp.prototype` method, by its cell's entry code
        // (`native_entry`): its dispatch straight away, which none of the
        // cases below but its own would take for a bound native.
        if let Some((N_REGEXP_PROTO_FN, e)) = self.realm.bound_entry_at(handle)
            && let Some(method) = super::native_entry::RxMethod::of_entry(e)
        {
            return self.regexp_proto_dispatch(Some(method), this_val, args, false);
        }
        // A dynamically-registered host function (`register_fn`, ROADMAP §4.0):
        // invoke its Rust closure through the host boundary. (Its cell is of
        // none of the kinds tested below, so it is taken first.)
        if let Some(id) = self.realm.host_fn_at(handle) {
            return self.call_host_fn(id, this_val, args);
        }
        // `Promise.resolve(x)` on `%Promise%`.
        if let Some(r) = self.promise_resolve_call_fast(callee, this_val, args) {
            return r;
        }
        // A plain built-in function — the common callee here — dispatches
        // directly. Of the cases below, only the `Array`/`Object` constructors
        // and `%Function.prototype%` can be one; every other one is a cell of
        // another kind (or an object carrying engine-only hidden slots).
        if let Some(id) = self.realm.native_at(handle)
            && id != N_BASE_ARRAY
            && id != N_BASE_OBJECT
            && !self.realm.is_function_proto_intrinsic(handle)
        {
            let saved = core::mem::replace(&mut self.this_val, this_val);
            let r = self.call_native_entry(id, args);
            self.this_val = saved;
            return self.native_call_outcome(handle, r);
        }
        // A bytecode-VM function value (a callback a hosted VM run handed to a
        // built-in) runs on the VM. (Single-realm calls took it already, in
        // `call_with_this`.)
        if self.realm.is_vm_function(handle)
            && let Some(table) = self.vm_table.clone()
        {
            return crate::nbvm::call_vm_function(self, &table, callee, this_val, args)
                .map_err(super::vm_to_exec);
        }
        // `%Function.prototype%` is itself a function object whose `[[Call]]`
        // accepts any arguments and returns `undefined` (ECMA-262 20.2.3).
        if self.realm.is_function_proto_intrinsic(handle) {
            return Ok(NanBox::undefined());
        }
        // An [[IsHTMLDDA]] exotic object's `[[Call]]` (Annex B `document.all`):
        // return `null` when called with no arguments, or when the first argument
        // is `undefined` or the empty String; otherwise the host-defined result
        // (here `undefined`). Test262 only exercises the `null`-returning cases.
        if self.realm.is_html_dda(handle) {
            let returns_null = match args.first().copied() {
                None => true,
                Some(a) => {
                    matches!(a.unpack(), Unpacked::Undefined)
                        || a.as_handle()
                            .map(Handle::from_raw)
                            .and_then(|h| self.realm.string_value(h))
                            .is_some_and(|s| s.is_empty())
                }
            };
            return Ok(if returns_null {
                NanBox::null()
            } else {
                NanBox::undefined()
            });
        }
        // A bound native (a built-in method, a promise resolver, …) is none of
        // the constructors or wrappers below; it dispatches further down.
        let is_bound_native = self.realm.bound_native_at(handle).is_some();
        // `Array(...)` without `new` behaves like `new Array(...)`.
        if !is_bound_native && self.is_array_ctor(callee) {
            return self.construct(callee, args);
        }
        // `Object(value)` (ToObject): `null`/`undefined` → a new object; an object is
        // returned as-is; a primitive is boxed in its wrapper.
        if !is_bound_native && self.is_object_ctor(callee) {
            let v = args.first().copied().unwrap_or(NanBox::undefined());
            return Ok(self.coerce_to_object(v));
        }
        // A bound function: prepend the bound `this`/args and forward.
        if !is_bound_native && let Some(target) = self.realm.get_property(handle, BOUND_TARGET) {
            let bthis = self
                .realm
                .get_property(handle, BOUND_THIS)
                .unwrap_or(NanBox::undefined());
            let mut all = self
                .realm
                .get_property(handle, BOUND_ARGS)
                .and_then(|a| a.as_handle())
                .map(Handle::from_raw)
                .and_then(|h| self.realm.array_elements(h).map(<[_]>::to_vec))
                .unwrap_or_default();
            all.extend_from_slice(args);
            return self.call_with_this(target, bthis, &all);
        }
        // A callable proxy: route through its `apply` trap, or call the target.
        if let Some((target, handler)) = self.realm.proxy_at(handle) {
            self.guard_revoked(handle, "apply")?;
            // A proxy has a `[[Call]]` only when its target is callable
            // (ProxyCreate step 7.a): an `apply` trap on any other proxy is
            // never reached.
            if !self.is_callable_value(NanBox::handle(target.to_raw())) {
                return Err(self.type_error("proxy is not a function"));
            }
            // (Called straight from a VM frame: an audited segment, see
            // `crate::realm::host_roots` — the trap's lookup and call hold the
            // proxy, `this` and the arguments, all rooted here, and the
            // arguments' array, pinned.)
            if self.realm.host_roots.activation(self.call_serial) != 0 {
                let mut sc = self.audited_scope(&[callee, this_val]);
                sc.realm.host_roots.vals.extend_from_slice(args);
                return sc.proxy_apply(target, handler, this_val, args);
            }
            return self.proxy_apply(target, handler, this_val, args);
        }
        // A built-in function dispatches directly, with the receiver available as
        // `this` (for the `Object.prototype.*` methods called via `.call`).
        if let Some(id) = self.realm.native_at(handle) {
            let saved = core::mem::replace(&mut self.this_val, this_val);
            let r = self.call_native_entry(id, args);
            self.this_val = saved;
            return self.native_call_outcome(handle, r);
        }
        // A bound native (promise resolve/reject) carries its target.
        if let Some((id, target, entry)) = self.realm.bound_native_parts(handle) {
            if (N_DEC_ADD_INIT..=N_DEC_ACCESS_HAS).contains(&id) {
                return self.decorator_native(id, target, args);
            }
            if id == N_FOR_IN_LIVE {
                // (Audited when relayed to: the `key in live` of a `for-in`
                // loop, an audited VM operation.)
                let key = args.get(1).copied().unwrap_or_else(NanBox::undefined);
                let start = NanBox::handle(target.to_raw());
                return self.audited_entry(start, &[key], |i| i.for_in_key_live(target, key));
            }
            // `Array.fromAsync`'s two continuations: the target is the loop state,
            // and the argument is the settled value of the `Await` it suspended at.
            if id == N_FROM_ASYNC_STEP || id == N_FROM_ASYNC_THROW {
                let incoming = args.first().copied().unwrap_or_else(NanBox::undefined);
                self.fa_resume(target, incoming, id == N_FROM_ASYNC_THROW);
                return Ok(NanBox::undefined());
            }
            // A first-class `ArrayBuffer.prototype.<method>`: reject a `this` that is
            // not an Object with an `[[ArrayBufferData]]` slot, then dispatch.
            if id == N_AB_PROTO_FN || id == N_SAB_PROTO_FN {
                let name = self.realm.string_value(target).unwrap_or_default();
                // An `ArrayBuffer.prototype` method requires a non-shared buffer;
                // a `SharedArrayBuffer.prototype` method requires a shared one — so
                // e.g. `SharedArrayBuffer.prototype.slice` on a plain `ArrayBuffer`
                // (and `ArrayBuffer.prototype.slice` on a SAB) is a TypeError.
                let want_shared = id == N_SAB_PROTO_FN;
                let kind = if want_shared {
                    "SharedArrayBuffer"
                } else {
                    "ArrayBuffer"
                };
                let ok = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.get_property(h, ARRAY_BUFFER_BYTES).is_some()
                        && self
                            .realm
                            .get_property(h, SHARED_ARRAY_BUFFER_BRAND)
                            .is_some()
                            == want_shared
                });
                if !ok {
                    return Err(self.type_error(&alloc::format!(
                        "{kind}.prototype.{name} called on an incompatible receiver"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `BigInt.prototype.<method>`: `thisBigIntValue(this)`
            // must yield a BigInt (the `this` is a BigInt or a BigInt wrapper
            // object), else a `TypeError`.
            if id == N_BIGINT_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let big = self.this_bigint_value(this_val);
                let Some(big) = big else {
                    return Err(self.type_error(&alloc::format!(
                        "BigInt.prototype.{name} requires that 'this' be a BigInt"
                    )));
                };
                let prim = NanBox::handle(self.realm.new_bigint(big).to_raw());
                return Ok(self
                    .call_method(prim, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `Number.prototype.<method>`: `thisNumberValue(this)`
            // must yield a Number (a Number primitive or a Number wrapper), else a
            // `TypeError`. The recovered primitive is then dispatched, so
            // `Number.prototype.toString.call(255, 16)` is `"ff"`.
            if id == N_NUMBER_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let Some(n) = self.this_number_value(this_val) else {
                    return Err(self.type_error(&alloc::format!(
                        "Number.prototype.{name} requires that 'this' be a Number"
                    )));
                };
                return Ok(self
                    .call_method(NanBox::number(n), &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `Boolean.prototype.<method>`: `thisBooleanValue(this)`
            // must yield a Boolean (a Boolean primitive or a Boolean wrapper), else
            // a `TypeError`.
            if id == N_BOOLEAN_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let Some(b) = self.this_boolean_value(this_val) else {
                    return Err(self.type_error(&alloc::format!(
                        "Boolean.prototype.{name} requires that 'this' be a Boolean"
                    )));
                };
                return Ok(self
                    .call_method(NanBox::boolean(b), &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `String.prototype.<method>`: RequireObjectCoercible +
            // ToString the call's `this`, then dispatch on the resulting string.
            // `toString`/`valueOf` instead require an actual String value.
            if id == N_STRING_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                if name == "toString" || name == "valueOf" {
                    // thisStringValue: a string primitive or a String wrapper's
                    // boxed string, returned as is (lone surrogates intact).
                    let is_str = |this: &Self, v: NanBox| {
                        v.as_handle()
                            .is_some_and(|h| this.realm.typeof_is_string(Handle::from_raw(h)))
                    };
                    if is_str(self, this_val) {
                        return Ok(this_val);
                    }
                    if let Some(prim) = this_val
                        .as_handle()
                        .map(Handle::from_raw)
                        .and_then(|h| self.realm.get_property(h, PRIM_WRAP))
                        .filter(|p| is_str(self, *p))
                    {
                        return Ok(prim);
                    }
                    return Err(self.type_error(&alloc::format!(
                        "String.prototype.{name} requires that 'this' be a String"
                    )));
                }
                // RequireObjectCoercible: `undefined`/`null` `this` is a TypeError.
                if matches!(this_val.unpack(), Unpacked::Undefined | Unpacked::Null) {
                    return Err(self.type_error(&alloc::format!(
                        "String.prototype.{name} called on null or undefined"
                    )));
                }
                // `replaceAll`/`matchAll`: per spec, when `searchValue`/`regexp` is
                // a RegExp it must be global — `IsRegExp` then `Get(flags)` must
                // include "g", else a TypeError — and this is checked *before*
                // `ToString(this)` runs (so a poisoned `this.toString` is not
                // called). The string-receiver path validates it again redundantly.
                if (name == "replaceAll" || name == "matchAll")
                    && let Some(arg0) = args.first().copied()
                    && !matches!(arg0.unpack(), Unpacked::Undefined | Unpacked::Null)
                    // `IsRegExp(searchValue)` reads `@@match` via `[[Get]]`, so a
                    // throwing getter propagates (before any `ToString(this)`).
                    && self.try_is_regexp(arg0)?
                    && let Some(argh) = arg0.as_handle().map(Handle::from_raw)
                {
                    let flags_v = self.read_member(argh, "flags")?;
                    if matches!(flags_v.unpack(), Unpacked::Undefined | Unpacked::Null) {
                        return Err(self.type_error(&alloc::format!(
                            "String.prototype.{name} called with a non-global RegExp argument"
                        )));
                    }
                    let flags_s = self.coerce_to_string(flags_v)?;
                    if !flags_s.contains('g') {
                        return Err(self.type_error(&alloc::format!(
                            "String.prototype.{name} called with a non-global RegExp argument"
                        )));
                    }
                }
                // match/matchAll/replace/replaceAll/search/split: if the
                // searchValue/separator is not undefined/null and defines the
                // matching well-known-symbol method, delegate to
                // `searchValue[@@method](O, …rest)` with the *original* `this`
                // (`O` = RequireObjectCoercible(this), NOT ToString'd) — so a String
                // wrapper receiver reaches the replacer as the object it is, and the
                // searchValue's own `toString` is never called.
                if let Some(sym_name) = match &*name {
                    "match" => Some("match"),
                    "matchAll" => Some("matchAll"),
                    "search" => Some("search"),
                    "replace" | "replaceAll" => Some("replace"),
                    "split" => Some("split"),
                    _ => None,
                } && let Some(arg0) = args.first().copied()
                    // Only an Object searchValue is asked for its `@@method`: a
                    // primitive's (inherited) one is never consulted.
                    && self.is_object_value(arg0)
                    && let Some(argh) = arg0.as_handle().map(Handle::from_raw)
                {
                    let sym = self.well_known_symbol(sym_name);
                    let key = self.member_key(sym);
                    // `GetMethod(searchValue, @@method)`: a non-undefined/null value
                    // that is not callable is a TypeError (not a silent fall-through
                    // to the literal-string path).
                    let m = self.read_member(argh, &key)?;
                    let callable = m
                        .as_handle()
                        .is_some_and(|r| self.is_callable(Handle::from_raw(r)));
                    if !callable && !matches!(m.unpack(), Unpacked::Undefined | Unpacked::Null) {
                        return Err(self.type_error(&alloc::format!(
                            "searchValue[Symbol.{sym_name}] is not a function"
                        )));
                    }
                    if callable {
                        let mut call_args = alloc::vec![this_val];
                        call_args.extend_from_slice(&args[1.min(args.len())..]);
                        // (A tail call, under a scope over what it is passed: a
                        // VM method may collect, and the intrinsic `@@replace`
                        // & co. may open an active scope, see `host_roots`.)
                        let mut sc = self.root_scope(&[this_val, arg0, m]);
                        for a in args {
                            sc.hold(*a);
                        }
                        return sc.call_cb(m, arg0, &call_args);
                    }
                }
                // `ToString(this)`: a string primitive is its own string; anything
                // else converts (keeping lone surrogates).
                let str_recv = if this_val
                    .as_handle()
                    .is_some_and(|h| self.realm.typeof_is_string(Handle::from_raw(h)))
                {
                    this_val
                } else {
                    let b = self.coerce_to_string_bytes(this_val)?;
                    self.new_str_bytes(b)
                };
                // The `@@method` lookup is done (the delegate below must not
                // repeat it); the flag is consumed on the string method's entry.
                self.string_symbol_checked =
                    matches!(
                        &*name,
                        "match" | "matchAll" | "search" | "replace" | "replaceAll" | "split"
                    ) && args.first().is_some_and(|a| self.is_object_value(*a));
                let r = self.call_method_entry(str_recv, &name, args);
                self.string_symbol_checked = false;
                return Ok(r?.unwrap_or(NanBox::undefined()));
            }
            // A first-class `Date.prototype.<method>`: the call's `this` must have
            // a `[[DateValue]]` (be a Date), else a `TypeError`.
            if id == N_DATE_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let is_date = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .is_some_and(|h| self.realm.date_at(h).is_some());
                if !is_date {
                    return Err(self.type_error("this is not a Date object."));
                }
                self.date_method_resolved = true;
                // (A method its cell's entry code names: the Date methods
                // straight away.)
                let r = if entry != 0 {
                    self.call_date_method(this_val, &name, args)
                } else {
                    self.call_method(this_val, &name, args)
                };
                self.date_method_resolved = false;
                return Ok(r?.unwrap_or(NanBox::undefined()));
            }
            // A first-class `Temporal.<Type>.prototype.<method>`: the `this` must
            // be a branded Temporal instance; route to the per-type logic.
            if id == crate::nbexec::temporal::N_TEMPORAL_PROTO_FN {
                let name = self.realm.string_value(target).unwrap_or_default();
                let Some(data) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .and_then(|h| self.realm.temporal_at(h))
                else {
                    return Err(self.type_error(&alloc::format!(
                        "Temporal.prototype.{name} called on an incompatible receiver"
                    )));
                };
                return self.temporal_method(this_val, &data, &name, args);
            }
            // A first-class Temporal getter accessor (`get year`, …).
            if id == crate::nbexec::temporal::N_TEMPORAL_GETTER {
                let name = self.realm.string_value(target).unwrap_or_default();
                let Some(data) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .and_then(|h| self.realm.temporal_at(h))
                else {
                    return Err(self.type_error(&alloc::format!(
                        "Temporal getter '{name}' called on an incompatible receiver"
                    )));
                };
                return self.temporal_getter(this_val, &data, &name);
            }
            // A Temporal static (`Temporal.<Type>.from`/`.compare`/…): the `this`
            // is the constructor, whose native id gives the kind.
            if id == crate::nbexec::temporal::N_TEMPORAL_STATIC_FN {
                // Target = "<kind-index>\0<method>"; the kind is bound to the
                // function (statics ignore `this`).
                let raw = self.realm.string_value(target).unwrap_or_default();
                let (kidx, name) = raw.split_once('\u{0}').unwrap_or(("", raw.as_str()));
                let kind = kidx
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| crate::nbexec::temporal::TEMPORAL_CTOR_IDS.get(i))
                    .map(|(k, _)| *k);
                if let Some(k) = kind
                    && let Some(v) = self.temporal_static(k, this_val, name, args)?
                {
                    return Ok(v);
                }
                return Err(self.type_error(&alloc::format!("Temporal.{name} is not applicable")));
            }
            // A `Temporal.Now.<method>` clock call.
            if id == crate::nbexec::temporal::N_TEMPORAL_NOW_FN {
                let name = self.realm.string_value(target).unwrap_or_default();
                return self.now_method(&name, args);
            }
            // A first-class `Iterator.prototype.<helper>` (map/filter/take/…) run
            // on the call's `this` iterator.
            if id == N_ITERATOR_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                return self.iterator_proto_helper(&name, this_val, args);
            }
            // A first-class `RegExp.prototype.<method>` (`exec`/`test`/`compile`/
            // `toString` or a `@@match`/… symbol method): brand-validation is per
            // method inside the dispatcher.
            // (By the cell's entry code, with no look at its name.)
            if id == N_REGEXP_PROTO_FN {
                let method = self
                    .realm
                    .bound_entry_at(handle)
                    .and_then(|(_, e)| super::native_entry::RxMethod::of_entry(e));
                return self.regexp_proto_dispatch(method, this_val, args, false);
            }
            // A `get RegExp.prototype.<accessor>` getter (source/flags/flag getters).
            if id == N_REGEXP_ACCESSOR {
                let name = self.realm.string_value(target).unwrap_or_default();
                return self.regexp_accessor_dispatch(&name, this_val);
            }
            // `get RegExp[Symbol.species]` — returns the `this` receiver.
            if id == N_REGEXP_SPECIES {
                return Ok(this_val);
            }
            // A branded `Intl.X.prototype` data method (resolvedOptions/formatToParts/
            // select/of/segment/ListFormat+RelativeTimeFormat format): RequireInternalSlot
            // on `this`, then delegate to the underlying method native.
            if id == N_INTL_PROTO_METHOD {
                return self.intl_proto_method_dispatch(this_val, target, args);
            }
            // A `get Intl.NumberFormat.prototype.format` / `…DateTimeFormat….format` /
            // `get Intl.Collator.prototype.compare` accessor: returns the per-instance
            // bound function.
            if id == N_INTL_BOUND_GETTER {
                return self.intl_bound_getter_dispatch(this_val, target);
            }
            // The per-instance bound `format`/`compare` function itself.
            if id == N_INTL_BOUND_CALL {
                return self.intl_bound_call_dispatch(target, args);
            }
            // A brand-checked `DisposableStack`/`AsyncDisposableStack` prototype
            // method (`use`/`adopt`/`defer`/`dispose`/`disposeAsync`/`move`): the
            // receiver carries the internal-slot brand. The dispatch reads
            // `self.this_val`, so set it for the duration of the call.
            if id == N_DISPOSABLE_STACK_PROTO || id == N_ASYNC_DISPOSABLE_STACK_PROTO {
                let is_async = id == N_ASYNC_DISPOSABLE_STACK_PROTO;
                let saved = core::mem::replace(&mut self.this_val, this_val);
                let r = self.dstack_proto_dispatch(is_async, target, args);
                self.this_val = saved;
                return r;
            }
            // The `get DisposableStack.prototype.disposed` /
            // `get AsyncDisposableStack.prototype.disposed` accessor — handled via
            // the native id below (it brand-checks `this_val`).
            // The dispose callback recorded by `adopt(value, onDispose)`.
            if id == N_DSTACK_ADOPT_CALL {
                return self.dstack_adopt_call(target);
            }
            // `GetDisposeMethod(V, async-dispose)`'s `@@dispose` fallback wrapper.
            if id == N_DISPOSE_SYNC_WRAP {
                return self.dispose_sync_wrap_call(target, this_val);
            }
            // A `ShadowRealm.prototype.<method>` (`evaluate`/`importValue`).
            if id == N_SHADOW_REALM_PROTO {
                let saved = core::mem::replace(&mut self.this_val, this_val);
                let r = self.shadow_realm_dispatch(target, args);
                self.this_val = saved;
                return r;
            }
            // A wrapped callable returned across a `ShadowRealm` boundary.
            if id == N_SHADOW_REALM_WRAPPED {
                return self.shadow_realm_wrapped_call(target, args);
            }
            // An `Intl.Locale.prototype` `get` accessor (language/script/region/…).
            if id == N_INTL_LOCALE_ACCESSOR {
                let name = self.realm.string_value(target).unwrap_or_default();
                return self.intl_locale_accessor_dispatch(this_val, &name);
            }
            // An `Intl.Locale.prototype` method (maximize/minimize/toString).
            if id == N_INTL_LOCALE_METHOD {
                let name = self.realm.string_value(target).unwrap_or_default();
                return self.intl_locale_method_dispatch(this_val, &name);
            }
            // An `Intl.DurationFormat.prototype` method (format/formatToParts/resolvedOptions).
            if id == N_INTL_DURATION_METHOD {
                let name = self.realm.string_value(target).unwrap_or_default();
                return self.intl_duration_method_dispatch(this_val, &name, args);
            }
            // A RegExp legacy static getter (Annex B.2.5): `target` carries the
            // field selector. Brand-check `this === %RegExp%` (only the original
            // constructor passes; a subclass / instance / primitive throws).
            if id == N_REGEXP_LEGACY_GET {
                let selector = self.realm.string_value(target).unwrap_or_default();
                if this_val.as_handle().map(Handle::from_raw)
                    != Some(self.regexp_constructor_handle()?)
                {
                    return Err(self.type_error(
                        "RegExp legacy static property getter called on a non-RegExp receiver",
                    ));
                }
                let st = self.realm.legacy_regexp();
                let bytes = match selector.as_str() {
                    "input" => st.input(),
                    "lastMatch" => st.last_match(),
                    "lastParen" => st.last_paren(),
                    "leftContext" => st.left_context(),
                    "rightContext" => st.right_context(),
                    s if s.starts_with('$') => st.paren(s[1..].parse().unwrap_or(0)),
                    _ => alloc::vec::Vec::new(),
                };
                return Ok(self.new_str_bytes(bytes));
            }
            // A `get %TypedArray%.prototype.<accessor>` getter: compute the
            // buffer/byteLength/byteOffset/length of the `this` typed array (or a
            // TypeError if `this` is not a typed array).
            if id == N_TYPED_ARRAY_ACCESSOR {
                let name = self.realm.string_value(target).unwrap_or_default();
                let Some(h) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|h| self.realm.typed_kind(*h).is_some())
                else {
                    return Err(self.type_error(&alloc::format!(
                        "get TypedArray.prototype.{name} called on a non-TypedArray object"
                    )));
                };
                let kind = self.realm.typed_kind(h).unwrap();
                let bpe = f64::from(TYPED_ARRAY_KINDS[kind as usize].1);
                return Ok(match name.as_str() {
                    "buffer" => self
                        .realm
                        .typed_array_object(h)
                        .map_or(NanBox::undefined(), |b| NanBox::handle(b.to_raw())),
                    "byteOffset" => {
                        // A detached or out-of-bounds view reports byteOffset 0.
                        let off = if self.typed_array_detached(h)
                            || self.realm.typed_array_out_of_bounds(h)
                        {
                            0
                        } else {
                            self.realm.typed_byte_offset(h).unwrap_or(0)
                        };
                        NanBox::number(off as f64)
                    }
                    "byteLength" => {
                        NanBox::number(self.realm.typed_len(h).unwrap_or(0) as f64 * bpe)
                    }
                    _ => NanBox::number(self.realm.typed_len(h).unwrap_or(0) as f64),
                });
            }
            // A `get DataView.prototype.<accessor>` getter (buffer/byteLength/
            // byteOffset): the `this` must have a `[[DataView]]` internal slot,
            // else a TypeError (RequireInternalSlot). A view over a detached
            // buffer reports `byteLength`/`byteOffset` 0 only after the detach
            // throw — here a detached buffer is a TypeError for byteLength.
            if id == N_DATA_VIEW_ACCESSOR {
                let name = self.realm.string_value(target).unwrap_or_default();
                let Some(h) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|h| self.realm.get_property(*h, DATA_VIEW_BUF).is_some())
                else {
                    return Err(self.type_error(&alloc::format!(
                        "get DataView.prototype.{name} called on a non-DataView object"
                    )));
                };
                let buf = self.realm.get_property(h, DATA_VIEW_BUF).unwrap();
                let buf_h = buf.as_handle().map(Handle::from_raw);
                // A detached buffer makes `byteLength`/`byteOffset` a TypeError; `buffer`
                // still returns the (detached) buffer.
                if name != "buffer"
                    && let Some(bh) = buf_h
                {
                    self.guard_detached_buffer(bh)?;
                    // IsViewOutOfBounds: a resizable buffer shrank under the view —
                    // `byteLength`/`byteOffset` then throw a TypeError too.
                    let total = self
                        .array_buffer_bytes(bh)
                        .and_then(|b| self.realm.bytes_len(b))
                        .unwrap_or(0);
                    let off = self
                        .realm
                        .get_property(h, DATA_VIEW_OFF)
                        .and_then(|n| n.as_number())
                        .unwrap_or(0.0) as usize;
                    let recorded = self
                        .realm
                        .get_property(h, DATA_VIEW_LEN)
                        .and_then(|n| n.as_number())
                        .map(|n| n as usize);
                    let oob = match recorded {
                        Some(len) => off.checked_add(len).is_none_or(|end| end > total),
                        None => off > total,
                    };
                    if oob {
                        return Err(self.type_error(&alloc::format!(
                            "get DataView.prototype.{name} on an out-of-bounds view"
                        )));
                    }
                }
                return Ok(match name.as_str() {
                    "buffer" => buf,
                    "byteOffset" => self
                        .realm
                        .get_property(h, DATA_VIEW_OFF)
                        .unwrap_or(NanBox::number(0.0)),
                    _ => {
                        // byteLength: an explicit recorded length, else the rest of
                        // the (live) buffer past the view's byte offset.
                        if let Some(len) = self
                            .realm
                            .get_property(h, DATA_VIEW_LEN)
                            .and_then(|n| n.as_number())
                        {
                            NanBox::number(len)
                        } else {
                            let total = buf_h
                                .and_then(|bh| self.array_buffer_bytes(bh))
                                .and_then(|bh| self.realm.bytes_len(bh))
                                .unwrap_or(0);
                            let off = self
                                .realm
                                .get_property(h, DATA_VIEW_OFF)
                                .and_then(|n| n.as_number())
                                .unwrap_or(0.0) as usize;
                            NanBox::number(total.saturating_sub(off) as f64)
                        }
                    }
                });
            }
            // A first-class `DataView.prototype.<method>` (getInt8/setFloat64/…):
            // the `this` must have a `[[DataView]]` internal slot, else a
            // TypeError; then dispatch through `call_method`.
            if id == N_DATA_VIEW_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let ok = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .is_some_and(|h| self.realm.get_property(h, DATA_VIEW_BUF).is_some());
                if !ok {
                    return Err(self.type_error(&alloc::format!(
                        "DataView.prototype.{name} called on a non-DataView object"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A `get ArrayBuffer.prototype.<accessor>` getter (byteLength/
            // maxByteLength/resizable/detached): the `this` must have an
            // `[[ArrayBufferData]]` internal slot, else a TypeError.
            if id == N_AB_ACCESSOR || id == N_SAB_ACCESSOR {
                let name = self.realm.string_value(target).unwrap_or_default();
                // The SAB getter requires a *shared* buffer receiver, the AB getter
                // a non-shared one — so `SharedArrayBuffer.prototype.byteLength` on
                // a plain `ArrayBuffer` (and vice versa) is a TypeError.
                let want_shared = id == N_SAB_ACCESSOR;
                let kind = if want_shared {
                    "SharedArrayBuffer"
                } else {
                    "ArrayBuffer"
                };
                let Some(h) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|h| self.realm.get_property(*h, ARRAY_BUFFER_BYTES).is_some())
                    .filter(|h| {
                        self.realm
                            .get_property(*h, SHARED_ARRAY_BUFFER_BRAND)
                            .is_some()
                            == want_shared
                    })
                else {
                    return Err(self.type_error(&alloc::format!(
                        "get {kind}.prototype.{name} called on an incompatible receiver"
                    )));
                };
                let detached = self.realm.get_property(h, ARRAY_BUFFER_DETACHED).is_some();
                let max = self.realm.get_property(h, ARRAY_BUFFER_MAXLEN);
                return Ok(match name.as_str() {
                    "detached" => NanBox::boolean(detached),
                    // `resizable` (ArrayBuffer) / `growable` (SharedArrayBuffer):
                    // both are true iff a `maxByteLength` was recorded.
                    "resizable" | "growable" => NanBox::boolean(max.is_some()),
                    // `immutable`: true iff the buffer is immutable and not detached.
                    "immutable" => NanBox::boolean(
                        !detached && self.realm.get_property(h, ARRAY_BUFFER_IMMUTABLE).is_some(),
                    ),
                    "byteLength" => {
                        if detached {
                            NanBox::number(0.0)
                        } else {
                            let len = self
                                .array_buffer_bytes(h)
                                .and_then(|bh| self.realm.bytes_len(bh))
                                .unwrap_or(0);
                            NanBox::number(len as f64)
                        }
                    }
                    // maxByteLength: the recorded max for a resizable buffer; else
                    // the current byteLength (0 once detached).
                    _ => match max {
                        Some(m) => m,
                        None => {
                            if detached {
                                NanBox::number(0.0)
                            } else {
                                let len = self
                                    .array_buffer_bytes(h)
                                    .and_then(|bh| self.realm.bytes_len(bh))
                                    .unwrap_or(0);
                                NanBox::number(len as f64)
                            }
                        }
                    },
                });
            }
            // A first-class `%TypedArray%.prototype.<method>`: reject a `this`
            // without a `[[TypedArrayName]]` internal slot, then dispatch directly
            // (no plain-Array conversion — the typed-array method returns a
            // same-kind view where the spec requires).
            if id == N_TYPED_ARRAY_PROTO_FN {
                let name = self.realm.string_value(target).unwrap_or_default();
                let th = this_val.as_handle().map(Handle::from_raw);
                let ok = th.is_some_and(|h| self.realm.typed_kind(h).is_some());
                if !ok {
                    return Err(self.type_error(&alloc::format!(
                        "TypedArray.prototype.{name} called on a non-TypedArray object"
                    )));
                }
                // (ValidateTypedArray — the detached-buffer TypeError — is applied
                // centrally in `call_method` for the data-accessing methods.)
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `Set.prototype.<method>`: the receiver must be a
            // non-weak Set (`[[SetData]]`), else a TypeError — so
            // `Set.prototype.add.call(new Map(), …)` / `.call({})` reject.
            if id == N_SET_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let ok = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.collection_is_set(h) == Some(true)
                        && !self.realm.collection_is_weak(h)
                });
                if !ok {
                    let what = self.realm.message_object_text(this_val);
                    return Err(self.type_error(&alloc::format!(
                        "Method Set.prototype.{name} called on incompatible receiver {what}"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `Map.prototype.<method>`: the receiver must be a
            // non-weak Map (`[[MapData]]`), else a TypeError.
            if id == N_MAP_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let ok = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.collection_is_set(h) == Some(false)
                        && !self.realm.collection_is_weak(h)
                });
                if !ok {
                    let what = self.realm.message_object_text(this_val);
                    return Err(self.type_error(&alloc::format!(
                        "Method Map.prototype.{name} called on incompatible receiver {what}"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `WeakMap.prototype.<method>`: the receiver must be a
            // WeakMap, else a TypeError.
            if id == N_WEAKMAP_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let ok = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.collection_is_set(h) == Some(false)
                        && self.realm.collection_is_weak(h)
                });
                if !ok {
                    let what = self.realm.message_object_text(this_val);
                    return Err(self.type_error(&alloc::format!(
                        "Method WeakMap.prototype.{name} called on incompatible receiver {what}"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `WeakSet.prototype.<method>`: the receiver must be a
            // WeakSet, else a TypeError.
            if id == N_WEAKSET_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                let ok = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.collection_is_set(h) == Some(true)
                        && self.realm.collection_is_weak(h)
                });
                if !ok {
                    let what = self.realm.message_object_text(this_val);
                    return Err(self.type_error(&alloc::format!(
                        "Method WeakSet.prototype.{name} called on incompatible receiver {what}"
                    )));
                }
                return Ok(self
                    .call_method(this_val, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A first-class `Array.prototype.<method>`: run that array method on the
            // call's `this` (e.g. `Array.prototype.slice.call(arguments)`).
            if id == N_ARRAY_PROTO_FN {
                let name = self.bound_method_name(id, target, entry);
                // `Promise.prototype.{then,catch,finally}` share the generic
                // `N_ARRAY_PROTO_FN` dispatch id, but they are Promise-specific and
                // must see the *raw* `this` value (no `ToObject` boxing): `then` and
                // `finally` brand-check and throw a `TypeError` for a primitive /
                // non-promise receiver, while `catch` performs a generic
                // `Invoke(this, "then", …)` that coerces a primitive `this` only for
                // the property lookup (calling the found `then` with the original
                // receiver). Routing them through the array-like boxing path silently
                // no-ops on a number/boolean receiver. No `Array.prototype` method
                // shares these names, so the name alone identifies the Promise method.
                if matches!(&*name, "then" | "catch" | "finally") {
                    return self.promise_proto_dispatch(&name, this_val, args);
                }
                // `Function.prototype.{call,apply,bind}` (no `Array.prototype`
                // method shares their names) reject a non-callable `this`
                // before any boxing: V8's message names the raw receiver.
                if matches!(&*name, "call" | "apply" | "bind") && !self.is_callable_value(this_val)
                {
                    let m = self.fn_proto_non_callable_message(&name, this_val);
                    return Err(self.type_error(&m));
                }
                // Every `Array.prototype` method begins with `ToObject(this value)`,
                // which throws a TypeError for `null`/`undefined`.
                if matches!(this_val.unpack(), Unpacked::Null | Unpacked::Undefined) {
                    let _ = name;
                    return Err(self.type_error("Cannot convert undefined or null to object"));
                }
                // ToObject(this): a primitive `this` (a boolean/number/string/
                // symbol/bigint, e.g. `Array.prototype.reduce.call("abc", …)`) is
                // boxed to its wrapper object so its array-like indexed properties
                // and `length` are read generically. A string primitive is a heap
                // value (`Cell::Str`) but still needs boxing into a `String`
                // wrapper so its per-unit indices are read as array-like.
                // A String/Symbol/BigInt primitive is a heap value (`Cell::Str`/
                // `Cell::Symbol`/`Cell::BigInt`) rather than an immediate, so
                // `as_handle()` is `Some`; it still needs boxing into its wrapper
                // object (a String wrapper's per-unit indices are read as array-like;
                // a Symbol/BigInt wrapper is what a method like `sort` returns).
                let is_boxable_prim = this_val.as_handle().map(Handle::from_raw).is_some_and(|h| {
                    self.realm.is_string_handle(h)
                        || self.realm.symbol_at(h).is_some()
                        || self.realm.is_bigint(h)
                });
                let this_obj = if this_val.as_handle().is_none() || is_boxable_prim {
                    self.coerce_to_object(this_val)
                } else {
                    this_val
                };
                // A typed-array `this` stays the view itself: the generic
                // algorithms read it through `Get(O, "length")` and per-index
                // `[[Get]]` and build a plain `Array` (see `call_method_inner`).
                let this_eff = this_obj;
                // Mark this as a generic `Array.prototype.<m>` application so a
                // primitive-wrapper `this` is treated as an array-like object
                // rather than unwrapped to its boxed primitive.
                self.array_proto_generic = true;
                return Ok(self
                    .call_method_entry(this_eff, &name, args)?
                    .unwrap_or(NanBox::undefined()));
            }
            // A readable static method: `target` is `[constructor, name]`. Route to the
            // constructor's static dispatch regardless of the call's `this` (so a detached
            // `var f = Number.isInteger; f(x)` works like `Number.isInteger(x)`).
            if id == N_STATIC_METHOD
                && let Some(v) = self.static_method_fast(target, args)
            {
                return Ok(v);
            }
            if id == N_STATIC_METHOD {
                let pair = self.realm.array_elements(target).map(<[_]>::to_vec);
                if let Some(pair) = pair
                    && let Some(ctor) = pair.first().copied()
                    && let Some(name_v) = pair.get(1).copied()
                    && let Some(name) = name_v
                        .as_handle()
                        .map(Handle::from_raw)
                        .and_then(|h| self.realm.string_value(h))
                {
                    // The `this`-aware statics (`Promise.resolve`/`reject` and the
                    // combinators) are generic over their receiver `C`: a call via
                    // `Promise.all.call(C, …)` must use `C`, not the bound
                    // constructor. Route the real `this_val` through `call_method`
                    // when it is an object; fall back to the bound constructor for a
                    // plain `Promise.all(…)` call (`this` = the constructor itself).
                    let this_aware = matches!(
                        name.as_str(),
                        "all"
                            | "race"
                            | "allSettled"
                            | "any"
                            | "allKeyed"
                            | "allSettledKeyed"
                            | "resolve"
                            | "reject"
                            | "withResolvers"
                            | "try"
                    );
                    // For a `this`-aware static, a non-object receiver (number,
                    // string, boolean, symbol, null, undefined — including a detached
                    // `const f = Promise.all; f([])` where `this` is undefined) is a
                    // TypeError up front (NewPromiseCapability / OrdinaryToObject would
                    // reject it). Otherwise the real `this` is the constructor `C`.
                    if this_aware && !self.is_object_value(this_val) {
                        return Err(self
                            .type_error(&alloc::format!("Promise.{name} called on a non-object")));
                    }
                    // The combinators and `resolve`/`reject`/`withResolvers` all run
                    // `NewPromiseCapability(C)`, which requires `C` (the receiver) to
                    // be a constructor — a non-constructor object (e.g.
                    // `Promise.all.call(eval)`, `Promise.resolve.call(eval)`) is a
                    // TypeError. We special-case it here because we know this is the
                    // genuine `Promise` static (not an unrelated same-named method,
                    // which the name-dispatch guard in `call_method` cannot tell apart).
                    let requires_ctor = matches!(
                        name.as_str(),
                        "all"
                            | "race"
                            | "allSettled"
                            | "any"
                            | "allKeyed"
                            | "allSettledKeyed"
                            | "resolve"
                            | "reject"
                            | "withResolvers"
                    );
                    if requires_ctor && !self.is_constructor(this_val) {
                        return Err(self.type_error(&alloc::format!(
                            "Promise.{name} called on a non-constructor"
                        )));
                    }
                    let recv = if this_aware { this_val } else { ctor };
                    return Ok(self
                        .call_method(recv, &name, args)?
                        .unwrap_or(NanBox::undefined()));
                }
                return Ok(NanBox::undefined());
            }
            // An Exported Function: invoke its store function through the
            // JS-value boundary.
            if id == N_WASM_CALL {
                return self.call_wasm_export(target, args);
            }
            if id == N_WASM_PROMISING_CALL {
                return self.wasm_promising_call(target, args);
            }
            if id == N_WASM_JSPI_FULFILLED || id == N_WASM_JSPI_REJECTED {
                return self.wasm_jspi_resume(id, target, args);
            }
            if id == N_WASM_GC_TRAP {
                return Err(self.type_error("WebAssembly GC objects are immutable from JavaScript"));
            }
            if id == N_WASM_STREAM_RESPONSE || id == N_WASM_STREAM_BYTES {
                return self.wasm_stream_step(id, target, args);
            }
            // The `WebAssembly.{Instance,Memory,Table,Global}.prototype`
            // accessors and methods, on their `this`.
            if matches!(
                id,
                N_WASM_GLOBAL_GET
                    | N_WASM_GLOBAL_SET
                    | N_WASM_MEM_BUFFER_GET
                    | N_WASM_MEM_GROW
                    | N_WASM_MEM_TO_FIXED
                    | N_WASM_MEM_TO_RESIZABLE
                    | N_WASM_TABLE_LEN
                    | N_WASM_TABLE_GET
                    | N_WASM_TABLE_SET
                    | N_WASM_TABLE_GROW
                    | N_WASM_INSTANCE_EXPORTS
                    | N_WASM_EXN_GETARG
                    | N_WASM_EXN_IS
                    | N_WASM_GLOBAL_TYPE
                    | N_WASM_MEM_TYPE
                    | N_WASM_TABLE_TYPE
                    | N_WASM_TAG_TYPE
                    | N_WASM_FUNC_TYPE
            ) {
                return self.wasm_proto_call(id, this_val, args);
            }
            let arg0 = args.first().copied().unwrap_or(NanBox::undefined());
            match id {
                // `%IntlSegmentsPrototype%.containing(index)`: the segment-data
                // object of the receiver's segment list whose `[index, index+len)`
                // range covers `index` (undefined out of range / non-integer).
                // `%IntlSegmentsPrototype%[@@iterator]()`: a Segment Iterator over
                // that list.
                N_INTL_SEGMENTS_ITER | N_INTL_SEGMENTS_CONTAINING => {
                    // `RequireInternalSlot(this, [[SegmentsSegmenter]])`: `this` must
                    // be a genuine Segments object (a foreign receiver — via
                    // `containing.call(x)` — throws a TypeError). Its slot holds the
                    // segment list.
                    let Some(target) = this_val
                        .as_handle()
                        .map(Handle::from_raw)
                        .and_then(|h| self.realm.get_property(h, "\u{0}segments"))
                        .and_then(|v| v.as_handle())
                        .map(Handle::from_raw)
                    else {
                        let m = if id == N_INTL_SEGMENTS_ITER {
                            "Segments.prototype[Symbol.iterator] called on a non-Segments object"
                        } else {
                            "Segments.prototype.containing called on a non-Segments object"
                        };
                        return Err(self.type_error(m));
                    };
                    if id == N_INTL_SEGMENTS_ITER {
                        let values = self
                            .realm
                            .array_elements(target)
                            .map(<[_]>::to_vec)
                            .unwrap_or_default();
                        return Ok(self.make_builtin_iterator(values, "Segmenter String Iterator"));
                    }
                    // ToIntegerOrInfinity(index): a Symbol/BigInt throws; NaN → 0.
                    let idx = self.coerce_to_integer_or_infinity(arg0)?;
                    let mut result = NanBox::undefined();
                    if idx.is_finite() && idx >= 0.0 {
                        let idx = idx as usize;
                        if let Some(elems) = self.realm.array_elements(target).map(<[_]>::to_vec) {
                            // Segments are contiguous and ordered; the containing one
                            // is the last whose `index <= idx`, provided `idx` is
                            // within the input length.
                            let input_len = elems
                                .first()
                                .and_then(|e| e.as_handle())
                                .map(Handle::from_raw)
                                .and_then(|h| self.realm.get_property(h, "input"))
                                .and_then(|v| v.as_handle())
                                .map(Handle::from_raw)
                                .and_then(|ih| self.realm.string_utf16_len(ih))
                                .unwrap_or(0);
                            if idx < input_len {
                                for e in &elems {
                                    let start = e
                                        .as_handle()
                                        .map(Handle::from_raw)
                                        .and_then(|h| self.realm.get_property(h, "index"))
                                        .and_then(|v| v.as_number())
                                        .unwrap_or(-1.0);
                                    if start >= 0.0 && start as usize <= idx {
                                        result = *e;
                                    }
                                }
                            }
                        }
                    }
                    return Ok(result);
                }
                N_RESOLVE | N_REJECT => {
                    // Invoking a promise's resolve function commits its
                    // `[[AlreadyResolved]]` flag (even when settlement is deferred to
                    // a thenable job), so a later resolve or reject from the same
                    // pair is a no-op.
                    if let Some(st) = self.realm.promise_state_mut(target) {
                        if st.already_resolved {
                            return Ok(NanBox::undefined());
                        }
                        st.already_resolved = true;
                    }
                    if id == N_RESOLVE {
                        self.resolve_with(target, arg0)
                    } else {
                        self.settle(target, arg0, false)
                    }
                }
                N_THENABLE_RESOLVE | N_THENABLE_REJECT => {
                    let done = self
                        .realm
                        .get_property(target, THENABLE_DONE)
                        .is_some_and(|v| self.realm.truthy(v));
                    let promise = self
                        .realm
                        .get_property(target, THENABLE_PROMISE)
                        .and_then(|v| v.as_handle())
                        .map(Handle::from_raw);
                    if let (false, Some(p)) = (done, promise) {
                        self.realm.set_hidden_property(
                            target,
                            THENABLE_DONE,
                            NanBox::boolean(true),
                        );
                        if id == N_THENABLE_RESOLVE {
                            self.resolve_with(p, arg0);
                        } else {
                            self.settle(p, arg0, false);
                        }
                    }
                }
                // A finite-timeout `Atomics.waitAsync` waiter's macrotask: if its
                // promise (`target`) is still parked, settle it `"timed-out"`.
                N_ATOMICS_ASYNC_TIMEOUT => self.atomics_wait_async_timeout(target),
                // The `revoke` function from `Proxy.revocable`.
                N_PROXY_REVOKE => self.realm.revoke_proxy(target),
                // An async coroutine resume reaction: `target` is the controller
                // object; resume the parked body with the settled value (fulfil) or
                // by throwing the rejection reason at the `await` point.
                // A bytecode-VM async generator or async function frame
                // parked on an `await`.
                N_ASYNC_RESUME_FULFILL | N_ASYNC_RESUME_REJECT
                    if self.async_frame_of(target).is_some() =>
                {
                    self.run_async_resume(id, target, arg0, false)?;
                }
                // `AsyncFromSyncIteratorContinuation` reactions on the settled
                // `valueWrapper`: `target` is the `[done, syncIterator]` state.
                N_ASYNC_FROM_SYNC_UNWRAP => {
                    let done = self
                        .realm
                        .array_elements(target)
                        .and_then(|e| e.first().copied())
                        .is_some_and(|v| self.realm.truthy(v));
                    return Ok(self.gen_result(arg0, done));
                }
                N_ASYNC_FROM_SYNC_CLOSE => {
                    if let Some(ih) = self
                        .realm
                        .array_elements(target)
                        .and_then(|e| e.get(1).copied())
                        .and_then(|v| v.as_handle())
                        .map(Handle::from_raw)
                    {
                        // IteratorClose under a throw completion: the original
                        // rejection wins, so any error from `return()` is dropped.
                        let _ = self.iterator_close(ih);
                    }
                    return Err(ExecError::Throw(arg0));
                }
                // `NewPromiseCapability` executor: capture (resolve, reject) into the
                // bound state object. Per spec, each may be set only once.
                N_PROMISE_CAPABILITY_EXECUTOR => {
                    let resolve = args.first().copied().unwrap_or(NanBox::undefined());
                    let reject = args.get(1).copied().unwrap_or(NanBox::undefined());
                    // GetCapabilitiesExecutor (27.2.1.5.1): it is an error only if a
                    // *non-undefined* resolve/reject was already captured (a prior
                    // call with `undefined`s is allowed and overwritten).
                    let prev_resolve = self
                        .realm
                        .get_property(target, PCAP_RESOLVE)
                        .unwrap_or(NanBox::undefined());
                    let prev_reject = self
                        .realm
                        .get_property(target, PCAP_REJECT)
                        .unwrap_or(NanBox::undefined());
                    if !matches!(prev_resolve.unpack(), Unpacked::Undefined)
                        || !matches!(prev_reject.unpack(), Unpacked::Undefined)
                    {
                        return Err(self.type_error(
                            "Promise capability executor already invoked with non-undefined values",
                        ));
                    }
                    self.realm
                        .set_hidden_property(target, PCAP_RESOLVE, resolve);
                    self.realm.set_hidden_property(target, PCAP_REJECT, reject);
                    return Ok(NanBox::undefined());
                }
                // Promise combinator resolve/reject element closures.
                N_PROMISE_ALL_ELEMENT => return self.promise_all_element(target, arg0),
                N_PROMISE_ALLSETTLED_FULFILL => {
                    return self.promise_allsettled_element(target, arg0, true);
                }
                N_PROMISE_ALLSETTLED_REJECT => {
                    return self.promise_allsettled_element(target, arg0, false);
                }
                N_PROMISE_ANY_ELEMENT => return self.promise_any_element(target, arg0),
                N_PROMISE_ALLKEYED_ELEMENT => {
                    return self.promise_all_keyed_element(target, arg0);
                }
                N_PROMISE_ALLSETTLEDKEYED_FULFILL => {
                    return self.promise_allsettled_keyed_element(target, arg0, true);
                }
                N_PROMISE_ALLSETTLEDKEYED_REJECT => {
                    return self.promise_allsettled_keyed_element(target, arg0, false);
                }
                // Async module evaluation continuations (16.2.1.5.3.3 / .4): the
                // bound target is a string holding the module's resolved key.
                #[cfg(all(feature = "module", feature = "std"))]
                N_MODULE_FULFILLED => {
                    if let Some(key) = self.realm.string_value(target) {
                        self.async_module_execution_fulfilled(&key);
                    }
                    return Ok(NanBox::undefined());
                }
                #[cfg(all(feature = "module", feature = "std"))]
                N_MODULE_REJECTED => {
                    if let Some(key) = self.realm.string_value(target) {
                        self.async_module_execution_rejected(&key, arg0);
                    }
                    return Ok(NanBox::undefined());
                }
                // `ContinueDynamicImport` continuations and its deferred job.
                #[cfg(all(feature = "module", feature = "std"))]
                N_DYNAMIC_IMPORT_FULFILLED => {
                    self.dynamic_import_fulfilled(target);
                    return Ok(NanBox::undefined());
                }
                #[cfg(all(feature = "module", feature = "std"))]
                N_DYNAMIC_IMPORT_REJECTED => {
                    self.dynamic_import_rejected(target, arg0);
                    return Ok(NanBox::undefined());
                }
                #[cfg(all(feature = "module", feature = "std"))]
                N_DYNAMIC_IMPORT_JOB => {
                    self.run_dynamic_import_job(target);
                    return Ok(NanBox::undefined());
                }
                #[cfg(all(feature = "module", feature = "std"))]
                N_SAFE_ALL_FULFILL => {
                    self.safe_promise_all_element(target, arg0, true);
                    return Ok(NanBox::undefined());
                }
                #[cfg(all(feature = "module", feature = "std"))]
                N_SAFE_ALL_REJECT => {
                    self.safe_promise_all_element(target, arg0, false);
                    return Ok(NanBox::undefined());
                }
                N_PROMISE_THEN_FINALLY => return self.promise_finally_thunk(target, arg0, true),
                N_PROMISE_CATCH_FINALLY => return self.promise_finally_thunk(target, arg0, false),
                // Value/throw thunks: ignore the (one) argument and return/throw the
                // captured value.
                N_PROMISE_VALUE_THUNK => {
                    return Ok(self
                        .realm
                        .get_property(target, PFIN_VALUE)
                        .unwrap_or(NanBox::undefined()));
                }
                N_PROMISE_THROW_THUNK => {
                    let v = self
                        .realm
                        .get_property(target, PFIN_VALUE)
                        .unwrap_or(NanBox::undefined());
                    return Err(ExecError::Throw(v));
                }
                _ => {}
            }
            return Ok(NanBox::undefined());
        }
        // A handle that is not any kind of callable (an ordinary object, an
        // array, …): calling it is a catchable JS `TypeError`.
        let m = self.new_str("is not a function");
        Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))))
    }

    /// `GetPrototypeFromConstructor(newTarget, default)` performed spec-correctly —
    /// invoking an own `prototype` *accessor* on `new_target` and propagating an
    /// abrupt getter — unlike a plain stored-value read via `get_property`, which
    /// cannot observe a throw. Used where the spec must
    /// surface a throwing `prototype` getter (built-in constructors driven by
    /// `Reflect.construct` / a subclass `super()`). Falls back to `default` when
    /// `new_target` equals the callee, or its `prototype` is a non-object.
    pub(crate) fn instance_proto_checked(
        &mut self,
        new_target: NanBox,
        callee: NanBox,
        default: Option<Handle>,
    ) -> Result<Option<Handle>, ExecError> {
        if new_target.as_handle().is_none() || new_target.as_handle() == callee.as_handle() {
            return Ok(default);
        }
        let Some(nt) = new_target.as_handle().map(Handle::from_raw) else {
            return Ok(default);
        };
        self.get_proto_from_constructor(nt, default)
    }

    /// `Get(newTarget, "prototype")`: invoke an own accessor (propagating an abrupt
    /// getter); read an own *data* `prototype` override straight; else `read_member`
    /// yields a function's intrinsic `.prototype`.
    pub(crate) fn read_constructor_prototype(&mut self, nt: Handle) -> Result<NanBox, ExecError> {
        if self.realm.accessor(nt, "prototype").is_some() {
            let key = self.new_str("prototype");
            self.read_member_value(nt, key)
        } else if self.realm.has_own(nt, "prototype") {
            Ok(self
                .realm
                .get_property(nt, "prototype")
                .unwrap_or(NanBox::undefined()))
        } else {
            self.read_member(nt, "prototype")
        }
    }

    /// `GetPrototypeFromConstructor(nt, intrinsicDefaultProto)` proper — reads
    /// `Get(nt, "prototype")` (propagating a throwing accessor), using it when it is
    /// an Object, else the intrinsic `default` from `GetFunctionRealm(nt)`'s realm.
    /// Unlike [`instance_proto_checked`](Self::instance_proto_checked) this has no
    /// `nt == callee` shortcut, so it also serves the ordinary-function construct
    /// path (where the callee's *own* reassigned `.prototype` must be observed).
    pub(crate) fn get_proto_from_constructor(
        &mut self,
        nt: Handle,
        default: Option<Handle>,
    ) -> Result<Option<Handle>, ExecError> {
        let proto = self.read_constructor_prototype(nt)?;
        if self.is_object_value(proto) {
            Ok(proto.as_handle().map(Handle::from_raw))
        } else {
            // `Type(proto)` is not Object → intrinsic default from
            // `GetFunctionRealm(newTarget)` (spec step 4): a cross-realm newTarget
            // supplies its own realm's intrinsic. `GetFunctionRealm` itself throws
            // a TypeError when the chain reaches a **revoked** proxy, which has no
            // realm to report (7.3.22 step 4.a) — reachable when the `get`
            // trap that produced the non-object `prototype` revoked the proxy.
            self.guard_function_realm(nt)?;
            Ok(self.realm_default_proto(default, nt))
        }
    }

    /// `Function.prototype.bind` steps 5-8: the `length` of a bound function.
    ///
    /// `0` unless the target has an **own** `length` — an inherited one is ignored
    /// — whose value is a **Number**; otherwise
    /// `max(ToIntegerOrInfinity(length) − argCount, 0)`. The own-property test
    /// accounts for a callable's synthesized `length` (which has no physical slot
    /// but is still an own property, unless it was deleted); the value itself is
    /// read with `read_member` so a `defineProperty` override is observed and a
    /// throwing accessor propagates.
    pub(crate) fn bound_function_length(
        &mut self,
        target: Option<Handle>,
        arg_count: usize,
    ) -> Result<f64, ExecError> {
        let Some(t) = target else { return Ok(0.0) };
        // `HasOwnProperty(Target, "length")` is `[[GetOwnProperty]]` — on a proxy
        // that is the `getOwnPropertyDescriptor` trap, which the physical `has_own`
        // never fires, so a proxy target always reported length 0.
        let has_own = if self.realm.proxy_at(t).is_some() {
            !matches!(
                self.descriptor_of(t, "length")?.unpack(),
                Unpacked::Undefined
            )
        } else {
            self.realm.has_own(t, "length")
                || ((self.realm.is_callable_cell(t) || self.realm.is_vm_function(t))
                    && self.fn_meta_synthesizable(t, "length"))
        };
        if !has_own {
            return Ok(0.0);
        }
        let len_val = self.read_member(t, "length")?;
        let Unpacked::Number(n) = len_val.unpack() else {
            return Ok(0.0);
        };
        if n.is_nan() {
            return Ok(0.0);
        }
        // `trunc_toward_zero` leaves `±∞` unchanged, so `+∞ → +∞` and `-∞ → 0`
        // (via `max`) fall out naturally.
        Ok((trunc_toward_zero(n) - arg_count as f64).max(0.0))
    }

    /// Builds a `TypeError` from the realm the callable `f` belongs to.
    ///
    /// A built-in method runs with its own function object's realm as the running
    /// execution context, so the errors it raises come from *that* realm's
    /// intrinsics. The name-based method fast paths never push such a context (they
    /// never resolve the method object at all), so a cross-realm receiver would
    /// otherwise report the main realm's `%TypeError%`.
    pub(crate) fn type_error_in_realm_of(&mut self, f: Handle, msg: &str) -> ExecError {
        let realm = self.get_function_realm(f);
        let guard = self.enter_realm(realm);
        let e = self.type_error(msg);
        self.leave_realm(guard);
        e
    }

    /// `GetFunctionRealm`'s abrupt case: a bound-function/proxy chain that reaches
    /// a revoked proxy has no realm, and the spec throws a `TypeError` rather than
    /// falling back to any realm.
    pub(crate) fn guard_function_realm(&mut self, f: Handle) -> Result<(), ExecError> {
        let mut cur = f;
        // The chain is finite (each link is a distinct object), but bound/proxy
        // cycles are conceivable through user code — bound the walk.
        for _ in 0..1000 {
            if self.realm.proxy_revoked(cur) {
                return Err(self.type_error("Cannot get the function realm of a revoked proxy"));
            }
            let next = self
                .realm
                .get_property(cur, BOUND_TARGET)
                .and_then(|t| t.as_handle())
                .map(Handle::from_raw)
                .or_else(|| self.realm.proxy_at(cur).map(|(t, _)| t));
            match next {
                Some(n) => cur = n,
                None => return Ok(()),
            }
        }
        Ok(())
    }

    /// `GetPrototypeFromConstructor(newTarget, "%Intl.X.prototype%")` for an Intl
    /// service constructor: reads `newTarget.prototype` (propagating a throwing
    /// accessor — e.g. a poisoned getter — and honoring a cross-realm newTarget's
    /// own-realm intrinsic), defaulting to this realm's `%Intl.<ctor_id>.prototype%`.
    /// Must be called *before* the instance is initialized (the prototype read
    /// precedes option evaluation per OrdinaryCreateFromConstructor).
    pub(crate) fn intl_instance_proto(
        &mut self,
        ctor_id: u16,
        native_new_target: NanBox,
        callee: NanBox,
    ) -> Result<Option<Handle>, ExecError> {
        let default = self.realm.intl_prototype(ctor_id);
        if native_new_target.as_handle().is_none()
            || native_new_target.as_handle() == callee.as_handle()
        {
            return Ok(default);
        }
        let Some(nt) = native_new_target.as_handle().map(Handle::from_raw) else {
            return Ok(default);
        };
        let proto = self.read_constructor_prototype(nt)?;
        if self.is_object_value(proto) {
            return Ok(proto.as_handle().map(Handle::from_raw));
        }
        // Non-object `.prototype` → the `%Intl.<ctor>.prototype%` intrinsic of
        // `GetFunctionRealm(newTarget)`'s realm, which itself throws a TypeError
        // when the newTarget chain reaches a revoked proxy. The generic
        // `realm_default_proto`
        // cannot resolve these (an `Intl` service constructor is nested under the
        // `Intl` namespace, not a bare global), so consult the target realm's own
        // captured Intl prototype cache directly.
        self.guard_function_realm(nt)?;
        Ok(self.realm_intl_default_proto(ctor_id, default, nt))
    }

    /// `GetPrototypeFromConstructor` step 4 specialized for `Intl` services: the
    /// intrinsic `%Intl.<ctor_id>.prototype%` belonging to `GetFunctionRealm(nt)`'s
    /// realm. Returns the current realm's `default` for a main-realm (or
    /// unresolved) `newTarget`, so same-realm construction is never perturbed.
    fn realm_intl_default_proto(
        &self,
        ctor_id: u16,
        default: Option<Handle>,
        nt: Handle,
    ) -> Option<Handle> {
        match self.get_function_realm(nt) {
            Some(i) if i < self.created_realms.len() => self.created_realms[i]
                .intl_protos
                .get(&ctor_id)
                .copied()
                .or(default),
            _ => default,
        }
    }

    /// `GetFunctionRealm(func)` — the index (into `created_realms`) of the
    /// `$262.createRealm()` realm a callable belongs to, or `None` for the main
    /// realm. A bound function forwards to its `[[BoundTargetFunction]]`; a Proxy
    /// forwards to its `[[ProxyTarget]]` (a revoked proxy has no realm here → the
    /// main realm). An ordinary/native function is looked up in the `fn_realm`
    /// side table (absent ⇒ main realm).
    pub(crate) fn get_function_realm(&self, f: Handle) -> Option<usize> {
        // Every path below ends in a function's realm record, so with no
        // created realm the answer is `None` — skip the hidden-property reads
        // (the common single-realm case, on every host-side call). (A live
        // function of a created realm keeps it alive.)
        if self.created_realms.is_empty() {
            return None;
        }
        // A function cell (never a bound function object or a proxy) is its
        // own realm's: one no created realm owns is the main realm's.
        if self.realm.is_callable_cell(f) || self.realm.is_vm_function(f) {
            // (No bound function object nor proxy: its own entry.)
            return self.fn_realm_of(f.to_raw());
        }
        if let Some(target) = self.realm.get_property(f, BOUND_TARGET)
            && let Some(th) = target.as_handle().map(Handle::from_raw)
        {
            return self.get_function_realm(th);
        }
        if let Some((target, _)) = self.realm.proxy_at(f) {
            return self.get_function_realm(target);
        }
        // (A created realm's RegExp is noted in the per-slot table too, for
        // its default `[[Prototype]]`: it is no function of that realm.)
        if self.realm.regexp_flags(f).is_some() {
            return None;
        }
        self.fn_realm_of(f.to_raw())
    }

    /// The `created_realms` index of the realm a *captured closure scope* roots
    /// at — a function defined inside a `$262.createRealm()` realm's code (e.g.
    /// via that realm's `eval`) captures a scope chain whose root is that realm's
    /// global scope, so this identifies the closure's realm even when it was never
    /// entered in the `fn_realm` side table. `None` for the main realm.
    pub(crate) fn realm_of_scope(&self, scope: &Scope) -> Option<usize> {
        let root = scope.root_scope();
        self.created_realms
            .iter()
            .position(|r| r.global_scope.ptr_eq(&root))
    }

    /// `GetPrototypeFromConstructor` step 4: when a `newTarget`'s `.prototype` is
    /// not an Object, the intrinsic default proto must be taken from *that
    /// constructor's realm*, not the currently-running realm. Given the current
    /// realm's intrinsic `default` proto and the `newTarget` handle, this returns
    /// the equivalent intrinsic proto in `GetFunctionRealm(newTarget)`'s realm —
    /// or `default` unchanged when `newTarget` belongs to the main realm (the
    /// common case, so same-realm construction is never perturbed) or the lookup
    /// cannot be resolved. The intrinsic is identified by `default.constructor.name`
    /// and re-resolved against the target realm's global object.
    pub(crate) fn realm_default_proto(
        &mut self,
        default: Option<Handle>,
        nt: Handle,
    ) -> Option<Handle> {
        let Some(def) = default else { return default };
        let Some(idx) = self.get_function_realm(nt) else {
            return default;
        };
        if idx >= self.created_realms.len() {
            return default;
        }
        // The intrinsic's name from `default.constructor.name` (an own data
        // property on every built-in prototype, e.g. `%Map.prototype%.constructor`
        // is `Map`, whose `name` is `"Map"`).
        let name = self
            .realm
            .get_property(def, "constructor")
            .and_then(|c| c.as_handle())
            .map(Handle::from_raw)
            .and_then(|ctor| self.realm.get_property(ctor, "name"))
            .map(|n| self.realm.to_display_string(n));
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            return default;
        };
        // Re-resolve `<name>.prototype` against the target realm's global object.
        let gt = self.created_realms[idx].global_this;
        let other = gt
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|g| self.realm.get_property(g, &name))
            .and_then(|c| c.as_handle())
            .map(Handle::from_raw)
            .and_then(|ctor| self.realm.get_property(ctor, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw);
        other.or(default)
    }

    /// `GetPrototypeFromConstructor` step 4 specialized for the dynamic-function
    /// families whose constructor is *not* a bare global — `%GeneratorFunction%`,
    /// `%AsyncFunction%`, `%AsyncGeneratorFunction%` (reached only as
    /// `Object.getPrototypeOf(function*(){}).constructor` etc.). The generic
    /// [`realm_default_proto`](Self::realm_default_proto) cannot resolve these
    /// (it re-reads `<constructor.name>` off the target realm's *global object*,
    /// where these names are absent), so this consults `GetFunctionRealm(nt)`'s
    /// realm directly: it enters that realm's global scope and (re)builds the
    /// kind-appropriate `%…Function.prototype%` there (cached on the realm's own
    /// `Iterator` constructor). Returns the current realm's `default` for a
    /// main-realm (or unresolved) `newTarget`, so same-realm construction is never
    /// perturbed. `keyword` is the CreateDynamicFunction kind ("function*",
    /// "async function", "async function*"); a plain "function" never routes here.
    pub(crate) fn realm_family_fn_proto(
        &mut self,
        nt: Handle,
        keyword: &str,
        default: Option<Handle>,
    ) -> Option<Handle> {
        let Some(idx) = self.get_function_realm(nt) else {
            return default;
        };
        if idx >= self.created_realms.len() {
            return default;
        }
        // Enter the target realm (global object, scope and intrinsics) so the
        // family-prototype builder resolves *its* `Iterator`/`Function` and caches
        // onto *its* constructors, then restore the caller's.
        let guard = self.enter_realm(Some(idx));
        let proto = match keyword {
            "function*" => self.generator_function_prototype(),
            "async function*" => self.async_generator_function_prototype(),
            "async function" => self.async_function_prototype(),
            _ => None,
        };
        self.leave_realm(guard);
        proto.or(default)
    }

    /// `GetPrototypeFromConstructor` step 4 for an intrinsic whose constructor is
    /// bound at a known global `name` (e.g. `"Iterator"`): the `<name>.prototype`
    /// object of `GetFunctionRealm(nt)`'s realm. Unlike
    /// [`realm_default_proto`](Self::realm_default_proto) it does not read
    /// `default.constructor.name` (which fails when `constructor` is an *accessor*,
    /// as on `%Iterator.prototype%`) — the caller supplies the name directly.
    /// Returns `default` for a main-realm (or unresolved) `nt`.
    fn realm_named_proto(&self, name: &str, default: Option<Handle>, nt: Handle) -> Option<Handle> {
        let Some(idx) = self.get_function_realm(nt) else {
            return default;
        };
        if idx >= self.created_realms.len() {
            return default;
        }
        self.created_realms[idx]
            .global_this
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|g| self.realm.get_property(g, name))
            .and_then(|c| c.as_handle())
            .map(Handle::from_raw)
            .and_then(|ctor| self.realm.get_property(ctor, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
            .or(default)
    }

    /// The intrinsic `.prototype` object handle for a constructor bound at the
    /// given global `name` (e.g. `"Map"` → `Map.prototype`).
    /// A fresh `Map`/`Set` cell whose `[[Prototype]]` is the realm's
    /// `%Map.prototype%` / `%Set.prototype%`. `Realm::new_collection` alone leaves
    /// the cell proto-less (`Object.getPrototypeOf` on it reads `null`), so every
    /// engine-built collection — `Set.prototype.union`/`intersection`/`difference`/
    /// `symmetricDifference`, `Map.groupBy` — must link the prototype the way the
    /// `Map`/`Set` constructor does. Per spec these results are always plain
    /// `%Set.prototype%`-based objects (no `@@species`, no subclass).
    pub(crate) fn new_collection_object(&mut self, is_set: bool) -> Handle {
        let handle = self.realm.new_collection(is_set);
        if let Some(proto) = self.intrinsic_proto(if is_set { "Set" } else { "Map" }) {
            self.realm.set_native_proto(handle, proto);
        }
        handle
    }

    pub(crate) fn intrinsic_proto(&mut self, name: &str) -> Option<Handle> {
        // Resolved from the **running realm's** global scope (which `enter_realm`
        // swaps), not the caller's lexical scope: a built-in constructing a value
        // while a `$262.createRealm()` realm is running must link *that* realm's
        // prototype, and must never see a user's block-scoped `let Map = …`.
        self.intrinsic_global(name)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
    }

    /// `new Callee(args)` — supports the built-in `Map`/`Set` constructors
    /// (optionally seeded from an iterable argument).
    pub(crate) fn construct(
        &mut self,
        callee: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // Numbered as a call is (see `call_with_this`).
        let outer = self.call_serial;
        let hr = &mut self.realm.host_roots;
        hr.serial = hr.serial.wrapping_add(1);
        self.call_serial = hr.serial;
        let r = self.construct_serial(callee, args);
        self.call_serial = outer;
        r
    }

    /// [`construct`](Self::construct) once numbered: an audited segment
    /// (see `crate::realm::host_roots`) when it came straight from a VM frame
    /// and the constructor is one whose user code is a VM constructor's body,
    /// a bound constructor's target, a proxy's `construct` trap, or the
    /// argument coercions of `Date` / `Error` / `RegExp` (each holding
    /// nothing those calls' roots do not cover).
    fn construct_serial(&mut self, callee: NanBox, args: &[NanBox]) -> Result<NanBox, ExecError> {
        // `new Uint8Array(n)` and its kin: nothing to dispatch, enter or frame.
        if let Some(v) = self.typed_array_construct_fast(callee, args) {
            return Ok(v);
        }
        // A built-in constructor called while VM code runs: an activation in
        // stack traces (`at new Promise (<anonymous>)`).
        if !self.realm.vm_frames.is_empty() && self.builtin_has_frame(callee) {
            let mark = self
                .realm
                .push_native_frame(callee, NanBox::undefined(), true);
            let r = self.construct_serial_framed(callee, args);
            self.realm.pop_native_frame(mark);
            return r;
        }
        self.construct_serial_framed(callee, args)
    }

    /// [`construct_serial`](Self::construct_serial) once its frame is entered.
    fn construct_serial_framed(
        &mut self,
        callee: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        if self.realm.host_roots.activation(self.call_serial) != 0 && self.audited_ctor(callee) {
            let mut sc = self.audited_scope(&[callee]);
            sc.realm.host_roots.vals.extend_from_slice(args);
            return sc.construct_serial_body(callee, args);
        }
        self.construct_serial_body(callee, args)
    }

    /// Whether [`construct_serial`](Self::construct_serial) of `callee` may
    /// run as an audited segment.
    fn audited_ctor(&self, callee: NanBox) -> bool {
        let Some(h) = callee.as_handle().map(Handle::from_raw) else {
            return false;
        };
        if self.realm.is_vm_function(h) || self.realm.proxy_at(h).is_some() {
            return true;
        }
        match self.realm.native_at(h) {
            Some(id) => {
                id == N_DATE
                    || id == N_REGEXP
                    || (N_ERROR_BASE..N_ERROR_BASE + ERROR_NAMES.len() as u16).contains(&id)
                        && id != N_ERROR_BASE + 5
            }
            None => {
                self.realm.bound_native_at(h).is_none()
                    && self.realm.get_property(h, BOUND_TARGET).is_some()
            }
        }
    }

    /// The body of [`construct_serial`](Self::construct_serial).
    fn construct_serial_body(
        &mut self,
        callee: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, ExecError> {
        // Enter the constructor's realm for the duration of the construction, so a
        // cross-realm `new other.Function(...)` (whose body scope, sloppy-`this`,
        // and generated intrinsics come from *its* realm's globals) and a
        // cross-realm dynamic `Function`/`GeneratorFunction` build against the
        // right global environment. A same-realm `new` is the `Unchanged` fast path.
        //
        // Only enter for an *actual* constructor: `new otherRealm.parseInt(0)`
        // (a non-constructor) must throw the *current* realm's `%TypeError%` — the
        // "not a constructor" check is performed by the running execution context,
        // before any [[Construct]] would consult the callee's realm.
        let callee_h = callee.as_handle().map(Handle::from_raw);
        // A bytecode-VM function is constructed on the VM — when `new.target` is
        // the function itself. A distinct one (`Reflect.construct(F, a, NT)`, a
        // subclass `super()`) is not modelled across the tiers yet: fault the run.
        if let Some(table) = self.vm_table.clone()
            && callee_h.is_some_and(|h| self.realm.is_vm_function(h))
        {
            // `new.target`: a `Reflect.construct`/`super()` one, else the callee.
            let new_target = self.reflect_new_target.take().unwrap_or(callee);
            // Inside an audited segment (whose scope roots the callee and the
            // arguments) the body may collect, `new.target` rooted too.
            let collect = self.audited();
            if !collect {
                return crate::nbvm::construct_vm_function(self, &table, callee, args, new_target)
                    .map_err(super::vm_to_exec);
            }
            self.audit_hold(new_target);
            let pin = self.realm.alloc_segment_call();
            let r =
                crate::nbvm::construct_vm_function_in(self, &table, callee, args, new_target, true)
                    .map_err(super::vm_to_exec);
            self.realm.alloc_segment_resume(pin);
            return r;
        }
        let realm = if !self.is_constructor_value(callee)
            // See `call_with_this`: a Proxy's `[[Construct]]` runs in the caller's
            // realm, so its `construct` trap's `argArray` is created there.
            || callee_h.is_some_and(|h| self.realm.proxy_at(h).is_some())
        {
            self.cur_realm
        } else {
            callee_h.and_then(|h| self.get_function_realm(h))
        };
        let guard = self.enter_realm(realm);
        let r = self.construct_inner(callee, args);
        self.leave_realm(guard);
        r
    }

    fn construct_inner(&mut self, callee: NanBox, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let Some(raw) = callee.as_handle() else {
            // `new` on a primitive is a catchable JS `TypeError`.
            let m = self.new_str("is not a constructor");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        };
        let handle = Handle::from_raw(raw);
        // `new someProxy(...)`: route through the `construct` trap, or construct
        // the target.
        if let Some((target, handler)) = self.realm.proxy_at(handle) {
            self.guard_revoked(handle, "construct")?;
            // A proxy has a `[[Construct]]` only when its target is a
            // constructor (ProxyCreate step 7.b).
            if !self.is_constructor_value(NanBox::handle(target.to_raw())) {
                let m = self.new_str("proxy is not a constructor");
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
            // newTarget is an explicit `Reflect.construct` newTarget if present,
            // else the proxy itself. It is captured *before* the trap lookup, which
            // can run arbitrary JS (a proxy handler / an accessor) and would
            // otherwise consume or overwrite the pending value.
            let new_target = self.reflect_new_target.take().unwrap_or(callee);
            // `GetMethod(handler, "construct")` is a full `[[Get]]` — see the
            // `apply` trap in `call_with_this` for why the raw slot read is wrong.
            if let Some(trap) = self.proxy_trap(handler, "construct")? {
                let arr = self.realm.new_array(args.to_vec());
                let target_box = NanBox::handle(target.to_raw());
                let handler_box = NanBox::handle(handler.to_raw());
                let result = self.call_audited(
                    trap,
                    handler_box,
                    &[target_box, NanBox::handle(arr.to_raw()), new_target],
                )?;
                // The `construct` trap must return an Object (ECMA-262 step 9).
                if !self.is_object_value(result) {
                    return Err(self.type_error("proxy [[Construct]] must return an object"));
                }
                return Ok(result);
            }
            // No `construct` trap: `Construct(target, args, newTarget)` — and
            // `newTarget` stays the *proxy* (or the explicit `Reflect.construct`
            // one), never the target. That is what makes the target read
            // `proxy.prototype` through the `get` trap.
            self.reflect_new_target = Some(new_target);
            return self.construct(NanBox::handle(target.to_raw()), args);
        }
        // `new boundFn(...)`: construct the bound target with the bound arguments
        // prepended (the bound `this` is ignored when constructing).
        if let Some(target) = self.realm.get_property(handle, BOUND_TARGET) {
            let mut all = Vec::new();
            if let Some(ba) = self.realm.get_property(handle, BOUND_ARGS)
                && let Some(bh) = ba.as_handle().map(Handle::from_raw)
                && let Some(elems) = self.realm.array_elements(bh)
            {
                all.extend_from_slice(elems);
            }
            all.extend_from_slice(args);
            // Bound-function `[[Construct]]` (ECMA-262 10.4.1.2): if
            // `SameValue(F, newTarget)` then `newTarget` becomes the bound target.
            // `newTarget` is the explicit `Reflect.construct` value or (for a plain
            // `new boundFn(...)`) the bound function itself (`callee`).
            let nt = self.reflect_new_target.unwrap_or(callee);
            if nt.as_handle() == callee.as_handle() {
                self.reflect_new_target = Some(target);
            }
            return self.construct_audited(target, &all);
        }
        // `new Object(value)` — Object is a namespace object (matched by native id,
        // so a cross-realm `Object` is also handled). With no/`null`/`undefined`
        // argument it makes a fresh object; otherwise it is ToObject(value) (the
        // same as calling `Object(value)`).
        if self.is_object_ctor(callee) {
            let nt = self.reflect_new_target.take().unwrap_or(callee);
            let v = args.first().copied().unwrap_or(NanBox::undefined());
            // ECMA-262 20.1.1.1 step 1: when NewTarget is a *subclass* (≠ the Object
            // constructor), the result is always a fresh ordinary object whose
            // `[[Prototype]]` is `newTarget.prototype` — the `value` argument is
            // ignored entirely (so `new (class extends Object{})({a:1})` has no `a`).
            if nt.as_handle() != callee.as_handle() {
                // Default `%Object.prototype%` (of the current realm) so a
                // cross-realm `newTarget` with a non-object `.prototype` derives its
                // own realm's `%Object.prototype%` (GetPrototypeFromConstructor).
                let default = self.realm.default_object_proto();
                let proto = self
                    .instance_proto_checked(nt, callee, default)?
                    .or(default);
                let obj = self.realm.new_object_with_proto(proto);
                return Ok(NanBox::handle(obj.to_raw()));
            }
            // Otherwise ordinary `Object(value)` = ToObject(value): an object is
            // returned as-is, a primitive is boxed, null/undefined → a fresh object.
            return Ok(self.coerce_to_object(v));
        }
        // `new Array(...)` — Array is a namespace object (matched by native id, so
        // a cross-realm `Array` is also handled).
        // A single number argument is the length; otherwise the elements.
        if self.is_array_ctor(callee) {
            let single_len = if args.len() == 1
                && let Some(n) = args[0].as_number()
            {
                // A single number is the length: a non-negative integer fitting
                // uint32. Otherwise a `RangeError`. The array is *sparse* (its
                // indices are holes, not `undefined` data properties); a length
                // beyond the dense cap is recorded as a logical length via
                // `set_array_length` rather than materialized.
                if n < 0.0 || n > f64::from(u32::MAX) || n != f64::from(n as u32) {
                    let m = self.new_str("Invalid array length");
                    return Err(ExecError::Throw(self.make_error(N_ERROR_BASE + 2, Some(m))));
                }
                Some(n as usize)
            } else {
                None
            };
            let elems = if single_len.is_some() {
                alloc::vec![]
            } else {
                args.to_vec()
            };
            let arr = self.realm.new_array(elems);
            if let Some(len) = single_len {
                self.realm.set_array_length(arr, len);
            }
            // A subclass (`class S extends Array {}` / `Reflect.construct`) links the
            // dense array to `newTarget.prototype` (default `%Array.prototype%`). A
            // cross-realm `newTarget` with a non-object `.prototype` derives its own
            // realm's `%Array.prototype%` (GetPrototypeFromConstructor step 4).
            // *Take* the one-shot newTarget so the `prototype` getter's own
            // constructions do not re-observe (and infinitely recurse on) it.
            let nt = self.reflect_new_target.take().unwrap_or(callee);
            let default = self.realm.array_proto_intrinsic();
            if nt.as_handle() != callee.as_handle()
                && let Some(proto) = self.instance_proto_checked(nt, callee, default)?
            {
                self.realm.set_object_proto(arr, Some(proto));
            }
            return Ok(NanBox::handle(arr.to_raw()));
        }
        // `new hostCtor(...)` — a host function registered via
        // `register_constructor`: bind a fresh object (whose `[[Prototype]]` is
        // newTarget's `.prototype`) as `this`, run the closure, and apply the
        // constructor return rule (an object result wins; else the fresh `this`).
        if let Some(hid) = self.realm.host_fn_at(handle)
            && self.host_fn_is_constructor(hid)
        {
            let nt = self.reflect_new_target.take().unwrap_or(callee);
            let nt_handle = nt.as_handle().map(Handle::from_raw).unwrap_or(handle);
            let proto = self
                .realm
                .get_property(nt_handle, "prototype")
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw);
            let instance = self.realm.new_object_with_proto(proto);
            let this = NanBox::handle(instance.to_raw());
            self.realm.set_hidden_property(instance, CTOR_KEY, callee);
            // The closure runs under this construction's own call number (not
            // a fresh one, as `call_with_this` would give it), so a scoped
            // host constructor reached straight from a VM `new` qualifies as
            // the first host call since the crossing and may collect inside,
            // exactly as a scoped host function's call does. Nothing here is
            // used after it but the result and the instance, which a handle
            // slot keeps (and forwards) meanwhile.
            let slot = self.realm.host_roots.handles.len();
            self.realm.host_roots.handles.push(this);
            let r = self.call_with_this_serial(callee, this, args);
            let this = self.realm.host_roots.handles[slot];
            self.realm.host_roots.handles.truncate(slot);
            let ret = r?;
            if self.is_object_value(ret) {
                return Ok(ret);
            }
            return Ok(this);
        }
        let Some(id) = self.realm.native_at(handle) else {
            // A callable that is not a constructor — e.g. a built-in method such as
            // `Function.prototype.apply`/`call` (a first-class bound native), or any
            // value reaching here without a `[[Construct]]`. `new` on it is a
            // TypeError (catchable), not an internal "unsupported".
            let m = self.new_str("is not a constructor");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        };
        // The constructor under which the instance is created (`new.target`): the
        // explicit `Reflect.construct` newTarget, the subclass reached via
        // `super()`, or — for a plain `new C()` — the callee itself. *Taken* (not
        // peeked) so a `Reflect.construct(NativeCtor, args, NT)` newTarget cannot
        // leak into a subsequent unrelated construction — including a nested one
        // triggered *by this construction's own* `prototype` getter (which would
        // otherwise re-observe `NT` and recurse). The typed-array path threads the
        // captured value into `typed_newtarget_proto` explicitly.
        let native_new_target = self.reflect_new_target.take().unwrap_or(callee);
        // The abstract `%TypedArray%` intrinsic cannot be constructed directly.
        if id == N_TYPED_ARRAY_ABSTRACT {
            let m = self.new_str("Abstract class TypedArray not directly constructable");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // `new WebAssembly.{Module,Instance,Memory,Table,Global}(…)`.
        if matches!(
            id,
            N_WASM_MODULE
                | N_WASM_INSTANCE
                | N_WASM_MEMORY
                | N_WASM_TABLE
                | N_WASM_GLOBAL
                | N_WASM_TAG
                | N_WASM_EXCEPTION
                | N_WASM_SUSPENDING
                | N_WASM_FUNCTION
        ) {
            return self.wasm_construct(id, callee, native_new_target, args);
        }
        // `new Proxy(target, handler)`.
        if id == N_PROXY {
            let target = args.first().copied().unwrap_or(NanBox::undefined());
            let h = args.get(1).copied().unwrap_or(NanBox::undefined());
            // Both the target and the handler must be Objects (a string/symbol/
            // bigint primitive or an immediate is a TypeError).
            let (Some(tr), Some(hr)) = (
                target.as_handle().filter(|_| self.is_object_value(target)),
                h.as_handle().filter(|_| self.is_object_value(h)),
            ) else {
                let msg =
                    self.new_str("Cannot create proxy with a non-object as target or handler");
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(msg))));
            };
            let p = self
                .realm
                .new_proxy(Handle::from_raw(tr), Handle::from_raw(hr));
            return Ok(NanBox::handle(p.to_raw()));
        }
        // `new Intl.NumberFormat(locales, options)` / `Intl.DateTimeFormat(...)`.
        // Every Intl service constructor performs
        // `OrdinaryCreateFromConstructor(NewTarget, "%Intl.X.prototype%", …)`: the
        // prototype is derived from `newTarget` (a subclass / `Reflect.construct`
        // newTarget, incl. a cross-realm one) *before* the instance is
        // initialized, then applied to the fresh instance.
        if matches!(
            id,
            N_INTL_NUMBER_FORMAT
                | N_INTL_DATETIME_FORMAT
                | N_INTL_COLLATOR
                | N_INTL_PLURAL_RULES
                | N_INTL_LIST_FORMAT
                | N_INTL_REL_TIME
                | N_INTL_DISPLAY_NAMES
                | N_INTL_SEGMENTER
                | N_INTL_LOCALE
                | N_INTL_DURATION_FORMAT
        ) {
            let proto = self.intl_instance_proto(id, native_new_target, callee)?;
            let result = match id {
                N_INTL_NUMBER_FORMAT | N_INTL_DATETIME_FORMAT => {
                    self.make_intl_formatter(id, args)?
                }
                N_INTL_COLLATOR => self.make_collator(args)?,
                N_INTL_PLURAL_RULES => self.make_plural_rules(args)?,
                N_INTL_LIST_FORMAT => self.make_list_format(args)?,
                N_INTL_REL_TIME => self.make_relative_time_format(args)?,
                N_INTL_DISPLAY_NAMES => self.make_display_names(args)?,
                N_INTL_SEGMENTER => self.make_segmenter(args)?,
                N_INTL_LOCALE => self.make_locale(args)?,
                _ => self.make_duration_format(args)?,
            };
            if let Some(oh) = result.as_handle().map(Handle::from_raw)
                && let Some(p) = proto
            {
                self.realm.set_object_proto(oh, Some(p));
            }
            return Ok(result);
        }
        // `new DisposableStack()` / `new AsyncDisposableStack()`. The instance's
        // `[[Prototype]]` comes from `native_new_target.prototype` (already
        // resolved above, consuming any `Reflect.construct` newTarget).
        if id == N_DISPOSABLE_STACK || id == N_ASYNC_DISPOSABLE_STACK {
            return self.construct_disposable_stack(
                id == N_ASYNC_DISPOSABLE_STACK,
                callee,
                native_new_target,
            );
        }
        // `new ShadowRealm()`.
        if id == N_SHADOW_REALM {
            return self.construct_shadow_realm(callee, native_new_target);
        }
        // `new SuppressedError(error, suppressed, message)`.
        if id == N_SUPPRESSED_ERROR {
            return self.construct_suppressed_error(args, callee, native_new_target);
        }
        // `new Promise(executor)`: run executor(resolve, reject).
        if id == N_PROMISE {
            // The executor must be callable (else a TypeError, before any promise
            // is observably created beyond the allocation).
            let executor = args.first().copied().unwrap_or(NanBox::undefined());
            if !self.is_callable_value(executor) {
                let m = alloc::format!(
                    "Promise resolver {} is not a function",
                    self.realm.message_object_text(executor)
                );
                return Err(self.type_error(&m));
            }
            let promise = self.fresh_promise();
            // `Reflect.construct(Promise, …, newTarget)` (or `class P extends
            // Promise`): link to `GetPrototypeFromConstructor(newTarget,
            // %Promise.prototype%)` — newTarget's `.prototype` when an Object, else
            // its realm's `%Promise.prototype%`. A plain `new Promise` is untouched.
            // `instance_proto_checked` performs `Get(newTarget, "prototype")` per
            // spec, so a throwing `prototype` accessor (get-prototype-abrupt) is
            // surfaced *before* the executor runs (step 3 precedes step 9).
            if native_new_target.as_handle() != callee.as_handle() {
                let default = self.realm.object_proto(promise);
                if let Some(proto) =
                    self.instance_proto_checked(native_new_target, callee, default)?
                {
                    // A promise is a non-object cell: its `[[Prototype]]` link lives
                    // in the realm's native-proto table (`set_native_proto`), not an
                    // inline object slot.
                    self.realm.set_native_proto(promise, proto);
                }
            }
            if self.promise_hook.is_some() {
                self.emit_promise_hook("init", promise, NanBox::undefined());
            }
            let resolve = self.realm.new_bound_native(N_RESOLVE, promise);
            let reject = self.realm.new_bound_native(N_REJECT, promise);
            self.install_fn_name_length(resolve, "", 1);
            self.install_fn_name_length(reject, "", 1);
            // The promise (which its resolving functions hold) and the
            // arguments are rooted across the executor's call: an allocating
            // executor may collect (see `host_roots`).
            let pv = NanBox::handle(promise.to_raw());
            let mut sc = self.root_scope(&[pv, executor, callee, native_new_target]);
            let r = sc.call_cb(
                executor,
                NanBox::undefined(),
                &[
                    NanBox::handle(resolve.to_raw()),
                    NanBox::handle(reject.to_raw()),
                ],
            );
            drop(sc);
            if let Err(ExecError::Throw(e)) = r {
                // Step 10a: the executor's abrupt completion calls the *reject*
                // resolving function, which is a no-op once the promise has already
                // been resolved (e.g. `resolve(thenable); throw e`) — so the throw is
                // ignored rather than rejecting an already-resolved promise.
                let already = self
                    .realm
                    .promise_state(promise)
                    .is_some_and(|st| st.already_resolved);
                if !already {
                    self.settle(promise, e, false);
                }
            } else {
                r?;
            }
            return Ok(NanBox::handle(promise.to_raw()));
        }
        // `new Temporal.<Type>(...)` — route to the per-type constructor.
        if let Some(kind) = crate::nbexec::temporal::kind_for_ctor_id(id) {
            return self.temporal_construct(kind, args, native_new_target, callee);
        }
        // `new Date(ms)` (or `new Date()` for "now").
        if id == N_DATE {
            let ms = if args.len() >= 2 {
                // `new Date(year, month, day?, h?, m?, s?, ms?)` (local ≈ UTC here).
                // Every supplied argument is ToNumber'd in order (Symbol → TypeError,
                // a throwing `valueOf` propagates). Only the seven parameters: an
                // eighth argument is never read.
                let mut nums = Vec::with_capacity(args.len().min(7));
                for a in args.iter().take(7) {
                    let v = self.coerce_to_number(*a)?;
                    nums.push(self.realm.to_number(v));
                }
                let getn = |i: usize, dflt: f64| nums.get(i).copied().unwrap_or(dflt);
                let year_n = getn(0, 1970.0);
                let month = getn(1, 0.0);
                let day = getn(2, 1.0);
                let hours = getn(3, 0.0);
                let mins = getn(4, 0.0);
                let secs = getn(5, 0.0);
                let millis = getn(6, 0.0);
                // Any NaN component yields an invalid date.
                if [year_n, month, day, hours, mins, secs, millis]
                    .iter()
                    .any(|v| v.is_nan() || !v.is_finite())
                {
                    f64::NAN
                } else {
                    // MakeDate(MakeDay(y, m, d), MakeTime(h, min, s, milli)) in
                    // IEEE-754 `f64` (an out-of-range/negative day rolls over, the
                    // two-digit-year mapping is folded in). Local ≈ UTC here.
                    crate::nbexec::make_date_ms(year_n, month, day, hours, mins, secs, millis)
                }
            } else {
                match args.first().copied() {
                    Some(a) => {
                        // A Date argument copies its time value directly.
                        if let Some(existing) = a
                            .as_handle()
                            .map(Handle::from_raw)
                            .and_then(|h| self.realm.date_at(h))
                        {
                            time_clip(existing)
                        } else {
                            // ToPrimitive(value): a string is parsed as a date,
                            // anything else is ToNumber'd → TimeClip.
                            let prim = self.coerce_primitive(a, "default")?;
                            if let Some(h) = prim.as_handle().map(Handle::from_raw)
                                && let Some(s) = self.realm.string_value(h)
                            {
                                crate::realm::parse_date_string(&s).map_or(f64::NAN, time_clip)
                            } else {
                                let v = self.coerce_to_number(prim)?;
                                time_clip(self.realm.to_number(v))
                            }
                        }
                    }
                    None => now_ms(),
                }
            };
            let d = self.realm.new_date(ms);
            // Register the instance's `[[Prototype]]`: `newTarget.prototype` for a
            // subclass (`class S extends Date {}` / `Reflect.construct`), else the
            // intrinsic `Date.prototype` — so `Object.getPrototypeOf(date)`,
            // `instanceof`, and `Date.prototype.isPrototypeOf(date)` resolve.
            let default = self.intrinsic_proto("Date");
            if let Some(proto) = self.instance_proto_checked(native_new_target, callee, default)? {
                self.realm.set_native_proto(d, proto);
            }
            return Ok(NanBox::handle(d.to_raw()));
        }
        // `new RegExp(pattern, flags)` / `RegExp(pattern, flags)`.
        if id == N_REGEXP {
            let pattern = args.first().copied().unwrap_or(NanBox::undefined());
            let flags_arg = args.get(1).copied().unwrap_or(NanBox::undefined());
            // If `pattern` is a RegExp instance, copy its source and (absent an
            // explicit `flags` argument) its flags too — `new RegExp(/x/i)` clones
            // `/x/i`, while `new RegExp(/x/i, "g")` keeps the source but uses "g".
            // Step 1 (22.2.4.1): `patternIsRegExp = ? IsRegExp(pattern)` — evaluated
            // first, unconditionally (reads `pattern[@@match]` via Get, so a throwing
            // accessor propagates before any other observable step).
            // (`RegExp(pattern)` called as a function evaluated it already.)
            let pattern_is_regexp = match self.regexp_pattern_is_regexp.take() {
                Some(known) => known,
                None => self.try_is_regexp(pattern)?,
            };
            let pat_h = pattern.as_handle().map(Handle::from_raw);
            // The pattern is kept as WTF-8 bytes throughout: a lone surrogate in
            // the source (copied from another RegExp, or from a string argument)
            // must survive into `.source`.
            //
            // Steps 4-6 only *select* the values of P and F (running any `Get` on
            // an IsRegExp pattern); `ToString` on them belongs to
            // `RegExpInitialize` (step 8), which runs **after** `RegExpAlloc`
            // (step 7). So a `newTarget.prototype` getter must be observed before
            // a `flags.toString()`. `Some(..)` below means the value already came
            // out of an internal slot as a string and needs no coercion.
            let (pat_pre, pat_v, flags_pre, flags_v) =
                if let Some((_, fl)) = pat_h.and_then(|h| self.realm.regexp_at(h)) {
                    let src = pat_h
                        .and_then(|h| self.realm.regexp_source_bytes(h))
                        .unwrap_or_default();
                    if matches!(flags_arg.unpack(), Unpacked::Undefined) {
                        (
                            Some(src),
                            NanBox::undefined(),
                            Some(fl),
                            NanBox::undefined(),
                        )
                    } else {
                        (Some(src), NanBox::undefined(), None, flags_arg)
                    }
                } else if let Some(ph) = pat_h.filter(|_| pattern_is_regexp) {
                    // A non-RegExp object with a truthy `@@match` (IsRegExp): use its
                    // `.source`/`.flags` when no flags argument is supplied.
                    let src_v = self.read_member(ph, "source")?;
                    if matches!(flags_arg.unpack(), Unpacked::Undefined) {
                        let fv = self.read_member(ph, "flags")?;
                        (None, src_v, None, fv)
                    } else {
                        (None, src_v, None, flags_arg)
                    }
                } else {
                    (None, pattern, None, flags_arg)
                };
            // `RegExpAlloc` (step 7): resolve `[[Prototype]]` via
            // `GetPrototypeFromConstructor(newTarget, "%RegExp.prototype%")`. A
            // subclass (`class S extends RegExp {}` / `Reflect.construct`) uses
            // `newTarget.prototype`; a *cross-realm* `new other.RegExp()` (where
            // `newTarget === callee` but the callee belongs to another realm) must
            // still read the callee's own `.prototype` — that realm's
            // `%RegExp.prototype%` — rather than this realm's default, so read it
            // directly instead of taking `instance_proto_checked`'s `nt == callee`
            // shortcut. This precedes every `ToString` below.
            let default = self.intrinsic_proto("RegExp");
            let proto = match native_new_target.as_handle().map(Handle::from_raw) {
                Some(nt) => self.get_proto_from_constructor(nt, default)?,
                None => default,
            };
            // `RegExpInitialize` (step 8): `undefined` becomes the empty string,
            // anything else is `ToString`'d.
            let pat = match pat_pre {
                Some(b) => b,
                None if matches!(pat_v.unpack(), Unpacked::Undefined) => alloc::vec::Vec::new(),
                None => self.coerce_to_string_bytes(pat_v)?,
            };
            let flags = match flags_pre {
                Some(f) => f,
                None if matches!(flags_v.unpack(), Unpacked::Undefined) => String::new(),
                None => self.coerce_to_string(flags_v)?,
            };
            // Validate the pattern/flags: an invalid regular expression is a
            // `SyntaxError` at construction, not a silent broken object. (The
            // engine parses `&str`, so a lone surrogate is rewritten to its `\u`
            // escape; only `.source` reports the exact original bytes.)
            #[cfg(feature = "regex")]
            if self.realm.regex_program_for(&pat, &flags).is_none() {
                let pat_s = crate::regex::pattern_from_wtf8(&pat, &flags);
                {
                    let m = self.new_str(&super::regexp::regexp_syntax_message(&pat_s, &flags));
                    return Err(ExecError::Throw(self.make_error(N_SYNTAX_ERROR, Some(m))));
                }
            }
            let r = self.new_regexp_instance(&pat, &flags);
            // (A fresh instance already has the default `[[Prototype]]`:
            // an explicit link to that same object would change nothing
            // but mark the cell as having one.)
            if let Some(proto) = proto
                && self.realm.object_proto(r) != Some(proto)
            {
                self.realm.set_native_proto(r, proto);
            }
            return Ok(NanBox::handle(r.to_raw()));
        }
        // `new Error(message, { cause })` and friends → `{ name, message }` plus
        // the ES2022 `cause` option. `AggregateError(errors, message, { cause })`
        // takes its message second and exposes `.errors`.
        if (N_ERROR_BASE..N_ERROR_BASE + ERROR_NAMES.len() as u16).contains(&id) {
            let is_aggregate = id == N_ERROR_BASE + 5;
            let (msg_arg, opts_arg) = if is_aggregate {
                (args.get(1).copied(), args.get(2))
            } else {
                (args.first().copied(), args.get(1))
            };
            // Step 1 is `OrdinaryCreateFromConstructor(newTarget,
            // "%…Error.prototype%")`, whose `Get(newTarget, "prototype")` is
            // therefore observable **before** `ToString(message)` — a
            // `prototype`-trapping proxy newTarget sees its `get` run first.
            let err = self.make_error_ctor(id, None, Some(native_new_target));
            if native_new_target.as_handle() != callee.as_handle()
                && let Some(eh) = err.as_handle().map(Handle::from_raw)
            {
                let default = self.realm.object_proto(eh);
                // GetPrototypeFromConstructor performs `Get(newTarget,
                // "prototype")` — firing a `prototype` accessor / proxy `get`
                // trap (so a custom-newTarget proxy supplies its trapped
                // prototype), propagating an abrupt getter.
                if let Some(proto) =
                    self.instance_proto_checked(native_new_target, callee, default)?
                {
                    self.realm.set_object_proto(eh, Some(proto));
                }
            }
            // `message`, if not undefined, is `ToString`'d (running a user
            // `toString`/`valueOf`, propagating an abrupt one, throwing for a
            // Symbol) — the raw `to_display_string` `make_error` uses would not.
            if let Some(m) = msg_arg
                && !matches!(m.unpack(), Unpacked::Undefined)
                && let Some(eh) = err.as_handle().map(Handle::from_raw)
            {
                let b = self.coerce_to_string_bytes(m)?;
                let msg = self.new_str_bytes(b);
                self.realm.set_property(eh, "message", msg);
                self.realm.mark_hidden(eh, "message");
            }
            // InstallErrorCause(O, options): only when `options` is an Object and
            // `HasProperty(options, "cause")` is true (firing a proxy `has` trap,
            // propagating an abrupt one) is `cause` read via `Get` (firing a
            // getter / proxy `get` trap) and installed as a non-enumerable data
            // property.
            if let Some(opts) = opts_arg.copied()
                && self.is_object_value(opts)
                && let Some(oh) = opts.as_handle().map(Handle::from_raw)
                && let Some(eh) = err.as_handle().map(Handle::from_raw)
                && self.has_property_proxied(oh, "cause")?
            {
                let key = self.new_str("cause");
                let cause = self.read_member_value(oh, key)?;
                self.realm.set_property(eh, "cause", cause);
                self.realm.mark_hidden(eh, "cause");
            }
            // AggregateError step 4 — after the message and the cause:
            // IterableToList(errors). A non-iterable (including the `undefined` of a
            // no-argument `new AggregateError()`), an absent/throwing `@@iterator`,
            // or an abrupt `next` propagates. The resulting `errors` own property is
            // writable + configurable but **not** enumerable.
            if is_aggregate && let Some(eh) = err.as_handle().map(Handle::from_raw) {
                let errors = args.first().copied().unwrap_or(NanBox::undefined());
                let mut keep = alloc::vec![err, callee, native_new_target];
                keep.extend_from_slice(args);
                let list = self.iterate_values_keep(errors, &keep)?;
                let arr = self.realm.new_array(list);
                self.realm
                    .set_property(eh, "errors", NanBox::handle(arr.to_raw()));
                self.realm.mark_hidden(eh, "errors");
            }
            return Ok(err);
        }
        // `new WeakRef(target)` — holds the target weakly, in a one-entry
        // weak box (`realm::weak_coll`), kept alive for the current job
        // (`AddToKeptObjects`). `target` must be weakly holdable (an object
        // or a non-registered symbol).
        if id == N_WEAKREF {
            let target = args.first().copied().unwrap_or(NanBox::undefined());
            if !self.can_be_held_weakly(target) {
                return Err(self.type_error("WeakRef: invalid target"));
            }
            self.realm.keep_during_job(target);
            let obj = self.realm.new_object();
            let cell = self.realm.new_weak_box(target);
            self.realm
                .set_hidden_property(obj, WEAKREF_TARGET, NanBox::handle(cell.to_raw()));
            // Link to `WeakRef.prototype` (or `newTarget.prototype` for a subclass)
            // so `instanceof`, `Object.getPrototypeOf`, and the brand-checking
            // `deref` / `[Symbol.toStringTag]` resolve.
            let default = self.intrinsic_proto("WeakRef");
            if let Some(proto) = self.instance_proto_checked(native_new_target, callee, default)? {
                self.realm.set_object_proto(obj, Some(proto));
            }
            return Ok(NanBox::handle(obj.to_raw()));
        }
        // `new FinalizationRegistry(cb)` — `cb` must be callable. Its cells'
        // targets are held weakly; a collection that finds one dead queues
        // `cb(heldValue)` as a job of its own (`realm::weak_coll`).
        if id == N_FINALIZATION_REGISTRY {
            let cb = args.first().copied().unwrap_or(NanBox::undefined());
            if !cb
                .as_handle()
                .map(Handle::from_raw)
                .is_some_and(|h| self.is_callable(h))
            {
                return Err(
                    self.type_error("FinalizationRegistry: cleanup callback must be callable")
                );
            }
            let obj = self.realm.new_object();
            self.realm.set_hidden_property(obj, FINREG_TAG, cb);
            let cells = self.realm.new_collection(false);
            self.realm
                .set_hidden_property(obj, FINREG_CELLS, NanBox::handle(cells.to_raw()));
            let default = self.intrinsic_proto("FinalizationRegistry");
            if let Some(proto) = self.instance_proto_checked(native_new_target, callee, default)? {
                self.realm.set_object_proto(obj, Some(proto));
            }
            return Ok(NanBox::handle(obj.to_raw()));
        }
        // `new ArrayBuffer(n)` — a zeroed byte store of length `n`.
        if id == N_ARRAY_BUFFER {
            // `new ArrayBuffer(length)` does `ToIndex(length)`: ToIntegerOrInfinity
            // runs a user `valueOf`/`toString` (propagating a poisoned one) and a
            // Symbol argument is a TypeError — the raw `to_number` skipped that,
            // giving a spurious RangeError from a NaN.
            // Step 2: ToIndex(length) — a range check only. The *allocation* cap
            // belongs to `CreateByteDataBlock`, which AllocateArrayBuffer runs after
            // `OrdinaryCreateFromConstructor`, so it must not pre-empt the
            // `newTarget.prototype` getter below.
            let byte_len = match args.first() {
                Some(v) => self.coerce_to_index_or(*v, |_| {
                    alloc::string::String::from("Invalid array buffer length")
                })?,
                None => 0,
            };
            // Step 3: GetArrayBufferMaxByteLengthOption(options) — reads (and
            // ToIndexes) `options.maxByteLength` when `options` is an Object.
            let mut max_len: Option<u64> = None;
            if let Some(opts) = args
                .get(1)
                .copied()
                .filter(|v| self.is_object_value(*v))
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            {
                let maxv = self.read_member(opts, "maxByteLength")?;
                if !matches!(maxv.unpack(), Unpacked::Undefined) {
                    max_len = Some(self.coerce_to_index(maxv)?);
                }
            }
            // AllocateArrayBuffer step 3.a: a resizable buffer may not start out
            // longer than its maximum. Checked before the object is created.
            if max_len.is_some_and(|m| byte_len > m) {
                let m = self.new_str("ArrayBuffer maxByteLength is smaller than its length");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            // Step 4: OrdinaryCreateFromConstructor — this is what reads
            // `newTarget.prototype`, and a subclass (`class S extends ArrayBuffer {}`
            // / `Reflect.construct`) re-links the buffer to it. A cross-realm
            // `newTarget` with a non-object `.prototype` derives its own realm's
            // `%ArrayBuffer.prototype%` (GetPrototypeFromConstructor step 4).
            let proto = if native_new_target.as_handle() == callee.as_handle() {
                None
            } else {
                let default = self.intrinsic_proto("ArrayBuffer");
                self.instance_proto_checked(native_new_target, callee, default)?
            };
            // Step 5: CreateByteDataBlock — where an unallocatable size (7 PiB, or
            // a maximum beyond the engine's cap) becomes a RangeError.
            let n = self.validate_alloc_len(byte_len as f64, "Invalid ArrayBuffer length")?;
            let max = match max_len {
                Some(m) => {
                    Some(self.validate_alloc_len(m as f64, "Invalid ArrayBuffer maxByteLength")?)
                }
                None => None,
            };
            let buf = self.make_array_buffer(n);
            if let Some(proto) = proto {
                self.realm.set_object_proto(buf, Some(proto));
            }
            if let Some(max) = max {
                self.realm.set_hidden_property(
                    buf,
                    ARRAY_BUFFER_MAXLEN,
                    NanBox::number(max as f64),
                );
            }
            return Ok(NanBox::handle(buf.to_raw()));
        }
        // `new SharedArrayBuffer(n, { maxByteLength? })` — a zeroed byte store that,
        // single-agent, behaves like an ArrayBuffer that only grows. Shares the
        // `make_array_buffer` machinery (so typed arrays / `Atomics` work over it),
        // marked with `SHARED_ARRAY_BUFFER_BRAND` and linked to `%SharedArrayBuffer
        // .prototype%`.
        if id == N_SHARED_ARRAY_BUFFER {
            // The length is ToIndex'd: an object's `valueOf` runs (and may throw),
            // a Symbol is a TypeError (not silently NaN → RangeError).
            let raw = match args.first() {
                Some(v) => self.coerce_to_integer_or_infinity(*v)?,
                None => 0.0,
            };
            // ToIndex(length): a non-negative integer < 2^53. The *allocation*
            // limit is enforced later (after OrdinaryCreateFromConstructor runs
            // newTarget.prototype's getter), so an over-large but valid index still
            // observes that getter's abrupt completion before the RangeError.
            if !raw.is_finite()
                || !(0.0..9_007_199_254_740_992.0).contains(&raw)
                || raw != (raw as u64) as f64
            {
                let m = self.new_str("Invalid SharedArrayBuffer length");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            let n = raw as usize;
            // `{ maxByteLength }` makes it growable up to `max`. Validate it
            // (ToIndex: valueOf runs, Symbol→TypeError, out-of-range→RangeError,
            // < length→RangeError) BEFORE allocating the byte store — the
            // data-allocation-after-object-creation tests observe this order. A
            // missing / `undefined` option leaves the buffer non-growable.
            let maxlen: Option<usize> = if let Some(opts) = args
                .get(1)
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
            {
                // `read_member` runs a `maxByteLength` *getter* (so a poisoned
                // accessor propagates), unlike `get_property`.
                let maxv = self.read_member(opts, "maxByteLength")?;
                if matches!(maxv.unpack(), Unpacked::Undefined) {
                    None
                } else {
                    let max_f = self.coerce_to_integer_or_infinity(maxv)?;
                    let max =
                        self.validate_alloc_len(max_f, "Invalid SharedArrayBuffer maxByteLength")?;
                    if max < n {
                        let m =
                            self.new_str("SharedArrayBuffer maxByteLength is smaller than length");
                        return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                    }
                    Some(max)
                }
            } else {
                None
            };
            // Resolve the instance [[Prototype]] via the [[Get]] path BEFORE
            // allocating the byte-data block (OrdinaryCreateFromConstructor runs
            // `newTarget.prototype`'s getter — bound functions / accessors — first,
            // so a throwing accessor beats the allocation's RangeError). A
            // non-object prototype falls back to `%SharedArrayBuffer.prototype%`.
            let default_proto = self
                .current
                .get("SharedArrayBuffer")
                .and_then(|v| v.as_handle())
                .map(Handle::from_raw)
                .and_then(|c| self.realm.get_property(c, "prototype"))
                .and_then(|p| p.as_handle())
                .map(Handle::from_raw);
            let proto = if let Some(nt) = native_new_target
                .as_handle()
                .filter(|_| native_new_target.as_handle() != callee.as_handle())
                .map(Handle::from_raw)
            {
                let pv = self.read_member(nt, "prototype")?;
                let p = pv
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|_| self.is_object_value(pv));
                // Non-object `prototype` → `%SharedArrayBuffer.prototype%` from the
                // newTarget's realm (GetPrototypeFromConstructor step 4).
                match p {
                    Some(x) => Some(x),
                    None => {
                        // Step 4 goes through `GetFunctionRealm(newTarget)`, which
                        // throws when the chain reaches a revoked proxy.
                        self.guard_function_realm(nt)?;
                        self.realm_default_proto(default_proto, nt)
                    }
                }
            } else {
                default_proto
            };
            // CreateSharedByteDataBlock: now (after the object exists) enforce the
            // engine's allocation cap — a valid-index-but-too-large length is a
            // RangeError here, *after* the prototype getter above has run.
            if n > self.realm.limits.max_array_len {
                let m = self.new_str("SharedArrayBuffer length exceeds the allocation limit");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            let buf = match maxlen {
                // A growable block reserves its maximum up front (it can never
                // move once other threads hold it); a host that cannot reserve
                // that much reports it as the spec's allocation RangeError.
                Some(max) => match self.try_make_growable_shared_array_buffer(n, max) {
                    Some(b) => b,
                    None => {
                        let m = self.new_str("SharedArrayBuffer: cannot reserve maxByteLength");
                        return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                    }
                },
                None => self.make_shared_array_buffer(n),
            };

            self.realm
                .set_hidden_property(buf, SHARED_ARRAY_BUFFER_BRAND, NanBox::boolean(true));
            if let Some(max) = maxlen {
                self.realm.set_hidden_property(
                    buf,
                    ARRAY_BUFFER_MAXLEN,
                    NanBox::number(max as f64),
                );
            }
            if let Some(proto) = proto {
                self.realm.set_object_proto(buf, Some(proto));
            }
            return Ok(NanBox::handle(buf.to_raw()));
        }
        // `new DataView(buffer, byteOffset?)` — a view onto an ArrayBuffer.
        if id == N_DATA_VIEW {
            // The instance's `[[Prototype]]` is `DataView.prototype` (or
            // `newTarget.prototype` for a subclass / `Reflect.construct`), so
            // inherited members (the get*/set* methods, the accessors,
            // `Symbol.toStringTag`) resolve through the chain.
            // OrdinaryCreateFromConstructor runs *last* (25.3.2.1 step 12), after
            // RequireInternalSlot / ToIndex(byteOffset) / the detached and bounds
            // checks — so build with the default proto now and resolve newTarget's
            // (possibly throwing) `prototype` accessor at the end.
            let default = self.intrinsic_proto("DataView");
            let obj = self.realm.new_object_with_proto(default);
            let buf = args.first().copied().unwrap_or(NanBox::undefined());
            // RequireInternalSlot(buffer, [[ArrayBufferData]]): the first argument
            // must be an ArrayBuffer (has the bytes slot), else a TypeError — *before*
            // the offset coercion.
            let Some(bh) = buf
                .as_handle()
                .map(Handle::from_raw)
                .filter(|h| self.realm.get_property(*h, ARRAY_BUFFER_BYTES).is_some())
            else {
                return Err(self.type_error("DataView buffer must be an ArrayBuffer"));
            };
            // ToIndex(byteOffset) (a Symbol / abrupt valueOf throws; negative /
            // over-2^53 is a RangeError) — runs before the detached check.
            let byte_off =
                self.coerce_to_index_or(args.get(1).copied().unwrap_or(NanBox::undefined()), |n| {
                    alloc::format!(
                        "Start offset {} is outside the bounds of the buffer",
                        crate::realm::js_number_string(n)
                    )
                })? as usize;
            // IsDetachedBuffer → TypeError (after the offset coercion).
            self.guard_detached_buffer(bh)?;
            let buf_len = self
                .array_buffer_bytes(bh)
                .and_then(|h| self.realm.bytes_len(h))
                .unwrap_or(0);
            if byte_off > buf_len {
                let m =
                    alloc::format!("Start offset {byte_off} is outside the bounds of the buffer");
                let m = self.new_str(&m);
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            self.realm.set_hidden_property(obj, DATA_VIEW_BUF, buf);
            self.realm
                .set_hidden_property(obj, DATA_VIEW_OFF, NanBox::number(byte_off as f64));
            // An explicit byteLength (3rd arg) is honored; otherwise the view spans
            // the rest of the buffer from `byteOffset` (a length-tracking DataView
            // when the buffer is resizable).
            let view_len = if let Some(len) = args.get(2)
                && !matches!(len.unpack(), Unpacked::Undefined)
            {
                // ToIndex(byteLength) (a Symbol / abrupt valueOf throws).
                let view_len = self.coerce_to_index(*len)? as usize;
                // M1: validate `byteOffset + byteLength <= buffer.byteLength` with
                // checked arithmetic (a saturated length must not wrap past the end).
                let fits = byte_off
                    .checked_add(view_len)
                    .is_some_and(|end| end <= buf_len);
                if !fits {
                    let m = self.new_str("Invalid DataView length: exceeds buffer bounds");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                self.realm
                    .set_hidden_property(obj, DATA_VIEW_LEN, NanBox::number(view_len as f64));
                Some(view_len)
            } else {
                None
            };
            // Step 12: `Get(newTarget, "prototype")` — invoking a throwing accessor
            // now that all argument validation has succeeded.
            if let Some(proto) = self.instance_proto_checked(native_new_target, callee, default)? {
                self.realm.set_object_proto(obj, Some(proto));
            }
            // Steps 13-15: the proto getter may have run user code that detached or
            // (for a resizable buffer) *resized* the backing store. Re-read the live
            // byte length and re-validate `byteOffset` (and `byteOffset + byteLength`
            // for an explicit-length view) against it — a range that no longer fits is
            // a RangeError; a detached buffer is a TypeError.
            self.guard_detached_buffer(bh)?;
            let buf_len_now = self
                .array_buffer_bytes(bh)
                .and_then(|h| self.realm.bytes_len(h))
                .unwrap_or(0);
            if byte_off > buf_len_now {
                let m =
                    alloc::format!("Start offset {byte_off} is outside the bounds of the buffer");
                let m = self.new_str(&m);
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            if let Some(view_len) = view_len
                && byte_off
                    .checked_add(view_len)
                    .is_none_or(|end| end > buf_len_now)
            {
                let m = self.new_str("Invalid DataView length: exceeds buffer bounds");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            return Ok(NanBox::handle(obj.to_raw()));
        }
        // `new Int8Array(n)` / `new Uint8Array([…])` / `new T(buffer, off?, len?)` — a
        // typed array is a `Cell::TypedArray` *view* over a contiguous `ArrayBuffer`
        // byte store. Element reads/writes go straight through the shared bytes, so
        // sibling views and `DataView`s alias the same storage intrinsically.
        if (N_TYPED_ARRAY_BASE..N_TYPED_ARRAY_BASE + TYPED_ARRAY_KINDS.len() as u16).contains(&id) {
            let kind = (id - N_TYPED_ARRAY_BASE) as u8;
            let elem_size = TYPED_ARRAY_KINDS[kind as usize].1 as usize;
            // AllocateTypedArray runs GetPrototypeFromConstructor(newTarget, …),
            // invoking a (possibly throwing) `prototype` accessor. Per 23.2.5.1 this
            // happens *before* argument processing when the first argument is an
            // Object (or absent); but for a *primitive* length argument,
            // `ToIndex(firstArgument)` is evaluated first (so `new TA(Symbol())`
            // throws a TypeError, not the proto getter's error). `Some(_)` = resolved
            // eagerly here; `None` = deferred until after the length ToIndex below.
            let nt_proto: Option<Option<Handle>> = if args
                .first()
                .copied()
                .is_some_and(|v| !self.is_object_value(v))
            {
                None
            } else {
                Some(self.typed_newtarget_proto(kind, callee, native_new_target)?)
            };
            // `new T(buffer, byteOffset?, length?)` — a view over an existing ArrayBuffer.
            if let Some(v) = args.first()
                && let Some(bh) = v.as_handle().map(Handle::from_raw)
                && self.realm.get_property(bh, ARRAY_BUFFER_BYTES).is_some()
            {
                // Spec order (InitializeTypedArrayFromArrayBuffer):
                //   1. offset = ? ToIndex(byteOffset)   — Symbol/abrupt → throw here
                //   2. if offset % elementSize ≠ 0 → RangeError
                //   3. if length ≠ undefined: newLength = ? ToIndex(length)
                //   4. **then** IsDetachedBuffer(buffer) → TypeError
                // So the index coercions (which may run user `valueOf`, possibly
                // detaching the buffer) happen *before* the detached check.
                let byte_off = match args
                    .get(1)
                    .filter(|a| !matches!(a.unpack(), Unpacked::Undefined))
                {
                    Some(a) => {
                        // ToIndex: a Symbol / abrupt valueOf throws; a negative or
                        // over-2^53 value is a RangeError.
                        let off = self.coerce_to_index(*a)? as usize;
                        if !off.is_multiple_of(elem_size) {
                            let m =
                                self.new_str("start offset must be a multiple of the element size");
                            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                        }
                        off
                    }
                    None => 0,
                };
                let explicit_length = args
                    .get(2)
                    .is_some_and(|a| !matches!(a.unpack(), Unpacked::Undefined));
                // ToIndex(length) (if present) before the detached check.
                let explicit_len_val = match args
                    .get(2)
                    .filter(|a| !matches!(a.unpack(), Unpacked::Undefined))
                {
                    Some(a) => Some(self.coerce_to_index(*a)? as usize),
                    None => None,
                };
                // Now the buffer must not be detached (a coercion above may have
                // detached it) and its (possibly changed) byte length is re-read.
                self.guard_detached_buffer(bh)?;
                let bytes_h = self.array_buffer_bytes(bh).unwrap();
                let total = self.realm.bytes_len(bytes_h).unwrap_or(0);
                if byte_off > total {
                    let m = alloc::format!(
                        "Start offset {byte_off} is outside the bounds of the buffer"
                    );
                    let m = self.new_str(&m);
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                let avail = total - byte_off;
                let length = match explicit_len_val {
                    Some(len) => {
                        // H2/T1: `byteOffset + length*elem_size` must fit the buffer.
                        // Checked arithmetic — a saturated length must not wrap.
                        let fits = len
                            .checked_mul(elem_size)
                            .and_then(|need| byte_off.checked_add(need))
                            .is_some_and(|end| end <= total);
                        if !fits {
                            let m =
                                self.new_str("Invalid typed array length: exceeds buffer bounds");
                            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                        }
                        len
                    }
                    None => {
                        // No explicit length: the view spans the rest of the buffer.
                        // A FIXED-LENGTH buffer must divide evenly into elements; a
                        // RESIZABLE buffer instead length-tracks — floor to the
                        // largest fitting element count (no "exact multiple" check).
                        let resizable = self.realm.get_property(bh, ARRAY_BUFFER_MAXLEN).is_some();
                        if !resizable && !avail.is_multiple_of(elem_size) {
                            let m = self.new_str(
                                "buffer length minus the byteOffset is not a multiple of the element size",
                            );
                            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                        }
                        avail / elem_size
                    }
                };
                let view = self
                    .realm
                    .new_typed_array(bytes_h, bh, byte_off, length, kind);
                // A view created with no explicit length over a *resizable* buffer
                // auto-tracks the buffer's length on resize (per spec). A
                // fixed-length view (or one over a non-resizable buffer) does not.
                if !explicit_length && self.realm.get_property(bh, ARRAY_BUFFER_MAXLEN).is_some() {
                    self.realm.mark_length_tracking(view);
                }
                // The buffer path is only entered for an Object first argument, so
                // `nt_proto` was resolved eagerly above (`Some(_)`).
                if let Some(Some(proto)) = nt_proto {
                    self.realm.set_native_proto(view, proto);
                }
                return Ok(NanBox::handle(view.to_raw()));
            }
            // Otherwise allocate a fresh backing buffer and view it from offset 0.
            // `new T(arrayLike)` copies+coerces the source's elements into the buffer;
            // `new T(length)` / `new T()` zero-fill.
            //
            // Only a *typed-array* source is copied directly here
            // (InitializeTypedArrayFromTypedArray — a per-element read, no iterator).
            // A plain Array is an ordinary Object with an `@@iterator`, so it must be
            // drained through that iterator (which the user may have overridden — e.g.
            // a patched `ArrayIteratorPrototype.next`), handled by the iterable branch
            // below; it must NOT be short-circuited by a raw element grab.
            // InitializeTypedArrayFromTypedArray step 8: a typed-array source whose
            // (resizable) backing buffer has shrunk below it — or been detached — is
            // out of bounds, a TypeError raised *before* any element is copied (rather
            // than silently copying its collapsed zero-length contents).
            if let Some(sh) = args
                .first()
                .copied()
                .and_then(|v| v.as_handle().map(Handle::from_raw))
                .filter(|h| self.realm.typed_kind(*h).is_some())
                && (self.typed_array_detached(sh) || self.realm.typed_array_out_of_bounds(sh))
            {
                return Err(self.type_error("TypedArray source is detached or out of bounds"));
            }
            let mut src: Option<Vec<NanBox>> = args
                .first()
                .copied()
                .and_then(|v| v.as_handle().map(Handle::from_raw))
                .filter(|h| self.realm.typed_kind(*h).is_some())
                .and_then(|h| self.realm.elements_vec(h));
            // InitializeTypedArrayFromList over a plain array of Numbers whose
            // iteration is the built-in one: the values the iteration (which runs
            // no code) would yield, taken directly; ToNumber of a Number is itself.
            if src.is_none()
                && !is_bigint_kind(kind)
                && let Some(arg0) = args.first().copied()
            {
                src = crate::nbvm::plain_array_numbers(&mut self.realm, arg0);
            }
            // InitializeTypedArrayFromArrayLike: a *plain object* with a `length`
            // property and no `Symbol.iterator` (typed arrays / buffers were already
            // handled above; the iterable path is handled elsewhere).
            // Read `length` (ToLength), then Get each index 0..length in order; the
            // per-element ToNumber / ToBigInt coercion happens on the write below.
            if src.is_none()
                && let Some(arg0) = args.first().copied()
                && self.is_object_value(arg0)
                && let Some(h) = arg0.as_handle().map(Handle::from_raw)
            {
                // `Get(O, @@iterator)` through `read_member` so an accessor /
                // inherited iterator is observed. A present-but-not-callable
                // `@@iterator` is a TypeError (GetIterator step 4).
                let iter_sym = self.well_known_symbol("iterator");
                let iter_key = self.member_key(iter_sym);
                let iter_fn = self.read_member(h, &iter_key)?;
                let has_iter = !matches!(iter_fn.unpack(), Unpacked::Undefined | Unpacked::Null);
                if has_iter
                    && !iter_fn
                        .as_handle()
                        .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
                {
                    let m = self.new_str("typed array source is not iterable");
                    return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
                }
                if has_iter {
                    // InitializeTypedArrayFromList: the source is iterable. Get the
                    // iterator (`GetIteratorFromMethod`: call `[Symbol.iterator]()`)
                    // then drain it via the *actual* `next` protocol — honoring a
                    // user-overridden `next` (e.g. a patched
                    // `%ArrayIteratorPrototype%.next`) — before coercing each value.
                    let bigint = is_bigint_kind(kind);
                    let iterator = self.call_with_this(iter_fn, args[0], &[])?;
                    // (What this frame holds across the drain: the construction's
                    // inputs and the `[[Prototype]]` read from `new.target`.)
                    let proto = nt_proto
                        .flatten()
                        .map_or(NanBox::undefined(), |p| NanBox::handle(p.to_raw()));
                    let mut keep = alloc::vec![callee, native_new_target, proto];
                    keep.extend_from_slice(args);
                    let values = self.drain_iterator_values(iterator, &keep)?;
                    let mut elems = Vec::with_capacity(values.len());
                    for v in values {
                        let v = if bigint { v } else { self.coerce_to_number(v)? };
                        elems.push(v);
                    }
                    src = Some(elems);
                } else {
                    // `len = ? LengthOfArrayLike(O)` = ToLength(Get(O, "length")):
                    // ToIntegerOrInfinity (a Symbol length is a TypeError; a
                    // throwing `valueOf` propagates), then a NaN / negative / absent
                    // `length` clamps to **0** (so `new Uint8Array({})` is an empty
                    // array, not a RangeError). A length beyond the allocatable cap
                    // is a RangeError.
                    let len_val = self.read_member(h, "length")?;
                    let len_f = self.coerce_to_integer_or_infinity(len_val)?;
                    let len = if len_f <= 0.0 {
                        0
                    } else if len_f > self.realm.limits.max_array_len as f64 {
                        let m = self.new_str("Invalid typed array length");
                        return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                    } else {
                        len_f as usize
                    };
                    let bigint = is_bigint_kind(kind);
                    let mut elems = Vec::with_capacity(len);
                    for i in 0..len {
                        let v = self.read_member(h, &alloc::format!("{i}"))?;
                        // Coerce each element eagerly so a throwing `valueOf` / a Symbol
                        // / (for a BigInt array) a non-BigInt value surfaces here rather
                        // than being swallowed by the infallible bulk write below.
                        let v = if bigint { v } else { self.coerce_to_number(v)? };
                        elems.push(v);
                    }
                    src = Some(elems);
                }
            }
            let length = match (&src, args.first().copied()) {
                (Some(s), _) => s.len(),
                (None, Some(v)) => {
                    // `new TA(length)`: ToIndex(length) — a Symbol / abrupt valueOf
                    // throws a TypeError (not a downstream RangeError); the result is
                    // then validated against the allocation cap.
                    let n = self.coerce_to_index_or(v, |n| {
                        alloc::format!(
                            "Invalid typed array length: {}",
                            crate::realm::js_number_string(n)
                        )
                    })? as f64;
                    self.validate_alloc_len(n, "Invalid typed array length")?
                }
                (None, None) => 0,
            };
            // For a primitive length argument the proto access was deferred until
            // *after* `ToIndex` above (23.2.5.1 step 6.c) — resolve it now, invoking
            // (and propagating) a throwing `prototype` accessor before allocation.
            let nt_proto = match nt_proto {
                Some(p) => p,
                None => self.typed_newtarget_proto(kind, callee, native_new_target)?,
            };
            let buf = self.make_array_buffer(length * elem_size);
            let bytes_h = self.array_buffer_bytes(buf).unwrap();
            let view = self.realm.new_typed_array(bytes_h, buf, 0, length, kind);
            if let Some(s) = src {
                // For a BigInt typed array, ToBigInt every source element up front
                // (a Number element throws TypeError, per spec). For a numeric kind,
                // ToNumber each element (so a wrapper / a `valueOf`-bearing object /
                // a numeric string coerces, rather than being written as NaN by the
                // infallible bulk write). When the source was a real array taken via
                // `elements_vec` (not the already-coerced array-like/iterable path)
                // these values are still raw, so the coercion is required here.
                let s = if is_bigint_kind(kind) {
                    let mut coerced = Vec::with_capacity(s.len());
                    for v in s {
                        coerced.push(self.coerce_typed_array_write(view, v)?);
                    }
                    coerced
                } else {
                    let mut coerced = Vec::with_capacity(s.len());
                    for v in s {
                        coerced.push(self.coerce_to_number(v)?);
                    }
                    coerced
                };
                // Bulk write-through: one buffer borrow, no per-element heap lookup.
                self.realm.typed_set_from_numbers(view, 0, &s);
            }
            // Link the view's `[[Prototype]]` to the resolved constructor prototype
            // (the *newTarget*'s under `Reflect.construct` / a subclass `super()`),
            // so `result.constructor`, `Object.getPrototypeOf(result)`, and inherited
            // members resolve.
            if let Some(proto) = nt_proto {
                self.realm.set_native_proto(view, proto);
            }
            return Ok(NanBox::handle(view.to_raw()));
        }
        // `new Number(x)` / `new String(x)` / `new Boolean(x)`: a primitive
        // wrapper object boxing the coerced primitive (`valueOf` recovers it).
        if matches!(id, N_NUMBER | N_STRING | N_BOOLEAN) {
            let prim = match id {
                N_NUMBER => {
                    // `new Number(value)`: ToNumber(value) (number hint) — a Symbol or
                    // an abrupt `valueOf`/`toString` throws (was an infallible
                    // `to_number` that swallowed these). A BigInt converts to a double.
                    let n = match args.first().copied() {
                        None => 0.0,
                        Some(v) => {
                            if let Some(big) = v
                                .as_handle()
                                .and_then(|r| self.realm.bigint_at(Handle::from_raw(r)))
                            {
                                big.to_f64()
                            } else {
                                let p = self.coerce_to_number(v)?;
                                self.realm.to_number(p)
                            }
                        }
                    };
                    NanBox::number(n)
                }
                N_STRING => {
                    // `new String(value)`: ToString(value) — an object runs its
                    // `toString`/`valueOf`/`@@toPrimitive` (abrupt-propagating), and a
                    // Symbol is a TypeError (unlike `String(symbol)` as a function).
                    // The string keeps any lone surrogate.
                    match args.first().copied() {
                        None => self.new_str(""),
                        Some(v)
                            if v.as_handle().is_some_and(|h| {
                                self.realm.typeof_is_string(Handle::from_raw(h))
                            }) =>
                        {
                            v
                        }
                        Some(v) => {
                            let b = self.coerce_to_string_bytes(v)?;
                            self.new_str_bytes(b)
                        }
                    }
                }
                _ => NanBox::boolean(
                    self.realm
                        .truthy(args.first().copied().unwrap_or(NanBox::undefined())),
                ),
            };
            let wrapper = self.make_primitive_wrapper(prim, id);
            // A subclass (`class S extends Number {}` / `Reflect.construct`) links
            // the wrapper to `newTarget.prototype` (the default intrinsic was set by
            // `make_primitive_wrapper`). A cross-realm `newTarget` with a non-object
            // `.prototype` derives its own realm's `%String/Number/Boolean.prototype%`
            // (GetPrototypeFromConstructor step 4) — pass the wrapper's just-set
            // intrinsic proto as the default so `realm_default_proto` can remap it.
            if native_new_target.as_handle() != callee.as_handle()
                && let Some(wh) = wrapper.as_handle().map(Handle::from_raw)
            {
                let default = self.realm.object_proto(wh);
                if let Some(proto) =
                    self.instance_proto_checked(native_new_target, callee, default)?
                {
                    self.realm.set_object_proto(wh, Some(proto));
                }
            }
            return Ok(wrapper);
        }
        // `new Function(...)` builds an anonymous function from runtime source —
        // identical to calling `Function(...)` as a plain function.
        if id == N_FUNCTION {
            return self.build_function_constructor(args, native_new_target, callee);
        }
        if id == N_GENERATOR_FUNCTION_CTOR {
            return self.build_function_constructor_kw(
                args,
                "function*",
                native_new_target,
                callee,
            );
        }
        if id == N_ASYNC_GENERATOR_FUNCTION_CTOR {
            return self.build_function_constructor_kw(
                args,
                "async function*",
                native_new_target,
                callee,
            );
        }
        if id == N_ASYNC_FUNCTION_CTOR {
            return self.build_function_constructor_kw(
                args,
                "async function",
                native_new_target,
                callee,
            );
        }
        // The abstract `Iterator` constructor (27.1.3.1): a TypeError when
        // constructed directly (`new Iterator()` — `newTarget` is `%Iterator%`
        // itself), otherwise `OrdinaryCreateFromConstructor(newTarget,
        // "%Iterator.prototype%")`. A subclass (`class X extends Iterator {}`) or a
        // cross-realm `Reflect.construct(Iterator, [], otherRealmCtor)` derives its
        // own realm's `%Iterator.prototype%` (GetPrototypeFromConstructor step 4,
        // resolved by name against `newTarget`'s realm).
        if id == N_ITERATOR {
            if native_new_target.as_handle() == callee.as_handle() {
                let m = self.new_str("Abstract class Iterator not directly constructable");
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
            let default = self.intrinsic_proto("Iterator");
            let nt = native_new_target
                .as_handle()
                .map(Handle::from_raw)
                .unwrap_or(handle);
            // GetPrototypeFromConstructor(newTarget, "%Iterator.prototype%"): use an
            // object `newTarget.prototype`, else the `%Iterator.prototype%` of
            // `newTarget`'s realm. `%Iterator.prototype%.constructor` is an accessor,
            // so `realm_default_proto`'s name-via-`constructor` lookup cannot resolve
            // it — resolve by the known global name "Iterator" directly.
            let p = self.read_constructor_prototype(nt)?;
            let proto = if self.is_object_value(p) {
                p.as_handle().map(Handle::from_raw)
            } else {
                // Step 4 goes through `GetFunctionRealm(newTarget)`, which
                // throws when the chain reaches a revoked proxy.
                self.guard_function_realm(nt)?;
                self.realm_named_proto("Iterator", default, nt)
            };
            let obj = self.realm.new_object_with_proto(proto.or(default));
            return Ok(NanBox::handle(obj.to_raw()));
        }
        // `WeakMap`/`WeakSet` reuse the collection cell (no true weak refs here).
        let is_set = match id {
            N_SET | N_WEAKSET => true,
            N_MAP | N_WEAKMAP => false,
            // `new Symbol()` / `new BigInt()` and other non-constructor natives throw a
            // catchable TypeError rather than aborting the engine.
            _ => {
                let name = callee
                    .as_handle()
                    .and_then(|f| self.read_member(Handle::from_raw(f), "name").ok())
                    .and_then(|n| n.as_handle())
                    .and_then(|n| self.realm.string_value(Handle::from_raw(n)))
                    .unwrap_or_default();
                let m = self.new_str(&alloc::format!("{name} is not a constructor"));
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        };
        let handle = self.realm.new_collection(is_set);
        // Link the instance to its constructor's `.prototype` so
        // `Object.getPrototypeOf(new Map) === Map.prototype`, `instanceof`, and
        // inherited `Symbol.toStringTag`/`constructor` lookups resolve.
        let ctor_name = match id {
            N_MAP => "Map",
            N_SET => "Set",
            N_WEAKMAP => "WeakMap",
            N_WEAKSET => "WeakSet",
            _ => "",
        };
        let default = self.intrinsic_proto(ctor_name);
        if let Some(proto) = self.instance_proto_checked(native_new_target, callee, default)? {
            // A collection is a non-object cell: its `[[Prototype]]` link is kept
            // in the realm's native-proto table (read by `object_proto`). A subclass
            // (`class S extends Map {}` / `Reflect.construct`) links to
            // `newTarget.prototype`.
            match callee.as_handle().map(Handle::from_raw) {
                // `new Map()` itself: the realm's default link for its kind.
                Some(c)
                    if matches!(id, N_MAP | N_SET)
                        && native_new_target.as_handle() == callee.as_handle() =>
                {
                    self.realm.link_collection_proto(handle, c, proto);
                }
                _ => self.realm.set_native_proto(handle, proto),
            }
        }
        // A weak collection rejects primitive keys (its keys must be objects/symbols).
        if matches!(id, N_WEAKMAP | N_WEAKSET) {
            self.realm.set_collection_weak(handle);
        }
        // AddEntriesFromIterable: Get the adder (`set` for Map, `add` for Set)
        // once and require it callable, THEN iterate — calling the (possibly
        // user-overridden) adder per entry via [[Call]], validating that a Map
        // entry is an object and reading its `0`/`1` via [[Get]], and closing the
        // iterator (IteratorClose) on any abrupt completion.
        let first = args.first().copied().unwrap_or(NanBox::undefined());
        if !matches!(first.unpack(), Unpacked::Undefined | Unpacked::Null) {
            let map_val = NanBox::handle(handle.to_raw());
            let adder_name = if is_set { "add" } else { "set" };
            let adder = self.read_member(handle, adder_name)?;
            if !adder
                .as_handle()
                .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
            {
                return Err(self.type_error(&alloc::format!(
                    "{ctor_name}.prototype.{adder_name} is not callable"
                )));
            }
            // The intrinsic adder over a plain array: its entries go in by
            // index, with no iterator (see `iter_plain`), until one needs the
            // protocol path.
            let intrinsic_adder = matches!(id, N_MAP | N_SET)
                && adder
                    .as_handle()
                    .and_then(|a| self.realm.bound_native_at(Handle::from_raw(a)))
                    .is_some_and(|(nid, name)| {
                        let want: (u16, &[u8]) = if is_set {
                            (N_SET_PROTO_FN, b"add")
                        } else {
                            (N_MAP_PROTO_FN, b"set")
                        };
                        nid == want.0 && self.realm.string_leaf_bytes(name) == Some(want.1)
                    });
            let plain = if intrinsic_adder {
                self.plain_iterable_array(first)
            } else {
                None
            };
            let (it, next) = match plain {
                Some(arr) => match self.collection_fill_plain(handle, arr, is_set) {
                    None => return Ok(NanBox::handle(handle.to_raw())),
                    Some(k) => self.plain_array_iterator_at(arr, k)?,
                },
                None => {
                    let it = self.get_iter_object(first)?;
                    (it, self.read_member(it, "next")?)
                }
            };
            // The collection, its adder and the iterator record are rooted
            // across each step, so the generator body (or VM `next`) it
            // resumes may collect (see `host_roots`).
            let mut sc = self.root_scope(&[
                callee,
                native_new_target,
                first,
                map_val,
                adder,
                NanBox::handle(it.to_raw()),
                next,
            ]);
            while let Some(entry) = sc.step(it, next)? {
                // (The intrinsic adder's call is unobservable: its effect,
                // straight on the fresh collection.)
                let call_res = if is_set && intrinsic_adder {
                    sc.realm.collection_set(handle, entry, entry);
                    Ok(NanBox::undefined())
                } else if is_set {
                    sc.call_with_this(adder, map_val, &[entry])
                } else if !sc.is_object_value(entry) {
                    let _ = sc.iterator_close(it);
                    return Err(sc.type_error("Map iterator value is not an entry object"));
                } else {
                    let eh = entry.as_handle().map(Handle::from_raw).unwrap();
                    let k = match sc.read_member(eh, "0") {
                        Ok(k) => k,
                        Err(e) => {
                            let _ = sc.iterator_close(it);
                            return Err(e);
                        }
                    };
                    let v = match sc.read_member(eh, "1") {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = sc.iterator_close(it);
                            return Err(e);
                        }
                    };
                    if intrinsic_adder {
                        sc.realm.collection_set(handle, k, v);
                        Ok(NanBox::undefined())
                    } else {
                        sc.call_with_this(adder, map_val, &[k, v])
                    }
                };
                if let Err(e) = call_res {
                    let _ = sc.iterator_close(it);
                    return Err(e);
                }
            }
        }
        Ok(NanBox::handle(handle.to_raw()))
    }

    /// Sorts `elems` with a JS comparator (a negative result orders `a` before
    /// `b`); without one, by the elements' string forms. Insertion sort, so the
    /// comparator can call back into the interpreter.
    pub(crate) fn sort_array(
        &mut self,
        elems: Vec<NanBox>,
        cmp: NanBox,
        numeric: bool,
    ) -> Result<Vec<NanBox>, ExecError> {
        // `sort(comparefn)`: a non-undefined comparefn that is not callable is a
        // TypeError (per spec, observed before any element comparison).
        if !matches!(cmp.unpack(), Unpacked::Undefined) && !self.is_callable_value(cmp) {
            return Err(self.comparefn_error(cmp));
        }
        let has_cmp = self.is_callable_value(cmp);
        // `undefined` elements always sort to the end and are never passed to the
        // comparator; only defined values are ordered against each other.
        let undefined_count = elems
            .iter()
            .filter(|e| matches!(e.unpack(), Unpacked::Undefined))
            .count();
        let mut elems: Vec<NanBox> = elems
            .into_iter()
            .filter(|e| !matches!(e.unpack(), Unpacked::Undefined))
            .collect();
        // A **stable merge sort**. The spec requires SortCompare to be applied
        // stably; a plain insertion sort satisfies that but is O(n^2), and that
        // cost is real: sorting a 262 144-element `Uint16Array` took 23 s against
        // node's 1 ms. Merge sort keeps the stability and makes it O(n log n),
        // with short runs still finished by insertion sort (fewer comparator
        // calls, and each one may re-enter the interpreter).
        // The default order over *primitives*: `ToString` of a string, number,
        // boolean, null or BigInt runs no user code and always yields the same
        // string, so each element is converted once up front instead of twice per
        // comparison — the observable result is identical. A stable sort by
        // those keys orders exactly as the merge sort below would.
        if !has_cmp && !numeric && elems.iter().all(|&e| self.sort_key_is_pure(e)) {
            // The keys are WTF-8 (a lone surrogate keeps its own place) and are
            // ordered by UTF-16 code unit, not by code point.
            let mut keyed: Vec<(Vec<u8>, NanBox)> = Vec::with_capacity(elems.len());
            for e in elems {
                keyed.push((self.coerce_to_string_bytes(e)?, e));
            }
            keyed.sort_by(|a, b| crate::wtf8::cmp_utf16(&a.0, &b.0));
            let mut out: Vec<NanBox> = keyed.into_iter().map(|(_, e)| e).collect();
            out.extend(core::iter::repeat_n(NanBox::undefined(), undefined_count));
            return Ok(out);
        }
        let n = elems.len();
        let mut scratch = alloc::vec![NanBox::undefined(); n];
        // The comparator and every value sorted (the merge only permutes them)
        // are rooted across its calls (`sort_compare` makes them with
        // `call_cb`), so an allocating comparator may collect (see
        // `host_roots`). The caller roots what else it holds.
        // The default order's `ToString` of each object element runs as an
        // audited segment (see `crate::realm::host_roots`): what it roots and
        // makes per comparison is released after it (`sort_compare`).
        let mut sc = if has_cmp || numeric {
            self.root_scope(&[cmp])
        } else {
            self.audited_scope(&[cmp])
        };
        for e in &elems {
            sc.hold(*e);
        }
        sc.sort_run(&mut elems, &mut scratch, cmp, has_cmp, numeric)?;
        drop(sc);
        // Re-append the `undefined` holes after the ordered defined values.
        elems.extend(core::iter::repeat_n(NanBox::undefined(), undefined_count));
        Ok(elems)
    }

    /// Whether `ToString(v)` is pure for the default sort: a primitive other than
    /// a Symbol (whose `ToString` throws).
    fn sort_key_is_pure(&self, v: NanBox) -> bool {
        match v.as_handle().map(Handle::from_raw) {
            None => !v.is_hole(),
            Some(h) => self.realm.is_string_handle(h) || self.realm.is_bigint(h),
        }
    }

    /// One `SortCompare(x, y)` step: the user comparator (its result ToNumber'd
    /// through `@@toPrimitive`/`valueOf`, so side effects and abrupt completions
    /// are observable), the typed-array numeric order, or the default
    /// ToString/code-unit order. A `NaN` comparator result is normalized to `+0`
    /// (spec: "If v is NaN, return +0"), so the pair keeps its relative order.
    fn sort_compare(
        &mut self,
        x: NanBox,
        y: NanBox,
        cmp: NanBox,
        has_cmp: bool,
        numeric: bool,
    ) -> Result<f64, ExecError> {
        let order = if has_cmp {
            // (From `sort_array`'s root scope.)
            let r = self.call_cb(cmp, NanBox::undefined(), &[x, y])?;
            let n = self.coerce_to_number(r)?;
            self.realm.to_number(n)
        } else if numeric {
            // A typed array's default comparison is numeric ascending (with
            // `NaN` sorting to the end).
            let a = self.realm.to_number(x);
            let b = self.realm.to_number(y);
            if a < b || b.is_nan() {
                -1.0
            } else if a > b || a.is_nan() {
                1.0
            } else if a == 0.0 && b == 0.0 && a.is_sign_negative() != b.is_sign_negative() {
                // `CompareTypedArrayElements`: -0 sorts before +0.
                if a.is_sign_negative() { -1.0 } else { 1.0 }
            } else {
                0.0
            }
        } else {
            // The default comparator orders by `ToString` of each element
            // (which invokes a user `toString`/`valueOf`, so abrupt
            // completions propagate), compared by code units.
            // (Both strings are bytes once made: what the two coercions
            // rooted or pinned is released.)
            let mark = self.audit_mark();
            let ab = self
                .coerce_to_string_bytes(x)
                .and_then(|a| Ok((a, self.coerce_to_string_bytes(y)?)));
            self.audit_release(mark);
            let (a, b) = ab?;
            match crate::wtf8::cmp_utf16(&a, &b) {
                core::cmp::Ordering::Less => -1.0,
                core::cmp::Ordering::Greater => 1.0,
                core::cmp::Ordering::Equal => 0.0,
            }
        };
        Ok(if order.is_nan() { 0.0 } else { order })
    }

    /// Stable merge sort of `v` using `buf` (same length) as scratch. Short runs
    /// use insertion sort; the merge takes from the left half on ties, which is
    /// what makes the whole sort stable.
    fn sort_run(
        &mut self,
        v: &mut [NanBox],
        buf: &mut [NanBox],
        cmp: NanBox,
        has_cmp: bool,
        numeric: bool,
    ) -> Result<(), ExecError> {
        let n = v.len();
        if n <= 1 {
            return Ok(());
        }
        if n <= 16 {
            if sort_binary_insertion() {
                // Each element against the one before it, and when out of
                // order, a binary search of the sorted prefix for the first
                // element greater than it (after its equals: stable).
                for i in 1..n {
                    let x = v[i];
                    if self.sort_compare(v[i - 1], x, cmp, has_cmp, numeric)? <= 0.0 {
                        continue;
                    }
                    let (mut lo, mut hi) = (0usize, i - 1);
                    while lo < hi {
                        let mid = lo + (hi - lo) / 2;
                        if self.sort_compare(v[mid], x, cmp, has_cmp, numeric)? > 0.0 {
                            hi = mid;
                        } else {
                            lo = mid + 1;
                        }
                    }
                    v[lo..=i].rotate_right(1);
                }
                return Ok(());
            }
            for i in 1..n {
                let mut j = i;
                while j > 0 {
                    if self.sort_compare(v[j - 1], v[j], cmp, has_cmp, numeric)? > 0.0 {
                        v.swap(j - 1, j);
                        j -= 1;
                    } else {
                        break;
                    }
                }
            }
            return Ok(());
        }
        let mid = n / 2;
        {
            let (left, right) = v.split_at_mut(mid);
            let (bl, br) = buf.split_at_mut(mid);
            self.sort_run(left, bl, cmp, has_cmp, numeric)?;
            self.sort_run(right, br, cmp, has_cmp, numeric)?;
        }
        // Halves already in order (a sorted or nearly sorted input): the
        // merge would only copy them back. One comparison decides it.
        if self.sort_compare(v[mid - 1], v[mid], cmp, has_cmp, numeric)? <= 0.0 {
            return Ok(());
        }
        let (mut i, mut j, mut k) = (0usize, mid, 0usize);
        while i < mid && j < n {
            if self.sort_compare(v[i], v[j], cmp, has_cmp, numeric)? <= 0.0 {
                buf[k] = v[i];
                i += 1;
            } else {
                buf[k] = v[j];
                j += 1;
            }
            k += 1;
        }
        while i < mid {
            buf[k] = v[i];
            i += 1;
            k += 1;
        }
        while j < n {
            buf[k] = v[j];
            j += 1;
            k += 1;
        }
        v.copy_from_slice(&buf[..n]);
        Ok(())
    }
}

/// Whether a sort's short runs (at most 16 elements, `Array.prototype.sort`
/// and `%TypedArray%.prototype.sort` with or without a comparator) insert
/// each out-of-order element at the place a binary search of the sorted
/// prefix finds, rather than by comparing it with each element before it in
/// turn: about 45 comparisons for 16 elements in random order instead of 68,
/// and still one per element of a run already in order. Both sorts (the
/// host's and `nbvm::array_hof`'s) make the same calls in the same order.
/// `KATAAN_SORT_BINSERT=0` turns it off (read once per process).
pub(crate) fn sort_binary_insertion() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_SORT_BINSERT").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

// --- native superclasses (`class extends <built-in>`) ---
impl Interp {}

impl Interp {
    /// A readable static method's call (`target` is its `[constructor,
    /// name]` pair) answered without the by-name dispatch, when that answer
    /// runs no code: `Symbol.for(s)` of a flat String already in the global
    /// symbol registry (whose `ToString` is itself, and whose registry key is
    /// its text when that is well-formed and does not start with NUL, see
    /// `realm::user_key`). `None` for anything else.
    fn static_method_fast(&self, target: Handle, args: &[NanBox]) -> Option<NanBox> {
        let pair = self.realm.array_elements(target)?;
        let (ctor, name) = (pair.first()?.as_handle()?, pair.get(1)?.as_handle()?);
        if self.realm.native_at(Handle::from_raw(ctor)) != Some(N_SYMBOL)
            || self.realm.string_leaf_bytes(Handle::from_raw(name))? != b"for"
        {
            return None;
        }
        let bytes = self
            .realm
            .string_leaf_bytes(Handle::from_raw(args.first()?.as_handle()?))?;
        let key = core::str::from_utf8(bytes).ok()?;
        if key.starts_with('\0') {
            return None;
        }
        self.symbol_registry.get(key).copied()
    }
}
