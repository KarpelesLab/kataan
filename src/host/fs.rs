//! The host primitives under `node:fs`, `node:child_process` and the
//! `process` stdio (ROADMAP §4.5).
//!
//! Every primitive is synchronous and leaf-level (it never calls back into
//! JavaScript); the module surface — option parsing, `Stats` / `Dirent`,
//! the callback and promise forms — is JavaScript in
//! [`super::nodelib`], over the object [`primitives`] builds.
//!
//! Failures are thrown as Node-shaped errors: an `Error` whose message reads
//! `ENOENT: no such file or directory, open '/x'` and which carries `errno`
//! (negative, as libuv reports it), `code`, `syscall`, `path` and, for
//! two-path calls, `dest`.
//!
//! **The permission model**: like Node without `--permission`, these
//! primitives reach the whole filesystem and may spawn processes. With
//! `kataan --permission`, each one asks [`super::permission`] first about the
//! paths it touches (file descriptors are not checked, as in Node); a
//! refusal is the operation's error — thrown by a Sync form, passed to the
//! callback, rejecting the promise — except where Node 22 throws it from
//! the callback form too (`mkdir`, `rmdir`, `readlink`, `chmod`, `utimes`,
//! `symlink`). An embedder that wants a sandbox of its own does not install
//! [`super::nodelib`].

use super::node::{make_buffer, read_bytes};
use super::permission::{self, Access};
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `(code, errno, description)` of a raw OS error number, as libuv names it.
fn errno_info(raw: i32) -> Option<(&'static str, &'static str)> {
    #[cfg(target_vendor = "apple")]
    const MAC: bool = true;
    #[cfg(not(target_vendor = "apple"))]
    const MAC: bool = false;
    Some(match raw {
        1 => ("EPERM", "operation not permitted"),
        2 => ("ENOENT", "no such file or directory"),
        3 => ("ESRCH", "no such process"),
        4 => ("EINTR", "interrupted system call"),
        5 => ("EIO", "i/o error"),
        7 => ("E2BIG", "argument list too long"),
        9 => ("EBADF", "bad file descriptor"),
        12 => ("ENOMEM", "not enough memory"),
        13 => ("EACCES", "permission denied"),
        16 => ("EBUSY", "resource busy or locked"),
        17 => ("EEXIST", "file already exists"),
        18 => ("EXDEV", "cross-device link not permitted"),
        19 => ("ENODEV", "no such device"),
        20 => ("ENOTDIR", "not a directory"),
        21 => ("EISDIR", "illegal operation on a directory"),
        22 => ("EINVAL", "invalid argument"),
        23 => ("ENFILE", "file table overflow"),
        24 => ("EMFILE", "too many open files"),
        26 => ("ETXTBSY", "text file is busy"),
        27 => ("EFBIG", "file too large"),
        28 => ("ENOSPC", "no space left on device"),
        29 => ("ESPIPE", "invalid seek"),
        30 => ("EROFS", "read-only file system"),
        31 => ("EMLINK", "too many links"),
        32 => ("EPIPE", "broken pipe"),
        11 if !MAC => ("EAGAIN", "resource temporarily unavailable"),
        35 if MAC => ("EAGAIN", "resource temporarily unavailable"),
        36 if !MAC => ("ENAMETOOLONG", "name too long"),
        63 if MAC => ("ENAMETOOLONG", "name too long"),
        39 if !MAC => ("ENOTEMPTY", "directory not empty"),
        66 if MAC => ("ENOTEMPTY", "directory not empty"),
        40 if !MAC => ("ELOOP", "too many symbolic links encountered"),
        38 if !MAC => ("ENOSYS", "function not implemented"),
        78 if MAC => ("ENOSYS", "function not implemented"),
        62 if MAC => ("ELOOP", "too many symbolic links encountered"),
        _ => return None,
    })
}

/// The libuv code / errno / description of `e` (by its raw OS error, else
/// by its kind).
fn describe(e: &io::Error) -> (String, i32, String) {
    if let Some(raw) = e.raw_os_error()
        && let Some((code, desc)) = errno_info(raw)
    {
        return (code.to_string(), -raw, desc.to_string());
    }
    let (code, raw, desc) = match e.kind() {
        io::ErrorKind::NotFound => ("ENOENT", 2, "no such file or directory"),
        io::ErrorKind::PermissionDenied => ("EACCES", 13, "permission denied"),
        io::ErrorKind::AlreadyExists => ("EEXIST", 17, "file already exists"),
        io::ErrorKind::NotADirectory => ("ENOTDIR", 20, "not a directory"),
        io::ErrorKind::IsADirectory => ("EISDIR", 21, "illegal operation on a directory"),
        io::ErrorKind::InvalidInput => ("EINVAL", 22, "invalid argument"),
        io::ErrorKind::DirectoryNotEmpty => ("ENOTEMPTY", 39, "directory not empty"),
        _ => return ("UNKNOWN".to_string(), -4094, e.to_string()),
    };
    (code.to_string(), -raw, desc.to_string())
}

/// A Node-shaped system error for `e` raised by `syscall` on `path` (and
/// `dest`).
fn sys_error(
    cx: &mut Ctx<'_>,
    e: &io::Error,
    syscall: &str,
    path: Option<&str>,
    dest: Option<&str>,
) -> NanBox {
    let (code, errno, desc) = describe(e);
    let mut msg = alloc::format!("{code}: {desc}, {syscall}");
    if let Some(p) = path {
        msg.push_str(&alloc::format!(" '{p}'"));
    }
    if let Some(d) = dest {
        msg.push_str(&alloc::format!(" -> '{d}'"));
    }
    let err = cx.error(&msg);
    cx.set(err, "errno", NanBox::number(f64::from(errno)));
    let c = cx.string(&code);
    cx.set(err, "code", c);
    let s = cx.string(syscall);
    cx.set(err, "syscall", s);
    if let Some(p) = path {
        let v = cx.string(p);
        cx.set(err, "path", v);
    }
    if let Some(d) = dest {
        let v = cx.string(d);
        cx.set(err, "dest", v);
    }
    err
}

/// The error of a child process that could not start, as Node shapes it:
/// `spawn <file> ENOENT`, with `errno`, `code`, `syscall` and `path`.
pub(super) fn spawn_error(cx: &mut Ctx<'_>, e: &io::Error, file: &str) -> NanBox {
    let (code, errno, _) = describe(e);
    let err = cx.error(&alloc::format!("spawn {file} {code}"));
    cx.set(err, "errno", NanBox::number(f64::from(errno)));
    let c = cx.string(&code);
    cx.set(err, "code", c);
    let s = cx.string(&alloc::format!("spawn {file}"));
    cx.set(err, "syscall", s);
    let p = cx.string(file);
    cx.set(err, "path", p);
    err
}

fn from_raw(raw: i32) -> io::Error {
    io::Error::from_raw_os_error(raw)
}

/// `EISDIR` / `ENOENT` / … as an `io::Error`, by name.
fn errno_named(code: &str) -> io::Error {
    let raw = (1..140)
        .find(|&r| errno_info(r).is_some_and(|(c, _)| c == code))
        .unwrap_or(22);
    from_raw(raw)
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn str_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    cx.to_string(arg(args, i))
}

fn num_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Option<f64> {
    let v = arg(args, i);
    if v.is_undefined() || v.is_null() {
        return None;
    }
    cx.to_number(v).ok().filter(|n| n.is_finite())
}

/// A string argument's UTF-8 bytes, or a byte array's bytes.
fn data_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
    if cx.type_of(v) == "string" {
        Ok(cx.to_string(v)?.into_bytes())
    } else {
        Ok(read_bytes(cx, v))
    }
}

/// The `O_*` open flags, as this platform numbers them.
///
/// The access-mode, create, exclusive, truncate and append bits map onto
/// [`OpenOptions`]; the rest (`EXTRA`) go through to `open(2)` as raw flags
/// on Unix. Windows numbers the basic flags as its C runtime does and has
/// none of the extra ones, as in Node.
#[cfg(target_vendor = "apple")]
mod oflags {
    pub(super) const WRONLY: u32 = 1;
    pub(super) const RDWR: u32 = 2;
    pub(super) const APPEND: u32 = 0x8;
    pub(super) const CREAT: u32 = 0x200;
    pub(super) const TRUNC: u32 = 0x400;
    pub(super) const EXCL: u32 = 0x800;
    pub(super) const EXTRA: &[(&str, u32)] = &[
        ("O_NOCTTY", 0x20000),
        ("O_DIRECTORY", 0x100000),
        ("O_NOFOLLOW", 0x100),
        ("O_SYNC", 0x80),
        ("O_DSYNC", 0x400000),
        ("O_SYMLINK", 0x200000),
        ("O_NONBLOCK", 0x4),
    ];
}
#[cfg(windows)]
mod oflags {
    pub(super) const WRONLY: u32 = 1;
    pub(super) const RDWR: u32 = 2;
    pub(super) const APPEND: u32 = 0x8;
    pub(super) const CREAT: u32 = 0x100;
    pub(super) const TRUNC: u32 = 0x200;
    pub(super) const EXCL: u32 = 0x400;
    pub(super) const EXTRA: &[(&str, u32)] = &[];
}
#[cfg(not(any(target_vendor = "apple", windows)))]
mod oflags {
    pub(super) const WRONLY: u32 = 1;
    pub(super) const RDWR: u32 = 2;
    pub(super) const CREAT: u32 = 0o100;
    pub(super) const EXCL: u32 = 0o200;
    pub(super) const TRUNC: u32 = 0o1000;
    pub(super) const APPEND: u32 = 0o2000;
    /// Linux's generic numbering (x86, RISC-V, LoongArch, ...).
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    ))]
    pub(super) const EXTRA: &[(&str, u32)] = &[
        ("O_NOCTTY", 0o400),
        ("O_DIRECTORY", 0o200000),
        ("O_NOATIME", 0o1000000),
        ("O_NOFOLLOW", 0o400000),
        ("O_SYNC", 0o4010000),
        ("O_DSYNC", 0o10000),
        ("O_DIRECT", 0o40000),
        ("O_NONBLOCK", 0o4000),
    ];
    /// Linux on Arm swaps the directory, no-follow and direct bits.
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(target_arch = "aarch64", target_arch = "arm")
    ))]
    pub(super) const EXTRA: &[(&str, u32)] = &[
        ("O_NOCTTY", 0o400),
        ("O_DIRECTORY", 0o40000),
        ("O_NOATIME", 0o1000000),
        ("O_NOFOLLOW", 0o100000),
        ("O_SYNC", 0o4010000),
        ("O_DSYNC", 0o10000),
        ("O_DIRECT", 0o200000),
        ("O_NONBLOCK", 0o4000),
    ];
    /// Other Unix systems, and Linux on architectures numbered differently:
    /// only the basic flags.
    #[cfg(not(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "mips",
            target_arch = "mips64",
            target_arch = "sparc",
            target_arch = "sparc64"
        ))
    )))]
    pub(super) const EXTRA: &[(&str, u32)] = &[];
}

