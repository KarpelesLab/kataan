//! Fixed-width SIMD (`v128`) semantics: the lane-wise operations of the
//! `0xfd`-prefixed instructions, over `u128` values (lane 0 in the least
//! significant bits — the little-endian memory order).
//!
//! The float lanes reuse the scalar float semantics of [`super::num`] (the
//! same correctly rounded `no_std` helpers and NaN rules), so a vector lane
//! behaves exactly like the matching scalar instruction.

use super::ValType;
use super::num;

/// The first relaxed-SIMD sub-opcode (`i8x16.relaxed_swizzle`, `0x100`).
pub(crate) const RELAXED_FIRST: u32 = 0x100;

/// `(operand types, result type)` of a SIMD opcode without immediates, or
/// `None` for one that takes immediates (or is unassigned).
pub(crate) fn sig(op: u32) -> Option<(&'static [ValType], ValType)> {
    use ValType::{F32, F64, I32, I64, V128};
    const V: &[ValType] = &[V128];
    const VV: &[ValType] = &[V128, V128];
    const VVV: &[ValType] = &[V128, V128, V128];
    const VI: &[ValType] = &[V128, I32];
    Some(match op {
        // unary v128 → v128
        77
        | 94..=98
        | 103..=106
        | 116
        | 117
        | 122
        | 124..=129
        | 135..=138
        | 148
        | 160
        | 161
        | 167..=170
        | 192
        | 193
        | 199..=202
        | 224
        | 225
        | 227
        | 236
        | 237
        | 239
        | 248..=255 => (V, V128),
        // binary v128 × v128 → v128
        14
        | 35..=76
        | 78..=81
        | 101
        | 102
        | 110..=115
        | 118..=121
        | 123
        | 130
        | 133
        | 134
        | 142..=147
        | 149..=153
        | 155..=159
        | 174
        | 177
        | 181..=186
        | 188..=191
        | 206
        | 209
        | 213..=223
        | 228..=235
        | 240..=247 => (VV, V128),
        82 => (VVV, V128),
        // v128 → i32 tests
        83 | 99 | 100 | 131 | 132 | 163 | 164 | 195 | 196 => (V, I32),
        // shifts
        107..=109 | 139..=141 | 171..=173 | 203..=205 => (VI, V128),
        // relaxed SIMD
        256 | 269..=274 => (VV, V128),
        257..=260 => (V, V128),
        261..=268 | 275 => (VVV, V128),
        15..=17 => (&[I32], V128),
        18 => (&[I64], V128),
        19 => (&[F32], V128),
        20 => (&[F64], V128),
        _ => return None,
    })
}

/// `(log2 natural alignment, access size in bytes)` of a SIMD memory op
/// (`v128.load*` / `v128.store` / the lane forms).
pub(crate) fn mem_info(op: u32) -> Option<(u32, u32)> {
    Some(match op {
        0 | 11 => (4, 16),
        1..=6 | 10 | 93 => (3, 8),
        7 => (0, 1),
        8 => (1, 2),
        9 | 92 => (2, 4),
        84 | 88 => (0, 1),
        85 | 89 => (1, 2),
        86 | 90 => (2, 4),
        87 | 91 => (3, 8),
        _ => return None,
    })
}

/// The number of lanes addressed by a lane-indexed op (extract/replace and
/// the lane loads/stores).
pub(crate) fn lane_count(op: u32) -> Option<u8> {
    Some(match op {
        21..=23 | 84 | 88 => 16,
        24..=26 | 85 | 89 => 8,
        27 | 28 | 31 | 32 | 86 | 90 => 4,
        29 | 30 | 33 | 34 | 87 | 91 => 2,
        _ => return None,
    })
}

// ----- lane views -----------------------------------------------------------

