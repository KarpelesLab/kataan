//! **Inline objects** in the aarch64 baseline body: the x86-64 tier's
//! inline object allocation (`X64Assembler::p_alloc_object`), its
//! constructor record (`call_seq::ConstructFast`, which a `new` site's
//! leaf `jit_construct_info` fills), its add-cache hit
//! (`X64Assembler::p_add_prop_inline`) and its in-place store of any value
//! (`p_barrier_check`, `fieldrep`), lowered for this backend.
//!
//! **Allocation** ([`emit_alloc_object`]) is exactly `Heap::alloc`'s
//! free-list path over `Object::new(root shape)` with a given
//! `[[Prototype]]`: pop the free list, count the allocation, write the
//! object field by field (one strong count taken on the realm's root
//! shape), age 0 and occupied, its generation kept — when no incremental
//! marking runs (which would need the prototype shaded) and the free list
//! is not empty; else nothing is changed and the caller takes its helper.
//! A fresh young object with no marking running needs nothing from the
//! write barrier.
//!
//! **A `new`** ([`emit_construct_record`]) first asks its call site's
//! `ConstructFast` record: the same constructor value (which is its own
//! `new.target` here), at the prototype epoch the record was stamped at
//! (both constructors' cells and auxiliary objects are watched, so any
//! change to their own properties bumps it), a base constructor's
//! `prototype` still the recorded object where it is checked. Then the
//! construct is exactly "allocate an ordinary object whose `[[Prototype]]`
//! is the record's, then run the body its way enters" — with no call.
//!
//! **An add** ([`emit_add`]) is the hit of its write site's add cache
//! (`props::MethodSite`'s `AddEntry`, which `jit_helper_set_prop_site`
//! fills and serves): an ordinary shaped object with a zero flags byte
//! (extensible, neither sealed nor frozen, no generic-JIT flag — not even
//! the watched one, whose layout change only the helper reports) of the
//! entry's `from` shape, with room for one more value inline, in its near
//! spill (an `extra` part recording no accessor, attribute mark or
//! key-order log, or the heap's pool holding one for the first spilled
//! value) or past it in its far spill (the rare part's far array, or the
//! heap's rare-part pool holding one for the first far value) below the
//! dictionary threshold, whose prototype chain is the
//! recorded one (while the prototype epoch is the entry's stamp, only the
//! receiver's link to it needs checking; no prototype at all for an entry
//! of none), and whose value keeps `to`'s record of its Number-only slots
//! and needs nothing from the write barrier. Then the value goes into the
//! next slot, the slot count and key epoch go up and the object takes
//! `to` (one strong count moved from `from`, which `to` keeps alive as its
//! parent) — what `MethodSite::try_add` and `Realm::jit_add_transition`
//! do. Anything else changes nothing and goes to the helper.
//!
//! **A literal's definition** (`Op::InitProp`: a member of an object
//! literal, a class field; [`emit_init`]) is the same add through its
//! site's transition cache (`Object::init_data_cached`'s, whose cached
//! shape is the add's result and its parent the object's shape), with no
//! prototype chain to check: a define never consults it.
//!
//! `KATAAN_JIT_A64OBJ=0` turns all of it off (the helpers, as before).

// Only an aarch64 build runs this (the emitter is built and tested
// everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, Reg, Shift, ZR};
use super::a64_generic::{CTX, Layout, QNAN_R};
use crate::nanbox::NanBox;

/// Whether the aarch64 body allocates objects and adds properties inline
/// (`KATAAN_JIT_A64OBJ=0` turns it off; read once per process).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64OBJ").is_none_or(|v| v != "0"))
}

/// `crate::object::INLINE_SLOTS`, and where the far spill begins.
const INLINE: i64 = crate::object::INLINE_SLOTS as i64;
const FAR_FROM: i64 = crate::object::FAR_FROM as i64;

/// The `ConstructFast` word at `field` (its offset in the record) of a
/// call site.
fn fast(field: usize) -> i64 {
    (core::mem::offset_of!(super::call_seq::CallSite, fast) + field) as i64
}

/// With `x9` the constructor value of a `new` whose `new.target` it is
/// (`new C(…)`; or, `nt` given, of a `super(…)` whose `new.target` is that
/// register's value): when the call site `site`'s construct record holds
/// them at the current prototype epoch, with `key` (if given) its own
/// callee key,
/// for a base constructor whose `new.target.prototype` is still the
/// recorded object (checked where it lives, for an ordinary function's
/// writable `prototype`): `x1` = that prototype's raw handle, `x15` = the
/// record's way, and on. A derived constructor's record goes to `derived`
/// (with `x15` the way), or with `None` to `miss`; anything else to
/// `miss`. Clobbers `x2`, `x3`, `x10`, `x11`, `x13`.
pub(super) fn emit_construct_record(
    a: &mut A64Assembler,
    (site, nt): (u64, Option<crate::nbvm::Reg>),
    key: Option<u64>,
    (derived, miss): (Option<Label>, Label),
) {
    use super::call_seq::ConstructFast as F;
    use core::mem::offset_of;
    a.mov_wide(13, site);
    a.ldr(10, 13, fast(offset_of!(F, ctor)));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, miss);
    a.ldr(10, 13, fast(offset_of!(F, nt)));
    match nt {
        Some(r) => {
            a.ldr(11, super::a64_generic::REGS, super::a64_generic::slot(r));
            a.cmp(11, 10);
        }
        None => a.cmp(9, 10),
    }
    a.b_cond(Cond::Ne, miss);
    a.mov_wide(10, crate::object::proto_epoch_addr() as u64);
    a.ldr(10, 10, 0);
    a.ldr(11, 13, fast(offset_of!(F, stamp)));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    if let Some(k) = key {
        a.ldr(10, 13, fast(offset_of!(F, ident)));
        a.mov_wide(11, k);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, miss);
    }
    a.ldr(15, 13, fast(offset_of!(F, target)));
    a.cbz(15, miss);
    a.ldr(10, 13, fast(offset_of!(F, derived)));
    a.cbnz(10, derived.unwrap_or(miss));
    emit_record_proto(a, miss);
}