/// The basic `fs.constants` open flags (exported to JS as numbers); the
/// platform's extra ones are in [`open_flags`].
pub const OPEN_FLAGS: [(&str, u32); 7] = [
    ("O_RDONLY", 0),
    ("O_WRONLY", oflags::WRONLY),
    ("O_RDWR", oflags::RDWR),
    ("O_CREAT", oflags::CREAT),
    ("O_EXCL", oflags::EXCL),
    ("O_TRUNC", oflags::TRUNC),
    ("O_APPEND", oflags::APPEND),
];

/// Every `fs.constants` open flag on this platform, basic ones first.
pub fn open_flags() -> impl Iterator<Item = (&'static str, u32)> {
    OPEN_FLAGS.into_iter().chain(oflags::EXTRA.iter().copied())
}

/// `OpenOptions` for a Node flag (`"r"`, `"wx+"`, …, or an `O_*` number),
/// and whether it opens for reading and for writing (what the permission
/// model checks).
fn open_options(
    cx: &mut Ctx<'_>,
    flag: NanBox,
    mode: Option<u32>,
) -> Result<(OpenOptions, bool, bool), NanBox> {
    let mut o = OpenOptions::new();
    let (reads, writes);
    if cx.type_of(flag) == "number" {
        let f = cx.to_number(flag)? as u32;
        let acc = f & 3;
        reads = acc == 0 || acc == oflags::RDWR;
        writes = acc != 0;
        o.read(reads)
            .write(writes)
            .append(f & oflags::APPEND != 0)
            .truncate(f & oflags::TRUNC != 0);
        if f & oflags::CREAT != 0 {
            if f & oflags::EXCL != 0 {
                o.create_new(true);
            } else {
                o.create(true);
            }
        }
        // The platform's other known bits go to open(2) untouched.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let extra = oflags::EXTRA.iter().fold(0, |a, &(_, b)| a | b);
            if f & extra != 0 {
                o.custom_flags((f & extra) as i32);
            }
        }
    } else {
        let s = if flag.is_undefined() || flag.is_null() {
            "r".to_string()
        } else {
            cx.to_string(flag)?
        };
        let plus = s.contains('+');
        let excl = s.contains('x');
        let first = s.chars().next();
        reads = first == Some('r') || plus;
        writes = first != Some('r') || plus;
        match first {
            Some('r') => {
                o.read(true).write(plus);
            }
            Some('w') => {
                o.write(true).read(plus).truncate(true);
                if excl {
                    o.create_new(true);
                } else {
                    o.create(true);
                }
            }
            Some('a') => {
                o.append(true).read(plus);
                if excl {
                    o.create_new(true);
                } else {
                    o.create(true);
                }
            }
            _ => {
                let m = alloc::format!("The value \"{s}\" is invalid for option \"flags\"");
                let e = cx.type_error(&m);
                let c = cx.string("ERR_INVALID_ARG_VALUE");
                cx.set(e, "code", c);
                return Err(e);
            }
        }
    }
    #[cfg(unix)]
    if let Some(m) = mode {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(m);
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok((o, reads, writes))
}

/// libuv's `UV_DIRENT_*` type of a directory entry.
fn dirent_type(t: &fs::FileType) -> f64 {
    if t.is_file() {
        return 1.0;
    }
    if t.is_dir() {
        return 2.0;
    }
    if t.is_symlink() {
        return 3.0;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if t.is_fifo() {
            return 4.0;
        }
        if t.is_socket() {
            return 5.0;
        }
        if t.is_char_device() {
            return 6.0;
        }
        if t.is_block_device() {
            return 7.0;
        }
    }
    0.0
}

// ---------------------------------------------------------------- jobs
//
// Each file-system primitive is split in two: a *preparation* on the loop
// thread that reads its JavaScript arguments into plain Rust data, and a
// `Send` *job* that does the I/O and returns an [`Out`]. The synchronous form
// runs the job inline; the asynchronous form (`h.async.<name>(…, cb)`) runs
// it on the event loop's I/O pool and calls `cb(err, value)` on the loop
// thread when it completes, so timers and other JavaScript run meanwhile.

/// A raw `stat(2)` result, converted to JS on the loop thread.
#[derive(Clone)]
struct StatRaw {
    /// dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks.
    ints: [i128; 10],
    /// atime, mtime, ctime, birthtime as (seconds, nanoseconds).
    times: [(i64, i64); 4],
}

impl StatRaw {
    fn of(m: &fs::Metadata) -> Self {
        let split = |t: io::Result<SystemTime>| -> Option<(i64, i64)> {
            let d = t.ok()?.duration_since(UNIX_EPOCH).ok()?;
            Some((d.as_secs() as i64, i64::from(d.subsec_nanos())))
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ctime = (m.ctime(), m.ctime_nsec());
            Self {
                ints: [
                    i128::from(m.dev()),
                    i128::from(m.mode()),
                    i128::from(m.nlink()),
                    i128::from(m.uid()),
                    i128::from(m.gid()),
                    i128::from(m.rdev()),
                    i128::from(m.blksize()),
                    i128::from(m.ino()),
                    i128::from(m.size()),
                    i128::from(m.blocks()),
                ],
                times: [
                    (m.atime(), m.atime_nsec()),
                    (m.mtime(), m.mtime_nsec()),
                    ctime,
                    split(m.created()).unwrap_or(ctime),
                ],
            }
        }
        #[cfg(not(unix))]
        {
            let kind = if m.is_dir() {
                0o040_000
            } else if m.file_type().is_symlink() {
                0o120_000
            } else {
                0o100_000
            };
            let perm = if m.permissions().readonly() {
                0o444
            } else {
                0o666
            };
            let mtime = split(m.modified()).unwrap_or((0, 0));
            Self {
                ints: [
                    0,
                    kind | perm,
                    1,
                    0,
                    0,
                    0,
                    4096,
                    0,
                    i128::from(m.len()),
                    i128::from(m.len().div_ceil(512)),
                ],
                times: [
                    split(m.accessed()).unwrap_or(mtime),
                    mtime,
                    mtime,
                    split(m.created()).unwrap_or(mtime),
                ],
            }
        }
    }

    /// The `Stats` fields in the order the JS `Stats` constructor takes them
    /// (dev … blocks, then atimeMs, mtimeMs, ctimeMs, birthtimeMs) as
    /// numbers — or, for `bigint: true`, as decimal strings with the times
    /// in nanoseconds.
    fn to_js(&self, cx: &mut Ctx<'_>, bigint: bool) -> NanBox {
        let mut vals = Vec::with_capacity(14);
        for &n in &self.ints {
            vals.push(if bigint {
                cx.string(&n.to_string())
            } else {
                NanBox::number(n as f64)
            });
        }
        for &(s, ns) in &self.times {
            vals.push(if bigint {
                let total = i128::from(s) * 1_000_000_000 + i128::from(ns);
                cx.string(&total.to_string())
            } else {
                NanBox::number(s as f64 * 1000.0 + ns as f64 / 1e6)
            });
        }
        cx.new_array(vals)
    }
}

/// A Node-shaped error, built on the loop thread.
enum FsError {
    /// `CODE: description, syscall 'path' -> 'dest'`.
    Sys {
        e: io::Error,
        syscall: &'static str,
        path: Option<String>,
        dest: Option<String>,
    },
    /// `rm` of a directory without `recursive`.
    RmIsDir(String),
    /// A `cp` refusal (`ERR_FS_CP_*` / `ERR_FS_EISDIR`).
    Cp(CpError),
    /// The permission model's refusal (`ERR_ACCESS_DENIED`).
    Denied(permission::Denied),
}

/// What a job produces.
enum Out {
    Undef,
    Bool(bool),
    Num(f64),
    Str(String),
    Bytes(Vec<u8>),
    Stat(Box<StatRaw>, bool),
    Names(Vec<String>),
    /// `(name, UV_DIRENT_* type)` pairs.
    Ents(Vec<(String, f64)>),
    /// A freshly opened file, entered in the descriptor table on the loop
    /// thread.
    Opened(File),
    /// A freshly opened directory stream (`opendir`), entered in the
    /// directory table on the loop thread. Boxed: `ReadDir` is over 600
    /// bytes on Windows.
    DirOpened(Box<fs::ReadDir>),
    /// A recursive listing: `(name, UV_DIRENT_* type, parent path, path
    /// relative to the root)`.
    Tree(Vec<(String, f64, String, String)>),
    /// `cp`'s walk for a JS `filter`: `(relative key, src, dest, is dir)`.
    CpList(Vec<(String, String, String, bool)>),
    Err(FsError),
}

fn sys(e: io::Error, syscall: &'static str, path: Option<&str>, dest: Option<&str>) -> Out {
    Out::Err(FsError::Sys {
        e,
        syscall,
        path: path.map(str::to_string),
        dest: dest.map(str::to_string),
    })
}

/// `Ok(v)` to `v`, an `io::Error` to a `syscall` error on `path`.
fn done(r: io::Result<Out>, syscall: &'static str, path: &str) -> Out {
    r.unwrap_or_else(|e| sys(e, syscall, Some(path), None))
}

type Job = Box<dyn FnOnce() -> Out + Send>;

