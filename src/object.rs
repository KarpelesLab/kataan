//! The performance-era object: a [`Shape`] (hidden class) paired with a flat
//! vector of [`NanBox`] value slots (`ROADMAP.md` §3).
//!
//! This composes the three object-model pillars. An object holds:
//! - a shared, immutable [`Shape`] describing *where* each property lives, and
//! - a dense `Vec<NanBox>` holding the property *values* by slot index.
//!
//! Reading a property is a shape lookup (cacheable on the shape pointer) plus a
//! slot load; adding one transitions the shape and pushes a slot. Objects of the
//! same structure share a shape, so the per-object cost is just the value
//! vector — and a handle into a [`Heap`] is how other values point at it.
//!
//! An object that accumulates more own properties than the realm's
//! `object_dictionary_threshold` switches, behind this same method API, from the
//! shaped representation to a **dictionary** (`Mode::Dict`): an
//! insertion-ordered map that creates no further shape transitions. This bounds
//! the shape transition-tree's growth for programs that pile up unbounded unique
//! keys (MEM-3), at the cost of the per-shape inline-cache fast path for those
//! (now-atypical) objects.
//!
//! [`Shape`]: crate::shape::Shape
//! [`NanBox`]: crate::nanbox::NanBox
//! [`Heap`]: crate::heap::Heap
//!
//! Pure, safe `alloc`-only Rust; this is the representation the bytecode VM will
//! migrate onto once the GC that manages the heap lands.

use crate::nanbox::NanBox;
use crate::shape::Shape;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::ToString;
use alloc::vec::Vec;

/// The numeric value of `k` if it is a canonical array-index key (a non-negative
/// integer `< 2^32 - 1` whose decimal form is exactly `k`), else `None`.
fn array_index(k: &str) -> Option<u32> {
    k.parse::<u32>()
        .ok()
        .filter(|n| *n < u32::MAX && n.to_string() == k)
}

/// How an [`Object`] stores its data properties.
///
/// Objects start `Shaped` — a shared hidden-class [`Shape`] plus value slots
/// indexed by the shape's slot numbers — which is the zero-overhead
/// representation for normal objects whose structure is shared across many
/// instances. An object that accumulates more own properties than the realm's
/// `object_dictionary_threshold` converts in place to `Dict` mode, an
/// insertion-ordered map (see [`DictData`]) that adds **no** shape
/// transitions: this bounds the shape transition-tree's growth for programs
/// that pile up unbounded unique keys (MEM-3).
///
/// The mode is the object's first byte, and since only two of its 256 values
/// are valid, the rest are a niche the enclosing `Cell` encodes its other
/// variants in: a `Cell::Object` needs no tag of its own, so a heap cell is no
/// larger than an object. (Compiled code reads the cell's tag and the mode at
/// the same, probed, offset.)
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// A shape plus slots.
    Shaped = 0,
    /// A dictionary ([`ObjectExtra::dict`]).
    Dict = 1,
}

/// A dictionary-mode object's properties: values keyed by name, with a
/// parallel list preserving insertion order.
///
/// Each map entry records its key's index in `order`. `delete` leaves a
/// `None` **tombstone** at that index instead of removing it (an eager
/// removal is a linear `retain`, so deleting n keys was O(n²) — 20 000
/// deletes took 9.7 s against node's 2 ms); a re-added key is appended,
/// which is exactly the spec's "a re-created property is chronologically
/// new". Enumeration skips tombstones without consulting the map, and
/// `compact_order` drops them once they outnumber the live keys.
#[derive(Clone, Default)]
pub(crate) struct DictData {
    order: Vec<Option<DictKey>>,
    map: BTreeMap<DictKey, DictSlot>,
}

/// A dictionary key, shared by its map entry and its `order` entry (and by
/// a copy of the dictionary: `{ ...big }` clones the map without copying a
/// single key). An `Rc`, not an `Arc`: copying a large dictionary and
/// sweeping one bump and drop two counts per key, and an atomic count made
/// each a locked instruction that also held the walk's cache misses back
/// from overlapping (the empty statics below, which hold no key, are made
/// `Sync` by [`EmptyStatic`]).
type DictKey = alloc::rc::Rc<str>;

/// One of the empty, immutable statics an object without an `extra` part
/// or a dictionary reads ([`EMPTY_EXTRA`], [`EMPTY_DICT`]), shareable
/// although its type holds [`DictKey`]s (which are not `Sync`).
struct EmptyStatic<T>(T);

// SAFETY: only `EmptyStatic<ObjectExtra>` and `EmptyStatic<DictData>` exist,
// each holding values with no element at all — empty `Vec`s and maps, `None`
// options — and no interior mutability (both types were `Sync` while their
// keys were `Arc`s). A shared reference to one can only read that nothing
// is there; no `Rc` exists in it whose count another thread could touch.
#[allow(unsafe_code)]
unsafe impl Sync for EmptyStatic<ObjectExtra> {}
// SAFETY: as above.
#[allow(unsafe_code)]
unsafe impl Sync for EmptyStatic<DictData> {}
// SAFETY: as above (`EmptyStatic<Rare>` exists too, equally empty).
#[allow(unsafe_code)]
unsafe impl Sync for EmptyStatic<Rare> {}

/// How many property values an object stores inline, in its own cell, before
/// spilling to a separate allocation. Most objects are small (a point, a
/// literal, a class instance with a few fields), so they need no allocation
/// beyond their heap cell — and dropping a dead one frees nothing.
pub(crate) const INLINE_SLOTS: usize = 4;

/// How many spilled slot values (past [`INLINE_SLOTS`]) the out-of-line part
/// holds in its own allocation, before the rest go to a further `Vec`: slot
/// `i` in `INLINE_SLOTS..INLINE_SLOTS + SPILL_NEAR` is one load away from
/// the object (its `extra` pointer) rather than two, and an object of up to
/// `INLINE_SLOTS + SPILL_NEAR` properties needs no allocation beyond its
/// `extra` part.
pub(crate) const SPILL_NEAR: usize = 8;

/// The first slot past the near spill (the rare part's `far` values).
pub(crate) const FAR_FROM: usize = INLINE_SLOTS + SPILL_NEAR;

/// The most slots a shaped object holds (its count is a `u16`); an object
/// that would grow past it becomes a dictionary, whatever the realm's
/// threshold.
const MAX_SHAPED_LEN: usize = u16::MAX as usize;

/// A dictionary-mode property: its value and its key's index in the insertion
/// `order` (see [`DictData`]).
#[derive(Clone, Copy)]
struct DictSlot {
    value: NanBox,
    pos: usize,
}

/// An object's own properties taken out of it whole by
/// [`Object::plain_copy`], for [`Object::adopt_plain`] to give to an empty
/// object: a layout and its slot values, or a dictionary.
pub(crate) struct PlainCopy(PlainRepr);

enum PlainRepr {
    Shaped(Rc<Shape>, Vec<NanBox>),
    Dict(Box<DictData>),
}

impl PlainCopy {
    /// Whether there is no property.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        match &self.0 {
            PlainRepr::Shaped(_, v) => v.is_empty(),
            PlainRepr::Dict(d) => d.map.is_empty(),
        }
    }

    /// How many properties there are.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match &self.0 {
            PlainRepr::Shaped(_, v) => v.len(),
            PlainRepr::Dict(d) => d.map.len(),
        }
    }

    /// Whether there is a property `key`.
    #[must_use]
    pub(crate) fn contains(&self, key: &str) -> bool {
        match &self.0 {
            PlainRepr::Shaped(s, _) => s.contains(key),
            PlainRepr::Dict(d) => d.map.contains_key(key),
        }
    }

    /// A shaped copy of the layout `shape` with `values` in its slots (the
    /// caller's to make consistent: one value per key of `shape`).
    #[must_use]
    pub(crate) fn shaped(shape: Rc<Shape>, values: Vec<NanBox>) -> Self {
        Self(PlainRepr::Shaped(shape, values))
    }

    /// The layout of a shaped copy (`None` for a dictionary).
    #[must_use]
    pub(crate) fn shape(&self) -> Option<&Rc<Shape>> {
        match &self.0 {
            PlainRepr::Shaped(s, _) => Some(s),
            PlainRepr::Dict(_) => None,
        }
    }

    /// Calls `f` with each value (in no particular order).
    pub(crate) fn for_each_value(&self, mut f: impl FnMut(NanBox)) {
        match &self.0 {
            PlainRepr::Shaped(_, v) => v.iter().copied().for_each(f),
            PlainRepr::Dict(d) => d.map.values().for_each(|s| f(s.value)),
        }
    }

    /// Calls `f` with each `(key, value)` in insertion order.
    pub(crate) fn for_each_entry(&self, mut f: impl FnMut(&str, NanBox)) {
        match &self.0 {
            PlainRepr::Shaped(shape, v) => {
                for (k, v) in shape.keys().into_iter().zip(v) {
                    f(k, *v);
                }
            }
            PlainRepr::Dict(d) => {
                for k in d.order.iter().flatten() {
                    if let Some(s) = d.map.get(k) {
                        f(k, s.value);
                    }
                }
            }
        }
    }
}

/// `ObjectExtra`'s `class_tag` for "no class".
const NO_CLASS_TAG: u32 = u32::MAX;

/// [`Object`]'s `proto` word for "no prototype" (no handle packs to it: a
/// raw handle uses only the low 48 bits).
pub(crate) const NO_PROTO: u64 = u64::MAX;

/// [`Object::jit_flags`] bit: a host-exotic object (see
/// `Realm::mark_host_exotic`) — compiled code reads none of its properties
/// inline.
pub const JIT_FLAG_EXOTIC: u8 = 1;
/// [`Object::jit_flags`] bit: an object whose property writes need more than
/// the ordinary store (a global object, whose writes reach the global
/// bindings; a built-in prototype whose method overwrites are tracked) —
/// compiled code writes none of its properties inline.
pub const JIT_FLAG_NO_INLINE_SET: u8 = 2;
/// [`Object::jit_flags`] bit: the object has (or once had) a non-writable own
/// property, so compiled code's in-place store must go to the helper (which
/// checks the key). Set by [`Object::set_readonly`], never cleared.
pub const JIT_FLAG_READONLY: u8 = 4;
/// [`Object::jit_flags`] bit: a realm's global object. A change to its own
/// keys also bumps the global binding epoch (`crate::env`), so compiled code
/// that validated "the global object has no such own property" for a global
/// write stops relying on it. Set once, when the global object is made.
pub const JIT_FLAG_GLOBAL: u8 = 8;
/// [`Object::jit_flags`] bit: an object some prototype-chain cache recorded
/// (see the prototype epoch, `proto_epoch`). A change to its layout — its shape, key epoch,
/// `[[Prototype]]`, representation or other `jit_flags` — bumps the process-
/// wide prototype epoch, which retires every such cache's "validated at
/// epoch E" stamp. Set when a cache records the object, never cleared;
/// compiled code adds no property to such an object inline (its slow path
/// does the bump), but may still store to its existing data properties.
pub const JIT_FLAG_WATCHED: u8 = 16;
/// The [`JIT_FLAG_EXOTIC`]..[`JIT_FLAG_WATCHED`] bits of an object's flags
/// byte (what [`Object::jit_flags`] reports).
const JIT_FLAGS_MASK: u8 = 0x1f;
/// Flags-byte bit: the object is frozen (`Object.freeze`): no new properties
/// and no writes to existing ones. Always set together with
/// [`OBJ_FLAG_SEALED`] and [`OBJ_FLAG_NON_EXTENSIBLE`].
pub(crate) const OBJ_FLAG_FROZEN: u8 = 0x20;
/// Flags-byte bit: the object is sealed (`Object.seal`): no new properties
/// and no deletions, but existing writable properties may still change.
/// Always set together with [`OBJ_FLAG_NON_EXTENSIBLE`].
pub(crate) const OBJ_FLAG_SEALED: u8 = 0x40;
/// Flags-byte bit: new properties may not be added
/// (`Object.preventExtensions`). Stored inverted so an ordinary object's
/// flags byte is `0`.
pub(crate) const OBJ_FLAG_NON_EXTENSIBLE: u8 = 0x80;

/// The prototype epoch: bumped whenever an object flagged
/// [`JIT_FLAG_WATCHED`] changes layout (see [`Object`]'s layout hooks) and
/// whenever two heap cells swap contents. A prototype-chain cache that
/// validated its whole recorded chain while the epoch was `E` — every object
/// on it being watched — may skip re-walking the chain for as long as the
/// epoch is still `E`. Process-wide, so a change on any thread merely
/// retires every stamp. Never `0`, the "never validated" stamp.
///
/// The running realm is part of the value (see [`SwitchEpoch`]): a chain
/// validated in one realm is never taken as validated in another, yet the
/// validation survives a call into another realm and back
/// (`Realm::restore_intrinsics`).
static PROTO_EPOCH: SwitchEpoch = SwitchEpoch::new();

/// The current [`PROTO_EPOCH`] value.
#[inline]
#[must_use]
pub(crate) fn proto_epoch() -> u64 {
    PROTO_EPOCH.get()
}

/// Retires every prototype-chain stamp (see [`PROTO_EPOCH`]).
#[inline]
pub(crate) fn bump_proto_epoch() {
    PROTO_EPOCH.bump();
}

/// Moves [`PROTO_EPOCH`] to the realm `realm` (`Realm::running_realm`'s
/// numbering), the interpreter `owner` switching to it (see
/// [`SwitchEpoch::switch_to`]).
pub(crate) fn proto_epoch_switch(realm: u32, owner: u64) {
    PROTO_EPOCH.switch_to(realm, owner);
}

/// The address of [`PROTO_EPOCH`]'s value, which compiled code reads with a
/// plain load (an `AtomicU64` has `u64`'s layout).
#[must_use]
#[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
pub(crate) fn proto_epoch_addr() -> usize {
    PROTO_EPOCH.addr()
}

/// An epoch validations are stamped with (and compared to for equality
/// only), whose value names both how many changes happened (its high bits:
/// [`bump`](Self::bump) counts one) and which realm runs (its low
/// [`SwitchEpoch::SLOT_BITS`]: the realm's number plus one).
///
/// A realm switch ([`switch_to`](Self::switch_to)) replaces the realm part
/// only, so the value comes back when the realm runs again with no change
/// in between: a stamp of that value was made in that very realm, of a state
/// no change has touched since. Only one interpreter of the process may
/// switch so (the *owner*, claimed by its first switch; a second claimant
/// disables it for good): another interpreter switching realms too could
/// have stamped the value in a realm of its own. Any other switch, or a realm
/// whose number does not fit, counts as a change. An interpreter that never
/// switches realms stamps only states of its one realm, which only a change
/// retires (its stamps of another realm part merely miss).
pub(crate) struct SwitchEpoch(core::sync::atomic::AtomicU64);

/// The interpreter allowed to switch [`SwitchEpoch`]s between realms: `0`
/// none yet, [`EPOCH_OWNER_NONE`] none ever again, else its token.
static EPOCH_OWNER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// [`EPOCH_OWNER`] once a second interpreter switched realms.
const EPOCH_OWNER_NONE: u64 = u64::MAX;

