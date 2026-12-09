//! `os.constants` (`dlopen`, `errno`, `signals`, `priority`,
//! `UV_UDP_REUSEADDR`) with this platform's names and numbers, in Node's
//! order, and the export names of the deprecated `node:constants` (which
//! merges them with `fs.constants` and `crypto.constants`).
//!
//! The tables cover Linux, Apple platforms and Windows; other Unix systems
//! get the Apple (BSD-derived) table. Windows lists the C runtime's POSIX
//! errno values but not the `WSA*` socket errors Node adds there.

/// One `(name, value)` table.
pub type Table = &'static [(&'static str, i32)];

/// `os.constants.dlopen`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub const DLOPEN: Table = &[
    ("RTLD_LAZY", 1),
    ("RTLD_NOW", 2),
    ("RTLD_GLOBAL", 256),
    ("RTLD_LOCAL", 0),
    ("RTLD_DEEPBIND", 8),
];
/// `os.constants.dlopen`.
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub const DLOPEN: Table = &[
    ("RTLD_LAZY", 1),
    ("RTLD_NOW", 2),
    ("RTLD_GLOBAL", 8),
    ("RTLD_LOCAL", 4),
];
/// `os.constants.dlopen`.
#[cfg(not(unix))]
pub const DLOPEN: Table = &[];

/// `os.constants.priority`.
pub const PRIORITY: Table = &[
    ("PRIORITY_LOW", 19),
    ("PRIORITY_BELOW_NORMAL", 10),
    ("PRIORITY_NORMAL", 0),
    ("PRIORITY_ABOVE_NORMAL", -7),
    ("PRIORITY_HIGH", -14),
    ("PRIORITY_HIGHEST", -20),
];

/// The errno names, in Node's order, with their number on (Linux, Apple,
/// Windows); 0 where the platform has none.
const ERRNO: [(&str, i32, i32, i32); 79] = [
    ("E2BIG", 7, 7, 7),
    ("EACCES", 13, 13, 13),
    ("EADDRINUSE", 98, 48, 100),
    ("EADDRNOTAVAIL", 99, 49, 101),
    ("EAFNOSUPPORT", 97, 47, 102),
    ("EAGAIN", 11, 35, 11),
    ("EALREADY", 114, 37, 103),
    ("EBADF", 9, 9, 9),
    ("EBADMSG", 74, 94, 104),
    ("EBUSY", 16, 16, 16),
    ("ECANCELED", 125, 89, 105),
    ("ECHILD", 10, 10, 10),
    ("ECONNABORTED", 103, 53, 106),
    ("ECONNREFUSED", 111, 61, 107),
    ("ECONNRESET", 104, 54, 108),
    ("EDEADLK", 35, 11, 36),
    ("EDESTADDRREQ", 89, 39, 109),
    ("EDOM", 33, 33, 33),
    ("EDQUOT", 122, 69, 0),
    ("EEXIST", 17, 17, 17),
    ("EFAULT", 14, 14, 14),
    ("EFBIG", 27, 27, 27),
    ("EHOSTUNREACH", 113, 65, 110),
    ("EIDRM", 43, 90, 111),
    ("EILSEQ", 84, 92, 42),
    ("EINPROGRESS", 115, 36, 112),
    ("EINTR", 4, 4, 4),
    ("EINVAL", 22, 22, 22),
    ("EIO", 5, 5, 5),
    ("EISCONN", 106, 56, 113),
    ("EISDIR", 21, 21, 21),
    ("ELOOP", 40, 62, 114),
    ("EMFILE", 24, 24, 24),
    ("EMLINK", 31, 31, 31),
    ("EMSGSIZE", 90, 40, 115),
    ("EMULTIHOP", 72, 95, 0),
    ("ENAMETOOLONG", 36, 63, 38),
    ("ENETDOWN", 100, 50, 116),
    ("ENETRESET", 102, 52, 117),
    ("ENETUNREACH", 101, 51, 118),
    ("ENFILE", 23, 23, 23),
    ("ENOBUFS", 105, 55, 119),
    ("ENODATA", 61, 96, 120),
    ("ENODEV", 19, 19, 19),
    ("ENOENT", 2, 2, 2),
    ("ENOEXEC", 8, 8, 8),
    ("ENOLCK", 37, 77, 39),
    ("ENOLINK", 67, 97, 121),
    ("ENOMEM", 12, 12, 12),
    ("ENOMSG", 42, 91, 122),
    ("ENOPROTOOPT", 92, 42, 123),
    ("ENOSPC", 28, 28, 28),
    ("ENOSR", 63, 98, 124),
    ("ENOSTR", 60, 99, 125),
    ("ENOSYS", 38, 78, 40),
    ("ENOTCONN", 107, 57, 126),
    ("ENOTDIR", 20, 20, 20),
    ("ENOTEMPTY", 39, 66, 41),
    ("ENOTSOCK", 88, 38, 128),
    ("ENOTSUP", 95, 45, 129),
    ("ENOTTY", 25, 25, 25),
    ("ENXIO", 6, 6, 6),
    ("EOPNOTSUPP", 95, 102, 130),
    ("EOVERFLOW", 75, 84, 132),
    ("EPERM", 1, 1, 1),
    ("EPIPE", 32, 32, 32),
    ("EPROTO", 71, 100, 134),
    ("EPROTONOSUPPORT", 93, 43, 135),
    ("EPROTOTYPE", 91, 41, 136),
    ("ERANGE", 34, 34, 34),
    ("EROFS", 30, 30, 30),
    ("ESPIPE", 29, 29, 29),
    ("ESRCH", 3, 3, 3),
    ("ESTALE", 116, 70, 0),
    ("ETIME", 62, 101, 137),
    ("ETIMEDOUT", 110, 60, 138),
    ("ETXTBSY", 26, 26, 139),
    ("EWOULDBLOCK", 11, 35, 140),
    ("EXDEV", 18, 18, 18),
];