/// A primitive's preparation: arguments in, job out (or a synchronous
/// argument error).
type Prep = fn(&mut Ctx<'_>, &[NanBox]) -> Result<Job, NanBox>;

fn job(f: impl FnOnce() -> Out + Send + 'static) -> Result<Job, NanBox> {
    Ok(Box::new(f))
}

/// A permission-model check: reading `p`.
fn rd(p: &str) -> (Access, &str) {
    (Access::Read, p)
}

/// A permission-model check: writing `p`.
fn wr(p: &str) -> (Access, &str) {
    (Access::Write, p)
}

/// Ends a primitive's preparation with a job failing with the permission
/// model's refusal of the first of the checks ([`rd`] / [`wr`]), when it
/// refuses one: the operation's own error (see the module docs). With the
/// model off, one atomic load.
macro_rules! refuse {
    ($($check:expr),+ $(,)?) => {
        if let Some(d) = permission::fs_refusal(&[$($check),+]) {
            return job(move || Out::Err(FsError::Denied(d)));
        }
    };
}

/// Builds the JavaScript value (or error) of a job's result.
fn out_to_js(cx: &mut Ctx<'_>, out: Out) -> Result<NanBox, NanBox> {
    match out {
        Out::Undef => Ok(NanBox::undefined()),
        Out::Bool(b) => Ok(NanBox::boolean(b)),
        Out::Num(n) => Ok(NanBox::number(n)),
        Out::Str(s) => Ok(cx.string(&s)),
        Out::Bytes(b) => make_buffer(cx, b),
        Out::Stat(s, bigint) => Ok(s.to_js(cx, bigint)),
        Out::Names(v) => {
            let vals = v.iter().map(|n| cx.string(n)).collect();
            Ok(cx.new_array(vals))
        }
        Out::Ents(v) => {
            let vals = v
                .iter()
                .map(|(n, t)| {
                    let name = cx.string(n);
                    cx.new_array(alloc::vec![name, NanBox::number(*t)])
                })
                .collect();
            Ok(cx.new_array(vals))
        }
        Out::Opened(f) => {
            let fd = FDS.with(|t| {
                let mut t = t.borrow_mut();
                let fd = t.next;
                t.next += 1;
                t.files.insert(fd, Arc::new(f));
                fd
            });
            Ok(NanBox::number(f64::from(fd)))
        }
        Out::Err(FsError::Sys {
            e,
            syscall,
            path,
            dest,
        }) => Err(sys_error(cx, &e, syscall, path.as_deref(), dest.as_deref())),
        Out::DirOpened(rd) => {
            let id = DIRS.with(|t| {
                let mut t = t.borrow_mut();
                t.next += 1;
                let id = t.next;
                t.dirs.insert(id, Arc::new(std::sync::Mutex::new(*rd)));
                id
            });
            Ok(NanBox::number(f64::from(id)))
        }
        Out::Tree(v) => {
            let vals = v
                .iter()
                .map(|(n, t, parent, rel)| {
                    let name = cx.string(n);
                    let parent = cx.string(parent);
                    let rel = cx.string(rel);
                    cx.new_array(alloc::vec![name, NanBox::number(*t), parent, rel])
                })
                .collect();
            Ok(cx.new_array(vals))
        }
        Out::CpList(v) => {
            let vals = v
                .iter()
                .map(|(key, s, d, dir)| {
                    let key = cx.string(key);
                    let s = cx.string(s);
                    let d = cx.string(d);
                    cx.new_array(alloc::vec![key, s, d, NanBox::boolean(*dir)])
                })
                .collect();
            Ok(cx.new_array(vals))
        }
        Out::Err(FsError::Cp(e)) => Err(e.to_js(cx)),
        Out::Err(FsError::Denied(d)) => Err(d.to_js(cx)),
        Out::Err(FsError::RmIsDir(p)) => {
            let msg =
                alloc::format!("Path is a directory: rm returned EISDIR (is a directory) {p}");
            let err = cx.error(&msg);
            let name = cx.string("SystemError");
            cx.set(err, "name", name);
            let c = cx.string("ERR_FS_EISDIR");
            cx.set(err, "code", c);
            cx.set(err, "errno", NanBox::number(21.0));
            let s = cx.string("rm");
            cx.set(err, "syscall", s);
            let pv = cx.string(&p);
            cx.set(err, "path", pv);
            Err(err)
        }
    }
}

/// The open file descriptors (`fs.openSync`); 0–2 are the process stdio.
/// Shared by `Arc` so a job on the pool can use a file while the table
/// stays on the loop thread.
struct Fds {
    next: i32,
    files: HashMap<i32, Arc<File>>,
}

std::thread_local! {
    static FDS: RefCell<Fds> = RefCell::new(Fds {
        next: 3,
        files: HashMap::new(),
    });
}

fn fd_arg(cx: &mut Ctx<'_>, args: &[NanBox]) -> i32 {
    num_arg(cx, args, 0).map_or(-1, |n| n as i32)
}

fn file_of(fd: i32) -> Option<Arc<File>> {
    FDS.with(|t| t.borrow().files.get(&fd).cloned())
}

fn bad_fd(syscall: &'static str) -> Out {
    sys(errno_named("EBADF"), syscall, None, None)
}

fn p_read_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    let text = cx.to_boolean(arg(args, 1));
    job(move || {
        let res = File::open(&p).and_then(|mut f| {
            let mut v = Vec::new();
            f.read_to_end(&mut v).map(|_| v)
        });
        match res {
            Ok(bytes) if text => match String::from_utf8(bytes) {
                Ok(s) => Out::Str(s),
                Err(e) => Out::Str(String::from_utf8_lossy(e.as_bytes()).into_owned()),
            },
            Ok(bytes) => Out::Bytes(bytes),
            Err(e) if e.raw_os_error() == Some(21) || e.kind() == io::ErrorKind::IsADirectory => {
                sys(e, "read", None, None)
            }
            Err(e) => sys(e, "open", Some(&p), None),
        }
    })
}

fn p_write_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let data = data_arg(cx, arg(args, 1))?;
    let mode = num_arg(cx, args, 3).map(|m| m as u32);
    let (o, reads, writes) = open_options(cx, arg(args, 2), mode)?;
    if reads {
        refuse!(rd(&p));
    }
    if writes {
        refuse!(wr(&p));
    }
    job(move || match o.open(&p) {
        Ok(mut f) => match f.write_all(&data) {
            Ok(()) => Out::Undef,
            Err(e) => sys(e, "write", None, None),
        },
        Err(e) => sys(e, "open", Some(&p), None),
    })
}

fn p_stat(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    let follow = cx.to_boolean(arg(args, 1));
    let quiet = cx.to_boolean(arg(args, 2));
    let bigint = cx.to_boolean(arg(args, 3));
    job(move || {
        let m = if follow {
            fs::metadata(&p)
        } else {
            fs::symlink_metadata(&p)
        };
        match m {
            Ok(m) => Out::Stat(Box::new(StatRaw::of(&m)), bigint),
            // `throwIfNoEntry: false` — `undefined` instead of ENOENT.
            Err(e) if e.kind() == io::ErrorKind::NotFound && quiet => Out::Undef,
            Err(e) => sys(e, if follow { "stat" } else { "lstat" }, Some(&p), None),
        }
    })
}

fn p_readdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    let types = cx.to_boolean(arg(args, 1));
    job(move || {
        let rd = match fs::read_dir(&p) {
            Ok(rd) => rd,
            Err(e) => return sys(e, "scandir", Some(&p), None),
        };
        let mut names = Vec::new();
        let mut ents = Vec::new();
        for ent in rd {
            let ent = match ent {
                Ok(ent) => ent,
                Err(e) => return sys(e, "scandir", Some(&p), None),
            };
            let name = ent.file_name().to_string_lossy().into_owned();
            if types {
                let t = ent.file_type().map_or(0.0, |t| dirent_type(&t));
                ents.push((name, t));
            } else {
                names.push(name);
            }
        }
        // In byte order, as libuv's scandir sorts them for Node.
        if types {
            ents.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            Out::Ents(ents)
        } else {
            names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            Out::Names(names)
        }
    })
}

fn p_mkdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[wr(&p)])?;
    let recursive = cx.to_boolean(arg(args, 1));
    let mode = num_arg(cx, args, 2).map_or(0o777, |m| m as u32);
    job(move || {
        let mut b = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        if !recursive {
            return done(b.create(&p).map(|()| Out::Undef), "mkdir", &p);
        }
        // The first directory that did not exist yet (what Node returns).
        let path = Path::new(&p);
        let mut first = None;
        let mut cur = Some(path);
        while let Some(c) = cur {
            if c.as_os_str().is_empty() || c.exists() {
                break;
            }
            first = Some(c);
            cur = c.parent();
        }
        if let Some(c) = cur
            && !c.as_os_str().is_empty()
            && !c.is_dir()
        {
            return sys(errno_named("ENOTDIR"), "mkdir", Some(&p), None);
        }
        b.recursive(true);
        match b.create(path) {
            Ok(()) => first.map_or(Out::Undef, |f| Out::Str(f.to_string_lossy().into_owned())),
            Err(e) => sys(e, "mkdir", Some(&p), None),
        }
    })
}

fn p_rmdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let recursive = cx.to_boolean(arg(args, 1));
    if recursive {
        refuse!(rd(&p));
    }
    permission::check_fs(cx, &[wr(&p)])?;
    job(move || {
        let r = if recursive {
            fs::remove_dir_all(&p)
        } else {
            fs::remove_dir(&p)
        };
        done(r.map(|()| Out::Undef), "rmdir", &p)
    })
}

fn p_rm(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p), wr(&p));
    let recursive = cx.to_boolean(arg(args, 1));
    let force = cx.to_boolean(arg(args, 2));
    job(move || {
        let m = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound && force => return Out::Undef,
            Err(e) => return sys(e, "lstat", Some(&p), None),
        };
        let r = if m.is_dir() {
            if !recursive {
                return Out::Err(FsError::RmIsDir(p));
            }
            fs::remove_dir_all(&p)
        } else {
            fs::remove_file(&p)
        };
        done(r.map(|()| Out::Undef), "rm", &p)
    })
}

fn p_unlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(wr(&p));
    // `remove_file` on a directory reports EISDIR on Linux; Node's unlink
    // says EISDIR too (libuv maps the EISDIR of unlink(2)).
    job(move || done(fs::remove_file(&p).map(|()| Out::Undef), "unlink", &p))
}