fn b8(v: u128) -> [u8; 16] {
    v.to_le_bytes()
}
fn from_b8(a: [u8; 16]) -> u128 {
    u128::from_le_bytes(a)
}
fn b16(v: u128) -> [u16; 8] {
    core::array::from_fn(|i| (v >> (16 * i)) as u16)
}
fn from_b16(a: [u16; 8]) -> u128 {
    a.iter()
        .enumerate()
        .fold(0, |acc, (i, x)| acc | (u128::from(*x) << (16 * i)))
}
fn b32(v: u128) -> [u32; 4] {
    core::array::from_fn(|i| (v >> (32 * i)) as u32)
}
fn from_b32(a: [u32; 4]) -> u128 {
    a.iter()
        .enumerate()
        .fold(0, |acc, (i, x)| acc | (u128::from(*x) << (32 * i)))
}
fn b64(v: u128) -> [u64; 2] {
    [v as u64, (v >> 64) as u64]
}
fn from_b64(a: [u64; 2]) -> u128 {
    u128::from(a[0]) | (u128::from(a[1]) << 64)
}

fn map8(a: u128, f: impl Fn(u8) -> u8) -> u128 {
    from_b8(b8(a).map(f))
}
fn map16(a: u128, f: impl Fn(u16) -> u16) -> u128 {
    from_b16(b16(a).map(f))
}
fn map32(a: u128, f: impl Fn(u32) -> u32) -> u128 {
    from_b32(b32(a).map(f))
}
fn map64(a: u128, f: impl Fn(u64) -> u64) -> u128 {
    from_b64(b64(a).map(f))
}
fn zip8(a: u128, b: u128, f: impl Fn(u8, u8) -> u8) -> u128 {
    let (x, y) = (b8(a), b8(b));
    from_b8(core::array::from_fn(|i| f(x[i], y[i])))
}
fn zip16(a: u128, b: u128, f: impl Fn(u16, u16) -> u16) -> u128 {
    let (x, y) = (b16(a), b16(b));
    from_b16(core::array::from_fn(|i| f(x[i], y[i])))
}
fn zip32(a: u128, b: u128, f: impl Fn(u32, u32) -> u32) -> u128 {
    let (x, y) = (b32(a), b32(b));
    from_b32(core::array::from_fn(|i| f(x[i], y[i])))
}
fn zip64(a: u128, b: u128, f: impl Fn(u64, u64) -> u64) -> u128 {
    let (x, y) = (b64(a), b64(b));
    from_b64(core::array::from_fn(|i| f(x[i], y[i])))
}

fn mask8(c: bool) -> u8 {
    if c { u8::MAX } else { 0 }
}
fn mask16(c: bool) -> u16 {
    if c { u16::MAX } else { 0 }
}
fn mask32(c: bool) -> u32 {
    if c { u32::MAX } else { 0 }
}
fn mask64(c: bool) -> u64 {
    if c { u64::MAX } else { 0 }
}

fn f32l(x: u32) -> f32 {
    f32::from_bits(x)
}
fn f64l(x: u64) -> f64 {
    f64::from_bits(x)
}

/// A scalar float op (`num`) applied to one f32 lane.
fn fu32(op: u8, x: u32) -> u32 {
    num::unary(op, u64::from(x)).unwrap_or(0) as u32
}
fn fb32(op: u8, x: u32, y: u32) -> u32 {
    num::binary(op, u64::from(x), u64::from(y)).unwrap_or(0) as u32
}
fn fu64(op: u8, x: u64) -> u64 {
    num::unary(op, x).unwrap_or(0)
}
fn fb64(op: u8, x: u64, y: u64) -> u64 {
    num::binary(op, x, y).unwrap_or(0)
}

fn sat_i8(x: i32) -> u8 {
    x.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8 as u8
}
fn sat_u8(x: i32) -> u8 {
    x.clamp(0, i32::from(u8::MAX)) as u8
}
fn sat_i16(x: i32) -> u16 {
    x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16 as u16
}
fn sat_u16(x: i32) -> u16 {
    x.clamp(0, i32::from(u16::MAX)) as u16
}

