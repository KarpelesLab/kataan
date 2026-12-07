//! Keys for `node:crypto`: `KeyObject` material (shared with WebCrypto's
//! `CryptoKey`, [`Material`]), its PEM / DER / JWK import and export
//! (PKCS#8 — plain or PBES2-encrypted —, PKCS#1, SEC1, SPKI, traditional
//! encrypted PEM), key-pair generation, signatures (RSA PKCS#1 v1.5 and
//! PSS, ECDSA, Ed25519), RSA encryption (OAEP, PKCS#1 v1.5, raw),
//! ECDH / X25519 agreement, and finite-field Diffie-Hellman.
//!
//! The RSA paddings are encoded here over `purecrypto`'s raw RSA
//! permutations so every digest Node accepts (and any PSS salt length or
//! MGF1 digest) works without one generic instantiation per digest.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use purecrypto::bignum::BoxedUint;
use purecrypto::der::{
    Reader, encode_bit_string, encode_context, encode_integer, encode_null, encode_octet_string,
    encode_sequence, oid_tlv, parse_oid,
};
use purecrypto::ec::boxed::{
    BoxedEcdhPrivateKey, BoxedEcdsaPrivateKey, BoxedEcdsaPublicKey, BoxedEcdsaSignature,
};
use purecrypto::ec::{
    CurveId, Ed25519PrivateKey, Ed25519PublicKey, Ed25519Signature, X25519PrivateKey,
};
use purecrypto::hash::{HashAlgorithm, Hasher};
use purecrypto::rng::{OsRng, RngCore};
use purecrypto::rsa::{BoxedRsaPrivateKey, BoxedRsaPublicKey};
use purecrypto::zeroize::Zeroize;

use super::super::subtle::prims::{Material, Okp, Secret, rsa_private_components, uint_bytes};
use super::hash::{Alg, resolve};
use super::{Finish, NodeError, R, arg, bytes, job, opt_bytes, string, usize_arg, wrap};
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

// ------------------------------------------------------------------ OIDs

const RSA_OID: &[u64] = &[1, 2, 840, 113_549, 1, 1, 1];
const PSS_OID: &[u64] = &[1, 2, 840, 113_549, 1, 1, 10];
const MGF1_OID: &[u64] = &[1, 2, 840, 113_549, 1, 1, 8];
const EC_OID: &[u64] = &[1, 2, 840, 10045, 2, 1];
const ED25519_OID: &[u64] = &[1, 3, 101, 112];
const X25519_OID: &[u64] = &[1, 3, 101, 110];
const PBES2_OID: &[u64] = &[1, 2, 840, 113_549, 1, 5, 13];
const PBKDF2_OID: &[u64] = &[1, 2, 840, 113_549, 1, 5, 12];

/// The digests with an OID (signatures, PSS parameters, PBKDF2 PRFs).
fn hash_oid(h: HashAlgorithm) -> Option<&'static [u64]> {
    use HashAlgorithm as H;
    Some(match h {
        H::Md5 => &[1, 2, 840, 113_549, 2, 5],
        H::Sha1 => &[1, 3, 14, 3, 2, 26],
        H::Sha256 => &[2, 16, 840, 1, 101, 3, 4, 2, 1],
        H::Sha384 => &[2, 16, 840, 1, 101, 3, 4, 2, 2],
        H::Sha512 => &[2, 16, 840, 1, 101, 3, 4, 2, 3],
        H::Sha224 => &[2, 16, 840, 1, 101, 3, 4, 2, 4],
        H::Sha512_224 => &[2, 16, 840, 1, 101, 3, 4, 2, 5],
        H::Sha512_256 => &[2, 16, 840, 1, 101, 3, 4, 2, 6],
        H::Sha3_224 => &[2, 16, 840, 1, 101, 3, 4, 2, 7],
        H::Sha3_256 => &[2, 16, 840, 1, 101, 3, 4, 2, 8],
        H::Sha3_384 => &[2, 16, 840, 1, 101, 3, 4, 2, 9],
        H::Sha3_512 => &[2, 16, 840, 1, 101, 3, 4, 2, 10],
        H::Ripemd160 => &[1, 3, 36, 3, 2, 1],
        H::Sm3 => &[1, 2, 156, 10197, 1, 401],
        _ => return None,
    })
}

fn hash_by_oid(oid: &[u64]) -> Option<HashAlgorithm> {
    use HashAlgorithm as H;
    [
        H::Md5,
        H::Sha1,
        H::Sha224,
        H::Sha256,
        H::Sha384,
        H::Sha512,
        H::Sha512_224,
        H::Sha512_256,
        H::Sha3_224,
        H::Sha3_256,
        H::Sha3_384,
        H::Sha3_512,
        H::Ripemd160,
        H::Sm3,
    ]
    .into_iter()
    .find(|&h| hash_oid(h) == Some(oid))
}

/// Node's name for a digest (`asymmetricKeyDetails.hashAlgorithm`).
fn hash_name(h: HashAlgorithm) -> &'static str {
    use HashAlgorithm as H;
    match h {
        H::Md5 => "md5",
        H::Sha1 => "sha1",
        H::Sha224 => "sha224",
        H::Sha256 => "sha256",
        H::Sha384 => "sha384",
        H::Sha512 => "sha512",
        H::Sha512_224 => "sha512-224",
        H::Sha512_256 => "sha512-256",
        H::Sha3_224 => "sha3-224",
        H::Sha3_256 => "sha3-256",
        H::Sha3_384 => "sha3-384",
        H::Sha3_512 => "sha3-512",
        H::Ripemd160 => "ripemd160",
        H::Sm3 => "sm3",
        _ => "unknown",
    }
}

/// The named curves: id, Node's name, aliases, OID, JWK `crv`.
/// One named curve: id, Node's name, aliases, OID, JWK `crv`.
type CurveRow = (
    CurveId,
    &'static str,
    &'static [&'static str],
    &'static [u64],
    &'static str,
);

const CURVES: &[CurveRow] = &[
    (
        CurveId::P256,
        "prime256v1",
        &["P-256", "secp256r1"],
        &[1, 2, 840, 10045, 3, 1, 7],
        "P-256",
    ),
    (
        CurveId::P384,
        "secp384r1",
        &["P-384"],
        &[1, 3, 132, 0, 34],
        "P-384",
    ),
    (
        CurveId::P521,
        "secp521r1",
        &["P-521"],
        &[1, 3, 132, 0, 35],
        "P-521",
    ),
    (
        CurveId::Secp256k1,
        "secp256k1",
        &[],
        &[1, 3, 132, 0, 10],
        "secp256k1",
    ),
    (
        CurveId::BrainpoolP256r1,
        "brainpoolP256r1",
        &[],
        &[1, 3, 36, 3, 3, 2, 8, 1, 1, 7],
        "brainpoolP256r1",
    ),
    (
        CurveId::BrainpoolP384r1,
        "brainpoolP384r1",
        &[],
        &[1, 3, 36, 3, 3, 2, 8, 1, 1, 11],
        "brainpoolP384r1",
    ),
    (
        CurveId::BrainpoolP512r1,
        "brainpoolP512r1",
        &[],
        &[1, 3, 36, 3, 3, 2, 8, 1, 1, 13],
        "brainpoolP512r1",
    ),
];

fn curve_by_name(s: &str) -> Option<CurveId> {
    CURVES
        .iter()
        .find(|c| c.1 == s || c.2.contains(&s))
        .map(|c| c.0)
}

fn curve_by_oid(oid: &[u64]) -> Option<CurveId> {
    CURVES.iter().find(|c| c.3 == oid).map(|c| c.0)
}

fn curve_entry(c: CurveId) -> &'static CurveRow {
    CURVES.iter().find(|e| e.0 == c).unwrap_or(&CURVES[0])
}

// ------------------------------------------------------------------ keys

/// RSA-PSS key restrictions (`None` = unrestricted).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Pss {
    hash: Option<HashAlgorithm>,
    mgf1: Option<HashAlgorithm>,
    salt: Option<usize>,
}

/// The native state of a `KeyObject` handle.
#[derive(Clone)]
pub(super) struct NodeKey {
    m: Material,
    /// `Some` for an `rsa-pss` key.
    pss: Option<Pss>,
}

impl NodeKey {
    fn plain(m: Material) -> Self {
        NodeKey { m, pss: None }
    }

    fn is_private(&self) -> bool {
        matches!(
            self.m,
            Material::RsaPrivate(_)
                | Material::EcPrivate { .. }
                | Material::Okp {
                    private: Some(_),
                    ..
                }
        )
    }

    /// The public half of a private key (a public key is returned as is).
    fn public(&self) -> NodeKey {
        let m = match &self.m {
            Material::RsaPrivate(k) => Material::RsaPublic(Box::new(k.public_key())),
            Material::EcPrivate { curve, point, .. } => Material::EcPublic {
                curve: *curve,
                point: point.clone(),
            },
            Material::Okp { kind, public, .. } => Material::Okp {
                kind: *kind,
                private: None,
                public: *public,
            },
            m => m.clone(),
        };
        NodeKey { m, pss: self.pss }
    }

    /// `asymmetricKeyType`.
    fn kind(&self) -> &'static str {
        match &self.m {
            Material::RsaPrivate(_) | Material::RsaPublic(_) => {
                if self.pss.is_some() {
                    "rsa-pss"
                } else {
                    "rsa"
                }
            }
            Material::EcPrivate { .. } | Material::EcPublic { .. } => "ec",
            Material::Okp {
                kind: Okp::Ed25519, ..
            } => "ed25519",
            Material::Okp {
                kind: Okp::X25519, ..
            } => "x25519",
            Material::Secret(_) => "secret",
        }
    }

    fn rsa_public(&self) -> Option<BoxedRsaPublicKey> {
        match &self.m {
            Material::RsaPrivate(k) => Some(k.public_key()),
            Material::RsaPublic(k) => Some((**k).clone()),
            _ => None,
        }
    }
}

fn unsupported() -> NodeError {
    NodeError::ossl(
        "ERR_OSSL_UNSUPPORTED",
        "1E08010C",
        "DECODER routines",
        "unsupported",
    )
}

fn bad_decrypt() -> NodeError {
    NodeError::ossl(
        "ERR_OSSL_BAD_DECRYPT",
        "1C800064",
        "Provider routines",
        "bad decrypt",
    )
}

// ---------------------------------------------------------------- parsing

/// RSASSA-PSS-params, or all-defaults when absent.
fn parse_pss_params(params: Option<&[u8]>) -> Result<Pss, NodeError> {
    let Some(p) = params else {
        return Ok(Pss::default());
    };
    let bad = unsupported;
    let mut r = Reader::new(p);
    let mut seq = r.read_sequence().map_err(|_| bad())?;
    // Explicit defaults: SHA-1, MGF1(SHA-1), 20 — reported as such once
    // the parameters are present at all.
    let mut out = Pss {
        hash: Some(HashAlgorithm::Sha1),
        mgf1: Some(HashAlgorithm::Sha1),
        salt: Some(20),
    };
    let algid_hash = |body: &[u8]| -> Option<HashAlgorithm> {
        let mut r = Reader::new(body);
        let mut a = r.read_sequence().ok()?;
        hash_by_oid(&parse_oid(a.read_oid().ok()?).ok()?)
    };
    while let Some(tag) = seq.peek_tag() {
        let body = seq.read_tlv(tag).map_err(|_| bad())?;
        match tag {
            0xa0 => out.hash = Some(algid_hash(body).ok_or_else(bad)?),
            0xa1 => {
                let mut r = Reader::new(body);
                let mut a = r.read_sequence().map_err(|_| bad())?;
                let oid = parse_oid(a.read_oid().map_err(|_| bad())?).map_err(|_| bad())?;
                if oid != MGF1_OID {
                    return Err(bad());
                }
                let rest = a.read_element().map_err(|_| bad())?;
                out.mgf1 = Some(algid_hash(rest).ok_or_else(bad)?);
            }
            0xa2 => {
                let mut r = Reader::new(body);
                let n = r.read_unsigned_integer_bytes().map_err(|_| bad())?;
                let v = n.iter().fold(0usize, |a, &b| {
                    a.saturating_mul(256).saturating_add(usize::from(b))
                });
                out.salt = Some(v);
            }
            _ => {}
        }
    }
    Ok(out)
}