/// The source of interpreter tokens for [`SwitchEpoch::switch_to`].
static EPOCH_TOKENS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// A fresh token naming an interpreter to [`SwitchEpoch::switch_to`] (never
/// `0` or [`EPOCH_OWNER_NONE`]).
#[must_use]
pub(crate) fn new_epoch_owner() -> u64 {
    EPOCH_TOKENS.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

/// Whether the interpreter `owner` may switch epochs between realms
/// (claiming the right when nobody has it yet).
fn epoch_owner_ok(owner: u64) -> bool {
    use core::sync::atomic::Ordering::{Relaxed, SeqCst};
    if EPOCH_OWNER.load(Relaxed) == owner {
        return true;
    }
    match EPOCH_OWNER.compare_exchange(0, owner, SeqCst, SeqCst) {
        Ok(_) => true,
        Err(cur) if cur == owner => true,
        Err(EPOCH_OWNER_NONE) => false,
        Err(_) => {
            EPOCH_OWNER.store(EPOCH_OWNER_NONE, SeqCst);
            false
        }
    }
}

impl SwitchEpoch {
    /// How many low bits of the value name the running realm.
    pub(crate) const SLOT_BITS: u32 = 20;

    /// The realm part's mask.
    pub(crate) const SLOT_MASK: u64 = (1 << Self::SLOT_BITS) - 1;

    /// No change yet, the main realm running (realm part 1; the value is
    /// never `0`, every user's "never validated" stamp).
    pub(crate) const fn new() -> Self {
        Self(core::sync::atomic::AtomicU64::new(1))
    }

    /// The current value.
    #[inline]
    #[must_use]
    pub(crate) fn get(&self) -> u64 {
        self.0.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The address of the current value (an `AtomicU64` has `u64`'s layout).
    #[must_use]
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn addr(&self) -> usize {
        self.0.as_ptr() as usize
    }

    /// Retires every stamp: a change (the realm part kept).
    #[inline]
    pub(crate) fn bump(&self) {
        self.0
            .fetch_add(1 << Self::SLOT_BITS, core::sync::atomic::Ordering::Relaxed);
    }

    /// Moves to the realm `realm` (`Realm::running_realm`'s numbering) of
    /// the interpreter `owner` (its [`new_epoch_owner`] token): its realm
    /// part when that interpreter is the owner and the number fits, else a
    /// change.
    pub(crate) fn switch_to(&self, realm: u32, owner: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        let slot = u64::from(realm) + 1;
        if slot >= Self::SLOT_MASK || !epoch_owner_ok(owner) {
            self.bump();
            return;
        }
        let mut cur = self.0.load(Relaxed);
        loop {
            let new = (cur & !Self::SLOT_MASK) | slot;
            if new == cur {
                return;
            }
            // (A change another thread makes meanwhile is never undone: the
            // exchange fails and is retried over it.)
            match self.0.compare_exchange_weak(cur, new, Relaxed, Relaxed) {
                Ok(_) => return,
                Err(now) => cur = now,
            }
        }
    }
}

/// A property-bearing object: a hidden-class shape plus its value slots (or a
/// dictionary once it grows past the threshold), with an optional side list of
/// accessor (getter/setter) properties.
///
/// 64 bytes: a header word (mode, flags, slot count, key epoch), the shape,
/// the prototype, the out-of-line part and four inline values. Slot
/// `i < INLINE_SLOTS` is `inline[i]`; the rest live in the out-of-line part
/// (its `near` array, then its rare part's `far` `Vec`). `len` counts the slots
/// (always the shape's length in shaped mode, `0` in dictionary mode);
/// inline entries at or past it are unused (never read or traced).
#[repr(C)] // compiled code reads the fields at probed offsets; `mode` must be first (the niche)
#[derive(Clone)]
pub struct Object {
    /// Shaped or dictionary storage. First, so `Cell` can use its niche.
    mode: Mode,
    /// [`JIT_FLAG_EXOTIC`] and the other generic-JIT bits (tested by the
    /// JIT's inline property paths before touching the object; only ever set,
    /// never cleared, so a stale bit merely sends an access to the always
    /// correct helper), plus the integrity bits ([`OBJ_FLAG_FROZEN`],
    /// [`OBJ_FLAG_SEALED`], [`OBJ_FLAG_NON_EXTENSIBLE`]). `0` for an
    /// ordinary, extensible object.
    flags: u8,
    /// The number of slots (shaped mode).
    len: u16,
    /// Bumped whenever the set of own keys (data or accessor) may have changed,
    /// so a cache of "does this object own `k`" can be revalidated by a compare
    /// (see [`key_epoch`](Object::key_epoch)).
    key_epoch: u32,
    /// The hidden class (shaped mode), or an empty sentinel shape (dictionary
    /// mode, so inline caches keyed on it always miss).
    shape: Rc<Shape>,
    /// The `[[Prototype]]` link (`Object.create`/`getPrototypeOf`) as a raw
    /// handle ([`Handle::to_raw`](crate::heap::Handle::to_raw)), or
    /// [`NO_PROTO`] for none. A property miss walks this chain. Stored raw (one
    /// word) so compiled code can compare it with a cached handle.
    proto: u64,
    /// The out-of-line part (spilled slots, the class tag, and behind it the
    /// dictionary, accessors, attribute marks and the unified key order),
    /// boxed so an ordinary small data object — the overwhelmingly common
    /// case — stays one cell. `None` means all empty.
    extra: Option<Box<ObjectExtra>>,
    /// The first [`INLINE_SLOTS`] slot values.
    inline: [NanBox; INLINE_SLOTS],
}

// A heap cell is an object (no separate tag; see [`Mode`]), and both fit a
// cache line.
const _: () = assert!(core::mem::size_of::<Object>() == 64);

/// The out-of-line part of an [`Object`]: the spilled slot values past the
/// inline room that fit its near array, the class tag, and a pointer to
/// everything rarer ([`Rare`]). Allocated on first use (see
/// `Object::extra_mut`), and recycled through the [`ExtraPool`].
///
/// 80 bytes, so an object of up to `INLINE_SLOTS + SPILL_NEAR` data
/// properties is its cell plus this one small part, and every one of those
/// values is one load from the object (compiled code reads `near` at a fixed
/// offset from the `extra` pointer). How many of `near` are in use is not
/// stored: it is the object's slot count past the inline room (a shaped
/// object's `len`; `0` in dictionary mode). Entries past it are stale (never
/// read or traced).
///
/// Reads of the rare fields go through `Deref` to [`Rare`] (the shared empty
/// one when there is none), and writes through `DerefMut`, which allocates
/// the rare part on first write: the fields of an ordinary data object's
/// part stay one cache line and a half, with `rare` null.
#[repr(C)] // compiled code reads `near` at offset 0 and the other fields at probed offsets
struct ObjectExtra {
    /// Slot values `INLINE_SLOTS..INLINE_SLOTS + SPILL_NEAR` (shaped mode).
    near: [NanBox; SPILL_NEAR],
    /// The class this object was instantiated from (for `instanceof`), if any
    /// ([`NO_CLASS_TAG`] for none: a plain word compiled code can test).
    class_tag: u32,
    /// Everything else; `None` (a null word compiled code tests) while it
    /// would all be empty.
    rare: Option<Box<Rare>>,
}

// 80 bytes where a pointer is 8; on a 32-bit target (the wasm32 browser
// build) `class_tag` and the `rare` pointer share one 8-byte word: 72.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<ObjectExtra>() == 80);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(core::mem::size_of::<ObjectExtra>() == 72);

impl core::ops::Deref for ObjectExtra {
    type Target = Rare;
    #[inline]
    fn deref(&self) -> &Rare {
        self.rare.as_deref().unwrap_or(&EMPTY_RARE.0)
    }
}

impl core::ops::DerefMut for ObjectExtra {
    /// The rare part, allocated on first use.
    #[inline]
    fn deref_mut(&mut self) -> &mut Rare {
        self.rare.get_or_insert_with(Default::default)
    }
}

impl Clone for ObjectExtra {
    fn clone(&self) -> Self {
        Self {
            near: self.near,
            class_tag: self.class_tag,
            rare: self.rare.clone(),
        }
    }
}

/// The rarely-used parts of an [`ObjectExtra`]: everything an object with
/// only data properties (and at most `INLINE_SLOTS + SPILL_NEAR` of them)
/// leaves empty.
#[derive(Clone, Default)]
struct Rare {
    /// Slot values past the near spill (slot `FAR_FROM + i` at `far[i]`).
    far: Vec<NanBox>,
    /// The properties of a dictionary-mode object.
    dict: Option<Box<DictData>>,
    /// Own keys that are **non-writable** (`defineProperty` with
    /// `writable: false`): writes are silently ignored.
    readonly: Vec<alloc::boxed::Box<str>>,
    /// Accessor properties: `(name, getter, setter)`, both held as value
    /// handles (`undefined` when absent). Kept out of the shape's slot layout.
    accessors: Vec<(alloc::boxed::Box<str>, NanBox, NanBox)>,
    /// Own keys that are **non-enumerable** (e.g. class methods): present in the
    /// slots and readable, but hidden from `Object.keys`/spread/`for-in`/JSON.
    hidden: Vec<alloc::boxed::Box<str>>,
    /// Own keys that are **non-configurable** (`defineProperty` with
    /// `configurable: false`): they cannot be deleted.
    non_configurable: Vec<alloc::boxed::Box<str>>,
    /// How many of the first slots (shaped mode) hold **non-enumerable**
    /// keys not listed in `hidden`: a built-in prototype or namespace marks
    /// each method hidden right after adding it, which only moves this count
    /// along (no list entry, no scan). Written out to `hidden` (and reset)
    /// before anything renumbers the slots (a delete, dictionary mode) or
    /// clears one of these marks.
    hidden_prefix: u32,
    /// Unified own-key insertion order across **both** data and accessor
    /// properties. `None` on the fast path: a pure data object, or one whose
    /// order is still **implicit** (see `acc_at`). Once the implicit form
    /// cannot describe it (a delete, an accessor turned into data or data
    /// into an accessor, dictionary mode, more than [`ACC_AT_MAX`]
    /// accessors), this is seeded with the merged order and every subsequent
    /// new key (data or accessor) is appended, so `[[OwnPropertyKeys]]`
    /// reports the true chronological creation order even when a
    /// getter/setter is defined between two data properties (or an accessor
    /// is later redefined as data, keeping its original slot). Boxed, so
    /// `None` is a null word (compiled code's inline adds test it).
    #[allow(clippy::box_collection)] // for the null word
    key_order: Option<Box<Vec<Box<str>>>>,
    /// The **implicit** key order, while `key_order` is `None` and the
    /// object (shaped) has accessors: accessor `i` was defined when the
    /// object had `acc_at[i]` data keys, so it comes right before data key
    /// `acc_at[i]` in the shape's order (or after them all). Valid because
    /// in this state data keys are only ever appended and accessors only
    /// added (an accessor literal: `{ a, get b() {}, c }`); everything else
    /// writes the order out to `key_order` first (`Object::materialize_order`).
    acc_at: [u32; ACC_AT_MAX],
    /// A by-name index over the lists above (see [`AttrIndex`]), built once
    /// one holds more than [`ATTR_INDEX_MIN`] entries and kept in step
    /// with them from then on; `None` while they are short enough to search.
    index: Option<Box<AttrIndex>>,
}

/// Which attribute-mark list of an [`ObjectExtra`] (an index into
/// [`AttrEntry::marks`]).
#[derive(Clone, Copy)]
enum Mark {
    Readonly = 0,
    Hidden = 1,
    NonConfigurable = 2,
}

/// The length of one of an object's attribute-mark or accessor lists past
/// which the object gets an [`AttrIndex`]: below it a linear search is about
/// as fast, and costs no memory (built-in prototypes, with a few dozen
/// hidden methods each, stay unindexed).
const ATTR_INDEX_MIN: usize = 128;

/// The key-order log length past which the object gets an [`AttrIndex`]
/// (the log is only scanned when a key is added).
const ORDER_INDEX_MIN: usize = 256;

/// The most accessors an object's key order is kept implicit for (see
/// `ObjectExtra::acc_at`).
const ACC_AT_MAX: usize = 4;

/// Whether an accessor-bearing object's key order may stay implicit
/// (`ObjectExtra::acc_at`; `KATAAN_ACC_ORDER=0` turns it off, read once per
/// process): an accessor defined among an object literal's data properties
/// then costs no key-order log, and the data adds after it keep their
/// cached transitions.
fn implicit_order_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_ACC_ORDER").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// A single attribute list this short is scanned even when indexed: a few
/// string compares beat a tree walk (a built-in prototype with many hidden
/// methods but one accessor is indexed, and its accessor probed per miss).
const ATTR_SCAN_MAX: usize = 8;

/// Where each key stands in an [`ObjectExtra`]'s attribute lists, so that
/// "is `k` non-writable / non-enumerable / non-configurable", "`k`'s
/// accessor" and "is `k` in the key-order log" are a map lookup rather than
/// a scan: an object with thousands of `defineProperty`'d or accessor
/// properties (a bundled module's export object) made every one of those
/// O(n), and defining, reading or enumerating them O(n^2).
///
/// The lists stay the source of truth (compiled code reads their lengths,
/// and the accessor list by position); this mirrors them.
#[derive(Clone, Default)]
struct AttrIndex {
    map: BTreeMap<Box<str>, AttrEntry>,
}

/// A key's positions in its object's attribute lists (see [`AttrIndex`]).
#[derive(Clone, Copy, Default)]
struct AttrEntry {
    /// One more than the key's position in the readonly / hidden /
    /// non-configurable list ([`Mark`] order); `0` when not marked.
    marks: [u32; 3],
    /// One more than the key's position in the accessor list; `0` for none.
    acc: u32,
    /// Whether the key-order log records the key.
    ordered: bool,
}

impl AttrIndex {
    /// The entry for `key`, created empty if absent.
    fn entry(&mut self, key: &str) -> &mut AttrEntry {
        if self.map.contains_key(key) {
            return self.map.get_mut(key).expect("present");
        }
        self.map.entry(Box::from(key)).or_default()
    }

    /// The entry for `key`, if any.
    fn get(&self, key: &str) -> Option<&AttrEntry> {
        self.map.get(key)
    }
}

impl ObjectExtra {
    /// A fresh part: nothing recorded, no spilled value.
    const EMPTY: Self = Self {
        near: [NanBox::undefined(); SPILL_NEAR],
        class_tag: NO_CLASS_TAG,
        rare: None,
    };

    /// Whether nothing is recorded but up to `spilled` slot values (the
    /// object could drop its box when that is `0`).
    fn is_empty(&self, spilled: usize) -> bool {
        spilled == 0 && self.only_spill()
    }

    /// Whether nothing but spilled slot values is recorded.
    fn only_spill(&self) -> bool {
        self.class_tag == NO_CLASS_TAG && self.rare.as_deref().is_none_or(Rare::only_far)
    }
}

impl Rare {
    /// Whether nothing but far spilled slot values is recorded.
    fn only_far(&self) -> bool {
        self.dict.is_none()
            && self.readonly.is_empty()
            && self.accessors.is_empty()
            && self.hidden.is_empty()
            && self.non_configurable.is_empty()
            && self.hidden_prefix == 0
            && self.key_order.is_none()
            && self.index.is_none()
    }

    /// The mark list `m`.
    fn marks(&self, m: Mark) -> &Vec<Box<str>> {
        match m {
            Mark::Readonly => &self.readonly,
            Mark::Hidden => &self.hidden,
            Mark::NonConfigurable => &self.non_configurable,
        }
    }

    /// The mark list `m`, mutably.
    fn marks_mut(&mut self, m: Mark) -> &mut Vec<Box<str>> {
        match m {
            Mark::Readonly => &mut self.readonly,
            Mark::Hidden => &mut self.hidden,
            Mark::NonConfigurable => &mut self.non_configurable,
        }
    }

    /// Whether `key` carries mark `m`.
    #[inline]
    fn has_mark(&self, m: Mark, key: &str) -> bool {
        let list = self.marks(m);
        match &self.index {
            Some(ix) if list.len() > ATTR_SCAN_MAX => {
                ix.get(key).is_some_and(|e| e.marks[m as usize] != 0)
            }
            _ => list.iter().any(|k| k.as_ref() == key),
        }
    }

    /// Gives `key` (unmarked) mark `m`.
    #[inline]
    fn add_mark(&mut self, m: Mark, key: &str) {
        let list = self.marks_mut(m);
        list.push(Box::from(key));
        let n = list.len() as u32;
        match self.index.as_deref_mut() {
            Some(ix) => ix.entry(key).marks[m as usize] = n,
            None if n as usize > ATTR_INDEX_MIN => self.build_index(),
            None => {}
        }
    }

    /// Removes mark `m` from `key`, if it has it.
    fn remove_mark(&mut self, m: Mark, key: &str) {
        let Some(ix) = self.index.as_deref_mut() else {
            self.marks_mut(m).retain(|k| k.as_ref() != key);
            return;
        };
        let Some(e) = ix.map.get_mut(key) else {
            return;
        };
        let pos = core::mem::take(&mut e.marks[m as usize]);
        if pos == 0 {
            return;
        }
        // Unordered: the last entry fills the gap.
        let list = match m {
            Mark::Readonly => &mut self.readonly,
            Mark::Hidden => &mut self.hidden,
            Mark::NonConfigurable => &mut self.non_configurable,
        };
        let i = pos as usize - 1;
        list.swap_remove(i);
        if let Some(moved) = list.get(i)
            && let Some(e) = ix.map.get_mut(moved.as_ref())
        {
            e.marks[m as usize] = pos;
        }
    }

    /// The position of `key`'s accessor in the accessor list.
    #[inline]
    fn acc_pos(&self, key: &str) -> Option<usize> {
        match &self.index {
            // (The first bytes compared inline before the call that compares
            // the rest: a literal's keys are mostly short, many of a length.)
            _ if self.accessors.len() <= ATTR_SCAN_MAX => {
                self.accessors.iter().position(|(k, _, _)| {
                    k.len() == key.len()
                        && k.as_bytes().first() == key.as_bytes().first()
                        && k.as_ref() == key
                })
            }
            Some(ix) => ix
                .get(key)
                .and_then(|e| (e.acc != 0).then(|| e.acc as usize - 1)),
            None => self
                .accessors
                .iter()
                .position(|(k, _, _)| k.as_ref() == key),
        }
    }

    /// Appends an accessor for `key` (which has none).
    fn add_acc(&mut self, key: &str, getter: NanBox, setter: NanBox) {
        self.accessors.push((Box::from(key), getter, setter));
        let n = self.accessors.len() as u32;
        match self.index.as_deref_mut() {
            Some(ix) => ix.entry(key).acc = n,
            None if n as usize > ATTR_INDEX_MIN => self.build_index(),
            None => {}
        }
    }

    /// Removes `key`'s accessor, keeping the others in order; whether it had
    /// one.
    fn remove_acc(&mut self, key: &str) -> bool {
        let Some(i) = self.acc_pos(key) else {
            return false;
        };
        self.accessors.remove(i);
        if let Some(ix) = self.index.as_deref_mut() {
            // Every later accessor moves down one place (O(n), like the
            // removal itself).
            for e in ix.map.values_mut() {
                if e.acc as usize > i + 1 {
                    e.acc -= 1;
                } else if e.acc as usize == i + 1 {
                    e.acc = 0;
                }
            }
        }
        true
    }

    /// Whether the key-order log records `key` (`false` without a log).
    fn order_has(&self, key: &str) -> bool {
        match (&self.index, &self.key_order) {
            (_, None) => false,
            (Some(ix), Some(_)) => ix.get(key).is_some_and(|e| e.ordered),
            (None, Some(order)) => order.iter().any(|k| k.as_ref() == key),
        }
    }

    /// Appends `key` (unrecorded) to the key-order log, which must exist.
    fn order_push(&mut self, key: &str) {
        let Some(order) = self.key_order.as_mut() else {
            return;
        };
        order.push(Box::from(key));
        let n = order.len();
        match self.index.as_deref_mut() {
            Some(ix) => ix.entry(key).ordered = true,
            None if n > ORDER_INDEX_MIN => self.build_index(),
            None => {}
        }
    }

    /// Drops `key` from the key-order log, if there is one.
    fn order_remove(&mut self, key: &str) {
        let Some(order) = self.key_order.as_mut() else {
            return;
        };
        if let Some(ix) = self.index.as_deref_mut() {
            match ix.map.get_mut(key) {
                Some(e) if e.ordered => e.ordered = false,
                _ => return,
            }
        }
        order.retain(|k| k.as_ref() != key);
    }

    /// Starts the key-order log as `order` (there is none yet).
    fn set_order(&mut self, order: Vec<Box<str>>) {
        if let Some(ix) = self.index.as_deref_mut() {
            for k in &order {
                ix.entry(k).ordered = true;
            }
        }
        let n = order.len();
        self.key_order = Some(Box::new(order));
        if self.index.is_none() && n > ORDER_INDEX_MIN {
            self.build_index();
        }
    }

    /// Builds the [`AttrIndex`] from the lists.
    #[cold]
    #[inline(never)]
    fn build_index(&mut self) {
        // Every (key, one fact about it) pair, sorted by key and merged per
        // key, then bulk-loaded: one sort instead of a tree insert (and its
        // key allocation) per entry of every list.
        let mut all: Vec<(&str, AttrEntry)> = Vec::new();
        for m in [Mark::Readonly, Mark::Hidden, Mark::NonConfigurable] {
            for (i, k) in self.marks(m).iter().enumerate() {
                let mut e = AttrEntry::default();
                e.marks[m as usize] = i as u32 + 1;
                all.push((k, e));
            }
        }
        for (i, (k, _, _)) in self.accessors.iter().enumerate() {
            all.push((
                k,
                AttrEntry {
                    acc: i as u32 + 1,
                    ..AttrEntry::default()
                },
            ));
        }
        for k in self.key_order.iter().flat_map(|o| o.iter()) {
            all.push((
                k,
                AttrEntry {
                    ordered: true,
                    ..AttrEntry::default()
                },
            ));
        }
        all.sort_by(|a, b| a.0.cmp(b.0));
        let mut merged: Vec<(Box<str>, AttrEntry)> = Vec::with_capacity(all.len());
        for (k, e) in all {
            match merged.last_mut() {
                Some((last, m)) if **last == *k => {
                    for i in 0..3 {
                        if e.marks[i] != 0 {
                            m.marks[i] = e.marks[i];
                        }
                    }
                    if e.acc != 0 {
                        m.acc = e.acc;
                    }
                    m.ordered |= e.ordered;
                }
                _ => merged.push((Box::from(k), e)),
            }
        }
        self.index = Some(Box::new(AttrIndex {
            map: merged.into_iter().collect(),
        }));
    }
}

/// The all-empty [`ObjectExtra`] that reads see when an object has none.
static EMPTY_EXTRA: EmptyStatic<ObjectExtra> = EmptyStatic(ObjectExtra::EMPTY);

/// The all-empty [`Rare`] that reads see when a part has none.
static EMPTY_RARE: EmptyStatic<Rare> = EmptyStatic(Rare {
    far: Vec::new(),
    dict: None,
    readonly: Vec::new(),
    accessors: Vec::new(),
    hidden: Vec::new(),
    non_configurable: Vec::new(),
    hidden_prefix: 0,
    key_order: None,
    acc_at: [0; ACC_AT_MAX],
    index: None,
});

impl Default for ObjectExtra {
    fn default() -> Self {
        Self::EMPTY
    }
}

/// An empty dictionary, for reads of a dictionary-mode object's map.
static EMPTY_DICT: EmptyStatic<DictData> = EmptyStatic(DictData {
    order: Vec::new(),
    map: BTreeMap::new(),
});

/// [`Object::release`] of an object with an `extra` part or holding its
/// shape's last reference — off the sweep's common path.
#[inline(never)]
fn release_rest(shape: Rc<Shape>, extra: Option<Box<ObjectExtra>>, pool: &mut ExtraPool) {
    drop(shape);
    if let Some(x) = extra {
        pool.give(x);
    }
}

/// Drops an object's `extra` part — off the sweep's common path.
#[cold]
#[inline(never)]
fn drop_extra(extra: Box<ObjectExtra>) {
    drop(extra);
}

/// Drops a part's rare part — off the sweep's common path.
#[cold]
#[inline(never)]
fn drop_rare(rare: Box<Rare>) {
    drop(rare);
}

/// Emptied `extra` parts of swept objects, kept for reuse so that an object
/// growing past its inline slots does not pay an allocation (nor its death a
/// free). Every part here reads as `ObjectExtra::default()` does: nothing
/// recorded, no spilled value (the near spill's stale words are past any
/// object's count, so never read or traced), no rare part. Compiled
/// code's inline property add pops one for an object's first spilled slot
/// (see `ExtraPool::jit_offsets`); the collector's sweep refills it.
#[derive(Default)]
pub struct ExtraPool {
    // Boxed: compiled code moves a part's pointer straight into an object's
    // `extra` field (an `Option<Box<ObjectExtra>>`).
    #[allow(clippy::vec_box)]
    boxes: Vec<Box<ObjectExtra>>,
    /// Emptied rare parts of swept objects that held nothing but far
    /// spilled values, each keeping its far `Vec`'s capacity (at least
    /// one value): compiled code's inline adds past the near spill pop
    /// one for an object's first far slot (see
    /// [`ExtraPool::jit_rare_offsets`]), so an object of more than
    /// `INLINE_SLOTS + SPILL_NEAR` properties pays no allocation for its
    /// far values once the sweeps have refilled this. Every part here
    /// reads as `Rare::default()` does but for that capacity.
    #[allow(clippy::vec_box)]
    rares: Vec<Box<Rare>>,
    /// The words of out-of-line storage (array elements, string bytes / 8)
    /// the sweeps freed since [`take_swept_words`](Self::take_swept_words)
    /// last read it: how much memory a nursery's garbage held, which bounds
    /// the nursery's growth (`Realm::adapt_nursery`). The cells themselves
    /// are not counted (their slots are reused, not freed).
    swept_words: usize,
}

impl core::fmt::Debug for ExtraPool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExtraPool")
            .field("len", &self.boxes.len())
            .field("rares", &self.rares.len())
            .finish()
    }
}

impl ExtraPool {
    /// The most parts kept.
    pub const CAP: usize = 16_384;

    /// The number of parts kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.boxes.len()
    }

    /// Whether no part is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.boxes.is_empty()
    }

    /// Keeps a dying object's `extra` part when it can be reset to a fresh
    /// one in place (and there is room); drops it otherwise. (Inline into
    /// `release_rest`, itself off the sweep's common path: the usual part,
    /// with no rare part, is a reset and a push.)
    #[inline(always)]
    fn give(&mut self, mut x: Box<ObjectExtra>) {
        if x.rare.is_none() && self.boxes.len() < Self::CAP {
            self.note_swept(core::mem::size_of::<ObjectExtra>() / 8);
            x.class_tag = NO_CLASS_TAG;
            self.boxes.push(x);
        } else {
            self.give_slow(x);
        }
    }

    /// [`give`](Self::give) of a part with a rare part, or with the pool full.
    #[inline(never)]
    fn give_slow(&mut self, mut x: Box<ObjectExtra>) {
        // (The part itself and what its rare part holds.)
        let mut words = core::mem::size_of::<ObjectExtra>() / 8;
        if let Some(mut r) = x.rare.take() {
            words += core::mem::size_of::<Rare>() / 8
                + r.far.capacity()
                + r.dict.as_ref().map_or(0, |d| d.map.len() * 4);
            // A part holding only far values (the common rare part) is
            // kept, emptied, with its far capacity.
            let cap = r.far.capacity();
            if r.only_far()
                && (1..=Self::RARE_FAR_MAX).contains(&cap)
                && self.rares.len() < Self::RARE_CAP
            {
                r.far.clear();
                r.acc_at = [0; ACC_AT_MAX];
                self.rares.push(r);
            } else {
                drop_rare(r);
            }
        }
        self.note_swept(words);
        if self.boxes.len() < Self::CAP {
            x.class_tag = NO_CLASS_TAG;
            self.boxes.push(x);
        } else {
            drop_extra(x);
        }
    }

    /// Byte offsets, within an `ExtraPool`, of its `Vec`'s data pointer and
    /// length, for compiled code's inline pop: `(ptr, len)`. `vec_ptr_off`
    /// and `vec_len_off` are a `Vec`'s probed word offsets
    /// ([`ObjectLayout`]), the same whatever its element type.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_offsets(vec_ptr_off: usize, vec_len_off: usize) -> (usize, usize) {
        let f = core::mem::offset_of!(ExtraPool, boxes);
        (f + vec_ptr_off, f + vec_len_off)
    }

    /// Byte offsets, within an `ExtraPool`, of its rare-part `Vec`'s data
    /// pointer and length (see [`ExtraPool::jit_offsets`]), for compiled
    /// code's inline pop of a rare part for an object's first far value.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_rare_offsets(vec_ptr_off: usize, vec_len_off: usize) -> (usize, usize) {
        let f = core::mem::offset_of!(ExtraPool, rares);
        (f + vec_ptr_off, f + vec_len_off)
    }

    /// The most rare parts kept.
    pub const RARE_CAP: usize = 16_384;

    /// The largest far capacity (in values) of a rare part kept.
    pub const RARE_FAR_MAX: usize = 256;

    /// The number of rare parts kept.
    #[must_use]
    pub fn rare_len(&self) -> usize {
        self.rares.len()
    }

    /// Refills an empty pool with [`TOP_UP`](Self::TOP_UP) fresh parts, so
    /// that compiled code's inline allocations of objects with spilled slots
    /// (which take a part from the pool, and leave for the slow path when
    /// it is empty) find one before the first collection has refilled it.
    /// Called from those slow paths.
    #[inline]
    pub(crate) fn top_up(&mut self) {
        if self.boxes.is_empty() {
            self.top_up_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn top_up_slow(&mut self) {
        self.boxes
            .extend((0..Self::TOP_UP).map(|_| Box::<ObjectExtra>::default()));
    }

    /// How many parts [`top_up`](Self::top_up) adds.
    pub const TOP_UP: usize = 256;

    /// Counts `words` of out-of-line storage a sweep freed (see
    /// [`ExtraPool::swept_words`]).
    #[inline(always)]
    pub(crate) fn note_swept(&mut self, words: usize) {
        self.swept_words = self.swept_words.wrapping_add(words);
    }

    /// The words counted by [`note_swept`](Self::note_swept) since the last
    /// call, resetting the count.
    pub(crate) fn take_swept_words(&mut self) -> usize {
        core::mem::take(&mut self.swept_words)
    }

    /// The pool's `Vec` data pointer and length, for the layout test.
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn raw_parts(&self) -> (usize, usize) {
        (self.boxes.as_ptr() as usize, self.boxes.len())
    }

    /// The rare-part pool's `Vec` data pointer and length, for the layout
    /// test.
    #[cfg(all(test, feature = "jit", jit_native))]
    pub(crate) fn rare_raw_parts(&self) -> (usize, usize) {
        (self.rares.as_ptr() as usize, self.rares.len())
    }
}

impl Object {
    /// Drops the object, the way the collector's sweep does it: the common
    /// case (no `extra` part) is one shape-count decrement, inline; an
    /// `extra` part goes back to `pool` when it can.
    #[inline(always)]
    pub(crate) fn release(self, pool: &mut ExtraPool) {
        let Self { shape, extra, .. } = self;
        // No `extra` part, and not the shape's last reference (by far the
        // common case): the decrement cannot reach zero, so it compiles to
        // no call at all, and the sweep loop keeps its state in registers.
        if extra.is_none() && Rc::strong_count(&shape) > 1 {
            drop(shape);
        } else {
            release_rest(shape, extra, pool);
        }
    }

    /// Creates an empty object whose layout starts at `root` (the shared root
    /// shape of the owning realm/heap, so identically-structured objects share
    /// shapes).
    #[must_use]
    pub fn new(root: Rc<Shape>) -> Self {
        Self {
            mode: Mode::Shaped,
            flags: 0,
            len: 0,
            key_epoch: 0,
            shape: root,
            proto: NO_PROTO,
            extra: None,
            inline: [NanBox::undefined(); INLINE_SLOTS],
        }
    }

    /// The object that adding each key of `shape` in turn, as a plain data
    /// property, to `Object::new(root)` leaves (`values` in slot order) — for
    /// a caller that builds many objects with the same keys in one step. The
    /// values past the inline room go to a spill sized for exactly them.
    /// `None` unless `shape` holds exactly `values.len()` keys.
    #[must_use]
    #[inline(always)]
    pub fn with_data(shape: Rc<Shape>, values: &[NanBox]) -> Option<Self> {
        if values.len() > MAX_SHAPED_LEN || shape.len() as usize != values.len() {
            return None;
        }
        // The layout's record of which slots may hold a non-Number: only
        // the slots it still has as Number-only need a look.
        let mut pending = shape.number_only_slots();
        while pending != 0 {
            let i = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            if values.get(i).is_some_and(|v| !v.is_number()) {
                shape.note_non_number(i as u32);
            }
        }
        Some(Self {
            mode: Mode::Shaped,
            flags: 0,
            len: values.len() as u16,
            key_epoch: values.len() as u32,
            shape,
            proto: NO_PROTO,
            extra: values.get(INLINE_SLOTS..).and_then(Self::spill_part),
            // Word by word: a variable-length slice copy into the (moved)
            // temporary would cost a store-forwarding stall per word.
            inline: core::array::from_fn(|i| values.get(i).copied().unwrap_or(NanBox::undefined())),
        })
    }

    /// [`with_data`](Self::with_data) with the first `hidden` slots marked
    /// non-enumerable — what marking each of those keys hidden right after
    /// adding it leaves (the hidden prefix; no mark lists).
    #[must_use]
    pub fn with_data_hidden_prefix(
        shape: Rc<Shape>,
        values: &[NanBox],
        hidden: u32,
    ) -> Option<Self> {
        if hidden as usize > values.len() {
            return None;
        }
        let mut o = Self::with_data(shape, values)?;
        if hidden != 0 {
            o.extra_mut().hidden_prefix = hidden;
        }
        Some(o)
    }

    /// A built-in function's own-property object: `length` then `name`, both
    /// `{ writable: false, enumerable: false, configurable: true }`, the
    /// attributes held by `shape` (a [`Shape::builtin_fn_layout`]) rather
    /// than by attribute-mark lists, so making one allocates nothing past the
    /// cell. The first change that the layout alone cannot describe (a new
    /// key, a delete, a cleared mark, an accessor, dictionary mode) first
    /// writes the marks out and moves to the ordinary layout (see
    /// `materialize_implied_attrs`); until then every attribute query answers
    /// as though the marks were listed.
    #[must_use]
    pub fn builtin_fn_props(shape: Rc<Shape>, length: NanBox, name: NanBox) -> Self {
        debug_assert!(shape.has_implied_fn_attrs());
        let mut o = Self::with_data(shape, &[length, name]).expect("a {length, name} layout");
        // What `set_readonly` leaves: compiled code's in-place store goes to
        // the helper, which checks the key.
        o.flags |= JIT_FLAG_READONLY;
        o
    }

    /// An object on a [`Shape::implied_ctor_layout`] holding `values` (one
    /// per key, in slot order): every key non-enumerable, and `prototype`
    /// (when a key) non-configurable, the attributes held by the layout
    /// rather than by attribute-mark lists, so making one allocates nothing
    /// past the cell — what adding each key then marking it hidden (and
    /// `prototype` non-configurable) leaves. As with
    /// [`builtin_fn_props`](Self::builtin_fn_props), the first change the
    /// layout cannot describe writes the marks out first.
    /// `proto` is the object's `[[Prototype]]`. `None` when the layout does
    /// not have exactly `N` keys.
    #[must_use]
    #[inline]
    pub fn with_implied_ctor_attrs<const N: usize>(
        shape: Rc<Shape>,
        values: [NanBox; N],
        proto: Option<crate::heap::Handle>,
    ) -> Option<Self> {
        const { assert!(N <= INLINE_SLOTS) };
        debug_assert!(shape.has_implied_ctor_attrs());
        if shape.len() as usize != N {
            return None;
        }
        // As `with_data` records them (nothing to do once the layout knows).
        let mut pending = shape.number_only_slots();
        while pending != 0 {
            let i = pending.trailing_zeros() as usize;
            pending &= pending - 1;
            if values.get(i).is_some_and(|v| !v.is_number()) {
                shape.note_non_number(i as u32);
            }
        }
        Some(Self {
            mode: Mode::Shaped,
            flags: 0,
            len: N as u16,
            key_epoch: N as u32,
            shape,
            proto: proto.map_or(NO_PROTO, crate::heap::Handle::to_raw),
            extra: None,
            inline: core::array::from_fn(|i| values.get(i).copied().unwrap_or(NanBox::undefined())),
        })
    }

    /// Whether the object's layout implies attribute marks (see
    /// [`builtin_fn_props`](Self::builtin_fn_props) and
    /// [`with_implied_ctor_attrs`](Self::with_implied_ctor_attrs)).
    #[inline]
    fn implied_attrs(&self) -> bool {
        !self.is_dict() && self.shape.has_implied_attrs()
    }

    /// Whether `key` is non-writable by layout alone.
    #[inline]
    fn implied_readonly(&self, key: &str) -> bool {
        !self.is_dict() && self.shape.has_implied_fn_attrs() && (key == "length" || key == "name")
    }

    /// Whether `key` is non-enumerable by layout alone.
    #[inline]
    fn implied_hidden(&self, key: &str) -> bool {
        self.implied_attrs()
            && if self.shape.has_implied_fn_attrs() {
                key == "length" || key == "name"
            } else {
                self.shape.lookup(key).is_some()
            }
    }

    /// Whether `key` is non-configurable by layout alone.
    #[inline]
    fn implied_non_configurable(&self, key: &str) -> bool {
        key == "prototype"
            && !self.is_dict()
            && self.shape.has_implied_ctor_attrs()
            && self.shape.lookup(key).is_some()
    }

    /// Whether `key` carries any attribute mark by layout alone.
    #[inline]
    fn implied_mark(&self, key: &str) -> bool {
        self.implied_hidden(key) || self.implied_non_configurable(key)
    }

    /// Writes the marks a [`builtin_fn_props`](Self::builtin_fn_props)
    /// layout implies into the attribute lists and moves the object to the
    /// ordinary layout with the same slots, before a change the layout cannot
    /// describe. A no-op for any other object.
    #[inline]
    fn materialize_implied_attrs(&mut self) {
        if self.implied_attrs() {
            self.write_out_implied_attrs();
        }
    }

    #[cold]
    #[inline(never)]
    fn write_out_implied_attrs(&mut self) {
        let ctor = self.shape.has_implied_ctor_attrs();
        let len = self.shape.len();
        let has_proto = ctor && self.shape.lookup("prototype").is_some();
        let x = self.extra_mut();
        debug_assert_eq!(x.hidden_prefix, 0);
        if ctor {
            // Every key is hidden: the whole layout is the hidden prefix.
            x.hidden_prefix = len;
            if has_proto && !x.has_mark(Mark::NonConfigurable, "prototype") {
                x.add_mark(Mark::NonConfigurable, "prototype");
            }
        } else {
            for k in ["length", "name"] {
                x.add_mark(Mark::Readonly, k);
            }
            // Slots 0 and 1: the two keys are the start of a hidden prefix,
            // which a constructor's `prototype` and static methods extend.
            x.hidden_prefix = 2;
        }
        self.layout_changed();
        self.shape = self.shape.unmarked_twin();
        // Another layout than one this object grew into: it learns the
        // object's values.
        self.note_all_slots();
    }

    /// Records on the object's layout which of its slots hold a value that
    /// is not a Number (`Shape::note_non_number`) — for a layout the object
    /// takes other than by adding a key.
    fn note_all_slots(&self) {
        if self.is_dict() {
            return;
        }
        let mut non_numbers = 0u64;
        for (i, v) in self.slots_iter().take(64).enumerate() {
            non_numbers |= u64::from(!v.is_number()) << i;
        }
        self.shape.note_non_numbers(non_numbers);
    }

    /// Records a write of `v` into slot `slot` on the object's layout
    /// (`Shape::note_non_number`): every slot write goes through here.
    #[inline]
    fn note_slot(&self, slot: u32, v: NanBox) {
        if !v.is_number() {
            self.shape.note_non_number(slot);
        }
    }

    /// The out-of-line part holding just `rest` as the spilled slot values
    /// (none for no values).
    #[inline(never)]
    fn spill_part(rest: &[NanBox]) -> Option<Box<ObjectExtra>> {
        if rest.is_empty() {
            return None;
        }
        let mut x = Box::<ObjectExtra>::default();
        for (d, &v) in x.near.iter_mut().zip(rest) {
            *d = v;
        }
        if let Some(far) = rest.get(SPILL_NEAR..) {
            x.far = far.to_vec();
        }
        Some(x)
    }

    /// [`is_plain_shaped`](Self::is_plain_shaped), with a key set that has
    /// changed once per key: what adding each key of its shape in turn to an
    /// empty object leaves, so [`with_data`](Self::with_data) of its shape
    /// and slot values makes the same object.
    #[must_use]
    pub fn is_plain_fresh_data(&self) -> bool {
        self.is_plain_shaped() && self.key_epoch == u32::from(self.len)
    }

    /// Whether this is an ordinary shaped object holding only plain data
    /// properties (the shape alone describes its keys and slots; its `extra`
    /// part, if any, holds only spilled slot values).
    #[must_use]
    pub fn is_plain_shaped(&self) -> bool {
        !self.is_dict()
            && self.extra.as_deref().is_none_or(ObjectExtra::only_spill)
            && self.flags == 0
            && !self.shape.has_implied_attrs()
            && self.shape.len() as usize == self.len as usize
    }

    /// Whether this is an ordinary extensible dictionary-mode object holding
    /// only plain writable, enumerable data properties (the dictionary
    /// alone describes it).
    #[must_use]
    pub fn is_plain_dict(&self) -> bool {
        self.is_dict()
            && self.flags == 0
            && self.extra.as_deref().is_some_and(|x| {
                x.readonly.is_empty()
                    && x.accessors.is_empty()
                    && x.hidden.is_empty()
                    && x.hidden_prefix == 0
                    && x.key_order.is_none()
            })
    }

    /// A counter that changes whenever this object's set of own keys (data or
    /// accessor), or which of them are enumerable, may have changed: equal
    /// values at two moments mean the same own keys. (A `u32` that would need 2³² key changes between two reads to
    /// alias.)
    #[must_use]
    pub fn key_epoch(&self) -> u32 {
        self.key_epoch
    }

    /// Bumps [`key_epoch`](Self::key_epoch) — and, for a global object
    /// ([`JIT_FLAG_GLOBAL`]), the global binding epoch, since whether it owns a
    /// like-named property decides how a global write behaves.
    #[inline]
    fn bump_key_epoch(&mut self) {
        self.key_epoch = self.key_epoch.wrapping_add(1);
        if self.flags & (JIT_FLAG_GLOBAL | JIT_FLAG_WATCHED) != 0 {
            if self.flags & JIT_FLAG_GLOBAL != 0 {
                crate::env::bump_global_binding_epoch();
            }
            self.layout_changed();
        }
    }

    /// The layout hook: called on every change to what a prototype-chain
    /// cache validates of an object — its shape (every shape change also
    /// bumps the key epoch), key epoch, `[[Prototype]]`, representation
    /// (shaped or dictionary) and `jit_flags` — and bumps the prototype epoch
    /// when the object is [`JIT_FLAG_WATCHED`].
    #[inline]
    fn layout_changed(&self) {
        if self.flags & JIT_FLAG_WATCHED != 0 {
            bump_proto_epoch();
        }
    }

    /// Flags the object [`JIT_FLAG_WATCHED`] (a prototype-chain cache is
    /// recording it). Not itself a layout change.
    pub(crate) fn watch(&mut self) {
        self.flags |= JIT_FLAG_WATCHED;
    }

    /// Whether the object is in dictionary mode.
    #[inline]
    pub(crate) fn is_dict(&self) -> bool {
        self.mode == Mode::Dict
    }

    /// The dictionary (dictionary mode; else an empty one).
    #[inline]
    fn dict(&self) -> &DictData {
        self.ex().dict.as_deref().unwrap_or(&EMPTY_DICT.0)
    }

    /// The dictionary, mutably (dictionary mode only).
    #[inline]
    fn dict_mut(&mut self) -> &mut DictData {
        debug_assert!(self.is_dict());
        self.extra_mut().dict.get_or_insert_with(Default::default)
    }

    /// How many slot values are spilled past the inline room.
    #[inline]
    fn spilled(&self) -> usize {
        (self.len as usize).saturating_sub(INLINE_SLOTS)
    }

    /// The address of spilled slot `i` (`INLINE_SLOTS <= i < len`), which
    /// the out-of-line part holds.
    #[inline]
    fn spill_ref(&self, i: usize) -> Option<&NanBox> {
        let x = self.extra.as_deref()?;
        if i < FAR_FROM {
            x.near.get(i - INLINE_SLOTS)
        } else {
            x.rare.as_deref()?.far.get(i - FAR_FROM)
        }
    }

    /// Slot `i`, if in range (shaped mode; a dictionary has no slots).
    #[inline]
    fn slot_get(&self, i: u32) -> Option<NanBox> {
        if i >= u32::from(self.len) {
            return None;
        }
        let i = i as usize;
        if i < INLINE_SLOTS {
            Some(self.inline[i])
        } else {
            self.spill_ref(i).copied()
        }
    }

    /// Slot `i`, mutably, if in range.
    #[inline]
    fn slot_get_mut(&mut self, i: u32) -> Option<&mut NanBox> {
        if i >= u32::from(self.len) {
            return None;
        }
        let i = i as usize;
        if i < INLINE_SLOTS {
            Some(&mut self.inline[i])
        } else {
            let x = self.extra.as_deref_mut()?;
            if i < FAR_FROM {
                x.near.get_mut(i - INLINE_SLOTS)
            } else {
                x.rare.as_deref_mut()?.far.get_mut(i - FAR_FROM)
            }
        }
    }

    /// Slot `i`, which must be in range.
    #[inline]
    fn slot_at(&self, i: u32) -> NanBox {
        self.slot_get(i).expect("slot index in range")
    }

    /// Appends `v` as the next slot (shaped mode; `len < MAX_SHAPED_LEN`).
    #[inline(always)]
    fn slot_push(&mut self, v: NanBox) {
        let i = self.len as usize;
        debug_assert!(i < MAX_SHAPED_LEN);
        if i < INLINE_SLOTS {
            self.inline[i] = v;
        } else {
            self.spill_push(v);
        }
        self.len += 1;
        self.note_slot(i as u32, v);
    }

    /// [`slot_push`](Self::slot_push) past the inline room.
    #[inline(never)]
    fn spill_push(&mut self, v: NanBox) {
        let i = self.len as usize;
        let x = self.extra_mut();
        if i < FAR_FROM {
            x.near[i - INLINE_SLOTS] = v;
        } else {
            x.far.push(v);
        }
    }

    /// The slot values, in slot order.
    #[inline]
    fn slots_iter(&self) -> impl Iterator<Item = &NanBox> {
        let spilled = self.spilled();
        let x = self.ex();
        let far: &[NanBox] = if spilled > SPILL_NEAR { &x.far } else { &[] };
        self.inline[..(self.len as usize).min(INLINE_SLOTS)]
            .iter()
            .chain(x.near[..spilled.min(SPILL_NEAR)].iter())
            .chain(far.iter())
    }

    /// Drops the far spilled values (the slot count is being reset).
    fn clear_far(&mut self) {
        if let Some(r) = self.rare_mut() {
            r.far.clear();
        }
    }

    /// Replaces the slots with `values`, in order.
    fn set_slots(&mut self, values: Vec<NanBox>) {
        self.len = 0;
        self.clear_far();
        for v in values {
            self.slot_push(v);
        }
    }

    /// Drops the out-of-line part once it records nothing, so the object
    /// qualifies for compiled code's inline adds again; drops an empty rare
    /// part likewise.
    fn tidy_extra(&mut self) {
        let spilled = self.spilled();
        if let Some(x) = self.extra.as_deref_mut() {
            if x.rare
                .as_deref()
                .is_some_and(|r| r.only_far() && r.far.is_empty())
            {
                x.rare = None;
            }
            if x.is_empty(spilled) {
                self.extra = None;
            }
        }
    }

    /// Adds `key` (absent) with `value`: a shape transition and a new slot, or
    /// a dictionary entry. A shaped object already at [`MAX_SHAPED_LEN`]
    /// becomes a dictionary first.
    fn add_new(&mut self, key: &str, value: NanBox) {
        self.materialize_implied_attrs();
        if !self.is_dict() && self.len as usize >= MAX_SHAPED_LEN {
            self.convert_to_dict();
        }
        if self.is_dict() {
            let d = self.dict_mut();
            let key: DictKey = DictKey::from(key);
            d.map.insert(
                DictKey::clone(&key),
                DictSlot {
                    value,
                    pos: d.order.len(),
                },
            );
            d.order.push(Some(key));
        } else {
            self.shape = self.shape.add(key);
            self.slot_push(value);
        }
    }

    /// The out-of-line part, or the shared empty one.
    fn ex(&self) -> &ObjectExtra {
        self.extra.as_deref().unwrap_or(&EMPTY_EXTRA.0)
    }

    /// The out-of-line part's rare part, if there is one (never allocating
    /// it, unlike a write through `ObjectExtra`'s `DerefMut`).
    #[inline]
    fn rare_mut(&mut self) -> Option<&mut Rare> {
        self.extra.as_deref_mut()?.rare.as_deref_mut()
    }

    /// The out-of-line part, allocated on first use.
    #[inline]
    fn extra_mut(&mut self) -> &mut ObjectExtra {
        self.extra.get_or_insert_with(Default::default)
    }

    /// Appends `key` to the unified insertion-order log iff the object is tracking
    /// order (it has held an accessor) and the key is not already recorded. A no-op
    /// on the fast path (`key_order` is `None`). Called after a *new* own key — data
    /// or accessor — is materialized.
    fn track_key(&mut self, key: &str) {
        self.bump_key_epoch();
        if let Some(x) = self.rare_mut()
            && x.key_order.is_some()
            && !x.order_has(key)
        {
            x.order_push(key);
        }
    }

    /// Begins tracking unified own-key insertion order if not already doing so,
    /// seeding the log with the current data keys in their present order. Idempotent
    /// and a no-op once tracking has started. Callers invoke this *before* a
    /// structural change that would otherwise lose a key's chronological position —
    /// e.g. converting an existing data property into an accessor, where the data
    /// slot is deleted (dropping it from the shape) before the accessor is
    /// materialized: seeding first records the key at its real slot so the accessor
    /// re-slots into that same position rather than being appended at the end.
    pub fn ensure_key_order(&mut self) {
        if self.ex().key_order.is_none() {
            // (The implicit order, when there are accessors: the data keys
            // with them interleaved.)
            let order = self.implicit_keys().into_iter().map(Box::from).collect();
            self.extra_mut().set_order(order);
        }
    }

    /// Writes an implicit key order (see `ObjectExtra::acc_at`) out to the
    /// key-order log, before a change that form cannot describe. A no-op
    /// for any other object.
    #[inline]
    fn materialize_order(&mut self) {
        if self
            .extra
            .as_deref()
            .is_some_and(|x| x.key_order.is_none() && !x.accessors.is_empty())
        {
            self.ensure_key_order();
        }
    }

    /// The own keys in the order the object holds them while it keeps no
    /// key-order log: its data keys, each accessor right before the data key
    /// it was defined ahead of (`ObjectExtra::acc_at`).
    fn implicit_keys(&self) -> Vec<&str> {
        let x = self.ex();
        let data = self.keys();
        if x.accessors.is_empty() {
            return data;
        }
        debug_assert!(x.accessors.len() <= ACC_AT_MAX && !self.is_dict());
        let mut out = Vec::with_capacity(data.len() + x.accessors.len());
        let mut acc = x.accessors.iter().zip(x.acc_at).peekable();
        for (j, k) in data.into_iter().enumerate() {
            while let Some(((name, _, _), _)) = acc.next_if(|&(_, at)| at as usize <= j) {
                out.push(name.as_ref());
            }
            out.push(k);
        }
        out.extend(acc.map(|((name, _, _), _)| name.as_ref()));
        out
    }

    /// The unified own-key order (data + accessor) reconstructed from the
    /// insertion log, filtered to keys still present, then self-healed by appending
    /// any present key the log missed (data keys before accessor keys). Only called
    /// when `key_order` is `Some`.
    fn merged_key_order(&self) -> Vec<&str> {
        let x = self.ex();
        let order = x
            .key_order
            .as_deref()
            .expect("merged_key_order needs a log");
        let present = |k: &str| self.contains(k) || x.acc_pos(k).is_some();
        let data = self.keys();
        let mut result: Vec<&str> = Vec::with_capacity(data.len() + x.accessors.len());
        // The log holds each key once (`track_key` checks).
        result.extend(order.iter().map(AsRef::as_ref).filter(|k| present(k)));
        // Self-heal: any live key the log never recorded (a data key added through a
        // path that predates tracking) still enumerates — appended in the legacy
        // data-then-accessor order.
        let accessors = x.accessors.iter().map(|(k, _, _)| k.as_ref());
        for k in data
            .iter()
            .copied()
            .chain(accessors.filter(|k| !self.contains(k)))
        {
            if !x.order_has(k) && !result.contains(&k) {
                result.push(k);
            }
        }
        result
    }

    /// The own-key base sequence for `[[OwnPropertyKeys]]`-style enumeration: the
    /// unified insertion order when tracking, else the legacy data-then-accessor
    /// concatenation (correct when data and accessors never interleave).
    fn enum_base(&self) -> Vec<&str> {
        if self.ex().key_order.is_some() {
            self.merged_key_order()
        } else {
            self.implicit_keys()
        }
    }

    /// The `[[Prototype]]` handle, if any.
    #[must_use]
    pub fn proto(&self) -> Option<crate::heap::Handle> {
        (self.proto != NO_PROTO).then(|| crate::heap::Handle::from_raw(self.proto))
    }

    /// Sets the `[[Prototype]]` link (`None` clears it to a null prototype).
    pub fn set_proto(&mut self, proto: Option<crate::heap::Handle>) {
        self.proto = proto.map_or(NO_PROTO, crate::heap::Handle::to_raw);
        self.layout_changed();
    }

    /// The generic-JIT flags ([`JIT_FLAG_EXOTIC`], [`JIT_FLAG_NO_INLINE_SET`]).
    #[must_use]
    pub fn jit_flags(&self) -> u8 {
        self.flags & JIT_FLAGS_MASK
    }

    /// Whether a new data property may be added to this object by adopting a
    /// cached child shape (the generic JIT's add cache): extensible, neither
    /// frozen nor sealed, without accessors and not tracking a unified key
    /// order (so the add is the shape transition alone).
    #[must_use]
    pub fn jit_add_ok(&self) -> bool {
        self.flags & (OBJ_FLAG_FROZEN | OBJ_FLAG_SEALED | OBJ_FLAG_NON_EXTENSIBLE) == 0
            && self
                .extra
                .as_deref()
                .is_none_or(|x| x.accessors.is_empty() && x.key_order.is_none())
    }

    /// Adds a data property by adopting `to`, a child of the object's current
    /// shape (its new key in the next slot), holding `value` — the add half of
    /// [`init_data_cached`](Self::init_data_cached). `false`, having changed
    /// nothing, when the object is not shaped or `to` is not such a child.
    pub fn jit_adopt_child(&mut self, to: Rc<Shape>, value: NanBox) -> bool {
        if self.is_dict()
            || !to.parent().is_some_and(|p| Rc::ptr_eq(p, &self.shape))
            || u32::from(self.len) != self.shape.len()
            || self.len as usize >= MAX_SHAPED_LEN
        {
            return false;
        }
        self.shape = to;
        self.slot_push(value);
        self.bump_key_epoch();
        true
    }

    /// Makes this empty ordinary object (shaped, no own keys, no out-of-line
    /// part, flags `0`: extensible and unwatched) hold `values` as the plain
    /// data properties of `shape`, one per key in slot order, keeping its
    /// `[[Prototype]]` — what adding each of `shape`'s keys in turn leaves
    /// (the key epoch moves once per key). `false`, having changed nothing,
    /// when the object is not such an empty one or `shape` does not fit
    /// `values`.
    pub fn adopt_data(&mut self, shape: Rc<Shape>, values: &[NanBox]) -> bool {
        if self.is_dict()
            || self.len != 0
            || self.flags != 0
            || self.extra.is_some()
            || !self.shape.is_empty()
            || self.shape.has_implied_attrs()
        {
            return false;
        }
        let Some(mut o) = Self::with_data(shape, values) else {
            return false;
        };
        o.proto = self.proto;
        o.key_epoch = self.key_epoch.wrapping_add(values.len() as u32);
        *self = o;
        true
    }

    /// This object's own properties as a [`PlainCopy`], when every one is an
    /// enumerable data property under a copyable key (a property name or a
    /// Symbol, no other engine-internal key) and the object is ordinary (not
    /// host-exotic): exactly what `CopyDataProperties(target, self,
    /// excluded)` would read, in the same order, with no code run. The keys
    /// in `excluded` (internal key form) are left out. `None` for any other
    /// object.
    #[must_use]
    pub(crate) fn plain_copy(&self, excluded: &[alloc::string::String]) -> Option<PlainCopy> {
        if self.flags & JIT_FLAG_EXOTIC != 0 {
            return None;
        }
        let copyable = |k: &str| {
            k.as_bytes().first() != Some(&0) || k.starts_with(crate::shape::SYMBOL_KEY_PREFIX)
        };
        if self.is_dict() {
            let x = self.ex();
            if !x.accessors.is_empty()
                || !x.hidden.is_empty()
                || x.hidden_prefix != 0
                || x.key_order.is_some()
            {
                return None;
            }
            let src = self.dict();
            // Internal keys start with `\0`, which sorts first.
            if !src
                .map
                .keys()
                .take_while(|k| k.as_bytes().first() == Some(&0))
                .all(|k| copyable(k))
            {
                return None;
            }
            let mut dict = DictData {
                order: src.order.clone(),
                map: src.map.clone(),
            };
            for k in excluded {
                if let Some(d) = dict.map.remove(k.as_str()) {
                    dict.order[d.pos] = None;
                }
            }
            if dict.order.len() != dict.map.len() {
                // Leave the tombstones behind (renumbering, no key lookups).
                let mut renumber: Vec<usize> = Vec::with_capacity(dict.order.len());
                let mut next = 0;
                for k in &dict.order {
                    renumber.push(next);
                    if k.is_some() {
                        next += 1;
                    }
                }
                dict.order.retain(Option::is_some);
                for d in dict.map.values_mut() {
                    d.pos = renumber[d.pos];
                }
            }
            return Some(PlainCopy(PlainRepr::Dict(Box::new(dict))));
        }
        if !self.keys_follow_shape() || self.shape.is_wrapper() {
            return None;
        }
        let n = self.len as usize;
        if self.shape.len() as usize != n {
            return None;
        }
        let keys = self.shape.keys();
        if !keys.iter().all(|k| copyable(k)) {
            return None;
        }
        let mut values: Vec<NanBox> = (0..n as u32).map(|i| self.slot_at(i)).collect();
        let mut shape = Rc::clone(&self.shape);
        if !excluded.is_empty() {
            let gone: Vec<usize> = keys
                .iter()
                .enumerate()
                .filter(|(_, k)| excluded.iter().any(|e| e == *k))
                .map(|(i, _)| i)
                .collect();
            if let Some(&first) = gone.first() {
                // The layout up to the first excluded key, then the kept keys
                // after it in turn (all distinct, so each is an add).
                let mut node = &self.shape;
                while node.len() as usize > first {
                    node = node.parent()?;
                }
                let mut layout = Rc::clone(node);
                for (i, k) in keys.iter().enumerate().skip(first + 1) {
                    if !gone.contains(&i) {
                        layout = layout.add(k);
                    }
                }
                let mut i = 0;
                values.retain(|_| {
                    i += 1;
                    !gone.contains(&(i - 1))
                });
                shape = layout;
            }
        }
        Some(PlainCopy(PlainRepr::Shaped(shape, values)))
    }

    /// `EnumerableOwnProperties(self, value)` (`Object.values`) when no step
    /// of it can run code or see a change: an ordinary object (not
    /// host-exotic, not a wrapper) with no accessor properties, whose keys
    /// are property names or Symbols (no other engine-internal key). The
    /// values of its enumerable String-keyed properties, integer keys
    /// ascending first, then the rest in insertion order. `None` for any
    /// other object.
    #[must_use]
    pub(crate) fn plain_enum_values(&self) -> Option<Vec<NanBox>> {
        Some(
            self.plain_enum_entries()?
                .into_iter()
                .map(|(_, v)| v)
                .collect(),
        )
    }

    /// [`plain_enum_values`](Self::plain_enum_values) with each value's key
    /// (its storage form, which for these keys is its text):
    /// `EnumerableOwnProperties(self, key+value)` of such an object.
    #[must_use]
    pub(crate) fn plain_enum_entries<'a>(&'a self) -> Option<Vec<(&'a str, NanBox)>> {
        if self.flags & JIT_FLAG_EXOTIC != 0 || !self.has_no_accessors() {
            return None;
        }
        let x = self.ex();
        if x.key_order.is_some() || self.is_prim_wrapper() {
            return None;
        }
        // `(index, key, value)` per enumerable String key, in insertion order.
        let mut out: Vec<(Option<u32>, &'a str, NanBox)> = Vec::with_capacity(self.len() as usize);
        let mut any_index = false;
        let mut visit = |k: &'a str, v: NanBox, hidden: bool| -> Option<()> {
            let b = k.as_bytes();
            match b.first() {
                Some(0) if k.starts_with(crate::shape::SYMBOL_KEY_PREFIX) => return Some(()),
                Some(0) => return None,
                _ => {}
            }
            if hidden {
                return Some(());
            }
            let ix = if b.first().is_some_and(u8::is_ascii_digit) {
                array_index(k)
            } else {
                None
            };
            any_index |= ix.is_some();
            out.push((ix, k, v));
            Some(())
        };
        let check_hidden = !x.hidden.is_empty() || x.hidden_prefix != 0;
        if self.is_dict() {
            let d = self.dict();
            for k in d.order.iter().flatten() {
                let v = d.map.get(k)?.value;
                visit(k, v, check_hidden && self.is_hidden(k))?;
            }
        } else {
            if self.shape.has_implied_attrs() {
                return None;
            }
            for (i, k) in self.shape.keys().into_iter().enumerate() {
                let hidden =
                    check_hidden && ((i as u32) < x.hidden_prefix || x.has_mark(Mark::Hidden, k));
                visit(k, self.slot_at(i as u32), hidden)?;
            }
        }
        if any_index {
            // Stable: integer keys ascending, then the rest in their order.
            out.sort_by_key(|(ix, _, _)| ix.map_or(u64::MAX, u64::from));
        }
        Some(out.into_iter().map(|(_, k, v)| (k, v)).collect())
    }

    /// Makes this empty ordinary object hold the properties of `copy` as
    /// plain data properties, keeping its `[[Prototype]]`: what defining each
    /// of them in turn leaves. `false`, having changed nothing, when the
    /// object is not an empty, extensible, unwatched ordinary object, or a
    /// shaped copy would be a dictionary here (`threshold` keys or more).
    pub(crate) fn adopt_plain(
        &mut self,
        copy: PlainCopy,
        threshold: usize,
    ) -> Result<(), PlainCopy> {
        if self.is_dict()
            || self.len != 0
            || self.flags != 0
            || self.extra.is_some()
            || !self.shape.is_empty()
            || self.shape.has_implied_attrs()
        {
            return Err(copy);
        }
        match copy.0 {
            PlainRepr::Shaped(shape, values) => {
                if values.len() < threshold && self.adopt_data(Rc::clone(&shape), &values) {
                    Ok(())
                } else {
                    Err(PlainCopy(PlainRepr::Shaped(shape, values)))
                }
            }
            PlainRepr::Dict(dict) => {
                let n = dict.map.len();
                let extra = ObjectExtra {
                    rare: Some(Box::new(Rare {
                        dict: Some(dict),
                        ..Rare::default()
                    })),
                    ..ObjectExtra::default()
                };
                self.extra = Some(Box::new(extra));
                self.inline = [NanBox::undefined(); INLINE_SLOTS];
                self.shape = Shape::root();
                self.mode = Mode::Dict;
                self.key_epoch = self.key_epoch.wrapping_add(n as u32);
                Ok(())
            }
        }
    }

    /// Defines each property of `copy` on this object in turn as a plain data
    /// property (`CreateDataProperty`, or `[[Set]]` when the prototype chain
    /// has no setter or read-only key for it): an existing key keeps its
    /// position and takes the new value, a new one is appended. `Err(copy)`,
    /// having changed nothing, unless this is an extensible, unwatched
    /// ordinary object holding only plain writable, enumerable, configurable
    /// data properties. When the result reaches `threshold` keys it is a
    /// dictionary (as adding the keys one by one would make it), so a large
    /// copy is one ordered-map insert per key instead of a layout transition
    /// and a layout search per key; a large dictionary copied into a smaller
    /// object keeps the copy's map and takes the object's keys into it.
    pub(crate) fn merge_plain(
        &mut self,
        copy: PlainCopy,
        threshold: usize,
    ) -> Result<(), PlainCopy> {
        if !self.merge_target_ok() {
            return Err(copy);
        }
        if copy.is_empty() {
            return Ok(());
        }
        let have = self.len() as usize;
        if !self.is_dict() {
            let new = if have + copy.len() < threshold {
                copy.len()
            } else {
                let mut n = 0;
                copy.for_each_entry(|k, _| n += usize::from(self.shape.lookup(k).is_none()));
                n
            };
            if have + new < threshold {
                let mut added = 0u32;
                copy.for_each_entry(|k, v| {
                    if !self.write_existing(k, v) {
                        self.add_new(k, v);
                        added += 1;
                    }
                });
                self.key_epoch = self.key_epoch.wrapping_add(added);
                return Ok(());
            }
        }
        match copy.0 {
            PlainRepr::Dict(src) if have < src.map.len() => self.merge_into_dict_copy(src),
            repr => {
                self.convert_to_dict();
                let mut added = 0u32;
                let d = self.dict_mut();
                let mut put = |k: DictKey, value: NanBox| match d.map.entry(k) {
                    alloc::collections::btree_map::Entry::Occupied(mut e) => {
                        e.get_mut().value = value
                    }
                    alloc::collections::btree_map::Entry::Vacant(e) => {
                        let k = DictKey::clone(e.key());
                        e.insert(DictSlot {
                            value,
                            pos: d.order.len(),
                        });
                        d.order.push(Some(k));
                        added += 1;
                    }
                };
                match &repr {
                    PlainRepr::Shaped(shape, values) => {
                        for (k, v) in shape.keys().into_iter().zip(values) {
                            put(DictKey::from(k), *v);
                        }
                    }
                    PlainRepr::Dict(src) => {
                        for k in src.order.iter().flatten() {
                            if let Some(s) = src.map.get(k) {
                                put(DictKey::clone(k), s.value);
                            }
                        }
                    }
                }
                self.key_epoch = self.key_epoch.wrapping_add(added);
            }
        }
        Ok(())
    }

    /// Whether [`merge_plain`](Self::merge_plain) may add to this object: an
    /// extensible, unwatched ordinary object holding only plain writable,
    /// enumerable, configurable data properties.
    #[inline]
    pub(crate) fn merge_target_ok(&self) -> bool {
        self.flags == 0
            && !self.shape.has_implied_attrs()
            && (self.is_plain_shaped() || self.is_plain_dict())
            && self.ex().non_configurable.is_empty()
            && self.ex().class_tag == NO_CLASS_TAG
    }

    /// The layout and slot values of this object when
    /// [`plain_copy`](Self::plain_copy) would copy it as they are (shaped,
    /// every own property an enumerable data property in layout order),
    /// without checking its keys (a function of the layout, which the
    /// caller has checked once for it).
    #[must_use]
    pub(crate) fn plain_shaped_values(&self) -> Option<(&Rc<Shape>, Vec<NanBox>)> {
        let shape = self.plain_shaped_shape()?;
        Some((
            shape,
            (0..u32::from(self.len)).map(|i| self.slot_at(i)).collect(),
        ))
    }

    /// The layout [`plain_shaped_values`](Self::plain_shaped_values) answers
    /// with, without reading the values.
    #[inline]
    #[must_use]
    pub(crate) fn plain_shaped_shape(&self) -> Option<&Rc<Shape>> {
        if self.flags & JIT_FLAG_EXOTIC != 0
            || self.is_dict()
            || !self.keys_follow_shape()
            || self.shape.is_wrapper()
            || self.shape.len() != u32::from(self.len)
        {
            return None;
        }
        Some(&self.shape)
    }

    /// [`merge_plain`](Self::merge_plain) of a shaped copy into this shaped
    /// object as a remembered plan: `result` is the layout the merge leaves
    /// (this object's, plus the copy's new keys in order) and `map[i]` the
    /// slot of `result` that the copy's slot `i` lands in (an existing slot,
    /// overwritten, or the next new one). The caller has checked
    /// [`merge_target_ok`](Self::merge_target_ok) and that this object's
    /// layout is the one the plan was made from.
    pub(crate) fn merge_planned(&mut self, result: &Rc<Shape>, map: &[u32], values: &[NanBox]) {
        let have = u32::from(self.len);
        self.shape = Rc::clone(result);
        for (&slot, &v) in map.iter().zip(values) {
            if slot < have {
                *self.slot_get_mut(slot).expect("slot index in range") = v;
                self.note_slot(slot, v);
            } else {
                debug_assert_eq!(slot, u32::from(self.len));
                self.slot_push(v);
            }
        }
        self.key_epoch = self.key_epoch.wrapping_add(u32::from(self.len) - have);
    }

    /// [`merge_plain`](Self::merge_plain) of a dictionary `src` (without
    /// tombstones: `plain_copy` drops them) larger than this object: `src`
    /// becomes this object's dictionary, taking this object's keys first
    /// (each one's value is `src`'s when both have it), then `src`'s other
    /// keys in their order. The map is reused, so only this object's keys
    /// are searched for in it.
    fn merge_into_dict_copy(&mut self, mut src: Box<DictData>) {
        /// Positions at or past this stand for this object's own keys while
        /// the map is renumbered.
        const MINE: usize = usize::MAX / 2;
        let mine: Vec<(DictKey, NanBox)> = if self.is_dict() {
            let d = self.dict();
            d.order
                .iter()
                .flatten()
                .filter_map(|k| d.map.get(k).map(|s| (DictKey::clone(k), s.value)))
                .collect()
        } else {
            self.shape
                .keys()
                .into_iter()
                .enumerate()
                .map(|(i, k)| (DictKey::from(k), self.slot_at(i as u32)))
                .collect()
        };
        debug_assert_eq!(src.order.len(), src.map.len());
        for (i, (k, v)) in mine.iter().enumerate() {
            match src.map.entry(DictKey::clone(k)) {
                alloc::collections::btree_map::Entry::Occupied(mut e) => {
                    let s = e.get_mut();
                    src.order[s.pos] = None;
                    s.pos = MINE + i;
                }
                alloc::collections::btree_map::Entry::Vacant(e) => {
                    e.insert(DictSlot {
                        value: *v,
                        pos: MINE + i,
                    });
                }
            }
        }
        let mut renumber: Vec<usize> = Vec::with_capacity(src.order.len());
        let mut next = mine.len();
        for k in &src.order {
            renumber.push(next);
            next += usize::from(k.is_some());
        }
        for s in src.map.values_mut() {
            s.pos = if s.pos >= MINE {
                s.pos - MINE
            } else {
                renumber[s.pos]
            };
        }
        let added = (src.map.len() - mine.len()) as u32;
        let mut order: Vec<Option<DictKey>> = Vec::with_capacity(src.map.len());
        order.extend(mine.into_iter().map(|(k, _)| Some(k)));
        order.extend(
            core::mem::take(&mut src.order)
                .into_iter()
                .filter(Option::is_some),
        );
        src.order = order;
        if self.is_dict() {
            self.extra_mut().dict = Some(src);
        } else {
            // As `convert_to_dict` leaves a shaped object.
            self.len = 0;
            self.inline = [NanBox::undefined(); INLINE_SLOTS];
            self.clear_far();
            let x = self.extra_mut();
            x.dict = Some(src);
            self.layout_changed();
            self.shape = Shape::root();
            self.mode = Mode::Dict;
        }
        self.key_epoch = self.key_epoch.wrapping_add(added.max(1));
    }

    /// The position of the accessor named `name` in the object's accessor
    /// list (stable while [`key_epoch`](Self::key_epoch) is: every change to
    /// the list bumps it).
    #[must_use]
    pub fn accessor_index(&self, name: &str) -> Option<usize> {
        self.ex().acc_pos(name)
    }

    /// Sets generic-JIT flag bits (they are never cleared).
    pub fn add_jit_flags(&mut self, bits: u8) {
        let bits = bits & JIT_FLAGS_MASK;
        if self.flags | bits != self.flags {
            self.layout_changed();
        }
        self.flags |= bits;
    }

    /// Tags this object with the class it was constructed from.
    pub fn set_class_tag(&mut self, class_id: u32) {
        debug_assert!(class_id != NO_CLASS_TAG);
        self.extra_mut().class_tag = class_id;
    }

    /// The class this object was constructed from, if any.
    #[must_use]
    pub fn class_tag(&self) -> Option<u32> {
        Some(self.ex().class_tag).filter(|&t| t != NO_CLASS_TAG)
    }

    /// A new configurable accessor property `name` (no own property of that
    /// name exists), enumerable or not: what clearing its attribute marks,
    /// [`define_accessor`](Self::define_accessor) and marking its
    /// enumerability do — the marks' steps skipped when the object records
    /// no mark at all (their usual state), as there is none to clear.
    pub fn define_new_accessor(
        &mut self,
        name: &str,
        getter: NanBox,
        setter: NanBox,
        enumerable: bool,
    ) {
        let unmarked = !self.implied_attrs()
            && self.extra.as_deref().is_none_or(|x| {
                x.readonly.is_empty()
                    && x.hidden.is_empty()
                    && x.non_configurable.is_empty()
                    && x.hidden_prefix == 0
            });
        if unmarked {
            self.define_accessor(name, getter, setter);
            if !enumerable {
                self.set_hidden(name);
            }
            return;
        }
        self.clear_readonly(name);
        self.define_accessor(name, getter, setter);
        if enumerable {
            self.clear_hidden(name);
        } else {
            self.set_hidden(name);
        }
        self.clear_non_configurable(name);
    }

    /// Defines an accessor property `name` with `getter`/`setter` (either may be
    /// `undefined`). Replaces an existing accessor of the same name.
    pub fn define_accessor(&mut self, name: &str, getter: NanBox, setter: NanBox) {
        self.global_attrs_changed();
        self.materialize_implied_attrs();
        // A new accessor of a shaped object whose order is implicit (or has
        // no accessor yet), under a name no data key has: its place in the
        // order is the data-key count now (`ObjectExtra::acc_at`).
        if implicit_order_on()
            && !self.is_dict()
            && self.ex().key_order.is_none()
            && self.ex().accessors.len() < ACC_AT_MAX
            && self.ex().acc_pos(name).is_none()
            && self.shape.lookup(name).is_none()
        {
            let at = self.shape.len();
            let x = &mut **self.extra_mut();
            x.acc_at[x.accessors.len()] = at;
            x.add_acc(name, getter, setter);
            self.bump_key_epoch();
            return;
        }
        // An implicit order's accessor redefined (`{ get a() {}, set a(v) {} }`):
        // its place stays.
        if self.ex().key_order.is_none()
            && let Some(x) = self.rare_mut()
            && let Some(i) = x.acc_pos(name)
        {
            let a = &mut x.accessors[i];
            if !matches!(getter.unpack(), crate::nanbox::Unpacked::Undefined) {
                a.1 = getter;
            }
            if !matches!(setter.unpack(), crate::nanbox::Unpacked::Undefined) {
                a.2 = setter;
            }
            self.bump_key_epoch();
            return;
        }
        // Otherwise track the unified key order: seed the log with the current
        // keys (their chronological order) so this and every later new key slot
        // into the correct interleaved position.
        self.ensure_key_order();
        let x = self.extra_mut();
        if let Some(i) = x.acc_pos(name) {
            let a = &mut x.accessors[i];
            if !matches!(getter.unpack(), crate::nanbox::Unpacked::Undefined) {
                a.1 = getter;
            }
            if !matches!(setter.unpack(), crate::nanbox::Unpacked::Undefined) {
                a.2 = setter;
            }
        } else {
            x.add_acc(name, getter, setter);
        }
        self.track_key(name);
    }

    /// The names of this object's accessor (getter/setter) properties.
    #[must_use]
    pub fn accessor_keys(&self) -> Vec<&str> {
        self.ex()
            .accessors
            .iter()
            .map(|(k, _, _)| k.as_ref())
            .collect()
    }

    /// The `(getter, setter)` of accessor `name`, if defined.
    #[must_use]
    pub fn accessor(&self, name: &str) -> Option<(NanBox, NanBox)> {
        let x = self.ex();
        if x.accessors.is_empty() {
            return None;
        }
        x.acc_pos(name).map(|i| {
            let (_, g, s) = &x.accessors[i];
            (*g, *s)
        })
    }

    /// [`accessor`](Self::accessor) for a key given by its UTF-8 bytes: a
    /// short list is scanned by bytes (no UTF-8 check of the key), an
    /// indexed one looked up by the key's text.
    #[must_use]
    #[inline]
    pub(crate) fn accessor_bytes(&self, name: &[u8]) -> Option<(NanBox, NanBox)> {
        let x = self.ex();
        if x.accessors.is_empty() {
            return None;
        }
        let i = if x.index.is_none() || x.accessors.len() <= ATTR_SCAN_MAX {
            x.accessors
                .iter()
                .position(|(k, _, _)| k.as_bytes() == name)?
        } else {
            x.acc_pos(core::str::from_utf8(name).ok()?)?
        };
        let (_, g, s) = &x.accessors[i];
        Some((*g, *s))
    }

    /// The object's shape when it is in shaped (non-dictionary) mode.
    #[inline]
    #[must_use]
    pub fn shaped_shape(&self) -> Option<&Rc<Shape>> {
        (!self.is_dict()).then_some(&self.shape)
    }

    /// Whether the object holds the internal primitive-wrapper key
    /// ([`crate::shape::PRIM_WRAP_KEY`]) — answered from the shape without a
    /// lookup in shaped mode.
    #[inline]
    #[must_use]
    pub fn is_prim_wrapper(&self) -> bool {
        if self.is_dict() {
            self.dict().map.contains_key(crate::shape::PRIM_WRAP_KEY)
        } else {
            self.shape.is_wrapper()
        }
    }

    /// Whether the object holds the internal brand key `key` (one of
    /// [`crate::shape::BRAND_KEYS`]) — a flag test in shaped mode.
    #[inline]
    #[must_use]
    pub fn has_brand_key(&self, key: &str) -> bool {
        if self.is_dict() {
            self.dict().map.contains_key(key)
        } else {
            self.shape.has_brand(crate::shape::brand_bit(key))
        }
    }

    /// [`has_brand_key`](Self::has_brand_key) of `BRAND_KEYS[i]` for each
    /// index `i` whose bit `mask` sets (`1 << i`, the key's
    /// [`crate::shape::brand_bit`]): whether the object holds any of them,
    /// with no key compared in shaped mode.
    #[inline]
    #[must_use]
    pub fn has_any_brand(&self, mask: u8) -> bool {
        if self.is_dict() {
            let map = &self.dict().map;
            crate::shape::BRAND_KEYS
                .iter()
                .enumerate()
                .any(|(i, k)| mask & (1 << i) != 0 && map.contains_key(*k))
        } else {
            self.shape.has_brand(mask)
        }
    }

    /// Whether the object has no accessor properties at all.
    #[inline]
    #[must_use]
    pub fn has_no_accessors(&self) -> bool {
        self.extra.as_deref().is_none_or(|e| e.accessors.is_empty())
    }

    /// Whether a write to an existing own data slot of this shaped object is
    /// just that slot's store: not host-exotic, no write the host must see
    /// (a global object, a tracked built-in prototype), never a non-writable
    /// property (by mark or by a function layout's implied attributes), not
    /// frozen, and no accessors (one could shadow the slot's key).
    #[inline]
    #[must_use]
    pub fn plain_slot_store_ok(&self) -> bool {
        self.flags
            & (JIT_FLAG_EXOTIC | JIT_FLAG_NO_INLINE_SET | JIT_FLAG_READONLY | OBJ_FLAG_FROZEN)
            == 0
            && !self.is_dict()
            && !self.shape.has_implied_fn_attrs()
            && self.has_no_accessors()
    }

    /// Whether the object's own properties are exactly its shape's data keys,
    /// every one enumerable, in the shape's order: a shaped object with no
    /// accessors, no non-enumerable keys and no separate key-order log. Two
    /// such objects with the same shape then have the same
    /// [`enumerable_keys`](Object::enumerable_keys) at the same slots.
    #[inline]
    #[must_use]
    pub fn keys_follow_shape(&self) -> bool {
        !self.is_dict()
            && self.extra.as_deref().is_none_or(|e| {
                e.accessors.is_empty()
                    && e.hidden.is_empty()
                    && e.hidden_prefix == 0
                    && e.key_order.is_none()
            })
            && !self.shape.has_implied_attrs()
    }

    /// The object's current shape (its hidden class). In dictionary mode this is
    /// an empty sentinel shape, so any inline cache keyed on the returned pointer
    /// resolves no key and misses — a dictionary object never binds an IC.
    #[must_use]
    pub fn shape(&self) -> &Rc<Shape> {
        &self.shape
    }

    /// The number of own data properties (excludes side-list accessors).
    #[must_use]
    pub fn len(&self) -> u32 {
        if self.is_dict() {
            self.dict().map.len() as u32
        } else {
            self.shape.len()
        }
    }

    /// Whether the object has no own data properties.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        if self.is_dict() {
            self.dict().map.is_empty()
        } else {
            self.shape.is_empty()
        }
    }

    /// The value of own property `key`, or `None` if absent.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<NanBox> {
        if self.is_dict() {
            self.dict().map.get(key).map(|d| d.value)
        } else {
            self.slot_get(self.shape.lookup(key)?)
        }
    }

    /// Reads slot `slot` directly, without a name lookup — the inline-cache fast
    /// path. Returns `None` if the object is in dictionary mode (which has no slot
    /// vector) or the index is out of range. The caller must have obtained `slot`
    /// from a cache armed on *this object's current shape* (see
    /// [`cached_get`](Object::cached_get)); a slot from a stale shape would read a
    /// different property.
    #[must_use]
    #[inline]
    pub fn slot(&self, slot: u32) -> Option<NanBox> {
        self.slot_get(slot)
    }

    /// The address of slot `slot`'s value (inline, or in the spill array),
    /// for compiled code that reads it while the prototype epoch shows the
    /// object watched and unchanged: the object's cell moves only when the
    /// heap arena grows, is compacted or swaps cells, and its spill array only
    /// when a slot is added or removed — each of which bumps the epoch.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_slot_ptr(&self, slot: u32) -> Option<*const NanBox> {
        if self.is_dict() || slot >= u32::from(self.len) {
            return None;
        }
        let i = slot as usize;
        if i < INLINE_SLOTS {
            Some(core::ptr::from_ref(&self.inline[i]))
        } else {
            self.spill_ref(i).map(core::ptr::from_ref)
        }
    }

    /// The address of accessor `i`'s getter, under the same terms as
    /// [`jit_slot_ptr`](Self::jit_slot_ptr) (the accessor list changes only
    /// with the object's key epoch, a layout change).
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_getter_ptr(&self, i: usize) -> Option<*const NanBox> {
        self.ex()
            .accessors
            .get(i)
            .map(|(_, g, _)| core::ptr::from_ref(g))
    }

    /// [`jit_getter_ptr`](Self::jit_getter_ptr) for accessor `i`'s setter.
    #[cfg(all(feature = "jit", jit_native))]
    #[must_use]
    pub(crate) fn jit_setter_ptr(&self, i: usize) -> Option<*const NanBox> {
        self.ex()
            .accessors
            .get(i)
            .map(|(_, _, s)| core::ptr::from_ref(s))
    }

    /// Writes slot `slot` directly, without a name lookup or the integrity
    /// checks of [`set`](Object::set): the caller must have resolved `slot`
    /// under this object's current shape and ruled out a frozen object and a
    /// read-only key. Returns `false` (nothing written) in dictionary mode or
    /// for an out-of-range slot.
    pub fn set_slot(&mut self, slot: u32, value: NanBox) -> bool {
        match self.slot_get_mut(slot) {
            Some(cell) => {
                *cell = value;
                self.note_slot(slot, value);
                true
            }
            None => false,
        }
    }

    /// Reads own data property `key`, consulting `cache` so a repeat access on the
    /// same shape skips the name lookup (a shape-pointer compare plus a slot
    /// load). Returns `None` if the property is absent (a cache miss).
    ///
    /// This is the bytecode VM's `GetProp` fast path for a plain shaped object. A
    /// dictionary-mode object resolves through its empty sentinel shape, so the
    /// cache always misses and this falls back to a normal lookup — never binding
    /// a dictionary to the cache. Accessors live outside the slot layout and are
    /// the caller's responsibility (checked before this is reached), so a hit here
    /// is always a genuine own data slot.
    pub fn cached_get(&self, key: &str, cache: &mut crate::ic::PropertyCache) -> Option<NanBox> {
        if self.is_dict() {
            // Dictionary mode carries an empty sentinel shape; route around the
            // cache entirely so it never binds (and never goes stale on a later
            // dictionary mutation that does not change the sentinel pointer).
            return self.dict().map.get(key).map(|d| d.value);
        }
        let slot = cache.lookup(&self.shape, key)?;
        self.slot_get(slot)
    }

    /// Writes `value` to own data property `key` *in place*, consulting `cache`,
    /// and reports whether the write happened. Returns `false` when `key` is not
    /// an existing own data property (a new property is a shape transition and must
    /// go through [`set`](Object::set)'s slow path), when the object is in
    /// dictionary mode, or when the property is frozen/read-only — in every such
    /// case the caller falls back to the slow path.
    ///
    /// This only ever rewrites a slot that already exists on the current shape, so
    /// it performs no transition and the cache stays valid; a transition would
    /// produce a new shape pointer that simply misses next time.
    pub fn cached_set(
        &mut self,
        key: &str,
        value: NanBox,
        cache: &mut crate::ic::PropertyCache,
    ) -> bool {
        // A private element (`#x`) is stored as a property but is not one: it
        // is [[PrivateElements]], which `Object.freeze` does not reach, so the
        // integrity flags must not silently drop the write.
        if !crate::realm::is_private_key(key) && (self.is_frozen() || self.is_readonly(key)) {
            return false;
        }
        if self.is_dict() {
            return false;
        }
        // Absent: a new property (transition) — let the slow path add it.
        let Some(slot) = cache.lookup(&self.shape, key) else {
            return false;
        };
        self.set_slot(slot, value)
    }

    /// Whether the object has own property `key`.
    #[must_use]
    pub fn contains(&self, key: &str) -> bool {
        if self.is_dict() {
            self.dict().map.contains_key(key)
        } else {
            self.shape.contains(key)
        }
    }

    /// Sets own property `key` to `value`: updates the value in place if the
    /// property exists, otherwise adds it. Works transparently in either storage
    /// mode (shaped or dictionary). A no-op on a frozen object (matching
    /// `Object.freeze` semantics in non-strict code).
    ///
    /// Conversion to dictionary mode is driven by the realm via
    /// [`maybe_convert_to_dict`](Object::maybe_convert_to_dict), called just
    /// before adding a new property; once converted, this method appends into the
    /// dictionary and creates no shape transitions.
    pub fn set(&mut self, key: &str, value: NanBox) {
        // A private element (`#x`) is stored as a property but is not one: it
        // is [[PrivateElements]], which `Object.freeze` does not reach, so the
        // integrity flags must not silently drop the write.
        if !crate::realm::is_private_key(key) && (self.is_frozen() || self.is_readonly(key)) {
            return;
        }
        if self.write_existing(key, value) {
            return;
        }
        // A non-extensible object silently ignores new keys.
        if self.is_extensible() {
            self.add_new(key, value);
            self.track_key(key);
        }
    }

    /// `CreateDataProperty(key, value)` (or the value-only
    /// `[[DefineOwnProperty]]` of OrdinarySetWithOwnDescriptor, which agrees
    /// with it here) when it is a plain store on an object no host hook
    /// watches: `key` is absent from an extensible object, or an existing
    /// writable, enumerable, configurable data property. `false`, having
    /// changed nothing, for anything else (the caller takes the full define).
    pub fn create_data_plain(&mut self, key: &str, value: NanBox, dict_threshold: usize) -> bool {
        if self.flags & (JIT_FLAG_EXOTIC | JIT_FLAG_NO_INLINE_SET | JIT_FLAG_GLOBAL) != 0
            || self.is_prim_wrapper()
            || !self.is_plain_data_slot_or_absent(key)
        {
            return false;
        }
        if self.write_existing(key, value) {
            return true;
        }
        self.maybe_convert_to_dict(key, dict_threshold);
        self.add_new(key, value);
        self.track_key(key);
        true
    }

    /// Overwrites own data property `key` with `value` if it exists; `false`
    /// (nothing written) if it does not.
    fn write_existing(&mut self, key: &str, value: NanBox) -> bool {
        if self.is_dict() {
            match self.dict_mut().map.get_mut(key) {
                Some(d) => {
                    d.value = value;
                    true
                }
                None => false,
            }
        } else {
            match self.shape.lookup(key) {
                Some(slot) => {
                    *self.slot_get_mut(slot).expect("slot index in range") = value;
                    self.note_slot(slot, value);
                    true
                }
                None => false,
            }
        }
    }

    /// Like [`set`](Object::set) but bypasses the extensibility / frozen /
    /// readonly guards: it always stores (creating a new slot if needed). Used by
    /// `[[DefineOwnProperty]]`, which validates configurability/extensibility
    /// itself and must be able to materialize a data slot even on a non-extensible
    /// object (e.g. converting an existing accessor property to a data property, or
    /// changing the value of a configurable-but-non-extensible property).
    pub fn force_set(&mut self, key: &str, value: NanBox) {
        if !self.write_existing(key, value) {
            self.add_new(key, value);
            self.track_key(key);
        }
    }

    /// If adding `key` would be a *new* own property that pushes the own-data
    /// count past `threshold`, converts the object to dictionary mode in place so
    /// the subsequent [`set`](Object::set) — and every later add — creates no
    /// shape transitions. A no-op if `key` already exists, the object is already a
    /// dictionary, the object is non-extensible/frozen, or the count is still
    /// within the threshold. The realm calls this immediately before
    /// [`set`](Object::set) on a property add (MEM-3: bounds shape-tree growth).
    pub fn maybe_convert_to_dict(&mut self, key: &str, threshold: usize) {
        if !self.is_dict()
            && self.shape.len() as usize >= threshold
            && self.is_extensible()
            && !self.is_frozen()
            && !self.is_readonly(key)
            && self.shape.lookup(key).is_none()
        {
            self.convert_to_dict();
        }
    }

    /// Converts a shaped object to dictionary mode in place, preserving the
    /// current properties in insertion order and dropping the live `Rc<Shape>`
    /// so no further transitions are created. A no-op if already a dictionary.
    /// Rebuilds `Dict.order` from the live keys when it has accumulated more
    /// slack than live entries.
    ///
    /// Deletion leaves tombstones behind (see [`DictData`]), so
    /// without this a long-lived object that is repeatedly added to and deleted
    /// from would grow `order` without bound and slow every enumeration.
    /// Dropping the tombstones is one linear pass over `order` plus one over the
    /// map (renumbering each entry's position — no key lookups), and runs only
    /// after as many deletions as there are live keys, so deletion stays
    /// amortized O(log n).
    fn compact_order(&mut self) {
        if !self.is_dict() {
            return;
        }
        let DictData { order, map } = self.dict_mut();
        if order.len() <= 2 * map.len() + 16 {
            return;
        }
        // `renumber[i]`: the new index of the live key at old index `i`.
        let mut renumber: Vec<usize> = Vec::with_capacity(order.len());
        let mut next = 0;
        for k in order.iter() {
            renumber.push(next);
            if k.is_some() {
                next += 1;
            }
        }
        order.retain(Option::is_some);
        for d in map.values_mut() {
            d.pos = renumber[d.pos];
        }
    }

    /// Gives an object that has no properties yet the non-enumerable,
    /// writable, configurable data properties `entries`, in that order —
    /// what adding each key and then marking it hidden does — built
    /// directly as a dictionary with its attribute index: for an object
    /// with more keys than the dictionary threshold (the global object),
    /// so no shape chain is grown only to be discarded at the threshold and
    /// no mark list is searched key by key. `false`, having changed
    /// nothing, if the object already has a property, an attribute or a
    /// key-order log, is not extensible, or `entries` repeats a key.
    pub fn init_hidden_dictionary(&mut self, entries: &[(&str, NanBox)]) -> bool {
        let x = self.ex();
        if !self.is_empty()
            || !self.is_extensible()
            || self.is_frozen()
            || !x.is_empty(self.spilled())
        {
            return false;
        }
        let order: Vec<DictKey> = entries.iter().map(|(k, _)| DictKey::from(*k)).collect();
        let mut sorted: Vec<(DictKey, DictSlot)> = order
            .iter()
            .zip(entries)
            .enumerate()
            .map(|(pos, (k, (_, value)))| (DictKey::clone(k), DictSlot { value: *value, pos }))
            .collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        if sorted.windows(2).any(|w| w[0].0 == w[1].0) {
            return false;
        }
        // The attribute index from the same sorted keys (every key hidden,
        // at its entry's position in the `hidden` list): no second sort.
        let index: BTreeMap<Box<str>, AttrEntry> = sorted
            .iter()
            .map(|(k, slot)| {
                let mut e = AttrEntry::default();
                e.marks[Mark::Hidden as usize] = slot.pos as u32 + 1;
                (Box::from(&**k), e)
            })
            .collect();
        let map: BTreeMap<DictKey, DictSlot> = sorted.into_iter().collect();
        self.len = 0;
        self.inline = [NanBox::undefined(); INLINE_SLOTS];
        let x = self.extra_mut();
        x.hidden = entries.iter().map(|(k, _)| Box::from(*k)).collect();
        x.dict = Some(Box::new(DictData {
            order: order.into_iter().map(Some).collect(),
            map,
        }));
        x.index = Some(Box::new(AttrIndex { map: index }));
        self.layout_changed();
        self.shape = Shape::root();
        self.mode = Mode::Dict;
        self.bump_key_epoch();
        true
    }

    fn convert_to_dict(&mut self) {
        if self.is_dict() {
            return;
        }
        self.materialize_implied_attrs();
        self.materialize_order();
        self.write_out_hidden_prefix();
        let keys = self.shape.keys();
        let mut order: Vec<Option<DictKey>> = Vec::with_capacity(keys.len());
        let mut map: BTreeMap<DictKey, DictSlot> = BTreeMap::new();
        // `keys` is in slot order.
        for (slot, k) in keys.into_iter().enumerate() {
            let value = self.slot_at(slot as u32);
            let k: DictKey = DictKey::from(k);
            map.insert(
                DictKey::clone(&k),
                DictSlot {
                    value,
                    pos: order.len(),
                },
            );
            order.push(Some(k));
        }
        self.len = 0;
        self.inline = [NanBox::undefined(); INLINE_SLOTS];
        self.clear_far();
        let x = self.extra_mut();
        x.dict = Some(Box::new(DictData { order, map }));
        // A fresh empty shape so `shape()` returns a pointer that resolves no
        // key (inline caches keyed on it always miss for this object).
        self.layout_changed();
        self.shape = Shape::root();
        self.mode = Mode::Dict;
    }

    /// The own property names, in insertion order.
    #[must_use]
    pub fn keys(&self) -> Vec<&str> {
        if self.is_dict() {
            self.dict()
                .order
                .iter()
                .flatten()
                .map(AsRef::as_ref)
                .collect()
        } else {
            self.shape.keys()
        }
    }

    /// How many own properties (data and accessor) this object stores.
    #[must_use]
    pub fn slot_count(&self) -> usize {
        let data = if self.is_dict() {
            self.dict().map.len()
        } else {
            self.len as usize
        };
        data + self.ex().accessors.len()
    }

    /// Whether [`Self::for_each_symbol_key`] may find a key: `false` for an
    /// object with no out-of-line part (which a dictionary and the
    /// accessors live in) whose layout records no Symbol key — one bit test
    /// and a word compare, for the collector's per-object scan.
    #[inline]
    #[must_use]
    pub fn may_have_symbol_keys(&self) -> bool {
        self.extra.is_some() || self.shape.has_symbol_keys()
    }

    /// Calls `f` with every own key that encodes a Symbol (the `\0sym:{id}`
    /// form), data or accessor, in no particular order and possibly more than
    /// once. The collector's symbol-liveness scan: unlike [`Self::all_keys`] it
    /// neither allocates nor orders, and a dictionary object answers from its
    /// sorted map in O(log n + symbols) — `\0` sorts first, so the symbol keys
    /// are its smallest — rather than walking every key on every collection.
    pub fn for_each_symbol_key(&self, mut f: impl FnMut(&str)) {
        if !self.may_have_symbol_keys() {
            return;
        }
        const SYM: &str = crate::shape::SYMBOL_KEY_PREFIX;
        if self.is_dict() {
            use core::ops::Bound;
            for (k, _) in self
                .dict()
                .map
                .range::<str, _>((Bound::Included(SYM), Bound::Unbounded))
            {
                if !k.starts_with(SYM) {
                    break;
                }
                f(k);
            }
        } else if self.shape.has_symbol_keys() {
            // The layout records whether it holds any Symbol key at all, so the
            // common symbol-free object costs one bit test.
            self.shape.for_each_key_unordered(|k| {
                if k.starts_with(SYM) {
                    f(k);
                }
            });
        }
        for (k, _, _) in &self.ex().accessors {
            if k.starts_with(SYM) {
                f(k);
            }
        }
    }

    /// All own property names — data and accessor, including non-enumerable — in
    /// insertion order. For reflection that ignores enumerability (e.g.
    /// `Object.getOwnPropertySymbols`).
    #[must_use]
    pub fn all_keys(&self) -> Vec<&str> {
        self.enum_base()
    }

    /// All own property names (data + accessor, **including** non-enumerable) in spec
    /// `[[OwnPropertyKeys]]` order: integer-index keys ascending, then the rest in
    /// insertion order. Used by `getOwnPropertyNames` / `Reflect.ownKeys`.
    #[must_use]
    pub fn ordered_keys(&self) -> Vec<&str> {
        let base = self.enum_base();
        let mut ints: Vec<&str> = base
            .iter()
            .copied()
            .filter(|k| array_index(k).is_some())
            .collect();
        ints.sort_by_key(|k| array_index(k).unwrap());
        let rest = base.into_iter().filter(|k| array_index(k).is_none());
        ints.into_iter().chain(rest).collect()
    }

    /// The own **enumerable** property names (excludes keys marked hidden), in
    /// spec order: integer-index keys ascending, then the rest in insertion order.
    #[must_use]
    pub fn enumerable_keys(&self) -> Vec<&str> {
        let base: Vec<&str> = self
            .enum_base()
            .into_iter()
            .filter(|k| !self.is_hidden(k))
            .collect();
        let mut ints: Vec<&str> = base
            .iter()
            .copied()
            .filter(|k| array_index(k).is_some())
            .collect();
        ints.sort_by_key(|k| array_index(k).unwrap());
        let rest = base.into_iter().filter(|k| array_index(k).is_none());
        ints.into_iter().chain(rest).collect()
    }

    /// Whether some own key (data or accessor) is an array index.
    #[must_use]
    pub fn has_index_key(&self) -> bool {
        let x = self.ex();
        let digit = |k: &str| k.as_bytes().first().is_some_and(u8::is_ascii_digit);
        let data = if self.is_dict() {
            self.dict()
                .map
                .keys()
                .any(|k| digit(k) && array_index(k).is_some())
        } else {
            self.shape
                .keys()
                .iter()
                .any(|k| digit(k) && array_index(k).is_some())
        };
        data || x
            .accessors
            .iter()
            .any(|(k, _, _)| digit(k) && array_index(k).is_some())
    }

    /// The keys carrying an attribute mark (non-writable, non-enumerable or
    /// non-configurable) — possibly with no data slot or accessor of their own:
    /// an array's attribute override for an element its dense store holds.
    /// A key marked twice is listed twice.
    #[must_use]
    pub fn marked_keys(&self) -> Vec<&str> {
        let x = self.ex();
        x.readonly
            .iter()
            .chain(&x.hidden)
            .chain(&x.non_configurable)
            .map(AsRef::as_ref)
            .collect()
    }

    /// Adds every `(key, value)` of `entries` in order as a new
    /// non-enumerable data property — what [`set`](Self::set) then
    /// [`set_hidden`](Self::set_hidden) of each leaves — in one go: the keys
    /// are proved absent and distinct by hash, and no per-key lookup is made.
    /// `false`, having changed nothing, when that cannot be done here (a key
    /// that may be present or repeated, a dictionary or non-extensible
    /// object, attribute marks the hidden prefix cannot extend, or a count
    /// that would reach `dict_threshold`); the caller then adds them one by
    /// one.
    pub fn push_hidden_data(&mut self, entries: &[(&str, NanBox)], dict_threshold: usize) -> bool {
        if entries.is_empty() {
            return true;
        }
        if self.is_dict() || !self.is_extensible() || self.is_frozen() {
            return false;
        }
        let len = self.shape.len() as usize;
        let n = entries.len();
        // (`set` turns the object into a dictionary at the threshold.)
        if len + n > dict_threshold || len + n >= MAX_SHAPED_LEN {
            return false;
        }
        let hashes: Vec<u32> = entries
            .iter()
            .map(|(k, _)| crate::shape::key_hash(k))
            .collect();
        let mut sorted = hashes.clone();
        sorted.sort_unstable();
        if sorted.windows(2).any(|w| w[0] == w[1]) || self.shape.any_hash_in(&sorted) {
            return false;
        }
        // (What adding the first key would do.)
        self.materialize_implied_attrs();
        let x = self.ex();
        if x.key_order.is_some()
            || x.hidden_prefix as usize != len
            || entries.iter().any(|(k, _)| {
                (!x.readonly.is_empty() && x.has_mark(Mark::Readonly, k))
                    || (!x.hidden.is_empty() && x.has_mark(Mark::Hidden, k))
            })
        {
            return false;
        }
        for (&(key, value), &h) in entries.iter().zip(&hashes) {
            self.shape = self.shape.add_hashed(key, h);
            self.slot_push(value);
            self.bump_key_epoch();
        }
        self.extra_mut().hidden_prefix = (len + n) as u32;
        true
    }

    /// Marks own property `key` non-enumerable (idempotent).
    pub fn set_hidden(&mut self, key: &str) {
        // The newest key, right past the hidden prefix (a property marked
        // right after it was added, all earlier ones hidden too), extends the
        // prefix. Found without a lookup: building a big prototype key by key
        // must not make every intermediate layout build its hashed index.
        let prefix = self.ex().hidden_prefix;
        if !self.is_dict()
            && self.shape.last_key() == Some(key)
            && self.shape.len() == prefix + 1
            && !self.implied_attrs()
        {
            if !self.ex().has_mark(Mark::Hidden, key) {
                self.extra_mut().hidden_prefix = prefix + 1;
                self.bump_key_epoch();
            }
            return;
        }
        if !self.is_hidden(key) {
            self.extra_mut().add_mark(Mark::Hidden, key);
            self.bump_key_epoch();
        }
    }

    /// Whether own property `key` is non-enumerable.
    #[must_use]
    #[inline]
    pub fn is_hidden(&self, key: &str) -> bool {
        let x = self.ex();
        self.implied_hidden(key)
            || self.prefix_hidden(key)
            || (!x.hidden.is_empty() && x.has_mark(Mark::Hidden, key))
    }

    /// Whether `key` is a data property in the hidden prefix (see
    /// `ObjectExtra::hidden_prefix`).
    #[inline]
    fn prefix_hidden(&self, key: &str) -> bool {
        let prefix = self.ex().hidden_prefix;
        prefix != 0 && !self.is_dict() && self.shape.lookup(key).is_some_and(|s| s < prefix)
    }

    /// Lists the hidden prefix's keys in `hidden` and empties the prefix,
    /// before a change that renumbers the slots or clears one of its marks.
    #[inline]
    fn write_out_hidden_prefix(&mut self) {
        if self.ex().hidden_prefix != 0 {
            self.write_out_hidden_prefix_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn write_out_hidden_prefix_slow(&mut self) {
        let prefix = self.ex().hidden_prefix as usize;
        let keys: Vec<Box<str>> = self
            .shape
            .keys()
            .into_iter()
            .take(prefix)
            .map(Box::from)
            .collect();
        let x = self.extra_mut();
        x.hidden_prefix = 0;
        for k in keys {
            if !x.has_mark(Mark::Hidden, &k) {
                x.add_mark(Mark::Hidden, &k);
            }
        }
    }

    /// Clears the non-enumerable mark for `key` (a `defineProperty` redefining a
    /// configurable property to `enumerable: true`).
    pub fn clear_hidden(&mut self, key: &str) {
        // An enumerability change moves the key epoch (the `for-in` key-list
        // cache, `realm::forin_cache`, keys on it).
        if self.is_hidden(key) {
            self.bump_key_epoch();
        }
        self.materialize_implied_attrs();
        if self.prefix_hidden(key) {
            self.write_out_hidden_prefix();
        }
        if let Some(x) = self.rare_mut() {
            x.remove_mark(Mark::Hidden, key);
        }
    }

    /// Marks own property `key` non-writable (idempotent).
    pub fn set_readonly(&mut self, key: &str) {
        if !self.is_readonly(key) {
            self.global_attrs_changed();
            if self.flags & JIT_FLAG_READONLY == 0 {
                self.layout_changed();
            }
            self.flags |= JIT_FLAG_READONLY;
            self.extra_mut().add_mark(Mark::Readonly, key);
        }
    }

    /// Whether own property `key` is non-writable.
    #[must_use]
    #[inline]
    pub fn is_readonly(&self, key: &str) -> bool {
        let x = self.ex();
        self.implied_readonly(key) || (!x.readonly.is_empty() && x.has_mark(Mark::Readonly, key))
    }

    /// Clears the non-writable mark for `key` (a `defineProperty` redefines
    /// attributes from scratch, so the prior `writable: false` is dropped first).
    pub fn clear_readonly(&mut self, key: &str) {
        self.materialize_implied_attrs();
        if let Some(x) = self.rare_mut() {
            x.remove_mark(Mark::Readonly, key);
        }
    }

    /// Marks own property `key` non-configurable (idempotent).
    pub fn set_non_configurable(&mut self, key: &str) {
        if !self.is_non_configurable(key) {
            self.extra_mut().add_mark(Mark::NonConfigurable, key);
        }
    }

    /// Whether own property `key` is non-configurable (cannot be deleted).
    #[must_use]
    #[inline]
    pub fn is_non_configurable(&self, key: &str) -> bool {
        let x = self.ex();
        self.implied_non_configurable(key)
            || (!x.non_configurable.is_empty() && x.has_mark(Mark::NonConfigurable, key))
    }

    /// Clears the non-configurable mark for `key` (a `defineProperty` redefining a
    /// configurable property whose new descriptor keeps it configurable).
    pub fn clear_non_configurable(&mut self, key: &str) {
        self.materialize_implied_attrs();
        if let Some(x) = self.rare_mut() {
            x.remove_mark(Mark::NonConfigurable, key);
        }
    }

    /// Whether *no* own property is marked non-configurable — a cheap probe used to
    /// skip the per-index ArraySetLength stop scan on the common (unrestricted) array.
    #[must_use]
    pub fn non_configurable_is_empty(&self) -> bool {
        self.ex().non_configurable.is_empty()
            && !(self.implied_attrs()
                && self.shape.has_implied_ctor_attrs()
                && self.shape.lookup("prototype").is_some())
    }

    /// Whether a `CreateDataProperty(key)` on this object is a plain store:
    /// the object accepts new keys and `key` is either absent or an existing
    /// writable, enumerable, configurable data property (no accessor, no
    /// attribute marks). Internal (`\0`-prefixed) keys never qualify.
    #[must_use]
    pub fn is_plain_data_slot_or_absent(&self, key: &str) -> bool {
        self.flags & (OBJ_FLAG_FROZEN | OBJ_FLAG_SEALED | OBJ_FLAG_NON_EXTENSIBLE) == 0
            && !key.starts_with('\0')
            && !self.implied_mark(key)
            && self.extra.as_deref().is_none_or(|x| {
                (x.readonly.is_empty() || !self.is_readonly(key))
                    && (x.accessors.is_empty() || self.accessor(key).is_none())
                    && (x.hidden.is_empty() && x.hidden_prefix == 0 || !self.is_hidden(key))
                    && (x.non_configurable.is_empty() || !self.is_non_configurable(key))
            })
    }

    /// `CreateDataProperty(key, value)` for an existing own property that
    /// is already a writable, enumerable, configurable data property (see
    /// [`is_plain_data_slot_or_absent`](Self::is_plain_data_slot_or_absent))
    /// of an object no host hook watches (not exotic, not a global object,
    /// no write the host must see): the define is exactly the store of the
    /// new value. `false`, having changed nothing, for anything else.
    pub fn store_existing_plain(&mut self, key: &str, value: NanBox) -> bool {
        self.flags & (JIT_FLAG_EXOTIC | JIT_FLAG_NO_INLINE_SET | JIT_FLAG_GLOBAL) == 0
            && self.is_plain_data_slot_or_absent(key)
            && self.write_existing(key, value)
    }

    /// `CreateDataProperty(key, value)` through a transition cache, for a
    /// site that always adds the same `key` (an object literal, a class
    /// field). Returns `false`, having changed nothing, unless the define is
    /// a plain store (see
    /// [`is_plain_data_slot_or_absent`](Self::is_plain_data_slot_or_absent))
    /// on an object no host hook watches (not exotic, not a global object,
    /// no write the host must see: a class field's `this` may be any object
    /// a base constructor returned).
    /// A cache hit adds the property by adopting the cached child shape; a
    /// miss goes through [`set`](Self::set) (dictionary conversion included)
    /// and re-arms the cache when the add was a single transition.
    pub fn init_data_cached(
        &mut self,
        key: &str,
        value: NanBox,
        cache: &mut crate::ic::PropertyCache,
        dict_threshold: usize,
    ) -> bool {
        if self.flags & (JIT_FLAG_EXOTIC | JIT_FLAG_NO_INLINE_SET | JIT_FLAG_GLOBAL) != 0
            || !self.is_plain_data_slot_or_absent(key)
        {
            return false;
        }
        if !self.is_dict()
            && (self.shape.len() as usize) < dict_threshold.min(MAX_SHAPED_LEN)
            && self.extra.as_deref().is_none_or(|x| x.key_order.is_none())
            && let Some(to) = cache.transition_from(&self.shape)
        {
            self.shape = to;
            self.slot_push(value);
            self.bump_key_epoch();
            return true;
        }
        self.maybe_convert_to_dict(key, dict_threshold);
        let before = (!self.is_dict()).then(|| Rc::clone(&self.shape));
        self.set(key, value);
        if let Some(before) = before
            && !self.is_dict()
            && self.shape.parent().is_some_and(|p| Rc::ptr_eq(p, &before))
        {
            cache.arm_transition(Rc::clone(&self.shape));
        }
        true
    }

    /// A class field's add through its site's transition memo
    /// (`crate::realm::FieldCache`): when the object is an ordinary
    /// extensible one no host hook watches (not frozen, sealed or
    /// non-extensible; not exotic, a global object or a tracked built-in
    /// prototype), shaped below the dictionary threshold, with no
    /// insertion-order log, its layout `to`'s parent, and — for a public key —
    /// `key` carries no accessor or attribute mark, the add is `to` plus the
    /// value in the new slot (and for a `private` key, the key's
    /// non-enumerable mark, as `Realm::set_hidden_property` makes it), exactly
    /// as the general path's `set` makes it. `false`, having changed nothing,
    /// otherwise.
    pub(crate) fn field_add_by_transition(
        &mut self,
        to: &Rc<crate::shape::Shape>,
        key: &str,
        value: NanBox,
        dict_threshold: usize,
        private: bool,
    ) -> bool {
        const DECLINE: u8 = OBJ_FLAG_FROZEN
            | OBJ_FLAG_SEALED
            | OBJ_FLAG_NON_EXTENSIBLE
            | JIT_FLAG_EXOTIC
            | JIT_FLAG_NO_INLINE_SET
            | JIT_FLAG_GLOBAL;
        if self.flags & DECLINE != 0
            || self.is_dict()
            || (self.shape.len() as usize) >= dict_threshold.min(MAX_SHAPED_LEN)
            || !to.parent().is_some_and(|p| Rc::ptr_eq(p, &self.shape))
            || self.extra.as_deref().is_some_and(|x| x.key_order.is_some())
            || (!private && !self.is_plain_data_slot_or_absent(key))
        {
            return false;
        }
        self.shape = Rc::clone(to);
        self.slot_push(value);
        self.bump_key_epoch();
        if private {
            self.set_hidden(key);
        }
        true
    }

    /// Whether `key` is an own property (data slot or accessor).
    #[must_use]
    pub fn has_own_key(&self, key: &str) -> bool {
        self.contains(key) || self.accessor(key).is_some()
    }

    /// Marks the object frozen (`Object.freeze`) — implies sealed + non-extensible.
    pub fn freeze(&mut self) {
        self.global_attrs_changed();
        self.flags |= OBJ_FLAG_FROZEN | OBJ_FLAG_SEALED | OBJ_FLAG_NON_EXTENSIBLE;
    }

    /// For a global object ([`JIT_FLAG_GLOBAL`]): a change to whether a write
    /// to one of its existing data properties stores (`set`'s frozen and
    /// non-writable checks, or an accessor taking the key) — which compiled
    /// code's global-object mirror holds answered under the global binding
    /// epoch (`nbvm::global_mirror`), so it bumps that.
    #[inline]
    fn global_attrs_changed(&self) {
        if self.flags & JIT_FLAG_GLOBAL != 0 {
            crate::env::bump_global_binding_epoch();
        }
    }

    /// The address of own data property `key`'s value when [`set`](Self::set)
    /// of it would store exactly there and do nothing else: a dictionary-mode
    /// object, not frozen, the key a writable data property without a
    /// same-named accessor. For compiled code's global-object mirror
    /// (`nbvm::global_mirror`): the address stays put until the dictionary
    /// gains or loses a key (a key epoch bump), and the facts hold until a
    /// [`global_attrs_changed`](Self::global_attrs_changed) one.
    #[cfg_attr(not(all(feature = "jit", jit_native)), allow(dead_code))]
    pub(crate) fn jit_data_ptr(&mut self, key: &str) -> Option<*mut NanBox> {
        if !self.is_dict()
            || self.is_frozen()
            || crate::realm::is_private_key(key)
            || self.is_readonly(key)
            || self.accessor(key).is_some()
        {
            return None;
        }
        self.dict_mut()
            .map
            .get_mut(key)
            .map(|d| core::ptr::from_mut(&mut d.value))
    }

    /// Prevents new properties (`Object.preventExtensions`).
    pub fn prevent_extensions(&mut self) {
        self.flags |= OBJ_FLAG_NON_EXTENSIBLE;
    }

    /// Seals the object (`Object.seal`): no new props, no deletions.
    pub fn seal(&mut self) {
        self.flags |= OBJ_FLAG_SEALED | OBJ_FLAG_NON_EXTENSIBLE;
    }

    /// Whether new properties may be added.
    #[must_use]
    pub fn is_extensible(&self) -> bool {
        self.flags & OBJ_FLAG_NON_EXTENSIBLE == 0
    }

    /// Whether the object is sealed (or frozen).
    #[must_use]
    pub fn is_sealed(&self) -> bool {
        self.flags & (OBJ_FLAG_SEALED | OBJ_FLAG_FROZEN) != 0
    }

    /// Whether the object is frozen.
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        self.flags & OBJ_FLAG_FROZEN != 0
    }

    /// Removes any accessor (getter/setter) for `key`, leaving data properties
    /// intact — used when a `defineProperty` replaces an accessor with data.
    pub fn clear_accessor(&mut self, key: &str) {
        self.bump_key_epoch();
        // (An accessor turned into data keeps its place: a logged one.)
        self.materialize_order();
        if let Some(x) = self.rare_mut() {
            x.remove_acc(key);
        }
    }

    /// Deletes only the *data slot* for `key`, rebuilding the shape/slots from
    /// `root` without it, and leaving any same-named accessor untouched. Used when
    /// `defineProperty` converts a data property into an accessor.
    pub fn delete_data(&mut self, root: Rc<Shape>, key: &str) {
        self.materialize_implied_attrs();
        self.materialize_order();
        self.write_out_hidden_prefix();
        self.bump_key_epoch();
        if self.is_dict() {
            let d = self.dict_mut();
            if let Some(s) = d.map.remove(key) {
                d.order[s.pos] = None;
            }
        } else if self.shape.contains(key) {
            self.rebuild_without(root, key);
        }
    }

    /// Rebuilds the shape and slots from `root` without `key` (shaped mode,
    /// `key` present).
    fn rebuild_without(&mut self, root: Rc<Shape>, key: &str) {
        let kept: Vec<(alloc::string::String, NanBox)> = self
            .shape
            .keys()
            .into_iter()
            .filter(|k| *k != key)
            .map(|k| {
                let slot = self.shape.lookup(k).expect("shape key resolves");
                (alloc::string::String::from(k), self.slot_at(slot))
            })
            .collect();
        let mut new_shape = root;
        let mut values = Vec::with_capacity(kept.len());
        for (k, v) in kept {
            new_shape = new_shape.transition(&k);
            values.push(v);
        }
        self.shape = new_shape;
        self.set_slots(values);
        self.tidy_extra();
    }

    /// Deletes own property `key`, rebuilding the shape/slots from `root` without
    /// it (also drops a same-named accessor). Returns whether anything was
    /// removed.
    pub fn delete(&mut self, root: Rc<Shape>, key: &str) -> bool {
        self.materialize_implied_attrs();
        self.materialize_order();
        self.write_out_hidden_prefix();
        self.bump_key_epoch();
        let had_accessor = self.rare_mut().is_some_and(|x| x.remove_acc(key));
        // Clear the property's attribute flags so a later re-add of the same key
        // starts from defaults — otherwise a stale `readonly` flag makes `set` a
        // silent no-op, and a stale `hidden`/`non_configurable` flag wrongly
        // carries over to the new property (e.g. re-defining a deleted, formerly
        // non-writable `name`/`length`, or NamedEvaluation re-installing `name`).
        if let Some(x) = self.rare_mut() {
            x.remove_mark(Mark::Hidden, key);
            x.remove_mark(Mark::Readonly, key);
            x.remove_mark(Mark::NonConfigurable, key);
        }
        // Drop from the unified insertion log so a later re-add of the same key
        // appends at the end (a deleted-then-recreated property is chronologically
        // new), rather than reclaiming its former slot.
        if let Some(x) = self.rare_mut() {
            x.order_remove(key);
        }
        if !self.is_dict() {
            if !self.shape.contains(key) {
                return had_accessor;
            }
            // The last property added: the layout without it is the parent
            // (when the chain grows from `root`, as the rebuild's would).
            if self.shape.last_key() == Some(key)
                && let Some(parent) = self.shape.parent().cloned()
                && Rc::ptr_eq(&chain_root(&parent), &root)
            {
                let n = parent.len();
                let values: Vec<NanBox> = (0..n).map(|i| self.slot_at(i)).collect();
                self.shape = parent;
                self.set_slots(values);
                self.tidy_extra();
                return true;
            }
            // Any other key of a larger object: a dictionary from now on (an
            // object deleted from is usually a map, which every further delete
            // would otherwise rebuild a layout for, property by property).
            if self.shape.len() < DELETE_DICT_MIN || !self.is_extensible() || self.is_frozen() {
                self.rebuild_without(root, key);
                return true;
            }
            self.convert_to_dict();
        }
        let d = self.dict_mut();
        let Some(s) = d.map.remove(key) else {
            return had_accessor;
        };
        d.order[s.pos] = None;
        self.compact_order();
        true
    }

    /// Rewrites every outgoing handle through `forward` — the mutating mirror of
    /// [`trace_handles`](Object::trace_handles), used by a moving collector to
    /// fix up references after relocation.
    pub fn relocate_handles(
        &mut self,
        forward: &dyn Fn(crate::heap::Handle) -> crate::heap::Handle,
    ) {
        let fwd = |v: &mut NanBox| {
            if let Some(raw) = v.as_handle() {
                *v = NanBox::handle(forward(crate::heap::Handle::from_raw(raw)).to_raw());
            }
        };
        let n = (self.len as usize).min(INLINE_SLOTS);
        self.inline[..n].iter_mut().for_each(fwd);
        let spilled = self.spilled();
        if let Some(x) = self.extra.as_deref_mut() {
            x.near[..spilled.min(SPILL_NEAR)].iter_mut().for_each(fwd);
        }
        if let Some(x) = self.rare_mut() {
            x.far.iter_mut().for_each(fwd);
            if let Some(d) = x.dict.as_deref_mut() {
                for d in d.map.values_mut() {
                    fwd(&mut d.value);
                }
            }
            for (_, g, s) in &mut x.accessors {
                fwd(g);
                fwd(s);
            }
        }
        if let Some(p) = self.proto() {
            self.set_proto(Some(forward(p)));
        }
    }

    /// Calls `visit` for every heap [`Handle`](crate::heap::Handle) this object
    /// references through a slot — the outgoing edges a tracing collector
    /// follows.
    pub fn trace_handles(&self, mut visit: impl FnMut(crate::heap::Handle)) {
        let mut trace_value = |v: &NanBox| {
            if let Some(raw) = v.as_handle() {
                visit(crate::heap::Handle::from_raw(raw));
            }
        };
        self.slots_iter().for_each(&mut trace_value);
        if let Some(x) = self.extra.as_deref().and_then(|x| x.rare.as_deref()) {
            if let Some(d) = x.dict.as_deref() {
                for d in d.map.values() {
                    trace_value(&d.value);
                }
            }
            for (_, g, s) in &x.accessors {
                trace_value(g);
                trace_value(s);
            }
        }
        if let Some(p) = self.proto() {
            visit(p);
        }
    }
}

