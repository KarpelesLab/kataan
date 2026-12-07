//! The I/O-facing `node:` core modules (ROADMAP §4.5): `events`,
//! `string_decoder`, `stream` (+ `stream/promises`), `fs` (+ `fs/promises`),
//! `assert` (+ `assert/strict`), `child_process`, `worker_threads`, `wasi`, `test` (the `node:test`
//! runner API, ROADMAP §4.6), and the EventEmitter /
//! stdio / `exit` side of `process`.
//!
//! Each module is an original JavaScript implementation (`src/host/js/*.js`)
//! run once at startup over the leaf host primitives of [`super::fs`]. They
//! register themselves in a registry object that the CommonJS loader
//! ([`super::cjs`]) exposes as `node:` builtins to both `require` and
//! `import`.
//!
//! The networking modules (`net`, `tls`, `http`, `https`, `http2`, `dns`) and
//! `readline` are **lazy** ([`LAZY`]): the registry holds a getter for each
//! that evaluates the module (and, for the networking ones, registers the
//! native primitives of `super::net`) on first use, so they cost a
//! program that never touches them nothing.
//!
//! **No sandbox**: `fs` and `child_process` are unrestricted, as in Node
//! without `--permission` (the CLI has no permission model yet).

use crate::nanbox::NanBox;
use crate::nbexec::Interp;

/// The module sources, in dependency order (each may use the ones before).
const LIBS: [(&str, &str); 10] = [
    ("events", include_str!("js/events.js")),
    ("string_decoder", include_str!("js/string_decoder.js")),
    ("stream", include_str!("js/stream.js")),
    ("process", include_str!("js/process.js")),
    ("fs", include_str!("js/fs.js")),
    ("assert", include_str!("js/assert.js")),
    ("child_process", include_str!("js/child_process.js")),
    ("test", include_str!("js/test.js")),
    ("worker_threads", include_str!("js/worker_threads.js")),
    // A no-op without the `wasi` feature (no native primitives).
    ("wasi", include_str!("js/wasi.js")),
];

/// A module evaluated on first use: its name, its source (a function of
/// `(lib, host)` returning its exports), the export names an ES module
/// `import` of it sees, and whether it needs the networking primitives.
pub type LazyLib = (&'static str, &'static str, &'static [&'static str], bool);

