//! Numeric instruction semantics over untyped 64-bit slots, plus the `core`-only
//! float helpers (`sqrt`, `floor`, `nearest`, … live in `std`, and the engine is
//! `alloc`-only, so they are implemented here with exact IEEE-754 behavior).

use super::WasmRtError;

const F32_QUIET: u32 = 0x0040_0000;
const F64_QUIET: u64 = 0x0008_0000_0000_0000;
const F32_CANON: u32 = 0x7fc0_0000;
const F64_CANON: u64 = 0x7ff8_0000_0000_0000;

/// JS `ToInt32` of a finite-or-not double (modular, NaN/∞ → 0).
pub(crate) fn js_to_int32(n: f64) -> i32 {
    if !n.is_finite() {
        return 0;
    }
    let t = f64_trunc(n);
    // Reduce modulo 2^32 exactly: |t| < 2^1024, so split via the bit pattern.
    let m = t % 4_294_967_296.0;
    let m = if m < 0.0 { m + 4_294_967_296.0 } else { m };
    m as u64 as u32 as i32
}

fn quiet32(x: f32) -> f32 {
    f32::from_bits(x.to_bits() | F32_QUIET)
}
fn quiet64(x: f64) -> f64 {
    f64::from_bits(x.to_bits() | F64_QUIET)
}

pub(crate) fn f64_trunc(x: f64) -> f64 {
    if x.is_nan() {
        return quiet64(x);
    }
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1023;
    if exp < 0 {
        f64::from_bits(bits & (1 << 63))
    } else if exp >= 52 {
        x
    } else {
        f64::from_bits(bits & !((1u64 << (52 - exp)) - 1))
    }
}

pub(crate) fn f32_trunc(x: f32) -> f32 {
    if x.is_nan() {
        return quiet32(x);
    }
    let bits = x.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127;
    if exp < 0 {
        f32::from_bits(bits & (1 << 31))
    } else if exp >= 23 {
        x
    } else {
        f32::from_bits(bits & !((1u32 << (23 - exp)) - 1))
    }
}

fn f64_floor(x: f64) -> f64 {
    let t = f64_trunc(x);
    if t > x { t - 1.0 } else { t }
}
fn f64_ceil(x: f64) -> f64 {
    let t = f64_trunc(x);
    if t < x {
        let r = t + 1.0;
        // ceil(-0.5) = -0
        if r == 0.0 { -0.0 } else { r }
    } else {
        t
    }
}
fn f32_floor(x: f32) -> f32 {
    let t = f32_trunc(x);
    if t > x { t - 1.0 } else { t }
}
fn f32_ceil(x: f32) -> f32 {
    let t = f32_trunc(x);
    if t < x {
        let r = t + 1.0;
        if r == 0.0 { -0.0 } else { r }
    } else {
        t
    }
}

fn f64_nearest(x: f64) -> f64 {
    if x.is_nan() {
        return quiet64(x);
    }
    if !x.is_finite() || x == 0.0 || f64_abs(x) >= 4_503_599_627_370_496.0 {
        return x;
    }
    let t = f64_trunc(x);
    let diff = f64_abs(x - t);
    let away = if x > 0.0 { 1.0 } else { -1.0 };
    let r = if diff < 0.5 {
        t
    } else if diff > 0.5 || (t as i64) % 2 != 0 {
        t + away
    } else {
        t
    };
    if r == 0.0 && x < 0.0 { -0.0 } else { r }
}
fn f32_nearest(x: f32) -> f32 {
    if x.is_nan() {
        return quiet32(x);
    }
    f64_nearest(f64::from(x)) as f32
}

pub(crate) fn f64_abs(x: f64) -> f64 {
    f64::from_bits(x.to_bits() & 0x7fff_ffff_ffff_ffff)
}

