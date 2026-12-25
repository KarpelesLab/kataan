//! The aarch64 baseline body's inline `Math.f(x)`, as the x86-64 tier's
//! (`MathInline`, `emit_got_math`): the same functions, by the same key
//! and argument count (`sqrt`, `abs`, `floor`, `ceil`, `trunc`, `round` and
//! `clz32` of one argument, `imul` of two, `max` / `min` of one to four),
//! computed in place when the method is that very built-in and every
//! argument is a Number (so no conversion, which could run code, is
//! needed). Which built-in the method is, the caller decides: at a
//! `CallMethod` site the site's [`MathMemo`](super::MethodSite::fill_math)
//! (the receiver, the prototype epoch, the slot still holding the proved
//! function), at a `CallWithMethod` site the call site's identity memo of
//! the built-in its helper last served (`call_seq::IdentMemo`). Anything
//! else, and an `imul` / `clz32` argument whose truncation leaves `i64`,
//! is the call's, with nothing done.
//!
//! Every NaN result is stored as the canonical NaN (aarch64's default NaN
//! is the positive one). `Math.round` is the floor, plus one when the
//! fraction it drops is at least a half (`x - floor(x)` is exact), a zero
//! result taking the argument's sign (`round(-0.3)` and `round(-0)` are
//! `-0`).

use super::Label;
use super::a64::{A64Assembler, Cond};
use super::a64_generic::{QNAN_R, REGS, slot};
use crate::nbvm::Reg;

/// The canonical Number NaN (`nanbox::CANONICAL_NAN`).
const CANONICAL_NAN: u64 = 0xfff8_0000_0000_0000;

/// One inline `Math` function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum MathF {
    Sqrt,
    Abs,
    Floor,
    Ceil,
    Trunc,
    Round,
    /// `max` (`true`) / `min` (`false`).
    MaxMin(bool),
    Imul,
    Clz32,
}

/// The built-in id and inline form of a call of `Math[key]` with `argc`
/// arguments, when it is one computed inline (x86-64's
/// `inline_math_key`, which needs no SSE4.1 here: `frintm` and the like
/// are base aarch64).
pub(super) fn of(key: &str, argc: usize) -> Option<(u16, MathF)> {
    use crate::nbexec::{
        N_MATH_ABS, N_MATH_CEIL, N_MATH_CLZ32, N_MATH_FLOOR, N_MATH_IMUL, N_MATH_MAX, N_MATH_MIN,
        N_MATH_ROUND, N_MATH_SQRT, N_MATH_TRUNC,
    };
    if !enabled() {
        return None;
    }
    Some(match (key, argc) {
        ("max", 1..=4) => (N_MATH_MAX, MathF::MaxMin(true)),
        ("min", 1..=4) => (N_MATH_MIN, MathF::MaxMin(false)),
        ("imul", 2) => (N_MATH_IMUL, MathF::Imul),
        ("sqrt", 1) => (N_MATH_SQRT, MathF::Sqrt),
        ("abs", 1) => (N_MATH_ABS, MathF::Abs),
        ("floor", 1) => (N_MATH_FLOOR, MathF::Floor),
        ("ceil", 1) => (N_MATH_CEIL, MathF::Ceil),
        ("trunc", 1) => (N_MATH_TRUNC, MathF::Trunc),
        ("round", 1) => (N_MATH_ROUND, MathF::Round),
        ("clz32", 1) => (N_MATH_CLZ32, MathF::Clz32),
        _ => return None,
    })
}

/// Whether the aarch64 baseline computes `Math.f(x)` inline
/// (`KATAAN_JIT_A64MATH=0` turns it off, read once per process).
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("KATAAN_JIT_A64MATH").map_or(true, |v| v != "0"))
}

