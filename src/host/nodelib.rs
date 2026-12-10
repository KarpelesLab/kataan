//! The I/O-facing `node:` core modules (ROADMAP §4.5): `events`,
//! `string_decoder`, `stream` (+ `stream/promises`), `fs` (+ `fs/promises`),
//! `assert` (+ `assert/strict`), `child_process`, `worker_threads`, `wasi`, `test` (the `node:test`
//! runner API, ROADMAP §4.6), and the EventEmitter /
//! stdio / `exit` side of `process`.
//!
//! Each module is an original JavaScript implementation (`src/host/js/*.js`)
//! over the leaf host primitives of [`super::fs`]. They register themselves
//! in a registry object that the CommonJS loader ([`super::cjs`]) exposes as
//! `node:` builtins to both `require` and `import`.
//!
//! Only `events` and `process` (`LIBS`) run at startup. Every other module is **lazy** (`LAZY`): the registry holds a
//! getter for each that evaluates the module (and, for the networking ones,
//! registers the native primitives of `super::net`) on first use, so they
//! cost a program that never touches them nothing — compiling them was most
//! of a CommonJS hello world's startup.
//!
//! **No sandbox**: `fs` and `child_process` are unrestricted, as in Node
//! without `--permission` (the CLI has no permission model yet).

use crate::nanbox::NanBox;
use crate::nbexec::Interp;

/// The module sources evaluated at install, in dependency order (each may use
/// the ones before): `process`'s Node half (an EventEmitter).
const LIBS: [(&str, &str); 2] = [
    ("events", include_str!("js/events.js")),
    ("process", include_str!("js/process.js")),
];

/// The modules that, like [`LIBS`], register themselves on the registry
/// (`lib.<name> = …`, and the subpaths listed) instead of returning their
/// exports, but load on first use like the [`LAZY`] ones (they are listed
/// there too). Their load has no effect beyond the registry and
/// `util.isDeepStrictEqual` (see [`DEEP_EQUAL_FORWARDER`]), except for two
/// that run at install when theirs is due: `worker_threads` on a worker's
/// thread (it wires `parentPort` and the worker's `process.exit` / `env`) and
/// `child_process` in a child started with an IPC channel (`process.send`).
const REGISTERING: [(&str, &str, &[&str]); 8] = [
    ("string_decoder", STRING_DECODER_JS, &[]),
    ("stream", STREAM_JS, &["stream/promises"]),
    ("fs", FS_JS, &["fs/promises"]),
    ("assert", ASSERT_JS, &["assert/strict"]),
    ("child_process", CHILD_PROCESS_JS, &[]),
    ("test", TEST_JS, &[]),
    ("worker_threads", WORKER_THREADS_JS, &[]),
    // A no-op without the `wasi` feature (no native primitives).
    ("wasi", WASI_JS, &[]),
];

const STRING_DECODER_JS: &str = include_str!("js/string_decoder.js");
const STREAM_JS: &str = include_str!("js/stream.js");
const FS_JS: &str = include_str!("js/fs.js");
const ASSERT_JS: &str = include_str!("js/assert.js");
const CHILD_PROCESS_JS: &str = include_str!("js/child_process.js");
const TEST_JS: &str = include_str!("js/test.js");
const WORKER_THREADS_JS: &str = include_str!("js/worker_threads.js");
const WASI_JS: &str = include_str!("js/wasi.js");

/// Whether the [`LAZY`] module `name` exists in this build (`node:wasi`
/// needs the `wasi` feature).
#[must_use]
pub fn lazy_built(name: &str) -> bool {
    name != "wasi" || cfg!(feature = "wasi")
}

/// Whether the [`REGISTERING`] module `name` must run at install: its load
/// has an effect this process needs before anything asks for it.
fn due_at_install(name: &str) -> bool {
    match name {
        "worker_threads" => super::worker::on_worker_thread(),
        "child_process" => std::env::var_os(super::IPC_ENV).is_some(),
        _ => false,
    }
}

/// A module evaluated on first use: its name, its source (a function of
/// `(lib, host)` returning its exports), the export names an ES module
/// `import` of it sees, and whether it needs the networking primitives.
pub type LazyLib = (&'static str, &'static str, &'static [&'static str], bool);