/// With `x13` a call site whose construct record holds (its checks passed
/// with no Rust code run since, or just now): `new.target.prototype`,
/// where it may change (an ordinary function's writable `prototype`, which
/// compiled code may store into), still the recorded object — then `x1` =
/// its raw handle; else to `miss`. Clobbers `x10`, `x11`.
pub(super) fn emit_record_proto(a: &mut A64Assembler, miss: Label) {
    use super::call_seq::ConstructFast as F;
    use core::mem::offset_of;
    let fixed = a.new_label();
    a.ldr(10, 13, fast(offset_of!(F, pslot)));
    a.cbz(10, fixed);
    a.ldr(10, 10, 0);
    a.ldr(11, 13, fast(offset_of!(F, pbits)));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    a.bind(fixed);
    a.ldr(1, 13, fast(offset_of!(F, proto)));
}

/// Records the object [`emit_alloc_object`] just made (`x0`, its slot in
/// `x14`) as **fresh** in the frame words at `fresh` (`fp`-relative): the
/// bitwise NOT of its bits, then its heap slot (see [`emit_add`]'s
/// `fresh`). Clobbers `x10`.
pub(super) fn emit_note_fresh(a: &mut A64Assembler, fresh: i64) {
    a.mvn(10, 0);
    a.str(10, super::a64::FP, fresh);
    a.str(14, super::a64::FP, fresh + 8);
}

/// `x12` = the captures' pointer the call site `site`'s construct record
/// holds (past [`emit_construct_record`]).
pub(super) fn emit_record_caps(a: &mut A64Assembler, site: u64) {
    a.mov_wide(12, site);
    a.ldr(
        12,
        12,
        fast(core::mem::offset_of!(super::call_seq::ConstructFast, caps)),
    );
}

/// Inline `Realm::jit_new_object_with_proto` for the raw handle in `x1`
/// (kept): see the module docs. Then `x0` = the object's handle bits and
/// `x14` its heap slot; otherwise to `miss`, having changed nothing.
/// Clobbers `x2`, `x10..x13`.
pub(super) fn emit_alloc_object(a: &mut A64Assembler, l: &Layout, miss: Label) {
    let jl = super::compute_jit_layout();
    let p = &jl.props;
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.marking));
    a.cbnz(10, miss);
    // The free list's last slot: x2 = its index, x14 = it.
    a.ldr(12, 11, i64::from(l.free_len));
    a.cbz(12, miss);
    a.sub_imm(12, 12, 1);
    a.ldr(13, 11, i64::from(l.free_ptr));
    a.add_shifted(13, 13, 12, Shift::Lsl, 2);
    a.ldr_w(2, 13, 0);
    a.str(12, 11, i64::from(l.free_len));
    a.ldr(12, 11, i64::from(l.heap_allocs));
    a.add_imm(12, 12, 1);
    a.str(12, 11, i64::from(l.heap_allocs));
    a.ldr(12, 11, i64::from(l.heap_ptr));
    emit_slot_at(a, l);
    // `Cell::Object(Object::new(root))`, field by field: the tags, a zero
    // flags byte, no slots, key epoch 0 (one word when the layout puts
    // them in that order at the cell's start).
    emit_obj_header(a, l, 0);
    a.ldr(10, 11, i64::from(p.root_shape));
    a.ldr(12, 10, i64::from(p.rc_strong));
    a.add_imm(12, 12, 1);
    a.str(12, 10, i64::from(p.rc_strong));
    a.str(10, 14, i64::from(l.off_shape));
    a.str(1, 14, i64::from(l.off_proto));
    a.str(ZR, 14, i64::from(l.off_extra));
    // (No inline value: entries past the slot count are never read or
    // traced, `Object`'s docs.) The slot: its generation stays; age 0,
    // occupied.
    emit_slot_marks(a, l);
    // x0 = NanBox::handle(generation << 32 | index).
    a.ldrh(10, 14, i64::from(l.off_slot_gen));
    a.mov_imm(0, NanBox::handle(0).to_bits());
    a.orr(0, 0, 2);
    a.add_shifted(0, 0, 10, Shift::Lsl, 32);
}

/// `Heap::alloc`'s free-list pop, the realm in `x11` (kept): `x2` = the
/// slot's index and `x14` = its address, the allocation counted; else to
/// `miss`, having changed nothing. Clobbers `x12`, `x13`.
fn emit_pop_free_slot(a: &mut A64Assembler, l: &Layout, miss: Label) {
    a.ldr(12, 11, i64::from(l.free_len));
    a.cbz(12, miss);
    a.sub_imm(12, 12, 1);
    a.ldr(13, 11, i64::from(l.free_ptr));
    a.add_shifted(13, 13, 12, Shift::Lsl, 2);
    a.ldr_w(2, 13, 0);
    a.str(12, 11, i64::from(l.free_len));
    a.ldr(12, 11, i64::from(l.heap_allocs));
    a.add_imm(12, 12, 1);
    a.str(12, 11, i64::from(l.heap_allocs));
    a.ldr(12, 11, i64::from(l.heap_ptr));
    emit_slot_at(a, l);
}

