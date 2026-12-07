//! The native half of `node:crypto` (ROADMAP §4.5): primitives over the
//! pure-Rust `purecrypto` crate, called only by the engine-owned module
//! source `js/crypto.js`, which owns Node's API shape (argument validation,
//! encodings, streams, `KeyObject`, callbacks).
//!
//! The primitives are installed on the module registry's host object the
//! first time `require('crypto')` / `import 'node:crypto'` evaluates the
//! (lazy) module, so a program that never touches it pays nothing.
//!
//! Stateful objects (a running hash, HMAC or cipher; a key) are plain JS
//! objects carrying their Rust state as native state ([`Ctx::set_native_state`]);
//! key material never reaches JS unless the script exports it. The
//! expensive operations (key-pair generation, PBKDF2, scrypt, HKDF, RSA
//! private-key operations when asked for asynchronously) take a trailing
//! callback `cb(error, value)` and compute on a worker thread ([`job`]), so
//! the event loop keeps running other JS meanwhile; without a callback they
//! run synchronously and return (or throw).
//!
//! Errors carry Node's `code` (`ERR_CRYPTO_*`, `ERR_OSSL_*`, ...) and, where
//! Node surfaces an OpenSSL error, its message text, `library` and `reason`.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError, Interp};

mod cipher;
mod hash;
mod keys;
mod x509;

// (`node:tls` reads encrypted PEM keys with this.)
#[cfg(feature = "net")]
pub(super) use keys::decrypt_private_pem;

type R = Result<NanBox, NanBox>;

/// A native primitive: `(cx, args) -> result`.
type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> R;

/// A native method, installed as a prototype method by the JS side:
/// `(cx, this, args) -> result`. A `(key, name, length, method)` entry is
/// registered under `key` as a function named `name`.
type Method = fn(&mut Ctx<'_>, NanBox, &[NanBox]) -> R;

/// The JS constructor a [`NodeError`] is built with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Error,
    Type,
    Range,
}

/// A Node-shaped error, built on the loop thread by [`NodeError::throw`].
/// `Send`, so a worker thread can report one.
struct NodeError {
    kind: Kind,
    code: Option<&'static str>,
    msg: String,
    /// The OpenSSL `library` / `reason` Node attaches to `ERR_OSSL_*` errors.
    ossl: Option<(&'static str, &'static str)>,
}

impl NodeError {
    fn new(kind: Kind, code: Option<&'static str>, msg: impl Into<String>) -> Self {
        NodeError {
            kind,
            code,
            msg: msg.into(),
            ossl: None,
        }
    }

    /// A plain `Error` with `code`.
    fn err(code: &'static str, msg: impl Into<String>) -> Self {
        Self::new(Kind::Error, Some(code), msg)
    }

    /// A `TypeError` with `code`.
    fn type_err(code: &'static str, msg: impl Into<String>) -> Self {
        Self::new(Kind::Type, Some(code), msg)
    }

    /// A `RangeError` with `code`.
    fn range(code: &'static str, msg: impl Into<String>) -> Self {
        Self::new(Kind::Range, Some(code), msg)
    }

    /// An `Error` with no code (the bare messages Node passes through).
    fn plain(msg: impl Into<String>) -> Self {
        Self::new(Kind::Error, None, msg)
    }

    /// An OpenSSL error as Node reports it: `error:<id>:<library>::<reason>`
    /// with `code` `ERR_OSSL_<REASON>` and the `library` / `reason` fields.
    fn ossl(code: &'static str, id: &str, library: &'static str, reason: &'static str) -> Self {
        NodeError {
            kind: Kind::Error,
            code: Some(code),
            msg: alloc::format!("error:{id}:{library}::{reason}"),
            ossl: Some((library, reason)),
        }
    }

    fn throw(self, cx: &mut Ctx<'_>) -> NanBox {
        let e = match self.kind {
            Kind::Error => cx.error(&self.msg),
            Kind::Type => cx.type_error(&self.msg),
            Kind::Range => cx.range_error(&self.msg),
        };
        if let Some((library, reason)) = self.ossl {
            let l = cx.string(library);
            cx.set(e, "library", l);
            let r = cx.string(reason);
            cx.set(e, "reason", r);
        }
        if let Some(code) = self.code {
            let c = cx.string(code);
            cx.set(e, "code", c);
        }
        e
    }
}