/// Integer square root of `n` with the remainder.
fn isqrt(n: u128) -> (u128, u128) {
    let mut x = n;
    let mut res: u128 = 0;
    let mut bit: u128 = 1 << 126;
    while bit > x {
        bit >>= 2;
    }
    while bit != 0 {
        if x >= res + bit {
            x -= res + bit;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    (res, x)
}

/// Correctly-rounded `sqrt` (round to nearest, ties to even).
pub(crate) fn f64_sqrt(x: f64) -> f64 {
    if x.is_nan() {
        return quiet64(x);
    }
    if x == 0.0 || x == f64::INFINITY {
        return x;
    }
    if x < 0.0 {
        return f64::from_bits(F64_CANON);
    }
    let bits = x.to_bits();
    let mut exp = ((bits >> 52) & 0x7ff) as i32;
    let mut mant = bits & ((1u64 << 52) - 1);
    if exp == 0 {
        let shift = mant.leading_zeros() - 11;
        mant <<= shift;
        exp = 1 - shift as i32;
    } else {
        mant |= 1u64 << 52;
    }
    // x = mant * 2^e with mant in [2^52, 2^53).
    let mut e = exp - 1075;
    let s = if e & 1 == 0 { 54 } else { 55 };
    let n = u128::from(mant) << s;
    e -= s;
    let (root, rem) = isqrt(n); // root in [2^53, 2^54)
    let round = root & 1;
    let mut m = (root >> 1) as u64;
    if round == 1 && (rem != 0 || m & 1 == 1) {
        m += 1;
    }
    let mut re = e / 2 + 1;
    if m == 1u64 << 53 {
        m >>= 1;
        re += 1;
    }
    let be = (re + 52 + 1023) as u64;
    f64::from_bits((be << 52) | (m & ((1u64 << 52) - 1)))
}

fn f32_sqrt(x: f32) -> f32 {
    if x.is_nan() {
        return quiet32(x);
    }
    // Rounding the exact f64 root to f32 is innocuous double rounding.
    f64_sqrt(f64::from(x)) as f32
}

pub(crate) fn f64_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(F64_CANON)
    } else if a == b {
        if a.is_sign_negative() { a } else { b }
    } else if a < b {
        a
    } else {
        b
    }
}
pub(crate) fn f64_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::from_bits(F64_CANON)
    } else if a == b {
        if a.is_sign_positive() { a } else { b }
    } else if a > b {
        a
    } else {
        b
    }
}
fn f32_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(F32_CANON)
    } else {
        f64_min(f64::from(a), f64::from(b)) as f32
    }
}
fn f32_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::from_bits(F32_CANON)
    } else {
        f64_max(f64::from(a), f64::from(b)) as f32
    }
}

fn trap<T>(m: &'static str) -> Result<T, WasmRtError> {
    Err(WasmRtError(m))
}

/// A trapping float→int truncation: `lo < x < hi` (exclusive bounds, both
/// exactly representable as f64) is required.
fn trunc_check(x: f64, lo: f64, hi: f64) -> Result<f64, WasmRtError> {
    if x.is_nan() {
        return trap("invalid conversion to integer");
    }
    if !(x > lo && x < hi) {
        return trap("integer overflow");
    }
    Ok(f64_trunc(x))
}

#[inline]
fn f32_of(s: u64) -> f32 {
    f32::from_bits(s as u32)
}
#[inline]
fn f64_of(s: u64) -> f64 {
    f64::from_bits(s)
}
#[inline]
fn s32(v: f32) -> u64 {
    u64::from(v.to_bits())
}
#[inline]
fn s64(v: f64) -> u64 {
    v.to_bits()
}
#[inline]
fn b(v: bool) -> u64 {
    u64::from(v)
}

/// A unary numeric op `0x45..=0xc4` over one operand slot.
#[allow(clippy::too_many_lines)]
pub(crate) fn unary(op: u8, a: u64) -> Result<u64, WasmRtError> {
    let i = a as u32;
    Ok(match op {
        0x45 => b(i == 0),
        0x50 => b(a == 0),
        0x67 => u64::from(i.leading_zeros()),
        0x68 => u64::from(i.trailing_zeros()),
        0x69 => u64::from(i.count_ones()),
        0x79 => u64::from(a.leading_zeros()),
        0x7a => u64::from(a.trailing_zeros()),
        0x7b => u64::from(a.count_ones()),
        0x8b => a & 0x7fff_ffff,
        0x8c => a ^ 0x8000_0000,
        0x8d => s32(f32_ceil(f32_of(a))),
        0x8e => s32(f32_floor(f32_of(a))),
        0x8f => s32(f32_trunc(f32_of(a))),
        0x90 => s32(f32_nearest(f32_of(a))),
        0x91 => s32(f32_sqrt(f32_of(a))),
        0x99 => a & 0x7fff_ffff_ffff_ffff,
        0x9a => a ^ 0x8000_0000_0000_0000,
        0x9b => s64(f64_ceil(f64_of(a))),
        0x9c => s64(f64_floor(f64_of(a))),
        0x9d => s64(f64_trunc(f64_of(a))),
        0x9e => s64(f64_nearest(f64_of(a))),
        0x9f => s64(f64_sqrt(f64_of(a))),
        0xa7 => u64::from(a as u32),
        0xa8 => u64::from(
            trunc_check(f64::from(f32_of(a)), -2_147_483_649.0, 2_147_483_648.0)? as i32 as u32,
        ),
        0xa9 => u64::from(trunc_check(f64::from(f32_of(a)), -1.0, 4_294_967_296.0)? as u32),
        0xaa => u64::from(trunc_check(f64_of(a), -2_147_483_649.0, 2_147_483_648.0)? as i32 as u32),
        0xab => u64::from(trunc_check(f64_of(a), -1.0, 4_294_967_296.0)? as u32),
        0xac => i64::from(i as i32) as u64,
        0xad => u64::from(i),
        0xae => i64_trunc_s(f64::from(f32_of(a)))?,
        0xaf => i64_trunc_u(f64::from(f32_of(a)))?,
        0xb0 => i64_trunc_s(f64_of(a))?,
        0xb1 => i64_trunc_u(f64_of(a))?,
        0xb2 => s32(i as i32 as f32),
        0xb3 => s32(i as f32),
        0xb4 => s32(a as i64 as f32),
        0xb5 => s32(a as f32),
        0xb6 => {
            let x = f64_of(a);
            if x.is_nan() {
                // Keep the payload's top bits, force quiet.
                let sign = ((a >> 63) as u32) << 31;
                let payload = ((a >> 29) as u32) & 0x003f_ffff;
                u64::from(sign | 0x7fc0_0000 | payload)
            } else {
                s32(x as f32)
            }
        }
        0xb7 => s64(f64::from(i as i32)),
        0xb8 => s64(f64::from(i)),
        0xb9 => s64(a as i64 as f64),
        0xba => s64(a as f64),
        0xbb => {
            let x = f32_of(a);
            if x.is_nan() {
                let sign = u64::from(i >> 31) << 63;
                let payload = u64::from(i & 0x003f_ffff) << 29;
                sign | F64_CANON | payload
            } else {
                s64(f64::from(x))
            }
        }
        // Reinterpretations are bit-identity on slots (an f32/i32 slot keeps
        // its high half zero).
        0xbc..=0xbf => a,
        0xc0 => u64::from(i as i8 as i32 as u32),
        0xc1 => u64::from(i as i16 as i32 as u32),
        0xc2 => a as i8 as i64 as u64,
        0xc3 => a as i16 as i64 as u64,
        0xc4 => a as i32 as i64 as u64,
        _ => return trap("illegal opcode"),
    })
}

