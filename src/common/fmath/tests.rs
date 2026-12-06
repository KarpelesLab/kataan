use super::*;

/// Distance in ulps between two finite doubles of the same sign.
fn ulps(a: f64, b: f64) -> u64 {
    if a == b {
        return 0;
    }
    assert_eq!(a.is_sign_negative(), b.is_sign_negative(), "{a} vs {b}");
    a.to_bits().abs_diff(b.to_bits())
}

/// A deterministic stream of doubles (xorshift64*).
struct Gen(u64);
impl Gen {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    /// Uniform in `[lo, hi)`.
    fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * ((self.next_u64() >> 11) as f64 / (1u64 << 53) as f64)
    }
}

fn same(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || (a == b && a.is_sign_negative() == b.is_sign_negative())
}

macro_rules! check {
    ($f:expr, $x:expr, $want:expr) => {{
        let got = $f;
        assert!(
            same(got, $want),
            "{} at {:?}: got {got:?}, want {:?}",
            stringify!($f),
            $x,
            $want
        );
    }};
}

const INF: f64 = f64::INFINITY;
const NAN: f64 = f64::NAN;

#[test]
fn special_values() {
    for (x, s, c, t) in [
        (0.0, 0.0, 1.0, 0.0),
        (-0.0, -0.0, 1.0, -0.0),
        (INF, NAN, NAN, NAN),
        (-INF, NAN, NAN, NAN),
        (NAN, NAN, NAN, NAN),
    ] {
        check!(sin(x), x, s);
        check!(cos(x), x, c);
        check!(tan(x), x, t);
    }
    check!(exp(-INF), 0, 0.0);
    check!(exp(INF), 0, INF);
    check!(exp(0.0), 0, 1.0);
    check!(exp(-0.0), 0, 1.0);
    check!(exp(1000.0), 0, INF);
    check!(exp(-1000.0), 0, 0.0);
    check!(expm1(-0.0), 0, -0.0);
    check!(expm1(-INF), 0, -1.0);
    check!(ln(0.0), 0, -INF);
    check!(ln(-0.0), 0, -INF);
    check!(ln(-1.0), 0, NAN);
    check!(ln(1.0), 0, 0.0);
    check!(log1p(-1.0), 0, -INF);
    check!(log1p(-0.0), 0, -0.0);
    check!(log1p(-2.0), 0, NAN);
    check!(asinh(-0.0), 0, -0.0);
    check!(asinh(-INF), 0, -INF);
    check!(acosh(1.0), 0, 0.0);
    check!(acosh(0.5), 0, NAN);
    check!(atanh(1.0), 0, INF);
    check!(atanh(-1.0), 0, -INF);
    check!(atanh(-0.0), 0, -0.0);
    check!(sinh(-0.0), 0, -0.0);
    check!(sinh(-INF), 0, -INF);
    check!(cosh(-INF), 0, INF);
    check!(tanh(-INF), 0, -1.0);
    check!(tanh(-0.0), 0, -0.0);
    check!(cbrt(-0.0), 0, -0.0);
    check!(cbrt(-INF), 0, -INF);
    check!(asin(-0.0), 0, -0.0);
    check!(asin(1.0), 0, core::f64::consts::FRAC_PI_2);
    check!(acos(1.0), 0, 0.0);
    check!(acos(-1.0), 0, core::f64::consts::PI);
    check!(atan(-INF), 0, -core::f64::consts::FRAC_PI_2);
    check!(atan(-0.0), 0, -0.0);
    check!(sqrt(-0.0), 0, -0.0);
    check!(sqrt(-1.0), 0, NAN);
    check!(hypot(&[]), 0, 0.0);
    check!(hypot(&[NAN, -INF]), 0, INF);
    check!(hypot(&[3.0, NAN]), 0, NAN);
}

#[test]
fn atan2_quadrants() {
    use core::f64::consts::{FRAC_PI_2, FRAC_PI_4, PI};
    check!(atan2(0.0, -0.0), 0, PI);
    check!(atan2(-0.0, -0.0), 0, -PI);
    check!(atan2(0.0, 0.0), 0, 0.0);
    check!(atan2(-0.0, 0.0), 0, -0.0);
    check!(atan2(-0.0, 5.0), 0, -0.0);
    check!(atan2(0.0, -5.0), 0, PI);
    check!(atan2(5.0, 0.0), 0, FRAC_PI_2);
    check!(atan2(-5.0, -0.0), 0, -FRAC_PI_2);
    check!(atan2(INF, INF), 0, FRAC_PI_4);
    check!(atan2(-INF, -INF), 0, -3.0 * FRAC_PI_4);
    check!(atan2(1.0, -INF), 0, PI);
    check!(atan2(-1.0, INF), 0, -0.0);
    check!(atan2(INF, 1.0), 0, FRAC_PI_2);
    check!(atan2(1.0, 1.0), 0, FRAC_PI_4);
    check!(atan2(1e300, 1e-300), 0, FRAC_PI_2);
    check!(atan2(-1e-300, -1e300), 0, -PI);
}