/// The lanes of the low (`high == false`) or high half, widened.
fn half8(a: u128, high: bool, signed: bool) -> [u16; 8] {
    let x = b8(a);
    let o = if high { 8 } else { 0 };
    core::array::from_fn(|i| {
        if signed {
            x[o + i] as i8 as i16 as u16
        } else {
            u16::from(x[o + i])
        }
    })
}
fn half16(a: u128, high: bool, signed: bool) -> [u32; 4] {
    let x = b16(a);
    let o = if high { 4 } else { 0 };
    core::array::from_fn(|i| {
        if signed {
            x[o + i] as i16 as i32 as u32
        } else {
            u32::from(x[o + i])
        }
    })
}
fn half32(a: u128, high: bool, signed: bool) -> [u64; 2] {
    let x = b32(a);
    let o = if high { 2 } else { 0 };
    core::array::from_fn(|i| {
        if signed {
            x[o + i] as i32 as i64 as u64
        } else {
            u64::from(x[o + i])
        }
    })
}

/// A unary `v128 → v128` op.
#[allow(clippy::too_many_lines)]
pub(crate) fn unop(op: u32, a: u128) -> u128 {
    match op {
        77 => !a,
        94 => {
            // f32x4.demote_f64x2_zero
            let x = b64(a);
            let lo = num::unary(0xb6, x[0]).unwrap_or(0) as u32;
            let hi = num::unary(0xb6, x[1]).unwrap_or(0) as u32;
            from_b32([lo, hi, 0, 0])
        }
        95 => {
            let x = b32(a);
            from_b64([
                num::unary(0xbb, u64::from(x[0])).unwrap_or(0),
                num::unary(0xbb, u64::from(x[1])).unwrap_or(0),
            ])
        }
        96 => map8(a, |x| (x as i8).wrapping_abs() as u8),
        97 => map8(a, |x| (x as i8).wrapping_neg() as u8),
        98 => map8(a, |x| x.count_ones() as u8),
        103 => map32(a, |x| fu32(0x8d, x)),
        104 => map32(a, |x| fu32(0x8e, x)),
        105 => map32(a, |x| fu32(0x8f, x)),
        106 => map32(a, |x| fu32(0x90, x)),
        116 => map64(a, |x| fu64(0x9b, x)),
        117 => map64(a, |x| fu64(0x9c, x)),
        122 => map64(a, |x| fu64(0x9d, x)),
        148 => map64(a, |x| fu64(0x9e, x)),
        124 | 125 => {
            let x = b8(a);
            let s = op == 124;
            from_b16(core::array::from_fn(|i| {
                let (p, q) = (x[2 * i], x[2 * i + 1]);
                if s {
                    (i16::from(p as i8) + i16::from(q as i8)) as u16
                } else {
                    u16::from(p) + u16::from(q)
                }
            }))
        }
        126 | 127 => {
            let x = b16(a);
            let s = op == 126;
            from_b32(core::array::from_fn(|i| {
                let (p, q) = (x[2 * i], x[2 * i + 1]);
                if s {
                    (i32::from(p as i16) + i32::from(q as i16)) as u32
                } else {
                    u32::from(p) + u32::from(q)
                }
            }))
        }
        128 => map16(a, |x| (x as i16).wrapping_abs() as u16),
        129 => map16(a, |x| (x as i16).wrapping_neg() as u16),
        135 => from_b16(half8(a, false, true)),
        136 => from_b16(half8(a, true, true)),
        137 => from_b16(half8(a, false, false)),
        138 => from_b16(half8(a, true, false)),
        160 => map32(a, |x| (x as i32).wrapping_abs() as u32),
        161 => map32(a, |x| (x as i32).wrapping_neg() as u32),
        167 => from_b32(half16(a, false, true)),
        168 => from_b32(half16(a, true, true)),
        169 => from_b32(half16(a, false, false)),
        170 => from_b32(half16(a, true, false)),
        192 => map64(a, |x| (x as i64).wrapping_abs() as u64),
        193 => map64(a, |x| (x as i64).wrapping_neg() as u64),
        199 => from_b64(half32(a, false, true)),
        200 => from_b64(half32(a, true, true)),
        201 => from_b64(half32(a, false, false)),
        202 => from_b64(half32(a, true, false)),
        224 => map32(a, |x| x & 0x7fff_ffff),
        225 => map32(a, |x| x ^ 0x8000_0000),
        227 => map32(a, |x| fu32(0x91, x)),
        236 => map64(a, |x| x & 0x7fff_ffff_ffff_ffff),
        237 => map64(a, |x| x ^ 0x8000_0000_0000_0000),
        239 => map64(a, |x| fu64(0x9f, x)),
        248 => map32(a, |x| num::trunc_sat(0, u64::from(x)) as u32),
        249 => map32(a, |x| num::trunc_sat(1, u64::from(x)) as u32),
        250 => map32(a, |x| fu32(0xb2, x)),
        251 => map32(a, |x| fu32(0xb3, x)),
        252 | 253 => {
            let x = b64(a);
            let s = if op == 252 { 2 } else { 3 };
            from_b32([
                num::trunc_sat(s, x[0]) as u32,
                num::trunc_sat(s, x[1]) as u32,
                0,
                0,
            ])
        }
        254 | 255 => {
            let x = b32(a);
            let o = if op == 254 { 0xb7 } else { 0xb8 };
            from_b64([fu64(o, u64::from(x[0])), fu64(o, u64::from(x[1]))])
        }
        _ => 0,
    }
}