/// The signal names, in Node's order, with their number on (Linux, Apple,
/// Windows); 0 where the platform has none.
const SIGNALS: [(&str, i32, i32, i32); 35] = [
    ("SIGHUP", 1, 1, 1),
    ("SIGINT", 2, 2, 2),
    ("SIGQUIT", 3, 3, 0),
    ("SIGILL", 4, 4, 4),
    ("SIGTRAP", 5, 5, 0),
    ("SIGABRT", 6, 6, 22),
    ("SIGIOT", 6, 6, 0),
    ("SIGBUS", 7, 10, 0),
    ("SIGFPE", 8, 8, 8),
    ("SIGKILL", 9, 9, 9),
    ("SIGUSR1", 10, 30, 0),
    ("SIGSEGV", 11, 11, 11),
    ("SIGUSR2", 12, 31, 0),
    ("SIGPIPE", 13, 13, 0),
    ("SIGALRM", 14, 14, 0),
    ("SIGTERM", 15, 15, 15),
    ("SIGCHLD", 17, 20, 0),
    ("SIGSTKFLT", 16, 0, 0),
    ("SIGCONT", 18, 19, 0),
    ("SIGSTOP", 19, 17, 0),
    ("SIGTSTP", 20, 18, 0),
    ("SIGBREAK", 0, 0, 21),
    ("SIGTTIN", 21, 21, 0),
    ("SIGTTOU", 22, 22, 0),
    ("SIGURG", 23, 16, 0),
    ("SIGXCPU", 24, 24, 0),
    ("SIGXFSZ", 25, 25, 0),
    ("SIGVTALRM", 26, 26, 0),
    ("SIGPROF", 27, 27, 0),
    ("SIGWINCH", 28, 28, 28),
    ("SIGIO", 29, 23, 0),
    ("SIGPOLL", 29, 0, 0),
    ("SIGPWR", 30, 0, 0),
    ("SIGINFO", 0, 29, 0),
    ("SIGSYS", 31, 12, 0),
];

