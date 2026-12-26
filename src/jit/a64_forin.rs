//! The aarch64 baseline body's compiled `for (k in o)` loops, as the
//! x86-64 tier's (`super::forin`, whose sites, tables, helpers and proofs
//! these are): the loop's `EnumKeys`, its key read, its per-key liveness
//! check `k in o`, the body's `o[k]` and `o.hasOwnProperty(k)`.
//!
//! The bytecode of a hosted `for-in` is `obj = <o>; arr = EnumKeys(obj);
//! … cur = arr[i]; live = cur in obj; …`, and a binding `k` of the key is
//! a copy of `cur`. The loop's `EnumKeys` goes through
//! `jit_helper_enum_keys`, which leaves the memoized key list's
//! [`KeyTable`] (or none) in the loop's [`ForInSite`]; then:
//!
//! - `cur = arr[i]` is the table's key `i` when `arr` is the table's array;
//! - `cur in obj` is `true` when `arr` is the table's array, `obj` (a
//!   shaped ordinary object without the exotic flag) has the table's layout
//!   and key `i` of the table is `cur` with a slot of its own;
//! - and that check records, in the loop's [`Memo`] (four frame words),
//!   the object it walked (when it has no accessors and no String has an
//!   auxiliary object) and the key it found with its slot, so that `o[k]`
//!   is that slot's value and `o.hasOwnProperty(k)` is `true` (the site's
//!   chain cache finding the built-in on `o`) for that very object and key
//!   until the next call.
//!
//! Anything else is the helpers' (`jit_helper_has_prop`, the interpreter's
//! op). Why this is exact is the x86-64 tier's argument (`super::forin`):
//! a table holds its array as a GC root while the site holds the table, so
//! while `arr` is the table's array its keys are the table's; `obj` is
//! written by nothing after the loop's `EnumKeys`; and only Rust code,
//! which runs behind a call (`blr`, after which the memo's object word is
//! emptied), can move or free a heap slot, make an object a dictionary or
//! exotic, give it an accessor, delete a property or set `str_special`.
//! The memo's object and key words hold the bitwise NOT of their values:
//! the emptied word, `0`, is then the NOT of `u64::MAX`, no value's bits.

use super::Label;
use super::a64::{A64Assembler, Cond, FP, Shift};
use super::a64_generic::{CTX, Helpers, Layout, QNAN_R, REGS, slot};
use crate::nanbox::NanBox;
use crate::nbvm::{Op, Reg};
use crate::realm::{ForInSite, KeyTable};
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// At most this many loops of a body get the memo (each four frame words).
pub(super) const MAX_LOOPS: usize = 8;

/// One compiled `for-in` loop: its site's index and its registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Loop {
    pub(super) site: usize,
    /// The key array's, the key index's and the object's registers.
    pub(super) arr: Reg,
    pub(super) index: Reg,
    pub(super) obj: Reg,
}

/// The `for-in` loops of a body.
#[derive(Default)]
pub(crate) struct Plan {
    /// Per op: the site of a loop's `EnumKeys`.
    pub(super) site_at: Vec<Option<usize>>,
    /// Per op: the loop whose key read (`cur = arr[i]`) it is.
    pub(super) read_at: Vec<Option<Loop>>,
    /// Per register: the loop whose current key it holds (`None` for any
    /// other register, or one two loops' keys reach).
    pub(super) key: Vec<Option<Loop>>,
    /// The loops' sites (stable addresses: the body owns them).
    pub(super) sites: Box<[ForInSite]>,
}

impl Plan {
    /// The address of site `i`.
    pub(super) fn site_addr(&self, i: usize) -> Option<u64> {
        self.sites.get(i).map(|s| core::ptr::from_ref(s) as u64)
    }

    /// The loop whose key register is `k`.
    pub(super) fn key_loop(&self, k: Reg) -> Option<Loop> {
        self.key.get(k as usize).copied().flatten()
    }
}

