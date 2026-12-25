//! The aarch64 baseline body's direct calls of small static built-ins, as
//! the x86-64 tier's (`super::direct_call`, whose kinds, memos, proofs and
//! helpers these are): `Array.isArray(x)`, `Number.isInteger(x)` /
//! `isSafeInteger` / `isFinite` / `isNaN`, `Object.hasOwn(o, k)`,
//! `String.fromCharCode(c)`, `Object.getPrototypeOf(o)`, `Object.is(a, b)`
//! and `o.hasOwnProperty(k)`.
//!
//! At a `CallMethod` site ([`emit_site`]) the method is proved the
//! built-in by the site's `NativeOwn` memo of a built-in function
//! receiver's own data property (that very receiver, at the memo's
//! prototype epoch, in one realm, its slot holding the value the memo's
//! proof found to be the built-in, `MethodSite::fill_direct`); a prototype
//! method (`o.hasOwnProperty(k)`) is found by the site's chain cache on an
//! ordinary receiver and checked to be the built-in cell. At a
//! `CallWithMethod` site ([`emit_got`]) the callee already read is the
//! value the call site's helper last served, recorded in its identity memo
//! with `direct_call::got_value` of the kind. A miss is refilled (up to
//! `DIRECT_TRIES` times) by `jit_helper_direct_fill`, which runs no code.
//!
//! The built-in is then computed in place when that is a test of the
//! argument's bits (the `Number` predicates, `Object.is` of anything but
//! two distinct heap values, `Array.isArray` of an array, an ordinary
//! object or a primitive), a link read (`Object.getPrototypeOf` of an
//! ordinary object) or the site's memo of its last answer (`hasOwn` for an
//! object of that shape without accessors and that very key,
//! `MethodSite::note_own_key`), else by `jit_helper_direct_call` /
//! `jit_helper_direct_has_own`, which decline (the throw sentinel, nothing
//! done) any input that could run code, throw or allocate. Every miss and
//! every decline is the site's general call, nothing done yet.

use super::Label;
use super::a64::{A64Assembler, Cond};
use super::a64_generic::{CTX, Helpers, Layout, QNAN_R, REGS, slot};
use super::direct_call as d;
use crate::nanbox::NanBox;
use crate::nbvm::Reg;

/// A call op's registers and the built-in it names.
pub(super) struct Call<'a> {
    /// The built-in its guard proves (`direct_call::kind_of`).
    pub guard: u8,
    /// The computation (`direct_call::body_kind` of `guard`), over `args`.
    pub kind: u8,
    pub dst: Reg,
    pub recv: Reg,
    /// The computation's arguments (a prototype method's: the receiver
    /// first).
    pub args: &'a [Reg],
}

/// The body's chain-cache walk (with `x14` the receiver's slot, the method
/// through the method site's chain cache in `x9` and to `hit`, else to
/// `other` or `lookup`).
pub(super) type ChainWays<'a> = dyn Fn(&mut A64Assembler, u64, (Label, Label, Label)) + 'a;

/// The body's code emitters this needs: `walk` (`x14` = the arena slot of
/// the handle in `x9`, else to its label) and `chain` (with `x14` the
/// receiver's slot, the method through the site's chain cache in `x9` and
/// to `hit`, else to `other` or `lookup`).
pub(super) struct Body<'a> {
    pub walk: &'a dyn Fn(&mut A64Assembler, Label),
    pub chain: &'a ChainWays<'a>,
}

/// The direct form of a `CallMethod` of `c` at the method site `ms`: the
/// result stored to `dst` and on to `done`, or a fall through past the
/// emitted code with nothing done.
pub(super) fn emit_site(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    c: &Call<'_>,
    ms: u64,
    done: Label,
    b: &Body<'_>,
) {
    let general = a.new_label();
    let fill = a.new_label();
    let (direct_off, tries_off) = super::MethodSite::direct_offsets();
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, general);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.in_created));
    a.cbnz(10, general);
    if c.guard == d::K_PROTO_HAS_OWN {
        // The site's chain cache finds the method on the receiver (an
        // ordinary shaped object), and it is the built-in cell.
        let hit = a.new_label();
        a.ldr(9, REGS, slot(c.recv));
        (b.walk)(a, general);
        (b.chain)(a, ms, (hit, general, fill));
        a.bind(hit);
        (b.walk)(a, general);
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.native_disc));
        a.b_cond(Cond::Ne, general);
        a.ldrh(10, 14, i64::from(l.off_native_id));
        a.cmp_imm(10, i64::from(crate::nbexec::N_OBJ_PROTO_HASOWN));
        a.b_cond(Cond::Ne, general);
    } else {
        // The recorded receiver at the memo's epoch, its slot holding the
        // proved built-in.
        native_own_hit(a, c.recv, ms, fill);
        a.ldr(11, 12, i64::from(direct_off));
        a.cmp(0, 11);
        a.b_cond(Cond::Ne, fill);
    }
    body(a, (l, h), c, Some(ms), (general, done), b.walk);
    // A miss: the memo (a prototype method's: the chain cache) refilled
    // and proved, up to `DIRECT_TRIES` times, and this call the general
    // path's.
    a.bind(fill);
    a.mov_wide(12, ms);
    a.ldr_w(10, 12, i64::from(tries_off));
    a.cmp_imm(10, i64::from(super::props::DIRECT_TRIES));
    a.b_cond(Cond::Hs, general);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(c.recv));
    a.mov_wide(2, ms);
    a.mov_imm(3, u64::from(c.guard));
    a.call_abs(h.direct_fill);
    a.bind(general);
}