/// The slot at `x14` (index `x2`) young and occupied, its generation kept,
/// and `x0` = the handle bits of the cell made there. Clobbers `x10`.
fn emit_slot_young(a: &mut A64Assembler, l: &Layout) {
    emit_slot_marks(a, l);
    a.ldrh(10, 14, i64::from(l.off_slot_gen));
    a.mov_imm(0, NanBox::handle(0).to_bits());
    a.orr(0, 0, 2);
    a.add_shifted(0, 0, 10, Shift::Lsl, 32);
}

/// Inline `Realm::new_object_in_shape` for an object literal
/// (`Op::NewObjectLit`) of the registers `vals` (at most
/// `objlit::OBJ_LIT_MAX_KEYS`: the inline slots and the near spill),
/// through its site's memo at `cache` (`objlit::LitShapeCache`), as the
/// x86-64 tier's `p_alloc_object_lit`: when the memo is armed for this
/// realm's root shape, every value keeps the memo's layout's record of its
/// Number-only slots (`fieldrep`), the dictionary threshold is above the
/// key count, the heap has a free slot (and a literal of more values than
/// the inline slots a pooled `extra` part) and no incremental marking runs
/// — `Heap::alloc`'s free-list path over `Object::with_data(shape, vals)`
/// with the realm's default `[[Prototype]]`. Then `x0` = the object's bits
/// and `x14` its slot; otherwise to `miss`, having changed nothing.
/// Clobbers `x1..x6`, `x10..x13`.
pub(super) fn emit_alloc_object_lit(
    a: &mut A64Assembler,
    l: &Layout,
    cache: u64,
    vals: &[crate::nbvm::Reg],
    miss: Label,
) {
    use super::a64_generic::{REGS, slot};
    use crate::nbvm::objlit::LitShapeCache as C;
    let p = &super::compute_jit_layout().props;
    let n = vals.len();
    let spill = n > INLINE as usize;
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.marking));
    a.cbnz(10, miss);
    // The memo, armed for this realm (its root is never null when set, and
    // the realm's always is: equal means armed here); its shape in `x6`.
    a.mov_wide(1, cache);
    a.ldr(10, 1, i64::from(C::ROOT_OFF));
    a.ldr(12, 11, i64::from(p.root_shape));
    a.cmp(10, 12);
    a.b_cond(Cond::Ne, miss);
    a.ldr(6, 1, i64::from(C::SHAPE_OFF));
    // The layout's record of its Number-only slots (`fieldrep`): all the
    // values' slots marked (the usual case: a literal's slot that takes a
    // non-Number is marked from its first one on), else each value a
    // Number or its slot marked. (`x3`: the inverted record, a slot's bit
    // clear when marked.)
    let checked: alloc::vec::Vec<(usize, crate::nbvm::Reg)> =
        vals.iter().copied().enumerate().take(31).collect();
    if !checked.is_empty() {
        let done = a.new_label();
        let all: u64 = checked.iter().map(|&(i, _)| 1u64 << i).sum();
        a.ldr(3, 6, i64::from(p.shape_any));
        a.mvn(3, 3);
        a.mov_imm(4, all);
        a.tst(3, 4);
        a.b_cond(Cond::Eq, done);
        for (i, v) in checked {
            let ok = a.new_label();
            a.tbz(3, i as u8, ok);
            a.ldr(5, REGS, slot(v));
            emit_if_number(a, 5, ok);
            a.b(miss);
            a.bind(ok);
        }
        a.bind(done);
    }
    a.ldr(10, 11, i64::from(p.dict_threshold));
    a.cmp_imm(10, n as i64);
    a.b_cond(Cond::Ls, miss);
    if spill {
        a.ldr(10, 11, i64::from(p.pool_len));
        a.cbz(10, miss);
    }
    emit_pop_free_slot(a, l, miss);
    // `Cell::Object(Object::with_data(shape, vals))` with the default
    // prototype, field by field.
    emit_obj_header(a, l, n as u16);
    a.ldr(10, 6, i64::from(p.rc_strong));
    a.add_imm(10, 10, 1);
    a.str(10, 6, i64::from(p.rc_strong));
    a.str(6, 14, i64::from(l.off_shape));
    a.ldr(10, 11, i64::from(l.default_proto));
    a.str(10, 14, i64::from(l.off_proto));
    if spill {
        // The pool's last part (a fresh one), now the object's, in `x1`.
        a.ldr(12, 11, i64::from(p.pool_len));
        a.sub_imm(12, 12, 1);
        a.str(12, 11, i64::from(p.pool_len));
        a.ldr(13, 11, i64::from(p.pool_ptr));
        a.ldr_idx(1, 13, 12);
        a.str(1, 14, i64::from(l.off_extra));
    } else {
        a.str(ZR, 14, i64::from(l.off_extra));
    }
    for (i, &v) in vals.iter().enumerate() {
        a.ldr(10, REGS, slot(v));
        if (i as i64) < INLINE {
            a.str(10, 14, i64::from(l.off_inline) + 8 * i as i64);
        } else {
            a.str(10, 1, i64::from(l.extra_near) + 8 * (i as i64 - INLINE));
        }
    }
    // (The inline entries past the values are never read or traced.)
    emit_slot_young(a, l);
}

