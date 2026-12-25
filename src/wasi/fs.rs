//! The descriptor table and the `fd_*` / `path_*` calls.

use super::abi::*;
use super::path::{self, Resolved};
use super::{Args, FdEntry, Mem, Wasi};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::string::String;
use std::vec::Vec;

/// What a descriptor refers to.
pub(crate) enum Kind {
    Stdin,
    Stdout,
    Stderr,
    File(File),
    Dir(DirState),
}

/// An open directory: the preopen it lives under, its place beneath that
/// preopen, and the listing `fd_readdir` pages through.
///
/// A directory opened by `path_open` is *not* remembered by its host path:
/// the guest could later swap the directory for a symlink pointing anywhere
/// (rename/remove it, then `path_symlink` in its place), and a stored host
/// path would then be trusted as a root outside the sandbox. Instead every
/// use re-walks `parts` from the (canonical, host-chosen) preopen `root`
/// through the confined [`path::resolve`], so a swapped-in link is expanded
/// as guest text and confined like any other.
pub(crate) struct DirState {
    /// The preopen's host directory (canonicalized once, at startup).
    root: PathBuf,
    /// The components beneath `root` (empty: the preopen itself).
    parts: Vec<String>,
    entries: Vec<DirEnt>,
}

/// Where a directory descriptor currently resolves to.
struct DirLoc {
    root: PathBuf,
    /// The components beneath `root`, freshly resolved (no symlinks).
    parts: Vec<String>,
    /// The host directory those components name.
    host: PathBuf,
}

