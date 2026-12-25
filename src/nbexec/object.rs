use super::*;

impl Interp {
    /// `[[Get]]` of `key` on `h` when that is simply an own data property of an
    /// ordinary object or an Array: no proxy, typed array, module namespace,
    /// mapped `arguments` or accessor involved. `None` means "take the full
    /// `read_member` path", never "absent".
    pub(crate) fn ordinary_own_data(&self, h: Handle, key: &str) -> Option<NanBox> {
        if self.realm.proxy_at(h).is_some()
            || self.realm.typed_kind(h).is_some()
            || self.realm.is_host_exotic(h)
            || self.is_mapped_arguments(h)
        {
            return None;
        }
        if let Some(elems) = self.realm.array_elements(h) {
            if key == "length" {
                return self.realm.array_length(h).map(|n| NanBox::number(n as f64));
            }
            if let Some(i) = canonical_index(key) {
                if self.realm.array_has_index_side_table(h) {
                    return None;
                }
                return elems.get(i).copied().filter(|v| !v.is_hole());
            }
            if self.realm.accessor(h, key).is_some() {
                return None;
            }
            return self.realm.get_property(h, key);
        }
        self.realm.plain_own_data(h, key)
    }

    /// [`Self::ordinary_own_data`], else the full `[[Get]]`.
    pub(crate) fn get_own_fast(&mut self, h: Handle, key: &str) -> Result<NanBox, ExecError> {
        match self.ordinary_own_data(h, key) {
            Some(v) => Ok(v),
            None => self.read_member(h, key),
        }
    }
    /// Whether a callable's `name` / `length` should be *synthesized* for `handle`
    /// — i.e. there is no physical own slot **and** the property has not been
    /// deleted.
    ///
    /// Both are computed from the function definition on every read rather than
    /// stored, so "no physical slot" alone cannot be the test: `delete f.length`
    /// removes nothing physical for most callables, and would leave the value
    /// coming straight back. [`crate::realm::fn_meta_tombstone`] records the
    /// deletion so it sticks.
    pub(crate) fn fn_meta_synthesizable(&self, handle: Handle, key: &str) -> bool {
        !self.realm.has_own(handle, key)
            && crate::realm::fn_meta_tombstone(key)
                .is_none_or(|tomb| !self.realm.has_own(handle, tomb))
    }

