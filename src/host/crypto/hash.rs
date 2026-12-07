//! Hashing for `node:crypto`: `createHash` / `hash()` (every digest Node's
//! OpenSSL build lists that `purecrypto` implements, plus the SHAKE XOFs),
//! `createHmac`, and the hash-based KDFs (`pbkdf2`, `hkdf`) plus `scrypt`.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use purecrypto::dispatch_digest;
use purecrypto::hash::{ExtendableOutput, HashAlgorithm, Hasher, Shake128, Shake256, XofReader};
use purecrypto::zeroize::Zeroize;

use super::{NodeError, R, arg, bytes, bytes_out, job, string, usize_arg, wrap};
use crate::host::buffer::{Enc, arg_type, decode_to_js, encode_str, has_surrogate, make_buffer};
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

/// A digest `node:crypto` accepts by name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Alg {
    Fixed(HashAlgorithm),
    Shake128,
    Shake256,
}

impl Alg {
    /// The default output length (bytes): the digest size, or for the
    /// SHAKEs the security level OpenSSL uses (16 / 32).
    pub(super) fn default_len(self) -> usize {
        match self {
            Alg::Fixed(h) => h.output_len(),
            Alg::Shake128 => 16,
            Alg::Shake256 => 32,
        }
    }
}

crate::strtab::str_table! {
    /// The names `crypto.getHashes()` reports (Node 22's list, minus the
    /// digests `purecrypto` lacks).
    pub(super) static HASH_NAMES = [
        "RSA-MD5",
        "RSA-RIPEMD160",
        "RSA-SHA1",
        "RSA-SHA1-2",
        "RSA-SHA224",
        "RSA-SHA256",
        "RSA-SHA3-224",
        "RSA-SHA3-256",
        "RSA-SHA3-384",
        "RSA-SHA3-512",
        "RSA-SHA384",
        "RSA-SHA512",
        "RSA-SHA512/224",
        "RSA-SHA512/256",
        "RSA-SM3",
        "blake2b512",
        "blake2s256",
        "id-rsassa-pkcs1-v1_5-with-sha3-224",
        "id-rsassa-pkcs1-v1_5-with-sha3-256",
        "id-rsassa-pkcs1-v1_5-with-sha3-384",
        "id-rsassa-pkcs1-v1_5-with-sha3-512",
        "md5",
        "md5WithRSAEncryption",
        "ripemd",
        "ripemd160",
        "ripemd160WithRSA",
        "rmd160",
        "sha1",
        "sha1WithRSAEncryption",
        "sha224",
        "sha224WithRSAEncryption",
        "sha256",
        "sha256WithRSAEncryption",
        "sha3-224",
        "sha3-256",
        "sha3-384",
        "sha3-512",
        "sha384",
        "sha384WithRSAEncryption",
        "sha512",
        "sha512-224",
        "sha512-224WithRSAEncryption",
        "sha512-256",
        "sha512-256WithRSAEncryption",
        "sha512WithRSAEncryption",
        "shake128",
        "shake256",
        "sm3",
        "sm3WithRSAEncryption",
        "ssl3-md5",
        "ssl3-sha1",
    ];
}

