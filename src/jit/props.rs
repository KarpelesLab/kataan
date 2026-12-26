//! The generic tier's inline property paths' access to the heap
//! (`ROADMAP.md` §2.1).
//!
//! The inline property get/set paths address an object through the heap's slot
//! array. Rather than calling a helper for the array's base and length on every
//! access, compiled code reads them where they live — the `Realm` the context's
//! `realm` box points at, then the heap's slot `Vec` — so they are always
//! current: a helper that allocated (and so maybe reallocated the array) since
//! the last access is no hazard, because nothing is cached across it.
//!
//! The receiver qualification the helper did is folded into the object
//! itself: an object whose reads or writes must reach the host carries
//! [`crate::object::Object::jit_flags`] bits, tested inline, and a primitive
//! wrapper's shape carries its brand bit. Every offset here is probed on live
//! values (see [`PropsLayout::new`]), never assumed.

use super::call_seq::{cc, r};
use super::{JitLayout, Label, X64Assembler};
use crate::shape::Shape;
use alloc::rc::Rc;

/// `(bits & HANDLE_TAG) == HANDLE_TAG` iff `bits` is a heap handle.
const HANDLE_TAG: u64 = 0xfffc_0000_0000_0000;

/// The byte offsets the inline property paths add to
/// [`super::JitLayout`] (all derived at run time).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PropsLayout {
    /// Slot-relative offset of the object's flags byte (the `JIT_FLAG_*` and
    /// integrity bits).
    pub off_jit_flags: i32,
    /// Slot-relative offset of the object's raw `proto` word.
    pub off_proto: i32,
    /// Slot-relative offset of the object's `key_epoch: u32`.
    pub off_epoch: i32,
    /// Slot-relative offset of the object's `extra` pointer (null for none).
    pub off_extra: i32,
    /// `ObjectExtra`-relative offset of its rare part's pointer word (null
    /// for none).
    pub extra_rare: i32,
    /// Rare-part-relative offset of the accessor list's length word.
    pub rare_acc_len: i32,
    /// Rare-part-relative offset of the accessor list's data pointer.
    pub rare_acc_ptr: i32,
    /// Rare-part-relative offsets of the attribute-mark lists' length
    /// words.
    pub rare_marks_len: [i32; 3],
    /// Rare-part-relative offset of the key-order log's word (null for
    /// none).
    pub rare_key_order: i32,
    /// Rare-part-relative offsets of the dictionary's and the attribute
    /// index's words and the hidden-prefix count (see
    /// `ObjectLayout::rare_other_words_off`).
    pub rare_other_words: [i32; 2],
    pub rare_hidden_prefix: i32,
    /// `ObjectExtra`-relative offset of the class tag (`u32`).
    pub extra_class_tag: i32,
    /// The size of one accessor entry.
    pub acc_stride: i32,
    /// Entry-relative offset of an accessor's getter.
    pub acc_getter: i32,
    /// Entry-relative offset of an accessor's setter.
    pub acc_setter: i32,
    /// Entry-relative offsets of an accessor's name's data pointer and
    /// length words.
    pub acc_name_ptr: i32,
    pub acc_name_len: i32,
    /// Shape-word-relative offset of the shape's brand byte.
    pub shape_brands: i32,
    /// Shape-word-relative offset of the shape's may-be-non-Number slot
    /// mask (`Shape::may_be_non_number`, a `u64`).
    pub shape_any: i32,
    /// Shape-word-relative offset of the shape's one-key ancestor word
    /// (`Shape::first`).
    pub shape_first: i32,
    /// `Realm`-relative offset of the heap slot array's data pointer.
    pub heap_ptr: i32,
    /// `Realm`-relative offset of the heap slot array's length.
    pub heap_len: i32,
    /// `Realm`-relative offset of the "incremental marking is running" flag.
    pub marking: i32,
    /// Slot-relative offset of the slot's `age` (collections survived).
    pub off_slot_age: i32,
    /// The slot's remembered-set state (`heap::Slot::dirty`) and its scan
    /// position.
    pub off_slot_dirty: i32,
    pub off_slot_scan_lo: i32,
    pub off_slot_scan_hi: i32,
    /// The `Cell::VmFunction` discriminant byte.
    pub vmfn_disc: u8,
    /// The `Cell::Box` discriminant byte.
    pub box_disc: u8,
    /// Slot-relative offset of a binding cell's value.
    pub off_box_val: i32,
    /// The `Cell::Native` discriminant byte.
    pub native_disc: u8,
    /// Slot-relative offset of a built-in native function's `u16` id.
    pub off_native_id: i32,
    /// Slot-relative offset of a VM function's `func: u32`.
    pub off_vmfn_func: i32,
    /// Slot-relative offset of a VM function's `owes_proto: bool`.
    pub off_vmfn_owes_proto: i32,
    /// Slot-relative offset of a VM function's `realm: u8`.
    pub off_vmfn_realm: i32,
    /// `Realm`-relative offset of `Realm::jit_vmfn_realm`, what compiled
    /// code's inline closure allocation writes there.
    pub vmfn_realm: i32,
    /// `Realm`-relative offsets of the owing closures list's data pointer,
    /// length and capacity (`Realm::jit_owed_offsets`).
    pub owed_ptr: i32,
    pub owed_len: i32,
    pub owed_cap: i32,
    /// Slot-relative offset of a VM function's captures `Vec` data pointer
    /// (its captures when `off_vmfn_caps_inline_len` holds `ARRAY_ON_HEAP`).
    pub off_vmfn_caps_ptr: i32,
    /// Slot-relative offset of that `Vec`'s length.
    pub off_vmfn_caps_len: i32,
    /// Slot-relative offset of a VM function's inline capture count byte
    /// (`ARRAY_ON_HEAP`: the captures are in the `Vec`).
    pub off_vmfn_caps_inline_len: i32,
    /// Slot-relative offset of a VM function's inline captures.
    pub off_vmfn_caps_inline: i32,
    /// Slot-relative offset of a VM function's captures `Vec` (its words).
    pub off_vmfn_caps_vec: i32,
    /// Shape-word-relative offset of the shape's `parent` word.
    pub shape_parent: i32,
    /// Shape-word-relative offset of the shape `Rc`'s strong count.
    pub rc_strong: i32,
    /// `Realm`-relative offset of `object_dictionary_threshold`.
    pub dict_threshold: i32,
    /// `Realm`-relative offset of `max_array_len`.
    pub max_array_len: i32,
    /// `Realm`-relative offset of the "an array prototype has an index
    /// accessor" flag (a `bool`), which an inline `push` requires clear.
    pub proto_index_dirty: i32,
    /// `Realm`-relative offsets of the heap's free-list data pointer and
    /// length and its allocations-since-collection count, which also counts
    /// the allocation as live (inline object allocation, `p_alloc_object`).
    pub free_ptr: i32,
    /// See `free_ptr`.
    pub free_len: i32,
    /// See `free_ptr`.
    pub heap_allocs: i32,
    /// `Realm`-relative offsets of the heap's `extra`-part pool's data
    /// pointer and length (`crate::object::ExtraPool`; an inline add's
    /// first spilled slot, `p_add_commit`).
    pub pool_ptr: i32,
    /// See `pool_ptr`.
    pub pool_len: i32,
    /// `Realm`-relative offsets of the heap's rare-part pool's data pointer
    /// and length (`crate::object::ExtraPool::jit_rare_offsets`; a far
    /// add's rare part, [`FarAdd`]).
    pub rare_pool_ptr: i32,
    /// See `rare_pool_ptr`.
    pub rare_pool_len: i32,
    /// `Realm`-relative offset of `jit_array_proto_default` (`bool`): inline
    /// array allocation requires it set (`p_alloc_array`).
    pub array_proto_default: i32,
    /// `Realm`-relative offsets of the running realm's tags for arrays and
    /// collections (`Realm::jit_array_tag`, `Realm::jit_coll_tag`, bytes):
    /// what a new array's `[[Prototype]]` record is, and what an array's or
    /// a collection's must be for a proof made in the running realm to hold
    /// for it.
    pub array_tag: i32,
    /// See `array_tag`.
    pub coll_tag: i32,
    /// `Realm`-relative offset of the root shape's `Rc` word.
    pub root_shape: i32,
    /// `Realm`-relative offset of the default object prototype's raw `proto`
    /// word (`Op::NewObject`'s `[[Prototype]]`).
    pub default_proto: i32,
}

impl PropsLayout {
    /// The offsets, given the slot-relative base of an object (`obj_base`) and
    /// the object probe.
    pub(crate) fn new(
        slot: &crate::heap::SlotLayout,
        cell_base: usize,
        obj_base: usize,
        obj: &crate::object::ObjectLayout,
    ) -> Self {
        let i = |v: usize| i32::try_from(v).expect("jit layout offset fits in i32");
        let (heap_ptr, heap_len) = crate::realm::Realm::jit_heap_offsets();
        let (vmfn_disc, func_off, caps_off, owes_off, realm_off) =
            crate::cell::jit_vm_function_layout();
        let (caps_vec, caps_inline_len, caps_inline) = crate::cell::jit_captures_offsets();
        let (native_disc, native_id_off) = crate::cell::jit_native_layout();
        let (box_disc, box_val_off) = crate::cell::jit_box_layout();
        let (shape_parent, rc_strong) = shape_word_offsets();
        let (alloc, root_shape, default_proto) = crate::realm::Realm::jit_alloc_offsets();
        let (owed_ptr, owed_len, owed_cap) = crate::realm::Realm::jit_owed_offsets();
        Self {
            owed_ptr: i(owed_ptr),
            owed_len: i(owed_len),
            owed_cap: i(owed_cap),
            default_proto: i(default_proto),
            free_ptr: i(alloc.free_ptr),
            free_len: i(alloc.free_len),
            heap_allocs: i(alloc.allocs_since_gc),
            pool_ptr: i(alloc.pool_ptr),
            pool_len: i(alloc.pool_len),
            rare_pool_ptr: i(alloc.rare_pool_ptr),
            rare_pool_len: i(alloc.rare_pool_len),
            array_proto_default: i(crate::realm::Realm::jit_array_proto_default_offset()),
            array_tag: i(crate::realm::Realm::jit_array_tag_offset()),
            coll_tag: i(crate::realm::Realm::jit_coll_tag_offset()),
            root_shape: i(root_shape),
            shape_parent,
            rc_strong,
            dict_threshold: i(core::mem::offset_of!(crate::realm::Realm, limits)
                + core::mem::offset_of!(crate::limits::Limits, object_dictionary_threshold)),
            max_array_len: i(core::mem::offset_of!(crate::realm::Realm, limits)
                + core::mem::offset_of!(crate::limits::Limits, max_array_len)),
            marking: i(crate::realm::Realm::jit_marking_offset()),
            proto_index_dirty: i(crate::realm::Realm::jit_proto_index_dirty_offset()),
            off_slot_age: i(slot.age_off),
            off_slot_dirty: i(slot.dirty_off),
            off_slot_scan_lo: i(slot.scan_lo_off),
            off_slot_scan_hi: i(slot.scan_hi_off),
            vmfn_disc,
            native_disc,
            off_native_id: i(cell_base + native_id_off),
            box_disc,
            off_box_val: i(cell_base + box_val_off),
            off_vmfn_func: i(cell_base + func_off),
            off_vmfn_owes_proto: i(cell_base + owes_off),
            off_vmfn_realm: i(cell_base + realm_off),
            vmfn_realm: i(crate::realm::Realm::jit_vmfn_realm_offset()),
            off_vmfn_caps_ptr: i(cell_base + caps_off + caps_vec + obj.vec_ptr_off),
            off_vmfn_caps_len: i(cell_base + caps_off + caps_vec + obj.vec_len_off),
            off_vmfn_caps_inline_len: i(cell_base + caps_off + caps_inline_len),
            off_vmfn_caps_inline: i(cell_base + caps_off + caps_inline),
            off_vmfn_caps_vec: i(cell_base + caps_off + caps_vec),
            off_jit_flags: i(obj_base + obj.jit_flags_off),
            off_proto: i(obj_base + obj.proto_off),
            off_epoch: i(obj_base + obj.epoch_off),
            off_extra: i(obj_base + obj.extra_off),
            extra_rare: i(obj.extra_rare_off),
            rare_acc_len: i(obj.rare_acc_len_off),
            rare_acc_ptr: i(obj.rare_acc_ptr_off),
            rare_marks_len: obj.rare_marks_len_off.map(i),
            rare_key_order: i(obj.rare_key_order_off),
            rare_other_words: obj.rare_other_words_off.map(i),
            rare_hidden_prefix: i(obj.rare_hidden_prefix_off),
            extra_class_tag: i(obj.extra_class_tag_off),
            acc_stride: i(obj.acc_stride),
            acc_getter: i(obj.acc_getter_off),
            acc_setter: i(obj.acc_setter_off),
            acc_name_ptr: i(obj.acc_name_ptr_off),
            acc_name_len: i(obj.acc_name_len_off),
            shape_brands: i32::try_from(obj.shape_brands_off)
                .expect("jit layout offset fits in i32"),
            // (Both relative to the same `Shape`.)
            shape_any: i32::try_from(
                obj.shape_brands_off - Shape::brands_offset().cast_signed()
                    + Shape::any_offset().cast_signed(),
            )
            .expect("jit layout offset fits in i32"),
            shape_first: i32::try_from(
                obj.shape_brands_off - Shape::brands_offset().cast_signed()
                    + Shape::first_offset().cast_signed(),
            )
            .expect("jit layout offset fits in i32"),
            heap_ptr: i(heap_ptr),
            heap_len: i(heap_len),
        }
    }
}

/// The offsets, from a shape `Rc`'s stored word (what an object's shape
/// field and a cache hold), of the shape's `parent` word and of the `Rc`'s
/// strong count — probed on a live shape: the count is the word of the
/// `Rc`'s box that follows `Rc::strong_count` as clones come and go.
#[allow(unsafe_code)]
fn shape_word_offsets() -> (i32, i32) {
    let i = |v: isize| i32::try_from(v).expect("jit layout offset fits in i32");
    let root = Shape::root();
    let child = root.add("k");
    // SAFETY: an `Rc` is one pointer word.
    let word = unsafe { core::ptr::read(core::ptr::addr_of!(child).cast::<usize>()) };
    let parent = i((Rc::as_ptr(&child) as usize + Shape::parent_offset())
        .wrapping_sub(word)
        .cast_signed());
    // SAFETY: the parent word of the live `child`, at the offset just derived.
    let parent_word = unsafe { *((word as isize + parent as isize) as *const usize) };
    assert_eq!(
        parent_word,
        // SAFETY: as above, for `root`.
        unsafe { core::ptr::read(core::ptr::addr_of!(root).cast::<usize>()) }
    );
    // The strong count: the box word (before the value) that tracks clones.
    let value_off = Rc::as_ptr(&child) as usize - word;
    let mut strong = None;
    for off in (0..value_off).step_by(core::mem::size_of::<usize>()) {
        // SAFETY: a word of the live `Rc` box header, before its value.
        let read = || unsafe { *((word + off) as *const usize) };
        let before = read();
        let extra = Rc::clone(&child);
        let after = read();
        drop(extra);
        if before == Rc::strong_count(&child) && after == before + 1 && read() == before {
            strong = Some(off);
            break;
        }
    }
    let strong = strong.expect("could not find the Rc strong count");
    (parent, i(strong.cast_signed()))
}

/// The word an object's shape field (and a cache) holds for `shape`: what
/// compiled code compares a receiver's shape with.
#[allow(unsafe_code)]
pub(crate) fn shape_word(shape: &Rc<Shape>) -> u64 {
    // SAFETY: an `Rc` is one pointer word (see `shape_word_offsets`).
    unsafe { core::ptr::read(core::ptr::addr_of!(*shape).cast::<usize>()) as u64 }
}

/// [`crate::object::JIT_FLAG_EXOTIC`], as compiled code tests it.
pub(crate) const FLAG_EXOTIC: u8 = crate::object::JIT_FLAG_EXOTIC;

/// [`crate::object::JIT_FLAG_WATCHED`], as compiled code tests it.
pub(crate) const FLAG_WATCHED: u8 = crate::object::JIT_FLAG_WATCHED;

/// Whether every object of a recorded chain is (still) watched, so that a
/// validation of it may stamp its entry.
fn levels_watched(realm: &crate::realm::Realm, levels: &[ChainLevel]) -> bool {
    levels.iter().all(|l| {
        realm
            .jit_object(crate::heap::Handle::from_raw(l.handle))
            .is_some_and(|o| o.jit_flags() & FLAG_WATCHED != 0)
    })
}

/// The flags-byte bits that send an in-place property store to the helper:
/// a frozen object, and every generic-JIT flag (exotic, global, tracked
/// prototype, a non-writable property). Not [`FLAG_WATCHED`]: a watched
/// object's existing data properties are plain stores (a value is no part of
/// the layout its watchers validate).
pub(crate) const FLAGS_NO_INLINE_STORE: u8 = crate::object::OBJ_FLAG_FROZEN
    | crate::object::JIT_FLAG_EXOTIC
    | crate::object::JIT_FLAG_NO_INLINE_SET
    | crate::object::JIT_FLAG_READONLY
    | crate::object::JIT_FLAG_GLOBAL;

/// The flags-byte bits that rule out adding a property (beyond those an
/// in-place store's guards test): sealed or non-extensible (a frozen object
/// has both).
const FLAGS_NO_ADD: u8 = crate::object::OBJ_FLAG_SEALED | crate::object::OBJ_FLAG_NON_EXTENSIBLE;

/// The first slot index in an object's far spill array (the slots before it
/// are inline, or in its `extra` part's near spill).
const FAR_FROM: i32 = (crate::object::INLINE_SLOTS + crate::object::SPILL_NEAR) as i32;

/// Which far value an add past the near spill writes
/// ([`X64Assembler::p_far_room`], [`X64Assembler::p_far_take`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum FarIdx {
    /// The one the object's slot count (in `rax`) names: `len - FAR_FROM`.
    Len,
    /// This one, known at compile time.
    Imm(i32),
}

/// Whether compiled code's adds reach past the near spill, into the far
/// spill of the object's rare part, which the first far value takes from
/// the heap's rare-part pool (`KATAAN_JIT_FARADD=0` turns it off, read
/// once per process): without it, an object of more than
/// `INLINE_SLOTS + SPILL_NEAR` properties gets each further one from the
/// helper.
pub(crate) fn far_adds_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FARADD").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// An add site's transition compiled into its code
/// ([`X64Assembler::p_add_baked`]): an object whose shape word is `from`
/// gains the site's key as slot `slot` (inline or in the near spill) and
/// takes the shape whose word is `to` — facts of those immutable shapes,
/// which the owning `JitProto` keeps alive (`to` holds `from`, its parent).
#[derive(Clone, Copy, Debug)]
pub(crate) struct BakedAdd {
    /// The shape word of the objects the add applies to.
    pub from: u64,
    /// The shape word of the result.
    pub to: u64,
    /// The new value's slot (`from`'s length).
    pub slot: u32,
    /// Whether `to` had the slot as Number-only when the add was compiled
    /// in (see `fieldrep`): else no value written there needs a check.
    pub num: bool,
    /// [`Self::num`] for each of `to`'s first 64 slots (bit `k`: slot `k`),
    /// which an add run that ends in `to` checks its values against
    /// ([`X64Assembler::p_add_fresh_run`]).
    pub num_mask: u64,
}

impl BakedAdd {
    /// The add `to`'s last key makes, when it can be compiled in: `to` has a
    /// parent, of which it is exactly one slot longer, and that slot is
    /// inline or in the near spill.
    pub(crate) fn of(to: &Rc<Shape>, slot: u32) -> Option<Self> {
        let from = to.parent()?;
        let ok = from.len() == slot
            && to.len() == slot + 1
            && (slot < FAR_FROM as u32 || far_adds_enabled())
            && !to.is_wrapper()
            && !from.is_wrapper();
        ok.then(|| Self {
            from: shape_word(from),
            to: shape_word(to),
            slot,
            num: !to.may_be_non_number(slot),
            num_mask: (0..to.len().min(64))
                .filter(|&k| !to.may_be_non_number(k))
                .fold(0, |m, k| m | 1 << k),
        })
    }
}

/// Where a slot whose index is known at compile time lives, relative to the
/// object's heap slot in `rcx`.
enum FixedSlot {
    /// At `rcx + d` (inline).
    Inline(i32),
    /// At `d` into the object's `extra` part (the near spill).
    Near(i32),
    /// At `d` into the far spill array, whose pointer is in `extra`.
    Far(i32),
}