/// What a [`job`] hands back to the loop thread: builds the JS result.
type Finish = Box<dyn FnOnce(&mut Ctx<'_>) -> R + Send>;

/// A [`Finish`] producing a fresh `Uint8Array` of `bytes` (moved in).
fn bytes_out(bytes: Vec<u8>) -> Finish {
    Box::new(move |cx: &mut Ctx<'_>| Ok(cx.new_uint8_array(bytes)))
}

/// Runs `work` and delivers its outcome: with a function `cb`, on a worker
/// thread, calling `cb(error, value)` from a pending-operation completion
/// (the loop stays alive until then); otherwise synchronously, returning the
/// value or throwing the error.
fn job(
    cx: &mut Ctx<'_>,
    cb: NanBox,
    work: impl FnOnce() -> Result<Finish, NodeError> + Send + 'static,
) -> R {
    if cx.type_of(cb) != "function" || cfg!(target_arch = "wasm32") {
        let r = work();
        let v = match r {
            Ok(f) => f(cx),
            Err(e) => Err(e.throw(cx)),
        };
        if cx.type_of(cb) != "function" {
            return v;
        }
        let u = cx.undefined();
        let args = match v {
            Ok(v) => [cx.null(), v],
            Err(e) => [e, u],
        };
        cx.call(cb, u, &args)?;
        return Ok(u);
    }
    let cbh = cx.persist(cb);
    let handle = super::pending::begin();
    let spawned = std::thread::Builder::new()
        .name("kataan-crypto".into())
        .spawn(move || {
            let r = work();
            handle.finish(Box::new(move |interp: &mut Interp| {
                interp.with_ctx(|cx| {
                    let cb = cx.persistent(cbh);
                    cx.release_persistent(cbh);
                    let u = cx.undefined();
                    let args = match r.map(|f| f(cx)) {
                        Ok(Ok(v)) => [cx.null(), v],
                        Ok(Err(e)) => [e, u],
                        Err(e) => [e.throw(cx), u],
                    };
                    cx.call(cb, u, &args).map(|_| ()).map_err(ExecError::Throw)
                })
            }));
        });
    if spawned.is_err() {
        cx.release_persistent(cbh);
        return Err(NodeError::plain("cannot start a crypto worker thread").throw(cx));
    }
    Ok(cx.undefined())
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or_else(NanBox::undefined)
}

/// The bytes of a buffer source, or of a string (UTF-8). The JS side has
/// already applied any input encoding.
fn bytes(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
    if cx.type_of(v) == "string" {
        return Ok(cx.to_string(v)?.into_bytes());
    }
    match cx.copy_bytes(v) {
        Some(b) => Ok(b),
        None => Err(NodeError::type_err(
            "ERR_INVALID_ARG_TYPE",
            "The argument must be of type string or an instance of Buffer, TypedArray, or DataView.",
        )
        .throw(cx)),
    }
}

/// Bytes of an optional buffer (`undefined` / `null` → `None`).
fn opt_bytes(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Vec<u8>>, NanBox> {
    if matches!(cx.type_of(v), "undefined") || v.is_null() {
        Ok(None)
    } else {
        bytes(cx, v).map(Some)
    }
}

fn string(cx: &mut Ctx<'_>, v: NanBox) -> Result<String, NanBox> {
    cx.to_string(v)
}

/// A non-negative integer argument (validated as such by the JS side).
fn usize_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<usize, NanBox> {
    let n = cx.to_number(v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n as usize
    } else {
        0
    })
}

/// A fresh object carrying `state` as its native state.
fn wrap<T: core::any::Any>(cx: &mut Ctx<'_>, state: T) -> NanBox {
    let o = cx.new_object();
    cx.set_native_state(o, state);
    o
}

/// Requests up to this many bytes are served from a per-thread batch of OS
/// CSPRNG output (one `getrandom` per 4 KiB instead of one per call, as
/// Node's OpenSSL DRBG avoids a system call per `randomBytes(16)`); larger
/// ones read the OS directly. Served bytes are wiped from the batch.
const POOL_MAX_REQUEST: usize = 256;
const POOL_SIZE: usize = 4096;

std::thread_local! {
    /// Pre-drawn CSPRNG bytes and the read position.
    static RANDOM_POOL: core::cell::RefCell<(Vec<u8>, usize)> =
        const { core::cell::RefCell::new((Vec::new(), 0)) };
}

/// Fills `dst` with CSPRNG bytes.
fn fill_random(dst: &mut [u8]) {
    use purecrypto::rng::{OsRng, RngCore};
    if dst.len() > POOL_MAX_REQUEST {
        OsRng.fill_bytes(dst);
        return;
    }
    RANDOM_POOL.with(|p| {
        let mut p = p.borrow_mut();
        let (pool, pos) = &mut *p;
        if *pos + dst.len() > pool.len() {
            pool.resize(POOL_SIZE, 0);
            OsRng.fill_bytes(pool);
            *pos = 0;
        }
        let src = &mut pool[*pos..*pos + dst.len()];
        dst.copy_from_slice(src);
        src.fill(0);
        *pos += dst.len();
    });
}

/// Fills `target`'s viewed bytes `[offset, offset + size)` from the CSPRNG.
fn random_fill(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let off = usize_arg(cx, arg(a, 1))?;
    let size = usize_arg(cx, arg(a, 2))?;
    let ok = cx.with_bytes_mut(arg(a, 0), |b| {
        if let Some(end) = off.checked_add(size)
            && let Some(dst) = b.get_mut(off..end)
        {
            fill_random(dst);
            true
        } else {
            false
        }
    });
    match ok {
        Some(true) => Ok(cx.undefined()),
        _ => Err(NodeError::range(
            "ERR_OUT_OF_RANGE",
            "The value of \"offset + size\" is out of range.",
        )
        .throw(cx)),
    }
}

/// `randomBytes(size)` → a fresh `Buffer` of `size` CSPRNG bytes (`size`
/// validated in JS).
fn random_bytes(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let n = usize_arg(cx, arg(a, 0))?;
    let mut v = Vec::new();
    if v.try_reserve_exact(n).is_err() {
        return Err(cx.range_error("Array buffer allocation failed"));
    }
    v.resize(n, 0);
    fill_random(&mut v);
    crate::host::buffer::make_buffer(cx, v)
}

/// `randomUUID(cached)` → an RFC 4122 version-4 UUID string. With `cached`
/// its 16 random bytes come from the per-thread batch (Node's entropy
/// cache); `disableEntropyCache` reads the OS directly.
fn random_uuid(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let mut b = [0u8; 16];
    if cx.to_boolean(arg(a, 0)) {
        fill_random(&mut b);
    } else {
        use purecrypto::rng::{OsRng, RngCore};
        OsRng.fill_bytes(&mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = [0u8; 36];
    let mut j = 0;
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s[j] = b'-';
            j += 1;
        }
        s[j] = HEX[usize::from(byte >> 4)];
        s[j + 1] = HEX[usize::from(byte & 15)];
        j += 2;
    }
    Ok(cx.string_from_ascii(&s))
}

/// `timingSafeEqual(a, b)` over equal-length buffers (lengths checked in JS).
fn timing_safe_equal(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let x = bytes(cx, arg(a, 0))?;
    let y = bytes(cx, arg(a, 1))?;
    let mut diff = u8::from(x.len() != y.len());
    for (p, q) in x.iter().zip(y.iter()) {
        diff |= p ^ q;
    }
    Ok(cx.boolean(core::hint::black_box(diff) == 0))
}

/// Installs the primitives as the `crypto` object of the module registry's
/// host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    let mut prims: Vec<(&str, Prim)> = alloc::vec![
        ("randomFill", random_fill as Prim),
        ("randomBytes", random_bytes),
        ("randomUUID", random_uuid),
        ("timingSafeEqual", timing_safe_equal),
    ];
    prims.extend_from_slice(hash::PRIMS);
    prims.extend_from_slice(cipher::PRIMS);
    prims.extend_from_slice(keys::PRIMS);
    prims.extend_from_slice(x509::PRIMS);
    let obj = cx.new_object();
    for (name, f) in prims {
        let v = cx.register_fn(name, 0, move |cx, _t, args| f(cx, args));
        cx.set(obj, name, v);
    }
    // (Called as methods straight from script: no JS wrapper frame between
    // `hash.update(s)` and the native code.)
    for &(key, name, length, f) in hash::METHODS {
        let v = cx.register_fn(name, length, f);
        cx.set(obj, key, v);
    }
    cx.set(NanBox::handle(h.to_raw()), "crypto", obj);
}
