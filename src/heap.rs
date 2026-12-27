//! A generational handle table — the managed heap that [`NanBox`] handles point
//! into (`ROADMAP.md` §3, the object model & GC).
//!
//! [`NanBox`]: crate::nanbox::NanBox
//!
//! Heap objects are addressed by **handle**, not by raw pointer, so the
//! collector can relocate an object (compaction, generational promotion)
//! without rewriting every value that refers to it — it updates this table's
//! slot instead. Each handle carries a **generation** that is bumped when its
//! slot is freed, so a stale handle to a since-reclaimed object is detected
//! rather than silently aliasing whatever now occupies the slot (the classic
//! use-after-free a `slotmap` prevents).
//!
//! A handle packs into 48 bits (32-bit slot index + 16-bit generation), exactly
//! the payload width of a NaN-boxed handle, so `Handle::to_raw`/`from_raw` move
//! losslessly between the two.
//!
//! This is pure, safe `alloc`-only Rust (a `Vec` of slots plus a free list); the
//! tracing/compaction policy layers on top later.

use alloc::vec::Vec;

/// The base of the high generation range reserved for compaction-produced
/// slots, kept disjoint from the low generations that free/reuse produce.
const COMPACT_GEN_BASE: u16 = 0x8000;

/// A stable reference to a heap slot: an index plus the generation it was live
/// in. Comparing the stored generation against the slot's detects staleness.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Handle {
    index: u32,
    generation: u16,
}

impl Handle {
    /// Packs the handle into its 48-bit form (for a NaN-boxed handle payload):
    /// `generation << 32 | index`.
    #[must_use]
    pub const fn to_raw(self) -> u64 {
        ((self.generation as u64) << 32) | self.index as u64
    }

    /// Unpacks a handle from its 48-bit form (the inverse of [`Self::to_raw`]).
    /// Bits above 48 are ignored.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self {
            index: (raw & 0xffff_ffff) as u32,
            generation: ((raw >> 32) & 0xffff) as u16,
        }
    }

    /// The slot index this handle addresses.
    #[must_use]
    pub(crate) const fn index(self) -> u32 {
        self.index
    }

    /// The slot generation this handle was live in.
    #[must_use]
    pub(crate) const fn generation(self) -> u16 {
        self.generation
    }

    /// Reassembles a handle from its parts (the inverse of
    /// [`index`](Self::index) / [`generation`](Self::generation)).
    #[must_use]
    pub(crate) const fn from_parts(index: u32, generation: u16) -> Self {
        Self { index, generation }
    }
}

/// A heap slot: either holds a live value or is free and awaiting reuse. Both
/// carry the generation so a freed-then-reallocated slot invalidates old
/// handles.
///
/// A struct rather than an enum so the slot adds only its few header bytes to
/// the value: `Option<T>` takes the value's own niche (a `Cell`'s tag), and
/// the generation, age and occupancy byte share one word. Compiled code reads
/// all of them at probed offsets (`jit_slot_layout`).
struct Slot<T> {
    /// The value, or `None` for a free slot.
    value: Option<T>,
    /// The generation: a live slot's handles carry it; a free slot holds the
    /// one its next occupant will get.
    generation: u16,
    /// Collections this object has survived (for generational GC): `0` is
    /// the young generation; promoted objects age up.
    age: u8,
    /// [`SLOT_OCCUPIED`] while `value` is `Some`, else `0` — what compiled
    /// code tests (it cannot decode the `Option`).
    occupied: u8,
    /// The slot's **remembered-set** state (see [`Heap::remembered`]):
    /// [`CLEAN`], [`DIRTY`] (an old object mutably borrowed since the last
    /// collection), [`APPENDED`] (one only appended to since, so far) or
    /// [`STICKY`] (an old object whose value hides interior mutability,
    /// rescanned by every minor collection). Non-zero exactly
    /// while the slot's index is in the list. A free slot is always `CLEAN`,
    /// so an allocation — compiled code's inline one included — never has to
    /// write it.
    dirty: u8,
    /// While `dirty` is [`APPENDED`]: the low 16 bits of the position from
    /// which the object's references may have changed since the last
    /// collection (see [`Heap::get_mut_append`]); `scan_hi` holds bits 16-23.
    scan_lo: u16,
    /// See `scan_lo`.
    scan_hi: u8,
}

/// The largest [`Slot::scan_lo`]/[`Slot::scan_hi`] position (24 bits).
const SCAN_MAX: usize = (1 << 24) - 1;

/// [`Slot::dirty`]: not in the remembered set.
const CLEAN: u8 = 0;
/// [`Slot::dirty`]: in the remembered set until the next collection.
const DIRTY: u8 = 1;
/// [`Slot::dirty`]: in the remembered set for as long as it lives (its value's
/// [`Trace::interior_mutable`](crate::gc::Trace::interior_mutable) holds).
const STICKY: u8 = 2;
/// [`Slot::dirty`]: in the remembered set until the next collection, having
/// only been **appended** to since it entered it: its references before the
/// slot's scan position are unchanged (so hold no young object), and a minor
/// collection traces it from there ([`Trace::trace_tail`](crate::gc::Trace::trace_tail)).
/// Any other mutable borrow turns it [`DIRTY`]. (`CLEAN` and `APPENDED` are
/// the two states `x | APPENDED == APPENDED` picks out.)
const APPENDED: u8 = 4;

/// [`Slot::dirty`]'s bits that say a store into the object has nothing to
/// record: a whole-object rescan is already due ([`DIRTY`], [`STICKY`]).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) const JIT_DIRTY_WHOLE: u8 = DIRTY | STICKY;
/// [`APPENDED`], for compiled code.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) const JIT_DIRTY_APPENDED: u8 = APPENDED;

/// [`Slot::occupied`] of a live slot.
const SLOT_OCCUPIED: u8 = 1;

impl<T> Slot<T> {
    /// A live slot holding `value`.
    #[inline]
    const fn live(generation: u16, age: u8, value: T) -> Self {
        Self {
            value: Some(value),
            generation,
            age,
            occupied: SLOT_OCCUPIED,
            dirty: CLEAN,
            scan_lo: 0,
            scan_hi: 0,
        }
    }

    /// The [`APPENDED`] scan position.
    #[inline]
    const fn scan_from(&self) -> usize {
        self.scan_lo as usize | (self.scan_hi as usize) << 16
    }

    /// The value, if the slot is live in `generation`.
    #[inline]
    fn get(&self, generation: u16) -> Option<&T> {
        if self.generation == generation {
            self.value.as_ref()
        } else {
            None
        }
    }

    /// The value, mutably, if the slot is live in `generation`.
    #[inline]
    fn get_mut(&mut self, generation: u16) -> Option<&mut T> {
        if self.generation == generation {
            self.value.as_mut()
        } else {
            None
        }
    }

    /// Whether the slot holds a value.
    #[inline]
    const fn is_live(&self) -> bool {
        self.value.is_some()
    }

    /// Empties the slot for the sweep: [`release`]s the value it held where
    /// it lies (see [`Trace::release_in`](crate::gc::Trace::release_in)),
    /// then bumps its generation. Returns whether the slot can be reused —
    /// its new generation still below [`COMPACT_GEN_BASE`] (see
    /// [`Heap::free`] for why one that is not is retired).
    ///
    /// (The release first: its rare paths make calls, and nothing of the
    /// slot's has to live across them but the slot itself.)
    ///
    /// [`release`]: crate::gc::Trace::release
    #[inline(always)]
    fn vacate_release(&mut self, pool: &mut crate::object::ExtraPool) -> bool
    where
        T: crate::gc::Trace,
    {
        T::release_in(&mut self.value, pool);
        let generation = self.generation.wrapping_add(1);
        self.occupied = 0;
        self.dirty = CLEAN;
        self.generation = generation;
        generation < COMPACT_GEN_BASE
    }
}

/// Runtime-probed byte layout of `Slot<T>` for the generic-JIT inline
/// property-get fast path. Every field is derived by pointer arithmetic on a real
/// `Slot::Occupied` instance (never hand-baked), so a layout change is caught by
/// the JIT layout verification test rather than silently corrupting a raw read.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotLayout {
    /// `size_of::<Slot<T>>()` — the arena stride (`base + index * stride`).
    pub stride: usize,
    /// The occupancy byte's value in a live slot.
    pub occupied_disc: u8,
    /// Byte offset of the occupancy byte within the slot.
    pub occupied_off: usize,
    /// Byte offset of the `generation: u16` field within the slot.
    pub generation_off: usize,
    /// Byte offset of the payload value (`T`) within the slot.
    pub value_off: usize,
    /// Byte offset of the `age: u8` field (collections survived) within the slot.
    pub age_off: usize,
    /// Byte offset of the remembered-set state within the slot.
    pub dirty_off: usize,
    /// Byte offsets of the state's scan position (see `Slot::scan_lo`).
    pub scan_lo_off: usize,
    pub scan_hi_off: usize,
    /// The byte at [`value_off`](Self::value_off) of a **vacant** slot (one
    /// whose value was taken): `Option<T>`'s `None`, which lives in the
    /// niche of `T`'s own tag byte — no `Some` value's tag. Compiled code
    /// that compares a slot's cell tag therefore also proves the slot
    /// occupied (`jit::handle`), and its inline allocations make a free slot
    /// `Some` by writing that byte.
    pub vacant_tag: u8,
}

/// The offsets of a [`Handle`]'s arena index (`u32`) and generation (`u16`)
/// within it, for compiled code that walks a handle stored in a cell.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) const fn jit_handle_offsets() -> (usize, usize) {
    (
        core::mem::offset_of!(Handle, index),
        core::mem::offset_of!(Handle, generation),
    )
}

/// Derives [`SlotLayout`] for `Slot<T>` from a real live instance. `value`
/// supplies a `T` so the slot can be built; only its byte layout is inspected.
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_slot_layout<T>(value: T) -> SlotLayout {
    let slot: Slot<T> = Slot::live(0, 0, value);
    let base = core::ptr::addr_of!(slot) as usize;
    let value = slot.value.as_ref().expect("just built a live slot");
    SlotLayout {
        stride: core::mem::size_of::<Slot<T>>(),
        occupied_disc: SLOT_OCCUPIED,
        occupied_off: core::ptr::addr_of!(slot.occupied) as usize - base,
        generation_off: core::ptr::addr_of!(slot.generation) as usize - base,
        // The payload of `Some(value)` — where the `T` itself lies (`Option<T>`
        // keeps no separate tag for a niche-carrying `T`).
        value_off: core::ptr::addr_of!(*value) as usize - base,
        age_off: core::ptr::addr_of!(slot.age) as usize - base,
        dirty_off: core::ptr::addr_of!(slot.dirty) as usize - base,
        scan_lo_off: core::ptr::addr_of!(slot.scan_lo) as usize - base,
        scan_hi_off: core::ptr::addr_of!(slot.scan_hi) as usize - base,
        vacant_tag: vacant_tag_byte(slot),
    }
}