/// Inline `Realm::new_array_from_slice` of the registers `elems` (at most
/// `cell::ARRAY_INLINE_CAP`), as the x86-64 tier's `p_alloc_array`: when
/// no incremental marking runs, a new array needs no explicit
/// `[[Prototype]]` record (`jit_array_proto_default`) and the heap has a
/// free slot — `Heap::alloc`'s free-list path over `ArrayElems::from_slice`
/// (an empty `Vec`, no side state, the realm's array tag, the elements
/// inline, the other inline slots `undefined`). Then `x0` = the array's
/// bits; otherwise to `miss`, having changed nothing. Clobbers `x2`,
/// `x10..x14`.
pub(super) fn emit_alloc_array(
    a: &mut A64Assembler,
    l: &Layout,
    elems: &[crate::nbvm::Reg],
    miss: Label,
) {
    use super::a64_generic::{REGS, slot};
    use crate::cell::ARRAY_INLINE_CAP;
    let jl = super::compute_jit_layout();
    let p = &jl.props;
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.marking));
    a.cbnz(10, miss);
    a.ldrb(10, 11, i64::from(p.array_proto_default));
    a.cbz(10, miss);
    emit_pop_free_slot(a, l, miss);
    a.mov_imm(10, u64::from(l.cell_array_disc));
    a.strb(10, 14, i64::from(l.off_cell_tag));
    for (k, &w) in l.empty_vec.iter().enumerate() {
        a.mov_imm(10, w);
        a.str(10, 14, i64::from(jl.off_arr_vec) + 8 * k as i64);
    }
    a.strb(ZR, 14, i64::from(l.off_arr_side));
    a.ldrb(10, 11, i64::from(l.array_tag));
    a.strb(10, 14, i64::from(l.off_arr_proto_set));
    a.mov_imm(10, elems.len() as u64);
    a.strb(10, 14, i64::from(l.off_arr_inline_len));
    for (i, &e) in elems.iter().enumerate() {
        a.ldr(10, REGS, slot(e));
        a.str(10, 14, i64::from(l.off_arr_inline) + 8 * i as i64);
    }
    if elems.len() < ARRAY_INLINE_CAP {
        a.mov_imm(10, NanBox::undefined().to_bits());
        for i in elems.len()..ARRAY_INLINE_CAP {
            a.str(10, 14, i64::from(l.off_arr_inline) + 8 * i as i64);
        }
    }
    emit_slot_young(a, l);
}

/// The header of a fresh `Cell::Object` of `n` slots and key epoch `n` in
/// the slot at `x14` (as the x86-64 tier's `p_store_obj_header`).
/// Clobbers `x10`.
fn emit_obj_header(a: &mut A64Assembler, l: &Layout, n: u16) {
    let p = &super::compute_jit_layout().props;
    let t = l.off_cell_tag;
    if (l.off_od_tag, l.obj_shaped_disc) == (t, l.cell_object_disc)
        && l.off_jit_flags == t + 1
        && l.off_slots_len == t + 2
        && p.off_epoch == t + 4
    {
        let word = u64::from(l.cell_object_disc) | u64::from(n) << 16 | u64::from(n) << 32;
        if word == 0 {
            a.str(ZR, 14, i64::from(t));
        } else {
            a.mov_imm(10, word);
            a.str(10, 14, i64::from(t));
        }
        return;
    }
    a.mov_imm(10, u64::from(l.cell_object_disc));
    a.strb(10, 14, i64::from(t));
    a.mov_imm(10, u64::from(l.obj_shaped_disc));
    a.strb(10, 14, i64::from(l.off_od_tag));
    a.strb(ZR, 14, i64::from(l.off_jit_flags));
    a.mov_imm(10, u64::from(n));
    a.strh(10, 14, i64::from(l.off_slots_len));
    a.str_w(10, 14, i64::from(p.off_epoch));
}

/// `x14` = the arena slot of index `x2`, the arena at `x12`. Clobbers
/// `x13`.
fn emit_slot_at(a: &mut A64Assembler, l: &Layout) {
    super::a64_generic::emit_slot_addr(a, l, (14, 2, 12, 13));
}

/// The slot at `x14` young and occupied (its age byte `0`, its occupancy
/// byte set; one halfword store when they are adjacent). Clobbers `x10`.
pub(super) fn emit_slot_marks(a: &mut A64Assembler, l: &Layout) {
    if l.off_slot_occ == l.off_slot_age + 1 {
        a.mov_imm(10, u64::from(l.slot_occupied) << 8);
        a.strh(10, 14, i64::from(l.off_slot_age));
    } else {
        a.strb(ZR, 14, i64::from(l.off_slot_age));
        a.mov_imm(10, u64::from(l.slot_occupied));
        a.strb(10, 14, i64::from(l.off_slot_occ));
    }
}

/// To `ok` when register `val` holds a Number. Clobbers `x2`.
fn emit_if_number(a: &mut A64Assembler, val: Reg, ok: Label) {
    a.and(2, val, QNAN_R);
    a.cmp(2, QNAN_R);
    a.b_cond(Cond::Ne, ok);
}