    /// Throws a `TypeError` if `handle` is a revoked proxy (used to guard every
    /// proxy operation; `trap` names the operation, as V8's message does).
    pub(crate) fn guard_revoked(&mut self, handle: Handle, trap: &str) -> Result<(), ExecError> {
        if self.realm.proxy_revoked(handle) {
            let m = alloc::format!("Cannot perform '{trap}' on a proxy that has been revoked");
            let m = self.new_str(&m);
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        Ok(())
    }

    /// Resolves a proxy `handler[trap]` (`GetMethod`): `Ok(Some(fn))` when present
    /// and callable, `Ok(None)` when absent (`undefined`/`null`, so the operation
    /// forwards to the target), and a `TypeError` when present but not callable.
    pub(crate) fn proxy_trap(
        &mut self,
        handler: Handle,
        name: &str,
    ) -> Result<Option<NanBox>, ExecError> {
        // GetMethod(handler, name) is a full `[[Get]]` — it invokes an inherited
        // getter (a handler whose trap is an accessor) and propagates its throw.
        let trap = self.read_member(handler, name)?;
        if matches!(trap.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(None);
        }
        if trap
            .as_handle()
            .is_some_and(|r| self.is_callable(Handle::from_raw(r)))
        {
            return Ok(Some(trap));
        }
        Err(self.type_error(&alloc::format!("proxy '{name}' trap is not a function")))
    }

    /// `Array.isArray` semantics: follow a chain of proxies to the underlying target and
    /// report whether it is a (non-function) array. A revoked proxy in the chain throws.
    pub(crate) fn is_array_unwrap_proxy(&mut self, v: NanBox) -> Result<bool, ExecError> {
        let mut cur = v;
        for _ in 0..1000 {
            let Some(raw) = cur.as_handle() else {
                return Ok(false);
            };
            let h = Handle::from_raw(raw);
            self.guard_revoked(h, "IsArray")?;
            if let Some((target, _)) = self.realm.proxy_at(h) {
                cur = NanBox::handle(target.to_raw());
                continue;
            }
            // A genuine Array exotic object: not a VM function. A typed array is a
            // distinct `Cell::TypedArray`, so `is_array` already rejects it (per
            // `Array.isArray`).
            return Ok(self.realm.is_array(h) && !self.realm.is_vm_function(h));
        }
        Ok(false)
    }

    /// Applies a property descriptor object (`{ value }` or `{ get, set }`) to
    /// `obj[key]` — shared by `Object.defineProperty`/`defineProperties`.
    /// Builds the property descriptor object for own property `key` of `obj`
    /// (accessor or data), or `None` if `key` is not an own property.
    pub(crate) fn build_descriptor(&mut self, obj: Handle, key: &str) -> Option<NanBox> {
        // A **mapped `arguments` index** (10.4.4.1 `[[GetOwnProperty]]`): its
        // reported `[[Value]]` is the live parameter binding it aliases. Refresh the
        // stored own data property from that binding before the generic path reads
        // it (the property is always writable while mapped, so the write succeeds).
        if let Some(r) = self.arg_map_binding(obj, key) {
            let value = self.arg_ref_get(&r);
            self.realm.set_property(obj, key, value);
        }
        // A **String exotic object**'s own index / `length` (StringGetOwnProperty):
        // an index `"0".."length-1"` is `{ value: char, writable: false,
        // enumerable: true, configurable: false }`; `length` is
        // `{ value: len, writable: false, enumerable: false, configurable: false }`.
        // A wrapper's named own props fall through to the generic path below.
        if let Some(slen) = self.string_index_count(obj) {
            let build = |this: &mut Self, value: NanBox, enumerable: bool| {
                let d = this.realm.new_object();
                this.realm.set_property(d, "value", value);
                this.realm
                    .set_property(d, "writable", NanBox::boolean(false));
                this.realm
                    .set_property(d, "enumerable", NanBox::boolean(enumerable));
                this.realm
                    .set_property(d, "configurable", NanBox::boolean(false));
                NanBox::handle(d.to_raw())
            };
            if key == "length" {
                return Some(build(self, NanBox::number(slen as f64), false));
            }
            if let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
                && i < slen
            {
                let ch = self.read_member(obj, key).ok()?;
                return Some(build(self, ch, true));
            }
        }
        // A RegExp instance's `lastIndex` is an own data property
        // `{ writable: true, enumerable: false, configurable: false }` stored as a
        // compact cell field; synthesize the descriptor when it has not been
        // materialized into the aux object.
        if key == "lastIndex"
            && self.realm.regexp_flags(obj).is_some()
            && !self.realm.regex_aux_last_index_defined(obj)
        {
            let v = NanBox::number(self.realm.regex_last_index(obj) as f64);
            let d = self.realm.new_object();
            self.realm.set_property(d, "value", v);
            self.realm
                .set_property(d, "writable", NanBox::boolean(true));
            self.realm
                .set_property(d, "enumerable", NanBox::boolean(false));
            self.realm
                .set_property(d, "configurable", NanBox::boolean(false));
            return Some(NanBox::handle(d.to_raw()));
        }
        // An array index / `length` is a data property (not stored as a named slot):
        // an in-range index is writable, enumerable, configurable; `length` is
        // writable but non-enumerable and non-configurable.
        if let Some(len) = self.realm.array_length(obj) {
            // `length`: non-enumerable, non-configurable, writable unless demoted via
            // `defineProperty(arr,"length",{writable:false})`. An in-range index:
            // writable, enumerable, configurable.
            let (value, writable, enumerable, configurable) = if key == "length" {
                let writable = !self.realm.array_length_is_readonly(obj);
                (Some(NanBox::number(len as f64)), writable, false, false)
            } else if let Ok(i) = key.parse::<usize>() {
                // An array index may hold a *user-defined accessor* (via
                // `Object.defineProperty(arr, i, {get/set})`); that is reported as
                // an accessor descriptor by the generic path below, not as a data
                // property — fall through when one exists.
                // (An element past the dense store lives in the auxiliary
                // object: the generic path below reports it.)
                if i < len
                    && self.realm.array_elements(obj).is_none_or(|e| i < e.len())
                    && crate::realm::is_canonical_decimal(key)
                    && self.realm.accessor(obj, key).is_none()
                    // A hole (absent index) is not an own property even within
                    // `length`; only a present element is a data property.
                    && !self.realm.array_hole_at(obj, i)
                {
                    // An in-range index is writable/enumerable/configurable by
                    // default, but `Object.defineProperty(arr, i, …)` can demote
                    // any of those attributes (recorded in the element-flag maps);
                    // reflect the actual recorded flags rather than the defaults.
                    // A frozen array's elements are non-writable (the write is already
                    // blocked at runtime; reflect it in the descriptor too).
                    let writable =
                        !self.realm.property_is_readonly(obj, key) && !self.realm.is_frozen(obj);
                    let enumerable = self.realm.property_is_enumerable(obj, key);
                    let configurable = !self.realm.property_is_non_configurable(obj, key);
                    (
                        Some(self.realm.get_element(obj, i)),
                        writable,
                        enumerable,
                        configurable,
                    )
                } else {
                    (None, false, false, false)
                }
            } else {
                (None, false, false, false)
            };
            if let Some(v) = value {
                let d = self.realm.new_object();
                self.realm.set_property(d, "value", v);
                self.realm
                    .set_property(d, "writable", NanBox::boolean(writable));
                self.realm
                    .set_property(d, "enumerable", NanBox::boolean(enumerable));
                self.realm
                    .set_property(d, "configurable", NanBox::boolean(configurable));
                return Some(NanBox::handle(d.to_raw()));
            }
        }
        // Every built-in/ordinary function has own `length` and `name` data
        // properties with attributes `{ writable: false, enumerable: false,
        // configurable: true }` (ECMA-262 — "Built-in Function Objects" and
        // CreateBuiltinFunction). When the value is computed rather than stored —
        // natives carry no physical `length`; a bound function / class derives
        // both `name` and `length` — synthesize the descriptor from the live
        // value. A physically-stored own property (a user `defineProperty`, or a
        // native whose `name` was installed as a real slot) flows through the
        // generic data-property path below, which reads its recorded attributes.
        if matches!(key, "length" | "name")
            && self.fn_meta_synthesizable(obj, key)
            && self.is_callable(obj)
            && !self.realm.is_array(obj)
        {
            let v = self.read_member(obj, key).unwrap_or(NanBox::undefined());
            let d = self.realm.new_object();
            self.realm.set_property(d, "value", v);
            self.realm
                .set_property(d, "writable", NanBox::boolean(false));
            self.realm
                .set_property(d, "enumerable", NanBox::boolean(false));
            self.realm
                .set_property(d, "configurable", NanBox::boolean(true));
            return Some(NanBox::handle(d.to_raw()));
        }
        let configurable = NanBox::boolean(!self.realm.property_is_non_configurable(obj, key));
        if let Some((g, s)) = self.realm.accessor(obj, key) {
            let enumerable = self.realm.property_is_enumerable(obj, key);
            let d = self.realm.new_object();
            self.realm.set_property(d, "get", g);
            self.realm.set_property(d, "set", s);
            self.realm
                .set_property(d, "enumerable", NanBox::boolean(enumerable));
            self.realm.set_property(d, "configurable", configurable);
            Some(NanBox::handle(d.to_raw()))
        } else if self.realm.has_own(obj, key) {
            let v = self
                .realm
                .get_property(obj, key)
                .unwrap_or(NanBox::undefined());
            let writable = !self.realm.property_is_readonly(obj, key);
            let enumerable = self.realm.property_is_enumerable(obj, key);
            let d = self.realm.new_object();
            self.realm.set_property(d, "value", v);
            self.realm
                .set_property(d, "writable", NanBox::boolean(writable));
            self.realm
                .set_property(d, "enumerable", NanBox::boolean(enumerable));
            self.realm.set_property(d, "configurable", configurable);
            Some(NanBox::handle(d.to_raw()))
        } else {
            None
        }
    }

    /// `Object/Reflect.getOwnPropertyDescriptor(obj, key)` — routing a proxy
    /// through its `getOwnPropertyDescriptor` trap (or forwarding to the target),
    /// else building the descriptor from the own property.
    pub(crate) fn descriptor_of(&mut self, obj: Handle, key: &str) -> Result<NanBox, ExecError> {
        // A Deferred Module Namespace (`import defer`) evaluates its target on a
        // `[[GetOwnProperty]]` with a String (non-"then") key.
        #[cfg(all(feature = "module", feature = "std"))]
        self.trigger_deferred_namespace(obj, key)?;
        // A module namespace's `[[GetOwnProperty]]` reads the binding value
        // (§10.4.6.5 step 4 routes through `[[Get]]`), so a TDZ export throws.
        #[cfg(all(feature = "module", feature = "std"))]
        self.namespace_binding_tdz(obj, key)?;
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "getOwnPropertyDescriptor")?;
            if let Some(trap) = self.proxy_trap(handler, "getOwnPropertyDescriptor")? {
                let key_v = self.key_to_value(key);
                let handler_box = NanBox::handle(handler.to_raw());
                let trap_result = self.call_audited(
                    trap,
                    handler_box,
                    &[NanBox::handle(target.to_raw()), key_v],
                )?;
                // The trap result must be an Object or undefined (10.5.5 step 8).
                if !matches!(trap_result.unpack(), Unpacked::Undefined)
                    && !self.is_object_value(trap_result)
                {
                    return Err(self.type_error(
                        "proxy 'getOwnPropertyDescriptor' must return an object or undefined",
                    ));
                }
                // The target's own descriptor (proxy-aware) and extensibility drive
                // the 10.5.5 invariants.
                let target_desc = self.descriptor_of(target, key)?;
                let target_has = !matches!(target_desc.unpack(), Unpacked::Undefined);
                let ext = self.is_extensible_of(target)?;
                let extensible = self.realm.truthy(ext);
                if matches!(trap_result.unpack(), Unpacked::Undefined) {
                    // Reporting a property as absent has invariants.
                    if target_has {
                        if self.target_key_nonconfigurable(target, key) {
                            return Err(self.type_error(
                                "proxy 'getOwnPropertyDescriptor' reported a non-configurable property as absent",
                            ));
                        }
                        if !extensible {
                            return Err(self.type_error(
                                "proxy 'getOwnPropertyDescriptor' reported a property of a non-extensible target as absent",
                            ));
                        }
                    }
                    return Ok(NanBox::undefined());
                }
                // Present: normalize (ToPropertyDescriptor + CompletePropertyDescriptor)
                // and validate against the target.
                let rh = trap_result.as_handle().map(Handle::from_raw).unwrap();
                let norm = self.normalize_property_descriptor(rh)?;
                // Steps 13-14: the reported descriptor must be compatible with the
                // target's current property (or, when absent, an extensible target).
                if !self.is_compatible_property_descriptor(extensible, norm, target_desc) {
                    return Err(self.type_error(
                        "proxy 'getOwnPropertyDescriptor' reported a descriptor incompatible with the target",
                    ));
                }
                let result_configurable = self
                    .realm
                    .get_property(norm, "configurable")
                    .is_some_and(|v| self.realm.truthy(v));
                if !result_configurable {
                    // A non-configurable reported descriptor is illegal if the target
                    // has no such key, or the target's key is configurable.
                    if !target_has || !self.target_key_nonconfigurable(target, key) {
                        return Err(self.type_error(
                            "proxy 'getOwnPropertyDescriptor' reported a non-configurable descriptor for a configurable or missing target property",
                        ));
                    }
                    // A reported non-writable data descriptor requires the target's
                    // property to be non-writable too (step 15b — gated on the
                    // presence of [[Writable]], not [[Value]]).
                    let result_writable = self
                        .realm
                        .get_property(norm, "writable")
                        .is_some_and(|v| self.realm.truthy(v));
                    let has_writable = self.realm.has_own(norm, "writable");
                    if has_writable
                        && !result_writable
                        && !self.realm.property_is_readonly(target, key)
                    {
                        return Err(self.type_error(
                            "proxy 'getOwnPropertyDescriptor' reported a non-writable descriptor for a writable target property",
                        ));
                    }
                }
                // Return the *completed* descriptor object (with default attributes
                // filled), as CompletePropertyDescriptor would.
                return Ok(self.complete_descriptor(norm));
            }
            return self.descriptor_of(target, key);
        }
        Ok(self
            .build_descriptor(obj, key)
            .unwrap_or(NanBox::undefined()))
    }

    /// CompletePropertyDescriptor: fills a normalized descriptor's missing fields
    /// with their defaults so the returned object has every attribute. A data
    /// descriptor gets `value:undefined`/`writable:false`; an accessor gets
    /// `get:undefined`/`set:undefined`; both get `enumerable:false`/
    /// `configurable:false` when absent.
    fn complete_descriptor(&mut self, d: Handle) -> NanBox {
        // FromPropertyDescriptor creates the fields in a fixed order (value,
        // writable, get, set, enumerable, configurable), which `Object.keys`
        // of the result observes; the normalized `d` holds them in
        // ToPropertyDescriptor's read order instead.
        let is_accessor = self.realm.has_own(d, "get") || self.realm.has_own(d, "set");
        let fields: [(&str, NanBox); 4] = if is_accessor {
            [
                ("get", NanBox::undefined()),
                ("set", NanBox::undefined()),
                ("enumerable", NanBox::boolean(false)),
                ("configurable", NanBox::boolean(false)),
            ]
        } else {
            [
                ("value", NanBox::undefined()),
                ("writable", NanBox::boolean(false)),
                ("enumerable", NanBox::boolean(false)),
                ("configurable", NanBox::boolean(false)),
            ]
        };
        let out = self.realm.new_object();
        for (name, default) in fields {
            let v = if self.realm.has_own(d, name) {
                self.realm.get_property(d, name).unwrap_or(default)
            } else {
                default
            };
            self.realm.set_property(out, name, v);
        }
        NanBox::handle(out.to_raw())
    }

    /// `Object/Reflect.isExtensible(obj)` — routing a proxy through its
    /// `isExtensible` trap (or forwarding to the target).
    pub(crate) fn is_extensible_of(&mut self, obj: Handle) -> Result<NanBox, ExecError> {
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "isExtensible")?;
            if let Some(trap) = self.proxy_trap(handler, "isExtensible")? {
                let handler_box = NanBox::handle(handler.to_raw());
                let r = self.call_audited(trap, handler_box, &[NanBox::handle(target.to_raw())])?;
                let result = self.realm.truthy(r);
                // Invariant (10.5.3 step 8): the boolean trap result must equal the
                // target's actual `[[IsExtensible]]()` — else a TypeError. The
                // target's extensibility is authoritative; a trap cannot lie.
                let target_ext = self.is_extensible_of(target)?;
                if result != self.realm.truthy(target_ext) {
                    return Err(self.type_error(
                        "proxy 'isExtensible' trap result does not match the target's extensibility",
                    ));
                }
                return Ok(NanBox::boolean(result));
            }
            // An absent trap forwards to the target's `[[IsExtensible]]` — recursing
            // so a target that is itself a proxy runs its own trap.
            return self.is_extensible_of(target);
        }
        Ok(NanBox::boolean(self.realm.is_extensible(obj)))
    }

    /// `Object/Reflect.setPrototypeOf(obj, proto)` — routing a proxy through its
    /// `setPrototypeOf` trap (or forwarding to the target).
    /// `Object.getPrototypeOf` / `Reflect.getPrototypeOf`, honoring a proxy's
    /// `getPrototypeOf` trap (else forwarding to the target / reading the link).
    pub(crate) fn get_proto_of(&mut self, obj: Handle) -> Result<NanBox, ExecError> {
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "getPrototypeOf")?;
            if let Some(trap) = self.proxy_trap(handler, "getPrototypeOf")? {
                let handler_box = NanBox::handle(handler.to_raw());
                let r = self.call_audited(trap, handler_box, &[NanBox::handle(target.to_raw())])?;
                // The trap result must be an Object or null (ECMA-262 step 7).
                if !matches!(r.unpack(), Unpacked::Null) && !self.is_object_value(r) {
                    return Err(
                        self.type_error("proxy getPrototypeOf trap must return an object or null")
                    );
                }
                // Invariant (10.5.1 steps 9-11): a non-extensible target must report
                // its actual [[Prototype]]. Both `IsExtensible(target)` and
                // `target.[[GetPrototypeOf]]()` are the *internal methods* — a target
                // that is itself a Proxy runs its own traps (reading the raw cell
                // would report every proxy as non-extensible with a null prototype).
                let ext = self.is_extensible_of(target)?;
                if !self.realm.truthy(ext) {
                    let actual = self.get_proto_of(target)?;
                    if !self.realm.strict_equals(r, actual) {
                        return Err(self.type_error(
                            "proxy 'getPrototypeOf' returned a different prototype for a non-extensible target",
                        ));
                    }
                }
                return Ok(r);
            }
            // An absent trap forwards to the target's `[[GetPrototypeOf]]` —
            // recursing so a target that is itself a proxy runs its own trap.
            return self.get_proto_of(target);
        }
        Ok(self
            .realm
            .object_proto(obj)
            .map_or(NanBox::null(), |p| NanBox::handle(p.to_raw())))
    }

    /// `OrdinarySetPrototypeOf` (and the proxy `setPrototypeOf` trap). Returns the
    /// boolean success: `Object.setPrototypeOf` throws when it is `false`, while
    /// `Reflect.setPrototypeOf` surfaces it. A non-extensible object rejects any
    /// change to a *different* prototype (setting the same prototype is a no-op
    /// that still succeeds).
    pub(crate) fn set_proto_of(
        &mut self,
        obj: Handle,
        proto: Option<Handle>,
    ) -> Result<bool, ExecError> {
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "setPrototypeOf")?;
            if let Some(trap) = self.proxy_trap(handler, "setPrototypeOf")? {
                let proto_box = proto.map_or(NanBox::null(), |p| NanBox::handle(p.to_raw()));
                let handler_box = NanBox::handle(handler.to_raw());
                let r = self.call_audited(
                    trap,
                    handler_box,
                    &[NanBox::handle(target.to_raw()), proto_box],
                )?;
                if !self.realm.truthy(r) {
                    return Ok(false);
                }
                // Steps 9-13: `extensibleTarget = ? IsExtensible(target)` — routed
                // through the target's (possibly proxy) `[[IsExtensible]]`. If the
                // target is extensible, return true WITHOUT consulting its prototype
                // (so a throwing `getPrototypeOf` is not observed). Otherwise the new
                // prototype must equal `? target.[[GetPrototypeOf]]()`.
                let ext = self.is_extensible_of(target)?;
                let extensible = self.realm.truthy(ext);
                if extensible {
                    return Ok(true);
                }
                let target_proto = self.get_proto_of(target)?;
                let proto_box = proto.map_or(NanBox::null(), |p| NanBox::handle(p.to_raw()));
                if !self.realm.strict_equals(proto_box, target_proto) {
                    return Err(self.type_error(
                        "proxy 'setPrototypeOf' changed the prototype of a non-extensible target",
                    ));
                }
                return Ok(true);
            }
            return self.set_proto_of(target, proto);
        }
        // A non-extensible object's prototype is fixed: a change to a different
        // [[Prototype]] fails (returns false); setting the current value is a no-op
        // that succeeds.
        let current = self.realm.object_proto(obj);
        if current == proto {
            return Ok(true);
        }
        // `Object.prototype` is an immutable-prototype exotic object (10.4.7.2):
        // its `[[SetPrototypeOf]]` succeeds only for the current prototype (handled
        // just above) and otherwise fails — so `setPrototypeOf(Object.prototype, x)`
        // throws and `Reflect.setPrototypeOf` returns `false`.
        if self.realm.default_object_proto() == Some(obj) {
            return Ok(false);
        }
        if !self.realm.is_extensible(obj) {
            return Ok(false);
        }
        // Reject a cycle: walk `proto`'s ordinary [[Prototype]] chain; if it
        // reaches `obj`, setting it would form a loop (a chain through an exotic
        // proxy stops the static check, matching the spec's early-exit). (10.1.2)
        let mut cur = proto;
        while let Some(p) = cur {
            if p == obj {
                return Ok(false);
            }
            // Stop at a proxy: its [[GetPrototypeOf]] is not an ordinary link, so the
            // static cycle scan ends here (the spec allows the assignment).
            if self.realm.proxy_at(p).is_some() {
                break;
            }
            cur = self.realm.object_proto(p);
        }
        self.note_error_class(obj, current);
        self.realm.set_object_proto(obj, proto);
        Ok(true)
    }

    /// `HasProperty(obj, key)` — whether `key` is present on `obj` or anywhere on
    /// its prototype chain (own data/accessor property, or an in-range array index /
    /// `length`). Mirrors the `in` operator / `Reflect.has`.
    pub(crate) fn has_property(&mut self, obj: Handle, key: &str) -> bool {
        // Route through the proxy-aware `[[HasProperty]]` (`has_property_proxied`)
        // so a **proxy** receiver — or a proxy anywhere on the prototype chain —
        // forwards to its `has` trap / target instead of reporting every index as
        // absent. This is what makes generic array-like algorithms and iteration
        // (`[...proxyOfArray]`, `Array.prototype.forEach.call(proxy, …)`) observe
        // the proxied elements rather than skipping them as holes. The proxied
        // form's non-proxy path is a superset of the plain chain walk (it also
        // honors in-range array indices and accessors), so ordinary objects are
        // unaffected. A throwing `has` trap — an extreme edge in the boolean
        // callers — collapses to `false`; call sites where a trap throw must
        // propagate (the `in` operator, `Reflect.has`) use `has_property_proxied`
        // directly.
        self.has_property_proxied(obj, key).unwrap_or(false)
    }

    /// ToPropertyDescriptor (ECMA-262 6.2.6.5): normalizes a user-supplied
    /// descriptor object into a fresh plain object whose own data properties are
    /// exactly the descriptor fields present (via `HasProperty`, prototype-chain
    /// aware), each read with `Get` (invoking inherited getters). Coerces
    /// `enumerable`/`configurable`/`writable` to booleans. Throws a `TypeError` if a
    /// supplied `get`/`set` is neither callable nor `undefined`.
    pub(crate) fn normalize_property_descriptor(
        &mut self,
        desc: Handle,
    ) -> Result<Handle, ExecError> {
        let out = self.realm.new_object();
        // Field order is observable through a proxy descriptor (`has`/`get` traps):
        // ToPropertyDescriptor reads enumerable, configurable, value, writable,
        // get, set — in exactly that order.
        for field in ["enumerable", "configurable"] {
            if self.has_property(desc, field) {
                let v = self.read_member(desc, field)?;
                self.realm
                    .set_property(out, field, NanBox::boolean(self.realm.truthy(v)));
            }
        }
        if self.has_property(desc, "value") {
            let v = self.read_member(desc, "value")?;
            self.realm.set_property(out, "value", v);
        }
        if self.has_property(desc, "writable") {
            let v = self.read_member(desc, "writable")?;
            self.realm
                .set_property(out, "writable", NanBox::boolean(self.realm.truthy(v)));
        }
        for field in ["get", "set"] {
            if self.has_property(desc, field) {
                let v = self.read_member(desc, field)?;
                let ok = matches!(v.unpack(), Unpacked::Undefined)
                    || v.as_handle()
                        .is_some_and(|r| self.is_callable(Handle::from_raw(r)));
                if !ok {
                    let m = self.new_str("Getter/setter must be a function or undefined");
                    return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
                }
                self.realm.set_property(out, field, v);
            }
        }
        Ok(out)
    }

    /// FromPropertyDescriptor (ECMA-262 6.2.6.4): a fresh plain object carrying the
    /// fields the *normalized* descriptor `nd` has, created in spec order — value,
    /// writable, get, set, enumerable, configurable. The order is observable
    /// (`Object.getOwnPropertyNames` on the descriptor a proxy `defineProperty`
    /// trap receives), so it must not simply mirror `nd`'s own insertion order.
    pub(crate) fn descriptor_object_from(&mut self, nd: Handle) -> Handle {
        let out = self.realm.new_object();
        for field in [
            "value",
            "writable",
            "get",
            "set",
            "enumerable",
            "configurable",
        ] {
            if self.realm.has_own(nd, field) {
                let v = self
                    .realm
                    .get_property(nd, field)
                    .unwrap_or(NanBox::undefined());
                self.realm.set_property(out, field, v);
            }
        }
        out
    }

    /// `IsCompatiblePropertyDescriptor(Extensible, Desc, Current)` — the
    /// object-less `ValidateAndApplyPropertyDescriptor` (10.1.6.3) used to validate
    /// a proxy `defineProperty` / `getOwnPropertyDescriptor` trap result against the
    /// target's current own property. `requested` is the *normalized* descriptor
    /// (its own fields are exactly the descriptor fields present); `current` is
    /// `undefined` (the property is absent on the target) or a fully-completed
    /// descriptor object (as `build_descriptor` / `complete_descriptor` produce).
    pub(crate) fn is_compatible_property_descriptor(
        &mut self,
        extensible: bool,
        requested: Handle,
        current: NanBox,
    ) -> bool {
        let Some(cur) = current
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| !matches!(current.unpack(), Unpacked::Undefined))
        else {
            // Current is undefined: a new property is only compatible with an
            // extensible target.
            return extensible;
        };
        // Presence of a field on the *requested* descriptor.
        let has = |this: &Self, k: &str| this.realm.has_own(requested, k);
        let req_truthy = |this: &Self, k: &str| {
            this.realm
                .get_property(requested, k)
                .is_some_and(|v| this.realm.truthy(v))
        };
        let cur_truthy = |this: &Self, k: &str| {
            this.realm
                .get_property(cur, k)
                .is_some_and(|v| this.realm.truthy(v))
        };

        let cur_configurable = cur_truthy(self, "configurable");
        if cur_configurable {
            // A configurable current property accepts any change.
            return true;
        }
        // Non-configurable current property.
        if has(self, "configurable") && req_truthy(self, "configurable") {
            return false;
        }
        if has(self, "enumerable")
            && req_truthy(self, "enumerable") != cur_truthy(self, "enumerable")
        {
            return false;
        }
        let req_has_value = has(self, "value");
        let req_has_writable = has(self, "writable");
        let req_has_get = has(self, "get");
        let req_has_set = has(self, "set");
        let req_is_generic = !req_has_value && !req_has_writable && !req_has_get && !req_has_set;
        if req_is_generic {
            return true;
        }
        let req_is_data = req_has_value || req_has_writable;
        let cur_is_data = self.realm.has_own(cur, "value") || self.realm.has_own(cur, "writable");
        if cur_is_data != req_is_data {
            // Changing a non-configurable property between data and accessor.
            return false;
        }
        if cur_is_data {
            if !cur_truthy(self, "writable") {
                if req_has_writable && req_truthy(self, "writable") {
                    return false;
                }
                if req_has_value {
                    let rv = self
                        .realm
                        .get_property(requested, "value")
                        .unwrap_or(NanBox::undefined());
                    let cv = self
                        .realm
                        .get_property(cur, "value")
                        .unwrap_or(NanBox::undefined());
                    if !self.realm.same_value(rv, cv) {
                        return false;
                    }
                }
            }
        } else {
            // Both accessor descriptors: a non-configurable accessor's get/set are
            // fixed.
            for field in ["get", "set"] {
                if has(self, field) {
                    let rv = self
                        .realm
                        .get_property(requested, field)
                        .unwrap_or(NanBox::undefined());
                    let cv = self
                        .realm
                        .get_property(cur, field)
                        .unwrap_or(NanBox::undefined());
                    if !self.realm.same_value(rv, cv) {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Applies a property descriptor (the shared `Object.defineProperty` / `Reflect
    /// .defineProperty` logic). Returns whether `[[DefineOwnProperty]]` succeeded. An
    /// *invalid* descriptor always throws; a *failed* definition (new property on a
    /// non-extensible object, or a disallowed redefine of a non-configurable one) throws
    /// when `reflect` is false (Object.defineProperty) but returns `Ok(false)` when it is
    /// true (Reflect.defineProperty, which yields a boolean rather than throwing).
    pub(crate) fn apply_descriptor(
        &mut self,
        obj: Handle,
        key: &str,
        desc: Handle,
        reflect: bool,
    ) -> Result<bool, ExecError> {
        let r = self.apply_descriptor_inner(obj, key, desc, reflect);
        // A global `var`/function binding is its global-object property: the
        // new value / writability / accessor reaches the binding (a no-op for
        // any other object). Done even when the definition threw or failed —
        // a descriptor getter may have changed the property meanwhile.
        self.sync_global_binding_attrs(obj, key);
        r
    }

    /// A literal's or class body's method definition (`Op` define-method):
    /// `SetFunctionName(f, fname)` (the define of `f`'s own `name` as
    /// `{value: fname, writable: false, enumerable: false, configurable:
    /// true}`), then `DefinePropertyOrThrow(o, key, desc)` with the method
    /// (`kind` 0), getter (1) or setter (2) and `enumerable` — done as
    /// exactly the property operations [`apply_descriptor`](Self::apply_descriptor)
    /// makes for these descriptors, without building them, when nothing
    /// exotic is involved: `f` is a fresh VM closure whose `name` is still
    /// synthesized, and `o` is an ordinary extensible object (not a global
    /// object, mapped `arguments`, tracked built-in prototype or host-exotic
    /// one) owning no `key` (a string key). `false`, having changed nothing,
    /// for anything else.
    pub(crate) fn define_method_fast(
        &mut self,
        o: Handle,
        f: Handle,
        key: &str,
        fname: Option<NanBox>,
        kind: u8,
        enumerable: bool,
    ) -> bool {
        if key.starts_with('\0')
            || !self.realm.is_vm_function(f)
            || self.realm.is_host_exotic(f)
            || !self.realm.is_plain_object(o)
            || self.realm.is_host_exotic(o)
            || self.realm.is_dispatch_tracked_proto(o)
            || self.is_mapped_arguments(o)
            || crate::nbvm::VmHost::is_global_object(self, NanBox::handle(o.to_raw()))
            || !self.realm.is_extensible(o)
            || self.realm.has_own(o, key)
            || self.realm.accessor(o, key).is_some()
        {
            return false;
        }
        let Some(meta) = self.realm.vm_fn_meta_value(f, "name") else {
            return false;
        };
        // `f.name`: the synthesized property made physical (as the define
        // of a VM closure's `name` first does), then redefined — unless
        // (`fname` is `None`) the synthesized one already holds the name,
        // with the attributes the redefinition gives it, at the position
        // the physical one would take.
        if let Some(fname) = fname {
            self.define_fn_name(f, meta, fname);
        }
        self.define_method_on(o, f, key, kind, enumerable);
        true
    }

    /// `f.name := fname` for [`define_method_fast`](Self::define_method_fast):
    /// the synthesized `meta` made physical, then redefined.
    fn define_fn_name(&mut self, f: Handle, meta: NanBox, fname: NanBox) {
        self.realm.set_property(f, "name", meta);
        self.realm.mark_hidden(f, "name");
        self.realm.set_readonly_property(f, "name");
        self.realm.clear_accessor(f, "name");
        self.realm.clear_readonly_property(f, "name");
        self.realm.force_set_property(f, "name", fname);
        self.realm.set_readonly_property(f, "name");
        self.realm.mark_hidden(f, "name");
        self.realm.clear_non_configurable_property(f, "name");
    }

    /// `o[key] := f` for [`define_method_fast`](Self::define_method_fast): a
    /// new accessor (`kind` 1 getter, 2 setter) or writable data property.
    fn define_method_on(&mut self, o: Handle, f: Handle, key: &str, kind: u8, enumerable: bool) {
        let func = NanBox::handle(f.to_raw());
        if kind == 1 || kind == 2 {
            let (getter, setter) = if kind == 1 {
                (func, NanBox::undefined())
            } else {
                (NanBox::undefined(), func)
            };
            // (No own property of this key: `define_method_fast` checked.
            // The accessor's place in the key order is `define_accessor`'s.)
            if self
                .realm
                .define_fresh_accessor(o, key, (getter, setter), enumerable)
            {
                return;
            }
            self.realm.clear_readonly_property(o, key);
            self.realm.define_accessor(o, key, getter, setter);
        } else {
            self.realm.clear_accessor(o, key);
            self.realm.clear_readonly_property(o, key);
            self.realm.force_set_property(o, key, func);
        }
        if enumerable {
            self.realm.clear_hidden_property(o, key);
        } else {
            self.realm.mark_hidden(o, key);
        }
        self.realm.clear_non_configurable_property(o, key);
    }

    fn apply_descriptor_inner(
        &mut self,
        obj: Handle,
        key: &str,
        desc: Handle,
        reflect: bool,
    ) -> Result<bool, ExecError> {
        // A VM closure's synthesized `length`/`name` become a physical slot
        // (same value and attributes, same key position) before being
        // redefined, so a partial descriptor updates a real property.
        if matches!(key, "length" | "name")
            && let Some(v) = self.realm.vm_fn_meta_value(obj, key)
        {
            self.realm.set_property(obj, key, v);
            self.realm.mark_hidden(obj, key);
            self.realm.set_readonly_property(obj, key);
        }
        // A module namespace exotic object has its own `[[DefineOwnProperty]]`
        // (§10.4.6.11): a String key can only be redefined inertly; a non-export
        // or shape-altering request fails (Reflect → false, Object → TypeError).
        #[cfg(all(feature = "module", feature = "std"))]
        if let Some(ok) = self.namespace_define_own_property(obj, key, desc)? {
            if !ok && !reflect {
                return Err(self.type_error(&alloc::format!(
                    "Cannot redefine property '{key}' of a module namespace object"
                )));
            }
            return Ok(ok);
        }
        // A proxy routes `Object.defineProperty` through its `defineProperty` trap
        // (called `trap(target, key, descriptor)`), or forwards to the target.
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "defineProperty")?;
            if let Some(trap) = self.proxy_trap(handler, "defineProperty")? {
                // 10.5.6 step 7: the trap receives `FromPropertyDescriptor(Desc)` —
                // a *fresh* object holding only the fields ToPropertyDescriptor kept,
                // with the booleans already coerced. Forwarding the caller's raw
                // attributes object instead leaked `configurable: 17` (and an
                // `enumerable: undefined` that should have become `false`) into the
                // trap, and let the trap see object identity it must not.
                // Normalized exactly once: ToPropertyDescriptor's reads of the
                // caller's descriptor are observable, so running it a second time
                // for the invariant checks below would re-invoke their getters.
                let nd = self.normalize_property_descriptor(desc)?;
                // The trap receives `FromPropertyDescriptor(Desc)` — a *fresh*
                // object whose fields are created in spec order (value, writable,
                // get, set, enumerable, configurable). That order is observable via
                // `Object.getOwnPropertyNames` on the descriptor the trap is handed,
                // so passing `nd` directly leaked the *caller's* insertion order.
                let desc_obj = self.descriptor_object_from(nd);
                let key_v = self.key_to_value(key);
                let handler_box = NanBox::handle(handler.to_raw());
                let r = self.call_audited(
                    trap,
                    handler_box,
                    &[
                        NanBox::handle(target.to_raw()),
                        key_v,
                        NanBox::handle(desc_obj.to_raw()),
                    ],
                )?;
                // A falsy trap result is a failed [[DefineOwnProperty]]:
                // `Object.defineProperty` throws, `Reflect.defineProperty` returns
                // false.
                if !self.realm.truthy(r) {
                    if reflect {
                        return Ok(false);
                    }
                    return Err(self.type_error(&alloc::format!(
                        "proxy 'defineProperty' trap returned falsish for property '{key}'"
                    )));
                }
                // Invariants (10.5.6 steps 14-18) on a successful define, checked
                // against the same normalized descriptor the trap was handed (so the
                // caller's getters are not re-run), plus the target's current own
                // descriptor (proxy-aware) + extensibility.
                let setting_nonconf = self.realm.has_own(nd, "configurable")
                    && !self
                        .realm
                        .get_property(nd, "configurable")
                        .is_some_and(|v| self.realm.truthy(v));
                let target_desc = self.descriptor_of(target, key)?;
                let target_has = !matches!(target_desc.unpack(), Unpacked::Undefined);
                let ext = self.is_extensible_of(target)?;
                let extensible = self.realm.truthy(ext);
                if !target_has {
                    // A new property requires an extensible target; and a
                    // non-configurable descriptor cannot be added.
                    if !extensible {
                        return Err(self.type_error(
                            "proxy 'defineProperty' added a property to a non-extensible target",
                        ));
                    }
                    if setting_nonconf {
                        return Err(self.type_error(
                            "proxy 'defineProperty' added a non-configurable property absent on the target",
                        ));
                    }
                } else {
                    // Redefining an existing target property: the requested
                    // descriptor must be compatible (IsCompatiblePropertyDescriptor),
                    // and a non-configurable target property may not be redefined
                    // non-configurably unless the target's was already
                    // non-configurable.
                    if !self.is_compatible_property_descriptor(extensible, nd, target_desc) {
                        return Err(self.type_error(
                            "proxy 'defineProperty' trap result is not compatible with the target's property",
                        ));
                    }
                    // Judged from the target's descriptor as `[[GetOwnProperty]]`
                    // reports it (an array index's attributes live outside the
                    // property table, so a raw lookup saw every index configurable).
                    let target_conf = target_desc
                        .as_handle()
                        .map(Handle::from_raw)
                        .and_then(|tdh| self.realm.get_property(tdh, "configurable"))
                        .is_some_and(|v| self.realm.truthy(v));
                    if setting_nonconf && target_conf {
                        return Err(self.type_error(
                            "proxy 'defineProperty' set configurable:false on a configurable target property",
                        ));
                    }
                    // Step 18c: a non-configurable, writable *data* property on the
                    // target may not be redefined non-writable through the trap.
                    if let Some(tdh) = target_desc.as_handle().map(Handle::from_raw) {
                        let t_is_data =
                            self.realm.has_own(tdh, "value") || self.realm.has_own(tdh, "writable");
                        let t_conf = self
                            .realm
                            .get_property(tdh, "configurable")
                            .is_some_and(|v| self.realm.truthy(v));
                        let t_writable = self
                            .realm
                            .get_property(tdh, "writable")
                            .is_some_and(|v| self.realm.truthy(v));
                        let req_has_writable = self.realm.has_own(nd, "writable");
                        let req_writable = self
                            .realm
                            .get_property(nd, "writable")
                            .is_some_and(|v| self.realm.truthy(v));
                        if t_is_data && !t_conf && t_writable && req_has_writable && !req_writable {
                            return Err(self.type_error(
                                "proxy 'defineProperty' made a non-configurable writable property non-writable",
                            ));
                        }
                    }
                }
                return Ok(true);
            }
            return self.apply_descriptor(target, key, desc, reflect);
        }
        // ToPropertyDescriptor (ECMA-262 6.2.6.5): a descriptor's attributes are
        // read by `HasProperty` (which walks the prototype chain) and `Get` (which
        // invokes inherited getters), not by own-property inspection. Normalize the
        // user descriptor into a fresh plain object whose own data properties are
        // exactly the fields the descriptor *has* (anywhere on its chain), each set
        // to its `Get` value. The remainder of this routine then inspects that
        // normalized object with own-only `has_own`/`get_property`.
        let desc = self.normalize_property_descriptor(desc)?;
        // A descriptor may not mix accessor fields (`get`/`set`) with data fields
        // (`value`/`writable`) — that is an invalid descriptor (ToPropertyDescriptor).
        let has_accessor_field = self.realm.has_own(desc, "get") || self.realm.has_own(desc, "set");
        let has_data_field =
            self.realm.has_own(desc, "value") || self.realm.has_own(desc, "writable");
        if has_accessor_field && has_data_field {
            let m = self.new_str(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            );
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // Mapped `arguments` exotic `[[DefineOwnProperty]]` (10.4.4.2): capture the
        // aliased `(scope, parameter name)` up front (`None` for any other object /
        // an already-broken index). Step 3: when the descriptor demotes the index to
        // a non-writable data property *without* an explicit value, substitute the
        // current binding value into the (freshly normalized) descriptor so it is
        // preserved after the mapping breaks. The post-store mapping update (accessor
        // / value / non-writable) runs at the end, once the define has succeeded.
        let arg_binding = self.arg_map_binding(obj, key);
        if let Some(r) = &arg_binding
            && has_data_field
            && !self.realm.has_own(desc, "value")
            && self.realm.has_own(desc, "writable")
            && !self
                .realm
                .get_property(desc, "writable")
                .is_some_and(|v| self.realm.truthy(v))
        {
            let cur = self.arg_ref_get(r);
            self.realm.set_property(desc, "value", cur);
        }
        // Integer-indexed exotic `[[DefineOwnProperty]]` (ECMA-262 10.4.5.3): when
        // `obj` is a typed array and `key` is a canonical numeric index, the only
        // legal define is a writable, enumerable, configurable data property at a
        // valid index — anything else (an invalid index, a non-configurable /
        // non-enumerable / non-writable field, or an accessor) fails. A success
        // stores the (coerced) value through the element; a failure throws for
        // `Object.defineProperty` and returns `false` for `Reflect.defineProperty`.
        if self.realm.typed_kind(obj).is_some()
            && let Some(n) = canonical_numeric_index(key)
        {
            let fail = |this: &mut Self| -> Result<bool, ExecError> {
                if reflect {
                    return Ok(false);
                }
                let m = this.new_str(&alloc::format!(
                    "Cannot define property {key} on a TypedArray with an invalid descriptor or index"
                ));
                Err(ExecError::Throw(this.make_error(N_TYPE_ERROR, Some(m))))
            };
            // IsValidIntegerIndex: an in-bounds non-negative integer, `-0` excluded,
            // backing buffer attached.
            let is_neg_zero = n == 0.0 && n.is_sign_negative();
            let detached = self.typed_array_detached(obj);
            let valid = !detached
                && !is_neg_zero
                && n == (n as i64) as f64
                && n >= 0.0
                && self
                    .realm
                    .typed_len(obj)
                    .is_some_and(|len| (n as usize) < len);
            if !valid {
                return fail(self);
            }
            // An accessor descriptor, or a data field that is non-configurable /
            // non-enumerable / non-writable, is rejected.
            let bad_bool = |this: &Self, field: &str| -> bool {
                this.realm.has_own(desc, field)
                    && !this
                        .realm
                        .get_property(desc, field)
                        .is_some_and(|v| this.realm.truthy(v))
            };
            if has_accessor_field
                || bad_bool(self, "configurable")
                || bad_bool(self, "enumerable")
                || bad_bool(self, "writable")
            {
                return fail(self);
            }
            // Store the value (if the descriptor carries one), coercing to the view's
            // element type (a Number into a BigInt view throws here).
            if self.realm.has_own(desc, "value") {
                let v = self
                    .realm
                    .get_property(desc, "value")
                    .unwrap_or(NanBox::undefined());
                // Over an immutable buffer the element is a non-writable
                // data property: only a define that keeps its value succeeds
                // (ValidateAndApplyPropertyDescriptor), and it writes nothing.
                if self.realm.typed_immutable(obj) {
                    let cur = self.realm.get_element(obj, n as usize);
                    if !self.realm.same_value(v, cur) {
                        return fail(self);
                    }
                    return Ok(true);
                }
                let coerced = if self.realm.typed_kind(obj).is_some_and(is_bigint_kind) {
                    self.coerce_typed_array_write(obj, v)?
                } else {
                    self.coerce_to_number(v)?
                };
                self.realm.set_element(obj, n as usize, coerced);
            }
            return Ok(true);
        }
        // String exotic object `[[DefineOwnProperty]]` (ECMA-262 10.4.3.4): an own
        // index (`"0".."length-1"`) or `length` is a synthesized data property that
        // is non-writable and non-configurable. StringGetOwnProperty yields it, and
        // the define must be `IsCompatiblePropertyDescriptor` against it — so only a
        // same-value, same-attributes redefine succeeds; any change of value, kind,
        // writability, enumerability, or configurability fails (a TypeError for
        // `Object.defineProperty`, `false` for `Reflect.defineProperty`). A wrapper's
        // *named* own property is ordinary and falls through to the generic path.
        if let Some(slen) = self.string_index_count(obj) {
            let is_index = key
                .parse::<usize>()
                .ok()
                .filter(|&i| crate::realm::is_canonical_decimal(key) && i < slen)
                .is_some();
            if key == "length" || is_index {
                let cur_value = if key == "length" {
                    NanBox::number(slen as f64)
                } else {
                    self.read_member(obj, key)?
                };
                // An index is enumerable; `length` is not.
                let cur_enum = is_index;
                let truthy_field = |this: &Self, field: &str| -> bool {
                    this.realm.has_own(desc, field)
                        && this
                            .realm
                            .get_property(desc, field)
                            .is_some_and(|v| this.realm.truthy(v))
                };
                // IsCompatiblePropertyDescriptor for a non-configurable, non-writable
                // data property: reject making it configurable/writable, toggling
                // enumerable, switching to an accessor, or changing the value.
                let value_changed = self.realm.has_own(desc, "value") && {
                    let nv = self
                        .realm
                        .get_property(desc, "value")
                        .unwrap_or(NanBox::undefined());
                    !self.realm.same_value(nv, cur_value)
                };
                let incompatible = truthy_field(self, "configurable")
                    || truthy_field(self, "writable")
                    || has_accessor_field
                    || (self.realm.has_own(desc, "enumerable")
                        && truthy_field(self, "enumerable") != cur_enum)
                    || value_changed;
                if incompatible {
                    if reflect {
                        return Ok(false);
                    }
                    let m = self.new_str(&alloc::format!(
                        "Cannot redefine property '{key}' of a String exotic object"
                    ));
                    return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
                }
                return Ok(true);
            }
        }
        // An array's `length` is an exotic own data property governed by
        // ArraySetLength (ECMA-262 10.4.3.1): it is `{enumerable:false,
        // configurable:false}`, writable by default, and its "value" resizes the
        // array. Route it through a dedicated validator rather than the generic
        // ordinary-object path (which would store a shadowing aux slot).
        if self.realm.is_array(obj) && key == "length" {
            return self.apply_array_length_descriptor(obj, desc, reflect);
        }
        // A RegExp's `lastIndex` is a synthesized own data property
        // ({ writable:true, enumerable:false, configurable:false }) backed by the
        // cell's compact field. Before a `[[DefineOwnProperty]]`, materialize it as
        // a real aux property carrying its *actual* attributes, so the generic path
        // below merges a partial descriptor against them — a `{ value }`-only
        // redefine keeps `writable:true` (rather than falling to the new-property
        // `writable:false` default). `exec`'s `set_last_index_value` keeps the aux
        // slot in sync with the cell once it exists.
        if key == "lastIndex"
            && self.realm.regexp_flags(obj).is_some()
            && !self.realm.regex_aux_last_index_defined(obj)
        {
            let cur = NanBox::number(self.realm.regex_last_index(obj) as f64);
            self.realm.set_property(obj, "lastIndex", cur);
            self.realm.mark_hidden(obj, "lastIndex");
            self.realm.set_non_configurable_property(obj, "lastIndex");
            // `writable` intentionally left true (the synthesized default).
        }
        // ArrayDefineOwnProperty (10.4.2.1): defining an index `>= length` when the
        // array's `length` is non-writable fails — a new element cannot grow a
        // frozen length. (An in-range index, or a redefine of an existing one, is
        // governed by the ordinary rules below.)
        if self.realm.is_array(obj)
            && self.realm.array_length_is_readonly(obj)
            && let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
            && i >= self.realm.array_length(obj).unwrap_or(0)
        {
            if reflect {
                return Ok(false);
            }
            let m = self.new_str("Cannot add array index past a non-writable length");
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // A callable's `length` and `name` are own properties per spec
        // (`{writable:false, enumerable:false, configurable:true}`), but they are
        // synthesized lazily and may not be materialized in the cell's aux object
        // yet — so `has_own` would miss them. Treat them as existing own data
        // properties with their intrinsic attributes so a redefine merges over the
        // spec defaults (and the second redefine sees them as configurable).
        let is_intrinsic_callable_prop = (key == "length" || key == "name")
            && (self.realm.is_callable_cell(obj) || self.realm.is_vm_function(obj))
            && self.fn_meta_synthesizable(obj, key)
            && self.realm.accessor(obj, key).is_none();
        let is_own = self.realm.has_own(obj, key)
            || self.realm.accessor(obj, key).is_some()
            || is_intrinsic_callable_prop;
        // Adding a *new* property to a non-extensible object fails.
        if !is_own && !self.realm.is_extensible(obj) {
            if reflect {
                return Ok(false);
            }
            let m = alloc::format!(
                "Cannot define property {}, object is not extensible",
                crate::realm::key_display(key)
            );
            let m = self.new_str(&m);
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // The *shape* of the incoming descriptor (ToPropertyDescriptor semantics):
        // a field counts only when it is an OWN field of the descriptor object. A
        // descriptor with neither accessor (`get`/`set`) nor data (`value`/
        // `writable`) field is "generic" and, on a redefine, preserves the current
        // property's kind.
        let desc_is_accessor = has_accessor_field;
        let desc_is_data = has_data_field;
        // The existing property's kind and attributes (only meaningful when
        // `is_own`). An intrinsic callable `length`/`name` is a data property.
        let existing_is_accessor = self.realm.accessor(obj, key).is_some();
        // The resulting property kind: an accessor descriptor makes it an accessor,
        // a data descriptor makes it data, and a generic redefine keeps the current
        // kind (a generic *new* property defaults to a data property).
        let result_is_accessor = if desc_is_accessor {
            true
        } else if desc_is_data {
            false
        } else {
            is_own && existing_is_accessor
        };

        // ValidateAndApplyPropertyDescriptor — a non-configurable property allows
        // only a restricted set of changes; anything else is a rejection (a
        // TypeError for `Object.defineProperty`, `false` for `Reflect`).
        if is_own && self.realm.property_is_non_configurable(obj, key) {
            let writable = !self.realm.property_is_readonly(obj, key);
            let allowed = self.redefine_allowed_on_non_configurable(
                obj,
                key,
                desc,
                existing_is_accessor,
                result_is_accessor,
                writable,
            )?;
            if !allowed {
                if reflect {
                    return Ok(false);
                }
                let m = self.new_str("Cannot redefine non-configurable property");
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
        }

        // Per `ValidateAndApplyPropertyDescriptor`, redefining an existing own
        // property MERGES over its current attributes: an attribute field the
        // descriptor omits keeps the property's existing value. For a *new*
        // property each omitted attribute takes its ECMAScript default (`false`).
        // Resolve each effective attribute up front (explicit field, else the
        // preserved existing value on a redefine, else the default `false`).
        let resolve = |this: &Self, field: &str, existing: bool| -> bool {
            match this.realm.get_property(desc, field) {
                Some(v) if this.realm.has_own(desc, field) => this.realm.truthy(v),
                _ if is_own => existing,
                _ => false,
            }
        };
        let want_enum = resolve(
            self,
            "enumerable",
            self.realm.property_is_enumerable(obj, key),
        );
        let want_configurable = resolve(
            self,
            "configurable",
            is_own && !self.realm.property_is_non_configurable(obj, key),
        );
        if result_is_accessor {
            // Merge omitted accessor fields with the existing accessor's get/set so
            // a redefine that touches only enumerable/configurable keeps the
            // current getter and setter. When converting from a data property the
            // omitted side defaults to `undefined`.
            let (cur_get, cur_set) = if existing_is_accessor {
                self.realm
                    .accessor(obj, key)
                    .unwrap_or((NanBox::undefined(), NanBox::undefined()))
            } else {
                (NanBox::undefined(), NanBox::undefined())
            };
            let getter = if self.realm.has_own(desc, "get") {
                self.realm
                    .get_property(desc, "get")
                    .unwrap_or(NanBox::undefined())
            } else {
                cur_get
            };
            let setter = if self.realm.has_own(desc, "set") {
                self.realm
                    .get_property(desc, "set")
                    .unwrap_or(NanBox::undefined())
            } else {
                cur_set
            };
            // Converting a data property to an accessor: drop the stored value and
            // its writable mark. `define_accessor` only overwrites get/set when the
            // supplied value is defined, so seed a clean accessor first to allow a
            // getter/setter to be reset to `undefined`.
            //
            // Begin unified own-key order tracking *before* the data slot is deleted:
            // deleting drops the key from the shape, so if this is an existing data
            // property being redefined as an accessor, seeding now records its real
            // insertion position — otherwise `define_accessor` would seed from the
            // post-deletion key set and append the key at the end, corrupting
            // `[[OwnPropertyKeys]]` order.
            self.realm.ensure_key_order(obj);
            self.realm.clear_accessor(obj, key);
            self.realm.delete_data_slot(obj, key);
            self.realm.clear_readonly_property(obj, key);
            // An accessor at an array index (ArrayDefineOwnProperty, 10.4.2.1):
            // the dense element store can only hold data, so punch a hole at the
            // index (the accessor takes precedence on read) and grow `length` to
            // index+1 when the index is at/beyond the current length.
            if self.realm.is_array(obj)
                && let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
            {
                self.realm.array_index_to_hole(obj, i);
            }
            self.realm.define_accessor(obj, key, getter, setter);
            // Enumerable: explicit field, else preserved on redefine, else default false.
            if want_enum {
                self.realm.clear_hidden_property(obj, key);
            } else {
                self.realm.mark_hidden(obj, key);
            }
        } else {
            // An intrinsic callable `length`/`name` is non-writable by default; its
            // lazy form isn't yet flagged readonly in the aux object, so seed the
            // spec value explicitly.
            let existing_writable = is_own
                && !is_intrinsic_callable_prop
                && !existing_is_accessor
                && !self.realm.property_is_readonly(obj, key);
            let want_writable = resolve(self, "writable", existing_writable);
            // Redefining as a data property removes any prior accessor.
            self.realm.clear_accessor(obj, key);
            // A `defineProperty` redefines attributes from scratch: drop any prior
            // non-writable mark so the new value takes effect, then set it.
            self.realm.clear_readonly_property(obj, key);
            // Only overwrite the stored value when the descriptor supplies one (a
            // bare `{writable:...}` redefine keeps the existing value); a fresh
            // define with no `value` field, or a conversion from an accessor, uses
            // `undefined`.
            // For a numeric index on an array, the value lives in the dense
            // element store (so `arr[i]` reads it and `length` grows), not the aux
            // named-property map. `set_element` extends the array as needed.
            // Only a *canonical* array index (`0 ..= 2**32 - 2`) is an element; a
            // larger numeric key (`"4294967295"`+) is an ordinary named property and
            // does not grow `length`.
            let array_index = if self.realm.is_array(obj) {
                key.parse::<u32>()
                    .ok()
                    .filter(|&i| i != u32::MAX && crate::realm::is_canonical_decimal(key))
                    .map(|i| i as usize)
            } else {
                None
            };
            // Store a value at an array index, falling back to sparse aux storage
            // (and a logical `length` bump) when the index is beyond the dense cap
            // — the backing `Vec` cannot hold billions of slots, but the property
            // must still exist and `length` become `i + 1`.
            let store_array_index = |this: &mut Self, i: usize, value: NanBox| {
                if !this.realm.set_element(obj, i, value) && i >= this.realm.limits.max_array_len {
                    this.realm.force_set_property(obj, key, value);
                    let target_len = i + 1;
                    if this.realm.array_length(obj).unwrap_or(0) < target_len {
                        this.realm.set_array_length(obj, target_len);
                    }
                }
            };
            if self.realm.has_own(desc, "value") {
                let value = self
                    .realm
                    .get_property(desc, "value")
                    .unwrap_or(NanBox::undefined());
                if let Some(i) = array_index {
                    store_array_index(self, i, value);
                } else {
                    // `[[DefineOwnProperty]]` validates extensibility itself, so the
                    // store must bypass the ordinary non-extensible / frozen guard
                    // (e.g. converting an accessor to a data property on a sealed
                    // object, or changing a configurable property's value after
                    // `preventExtensions`).
                    self.realm.force_set_property(obj, key, value);
                }
            } else if !is_own || existing_is_accessor {
                if let Some(i) = array_index {
                    store_array_index(self, i, NanBox::undefined());
                } else {
                    self.realm.force_set_property(obj, key, NanBox::undefined());
                }
            }
            // Writable: explicit field, else preserved on redefine, else default false.
            if !want_writable {
                self.realm.set_readonly_property(obj, key);
            }
            // Enumerable: explicit field, else preserved on redefine, else default false.
            if want_enum {
                self.realm.clear_hidden_property(obj, key);
            } else {
                self.realm.mark_hidden(obj, key);
            }
        }
        // Configurable: explicit field, else preserved on redefine, else default false.
        if want_configurable {
            self.realm.clear_non_configurable_property(obj, key);
        } else {
            self.realm.set_non_configurable_property(obj, key);
        }
        // Mapped `arguments` `[[DefineOwnProperty]]` step 6: after a successful
        // define, keep the parameter binding in sync and/or break the mapping.
        if let Some(r) = &arg_binding {
            if desc_is_accessor {
                // Redefining the index as an accessor severs the alias.
                self.arg_map_break(obj, key);
            } else {
                // A supplied value flows through to the aliased binding (so
                // `defineProperty(arguments, i, {value})` updates the parameter).
                if self.realm.has_own(desc, "value") {
                    let v = self
                        .realm
                        .get_property(desc, "value")
                        .unwrap_or(NanBox::undefined());
                    self.arg_ref_set(r, v);
                }
                // Demoting the index to non-writable severs the alias.
                if self.realm.has_own(desc, "writable")
                    && !self
                        .realm
                        .get_property(desc, "writable")
                        .is_some_and(|v| self.realm.truthy(v))
                {
                    self.arg_map_break(obj, key);
                }
            }
        }
        Ok(true)
    }

    /// `Object.defineProperty(arr, "length", desc)` — the ArraySetLength exotic
    /// (ECMA-262 10.4.3.1). The array's `length` is `{enumerable:false,
    /// configurable:false}`, writable unless explicitly demoted. A length descriptor
    /// may change the value (resizing the array) and may turn writability off, but
    /// once non-writable it cannot be made writable again nor have its value changed.
    pub(crate) fn apply_array_length_descriptor(
        &mut self,
        obj: Handle,
        desc: Handle,
        reflect: bool,
    ) -> Result<bool, ExecError> {
        let reject = |this: &mut Self| -> Result<bool, ExecError> {
            if reflect {
                return Ok(false);
            }
            let m = this.new_str("Cannot redefine property: length");
            Err(ExecError::Throw(this.make_error(N_TYPE_ERROR, Some(m))))
        };
        // ArraySetLength: the new `length` value is coerced FIRST (ToUint32 +
        // ToNumber via ToPrimitive — running a user `valueOf`/`toString`, which may
        // throw or yield a non-integral value → RangeError), *before* any
        // descriptor-attribute rejection. (10.4.3.1 steps 2–4: the RangeError on
        // an invalid value precedes the configurable/enumerable/writable checks,
        // so `defineProperty(arr,"length",{value:-1,configurable:true})` is a
        // RangeError, not a TypeError.)
        let new_len = if self.realm.has_own(desc, "value") {
            let value = self
                .realm
                .get_property(desc, "value")
                .unwrap_or(NanBox::undefined());
            // ToUint32 / ToNumber must agree (a fractional, NaN, or out-of-range
            // length is a RangeError). `coerce_to_number` runs ToPrimitive (a
            // throwing `toString`/`valueOf` propagates; one returning a non-
            // primitive is itself a TypeError).
            //
            // Steps 3 and 4 coerce `Desc.[[Value]]` *twice* — `ToUint32` then
            // `ToNumber` — and both are observable: a `valueOf` that changes the
            // array between them (say, demoting `length` to non-writable) is
            // exactly what decides the outcome of the validation below.
            let prim = self.coerce_to_number(value)?;
            let len = self.realm.to_number(prim) as u32;
            let prim = self.coerce_to_number(value)?;
            let num = self.realm.to_number(prim);
            if !(num.is_finite() && f64::from(len) == num) {
                let m = self.new_str("Invalid array length");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            Some(len as usize)
        } else {
            None
        };
        // `length` is non-configurable and non-enumerable: reject any descriptor
        // that asks to make it configurable or enumerable.
        if self.realm.has_own(desc, "configurable")
            && self
                .realm
                .get_property(desc, "configurable")
                .is_some_and(|v| self.realm.truthy(v))
        {
            return reject(self);
        }
        if self.realm.has_own(desc, "enumerable")
            && self
                .realm
                .get_property(desc, "enumerable")
                .is_some_and(|v| self.realm.truthy(v))
        {
            return reject(self);
        }
        // A `length` descriptor is a data descriptor; accessor fields are invalid.
        if self.realm.has_own(desc, "get") || self.realm.has_own(desc, "set") {
            return reject(self);
        }
        let cur_writable = !self.realm.array_length_is_readonly(obj);
        let new_writable = if self.realm.has_own(desc, "writable") {
            self.realm
                .get_property(desc, "writable")
                .is_some_and(|v| self.realm.truthy(v))
        } else {
            cur_writable
        };
        // A non-writable `length` cannot be made writable again.
        if !cur_writable && new_writable {
            return reject(self);
        }
        if let Some(len) = new_len {
            let cur_len = self.realm.array_length(obj).unwrap_or(0);
            // A non-writable `length` rejects a value change (a same-value "change"
            // is allowed).
            if !cur_writable && len != cur_len {
                return reject(self);
            }
            // ArraySetLength: a shrink that hits a non-configurable index stops there
            // and fails (the length is left one above it). Apply the writability
            // demotion *before* reporting the failure, per 10.4.3.1 steps 17–19.
            let all_deleted = self.set_array_length_checked(obj, len)?;
            if !all_deleted {
                self.realm.set_array_length_readonly(obj, !new_writable);
                return reject(self);
            }
        }
        // Apply the (possibly lowered) writability last.
        self.realm.set_array_length_readonly(obj, !new_writable);
        Ok(true)
    }

    /// ValidateAndApplyPropertyDescriptor's non-configurable guard: whether
    /// redefining the existing **non-configurable** own property `key` of `obj` with
    /// `desc` is permitted. A non-configurable property forbids: becoming
    /// configurable, an enumerable toggle, a data<->accessor switch, an accessor
    /// get/set change, making a non-writable data property writable, and changing a
    /// non-writable data property's value (a same-value redefine is always allowed).
    pub(crate) fn redefine_allowed_on_non_configurable(
        &mut self,
        obj: Handle,
        key: &str,
        desc: Handle,
        existing_is_accessor: bool,
        result_is_accessor: bool,
        writable: bool,
    ) -> Result<bool, ExecError> {
        // Becoming configurable is never allowed.
        if self.realm.has_own(desc, "configurable")
            && self
                .realm
                .get_property(desc, "configurable")
                .is_some_and(|v| self.realm.truthy(v))
        {
            return Ok(false);
        }
        // An enumerable toggle is not allowed.
        if self.realm.has_own(desc, "enumerable")
            && self
                .realm
                .get_property(desc, "enumerable")
                .is_some_and(|v| self.realm.truthy(v))
                != self.realm.property_is_enumerable(obj, key)
        {
            return Ok(false);
        }
        // Switching kind (data <-> accessor) is not allowed.
        if result_is_accessor != existing_is_accessor {
            return Ok(false);
        }
        if existing_is_accessor {
            // An accessor's get/set cannot change.
            let (cur_get, cur_set) = self
                .realm
                .accessor(obj, key)
                .unwrap_or((NanBox::undefined(), NanBox::undefined()));
            if self.realm.has_own(desc, "get") {
                let g = self
                    .realm
                    .get_property(desc, "get")
                    .unwrap_or(NanBox::undefined());
                if !self.realm.same_value(g, cur_get) {
                    return Ok(false);
                }
            }
            if self.realm.has_own(desc, "set") {
                let s = self
                    .realm
                    .get_property(desc, "set")
                    .unwrap_or(NanBox::undefined());
                if !self.realm.same_value(s, cur_set) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        // A writable data property may change its value and writability freely.
        if writable {
            return Ok(true);
        }
        // A non-writable data property: cannot be made writable, and cannot change
        // its value.
        if self.realm.has_own(desc, "writable")
            && self
                .realm
                .get_property(desc, "writable")
                .is_some_and(|v| self.realm.truthy(v))
        {
            return Ok(false);
        }
        if self.realm.has_own(desc, "value") {
            let new_val = self
                .realm
                .get_property(desc, "value")
                .unwrap_or(NanBox::undefined());
            // An array index's value lives in the dense element store, not a named
            // slot, so read it with `get_element` for a same-value comparison.
            let cur_val = if self.realm.is_array(obj)
                && let Ok(i) = key.parse::<usize>()
                && crate::realm::is_canonical_decimal(key)
            {
                self.realm.get_element(obj, i)
            } else {
                self.realm
                    .get_property(obj, key)
                    .unwrap_or(NanBox::undefined())
            };
            if !self.realm.same_value(new_val, cur_val) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// CanBeHeldWeakly(v) (ECMA-262): true for an object or a *non-registered*
    /// symbol. A symbol obtained from `Symbol.for` (present in the global symbol
    /// registry) cannot be held weakly. Primitives (string/number/bigint/bool/
    /// null/undefined) cannot either.
    pub(crate) fn can_be_held_weakly(&self, v: NanBox) -> bool {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return false;
        };
        // A symbol: weakly holdable unless it lives in the global registry.
        if self.realm.symbol_at(h).is_some() {
            return !self.symbol_registry_keys.contains_key(&v.to_bits());
        }
        // Any other heap value that is not a non-object primitive (string /
        // bigint are heap cells but not weakly holdable).
        !self.realm.is_string_handle(h) && self.realm.bigint_at(h).is_none()
    }

    /// `thisSymbolValue(this)` (ECMA-262 20.4.3): if `this` is a Symbol
    /// primitive, return it; if it is a Symbol wrapper object (a [`PRIM_WRAP`]
    /// holding a symbol), return the boxed symbol; otherwise a TypeError. Used by
    /// the brand-checking `Symbol.prototype` methods. (Here `Object(sym)` returns
    /// the primitive itself, so the wrapper branch is a belt-and-braces fallback.)
    pub(crate) fn this_symbol_value(&mut self) -> Result<NanBox, ExecError> {
        let this = self.this_val;
        if let Some(h) = this.as_handle().map(Handle::from_raw) {
            if self.realm.symbol_at(h).is_some() {
                return Ok(this);
            }
            if let Some(prim) = self.realm.get_property(h, PRIM_WRAP)
                && prim
                    .as_handle()
                    .map(Handle::from_raw)
                    .is_some_and(|ph| self.realm.symbol_at(ph).is_some())
            {
                return Ok(prim);
            }
        }
        Err(self.type_error("Symbol.prototype.toString requires that 'this' be a Symbol"))
    }

    /// `CanonicalizeKeyedCollectionKey(key)` (ECMA-262): `-0𝔽` becomes `+0𝔽`;
    /// every other value is returned unchanged. Used by the upsert proposal's
    /// `getOrInsert`/`getOrInsertComputed` so the canonical key is both stored and
    /// handed to the callback. (`-0.0 == 0.0` in Rust, and `NanBox::number(0.0)`
    /// produces positive zero, so this normalizes the sign.)
    #[must_use]
    pub(crate) fn canonicalize_collection_key(key: NanBox) -> NanBox {
        if key.as_number() == Some(0.0) {
            NanBox::number(0.0)
        } else {
            key
        }
    }

    /// The key validation shared by `getOrInsert`/`getOrInsertComputed`. For a
    /// WeakMap, `CanBeHeldWeakly(key)` must hold — an object or a non-registered
    /// symbol — else a TypeError (this correctly rejects registered symbols and
    /// every primitive). For a non-weak Map there is no constraint.
    pub(crate) fn guard_get_or_insert_key(
        &mut self,
        coll: Handle,
        key: NanBox,
    ) -> Result<(), ExecError> {
        if !self.realm.collection_is_weak(coll) || self.can_be_held_weakly(key) {
            return Ok(());
        }
        let m = self.new_str(Self::weak_key_message(self.realm.collection_is_set(coll)));
        Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))))
    }

    /// V8's message for a value a weak collection cannot hold (`is_set`: the
    /// collection is a `WeakSet`).
    fn weak_key_message(is_set: Option<bool>) -> &'static str {
        if is_set == Some(true) {
            "Invalid value used in weak set"
        } else {
            "Invalid value used as weak map key"
        }
    }

    pub(crate) fn guard_weak_key(&mut self, coll: Handle, key: NanBox) -> Result<(), ExecError> {
        if !self.realm.collection_is_weak(coll) {
            return Ok(());
        }
        // CanBeHeldWeakly(key): an object or a *non-registered* symbol. A symbol
        // from `Symbol.for` (in the global registry) cannot be held weakly.
        if self.can_be_held_weakly(key) {
            return Ok(());
        }
        let m = self.new_str(Self::weak_key_message(self.realm.collection_is_set(coll)));
        Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))))
    }

    pub(crate) fn make_primitive_wrapper(&mut self, prim: NanBox, ctor_id: u16) -> NanBox {
        let obj = self.realm.new_object();
        // The wrapper's `[[Prototype]]` is the corresponding constructor's
        // `.prototype` (so `Object.getPrototypeOf(new Number(1)) === Number.prototype`
        // and inherited methods such as `toFixed` resolve to the prototype's).
        let ctor_name = match ctor_id {
            N_NUMBER => Some("Number"),
            N_STRING => Some("String"),
            N_BOOLEAN => Some("Boolean"),
            N_SYMBOL => Some("Symbol"),
            N_BIGINT => Some("BigInt"),
            _ => None,
        };
        // Resolved from the **running realm's** global scope (which `enter_realm`
        // swaps), not the current lexical scope: `otherRealm.Object(1n)` runs with
        // realm B as the current Realm Record, so `ToObject` must reach realm B's
        // `%BigInt.prototype%`. Reading the scope *chain* would also let a local
        // named `Number` stand in for the intrinsic. `current` remains the fallback
        // for the setup window, before the bindings are published.
        if let Some(proto) = ctor_name
            .and_then(|n| self.intrinsic_global(n).or_else(|| self.current.get(n)))
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|c| self.realm.get_property(c, "prototype"))
            .and_then(|p| p.as_handle())
            .map(Handle::from_raw)
        {
            self.realm.set_object_proto(obj, Some(proto));
        }
        self.realm.set_hidden_property(obj, PRIM_WRAP, prim);
        self.realm
            .set_hidden_property(obj, PRIM_WRAP_TYPE, NanBox::number(f64::from(ctor_id)));
        NanBox::handle(obj.to_raw())
    }

    /// Builds an `arguments` exotic object for a function call (`args`), per
    /// 10.4.4 CreateUnmappedArgumentsObject / a best-effort mapped object:
    ///
    /// - `[[Prototype]]` is `Object.prototype` (not `Array.prototype`).
    /// - Indexed elements `0..len` are ordinary enumerable, writable,
    ///   configurable own data properties.
    /// - `length` is a writable, configurable, **non-enumerable** data property.
    /// - `[Symbol.iterator]` is `Array.prototype.values` (writable, configurable,
    ///   non-enumerable), so `[...arguments]`/`for-of` work.
    /// - `callee`: in sloppy mode the *function itself* (writable, configurable,
    ///   non-enumerable) on a *mapped* object; on an *unmapped* one a poisoned
    ///   accessor throwing `TypeError`.
    /// - A hidden `ARGS_MARKER` makes `Object.prototype.toString` report
    ///   `[object Arguments]`.
    ///
    /// When `mapped_params` is `Some(names)` (a sloppy-mode function with a simple
    /// parameter list, `names` being its formal-parameter names in order), the
    /// object is **mapped**: each index `i < min(argc, names.len())` that is the
    /// *last* parameter with its name aliases the parameter binding in
    /// `self.current` (10.4.4 `CreateMappedArgumentsObject`), recorded in
    /// [`Interp::arg_maps`]. When `None` (strict, or a non-simple parameter list),
    /// the object is unmapped — the indices are a plain snapshot of the arguments.
    pub(crate) fn make_arguments_object(
        &mut self,
        args: &[NanBox],
        callee: NanBox,
        mapped_params: Option<&[&str]>,
    ) -> NanBox {
        let obj = self.realm.new_object();
        // [[Prototype]] = %Object.prototype% of the current realm (the intrinsic,
        // not whatever the `Object` global is bound to now).
        if let Some(proto) = self.realm.default_object_proto() {
            self.realm.set_object_proto(obj, Some(proto));
        }
        // Indexed elements: ordinary enumerable own data properties.
        for (i, v) in args.iter().enumerate() {
            self.realm.set_property(obj, &alloc::format!("{i}"), *v);
        }
        // `length` — writable, configurable, non-enumerable.
        self.realm
            .set_hidden_property(obj, "length", NanBox::number(args.len() as f64));
        // `[Symbol.iterator]` = `%Array.prototype.values%` — the SAME function
        // value as `Array.prototype[Symbol.iterator]` (i.e. `[][Symbol.iterator]`,
        // which aliases `values`), so a `verifyProperty(arguments, Symbol.iterator,
        // {value: [][Symbol.iterator]})` SameValue check holds. Non-enumerable.
        let iter_sym = self.well_known_symbol("iterator");
        let iter_key = self.member_key(iter_sym);
        if let Some(values) = self
            .realm
            .array_proto_intrinsic()
            .and_then(|ap| self.realm.get_property(ap, super::ARRAY_VALUES_INTRINSIC))
        {
            self.realm.set_hidden_property(obj, &iter_key, values);
        }
        // `callee`. It is the poisoned accessor on every **unmapped** arguments
        // object (10.4.4.6 CreateUnmappedArgumentsObject step 6) — not only in
        // strict mode: a *sloppy* function with a non-simple parameter list
        // (`function f(a = 0) {}`) is also unmapped and also gets the accessor.
        if mapped_params.is_none() {
            // An unmapped arguments object's `callee` is a poisoned accessor
            // (`%ThrowTypeError%`, which has own non-configurable `name`/`length`).
            // Reuse the realm's single canonical `%ThrowTypeError%` so this getter
            // is the *same* function object as `Function.prototype.caller`'s
            // (ECMA-262: one `%ThrowTypeError%` per realm); fall back to a fresh
            // native only if global setup has not installed it yet.
            let thrower_h = self.realm.throw_type_error_intrinsic().unwrap_or_else(|| {
                let h = self.realm.new_native(N_THROW_TYPE_ERROR);
                self.install_fn_name_length(h, "", 0);
                self.realm.set_non_configurable_property(h, "name");
                self.realm.set_non_configurable_property(h, "length");
                h
            });
            let thrower = NanBox::handle(thrower_h.to_raw());
            self.realm.define_accessor(obj, "callee", thrower, thrower);
            // A strict arguments object's `callee` accessor is non-enumerable AND
            // non-configurable (`{enumerable:false, configurable:false}`).
            self.realm.mark_hidden(obj, "callee");
            self.realm.set_non_configurable_property(obj, "callee");
        } else {
            self.realm.set_hidden_property(obj, "callee", callee);
        }
        self.realm
            .set_hidden_property(obj, ARGS_MARKER, NanBox::boolean(true));
        // CreateMappedArgumentsObject: build the `[[ParameterMap]]`. An index is
        // mapped iff it is bound by an argument (`i < argc`) AND its parameter name
        // does not recur in a *later* formal position (a duplicate name maps only
        // its last occurrence, per the spec's high-to-low index walk).
        if let Some(names) = mapped_params {
            let bound = args.len().min(names.len());
            let mut slots = alloc::collections::BTreeMap::new();
            for i in 0..bound {
                let name = names[i];
                if !names[i + 1..].contains(&name) {
                    slots.insert(i, String::from(name));
                }
            }
            if !slots.is_empty() {
                self.arg_maps.insert(
                    obj.to_raw(),
                    super::ArgMap {
                        scope: self.current.clone(),
                        slots,
                    },
                );
            }
        }
        NanBox::handle(obj.to_raw())
    }

    /// The `(scope, parameter name)` a mapped `arguments` index currently aliases,
    /// or `None` if `handle` is not a mapped arguments object or `key` is not (or
    /// no longer) a mapped index. `key` must be a canonical integer string.
    pub(crate) fn arg_map_binding(&self, handle: Handle, key: &str) -> Option<super::ArgRef> {
        let map = self.arg_maps.get(&handle.to_raw());
        if map.is_none() && !self.is_mapped_arguments(handle) {
            return None;
        }
        let i = key.parse::<usize>().ok()?;
        if !crate::realm::is_canonical_decimal(key) {
            return None;
        }
        // A bytecode-VM function's map is on the object itself.
        let Some(map) = map else {
            return self
                .realm
                .arguments_cell(handle, i)
                .map(super::ArgRef::Cell);
        };
        let name = map.slots.get(&i)?;
        Some(super::ArgRef::Scope(map.scope.clone(), name.clone()))
    }

    /// The current value of the binding a mapped index aliases.
    pub(crate) fn arg_ref_get(&self, r: &super::ArgRef) -> NanBox {
        match r {
            super::ArgRef::Scope(scope, name) => scope.get(name).unwrap_or_else(NanBox::undefined),
            super::ArgRef::Cell(c) => self
                .realm
                .array_elements(*c)
                .and_then(|e| e.first().copied())
                .unwrap_or(NanBox::undefined()),
        }
    }

    /// Writes the binding a mapped index aliases.
    pub(crate) fn arg_ref_set(&mut self, r: &super::ArgRef, v: NanBox) {
        match r {
            super::ArgRef::Scope(scope, name) => {
                scope.set(name, v);
            }
            super::ArgRef::Cell(c) => {
                self.realm.set_element(*c, 0, v);
            }
        }
    }

    /// Breaks the mapping of index `key` on a mapped `arguments` object (drops its
    /// slot) — the spec's `map.[[Delete]](P)` on a `delete` or on a
    /// `defineProperty` that installs an accessor / non-writable data property.
    pub(crate) fn arg_map_break(&mut self, handle: Handle, key: &str) {
        if let Some(map) = self.arg_maps.get_mut(&handle.to_raw())
            && let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
        {
            map.slots.remove(&i);
        }
        if let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
        {
            self.realm.arguments_unmap(handle, i);
        }
    }

    /// Whether the object at `handle` is a mapped `arguments` object: one
    /// with a `[[ParameterMap]]` (this interpreter's, or the VM's parameter
    /// cells on the object; see `Realm::attach_argument_cells`).
    pub(crate) fn is_mapped_arguments(&self, handle: Handle) -> bool {
        (!self.arg_maps.is_empty() && self.arg_maps.contains_key(&handle.to_raw()))
            || self.realm.has_argument_map_marker(handle)
    }

    /// `ToObject(v)` for `Object(v)`: `null`/`undefined` yield a fresh object; an
    /// existing object/array/function is returned unchanged; a primitive is boxed in
    /// its wrapper (so `Object(42).valueOf()` is `42`).
    pub(crate) fn coerce_to_object(&mut self, v: NanBox) -> NanBox {
        match v.unpack() {
            Unpacked::Undefined | Unpacked::Null => {
                NanBox::handle(self.realm.new_object().to_raw())
            }
            Unpacked::Number(_) => self.make_primitive_wrapper(v, N_NUMBER),
            Unpacked::Bool(_) => self.make_primitive_wrapper(v, N_BOOLEAN),
            Unpacked::Handle(raw) => {
                let h = Handle::from_raw(raw);
                if self.realm.is_string_handle(h) {
                    self.make_primitive_wrapper(v, N_STRING)
                } else if self.realm.symbol_at(h).is_some() {
                    // ToObject(Symbol) → a Symbol wrapper object (its prototype
                    // methods read the boxed symbol via `thisSymbolValue`).
                    self.make_primitive_wrapper(v, N_SYMBOL)
                } else if self.realm.is_bigint(h) {
                    // ToObject(BigInt) → a BigInt wrapper object.
                    self.make_primitive_wrapper(v, N_BIGINT)
                } else {
                    // An already-object value (object/array/function).
                    v
                }
            }
        }
    }

    /// Resolves a (trap-less) proxy to its target for key enumeration, so
    /// `Object.keys`/`values`/`entries` on a pass-through proxy see the target's
    /// own keys. A non-proxy is returned unchanged. (The `ownKeys` trap is not
    /// invoked here.)
    pub(crate) fn proxy_key_target(&self, mut h: crate::heap::Handle) -> crate::heap::Handle {
        while let Some((target, _)) = self.realm.proxy_at(h) {
            h = target;
        }
        h
    }

    /// `Object.keys` for a proxy that defines an `ownKeys` trap: invoke the trap,
    /// then keep each string key whose property is enumerable — via the
    /// `getOwnPropertyDescriptor` trap if present, else the target. Returns `None`
    /// when there is no `ownKeys` trap (so the caller uses the target's keys).
    pub(crate) fn proxy_own_enumerable_keys(
        &mut self,
        proxy: Handle,
    ) -> Result<Option<Vec<String>>, ExecError> {
        let Some((target, handler)) = self.realm.proxy_at(proxy) else {
            return Ok(None);
        };
        // `[[OwnPropertyKeys]]`: the validated `ownKeys` trap result, or — with no
        // trap — the target's own keys (the proxy's default forward). Either way the
        // proxy's `[[OwnPropertyKeys]]` is consulted, then EnumerableOwnPropertyNames
        // runs `[[GetOwnProperty]]` per key below.
        let _ = handler;
        let _ = target;
        let keys = self.own_property_keys_values(proxy)?;
        let mut out = Vec::new();
        for k in keys {
            // Only string keys participate in `Object.keys` (symbols are skipped).
            let Some(name) = k
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| self.realm.string_key(h))
            else {
                continue;
            };
            // EnumerableOwnPropertyNames calls `O.[[GetOwnProperty]](key)` per key —
            // the proxy's `[[GetOwnProperty]]`, which invokes the
            // `getOwnPropertyDescriptor` trap (or, absent a trap, forwards to the
            // target). Using `descriptor_of` keeps that observable interleaving even
            // when the handler has no descriptor trap (the trap *lookup* still fires
            // the handler's own `[[Get]]`, e.g. a proxy-wrapped handler).
            let desc = self.descriptor_of(proxy, &name)?;
            if matches!(desc.unpack(), Unpacked::Undefined) {
                continue;
            }
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                .is_some_and(|v| self.realm.truthy(v));
            if enumerable {
                out.push(name);
            }
        }
        Ok(Some(out))
    }

    /// `EnumerableOwnProperties(proxy, kind)` for `Object.values`/`entries`, keeping
    /// the spec-exact per-key interleaving: for each String own key,
    /// `[[GetOwnProperty]]` (the `getOwnPropertyDescriptor` trap) fires *immediately
    /// before* the enumerable key's `[[Get]]` (the `get` trap) — not a first pass of
    /// all descriptors and then a second pass of all reads. Returns `None` when
    /// `handle` is not a proxy (the caller then uses the ordinary object path).
    pub(crate) fn proxy_enumerable_entries(
        &mut self,
        proxy: Handle,
    ) -> Result<Option<Vec<(alloc::string::String, NanBox)>>, ExecError> {
        if self.realm.proxy_at(proxy).is_none() {
            return Ok(None);
        }
        // `[[OwnPropertyKeys]]`: the `ownKeys` trap, or (trapless) the target's
        // keys. Either way each key's `[[GetOwnProperty]]` below goes through the
        // proxy, so a `getOwnPropertyDescriptor` trap fires even without an
        // `ownKeys` trap.
        let keys = self.own_property_keys_values(proxy)?;
        let mut out = Vec::new();
        for k in keys {
            // Only String keys participate (symbols are skipped).
            let Some(name) = k
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|h| self.realm.string_key(h))
            else {
                continue;
            };
            // `[[GetOwnProperty]]` (proxy-aware) — the descriptor trap fires here.
            let desc = self.descriptor_of(proxy, &name)?;
            if matches!(desc.unpack(), Unpacked::Undefined) {
                continue;
            }
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                .is_some_and(|v| self.realm.truthy(v));
            if !enumerable {
                continue;
            }
            // `[[Get]]` (the `get` trap) immediately after this key's descriptor.
            let v = self.read_member(proxy, &name)?;
            out.push((name, v));
        }
        Ok(Some(out))
    }

    /// The proxy `set` trap success invariant (10.5.9): a `true` result is illegal
    /// when the target has `key` as a non-configurable, non-writable data property
    /// with a different value, or as a non-configurable accessor whose setter is
    /// undefined. Call after a `set` trap returns truthy.
    pub(crate) fn proxy_set_invariant_check(
        &mut self,
        target: Handle,
        key: &str,
        value: NanBox,
    ) -> Result<(), ExecError> {
        if let Some((g, s)) = self.realm.accessor(target, key) {
            let _ = g;
            if self.realm.property_is_non_configurable(target, key)
                && matches!(s.unpack(), Unpacked::Undefined)
            {
                return Err(self.type_error(
                    "proxy 'set' trap succeeded for a non-configurable accessor with no setter",
                ));
            }
            return Ok(());
        }
        if self.realm.has_own(target, key)
            && self.realm.property_is_non_configurable(target, key)
            && self.realm.property_is_readonly(target, key)
        {
            let cur = self
                .realm
                .get_property(target, key)
                .unwrap_or(NanBox::undefined());
            if !self.realm.strict_equals(cur, value) {
                return Err(self.type_error(
                    "proxy 'set' trap succeeded for a non-configurable non-writable property with a different value",
                ));
            }
        }
        Ok(())
    }

    /// `[[Delete]]` honoring a proxy's `deleteProperty` trap (and its invariants).
    /// Returns the boolean result. Used by `Reflect.deleteProperty`.
    pub(crate) fn delete_property_of(&mut self, obj: Handle, key: &str) -> Result<bool, ExecError> {
        // A Deferred Module Namespace (`import defer`) evaluates its target on a
        // `[[Delete]]` with a String (non-"then") key.
        #[cfg(all(feature = "module", feature = "std"))]
        self.trigger_deferred_namespace(obj, key)?;
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "deleteProperty")?;
            if let Some(trap) = self.proxy_trap(handler, "deleteProperty")? {
                let kb = self.key_to_value(key);
                let handler_box = NanBox::handle(handler.to_raw());
                let r =
                    self.call_audited(trap, handler_box, &[NanBox::handle(target.to_raw()), kb])?;
                if !self.realm.truthy(r) {
                    return Ok(false);
                }
                let present =
                    self.realm.has_own(target, key) || self.realm.accessor(target, key).is_some();
                if present && self.realm.property_is_non_configurable(target, key) {
                    return Err(self.type_error(
                        "proxy 'deleteProperty' trap removed a non-configurable property",
                    ));
                }
                if present && !self.realm.is_extensible(target) {
                    return Err(self.type_error(
                        "proxy 'deleteProperty' trap removed a property of a non-extensible target",
                    ));
                }
                return Ok(true);
            }
            return self.delete_property_of(target, key);
        }
        // Integer-indexed exotic `[[Delete]]` (10.4.5.6): a canonical numeric
        // key deletes nothing; it fails exactly when it names an element.
        if self.realm.typed_kind(obj).is_some()
            && let Some(n) = canonical_numeric_index(key)
        {
            let is_neg_zero = n == 0.0 && n.is_sign_negative();
            let valid = !self.typed_array_detached(obj)
                && !is_neg_zero
                && n == (n as i64) as f64
                && n >= 0.0
                && self
                    .realm
                    .typed_len(obj)
                    .is_some_and(|len| (n as usize) < len);
            return Ok(!valid);
        }
        // A non-proxy target: a String exotic object's own `length` / index and a
        // RegExp's own `lastIndex` are non-configurable synthesized properties, so
        // `[[Delete]]` returns false. `delete_property` only tracks physical slots,
        // so guard those exotics via their descriptor here.
        if (self.realm.string_object_len(obj).is_some() || self.realm.regexp_flags(obj).is_some())
            && let Some(desc) = self.build_descriptor(obj, key)
            && let Some(dh) = desc.as_handle().map(Handle::from_raw)
            && self
                .realm
                .get_property(dh, "configurable")
                .is_some_and(|v| !self.realm.truthy(v))
        {
            return Ok(false);
        }
        let result = self.realm.delete_property(obj, key);
        // A successful delete of a mapped `arguments` index breaks its aliasing;
        // one of a global-object property drops its binding mirror.
        if result {
            self.arg_map_break(obj, key);
            self.sync_global_object_delete(obj, key);
        }
        Ok(result)
    }

    /// `SetIntegrityLevel(O, level)` (7.3.15) routed through a proxy's traps:
    /// `[[PreventExtensions]]`, then `[[OwnPropertyKeys]]` and — per key —
    /// (`frozen` only) `[[GetOwnProperty]]` + `[[DefineOwnProperty]]` making it non-configurable
    /// (and a data property non-writable when `frozen`). A failed prevent-extensions
    /// or a rejected define is a TypeError.
    pub(crate) fn proxy_set_integrity_level(
        &mut self,
        obj: Handle,
        frozen: bool,
    ) -> Result<(), ExecError> {
        if !self.prevent_extensions_of(obj)? {
            return Err(
                self.type_error("Object.freeze/seal: object could not be made non-extensible")
            );
        }
        let keys = self.own_property_keys_values(obj)?;
        for key in keys {
            let name = self.member_key(key);
            // `sealed` defines `{configurable: false}` on every key without
            // reading it; only `frozen` asks `[[GetOwnProperty]]` first (to tell
            // a data property, which also becomes non-writable, from an accessor).
            let mut is_accessor = false;
            if frozen {
                let current = self.descriptor_of(obj, &name)?;
                if matches!(current.unpack(), Unpacked::Undefined) {
                    continue;
                }
                is_accessor = current.as_handle().map(Handle::from_raw).is_some_and(|dh| {
                    self.realm.has_own(dh, "get") || self.realm.has_own(dh, "set")
                });
            }
            let desc = self.realm.new_object();
            self.realm
                .set_property(desc, "configurable", NanBox::boolean(false));
            if frozen && !is_accessor {
                self.realm
                    .set_property(desc, "writable", NanBox::boolean(false));
            }
            // `apply_descriptor(reflect=false)` routes through the `defineProperty`
            // trap and throws a TypeError if it is rejected (DefinePropertyOrThrow).
            self.apply_descriptor(obj, &name, desc, false)?;
        }
        Ok(())
    }

    /// `TestIntegrityLevel(O, level)` (7.3.16) routed through a proxy's traps: a
    /// non-extensible object all of whose own properties (via `[[GetOwnProperty]]`)
    /// are non-configurable — and, when `frozen`, every data property non-writable.
    pub(crate) fn proxy_test_integrity_level(
        &mut self,
        obj: Handle,
        frozen: bool,
    ) -> Result<bool, ExecError> {
        let ext = self.is_extensible_of(obj)?;
        if self.realm.truthy(ext) {
            return Ok(false);
        }
        let keys = self.own_property_keys_values(obj)?;
        for key in keys {
            let name = self.member_key(key);
            let current = self.descriptor_of(obj, &name)?;
            let Some(dh) = current.as_handle().map(Handle::from_raw) else {
                continue;
            };
            let configurable = self
                .realm
                .get_property(dh, "configurable")
                .is_some_and(|v| self.realm.truthy(v));
            if configurable {
                return Ok(false);
            }
            if frozen {
                let is_data = self.realm.has_own(dh, "value") || self.realm.has_own(dh, "writable");
                let writable = self
                    .realm
                    .get_property(dh, "writable")
                    .is_some_and(|v| self.realm.truthy(v));
                if is_data && writable {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `[[PreventExtensions]]` honoring a proxy's `preventExtensions` trap. Returns
    /// the boolean success. A `true` trap result is validated against the spec
    /// invariant: the target must then report non-extensible (else a TypeError).
    pub(crate) fn prevent_extensions_of(&mut self, obj: Handle) -> Result<bool, ExecError> {
        if let Some((target, handler)) = self.realm.proxy_at(obj) {
            self.guard_revoked(obj, "preventExtensions")?;
            if let Some(trap) = self.proxy_trap(handler, "preventExtensions")? {
                let handler_box = NanBox::handle(handler.to_raw());
                let r = self.call_audited(trap, handler_box, &[NanBox::handle(target.to_raw())])?;
                if self.realm.truthy(r) {
                    // Invariant: a successful trap requires the target to be
                    // non-extensible.
                    if self.realm.is_extensible(target) {
                        return Err(self.type_error(
                            "proxy 'preventExtensions' trap returned true but the target is extensible",
                        ));
                    }
                    return Ok(true);
                }
                return Ok(false);
            }
            return self.prevent_extensions_of(target);
        }
        // A typed array's `[[PreventExtensions]]` returns **false** unless the view
        // is fixed length: making a view over a resizable buffer non-extensible
        // would be a promise the buffer can break by resizing.
        if self.typed_array_is_fixed_length(obj) == Some(false) {
            return Ok(false);
        }
        // A RegExp's `lastIndex` is an own data property that this engine keeps in a
        // compact cell field until something needs it as a real property. Integrity
        // levels are exactly that: `Object.freeze(re)` must turn `lastIndex`
        // non-writable (and `TestIntegrityLevel` must see it), so materialize the
        // aux slot before the object goes rigid.
        if self.realm.regexp_flags(obj).is_some() && !self.realm.regex_aux_last_index_defined(obj) {
            let cur = NanBox::number(self.realm.regex_last_index(obj) as f64);
            self.realm.set_property(obj, "lastIndex", cur);
            self.realm.mark_hidden(obj, "lastIndex");
            self.realm.set_non_configurable_property(obj, "lastIndex");
        }
        self.realm.prevent_extensions(obj);
        Ok(true)
    }

    /// `CreateListFromArrayLike(obj)` (default element types): the argument must be
    /// an Object; reads `length` (ToLength) then each indexed element via `[[Get]]`
    /// (so getters / proxy traps fire), returning the value list. Used by
    /// `Reflect.apply` / `Reflect.construct`.
    pub(crate) fn create_list_from_array_like(
        &mut self,
        v: NanBox,
    ) -> Result<Vec<NanBox>, ExecError> {
        if !self.is_object_value(v) {
            return Err(self.type_error("CreateListFromArrayLike called on non-object"));
        }
        let h = v.as_handle().map(Handle::from_raw).unwrap();
        // A real dense array: fast path. A hole is normalized to `undefined` — the
        // spec does `Get(obj, index)`, which on an absent index of an ordinary
        // array yields `undefined` (not the internal hole sentinel, which must
        // never escape as a value).
        if let Some(elems) = self.realm.array_elements(h) {
            return Ok(elems
                .iter()
                .map(|e| if e.is_hole() { NanBox::undefined() } else { *e })
                .collect());
        }
        let len_val = self.read_member(h, "length")?;
        let len_num = self.coerce_to_number(len_val)?;
        let raw = self.realm.to_number(len_num);
        let len = if raw.is_nan() || raw <= 0.0 {
            0
        } else {
            (raw.min(9_007_199_254_740_991.0)) as usize
        };
        let mut out = Vec::with_capacity(len.min(1 << 16));
        for i in 0..len {
            let v = self.read_member(h, &alloc::format!("{i}"))?;
            // (Kept across later getters, which may drop it.)
            self.audit_hold(v);
            out.push(v);
        }
        Ok(out)
    }

    /// A proxy's `[[OwnPropertyKeys]]` (ECMA-262 10.5.11): invoke the `ownKeys`
    /// trap and validate the result — every entry must be a String or Symbol, with
    /// no duplicates; the result must contain every non-configurable own key of the
    /// target and (when the target is non-extensible) exactly the target's own
    /// keys. Returns the validated key list (String/Symbol NanBoxes). Returns
    /// `None` if there is no `ownKeys` trap (the caller falls back to the target).
    pub(crate) fn proxy_own_keys_raw(
        &mut self,
        proxy: Handle,
    ) -> Result<Option<Vec<NanBox>>, ExecError> {
        let Some((target, handler)) = self.realm.proxy_at(proxy) else {
            return Ok(None);
        };
        self.guard_revoked(proxy, "ownKeys")?;
        let Some(trap) = self.proxy_trap(handler, "ownKeys")? else {
            return Ok(None);
        };
        let target_box = NanBox::handle(target.to_raw());
        let handler_box = NanBox::handle(handler.to_raw());
        let result = self.call_audited(trap, handler_box, &[target_box])?;
        // CreateListFromArrayLike(result, « String, Symbol »): the trap result must
        // be an Object; each element must be a String or Symbol.
        if !self.is_object_value(result) {
            return Err(self.type_error("proxy 'ownKeys' trap must return an array-like object"));
        }
        let rh = result.as_handle().map(Handle::from_raw).unwrap();
        // LengthOfArrayLike: ToLength(? Get(result, "length")). The length is
        // the trap's to choose, so it sizes nothing up front (a reservation
        // of `2**40` entries aborts), and a list past the engine's array cap
        // is a RangeError rather than an unbounded build.
        let len_val = self.read_member(rh, "length")?;
        let len_num = self.coerce_to_number(len_val)?;
        let raw = self.realm.to_number(len_num);
        let len = if raw.is_nan() || raw <= 0.0 {
            0
        } else {
            raw.min(9_007_199_254_740_991.0) as usize
        };
        if len > self.realm.limits.max_array_len {
            let m = self.new_str("proxy 'ownKeys' trap result is too long");
            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
        }
        let mut keys: Vec<NanBox> = Vec::with_capacity(len.min(1 << 16));
        let mut seen_strs: alloc::collections::BTreeSet<String> =
            alloc::collections::BTreeSet::new();
        let mut seen_syms: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
        for i in 0..len {
            let el = self.read_member(rh, &alloc::format!("{i}"))?;
            let elh = el.as_handle().map(Handle::from_raw);
            // Each key must be a String or Symbol; duplicates are a TypeError.
            if let Some(eh) = elh
                && let Some(s) = self.realm.string_key(eh)
            {
                if !seen_strs.insert(s) {
                    return Err(self.type_error("proxy 'ownKeys' trap returned duplicate entries"));
                }
            } else if let Some(eh) = elh
                && let Some((_, sid)) = self.realm.symbol_at(eh)
            {
                if !seen_syms.insert(sid) {
                    return Err(self.type_error("proxy 'ownKeys' trap returned duplicate entries"));
                }
            } else {
                return Err(
                    self.type_error("proxy 'ownKeys' trap returned a non-string, non-symbol key")
                );
            }
            keys.push(el);
        }
        // Invariant checks against the target's own keys.
        let extensible = self.realm.is_extensible(target);
        let target_keys = self.target_own_key_set(target);
        // Every non-configurable own key of the target must be present.
        for tk in &target_keys {
            let is_nonconf = self.target_key_nonconfigurable(target, tk);
            if is_nonconf && !self.key_list_contains(&keys, tk) {
                return Err(self.type_error(
                    "proxy 'ownKeys' trap omitted a non-configurable key of the target",
                ));
            }
        }
        if !extensible {
            // The result must contain exactly the target's own keys.
            for tk in &target_keys {
                if !self.key_list_contains(&keys, tk) {
                    return Err(self.type_error(
                        "proxy 'ownKeys' trap omitted a key of a non-extensible target",
                    ));
                }
            }
            for k in &keys {
                let kd = self.key_descriptor_string(*k);
                if !target_keys.contains(&kd) {
                    return Err(self.type_error(
                        "proxy 'ownKeys' trap added a key not on a non-extensible target",
                    ));
                }
            }
        }
        Ok(Some(keys))
    }

    /// The own keys of `target` as canonical descriptor strings (a symbol becomes
    /// its internal `"\0sym:<id>"` storage key), for proxy ownKeys invariants.
    fn target_own_key_set(&mut self, target: Handle) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(indices) = self.realm.array_present_indices(target) {
            for i in indices {
                out.push(alloc::format!("{i}"));
            }
            out.push(String::from("length"));
        }
        for k in self.realm.own_property_names(target).unwrap_or_default() {
            if !out.contains(&k) {
                out.push(k);
            }
        }
        for k in self.realm.object_all_keys(target) {
            if k.starts_with("\u{0}sym:") && !out.contains(&k) {
                out.push(k);
            }
        }
        out
    }

    /// The canonical descriptor string for a String/Symbol key NanBox.
    fn key_descriptor_string(&self, key: NanBox) -> String {
        if let Some(h) = key.as_handle().map(Handle::from_raw) {
            if let Some(k) = self.realm.string_key(h) {
                return k;
            }
            if let Some(id) = self.realm.symbol_id(h) {
                return crate::shape::symbol_key(id);
            }
        }
        String::new()
    }

    /// Whether the key list (String/Symbol NanBoxes) contains `target_key` (given
    /// as its canonical descriptor string).
    fn key_list_contains(&self, keys: &[NanBox], target_key: &str) -> bool {
        keys.iter()
            .any(|k| self.key_descriptor_string(*k) == target_key)
    }

    /// Whether `target`'s own property `key` (a canonical descriptor string) is
    /// non-configurable.
    fn target_key_nonconfigurable(&mut self, target: Handle, key: &str) -> bool {
        if key == "length" && self.realm.is_array(target) {
            return true; // array `length` is non-configurable
        }
        if let Some((_, _)) = self.realm.accessor(target, key) {
            return self.realm.property_is_non_configurable(target, key);
        }
        if self.realm.has_own(target, key) {
            return self.realm.property_is_non_configurable(target, key);
        }
        false
    }

    /// Whether `handle` or any object on its prototype chain carries the hidden
    /// `brand` marker. Used to detect that a receiver inherits a branded built-in
    /// prototype (`ArrayBuffer.prototype`, `%TypedArray%.prototype`, …) whose
    /// slot-requiring accessors must throw when no internal slot is present.
    pub(crate) fn brand_on_chain(&self, handle: Handle, brand: &str) -> bool {
        self.brand_owner_on_chain(handle, brand).is_some()
    }

    /// As [`Self::brand_on_chain`], but returns the object on the chain that
    /// actually carries the marker — the branded built-in *prototype*. Its realm
    /// (via the accessor it holds) is the realm whose `%TypeError%` a failed brand
    /// check must throw.
    pub(crate) fn brand_owner_on_chain(&self, handle: Handle, brand: &str) -> Option<Handle> {
        let mut cur = Some(handle);
        for _ in 0..1000 {
            let h = cur?;
            if self.realm.has_own(h, brand) {
                return Some(h);
            }
            cur = self.realm.object_proto(h);
        }
        None
    }

    pub(crate) fn object_string_tag(
        &mut self,
        h: crate::heap::Handle,
    ) -> Result<String, ExecError> {
        // The spec order (20.1.3.6) computes a `builtinTag` FIRST (IsArray is
        // proxy-aware and a proxy whose target is callable reports "Function"),
        // then a string `Symbol.toStringTag` OVERRIDES it.
        // IsArray walks proxy chains (a revoked proxy throws).
        let is_array = self.is_array_unwrap_proxy(NanBox::handle(h.to_raw()))?;
        // A callable proxy (target has [[Call]]) reports "Function".
        let is_callable_unwrapped = {
            let mut cur = h;
            let mut callable = false;
            for _ in 0..1000 {
                if let Some((target, _)) = self.realm.proxy_at(cur) {
                    cur = target;
                    continue;
                }
                callable = self.is_callable(cur);
                break;
            }
            callable
        };
        let builtin_tag = if is_array {
            "Array"
        } else if let Some(kind) = self.realm.typed_kind(h) {
            TYPED_ARRAY_KINDS[kind as usize].0
        } else if is_callable_unwrapped {
            "Function"
        } else if let Some(prim) = self.realm.get_property(h, PRIM_WRAP) {
            // A boxed primitive wrapper reports its primitive's class — but only
            // Number / Boolean / String have a builtin tag. A Symbol or BigInt
            // wrapper has no [[NumberData]]-style slot, so its tag is "Object".
            match prim.unpack() {
                Unpacked::Number(_) => "Number",
                Unpacked::Bool(_) => "Boolean",
                Unpacked::Handle(praw)
                    if self
                        .realm
                        .string_value(crate::heap::Handle::from_raw(praw))
                        .is_some() =>
                {
                    "String"
                }
                _ => "Object",
            }
        } else if self.realm.is_string_handle(h) {
            "String"
        } else if self.realm.date_at(h).is_some() {
            "Date"
        } else if self.realm.regexp_flags(h).is_some() {
            "RegExp"
        } else if self.is_error_object(h) {
            "Error"
        } else if self.realm.get_property(h, ARGS_MARKER).is_some() {
            "Arguments"
        } else {
            "Object"
        };
        // A string `Symbol.toStringTag` (read through the prototype chain, firing an
        // accessor) overrides the builtin tag.
        let tag_sym = self.well_known_symbol("toStringTag");
        let tag_key = self.member_key(tag_sym);
        let v = self.read_member(h, &tag_key)?;
        if let Some(sh) = v.as_handle().map(Handle::from_raw)
            && let Some(s) = self.realm.string_value(sh)
        {
            return Ok(s);
        }
        Ok(String::from(builtin_tag))
    }

    /// `HasProperty(O, P)` — the `in` operator / `Reflect.has`, honoring a proxy's
    /// `has` trap *anywhere on the prototype chain* (OrdinaryHasProperty recurses
    /// into `parent.[[HasProperty]]`, and a proxy parent runs its own trap).
    pub(crate) fn has_property_proxied(
        &mut self,
        obj: Handle,
        key: &str,
    ) -> Result<bool, ExecError> {
        // Integer-indexed exotic `[[HasProperty]]`: a canonical numeric index on a
        // (non-proxy) typed array is exactly IsValidIntegerIndex — the prototype
        // chain is never consulted (an out-of-bounds or proto-set numeric key is
        // absent).
        if self.realm.proxy_at(obj).is_none()
            && self.realm.typed_kind(obj).is_some()
            && let Some(n) = canonical_numeric_index(key)
        {
            let is_neg_zero = n == 0.0 && n.is_sign_negative();
            return Ok(!self.typed_array_detached(obj)
                && !is_neg_zero
                && n == (n as i64) as f64
                && n >= 0.0
                && self
                    .realm
                    .typed_len(obj)
                    .is_some_and(|len| (n as usize) < len));
        }
        let mut cur = Some(obj);
        // Bound to guard against a `getPrototypeOf` trap returning a cycle.
        for _ in 0..100_000 {
            let Some(c) = cur else { return Ok(false) };
            if let Some((target, handler)) = self.realm.proxy_at(c) {
                self.guard_revoked(c, "has")?;
                if let Some(trap) = self.proxy_trap(handler, "has")? {
                    let kb = self.key_to_value(key);
                    let handler_box = NanBox::handle(handler.to_raw());
                    let r = self.call_audited(
                        trap,
                        handler_box,
                        &[NanBox::handle(target.to_raw()), kb],
                    )?;
                    let result = self.realm.truthy(r);
                    // Invariant (10.5.7): a false result is illegal if the property
                    // exists as a non-configurable own property of the target, or if
                    // the target is non-extensible and the property is own.
                    if !result {
                        let target_has = self.realm.has_own(target, key)
                            || self.realm.accessor(target, key).is_some()
                            || (key == "length" && self.realm.is_array(target))
                            || (self.realm.array_length(target).is_some()
                                && key
                                    .parse::<usize>()
                                    .is_ok_and(|i| i < self.realm.array_length(target).unwrap()));
                        if target_has {
                            if self.target_key_nonconfigurable(target, key) {
                                return Err(self.type_error(
                                    "proxy 'has' trap returned false for a non-configurable property of the target",
                                ));
                            }
                            if !self.realm.is_extensible(target) {
                                return Err(self.type_error(
                                    "proxy 'has' trap returned false for a property of a non-extensible target",
                                ));
                            }
                        }
                    }
                    return Ok(result);
                }
                // No `has` trap: forward `[[HasProperty]]` to the target (which
                // itself walks its chain, possibly through further proxies).
                return self.has_property_proxied(target, key);
            }
            // An own data/accessor property. `has_own` is hole-aware for arrays —
            // it reports `length` and every in-range **non-hole** index (a hole is
            // absent), so a bare `i < len` must NOT be used here or `[2,,3]` would
            // report index 1 (a hole) as present in `in` / `HasProperty` and in the
            // generic array-like iteration that probes presence with this.
            let here = self.realm.has_own(c, key)
                || self.realm.accessor(c, key).is_some()
                // A RegExp instance's `lastIndex` is always an own data property
                // (stored as a compact cell field, so not reported by `has_own`
                // until materialized).
                || (key == "lastIndex" && self.realm.regexp_flags(c).is_some());
            if here {
                return Ok(true);
            }
            cur = self.realm.object_proto(c);
        }
        Ok(false)
    }

    /// Whether `handle` is an Error object (has `[[ErrorData]]`): its prototype
    /// chain includes `Error.prototype`, or it is a class instance whose `extends`
    /// chain reaches a native `Error*` constructor.
    pub(crate) fn is_error_object(&mut self, handle: Handle) -> bool {
        // The `[[ErrorData]]` internal slot (see `ERROR_DATA`), NOT membership of
        // an error prototype chain: `Object.prototype.toString` reports
        // `[object Error]` only for objects that *have* the slot. Every
        // `NativeError.prototype` inherits from `%Error.prototype%` but is an
        // ordinary object without the slot, so it reports `[object Object]` — as
        // does any plain object given an error prototype.
        self.realm.has_own(handle, crate::nbexec::ERROR_DATA)
    }

    /// Whether `handle` has `name` as an own or inherited property (walks the
    /// prototype chain; includes accessors).
    /// `ToObject(v)` for the spec sites that require an Object argument and must
    /// reject `null`/`undefined` with a TypeError (e.g. the *Properties* argument
    /// of `Object.create`/`Object.defineProperties`). An object passes through; a
    /// primitive wrapper boxes; `null`/`undefined` throw using `site` in the
    /// message.
    /// The `Reflect.*` target requirement: `v` must be an Object (ECMA-262 — the
    /// first step of every `Reflect` operation is `if Type(target) is not Object,
    /// throw a TypeError`). A string/symbol/bigint primitive or an immediate
    /// (number/boolean/null/undefined) is rejected. Returns the target handle.
    pub(crate) fn reflect_object_target(
        &mut self,
        v: NanBox,
        op: &str,
    ) -> Result<Handle, ExecError> {
        if self.is_object_value(v)
            && let Some(raw) = v.as_handle()
        {
            return Ok(Handle::from_raw(raw));
        }
        Err(self.type_error(&alloc::format!("Reflect.{op} called on non-object")))
    }

    pub(crate) fn require_object_coercible_to_object(
        &mut self,
        v: NanBox,
        site: &str,
    ) -> Result<Handle, ExecError> {
        if matches!(v.unpack(), Unpacked::Null | Unpacked::Undefined) {
            return Err(self.type_error(&alloc::format!("{site} called on null or undefined")));
        }
        let obj = self.coerce_to_object(v);
        obj.as_handle().map(Handle::from_raw).ok_or_else(|| {
            self.type_error(&alloc::format!(
                "{site} could not coerce argument to an object"
            ))
        })
    }

    /// Applies the own *enumerable* property descriptors of `descs` onto `target`
    /// (`Object.defineProperties` / the second argument of `Object.create`). Each
    /// descriptor object is read and validated via `apply_descriptor`
    /// (ToPropertyDescriptor), so a malformed descriptor (e.g. both `value` and
    /// `get`) throws.
    pub(crate) fn apply_property_descriptors(
        &mut self,
        target: Handle,
        descs: Handle,
    ) -> Result<(), ExecError> {
        // A proxy Properties object drives `[[OwnPropertyKeys]]` + per-key
        // `[[GetOwnProperty]]` (getOwnPropertyDescriptor trap) then `[[Get]]` (get
        // trap) through its handler, in spec order — the physical key scan below
        // would see none of the proxy's virtual keys.
        // ObjectDefineProperties reads and validates *every* descriptor
        // (ToPropertyDescriptor) before defining any: a bad descriptor late in
        // the list leaves the target untouched.
        let mut pending: Vec<(alloc::string::String, Handle)> = Vec::new();
        if self.realm.proxy_at(descs).is_some() {
            let keys = self.own_property_keys_values(descs)?;
            for key in keys {
                let name = self.member_key(key);
                let desc = self.descriptor_of(descs, &name)?;
                if matches!(desc.unpack(), Unpacked::Undefined) {
                    continue;
                }
                let enumerable = desc
                    .as_handle()
                    .map(Handle::from_raw)
                    .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                    .is_some_and(|v| self.realm.truthy(v));
                if !enumerable {
                    continue;
                }
                let d_val = self.read_member(descs, &name)?;
                let nd = self.detached_property_descriptor(d_val)?;
                pending.push((name, nd));
            }
            return self.define_pending_descriptors(target, pending);
        }
        // OwnPropertyKeys(Properties) filtered to enumerable, in spec order. A
        // function/array/native keeps its named (accessor) properties in the aux
        // object, so fall back to `aux_named_keys` like `Object.keys`. An array's
        // own enumerable keys also include its integer indices.
        let mut keys: Vec<alloc::string::String> = Vec::new();
        // A String exotic Properties object (`Object.create(p, "abc")` /
        // `defineProperties(o, new String("abc"))`) exposes its code-unit indices as
        // own enumerable properties; each value is a one-char string, so
        // ToPropertyDescriptor rejects it — the point of these keys enumerating.
        if let Some(n) = self.string_index_count(descs) {
            for i in 0..n {
                keys.push(alloc::format!("{i}"));
            }
        }
        if let Some(indices) = self.realm.array_present_indices(descs)
            && !self.realm.is_vm_function(descs)
        {
            for i in indices {
                keys.push(alloc::format!("{i}"));
            }
        }
        if let Some(named) = self.realm.object_keys(descs) {
            keys.extend(named);
        } else {
            keys.extend(self.realm.aux_named_keys(descs));
        }
        // `[[OwnPropertyKeys]]` lists Symbols after Strings, and
        // ObjectDefineProperties keeps every *enumerable* one — so a symbol-keyed
        // descriptor (`Object.create(p, {[Symbol.toStringTag]: {value: "x"}})`)
        // installs a symbol property. Scanning only string keys silently dropped it.
        for k in self
            .realm
            .object_keys_with_symbols(descs)
            .into_iter()
            .chain(self.realm.aux_enumerable_symbol_keys(descs))
        {
            if k.starts_with("\u{0}sym:") && !keys.contains(&k) {
                keys.push(k);
            }
        }
        for key in keys {
            // Get(props, key) invokes a getter (the descriptor value may be
            // computed); the result must be an object (ToPropertyDescriptor).
            let d_val = self.read_member(descs, &key)?;
            let nd = self.detached_property_descriptor(d_val)?;
            pending.push((key, nd));
        }
        self.define_pending_descriptors(target, pending)
    }

    /// ToPropertyDescriptor(`d_val`) as a fresh, prototype-less plain object
    /// holding exactly the fields present (so re-reading it later runs no user
    /// code and sees nothing inherited). A non-object, or one mixing accessor
    /// and data fields, is a TypeError.
    fn detached_property_descriptor(&mut self, d_val: NanBox) -> Result<Handle, ExecError> {
        let Some(d) = d_val
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(d_val))
        else {
            return Err(self.type_error("Property description must be an object"));
        };
        let nd = self.normalize_property_descriptor(d)?;
        let accessor = self.realm.has_own(nd, "get") || self.realm.has_own(nd, "set");
        let data = self.realm.has_own(nd, "value") || self.realm.has_own(nd, "writable");
        if accessor && data {
            return Err(self.type_error(
                "Invalid property descriptor. Cannot both specify accessors and a value or writable attribute",
            ));
        }
        self.realm.set_object_proto(nd, None);
        Ok(nd)
    }

    /// The define phase of ObjectDefineProperties: DefinePropertyOrThrow for each
    /// already-validated descriptor, in order.
    fn define_pending_descriptors(
        &mut self,
        target: Handle,
        pending: Vec<(alloc::string::String, Handle)>,
    ) -> Result<(), ExecError> {
        for (key, nd) in pending {
            self.apply_descriptor(target, &key, nd, false)?;
        }
        Ok(())
    }

    /// Reads a named member, honoring class statics and accessor getters before
    /// ordinary property/length access.
    /// The global constructor a built-in heap value reports as its `.constructor`
    /// (so `[].constructor === Array`), resolved by the value's cell kind. Returns
    /// the actual global binding (identity-equal to `Array`, `Object`, …), or
    /// `None` for kinds without a distinct constructor.
    pub(crate) fn builtin_constructor_for(
        &mut self,
        handle: crate::heap::Handle,
    ) -> Option<NanBox> {
        let name = if self.realm.is_array(handle) {
            "Array"
        } else if self.realm.is_string_handle(handle) {
            "String"
        } else if self.realm.regexp_flags(handle).is_some() {
            "RegExp"
        } else if self.realm.is_bigint(handle) {
            "BigInt"
        } else if self.realm.symbol_at(handle).is_some() {
            "Symbol"
        } else if self.realm.date_at(handle).is_some() {
            "Date"
        } else if let Some(is_set) = self.realm.collection_is_set(handle) {
            // Distinguish weak collections so `wm.constructor === WeakMap` (not Map).
            match (self.realm.collection_is_weak(handle), is_set) {
                (true, true) => "WeakSet",
                (true, false) => "WeakMap",
                (false, true) => "Set",
                (false, false) => "Map",
            }
        } else if self.realm.is_promise(handle) {
            "Promise"
        } else if self.realm.is_object_cell(handle) {
            // A plain object reports `Object`. (Error objects are handled earlier in
            // `read_member`, before their prototype's generic `constructor`.)
            "Object"
        } else {
            return None;
        };
        self.current.get(name)
    }

    /// `O.[[OwnPropertyKeys]]()` as a list of key values (Strings then Symbols,
    /// each in insertion / integer-ascending order), routed through a proxy's
    /// `ownKeys` trap when present. Used by `Object.assign`'s CopyDataProperties.
    pub(crate) fn own_property_keys_values(
        &mut self,
        handle: crate::heap::Handle,
    ) -> Result<Vec<NanBox>, ExecError> {
        // A Deferred Module Namespace (`import defer`) evaluates its target on any
        // `[[OwnPropertyKeys]]` (Object.keys / getOwnProperty{Names,Symbols} /
        // Reflect.ownKeys).
        #[cfg(all(feature = "module", feature = "std"))]
        self.force_deferred_namespace(handle)?;
        // A proxy routes [[OwnPropertyKeys]] through its `ownKeys` trap; with no
        // trap it forwards to the target's [[OwnPropertyKeys]] (the proxy cell
        // itself has no physical keys).
        if let Some((target, _)) = self.realm.proxy_at(handle) {
            self.guard_revoked(handle, "ownKeys")?;
            if let Some(keys) = self.proxy_own_keys_raw(handle)? {
                return Ok(keys);
            }
            return self.own_property_keys_values(target);
        }
        let mut out = Vec::new();
        for k in self.realm.own_property_names(handle).unwrap_or_default() {
            out.push(self.key_to_value(&k));
        }
        // Symbol keys live directly on a genuine object cell (`object_all_keys`),
        // but a non-object exotic (typed array, array, function) stores its symbol
        // keys in the auxiliary object — so consult both (a cell has at most one of
        // the two, so no duplication) or symbols on a typed array would be dropped
        // from `[[OwnPropertyKeys]]`.
        let mut seen_syms: Vec<u64> = Vec::new();
        for k in self
            .realm
            .object_all_keys(handle)
            .into_iter()
            .chain(self.realm.aux_all_keys(handle))
        {
            if let Some(idstr) = k.strip_prefix("\u{0}sym:")
                && let Ok(id) = idstr.parse::<u64>()
                && !seen_syms.contains(&id)
                && let Some(sh) = self.realm.symbol_for_id(id)
            {
                seen_syms.push(id);
                out.push(NanBox::handle(sh.to_raw()));
            }
        }
        Ok(out)
    }

    /// CopyDataProperties(`target`, `source`, `excluded`) — the spec operation
    /// shared by object spread (`{...src}`) and object-rest patterns
    /// (`{...rest}` in a binding or assignment target). Copies every own
    /// **enumerable** property of `source` — String **and** Symbol keys, routed
    /// through the proxy `ownKeys`/`getOwnPropertyDescriptor`/`get` protocol when
    /// `source` is a proxy — whose key (in internal [`member_key`] form) is not
    /// in `excluded`, installing each as a plain data property on `target`. A
    /// getter / `get` trap fires exactly once per key and its throw propagates.
    pub(crate) fn copy_data_properties(
        &mut self,
        target: crate::heap::Handle,
        source: crate::heap::Handle,
        excluded: &[String],
    ) -> Result<(), ExecError> {
        // A plain source into an empty target: a wholesale copy.
        if self.realm.spread_plain(target, source, excluded) {
            return Ok(());
        }
        // A plain data-only object (not a module namespace, whose reads are
        // live bindings): no step below can run code, so copy its enumerable
        // own data properties straight from the slots.
        #[cfg(all(feature = "module", feature = "std"))]
        let namespace = self.module_namespaces.contains_key(&source.to_raw())
            || self.deferred_namespaces.contains_key(&source.to_raw());
        #[cfg(not(all(feature = "module", feature = "std")))]
        let namespace = false;
        if !namespace && let Some(entries) = self.realm.plain_data_entries(source) {
            for (name, v) in entries {
                if !excluded.contains(&name) {
                    self.realm.create_data_over_accessor(target, &name, v);
                }
            }
            return Ok(());
        }
        let keys = self.own_property_keys_values(source)?;
        // (A Symbol key is kept across the getters, which may delete its
        // property.)
        for &key in &keys {
            self.audit_hold(key);
        }
        for key in keys {
            let name = self.member_key(key);
            if excluded.contains(&name) {
                continue;
            }
            let desc = self.descriptor_of(source, &name)?;
            if matches!(desc.unpack(), Unpacked::Undefined) {
                continue;
            }
            let enumerable = desc
                .as_handle()
                .map(Handle::from_raw)
                .and_then(|dh| self.realm.get_property(dh, "enumerable"))
                .is_some_and(|v| self.realm.truthy(v));
            if !enumerable {
                continue;
            }
            let v = self.read_member(source, &name)?;
            self.realm.create_data_over_accessor(target, &name, v);
        }
        Ok(())
    }

    pub(crate) fn member_value(&self, handle: crate::heap::Handle, key: &str) -> NanBox {
        if let Some(v) = self.realm.get_property(handle, key) {
            return v;
        }
        if key == "length" {
            if let Some(len) = self.realm.array_length(handle) {
                return NanBox::number(len as f64);
            }
            // `String.length` counts UTF-16 code units (astral chars = 2, a lone
            // surrogate = 1). P3: borrow the leaf when possible so `.length` in a
            // loop does not flatten the rope into an owned `Vec` on every read.
            if let Some(units) = self.realm.string_utf16_len(handle) {
                return NanBox::number(units as f64);
            }
        }
        // `Map`/`Set` expose `size`.
        // `Map`/`Set` expose `.size`; the weak variants do not (no enumeration).
        if key == "size"
            && !self.realm.collection_is_weak(handle)
            && let Some(n) = self.realm.collection_size(handle)
        {
            return NanBox::number(n as f64);
        }
        NanBox::undefined()
    }

    /// Decides whether a data-property write may proceed. A write to a
    /// non-writable property (its own `writable: false`, or any property of a
    /// frozen object) is a `TypeError` in strict mode and silently ignored
    /// otherwise. Returns `true` when the caller should perform the write.
    /// Whether `handle[key] = …` is permitted (non-throwing): the property is not
    /// read-only/frozen, and either already own or the object is extensible. The shared
    /// predicate behind `allow_property_write` (which adds the strict-mode throw) and
    /// `Reflect.set` (which returns the boolean).
    /// If `h` is a String (a string primitive cell or a String wrapper object),
    /// returns its UTF-16 length — the count of own index properties ToObject(str)
    /// exposes (`"0".."length-1"`). `None` for any non-string.
    pub(crate) fn string_index_count(&self, h: crate::heap::Handle) -> Option<usize> {
        // A String wrapper object boxes its primitive under PRIM_WRAP.
        let sh = if let Some(prim) = self.realm.get_property(h, PRIM_WRAP) {
            prim.as_handle().map(Handle::from_raw)?
        } else {
            h
        };
        self.realm.string_utf16_len(sh)
    }

    /// `Set(O, key, value, true)` — a [[Set]] whose `Throw` is true regardless of
    /// the caller's strictness (used by `Object.assign`, whose CopyDataProperties
    /// step always throws on a failed write). `key_name` is the string form of the
    /// key (the `\0sym:` sentinel for a symbol) for the writability predicate;
    /// `key_box` is the value passed to the [[Set]] machinery.
    pub(crate) fn set_or_throw(
        &mut self,
        target: crate::heap::Handle,
        key_box: NanBox,
        key_name: &str,
        value: NanBox,
    ) -> Result<(), ExecError> {
        // A **proxy** performs its own `[[Set]]` (the `set` trap, or trapless
        // forwarding to the target with the proxy as receiver); the ordinary
        // data-write gate below inspects the proxy *cell* — which has no own keys
        // and reads as non-extensible — so it would wrongly reject every write
        // (e.g. `Object.assign(new Proxy({},{}), {x:1})`). Delegate straight to
        // `[[Set]]`, which enforces the real invariants.
        // A private element is the exception: PrivateSet never performs `[[Set]]`,
        // so a proxy is transparent to it and the element lives on the proxy
        // object itself, where the field initializer stamped it. Routing it
        // through the trapless forward would hand the write to the *target* — and
        // a frozen target then refuses it.
        if self.realm.proxy_at(target).is_some() && !crate::realm::is_private_key(key_name) {
            return self.assign_member_value(target, key_box, value);
        }
        // An own accessor takes precedence: its setter runs (and a frozen object's
        // accessor is still writable through the setter), so delegate without the
        // data-write gate. The `[[Set]]` path itself rejects a getter-only accessor.
        let has_own_accessor = self.realm.accessor(target, key_name).is_some();
        // A data write that OrdinarySet would reject (read-only / frozen property,
        // or a new property on a non-extensible target) is a TypeError here even in
        // sloppy mode. A property with a setter, or a writable slot, passes the
        // predicate and is delegated to the normal [[Set]] (which runs setters,
        // proxy traps, array-index and length handling).
        if !has_own_accessor && !self.can_write_property(target, key_name) {
            let add_to_non_extensible =
                !self.realm.has_own(target, key_name) && !self.realm.is_extensible(target);
            let m = if add_to_non_extensible {
                self.new_str(&alloc::format!(
                    "Cannot add property {}, object is not extensible",
                    crate::realm::key_display(key_name)
                ))
            } else {
                let what = self
                    .realm
                    .message_object_text(NanBox::handle(target.to_raw()));
                self.new_str(&alloc::format!(
                    "Cannot assign to read only property '{}' of object '{what}'",
                    crate::realm::key_display(key_name)
                ))
            };
            return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
        }
        // The rest of OrdinarySet's failures (an inherited read-only data
        // property, an inherited getter-only accessor) are reported by
        // `[[Set]]` as a strict-mode throw: `Throw` is true here whatever the
        // caller's strictness, so run it as strict.
        let was_strict = core::mem::replace(&mut self.strict, true);
        let r = self.assign_member_value(target, key_box, value);
        self.strict = was_strict;
        r
    }

    pub(crate) fn can_write_property(&self, handle: crate::heap::Handle, key: &str) -> bool {
        // A **private element** is not an ordinary property. It lives in
        // [[PrivateElements]], so extensibility and integrity levels do not gate
        // it: `Object.freeze(o)` must not stop `o.#x++` (PrivateSet has no
        // writability check at all). It is also deliberately invisible to the key
        // enumeration the tests below rely on, which is what made this wrong in a
        // second way — an object whose only content is a private field has an
        // empty *visible* own-key set, so once it is non-extensible it reads as
        // vacuously frozen, and the `is_frozen` arm then rejected the write as an
        // overwrite of a read-only property. Even `Object.preventExtensions` was
        // enough to trigger it.
        if crate::realm::is_private_key(key) {
            return true;
        }
        // A string's index properties (`"abc"[0]`, or `new String("abc")[0]`) are
        // non-writable own data properties, so a write to an in-range index fails.
        // (Only a canonical index: `"01"` or `"+1"` is an ordinary key.)
        if let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
            && self.string_index_count(handle).is_some_and(|n| i < n)
        {
            return false;
        }
        // A String exotic object's `length` is likewise a non-writable,
        // non-configurable own data property (`new String("hi").length = 700`
        // fails; `Reflect.set` reports `false`).
        if key == "length" && self.realm.string_object_len(handle).is_some() {
            return false;
        }
        // A typed array's `length` is an accessor on `%TypedArray%.prototype` with
        // no setter — an integer-indexed exotic object has no own `length` — so
        // `Set(ta, "length", v, true)` always fails (a strict assignment throws, a
        // sloppy one is dropped). The engine materializes a `length` slot on the
        // view for fast reads, which would otherwise read as a writable data
        // property.
        if key == "length" && self.realm.typed_kind(handle).is_some() {
            return false;
        }
        // A *frozen* array's indices are non-writable data properties, but they
        // live in the dense element store rather than the property table, so the
        // `get_property` probe below never sees them — `arr[0] = v` on
        // `Object.freeze([...])` would report the write as permitted (it is then
        // silently dropped downstream, so strict mode never threw).
        // Likewise an index at or past a non-writable array `length` cannot be
        // added (ArrayDefineOwnProperty), though the array is still extensible.
        if let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
            && self.realm.index_past_readonly_length(handle, i)
        {
            return false;
        }
        if let Ok(i) = key.parse::<usize>()
            && crate::realm::is_canonical_decimal(key)
            && self.realm.is_frozen(handle)
            && self.realm.array_length(handle).is_some_and(|n| i < n)
        {
            return false;
        }
        let add_to_non_extensible =
            !self.realm.has_own(handle, key) && !self.realm.is_extensible(handle);
        let readonly = self.realm.property_is_readonly(handle, key)
            || (self.realm.is_frozen(handle) && self.realm.get_property(handle, key).is_some());
        !readonly && !add_to_non_extensible
    }

    pub(crate) fn allow_property_write(
        &mut self,
        handle: crate::heap::Handle,
        key: &str,
    ) -> Result<bool, ExecError> {
        if !self.can_write_property(handle, key) {
            if self.strict {
                let add_to_non_extensible =
                    !self.realm.has_own(handle, key) && !self.realm.is_extensible(handle);
                let m = if add_to_non_extensible {
                    self.new_str(&alloc::format!(
                        "Cannot add property {}, object is not extensible",
                        crate::realm::key_display(key)
                    ))
                } else {
                    let what = self
                        .realm
                        .message_object_text(NanBox::handle(handle.to_raw()));
                    self.new_str(&alloc::format!(
                        "Cannot assign to read only property '{}' of object '{what}'",
                        crate::realm::key_display(key)
                    ))
                };
                return Err(ExecError::Throw(self.make_error(N_TYPE_ERROR, Some(m))));
            }
            return Ok(false); // sloppy mode: the write is silently dropped
        }
        Ok(true)
    }
}

/// `key` as an array index if it is the canonical decimal form of one (no sign,
/// no leading zero), else `None`.
fn canonical_index(key: &str) -> Option<usize> {
    let b = key.as_bytes();
    if b.is_empty() || b.len() > 10 || (b.len() > 1 && b[0] == b'0') {
        return None;
    }
    if !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let i: u64 = key.parse().ok()?;
    (i < u64::from(u32::MAX)).then_some(i as usize)
}
