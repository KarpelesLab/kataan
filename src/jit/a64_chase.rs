//! **Pointer-chasing loops** in the aarch64 baseline body: x86-64's
//! accelerator (`super::chase`, whose [`plan`](super::chase::plan) finds
//! the loops and is shared) for `while (q.link) q = q.link;`.
//!
//! Each iteration of the plain code reads the field (`t = q.link`, the
//! receiver walked or taken from its receiver-cache way), tests the value
//! (`ToBoolean`, which walks it again), reads the field once more and moves
//! it into `q`: about 75 instructions. The accelerator in front of the
//! loop's first op (`q` an object of the layout, from its way or walked)
//! steps `q` along the chain while the next object is a
//! plain object of the layout the site compiled in (`a64_generic::Baked`,
//! a layout without the `[[IsHTMLDDA]]` brand: so it is truthy and the
//! field read on it is the same read), keeping the object and its heap slot
//! in registers: about 20 instructions a hop. Then it falls into the
//! ordinary loop, which does the rest (the last hop, the exit, any other
//! value or layout), or, when the next value is `undefined`, `null` or
//! `false`, takes the loop's exit itself, having stored that value in the
//! condition's register as the ordinary read would.
//!
//! Running the accelerator is running iterations of the loop. What those
//! iterations change is `q`, the receiver cache's way of `q` (both stored
//! on the way out) and two temporaries: the condition's, which the ordinary
//! loop writes first thing, and the moved value's, which `chase::plan`
//! requires no later op to read before writing. Nothing else can observe
//! them: the hops run no Rust code and no getter (the layout has a data
//! property there) and allocate nothing, so the arena they walk stays put.
//! They do not count down the back-edge polls; at most
//! [`MAX_HOPS`](super::chase::MAX_HOPS) of them run between two ordinary
//! iterations, which do, so an interrupt still reaches a walk around a
//! cycle, a bounded factor later.

// Only an aarch64 build runs this (the emitter is built everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, FP, Shift};
use super::a64_generic::{CTX, Layout, REGS, slot};
use crate::nanbox::NanBox;
use crate::nbvm::Reg;

/// Whether the aarch64 body accelerates pointer-chasing loops
/// (`KATAAN_JIT_A64CHASE=0` turns it off; read once per process).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64CHASE").is_none_or(|v| v != "0"))
}

/// The receiver-cache way of the loop's object register `q`: its key word
/// (`fp`-relative, the slot address the next word) and whether it proves
/// the layout (no compare on a hit).
#[derive(Clone, Copy)]
pub(super) struct Way {
    pub key: i64,
    pub proved: bool,
}