#[test]
fn ecmascript_exponentiate() {
    check!(pow(NAN, 0.0), 0, 1.0);
    check!(pow(1.0, NAN), 0, NAN);
    check!(pow(1.0, INF), 0, NAN);
    check!(pow(-1.0, -INF), 0, NAN);
    check!(pow(0.5, INF), 0, 0.0);
    check!(pow(0.5, -INF), 0, INF);
    check!(pow(-INF, 3.0), 0, -INF);
    check!(pow(-INF, 2.0), 0, INF);
    check!(pow(-INF, -3.0), 0, -0.0);
    check!(pow(-0.0, 3.0), 0, -0.0);
    check!(pow(-0.0, -3.0), 0, -INF);
    check!(pow(-0.0, -2.0), 0, INF);
    check!(pow(0.0, -0.5), 0, INF);
    check!(pow(-8.0, 1.0 / 3.0), 0, NAN);
    check!(pow(-2.0, 3.0), 0, -8.0);
    check!(pow(2.0, 10.0), 0, 1024.0);
    check!(pow(2.0, -1074.0), 0, 5e-324);
    check!(pow(2.0, 1024.0), 0, INF);
    check!(pow(10.0, 308.0), 0, 1e308);
    check!(pow(10.0, -5.0), 0, 1e-5);
    check!(pow(-3.0, 2.0), 0, 9.0);
    check!(pow(3.0, 37.0), 0, 450_283_905_890_997_363.0);
    check!(pow(1.0 + f64::EPSILON, 1e300), 0, INF);
    check!(pow(-1.0, 1e300), 0, 1.0);
}

#[test]
fn exact_results_are_exact() {
    for i in -30..=30 {
        let p = f64::from(i);
        check!(log2(pow2(i)), i, p);
        check!(cbrt(p * p * p), i, p);
    }
    for i in 0..=22 {
        let p: f64 = alloc::format!("1e{i}").parse().unwrap();
        check!(log10(p), i, f64::from(i));
    }
    check!(cbrt(-27.0), 0, -3.0);
    check!(cbrt(1e-309 * 1e-6), 0, cbrt(1e-315));
    check!(sqrt(2.0), 0, core::f64::consts::SQRT_2);
}

/// The software root (the `no_std` build's) agrees with the IEEE instruction
/// on every class of input.
#[test]
fn soft_sqrt_is_correctly_rounded() {
    let mut g = Gen(0x9e37_79b9_7f4a_7c15);
    for _ in 0..200_000 {
        let x = f64::from_bits(g.next_u64() & !(1u64 << 63));
        assert!(same(soft_sqrt(x), x.sqrt()), "sqrt({x:e})");
    }
    for x in [
        0.0,
        -0.0,
        5e-324,
        1e-310,
        f64::MAX,
        INF,
        -1.0,
        NAN,
        4.0,
        2.0,
    ] {
        assert!(same(soft_sqrt(x), x.sqrt()), "sqrt({x:e})");
    }
}

/// Spot values against a 120-digit decimal reference: each is the correctly
/// rounded result. (They are the cases the platform library in use when this
/// module was written got wrong, or that sit next to a singularity.)
#[test]
fn correctly_rounded_spots() {
    // Math.acosh near 1, from the SpiderMonkey suite's `acosh-approx`.
    check!(
        acosh(1.000_001_430_511_474_6),
        0,
        0.001_691_455_665_129_294_4
    );
    check!(acosh(1.000_001_907_348_632_8), 0, 0.001_953_124_689_559_275);
    check!(acosh(1e308), 0, 709.889_355_822_726);
    check!(asinh(1e-5), 0, 9.999_999_999_833_334e-6);
    check!(atanh(0.999_999_999_999_999_9), 0, 18.714_973_875_118_524);
    check!(log1p(-0.999_999_999_999_999_9), 0, -36.736_800_569_677_1);
    check!(expm1(1e-10), 0, 1.000_000_000_05e-10);
    check!(sin(1e22), 0, -0.852_200_849_767_188_8);
    check!(cos(1e22), 0, 0.523_214_785_395_139);
    check!(tan(1e300), 0, 1.421_448_823_874_724_5);
    check!(sin(f64::MAX), 0, 0.004_961_954_789_184_062);
}

