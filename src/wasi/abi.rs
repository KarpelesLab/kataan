//! The `wasi_snapshot_preview1` ABI: errno values, flag bits, rights, and
//! the byte layouts of the structures the calls read and write (all
//! little-endian, as in linear memory).
//!
//! Values are from the preview1 witx (`typenames.witx`); they are part of the
//! ABI every toolchain compiles against, so they never change. The whole
//! table is kept even where a platform's build uses only part of it.
#![allow(dead_code)]

/// A WASI error number (`errno`, a `u16`).
pub(crate) type Errno = u16;

pub(crate) const SUCCESS: Errno = 0;
pub(crate) const E2BIG: Errno = 1;
pub(crate) const EACCES: Errno = 2;
pub(crate) const EAGAIN: Errno = 6;
pub(crate) const EBADF: Errno = 8;
pub(crate) const EBUSY: Errno = 10;
pub(crate) const EEXIST: Errno = 20;
pub(crate) const EFAULT: Errno = 21;
pub(crate) const EFBIG: Errno = 22;
pub(crate) const EILSEQ: Errno = 25;
pub(crate) const EINTR: Errno = 27;
pub(crate) const EINVAL: Errno = 28;
pub(crate) const EIO: Errno = 29;
pub(crate) const EISDIR: Errno = 31;
pub(crate) const ELOOP: Errno = 32;
pub(crate) const EMFILE: Errno = 33;
pub(crate) const EMLINK: Errno = 34;
pub(crate) const ENAMETOOLONG: Errno = 37;
pub(crate) const ENOENT: Errno = 44;
pub(crate) const ENOMEM: Errno = 48;
pub(crate) const ENOSPC: Errno = 51;
pub(crate) const ENOSYS: Errno = 52;
pub(crate) const ENOTDIR: Errno = 54;
pub(crate) const ENOTEMPTY: Errno = 55;
pub(crate) const ENOTSOCK: Errno = 57;
pub(crate) const ENOTSUP: Errno = 58;
pub(crate) const ENXIO: Errno = 60;
pub(crate) const EOVERFLOW: Errno = 61;
pub(crate) const EPERM: Errno = 63;
pub(crate) const EPIPE: Errno = 64;
pub(crate) const EROFS: Errno = 69;
pub(crate) const ESPIPE: Errno = 70;
pub(crate) const ETIMEDOUT: Errno = 73;
pub(crate) const ETXTBSY: Errno = 74;
pub(crate) const EXDEV: Errno = 75;
pub(crate) const ENOTCAPABLE: Errno = 76;

// `filetype` (u8).
pub(crate) const FT_UNKNOWN: u8 = 0;
pub(crate) const FT_BLOCK_DEVICE: u8 = 1;
pub(crate) const FT_CHARACTER_DEVICE: u8 = 2;
pub(crate) const FT_DIRECTORY: u8 = 3;
pub(crate) const FT_REGULAR_FILE: u8 = 4;
pub(crate) const FT_SOCKET_STREAM: u8 = 6;
pub(crate) const FT_SYMBOLIC_LINK: u8 = 7;

// `fdflags` (u16).
pub(crate) const FDFLAGS_APPEND: u16 = 1;
pub(crate) const FDFLAGS_DSYNC: u16 = 2;
pub(crate) const FDFLAGS_NONBLOCK: u16 = 4;
pub(crate) const FDFLAGS_RSYNC: u16 = 8;
pub(crate) const FDFLAGS_SYNC: u16 = 16;

// `oflags` (u16).
pub(crate) const OFLAGS_CREAT: u16 = 1;
pub(crate) const OFLAGS_DIRECTORY: u16 = 2;
pub(crate) const OFLAGS_EXCL: u16 = 4;
pub(crate) const OFLAGS_TRUNC: u16 = 8;

// `lookupflags` (u32).
pub(crate) const LOOKUP_SYMLINK_FOLLOW: u32 = 1;

// `fstflags` (u16).
pub(crate) const FST_ATIM: u16 = 1;
pub(crate) const FST_ATIM_NOW: u16 = 2;
pub(crate) const FST_MTIM: u16 = 4;
pub(crate) const FST_MTIM_NOW: u16 = 8;

// `whence` (u8).
pub(crate) const WHENCE_SET: u32 = 0;
pub(crate) const WHENCE_CUR: u32 = 1;
pub(crate) const WHENCE_END: u32 = 2;