/// Whether `op` may write register `r`: its destination for the ops that
/// write only that, nothing for a branch, else (conservatively) every
/// register it names.
fn writes(op: &Op, r: Reg) -> bool {
    match *op {
        Op::Relational { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Lt { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::GetElem { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::LoadConst { dst, .. }
        | Op::Move { dst, .. } => dst == r,
        Op::Jump { .. } | Op::JumpIfFalse { .. } => false,
        _ => {
            let hit = core::cell::Cell::new(false);
            crate::bytecode::op_for_each_reg(op, &|x| hit.set(hit.get() || x == r));
            hit.get()
        }
    }
}

/// Finds the body's `for-in` loops (see the module docs): at most
/// [`MAX_LOOPS`].
pub(super) fn plan(ops: &[Op], n_regs: usize) -> Plan {
    let n = ops.len();
    let writers = |reg: Reg| {
        (0..n)
            .filter(|&pc| writes(&ops[pc], reg))
            .collect::<Vec<usize>>()
    };
    let mut site_at = vec![None; n];
    let mut read_at = vec![None; n];
    let mut key: Vec<Option<Option<Loop>>> = vec![None; n_regs];
    let mut n_sites = 0;
    for e in 0..n {
        let Op::EnumKeys { dst: arr, obj } = ops[e] else {
            continue;
        };
        if n_sites == MAX_LOOPS
            || arr == obj
            || (arr as usize) >= n_regs
            || (obj as usize) >= n_regs
            || writers(obj).iter().any(|&w| w > e)
            || writers(arr) != [e]
        {
            continue;
        }
        // The loop's one element read of its key array.
        let mut reads = (e + 1..n).filter_map(|pc| match ops[pc] {
            Op::GetElem { dst, arr: a, index } if a == arr => Some((pc, dst, index)),
            _ => None,
        });
        let (Some((read, cur, index)), None) = (reads.next(), reads.next()) else {
            continue;
        };
        if (cur as usize) >= n_regs
            || (index as usize) >= n_regs
            || cur == obj
            || cur == arr
            || index == arr
            || index == obj
        {
            continue;
        }
        let l = Loop {
            site: n_sites,
            arr,
            index,
            obj,
        };
        n_sites += 1;
        site_at[e] = Some(l.site);
        read_at[read] = Some(l);
        // `cur` and its copies.
        let mut mine = vec![false; n_regs];
        mine[cur as usize] = true;
        loop {
            let mut grew = false;
            for op in ops {
                if let Op::Move { dst, src } = *op
                    && mine.get(src as usize) == Some(&true)
                    && mine.get(dst as usize) == Some(&false)
                {
                    mine[dst as usize] = true;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
        for (r, _) in mine.iter().enumerate().filter(|m| *m.1) {
            key[r] = match key[r] {
                None => Some(Some(l)),
                Some(_) => Some(None),
            };
        }
    }
    Plan {
        site_at,
        read_at,
        key: key.into_iter().map(Option::flatten).collect(),
        sites: (0..n_sites).map(|_| ForInSite::new()).collect(),
    }
}

/// A loop's memo: four frame words (`fp`-relative), the object's emptied
/// by the prologue and after every call.
#[derive(Clone, Copy, Debug)]
pub(super) struct Memo {
    /// `!bits` of the object the liveness check last walked (`0`: none).
    pub(super) obj: i64,
    /// Its heap slot's address.
    pub(super) cell: i64,
    /// `!bits` of the key that check then found an own data property
    /// (`0`: none).
    pub(super) key: i64,
    /// That key's slot in the object's layout.
    pub(super) slot: i64,
}

impl Memo {
    /// Frame bytes per memo.
    pub(super) const BYTES: i64 = 32;

    /// Loop `site`'s memo, the memos starting at `[fp + base]`.
    pub(super) fn at(base: i64, site: usize) -> Self {
        let b = base + Self::BYTES * site as i64;
        Self {
            obj: b,
            cell: b + 8,
            key: b + 16,
            slot: b + 24,
        }
    }
}

/// A [`KeyTable`] or [`ForInSite`] field's offset.
macro_rules! off {
    ($t:ty, $f:ident) => {
        i64::try_from(core::mem::offset_of!($t, $f)).unwrap_or(i64::MAX)
    };
}

/// `x11` = the site's table and `x10` = the key index (register `index`,
/// truncated) when `arr`'s register holds the table's array and the
/// index is below its length; else to `miss`. Clobbers `x0`, `x12`,
/// `x13`, `d0`.
fn table_index(a: &mut A64Assembler, site: u64, lp: Loop, miss: Label) {
    a.mov_wide(11, site);
    a.ldr(11, 11, off!(ForInSite, table));
    a.ldr(12, 11, off!(KeyTable, array));
    a.cbz(12, miss);
    a.ldr(13, REGS, slot(lp.arr));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(0, REGS, slot(lp.index));
    a.and(10, 0, QNAN_R);
    a.cmp(10, QNAN_R);
    a.b_cond(Cond::Eq, miss);
    a.fmov_from_x(0, 0);
    a.fcvtzs(10, 0);
    a.ldr(12, 11, off!(KeyTable, len));
    a.cmp(10, 12);
    a.b_cond(Cond::Hs, miss);
}

/// The loop's `dst = EnumKeys(obj)` when the table its site holds is
/// still the key list of `obj`, as `Realm::for_in_table_hit` decides it
/// (x86-64's `fi_enum_hit`): a hosted run; `obj` a shaped ordinary object
/// whose flags byte is `0` (no exotic flag) and whose `extra` part, if
/// any, holds nothing but spilled values (`ObjectExtra::only_spill`, so
/// it is plain shaped); its shape word and slot count the table's (which
/// decides that it is no primitive wrapper); its `[[Prototype]]` the one
/// the table's chain was last found unchanged for, at the prototype epoch
/// that still is current; and the table's array made. Then that array is
/// stored with no call, on to `done`; else falls through, nothing done.
/// Clobbers `x0`, `x9..x15`.
pub(super) fn emit_enum_hit(
    a: &mut A64Assembler,
    l: &Layout,
    (dst, obj, site): (Reg, Reg, u64),
    walk: &dyn Fn(&mut A64Assembler, Label),
    done: Label,
) {
    let p = &super::compute_jit_layout().props;
    let miss = a.new_label();
    let plain = a.new_label();
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, miss);
    a.ldr(9, REGS, slot(obj));
    walk(a, miss);
    plain_object(a, l, miss);
    a.ldrb(10, 14, i64::from(l.off_jit_flags));
    a.cbnz(10, miss);
    // An `extra` part of spilled values only: no class tag (`u32::MAX`),
    // and a rare part (if any) with no accessors, key-order log, attribute
    // marks, dictionary, attribute index or hidden prefix.
    a.ldr(10, 14, i64::from(l.off_extra));
    a.cbz(10, plain);
    a.ldr_w(11, 10, i64::from(p.extra_class_tag));
    a.mvn_w(11, 11);
    a.cbnz(11, miss);
    a.ldr(11, 10, i64::from(p.extra_rare));
    a.cbz(11, plain);
    a.ldr(12, 11, i64::from(p.rare_acc_len));
    for off in [p.rare_key_order]
        .into_iter()
        .chain(p.rare_marks_len)
        .chain(p.rare_other_words)
    {
        a.ldr(13, 11, i64::from(off));
        a.orr(12, 12, 13);
    }
    a.cbnz(12, miss);
    a.ldr_w(12, 11, i64::from(p.rare_hidden_prefix));
    a.cbnz(12, miss);
    a.bind(plain);
    a.mov_wide(11, site);
    a.ldr(11, 11, off!(ForInSite, table));
    a.ldr(12, 11, off!(KeyTable, shape_word));
    a.ldr(13, 14, i64::from(l.off_shape));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(12, 11, off!(KeyTable, shape_len));
    a.ldrh(13, 14, i64::from(l.off_slots_len));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(12, 11, off!(KeyTable, proto_raw));
    a.ldr(13, 14, i64::from(l.off_proto));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.mov_imm(12, crate::object::proto_epoch_addr() as u64);
    a.ldr(12, 12, 0);
    a.ldr(13, 11, off!(KeyTable, stamp));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(0, 11, off!(KeyTable, array));
    a.cbz(0, miss);
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(miss);
}

/// The loop's key read `dst = arr[i]` (see the module docs): the table's
/// key `i`, on to `done`; else falls through, nothing done.
pub(super) fn emit_key_read(a: &mut A64Assembler, (dst, site, lp): (Reg, u64, Loop), done: Label) {
    let miss = a.new_label();
    table_index(a, site, lp, miss);
    a.ldr(12, 11, off!(KeyTable, bits_ptr));
    a.ldr_idx(0, 12, 10);
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(miss);
}

/// With `x14` the slot of an ordinary shaped object: `x0` = the slot, in
/// its layout, of the key in register `key` (maybe `NO_SLOT`) when `arr`
/// holds the site's table's array, the object has the table's layout and
/// the key is the table's `i`-th; else to `miss`. Clobbers `x10..x13`,
/// `d0`.
fn key_slot(a: &mut A64Assembler, l: &Layout, (site, lp, key): (u64, Loop, Reg), miss: Label) {
    table_index(a, site, lp, miss);
    a.ldr(12, 11, off!(KeyTable, shape_word));
    a.ldr(13, 14, i64::from(l.off_shape));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(12, 11, off!(KeyTable, bits_ptr));
    a.ldr_idx(12, 12, 10);
    a.ldr(13, REGS, slot(key));
    a.cmp(12, 13);
    a.b_cond(Cond::Ne, miss);
    a.ldr(12, 11, off!(KeyTable, slots_ptr));
    a.ldr_idx(0, 12, 10);
}

/// To `miss` unless the slot in `x14` holds a shaped ordinary object
/// without the exotic flag. Clobbers `x10`.
fn plain_object(a: &mut A64Assembler, l: &Layout, miss: Label) {
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(l.cell_object_disc));
    a.b_cond(Cond::Ne, miss);
    if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
        a.ldrb(10, 14, i64::from(l.off_od_tag));
        a.cmp_imm(10, i64::from(l.obj_shaped_disc));
        a.b_cond(Cond::Ne, miss);
    }
    a.ldrb(10, 14, i64::from(l.off_jit_flags));
    a.tbnz(
        10,
        crate::object::JIT_FLAG_EXOTIC.trailing_zeros() as u8,
        miss,
    );
}

/// The loop's liveness check `dst = key in obj` (see the module docs):
/// `true` with no call for an own key of the table's layout, recorded in
/// the memo `m`; else `jit_helper_has_prop`, else (`slow`) the
/// interpreter's op. The answer stored, on to `done`.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_in(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    (dst, key, obj): (Reg, Reg, Reg),
    (site, lp, m): (u64, Loop, Memo),
    (slow, done): (Label, Label),
    walk: &dyn Fn(&mut A64Assembler, Label),
    str_special: i32,
) {
    let walk_l = a.new_label();
    let walked = a.new_label();
    let found = a.new_label();
    let no_memo = a.new_label();
    let helper = a.new_label();
    // The receiver: the memo's, else walked (and recorded there).
    a.ldr(9, REGS, slot(obj));
    a.mvn(10, 9);
    a.ldr(11, FP, m.obj);
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, walk_l);
    a.ldr(14, FP, m.cell);
    a.bind(walked);
    key_slot(a, l, (site, lp, key), helper);
    a.mov_imm(10, crate::realm::NO_SLOT);
    a.cmp(0, 10);
    a.b_cond(Cond::Eq, helper);
    // The key's slot, for the body's `o[k]`.
    a.str(0, FP, m.slot);
    a.ldr(10, REGS, slot(key));
    a.mvn(10, 10);
    a.str(10, FP, m.key);
    a.bind(found);
    a.mov_imm(0, NanBox::boolean(true).to_bits());
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(walk_l);
    walk(a, helper);
    plain_object(a, l, helper);
    // A receiver a read in the body may take its keys' slots for (no
    // accessors, no String with an auxiliary object), else no memo.
    let no_acc = a.new_label();
    a.ldr(10, 14, i64::from(l.off_extra));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.extra_rare));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.rare_acc_len));
    a.cbnz(10, no_memo);
    a.bind(no_acc);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(str_special));
    a.cbnz(10, no_memo);
    a.ldr(9, REGS, slot(obj));
    a.mvn(10, 9);
    a.str(10, FP, m.obj);
    a.str(14, FP, m.cell);
    a.str(super::a64::ZR, FP, m.key);
    a.b(walked);
    a.bind(no_memo);
    key_slot(a, l, (site, lp, key), helper);
    a.mov_imm(10, crate::realm::NO_SLOT);
    a.cmp(0, 10);
    a.b_cond(Cond::Ne, found);
    // Anything else: the heap-only helper, else the interpreter's op.
    a.bind(helper);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(key));
    a.ldr(2, REGS, slot(obj));
    a.call_abs(h.has_prop);
    a.mov_imm(9, NanBox::undefined().to_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, slow);
    a.str(0, REGS, slot(dst));
    a.b(done);
}