/// Emits `f(args…)` for the built-in already proved: to `miss` (nothing
/// done) unless every argument is a Number, else the result stored to
/// `dst` and on to `done`. Clobbers `x9..x11`, `d0..d3`.
pub(super) fn emit(
    a: &mut A64Assembler,
    f: MathF,
    (args, dst): (&[Reg], Reg),
    (miss, done): (Label, Label),
) {
    let Some(&x) = args.first() else {
        a.b(miss);
        return;
    };
    let mut seen: alloc::vec::Vec<Reg> = alloc::vec::Vec::new();
    for &r in args {
        if seen.contains(&r) {
            continue;
        }
        seen.push(r);
        a.ldr(9, REGS, slot(r));
        a.and(11, 9, QNAN_R);
        a.cmp(11, QNAN_R);
        a.b_cond(Cond::Eq, miss);
    }
    let nan = a.new_label();
    // `d0` stored to `dst`, a NaN as the canonical one.
    let store_d0 = |a: &mut A64Assembler| {
        a.fcmp(0, 0);
        a.b_cond(Cond::Vs, nan);
        a.str_d(0, REGS, slot(dst));
        a.b(done);
    };
    match f {
        MathF::Sqrt | MathF::Floor | MathF::Ceil | MathF::Trunc => {
            a.ldr_d(0, REGS, slot(x));
            match f {
                MathF::Sqrt => a.fsqrt(0, 0),
                MathF::Floor => a.frintm(0, 0),
                MathF::Ceil => a.frintp(0, 0),
                _ => a.frintz(0, 0),
            }
            store_d0(a);
        }
        MathF::Abs => {
            // The sign bit cleared; a NaN (then above the infinity's bits)
            // stores the canonical one.
            a.ldr(9, REGS, slot(x));
            a.lsl_imm(9, 9, 1);
            a.lsr_imm(9, 9, 1);
            a.mov_imm(10, f64::INFINITY.to_bits());
            a.cmp(9, 10);
            a.b_cond(Cond::Hi, nan);
            a.str(9, REGS, slot(dst));
            a.b(done);
        }
        MathF::Round => {
            let up = a.new_label();
            let rounded = a.new_label();
            a.ldr_d(0, REGS, slot(x));
            a.frintm(1, 0);
            a.fsub(2, 0, 1);
            a.mov_imm(10, 0.5f64.to_bits());
            a.fmov_from_x(3, 10);
            // (Unordered, a NaN or an infinity's `inf - inf`, is not `Ge`.)
            a.fcmp(2, 3);
            a.b_cond(Cond::Ge, up);
            a.b(rounded);
            a.bind(up);
            a.mov_imm(10, 1.0f64.to_bits());
            a.fmov_from_x(3, 10);
            a.fadd(1, 1, 3);
            a.bind(rounded);
            // A zero takes the argument's sign.
            let nonzero = a.new_label();
            a.fmov_to_x(9, 1);
            a.lsl_imm(10, 9, 1);
            a.cbnz(10, nonzero);
            a.ldr(9, REGS, slot(x));
            a.lsr_imm(9, 9, 63);
            a.lsl_imm(9, 9, 63);
            a.str(9, REGS, slot(dst));
            a.b(done);
            a.bind(nonzero);
            a.fmov(0, 1);
            store_d0(a);
        }
        MathF::MaxMin(max) => {
            // `fmax` / `fmin`: NaN if either is NaN, `+0` above `-0`.
            a.ldr_d(0, REGS, slot(x));
            for &m in &args[1..] {
                a.ldr_d(1, REGS, slot(m));
                if max {
                    a.fmax(0, 0, 1);
                } else {
                    a.fmin(0, 0, 1);
                }
            }
            store_d0(a);
        }
        MathF::Imul | MathF::Clz32 => {
            // `ToInt32` of each (`ToUint32`'s low bits are the same) is the
            // low bits of its truncation, which `fcvtzs` gives exactly
            // inside `i64` (a NaN: `0`, as `ToInt32` makes it); a saturated
            // one (`i64::MAX`, `i64::MIN`) is the call's.
            let trunc = |a: &mut A64Assembler, d: u8, r: Reg| {
                a.ldr_d(0, REGS, slot(r));
                a.fcvtzs(d, 0);
                a.mov_imm(11, i64::MAX as u64);
                a.cmp(d, 11);
                a.b_cond(Cond::Eq, miss);
                a.mov_imm(11, i64::MIN as u64);
                a.cmp(d, 11);
                a.b_cond(Cond::Eq, miss);
            };
            trunc(a, 9, x);
            if f == MathF::Imul {
                let Some(&y) = args.get(1) else {
                    a.b(miss);
                    return;
                };
                trunc(a, 10, y);
                a.mul(9, 9, 10);
                a.sxtw(9, 9);
            } else {
                a.clz_w(9, 9);
            }
            a.scvtf(0, 9);
            a.str_d(0, REGS, slot(dst));
            a.b(done);
        }
    }
    a.bind(nan);
    a.mov_imm(9, CANONICAL_NAN);
    a.str(9, REGS, slot(dst));
    a.b(done);
}
