//! The aarch64 baseline body's inline `DataView` accessors, as the x86-64
//! tier's (`super::dataview`, whose module docs give the terms): a
//! `view.getUint32(off, le)` / `view.setFloat64(off, v, le)` on the view
//! its site's memo (`dataview::DvMemo`, filled by `jit_helper_str_proof`)
//! names, at the memo's prototype epoch and with the memo's built-in still
//! the method (or, at a `CallWithMethod` site, the very method read), over
//! an `Owned` byte store: an offset that is a Number and already an
//! integer index, a `littleEndian` that is absent or a Boolean, a set's
//! value a Number (an integer type's truncation within `i64`), and an
//! access inside the view whose extent lies inside the store's current
//! bytes. Then the bytes are read or written in place, with no call;
//! anything else is the general call's, which raises the spec's errors in
//! the spec's order. A memo for another view (or epoch) is refilled by the
//! helper and the access retried.

use super::Label;
use super::a64::{A64Assembler, Cond};
use super::a64_generic::{CTX, Helpers, Layout, QNAN_R, REGS, slot};
use super::typed::TypedLayout;
use crate::nanbox::NanBox;
use crate::nbexec::DvAccess;
use crate::nbvm::Reg;

/// The registers of one accessor call: the method already read (a
/// `CallWithMethod`), the receiver, the offset, the value (a `set*`),
/// `littleEndian` (absent: `false`) and the destination.
#[derive(Clone, Copy)]
pub(super) struct DvRegs {
    pub callee: Option<Reg>,
    pub recv: Reg,
    pub off: Reg,
    pub val: Option<Reg>,
    pub le: Option<Reg>,
    pub dst: Reg,
}

impl DvRegs {
    /// The operands of a call of the accessor `acc` with `args`, when it
    /// is one the inline path serves (`get*`: an offset and an optional
    /// `littleEndian`; `set*`: an offset, a value and an optional
    /// `littleEndian`).
    pub(super) fn of(
        acc: DvAccess,
        (callee, recv, args, dst): (Option<Reg>, Reg, &[Reg], Reg),
    ) -> Option<Self> {
        let n = usize::from(acc.set);
        if !(1 + n..=2 + n).contains(&args.len()) || acc.big {
            return None;
        }
        Some(Self {
            callee,
            recv,
            off: args[0],
            val: acc.set.then(|| args[1]),
            le: args.get(n + 1).copied(),
            dst,
        })
    }
}

/// To `miss` unless `x9` holds a Number's bits. Clobbers `x10`.
fn number(a: &mut A64Assembler, miss: Label) {
    a.and(10, 9, QNAN_R);
    a.cmp(10, QNAN_R);
    a.b_cond(Cond::Eq, miss);
}

