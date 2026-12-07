//! The parts of `node:tls` beyond a socket's own threads (ROADMAP §4.5):
//! server secure contexts (`key` / `cert` or a PKCS#12 `pfx`, client
//! certificates with `requestCert`, session tickets), resumable client
//! sessions, `tls.rootCertificates`, and TLS over an existing stream.
//!
//! - **Sessions**: purecrypto's [`ResumptionSession`] is opaque (it has no
//!   serialized form), so `getSession()` / the `'session'` event hand out a
//!   random token naming a session kept here; passing the token back as
//!   `session` resumes it. Tokens live as long as the process (the newest
//!   [`MAX_SESSIONS`]); one from elsewhere is ignored (a full handshake).
//! - **Wrapped streams** (`tls.connect({ socket })`, `new
//!   tls.TLSSocket(socket)`): the engine runs on the loop thread, fed the
//!   bytes the JavaScript side reads from the underlying stream and
//!   returning those it must write to it ([`tls_wrap_pump`] /
//!   [`tls_wrap_send`]), so any `Duplex` can carry TLS — a connected
//!   `net.Socket` after a STARTTLS exchange, a proxy tunnel, a pipe.

use super::net::{
    Eng, NetError, add_context, arg, ca_list, cert_error, client_config, client_tls, context,
    embedded_roots, error_value, id_arg, next_id, opt, pem_blocks, refused_client_cert,
    secure_info, secure_value, signing_key, string_list, tls_error,
};
use super::node::make_buffer;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use purecrypto::tls::ResumptionSession;
use std::collections::HashMap;
use std::sync::Mutex;

// ------------------------------------------------------------- sessions

/// How many resumable sessions the process keeps (the oldest go first).
const MAX_SESSIONS: usize = 1024;

/// What a session token starts with.
const TOKEN_TAG: &[u8] = b"kataan-tls-session:";

static SESSIONS: Mutex<Vec<(Vec<u8>, ResumptionSession)>> = Mutex::new(Vec::new());

fn random_bytes(n: usize) -> Vec<u8> {
    use purecrypto::rng::{OsRng, RngCore};
    let mut b = alloc::vec![0u8; n];
    OsRng.fill_bytes(&mut b);
    b
}

/// Keeps `s` and returns the token that names it.
pub(super) fn store_session(s: ResumptionSession) -> Vec<u8> {
    let mut token = TOKEN_TAG.to_vec();
    token.extend(random_bytes(16));
    let mut m = SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if m.len() >= MAX_SESSIONS {
        m.remove(0);
    }
    m.push((token.clone(), s));
    token
}

/// The session `token` names, if this process issued it.
pub(super) fn find_session(token: &[u8]) -> Option<ResumptionSession> {
    let m = SESSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    m.iter()
        .rev()
        .find(|(t, _)| t.as_slice() == token)
        .map(|(_, s)| s.clone())
}

// ------------------------------------------------------------- identities

/// A certificate chain, its key, and (from a PKCS#12 file) the other
/// certificates it carries.
pub(super) struct Ident {
    pub(super) chain: Vec<Vec<u8>>,
    pub(super) key: purecrypto::tls::SigningKey,
    pub(super) extra: Vec<Vec<u8>>,
}

/// A JavaScript `Error` with `message` and, when not empty, `code`.
fn js_error(cx: &mut Ctx<'_>, msg: &str, code: &str) -> NanBox {
    let e = cx.error(msg);
    if !code.is_empty() {
        let c = cx.string(code);
        cx.set(e, "code", c);
    }
    e
}