/// A binary `v128 × v128 → v128` op.
#[allow(clippy::too_many_lines)]
pub(crate) fn binop(op: u32, a: u128, b: u128) -> u128 {
    match op {
        14 => {
            let (x, i) = (b8(a), b8(b));
            from_b8(core::array::from_fn(|k| {
                x.get(usize::from(i[k])).copied().unwrap_or(0)
            }))
        }
        // i8x16 comparisons
        35 => zip8(a, b, |x, y| mask8(x == y)),
        36 => zip8(a, b, |x, y| mask8(x != y)),
        37 => zip8(a, b, |x, y| mask8((x as i8) < (y as i8))),
        38 => zip8(a, b, |x, y| mask8(x < y)),
        39 => zip8(a, b, |x, y| mask8((x as i8) > (y as i8))),
        40 => zip8(a, b, |x, y| mask8(x > y)),
        41 => zip8(a, b, |x, y| mask8((x as i8) <= (y as i8))),
        42 => zip8(a, b, |x, y| mask8(x <= y)),
        43 => zip8(a, b, |x, y| mask8((x as i8) >= (y as i8))),
        44 => zip8(a, b, |x, y| mask8(x >= y)),
        // i16x8 comparisons
        45 => zip16(a, b, |x, y| mask16(x == y)),
        46 => zip16(a, b, |x, y| mask16(x != y)),
        47 => zip16(a, b, |x, y| mask16((x as i16) < (y as i16))),
        48 => zip16(a, b, |x, y| mask16(x < y)),
        49 => zip16(a, b, |x, y| mask16((x as i16) > (y as i16))),
        50 => zip16(a, b, |x, y| mask16(x > y)),
        51 => zip16(a, b, |x, y| mask16((x as i16) <= (y as i16))),
        52 => zip16(a, b, |x, y| mask16(x <= y)),
        53 => zip16(a, b, |x, y| mask16((x as i16) >= (y as i16))),
        54 => zip16(a, b, |x, y| mask16(x >= y)),
        // i32x4 comparisons
        55 => zip32(a, b, |x, y| mask32(x == y)),
        56 => zip32(a, b, |x, y| mask32(x != y)),
        57 => zip32(a, b, |x, y| mask32((x as i32) < (y as i32))),
        58 => zip32(a, b, |x, y| mask32(x < y)),
        59 => zip32(a, b, |x, y| mask32((x as i32) > (y as i32))),
        60 => zip32(a, b, |x, y| mask32(x > y)),
        61 => zip32(a, b, |x, y| mask32((x as i32) <= (y as i32))),
        62 => zip32(a, b, |x, y| mask32(x <= y)),
        63 => zip32(a, b, |x, y| mask32((x as i32) >= (y as i32))),
        64 => zip32(a, b, |x, y| mask32(x >= y)),
        // f32x4 comparisons
        65 => zip32(a, b, |x, y| mask32(f32l(x) == f32l(y))),
        66 => zip32(a, b, |x, y| mask32(f32l(x) != f32l(y))),
        67 => zip32(a, b, |x, y| mask32(f32l(x) < f32l(y))),
        68 => zip32(a, b, |x, y| mask32(f32l(x) > f32l(y))),
        69 => zip32(a, b, |x, y| mask32(f32l(x) <= f32l(y))),
        70 => zip32(a, b, |x, y| mask32(f32l(x) >= f32l(y))),
        // f64x2 comparisons
        71 => zip64(a, b, |x, y| mask64(f64l(x) == f64l(y))),
        72 => zip64(a, b, |x, y| mask64(f64l(x) != f64l(y))),
        73 => zip64(a, b, |x, y| mask64(f64l(x) < f64l(y))),
        74 => zip64(a, b, |x, y| mask64(f64l(x) > f64l(y))),
        75 => zip64(a, b, |x, y| mask64(f64l(x) <= f64l(y))),
        76 => zip64(a, b, |x, y| mask64(f64l(x) >= f64l(y))),
        78 => a & b,
        79 => a & !b,
        80 => a | b,
        81 => a ^ b,
        101 | 102 => {
            let (x, y) = (b16(a), b16(b));
            let s = op == 101;
            from_b8(core::array::from_fn(|i| {
                let v = i32::from(if i < 8 { x[i] } else { y[i - 8] } as i16);
                if s { sat_i8(v) } else { sat_u8(v) }
            }))
        }
        110 => zip8(a, b, u8::wrapping_add),
        111 => zip8(a, b, |x, y| (x as i8).saturating_add(y as i8) as u8),
        112 => zip8(a, b, u8::saturating_add),
        113 => zip8(a, b, u8::wrapping_sub),
        114 => zip8(a, b, |x, y| (x as i8).saturating_sub(y as i8) as u8),
        115 => zip8(a, b, u8::saturating_sub),
        118 => zip8(a, b, |x, y| (x as i8).min(y as i8) as u8),
        119 => zip8(a, b, u8::min),
        120 => zip8(a, b, |x, y| (x as i8).max(y as i8) as u8),
        121 => zip8(a, b, u8::max),
        123 => zip8(a, b, |x, y| ((u16::from(x) + u16::from(y) + 1) >> 1) as u8),
        130 => zip16(a, b, |x, y| {
            let p = i32::from(x as i16) * i32::from(y as i16);
            sat_i16((p + 0x4000) >> 15)
        }),
        133 | 134 => {
            let (x, y) = (b32(a), b32(b));
            let s = op == 133;
            from_b16(core::array::from_fn(|i| {
                let v = (if i < 4 { x[i] } else { y[i - 4] }) as i32;
                if s { sat_i16(v) } else { sat_u16(v) }
            }))
        }
        142 => zip16(a, b, u16::wrapping_add),
        143 => zip16(a, b, |x, y| (x as i16).saturating_add(y as i16) as u16),
        144 => zip16(a, b, u16::saturating_add),
        145 => zip16(a, b, u16::wrapping_sub),
        146 => zip16(a, b, |x, y| (x as i16).saturating_sub(y as i16) as u16),
        147 => zip16(a, b, u16::saturating_sub),
        149 => zip16(a, b, u16::wrapping_mul),
        150 => zip16(a, b, |x, y| (x as i16).min(y as i16) as u16),
        151 => zip16(a, b, u16::min),
        152 => zip16(a, b, |x, y| (x as i16).max(y as i16) as u16),
        153 => zip16(a, b, u16::max),
        155 => zip16(a, b, |x, y| ((u32::from(x) + u32::from(y) + 1) >> 1) as u16),
        156..=159 => {
            let high = op == 157 || op == 159;
            let s = op <= 157;
            let (x, y) = (half8(a, high, s), half8(b, high, s));
            from_b16(core::array::from_fn(|i| x[i].wrapping_mul(y[i])))
        }
        174 => zip32(a, b, u32::wrapping_add),
        177 => zip32(a, b, u32::wrapping_sub),
        181 => zip32(a, b, u32::wrapping_mul),
        182 => zip32(a, b, |x, y| (x as i32).min(y as i32) as u32),
        183 => zip32(a, b, u32::min),
        184 => zip32(a, b, |x, y| (x as i32).max(y as i32) as u32),
        185 => zip32(a, b, u32::max),
        186 => {
            let (x, y) = (b16(a), b16(b));
            from_b32(core::array::from_fn(|i| {
                let p = i32::from(x[2 * i] as i16) * i32::from(y[2 * i] as i16);
                let q = i32::from(x[2 * i + 1] as i16) * i32::from(y[2 * i + 1] as i16);
                p.wrapping_add(q) as u32
            }))
        }
        188..=191 => {
            let high = op == 189 || op == 191;
            let s = op <= 189;
            let (x, y) = (half16(a, high, s), half16(b, high, s));
            from_b32(core::array::from_fn(|i| x[i].wrapping_mul(y[i])))
        }
        206 => zip64(a, b, u64::wrapping_add),
        209 => zip64(a, b, u64::wrapping_sub),
        213 => zip64(a, b, u64::wrapping_mul),
        214 => zip64(a, b, |x, y| mask64(x == y)),
        215 => zip64(a, b, |x, y| mask64(x != y)),
        216 => zip64(a, b, |x, y| mask64((x as i64) < (y as i64))),
        217 => zip64(a, b, |x, y| mask64((x as i64) > (y as i64))),
        218 => zip64(a, b, |x, y| mask64((x as i64) <= (y as i64))),
        219 => zip64(a, b, |x, y| mask64((x as i64) >= (y as i64))),
        220..=223 => {
            let high = op == 221 || op == 223;
            let s = op <= 221;
            let (x, y) = (half32(a, high, s), half32(b, high, s));
            from_b64(core::array::from_fn(|i| x[i].wrapping_mul(y[i])))
        }
        228 => zip32(a, b, |x, y| fb32(0x92, x, y)),
        229 => zip32(a, b, |x, y| fb32(0x93, x, y)),
        230 => zip32(a, b, |x, y| fb32(0x94, x, y)),
        231 => zip32(a, b, |x, y| fb32(0x95, x, y)),
        232 => zip32(a, b, |x, y| fb32(0x96, x, y)),
        233 => zip32(a, b, |x, y| fb32(0x97, x, y)),
        234 => zip32(a, b, |x, y| if f32l(y) < f32l(x) { y } else { x }),
        235 => zip32(a, b, |x, y| if f32l(x) < f32l(y) { y } else { x }),
        240 => zip64(a, b, |x, y| fb64(0xa0, x, y)),
        241 => zip64(a, b, |x, y| fb64(0xa1, x, y)),
        242 => zip64(a, b, |x, y| fb64(0xa2, x, y)),
        243 => zip64(a, b, |x, y| fb64(0xa3, x, y)),
        244 => zip64(a, b, |x, y| fb64(0xa4, x, y)),
        245 => zip64(a, b, |x, y| fb64(0xa5, x, y)),
        246 => zip64(a, b, |x, y| if f64l(y) < f64l(x) { y } else { x }),
        247 => zip64(a, b, |x, y| if f64l(x) < f64l(y) { y } else { x }),
        _ => 0,
    }
}