/// The lazy modules (see the module docs). A test checks each export list
/// against what the module returns.
pub const LAZY: [LazyLib; 45] = [
    (
        "string_decoder",
        STRING_DECODER_JS,
        &["StringDecoder"],
        false,
    ),
    (
        "stream",
        STREAM_JS,
        &[
            "Duplex",
            "PassThrough",
            "Readable",
            "Stream",
            "Transform",
            "Writable",
            "addAbortSignal",
            "compose",
            "destroy",
            "duplexPair",
            "finished",
            "getDefaultHighWaterMark",
            "isDestroyed",
            "isDisturbed",
            "isErrored",
            "isReadable",
            "isWritable",
            "pipeline",
            "promises",
            "setDefaultHighWaterMark",
        ],
        false,
    ),
    (
        "stream/promises",
        "(function (lib) { return lib.stream, lib[\"stream/promises\"]; })",
        &["finished", "pipeline"],
        false,
    ),
    (
        "fs",
        FS_JS,
        &[
            "Dir",
            "Dirent",
            "F_OK",
            "FileReadStream",
            "FileWriteStream",
            "R_OK",
            "ReadStream",
            "Stats",
            "W_OK",
            "WriteStream",
            "X_OK",
            "access",
            "accessSync",
            "appendFile",
            "appendFileSync",
            "chmod",
            "chmodSync",
            "chown",
            "chownSync",
            "close",
            "closeSync",
            "constants",
            "copyFile",
            "copyFileSync",
            "cp",
            "cpSync",
            "createReadStream",
            "createWriteStream",
            "exists",
            "existsSync",
            "fchmod",
            "fchmodSync",
            "fchown",
            "fchownSync",
            "fdatasync",
            "fdatasyncSync",
            "fstat",
            "fstatSync",
            "fsync",
            "fsyncSync",
            "ftruncate",
            "ftruncateSync",
            "futimes",
            "futimesSync",
            "glob",
            "globSync",
            "lchown",
            "lchownSync",
            "link",
            "linkSync",
            "lstat",
            "lstatSync",
            "lutimes",
            "lutimesSync",
            "mkdir",
            "mkdirSync",
            "mkdtemp",
            "mkdtempSync",
            "open",
            "openAsBlob",
            "openSync",
            "opendir",
            "opendirSync",
            "promises",
            "read",
            "readFile",
            "readFileSync",
            "readSync",
            "readdir",
            "readdirSync",
            "readlink",
            "readlinkSync",
            "readv",
            "readvSync",
            "realpath",
            "realpathSync",
            "rename",
            "renameSync",
            "rm",
            "rmSync",
            "rmdir",
            "rmdirSync",
            "stat",
            "statSync",
            "statfs",
            "statfsSync",
            "symlink",
            "symlinkSync",
            "truncate",
            "truncateSync",
            "unlink",
            "unlinkSync",
            "unwatchFile",
            "utimes",
            "utimesSync",
            "watch",
            "watchFile",
            "write",
            "writeFile",
            "writeFileSync",
            "writeSync",
            "writev",
            "writevSync",
        ],
        false,
    ),
    (
        "fs/promises",
        "(function (lib) { return lib.fs, lib[\"fs/promises\"]; })",
        &[
            "access",
            "appendFile",
            "chmod",
            "chown",
            "constants",
            "copyFile",
            "cp",
            "glob",
            "lchown",
            "link",
            "lstat",
            "lutimes",
            "mkdir",
            "mkdtemp",
            "open",
            "opendir",
            "readFile",
            "readdir",
            "readlink",
            "realpath",
            "rename",
            "rm",
            "rmdir",
            "stat",
            "statfs",
            "symlink",
            "truncate",
            "unlink",
            "utimes",
            "watch",
            "writeFile",
        ],
        false,
    ),
    ("assert", ASSERT_JS, ASSERT_EXPORTS, false),
    (
        "assert/strict",
        "(function (lib) { return lib.assert, lib[\"assert/strict\"]; })",
        ASSERT_EXPORTS,
        false,
    ),
    (
        "child_process",
        CHILD_PROCESS_JS,
        &[
            "ChildProcess",
            "exec",
            "execFile",
            "execFileSync",
            "execSync",
            "fork",
            "spawn",
            "spawnSync",
        ],
        false,
    ),
    (
        "test",
        TEST_JS,
        &[
            "after",
            "afterEach",
            "before",
            "beforeEach",
            "describe",
            "it",
            "mock",
            "only",
            "run",
            "skip",
            "snapshot",
            "suite",
            "test",
            "todo",
        ],
        false,
    ),
    (
        "test/reporters",
        include_str!("js/test_reporters.js"),
        &["dot", "junit", "lcov", "spec", "tap"],
        false,
    ),
    (
        "sea",
        include_str!("js/sea.js"),
        &["getAsset", "getAssetAsBlob", "getRawAsset", "isSea"],
        false,
    ),
    (
        "worker_threads",
        WORKER_THREADS_JS,
        &[
            "BroadcastChannel",
            "MessageChannel",
            "MessagePort",
            "SHARE_ENV",
            "Worker",
            "getEnvironmentData",
            "isMainThread",
            "isMarkedAsUntransferable",
            "markAsUncloneable",
            "markAsUntransferable",
            "moveMessagePortToContext",
            "parentPort",
            "postMessageToThread",
            "receiveMessageOnPort",
            "resourceLimits",
            "setEnvironmentData",
            "threadId",
            "workerData",
        ],
        false,
    ),
    ("wasi", WASI_JS, &["WASI"], false),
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
            "convertALPNProtocols",
            "createSecureContext",
            "createSecurePair",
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
            "CloseEvent",
            "IncomingMessage",
            "METHODS",
            "MessageEvent",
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
            "WebSocket",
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
    (
        "dgram",
        include_str!("js/dgram.js"),
        &["Socket", "_createSocketHandle", "createSocket"],
        true,
    ),
    (
        "domain",
        include_str!("js/domain.js"),
        &["Domain", "_stack", "active", "create", "createDomain"],
        false,
    ),
    (
        "cluster",
        include_str!("js/cluster.js"),
        &[
            "SCHED_NONE",
            "SCHED_RR",
            "Worker",
            "_events",
            "_eventsCount",
            "_maxListeners",
            "disconnect",
            "fork",
            "isMaster",
            "isPrimary",
            "isWorker",
            "schedulingPolicy",
            "settings",
            "setupMaster",
            "setupPrimary",
            "workers",
        ],
        true,
    ),
    (
        "repl",
        include_str!("js/repl.js"),
        &[
            "REPLServer",
            "REPL_MODE_SLOPPY",
            "REPL_MODE_STRICT",
            "Recoverable",
            "builtinModules",
            "start",
            "writer",
        ],
        false,
    ),
    ("inspector", INSPECTOR_JS, INSPECTOR_EXPORTS, false),
    (
        "inspector/promises",
        "(function (lib) { return lib.inspector.promises; })",
        INSPECTOR_EXPORTS,
        false,
    ),
    ("zlib", include_str!("js/zlib.js"), ZLIB_EXPORTS, false),
    (
        "vm",
        include_str!("js/vm.js"),
        &[
            "Script",
            "compileFunction",
            "constants",
            "createContext",
            "createScript",
            "isContext",
            "measureMemory",
            "runInContext",
            "runInNewContext",
            "runInThisContext",
        ],
        false,
    ),
    (
        "async_hooks",
        include_str!("js/async_hooks.js"),
        &[
            "AsyncLocalStorage",
            "AsyncResource",
            "asyncWrapProviders",
            "createHook",
            "executionAsyncId",
            "executionAsyncResource",
            "triggerAsyncId",
        ],
        false,
    ),
    (
        "diagnostics_channel",
        include_str!("js/diagnostics_channel.js"),
        &[
            "Channel",
            "channel",
            "hasSubscribers",
            "subscribe",
            "tracingChannel",
            "unsubscribe",
        ],
        false,
    ),
    (
        "perf_hooks",
        include_str!("js/perf_hooks.js"),
        &[
            "Performance",
            "PerformanceEntry",
            "PerformanceMark",
            "PerformanceMeasure",
            "PerformanceObserver",
            "PerformanceObserverEntryList",
            "PerformanceResourceTiming",
            "constants",
            "createHistogram",
            "monitorEventLoopDelay",
            "performance",
        ],
        false,
    ),
    (
        "trace_events",
        include_str!("js/trace_events.js"),
        &["createTracing", "getEnabledCategories"],
        false,
    ),
    (
        "console",
        include_str!("js/console.js"),
        CONSOLE_EXPORTS,
        false,
    ),
    (
        "constants",
        include_str!("js/constants.js"),
        super::osconst::CONSTANTS_EXPORTS,
        false,
    ),
    (
        "punycode",
        include_str!("js/punycode.js"),
        &[
            "decode",
            "encode",
            "toASCII",
            "toUnicode",
            "ucs2",
            "version",
        ],
        false,
    ),
    (
        "stream/consumers",
        include_str!("js/stream_consumers.js"),
        &["arrayBuffer", "blob", "buffer", "json", "text"],
        false,
    ),
    ("stream/web", STREAM_WEB_JS, STREAM_WEB_EXPORTS, false),
    (
        "tty",
        include_str!("js/tty.js"),
        &["ReadStream", "WriteStream", "isatty"],
        false,
    ),
    ("v8", include_str!("js/v8.js"), V8_EXPORTS, false),
    // (Completes the eager native `util`: src/host/node.rs.)
    ("util", include_str!("js/util.js"), UTIL_EXPORTS, false),
    // (Completes the eager native `os`: src/host/node.rs.)
    ("os", include_str!("js/os.js"), OS_EXPORTS, false),
    // (The loader adds `fileURLToPath` / `pathToFileURL`: src/host/cjs.rs.)
    ("url", include_str!("js/url.js"), URL_EXPORTS, false),
];