fn p_rename(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    refuse!(rd(&a), wr(&a), wr(&b));
    job(move || match fs::rename(&a, &b) {
        Ok(()) => Out::Undef,
        Err(e) => sys(e, "rename", Some(&a), Some(&b)),
    })
}

fn p_copy_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    refuse!(rd(&a), wr(&b));
    let excl = num_arg(cx, args, 2).is_some_and(|f| (f as u32) & 1 != 0);
    job(move || {
        if excl && fs::symlink_metadata(&b).is_ok() {
            return sys(errno_named("EEXIST"), "copyfile", Some(&a), Some(&b));
        }
        match fs::copy(&a, &b) {
            Ok(_) => Out::Undef,
            Err(e) => sys(e, "copyfile", Some(&a), Some(&b)),
        }
    })
}

fn p_realpath(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    job(move || {
        let r = fs::canonicalize(&p)
            .map(|r| Out::Str(super::winpath::strip_verbatim(&r.to_string_lossy())));
        done(r, "realpath", &p)
    })
}

fn p_access(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    // (Whatever the mode asks: Node checks reading.)
    refuse!(rd(&p));
    let mode = num_arg(cx, args, 1).map_or(0, |m| m as u32);
    job(move || {
        let m = match fs::metadata(&p) {
            Ok(m) => m,
            Err(e) => return sys(e, "access", Some(&p), None),
        };
        // An approximation of access(2) from the permission bits (any of
        // user/group/other), since there is no portable way to ask the kernel.
        #[cfg(unix)]
        let ok = {
            use std::os::unix::fs::PermissionsExt;
            let bits = m.permissions().mode();
            (mode & 4 == 0 || bits & 0o444 != 0)
                && (mode & 2 == 0 || bits & 0o222 != 0)
                && (mode & 1 == 0 || bits & 0o111 != 0)
        };
        #[cfg(not(unix))]
        let ok = mode & 2 == 0 || !m.permissions().readonly();
        if ok {
            Out::Undef
        } else {
            sys(errno_named("EACCES"), "access", Some(&p), None)
        }
    })
}

fn p_exists(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    job(move || Out::Bool(fs::metadata(p).is_ok()))
}

fn p_readlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[rd(&p)])?;
    job(move || {
        let r = fs::read_link(&p).map(|r| Out::Str(r.to_string_lossy().into_owned()));
        done(r, "readlink", &p)
    })
}

fn p_symlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let target = str_arg(cx, args, 0)?;
    let p = str_arg(cx, args, 1)?;
    if let Some(d) = permission::symlink_target_refusal(&target) {
        return job(move || Out::Err(FsError::Denied(d)));
    }
    permission::check_fs(cx, &[rd(&target), wr(&target), wr(&p)])?;
    job(move || {
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(&target, &p);
        #[cfg(not(unix))]
        let r: io::Result<()> = Err(io::Error::from(io::ErrorKind::Unsupported));
        match r {
            Ok(()) => Out::Undef,
            Err(e) => sys(e, "symlink", Some(&target), Some(&p)),
        }
    })
}

fn p_link(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    refuse!(rd(&a), wr(&a), wr(&b));
    job(move || match fs::hard_link(&a, &b) {
        Ok(()) => Out::Undef,
        Err(e) => sys(e, "link", Some(&a), Some(&b)),
    })
}

fn p_chmod(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[wr(&p)])?;
    let mode = num_arg(cx, args, 1).map_or(0o644, |m| m as u32);
    job(move || {
        #[cfg(unix)]
        let r = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(mode))
        };
        #[cfg(not(unix))]
        let r = fs::metadata(&p).and_then(|m| {
            let mut perm = m.permissions();
            perm.set_readonly(mode & 0o200 == 0);
            fs::set_permissions(&p, perm)
        });
        done(r.map(|()| Out::Undef), "chmod", &p)
    })
}

fn p_truncate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p), wr(&p));
    let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as u64);
    job(move || {
        let r = OpenOptions::new()
            .write(true)
            .open(&p)
            .and_then(|f| f.set_len(len));
        done(r.map(|()| Out::Undef), "open", &p)
    })
}

fn p_utimes(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[wr(&p)])?;
    let at = |s: Option<f64>| {
        let s = s.unwrap_or(0.0).max(0.0);
        UNIX_EPOCH + core::time::Duration::from_secs_f64(s)
    };
    let atime = at(num_arg(cx, args, 1));
    let mtime = at(num_arg(cx, args, 2));
    // `lutimes`: a symbolic link's own times cannot be set through the
    // standard library, so a link reports ENOSYS.
    let no_follow = cx.to_boolean(arg(args, 3));
    job(move || {
        if no_follow && fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return sys(errno_named("ENOSYS"), "lutime", Some(&p), None);
        }
        let times = fs::FileTimes::new().set_accessed(atime).set_modified(mtime);
        let r = OpenOptions::new()
            .write(true)
            .open(&p)
            .or_else(|_| File::open(&p))
            .and_then(|f| f.set_times(times));
        let syscall = if no_follow { "lutime" } else { "utime" };
        done(r.map(|()| Out::Undef), syscall, &p)
    })
}

/// Unpredictable bytes for `mkdtemp` names: the OS CSPRNG when the crypto
/// stack is built in, else SipHash keyed by `std`'s per-process random seed
/// (itself drawn from the OS) over a counter.
fn temp_name_entropy(dst: &mut [u8]) {
    #[cfg(feature = "crypto")]
    {
        use purecrypto::rng::{OsRng, RngCore};
        OsRng.fill_bytes(dst);
    }
    #[cfg(not(feature = "crypto"))]
    {
        use core::hash::{BuildHasher, Hasher};
        use core::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let keyed = std::collections::hash_map::RandomState::new();
        for chunk in dst.chunks_mut(8) {
            let mut h = keyed.build_hasher();
            h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
            let bytes = h.finish().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

fn p_mkdtemp(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let prefix = str_arg(cx, args, 0)?;
    // (What Node checks: the template.)
    refuse!(wr(&alloc::format!("{prefix}XXXXXX")));
    job(move || {
        // Owner-only, as mkdtemp(3) creates it: the directory is private until
        // its creator widens it.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..100 {
            let mut name = prefix.clone();
            let mut pushed = 0;
            while pushed < 6 {
                let mut raw = [0u8; 16];
                temp_name_entropy(&mut raw);
                // Rejection sampling keeps the 62 characters equally likely.
                for &b in raw.iter().filter(|&&b| usize::from(b) < CHARS.len() * 4) {
                    if pushed == 6 {
                        break;
                    }
                    name.push(CHARS[usize::from(b) % CHARS.len()] as char);
                    pushed += 1;
                }
            }
            // `create_dir` fails with EEXIST rather than reusing a directory
            // that is already there (someone else's, or a planted one).
            match builder.create(&name) {
                Ok(()) => return Out::Str(name),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    let shown = alloc::format!("{prefix}XXXXXX");
                    return sys(e, "mkdtemp", Some(&shown), None);
                }
            }
        }
        sys(errno_named("EEXIST"), "mkdtemp", Some(&prefix), None)
    })
}

fn p_open(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let mode = num_arg(cx, args, 2).map(|m| m as u32);
    let (o, reads, writes) = open_options(cx, arg(args, 1), mode)?;
    if reads {
        refuse!(rd(&p));
    }
    if writes {
        refuse!(wr(&p));
    }
    job(move || match o.open(&p) {
        Ok(f) => Out::Opened(f),
        Err(e) => sys(e, "open", Some(&p), None),
    })
}

fn p_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    // Out of the table now; the file itself closes when the last job using
    // it lets go.
    let known = (0..3).contains(&fd) || FDS.with(|t| t.borrow_mut().files.remove(&fd)).is_some();
    job(move || if known { Out::Undef } else { bad_fd("close") })
}

fn p_read(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as usize);
    let pos = num_arg(cx, args, 2).filter(|&p| p >= 0.0).map(|p| p as u64);
    let file = file_of(fd);
    job(move || {
        let mut buf = alloc::vec![0u8; len];
        let n = if fd == 0 {
            io::stdin().read(&mut buf)
        } else {
            let Some(f) = file else {
                return bad_fd("read");
            };
            read_at(&f, &mut buf, pos)
        };
        match n {
            Ok(n) => {
                buf.truncate(n);
                Out::Bytes(buf)
            }
            Err(e) => sys(e, "read", None, None),
        }
    })
}

fn p_write(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let data = data_arg(cx, arg(args, 1))?;
    let pos = num_arg(cx, args, 2).filter(|&p| p >= 0.0).map(|p| p as u64);
    let n = data.len() as f64;
    match fd {
        // The process stdio: written now, in program order.
        1 => {
            write_stdout(cx, &data);
            return job(move || Out::Num(n));
        }
        2 => {
            write_stderr(cx, &data);
            return job(move || Out::Num(n));
        }
        _ => {}
    }
    let file = file_of(fd);
    job(move || {
        let Some(f) = file else {
            return bad_fd("write");
        };
        match write_at(&f, &data, pos) {
            Ok(()) => Out::Num(n),
            Err(e) => sys(e, "write", None, None),
        }
    })
}

fn p_fstat(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let bigint = cx.to_boolean(arg(args, 1));
    let file = file_of(fd);
    job(move || match file.map(|f| f.metadata()) {
        Some(Ok(m)) => Out::Stat(Box::new(StatRaw::of(&m)), bigint),
        Some(Err(e)) => sys(e, "fstat", None, None),
        None => bad_fd("fstat"),
    })
}

fn p_ftruncate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as u64);
    let file = file_of(fd);
    job(move || match file.map(|f| f.set_len(len)) {
        Some(Ok(())) => Out::Undef,
        Some(Err(e)) => sys(e, "ftruncate", None, None),
        None => bad_fd("ftruncate"),
    })
}

fn p_fsync(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let file = file_of(fd);
    job(move || match file.map(|f| f.sync_all()) {
        Some(Ok(())) => Out::Undef,
        Some(Err(e)) => sys(e, "fsync", None, None),
        None => bad_fd("fsync"),
    })
}

