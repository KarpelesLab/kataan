//! The Shared Data Block behind a `SharedArrayBuffer` / shared
//! `WebAssembly.Memory`: bytes that agents on different OS threads read and
//! write **at the same time**.
//!
//! # The memory model this has to honour
//!
//! The JS memory model lets two agents race on the same bytes with plain
//! (non-`Atomics`) accesses: such a race yields *some* value (possibly torn
//! across bytes), never undefined behaviour, and `Atomics.*` operations are
//! sequentially consistent. Rust is stricter: two threads touching the same
//! memory where one access is a non-atomic write is a data race, which is UB,
//! and so is a race between atomic accesses of **different sizes** (the
//! C++20 model Rust adopts has no mixed-size atomics).
//!
//! So every access to a block goes through one atomic type of one size: the
//! block is an array of [`AtomicU64`] words, and
//!
//! * a plain read of `n` bytes loads the one or two (or, for a bulk copy,
//!   more) words that hold them with `Relaxed` ordering and extracts the
//!   bytes — a single `mov` on mainstream targets;
//! * a plain write of a whole aligned word is a `Relaxed` store; a write of
//!   part of a word is a `Relaxed` compare-and-swap loop that replaces only
//!   those bytes, so a concurrent write to the *other* bytes of the word is
//!   never lost (it is not "the same memory location" in the JS model);
//! * an `Atomics.*` operation on an aligned 1/2/4/8-byte element is a
//!   `SeqCst` read-modify-write of the word holding it (a native
//!   `fetch_add`-style RMW is not usable for a sub-word element, so it is a
//!   CAS loop — lock-free, as `Atomics.isLockFree` promises).
//!
//! Plain accesses that straddle two words (a `DataView` read at an odd
//! offset, a `Float64Array` element is always aligned) are two word accesses
//! and may tear — exactly the latitude the JS model grants to non-atomic
//! accesses.
//!
//! # Growth without moving
//!
//! A growable `SharedArrayBuffer` and a shared wasm memory grow while other
//! threads are reading them, so the words can never be reallocated: a block
//! is created with its **maximum** capacity (`maxByteLength`, the wasm
//! memory's declared maximum) zero-filled up front, and growing only raises
//! the published length. The capacity is allocated with `alloc_zeroed`, which
//! large allocators satisfy with lazily-committed zero pages, so an unused
//! maximum costs address space, not memory. Bytes past the length are never
//! written (a block never shrinks), so growth needs no zeroing either.
//!
//! The only `unsafe` here is that zeroed allocation (see
//! [`zeroed_words`]): every access afterwards is a safe method of
//! `AtomicU64`.
//!
//! # Compiled code
//!
//! The JIT reads and writes elements of a shared typed array inline, with
//! one plain load or store of the element's own width at its address: on
//! x86-64 and AArch64 an aligned access of 1, 2, 4 or 8 bytes is
//! single-copy atomic, so it is the `Relaxed` access the JS memory model
//! asks of an unordered one, and it never tears an element. It is coherent
//! with the word-wide accesses Rust makes here: a narrow store into a word
//! makes a concurrent [`write_partial`](SharedBlock::write_partial) /
//! `Atomics` compare-and-swap of that word fail and retry, so neither loses
//! the other's bytes. Elements are little-endian in the words' native
//! (little-endian) byte order, exactly what such a load sees. To find the
//! bytes and the length, compiled code reads [`SharedBlock::jit`] (see
//! there).

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Bytes per storage word.
const W: usize = 8;

