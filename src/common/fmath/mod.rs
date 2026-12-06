//! The engine's own double-precision elementary functions: the `Math`
//! built-ins and `**` evaluate through these in every build and on every
//! tier, so a script computes the same bits on every host.
//!
//! The `f64` methods of `std` (`exp`, `ln`, `sin`, `cbrt`, ...) hand off to the
//! platform's C math library, whose last-bit results differ between systems
//! and versions, and some of `std`'s own formulas (`asinh`, `acosh`, `atanh`)
//! lose many ulps near their singular points. They are also absent from
//! `core`, so the `no_std` build had no `Math.sin` at all. Everything here is
//! plain `core` arithmetic: IEEE-754 `+ - * /` are exactly rounded on every
//! target Rust supports, so the results are bit-identical everywhere.
//!
//! The design aims at "faithful or better" (error below one ulp, and in
//! practice within a hair of half an ulp, so a representable exact result —
//! `cbrt(27)`, `log2(8)`, `2 ** 10` — comes out exactly):
//!
//! * intermediate values are carried as **double-doubles** (an unevaluated sum
//!   `hi + lo`, ~106 bits) built from error-free transformations
//!   (`two_sum`, `two_prod`);
//! * `exp` reduces by `ln 2 / 64` against a table of `2^(j/64)`, `log` by a
//!   table of reciprocals near `1 + j/128`, and `atan` against `atan(i/64)`, so
//!   each kernel is a short Taylor series on a tiny interval;
//! * trigonometric arguments reduce modulo `pi/2` with a four-part constant
//!   (Cody–Waite) below `2^20 * pi/2` and with an exact multi-word product
//!   against the bits of `2/pi` (Payne–Hanek) above it.
//!
//! The tables (in `tables`) were generated with a 450-digit decimal script.

mod tables;

use tables::*;

const TWO_P54: f64 = 18_014_398_509_481_984.0; // 2^54
/// `1.5 * 2^52`: adding and subtracting it rounds a value below 2^51 in
/// magnitude to the nearest integer (ties to even) with no `round` intrinsic.
const ROUNDER: f64 = 6_755_399_441_055_744.0;
const SQRT2: f64 = core::f64::consts::SQRT_2;

// ---------------------------------------------------------------------------
// Error-free transformations and double-double arithmetic.
// ---------------------------------------------------------------------------

/// `a + b` exactly, as the rounded sum and its error.
#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

/// `a + b` exactly when `|a| >= |b|` (or `a` is zero).
#[inline]
fn quick_two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    (s, b - (s - a))
}

/// Veltkamp's split of `a` into two halves of at most 26 significant bits.
/// (Callers keep `|a|` below 2^995 so the scaled copy cannot overflow.)
#[inline]
fn split(a: f64) -> (f64, f64) {
    let c = 134_217_729.0 * a; // 2^27 + 1
    let hi = c - (c - a);
    (hi, a - hi)
}

/// `a * b` exactly, as the rounded product and its error (Dekker).
#[inline]
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let (ah, al) = split(a);
    let (bh, bl) = split(b);
    (p, ((ah * bh - p) + ah * bl + al * bh) + al * bl)
}

type Dd = (f64, f64);

#[inline]
fn dd_add(a: Dd, b: Dd) -> Dd {
    let (s, e) = two_sum(a.0, b.0);
    quick_two_sum(s, e + (a.1 + b.1))
}

#[inline]
fn dd_neg(a: Dd) -> Dd {
    (-a.0, -a.1)
}

#[inline]
fn dd_mul(a: Dd, b: Dd) -> Dd {
    let (p, e) = two_prod(a.0, b.0);
    quick_two_sum(p, e + (a.0 * b.1 + a.1 * b.0))
}

#[inline]
fn dd_mul_f(a: Dd, b: f64) -> Dd {
    let (p, e) = two_prod(a.0, b);
    quick_two_sum(p, e + a.1 * b)
}

#[inline]
fn dd_div(a: Dd, b: Dd) -> Dd {
    let q1 = a.0 / b.0;
    let r = dd_add(a, dd_neg(dd_mul_f(b, q1)));
    let q2 = r.0 / b.0;
    let r = dd_add(r, dd_neg(dd_mul_f(b, q2)));
    let q3 = r.0 / b.0;
    let (q, e) = quick_two_sum(q1, q2);
    quick_two_sum(q, e + q3)
}

/// The square root of a double-double (positive, below 2^995).
#[inline]
fn dd_sqrt(a: Dd) -> Dd {
    if a.0 <= 0.0 {
        return (0.0, 0.0);
    }
    let q = sqrt(a.0);
    let (p, e) = two_prod(q, q);
    let corr = (((a.0 - p) - e) + a.1) / (q + q);
    quick_two_sum(q, corr)
}

/// `2^n` for `n` in the normal exponent range.
#[inline]
fn pow2(n: i32) -> f64 {
    debug_assert!((-1022..=1023).contains(&n));
    f64::from_bits(((0x3ff + n) as u64) << 52)
}

/// `x * 2^n`, rounding once (to the subnormal grid or to ±Infinity) when the
/// product leaves the normal range.
fn scalbn(mut x: f64, mut n: i32) -> f64 {
    if n > 1023 {
        x *= pow2(1023);
        n -= 1023;
        if n > 1023 {
            x *= pow2(1023);
            n = (n - 1023).min(1023);
        }
    } else if n < -1022 {
        // Step down by 2^-969 (= 2^-1022 * 2^53) so only the last step rounds.
        x *= pow2(-969);
        n += 969;
        if n < -1022 {
            x *= pow2(-969);
            n = (n + 969).max(-1022);
        }
    }
    x * pow2(n)
}