/// The read of the method site `ms`'s `NativeOwn` memo on the receiver
/// in register `recv` (a built-in function's own data property,
/// `Array.isArray`): on a hit (that very receiver, the prototype epoch
/// still the memo's stamp; the caller checked the run is in one realm)
/// the property's value in `x0`, else to `miss`. Leaves `x12` = `ms`;
/// clobbers `x9..x11`.
pub(super) fn native_own_hit(a: &mut A64Assembler, recv: Reg, ms: u64, miss: Label) {
    let [m_recv, m_stamp, m_value] = super::MethodSite::native_own_offsets();
    a.ldr(9, REGS, slot(recv));
    a.mov_wide(12, ms);
    a.ldr(10, 12, i64::from(m_recv));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, miss);
    a.mov_imm(10, crate::object::proto_epoch_addr() as u64);
    a.ldr(10, 10, 0);
    a.ldr(11, 12, i64::from(m_stamp));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, miss);
    a.ldr(10, 12, i64::from(m_value));
    a.ldr(0, 10, 0);
}

/// [`emit_site`] for a `CallWithMethod`, whose callee (in `callee`) was
/// read before the arguments: proved the built-in by the call site
/// `site`'s identity memo (the key the callee's bits, the stamp
/// `u64::MAX`, the value `direct_call::got_value` of this kind). The
/// receiver plays no part but as a prototype method's first argument.
pub(super) fn emit_got(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    c: &Call<'_>,
    (callee, site): (Reg, u64),
    done: Label,
    walk: &dyn Fn(&mut A64Assembler, Label),
) {
    use super::call_seq::{IDENT_KEY, IDENT_STAMP, IDENT_VALUE};
    let general = a.new_label();
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, general);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldrb(10, 11, i64::from(l.in_created));
    a.cbnz(10, general);
    a.ldr(9, REGS, slot(callee));
    a.mov_wide(12, site);
    a.ldr(10, 12, i64::from(IDENT_KEY));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, general);
    a.ldr(10, 12, i64::from(IDENT_STAMP));
    a.cmp_imm(10, -1); // (`cmn x10, #1`: u64::MAX)
    a.b_cond(Cond::Ne, general);
    a.ldr(10, 12, i64::from(IDENT_VALUE));
    a.mov_imm(11, d::got_value(c.guard));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, general);
    body(a, (l, h), c, None, (general, done), walk);
    a.bind(general);
}

/// Stores the boolean `v` to `dst` and goes to `done`.
fn answer(a: &mut A64Assembler, dst: Reg, v: bool, done: Label) {
    a.mov_imm(0, NanBox::boolean(v).to_bits());
    a.str(0, REGS, slot(dst));
    a.b(done);
}

/// To `miss` unless the slot in `x14` holds a shaped ordinary object
/// without the exotic flag and without accessors of its own. Clobbers
/// `x10`.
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