/// This platform's column of a three-platform table.
fn pick(row: (i32, i32, i32)) -> i32 {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        row.0
    } else if cfg!(windows) {
        row.2
    } else {
        row.1
    }
}

/// The names and numbers of a three-platform table this platform has. (A
/// signal numbered 0 is absent; `SIGSTKFLT` .. on Linux and the zero rows
/// elsewhere.)
fn present(rows: &[(&'static str, i32, i32, i32)]) -> alloc::vec::Vec<(&'static str, i32)> {
    rows.iter()
        .map(|&(n, a, b, c)| (n, pick((a, b, c))))
        .filter(|&(_, v)| v != 0)
        .collect()
}

/// `os.constants.errno` for this platform.
#[must_use]
pub fn errno() -> alloc::vec::Vec<(&'static str, i32)> {
    present(&ERRNO)
}

/// `os.constants.signals` for this platform.
#[must_use]
pub fn signals() -> alloc::vec::Vec<(&'static str, i32)> {
    present(&SIGNALS)
}

/// The export names of `node:constants` on this platform and build: the
/// `os.constants` groups, kataan's `fs.constants` and (with the `crypto`
/// feature) `crypto.constants`. A test checks the list against the module.
pub const CONSTANTS_EXPORTS: &[&str] = &[
    // dlopen
    #[cfg(unix)]
    "RTLD_LAZY",
    #[cfg(unix)]
    "RTLD_NOW",
    #[cfg(unix)]
    "RTLD_GLOBAL",
    #[cfg(unix)]
    "RTLD_LOCAL",
    #[cfg(any(target_os = "linux", target_os = "android"))]
    "RTLD_DEEPBIND",
    // errno
    "E2BIG",
    "EACCES",
    "EADDRINUSE",
    "EADDRNOTAVAIL",
    "EAFNOSUPPORT",
    "EAGAIN",
    "EALREADY",
    "EBADF",
    "EBADMSG",
    "EBUSY",
    "ECANCELED",
    "ECHILD",
    "ECONNABORTED",
    "ECONNREFUSED",
    "ECONNRESET",
    "EDEADLK",
    "EDESTADDRREQ",
    "EDOM",
    #[cfg(not(windows))]
    "EDQUOT",
    "EEXIST",
    "EFAULT",
    "EFBIG",
    "EHOSTUNREACH",
    "EIDRM",
    "EILSEQ",
    "EINPROGRESS",
    "EINTR",
    "EINVAL",
    "EIO",
    "EISCONN",
    "EISDIR",
    "ELOOP",
    "EMFILE",
    "EMLINK",
    "EMSGSIZE",
    #[cfg(not(windows))]
    "EMULTIHOP",
    "ENAMETOOLONG",
    "ENETDOWN",
    "ENETRESET",
    "ENETUNREACH",
    "ENFILE",
    "ENOBUFS",
    "ENODATA",
    "ENODEV",
    "ENOENT",
    "ENOEXEC",
    "ENOLCK",
    "ENOLINK",
    "ENOMEM",
    "ENOMSG",
    "ENOPROTOOPT",
    "ENOSPC",
    "ENOSR",
    "ENOSTR",
    "ENOSYS",
    "ENOTCONN",
    "ENOTDIR",
    "ENOTEMPTY",
    "ENOTSOCK",
    "ENOTSUP",
    "ENOTTY",
    "ENXIO",
    "EOPNOTSUPP",
    "EOVERFLOW",
    "EPERM",
    "EPIPE",
    "EPROTO",
    "EPROTONOSUPPORT",
    "EPROTOTYPE",
    "ERANGE",
    "EROFS",
    "ESPIPE",
    "ESRCH",
    #[cfg(not(windows))]
    "ESTALE",
    "ETIME",
    "ETIMEDOUT",
    "ETXTBSY",
    "EWOULDBLOCK",
    "EXDEV",
    // priority
    "PRIORITY_LOW",
    "PRIORITY_BELOW_NORMAL",
    "PRIORITY_NORMAL",
    "PRIORITY_ABOVE_NORMAL",
    "PRIORITY_HIGH",
    "PRIORITY_HIGHEST",
    // signals
    "SIGHUP",
    "SIGINT",
    #[cfg(not(windows))]
    "SIGQUIT",
    "SIGILL",
    #[cfg(not(windows))]
    "SIGTRAP",
    "SIGABRT",
    #[cfg(not(windows))]
    "SIGIOT",
    #[cfg(not(windows))]
    "SIGBUS",
    "SIGFPE",
    "SIGKILL",
    #[cfg(not(windows))]
    "SIGUSR1",
    "SIGSEGV",
    #[cfg(not(windows))]
    "SIGUSR2",
    #[cfg(not(windows))]
    "SIGPIPE",
    #[cfg(not(windows))]
    "SIGALRM",
    "SIGTERM",
    #[cfg(not(windows))]
    "SIGCHLD",
    #[cfg(any(target_os = "linux", target_os = "android"))]
    "SIGSTKFLT",
    #[cfg(not(windows))]
    "SIGCONT",
    #[cfg(not(windows))]
    "SIGSTOP",
    #[cfg(not(windows))]
    "SIGTSTP",
    #[cfg(windows)]
    "SIGBREAK",
    #[cfg(not(windows))]
    "SIGTTIN",
    #[cfg(not(windows))]
    "SIGTTOU",
    #[cfg(not(windows))]
    "SIGURG",
    #[cfg(not(windows))]
    "SIGXCPU",
    #[cfg(not(windows))]
    "SIGXFSZ",
    #[cfg(not(windows))]
    "SIGVTALRM",
    #[cfg(not(windows))]
    "SIGPROF",
    "SIGWINCH",
    #[cfg(not(windows))]
    "SIGIO",
    #[cfg(any(target_os = "linux", target_os = "android"))]
    "SIGPOLL",
    #[cfg(any(target_os = "linux", target_os = "android"))]
    "SIGPWR",
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    "SIGINFO",
    #[cfg(not(windows))]
    "SIGSYS",
    // fs (kataan's `fs.constants`, src/host/js/fs.js)
    "F_OK",
    "R_OK",
    "W_OK",
    "X_OK",
    "COPYFILE_EXCL",
    "COPYFILE_FICLONE",
    "COPYFILE_FICLONE_FORCE",
    "S_IFMT",
    "S_IFREG",
    "S_IFDIR",
    "S_IFCHR",
    "S_IFBLK",
    "S_IFIFO",
    "S_IFLNK",
    "S_IFSOCK",
    "UV_DIRENT_UNKNOWN",
    "UV_DIRENT_FILE",
    "UV_DIRENT_DIR",
    "UV_DIRENT_LINK",
    "UV_DIRENT_FIFO",
    "UV_DIRENT_SOCKET",
    "UV_DIRENT_CHAR",
    "UV_DIRENT_BLOCK",
    "UV_FS_SYMLINK_DIR",
    "UV_FS_SYMLINK_JUNCTION",
    "UV_FS_O_FILEMAP",
    "UV_FS_COPYFILE_EXCL",
    "UV_FS_COPYFILE_FICLONE",
    "UV_FS_COPYFILE_FICLONE_FORCE",
    "EXTENSIONLESS_FORMAT_JAVASCRIPT",
    "EXTENSIONLESS_FORMAT_WASM",
    "S_IRWXU",
    "S_IRUSR",
    "S_IWUSR",
    "S_IXUSR",
    "S_IRWXG",
    "S_IRGRP",
    "S_IWGRP",
    "S_IXGRP",
    "S_IRWXO",
    "S_IROTH",
    "S_IWOTH",
    "S_IXOTH",
    "O_RDONLY",
    "O_WRONLY",
    "O_RDWR",
    "O_CREAT",
    "O_EXCL",
    "O_TRUNC",
    "O_APPEND",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_NOCTTY",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_DIRECTORY",
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    "O_NOATIME",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_NOFOLLOW",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_SYNC",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_DSYNC",
    #[cfg(target_vendor = "apple")]
    "O_SYMLINK",
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    "O_DIRECT",
    #[cfg(any(
        target_vendor = "apple",
        all(
            any(target_os = "linux", target_os = "android"),
            not(any(
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            ))
        )
    ))]
    "O_NONBLOCK",
    // crypto (src/host/js/crypto.js)
    #[cfg(feature = "crypto")]
    "OPENSSL_VERSION_NUMBER",
    #[cfg(feature = "crypto")]
    "SSL_OP_ALL",
    #[cfg(feature = "crypto")]
    "SSL_OP_ALLOW_NO_DHE_KEX",
    #[cfg(feature = "crypto")]
    "SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION",
    #[cfg(feature = "crypto")]
    "SSL_OP_CIPHER_SERVER_PREFERENCE",
    #[cfg(feature = "crypto")]
    "SSL_OP_CISCO_ANYCONNECT",
    #[cfg(feature = "crypto")]
    "SSL_OP_COOKIE_EXCHANGE",
    #[cfg(feature = "crypto")]
    "SSL_OP_CRYPTOPRO_TLSEXT_BUG",
    #[cfg(feature = "crypto")]
    "SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS",
    #[cfg(feature = "crypto")]
    "SSL_OP_LEGACY_SERVER_CONNECT",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_COMPRESSION",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_ENCRYPT_THEN_MAC",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_QUERY_MTU",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_RENEGOTIATION",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_SSLv2",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_SSLv3",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_TICKET",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_TLSv1",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_TLSv1_1",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_TLSv1_2",
    #[cfg(feature = "crypto")]
    "SSL_OP_NO_TLSv1_3",
    #[cfg(feature = "crypto")]
    "SSL_OP_PRIORITIZE_CHACHA",
    #[cfg(feature = "crypto")]
    "SSL_OP_TLS_ROLLBACK_BUG",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_RSA",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_DSA",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_DH",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_RAND",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_EC",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_CIPHERS",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_DIGESTS",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_PKEY_METHS",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_PKEY_ASN1_METHS",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_ALL",
    #[cfg(feature = "crypto")]
    "ENGINE_METHOD_NONE",
    #[cfg(feature = "crypto")]
    "DH_CHECK_P_NOT_SAFE_PRIME",
    #[cfg(feature = "crypto")]
    "DH_CHECK_P_NOT_PRIME",
    #[cfg(feature = "crypto")]
    "DH_UNABLE_TO_CHECK_GENERATOR",
    #[cfg(feature = "crypto")]
    "DH_NOT_SUITABLE_GENERATOR",
    #[cfg(feature = "crypto")]
    "RSA_PKCS1_PADDING",
    #[cfg(feature = "crypto")]
    "RSA_NO_PADDING",
    #[cfg(feature = "crypto")]
    "RSA_PKCS1_OAEP_PADDING",
    #[cfg(feature = "crypto")]
    "RSA_X931_PADDING",
    #[cfg(feature = "crypto")]
    "RSA_PKCS1_PSS_PADDING",
    #[cfg(feature = "crypto")]
    "RSA_PSS_SALTLEN_DIGEST",
    #[cfg(feature = "crypto")]
    "RSA_PSS_SALTLEN_MAX_SIGN",
    #[cfg(feature = "crypto")]
    "RSA_PSS_SALTLEN_AUTO",
    #[cfg(feature = "crypto")]
    "defaultCoreCipherList",
    #[cfg(feature = "crypto")]
    "TLS1_VERSION",
    #[cfg(feature = "crypto")]
    "TLS1_1_VERSION",
    #[cfg(feature = "crypto")]
    "TLS1_2_VERSION",
    #[cfg(feature = "crypto")]
    "TLS1_3_VERSION",
    #[cfg(feature = "crypto")]
    "POINT_CONVERSION_COMPRESSED",
    #[cfg(feature = "crypto")]
    "POINT_CONVERSION_UNCOMPRESSED",
    #[cfg(feature = "crypto")]
    "POINT_CONVERSION_HYBRID",
];
