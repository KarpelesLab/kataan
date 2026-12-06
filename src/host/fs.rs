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
//! **No sandbox**: like Node without `--permission`, these primitives reach
//! the whole filesystem and may spawn processes. The CLI has no permission
//! model yet (ROADMAP §4.6); an embedder that wants a sandbox does not
//! install [`super::nodelib`].

use super::node::{make_buffer, read_bytes};
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
use std::path::Path;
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
#[cfg(target_vendor = "apple")]
mod oflags {
    pub(super) const WRONLY: u32 = 1;
    pub(super) const RDWR: u32 = 2;
    pub(super) const APPEND: u32 = 0x8;
    pub(super) const CREAT: u32 = 0x200;
    pub(super) const TRUNC: u32 = 0x400;
    pub(super) const EXCL: u32 = 0x800;
}
#[cfg(not(target_vendor = "apple"))]
mod oflags {
    pub(super) const WRONLY: u32 = 1;
    pub(super) const RDWR: u32 = 2;
    pub(super) const CREAT: u32 = 0o100;
    pub(super) const EXCL: u32 = 0o200;
    pub(super) const TRUNC: u32 = 0o1000;
    pub(super) const APPEND: u32 = 0o2000;
}

/// The `fs.constants` open flags (exported to JS as numbers).
pub const OPEN_FLAGS: [(&str, u32); 7] = [
    ("O_RDONLY", 0),
    ("O_WRONLY", oflags::WRONLY),
    ("O_RDWR", oflags::RDWR),
    ("O_CREAT", oflags::CREAT),
    ("O_EXCL", oflags::EXCL),
    ("O_TRUNC", oflags::TRUNC),
    ("O_APPEND", oflags::APPEND),
];