impl DirState {
    /// A preopened directory.
    pub(crate) fn new(root: PathBuf) -> Self {
        DirState {
            root,
            parts: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Re-resolves this directory from its preopen, confining any symlink
    /// met on the way; `ENOTDIR` if it no longer names a directory.
    fn locate(&self) -> Result<DirLoc, Errno> {
        if self.parts.is_empty() {
            return Ok(DirLoc {
                root: self.root.clone(),
                parts: Vec::new(),
                host: self.root.clone(),
            });
        }
        let r = path::resolve(&self.root, &self.parts.join("/"), true)?;
        if !io(std::fs::symlink_metadata(&r.host))?.is_dir() {
            return Err(ENOTDIR);
        }
        Ok(DirLoc {
            root: self.root.clone(),
            parts: r.parts,
            host: r.host,
        })
    }
}

struct DirEnt {
    name: Vec<u8>,
    ino: u64,
    ty: u8,
}

/// A host file's metadata in preview1 terms.
struct Stat {
    dev: u64,
    ino: u64,
    ty: u8,
    nlink: u64,
    size: u64,
    atim: u64,
    mtim: u64,
    ctim: u64,
}

#[cfg(not(unix))]
fn nanos(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64)
}

fn file_type(ft: std::fs::FileType) -> u8 {
    if ft.is_symlink() {
        return FT_SYMBOLIC_LINK;
    }
    if ft.is_dir() {
        return FT_DIRECTORY;
    }
    if ft.is_file() {
        return FT_REGULAR_FILE;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_block_device() {
            return FT_BLOCK_DEVICE;
        }
        if ft.is_char_device() {
            return FT_CHARACTER_DEVICE;
        }
        if ft.is_socket() {
            return FT_SOCKET_STREAM;
        }
    }
    FT_UNKNOWN
}

#[cfg(unix)]
fn stat_of(m: &Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    let ns = |s: i64, n: i64| {
        (s as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(n as u64)
    };
    Stat {
        dev: m.dev(),
        ino: m.ino(),
        ty: file_type(m.file_type()),
        nlink: m.nlink(),
        size: m.size(),
        atim: ns(m.atime(), m.atime_nsec()),
        mtim: ns(m.mtime(), m.mtime_nsec()),
        ctim: ns(m.ctime(), m.ctime_nsec()),
    }
}

#[cfg(not(unix))]
fn stat_of(m: &Metadata) -> Stat {
    Stat {
        dev: 0,
        ino: 0,
        ty: file_type(m.file_type()),
        nlink: 1,
        size: m.len(),
        atim: nanos(m.accessed()),
        mtim: nanos(m.modified()),
        ctim: nanos(m.created().or_else(|_| m.modified())),
    }
}

fn tty_stat() -> Stat {
    Stat {
        dev: 0,
        ino: 0,
        ty: FT_CHARACTER_DEVICE,
        nlink: 1,
        size: 0,
        atim: 0,
        mtim: 0,
        ctim: 0,
    }
}

fn put_filestat(m: &mut Mem, ptr: u32, s: &Stat) -> Result<(), Errno> {
    m.get_mut(ptr, 64)?.fill(0);
    m.put_u64(ptr, s.dev)?;
    m.put_u64(ptr + 8, s.ino)?;
    m.put(ptr + 16, &[s.ty])?;
    m.put_u64(ptr + 24, s.nlink)?;
    m.put_u64(ptr + 32, s.size)?;
    m.put_u64(ptr + 40, s.atim)?;
    m.put_u64(ptr + 48, s.mtim)?;
    m.put_u64(ptr + 56, s.ctim)
}

fn io<T>(r: std::io::Result<T>) -> Result<T, Errno> {
    r.map_err(|e| from_io(&e))
}

fn need(e: &FdEntry, rights: u64) -> Result<(), Errno> {
    if e.base & rights == rights {
        Ok(())
    } else {
        Err(ENOTCAPABLE)
    }
}

/// The open file of a descriptor (directories and streams can't seek, etc.).
fn file_of(e: &mut FdEntry) -> Result<&mut File, Errno> {
    match &mut e.kind {
        Kind::File(f) => Ok(f),
        Kind::Dir(_) => Err(EISDIR),
        Kind::Stdin | Kind::Stdout | Kind::Stderr => Err(ESPIPE),
    }
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(f, buf, off)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(f, buf, off)
}

/// Windows' positioned I/O moves the file pointer; it is put back.
#[cfg(windows)]
fn read_at(mut f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    let pos = f.stream_position()?;
    let r = std::os::windows::fs::FileExt::seek_read(f, buf, off);
    f.seek(SeekFrom::Start(pos))?;
    r
}

#[cfg(windows)]
fn write_at(mut f: &File, buf: &[u8], off: u64) -> std::io::Result<usize> {
    let pos = f.stream_position()?;
    let r = std::os::windows::fs::FileExt::seek_write(f, buf, off);
    f.seek(SeekFrom::Start(pos))?;
    r
}

#[cfg(not(any(unix, windows)))]
fn read_at(mut f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    let pos = f.stream_position()?;
    f.seek(SeekFrom::Start(off))?;
    let r = f.read(buf);
    f.seek(SeekFrom::Start(pos))?;
    r
}

#[cfg(not(any(unix, windows)))]
fn write_at(mut f: &File, buf: &[u8], off: u64) -> std::io::Result<usize> {
    let pos = f.stream_position()?;
    f.seek(SeekFrom::Start(off))?;
    let r = f.write(buf);
    f.seek(SeekFrom::Start(pos))?;
    r
}

/// How many bytes `poll_oneoff` reports for a ready descriptor.
pub(crate) fn readable_bytes(kind: &mut Kind, tag: u8) -> u64 {
    match kind {
        Kind::File(f) if tag == EVENT_FD_READ => {
            let len = f.metadata().map_or(0, |m| m.len());
            let pos = f.stream_position().unwrap_or(0);
            len.saturating_sub(pos)
        }
        _ => 0,
    }
}

fn check_fstflags(fst: u16) -> Result<(), Errno> {
    if (fst & FST_ATIM != 0 && fst & FST_ATIM_NOW != 0)
        || (fst & FST_MTIM != 0 && fst & FST_MTIM_NOW != 0)
        || fst & !(FST_ATIM | FST_ATIM_NOW | FST_MTIM | FST_MTIM_NOW) != 0
    {
        return Err(EINVAL);
    }
    Ok(())
}

fn file_times(atim: u64, mtim: u64, fst: u16) -> std::fs::FileTimes {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    let mut t = std::fs::FileTimes::new();
    if fst & FST_ATIM_NOW != 0 {
        t = t.set_accessed(SystemTime::now());
    } else if fst & FST_ATIM != 0 {
        t = t.set_accessed(UNIX_EPOCH + Duration::from_nanos(atim));
    }
    if fst & FST_MTIM_NOW != 0 {
        t = t.set_modified(SystemTime::now());
    } else if fst & FST_MTIM != 0 {
        t = t.set_modified(UNIX_EPOCH + Duration::from_nanos(mtim));
    }
    t
}

/// Opens `p` (a file or a directory) just to set its times.
fn open_for_times(p: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES; FILE_FLAG_BACKUP_SEMANTICS opens directories.
        OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(p)
    }
    #[cfg(not(windows))]
    {
        File::open(p)
    }
}

fn set_path_times(p: &Path, atim: u64, mtim: u64, fst: u16) -> Result<(), Errno> {
    if fst & (FST_ATIM | FST_ATIM_NOW | FST_MTIM | FST_MTIM_NOW) == 0 {
        return io(std::fs::metadata(p)).map(|_| ());
    }
    let f = io(open_for_times(p))?;
    io(f.set_times(file_times(atim, mtim, fst)))
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

impl Wasi {
    fn entry(&mut self, fd: u32) -> Result<&mut FdEntry, Errno> {
        self.fds.get_mut(&fd).ok_or(EBADF)
    }

    /// Where directory descriptor `fd` currently resolves, after checking
    /// `rights` on it.
    fn dir(&mut self, fd: u32, rights: u64) -> Result<DirLoc, Errno> {
        let e = self.entry(fd)?;
        let Kind::Dir(d) = &e.kind else {
            return Err(ENOTDIR);
        };
        need(e, rights)?;
        d.locate()
    }

    /// Reads and resolves a guest path argument beneath directory `fd`.
    fn resolve(
        &mut self,
        m: &Mem,
        fd: u32,
        rights: u64,
        ptr: u32,
        len: u32,
        follow: bool,
    ) -> Result<Resolved, Errno> {
        Ok(self.resolve_in(m, fd, rights, ptr, len, follow)?.1)
    }

    /// [`Self::resolve`], also returning where the directory itself is.
    fn resolve_in(
        &mut self,
        m: &Mem,
        fd: u32,
        rights: u64,
        ptr: u32,
        len: u32,
        follow: bool,
    ) -> Result<(DirLoc, Resolved), Errno> {
        let dir = self.dir(fd, rights)?;
        let s = path::guest_str(m.get(ptr, len)?)?;
        let r = path::resolve(&dir.host, s, follow)?;
        Ok((dir, r))
    }

    /// The lowest free descriptor number.
    fn alloc_fd(&mut self, e: FdEntry) -> Result<u32, Errno> {
        let mut fd = 3u32;
        while self.fds.contains_key(&fd) {
            fd = fd.checked_add(1).ok_or(EMFILE)?;
        }
        self.fds.insert(fd, e);
        Ok(fd)
    }

    pub(crate) fn dispatch_fs(&mut self, name: &str, a: &Args, m: &mut Mem) -> Result<(), Errno> {
        match name {
            "fd_read" => self.fd_read(m, a.u32(0), a.u32(1), a.u32(2), a.u32(3), None),
            "fd_pread" => self.fd_read(m, a.u32(0), a.u32(1), a.u32(2), a.u32(4), Some(a.u64(3))),
            "fd_write" => self.fd_write(m, a.u32(0), a.u32(1), a.u32(2), a.u32(3), None),
            "fd_pwrite" => self.fd_write(m, a.u32(0), a.u32(1), a.u32(2), a.u32(4), Some(a.u64(3))),
            "fd_seek" => {
                let n = self.fd_seek(a.u32(0), a.u64(1) as i64, a.u32(2))?;
                m.put_u64(a.u32(3), n)
            }
            "fd_tell" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_TELL)?;
                let n = io(file_of(e)?.stream_position())?;
                m.put_u64(a.u32(1), n)
            }
            "fd_close" => self.fds.remove(&a.u32(0)).map(|_| ()).ok_or(EBADF),
            "fd_datasync" | "fd_sync" => {
                let data = name == "fd_datasync";
                let e = self.entry(a.u32(0))?;
                need(e, if data { R_FD_DATASYNC } else { R_FD_SYNC })?;
                match &e.kind {
                    Kind::File(f) => io(if data { f.sync_data() } else { f.sync_all() }),
                    Kind::Dir(_) => Ok(()),
                    _ => Err(EINVAL),
                }
            }
            "fd_fdstat_get" => {
                let e = self.entry(a.u32(0))?;
                let ty = match &e.kind {
                    Kind::Stdin | Kind::Stdout | Kind::Stderr => FT_CHARACTER_DEVICE,
                    Kind::Dir(_) => FT_DIRECTORY,
                    Kind::File(f) => f
                        .metadata()
                        .map_or(FT_UNKNOWN, |m| file_type(m.file_type())),
                };
                let (flags, base, inh) = (e.flags, e.base, e.inh);
                let p = a.u32(1);
                m.get_mut(p, 24)?.fill(0);
                m.put(p, &[ty])?;
                m.put(p + 2, &flags.to_le_bytes())?;
                m.put_u64(p + 8, base)?;
                m.put_u64(p + 16, inh)
            }
            "fd_fdstat_set_flags" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_FDSTAT_SET_FLAGS)?;
                let flags = a.u32(1) as u16;
                if flags
                    & !(FDFLAGS_APPEND
                        | FDFLAGS_DSYNC
                        | FDFLAGS_NONBLOCK
                        | FDFLAGS_RSYNC
                        | FDFLAGS_SYNC)
                    != 0
                {
                    return Err(EINVAL);
                }
                if flags & (FDFLAGS_DSYNC | FDFLAGS_RSYNC | FDFLAGS_SYNC) != 0 {
                    return Err(ENOTSUP);
                }
                e.flags = flags;
                Ok(())
            }
            "fd_fdstat_set_rights" => {
                let e = self.entry(a.u32(0))?;
                let (base, inh) = (a.u64(1), a.u64(2));
                if base & !e.base != 0 || inh & !e.inh != 0 {
                    return Err(ENOTCAPABLE);
                }
                e.base = base;
                e.inh = inh;
                Ok(())
            }
            "fd_filestat_get" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_FILESTAT_GET)?;
                let st = match &e.kind {
                    Kind::File(f) => stat_of(&io(f.metadata())?),
                    Kind::Dir(d) => stat_of(&io(std::fs::metadata(d.locate()?.host))?),
                    _ => tty_stat(),
                };
                put_filestat(m, a.u32(1), &st)
            }
            "fd_filestat_set_size" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_FILESTAT_SET_SIZE)?;
                let size = a.u64(1);
                if size > i64::MAX as u64 {
                    return Err(EINVAL);
                }
                io(file_of(e)?.set_len(size))
            }
            "fd_filestat_set_times" => {
                let (atim, mtim, fst) = (a.u64(1), a.u64(2), a.u32(3) as u16);
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_FILESTAT_SET_TIMES)?;
                check_fstflags(fst)?;
                match &e.kind {
                    Kind::File(f) => io(f.set_times(file_times(atim, mtim, fst))),
                    Kind::Dir(d) => set_path_times(&d.locate()?.host, atim, mtim, fst),
                    _ => Err(EBADF),
                }
            }
            "fd_advise" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_ADVISE)?;
                file_of(e).map_err(|err| if err == ESPIPE { ESPIPE } else { EBADF })?;
                if a.u32(3) > 5 {
                    return Err(EINVAL);
                }
                Ok(())
            }
            "fd_allocate" => {
                let e = self.entry(a.u32(0))?;
                need(e, R_FD_ALLOCATE)?;
                let f = file_of(e)?;
                let end = a.u64(1).checked_add(a.u64(2)).ok_or(EINVAL)?;
                if end > i64::MAX as u64 {
                    return Err(EFBIG);
                }
                let len = io(f.metadata())?.len();
                if end > len {
                    io(f.set_len(end))?;
                }
                Ok(())
            }
            "fd_prestat_get" => {
                let e = self.entry(a.u32(0))?;
                let len = e.preopen.as_ref().ok_or(EBADF)?.len() as u32;
                let p = a.u32(1);
                m.put_u32(p, 0)?;
                m.put_u32(p + 4, len)
            }
            "fd_prestat_dir_name" => {
                let e = self.entry(a.u32(0))?;
                let name = e.preopen.as_ref().ok_or(EBADF)?;
                if (a.u32(2) as usize) < name.len() {
                    return Err(ENAMETOOLONG);
                }
                m.put(a.u32(1), name.as_bytes())
            }
            "fd_readdir" => self.fd_readdir(m, a.u32(0), a.u32(1), a.u32(2), a.u64(3), a.u32(4)),
            "fd_renumber" => {
                let (from, to) = (a.u32(0), a.u32(1));
                if !self.fds.contains_key(&to) || !self.fds.contains_key(&from) {
                    return Err(EBADF);
                }
                if from != to {
                    let e = self.fds.remove(&from).ok_or(EBADF)?;
                    self.fds.insert(to, e);
                }
                Ok(())
            }
            "path_create_directory" => {
                let r = self.resolve(
                    m,
                    a.u32(0),
                    R_PATH_CREATE_DIRECTORY,
                    a.u32(1),
                    a.u32(2),
                    false,
                )?;
                if r.is_root() || exists(&r.host) {
                    return Err(EEXIST);
                }
                io(std::fs::create_dir(&r.host))
            }
            "path_filestat_get" => {
                let follow = a.u32(1) & LOOKUP_SYMLINK_FOLLOW != 0;
                let r =
                    self.resolve(m, a.u32(0), R_PATH_FILESTAT_GET, a.u32(2), a.u32(3), follow)?;
                let meta = io(if follow {
                    std::fs::metadata(&r.host)
                } else {
                    std::fs::symlink_metadata(&r.host)
                })?;
                if r.trailing_slash && !meta.is_dir() {
                    return Err(ENOTDIR);
                }
                put_filestat(m, a.u32(4), &stat_of(&meta))
            }
            "path_filestat_set_times" => {
                let follow = a.u32(1) & LOOKUP_SYMLINK_FOLLOW != 0;
                let (atim, mtim, fst) = (a.u64(4), a.u64(5), a.u32(6) as u16);
                check_fstflags(fst)?;
                let r = self.resolve(
                    m,
                    a.u32(0),
                    R_PATH_FILESTAT_SET_TIMES,
                    a.u32(2),
                    a.u32(3),
                    follow,
                )?;
                let meta = io(std::fs::symlink_metadata(&r.host))?;
                if meta.file_type().is_symlink() {
                    // Setting a link's own times has no portable std call.
                    return Err(ENOTSUP);
                }
                if r.trailing_slash && !meta.is_dir() {
                    return Err(ENOTDIR);
                }
                set_path_times(&r.host, atim, mtim, fst)
            }
            "path_link" => {
                let follow = a.u32(1) & LOOKUP_SYMLINK_FOLLOW != 0;
                let old =
                    self.resolve(m, a.u32(0), R_PATH_LINK_SOURCE, a.u32(2), a.u32(3), follow)?;
                let new =
                    self.resolve(m, a.u32(4), R_PATH_LINK_TARGET, a.u32(5), a.u32(6), false)?;
                let meta = io(std::fs::symlink_metadata(&old.host))?;
                if meta.is_dir() {
                    return Err(EPERM);
                }
                if old.trailing_slash {
                    return Err(ENOTDIR);
                }
                if new.is_root() || exists(&new.host) {
                    return Err(EEXIST);
                }
                if new.trailing_slash {
                    return Err(ENOENT);
                }
                io(std::fs::hard_link(&old.host, &new.host))
            }
            "path_open" => self.path_open(m, a),
            "path_readlink" => {
                let r = self.resolve(m, a.u32(0), R_PATH_READLINK, a.u32(1), a.u32(2), false)?;
                let meta = io(std::fs::symlink_metadata(&r.host))?;
                if !meta.file_type().is_symlink() {
                    return Err(EINVAL);
                }
                let target = path::link_text(&io(std::fs::read_link(&r.host))?);
                let bytes = target.as_bytes();
                let n = bytes.len().min(a.u32(4) as usize);
                m.put(a.u32(3), &bytes[..n])?;
                m.put_u32(a.u32(5), n as u32)
            }
            "path_remove_directory" => {
                let r = self.resolve(
                    m,
                    a.u32(0),
                    R_PATH_REMOVE_DIRECTORY,
                    a.u32(1),
                    a.u32(2),
                    false,
                )?;
                if r.is_root() {
                    return Err(EBUSY);
                }
                let meta = io(std::fs::symlink_metadata(&r.host))?;
                if !meta.is_dir() {
                    return Err(ENOTDIR);
                }
                io(std::fs::remove_dir(&r.host))
            }
            "path_rename" => self.path_rename(m, a),
            "path_symlink" => {
                let target = String::from(path::guest_str(m.get(a.u32(0), a.u32(1))?)?);
                let r = self.resolve(m, a.u32(2), R_PATH_SYMLINK, a.u32(3), a.u32(4), false)?;
                if target.starts_with('/') {
                    return Err(ENOTCAPABLE);
                }
                if r.is_root() || exists(&r.host) {
                    return Err(EEXIST);
                }
                if r.trailing_slash {
                    return Err(ENOENT);
                }
                make_symlink(&target, &r)
            }
            "path_unlink_file" => {
                let r = self.resolve(m, a.u32(0), R_PATH_UNLINK_FILE, a.u32(1), a.u32(2), false)?;
                if r.is_root() {
                    return Err(EISDIR);
                }
                let meta = io(std::fs::symlink_metadata(&r.host))?;
                if meta.is_dir() {
                    return Err(EISDIR);
                }
                if r.trailing_slash {
                    return Err(ENOTDIR);
                }
                remove_file(&r.host, &meta)
            }
            _ => Err(ENOSYS),
        }
    }

    fn fd_read(
        &mut self,
        m: &mut Mem,
        fd: u32,
        iovs: u32,
        n: u32,
        nread: u32,
        at: Option<u64>,
    ) -> Result<(), Errno> {
        let iov = m.iovs(iovs, n)?;
        for &(p, l) in &iov {
            m.get(p, l)?;
        }
        let e = self.entry(fd)?;
        need(e, R_FD_READ)?;
        let mut total = 0usize;
        if matches!(e.kind, Kind::Stdin) {
            if at.is_some() {
                return Err(ESPIPE);
            }
            for &(p, l) in &iov {
                if l == 0 {
                    continue;
                }
                let mut tmp = std::vec![0u8; l as usize];
                let got = self.read_stdin(&mut tmp)?;
                m.put(p, &tmp[..got])?;
                total += got;
                // One read per call: a short read means nothing more is ready.
                break;
            }
            return m.put_u32(nread, total as u32);
        }
        let f = match &mut e.kind {
            Kind::File(f) => f,
            Kind::Dir(_) => return Err(EISDIR),
            _ => return Err(EBADF),
        };
        let mut off = at;
        for &(p, l) in &iov {
            let buf = m.get_mut(p, l)?;
            let got = match off {
                Some(o) => io(read_at(f, buf, o))?,
                None => io(f.read(buf))?,
            };
            total += got;
            if let Some(o) = &mut off {
                *o += got as u64;
            }
            if got < l as usize {
                break;
            }
        }
        m.put_u32(nread, total as u32)
    }

    fn fd_write(
        &mut self,
        m: &mut Mem,
        fd: u32,
        iovs: u32,
        n: u32,
        nwritten: u32,
        at: Option<u64>,
    ) -> Result<(), Errno> {
        let iov = m.iovs(iovs, n)?;
        for &(p, l) in &iov {
            m.get(p, l)?;
        }
        // Iovecs may all alias the same memory, so their sum is unbounded by
        // the memory itself: a call writes at most a memory's worth (a short
        // write, as `writev` may do), which also keeps the count within
        // `nwritten`, and file writes go buffer by buffer, never gathered.
        let cap = m.0.len().min(u32::MAX as usize);
        let e = self.entry(fd)?;
        need(e, R_FD_WRITE)?;
        let mut total = 0usize;
        match &mut e.kind {
            Kind::Stdout | Kind::Stderr => {
                if at.is_some() {
                    return Err(ESPIPE);
                }
                let err = matches!(e.kind, Kind::Stderr);
                // Gathered (bounded by `cap`), so an output callback still
                // sees one `fd_write` at a time.
                let mut data = Vec::new();
                for &(p, l) in &iov {
                    let k = (l as usize).min(cap - data.len());
                    data.extend_from_slice(m.get(p, k as u32)?);
                }
                total = data.len();
                self.write_stdio(err, &data)?;
            }
            Kind::File(f) => {
                if at.is_none() && e.flags & FDFLAGS_APPEND != 0 {
                    io(f.seek(SeekFrom::End(0)))?;
                }
                for &(p, l) in &iov {
                    let k = (l as usize).min(cap - total);
                    if k == 0 {
                        continue;
                    }
                    let data = m.get(p, k as u32)?;
                    match at {
                        Some(o) => {
                            let mut done = 0;
                            while done < data.len() {
                                let w = io(write_at(f, &data[done..], o + (total + done) as u64))?;
                                if w == 0 {
                                    return Err(EIO);
                                }
                                done += w;
                            }
                        }
                        None => io(f.write_all(data))?,
                    }
                    total += k;
                }
            }
            Kind::Dir(_) => return Err(EISDIR),
            Kind::Stdin => return Err(EBADF),
        }
        m.put_u32(nwritten, total as u32)
    }

    fn fd_seek(&mut self, fd: u32, off: i64, whence: u32) -> Result<u64, Errno> {
        let e = self.entry(fd)?;
        let rights = if whence == WHENCE_CUR && off == 0 {
            R_FD_TELL
        } else {
            R_FD_SEEK
        };
        if e.base & (R_FD_SEEK | rights) == 0 {
            return Err(ENOTCAPABLE);
        }
        let f = file_of(e)?;
        let to = match whence {
            WHENCE_SET => {
                if off < 0 {
                    return Err(EINVAL);
                }
                SeekFrom::Start(off as u64)
            }
            WHENCE_CUR => SeekFrom::Current(off),
            WHENCE_END => SeekFrom::End(off),
            _ => return Err(EINVAL),
        };
        io(f.seek(to))
    }

    fn fd_readdir(
        &mut self,
        m: &mut Mem,
        fd: u32,
        buf: u32,
        len: u32,
        cookie: u64,
        used: u32,
    ) -> Result<(), Errno> {
        m.get(buf, len)?;
        let e = self.entry(fd)?;
        need(e, R_FD_READDIR)?;
        let Kind::Dir(d) = &mut e.kind else {
            return Err(ENOTDIR);
        };
        if cookie == 0 || d.entries.is_empty() {
            d.entries = list_dir(&d.locate()?.host)?;
        }
        let mut out: Vec<u8> = Vec::new();
        for (i, ent) in d.entries.iter().enumerate().skip(cookie as usize) {
            if out.len() >= len as usize {
                break;
            }
            out.extend_from_slice(&(i as u64 + 1).to_le_bytes());
            out.extend_from_slice(&ent.ino.to_le_bytes());
            out.extend_from_slice(&(ent.name.len() as u32).to_le_bytes());
            out.extend_from_slice(&[ent.ty, 0, 0, 0]);
            out.extend_from_slice(&ent.name);
        }
        out.truncate(len as usize);
        m.put(buf, &out)?;
        m.put_u32(used, out.len() as u32)
    }

    fn path_open(&mut self, m: &mut Mem, a: &Args) -> Result<(), Errno> {
        let (dirfd, dirflags, p, plen) = (a.u32(0), a.u32(1), a.u32(2), a.u32(3));
        let oflags = a.u32(4) as u16;
        let (base, inh) = (a.u64(5), a.u64(6));
        let fdflags = a.u32(7) as u16;
        let out = a.u32(8);
        m.get(out, 4)?;
        let creat = oflags & OFLAGS_CREAT != 0;
        let excl = oflags & OFLAGS_EXCL != 0;
        let trunc = oflags & OFLAGS_TRUNC != 0;
        let directory = oflags & OFLAGS_DIRECTORY != 0;
        if oflags & !(OFLAGS_CREAT | OFLAGS_DIRECTORY | OFLAGS_EXCL | OFLAGS_TRUNC) != 0 {
            return Err(EINVAL);
        }
        if directory && (creat || trunc) {
            return Err(EINVAL);
        }
        let mut rights = R_PATH_OPEN;
        if creat {
            rights |= R_PATH_CREATE_FILE;
        }
        if trunc {
            rights |= R_PATH_FILESTAT_SET_SIZE;
        }
        let follow = dirflags & LOOKUP_SYMLINK_FOLLOW != 0 && !(creat && excl);
        let (dir, r) = self.resolve_in(m, dirfd, rights, p, plen, follow)?;
        let parent_inh = self.entry(dirfd)?.inh;
        let meta = if follow {
            std::fs::metadata(&r.host)
        } else {
            std::fs::symlink_metadata(&r.host)
        };
        let write_rights = R_FD_WRITE | R_FD_ALLOCATE | R_FD_FILESTAT_SET_SIZE | R_FD_DATASYNC;
        let wants_write = base & write_rights != 0;
        let entry = match meta {
            Ok(md) => {
                if creat && excl {
                    return Err(EEXIST);
                }
                if md.file_type().is_symlink() {
                    // `O_NOFOLLOW` on a link (a dangling one too).
                    return Err(if directory { ENOTDIR } else { ELOOP });
                }
                if md.is_dir() {
                    if trunc || base & R_FD_WRITE != 0 {
                        return Err(EISDIR);
                    }
                    let mut parts = dir.parts;
                    parts.extend(r.parts);
                    FdEntry {
                        kind: Kind::Dir(DirState {
                            root: dir.root,
                            parts,
                            entries: Vec::new(),
                        }),
                        base: base & parent_inh & RIGHTS_DIR,
                        inh: inh & parent_inh,
                        flags: fdflags,
                        preopen: None,
                    }
                } else {
                    if directory || r.trailing_slash {
                        return Err(ENOTDIR);
                    }
                    let f = open_file(&r.host, base, wants_write, false, trunc)?;
                    FdEntry {
                        kind: Kind::File(f),
                        base: base & parent_inh & RIGHTS_FILE,
                        inh: inh & parent_inh,
                        flags: fdflags,
                        preopen: None,
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && creat => {
                if r.trailing_slash || r.is_root() {
                    return Err(EISDIR);
                }
                let f = open_file(&r.host, base, true, true, trunc)?;
                FdEntry {
                    kind: Kind::File(f),
                    base: base & parent_inh & RIGHTS_FILE,
                    inh: inh & parent_inh,
                    flags: fdflags,
                    preopen: None,
                }
            }
            Err(e) => return Err(from_io(&e)),
        };
        let fd = self.alloc_fd(entry)?;
        m.put_u32(out, fd)
    }

    fn path_rename(&mut self, m: &mut Mem, a: &Args) -> Result<(), Errno> {
        let old = self.resolve(m, a.u32(0), R_PATH_RENAME_SOURCE, a.u32(1), a.u32(2), false)?;
        let new = self.resolve(m, a.u32(3), R_PATH_RENAME_TARGET, a.u32(4), a.u32(5), false)?;
        if old.is_root() || new.is_root() {
            return Err(EBUSY);
        }
        let src = io(std::fs::symlink_metadata(&old.host))?;
        let dst = std::fs::symlink_metadata(&new.host).ok();
        if !src.is_dir() && (old.trailing_slash || new.trailing_slash) {
            return Err(ENOTDIR);
        }
        if let Some(d) = &dst {
            if src.is_dir() && !d.is_dir() {
                return Err(ENOTDIR);
            }
            if !src.is_dir() && d.is_dir() {
                return Err(EISDIR);
            }
            if src.is_dir() && d.is_dir() && old.host != new.host {
                // POSIX replaces an empty directory; Windows' MoveFileEx
                // cannot, so the empty target goes first.
                let empty = io(std::fs::read_dir(&new.host))?.next().is_none();
                if !empty {
                    return Err(ENOTEMPTY);
                }
                if cfg!(windows) {
                    io(std::fs::remove_dir(&new.host))?;
                }
            }
        }
        if src.is_dir() && new.parts.starts_with(&old.parts) && new.parts.len() > old.parts.len() {
            // Moving a directory into itself.
            return Err(EINVAL);
        }
        io(std::fs::rename(&old.host, &new.host))
    }
}

/// Opens a regular file for `path_open`.
fn open_file(p: &Path, base: u64, write: bool, create: bool, trunc: bool) -> Result<File, Errno> {
    let read = base & (R_FD_READ | R_FD_READDIR) != 0 || !write;
    let mut o = OpenOptions::new();
    o.read(read).write(write || trunc || create);
    if create {
        o.create(true);
    }
    if trunc {
        o.truncate(true);
    }
    io(o.open(p))
}

/// `.`, `..`, then the directory's entries.
fn list_dir(host: &Path) -> Result<Vec<DirEnt>, Errno> {
    let me = io(std::fs::metadata(host))?;
    let parent_ino = host
        .parent()
        .and_then(|p| std::fs::metadata(p).ok())
        .map_or(0, |m| stat_of(&m).ino);
    let mut v = std::vec![
        DirEnt {
            name: b".".to_vec(),
            ino: stat_of(&me).ino,
            ty: FT_DIRECTORY,
        },
        DirEnt {
            name: b"..".to_vec(),
            ino: parent_ino,
            ty: FT_DIRECTORY,
        },
    ];
    for ent in io(std::fs::read_dir(host))? {
        let ent = io(ent)?;
        let Some(name) = ent.file_name().to_str().map(String::from) else {
            continue;
        };
        let ft = ent.file_type().map_or(FT_UNKNOWN, file_type);
        #[cfg(unix)]
        let ino = std::os::unix::fs::DirEntryExt::ino(&ent);
        #[cfg(not(unix))]
        let ino = 0;
        v.push(DirEnt {
            name: name.into_bytes(),
            ino,
            ty: ft,
        });
    }
    Ok(v)
}

fn remove_file(p: &Path, meta: &Metadata) -> Result<(), Errno> {
    let r = std::fs::remove_file(p);
    #[cfg(windows)]
    if r.is_err() && meta.file_type().is_symlink() {
        // A directory symlink is removed as a directory on Windows.
        return io(std::fs::remove_dir(p));
    }
    let _ = meta;
    io(r)
}

#[cfg(unix)]
fn make_symlink(target: &str, link: &Resolved) -> Result<(), Errno> {
    io(std::os::unix::fs::symlink(target, &link.host))
}

#[cfg(windows)]
fn make_symlink(target: &str, link: &Resolved) -> Result<(), Errno> {
    // Windows links are typed: a link to a directory must be a directory
    // link. The target is looked up (confined) from the link's directory.
    let host_target = target.replace('/', "\\");
    let parent = path::host_path(link.host.parent().unwrap_or(Path::new(".")), &[]);
    let is_dir = std::fs::metadata(parent.join(&host_target)).is_ok_and(|m| m.is_dir())
        || target.ends_with('/');
    if is_dir {
        io(std::os::windows::fs::symlink_dir(&host_target, &link.host))
    } else {
        io(std::os::windows::fs::symlink_file(&host_target, &link.host))
    }
}

#[cfg(not(any(unix, windows)))]
fn make_symlink(_: &str, _: &Resolved) -> Result<(), Errno> {
    Err(ENOTSUP)
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{Args, Mem, Wasi, WasiConfig, WasiInput, WasiOutput};
    use super::*;
    use crate::wasm_rt::Val;

    /// Places `s` at `at` in `mem`, returning `(ptr, len)` as call args.
    fn put(mem: &mut [u8], at: usize, s: &str) -> [Val; 2] {
        mem[at..at + s.len()].copy_from_slice(s.as_bytes());
        [Val::I32(at as i32), Val::I32(s.len() as i32)]
    }

    fn call(w: &mut Wasi, mem: &mut [u8], name: &str, args: &[Val]) -> Result<(), Errno> {
        w.dispatch_fs(name, &Args(args), &mut Mem(mem))
    }

    fn open(w: &mut Wasi, mem: &mut [u8], dirfd: i32, p: &str, oflags: i32) -> Result<u32, Errno> {
        let [pp, pl] = put(mem, 1024, p);
        call(
            w,
            mem,
            "path_open",
            &[
                Val::I32(dirfd),
                Val::I32(1),
                pp,
                pl,
                Val::I32(oflags),
                Val::I64(if oflags & i32::from(OFLAGS_DIRECTORY) != 0 {
                    RIGHTS_DIR as i64
                } else {
                    (R_FD_READ | R_FD_WRITE) as i64
                }),
                Val::I64(-1),
                Val::I32(0),
                Val::I32(512),
            ],
        )?;
        Ok(u32::from_le_bytes(mem[512..516].try_into().unwrap()))
    }

    /// A directory descriptor whose directory is swapped for a symlink
    /// pointing out of the preopen must not become a root outside it.
    #[test]
    fn swapped_dir_fd_cannot_escape() {
        let base = std::env::temp_dir().join(std::format!(
            "kataan-wasi-dirfd-escape-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let sb = base.join("sb");
        std::fs::create_dir_all(&sb).unwrap();
        std::fs::write(base.join("secret.txt"), b"host secret").unwrap();
        let mut w = Wasi::new(WasiConfig {
            preopens: std::vec![("/".into(), sb.clone())],
            stdin: WasiInput::Bytes(Vec::new()),
            stdout: WasiOutput::Capture,
            stderr: WasiOutput::Capture,
            ..WasiConfig::default()
        })
        .unwrap();
        let mut mem = std::vec![0u8; 4096];
        let m = &mut mem[..];
        let [dp, dl] = put(m, 2048, "d");
        call(&mut w, m, "path_create_directory", &[Val::I32(3), dp, dl]).unwrap();
        let fd = open(&mut w, m, 3, "d", i32::from(OFLAGS_DIRECTORY)).unwrap();
        // The descriptor works while `d` is a real directory.
        std::fs::write(sb.join("d").join("inner.txt"), b"x").unwrap();
        assert!(open(&mut w, m, fd as i32, "inner.txt", 0).is_ok());
        call(&mut w, m, "path_remove_directory", &[Val::I32(3), dp, dl]).unwrap_err();
        std::fs::remove_file(sb.join("d").join("inner.txt")).unwrap();
        call(&mut w, m, "path_remove_directory", &[Val::I32(3), dp, dl]).unwrap();
        let [tp, tl] = put(m, 3072, "..");
        // The link itself may be planted (it is confined when used)...
        call(&mut w, m, "path_symlink", &[tp, tl, Val::I32(3), dp, dl]).unwrap();
        // ...but nothing reached through the old descriptor escapes.
        assert_eq!(
            open(&mut w, m, fd as i32, "secret.txt", 0),
            Err(ENOTCAPABLE)
        );
        assert_eq!(
            open(&mut w, m, fd as i32, "secret.txt", i32::from(OFLAGS_CREAT)),
            Err(ENOTCAPABLE)
        );
        let [sp, sl] = put(m, 2048, "x");
        assert_eq!(
            call(
                &mut w,
                m,
                "path_create_directory",
                &[Val::I32(fd as i32), sp, sl]
            ),
            Err(ENOTCAPABLE)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A call over aliasing iovecs writes at most a memory's worth rather
    /// than gathering their (unbounded) sum.
    #[test]
    fn aliasing_iovecs_are_bounded() {
        let mut w = Wasi::new(WasiConfig {
            stdin: WasiInput::Bytes(Vec::new()),
            stdout: WasiOutput::Capture,
            stderr: WasiOutput::Capture,
            ..WasiConfig::default()
        })
        .unwrap();
        let mut mem = std::vec![0u8; 65536];
        let n = 4096u32;
        for i in 0..n as usize {
            mem[i * 8..i * 8 + 4].copy_from_slice(&0u32.to_le_bytes());
            mem[i * 8 + 4..i * 8 + 8].copy_from_slice(&65536u32.to_le_bytes());
        }
        let args = [
            Val::I32(1),
            Val::I32(0),
            Val::I32(n as i32),
            Val::I32(60000),
        ];
        call(&mut w, &mut mem, "fd_write", &args).unwrap();
        let written = u32::from_le_bytes(mem[60000..60004].try_into().unwrap());
        assert_eq!(written, 65536);
        assert_eq!(w.take_stdout().len(), 65536);
        // Two small iovecs are both written.
        mem[..8].copy_from_slice(&[100, 0, 0, 0, 3, 0, 0, 0]);
        mem[8..16].copy_from_slice(&[200, 0, 0, 0, 2, 0, 0, 0]);
        mem[100..103].copy_from_slice(b"abc");
        mem[200..202].copy_from_slice(b"de");
        let args = [Val::I32(1), Val::I32(0), Val::I32(2), Val::I32(60000)];
        call(&mut w, &mut mem, "fd_write", &args).unwrap();
        assert_eq!(w.take_stdout(), b"abcde");
    }
}