/// The identity in `o`: `pfx` (+ `passphrase`) or `key` + `cert` (PEM
/// strings); `None` without one. `required`: a server's, whose absence
/// throws.
pub(super) fn identity(
    cx: &mut Ctx<'_>,
    o: NanBox,
    required: bool,
) -> Result<Option<Ident>, NanBox> {
    let pfx = opt(cx, o, "pfx");
    if !pfx.is_undefined() && !pfx.is_null() {
        let der = super::node::read_bytes(cx, pfx);
        let pass = opt(cx, o, "passphrase");
        let pass = if pass.is_undefined() || pass.is_null() {
            String::new()
        } else {
            cx.to_string(pass)?
        };
        return pfx_identity(&der, &pass)
            .map(Some)
            .map_err(|(msg, code)| js_error(cx, msg, code));
    }
    let key = opt(cx, o, "key");
    let cert = opt(cx, o, "cert");
    if key.is_undefined() || cert.is_undefined() || key.is_null() || cert.is_null() {
        if required {
            return Err(js_error(
                cx,
                "A TLS server needs both a key and a certificate",
                "ERR_TLS_MISSING_IDENTITY",
            ));
        }
        return Ok(None);
    }
    let key = cx.to_string(key)?;
    let key = plain_key(cx, key, o)?;
    let cert = cx.to_string(cert)?;
    let Some(sk) = signing_key(&key) else {
        return Err(js_error(
            cx,
            "error:1E08010C:DECODER routines::unsupported",
            "ERR_OSSL_UNSUPPORTED",
        ));
    };
    let chain = pem_blocks(&cert, "CERTIFICATE");
    if chain.is_empty() {
        return Err(js_error(
            cx,
            "error:0480006C:PEM routines::no start line",
            "ERR_OSSL_PEM_NO_START_LINE",
        ));
    }
    if purecrypto::tls::Identity::new(chain.clone(), sk.clone())
        .check_key_matches_leaf()
        .is_err()
    {
        return Err(js_error(
            cx,
            "error:05800074:x509 certificate routines::key values mismatch",
            "ERR_OSSL_X509_KEY_VALUES_MISMATCH",
        ));
    }
    Ok(Some(Ident {
        chain,
        key: sk,
        extra: Vec::new(),
    }))
}

/// `pem` with an encrypted private key (PKCS#8 PBES2 or traditional
/// `Proc-Type: 4,ENCRYPTED`) decrypted under `o.passphrase`; a plain key as
/// is. A key that does not decrypt (or no passphrase) throws OpenSSL's `bad
/// decrypt`, as in Node.
fn plain_key(cx: &mut Ctx<'_>, pem: String, o: NanBox) -> Result<String, NanBox> {
    let pass = opt(cx, o, "passphrase");
    let pass = if pass.is_undefined() || pass.is_null() {
        None
    } else {
        Some(cx.to_string(pass)?)
    };
    match super::crypto::decrypt_private_pem(&pem, pass.as_deref().map(str::as_bytes)) {
        Ok(None) => Ok(pem),
        Ok(Some((label, mut der))) => {
            let body = super::web::b64_encode(&der);
            der.fill(0);
            Ok(alloc::format!(
                "-----BEGIN {label}-----\n{body}\n-----END {label}-----\n"
            ))
        }
        Err(()) => {
            let e = js_error(
                cx,
                "error:1C800064:Provider routines::bad decrypt",
                "ERR_OSSL_BAD_DECRYPT",
            );
            let l = cx.string("Provider routines");
            cx.set(e, "library", l);
            let r = cx.string("bad decrypt");
            cx.set(e, "reason", r);
            Err(e)
        }
    }
}

// ------------------------------------------------------------- tuning

/// The cipher suites purecrypto negotiates: IANA code and OpenSSL's name.
const SUITES: [(u16, &str); 9] = [
    (0x1302, "TLS_AES_256_GCM_SHA384"),
    (0x1303, "TLS_CHACHA20_POLY1305_SHA256"),
    (0x1301, "TLS_AES_128_GCM_SHA256"),
    (0xC02F, "ECDHE-RSA-AES128-GCM-SHA256"),
    (0xC02B, "ECDHE-ECDSA-AES128-GCM-SHA256"),
    (0xC030, "ECDHE-RSA-AES256-GCM-SHA384"),
    (0xC02C, "ECDHE-ECDSA-AES256-GCM-SHA384"),
    (0xCCA8, "ECDHE-RSA-CHACHA20-POLY1305"),
    (0xCCA9, "ECDHE-ECDSA-CHACHA20-POLY1305"),
];

/// OpenSSL's name of suite `id` (`getCipher().name`).
pub(super) fn openssl_suite_name(id: u16) -> Option<&'static str> {
    SUITES.iter().find(|s| s.0 == id).map(|s| s.1)
}

/// A key-exchange group of `ecdhCurve` by its OpenSSL / NIST name.
fn group_by_name(name: &str) -> Option<purecrypto::tls::NamedGroup> {
    use purecrypto::tls::NamedGroup as G;
    let n = name.to_ascii_lowercase();
    Some(match n.as_str() {
        "x25519" => G::X25519,
        "p-256" | "prime256v1" | "secp256r1" => G::Secp256r1,
        "p-384" | "secp384r1" => G::Secp384r1,
        "p-521" | "secp521r1" => G::Secp521r1,
        "x25519mlkem768" => G::X25519MlKem768,
        "secp256r1mlkem768" => G::SecP256r1MlKem768,
        "secp384r1mlkem1024" => G::SecP384r1MlKem1024,
        "ffdhe2048" => G::Ffdhe2048,
        "ffdhe3072" => G::Ffdhe3072,
        "ffdhe4096" => G::Ffdhe4096,
        "ffdhe6144" => G::Ffdhe6144,
        "ffdhe8192" => G::Ffdhe8192,
        _ => return None,
    })
}