/// `OpenOptions` for a Node flag (`"r"`, `"wx+"`, …, or an `O_*` number).
fn open_options(cx: &mut Ctx<'_>, flag: NanBox, mode: Option<u32>) -> Result<OpenOptions, NanBox> {
    let mut o = OpenOptions::new();
    if cx.type_of(flag) == "number" {
        let f = cx.to_number(flag)? as u32;
        let acc = f & 3;
        o.read(acc == 0 || acc == oflags::RDWR)
            .write(acc != 0)
            .append(f & oflags::APPEND != 0)
            .truncate(f & oflags::TRUNC != 0);
        if f & oflags::CREAT != 0 {
            if f & oflags::EXCL != 0 {
                o.create_new(true);
            } else {
                o.create(true);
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
        match s.chars().next() {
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
    Ok(o)
}

fn ms_of(t: io::Result<SystemTime>) -> f64 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// The `Stats` fields of `m`, in the order the JS `Stats` constructor takes
/// them: dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks,
/// atimeMs, mtimeMs, ctimeMs, birthtimeMs.
fn stat_array(cx: &mut Ctx<'_>, m: &fs::Metadata) -> NanBox {
    #[cfg(unix)]
    let nums: [f64; 14] = {
        use std::os::unix::fs::MetadataExt;
        let ts = |s: i64, ns: i64| s as f64 * 1000.0 + ns as f64 / 1e6;
        let ctime = ts(m.ctime(), m.ctime_nsec());
        [
            m.dev() as f64,
            f64::from(m.mode()),
            m.nlink() as f64,
            f64::from(m.uid()),
            f64::from(m.gid()),
            m.rdev() as f64,
            m.blksize() as f64,
            m.ino() as f64,
            m.size() as f64,
            m.blocks() as f64,
            ts(m.atime(), m.atime_nsec()),
            ts(m.mtime(), m.mtime_nsec()),
            ctime,
            m.created().map_or(ctime, |_| ms_of(m.created())),
        ]
    };
    #[cfg(not(unix))]
    let nums: [f64; 14] = {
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
        let mtime = ms_of(m.modified());
        [
            0.0,
            f64::from(kind | perm),
            1.0,
            0.0,
            0.0,
            0.0,
            4096.0,
            0.0,
            m.len() as f64,
            m.len().div_ceil(512) as f64,
            ms_of(m.accessed()),
            mtime,
            mtime,
            ms_of(m.created()),
        ]
    };
    let vals = nums.iter().map(|&n| NanBox::number(n)).collect();
    cx.new_array(vals)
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

/// The open file descriptors (`fs.openSync`); 0–2 are the process stdio.
#[derive(Default)]
struct Fds {
    next: i32,
    files: HashMap<i32, File>,
}

type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;

fn p_read_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let text = cx.to_boolean(arg(args, 1));
    let res = File::open(&p).and_then(|mut f| {
        let mut v = Vec::new();
        f.read_to_end(&mut v).map(|_| v)
    });
    match res {
        Ok(bytes) if text => Ok(cx.string(&String::from_utf8_lossy(&bytes))),
        Ok(bytes) => make_buffer(cx, &bytes),
        Err(e) if e.raw_os_error() == Some(21) || e.kind() == io::ErrorKind::IsADirectory => {
            Err(sys_error(cx, &e, "read", None, None))
        }
        Err(e) => Err(sys_error(cx, &e, "open", Some(&p), None)),
    }
}

fn p_write_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let data = data_arg(cx, arg(args, 1))?;
    let mode = num_arg(cx, args, 3).map(|m| m as u32);
    let o = open_options(cx, arg(args, 2), mode)?;
    match o.open(&p) {
        Ok(mut f) => f
            .write_all(&data)
            .map(|()| NanBox::undefined())
            .map_err(|e| sys_error(cx, &e, "write", None, None)),
        Err(e) => Err(sys_error(cx, &e, "open", Some(&p), None)),
    }
}

fn p_stat(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let follow = cx.to_boolean(arg(args, 1));
    let m = if follow {
        fs::metadata(&p)
    } else {
        fs::symlink_metadata(&p)
    };
    match m {
        Ok(m) => Ok(stat_array(cx, &m)),
        // `throwIfNoEntry: false` — `undefined` instead of ENOENT.
        Err(e) if e.kind() == io::ErrorKind::NotFound && cx.to_boolean(arg(args, 2)) => {
            Ok(NanBox::undefined())
        }
        Err(e) => {
            let sc = if follow { "stat" } else { "lstat" };
            Err(sys_error(cx, &e, sc, Some(&p), None))
        }
    }
}

fn p_readdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let types = cx.to_boolean(arg(args, 1));
    let rd = fs::read_dir(&p).map_err(|e| sys_error(cx, &e, "scandir", Some(&p), None))?;
    let mut out = Vec::new();
    for ent in rd {
        let ent = ent.map_err(|e| sys_error(cx, &e, "scandir", Some(&p), None))?;
        let name = cx.string(&ent.file_name().to_string_lossy());
        if types {
            let t = ent.file_type().map_or(0.0, |t| dirent_type(&t));
            out.push(cx.new_array(alloc::vec![name, NanBox::number(t)]));
        } else {
            out.push(name);
        }
    }
    Ok(cx.new_array(out))
}

fn p_mkdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let recursive = cx.to_boolean(arg(args, 1));
    let mode = num_arg(cx, args, 2).map_or(0o777, |m| m as u32);
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    if !recursive {
        return b
            .create(&p)
            .map(|()| NanBox::undefined())
            .map_err(|e| sys_error(cx, &e, "mkdir", Some(&p), None));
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
        let e = errno_named("ENOTDIR");
        return Err(sys_error(cx, &e, "mkdir", Some(&p), None));
    }
    b.recursive(true);
    match b.create(path) {
        Ok(()) => Ok(first.map_or(NanBox::undefined(), |f| cx.string(&f.to_string_lossy()))),
        Err(e) => Err(sys_error(cx, &e, "mkdir", Some(&p), None)),
    }
}

fn p_rmdir(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let r = if cx.to_boolean(arg(args, 1)) {
        fs::remove_dir_all(&p)
    } else {
        fs::remove_dir(&p)
    };
    r.map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "rmdir", Some(&p), None))
}