/// An `AlgorithmIdentifier`: its OID and raw parameters TLV.
fn read_algid<'a>(r: &mut Reader<'a>) -> Result<(Vec<u64>, Option<&'a [u8]>), NodeError> {
    let mut a = r.read_sequence().map_err(|_| unsupported())?;
    let oid = parse_oid(a.read_oid().map_err(|_| unsupported())?).map_err(|_| unsupported())?;
    let params = if a.is_empty() {
        None
    } else {
        Some(a.read_element().map_err(|_| unsupported())?)
    };
    Ok((oid, params))
}

fn ec_private(sk: &BoxedEcdsaPrivateKey) -> Result<NodeKey, NodeError> {
    let curve = sk.named_curve().ok_or_else(unsupported)?;
    curve_by_oid(curve_entry(curve).3).ok_or_else(unsupported)?;
    Ok(NodeKey::plain(Material::EcPrivate {
        curve,
        d: Secret(sk.to_bytes().to_vec()),
        point: sk.public_key().to_sec1(),
    }))
}

fn okp_private(kind: Okp, mut seed: [u8; 32]) -> NodeKey {
    let public = kind.public_of(&seed);
    let k = NodeKey::plain(Material::Okp {
        kind,
        private: Some(Secret(seed.to_vec())),
        public,
    });
    seed.zeroize();
    k
}

fn parse_pkcs8(der: &[u8]) -> Result<NodeKey, NodeError> {
    let mut r = Reader::new(der);
    let mut seq = r.read_sequence().map_err(|_| unsupported())?;
    if seq.is_empty() {
        return Err(NodeError::ossl(
            "ERR_OSSL_ASN1_FIELD_MISSING",
            "06800079",
            "asn1 encoding routines",
            "field missing",
        ));
    }
    let _version = seq.read_integer_bytes().map_err(|_| unsupported())?;
    let (oid, params) = read_algid(&mut seq)?;
    let body = seq.read_octet_string().map_err(|_| unsupported())?;
    if oid == RSA_OID {
        let k = BoxedRsaPrivateKey::from_pkcs8_der_insecure(der).map_err(|_| unsupported())?;
        Ok(NodeKey::plain(Material::RsaPrivate(Box::new(k))))
    } else if oid == PSS_OID {
        let pss = parse_pss_params(params)?;
        let k = BoxedRsaPrivateKey::from_pkcs1_der_insecure(body).map_err(|_| unsupported())?;
        Ok(NodeKey {
            m: Material::RsaPrivate(Box::new(k)),
            pss: Some(pss),
        })
    } else if oid == EC_OID {
        let sk = BoxedEcdsaPrivateKey::from_pkcs8_der(der).map_err(|_| unsupported())?;
        ec_private(&sk)
    } else if oid == ED25519_OID {
        let k = Ed25519PrivateKey::from_pkcs8_der(der).map_err(|_| unsupported())?;
        Ok(okp_private(Okp::Ed25519, k.to_bytes()))
    } else if oid == X25519_OID {
        let k = X25519PrivateKey::from_pkcs8_der(der).map_err(|_| unsupported())?;
        Ok(okp_private(Okp::X25519, k.to_bytes()))
    } else {
        Err(unsupported())
    }
}

fn ec_public(curve: CurveId, point: &[u8]) -> Result<NodeKey, NodeError> {
    let p = BoxedEcdsaPublicKey::from_sec1(curve, point).map_err(|_| unsupported())?;
    Ok(NodeKey::plain(Material::EcPublic {
        curve,
        point: p.to_sec1(),
    }))
}

fn parse_spki(der: &[u8]) -> Result<NodeKey, NodeError> {
    let mut r = Reader::new(der);
    let mut seq = r.read_sequence().map_err(|_| unsupported())?;
    let (oid, params) = read_algid(&mut seq)?;
    let bits = seq.read_bit_string().map_err(|_| unsupported())?;
    if oid == RSA_OID {
        let k = BoxedRsaPublicKey::from_spki_der_insecure(der).map_err(|_| unsupported())?;
        Ok(NodeKey::plain(Material::RsaPublic(Box::new(k))))
    } else if oid == PSS_OID {
        let pss = parse_pss_params(params)?;
        let k = BoxedRsaPublicKey::from_pkcs1_der_insecure(bits).map_err(|_| unsupported())?;
        Ok(NodeKey {
            m: Material::RsaPublic(Box::new(k)),
            pss: Some(pss),
        })
    } else if oid == EC_OID {
        let p = params.ok_or_else(unsupported)?;
        let curve = parse_oid(Reader::new(p).read_oid().map_err(|_| unsupported())?)
            .ok()
            .and_then(|o| curve_by_oid(&o))
            .ok_or_else(unsupported)?;
        ec_public(curve, bits)
    } else if oid == ED25519_OID || oid == X25519_OID {
        let public = <[u8; 32]>::try_from(bits).map_err(|_| unsupported())?;
        let kind = if oid == ED25519_OID {
            Okp::Ed25519
        } else {
            Okp::X25519
        };
        Ok(NodeKey::plain(Material::Okp {
            kind,
            private: None,
            public,
        }))
    } else {
        Err(unsupported())
    }
}

fn parse_pkcs1_private(der: &[u8]) -> Result<NodeKey, NodeError> {
    let k = BoxedRsaPrivateKey::from_pkcs1_der_insecure(der).map_err(|_| unsupported())?;
    Ok(NodeKey::plain(Material::RsaPrivate(Box::new(k))))
}

fn parse_pkcs1_public(der: &[u8]) -> Result<NodeKey, NodeError> {
    let k = BoxedRsaPublicKey::from_pkcs1_der_insecure(der).map_err(|_| unsupported())?;
    Ok(NodeKey::plain(Material::RsaPublic(Box::new(k))))
}

fn parse_sec1(der: &[u8]) -> Result<NodeKey, NodeError> {
    let sk = BoxedEcdsaPrivateKey::from_sec1_der(der).map_err(|_| unsupported())?;
    ec_private(&sk)
}

fn parse_cert(der: &[u8]) -> Result<NodeKey, NodeError> {
    let c = purecrypto::x509::Certificate::from_der(der.to_vec()).map_err(|_| unsupported())?;
    parse_spki(c.spki_der().map_err(|_| unsupported())?)
}

// ------------------------------------------------- password-based encryption

/// The CBC ciphers usable for PBES2 / traditional PEM encryption:
/// `(node name, PEM DEK-Info name, OID, key length, IV length)`.
const PBE_CIPHERS: &[(&str, &str, &[u64], usize, usize)] = &[
    (
        "aes-128-cbc",
        "AES-128-CBC",
        &[2, 16, 840, 1, 101, 3, 4, 1, 2],
        16,
        16,
    ),
    (
        "aes-192-cbc",
        "AES-192-CBC",
        &[2, 16, 840, 1, 101, 3, 4, 1, 22],
        24,
        16,
    ),
    (
        "aes-256-cbc",
        "AES-256-CBC",
        &[2, 16, 840, 1, 101, 3, 4, 1, 42],
        32,
        16,
    ),
    (
        "des-ede3-cbc",
        "DES-EDE3-CBC",
        &[1, 2, 840, 113_549, 3, 7],
        24,
        8,
    ),
];

/// The PBKDF2 PRFs: HMAC digest by OID.
const PRFS: &[(HashAlgorithm, &[u64])] = &[
    (HashAlgorithm::Sha1, &[1, 2, 840, 113_549, 2, 7]),
    (HashAlgorithm::Sha224, &[1, 2, 840, 113_549, 2, 8]),
    (HashAlgorithm::Sha256, &[1, 2, 840, 113_549, 2, 9]),
    (HashAlgorithm::Sha384, &[1, 2, 840, 113_549, 2, 10]),
    (HashAlgorithm::Sha512, &[1, 2, 840, 113_549, 2, 11]),
];

fn pbkdf2(h: HashAlgorithm, pass: &[u8], salt: &[u8], iter: u32, len: usize) -> Option<Secret> {
    let mut out = Secret(vec![0u8; len]);
    let ok = purecrypto::dispatch_digest!(h, |D| {
        purecrypto::kdf::try_pbkdf2::<D>(pass, salt, iter, &mut out.0).is_ok()
    }, _ => false);
    ok.then_some(out)
}

