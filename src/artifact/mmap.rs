//! Read-only file mappings of artifact-store entries (Linux x86-64): the
//! zero-copy tier of [`super::store`].
//!
//! An entry is mapped `PROT_READ` + `MAP_PRIVATE` and handed out as
//! [`SharedBytes::Mapped`](super::SharedBytes::Mapped): nothing is copied
//! into the heap, a lazily loaded function body is decoded straight from the
//! mapped page the first time it runs, and every process mapping the same file
//! shares its page-cache pages.
//!
//! The system calls are issued exactly the way the JIT's executable-memory
//! primitives issue theirs (`jit::exec::os`: the System V `syscall`
//! instruction with the documented register assignment, no libc), and like
//! them this is the only `unsafe` here, each block scoped and justified.
//!
//! **The SIGBUS caveat.** A mapped file that *shrinks* while mapped turns a
//! read past its new end into `SIGBUS`, which no Rust code can catch. The
//! store never shrinks a file in place — it writes a temporary file and
//! renames it over the old name, and the mapping keeps the old inode alive —
//! so the hazard needs an outside process truncating the store's own files.
//! That is why mapping is opt-in ([`ArtifactStore::open_dir_mapped`]) and
//! meant for a cache directory private to the engine; every other load path
//! reads files into owned memory (`bytecode::load_file`, `snapshot::restore_file`).
//!
//! [`ArtifactStore::open_dir_mapped`]: super::store::ArtifactStore::open_dir_mapped

/// `PROT_READ`
const PROT_READ: usize = 0x1;
/// `MAP_PRIVATE`
const MAP_PRIVATE: usize = 0x02;
const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;

/// Issues a Linux x86-64 syscall with up to six arguments.
///
/// SAFETY: the caller passes a valid syscall number and arguments that are
/// valid for it; this executes one `syscall` instruction with the System V
/// syscall register assignment and the kernel's `rcx`/`r11` clobbers.
#[allow(unsafe_code)]
unsafe fn syscall6(
    n: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let ret: isize;
    // SAFETY: a single `syscall` with the documented register inputs/clobbers.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            out("rcx") _,
            out("r11") _,
            options(nostack, preserves_flags),
        );
    }
    ret
}

/// A read-only private mapping of a whole file, unmapped on drop.
pub struct Mapping {
    ptr: *const u8,
    len: usize,
}

impl Mapping {
    /// Maps the file at `path` read-only.
    ///
    /// # Errors
    /// The file cannot be opened, is empty (nothing to map), or the mapping
    /// fails.
    pub fn open(path: &std::path::Path) -> std::io::Result<Mapping> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(path)?;
        let len = usize::try_from(file.metadata()?.len())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
        if len == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "empty artifact",
            ));
        }
        let fd = file.as_raw_fd();
        // mmap(NULL, len, PROT_READ, MAP_PRIVATE, fd, 0)
        // SAFETY: a fresh read-only private mapping of an open file at an
        // address of the kernel's choosing; it returns the address or a small
        // negative errno, and touches no memory of ours.
        #[allow(unsafe_code)]
        let raw = unsafe { syscall6(SYS_MMAP, 0, len, PROT_READ, MAP_PRIVATE, fd as usize, 0) };
        // The mapping holds its own reference to the file: `file` may close.
        drop(file);
        if (-4095..0).contains(&raw) {
            return Err(std::io::Error::from_raw_os_error(-raw as i32));
        }
        Ok(Mapping {
            ptr: raw as *const u8,
            len,
        })
    }

    /// The mapped bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr..ptr + len` is the readable mapping made in `open`,
        // alive until `drop` (which needs `&mut self`, so no borrow outlives
        // it); it is never written (`PROT_READ`, private), so the slice is
        // immutable for its whole lifetime.
        #[allow(unsafe_code)]
        unsafe {
            core::slice::from_raw_parts(self.ptr, self.len)
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the region `open` mapped, once.
        #[allow(unsafe_code)]
        unsafe {
            syscall6(SYS_MUNMAP, self.ptr as usize, self.len, 0, 0, 0, 0);
        }
    }
}

impl core::fmt::Debug for Mapping {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Mapping({} bytes)", self.len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_a_file_read_only() {
        let path =
            std::env::temp_dir().join(alloc::format!("kataan_map_{}.bin", std::process::id()));
        std::fs::write(&path, b"mapped artifact bytes").unwrap();
        let m = Mapping::open(&path).expect("map");
        // Replacing the file by rename (what the store does) leaves the
        // mapping on the old inode.
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, b"something else entirely").unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        assert_eq!(m.bytes(), b"mapped artifact bytes");
        drop(m);
        std::fs::write(&path, b"").unwrap();
        assert!(Mapping::open(&path).is_err(), "an empty file is not mapped");
        std::fs::remove_file(&path).ok();
    }
}