/// The built-in's computation once a guard proved the method: the result
/// stored and on to `done`, or to `general` with nothing done. `ms` is a
/// `CallMethod`'s method site (whose own-key memo `hasOwn` reads and its
/// helper notes).
fn body(
    a: &mut A64Assembler,
    (l, h): (&Layout, &Helpers),
    c: &Call<'_>,
    ms: Option<u64>,
    (general, done): (Label, Label),
    walk: &dyn Fn(&mut A64Assembler, Label),
) {
    let x = c.args.first().copied();
    if matches!(
        c.kind,
        d::K_IS_INTEGER | d::K_IS_SAFE_INTEGER | d::K_IS_FINITE | d::K_IS_NAN
    ) {
        let yes = a.new_label();
        let no = a.new_label();
        match x {
            Some(x) => num_pred(a, c.kind, x, (yes, no)),
            None => a.b(no),
        }
        a.bind(yes);
        answer(a, c.dst, true, done);
        a.bind(no);
        answer(a, c.dst, false, done);
        return;
    }
    let helper = a.new_label();
    match (c.kind, c.args) {
        (d::K_OBJECT_IS, &[x, y, ..]) => {
            // SameValue: the same bits are the same value; two Numbers
            // otherwise only when both are NaN; a heap value (a String or
            // BigInt compares by content) is the helper's; any other pair
            // differs.
            let yes = a.new_label();
            let no = a.new_label();
            a.ldr(0, REGS, slot(x));
            a.ldr(1, REGS, slot(y));
            a.cmp(0, 1);
            a.b_cond(Cond::Eq, yes);
            a.mov_imm(10, NanBox::handle(0).to_bits());
            a.cmp(0, 10);
            a.b_cond(Cond::Hs, helper);
            a.cmp(1, 10);
            a.b_cond(Cond::Hs, helper);
            for r in [0, 1] {
                a.and(10, r, QNAN_R);
                a.cmp(10, QNAN_R);
                a.b_cond(Cond::Eq, no);
            }
            a.fmov_from_x(0, 0);
            a.fcmp(0, 0);
            a.b_cond(Cond::Vc, no);
            a.fmov_from_x(1, 1);
            a.fcmp(1, 1);
            a.b_cond(Cond::Vs, yes);
            a.bind(no);
            answer(a, c.dst, false, done);
            a.bind(yes);
            answer(a, c.dst, true, done);
        }
        (d::K_HAS_OWN, &[o, k, ..]) if ms.is_some() => {
            // The site's last answer for an object of this shape without
            // accessors and this very key (`MethodSite::note_own_key`).
            let (m_shape, m_key, m_result) = super::MethodSite::own_key_offsets();
            let no_acc = a.new_label();
            a.ldr(9, REGS, slot(o));
            walk(a, helper);
            plain_object(a, l, helper);
            a.ldr(10, 14, i64::from(l.off_extra));
            a.cbz(10, no_acc);
            a.ldr(10, 10, i64::from(l.extra_rare));
            a.cbz(10, no_acc);
            a.ldr(10, 10, i64::from(l.rare_acc_len));
            a.cbnz(10, helper);
            a.bind(no_acc);
            a.mov_wide(12, ms.unwrap_or(0));
            a.ldr(10, 14, i64::from(l.off_shape));
            a.ldr(11, 12, i64::from(m_shape));
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, helper);
            a.ldr(10, REGS, slot(k));
            a.ldr(11, 12, i64::from(m_key));
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, helper);
            a.ldr(0, 12, i64::from(m_result));
            a.str(0, REGS, slot(c.dst));
            a.b(done);
        }
        (d::K_GET_PROTO, &[x, ..]) => {
            // An ordinary shaped object's `[[Prototype]]` link (what the
            // helper reads for one, `Realm::object_proto`).
            const _: () = assert!(crate::object::NO_PROTO == u64::MAX);
            let null = a.new_label();
            a.ldr(9, REGS, slot(x));
            walk(a, helper);
            plain_object(a, l, helper);
            a.ldr(0, 14, i64::from(l.off_proto));
            a.cmp_imm(0, -1);
            a.b_cond(Cond::Eq, null);
            a.mov_imm(10, NanBox::handle(0).to_bits());
            a.orr(0, 0, 10);
            a.str(0, REGS, slot(c.dst));
            a.b(done);
            a.bind(null);
            a.mov_imm(0, NanBox::null().to_bits());
            a.str(0, REGS, slot(c.dst));
            a.b(done);
        }
        (d::K_IS_ARRAY, &[x, ..]) => {
            // An array is one; a primitive or an ordinary object is not;
            // any other cell (a proxy among them) is the helper's.
            let no = a.new_label();
            let yes = a.new_label();
            a.ldr(9, REGS, slot(x));
            a.mov_imm(10, NanBox::handle(0).to_bits());
            a.cmp(9, 10);
            a.b_cond(Cond::Lo, no);
            walk(a, helper);
            a.ldrb(10, 14, i64::from(l.off_cell_tag));
            a.cmp_imm(10, i64::from(l.cell_array_disc));
            a.b_cond(Cond::Eq, yes);
            a.cmp_imm(10, i64::from(l.cell_object_disc));
            a.b_cond(Cond::Ne, helper);
            a.bind(no);
            answer(a, c.dst, false, done);
            a.bind(yes);
            answer(a, c.dst, true, done);
        }
        (d::K_FROM_CHAR_CODE, &[x, ..]) if l.str.is_some() => {
            // A Number whose truncation is a unit below 256 (ToUint16 of it
            // is that truncation; a NaN truncates to 0, whose unit it is)
            // whose interned string exists: the realm's `unit_bits` entry,
            // its handle still naming a live string cell (its slot's
            // occupancy, generation and kind checked, as
            // `Realm::interned_unit_string` revalidates the entry: the
            // entry is no root). Anything else is the helper's.
            let str_disc = l.str.as_ref().map_or(0, |s| s.cell_str_disc);
            a.ldr(0, REGS, slot(x));
            a.and(10, 0, QNAN_R);
            a.cmp(10, QNAN_R);
            a.b_cond(Cond::Eq, helper);
            a.fmov_from_x(0, 0);
            a.fcvtzs(10, 0);
            a.cmp_imm(10, 255);
            a.b_cond(Cond::Hi, helper);
            a.ldr(11, CTX, i64::from(l.realm));
            let units = i64::try_from(crate::realm::Realm::jit_unit_bits_offset()).unwrap_or(-1);
            a.ldr(12, 11, units);
            a.ldr_idx(0, 12, 10);
            a.cbz(0, helper);
            a.ldr(12, 11, i64::from(l.heap_ptr));
            a.ldr(13, 11, i64::from(l.heap_len));
            a.mov_w(14, 0);
            a.cmp(14, 13);
            a.b_cond(Cond::Hs, helper);
            a.mov_imm(15, l.stride as u64);
            a.mul(14, 14, 15);
            a.add(14, 14, 12);
            a.ldrb(10, 14, i64::from(l.off_slot_occ));
            a.cmp_imm(10, i64::from(l.slot_occupied));
            a.b_cond(Cond::Ne, helper);
            a.ldrh(10, 14, i64::from(l.off_slot_gen));
            a.lsl_imm(11, 0, 16);
            a.lsr_imm(11, 11, 48);
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, helper);
            a.ldrb(10, 14, i64::from(l.off_cell_tag));
            a.cmp_imm(10, i64::from(str_disc));
            a.b_cond(Cond::Ne, helper);
            a.str(0, REGS, slot(c.dst));
            a.b(done);
        }
        _ => {}
    }
    a.bind(helper);
    // (`hasOwn` at a method site: its own helper, which notes the answer
    // there.)
    let undef = NanBox::undefined().to_bits();
    let arg = |a: &mut A64Assembler, to: u8, i: usize| match c.args.get(i) {
        Some(&m) => a.ldr(to, REGS, slot(m)),
        None => a.mov_imm(to, undef),
    };
    a.mov(0, CTX);
    match ms {
        Some(ms) if c.kind == d::K_HAS_OWN => {
            arg(a, 1, 0);
            arg(a, 2, 1);
            a.mov_wide(3, ms);
            a.call_abs(h.direct_has_own);
        }
        _ => {
            a.mov_imm(1, u64::from(c.kind));
            arg(a, 2, 0);
            arg(a, 3, 1);
            a.call_abs(h.direct_call);
        }
    }
    a.mov_imm(9, NanBox::jit_throw_bits());
    a.cmp(0, 9);
    a.b_cond(Cond::Eq, general);
    a.str(0, REGS, slot(c.dst));
    a.b(done);
}