/// Whether the memo `m` holds the object in `obj` and the key in `key`
/// (else to `miss`). Clobbers `x9..x11`.
fn memo_hit(a: &mut A64Assembler, m: Memo, (obj, key): (Reg, Reg), miss: Label) {
    a.ldr(9, REGS, slot(obj));
    a.mvn(10, 9);
    a.ldr(11, FP, m.obj);
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    a.ldr(9, REGS, slot(key));
    a.mvn(10, 9);
    a.ldr(11, FP, m.key);
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
}

/// The body's `dst = obj[key]` for the memo's object and key: the value
/// at the key's slot, on to `done`; else falls through, nothing done.
pub(super) fn emit_get(
    a: &mut A64Assembler,
    l: &Layout,
    (dst, obj, key): (Reg, Reg, Reg),
    m: Memo,
    done: Label,
) {
    const INLINE: i64 = crate::object::INLINE_SLOTS as i64;
    const FAR_FROM: i64 = (crate::object::INLINE_SLOTS + crate::object::SPILL_NEAR) as i64;
    let miss = a.new_label();
    let spill = a.new_label();
    let far = a.new_label();
    let have = a.new_label();
    memo_hit(a, m, (obj, key), miss);
    a.ldr(14, FP, m.cell);
    a.ldr(12, FP, m.slot);
    a.ldrh(13, 14, i64::from(l.off_slots_len));
    a.cmp(12, 13);
    a.b_cond(Cond::Hs, miss);
    a.cmp_imm(12, INLINE);
    a.b_cond(Cond::Hs, spill);
    a.add_shifted(15, 14, 12, Shift::Lsl, 3);
    a.add_imm(15, 15, i64::from(l.off_inline));
    a.b(have);
    a.bind(spill);
    a.ldr(15, 14, i64::from(l.off_extra));
    a.cmp_imm(12, FAR_FROM);
    a.b_cond(Cond::Hs, far);
    a.add_shifted(15, 15, 12, Shift::Lsl, 3);
    a.add_imm(15, 15, i64::from(l.extra_near) - 8 * INLINE);
    a.b(have);
    a.bind(far);
    a.ldr(15, 15, i64::from(l.extra_rare));
    a.ldr(15, 15, i64::from(l.rare_far_ptr));
    a.add_shifted(15, 15, 12, Shift::Lsl, 3);
    a.sub_imm(15, 15, 8 * FAR_FROM);
    a.bind(have);
    a.ldr(0, 15, 0);
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(miss);
}