// `clockid` (u32).
pub(crate) const CLOCK_REALTIME: u32 = 0;
pub(crate) const CLOCK_MONOTONIC: u32 = 1;
pub(crate) const CLOCK_PROCESS_CPUTIME: u32 = 2;
pub(crate) const CLOCK_THREAD_CPUTIME: u32 = 3;

// `eventtype` (u8) and `subclockflags` / `eventrwflags`.
pub(crate) const EVENT_CLOCK: u8 = 0;
pub(crate) const EVENT_FD_READ: u8 = 1;
pub(crate) const EVENT_FD_WRITE: u8 = 2;
pub(crate) const SUBCLOCK_ABSTIME: u16 = 1;

// `rights` (u64).
pub(crate) const R_FD_DATASYNC: u64 = 1 << 0;
pub(crate) const R_FD_READ: u64 = 1 << 1;
pub(crate) const R_FD_SEEK: u64 = 1 << 2;
pub(crate) const R_FD_FDSTAT_SET_FLAGS: u64 = 1 << 3;
pub(crate) const R_FD_SYNC: u64 = 1 << 4;
pub(crate) const R_FD_TELL: u64 = 1 << 5;
pub(crate) const R_FD_WRITE: u64 = 1 << 6;
pub(crate) const R_FD_ADVISE: u64 = 1 << 7;
pub(crate) const R_FD_ALLOCATE: u64 = 1 << 8;
pub(crate) const R_PATH_CREATE_DIRECTORY: u64 = 1 << 9;
pub(crate) const R_PATH_CREATE_FILE: u64 = 1 << 10;
pub(crate) const R_PATH_LINK_SOURCE: u64 = 1 << 11;
pub(crate) const R_PATH_LINK_TARGET: u64 = 1 << 12;
pub(crate) const R_PATH_OPEN: u64 = 1 << 13;
pub(crate) const R_FD_READDIR: u64 = 1 << 14;
pub(crate) const R_PATH_READLINK: u64 = 1 << 15;
pub(crate) const R_PATH_RENAME_SOURCE: u64 = 1 << 16;
pub(crate) const R_PATH_RENAME_TARGET: u64 = 1 << 17;
pub(crate) const R_PATH_FILESTAT_GET: u64 = 1 << 18;
pub(crate) const R_PATH_FILESTAT_SET_SIZE: u64 = 1 << 19;
pub(crate) const R_PATH_FILESTAT_SET_TIMES: u64 = 1 << 20;
pub(crate) const R_FD_FILESTAT_GET: u64 = 1 << 21;
pub(crate) const R_FD_FILESTAT_SET_SIZE: u64 = 1 << 22;
pub(crate) const R_FD_FILESTAT_SET_TIMES: u64 = 1 << 23;
pub(crate) const R_PATH_SYMLINK: u64 = 1 << 24;
pub(crate) const R_PATH_REMOVE_DIRECTORY: u64 = 1 << 25;
pub(crate) const R_PATH_UNLINK_FILE: u64 = 1 << 26;
pub(crate) const R_POLL_FD_READWRITE: u64 = 1 << 27;

/// The rights a regular file descriptor can hold.
pub(crate) const RIGHTS_FILE: u64 = R_FD_DATASYNC
    | R_FD_READ
    | R_FD_SEEK
    | R_FD_FDSTAT_SET_FLAGS
    | R_FD_SYNC
    | R_FD_TELL
    | R_FD_WRITE
    | R_FD_ADVISE
    | R_FD_ALLOCATE
    | R_FD_FILESTAT_GET
    | R_FD_FILESTAT_SET_SIZE
    | R_FD_FILESTAT_SET_TIMES
    | R_POLL_FD_READWRITE;

/// The rights a directory descriptor can hold (its own operations).
pub(crate) const RIGHTS_DIR: u64 = R_FD_FDSTAT_SET_FLAGS
    | R_FD_SYNC
    | R_FD_ADVISE
    | R_PATH_CREATE_DIRECTORY
    | R_PATH_CREATE_FILE
    | R_PATH_LINK_SOURCE
    | R_PATH_LINK_TARGET
    | R_PATH_OPEN
    | R_FD_READDIR
    | R_PATH_READLINK
    | R_PATH_RENAME_SOURCE
    | R_PATH_RENAME_TARGET
    | R_PATH_FILESTAT_GET
    | R_PATH_FILESTAT_SET_SIZE
    | R_PATH_FILESTAT_SET_TIMES
    | R_FD_FILESTAT_GET
    | R_FD_FILESTAT_SET_TIMES
    | R_PATH_SYMLINK
    | R_PATH_REMOVE_DIRECTORY
    | R_PATH_UNLINK_FILE;

