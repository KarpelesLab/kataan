//! The Rust half of `crypto.subtle`: primitives over `purecrypto`, called
//! only by the engine-owned JS prelude (`prelude.js`), which owns the
//! WebCrypto shape (algorithm normalization, usage checks, `CryptoKey`
//! objects, promises, JWK). Key material never reaches JS: it lives in Rust as
//! the [`Material`] native state of its `CryptoKey` object.
//!
//! Each primitive validates what only Rust can (key sizes, encodings, curve
//! membership) and fails with a spec-named `DOMException`. Most are
//! synchronous; the expensive ones (RSA key generation and private-key
//! operations, PBKDF2, digests of 64 KiB or more) take a trailing
//! `cb(error, value)` and compute on a worker thread through [`job`], so the
//! event loop keeps running other JS meanwhile.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use purecrypto::bignum::BoxedUint;
use purecrypto::cipher::{Aes128, Aes192, Aes256, AesKw, BlockCipher, Cbc, Gcm, kw_ciphertext_len};
use purecrypto::der::{Reader, encode_bit_string, encode_sequence, oid_tlv, parse_oid};
use purecrypto::ec::boxed::{
    BoxedEcdhPrivateKey, BoxedEcdsaPrivateKey, BoxedEcdsaPublicKey, BoxedEcdsaSignature,
};
use purecrypto::ec::{
    CurveId, Ed25519PrivateKey, Ed25519PublicKey, Ed25519Signature, X25519PrivateKey,
};
use purecrypto::hash::{Digest, Hmac, Sha1, Sha256, Sha384, Sha512};
use purecrypto::kdf::{try_hkdf, try_pbkdf2};
use purecrypto::rng::OsRng;
use purecrypto::rsa::{BoxedRsaPrivateKey, BoxedRsaPublicKey};
use purecrypto::zeroize::Zeroize;

use super::super::pending;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError, Interp};

/// `id-ecPublicKey`.
const EC_PUBLIC_KEY_OID: &[u64] = &[1, 2, 840, 10045, 2, 1];

/// A secret byte string, wiped on drop.
#[derive(Clone)]
pub(crate) struct Secret(pub(crate) Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.as_mut_slice().zeroize();
    }
}

/// The key material behind one `CryptoKey`.
#[derive(Clone)]
pub(crate) enum Material {
    /// HMAC / AES / PBKDF2 / HKDF key bytes.
    Secret(Secret),
    /// An RSA private key.
    RsaPrivate(Box<BoxedRsaPrivateKey>),
    /// An RSA public key.
    RsaPublic(Box<BoxedRsaPublicKey>),
    /// An EC private scalar plus its public point (uncompressed SEC1).
    EcPrivate {
        curve: CurveId,
        d: Secret,
        point: Vec<u8>,
    },
    /// An EC public point (uncompressed SEC1).
    EcPublic { curve: CurveId, point: Vec<u8> },
    /// An Ed25519 or X25519 key: the public key, plus the 32-byte private
    /// seed (Ed25519) or scalar (X25519) of a private key.
    Okp {
        kind: Okp,
        private: Option<Secret>,
        public: [u8; 32],
    },
}

/// The Secure Curves algorithms (RFC 8032 / RFC 7748 keys).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Okp {
    Ed25519,
    X25519,
}

impl Okp {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Okp::Ed25519 => "Ed25519",
            Okp::X25519 => "X25519",
        }
    }

    /// The last arc of the RFC 8410 algorithm OID (`1.3.101.x`).
    fn oid_arc(self) -> u8 {
        match self {
            Okp::Ed25519 => 112,
            Okp::X25519 => 110,
        }
    }

    /// The DER of an RFC 8410 `SubjectPublicKeyInfo` up to the 32-byte key.
    pub(crate) fn spki_prefix(self) -> [u8; 12] {
        [
            0x30,
            0x2a,
            0x30,
            0x05,
            0x06,
            0x03,
            0x2b,
            0x65,
            self.oid_arc(),
            0x03,
            0x21,
            0x00,
        ]
    }

    /// The DER of an RFC 8410 PKCS#8 v1 `PrivateKeyInfo` up to the 32-byte key.
    pub(crate) fn pkcs8_prefix(self) -> [u8; 16] {
        [
            0x30,
            0x2e,
            0x02,
            0x01,
            0x00,
            0x30,
            0x05,
            0x06,
            0x03,
            0x2b,
            0x65,
            self.oid_arc(),
            0x04,
            0x22,
            0x04,
            0x20,
        ]
    }

    /// The public key of a private seed / scalar.
    pub(crate) fn public_of(self, private: &[u8; 32]) -> [u8; 32] {
        match self {
            Okp::Ed25519 => Ed25519PrivateKey::from_bytes(*private)
                .public_key()
                .to_bytes(),
            Okp::X25519 => X25519PrivateKey::from_bytes(*private).public_key(),
        }
    }
}

/// The SHA family WebCrypto names.
#[derive(Clone, Copy)]
enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

/// Runs `$body` with `$D` bound to the digest type for `$h`.
macro_rules! with_digest {
    ($h:expr, $D:ident => $body:expr) => {
        match $h {
            Hash::Sha1 => {
                type $D = Sha1;
                $body
            }
            Hash::Sha256 => {
                type $D = Sha256;
                $body
            }
            Hash::Sha384 => {
                type $D = Sha384;
                $body
            }
            Hash::Sha512 => {
                type $D = Sha512;
                $body
            }
        }
    };
}

/// Runs `$body` with `$c` bound to an AES block cipher keyed by `$key`
/// (16, 24 or 32 bytes); `$bad` for any other length.
macro_rules! with_aes {
    ($key:expr, $c:ident => $body:expr, $bad:expr) => {{
        let k: &[u8] = $key;
        if let Ok(k) = <&[u8; 16]>::try_from(k) {
            let $c = Aes128::new(k);
            $body
        } else if let Ok(k) = <&[u8; 24]>::try_from(k) {
            let $c = Aes192::new(k);
            $body
        } else if let Ok(k) = <&[u8; 32]>::try_from(k) {
            let $c = Aes256::new(k);
            $body
        } else {
            $bad
        }
    }};
}

/// Per-interpreter primitive state: the `DOMException` constructor (a
/// persistent handle).
#[derive(Clone, Copy)]
pub(super) struct St {
    pub(super) dom: u32,
}

type R = Result<NanBox, NanBox>;