/// The byte at the value offset of `slot` once vacated (see
/// [`SlotLayout::vacant_tag`]), asserting it is a niche: no longer the live
/// value's tag byte.
#[cfg(all(feature = "jit", jit_native))]
fn vacant_tag_byte<T>(slot: Slot<T>) -> u8 {
    let mut v = alloc::vec![slot];
    let value_off = {
        let s = &v[0];
        let value = s.value.as_ref().expect("a live slot");
        core::ptr::addr_of!(*value) as usize - core::ptr::addr_of!(*s) as usize
    };
    let read = |v: &Vec<Slot<T>>| {
        // SAFETY: in bounds of the slot. A live slot's byte is its value's
        // initialized tag; a vacant one's is `Option<T>`'s `None` niche — the
        // very byte compiled code's inline allocations write to make a free
        // slot `Some` (`p_alloc_*`), which the layout tests exercise.
        #[allow(unsafe_code)]
        unsafe {
            core::ptr::read_volatile(v.as_ptr().cast::<u8>().add(value_off))
        }
    };
    let live = read(&v);
    drop(v[0].value.take());
    let vacant = read(&v);
    assert_ne!(
        live, vacant,
        "a vacant slot's tag byte must not keep the live value's tag (Option niche moved?)"
    );
    vacant
}

/// The byte offsets, within the object heap (`Heap<Cell>`), of its slot
/// array's data-pointer and length words: what compiled code reads instead of
/// calling [`Heap::slots_raw`]. The field offset is `offset_of!`; the `Vec`'s
/// word order (unspecified) is probed on a live `Vec<Slot<Cell>>` whose
/// length, capacity and pointer all differ. `(ptr_off, len_off)`.
/// The offset of the heap's handle epoch (`Heap::epoch`, a `u32`) in a
/// `Heap<Cell>`, for compiled code that checks a memo of handles.
#[cfg(all(feature = "jit", jit_native))]
#[must_use]
pub(crate) const fn jit_heap_epoch_offset() -> usize {
    core::mem::offset_of!(Heap<crate::cell::Cell>, epoch)
}

#[cfg(all(feature = "jit", jit_native))]
#[must_use]
pub(crate) fn jit_heap_slots_offsets() -> (usize, usize) {
    use crate::cell::Cell;
    let mut v: Vec<Slot<Cell>> = Vec::with_capacity(8);
    for _ in 0..3 {
        v.push(Slot::live(
            0,
            0,
            Cell::Object(crate::object::Object::new(crate::shape::Shape::root())),
        ));
    }
    let vec = core::ptr::addr_of!(v) as usize;
    let word = core::mem::size_of::<usize>();
    let (mut ptr_off, mut len_off) = (usize::MAX, usize::MAX);
    for i in 0..core::mem::size_of::<Vec<Slot<Cell>>>() / word {
        // SAFETY: the i-th word of the live `Vec`, in bounds.
        #[allow(unsafe_code)]
        let w = unsafe { *((vec + i * word) as *const usize) };
        if w == v.as_ptr() as usize {
            ptr_off = i * word;
        } else if w == v.len() {
            len_off = i * word;
        }
    }
    assert!(
        ptr_off != usize::MAX && len_off != usize::MAX,
        "could not derive the heap's slot Vec offsets"
    );
    let field = core::mem::offset_of!(Heap<Cell>, slots);
    (field + ptr_off, field + len_off)
}

/// The byte offsets, within the object heap (`Heap<Cell>`), of its handle
/// epoch ([`Heap::epoch`], a `u32`) and of its GC-verification state (an
/// `Option<Box<_>>`: one word, null while the mode is off).
#[cfg(all(feature = "jit", jit_native))]
#[must_use]
pub(crate) fn jit_heap_epoch_poison_offsets() -> (usize, usize) {
    use crate::cell::Cell;
    const _: () = assert!(
        core::mem::size_of::<Option<alloc::boxed::Box<PoisonState>>>()
            == core::mem::size_of::<usize>()
    );
    (
        core::mem::offset_of!(Heap<Cell>, epoch),
        core::mem::offset_of!(Heap<Cell>, poison),
    )
}

/// Where compiled code finds what [`Heap::alloc`]'s free-list path touches,
/// as byte offsets within a `Heap<Cell>` (see [`jit_heap_alloc_offsets`]).
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct HeapAllocOffsets {
    /// The free list's data pointer.
    pub free_ptr: usize,
    /// The free list's allocation cursor (`Heap::free_top`): the number of
    /// still-free entries.
    pub free_len: usize,
    /// `allocs_since_gc`.
    pub allocs_since_gc: usize,
    /// The `extra`-part pool's (`Heap::extra_pool`) data pointer.
    pub pool_ptr: usize,
    /// The `extra`-part pool's length.
    pub pool_len: usize,
    /// The rare-part pool's (`ExtraPool::jit_rare_offsets`) data pointer.
    pub rare_pool_ptr: usize,
    /// The rare-part pool's length.
    pub rare_pool_len: usize,
}

/// The [`HeapAllocOffsets`], probed (a `Vec`'s word order is unspecified).
#[cfg(all(feature = "jit", jit_native))]
#[must_use]
pub(crate) fn jit_heap_alloc_offsets() -> HeapAllocOffsets {
    use crate::cell::Cell;
    // Length 1, capacity 16: the three words all differ.
    let mut v: Vec<u32> = Vec::with_capacity(16);
    v.push(1);
    let vec = core::ptr::addr_of!(v) as usize;
    let word = core::mem::size_of::<usize>();
    let mut ptr_off = usize::MAX;
    let mut len_off = usize::MAX;
    for i in 0..core::mem::size_of::<Vec<u32>>() / word {
        // SAFETY: the i-th word of the live `Vec`, in bounds.
        #[allow(unsafe_code)]
        let w = unsafe { *((vec + i * word) as *const usize) };
        if w == v.as_ptr() as usize {
            ptr_off = i * word;
        } else if w == 1 {
            len_off = i * word;
        }
    }
    assert!(
        ptr_off != usize::MAX && len_off != usize::MAX,
        "could not derive the heap's free-list Vec offsets"
    );
    let field = core::mem::offset_of!(Heap<Cell>, free);
    let pool = core::mem::offset_of!(Heap<Cell>, extra_pool);
    let (pool_ptr, pool_len) = crate::object::ExtraPool::jit_offsets(ptr_off, len_off);
    let (rare_ptr, rare_len) = crate::object::ExtraPool::jit_rare_offsets(ptr_off, len_off);
    HeapAllocOffsets {
        free_ptr: field + ptr_off,
        // The allocation cursor, not the `Vec`'s length (see `Heap::free_top`).
        free_len: core::mem::offset_of!(Heap<Cell>, free_top),
        allocs_since_gc: core::mem::offset_of!(Heap<Cell>, allocs_since_gc),
        pool_ptr: pool + pool_ptr,
        pool_len: pool + pool_len,
        rare_pool_ptr: pool + rare_ptr,
        rare_pool_len: pool + rare_len,
    }
}

/// The fewest and the most vacant slots [`Heap::alloc`] appends at once
/// when the free list runs out.
const FREE_TOP_UP_MIN: usize = 256;
const FREE_TOP_UP_MAX: usize = 8192;

/// A generational arena of `T`, addressed by [`Handle`].
pub struct Heap<T> {
    slots: Vec<Slot<T>>,
    /// Indices of free slots, reused before growing.
    free: Vec<u32>,
    /// The number of live (occupied) slots, less the allocations since the
    /// last collection not folded in yet (see [`len`](Heap::len)): so an
    /// allocation bumps one counter, `allocs_since_gc`, not two.
    live: usize,
    /// How many of `allocs_since_gc` are already counted in `live` (see
    /// [`fold_allocs`](Heap::fold_allocs)).
    counted: usize,
    /// The generation stamped on slots produced by the next compaction. Drawn
    /// from a high range (`>= COMPACT_GEN_BASE`) disjoint from the low
    /// generations free/reuse produces, so a *new* (forwarded) handle can never
    /// equal an *old* handle key — which keeps reference fix-up idempotent even
    /// for shared, off-heap structures (closure scopes) visited more than once.
    compact_gen: u16,
    /// Entries `free[..free_top]` are the slots still free; `free[free_top..]`
    /// are the free slots allocated since the last collection — popping only
    /// moves this cursor, so the collection that follows knows which old slot
    /// indices now hold young objects ([`young_floor`](Heap::young_floor)
    /// covers the slots pushed since). Compiled code's inline allocation
    /// decrements it (`jit_heap_alloc_offsets`).
    free_top: usize,
    /// `slots.len()` at the end of the last collection: every slot at or past
    /// it was pushed since, so holds a young object (or nothing).
    young_floor: usize,
    /// The **remembered set**: slot indices of old-generation objects a minor
    /// collection must scan as roots, because they may point at young ones.
    /// The write barrier is the mutable borrow itself: [`get_mut`](Heap::get_mut),
    /// [`peek_mut`](Heap::peek_mut) and [`swap`](Heap::swap) enter an old slot
    /// the first time it is borrowed after a collection — every store into a
    /// cell goes through one of them — and the collector itself adds old
    /// objects with interior mutability ([`STICKY`]). Compiled code, which
    /// stores into cells directly, takes the helper for an old container and a
    /// young target (`p_barrier_check`), and the helper's store borrows.
    remembered: Vec<u32>,
    /// Objects allocated since the last collection — the **allocation-pressure**
    /// signal an allocation-triggered collector polls at its safepoints (see
    /// `Realm::maybe_collect`). Reading it is a field load, so the check on the
    /// allocation path costs nothing when it does not fire.
    allocs_since_gc: usize,
    /// **GC-verification mode** (`KATAAN_GC_VERIFY=1`): instead of actually
    /// freeing a swept slot, record it here and keep the object alive. Any later
    /// [`get`](Heap::get)/[`get_mut`](Heap::get_mut) of a recorded handle means
    /// the collector reclaimed something the program still uses — i.e. the root
    /// set is incomplete — and is counted in `hits` (and, with
    /// `KATAAN_GC_VERIFY=panic`, aborts). `None` (the default) in every ordinary
    /// build/run, so the extra check is a single null test on a cold field.
    poison: Option<alloc::boxed::Box<PoisonState>>,
    /// Swept objects' reusable `extra` parts (see
    /// [`ExtraPool`](crate::object::ExtraPool)), refilled by the sweeps.
    extra_pool: crate::object::ExtraPool,
    /// Bumped whenever a handle may stop naming the value it named (a
    /// sweep, a compaction, a free, a swap): a memo of handles taken under
    /// one epoch holds no stale handle while the epoch is unchanged
    /// (`Realm::add_str_int`'s result memo).
    epoch: u32,
    /// The audited host segments' allocation pinning (see [`Pins`]), boxed
    /// to keep the heap's own fields, which the hot paths read, as they were.
    pins: alloc::boxed::Box<Pins>,
}