/// The accessor `acc` on the registers `o` at the method site `ms` (see the
/// module docs): the result stored to `o.dst` and on to `done`; anything
/// not served falls through, with nothing done. Clobbers `x0..x15`, `d0`,
/// `d1`.
pub(super) fn emit(
    a: &mut A64Assembler,
    (l, t, h): (&Layout, &TypedLayout, &Helpers),
    acc: DvAccess,
    o: DvRegs,
    ms: u64,
    done: Label,
) {
    let [recv, stamp, ptr, method, bytes, base, end, hits] = super::props::MethodSite::dv_offsets();
    let size = i64::from(acc.size);
    let general = a.new_label();
    let fill = a.new_label();
    let retry = a.new_label();
    // The run guards (as x86-64's): hosted, and no realm being built for a
    // `CallWithMethod` (its method is the realm's own); a `CallMethod`'s
    // memo is of the main realm's lookup, so none other runs.
    a.ldrb(10, CTX, i64::from(l.hosted));
    a.cbz(10, general);
    a.ldr(11, CTX, i64::from(l.realm));
    if o.callee.is_some() {
        a.ldrb(10, 11, i64::from(l.tagless));
    } else {
        a.ldrb(10, 11, i64::from(l.multi_realm));
    }
    a.cbnz(10, general);
    a.bind(retry);
    // The memo is this receiver's, at the current epoch ...
    a.mov_imm(12, ms);
    a.ldr(9, REGS, slot(o.recv));
    a.ldr(10, 12, i64::from(recv));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, fill);
    a.mov_imm(10, crate::object::proto_epoch_addr() as u64);
    a.ldr(10, 10, 0);
    a.ldr(11, 12, i64::from(stamp));
    a.cmp(10, 11);
    a.b_cond(Cond::Ne, fill);
    // ... and the method's slot still holds the built-in (or the method
    // read is that built-in).
    match o.callee {
        Some(c) => a.ldr(9, REGS, slot(c)),
        None => {
            a.ldr(9, 12, i64::from(ptr));
            a.ldr(9, 9, 0);
        }
    }
    a.ldr(10, 12, i64::from(method));
    a.cmp(9, 10);
    a.b_cond(Cond::Ne, general);
    // x14 = the byte store's slot (live: the view, in a register, holds
    // its buffer, which holds it), an `Owned` one.
    a.ldr(0, 12, i64::from(bytes));
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(13, 11, i64::from(l.heap_len));
    a.mov_w(14, 0);
    a.cmp(14, 13);
    a.b_cond(Cond::Hs, general);
    a.ldr(13, 11, i64::from(l.heap_ptr));
    a.mov_imm(15, l.stride as u64);
    a.mul(14, 14, 15);
    a.add(14, 14, 13);
    a.ldrb(10, 14, i64::from(l.off_cell_tag));
    a.cmp_imm(10, i64::from(t.bytes_disc));
    a.b_cond(Cond::Ne, general);
    a.ldrb(10, 14, i64::from(t.off_store_tag));
    a.cmp_imm(10, i64::from(t.owned_tag));
    a.b_cond(Cond::Ne, general);
    // `littleEndian`: x1 = 1 for `true`, 0 for `false` or absent.
    a.mov_imm(1, 0);
    if let Some(le) = o.le {
        let set = a.new_label();
        let decided = a.new_label();
        a.ldr(9, REGS, slot(le));
        a.mov_imm(10, NanBox::boolean(true).to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, set);
        a.mov_imm(10, NanBox::boolean(false).to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, decided);
        a.mov_imm(10, NanBox::undefined().to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, decided);
        a.b(general);
        a.bind(set);
        a.mov_imm(1, 1);
        a.bind(decided);
    }
    // A set's value, as the bits to store: x2.
    if let Some(v) = o.val {
        a.ldr(9, REGS, slot(v));
        number(a, general);
        if acc.float && acc.size == 8 {
            a.mov(2, 9);
        } else if acc.float {
            a.fmov_from_x(0, 9);
            a.fcvt_s_d(0, 0);
            a.fmov_w_from_s(2, 0);
        } else {
            // The truncation's low bits (ToInt8 .. ToUint32): `fcvtzs`
            // makes a NaN 0 (their answer too) and saturates anything past
            // `i64`'s range to its ends, which the general call takes.
            a.fmov_from_x(0, 9);
            a.fcvtzs(2, 0);
            a.mov_imm(10, i64::MAX as u64);
            a.cmp(2, 10);
            a.b_cond(Cond::Eq, general);
            a.mov_imm(10, i64::MIN as u64);
            a.cmp(2, 10);
            a.b_cond(Cond::Eq, general);
        }
    }
    // The offset: a Number that is an integer in [0, 2^63) (an index past
    // the extent is a miss below), in x3. (`-0` is index 0.)
    a.ldr(9, REGS, slot(o.off));
    number(a, general);
    a.fmov_from_x(0, 9);
    a.fcvtzs(3, 0);
    a.tbnz(3, 63, general);
    a.scvtf(1, 3);
    a.fcmp(0, 1);
    a.b_cond(Cond::Ne, general);
    // The limit (x5): the extent's end, which must lie in the store's
    // current bytes (a length-tracking view's is the store's end).
    let fits = a.new_label();
    a.ldr(4, 14, i64::from(t.off_data_len));
    a.ldr(5, 12, i64::from(end));
    a.cmp(5, 4);
    a.b_cond(Cond::Ls, fits);
    a.cmp_imm(5, -1);
    a.b_cond(Cond::Ne, general); // out of bounds: the general call's TypeError
    a.mov(5, 4);
    a.bind(fits);
    // x6 = the access's end in the store (offsets are below 2^53 and the
    // index below 2^63: no wrap), within the limit; x7 = its address.
    a.ldr(6, 12, i64::from(base));
    a.add(6, 6, 3);
    a.add_imm(6, 6, size);
    a.cmp(6, 5);
    a.b_cond(Cond::Hi, general);
    a.ldr(7, 14, i64::from(t.off_data_ptr));
    a.add(7, 7, 6);
    a.ldr(10, 12, i64::from(hits));
    a.add_imm(10, 10, 1);
    a.str(10, 12, i64::from(hits));
    let le = a.new_label();
    if o.val.is_some() {
        // The bytes, swapped unless little-endian.
        if acc.size > 1 {
            a.cbnz(1, le);
            match acc.size {
                2 => a.rev16_w(2, 2),
                4 => a.rev_w(2, 2),
                _ => a.rev(2, 2),
            }
        }
        a.bind(le);
        match acc.size {
            1 => a.strb(2, 7, -size),
            2 => a.strh(2, 7, -size),
            4 => a.str_w(2, 7, -size),
            _ => a.str(2, 7, -size),
        }
        a.mov_imm(0, NanBox::undefined().to_bits());
    } else {
        // x0 = the raw bits (zero-extended), swapped unless little-endian.
        match acc.size {
            1 => a.ldrb(0, 7, -size),
            2 => a.ldrh(0, 7, -size),
            4 => a.ldr_w(0, 7, -size),
            _ => a.ldr(0, 7, -size),
        }
        if acc.size > 1 {
            a.cbnz(1, le);
            match acc.size {
                2 => a.rev16_w(0, 0),
                4 => a.rev_w(0, 0),
                _ => a.rev(0, 0),
            }
        }
        a.bind(le);
        if acc.float {
            if acc.size == 4 {
                a.fmov_s_from_w(0, 0);
                a.fcvt_d_s(0, 0);
            } else {
                a.fmov_from_x(0, 0);
            }
            // A NaN is the canonical one.
            let num = a.new_label();
            let got = a.new_label();
            a.fcmp(0, 0);
            a.b_cond(Cond::Vc, num);
            a.mov_imm(0, NanBox::number(f64::NAN).to_bits());
            a.b(got);
            a.bind(num);
            a.fmov_to_x(0, 0);
            a.bind(got);
        } else {
            if acc.signed {
                match acc.size {
                    1 => a.sxtb(0, 0),
                    2 => a.sxth(0, 0),
                    _ => a.sxtw(0, 0),
                }
            }
            a.scvtf(0, 0);
            a.fmov_to_x(0, 0);
        }
    }
    a.str(0, REGS, slot(o.dst));
    a.b(done);
    // Another view or epoch: the memo refilled for this one, then the
    // access tried again (`1`), else the general call.
    a.bind(fill);
    a.mov(0, CTX);
    a.ldr(1, REGS, slot(o.recv));
    a.mov_imm(2, ms);
    a.mov_imm(3, 0);
    a.call_abs(h.str_proof);
    a.cbnz(0, retry);
    a.bind(general);
}
