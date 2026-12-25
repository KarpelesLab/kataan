//! The **code cache** interface (`ROADMAP.md` §2.3 / §4.6): where an
//! interpreter files the compiled form of the code it loads — ES modules and
//! CommonJS module bodies (the module loader), scripts (the CLI) — by
//! content, so a later run (another process) skips parsing and compiling.
//!
//! [`CodeCache`] is what the engine asks; [`DirCodeCache`] (with `std`) is
//! the CLI's implementation over an [`ArtifactStore`](super::store::ArtifactStore) directory. An entry is
//! keyed by the **text** compiled (after any TypeScript stripping), the
//! **kind** of unit and the **engine build**, and holds a second fingerprint
//! of the text checked on a hit — so a key collision misses instead of
//! running another unit's code. What it holds is a relocatable
//! [`super::script`] unit artifact: it loads into any runtime whatever that
//! runtime compiled before, and names no path.

use super::SharedBytes;
use super::script::{CompiledUnit, UnitKind};

/// A store of compiled units by source text (see the module docs).
///
/// A cache only ever costs or saves time: an entry it returns has been
/// checked (envelope, checksum, fingerprint, kind) and a bad one is compiled
/// afresh and replaced; a failed write is ignored.
pub trait CodeCache {
    /// The unit cached for the text `source` of a unit of `kind`, loaded
    /// lazily (relative: `base` 0) with `source` as its program text.
    fn get(&self, kind: UnitKind, source: &str) -> Option<CompiledUnit>;
    /// Files `unit`, compiled from `source` (`kind`).
    fn put(&self, kind: UnitKind, source: &str, unit: &CompiledUnit);
}

/// A second, independent fingerprint of `source` (its length and a
/// multiply-rotate hash over 8-byte words): stored in each entry ahead of the
/// artifact and compared on a hit.
#[must_use]
pub fn fingerprint(source: &[u8]) -> [u8; 16] {
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15;
    let (words, rest) = source.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w))
            .wrapping_mul(0xff51_afd7_ed55_8ccd)
            .rotate_left(29);
    }
    for &b in rest {
        h = (h ^ u64::from(b)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&(source.len() as u64).to_le_bytes());
    out[8..].copy_from_slice(&h.to_le_bytes());
    out
}

/// The bytes a cache entry starts with before the unit artifact.
pub const ENTRY_HEADER: usize = 16;

/// The store key of `source` compiled as `kind` by the engine build `build`.
#[must_use]
pub fn entry_key(kind: UnitKind, source: &str, build: u64) -> u64 {
    let salt = match kind {
        UnitKind::Script => 0x5c21_7a0d_0000_0001,
        UnitKind::Module => 0x5c21_7a0d_0000_0002,
        UnitKind::Function => 0x5c21_7a0d_0000_0003,
    };
    super::store::content_key(source.as_bytes()) ^ build.rotate_left(17) ^ salt
}

/// A [`CodeCache`] over a directory [`ArtifactStore`](super::store::ArtifactStore)
/// (files `<key>-<host>.kta`, written by rename so concurrent processes never
/// read a torn entry). An entry is `fingerprint(source) ++ unit artifact`.
#[cfg(feature = "std")]
pub struct DirCodeCache {
    store: core::cell::RefCell<super::store::ArtifactStore>,
    build: u64,
    trace: bool,
}

#[cfg(feature = "std")]
impl DirCodeCache {
    /// A cache over the directory `dir` (created if missing) for the engine
    /// build identified by `build` (entries of another build never match).
    /// `KATAAN_CACHE_TRACE=1` reports each lookup on stderr.
    ///
    /// The directory must be private to the current user (see
    /// [`ArtifactStore::open_dir`](super::store::ArtifactStore::open_dir)):
    /// what it holds runs as this process's code, so a directory another
    /// user can write to is refused (callers then run without a cache).
    /// Entries are checked by checksum only; their function bodies are still
    /// verified as they fault in.
    ///
    /// # Errors
    /// The directory cannot be created, or is not private to the user.
    pub fn open(dir: &std::path::Path, build: u64) -> std::io::Result<Self> {
        let trace = std::env::var_os("KATAAN_CACHE_TRACE").is_some_and(|v| v == "1");
        let store =
            match super::store::ArtifactStore::open_dir(dir, super::store::DiskTrust::Checksum) {
                Ok(s) => s,
                Err(e) => {
                    if trace {
                        std::eprintln!("kataan: code cache disabled ({}): {e}", dir.display());
                    }
                    return Err(e);
                }
            };
        Ok(DirCodeCache {
            store: core::cell::RefCell::new(store),
            build,
            trace,
        })
    }

    fn note(&self, what: &str, kind: UnitKind) {
        if self.trace {
            std::eprintln!("kataan: code cache {what} ({kind:?})");
        }
    }
}

#[cfg(feature = "std")]
impl CodeCache for DirCodeCache {
    fn get(&self, kind: UnitKind, source: &str) -> Option<CompiledUnit> {
        let key = entry_key(kind, source, self.build);
        let mut store = self.store.try_borrow_mut().ok()?;
        let entry = store.get(key, super::host_tag());
        // The store's memory tier would keep every entry alive for the
        // process: the unit holds what it loads.
        store.evict(key);
        let unit = entry.and_then(|e| load_unit(&e, kind, source));
        self.note(if unit.is_some() { "hit" } else { "miss" }, kind);
        unit
    }

    fn put(&self, kind: UnitKind, source: &str, unit: &CompiledUnit) {
        let key = entry_key(kind, source, self.build);
        let Ok(mut store) = self.store.try_borrow_mut() else {
            return;
        };
        let artifact = super::script::serialize(unit, None);
        let mut entry = alloc::vec::Vec::with_capacity(ENTRY_HEADER + artifact.len());
        entry.extend_from_slice(&fingerprint(source.as_bytes()));
        entry.extend_from_slice(&artifact);
        store.insert(key, super::host_tag(), &entry);
        store.evict(key);
        self.note("write", kind);
    }
}

/// The unit in the cache entry `entry` (`fingerprint(source) ++ unit
/// artifact`) for `source`, loaded lazily with `source` as its program text;
/// `None` when the entry is not for this text or kind or does not load
/// (stale format, corrupt) — compile afresh then.
#[must_use]
pub fn load_unit(entry: &SharedBytes, kind: UnitKind, source: &str) -> Option<CompiledUnit> {
    if entry.get(..ENTRY_HEADER) != Some(&fingerprint(source.as_bytes())[..]) {
        return None;
    }
    super::script::deserialize_at(entry, ENTRY_HEADER, Some(source))
        .ok()
        .filter(|u| u.kind == kind)
}