/// [`Heap`]'s allocation pinning for audited host segments.
#[derive(Debug, Default)]
struct Pins {
    /// Where the running audited host segment's own allocations start
    /// (`Interp::audited_scope`): everything allocated since is the
    /// segment's, pinned ([`pin_since`](Heap::pin_since)) before the user
    /// code it runs may collect, the mark moving past that code once it
    /// returns. `None` outside such a segment's own code. Allocation itself
    /// does nothing for it: what was allocated since a mark is read back off
    /// the free list (see [`AllocMark`]).
    ckpt: Option<AllocMark>,
    /// The handles pinned and not released yet: roots of every collection
    /// (`Realm::gc_roots`).
    pinned: Vec<Handle>,
    /// Entries put into `free` at `free_top` outside a collection (a
    /// top-up, a `free`), for [`AllocMark`]'s positions.
    inserted: usize,
    /// Sweeps so far (an [`AllocMark`] taken before one is stale).
    sweeps: u32,
}

/// The allocation state at a point (see `Heap::pins`): the handles allocated
/// since are `free[free_top .. top + inserted since]` (allocation pops the
/// free list from `free_top` down; an insertion at `free_top` shifts what was
/// popped up by one) plus the live slots pushed at or past `len`. After a
/// sweep it means everything allocated since that sweep.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AllocMark {
    sweeps: u32,
    top: usize,
    len: usize,
    inserted: usize,
}

/// The bookkeeping behind [`Heap`]'s GC-verification mode (see `Heap::poison`).
struct PoisonState {
    /// Handles the collector wanted to free (but did not, so a use-after-free is
    /// observable as a *hit* rather than as corruption).
    freed: FreedSet,
    /// How many times a recorded handle was resolved after being "freed"
    /// (counted from the `&self` read path, hence the [`core::cell::Cell`]).
    hits: core::cell::Cell<usize>,
    /// Abort on the first hit rather than only counting it.
    panic_on_hit: bool,
}

/// The handles GC-verification mode recorded as freed: per slot index, the
/// generation (plus one; `0`: none) of the occupant the collector wanted
/// freed, and a bit per slot so the invariant walk passes over a run of 64
/// recorded slots at once. Every heap access looks a handle up here while
/// the mode is on, and every minor collection's invariant walk visits each
/// slot, so the test is one indexed load (a set ordered by handle made long
/// verification runs quadratic in the objects ever swept, times a search).
/// A recorded slot keeps its object for the rest of the run: the mode never
/// frees nor reuses it.
#[derive(Default)]
struct FreedSet {
    gens: Vec<u32>,
    bits: Vec<u64>,
}

impl FreedSet {
    fn insert(&mut self, h: Handle) {
        let i = h.index as usize;
        if self.gens.len() <= i {
            self.gens.resize(i + 1, 0);
            self.bits.resize(i / 64 + 1, 0);
        }
        self.gens[i] = u32::from(h.generation) + 1;
        self.bits[i / 64] |= 1 << (i % 64);
    }

    fn contains(&self, h: &Handle) -> bool {
        self.gens
            .get(h.index as usize)
            .is_some_and(|&g| g == u32::from(h.generation) + 1)
    }

    /// Whether the 64 slots from `i` (a multiple of 64) are all recorded.
    fn block_recorded(&self, i: usize) -> bool {
        self.bits.get(i / 64) == Some(&u64::MAX)
    }
}