/// The representation check of a write of register `val` into slot
/// `slot` (a register's index) of an object whose layout's shape word is
/// in register `shape` (`fieldrep`): to `miss` when the value is not a
/// Number and the layout still has the slot as Number-only (slots from 64
/// on are not tracked). Clobbers `x2`.
pub(super) fn emit_field_rep(
    a: &mut A64Assembler,
    (val, shape, slot): (Reg, Reg, Reg),
    miss: Label,
) {
    let ok = a.new_label();
    emit_if_number(a, val, ok);
    a.cmp_imm(slot, 64);
    a.b_cond(Cond::Hs, ok);
    a.ldr(
        2,
        shape,
        i64::from(super::compute_jit_layout().props.shape_any),
    );
    a.asr(2, 2, slot);
    a.tbz(2, 0, miss);
    a.bind(ok);
}

/// Whether storing register `val` into the object or array whose slot is
/// `x14` needs nothing from the write barrier (`Realm::write_barrier`): a
/// non-handle value, or no incremental marking running and either a young
/// container, one whose next minor collection already rescans it whole, or
/// an old value (the x86-64 tier's `p_barrier_check`). Otherwise to
/// `miss`. `x5` = the realm (loaded here). Clobbers `x2..x4`.
pub(super) fn emit_barrier_check(a: &mut A64Assembler, l: &Layout, val: Reg, miss: Label) {
    let done = a.new_label();
    let old = i64::from(crate::gc::OLD_AGE);
    a.ldr(5, CTX, i64::from(l.realm));
    a.mov_imm(2, NanBox::handle(0).to_bits());
    a.cmp(val, 2);
    a.b_cond(Cond::Lo, done);
    a.ldrb(2, 5, i64::from(l.marking));
    a.cbnz(2, miss);
    a.ldrb(2, 14, i64::from(l.off_slot_age));
    a.cmp_imm(2, old);
    a.b_cond(Cond::Lo, done);
    a.ldrb(2, 14, i64::from(l.off_slot_dirty));
    a.mov_imm(3, u64::from(crate::heap::JIT_DIRTY_WHOLE));
    a.tst(2, 3);
    a.b_cond(Cond::Ne, done);
    // The value's slot (a rooted handle: only its age is read).
    a.ldr(2, 5, i64::from(l.heap_ptr));
    a.ldr(3, 5, i64::from(l.heap_len));
    a.mov_w(4, val);
    a.cmp(4, 3);
    a.b_cond(Cond::Hs, miss);
    super::a64_generic::emit_slot_addr(a, l, (4, 4, 2, 3));
    a.ldrb(2, 4, i64::from(l.off_slot_age));
    a.cmp_imm(2, old);
    a.b_cond(Cond::Lo, miss);
    a.bind(done);
}

/// The in-place store of any value: with `x15` the address of slot `x12`
/// of the object whose heap slot is `x14` and shape word `x10` (an
/// in-place store's guards passed) and `x8` the value, the value keeps the
/// layout's record of its Number-only slots and needs nothing from the
/// write barrier: then it is stored and on to `done`; else to `miss`,
/// nothing written. Clobbers `x2..x5`.
pub(super) fn emit_store_any(a: &mut A64Assembler, l: &Layout, done: Label, miss: Label) {
    emit_field_rep(a, (8, 10, 12), miss);
    emit_barrier_check(a, l, 8, miss);
    a.str(8, 15, 0);
    a.b(done);
}

/// The add-cache hit of the write site whose method site is `ms` (see the
/// module docs), with `x14` the heap slot of the receiver, an ordinary
/// shaped object of no host-exotic flag (an in-place store's family
/// checks passed), and `x8` the value: the add made, then on to `done`;
/// else to `miss`, having changed nothing. Clobbers `x0..x6`, `x11`.
///
/// `fresh`: the receiver is an object an inlined `new`'s guard allocated
/// inline ([`emit_note_fresh`]: its frame words still name it, so no Rust
/// code has run since) — so its flags byte is still zero, its `extra`
/// part, if an add gave it one, a pooled part whose rare part, if a far add
/// gave it one, records nothing but far values, it is young and no
/// incremental marking runs (only Rust code changes any of that): those
/// are not tested, nor the write barrier, which has nothing to do for a
/// young container while no marking runs.
pub(super) fn emit_add(
    a: &mut A64Assembler,
    l: &Layout,
    (ms, fresh): (u64, bool),
    (done, miss): (Label, Label),
) {
    use super::props::add_off as A;
    let chained = a.new_label();
    let no_proto = a.new_label();
    // The whole flags byte zero, the entry's `from` the object's shape.
    if !fresh {
        a.ldrb(2, 14, i64::from(l.off_jit_flags));
        a.cbnz(2, miss);
    }
    a.mov_wide(11, ms);
    a.ldr(2, 11, i64::from(A::FROM));
    a.cbz(2, miss);
    a.ldr(3, 14, i64::from(l.off_shape));
    a.cmp(2, 3);
    a.b_cond(Cond::Ne, miss);
    emit_room(a, l, fresh, miss);
    // The prototype chain: while the prototype epoch is the entry's stamp,
    // the validated one, so only the receiver's link to it is checked.
    a.ldr(3, 14, i64::from(l.off_proto));
    a.ldr_w(2, 11, i64::from(A::DEPTH));
    a.cbz(2, no_proto);
    a.mov_wide(2, crate::object::proto_epoch_addr() as u64);
    a.ldr(2, 2, 0);
    a.ldr(4, 11, i64::from(A::STAMP));
    a.cmp(2, 4);
    a.b_cond(Cond::Ne, miss);
    a.ldr(4, 11, i64::from(A::LEVEL0));
    a.cmp(3, 4);
    a.b_cond(Cond::Ne, miss);
    a.b(chained);
    a.bind(no_proto);
    a.cmp_imm(3, -1); // `NO_PROTO`
    a.b_cond(Cond::Ne, miss);
    a.bind(chained);
    // The value: `to`'s record of its Number-only slots kept, nothing for
    // the write barrier.
    a.ldr(6, 11, i64::from(A::TO));
    emit_field_rep(a, (8, 6, 0), miss);
    if !fresh {
        emit_barrier_check(a, l, 8, miss);
    }
    emit_commit(a, l);
    a.b(done);
}