/// `n` zeroed words, or `None` when the allocator cannot provide them.
fn zeroed_words(n: usize) -> Option<Box<[AtomicU64]>> {
    if n == 0 {
        return Some(Vec::new().into_boxed_slice());
    }
    let layout = core::alloc::Layout::array::<AtomicU64>(n).ok()?;
    // SAFETY: `layout` has a non-zero size (`n > 0`). `alloc_zeroed` returns
    // either null (checked) or a block valid for `layout`, every byte zero.
    // `AtomicU64` has the size and bit validity of `u64` (its documented
    // guarantee), so `n` zero words are `n` valid `AtomicU64(0)`s, and the
    // pointer is aligned for it because `layout` is `AtomicU64`'s own array
    // layout. `Box<[AtomicU64]>` frees through the global allocator with
    // `Layout::array::<AtomicU64>(n)` — the very layout allocated here — so
    // the box owns the block soundly. This is the one unsafe operation of the
    // shared-memory primitive (module docs).
    #[allow(unsafe_code)]
    unsafe {
        let p = alloc::alloc::alloc_zeroed(layout).cast::<AtomicU64>();
        if p.is_null() {
            return None;
        }
        Some(Box::from_raw(core::ptr::slice_from_raw_parts_mut(p, n)))
    }
}

/// The data block behind a `SharedArrayBuffer`, shareable between agents
/// running on different threads at the same time (see the module docs).
pub struct SharedBlock {
    /// The capacity, in words; never reallocated.
    words: Box<[AtomicU64]>,
    /// The published length in bytes (`<= words.len() * 8`); only grows.
    len: AtomicUsize,
    /// What compiled code reads (`jit::typed`): the words' address in the
    /// middle slot ([`JIT_BASE`]), and in every other slot a copy of the
    /// length, raised after `len` (so never above it). An inline access
    /// reads a view's store as the `Vec` of an owned one, whose length word
    /// is a word or two before or after its pointer word (an order the
    /// compiler picks): with the length on both sides, the same two
    /// displacements find the address and a length here.
    jit: [AtomicUsize; 5],
}

/// The slot of [`SharedBlock`]'s `jit` mirror holding the words' address.
pub(crate) const JIT_BASE: usize = 2;

impl SharedBlock {
    /// A zeroed block of `len` bytes that cannot grow.
    ///
    /// # Panics
    /// When the allocation fails, like `vec![0; len]` (callers that take a
    /// length from script use [`SharedBlock::try_new`]).
    #[must_use]
    pub fn zeroed(len: usize) -> Self {
        Self::try_new(len, len).expect("SharedBlock: allocation failed")
    }

    /// A zeroed block of `len` bytes that can grow up to `max` bytes, or
    /// `None` when `max < len` or the capacity cannot be allocated (a
    /// `RangeError` for the caller).
    #[must_use]
    pub fn try_new(len: usize, max: usize) -> Option<Self> {
        if max < len {
            return None;
        }
        let words = zeroed_words(max.div_ceil(W))?;
        let base = words.as_ptr() as usize;
        let jit =
            core::array::from_fn(|i| AtomicUsize::new(if i == JIT_BASE { base } else { len }));
        Some(SharedBlock {
            words,
            len: AtomicUsize::new(len),
            jit,
        })
    }

    /// A block holding `data` that cannot grow — e.g. a copy made shared.
    #[must_use]
    pub fn from_vec(data: Vec<u8>) -> Self {
        let b = Self::zeroed(data.len());
        b.write(0, &data);
        b
    }

    /// A block holding `data` that can grow up to `max` bytes (a shared
    /// wasm memory's initial pages and its declared maximum), or `None` when
    /// the capacity cannot be allocated.
    #[must_use]
    pub fn try_from_slice(data: &[u8], max: usize) -> Option<Self> {
        let b = Self::try_new(data.len(), max.max(data.len()))?;
        b.write(0, data);
        Some(b)
    }