/// Decrypts a PBES2 (PBKDF2 + CBC) `EncryptedPrivateKeyInfo`.
fn pbes2_decrypt(der: &[u8], pass: &[u8]) -> Result<Vec<u8>, NodeError> {
    // (PRF, salt, iterations, cipher, IV, ciphertext)
    type Parsed = (HashAlgorithm, Vec<u8>, u32, &'static str, Vec<u8>, Vec<u8>);
    let parse = || -> Option<Parsed> {
        let mut r = Reader::new(der);
        let mut epki = r.read_sequence().ok()?;
        let mut alg = epki.read_sequence().ok()?;
        if parse_oid(alg.read_oid().ok()?).ok()? != PBES2_OID {
            return None;
        }
        let mut params = alg.read_sequence().ok()?;
        let mut kdf = params.read_sequence().ok()?;
        if parse_oid(kdf.read_oid().ok()?).ok()? != PBKDF2_OID {
            return None;
        }
        let mut kp = kdf.read_sequence().ok()?;
        let salt = kp.read_octet_string().ok()?.to_vec();
        let it = kp.read_unsigned_integer_bytes().ok()?;
        let iter = it.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
        let mut prf = HashAlgorithm::Sha1;
        while let Some(tag) = kp.peek_tag() {
            if tag == 0x30 {
                let mut p = kp.read_sequence().ok()?;
                let oid = parse_oid(p.read_oid().ok()?).ok()?;
                prf = PRFS.iter().find(|x| x.1 == oid.as_slice())?.0;
            } else {
                kp.read_any().ok()?;
            }
        }
        let mut enc = params.read_sequence().ok()?;
        let oid = parse_oid(enc.read_oid().ok()?).ok()?;
        let cipher = PBE_CIPHERS.iter().find(|c| c.2 == oid.as_slice())?;
        let iv = enc.read_octet_string().ok()?.to_vec();
        let data = epki.read_octet_string().ok()?.to_vec();
        let iter = u32::try_from(iter).ok()?;
        Some((prf, salt, iter, cipher.0, iv, data))
    };
    let (prf, salt, iter, cipher, iv, data) = parse().ok_or_else(unsupported)?;
    if iter == 0 || iter > 10_000_000 {
        return Err(unsupported());
    }
    let klen = PBE_CIPHERS
        .iter()
        .find(|c| c.0 == cipher)
        .map_or(32, |c| c.3);
    let key = pbkdf2(prf, pass, &salt, iter, klen).ok_or_else(unsupported)?;
    super::cipher::cbc(cipher, &key.0, &iv, &data, true).ok_or_else(bad_decrypt)
}

/// Encrypts PKCS#8 DER as PBES2 (PBKDF2-HMAC-SHA256, 2048 iterations — the
/// OpenSSL default — and `cipher` in CBC mode).
fn pbes2_encrypt(der: &[u8], cipher: &str, pass: &[u8]) -> Result<Vec<u8>, NodeError> {
    let c = PBE_CIPHERS
        .iter()
        .find(|c| c.0.eq_ignore_ascii_case(cipher))
        .ok_or_else(|| NodeError::err("ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher"))?;
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let mut iv = vec![0u8; c.4];
    OsRng.fill_bytes(&mut iv);
    let iter = 2048u32;
    let key = pbkdf2(HashAlgorithm::Sha256, pass, &salt, iter, c.3).ok_or_else(unsupported)?;
    let ct = super::cipher::cbc(c.0, &key.0, &iv, der, false).ok_or_else(unsupported)?;
    let prf = encode_sequence(&[oid_tlv(PRFS[2].1), encode_null()].concat());
    let kdf_params = encode_sequence(
        &[
            encode_octet_string(&salt),
            encode_integer(&iter.to_be_bytes()),
            prf,
        ]
        .concat(),
    );
    let kdf = encode_sequence(&[oid_tlv(PBKDF2_OID), kdf_params].concat());
    let enc = encode_sequence(&[oid_tlv(c.2), encode_octet_string(&iv)].concat());
    let alg =
        encode_sequence(&[oid_tlv(PBES2_OID), encode_sequence(&[kdf, enc].concat())].concat());
    Ok(encode_sequence(&[alg, encode_octet_string(&ct)].concat()))
}

/// OpenSSL's `EVP_BytesToKey` (MD5, one round) — the traditional PEM KDF.
fn bytes_to_key(pass: &[u8], salt: &[u8], len: usize) -> Secret {
    let mut out = Secret(Vec::with_capacity(len + 16));
    let mut prev: Vec<u8> = Vec::new();
    while out.0.len() < len {
        let mut h = Hasher::new(HashAlgorithm::Md5);
        h.update(&prev);
        h.update(pass);
        h.update(salt);
        prev = h.finalize().to_vec();
        out.0.extend_from_slice(&prev);
    }
    prev.zeroize();
    out.0.truncate(len);
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

// ------------------------------------------------------------------ PEM

/// One PEM block: its label, headers and decoded body.
struct Pem {
    label: String,
    headers: Vec<(String, String)>,
    der: Vec<u8>,
}

/// Every PEM block in `text`, in order.
fn pem_blocks(text: &str) -> Vec<Pem> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find("-----BEGIN ") {
        let after = &rest[i + 11..];
        let Some(j) = after.find("-----") else { break };
        let label = &after[..j];
        let body_start = &after[j + 5..];
        let end_marker = alloc::format!("-----END {label}-----");
        let Some(k) = body_start.find(&end_marker) else {
            break;
        };
        let body = &body_start[..k];
        let mut headers = Vec::new();
        let mut b64 = String::new();
        for line in body.lines() {
            let line = line.trim();
            if let Some((name, value)) = line.split_once(':') {
                headers.push((String::from(name.trim()), String::from(value.trim())));
            } else {
                b64.push_str(line);
            }
        }
        if let Some(der) = super::super::support::b64_decode(&b64) {
            out.push(Pem {
                label: String::from(label),
                headers,
                der,
            });
        }
        rest = &body_start[k + end_marker.len()..];
    }
    out
}

/// Decrypts a traditional (`Proc-Type: 4,ENCRYPTED`) PEM body, if it is one.
fn pem_traditional(p: &Pem, pass: Option<&[u8]>) -> Result<Vec<u8>, NodeError> {
    let encrypted = p
        .headers
        .iter()
        .any(|(n, v)| n == "Proc-Type" && v.contains("ENCRYPTED"));
    if !encrypted {
        return Ok(p.der.clone());
    }
    let Some(pass) = pass else {
        return Err(missing_passphrase());
    };
    let dek = p
        .headers
        .iter()
        .find(|(n, _)| n == "DEK-Info")
        .map(|(_, v)| v.clone())
        .ok_or_else(unsupported)?;
    let (name, iv) = dek.split_once(',').ok_or_else(unsupported)?;
    let c = PBE_CIPHERS
        .iter()
        .find(|c| c.1.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(unsupported)?;
    let iv = hex_decode(iv).ok_or_else(unsupported)?;
    if iv.len() != c.4 {
        return Err(unsupported());
    }
    let key = bytes_to_key(pass, &iv[..8], c.3);
    super::cipher::cbc(c.0, &key.0, &iv, &p.der, true).ok_or_else(bad_decrypt)
}

/// For `node:tls` keys: the first encrypted private key in `text` (PKCS#8
/// PBES2 or traditional `Proc-Type: 4,ENCRYPTED`) decrypted with `pass`, as
/// its plain PEM label and DER. `Ok(None)` when the first private key is
/// not encrypted; `Err(())` when it does not decrypt.
#[cfg(feature = "net")]
pub(in crate::host) fn decrypt_private_pem(
    text: &str,
    pass: Option<&[u8]>,
) -> Result<Option<(&'static str, Vec<u8>)>, ()> {
    for p in &pem_blocks(text) {
        let label = match p.label.as_str() {
            "ENCRYPTED PRIVATE KEY" => {
                let pw = pass.ok_or(())?;
                return pbes2_decrypt(&p.der, pw)
                    .map(|d| Some(("PRIVATE KEY", d)))
                    .map_err(|_| ());
            }
            "RSA PRIVATE KEY" => "RSA PRIVATE KEY",
            "EC PRIVATE KEY" => "EC PRIVATE KEY",
            "PRIVATE KEY" => return Ok(None),
            _ => continue,
        };
        if !p
            .headers
            .iter()
            .any(|(n, v)| n == "Proc-Type" && v.contains("ENCRYPTED"))
        {
            return Ok(None);
        }
        let pw = pass.ok_or(())?;
        return pem_traditional(p, Some(pw))
            .map(|d| Some((label, d)))
            .map_err(|_| ());
    }
    Ok(None)
}

fn missing_passphrase() -> NodeError {
    NodeError::ossl(
        "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED",
        "07880109",
        "common libcrypto routines",
        "interrupted or cancelled",
    )
}

/// Parses a key: PEM (any supported label) or DER of `typ`. `public`
/// accepts public keys and certificates too, returning the public half.
fn import(
    data: &[u8],
    pem: bool,
    typ: &str,
    pass: Option<&[u8]>,
    public: bool,
) -> Result<NodeKey, NodeError> {
    let k = if pem {
        let text = core::str::from_utf8(data).map_err(|_| unsupported())?;
        let blocks = pem_blocks(text);
        let mut found = None;
        for p in &blocks {
            let r = match p.label.as_str() {
                "PRIVATE KEY" => parse_pkcs8(&p.der),
                "ENCRYPTED PRIVATE KEY" => match pass {
                    Some(pw) => pbes2_decrypt(&p.der, pw).and_then(|d| {
                        let k = parse_pkcs8(&d);
                        let mut d = d;
                        d.zeroize();
                        k
                    }),
                    None => Err(missing_passphrase()),
                },
                "RSA PRIVATE KEY" => pem_traditional(p, pass).and_then(|d| {
                    let k = parse_pkcs1_private(&d);
                    let mut d = d;
                    d.zeroize();
                    k
                }),
                "EC PRIVATE KEY" => pem_traditional(p, pass).and_then(|d| {
                    let k = parse_sec1(&d);
                    let mut d = d;
                    d.zeroize();
                    k
                }),
                "PUBLIC KEY" if public => parse_spki(&p.der),
                "RSA PUBLIC KEY" if public => parse_pkcs1_public(&p.der),
                "CERTIFICATE" if public => parse_cert(&p.der),
                _ => continue,
            };
            found = Some(r);
            break;
        }
        found.unwrap_or_else(|| Err(unsupported()))?
    } else {
        match typ {
            "pkcs8" => match parse_pkcs8(data) {
                Ok(k) => k,
                // An `EncryptedPrivateKeyInfo` (its first element a
                // SEQUENCE) needs its passphrase.
                Err(e) => {
                    let encrypted = Reader::new(data)
                        .read_sequence()
                        .ok()
                        .is_some_and(|s| s.peek_tag() == Some(0x30));
                    match pass {
                        Some(pw) if encrypted => {
                            let mut d = pbes2_decrypt(data, pw)?;
                            let k = parse_pkcs8(&d);
                            d.zeroize();
                            k?
                        }
                        None if encrypted => return Err(missing_passphrase()),
                        _ => return Err(e),
                    }
                }
            },
            "pkcs1" => {
                if public {
                    parse_pkcs1_public(data).or_else(|_| parse_pkcs1_private(data))?
                } else {
                    parse_pkcs1_private(data)?
                }
            }
            "sec1" => parse_sec1(data)?,
            "spki" if public => parse_spki(data)?,
            _ => return Err(unsupported()),
        }
    };
    if public {
        Ok(k.public())
    } else if k.is_private() {
        Ok(k)
    } else {
        Err(unsupported())
    }
}

// ------------------------------------------------------------------ export

/// The DER `AlgorithmIdentifier` of an RSA-PSS key (parameters only when
/// restricted).
fn pss_algid(p: &Pss) -> Vec<u8> {
    if *p == Pss::default() {
        return encode_sequence(&oid_tlv(PSS_OID));
    }
    let algid = |h: HashAlgorithm| {
        encode_sequence(
            &[
                oid_tlv(hash_oid(h).unwrap_or(&[1, 3, 14, 3, 2, 26])),
                encode_null(),
            ]
            .concat(),
        )
    };
    let mut params = Vec::new();
    let hash = p.hash.unwrap_or(HashAlgorithm::Sha1);
    if hash != HashAlgorithm::Sha1 {
        params.extend(encode_context(0, &algid(hash)));
    }
    let mgf1 = p.mgf1.unwrap_or(hash);
    if mgf1 != HashAlgorithm::Sha1 {
        params.extend(encode_context(
            1,
            &encode_sequence(&[oid_tlv(MGF1_OID), algid(mgf1)].concat()),
        ));
    }
    let salt = p.salt.unwrap_or(20);
    if salt != 20 {
        let b = (salt as u64).to_be_bytes();
        let start = b.iter().position(|&x| x != 0).unwrap_or(7);
        params.extend(encode_context(2, &encode_integer(&b[start..])));
    }
    encode_sequence(&[oid_tlv(PSS_OID), encode_sequence(&params)].concat())
}

fn spki_der(k: &NodeKey) -> Option<Vec<u8>> {
    Some(match &k.public().m {
        Material::RsaPublic(pk) => match &k.pss {
            None => pk.to_spki_der(),
            Some(p) => {
                encode_sequence(&[pss_algid(p), encode_bit_string(&pk.to_pkcs1_der())].concat())
            }
        },
        Material::EcPublic { curve, point } => {
            let algid =
                encode_sequence(&[oid_tlv(EC_OID), oid_tlv(curve_entry(*curve).3)].concat());
            encode_sequence(&[algid, encode_bit_string(point)].concat())
        }
        Material::Okp { kind, public, .. } => [kind.spki_prefix().as_slice(), public].concat(),
        _ => return None,
    })
}

fn pkcs8_der(k: &NodeKey) -> Option<Secret> {
    Some(Secret(match &k.m {
        Material::RsaPrivate(sk) => match &k.pss {
            None => sk.to_pkcs8_der(),
            Some(p) => {
                let inner = Secret(sk.to_pkcs1_der());
                encode_sequence(
                    &[
                        encode_integer(&[0]),
                        pss_algid(p),
                        encode_octet_string(&inner.0),
                    ]
                    .concat(),
                )
            }
        },
        Material::EcPrivate { curve, d, point } => {
            // RFC 5915 inside RFC 5208, the curve named only in the outer
            // AlgorithmIdentifier (OpenSSL's layout).
            let mut scalar = d.0.clone();
            while scalar.len() < curve.order_len() {
                scalar.insert(0, 0);
            }
            let inner = Secret(encode_sequence(
                &[
                    encode_integer(&[1]),
                    encode_octet_string(&scalar),
                    encode_context(1, &encode_bit_string(point)),
                ]
                .concat(),
            ));
            scalar.zeroize();
            let algid =
                encode_sequence(&[oid_tlv(EC_OID), oid_tlv(curve_entry(*curve).3)].concat());
            encode_sequence(&[encode_integer(&[0]), algid, encode_octet_string(&inner.0)].concat())
        }
        Material::Okp {
            kind,
            private: Some(d),
            ..
        } => [kind.pkcs8_prefix().as_slice(), &d.0].concat(),
        _ => return None,
    }))
}

/// `(der, pem label)` of `k` in encoding `typ`.
fn export_der(k: &NodeKey, typ: &str) -> Result<(Secret, &'static str), NodeError> {
    let bad = || {
        NodeError::type_err(
            "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS",
            "Unsupported key encoding",
        )
    };
    Ok(match (typ, &k.m) {
        ("spki", _) if !k.is_private() => (Secret(spki_der(k).ok_or_else(bad)?), "PUBLIC KEY"),
        ("pkcs1", Material::RsaPublic(pk)) => (Secret(pk.to_pkcs1_der()), "RSA PUBLIC KEY"),
        ("pkcs1", Material::RsaPrivate(sk)) => (Secret(sk.to_pkcs1_der()), "RSA PRIVATE KEY"),
        ("pkcs8", _) if k.is_private() => (pkcs8_der(k).ok_or_else(bad)?, "PRIVATE KEY"),
        ("sec1", Material::EcPrivate { curve, d, .. }) => {
            let sk = BoxedEcdsaPrivateKey::from_bytes(*curve, &d.0).map_err(|_| bad())?;
            (Secret(sk.to_sec1_der()), "EC PRIVATE KEY")
        }
        _ => return Err(bad()),
    })
}

fn pem(label: &str, der: &[u8], headers: &[(&str, String)]) -> String {
    let mut out = alloc::format!("-----BEGIN {label}-----\n");
    for (n, v) in headers {
        out.push_str(&alloc::format!("{n}: {v}\n"));
    }
    if !headers.is_empty() {
        out.push('\n');
    }
    let b64 = purecrypto::der::base64_encode(der);
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(core::str::from_utf8(chunk).unwrap_or(""));
        out.push('\n');
    }
    out.push_str(&alloc::format!("-----END {label}-----\n"));
    out
}

// ------------------------------------------------------------------ helpers

fn key_of(cx: &mut Ctx<'_>, v: NanBox) -> Result<NodeKey, NanBox> {
    match cx.native_state::<NodeKey>(v) {
        Some(k) => Ok(k.clone()),
        None => Err(NodeError::type_err("ERR_INVALID_ARG_TYPE", "Invalid key object").throw(cx)),
    }
}

fn handle(cx: &mut Ctx<'_>, k: NodeKey) -> NanBox {
    wrap(cx, k)
}

fn opt_string(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<String>, NanBox> {
    if matches!(cx.type_of(v), "undefined") || v.is_null() {
        Ok(None)
    } else {
        string(cx, v).map(Some)
    }
}

// ------------------------------------------------------------ primitives

/// `keySecret(bytes)` → a secret key handle.
fn key_secret(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let b = bytes(cx, arg(a, 0))?;
    Ok(handle(cx, NodeKey::plain(Material::Secret(Secret(b)))))
}

/// `keyImport(data, format, type, passphrase, public)` → a key handle.
fn key_import(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let data = Secret(bytes(cx, arg(a, 0))?);
    let format = string(cx, arg(a, 1))?;
    let typ = opt_string(cx, arg(a, 2))?.unwrap_or_default();
    let pass = opt_bytes(cx, arg(a, 3))?.map(Secret);
    let public = cx.to_boolean(arg(a, 4));
    match import(
        &data.0,
        format == "pem",
        &typ,
        pass.as_ref().map(|p| p.0.as_slice()),
        public,
    ) {
        Ok(k) => Ok(handle(cx, k)),
        Err(e) => Err(e.throw(cx)),
    }
}

/// `keyJwk(kty, crv, [components], public)` → a key handle. RSA
/// components are `[n, e, d, p, q, dp, dq, qi]`, EC `[x, y, d]`, OKP `[x, d]`
/// (missing private parts `undefined`).
fn key_jwk(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let kty = string(cx, arg(a, 0))?;
    let crv = opt_string(cx, arg(a, 1))?.unwrap_or_default();
    let comps = arg(a, 2);
    let n = cx.array_len(comps).unwrap_or(0);
    let mut parts: Vec<Option<Secret>> = Vec::with_capacity(n);
    for i in 0..n {
        let v = cx.array_get(comps, i);
        parts.push(opt_bytes(cx, v)?.map(Secret));
    }
    let public = cx.to_boolean(arg(a, 3));
    let invalid = |cx: &mut Ctx<'_>, what: &str| {
        NodeError::type_err(
            "ERR_CRYPTO_INVALID_JWK",
            alloc::format!("Invalid JWK {what} key"),
        )
        .throw(cx)
    };
    let get = |i: usize| parts.get(i).and_then(|p| p.as_ref());
    let k = match kty.as_str() {
        "RSA" => {
            let u = |i: usize| get(i).map(|s| BoxedUint::from_be_bytes(&s.0));
            let (Some(n), Some(e)) = (u(0), u(1)) else {
                return Err(invalid(cx, "RSA"));
            };
            match u(2) {
                Some(d) if !public => {
                    let (Some(p), Some(q), Some(dp), Some(dq), Some(qi)) =
                        (u(3), u(4), u(5), u(6), u(7))
                    else {
                        return Err(invalid(cx, "RSA"));
                    };
                    match BoxedRsaPrivateKey::from_crt_components(n, e, d, p, q, dp, dq, qi) {
                        Ok(k) => NodeKey::plain(Material::RsaPrivate(Box::new(k))),
                        Err(_) => return Err(invalid(cx, "RSA")),
                    }
                }
                _ => match BoxedRsaPublicKey::try_new_insecure(n, e) {
                    Ok(k) => NodeKey::plain(Material::RsaPublic(Box::new(k))),
                    Err(_) => return Err(invalid(cx, "RSA")),
                },
            }
        }
        "EC" => {
            let Some(curve) = CURVES.iter().find(|c| c.4 == crv).map(|c| c.0) else {
                return Err(
                    NodeError::type_err("ERR_CRYPTO_INVALID_JWK", "Invalid JWK EC key").throw(cx),
                );
            };
            let flen = curve.field_len();
            let (Some(x), Some(y)) = (get(0), get(1)) else {
                return Err(invalid(cx, "EC"));
            };
            if x.0.len() != flen || y.0.len() != flen {
                return Err(invalid(cx, "EC"));
            }
            let mut point = vec![4u8];
            point.extend_from_slice(&x.0);
            point.extend_from_slice(&y.0);
            if BoxedEcdsaPublicKey::from_sec1(curve, &point).is_err() {
                return Err(invalid(cx, "EC"));
            }
            match get(2) {
                Some(d) if !public => match BoxedEcdsaPrivateKey::from_bytes(curve, &d.0) {
                    Ok(sk) if sk.public_key().to_sec1() == point => {
                        NodeKey::plain(Material::EcPrivate {
                            curve,
                            d: Secret(sk.to_bytes().to_vec()),
                            point,
                        })
                    }
                    _ => return Err(invalid(cx, "EC")),
                },
                _ => NodeKey::plain(Material::EcPublic { curve, point }),
            }
        }
        "OKP" => {
            let kind = match crv.as_str() {
                "Ed25519" => Okp::Ed25519,
                "X25519" => Okp::X25519,
                _ => {
                    return Err(NodeError::type_err(
                        "ERR_CRYPTO_INVALID_JWK",
                        "Invalid JWK OKP key",
                    )
                    .throw(cx));
                }
            };
            let Some(Ok(public_bytes)) = get(0).map(|x| <[u8; 32]>::try_from(x.0.as_slice()))
            else {
                return Err(invalid(cx, "OKP"));
            };
            match get(1) {
                Some(d) if !public => {
                    let Ok(seed) = <[u8; 32]>::try_from(d.0.as_slice()) else {
                        return Err(invalid(cx, "OKP"));
                    };
                    if kind.public_of(&seed) != public_bytes {
                        return Err(invalid(cx, "OKP"));
                    }
                    okp_private(kind, seed)
                }
                _ => NodeKey::plain(Material::Okp {
                    kind,
                    private: None,
                    public: public_bytes,
                }),
            }
        }
        _ => {
            return Err(
                NodeError::type_err("ERR_CRYPTO_INVALID_JWK", "Invalid JWK data").throw(cx),
            );
        }
    };
    Ok(handle(cx, k))
}

/// `keyInfo(h)` → `[type, asymmetricKeyType, details]`: `details` is the
/// secret's size, or `[modulusLength, publicExponent bytes, hash, mgf1,
/// salt]` (RSA), `[namedCurve]` (EC), `[]` (OKP).
fn key_info(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let typ = match &k.m {
        Material::Secret(_) => "secret",
        _ if k.is_private() => "private",
        _ => "public",
    };
    let t = cx.string(typ);
    let kind = cx.string(k.kind());
    let details = match &k.m {
        Material::Secret(s) => cx.number(s.0.len() as f64),
        Material::RsaPrivate(_) | Material::RsaPublic(_) => {
            let pk = k.rsa_public().ok_or_else(|| cx.undefined())?;
            let mut v = vec![
                cx.number(pk.modulus().bit_len() as f64),
                cx.new_uint8_array(uint_bytes(pk.exponent())),
            ];
            if let Some(p) = &k.pss
                && let Some(h) = p.hash
            {
                v.push(cx.string(hash_name(h)));
                let m = p.mgf1.unwrap_or(h);
                v.push(cx.string(hash_name(m)));
                v.push(cx.number(p.salt.unwrap_or(h.output_len()) as f64));
            }
            cx.new_array(v)
        }
        Material::EcPrivate { curve, .. } | Material::EcPublic { curve, .. } => {
            let n = cx.string(curve_entry(*curve).1);
            cx.new_array(vec![n])
        }
        Material::Okp { .. } => cx.new_array(Vec::new()),
    };
    Ok(cx.new_array(vec![t, kind, details]))
}

/// `keyExport(h, format, type, cipher, passphrase)` → PEM string or DER.
fn key_export(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let format = string(cx, arg(a, 1))?;
    let typ = string(cx, arg(a, 2))?;
    let cipher = opt_string(cx, arg(a, 3))?;
    let pass = opt_bytes(cx, arg(a, 4))?.map(Secret);
    let (der, label) = match export_der(&k, &typ) {
        Ok(x) => x,
        Err(e) => return Err(e.throw(cx)),
    };
    let encrypted = match (&cipher, &pass) {
        (Some(c), Some(p)) => Some((c.clone(), p)),
        _ => None,
    };
    if format == "der" {
        if let Some((c, p)) = encrypted {
            if typ != "pkcs8" {
                return Err(NodeError::type_err(
                    "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS",
                    "The selected key encoding pkcs1 does not support encryption.",
                )
                .throw(cx));
            }
            return match pbes2_encrypt(&der.0, &c, &p.0) {
                Ok(v) => Ok(cx.new_uint8_array(v)),
                Err(e) => Err(e.throw(cx)),
            };
        }
        return Ok(cx.new_uint8_array(der.0.clone()));
    }
    let text = match encrypted {
        None => pem(label, &der.0, &[]),
        Some((c, p)) if typ == "pkcs8" => match pbes2_encrypt(&der.0, &c, &p.0) {
            Ok(v) => pem("ENCRYPTED PRIVATE KEY", &v, &[]),
            Err(e) => return Err(e.throw(cx)),
        },
        Some((c, p)) => {
            let Some(spec) = PBE_CIPHERS.iter().find(|x| x.0.eq_ignore_ascii_case(&c)) else {
                return Err(
                    NodeError::err("ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher").throw(cx),
                );
            };
            let mut iv = vec![0u8; spec.4];
            OsRng.fill_bytes(&mut iv);
            let key = bytes_to_key(&p.0, &iv[..8], spec.3);
            let Some(ct) = super::cipher::cbc(spec.0, &key.0, &iv, &der.0, false) else {
                return Err(unsupported().throw(cx));
            };
            let hex: String = iv.iter().map(|b| alloc::format!("{b:02X}")).collect();
            pem(
                label,
                &ct,
                &[
                    ("Proc-Type", String::from("4,ENCRYPTED")),
                    ("DEK-Info", alloc::format!("{},{hex}", spec.1)),
                ],
            )
        }
    };
    Ok(cx.string(&text))
}

/// `keyExportJwk(h)` → `[kty, crv, components]` (as for [`key_jwk`]), or the
/// secret's bytes as `['oct', undefined, [k]]`.
fn key_export_jwk(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let (kty, crv, comps): (&str, Option<&str>, Vec<Secret>) = match &k.m {
        Material::Secret(s) => ("oct", None, vec![s.clone()]),
        Material::RsaPublic(pk) => (
            "RSA",
            None,
            vec![
                Secret(uint_bytes(pk.modulus())),
                Secret(uint_bytes(pk.exponent())),
            ],
        ),
        Material::RsaPrivate(sk) => match rsa_private_components(sk) {
            Some(c) => ("RSA", None, c.into_iter().map(Secret).collect()),
            None => return Err(unsupported().throw(cx)),
        },
        Material::EcPublic { curve, point } => {
            let f = curve.field_len();
            (
                "EC",
                Some(curve_entry(*curve).4),
                vec![
                    Secret(point[1..=f].to_vec()),
                    Secret(point[1 + f..].to_vec()),
                ],
            )
        }
        Material::EcPrivate { curve, d, point } => {
            let f = curve.field_len();
            let mut dd = d.0.clone();
            let want = curve.order_len();
            while dd.len() < want {
                dd.insert(0, 0);
            }
            (
                "EC",
                Some(curve_entry(*curve).4),
                vec![
                    Secret(point[1..=f].to_vec()),
                    Secret(point[1 + f..].to_vec()),
                    Secret(dd),
                ],
            )
        }
        Material::Okp {
            kind,
            private,
            public,
        } => {
            let mut v = vec![Secret(public.to_vec())];
            if let Some(d) = private {
                v.push(d.clone());
            }
            ("OKP", Some(kind.name()), v)
        }
    };
    let kty = cx.string(kty);
    let crv = match crv {
        Some(c) => cx.string(c),
        None => cx.undefined(),
    };
    let mut parts = Vec::with_capacity(comps.len());
    for c in &comps {
        parts.push(cx.new_uint8_array(c.0.clone()));
    }
    let parts = cx.new_array(parts);
    Ok(cx.new_array(vec![kty, crv, parts]))
}

/// `keyPublic(h)` → the public key of a private key.
fn key_public(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let p = k.public();
    Ok(handle(cx, p))
}

/// `keyEquals(a, b)`.
fn key_equals(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let x = key_of(cx, arg(a, 0))?;
    let y = key_of(cx, arg(a, 1))?;
    let eq = match (&x.m, &y.m) {
        (Material::Secret(p), Material::Secret(q)) => {
            p.0.len() == q.0.len() && p.0.iter().zip(&q.0).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
        }
        _ if x.is_private() != y.is_private() || x.kind() != y.kind() => false,
        _ if x.is_private() => match (pkcs8_der(&x), pkcs8_der(&y)) {
            (Some(p), Some(q)) => p.0 == q.0,
            _ => false,
        },
        _ => spki_der(&x).is_some() && spki_der(&x) == spki_der(&y),
    };
    Ok(cx.boolean(eq))
}

/// `keySecretBytes(h)` → a secret key's bytes.
fn key_secret_bytes(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    match &k.m {
        Material::Secret(s) => Ok(cx.new_uint8_array(s.0.clone())),
        _ => Err(unsupported().throw(cx)),
    }
}

/// `keyFromCryptoKey(cryptoKey)` → a handle over a WebCrypto key's material.
fn key_from_crypto_key(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let m = cx.native_state::<Material>(arg(a, 0)).cloned();
    match m {
        Some(m) => Ok(handle(cx, NodeKey::plain(m))),
        None => Err(NodeError::type_err(
            "ERR_INVALID_ARG_TYPE",
            "The \"key\" argument must be an instance of CryptoKey.",
        )
        .throw(cx)),
    }
}

/// `keyGenerate(type, modulusLength, publicExponent, hash, mgf1, saltLength,
/// namedCurve, cb?)` → `[private, public]` handles.
fn key_generate(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let typ = string(cx, arg(a, 0))?;
    let bits = usize_arg(cx, arg(a, 1))?;
    let exp = cx.to_number(arg(a, 2))?;
    let hash = opt_string(cx, arg(a, 3))?;
    let mgf1 = opt_string(cx, arg(a, 4))?;
    let salt = if cx.type_of(arg(a, 5)) == "number" {
        Some(usize_arg(cx, arg(a, 5))?)
    } else {
        None
    };
    let curve = opt_string(cx, arg(a, 6))?;
    let digest = |cx: &mut Ctx<'_>,
                  n: &Option<String>,
                  what: &str|
     -> Result<Option<HashAlgorithm>, NanBox> {
        match n {
            None => Ok(None),
            Some(n) => match resolve(n) {
                Some(Alg::Fixed(h)) if hash_oid(h).is_some() => Ok(Some(h)),
                _ => Err(NodeError::type_err(
                    "ERR_CRYPTO_INVALID_DIGEST",
                    alloc::format!("Invalid {what}digest: {n}"),
                )
                .throw(cx)),
            },
        }
    };
    let pss = if typ == "rsa-pss" {
        let h = digest(cx, &hash, "")?;
        let m = digest(cx, &mgf1, "MGF1 ")?;
        Some(Pss {
            hash: h,
            mgf1: m.or(h),
            salt: salt.or(h.map(HashAlgorithm::output_len)),
        })
    } else {
        None
    };
    let finish = |priv_k: NodeKey| -> Finish {
        Box::new(move |cx: &mut Ctx<'_>| {
            let public = priv_k.public();
            let p = handle(cx, priv_k);
            let q = handle(cx, public);
            Ok(cx.new_array(vec![p, q]))
        })
    };
    match typ.as_str() {
        "rsa" | "rsa-pss" => {
            if !(exp.is_finite() && exp >= 3.0 && exp.fract() == 0.0 && exp <= 4_294_967_295.0)
                || (exp as u64).is_multiple_of(2)
            {
                return Err(NodeError::ossl(
                    "ERR_OSSL_BN_BAD_PRIME",
                    "0280007C",
                    "bignum routines",
                    "bad e value",
                )
                .throw(cx));
            }
            if bits < 512 {
                return Err(NodeError::new(
                    super::Kind::Error,
                    None,
                    "error:1C8000AB:Provider routines::key size too small",
                )
                .throw(cx));
            }
            let e = (exp as u64).to_be_bytes();
            job(cx, arg(a, 7), move || {
                let e = BoxedUint::from_be_bytes(&e);
                match BoxedRsaPrivateKey::try_generate(bits, e, &mut OsRng, 0) {
                    Ok(sk) => Ok(finish(NodeKey {
                        m: Material::RsaPrivate(Box::new(sk)),
                        pss,
                    })),
                    Err(_) => Err(NodeError::ossl(
                        "ERR_OSSL_KEY_SIZE_TOO_SMALL",
                        "1C8000A8",
                        "Provider routines",
                        "key size too small",
                    )),
                }
            })
        }
        "ec" => {
            let name = curve.unwrap_or_default();
            let Some(c) = curve_by_name(&name) else {
                return Err(NodeError::type_err(
                    "ERR_CRYPTO_INVALID_CURVE",
                    "Invalid EC curve name",
                )
                .throw(cx));
            };
            job(cx, arg(a, 7), move || {
                let sk = BoxedEcdsaPrivateKey::generate(c, &mut OsRng);
                ec_private(&sk).map(finish)
            })
        }
        "ed25519" | "x25519" => {
            let kind = if typ == "ed25519" {
                Okp::Ed25519
            } else {
                Okp::X25519
            };
            job(cx, arg(a, 7), move || {
                let mut seed = [0u8; 32];
                OsRng.fill_bytes(&mut seed);
                Ok(finish(okp_private(kind, seed)))
            })
        }
        _ => Err(NodeError::type_err(
            "ERR_INVALID_ARG_VALUE",
            alloc::format!("The argument 'type' must be a supported key type. Received '{typ}'"),
        )
        .throw(cx)),
    }
}