/// The lazy modules (see the module docs). A test checks each export list
/// against what the module returns.
pub const LAZY: [LazyLib; 10] = [
    (
        "crypto",
        include_str!("js/crypto.js"),
        &[
            "Certificate",
            "Cipher",
            "Cipheriv",
            "Decipher",
            "Decipheriv",
            "DiffieHellman",
            "DiffieHellmanGroup",
            "ECDH",
            "Hash",
            "Hmac",
            "KeyObject",
            "Sign",
            "Verify",
            "X509Certificate",
            "checkPrime",
            "checkPrimeSync",
            "constants",
            "createCipheriv",
            "createDecipheriv",
            "createDiffieHellman",
            "createDiffieHellmanGroup",
            "createECDH",
            "createHash",
            "createHmac",
            "createPrivateKey",
            "createPublicKey",
            "createSecretKey",
            "createSign",
            "createVerify",
            "diffieHellman",
            "generateKey",
            "generateKeyPair",
            "generateKeyPairSync",
            "generateKeySync",
            "generatePrime",
            "generatePrimeSync",
            "getCipherInfo",
            "getCiphers",
            "getCurves",
            "getDiffieHellman",
            "getFips",
            "getHashes",
            "getRandomValues",
            "hash",
            "hkdf",
            "hkdfSync",
            "pbkdf2",
            "pbkdf2Sync",
            "privateDecrypt",
            "privateEncrypt",
            "publicDecrypt",
            "publicEncrypt",
            "randomBytes",
            "randomFill",
            "randomFillSync",
            "randomInt",
            "randomUUID",
            "scrypt",
            "scryptSync",
            "secureHeapUsed",
            "setEngine",
            "setFips",
            "sign",
            "subtle",
            "timingSafeEqual",
            "verify",
            "webcrypto",
        ],
        false,
    ),
    (
        "net",
        include_str!("js/net.js"),
        &[
            "BlockList",
            "Server",
            "Socket",
            "SocketAddress",
            "Stream",
            "connect",
            "createConnection",
            "createServer",
            "getDefaultAutoSelectFamily",
            "getDefaultAutoSelectFamilyAttemptTimeout",
            "isIP",
            "isIPv4",
            "isIPv6",
            "setDefaultAutoSelectFamily",
            "setDefaultAutoSelectFamilyAttemptTimeout",
        ],
        true,
    ),
    (
        "tls",
        include_str!("js/tls.js"),
        &[
            "CLIENT_RENEG_LIMIT",
            "CLIENT_RENEG_WINDOW",
            "DEFAULT_CIPHERS",
            "DEFAULT_ECDH_CURVE",
            "DEFAULT_MAX_VERSION",
            "DEFAULT_MIN_VERSION",
            "SecureContext",
            "Server",
            "TLSSocket",
            "checkServerIdentity",
            "connect",
            "createSecureContext",
            "createServer",
            "getCiphers",
            "rootCertificates",
        ],
        true,
    ),
    (
        "http",
        include_str!("js/http.js"),
        &[
            "Agent",
            "ClientRequest",
            "IncomingMessage",
            "METHODS",
            "OutgoingMessage",
            "STATUS_CODES",
            "Server",
            "ServerResponse",
            "createServer",
            "get",
            "globalAgent",
            "maxHeaderSize",
            "request",
            "setMaxIdleHTTPParsers",
            "validateHeaderName",
            "validateHeaderValue",
        ],
        true,
    ),
    (
        "https",
        include_str!("js/https.js"),
        &[
            "Agent",
            "Server",
            "createServer",
            "get",
            "globalAgent",
            "request",
        ],
        true,
    ),
    (
        "http2",
        include_str!("js/http2.js"),
        &[
            "Http2ServerRequest",
            "Http2ServerResponse",
            "connect",
            "constants",
            "createSecureServer",
            "createServer",
            "getDefaultSettings",
            "getPackedSettings",
            "getUnpackedSettings",
            "performServerHandshake",
            "sensitiveHeaders",
        ],
        true,
    ),
    (
        "dns",
        include_str!("js/dns.js"),
        &[
            "ADDRCONFIG",
            "ADDRGETNETWORKPARAMS",
            "ALL",
            "BADFAMILY",
            "BADFLAGS",
            "BADHINTS",
            "BADNAME",
            "BADQUERY",
            "BADRESP",
            "BADSTR",
            "CANCELLED",
            "CONNREFUSED",
            "DESTRUCTION",
            "EOF",
            "FILE",
            "FORMERR",
            "LOADIPHLPAPI",
            "NODATA",
            "NOMEM",
            "NONAME",
            "NOTFOUND",
            "NOTIMP",
            "NOTINITIALIZED",
            "REFUSED",
            "Resolver",
            "SERVFAIL",
            "TIMEOUT",
            "V4MAPPED",
            "getDefaultResultOrder",
            "getServers",
            "lookup",
            "lookupService",
            "promises",
            "resolve",
            "resolve4",
            "resolve6",
            "resolveAny",
            "resolveCaa",
            "resolveCname",
            "resolveMx",
            "resolveNaptr",
            "resolveNs",
            "resolvePtr",
            "resolveSoa",
            "resolveSrv",
            "resolveTxt",
            "reverse",
            "setDefaultResultOrder",
            "setServers",
        ],
        true,
    ),
    (
        "dns/promises",
        "(function (lib) { return lib.dns.promises; })",
        &[
            "ADDRGETNETWORKPARAMS",
            "BADFAMILY",
            "BADFLAGS",
            "BADHINTS",
            "BADNAME",
            "BADQUERY",
            "BADRESP",
            "BADSTR",
            "CANCELLED",
            "CONNREFUSED",
            "DESTRUCTION",
            "EOF",
            "FILE",
            "FORMERR",
            "LOADIPHLPAPI",
            "NODATA",
            "NOMEM",
            "NONAME",
            "NOTFOUND",
            "NOTIMP",
            "NOTINITIALIZED",
            "REFUSED",
            "Resolver",
            "SERVFAIL",
            "TIMEOUT",
            "getDefaultResultOrder",
            "getServers",
            "lookup",
            "lookupService",
            "resolve",
            "resolve4",
            "resolve6",
            "resolveAny",
            "resolveCaa",
            "resolveCname",
            "resolveMx",
            "resolveNaptr",
            "resolveNs",
            "resolvePtr",
            "resolveSoa",
            "resolveSrv",
            "resolveTxt",
            "reverse",
            "setDefaultResultOrder",
            "setServers",
        ],
        true,
    ),
    (
        "readline",
        include_str!("js/readline.js"),
        &[
            "Interface",
            "clearLine",
            "clearScreenDown",
            "createInterface",
            "cursorTo",
            "emitKeypressEvents",
            "moveCursor",
            "promises",
        ],
        false,
    ),
    (
        "readline/promises",
        "(function (lib) { return lib.readline.promises; })",
        &["Interface", "Readline", "createInterface"],
        false,
    ),
];

