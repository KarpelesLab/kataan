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
  // (A global the script defined before a deferred install keeps its own
  // value: src/host/lazy.rs.)
  if (Object.prototype.hasOwnProperty.call(g, 'DOMException')) return;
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
  var CONSTS = [
    'INDEX_SIZE_ERR', 1, 'DOMSTRING_SIZE_ERR', 2, 'HIERARCHY_REQUEST_ERR', 3,
    'WRONG_DOCUMENT_ERR', 4, 'INVALID_CHARACTER_ERR', 5, 'NO_DATA_ALLOWED_ERR', 6,
    'NO_MODIFICATION_ALLOWED_ERR', 7, 'NOT_FOUND_ERR', 8, 'NOT_SUPPORTED_ERR', 9,
    'INUSE_ATTRIBUTE_ERR', 10, 'INVALID_STATE_ERR', 11, 'SYNTAX_ERR', 12,
    'INVALID_MODIFICATION_ERR', 13, 'NAMESPACE_ERR', 14, 'INVALID_ACCESS_ERR', 15,
    'VALIDATION_ERR', 16, 'TYPE_MISMATCH_ERR', 17, 'SECURITY_ERR', 18,
    'NETWORK_ERR', 19, 'ABORT_ERR', 20, 'URL_MISMATCH_ERR', 21,
    'QUOTA_EXCEEDED_ERR', 22, 'TIMEOUT_ERR', 23, 'INVALID_NODE_TYPE_ERR', 24,
    'DATA_CLONE_ERR', 25
  ];
  for (var i = 0; i < CONSTS.length; i += 2) {
    Object.defineProperty(DOMException, CONSTS[i], { value: CONSTS[i + 1], enumerable: true });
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
    /// Installs `DOMException` (unless the global object has a property of
    /// that name — a deferred trigger counts, `super::lazy`) and returns the
    /// helpers.
    pub(crate) fn install(interp: &mut Interp) -> Bridge {
        let present = interp.with_ctx(|cx| {
            let g = cx.global();
            cx.has(g, "DOMException")
        });
        if !present {
            install_dom_exception(interp);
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

/// Defines the `DOMException` global (unconditionally).
pub(crate) fn install_dom_exception(interp: &mut Interp) {
    run_prelude(interp, "support", PRELUDE);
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