impl crate::gc::Trace for Object {
    fn trace(&self, visit: &mut dyn FnMut(crate::heap::Handle)) {
        self.trace_handles(visit);
    }
}

/// Runtime-probed byte layout of [`Object`] (and the inner `Vec<NanBox>`
/// storage) for the generic-JIT inline property paths. Every field is derived
/// from a real, populated shaped object (never hand-baked); the JIT layout
/// verification tests cross-check each against a safe read, so a layout drift
/// fails loudly instead of corrupting a raw memory read. Offsets are relative
/// to the `Object` base unless noted.
#[cfg(all(feature = "jit", jit_native))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ObjectLayout {
    /// Byte offset of the storage-mode byte.
    pub mode_off: usize,
    /// The shaped mode's byte value.
    pub shaped_disc: u8,
    /// Byte offset of the `shape: Rc<Shape>` field. The 8-byte word there is
    /// the `Rc`'s stored `NonNull<RcBox>` (the shape identity the IC compares
    /// against).
    pub shape_off: usize,
    /// Byte offset of the slot count (`len: u16`).
    pub len_off: usize,
    /// Byte offset of the first inline slot (slot `i < INLINE_SLOTS` at
    /// `+ 8 * i`).
    pub inline_off: usize,
    /// Byte offset, within `ObjectExtra`, of the near spilled values (slot
    /// `i` in `INLINE_SLOTS..INLINE_SLOTS + SPILL_NEAR` at `+ 8 * (i -
    /// INLINE_SLOTS)`; an object with spilled slots always has its `extra`
    /// part).
    pub extra_near_off: usize,
    /// Byte offset, within `ObjectExtra`, of its rare part's pointer word
    /// (null for none; an object with far spilled slots always has one).
    pub extra_rare_off: usize,
    /// Byte offset, within the rare part, of the far spill `Vec`'s data
    /// pointer (slot `i >= INLINE_SLOTS + SPILL_NEAR` at that pointer `+ 8 *
    /// (i - INLINE_SLOTS - SPILL_NEAR)`).
    pub rare_far_ptr_off: usize,
    /// Byte offsets, within the rare part, of the far spill `Vec`'s length
    /// and capacity.
    pub rare_far_len_off: usize,
    pub rare_far_cap_off: usize,
    /// Byte offset of the data pointer within a `Vec<NanBox>`.
    pub vec_ptr_off: usize,
    /// Byte offset of the length within a `Vec<NanBox>`.
    pub vec_len_off: usize,
    /// Byte offset of the capacity within a `Vec<NanBox>`.
    pub vec_cap_off: usize,
    /// Byte offset of the flags byte (the `JIT_FLAG_*` and `OBJ_FLAG_*` bits).
    pub jit_flags_off: usize,
    /// Byte offset of the raw `proto` word.
    pub proto_off: usize,
    /// Byte offset of `key_epoch: u32`.
    pub epoch_off: usize,
    /// Byte offset of the `extra` box pointer (null for none).
    pub extra_off: usize,
    /// Byte offset of the accessor list's length word within the rare part.
    pub rare_acc_len_off: usize,
    /// Byte offset of the accessor list's data pointer within the rare part.
    pub rare_acc_ptr_off: usize,
    /// Byte offsets of the length words of the attribute-mark lists
    /// (non-writable, non-enumerable, non-configurable keys) within the rare
    /// part.
    pub rare_marks_len_off: [usize; 3],
    /// Byte offset of the key-order log's word within the rare part (null
    /// for none).
    pub rare_key_order_off: usize,
    /// Byte offsets, within the rare part, of the words of the dictionary
    /// and of the attribute index (null for none), and of the `u32`
    /// hidden-prefix count: with the lists above, what `Rare::only_far`
    /// tests.
    pub rare_other_words_off: [usize; 2],
    pub rare_hidden_prefix_off: usize,
    /// Byte offset, within `ObjectExtra`, of the `u32` class tag
    /// (`u32::MAX` for none).
    pub extra_class_tag_off: usize,
    /// The size of one accessor entry (`(name, getter, setter)`).
    pub acc_stride: usize,
    /// Byte offset of the getter within an accessor entry.
    pub acc_getter_off: usize,
    /// Byte offset of the setter within an accessor entry.
    pub acc_setter_off: usize,
    /// Byte offsets of the name's data pointer and length words within an
    /// accessor entry (the name a `Box<str>`).
    pub acc_name_ptr_off: usize,
    pub acc_name_len_off: usize,
    /// Offset from the shape word (the `Rc`'s stored pointer) to the shape's
    /// `brands` byte (bit 0: a primitive wrapper).
    pub shape_brands_off: isize,
}

