//! The content-addressed artifact store (`ROADMAP.md` §2.3 / §6): one store
//! for compiled bytecode (`KTBC`) and heap snapshots (`KSNP`), keyed by a
//! **content hash + host tag**.
//!
//! - The *content key* names the logical artifact: for bytecode, the hash of
//!   the source it was compiled from (so a lookup by source finds the code
//!   cache entry); for a snapshot, the hash of the bytes its producer wrote.
//! - The *host tag* ([`super::host_tag`]) is the producer's pointer width,
//!   byte order and architecture: artifacts are host-native.
//!
//! A load applies the §6 rules:
//!
//! | found | outcome |
//! |---|---|
//! | this host's entry, envelope and decode fine | [`LoadOutcome::Hit`] |
//! | this host's entry, wrong version / flags | recompile, replace ([`LoadOutcome::Recompiled`] with [`Stale::Version`]) |
//! | this host's entry, bad checksum / length | recompile, replace ([`Stale::Corrupt`]) |
//! | this host's entry decodes but fails verification | recompile, replace ([`Stale::Invalid`]) |
//! | only another-byte-order host's entry | convert once, re-cache under this host ([`LoadOutcome::Converted`]); later loads hit |
//! | nothing | compile, cache ([`LoadOutcome::Compiled`]) |
//!
//! Two tiers: an in-memory map of shared read-only buffers
//! ([`SharedBytes`], cheap to hand to many contexts) and, with `std`, an
//! optional directory of files named `<key>-<host>.kta`. A directory opened
//! with [`open_dir_mapped`](ArtifactStore::open_dir_mapped) (Linux x86-64)
//! maps its files read-only instead of reading them: **zero-copy** — the
//! memory tier then holds the mapping itself, and the processes mapping one
//! file share its pages.
//!
//! **Lazy, shared code.** [`load_bytecode`](ArtifactStore::load_bytecode)
//! decodes a cached program with [`crate::bytecode::deserialize_lazy`]: proto
//! headers now, each function body on its first call, straight from the
//! cached bytes. Every runtime loading the same entry gets protos that read
//! the *same* buffer ([`crate::nbvm::Body::backing`]) — the cross-tenant
//! dedup a multi-tenant host wants. [`evict`](ArtifactStore::evict) drops the memory
//! tier only (the next load re-reads the file); [`purge`](ArtifactStore::purge)
//! removes both.
//!
//! **Trust.** Entries the store itself put in memory take the trusted fast
//! path — envelope (version + checksum) only, no structural verifier. Bytes
//! read from the directory are, by default, verified once on the way in
//! ([`DiskTrust::Verify`]); a private cache directory may opt into
//! [`DiskTrust::Checksum`].

use super::{ByteOrder, SharedBytes, host_tag, host_tag_for};
use crate::nbvm::FnProto;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Why a cached entry was replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stale {
    /// Written by another format version (or with unknown flags).
    Version,
    /// Its checksum or length did not match (a torn write, bit rot).
    Corrupt,
    /// It decoded but failed verification (or did not decode).
    Invalid,
}

/// How a load was served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    /// From the cache as stored.
    Hit,
    /// Nothing cached: compiled and cached now.
    Compiled,
    /// A stale entry was replaced by a fresh compile.
    Recompiled(Stale),
    /// Another byte order's entry was converted to this host's and re-cached.
    Converted,
}

/// How far bytes read from the store's directory are trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskTrust {
    /// Run the structural verifier on first read (the default).
    Verify,
    /// The envelope checksum suffices (a private cache directory).
    Checksum,
}

/// Counters of what the store did (for tests and diagnostics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Loads served from the cache as stored.
    pub hits: u32,
    /// Fresh compiles (nothing cached).
    pub compiles: u32,
    /// Stale entries replaced.
    pub recompiles: u32,
    /// Byte-order conversions.
    pub conversions: u32,
    /// Memory-tier evictions.
    pub evictions: u32,
    /// Entries read back from the directory.
    pub disk_reads: u32,
    /// Entries written to the directory.
    pub disk_writes: u32,
    /// Directory entries mapped (zero-copy) rather than read.
    pub maps: u32,
}