/// The rights of a terminal-like stream (stdin/stdout/stderr): no seeking.
pub(crate) const RIGHTS_TTY: u64 =
    R_FD_READ | R_FD_FDSTAT_SET_FLAGS | R_FD_WRITE | R_FD_FILESTAT_GET | R_POLL_FD_READWRITE;

/// Maps a host I/O error to the closest WASI errno.
pub(crate) fn from_io(e: &std::io::Error) -> Errno {
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error()
        && let Some(n) = from_unix_errno(code)
    {
        return n;
    }
    #[cfg(windows)]
    if let Some(code) = e.raw_os_error()
        && let Some(n) = from_windows_error(code)
    {
        return n;
    }
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => ENOENT,
        K::PermissionDenied => EACCES,
        K::AlreadyExists => EEXIST,
        K::InvalidInput => EINVAL,
        K::Interrupted => EINTR,
        K::WouldBlock => EAGAIN,
        K::BrokenPipe => EPIPE,
        K::Unsupported => ENOTSUP,
        K::OutOfMemory => ENOMEM,
        K::TimedOut => ETIMEDOUT,
        K::NotADirectory => ENOTDIR,
        K::IsADirectory => EISDIR,
        K::DirectoryNotEmpty => ENOTEMPTY,
        K::ReadOnlyFilesystem => EROFS,
        K::StorageFull => ENOSPC,
        K::FileTooLarge => EFBIG,
        K::CrossesDevices => EXDEV,
        K::TooManyLinks => EMLINK,
        K::InvalidFilename => EINVAL,
        K::ResourceBusy => EBUSY,
        K::ExecutableFileBusy => ETXTBSY,
        K::NotSeekable => ESPIPE,
        _ => EIO,
    }
}

/// The host's `errno` values (Linux, macOS and the BSDs agree on the ones
/// that matter here except where noted).
#[cfg(unix)]
fn from_unix_errno(code: i32) -> Option<Errno> {
    Some(match code {
        1 => EPERM,
        2 => ENOENT,
        4 => EINTR,
        5 => EIO,
        6 => ENXIO,
        7 => E2BIG,
        9 => EBADF,
        12 => ENOMEM,
        13 => EACCES,
        14 => EFAULT,
        16 => EBUSY,
        17 => EEXIST,
        18 => EXDEV,
        20 => ENOTDIR,
        21 => EISDIR,
        22 => EINVAL,
        23 | 24 => EMFILE,
        26 => ETXTBSY,
        27 => EFBIG,
        28 => ENOSPC,
        29 => ESPIPE,
        30 => EROFS,
        31 => EMLINK,
        32 => EPIPE,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        36 => ENAMETOOLONG,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        39 => ENOTEMPTY,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        40 => ELOOP,
        #[cfg(any(target_os = "linux", target_os = "android"))]
        95 => ENOTSUP,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        62 => ELOOP,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        63 => ENAMETOOLONG,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        66 => ENOTEMPTY,
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        45 => ENOTSUP,
        _ => return None,
    })
}

/// The Win32 error codes file operations report.
#[cfg(windows)]
fn from_windows_error(code: i32) -> Option<Errno> {
    Some(match code {
        2 | 3 => ENOENT,     // FILE_NOT_FOUND, PATH_NOT_FOUND
        5 => EACCES,         // ACCESS_DENIED
        6 => EBADF,          // INVALID_HANDLE
        17 => EXDEV,         // NOT_SAME_DEVICE
        32 | 33 => EBUSY,    // SHARING_VIOLATION, LOCK_VIOLATION
        80 | 183 => EEXIST,  // FILE_EXISTS, ALREADY_EXISTS
        112 => ENOSPC,       // DISK_FULL
        123 | 161 => ENOENT, // INVALID_NAME, BAD_PATHNAME
        145 => ENOTEMPTY,    // DIR_NOT_EMPTY
        206 => ENAMETOOLONG, // FILENAME_EXCED_RANGE
        267 => ENOTDIR,      // DIRECTORY
        1314 => EPERM,       // PRIVILEGE_NOT_HELD (symlinks)
        1921 => ELOOP,       // CANT_RESOLVE_FILENAME
        4390 => EINVAL,      // NOT_A_REPARSE_POINT
        _ => return None,
    })
}