impl<T> Default for Heap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Heap<T> {
    /// Creates an empty heap.
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            live: 0,
            counted: 0,
            compact_gen: COMPACT_GEN_BASE,
            free_top: 0,
            young_floor: 0,
            remembered: Vec::new(),
            allocs_since_gc: 0,
            poison: None,
            extra_pool: crate::object::ExtraPool::default(),
            epoch: 0,
            pins: alloc::boxed::Box::default(),
        }
    }

    /// An exact copy of this heap — every slot at its index with its
    /// generation, age and remembered-set state, the free list, the
    /// collector's counters — with each live value copied by `copy`. So every
    /// handle into this heap names the same value in the copy (the realm boot
    /// template, `Realm::fork`). `None` when `copy` refuses a value, or in
    /// GC-verification mode (its poison records are not copied).
    #[cfg_attr(not(feature = "std"), allow(dead_code))]
    pub(crate) fn try_clone_with(&self, copy: impl Fn(&T) -> Option<T>) -> Option<Self> {
        if self.poison.is_some() {
            return None;
        }
        let mut slots = Vec::with_capacity(self.slots.capacity());
        for s in &self.slots {
            let value = match &s.value {
                Some(v) => Some(copy(v)?),
                None => None,
            };
            slots.push(Slot {
                value,
                generation: s.generation,
                age: s.age,
                occupied: s.occupied,
                dirty: s.dirty,
                scan_lo: s.scan_lo,
                scan_hi: s.scan_hi,
            });
        }
        Some(Self {
            slots,
            free: self.free.clone(),
            live: self.live,
            counted: self.counted,
            compact_gen: self.compact_gen,
            free_top: self.free_top,
            young_floor: self.young_floor,
            remembered: self.remembered.clone(),
            allocs_since_gc: self.allocs_since_gc,
            poison: None,
            extra_pool: crate::object::ExtraPool::default(),
            epoch: self.epoch,
            pins: alloc::boxed::Box::new(Pins {
                ckpt: self.pins.ckpt,
                pinned: self.pins.pinned.clone(),
                inserted: self.pins.inserted,
                sweeps: self.pins.sweeps,
            }),
        })
    }

    /// The allocation state now (see [`AllocMark`]).
    #[inline]
    fn alloc_mark(&self) -> AllocMark {
        AllocMark {
            sweeps: self.pins.sweeps,
            top: self.free_top,
            len: self.slots.len(),
            inserted: self.pins.inserted,
        }
    }

    /// The allocation state now, for
    /// [`for_each_live_since`](Heap::for_each_live_since).
    pub(crate) fn alloc_mark_now(&self) -> AllocMark {
        self.alloc_mark()
    }

    /// Calls `f` with every live value allocated since `m` (the slots
    /// [`pin_since`](Heap::pin_since) would pin) and its handle; `false`,
    /// having called nothing, when a sweep ran since `m` (whose free list no
    /// longer tells them apart).
    pub(crate) fn for_each_live_since(&self, m: AllocMark, mut f: impl FnMut(Handle, &T)) -> bool {
        if m.sweeps != self.pins.sweeps {
            return false;
        }
        let free_end = (m.top + (self.pins.inserted - m.inserted)).min(self.free.len());
        let indices = self.free[self.free_top.min(free_end)..free_end]
            .iter()
            .map(|&i| i as usize)
            .chain(m.len..self.slots.len());
        for index in indices {
            let slot = &self.slots[index];
            if let Some(v) = slot.value.as_ref() {
                f(
                    Handle {
                        index: index as u32,
                        generation: slot.generation,
                    },
                    v,
                );
            }
        }
        true
    }

    /// Pins every live handle allocated since `m` (or since the last sweep,
    /// when one ran after `m`).
    fn pin_since(&mut self, m: AllocMark) {
        let (free_end, len) = if m.sweeps == self.pins.sweeps {
            (m.top + (self.pins.inserted - m.inserted), m.len)
        } else {
            (self.free.len(), self.young_floor)
        };
        let free_end = free_end.min(self.free.len());
        for i in self.free_top..free_end {
            let index = self.free[i];
            let slot = &self.slots[index as usize];
            if slot.is_live() {
                self.pins.pinned.push(Handle {
                    index,
                    generation: slot.generation,
                });
            }
        }
        for index in len..self.slots.len() {
            let slot = &self.slots[index];
            if slot.is_live() {
                self.pins.pinned.push(Handle {
                    index: index as u32,
                    generation: slot.generation,
                });
            }
        }
    }

    /// Opens an audited host segment's allocation tracking (`Heap::pins`):
    /// an enclosing segment's allocations so far pinned, this one's counted
    /// from now. Returns what [`segment_close`](Heap::segment_close) restores.
    pub(crate) fn segment_open(&mut self) -> (bool, usize) {
        let outer = self.pins.ckpt.take();
        if let Some(c) = outer {
            self.pin_since(c);
        }
        self.pins.ckpt = Some(self.alloc_mark());
        (outer.is_some(), self.pins.pinned.len())
    }

    /// Closes what [`segment_open`](Heap::segment_open) opened: its pins
    /// released, an enclosing segment's allocations counted from now.
    pub(crate) fn segment_close(&mut self, (outer, pinned): (bool, usize)) {
        self.pins.pinned.truncate(pinned);
        self.pins.ckpt = outer.then(|| self.alloc_mark());
    }

    /// Before an audited segment runs user code that may collect: its
    /// allocations so far pinned, and none tracked while that code runs
    /// (its allocations are its own). Returns what
    /// [`segment_resume`](Heap::segment_resume) takes.
    #[inline]
    pub(crate) fn segment_call(&mut self) -> bool {
        match self.pins.ckpt.take() {
            Some(c) => {
                self.pin_since(c);
                true
            }
            None => false,
        }
    }

    /// After the user code [`segment_call`](Heap::segment_call) let run: the
    /// segment's allocations counted from now.
    #[inline]
    pub(crate) fn segment_resume(&mut self, active: bool) {
        if active {
            self.pins.ckpt = Some(self.alloc_mark());
        }
    }

    /// How many handles are pinned: a mark for [`unpin_to`](Heap::unpin_to),
    /// taken after pinning what the running segment allocated so far (so a
    /// release to it keeps that).
    #[inline]
    pub(crate) fn pinned_len(&mut self) -> usize {
        if let Some(c) = self.pins.ckpt {
            self.pin_since(c);
            self.pins.ckpt = Some(self.alloc_mark());
        }
        self.pins.pinned.len()
    }

    /// Releases the handles pinned since `mark` (a [`pinned_len`](Heap::pinned_len)),
    /// what was allocated since it no longer tracked either.
    #[inline]
    pub(crate) fn unpin_to(&mut self, mark: usize) {
        self.pins.pinned.truncate(mark);
        if self.pins.ckpt.is_some() {
            self.pins.ckpt = Some(self.alloc_mark());
        }
    }

    /// The pinned handles (roots of every collection).
    #[inline]
    pub(crate) fn pinned(&self) -> &[Handle] {
        &self.pins.pinned
    }

    /// The current handle epoch (see `Heap::epoch`): unchanged since a
    /// handle was taken means it still names the same live value.
    #[must_use]
    #[inline]
    pub(crate) const fn epoch(&self) -> u32 {
        self.epoch
    }

    /// Ends the current handle epoch.
    #[inline]
    const fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Objects allocated since the last [`reset_alloc_pressure`](Heap::reset_alloc_pressure).
    #[must_use]
    pub const fn allocs_since_gc(&self) -> usize {
        self.allocs_since_gc
    }

    /// The offset of [`allocs_since_gc`](Heap::allocs_since_gc)'s counter in
    /// the heap (compiled code reads it inline).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) const fn allocs_since_gc_offset() -> usize {
        core::mem::offset_of!(Self, allocs_since_gc)
    }

    /// Clears the allocation-pressure counter (called when a collection runs).
    pub const fn reset_alloc_pressure(&mut self) {
        self.fold_allocs();
        self.allocs_since_gc = 0;
        self.counted = 0;
    }

    /// Folds the allocations not counted in `live` yet into it: what every
    /// path that subtracts from `live` does first.
    const fn fold_allocs(&mut self) {
        self.live += self.allocs_since_gc - self.counted;
        self.counted = self.allocs_since_gc;
    }

    /// Turns on **GC-verification mode**: swept slots are recorded but not freed,
    /// and resolving a recorded handle afterwards is counted (see `Heap::poison`).
    /// `panic_on_hit` aborts on the first such use instead.
    pub fn enable_gc_verify(&mut self, panic_on_hit: bool) {
        self.poison = Some(alloc::boxed::Box::new(PoisonState {
            freed: FreedSet::default(),
            hits: core::cell::Cell::new(0),
            panic_on_hit,
        }));
    }

    /// Turns GC-verification mode off (a test knob): later sweeps free what
    /// they find unreachable again.
    #[cfg(test)]
    pub(crate) fn disable_gc_verify(&mut self) {
        self.poison = None;
    }

    /// How many times a swept-but-retained handle has been resolved in
    /// GC-verification mode (`0` when the mode is off). Non-zero means the
    /// collector's root set is incomplete.
    #[must_use]
    pub fn gc_verify_hits(&self) -> usize {
        self.poison.as_ref().map_or(0, |p| p.hits.get())
    }

    /// Records (in verification mode) a broken collector invariant found by
    /// a check such as [`remembered_violation`](Heap::remembered_violation):
    /// counted like a use of a collected handle, and fatal with
    /// `KATAAN_GC_VERIFY=panic`.
    #[cold]
    pub fn report_gc_violation(&self, what: core::fmt::Arguments<'_>) {
        if let Some(p) = &self.poison {
            p.hits.set(p.hits.get() + 1);
            assert!(!p.panic_on_hit, "kataan GC verify: {what}");
        }
    }

    /// Whether GC-verification mode is on.
    #[must_use]
    pub const fn gc_verify(&self) -> bool {
        self.poison.is_some()
    }

    /// Records (in verification mode) that `handle` was resolved after the
    /// collector wanted it freed — an incomplete root set. Cold: only reached
    /// when the mode is on.
    #[cold]
    fn note_poison_use(&self, handle: Handle) {
        if let Some(p) = &self.poison
            && p.freed.contains(&handle)
        {
            p.hits.set(p.hits.get() + 1);
            assert!(
                !p.panic_on_hit,
                "kataan GC verify: use of collected handle {handle:?}"
            );
        }
    }

    /// The number of live objects.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.live + (self.allocs_since_gc - self.counted)
    }

    /// The words of out-of-line storage (array elements, string bytes / 8)
    /// the sweeps freed since the last call (see
    /// [`ExtraPool::take_swept_words`](crate::object::ExtraPool::take_swept_words)).
    pub fn take_swept_words(&mut self) -> usize {
        self.extra_pool.take_swept_words()
    }

    /// Refills an empty `extra`-part pool (see
    /// [`ExtraPool::top_up`](crate::object::ExtraPool::top_up)).
    #[inline]
    pub(crate) fn top_up_extra_pool(&mut self) {
        self.extra_pool.top_up();
    }

    /// The raw base pointer and length of the backing slot array, for the
    /// generic-JIT inline property-get fast path. The pointer is `slots.as_ptr()`
    /// (arena base) and the length is `slots.len()` (the index bound, **not**
    /// [`len`](Heap::len) which counts only live slots). Both are re-read on every
    /// fast-path entry because [`alloc`](Heap::alloc)'s `push` may reallocate the
    /// `Vec`; the JIT never caches this across a call.
    /// The `extra`-part pool's data pointer and length, for the layout test.
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn extra_pool_raw(&self) -> (usize, usize) {
        self.extra_pool.raw_parts()
    }

    /// The rare-part pool's raw parts (for the JIT layout test).
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn rare_pool_raw(&self) -> (usize, usize) {
        self.extra_pool.rare_raw_parts()
    }

    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn slots_raw(&self) -> (*const u8, usize) {
        (self.slots.as_ptr().cast::<u8>(), self.slots.len())
    }

    /// Whether the heap holds no live objects.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Allocates `value`, reusing a freed slot when one is available, and
    /// returns a handle to it.
    /// Makes room for at least `additional` more freshly allocated cells
    /// without the slot array growing (and moving every cell) on the way.
    pub fn reserve(&mut self, additional: usize) {
        if self.slots.capacity() - self.slots.len() < additional {
            // The reserve moves every cell, as a growing push would.
            crate::object::bump_proto_epoch();
            self.slots.reserve(additional);
        }
    }

    /// Right after a collection (every free-list entry still free, no slot
    /// pushed since): tops the free list up to `target` entries with vacant
    /// slots appended to the table, so that the next `target` allocations
    /// all take the free-list path — the only one compiled code's inline
    /// allocation has (`X64Assembler::p_alloc_object`), which otherwise
    /// misses into a call for every allocation that would push a slot. The
    /// appended slots go on top of the free list, in ascending order from
    /// its top: they are handed out first, in the order (with the
    /// generation, `0`) the pushes they stand for would have numbered them.
    /// (On top rather than under the existing entries, so topping up a list
    /// a few survivors short does not move all of it.) A no-op at any
    /// other time.
    pub fn reserve_free(&mut self, target: usize) {
        if self.free_top != self.free.len() || self.young_floor != self.slots.len() {
            return;
        }
        self.top_up_free(target.saturating_sub(self.free_top));
    }

    /// With no slot pushed since the last collection (`young_floor` the
    /// table's length): puts `add` vacant slots, appended to the table, on
    /// top of the free list's still-free entries (`free[..free_top]`), under
    /// the consumed ones — the next allocations take them in the order (and
    /// with the generation, `0`) pushes would have numbered them — and moves
    /// `young_floor` past them: they
    /// are young once handed out through the free list, whose consumed
    /// entries the next collection visits (as it would have visited them as
    /// pushed slots).
    fn top_up_free(&mut self, add: usize) {
        if self.young_floor != self.slots.len() {
            return;
        }
        let start = self.slots.len();
        // (Slot index `u32::MAX` is never handed out, as in `alloc`.)
        let add = add.min((u32::MAX as usize).saturating_sub(start + 1));
        if add == 0 {
            return;
        }
        self.reserve(add);
        self.slots.extend((0..add).map(|_| Slot {
            value: None,
            generation: 0,
            age: 0,
            occupied: 0,
            dirty: CLEAN,
            scan_lo: 0,
            scan_hi: 0,
        }));
        // Popped from the top: the last entry is handed out first.
        let at = self.free_top;
        self.free
            .splice(at..at, (start..start + add).rev().map(|i| i as u32));
        self.free_top += add;
        self.pins.inserted += add;
        self.young_floor = self.slots.len();
    }

    pub fn alloc(&mut self, value: T) -> Handle {
        // (Counted in `len` through `allocs_since_gc`.)
        self.allocs_since_gc += 1;
        // The free list ran out before the next collection (a nursery
        // larger than the free slots the last one left, or none yet): a
        // batch of vacant slots for this and the next allocations, so
        // compiled code's inline allocation, which only takes the free
        // list (`X64Assembler::p_alloc_object`), finds them.
        // (Only once a collection has run: until then every allocation
        // pushes, which the first collection's sweep scans in one run.)
        if self.free_top == 0 && self.young_floor == self.slots.len() && self.young_floor > 0 {
            let add = (self.slots.len() / 8).clamp(FREE_TOP_UP_MIN, FREE_TOP_UP_MAX);
            self.top_up_free(add);
        }
        if self.free_top > 0 {
            self.free_top -= 1;
            let index = self.free[self.free_top];
            let slot = &mut self.slots[index as usize];
            // A freed slot already had its generation bumped; reuse it as-is.
            debug_assert!(!slot.is_live(), "free list pointed at a live slot");
            let generation = slot.generation;
            slot.age = 0;
            slot.occupied = SLOT_OCCUPIED;
            // The slot is empty, so there is nothing to drop: `forget` the
            // `None` rather than run the drop glue over it.
            core::mem::forget(slot.value.replace(value));
            Handle { index, generation }
        } else {
            // Slot index `u32::MAX` is never handed out: its handle bits are
            // the JIT's empty receiver-cache key (`jit::RECV_CACHE_EMPTY`).
            let index = u32::try_from(self.slots.len())
                .ok()
                .filter(|&i| i != u32::MAX)
                .expect("heap slot space exhausted");
            if self.slots.len() == self.slots.capacity() {
                // The push moves every cell: compiled code caching a cell's
                // address under the prototype epoch must not use it any more
                // (see `jit::props::MethodEntry::value`).
                crate::object::bump_proto_epoch();
            }
            self.slots.push(Slot::live(0, 0, value));
            Handle {
                index,
                generation: 0,
            }
        }
    }

    /// Borrows the value behind `handle`, or `None` if the handle is stale
    /// (its slot was freed/reused) or out of range.
    #[must_use]
    pub fn get(&self, handle: Handle) -> Option<&T> {
        if self.poison.is_some() {
            self.note_poison_use(handle);
        }
        self.slots
            .get(handle.index as usize)?
            .get(handle.generation)
    }

    /// [`get`](Heap::get) always in its caller's line, for the few lookups
    /// on a hot path (a `Map`/`Set` call from compiled code).
    #[must_use]
    #[inline(always)]
    pub fn get_hot(&self, handle: Handle) -> Option<&T> {
        if self.poison.is_some() {
            self.note_poison_use(handle);
        }
        self.slots
            .get(handle.index as usize)?
            .get(handle.generation)
    }

    /// Like [`get`](Heap::get), but exempt from the GC-verification poison check.
    ///
    /// For code that *enumerates* the heap — [`live_handles`](Heap::live_handles)
    /// and friends — rather than following a handle the program handed it. Such a
    /// scan naturally visits objects the collector wanted to free (verification
    /// mode keeps them), which is not a use-after-free and must not be reported as
    /// one.
    #[must_use]
    pub fn peek(&self, handle: Handle) -> Option<&T> {
        self.slots
            .get(handle.index as usize)?
            .get(handle.generation)
    }

    /// Mutably borrows the value behind `handle`, with the same staleness check
    /// as [`get`](Heap::get).
    ///
    /// This is the generational **write barrier**: an old object borrowed
    /// mutably enters the remembered set (once per collection cycle), since
    /// the borrow may store a young reference into it.
    #[inline]
    pub fn get_mut(&mut self, handle: Handle) -> Option<&mut T> {
        if self.poison.is_some() {
            self.note_poison_use(handle);
        }
        self.peek_mut(handle)
    }

    /// [`get_mut`](Heap::get_mut) of a handle its holder keeps without
    /// rooting it (a weak reference): `None` once the collector freed the
    /// object — in verification mode too, where a freed object stays in its
    /// slot, listed (see `Heap::poison`), and resolving it here is not a
    /// use of a collected handle but the holder finding it gone.
    #[cfg(all(feature = "jit", jit_native))]
    #[inline]
    pub fn get_mut_weak(&mut self, handle: Handle) -> Option<&mut T> {
        if self
            .poison
            .as_ref()
            .is_some_and(|p| p.freed.contains(&handle))
        {
            return None;
        }
        self.peek_mut(handle)
    }

    /// The mutable counterpart of [`peek`](Heap::peek): exempt from the
    /// GC-verification poison check, for code driven by a heap enumeration.
    /// Applies the write barrier as [`get_mut`](Heap::get_mut) does.
    #[inline]
    pub fn peek_mut(&mut self, handle: Handle) -> Option<&mut T> {
        let Self {
            slots, remembered, ..
        } = self;
        let slot = slots.get_mut(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        let value = slot.value.as_mut()?;
        if slot.dirty | APPENDED == APPENDED && slot.age >= crate::gc::OLD_AGE {
            if slot.dirty == CLEAN {
                remembered.push(handle.index);
            }
            slot.dirty = DIRTY;
        }
        Some(value)
    }

    /// [`get_mut`](Heap::get_mut) **without** the borrow's write barrier: for
    /// a store whose caller applies the precise one itself — it passes
    /// every reference it stores into the object to
    /// [`record_edge`](Heap::record_edge) (`Realm::write_barrier`), and
    /// changes nothing else that could reference a young object. An old
    /// container whose stores keep it pointing at old objects (or at
    /// numbers) then stays out of the remembered set, and the next minor
    /// collection does not rescan all of it.
    #[inline]
    pub fn get_mut_precise(&mut self, handle: Handle) -> Option<&mut T> {
        if self.poison.is_some() {
            self.note_poison_use(handle);
        }
        self.slots
            .get_mut(handle.index as usize)?
            .get_mut(handle.generation)
    }

    /// [`get_mut`](Heap::get_mut) for a borrow that changes the object's
    /// references only from a position on — appends (a push onto an array, a
    /// new collection entry) and stores past it: `from(value)` is that
    /// position (the current length, for an append). An old object entering
    /// the remembered set this way is traced only from the lowest such
    /// position by the next minor collection ([`APPENDED`]), unless something
    /// borrows it mutably the ordinary way first. The caller must change no
    /// reference before the position, and must not apply the write barrier
    /// again (`Realm::write_barrier`), which would undo this.
    #[inline]
    pub fn get_mut_append(
        &mut self,
        handle: Handle,
        from: impl FnOnce(&T) -> usize,
    ) -> Option<&mut T> {
        if self.poison.is_some() {
            self.note_poison_use(handle);
        }
        let Self {
            slots, remembered, ..
        } = self;
        let slot = slots.get_mut(handle.index as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        let value = slot.value.as_mut()?;
        if slot.dirty | APPENDED == APPENDED && slot.age >= crate::gc::OLD_AGE {
            let at = from(value);
            if slot.dirty == CLEAN {
                remembered.push(handle.index);
            } else if at > (slot.scan_lo as usize | (slot.scan_hi as usize) << 16) {
                // Already appended to, from lower down.
                return Some(value);
            }
            if at <= SCAN_MAX {
                slot.dirty = APPENDED;
                slot.scan_lo = at as u16;
                slot.scan_hi = (at >> 16) as u8;
            } else {
                slot.dirty = DIRTY;
            }
        }
        Some(value)
    }

    /// Test-only: replaces the value behind `handle` with no write barrier
    /// at all (a store the barrier missed, for the verification's tests).
    #[cfg(test)]
    pub(crate) fn swap_value_for_test(&mut self, handle: Handle, value: T) {
        if let Some(v) = self
            .slots
            .get_mut(handle.index as usize)
            .and_then(|s| s.get_mut(handle.generation))
        {
            *v = value;
        }
    }

    /// Where a minor collection traces the remembered object in slot
    /// `index` from: its [`APPENDED`] scan position, else `0` (all of it).
    #[must_use]
    pub fn remembered_from(&self, index: u32) -> usize {
        match self.slots.get(index as usize) {
            Some(slot) if slot.dirty == APPENDED => slot.scan_from(),
            _ => 0,
        }
    }

    /// Enters slot `index` into the remembered set if it holds an old object
    /// that is not there yet (the barrier of [`peek_mut`](Heap::peek_mut)).
    fn remember(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index)
            && slot.is_live()
            && slot.dirty | APPENDED == APPENDED
            && slot.age >= crate::gc::OLD_AGE
        {
            if slot.dirty == CLEAN {
                self.remembered.push(index as u32);
            }
            slot.dirty = DIRTY;
        }
    }

    /// Swaps the *values* held by two live handles, leaving each slot's identity
    /// (generation/age) — and therefore each handle's validity — intact. After
    /// the swap `a` refers to what `b` held and vice-versa. No-op if either
    /// handle is stale or they alias the same slot. Used to transplant a
    /// freshly-built native cell into a placeholder instance handle (a class that
    /// `extends` a native builds the real cell from the `super(...)` arguments,
    /// then moves it into the already-threaded `this` handle).
    pub fn swap(&mut self, a: Handle, b: Handle) {
        self.bump_epoch();
        if a.index == b.index {
            return;
        }
        let (i, j) = (a.index as usize, b.index as usize);
        if i >= self.slots.len() || j >= self.slots.len() {
            return;
        }
        // `split_at_mut` forces a low/high split, so re-associate the two borrows
        // with `a` and `b` before comparing generations. Getting this backwards
        // whenever `a.index > b.index` checked each handle's generation against the
        // *other* slot — harmless for as long as every slot sat at generation 0
        // (nothing was ever freed), but once the collector recycles slots the
        // generations diverge, the check fails, and the swap silently no-ops:
        // a `class X extends Map/TypedArray/...` instance would stay the bare
        // placeholder object it was allocated as.
        let (lo, hi) = if i < j { (i, j) } else { (j, i) };
        let (left, right) = self.slots.split_at_mut(hi);
        let (slot_lo, slot_hi) = (&mut left[lo], &mut right[0]);
        let (sa, sb) = if i < j {
            (slot_lo, slot_hi)
        } else {
            (slot_hi, slot_lo)
        };
        if let (Some(va), Some(vb)) = (sa.get_mut(a.generation), sb.get_mut(b.generation)) {
            core::mem::swap(va, vb);
            // Each slot now holds what the other did: both may point at young
            // objects (or be interior-mutable) — the write barrier.
            self.remember(i);
            self.remember(j);
        }
    }

    /// Whether `handle` still refers to a live object.
    ///
    /// Deliberately bypasses the GC-verification poison check: the collector asks
    /// this about handles it finds in weak side tables, and a *liveness query* on
    /// a collected handle is correct behaviour, not a use-after-free. Only an
    /// actual [`get`](Heap::get)/[`get_mut`](Heap::get_mut) counts as a use.
    #[must_use]
    pub fn is_live(&self, handle: Handle) -> bool {
        self.slots
            .get(handle.index as usize)
            .is_some_and(|s| s.is_live() && s.generation == handle.generation)
    }

    /// A handle to every currently-live slot (used by the collector to find the
    /// sweep set). Order is by slot index.
    #[must_use]
    pub fn live_handles(&self) -> Vec<Handle> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.is_live())
            .map(|(i, slot)| Handle {
                index: i as u32,
                generation: slot.generation,
            })
            .collect()
    }

    /// The number of slots (live or free) — the bound on any handle's index.
    #[must_use]
    pub fn slot_capacity(&self) -> usize {
        self.slots.len()
    }

    /// The sweep of a full collection, in one pass over the slot table: every
    /// live object for which `keep(handle, value)` holds is promoted one
    /// generation; every other one is freed (dropped). Returns the number
    /// freed. Freeing follows [`free`](Heap::free) exactly — the same
    /// generation bump, retirement and free-list order, and GC-verification
    /// mode still only records the handle — but drops each doomed value where
    /// it lies instead of moving it out of the slot first.
    ///
    /// The remembered set is rebuilt from scratch: a survivor for which
    /// `sticky(value)` holds (interior mutability the write barrier cannot
    /// see) enters it for good, every other one leaves it.
    pub fn sweep(
        &mut self,
        mut keep: impl FnMut(Handle, &T) -> bool,
        sticky: impl Fn(&T) -> bool,
    ) -> usize
    where
        T: crate::gc::Trace,
    {
        self.bump_epoch();
        self.fold_allocs();
        self.pins.sweeps = self.pins.sweeps.wrapping_add(1);
        let Self {
            slots,
            free,
            free_top,
            young_floor,
            remembered,
            live,
            poison,
            extra_pool,
            ..
        } = self;
        // Every slot is visited below, so the record of which ones were
        // allocated since the last collection is not needed.
        free.truncate(*free_top);
        remembered.clear();
        let mut swept = 0;
        for (i, slot) in slots.iter_mut().enumerate() {
            let Some(value) = &slot.value else {
                continue;
            };
            let h = Handle {
                index: i as u32,
                generation: slot.generation,
            };
            if keep(h, value) {
                slot.age = slot.age.saturating_add(1);
                if sticky(value) {
                    slot.dirty = STICKY;
                    remembered.push(i as u32);
                } else {
                    slot.dirty = CLEAN;
                }
                continue;
            }
            swept += 1;
            if let Some(p) = poison {
                p.freed.insert(h);
                // Kept (unreachable) for the verification, as an old object:
                // no later minor collection looks for it among the young.
                slot.age = slot.age.max(crate::gc::OLD_AGE);
                slot.dirty = CLEAN;
                continue;
            }
            // See `free` for why a slot leaving the low generation range is
            // retired rather than reused.
            if slot.vacate_release(extra_pool) {
                free.push(i as u32);
            }
            *live -= 1;
        }
        *free_top = free.len();
        *young_floor = slots.len();
        swept
    }

    /// Whether `handle` is a live object of the **young** generation
    /// (allocated since the last collection).
    #[must_use]
    #[inline]
    pub fn is_young(&self, handle: Handle) -> bool {
        self.slots.get(handle.index as usize).is_some_and(|s| {
            s.is_live() && s.generation == handle.generation && s.age < crate::gc::OLD_AGE
        })
    }

    /// Whether `handle`'s object is in the **remembered set** now (an old
    /// object stored into since the last collection, or a sticky one): what a
    /// minor collection rescans. `false` for a stale handle.
    #[must_use]
    pub fn is_remembered(&self, handle: Handle) -> bool {
        self.slots
            .get(handle.index as usize)
            .is_some_and(|s| s.is_live() && s.generation == handle.generation && s.dirty != CLEAN)
    }

    /// [`remembered_from`](Heap::remembered_from) of `handle`'s slot.
    #[must_use]
    pub fn remembered_from_handle(&self, handle: Handle) -> usize {
        self.remembered_from(handle.index)
    }

    /// A minor collection's mark: promotes `handle`'s object to the old
    /// generation if it is a live young one, returning whether it was (so
    /// whether it still has to be traced). The age *is* the mark bit — every
    /// young object the marking does not reach stays at age `0` and is freed
    /// by [`sweep_young`](Heap::sweep_young).
    #[inline]
    pub fn promote_young(&mut self, handle: Handle) -> bool {
        match self.slots.get_mut(handle.index as usize) {
            Some(s)
                if s.is_live()
                    && s.generation == handle.generation
                    && s.age < crate::gc::OLD_AGE =>
            {
                s.age = crate::gc::OLD_AGE;
                true
            }
            _ => false,
        }
    }

    /// Takes the remembered set's slot indices (for a minor collection to
    /// scan); [`sweep_young`](Heap::sweep_young) settles each one's state.
    pub fn take_remembered(&mut self) -> Vec<u32> {
        core::mem::take(&mut self.remembered)
    }

    /// The handle of the live object in slot `index`, if any.
    #[must_use]
    pub fn live_handle_at(&self, index: u32) -> Option<Handle> {
        let slot = self.slots.get(index as usize)?;
        slot.is_live().then_some(Handle {
            index,
            generation: slot.generation,
        })
    }

    /// The sweep of a **minor** collection: frees every young object the
    /// marking left at age `0`, visiting only the slots allocated since the
    /// last collection (the free-list entries consumed since, and the slots
    /// pushed since), so its cost is the nursery's, not the heap's. Returns
    /// the number freed.
    ///
    /// `rescanned` is what [`take_remembered`](Heap::take_remembered) handed
    /// out: those slots leave the remembered set unless `sticky(value)` holds,
    /// as do the surviving young objects for which it holds. Afterwards no
    /// object is young, so no old-to-young edge exists.
    pub fn sweep_young(&mut self, rescanned: Vec<u32>, sticky: impl Fn(&T) -> bool) -> usize
    where
        T: crate::gc::Trace,
    {
        self.bump_epoch();
        self.fold_allocs();
        self.pins.sweeps = self.pins.sweeps.wrapping_add(1);
        let Self {
            slots,
            free,
            free_top,
            young_floor,
            remembered,
            live,
            poison,
            extra_pool,
            ..
        } = self;
        for index in rescanned {
            let slot = &mut slots[index as usize];
            match &slot.value {
                Some(value) if sticky(value) => {
                    slot.dirty = STICKY;
                    remembered.push(index);
                }
                _ => slot.dirty = CLEAN,
            }
        }
        let floor = *young_floor;
        if poison.is_none() {
            let swept = sweep_young_fast(
                slots, free, *free_top, floor, &sticky, remembered, extra_pool,
            );
            *live -= swept;
            *free_top = free.len();
            *young_floor = slots.len();
            return swept;
        }
        let mut swept = 0;
        // Counted locally (and the tables walked as plain slices), so the
        // loops below keep their state in registers.
        let mut live_n = *live;
        let mut poison = poison.as_deref_mut();
        // The free-list entries consumed since the last collection: each one
        // freed again is written back over the consumed part, which never
        // runs ahead of the reading.
        let mut kept = *free_top;
        {
            let slots = slots.as_mut_slice();
            let free = free.as_mut_slice();
            let start = kept;
            for r in start..free.len() {
                let i = free[r];
                let i_us = i as usize;
                let slot = &mut slots[i_us];
                let p = poison.as_deref_mut();
                if settle_young(
                    slot,
                    i_us,
                    &sticky,
                    remembered,
                    &mut swept,
                    &mut live_n,
                    p,
                    extra_pool,
                ) {
                    free[kept] = i;
                    kept += 1;
                }
            }
        }
        free.truncate(kept);
        // The slots pushed since.
        for (i, slot) in slots.iter_mut().enumerate().skip(floor) {
            let p = poison.as_deref_mut();
            if settle_young(
                slot,
                i,
                &sticky,
                remembered,
                &mut swept,
                &mut live_n,
                p,
                extra_pool,
            ) {
                free.push(i as u32);
            }
        }
        *live = live_n;
        *free_top = free.len();
        *young_floor = slots.len();
        swept
    }

    /// **GC verification** of the generational invariants, for a minor
    /// collection about to run: every old object outside the remembered set
    /// points at no young object (`edges(value, out)` pushes a value's
    /// outgoing handles) nor is `sticky`, and every young object is one
    /// [`sweep_young`](Heap::sweep_young) will visit. Returns the first
    /// offending `(container, young target)` — the target equal to the
    /// container for an untracked young object. Walks the whole heap.
    pub fn remembered_violation(
        &self,
        mut edges: impl FnMut(&T, &mut Vec<Handle>),
        mut head_edges: impl FnMut(&T, usize, &mut Vec<Handle>),
        sticky: impl Fn(&T) -> bool,
    ) -> Option<(Handle, Handle)> {
        let mut tracked = alloc::vec![false; self.slots.len()];
        for &i in &self.free[self.free_top..] {
            tracked[i as usize] = true;
        }
        for t in tracked.iter_mut().skip(self.young_floor) {
            *t = true;
        }
        let mut out = Vec::new();
        let recorded = self.poison.as_deref().map(|p| &p.freed);
        let mut i = 0;
        while i < self.slots.len() {
            // (A run of collected slots, only kept for the verification:
            // passed over as each of them would be, below.)
            if i % 64 == 0 && recorded.is_some_and(|f| f.block_recorded(i)) {
                i += 64;
                continue;
            }
            let (idx, slot) = (i, &self.slots[i]);
            i += 1;
            let i = idx;
            let Some(value) = &slot.value else {
                continue;
            };
            let h = Handle {
                index: i as u32,
                generation: slot.generation,
            };
            if slot.age < crate::gc::OLD_AGE {
                if !tracked[i] {
                    return Some((h, h));
                }
                continue;
            }
            if slot.dirty == APPENDED {
                // Remembered for what was appended: nothing before its scan
                // position may point at a young object.
                out.clear();
                head_edges(value, slot.scan_from(), &mut out);
                if let Some(&t) = out.iter().find(|&&t| self.is_young(t)) {
                    return Some((h, t));
                }
                continue;
            }
            if slot.dirty != CLEAN || self.poison.as_ref().is_some_and(|p| p.freed.contains(&h)) {
                // Remembered, or collected (only kept for the verification).
                continue;
            }
            if sticky(value) {
                return Some((h, h));
            }
            out.clear();
            edges(value, &mut out);
            if let Some(&t) = out.iter().find(|&&t| self.is_young(t)) {
                return Some((h, t));
            }
        }
        None
    }

    /// The generational age of `handle`'s object (collections survived), or
    /// `None` if stale. `0` is the young generation.
    #[must_use]
    pub fn age(&self, handle: Handle) -> Option<u8> {
        let slot = self.slots.get(handle.index as usize)?;
        (slot.is_live() && slot.generation == handle.generation).then_some(slot.age)
    }

    /// Handles to live objects whose age satisfies `keep` — e.g. the young
    /// generation (`|a| a == 0`).
    #[must_use]
    pub fn handles_where(&self, keep: impl Fn(u8) -> bool) -> Vec<Handle> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.is_live() && keep(slot.age))
            .map(|(i, slot)| Handle {
                index: i as u32,
                generation: slot.generation,
            })
            .collect()
    }

    /// The explicit **write barrier**: enters `container` into the remembered
    /// set when an old-generation `container` is made to point at a
    /// young-generation `target` (an old→young edge a minor collection must
    /// treat as a root). A no-op for young containers or old→old edges. (A
    /// store through [`get_mut`](Heap::get_mut) needs no call: the borrow is
    /// the barrier.)
    pub fn record_edge(&mut self, container: Handle, target: Handle, old_age: u8) {
        if self.age(container).is_some_and(|a| a >= old_age)
            && self.age(target).is_some_and(|a| a < old_age)
        {
            self.remember(container.index as usize);
        }
    }

    /// Handles to the remembered-set objects that are still live.
    #[must_use]
    pub fn remembered_roots(&self) -> Vec<Handle> {
        self.remembered
            .iter()
            .filter_map(|&index| self.live_handle_at(index))
            .collect()
    }

    /// Compacts the `keep` (live) objects to the front of the slot table,
    /// discarding everything else, and returns the forwarding map
    /// `(old_handle → new_handle)`. Slot generations reset to `0`, so every
    /// pre-compaction handle is invalid *except* via the returned map — the
    /// moving collector uses it to fix up references. Ages (generations
    /// survived) are preserved; the free list and remembered set are cleared.
    pub fn compact_to(&mut self, keep: &crate::gc::MarkSet) -> Vec<(Handle, Handle)> {
        self.bump_epoch();
        // A fresh high-range generation for this compaction's slots, disjoint
        // from any old handle's generation.
        let new_gen = self.compact_gen;
        self.compact_gen = self.compact_gen.wrapping_add(1).max(COMPACT_GEN_BASE);

        let old_slots = core::mem::take(&mut self.slots);
        self.free.clear();
        self.remembered.clear();
        let mut new_slots: Vec<Slot<T>> = Vec::new();
        let mut map: Vec<(Handle, Handle)> = Vec::new();
        for (i, slot) in old_slots.into_iter().enumerate() {
            let Slot {
                value: Some(value),
                generation,
                age,
                ..
            } = slot
            else {
                continue;
            };
            let old = Handle {
                index: i as u32,
                generation,
            };
            if keep.contains(&old) {
                let new = Handle {
                    index: new_slots.len() as u32,
                    generation: new_gen,
                };
                new_slots.push(Slot::live(new_gen, age, value));
                map.push((old, new));
            }
        }
        self.slots = new_slots;
        self.live = self.slots.len();
        self.counted = self.allocs_since_gc;
        // GC-verification mode's records name slots of the table just
        // replaced: the objects it kept for them are gone (unmarked, so not
        // copied), and the slots past the compacted ones are pushed afresh at
        // generation `0`, the bits of many a recorded handle. Kept, they would
        // count a new object's use as a use of a collected one; every live
        // reference was forwarded, so no recorded handle is held any more.
        if let Some(p) = &mut self.poison {
            p.freed = FreedSet::default();
        }
        // Ages are kept, so a young survivor stays young: every slot is a
        // candidate for the next minor collection's sweep (which skips the old
        // ones), and every old one is remembered, which also settles the
        // sticky ones there.
        self.free_top = 0;
        self.young_floor = 0;
        self.pins.sweeps = self.pins.sweeps.wrapping_add(1);
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.age >= crate::gc::OLD_AGE {
                slot.dirty = DIRTY;
                self.remembered.push(i as u32);
            }
        }
        map
    }

    /// Frees the slot behind `handle`, returning its value. The slot's
    /// generation is bumped so existing handles to it become stale. A stale or
    /// out-of-range handle frees nothing and returns `None`.
    pub fn free(&mut self, handle: Handle) -> Option<T> {
        self.bump_epoch();
        // GC-verification mode keeps the object alive and only records the
        // intent, so a root-set gap shows up as a counted *use* of a collected
        // handle instead of as silent corruption.
        if let Some(p) = &mut self.poison {
            p.freed.insert(handle);
            return None;
        }
        self.fold_allocs();
        let slot = self.slots.get_mut(handle.index as usize)?;
        match slot.generation {
            generation if slot.is_live() && generation == handle.generation => {
                // Bump the generation and take the value out. The bump must stay
                // strictly below the compaction-reserved range, so free/reuse
                // generations remain disjoint from those `compact_to` hands out
                // (>= COMPACT_GEN_BASE).
                //
                // A slot whose generation would leave that range is **retired**
                // instead of wrapping back to 0: it is dropped from the free list
                // and never reallocated. Wrapping was sound while the slot's own
                // handles were the only consumers, but the realm keeps several
                // handle-*keyed* side tables (`aux_props`, `fn_source`, the array
                // integrity flag sets, …) whose entries are only pruned
                // opportunistically; a wrapped generation could make a brand-new
                // object collide with a stale entry (inheriting, say, another
                // array's "frozen" flag). Retiring costs one dead slot per 32767
                // reuses of that slot and removes the hazard outright.
                let next_gen = generation.wrapping_add(1);
                let retire = next_gen >= COMPACT_GEN_BASE;
                let value = slot.value.take().expect("a live slot holds a value");
                slot.occupied = 0;
                slot.generation = next_gen;
                if slot.dirty != CLEAN {
                    // Each remembered slot is listed exactly once, and only
                    // while it is non-`CLEAN`.
                    slot.dirty = CLEAN;
                    self.remembered.retain(|&i| i != handle.index);
                }
                if !retire {
                    // Among the still-free entries: those past `free_top` are
                    // the record of what was allocated since the collection.
                    self.free.insert(self.free_top, handle.index);
                    self.free_top += 1;
                    self.pins.inserted += 1;
                }
                self.live -= 1;
                Some(value)
            }
            _ => None,
        }
    }
}

