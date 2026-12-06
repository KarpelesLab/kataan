//! Shared plumbing for the host-runtime modules: running a JS prelude at
//! install time, the `DOMException` global, and a fast byte bridge between
//! Rust `Vec<u8>` and JS `BufferSource`s.
//!
//! The embedding API ([`Ctx`]) has no direct byte access to typed arrays, and
//! reading a `Uint8Array` element by element through `[[Get]]` is O(n) host
//! calls. The [`Bridge`] instead crosses the boundary as one base64 string,
//! encoded and decoded natively on both sides (`Uint8Array.prototype.toBase64`
//! / `Uint8Array.fromBase64` in JS, [`b64_encode`] / [`b64_decode`] in Rust):
//! linear, allocation-light, and independent of how the engine lays out
//! buffers. The JS halves are captured from the pristine intrinsics when the
//! bridge is built, so a script that later patches `Uint8Array` does not
//! change how host code reads its arguments.

use alloc::boxed::Box;
use alloc::string::String;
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

/// The JS half of the byte bridge plus `DOMException`. Evaluates to the bridge
/// object `{ toB64, fromB64 }`.
const PRELUDE: &str = r#"
(function () {
  var g = globalThis;
  var U8 = Uint8Array, AB = ArrayBuffer, isView = ArrayBuffer.isView;
  var fromBase64 = U8.fromBase64, toBase64 = U8.prototype.toBase64;
  var call = Function.prototype.call;
  var SAB = typeof SharedArrayBuffer === 'function' ? SharedArrayBuffer : null;

  if (typeof g.DOMException !== 'function') {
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
  }

  return {
    toB64: function (v) {
      var u;
      if (v instanceof AB || (SAB && v instanceof SAB)) u = new U8(v);
      else if (isView(v)) u = new U8(v.buffer, v.byteOffset, v.byteLength);
      else return null;
      return call.call(toBase64, u);
    },
    fromB64: function (s) { return fromBase64(s); }
  };
})()
"#;

/// Host-side handle to the byte bridge: persistent indices of the two JS
/// helpers, valid for the interpreter that built it. `Copy`, so host closures
/// capture their own copy (per-interpreter state without a thread-local).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bridge {
    to_b64: u32,
    from_b64: u32,
}

impl Bridge {
    /// Installs `DOMException` (if absent) and builds the byte bridge.
    pub(crate) fn install(interp: &mut Interp) -> Bridge {
        let obj = run_prelude(interp, "support", PRELUDE);
        interp.with_ctx(|cx| {
            let to = cx.get(obj, "toB64").unwrap_or_else(|_| cx.undefined());
            let from = cx.get(obj, "fromB64").unwrap_or_else(|_| cx.undefined());
            Bridge {
                to_b64: cx.persist(to),
                from_b64: cx.persist(from),
            }
        })
    }

    /// The bytes of a `BufferSource` (an `ArrayBuffer`, `SharedArrayBuffer`,
    /// typed array or `DataView` — the viewed window only), or `None` if `v`
    /// is not one.
    pub(crate) fn try_bytes(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Vec<u8>>, NanBox> {
        if !cx.is_object(v) {
            return Ok(None);
        }
        let f = cx.persistent(self.to_b64);
        let u = cx.undefined();
        let s = cx.call(f, u, &[v])?;
        if matches!(cx.type_of(s), "string") {
            let s = cx.to_string(s)?;
            Ok(Some(b64_decode(&s).unwrap_or_default()))
        } else {
            Ok(None)
        }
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

    /// A fresh `Uint8Array` holding a copy of `bytes`.
    pub(crate) fn u8array(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> Result<NanBox, NanBox> {
        let f = cx.persistent(self.from_b64);
        let s = b64_encode(bytes);
        let s = cx.string(&s);
        let u = cx.undefined();
        cx.call(f, u, &[s])
    }

    /// A fresh `ArrayBuffer` holding a copy of `bytes`.
    #[allow(dead_code)]
    pub(crate) fn array_buffer(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> Result<NanBox, NanBox> {
        let u = self.u8array(cx, bytes)?;
        cx.get(u, "buffer")
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard (padded) base64 of `data`.
pub(crate) fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(B64[(b0 >> 2) as usize] as char);
        out.push(B64[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes standard or URL-safe base64, padded or not; `None` on bad input.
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
    fn base64_round_trip() {
        for n in 0..20u8 {
            let data: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            assert_eq!(b64_decode(&b64_encode(&data)).unwrap(), data);
        }
        assert_eq!(b64_decode("_-8").unwrap(), vec![0xff, 0xef]);
    }
}