// ------------------------------------------------------------- signatures

/// The DER `DigestInfo` prefix for PKCS#1 v1.5 signatures with `h`.
fn digest_info(h: HashAlgorithm, digest: &[u8]) -> Option<Vec<u8>> {
    let algid = encode_sequence(&[oid_tlv(hash_oid(h)?), encode_null()].concat());
    Some(encode_sequence(
        &[algid, encode_octet_string(digest)].concat(),
    ))
}

/// MGF1 (RFC 8017 B.2.1) with `h`.
fn mgf1(h: HashAlgorithm, seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + h.output_len());
    let mut c = 0u32;
    while out.len() < len {
        let mut s = Hasher::new(h);
        s.update(seed);
        s.update(c.to_be_bytes());
        out.extend_from_slice(s.finalize().as_slice());
        c += 1;
    }
    out.truncate(len);
    out
}

fn hash_with(h: HashAlgorithm, parts: &[&[u8]]) -> Vec<u8> {
    let mut s = Hasher::new(h);
    for p in parts {
        s.update(p);
    }
    s.finalize().to_vec()
}

/// RSA key size in bits / bytes.
fn rsa_bits(pk: &BoxedRsaPublicKey) -> (usize, usize) {
    let bits = pk.modulus().bit_len();
    (bits, bits.div_ceil(8))
}

