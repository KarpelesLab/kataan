use super::native_entry::RxMethod;
use super::*;

#[cfg(feature = "regex")]
mod groups;
#[cfg(feature = "regex")]
mod lean;
#[cfg(all(test, feature = "regex"))]
mod sec_tests;
#[cfg(feature = "regex")]
pub(crate) use lean::{
    NEED_EXEC, NEED_MATCH, NEED_REPLACE, NEED_SEARCH, NEED_SPLIT, RegexpProtoProof,
};

impl Interp {
    /// Builds a match-result array from a `Captures` whose spans are **code-unit**
    /// indices into the pre-collected `&[u16]` subject (the native regex model).
    /// Element `i` is capture group `i` (group 0 = whole match), sliced from the
    /// unit buffer and re-encoded to WTF-8 so astral characters and lone
    /// surrogates survive. The result is a real Array (so `Array.isArray`,
    /// `JSON.stringify`, `.length`, and array methods all behave), with `index` /
    /// `input` / `groups` as enumerable own properties. `.index` is a code-unit
    /// index; the `input` argument carries the original subject string.
    /// Builds the match-result Array, optionally attaching an `indices` property
    /// (the ES2022 `d`-flag `MakeIndicesArray`) when `has_indices` is true:
    /// `indices[i]` is `[start, end]` (code-unit offsets) of capture group `i`, or
    /// `undefined` if it did not participate, and `indices.groups` maps each named
    /// group to its `[start, end]` pair (a null-prototype object, or `undefined`
    /// when there are no named groups).
    #[cfg(feature = "regex")]
    pub(crate) fn regex_match_object_u16_indices(
        &mut self,
        units: &[u16],
        input: NanBox,
        caps: &crate::regex::Captures,
        re: &alloc::rc::Rc<crate::regex::Regex>,
        has_indices: bool,
    ) -> NanBox {
        let elems: Vec<NanBox> = caps
            .groups
            .iter()
            .map(|g| match g {
                Some((s, e)) => self.units_str(units, *s, *e),
                None => NanBox::undefined(),
            })
            .collect();
        let index = caps.groups.first().and_then(|g| *g).map_or(0, |(s, _)| s);
        let groups = self.named_groups_object(re, &elems, |i| {
            caps.groups.get(i).is_some_and(Option::is_some)
        });
        // Every result array gains the same keys in the same order (`index`,
        // `input`, `groups`, then under `d` `indices`, whose own array has
        // `groups`), so after the first one each is built with its layout in
        // one step.
        let obj = if has_indices {
            // `indices[i]` = `[start, end]` per group (undefined when absent).
            let idx_elems: Vec<NanBox> = caps
                .groups
                .iter()
                .map(|g| match *g {
                    Some((s, e)) => NanBox::handle(
                        self.realm
                            .new_array_from_slice(&[
                                NanBox::number(s as f64),
                                NanBox::number(e as f64),
                            ])
                            .to_raw(),
                    ),
                    None => NanBox::undefined(),
                })
                .collect();
            let idx_groups = self.named_groups_object(re, &idx_elems, |i| {
                caps.groups.get(i).is_some_and(Option::is_some)
            });
            let indices = self.realm.new_array_with_named(
                idx_elems,
                &["groups"],
                &[idx_groups],
                &mut self.indices_array_shape,
            );
            self.realm.new_array_with_named(
                elems,
                &["index", "input", "groups", "indices"],
                &[
                    NanBox::number(index as f64),
                    input,
                    groups,
                    NanBox::handle(indices.to_raw()),
                ],
                &mut self.match_array_shape_d,
            )
        } else {
            self.realm.new_array_with_named(
                elems,
                &["index", "input", "groups"],
                &[NanBox::number(index as f64), input, groups],
                &mut self.match_array_shape,
            )
        };
        NanBox::handle(obj.to_raw())
    }

    /// The string of code units `units[st..en]` (clamped to the subject).
    pub(crate) fn units_str(&mut self, units: &[u16], st: usize, en: usize) -> NanBox {
        let st = st.min(units.len());
        let en = en.min(units.len()).max(st);
        NanBox::handle(self.realm.new_string_units(&units[st..en]).to_raw())
    }

    /// Appends `ToString(v)`'s WTF-8 bytes to `out` (joining a surrogate pair
    /// split across the boundary): a string's own bytes, borrowed, else the
    /// full `ToString`.
    pub(crate) fn append_to_string_bytes(
        &mut self,
        out: &mut Vec<u8>,
        v: NanBox,
    ) -> Result<(), ExecError> {
        if let Some(bytes) = v
            .as_handle()
            .and_then(|raw| self.realm.string_leaf_bytes(Handle::from_raw(raw)))
        {
            crate::wtf8::append(out, bytes);
            return Ok(());
        }
        let bytes = self.coerce_to_string_bytes(v)?;
        crate::wtf8::append(out, &bytes);
        Ok(())
    }

    /// The match result's `groups`: `undefined` without named groups, else a
    /// null-prototype object mapping each name to its capture.
    #[cfg(feature = "regex")]
    pub(crate) fn regex_groups_object(
        &mut self,
        units: &[u16],
        caps: &crate::regex::Captures,
        re: &alloc::rc::Rc<crate::regex::Regex>,
    ) -> NanBox {
        if re.group_names().is_empty() {
            return NanBox::undefined();
        }
        // Named-group container is a null-prototype object (per spec); see
        // `named_groups_object` for duplicate names.
        let vals: Vec<NanBox> = caps
            .groups
            .iter()
            .map(|g| match *g {
                Some((s, e)) => self.units_str(units, s, e),
                None => NanBox::undefined(),
            })
            .collect();
        self.named_groups_object(re, &vals, |i| {
            caps.groups.get(i).is_some_and(Option::is_some)
        })
    }

    /// `IsRegExp(argument)` (ECMA-262 22.2.7.2), spec-faithful: for an object, read
    /// `argument[@@match]` via `[[Get]]` (invoking an accessor getter, propagating a
    /// throw); if not `undefined`, return `ToBoolean` of it; otherwise return whether
    /// it has a `[[RegExpMatcher]]` (is a RegExp instance). A non-object is never a
    /// RegExp.
    pub(crate) fn try_is_regexp(&mut self, v: NanBox) -> Result<bool, ExecError> {
        if !self.is_object_value(v) {
            return Ok(false);
        }
        let h = v.as_handle().map(Handle::from_raw).unwrap();
        let m = self.regexp_symbol_get(h, "match")?;
        if !matches!(m.unpack(), Unpacked::Undefined) {
            return Ok(self.realm.truthy(m));
        }
        Ok(self.realm.regexp_flags(h).is_some())
    }