/// The export names of `node:os`.
const OS_EXPORTS: &[&str] = &[
    "EOL",
    "arch",
    "availableParallelism",
    "constants",
    "cpus",
    "devNull",
    "endianness",
    "freemem",
    "getPriority",
    "homedir",
    "hostname",
    "loadavg",
    "machine",
    "networkInterfaces",
    "platform",
    "release",
    "setPriority",
    "tmpdir",
    "totalmem",
    "type",
    "uptime",
    "userInfo",
    "version",
];

/// The export names of `node:url`.
const URL_EXPORTS: &[&str] = &[
    "URL",
    "URLSearchParams",
    "Url",
    "domainToASCII",
    "domainToUnicode",
    "fileURLToPath",
    "format",
    "parse",
    "pathToFileURL",
    "resolve",
    "resolveObject",
    "urlToHttpOptions",
];

/// The export names of `node:util`.
const UTIL_EXPORTS: &[&str] = &[
    "MIMEParams",
    "MIMEType",
    "TextDecoder",
    "TextEncoder",
    "aborted",
    "callbackify",
    "debug",
    "debuglog",
    "deprecate",
    "format",
    "formatWithOptions",
    "getCallSite",
    "getCallSites",
    "getSystemErrorMap",
    "getSystemErrorMessage",
    "getSystemErrorName",
    "inherits",
    "inspect",
    "isArray",
    "isBoolean",
    "isBuffer",
    "isDate",
    "isDeepStrictEqual",
    "isError",
    "isFunction",
    "isNull",
    "isNullOrUndefined",
    "isNumber",
    "isObject",
    "isPrimitive",
    "isRegExp",
    "isString",
    "isSymbol",
    "isUndefined",
    "log",
    "parseArgs",
    "parseEnv",
    "promisify",
    "stripVTControlCharacters",
    "styleText",
    "toUSVString",
    "transferableAbortController",
    "transferableAbortSignal",
    "types",
];