/// EMSA-PSS-ENCODE (RFC 8017 9.1.1).
fn pss_encode(
    h: HashAlgorithm,
    mg: HashAlgorithm,
    m_hash: &[u8],
    salt_len: usize,
    mod_bits: usize,
) -> Option<Vec<u8>> {
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let h_len = h.output_len();
    if em_len < h_len + salt_len + 2 {
        return None;
    }
    let mut salt = vec![0u8; salt_len];
    OsRng.fill_bytes(&mut salt);
    let hh = hash_with(h, &[&[0u8; 8], m_hash, &salt]);
    let mut db = vec![0u8; em_len - salt_len - h_len - 2];
    db.push(1);
    db.extend_from_slice(&salt);
    let mask = mgf1(mg, &hh, em_len - h_len - 1);
    for (d, m) in db.iter_mut().zip(&mask) {
        *d ^= m;
    }
    db[0] &= 0xff >> (8 * em_len - em_bits);
    db.extend_from_slice(&hh);
    db.push(0xbc);
    Some(db)
}

/// EMSA-PSS-VERIFY; `salt_len` `None` recovers it from the encoding.
fn pss_verify(
    h: HashAlgorithm,
    mg: HashAlgorithm,
    m_hash: &[u8],
    em_full: &[u8],
    salt_len: Option<usize>,
    mod_bits: usize,
) -> bool {
    let em_bits = mod_bits - 1;
    let em_len = em_bits.div_ceil(8);
    let h_len = h.output_len();
    if em_full.len() < em_len || em_len < h_len + 2 {
        return false;
    }
    let (lead, em) = em_full.split_at(em_full.len() - em_len);
    if lead.iter().any(|&b| b != 0) || em[em_len - 1] != 0xbc {
        return false;
    }
    let (masked, rest) = em.split_at(em_len - h_len - 1);
    let hh = &rest[..h_len];
    let top = 0xffu8 >> (8 * em_len - em_bits);
    if masked[0] & !top != 0 {
        return false;
    }
    let mask = mgf1(mg, hh, masked.len());
    let mut db: Vec<u8> = masked.iter().zip(&mask).map(|(a, b)| a ^ b).collect();
    db[0] &= top;
    let Some(one) = db.iter().position(|&b| b != 0) else {
        return false;
    };
    if db[one] != 1 {
        return false;
    }
    let salt = &db[one + 1..];
    if let Some(s) = salt_len
        && salt.len() != s
    {
        return false;
    }
    hash_with(h, &[&[0u8; 8], m_hash, salt]) == hh
}