/// A `uid` / `gid` argument: `-1` (or anything out of range) leaves the id
/// unchanged.
fn id_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Option<u32> {
    num_arg(cx, args, i)
        .filter(|&n| (0.0..=f64::from(u32::MAX - 1)).contains(&n))
        .map(|n| n as u32)
}

/// `chown(path, uid, gid, follow)`: `follow` false is `lchown`. Windows has
/// no owners to change, and (as there in Node) it succeeds doing nothing.
fn p_chown(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(wr(&p));
    let uid = id_arg(cx, args, 1);
    let gid = id_arg(cx, args, 2);
    let follow = cx.to_boolean(arg(args, 3));
    job(move || {
        #[cfg(unix)]
        let r = if follow {
            std::os::unix::fs::chown(&p, uid, gid)
        } else {
            std::os::unix::fs::lchown(&p, uid, gid)
        };
        #[cfg(not(unix))]
        let r = {
            let _ = (uid, gid);
            fs::symlink_metadata(&p).map(|_| ())
        };
        done(
            r.map(|()| Out::Undef),
            if follow { "chown" } else { "lchown" },
            &p,
        )
    })
}

/// `fchown(fd, uid, gid)`.
fn p_fchown(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let uid = id_arg(cx, args, 1);
    let gid = id_arg(cx, args, 2);
    let file = file_of(fd);
    job(move || {
        let Some(f) = file else {
            return bad_fd("fchown");
        };
        #[cfg(unix)]
        let r = std::os::unix::fs::fchown(&*f, uid, gid);
        #[cfg(not(unix))]
        let r = {
            let _ = (uid, gid);
            f.metadata().map(|_| ())
        };
        match r {
            Ok(()) => Out::Undef,
            Err(e) => sys(e, "fchown", None, None),
        }
    })
}

/// `fchmod(fd, mode)`.
fn p_fchmod(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let mode = num_arg(cx, args, 1).map_or(0o644, |m| m as u32);
    let file = file_of(fd);
    job(move || {
        let Some(f) = file else {
            return bad_fd("fchmod");
        };
        #[cfg(unix)]
        let r = {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(mode))
        };
        #[cfg(not(unix))]
        let r = f.metadata().and_then(|m| {
            let mut perm = m.permissions();
            perm.set_readonly(mode & 0o200 == 0);
            f.set_permissions(perm)
        });
        match r {
            Ok(()) => Out::Undef,
            Err(e) => sys(e, "fchmod", None, None),
        }
    })
}

/// `futimes(fd, atime, mtime)`, the times in seconds.
fn p_futimes(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let fd = fd_arg(cx, args);
    let at = |s: Option<f64>| {
        let s = s.unwrap_or(0.0).max(0.0);
        UNIX_EPOCH + core::time::Duration::from_secs_f64(s)
    };
    let atime = at(num_arg(cx, args, 1));
    let mtime = at(num_arg(cx, args, 2));
    let file = file_of(fd);
    job(move || {
        let Some(f) = file else {
            return bad_fd("futime");
        };
        let times = fs::FileTimes::new().set_accessed(atime).set_modified(mtime);
        match f.set_times(times) {
            Ok(()) => Out::Undef,
            Err(e) => sys(e, "futime", None, None),
        }
    })
}

// ------------------------------------------------- recursive readdir

/// `readdirTree(path)` — the recursive `readdir` in one job: breadth-first,
/// each directory's entries in byte order (as Node lists them), symlinks not
/// followed. Each entry is `[name, type, parentPath, relativePath]`.
fn p_readdir_tree(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    job(move || {
        let mut out = Vec::new();
        let mut queue = alloc::collections::VecDeque::new();
        queue.push_back((PathBuf::from(&p), p.clone(), String::new()));
        while let Some((dir, parent, prefix)) = queue.pop_front() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) => return sys(e, "scandir", Some(&parent), None),
            };
            let mut ents = Vec::new();
            for ent in rd {
                match ent {
                    Ok(ent) => {
                        let t = ent.file_type().map_or(0.0, |t| dirent_type(&t));
                        ents.push((ent.file_name().to_string_lossy().into_owned(), t));
                    }
                    Err(e) => return sys(e, "scandir", Some(&parent), None),
                }
            }
            ents.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            for (name, t) in ents {
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    path_str(&Path::new(&prefix).join(&name))
                };
                if t == 2.0 {
                    let sub = dir.join(&name);
                    let shown = path_str(&sub);
                    queue.push_back((sub, shown, rel.clone()));
                }
                out.push((name, t, parent.clone(), rel));
            }
        }
        Out::Tree(out)
    })
}

// ------------------------------------------------------------------- cp

/// Why `cp` refused.
#[derive(Clone, Copy)]
enum CpKind {
    /// A directory without `recursive`.
    IsDir,
    /// `src` and `dest` are the same file.
    Same,
    /// `dest` is inside the directory `src`.
    SubdirOfSelf,
    /// A directory onto a non-directory.
    DirToNonDir,
    /// A non-directory onto a directory.
    NonDirToDir,
    /// `dest` exists (`force: false`, `errorOnExist: true`).
    Exists,
    /// A FIFO, socket or device.
    Unknown,
}

/// A `cp` refusal, shaped on the loop thread. The synchronous form words
/// its messages as Node 22's native `cpSync` does; the callback / promise
/// forms throw Node's `SystemError`s (`… : cp returned EINVAL (…) path`).
struct CpError {
    kind: CpKind,
    src: String,
    dest: String,
    sync: bool,
}

impl CpError {
    fn to_js(&self, cx: &mut Ctx<'_>) -> NanBox {
        let (src, dest) = (&self.src, &self.dest);
        let sep = std::path::MAIN_SEPARATOR;
        // (code, description, errno name, errno, detail, path, sync message)
        let (code, desc, ename, errno, detail, path, native) = match self.kind {
            CpKind::IsDir => (
                "ERR_FS_EISDIR",
                "Path is a directory",
                "EISDIR",
                21,
                alloc::format!("{src} is a directory (not copied)"),
                src,
                alloc::format!("Recursive option not enabled, cannot copy a directory: {src}{sep}"),
            ),
            CpKind::Same => (
                "ERR_FS_CP_EINVAL",
                "Invalid src or dest",
                "EINVAL",
                22,
                "src and dest cannot be the same".to_string(),
                dest,
                alloc::format!("src and dest cannot be the same {dest}"),
            ),
            CpKind::SubdirOfSelf => (
                "ERR_FS_CP_EINVAL",
                "Invalid src or dest",
                "EINVAL",
                22,
                alloc::format!("cannot copy {src} to a subdirectory of self {dest}"),
                dest,
                alloc::format!("Cannot copy {src}{sep} to a subdirectory of self {dest}"),
            ),
            CpKind::DirToNonDir => (
                "ERR_FS_CP_DIR_TO_NON_DIR",
                "Cannot overwrite non-directory with directory",
                "EISDIR",
                21,
                alloc::format!("cannot overwrite non-directory {dest} with directory {src}"),
                dest,
                alloc::format!("Cannot overwrite non-directory {src} with directory {dest}"),
            ),
            CpKind::NonDirToDir => (
                "ERR_FS_CP_NON_DIR_TO_DIR",
                "Cannot overwrite directory with non-directory",
                "ENOTDIR",
                20,
                alloc::format!("cannot overwrite directory {dest} with non-directory {src}"),
                dest,
                alloc::format!("Cannot overwrite directory {dest} with non-directory {src}"),
            ),
            CpKind::Exists => (
                "ERR_FS_CP_EEXIST",
                "Target already exists",
                "EEXIST",
                17,
                alloc::format!("{dest} already exists"),
                dest,
                String::new(),
            ),
            CpKind::Unknown => (
                "ERR_FS_CP_UNKNOWN",
                "Invalid src or dest",
                "EINVAL",
                22,
                alloc::format!("cannot copy an unknown file type {dest}"),
                dest,
                alloc::format!("Cannot copy an unknown file type: {dest}"),
            ),
        };
        let c = cx.string(code);
        if self.sync && !native.is_empty() {
            let err = cx.error(&native);
            cx.set(err, "code", c);
            return err;
        }
        let err = cx.error(&alloc::format!(
            "{desc}: cp returned {ename} ({detail}) {path}"
        ));
        let name = cx.string("SystemError");
        cx.set(err, "name", name);
        cx.set(err, "code", c);
        let info = cx.new_object();
        let ev = cx.string(ename);
        cx.set(info, "code", ev);
        let dv = cx.string(&detail);
        cx.set(info, "message", dv);
        let pv = cx.string(path);
        cx.set(info, "path", pv);
        let sv = cx.string("cp");
        cx.set(info, "syscall", sv);
        cx.set(info, "errno", NanBox::number(f64::from(errno)));
        cx.set(err, "info", info);
        cx.set(err, "errno", NanBox::number(f64::from(errno)));
        cx.set(err, "syscall", sv);
        cx.set(err, "path", pv);
        err
    }
}

/// `cp`'s options.
struct CpOpts {
    recursive: bool,
    force: bool,
    error_on_exist: bool,
    dereference: bool,
    preserve_timestamps: bool,
    verbatim_symlinks: bool,
    sync: bool,
    /// Entries a JS `filter` rejected, by key (`a/b`, relative to `src`;
    /// `""` is `src` itself).
    skip: std::collections::HashSet<String>,
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn cp_meta(p: &Path, deref: bool) -> io::Result<fs::Metadata> {
    if deref {
        fs::metadata(p)
    } else {
        fs::symlink_metadata(p)
    }
}

/// Whether `a` (at `pa`) and `b` (at `pb`) are the same file.
fn same_file(a: &fs::Metadata, b: &fs::Metadata, pa: &Path, pb: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = (pa, pb);
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        matches!((fs::canonicalize(pa), fs::canonicalize(pb)), (Ok(x), Ok(y)) if x == y)
    }
}