/// Emits the accelerator of the loop whose first op is `t = q.<field>`,
/// the field a data property in inline slot `field` of layout `shape` (see
/// the module docs): entered with nothing live, it leaves for `normal` (the
/// loop's first op, ordinary code) or, with the field's value falsy
/// (`undefined`, `null`, `false`), for `exit` (the loop's exit), with `q`,
/// its way (if it has one) and (at `exit`) `t` written. It starts from `q`
/// itself (its way's hit, else its walk), when it is an object of the
/// layout. Clobbers `x0..x3`, `x6`, `x7`, `x9..x15`.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit(
    a: &mut A64Assembler,
    l: &Layout,
    (q, t): (Reg, Reg),
    (shape, field): (u64, u32),
    way: Option<Way>,
    (normal, exit): (Label, Label),
) {
    let disp = i64::from(l.off_inline) + 8 * i64::from(field);
    let hop = a.new_label();
    let value = a.new_label();
    let leave = a.new_label();
    let falsy = a.new_label();
    let start = a.new_label();
    let entry = a.new_label();
    // x15 = the layout, x12 / x13 = the arena and its length, x1 = the
    // first handle's bits.
    a.mov_wide(15, shape);
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(12, 11, i64::from(l.heap_ptr));
    a.ldr(13, 11, i64::from(l.heap_len));
    a.mov_imm(1, NanBox::handle(0).to_bits());
    // The current object (x9) and its heap slot (x14): from `q`'s way, else
    // walked as each hop walks the next.
    a.ldr(9, REGS, slot(q));
    if let Some(w) = way {
        a.ldr(10, FP, w.key);
        a.mvn(11, 9);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, entry);
        a.ldr(14, FP, w.key + 8);
        if w.proved {
            a.b(start);
        } else {
            a.ldr(3, 14, i64::from(l.off_shape));
            a.cmp(3, 15);
            a.b_cond(Cond::Eq, start);
            a.b(normal);
        }
    }
    a.bind(entry);
    a.mov(0, 9);
    walk_next(a, l, normal);
    a.mov(14, 2);
    // x7 = `undefined`'s bits, x6 = the hops left.
    a.bind(start);
    a.mov_imm(7, NanBox::undefined().to_bits());
    a.mov_imm(6, super::chase::MAX_HOPS);
    a.bind(hop);
    // The next value (x0): a handle (else to `value`), walked into x2, an
    // object of the layout (else the ordinary code from the current one).
    a.ldr(0, 14, disp);
    a.cmp(0, 1);
    a.b_cond(Cond::Lo, value);
    walk_next(a, l, leave);
    // One hop: `q` = the next object.
    a.mov(9, 0);
    a.mov(14, 2);
    a.adds_imm(6, 6, -1);
    a.b_cond(Cond::Ne, hop);
    a.b(leave);
    // Not a handle: `undefined`, `null`, `false` (the three words from
    // `undefined`'s up) end the loop; anything else is the ordinary code's.
    const _: () = assert!(
        NanBox::null().to_bits() == NanBox::undefined().to_bits() + 1
            && NanBox::boolean(false).to_bits() == NanBox::undefined().to_bits() + 2
    );
    a.bind(value);
    a.sub(3, 0, 7);
    a.cmp_imm(3, 2);
    a.b_cond(Cond::Ls, falsy);
    a.bind(leave);
    a.str(9, REGS, slot(q));
    if let Some(w) = way {
        a.mvn(3, 9);
        a.str(3, FP, w.key);
        a.str(14, FP, w.key + 8);
    }
    a.b(normal);
    a.bind(falsy);
    a.str(0, REGS, slot(t));
    a.str(9, REGS, slot(q));
    if let Some(w) = way {
        a.mvn(3, 9);
        a.str(3, FP, w.key);
        a.str(14, FP, w.key + 8);
    }
    a.b(exit);
}

/// With `x0` a value (`x1` the first handle's bits, `x12` / `x13` the
/// arena and its length, `x15` the layout): `x2` = its heap slot when it is
/// a handle in bounds of an ordinary shaped object of no host-exotic flag
/// and of the layout, else to `fail`. Clobbers `x3`.
fn walk_next(a: &mut A64Assembler, l: &Layout, fail: Label) {
    a.cmp(0, 1);
    a.b_cond(Cond::Lo, fail);
    a.mov_w(2, 0);
    a.cmp(2, 13);
    a.b_cond(Cond::Hs, fail);
    if l.stride == 72 {
        a.add_shifted(2, 2, 2, Shift::Lsl, 3);
        a.add_shifted(2, 12, 2, Shift::Lsl, 3);
    } else {
        a.mov_imm(3, l.stride as u64);
        a.mul(2, 2, 3);
        a.add(2, 2, 12);
    }
    a.ldrb(3, 2, i64::from(l.off_cell_tag));
    a.cmp_imm(3, i64::from(l.cell_object_disc));
    a.b_cond(Cond::Ne, fail);
    if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
        a.ldrb(3, 2, i64::from(l.off_od_tag));
        a.cmp_imm(3, i64::from(l.obj_shaped_disc));
        a.b_cond(Cond::Ne, fail);
    }
    a.ldrb(3, 2, i64::from(l.off_jit_flags));
    a.tbnz(
        3,
        crate::object::JIT_FLAG_EXOTIC.trailing_zeros() as u8,
        fail,
    );
    a.ldr(3, 2, i64::from(l.off_shape));
    a.cmp(3, 15);
    a.b_cond(Cond::Ne, fail);
}