    /// Builds `RegExp.prototype` as a real object: first-class `exec`/`test`/
    /// `compile`/`toString` methods, the `@@match`/`@@matchAll`/`@@replace`/
    /// `@@search`/`@@split` symbol methods, the `source`/`flags`/flag-getter
    /// accessor properties, and a `constructor` back-link. RegExp instances created
    /// by [`new_regexp_instance`](Self::new_regexp_instance) inherit it, so
    /// `re.exec`, `RegExp.prototype.test.call(re, s)`, the property descriptors,
    /// and `instanceof` all behave per spec.
    pub(crate) fn setup_regexp_prototype(&mut self) {
        let Some(ctor) = self
            .current
            .get("RegExp")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        let obj_proto = self.object_prototype();
        let proto = self.realm.new_object_with_proto(obj_proto);
        // Mark the prototype so its accessor getters recognise the sentinel
        // receiver (source → "(?:)", flags → "", flag getters → undefined).
        self.realm
            .set_hidden_property(proto, REGEXP_PROTO_BRAND, NanBox::boolean(true));
        // `RegExp.prototype.constructor === RegExp` (non-enumerable), its first
        // own key.
        self.realm
            .set_hidden_property(proto, "constructor", NanBox::handle(ctor.to_raw()));
        // First-class data-property methods.
        for &name in REGEXP_PROTO_METHODS {
            let name_h = self.realm.new_string(name);
            let f = self.realm.new_bound_native(N_REGEXP_PROTO_FN, name_h);
            let arity = match name {
                // `compile(pattern, flags)` has `length` 2 (Annex B.2.5.1).
                "compile" => 2,
                "exec" | "test" => 1,
                _ => 0,
            };
            self.install_fn_name_length(f, name, arity);
            self.realm
                .set_property(proto, name, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(proto, name);
        }
        // Well-known-symbol methods (`@@match`, …).
        for &(sym_name, _) in REGEXP_SYMBOL_METHODS {
            let label = alloc::format!("[Symbol.{sym_name}]");
            let target = self.realm.new_string(sym_name);
            let f = self.realm.new_bound_native(N_REGEXP_PROTO_FN, target);
            // `@@replace`/`@@split` have length 2; the rest length 1.
            let arity = if sym_name == "replace" || sym_name == "split" {
                2
            } else {
                1
            };
            self.install_fn_name_length(f, &label, arity);
            let sym = self.well_known_symbol(sym_name);
            let key = self.member_key(sym);
            self.realm
                .set_property(proto, &key, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(proto, &key);
        }
        // Accessor getters (`get source`, `get flags`, the flag getters).
        for &name in REGEXP_ACCESSORS {
            let label = alloc::format!("get {name}");
            let target = self.realm.new_string(name);
            let getter = self.realm.new_bound_native(N_REGEXP_ACCESSOR, target);
            self.install_fn_name_length(getter, &label, 0);
            self.realm.define_accessor(
                proto,
                name,
                NanBox::handle(getter.to_raw()),
                NanBox::undefined(),
            );
            self.realm.mark_hidden(proto, name);
        }
        // Link the constructor's `prototype` (non-enumerable, non-writable,
        // non-configurable — a built-in constructor's `prototype`).
        self.realm
            .set_property(ctor, "prototype", NanBox::handle(proto.to_raw()));
        self.realm.mark_hidden(ctor, "prototype");
        self.realm.set_readonly_property(ctor, "prototype");
        self.realm.set_non_configurable_property(ctor, "prototype");
        // Record it so instances and species lookups can find it cheaply.
        self.regexp_proto = Some(proto);
        self.regexp_ctor = Some(ctor);
        // `RegExp[Symbol.species]` — a getter returning `this`.
        let species_getter = self.realm.new_bound_native(N_REGEXP_SPECIES, ctor);
        self.install_fn_name_length(species_getter, "get [Symbol.species]", 0);
        let species_sym = self.well_known_symbol("species");
        let species_key = self.member_key(species_sym);
        self.realm.define_accessor(
            ctor,
            &species_key,
            NanBox::handle(species_getter.to_raw()),
            NanBox::undefined(),
        );
        self.realm.mark_hidden(ctor, &species_key);
        self.setup_regexp_legacy_accessors(ctor);
    }

    /// Installs the Annex B.2.5 RegExp legacy static accessors on the constructor.
    /// Each is a getter (and, for `input`/`$_`, a setter) that brand-checks
    /// `this === RegExp` and reads/writes the realm's legacy match record. The
    /// getter's bound-native target string selects which field it exposes; the
    /// alias keys (`$_`, `$&`, …) share the same getter as their long names.
    fn setup_regexp_legacy_accessors(&mut self, ctor: Handle) {
        // (key, getter-field-selector, has-setter)
        const ENTRIES: &[(&str, &str, bool)] = &[
            ("input", "input", true),
            ("$_", "input", true),
            ("lastMatch", "lastMatch", false),
            ("$&", "lastMatch", false),
            ("lastParen", "lastParen", false),
            ("$+", "lastParen", false),
            ("leftContext", "leftContext", false),
            ("$`", "leftContext", false),
            ("rightContext", "rightContext", false),
            ("$'", "rightContext", false),
            ("$1", "$1", false),
            ("$2", "$2", false),
            ("$3", "$3", false),
            ("$4", "$4", false),
            ("$5", "$5", false),
            ("$6", "$6", false),
            ("$7", "$7", false),
            ("$8", "$8", false),
            ("$9", "$9", false),
        ];
        for &(key, selector, has_setter) in ENTRIES {
            let sel = self.realm.new_string(selector);
            let getter = self.realm.new_bound_native(N_REGEXP_LEGACY_GET, sel);
            self.install_fn_name_length(getter, &alloc::format!("get {key}"), 0);
            let setter = if has_setter {
                let s = self.realm.new_native(N_REGEXP_LEGACY_SET);
                self.install_fn_name_length(s, &alloc::format!("set {key}"), 1);
                NanBox::handle(s.to_raw())
            } else {
                NanBox::undefined()
            };
            self.realm
                .define_accessor(ctor, key, NanBox::handle(getter.to_raw()), setter);
            self.realm.mark_hidden(ctor, key);
        }
    }

    /// The **running realm's** `%RegExp%` constructor, used to brand-check the
    /// Annex B.2.5 legacy static accessors.
    ///
    /// Resolved from `global_scope` — which `enter_realm` swaps — rather than from
    /// the `regexp_ctor` field, which is a single slot that realm setup overwrites:
    /// creating a second realm left the brand check comparing against whichever
    /// realm was built last, so a cross-realm receiver silently passed a check
    /// whose entire purpose is to reject it. The global *scope* is used rather than
    /// the scope chain so a local named `RegExp` cannot stand in for the intrinsic.
    ///
    /// `regexp_ctor` remains as the fallback for the pre-realm setup window, where
    /// the binding is not published yet.
    pub(crate) fn regexp_constructor_handle(&mut self) -> Result<Handle, ExecError> {
        self.global_scope
            .get("RegExp")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .or(self.regexp_ctor)
            .ok_or_else(|| self.type_error("RegExp constructor is not available"))
    }

    /// `SpeciesConstructor(rx, %RegExp%)` (ECMA-262 7.3.22): `Get(rx,
    /// "constructor")`; `undefined` → the default; a non-object constructor is a
    /// TypeError; `Get(C, @@species)`; `undefined`/`null` → the default; an
    /// `IsConstructor` species is returned, otherwise a TypeError. The result is
    /// the constructor to `Construct` the splitter/matcher with.
    fn regex_species_constructor(&mut self, rx: Handle) -> Result<NanBox, ExecError> {
        let default = NanBox::handle(self.regexp_constructor_handle()?.to_raw());
        let c = self.read_member(rx, "constructor")?;
        if matches!(c.unpack(), Unpacked::Undefined) {
            return Ok(default);
        }
        // A non-object `constructor` (a primitive string/symbol/bigint is heap
        // boxed but is *not* an object) is a TypeError.
        if !self.is_object_value(c) {
            return Err(self.type_error("RegExp species constructor is not an object"));
        }
        let ch = c.as_handle().map(Handle::from_raw).unwrap();
        let species_sym = self.well_known_symbol("species");
        let species_key = self.member_key(species_sym);
        let s = self.read_member(ch, &species_key)?;
        if matches!(s.unpack(), Unpacked::Undefined | Unpacked::Null) {
            return Ok(default);
        }
        if self.is_constructor_value(s) {
            Ok(s)
        } else {
            Err(self.type_error("RegExp species is not a constructor"))
        }
    }

    /// Allocates a RegExp instance and links its `[[Prototype]]` to
    /// `RegExp.prototype`. `lastIndex` starts at 0.
    pub(crate) fn new_regexp_instance(&mut self, source: &[u8], flags: &str) -> Handle {
        let h = self.realm.new_regexp(source, flags);
        // The *running* realm's `%RegExp.prototype%`: a literal (or `new RegExp`)
        // evaluated inside a `$262.createRealm()` realm must inherit from that
        // realm's prototype, so its `.constructor` is that realm's `RegExp` and the
        // cross-realm identity checks (`RegExp(foreignRe) !== foreignRe`) hold.
        // `self.regexp_proto` remains the fallback for the bootstrap window before
        // `main_regexp_proto` is recorded.
        if let Some(proto) = self.current_regexp_proto().or(self.regexp_proto) {
            self.realm.link_regexp_proto(h, proto);
            self.realm.note_regexp_literal(proto);
        }
        h
    }

    /// Writes a RegExp's `lastIndex` (the `re.lastIndex = v` assignment path),
    /// honoring a non-writable descriptor installed via `defineProperty`. The
    /// engine stores `lastIndex` as a non-negative `usize` in the cell; when an
    /// aux `lastIndex` data property exists (a user descriptor), the spec value is
    /// also mirrored there so a later read sees it. A non-writable target throws a
    /// TypeError in strict mode and is silently dropped in sloppy mode.
    pub(crate) fn regex_write_last_index(
        &mut self,
        handle: Handle,
        new: NanBox,
    ) -> Result<(), ExecError> {
        // A user `Object.defineProperty(re, "lastIndex", { writable: false })`
        // lands in the aux object; honor its writability.
        if self.realm.regex_aux_last_index_defined(handle)
            && (self.realm.property_is_readonly(handle, "lastIndex")
                || self.realm.is_frozen(handle))
        {
            if self.strict {
                return Err(self.type_error("Cannot assign to read only property 'lastIndex'"));
            }
            return Ok(());
        }
        let n = self.realm.to_number(new);
        // `lastIndex` is an ordinary data property that can hold *any* value (it is
        // only `ToLength`'d when `exec` runs). A canonical non-negative integer is
        // stored compactly in the cell's `usize` field; any other value (an object
        // with a `valueOf`, a non-integer, a negative, `NaN`, a string, …) is
        // preserved verbatim in an aux data slot so a later `Get` returns it
        // unchanged (and its `valueOf` runs at `exec` time, not assignment time).
        // `-0` is *not* canonical: the compact `usize` field cannot carry its sign,
        // and a non-global `exec` must leave `re.lastIndex` exactly as written.
        let is_canonical = new.as_number().is_some_and(|v| {
            v.is_finite()
                && v >= 0.0
                && v.is_sign_positive()
                && v == (v as u64 as f64)
                && v <= u32::MAX as f64
        });
        if is_canonical {
            // Drop any stale aux mirror so the compact cell field is authoritative.
            if self.realm.regex_aux_last_index_defined(handle) {
                self.realm.set_property(handle, "lastIndex", new);
            }
            self.realm.set_regex_last_index(handle, n as usize);
        } else {
            // Materialize (or update) the aux slot to hold the exact value. It is
            // the *same* own property as the synthesized one, so it keeps
            // `{ enumerable: false, configurable: false }`.
            self.realm.set_property(handle, "lastIndex", new);
            self.realm.mark_hidden(handle, "lastIndex");
            self.realm
                .set_non_configurable_property(handle, "lastIndex");
            self.realm.set_regex_last_index(
                handle,
                if n.is_finite() && n >= 0.0 {
                    n as usize
                } else {
                    0
                },
            );
        }
        Ok(())
    }

    /// `ToString(value)` for a regex subject, returned as both the lossy `String`
    /// (used for `.input` and new-string construction in the common
    /// surrogate-free case) and the **lossless** UTF-16 code units (so a
    /// surrogate-bearing subject indexes/slices correctly). Runs a user `toString`/
    /// `@@toPrimitive` exactly once.
    /// The subject of a `RegExpBuiltinExec`: the (lossless) string value to expose
    /// as the result's `.input`, plus its UTF-16 code units.
    ///
    /// When `value` is already a string cell it *is* the input — no re-allocation
    /// — and its units are served from (or installed into) the two-entry
    /// [`Interp::subject_units_cache`] (most recent first: a `/g` scan of a
    /// long text that runs other regexps over each match between its
    /// `exec`s keeps the text's units). The raw handle encodes the heap slot's
    /// generation, so a reused slot can never hit a stale entry, and string cells
    /// are immutable, so a hit is always still accurate. A non-string `value` is
    /// `ToString`ed and not cached (each coercion may observe a different result).
    fn subject_units_cached(
        &mut self,
        value: NanBox,
    ) -> Result<(NanBox, alloc::rc::Rc<Vec<u16>>), ExecError> {
        if let Some(raw) = value.as_handle()
            && self.realm.is_string_handle(Handle::from_raw(raw))
        {
            if let Some((cached_raw, units)) = &self.subject_units_cache[0]
                && *cached_raw == raw
            {
                return Ok((value, units.clone()));
            }
            if let Some((cached_raw, _)) = &self.subject_units_cache[1]
                && *cached_raw == raw
            {
                self.subject_units_cache.swap(0, 1);
                let units = self.subject_units_cache[0].as_ref().map(|(_, u)| u.clone());
                if let Some(units) = units {
                    return Ok((value, units));
                }
            }
            let h = Handle::from_raw(raw);
            self.realm.flatten_string(h);
            // The older subject's buffer, when nothing else holds it, is
            // refilled in place rather than freed and reallocated: a `test` or
            // `exec` over many short strings would otherwise pay both per call.
            let mut units = match self.subject_units_cache[1].take() {
                Some((_, rc)) => alloc::rc::Rc::try_unwrap(rc).unwrap_or_default(),
                None => Vec::new(),
            };
            units.clear();
            // Don't keep a long subject's allocation alive for short ones.
            if units.capacity() > 4096 {
                units = Vec::new();
            }
            match self.realm.string_leaf_bytes(h) {
                Some(bytes) => utf16_units_into(bytes, &mut units),
                None => {
                    let bytes = self.coerce_to_string_bytes(value)?;
                    utf16_units_into(&bytes, &mut units);
                }
            }
            let units = alloc::rc::Rc::new(units);
            self.subject_units_cache[1] = self.subject_units_cache[0].take();
            self.subject_units_cache[0] = Some((raw, units.clone()));
            return Ok((value, units));
        }
        let bytes = self.coerce_to_string_bytes(value)?;
        let units = alloc::rc::Rc::new(crate::wtf8::utf16_units(&bytes).collect::<Vec<u16>>());
        Ok((self.new_str_bytes(bytes), units))
    }

    fn subject_units(&mut self, value: NanBox) -> Result<(String, Vec<u16>), ExecError> {
        let bytes = self.coerce_to_string_bytes(value)?;
        let units: Vec<u16> = crate::wtf8::utf16_units(&bytes).collect();
        let lossy = crate::wtf8::to_string_lossy(&bytes);
        Ok((lossy, units))
    }

    /// The receiver of a `RegExp.prototype` accessor / method: `Some(handle)` for
    /// an actual RegExp instance, else `None`.
    fn this_regexp(&self, this: NanBox) -> Option<Handle> {
        let h = this.as_handle().map(Handle::from_raw)?;
        self.realm.regexp_flags(h).map(|_| h)
    }

    /// The *currently-running* realm's `%RegExp.prototype%` sentinel — the main
    /// realm's when no cross-realm function is executing (`cur_realm` is `None`),
    /// otherwise that created realm's own. This is the object against which the
    /// `get RegExp.prototype.source`/flag-getter `SameValue(R, %RegExpPrototype%)`
    /// special-case must compare, so a *foreign*-realm prototype is rejected (a
    /// `TypeError`) rather than mistaken for the sentinel.
    fn current_regexp_proto(&self) -> Option<Handle> {
        match self.cur_realm {
            Some(idx) if idx < self.created_realms.len() => self.created_realms[idx].regexp_proto,
            _ => self.main_regexp_proto,
        }
    }

    /// The *currently-running* realm's intrinsic `%RegExp%`, as
    /// [`current_regexp_proto`](Self::current_regexp_proto) its prototype.
    #[cfg_attr(not(feature = "regex"), allow(dead_code))]
    pub(crate) fn current_regexp_ctor(&self) -> Option<Handle> {
        match self.cur_realm {
            Some(idx) => self.created_realms.get(idx).and_then(|r| r.regexp_ctor),
            None => self.regexp_ctor,
        }
    }

    /// Whether `this` is *the currently-running realm's* `RegExp.prototype`
    /// sentinel object (a realm-aware `SameValue`), not merely *some* realm's — a
    /// cross-realm `%RegExp.prototype%` is deliberately **not** treated as the
    /// sentinel, so the flag/source getters throw a `TypeError` on it.
    fn is_regexp_proto(&self, this: NanBox) -> bool {
        let Some(h) = this.as_handle() else {
            return false;
        };
        self.current_regexp_proto().is_some_and(|p| p.to_raw() == h)
    }

    /// Dispatch for a first-class `RegExp.prototype.<method>` (id
    /// [`N_REGEXP_PROTO_FN`]), by the method its cell's entry code names
    /// (`native_entry::RxMethod`): `exec`/`test`/`compile`/`toString`, or a
    /// well-known symbol method (`match`/`matchAll`/`replace`/`search`/
    /// `split`); `None` (no such entry) returns `undefined`. `this_val` is
    /// the call's `this`. `exec_proved`: the caller has just proved
    /// `this_val` a RegExp owning nothing but its `lastIndex` slot whose
    /// `Get(R, "exec")` reads the running realm's intrinsic `exec`
    /// (`VmHost::call_regexp_method`), which `test` need not prove again.
    pub(crate) fn regexp_proto_dispatch(
        &mut self,
        method: Option<RxMethod>,
        this_val: NanBox,
        args: &[NanBox],
        exec_proved: bool,
    ) -> Result<NanBox, ExecError> {
        let arg = |i: usize| args.get(i).copied().unwrap_or(NanBox::undefined());
        let Some(method) = method else {
            return Ok(NanBox::undefined());
        };
        match method {
            RxMethod::Exec => {
                let Some(h) = self.this_regexp(this_val) else {
                    return Err(
                        self.type_error("RegExp.prototype.exec called on a non-RegExp object")
                    );
                };
                #[cfg(feature = "regex")]
                {
                    // `exec` is `RegExpBuiltinExec` whatever the prototype
                    // holds: one step when the subject is a string.
                    if let Some(v) = self.regexp_exec_lean(h, arg(0), true) {
                        return Ok(v);
                    }
                    self.regexp_builtin_exec(h, arg(0))
                }
                #[cfg(not(feature = "regex"))]
                {
                    let _ = h;
                    Err(ExecError::Unsupported("RegExp needs the regex feature"))
                }
            }
            RxMethod::Test => {
                if this_val.as_handle().map(Handle::from_raw).is_none() {
                    return Err(self.type_error("RegExp.prototype.test called on a non-object"));
                }
                // `ToString(S)` must be **lossless**: a lone surrogate in the
                // subject has to survive to the matcher (it is a valid code unit and
                // e.g. `\p{gc=Surrogate}` must match it). `coerce_to_string` yields a
                // UTF-8 `String`, which replaces lone surrogates with U+FFFD, so use
                // the WTF-8 byte path (as `exec` already does) instead.
                //
                // A subject that is *already* a string is passed through as-is.
                // `ToString` is the identity on it, and re-wrapping its bytes in a
                // fresh cell handed `subject_units_cached` a new handle every call —
                // so its memo missed every time and `re.test(s)` in a loop
                // re-transcoded the whole subject on each iteration.
                // A pristine RegExp: `RegExpExec` reads the intrinsic `exec`,
                // so `test` is `RegExpBuiltinExec` without its result array.
                #[cfg(feature = "regex")]
                if let Some(h) = this_val.as_handle().map(Handle::from_raw)
                    && (exec_proved
                        || (self.realm.regexp_flags(h).is_some()
                            && self.regexp_pristine(h, NEED_EXEC)))
                    && let Some(v) = self.regexp_exec_lean(h, arg(0), false)
                {
                    return Ok(v);
                }
                let str_v = match arg(0).as_handle().map(Handle::from_raw) {
                    Some(h) if self.realm.is_string_handle(h) => arg(0),
                    _ => {
                        let bytes = self.coerce_to_string_bytes(arg(0))?;
                        self.new_str_bytes(bytes)
                    }
                };
                let r = self.regexp_exec_outcome(this_val, str_v)?;
                Ok(NanBox::boolean(!matches!(r, ExecOutcome::Null)))
            }
            RxMethod::Compile => self.regexp_compile(this_val, arg(0), arg(1)),
            RxMethod::ToString => {
                // Step 1 is `If R is not an Object, throw a TypeError`. A string or
                // symbol primitive is also a heap handle in this engine, so
                // `as_handle` alone would let `RegExp.prototype.toString.call("")`
                // through — ask whether the value is an *object*.
                let Some(h) = this_val
                    .as_handle()
                    .map(Handle::from_raw)
                    .filter(|_| self.is_object_value(this_val))
                else {
                    return Err(self.type_error("RegExp.prototype.toString called on a non-object"));
                };
                // `"/" + source + "/" + flags`, reading both via Get (so a
                // subclass overriding `source`/`flags` is honored).
                // The source is concatenated as WTF-8 so a lone surrogate in it
                // reaches the result string intact.
                let src = self.read_member(h, "source")?;
                let src_b = self.coerce_to_string_bytes(src)?;
                let fl = self.read_member(h, "flags")?;
                let fl_s = self.coerce_to_string(fl)?;
                let mut out = alloc::vec![b'/'];
                out.extend_from_slice(&src_b);
                out.push(b'/');
                out.extend_from_slice(fl_s.as_bytes());
                Ok(self.new_str_bytes(out))
            }
            RxMethod::Match => self.regexp_symbol_match(this_val, arg(0)),
            RxMethod::MatchAll => self.regexp_symbol_match_all(this_val, arg(0)),
            RxMethod::Replace => self.regexp_symbol_replace(this_val, arg(0), arg(1)),
            RxMethod::Search => self.regexp_symbol_search(this_val, arg(0)),
            RxMethod::Split => self.regexp_symbol_split(this_val, arg(0), arg(1)),
        }
    }

    /// Dispatch for a `get RegExp.prototype.<accessor>` getter (id
    /// [`N_REGEXP_ACCESSOR`]).
    pub(crate) fn regexp_accessor_dispatch(
        &mut self,
        name: &str,
        this_val: NanBox,
    ) -> Result<NanBox, ExecError> {
        // `flags` is generic: it reads each flag getter off `this` (Get), so it
        // works on any object (incl. the prototype sentinel), not just a RegExp.
        if name == "flags" {
            if !self.is_object_value(this_val) {
                return Err(self.type_error("RegExp.prototype.flags getter called on a non-object"));
            }
            return self.regexp_flags_string(this_val);
        }
        // The `RegExp.prototype` sentinel: `source` → "(?:)", each flag getter →
        // undefined.
        if self.is_regexp_proto(this_val) && self.this_regexp(this_val).is_none() {
            return Ok(match name {
                "source" => self.new_str("(?:)"),
                _ => NanBox::undefined(),
            });
        }
        let Some(h) = self.this_regexp(this_val) else {
            return Err(self.type_error(&alloc::format!(
                "RegExp.prototype.{name} getter called on a non-RegExp object"
            )));
        };
        let flags = String::from(self.realm.regexp_flags(h).unwrap_or_default());
        Ok(match name {
            "source" => {
                // Served from the exact WTF-8 bytes so a lone surrogate written
                // into the program text (`eval("/\uD800/")`) comes back intact.
                let source = self.realm.regexp_source_bytes(h).unwrap_or_default();
                if source.is_empty() {
                    self.new_str("(?:)")
                } else {
                    let escaped = escape_regexp_source(&source);
                    self.new_str_bytes(escaped)
                }
            }
            "global" => NanBox::boolean(flags.contains('g')),
            "ignoreCase" => NanBox::boolean(flags.contains('i')),
            "multiline" => NanBox::boolean(flags.contains('m')),
            "dotAll" => NanBox::boolean(flags.contains('s')),
            "sticky" => NanBox::boolean(flags.contains('y')),
            "unicode" => NanBox::boolean(flags.contains('u')),
            "unicodeSets" => NanBox::boolean(flags.contains('v')),
            "hasIndices" => NanBox::boolean(flags.contains('d')),
            _ => NanBox::undefined(),
        })
    }

    /// `get RegExp.prototype.flags`: the ordered concatenation of the flag letters
    /// for which the matching flag getter on `this` is truthy (`hasIndices` `d`,
    /// `global` `g`, `ignoreCase` `i`, `multiline` `m`, `dotAll` `s`, `unicode`
    /// `u`, `unicodeSets` `v`, `sticky` `y`). Reads each via Get, so a subclass
    /// overriding a flag getter is honored.
    fn regexp_flags_string(&mut self, this_val: NanBox) -> Result<NanBox, ExecError> {
        let h = this_val.as_handle().map(Handle::from_raw).unwrap();
        let mut out = String::new();
        for (getter, letter) in [
            ("hasIndices", 'd'),
            ("global", 'g'),
            ("ignoreCase", 'i'),
            ("multiline", 'm'),
            ("dotAll", 's'),
            ("unicode", 'u'),
            ("unicodeSets", 'v'),
            ("sticky", 'y'),
        ] {
            let v = self.read_member(h, getter)?;
            if self.realm.truthy(v) {
                out.push(letter);
            }
        }
        Ok(self.new_str(&out))
    }

    /// `ToString(Get(R, "flags"))`. For a RegExp with no own properties whose
    /// `[[Prototype]]` is this realm's `%RegExp.prototype%` with the intrinsic
    /// `flags` getter and flag getters all still in place, every `Get` the
    /// getter would make lands on an intrinsic that only reads the cell's
    /// flags, so the answer is those flags in canonical order, with nothing
    /// observable skipped.
    fn regexp_read_flags(&mut self, h: Handle) -> Result<String, ExecError> {
        if let Some(f) = self.regexp_flags_fast(h) {
            return Ok(f);
        }
        let flags_v = self.read_member(h, "flags")?;
        self.coerce_to_string(flags_v)
    }

    /// The fast case of [`regexp_read_flags`](Self::regexp_read_flags).
    fn regexp_flags_fast(&mut self, h: Handle) -> Option<String> {
        let flags = self.realm.regexp_flags(h)?;
        let proto = self.current_regexp_proto()?;
        if self.realm.has_aux_object(h) || self.realm.object_proto(h)? != proto {
            return None;
        }
        // The getters were all found intact on this prototype at this key
        // epoch (which any (re)definition or removal of one of its own
        // properties moves) with no cell swapped since: they still are.
        let stamp = self.realm.object_key_epoch(proto).map(|epoch| {
            (
                core::ptr::from_ref::<Realm>(&self.realm) as usize,
                proto.to_raw(),
                epoch,
                self.realm.cell_swap_count(),
            )
        });
        if stamp.is_none() || self.regexp_flags_proof != stamp {
            self.regexp_flags_check(proto)?;
            self.regexp_flags_proof = stamp;
        }
        let mut out = String::with_capacity(flags.len());
        for c in "dgimsuvy".chars().filter(|&c| flags.contains(c)) {
            out.push(c);
        }
        Some(out)
    }

    /// Whether `proto` holds the intrinsic `flags` getter and every
    /// intrinsic flag getter `flags` calls (see
    /// [`regexp_flags_fast`](Self::regexp_flags_fast)).
    fn regexp_flags_check(&self, proto: Handle) -> Option<()> {
        for key in [
            "flags",
            "hasIndices",
            "global",
            "ignoreCase",
            "multiline",
            "dotAll",
            "unicode",
            "unicodeSets",
            "sticky",
        ] {
            let (getter, _) = self.realm.accessor(proto, key)?;
            let (id, target) = self
                .realm
                .bound_native_at(Handle::from_raw(getter.as_handle()?))?;
            if id != N_REGEXP_ACCESSOR
                || self.realm.string_leaf_bytes(target) != Some(key.as_bytes())
            {
                return None;
            }
        }
        Some(())
    }

    /// `RegExp.prototype.compile(pattern, flags)`: recompiles the RegExp in place.
    /// `pattern` may be a RegExp (then `flags` must be undefined). Resets
    /// `lastIndex` to 0.
    fn regexp_compile(
        &mut self,
        this_val: NanBox,
        pattern: NanBox,
        flags: NanBox,
    ) -> Result<NanBox, ExecError> {
        let Some(h) = self.this_regexp(this_val) else {
            return Err(self.type_error("RegExp.prototype.compile called on a non-RegExp object"));
        };
        // Legacy-features gate (Annex B `RegExp.prototype.compile`): the method is
        // a no-op recompile *only* when the instance's `[[LegacyFeaturesEnabled]]`
        // is set — i.e. it was created by the *current* realm's intrinsic `%RegExp%`
        // directly, so its `[[Prototype]]` is exactly the current realm's
        // `%RegExp.prototype%`. A cross-realm RegExp (a different realm's prototype)
        // or a subclass instance (a subclass prototype) has legacy features
        // disabled → `TypeError` (thrown in the *current* realm, so a cross-realm
        // `.call` carries that realm's `%TypeError%`).
        let same_proto = matches!(
            (self.realm.object_proto(h), self.current_regexp_proto()),
            (Some(a), Some(b)) if a.to_raw() == b.to_raw()
        );
        if !same_proto {
            return Err(self.type_error(
                "RegExp.prototype.compile called on an incompatible (cross-realm or subclass) RegExp",
            ));
        }
        // `compile(re)` copies `re`'s source/flags; supplying flags too is a
        // TypeError.
        // The pattern stays WTF-8 so a lone surrogate in the copied/`ToString`d
        // source survives into `.source`.
        let (pat_s, flags_s) = if let Some(ph) = pattern.as_handle().map(Handle::from_raw)
            && let Some((_, fs)) = self.realm.regexp_at(ph)
        {
            if !matches!(flags.unpack(), Unpacked::Undefined) {
                return Err(self
                    .type_error("Cannot supply flags when constructing one RegExp from another"));
            }
            (self.realm.regexp_source_bytes(ph).unwrap_or_default(), fs)
        } else {
            let p = if matches!(pattern.unpack(), Unpacked::Undefined) {
                alloc::vec::Vec::new()
            } else {
                self.coerce_to_string_bytes(pattern)?
            };
            let f = if matches!(flags.unpack(), Unpacked::Undefined) {
                String::new()
            } else {
                self.coerce_to_string(flags)?
            };
            (p, f)
        };
        #[cfg(feature = "regex")]
        {
            // Validated (and later matched) through the `&str` engine — see the
            // `RegExp` constructor for how a lone surrogate survives that.
            if self.realm.regex_program_for(&pat_s, &flags_s).is_none() {
                let lossy = crate::regex::pattern_from_wtf8(&pat_s, &flags_s);
                let e = self.regexp_syntax_error(&lossy, &flags_s);
                return Err(ExecError::Throw(e));
            }
        }
        // RegExpInitialize replaces source/flags, then performs
        // `Set(R, "lastIndex", 0, true)` — the *throwing* form. A non-writable
        // own `lastIndex` (installed via `defineProperty`) therefore makes
        // `compile` throw a TypeError *after* the source/flags have been updated.
        self.realm.recompile_regexp(h, &pat_s, &flags_s);
        if self.realm.regex_aux_last_index_defined(h)
            && (self.realm.property_is_readonly(h, "lastIndex") || self.realm.is_frozen(h))
        {
            return Err(self.type_error("Cannot assign to read only property 'lastIndex'"));
        }
        if self.realm.regex_aux_last_index_defined(h) {
            self.realm.set_property(h, "lastIndex", NanBox::number(0.0));
        }
        Ok(this_val)
    }

    /// `RegExpBuiltinExec(R, S)` — the native matcher. Reads `lastIndex` via Get,
    /// runs the engine, writes `lastIndex` back via Set (so observable on stateful
    /// regexes), and returns a match array or null. `s` is the subject (already
    /// ToString'd); the lossless WTF-8 path is used internally.
    #[cfg(feature = "regex")]
    pub(crate) fn regexp_builtin_exec(
        &mut self,
        h: Handle,
        s_value: NanBox,
    ) -> Result<NanBox, ExecError> {
        Ok(match self.regexp_builtin_match(h, s_value)? {
            Some(m) => self.regexp_match_array(&m),
            None => NanBox::null(),
        })
    }

    /// Every step of `RegExpBuiltinExec(R, S)` except building the result
    /// array: `None` for no match, else the match with what the array would be
    /// built from. The array is a fresh ordinary Array whose elements and
    /// `index`/`input`/`groups` are own data properties, so a caller that
    /// would only read those back (`test`, `@@replace`, `@@match`, `@@search`)
    /// can use the match directly, unobservably.
    #[cfg(feature = "regex")]
    pub(crate) fn regexp_builtin_match(
        &mut self,
        h: Handle,
        s_value: NanBox,
    ) -> Result<Option<RegexMatch>, ExecError> {
        // ToString the subject losslessly (a lone surrogate survives), and keep
        // the string value as the match result's `.input`. Both the UTF-16
        // conversion and the `.input` string are memoized on the subject handle:
        // a global `@@replace`/`@@match`/`@@split` (and any user
        // `while ((m = re.exec(s)))`) re-execs against the same string, and
        // redoing this per match is what made those operations quadratic.
        let (input, units) = self.subject_units_cached(s_value)?;
        self.regexp_builtin_match_on(h, input, units, true)
    }

    /// [`regexp_builtin_match`](Self::regexp_builtin_match) on a subject
    /// already converted: `input` is the string, `units` its code units. With
    /// `legacy` false the Annex B legacy match record is left alone, for a
    /// caller that runs several matches with no user code in between and
    /// records only the last one (nothing can observe the earlier ones).
    #[cfg(feature = "regex")]
    fn regexp_builtin_match_on(
        &mut self,
        h: Handle,
        input: NanBox,
        units: alloc::rc::Rc<Vec<u16>>,
        legacy: bool,
    ) -> Result<Option<RegexMatch>, ExecError> {
        // `lastIndex` is read via Get and ToLength'd (so a throwing valueOf
        // surfaces) — this is step 2, *before* the flags are read in step 3. The
        // order is observable: a `lastIndex.valueOf` may call `re.compile(…)`,
        // and the new flags then govern this very match.
        let li = if self.realm.regex_aux_last_index_defined(h) {
            let last_index_v = self.read_member(h, "lastIndex")?;
            let li = self.coerce_to_integer_or_infinity(last_index_v)?;
            if li < 0.0 { 0usize } else { li as usize }
        } else {
            // The cell's own `lastIndex` slot: always a non-negative integer.
            self.realm.regex_last_index(h)
        };
        let Some((global, sticky, has_indices)) = self.realm.regexp_flags(h).map(|flags| {
            (
                flags.contains('g'),
                flags.contains('y'),
                flags.contains('d'),
            )
        }) else {
            return Ok(None);
        };
        // For a non-global, non-sticky regex `lastIndex` is ignored (start 0).
        let start = if global || sticky { li } else { 0 };

        let Some(re) = self.realm.regex_compiled(h) else {
            return Ok(None);
        };
        let len = units.len();
        if start > len {
            if global || sticky {
                self.set_last_index(h, 0)?;
            }
            return Ok(None);
        }
        // Sticky matches only at `start` (the regex's own scan tries that one
        // position — under `u`, the character containing it); non-sticky scans
        // forward.
        let caps = re.captures_in_u16(&units, start);
        match caps {
            None => {
                if global || sticky {
                    self.set_last_index(h, 0)?;
                }
                Ok(None)
            }
            Some(c) => {
                if global || sticky {
                    self.set_last_index(h, c.whole().1)?;
                }
                // Annex B.2.5: update the RegExp legacy static match record from
                // this successful match (read by `RegExp.$1`/`lastMatch`/…).
                if legacy {
                    self.update_legacy_regexp(&units, &c);
                }
                Ok(Some(RegexMatch {
                    units,
                    input,
                    caps: c,
                    re,
                    has_indices,
                }))
            }
        }
    }

    /// The result array `RegExpBuiltinExec` returns for match `m`.
    #[cfg(feature = "regex")]
    pub(crate) fn regexp_match_array(&mut self, m: &RegexMatch) -> NanBox {
        self.regex_match_object_u16_indices(&m.units, m.input, &m.caps, &m.re, m.has_indices)
    }

    /// Updates the Annex B.2.5 RegExp legacy static match record from a successful
    /// match: the subject `units`, the matched span, the surrounding contexts, and
    /// capture groups 1..=9 (plus `lastParen`, the highest-index group that
    /// participated). All slices are stored as WTF-8 (surrogates preserved).
    #[cfg(feature = "regex")]
    fn update_legacy_regexp(
        &mut self,
        units: &alloc::rc::Rc<Vec<u16>>,
        c: &crate::regex::Captures,
    ) {
        self.legacy_record_spans(crate::realm::LegacySubject::Units(units.clone()), &c.groups);
    }

    /// The spec's internal `Set(rx, "lastIndex", n, true)` (Throw = true): always
    /// throws a TypeError when `lastIndex` is non-writable, regardless of the
    /// caller's strictness (this is the abstract operation the `@@match`/`@@split`/
    /// `RegExpBuiltinExec` algorithms use, not the user-facing `re.lastIndex = v`).
    fn set_last_index(&mut self, h: Handle, n: usize) -> Result<(), ExecError> {
        // Without a user descriptor the cell's own slot is the property, and
        // a non-negative integer is stored as itself.
        if !self.realm.regex_aux_last_index_defined(h) {
            self.realm.set_regex_last_index(h, n);
            return Ok(());
        }
        self.set_last_index_value(h, NanBox::number(n as f64))
    }

    /// As [`set_last_index`](Self::set_last_index) but with an arbitrary value (the
    /// `@@search` save/restore preserves a non-integer/object `lastIndex`).
    fn set_last_index_value(&mut self, h: Handle, v: NanBox) -> Result<(), ExecError> {
        if self.realm.regex_aux_last_index_defined(h)
            && (self.realm.property_is_readonly(h, "lastIndex") || self.realm.is_frozen(h))
        {
            return Err(self.type_error("Cannot assign to read only property 'lastIndex'"));
        }
        if self.realm.regex_aux_last_index_defined(h) {
            self.realm.set_property(h, "lastIndex", v);
        }
        let n = self.realm.to_number(v);
        self.realm.set_regex_last_index(
            h,
            if n.is_finite() && n >= 0.0 {
                n as usize
            } else {
                0
            },
        );
        Ok(())
    }

    /// `RegExpExec(R, S)` — calls `R.exec` if it is callable (honoring a
    /// user/subclass override), validating its result is Object-or-null; otherwise
    /// falls back to `RegExpBuiltinExec` (which requires `R` to be a RegExp).
    pub(crate) fn regexp_exec(&mut self, r: NanBox, s: NanBox) -> Result<NanBox, ExecError> {
        Ok(match self.regexp_exec_outcome(r, s)? {
            ExecOutcome::Null => NanBox::null(),
            ExecOutcome::Object(v) => v,
            #[cfg(feature = "regex")]
            ExecOutcome::Match(m) => self.regexp_match_array(&m),
        })
    }

    /// [`regexp_exec`](Self::regexp_exec) that leaves a built-in match
    /// unmaterialized ([`ExecOutcome::Match`]) for a caller that only reads the
    /// result array's own properties back.
    pub(crate) fn regexp_exec_outcome(
        &mut self,
        r: NanBox,
        s: NanBox,
    ) -> Result<ExecOutcome, ExecError> {
        let Some(h) = r.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("RegExpExec called on a non-object"));
        };
        let (exec, _) = self.regexp_exec_method(h)?;
        self.regexp_exec_outcome_with(r, h, s, exec)
    }