/// The `Number` predicate `kind` of the value in register `x`, to `yes`
/// or `no` (anything but a Number is `false`; nothing is converted).
/// Clobbers `x0`, `x10`, `x11`, `d0`, `d1`.
fn num_pred(a: &mut A64Assembler, kind: u8, x: Reg, (yes, no): (Label, Label)) {
    a.ldr(0, REGS, slot(x));
    a.and(10, 0, QNAN_R);
    a.cmp(10, QNAN_R);
    a.b_cond(Cond::Eq, no); // not a Number
    if kind == d::K_IS_NAN {
        a.fmov_from_x(0, 0);
        a.fcmp(0, 0);
        a.b_cond(Cond::Vs, yes);
        a.b(no);
        return;
    }
    // Finite: the bits shifted past the sign are below the infinities'.
    a.lsl_imm(10, 0, 1);
    a.mov_imm(11, 0x7ff0_0000_0000_0000_u64 << 1);
    a.cmp(10, 11);
    a.b_cond(Cond::Hs, no);
    if kind == d::K_IS_FINITE {
        a.b(yes);
        return;
    }
    // `x10` = |x|'s bits.
    a.lsr_imm(10, 10, 1);
    if kind == d::K_IS_SAFE_INTEGER {
        a.mov_imm(11, 9_007_199_254_740_991.0_f64.to_bits());
        a.cmp(10, 11);
        a.b_cond(Cond::Hi, no);
    }
    // At least 2^52: no fraction bits. Below, an integer is its own
    // truncation.
    a.mov_imm(11, 4_503_599_627_370_496.0_f64.to_bits());
    a.cmp(10, 11);
    a.b_cond(Cond::Hs, yes);
    a.fmov_from_x(0, 0);
    a.frintz(1, 0);
    a.fcmp(0, 1);
    a.b_cond(Cond::Eq, yes);
    a.b(no);
}