/// Resolves a digest name the way Node's OpenSSL does (case-insensitively,
/// with its RSA-signature and `SHA2-` / `SHA-` aliases).
pub(super) fn resolve(name: &str) -> Option<Alg> {
    use HashAlgorithm as H;
    // (Names are usually lowercase already: no copy then.)
    let lower;
    let n = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = name.to_ascii_lowercase();
        lower.as_str()
    } else {
        name
    };
    let n = n.strip_prefix("rsa-").unwrap_or(n);
    let n = n
        .strip_suffix("withrsaencryption")
        .or_else(|| n.strip_suffix("withrsa"))
        .unwrap_or(n);
    let n = n
        .strip_prefix("id-rsassa-pkcs1-v1_5-with-")
        .or_else(|| n.strip_prefix("ssl3-"))
        .unwrap_or(n);
    Some(Alg::Fixed(match n {
        "md5" => H::Md5,
        "sha1" | "sha-1" | "sha1-2" => H::Sha1,
        "sha224" | "sha-224" | "sha2-224" => H::Sha224,
        "sha256" | "sha-256" | "sha2-256" => H::Sha256,
        "sha384" | "sha-384" | "sha2-384" => H::Sha384,
        "sha512" | "sha-512" | "sha2-512" => H::Sha512,
        "sha512-224" | "sha2-512/224" | "sha-512/224" => H::Sha512_224,
        "sha512-256" | "sha2-512/256" | "sha-512/256" => H::Sha512_256,
        // (`sha512/224` is only an alias in its `RSA-` spelling.)
        "sha512/224" if name.len() > 10 => H::Sha512_224,
        "sha512/256" if name.len() > 10 => H::Sha512_256,
        "sha3-224" => H::Sha3_224,
        "sha3-256" => H::Sha3_256,
        "sha3-384" => H::Sha3_384,
        "sha3-512" => H::Sha3_512,
        "ripemd160" | "ripemd" | "rmd160" | "ripemd-160" => H::Ripemd160,
        "blake2b512" => H::Blake2b512,
        "blake2s256" => H::Blake2s256,
        "sm3" => H::Sm3,
        "shake128" => return Some(Alg::Shake128),
        "shake256" => return Some(Alg::Shake256),
        _ => return None,
    }))
}

/// The running state of a `Hash` object.
#[derive(Clone)]
pub(super) enum HashState {
    Fixed(Box<Hasher>),
    Shake128(Box<Shake128>),
    Shake256(Box<Shake256>),
}

impl HashState {
    pub(super) fn new(alg: Alg) -> Self {
        match alg {
            Alg::Fixed(h) => HashState::Fixed(Box::new(Hasher::new(h))),
            Alg::Shake128 => HashState::Shake128(Box::new(<Shake128 as ExtendableOutput>::new())),
            Alg::Shake256 => HashState::Shake256(Box::new(<Shake256 as ExtendableOutput>::new())),
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            HashState::Fixed(h) => h.update(data),
            HashState::Shake128(h) => ExtendableOutput::update(&mut **h, data),
            HashState::Shake256(h) => ExtendableOutput::update(&mut **h, data),
        }
    }

    /// The digest (`len` bytes for a SHAKE; the fixed size otherwise).
    pub(super) fn finish(self, len: usize) -> Vec<u8> {
        match self {
            HashState::Fixed(h) => h.finalize().to_vec(),
            HashState::Shake128(h) => {
                let mut out = vec![0u8; len];
                h.finalize_xof().read(&mut out);
                out
            }
            HashState::Shake256(h) => {
                let mut out = vec![0u8; len];
                h.finalize_xof().read(&mut out);
                out
            }
        }
    }
}

/// HMAC (RFC 2104) over a runtime-selected digest: the keyed inner and
/// outer states, so a copy restarts a computation without re-keying.
#[derive(Clone)]
pub(super) struct DynHmac {
    inner: Box<Hasher>,
    outer: Box<Hasher>,
}