    /// [`regexp_exec_outcome`](Self::regexp_exec_outcome) once `Get(R, "exec")`
    /// has produced `exec`.
    fn regexp_exec_outcome_with(
        &mut self,
        r: NanBox,
        h: Handle,
        s: NanBox,
        exec: NanBox,
    ) -> Result<ExecOutcome, ExecError> {
        // The intrinsic `RegExp.prototype.exec` on a RegExp: run
        // RegExpBuiltinExec directly rather than through the generic call and
        // the by-name dispatch (same realm, same result).
        #[cfg(feature = "regex")]
        if let Some(rh) = self.builtin_exec_target(r, exec) {
            return Ok(match self.regexp_builtin_match(rh, s)? {
                Some(m) => ExecOutcome::Match(m),
                None => ExecOutcome::Null,
            });
        }
        if exec
            .as_handle()
            .map(Handle::from_raw)
            .is_some_and(|fh| self.is_callable(fh))
        {
            let result = self.call_with_this(exec, r, &[s])?;
            if matches!(result.unpack(), Unpacked::Null) {
                return Ok(ExecOutcome::Null);
            }
            if !self.is_object_value(result) {
                return Err(self.type_error(
                    "RegExp exec method returned something other than an Object or null",
                ));
            }
            return Ok(ExecOutcome::Object(result));
        }
        #[cfg(feature = "regex")]
        {
            if self.realm.regexp_flags(h).is_none() {
                return Err(self.type_error(
                    "RegExpExec called on a non-RegExp object without a callable exec",
                ));
            }
            Ok(match self.regexp_builtin_match(h, s)? {
                Some(m) => ExecOutcome::Match(m),
                None => ExecOutcome::Null,
            })
        }
        #[cfg(not(feature = "regex"))]
        {
            Err(ExecError::Unsupported("RegExp needs the regex feature"))
        }
    }