/// What [`settle_young_fast`] did with a young slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Already free.
    Kept,
    /// Holds a marked (promoted) value — or the slot is listed twice — for
    /// [`settle_survivor`].
    Survivor,
    /// Freed, and goes back on the free list.
    Freed,
    /// Freed, but retired: its generation left the low range (see
    /// [`Heap::free`]).
    Retired,
}

/// [`Heap::sweep_young`] outside GC-verification mode: frees every young
/// object left unmarked among the free-list entries consumed since the last
/// collection (from `free_top`) and the slots pushed since (from `floor`),
/// and returns how many it freed.
///
/// The per-object work is what bounds a minor collection of short-lived
/// garbage, so the loops carry as little as they can: the count freed is
/// worked out from the free list's growth afterwards (only a retired slot,
/// which is rare, is counted as it happens), and an entry freed again stays
/// where it is. An entry that leaves the list (a survivor, or the second
/// listing of a slot) takes the last unvisited entry's place, so removing
/// it costs O(1) whatever its position: survivors are mostly the latest
/// allocations, which head the consumed part, and closing their holes by
/// moving everything after them down cost a copy of the whole nursery's
/// entries per collection. (Only the order in which the freed slots are
/// handed out again changes.)
fn sweep_young_fast<T: crate::gc::Trace, S: Fn(&T) -> bool>(
    slots: &mut Vec<Slot<T>>,
    free: &mut Vec<u32>,
    free_top: usize,
    floor: usize,
    sticky: &S,
    remembered: &mut Vec<u32>,
    pool: &mut crate::object::ExtraPool,
) -> usize {
    // Everything the per-slot work needs only off its common path, behind
    // one pointer: the loops then keep their own state in registers.
    let mut cx = SweepCx {
        sticky,
        remembered,
        pool,
        retired: 0,
    };
    let kept = {
        let slots = slots.as_mut_slice();
        // The consumed entries: `list[..r]` visited and freed again,
        // `list[r..]` not visited yet. An entry that leaves the list takes
        // the last unvisited one's place, and the list shrinks by one.
        let mut list: &mut [u32] = &mut free[free_top..];
        let mut r = 0;
        while let Some(&i) = list.get(r) {
            // (The failure path takes nothing of the entry, so the common
            // one keeps no copy of it.)
            let Some(slot) = slots.get_mut(i as usize) else {
                bad_free_entry()
            };
            match settle_young_fast(slot, &mut cx) {
                Fate::Freed => r += 1,
                fate => {
                    // (The index read again, so the common path keeps
                    // nothing of it live past the release.)
                    let i = list[r];
                    if fate == Fate::Survivor {
                        settle_survivor(&mut slots[i as usize], i, &mut cx);
                    }
                    let last = list.len() - 1;
                    list[r] = list[last];
                    list = &mut core::mem::take(&mut list)[..last];
                }
            }
        }
        free_top + list.len()
    };
    free.truncate(kept);
    for (i, slot) in slots.iter_mut().enumerate().skip(floor) {
        match settle_young_fast(slot, &mut cx) {
            Fate::Freed => free.push(i as u32),
            Fate::Survivor => settle_survivor(slot, i as u32, &mut cx),
            Fate::Kept | Fate::Retired => {}
        }
    }
    free.len() - free_top + cx.retired
}