/// `cp(src, dest)`: the whole copy as one job — the checks Node makes up
/// front, then the walk.
fn cp_run(src: &str, dest: &str, o: &CpOpts) -> Out {
    let (sp, dp) = (Path::new(src), Path::new(dest));
    let refuse = |kind| {
        Out::Err(FsError::Cp(CpError {
            kind,
            src: src.to_string(),
            dest: dest.to_string(),
            sync: o.sync,
        }))
    };
    if o.skip.contains("") {
        return Out::Undef;
    }
    let sm = match cp_meta(sp, o.dereference) {
        Ok(m) => m,
        Err(e) => {
            let call = if o.dereference { "stat" } else { "lstat" };
            return sys(e, call, Some(src), None);
        }
    };
    if let Ok(dm) = cp_meta(dp, o.dereference) {
        if same_file(&sm, &dm, sp, dp) {
            return refuse(CpKind::Same);
        }
        if sm.is_dir() && !dm.is_dir() {
            return refuse(CpKind::DirToNonDir);
        }
        if !sm.is_dir() && dm.is_dir() {
            return refuse(CpKind::NonDirToDir);
        }
    }
    if sm.is_dir() {
        if let (Ok(a), Ok(b)) = (std::path::absolute(sp), std::path::absolute(dp))
            && b != a
            && b.starts_with(&a)
        {
            return refuse(CpKind::SubdirOfSelf);
        }
        if !o.recursive {
            return refuse(CpKind::IsDir);
        }
    }
    // The destination's parent comes into being as needed.
    if let Some(parent) = dp.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return sys(e, "mkdir", Some(&path_str(parent)), None);
    }
    match cp_entry(sp, dp, &sm, "", o) {
        Ok(()) => Out::Undef,
        Err(out) => out,
    }
}

/// Copies one entry (a directory with everything under it).
fn cp_entry(src: &Path, dest: &Path, sm: &fs::Metadata, key: &str, o: &CpOpts) -> Result<(), Out> {
    if !key.is_empty() && o.skip.contains(key) {
        return Ok(());
    }
    let refuse = |kind| {
        Out::Err(FsError::Cp(CpError {
            kind,
            src: path_str(src),
            dest: path_str(dest),
            sync: o.sync,
        }))
    };
    let stat_call = if o.dereference { "stat" } else { "lstat" };
    let ft = sm.file_type();
    let dm = fs::symlink_metadata(dest).ok();
    if ft.is_dir() {
        let created = match &dm {
            None => {
                fs::create_dir(dest).map_err(|e| sys(e, "mkdir", Some(&path_str(dest)), None))?;
                true
            }
            Some(d) if d.is_dir() => false,
            Some(_) => return Err(refuse(CpKind::DirToNonDir)),
        };
        let rd = fs::read_dir(src).map_err(|e| sys(e, "opendir", Some(&path_str(src)), None))?;
        for ent in rd {
            let ent = ent.map_err(|e| sys(e, "readdir", Some(&path_str(src)), None))?;
            let name = ent.file_name();
            let (s, d) = (src.join(&name), dest.join(&name));
            let m = cp_meta(&s, o.dereference)
                .map_err(|e| sys(e, stat_call, Some(&path_str(&s)), None))?;
            let child = if key.is_empty() {
                name.to_string_lossy().into_owned()
            } else {
                alloc::format!("{key}/{}", name.to_string_lossy())
            };
            cp_entry(&s, &d, &m, &child, o)?;
        }
        if created {
            let _ = fs::set_permissions(dest, sm.permissions());
        }
        return Ok(());
    }
    if let Some(d) = &dm {
        if d.is_dir() {
            return Err(refuse(CpKind::NonDirToDir));
        }
        if !ft.is_symlink() && !o.force {
            return if o.error_on_exist {
                Err(refuse(CpKind::Exists))
            } else {
                Ok(())
            };
        }
        fs::remove_file(dest).map_err(|e| sys(e, "unlink", Some(&path_str(dest)), None))?;
    }
    if ft.is_symlink() {
        let mut target =
            fs::read_link(src).map_err(|e| sys(e, "readlink", Some(&path_str(src)), None))?;
        if !o.verbatim_symlinks && target.is_relative() {
            let base = src.parent().unwrap_or(Path::new("."));
            target = std::path::absolute(base.join(&target)).unwrap_or(target);
        }
        #[cfg(unix)]
        let r = std::os::unix::fs::symlink(&target, dest);
        #[cfg(windows)]
        let r = if fs::metadata(src).is_ok_and(|m| m.is_dir()) {
            std::os::windows::fs::symlink_dir(&target, dest)
        } else {
            std::os::windows::fs::symlink_file(&target, dest)
        };
        #[cfg(not(any(unix, windows)))]
        let r: io::Result<()> = Err(io::Error::from(io::ErrorKind::Unsupported));
        return r.map_err(|e| {
            sys(
                e,
                "symlink",
                Some(&path_str(&target)),
                Some(&path_str(dest)),
            )
        });
    }
    if !ft.is_file() {
        return Err(refuse(CpKind::Unknown));
    }
    fs::copy(src, dest)
        .map_err(|e| sys(e, "copyfile", Some(&path_str(src)), Some(&path_str(dest))))?;
    if o.preserve_timestamps {
        let mut times = fs::FileTimes::new();
        if let Ok(a) = sm.accessed() {
            times = times.set_accessed(a);
        }
        if let Ok(m) = sm.modified() {
            times = times.set_modified(m);
        }
        let r = OpenOptions::new()
            .write(true)
            .open(dest)
            .and_then(|f| f.set_times(times));
        r.map_err(|e| sys(e, "utime", Some(&path_str(dest)), None))?;
    }
    Ok(())
}

/// `cp(src, dest, recursive, force, errorOnExist, dereference,
/// preserveTimestamps, verbatimSymlinks, sync, skip)`.
fn p_cp(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let src = str_arg(cx, args, 0)?;
    let dest = str_arg(cx, args, 1)?;
    refuse!(rd(&src), wr(&dest), rd(&dest));
    let mut skip = std::collections::HashSet::new();
    let list = arg(args, 9);
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        skip.insert(cx.to_string(v)?);
    }
    let flag = |i| cx.to_boolean(arg(args, i));
    let o = CpOpts {
        recursive: flag(2),
        force: flag(3),
        error_on_exist: flag(4),
        dereference: flag(5),
        preserve_timestamps: flag(6),
        verbatim_symlinks: flag(7),
        sync: flag(8),
        skip,
    };
    job(move || cp_run(&src, &dest, &o))
}

/// `cpList(src, dest, dereference)` — what a `cp` would visit, depth first,
/// for a JS `filter` to judge: `[key, src, dest, isDirectory]` (the root's
/// key is `""`). An unreadable `src` lists just the root.
fn p_cp_list(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    fn walk(
        s: &Path,
        d: &Path,
        key: &str,
        deref: bool,
        out: &mut Vec<(String, String, String, bool)>,
    ) {
        let is_dir = cp_meta(s, deref).is_ok_and(|m| m.is_dir());
        out.push((key.to_string(), path_str(s), path_str(d), is_dir));
        if !is_dir {
            return;
        }
        let Ok(rd) = fs::read_dir(s) else { return };
        let mut names: Vec<_> = rd.filter_map(Result::ok).map(|e| e.file_name()).collect();
        names.sort();
        for n in names {
            let k = if key.is_empty() {
                n.to_string_lossy().into_owned()
            } else {
                alloc::format!("{key}/{}", n.to_string_lossy())
            };
            walk(&s.join(&n), &d.join(&n), &k, deref, out);
        }
    }
    let src = str_arg(cx, args, 0)?;
    let dest = str_arg(cx, args, 1)?;
    refuse!(rd(&src), wr(&dest), rd(&dest));
    let deref = cx.to_boolean(arg(args, 2));
    job(move || {
        let mut out = Vec::new();
        walk(Path::new(&src), Path::new(&dest), "", deref, &mut out);
        Out::CpList(out)
    })
}

// --------------------------------------------------------------- opendir

/// The open directory streams (`fs.opendir`), read a batch at a time.
struct Dirs {
    next: u32,
    dirs: HashMap<u32, Arc<std::sync::Mutex<fs::ReadDir>>>,
}

std::thread_local! {
    static DIRS: RefCell<Dirs> = RefCell::new(Dirs {
        next: 0,
        dirs: HashMap::new(),
    });
}

/// `dirOpen(path)` — opens a directory stream; its id.
fn p_dir_open(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    refuse!(rd(&p));
    job(move || {
        done(
            fs::read_dir(&p).map(|rd| Out::DirOpened(Box::new(rd))),
            "opendir",
            &p,
        )
    })
}

/// `dirRead(id, n)` — up to `n` more `[name, type]` entries (none at the
/// end), in the order the OS yields them.
fn p_dir_read(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let id = num_arg(cx, args, 0).map_or(0, |n| n as u32);
    let n = num_arg(cx, args, 1).map_or(32, |n| n.max(1.0) as usize);
    let dir = DIRS.with(|t| t.borrow().dirs.get(&id).cloned());
    job(move || {
        let Some(dir) = dir else {
            return bad_fd("readdir");
        };
        let mut rd = match dir.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut ents = Vec::new();
        while ents.len() < n {
            match rd.next() {
                None => break,
                Some(Ok(ent)) => {
                    let t = ent.file_type().map_or(0.0, |t| dirent_type(&t));
                    ents.push((ent.file_name().to_string_lossy().into_owned(), t));
                }
                Some(Err(e)) => return sys(e, "readdir", None, None),
            }
        }
        Out::Ents(ents)
    })
}

/// `dirClose(id)` — closes a directory stream.
fn p_dir_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let id = num_arg(cx, args, 0).map_or(0, |n| n as u32);
    let known = DIRS.with(|t| t.borrow_mut().dirs.remove(&id)).is_some();
    job(move || {
        if known {
            Out::Undef
        } else {
            bad_fd("closedir")
        }
    })
}