    /// The RegExp `r` when `exec` (the value of `r.exec`) is this realm's
    /// intrinsic `RegExp.prototype.exec`, so `RegExpExec(r, S)` is exactly
    /// `RegExpBuiltinExec(r, S)`.
    #[cfg(feature = "regex")]
    fn builtin_exec_target(&self, r: NanBox, exec: NanBox) -> Option<Handle> {
        let fh = exec.as_handle().map(Handle::from_raw)?;
        let (id, target) = self.realm.bound_native_at(fh)?;
        (id == N_REGEXP_PROTO_FN
            && self.realm.string_leaf_bytes(target) == Some(b"exec".as_slice())
            && self.get_function_realm(fh) == self.cur_realm)
            .then(|| self.this_regexp(r))
            .flatten()
    }

    /// Every match a global `@@replace` (or `@@match`) collection loop would
    /// find on `rx`, when that loop provably runs no user code: `Get(rx,
    /// "exec")` reads the intrinsic `exec` from a data property (found without
    /// performing the `Get`), `lastIndex` is the plain cell slot, and the
    /// RegExp itself is global. Each `RegExpBuiltinExec` then starts at the
    /// previous match's end (advanced past an empty match by
    /// `AdvanceStringIndex` with `unicode`), and the loop ends on the first
    /// failure, which leaves `lastIndex` at 0 — so the whole loop is one pass
    /// with one capture buffer. The legacy match record is left to the caller.
    ///
    /// Returns the program, the spans (`group_count() + 1` per match) and
    /// whether the RegExp has the `d` flag; `None` (with nothing done) when
    /// the loop must run step by step.
    #[cfg(feature = "regex")]
    pub(crate) fn builtin_global_matches(
        &mut self,
        rx: NanBox,
        h: Handle,
        units: &[u16],
        unicode: bool,
    ) -> Option<GlobalMatches> {
        let exec = self.regexp_exec_peek(h)?;
        let rh = self.builtin_exec_target(rx, exec)?;
        if self.realm.regex_aux_last_index_defined(rh) {
            return None;
        }
        let flags = self.realm.regexp_flags(rh)?;
        if !flags.contains('g') {
            return None;
        }
        let has_indices = flags.contains('d');
        let re = self.realm.regex_compiled(rh)?;
        let mut spans = Vec::new();
        let li = self.realm.regex_last_index(rh);
        re.global_scan_into(units, li, unicode, &mut spans);
        self.realm.set_regex_last_index(rh, 0);
        Some((re, spans, has_indices))
    }

    /// The value `Get(R, "exec")` would produce, when the method-site cache can
    /// prove it reads a data property — found without performing the (then
    /// unobservable) `Get`. `None` when it cannot tell.
    #[cfg(feature = "regex")]
    fn regexp_exec_peek(&mut self, h: Handle) -> Option<NanBox> {
        if let Some(v) = self
            .realm
            .method_site_get(h, "exec", &mut self.regexp_exec_lookup)
        {
            return Some(v);
        }
        self.realm
            .method_site_fill(h, "exec", &mut self.regexp_exec_lookup)
    }

    /// `Get(search, @@name)` for `name` one of `replace`, `match`, `split`:
    /// for a RegExp receiver, answered from a validated method-site cache
    /// when the lookup provably ends at a data property (so the `[[Get]]`
    /// runs no user code and reading the slot is the same), else the full
    /// `[[Get]]`.
    pub(crate) fn regexp_symbol_get(
        &mut self,
        search: Handle,
        name: &'static str,
    ) -> Result<NanBox, ExecError> {
        let which = match name {
            "replace" => 0,
            "match" => 1,
            "split" => 2,
            _ => {
                let sym = self.well_known_symbol(name);
                let key = self.member_key(sym);
                return self.read_member(search, &key);
            }
        };
        let key = self.regexp_symbol_key(which);
        if self.realm.regexp_flags(search).is_some() {
            let cache = &mut self.regexp_symbol_lookup[which];
            if let Some(v) = self.realm.method_site_get(search, &key, cache) {
                return Ok(v);
            }
            if let Some(v) = self.realm.method_site_fill(search, &key, cache) {
                return Ok(v);
            }
        }
        self.read_member(search, &key)
    }

    /// The storage key of `RegExp.prototype[@@replace]` (`which` 0),
    /// `[@@match]` (1), `[@@split]` (2) or `[@@search]` (4), or of
    /// `RegExp[@@species]` (3), memoized per realm.
    pub(crate) fn regexp_symbol_key(&mut self, which: usize) -> alloc::rc::Rc<str> {
        let rp = core::ptr::from_ref::<Realm>(&self.realm) as usize;
        match &self.regexp_symbol_keys[which] {
            Some((p, k)) if *p == rp => alloc::rc::Rc::clone(k),
            _ => {
                let name = ["replace", "match", "split", "species", "search"][which];
                let sym = self.well_known_symbol(name);
                let k: alloc::rc::Rc<str> = self.member_key(sym).into();
                self.regexp_symbol_keys[which] = Some((rp, alloc::rc::Rc::clone(&k)));
                k
            }
        }
    }

    /// `Get(R, "lastIndex")`, read straight from a RegExp's own slot when it
    /// holds the ordinary data property (no user descriptor).
    fn last_index_get(&mut self, h: Handle) -> Result<NanBox, ExecError> {
        if self.realm.regexp_flags(h).is_some() && !self.realm.regex_aux_last_index_defined(h) {
            return Ok(NanBox::number(self.realm.regex_last_index(h) as f64));
        }
        self.read_member(h, "lastIndex")
    }

    /// `Set(R, "lastIndex", n, true)` for a non-negative integer `n`, written
    /// straight into a RegExp's own slot when it holds the ordinary data
    /// property (no user descriptor).
    fn last_index_put(&mut self, h: Handle, n: usize) -> Result<(), ExecError> {
        if self.realm.regexp_flags(h).is_some() && !self.realm.regex_aux_last_index_defined(h) {
            self.realm.set_regex_last_index(h, n);
            return Ok(());
        }
        self.set_prop_throwing(h, "lastIndex", NanBox::number(n as f64))
    }

    /// `Get(R, "exec")`, answered from a validated method-site cache
    /// ([`MethodSiteCache`](crate::realm::builtins_fast::MethodSiteCache)) when
    /// the lookup provably reaches the same data property as last time — which
    /// it then reads at its recorded slot, with no name lookup.
    ///
    /// The flag is whether the lookup was proven to end at a data property, so
    /// that repeating it could not be observed (no getter, no proxy trap).
    fn regexp_exec_method(&mut self, h: Handle) -> Result<(NanBox, bool), ExecError> {
        if let Some(v) = self
            .realm
            .method_site_get(h, "exec", &mut self.regexp_exec_lookup)
        {
            return Ok((v, true));
        }
        let proven = self
            .realm
            .method_site_fill(h, "exec", &mut self.regexp_exec_lookup)
            .is_some();
        Ok((self.read_member(h, "exec")?, proven))
    }

    /// A catchable `SyntaxError` for an invalid `/pattern/flags`.
    #[cfg(feature = "regex")]
    fn regexp_syntax_error(&mut self, pat: &str, flags: &str) -> NanBox {
        let m = self.new_str(&regexp_syntax_message(pat, flags));
        self.make_error(N_SYNTAX_ERROR, Some(m))
    }

    /// The spec's internal `Set(O, key, value, true)` (Throw = true) for a *generic*
    /// receiver: the write always throws on failure (a non-writable data property or
    /// a setter-less accessor) regardless of the caller's strictness.
    fn set_prop_throwing(&mut self, h: Handle, key: &str, v: NanBox) -> Result<(), ExecError> {
        let saved = self.strict;
        self.strict = true;
        let key_v = self.key_to_value(key);
        let res = self.assign_member_value(h, key_v, v);
        self.strict = saved;
        res
    }

    /// `ToLength(? Get(o, "lastIndex"))`: `ToIntegerOrInfinity` (running a user
    /// `valueOf`, propagating a throw) clamped to `[0, 2**53 - 1]`.
    fn last_index_to_length(&mut self, v: NanBox) -> Result<usize, ExecError> {
        let n = self.coerce_to_integer_or_infinity(v)?;
        // NOT `clamp`: `max` then `min` maps NaN → 0 (ToLength(NaN) = 0), whereas
        // `clamp` would return NaN.
        #[allow(clippy::manual_clamp)]
        Ok(n.max(0.0).min(9_007_199_254_740_991.0) as usize)
    }