/// The key-exchange groups offered and accepted without `ecdhCurve` (or
/// with `"auto"`): OpenSSL 3's default list as Node 22 sends it
/// (`x25519:secp256r1:x448:secp521r1:secp384r1:ffdhe2048:…:ffdhe8192`),
/// less `x448`, which purecrypto does not implement. No post-quantum
/// hybrid: Node 22 has none, so `X25519MLKEM768` is used only when an
/// `ecdhCurve` names it.
const DEFAULT_GROUPS: [purecrypto::tls::NamedGroup; 9] = {
    use purecrypto::tls::NamedGroup as G;
    [
        G::X25519,
        G::Secp256r1,
        G::Secp521r1,
        G::Secp384r1,
        G::Ffdhe2048,
        G::Ffdhe3072,
        G::Ffdhe4096,
        G::Ffdhe6144,
        G::Ffdhe8192,
    ]
};

/// `getEphemeralKeyInfo()` of group `g`: `{ type, name, size }` for an
/// (EC)DH group (`{ type: 'DH', size }` for a finite-field one), and for a
/// hybrid KEM `{ type: 'TLSGroup', name }` — what Node 24 (OpenSSL 3.5)
/// reports for one, OpenSSL having no single key to size.
pub(super) fn group_value(cx: &mut Ctx<'_>, g: purecrypto::tls::NamedGroup) -> NanBox {
    use purecrypto::tls::NamedGroup as G;
    let (typ, name, size) = match g {
        G::X25519 => ("ECDH", Some("X25519"), Some(253)),
        G::Secp256r1 => ("ECDH", Some("prime256v1"), Some(256)),
        G::Secp384r1 => ("ECDH", Some("secp384r1"), Some(384)),
        G::Secp521r1 => ("ECDH", Some("secp521r1"), Some(521)),
        G::Ffdhe2048 => ("DH", None, Some(2048)),
        G::Ffdhe3072 => ("DH", None, Some(3072)),
        G::Ffdhe4096 => ("DH", None, Some(4096)),
        G::Ffdhe6144 => ("DH", None, Some(6144)),
        G::Ffdhe8192 => ("DH", None, Some(8192)),
        other => ("TLSGroup", Some(other.name()), None),
    };
    let o = cx.new_object();
    let t = cx.string(typ);
    cx.set(o, "type", t);
    if let Some(n) = name {
        let n = cx.string(n);
        cx.set(o, "name", n);
    }
    if let Some(size) = size {
        cx.set(o, "size", NanBox::number(f64::from(size)));
    }
    o
}

/// Protocol versions, key-exchange groups and cipher suites of a client or
/// a server context (`minVersion` / `maxVersion`, `ecdhCurve`, `ciphers`,
/// `honorCipherOrder`).
#[derive(Clone, Default)]
pub(super) struct Tuning {
    min: Option<purecrypto::tls::ProtocolVersion>,
    max: Option<purecrypto::tls::ProtocolVersion>,
    groups: Option<Vec<purecrypto::tls::NamedGroup>>,
    /// The suites in preference order; `None`: Node's default order.
    suites: Option<Vec<u16>>,
    /// A server picks the suite in its own order (else the client's).
    honor_order: bool,
}