/// Whether a straight run of writes to a fresh object whose adds are
/// compiled in is made at once ([`emit_fresh_run`]; `KATAAN_JIT_A64RUN=0`
/// turns it off; read once per process).
pub(super) fn fresh_runs_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64RUN").is_none_or(|v| v != "0"))
}

/// One add of a fresh run ([`emit_fresh_run`]): the add compiled in, the
/// value's register and the write's method site (its add cache's chain).
#[derive(Clone, Copy)]
pub(super) struct RunAdd {
    pub add: super::props::BakedAdd,
    pub src: crate::nbvm::Reg,
    pub ms: u64,
}

/// The adds of a straight run of writes to a fresh object (as the x86-64
/// tier's `p_add_fresh_run`, each a compiled-in add, `props::BakedAdd`, the
/// first's `from` the object's layout and each later one's `from` its
/// predecessor's `to`, every slot inline) at once, with `x14` the heap
/// slot of the object an inlined `new`'s guard allocated (its fresh words
/// still name it, so no Rust code has run since: its flags byte is zero,
/// it is young and no incremental marking runs, [`emit_add`]): when its
/// shape is the first add's `from`, the dictionary threshold is above the
/// last slot, the run's prototype chain is as validated (the head site's
/// run proof, `props::MethodSite::run`, at the current prototype epoch for
/// this `[[Prototype]]`, else every site's add entry, which then makes the
/// proof) and every value keeps the last layout's record of its Number-only
/// slots, the object goes straight to the last layout: the values, the
/// count, one strong count moved, the key epoch — the result the run's adds
/// make one by one (none of them can run code or throw once their checks
/// hold), then to `done`. Otherwise to `miss`, having changed nothing, with
/// `x14` kept. Clobbers `x2..x8`, `x11`.
pub(super) fn emit_fresh_run(
    a: &mut A64Assembler,
    l: &Layout,
    run: &[RunAdd],
    (done, miss): (Label, Label),
) {
    use super::props::add_off as A;
    use crate::nbvm::Reg;
    let (Some(first), Some(last)) = (run.first(), run.last()) else {
        a.b(miss);
        return;
    };
    let p = &super::compute_jit_layout().props;
    let slot = |r: Reg| 8 * i64::from(r);
    // The layout, the room.
    a.ldr(3, 14, i64::from(l.off_shape));
    a.mov_wide(2, first.add.from);
    a.cmp(2, 3);
    a.b_cond(Cond::Ne, miss);
    a.ldr(5, CTX, i64::from(l.realm));
    a.ldr(2, 5, i64::from(p.dict_threshold));
    a.cmp_imm(2, i64::from(last.add.slot));
    a.b_cond(Cond::Ls, miss);
    // The prototype chain: the head site's proof, else every site's entry
    // (a chain of no object never matches: the object has a prototype).
    let proved = a.new_label();
    let validate = a.new_label();
    a.ldr(6, 14, i64::from(l.off_proto));
    a.mov_wide(7, crate::object::proto_epoch_addr() as u64);
    a.ldr(7, 7, 0);
    a.mov_wide(11, first.ms);
    a.ldr(2, 11, i64::from(A::RUN_STAMP));
    a.cmp(2, 7);
    a.b_cond(Cond::Ne, validate);
    a.ldr(2, 11, i64::from(A::RUN_PROTO));
    a.cmp(2, 6);
    a.b_cond(Cond::Eq, proved);
    a.bind(validate);
    for r in run {
        a.mov_wide(11, r.ms);
        a.ldr_w(2, 11, i64::from(A::DEPTH));
        a.cbz(2, miss);
        a.ldr(2, 11, i64::from(A::STAMP));
        a.cmp(2, 7);
        a.b_cond(Cond::Ne, miss);
        a.ldr(2, 11, i64::from(A::LEVEL0));
        a.cmp(2, 6);
        a.b_cond(Cond::Ne, miss);
    }
    a.mov_wide(11, first.ms);
    a.str(7, 11, i64::from(A::RUN_STAMP));
    a.str(6, 11, i64::from(A::RUN_PROTO));
    a.bind(proved);
    // The values against the last layout's record of its Number-only slots.
    for r in run {
        let k = r.add.slot;
        if k < 64 && last.add.num_mask & (1 << k) != 0 {
            let ok = a.new_label();
            a.ldr(8, super::a64_generic::REGS, slot(r.src));
            emit_if_number(a, 8, ok);
            a.mov_wide(3, last.add.to);
            a.ldr(2, 3, i64::from(p.shape_any));
            a.tbz(2, k as u8, miss);
            a.bind(ok);
        }
    }
    // The commit.
    for r in run {
        a.ldr(8, super::a64_generic::REGS, slot(r.src));
        a.str(8, 14, i64::from(l.off_inline) + 8 * i64::from(r.add.slot));
    }
    a.mov_imm(2, u64::from(last.add.slot) + 1);
    a.strh(2, 14, i64::from(l.off_slots_len));
    a.mov_wide(3, last.add.to);
    a.ldr(2, 3, i64::from(p.rc_strong));
    a.add_imm(2, 2, 1);
    a.str(2, 3, i64::from(p.rc_strong));
    a.mov_wide(4, first.add.from);
    a.ldr(2, 4, i64::from(p.rc_strong));
    a.sub_imm(2, 2, 1);
    a.str(2, 4, i64::from(p.rc_strong));
    a.str(3, 14, i64::from(l.off_shape));
    a.ldr_w(2, 14, i64::from(p.off_epoch));
    a.add_imm(2, 2, run.len() as i64);
    a.str_w(2, 14, i64::from(p.off_epoch));
    // (The ways naming an object of a known layout: `emit_commit`'s.)
    a.emit_add_clears(14, 2);
    a.b(done);
}