/// `v128.bitselect`: bits of `a` where `c` is set, of `b` elsewhere.
pub(crate) fn bitselect(a: u128, b: u128, c: u128) -> u128 {
    (a & c) | (b & !c)
}

/// A `v128 → i32` test (`any_true`, `all_true`, `bitmask`).
pub(crate) fn test(op: u32, a: u128) -> u32 {
    match op {
        83 => u32::from(a != 0),
        99 => u32::from(b8(a).iter().all(|x| *x != 0)),
        131 => u32::from(b16(a).iter().all(|x| *x != 0)),
        163 => u32::from(b32(a).iter().all(|x| *x != 0)),
        195 => u32::from(b64(a).iter().all(|x| *x != 0)),
        100 => b8(a)
            .iter()
            .enumerate()
            .fold(0, |m, (i, x)| m | (u32::from(x >> 7) << i)),
        132 => b16(a)
            .iter()
            .enumerate()
            .fold(0, |m, (i, x)| m | (u32::from(x >> 15) << i)),
        164 => b32(a)
            .iter()
            .enumerate()
            .fold(0, |m, (i, x)| m | ((x >> 31) << i)),
        196 => b64(a)
            .iter()
            .enumerate()
            .fold(0, |m, (i, x)| m | (((x >> 63) as u32) << i)),
        _ => 0,
    }
}