/// The export names of `node:console` (the global `console`'s keys).
const CONSOLE_EXPORTS: &[&str] = &[
    "Console",
    "assert",
    "clear",
    "count",
    "countReset",
    "debug",
    "dir",
    "dirxml",
    "error",
    "group",
    "groupCollapsed",
    "groupEnd",
    "info",
    "log",
    "table",
    "time",
    "timeEnd",
    "timeLog",
    "trace",
    "warn",
];

/// `node:stream/web`: the web stream globals (src/host/streams.rs).
const STREAM_WEB_EXPORTS: &[&str] = &[
    "ReadableStream",
    "ReadableStreamDefaultReader",
    "ReadableStreamBYOBReader",
    "ReadableStreamBYOBRequest",
    "ReadableByteStreamController",
    "ReadableStreamDefaultController",
    "TransformStream",
    "TransformStreamDefaultController",
    "WritableStream",
    "WritableStreamDefaultWriter",
    "WritableStreamDefaultController",
    "ByteLengthQueuingStrategy",
    "CountQueuingStrategy",
    "TextEncoderStream",
    "TextDecoderStream",
    "CompressionStream",
    "DecompressionStream",
];
const STREAM_WEB_JS: &str = r#"(function () {
var g = globalThis, o = {};
["ReadableStream", "ReadableStreamDefaultReader", "ReadableStreamBYOBReader", "ReadableStreamBYOBRequest",
 "ReadableByteStreamController", "ReadableStreamDefaultController", "TransformStream",
 "TransformStreamDefaultController", "WritableStream", "WritableStreamDefaultWriter",
 "WritableStreamDefaultController", "ByteLengthQueuingStrategy", "CountQueuingStrategy",
 "TextEncoderStream", "TextDecoderStream", "CompressionStream", "DecompressionStream"
].forEach(function (n) { o[n] = g[n]; });
return o;
})"#;