/// The inline hit of a literal's own definition (`Op::InitProp`) through
/// its site's transition cache at `cache` (a `PropertyCache` armed by
/// `Object::init_data_cached`, whose cached shape is the add's result), as
/// the x86-64 tier's `p_init_prop_inline`: with `x14` the heap slot of an
/// ordinary shaped object of no host-exotic flag (the walk's family checks
/// passed) and `x8` the value, when the object's whole flags byte is zero,
/// its shape is the cached shape's parent, it has room for one more value
/// ([`emit_room`]) and the value keeps the cached shape's record of its
/// Number-only slots and needs nothing from the write barrier — the add
/// made (a define consults no prototype chain), the cache's hit counted,
/// then on to `done`; else to `miss`, having changed nothing. `fresh` as
/// for [`emit_add`]. Clobbers `x0..x6`, `x11`.
pub(super) fn emit_init(
    a: &mut A64Assembler,
    l: &Layout,
    (cache, fresh): (u64, bool),
    (done, miss): (Label, Label),
) {
    let jl = super::compute_jit_layout();
    if !fresh {
        a.ldrb(2, 14, i64::from(l.off_jit_flags));
        a.cbnz(2, miss);
    }
    // The cached shape (`x6`), whose parent must be the object's.
    a.mov_wide(11, cache);
    a.ldr(6, 11, i64::from(l.cache_shape_off));
    a.cbz(6, miss);
    a.ldr(2, 6, i64::from(jl.props.shape_parent));
    a.ldr(3, 14, i64::from(l.off_shape));
    a.cmp(2, 3);
    a.b_cond(Cond::Ne, miss);
    emit_room(a, l, fresh, miss);
    emit_field_rep(a, (8, 6, 0), miss);
    if !fresh {
        emit_barrier_check(a, l, 8, miss);
    }
    emit_commit(a, l);
    a.mov_wide(11, cache);
    a.ldr_w(2, 11, i64::from(jl.cache_hits_off));
    a.add_imm(2, 2, 1);
    a.str_w(2, 11, i64::from(jl.cache_hits_off));
    a.b(done);
}

/// The room an add needs on the object whose heap slot is `x14` (as the
/// x86-64 tier's `p_add_room`): below the dictionary threshold, and either
/// no `extra` part and room inline (or the inline slots just full and the
/// heap's pool holding a part for the first spilled value), or an `extra`
/// part recording no accessor, attribute mark or key-order log (not tested
/// when `fresh`: see [`emit_add`]) and room in its near spill — or, past
/// it, in its rare part's far spill (`props::far_adds_enabled`: a far
/// array of exactly the values before this one with spare capacity, or
/// for the first far value no rare part yet and the heap's rare-part pool
/// holding one, every pooled part having room for one value). Then `x0` =
/// the slot count, `x1` = the `extra` part (or `0`) and `x5` = the realm;
/// else to `miss`. Clobbers `x2..x4`.
fn emit_room(a: &mut A64Assembler, l: &Layout, fresh: bool, miss: Label) {
    let jl = super::compute_jit_layout();
    let p = &jl.props;
    let inline = a.new_label();
    let room = a.new_label();
    let plain = a.new_label();
    a.ldrh(0, 14, i64::from(l.off_slots_len));
    a.ldr(5, CTX, i64::from(l.realm));
    a.ldr(1, 14, i64::from(l.off_extra));
    a.cbz(1, inline);
    if !fresh {
        a.ldr(2, 1, i64::from(l.extra_rare));
        a.cbz(2, plain);
        // (Each word is a length or a pointer: zero exactly when empty.)
        a.ldr(3, 2, i64::from(p.rare_acc_len));
        for off in core::iter::once(p.rare_key_order).chain(p.rare_marks_len) {
            a.ldr(4, 2, i64::from(off));
            a.orr(3, 3, 4);
        }
        a.cbnz(3, miss);
    }
    a.bind(plain);
    a.cmp_imm(0, FAR_FROM);
    if super::props::far_adds_enabled() {
        let first = a.new_label();
        a.b_cond(Cond::Lo, room);
        // A far value: the far array holds exactly the values before it
        // and has room for one more, or this is the first and the pool has
        // a rare part to give.
        a.ldr(2, 1, i64::from(l.extra_rare));
        a.cbz(2, first);
        a.ldr(3, 2, i64::from(jl.rare_far_len));
        a.sub_imm(4, 0, FAR_FROM);
        a.cmp(3, 4);
        a.b_cond(Cond::Ne, miss);
        a.ldr(3, 2, i64::from(jl.rare_far_cap));
        a.cmp(4, 3);
        a.b_cond(Cond::Hs, miss);
        a.b(room);
        a.bind(first);
        a.cmp_imm(0, FAR_FROM);
        a.b_cond(Cond::Ne, miss);
        a.ldr(2, 5, i64::from(p.rare_pool_len));
        a.cbz(2, miss);
        a.b(room);
    } else {
        a.b_cond(Cond::Hs, miss);
        a.b(room);
    }
    a.bind(inline);
    a.cmp_imm(0, INLINE);
    a.b_cond(Cond::Lo, room);
    a.b_cond(Cond::Ne, miss);
    // The inline slots are full: the value starts the near spill, in a
    // pooled `extra` part.
    a.ldr(2, 5, i64::from(p.pool_len));
    a.cbz(2, miss);
    a.bind(room);
    a.ldr(2, 5, i64::from(p.dict_threshold));
    a.cmp(0, 2);
    a.b_cond(Cond::Hs, miss);
}