/// Signature options from JS.
struct SigOpts {
    hash: Option<String>,
    padding: Option<u32>,
    /// `None` = default; negative values are the `RSA_PSS_SALTLEN_*` constants.
    salt: Option<i64>,
    p1363: bool,
}

fn sig_opts(cx: &mut Ctx<'_>, a: &[NanBox], first: usize) -> Result<SigOpts, NanBox> {
    let hash = opt_string(cx, arg(a, first))?;
    let num = |cx: &mut Ctx<'_>, v: NanBox| -> Result<Option<f64>, NanBox> {
        if cx.type_of(v) == "number" {
            Ok(Some(cx.to_number(v)?))
        } else {
            Ok(None)
        }
    };
    let padding = num(cx, arg(a, first + 1))?.map(|p| p as u32);
    let salt = num(cx, arg(a, first + 2))?.map(|s| s as i64);
    let p1363 = opt_string(cx, arg(a, first + 3))?.as_deref() == Some("ieee-p1363");
    Ok(SigOpts {
        hash,
        padding,
        salt,
        p1363,
    })
}

fn invalid_digest() -> NodeError {
    NodeError::ossl(
        "ERR_OSSL_INVALID_DIGEST",
        "1C80007A",
        "Provider routines",
        "invalid digest",
    )
}

/// The digest for a signature: the named one (checked against an RSA-PSS
/// key's restriction) or the key's / SHA-256 default.
fn sig_hash(k: &NodeKey, o: &SigOpts) -> Result<HashAlgorithm, NodeError> {
    let restricted = k.pss.and_then(|p| p.hash);
    let h = match &o.hash {
        Some(n) => match resolve(n) {
            Some(Alg::Fixed(h)) => h,
            _ => return Err(invalid_digest()),
        },
        None => restricted.unwrap_or(HashAlgorithm::Sha256),
    };
    if let Some(r) = restricted
        && r != h
    {
        return Err(NodeError::ossl(
            "ERR_OSSL_DIGEST_NOT_ALLOWED",
            "1C8000AE",
            "Provider routines",
            "digest not allowed",
        ));
    }
    Ok(h)
}

const RSA_PKCS1_PADDING: u32 = 1;
const RSA_NO_PADDING: u32 = 3;
const RSA_PKCS1_OAEP_PADDING: u32 = 4;
const RSA_PKCS1_PSS_PADDING: u32 = 6;

fn sign_inner(k: &NodeKey, data: &[u8], o: &SigOpts) -> Result<Vec<u8>, NodeError> {
    match &k.m {
        Material::RsaPrivate(sk) => {
            let h = sig_hash(k, o)?;
            let m_hash = hash_with(h, &[data]);
            let pk = sk.public_key();
            let (bits, len) = rsa_bits(&pk);
            let pss = k.pss.is_some() || o.padding == Some(RSA_PKCS1_PSS_PADDING);
            let em = if pss {
                let mg = k.pss.and_then(|p| p.mgf1).unwrap_or(h);
                let max = len.saturating_sub(h.output_len() + 2) - usize::from(bits % 8 == 1);
                let min = k.pss.and_then(|p| p.salt).unwrap_or(0);
                let salt = match o.salt {
                    Some(-1) => h.output_len(),
                    None | Some(-2) => max,
                    Some(s) if s >= 0 => s as usize,
                    _ => return Err(invalid_salt()),
                };
                if salt < min {
                    return Err(NodeError::ossl(
                        "ERR_OSSL_PSS_SALTLEN_TOO_SMALL",
                        "1C8000AC",
                        "Provider routines",
                        "pss saltlen too small",
                    ));
                }
                if salt > max {
                    return Err(invalid_salt());
                }
                pss_encode(h, mg, &m_hash, salt, bits).ok_or_else(invalid_salt)?
            } else if o.padding.is_none_or(|p| p == RSA_PKCS1_PADDING) {
                let t = digest_info(h, &m_hash).ok_or_else(invalid_digest)?;
                if len < t.len() + 11 {
                    return Err(NodeError::ossl(
                        "ERR_OSSL_RSA_DIGEST_TOO_BIG_FOR_RSA_KEY",
                        "02000070",
                        "rsa routines",
                        "digest too big for rsa key",
                    ));
                }
                let mut em = vec![0u8, 1];
                em.resize(len - t.len() - 1, 0xff);
                em.push(0);
                em.extend_from_slice(&t);
                em
            } else {
                return Err(NodeError::ossl(
                    "ERR_OSSL_RSA_ILLEGAL_OR_UNSUPPORTED_PADDING_MODE",
                    "1C800096",
                    "Provider routines",
                    "illegal or unsupported padding mode",
                ));
            };
            sk.raw_private(&em)
                .map_err(|_| NodeError::plain("RSA signing failed"))
        }
        Material::EcPrivate { curve, d, .. } => {
            let h = sig_hash(k, o)?;
            let m_hash = hash_with(h, &[data]);
            let sk = BoxedEcdsaPrivateKey::from_bytes(*curve, &d.0)
                .map_err(|_| NodeError::plain("Invalid EC private key"))?;
            use HashAlgorithm as H;
            let sig = match h {
                H::Sha1 => sk.sign_prehash::<purecrypto::hash::Sha1>(&m_hash),
                H::Sha224 => sk.sign_prehash::<purecrypto::hash::Sha224>(&m_hash),
                H::Sha384 => sk.sign_prehash::<purecrypto::hash::Sha384>(&m_hash),
                H::Sha512 => sk.sign_prehash::<purecrypto::hash::Sha512>(&m_hash),
                _ => sk.sign_prehash::<purecrypto::hash::Sha256>(&m_hash),
            }
            .map_err(|_| NodeError::plain("ECDSA signing failed"))?;
            Ok(if o.p1363 {
                sig.to_bytes(*curve)
            } else {
                sig.to_der(*curve)
            })
        }
        Material::Okp {
            kind: Okp::Ed25519,
            private: Some(d),
            ..
        } => {
            if o.hash.is_some() {
                return Err(invalid_digest());
            }
            let seed = <[u8; 32]>::try_from(d.0.as_slice())
                .map_err(|_| NodeError::plain("Invalid Ed25519 key"))?;
            Ok(Ed25519PrivateKey::from_bytes(seed)
                .sign(data)
                .to_bytes()
                .to_vec())
        }
        _ => Err(NodeError::ossl(
            "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
            "03000096",
            "digital envelope routines",
            "operation not supported for this keytype",
        )),
    }
}

fn invalid_salt() -> NodeError {
    NodeError::ossl(
        "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
        "0200006E",
        "rsa routines",
        "data too large for key size",
    )
}

fn verify_inner(k: &NodeKey, data: &[u8], sig: &[u8], o: &SigOpts) -> Result<bool, NodeError> {
    let k = k.public();
    match &k.m {
        Material::RsaPublic(pk) => {
            let h = sig_hash(&k, o)?;
            let m_hash = hash_with(h, &[data]);
            let (bits, len) = rsa_bits(pk);
            if sig.len() != len {
                return Ok(false);
            }
            let Ok(em) = pk.raw_public(sig) else {
                return Ok(false);
            };
            let pss = k.pss.is_some() || o.padding == Some(RSA_PKCS1_PSS_PADDING);
            if pss {
                let mg = k.pss.and_then(|p| p.mgf1).unwrap_or(h);
                let salt = match o.salt {
                    Some(-1) => Some(h.output_len()),
                    None | Some(-2) => k.pss.and_then(|p| p.salt).filter(|_| false),
                    Some(s) if s >= 0 => Some(s as usize),
                    _ => return Err(invalid_salt()),
                };
                let ok = pss_verify(h, mg, &m_hash, &em, salt, bits);
                let min_ok = match (k.pss.and_then(|p| p.salt), salt) {
                    (Some(min), Some(s)) => s >= min,
                    _ => true,
                };
                Ok(ok && min_ok)
            } else {
                let Some(t) = digest_info(h, &m_hash) else {
                    return Err(invalid_digest());
                };
                if len < t.len() + 11 {
                    return Ok(false);
                }
                let mut want = vec![0u8, 1];
                want.resize(len - t.len() - 1, 0xff);
                want.push(0);
                want.extend_from_slice(&t);
                Ok(em == want)
            }
        }
        Material::EcPublic { curve, point } => {
            let h = sig_hash(&k, o)?;
            let m_hash = hash_with(h, &[data]);
            let n = curve.order_len();
            let s = if o.p1363 {
                if sig.len() != 2 * n {
                    return Ok(false);
                }
                BoxedEcdsaSignature::from_components(
                    BoxedUint::from_be_bytes(&sig[..n]),
                    BoxedUint::from_be_bytes(&sig[n..]),
                )
            } else {
                match BoxedEcdsaSignature::from_der_for_curve(sig, *curve) {
                    Ok(s) => s,
                    Err(_) => return Ok(false),
                }
            };
            Ok(BoxedEcdsaPublicKey::from_sec1(*curve, point)
                .is_ok_and(|pk| pk.verify_prehash(&m_hash, &s).is_ok()))
        }
        Material::Okp {
            kind: Okp::Ed25519,
            public,
            ..
        } => {
            if o.hash.is_some() {
                return Err(invalid_digest());
            }
            Ok(<[u8; 64]>::try_from(sig).is_ok_and(|s| {
                Ed25519PublicKey::from_bytes(*public)
                    .verify(data, &Ed25519Signature::from_bytes(s))
                    .is_ok()
            }))
        }
        _ => Err(NodeError::ossl(
            "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
            "03000096",
            "digital envelope routines",
            "operation not supported for this keytype",
        )),
    }
}