impl X64Assembler {
    /// `test byte [base+disp32], imm8` (`base` neither `rsp` nor `r12`).
    pub(crate) fn p_test_byte_imm(&mut self, base: u8, disp: i32, imm: u8) {
        debug_assert!(base & 7 != 4, "no SIB form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0xf6);
        self.modrm_disp(0x80 | (base & 7), disp, true);
        self.code.push(imm);
    }

    /// The heap slot array's base into `rax` and its length into `rdx`, read
    /// from the realm (`[r15 + realm]` is the context's `Box<Realm>` pointer).
    /// Clobbers `r11`. Exactly what the old `jit_arena` call returned for a
    /// qualifying receiver.
    pub(crate) fn p_load_arena(&mut self, realm_off: i32, l: &PropsLayout) {
        self.g_load(r::R11, r::R15, realm_off);
        self.g_load(r::RAX, r::R11, l.heap_ptr);
        self.g_load(r::RDX, r::R11, l.heap_len);
    }
}

/// The deepest prototype level a [`MethodSite`] caches a method at.
pub(crate) const CHAIN_MAX: usize = 4;

/// The receiver layouts a [`MethodSite`] remembers (a polymorphic site —
/// `task.run()` over several task classes — keeps each of them).
pub(crate) const METHOD_WAYS: usize = 8;

/// [`MethodEntry::slot`] of a property read's **absent** entry: the key is
/// on no object of the recorded chain, which ends (a `null`
/// `[[Prototype]]`) at its last level, so the read is `undefined`. Its
/// `value` is [`ABSENT_VALUE`]'s address, which compiled code loads as it
/// would a holder's slot.
const ABSENT_SLOT: u32 = u32::MAX;

/// The word an absent entry's `value` points at: `undefined`'s bits
/// (read only).
static ABSENT_VALUE: u64 = crate::nanbox::NanBox::undefined().to_bits();

/// How many times a [`MethodSite`] is (re)filled before it stops trying (a
/// site whose receivers keep changing layout).
const FILL_LIMIT: u32 = 32;

/// One prototype-chain object of a [`MethodEntry`]: which object it is (its
/// raw handle), and its shape and key epoch when the entry was filled.
#[repr(C)]
#[derive(Default, Clone)]
struct ChainLevel {
    handle: u64,
    shape: Option<Rc<Shape>>,
    epoch: u32,
}

/// One way of a [`MethodSite`]: where a lookup of the site's key found the
/// method — on a receiver of shape `recv_shape` (one with no accessors at
/// all), at `depth` objects up its prototype chain (0: the receiver itself,
/// else `levels[depth - 1]`), in slot `slot` of that holder — or, for a
/// property read (`acc != 0`), the holder's getter, entry `acc - 1` of its
/// accessor list (whose order its key epoch fixes). Empty while
/// `recv_shape` is `None` (no shape word is null).
///
/// `stamp` is the prototype epoch (`crate::object::proto_epoch`) at which the
/// chain was last validated — every level then the recorded object, watched
/// (`JIT_FLAG_WATCHED`), with the recorded shape and key epoch — and
/// `holder` the raw handle of the object holding the property (for `depth >
/// 0`). While the epoch is still `stamp`, no watched object changed layout,
/// so a receiver of `recv_shape` whose `[[Prototype]]` is still
/// `levels[0].handle` has the recorded chain without re-walking it.
#[repr(C)]
#[derive(Default, Clone)]
struct MethodEntry {
    recv_shape: Option<Rc<Shape>>,
    depth: u32,
    slot: u32,
    acc: u32,
    stamp: u64,
    holder: u64,
    /// The address of the holder's value (its slot, or its getter for
    /// `acc != 0`) as of `stamp`, or `0`: while the epoch is still `stamp`
    /// the holder is the recorded, watched, unchanged object, and its cell
    /// has not moved (see `Object::jit_slot_ptr`).
    value: u64,
    levels: [ChainLevel; CHAIN_MAX],
}

/// [`MethodEntry`]'s field offsets, for a call's memo of a lookup that
/// hit (`call_seq::LookupMemo`), which copies what the entry proved.
pub(crate) mod entry_off {
    use super::{ChainLevel, MethodEntry};
    use core::mem::offset_of;
    /// `recv_shape` (the shape word; `0` while empty).
    pub(crate) const SHAPE: i32 = offset_of!(MethodEntry, recv_shape) as i32;
    /// `value` (the holder's value address, or `0`).
    pub(crate) const VALUE: i32 = offset_of!(MethodEntry, value) as i32;
    /// `levels[0].handle` (the receiver's recorded `[[Prototype]]`).
    pub(crate) const PROTO: i32 =
        (offset_of!(MethodEntry, levels) + offset_of!(ChainLevel, handle)) as i32;
    /// `depth`, `slot`, `acc` (each a `u32`) and `stamp`, and the entry's
    /// size (the aarch64 baseline body's inline lookup walks the ways).
    pub(crate) const DEPTH: i32 = offset_of!(MethodEntry, depth) as i32;
    pub(crate) const SLOT: i32 = offset_of!(MethodEntry, slot) as i32;
    pub(crate) const ACC: i32 = offset_of!(MethodEntry, acc) as i32;
    pub(crate) const STAMP: i32 = offset_of!(MethodEntry, stamp) as i32;
    pub(crate) const SIZE: i32 = core::mem::size_of::<MethodEntry>() as i32;
    /// [`MethodSite`](super::MethodSite)-relative: its first entry.
    pub(crate) const ENTRIES: i32 = offset_of!(super::MethodSite, entries) as i32;
    /// [`MethodSite`](super::MethodSite)-relative: its string/array-method
    /// proof's `stamp`, `ptr` and `method` words.
    pub(crate) const PROOF_STAMP: i32 =
        (offset_of!(super::MethodSite, str_proof) + offset_of!(super::StrProof, stamp)) as i32;
    pub(crate) const PROOF_PTR: i32 =
        (offset_of!(super::MethodSite, str_proof) + offset_of!(super::StrProof, ptr)) as i32;
    pub(crate) const PROOF_METHOD: i32 =
        (offset_of!(super::MethodSite, str_proof) + offset_of!(super::StrProof, method)) as i32;
}

/// [`MethodSite`]-relative offsets of its add cache's (`AddEntry`) words,
/// for the aarch64 baseline body's inline add (`a64_obj`): the `from` and
/// `to` shape words (`0` while empty), the chain's `depth` (a `u32`), its
/// `stamp` and its first level's object (the receiver's `[[Prototype]]`).
pub(crate) mod add_off {
    use super::{AddEntry, ChainLevel, MethodSite, RunProof};
    use core::mem::offset_of;
    const ADD: usize = offset_of!(MethodSite, add);
    pub(crate) const FROM: i32 = (ADD + offset_of!(AddEntry, from)) as i32;
    pub(crate) const TO: i32 = (ADD + offset_of!(AddEntry, to)) as i32;
    pub(crate) const DEPTH: i32 = (ADD + offset_of!(AddEntry, depth)) as i32;
    pub(crate) const STAMP: i32 = (ADD + offset_of!(AddEntry, stamp)) as i32;
    pub(crate) const LEVEL0: i32 =
        (ADD + offset_of!(AddEntry, levels) + offset_of!(ChainLevel, handle)) as i32;
    /// The run proof's (`RunProof`) `stamp` and `proto` words.
    const RUN: usize = offset_of!(MethodSite, run);
    pub(crate) const RUN_STAMP: i32 = (RUN + offset_of!(RunProof, stamp)) as i32;
    pub(crate) const RUN_PROTO: i32 = (RUN + offset_of!(RunProof, proto)) as i32;
}

/// A property site's prototype-chain caches. For a method call, read by
/// compiled code (see `X64Assembler::p_method_lookup`): up to
/// `METHOD_WAYS` entries (`MethodEntry`), replaced round-robin. For a
/// property write, the add cache (`AddEntry`), read by its helper.
///
/// A hit re-validates the entry's whole chain: the receiver's shape, then for
/// each level that the previous object's `[[Prototype]]` is still the
/// recorded object, and that its shape and key epoch are unchanged. A shape
/// fixes an object's data keys (so the key is absent below the holder and in
/// the holder's slot); an unchanged key epoch means no accessor was added or
/// removed since the fill checked there is none of that name. Host-exotic
/// objects and primitive wrappers are never recorded, and dictionary-mode
/// objects never match a shape. The value is read from the holder's slot live.
#[repr(C)]
pub struct MethodSite {
    entries: [MethodEntry; METHOD_WAYS],
    /// The site's key (UTF-8), for the fill helper.
    key_ptr: *const u8,
    /// The key's length.
    key_len: usize,
    /// The site's `PropertyCache`, for the fill helper.
    pub(crate) cache: *mut core::ffi::c_void,
    /// The way the next new entry replaces.
    next: usize,
    fills: u32,
    /// Whether a read's fill ever found an inherited getter
    /// ([`saw_getter`](Self::saw_getter)).
    saw_getter: bool,
    /// The site's add cache, when it is a property write.
    add: AddEntry,
    /// The proof of an inline `s.charCodeAt(i)`, kept beside the cache of the
    /// site's ordinary receivers.
    str_proof: StrProof,
    /// For the first site of a fresh object's add run
    /// ([`X64Assembler::p_add_fresh_run`]): the run's chain proof.
    run: RunProof,
    /// A property read's memo of a built-in function receiver's own data
    /// property (`Object.prototype`, `Number.MAX_SAFE_INTEGER`), which the
    /// entries (ordinary shaped receivers only) cannot record.
    native_own: NativeOwn,
    /// A direct `Object.hasOwn(o, k)` site's memo of its last answer for an
    /// ordinary shaped object (`super::direct_call`).
    own_key: OwnKeyMemo,
    /// An inline `Math.f(x)` site's proof that persists across activations
    /// ([`MethodSite::fill_math`]).
    math: MathMemo,
    /// An inline `DataView` accessor site's memo of its last view
    /// ([`MethodSite::fill_dv`], `super::dataview`).
    pub(super) dv: super::dataview::DvMemo,
    /// An inline `Map`/`Set` lookup site's proof (`super::coll`).
    pub(super) coll: super::coll::CollProof,
    /// For an inlined accessor's property site (the fallback of an
    /// `Op::InlineGuard` of the body): see [`InlinedAccessors`].
    inl: InlinedAccessors,
    /// A read's or write's memo of an **own** accessor of one receiver
    /// (which the entries, for receivers without own accessors, cannot
    /// record): see [`OwnAccMemo`].
    own_acc: OwnAccMemo,
}

/// See [`MethodSite::fill_own_acc`]: the receiver whose `NanBox` bits are
/// `recv` (an ordinary shaped object, not host-exotic), while its key epoch
/// is `epoch`, owns the site's key as an accessor whose getter and setter
/// are `getter` and `setter` (bits). The bits carry the receiver cell's
/// generation, so a collected-and-reused slot never matches, and every
/// change to an object's accessor list (an accessor defined, replaced or
/// removed) bumps its key epoch (`Object::accessor_index`); the functions
/// are kept alive by the receiver's list while both match.
#[repr(C)]
#[derive(Clone, Copy)]
struct OwnAccMemo {
    /// The receiver's bits, or [`super::CallSite::EMPTY`].
    recv: u64,
    /// Its key epoch then (zero-extended).
    epoch: u64,
    getter: u64,
    setter: u64,
}

/// The accessors a body inlined at one of its property sites (an inlined
/// callee's `this.x = v`, whose callee feedback was the callee's own, from
/// every context it ran in), so the site's slow path can tell when it calls
/// one the body did not inline (a subclass's override, seen only through
/// this caller): it then asks for the body's recompilation (the next
/// back-edge poll's `jit_tier::site_request`), which inlines that one too
/// (`JitProto::inlined_accessor_hints`).
#[derive(Clone, Copy, Default)]
struct InlinedAccessors {
    /// The inlined callees' keys (function id | capture count << 32).
    keys: [u64; 4],
    /// How many (`0`: not an inlined accessor's site).
    n: u8,
    /// The body's bytecode address (its request's identity).
    body: u64,
    /// Whether the slow path called an accessor none of `keys` names.
    learned: bool,
}

/// See [`MethodSite::fill_math`]: while the prototype epoch is `stamp`,
/// the receiver whose bits are `recv` finds the site's key as a data
/// property whose value is at `ptr`, and that value proved the built-in
/// when it was `method`'s bits. Every object on the lookup's chain was
/// watched when it was made, so a change to any of their layouts (or a
/// move of the holder's cell or slot array) retires the stamp; a value
/// written into the slot is read live.
#[repr(C)]
struct MathMemo {
    /// The receiver's bits, or [`super::CallSite::EMPTY`].
    recv: u64,
    /// The prototype epoch it was made under (`0`: never; the epoch starts
    /// at `1`).
    stamp: u64,
    /// The address holding the method, and the method's bits
    /// (`u64::MAX`, no value's, while empty).
    ptr: u64,
    method: u64,
}

/// See [`MethodSite::note_own_key`]: for an ordinary shaped object (not
/// host-exotic, no primitive wrapper) of the shape whose word is `shape`
/// and without accessors, whether the key String whose bits are `key` is
/// an own property is `result` (a boolean's bits). The shape's keys fix
/// that, and its `Rc` (`keep`) keeps its address from being reused; the
/// key's bits carry its cell's generation, and a String's text never
/// changes.
#[repr(C)]
struct OwnKeyMemo {
    /// The shape word (`0`: empty).
    shape: u64,
    /// The key's bits.
    key: u64,
    /// The answer's bits.
    result: u64,
    keep: Option<Rc<Shape>>,
}

/// See [`MethodSite::fill_native_own`]: at the prototype epoch `stamp`, the
/// site's key read on the receiver whose `NanBox` bits are `recv` (a
/// built-in function cell, watched with its auxiliary object) is its own
/// data property, whose value is at the address `value`.
#[repr(C)]
struct NativeOwn {
    /// The receiver's bits, or [`super::CallSite::EMPTY`].
    recv: u64,
    /// The prototype epoch it was made under (`u64::MAX`: never).
    stamp: u64,
    /// The address of the property's value slot in the auxiliary object.
    value: u64,
    /// How many receivers it has recorded (capped at
    /// [`NATIVE_OWN_FILLS`]: each one is added to the realm's never-pruned
    /// watched set, so a site that sees ever new receivers — a fresh match
    /// array's `index` — stops recording).
    fills: u32,
    /// How many times a direct built-in call site asked for the memo and its
    /// proof (`MethodSite::fill_direct`; capped at [`DIRECT_TRIES`]).
    tries: u32,
    /// A direct built-in call site's proof (`super::direct_call`): the bits
    /// of the method value at `value` when it was proved, under this memo's
    /// stamp, to be the built-in the site's key names; `u64::MAX` (no
    /// value's bits: `0` would be the Number `+0`'s, which a slot can hold
    /// once its built-in is replaced): none. Every refill of the memo
    /// empties it.
    direct: u64,
}

/// See [`NativeOwn::tries`].
pub(crate) const DIRECT_TRIES: u32 = 64;

/// A body's **shared method-lookup subroutine** (`KATAAN_JIT_LOOKUPSUB`):
/// out-of-line code's method lookups ([`X64Assembler::p_method_lookup`],
/// [`X64Assembler::p_accessor_lookup_walked`]) as a `call` of one copy of
/// the lookup per body (and arena pinning, realm offset, accessor field
/// and getter outcome) instead of ~400 bytes of it each. The entry `full`
/// takes the receiver's value in `rsi`, the entry `walked` its walked slot
/// in `rcx` (as the in-line walked lookup does), and both the site's
/// entries' address in `rdi`. It returns (every register as the in-line
/// lookup leaves it) with CF set for a miss, else ZF set for a hit (the
/// value in `rax`) or clear for the getter (in `rax`). It touches no
/// stack beyond its return address.
#[derive(Clone, Copy)]
pub(crate) struct LookupSub {
    pin: Option<super::pin::PinArena>,
    realm_off: i32,
    acc_field: i32,
    getter: bool,
    layout: JitLayout,
    full: Label,
    walked: Label,
}

/// Whether out-of-line method lookups call a shared subroutine
/// ([`LookupSub`]; `KATAAN_JIT_LOOKUPSUB=0` disables). Read once.
fn lookup_sub_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LOOKUPSUB").is_none_or(|v| v != "0"))
}

/// See [`NativeOwn::fills`].
const NATIVE_OWN_FILLS: u32 = 4;

/// The chain proof of a fresh object's add run
/// ([`X64Assembler::p_add_fresh_run`]), kept on the run's first site: at the
/// prototype epoch `stamp`, every site of the run had its add entry
/// validated for the prototype chain that starts at the raw handle `proto`.
/// While the epoch stands, that chain is still as validated (every level is
/// watched, so a change to any bumps the epoch), whatever the entries have
/// recorded since; so the run's adds to an object whose `[[Prototype]]` is
/// `proto` need no check of their own entries.
#[repr(C)]
struct RunProof {
    /// The prototype epoch it was made under (`u64::MAX`: never).
    stamp: u64,
    /// The raw handle of the chain's first object.
    proto: u64,
}

/// See [`MethodSite::set_str_proof`].
#[repr(C)]
struct StrProof {
    /// The prototype epoch it was made under (`u64::MAX`: never).
    stamp: u64,
    /// The address holding the method, and the method's bits.
    ptr: u64,
    method: u64,
}

impl MethodSite {
    /// Records that while the prototype epoch stands, the method of a plain
    /// string's lookup is at `ptr` and was `method`'s bits the built-in when
    /// proved, for compiled code's inline call: an epoch's change retires
    /// the address (`%String.prototype%` is watched, and the slot array moving
    /// bumps it), and the value is read live, as `MethodEntry::value`'s is.
    /// `None`: not the built-in; the proof is one no value satisfies.
    /// Whether the last [`set_str_proof`](Self::set_str_proof) found the
    /// method.
    pub(crate) fn str_proof_found(&self) -> bool {
        self.str_proof.method != !self.str_proof.stamp
    }

    /// The method bits [`set_str_proof`](Self::set_str_proof) recorded.
    pub(crate) fn str_proof_method(&self) -> u64 {
        self.str_proof.method
    }

    pub(crate) fn set_str_proof(&mut self, found: Option<(u64, u64)>) {
        let stamp = crate::object::proto_epoch();
        self.str_proof.stamp = stamp;
        match found {
            Some((ptr, method)) => {
                self.str_proof.ptr = ptr;
                self.str_proof.method = method;
            }
            None => {
                self.str_proof.ptr = core::ptr::addr_of!(self.str_proof.stamp) as u64;
                self.str_proof.method = !stamp;
            }
        }
    }

    /// An empty site for `key` with the property cache `cache`.
    pub(crate) fn new(key: &str, cache: *mut core::ffi::c_void) -> Self {
        Self {
            entries: Default::default(),
            key_ptr: key.as_ptr(),
            key_len: key.len(),
            cache,
            next: 0,
            fills: 0,
            saw_getter: false,
            add: AddEntry::default(),
            // (No value's bits: a method read is compared with `method`
            // before any proof is made, and `0` is the Number `+0`'s.)
            str_proof: StrProof {
                stamp: u64::MAX,
                ptr: 0,
                method: u64::MAX,
            },
            run: RunProof {
                stamp: u64::MAX,
                proto: 0,
            },
            native_own: NativeOwn {
                recv: super::CallSite::EMPTY,
                stamp: u64::MAX,
                value: 0,
                fills: 0,
                tries: 0,
                direct: u64::MAX,
            },
            own_key: OwnKeyMemo {
                shape: 0,
                key: super::CallSite::EMPTY,
                result: 0,
                keep: None,
            },
            math: MathMemo {
                recv: super::CallSite::EMPTY,
                stamp: 0,
                ptr: 0,
                method: u64::MAX,
            },
            dv: super::dataview::DvMemo::EMPTY,
            coll: super::coll::CollProof::EMPTY,
            inl: InlinedAccessors::default(),
            own_acc: OwnAccMemo {
                recv: super::CallSite::EMPTY,
                epoch: 0,
                getter: 0,
                setter: 0,
            },
        }
    }

    /// Records that the body (bytecode at `body`) inlined the accessors
    /// `keys` at this site ([`InlinedAccessors`]).
    pub(crate) fn set_inlined(&mut self, keys: &[u64], body: u64) {
        let n = keys.len().min(4);
        self.inl.keys[..n].copy_from_slice(&keys[..n]);
        self.inl.n = n as u8;
        self.inl.body = body;
    }

    /// The slow path of an inlined accessor's site called the VM function
    /// whose key is `key`: when the body inlined others only, the body's
    /// bytecode address, the first time (its request for a recompilation).
    pub(crate) fn note_inlined_callee(&mut self, key: u64) -> Option<u64> {
        let i = &mut self.inl;
        if i.n == 0 || i.learned || i.keys[..usize::from(i.n)].contains(&key) {
            return None;
        }
        i.learned = true;
        Some(i.body)
    }

    /// Whether the slow path called an accessor the body did not inline
    /// ([`note_inlined_callee`](Self::note_inlined_callee)).
    pub(crate) fn inlined_learned(&self) -> bool {
        self.inl.learned
    }

    /// The accessors the body inlined here, if it is such a site.
    pub(crate) fn inlined_keys(&self) -> &[u64] {
        &self.inl.keys[..usize::from(self.inl.n)]
    }

    /// For an inline `Math.f(x)` site whose compiled check just proved the
    /// method `recv[key]` the built-in `native`: records that proof so later
    /// activations take it with no receiver walk or lookup
    /// ([`MathMemo`], [`math_offsets`](Self::math_offsets)), when the lookup
    /// meets only objects whose links can be watched and finds a shaped data
    /// property there. Otherwise (or in a realm that has made others, whose
    /// intrinsics differ) the memo is emptied. Runs no code.
    pub(crate) fn fill_math(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
        native: u16,
    ) {
        self.math.recv = super::CallSite::EMPTY;
        self.math.stamp = 0;
        self.math.method = u64::MAX;
        if realm.in_created_realm || !realm.is_ordinary_get_cell(recv) {
            return;
        }
        let key = self.key();
        let Some(Some((holder, shape, slot))) = realm.watch_get_chain(recv, key) else {
            return;
        };
        let Some(o) = realm.jit_object(crate::heap::Handle::from_raw(holder)) else {
            return;
        };
        if !o.shaped_shape().is_some_and(|s| Rc::ptr_eq(s, &shape)) {
            return;
        }
        let (Some(ptr), Some(v)) = (o.jit_slot_ptr(slot), o.slot(slot)) else {
            return;
        };
        let proves = v
            .as_handle()
            .is_some_and(|f| realm.native_at(crate::heap::Handle::from_raw(f)) == Some(native));
        if !proves {
            return;
        }
        self.math = MathMemo {
            recv: crate::nanbox::NanBox::handle(recv.to_raw()).to_bits(),
            stamp: crate::object::proto_epoch(),
            ptr: ptr as u64,
            method: v.to_bits(),
        };
    }

    /// The offsets, from a site, of its [`MathMemo`]'s `recv`, `stamp`,
    /// `ptr` and `method`.
    pub(crate) fn math_offsets() -> [i32; 4] {
        use core::mem::offset_of;
        let m = offset_of!(MethodSite, math);
        let i = |v: usize| i32::try_from(m + v).expect("site offset fits in i32");
        [
            i(offset_of!(MathMemo, recv)),
            i(offset_of!(MathMemo, stamp)),
            i(offset_of!(MathMemo, ptr)),
            i(offset_of!(MathMemo, method)),
        ]
    }

    /// After a direct `Object.hasOwn(o, k)` answered `result` without
    /// running code: records it in the site's [`OwnKeyMemo`] when `o` is an
    /// ordinary shaped object (not host-exotic, flagged exotic, or a
    /// primitive wrapper) without accessors and `k` a String, for compiled
    /// code's inline answer (`super::direct_call`).
    pub(crate) fn note_own_key(
        &mut self,
        realm: &crate::realm::Realm,
        o: crate::nanbox::NanBox,
        k: crate::nanbox::NanBox,
        result: crate::nanbox::NanBox,
    ) {
        let (Some(oh), Some(kh)) = (o.as_handle(), k.as_handle()) else {
            return;
        };
        let (oh, kh) = (
            crate::heap::Handle::from_raw(oh),
            crate::heap::Handle::from_raw(kh),
        );
        if !realm.is_string_handle(kh) || !realm.typeof_is_string(kh) || realm.is_host_exotic(oh) {
            return;
        }
        let Some(obj) = realm.jit_object(oh) else {
            return;
        };
        if obj.is_prim_wrapper() || !obj.has_no_accessors() || obj.jit_flags() & FLAG_EXOTIC != 0 {
            return;
        }
        let Some(shape) = obj.shaped_shape() else {
            return;
        };
        self.own_key = OwnKeyMemo {
            shape: shape_word(shape),
            key: k.to_bits(),
            result: result.to_bits(),
            keep: Some(Rc::clone(shape)),
        };
    }

    /// The offsets, from a site, of its [`OwnKeyMemo`]'s shape, key and
    /// result words (`super::direct_call`).
    pub(crate) fn own_key_offsets() -> (i32, i32, i32) {
        use core::mem::offset_of;
        let m = offset_of!(MethodSite, own_key);
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        (
            i(m + offset_of!(OwnKeyMemo, shape)),
            i(m + offset_of!(OwnKeyMemo, key)),
            i(m + offset_of!(OwnKeyMemo, result)),
        )
    }

    /// The offsets, from a site, of its [`OwnAccMemo`]'s receiver, epoch,
    /// getter and setter words (`super::call_seq::emit_inline_guard`).
    pub(crate) fn own_acc_offsets() -> (i32, i32, i32, i32) {
        use core::mem::offset_of;
        let m = offset_of!(MethodSite, own_acc);
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        (
            i(m + offset_of!(OwnAccMemo, recv)),
            i(m + offset_of!(OwnAccMemo, epoch)),
            i(m + offset_of!(OwnAccMemo, getter)),
            i(m + offset_of!(OwnAccMemo, setter)),
        )
    }

    /// After a property read or write of the site's key on `recv`: when
    /// `recv` is an ordinary shaped object (not host-exotic, one realm)
    /// owning the key as an accessor, records it in the site's
    /// [`OwnAccMemo`] for an inlined accessor's guard, and returns the
    /// getter (or, for a write, `setter`, the setter) when it is a VM
    /// function: the callee feedback the site's call cache takes.
    pub(crate) fn fill_own_acc(
        &mut self,
        realm: &crate::realm::Realm,
        recv: crate::heap::Handle,
        setter: bool,
    ) -> Option<crate::nanbox::NanBox> {
        let key = self.key();
        if realm.in_created_realm || key.starts_with('\0') || realm.is_host_exotic(recv) {
            return None;
        }
        let o = realm.jit_chain_object(recv)?;
        o.shaped_shape()?;
        if o.has_no_accessors() || o.jit_flags() & FLAG_EXOTIC != 0 {
            return None;
        }
        let (g, s) = o.accessor(key)?;
        let f = if setter { s } else { g };
        if !f
            .as_handle()
            .is_some_and(|h| realm.is_vm_function(crate::heap::Handle::from_raw(h)))
        {
            return None;
        }
        self.own_acc = OwnAccMemo {
            recv: crate::nanbox::NanBox::handle(recv.to_raw()).to_bits(),
            epoch: u64::from(o.key_epoch()),
            getter: g.to_bits(),
            setter: s.to_bits(),
        };
        Some(f)
    }

    /// After a property read of the site's key on `recv`: when `recv` is a
    /// built-in function cell (or an array and a named key: see
    /// `Realm::aux_named_key`; not host-exotic, one realm)
    /// whose auxiliary object is shaped and owns the key as a data property
    /// (no accessor of that name), records it in the site's [`NativeOwn`]
    /// memo, for compiled code's inline read
    /// ([`X64Assembler::p_native_own_hit`]): the cell and the auxiliary
    /// object are watched first, so that while the prototype epoch stays at
    /// the stamp the cell has the same auxiliary object (a change to a
    /// watched cell's auxiliary object or `[[Prototype]]`, and any cell swap,
    /// bumps the epoch) and that object the same layout, its cell unmoved
    /// (a key added, removed or turned into an accessor, an arena growth or
    /// compaction, all bump it): the key's `[[Get]]` on `recv` is then the
    /// value at the recorded slot address, read live (a plain store to the
    /// property does not move the epoch). A built-in function keeps all its
    /// own properties in its auxiliary object, and its handle carries its
    /// generation, so a collected-and-reused slot never matches `recv`.
    pub(crate) fn fill_native_own(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
    ) {
        let key = self.key();
        let bits = crate::nanbox::NanBox::handle(recv.to_raw()).to_bits();
        // (Every slow read comes here: the fill count turns away a site that
        // keeps meeting new receivers (fresh match results), the cell kind
        // most others. A receiver recorded before is only restamped.)
        if (self.native_own.fills >= NATIVE_OWN_FILLS && self.native_own.recv != bits)
            || !realm.aux_named_key(recv, key)
            || realm.in_created_realm
            || key.starts_with('\0')
            || key == "__proto__"
            || realm.is_host_exotic(recv)
        {
            return;
        }
        let Some(aux) = realm.jit_aux_of(recv) else {
            return;
        };
        let Some(o) = realm.jit_object(aux) else {
            return;
        };
        if !o.has_no_accessors() && o.accessor(key).is_some() {
            return;
        }
        let Some(slot) = o.shaped_shape().and_then(|s| s.lookup(key)) else {
            return;
        };
        realm.watch_link(recv.to_raw(), Some(aux.to_raw()));
        let stamp = crate::object::proto_epoch();
        let Some(ptr) = realm.jit_object(aux).and_then(|o| o.jit_slot_ptr(slot)) else {
            return;
        };
        let fills = self.native_own.fills + u32::from(self.native_own.recv != bits);
        self.native_own = NativeOwn {
            recv: bits,
            stamp,
            value: ptr as u64,
            fills,
            tries: self.native_own.tries,
            direct: u64::MAX,
        };
    }

    /// For a direct built-in call site (`super::direct_call`) on `recv`:
    /// refills the [`NativeOwn`] memo when it is not current for `recv`
    /// ([`fill_native_own`](Self::fill_native_own)), then records the
    /// method value its slot holds as the site's proof when `proves` says
    /// it is the site's built-in. Counted: after [`DIRECT_TRIES`] calls the
    /// compiled code stops asking.
    pub(crate) fn fill_direct(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
        proves: impl FnOnce(&crate::realm::Realm, crate::nanbox::NanBox) -> bool,
    ) {
        self.native_own.tries = self.native_own.tries.saturating_add(1);
        let bits = crate::nanbox::NanBox::handle(recv.to_raw()).to_bits();
        let epoch = crate::object::proto_epoch();
        if self.native_own.recv != bits || self.native_own.stamp != epoch {
            self.fill_native_own(realm, recv);
        }
        if self.native_own.recv != bits
            || self.native_own.stamp != crate::object::proto_epoch()
            || realm.in_created_realm
        {
            return;
        }
        // (The value the memo's slot holds, as the fill found it.)
        let key = self.key();
        let Some(v) = realm
            .jit_aux_of(recv)
            .and_then(|aux| realm.jit_object(aux))
            .and_then(|o| o.slot(o.shaped_shape()?.lookup(key)?))
        else {
            return;
        };
        if v.as_handle().is_some() && proves(realm, v) {
            self.native_own.direct = v.to_bits();
        }
    }

    /// For a direct `o.hasOwnProperty(k)` site (`super::direct_call`): the
    /// chain cache refilled from `recv` ([`fill`](Self::fill)), counted as
    /// [`fill_direct`](Self::fill_direct) is.
    pub(crate) fn fill_direct_chain(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
    ) {
        self.native_own.tries = self.native_own.tries.saturating_add(1);
        self.fill(realm, recv);
    }

    /// The offsets, from a site, of its [`NativeOwn`] memo's receiver,
    /// stamp and value-slot address words (the aarch64 direct calls,
    /// `super::a64_direct`).
    pub(crate) fn native_own_offsets() -> [i32; 3] {
        use core::mem::offset_of;
        let own = offset_of!(MethodSite, native_own);
        let i = |v: usize| i32::try_from(own + v).expect("site offset fits in i32");
        [
            i(offset_of!(NativeOwn, recv)),
            i(offset_of!(NativeOwn, stamp)),
            i(offset_of!(NativeOwn, value)),
        ]
    }

    /// The offset, from a site, of its [`NativeOwn`] memo's `fills` count (a
    /// `u32`; the aarch64 named-property read of an array, `a64_generic`).
    pub(crate) fn native_own_fills_offset() -> i32 {
        use core::mem::offset_of;
        i32::try_from(offset_of!(MethodSite, native_own) + offset_of!(NativeOwn, fills))
            .expect("site offset fits in i32")
    }

    /// The offsets, from a site, of its [`NativeOwn`] memo's `direct` proof
    /// and `tries` count (`super::direct_call`).
    pub(crate) fn direct_offsets() -> (i32, i32) {
        use core::mem::offset_of;
        let own = offset_of!(MethodSite, native_own);
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        (
            i(own + offset_of!(NativeOwn, direct)),
            i(own + offset_of!(NativeOwn, tries)),
        )
    }

    /// Whether a property read here ever found an inherited VM-function
    /// getter its entries could record ([`fill_get`](Self::fill_get)): a
    /// compile that sees none leaves the getter's call to the read's
    /// helper (`KATAAN_JIT_GETSEEN`).
    pub(crate) fn saw_getter(&self) -> bool {
        self.saw_getter
    }