/// A lane-wise shift by `s` (taken modulo the lane width).
pub(crate) fn shift(op: u32, a: u128, s: u32) -> u128 {
    match op {
        107 => map8(a, |x| x << (s & 7)),
        108 => map8(a, |x| ((x as i8) >> (s & 7)) as u8),
        109 => map8(a, |x| x >> (s & 7)),
        139 => map16(a, |x| x << (s & 15)),
        140 => map16(a, |x| ((x as i16) >> (s & 15)) as u16),
        141 => map16(a, |x| x >> (s & 15)),
        171 => map32(a, |x| x << (s & 31)),
        172 => map32(a, |x| ((x as i32) >> (s & 31)) as u32),
        173 => map32(a, |x| x >> (s & 31)),
        203 => map64(a, |x| x << (s & 63)),
        204 => map64(a, |x| ((x as i64) >> (s & 63)) as u64),
        205 => map64(a, |x| x >> (s & 63)),
        _ => a,
    }
}

/// `*.splat` of a scalar slot.
pub(crate) fn splat(op: u32, x: u64) -> u128 {
    match op {
        15 => from_b8([x as u8; 16]),
        16 => from_b16([x as u16; 8]),
        17 | 19 => from_b32([x as u32; 4]),
        _ => from_b64([x; 2]),
    }
}