/// Agreement with the host's own library to within a couple of ulps on a
/// broad sample: a sanity net for gross mistakes (the host is not the
/// reference — the decimal spot checks above are).
#[test]
fn near_the_host_library() {
    let mut g = Gen(0x0123_4567_89ab_cdef);
    let near = |name: &str, x: f64, ours: f64, host: f64| {
        if host.is_finite() && host != 0.0 {
            assert!(
                ulps(ours, host) <= 2,
                "{name}({x:e}): ours {ours:e} host {host:e}"
            );
        } else {
            assert!(
                same(ours, host),
                "{name}({x:e}): ours {ours:e} host {host:e}"
            );
        }
    };
    for _ in 0..20_000 {
        let x = g.uniform(-700.0, 700.0);
        near("exp", x, exp(x), x.exp());
        near("sinh", x, sinh(x), x.sinh());
        near("cosh", x, cosh(x), x.cosh());
        let t = g.uniform(-3.0, 3.0);
        near("expm1", t, expm1(t), t.exp_m1());
        near("tanh", t, tanh(t), t.tanh());
        near("atan", t, atan(t), t.atan());
        let w = g.uniform(-1e6, 1e6);
        near("sin", w, sin(w), w.sin());
        near("cos", w, cos(w), w.cos());
        near("tan", w, tan(w), w.tan());
        near("cbrt", w, cbrt(w), w.cbrt());
        let p = exp(g.uniform(-700.0, 700.0));
        near("ln", p, ln(p), p.ln());
        near("log2", p, log2(p), p.log2());
        near("log10", p, log10(p), p.log10());
        near("log1p", p, log1p(p), p.ln_1p());
        near("asinh", p, asinh(p), p.asinh());
        let u = g.uniform(-1.0, 1.0);
        near("asin", u, asin(u), u.asin());
        near("acos", u, acos(u), u.acos());
        near("atan2", u, atan2(u, t), u.atan2(t));
        let b = g.uniform(0.0, 20.0);
        let e = g.uniform(-40.0, 40.0);
        near("pow", b, pow(b, e), b.powf(e));
    }
}

/// `trunc`/`floor`/`ceil`/`round_half_away` are bit-identical to the host's
/// (exact) instructions, and `round_js` to ECMAScript's `Math.round`
/// (`floor(x + 0.5)` evaluated exactly), on special values, every binade's
/// edges and ties, and random bit patterns.
#[test]
fn integer_rounding_is_exact() {
    let js_round_ref = |x: f64| -> f64 {
        if !x.is_finite() || x == 0.0 {
            return x;
        }
        let r = x.floor();
        let r = if x - r >= 0.5 { r + 1.0 } else { r };
        if r == 0.0 && x < 0.0 { -0.0 } else { r }
    };
    let check_all = |x: f64| {
        check!(trunc(x), x, x.trunc());
        check!(floor(x), x, x.floor());
        check!(ceil(x), x, x.ceil());
        check!(round_half_away(x), x, x.round());
        check!(round_js(x), x, js_round_ref(x));
    };
    let mut xs = alloc::vec![
        0.0,
        -0.0,
        INF,
        -INF,
        NAN,
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        0.499_999_999_999_999_94,
        -0.499_999_999_999_999_94,
        4_503_599_627_370_495.5,
        -4_503_599_627_370_495.5,
        4_503_599_627_370_496.0,
        9_007_199_254_740_993.0,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        5e-324,
        -5e-324,
        f64::MAX,
        f64::MIN,
        f64::EPSILON,
        1.0 - f64::EPSILON / 2.0,
        -(1.0 - f64::EPSILON / 2.0),
    ];
    for e in -3..=54 {
        let p = pow2(e);
        for v in [
            p,
            p + 0.5,
            p - 0.5,
            p + 0.25,
            p * (1.0 + f64::EPSILON),
            p * (1.0 - f64::EPSILON / 2.0),
        ] {
            xs.push(v);
            xs.push(-v);
        }
    }
    for &x in &xs {
        check_all(x);
    }
    let mut g = Gen(0x5eed_1234_dead_beef);
    for _ in 0..200_000 {
        check_all(f64::from_bits(g.next_u64()));
        check_all(g.uniform(-1e17, 1e17));
        check_all(g.uniform(-4.0, 4.0));
    }
}