/// The export names of `node:v8`.
const V8_EXPORTS: &[&str] = &[
    "DefaultDeserializer",
    "DefaultSerializer",
    "Deserializer",
    "GCProfiler",
    "Serializer",
    "cachedDataVersionTag",
    "deserialize",
    "getHeapCodeStatistics",
    "getHeapSnapshot",
    "getHeapSpaceStatistics",
    "getHeapStatistics",
    "promiseHooks",
    "queryObjects",
    "serialize",
    "setFlagsFromString",
    "setHeapSnapshotNearHeapLimit",
    "startupSnapshot",
    "stopCoverage",
    "takeCoverage",
    "writeHeapSnapshot",
];

const INSPECTOR_JS: &str = include_str!("js/inspector.js");

/// The export names of `node:inspector` and `node:inspector/promises`.
const INSPECTOR_EXPORTS: &[&str] = &[
    "Network",
    "Session",
    "close",
    "console",
    "open",
    "url",
    "waitForDebugger",
];

/// The export names of `node:zlib`.
const ZLIB_EXPORTS: &[&str] = &[
    "BrotliCompress",
    "BrotliDecompress",
    "Deflate",
    "DeflateRaw",
    "Gunzip",
    "Gzip",
    "Inflate",
    "InflateRaw",
    "Unzip",
    "brotliCompress",
    "brotliCompressSync",
    "brotliDecompress",
    "brotliDecompressSync",
    "codes",
    "constants",
    "crc32",
    "createBrotliCompress",
    "createBrotliDecompress",
    "createDeflate",
    "createDeflateRaw",
    "createGunzip",
    "createGzip",
    "createInflate",
    "createInflateRaw",
    "createUnzip",
    "deflate",
    "deflateRaw",
    "deflateRawSync",
    "deflateSync",
    "gunzip",
    "gunzipSync",
    "gzip",
    "gzipSync",
    "inflate",
    "inflateRaw",
    "inflateRawSync",
    "inflateSync",
    "unzip",
    "unzipSync",
];

/// The export names of `node:assert` and `node:assert/strict`.
const ASSERT_EXPORTS: &[&str] = &[
    "AssertionError",
    "CallTracker",
    "deepEqual",
    "deepStrictEqual",
    "doesNotMatch",
    "doesNotReject",
    "doesNotThrow",
    "equal",
    "fail",
    "ifError",
    "match",
    "notDeepEqual",
    "notDeepStrictEqual",
    "notEqual",
    "notStrictEqual",
    "ok",
    "partialDeepStrictEqual",
    "rejects",
    "strict",
    "strictEqual",
    "throws",
];