impl Tuning {
    pub(super) fn apply(
        &self,
        mut b: purecrypto::tls::ConfigBuilder,
    ) -> purecrypto::tls::ConfigBuilder {
        if let Some(v) = self.min {
            b = b.min_version(v);
        }
        if let Some(v) = self.max {
            b = b.max_version(v);
        }
        // As OpenSSL: the groups in order, a key share for the first only
        // (a server wanting another asks for it with a HelloRetryRequest).
        // TLS 1.2 ignores both: purecrypto's 1.2 engines use their own
        // curve list (x25519, P-256, P-384, P-521).
        let groups = self.groups.as_deref().unwrap_or(&DEFAULT_GROUPS);
        b = b
            .key_exchange_groups(groups)
            .key_shares(&groups[..1.min(groups.len())]);
        // TLS 1.2 renegotiation (RFC 5746, with the Extended Master Secret
        // purecrypto insists on), both ways, as in Node. Node's own limit on
        // client-initiated ones (`tls.CLIENT_RENEG_LIMIT` per
        // `CLIENT_RENEG_WINDOW`) is applied by the JavaScript side, which
        // hears of every handshake a client starts. As OpenSSL, a peer may
        // present another certificate on a renegotiation (its chain is
        // verified in full all the same; the Extended Master Secret is what
        // stops a renegotiation being spliced onto another connection).
        b = b.renegotiation(
            purecrypto::tls::RenegotiationPolicy::enabled()
                .with_client_limit(None)
                .with_peer_certificate_change(true),
        );
        // (Node's default list, in its order, so a suite is picked as
        // OpenSSL would — servers follow the client unless told otherwise.)
        let all: Vec<u16> = SUITES.iter().map(|s| s.0).collect();
        b.cipher_suites(self.suites.as_deref().unwrap_or(&all))
            .prefer_server_cipher_order(self.honor_order)
    }
}

/// The [`Tuning`] in `o`. (The JavaScript side validated the version
/// names; TLS 1.0 / 1.1 are not implemented, so they mean TLS 1.2.)
pub(super) fn tuning(cx: &mut Ctx<'_>, o: NanBox) -> Result<Tuning, NanBox> {
    use purecrypto::tls::ProtocolVersion as V;
    let mut t = Tuning::default();
    let version = |cx: &mut Ctx<'_>, k: &str| -> Result<Option<V>, NanBox> {
        let v = opt(cx, o, k);
        if v.is_undefined() || v.is_null() {
            return Ok(None);
        }
        Ok(Some(if cx.to_string(v)? == "TLSv1.3" {
            V::TLSv1_3
        } else {
            V::TLSv1_2
        }))
    };
    t.min = version(cx, "minVersion")?;
    t.max = version(cx, "maxVersion")?;
    let curve = opt(cx, o, "ecdhCurve");
    if !curve.is_undefined() && !curve.is_null() {
        let curve = cx.to_string(curve)?;
        if curve != "auto" {
            let mut groups = Vec::new();
            for n in curve.split(':') {
                let Some(g) = group_by_name(n.trim()) else {
                    return Err(js_error(
                        cx,
                        "Failed to set ECDH curve",
                        "ERR_CRYPTO_OPERATION_FAILED",
                    ));
                };
                groups.push(g);
            }
            t.groups = Some(groups);
        }
    }
    let honor = opt(cx, o, "honorCipherOrder");
    t.honor_order = cx.to_boolean(honor);
    let ciphers = opt(cx, o, "ciphers");
    if !ciphers.is_undefined() && !ciphers.is_null() {
        let list = cx.to_string(ciphers)?;
        t.suites = suites(&list).map_err(|()| {
            let e = js_error(
                cx,
                "error:0A0000B9:SSL routines::no cipher match",
                "ERR_SSL_NO_CIPHER_MATCH",
            );
            let l = cx.string("SSL routines");
            cx.set(e, "library", l);
            let r = cx.string("no cipher match");
            cx.set(e, "reason", r);
            e
        })?;
    }
    Ok(t)
}

/// OpenSSL cipher-list keywords (`HIGH`, `ECDHE+AESGCM`, …): a list using
/// them is taken as the default set rather than interpreted.
const KEYWORDS: [&str; 24] = [
    "ALL",
    "DEFAULT",
    "HIGH",
    "MEDIUM",
    "SECLEVEL",
    "ECDHE",
    "EECDH",
    "ECDH",
    "kECDHE",
    "kEECDH",
    "AES",
    "AESGCM",
    "AES128",
    "AES256",
    "CHACHA20",
    "ECDSA",
    "aECDSA",
    "RSA",
    "aRSA",
    "SHA256",
    "SHA384",
    "TLSv1.2",
    "SUITEB128",
    "SUITEB192",
];