/// The body's `dst = recv.hasOwnProperty(key)` for the memo's object and
/// key, at the method site `ms`: `true` when the site's chain cache finds
/// the built-in on the object (a miss refills it: `jit_helper_site_fill`),
/// on to `done`; else falls through, nothing done. `chain` is the body's
/// chain-cache walk (`x14` the receiver's slot: the method in `x9` and to
/// `hit`, else to `other` or `lookup`).
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_has_own(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    (dst, recv, key): (Reg, Reg, Reg),
    (m, ms): (Memo, u64),
    done: Label,
    walk: &dyn Fn(&mut A64Assembler, Label),
    chain: &super::a64_direct::ChainWays<'_>,
) {
    let general = a.new_label();
    let fill = a.new_label();
    let hit = a.new_label();
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, general);
    memo_hit(a, m, (recv, key), general);
    a.ldr(14, FP, m.cell);
    chain(a, ms, (hit, general, fill));
    a.bind(hit);
    walk(a, general);
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(l.native_disc));
    a.b_cond(Cond::Ne, general);
    a.ldrh(10, 14, i64::from(l.off_native_id));
    a.cmp_imm(10, i64::from(crate::nbexec::N_OBJ_PROTO_HASOWN));
    a.b_cond(Cond::Ne, general);
    a.mov_imm(0, NanBox::boolean(true).to_bits());
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(fill);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(recv));
    a.mov_wide(2, ms);
    a.mov_imm(3, 0);
    a.call_abs(h.site_fill);
    a.bind(general);
}