/// Defines the getters of the [`LAZY`] modules on the registry `lib`.
/// (`registered`: the registering modules that already ran.)
fn define_lazy(interp: &mut Interp, lib: crate::heap::Handle, host: NanBox, registered: &[&str]) {
    let lib_slot = interp.persist(NanBox::handle(lib.to_raw()));
    let host_slot = interp.persist(host);
    for (i, &(name, ..)) in LAZY.iter().enumerate() {
        // (Not in this build, or a registering module that already ran.)
        if !lazy_built(name) || registered.contains(&name) {
            continue;
        }
        // (A rooted host call: it holds nothing but persistent slots across
        // the module's run and its factory's call, which may then collect.)
        let get = interp.with_ctx(|cx| {
            cx.register_rooted_fn(name, 0, false, move |cx, _this, _args| {
                load_lazy(cx, i, lib_slot, host_slot)
            })
        });
        interp
            .realm_mut()
            .define_fresh_accessor(lib, name, (get, NanBox::undefined()), false);
    }
}

/// Evaluates lazy module `i` and replaces its getter with its exports.
///
/// Runs as a rooted host call (`Ctx::register_rooted_fn`): the module's
/// script run and its factory's call collect garbage when the getter's call
/// qualifies (it was reached from a VM frame with nothing unrooted between),
/// so across each this frame holds no heap value but persistent slots —
/// `lib` and `host` are read back from theirs after each.
fn load_lazy(
    cx: &mut crate::nbexec::Ctx<'_>,
    i: usize,
    lib_slot: u32,
    host_slot: u32,
) -> Result<NanBox, NanBox> {
    let (name, src, _, net) = LAZY[i];
    // (What the native halves install on.)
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
    // `node:dgram`'s native half (`super::dgram`), on its first load.
    #[cfg(feature = "net")]
    if name == "dgram"
        && !cx.has_own(host, "udpBind")
        && let Some(h) = host.as_handle()
    {
        super::dgram::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:cluster`'s connection hand-off (`super::cluster`).
    #[cfg(feature = "net")]
    if name == "cluster"
        && !cx.has_own(host, "clusterForward")
        && let Some(h) = host.as_handle()
    {
        super::cluster::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:repl`'s native half (`super::repl`), on its first load.
    if name == "repl"
        && !cx.has_own(host, "replRun")
        && let Some(h) = host.as_handle()
    {
        super::repl::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:zlib`'s native half (`super::zlib`), on its first load.
    #[cfg(feature = "compression")]
    if name == "zlib"
        && !cx.has_own(host, "zlib")
        && let Some(h) = host.as_handle()
    {
        super::zlib::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:http2`'s native half (`super::http2`), on its first load.
    #[cfg(feature = "net")]
    if name == "http2"
        && !cx.has_own(host, "http2")
        && let Some(h) = host.as_handle()
    {
        super::http2::install(cx, crate::heap::Handle::from_raw(h));
    }
    // `node:vm`'s native half (`super::vm`), on its first load.
    if name == "vm"
        && !cx.has_own(host, "vm")
        && let Some(h) = host.as_handle()
    {
        super::vm::install(cx, crate::heap::Handle::from_raw(h));
    }
    // The async-context primitives (`super::timers`), for `node:async_hooks`
    // and `node:perf_hooks`.
    #[cfg(feature = "std")]
    if matches!(name, "async_hooks" | "perf_hooks") && !cx.has_own(host, "asyncContext") {
        super::timers::install_async(cx, host);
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
    let factory = match super::cjs::run_source(cx.interp_mut(), src, &[]) {
        Ok(f) => f,
        Err(crate::nbexec::ExecError::Throw(v)) => return Err(v),
        Err(_) => return Err(cx.error(&alloc::format!("node:{name} failed to load"))),
    };
    // (`factory` is held across the call's safepoint, which may collect
    // before the call roots it.)
    let call = |cx: &mut crate::nbexec::Ctx<'_>| {
        let (lib, host) = (cx.persistent(lib_slot), cx.persistent(host_slot));
        cx.holding(&[factory], |cx| {
            cx.call_rooted(factory, NanBox::undefined(), &[lib, host])
        })
    };
    let exports = match REGISTERING.iter().find(|r| r.0 == name) {
        // It assigns its registry entries: their getters go first.
        Some(&(_, _, subpaths)) => {
            let lib = cx.persistent(lib_slot);
            cx.delete(lib, name);
            for sub in subpaths {
                cx.delete(lib, sub);
            }
            call(cx)?;
            let lib = cx.persistent(lib_slot);
            cx.get(lib, name)?
        }
        None => call(cx)?,
    };
    let lib = cx.persistent(lib_slot);
    cx.delete(lib, name);
    cx.set(lib, name, exports);
    Ok(exports)
}

/// Defines `util.isDeepStrictEqual` as `node:assert` would at its load: a
/// function that loads `node:assert` and calls its comparison.
const DEEP_EQUAL_FORWARDER: &str = r#"(function (lib, h) {
"use strict";
var util = globalThis.util;
if (util && typeof util.isDeepStrictEqual !== "function") {
  util.isDeepStrictEqual = function isDeepStrictEqual(a, b) {
    void lib.assert;
    return h.isDeepStrictEqual(a, b);
  };
}
})(globalThis.__kataan_lib, globalThis.__kataan_lib_host);"#;

