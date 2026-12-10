//! §4.4 — the `crypto` global: `crypto.getRandomValues`, `crypto.randomUUID`
//! and WebCrypto `crypto.subtle`, over the pure-Rust `purecrypto` crate.

use alloc::format;
use alloc::vec;

use purecrypto::rng::{OsRng, RngCore};

pub(crate) mod prims;

use super::support::run_prelude;
use crate::nanbox::NanBox;
use crate::nbexec::Interp;

/// `count` bytes from the OS CSPRNG.
fn random_bytes(count: usize) -> alloc::vec::Vec<u8> {
    let mut out = vec![0u8; count];
    OsRng.fill_bytes(&mut out);
    out
}

/// The JS side of `crypto`: argument validation for `getRandomValues` (which
/// must fill the caller's own view in place) and `randomUUID`, over the host
/// primitive `__kataan_random_bytes(n)`.
const PRELUDE: &str = r#"
(function (randomBytes) {
  var g = globalThis;
  var U8 = Uint8Array;
  var TypedArray = Object.getPrototypeOf(Int8Array);
  var tagOf = Object.getOwnPropertyDescriptor(TypedArray.prototype, Symbol.toStringTag).get;
  var INTEGER = {
    Int8Array: 1, Uint8Array: 1, Uint8ClampedArray: 1, Int16Array: 1, Uint16Array: 1,
    Int32Array: 1, Uint32Array: 1, BigInt64Array: 1, BigUint64Array: 1
  };
  function Crypto() { throw new TypeError('Illegal constructor'); }
  var crypto = Object.create(Crypto.prototype);
  Object.defineProperty(Crypto.prototype, Symbol.toStringTag, { value: 'Crypto', configurable: true });
  function getRandomValues(array) {
    var tag = ArrayBuffer.isView(array) ? tagOf.call(array) : undefined;
    if (!INTEGER[tag]) {
      throw new DOMException(
        "The data argument must be an integer-type TypedArray", 'TypeMismatchError');
    }
    if (array.byteLength > 65536) {
      throw new DOMException(
        "The ArrayBufferView's byte length (" + array.byteLength +
        ") exceeds the number of bytes of entropy available via this API (65536)",
        'QuotaExceededError');
    }
    new U8(array.buffer, array.byteOffset, array.byteLength).set(randomBytes(array.byteLength));
    return array;
  }
  function randomUUID() {
    var b = randomBytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    var h = b.toHex();
    return h.slice(0, 8) + '-' + h.slice(8, 12) + '-' + h.slice(12, 16) + '-' +
      h.slice(16, 20) + '-' + h.slice(20);
  }
  // (WebIDL operations: enumerable members of `Crypto.prototype`.)
  Object.defineProperty(Crypto.prototype, 'getRandomValues',
    { value: getRandomValues, writable: true, enumerable: true, configurable: true });
  Object.defineProperty(Crypto.prototype, 'randomUUID',
    { value: randomUUID, writable: true, enumerable: true, configurable: true });
  Object.defineProperty(Crypto, 'prototype', { writable: false });
  // (A global the script defined before a deferred install keeps its own
  // value: src/host/lazy.rs.)
  var own = Object.prototype.hasOwnProperty;
  if (!own.call(g, 'Crypto'))
    Object.defineProperty(g, 'Crypto', { value: Crypto, writable: true, configurable: true });
  if (!own.call(g, 'crypto'))
    Object.defineProperty(g, 'crypto', { value: crypto, writable: true, enumerable: true, configurable: true });
  return crypto;
})
"#;

/// Install the `crypto` global (`getRandomValues`, `randomUUID`, `subtle`).
pub fn install(interp: &mut Interp) {
    super::support::ensure_dom_exception(interp);
    let random = interp.register_fn("randomBytes", 1, |cx, _this, args| {
        let n = match args.first() {
            Some(v) => cx.to_number(*v)?,
            None => 0.0,
        };
        if !(0.0..=65536.0).contains(&n) {
            return Err(cx.range_error(&format!("bad random byte count {n}")));
        }
        let bytes = random_bytes(n as usize);
        Ok(cx.new_uint8_array(bytes))
    });
    let factory = run_prelude(interp, "crypto", PRELUDE, &[random]);
    let crypto = interp.with_ctx(|cx| {
        let u = cx.undefined();
        cx.call(factory, u, &[random])
    });
    let crypto = crypto.expect("kataan crypto prelude must install");
    install_subtle(interp, crypto);
}

/// Install `crypto.subtle` (WebCrypto) onto the `crypto` object, plus the
/// `SubtleCrypto` and `CryptoKey` globals.
fn install_subtle(interp: &mut Interp, crypto: NanBox) {
    let crypto = interp.with_ctx(|cx| cx.persist(crypto));
    let dom = interp.with_ctx(|cx| {
        let g = cx.global();
        let ctor = cx.get(g, "DOMException").unwrap_or_else(|_| cx.undefined());
        cx.persist(ctor)
    });
    let prims = prims::build(interp, prims::St { dom });
    let prims = interp.with_ctx(|cx| cx.persist(prims));
    let factory = run_prelude(interp, "subtle", SUBTLE_PRELUDE, &[]);
    let r = interp.with_ctx(|cx| {
        let p = cx.persistent(prims);
        let c = cx.persistent(crypto);
        let u = cx.undefined();
        let r = cx.call(factory, u, &[p, c]);
        cx.release_persistent(prims);
        cx.release_persistent(crypto);
        r
    });
    r.expect("kataan subtle prelude must install");
}

/// The JS half of `crypto.subtle` (see `prelude.js`).
const SUBTLE_PRELUDE: &str = include_str!("prelude.js");