/// The suites an OpenSSL cipher list names. Named TLS 1.2 suites restrict
/// TLS 1.2; named TLS 1.3 suites restrict TLS 1.3, else its defaults stay
/// (OpenSSL configures them apart). A list using keywords leaves the
/// default set (`None`); unknown names are skipped, and a list naming
/// nothing at all fails.
fn suites(list: &str) -> Result<Option<Vec<u16>>, ()> {
    let mut tls12 = Vec::new();
    let mut tls13 = Vec::new();
    let mut loose = false;
    for tok in list.split([':', ',', ' ']).map(str::trim) {
        if tok.is_empty() || tok.starts_with(['!', '-', '+', '@']) {
            continue;
        }
        match SUITES.iter().find(|s| s.1.eq_ignore_ascii_case(tok)) {
            Some(&(id, _)) if id < 0x1400 => tls13.push(id),
            Some(&(id, _)) => tls12.push(id),
            None => {
                let word = |w: &str| KEYWORDS.iter().any(|k| w.split('=').next() == Some(*k));
                loose |= tok.split('+').all(word);
            }
        }
    }
    if loose {
        return Ok(None);
    }
    if tls12.is_empty() && tls13.is_empty() {
        return Err(());
    }
    if tls13.is_empty() {
        tls13 = SUITES[..3].iter().map(|s| s.0).collect();
    }
    tls13.extend(tls12);
    Ok(Some(tls13))
}

/// The key and certificates of a PKCS#12 file: the certificate the key
/// belongs to leads the chain. Errors as OpenSSL words them (Node gives
/// them no `code`).
fn pfx_identity(der: &[u8], pass: &str) -> Result<Ident, (&'static str, &'static str)> {
    use purecrypto::pkcs12::{Error as P12, Pfx};
    let parsed = Pfx::parse(der, pass).map_err(|e| match e {
        P12::MacMismatch | P12::Decryption => ("mac verify failure", ""),
        P12::UnsupportedAlgorithm => ("unsupported", "ERR_OSSL_EVP_UNSUPPORTED"),
        _ => ("not enough data", ""),
    })?;
    let Some(key_der) = parsed.keys.first() else {
        return Err(("Unable to load private key from PFX data", ""));
    };
    let pem = alloc::format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        super::web::b64_encode(key_der)
    );
    let key = signing_key(&pem).ok_or(("unsupported", "ERR_OSSL_UNSUPPORTED"))?;
    let certs = &parsed.certs;
    let leaf = certs
        .iter()
        .position(|c| {
            purecrypto::tls::Identity::new(alloc::vec![c.clone()], key.clone())
                .check_key_matches_leaf()
                .is_ok()
        })
        .ok_or(("Unable to load certificate from PFX data", ""))?;
    let mut chain = alloc::vec![certs[leaf].clone()];
    let extra: Vec<Vec<u8>> = certs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != leaf)
        .map(|(_, c)| c.clone())
        .collect();
    chain.extend(extra.iter().cloned());
    Ok(Ident { chain, key, extra })
}

// ------------------------------------------------------------- contexts

/// `tlsContext({ key, cert, pfx, passphrase, ca, requestCert,
/// rejectUnauthorized, alpn, ticketKeys })` — a server's secure context:
/// `{ id, ticketKeys }`. Throws on an identity that does not load.
///
/// With `requestCert` the server asks for a client certificate, checked
/// against `ca` (else the embedded roots); `rejectUnauthorized` (default
/// on) refuses a client that sends none. Session tickets are sealed under a
/// key derived from the 48 `ticketKeys` bytes (random unless given).
fn tls_context(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    use purecrypto::hash::{Digest, Sha256};
    use purecrypto::tls::{ClientAuth, Config, RootCertStore};
    let o = arg(args, 0);
    let id = identity(cx, o, true)?.expect("required identity");
    let mut b = Config::builder()
        .tls_only()
        .rng(Arc::new(purecrypto::rng::OsRng));
    b = b.try_identity(id.chain, id.key).map_err(|_| {
        js_error(
            cx,
            "error:05800074:x509 certificate routines::key values mismatch",
            "ERR_OSSL_X509_KEY_VALUES_MISMATCH",
        )
    })?;
    let alpn_v = opt(cx, o, "alpn");
    let alpn = string_list(cx, alpn_v)?;
    if !alpn.is_empty() {
        b = b.alpn(alpn);
    }
    let request = opt(cx, o, "requestCert");
    if cx.to_boolean(request) {
        let reject = opt(cx, o, "rejectUnauthorized");
        let required = reject.is_undefined() || cx.to_boolean(reject);
        let ca_v = opt(cx, o, "ca");
        let mut roots = match ca_list(cx, ca_v)? {
            Some(ders) => {
                let mut r = RootCertStore::new();
                for der in ders {
                    r.add_der(der).map_err(|_| {
                        js_error(cx, "invalid CA certificate", "ERR_TLS_INVALID_CA")
                    })?;
                }
                r
            }
            None => embedded_roots(),
        };
        for der in id.extra {
            let _ = roots.add_der(der);
        }
        b = b.client_auth(ClientAuth::new(roots, required));
    }
    b = tuning(cx, o)?.apply(b);
    let keys_v = opt(cx, o, "ticketKeys");
    let keys = if keys_v.is_undefined() || keys_v.is_null() {
        random_bytes(48)
    } else {
        super::node::read_bytes(cx, keys_v)
    };
    let mut seal = [0u8; 32];
    seal.copy_from_slice(Sha256::digest(&keys).as_ref());
    b = b.ticket_key(seal);
    let id = add_context(b.build());
    let res = cx.new_object();
    cx.set(res, "id", NanBox::number(id as f64));
    let k = make_buffer(cx, keys)?;
    cx.set(res, "ticketKeys", k);
    Ok(res)
}