/// `sign(h, data, hash, padding, saltLength, dsaEncoding, cb?)` → signature.
fn sign(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let data = bytes(cx, arg(a, 1))?;
    let o = sig_opts(cx, a, 2)?;
    job(cx, arg(a, 6), move || {
        sign_inner(&k, &data, &o).map(super::bytes_out)
    })
}

/// `verify(h, data, signature, hash, padding, saltLength, dsaEncoding, cb?)`.
fn verify(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let k = key_of(cx, arg(a, 0))?;
    let data = bytes(cx, arg(a, 1))?;
    let sig = bytes(cx, arg(a, 2))?;
    let o = sig_opts(cx, a, 3)?;
    job(cx, arg(a, 7), move || {
        let ok = verify_inner(&k, &data, &sig, &o)?;
        let f: Finish = Box::new(move |cx: &mut Ctx<'_>| Ok(cx.boolean(ok)));
        Ok(f)
    })
}

// ---------------------------------------------------------- RSA encryption

fn rsa_err(id: &str, reason: &'static str, code: &'static str) -> NodeError {
    NodeError::ossl(code, id, "rsa routines", reason)
}

fn too_large() -> NodeError {
    rsa_err(
        "0200006E",
        "data too large for key size",
        "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
    )
}

/// RSAES-OAEP encoding (RFC 8017 7.1.1).
fn oaep_encode(h: HashAlgorithm, msg: &[u8], label: &[u8], k: usize) -> Result<Vec<u8>, NodeError> {
    let h_len = h.output_len();
    if k < 2 * h_len + 2 || msg.len() > k - 2 * h_len - 2 {
        return Err(too_large());
    }
    let l_hash = hash_with(h, &[label]);
    let mut db = l_hash;
    db.resize(k - msg.len() - h_len - 2, 0);
    db.push(1);
    db.extend_from_slice(msg);
    let mut seed = vec![0u8; h_len];
    OsRng.fill_bytes(&mut seed);
    let db_mask = mgf1(h, &seed, db.len());
    for (d, m) in db.iter_mut().zip(&db_mask) {
        *d ^= m;
    }
    let seed_mask = mgf1(h, &db, h_len);
    for (s, m) in seed.iter_mut().zip(&seed_mask) {
        *s ^= m;
    }
    let mut em = vec![0u8];
    em.extend_from_slice(&seed);
    em.extend_from_slice(&db);
    Ok(em)
}

/// RSAES-OAEP decoding; the checks are combined without early exits.
fn oaep_decode(h: HashAlgorithm, em: &[u8], label: &[u8]) -> Option<Vec<u8>> {
    let h_len = h.output_len();
    let k = em.len();
    if k < 2 * h_len + 2 {
        return None;
    }
    let (y, rest) = (em[0], &em[1..]);
    let (masked_seed, masked_db) = rest.split_at(h_len);
    let seed_mask = mgf1(h, masked_db, h_len);
    let seed: Vec<u8> = masked_seed
        .iter()
        .zip(&seed_mask)
        .map(|(a, b)| a ^ b)
        .collect();
    let db_mask = mgf1(h, &seed, masked_db.len());
    let db: Vec<u8> = masked_db.iter().zip(&db_mask).map(|(a, b)| a ^ b).collect();
    let l_hash = hash_with(h, &[label]);
    let mut bad = y;
    for (a, b) in db[..h_len].iter().zip(&l_hash) {
        bad |= a ^ b;
    }
    // Find the 0x01 separator in constant time over the padding.
    let mut found = 0u8;
    let mut idx = 0usize;
    for (i, &b) in db[h_len..].iter().enumerate() {
        let is_one = u8::from(b == 1);
        let is_zero = u8::from(b == 0);
        let take = is_one & (found ^ 1);
        idx |= (i + h_len) * usize::from(take);
        // A non-zero, non-one byte before the separator is an error.
        bad |= (found ^ 1) & (is_one ^ 1) & (is_zero ^ 1);
        found |= is_one;
    }
    bad |= found ^ 1;
    if bad != 0 {
        return None;
    }
    Some(db[idx + 1..].to_vec())
}

/// `rsaCipher(op, h, data, padding, oaepHash, oaepLabel, cb?)`: `op` is
/// `publicEncrypt`, `privateDecrypt`, `privateEncrypt` or `publicDecrypt`.
fn rsa_cipher(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let op = string(cx, arg(a, 0))?;
    let k = key_of(cx, arg(a, 1))?;
    let data = Secret(bytes(cx, arg(a, 2))?);
    let padding = cx.to_number(arg(a, 3))? as u32;
    let oaep_hash = opt_string(cx, arg(a, 4))?.unwrap_or_else(|| String::from("sha1"));
    let label = opt_bytes(cx, arg(a, 5))?.unwrap_or_default();
    let h = match resolve(&oaep_hash) {
        Some(Alg::Fixed(h)) => h,
        _ => {
            return Err(
                NodeError::type_err("ERR_OSSL_EVP_INVALID_DIGEST", "Invalid digest used").throw(cx),
            );
        }
    };
    let private_op = op.starts_with("private");
    let decrypting = op == "privateDecrypt" || op == "publicDecrypt";
    if private_op && !k.is_private() {
        return Err(
            NodeError::type_err("ERR_INVALID_ARG_TYPE", "The key must be a private key").throw(cx),
        );
    }
    let Some(pk) = k.rsa_public() else {
        return Err(NodeError::ossl(
            "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
            "03000096",
            "digital envelope routines",
            "operation not supported for this keytype",
        )
        .throw(cx));
    };
    job(cx, arg(a, 6), move || {
        let (_, len) = rsa_bits(&pk);
        let sk = match &k.m {
            Material::RsaPrivate(sk) => Some(sk),
            _ => None,
        };
        let out = match (op.as_str(), padding) {
            ("publicEncrypt", RSA_PKCS1_OAEP_PADDING) => {
                let em = oaep_encode(h, &data.0, &label, len)?;
                pk.raw_public(&em).map_err(|_| too_large())?
            }
            ("publicEncrypt", RSA_PKCS1_PADDING) => pk
                .encrypt_pkcs1v15(&data.0, &mut OsRng)
                .map_err(|_| too_large())?,
            ("privateDecrypt", RSA_PKCS1_OAEP_PADDING) => {
                let sk = sk.ok_or_else(unsupported)?;
                if data.0.len() != len {
                    return Err(rsa_err(
                        "02000079",
                        "oaep decoding error",
                        "ERR_OSSL_RSA_OAEP_DECODING_ERROR",
                    ));
                }
                let em = Secret(sk.raw_private(&data.0).map_err(|_| too_large())?);
                oaep_decode(h, &em.0, &label).ok_or_else(|| {
                    rsa_err(
                        "02000079",
                        "oaep decoding error",
                        "ERR_OSSL_RSA_OAEP_DECODING_ERROR",
                    )
                })?
            }
            ("privateDecrypt", RSA_PKCS1_PADDING) => {
                let sk = sk.ok_or_else(unsupported)?;
                sk.decrypt_pkcs1v15_implicit(&data.0).map_err(|_| {
                    rsa_err(
                        "02000072",
                        "padding check failed",
                        "ERR_OSSL_RSA_PADDING_CHECK_FAILED",
                    )
                })?
            }
            ("privateEncrypt", RSA_PKCS1_PADDING) => {
                let sk = sk.ok_or_else(unsupported)?;
                if data.0.len() + 11 > len {
                    return Err(too_large());
                }
                let mut em = vec![0u8, 1];
                em.resize(len - data.0.len() - 1, 0xff);
                em.push(0);
                em.extend_from_slice(&data.0);
                let em = Secret(em);
                sk.raw_private(&em.0).map_err(|_| too_large())?
            }
            ("publicDecrypt", RSA_PKCS1_PADDING) => {
                let em = pk.raw_public(&data.0).map_err(|_| too_large())?;
                let ok = em.len() == len && em[0] == 0 && em[1] == 1;
                let sep = em.iter().skip(2).position(|&b| b != 0xff).map(|i| i + 2);
                match sep {
                    Some(i) if ok && em[i] == 0 && i >= 10 => em[i + 1..].to_vec(),
                    _ => {
                        return Err(rsa_err(
                            "0200008A",
                            "invalid padding",
                            "ERR_OSSL_RSA_INVALID_PADDING",
                        ));
                    }
                }
            }
            (_, RSA_NO_PADDING) => {
                if data.0.len() > len {
                    return Err(if decrypting {
                        rsa_err(
                            "0200006C",
                            "data greater than mod len",
                            "ERR_OSSL_RSA_DATA_GREATER_THAN_MOD_LEN",
                        )
                    } else {
                        too_large()
                    });
                }
                if data.0.len() < len {
                    return Err(rsa_err(
                        "0200007A",
                        "data too small for key size",
                        "ERR_OSSL_RSA_DATA_TOO_SMALL_FOR_KEY_SIZE",
                    ));
                }
                if private_op {
                    sk.ok_or_else(unsupported)?
                        .raw_private(&data.0)
                        .map_err(|_| too_large())?
                } else {
                    pk.raw_public(&data.0).map_err(|_| too_large())?
                }
            }
            _ => {
                return Err(NodeError::ossl(
                    "ERR_OSSL_RSA_UNKNOWN_PADDING_TYPE",
                    "02000076",
                    "rsa routines",
                    "unknown padding type",
                ));
            }
        };
        Ok(super::bytes_out(out))
    })
}

// --------------------------------------------------------- key agreement

/// `diffieHellman(privateHandle, publicHandle)` → the shared secret.
fn diffie_hellman(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let mine = key_of(cx, arg(a, 0))?;
    let theirs = key_of(cx, arg(a, 1))?.public();
    if mine.kind() != theirs.kind() {
        let msg = alloc::format!(
            "Incompatible key types for Diffie-Hellman: {} and {}",
            mine.kind(),
            theirs.kind()
        );
        return Err(NodeError::err("ERR_CRYPTO_INCOMPATIBLE_KEY", msg).throw(cx));
    }
    let r = match (&mine.m, &theirs.m) {
        (Material::EcPrivate { curve, .. }, Material::EcPublic { curve: c2, .. })
            if curve != c2 =>
        {
            return Err(NodeError::ossl(
                "ERR_OSSL_MISMATCHING_DOMAIN_PARAMETERS",
                "1C8000CB",
                "Provider routines",
                "mismatching domain parameters",
            )
            .throw(cx));
        }
        (Material::EcPrivate { curve, d, .. }, Material::EcPublic { point, .. }) => {
            ecdh(*curve, &d.0, point).ok()
        }
        (
            Material::Okp {
                kind: Okp::X25519,
                private: Some(d),
                ..
            },
            Material::Okp { public, .. },
        ) => <[u8; 32]>::try_from(d.0.as_slice())
            .ok()
            .and_then(|s| X25519PrivateKey::from_bytes(s).diffie_hellman(public).ok())
            .map(|s| s.to_vec()),
        _ => None,
    };
    match r {
        Some(s) => Ok(cx.new_uint8_array(s)),
        None => Err(NodeError::err(
            "ERR_CRYPTO_OPERATION_FAILED",
            "Failed to derive shared secret",
        )
        .throw(cx)),
    }
}

fn ecdh(curve: CurveId, d: &[u8], point: &[u8]) -> Result<Vec<u8>, ()> {
    let sk = BoxedEcdhPrivateKey::from_bytes(curve, d).map_err(|_| ())?;
    let pk = BoxedEcdsaPublicKey::from_sec1(curve, point).map_err(|_| ())?;
    sk.diffie_hellman(&pk).map_err(|_| ())
}

fn curve_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<CurveId, NanBox> {
    let s = string(cx, v)?;
    match CURVES.iter().find(|c| c.1 == s).map(|c| c.0) {
        Some(c) => Ok(c),
        None => {
            Err(NodeError::type_err("ERR_CRYPTO_INVALID_CURVE", "Invalid EC curve name").throw(cx))
        }
    }
}

/// `ecdhGenerate(curve)` → `[private scalar, uncompressed public point]`.
fn ecdh_generate(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let c = curve_arg(cx, arg(a, 0))?;
    let sk = BoxedEcdsaPrivateKey::generate(c, &mut OsRng);
    let d = sk.to_bytes().to_vec();
    let p = sk.public_key().to_sec1();
    let d = cx.new_uint8_array(d);
    let p = cx.new_uint8_array(p);
    Ok(cx.new_array(vec![d, p]))
}

/// `ecdhPublic(curve, private)` → the uncompressed public point, or throws
/// for an out-of-range scalar.
fn ecdh_public(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let c = curve_arg(cx, arg(a, 0))?;
    let d = Secret(bytes(cx, arg(a, 1))?);
    match BoxedEcdsaPrivateKey::from_bytes(c, &d.0) {
        Ok(sk) if d.0.len() <= c.order_len() => {
            let p = sk.public_key().to_sec1();
            Ok(cx.new_uint8_array(p))
        }
        _ => Err(NodeError::err(
            "ERR_CRYPTO_INVALID_KEYTYPE",
            "Private key is not valid for specified curve.",
        )
        .throw(cx)),
    }
}

/// `ecdhCompute(curve, private, peerPoint)` → the shared secret.
fn ecdh_compute(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let c = curve_arg(cx, arg(a, 0))?;
    let d = Secret(bytes(cx, arg(a, 1))?);
    let peer = bytes(cx, arg(a, 2))?;
    match ecdh(c, &d.0, &peer) {
        Ok(s) => Ok(cx.new_uint8_array(s)),
        Err(()) => Err(NodeError::err(
            "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
            "Public key is not valid for specified curve",
        )
        .throw(cx)),
    }
}

/// `ecPointConvert(curve, point, form)` → the point in `form`
/// (`compressed` / `uncompressed` / `hybrid`).
fn ec_point_convert(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let c = curve_arg(cx, arg(a, 0))?;
    let point = bytes(cx, arg(a, 1))?;
    let form = string(cx, arg(a, 2))?;
    let Ok(p) = BoxedEcdsaPublicKey::from_sec1(c, &point) else {
        return Err(NodeError::err(
            "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
            "Public key is not valid for specified curve",
        )
        .throw(cx));
    };
    let mut u = p.to_sec1();
    let f = c.field_len();
    let odd = u[2 * f] & 1;
    match form.as_str() {
        "compressed" => {
            u.truncate(1 + f);
            u[0] = 2 | odd;
        }
        "hybrid" => u[0] = 6 | odd,
        _ => {}
    }
    Ok(cx.new_uint8_array(u))
}

/// `curves()` → the `getCurves()` list.
fn curves(cx: &mut Ctx<'_>, _a: &[NanBox]) -> R {
    let mut names: Vec<&str> = CURVES.iter().map(|c| c.1).collect();
    names.sort_unstable();
    let v: Vec<NanBox> = names.iter().map(|n| cx.string(n)).collect();
    Ok(cx.new_array(v))
}

// ------------------------------------------------- finite-field DH

/// `dhGroup(name)` → `[prime, generator]` of a named MODP group.
fn dh_group(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    use purecrypto::dh::groups;
    let name = string(cx, arg(a, 0))?;
    let g = match name.as_str() {
        "modp14" => groups::group14(),
        "modp15" => groups::group15(),
        "modp16" => groups::group16(),
        "modp17" => groups::group17(),
        "modp18" => groups::group18(),
        _ => {
            return Err(
                NodeError::err("ERR_CRYPTO_UNKNOWN_DH_GROUP", "Unknown DH group").throw(cx),
            );
        }
    };
    let p = cx.new_uint8_array(uint_bytes(g.p()));
    let generator = cx.new_uint8_array(uint_bytes(g.g()));
    Ok(cx.new_array(vec![p, generator]))
}

/// `dhCompute(prime, generatorOrPeer, private)` → `peer^private mod p`
/// padded to the prime's length (the public key when given the generator).
fn dh_compute(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let p = bytes(cx, arg(a, 0))?;
    let base = bytes(cx, arg(a, 1))?;
    let x = Secret(bytes(cx, arg(a, 2))?);
    let pm = BoxedUint::from_be_bytes(&p);
    let b = BoxedUint::from_be_bytes(&base);
    if pm.bit_len() < 2 || !pm.is_odd() {
        return Err(NodeError::err("ERR_CRYPTO_OPERATION_FAILED", "Invalid prime").throw(cx));
    }
    // A peer key must be in [2, p - 2].
    let one = BoxedUint::from_be_bytes(&[1]);
    let pm1 = pm.sub(&one);
    if b.bit_len() < 2 || !b.lt(&pm1) {
        return Err(
            NodeError::range("ERR_CRYPTO_INVALID_KEYLEN", "Supplied key is too small").throw(cx),
        );
    }
    let r = purecrypto::bignum::BoxedMontModulus::new(&pm).pow(&b, &BoxedUint::from_be_bytes(&x.0));
    let len = pm.bit_len().div_ceil(8);
    Ok(cx.new_uint8_array(r.to_be_bytes(len)))
}

// ------------------------------------------------------------------ primes

/// Miller–Rabin with `rounds` random bases (after trial division by the
/// small primes).
fn is_probable_prime(n: &BoxedUint, rounds: usize) -> bool {
    const SMALL: [u64; 24] = [
        2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89,
    ];
    let bits = n.bit_len();
    if bits <= 7 {
        let v = n.to_be_bytes(1)[0];
        let v = u64::from(v);
        return v >= 2 && (SMALL.contains(&v) || SMALL.iter().all(|p| v % p != 0));
    }
    for p in SMALL {
        let (_, r) = n.divrem(&BoxedUint::from_u64(p));
        if r.is_zero() {
            return false;
        }
    }
    let len = bits.div_ceil(8);
    let one = BoxedUint::from_u64(1);
    let n1 = n.sub(&one);
    let n1_bytes = n1.to_be_bytes(len);
    let mut s = 0usize;
    while s < bits && (n1_bytes[len - 1 - s / 8] >> (s % 8)) & 1 == 0 {
        s += 1;
    }
    let d = n1.shr_bits(s);
    let m = purecrypto::bignum::BoxedMontModulus::new(n);
    let n3 = n.sub(&BoxedUint::from_u64(3));
    let eq = |a: &BoxedUint, b: &[u8]| a.to_be_bytes(len) == b;
    let one_bytes = one.to_be_bytes(len);
    'outer: for _ in 0..rounds {
        let mut buf = vec![0u8; len + 8];
        OsRng.fill_bytes(&mut buf);
        let a = BoxedUint::from_be_bytes(&buf)
            .reduce(&n3)
            .add(&BoxedUint::from_u64(2));
        let mut x = m.pow(&a, &d);
        if eq(&x, &one_bytes) || eq(&x, &n1_bytes) {
            continue;
        }
        for _ in 1..s {
            x = m.mul_mod(&x, &x);
            if eq(&x, &n1_bytes) {
                continue 'outer;
            }
        }
        return false;
    }
    true
}