/// The job-based primitives, by the name JS calls them.
const JOBS: [(&str, u32, Prep); 37] = [
    ("readFile", 2, p_read_file),
    ("writeFile", 4, p_write_file),
    ("stat", 4, p_stat),
    ("readdir", 2, p_readdir),
    ("mkdir", 3, p_mkdir),
    ("rmdir", 2, p_rmdir),
    ("rm", 3, p_rm),
    ("unlink", 1, p_unlink),
    ("rename", 2, p_rename),
    ("copyFile", 3, p_copy_file),
    ("realpath", 1, p_realpath),
    ("access", 2, p_access),
    ("exists", 1, p_exists),
    ("readlink", 1, p_readlink),
    ("symlink", 2, p_symlink),
    ("link", 2, p_link),
    ("chmod", 2, p_chmod),
    ("truncate", 2, p_truncate),
    ("utimes", 4, p_utimes),
    ("mkdtemp", 1, p_mkdtemp),
    ("open", 3, p_open),
    ("close", 1, p_close),
    ("read", 3, p_read),
    ("write", 3, p_write),
    ("fstat", 2, p_fstat),
    ("ftruncate", 2, p_ftruncate),
    ("fsync", 1, p_fsync),
    ("readdirTree", 1, p_readdir_tree),
    ("cp", 10, p_cp),
    ("cpList", 3, p_cp_list),
    ("dirOpen", 1, p_dir_open),
    ("dirRead", 2, p_dir_read),
    ("dirClose", 1, p_dir_close),
    ("chown", 4, p_chown),
    ("fchown", 3, p_fchown),
    ("fchmod", 2, p_fchmod),
    ("futimes", 3, p_futimes),
];

/// Registers each job primitive twice on `h`: synchronous as `h.<name>`, and
/// asynchronous as `h.async.<name>(…args, cb)`, which runs the job on the
/// event loop's I/O pool and calls `cb(err)` / `cb(null, value)` on the loop
/// thread.
fn install_jobs(interp: &mut Interp, h: crate::heap::Handle) {
    let asyncs = interp.realm_mut().new_object();
    for (name, len, prep) in JOBS {
        let sync = interp.register_fn(name, len, move |cx, _t, args| {
            let job = prep(cx, args)?;
            let out = job();
            out_to_js(cx, out)
        });
        interp.realm_mut().set_property(h, name, sync);
        let asy = interp.register_fn(name, len + 1, move |cx, _t, args| {
            let (cb, rest) = match args.split_last() {
                Some((cb, rest)) if cx.is_callable(*cb) => (*cb, rest),
                _ => return Err(cx.type_error("a callback is required")),
            };
            let job = prep(cx, rest)?;
            let cb = cx.persist(cb);
            super::timers::spawn_blocking_in(cx, job, move |cx, out| {
                let r = out_to_js(cx, out);
                let f = cx.persistent(cb);
                cx.release_persistent(cb);
                // (Called by the loop, as a job that may collect.)
                Ok(Some(super::timers::JobCall::new(
                    f,
                    match r {
                        Ok(v) => alloc::vec![NanBox::null(), v],
                        Err(e) => alloc::vec![e],
                    },
                )))
            });
            Ok(NanBox::undefined())
        });
        interp.realm_mut().set_property(asyncs, name, asy);
    }
    interp
        .realm_mut()
        .set_property(h, "async", NanBox::handle(asyncs.to_raw()));
}

/// `pread` (at `pos`, cursor untouched) or a plain read.
fn read_at(f: &File, buf: &mut [u8], pos: Option<u64>) -> io::Result<usize> {
    match pos {
        #[cfg(unix)]
        Some(p) => std::os::unix::fs::FileExt::read_at(f, buf, p),
        #[cfg(not(unix))]
        Some(p) => {
            let mut f = f;
            let cur = f.stream_position()?;
            f.seek(SeekFrom::Start(p))?;
            let n = f.read(buf);
            f.seek(SeekFrom::Start(cur))?;
            n
        }
        None => {
            let mut f = f;
            f.read(buf)
        }
    }
}

/// `pwrite` (at `pos`) or a plain write of all of `data`.
fn write_at(f: &File, data: &[u8], pos: Option<u64>) -> io::Result<()> {
    match pos {
        #[cfg(unix)]
        Some(p) => std::os::unix::fs::FileExt::write_all_at(f, data, p),
        #[cfg(not(unix))]
        Some(p) => {
            let mut f = f;
            let cur = f.stream_position()?;
            f.seek(SeekFrom::Start(p))?;
            let r = f.write_all(data);
            f.seek(SeekFrom::Start(cur))?;
            r
        }
        None => {
            let mut f = f;
            f.write_all(data)
        }
    }
}

fn p_stderr(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let s = data_arg(cx, arg(args, 0))?;
    write_stderr(cx, &s);
    Ok(NanBox::undefined())
}

fn p_stdout(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let s = data_arg(cx, arg(args, 0))?;
    write_stdout(cx, &s);
    Ok(NanBox::undefined())
}

/// Program output to stdout: streamed when the host streams its stdio,
/// otherwise captured with `console.log`'s.
fn write_stdout(cx: &mut Ctx<'_>, s: &[u8]) {
    if super::stdio::is_streaming() {
        super::stdio::write_stdout(s);
    } else {
        cx.write_output(&String::from_utf8_lossy(s));
    }
}

/// Program output to stderr (after the stdout written so far).
fn write_stderr(cx: &mut Ctx<'_>, s: &[u8]) {
    if super::stdio::is_streaming() {
        // Captured output (from the engine's own `console.log`) goes first.
        let pending = cx.take_output();
        super::stdio::write_stdout(pending.as_bytes());
        super::stdio::write_stderr(s);
    } else {
        let mut err = io::stderr();
        let _ = err.write_all(s);
        let _ = err.flush();
    }
}

/// Moves the captured program output to the real stdout, and writes out what
/// is buffered there.
fn flush_output(cx: &mut Ctx<'_>) {
    let out = cx.take_output();
    super::stdio::write_stdout(out.as_bytes());
    super::stdio::flush();
}

fn p_exit(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let code = num_arg(cx, args, 0).map_or(0, |c| c as i32);
    flush_output(cx);
    let _ = io::stderr().flush();
    super::timers::exit_process(code);
}

fn p_stdin(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let mut v = Vec::new();
    match io::stdin().read_to_end(&mut v) {
        Ok(_) => make_buffer(cx, v),
        Err(e) => Err(sys_error(cx, &e, "read", None, None)),
    }
}

/// `spawn(file, args, opts)` — runs a child to completion. `opts`: `cwd`,
/// `env` (an array of `[k, v]`, replacing the environment), `input`
/// (string / bytes for its stdin), `stdio` (three of `"pipe"` /
/// `"inherit"` / `"ignore"`). Returns `{ status, signal, stdout, stderr,
/// pid }`; a spawn failure throws a Node-shaped error.
fn p_spawn(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    use std::process::{Command, Stdio};
    permission::check(cx, permission::Scope::ChildProcess)?;
    let file = str_arg(cx, args, 0)?;
    let list = arg(args, 1);
    let opts = arg(args, 2);
    let mut cmd = Command::new(&file);
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        cmd.arg(cx.to_string(v)?);
    }
    let get = |cx: &mut Ctx<'_>, k: &str| -> NanBox {
        if cx.is_object(opts) {
            cx.get(opts, k).unwrap_or(NanBox::undefined())
        } else {
            NanBox::undefined()
        }
    };
    let cwd = get(cx, "cwd");
    if !cwd.is_undefined() && !cwd.is_null() {
        cmd.current_dir(cx.to_string(cwd)?);
    }
    let env = get(cx, "env");
    if cx.is_array(env) {
        cmd.env_clear();
        for i in 0..cx.array_len(env).unwrap_or(0) {
            let pair = cx.array_get(env, i);
            let k = cx.array_get(pair, 0);
            let v = cx.array_get(pair, 1);
            let (k, v) = (cx.to_string(k)?, cx.to_string(v)?);
            cmd.env(k, v);
        }
    }
    let stdio = get(cx, "stdio");
    let mut modes = [
        String::from("pipe"),
        String::from("pipe"),
        String::from("pipe"),
    ];
    for (i, m) in modes.iter_mut().enumerate() {
        let v = cx.array_get(stdio, i);
        if !v.is_undefined() && !v.is_null() {
            *m = cx.to_string(v)?;
        }
    }
    let input = get(cx, "input");
    let input = if input.is_undefined() || input.is_null() {
        None
    } else {
        Some(data_arg(cx, input)?)
    };
    let pick = |m: &str| match m {
        "inherit" => Stdio::inherit(),
        "ignore" => Stdio::null(),
        _ => Stdio::piped(),
    };
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        pick(&modes[0])
    });
    cmd.stdout(pick(&modes[1]));
    cmd.stderr(pick(&modes[2]));
    if modes.iter().any(|m| m == "inherit") {
        // The child writes to the real stdio: what the program printed so
        // far goes first.
        flush_output(cx);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let sc = alloc::format!("spawnSync {file}");
            return Err(sys_error(cx, &e, &sc, Some(&file), None));
        }
    };
    let pid = child.id();
    if let (Some(data), Some(mut sin)) = (input, child.stdin.take()) {
        // Feed stdin from a thread so a child that fills its stdout pipe
        // before reading all of its input cannot deadlock us.
        std::thread::spawn(move || {
            let _ = sin.write_all(&data);
        });
    }
    let out = child
        .wait_with_output()
        .map_err(|e| sys_error(cx, &e, "spawnSync", Some(&file), None))?;
    let res = cx.new_object();
    cx.set(res, "pid", NanBox::number(f64::from(pid)));
    let status = out
        .status
        .code()
        .map_or(NanBox::null(), |c| NanBox::number(f64::from(c)));
    cx.set(res, "status", status);
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        out.status.signal().map(signal_name)
    };
    #[cfg(not(unix))]
    let signal: Option<String> = None;
    let sig = match signal {
        Some(s) => cx.string(&s),
        None => NanBox::null(),
    };
    cx.set(res, "signal", sig);
    let so = make_buffer(cx, out.stdout)?;
    cx.set(res, "stdout", so);
    let se = make_buffer(cx, out.stderr)?;
    cx.set(res, "stderr", se);
    Ok(res)
}

#[cfg(unix)]
pub(super) fn signal_name(n: i32) -> String {
    // (The first name a number has: `SIGABRT` before `SIGIOT`.)
    super::osconst::signals()
        .into_iter()
        .find(|&(_, v)| v == n)
        .map_or_else(|| alloc::format!("SIG{n}"), |(name, _)| name.to_string())
}