/// A boxed primitive body.
type Prim = Box<dyn FnMut(&mut Ctx<'_>, &[NanBox]) -> R>;

impl St {
    /// A `DOMException` named `name`.
    fn err(self, cx: &mut Ctx<'_>, name: &str, msg: &str) -> NanBox {
        let ctor = cx.persistent(self.dom);
        let m = cx.string(msg);
        let n = cx.string(name);
        match cx.construct(ctor, &[m, n]) {
            Ok(e) | Err(e) => e,
        }
    }

    fn bytes(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
        super::super::support::bytes_arg(cx, v, "data")
    }

    /// Bytes of an optional `BufferSource` (`undefined` → empty).
    fn opt_bytes(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
        if matches!(cx.type_of(v), "undefined") {
            Ok(Vec::new())
        } else {
            self.bytes(cx, v)
        }
    }

    /// A fresh `ArrayBuffer` holding a copy of `bytes` (an owned result is
    /// moved in with `cx.new_array_buffer` instead).
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    fn ab(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> R {
        Ok(cx.new_array_buffer(bytes))
    }

    /// A fresh `Uint8Array` holding a copy of `bytes`.
    #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
    fn u8(self, cx: &mut Ctx<'_>, bytes: &[u8]) -> R {
        Ok(cx.new_uint8_array(bytes))
    }

    fn hash(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Hash, NanBox> {
        let s = cx.to_string(v)?;
        Ok(match s.as_str() {
            "SHA-1" => Hash::Sha1,
            "SHA-256" => Hash::Sha256,
            "SHA-384" => Hash::Sha384,
            "SHA-512" => Hash::Sha512,
            _ => return Err(self.err(cx, "NotSupportedError", "Unrecognized hash")),
        })
    }

    fn curve(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<CurveId, NanBox> {
        let s = cx.to_string(v)?;
        match curve_by_name(&s) {
            Some(c) => Ok(c),
            None => Err(self.err(cx, "NotSupportedError", "Unrecognized namedCurve")),
        }
    }

    fn okp(self, cx: &mut Ctx<'_>, v: NanBox) -> Result<Okp, NanBox> {
        match cx.to_string(v)?.as_str() {
            "Ed25519" => Ok(Okp::Ed25519),
            "X25519" => Ok(Okp::X25519),
            _ => Err(self.err(cx, "NotSupportedError", "Unrecognized algorithm name")),
        }
    }

    fn material(self, cx: &mut Ctx<'_>, key: NanBox) -> Result<Material, NanBox> {
        match cx.native_state::<Material>(key) {
            Some(m) => Ok(m.clone()),
            None => Err(cx.type_error("parameter is not of type CryptoKey")),
        }
    }

    fn secret(self, cx: &mut Ctx<'_>, key: NanBox) -> Result<Secret, NanBox> {
        match self.material(cx, key)? {
            Material::Secret(s) => Ok(s),
            _ => Err(self.err(cx, "InvalidAccessError", "Key is not a secret key")),
        }
    }

    fn op(self, cx: &mut Ctx<'_>, msg: &str) -> NanBox {
        self.err(cx, "OperationError", msg)
    }

    fn data(self, cx: &mut Ctx<'_>, msg: &str) -> NanBox {
        self.err(cx, "DataError", msg)
    }
}

fn curve_by_name(s: &str) -> Option<CurveId> {
    match s {
        "P-256" => Some(CurveId::P256),
        "P-384" => Some(CurveId::P384),
        "P-521" => Some(CurveId::P521),
        _ => None,
    }
}

fn curve_name(c: CurveId) -> &'static str {
    match c {
        CurveId::P384 => "P-384",
        CurveId::P521 => "P-521",
        _ => "P-256",
    }
}

fn curve_oid(c: CurveId) -> &'static [u64] {
    match c {
        CurveId::P384 => &[1, 3, 132, 0, 34],
        CurveId::P521 => &[1, 3, 132, 0, 35],
        _ => &[1, 2, 840, 10045, 3, 1, 7],
    }
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or_else(NanBox::undefined)
}

/// Minimal big-endian bytes of a `BoxedUint` (no leading zeros; `[0]` for 0).
pub(crate) fn uint_bytes(u: &BoxedUint) -> Vec<u8> {
    let len = u.bit_len().div_ceil(8).max(1);
    u.to_be_bytes(len)
}

fn rsa_public_of(m: &Material) -> Option<BoxedRsaPublicKey> {
    match m {
        Material::RsaPrivate(k) => Some(k.public_key()),
        Material::RsaPublic(k) => Some((**k).clone()),
        _ => None,
    }
}

/// Parses an EC `SubjectPublicKeyInfo`, returning `(curve oid arcs, point)`.
fn parse_ec_spki(der: &[u8]) -> Option<(Vec<u64>, Vec<u8>)> {
    let mut outer = Reader::new(der);
    let mut spki = outer.read_sequence().ok()?;
    outer.finish().ok()?;
    let mut algid = spki.read_sequence().ok()?;
    let alg = parse_oid(algid.read_oid().ok()?).ok()?;
    if alg != EC_PUBLIC_KEY_OID {
        return None;
    }
    let curve = parse_oid(algid.read_oid().ok()?).ok()?;
    algid.finish().ok()?;
    let point = spki.read_bit_string().ok()?.to_vec();
    spki.finish().ok()?;
    Some((curve, point))
}

/// The `[n, e, d, p, q, dp, dq, qi]` of a two-prime RSA private key, read back
/// from its PKCS#1 encoding.
pub(crate) fn rsa_private_components(k: &BoxedRsaPrivateKey) -> Option<Vec<Vec<u8>>> {
    let der = Secret(k.to_pkcs1_der());
    let mut outer = Reader::new(&der.0);
    let mut seq = outer.read_sequence().ok()?;
    let _version = seq.read_integer_bytes().ok()?;
    let mut out = Vec::with_capacity(8);
    for _ in 0..8 {
        let b = seq.read_unsigned_integer_bytes().ok()?;
        // Drop the DER sign octet(s): JWK integers are minimal big-endian.
        let start = b
            .iter()
            .position(|&x| x != 0)
            .unwrap_or(b.len().saturating_sub(1));
        out.push(if b.is_empty() {
            vec![0]
        } else {
            b[start..].to_vec()
        });
    }
    Some(out)
}

/// Registers every primitive as a method of a fresh object and returns it.
#[allow(clippy::too_many_lines)]
/// Digests at least this long run on a worker thread.
const BACKGROUND_DIGEST: usize = 64 * 1024;

/// What a [`job`] hands back to the loop thread: builds the JS result, given
/// the objects the job kept alive (its `kept` arguments, in order).
type Finish = Box<dyn FnOnce(&mut Ctx<'_>, St, &[NanBox]) -> R + Send>;

/// A job's failure: a `DOMException` name and message.
type Fail = (&'static str, String);

/// A [`Finish`] producing a fresh `ArrayBuffer` of `bytes`.
fn bytes_out(bytes: Vec<u8>) -> Finish {
    // The worker's buffer becomes the `ArrayBuffer`'s store: no copy.
    Box::new(move |cx: &mut Ctx<'_>, _: St, _: &[NanBox]| Ok(cx.new_array_buffer(bytes)))
}

/// Like [`bytes_out`] for secret bytes (wiped once copied out).
fn secret_out(bytes: Secret) -> Finish {
    Box::new(move |cx: &mut Ctx<'_>, st: St, _: &[NanBox]| st.ab(cx, &bytes.0))
}

/// Calls `cb(error, value)` with the outcome of a job.
fn settle(cx: &mut Ctx<'_>, st: St, cb: NanBox, kept: &[NanBox], r: Result<Finish, Fail>) -> R {
    let u = cx.undefined();
    let (e, v) = match r {
        Ok(f) => match f(cx, st, kept) {
            Ok(v) => (u, v),
            Err(e) => (e, u),
        },
        Err((name, msg)) => (st.err(cx, name, &msg), u),
    };
    cx.call(cb, u, &[e, v])
}

/// Runs `work` and settles the JS callback `cb(error, value)` with its
/// outcome.
///
/// With `background`, `work` (which owns only Rust data) runs on a worker
/// thread while the loop keeps running other JS; the callback is then called
/// from a pending-operation completion (`super::super::pending`), with `cb`
/// and `kept` pinned as persistent handles until then. Without it (or on a
/// target without threads) the callback is called before this returns.
fn job(
    cx: &mut Ctx<'_>,
    st: St,
    cb: NanBox,
    kept: &[NanBox],
    background: bool,
    work: impl FnOnce() -> Result<Finish, Fail> + Send + 'static,
) -> R {
    if !background || cfg!(target_arch = "wasm32") {
        let r = work();
        settle(cx, st, cb, kept, r)?;
        return Ok(cx.undefined());
    }
    let cbh = cx.persist(cb);
    let kh: Vec<u32> = kept.iter().map(|&k| cx.persist(k)).collect();
    let pinned = (cbh, kh.clone());
    let handle = pending::begin();
    let spawned = std::thread::Builder::new()
        .name("kataan-crypto".into())
        .spawn(move || {
            let r = work();
            handle.finish(Box::new(move |interp: &mut Interp| {
                interp.with_ctx(|cx| {
                    let cb = cx.persistent(cbh);
                    let kept: Vec<NanBox> = kh.iter().map(|&h| cx.persistent(h)).collect();
                    let out = settle(cx, st, cb, &kept, r);
                    cx.release_persistent(cbh);
                    for h in &kh {
                        cx.release_persistent(*h);
                    }
                    out.map(|_| ()).map_err(ExecError::Throw)
                })
            }));
        });
    if spawned.is_err() {
        cx.release_persistent(pinned.0);
        for h in &pinned.1 {
            cx.release_persistent(*h);
        }
        return Err(st.op(cx, "cannot start a crypto worker thread"));
    }
    Ok(cx.undefined())
}

pub(super) fn build(interp: &mut Interp, st: St) -> NanBox {
    let obj = interp.with_ctx(|cx| {
        let o = cx.new_object();
        cx.persist(o)
    });
    let add = |interp: &mut Interp, name: &str, f: Prim| {
        let mut f = f;
        let func = interp.register_fn(name, 0, move |cx, _this, args| f(cx, args));
        interp.with_ctx(|cx| {
            let o = cx.persistent(obj);
            cx.set(o, name, func);
        });
    };

    // --- digest -----------------------------------------------------------
    add(
        interp,
        "digest",
        Box::new(move |cx, a| {
            let h = st.hash(cx, arg(a, 0))?;
            let data = st.bytes(cx, arg(a, 1))?;
            let background = data.len() >= BACKGROUND_DIGEST;
            job(cx, st, arg(a, 2), &[], background, move || {
                Ok(bytes_out(
                    with_digest!(h, D => D::digest(&data).as_ref().to_vec()),
                ))
            })
        }),
    );

    // --- secret keys --------------------------------------------------------
    add(
        interp,
        "importSecret",
        Box::new(move |cx, a| {
            let data = st.bytes(cx, arg(a, 1))?;
            let n = data.len();
            cx.set_native_state(arg(a, 0), Material::Secret(Secret(data)));
            Ok(cx.number(n as f64))
        }),
    );
    add(
        interp,
        "generateSecret",
        Box::new(move |cx, a| {
            let n = cx.to_number(arg(a, 1))? as usize;
            let mut data = vec![0u8; n];
            purecrypto::rng::RngCore::fill_bytes(&mut OsRng, &mut data);
            cx.set_native_state(arg(a, 0), Material::Secret(Secret(data)));
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "exportSecret",
        Box::new(move |cx, a| {
            let s = st.secret(cx, arg(a, 0))?;
            st.u8(cx, &s.0)
        }),
    );

    // --- HMAC ---------------------------------------------------------------
    add(
        interp,
        "hmacSign",
        Box::new(move |cx, a| {
            let k = st.secret(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let data = st.bytes(cx, arg(a, 2))?;
            let tag = with_digest!(h, D => Hmac::<D>::mac(&k.0, &data).as_ref().to_vec());
            st.ab(cx, &tag)
        }),
    );
    add(
        interp,
        "hmacVerify",
        Box::new(move |cx, a| {
            let k = st.secret(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let sig = st.bytes(cx, arg(a, 2))?;
            let data = st.bytes(cx, arg(a, 3))?;
            let ok = with_digest!(h, D => {
                sig.len() == D::OUTPUT_LEN
                    && bool::from(Hmac::<D>::new(&k.0).chain(&data).verify(&sig))
            });
            Ok(cx.boolean(ok))
        }),
    );

    // --- AES ------------------------------------------------------------------
    add(
        interp,
        "aesGcm",
        Box::new(move |cx, a| {
            let enc = cx.to_boolean(arg(a, 0));
            let k = st.secret(cx, arg(a, 1))?;
            let iv = st.bytes(cx, arg(a, 2))?;
            let aad = st.opt_bytes(cx, arg(a, 3))?;
            let tag_len = (cx.to_number(arg(a, 4))? as usize) / 8;
            let mut data = st.bytes(cx, arg(a, 5))?;
            if iv.is_empty() {
                return Err(st.op(cx, "The AES-GCM iv must not be empty"));
            }
            let res: Result<Vec<u8>, &str> = with_aes!(&k.0, c => {
                let gcm = Gcm::new(c);
                if enc {
                    let mut tag = [0u8; 16];
                    match gcm.try_encrypt_truncated(&iv, &aad, &mut data, &mut tag[..tag_len]) {
                        Ok(()) => {
                            data.extend_from_slice(&tag[..tag_len]);
                            Ok(data)
                        }
                        Err(_) => Err("AES-GCM encryption failed"),
                    }
                } else if data.len() < tag_len {
                    Err("The provided data is too small")
                } else {
                    let tag = data.split_off(data.len() - tag_len);
                    match gcm.try_decrypt_truncated(&iv, &aad, &mut data, &tag) {
                        Ok(()) => Ok(data),
                        Err(_) => Err("The operation failed for an operation-specific reason"),
                    }
                }
            }, Err("Invalid AES key length"));
            match res {
                Ok(out) => Ok(cx.new_array_buffer(out)),
                Err(m) => Err(st.op(cx, m)),
            }
        }),
    );
    add(
        interp,
        "aesCbc",
        Box::new(move |cx, a| {
            let enc = cx.to_boolean(arg(a, 0));
            let k = st.secret(cx, arg(a, 1))?;
            let iv = st.bytes(cx, arg(a, 2))?;
            let mut data = st.bytes(cx, arg(a, 3))?;
            let Ok(iv) = <[u8; 16]>::try_from(iv.as_slice()) else {
                return Err(st.op(cx, "The AES-CBC iv must be 16 bytes"));
            };
            let res: Result<Vec<u8>, &str> = with_aes!(&k.0, c => {
                let mut cbc = Cbc::new(c, &iv);
                if enc {
                    let pad = 16 - data.len() % 16;
                    data.resize(data.len() + pad, pad as u8);
                    cbc.encrypt(&mut data).map(|()| data).map_err(|_| "AES-CBC encryption failed")
                } else if data.is_empty() || data.len() % 16 != 0 {
                    Err("The AES-CBC ciphertext length must be a non-zero multiple of 16")
                } else {
                    match cbc.decrypt(&mut data) {
                        Ok(()) => {
                            let pad = usize::from(*data.last().unwrap_or(&0));
                            if pad == 0
                                || pad > 16
                                || !data[data.len() - pad..].iter().all(|&b| usize::from(b) == pad)
                            {
                                Err("Bad AES-CBC padding")
                            } else {
                                data.truncate(data.len() - pad);
                                Ok(data)
                            }
                        }
                        Err(_) => Err("AES-CBC decryption failed"),
                    }
                }
            }, Err("Invalid AES key length"));
            match res {
                Ok(out) => Ok(cx.new_array_buffer(out)),
                Err(m) => Err(st.op(cx, m)),
            }
        }),
    );
    add(
        interp,
        "aesCtr",
        Box::new(move |cx, a| {
            let k = st.secret(cx, arg(a, 0))?;
            let counter = st.bytes(cx, arg(a, 1))?;
            let bits = cx.to_number(arg(a, 2))?;
            let mut data = st.bytes(cx, arg(a, 3))?;
            let Ok(counter) = <[u8; 16]>::try_from(counter.as_slice()) else {
                return Err(st.op(cx, "The AES-CTR counter must be 16 bytes"));
            };
            if !(1.0..=128.0).contains(&bits) || bits.fract() != 0.0 {
                return Err(st.op(cx, "The AES-CTR length must be between 1 and 128"));
            }
            let bits = bits as u32;
            let blocks = data.len().div_ceil(16) as u128;
            if bits < 128 && blocks > (1u128 << bits) {
                return Err(st.op(cx, "The AES-CTR counter would wrap"));
            }
            let mask = if bits == 128 {
                u128::MAX
            } else {
                (1u128 << bits) - 1
            };
            let res: Result<Vec<u8>, &str> = with_aes!(&k.0, c => {
                let mut ctr = u128::from_be_bytes(counter);
                for chunk in data.chunks_mut(16) {
                    let mut ks = ctr.to_be_bytes();
                    c.encrypt_block(&mut ks);
                    for (d, k) in chunk.iter_mut().zip(ks.iter()) {
                        *d ^= *k;
                    }
                    ks.zeroize();
                    ctr = (ctr & !mask) | (ctr.wrapping_add(1) & mask);
                }
                Ok(core::mem::take(&mut data))
            }, Err("Invalid AES key length"));
            match res {
                Ok(out) => Ok(cx.new_array_buffer(out)),
                Err(m) => Err(st.op(cx, m)),
            }
        }),
    );
    add(
        interp,
        "aesKw",
        Box::new(move |cx, a| {
            let wrap = cx.to_boolean(arg(a, 0));
            let k = st.secret(cx, arg(a, 1))?;
            let data = st.bytes(cx, arg(a, 2))?;
            if data.len() % 8 != 0 || data.len() < if wrap { 16 } else { 24 } {
                return Err(st.op(cx, "AES-KW data must be a multiple of 8 bytes, at least 16"));
            }
            let res: Result<Vec<u8>, &str> = with_aes!(&k.0, c => {
                let kw = AesKw::new(c);
                if wrap {
                    let mut out = vec![0u8; kw_ciphertext_len(data.len())];
                    kw.wrap(&data, &mut out).map(|()| out).map_err(|_| "AES-KW wrap failed")
                } else {
                    let mut out = vec![0u8; data.len() - 8];
                    kw.unwrap(&data, &mut out)
                        .map(|()| out)
                        .map_err(|_| "The operation failed for an operation-specific reason")
                }
            }, Err("Invalid AES key length"));
            match res {
                Ok(out) => Ok(cx.new_array_buffer(out)),
                Err(m) => Err(st.op(cx, m)),
            }
        }),
    );

    // --- KDFs -------------------------------------------------------------------
    add(
        interp,
        "pbkdf2",
        Box::new(move |cx, a| {
            let k = st.secret(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let salt = st.bytes(cx, arg(a, 2))?;
            let iters = cx.to_number(arg(a, 3))?;
            let bits = cx.to_number(arg(a, 4))? as usize;
            if !(1.0..=4_294_967_295.0).contains(&iters) {
                return Err(st.op(cx, "PBKDF2 iterations must be greater than 0"));
            }
            job(cx, st, arg(a, 5), &[], true, move || {
                let mut out = vec![0u8; bits / 8];
                let r = with_digest!(h, D => try_pbkdf2::<D>(&k.0, &salt, iters as u32, &mut out));
                if r.is_err() {
                    return Err(("OperationError", "PBKDF2 derivation failed".into()));
                }
                Ok(secret_out(Secret(out)))
            })
        }),
    );
    add(
        interp,
        "hkdf",
        Box::new(move |cx, a| {
            let k = st.secret(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let salt = st.bytes(cx, arg(a, 2))?;
            let info = st.bytes(cx, arg(a, 3))?;
            let bits = cx.to_number(arg(a, 4))? as usize;
            let mut out = vec![0u8; bits / 8];
            let r = with_digest!(h, D => try_hkdf::<D>(&salt, &k.0, &info, &mut out));
            if r.is_err() {
                return Err(st.op(cx, "The HKDF length is too large"));
            }
            st.ab(cx, &out)
        }),
    );

    // --- EC -----------------------------------------------------------------------
    add(
        interp,
        "ecGenerate",
        Box::new(move |cx, a| {
            let curve = st.curve(cx, arg(a, 2))?;
            let sk = BoxedEcdsaPrivateKey::generate(curve, &mut OsRng);
            let point = sk.public_key().to_sec1();
            let d = Secret(sk.to_bytes().to_vec());
            cx.set_native_state(
                arg(a, 0),
                Material::EcPrivate {
                    curve,
                    d,
                    point: point.clone(),
                },
            );
            cx.set_native_state(arg(a, 1), Material::EcPublic { curve, point });
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "ecImport",
        Box::new(move |cx, a| {
            let target = arg(a, 0);
            let curve = st.curve(cx, arg(a, 1))?;
            let format = cx.to_string(arg(a, 2))?;
            let data = st.bytes(cx, arg(a, 3))?;
            let m = match format.as_str() {
                "raw" => match BoxedEcdsaPublicKey::from_sec1(curve, &data) {
                    Ok(p) => Material::EcPublic {
                        curve,
                        point: p.to_sec1(),
                    },
                    Err(_) => return Err(st.data(cx, "Invalid EC public key")),
                },
                "spki" => {
                    let Some((oid, point)) = parse_ec_spki(&data) else {
                        return Err(st.data(cx, "Invalid SPKI EC public key"));
                    };
                    if oid != curve_oid(curve) {
                        return Err(st.data(cx, "The SPKI namedCurve does not match"));
                    }
                    match BoxedEcdsaPublicKey::from_sec1(curve, &point) {
                        Ok(p) => Material::EcPublic {
                            curve,
                            point: p.to_sec1(),
                        },
                        Err(_) => return Err(st.data(cx, "Invalid EC public key")),
                    }
                }
                "pkcs8" => match BoxedEcdsaPrivateKey::from_pkcs8_der(&data) {
                    Ok(sk) if sk.named_curve() == Some(curve) => Material::EcPrivate {
                        curve,
                        d: Secret(sk.to_bytes().to_vec()),
                        point: sk.public_key().to_sec1(),
                    },
                    Ok(_) => return Err(st.data(cx, "The PKCS#8 namedCurve does not match")),
                    Err(_) => return Err(st.data(cx, "Invalid PKCS#8 EC private key")),
                },
                _ => return Err(st.err(cx, "NotSupportedError", "Unsupported key format")),
            };
            let private = matches!(m, Material::EcPrivate { .. });
            cx.set_native_state(target, m);
            Ok(cx.boolean(private))
        }),
    );
    add(
        interp,
        "ecImportJwk",
        Box::new(move |cx, a| {
            let target = arg(a, 0);
            let curve = st.curve(cx, arg(a, 1))?;
            let x = st.bytes(cx, arg(a, 2))?;
            let y = st.bytes(cx, arg(a, 3))?;
            let d = if matches!(cx.type_of(arg(a, 4)), "undefined") {
                None
            } else {
                Some(Secret(st.bytes(cx, arg(a, 4))?))
            };
            let flen = curve.field_len();
            if x.len() != flen || y.len() != flen {
                return Err(st.data(cx, "Invalid JWK EC coordinate length"));
            }
            let mut point = vec![4u8];
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            if BoxedEcdsaPublicKey::from_sec1(curve, &point).is_err() {
                return Err(st.data(cx, "Invalid JWK EC public key"));
            }
            let m = match d {
                None => Material::EcPublic { curve, point },
                Some(d) => {
                    if d.0.len() != curve.order_len() {
                        return Err(st.data(cx, "Invalid JWK EC private key length"));
                    }
                    match BoxedEcdsaPrivateKey::from_bytes(curve, &d.0) {
                        Ok(sk) if sk.public_key().to_sec1() == point => {
                            Material::EcPrivate { curve, d, point }
                        }
                        _ => return Err(st.data(cx, "Invalid JWK EC private key")),
                    }
                }
            };
            cx.set_native_state(target, m);
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "ecExport",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let format = cx.to_string(arg(a, 1))?;
            let out = match (&m, format.as_str()) {
                (Material::EcPublic { point, .. }, "raw") => point.clone(),
                (Material::EcPublic { curve, point }, "spki") => {
                    let algid = encode_sequence(
                        &[oid_tlv(EC_PUBLIC_KEY_OID), oid_tlv(curve_oid(*curve))].concat(),
                    );
                    encode_sequence(&[algid, encode_bit_string(point)].concat())
                }
                (Material::EcPrivate { curve, d, .. }, "pkcs8") => {
                    match BoxedEcdsaPrivateKey::from_bytes(*curve, &d.0) {
                        Ok(sk) => sk.to_pkcs8_der(),
                        Err(_) => return Err(st.op(cx, "Invalid EC private key")),
                    }
                }
                _ => {
                    return Err(st.err(
                        cx,
                        "InvalidAccessError",
                        "The key type does not support this export format",
                    ));
                }
            };
            let out = Secret(out);
            st.ab(cx, &out.0)
        }),
    );
    add(
        interp,
        "ecExportJwk",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let (curve, point, d) = match &m {
                Material::EcPrivate { curve, d, point } => (*curve, point, Some(d)),
                Material::EcPublic { curve, point } => (*curve, point, None),
                _ => return Err(st.err(cx, "InvalidAccessError", "Not an EC key")),
            };
            let flen = curve.field_len();
            let mut parts = vec![st.u8(cx, &point[1..=flen])?, st.u8(cx, &point[1 + flen..])?];
            if let Some(d) = d {
                parts.push(st.u8(cx, &d.0)?);
            }
            Ok(cx.new_array(parts))
        }),
    );
    add(
        interp,
        "ecCurve",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let name = match m {
                Material::EcPrivate { curve, .. } | Material::EcPublic { curve, .. } => {
                    curve_name(curve)
                }
                _ => "",
            };
            Ok(cx.string(name))
        }),
    );
    add(
        interp,
        "ecdsaSign",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let data = st.bytes(cx, arg(a, 2))?;
            let Material::EcPrivate { curve, d, .. } = m else {
                return Err(st.err(cx, "InvalidAccessError", "Not an EC private key"));
            };
            let sig = BoxedEcdsaPrivateKey::from_bytes(curve, &d.0)
                .ok()
                .and_then(|sk| with_digest!(h, D => sk.sign::<D>(&data).ok()));
            match sig {
                Some(sig) => {
                    let out = sig.to_bytes(curve);
                    st.ab(cx, &out)
                }
                None => Err(st.op(cx, "ECDSA signing failed")),
            }
        }),
    );
    add(
        interp,
        "ecdsaVerify",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let h = st.hash(cx, arg(a, 1))?;
            let sig = st.bytes(cx, arg(a, 2))?;
            let data = st.bytes(cx, arg(a, 3))?;
            let Material::EcPublic { curve, point } = m else {
                return Err(st.err(cx, "InvalidAccessError", "Not an EC public key"));
            };
            let n = curve.order_len();
            let ok = sig.len() == 2 * n
                && BoxedEcdsaPublicKey::from_sec1(curve, &point).is_ok_and(|pk| {
                    let s = BoxedEcdsaSignature::from_components(
                        BoxedUint::from_be_bytes(&sig[..n]),
                        BoxedUint::from_be_bytes(&sig[n..]),
                    );
                    with_digest!(h, D => pk.verify::<D>(&data, &s).is_ok())
                });
            Ok(cx.boolean(ok))
        }),
    );
    add(
        interp,
        "ecdh",
        Box::new(move |cx, a| {
            let mine = st.material(cx, arg(a, 0))?;
            let theirs = st.material(cx, arg(a, 1))?;
            let (Material::EcPrivate { curve, d, .. }, Material::EcPublic { curve: c2, point }) =
                (mine, theirs)
            else {
                return Err(st.err(
                    cx,
                    "InvalidAccessError",
                    "ECDH needs a private and a public key",
                ));
            };
            if curve != c2 {
                return Err(st.err(
                    cx,
                    "InvalidAccessError",
                    "The ECDH keys are on different curves",
                ));
            }
            let shared = BoxedEcdhPrivateKey::from_bytes(curve, &d.0)
                .ok()
                .and_then(|sk| {
                    let pk = BoxedEcdsaPublicKey::from_sec1(curve, &point).ok()?;
                    sk.diffie_hellman(&pk).ok()
                });
            match shared {
                Some(s) => {
                    let s = Secret(s);
                    st.ab(cx, &s.0)
                }
                None => Err(st.op(cx, "ECDH key agreement failed")),
            }
        }),
    );

    // --- Ed25519 / X25519 (Secure Curves) --------------------------------------------
    add(
        interp,
        "okpGenerate",
        Box::new(move |cx, a| {
            let kind = st.okp(cx, arg(a, 2))?;
            let mut seed = [0u8; 32];
            purecrypto::rng::RngCore::fill_bytes(&mut OsRng, &mut seed);
            let public = kind.public_of(&seed);
            let private = Secret(seed.to_vec());
            seed.zeroize();
            cx.set_native_state(
                arg(a, 0),
                Material::Okp {
                    kind,
                    private: Some(private),
                    public,
                },
            );
            cx.set_native_state(
                arg(a, 1),
                Material::Okp {
                    kind,
                    private: None,
                    public,
                },
            );
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "okpImport",
        Box::new(move |cx, a| {
            let kind = st.okp(cx, arg(a, 1))?;
            let format = cx.to_string(arg(a, 2))?;
            let data = st.bytes(cx, arg(a, 3))?;
            let name = kind.name();
            let m = match format.as_str() {
                "raw" => match <[u8; 32]>::try_from(data.as_slice()) {
                    Ok(public) => Material::Okp {
                        kind,
                        private: None,
                        public,
                    },
                    Err(_) => {
                        let msg = format!("{name} raw keys must be exactly 32 bytes");
                        return Err(st.data(cx, &msg));
                    }
                },
                "spki" => match data.strip_prefix(kind.spki_prefix().as_slice()) {
                    Some(rest) if rest.len() == 32 => {
                        let mut public = [0u8; 32];
                        public.copy_from_slice(rest);
                        Material::Okp {
                            kind,
                            private: None,
                            public,
                        }
                    }
                    _ => {
                        let msg = format!("Invalid SPKI {name} public key");
                        return Err(st.data(cx, &msg));
                    }
                },
                "pkcs8" => {
                    let seed = match kind {
                        Okp::Ed25519 => {
                            Ed25519PrivateKey::from_pkcs8_der(&data).map(|k| k.to_bytes())
                        }
                        Okp::X25519 => {
                            X25519PrivateKey::from_pkcs8_der(&data).map(|k| k.to_bytes())
                        }
                    };
                    match seed {
                        Ok(mut seed) => {
                            let public = kind.public_of(&seed);
                            let private = Secret(seed.to_vec());
                            seed.zeroize();
                            Material::Okp {
                                kind,
                                private: Some(private),
                                public,
                            }
                        }
                        Err(_) => {
                            let msg = format!("Invalid PKCS#8 {name} private key");
                            return Err(st.data(cx, &msg));
                        }
                    }
                }
                _ => return Err(st.err(cx, "NotSupportedError", "Unsupported key format")),
            };
            let private = matches!(
                m,
                Material::Okp {
                    private: Some(_),
                    ..
                }
            );
            cx.set_native_state(arg(a, 0), m);
            Ok(cx.boolean(private))
        }),
    );
    add(
        interp,
        "okpImportJwk",
        Box::new(move |cx, a| {
            let kind = st.okp(cx, arg(a, 1))?;
            let x = st.bytes(cx, arg(a, 2))?;
            let Ok(public) = <[u8; 32]>::try_from(x.as_slice()) else {
                return Err(st.data(cx, "Invalid JWK 'x' length"));
            };
            let private = if matches!(cx.type_of(arg(a, 3)), "undefined") {
                None
            } else {
                let d = Secret(st.bytes(cx, arg(a, 3))?);
                let Ok(seed) = <&[u8; 32]>::try_from(d.0.as_slice()) else {
                    return Err(st.data(cx, "Invalid JWK 'd' length"));
                };
                if kind.public_of(seed) != public {
                    return Err(st.data(cx, "The JWK 'd' member does not match 'x'"));
                }
                Some(d)
            };
            cx.set_native_state(
                arg(a, 0),
                Material::Okp {
                    kind,
                    private,
                    public,
                },
            );
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "okpExport",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let format = cx.to_string(arg(a, 1))?;
            let out = match (&m, format.as_str()) {
                (
                    Material::Okp {
                        private: None,
                        public,
                        ..
                    },
                    "raw",
                ) => public.to_vec(),
                (
                    Material::Okp {
                        kind,
                        private: None,
                        public,
                    },
                    "spki",
                ) => [kind.spki_prefix().as_slice(), public].concat(),
                (
                    Material::Okp {
                        kind,
                        private: Some(d),
                        ..
                    },
                    "pkcs8",
                ) => [kind.pkcs8_prefix().as_slice(), &d.0].concat(),
                _ => {
                    return Err(st.err(
                        cx,
                        "InvalidAccessError",
                        "The key type does not support this export format",
                    ));
                }
            };
            let out = Secret(out);
            st.ab(cx, &out.0)
        }),
    );
    add(
        interp,
        "okpExportJwk",
        Box::new(move |cx, a| {
            let Material::Okp {
                private, public, ..
            } = st.material(cx, arg(a, 0))?
            else {
                return Err(st.err(cx, "InvalidAccessError", "Not an OKP key"));
            };
            let mut parts = vec![st.u8(cx, &public)?];
            if let Some(d) = private {
                parts.push(st.u8(cx, &d.0)?);
            }
            Ok(cx.new_array(parts))
        }),
    );
    add(
        interp,
        "edSign",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let data = st.bytes(cx, arg(a, 1))?;
            let Material::Okp {
                kind: Okp::Ed25519,
                private: Some(d),
                ..
            } = m
            else {
                return Err(st.err(cx, "InvalidAccessError", "Not an Ed25519 private key"));
            };
            let Ok(seed) = <[u8; 32]>::try_from(d.0.as_slice()) else {
                return Err(st.op(cx, "Invalid Ed25519 private key"));
            };
            let sig = Ed25519PrivateKey::from_bytes(seed).sign(&data).to_bytes();
            st.ab(cx, &sig)
        }),
    );
    add(
        interp,
        "edVerify",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let sig = st.bytes(cx, arg(a, 1))?;
            let data = st.bytes(cx, arg(a, 2))?;
            let Material::Okp {
                kind: Okp::Ed25519,
                private: None,
                public,
            } = m
            else {
                return Err(st.err(cx, "InvalidAccessError", "Not an Ed25519 public key"));
            };
            let ok = <[u8; 64]>::try_from(sig.as_slice()).is_ok_and(|s| {
                Ed25519PublicKey::from_bytes(public)
                    .verify(&data, &Ed25519Signature::from_bytes(s))
                    .is_ok()
            });
            Ok(cx.boolean(ok))
        }),
    );
    add(
        interp,
        "x25519",
        Box::new(move |cx, a| {
            let mine = st.material(cx, arg(a, 0))?;
            let theirs = st.material(cx, arg(a, 1))?;
            let (
                Material::Okp {
                    kind: Okp::X25519,
                    private: Some(d),
                    ..
                },
                Material::Okp {
                    kind: Okp::X25519,
                    private: None,
                    public,
                },
            ) = (mine, theirs)
            else {
                return Err(st.err(
                    cx,
                    "InvalidAccessError",
                    "X25519 needs a private and a public key",
                ));
            };
            let Ok(scalar) = <[u8; 32]>::try_from(d.0.as_slice()) else {
                return Err(st.op(cx, "Invalid X25519 private key"));
            };
            // An all-zero result (a small-order peer point) is an error.
            match X25519PrivateKey::from_bytes(scalar).diffie_hellman(&public) {
                Ok(shared) => {
                    let s = Secret(shared.to_vec());
                    st.ab(cx, &s.0)
                }
                Err(_) => Err(st.op(cx, "The X25519 shared secret is all zero")),
            }
        }),
    );

    // --- RSA ------------------------------------------------------------------------
    add(
        interp,
        "rsaGenerate",
        Box::new(move |cx, a| {
            let bits = cx.to_number(arg(a, 2))?;
            let e = st.bytes(cx, arg(a, 3))?;
            if !(256.0..=16384.0).contains(&bits) {
                return Err(st.op(cx, "Unsupported RSA modulusLength"));
            }
            let keys = [arg(a, 0), arg(a, 1)];
            job(cx, st, arg(a, 4), &keys, true, move || {
                let e = BoxedUint::from_be_bytes(&e);
                match BoxedRsaPrivateKey::try_generate(bits as usize, e, &mut OsRng, 0) {
                    Ok(sk) => {
                        let pk = sk.public_key();
                        let f: Finish =
                            Box::new(move |cx: &mut Ctx<'_>, _: St, kept: &[NanBox]| {
                                cx.set_native_state(kept[0], Material::RsaPrivate(Box::new(sk)));
                                cx.set_native_state(kept[1], Material::RsaPublic(Box::new(pk)));
                                Ok(cx.undefined())
                            });
                        Ok(f)
                    }
                    Err(_) => Err(("OperationError", "Unsupported RSA publicExponent".into())),
                }
            })
        }),
    );
    add(
        interp,
        "rsaImport",
        Box::new(move |cx, a| {
            let format = cx.to_string(arg(a, 1))?;
            let data = st.bytes(cx, arg(a, 2))?;
            let m = match format.as_str() {
                "spki" => match BoxedRsaPublicKey::from_spki_der_insecure(&data) {
                    Ok(k) => Material::RsaPublic(Box::new(k)),
                    Err(_) => return Err(st.data(cx, "Invalid SPKI RSA public key")),
                },
                "pkcs8" => match BoxedRsaPrivateKey::from_pkcs8_der_insecure(&data) {
                    Ok(k) => Material::RsaPrivate(Box::new(k)),
                    Err(_) => return Err(st.data(cx, "Invalid PKCS#8 RSA private key")),
                },
                _ => return Err(st.err(cx, "NotSupportedError", "Unsupported key format")),
            };
            cx.set_native_state(arg(a, 0), m);
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "rsaImportJwk",
        Box::new(move |cx, a| {
            let mut parts: Vec<Option<Secret>> = Vec::with_capacity(8);
            for i in 1..9 {
                let v = arg(a, i);
                parts.push(if matches!(cx.type_of(v), "undefined") {
                    None
                } else {
                    Some(Secret(st.bytes(cx, v)?))
                });
            }
            let u = |i: usize| parts[i].as_ref().map(|s| BoxedUint::from_be_bytes(&s.0));
            let (Some(n), Some(e)) = (u(0), u(1)) else {
                return Err(st.data(cx, "A JWK RSA key needs n and e"));
            };
            let m = match u(2) {
                None => match BoxedRsaPublicKey::try_new_insecure(n, e) {
                    Ok(k) => Material::RsaPublic(Box::new(k)),
                    Err(_) => return Err(st.data(cx, "Invalid JWK RSA public key")),
                },
                Some(d) => {
                    let (Some(p), Some(q), Some(dp), Some(dq), Some(qi)) =
                        (u(3), u(4), u(5), u(6), u(7))
                    else {
                        return Err(st.err(
                            cx,
                            "NotSupportedError",
                            "JWK RSA private keys without CRT parameters are not supported",
                        ));
                    };
                    match BoxedRsaPrivateKey::from_crt_components(n, e, d, p, q, dp, dq, qi) {
                        Ok(k) => Material::RsaPrivate(Box::new(k)),
                        Err(_) => return Err(st.data(cx, "Invalid JWK RSA private key")),
                    }
                }
            };
            cx.set_native_state(arg(a, 0), m);
            Ok(cx.undefined())
        }),
    );
    add(
        interp,
        "rsaExport",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let format = cx.to_string(arg(a, 1))?;
            let out = match (&m, format.as_str()) {
                (Material::RsaPublic(k), "spki") => k.to_spki_der(),
                (Material::RsaPrivate(k), "pkcs8") => k.to_pkcs8_der(),
                _ => {
                    return Err(st.err(
                        cx,
                        "InvalidAccessError",
                        "The key type does not support this export format",
                    ));
                }
            };
            let out = Secret(out);
            st.ab(cx, &out.0)
        }),
    );
    add(
        interp,
        "rsaExportJwk",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let comps: Vec<Vec<u8>> = match &m {
                Material::RsaPublic(k) => vec![uint_bytes(k.modulus()), uint_bytes(k.exponent())],
                Material::RsaPrivate(k) => match rsa_private_components(k) {
                    Some(c) => c,
                    None => return Err(st.op(cx, "RSA key export failed")),
                },
                _ => return Err(st.err(cx, "InvalidAccessError", "Not an RSA key")),
            };
            let mut out = Vec::with_capacity(comps.len());
            for c in comps {
                let c = Secret(c);
                out.push(st.u8(cx, &c.0)?);
            }
            Ok(cx.new_array(out))
        }),
    );
    add(
        interp,
        "rsaInfo",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let Some(pk) = rsa_public_of(&m) else {
                return Err(st.err(cx, "InvalidAccessError", "Not an RSA key"));
            };
            let bits = cx.number(pk.modulus().bit_len() as f64);
            let e = st.u8(cx, &uint_bytes(pk.exponent()))?;
            Ok(cx.new_array(vec![bits, e]))
        }),
    );
    add(
        interp,
        "rsaSign",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let pss = cx.to_string(arg(a, 1))? == "pss";
            let h = st.hash(cx, arg(a, 2))?;
            let salt = cx.to_number(arg(a, 3))? as usize;
            let data = st.bytes(cx, arg(a, 4))?;
            let Material::RsaPrivate(k) = m else {
                return Err(st.err(cx, "InvalidAccessError", "Not an RSA private key"));
            };
            job(cx, st, arg(a, 5), &[], true, move || {
                let r = if pss {
                    with_digest!(h, D => k.sign_pss_with_salt_len::<D, _>(&data, salt, &mut OsRng))
                } else {
                    with_digest!(h, D => k.sign_pkcs1v15::<D>(&data))
                };
                match r {
                    Ok(sig) => Ok(bytes_out(sig)),
                    Err(_) => Err(("OperationError", "RSA signing failed".into())),
                }
            })
        }),
    );
    add(
        interp,
        "rsaVerify",
        Box::new(move |cx, a| {
            let m = st.material(cx, arg(a, 0))?;
            let pss = cx.to_string(arg(a, 1))? == "pss";
            let h = st.hash(cx, arg(a, 2))?;
            let salt = cx.to_number(arg(a, 3))? as usize;
            let sig = st.bytes(cx, arg(a, 4))?;
            let data = st.bytes(cx, arg(a, 5))?;
            let Material::RsaPublic(k) = m else {
                return Err(st.err(cx, "InvalidAccessError", "Not an RSA public key"));
            };
            let ok = if pss {
                with_digest!(h, D => k.verify_pss_with_salt_len::<D>(&data, &sig, salt).is_ok())
            } else {
                with_digest!(h, D => k.verify_pkcs1v15::<D>(&data, &sig).is_ok())
            };
            Ok(cx.boolean(ok))
        }),
    );
    add(
        interp,
        "rsaOaep",
        Box::new(move |cx, a| {
            let enc = cx.to_boolean(arg(a, 0));
            let m = st.material(cx, arg(a, 1))?;
            let h = st.hash(cx, arg(a, 2))?;
            let label = st.opt_bytes(cx, arg(a, 3))?;
            let data = st.bytes(cx, arg(a, 4))?;
            if !matches!(
                (&m, enc),
                (Material::RsaPublic(_), true) | (Material::RsaPrivate(_), false)
            ) {
                return Err(st.err(cx, "InvalidAccessError", "Wrong RSA key type"));
            }
            // Decryption is a private-key exponentiation: run it off the loop.
            job(cx, st, arg(a, 5), &[], !enc, move || {
                let r = match &m {
                    Material::RsaPrivate(k) => {
                        with_digest!(h, D => k.decrypt_oaep::<D>(&data, &label))
                    }
                    Material::RsaPublic(k) => {
                        with_digest!(h, D => k.encrypt_oaep::<D, _>(&data, &label, &mut OsRng))
                    }
                    _ => return Err(("InvalidAccessError", "Wrong RSA key type".into())),
                };
                match r {
                    Ok(out) => Ok(secret_out(Secret(out))),
                    Err(_) => Err((
                        "OperationError",
                        "The operation failed for an operation-specific reason".into(),
                    )),
                }
            })
        }),
    );

    interp.with_ctx(|cx| {
        let o = cx.persistent(obj);
        cx.release_persistent(obj);
        o
    })
}