/// `tlsRootCertificates()` — the embedded CA bundle as PEM strings.
fn tls_root_certificates(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let mut list = Vec::new();
    for ca in cacrt::all() {
        let b64 = super::web::b64_encode(ca.der());
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for line in b64.as_bytes().chunks(64) {
            pem.push_str(core::str::from_utf8(line).unwrap_or_default());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----");
        list.push(cx.string(&pem));
    }
    Ok(cx.new_array(list))
}

// ------------------------------------------------------------- wrapped streams

/// A TLS engine the JavaScript side drives over a stream of its own.
struct Wrap {
    eng: Eng,
    /// A client's name to check the server's certificate against.
    host: Option<String>,
    secured: bool,
    /// The handshake or a record failed; nothing more goes through.
    failed: bool,
}

std::thread_local! {
    static WRAPS: RefCell<HashMap<u64, Wrap>> = RefCell::new(HashMap::new());
}

fn new_wrap(
    conn: purecrypto::tls::Connection,
    host: Option<String>,
    own: Option<Vec<u8>>,
) -> NanBox {
    let id = next_id();
    let server = host.is_none();
    let w = Wrap {
        eng: Eng::new(conn, own, server),
        host,
        secured: false,
        failed: false,
    };
    WRAPS.with(|m| m.borrow_mut().insert(id, w));
    NanBox::number(id as f64)
}

/// `tlsWrapClient(tlsOptions)` — a client engine (the options of
/// `netConnect`); throws on options that do not load.
fn tls_wrap_client(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let Some(t) = client_tls(cx, arg(args, 0))? else {
        return Err(js_error(cx, "TLS options expected", "ERR_INVALID_ARG_TYPE"));
    };
    let fail = |cx: &mut Ctx<'_>, e: &NetError| error_value(cx, e);
    let cfg = client_config(&t).map_err(|e| fail(cx, &e))?;
    let conn = purecrypto::tls::Connection::client(&cfg).map_err(|e| fail(cx, &tls_error(&e)))?;
    Ok(new_wrap(conn, Some(t.servername.clone()), t.own_cert()))
}

/// `tlsWrapServer(contextId)` — a server engine under a secure context.
fn tls_wrap_server(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let cid = id_arg(cx, args)?;
    let Some(cfg) = context(cid) else {
        return Err(js_error(
            cx,
            "unknown secure context",
            "ERR_INVALID_ARG_VALUE",
        ));
    };
    let conn = purecrypto::tls::Connection::server(&cfg).map_err(|e| {
        let e = tls_error(&e);
        error_value(cx, &e)
    })?;
    let own = cfg
        .identity
        .as_ref()
        .and_then(|i| i.cert_chain.first().cloned());
    Ok(new_wrap(conn, None, own))
}

/// What one pump of a wrapped engine produced.
#[derive(Default)]
struct Pumped {
    out: Vec<u8>,
    data: Vec<u8>,
    secure: Option<super::net::SecureInfo>,
    /// A server took a client's hello for a renegotiation.
    handshake_start: bool,
    session: Option<Vec<u8>>,
    end: bool,
    error: Option<NetError>,
}

impl Wrap {
    /// Feeds `input` (wire bytes from the peer) and runs the engine as far
    /// as it goes.
    fn pump(&mut self, input: &[u8]) -> Pumped {
        let mut p = Pumped::default();
        if self.failed {
            return p;
        }
        if let Err(e) = self.run(input, &mut p) {
            self.failed = true;
            // Tell the peer why, except for a refused client certificate
            // (see `net::handshake`).
            if let Ok(out) = self.eng.take_out()
                && !(self.host.is_none() && !self.secured && refused_client_cert(&e))
            {
                p.out.extend(out);
            }
            p.error = Some(match (&self.host, self.secured) {
                (Some(h), false) => cert_error(&e, self.eng.conn.peer_certificates(), h),
                _ => tls_error(&e),
            });
        }
        p
    }

    fn run(&mut self, input: &[u8], p: &mut Pumped) -> Result<(), purecrypto::tls::Error> {
        use purecrypto::tls::HandshakeStatus;
        if !input.is_empty() {
            self.eng.feed(input)?;
        }
        while !self.secured {
            p.out.extend(self.eng.take_out()?);
            match self.eng.conn.handshake()? {
                HandshakeStatus::Complete => {
                    self.secured = true;
                    p.secure = Some(secure_info(&self.eng.conn, self.eng.own.clone()));
                }
                HandshakeStatus::WantWrite => {}
                HandshakeStatus::WantRead => break,
            }
        }
        if self.secured {
            let r = self.eng.reneg();
            p.handshake_start |= r.started;
            if r.secure.is_some() {
                p.secure = r.secure;
            }
            match self.eng.take_plain() {
                Ok(d) => p.data = d,
                Err(e) if !self.eng.conn.received_close_notify() => return Err(e),
                Err(_) => {}
            }
            if let Some(s) = self.eng.conn.take_session() {
                p.session = Some(store_session(s));
            }
            p.end = self.eng.conn.received_close_notify();
        }
        p.out.extend(self.eng.take_out()?);
        Ok(())
    }
}

fn wrap_op<T>(id: u64, f: impl FnOnce(&mut Wrap) -> T) -> Option<T> {
    WRAPS.with(|m| m.borrow_mut().get_mut(&id).map(f))
}

/// `tlsWrapPump(id, bytes?)` — feeds the peer's bytes; returns `{ out,
/// data, secure, handshakeStart, session, end, error }` (each only when
/// there is one): bytes to write to the stream, decrypted application data,
/// the session details once a handshake (or a renegotiation) is done, a
/// renegotiation a client started, a new session token, the peer's
/// `close_notify`, a failure.
fn tls_wrap_pump(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let v = arg(args, 1);
    let input = if v.is_undefined() || v.is_null() {
        Vec::new()
    } else {
        super::node::read_bytes(cx, v)
    };
    let Some(p) = wrap_op(id, |w| w.pump(&input)) else {
        return Ok(NanBox::null());
    };
    let o = cx.new_object();
    if !p.out.is_empty() {
        let v = make_buffer(cx, p.out)?;
        cx.set(o, "out", v);
    }
    if !p.data.is_empty() {
        let v = make_buffer(cx, p.data)?;
        cx.set(o, "data", v);
    }
    if let Some(info) = p.secure {
        let v = secure_value(cx, info)?;
        cx.set(o, "secure", v);
    }
    if p.handshake_start {
        cx.set(o, "handshakeStart", NanBox::boolean(true));
    }
    if let Some(t) = p.session {
        let v = make_buffer(cx, t)?;
        cx.set(o, "session", v);
    }
    if p.end {
        cx.set(o, "end", NanBox::boolean(true));
    }
    if let Some(e) = p.error {
        let v = error_value(cx, &e);
        cx.set(o, "error", v);
    }
    Ok(o)
}

/// `tlsWrapSend(id, bytes)` — encrypts application data; returns the
/// records to write (throws once the session failed).
fn tls_wrap_send(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let v = arg(args, 1);
    let data = if cx.type_of(v) == "string" {
        cx.to_string(v)?.into_bytes()
    } else {
        super::node::read_bytes(cx, v)
    };
    let r = wrap_op(id, |w| -> Result<Vec<u8>, purecrypto::tls::Error> {
        w.eng.conn.send(&data)?;
        w.eng.take_out()
    });
    match r {
        Some(Ok(out)) => make_buffer(cx, out),
        Some(Err(e)) => {
            let e = tls_error(&e);
            Err(error_value(cx, &e))
        }
        None => Err(js_error(cx, "This socket is closed", "ERR_SOCKET_CLOSED")),
    }
}

/// `tlsWrapClose(id)` — the `close_notify` to write (empty when the
/// session cannot send one).
fn tls_wrap_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let out = wrap_op(id, |w| {
        if w.failed || !w.secured {
            return Vec::new();
        }
        let _ = w.eng.conn.close();
        w.eng.take_out().unwrap_or_default()
    })
    .unwrap_or_default();
    make_buffer(cx, out)
}