    /// The site's key.
    pub(crate) fn key(&self) -> &'static str {
        // SAFETY: `key_ptr`/`key_len` are the owning `JitProto`'s boxed key
        // string, which outlives every use of the site (the helpers that read
        // it run while the compiled code holding the site runs).
        #[allow(unsafe_code)]
        unsafe {
            core::str::from_utf8_unchecked(core::slice::from_raw_parts(self.key_ptr, self.key_len))
        }
    }

    /// Records a lookup of the site's key on the object at `recv` (whose
    /// method the caller found to be a VM closure): the whole chain is walked
    /// and recorded only when every object on it is one the compiled check
    /// can validate (see the type docs). The entry replaces the way holding
    /// the same receiver layout and prototype, else the next way round.
    pub(crate) fn fill(&mut self, realm: &mut crate::realm::Realm, recv: crate::heap::Handle) {
        if !self.may_fill() || self.key().starts_with('\0') {
            return;
        }
        let Some(mut entry) = Self::entry_for(realm, recv, self.key(), Want::Method) else {
            self.count_fill(false);
            return;
        };
        if !self.count_fill(self.holds_layout(&entry)) {
            return;
        }
        watch_levels(realm, &entry.levels[..entry.depth as usize]);
        entry.stamp = crate::object::proto_epoch();
        entry.value = holder_value_addr(realm, &entry, false);
        self.store(entry);
    }

    /// Whether a fill may still be tried: under the limit, or some entry's
    /// stamp is stale (its revalidation, a restamp, is always allowed).
    fn may_fill(&self) -> bool {
        self.fills < FILL_LIMIT || {
            let now = crate::object::proto_epoch();
            self.entries
                .iter()
                .any(|e| e.recv_shape.is_some() && e.depth != 0 && e.stamp != now)
        }
    }

    /// Counts a fill against the limit unless it only restamps an entry the
    /// site already holds (`restamp`); whether the fill may proceed.
    fn count_fill(&mut self, restamp: bool) -> bool {
        if restamp {
            return true;
        }
        if self.fills >= FILL_LIMIT {
            // A retired site: drop its stale entries (they can only miss),
            // so that `may_fill` stops trying.
            let now = crate::object::proto_epoch();
            for e in &mut self.entries {
                if e.depth != 0 && e.stamp != now {
                    *e = MethodEntry::default();
                }
            }
            return false;
        }
        self.fills += 1;
        true
    }

    /// Whether some way already records `entry`'s layout exactly (the same
    /// receiver shape, holder, slot and chain), so storing it only restamps.
    fn holds_layout(&self, entry: &MethodEntry) -> bool {
        let same_shape = |a: &Option<Rc<Shape>>, b: &Option<Rc<Shape>>| match (a, b) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        };
        self.entries.iter().any(|e| {
            same_shape(&e.recv_shape, &entry.recv_shape)
                && e.depth == entry.depth
                && e.slot == entry.slot
                && e.acc == entry.acc
                && e.holder == entry.holder
                && e.levels[..e.depth as usize]
                    .iter()
                    .zip(&entry.levels[..entry.depth as usize])
                    .all(|(a, b)| {
                        a.handle == b.handle && a.epoch == b.epoch && same_shape(&a.shape, &b.shape)
                    })
        })
    }

    /// Records a property read of the site's key on the object at `recv`, as
    /// [`fill`](Self::fill) does a method lookup, except that the property
    /// may be an inherited data property or an inherited VM-function getter
    /// (which is returned, for the read's call cache).
    pub(crate) fn fill_get(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
    ) -> Option<crate::nanbox::NanBox> {
        let key = self.key();
        if !self.may_fill() || key.starts_with('\0') || key == "__proto__" {
            return None;
        }
        let Some(mut entry) = Self::entry_for(realm, recv, key, Want::Getter) else {
            self.count_fill(false);
            return None;
        };
        self.saw_getter |= entry.acc != 0;
        if !self.count_fill(self.holds_layout(&entry)) {
            return None;
        }
        watch_levels(realm, &entry.levels[..entry.depth as usize]);
        entry.stamp = crate::object::proto_epoch();
        entry.value = holder_value_addr(realm, &entry, false);
        let getter = (entry.acc != 0)
            .then(|| {
                let h =
                    crate::heap::Handle::from_raw(entry.levels[entry.depth as usize - 1].handle);
                realm.jit_object(h)?.accessor(key).map(|(g, _)| g)
            })
            .flatten();
        self.store(entry);
        getter
    }

    /// Records a property write of the site's key on the object at `recv`
    /// that calls an inherited setter, as [`fill_get`](Self::fill_get) does a
    /// read's getter: only an entry whose holder has the key as an accessor
    /// with a VM-function setter is recorded (its `value` the address of that
    /// setter), for an inlined setter's guard (`call_seq::emit_inline_guard`).
    /// An own or inherited data property (an in-place write, an add, a
    /// read-only failure) is not: the write is then the ordinary one. A
    /// property-write site's entries are read by nothing else.
    ///
    /// Returns the setter recorded (for the write's call cache, whose ways
    /// are the callee feedback a caller inlining this body takes the
    /// setter's ways from), as [`fill_get`](Self::fill_get) its getter.
    pub(crate) fn fill_set(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
    ) -> Option<crate::nanbox::NanBox> {
        let key = self.key();
        if !self.may_fill() || key.starts_with('\0') || key == "__proto__" {
            return None;
        }
        let Some(mut entry) = Self::entry_for(realm, recv, key, Want::Setter) else {
            self.count_fill(false);
            return None;
        };
        if !self.count_fill(self.holds_layout(&entry)) {
            return None;
        }
        watch_levels(realm, &entry.levels[..entry.depth as usize]);
        entry.stamp = crate::object::proto_epoch();
        entry.value = holder_value_addr(realm, &entry, true);
        let setter = {
            let h = crate::heap::Handle::from_raw(entry.levels[entry.depth as usize - 1].handle);
            realm
                .jit_object(h)
                .and_then(|o| o.accessor(key))
                .map(|(_, s)| s)
        };
        self.store(entry);
        setter
    }

    /// Puts `entry` in the way holding the same receiver layout and
    /// prototype, else the next way round.
    fn store(&mut self, entry: MethodEntry) {
        let way = self
            .entries
            .iter()
            .position(|e| {
                e.recv_shape
                    .as_ref()
                    .zip(entry.recv_shape.as_ref())
                    .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
                    && e.depth == entry.depth
                    && e.levels[0].handle == entry.levels[0].handle
            })
            .unwrap_or_else(|| {
                let w = self.next % METHOD_WAYS;
                self.next = (w + 1) % METHOD_WAYS;
                w
            });
        self.entries[way] = entry;
    }

    /// The entry a lookup of `key` on `recv` makes, if it can be cached.
    fn entry_for(
        realm: &crate::realm::Realm,
        recv: crate::heap::Handle,
        key: &str,
        want: Want,
    ) -> Option<MethodEntry> {
        let o = realm.jit_chain_object(recv)?;
        let shape = o.shaped_shape().filter(|_| o.has_no_accessors())?;
        let mut entry = MethodEntry {
            recv_shape: Some(Rc::clone(shape)),
            ..MethodEntry::default()
        };
        // (A write's data property is no setter call.)
        if let Some(slot) = shape.lookup(key) {
            entry.slot = slot;
            return (want != Want::Setter).then_some(entry);
        }
        let mut cur = o.proto();
        for (d, level) in (1u32..).zip(entry.levels.iter_mut()) {
            let h = cur?;
            let p = realm.jit_chain_object(h)?;
            let ps = p.shaped_shape()?;
            *level = ChainLevel {
                handle: h.to_raw(),
                shape: Some(Rc::clone(ps)),
                epoch: p.key_epoch(),
            };
            if let Some(i) = p.accessor_index(key) {
                // Only a read takes an accessor, and only a VM-function
                // getter; only a write a VM-function setter.
                let (getter, setter) = p.accessor(key)?;
                let f = match want {
                    Want::Method => return None,
                    Want::Getter => getter,
                    Want::Setter => setter,
                };
                if !f
                    .as_handle()
                    .is_some_and(|g| realm.is_vm_function(crate::heap::Handle::from_raw(g)))
                {
                    return None;
                }
                entry.depth = d;
                entry.holder = h.to_raw();
                entry.acc = u32::try_from(i + 1).ok()?;
                return Some(entry);
            }
            if let Some(slot) = ps.lookup(key) {
                if want == Want::Setter {
                    return None;
                }
                entry.depth = d;
                entry.holder = h.to_raw();
                entry.slot = slot;
                return Some(entry);
            }
            cur = p.proto();
            // The chain ends without the key: a read's absent entry (see
            // `ABSENT_SLOT`). Every level is recorded, watched and
            // validated as a found property's levels below its holder are;
            // the last one's `null` link is part of its watched layout. (A
            // numeric-looking key is left to the general path: elements and
            // index-keyed exotic objects keep such keys outside the shape.)
            if cur.is_none() {
                if want != Want::Getter || key.bytes().next().is_none_or(|c| c.is_ascii_digit()) {
                    return None;
                }
                entry.depth = d;
                entry.holder = h.to_raw();
                entry.slot = ABSENT_SLOT;
                return Some(entry);
            }
        }
        None
    }
}

/// What a [`MethodSite`] fill records ([`MethodSite::entry_for`]): a method
/// call's data property, a read's data property or VM-function getter, or a
/// write's VM-function setter.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    Method,
    Getter,
    Setter,
}

/// [`MethodEntry::value`] for a freshly validated `entry`: the address of its
/// holder's slot or getter (`0` for a receiver's own property or an
/// unaddressable one).
fn holder_value_addr(realm: &crate::realm::Realm, entry: &MethodEntry, setter: bool) -> u64 {
    if entry.depth == 0 {
        return 0;
    }
    if entry.slot == ABSENT_SLOT && entry.acc == 0 {
        return core::ptr::addr_of!(ABSENT_VALUE) as u64;
    }
    let Some(o) = realm.jit_object(crate::heap::Handle::from_raw(entry.holder)) else {
        return 0;
    };
    let ptr = if entry.acc != 0 && setter {
        o.jit_setter_ptr(entry.acc as usize - 1)
    } else if entry.acc != 0 {
        o.jit_getter_ptr(entry.acc as usize - 1)
    } else {
        o.jit_slot_ptr(entry.slot)
    };
    ptr.map_or(0, |p| p as u64)
}

/// Flags every object of a recorded chain `levels` watched (see
/// `crate::object::JIT_FLAG_WATCHED`), so that a change to any of them
/// retires the recording entry's stamp.
fn watch_levels(realm: &mut crate::realm::Realm, levels: &[ChainLevel]) {
    for l in levels {
        realm.jit_watch(crate::heap::Handle::from_raw(l.handle));
    }
}

impl X64Assembler {
    /// `mov r32, [base+disp32]` (zero-extending; `base` neither `rsp` nor `r12`).
    pub(crate) fn p_load32(&mut self, dst: u8, base: u8, disp: i32) {
        self.p_rm32(0x8b, dst, base, disp);
    }

    /// `movzx edx, byte [base+disp32]`.
    fn p_load_u8_rdx(&mut self, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.extend_from_slice(&[0x0f, 0xb6]);
        self.modrm_disp(0x80 | (2 << 3) | (base & 7), disp, true);
    }

    /// `movzx r32, word [base+disp32]`.
    pub(crate) fn p_load16(&mut self, dst: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        let rex = 0x40 | (((dst >> 3) & 1) << 2) | ((base >> 3) & 1);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.extend_from_slice(&[0x0f, 0xb7]);
        self.modrm_disp(0x80 | ((dst & 7) << 3) | (base & 7), disp, true);
    }