    /// `RegExp.prototype[@@search]` of `rx` on `string` (also
    /// `String.prototype.search` of a string whose RegExp argument is
    /// pristine, `VmHost::string_search`: its GetMethod of `@@search` reads
    /// that intrinsic).
    pub(crate) fn regexp_symbol_search(
        &mut self,
        rx: NanBox,
        string: NanBox,
    ) -> Result<NanBox, ExecError> {
        if !self.is_object_value(rx) {
            return Err(self.type_error("RegExp.prototype[Symbol.search] called on a non-object"));
        }
        let h = rx.as_handle().map(Handle::from_raw).unwrap();
        // `ToString(string)`: the identity on a string, whose code units the
        // exec below then finds in the subject memo.
        let (str_v, _) = self.subject_units_cached(string)?;
        // Save/restore `lastIndex` around the search via `[[Get]]`/`[[Set]]` (so a
        // generic receiver's accessor / a throwing setter is observed, per spec).
        let prev = self.last_index_get(h)?;
        if !self.same_value(prev, NanBox::number(0.0)) {
            self.last_index_put(h, 0)?;
        }
        let result = self.regexp_exec_outcome(rx, str_v)?;
        let cur = self.last_index_get(h)?;
        if !self.same_value(cur, prev) {
            self.set_prop_throwing(h, "lastIndex", prev)?;
        }
        match result {
            ExecOutcome::Null => Ok(NanBox::number(-1.0)),
            #[cfg(feature = "regex")]
            ExecOutcome::Match(m) => Ok(NanBox::number(m.caps.whole().0 as f64)),
            ExecOutcome::Object(r) => match r.as_handle().map(Handle::from_raw) {
                Some(r) => self.read_member(r, "index"),
                None => Ok(NanBox::number(-1.0)),
            },
        }
    }

    /// `RegExp.prototype[@@match](string)`.
    fn regexp_symbol_match(&mut self, rx: NanBox, string: NanBox) -> Result<NanBox, ExecError> {
        if !self.is_object_value(rx) {
            return Err(self.type_error("RegExp.prototype[Symbol.match] called on a non-object"));
        }
        let h = rx.as_handle().map(Handle::from_raw).unwrap();
        // ToString(string) losslessly; `str_v` (the spec's `S`) is reused on every
        // `RegExpExec` so a surrogate-bearing subject matches and slices correctly.
        let (str_v, units_rc) = self.subject_units_cached(string)?;

        let flags = self.regexp_read_flags(h)?;
        let global = flags.contains('g');
        if !global {
            return self.regexp_exec(rx, str_v);
        }
        let unicode = flags.contains('u') || flags.contains('v');
        // Reset lastIndex to 0 (`Set(rx, "lastIndex", 0, true)`); the receiver is
        // generic, so the property is created/written via the throwing `[[Set]]`.
        self.last_index_put(h, 0)?;
        // Transcoded once, not per iteration: for a pattern that matches empty
        // (`/\s*/g`) the advance below runs at *every* position, so doing it in
        // the loop makes the whole match quadratic in the subject.
        let units: &[u16] = &units_rc;
        let mut results: Vec<NanBox> = Vec::new();
        #[cfg(feature = "regex")]
        if let Some((re, spans, _)) = self.builtin_global_matches(rx, h, units, unicode) {
            let stride = re.group_count() + 1;
            for g in spans.chunks(stride) {
                let (a, b) = g[0].unwrap_or_default();
                let s = self.realm.new_string_units(&units[a..b]);
                results.push(NanBox::handle(s.to_raw()));
            }
            if let Some(last) = spans.rchunks(stride).next() {
                let caps = crate::regex::Captures {
                    groups: last.to_vec(),
                };
                self.update_legacy_regexp(&units_rc, &caps);
            }
            return Ok(if results.is_empty() {
                NanBox::null()
            } else {
                NanBox::handle(self.realm.new_array(results).to_raw())
            });
        }
        // As in `@@replace`: once `exec` is proven to be the intrinsic, read
        // from a data property, and `lastIndex` is plain, nothing in this loop
        // runs user code, so each `RegExpExec` is `RegExpBuiltinExec` and only
        // the last match's legacy record is observable.
        #[cfg(feature = "regex")]
        let mut fast: Option<Handle> = None;
        #[cfg(feature = "regex")]
        let mut last_fast: Option<crate::regex::Captures> = None;
        loop {
            #[cfg(feature = "regex")]
            let outcome = match fast {
                Some(rh) => self
                    .regexp_builtin_match_on(rh, str_v, units_rc.clone(), false)?
                    .map_or(ExecOutcome::Null, ExecOutcome::Match),
                None => {
                    let (exec, proven) = self.regexp_exec_method(h)?;
                    match self
                        .builtin_exec_target(rx, exec)
                        .filter(|&rh| proven && !self.realm.regex_aux_last_index_defined(rh))
                    {
                        Some(rh) => {
                            fast = Some(rh);
                            self.regexp_builtin_match_on(rh, str_v, units_rc.clone(), false)?
                                .map_or(ExecOutcome::Null, ExecOutcome::Match)
                        }
                        None => self.regexp_exec_outcome_with(rx, h, str_v, exec)?,
                    }
                }
            };
            #[cfg(not(feature = "regex"))]
            let outcome = self.regexp_exec_outcome(rx, str_v)?;
            let m_bytes = match outcome {
                ExecOutcome::Null => break,
                #[cfg(feature = "regex")]
                ExecOutcome::Match(m) => {
                    let (a, b) = m.caps.whole();
                    let bytes = u16_slice(&m.units, a, b);
                    if fast.is_some() {
                        last_fast = Some(m.caps);
                    }
                    bytes
                }
                ExecOutcome::Object(result) => {
                    let Some(rh) = result.as_handle().map(Handle::from_raw) else {
                        break;
                    };
                    let match0 = self.get_own_fast(rh, "0")?;
                    // `ToString(Get(result, "0"))` losslessly: a non-unicode `/./g`
                    // matches one *code unit*, so each half of an astral pair is a
                    // lone surrogate that a `String` round-trip would collapse to
                    // U+FFFD.
                    self.coerce_to_string_bytes(match0)?
                }
            };
            let empty = m_bytes.is_empty();
            let m_v = self.new_str_bytes(m_bytes);
            results.push(m_v);
            if empty {
                // Advance lastIndex to avoid an infinite loop.
                let li_v = self.last_index_get(h)?;
                let li = self.last_index_to_length(li_v)?;
                let next = self.advance_string_index(units, li, unicode);
                self.last_index_put(h, next)?;
            }
        }
        #[cfg(feature = "regex")]
        if let Some(c) = last_fast {
            self.update_legacy_regexp(&units_rc, &c);
        }
        if results.is_empty() {
            Ok(NanBox::null())
        } else {
            Ok(NanBox::handle(self.realm.new_array(results).to_raw()))
        }
    }

