//! Text for engine error messages: what a property key or a call's callee
//! looks like to the reader of `TypeError: Cannot read properties of
//! undefined (reading 'x')` or `TypeError: u is not a function`. Messages
//! are not specified; these only ever render a value that converts to a
//! string without running code (a primitive), and never change which error
//! is thrown.

use super::{Handle, NanBox, Realm};
use alloc::string::String;

/// The most characters of a key a message quotes.
const KEY_TEXT_MAX: usize = 100;

impl Realm {
    /// `key` as a message quotes it: a string's text, a symbol's
    /// `Symbol(description)`, any other primitive's `ToString`; `None` for an
    /// object (converting it could run code).
    #[must_use]
    pub fn message_key_text(&self, key: NanBox) -> Option<String> {
        let text = match key.as_handle().map(Handle::from_raw) {
            Some(h) => {
                if let Some((desc, _)) = self.symbol_at(h) {
                    alloc::format!("Symbol({desc})")
                } else {
                    self.string_value(h)?
                }
            }
            None => self.to_display_string(key),
        };
        Some(match text.char_indices().nth(KEY_TEXT_MAX) {
            Some((i, _)) => alloc::format!("{}...", &text[..i]),
            None => text,
        })
    }

    /// `v` as V8 describes a value in a message that has no expression to
    /// name (`number 1 is not a function`, `object is not iterable …`): a
    /// Number's, a string's (quoted) and a boolean's type and value,
    /// `undefined`, `object null`, else the type alone (`object`,
    /// `function`, `symbol`, `bigint`).
    #[must_use]
    pub fn message_value_desc(&self, v: NanBox) -> String {
        use crate::nanbox::Unpacked;
        match v.unpack() {
            Unpacked::Undefined => String::from("undefined"),
            Unpacked::Null => String::from("object null"),
            Unpacked::Bool(b) => alloc::format!("boolean {b}"),
            Unpacked::Number(n) => {
                alloc::format!("number {}", super::js_number_string(n))
            }
            _ => match self.type_of_value(v) {
                "string" => alloc::format!(
                    "string \"{}\"",
                    self.string_value(Handle::from_raw(v.as_handle().unwrap_or(0)))
                        .unwrap_or_default()
                ),
                t => String::from(t),
            },
        }
    }

    /// `<v> is not iterable (cannot read property Symbol(Symbol.iterator))`,
    /// V8's message for a value with no `@@iterator` method to call
    /// ([`message_value_desc`](Self::message_value_desc)); a compiled
    /// iteration names its expression instead (`crate::nbvm::msg_hint`).
    #[must_use]
    pub fn not_iterable_message(&self, v: NanBox) -> String {
        alloc::format!(
            "{} is not iterable (cannot read property Symbol(Symbol.iterator))",
            self.message_value_desc(v)
        )
    }

    /// `v` as V8 shows a value in a message without running code: a
    /// primitive as [`message_key_text`](Self::message_key_text) does, an
    /// array as `[object Array]`, a function as `function`, any other object
    /// as `#<C>` for the constructor `C` its prototype chain names (`#<Object>`,
    /// `#<Foo>`), `[object Object]` when none does.
    #[must_use]
    pub fn message_object_text(&self, v: NanBox) -> String {
        let Some(h) = v.as_handle().map(Handle::from_raw) else {
            return self.message_key_text(v).unwrap_or_default();
        };
        if self.symbol_at(h).is_some() || self.string_value(h).is_some() || self.is_bigint(h) {
            return self.message_key_text(v).unwrap_or_default();
        }
        if self.is_array(h) {
            return String::from("[object Array]");
        }
        if self.type_of_value(v) == "function" {
            // (A function's source text, as `Function.prototype.toString`
            // without running code: a built-in's `[native code]` form.)
            if let Some((id, _)) = self.vm_function(h)
                && let Some(Some(src)) = self.vm_fn_source.get(id as usize)
            {
                return String::from(&**src);
            }
            if self.native_at(h).is_some() {
                let name = self
                    .get_property(h, "name")
                    .and_then(|n| n.as_handle())
                    .and_then(|n| self.string_value(Handle::from_raw(n)))
                    .unwrap_or_default();
                return alloc::format!("function {name}() {{ [native code] }}");
            }
            return String::from("function");
        }
        match self.message_ctor_name(h) {
            Some(n) => alloc::format!("#<{n}>"),
            None => String::from("[object Object]"),
        }
    }

    /// The name of the constructor the first `constructor` data property
    /// on `h`'s prototype chain holds (`None`: none, or unnamed).
    #[must_use]
    pub fn message_ctor_name(&self, h: Handle) -> Option<String> {
        let mut cur = self.object_proto(h);
        for _ in 0..64 {
            let p = cur?;
            if let Some(c) = self.plain_own_data(p, "constructor") {
                return c
                    .as_handle()
                    .and_then(|c| self.get_property(Handle::from_raw(c), "name"))
                    .and_then(|n| n.as_handle())
                    .and_then(|n| self.string_value(Handle::from_raw(n)))
                    .filter(|n| !n.is_empty());
            }
            cur = self.object_proto(p);
        }
        None
    }

    /// `v`'s type with its article as V8's `Function.prototype.apply`
    /// message gives it (`an object`, `a number`, `null`).
    #[must_use]
    pub fn message_type_article(&self, v: NanBox) -> String {
        if v.is_null() {
            return String::from("null");
        }
        match self.type_of_value(v) {
            "object" | "function" => String::from("an object"),
            t => alloc::format!("a {t}"),
        }
    }

    /// `Iterator result <v> is not an object`, for the non-object `v` an
    /// iterator's `next` (or `return`, `throw`) returned.
    #[must_use]
    pub fn iter_result_message(&self, v: NanBox) -> String {
        alloc::format!(
            "Iterator result {} is not an object",
            self.message_key_text(v).unwrap_or_default()
        )
    }

    /// `Cannot read properties of null (reading 'k')` (or `set` … `setting`)
    /// for a nullish `recv` and the text of the key (see
    /// [`message_key_text`](Self::message_key_text); the key part is left out
    /// when there is none to show).
    #[must_use]
    pub fn nullish_access_message(recv: NanBox, key: Option<&str>, set: bool) -> String {
        let what = if recv.is_null() { "null" } else { "undefined" };
        let (verb, ing) = if set {
            ("set", "setting")
        } else {
            ("read", "reading")
        };
        match key {
            Some(k) => alloc::format!("Cannot {verb} properties of {what} ({ing} '{k}')"),
            None => alloc::format!("Cannot {verb} properties of {what}"),
        }
    }
}