/// Where an entry came from (which decides how far it is trusted).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Memory,
    // (Only the `std` directory tier reads from disk.)
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    Disk,
}

/// The content key of `bytes` (FNV-1a 64).
#[must_use]
pub fn content_key(bytes: &[u8]) -> u64 {
    super::fnv1a64(bytes)
}

/// The content-addressed artifact store (see the module docs).
pub struct ArtifactStore {
    mem: BTreeMap<(u64, u32), SharedBytes>,
    #[cfg(feature = "std")]
    dir: Option<std::path::PathBuf>,
    #[cfg(feature = "std")]
    trust: DiskTrust,
    /// Map directory entries instead of reading them.
    #[cfg(feature = "std")]
    mapped: bool,
    stats: StoreStats,
}

impl Default for ArtifactStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtifactStore {
    /// An in-memory store.
    #[must_use]
    pub fn new() -> Self {
        ArtifactStore {
            mem: BTreeMap::new(),
            #[cfg(feature = "std")]
            dir: None,
            #[cfg(feature = "std")]
            trust: DiskTrust::Verify,
            #[cfg(feature = "std")]
            mapped: false,
            stats: StoreStats::default(),
        }
    }

    /// A store backed by the directory `dir` (created if missing): artifacts
    /// persist across processes, and bytes read back are trusted per `trust`.
    ///
    /// Whatever the directory holds is code this process will run, so it must
    /// be private to the current user: on Unix one created here is made mode
    /// `0700`, and an existing one must be owned by the effective user and
    /// not writable by group or others (another user able to plant files in
    /// it could substitute the code of any cached source).
    ///
    /// # Errors
    /// The directory cannot be created, or (Unix) it is not private to the
    /// current user ([`std::io::ErrorKind::PermissionDenied`]).
    #[cfg(feature = "std")]
    pub fn open_dir(dir: impl Into<std::path::PathBuf>, trust: DiskTrust) -> std::io::Result<Self> {
        let dir = dir.into();
        private_dir::create(&dir)?;
        private_dir::check(&dir)?;
        let mut s = Self::new();
        s.dir = Some(dir);
        s.trust = trust;
        Ok(s)
    }

    /// A store over the directory `dir` whose entries are **mapped**
    /// read-only on load (zero-copy; Linux x86-64 — elsewhere they are read,
    /// as by [`open_dir`](Self::open_dir)). The directory must be private to
    /// the engine: a mapped file truncated by another process faults the
    /// reader (see `artifact::mmap`). Its bytes are trusted per
    /// [`DiskTrust::Checksum`]; lazily loaded bodies are still verified when
    /// they fault in.
    ///
    /// # Errors
    /// The directory cannot be created.
    #[cfg(feature = "std")]
    pub fn open_dir_mapped(dir: impl Into<std::path::PathBuf>) -> std::io::Result<Self> {
        let mut s = Self::open_dir(dir, DiskTrust::Checksum)?;
        s.mapped = true;
        Ok(s)
    }

    /// What the store has done so far.
    #[must_use]
    pub fn stats(&self) -> StoreStats {
        self.stats
    }

    /// Distinct entries in the memory tier.
    #[must_use]
    pub fn len(&self) -> usize {
        self.mem.len()
    }