/// An add's commit past [`emit_room`] (its `x0`, `x5` kept; nothing run
/// since but what changes no part of the object), to the shape `x6` (a
/// child of the object's, which keeps it alive) with the value `x8` in
/// the next slot — inline, in the near spill (a first spilled value in the
/// pool's last part, now the object's) or in the far array (a first far
/// value's rare part the rare-part pool's last, now the part's), whose
/// length goes up — then the count, the shape (one strong count moved
/// from the old to the new) and the key epoch. Clobbers `x0..x4`.
fn emit_commit(a: &mut A64Assembler, l: &Layout) {
    let jl = super::compute_jit_layout();
    let p = &jl.props;
    let spill = a.new_label();
    let have = a.new_label();
    let put = a.new_label();
    a.cmp_imm(0, INLINE);
    a.b_cond(Cond::Hs, spill);
    a.add_shifted(2, 14, 0, Shift::Lsl, 3);
    a.str(8, 2, i64::from(l.off_inline));
    a.b(put);
    a.bind(spill);
    a.ldr(1, 14, i64::from(l.off_extra));
    a.cbnz(1, have);
    a.ldr(2, 5, i64::from(p.pool_len));
    a.sub_imm(2, 2, 1);
    a.str(2, 5, i64::from(p.pool_len));
    a.ldr(3, 5, i64::from(p.pool_ptr));
    a.ldr_idx(1, 3, 2);
    a.str(1, 14, i64::from(l.off_extra));
    a.bind(have);
    if super::props::far_adds_enabled() {
        let far = a.new_label();
        let have_rare = a.new_label();
        a.cmp_imm(0, FAR_FROM);
        a.b_cond(Cond::Hs, far);
        a.add_shifted(2, 1, 0, Shift::Lsl, 3);
        a.str(8, 2, i64::from(l.extra_near) - 8 * INLINE);
        a.b(put);
        a.bind(far);
        a.ldr(2, 1, i64::from(l.extra_rare));
        a.cbnz(2, have_rare);
        a.ldr(3, 5, i64::from(p.rare_pool_len));
        a.sub_imm(3, 3, 1);
        a.str(3, 5, i64::from(p.rare_pool_len));
        a.ldr(4, 5, i64::from(p.rare_pool_ptr));
        a.ldr_idx(2, 4, 3);
        a.str(2, 1, i64::from(l.extra_rare));
        a.bind(have_rare);
        // (`emit_room` saw the far array hold exactly the values before.)
        a.ldr(3, 2, i64::from(jl.rare_far_len));
        a.add_imm(4, 3, 1);
        a.str(4, 2, i64::from(jl.rare_far_len));
        a.ldr(4, 2, i64::from(l.rare_far_ptr));
        a.str_idx(8, 4, 3);
    } else {
        a.add_shifted(2, 1, 0, Shift::Lsl, 3);
        a.str(8, 2, i64::from(l.extra_near) - 8 * INLINE);
    }
    a.bind(put);
    a.add_imm(0, 0, 1);
    a.strh(0, 14, i64::from(l.off_slots_len));
    a.ldr(2, 6, i64::from(p.rc_strong));
    a.add_imm(2, 2, 1);
    a.str(2, 6, i64::from(p.rc_strong));
    a.ldr(3, 14, i64::from(l.off_shape));
    a.ldr(2, 3, i64::from(p.rc_strong));
    a.sub_imm(2, 2, 1);
    a.str(2, 3, i64::from(p.rc_strong));
    a.str(6, 14, i64::from(l.off_shape));
    a.ldr_w(2, 14, i64::from(p.off_epoch));
    a.add_imm(2, 2, 1);
    a.str_w(2, 14, i64::from(p.off_epoch));
    // (The ways naming an object of a known layout, which this one may
    // be: `a64_recv::Plan::prove_shapes`.)
    a.emit_add_clears(14, 2);
}