fn p_rm(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let recursive = cx.to_boolean(arg(args, 1));
    let force = cx.to_boolean(arg(args, 2));
    let m = match fs::symlink_metadata(&p) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound && force => {
            return Ok(NanBox::undefined());
        }
        Err(e) => return Err(sys_error(cx, &e, "lstat", Some(&p), None)),
    };
    if m.is_dir() {
        if !recursive {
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
            return Err(err);
        }
        fs::remove_dir_all(&p).map_err(|e| sys_error(cx, &e, "rm", Some(&p), None))?;
    } else {
        fs::remove_file(&p).map_err(|e| sys_error(cx, &e, "rm", Some(&p), None))?;
    }
    Ok(NanBox::undefined())
}

fn p_unlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    // `remove_file` on a directory reports EISDIR on Linux; Node's unlink
    // says EISDIR too (libuv maps the EISDIR of unlink(2)).
    fs::remove_file(&p)
        .map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "unlink", Some(&p), None))
}

fn p_rename(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    fs::rename(&a, &b)
        .map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "rename", Some(&a), Some(&b)))
}

fn p_copy_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    let excl = num_arg(cx, args, 2).is_some_and(|f| (f as u32) & 1 != 0);
    if excl && fs::symlink_metadata(&b).is_ok() {
        let e = errno_named("EEXIST");
        return Err(sys_error(cx, &e, "copyfile", Some(&a), Some(&b)));
    }
    fs::copy(&a, &b)
        .map(|_| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "copyfile", Some(&a), Some(&b)))
}

fn p_realpath(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    match fs::canonicalize(&p) {
        Ok(r) => Ok(cx.string(&r.to_string_lossy())),
        Err(e) => Err(sys_error(cx, &e, "realpath", Some(&p), None)),
    }
}

fn p_access(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let mode = num_arg(cx, args, 1).map_or(0, |m| m as u32);
    let m = fs::metadata(&p).map_err(|e| sys_error(cx, &e, "access", Some(&p), None))?;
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
        Ok(NanBox::undefined())
    } else {
        let e = errno_named("EACCES");
        Err(sys_error(cx, &e, "access", Some(&p), None))
    }
}

fn p_exists(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    Ok(NanBox::boolean(fs::metadata(p).is_ok()))
}

fn p_readlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    match fs::read_link(&p) {
        Ok(r) => Ok(cx.string(&r.to_string_lossy())),
        Err(e) => Err(sys_error(cx, &e, "readlink", Some(&p), None)),
    }
}

fn p_symlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let target = str_arg(cx, args, 0)?;
    let p = str_arg(cx, args, 1)?;
    #[cfg(unix)]
    let r = std::os::unix::fs::symlink(&target, &p);
    #[cfg(not(unix))]
    let r: io::Result<()> = Err(io::Error::from(io::ErrorKind::Unsupported));
    r.map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "symlink", Some(&target), Some(&p)))
}

fn p_link(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    fs::hard_link(&a, &b)
        .map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "link", Some(&a), Some(&b)))
}

fn p_chmod(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let mode = num_arg(cx, args, 1).map_or(0o644, |m| m as u32);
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
    r.map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "chmod", Some(&p), None))
}

fn p_truncate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as u64);
    OpenOptions::new()
        .write(true)
        .open(&p)
        .and_then(|f| f.set_len(len))
        .map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "open", Some(&p), None))
}

fn p_utimes(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
    let at = |s: Option<f64>| {
        let s = s.unwrap_or(0.0).max(0.0);
        UNIX_EPOCH + core::time::Duration::from_secs_f64(s)
    };
    let times = fs::FileTimes::new()
        .set_accessed(at(num_arg(cx, args, 1)))
        .set_modified(at(num_arg(cx, args, 2)));
    OpenOptions::new()
        .write(true)
        .open(&p)
        .or_else(|_| File::open(&p))
        .and_then(|f| f.set_times(times))
        .map(|()| NanBox::undefined())
        .map_err(|e| sys_error(cx, &e, "utime", Some(&p), None))
}

