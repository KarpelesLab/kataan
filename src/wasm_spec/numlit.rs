//! Numeric literals of the text format: integers (decimal/hex, `_`
//! separators, signed or unsigned range) and floats (decimal, hex, `inf`,
//! `nan`, `nan:0x…`), rounded exactly to the target width.

use alloc::string::String;

/// Strips `_` separators, requiring each to sit between two digits of the
/// given radix.
fn digits(s: &str, hex: bool) -> Option<String> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let is_d = |c: u8| {
        if hex {
            c.is_ascii_hexdigit()
        } else {
            c.is_ascii_digit()
        }
    };
    let mut out = String::with_capacity(s.len());
    for (i, &c) in b.iter().enumerate() {
        if c == b'_' {
            if i == 0 || i + 1 == b.len() || !is_d(b[i - 1]) || !is_d(b[i + 1]) {
                return None;
            }
        } else if is_d(c) {
            out.push(c as char);
        } else {
            return None;
        }
    }
    Some(out)
}

fn split_sign(s: &str) -> (bool, bool, &str) {
    match s.as_bytes().first() {
        Some(b'-') => (true, true, &s[1..]),
        Some(b'+') => (false, true, &s[1..]),
        _ => (false, false, s),
    }
}

/// An unsigned magnitude (`num` or `0xhexnum`).
fn magnitude(s: &str) -> Option<u128> {
    if let Some(h) = s.strip_prefix("0x") {
        let d = digits(h, true)?;
        if d.len() > 32 {
            return None;
        }
        u128::from_str_radix(&d, 16).ok()
    } else {
        let d = digits(s, false)?;
        if d.len() > 38 {
            return None;
        }
        d.parse::<u128>().ok()
    }
}

/// Parses an integer literal for an `bits`-wide type: accepts the unsigned
/// range when unsigned, the signed range when signed. Returns the value's bit
/// pattern zero-extended to 64 bits.
pub(crate) fn parse_int(s: &str, bits: u32) -> Result<u64, String> {
    let (neg, signed, body) = split_sign(s);
    let mag = magnitude(body).ok_or_else(|| String::from("unknown operator"))?;
    let umax: u128 = (1u128 << bits) - 1;
    let smax: u128 = 1u128 << (bits - 1);
    let v: u128 = if neg {
        if mag > smax {
            return Err(String::from("constant out of range"));
        }
        (mag.wrapping_neg()) & umax
    } else {
        if mag > umax || (signed && mag >= smax) {
            return Err(String::from("constant out of range"));
        }
        mag
    };
    Ok(v as u64)
}

/// Parses an unsigned 64-bit literal (a memory64's limits and `offset=`).
pub(crate) fn parse_u64(s: &str) -> Result<u64, String> {
    if s.starts_with('+') || s.starts_with('-') {
        return Err(String::from("unknown operator"));
    }
    let m = magnitude(s).ok_or_else(|| String::from("unknown operator"))?;
    u64::try_from(m).map_err(|_| String::from("constant out of range"))
}

/// Parses an unsigned 32-bit literal (an index, `offset=`, `align=`).
pub(crate) fn parse_u32(s: &str) -> Result<u32, String> {
    if s.starts_with('+') || s.starts_with('-') {
        return Err(String::from("unknown operator"));
    }
    let m = magnitude(s).ok_or_else(|| String::from("unknown operator"))?;
    u32::try_from(m).map_err(|_| String::from("constant out of range"))
}

/// Float format parameters: mantissa bits, exponent bits.
#[derive(Clone, Copy)]
struct Fmt {
    mant: u32,
    exp: u32,
}

const F32: Fmt = Fmt { mant: 23, exp: 8 };
const F64: Fmt = Fmt { mant: 52, exp: 11 };

/// Parses an `f32` literal into its bit pattern.
pub(crate) fn parse_f32(s: &str) -> Result<u32, String> {
    parse_float(s, F32).map(|b| b as u32)
}

/// Parses an `f64` literal into its bit pattern.
pub(crate) fn parse_f64(s: &str) -> Result<u64, String> {
    parse_float(s, F64)
}

fn parse_float(s: &str, f: Fmt) -> Result<u64, String> {
    let bad = || String::from("unknown operator");
    let (neg, _, body) = split_sign(s);
    let sign_bit = u64::from(neg) << (f.mant + f.exp);
    let exp_all = ((1u64 << f.exp) - 1) << f.mant;
    if body == "inf" {
        return Ok(sign_bit | exp_all);
    }
    if body == "nan" {
        return Ok(sign_bit | exp_all | (1u64 << (f.mant - 1)));
    }
    if let Some(p) = body.strip_prefix("nan:0x") {
        let d = digits(p, true).ok_or_else(bad)?;
        let payload = u64::from_str_radix(&d, 16).map_err(|_| bad())?;
        if payload == 0 || payload >= (1u64 << f.mant) {
            return Err(String::from("constant out of range"));
        }
        return Ok(sign_bit | exp_all | payload);
    }
    if let Some(h) = body.strip_prefix("0x") {
        return hex_float(h, f).map(|b| b | sign_bit);
    }
    // Decimal: num ('.' frac?)? ([eE] [+-]? num)?
    let (mant, exp) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (ip, fp) = match mant.find('.') {
        Some(i) => (&mant[..i], Some(&mant[i + 1..])),
        None => (mant, None),
    };
    let mut clean = digits(ip, false).ok_or_else(bad)?;
    if let Some(fp) = fp
        && !fp.is_empty()
    {
        clean.push('.');
        clean.push_str(&digits(fp, false).ok_or_else(bad)?);
    }
    if let Some(e) = exp {
        let (en, _, eb) = split_sign(e);
        let ed = digits(eb, false).ok_or_else(bad)?;
        clean.push('e');
        if en {
            clean.push('-');
        }
        clean.push_str(&ed);
    }
    let bits = if f.mant == 23 {
        let v: f32 = clean.parse().map_err(|_| bad())?;
        if v.is_infinite() {
            return Err(String::from("constant out of range"));
        }
        u64::from(v.to_bits())
    } else {
        let v: f64 = clean.parse().map_err(|_| bad())?;
        if v.is_infinite() {
            return Err(String::from("constant out of range"));
        }
        v.to_bits()
    };
    Ok(bits | sign_bit)
}