/// `*.extract_lane*`: the lane as a scalar slot.
pub(crate) fn extract(op: u32, lane: u8, v: u128) -> u64 {
    let l = usize::from(lane);
    match op {
        21 => u64::from(b8(v)[l] as i8 as i32 as u32),
        22 => u64::from(b8(v)[l]),
        24 => u64::from(b16(v)[l] as i16 as i32 as u32),
        25 => u64::from(b16(v)[l]),
        27 | 31 => u64::from(b32(v)[l]),
        _ => b64(v)[l],
    }
}

/// `*.replace_lane`: `v` with the lane set from scalar slot `x`.
pub(crate) fn replace(op: u32, lane: u8, v: u128, x: u64) -> u128 {
    let l = usize::from(lane);
    match op {
        23 => {
            let mut a = b8(v);
            a[l] = x as u8;
            from_b8(a)
        }
        26 => {
            let mut a = b16(v);
            a[l] = x as u16;
            from_b16(a)
        }
        28 | 32 => {
            let mut a = b32(v);
            a[l] = x as u32;
            from_b32(a)
        }
        _ => {
            let mut a = b64(v);
            a[l] = x;
            from_b64(a)
        }
    }
}

/// `i8x16.shuffle` with the 16 lane indices packed in `mask` (one per byte).
pub(crate) fn shuffle(a: u128, b: u128, mask: u128) -> u128 {
    let (x, y, m) = (b8(a), b8(b), b8(mask));
    from_b8(core::array::from_fn(|i| {
        let k = usize::from(m[i]);
        if k < 16 { x[k] } else { y[(k - 16) & 15] }
    }))
}

/// The value a `v128.load*` op produces from the `size` bytes it read
/// (`raw`, little-endian, zero-extended), or — for a lane load — merged into
/// `v` at `lane`.
pub(crate) fn load(op: u32, raw: u64, v: u128, lane: u8) -> u128 {
    match op {
        1 => from_b16(core::array::from_fn(|i| {
            (raw >> (8 * i)) as u8 as i8 as i16 as u16
        })),
        2 => from_b16(core::array::from_fn(|i| u16::from((raw >> (8 * i)) as u8))),
        3 => from_b32(core::array::from_fn(|i| {
            (raw >> (16 * i)) as u16 as i16 as i32 as u32
        })),
        4 => from_b32(core::array::from_fn(|i| {
            u32::from((raw >> (16 * i)) as u16)
        })),
        5 => from_b64(core::array::from_fn(|i| {
            (raw >> (32 * i)) as u32 as i32 as i64 as u64
        })),
        6 => from_b64(core::array::from_fn(|i| {
            u64::from((raw >> (32 * i)) as u32)
        })),
        7 => splat(15, raw),
        8 => splat(16, raw),
        9 => splat(17, raw),
        10 => splat(18, raw),
        92 | 93 => u128::from(raw),
        84 => replace(23, lane, v, raw),
        85 => replace(26, lane, v, raw),
        86 => replace(28, lane, v, raw),
        87 => replace(30, lane, v, raw),
        _ => v,
    }
}

