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

/// Builds the JavaScript value (or error) of a job's result.
fn out_to_js(cx: &mut Ctx<'_>, out: Out) -> Result<NanBox, NanBox> {
    match out {
        Out::Undef => Ok(NanBox::undefined()),
        Out::Bool(b) => Ok(NanBox::boolean(b)),
        Out::Num(n) => Ok(NanBox::number(n)),
        Out::Str(s) => Ok(cx.string(&s)),
        Out::Bytes(b) => make_buffer(cx, &b),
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
    let o = open_options(cx, arg(args, 2), mode)?;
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
    // `remove_file` on a directory reports EISDIR on Linux; Node's unlink
    // says EISDIR too (libuv maps the EISDIR of unlink(2)).
    job(move || done(fs::remove_file(&p).map(|()| Out::Undef), "unlink", &p))
}

fn p_rename(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
    job(move || match fs::rename(&a, &b) {
        Ok(()) => Out::Undef,
        Err(e) => sys(e, "rename", Some(&a), Some(&b)),
    })
}

fn p_copy_file(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let a = str_arg(cx, args, 0)?;
    let b = str_arg(cx, args, 1)?;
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
    job(move || {
        let r = fs::canonicalize(&p)
            .map(|r| Out::Str(super::winpath::strip_verbatim(&r.to_string_lossy())));
        done(r, "realpath", &p)
    })
}

fn p_access(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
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
    job(move || Out::Bool(fs::metadata(p).is_ok()))
}

fn p_readlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
    job(move || {
        let r = fs::read_link(&p).map(|r| Out::Str(r.to_string_lossy().into_owned()));
        done(r, "readlink", &p)
    })
}

fn p_symlink(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let target = str_arg(cx, args, 0)?;
    let p = str_arg(cx, args, 1)?;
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
    job(move || match fs::hard_link(&a, &b) {
        Ok(()) => Out::Undef,
        Err(e) => sys(e, "link", Some(&a), Some(&b)),
    })
}

fn p_chmod(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    let p = str_arg(cx, args, 0)?;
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
    let at = |s: Option<f64>| {
        let s = s.unwrap_or(0.0).max(0.0);
        UNIX_EPOCH + core::time::Duration::from_secs_f64(s)
    };
    let atime = at(num_arg(cx, args, 1));
    let mtime = at(num_arg(cx, args, 2));
    job(move || {
        let times = fs::FileTimes::new().set_accessed(atime).set_modified(mtime);
        let r = OpenOptions::new()
            .write(true)
            .open(&p)
            .or_else(|_| File::open(&p))
            .and_then(|f| f.set_times(times));
        done(r.map(|()| Out::Undef), "utime", &p)
    })
}

fn p_mkdtemp(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<Job, NanBox> {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let prefix = str_arg(cx, args, 0)?;
    job(move || {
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
    let o = open_options(cx, arg(args, 1), mode)?;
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

/// The job-based primitives, by the name JS calls them.
const JOBS: [(&str, u32, Prep); 27] = [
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
    ("utimes", 3, p_utimes),
    ("mkdtemp", 1, p_mkdtemp),
    ("open", 3, p_open),
    ("close", 1, p_close),
    ("read", 3, p_read),
    ("write", 3, p_write),
    ("fstat", 2, p_fstat),
    ("ftruncate", 2, p_ftruncate),
    ("fsync", 1, p_fsync),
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
            super::timers::spawn_blocking(job, move |cx, out| {
                let r = out_to_js(cx, out);
                let f = cx.persistent(cb);
                cx.release_persistent(cb);
                let u = NanBox::undefined();
                match r {
                    Ok(v) => cx.call(f, u, &[NanBox::null(), v]),
                    Err(e) => cx.call(f, u, &[e]),
                }
                .map(|_| ())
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
pub(super) fn signal_name(n: i32) -> String {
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
/// `listener(eventType, filename)` with `"rename"` for an entry that
/// appeared or went away and `"change"` for one whose contents changed;
/// returns the watcher's source id (for `watchClose` / `watchRef`).
fn p_watch(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let p = str_arg(cx, args, 0)?;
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
    let sender = super::timers::open_source(move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(events) = b.downcast::<Vec<(&'static str, String)>>() else {
                return Ok(());
            };
            for (kind, name) in *events {
                let f = cx.persistent(lst);
                let k = cx.string(kind);
                let n = cx.string(&name);
                cx.call(f, NanBox::undefined(), &[k, n])?;
            }
            Ok(())
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(lst);
            Ok(())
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
    let every = num_arg(cx, args, 1).map_or(5007.0, |n| n.clamp(1.0, 3_600_000.0));
    let bigint = cx.to_boolean(arg(args, 2));
    let listener = arg(args, 3);
    let lst = cx.persist(listener);
    let stat_of = |p: &str| fs::metadata(p).ok().map(|m| StatRaw::of(&m));
    let mut prev = stat_of(&p);
    // What the JS listener gets: the current and previous stat arrays.
    type Change = (Option<StatRaw>, Option<StatRaw>);
    let sender = super::timers::open_source(move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(change) = b.downcast::<Change>() else {
                return Ok(());
            };
            let (cur, old) = *change;
            let cur = cur.map_or(NanBox::null(), |s| s.to_js(cx, bigint));
            let old = old.map_or(NanBox::null(), |s| s.to_js(cx, bigint));
            let f = cx.persistent(lst);
            cx.call(f, NanBox::undefined(), &[cur, old]).map(|_| ())
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(lst);
            Ok(())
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
    let plain: [(&str, u32, Prim); 16] = [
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
        // `ref()` / `unref()` / `hasRef()` / `refresh()` of a timer id.
        ("timerRef", 2, |cx, args| {
            let ok = num_arg(cx, args, 0).is_some_and(|id| {
                super::timers::set_timer_ref(id as u64, cx.to_boolean(arg(args, 1)))
            });
            Ok(NanBox::boolean(ok))
        }),
        ("timerHasRef", 1, |cx, args| {
            let r = num_arg(cx, args, 0).is_some_and(|id| super::timers::timer_has_ref(id as u64));
            Ok(NanBox::boolean(r))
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
    ];
    for (name, len, f) in plain {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
    install_jobs(interp, h);
    super::child::install(interp, h);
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