    /// The current length in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::SeqCst)
    }

    /// Whether the block is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most bytes the block can ever hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.words.len() * W
    }

    /// Grows the block to `new_len` bytes (the new bytes read as zero).
    /// Returns `false`, changing nothing, past the capacity; a `new_len`
    /// at or below the current length is a no-op that succeeds (a block
    /// never shrinks).
    pub fn grow(&self, new_len: usize) -> bool {
        if new_len > self.capacity() {
            return false;
        }
        self.len.fetch_max(new_len, Ordering::SeqCst);
        for (i, m) in self.jit.iter().enumerate() {
            if i != JIT_BASE {
                m.fetch_max(new_len, Ordering::SeqCst);
            }
        }
        true
    }

    /// The offset of the `jit` mirror's address slot from the block's own
    /// address (for the JIT's layout probe).
    #[cfg(all(feature = "jit", jit_native))]
    pub(crate) fn jit_base_offset(&self) -> usize {
        core::ptr::addr_of!(self.jit[JIT_BASE]) as usize - core::ptr::from_ref(self) as usize
    }

    /// Whether `off..off + n` lies inside the current length.
    #[inline]
    fn in_bounds(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).is_some_and(|e| e <= self.len())
    }

    /// The `(word index, byte offset in it, byte count)` chunks covering
    /// `off..off + n`, in order.
    #[inline]
    fn chunks(off: usize, n: usize) -> impl Iterator<Item = (usize, usize, usize)> {
        let mut at = off;
        let end = off + n;
        core::iter::from_fn(move || {
            if at >= end {
                return None;
            }
            let (wi, bo) = (at / W, at % W);
            let take = (W - bo).min(end - at);
            at += take;
            Some((wi, bo, take))
        })
    }

    /// Replaces bytes `bo..bo + src.len()` of word `wi` (a partial word:
    /// a CAS loop, so the word's other bytes keep any concurrent write).
    #[inline]
    fn write_partial(&self, wi: usize, bo: usize, src: &[u8]) {
        // An explicit CAS loop (`fetch_update` is deprecated on newer Rust and
        // its replacement is newer than the MSRV).
        let word = &self.words[wi];
        let mut cur = word.load(Ordering::Relaxed);
        loop {
            let mut b = cur.to_ne_bytes();
            b[bo..bo + src.len()].copy_from_slice(src);
            let next = u64::from_ne_bytes(b);
            match word.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(seen) => cur = seen,
            }
        }
    }

    /// Byte `i`, or `None` past the length (a plain, racy read).
    #[must_use]
    pub fn byte(&self, i: usize) -> Option<u8> {
        if i >= self.len() {
            return None;
        }
        Some(self.words[i / W].load(Ordering::Relaxed).to_ne_bytes()[i % W])
    }

    /// Copies `dst.len()` bytes starting at `off` into `dst` (plain reads).
    /// Returns `false`, leaving `dst` alone, when the range is out of bounds.
    pub fn read(&self, off: usize, dst: &mut [u8]) -> bool {
        if !self.in_bounds(off, dst.len()) {
            return false;
        }
        let mut i = 0;
        for (wi, bo, take) in Self::chunks(off, dst.len()) {
            let b = self.words[wi].load(Ordering::Relaxed).to_ne_bytes();
            dst[i..i + take].copy_from_slice(&b[bo..bo + take]);
            i += take;
        }
        true
    }

    /// Writes `src` starting at `off` (plain writes). Returns `false`,
    /// writing nothing, when the range is out of bounds.
    pub fn write(&self, off: usize, src: &[u8]) -> bool {
        if !self.in_bounds(off, src.len()) {
            return false;
        }
        let mut i = 0;
        for (wi, bo, take) in Self::chunks(off, src.len()) {
            let part = &src[i..i + take];
            if take == W {
                let mut b = [0u8; W];
                b.copy_from_slice(part);
                self.words[wi].store(u64::from_ne_bytes(b), Ordering::Relaxed);
            } else {
                self.write_partial(wi, bo, part);
            }
            i += take;
        }
        true
    }

    /// The bytes of `off..off + n` as a new vector, or `None` out of bounds.
    #[must_use]
    pub fn to_vec(&self, off: usize, n: usize) -> Option<Vec<u8>> {
        let mut v = alloc::vec![0u8; n];
        self.read(off, &mut v).then_some(v)
    }

    /// Sets `n` bytes from `off` to `v`. Returns `false` out of bounds.
    pub fn fill(&self, off: usize, n: usize, v: u8) -> bool {
        if !self.in_bounds(off, n) {
            return false;
        }
        for (wi, bo, take) in Self::chunks(off, n) {
            if take == W {
                self.words[wi].store(u64::from_ne_bytes([v; W]), Ordering::Relaxed);
            } else {
                self.write_partial(wi, bo, &[v; W][..take]);
            }
        }
        true
    }

    /// `memmove`: copies `n` bytes from `src` to `dst` as if through a
    /// temporary. Returns `false` when either range is out of bounds.
    pub fn copy_within(&self, src: usize, dst: usize, n: usize) -> bool {
        if !self.in_bounds(src, n) || !self.in_bounds(dst, n) {
            return false;
        }
        let mut buf = [0u8; 512];
        if dst <= src {
            let mut done = 0;
            while done < n {
                let k = (n - done).min(buf.len());
                self.read(src + done, &mut buf[..k]);
                self.write(dst + done, &buf[..k]);
                done += k;
            }
        } else {
            let mut left = n;
            while left > 0 {
                let k = left.min(buf.len());
                left -= k;
                self.read(src + left, &mut buf[..k]);
                self.write(dst + left, &buf[..k]);
            }
        }
        true
    }

    // --- Atomics ---

    /// The word index and in-word byte offset of an aligned `size`-byte
    /// element at `off`, or `None` when it is misaligned, out of bounds, or
    /// `size` is not 1, 2, 4 or 8.
    #[inline]
    fn element(&self, off: usize, size: usize) -> Option<(usize, usize)> {
        (matches!(size, 1 | 2 | 4 | 8) && off.is_multiple_of(size) && self.in_bounds(off, size))
            .then_some((off / W, off % W))
    }

    /// The little-endian value of the `size` bytes at `bo` of word `w`.
    #[inline]
    fn extract(w: u64, bo: usize, size: usize) -> u64 {
        let b = w.to_ne_bytes();
        let mut v = [0u8; W];
        v[..size].copy_from_slice(&b[bo..bo + size]);
        u64::from_le_bytes(v)
    }

    /// Word `w` with its `size` bytes at `bo` replaced by little-endian `v`.
    #[inline]
    fn insert(w: u64, bo: usize, size: usize, v: u64) -> u64 {
        let mut b = w.to_ne_bytes();
        b[bo..bo + size].copy_from_slice(&v.to_le_bytes()[..size]);
        u64::from_ne_bytes(b)
    }

    /// `Atomics.load`: the sequentially consistent read of the aligned
    /// `size`-byte little-endian element at `off` (zero-extended), or `None`
    /// when misaligned / out of bounds.
    #[must_use]
    pub fn atomic_load(&self, off: usize, size: usize) -> Option<u64> {
        let (wi, bo) = self.element(off, size)?;
        Some(Self::extract(
            self.words[wi].load(Ordering::SeqCst),
            bo,
            size,
        ))
    }

    /// A sequentially consistent read-modify-write of the aligned `size`-byte
    /// little-endian element at `off`: `f` maps the old value to the new one
    /// (`None` writes nothing — a failed `compareExchange`). Returns the old
    /// value, or `None` when misaligned / out of bounds. `f` may run more
    /// than once (it is retried when another thread changed the word).
    pub fn atomic_rmw(
        &self,
        off: usize,
        size: usize,
        mut f: impl FnMut(u64) -> Option<u64>,
    ) -> Option<u64> {
        let (wi, bo) = self.element(off, size)?;
        // An explicit CAS loop, as `write_partial`: the previous word, whether
        // `f` stored a new value or declined (`None`).
        let word = &self.words[wi];
        let mut cur = word.load(Ordering::SeqCst);
        let w = loop {
            let Some(v) = f(Self::extract(cur, bo, size)) else {
                break cur;
            };
            let next = Self::insert(cur, bo, size, v);
            match word.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(prev) => break prev,
                Err(seen) => cur = seen,
            }
        };
        Some(Self::extract(w, bo, size))
    }

    /// `Atomics.store`: a sequentially consistent write of the aligned
    /// element at `off`. Returns `false` when misaligned / out of bounds.
    pub fn atomic_store(&self, off: usize, size: usize, v: u64) -> bool {
        self.atomic_rmw(off, size, |_| Some(v)).is_some()
    }
}