/// A hex float body (after `0x`): hexnum ('.' hexfrac?)? ([pP] [+-]? num)?,
/// rounded to nearest-even in format `f`. Overflow to infinity is an error.
fn hex_float(h: &str, f: Fmt) -> Result<u64, String> {
    let bad = || String::from("unknown operator");
    let (mant, exp) = match h.find(['p', 'P']) {
        Some(i) => (&h[..i], Some(&h[i + 1..])),
        None => (h, None),
    };
    let (ip, fp) = match mant.find('.') {
        Some(i) => (&mant[..i], &mant[i + 1..]),
        None => (mant, ""),
    };
    let id = digits(ip, true).ok_or_else(bad)?;
    let fd = if fp.is_empty() {
        String::new()
    } else {
        digits(fp, true).ok_or_else(bad)?
    };
    let mut e: i64 = match exp {
        Some(x) => {
            let (en, _, eb) = split_sign(x);
            let d = digits(eb, false).ok_or_else(bad)?;
            // Clamp absurd exponents (they over/underflow regardless).
            let v: i64 = if d.len() > 12 {
                1_000_000_000_000
            } else {
                d.parse().map_err(|_| bad())?
            };
            if en { -v } else { v }
        }
        None => 0,
    };
    let mut acc: u128 = 0;
    let mut sticky = false;
    for c in id.bytes() {
        let d = u128::from((c as char).to_digit(16).unwrap_or(0));
        if acc < (1u128 << 116) {
            acc = acc * 16 + d;
        } else {
            sticky |= d != 0;
            e += 4;
        }
    }
    for c in fd.bytes() {
        let d = u128::from((c as char).to_digit(16).unwrap_or(0));
        if acc < (1u128 << 116) {
            acc = acc * 16 + d;
            e -= 4;
        } else {
            sticky |= d != 0;
        }
    }
    if acc == 0 {
        return Ok(0);
    }
    let bias = (1i64 << (f.exp - 1)) - 1;
    let emin = 1 - bias;
    let nbits = 128 - i64::from(acc.leading_zeros());
    let top = e + nbits - 1;
    let mant_bits = i64::from(f.mant);
    let mut lsb = (top - mant_bits).max(emin - mant_bits);
    let shift = lsb - e;
    let mut m: u128 = if shift <= 0 {
        if -shift >= 128 {
            return Err(String::from("constant out of range"));
        }
        acc << (-shift)
    } else if shift >= 128 {
        0
    } else {
        let q = acc >> shift;
        let r = acc & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        if r > half || (r == half && (sticky || q & 1 == 1)) {
            q + 1
        } else {
            q
        }
    };
    if m >> (f.mant + 1) != 0 {
        m >>= 1;
        lsb += 1;
    }
    let hidden = 1u128 << f.mant;
    let bits = if m >= hidden {
        let biased = lsb + mant_bits + bias;
        if biased >= (1i64 << f.exp) - 1 {
            return Err(String::from("constant out of range"));
        }
        ((biased as u64) << f.mant) | ((m - hidden) as u64)
    } else {
        m as u64
    };
    Ok(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints() {
        assert_eq!(parse_int("0xffff_ffff", 32), Ok(0xffff_ffff));
        assert_eq!(parse_int("-0x8000_0000", 32), Ok(0x8000_0000));
        assert!(parse_int("0x1_0000_0000", 32).is_err());
        assert!(parse_int("-0x8000_0001", 32).is_err());
        assert!(parse_int("1__0", 32).is_err());
        assert!(parse_int("_1", 32).is_err());
    }

    #[test]
    fn floats() {
        assert_eq!(parse_f32("0x1p-149"), Ok(1));
        assert_eq!(parse_f32("0x1.fffffep127"), Ok(0x7f7f_ffff));
        assert!(parse_f32("0x1.ffffffp127").is_err());
        assert_eq!(parse_f32("0x1.fffffefffffffffp127"), Ok(0x7f7f_ffff));
        assert_eq!(parse_f64("0x1p-1074"), Ok(1));
        assert_eq!(parse_f32("-0x0p0"), Ok(0x8000_0000));
        assert_eq!(parse_f32("nan:0x200000"), Ok(0x7fa0_0000));
        assert_eq!(parse_f64("1e308"), Ok(1e308f64.to_bits()));
        assert!(parse_f64("1e309").is_err());
        assert_eq!(parse_f32("0x1.000002p0"), Ok(0x3f80_0001));
        // ties-to-even at the f32 boundary
        assert_eq!(parse_f32("0x1.000001p0"), Ok(0x3f80_0000));
        assert_eq!(parse_f32("0x1.000003p0"), Ok(0x3f80_0002));
    }
}