/// Derives [`ObjectLayout`] from a real shaped object with enough own data
/// properties to fill both the near and the far spill (so the far `Vec` is
/// populated).
#[cfg(all(feature = "jit", jit_native))]
pub(crate) fn jit_object_layout() -> ObjectLayout {
    // Two properties past the near spill, so the far `Vec` is populated.
    let mut obj = Object::new(Shape::root());
    let count = INLINE_SLOTS + SPILL_NEAR + 2;
    for i in 0..count {
        obj.set(&alloc::format!("k{i}"), NanBox::number(i as f64));
    }

    let obj_base = core::ptr::addr_of!(obj) as usize;
    let mode_off = core::ptr::addr_of!(obj.mode) as usize - obj_base;
    // SAFETY: reading the live object's repr(u8) mode byte, in bounds.
    #[allow(unsafe_code)]
    let shaped_disc = unsafe { *((obj_base + mode_off) as *const u8) };
    assert_eq!(obj.mode, Mode::Shaped);
    let shape_off = core::ptr::addr_of!(obj.shape) as usize - obj_base;
    let len_off = core::ptr::addr_of!(obj.len) as usize - obj_base;
    let inline_off = core::ptr::addr_of!(obj.inline) as usize - obj_base;

    // Locate the data-pointer and length words inside a `Vec<NanBox>` by
    // matching their known values against each 8-byte word of the Vec — a pure
    // derivation from a real instance (no assumed field order). A `Vec`'s
    // words sit at the same offsets whatever its element type.
    let probe: Vec<NanBox> = alloc::vec![NanBox::undefined(); 3];
    let mut probe = probe;
    probe.reserve(8);
    let vec_base = core::ptr::addr_of!(probe) as usize;
    let want_ptr = probe.as_ptr() as usize;
    let want_len = probe.len(); // == 3, capacity >= 11
    let want_cap = probe.capacity();
    let words = core::mem::size_of::<Vec<NanBox>>() / core::mem::size_of::<usize>();
    let mut vec_ptr_off = usize::MAX;
    let mut vec_len_off = usize::MAX;
    let mut vec_cap_off = usize::MAX;
    for i in 0..words {
        // SAFETY: reading the i-th usize-word of a live `Vec<NanBox>`, in bounds.
        #[allow(unsafe_code)]
        let w = unsafe { *((vec_base + i * core::mem::size_of::<usize>()) as *const usize) };
        if w == want_ptr {
            vec_ptr_off = i * core::mem::size_of::<usize>();
        } else if w == want_len {
            vec_len_off = i * core::mem::size_of::<usize>();
        } else if w == want_cap {
            vec_cap_off = i * core::mem::size_of::<usize>();
        }
    }
    assert!(
        vec_ptr_off != usize::MAX
            && vec_len_off != usize::MAX
            && vec_cap_off != usize::MAX
            && want_cap != want_len,
        "could not derive Vec ptr/len/cap offsets"
    );

    // The shape's brand byte, relative to the stored `Rc` word.
    // SAFETY: reading the 8-byte `Rc<Shape>` word of a live object, in bounds.
    #[allow(unsafe_code)]
    let shape_word = unsafe { *((obj_base + shape_off) as *const usize) };
    let brands_addr = Rc::as_ptr(&obj.shape) as usize + crate::shape::Shape::brands_offset();
    let shape_brands_off = brands_addr.wrapping_sub(shape_word).cast_signed();
    // `extra`: an `Option<Box<_>>` is one nullable pointer word (allocated:
    // the object has spilled slots).
    let extra_off = core::ptr::addr_of!(obj.extra) as usize - obj_base;
    // SAFETY: reading the pointer word of the live `Option<Box<ObjectExtra>>`.
    #[allow(unsafe_code)]
    let extra_word = unsafe { *((obj_base + extra_off) as *const usize) };
    let extra_ref = obj.extra.as_deref().expect("spilled slots live in `extra`");
    assert_eq!(extra_word, core::ptr::addr_of!(*extra_ref) as usize);
    let extra_near_off = core::mem::offset_of!(ObjectExtra, near);
    assert_eq!(
        extra_word + extra_near_off,
        extra_ref.near.as_ptr() as usize
    );
    let extra_rare_off = core::mem::offset_of!(ObjectExtra, rare);
    // SAFETY: reading the rare part's pointer word of the live `ObjectExtra`.
    #[allow(unsafe_code)]
    let rare_word = unsafe { *((extra_word + extra_rare_off) as *const usize) };
    let rare_ref = extra_ref
        .rare
        .as_deref()
        .expect("far spilled slots live in `rare`");
    assert_eq!(rare_word, core::ptr::addr_of!(*rare_ref) as usize);
    let rare_far_ptr_off = core::mem::offset_of!(Rare, far) + vec_ptr_off;
    // SAFETY: reading the far spill Vec's pointer word of the live `Rare`.
    #[allow(unsafe_code)]
    let far_word = unsafe { *((rare_word + rare_far_ptr_off) as *const usize) };
    assert_eq!(far_word, rare_ref.far.as_ptr() as usize);
    // SAFETY: reading the far spill Vec's length and capacity words of the
    // live `Rare`.
    #[allow(unsafe_code)]
    let (far_len, far_cap) = unsafe {
        let far = rare_word + core::mem::offset_of!(Rare, far);
        (
            *((far + vec_len_off) as *const usize),
            *((far + vec_cap_off) as *const usize),
        )
    };
    assert_eq!(
        (far_len, far_cap),
        (rare_ref.far.len(), rare_ref.far.capacity())
    );
    // Each spilled value where the offsets say it is.
    for i in INLINE_SLOTS..count {
        let j = i - INLINE_SLOTS;
        let at = if j < SPILL_NEAR {
            extra_word + extra_near_off + 8 * j
        } else {
            far_word + 8 * (j - SPILL_NEAR)
        };
        // SAFETY: a live spilled value of `obj` (checked against `slot_get`).
        #[allow(unsafe_code)]
        let v = unsafe { *(at as *const NanBox) };
        assert_eq!(v.to_bits(), obj.slot_at(i as u32).to_bits());
    }
    let acc_probe: (Box<str>, NanBox, NanBox) =
        (Box::from("k"), NanBox::undefined(), NanBox::null());
    let acc_getter_off =
        core::ptr::addr_of!(acc_probe.1) as usize - core::ptr::addr_of!(acc_probe) as usize;
    let acc_setter_off =
        core::ptr::addr_of!(acc_probe.2) as usize - core::ptr::addr_of!(acc_probe) as usize;
    // The name's two words: which one is the data pointer, which the length.
    let name_base = core::ptr::addr_of!(acc_probe.0) as usize;
    let name_off = name_base - core::ptr::addr_of!(acc_probe) as usize;
    let (want_name_ptr, want_name_len) = (acc_probe.0.as_ptr() as usize, acc_probe.0.len());
    assert_eq!(
        core::mem::size_of::<Box<str>>(),
        2 * core::mem::size_of::<usize>()
    );
    let (mut acc_name_ptr_off, mut acc_name_len_off) = (usize::MAX, usize::MAX);
    for i in 0..2 {
        // SAFETY: reading the i-th usize-word of a live `Box<str>`, in bounds.
        #[allow(unsafe_code)]
        let w = unsafe { *((name_base + i * core::mem::size_of::<usize>()) as *const usize) };
        if w == want_name_ptr {
            acc_name_ptr_off = name_off + i * core::mem::size_of::<usize>();
        } else if w == want_name_len {
            acc_name_len_off = name_off + i * core::mem::size_of::<usize>();
        }
    }
    assert!(
        acc_name_ptr_off != usize::MAX && acc_name_len_off != usize::MAX,
        "could not derive the accessor name's ptr/len offsets"
    );
    let rare_acc_ptr_off = core::mem::offset_of!(Rare, accessors) + vec_ptr_off;
    let rare_acc_len_off = core::mem::offset_of!(Rare, accessors) + vec_len_off;
    let rare_marks_len_off = [
        core::mem::offset_of!(Rare, readonly) + vec_len_off,
        core::mem::offset_of!(Rare, hidden) + vec_len_off,
        core::mem::offset_of!(Rare, non_configurable) + vec_len_off,
    ];
    let rare_key_order_off = core::mem::offset_of!(Rare, key_order);
    // SAFETY: the (unset) key-order word of the live `Rare`.
    #[allow(unsafe_code)]
    let order_word = unsafe { *((rare_word + rare_key_order_off) as *const usize) };
    assert!(rare_ref.key_order.is_none() && order_word == 0);
    ObjectLayout {
        mode_off,
        shaped_disc,
        shape_off,
        len_off,
        inline_off,
        extra_near_off,
        extra_rare_off,
        rare_far_ptr_off,
        rare_far_len_off: core::mem::offset_of!(Rare, far) + vec_len_off,
        rare_far_cap_off: core::mem::offset_of!(Rare, far) + vec_cap_off,
        vec_ptr_off,
        vec_len_off,
        vec_cap_off,
        jit_flags_off: core::mem::offset_of!(Object, flags),
        proto_off: core::mem::offset_of!(Object, proto),
        epoch_off: core::mem::offset_of!(Object, key_epoch),
        extra_off,
        rare_acc_len_off,
        rare_acc_ptr_off,
        rare_marks_len_off,
        rare_key_order_off,
        rare_other_words_off: [
            core::mem::offset_of!(Rare, dict),
            core::mem::offset_of!(Rare, index),
        ],
        rare_hidden_prefix_off: core::mem::offset_of!(Rare, hidden_prefix),
        extra_class_tag_off: core::mem::offset_of!(ObjectExtra, class_tag),
        acc_stride: core::mem::size_of::<(Box<str>, NanBox, NanBox)>(),
        acc_getter_off,
        acc_setter_off,
        acc_name_ptr_off,
        acc_name_len_off,
        shape_brands_off,
    }
}

