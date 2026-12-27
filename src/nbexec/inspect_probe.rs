//! Read-only probes of an object's internal slots for the host's
//! `util.inspect` (`src/host/inspect.rs` + `src/host/js/inspect.js`): which
//! builtin kind an object is (by its internal slot, not its prototype chain
//! or `Symbol.toStringTag`, so a subclass or a spoofed tag does not change
//! the answer), a primitive wrapper's value, and a live Map / Set
//! iterator's remaining items. None of them runs JS.

use alloc::vec::Vec;

use super::{
    ARGS_MARKER, BOUND_TARGET, DATA_VIEW_BUF, ERROR_DATA, GEN_COLL, GEN_CSTATE, GEN_DONE, Interp,
    N_AB_ACCESSOR, N_DATA_VIEW_ACCESSOR, N_REGEXP_ACCESSOR, N_SAB_ACCESSOR, N_TYPED_ARRAY_ACCESSOR,
    N_TYPED_ARRAY_TO_STRING_TAG, PRIM_WRAP, SHARED_ARRAY_BUFFER_BRAND, TYPED_ARRAY_KINDS,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;

impl Interp {
    /// The builtin kind of the object `v` by its internal slots: `"Array"`,
    /// `"Map"`, `"Set"`, `"WeakMap"`, `"WeakSet"`, `"Date"`, `"RegExp"`,
    /// `"Promise"`, a typed array's constructor name, `"DataView"`,
    /// `"ArrayBuffer"`, `"SharedArrayBuffer"`, `"Number"` / `"String"` /
    /// `"Boolean"` / `"Symbol"` / `"BigInt"` (wrappers), `"Error"`,
    /// `"Arguments"`, `"Map Iterator"` / `"Set Iterator"`, `"Proxy"`; `None`
    /// for an ordinary object or a primitive.
    #[must_use]
    pub(crate) fn inspect_kind(&self, v: NanBox) -> Option<&'static str> {
        let h = Handle::from_raw(v.as_handle()?);
        let realm = &self.realm;
        if realm.proxy_at(h).is_some() {
            return Some("Proxy");
        }
        if realm.is_array(h) {
            return Some("Array");
        }
        if let Some(is_set) = realm.collection_is_set(h) {
            let weak = realm.collection_is_weak(h);
            return Some(match (is_set, weak) {
                (true, false) => "Set",
                (true, true) => "WeakSet",
                (false, false) => "Map",
                (false, true) => "WeakMap",
            });
        }
        if realm.date_at(h).is_some() {
            return Some("Date");
        }
        if realm.regexp_flags(h).is_some() {
            return Some("RegExp");
        }
        if let Some(k) = realm.typed_kind(h) {
            return TYPED_ARRAY_KINDS.get(usize::from(k)).map(|&(n, _)| n);
        }
        if realm.promise_state(h).is_some() {
            return Some("Promise");
        }
        if !realm.is_object_cell(h) {
            return None;
        }
        if realm.has_own(h, DATA_VIEW_BUF) {
            return Some("DataView");
        }
        if self.array_buffer_bytes(h).is_some() {
            return Some(if realm.has_own(h, SHARED_ARRAY_BUFFER_BRAND) {
                "SharedArrayBuffer"
            } else {
                "ArrayBuffer"
            });
        }
        if realm.has_own(h, PRIM_WRAP) {
            let p = realm.get_property(h, PRIM_WRAP)?;
            return Some(self.wrapper_kind(p));
        }
        if realm.has_own(h, ERROR_DATA) {
            return Some("Error");
        }
        if realm.has_own(h, ARGS_MARKER) {
            return Some("Arguments");
        }
        if let Some(coll) = realm.get_property(h, GEN_COLL)
            && let Some(c) = coll.as_handle()
        {
            return Some(
                if realm.collection_is_set(Handle::from_raw(c)) == Some(true) {
                    "Set Iterator"
                } else {
                    "Map Iterator"
                },
            );
        }
        None
    }

    /// Whether `v` is a (sync or async) generator object, by its internal
    /// generator slot.
    #[must_use]
    pub(crate) fn is_generator_object(&self, v: NanBox) -> bool {
        v.as_handle().map(Handle::from_raw).is_some_and(|h| {
            self.realm.has_own(h, crate::nbvm::VM_GEN)
                || self.realm.has_own(h, crate::nbvm::VM_AGEN)
        })
    }

    /// Whether `v` is a module namespace object.
    #[must_use]
    pub(crate) fn is_module_namespace(&self, v: NanBox) -> bool {
        #[cfg(all(feature = "module", feature = "std"))]
        let found = v
            .as_handle()
            .is_some_and(|h| self.module_namespaces.contains_key(&h));
        // Without the module loader there are no namespace objects.
        #[cfg(not(all(feature = "module", feature = "std")))]
        let found = {
            let _ = v;
            false
        };
        found
    }

    /// Whether the function `v` is an async function / a generator function
    /// (`(async, generator)`; an async generator function is both), by its
    /// `[[Prototype]]` (the intrinsic its kind of definition links it to).
    pub(crate) fn function_flavour(&mut self, v: NanBox) -> (bool, bool) {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return (false, false);
        };
        if self.realm.type_of(h) != Some("function") {
            return (false, false);
        }
        let Some(p) = self.realm.object_proto(h) else {
            return (false, false);
        };
        let is = |q: Option<Handle>| q == Some(p);
        let ag = self.async_generator_function_prototype();
        let a = self.async_function_prototype();
        let g = self.generator_function_prototype();
        (is(a) || is(ag), is(g) || is(ag))
    }

    fn wrapper_kind(&self, p: NanBox) -> &'static str {
        if p.is_number() {
            return "Number";
        }
        if p.is_boolean() {
            return "Boolean";
        }
        match p
            .as_handle()
            .and_then(|r| self.realm.type_of(Handle::from_raw(r)))
        {
            Some("symbol") => "Symbol",
            Some("bigint") => "BigInt",
            _ => "String",
        }
    }

    /// The primitive a `Number` / `String` / `Boolean` / `Symbol` / `BigInt`
    /// wrapper object holds.
    #[must_use]
    pub(crate) fn inspect_boxed(&self, v: NanBox) -> Option<NanBox> {
        let h = Handle::from_raw(v.as_handle()?);
        if !self.realm.has_own(h, PRIM_WRAP) {
            return None;
        }
        self.realm.get_property(h, PRIM_WRAP)
    }

    /// The items a live Map / Set iterator has yet to yield, flattened, and
    /// whether they are key / value pairs (an `entries()` iterator): a fresh
    /// iterator previews the whole collection, a started one skips as many
    /// live entries as it has stepped over.
    #[must_use]
    pub(crate) fn inspect_iterator_preview(&self, v: NanBox) -> Option<(Vec<NanBox>, bool)> {
        let h = Handle::from_raw(v.as_handle()?);
        let coll = Handle::from_raw(self.realm.get_property(h, GEN_COLL)?.as_handle()?);
        let state = Handle::from_raw(self.realm.get_property(h, GEN_CSTATE)?.as_handle()?);
        let st = self.realm.array_elements(state)?;
        let kind = st.first().and_then(|k| k.as_number()).unwrap_or(1.0) as u8;
        let cursor = st.get(1).and_then(|c| c.as_number()).unwrap_or(0.0) as usize;
        let done = self
            .realm
            .get_property(h, GEN_DONE)
            .is_some_and(|d| self.realm.truthy(d));
        let is_set = self.realm.collection_is_set(coll) == Some(true);
        let mut out = Vec::new();
        if done {
            return Some((out, kind == 2));
        }
        for (k, val) in self
            .realm
            .collection_entries(coll)?
            .into_iter()
            .skip(cursor)
        {
            match kind {
                0 => out.push(k),
                2 => {
                    out.push(k);
                    out.push(if is_set { k } else { val });
                }
                _ => out.push(if is_set { k } else { val }),
            }
        }
        Some((out, kind == 2))
    }

    /// Whether the function `f` is one V8 gives own `arguments` and
    /// `caller`: an ordinary sloppy-mode one (a `new Function` body
    /// included), not bound.
    #[must_use]
    pub(crate) fn inspect_sloppy_fn(&self, f: Handle) -> bool {
        if self.realm.get_property(f, BOUND_TARGET).is_some() {
            return false;
        }
        self.realm.vm_function(f).is_some_and(|(vm_id, _)| {
            self.vm_table
                .as_ref()
                .and_then(|t| t.get(vm_id as usize))
                .is_some_and(|p| p.legacy)
        })
    }

    /// Whether `[[Get]]` of `key` on `h` reaches the intrinsic getter
    /// `class` (`"TypedArray"`, `"ArrayBuffer"`, `"SharedArrayBuffer"`,
    /// `"DataView"` or `"RegExp"`) has for it, so the read runs no script
    /// code; for a RegExp's `flags`, every flag getter that one reads too.
    #[must_use]
    pub(crate) fn inspect_getter_intact(&self, h: Handle, class: &str, key: &str) -> bool {
        let id = match class {
            "TypedArray" => N_TYPED_ARRAY_ACCESSOR,
            "ArrayBuffer" => N_AB_ACCESSOR,
            "SharedArrayBuffer" => N_SAB_ACCESSOR,
            "DataView" => N_DATA_VIEW_ACCESSOR,
            "RegExp" => N_REGEXP_ACCESSOR,
            _ => return false,
        };
        if !self.realm.builtin_accessor_intact(h, key, id) {
            return false;
        }
        class != "RegExp"
            || key != "flags"
            || [
                "hasIndices",
                "global",
                "ignoreCase",
                "multiline",
                "dotAll",
                "unicode",
                "unicodeSets",
                "sticky",
            ]
            .iter()
            .all(|k| self.realm.builtin_accessor_intact(h, k, id))
    }

    /// Whether `g` is the intrinsic `get %TypedArray%.prototype[Symbol.toStringTag]`
    /// (which reads the receiver's kind and runs no user code).
    #[must_use]
    pub(crate) fn is_typed_array_tag_getter(&self, g: NanBox) -> bool {
        g.as_handle().is_some_and(|r| {
            self.realm.native_at(Handle::from_raw(r)) == Some(N_TYPED_ARRAY_TO_STRING_TAG)
        })
    }

    /// The first `max` bytes a `BufferSource` `v` exposes (a copy).
    #[must_use]
    pub(crate) fn inspect_view_bytes(&self, v: NanBox, max: usize) -> Option<Vec<u8>> {
        let w = self.byte_window(v)?;
        let n = w.len.min(max);
        let bytes = self.realm.bytes_at(w.store)?;
        if let Some(plain) = bytes.plain() {
            return Some(plain.get(w.off..w.off + n).unwrap_or(&[]).to_vec());
        }
        bytes.to_vec(w.off, n)
    }

    /// The own `name` of the function `f` read without running code: its
    /// text when it is a string data property (a host function's declared
    /// name included), `Some(None)` for another value, `None` when it is an
    /// accessor or not found this way.
    #[must_use]
    pub(crate) fn inspect_fn_name(&self, f: Handle) -> Option<Option<alloc::string::String>> {
        let realm = &self.realm;
        if realm.accessor(f, "name").is_some() {
            return None;
        }
        if realm.has_own(f, "name") {
            let n = realm.get_property(f, "name")?;
            if realm.type_of_value(n) != "string" {
                return Some(None);
            }
            return Some(Some(realm.string_value(Handle::from_raw(n.as_handle()?))?));
        }
        if self.fn_meta_synthesizable(f, "name")
            && let Some(id) = realm.host_fn_at(f)
        {
            return Some(Some(alloc::string::String::from(self.host_fn_meta(id)?.0)));
        }
        None
    }
}