/// Defines the getters of the [`LAZY`] modules on the registry `lib`.
fn define_lazy(interp: &mut Interp, lib: crate::heap::Handle, host: NanBox) {
    let lib_slot = interp.persist(NanBox::handle(lib.to_raw()));
    let host_slot = interp.persist(host);
    for (i, &(name, ..)) in LAZY.iter().enumerate() {
        let get = interp.register_fn(name, 0, move |cx, _this, _args| {
            load_lazy(cx, i, lib_slot, host_slot)
        });
        interp
            .realm_mut()
            .define_fresh_accessor(lib, name, (get, NanBox::undefined()), false);
    }
}

/// Evaluates lazy module `i` and replaces its getter with its exports.
fn load_lazy(
    cx: &mut crate::nbexec::Ctx<'_>,
    i: usize,
    lib_slot: u32,
    host_slot: u32,
) -> Result<NanBox, NanBox> {
    let (name, src, _, net) = LAZY[i];
    let lib = cx.persistent(lib_slot);
    let host = cx.persistent(host_slot);
    #[cfg(feature = "net")]
    if net
        && !cx.has_own(host, "netConnect")
        && let Some(h) = host.as_handle()
    {
        super::net::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:crypto`'s native primitives (`super::crypto`), on its first load.
    #[cfg(feature = "crypto")]
    if name == "crypto"
        && !cx.has_own(host, "crypto")
        && let Some(h) = host.as_handle()
    {
        super::crypto::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:http2`'s native half (`super::http2`), on its first load.
    #[cfg(feature = "net")]
    if name == "http2"
        && !cx.has_own(host, "http2")
        && let Some(h) = host.as_handle()
    {
        super::http2::install(cx, crate::heap::Handle::from_raw(h));
    }
    #[cfg(not(feature = "net"))]
    if net {
        let e = cx.error(&alloc::format!(
            "node:{name} is not available: kataan was built without the `net` feature"
        ));
        let c = cx.string("ERR_UNKNOWN_BUILTIN_MODULE");
        cx.set(e, "code", c);
        return Err(e);
    }
    let factory = match super::cjs::run_source(cx.interp_mut(), src) {
        Ok(f) => f,
        Err(crate::nbexec::ExecError::Throw(v)) => return Err(v),
        Err(_) => return Err(cx.error(&alloc::format!("node:{name} failed to load"))),
    };
    let exports = cx.call(factory, NanBox::undefined(), &[lib, host])?;
    cx.delete(lib, name);
    cx.set(lib, name, exports);
    Ok(exports)
}

/// Runs the module sources on `interp` and returns the registry object
/// (`{ events, stream, fs, … }`, keyed by builtin name).
///
/// # Panics
/// If a bundled module fails to run, which is a bug in this crate.
pub fn install(interp: &mut Interp) -> NanBox {
    let lib = interp.realm_mut().new_object();
    let lib = NanBox::handle(lib.to_raw());
    let host = super::fs::primitives(interp);
    if let Some(h) = host.as_handle() {
        super::worker::install(interp, crate::heap::Handle::from_raw(h));
        #[cfg(feature = "wasi")]
        super::wasi::install(interp, crate::heap::Handle::from_raw(h));
    }
    let g = interp.global_object().expect("global object");
    interp.realm_mut().set_property(g, "__kataan_lib", lib);
    interp
        .realm_mut()
        .set_property(g, "__kataan_lib_host", host);
    for (name, src) in LIBS {
        let script =
            alloc::format!("({src})(globalThis.__kataan_lib, globalThis.__kataan_lib_host);");
        if let Err(e) = super::cjs::run_source(interp, &script) {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            panic!(
                "the bundled node:{name} module failed: {}: {}",
                t.name, t.message
            );
        }
    }
    interp.realm_mut().delete_property(g, "__kataan_lib");
    interp.realm_mut().delete_property(g, "__kataan_lib_host");
    if let Some(l) = lib.as_handle() {
        define_lazy(interp, crate::heap::Handle::from_raw(l), host);
    }
    lib
}
