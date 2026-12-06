//! Read-only probes of an object's internal slots for the host's
//! `util.inspect` (`src/host/inspect.rs` + `src/host/js/inspect.js`): which
//! builtin kind an object is (by its internal slot, not its prototype chain
//! or `Symbol.toStringTag`, so a subclass or a spoofed tag does not change
//! the answer), a primitive wrapper's value, and a live Map / Set
//! iterator's remaining items. None of them runs JS.

use alloc::vec::Vec;

use super::{
    ARGS_MARKER, DATA_VIEW_BUF, ERROR_DATA, GEN_COLL, GEN_CSTATE, GEN_DONE, Interp, PRIM_WRAP,
    SHARED_ARRAY_BUFFER_BRAND, TYPED_ARRAY_KINDS,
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
}