    /// `inc word [base+disp32]`.
    fn p_inc16_mem(&mut self, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        self.code.push(0x66);
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0xff);
        self.modrm_disp(0x80 | (base & 7), disp, true);
    }

    /// A 32-bit `op reg, [base+disp32]`.
    fn p_rm32(&mut self, opcode: u8, reg: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        let rex = 0x40 | (((reg >> 3) & 1) << 2) | ((base >> 3) & 1);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.push(opcode);
        self.modrm_disp(0x80 | ((reg & 7) << 3) | (base & 7), disp, true);
    }

    /// `cmp dword [base+disp32], imm8` (sign-extended).
    pub(crate) fn p_cmp32_imm8(&mut self, base: u8, disp: i32, imm: i8) {
        debug_assert!(base & 7 != 4, "no SIB form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0x83);
        self.modrm_disp(0x80 | (7 << 3) | (base & 7), disp, true);
        self.code.push(imm.cast_unsigned());
    }

    /// `shl rdx, 32`.
    fn p_shl_rdx_32(&mut self) {
        self.code.extend_from_slice(&[0x48, 0xc1, 0xe2, 32]);
    }

    /// `or rax, rdx`.
    fn p_or_rax_rdx(&mut self) {
        self.code.extend_from_slice(&[0x48, 0x09, 0xd0]);
    }

    /// `mov eax, eax` (clears `rax`'s upper half).
    fn p_zext_eax(&mut self) {
        self.code.extend_from_slice(&[0x89, 0xc0]);
    }

    /// Jumps to `miss` unless `rax` holds a heap handle. Clobbers `rcx`.
    fn p_handle_check(&mut self, miss: Label) {
        self.p_is_handle(r::RCX, miss);
    }

    /// `rax = r10 + rax * slot_stride` (the slot of arena index `rax`, the
    /// arena base in `r10`). The usual 72-byte stride is two `lea`s — two
    /// cycles on the dependency chain of every handle decode, where
    /// `imul` + `add` take four.
    fn p_index_to_slot(&mut self, l: &JitLayout) {
        // (The base is `r12` instead when the arena is pinned, `super::pin`.)
        if l.slot_stride == 72 {
            self.p_slot_lea72(r::RAX);
        } else {
            self.imul_rax_imm(l.slot_stride);
            self.p_add_arena_base(r::RAX);
        }
    }

    /// From the handle bits in `rax` (a `NanBox` handle or a raw handle: only
    /// the low 48 bits are read), `rcx = &Slot` of a live slot with that
    /// generation, given the arena base in `r10` and length in `rdx`; else to
    /// `miss`. Clobbers `rax`, `r8`. The fully checked walk, for handles
    /// from side tables the collector does not trace; a rooted handle takes
    /// [`p_slot_rooted`](Self::p_slot_rooted) (`jit::handle`).
    pub(crate) fn p_slot_of(&mut self, l: &JitLayout, miss: Label) {
        self.mov_r8_rax();
        self.shr_r8_imm(32); // r8w = generation
        self.p_zext_eax(); // rax = index
        self.p_cmp_arena_len(r::RAX); // (`r13` when pinned)
        self.jae(miss);
        self.p_index_to_slot(l);
        self.mov_rcx_rax();
        self.cmp_byte_at_rcx_imm(l.off_slot_occ, l.slot_occupied_disc);
        self.jne(miss);
        self.cmp_word_at_rcx_r8w(l.off_slot_gen);
        self.jne(miss);
    }

    /// Jumps to `miss` unless `rcx` is the slot of an ordinary (non-exotic)
    /// shaped object.
    fn p_plain_shaped(&mut self, l: &JitLayout, miss: Label) {
        self.p_object_not_exotic(l, miss);
    }

    /// To `miss` unless the slot in `rcx` holds a shaped object cell whose
    /// flags byte has no [`FLAG_EXOTIC`]: the cell tag compare, the
    /// object-data tag's (when it is a byte of its own) and the flags test.
    /// When the cell tag is the byte before the flags byte, the object's
    /// discriminant is `0` and it is also the object-data tag's, one
    /// `test word` makes all three (the word's low byte must be zero, its
    /// high byte have no exotic bit). Changes no register.
    pub(crate) fn p_object_not_exotic(&mut self, l: &JitLayout, miss: Label) {
        if l.props.off_jit_flags == l.off_cell_tag + 1
            && l.cell_object_disc == 0
            && (l.off_od_tag, l.obj_shaped_disc) == (l.off_cell_tag, l.cell_object_disc)
        {
            // test word [rcx + disp], imm16
            self.code.extend_from_slice(&[0x66, 0xf7]);
            self.modrm_disp(0x81, l.off_cell_tag, true);
            self.code
                .extend_from_slice(&(0x00ff_u16 | (u16::from(FLAG_EXOTIC) << 8)).to_le_bytes());
            self.jne(miss);
            return;
        }
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_object_disc);
        self.jne(miss);
        self.p_shaped_after_object(l, miss);
        self.p_test_byte_imm(r::RCX, l.props.off_jit_flags, FLAG_EXOTIC);
        self.jne(miss);
    }

    /// Whether the layout lets one `test word` make the three tests of
    /// [`p_object_not_exotic`](Self::p_object_not_exotic) (what
    /// [`p_object_not_exotic_at`](Self::p_object_not_exotic_at) needs).
    pub(crate) fn not_exotic_one_test(l: &JitLayout) -> bool {
        l.props.off_jit_flags == l.off_cell_tag + 1
            && l.cell_object_disc == 0
            && (l.off_od_tag, l.obj_shaped_disc) == (l.off_cell_tag, l.cell_object_disc)
    }

    /// [`p_object_not_exotic`](Self::p_object_not_exotic)'s one-test form on
    /// the slot in `base` (one of the first eight registers, not `rsp`), for
    /// a layout [`not_exotic_one_test`](Self::not_exotic_one_test) accepts.
    pub(crate) fn p_object_not_exotic_at(&mut self, l: &JitLayout, base: u8, miss: Label) {
        debug_assert!(Self::not_exotic_one_test(l) && base < 8 && base != 4);
        // test word [base + disp], imm16
        self.code.extend_from_slice(&[0x66, 0xf7]);
        self.modrm_disp(0x80 | base, l.off_cell_tag, true);
        self.code
            .extend_from_slice(&(0x00ff_u16 | (u16::from(FLAG_EXOTIC) << 8)).to_le_bytes());
        self.jne(miss);
    }

    /// The displacement of slot `slot` from an object's heap slot when it is
    /// an inline one, else `None`.
    pub(crate) fn inline_slot_disp(l: &JitLayout, slot: u32) -> Option<i32> {
        match Self::fixed_slot(l, slot) {
            FixedSlot::Inline(d) => Some(d),
            _ => None,
        }
    }

    /// After the slot in `rcx` compared equal to the object cell tag: to
    /// `miss` unless its object data is shaped — no code when the object-data
    /// tag is the very byte and value just compared.
    pub(crate) fn p_shaped_after_object(&mut self, l: &JitLayout, miss: Label) {
        if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
            self.cmp_byte_at_rcx_imm(l.off_od_tag, l.obj_shaped_disc);
            self.jne(miss);
        }
    }

    /// `rax` = the prototype epoch (a plain load of its counter).
    fn p_load_proto_epoch(&mut self, dst: u8) {
        self.g_load_abs(dst, crate::object::proto_epoch_addr() as u64);
    }

    /// The read of a [`MethodSite`]'s [`NativeOwn`] memo on the receiver
    /// value at `[recv_base + recv_disp]`: on a hit (that very receiver, the
    /// prototype epoch still the memo's stamp, one realm), the property's
    /// value in `rax`; otherwise to `miss`. Clobbers `rax`, `r9`, `r11`.
    pub(crate) fn p_native_own_hit(
        &mut self,
        (realm_off, multi_realm_off): (i32, i32),
        (recv_base, recv_disp): (u8, i32),
        site: *const MethodSite,
        miss: Label,
    ) {
        use core::mem::offset_of;
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        let own = offset_of!(MethodSite, native_own);
        self.g_load(r::RAX, recv_base, recv_disp);
        self.g_movabs(r::R11, site as u64);
        self.g_cmp_mem(r::RAX, r::R11, i(own + offset_of!(NativeOwn, recv)));
        self.g_jcc(cc::NE, miss);
        self.p_load_proto_epoch(r::R9);
        self.g_cmp_mem(r::R9, r::R11, i(own + offset_of!(NativeOwn, stamp)));
        self.g_jcc(cc::NE, miss);
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, multi_realm_off, 0);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::R9, r::R11, i(own + offset_of!(NativeOwn, value)));
        self.g_load(r::RAX, r::R9, 0);
    }

    /// The read of an Array receiver's named own data property (a match
    /// result's `index`) at the property site `site`, whose key is neither
    /// `length` nor index-like ([`crate::realm::array_named_key`]): what
    /// `Realm::array_named_data` answers. The receiver value at
    /// `[recv_base + recv_disp]` found in the realm's aux-link table
    /// (`Realm::aux_links`, which links only arrays that are not
    /// host-exotic), its auxiliary object (a checked walk: the table is a
    /// side table) a plain shaped object of the layout the site's
    /// `PropertyCache` last resolved the key in, and that slot an inline
    /// one: its value in `rax`. Otherwise to `miss`.
    ///
    /// Only once the site's own-property memo ([`NativeOwn`]) has been
    /// filled: until then the helper's read fills it, so a receiver the
    /// site keeps meeting takes that memo's shorter path
    /// ([`p_native_own_hit`](Self::p_native_own_hit)), and this path is
    /// left to the ever new ones (fresh match results). Clobbers `rax`,
    /// `rcx`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_array_named_hit(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (recv_base, recv_disp): (u8, i32),
        site: *const MethodSite,
        miss: Label,
    ) {
        use core::mem::offset_of;
        const _: () = assert!(crate::realm::AUX_LINKS == 256);
        const _: () = assert!(core::mem::size_of::<crate::realm::AuxLink>() == 16);
        let i = |v: usize| i32::try_from(v).expect("offset fits in i32");
        let links = i(crate::realm::Realm::jit_aux_links_offset());
        // SAFETY: the site is the compiled function's own, alive while it is
        // compiled, and only Rust code on this thread writes it.
        #[allow(unsafe_code)]
        let cache = unsafe { (*site).cache };
        self.g_movabs(r::R11, site as u64);
        self.p_cmp32_imm8(
            r::R11,
            i(offset_of!(MethodSite, native_own) + offset_of!(NativeOwn, fills)),
            0,
        );
        self.g_jcc(cc::E, miss);
        // r9 = &links[slot index & 255]
        self.g_load(r::R9, r::R15, realm_off);
        self.g_load(r::R9, r::R9, links);
        self.g_load(r::RAX, recv_base, recv_disp);
        self.raw(&[0x0f, 0xb6, 0xc8]); // movzx ecx, al
        self.raw(&[0x48, 0xc1, 0xe1, 0x04]); // shl rcx, 4
        self.raw(&[0x49, 0x01, 0xc9]); // add r9, rcx
        self.g_cmp_mem(r::RAX, r::R9, i(offset_of!(crate::realm::AuxLink, cell)));
        self.g_jcc(cc::NE, miss);
        // (The arena, whose load clobbers `rax` and `r11`, then the link.)
        self.p_arena(realm_off, &l.props);
        self.g_load(r::RAX, r::R9, i(offset_of!(crate::realm::AuxLink, aux)));
        self.p_slot_of(l, miss);
        self.p_object_not_exotic(l, miss);
        self.mov_rax_at_rcx(l.off_shape);
        self.g_movabs(r::R11, cache as u64);
        self.cmp_rax_at_r11(l.cache_shape_off);
        self.g_jcc(cc::NE, miss);
        self.mov_eax_at_r11(l.cache_slot_off);
        self.add_dword_at_r11_imm(l.cache_hits_off, 1);
        self.p_obj_slot_load_inline(l, miss, miss);
    }

    /// After a [`p_method_lookup`](Self::p_method_lookup) hit (`r11` the
    /// entry that hit): to `other` unless the entry is an absent one (the
    /// key on no object of the chain, see `ABSENT_SLOT`). Changes no
    /// register.
    pub(crate) fn p_hit_absent_or(&mut self, other: Label) {
        let slot = i32::try_from(core::mem::offset_of!(MethodEntry, slot)).expect("offset");
        self.g_mem(false, &[0x81], 7, r::R11, slot); // cmp dword [r11 + slot], imm32
        self.code
            .extend_from_slice(&(ABSENT_SLOT as i32).to_le_bytes());
        self.g_jcc(cc::NE, other);
    }

    /// The method lookup of a [`MethodSite`] (see its docs), on the receiver
    /// value at `[recv_base + recv_disp]`: on a hit, the method value in
    /// `rax`; otherwise to `miss`. Reads only; clobbers `rax`, `rcx`, `rdx`,
    /// `rsi`, `rdi`, `r8`–`r11`.
    pub(crate) fn p_method_lookup(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (recv_base, recv_disp): (u8, i32),
        site: *const MethodSite,
        miss: Label,
        getter: Option<Label>,
    ) {
        if self.lookup_sub_ok() {
            let sub = self.lookup_sub(l, realm_off, getter.is_some(), l.props.acc_getter);
            self.g_load(r::RSI, recv_base, recv_disp);
            self.lookup_sub_call(sub.full, site, miss, getter);
            return;
        }
        self.p_arena(realm_off, &l.props);
        self.g_load(r::RAX, recv_base, recv_disp);
        self.p_handle_check(miss);
        self.p_slot_rooted(l, r::RCX, miss);
        self.p_plain_shaped(l, miss);
        self.p_method_lookup_from(l, Some(site), miss, getter, l.props.acc_getter);
    }

    /// Whether a lookup emitted here may be a call of the body's shared
    /// lookup subroutine ([`LookupSub`]): only in out-of-line code, where
    /// the `call`/`ret` cost less than the code it saves.
    fn lookup_sub_ok(&self) -> bool {
        lookup_sub_enabled() && (self.in_cold() || self.ool_tail)
    }

    /// The body's [`LookupSub`] for these parameters (made once; placed by
    /// [`place_lookup_subs`](Self::place_lookup_subs)).
    fn lookup_sub(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        getter: bool,
        acc_field: i32,
    ) -> LookupSub {
        let pin = self.pin();
        if let Some(s) = self.lookup_subs.iter().find(|s| {
            s.pin == pin
                && s.realm_off == realm_off
                && s.getter == getter
                && s.acc_field == acc_field
        }) {
            return *s;
        }
        let s = LookupSub {
            pin,
            realm_off,
            acc_field,
            getter,
            layout: *l,
            full: self.new_label(),
            walked: self.new_label(),
        };
        self.lookup_subs.push(s);
        s
    }

    /// The call of a [`LookupSub`] entry (its receiver already in `rsi`, or
    /// its slot in `rcx`), and the branches on its outcome.
    fn lookup_sub_call(
        &mut self,
        entry: Label,
        site: *const MethodSite,
        miss: Label,
        getter: Option<Label>,
    ) {
        self.g_movabs(
            r::RDI,
            site as u64
                + u64::try_from(core::mem::offset_of!(MethodSite, entries)).expect("offset"),
        );
        self.g_call_label(entry);
        self.g_jcc(cc::B, miss);
        if let Some(g) = getter {
            self.g_jcc(cc::NE, g);
        }
    }

    /// Places every [`LookupSub`] the body asked for (after its code, where
    /// nothing falls through into them).
    pub(crate) fn place_lookup_subs(&mut self) {
        let subs = core::mem::take(&mut self.lookup_subs);
        if subs.is_empty() {
            return;
        }
        let pin = self.pin();
        for s in subs {
            self.set_pin(s.pin);
            let l = &s.layout;
            let (miss, getter, body) = (self.new_label(), self.new_label(), self.new_label());
            // The full entry: the receiver's value in `rsi`.
            self.bind(s.full);
            self.last_store = None;
            self.p_arena(s.realm_off, &l.props);
            self.g_mov(r::RAX, r::RSI);
            self.p_handle_check(miss);
            self.p_slot_rooted(l, r::RCX, miss);
            self.p_plain_shaped(l, miss);
            self.jmp(body);
            // The walked entry: its slot in `rcx`.
            self.bind(s.walked);
            self.last_store = None;
            self.p_arena(s.realm_off, &l.props);
            self.bind(body);
            self.p_method_lookup_from(l, None, miss, s.getter.then_some(getter), s.acc_field);
            // A hit: ZF set, CF clear.
            self.code.extend_from_slice(&[0x39, 0xe4, 0xc3]); // cmp esp, esp; ret
            if s.getter {
                // The getter: ZF and CF clear.
                self.bind(getter);
                self.code.extend_from_slice(&[0x85, 0xe4, 0xc3]); // test esp, esp; ret
            }
            // A miss: CF set.
            self.bind(miss);
            self.code.extend_from_slice(&[0xf9, 0xc3]); // stc; ret
        }
        self.set_pin(pin);
    }

    /// The receiver walk of [`p_method_lookup`](Self::p_method_lookup) alone:
    /// `rcx` = the live heap slot of the value at `[recv_base + recv_disp]`,
    /// an ordinary shaped object without the host-exotic flag, else to
    /// `miss`. Clobbers `rax`, `rdx`, `r8`, `r10`, `r11`.
    pub(crate) fn p_walk_plain(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (recv_base, recv_disp): (u8, i32),
        miss: Label,
    ) {
        self.p_arena(realm_off, &l.props);
        self.g_load(r::RAX, recv_base, recv_disp);
        self.p_handle_check(miss);
        self.p_slot_rooted(l, r::RCX, miss);
        self.p_plain_shaped(l, miss);
    }

    /// [`p_method_lookup`](Self::p_method_lookup) for a receiver already
    /// walked: `rcx` its live heap slot, an ordinary shaped object without the
    /// host-exotic flag (`p_plain_shaped`'s facts), with the arena reloaded
    /// here for the prototype levels.
    pub(crate) fn p_method_lookup_walked(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        site: *const MethodSite,
        miss: Label,
        getter: Option<Label>,
    ) {
        self.p_accessor_lookup_walked(l, realm_off, site, miss, getter, false);
    }

    /// [`p_method_lookup_walked`](Self::p_method_lookup_walked), whose
    /// accessor hit (`getter`) is the accessor's setter when `setter` (a
    /// property write's site, whose entries record only setters: see
    /// `MethodSite::fill_set`).
    pub(crate) fn p_accessor_lookup_walked(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        site: *const MethodSite,
        miss: Label,
        getter: Option<Label>,
        setter: bool,
    ) {
        let field = if setter {
            l.props.acc_setter
        } else {
            l.props.acc_getter
        };
        if self.lookup_sub_ok() {
            let sub = self.lookup_sub(l, realm_off, getter.is_some(), field);
            self.lookup_sub_call(sub.walked, site, miss, getter);
            return;
        }
        self.p_arena(realm_off, &l.props);
        self.p_method_lookup_from(l, Some(site), miss, getter, field);
    }

    /// The rest of a method lookup, from the walked receiver's slot in `rcx`
    /// and the arena in `r10` / `rdx`. On a hit, `r11` is the entry that hit
    /// and `rsi` is nonzero exactly when the value came through the entry's
    /// recorded holder address (`MethodEntry::value`, at a prototype level:
    /// what `call_seq::LookupMemo` can record). (`site`: `None` when its
    /// entries' address is in `rdi`, a [`LookupSub`]'s.)
    fn p_method_lookup_from(
        &mut self,
        l: &JitLayout,
        site: Option<*const MethodSite>,
        miss: Label,
        getter: Option<Label>,
        acc_field: i32,
    ) {
        use core::mem::{offset_of, size_of};
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        let level = |d: usize, f: usize| {
            i(offset_of!(MethodEntry, levels) + d * size_of::<ChainLevel>() + f)
        };
        // No accessors on the receiver: no `extra`, or an empty accessor list.
        let no_acc = self.new_label();
        self.g_load(r::R9, r::RCX, l.props.off_extra);
        self.g_test(r::R9);
        self.g_jcc(cc::E, no_acc);
        self.g_load(r::R9, r::R9, l.props.extra_rare);
        self.g_test(r::R9);
        self.g_jcc(cc::E, no_acc);
        self.g_load(r::R9, r::R9, l.props.rare_acc_len);
        self.g_test(r::R9);
        self.g_jcc(cc::NE, miss);
        self.bind(no_acc);
        // rsi = the receiver's slot, r11 = the way, edi = ways left.
        self.g_mov(r::RSI, r::RCX);
        match site {
            Some(site) => self.g_movabs(
                r::R11,
                site as u64 + u64::try_from(offset_of!(MethodSite, entries)).expect("offset"),
            ),
            None => self.g_mov(r::R11, r::RDI),
        }
        self.g_movabs(r::RDI, METHOD_WAYS as u64);
        let way = self.new_label();
        let next = self.new_label();
        let holder = self.new_label();
        let depth = i(offset_of!(MethodEntry, depth));
        self.bind(way);
        self.g_load(r::RAX, r::RSI, l.off_shape);
        self.g_cmp_mem(r::RAX, r::R11, i(offset_of!(MethodEntry, recv_shape)));
        self.g_jcc(cc::NE, next);
        self.g_mov(r::RCX, r::RSI);
        self.p_cmp32_imm8(r::R11, depth, 0);
        self.g_jcc(cc::E, holder);
        // The chain as validated at the entry's stamp, while the prototype
        // epoch still is the stamp: only the receiver's (unwatched) link to
        // it needs checking, and the holder is the recorded one. A stale
        // stamp is a miss: the helper revalidates and restamps the entry
        // (`MethodSite::fill`), keeping the walk out of the compiled code.
        self.p_load_proto_epoch(r::R9);
        self.g_cmp_mem(r::R9, r::R11, i(offset_of!(MethodEntry, stamp)));
        self.g_jcc(cc::NE, next);
        self.g_load(r::RAX, r::RCX, l.props.off_proto);
        self.g_cmp_mem(r::RAX, r::R11, level(0, offset_of!(ChainLevel, handle)));
        self.g_jcc(cc::NE, next);
        // The holder's value at its address as of the stamp, if recorded.
        let walk = self.new_label();
        let done = self.new_label();
        self.g_load(r::R9, r::R11, i(offset_of!(MethodEntry, value)));
        self.g_test(r::R9);
        self.g_jcc(cc::E, walk);
        self.g_load(r::RAX, r::R9, 0);
        self.p_cmp32_imm8(r::R11, i(offset_of!(MethodEntry, acc)), 0);
        self.g_jcc(cc::E, done);
        self.jmp(getter.unwrap_or(next));
        self.bind(walk);
        self.g_load(r::RAX, r::R11, i(offset_of!(MethodEntry, holder)));
        self.p_slot_of(l, next);
        // `rcx` = the holder's slot: its getter, or its `slot`-th value.
        self.bind(holder);
        let acc = i(offset_of!(MethodEntry, acc));
        let accessor = self.new_label();
        self.p_cmp32_imm8(r::R11, acc, 0);
        self.g_jcc(cc::NE, accessor);
        self.p_load32(r::RAX, r::R11, i(offset_of!(MethodEntry, slot)));
        self.p_obj_slot_addr(l, r::R9, next);
        self.g_load(r::RAX, r::R9, 0);
        self.g_movabs(r::RSI, 0);
        self.jmp(done);
        // The getter: entry `acc - 1` of the holder's accessor list.
        self.bind(accessor);
        if let Some(getter) = getter {
            self.p_load32(r::RAX, r::R11, acc);
            self.p_dec_eax();
            self.g_load(r::R9, r::RCX, l.props.off_extra);
            self.g_test(r::R9);
            self.g_jcc(cc::E, next);
            self.g_load(r::R9, r::R9, l.props.extra_rare);
            self.g_test(r::R9);
            self.g_jcc(cc::E, next);
            self.g_cmp_mem(r::RAX, r::R9, l.props.rare_acc_len);
            self.g_jcc(cc::AE, next);
            self.imul_rax_imm(l.props.acc_stride);
            self.g_load(r::R9, r::R9, l.props.rare_acc_ptr);
            self.p_add_rax_r9();
            self.g_load(r::RAX, r::RAX, acc_field);
            self.g_movabs(r::RSI, 0);
            self.jmp(getter);
        } else {
            self.jmp(next);
        }
        self.bind(next);
        self.g_lea(r::R11, r::R11, i(size_of::<MethodEntry>()));
        self.p_dec_edi();
        self.g_jcc(cc::NE, way);
        self.jmp(miss);
        self.bind(done);
    }

    /// After a [`p_method_lookup`](Self::p_method_lookup) hit (`r11` the
    /// entry that hit): to `other` unless the entry is of depth `0` (the
    /// receiver's own property). Changes no register.
    pub(crate) fn p_entry_depth_zero(&mut self, other: Label) {
        let depth = i32::try_from(core::mem::offset_of!(MethodEntry, depth)).expect("offset");
        self.p_cmp32_imm8(r::R11, depth, 0);
        self.g_jcc(cc::NE, other);
    }

    /// With a slot index (zero-extended) in `rax` and an object's heap slot in
    /// `rcx`: `dst` = the address of that property value — inline in the
    /// object for the first [`crate::object::INLINE_SLOTS`], else in its
    /// `extra` part's near spill, else in its far spill array — or to `miss`
    /// when the index is not below the object's slot count. Clobbers only
    /// `dst` (neither `rax` nor `rcx`).
    pub(crate) fn p_obj_slot_addr(&mut self, l: &JitLayout, dst: u8, miss: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        debug_assert!(dst != r::RAX && dst != r::RCX);
        self.p_load16(dst, r::RCX, l.off_slots_len);
        self.g_cmp(r::RAX, dst);
        self.g_jcc(cc::AE, miss);
        let spill = self.new_label();
        let far = self.new_label();
        let done = self.new_label();
        self.p_cmp32_imm(r::RAX, INLINE);
        self.g_jcc(cc::AE, spill);
        self.p_lea_index8(dst, r::RCX, r::RAX, l.off_inline);
        self.jmp(done);
        self.bind(spill);
        // A spilled slot means the object has its `extra` part.
        self.g_load(dst, r::RCX, l.props.off_extra);
        self.p_cmp32_imm(r::RAX, FAR_FROM);
        self.g_jcc(cc::AE, far);
        self.p_lea_index8(dst, dst, r::RAX, l.extra_near - 8 * INLINE);
        self.jmp(done);
        self.bind(far);
        self.g_load(dst, dst, l.extra_rare);
        self.g_load(dst, dst, l.rare_far_ptr);
        self.p_lea_index8(dst, dst, r::RAX, -8 * FAR_FROM);
        self.bind(done);
    }

    /// The inline hit of `Op::InitProp` through its transition cache at
    /// `cache` (a `PropertyCache`): exactly
    /// `Object::init_data_cached`'s cached add, for the object whose heap slot
    /// is `rcx` and the value at
    /// `[rbx + val_disp]`. It qualifies when the object is an ordinary shaped
    /// one with no `jit_flags`, extensible, neither frozen nor sealed, with no
    /// `extra` part (no accessors, attribute marks or key-order log), whose
    /// shape is the cached shape's parent, with room for the value inline and
    /// below the dictionary threshold, and when the store needs nothing from
    /// the write barrier. Then: the value goes into the next inline slot, the
    /// object adopts the cached shape (moving one strong count from the old
    /// shape to the new; the cached shape holds its parent, so the old one
    /// stays alive), its key epoch and the cache's hit count are bumped.
    /// Otherwise to `miss`, having changed nothing. Clobbers `rax`, `r8`,
    /// `r9`, `r11`.
    pub(crate) fn p_init_prop_inline(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        cache: u64,
        val_disp: i32,
        miss: Label,
    ) {
        self.p_add_guards(l, realm_off, miss);
        self.p_init_prop_commit(l, realm_off, cache, val_disp, miss);
    }

    /// [`Self::p_init_prop_inline`] on a **fresh literal** (the object in
    /// `[rbx + obj_disp]`, see `recv_cache::fresh_inits`): a live ordinary
    /// object no other code has seen, so neither the walk's handle,
    /// liveness and family checks nor the add guards only such code could
    /// break (flags, frozen, sealed, extensible) are needed; what the
    /// literal's own earlier definitions may have changed (a helper's add:
    /// shaped storage, the `extra` part, inline room, the dictionary
    /// threshold) is still checked. Leaves `rcx` at the object's heap slot.
    pub(crate) fn p_init_prop_fresh(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (obj_disp, val_disp): (i32, i32),
        cache: u64,
        miss: Label,
    ) {
        self.p_arena(realm_off, &l.props);
        self.g_load(r::RAX, r::RBX, obj_disp);
        self.p_zext_eax(); // rax = handle index
        self.p_index_to_slot(l);
        self.mov_rcx_rax(); // rcx = &Slot
        self.cmp_byte_at_rcx_imm(l.off_od_tag, l.obj_shaped_disc);
        self.jne(miss);
        self.p_add_room(l, realm_off, miss);
        self.p_init_prop_commit(l, realm_off, cache, val_disp, miss);
    }

    /// The transition-cache half of an inline literal-property add, after
    /// the guards (the object's heap slot in `rcx`).
    fn p_init_prop_commit(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        cache: u64,
        val_disp: i32,
        miss: Label,
    ) {
        let cache_shape = l.cache_shape_off;
        // The cached shape, whose parent must be the object's shape.
        self.g_movabs(r::R11, cache);
        self.g_load(r::R9, r::R11, cache_shape);
        self.g_test(r::R9);
        self.g_jcc(cc::E, miss);
        self.g_load(r::R8, r::R9, l.props.shape_parent);
        self.g_cmp_mem(r::R8, r::RCX, l.off_shape);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RAX, r::RBX, val_disp);
        // (`r9`: the cached shape, the add's result.)
        self.p_field_rep_add(l, (r::RAX, r::R9, r::R8, r::R11), miss);
        self.p_barrier_check(l, realm_off, miss);
        // Commit, and count the hit.
        self.g_movabs(r::R11, cache);
        self.p_add_commit(l, realm_off, cache_shape, val_disp);
        self.p_inc32_mem(r::R11, l.cache_hits_off);
    }

    /// For the array whose heap slot is `rcx`: to `miss` unless it has no
    /// side-table state (`crate::cell::ArrayElems`) — its `length` is its
    /// element count and its in-bounds elements are plain writable data
    /// properties. What `Realm::jit_array_len_is_dense` decides, from the
    /// cell alone. Every compiled store through it is in bounds, which
    /// `Realm::set_element` makes whatever the length (only a growth checks
    /// `max_array_len`), so a store (`set`) needs no length bound either.
    /// Clobbers `r8`, `r11`.
    pub(crate) fn p_array_plain(
        &mut self,
        l: &JitLayout,
        _realm_off: i32,
        _set: bool,
        miss: Label,
    ) {
        self.cmp_byte_at_rcx_imm(l.off_arr_side, 0);
        self.jne(miss);
    }

    /// For the array whose heap slot is `rcx`: to `miss` when a present
    /// (non-hole) element of it may not be its own plain data property —
    /// its indices may be the host's ([`crate::cell::ARRAY_SIDE_HOST_INDICES`],
    /// what `Realm::plain_array_get` tests). Side-table state of every other
    /// kind passes: named properties, a sparse length, an integrity mark or
    /// an explicit prototype leave a present dense element what it is, and
    /// a queue-mode array reads as empty by the inline rule (a miss). Only
    /// for an element read that fills no receiver-cache way (whose hits
    /// skip the checks: [`p_array_plain`](Self::p_array_plain) there).
    pub(crate) fn p_array_read_plain(&mut self, l: &JitLayout, miss: Label) {
        self.p_test_byte_imm(r::RCX, l.off_arr_side, crate::cell::ARRAY_SIDE_HOST_INDICES);
        self.jne(miss);
    }

    /// `movzx r32, byte [base+disp32]`.
    pub(crate) fn p_load8(&mut self, dst: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        let rex = 0x40 | (((dst >> 3) & 1) << 2) | ((base >> 3) & 1);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.extend_from_slice(&[0x0f, 0xb6]);
        self.modrm_disp(0x80 | ((dst & 7) << 3) | (base & 7), disp, true);
    }

    /// For the array whose heap slot is `rcx`: `reg` = its element count —
    /// the inline count, or the `Vec`'s length when the elements are there
    /// (`crate::cell::ArrayElems`). Clobbers only `reg` (and the flags).
    pub(crate) fn p_arr_len(&mut self, l: &JitLayout, reg: u8) {
        self.p_load8(reg, r::RCX, l.off_arr_inline_len);
        self.g_cmp_byte_reg_imm(reg, crate::cell::ARRAY_ON_HEAP);
        self.g_cmove_mem(reg, r::RCX, l.off_arr_len);
    }

    /// For the array whose heap slot is `rcx`: `r8` = its element count and
    /// `r11` = the address of its first element — in the cell, or the `Vec`'s
    /// buffer (`crate::cell::ArrayElems`). Branch-free. Clobbers only `r8`
    /// and `r11` (and the flags).
    pub(crate) fn p_arr_len_ptr(&mut self, l: &JitLayout) {
        self.p_load8(r::R8, r::RCX, l.off_arr_inline_len);
        self.g_lea(r::R11, r::RCX, l.off_arr_inline);
        self.g_cmp_byte_reg_imm(r::R8, crate::cell::ARRAY_ON_HEAP);
        self.g_cmove_mem(r::R8, r::RCX, l.off_arr_len);
        self.g_cmove_mem(r::R11, r::RCX, l.off_arr_ptr);
    }

    /// `cmove reg, [base+disp32]` (64-bit; the load happens either way).
    pub(crate) fn g_cmove_mem(&mut self, reg: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        let rex = 0x48 | (((reg >> 3) & 1) << 2) | ((base >> 3) & 1);
        self.code.extend_from_slice(&[rex, 0x0f, 0x44]);
        self.modrm_disp(0x80 | ((reg & 7) << 3) | (base & 7), disp, true);
    }

    /// The common guards of an inline property add, on the object whose heap
    /// slot is `rcx`: an ordinary shaped object with no `jit_flags`,
    /// extensible, neither frozen nor sealed (its whole flags byte zero),
    /// with no accessors, attribute marks or key-order log, with room for
    /// one more value inline or in the near spill and below the dictionary
    /// threshold (see [`Self::p_add_room`]). Else to `miss`. Clobbers `rax`,
    /// `r8`, `r9`.
    fn p_add_guards(&mut self, l: &JitLayout, realm_off: i32, miss: Label) {
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_object_disc);
        self.jne(miss);
        self.p_shaped_after_object(l, miss);
        self.cmp_byte_at_rcx_imm(l.props.off_jit_flags, 0);
        self.jne(miss);
        self.p_add_room(l, realm_off, miss);
    }

    /// The add guards an object's own data-property definitions can change
    /// (on the shaped object whose heap slot is `rcx`), leaving its slot count
    /// in `rax`: below the dictionary threshold, and either no `extra` part
    /// and room for one more value inline (or its inline slots just full and
    /// a part in the heap's pool for [`Self::p_add_commit`] to take), or an
    /// `extra` part recording no accessor, attribute mark or key-order log
    /// (only spilled values, and perhaps a class tag) and room for one more
    /// value inline or in its near spill. Else to `miss`. Clobbers `rax`,
    /// `r8`, `r9`.
    fn p_add_room(&mut self, l: &JitLayout, realm_off: i32, miss: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        let inline = self.new_label();
        let room = self.new_label();
        self.p_load16(r::RAX, r::RCX, l.off_slots_len);
        self.g_load(r::R9, r::RCX, l.props.off_extra);
        self.g_test(r::R9);
        self.g_jcc(cc::E, inline);
        let p = &l.props;
        self.p_extra_plain(l, miss);
        self.p_cmp32_imm(r::RAX, FAR_FROM);
        if far_adds_enabled() {
            // A far slot (out of line): room in the far `Vec`, or a pooled
            // rare part for its first value.
            let far = self.new_label();
            self.g_jcc(cc::AE, far);
            self.jmp(room);
            let cold = self.cold_begin();
            self.bind(far);
            self.p_far_room(l, realm_off, FarIdx::Len, miss);
            self.jmp(room);
            self.cold_end(cold);
        } else {
            self.g_jcc(cc::AE, miss);
            self.jmp(room);
        }
        self.bind(inline);
        self.p_cmp32_imm(r::RAX, INLINE);
        self.g_jcc(cc::B, room);
        self.g_jcc(cc::NE, miss);
        // The inline slots are full: the value starts the near spill, in a
        // pooled `extra` part.
        self.g_load(r::R8, r::R15, realm_off);
        self.g_load(r::R9, r::R8, p.pool_len);
        self.g_test(r::R9);
        self.g_jcc(cc::E, miss);
        self.bind(room);
        self.g_load(r::R8, r::R15, realm_off);
        self.g_cmp_mem(r::RAX, r::R8, l.props.dict_threshold);
        self.g_jcc(cc::AE, miss);
    }

    /// For the `extra` part in `r9`: to `miss` unless it records no
    /// accessor, attribute mark or key-order log (what
    /// `Object::is_plain_data_slot_or_absent` and the cached add check by
    /// key: none of it recorded at all). Clobbers `r8`.
    ///
    /// Those all live in the part's rare part, so a part without one (the
    /// common case) passes on one test. Clobbers `r8` and `r9`.
    fn p_extra_plain(&mut self, l: &JitLayout, miss: Label) {
        let ok = self.new_label();
        self.p_rare_plain(l, miss, ok);
        self.bind(ok);
    }

    /// [`Self::p_extra_plain`], on to `ok` when the part has no rare part,
    /// else falling through with the rare part in `r9` (having checked it).
    fn p_rare_plain(&mut self, l: &JitLayout, miss: Label, ok: Label) {
        let p = &l.props;
        self.g_load(r::R9, r::R9, p.extra_rare);
        self.g_test(r::R9);
        self.g_jcc(cc::E, ok);
        // (Each word is a length or a pointer: zero exactly when empty.)
        self.g_load(r::R8, r::R9, p.rare_acc_len);
        for off in core::iter::once(p.rare_key_order).chain(p.rare_marks_len) {
            self.g_or_mem(r::R8, r::R9, off);
        }
        self.g_test(r::R8);
        self.g_jcc(cc::NE, miss);
    }

    /// For the `extra` part in `r9`: to `miss` unless it holds nothing but
    /// spilled values (`ObjectExtra::only_spill`). Clobbers `r8` and `r9`.
    pub(crate) fn p_extra_only_spill(&mut self, l: &JitLayout, miss: Label) {
        let p = &l.props;
        let ok = self.new_label();
        self.p_cmp32_imm8(r::R9, p.extra_class_tag, -1);
        self.g_jcc(cc::NE, miss);
        self.p_rare_plain(l, miss, ok);
        self.g_load(r::R8, r::R9, p.rare_other_words[0]);
        self.g_or_mem(r::R8, r::R9, p.rare_other_words[1]);
        self.g_test(r::R8);
        self.g_jcc(cc::NE, miss);
        self.p_cmp32_imm8(r::R9, p.rare_hidden_prefix, 0);
        self.g_jcc(cc::NE, miss);
        self.bind(ok);
    }

    /// The commit of an inline property add to the object whose heap slot is
    /// `rcx` (past [`Self::p_add_room`]), taking it to the shape whose `Rc`
    /// word is at `[r11 + to_disp]` (a child of its current shape, which that
    /// child keeps alive) with the value at `[rbx + val_disp]` in its next
    /// slot, inline or in the near spill (whose count goes up too): the
    /// value, the count, the shape (one strong count moved from the old shape
    /// to the new) and the key epoch. An object without an `extra` part
    /// (`p_add_room` saw the pool non-empty) first takes the pool's last
    /// one — a fresh part, as `Object::extra_mut` would make. Clobbers
    /// `rax`, `r8`, `r9`.
    fn p_add_commit(&mut self, l: &JitLayout, realm_off: i32, to_disp: i32, val_disp: i32) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        let put = self.new_label();
        let have = self.new_label();
        let p = &l.props;
        self.p_load16(r::RAX, r::RCX, l.off_slots_len);
        self.p_lea_index8(r::R9, r::RCX, r::RAX, l.off_inline);
        self.p_cmp32_imm(r::RAX, INLINE);
        self.g_jcc(cc::B, put);
        // A near-spill slot: `p_add_room` saw the `extra` part, or a
        // non-empty pool to take one from.
        self.g_load(r::R9, r::RCX, p.off_extra);
        self.g_test(r::R9);
        self.g_jcc(cc::NE, have);
        self.g_load(r::R8, r::R15, realm_off);
        self.g_load(r::R9, r::R8, p.pool_len);
        self.code.extend_from_slice(&[0x49, 0xff, 0xc9]); // dec r9
        self.g_store(r::R8, p.pool_len, r::R9);
        self.g_load(r::R8, r::R8, p.pool_ptr);
        self.p_load_index8(r::R9, r::R8, r::R9, 0);
        self.g_store(r::RCX, p.off_extra, r::R9);
        self.bind(have);
        if far_adds_enabled() {
            // A far slot (`p_add_room` saw room for it): out of line.
            let far = self.new_label();
            self.p_cmp32_imm(r::RAX, FAR_FROM);
            self.g_jcc(cc::AE, far);
            self.p_lea_index8(r::R9, r::R9, r::RAX, l.extra_near - 8 * INLINE);
            self.jmp(put);
            let cold = self.cold_begin();
            self.bind(far);
            self.p_far_take(l, realm_off, FarIdx::Len);
            self.p_lea_index8(r::R9, r::R9, r::RAX, -8 * FAR_FROM);
            self.jmp(put);
            self.cold_end(cold);
        } else {
            self.p_lea_index8(r::R9, r::R9, r::RAX, l.extra_near - 8 * INLINE);
        }
        self.bind(put);
        self.g_load(r::R8, r::RBX, val_disp);
        self.g_store(r::R9, 0, r::R8);
        self.p_inc16_mem(r::RCX, l.off_slots_len);
        self.g_load(r::R9, r::R11, to_disp);
        self.g_inc_mem(r::R9, l.props.rc_strong);
        self.g_load(r::R8, r::RCX, l.off_shape);
        self.g_dec_mem(r::R8, l.props.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R9);
        self.p_inc32_mem(r::RCX, l.props.off_epoch);
    }

    /// For an add of far value `j` (slot `FAR_FROM + j`) to the object
    /// whose heap slot is `rcx` (which has its `extra` part, every earlier
    /// spilled slot being in use, and passed [`Self::p_extra_plain`]): to
    /// `miss` unless the value can go straight into the far spill — the
    /// part has a rare part whose far `Vec` holds exactly `j` values and
    /// has room for one more, or (`j == 0`) none yet and the heap's
    /// rare-part pool has one to give it (see [`Self::p_far_take`]). Keeps
    /// `rax`; clobbers `r8`, `r9`.
    pub(crate) fn p_far_room(&mut self, l: &JitLayout, realm_off: i32, j: FarIdx, miss: Label) {
        self.p_far_room_n(l, realm_off, (j, 1), (false, false), miss);
    }

    /// [`Self::p_far_room`] for `n` far values from index `j` on (`n > 1`
    /// only with an immediate `j`): the far `Vec` holds exactly `j` values
    /// and has room for `n` more, or (`j == 0`) the object has no rare part
    /// and the pool's last one has room for `n` (every pooled part has room
    /// for one). `plain`: a rare part found must also record no accessor,
    /// attribute mark or key-order log (as [`Self::p_extra_plain`] checks).
    /// `maybe_bare`: the object may have no `extra` part yet (`j == 0`
    /// only), which counts as no rare part. Keeps `rax`; clobbers `r8`,
    /// `r9`.
    pub(crate) fn p_far_room_n(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (j, n): (FarIdx, i32),
        (plain, maybe_bare): (bool, bool),
        miss: Label,
    ) {
        debug_assert!(
            n == 1 || matches!(j, FarIdx::Imm(_)),
            "a run's index is known"
        );
        let none = self.new_label();
        let ok = self.new_label();
        self.g_load(r::R9, r::RCX, l.props.off_extra);
        if maybe_bare {
            debug_assert!(
                matches!(j, FarIdx::Imm(0)),
                "a bare object's first far value"
            );
            self.g_test(r::R9);
            self.g_jcc(cc::E, none);
        }
        self.g_load(r::R9, r::R9, l.extra_rare);
        self.g_test(r::R9);
        self.g_jcc(cc::E, none);
        if plain {
            let p = &l.props;
            self.g_load(r::R8, r::R9, p.rare_acc_len);
            for off in core::iter::once(p.rare_key_order).chain(p.rare_marks_len) {
                self.g_or_mem(r::R8, r::R9, off);
            }
            self.g_test(r::R8);
            self.g_jcc(cc::NE, miss);
        }
        match j {
            FarIdx::Len => self.g_lea(r::R8, r::RAX, -FAR_FROM),
            FarIdx::Imm(j) => self.g_movabs(r::R8, u64::from(j.cast_unsigned())),
        }
        self.g_cmp_mem(r::R8, r::R9, l.rare_far_len);
        self.g_jcc(cc::NE, miss);
        if n > 1 {
            self.g_lea(r::R8, r::R8, n - 1);
        }
        self.g_cmp_mem(r::R8, r::R9, l.rare_far_cap);
        self.g_jcc(cc::AE, miss);
        self.jmp(ok);
        self.bind(none);
        match j {
            FarIdx::Len => {
                self.p_cmp32_imm(r::RAX, FAR_FROM);
                self.g_jcc(cc::NE, miss);
            }
            FarIdx::Imm(0) => {}
            FarIdx::Imm(_) => self.jmp(miss),
        }
        self.g_load(r::R8, r::R15, realm_off);
        self.g_load(r::R9, r::R8, l.props.rare_pool_len);
        self.g_test(r::R9);
        self.g_jcc(cc::E, miss);
        if n > 1 {
            // The pool's last part (the one `p_far_take` pops) has room.
            self.g_load(r::R8, r::R8, l.props.rare_pool_ptr);
            self.p_load_index8(r::R9, r::R8, r::R9, -8);
            self.p_cmp_mem_imm32(r::R9, l.rare_far_cap, n);
            self.g_jcc(cc::B, miss);
        }
        self.bind(ok);
    }

    /// `cmp qword [base+disp32], imm32` (sign-extended).
    pub(crate) fn p_cmp_mem_imm32(&mut self, base: u8, disp: i32, imm: i32) {
        self.g_mem(true, &[0x81], 7, base, disp);
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    /// The far half of an add's commit, past [`Self::p_far_room`] (nothing
    /// having run since): `r9` = the far `Vec`'s data pointer, its length
    /// now `j + 1` (the caller stores the value at index `j`), the
    /// object's (`rcx`) part first given the rare-part pool's last part
    /// when it has none. Keeps `rax`; clobbers `r8`.
    pub(crate) fn p_far_take(&mut self, l: &JitLayout, realm_off: i32, j: FarIdx) {
        self.p_far_take_n(l, realm_off, (j, 1));
    }

    /// [`Self::p_far_take`] for `n` values from index `j` on, past
    /// [`Self::p_far_room_n`] (the object now has its `extra` part): the
    /// far `Vec`'s length becomes `j + n`. Keeps `rax`; clobbers `r8`.
    pub(crate) fn p_far_take_n(&mut self, l: &JitLayout, realm_off: i32, (j, n): (FarIdx, i32)) {
        let p = &l.props;
        let have = self.new_label();
        self.g_load(r::R9, r::RCX, p.off_extra);
        self.g_load(r::R9, r::R9, l.extra_rare);
        self.g_test(r::R9);
        self.g_jcc(cc::NE, have);
        // Pop the pool's last rare part (an empty one with far room) into
        // the object's part.
        self.g_load(r::R8, r::R15, realm_off);
        self.g_load(r::R9, r::R8, p.rare_pool_len);
        self.code.extend_from_slice(&[0x49, 0xff, 0xc9]); // dec r9
        self.g_store(r::R8, p.rare_pool_len, r::R9);
        self.g_load(r::R8, r::R8, p.rare_pool_ptr);
        self.p_load_index8(r::R9, r::R8, r::R9, 0);
        self.g_load(r::R8, r::RCX, p.off_extra);
        self.g_store(r::R8, l.extra_rare, r::R9);
        self.bind(have);
        match j {
            FarIdx::Len => self.g_inc_mem(r::R9, l.rare_far_len),
            FarIdx::Imm(j) => self.g_store_imm32(r::R9, l.rare_far_len, j + n),
        }
        self.g_load(r::R9, r::R9, l.rare_far_ptr);
    }

    /// Takes the heap's pool's last `extra` part (the pool is non-empty, and
    /// the realm in `r9`) for the object whose heap slot is `rcx`, which has
    /// none: `dst` = the part, now in the object's `extra` field — a fresh
    /// one, as `Object::extra_mut` would make. Clobbers `tmp`.
    pub(crate) fn p_take_pooled_part(&mut self, l: &JitLayout, dst: u8, tmp: u8) {
        let p = &l.props;
        self.g_load(dst, r::R9, p.pool_len);
        self.g_dec(dst);
        self.g_store(r::R9, p.pool_len, dst);
        self.g_load(tmp, r::R9, p.pool_ptr);
        self.p_load_index8(dst, tmp, dst, 0);
        self.g_store(r::RCX, p.off_extra, dst);
    }

    /// To `miss` unless `site`'s add cache is armed (a cheap test before
    /// [`Self::p_add_prop_inline`]'s receiver walk). Clobbers `r11`.
    pub(crate) fn p_add_armed(&mut self, site: *const MethodSite, miss: Label) {
        let from = i32::try_from(
            core::mem::offset_of!(MethodSite, add) + core::mem::offset_of!(AddEntry, from),
        )
        .expect("site offset fits in i32");
        self.g_movabs(r::R11, site as u64);
        self.g_load(r::R11, r::R11, from);
        self.g_test(r::R11);
        self.g_jcc(cc::E, miss);
    }

    /// The inline hit of a [`MethodSite`]'s add cache ([`AddEntry`]; what
    /// `MethodSite::try_add` and then `Realm::jit_add_transition` do), for the
    /// object whose heap slot is `rcx` (arena base in `r10`, length in `rdx`)
    /// and the value at `[rbx + val_disp]`: the object passes
    /// [`Self::p_add_guards`] and has the entry's `from` shape; each of the
    /// entry's `depth` prototype levels is still the recorded object, ordinary
    /// and non-exotic, with the recorded shape and key epoch; the chain ends
    /// there; and the store needs nothing from the write barrier. Then the
    /// add is made ([`Self::p_add_commit`]); otherwise to `miss`, having
    /// changed nothing. Clobbers `rax`, `rcx`, `rsi`, `r8`, `r9`, `r11`.
    ///
    /// `walked`: the object is already known to be an ordinary shaped,
    /// non-exotic object, neither frozen nor carrying `jit_flags` other
    /// than the watched flag (an in-place store's guards passed before its
    /// shape missed), so only the rest of the add guards are checked, and
    /// that it is not watched.
    pub(crate) fn p_add_prop_inline(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        site: *const MethodSite,
        val_disp: i32,
        miss: Label,
        walked: bool,
    ) {
        use core::mem::offset_of;
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        let add = offset_of!(MethodSite, add);
        let from = i(add + offset_of!(AddEntry, from));
        let to = i(add + offset_of!(AddEntry, to));
        self.g_movabs(r::R11, site as u64);
        if walked {
            // (The store guards let a watched object through — a value is
            // no part of its layout — but an add changes the layout, which
            // only the helper's add reports: `Object::layout_changed`.)
            self.p_test_byte_imm(r::RCX, l.props.off_jit_flags, FLAGS_NO_ADD | FLAG_WATCHED);
            self.jne(miss);
            self.p_add_room(l, realm_off, miss);
        } else {
            self.p_add_guards(l, realm_off, miss);
        }
        self.g_load(r::R9, r::R11, from);
        self.g_test(r::R9);
        self.g_jcc(cc::E, miss);
        self.g_cmp_mem(r::R9, r::RCX, l.off_shape);
        self.g_jcc(cc::NE, miss);
        // (`to` is set whenever `from` is: `fill_add` stores both.)
        self.p_add_chain(l, miss);
        self.g_load(r::RAX, r::RBX, val_disp);
        self.g_load(r::R9, r::R11, to);
        self.p_field_rep_add(l, (r::RAX, r::R9, r::R8, r::R11), miss);
        self.p_barrier_check(l, realm_off, miss);
        self.g_movabs(r::R11, site as u64);
        self.p_add_commit(l, realm_off, to, val_disp);
    }

    /// An add site's transition **compiled in** (`b`, see [`BakedAdd`]), for
    /// the walked ordinary shaped object whose heap slot is `rcx` and the
    /// value at `[rbx + val_disp]`: the object's whole flags byte is zero, its
    /// shape is `b.from` (which fixes its slot count, so where the new value
    /// goes), its `extra` part (when it has one) records only spilled values,
    /// a part is at hand when the value starts the near spill, the count is
    /// below the dictionary threshold, the site's add entry vouches for the
    /// prototype chain ([`Self::p_add_chain`]) and the store needs nothing
    /// from the write barrier. Then the add is made, as
    /// [`Self::p_add_commit`] would make it; otherwise to `miss` (`rcx`
    /// kept) or, when the write barrier would need doing, to
    /// `barrier_miss` (`rcx` clobbered), having changed nothing. Clobbers
    /// `rax`, `rdx`, `rsi`, `r8`–`r11`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn p_add_baked(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        site: *const MethodSite,
        b: BakedAdd,
        val_disp: i32,
        miss: Label,
        barrier_miss: Label,
    ) {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        let far = b.slot >= FAR_FROM as u32;
        debug_assert!(
            !far || far_adds_enabled(),
            "a baked add's slot is inline or near, or far adds are on"
        );
        let p = &l.props;
        let slot = i32::try_from(b.slot).expect("a small slot");
        self.cmp_byte_at_rcx_imm(p.off_jit_flags, 0);
        self.jne(miss);
        self.g_movabs(r::R11, b.from);
        self.g_cmp_mem(r::R11, r::RCX, l.off_shape);
        self.g_jcc(cc::NE, miss);
        // The `extra` part.
        let plain = self.new_label();
        self.g_load(r::R9, r::RCX, p.off_extra);
        self.g_test(r::R9);
        if b.slot > INLINE {
            // (A shape this long has its spilled values in one.)
            self.g_jcc(cc::E, miss);
        } else {
            self.g_jcc(cc::E, plain);
        }
        self.p_extra_plain(l, miss);
        if b.slot == INLINE {
            let have = self.new_label();
            self.jmp(have);
            self.bind(plain);
            // None yet: the pool must have one.
            self.g_load(r::R8, r::R15, realm_off);
            self.g_load(r::R8, r::R8, p.pool_len);
            self.g_test(r::R8);
            self.g_jcc(cc::E, miss);
            self.bind(have);
        } else {
            self.bind(plain);
        }
        if far {
            // (The rare part, when there is one, passed `p_extra_plain`.)
            self.p_far_room_n(
                l,
                realm_off,
                (FarIdx::Imm(slot - FAR_FROM), 1),
                (false, false),
                miss,
            );
        }
        // Below the dictionary threshold.
        self.g_load(r::R8, r::R15, realm_off);
        self.g_load(r::R8, r::R8, p.dict_threshold);
        self.g_cmp_imm(r::R8, slot);
        self.g_jcc(cc::BE, miss);
        self.g_movabs(r::R11, site as u64);
        self.p_add_chain(l, miss);
        self.g_load(r::RAX, r::RBX, val_disp);
        if b.num {
            self.p_field_rep_const(l, (r::RAX, r::R8), b.to, b.slot, barrier_miss);
        }
        self.p_barrier_check(l, realm_off, barrier_miss);
        // Commit: the value, the count, the shape, the key epoch.
        if far {
            self.p_far_take_n(l, realm_off, (FarIdx::Imm(slot - FAR_FROM), 1));
            self.g_load(r::R8, r::RBX, val_disp);
            self.g_store(r::R9, 8 * (slot - FAR_FROM), r::R8);
        } else if b.slot < INLINE {
            self.g_load(r::R8, r::RBX, val_disp);
            self.g_store(r::RCX, l.off_inline + 8 * slot, r::R8);
        } else {
            self.g_load(r::R8, r::RBX, val_disp);
            self.g_load(r::R9, r::RCX, p.off_extra);
            if b.slot == INLINE {
                let have = self.new_label();
                self.g_test(r::R9);
                self.g_jcc(cc::NE, have);
                // Take the pool's last part (`Object::extra_mut`'s fresh one).
                self.g_load(r::R10, r::R15, realm_off);
                self.g_load(r::R9, r::R10, p.pool_len);
                self.code.extend_from_slice(&[0x49, 0xff, 0xc9]); // dec r9
                self.g_store(r::R10, p.pool_len, r::R9);
                self.g_load(r::R10, r::R10, p.pool_ptr);
                self.p_load_index8(r::R9, r::R10, r::R9, 0);
                self.g_store(r::RCX, p.off_extra, r::R9);
                self.bind(have);
            }
            self.g_store(r::R9, l.extra_near + 8 * (slot - INLINE as i32), r::R8);
        }
        self.p_inc16_mem(r::RCX, l.off_slots_len);
        self.g_movabs(r::R9, b.to);
        self.g_inc_mem(r::R9, p.rc_strong);
        self.g_movabs(r::R8, b.from);
        self.g_dec_mem(r::R8, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R9);
        self.p_inc32_mem(r::RCX, p.off_epoch);
    }

    /// [`Self::p_add_baked`] for a **fresh** object (`rcx` its heap slot): one
    /// an inlined `new`'s guard allocated (`p_alloc_object`: ordinary, flags
    /// byte zero, no `extra` part, young, with no incremental marking
    /// running) to which no Rust code has run since and nothing but the
    /// fast paths of this chain's earlier adds has been done
    /// (`recv_cache::fresh_adds`, which the caller checks dynamically too).
    /// So the flags, the `extra` part and the write barrier need no test
    /// (a young container with no marking running needs nothing from it);
    /// the shape is compared only for the chain's `first` add (the root
    /// shape the allocation gave it), each later one taking the shape its
    /// predecessor left (the caller checks `b.from` is that one's `to`).
    /// What may have changed since the allocation is checked as there: the
    /// dictionary threshold, and the prototype chain by the site's add entry
    /// ([`Self::p_add_chain`]) — unless `proven`: the chain's first add made
    /// [`Self::p_add_fresh_prelude`]'s checks for this add too (and, the way
    /// still holding the object, no Rust code has run since to change what
    /// they read). Then the add is made; otherwise to `miss`, having changed
    /// nothing. Clobbers `rax`, `rsi`, `r8`, `r9`, `r11`.
    ///
    /// `k` is how many adds of the chain come before this one: the object
    /// then has `k` slots and key epoch `k` (`Object::new` makes both `0`,
    /// as `p_alloc_object` does, and each earlier add of the chain bumped
    /// both), so when this add's slot is the `k`th the commit stores both
    /// counts, `k + 1`, at once rather than bumping each.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn p_add_fresh(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        site: *const MethodSite,
        b: BakedAdd,
        (first, proven, k): (bool, bool, u32),
        (val_disp, number): (i32, bool),
        miss: Label,
    ) {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        let far = b.slot >= FAR_FROM as u32;
        assert!(
            !far || far_adds_enabled(),
            "a fresh add's slot is inline or near, or far adds are on"
        );
        let p = &l.props;
        let slot = i32::try_from(b.slot).expect("a small slot");
        if first {
            self.g_movabs(r::R11, b.from);
            self.g_cmp_mem(r::R11, r::RCX, l.off_shape);
            self.g_jcc(cc::NE, miss);
        }
        if !proven {
            // Below the dictionary threshold.
            self.g_load(r::R8, r::R15, realm_off);
            self.g_load(r::R8, r::R8, p.dict_threshold);
            self.g_cmp_imm(r::R8, slot);
            self.g_jcc(cc::BE, miss);
            // (A define, with no site, never consults the prototype chain.)
            if !site.is_null() {
                self.g_movabs(r::R11, site as u64);
                self.p_add_chain(l, miss);
            }
        }
        // (A value proven a Number keeps the slot's record.)
        if b.num && !number {
            self.g_load(r::RAX, r::RBX, val_disp);
            self.p_field_rep_const(l, (r::RAX, r::R8), b.to, b.slot, miss);
        }
        // A near-spill value's `extra` part (`r11`); a far value's room
        // (the object, fresh, has only what this chain's fast paths gave
        // it: a rare part from the pool, if any).
        if far {
            let j = FarIdx::Imm(slot - FAR_FROM);
            self.p_far_room_n(l, realm_off, (j, 1), (false, false), miss);
            self.p_far_take_n(l, realm_off, (j, 1));
            self.g_load(r::R8, r::RBX, val_disp);
            self.g_store(r::R9, 8 * (slot - FAR_FROM), r::R8);
        } else {
            self.p_fresh_part(l, realm_off, core::iter::once(b.slot), miss);
            // Commit: the value, the count, the shape, the key epoch.
            self.g_load(r::R8, r::RBX, val_disp);
            if b.slot < INLINE {
                self.g_store(r::RCX, l.off_inline + 8 * slot, r::R8);
            } else {
                self.g_store(r::R11, l.extra_near + 8 * (slot - INLINE as i32), r::R8);
            }
        }
        // (Both counts at once: the 16-bit count and the epoch's low half
        // are adjacent, and the epoch's high half stays `0`.)
        let both = b.slot == k && k < 0xffff && p.off_epoch == l.off_slots_len + 2;
        if both {
            let n = k + 1;
            self.p_store_rcx_imm(4, l.off_slots_len, n | n << 16);
        } else {
            self.p_inc16_mem(r::RCX, l.off_slots_len);
        }
        self.g_movabs(r::R9, b.to);
        self.g_inc_mem(r::R9, p.rc_strong);
        self.g_movabs(r::R8, b.from);
        self.g_dec_mem(r::R8, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R9);
        if !both {
            self.p_inc32_mem(r::RCX, p.off_epoch);
        }
    }

    /// What the adds of a fresh chain ([`Self::p_add_fresh`]) check of the
    /// world outside the object, made once by the chain's first add for all
    /// of them (`sites`, the chain's sites in order, the first being the
    /// chain's head; `max_slot` the largest slot any of them adds): the
    /// dictionary threshold is above `max_slot`, and the prototype chain of
    /// the object (`rcx`) is proved for every site — by the head site's
    /// [`RunProof`], else by each site's add entry as [`Self::p_add_chain`]
    /// checks it (which then records the proof). Rust code alone changes
    /// either (the threshold; a prototype's layout, which bumps the
    /// prototype epoch; the object's `[[Prototype]]`), and a later add of
    /// the chain takes its fast path only while the allocation's way still
    /// holds the object — no call since — so the checks hold for it too.
    /// Otherwise to `miss`, having changed nothing, with `rcx` kept.
    /// Clobbers `rsi`, `r8`, `r9`, `r11`.
    pub(crate) fn p_add_fresh_prelude(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        sites: &[*const MethodSite],
        max_slot: u32,
        miss: Label,
    ) {
        if !sites.is_empty() {
            self.g_load(r::RSI, r::RCX, l.props.off_proto);
        }
        self.p_add_fresh_proof(l, realm_off, sites, max_slot, miss);
    }

    /// [`Self::p_add_fresh_proof_with`], the realm loaded into `r8` (which
    /// it then clobbers, as `r9` and `r11`).
    pub(crate) fn p_add_fresh_proof(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        sites: &[*const MethodSite],
        max_slot: u32,
        miss: Label,
    ) {
        self.g_load(r::R8, r::R15, realm_off);
        self.p_add_fresh_proof_with(l, (r::R8, r::R8, r::R9), sites, max_slot, miss);
    }

    /// [`Self::p_add_fresh_prelude`]'s checks for an object whose
    /// `[[Prototype]]` (a raw handle) is in `rsi` (kept), before the object
    /// exists: what the pre-initialised allocation of an inlined `new`
    /// (`Self::p_alloc_object_preinit`) checks of the world outside it.
    /// Otherwise to `miss`, having changed nothing. Clobbers `r8`, `r9`,
    /// `r11`.
    ///
    /// (`_with`: the realm already in register `realm` (kept, unless it is
    /// `scratch`), `scratch` and `epoch` the two other registers it
    /// clobbers besides `r11`.)
    pub(crate) fn p_add_fresh_proof_with(
        &mut self,
        l: &JitLayout,
        (realm, scratch, epoch): (u8, u8, u8),
        sites: &[*const MethodSite],
        max_slot: u32,
        miss: Label,
    ) {
        use core::mem::offset_of;
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        let p = &l.props;
        // Below the dictionary threshold.
        self.g_load(scratch, realm, p.dict_threshold);
        self.g_cmp_imm(scratch, i32::try_from(max_slot).expect("a small slot"));
        self.g_jcc(cc::BE, miss);
        // (A chain of defines alone has no prototype chain to prove.)
        let Some(&head) = sites.first() else {
            return;
        };
        // The prototype chain: the chain's proof, else every site's entry.
        let run_off = offset_of!(MethodSite, run);
        let proof_stamp = i(run_off + offset_of!(RunProof, stamp));
        let proof_proto = i(run_off + offset_of!(RunProof, proto));
        let add = offset_of!(MethodSite, add);
        let depth = i(add + offset_of!(AddEntry, depth));
        let stamp = i(add + offset_of!(AddEntry, stamp));
        let level0 = i(add + offset_of!(AddEntry, levels) + offset_of!(ChainLevel, handle));
        let proved = self.new_label();
        self.g_movabs(r::R11, head as u64);
        self.p_load_proto_epoch(epoch);
        let validate = self.new_label();
        self.g_cmp_mem(epoch, r::R11, proof_stamp);
        self.g_jcc(cc::NE, validate);
        self.g_cmp_mem(r::RSI, r::R11, proof_proto);
        self.g_jcc(cc::E, proved);
        self.bind(validate);
        for &site in sites {
            self.g_movabs(r::R11, site as u64);
            // (A chain of no object never matches: the object has a
            // prototype.)
            self.p_cmp32_imm8(r::R11, depth, 0);
            self.g_jcc(cc::E, miss);
            self.g_cmp_mem(epoch, r::R11, stamp);
            self.g_jcc(cc::NE, miss);
            self.g_cmp_mem(r::RSI, r::R11, level0);
            self.g_jcc(cc::NE, miss);
        }
        self.g_movabs(r::R11, head as u64);
        self.g_store(r::R11, proof_stamp, epoch);
        self.g_store(r::R11, proof_proto, r::RSI);
        self.bind(proved);
    }

    /// The adds of a whole straight run of a fresh chain
    /// ([`Self::p_add_fresh`]) at once, past the chain's
    /// [`Self::p_add_fresh_prelude`] (which covers every add of the run):
    /// `run` is, per add in order, `(add, value displacement, whether the
    /// value is proven a Number)`, the first being the chain's first add and
    /// each later one's `from` its predecessor's `to` (the caller's to
    /// check), every slot inline or in the near spill. The object (`rcx`) goes
    /// straight from the allocation's root shape to the run's last layout:
    /// when its shape is the first add's `from`, every value keeps the last
    /// layout's record of its Number-only slots, and (when a value starts
    /// the near spill) the object has its `extra` part or the heap's pool
    /// one to give it. All of that is checked before anything is
    /// written, so the result is the one the run's adds make one by one
    /// (none of them can run code or throw once their checks hold);
    /// otherwise to `miss`, having changed nothing, with `rcx` kept.
    /// Clobbers `rax`, `r8`, `r9`, `r11`.
    pub(crate) fn p_add_fresh_run(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        run: &[(BakedAdd, i32, bool)],
        miss: Label,
    ) {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        let (Some(&(first, _, _)), Some(&(last, _, _))) = (run.first(), run.last()) else {
            return;
        };
        let far = Self::run_far(run.iter().map(|&(b, _, _)| b.slot));
        assert!(
            far.is_none() || far_adds_enabled(),
            "a fresh run's slots are inline or near, or far adds are on"
        );
        let p = &l.props;
        self.g_movabs(r::R11, first.from);
        self.g_cmp_mem(r::R11, r::RCX, l.off_shape);
        self.g_jcc(cc::NE, miss);
        // The values against the result's record of its Number-only slots
        // (a value proven a Number keeps any).
        for &(b, d, number) in run {
            if !number && b.slot < 64 && last.num_mask & (1 << b.slot) != 0 {
                self.g_load(r::RAX, r::RBX, d);
                self.p_field_rep_const(l, (r::RAX, r::R8), last.to, b.slot, miss);
            }
        }
        // Room for the far values (before anything is written).
        if let Some((j, n)) = far {
            let bare = first.slot <= INLINE;
            self.p_far_room_n(l, realm_off, (FarIdx::Imm(j), n), (false, bare), miss);
        }
        // The `extra` part the near values go to (`r11`).
        self.p_fresh_part(l, realm_off, run.iter().map(|&(b, _, _)| b.slot), miss);
        // The far `Vec` the far values go to (`r9`).
        if let Some((j, n)) = far {
            self.p_far_take_n(l, realm_off, (FarIdx::Imm(j), n));
        }
        // Commit: the values, the count, the shape, the key epoch.
        for &(b, d, _) in run {
            let slot = i32::try_from(b.slot).expect("a small slot");
            self.g_load(r::R8, r::RBX, d);
            if b.slot < INLINE {
                self.g_store(r::RCX, l.off_inline + 8 * slot, r::R8);
            } else if slot < FAR_FROM {
                self.g_store(r::R11, l.extra_near + 8 * (slot - INLINE as i32), r::R8);
            } else {
                self.g_store(r::R9, 8 * (slot - FAR_FROM), r::R8);
            }
        }
        let n = i8::try_from(run.len()).expect("a short run");
        self.p_add16_mem_imm8(r::RCX, l.off_slots_len, n);
        self.g_movabs(r::R9, last.to);
        self.g_inc_mem(r::R9, p.rc_strong);
        self.g_movabs(r::R8, first.from);
        self.g_dec_mem(r::R8, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R9);
        self.p_add32_mem_imm8(r::RCX, p.off_epoch, n);
    }

    /// The far values among the contiguous ascending slots `slots`: the
    /// first one's far index and how many there are, or `None` for none.
    pub(crate) fn run_far(slots: impl Iterator<Item = u32>) -> Option<(i32, i32)> {
        let mut out: Option<(i32, i32)> = None;
        for s in slots.filter(|&s| s >= FAR_FROM.cast_unsigned()) {
            let j = i32::try_from(s).expect("a small slot") - FAR_FROM;
            out = Some(out.map_or((j, 1), |(j0, n)| (j0, n + 1)));
        }
        out
    }

    /// For the adds of a fresh chain (into the object whose heap slot is
    /// `rcx`) of the slots `slots`, the last check before their commit: when
    /// one of them is in the near spill, `r11` = the object's `extra` part —
    /// its own (it has one when its slot count is past the inline room, so
    /// when the first such slot is not among `slots`), else, when the first
    /// spilled slot is among them and the object has none yet, the heap's
    /// pool's last part, taken for the object (to `miss`, having changed
    /// nothing, when the pool is empty). Clobbers `rax`, `r9` and `r11`.
    fn p_fresh_part(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        mut slots: impl Iterator<Item = u32> + Clone,
        miss: Label,
    ) {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        if !slots.clone().any(|s| s >= INLINE) {
            return;
        }
        self.g_load(r::R11, r::RCX, l.props.off_extra);
        if slots.any(|s| s == INLINE) {
            let have = self.new_label();
            self.g_test(r::R11);
            self.g_jcc(cc::NE, have);
            self.g_load(r::R9, r::R15, realm_off);
            self.g_load(r::RAX, r::R9, l.props.pool_len);
            self.g_test(r::RAX);
            self.g_jcc(cc::E, miss);
            self.p_take_pooled_part(l, r::R11, r::RAX);
            self.bind(have);
        }
    }

    /// `add word [base+disp32], imm8` (sign-extended; `base` neither `rsp`
    /// nor `r12`).
    fn p_add16_mem_imm8(&mut self, base: u8, disp: i32, imm: i8) {
        debug_assert!(base & 7 != 4, "no SIB form");
        self.code.push(0x66);
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0x83);
        self.modrm_disp(0x80 | (base & 7), disp, true);
        self.code.push(imm.cast_unsigned());
    }

    /// `add dword [base+disp32], imm8` (sign-extended; `base` neither `rsp`
    /// nor `r12`).
    fn p_add32_mem_imm8(&mut self, base: u8, disp: i32, imm: i8) {
        debug_assert!(base & 7 != 4, "no SIB form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0x83);
        self.modrm_disp(0x80 | (base & 7), disp, true);
        self.code.push(imm.cast_unsigned());
    }

    /// The prototype-chain half of [`MethodSite`]'s add-cache hit
    /// ([`Self::p_add_prop_inline`]) for the object whose heap slot is `rcx`,
    /// with `r11` = the site: each of the entry's `depth` prototype levels is
    /// still the recorded one (while the prototype epoch is the entry's
    /// stamp, only the receiver's link needs checking), and the chain ends
    /// there. Else to `miss`. Keeps `rcx` and `r11`; clobbers `rax`, `rsi`,
    /// `r8`, `r9`.
    fn p_add_chain(&mut self, l: &JitLayout, miss: Label) {
        use core::mem::{offset_of, size_of};
        let i = |v: usize| i32::try_from(v).expect("site offset fits in i32");
        let add = offset_of!(MethodSite, add);
        let level = |d: usize, f: usize| {
            i(add + offset_of!(AddEntry, levels) + d * size_of::<ChainLevel>() + f)
        };
        let depth = i(add + offset_of!(AddEntry, depth));
        // The prototype chain, receiver's `[[Prototype]]` first.
        self.g_mov(r::RSI, r::RCX);
        let end = self.new_label();
        let chain_ok = self.new_label();
        let stamp = i(add + offset_of!(AddEntry, stamp));
        // While the prototype epoch is the entry's stamp, the chain is the
        // validated one: only the receiver's link to it needs checking. A
        // stale stamp is a miss (the helper's `try_add` revalidates and
        // restamps).
        self.p_cmp32_imm8(r::R11, depth, 0);
        self.g_jcc(cc::E, end);
        self.p_load_proto_epoch(r::R9);
        self.g_cmp_mem(r::R9, r::R11, stamp);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RAX, r::RCX, l.props.off_proto);
        self.g_cmp_mem(r::RAX, r::R11, level(0, offset_of!(ChainLevel, handle)));
        self.g_jcc(cc::NE, miss);
        self.jmp(chain_ok);
        // No prototype at all.
        self.bind(end);
        self.g_load(r::RAX, r::RCX, l.props.off_proto);
        self.g_movabs(r::R8, crate::object::NO_PROTO);
        self.g_cmp(r::RAX, r::R8);
        self.g_jcc(cc::NE, miss);
        self.bind(chain_ok);
        self.g_mov(r::RCX, r::RSI);
    }

    /// `inc dword [base+disp32]` (`base` neither `rsp` nor `r12`).
    fn p_inc32_mem(&mut self, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        if base >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0xff);
        self.modrm_disp(0x80 | (base & 7), disp, true);
    }

    /// `lea dst, [base + index*8 + disp32]` (`index` not `rsp`).
    pub(crate) fn p_lea_index8(&mut self, dst: u8, base: u8, index: u8, disp: i32) {
        debug_assert!(index != 4, "rsp is no index");
        let rex = 0x48 | (((dst >> 3) & 1) << 2) | (((index >> 3) & 1) << 1) | ((base >> 3) & 1);
        self.code.push(rex);
        self.code.push(0x8d);
        self.code.push(0x80 | ((dst & 7) << 3) | 4);
        self.code.push(0xc0 | ((index & 7) << 3) | (base & 7));
        self.code.extend_from_slice(&disp.to_le_bytes());
    }

    /// `mov dst, [base + index*8 + disp32]` (`index` not `rsp`).
    pub(crate) fn p_load_index8(&mut self, dst: u8, base: u8, index: u8, disp: i32) {
        debug_assert!(index != 4, "rsp is no index");
        let rex = 0x48 | (((dst >> 3) & 1) << 2) | (((index >> 3) & 1) << 1) | ((base >> 3) & 1);
        self.code.push(rex);
        self.code.push(0x8b);
        self.code.push(0x80 | ((dst & 7) << 3) | 4);
        self.code.push(0xc0 | ((index & 7) << 3) | (base & 7));
        self.code.extend_from_slice(&disp.to_le_bytes());
    }

    /// [`p_obj_slot_addr`](Self::p_obj_slot_addr)'s read, split for a hot
    /// path: with a slot index (zero-extended) in `rax` and an object's heap
    /// slot in `rcx`, `rax` = an inline property value; an index past the
    /// object's slot count goes to `miss`, one in the spill array to `spill`
    /// (whose code, [`p_obj_slot_load_spill`](Self::p_obj_slot_load_spill),
    /// can sit out of line). Clobbers `r11`.
    pub(crate) fn p_obj_slot_load_inline(&mut self, l: &JitLayout, miss: Label, spill: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        self.p_load16(r::R11, r::RCX, l.off_slots_len);
        self.g_cmp(r::RAX, r::R11);
        self.g_jcc(cc::AE, miss);
        self.p_cmp32_imm(r::RAX, INLINE);
        self.g_jcc(cc::AE, spill);
        self.p_load_index8(r::RAX, r::RCX, r::RAX, l.off_inline);
    }

    /// The spill-array half of
    /// [`p_obj_slot_load_inline`](Self::p_obj_slot_load_inline): `rax` = the
    /// value, then to `back`. Clobbers `r11`.
    pub(crate) fn p_obj_slot_load_spill(&mut self, l: &JitLayout, back: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        let far = self.new_label();
        // A spilled slot means the object has its `extra` part.
        self.g_load(r::R11, r::RCX, l.props.off_extra);
        self.p_cmp32_imm(r::RAX, FAR_FROM);
        self.g_jcc(cc::AE, far);
        self.p_load_index8(r::RAX, r::R11, r::RAX, l.extra_near - 8 * INLINE);
        self.jmp(back);
        self.bind(far);
        self.g_load(r::R11, r::R11, l.extra_rare);
        self.g_load(r::R11, r::R11, l.rare_far_ptr);
        self.p_load_index8(r::RAX, r::R11, r::RAX, -8 * FAR_FROM);
        self.jmp(back);
    }

    /// `rax` = slot `slot` of the object whose heap slot is `rcx`, a slot its
    /// shape (compared by the caller) is known to have: an inline value, or
    /// a spilled one (the object then has its `extra` part, whose spill
    /// array is as long as the shape requires). Clobbers `r11`.
    pub(crate) fn p_obj_fixed_slot_load(&mut self, l: &JitLayout, slot: u32) {
        match Self::fixed_slot(l, slot) {
            FixedSlot::Inline(disp) => self.g_load(r::RAX, r::RCX, disp),
            FixedSlot::Near(disp) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_load(r::RAX, r::R11, disp);
            }
            FixedSlot::Far(disp) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_load(r::R11, r::R11, l.extra_rare);
                self.g_load(r::R11, r::R11, l.rare_far_ptr);
                self.g_load(r::RAX, r::R11, disp);
            }
        }
    }

    /// The store twin of
    /// [`p_obj_fixed_slot_load`](Self::p_obj_fixed_slot_load): slot `slot`
    /// `= rdx`. Clobbers `r11`.
    pub(crate) fn p_obj_fixed_slot_store(&mut self, l: &JitLayout, slot: u32) {
        match Self::fixed_slot(l, slot) {
            FixedSlot::Inline(disp) => self.g_store(r::RCX, disp, r::RDX),
            FixedSlot::Near(disp) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_store(r::R11, disp, r::RDX);
            }
            FixedSlot::Far(disp) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_load(r::R11, r::R11, l.extra_rare);
                self.g_load(r::R11, r::R11, l.rare_far_ptr);
                self.g_store(r::R11, disp, r::RDX);
            }
        }
    }

    /// [`p_obj_fixed_slot_load`](Self::p_obj_fixed_slot_load) /
    /// [`p_obj_fixed_slot_store`](Self::p_obj_fixed_slot_store) (`store`:
    /// `= rdx`) through a frame slot (`[rbp + ex]`) caching the object's
    /// `extra` pointer: a near-spill slot takes the pointer from the frame
    /// when `have` (it is this object's, unchanged since it was stored
    /// there), else loads it and stores it there. Returns whether the frame
    /// slot then holds the object's `extra` pointer. Clobbers `r11`.
    pub(crate) fn p_obj_fixed_slot_ex(
        &mut self,
        l: &JitLayout,
        slot: u32,
        store: bool,
        ex: i32,
        have: bool,
    ) -> bool {
        match Self::fixed_slot(l, slot) {
            FixedSlot::Near(disp) => {
                if have {
                    self.g_load(r::R11, r::RBP, ex);
                } else {
                    self.g_load(r::R11, r::RCX, l.props.off_extra);
                    self.g_store(r::RBP, ex, r::R11);
                }
                if store {
                    self.g_store(r::R11, disp, r::RDX);
                } else {
                    self.g_load(r::RAX, r::R11, disp);
                }
                true
            }
            _ => {
                if store {
                    self.p_obj_fixed_slot_store(l, slot);
                } else {
                    self.p_obj_fixed_slot_load(l, slot);
                }
                have
            }
        }
    }

    /// Whether [`p_obj_fixed_slot_ex`](Self::p_obj_fixed_slot_ex) (or its
    /// [`_xmm`](Self::p_obj_fixed_slot_ex_xmm) twin) with these arguments
    /// addresses the slot through the frame's `extra` pointer alone — so it
    /// never reads the object's heap slot in `rcx`.
    pub(crate) fn p_fixed_slot_needs_rcx(l: &JitLayout, slot: u32, have: bool) -> bool {
        !(have && matches!(Self::fixed_slot(l, slot), FixedSlot::Near(_)))
    }

    /// `movq xmm(x), [base + disp32]` (`base` neither `rsp` nor `r12`).
    fn p_movq_x_mem(&mut self, x: u8, base: u8, disp: i32) {
        debug_assert!(base & 7 != 4, "no SIB form");
        self.raw(&[
            0x66,
            0x48 | (((x >> 3) & 1) << 2) | ((base >> 3) & 1),
            0x0f,
            0x6e,
        ]);
        self.modrm_disp(0x80 | ((x & 7) << 3) | (base & 7), disp, true);
    }

    /// [`p_obj_fixed_slot_ex`](Self::p_obj_fixed_slot_ex)'s load, straight
    /// into `xmm(x)` (the slot's bits) instead of `rax`. Returns whether the
    /// frame slot then holds the object's `extra` pointer. Clobbers `r11`.
    pub(crate) fn p_obj_fixed_slot_ex_xmm(
        &mut self,
        l: &JitLayout,
        slot: u32,
        ex: Option<i32>,
        have: bool,
        x: u8,
    ) -> bool {
        match (Self::fixed_slot(l, slot), ex) {
            (FixedSlot::Inline(disp), _) => {
                self.p_movq_x_mem(x, r::RCX, disp);
                have
            }
            (FixedSlot::Near(disp), Some(ex)) => {
                if have {
                    self.g_load(r::R11, r::RBP, ex);
                } else {
                    self.g_load(r::R11, r::RCX, l.props.off_extra);
                    self.g_store(r::RBP, ex, r::R11);
                }
                self.p_movq_x_mem(x, r::R11, disp);
                true
            }
            (FixedSlot::Near(disp), None) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.p_movq_x_mem(x, r::R11, disp);
                false
            }
            (FixedSlot::Far(disp), _) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_load(r::R11, r::R11, l.extra_rare);
                self.g_load(r::R11, r::R11, l.rare_far_ptr);
                self.p_movq_x_mem(x, r::R11, disp);
                have
            }
        }
    }

    /// `movq [base + disp32], xmm(x)` (`base` neither `rsp` nor `r12`).
    fn p_movq_mem_x(&mut self, base: u8, disp: i32, x: u8) {
        debug_assert!(base & 7 != 4, "no SIB form");
        self.raw(&[
            0x66,
            0x48 | (((x >> 3) & 1) << 2) | ((base >> 3) & 1),
            0x0f,
            0x7e,
        ]);
        self.modrm_disp(0x80 | ((x & 7) << 3) | (base & 7), disp, true);
    }

    /// The store twin of
    /// [`p_obj_fixed_slot_ex_xmm`](Self::p_obj_fixed_slot_ex_xmm): slot
    /// `slot` = the bits of `xmm(x)` (a promoted Number), with the same
    /// addressing (`ex`: the frame slot caching the object's `extra`
    /// pointer, `have`: it holds this object's). Returns whether the frame
    /// slot then holds the object's `extra` pointer. Clobbers `r11`.
    pub(crate) fn p_obj_fixed_slot_store_xmm(
        &mut self,
        l: &JitLayout,
        slot: u32,
        ex: Option<i32>,
        have: bool,
        x: u8,
    ) -> bool {
        match (Self::fixed_slot(l, slot), ex) {
            (FixedSlot::Inline(disp), _) => {
                self.p_movq_mem_x(r::RCX, disp, x);
                have
            }
            (FixedSlot::Near(disp), Some(ex)) => {
                if have {
                    self.g_load(r::R11, r::RBP, ex);
                } else {
                    self.g_load(r::R11, r::RCX, l.props.off_extra);
                    self.g_store(r::RBP, ex, r::R11);
                }
                self.p_movq_mem_x(r::R11, disp, x);
                true
            }
            (FixedSlot::Near(disp), None) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.p_movq_mem_x(r::R11, disp, x);
                false
            }
            (FixedSlot::Far(disp), _) => {
                self.g_load(r::R11, r::RCX, l.props.off_extra);
                self.g_load(r::R11, r::R11, l.extra_rare);
                self.g_load(r::R11, r::R11, l.rare_far_ptr);
                self.p_movq_mem_x(r::R11, disp, x);
                have
            }
        }
    }

    /// [`p_obj_fixed_slot_store_xmm`](Self::p_obj_fixed_slot_store_xmm)
    /// through `rdx` (`movq rdx, xmm` then an integer store), for a slot
    /// no SSE load reads: a load of what an SSE store just wrote into an
    /// integer register waits longer than one of an integer store's on
    /// recent cores (and an SSE load of an integer store's does too, so a
    /// slot an SSE load reads keeps the SSE store). A loop reading back the
    /// field it stores each iteration through a plain read (`o.x = o.x + 1`
    /// through inlined accessors) ran ~1.6x slower on that wait. Returns
    /// as [`p_obj_fixed_slot_store_xmm`](Self::p_obj_fixed_slot_store_xmm).
    /// Clobbers `rdx`, `r11`.
    pub(crate) fn p_obj_fixed_slot_store_xmm_gpr(
        &mut self,
        l: &JitLayout,
        slot: u32,
        ex: Option<i32>,
        have: bool,
        x: u8,
    ) -> bool {
        // movq rdx, xmm(x): 66 REX.W(+R) 0F 7E /r, ModRM 11 xmm rdx.
        self.raw(&[0x66, 0x48 | (((x >> 3) & 1) << 2), 0x0f, 0x7e]);
        self.raw(&[0xc0 | ((x & 7) << 3) | r::RDX]);
        match ex {
            Some(ex) => self.p_obj_fixed_slot_ex(l, slot, true, ex, have),
            None => {
                self.p_obj_fixed_slot_store(l, slot);
                false
            }
        }
    }

    /// Where slot `slot` lives (see [`FixedSlot`]).
    fn fixed_slot(l: &JitLayout, slot: u32) -> FixedSlot {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        const FAR: u32 = FAR_FROM.cast_unsigned();
        // A shaped object has at most `u16::MAX` slots, so these fit.
        let at = |i: u32| i32::try_from(i).expect("slot index fits in i32") * 8;
        if slot < INLINE {
            FixedSlot::Inline(l.off_inline + at(slot))
        } else if slot < FAR {
            FixedSlot::Near(l.extra_near + at(slot - INLINE))
        } else {
            FixedSlot::Far(at(slot - FAR))
        }
    }

    /// `mov [base + index*8 + disp32], src` (`index` not `rsp`).
    pub(crate) fn p_store_index8(&mut self, base: u8, index: u8, disp: i32, src: u8) {
        debug_assert!(index != 4, "rsp is no index");
        let rex = 0x48 | (((src >> 3) & 1) << 2) | (((index >> 3) & 1) << 1) | ((base >> 3) & 1);
        self.code.push(rex);
        self.code.push(0x89);
        self.code.push(0x80 | ((src & 7) << 3) | 4);
        self.code.push(0xc0 | ((index & 7) << 3) | (base & 7));
        self.code.extend_from_slice(&disp.to_le_bytes());
    }

    /// The store twin of
    /// [`p_obj_slot_load_inline`](Self::p_obj_slot_load_inline): with a slot
    /// index (zero-extended) in `rax`, an object's heap slot in `rcx` and the
    /// value in `rdx`, an inline property `= rdx`; an index past the object's
    /// slot count goes to `miss`, one in the spill array to `spill`
    /// ([`p_obj_slot_store_spill`](Self::p_obj_slot_store_spill)).
    pub(crate) fn p_obj_slot_store_inline(&mut self, l: &JitLayout, miss: Label, spill: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        // The slot count is a u16 (the key epoch follows it): a 16-bit read.
        self.p_load16(r::R11, r::RCX, l.off_slots_len);
        self.g_cmp(r::RAX, r::R11);
        self.g_jcc(cc::AE, miss);
        self.p_cmp32_imm(r::RAX, INLINE);
        self.g_jcc(cc::AE, spill);
        self.p_store_index8(r::RCX, r::RAX, l.off_inline, r::RDX);
    }

    /// The spill-array half of
    /// [`p_obj_slot_store_inline`](Self::p_obj_slot_store_inline), then to
    /// `back`. Clobbers `r11`.
    pub(crate) fn p_obj_slot_store_spill(&mut self, l: &JitLayout, back: Label) {
        const INLINE: i32 = crate::object::INLINE_SLOTS as i32;
        let far = self.new_label();
        // A spilled slot means the object has its `extra` part.
        self.g_load(r::R11, r::RCX, l.props.off_extra);
        self.p_cmp32_imm(r::RAX, FAR_FROM);
        self.g_jcc(cc::AE, far);
        self.p_store_index8(r::R11, r::RAX, l.extra_near - 8 * INLINE, r::RDX);
        self.jmp(back);
        self.bind(far);
        self.g_load(r::R11, r::R11, l.extra_rare);
        self.g_load(r::R11, r::R11, l.rare_far_ptr);
        self.p_store_index8(r::R11, r::RAX, -8 * FAR_FROM, r::RDX);
        self.jmp(back);
    }

    /// `cmp r32, imm32`.
    pub(crate) fn p_cmp32_imm(&mut self, reg: u8, imm: i32) {
        if reg >= 8 {
            self.code.push(0x41);
        }
        self.code.push(0x81);
        self.code.push(0xc0 | (7 << 3) | (reg & 7));
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    /// `dec eax` (zero-extending).
    fn p_dec_eax(&mut self) {
        self.code.extend_from_slice(&[0xff, 0xc8]);
    }

    /// `add rax, r9`.
    fn p_add_rax_r9(&mut self) {
        self.code.extend_from_slice(&[0x4c, 0x01, 0xc8]);
    }

    /// To `miss` unless the value in `rax` is the built-in native function
    /// `id` (a live `Cell::Native` of that id). Clobbers `rax`, `rcx`, `rdx`,
    /// `r8`, `r10`, `r11`.
    pub(crate) fn p_is_native(&mut self, l: &JitLayout, realm_off: i32, id: u16, miss: Label) {
        self.p_handle_check(miss);
        if !self.pinned() {
            self.g_load(r::R11, r::R15, realm_off);
            self.g_load(r::R10, r::R11, l.props.heap_ptr);
            self.g_load(r::RDX, r::R11, l.props.heap_len);
        }
        self.p_slot_rooted(l, r::RCX, miss);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.props.native_disc);
        self.jne(miss);
        // cmp word [rcx+disp32], imm16
        self.code.extend_from_slice(&[0x66, 0x81, 0xb9]);
        self.code
            .extend_from_slice(&l.props.off_native_id.to_le_bytes());
        self.code.extend_from_slice(&id.to_le_bytes());
        self.jne(miss);
    }

    /// `dec edi`.
    fn p_dec_edi(&mut self) {
        self.code.extend_from_slice(&[0xff, 0xcf]);
    }

    /// Whether storing the value in `rax` into the object or array whose slot
    /// is `rcx` needs nothing from the write barrier (`Realm::write_barrier`):
    /// a non-handle value, or no incremental marking running and either a
    /// young container, a live old target (so no old-to-young edge to record)
    /// or a container whose next minor collection already rescans it whole.
    /// Otherwise to `miss`, whose helper store runs the barrier.
    /// Loads the arena itself when it needs it; preserves `rcx`, clobbers
    /// `rax`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_barrier_check(&mut self, l: &JitLayout, realm_off: i32, miss: Label) {
        self.p_barrier_check_appended(l, realm_off, miss, miss);
    }

    /// [`p_barrier_check`](Self::p_barrier_check), going to `appended` instead
    /// of `miss` when the container's next minor collection rescans only its
    /// tail (`heap::Slot::scan_lo`): an element store at or past that position
    /// needs nothing from the barrier either ([`p_scan_covers`](Self::p_scan_covers)).
    pub(crate) fn p_barrier_check_appended(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        miss: Label,
        appended: Label,
    ) {
        let done = self.new_label();
        let old = crate::gc::OLD_AGE;
        self.p_is_handle(r::R9, done);
        self.g_load(r::R11, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R11, l.props.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.g_cmp_byte_imm(r::RCX, l.props.off_slot_age, old);
        self.g_jcc(cc::B, done);
        // An old container whose next minor collection rescans it whole
        // records nothing, whatever the target (the usual state of an old
        // object stored into repeatedly: only the first store after a
        // collection takes the helper's barrier). Tested before the target's
        // slot is decoded. (Compared with the slot's state byte: only
        // compiled-in constants, no field of the cell.)
        self.p_test_byte_imm(r::RCX, l.props.off_slot_dirty, crate::heap::JIT_DIRTY_WHOLE);
        self.g_jcc(cc::NE, done);
        // The arena, for the target's slot (`r11` is still the realm).
        if !self.pinned() {
            self.g_load(r::R10, r::R11, l.props.heap_ptr);
            self.g_load(r::RDX, r::R11, l.props.heap_len);
        }
        // The target is the value being stored: rooted (`jit::handle`), and
        // only its slot header's `age` is read.
        self.p_slot_rooted(l, r::R9, miss);
        self.g_cmp_byte_imm(r::R9, l.props.off_slot_age, old);
        self.g_jcc(cc::AE, done);
        // A young target in an old container not due a whole rescan.
        self.p_test_byte_imm(
            r::RCX,
            l.props.off_slot_dirty,
            crate::heap::JIT_DIRTY_APPENDED,
        );
        self.g_jcc(cc::NE, appended);
        self.jmp(miss);
        self.bind(done);
    }

    /// [`p_barrier_check_appended`](Self::p_barrier_check_appended) for an
    /// element store of a speculative loop's fast version with a run proof
    /// (`numeric::plan_op_proofs`): when the store needs nothing because of
    /// the container alone — no incremental marking runs, and the container
    /// (`rcx`) is young or due a whole rescan by its next minor collection —
    /// the container's heap slot address goes to frame slot `[rbp + proof]`.
    /// Only Rust code (a collection, a barrier's helper, the marker) changes
    /// either, and none runs in the fast version, so any later store into
    /// that container in the same run needs nothing either (nor, as
    /// [`p_array_plain`](Self::p_array_plain) checked, has the array gained
    /// side-table state). Clobbers what that one does.
    pub(crate) fn p_barrier_check_proving(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (miss, appended): (Label, Label),
        proof: i32,
    ) {
        let done = self.new_label();
        let prove = self.new_label();
        let old = crate::gc::OLD_AGE;
        self.p_is_handle(r::R9, done);
        self.g_load(r::R11, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R11, l.props.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.g_cmp_byte_imm(r::RCX, l.props.off_slot_age, old);
        self.g_jcc(cc::B, prove);
        self.p_test_byte_imm(r::RCX, l.props.off_slot_dirty, crate::heap::JIT_DIRTY_WHOLE);
        self.g_jcc(cc::NE, prove);
        if !self.pinned() {
            self.g_load(r::R10, r::R11, l.props.heap_ptr);
            self.g_load(r::RDX, r::R11, l.props.heap_len);
        }
        self.p_slot_rooted(l, r::R9, miss);
        self.g_cmp_byte_imm(r::R9, l.props.off_slot_age, old);
        self.g_jcc(cc::AE, done);
        self.p_test_byte_imm(
            r::RCX,
            l.props.off_slot_dirty,
            crate::heap::JIT_DIRTY_APPENDED,
        );
        self.g_jcc(cc::NE, appended);
        self.jmp(miss);
        self.bind(prove);
        self.g_store(r::RBP, proof, r::RCX);
        self.bind(done);
    }

    /// To `miss` unless the element index in `rax` is at or past the scan
    /// position of the array whose slot is `rcx`, whose state is `APPENDED`.
    /// Clobbers `r8`, `r9`.
    pub(crate) fn p_scan_covers(&mut self, l: &JitLayout, miss: Label) {
        self.p_load8(r::R8, r::RCX, l.props.off_slot_scan_hi);
        self.raw(&[0x49, 0xc1, 0xe0, 0x10]); // shl r8, 16
        // movzx r9d, word [rcx + disp32]
        self.raw(&[0x44, 0x0f, 0xb7, 0x89]);
        self.raw(&l.props.off_slot_scan_lo.to_le_bytes());
        self.raw(&[0x4d, 0x09, 0xc8]); // or r8, r9
        self.g_cmp(r::RAX, r::R8);
        self.g_jcc(cc::B, miss);
    }

    /// To `miss` unless the realm's published array-iteration open
    /// (`realm::builtins_fast::ArrayIterJit`) holds: its prototype epoch is
    /// current, and each of its two lookups' slot (at the recorded address,
    /// which the epoch keeps valid) still holds the recorded value — what
    /// `iter_fast::can_open`'s memo hit tests (`Realm::stamped_slot`).
    /// Clobbers `rax`, `r9`, `r11`.
    pub(crate) fn p_array_iter_open(&mut self, realm_off: i32, miss: Label) {
        use crate::realm::builtins_fast::ArrayIterJit as J;
        let base = core::mem::offset_of!(crate::realm::Realm, array_iter_jit);
        let off = |f: usize| i32::try_from(base + f).unwrap_or(i32::MAX);
        self.g_load(r::R9, r::R15, realm_off);
        self.g_load_abs(r::RAX, crate::object::proto_epoch_addr() as u64);
        self.g_cmp_mem(r::RAX, r::R9, off(core::mem::offset_of!(J, stamp)));
        self.g_jcc(cc::NE, miss);
        for (ptr, f) in [
            (
                core::mem::offset_of!(J, iter_ptr),
                core::mem::offset_of!(J, iter_fn),
            ),
            (
                core::mem::offset_of!(J, next_ptr),
                core::mem::offset_of!(J, next_fn),
            ),
        ] {
            self.g_load(r::R11, r::R9, off(ptr));
            self.g_load(r::RAX, r::R11, 0);
            self.g_cmp_mem(r::RAX, r::R9, off(f));
            self.g_jcc(cc::NE, miss);
        }
    }

    /// To `hit` when the inline `Math.f(x)` site `site`'s persistent proof
    /// ([`MethodSite::fill_math`]) holds for the receiver whose bits are in
    /// `rax`: the same receiver, the prototype epoch it was made under, and
    /// the method's slot still holding the proved value. Falls through
    /// otherwise. Clobbers `rax`, `r11`.
    pub(crate) fn p_math_memo_hit(&mut self, site: u64, hit: Label) {
        let [recv, stamp, ptr, method] = MethodSite::math_offsets();
        let miss = self.new_label();
        self.g_movabs(r::R11, site);
        self.g_cmp_mem(r::RAX, r::R11, recv);
        self.g_jcc(cc::NE, miss);
        self.g_load_abs(r::RAX, crate::object::proto_epoch_addr() as u64);
        self.g_cmp_mem(r::RAX, r::R11, stamp);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RAX, r::R11, ptr);
        self.g_load(r::RAX, r::RAX, 0);
        self.g_cmp_mem(r::RAX, r::R11, method);
        self.g_jcc(cc::E, hit);
        self.bind(miss);
    }

    /// To `miss` unless destructuring a fresh array runs no code by the
    /// realm's published open ([`Self::p_array_iter_open`], whose epoch test
    /// covers its `fresh` stamp too): what `iter_fast::fresh_array_is_plain`
    /// decides. Clobbers `rax`, `r9`, `r11`.
    pub(crate) fn p_array_iter_fresh(&mut self, realm_off: i32, miss: Label) {
        use crate::realm::builtins_fast::ArrayIterJit as J;
        let base = core::mem::offset_of!(crate::realm::Realm, array_iter_jit);
        let off = |f: usize| i32::try_from(base + f).unwrap_or(i32::MAX);
        self.p_array_iter_open(realm_off, miss);
        // `r9` is still the realm: `fresh == stamp` (the current epoch).
        self.g_load(r::RAX, r::R9, off(core::mem::offset_of!(J, stamp)));
        self.g_cmp_mem(r::RAX, r::R9, off(core::mem::offset_of!(J, fresh)));
        self.g_jcc(cc::NE, miss);
    }

    /// Classifies the immediate in `rax` (kept) through `scratch`: the
    /// flags say `B` for `undefined`, `null` or `false` (the three falsy
    /// words from `undefined`'s up), `E` for `true`, neither for any other
    /// value. Three instructions where comparing with each took twelve.
    pub(crate) fn p_imm_class(&mut self, scratch: u8) {
        use crate::nanbox::NanBox;
        const U: u64 = NanBox::undefined().to_bits();
        const _: () = assert!(
            NanBox::null().to_bits() == U + 1
                && NanBox::boolean(false).to_bits() == U + 2
                && NanBox::boolean(true).to_bits() == U + 3
        );
        self.g_mov(scratch, r::RAX);
        self.p_sub_const(scratch, U);
        self.g_cmp_imm(scratch, 3);
    }

    /// The truthiness of a heap handle in `rax`, where it is not the
    /// helper's to decide (see [`p_truthy_handle`](Self::p_truthy_handle)):
    /// to `truthy`; any other value, or a handle the helper decides, falls
    /// through. Clobbers `rax`, `rcx`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_truthy_handle_any(&mut self, realm_off: i32, truthy: Label) {
        let other = self.new_label();
        self.p_handle_check(other);
        self.p_truthy_handle(realm_off, truthy, other);
        self.bind(other);
    }

    /// Whether the heap handle in `rax` is an ordinary object, a VM function
    /// or an array: a value `===` compares by identity alone (a distinct
    /// other value, String, BigInt or object, is never `===` to it). Such a
    /// handle goes to `yes`; any other falls through, and a walk miss goes
    /// to `miss`. Needs the arena (`p_arena`); preserves `rax`; clobbers
    /// `rcx` (and `r8` in audit mode).
    pub(crate) fn p_identity_compared(&mut self, yes: Label, miss: Label) {
        let l = super::compute_jit_layout();
        self.p_slot_rooted(l, r::RCX, miss);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_object_disc);
        self.g_jcc(cc::E, yes);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.props.vmfn_disc);
        self.g_jcc(cc::E, yes);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_array_disc);
        self.g_jcc(cc::E, yes);
    }

    /// The truthiness of the heap handle in `rax`, where it is not the
    /// helper's to decide: a VM function, or a shaped ordinary object without
    /// the `[[IsHTMLDDA]]` brand, to `truthy`; anything else to `other`.
    /// Clobbers `rax`, `rcx`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_truthy_handle(&mut self, realm_off: i32, truthy: Label, other: Label) {
        self.p_plain_handle(realm_off, truthy, other, false);
    }

    /// Whether the heap handle in `rax` is no `[[IsHTMLDDA]]` object, where
    /// the walk alone decides it ([`p_truthy_handle`](Self::p_truthy_handle)'s
    /// values, and a String): to `plain`; anything else to `other`. (What
    /// `v == null` is false for.) Clobbers `rax`, `rcx`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_not_dda_handle(&mut self, realm_off: i32, plain: Label, other: Label) {
        self.p_plain_handle(realm_off, plain, other, true);
    }

    /// [`p_truthy_handle`](Self::p_truthy_handle), and with `strings` a
    /// String to `truthy` too.
    fn p_plain_handle(&mut self, realm_off: i32, truthy: Label, other: Label, strings: bool) {
        let l = super::compute_jit_layout();
        if !self.pinned() {
            self.g_mov(r::R9, r::RAX);
            self.p_arena(realm_off, &l.props);
            self.g_mov(r::RAX, r::R9);
        }
        self.p_slot_rooted(l, r::RCX, other);
        // An ordinary object first (the usual condition), then a function
        // or an array (never `[[IsHTMLDDA]]`).
        let not_object = self.new_label();
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_object_disc);
        self.jne(not_object);
        self.p_shaped_after_object(l, other);
        self.g_load(r::R11, r::RCX, l.off_shape);
        self.p_test_byte_imm(
            r::R11,
            l.props.shape_brands,
            crate::shape::brand_bit(crate::shape::BRAND_KEYS[1]),
        );
        self.g_jcc(cc::E, truthy);
        self.jmp(other);
        self.bind(not_object);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.props.vmfn_disc);
        self.g_jcc(cc::E, truthy);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_array_disc);
        self.g_jcc(cc::E, truthy);
        if strings {
            self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_str_disc);
            self.g_jcc(cc::E, truthy);
        }
        self.jmp(other);
    }

    /// The truthiness of the value in `rax` through a receiver-cache way
    /// (frame slots `key`/`cell`, `rbp`-relative): with `check`, a key hit
    /// takes the way's slot address; else a heap handle of a live, ordinary
    /// shaped, non-exotic object is walked and recorded in the way (only
    /// when it has layout `shape`, if given). Such an object without the
    /// `[[IsHTMLDDA]]` brand goes to `truthy`; anything else to `other`,
    /// having filled nothing. With `plain` (the way proves `shape`, which
    /// lacks the brand), a hit or a fill is truthy without a test.
    /// (`delta`: the way's prediction slot, see `p_fill_way`.) Clobbers
    /// `rax`, `rcx`, `rdx`, `r8`–`r11`.
    pub(crate) fn p_truthy_way(
        &mut self,
        realm_off: i32,
        (key, cell, delta): (i32, i32, Option<i32>),
        check: bool,
        (shape, plain): (Option<u64>, bool),
        truthy: Label,
        other: Label,
    ) {
        let l = super::compute_jit_layout();
        let plain = plain && shape.is_some();
        let proven = self.new_label();
        let walk = self.new_label();
        if check {
            self.g_cmp_mem(r::RAX, r::RBP, key);
            self.jne(walk);
            if plain {
                self.jmp(truthy);
            } else {
                self.g_load(r::RCX, r::RBP, cell);
                self.jmp(proven);
            }
        }
        self.bind(walk);
        // A heap handle has all of `HANDLE_TAG`'s bits (the top 14).
        const _: () = assert!(HANDLE_TAG == !0u64 << 50);
        self.p_is_handle(r::RCX, other);
        // (The value stays in `rax` through a pinned walk.)
        let bits = if self.pinned() {
            r::RAX
        } else {
            self.g_mov(r::R9, r::RAX);
            self.p_arena(realm_off, &l.props);
            self.g_mov(r::RAX, r::R9);
            r::R9
        };
        self.p_slot_rooted(l, r::RCX, other);
        // (Not an ordinary object: a VM function — a class's field
        // initializer tested before its call — is truthy too, its live cell
        // decoded already. Out of line.)
        let not_obj = self.new_label();
        self.p_plain_shaped(l, not_obj);
        let cold = self.cold_begin();
        self.bind(not_obj);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.props.vmfn_disc);
        self.g_jcc(cc::E, truthy);
        self.jmp(other);
        self.cold_end(cold);
        let skip_fill = self.new_label();
        if let Some(s) = shape {
            self.p_cmp_shape(r::RCX, l.off_shape, s, r::RDX);
            self.jne(skip_fill);
        }
        if bits == r::RAX {
            self.p_fill_way(key, cell, delta);
        } else {
            self.g_store(r::RBP, key, bits);
            self.g_store(r::RBP, cell, r::RCX);
        }
        if plain {
            self.jmp(truthy);
        }
        self.bind(skip_fill);
        self.bind(proven);
        self.g_load(r::R11, r::RCX, l.off_shape);
        self.p_test_byte_imm(
            r::R11,
            l.props.shape_brands,
            crate::shape::brand_bit(crate::shape::BRAND_KEYS[1]),
        );
        self.g_jcc(cc::E, truthy);
        self.jmp(other);
    }

    /// The header of a fresh `Cell::Object` of `n` slots and key epoch `n`
    /// in the slot at `rcx`: its cell (and object-data) tag, a zero flags
    /// byte, the slot count and the key epoch — one 8-byte store when the
    /// layout puts them in that order in the slot's first word, else one
    /// store each.
    fn p_store_obj_header(&mut self, l: &JitLayout, n: u32) {
        let p = &l.props;
        let t = l.off_cell_tag;
        if (l.off_od_tag, l.obj_shaped_disc) == (t, l.cell_object_disc)
            && p.off_jit_flags == t + 1
            && l.off_slots_len == t + 2
            && p.off_epoch == t + 4
            && n <= u32::from(u16::MAX)
        {
            let word = u64::from(l.cell_object_disc) | u64::from(n) << 16 | u64::from(n) << 32;
            if let Ok(imm) = i32::try_from(word) {
                // (Sign-extended: a non-negative one is the word.)
                self.g_store_imm32(r::RCX, t, imm);
                return;
            }
            self.g_movabs(r::R11, word);
            self.g_store(r::RCX, t, r::R11);
            return;
        }
        self.p_store_rcx_imm(1, t, u32::from(l.cell_object_disc));
        self.p_store_rcx_imm(1, l.off_od_tag, u32::from(l.obj_shaped_disc));
        self.p_store_rcx_imm(1, p.off_jit_flags, 0);
        self.p_store_rcx_imm(2, l.off_slots_len, n);
        self.p_store_rcx_imm(4, p.off_epoch, n);
    }

    /// `Heap::alloc`'s free-list pop, inline, the realm in `r9`: `edx` = the
    /// slot's index and `rcx` = its address, the allocation counted; else to
    /// `miss`, having changed nothing in memory. Clobbers `rax`, `rdx`, `r11`.
    fn p_pop_free_slot(&mut self, l: &JitLayout, miss: Label) {
        let p = &l.props;
        self.g_load(r::RAX, r::R9, p.free_len);
        self.code.extend_from_slice(&[0x48, 0x83, 0xe8, 0x01]); // sub rax, 1
        self.g_jcc(cc::B, miss);
        self.g_load(r::R11, r::R9, p.free_ptr);
        self.code.extend_from_slice(&[0x41, 0x8b, 0x14, 0x83]); // mov edx, [r11 + rax*4]
        self.g_store(r::R9, p.free_len, r::RAX);
        self.g_inc_mem(r::R9, p.heap_allocs);
        if l.slot_stride == 72 {
            self.code.extend_from_slice(&[0x48, 0x8d, 0x0c, 0xd2]); // lea rcx, [rdx + rdx*8]
            if self.pinned() {
                self.code.extend_from_slice(&[0x49, 0x8d, 0x0c, 0xcc]); // lea rcx, [r12 + rcx*8]
            } else {
                self.g_load(r::RAX, r::R9, p.heap_ptr);
                self.code.extend_from_slice(&[0x48, 0x8d, 0x0c, 0xc8]); // lea rcx, [rax + rcx*8]
            }
        } else {
            self.g_mov(r::RAX, r::RDX);
            self.imul_rax_imm(l.slot_stride);
            self.g_add_mem(r::RAX, r::R9, p.heap_ptr);
            self.g_mov(r::RCX, r::RAX);
        }
    }

    /// `rcx` = the heap slot of the object whose handle bits are in `rax`
    /// (kept), by its index alone — for an object just allocated, whose
    /// handle needs no other check. Clobbers `rdx`, `r9`, `r11`.
    pub(crate) fn p_fresh_cell(&mut self, l: &JitLayout, realm_off: i32) {
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.code.extend_from_slice(&[0x89, 0xc2]); // mov edx, eax
        if l.slot_stride == 72 {
            self.code.extend_from_slice(&[0x48, 0x8d, 0x0c, 0xd2]); // lea rcx, [rdx + rdx*8]
            if self.pinned() {
                self.code.extend_from_slice(&[0x49, 0x8d, 0x0c, 0xcc]); // lea rcx, [r12 + rcx*8]
            } else {
                self.g_load(r::R11, r::R9, p.heap_ptr);
                self.code.extend_from_slice(&[0x49, 0x8d, 0x0c, 0xcb]); // lea rcx, [r11 + rcx*8]
            }
        } else {
            self.g_mov(r::RCX, r::RAX);
            self.g_mov(r::RAX, r::RDX);
            self.imul_rax_imm(l.slot_stride);
            self.g_add_mem(r::RAX, r::R9, p.heap_ptr);
            self.code.extend_from_slice(&[0x48, 0x91]); // xchg rcx, rax
        }
    }

    /// The empty element `Vec` of a new array (or captures) at `base`.
    fn p_store_empty_vec(&mut self, l: &JitLayout, base: i32) {
        for (k, &w) in l.arr_empty_vec.iter().enumerate() {
            let d = base + 8 * k as i32;
            if let Ok(imm) = i32::try_from(w as i64) {
                self.g_store_imm32(r::RCX, d, imm);
            } else {
                self.g_movabs(r::R11, w);
                self.g_store(r::RCX, d, r::R11);
            }
        }
    }

    /// The string `.length` of the slot in `rcx`, when it is a string: a
    /// leaf, a short inline string or a concatenation with its UTF-16 length
    /// known (memoized) has `rax` = that and goes to `got`, any other string
    /// to `slow`; anything else falls through with `rcx` intact.
    /// Clobbers `rax`, `r11`.
    pub(crate) fn p_str_len(&mut self, l: &JitLayout, slow: Label, got: Label) {
        let other = self.new_label();
        let not_leaf = self.new_label();
        let not_small = self.new_label();
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_str_disc);
        self.jne(other);
        self.g_load(r::R11, r::RCX, l.off_str_rope);
        self.g_cmp_byte_imm(r::R11, l.rope.tag, l.rope.leaf_tag);
        self.g_jcc(cc::NE, not_leaf);
        self.g_load(r::RAX, r::R11, l.rope.leaf_u16);
        // cmp rax, -1 (unknown)
        self.code.extend_from_slice(&[0x48, 0x83, 0xf8, 0xff]);
        self.g_jcc(cc::E, slow);
        self.jmp(got);
        // A short string held in its node: a one-byte memo (0xff unknown).
        self.bind(not_leaf);
        self.g_cmp_byte_imm(r::R11, l.rope.tag, l.rope.small_tag);
        self.g_jcc(cc::NE, not_small);
        // movzx eax, byte [r11 + disp32]
        self.code.extend_from_slice(&[0x41, 0x0f, 0xb6, 0x83]);
        self.code.extend_from_slice(&l.rope.small_u16.to_le_bytes());
        // cmp eax, 0xff
        self.code.extend_from_slice(&[0x3d, 0xff, 0x00, 0x00, 0x00]);
        self.g_jcc(cc::E, slow);
        self.jmp(got);
        // A concatenation whose total is memoized.
        let not_concat = self.new_label();
        self.bind(not_small);
        self.g_cmp_byte_imm(r::R11, l.rope.tag, l.rope.concat_tag);
        self.g_jcc(cc::NE, not_concat);
        self.g_load(r::RAX, r::R11, l.rope.concat_u16);
        self.code.extend_from_slice(&[0x48, 0x83, 0xf8, 0xff]);
        self.g_jcc(cc::E, slow);
        self.jmp(got);
        // An append buffer's string whose length is memoized.
        self.bind(not_concat);
        self.g_cmp_byte_imm(r::R11, l.rope.tag, l.rope.build_tag);
        self.g_jcc(cc::NE, slow);
        self.g_load(r::RAX, r::R11, l.rope.build_u16);
        self.code.extend_from_slice(&[0x48, 0x83, 0xf8, 0xff]);
        self.g_jcc(cc::E, slow);
        self.jmp(got);
        self.bind(other);
    }

    /// From a string's slot in `rcx`: `rcx` = its bytes, `rdx` = its byte
    /// length, when it is a leaf, a short string held in its node or an
    /// append buffer's string whose UTF-16
    /// length is known and equal to that (so every byte is one ASCII unit);
    /// else to `miss`. Clobbers `r11`.
    pub(crate) fn p_flat_ascii(&mut self, l: &JitLayout, miss: Label) {
        let not_leaf = self.new_label();
        let have = self.new_label();
        self.g_load(r::RCX, r::RCX, l.off_str_rope);
        self.g_cmp_byte_imm(r::RCX, l.rope.tag, l.rope.leaf_tag);
        self.g_jcc(cc::NE, not_leaf);
        self.g_load(r::RDX, r::RCX, l.rope.leaf_len);
        self.g_cmp_mem(r::RDX, r::RCX, l.rope.leaf_u16);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RCX, r::RCX, l.rope.leaf_ptr);
        self.jmp(have);
        self.bind(not_leaf);
        // A short string held in its node: its bytes are inline, and its
        // UTF-16 length memo (a byte, never a length while unknown) equals
        // its byte length exactly when it is all ASCII.
        let not_small = self.new_label();
        self.g_cmp_byte_imm(r::RCX, l.rope.tag, l.rope.small_tag);
        self.g_jcc(cc::NE, not_small);
        self.p_load_u8_rdx(r::RCX, l.rope.small_len);
        self.g_mem(false, &[0x3a], r::RDX, r::RCX, l.rope.small_u16); // cmp dl, [rcx + u16]
        self.g_jcc(cc::NE, miss);
        self.g_lea(r::RCX, r::RCX, l.rope.small_buf);
        self.jmp(have);
        self.bind(not_small);
        self.g_cmp_byte_imm(r::RCX, l.rope.tag, l.rope.build_tag);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::RDX, r::RCX, l.rope.build_len);
        self.g_cmp_mem(r::RDX, r::RCX, l.rope.build_u16);
        self.g_jcc(cc::NE, miss);
        self.g_load(r::R11, r::RCX, l.rope.build_buf);
        self.g_load(r::RCX, r::R11, l.rope.build_data);
        self.bind(have);
    }

    /// `eax` = the byte at index `rax` of the bytes at `rcx`
    /// ([`p_flat_ascii`](Self::p_flat_ascii)'s).
    pub(crate) fn p_byte_at(&mut self, _l: &JitLayout) {
        self.code.extend_from_slice(&[0x0f, 0xb6, 0x04, 0x01]); // movzx eax, byte [rcx + rax]
    }

    /// The site's string-method proof (see [`MethodSite::set_str_proof`]): falls
    /// through when the epoch is the proof's and the value is the proved one; a
    /// stale epoch goes to `stale`, another value to `other`. Clobbers `rax`,
    /// `r8`, `r11`.
    /// [`p_str_proof`](Self::p_str_proof) for a method already read (in
    /// `rax`): on when it is the very built-in the site's proof found; else
    /// to `stale` when the proof is of another epoch (it may be made
    /// again), to `other` otherwise. Clobbers `rax`, `r11`.
    pub(crate) fn p_str_proof_rax(&mut self, site: *const MethodSite, stale: Label, other: Label) {
        use core::mem::offset_of;
        let at = |f: usize| {
            i32::try_from(offset_of!(MethodSite, str_proof) + f).expect("site offset fits in i32")
        };
        let proven = self.new_label();
        self.g_movabs(r::R11, site as u64);
        self.g_cmp_mem(r::RAX, r::R11, at(offset_of!(StrProof, method)));
        self.g_jcc(cc::E, proven);
        self.p_load_proto_epoch(r::RAX);
        self.g_cmp_mem(r::RAX, r::R11, at(offset_of!(StrProof, stamp)));
        self.g_jcc(cc::NE, stale);
        self.jmp(other);
        self.bind(proven);
    }

    pub(crate) fn p_str_proof(&mut self, site: *const MethodSite, stale: Label, other: Label) {
        use core::mem::offset_of;
        let at = |f: usize| {
            i32::try_from(offset_of!(MethodSite, str_proof) + f).expect("site offset fits in i32")
        };
        self.g_movabs(r::R11, site as u64);
        self.p_load_proto_epoch(r::RAX);
        self.g_cmp_mem(r::RAX, r::R11, at(offset_of!(StrProof, stamp)));
        self.g_jcc(cc::NE, stale);
        self.g_load(r::RAX, r::R11, at(offset_of!(StrProof, ptr)));
        self.g_load(r::RAX, r::RAX, 0);
        self.g_cmp_mem(r::RAX, r::R11, at(offset_of!(StrProof, method)));
        self.g_jcc(cc::NE, other);
    }

    /// A freshly filled slot at `rcx`: age 0, occupied (one 2-byte store
    /// when the occupancy byte follows the age byte).
    fn p_store_slot_young(&mut self, l: &JitLayout) {
        let age = l.props.off_slot_age;
        if l.off_slot_occ == age + 1 {
            self.p_store_rcx_imm(2, age, u32::from(l.slot_occupied_disc) << 8);
        } else {
            self.p_store_rcx_imm(1, age, 0);
            self.p_store_rcx_imm(1, l.off_slot_occ, u32::from(l.slot_occupied_disc));
        }
    }

    /// `mov byte|word|dword [rcx + disp32], imm` (`bytes` 1, 2 or 4).
    fn p_store_rcx_imm(&mut self, bytes: u8, disp: i32, imm: u32) {
        match bytes {
            1 => self.code.push(0xc6),
            2 => self.code.extend_from_slice(&[0x66, 0xc7]),
            _ => self.code.push(0xc7),
        }
        self.modrm_disp(0x81, disp, true); // reg=0, rm=rcx
        match bytes {
            1 => self.code.push(imm as u8),
            2 => self.code.extend_from_slice(&(imm as u16).to_le_bytes()),
            _ => self.code.extend_from_slice(&imm.to_le_bytes()),
        }
    }

    /// Inline [`Realm::jit_new_object_with_proto`](crate::realm::Realm) for
    /// the raw handle (or `NO_PROTO`) in `rsi`, when the heap has a free slot
    /// and no incremental marking is running (which would need the
    /// prototype shaded): exactly `Heap::alloc`'s free-list path over
    /// `Object::new(root shape)` with that `[[Prototype]]` — pop the free
    /// list, count the allocation, write the object (one strong count taken
    /// on the root shape) and the slot's age and occupancy, keeping its
    /// generation. Then `rax` = the object's handle bits; otherwise to
    /// `miss`, having changed nothing. Keeps `rsi`; clobbers `rax`, `rcx`,
    /// `rdx`, `r9`, `r11`.
    pub(crate) fn p_alloc_object(&mut self, l: &JitLayout, realm_off: i32, miss: Label) {
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, p.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.p_pop_free_slot(l, miss);
        // `Cell::Object(Object::new(root))`, field by field.
        self.p_store_obj_header(l, 0);
        self.g_load(r::R11, r::R9, p.root_shape);
        self.g_inc_mem(r::R11, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R11);
        self.g_store(r::RCX, p.off_proto, r::RSI);
        self.g_store_imm32(r::RCX, p.off_extra, 0);
        // (No inline value: entries past the slot count are never read or
        // traced, `Object`'s docs.)
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// [`Self::p_alloc_object`] **pre-initialised** with the adds of an
    /// inlined base constructor's straight fresh run (`run`, as
    /// [`Self::p_add_fresh_run`] takes it: per add in order its compiled-in
    /// transition, the frame displacement of its value and whether that is
    /// proven a Number), for the raw `[[Prototype]]` handle in `rsi`
    /// (kept): the object is made directly in the run's last layout, its
    /// values in slots `0..n`, the slot count and key epoch `n` — what the
    /// allocation followed by the run's adds one by one leaves. Everything
    /// the adds would check is checked first, before anything is written:
    /// no incremental marking runs, the realm's root shape is the run's
    /// first `from` (so the slots are `0..n`), the world outside the object
    /// is as the chain's sites `sites` (largest slot `max_slot`) recorded
    /// it ([`Self::p_add_fresh_proof`]), every value keeps the last
    /// layout's record of its Number-only slots, and the heap has a free
    /// slot. (`proven`: no Rust code has run since these checks last passed
    /// here, so what [`Self::p_add_fresh_proof`] reads, which only Rust
    /// code changes, is as they found it: not checked again.)
    /// Then `rax` = the object's handle bits and `rcx` its heap slot;
    /// otherwise to `miss`, having changed nothing (but the chain's proof,
    /// a fact). Clobbers `rax`, `rcx`, `rdx`, `r8`, `r9`, `r11` — but keeps
    /// `r8` under [`ctor_trim_enabled`](super::call_seq::ctor_trim_enabled).
    pub(crate) fn p_alloc_object_preinit(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        (sites, max_slot, proven): (&[*const MethodSite], u32, bool),
        run: &[(BakedAdd, i32, bool)],
        miss: Label,
    ) {
        const INLINE: u32 = crate::object::INLINE_SLOTS as u32;
        let (Some(&(first, _, _)), Some(&(last, _, _))) = (run.first(), run.last()) else {
            return;
        };
        assert!(
            run.iter()
                .enumerate()
                .all(|(k, &(b, _, _))| b.slot == k as u32
                    && (b.slot < FAR_FROM as u32 || far_adds_enabled())),
            "a pre-initialised run fills slots 0..n in order, inline or near (or far)"
        );
        let n = u32::try_from(run.len()).expect("a short run");
        let spill = n > INLINE;
        // (Far values: a pooled rare part, with room for them all.)
        let far = Self::run_far(run.iter().map(|&(b, _, _)| b.slot));
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, p.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.g_movabs(r::R11, first.from);
        self.g_cmp_mem(r::R11, r::R9, p.root_shape);
        self.g_jcc(cc::NE, miss);
        // (`lean`: the realm stays in `r9` and `r8` is untouched.)
        let lean = super::call_seq::ctor_trim_enabled();
        if !proven {
            if lean {
                self.p_add_fresh_proof_with(l, (r::R9, r::RAX, r::RDX), sites, max_slot, miss);
            } else {
                self.p_add_fresh_proof(l, realm_off, sites, max_slot, miss);
            }
        }
        let checked = |&(b, _, number): &(BakedAdd, i32, bool)| {
            !number && b.slot < 64 && last.num_mask & (1 << b.slot) != 0
        };
        // (Lean, two checks or more: the boxed bound in `r11` for all.)
        let bound = lean && run.iter().filter(|x| checked(x)).count() > 1;
        if bound {
            self.g_movabs(r::R11, super::fieldrep::FR_BOXED_MIN);
        }
        for &(b, d, number) in run {
            if checked(&(b, d, number)) {
                self.g_load(r::RAX, r::RBX, d);
                if bound {
                    self.p_field_rep_const_k(l, (r::RAX, r::RDX, r::R11), last.to, b.slot, miss);
                } else {
                    self.p_field_rep_const(l, (r::RAX, r::RDX), last.to, b.slot, miss);
                }
            }
        }
        if !lean {
            self.g_load(r::R9, r::R15, realm_off);
        }
        if spill {
            // A pooled part for the spilled values.
            self.g_load(r::RAX, r::R9, p.pool_len);
            self.g_test(r::RAX);
            self.g_jcc(cc::E, miss);
        }
        if let Some((_, nfar)) = far {
            // A pooled rare part with room for the far values (its last).
            self.g_load(r::RAX, r::R9, p.rare_pool_len);
            self.g_test(r::RAX);
            self.g_jcc(cc::E, miss);
            if nfar > 1 {
                self.g_load(r::R11, r::R9, p.rare_pool_ptr);
                self.p_load_index8(r::R11, r::R11, r::RAX, -8);
                self.p_cmp_mem_imm32(r::R11, l.rare_far_cap, nfar);
                self.g_jcc(cc::B, miss);
            }
        }
        self.p_pop_free_slot(l, miss);
        // `Cell::Object` in the run's last layout, field by field.
        self.p_store_obj_header(l, n);
        self.g_movabs(r::R11, last.to);
        self.g_inc_mem(r::R11, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::R11);
        self.g_store(r::RCX, p.off_proto, r::RSI);
        if spill {
            // `r11` = the pool's last part (a fresh one), now the object's.
            self.p_take_pooled_part(l, r::R11, r::RAX);
        } else {
            self.g_store_imm32(r::RCX, p.off_extra, 0);
        }
        if let Some((_, nfar)) = far {
            // `r9` = the far `Vec` of the rare pool's last part, now the
            // object's part's, holding `nfar` values (stored just below).
            self.g_load(r::RAX, r::R9, p.rare_pool_len);
            self.g_dec(r::RAX);
            self.g_store(r::R9, p.rare_pool_len, r::RAX);
            self.g_load(r::R9, r::R9, p.rare_pool_ptr);
            self.p_load_index8(r::R9, r::R9, r::RAX, 0);
            self.g_store(r::R11, l.extra_rare, r::R9);
            self.g_store_imm32(r::R9, l.rare_far_len, nfar);
            self.g_load(r::R9, r::R9, l.rare_far_ptr);
        }
        for &(b, d, _) in run {
            let slot = i32::try_from(b.slot).expect("a small slot");
            self.g_load(r::RAX, r::RBX, d);
            if b.slot < INLINE {
                self.g_store(r::RCX, l.off_inline + 8 * slot, r::RAX);
            } else if slot < FAR_FROM {
                self.g_store(r::R11, l.extra_near + 8 * (slot - INLINE as i32), r::RAX);
            } else {
                self.g_store(r::R9, 8 * (slot - FAR_FROM), r::RAX);
            }
        }
        // (The inline entries past the values are never read or traced.)
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// Inline [`Realm::new_object_in_shape`](crate::realm::Realm) for an
    /// object literal (`Op::NewObjectLit`) of the register values at the
    /// frame displacements `vals` (at most
    /// [`OBJ_LIT_MAX_KEYS`](crate::nbvm::objlit::OBJ_LIT_MAX_KEYS) of them:
    /// the inline slots and the near spill), through the
    /// site's memo at `cache` (a `nbvm::objlit::LitShapeCache`): when the memo
    /// is armed for this realm's root shape, the dictionary threshold is above
    /// the key count, the heap has a free slot, a literal with more values
    /// than the inline slots finds an `extra` part in the heap's pool, and no
    /// incremental marking is
    /// running — exactly `Heap::alloc`'s free-list path over
    /// `Object::with_data(shape, values)` with the default
    /// `[[Prototype]]`: pop the free list, count the allocation, write the
    /// object (one strong count taken on the memo's shape, the values in
    /// slots `0..n`, those past the inline room in the pooled part, the key
    /// epoch `n`) and the slot's age and occupancy,
    /// keeping its generation. A fresh (young) object with no marking running
    /// needs nothing from the write barrier. Then `rax` = the object's handle
    /// bits; otherwise to `miss`, having changed nothing. Clobbers `rax`,
    /// `rcx`, `rdx`, `rsi`, `r9`, `r11`.
    pub(crate) fn p_alloc_object_lit(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        cache: u64,
        (vals, proven): (&[i32], &[bool]),
        miss: Label,
    ) {
        use crate::nbvm::objlit::{LitShapeCache, OBJ_LIT_MAX_KEYS};
        const INLINE: usize = crate::object::INLINE_SLOTS;
        assert!(vals.len() <= OBJ_LIT_MAX_KEYS, "an inline object literal");
        let spill = vals.len() > INLINE;
        let n = vals.len() as u32;
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, p.marking, 0);
        self.g_jcc(cc::NE, miss);
        // The memo, armed for this realm (its root is never null when set,
        // and the realm's always is: equal means armed here).
        self.g_movabs(r::R11, cache);
        self.g_load(r::RAX, r::R11, LitShapeCache::ROOT_OFF);
        self.g_cmp_mem(r::RAX, r::R9, p.root_shape);
        self.g_jcc(cc::NE, miss);
        // The memo's shape stays in `rsi`.
        self.g_load(r::RSI, r::R11, LitShapeCache::SHAPE_OFF);
        // Promoted registers' current values reach the frame first.
        self.spill_before_call();
        // The layout's record of its Number-only slots (`fieldrep`).
        self.p_field_rep_lit(l, vals, proven, miss);
        self.g_load(r::RAX, r::R9, p.dict_threshold);
        self.g_cmp_imm(r::RAX, n as i32);
        self.g_jcc(cc::BE, miss);
        if spill {
            // A pooled part for the spilled values.
            self.g_load(r::RAX, r::R9, p.pool_len);
            self.g_test(r::RAX);
            self.g_jcc(cc::E, miss);
        }
        self.p_pop_free_slot(l, miss);
        // `Cell::Object(Object::with_data(shape, vals))` with the
        // default prototype, field by field.
        self.p_store_obj_header(l, n);
        self.g_inc_mem(r::RSI, p.rc_strong);
        self.g_store(r::RCX, l.off_shape, r::RSI);
        self.g_load(r::R11, r::R9, p.default_proto);
        self.g_store(r::RCX, p.off_proto, r::R11);
        if spill {
            // `r11` = the pool's last part (a fresh one), now the object's.
            self.p_take_pooled_part(l, r::R11, r::RSI);
        } else {
            self.g_store_imm32(r::RCX, p.off_extra, 0);
        }
        for (i, &d) in vals.iter().enumerate() {
            self.load_rax(d);
            if i < INLINE {
                self.g_store(r::RCX, l.off_inline + 8 * i as i32, r::RAX);
            } else {
                self.g_store(r::R11, l.extra_near + 8 * (i - INLINE) as i32, r::RAX);
            }
        }
        // (The inline entries past the values are never read or traced,
        // `Object`'s docs: left as they are.)
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// Inline [`Realm::new_array_from_slice`](crate::realm::Realm) of the
    /// register values at the frame displacements `elems` (at most
    /// [`ARRAY_INLINE_CAP`](crate::cell::ARRAY_INLINE_CAP) of them), when the
    /// heap has a free slot, no incremental marking is running and a new array
    /// needs no explicit `[[Prototype]]` record (`jit_array_proto_default`):
    /// exactly `Heap::alloc`'s free-list path over `ArrayElems::from_slice` —
    /// pop the free list, count the allocation, write the array (an empty
    /// `Vec`, no side state, the elements inline, the unused inline slots
    /// `undefined`) and the slot's age and occupancy, keeping its generation.
    /// Then `rax` = the array's handle bits; otherwise to `miss`, having
    /// changed nothing. Clobbers `rax`, `rcx`, `rdx`, `r9`, `r11`.
    pub(crate) fn p_alloc_array(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        elems: &[i32],
        miss: Label,
    ) {
        use crate::cell::ARRAY_INLINE_CAP;
        assert!(elems.len() <= ARRAY_INLINE_CAP, "an inline array literal");
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        if p.array_proto_default == p.marking + 1 {
            // Both flags in one compare: not marking, the default prototype.
            // cmp word [r9 + marking], 0x0100
            self.code.extend_from_slice(&[0x66, 0x41, 0x81, 0xb9]);
            self.code.extend_from_slice(&p.marking.to_le_bytes());
            self.code.extend_from_slice(&0x0100u16.to_le_bytes());
            self.g_jcc(cc::NE, miss);
        } else {
            self.g_cmp_byte_imm(r::R9, p.marking, 0);
            self.g_jcc(cc::NE, miss);
            self.g_cmp_byte_imm(r::R9, p.array_proto_default, 0);
            self.g_jcc(cc::E, miss);
        }
        self.p_pop_free_slot(l, miss);
        // `Cell::Array(ArrayElems::from_slice(elems))`, field by field: its
        // `[[Prototype]]` record the running realm's tag for arrays.
        self.p_store_rcx_imm(1, l.off_cell_tag, u32::from(l.cell_array_disc));
        self.p_store_empty_vec(l, l.off_arr_vec);
        self.p_store_rcx_imm(1, l.off_arr_side, 0);
        self.g_load(r::R9, r::R15, realm_off);
        self.g_mem(false, &[0x0f, 0xb6], r::R11, r::R9, p.array_tag); // movzx r11d, byte [r9+tag]
        self.g_mem(false, &[0x88], r::R11, r::RCX, l.off_arr_proto_set); // mov [rcx+..], r11b
        self.p_store_rcx_imm(1, l.off_arr_inline_len, elems.len() as u32);
        // Promoted registers' current values reach the frame first.
        self.spill_before_call();
        for (i, &d) in elems.iter().enumerate() {
            self.load_rax(d);
            self.g_store(r::RCX, l.off_arr_inline + 8 * i as i32, r::RAX);
        }
        if elems.len() < ARRAY_INLINE_CAP {
            self.g_movabs(r::R11, crate::nanbox::NanBox::undefined().to_bits());
            for i in elems.len()..ARRAY_INLINE_CAP {
                self.g_store(r::RCX, l.off_arr_inline + 8 * i as i32, r::R11);
            }
        }
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// `cmp byte [rcx + disp], tag`, `tag` the byte at `tag_off` in the
    /// running realm (one of its tags, `PropsLayout::array_tag` /
    /// `coll_tag`): equal when the cell's record names the running realm's
    /// default. Clobbers `scratch` (and the flags).
    pub(crate) fn p_cmp_realm_tag(&mut self, realm_off: i32, tag_off: i32, disp: i32, scratch: u8) {
        self.g_load(scratch, r::R15, realm_off);
        self.g_mem(false, &[0x0f, 0xb6], scratch, scratch, tag_off); // movzx
        self.g_mem(false, &[0x38], scratch, r::RCX, disp); // cmp byte [rcx+disp], reg8
    }

    /// Inline [`Realm::new_box`](crate::realm::Realm::new_box) when the heap
    /// has a free slot and no incremental marking is running: exactly
    /// `Heap::alloc`'s free-list path over `Cell::Box(undefined)` (as
    /// [`Self::p_alloc_object`] for an object). Then `rax` = the box's handle
    /// bits; otherwise to `miss`, having changed nothing. Clobbers `rax`,
    /// `rcx`, `rdx`, `r9`, `r11`.
    pub(crate) fn p_alloc_box(&mut self, l: &JitLayout, realm_off: i32, miss: Label) {
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, p.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.p_pop_free_slot(l, miss);
        // `Cell::Box(undefined)`.
        self.p_store_rcx_imm(1, l.off_cell_tag, u32::from(p.box_disc));
        self.g_movabs(r::R11, crate::nanbox::NanBox::undefined().to_bits());
        self.g_store(r::RCX, p.off_box_val, r::R11);
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// Inline [`Realm::new_vm_function_from`](crate::realm::Realm) of VM
    /// function `func` over the register values at the frame displacements
    /// `caps` (at most [`CAPTURES_INLINE_CAP`](crate::cell::CAPTURES_INLINE_CAP)
    /// of them), when the heap has a free slot and no incremental marking is
    /// running: exactly `Heap::alloc`'s free-list path over
    /// `Cell::VmFunction { func, captures: Captures::from_slice(..) }` (as
    /// [`Self::p_alloc_object`] for an object) — the captures inline, the
    /// unused inline slots `undefined`, an empty `Vec`. Then `rax` = the
    /// closure's handle bits; otherwise to `miss`, having changed nothing.
    /// Its realm byte is the running realm's (`Realm::jit_vmfn_realm`).
    /// (The caller checks that the closure needs nothing else: no
    /// `[[Prototype]]` record, no per-slot realm table entry.) `owes`: the closure owes its
    /// `prototype` (its `owes_proto` set; the caller lists it, see
    /// `Realm::defer_vm_fn_prototype`). Clobbers `rax`, `rcx`, `rdx`,
    /// `r9`, `r11`.
    pub(crate) fn p_alloc_closure(
        &mut self,
        l: &JitLayout,
        realm_off: i32,
        func: u32,
        caps: &[i32],
        owes: bool,
        miss: Label,
    ) {
        use crate::cell::CAPTURES_INLINE_CAP;
        assert!(caps.len() <= CAPTURES_INLINE_CAP, "inline captures");
        let p = &l.props;
        self.g_load(r::R9, r::R15, realm_off);
        self.g_cmp_byte_imm(r::R9, p.marking, 0);
        self.g_jcc(cc::NE, miss);
        self.p_pop_free_slot(l, miss);
        // `Cell::VmFunction`, field by field.
        self.p_store_rcx_imm(1, l.off_cell_tag, u32::from(p.vmfn_disc));
        self.p_store_rcx_imm(4, p.off_vmfn_func, func);
        self.p_store_rcx_imm(1, p.off_vmfn_owes_proto, u32::from(owes));
        // The running realm's byte (`Realm::jit_vmfn_realm`; `r9` is still
        // the realm).
        self.g_mem(false, &[0x0f, 0xb6], r::R11, r::R9, p.vmfn_realm); // movzx r11d, byte [r9+..]
        self.g_mem(false, &[0x88], r::R11, r::RCX, p.off_vmfn_realm); // mov [rcx+..], r11b
        self.p_store_empty_vec(l, p.off_vmfn_caps_vec);
        self.p_store_rcx_imm(1, p.off_vmfn_caps_inline_len, caps.len() as u32);
        // Promoted registers' current values reach the frame first.
        self.spill_before_call();
        for (i, &d) in caps.iter().enumerate() {
            self.load_rax(d);
            self.g_store(r::RCX, p.off_vmfn_caps_inline + 8 * i as i32, r::RAX);
        }
        if caps.len() < CAPTURES_INLINE_CAP {
            self.g_movabs(r::R11, crate::nanbox::NanBox::undefined().to_bits());
            for i in caps.len()..CAPTURES_INLINE_CAP {
                self.g_store(r::RCX, p.off_vmfn_caps_inline + 8 * i as i32, r::R11);
            }
        }
        // The slot: its generation stays; age 0, occupied.
        self.p_load16(r::RAX, r::RCX, l.off_slot_gen);
        self.p_store_slot_young(l);
        // rax = NanBox::handle(generation << 32 | index).
        self.shl_rax_imm(32);
        self.p_or_rax_rdx();
        self.p_or_handle_tag_rax();
    }

    /// The call sequence's callee identification, inline (what
    /// `jit_callee_info` computes): for the value in `rax`, `rax` = its
    /// `function id | capture count << 32` and `rdx` = its captures when it
    /// is a VM closure, else `rax = u64::MAX`. Clobbers `rcx`, `r8`–`r11`.
    pub(crate) fn p_callee_info(&mut self, l: &JitLayout, realm_off: i32) {
        let none = self.new_label();
        let done = self.new_label();
        self.g_mov(r::R9, r::RAX);
        self.p_arena(realm_off, &l.props);
        self.g_mov(r::RAX, r::R9);
        self.p_handle_check(none);
        self.p_slot_of(l, none);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.props.vmfn_disc);
        self.jne(none);
        self.p_load32(r::RAX, r::RCX, l.props.off_vmfn_func);
        // The captures: inline in the cell, or in the `Vec`.
        let on_heap = self.new_label();
        self.p_load_u8_rdx(r::RCX, l.props.off_vmfn_caps_inline_len);
        self.g_cmp_byte_reg_imm(r::RDX, crate::cell::ARRAY_ON_HEAP);
        self.g_jcc(cc::E, on_heap);
        self.p_shl_rdx_32();
        self.p_or_rax_rdx();
        self.g_lea(r::RDX, r::RCX, l.props.off_vmfn_caps_inline);
        self.jmp(done);
        self.bind(on_heap);
        self.g_load(r::RDX, r::RCX, l.props.off_vmfn_caps_len);
        self.p_shl_rdx_32();
        self.p_or_rax_rdx();
        self.g_load(r::RDX, r::RCX, l.props.off_vmfn_caps_ptr);
        self.jmp(done);
        self.bind(none);
        self.g_movabs(r::RAX, u64::MAX);
        self.bind(done);
    }
}

/// A `new` site's constructor cache, kept by `jit_construct_info`: the
/// constructor it last prepared, and what that took — the constructor's
/// auxiliary property object (holding `prototype` and the constructor marks)
/// with its shape, the slot of `prototype` there and the value read from it.
///
/// A hit needs the same constructor value (a VM function cell, so the same
/// function and captures), no cell swap since (so the same auxiliary object),
/// that object still of the recorded shape (so the same data keys: the
/// constructor mark present, no instance-field initializer, `prototype` in the
/// same slot) and that slot still holding the recorded object.
pub struct ConstructCache {
    ctor: u64,
    swaps: u32,
    slot: u32,
    aux: u64,
    aux_shape: Option<Rc<Shape>>,
    proto: u64,
}

impl core::fmt::Debug for ConstructCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ConstructCache")
            .field("ctor", &self.ctor)
            .field("warm", &self.aux_shape.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for ConstructCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstructCache {
    /// An empty cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            ctor: 0,
            swaps: 0,
            slot: 0,
            aux: 0,
            aux_shape: None,
            proto: 0,
        }
    }

    /// The `prototype` object for a `new ctor` when the cache holds `ctor`
    /// unchanged (see the type docs); `None` otherwise.
    pub(crate) fn hit(
        &self,
        realm: &crate::realm::Realm,
        ctor: u64,
    ) -> Option<crate::heap::Handle> {
        let shape = self.aux_shape.as_ref()?;
        if ctor != self.ctor || realm.jit_cell_swaps() != self.swaps {
            return None;
        }
        let aux = realm.jit_object(crate::heap::Handle::from_raw(self.aux))?;
        if !aux.shaped_shape().is_some_and(|s| Rc::ptr_eq(s, shape))
            || aux.slot(self.slot).map(crate::nanbox::NanBox::to_bits) != Some(self.proto)
        {
            return None;
        }
        crate::nanbox::NanBox::from_bits(self.proto)
            .as_handle()
            .map(crate::heap::Handle::from_raw)
    }

    /// Records a `new ctor` that found the object `proto` as `ctor.prototype`
    /// (the constructor having passed every other check).
    pub(crate) fn fill(
        &mut self,
        realm: &crate::realm::Realm,
        ctor: u64,
        proto: crate::nanbox::NanBox,
    ) {
        self.aux_shape = None;
        let Some(fh) = crate::nanbox::NanBox::from_bits(ctor)
            .as_handle()
            .map(crate::heap::Handle::from_raw)
        else {
            return;
        };
        let Some(aux) = realm.jit_aux_of(fh) else {
            return;
        };
        let Some(shape) = realm.jit_object(aux).and_then(|o| o.shaped_shape()) else {
            return;
        };
        let Some(slot) = shape.lookup("prototype") else {
            return;
        };
        *self = Self {
            ctor,
            swaps: realm.jit_cell_swaps(),
            slot,
            aux: aux.to_raw(),
            aux_shape: Some(Rc::clone(shape)),
            proto: proto.to_bits(),
        };
    }
}

/// A property-write site's add cache (part of a [`MethodSite`]): the last
/// write there that added the key as a new data property — on an object of
/// shape `from`, making it `to`, along a prototype chain of `depth` objects
/// (`levels`) that ends there and owns no property of that name.
///
/// A hit re-validates the whole chain as a [`MethodEntry`] does, and that it
/// still ends after `depth` objects: then no object on it has the key (data:
/// by shape; accessor: by key epoch), so no inherited setter, read-only
/// property or proxy can intercept the write, and the receiver (of shape
/// `from`, so without the key) gets a fresh writable, enumerable,
/// configurable data property — the child shape `to`.
///
/// `stamp` is as [`MethodEntry`]'s: the prototype epoch at which the chain was
/// last validated (every level watched), so that while it is current only
/// the receiver's link to `levels[0]` needs checking.
#[derive(Default)]
struct AddEntry {
    from: Option<Rc<Shape>>,
    to: Option<Rc<Shape>>,
    depth: u32,
    stamp: u64,
    levels: [ChainLevel; CHAIN_MAX],
}

impl MethodSite {
    /// The add cache's hit: when writing the site's key to `recv` is an add
    /// it recorded (see [`AddEntry`]), make it — exactly as the interpreter's
    /// write does — and return `true`; otherwise change nothing.
    pub(crate) fn try_add(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: u64,
        value: crate::nanbox::NanBox,
    ) -> bool {
        let e = &self.add;
        let (Some(from), Some(to)) = (e.from.as_ref(), e.to.as_ref()) else {
            return false;
        };
        let Some(h) = crate::nanbox::NanBox::from_bits(recv)
            .as_handle()
            .map(crate::heap::Handle::from_raw)
        else {
            return false;
        };
        let Some(o) = realm.jit_object(h) else {
            return false;
        };
        if o.jit_flags() != 0
            || !o.shaped_shape().is_some_and(|s| Rc::ptr_eq(s, from))
            || !o.jit_add_ok()
        {
            return false;
        }
        let mut cur = o.proto();
        for level in &e.levels[..e.depth as usize] {
            let Some(p) = cur.filter(|p| p.to_raw() == level.handle) else {
                return false;
            };
            let Some(po) = realm.jit_object(p) else {
                return false;
            };
            if po.jit_flags() & FLAG_EXOTIC != 0
                || po.key_epoch() != level.epoch
                || !po
                    .shaped_shape()
                    .zip(level.shape.as_ref())
                    .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
            {
                return false;
            }
            cur = po.proto();
        }
        if cur.is_some() {
            return false;
        }
        // The chain holds as recorded: restamp the entry (when every level
        // is still watched) so compiled code takes it inline again.
        let restamp = levels_watched(realm, &e.levels[..e.depth as usize]);
        let to = Rc::clone(to);
        if restamp {
            self.add.stamp = crate::object::proto_epoch();
        }
        realm.jit_add_transition(h, to, value)
    }

    /// Records a write of the site's key to the object at `recv` that took it
    /// from shape `before` to its current shape, when that was an add the
    /// [`AddEntry`] check can prove again (else leaves the cache as it was).
    pub(crate) fn fill_add(
        &mut self,
        realm: &mut crate::realm::Realm,
        recv: crate::heap::Handle,
        before: &Rc<Shape>,
    ) {
        if self.fills >= FILL_LIMIT {
            return;
        }
        let key = self.key();
        // Internal (`\0`-prefixed) keys have rules of their own.
        if key.starts_with('\0') {
            return;
        }
        let Some(o) = realm.jit_chain_object(recv) else {
            return;
        };
        let Some(to) = o.shaped_shape() else {
            return;
        };
        if o.jit_flags() != 0
            || !o.jit_add_ok()
            || !to.parent().is_some_and(|p| Rc::ptr_eq(p, before))
            || to.lookup(key) != Some(before.len())
        {
            return;
        }
        self.fills += 1;
        let mut entry = AddEntry {
            from: Some(Rc::clone(before)),
            to: Some(Rc::clone(to)),
            ..AddEntry::default()
        };
        let mut cur = o.proto();
        for (d, level) in (0u32..).zip(entry.levels.iter_mut()) {
            let Some(h) = cur else {
                entry.depth = d;
                self.store_add(realm, entry);
                return;
            };
            let Some(p) = realm.jit_chain_object(h) else {
                return;
            };
            let Some(ps) = p.shaped_shape() else {
                return;
            };
            if p.accessor(key).is_some() || ps.lookup(key).is_some() {
                return;
            }
            *level = ChainLevel {
                handle: h.to_raw(),
                shape: Some(Rc::clone(ps)),
                epoch: p.key_epoch(),
            };
            cur = p.proto();
        }
        if cur.is_none() {
            entry.depth = CHAIN_MAX as u32;
            self.store_add(realm, entry);
        }
    }

    /// Installs `entry` as the add cache, its chain watched and stamped.
    fn store_add(&mut self, realm: &mut crate::realm::Realm, mut entry: AddEntry) {
        watch_levels(realm, &entry.levels[..entry.depth as usize]);
        entry.stamp = crate::object::proto_epoch();
        self.add = entry;
    }
}

#[cfg(test)]
mod tests {
    use crate::heap::Handle;
    use crate::nanbox::NanBox;
    use crate::realm::Realm;

    /// Every offset compiled code reads through [`super::PropsLayout`] agrees
    /// with a safe read of the same field.
    #[test]
    #[allow(unsafe_code)]
    fn props_layout_matches_safe_reads() {
        let jl = super::super::compute_jit_layout();
        let l = &jl.props;
        let mut realm = Realm::new();
        // The pools are read below once filled by a sweep, which
        // GC-verification mode (`KATAAN_GC_VERIFY`) never does: it keeps
        // every swept slot, `extra` and rare parts included.
        realm.disable_gc_verify();
        let p = realm.new_object();
        let o = realm.new_object();
        realm.set_object_proto(o, Some(p));
        realm.set_property(o, "x", NanBox::number(1.0));
        let w = realm.new_object();
        realm.set_property(w, crate::shape::PRIM_WRAP_KEY, NanBox::number(0.0));
        let f = realm.new_vm_function(7, alloc::vec![NanBox::undefined(), NanBox::number(2.0)]);
        realm.add_jit_flags(p, crate::object::JIT_FLAG_NO_INLINE_SET);
        realm.define_accessor(p, "g", NanBox::undefined(), NanBox::undefined());
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        let farr = realm.new_array(alloc::vec![NanBox::number(1.0)]);
        realm.freeze_object(farr);
        // Objects past their inline slots, swept: their `extra` parts pooled
        // (and, past the near spill, their rare parts).
        for _ in 0..3 {
            let big = realm.new_object();
            for k in ["a", "b", "c", "d", "e", "f"] {
                realm.set_property(big, k, NanBox::number(1.0));
            }
            let far = realm.new_object();
            for i in 0..crate::object::FAR_FROM + 3 {
                realm.set_property(far, &alloc::format!("k{i}"), NanBox::number(1.0));
            }
        }
        realm.collect(&[p, o, w, f, arr, farr]);
        let pool = realm.jit_extra_pool_raw();
        assert!(pool.1 >= 3, "swept parts are pooled");
        let rares = realm.jit_rare_pool_raw();
        assert!(rares.1 >= 3, "swept far-only rare parts are pooled");
        let (base, len) = realm.jit_arena_slots();
        let rp = core::ptr::addr_of!(realm).cast::<u8>();
        // SAFETY: reads at probed offsets inside the live realm, its heap's slot
        // array and the objects/shapes they point to (as compiled code does).
        unsafe {
            let at = |off: i32| rp.add(usize::try_from(off).unwrap());
            assert_eq!(*at(l.heap_ptr).cast::<*const u8>(), base);
            assert_eq!(*at(l.heap_len).cast::<usize>(), len);
            assert_eq!(*at(l.pool_ptr).cast::<usize>(), pool.0);
            assert_eq!(*at(l.pool_len).cast::<usize>(), pool.1);
            assert_eq!(*at(l.rare_pool_ptr).cast::<usize>(), rares.0);
            assert_eq!(*at(l.rare_pool_len).cast::<usize>(), rares.1);
            // A pooled rare part: no far value, room for one at least.
            let rare = *(rares.0 as *const *const u8);
            let word = |off: i32| *rare.add(usize::try_from(off).unwrap()).cast::<usize>();
            assert_eq!(word(jl.rare_far_len), 0);
            assert!(word(jl.rare_far_cap) >= 1);
            let slot = |h: Handle| {
                let i = usize::try_from(h.to_raw() & 0xffff_ffff).unwrap();
                base.add(i * usize::try_from(jl.slot_stride).unwrap())
            };
            let field = |h: Handle, off: i32| slot(h).add(usize::try_from(off).unwrap());
            let oo = realm.jit_object(o).unwrap();
            assert_eq!(*field(o, l.off_proto).cast::<u64>(), p.to_raw());
            assert_eq!(
                *field(p, l.off_proto).cast::<u64>(),
                realm
                    .jit_object(p)
                    .unwrap()
                    .proto()
                    .map_or(crate::object::NO_PROTO, Handle::to_raw)
            );
            assert_eq!(*field(o, l.off_epoch).cast::<u32>(), oo.key_epoch());
            assert_eq!(*field(o, l.off_jit_flags), 0);
            assert_eq!(
                *field(p, l.off_jit_flags),
                crate::object::JIT_FLAG_NO_INLINE_SET
            );
            assert!((*field(o, l.off_extra).cast::<*const u8>()).is_null());
            let ex = *field(p, l.off_extra).cast::<*const u8>();
            assert!(!ex.is_null());
            let rare = *ex
                .add(usize::try_from(l.extra_rare).unwrap())
                .cast::<*const u8>();
            assert!(!rare.is_null());
            assert_eq!(
                *rare
                    .add(usize::try_from(l.rare_acc_len).unwrap())
                    .cast::<usize>(),
                1
            );
            let brands = |h: Handle| {
                let word = *field(h, jl.off_shape).cast::<*const u8>();
                *word.offset(isize::try_from(l.shape_brands).unwrap()) & 1
            };
            assert_eq!(brands(o), 0);
            assert_eq!(brands(w), 1);
            // The shape word's parent link and strong count.
            let shape_word = |h: Handle| *field(h, jl.off_shape).cast::<*const u8>();
            let oshape = std::rc::Rc::clone(oo.shape());
            // What a compiled-in layout compares the field with.
            assert_eq!(shape_word(o) as u64, super::shape_word(&oshape));
            let parent = *shape_word(o)
                .offset(isize::try_from(l.shape_parent).unwrap())
                .cast::<*const u8>();
            assert_eq!(
                parent,
                core::ptr::read(core::ptr::addr_of!(*oshape.parent().unwrap()).cast::<*const u8>())
            );
            let strong = *shape_word(o)
                .offset(isize::try_from(l.rc_strong).unwrap())
                .cast::<usize>();
            assert_eq!(strong, std::rc::Rc::strong_count(&oshape));
            assert_eq!(*field(arr, jl.off_arr_side), 0);
            assert_eq!(*field(farr, jl.off_arr_side), 1);
            assert_eq!(*field(arr, jl.off_arr_proto_set), 0);
            assert_eq!(
                *rp.add(usize::try_from(l.max_array_len).unwrap())
                    .cast::<usize>(),
                realm.limits.max_array_len
            );
            assert_eq!(*field(o, jl.off_slots_len).cast::<u16>(), 1);
            assert_eq!(
                *field(o, jl.off_inline).cast::<u64>(),
                NanBox::number(1.0).to_bits()
            );
            assert_eq!(*field(f, jl.off_cell_tag), l.vmfn_disc);
            let bx = realm.new_box();
            assert!(realm.box_set(bx, NanBox::number(6.5)));
            assert_eq!(*field(bx, jl.off_cell_tag), l.box_disc);
            assert_eq!(
                *field(bx, l.off_box_val).cast::<u64>(),
                NanBox::number(6.5).to_bits()
            );
            let nf = realm.new_native(0x4321);
            assert_eq!(*field(nf, jl.off_cell_tag), l.native_disc);
            assert_eq!(*field(nf, l.off_native_id).cast::<u16>(), 0x4321);
            let (fid, caps) = realm.vm_function(f).unwrap();
            assert_eq!(*field(f, l.off_vmfn_func).cast::<u32>(), fid);
            assert_eq!(*field(f, l.off_vmfn_owes_proto), 0);
            // The owing closures list's words.
            let (op, ol, oc) = (
                usize::try_from(l.owed_ptr).unwrap(),
                usize::try_from(l.owed_len).unwrap(),
                usize::try_from(l.owed_cap).unwrap(),
            );
            assert!(op != ol && ol != oc && op != oc);
            if caps.len() <= crate::cell::CAPTURES_INLINE_CAP {
                assert_eq!(
                    usize::from(*field(f, l.off_vmfn_caps_inline_len)),
                    caps.len()
                );
                assert_eq!(
                    field(f, l.off_vmfn_caps_inline).cast::<NanBox>(),
                    caps.as_ptr()
                );
            } else {
                assert_eq!(
                    *field(f, l.off_vmfn_caps_inline_len),
                    crate::cell::ARRAY_ON_HEAP
                );
                assert_eq!(*field(f, l.off_vmfn_caps_len).cast::<usize>(), caps.len());
                assert_eq!(
                    *field(f, l.off_vmfn_caps_ptr).cast::<*const NanBox>(),
                    caps.as_ptr()
                );
            }
        }
    }
}