    /// `RegExp.prototype[@@matchAll](string)` — returns a RegExp String Iterator
    /// (here, an eager generator over the match-result objects).
    fn regexp_symbol_match_all(&mut self, rx: NanBox, string: NanBox) -> Result<NanBox, ExecError> {
        if !self.is_object_value(rx) {
            return Err(self.type_error("RegExp.prototype[Symbol.matchAll] called on a non-object"));
        }
        let h = rx.as_handle().map(Handle::from_raw).unwrap();
        let s_bytes = self.coerce_to_string_bytes(string)?;
        let str_v = self.new_str_bytes(s_bytes);
        let flags = self.regexp_read_flags(h)?;
        let global = flags.contains('g');
        let unicode = flags.contains('u') || flags.contains('v');
        // Construct the matcher via `SpeciesConstructor(R, %RegExp%)` —
        // `Construct(C, «R, flags»)` — then copy `R.lastIndex` so iteration does
        // not disturb the original. A throwing constructor/species propagates.
        let ctor = self.regex_species_constructor(h)?;
        let li_v = self.read_member(h, "lastIndex")?;
        let li = self.coerce_to_integer_or_infinity(li_v)?.max(0.0) as usize;
        let flags_for_ctor = self.new_str(&flags);
        let matcher_v = self.construct(ctor, &[rx, flags_for_ctor])?;
        let Some(matcher) = matcher_v.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("RegExp @@matchAll matcher is not an object"));
        };
        self.set_prop_throwing(matcher, "lastIndex", NanBox::number(li as f64))?;
        // Build a *lazy* iterator: `next()` runs `RegExpExec` on demand so a
        // custom `exec` installed after creation (or between `next()` calls) is
        // honored, and a throwing `exec` surfaces at the right step.
        let proto = self.builtin_iterator_proto("RegExp String Iterator");
        let obj = self.realm.new_object();
        self.realm.set_object_proto(obj, Some(proto));
        self.realm.set_hidden_property(obj, RSI_MATCHER, matcher_v);
        self.realm.set_hidden_property(obj, RSI_STR, str_v);
        let bits = (global as u32) | ((unicode as u32) << 1);
        self.realm
            .set_hidden_property(obj, RSI_FLAGS, NanBox::number(f64::from(bits)));
        Ok(NanBox::handle(obj.to_raw()))
    }

    /// `%RegExpStringIteratorPrototype%.next` (spec 22.2.9.2.1). Calls
    /// `RegExpExec(matcher, subject)` — honoring an overridden `exec` — and, for a
    /// global regexp, advances `lastIndex` past an empty match. Detaches once a
    /// match is `null` (or after the single match of a non-global regexp).
    pub(crate) fn regexp_string_iter_next(&mut self, h: Handle) -> Result<NanBox, ExecError> {
        if self.realm.get_property(h, GEN_DONE).is_some() {
            return Ok(self.iter_result(NanBox::undefined(), true));
        }
        let matcher_v = self
            .realm
            .get_property(h, RSI_MATCHER)
            .unwrap_or(NanBox::undefined());
        let str_v = self
            .realm
            .get_property(h, RSI_STR)
            .unwrap_or(NanBox::undefined());
        let flags_v = self
            .realm
            .get_property(h, RSI_FLAGS)
            .unwrap_or(NanBox::undefined());
        if self.realm.rsi_layout.is_none() {
            self.realm.rsi_layout = crate::realm::hidden_layout::HiddenLayout::learn(
                &self.realm,
                h,
                [RSI_MATCHER, RSI_STR, RSI_FLAGS],
                &[GEN_DONE, GEN_COLL, GEN_TA, GEN_ARR, GEN_STR, GEN_BUF],
            );
        }
        self.regexp_string_iter_step(h, matcher_v, str_v, flags_v)
    }

    /// [`regexp_string_iter_next`](Self::regexp_string_iter_next) of a not
    /// yet done iterator `h` once its state is read: the matcher, the
    /// subject and the flag bits.
    pub(crate) fn regexp_string_iter_step(
        &mut self,
        h: Handle,
        matcher_v: NanBox,
        str_v: NanBox,
        flags_v: NanBox,
    ) -> Result<NanBox, ExecError> {
        Ok(
            match self.regexp_string_iter_value(h, matcher_v, str_v, flags_v)? {
                Some(v) => self.iter_result(v, false),
                None => self.iter_result(NanBox::undefined(), true),
            },
        )
    }

    /// [`regexp_string_iter_step`](Self::regexp_string_iter_step) without
    /// its iterator result object: the step's value, or `None` once done —
    /// for `IteratorStep` over the built-in `next`, whose fresh result's
    /// `done` and `value` are plain own data that no code can observe being
    /// read.
    pub(crate) fn regexp_string_iter_value(
        &mut self,
        h: Handle,
        matcher_v: NanBox,
        str_v: NanBox,
        flags_v: NanBox,
    ) -> Result<Option<NanBox>, ExecError> {
        let bits = flags_v.as_number().unwrap_or(0.0) as u32;
        let global = bits & 1 != 0;
        let unicode = bits & 2 != 0;
        // `RegExpExec(matcher, S)`: over a pristine matcher (its `exec` the
        // intrinsic, read without running code) `RegExpBuiltinExec` itself.
        #[cfg(feature = "regex")]
        let lean = match matcher_v.as_handle().map(Handle::from_raw) {
            Some(mh) if self.regexp_pristine(mh, NEED_EXEC) => {
                self.regexp_exec_lean(mh, str_v, true)
            }
            _ => None,
        };
        #[cfg(not(feature = "regex"))]
        let lean = None;
        let lean_hit = lean.is_some();
        let result = match lean {
            Some(v) => v,
            None => self.regexp_exec(matcher_v, str_v)?,
        };
        if matches!(result.unpack(), Unpacked::Null) {
            self.realm
                .set_hidden_property(h, GEN_DONE, NanBox::boolean(true));
            return Ok(None);
        }
        if !global {
            self.realm
                .set_hidden_property(h, GEN_DONE, NanBox::boolean(true));
            return Ok(Some(result));
        }
        // Global: `matchStr = ToString(Get(match, "0"))`; on an empty match,
        // bump the matcher's `lastIndex` so iteration terminates.
        if let Some(rh) = result.as_handle().map(Handle::from_raw) {
            // (A built-in match array's element 0 is its own data property,
            // a string: read in place.)
            let known = if lean_hit {
                self.realm
                    .array_elements(rh)
                    .and_then(|e| e.first().copied())
                    .and_then(|v| v.as_handle())
                    .and_then(|s| self.realm.string_utf16_len(Handle::from_raw(s)))
                    .map(|n| n == 0)
            } else {
                None
            };
            let empty = match known {
                Some(e) => e,
                None => {
                    let match0 = self.get_own_fast(rh, "0")?;
                    self.coerce_to_string(match0)?.is_empty()
                }
            };
            if empty && let Some(matcher) = matcher_v.as_handle().map(Handle::from_raw) {
                let cli_v = self.read_member(matcher, "lastIndex")?;
                let cli = self.coerce_to_integer_or_infinity(cli_v)?.max(0.0) as usize;
                // This runs inside the iterator's `next`, once per step, so the
                // transcode has to come from the memo — collecting it here made
                // `[...s.matchAll(/\s*/ug)]` quadratic in the subject.
                let (_, units) = self.subject_units_cached(str_v)?;
                let next = self.advance_string_index(&units, cli, unicode);
                self.set_prop_throwing(matcher, "lastIndex", NanBox::number(next as f64))?;
            }
        }
        Ok(Some(result))
    }

    /// `AdvanceStringIndex(S, index, unicode)` over the `&str` subject. Returns the
    /// next code-unit index, stepping a whole surrogate pair under `unicode`.
    fn advance_string_index(&self, units: &[u16], index: usize, unicode: bool) -> usize {
        if !unicode {
            return index + 1;
        }
        advance_index_u16(units, index, true)
    }

    /// SameValue for two NanBoxes (used by the lastIndex save/restore dance).
    fn same_value(&self, a: NanBox, b: NanBox) -> bool {
        self.realm.same_value(a, b)
    }

    /// `RegExp.prototype[@@split](string, limit)`.
    fn regexp_symbol_split(
        &mut self,
        rx: NanBox,
        string: NanBox,
        limit: NanBox,
    ) -> Result<NanBox, ExecError> {
        if !self.is_object_value(rx) {
            return Err(self.type_error("RegExp.prototype[Symbol.split] called on a non-object"));
        }
        let h = rx.as_handle().map(Handle::from_raw).unwrap();
        let (str_v, units_rc) = self.subject_units_cached(string)?;
        let units: &[u16] = &units_rc;
        // SpeciesConstructor(rx, %RegExp%) — read *before* `flags` per spec order.
        let ctor = self.regex_species_constructor(h)?;
        let flags = self.regexp_read_flags(h)?;
        let unicode = flags.contains('u') || flags.contains('v');
        // The splitter is `Construct(C, «rx, newFlags»)` with the source regex
        // forced sticky (`y`).
        let new_flags = if flags.contains('y') {
            flags.clone()
        } else {
            alloc::format!("{flags}y")
        };
        // The splitter `Construct(%RegExp%, «rx, newFlags»)` would make, when
        // nothing can observe it: `C` is this realm's intrinsic `%RegExp%`,
        // `rx` is pristine (so the constructor's `Get(rx, @@match)` and every
        // splitter `exec` lookup read intrinsics) and `limit` needs no user
        // conversion (so nothing runs between the construction and the
        // loop). The loop then runs on the splitter's program alone, which is
        // `rx`'s source compiled with the new flags; no object is made.
        #[cfg(feature = "regex")]
        if !units.is_empty()
            && (matches!(limit.unpack(), Unpacked::Undefined) || limit.as_number().is_some())
            && ctor.as_handle() == self.current_regexp_ctor().map(Handle::to_raw)
            && self.regexp_pristine(h, lean::NEED_EXEC | lean::NEED_MATCH)
            && let Some(source) = self.realm.regexp_source_bytes(h)
            && let Some(re) = self.realm.regex_program_for(&source, &new_flags)
        {
            let lim = match limit.as_number() {
                Some(n) => to_uint32(n) as usize,
                None => u32::MAX as usize,
            };
            if lim == 0 {
                return Ok(NanBox::handle(self.realm.new_array(Vec::new()).to_raw()));
            }
            let parts = self.regexp_split_run(&re, &units_rc, lim, unicode);
            return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
        }
        let new_flags_v = self.new_str(&new_flags);
        let splitter_v = self.construct(ctor, &[rx, new_flags_v])?;
        let Some(splitter) = splitter_v.as_handle().map(Handle::from_raw) else {
            return Err(self.type_error("RegExp @@split splitter is not an object"));
        };
        let lim = if matches!(limit.unpack(), Unpacked::Undefined) {
            u32::MAX as usize
        } else {
            // ToUint32(limit) — ToNumber (may run a user valueOf / throw), then
            // the modulo-2^32 wrap (computed inline so the no-`std` build, where
            // `Realm::to_uint32` is unavailable, still compiles).
            let nv = self.coerce_to_number(limit)?;
            to_uint32(self.realm.to_number(nv)) as usize
        };
        let mut parts: Vec<NanBox> = Vec::new();
        if lim == 0 {
            return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
        }
        let size = units.len();
        if size == 0 {
            // An empty string: one element unless a match of "" is found.
            let z = self.regexp_exec(splitter_v, str_v)?;
            if matches!(z.unpack(), Unpacked::Null) {
                parts.push(str_v);
            }
            return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
        }
        #[cfg(feature = "regex")]
        if let Some(parts) = self.regexp_split_fast(ctor, splitter, &units_rc, lim, unicode)? {
            return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
        }
        let mut p = 0usize; // start of the current segment
        let mut q = 0usize; // search cursor
        while q < size {
            // `Set(splitter, "lastIndex", q, true)` — the throwing form goes through
            // `[[Set]]` so a custom species splitter observes the write.
            self.set_prop_throwing(splitter, "lastIndex", NanBox::number(q as f64))?;
            let z = self.regexp_exec(splitter_v, str_v)?;
            if matches!(z.unpack(), Unpacked::Null) {
                q = self.advance_string_index(units, q, unicode);
                continue;
            }
            let li_v = self.read_member(splitter, "lastIndex")?;
            let e = (self.coerce_to_integer_or_infinity(li_v)?.max(0.0) as usize).min(size);
            if e == p {
                q = self.advance_string_index(units, q, unicode);
                continue;
            }
            // Push S[p..q].
            parts.push(self.units_str(units, p, q));
            if parts.len() == lim {
                return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
            }
            // Splice capture groups.
            if let Some(zh) = z.as_handle().map(Handle::from_raw) {
                let n = self.read_member(zh, "length")?;
                let ncaps =
                    (self.coerce_to_integer_or_infinity(n)?.max(1.0) as usize).saturating_sub(1);
                // A user `exec` controls `length`: an array that would outgrow
                // the realm's array-length limit (before `lim` stops it) is a
                // RangeError up front, not tens of GB of `undefined` captures.
                if parts.len().saturating_add(ncaps).min(lim) > self.realm.limits.max_array_len {
                    let m = self.new_str("Invalid array length");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
                for i in 1..=ncaps {
                    let cap = self.read_member(zh, &alloc::format!("{i}"))?;
                    parts.push(cap);
                    if parts.len() == lim {
                        return Ok(NanBox::handle(self.realm.new_array(parts).to_raw()));
                    }
                }
            }
            p = e;
            q = p;
        }
        parts.push(self.units_str(units, p, usize::MAX));
        Ok(NanBox::handle(self.realm.new_array(parts).to_raw()))
    }

    /// The `@@split` loop when the splitter is a fresh built-in RegExp (made
    /// by the intrinsic constructor, so no user code holds it) whose `exec` is
    /// provably the intrinsic one: nothing in the loop can then run user code
    /// or observe the splitter, so each sticky `RegExpExec` at `q` is replaced
    /// by one search from `q` — the leftmost offset at which a sticky match
    /// would succeed — instead of an exec per subject position. Only the last
    /// successful exec's legacy record is observable. `None` when the
    /// conditions do not hold (the caller runs the spec loop).
    #[cfg(feature = "regex")]
    fn regexp_split_fast(
        &mut self,
        ctor: NanBox,
        splitter: Handle,
        units_rc: &alloc::rc::Rc<Vec<u16>>,
        lim: usize,
        unicode: bool,
    ) -> Result<Option<Vec<NanBox>>, ExecError> {
        if ctor.as_handle() != self.current_regexp_ctor().map(Handle::to_raw)
            || self.realm.regexp_flags(splitter).is_none()
            || self.realm.regex_aux_last_index_defined(splitter)
        {
            return Ok(None);
        }
        let splitter_v = NanBox::handle(splitter.to_raw());
        let Some(exec) = self.regexp_exec_peek(splitter) else {
            return Ok(None);
        };
        if self.builtin_exec_target(splitter_v, exec) != Some(splitter) {
            return Ok(None);
        }
        let Some(re) = self.realm.regex_compiled(splitter) else {
            return Ok(None);
        };
        Ok(Some(self.regexp_split_run(&re, units_rc, lim, unicode)))
    }

    /// The `@@split` loop of [`regexp_split_fast`](Self::regexp_split_fast)
    /// over the splitter's program `re`.
    #[cfg(feature = "regex")]
    fn regexp_split_run(
        &mut self,
        re: &crate::regex::Regex,
        units_rc: &alloc::rc::Rc<Vec<u16>>,
        lim: usize,
        unicode: bool,
    ) -> Vec<NanBox> {
        let subject = crate::realm::LegacySubject::Units(units_rc.clone());
        self.regexp_split_on(re, &units_rc[..], &subject, lim, unicode)
    }

    /// [`regexp_split_run`](Self::regexp_split_run) over the subject's units
    /// `units` (`subject`, as the legacy match record keeps it).
    #[cfg(feature = "regex")]
    pub(crate) fn regexp_split_on<T: SubjectUnits>(
        &mut self,
        re: &crate::regex::Regex,
        units: &[T],
        subject: &crate::realm::LegacySubject,
        lim: usize,
        unicode: bool,
    ) -> Vec<NanBox> {
        let size = units.len();
        let mut parts: Vec<NanBox> = Vec::new();
        let mut last: Option<crate::regex::Captures> = None;
        let piece = |this: &mut Self, a: usize, b: usize| -> NanBox {
            let a = a.min(size);
            let b = b.min(size).max(a);
            NanBox::handle(T::string(&mut this.realm, &units[a..b]).to_raw())
        };
        let (mut p, mut q) = (0usize, 0usize);
        while q < size {
            // The spec loop only execs at `q < size`.
            let found = match re.search_in_u16(units, q) {
                Ok(found) => found,
                // The shared budget ran out: fall back to one sticky attempt
                // per offset, each with its own budget, as the spec loop has.
                Err(()) => {
                    let mut x = q;
                    loop {
                        if x >= size {
                            break None;
                        }
                        if let Some(c) = re.captures_in_u16(units, x) {
                            break Some(c);
                        }
                        x = T::advance(units, x, unicode);
                    }
                }
            };
            let Some(c) = found.filter(|c| c.whole().0 < size) else {
                break;
            };
            let (at, end) = c.whole();
            let e = end.min(size);
            if e == p {
                // Only an empty match at `p` itself ends at `p`.
                q = T::advance(units, at, unicode);
                last = Some(c);
                continue;
            }
            parts.push(piece(self, p, at));
            if parts.len() == lim {
                self.legacy_record_spans(subject.clone(), &c.groups);
                return parts;
            }
            for g in 1..c.groups.len() {
                parts.push(match c.group(g) {
                    Some((a, b)) => piece(self, a, b),
                    None => NanBox::undefined(),
                });
                if parts.len() == lim {
                    self.legacy_record_spans(subject.clone(), &c.groups);
                    return parts;
                }
            }
            p = e;
            q = p;
            last = Some(c);
        }
        if let Some(c) = &last {
            self.legacy_record_spans(subject.clone(), &c.groups);
        }
        parts.push(piece(self, p, usize::MAX));
        parts
    }

    /// Records a successful match in the legacy match record: `subject`
    /// and the match's spans `m` (the whole match, then each group).
    #[cfg(feature = "regex")]
    pub(crate) fn legacy_record_spans(
        &mut self,
        subject: crate::realm::LegacySubject,
        m: &[Option<(usize, usize)>],
    ) {
        let mut groups: [Option<(usize, usize)>; 9] = [None; 9];
        for (g, span) in groups.iter_mut().zip(m.iter().skip(1)) {
            *g = *span;
        }
        let whole = m.first().copied().flatten().unwrap_or_default();
        // `lastParen` is the last group's capture (empty when that group did
        // not participate), not the last participating one's.
        let last_paren = if m.len() > 1 {
            m.last().copied().flatten()
        } else {
            None
        };
        self.realm
            .legacy_regexp_mut()
            .record_subject(subject, whole, groups, last_paren);
    }

    /// `RegExp.prototype[@@replace](string, replaceValue)`.
    fn regexp_symbol_replace(
        &mut self,
        rx: NanBox,
        string: NanBox,
        replace: NanBox,
    ) -> Result<NanBox, ExecError> {
        match self.regexp_symbol_replace_steps(rx, string, replace, false)? {
            crate::nbvm::ReplaceStep::Done(v) => Ok(v),
            crate::nbvm::ReplaceStep::Plan(_) => Err(ExecError::Unsupported("replace plan")),
        }
    }

    /// `String.prototype.replace` (`all`: `replaceAll`) of the string `o` with
    /// the RegExp object `search` and the callable `replace`, for a caller (the
    /// VM) that makes the replacer calls itself: the algorithm runs exactly as
    /// [`Self::call_method`] would run it, except that when it reaches the
    /// intrinsic `RegExp.prototype[@@replace]` and every match is a built-in
    /// one without named groups, it stops after collecting them — the point
    /// past which the only code it would run is `replace` itself and
    /// `ToString` of its results — and hands back the matches
    /// ([`crate::nbvm::ReplaceStep::Plan`]). Anything else runs to completion
    /// here ([`crate::nbvm::ReplaceStep::Done`]).
    #[cfg(feature = "regex")]
    pub(crate) fn string_replace_planned(
        &mut self,
        o: NanBox,
        search: NanBox,
        replace: NanBox,
        all: bool,
    ) -> Result<crate::nbvm::ReplaceStep, ExecError> {
        use crate::nbvm::ReplaceStep;
        let method = if all { "replaceAll" } else { "replace" };
        let Some(argh) = search
            .as_handle()
            .map(Handle::from_raw)
            .filter(|&h| self.realm.regexp_flags(h).is_some() || self.is_object_value(search))
        else {
            return Err(ExecError::Unsupported("replace plan of a non-object"));
        };
        // A pristine RegExp: every read below lands on an intrinsic, so the
        // whole call is the matcher plus the splice.
        if self.regexp_pristine(
            argh,
            lean::NEED_EXEC | lean::NEED_REPLACE | if all { lean::NEED_MATCH } else { 0 },
        ) && let Some(step) = self.regexp_replace_pristine(argh, o, replace, all)?
        {
            return Ok(step);
        }
        // `replaceAll`: a RegExp `searchValue` must be global (`IsRegExp`,
        // then `Get(flags)` containing "g"), checked before `@@replace`.
        if all && self.try_is_regexp(search)? {
            let flags_v = self.read_member(argh, "flags")?;
            if matches!(flags_v.unpack(), Unpacked::Undefined | Unpacked::Null) {
                return Err(self.type_error(
                    "String.prototype.replaceAll called with a non-global RegExp argument",
                ));
            }
            let flags_s = self.coerce_to_string(flags_v)?;
            if !flags_s.contains('g') {
                return Err(self.type_error(
                    "String.prototype.replaceAll called with a non-global RegExp argument",
                ));
            }
        }
        // `GetMethod(searchValue, @@replace)`.
        let m = self.regexp_symbol_get(argh, "replace")?;
        if matches!(m.unpack(), Unpacked::Undefined | Unpacked::Null) {
            // No method: the string algorithm, without a second lookup.
            self.string_symbol_checked = true;
            let r = self.call_method(o, method, &[search, replace]);
            self.string_symbol_checked = false;
            return Ok(ReplaceStep::Done(r?.unwrap_or(NanBox::undefined())));
        }
        let Some(fh) = m
            .as_handle()
            .map(Handle::from_raw)
            .filter(|&fh| self.is_callable(fh))
        else {
            return Err(self.type_error("searchValue[Symbol.replace] is not a function"));
        };
        let intrinsic = self.realm.bound_native_at(fh).is_some_and(|(id, target)| {
            id == N_REGEXP_PROTO_FN
                && self.realm.string_leaf_bytes(target) == Some(b"replace".as_slice())
        }) && self.get_function_realm(fh) == self.cur_realm;
        if intrinsic {
            return self.regexp_symbol_replace_steps(search, o, replace, true);
        }
        Ok(ReplaceStep::Done(self.call_with_this(
            m,
            search,
            &[o, replace],
        )?))
    }

    /// [`Self::regexp_symbol_replace`]'s steps; with `plan`, stopping before
    /// the replacer calls when [`Self::string_replace_planned`] may.
    fn regexp_symbol_replace_steps(
        &mut self,
        rx: NanBox,
        string: NanBox,
        replace: NanBox,
        plan: bool,
    ) -> Result<crate::nbvm::ReplaceStep, ExecError> {
        #[cfg(not(feature = "regex"))]
        let _ = plan;
        if !self.is_object_value(rx) {
            return Err(self.type_error("RegExp.prototype[Symbol.replace] called on a non-object"));
        }
        let h = rx.as_handle().map(Handle::from_raw).unwrap();
        // `ToString(string)` (the identity on a string), as the lossless
        // subject value passed to every `RegExpExec`, and its code units —
        // shared with those execs through the subject memo, so a long subject
        // is transcoded once rather than once here and again by the first exec.
        let (str_v, units_rc) = self.subject_units_cached(string)?;
        let units: &[u16] = &units_rc;
        let func_replace = replace
            .as_handle()
            .map(Handle::from_raw)
            .is_some_and(|fh| self.is_callable(fh));
        // The template as WTF-8: a lone surrogate in it must survive.
        let repl_str = if func_replace {
            Vec::new()
        } else {
            self.coerce_to_string_bytes(replace)?
        };
        let flags = self.regexp_read_flags(h)?;
        let global = flags.contains('g');
        let unicode = flags.contains('u') || flags.contains('v');
        if global {
            self.last_index_put(h, 0)?;
        }
        // Collect all matches first (so user `exec` runs in the spec order).
        let mut results: Vec<ExecOutcome> = Vec::new();
        // A global regexp whose `exec` is provably the intrinsic one, with a
        // plain `lastIndex`: the whole collection loop below runs no user code,
        // so it is done in one pass over the subject (see
        // `builtin_global_matches`).
        #[cfg(feature = "regex")]
        if global
            && let Some((re, spans, has_indices)) =
                self.builtin_global_matches(rx, h, units, unicode)
        {
            let stride = re.group_count() + 1;
            if let Some(last) = spans.rchunks(stride).next() {
                let caps = crate::regex::Captures {
                    groups: last.to_vec(),
                };
                self.update_legacy_regexp(&units_rc, &caps);
            }
            if plan && func_replace && re.group_names().is_empty() {
                return Ok(crate::nbvm::ReplaceStep::Plan(crate::nbvm::ReplacePlan {
                    subject: str_v,
                    text: crate::nbvm::PlanText::Units(units_rc.clone()),
                    stride,
                    spans,
                    #[cfg(feature = "regex")]
                    named: None,
                }));
            }
            results = spans
                .chunks(stride)
                .map(|g| {
                    ExecOutcome::Match(RegexMatch {
                        units: units_rc.clone(),
                        input: str_v,
                        caps: crate::regex::Captures { groups: g.to_vec() },
                        re: re.clone(),
                        has_indices,
                    })
                })
                .collect();
            return self.regexp_replace_build(
                results,
                func_replace,
                replace,
                &repl_str,
                str_v,
                units,
            );
        }
        // Once `Get(rx, "exec")` is proven to read the intrinsic `exec` from a
        // data property, with a plain `lastIndex`, nothing left in this loop
        // can run user code (each result is a built-in match, and `lastIndex`
        // holds a number): every later `Get` would read the same value
        // unobservably and every `RegExpExec` is `RegExpBuiltinExec` on the
        // already-converted subject. Only the last match's legacy record is
        // observable then, so it is recorded once, after the loop.
        #[cfg(feature = "regex")]
        let mut fast: Option<Handle> = None;
        loop {
            #[cfg(feature = "regex")]
            let result = match fast {
                Some(rh) => {
                    match self.regexp_builtin_match_on(rh, str_v, units_rc.clone(), false)? {
                        Some(m) => ExecOutcome::Match(m),
                        None => ExecOutcome::Null,
                    }
                }
                None => {
                    let (exec, proven) = self.regexp_exec_method(h)?;
                    match self
                        .builtin_exec_target(rx, exec)
                        .filter(|&rh| proven && !self.realm.regex_aux_last_index_defined(rh))
                    {
                        Some(rh) => {
                            fast = Some(rh);
                            match self.regexp_builtin_match_on(
                                rh,
                                str_v,
                                units_rc.clone(),
                                false,
                            )? {
                                Some(m) => ExecOutcome::Match(m),
                                None => ExecOutcome::Null,
                            }
                        }
                        None => self.regexp_exec_outcome_with(rx, h, str_v, exec)?,
                    }
                }
            };
            #[cfg(not(feature = "regex"))]
            let result = self.regexp_exec_outcome(rx, str_v)?;
            let empty = match &result {
                ExecOutcome::Null => break,
                #[cfg(feature = "regex")]
                ExecOutcome::Match(m) => {
                    let (a, b) = m.caps.whole();
                    a == b
                }
                ExecOutcome::Object(_) => false,
            };
            let object = match &result {
                ExecOutcome::Object(r) => Some(*r),
                _ => None,
            };
            results.push(result);
            if !global {
                break;
            }
            let empty = match object {
                Some(result) => {
                    let m0 = match result.as_handle().map(Handle::from_raw) {
                        Some(r) => self.get_own_fast(r, "0")?,
                        None => NanBox::undefined(),
                    };
                    self.coerce_to_string(m0)?.is_empty()
                }
                None => empty,
            };
            if empty {
                let li_v = self.read_member(h, "lastIndex")?;
                let li = self.last_index_to_length(li_v)?;
                let next = self.advance_string_index(units, li, unicode);
                self.set_prop_throwing(h, "lastIndex", NanBox::number(next as f64))?;
            }
        }
        #[cfg(feature = "regex")]
        if fast.is_some()
            && let Some(ExecOutcome::Match(m)) =
                results.iter().rfind(|r| matches!(r, ExecOutcome::Match(_)))
        {
            self.update_legacy_regexp(&m.units, &m.caps);
        }
        // Every match is a built-in one without named groups: the rest is
        // the replacer calls, which the planning caller makes itself.
        #[cfg(feature = "regex")]
        if plan
            && func_replace
            && results.iter().all(|r| match r {
                ExecOutcome::Null => true,
                ExecOutcome::Match(m) => m.re.group_names().is_empty(),
                ExecOutcome::Object(_) => false,
            })
        {
            let mut stride = 0;
            let mut spans = Vec::new();
            for r in &results {
                if let ExecOutcome::Match(m) = r {
                    stride = m.caps.groups.len();
                    spans.extend_from_slice(&m.caps.groups);
                }
            }
            return Ok(crate::nbvm::ReplaceStep::Plan(crate::nbvm::ReplacePlan {
                subject: str_v,
                text: crate::nbvm::PlanText::Units(units_rc.clone()),
                stride,
                spans,
                #[cfg(feature = "regex")]
                named: None,
            }));
        }
        self.regexp_replace_build(results, func_replace, replace, &repl_str, str_v, units)
    }

    /// `RegExp.prototype[@@replace]` steps 14–15: the output string built from
    /// the collected `results` over the subject `str_v` (code units `units`).
    ///
    /// Runs under a root scope over the replacer, the subject and the result
    /// objects a user `exec` returned, so a replacer function (called through
    /// `call_cb`) may collect (see `host_roots`).
    fn regexp_replace_build(
        &mut self,
        results: Vec<ExecOutcome>,
        func_replace: bool,
        replace: NanBox,
        repl_str: &[u8],
        str_v: NanBox,
        units: &[u16],
    ) -> Result<crate::nbvm::ReplaceStep, ExecError> {
        let mut sc = self.root_scope(&[replace, str_v]);
        for r in &results {
            if let ExecOutcome::Object(v) = r {
                sc.hold(*v);
            }
        }
        sc.regexp_replace_build_in(results, func_replace, replace, repl_str, str_v, units)
    }

    /// [`Self::regexp_replace_build`] inside its root scope.
    fn regexp_replace_build_in(
        &mut self,
        results: Vec<ExecOutcome>,
        func_replace: bool,
        replace: NanBox,
        repl_str: &[u8],
        str_v: NanBox,
        units: &[u16],
    ) -> Result<crate::nbvm::ReplaceStep, ExecError> {
        let length = units.len();
        let mut accumulated: Vec<u8> = Vec::new();
        let mut next_source_position = 0usize;
        for result in results {
            let result = match result {
                ExecOutcome::Null => continue,
                ExecOutcome::Object(r) => r,
                #[cfg(feature = "regex")]
                ExecOutcome::Match(m) if func_replace => {
                    // `replace(matched, ...captures, position, S, groups?)`, its
                    // arguments made straight from the match's code units and
                    // its result appended without an intermediate copy.
                    let (pos, end) = m.caps.whole();
                    let pos = pos.min(length);
                    let mut call_args: Vec<NanBox> = Vec::with_capacity(m.caps.groups.len() + 3);
                    for g in &m.caps.groups {
                        call_args.push(match *g {
                            Some((a, b)) => self.units_str(&m.units, a, b),
                            None => NanBox::undefined(),
                        });
                    }
                    call_args.push(NanBox::number(pos as f64));
                    call_args.push(str_v);
                    let named = self.regex_groups_object(&m.units, &m.caps, &m.re);
                    if !named.is_undefined() {
                        call_args.push(named);
                    }
                    let r = self.call_cb(replace, NanBox::undefined(), &call_args)?;
                    // `ToString(replValue)` runs for every result; only a match at
                    // or past the next source position is spliced in.
                    if pos >= next_source_position {
                        append_units(&mut accumulated, &units[next_source_position..pos]);
                        self.append_to_string_bytes(&mut accumulated, r)?;
                        next_source_position = pos + (end - m.caps.whole().0);
                        if accumulated.len() > self.realm.limits.max_string_len {
                            let m = self.new_str("Invalid string length");
                            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                        }
                    } else {
                        self.coerce_to_string_bytes(r)?;
                    }
                    continue;
                }
                #[cfg(feature = "regex")]
                ExecOutcome::Match(m) => {
                    // The result array's own properties, read straight from the
                    // match: `length` is the group count, element 0 the match,
                    // `index` its start, `groups` the named-groups object.
                    let (pos, end) = m.caps.whole();
                    let matched_units = &m.units[pos..end];
                    let captures: Vec<Option<Vec<u8>>> = m
                        .caps
                        .groups
                        .iter()
                        .skip(1)
                        .map(|g| g.map(|(a, b)| u16_slice(&m.units, a, b)))
                        .collect();
                    let named = self.regex_groups_object(&m.units, &m.caps, &m.re);
                    let replacement = self.regexp_replacement(
                        func_replace,
                        replace,
                        repl_str,
                        matched_units,
                        units,
                        pos.min(length),
                        &captures,
                        named,
                        str_v,
                    )?;
                    let pos = pos.min(length);
                    if pos >= next_source_position {
                        crate::wtf8::append_utf16(
                            &mut accumulated,
                            units_range(units, next_source_position, pos),
                        );
                        crate::wtf8::append(&mut accumulated, &replacement);
                        next_source_position = pos + matched_units.len();
                        if accumulated.len() > self.realm.limits.max_string_len {
                            let m = self.new_str("Invalid string length");
                            return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                        }
                    }
                    continue;
                }
            };
            let Some(rh) = result.as_handle().map(Handle::from_raw) else {
                continue;
            };
            let n_v = self.get_own_fast(rh, "length")?;
            let n_captures =
                (self.coerce_to_integer_or_infinity(n_v)?.max(0.0) as usize).saturating_sub(1);
            let matched_v = self.get_own_fast(rh, "0")?;
            let (_, matched_units) = self.subject_units(matched_v)?;
            let m_len = matched_units.len();
            let pos_v = self.get_own_fast(rh, "index")?;
            let pos = (self.coerce_to_integer_or_infinity(pos_v)?.max(0.0) as usize).min(length);
            // Collect captures.
            // Captures are carried as WTF-8 bytes, not `String`: a capture can be a
            // lone surrogate (`/./g` matches each half of an astral pair), and a
            // `String` round-trip folds it to U+FFFD.
            // `length` comes from a user `exec` result, so it may be anything up
            // to 2^53-1: bound it by the array-length limit (the captures become
            // a replacer's argument list) and never pre-size from it.
            if n_captures > self.realm.limits.max_array_len {
                let m = self.new_str("Invalid array length");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            let mut captures: Vec<Option<Vec<u8>>> = Vec::with_capacity(n_captures.min(64));
            for i in 1..=n_captures {
                let cap = self.get_own_fast(rh, &alloc::format!("{i}"))?;
                if matches!(cap.unpack(), Unpacked::Undefined) {
                    captures.push(None);
                } else {
                    captures.push(Some(self.coerce_to_string_bytes(cap)?));
                }
            }
            let named = self.get_own_fast(rh, "groups")?;
            let replacement = self.regexp_replacement(
                func_replace,
                replace,
                repl_str,
                &matched_units,
                units,
                pos,
                &captures,
                named,
                str_v,
            )?;
            // If position >= next_source_position, append S[next..pos] then the
            // replacement and advance next to pos + m_len.
            if pos >= next_source_position {
                crate::wtf8::append_utf16(
                    &mut accumulated,
                    units_range(units, next_source_position, pos),
                );
                crate::wtf8::append(&mut accumulated, &replacement);
                next_source_position = pos + m_len;
                if accumulated.len() > self.realm.limits.max_string_len {
                    let m = self.new_str("Invalid string length");
                    return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
                }
            }
        }
        if next_source_position < length {
            crate::wtf8::append_utf16(
                &mut accumulated,
                units_range(units, next_source_position, usize::MAX),
            );
        }
        Ok(crate::nbvm::ReplaceStep::Done(
            self.new_str_bytes(accumulated),
        ))
    }

    /// The replacement text for one `@@replace` match: `replace(matched,
    /// ...captures, position, S, groups?)` for a function, else
    /// `GetSubstitution` over the template `repl_str`.
    #[allow(clippy::too_many_arguments)]
    fn regexp_replacement(
        &mut self,
        func_replace: bool,
        replace: NanBox,
        repl_str: &[u8],
        matched_units: &[u16],
        units: &[u16],
        pos: usize,
        captures: &[Option<Vec<u8>>],
        named: NanBox,
        str_v: NanBox,
    ) -> Result<Vec<u8>, ExecError> {
        if func_replace {
            // Call(replace, undefined, [matched, ...captures, position, S, groups?]).
            let mut call_args: Vec<NanBox> = Vec::with_capacity(captures.len() + 4);
            call_args.push(self.new_str_bytes(crate::wtf8::from_utf16(matched_units)));
            for c in captures {
                call_args.push(match c {
                    Some(cs) => self.new_str_bytes(cs.clone()),
                    None => NanBox::undefined(),
                });
            }
            call_args.push(NanBox::number(pos as f64));
            call_args.push(str_v);
            if !matches!(named.unpack(), Unpacked::Undefined) {
                call_args.push(named);
            }
            // (From `regexp_replace_build`'s root scope.)
            let r = self.call_cb(replace, NanBox::undefined(), &call_args)?;
            self.coerce_to_string_bytes(r)
        } else {
            // ES2018 named captures: a non-undefined `groups` is `ToObject`'d
            // before substitution (`groups: null` therefore throws a TypeError).
            let named_obj = if matches!(named.unpack(), Unpacked::Undefined) {
                named
            } else {
                let obj = self.require_object_coercible_to_object(named, "GetSubstitution")?;
                NanBox::handle(obj.to_raw())
            };
            self.get_substitution(matched_units, units, pos, captures, named_obj, repl_str)
        }
    }

    /// `GetSubstitution(matched, str, position, captures, namedCaptures, replacement)`
    /// — expands `$$`, `$&`, `$\``, `$'`, `$n`, `$nn`, and `$<name>` in the
    /// replacement template. Indices are code-unit positions into `str_units`.
    fn get_substitution(
        &mut self,
        matched_units: &[u16],
        str_units: &[u16],
        position: usize,
        captures: &[Option<Vec<u8>>],
        named: NanBox,
        replacement: &[u8],
    ) -> Result<Vec<u8>, ExecError> {
        let m_len = matched_units.len();
        let tail_pos = position + m_len;
        // Code points, not `char`s: the template may hold a lone surrogate.
        let t: Vec<u32> = crate::wtf8::code_points(replacement).collect();
        let is = |cp: u32, c: char| cp == c as u32;
        // WTF-8 bytes, not a `String`: `$&` and `$n` can expand to a lone
        // surrogate (`/./g` matches each half of an astral pair), which a
        // `String` cannot hold and would fold to U+FFFD.
        let mut out: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < t.len() {
            // `$&`/`` $` ``/`$'`/`$n` each splice in a whole subject-sized run, so a
            // template of `$1`s over a large subject multiplies without bound. Stop
            // at the engine's string ceiling with the same `RangeError` a runaway
            // concatenation raises, rather than letting the allocator abort.
            if out.len() > self.realm.limits.max_string_len {
                let m = self.new_str("Invalid string length");
                return Err(ExecError::Throw(self.make_error(N_RANGE_ERROR, Some(m))));
            }
            if is(t[i], '$') && i + 1 < t.len() {
                let c = char::from_u32(t[i + 1]).unwrap_or('\u{FFFD}');
                match c {
                    '$' => {
                        out.push(b'$');
                        i += 2;
                        continue;
                    }
                    '&' => {
                        crate::wtf8::append(&mut out, &crate::wtf8::from_utf16(matched_units));
                        i += 2;
                        continue;
                    }
                    '`' => {
                        crate::wtf8::append_utf16(&mut out, units_range(str_units, 0, position));
                        i += 2;
                        continue;
                    }
                    '\'' => {
                        crate::wtf8::append_utf16(
                            &mut out,
                            units_range(str_units, tail_pos, usize::MAX),
                        );
                        i += 2;
                        continue;
                    }
                    '<' => {
                        // `$<name>` named-capture reference. With no named
                        // captures it is a literal `$<`.
                        if matches!(named.unpack(), Unpacked::Undefined) {
                            out.push(b'$');
                            i += 1;
                            continue;
                        }
                        if let Some(close) = t[i + 2..].iter().position(|&ch| is(ch, '>')) {
                            let name: String = t[i + 2..i + 2 + close]
                                .iter()
                                .map(|&cp| char::from_u32(cp).unwrap_or('\u{FFFD}'))
                                .collect();
                            if let Some(nh) = named.as_handle().map(Handle::from_raw) {
                                let v = self.read_member(nh, &name)?;
                                if !matches!(v.unpack(), Unpacked::Undefined) {
                                    let vs = self.coerce_to_string_bytes(v)?;
                                    crate::wtf8::append(&mut out, &vs);
                                }
                            }
                            i += 2 + close + 1;
                            continue;
                        }
                        out.push(b'$');
                        i += 1;
                        continue;
                    }
                    '0'..='9' => {
                        // `$n` or `$nn` (1..=99). Prefer two digits when valid.
                        let d1 = c as usize - '0' as usize;
                        let two = if i + 2 < t.len() && (0x30..=0x39).contains(&t[i + 2]) {
                            Some(d1 * 10 + (t[i + 2] as usize - '0' as usize))
                        } else {
                            None
                        };
                        let n = captures.len();
                        if let Some(two_n) = two
                            && two_n >= 1
                            && two_n <= n
                        {
                            if let Some(Some(cs)) = captures.get(two_n - 1) {
                                crate::wtf8::append(&mut out, cs);
                            }
                            i += 3;
                            continue;
                        }
                        if d1 >= 1 && d1 <= n {
                            if let Some(Some(cs)) = captures.get(d1 - 1) {
                                crate::wtf8::append(&mut out, cs);
                            }
                            i += 2;
                            continue;
                        }
                        // Not a valid group reference: literal `$`.
                        out.push(b'$');
                        i += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            // (`append`, so a literal low surrogate after a `$&` ending in a
            // high one forms the pair.)
            let mut lit = Vec::with_capacity(4);
            crate::wtf8::encode_code_point(t[i], &mut lit);
            crate::wtf8::append(&mut out, &lit);
            i += 1;
        }
        Ok(out)
    }
}

/// `EscapeRegExpPattern` (a faithful subset): escapes `/` and line terminators so
/// the result is a valid pattern between two `/` delimiters and re-parses to the
/// same source. Other characters are passed through unchanged.
#[cfg(feature = "regex")]
fn escape_regexp_source(source: &[u8]) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::with_capacity(source.len());
    // WTF-8 code points, not `char`s: the pattern may hold a lone surrogate,
    // which `source` must reproduce verbatim (it is none of the escaped cases).
    let cps: Vec<u32> = crate::wtf8::code_points(source).collect();
    let mut i = 0;
    // A `/` inside a character class cannot end the literal, so it is left alone
    // (`new RegExp("[/]").source` is `[/]`, not `[\/]`). Only an unescaped `/`
    // outside a class needs the backslash.
    let mut in_class = false;
    while i < cps.len() {
        match cps[i] {
            0x5C => {
                // Keep an existing escape as-is (don't double it) — except that a
                // LineTerminator may never appear literally in `source`, even
                // behind a backslash: `RegExp("\\\n").source` is `\n`.
                out.push(b'\\');
                if i + 1 < cps.len() {
                    match cps[i + 1] {
                        0x0A => out.push(b'n'),
                        0x0D => out.push(b'r'),
                        0x2028 => out.extend_from_slice(b"u2028"),
                        0x2029 => out.extend_from_slice(b"u2029"),
                        cp => crate::wtf8::encode_code_point(cp, &mut out),
                    }
                    i += 2;
                    continue;
                }
            }
            0x5B => {
                in_class = true;
                out.push(b'[');
            }
            0x5D => {
                in_class = false;
                out.push(b']');
            }
            0x2F if !in_class => out.extend_from_slice(b"\\/"),
            0x0A => out.extend_from_slice(b"\\n"),
            0x0D => out.extend_from_slice(b"\\r"),
            0x2028 => out.extend_from_slice(b"\\u2028"),
            0x2029 => out.extend_from_slice(b"\\u2029"),
            cp => crate::wtf8::encode_code_point(cp, &mut out),
        }
        i += 1;
    }
    out
}

#[cfg(not(feature = "regex"))]
fn escape_regexp_source(source: &[u8]) -> alloc::vec::Vec<u8> {
    source.to_vec()
}

/// The UTF-16 code units of WTF-8 `bytes` (an ASCII string widens byte by byte).
/// A subject's code units as the one-step operations read them: UTF-16
/// code units, or the bytes of an all-ASCII subject (see
/// [`crate::regex::Unit`]).
#[cfg(feature = "regex")]
pub(crate) trait SubjectUnits: crate::regex::Unit {
    /// The run as a new string.
    fn string(realm: &mut Realm, run: &[Self]) -> Handle;
    /// `AdvanceStringIndex(S, i, unicode)`.
    fn advance(units: &[Self], i: usize, unicode: bool) -> usize;
}

#[cfg(feature = "regex")]
impl SubjectUnits for u16 {
    fn string(realm: &mut Realm, run: &[u16]) -> Handle {
        realm.new_string_units(run)
    }
    fn advance(units: &[u16], i: usize, unicode: bool) -> usize {
        advance_index_u16(units, i, unicode)
    }
}

#[cfg(feature = "regex")]
impl SubjectUnits for u8 {
    fn string(realm: &mut Realm, run: &[u8]) -> Handle {
        realm.new_string_ascii(run)
    }
    fn advance(_: &[u8], i: usize, _: bool) -> usize {
        i + 1
    }
}

/// `ToUint32(n)` of a number: 0 for a non-finite value, else the integer
/// toward zero reduced modulo 2^32 (computed inline: the no-`std` build has
/// no `Realm::to_uint32`).
fn to_uint32(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    let two32 = 4_294_967_296.0_f64;
    let t = crate::common::FloatExt::trunc(n); // toward zero, unsaturated
    let m = t % two32;
    let m = if m < 0.0 { m + two32 } else { m };
    m as u32
}

fn utf16_units_into(bytes: &[u8], out: &mut Vec<u16>) {
    if bytes.is_ascii() {
        out.extend(bytes.iter().map(|&b| u16::from(b)));
    } else {
        out.extend(crate::wtf8::utf16_units(bytes));
    }
}

/// What [`Interp::builtin_global_matches`] collects: the program, every
/// match's spans (`group_count() + 1` each) and whether the RegExp has `d`.
#[cfg(feature = "regex")]
pub(crate) type GlobalMatches = (
    alloc::rc::Rc<crate::regex::Regex>,
    Vec<Option<(usize, usize)>>,
    bool,
);

/// A `RegExpBuiltinExec` match before its result array is built (see
/// [`Interp::regexp_builtin_match`]).
#[cfg(feature = "regex")]
pub(crate) struct RegexMatch {
    /// The subject's code units.
    pub(crate) units: alloc::rc::Rc<Vec<u16>>,
    /// The subject string (the array's `input`).
    pub(crate) input: NanBox,
    pub(crate) caps: crate::regex::Captures,
    pub(crate) re: alloc::rc::Rc<crate::regex::Regex>,
    /// Whether the regex has the `d` flag (the array gets `indices`).
    pub(crate) has_indices: bool,
}

/// What `RegExpExec` produced: no match, a user `exec`'s result object, or a
/// built-in match not yet materialized as an array.
pub(crate) enum ExecOutcome {
    Null,
    Object(NanBox),
    #[cfg(feature = "regex")]
    Match(RegexMatch),
}

/// Appends the code units `units` to the WTF-8 buffer `out` (an ASCII run
/// byte for byte, anything else re-encoded, pairing surrogates across the
/// boundary).
#[cfg(feature = "regex")]
fn append_units(out: &mut Vec<u8>, units: &[u16]) {
    if units.iter().all(|&u| u < 0x80) {
        out.extend(units.iter().map(|&u| u as u8));
    } else {
        crate::wtf8::append(out, &crate::wtf8::from_utf16(units));
    }
}

/// `units[st..en]`, clamped like [`u16_slice`] (an end past the subject is
/// its end; a start past the end is empty).
fn units_range(units: &[u16], st: usize, en: usize) -> &[u16] {
    let st = st.min(units.len());
    let en = en.min(units.len()).max(st);
    &units[st..en]
}

/// The message of the `SyntaxError` for the invalid `/pattern/flags`, as
/// V8 words it: `Invalid flags supplied to RegExp constructor 'zz'`, or
/// `Invalid regular expression: /(/: Unterminated group` (the reason when
/// the engine's names one V8 has).
#[cfg(feature = "regex")]
pub(crate) fn regexp_syntax_message(pat: &str, flags: &str) -> String {
    let Err(e) = crate::regex::Regex::new(pat, flags) else {
        return alloc::format!("Invalid regular expression: /{pat}/{flags}");
    };
    let why = alloc::string::ToString::to_string(&e);
    let why = why
        .strip_prefix("invalid regular expression: ")
        .unwrap_or(&why);
    if why.starts_with("duplicate flag")
        || why.starts_with("unknown flag")
        || why.contains("`u` and `v`")
    {
        return alloc::format!("Invalid flags supplied to RegExp constructor '{flags}'");
    }
    let reason = [
        ("unterminated group name", "Invalid capture group name"),
        ("unterminated group", "Unterminated group"),
        ("unterminated look", "Unterminated group"),
        ("unterminated inline modifier group", "Unterminated group"),
        ("unexpected `)`", "Unmatched ')'"),
        ("nothing to repeat", "Nothing to repeat"),
        (
            "range out of order (low",
            "Range out of order in character class",
        ),
        (
            "class set range out of order",
            "Range out of order in character class",
        ),
        (
            "quantifier range out of order",
            "numbers out of order in {} quantifier",
        ),
        (
            "unterminated character class",
            "Unterminated character class",
        ),
        ("trailing backslash", "\\ at end of pattern"),
        ("lone `{`", "Lone quantifier brackets"),
        ("invalid group extension", "Invalid group"),
        ("invalid identity escape", "Invalid escape"),
        ("invalid decimal escape", "Invalid decimal escape"),
        ("invalid class set escape", "Invalid escape"),
        ("backreference to nonexistent group", "Invalid escape"),
        (
            "unescaped reserved character in class set",
            "Invalid character in character class",
        ),
        (
            "reserved double punctuator in class set",
            "Invalid character in character class",
        ),
        ("`\\u{", "Invalid Unicode escape"),
        ("not a valid code point", "Invalid Unicode escape"),
        ("property escape", "Invalid property name"),
        (
            "duplicate capture group name",
            "Duplicate capture group name",
        ),
        ("capture group name", "Invalid capture group name"),
        (
            "named backreference to undefined group",
            "Invalid named capture referenced",
        ),
    ]
    .iter()
    .find(|(k, _)| why.contains(k))
    .map(|(_, r)| *r);
    match reason {
        Some(r) => alloc::format!("Invalid regular expression: /{pat}/{flags}: {r}"),
        None => alloc::format!("Invalid regular expression: /{pat}/{flags}"),
    }
}
