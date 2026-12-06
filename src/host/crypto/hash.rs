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

/// The names `crypto.getHashes()` reports (Node 22's list, minus the
/// digests `purecrypto` lacks).
pub(super) const HASH_NAMES: &[&str] = &[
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

/// Resolves a digest name the way Node's OpenSSL does (case-insensitively,
/// with its RSA-signature and `SHA2-` / `SHA-` aliases).
pub(super) fn resolve(name: &str) -> Option<Alg> {
    use HashAlgorithm as H;
    let n = name.to_ascii_lowercase();
    let n = n.strip_prefix("rsa-").unwrap_or(&n);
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

/// A JS-supplied hash name, resolved (`None` for an unknown name).
fn alg_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Alg>, NanBox> {
    let s = string(cx, v)?;
    Ok(resolve(&s))
}

fn unknown_digest(cx: &mut Ctx<'_>) -> NanBox {
    NodeError::plain("Digest method not supported").throw(cx)
}

/// `hashNew(name)` → a hash object, or `null` for an unknown digest.
fn hash_new(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    match alg_arg(cx, arg(a, 0))? {
        Some(alg) => {
            let o = wrap(cx, RefCell::new(Some(HashState::new(alg))));
            let len = cx.number(alg.default_len() as f64);
            let xof = cx.boolean(!matches!(alg, Alg::Fixed(_)));
            cx.set(o, "len", len);
            cx.set(o, "xof", xof);
            Ok(o)
        }
        None => Ok(cx.null()),
    }
}

/// `hashUpdate(h, data)`.
fn hash_update(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let data = bytes(cx, arg(a, 1))?;
    if let Some(s) = cx.native_state::<RefCell<Option<HashState>>>(arg(a, 0))
        && let Some(h) = s.borrow_mut().as_mut()
    {
        h.update(&data);
    }
    Ok(cx.undefined())
}

/// `hashDigest(h, len)` → the digest bytes (the state is consumed).
fn hash_digest(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let len = usize_arg(cx, arg(a, 1))?;
    let st = cx
        .native_state::<RefCell<Option<HashState>>>(arg(a, 0))
        .and_then(|s| s.borrow_mut().take());
    match st {
        Some(h) => Ok(cx.new_uint8_array(h.finish(len))),
        None => Err(NodeError::err("ERR_CRYPTO_HASH_FINALIZED", "Digest already called").throw(cx)),
    }
}

/// `hashCopy(h)` → a new hash object in the same state.
fn hash_copy(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let st = cx
        .native_state::<RefCell<Option<HashState>>>(arg(a, 0))
        .and_then(|s| s.borrow().clone());
    match st {
        Some(h) => Ok(wrap(cx, RefCell::new(Some(h)))),
        None => Err(NodeError::err("ERR_CRYPTO_HASH_FINALIZED", "Digest already called").throw(cx)),
    }
}

/// `hashOnce(name, data, len)` → digest bytes (`crypto.hash`); throws for
/// an unknown digest.
fn hash_once(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let Some(alg) = alg_arg(cx, arg(a, 0))? else {
        return Err(unknown_digest(cx));
    };
    let data = bytes(cx, arg(a, 1))?;
    let len = if cx.type_of(arg(a, 2)) == "number" {
        usize_arg(cx, arg(a, 2))?
    } else {
        alg.default_len()
    };
    Ok(cx.new_uint8_array(digest(alg, &data, len)))
}

/// `hmacNew(name, key)` → an HMAC object, or `null` for an unknown digest.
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
    Ok(wrap(cx, RefCell::new(Some(st))))
}

fn hmac_update(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let data = bytes(cx, arg(a, 1))?;
    if let Some(s) = cx.native_state::<RefCell<Option<DynHmac>>>(arg(a, 0))
        && let Some(h) = s.borrow_mut().as_mut()
    {
        h.update(&data);
    }
    Ok(cx.undefined())
}

/// `hmacDigest(h)` → the MAC; an empty buffer once finalized (Node's
/// behavior for a second `digest()`).
fn hmac_digest(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let st = cx
        .native_state::<RefCell<Option<DynHmac>>>(arg(a, 0))
        .and_then(|s| s.borrow_mut().take());
    let out = st.map(DynHmac::finish).unwrap_or_default();
    Ok(cx.new_uint8_array(out))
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
        let ok = keylen == 0
            || pbkdf2_into(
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
            Err(NodeError::plain("PBKDF2 failed"))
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
            "Invalid scrypt params: error:03000082:digital envelope routines::invalid key length"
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

pub(super) const PRIMS: &[(&str, fn(&mut Ctx<'_>, &[NanBox]) -> R)] = &[
    ("hashNew", hash_new),
    ("hashUpdate", hash_update),
    ("hashDigest", hash_digest),
    ("hashCopy", hash_copy),
    ("hashOnce", hash_once),
    ("hmacNew", hmac_new),
    ("hmacUpdate", hmac_update),
    ("hmacDigest", hmac_digest),
    ("hashes", hashes),
    ("hashInfo", hash_info),
    ("pbkdf2", pbkdf2),
    ("hkdf", hkdf),
    ("scrypt", scrypt),
];
