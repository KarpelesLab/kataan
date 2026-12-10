//! Shared plumbing for the host-runtime modules: running a JS prelude at
//! install time, the `DOMException` global, and [`bytes_arg`].
//!
//! Host code moves bytes with the embedding API's byte access
//! ([`Ctx::with_bytes`], [`Ctx::copy_bytes`], [`Ctx::new_uint8_array`], ...):
//! one `memcpy` (or none, for an owned `Vec`) per crossing, reading a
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
/// Installed from inside a host call (a deferred group's trigger,
/// `super::lazy`), the run collects garbage when the call qualifies
/// (`Interp::run_rooted`): the callers' Rust frames, all the way out to the
/// host function, then hold no heap value across it but those in `keep` or
/// rooted otherwise (persistent handles, `Ctx::holding`). Elsewhere it is
/// the plain run, with `keep` still rooted: run from no host call at all (an
/// installer called straight from Rust, as a worker thread's
/// `super::install_all`), that is the outermost run, which collects.
/// [`run_prelude_unrooted`] never collects as a nested run.
///
/// # Panics
/// If the prelude fails to parse or throws: preludes are engine-owned code.
pub(crate) fn run_prelude(interp: &mut Interp, what: &str, src: &str, keep: &[NanBox]) -> NanBox {
    prelude_run(interp, what, src, Some(keep))
}

/// [`run_prelude`] for a caller that cannot vouch for the frames below it
/// (a prelude loaded on first use from wherever that is): nested in a host
/// call or a VM activation, the run never collects. With neither below it,
/// it is the outermost run and collects as such: a caller that may be
/// called there roots what it holds (`Ctx::holding`).
pub(crate) fn run_prelude_unrooted(interp: &mut Interp, what: &str, src: &str) -> NanBox {
    prelude_run(interp, what, src, None)
}

/// [`run_prelude`], rooted with `keep` when given.
fn prelude_run(interp: &mut Interp, what: &str, src: &str, keep: Option<&[NanBox]>) -> NanBox {
    let program = match Parser::parse_program(src) {
        Ok(p) => p,
        Err(e) => panic!("kataan {what} prelude must parse: {e}"),
    };
    let leaked: &'static crate::ast::Program = Box::leak(Box::new(program));
    // (A script name set for the run to come is kept for it.)
    let pending = interp.script_origin.take();
    interp.set_script_origin(
        &alloc::format!("node:internal/{what}"),
        crate::nbvm::srcpos::OriginKind::Internal,
    );
    let r = match keep {
        Some(keep) => interp.run_rooted(leaked, keep),
        None => interp.run(leaked),
    };
    interp.script_origin = pending;
    match r {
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
  // (As Node's: `name`, `message` and `code` are prototype getters over
  // private state, so an instance's only own key is its `stack` — and a
  // `cause` from the options bag.)
  // (Its brand check, for `util.inspect` to name an instance whose
  // prototype is gone as V8 still does: 'DOMException', 'Object' for one a
  // subclass made, '' for no instance — `DOM_BRAND_SLOT`.)
  var isDOMException;
  class DOMException extends Error {
    #name;
    #message;
    #direct;
    static {
      isDOMException = function (o) {
        if (o === null || typeof o !== 'object' || !(#name in o)) return '';
        return o.#direct ? 'DOMException' : 'Object';
      };
    }
    static #check(o) {
      if (o === null || typeof o !== 'object' || !(#name in o)) {
        var e = new TypeError('Value of "this" must be of DOMException');
        e.code = 'ERR_INVALID_THIS';
        throw e;
      }
    }
    constructor(message = '', options = 'Error') {
      super();
      this.#direct = new.target === DOMException;
      this.#message = String(message);
      if (options !== null && typeof options === 'object') {
        this.#name = 'name' in options ? String(options.name) : 'Error';
        if ('cause' in options) {
          Object.defineProperty(this, 'cause',
            { value: options.cause, writable: true, enumerable: false, configurable: true });
        }
      } else {
        this.#name = String(options);
      }
    }
    get name() { DOMException.#check(this); return this.#name; }
    get message() { DOMException.#check(this); return this.#message; }
    get code() { DOMException.#check(this); return CODES[this.#name] || 0; }
  }
  ['name', 'message', 'code'].forEach(function (k) {
    Object.defineProperty(DOMException.prototype, k, { enumerable: true });
  });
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
    Object.defineProperty(DOMException.prototype, CONSTS[i], { value: CONSTS[i + 1], enumerable: true });
  }
  Object.defineProperty(g, 'DOMException',
    { value: DOMException, writable: true, configurable: true });
  return isDOMException;
})()
"#;

/// Installs `DOMException` unless the global object has a property of that
/// name (a deferred trigger counts, `super::lazy`).
pub(crate) fn ensure_dom_exception(interp: &mut Interp) {
    let present = interp.with_ctx(|cx| {
        let g = cx.global();
        cx.has(g, "DOMException")
    });
    if !present {
        install_dom_exception(interp);
    }
}

/// A copy of the bytes a `BufferSource` exposes (an `ArrayBuffer`,
/// `SharedArrayBuffer`, typed array or `DataView` — the viewed window only);
/// anything else is a `TypeError` naming `what`.
pub(crate) fn bytes_arg(cx: &mut Ctx<'_>, v: NanBox, what: &str) -> Result<Vec<u8>, NanBox> {
    match cx.copy_bytes(v) {
        Some(b) => Ok(b),
        None => Err(cx.type_error(&alloc::format!(
            "{what} must be an ArrayBuffer, TypedArray or DataView"
        ))),
    }
}

/// The hidden global slot holding `DOMException`'s brand check (a function
/// telling its instances, their prototype gone or not).
pub(crate) const DOM_BRAND_SLOT: &str = "\u{0}domExceptionBrand";

/// Defines the `DOMException` global (unconditionally).
pub(crate) fn install_dom_exception(interp: &mut Interp) {
    let brand = run_prelude(interp, "support", PRELUDE, &[]);
    if brand.as_handle().is_some()
        && let Some(g) = interp.global_object()
    {
        interp
            .realm_mut()
            .set_hidden_property(g, DOM_BRAND_SLOT, brand);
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
