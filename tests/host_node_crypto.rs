//! `node:crypto` (ROADMAP §4.5), driven through `kataan run` over the
//! fixtures in `testdata/node/crypto/`.
//!
//! The fixtures check standard known-answer vectors (FIPS 180-4 / 202,
//! RFC 1321, RFC 2202 / 4231 HMAC, RFC 6070 PBKDF2, RFC 7914 scrypt,
//! RFC 5869 HKDF, NIST SP 800-38A, the GCM spec, RFC 8439, RFC 7748) and
//! Node's own deterministic outputs over fixed keys (`keys.json`, made once
//! with Node 22; signatures and ciphertexts Node made with randomness are
//! verified / decrypted rather than compared). Each `.expected` was recorded
//! from Node 22 (`node <fixture> > <fixture>.expected`), so the tests do not
//! need `node`. Nothing printed depends on randomness.
#![cfg(all(feature = "cli", feature = "crypto"))]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("crypto");
    p.extend(rel.split('/'));
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` and returns its stdout, asserting success.
fn run(rel: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

fn check(rel: &str) {
    let got = run(rel);
    let want = expected(rel);
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
        panic!(
            "{rel}: output differs from Node's at line {}\n  got:  {:?}\n  want: {:?}",
            first + 1,
            got.lines().nth(first),
            want.lines().nth(first)
        );
    }
}

/// `createHash` / `hash()` / `createHmac`: every digest's known answers,
/// aliases, SHAKE lengths, encodings, `copy()`, streams, errors.
#[test]
fn hashes_and_hmac() {
    check("hash.js");
}

/// `Hash` / `Hmac` / `hash()` argument handling: input and output
/// encodings (unknown names, odd hex, lone surrogates), finalization,
/// `copy()`, XOF lengths, and `randomUUID` / `randomBytes` checks.
#[test]
fn hash_arguments() {
    check("hash_args.js");
}

/// PBKDF2, scrypt and HKDF vectors, the async forms and parameter errors.
#[test]
fn key_derivation() {
    check("kdf.js");
}

/// Block, stream and AEAD ciphers: SP 800-38A, GCM, RFC 8439, padding and
/// `update()` sizes, encodings, `getCipherInfo`, streams, errors.
#[test]
fn ciphers() {
    check("cipher.js");
}

/// `KeyObject` import / export in every encoding, encrypted keys,
/// certificates, secret keys, CryptoKey interop, errors.
#[test]
fn key_objects() {
    check("keys.js");
}

/// RSA PKCS#1 v1.5 / PSS, ECDSA (DER, P1363), Ed25519 signatures; Node's
/// signatures and ciphertexts verified / decrypted; OAEP, PKCS#1 and raw
/// RSA encryption; `createSign` / `createVerify`; errors.
#[test]
fn signatures_and_rsa_encryption() {
    check("sign.js");
}

/// `generateKeyPair(Sync)` / `generateKey(Sync)` for every key type, with
/// encodings, async callbacks and option validation.
#[test]
fn key_generation() {
    check("keygen.js");
}

/// ECDH (RFC 5903), point formats, `diffieHellman()` (RFC 7748 X25519),
/// MODP Diffie-Hellman, `checkPrime` / `generatePrime`.
#[test]
fn key_agreement_and_primes() {
    check("dh.js");
}

/// `X509Certificate`: names, alternative names, dates, fingerprints,
/// host / IP / e-mail checks, issuance and signature verification.
#[test]
fn x509_certificates() {
    check("x509.js");
}

/// Randomness (shapes and ranges), `timingSafeEqual`, the module surface
/// and `webcrypto` identity.
#[test]
fn randomness_and_surface() {
    check("random.js");
}

/// `import` of `node:crypto` / `crypto`: named and default exports.
#[test]
fn esm_import() {
    check("esm.mjs");
}