fn i64_trunc_s(x: f64) -> Result<u64, WasmRtError> {
    Ok(trunc_check(x, -9_223_372_036_854_777_856.0, 9_223_372_036_854_775_808.0)? as i64 as u64)
}
fn i64_trunc_u(x: f64) -> Result<u64, WasmRtError> {
    Ok(trunc_check(x, -1.0, 18_446_744_073_709_551_616.0)? as u64)
}

/// A binary numeric op over two operand slots (`a` below `b`).
#[allow(clippy::too_many_lines)]
pub(crate) fn binary(op: u8, a: u64, bb: u64) -> Result<u64, WasmRtError> {
    let (x, y) = (a as u32, bb as u32);
    Ok(match op {
        0x46 => b(x == y),
        0x47 => b(x != y),
        0x48 => b((x as i32) < (y as i32)),
        0x49 => b(x < y),
        0x4a => b((x as i32) > (y as i32)),
        0x4b => b(x > y),
        0x4c => b((x as i32) <= (y as i32)),
        0x4d => b(x <= y),
        0x4e => b((x as i32) >= (y as i32)),
        0x4f => b(x >= y),
        0x51 => b(a == bb),
        0x52 => b(a != bb),
        0x53 => b((a as i64) < (bb as i64)),
        0x54 => b(a < bb),
        0x55 => b((a as i64) > (bb as i64)),
        0x56 => b(a > bb),
        0x57 => b((a as i64) <= (bb as i64)),
        0x58 => b(a <= bb),
        0x59 => b((a as i64) >= (bb as i64)),
        0x5a => b(a >= bb),
        0x5b => b(f32_of(a) == f32_of(bb)),
        0x5c => b(f32_of(a) != f32_of(bb)),
        0x5d => b(f32_of(a) < f32_of(bb)),
        0x5e => b(f32_of(a) > f32_of(bb)),
        0x5f => b(f32_of(a) <= f32_of(bb)),
        0x60 => b(f32_of(a) >= f32_of(bb)),
        0x61 => b(f64_of(a) == f64_of(bb)),
        0x62 => b(f64_of(a) != f64_of(bb)),
        0x63 => b(f64_of(a) < f64_of(bb)),
        0x64 => b(f64_of(a) > f64_of(bb)),
        0x65 => b(f64_of(a) <= f64_of(bb)),
        0x66 => b(f64_of(a) >= f64_of(bb)),
        0x6a => u64::from(x.wrapping_add(y)),
        0x6b => u64::from(x.wrapping_sub(y)),
        0x6c => u64::from(x.wrapping_mul(y)),
        0x6d => {
            if y == 0 {
                return trap("integer divide by zero");
            }
            if x as i32 == i32::MIN && y as i32 == -1 {
                return trap("integer overflow");
            }
            u64::from(((x as i32) / (y as i32)) as u32)
        }
        0x6e => {
            if y == 0 {
                return trap("integer divide by zero");
            }
            u64::from(x / y)
        }
        0x6f => {
            if y == 0 {
                return trap("integer divide by zero");
            }
            u64::from((x as i32).wrapping_rem(y as i32) as u32)
        }
        0x70 => {
            if y == 0 {
                return trap("integer divide by zero");
            }
            u64::from(x % y)
        }
        0x71 => u64::from(x & y),
        0x72 => u64::from(x | y),
        0x73 => u64::from(x ^ y),
        0x74 => u64::from(x.wrapping_shl(y)),
        0x75 => u64::from((x as i32).wrapping_shr(y) as u32),
        0x76 => u64::from(x.wrapping_shr(y)),
        0x77 => u64::from(x.rotate_left(y % 32)),
        0x78 => u64::from(x.rotate_right(y % 32)),
        0x7c => a.wrapping_add(bb),
        0x7d => a.wrapping_sub(bb),
        0x7e => a.wrapping_mul(bb),
        0x7f => {
            if bb == 0 {
                return trap("integer divide by zero");
            }
            if a as i64 == i64::MIN && bb as i64 == -1 {
                return trap("integer overflow");
            }
            ((a as i64) / (bb as i64)) as u64
        }
        0x80 => {
            if bb == 0 {
                return trap("integer divide by zero");
            }
            a / bb
        }
        0x81 => {
            if bb == 0 {
                return trap("integer divide by zero");
            }
            (a as i64).wrapping_rem(bb as i64) as u64
        }
        0x82 => {
            if bb == 0 {
                return trap("integer divide by zero");
            }
            a % bb
        }
        0x83 => a & bb,
        0x84 => a | bb,
        0x85 => a ^ bb,
        0x86 => a.wrapping_shl(bb as u32),
        0x87 => (a as i64).wrapping_shr(bb as u32) as u64,
        0x88 => a.wrapping_shr(bb as u32),
        0x89 => a.rotate_left((bb % 64) as u32),
        0x8a => a.rotate_right((bb % 64) as u32),
        0x92 => s32(f32_of(a) + f32_of(bb)),
        0x93 => s32(f32_of(a) - f32_of(bb)),
        0x94 => s32(f32_of(a) * f32_of(bb)),
        0x95 => s32(f32_of(a) / f32_of(bb)),
        0x96 => s32(f32_min(f32_of(a), f32_of(bb))),
        0x97 => s32(f32_max(f32_of(a), f32_of(bb))),
        0x98 => (a & 0x7fff_ffff) | (bb & 0x8000_0000),
        0xa0 => s64(f64_of(a) + f64_of(bb)),
        0xa1 => s64(f64_of(a) - f64_of(bb)),
        0xa2 => s64(f64_of(a) * f64_of(bb)),
        0xa3 => s64(f64_of(a) / f64_of(bb)),
        0xa4 => s64(f64_min(f64_of(a), f64_of(bb))),
        0xa5 => s64(f64_max(f64_of(a), f64_of(bb))),
        0xa6 => (a & 0x7fff_ffff_ffff_ffff) | (bb & 0x8000_0000_0000_0000),
        _ => return trap("illegal opcode"),
    })
}