/// `primeCheck(bytes, checks)` → whether the big-endian number is prime.
fn prime_check(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let b = bytes(cx, arg(a, 0))?;
    let checks = usize_arg(cx, arg(a, 1))?;
    let rounds = if checks == 0 { 64 } else { checks.min(256) };
    let n = BoxedUint::from_be_bytes(&b);
    job(cx, arg(a, 2), move || {
        let ok = is_probable_prime(&n, rounds);
        let f: Finish = Box::new(move |cx: &mut Ctx<'_>| Ok(cx.boolean(ok)));
        Ok(f)
    })
}

/// `primeGenerate(bits, safe, cb?)` → a random prime of exactly `bits`
/// bits (a safe prime, `(p - 1) / 2` also prime, with `safe`).
fn prime_generate(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let bits = usize_arg(cx, arg(a, 0))?;
    let safe = cx.to_boolean(arg(a, 1));
    if bits < 2 || (safe && bits < 3) || bits > 8192 {
        return Err(
            NodeError::range("ERR_OUT_OF_RANGE", "The value of \"size\" is out of range.")
                .throw(cx),
        );
    }
    job(cx, arg(a, 2), move || {
        let len = bits.div_ceil(8);
        loop {
            let mut buf = vec![0u8; len];
            OsRng.fill_bytes(&mut buf);
            let extra = len * 8 - bits;
            buf[0] &= 0xff >> extra;
            buf[0] |= 0x80 >> extra;
            if bits > 2 {
                // The top two bits set, as OpenSSL does (so p·q keeps its size).
                if extra < 7 {
                    buf[0] |= 0x40 >> extra;
                } else if len > 1 {
                    buf[1] |= 0x80;
                }
            }
            buf[len - 1] |= if safe { 3 } else { 1 };
            let p = BoxedUint::from_be_bytes(&buf);
            if bits == 2 {
                return Ok(super::bytes_out(p.to_be_bytes(len)));
            }
            if !is_probable_prime(&p, 32) {
                continue;
            }
            if safe && !is_probable_prime(&p.shr_bits(1), 32) {
                continue;
            }
            return Ok(super::bytes_out(p.to_be_bytes(len)));
        }
    })
}

pub(super) const PRIMS: &[(&str, super::Prim)] = &[
    ("primeCheck", prime_check),
    ("primeGenerate", prime_generate),
    ("keySecret", key_secret),
    ("keyImport", key_import),
    ("keyJwk", key_jwk),
    ("keyInfo", key_info),
    ("keyExport", key_export),
    ("keyExportJwk", key_export_jwk),
    ("keyPublic", key_public),
    ("keyEquals", key_equals),
    ("keySecretBytes", key_secret_bytes),
    ("keyFromCryptoKey", key_from_crypto_key),
    ("keyGenerate", key_generate),
    ("sign", sign),
    ("verify", verify),
    ("rsaCipher", rsa_cipher),
    ("diffieHellman", diffie_hellman),
    ("ecdhGenerate", ecdh_generate),
    ("ecdhPublic", ecdh_public),
    ("ecdhCompute", ecdh_compute),
    ("ecPointConvert", ec_point_convert),
    ("curves", curves),
    ("dhGroup", dh_group),
    ("dhCompute", dh_compute),
];
