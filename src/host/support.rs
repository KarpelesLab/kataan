//! Shared plumbing for the host-runtime modules: running a JS prelude at
//! install time, the `DOMException` global, and the byte helpers host code
//! uses to move bytes between Rust `Vec<u8>`s and JS `BufferSource`s.
//!
//! The byte helpers ([`Bridge`]) are thin wrappers over the embedding API's
//! byte access ([`Ctx::with_bytes`], [`Ctx::new_uint8_array`], ...): one
//! `memcpy` (or none, for an owned `Vec`) per crossing, and they read a
//! buffer's internal slots, so a script that patches `Uint8Array` or a view's
//! `byteOffset` getter does not change how host code reads its arguments.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use crate::parser::Parser;

/// Parses and runs `src` as a classic script on `interp`, returning its
/// completion value. The AST is leaked to `'static` (the interpreter keeps
/// references into the functions it defines) — a one-time install cost.
///
/// # Panics
/// If the prelude fails to parse or throws: preludes are engine-owned code.
pub(crate) fn run_prelude(interp: &mut Interp, what: &str, src: &str) -> NanBox {
    let program = match Parser::parse_program(src) {
        Ok(p) => p,
        Err(e) => panic!("kataan {what} prelude must parse: {e}"),
    };
    let leaked: &'static crate::ast::Program = Box::leak(Box::new(program));
    match interp.run(leaked) {
        Ok(v) => v,
        Err(e) => panic!("kataan {what} prelude must evaluate: {e:?}"),
    }
}

/// The `DOMException` global (installed only where it is absent).
const PRELUDE: &str = r#"
(function () {
  var g = globalThis;
  var CODES = {
    IndexSizeError: 1, HierarchyRequestError: 3, WrongDocumentError: 4,
    InvalidCharacterError: 5, NoModificationAllowedError: 7, NotFoundError: 8,
    NotSupportedError: 9, InvalidStateError: 11, SyntaxError: 12,
    InvalidModificationError: 13, NamespaceError: 14, InvalidAccessError: 15,
    TypeMismatchError: 17, SecurityError: 18, NetworkError: 19, AbortError: 20,
    URLMismatchError: 21, QuotaExceededError: 22, TimeoutError: 23,
    InvalidNodeTypeError: 24, DataCloneError: 25
  };
  class DOMException extends Error {
    constructor(message, name) {
      super(message === undefined ? '' : String(message));
      var n = name === undefined ? 'Error' : String(name);
      Object.defineProperty(this, 'name', { value: n, writable: true, configurable: true });
    }
    get code() { return CODES[this.name] || 0; }
  }
  Object.defineProperty(DOMException.prototype, Symbol.toStringTag,
    { value: 'DOMException', configurable: true });
  var names = Object.keys(CODES);
  for (var i = 0; i < names.length; i++) {
    var constName = names[i].replace(/([a-z])([A-Z])/g, '$1_$2').toUpperCase()
      .replace(/_ERROR$/, '_ERR');
    Object.defineProperty(DOMException, constName, { value: CODES[names[i]], enumerable: true });
  }
  Object.defineProperty(g, 'DOMException',
    { value: DOMException, writable: true, configurable: true });
})()
"#;

/// Host-side byte helpers over the embedding API's byte access. Zero-sized
/// and `Copy`, so host closures capture their own copy.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bridge;

impl Bridge {
    /// Installs `DOMException` (if absent) and returns the helpers.
    pub(crate) fn install(interp: &mut Interp) -> Bridge {
        let present = interp.global_object().is_some_and(|g| {
            interp
                .realm()
                .get_property(g, "DOMException")
                .is_some_and(|v| !v.is_undefined())
        });
        if !present {
            run_prelude(interp, "support", PRELUDE);
        }
        Bridge
    }

    /// A copy of the bytes of a `BufferSource` (an `ArrayBuffer`,
    /// `SharedArrayBuffer`, typed array or `DataView` — the viewed window
    /// only), or `None` if `v` is not one.
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    pub(crate) fn try_bytes(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Vec<u8>>, NanBox> {
        Ok(cx.copy_bytes(v))
    }

    /// Like [`try_bytes`](Self::try_bytes) but a non-`BufferSource` is a
    /// `TypeError` naming `what`.
    pub(crate) fn bytes(self, cx: &mut Ctx<'_>, v: NanBox, what: &str) -> Result<Vec<u8>, NanBox> {
        match self.try_bytes(cx, v)? {
            Some(b) => Ok(b),
            None => Err(cx.type_error(&alloc::format!(
                "{what} must be an ArrayBuffer, TypedArray or DataView"
            ))),
        }
    }

    /// A fresh `Uint8Array` holding a copy of `bytes` (host code that owns
    /// a `Vec` moves it in with [`Ctx::new_uint8_array`] instead).
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    pub(crate) fn u8array(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> Result<NanBox, NanBox> {
        Ok(cx.new_uint8_array(bytes))
    }

    /// A fresh `ArrayBuffer` holding a copy of `bytes`.
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    pub(crate) fn array_buffer(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> Result<NanBox, NanBox> {
        Ok(cx.new_array_buffer(bytes))
    }
}

/// Decodes standard or URL-safe base64, padded or not; `None` on bad input
/// (`data:` URLs).
pub(crate) fn b64_decode(input: &str) -> Option<Vec<u8>> {
    let mut acc = 0u32;
    let mut nbits = 0u32;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for c in input.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
            acc &= (1 << nbits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn base64_decode() {
        assert_eq!(b64_decode("SGVsbG8=").unwrap(), b"Hello".to_vec());
        assert_eq!(b64_decode("_-8").unwrap(), vec![0xff, 0xef]);
        assert_eq!(b64_decode("a*"), None);
    }
}