impl DynHmac {
    pub(super) fn new(alg: HashAlgorithm, key: &[u8]) -> Self {
        let bl = alg.block_len();
        let mut k = if key.len() > bl {
            alg.digest(key).to_vec()
        } else {
            key.to_vec()
        };
        k.resize(bl, 0);
        let mut inner = Box::new(Hasher::new(alg));
        let mut outer = Box::new(Hasher::new(alg));
        let mut pad = vec![0u8; bl];
        for (p, b) in pad.iter_mut().zip(&k) {
            *p = b ^ 0x36;
        }
        inner.update(&pad);
        for (p, b) in pad.iter_mut().zip(&k) {
            *p = b ^ 0x5c;
        }
        outer.update(&pad);
        pad.zeroize();
        k.zeroize();
        DynHmac { inner, outer }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub(super) fn finish(self) -> Vec<u8> {
        let DynHmac { inner, mut outer } = self;
        let ih = inner.finalize();
        outer.update(ih.as_slice());
        outer.finalize().to_vec()
    }
}

/// One-shot digest of `data` with `alg`.
pub(super) fn digest(alg: Alg, data: &[u8], len: usize) -> Vec<u8> {
    let mut h = HashState::new(alg);
    h.update(data);
    h.finish(len)
}

/// A JS-supplied hash name, resolved (`None` for an unknown name). A
/// string is read in place; anything else is converted first.
fn alg_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Alg>, NanBox> {
    let direct = cx
        .with_string_wtf8(v, |b| core::str::from_utf8(b).ok().map(resolve))
        .flatten();
    if let Some(alg) = direct {
        return Ok(alg);
    }
    let s = string(cx, v)?;
    Ok(resolve(&s))
}

/// Gives a new `Hash` / `Hmac` its own `_options` (Node's LazyTransform
/// keeps the options there), written directly as an own data property.
fn set_options(cx: &mut Ctx<'_>, target: NanBox, options: NanBox) {
    if cx.is_object(target) {
        cx.set(target, "_options", options);
    }
}

/// A `Hash` object's native state: the running digest (`None` once
/// `digest()` ran) and the output length (bytes).
struct HashObj {
    st: Option<HashState>,
    len: usize,
}

/// An `Hmac` object's native state (`None` once `digest()` ran).
struct HmacObj {
    st: Option<DynHmac>,
}

fn finalized(cx: &mut Ctx<'_>) -> NanBox {
    NodeError::err("ERR_CRYPTO_HASH_FINALIZED", "Digest already called").throw(cx)
}

/// A `Hash` / `Hmac` method called on something that is not one: the
/// TypeError Node's methods raise reading their internal state off it.
fn foreign_this(cx: &mut Ctx<'_>, this: NanBox) -> NanBox {
    let slot = if this.is_undefined() || this.is_null() {
        "kState"
    } else {
        "kFinalized"
    };
    let msg = alloc::format!("Cannot read properties of undefined (reading 'Symbol({slot})')");
    cx.type_error(&msg)
}

/// The `outputLength` option: `undefined`, or a number the JS side checked.
fn xof_len(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<usize>, NanBox> {
    if v.is_undefined() {
        Ok(None)
    } else {
        usize_arg(cx, v).map(Some)
    }
}

/// The output length of a new hash of `alg` (`outputLength` `want`):
/// Node's error for a non-XOF digest asked for another length.
fn out_len(cx: &mut Ctx<'_>, alg: Alg, want: Option<usize>) -> Result<usize, NanBox> {
    match want {
        None => Ok(alg.default_len()),
        Some(n) if matches!(alg, Alg::Fixed(_)) && n != alg.default_len() => Err(NodeError::ossl(
            "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH",
            "030000B2",
            "digital envelope routines",
            "not XOF or invalid length",
        )
        .throw(cx)),
        Some(n) => Ok(n),
    }
}

/// Attaches `state` to `target` (the JS `Hash` / `Hmac` itself, so no
/// separate handle object or property is needed) and returns it; a fresh
/// object when `target` is not an object.
fn attach<T: core::any::Any>(cx: &mut Ctx<'_>, target: NanBox, state: T) -> NanBox {
    if cx.is_object(target) {
        cx.set_native_state(target, state);
        target
    } else {
        wrap(cx, state)
    }
}

/// `hashNew(name, outputLength?, target?, options?)` → `target` (or a
/// fresh object) carrying the hash state, with `options` as its own
/// `_options`; `null` for an unknown digest.
fn hash_new(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let Some(alg) = alg_arg(cx, arg(a, 0))? else {
        return Ok(cx.null());
    };
    let want = xof_len(cx, arg(a, 1))?;
    let len = out_len(cx, alg, want)?;
    let st = HashState::new(alg);
    let o = attach(cx, arg(a, 2), RefCell::new(HashObj { st: Some(st), len }));
    set_options(cx, arg(a, 2), arg(a, 3));
    Ok(o)
}

/// `hashCopy(h, outputLength?, target?, options?)` → `target` (or a fresh
/// object) in `h`'s state, with `options` as its own `_options`.
fn hash_copy(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let st = cx
        .native_state::<RefCell<HashObj>>(arg(a, 0))
        .and_then(|s| s.borrow().st.clone());
    let Some(st) = st else {
        return Err(finalized(cx));
    };
    let alg = match &st {
        HashState::Fixed(h) => Alg::Fixed(h.algorithm()),
        HashState::Shake128(_) => Alg::Shake128,
        HashState::Shake256(_) => Alg::Shake256,
    };
    let want = xof_len(cx, arg(a, 1))?;
    let len = out_len(cx, alg, want)?;
    let o = attach(cx, arg(a, 2), RefCell::new(HashObj { st: Some(st), len }));
    set_options(cx, arg(a, 2), arg(a, 3));
    Ok(o)
}

/// An `update(data, encoding)` input encoding: Node falls back to UTF-8 for
/// a name it does not know.
fn input_enc(cx: &mut Ctx<'_>, v: NanBox) -> Result<Enc, NanBox> {
    if v.is_undefined() || v.is_null() || cx.type_of(v) != "string" {
        return Ok(Enc::Utf8);
    }
    let s = cx.to_string(v)?;
    Ok(Enc::parse(&s).unwrap_or(Enc::Utf8))
}

/// Feeds the bytes of `data` — a string in the encoding `enc_v`, or an
/// `ArrayBufferView` — to `feed`, without copying a UTF-8 string or a view.
/// `Err` is the thrown `ERR_INVALID_ARG_TYPE` / `ERR_INVALID_ARG_VALUE`.
fn with_data(
    cx: &mut Ctx<'_>,
    data: NanBox,
    enc_v: NanBox,
    feed: &mut dyn FnMut(&Ctx<'_>, &[u8]),
) -> Result<(), NanBox> {
    if cx.type_of(data) == "string" {
        let enc = input_enc(cx, enc_v)?;
        if enc == Enc::Hex && cx.string_utf16_len(data).unwrap_or(0) % 2 == 1 {
            let len = cx.string_utf16_len(data).unwrap_or(0);
            let shown = cx.to_string(enc_v)?;
            return Err(NodeError::type_err(
                "ERR_INVALID_ARG_VALUE",
                alloc::format!(
                    "The argument 'encoding' is invalid for data of length {len}. Received '{shown}'"
                ),
            )
            .throw(cx));
        }
        // (Plain UTF-8 is fed in place, in the same pass; anything else is
        // encoded first.)
        let cx_ref: &Ctx<'_> = cx;
        let owned = cx_ref
            .with_string_wtf8(data, |b| {
                if enc == Enc::Utf8 && !has_surrogate(b) {
                    feed(cx_ref, b);
                    None
                } else {
                    Some(encode_str(b, enc))
                }
            })
            .flatten();
        if let Some(b) = owned {
            feed(cx, &b);
        }
        return Ok(());
    }
    if cx.typed_array_info(data).is_some()
        || matches!(
            cx.buffer_kind(data),
            Some(crate::nbexec::BufferKind::DataView)
        )
    {
        let cx_ref: &Ctx<'_> = cx;
        cx_ref.with_bytes(data, |b| feed(cx_ref, b));
        return Ok(());
    }
    Err(arg_type(
        cx,
        "data",
        "of type string or an instance of Buffer, TypedArray, or DataView",
        data,
    ))
}

/// A digest's output: a string in the encoding `enc` names, else a
/// `Buffer` (`undefined`, `"buffer"` and unknown names alike).
fn output(cx: &mut Ctx<'_>, bytes: Vec<u8>, enc: NanBox) -> R {
    if cx.to_boolean(enc) {
        let s = if cx.type_of(enc) == "string" {
            cx.with_string_wtf8(enc, |b| core::str::from_utf8(b).ok().and_then(Enc::parse))
                .flatten()
        } else {
            let s = cx.to_string(enc)?;
            Enc::parse(&s)
        };
        if let Some(e) = s {
            return Ok(decode_to_js(cx, &bytes, e));
        }
    }
    make_buffer(cx, bytes)
}

/// `Hash.prototype.update(data, encoding)` → `this`.
fn hash_update(cx: &mut Ctx<'_>, h: NanBox, a: &[NanBox]) -> R {
    let live = match cx.native_state::<RefCell<HashObj>>(h) {
        Some(s) => s.borrow().st.is_some(),
        None => return Err(foreign_this(cx, h)),
    };
    if !live {
        return Err(finalized(cx));
    }
    with_data(cx, arg(a, 0), arg(a, 1), &mut |cx, b| {
        if let Some(s) = cx.native_state::<RefCell<HashObj>>(h)
            && let Some(st) = s.borrow_mut().st.as_mut()
        {
            st.update(b);
        }
    })?;
    Ok(h)
}

/// `Hash.prototype.digest(encoding)` → the digest, encoded (the state is
/// consumed).
fn hash_digest(cx: &mut Ctx<'_>, h: NanBox, a: &[NanBox]) -> R {
    let Some(state) = cx.native_state::<RefCell<HashObj>>(h) else {
        return Err(foreign_this(cx, h));
    };
    let taken = {
        let mut s = state.borrow_mut();
        let len = s.len;
        s.st.take().map(|st| (st, len))
    };
    match taken {
        Some((st, len)) => output(cx, st.finish(len), arg(a, 0)),
        None => Err(finalized(cx)),
    }
}

/// `hashOnce(name, data, encoding)` → the encoded digest (`crypto.hash`),
/// or `null` for an unknown digest.
fn hash_once(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let Some(alg) = alg_arg(cx, arg(a, 0))? else {
        return Ok(cx.null());
    };
    let mut st = Some(HashState::new(alg));
    with_data(cx, arg(a, 1), NanBox::undefined(), &mut |_, b| {
        if let Some(s) = st.as_mut() {
            s.update(b);
        }
    })?;
    let out = st.map(|s| s.finish(alg.default_len())).unwrap_or_default();
    output(cx, out, arg(a, 2))
}

/// `hmacNew(name, key, target?, options?)` → `target` (or a fresh object)
/// carrying the HMAC state, with `options` as its own `_options`; `null` for
/// an unknown digest. A string key is UTF-8.
fn hmac_new(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let alg = match alg_arg(cx, arg(a, 0))? {
        Some(Alg::Fixed(h)) => h,
        Some(_) => {
            return Err(NodeError::ossl(
                "ERR_OSSL_EVP_INVALID_DIGEST",
                "1C8000A1",
                "Provider routines",
                "invalid digest",
            )
            .throw(cx));
        }
        None => return Ok(cx.null()),
    };
    let mut key = bytes(cx, arg(a, 1))?;
    let st = DynHmac::new(alg, &key);
    key.zeroize();
    let o = attach(cx, arg(a, 2), RefCell::new(HmacObj { st: Some(st) }));
    set_options(cx, arg(a, 2), arg(a, 3));
    Ok(o)
}

/// `Hmac.prototype.update(data, encoding)` → `this`.
fn hmac_update(cx: &mut Ctx<'_>, h: NanBox, a: &[NanBox]) -> R {
    let live = match cx.native_state::<RefCell<HmacObj>>(h) {
        Some(s) => s.borrow().st.is_some(),
        None => return Err(foreign_this(cx, h)),
    };
    if !live {
        return Err(finalized(cx));
    }
    with_data(cx, arg(a, 0), arg(a, 1), &mut |cx, b| {
        if let Some(s) = cx.native_state::<RefCell<HmacObj>>(h)
            && let Some(st) = s.borrow_mut().st.as_mut()
        {
            st.update(b);
        }
    })?;
    Ok(h)
}

/// `Hmac.prototype.digest(encoding)` → the MAC, encoded; empty once
/// finalized (Node's behavior for a second `digest()`).
fn hmac_digest(cx: &mut Ctx<'_>, h: NanBox, a: &[NanBox]) -> R {
    let Some(state) = cx.native_state::<RefCell<HmacObj>>(h) else {
        return Err(foreign_this(cx, h));
    };
    let st = state.borrow_mut().st.take();
    let out = st.map(DynHmac::finish).unwrap_or_default();
    output(cx, out, arg(a, 0))
}

/// `hashes()` → the `getHashes()` list.
fn hashes(cx: &mut Ctx<'_>, _a: &[NanBox]) -> R {
    let v: Vec<NanBox> = HASH_NAMES.iter().map(|n| cx.string(n)).collect();
    Ok(cx.new_array(v))
}

/// `hashInfo(name)` → `[outputLength, blockLength]` or `null`.
fn hash_info(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    match alg_arg(cx, arg(a, 0))? {
        Some(Alg::Fixed(h)) => {
            let o = cx.number(h.output_len() as f64);
            let b = cx.number(h.block_len() as f64);
            Ok(cx.new_array(vec![o, b]))
        }
        Some(alg) => {
            let o = cx.number(alg.default_len() as f64);
            let b = cx.number(if alg == Alg::Shake128 { 168.0 } else { 136.0 });
            Ok(cx.new_array(vec![o, b]))
        }
        None => Ok(cx.null()),
    }
}

/// PBKDF2-HMAC over `alg` into `out`.
fn pbkdf2_into(alg: HashAlgorithm, pass: &[u8], salt: &[u8], iter: u32, out: &mut [u8]) -> bool {
    dispatch_digest!(alg, |D| {
        purecrypto::kdf::try_pbkdf2::<D>(pass, salt, iter, out).is_ok()
    }, _ => false)
}

/// `pbkdf2(pass, salt, iterations, keylen, digest, cb?)`.
fn pbkdf2(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let mut pass = bytes(cx, arg(a, 0))?;
    let salt = bytes(cx, arg(a, 1))?;
    let iter = usize_arg(cx, arg(a, 2))?;
    let keylen = usize_arg(cx, arg(a, 3))?;
    let name = string(cx, arg(a, 4))?;
    let alg = match resolve(&name) {
        Some(Alg::Fixed(h)) => h,
        _ => {
            pass.zeroize();
            return Err(NodeError::type_err(
                "ERR_CRYPTO_INVALID_DIGEST",
                alloc::format!("Invalid digest: {name}"),
            )
            .throw(cx));
        }
    };
    job(cx, arg(a, 5), move || {
        let mut out = vec![0u8; keylen];
        let ok = keylen > 0
            && pbkdf2_into(
                alg,
                &pass,
                &salt,
                u32::try_from(iter).unwrap_or(u32::MAX),
                &mut out,
            );
        pass.zeroize();
        if ok {
            Ok(bytes_out(out))
        } else {
            Err(NodeError::plain("Deriving bits failed"))
        }
    })
}

/// HKDF (RFC 5869) over `alg` into `out`.
fn hkdf_into(alg: HashAlgorithm, ikm: &[u8], salt: &[u8], info: &[u8], out: &mut [u8]) -> bool {
    dispatch_digest!(alg, |D| {
        purecrypto::kdf::try_hkdf::<D>(salt, ikm, info, out).is_ok()
    }, _ => false)
}

/// `hkdf(digest, ikm, salt, info, keylen, cb?)` → the derived bytes.
fn hkdf(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let name = string(cx, arg(a, 0))?;
    let Some(Alg::Fixed(alg)) = resolve(&name) else {
        return Err(NodeError::type_err(
            "ERR_CRYPTO_INVALID_DIGEST",
            alloc::format!("Invalid digest: {name}"),
        )
        .throw(cx));
    };
    let mut ikm = bytes(cx, arg(a, 1))?;
    let salt = bytes(cx, arg(a, 2))?;
    let info = bytes(cx, arg(a, 3))?;
    let keylen = usize_arg(cx, arg(a, 4))?;
    if keylen > 255 * alg.output_len() {
        ikm.zeroize();
        return Err(NodeError::range("ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length").throw(cx));
    }
    job(cx, arg(a, 5), move || {
        let mut out = vec![0u8; keylen];
        let ok = keylen == 0 || hkdf_into(alg, &ikm, &salt, &info, &mut out);
        ikm.zeroize();
        if ok {
            Ok(bytes_out(out))
        } else {
            Err(NodeError::plain("HKDF failed"))
        }
    })
}

/// `scrypt(pass, salt, N, r, p, maxmem, keylen, cb?)`.
fn scrypt(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let mut pass = bytes(cx, arg(a, 0))?;
    let salt = bytes(cx, arg(a, 1))?;
    let n = cx.to_number(arg(a, 2))?;
    let r = cx.to_number(arg(a, 3))?;
    let p = cx.to_number(arg(a, 4))?;
    let maxmem = cx.to_number(arg(a, 5))?;
    let keylen = usize_arg(cx, arg(a, 6))?;
    // N must be a power of two > 1; OpenSSL's memory estimate is
    // 128·r·(N + p + 2) bytes (rounded the way it rounds).
    let n_ok = n >= 2.0 && n.fract() == 0.0 && (n as u64).is_power_of_two();
    let mem = 128.0 * r * (n + p + 2.0);
    let r_ok = r >= 1.0 && r.fract() == 0.0 && r <= f64::from(u32::MAX);
    let p_ok = p >= 1.0 && p.fract() == 0.0 && p <= f64::from(u32::MAX);
    let log_n = if n_ok {
        (n as u64).trailing_zeros() as u8
    } else {
        0
    };
    let rel_ok = n_ok && r_ok && (16.0 * r > f64::from(log_n)) && r * n < f64::from(1u32 << 30);
    if !(n_ok && r_ok && p_ok && rel_ok) || mem > maxmem {
        pass.zeroize();
        let msg = if n_ok && r_ok && p_ok && rel_ok {
            "Invalid scrypt params: error:030000AC:digital envelope routines::memory limit exceeded"
        } else {
            "Invalid scrypt params"
        };
        return Err(NodeError::range("ERR_CRYPTO_INVALID_SCRYPT_PARAMS", msg).throw(cx));
    }
    let (r, p) = (r as u32, p as u32);
    job(cx, arg(a, 7), move || {
        let mut out = vec![0u8; keylen];
        let res = if keylen == 0 {
            Ok(())
        } else {
            purecrypto::kdf::scrypt::scrypt(&pass, &salt, log_n, r, p, &mut out)
        };
        pass.zeroize();
        match res {
            Ok(()) => Ok(bytes_out(out)),
            Err(_) => Err(NodeError::range(
                "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
                "Invalid scrypt params",
            )),
        }
    })
}

/// `Hash` / `Hmac` prototype methods: `(key, name, length, method)`.
pub(super) const METHODS: &[(&str, &str, u32, super::Method)] = &[
    ("hashUpdate", "update", 2, hash_update),
    ("hashDigest", "digest", 1, hash_digest),
    ("hmacUpdate", "update", 2, hmac_update),
    ("hmacDigest", "digest", 1, hmac_digest),
];

pub(super) const PRIMS: &[(&str, super::Prim)] = &[
    ("hashNew", hash_new),
    ("hashCopy", hash_copy),
    ("hashOnce", hash_once),
    ("hmacNew", hmac_new),
    ("hashes", hashes),
    ("hashInfo", hash_info),
    ("pbkdf2", pbkdf2),
    ("hkdf", hkdf),
    ("scrypt", scrypt),
];