/// The bytes a lane store (`88..=91`) writes: lane `lane` of `v`.
pub(crate) fn store_lane(op: u32, lane: u8, v: u128) -> u64 {
    match op {
        88 => extract(22, lane, v),
        89 => extract(25, lane, v),
        90 => extract(27, lane, v),
        _ => extract(29, lane, v),
    }
}

/// Relaxed SIMD (sub-opcodes `0x100..=0x113`). Each instruction may give
/// any of several results; this engine always gives one fixed choice, the
/// same on every host:
///
/// - `relaxed_swizzle` = `swizzle` (an out-of-range index selects 0);
/// - `relaxed_trunc*` = the saturating `trunc_sat` conversions (NaN → 0);
/// - `relaxed_madd`/`nmadd` = unfused `±(a × b) + c`, each step rounded;
/// - `relaxed_laneselect` = `bitselect`;
/// - `relaxed_min`/`max` = `min`/`max` (NaN-propagating, `-0 < +0`);
/// - `relaxed_q15mulr_s` = `q15mulr_sat_s`;
/// - `relaxed_dot_i8x16_i7x16_s` treats both operands as signed and adds
///   each lane pair with 16-bit wrapping; the `_add_s` form sums those
///   pairs (sign-extended) and adds the accumulator, wrapping in 32 bits.
pub(crate) fn relaxed(op: u32, a: u128, b: u128, c: u128) -> u128 {
    const F32_SIGN: u32 = 0x8000_0000;
    const F64_SIGN: u64 = 0x8000_0000_0000_0000;
    let madd32 = |x: u32, y: u32, z: u32| fb32(0x92, fb32(0x94, x, y), z);
    let madd64 = |x: u64, y: u64, z: u64| fb64(0xa0, fb64(0xa2, x, y), z);
    match op {
        256 => binop(14, a, b),
        257 => unop(248, a),
        258 => unop(249, a),
        259 => unop(252, a),
        260 => unop(253, a),
        261 | 262 => {
            let (x, y, z) = (b32(a), b32(b), b32(c));
            let neg = if op == 262 { F32_SIGN } else { 0 };
            from_b32(core::array::from_fn(|i| madd32(x[i] ^ neg, y[i], z[i])))
        }
        263 | 264 => {
            let (x, y, z) = (b64(a), b64(b), b64(c));
            let neg = if op == 264 { F64_SIGN } else { 0 };
            from_b64(core::array::from_fn(|i| madd64(x[i] ^ neg, y[i], z[i])))
        }
        265..=268 => bitselect(a, b, c),
        269 => binop(232, a, b),
        270 => binop(233, a, b),
        271 => binop(244, a, b),
        272 => binop(245, a, b),
        273 => binop(130, a, b),
        274 => dot_i8_i7(a, b),
        275 => {
            let d = b16(dot_i8_i7(a, b));
            let acc = b32(c);
            from_b32(core::array::from_fn(|i| {
                let pair = i32::from(d[2 * i] as i16) + i32::from(d[2 * i + 1] as i16);
                pair.wrapping_add(acc[i] as i32) as u32
            }))
        }
        _ => 0,
    }
}

/// `i16x8.relaxed_dot_i8x16_i7x16_s` (signed × signed, 16-bit wrapping sum
/// of each lane pair).
fn dot_i8_i7(a: u128, b: u128) -> u128 {
    let (x, y) = (b8(a), b8(b));
    let p = |i: usize| i32::from(x[i] as i8) * i32::from(y[i] as i8);
    from_b16(core::array::from_fn(|i| {
        p(2 * i).wrapping_add(p(2 * i + 1)) as u16
    }))
}