/// A free-list entry past the slot table: never (entries are only ever
/// made from its indices, and it never shrinks but in a compaction, which
/// empties the list).
#[cold]
#[inline(never)]
fn bad_free_entry() -> ! {
    unreachable!("free list entry past the slot table")
}

/// What [`settle_young_fast`] needs besides the slot, off its common path.
struct SweepCx<'a, S> {
    sticky: &'a S,
    remembered: &'a mut Vec<u32>,
    pool: &'a mut crate::object::ExtraPool,
    /// The slots freed and retired so far (rare: see [`Heap::free`]).
    retired: usize,
}

/// [`settle_young`] outside GC-verification mode. A retired slot is also
/// counted in `cx`.
#[inline(always)]
fn settle_young_fast<T: crate::gc::Trace, S: Fn(&T) -> bool>(
    slot: &mut Slot<T>,
    cx: &mut SweepCx<'_, S>,
) -> Fate {
    if !slot.is_live() {
        return Fate::Kept;
    }
    if slot.age >= crate::gc::OLD_AGE {
        return Fate::Survivor;
    }
    if slot.vacate_release(cx.pool) {
        Fate::Freed
    } else {
        cx.retired += 1;
        Fate::Retired
    }
}

/// A marked (promoted) young object, or a slot listed twice, in
/// [`settle_young_fast`]: enters the remembered set if its value is
/// `sticky`. Out of line, keeping the sweep loop's common path small.
#[inline(never)]
fn settle_survivor<T, S: Fn(&T) -> bool>(slot: &mut Slot<T>, i: u32, cx: &mut SweepCx<'_, S>) {
    if slot.dirty == CLEAN
        && let Some(value) = &slot.value
        && (cx.sticky)(value)
    {
        slot.dirty = STICKY;
        cx.remembered.push(i);
    }
}