    /// Whether the memory tier is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.mem.is_empty()
    }

    #[cfg(feature = "std")]
    fn path(&self, key: u64, host: u32) -> Option<std::path::PathBuf> {
        self.dir
            .as_ref()
            .map(|d| d.join(alloc::format!("{key:016x}-{host:08x}.kta")))
    }

    /// The bytes cached for `(key, host)`, from memory or (read into memory)
    /// from the directory.
    fn fetch(&mut self, key: u64, host: u32) -> Option<(SharedBytes, Origin)> {
        if let Some(b) = self.mem.get(&(key, host)) {
            return Some((b.clone(), Origin::Memory));
        }
        #[cfg(feature = "std")]
        if let Some(p) = self.path(key, host) {
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if self.mapped
                && let Ok(m) = super::mmap::Mapping::open(&p)
            {
                self.stats.disk_reads += 1;
                self.stats.maps += 1;
                let b = SharedBytes::Mapped(alloc::rc::Rc::new(m));
                self.mem.insert((key, host), b.clone());
                return Some((b, Origin::Disk));
            }
            if let Ok(bytes) = std::fs::read(p) {
                self.stats.disk_reads += 1;
                let b = SharedBytes::from(bytes);
                self.mem.insert((key, host), b.clone());
                return Some((b, Origin::Disk));
            }
        }
        None
    }

    /// Caches `bytes` under `(key, host)` in memory and, with a directory, on
    /// disk (written to a temporary name, then renamed into place, so a reader
    /// never sees a torn file). The temporary name is unique to the process
    /// and the write, so concurrent writers — processes, or threads of one —
    /// never share one; the last rename wins with a whole file.
    pub fn insert(&mut self, key: u64, host: u32, bytes: &[u8]) {
        self.mem.insert((key, host), SharedBytes::from(bytes));
        #[cfg(feature = "std")]
        if let Some(p) = self.path(key, host) {
            static WRITES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
            let n = WRITES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let tmp = p.with_extension(alloc::format!("tmp{}-{n}", std::process::id()));
            match private_dir::write_new(&tmp, bytes) {
                Ok(()) if std::fs::rename(&tmp, &p).is_ok() => self.stats.disk_writes += 1,
                Ok(()) => {
                    let _ = std::fs::remove_file(&tmp);
                }
                // Nothing of ours to clean up: the name was taken (another
                // writer's file, or a planted link — never written through).
                Err(_) => {}
            }
        }
    }

    /// The raw bytes cached for `(key, host)`, if any.
    pub fn get(&mut self, key: u64, host: u32) -> Option<SharedBytes> {
        self.fetch(key, host).map(|(b, _)| b)
    }

    /// Drops every memory-tier entry of `key` (all hosts); the directory keeps
    /// its files, so the next load reads them back. Whether anything was held.
    pub fn evict(&mut self, key: u64) -> bool {
        let before = self.mem.len();
        self.mem.retain(|(k, _), _| *k != key);
        let any = self.mem.len() != before;
        if any {
            self.stats.evictions += 1;
        }
        any
    }

    /// Drops `key` from both tiers.
    pub fn purge(&mut self, key: u64) {
        self.evict(key);
        #[cfg(feature = "std")]
        for order in [ByteOrder::Little, ByteOrder::Big] {
            if let Some(p) = self.path(key, host_tag_for(order)) {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    fn trusted(&self, origin: Origin) -> bool {
        match origin {
            Origin::Memory => true,
            #[cfg(feature = "std")]
            Origin::Disk => self.trust == DiskTrust::Checksum,
            #[cfg(not(feature = "std"))]
            Origin::Disk => false,
        }
    }

    /// The compiled program for `source`: from the cache, or by `compile` (and
    /// cached), applying the version / checksum / byte-order rules of the
    /// module docs. The returned program is always safe to run: a cached one
    /// passed its checksum (memory tier) or the verifier, and its bodies are
    /// verified as they fault in. A cached program is loaded **lazily** from
    /// the cached bytes, which every load of the entry shares (module docs).
    ///
    /// # Errors
    /// Whatever `compile` returns when the source has to be compiled.
    pub fn load_bytecode<E>(
        &mut self,
        source: &str,
        compile: impl FnOnce(&str) -> Result<Vec<FnProto>, E>,
    ) -> Result<(Vec<FnProto>, LoadOutcome), E> {
        let key = content_key(source.as_bytes());
        let host = host_tag();
        let mut stale = None;
        if let Some((bytes, origin)) = self.fetch(key, host) {
            match self.decode_bytecode(&bytes, origin) {
                Ok(protos) => {
                    self.stats.hits += 1;
                    return Ok((protos, LoadOutcome::Hit));
                }
                Err(s) => stale = Some(s),
            }
        }
        if stale.is_none() {
            let foreign = host_tag_for(ByteOrder::native().swapped());
            if let Some((bytes, _)) = self.fetch(key, foreign)
                && let Ok(native) = crate::bytecode::to_native(&bytes)
                && let Ok(protos) = crate::bytecode::deserialize(&native)
            {
                self.insert(key, host, &native);
                self.stats.conversions += 1;
                return Ok((protos, LoadOutcome::Converted));
            }
        }
        let protos = compile(source)?;
        self.insert(key, host, &crate::bytecode::serialize(&protos));
        Ok(match stale {
            Some(s) => {
                self.stats.recompiles += 1;
                (protos, LoadOutcome::Recompiled(s))
            }
            None => {
                self.stats.compiles += 1;
                (protos, LoadOutcome::Compiled)
            }
        })
    }

    /// Decodes a cached `KTBC` entry: trusted (checksum) or verified per its
    /// origin; a foreign-order entry filed under this host is converted.
    fn decode_bytecode(
        &mut self,
        bytes: &SharedBytes,
        origin: Origin,
    ) -> Result<Vec<FnProto>, Stale> {
        use crate::bytecode::DecodeError as D;
        let classify = |e: D| match e {
            D::BadVersion(_) | D::BadMagic => Stale::Version,
            D::Corrupt | D::Truncated => Stale::Corrupt,
            _ => Stale::Invalid,
        };
        let native =
            crate::bytecode::artifact_order(bytes).map_err(classify)? == ByteOrder::native();
        if !self.trusted(origin) || !native {
            // First sight of bytes from outside (or of another order): verify
            // the whole program once, so a bad entry is replaced now rather
            // than failing a body at its first call.
            let protos = crate::bytecode::deserialize(bytes).map_err(classify)?;
            crate::bytecode::verify(&protos).map_err(|_| Stale::Invalid)?;
            if !native {
                return Ok(protos);
            }
        }
        crate::bytecode::deserialize_lazy(bytes.clone()).map_err(classify)
    }

    /// Caches a `KSNP` snapshot artifact under its own content key and the
    /// host tag of the byte order it was written in, returning the key.
    ///
    /// # Errors
    /// [`SnapError`](crate::snapshot::SnapError) when `bytes` is not a valid
    /// snapshot artifact (nothing is cached).
    pub fn put_snapshot(&mut self, bytes: &[u8]) -> Result<u64, crate::snapshot::SnapError> {
        let order = crate::snapshot::artifact_order(bytes)?;
        let key = content_key(bytes);
        self.insert(key, host_tag_for(order), bytes);
        Ok(key)
    }

    /// The snapshot cached under `key`, in this host's byte order: this host's
    /// entry if it is intact, else another order's converted once and
    /// re-cached. `None` when nothing (usable) is cached — a corrupt entry is
    /// dropped from both tiers, so the caller re-snapshots.
    pub fn load_snapshot(&mut self, key: u64) -> Option<(SharedBytes, LoadOutcome)> {
        let host = host_tag();
        if let Some((bytes, _)) = self.fetch(key, host) {
            if crate::snapshot::artifact_order(&bytes) == Ok(ByteOrder::native()) {
                self.stats.hits += 1;
                return Some((bytes, LoadOutcome::Hit));
            }
            self.purge(key);
            return None;
        }
        let foreign = host_tag_for(ByteOrder::native().swapped());
        let (bytes, _) = self.fetch(key, foreign)?;
        match crate::snapshot::to_native(&bytes) {
            Ok(native) => {
                self.insert(key, host, &native);
                self.stats.conversions += 1;
                Some((SharedBytes::from(native), LoadOutcome::Converted))
            }
            Err(_) => {
                self.purge(key);
                None
            }
        }
    }
}

/// The private-directory rules of [`ArtifactStore::open_dir`].
#[cfg(feature = "std")]
mod private_dir {
    use std::io;
    use std::path::Path;

    /// Creates `dir` (and missing parents), mode `0700` on Unix.
    pub(super) fn create(dir: &Path) -> io::Result<()> {
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(dir)
    }

    /// Whether `dir` is private to the effective user (Unix: owned by it,
    /// no group / other write bit). Elsewhere the platform's ACLs decide.
    pub(super) fn check(dir: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(dir)?;
            if !m.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "artifact store path is not a directory",
                ));
            }
            if m.uid() != euid() || m.mode() & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "artifact store directory is not private to the current user \
                     (owned by another user, or group/world-writable)",
                ));
            }
        }
        #[cfg(not(unix))]
        let _ = dir;
        Ok(())
    }

    /// Writes `bytes` to the new file `path`: it must not exist (no
    /// following a planted symlink, no writing into another's file), and on
    /// Unix it is created mode `0600`.
    pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(path)?;
        if let Err(e) = f.write_all(bytes) {
            drop(f);
            let _ = std::fs::remove_file(path);
            return Err(e);
        }
        Ok(())
    }

    /// The effective user id.
    #[cfg(unix)]
    fn euid() -> u32 {
        // `geteuid` cannot fail and has no preconditions; `uid_t` is a
        // 32-bit unsigned integer on every Unix Rust supports.
        #[allow(unsafe_code)]
        unsafe extern "C" {
            safe fn geteuid() -> u32;
        }
        geteuid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(src: &str) -> Result<Vec<FnProto>, crate::nbvm::CompileError> {
        let p = crate::parser::Parser::parse_program(src).expect("parse");
        crate::nbvm::compile_program(&p)
    }

    #[test]
    fn memory_tier_compiles_hits_and_recompiles() {
        let mut s = ArtifactStore::new();
        let src = "var t = 0; for (var i = 0; i < 4; i++) t += i; t";
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Compiled);
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Hit);
        // Corrupt the cached bytes: the next load recompiles and replaces them.
        let key = content_key(src.as_bytes());
        let mut bad = s.get(key, host_tag()).unwrap().to_vec();
        let n = bad.len();
        bad[n - 1] ^= 0xff;
        s.insert(key, host_tag(), &bad);
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Recompiled(Stale::Corrupt));
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Hit);
        // Another version's entry: recompiled too.
        let old = crate::artifact::seal(b"KTBC", ByteOrder::native(), 4, 0, &[0; 4]);
        s.insert(key, host_tag(), &old);
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Recompiled(Stale::Version));
    }

    #[test]
    fn a_foreign_order_entry_is_converted_once() {
        let mut s = ArtifactStore::new();
        let src = "function sq(x) { return x * x; } sq(7) + 0.25";
        let protos = compile(src).unwrap();
        let key = content_key(src.as_bytes());
        let other = ByteOrder::native().swapped();
        s.insert(
            key,
            host_tag_for(other),
            &crate::bytecode::serialize_in(&protos, other),
        );
        let (_, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Converted);
        let (back, o) = s.load_bytecode(src, compile).unwrap();
        assert_eq!(o, LoadOutcome::Hit);
        assert_eq!(
            crate::bytecode::serialize(&back),
            crate::bytecode::serialize(&protos)
        );
        assert_eq!(s.stats().conversions, 1);
        assert_eq!(s.stats().compiles, 0);
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(alloc::format!(
            "kataan-store-priv-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    /// A directory the store creates is private (`0700`), and an existing
    /// one writable by group or others is refused.
    #[cfg(unix)]
    #[test]
    fn a_store_directory_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("mode").join("nested");
        let mut s = ArtifactStore::open_dir(&dir, DiskTrust::Checksum).expect("open");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        s.insert(1, host_tag(), b"entry");
        let f = std::fs::metadata(s.path(1, host_tag()).unwrap()).unwrap();
        assert_eq!(f.permissions().mode() & 0o077, 0, "entries are private");
        for bad in [0o777, 0o770, 0o722] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(bad)).unwrap();
            let e = ArtifactStore::open_dir(&dir, DiskTrust::Verify)
                .err()
                .expect("refused");
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ArtifactStore::open_dir(&dir, DiskTrust::Verify).is_ok());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    /// A temporary file is created fresh: a symlink planted under its name is
    /// never written through.
    #[cfg(unix)]
    #[test]
    fn insert_never_writes_through_a_planted_link() {
        let dir = scratch("link");
        let victim = scratch("victim");
        std::fs::write(&victim, b"precious").unwrap();
        let _ = ArtifactStore::open_dir(&dir, DiskTrust::Checksum).expect("open");
        let tmp = dir.join("planted");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        assert!(private_dir::write_new(&tmp, b"clobbered").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&victim);
    }
}