/// Rounds `x` (|x| < 2^51) to the nearest integer.
#[inline]
fn round_int(x: f64) -> f64 {
    (x + ROUNDER) - ROUNDER
}

// ---------------------------------------------------------------------------
// Rounding to integers: exact, by clearing or carrying into fraction bits.
// ---------------------------------------------------------------------------

const SIGN_BIT: u64 = 1 << 63;

/// The unbiased exponent of `x` (`-1023` for zero and subnormals, `1024`
/// for infinities and NaN).
#[inline]
fn exponent(bits: u64) -> i32 {
    ((bits >> 52) & 0x7ff) as i32 - 1023
}

/// Rounds `x` to an integer, a value with a nonzero fraction moving away
/// from zero when `away_when_negative` is `Some(x is negative)` (so
/// `Some(true)` is `floor`, `Some(false)` is `ceil`) and toward it otherwise
/// (`None` truncates). Exact: an integer, infinity or NaN comes back unchanged (`-0`
/// included), and the magnitude only gains its fraction's carry.
#[inline]
fn round_toward(x: f64, away_when_negative: Option<bool>) -> f64 {
    let bits = x.to_bits();
    let e = exponent(bits);
    if e >= 52 {
        return x; // integral already (or not finite)
    }
    let negative = bits & SIGN_BIT != 0;
    let away = away_when_negative == Some(negative);
    if e < 0 {
        // |x| < 1: ±0, or ±1 when moving away from zero.
        if bits & !SIGN_BIT == 0 || !away {
            return f64::from_bits(bits & SIGN_BIT);
        }
        return if negative { -1.0 } else { 1.0 };
    }
    let frac = (1u64 << (52 - e)) - 1;
    if bits & frac == 0 {
        return x;
    }
    // Adding `frac` carries one unit into the integer part (possibly into the
    // exponent, which is still exact: 1.5 → 2, an even power of two).
    let mag = if away { bits + frac } else { bits };
    f64::from_bits(mag & !frac)
}

/// `x` rounded toward zero (`Math.trunc`), exactly.
#[must_use]
#[inline]
pub fn trunc(x: f64) -> f64 {
    round_toward(x, None)
}

/// `x` rounded toward negative infinity (`Math.floor`), exactly.
#[must_use]
#[inline]
pub fn floor(x: f64) -> f64 {
    round_toward(x, Some(true))
}

/// `x` rounded toward positive infinity (`Math.ceil`), exactly; `-0` for
/// `x` in `(-1, -0]`.
#[must_use]
#[inline]
pub fn ceil(x: f64) -> f64 {
    round_toward(x, Some(false))
}

/// `x` rounded to the nearest integer, ties toward positive infinity
/// (`Math.round`): `round(2.5) == 3`, `round(-2.5) == -2`, `-0` for `x` in
/// `[-0.5, -0]`, and `0.49999999999999994` (whose `x + 0.5` rounds up to 1)
/// goes to `+0`. Exact: the fraction `x - floor(x)` is computed without
/// rounding error, so no addition can round across a tie.
#[must_use]
pub fn round_js(x: f64) -> f64 {
    let bits = x.to_bits();
    let e = exponent(bits);
    if e >= 52 {
        return x;
    }
    if e < -1 {
        // |x| < 0.5: a zero of x's sign.
        return f64::from_bits(bits & SIGN_BIT);
    }
    let f = floor(x);
    // `x` and `f` are within 1 of each other and below 2^52 in magnitude, so
    // the difference is exact (Sterbenz, or both in one binade's grid).
    let r = if x - f >= 0.5 { f + 1.0 } else { f };
    if r == 0.0 && bits & SIGN_BIT != 0 {
        -0.0
    } else {
        r
    }
}

/// `x` rounded to the nearest integer, ties away from zero (Rust's
/// `f64::round`), exactly.
#[must_use]
pub fn round_half_away(x: f64) -> f64 {
    let t = trunc(x);
    // Exact: `x` and its truncation share a binade grid finer than 1.
    if (x - t).abs() >= 0.5 {
        t + if x < 0.0 { -1.0 } else { 1.0 }
    } else {
        t
    }
}

// ---------------------------------------------------------------------------
// sqrt / hypot / cbrt
// ---------------------------------------------------------------------------

/// The correctly rounded square root. `std` builds use the IEEE instruction;
/// the `no_std` core computes the same bits with an integer root.
#[must_use]
#[inline]
pub fn sqrt(x: f64) -> f64 {
    #[cfg(feature = "std")]
    {
        x.sqrt()
    }
    #[cfg(not(feature = "std"))]
    {
        soft_sqrt(x)
    }
}