/// One young slot's fate in [`Heap::sweep_young`]: a promoted (marked)
/// object stays — entering the remembered set if `sticky` — and an unmarked
/// one is freed (or, in GC-verification mode, recorded and kept). Returns
/// whether slot `i` goes back on the free list.
#[inline(always)]
#[allow(clippy::too_many_arguments)] // the sweep's split borrows
fn settle_young<T: crate::gc::Trace>(
    slot: &mut Slot<T>,
    i: usize,
    sticky: &impl Fn(&T) -> bool,
    remembered: &mut Vec<u32>,
    swept: &mut usize,
    live: &mut usize,
    poison: Option<&mut PoisonState>,
    pool: &mut crate::object::ExtraPool,
) -> bool {
    let Some(value) = &slot.value else {
        return false;
    };
    if slot.age >= crate::gc::OLD_AGE {
        // Marked (promoted), or a slot listed twice.
        if slot.dirty == CLEAN && sticky(value) {
            slot.dirty = STICKY;
            remembered.push(i as u32);
        }
        return false;
    }
    *swept += 1;
    if let Some(p) = poison {
        p.freed.insert(Handle {
            index: i as u32,
            generation: slot.generation,
        });
        slot.age = crate::gc::OLD_AGE;
        return false;
    }
    *live -= 1;
    slot.vacate_release(pool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;

    #[test]
    fn alloc_get_and_len() {
        let mut h: Heap<i32> = Heap::new();
        assert!(h.is_empty());
        let a = h.alloc(10);
        let b = h.alloc(20);
        assert_eq!(h.len(), 2);
        assert_eq!(h.get(a), Some(&10));
        assert_eq!(h.get(b), Some(&20));
        *h.get_mut(a).unwrap() = 11;
        assert_eq!(h.get(a), Some(&11));
    }

    #[test]
    fn free_returns_value_and_invalidates_handle() {
        let mut h: Heap<&str> = Heap::new();
        let a = h.alloc("hello");
        assert!(h.is_live(a));
        assert_eq!(h.free(a), Some("hello"));
        assert!(!h.is_live(a));
        assert_eq!(h.get(a), None);
        assert_eq!(h.len(), 0);
        // Double free is a no-op.
        assert_eq!(h.free(a), None);
    }

    #[test]
    fn reused_slot_makes_old_handle_stale() {
        let mut h: Heap<i32> = Heap::new();
        let a = h.alloc(1);
        h.free(a);
        // The next alloc reuses a's slot but with a bumped generation.
        let b = h.alloc(2);
        assert_eq!(b.to_raw() & 0xffff_ffff, a.to_raw() & 0xffff_ffff); // same index
        assert_ne!(a, b); // different generation
        assert_eq!(h.get(b), Some(&2));
        assert_eq!(h.get(a), None); // the old handle no longer resolves
    }

    #[test]
    fn free_list_reuses_before_growing() {
        let mut h: Heap<i32> = Heap::new();
        let a = h.alloc(1);
        let b = h.alloc(2);
        let c = h.alloc(3);
        h.free(b);
        // Reuses b's slot rather than allocating a fourth.
        let d = h.alloc(4);
        assert_eq!(h.slots.len(), 3);
        assert_eq!(h.len(), 3);
        assert_eq!(h.get(a), Some(&1));
        assert_eq!(h.get(c), Some(&3));
        assert_eq!(h.get(d), Some(&4));
    }

    #[test]
    fn swap_works_in_both_index_orders_with_differing_generations() {
        // Regression: `swap` compared each handle's generation against the *other*
        // slot whenever `a.index > b.index`. That was invisible while nothing was
        // ever freed (every slot sat at generation 0) but silently no-ops once the
        // collector recycles slots and generations diverge.
        for reversed in [false, true] {
            let mut h: Heap<i32> = Heap::new();
            // Give slot 0 a generation of 2 and slot 1 a generation of 1, so the
            // crossed comparison cannot accidentally succeed.
            let s0 = h.alloc(0);
            h.free(s0);
            let s0 = h.alloc(0);
            h.free(s0);
            let low = h.alloc(10);
            let scratch = h.alloc(0);
            h.free(scratch);
            let high = h.alloc(20);
            assert_ne!(low.generation, high.generation, "generations must differ");
            assert!(low.index < high.index || high.index < low.index);

            let (a, b) = if reversed { (high, low) } else { (low, high) };
            h.swap(a, b);
            assert_eq!(h.get(a), Some(&if reversed { 10 } else { 20 }));
            assert_eq!(h.get(b), Some(&if reversed { 20 } else { 10 }));
        }
    }

    #[test]
    fn gc_verify_records_end_with_the_compaction_that_drops_their_slots() {
        // Verification mode records a swept object's handle (and keeps the
        // object); compaction drops it and rebuilds the slot table, and a
        // later allocation pushes a slot at a recorded index and generation.
        // Its use is no use of a collected handle.
        struct V;
        impl crate::gc::Trace for V {
            fn trace(&self, _: &mut dyn FnMut(Handle)) {}
        }
        let mut h: Heap<V> = Heap::new();
        h.enable_gc_verify(true);
        let kept = h.alloc(V);
        let dead = h.alloc(V);
        let mut marks = crate::gc::MarkSet::default();
        marks.insert(kept);
        crate::gc::sweep_full(&mut h, &marks);
        assert!(h.get(kept).is_some());
        let map = h.compact_to(&marks);
        assert_eq!(map.len(), 1);
        let fresh = h.alloc(V);
        assert_eq!(fresh, dead, "the pushed slot takes the swept handle's bits");
        assert!(h.get(fresh).is_some());
        assert_eq!(h.gc_verify_hits(), 0);
    }

    #[test]
    fn a_slot_is_retired_rather_than_wrapping_its_generation() {
        // Handle identity must be globally unique for the lifetime of the heap:
        // the realm keeps handle-keyed side tables that are only pruned
        // opportunistically, so a wrapped generation could let a brand-new object
        // inherit a dead one's entry. The slot is dropped instead.
        let mut h: Heap<i32> = Heap::new();
        let mut last = h.alloc(1);
        // Cycle one slot until it retires; every handle handed out must be distinct.
        let mut seen = BTreeSet::new();
        for _ in 0..(COMPACT_GEN_BASE as usize + 4) {
            assert!(seen.insert(last), "a handle was handed out twice: {last:?}");
            h.free(last);
            last = h.alloc(1);
        }
        // Retirement means the table grew past the single recycled slot.
        assert!(h.slots.len() > 1, "the exhausted slot should have retired");
    }

    #[test]
    fn minor_sweeps_keep_the_free_list_exact() {
        // Survivors at every position of the consumed free-list entries (the
        // sweep closes the holes they leave), explicit frees of young and old
        // objects (a slot listed twice), and enough cycles for the busiest
        // slots to retire: after every sweep the list holds each vacant,
        // unretired slot exactly once, and nothing else.
        struct V;
        impl crate::gc::Trace for V {
            fn trace(&self, _: &mut dyn FnMut(Handle)) {}
        }
        let mut h: Heap<V> = Heap::new();
        let mut old: Vec<Handle> = Vec::new();
        let mut rng = 0x2545_f491_u32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        // Start every slot near the end of the low generation range, so that
        // the busiest ones retire within the run.
        let first: Vec<Handle> = (0..48).map(|_| h.alloc(V)).collect();
        for x in first {
            h.free(x);
        }
        for s in &mut h.slots {
            s.generation = COMPACT_GEN_BASE - 300;
        }
        for _ in 0..4000 {
            let n = 1 + (next() % 9) as usize;
            let young: Vec<Handle> = (0..n).map(|_| h.alloc(V)).collect();
            let mut kept = Vec::new();
            let mut dead = 0;
            for &y in &young {
                match next() % 11 {
                    0 | 1 => {
                        assert!(h.promote_young(y));
                        kept.push(y);
                    }
                    2 => {
                        h.free(y);
                        if next() % 2 == 0 {
                            // Reallocated at once: its index is consumed twice
                            // (unless freeing it retired the slot).
                            let again = h.alloc(V);
                            if y.generation() + 1 < COMPACT_GEN_BASE {
                                assert_eq!(again.index(), y.index());
                            }
                            assert!(h.promote_young(again));
                            kept.push(again);
                        }
                    }
                    _ => dead += 1,
                }
            }
            let before = h.len();
            let swept = h.sweep_young(Vec::new(), |_| false);
            assert_eq!(swept, dead);
            assert_eq!(h.len(), before - swept);
            for &k in &kept {
                assert!(h.is_live(k) && !h.is_young(k));
            }
            old.extend(kept);
            if old.len() > 24 {
                for x in old.drain(..12) {
                    h.free(x);
                }
            }
            let mut listed = BTreeSet::new();
            for &i in &h.free {
                assert!(listed.insert(i), "slot {i} listed twice");
                assert!(!h.slots[i as usize].is_live(), "live slot {i} listed");
            }
            assert_eq!(h.free_top, h.free.len());
            assert_eq!(h.young_floor, h.slots.len());
            for (i, s) in h.slots.iter().enumerate() {
                let retired = s.generation >= COMPACT_GEN_BASE;
                assert_eq!(
                    !s.is_live() && !retired,
                    listed.contains(&(i as u32)),
                    "slot {i}"
                );
            }
        }
        assert!(
            h.slots.iter().any(|s| s.generation >= COMPACT_GEN_BASE),
            "some slot should have retired"
        );
    }

    #[test]
    fn handle_raw_round_trips() {
        for &(index, generation) in &[(0u32, 0u16), (1, 0), (42, 7), (0xffff_ffff, 0xffff)] {
            let raw = Handle { index, generation }.to_raw();
            assert!(raw <= 0x0000_ffff_ffff_ffff, "fits in 48 bits");
            let back = Handle::from_raw(raw);
            assert_eq!(back, Handle { index, generation });
        }
    }

    #[test]
    fn handles_index_into_the_heap_via_raw() {
        // The round-trip a NaN-boxed handle would take: store the raw payload,
        // reconstruct the handle, resolve the object.
        let mut h: Heap<i32> = Heap::new();
        let handle = h.alloc(99);
        let raw = handle.to_raw();
        let reconstructed = Handle::from_raw(raw);
        assert_eq!(h.get(reconstructed), Some(&99));
    }

    #[test]
    fn a_slot_adds_one_word_to_its_cell() {
        // `Option<Cell>` takes the cell's niche, and the generation, age and
        // occupancy byte share the one word the slot adds.
        use crate::cell::Cell;
        use core::mem::size_of;
        assert_eq!(size_of::<Option<Cell>>(), size_of::<Cell>());
        assert_eq!(size_of::<Slot<Cell>>(), size_of::<Cell>() + 8);
    }
}