/// The global object's internal slot holding the bundled modules' shared
/// host object (where `process.js` leaves its hooks: `processExit`, ...).
pub(crate) const LIB_HOST_KEY: &str = "\u{0}kataanLibHost";

/// The function `name` the bundled modules left on their host object, if
/// they did.
pub(crate) fn host_hook(interp: &Interp, name: &str) -> Option<NanBox> {
    let g = interp.global_object()?;
    let host = interp.realm().get_property(g, LIB_HOST_KEY)?.as_handle()?;
    let f = interp
        .realm()
        .get_property(crate::heap::Handle::from_raw(host), name)?;
    let h = crate::heap::Handle::from_raw(f.as_handle()?);
    interp.is_callable(h).then_some(f)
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
        super::coreprims::install(interp, crate::heap::Handle::from_raw(h));
        super::signals::install(interp, crate::heap::Handle::from_raw(h));
        #[cfg(feature = "wasi")]
        super::wasi::install(interp, crate::heap::Handle::from_raw(h));
    }
    let g = interp.global_object().expect("global object");
    // The native half of `node:util` (src/host/node.rs), which `js/util.js`
    // completes.
    // (And `node:os`'s, which `js/os.js` completes.)
    if let Some(h) = host.as_handle().map(crate::heap::Handle::from_raw) {
        for (global, key) in [
            ("util", "nativeUtil"),
            ("os", "nativeOs"),
            ("path", "nativePath"),
        ] {
            if let Some(v) = interp.realm().get_property(g, global) {
                interp.realm_mut().set_hidden_property(h, key, v);
            }
        }
    }
    interp.realm_mut().set_property(g, "__kataan_lib", lib);
    interp
        .realm_mut()
        .set_property(g, "__kataan_lib_host", host);
    let due: alloc::vec::Vec<(&str, &str)> = REGISTERING
        .iter()
        .filter(|r| due_at_install(r.0))
        .map(|r| (r.0, r.1))
        .collect();
    for &(name, src) in LIBS.iter().chain(&due) {
        let script =
            alloc::format!("({src})(globalThis.__kataan_lib, globalThis.__kataan_lib_host);");
        // (`lib` and `host` are reachable from the global object meanwhile.)
        if let Err(e) = super::cjs::run_source(interp, &script, &[lib, host]) {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            panic!(
                "the bundled node:{name} module failed: {}: {}",
                t.name, t.message
            );
        }
    }
    // `util.isDeepStrictEqual` comes with `node:assert`: a forwarder that
    // loads it.
    if let Err(e) = super::cjs::run_source(interp, DEEP_EQUAL_FORWARDER, &[lib, host]) {
        let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
        panic!("the util.isDeepStrictEqual forwarder failed: {}", t.message);
    }
    interp.realm_mut().delete_property(g, "__kataan_lib");
    interp.realm_mut().delete_property(g, "__kataan_lib_host");
    // (The loader reaches the shared host object through the registry: a
    // non-enumerable entry, so no builtin of that name; the CLI, through an
    // internal slot of the global object no script can name.)
    if let Some(l) = lib.as_handle() {
        interp
            .realm_mut()
            .set_hidden_property(crate::heap::Handle::from_raw(l), "host", host);
    }
    interp
        .realm_mut()
        .set_hidden_property(g, LIB_HOST_KEY, host);
    if let Some(l) = lib.as_handle() {
        let registered: alloc::vec::Vec<&str> = due.iter().map(|d| d.0).collect();
        define_lazy(interp, crate::heap::Handle::from_raw(l), host, &registered);
    }
    lib
}