/// Correctly rounded square root in integer arithmetic.
#[cfg_attr(feature = "std", allow(dead_code))]
fn soft_sqrt(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 || x == f64::INFINITY {
        return x;
    }
    let b = x.to_bits();
    let mut e = ((b >> 52) & 0x7ff) as i32;
    let mut m = b & ((1u64 << 52) - 1);
    if e == 0 {
        let shift = m.leading_zeros() - 11;
        m <<= shift;
        e = 1 - shift as i32;
    } else {
        m |= 1u64 << 52;
    }
    // x = m * 2^ex, with ex made even.
    let mut ex = e - 1075;
    if ex & 1 != 0 {
        m <<= 1;
        ex -= 1;
    }
    // m in [2^52, 2^54): its root, scaled by 2^28, has 55 bits.
    let n = u128::from(m) << 56;
    let mut rem = n;
    let mut root: u128 = 0;
    let mut bit: u128 = 1 << 110;
    while bit > rem {
        bit >>= 2;
    }
    while bit != 0 {
        if rem >= root + bit {
            rem -= root + bit;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    // Round the 55-bit root to 53 bits: the dropped bits and the remainder.
    let guard = root & 3;
    let mut q = (root >> 2) as u64;
    if guard & 2 != 0 && (guard & 1 != 0 || rem != 0 || q & 1 != 0) {
        q += 1;
    }
    // (q <= 2^53 converts exactly; the root of a double is always normal.)
    q as f64 * pow2((ex - 56) / 2 + 2)
}

/// `Math.hypot` over finite-or-not values: +Infinity if any is infinite
/// (even beside a NaN), else NaN if any is NaN, else the root of the sum of
/// squares, accumulated exactly-scaled in double-double so it neither
/// overflows nor loses the low bits.
#[must_use]
pub fn hypot(nums: &[f64]) -> f64 {
    let mut any_nan = false;
    let mut max = 0.0f64;
    for &n in nums {
        if n.is_infinite() {
            return f64::INFINITY;
        }
        if n.is_nan() {
            any_nan = true;
        } else {
            max = max.max(n.abs());
        }
    }
    if any_nan {
        return f64::NAN;
    }
    if max == 0.0 {
        return 0.0;
    }
    // Scale by a power of two (exact) bringing the largest near 1.
    let e = exponent_of(max);
    let mut sum: Dd = (0.0, 0.0);
    for &n in nums {
        let m = scalbn(n.abs(), -e);
        sum = dd_add(sum, two_prod(m, m));
    }
    let r = dd_sqrt(sum);
    scalbn(r.0 + r.1, e)
}

/// The unbiased binary exponent of a finite nonzero `x` (subnormals included).
fn exponent_of(x: f64) -> i32 {
    let b = x.abs().to_bits();
    let e = (b >> 52) as i32;
    if e == 0 {
        // Subnormal: 2^-1074 times the mantissa's bit length.
        -1011 - (b.leading_zeros() as i32)
    } else {
        e - 1023
    }
}

/// The real cube root.
#[must_use]
pub fn cbrt(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let mut a = x.abs();
    let mut post = 0;
    if a < f64::MIN_POSITIVE {
        a *= TWO_P54;
        post = -18;
    }
    let b = a.to_bits();
    let e = (b >> 52) as i32 - 1023;
    let q = e.div_euclid(3);
    let r = e.rem_euclid(3);
    // M in [1, 8): a = M * 2^(3q).
    let m = f64::from_bits((b & ((1u64 << 52) - 1)) | ((0x3ff + r as u64) << 52));
    // A cheap first guess (exponent / 3 in the bit pattern), then Halley's
    // cubically convergent step: ~5% -> 1e-4 -> 1e-12 -> rounding.
    let mut y = f64::from_bits(m.to_bits() / 3 + 0x2aa0_0000_0000_0000);
    for _ in 0..3 {
        let y3 = y * y * y;
        y *= (y3 + 2.0 * m) / (2.0 * y3 + m);
    }
    // One Newton step with the residual taken exactly.
    let y2 = two_prod(y, y);
    let y3 = dd_mul_f(y2, y);
    let res = (y3.0 - m) + y3.1;
    y -= res / (3.0 * y * y);
    let out = scalbn(y, q + post);
    if x < 0.0 { -out } else { out }
}

// ---------------------------------------------------------------------------
// exp family
// ---------------------------------------------------------------------------

const INV_L64: f64 = 92.332_482_616_893_66; // 64 / ln 2 (any close value works)

/// Splits `x` (|x| < ~1500) as `(n, j, r)` with `x = (64 n + j) ln2/64 + r`,
/// `|r| <= ~ln2/128`, `r` a double-double (`xl` the input's own low part).
#[inline]
fn exp_reduce(x: f64, xl: f64) -> (i32, usize, f64, f64) {
    let kf = round_int(x * INV_L64);
    let k = kf as i32;
    let r1 = x - kf * L64_HI; // exact: k * L64_HI is exact and close to x
    let (rh, e) = two_sum(r1, -(kf * L64_LO));
    let rl = e + (xl - kf * L64_LO2);
    let (rh, rl) = quick_two_sum(rh, rl);
    (k >> 6, (k & 63) as usize, rh, rl)
}

/// `2^(j/64) * e^r` as a double-double in about `[0.99, 2.02)`.
#[inline]
fn exp_kernel(j: usize, rh: f64, rl: f64) -> Dd {
    const C2: f64 = 1.0 / 2.0;
    const C3: f64 = 1.0 / 6.0;
    const C4: f64 = 1.0 / 24.0;
    const C5: f64 = 1.0 / 120.0;
    const C6: f64 = 1.0 / 720.0;
    const C7: f64 = 1.0 / 5040.0;
    let (th, tl) = EXP2_64[j];
    // e^r - 1 = r + q(r)
    let q = rh * rh * (C2 + rh * (C3 + rh * (C4 + rh * (C5 + rh * (C6 + rh * C7)))));
    let (p, pe) = two_prod(th, rh);
    let lo = tl + (pe + (th * (rl + q) + tl * (rh + q)));
    let (s, se) = quick_two_sum(th, p);
    quick_two_sum(s, se + lo)
}

/// `(hi + lo) * 2^n` for a positive `hi` near `[1, 2)`, rounded once — to
/// the subnormal grid too.
#[inline]
fn scale_dd(v: Dd, n: i32) -> f64 {
    if n > -1022 {
        return scalbn(v.0 + v.1, n);
    }
    // Count in units of the smallest subnormal (exact scalings), round to an
    // integer with the low part breaking the tie, then scale back exactly.
    let h = scalbn(v.0, n + 1074);
    let l = scalbn(v.1, n + 1074);
    let two52 = 4_503_599_627_370_496.0;
    let mut q = if h >= two52 { h } else { (h + two52) - two52 };
    let rem = (h - q) + l;
    let odd = (q as u64) & 1 == 1;
    if rem > 0.5 || (rem == 0.5 && odd) {
        q += 1.0;
    } else if rem < -0.5 || (rem == -0.5 && odd) {
        q -= 1.0;
    }
    scalbn(q, -1074)
}

/// `e^x`.
#[must_use]
pub fn exp(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 710.0 {
        return f64::INFINITY;
    }
    if x < -745.2 {
        return 0.0;
    }
    if x.abs() < 1.0 / TWO_P54 {
        return 1.0 + x;
    }
    let (n, j, rh, rl) = exp_reduce(x, 0.0);
    scale_dd(exp_kernel(j, rh, rl), n)
}

/// `e^x - 1`, accurate near zero.
#[must_use]
pub fn expm1(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x > 710.0 {
        return f64::INFINITY;
    }
    if x < -40.0 {
        return -1.0;
    }
    let a = x.abs();
    if a < 1.0 / TWO_P54 {
        return x;
    }
    if a <= 0.25 {
        // x + x^2/2 + x^3 (1/3! + x/4! + ... + x^11/14!)
        let mut t = 1.0 / 87_178_291_200.0; // 1/14!
        for c in [
            6_227_020_800.0, // 13!
            479_001_600.0,
            39_916_800.0,
            3_628_800.0,
            362_880.0,
            40_320.0,
            5_040.0,
            720.0,
            120.0,
            24.0,
            6.0, // 3!
        ] {
            t = t * x + 1.0 / c;
        }
        let (s, se) = two_prod(x, x);
        let rest = s * x * t;
        let (h, l) = quick_two_sum(x, 0.5 * s);
        return h + (l + (0.5 * se + rest));
    }
    let (n, j, rh, rl) = exp_reduce(x, 0.0);
    let v = exp_kernel(j, rh, rl);
    if n > 1000 {
        return scale_dd(v, n);
    }
    let hs = scalbn(v.0, n);
    let ls = scalbn(v.1, n);
    let (s, e) = two_sum(hs, -1.0);
    s + (e + ls)
}

/// `e^x` as a double-double times `2^n`, for `0 <= x <= ~711`.
#[inline]
fn exp_parts(x: f64) -> (Dd, i32) {
    let (n, j, rh, rl) = exp_reduce(x, 0.0);
    (exp_kernel(j, rh, rl), n)
}

/// Hyperbolic sine.
#[must_use]
pub fn sinh(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    let r = if a < 1.0 / 268_435_456.0 {
        return x; // |x| < 2^-28
    } else if a < 0.5 {
        let (s, t) = sinh_taylor(a);
        s + t
    } else if a > 711.0 {
        f64::INFINITY
    } else {
        let (v, n) = exp_parts(a);
        if n > 30 {
            scale_dd(v, n - 1)
        } else {
            let e = quick_two_sum(scalbn(v.0, n), scalbn(v.1, n));
            let inv = dd_div((1.0, 0.0), e);
            let d = dd_add(e, dd_neg(inv));
            0.5 * (d.0 + d.1)
        }
    };
    if x < 0.0 { -r } else { r }
}

/// `sinh a = a + t` for `|a| < 0.5`, the tail `t` unrounded into `a`.
#[inline]
fn sinh_taylor(a: f64) -> (f64, f64) {
    let s = a * a;
    // a^3 (1/3! + s/5! + ... + s^7/17!)
    let mut t = 1.0 / 355_687_428_096_000.0; // 1/17!
    for c in [
        1_307_674_368_000.0, // 15!
        6_227_020_800.0,
        39_916_800.0,
        362_880.0,
        5_040.0,
        120.0,
        6.0, // 3!
    ] {
        t = t * s + 1.0 / c;
    }
    (a, a * s * t)
}

/// `cosh a = 1 + t` for `|a| < 0.5`: the tail `t` as a double-double (its
/// leading `a^2 / 2` exact).
#[inline]
fn cosh_taylor(a: f64) -> Dd {
    let (s, se) = two_prod(a, a);
    // s^2 (1/4! + s/6! + ... + s^8/20!)
    let mut t = 1.0 / 2_432_902_008_176_640_000.0; // 1/20!
    for c in [
        6_402_373_705_728_000.0, // 18!
        20_922_789_888_000.0,
        87_178_291_200.0,
        479_001_600.0,
        3_628_800.0,
        40_320.0,
        720.0,
        24.0, // 4!
    ] {
        t = t * s + 1.0 / c;
    }
    quick_two_sum(0.5 * s, 0.5 * se + s * s * t)
}

/// Hyperbolic cosine.
#[must_use]
pub fn cosh(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if a < 1.0 / 134_217_728.0 {
        return 1.0; // |x| < 2^-27
    }
    if a < 0.5 {
        let d = dd_add((1.0, 0.0), cosh_taylor(a));
        return d.0 + d.1;
    }
    if a > 711.0 {
        return f64::INFINITY;
    }
    let (v, n) = exp_parts(a);
    if n > 30 {
        return scale_dd(v, n - 1);
    }
    let e = quick_two_sum(scalbn(v.0, n), scalbn(v.1, n));
    let inv = dd_div((1.0, 0.0), e);
    let d = dd_add(e, inv);
    0.5 * (d.0 + d.1)
}

/// Hyperbolic tangent.
#[must_use]
pub fn tanh(x: f64) -> f64 {
    if x.is_nan() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    let r = if a < 1.0 / 268_435_456.0 {
        return x;
    } else if a < 0.5 {
        let (s, st) = sinh_taylor(a);
        let c = dd_add((1.0, 0.0), cosh_taylor(a));
        let q = dd_div(quick_two_sum(s, st), c);
        q.0 + q.1
    } else if a > 22.0 {
        1.0
    } else {
        // 1 - 2 / (e^(2a) + 1)
        let (v, n) = exp_parts(2.0 * a);
        let e = quick_two_sum(scalbn(v.0, n), scalbn(v.1, n));
        let q = dd_div((2.0, 0.0), dd_add(e, (1.0, 0.0)));
        let d = dd_add((1.0, 0.0), dd_neg(q));
        d.0 + d.1
    };
    if x < 0.0 { -r } else { r }
}

// ---------------------------------------------------------------------------
// log family
// ---------------------------------------------------------------------------

/// `ln(1 + z)` as a double-double for `|z| < ~0.006`.
#[inline]
fn log1p_small(zh: f64, zl: f64) -> Dd {
    let (s, se) = two_prod(zh, zh);
    // z^3 (1/3 - z/4 + z^2/5 - ... - z^7/10)
    let mut t = -1.0 / 10.0;
    for c in [9.0, -8.0, 7.0, -6.0, 5.0, -4.0, 3.0] {
        t = t * zh + 1.0 / c;
    }
    let tail = zh * s * t;
    let (h, e) = two_sum(zh, -0.5 * s);
    quick_two_sum(h, e + ((tail - 0.5 * se) + zl * (1.0 - zh)))
}

/// `ln(xh + xl)` as a double-double, for a positive finite `xh` (`|xl|` at
/// most about half an ulp of it). Relative error around 2^-65.
fn log_dd(xh: f64, xl: f64) -> Dd {
    let mut b = xh.to_bits();
    let mut k: i32 = 0;
    let mut xl = xl;
    if b < (1u64 << 52) {
        b = (xh * TWO_P54).to_bits();
        xl *= TWO_P54;
        k = -54;
    }
    let ex = (b >> 52) as i32 - 1023;
    k += ex;
    let mut m = f64::from_bits((b & ((1u64 << 52) - 1)) | (0x3ffu64 << 52));
    let mut ml = scalbn(xl, -ex);
    if m >= SQRT2 {
        m *= 0.5;
        ml *= 0.5;
        k += 1;
    }
    let j = round_int((m - 1.0) * 128.0) as i32;
    let (r, lh, ll) = LOG_INV[(j + 38) as usize];
    let (p, pe) = two_prod(m, r);
    let (zh, zl) = two_sum(p - 1.0, pe + ml * r);
    let l1 = log1p_small(zh, zl);
    let kf = f64::from(k);
    let kl = quick_two_sum(kf * LN2_H40, kf * LN2_T40);
    dd_add(dd_add(kl, (lh, ll)), l1)
}

/// The natural logarithm.
#[must_use]
pub fn ln(x: f64) -> f64 {
    match log_special(x) {
        Some(v) => v,
        None => {
            let (h, l) = log_dd(x, 0.0);
            h + l
        }
    }
}

/// The shared special cases of the logarithms (NaN, negative, zero, +inf).
#[inline]
fn log_special(x: f64) -> Option<f64> {
    if x.is_nan() || x < 0.0 {
        Some(f64::NAN)
    } else if x == 0.0 {
        Some(f64::NEG_INFINITY)
    } else if x == f64::INFINITY {
        Some(x)
    } else {
        None
    }
}

/// The base-2 logarithm.
#[must_use]
pub fn log2(x: f64) -> f64 {
    match log_special(x) {
        Some(v) => v,
        None => {
            let (h, l) = dd_mul(log_dd(x, 0.0), (INV_LN2_HI, INV_LN2_LO));
            h + l
        }
    }
}

/// The base-10 logarithm.
#[must_use]
pub fn log10(x: f64) -> f64 {
    match log_special(x) {
        Some(v) => v,
        None => {
            let (h, l) = dd_mul(log_dd(x, 0.0), (INV_LN10_HI, INV_LN10_LO));
            h + l
        }
    }
}

/// `ln(1 + x)`, accurate near zero.
#[must_use]
pub fn log1p(x: f64) -> f64 {
    if x.is_nan() || x < -1.0 {
        return f64::NAN;
    }
    if x == -1.0 {
        return f64::NEG_INFINITY;
    }
    if x == f64::INFINITY || x.abs() < 1.0 / TWO_P54 {
        return x;
    }
    let (uh, ul) = two_sum(1.0, x);
    let (h, l) = log_dd(uh, ul);
    h + l
}

/// Inverse hyperbolic sine.
#[must_use]
pub fn asinh(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let a = x.abs();
    if a < 1.0 / 268_435_456.0 {
        return x;
    }
    let (h, l) = if a > 268_435_456.0 {
        // ln(2a) (the 1/(4a^2) term is below 2^-58 relative).
        dd_add(log_dd(a, 0.0), (LN2_HI, LN2_LO))
    } else {
        // ln(a + sqrt(a^2 + 1)), the argument carried in double-double.
        let sq = dd_add(two_prod(a, a), (1.0, 0.0));
        let arg = dd_add((a, 0.0), dd_sqrt(sq));
        log_dd(arg.0, arg.1)
    };
    let r = h + l;
    if x < 0.0 { -r } else { r }
}

/// Inverse hyperbolic cosine.
#[must_use]
pub fn acosh(x: f64) -> f64 {
    if x.is_nan() || x < 1.0 {
        return f64::NAN;
    }
    if x == f64::INFINITY {
        return x;
    }
    let (h, l) = if x > 268_435_456.0 {
        dd_add(log_dd(x, 0.0), (LN2_HI, LN2_LO))
    } else {
        // ln(x + sqrt(x^2 - 1)); x^2 - 1 is exact in double-double, so the
        // root keeps its precision as x -> 1.
        let sq = dd_add(two_prod(x, x), (-1.0, 0.0));
        let arg = dd_add((x, 0.0), dd_sqrt(sq));
        log_dd(arg.0, arg.1)
    };
    h + l
}

/// Inverse hyperbolic tangent.
#[must_use]
pub fn atanh(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if a > 1.0 {
        return f64::NAN;
    }
    if a == 1.0 {
        return if x < 0.0 {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if a < 1.0 / 268_435_456.0 {
        return x;
    }
    // ln((1 + a) / (1 - a)) / 2; both sums and the quotient are double-double.
    let q = dd_div(two_sum(1.0, a), two_sum(1.0, -a));
    let (h, l) = log_dd(q.0, q.1);
    let r = 0.5 * (h + l);
    if x < 0.0 { -r } else { r }
}

// ---------------------------------------------------------------------------
// pow
// ---------------------------------------------------------------------------

/// ECMAScript `Number::exponentiate(base, exponent)` (`**` and `Math.pow`).
///
/// It differs from C's `pow` in two places: a NaN exponent always gives NaN
/// (so `1 ** NaN` is NaN), and `(±1) ** ±Infinity` is NaN.
#[must_use]
pub fn pow(x: f64, y: f64) -> f64 {
    if y.is_nan() {
        return f64::NAN;
    }
    if y == 0.0 {
        return 1.0;
    }
    if x.is_nan() {
        return f64::NAN;
    }
    let ax = x.abs();
    if y.is_infinite() {
        return if ax == 1.0 {
            f64::NAN
        } else if (ax > 1.0) == (y > 0.0) {
            f64::INFINITY
        } else {
            0.0
        };
    }
    let y_int = is_integer(y);
    let y_odd = y_int && is_odd_integer(y);
    if x.is_infinite() || x == 0.0 {
        // |x|^y is +Infinity or +0; a negative base keeps its sign for an
        // odd integer exponent.
        let big = (x.is_infinite()) == (y > 0.0);
        let mag = if big { f64::INFINITY } else { 0.0 };
        return if x.is_sign_negative() && y_odd {
            -mag
        } else {
            mag
        };
    }
    if x < 0.0 && !y_int {
        return f64::NAN;
    }
    let neg = x < 0.0 && y_odd;
    let r = pow_pos(ax, y);
    if neg { -r } else { r }
}

/// `y` is an integral Number.
#[inline]
fn is_integer(y: f64) -> bool {
    let a = y.abs();
    a >= 4_503_599_627_370_496.0 || (a as u64) as f64 == a
}

/// `y` (integral) is odd.
#[inline]
fn is_odd_integer(y: f64) -> bool {
    let a = y.abs();
    a < 9_007_199_254_740_992.0 && (a as u64) & 1 == 1
}

/// `x^y` for finite positive `x` and finite nonzero `y`.
fn pow_pos(x: f64, y: f64) -> f64 {
    if x == 1.0 {
        return 1.0;
    }
    if y.abs() > 1.8e19 {
        // |y ln x| is far past the range for any x != 1.
        return if (x > 1.0) == (y > 0.0) {
            f64::INFINITY
        } else {
            0.0
        };
    }
    let l = log_dd(x, 0.0);
    let t = dd_mul_f(l, y);
    if t.0 > 709.8 {
        if t.0 > 710.0 {
            return f64::INFINITY;
        }
    } else if t.0 < -745.2 {
        return 0.0;
    }
    let (n, j, rh, rl) = exp_reduce(t.0, t.1);
    scale_dd(exp_kernel(j, rh, rl), n)
}

// ---------------------------------------------------------------------------
// Trigonometry
// ---------------------------------------------------------------------------

/// `x` reduced modulo pi/2: `(n, y)` with `x = n pi/2 + y`, `|y| <= ~pi/4`,
/// `y` a double-double (only `n mod 4` matters). `x` is finite.
fn rem_pio2(x: f64) -> (i32, f64, f64) {
    let a = x.abs();
    if a <= PIO4_HI {
        return (0, x, 0.0);
    }
    if a < 1_647_099.0 {
        // Cody–Waite: n * PIO2_Pk is exact for |n| < 2^20.
        let nf = round_int(x * (2.0 * INV_PI));
        let r1 = x - nf * PIO2_P1;
        let (r2, e2) = two_sum(r1, -(nf * PIO2_P2));
        let (r3, e3) = two_sum(r2, -(nf * PIO2_P3));
        let lo = (e2 + e3) - nf * PIO2_P4;
        let (yh, yl) = two_sum(r3, lo);
        return (nf as i32, yh, yl);
    }
    let (n, yh, yl) = payne_hanek(a);
    if x < 0.0 { (-n, -yh, -yl) } else { (n, yh, yl) }
}

const INV_PI: f64 = core::f64::consts::FRAC_1_PI;

/// Payne–Hanek reduction of a large positive finite `a`: only the window of
/// 2/pi's bits that can reach the quadrant and the fraction is multiplied,
/// exactly, against `a`'s 53-bit integer mantissa.
fn payne_hanek(a: f64) -> (i32, f64, f64) {
    let b = a.to_bits();
    let e = (b >> 52) as i32 - 1075; // a = m * 2^e
    let m = (b & ((1u64 << 52) - 1)) | (1u64 << 52);
    // Bit i of 2/pi (weight 2^-i) adds m * 2^(e - i): a multiple of 4 when
    // i <= e - 2, which cannot change the quadrant. Start at bit e - 1.
    let s = (e - 1).max(1) as usize;
    let off = s - 1;
    let (w0, sh) = (off / 64, (off % 64) as u32);
    let word = |k: usize| -> u64 {
        let hi = TWO_OVER_PI[w0 + k] << sh;
        if sh == 0 {
            hi
        } else {
            hi | (TWO_OVER_PI[w0 + k + 1] >> (64 - sh))
        }
    };
    let g = [word(2), word(1), word(0)]; // least significant first
    // P = m * G, 256 bits as four little-endian limbs.
    let mut p = [0u64; 4];
    let mut carry: u128 = 0;
    for (i, &gw) in g.iter().enumerate() {
        let t = u128::from(m) * u128::from(gw) + carry;
        p[i] = t as u64;
        carry = t >> 64;
    }
    p[3] = carry as u64;
    // a * 2/pi = P * 2^-F (mod 4).
    let f = (s as i32 + 191 - e) as usize;
    let bits = |lo: usize, count: u32| -> u128 {
        // `count` (<= 128) bits of P starting at bit `lo`.
        let mut v: u128 = 0;
        for i in 0..count as usize {
            let bit = lo + i;
            if bit < 256 && (p[bit / 64] >> (bit % 64)) & 1 == 1 {
                v |= 1u128 << i;
            }
        }
        v
    };
    let mut n = bits(f, 2) as i32;
    let mut frac = bits(f - 128, 128);
    let mut neg = false;
    if frac >> 127 == 1 {
        // Fraction >= 1/2: round the quadrant up, keep the (negative) rest.
        n += 1;
        frac = frac.wrapping_neg();
        neg = true;
    }
    if frac == 0 {
        return (n, 0.0, 0.0);
    }
    let lz = frac.leading_zeros() as i32;
    let norm = frac << lz;
    let hi = (norm >> 75) as u64; // 53 bits
    let lo = ((norm >> 22) & ((1u128 << 53) - 1)) as u64;
    let fh = scalbn(hi as f64, -53 - lz);
    let fl = scalbn(lo as f64, -106 - lz);
    let y = dd_mul(quick_two_sum(fh, fl), (PIO2_HI, PIO2_LO));
    if neg { (n, -y.0, -y.1) } else { (n, y.0, y.1) }
}

/// The pieces of `sin y` on `|y| <= ~pi/4`: `h + tail`. The leading
/// `-y^3/6` is formed in double-double; the rest is below `y^5/120`.
#[inline]
fn sin_parts(yh: f64, yl: f64) -> (f64, f64) {
    let (z, ze) = two_prod(yh, yh);
    // z^2 y (1/5! - z/7! + ... - z^7/19!)
    let mut t = -1.0 / 121_645_100_408_832_000.0; // -1/19!
    for c in [
        355_687_428_096_000.0, // 17!
        -1_307_674_368_000.0,
        6_227_020_800.0,
        -39_916_800.0,
        362_880.0,
        -5_040.0,
        120.0, // 5!
    ] {
        t = t * z + 1.0 / c;
    }
    let lead = dd_mul(dd_mul_f((z, ze), yh), (-SIXTH_HI, -SIXTH_LO));
    let (h, e) = two_sum(yh, lead.0);
    (h, e + (lead.1 + (z * z * yh * t + yl * (1.0 - 0.5 * z))))
}

/// The pieces of `cos y` on `|y| <= ~pi/4`: `w + tail`.
#[inline]
fn cos_parts(yh: f64, yl: f64) -> (f64, f64) {
    let (z, ze) = two_prod(yh, yh);
    let hz = 0.5 * z;
    // z^2 (1/4! - z/6! + ... + z^8/20!)
    let mut t = 1.0 / 2_432_902_008_176_640_000.0; // 1/20!
    for c in [
        -6_402_373_705_728_000.0, // 18!
        20_922_789_888_000.0,
        -87_178_291_200.0,
        479_001_600.0,
        -3_628_800.0,
        40_320.0,
        -720.0,
        24.0, // 4!
    ] {
        t = t * z + 1.0 / c;
    }
    let w = 1.0 - hz;
    (w, ((1.0 - w) - hz) + (z * z * t - (0.5 * ze + yh * yl)))
}

#[inline]
fn k_sin(yh: f64, yl: f64) -> f64 {
    let (h, t) = sin_parts(yh, yl);
    h + t
}

#[inline]
fn k_cos(yh: f64, yl: f64) -> f64 {
    let (h, t) = cos_parts(yh, yl);
    h + t
}

/// The sine.
#[must_use]
pub fn sin(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    if x.abs() < 1.0 / 134_217_728.0 {
        return x;
    }
    let (n, yh, yl) = rem_pio2(x);
    match n & 3 {
        0 => k_sin(yh, yl),
        1 => k_cos(yh, yl),
        2 => -k_sin(yh, yl),
        _ => -k_cos(yh, yl),
    }
}

/// The cosine.
#[must_use]
pub fn cos(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    if x.abs() < 1.0 / 134_217_728.0 {
        return 1.0;
    }
    let (n, yh, yl) = rem_pio2(x);
    match n & 3 {
        0 => k_cos(yh, yl),
        1 => -k_sin(yh, yl),
        2 => -k_cos(yh, yl),
        _ => k_sin(yh, yl),
    }
}

/// The tangent.
#[must_use]
pub fn tan(x: f64) -> f64 {
    if !x.is_finite() {
        return f64::NAN;
    }
    if x.abs() < 1.0 / 134_217_728.0 {
        return x;
    }
    let (n, yh, yl) = rem_pio2(x);
    let s = sin_parts(yh, yl);
    let c = cos_parts(yh, yl);
    let s = quick_two_sum(s.0, s.1);
    let c = quick_two_sum(c.0, c.1);
    let q = if n & 1 == 0 {
        dd_div(s, c)
    } else {
        dd_neg(dd_div(c, s))
    };
    q.0 + q.1
}

/// `atan(t)` as a double-double for `0 <= t <= 1` (double-double input).
fn atan_core(th: f64, tl: f64) -> Dd {
    let i = round_int(th * 64.0);
    let c = i / 64.0;
    let (ah, al) = ATAN_64[i as usize];
    // u = (t - c) / (1 + t c)
    let num = dd_add(two_sum(th, -c), (tl, 0.0));
    let den = dd_add(two_prod(th, c), (1.0, tl * c));
    let (uh, ul) = dd_div(num, den);
    let z = uh * uh;
    // u^3 (-1/3 + z/5 - z^2/7 + z^3/9 - z^4/11)
    let mut t = -1.0 / 11.0;
    for c in [9.0, -7.0, 5.0, -3.0] {
        t = t * z + 1.0 / c;
    }
    let at = quick_two_sum(uh, ul * (1.0 - z) + uh * z * t);
    dd_add((ah, al), at)
}

/// `atan(t)` as a double-double for any `t >= 0` (double-double input).
fn atan_dd(th: f64, tl: f64) -> Dd {
    if th <= 1.0 {
        return atan_core(th, tl);
    }
    let inv = if th > 1.0e60 {
        (1.0 / th, 0.0)
    } else {
        dd_div((1.0, 0.0), (th, tl))
    };
    dd_add((PIO2_HI, PIO2_LO), dd_neg(atan_core(inv.0, inv.1)))
}

/// The arctangent.
#[must_use]
pub fn atan(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if a < 1.0 / 268_435_456.0 {
        return x;
    }
    let (h, l) = atan_dd(a, 0.0);
    let r = h + l;
    if x < 0.0 { -r } else { r }
}

/// The two-argument arctangent `atan2(y, x)` (IEEE-754 / ECMAScript special
/// cases for zeros and infinities).
#[must_use]
pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let sy = if y.is_sign_negative() { -1.0 } else { 1.0 };
    let x_neg = x.is_sign_negative();
    if y == 0.0 {
        return if x_neg { sy * PI_HI } else { y };
    }
    if x == 0.0 {
        return sy * PIO2_HI;
    }
    if x.is_infinite() {
        return if y.is_infinite() {
            sy * if x_neg { 3.0 * PIO4_HI } else { PIO4_HI }
        } else if x_neg {
            sy * PI_HI
        } else {
            sy * 0.0
        };
    }
    if y.is_infinite() {
        return sy * PIO2_HI;
    }
    let (ay, ax) = (y.abs(), x.abs());
    let q = ay / ax;
    let r = if q > 1.0e60 {
        // pi/2 -+ x/y
        let small = ax / ay;
        if x_neg {
            PIO2_HI + (PIO2_LO + small)
        } else {
            PIO2_HI + (PIO2_LO - small)
        }
    } else if q < 1.0e-60 {
        if x_neg { PI_HI + (PI_LO - q) } else { q }
    } else {
        // The quotient in double-double, after an exact power-of-two scaling
        // that keeps the splitting in range.
        let e = exponent_of(ax);
        let (sy2, sx2) = (scalbn(ay, -e), scalbn(ax, -e));
        let (p, pe) = two_prod(q, sx2);
        let ql = ((sy2 - p) - pe) / sx2;
        let a = atan_dd(q, ql);
        let a = if x_neg {
            dd_add((PI_HI, PI_LO), dd_neg(a))
        } else {
            a
        };
        a.0 + a.1
    };
    sy * r
}

/// `(1 - a)(1 + a)` exactly enough, as a double-double (`0 <= a <= 1`).
#[inline]
fn one_minus_sq(a: f64) -> Dd {
    dd_mul(two_sum(1.0, -a), two_sum(1.0, a))
}

/// The arcsine.
#[must_use]
pub fn asin(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if a > 1.0 {
        return f64::NAN;
    }
    if a < 1.0 / 268_435_456.0 {
        return x;
    }
    let r = if a == 1.0 {
        PIO2_HI
    } else {
        // atan(a / sqrt(1 - a^2))
        let q = dd_div((a, 0.0), dd_sqrt(one_minus_sq(a)));
        let (h, l) = atan_dd(q.0, q.1);
        h + l
    };
    if x < 0.0 { -r } else { r }
}

/// The arccosine.
#[must_use]
pub fn acos(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = x.abs();
    if a > 1.0 {
        return f64::NAN;
    }
    if x == 1.0 {
        return 0.0;
    }
    if x == -1.0 {
        return PI_HI;
    }
    if a < 1.0 / TWO_P54 {
        return PIO2_HI;
    }
    // atan(sqrt(1 - x^2) / |x|), reflected for a negative x.
    let q = dd_div(dd_sqrt(one_minus_sq(a)), (a, 0.0));
    let t = atan_dd(q.0, q.1);
    let t = if x < 0.0 {
        dd_add((PI_HI, PI_LO), dd_neg(t))
    } else {
        t
    };
    t.0 + t.1
}

#[cfg(test)]
mod tests;