fn p_mkdtemp(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let prefix = str_arg(cx, args, 0)?;
    let mut seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
        ^ (u64::from(std::process::id()) << 32);
    for _ in 0..100 {
        let mut name = prefix.clone();
        for _ in 0..6 {
            // xorshift64*
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            let r = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
            name.push(CHARS[(r >> 58) as usize % CHARS.len()] as char);
        }
        match fs::create_dir(&name) {
            Ok(()) => return Ok(cx.string(&name)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                let shown = alloc::format!("{prefix}XXXXXX");
                return Err(sys_error(cx, &e, "mkdtemp", Some(&shown), None));
            }
        }
    }
    let e = errno_named("EEXIST");
    Err(sys_error(cx, &e, "mkdtemp", Some(&prefix), None))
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
    std::process::exit(code);
}

fn p_stdin(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let mut v = Vec::new();
    match io::stdin().read_to_end(&mut v) {
        Ok(_) => make_buffer(cx, &v),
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
    let so = make_buffer(cx, &out.stdout)?;
    cx.set(res, "stdout", so);
    let se = make_buffer(cx, &out.stderr)?;
    cx.set(res, "stderr", se);
    Ok(res)
}

#[cfg(unix)]
fn signal_name(n: i32) -> String {
    let name = match n {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return alloc::format!("SIG{n}"),
    };
    name.to_string()
}

/// Builds the primitives object handed to the `node:fs` /
/// `node:child_process` / `process` JavaScript.
pub fn primitives(interp: &mut Interp) -> NanBox {
    let h = interp.realm_mut().new_object();
    let plain: [(&str, u32, Prim); 26] = [
        ("readFile", 2, p_read_file),
        ("writeFile", 4, p_write_file),
        ("stat", 3, p_stat),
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
        ("utimes", 3, p_utimes),
        ("mkdtemp", 1, p_mkdtemp),
        ("stdout", 1, p_stdout),
        ("stderr", 1, p_stderr),
        ("stdin", 0, p_stdin),
        ("exit", 1, p_exit),
        ("spawn", 3, p_spawn),
        ("cwd", 0, |cx, _| {
            let d = std::env::current_dir()
                .map_or_else(|_| ".".to_string(), |p| p.to_string_lossy().into_owned());
            Ok(cx.string(&d))
        }),
    ];
    for (name, len, f) in plain {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
    install_fds(interp, h);
    let consts = interp.realm_mut().new_object();
    for (k, v) in OPEN_FLAGS {
        interp
            .realm_mut()
            .set_property(consts, k, NanBox::number(f64::from(v)));
    }
    interp
        .realm_mut()
        .set_property(h, "oflags", NanBox::handle(consts.to_raw()));
    NanBox::handle(h.to_raw())
}

/// The file-descriptor primitives: `open`, `close`, `read`, `write`,
/// `fstat`, `ftruncate`, `fsync`.
fn install_fds(interp: &mut Interp, h: crate::heap::Handle) {
    let fds = Rc::new(RefCell::new(Fds {
        next: 3,
        files: HashMap::new(),
    }));
    let bad_fd = |cx: &mut Ctx<'_>, sc: &str| sys_error(cx, &errno_named("EBADF"), sc, None, None);

    let t = fds.clone();
    let open = interp.register_fn("open", 3, move |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        let mode = num_arg(cx, args, 2).map(|m| m as u32);
        let o = open_options(cx, arg(args, 1), mode)?;
        let f = o
            .open(&p)
            .map_err(|e| sys_error(cx, &e, "open", Some(&p), None))?;
        let mut t = t.borrow_mut();
        let fd = t.next;
        t.next += 1;
        t.files.insert(fd, f);
        Ok(NanBox::number(f64::from(fd)))
    });
    let t = fds.clone();
    let close = interp.register_fn("close", 1, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        if (0..3).contains(&fd) || t.borrow_mut().files.remove(&fd).is_some() {
            Ok(NanBox::undefined())
        } else {
            Err(bad_fd(cx, "close"))
        }
    });
    let t = fds.clone();
    let read = interp.register_fn("read", 3, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as usize);
        let pos = num_arg(cx, args, 2).filter(|&p| p >= 0.0).map(|p| p as u64);
        let mut buf = alloc::vec![0u8; len];
        let n = if fd == 0 {
            io::stdin().read(&mut buf)
        } else {
            let mut t = t.borrow_mut();
            let Some(f) = t.files.get_mut(&fd) else {
                drop(t);
                return Err(bad_fd(cx, "read"));
            };
            read_at(f, &mut buf, pos)
        };
        match n {
            Ok(n) => make_buffer(cx, &buf[..n]),
            Err(e) => Err(sys_error(cx, &e, "read", None, None)),
        }
    });
    let t = fds.clone();
    let write = interp.register_fn("write", 3, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        let data = data_arg(cx, arg(args, 1))?;
        let pos = num_arg(cx, args, 2).filter(|&p| p >= 0.0).map(|p| p as u64);
        let r = match fd {
            1 => {
                write_stdout(cx, &data);
                Ok(())
            }
            2 => {
                write_stderr(cx, &data);
                Ok(())
            }
            _ => {
                let mut t = t.borrow_mut();
                let Some(f) = t.files.get_mut(&fd) else {
                    drop(t);
                    return Err(bad_fd(cx, "write"));
                };
                write_at(f, &data, pos)
            }
        };
        r.map(|()| NanBox::number(data.len() as f64))
            .map_err(|e| sys_error(cx, &e, "write", None, None))
    });
    let t = fds.clone();
    let fstat = interp.register_fn("fstat", 1, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        let m = {
            let t = t.borrow();
            t.files.get(&fd).map(File::metadata)
        };
        match m {
            Some(Ok(m)) => Ok(stat_array(cx, &m)),
            Some(Err(e)) => Err(sys_error(cx, &e, "fstat", None, None)),
            None => Err(bad_fd(cx, "fstat")),
        }
    });
    let t = fds.clone();
    let ftruncate = interp.register_fn("ftruncate", 2, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        let len = num_arg(cx, args, 1).map_or(0, |n| n.max(0.0) as u64);
        let r = {
            let t = t.borrow();
            t.files.get(&fd).map(|f| f.set_len(len))
        };
        match r {
            Some(Ok(())) => Ok(NanBox::undefined()),
            Some(Err(e)) => Err(sys_error(cx, &e, "ftruncate", None, None)),
            None => Err(bad_fd(cx, "ftruncate")),
        }
    });
    let t = fds;
    let fsync = interp.register_fn("fsync", 1, move |cx, _t, args| {
        let fd = num_arg(cx, args, 0).map_or(-1, |n| n as i32);
        let r = {
            let t = t.borrow();
            t.files.get(&fd).map(File::sync_all)
        };
        match r {
            Some(Ok(())) => Ok(NanBox::undefined()),
            Some(Err(e)) => Err(sys_error(cx, &e, "fsync", None, None)),
            None => Err(bad_fd(cx, "fsync")),
        }
    });
    for (name, f) in [
        ("open", open),
        ("close", close),
        ("read", read),
        ("write", write),
        ("fstat", fstat),
        ("ftruncate", ftruncate),
        ("fsync", fsync),
    ] {
        interp.realm_mut().set_property(h, name, f);
    }
}

/// `pread` (at `pos`, cursor untouched) or a plain read.
fn read_at(f: &mut File, buf: &mut [u8], pos: Option<u64>) -> io::Result<usize> {
    match pos {
        #[cfg(unix)]
        Some(p) => std::os::unix::fs::FileExt::read_at(f, buf, p),
        #[cfg(not(unix))]
        Some(p) => {
            let cur = f.stream_position()?;
            f.seek(SeekFrom::Start(p))?;
            let n = f.read(buf);
            f.seek(SeekFrom::Start(cur))?;
            n
        }
        None => f.read(buf),
    }
}

/// `pwrite` (at `pos`) or a plain write of all of `data`.
fn write_at(f: &mut File, data: &[u8], pos: Option<u64>) -> io::Result<()> {
    match pos {
        #[cfg(unix)]
        Some(p) => std::os::unix::fs::FileExt::write_all_at(f, data, p),
        #[cfg(not(unix))]
        Some(p) => {
            let cur = f.stream_position()?;
            f.seek(SeekFrom::Start(p))?;
            let r = f.write_all(data);
            f.seek(SeekFrom::Start(cur))?;
            r
        }
        None => f.write_all(data),
    }
}