/// `tlsExport(socketId, wrapId, length, label, context?)` — RFC 5705 / 8446
/// keying material of a TLS socket (`socketId`) or a wrapped stream
/// (`wrapId`, when not `null`); throws before the handshake completed.
fn tls_export(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let len = cx.to_number(arg(args, 2))?;
    let len = if len.is_finite() && len >= 0.0 {
        len as usize
    } else {
        0
    };
    let label = cx.to_string(arg(args, 3))?;
    let c = arg(args, 4);
    let context = if c.is_undefined() || c.is_null() {
        Vec::new()
    } else {
        super::node::read_bytes(cx, c)
    };
    let mut out = alloc::vec![0u8; len];
    let mut run = |e: &mut Eng| e.conn.tls_exporter(label.as_bytes(), &context, &mut out);
    let w = arg(args, 1);
    let r = if w.is_undefined() || w.is_null() {
        let id = cx.to_number(arg(args, 0))? as u64;
        super::net::with_sock_tls(id, run)
    } else {
        let id = cx.to_number(w)? as u64;
        wrap_op(id, |w| {
            if w.secured && !w.failed {
                Some(run(&mut w.eng))
            } else {
                None
            }
        })
        .flatten()
    };
    match r {
        Some(Ok(())) => make_buffer(cx, out),
        _ => Err(js_error(
            cx,
            "TLS socket connection must be securely established",
            "ERR_TLS_INVALID_STATE",
        )),
    }
}