impl core::fmt::Debug for SharedBlock {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "SharedBlock({} bytes)", self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_reads_and_writes_cross_words() {
        let b = SharedBlock::zeroed(20);
        assert!(b.write(5, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]));
        let mut out = [0u8; 12];
        assert!(b.read(4, &mut out));
        assert_eq!(out, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0]);
        assert!(!b.write(15, &[0; 6]));
        assert!(!b.read(19, &mut [0; 2]));
        assert_eq!(b.byte(14), Some(10));
        assert_eq!(b.byte(20), None);
    }

    #[test]
    fn fill_and_memmove() {
        let b = SharedBlock::zeroed(1200);
        for i in 0..1200 {
            b.write(i, &[(i % 251) as u8]);
        }
        assert!(b.copy_within(0, 3, 1100));
        assert_eq!(b.byte(3), Some(0));
        assert_eq!(b.byte(1102), Some((1099 % 251) as u8));
        assert!(b.copy_within(10, 1, 1000));
        assert_eq!(b.byte(1), Some(7));
        assert!(b.fill(2, 13, 0xAB));
        assert_eq!(b.to_vec(1, 16).unwrap()[1..14], [0xAB; 13]);
    }

    #[test]
    fn atomics_are_element_sized() {
        let b = SharedBlock::zeroed(16);
        assert_eq!(b.atomic_rmw(4, 4, |v| Some(v + 0xFFFF_FFFF)), Some(0));
        assert_eq!(b.atomic_load(4, 4), Some(0xFFFF_FFFF));
        // The neighbouring element did not see a carry.
        assert_eq!(b.atomic_load(0, 4), Some(0));
        assert_eq!(b.atomic_load(8, 4), Some(0));
        assert_eq!(b.atomic_rmw(2, 4, Some), None, "misaligned");
        assert_eq!(
            b.atomic_rmw(4, 4, |v| (v == 1).then_some(9)),
            Some(0xFFFF_FFFF)
        );
        assert_eq!(
            b.atomic_load(4, 4),
            Some(0xFFFF_FFFF),
            "failed cmpxchg writes nothing"
        );
        assert!(b.atomic_store(8, 8, u64::MAX));
        assert_eq!(b.atomic_load(8, 8), Some(u64::MAX));
        let mut le = [0u8; 4];
        b.read(4, &mut le);
        assert_eq!(u32::from_le_bytes(le), 0xFFFF_FFFF);
    }

    #[test]
    fn grows_in_place_up_to_capacity() {
        let b = SharedBlock::try_new(3, 70).unwrap();
        assert_eq!(b.len(), 3);
        assert!(!b.write(3, &[1]));
        assert!(b.grow(66));
        assert_eq!(b.len(), 66);
        assert!(b.write(65, &[1]));
        assert!(!b.grow(73));
        assert!(b.grow(10), "a smaller length is a no-op");
        assert_eq!(b.len(), 66);
        assert!(SharedBlock::try_new(4, 3).is_none());
    }

    #[test]
    fn jit_mirror_follows_growth() {
        let b = SharedBlock::try_new(3, 70).unwrap();
        let base = b.words.as_ptr() as usize;
        let lens = |b: &SharedBlock| {
            b.jit
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != JIT_BASE)
                .map(|(_, m)| m.load(Ordering::Relaxed))
                .collect::<Vec<_>>()
        };
        assert_eq!(b.jit[JIT_BASE].load(Ordering::Relaxed), base);
        assert_eq!(lens(&b), [3; 4]);
        assert!(b.grow(66));
        assert!(b.grow(10));
        assert_eq!(lens(&b), [66; 4]);
        assert_eq!(b.jit[JIT_BASE].load(Ordering::Relaxed), base);
    }

    #[cfg(feature = "std")]
    #[test]
    fn racing_partial_writes_keep_neighbours() {
        let b = alloc::sync::Arc::new(SharedBlock::zeroed(64));
        let hs: Vec<_> = (0..8)
            .map(|t| {
                let b = b.clone();
                std::thread::spawn(move || {
                    for i in 0..20_000u32 {
                        b.write(t * 8 + (i as usize % 8), &[t as u8 + 1]);
                        b.atomic_rmw(t * 8, 4, |v| Some(v.wrapping_add(0)));
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        for t in 0..8 {
            assert_eq!(b.to_vec(t * 8, 8).unwrap(), alloc::vec![t as u8 + 1; 8]);
        }
    }
}