/// To `miss` unless the call site `cs`'s `FnCallMemo` proves that the
/// method call `f.call(…)` on the value in register `f` reaches
/// `%Function.prototype.call%`: that very `f`, at the memo's prototype
/// epoch, the holder's `call` slot still the intrinsic (the x86-64 tier's
/// `call_seq::emit_fncall_check`). Leaves `x9` = `f`'s value; clobbers
/// `x10..x12`.
pub(super) fn emit_fncall_check(a: &mut A64Assembler, f: Reg, cs: u64, miss: Label) {
    use super::call_seq::{CallSite, FnCallMemo};
    let fc = core::mem::offset_of!(CallSite, fncall);
    let at = |f: usize| i64::try_from(fc + f).unwrap_or(i64::MAX);
    a.ldr(9, REGS, slot(f));
    a.mov_wide(12, cs);
    a.ldr(10, 12, at(core::mem::offset_of!(FnCallMemo, recv)));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, miss);
    a.mov_imm(10, crate::object::proto_epoch_addr() as u64);
    a.ldr(10, 10, 0);
    a.ldr(11, 12, at(core::mem::offset_of!(FnCallMemo, stamp)));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    a.ldr(10, 12, at(core::mem::offset_of!(FnCallMemo, slot)));
    a.ldr(10, 10, 0);
    a.ldr(11, 12, at(core::mem::offset_of!(FnCallMemo, method)));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
}