/// Whether numeric opcode `op` takes two operands.
pub(crate) fn is_binary(op: u8) -> bool {
    matches!(op,
        0x46..=0x4f | 0x51..=0x66 | 0x6a..=0x78 | 0x7c..=0x8a | 0x92..=0x98 | 0xa0..=0xa6)
}

/// A saturating truncation `0xfc 0..=7` (Rust's float→int `as` saturates and
/// maps NaN to 0 — exactly the `trunc_sat` semantics).
pub(crate) fn trunc_sat(sub: u8, a: u64) -> u64 {
    match sub {
        0 => u64::from(f32_of(a) as i32 as u32),
        1 => u64::from(f32_of(a) as u32),
        2 => u64::from(f64_of(a) as i32 as u32),
        3 => u64::from(f64_of(a) as u32),
        4 => f32_of(a) as i64 as u64,
        5 => f32_of(a) as u64,
        6 => f64_of(a) as i64 as u64,
        _ => f64_of(a) as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqrt_is_correctly_rounded() {
        for &(x, want) in &[
            (4.0f64, 2.0f64),
            (2.0, core::f64::consts::SQRT_2),
            (1e-310, 9.999_999_999_999_986e-156),
            (f64::MAX, 1.340_780_792_994_259_6e154),
        ] {
            assert_eq!(f64_sqrt(x), want, "sqrt({x})");
        }
        assert_eq!(f64_sqrt(5e-324), 2.222_758_749_485_077_5e-162);
    }
}