/// The fewest own properties a shaped object deleted from (other than its
/// last-added key) has for the delete to turn it into a dictionary rather
/// than rebuild its layout ([`Object::delete`]).
const DELETE_DICT_MIN: u32 = 8;

/// The root of the layout chain `s` grows from.
fn chain_root(s: &Rc<Shape>) -> Rc<Shape> {
    let mut cur = Rc::clone(s);
    while let Some(p) = cur.parent().cloned() {
        cur = p;
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap::Heap;
    use crate::nanbox::Unpacked;

    fn n(x: f64) -> NanBox {
        NanBox::number(x)
    }

    #[test]
    fn every_slot_write_keeps_the_layout_number_record() {
        let root = Shape::root();
        // Adds, in-place writes, slot writes and `with_data`.
        let mut a = Object::new(Rc::clone(&root));
        a.set("x", n(1.0));
        a.set("y", n(f64::NAN));
        a.set("z", n(-0.0));
        let s = Rc::clone(a.shape());
        assert!((0..3).all(|i| !s.may_be_non_number(i)));
        a.set("y", NanBox::undefined());
        assert!(s.may_be_non_number(1) && !s.may_be_non_number(0));
        assert!(a.set_slot(2, NanBox::boolean(true)));
        assert!(s.may_be_non_number(2));
        let t = root.transition("p").transition("q");
        assert!(Object::with_data(Rc::clone(&t), &[n(1.0), n(2.0)]).is_some());
        assert!(!t.may_be_non_number(0) && !t.may_be_non_number(1));
        assert!(Object::with_data(Rc::clone(&t), &[n(1.0), NanBox::null()]).is_some());
        assert!(!t.may_be_non_number(0) && t.may_be_non_number(1));
        // A delete rebuilds the layout from the root: the new one learns
        // the values it takes over.
        let mut b = Object::new(Rc::clone(&root));
        b.set("u", n(1.0));
        b.set("v", NanBox::null());
        b.set("w", n(3.0));
        b.delete(Rc::clone(&root), "u");
        assert!(b.shape().may_be_non_number(0) && !b.shape().may_be_non_number(1));
    }

    #[test]
    fn attribute_index_mirrors_the_lists() {
        let mut o = Object::new(Shape::root());
        let mut keys = Vec::new();
        for i in 0..300 {
            let k = alloc::format!("k{i}");
            o.set(&k, n(i as f64));
            keys.push(k);
        }
        for (i, k) in keys.iter().enumerate() {
            if i % 2 == 0 {
                o.set_hidden(k);
            }
            if i % 3 == 0 {
                o.set_readonly(k);
            }
            if i % 5 == 0 {
                o.set_non_configurable(k);
            }
        }
        for i in 0..30 {
            o.define_accessor(&alloc::format!("a{i}"), n(i as f64), NanBox::undefined());
        }
        assert!(o.ex().index.is_some());
        // Remove a scattering, then check every query against the lists.
        for (i, k) in keys.iter().enumerate() {
            if i % 4 == 0 {
                o.clear_hidden(k);
                o.clear_readonly(k);
            }
        }
        for i in (0..30).step_by(7) {
            o.clear_accessor(&alloc::format!("a{i}"));
        }
        o.delete(Shape::root(), "k9");
        o.define_accessor("k9", n(9.0), NanBox::undefined());
        let x = o.ex();
        for k in keys
            .iter()
            .cloned()
            .chain((0..30).map(|i| alloc::format!("a{i}")))
        {
            let scan = |l: &Vec<Box<str>>| l.iter().any(|e| e.as_ref() == k);
            assert_eq!(o.is_hidden(&k), scan(&x.hidden), "{k}");
            assert_eq!(o.is_readonly(&k), scan(&x.readonly), "{k}");
            assert_eq!(o.is_non_configurable(&k), scan(&x.non_configurable), "{k}");
            let pos = x.accessors.iter().position(|(a, _, _)| a.as_ref() == k);
            assert_eq!(o.accessor_index(&k), pos, "{k}");
        }
        let all = o.all_keys();
        assert_eq!(all.len(), 300 + 30 - 5);
        assert_eq!(all.last(), Some(&"k9"));
        assert!(!o.enumerable_keys().contains(&"k2"));
        assert!(o.enumerable_keys().contains(&"k4"));
    }

    #[test]
    fn implied_ctor_attrs_hold_until_changed() {
        let root = Shape::root();
        let layout = Shape::implied_ctor_layout(&root.add("prototype"), "\u{0}m");
        assert!(layout.has_implied_ctor_attrs() && !layout.has_implied_fn_attrs());
        let fresh =
            || Object::with_implied_ctor_attrs(Rc::clone(&layout), [n(1.0), n(2.0)], None).unwrap();
        let o = fresh();
        assert_eq!(o.keys(), ["prototype", "\u{0}m"]);
        assert!(o.is_hidden("prototype") && o.is_hidden("\u{0}m"));
        assert!(o.is_non_configurable("prototype") && !o.is_non_configurable("\u{0}m"));
        assert!(!o.is_readonly("prototype") && !o.non_configurable_is_empty());
        assert!(o.enumerable_keys().is_empty() && !o.keys_follow_shape() && !o.is_plain_shaped());
        // A write to the writable `prototype` is a store.
        let mut w = fresh();
        w.set("prototype", n(3.0));
        assert!(matches!(w.get("prototype").unwrap().unpack(), Unpacked::Number(x) if x == 3.0));
        assert!(w.shape().has_implied_ctor_attrs());
        // A new key moves to the ordinary layout, marks written out.
        let mut a = fresh();
        a.set("x", n(4.0));
        assert!(!a.shape().has_implied_attrs());
        assert_eq!(a.keys(), ["prototype", "\u{0}m", "x"]);
        assert!(a.is_hidden("prototype") && a.is_hidden("\u{0}m") && !a.is_hidden("x"));
        assert!(a.is_non_configurable("prototype") && !a.is_non_configurable("x"));
        assert_eq!(a.enumerable_keys(), ["x"]);
        // Clearing the implied non-configurable mark keeps the hidden ones.
        let mut c = fresh();
        c.clear_non_configurable("prototype");
        assert!(!c.is_non_configurable("prototype") && c.is_hidden("prototype"));
        assert!(!c.shape().has_implied_attrs() && c.non_configurable_is_empty());
        // Clearing a hidden mark keeps the other one and the non-configurable mark.
        let mut h = fresh();
        h.clear_hidden("prototype");
        assert!(!h.is_hidden("prototype") && h.is_hidden("\u{0}m"));
        assert!(h.is_non_configurable("prototype"));
        // A one-key `constructor` layout: hidden, configurable.
        let ctor = Shape::implied_ctor_layout(&root, "constructor");
        let mut p = Object::with_implied_ctor_attrs(ctor, [n(5.0)], None).unwrap();
        assert!(p.is_hidden("constructor") && !p.is_non_configurable("constructor"));
        assert!(p.non_configurable_is_empty());
        p.set("m", n(6.0));
        assert_eq!(p.enumerable_keys(), ["m"]);
        assert!(p.is_hidden("constructor"));
    }

    #[test]
    fn builtin_fn_props_imply_their_marks_until_changed() {
        let root = Shape::root();
        let layout = Shape::builtin_fn_layout(&root);
        let mut o = Object::builtin_fn_props(Rc::clone(&layout), n(2.0), n(7.0));
        assert_eq!(o.keys(), ["length", "name"]);
        assert!(o.is_hidden("length") && o.is_readonly("name"));
        assert!(!o.is_non_configurable("name"));
        assert!(o.enumerable_keys().is_empty());
        assert!(!o.keys_follow_shape());
        // A write to a non-writable property is ignored.
        o.set("name", n(1.0));
        assert!(matches!(o.get("name").unwrap().unpack(), Unpacked::Number(x) if x == 7.0));
        // A new key moves the object to the ordinary layout, marks kept.
        o.set("prototype", n(3.0));
        assert!(!o.shape().has_implied_fn_attrs());
        assert_eq!(o.keys(), ["length", "name", "prototype"]);
        assert!(o.is_hidden("length") && o.is_hidden("name") && !o.is_hidden("prototype"));
        assert!(o.is_readonly("length") && o.is_readonly("name") && !o.is_readonly("prototype"));
        // The ordinary twin is the plain `+length +name` layout.
        let plain = root.add("length").add("name");
        assert!(Rc::ptr_eq(o.shape().parent().unwrap(), &plain));
        // Clearing a mark on a fresh one keeps the other.
        let mut p = Object::builtin_fn_props(layout, n(0.0), n(5.0));
        p.clear_readonly("name");
        assert!(!p.is_readonly("name") && p.is_readonly("length"));
        assert!(p.is_hidden("name"));
        p.set("name", n(6.0));
        assert!(matches!(p.get("name").unwrap().unpack(), Unpacked::Number(x) if x == 6.0));
    }

    #[test]
    fn hidden_prefix_marks_keys_added_then_hidden() {
        let root = Shape::root();
        let mut o = Object::new(Rc::clone(&root));
        for k in ["a", "b", "c"] {
            o.set(k, n(1.0));
            o.set_hidden(k);
        }
        o.set("d", n(1.0));
        assert_eq!(o.ex().hidden_prefix, 3);
        assert!(o.ex().hidden.is_empty());
        assert_eq!(o.enumerable_keys(), ["d"]);
        assert!(o.is_hidden("b") && !o.is_hidden("d") && !o.is_hidden("zz"));
        // Out of order: listed.
        o.set("e", n(1.0));
        o.set_hidden("d");
        assert_eq!(o.ex().hidden_prefix, 3);
        assert_eq!(o.enumerable_keys(), ["e"]);
        // Clearing one prefix mark writes the prefix out.
        o.clear_hidden("b");
        assert_eq!(o.ex().hidden_prefix, 0);
        assert_eq!(o.enumerable_keys(), ["b", "e"]);
        // A delete renumbers slots, so the prefix is written out first.
        let mut q = Object::new(Rc::clone(&root));
        for k in ["x", "y", "z"] {
            q.set(k, n(1.0));
            q.set_hidden(k);
        }
        q.set("w", n(1.0));
        assert!(q.delete(Rc::clone(&root), "x"));
        assert_eq!(q.enumerable_keys(), ["w"]);
        assert!(q.is_hidden("y") && q.is_hidden("z"));
        q.set("x", n(2.0));
        assert_eq!(q.enumerable_keys(), ["w", "x"]);
    }

    #[test]
    fn set_get_and_update() {
        let mut o = Object::new(Shape::root());
        assert!(o.is_empty());
        o.set("x", n(1.0));
        o.set("y", n(2.0));
        assert_eq!(o.len(), 2);
        assert_eq!(o.get("x").unwrap().unpack(), Unpacked::Number(1.0));
        assert_eq!(o.get("y").unwrap().unpack(), Unpacked::Number(2.0));
        assert_eq!(o.get("z"), None);
        // Updating an existing property keeps the shape and reuses the slot.
        let shape_before = Rc::clone(o.shape());
        o.set("x", n(9.0));
        assert!(Rc::ptr_eq(o.shape(), &shape_before));
        assert_eq!(o.get("x").unwrap().unpack(), Unpacked::Number(9.0));
        assert_eq!(o.len(), 2);
        assert_eq!(o.keys(), ["x", "y"]);
    }

    #[test]
    fn same_structure_objects_share_a_shape() {
        let root = Shape::root();
        let mut a = Object::new(Rc::clone(&root));
        let mut b = Object::new(Rc::clone(&root));
        a.set("p", n(1.0));
        a.set("q", n(2.0));
        b.set("p", n(10.0));
        b.set("q", n(20.0));
        // Distinct values, one shared hidden class.
        assert!(Rc::ptr_eq(a.shape(), b.shape()));
        assert_eq!(a.get("p").unwrap().unpack(), Unpacked::Number(1.0));
        assert_eq!(b.get("p").unwrap().unpack(), Unpacked::Number(10.0));
    }

    #[test]
    fn inline_slots_keep_the_object_small() {
        // Four inline values and the header fill one 64-byte line, and a heap
        // cell is no larger than an object (it uses the mode byte's niche).
        assert_eq!(core::mem::size_of::<Object>(), 64);
        assert_eq!(
            core::mem::size_of::<crate::cell::Cell>(),
            core::mem::size_of::<Object>()
        );
    }

    #[test]
    fn near_spill_needs_no_rare_part_and_far_values_live_in_it() {
        let root = Shape::root();
        let mut o = Object::new(Rc::clone(&root));
        for i in 0..FAR_FROM {
            o.set(&alloc::format!("k{i}"), n(i as f64));
        }
        // Up to the near spill: the lean part alone.
        let x = o.extra.as_deref().expect("spilled values live in `extra`");
        assert!(x.rare.is_none() && x.only_spill());
        assert_eq!(o.spilled(), SPILL_NEAR);
        // One more: the far spill, in the rare part, which still counts as
        // holding only slot values.
        o.set("far", n(99.0));
        let x = o.extra.as_deref().expect("part");
        assert_eq!(x.rare.as_deref().map(|r| r.far.len()), Some(1));
        assert!(o.is_plain_shaped());
        assert_eq!(o.get("far").map(NanBox::to_bits), Some(n(99.0).to_bits()));
        assert_eq!(o.slots_iter().count(), FAR_FROM + 1);
        // Dropping the far value again (deleting the last key) frees the
        // emptied rare part.
        o.delete(root, "far");
        assert!(o.extra.as_deref().is_some_and(|x| x.rare.is_none()));
        for i in 0..FAR_FROM {
            let k = alloc::format!("k{i}");
            assert_eq!(o.get(&k).map(NanBox::to_bits), Some(n(i as f64).to_bits()));
        }
        // A pooled part comes back fresh.
        let mut pool = ExtraPool::default();
        o.set_class_tag(7);
        o.release(&mut pool);
        assert_eq!(pool.len(), 1);
        let back = pool.boxes.pop().expect("pooled");
        assert!(back.rare.is_none() && back.class_tag == NO_CLASS_TAG);
    }

    #[test]
    fn values_spill_past_the_inline_room_and_survive_deletes() {
        let mut o = Object::new(Shape::root());
        let keys = ["a", "b", "c", "d", "e", "f", "g"];
        for (i, k) in keys.iter().enumerate() {
            o.set(k, n(i as f64));
        }
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(o.get(k), Some(n(i as f64)));
        }
        assert_eq!(o.slot_count(), keys.len());
        // Deleting an inline key moves a spilled value inline.
        assert!(o.delete(Shape::root(), "b"));
        for (i, k) in keys.iter().enumerate().filter(|(_, k)| **k != "b") {
            assert_eq!(o.get(k), Some(n(i as f64)));
        }
        assert_eq!(o.get("b"), None);
        assert_eq!(o.slot_count(), keys.len() - 1);
        o.set("e", n(40.0));
        assert_eq!(o.get("e"), Some(n(40.0)));
        // The dictionary form keeps every value.
        o.convert_to_dict();
        assert_eq!(o.get("g"), Some(n(6.0)));
        assert_eq!(o.get("e"), Some(n(40.0)));
    }

    #[test]
    fn mixed_value_kinds_in_slots() {
        let mut o = Object::new(Shape::root());
        o.set("a", NanBox::number(3.5));
        o.set("b", NanBox::boolean(true));
        o.set("c", NanBox::null());
        o.set("d", NanBox::handle(42));
        assert_eq!(o.get("a").unwrap().unpack(), Unpacked::Number(3.5));
        assert_eq!(o.get("b").unwrap().unpack(), Unpacked::Bool(true));
        assert_eq!(o.get("c").unwrap().unpack(), Unpacked::Null);
        assert_eq!(o.get("d").unwrap().unpack(), Unpacked::Handle(42));
    }

    #[test]
    fn objects_live_in_the_heap_and_reference_each_other() {
        // An object graph: `parent.child` holds a handle to another object in
        // the same heap — the value representation the GC will manage.
        let root = Shape::root();
        let mut heap: Heap<Object> = Heap::new();

        let mut child = Object::new(Rc::clone(&root));
        child.set("value", n(7.0));
        let child_handle = heap.alloc(child);

        let mut parent = Object::new(Rc::clone(&root));
        parent.set("child", NanBox::handle(child_handle.to_raw()));
        let parent_handle = heap.alloc(parent);

        // Walk parent -> child by resolving the handle stored in the slot.
        let parent_ref = heap.get(parent_handle).unwrap();
        let raw = parent_ref.get("child").unwrap().as_handle().unwrap();
        let resolved = crate::heap::Handle::from_raw(raw);
        let child_ref = heap.get(resolved).unwrap();
        assert_eq!(
            child_ref.get("value").unwrap().unpack(),
            Unpacked::Number(7.0)
        );
    }

    /// Adds `key=value` the way the realm does: convert-if-needed, then set.
    fn add(o: &mut Object, key: &str, value: NanBox, threshold: usize) {
        o.maybe_convert_to_dict(key, threshold);
        o.set(key, value);
    }

    /// `delete` leaves a tombstone in `Dict.order` so that it need not scan it
    /// (deleting n keys was O(n²)). Enumeration must still report each live key
    /// exactly once, at the position of its *last* insertion — a
    /// deleted-then-re-added property is chronologically new — and `order` must
    /// not grow without bound under churn.
    #[test]
    fn dictionary_delete_keeps_enumeration_order_and_is_bounded() {
        let threshold = 4;
        let mut o = Object::new(Shape::root());
        for i in 0..10 {
            add(&mut o, &alloc::format!("k{i}"), n(f64::from(i)), threshold);
        }
        assert_eq!(o.len(), 10);

        // A delete removes the key from enumeration and from the count.
        o.delete(Shape::root(), "k3");
        assert_eq!(o.len(), 9);
        assert!(!o.keys().contains(&"k3"));

        // Re-adding puts it back at the END, and exactly once.
        add(&mut o, "k3", n(99.0), threshold);
        assert_eq!(o.len(), 10);
        assert_eq!(*o.keys().last().unwrap(), "k3");
        assert_eq!(o.keys().iter().filter(|k| **k == "k3").count(), 1);
        assert_eq!(o.get("k3").unwrap().unpack(), Unpacked::Number(99.0));

        // Heavy churn on one key: order stays correct and `order` stays bounded
        // (compaction), rather than accumulating one stale entry per delete.
        for r in 0..500 {
            o.delete(Shape::root(), "k0");
            add(&mut o, "k0", n(f64::from(r)), threshold);
        }
        assert_eq!(o.len(), 10);
        assert_eq!(o.keys().iter().filter(|k| **k == "k0").count(), 1);
        assert_eq!(*o.keys().last().unwrap(), "k0");
        assert_eq!(o.keys().len(), 10);
        if o.is_dict() {
            assert!(
                o.dict().order.len() <= 2 * 10 + 16,
                "tombstones were never compacted"
            );
        }
        // Compaction renumbered every survivor: each still deletes cleanly.
        assert_eq!(
            o.keys(),
            ["k1", "k2", "k4", "k5", "k6", "k7", "k8", "k9", "k3", "k0"]
        );

        // Deleting everything leaves an empty, self-consistent object.
        for i in 0..10 {
            o.delete(Shape::root(), &alloc::format!("k{i}"));
        }
        assert_eq!(o.len(), 0);
        assert!(o.keys().is_empty());
        assert!(o.is_empty());
    }

    /// The collector's symbol-key scan sees exactly the `\0sym:` keys, data
    /// and accessor, in both storage modes.
    #[test]
    fn symbol_key_scan_finds_only_symbol_keys() {
        for threshold in [2, 64] {
            let mut o = Object::new(Shape::root());
            for k in [
                "a",
                "\u{0}sym:7",
                "\u{0}hidden",
                "z",
                "\u{0}sym:3",
                "\u{1}x",
            ] {
                add(&mut o, k, n(1.0), threshold);
            }
            o.define_accessor("\u{0}sym:9", NanBox::undefined(), NanBox::undefined());
            let mut seen = Vec::new();
            o.for_each_symbol_key(|k| seen.push(alloc::string::String::from(k)));
            seen.sort();
            assert_eq!(seen, ["\u{0}sym:3", "\u{0}sym:7", "\u{0}sym:9"]);
        }
    }

    #[test]
    fn converts_to_dictionary_past_threshold_and_preserves_semantics() {
        // Threshold 4: the 5th distinct key triggers conversion.
        let mut o = Object::new(Shape::root());
        let threshold = 4;
        for i in 0..4 {
            add(&mut o, &alloc::format!("k{i}"), n(f64::from(i)), threshold);
        }
        // Still shaped: the shape resolves a real key.
        assert_eq!(o.shape().lookup("k0"), Some(0));
        assert_eq!(o.len(), 4);

        // The 5th add converts to dictionary mode.
        add(&mut o, "k4", n(4.0), threshold);
        assert_eq!(o.len(), 5);
        // In dictionary mode the sentinel shape resolves nothing (ICs miss).
        assert_eq!(o.shape().lookup("k0"), None);
        assert_eq!(o.shape().lookup("k4"), None);

        // Keep adding well past the threshold.
        for i in 5..300 {
            add(&mut o, &alloc::format!("k{i}"), n(f64::from(i)), threshold);
        }
        assert_eq!(o.len(), 300);

        // get across the conversion boundary.
        assert_eq!(o.get("k0").unwrap().unpack(), Unpacked::Number(0.0));
        assert_eq!(o.get("k3").unwrap().unpack(), Unpacked::Number(3.0));
        assert_eq!(o.get("k150").unwrap().unpack(), Unpacked::Number(150.0));
        assert_eq!(o.get("k299").unwrap().unpack(), Unpacked::Number(299.0));
        assert_eq!(o.get("nope"), None);

        // Insertion order is preserved across the boundary.
        let keys = o.keys();
        assert_eq!(keys.len(), 300);
        assert_eq!(keys[0], "k0");
        assert_eq!(keys[299], "k299");
        assert!(o.contains("k200"));
        assert!(o.has_own_key("k200"));

        // Update-in-place in dictionary mode.
        add(&mut o, "k150", n(-1.0), threshold);
        assert_eq!(o.len(), 300, "updating an existing key does not grow");
        assert_eq!(o.get("k150").unwrap().unpack(), Unpacked::Number(-1.0));

        // Delete in dictionary mode.
        assert!(o.delete(Shape::root(), "k0"));
        assert_eq!(o.get("k0"), None);
        assert_eq!(o.len(), 299);
        assert_eq!(o.keys()[0], "k1");
        // Deleting an absent key is a no-op (returns false).
        assert!(!o.delete(Shape::root(), "k0"));
    }

    #[test]
    fn dictionary_ordered_keys_put_integer_indices_first() {
        // Mirror the `{b, 2, 1, a}` example but force dictionary mode with a low
        // threshold so the integer-index ordering is exercised in the dict path.
        let mut o = Object::new(Shape::root());
        let threshold = 0; // convert on the very first add
        add(&mut o, "b", n(1.0), threshold);
        add(&mut o, "2", n(1.0), threshold);
        add(&mut o, "1", n(1.0), threshold);
        add(&mut o, "a", n(1.0), threshold);
        // Confirm we are in dictionary mode.
        assert_eq!(o.shape().lookup("b"), None);
        // [[OwnPropertyKeys]] order: ascending integer indices, then strings in
        // insertion order.
        assert_eq!(o.ordered_keys(), ["1", "2", "b", "a"]);
        assert_eq!(o.enumerable_keys(), ["1", "2", "b", "a"]);
        // Raw insertion order is unchanged.
        assert_eq!(o.keys(), ["b", "2", "1", "a"]);
    }

    #[test]
    fn dictionary_traces_handle_values() {
        // GC must trace handle values stored in a dictionary-mode object.
        let mut o = Object::new(Shape::root());
        let threshold = 0;
        add(&mut o, "h1", NanBox::handle(7), threshold);
        add(&mut o, "n", n(1.0), threshold);
        add(&mut o, "h2", NanBox::handle(9), threshold);
        let mut seen: Vec<u64> = Vec::new();
        o.trace_handles(|h| seen.push(h.to_raw()));
        seen.sort_unstable();
        assert_eq!(seen, [7, 9]);
    }
}