// ------------------------------------------------------------- watchers
//
// `fs.watch` and `fs.watchFile` poll on a thread of their own and report
// into the event loop through a source (a portable implementation: no
// inotify / kqueue). The source closes — and the thread stops at its next
// poll — when the watcher is closed.

/// One poll of a watched path: per entry name, a fingerprint of its state.
fn snapshot(path: &Path, recursive: bool) -> Option<HashMap<String, (u64, u64, u128)>> {
    let m = fs::metadata(path).ok()?;
    let fp = |m: &fs::Metadata| {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        #[cfg(unix)]
        let ino = {
            use std::os::unix::fs::MetadataExt;
            m.ino()
        };
        #[cfg(not(unix))]
        let ino = 0;
        (ino, m.len(), mtime)
    };
    let mut out = HashMap::new();
    if !m.is_dir() {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.insert(name, fp(&m));
        return Some(out);
    }
    let mut stack = alloc::vec![(path.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let name = alloc::format!("{prefix}{}", ent.file_name().to_string_lossy());
            if let Ok(m) = ent.metadata() {
                if recursive && m.is_dir() {
                    stack.push((ent.path(), alloc::format!("{name}/")));
                }
                out.insert(name, fp(&m));
            }
        }
    }
    Some(out)
}

/// `watch(path, recursive, intervalMs, listener)` — polls `path` and calls
/// `listener([eventType, filename, …])` once per poll that saw changes,
/// with `"rename"` for an entry that appeared or went away and `"change"`
/// for one whose contents changed;
/// returns the watcher's source id (for `watchClose` / `watchRef`).
fn p_watch(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[rd(&p)])?;
    let recursive = cx.to_boolean(arg(args, 1));
    let every = num_arg(cx, args, 2).map_or(50.0, |n| n.clamp(1.0, 3_600_000.0));
    let listener = arg(args, 3);
    let Some(mut prev) = snapshot(Path::new(&p), recursive) else {
        let e = fs::metadata(&p)
            .err()
            .unwrap_or_else(|| errno_named("ENOENT"));
        return Err(sys_error(cx, &e, "watch", Some(&p), None));
    };
    let lst = cx.persist(listener);
    let sender = super::timers::open_source_job_as(cx, "FSEVENTWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(events) = b.downcast::<Vec<(&'static str, String)>>() else {
                return Ok(None);
            };
            // One call with the whole poll, `[type, name, type, name, …]`
            // (the JS side emits each): the loop's job, which may collect.
            let mut flat = Vec::with_capacity(events.len() * 2);
            for (kind, name) in *events {
                flat.push(cx.string(kind));
                flat.push(cx.string(&name));
            }
            let list = cx.new_array(flat);
            let f = cx.persistent(lst);
            Ok(Some(super::timers::JobCall::new(f, alloc::vec![list])))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(lst);
            Ok(None)
        }
    });
    let id = sender.id();
    let interval = core::time::Duration::from_secs_f64(every / 1000.0);
    std::thread::spawn(move || {
        let path = std::path::PathBuf::from(p);
        loop {
            std::thread::sleep(interval);
            if sender.is_closed() {
                return;
            }
            let now = snapshot(&path, recursive).unwrap_or_default();
            let mut events = Vec::new();
            for (name, fp) in &now {
                match prev.get(name) {
                    None => events.push(("rename", name.clone())),
                    Some(old) if old.0 != fp.0 => events.push(("rename", name.clone())),
                    Some(old) if old != fp => events.push(("change", name.clone())),
                    Some(_) => {}
                }
            }
            for name in prev.keys() {
                if !now.contains_key(name) {
                    events.push(("rename", name.clone()));
                }
            }
            prev = now;
            if !events.is_empty() && !sender.send(Box::new(events)) {
                return;
            }
        }
    });
    Ok(NanBox::number(id as f64))
}

/// `watchFile(path, intervalMs, bigint, listener)` — polls `stat(path)` and
/// calls `listener(curr, prev)` (stat arrays as `stat` returns them, or
/// `null` for a missing file) whenever it changes; returns the source id.
fn p_watch_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    permission::check_fs(cx, &[rd(&p)])?;
    let every = num_arg(cx, args, 1).map_or(5007.0, |n| n.clamp(1.0, 3_600_000.0));
    let bigint = cx.to_boolean(arg(args, 2));
    let listener = arg(args, 3);
    let lst = cx.persist(listener);
    let stat_of = |p: &str| fs::metadata(p).ok().map(|m| StatRaw::of(&m));
    let mut prev = stat_of(&p);
    // What the JS listener gets: the current and previous stat arrays.
    type Change = (Option<StatRaw>, Option<StatRaw>);
    let sender = super::timers::open_source_job_as(cx, "STATWATCHER", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(change) = b.downcast::<Change>() else {
                return Ok(None);
            };
            let (cur, old) = *change;
            let cur = cur.map_or(NanBox::null(), |s| s.to_js(cx, bigint));
            let old = old.map_or(NanBox::null(), |s| s.to_js(cx, bigint));
            let f = cx.persistent(lst);
            Ok(Some(super::timers::JobCall::new(f, alloc::vec![cur, old])))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(lst);
            Ok(None)
        }
    });
    let id = sender.id();
    let interval = core::time::Duration::from_secs_f64(every / 1000.0);
    let same = |a: &Option<StatRaw>, b: &Option<StatRaw>| match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.ints == b.ints && a.times[1] == b.times[1] && a.times[2] == b.times[2]
        }
        _ => false,
    };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(interval);
            if sender.is_closed() {
                return;
            }
            let now = stat_of(&p);
            if !same(&now, &prev) {
                let old = core::mem::replace(&mut prev, now.clone());
                if !sender.send(Box::new((now, old))) {
                    return;
                }
            }
        }
    });
    Ok(NanBox::number(id as f64))
}

/// Builds the primitives object handed to the `node:fs` /
/// `node:child_process` / `process` JavaScript.
pub fn primitives(interp: &mut Interp) -> NanBox {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let h = interp.realm_mut().new_object();
    let plain: [(&str, u32, Prim); 18] = [
        ("stdout", 1, p_stdout),
        ("stderr", 1, p_stderr),
        ("stdin", 0, p_stdin),
        ("exit", 1, p_exit),
        ("spawn", 3, p_spawn),
        ("watch", 4, p_watch),
        ("watchFile", 4, p_watch_file),
        ("cwd", 0, |cx, _| {
            let d = std::env::current_dir()
                .map_or_else(|_| ".".to_string(), |p| p.to_string_lossy().into_owned());
            Ok(cx.string(&d))
        }),
        ("isatty", 1, |cx, args| {
            use std::io::IsTerminal;
            let tty = match num_arg(cx, args, 0).map(|n| n as i32) {
                Some(0) => io::stdin().is_terminal(),
                Some(1) => io::stdout().is_terminal(),
                Some(2) => io::stderr().is_terminal(),
                _ => false,
            };
            Ok(NanBox::boolean(tty))
        }),
        // Where the uncaught error `args[0]` was thrown, as `process`'s
        // fatal report shows it: `file:line`, the line and a caret, or "".
        ("uncaughtSource", 1, |cx, args| {
            let v = args.first().copied().unwrap_or(NanBox::undefined());
            // (`null`: its stack carries its context.)
            if cx.interp_mut().is_decorated_error(v) {
                return Ok(NanBox::null());
            }
            let parts = super::uncaught::parts(cx.interp_mut(), v);
            Ok(cx.string(&super::uncaught::context(&parts)))
        }),
        // Closes a source (a watcher, a child process's events).
        ("closeSource", 1, |cx, args| {
            if let Some(id) = num_arg(cx, args, 0) {
                super::timers::close_source(id as u64);
            }
            Ok(NanBox::undefined())
        }),
        // `ref()` / `unref()` of a source.
        ("refSource", 2, |cx, args| {
            if let Some(id) = num_arg(cx, args, 0) {
                super::timers::set_source_ref(id as u64, cx.to_boolean(arg(args, 1)));
            }
            Ok(NanBox::undefined())
        }),
        // `ref()` / `unref()` / `refresh()` of a timer id.
        ("timerRef", 2, |cx, args| {
            let ok = num_arg(cx, args, 0).is_some_and(|id| {
                super::timers::set_timer_ref(id as u64, cx.to_boolean(arg(args, 1)))
            });
            Ok(NanBox::boolean(ok))
        }),
        // The `Timeout` / `Immediate` object of the next timer / immediate
        // (its `node:async_hooks` resource).
        ("nextTimerResource", 1, |cx, args| {
            super::timers::set_next_timer_resource(cx, arg(args, 0));
            Ok(NanBox::undefined())
        }),
        ("timerRefresh", 1, |cx, args| {
            let r = num_arg(cx, args, 0).is_some_and(|id| super::timers::refresh_timer(id as u64));
            Ok(NanBox::boolean(r))
        }),
        ("urlToPath", 1, |cx, args| {
            let u = str_arg(cx, args, 0)?;
            match super::winpath::file_url_to_path(&u, cfg!(windows)) {
                Ok(p) => Ok(cx.string(&p)),
                Err(e) => {
                    let err = cx.type_error(&e.message);
                    let c = cx.string(e.code);
                    cx.set(err, "code", c);
                    Err(err)
                }
            }
        }),
        ("flush", 0, |cx, _| {
            flush_output(cx);
            Ok(NanBox::undefined())
        }),
        // A file the runtime reads for itself (`/proc/self/stat`, ...), as
        // text, or `null`: outside the permission model, as Node's own
        // reads are. (Not reachable from a program.)
        ("hostRead", 1, |cx, args| {
            let p = str_arg(cx, args, 0)?;
            Ok(match fs::read(&p) {
                Ok(b) => cx.string(&String::from_utf8_lossy(&b)),
                Err(_) => NanBox::null(),
            })
        }),
    ];
    for (name, len, f) in plain {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
    install_jobs(interp, h);
    super::child::install(interp, h);
    super::permission::install(interp, h);
    let consts = interp.realm_mut().new_object();
    for (k, v) in open_flags() {
        interp
            .realm_mut()
            .set_property(consts, k, NanBox::number(f64::from(v)));
    }
    interp
        .realm_mut()
        .set_property(h, "oflags", NanBox::handle(consts.to_raw()));
    NanBox::handle(h.to_raw())
}