/// The body's `dst = f.call(this, key)` for the memo's object (`this`)
/// and key, at the call site `cs` (as x86-64's): `true` when the site's
/// `FnCallMemo` proves that `f`'s `call` reaches `%Function.prototype.call%`
/// (that very `f`, at the memo's prototype epoch, the holder's `call` slot
/// still the intrinsic) and `f` is the built-in `hasOwnProperty`: the
/// call is then `this.hasOwnProperty(key)`, which the liveness check
/// answered. On to `done`; else falls through, nothing done. (The site's
/// memo is filled by `jit_helper_call_method`, which the site passes the
/// call site.)
pub(super) fn emit_has_own_call(
    a: &mut A64Assembler,
    l: &Layout,
    (dst, f, this, key): (Reg, Reg, Reg, Reg),
    (m, cs): (Memo, u64),
    done: Label,
    walk: &dyn Fn(&mut A64Assembler, Label),
) {
    let other = a.new_label();
    memo_hit(a, m, (this, key), other);
    emit_fncall_check(a, f, cs, other);
    walk(a, other);
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(l.native_disc));
    a.b_cond(Cond::Ne, other);
    a.ldrh(10, 14, i64::from(l.off_native_id));
    a.cmp_imm(10, i64::from(crate::nbexec::N_OBJ_PROTO_HASOWN));
    a.b_cond(Cond::Ne, other);
    a.mov_imm(0, NanBox::boolean(true).to_bits());
    a.str(0, REGS, slot(dst));
    a.b(done);
    a.bind(other);
}