/// `tlsRenegotiate(socketId, wrapId)` — starts a TLS 1.2 renegotiation on a
/// TLS socket (`socketId`) or a wrapped stream (`wrapId`, when not `null`):
/// a client sends a new hello, a server a `HelloRequest`. Returns the
/// records to write to a wrapped stream (`undefined` for a socket, whose
/// writer sends them); throws OpenSSL's `no renegotiation` when the session
/// cannot renegotiate (not established, TLS 1.3, closing). Asking again
/// while one is under way changes nothing.
fn tls_renegotiate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let start = |e: &mut Eng| -> Result<(), purecrypto::tls::Error> {
        if !e.conn.is_renegotiating() {
            e.conn.renegotiate()?;
        }
        Ok(())
    };
    let w = arg(args, 1);
    let r = if w.is_undefined() || w.is_null() {
        let id = cx.to_number(arg(args, 0))? as u64;
        // (The socket's writer sends the records.)
        let r = super::net::with_sock_tls(id, start);
        if matches!(r, Some(Ok(()))) {
            super::net::flush_sock(id);
        }
        r.map(|r| r.map(|()| None))
    } else {
        let id = cx.to_number(w)? as u64;
        wrap_op(id, |w| {
            if w.secured && !w.failed {
                Some(start(&mut w.eng).and_then(|()| w.eng.take_out().map(Some)))
            } else {
                None
            }
        })
        .flatten()
    };
    match r {
        Some(Ok(None)) => Ok(NanBox::undefined()),
        Some(Ok(Some(out))) => make_buffer(cx, out),
        _ => {
            let e = js_error(
                cx,
                "error:0A000153:SSL routines::no renegotiation",
                "ERR_SSL_NO_RENEGOTIATION",
            );
            let l = cx.string("SSL routines");
            cx.set(e, "library", l);
            let r = cx.string("no renegotiation");
            cx.set(e, "reason", r);
            Err(e)
        }
    }
}

/// `tlsWrapFree(id)` — drops the engine.
fn tls_wrap_free(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    WRAPS.with(|m| m.borrow_mut().remove(&id));
    Ok(NanBox::undefined())
}

/// Adds the TLS primitives to the host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: NanBox) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 11] = [
        ("tlsExport", 5, tls_export),
        ("tlsRenegotiate", 2, tls_renegotiate),
        ("tlsCheckTuning", 1, |cx, args| {
            tuning(cx, arg(args, 0)).map(|_| NanBox::undefined())
        }),
        ("tlsContext", 1, tls_context),
        ("tlsRootCertificates", 0, tls_root_certificates),
        ("tlsWrapClient", 1, tls_wrap_client),
        ("tlsWrapServer", 1, tls_wrap_server),
        ("tlsWrapPump", 2, tls_wrap_pump),
        ("tlsWrapSend", 2, tls_wrap_send),
        ("tlsWrapClose", 1, tls_wrap_close),
        ("tlsWrapFree", 1, tls_wrap_free),
    ];
    for (name, len, f) in prims {
        let v = cx.register_fn(name, len, move |cx, _t, args| f(cx, args));
        cx.set(h, name, v);
    }
}
