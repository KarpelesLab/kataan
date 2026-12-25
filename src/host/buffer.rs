//! `Buffer` and the rest of `node:buffer` (ROADMAP §4.5), with Node 22's
//! encodings, argument checks and error codes.
//!
//! `Buffer` is a plain host constructor whose `prototype` inherits from
//! `Uint8Array.prototype`; every instance is a genuine byte-backed
//! `Uint8Array` whose `[[Prototype]]` is `Buffer.prototype` (made directly,
//! without a JS-level `Reflect.construct`), so index access, `.length` and
//! `instanceof Uint8Array` all work and the Buffer methods live once on the
//! prototype.
//!
//! Encodings: `utf8` / `utf-8`, `utf16le` / `utf-16le` / `ucs2` / `ucs-2`,
//! `latin1` / `binary`, `ascii`, `base64`, `base64url`, `hex` (any letter
//! case). Strings are read as WTF-8 straight from the engine's string store,
//! so `utf16le` / `latin1` see the real UTF-16 code units (a lone surrogate
//! included) and `utf8` turns a lone surrogate into U+FFFD as Node does.
//!
//! `node:buffer`'s other exports (`transcode`, `isUtf8`, `isAscii`, the
//! limits, `SlowBuffer`) are built here too ([`MODULE_KEY`]).

use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

type R = Result<NanBox, NanBox>;

/// `buffer.kMaxLength` (Node 22 on a 64-bit host).
pub(crate) const K_MAX_LENGTH: f64 = 9_007_199_254_740_991.0;
/// `buffer.kStringMaxLength`.
const K_STRING_MAX_LENGTH: f64 = 536_870_888.0;
/// The global object's internal slot holding `Buffer.prototype`.
const PROTO_KEY: &str = "\u{0}BufferProto";
/// The global object's internal slot holding the `node:buffer` extras
/// (`transcode`, `isUtf8`, ...), read by the module loader.
pub(crate) const MODULE_KEY: &str = "\u{0}bufferModule";
/// The global object's internal slot holding the built-in
/// `Buffer.prototype.inspect`.
const INSPECT_KEY: &str = "\u{0}BufferInspect";
/// The global object's internal slot holding `buffer.INSPECT_MAX_BYTES`.
const MAX_KEY: &str = "\u{0}BufferInspectMax";
/// `Buffer.prototype`'s brand for `Buffer.isBuffer`.
const BRAND: &str = "\u{0}isBuffer";

// ===========================================================================
// encodings
// ===========================================================================

/// A `Buffer` encoding.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Enc {
    Utf8,
    Utf16le,
    Latin1,
    Ascii,
    Base64,
    Base64Url,
    Hex,
}

impl Enc {
    /// An encoding name, any letter case (`""` is not one).
    pub(crate) fn parse(s: &str) -> Option<Enc> {
        let exact = match s {
            "utf8" | "utf-8" => Some(Enc::Utf8),
            "hex" => Some(Enc::Hex),
            "base64" => Some(Enc::Base64),
            "latin1" | "binary" => Some(Enc::Latin1),
            "ascii" => Some(Enc::Ascii),
            "ucs2" | "ucs-2" | "utf16le" | "utf-16le" => Some(Enc::Utf16le),
            "base64url" => Some(Enc::Base64Url),
            _ => None,
        };
        if exact.is_some() || s.len() > 9 || s.is_empty() {
            return exact;
        }
        let l = s.to_ascii_lowercase();
        if l == s {
            return None;
        }
        Enc::parse(&l)
    }
}

/// Whether the WTF-8 bytes hold a surrogate code point (`ED A0..BF ..`).
pub(crate) fn has_surrogate(b: &[u8]) -> bool {
    let mut i = 0;
    while let Some(p) = b[i..].iter().position(|&c| c == 0xED) {
        let at = i + p;
        if b.get(at + 1).is_some_and(|&c| c >= 0xA0) {
            return true;
        }
        i = at + 1;
    }
    false
}

/// WTF-8 → UTF-8, a lone surrogate becoming U+FFFD (`EF BF BD`).
pub(crate) fn wtf8_to_utf8(b: &[u8]) -> Vec<u8> {
    if !has_surrogate(b) {
        return b.to_vec();
    }
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0xED && b.get(i + 1).is_some_and(|&c| c >= 0xA0) {
            out.extend_from_slice(&[0xEF, 0xBF, 0xBD]);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Calls `f` with each UTF-16 code unit of the WTF-8 bytes `b`.
fn for_each_unit(b: &[u8], mut f: impl FnMut(u16)) {
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c < 0x80 {
            f(u16::from(c));
            i += 1;
        } else if c < 0xE0 {
            let cp =
                (u32::from(c & 0x1F) << 6) | u32::from(b.get(i + 1).copied().unwrap_or(0) & 0x3F);
            f(cp as u16);
            i += 2;
        } else if c < 0xF0 {
            let cp = (u32::from(c & 0x0F) << 12)
                | (u32::from(b.get(i + 1).copied().unwrap_or(0) & 0x3F) << 6)
                | u32::from(b.get(i + 2).copied().unwrap_or(0) & 0x3F);
            f(cp as u16);
            i += 3;
        } else {
            let cp = (u32::from(c & 0x07) << 18)
                | (u32::from(b.get(i + 1).copied().unwrap_or(0) & 0x3F) << 12)
                | (u32::from(b.get(i + 2).copied().unwrap_or(0) & 0x3F) << 6)
                | u32::from(b.get(i + 3).copied().unwrap_or(0) & 0x3F);
            let v = cp.wrapping_sub(0x10000);
            f((0xD800 + (v >> 10)) as u16);
            f((0xDC00 + (v & 0x3FF)) as u16);
            i += 4;
        }
    }
}

pub(crate) fn hexval(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Hex digit pairs up to the first invalid one (an odd last digit is
/// dropped).
fn hex_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 2);
    for &[a, b] in s.as_chunks::<2>().0 {
        match (hexval(a), hexval(b)) {
            (Some(h), Some(l)) => out.push((h << 4) | l),
            _ => break,
        }
    }
    out
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Lower-case hex of `bytes` (ASCII).
pub(crate) fn hex_encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)]);
        out.push(HEX[usize::from(b & 15)]);
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64 (padded) or base64url (unpadded) of `data` (ASCII).
pub(crate) fn b64_encode(data: &[u8], url: bool) -> Vec<u8> {
    let alpha = if url { B64URL } else { B64 };
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    let (whole, rest) = data.as_chunks::<3>();
    for &[c0, c1, c2] in whole {
        let n = (u32::from(c0) << 16) | (u32::from(c1) << 8) | u32::from(c2);
        out.extend_from_slice(&[
            alpha[(n >> 18) as usize & 63],
            alpha[(n >> 12) as usize & 63],
            alpha[(n >> 6) as usize & 63],
            alpha[n as usize & 63],
        ]);
    }
    if !rest.is_empty() {
        let b1 = rest.get(1).copied().unwrap_or(0);
        let n = (u32::from(rest[0]) << 16) | (u32::from(b1) << 8);
        out.push(alpha[(n >> 18) as usize & 63]);
        out.push(alpha[(n >> 12) as usize & 63]);
        if rest.len() == 2 {
            out.push(alpha[(n >> 6) as usize & 63]);
        } else if !url {
            out.push(b'=');
        }
        if !url {
            out.push(b'=');
        }
    }
    out
}

/// Decode table: a sextet, `PAD` for `=`, `SKIP` for anything else. Both
/// alphabets decode under either name, as in Node.
const SKIP: u8 = 0xFF;
const PAD: u8 = 0xFE;
const B64_DEC: [u8; 256] = {
    let mut t = [SKIP; 256];
    let mut i = 0;
    while i < 64 {
        t[B64[i] as usize] = i as u8;
        t[B64URL[i] as usize] = i as u8;
        i += 1;
    }
    t[b'=' as usize] = PAD;
    t
};

/// Node's forgiving base64: characters outside the alphabets are skipped,
/// decoding stops at the first `=`, and a trailing lone sextet is dropped.
fn b64_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 2);
    let mut acc: u32 = 0;
    let mut n = 0;
    for &c in s {
        let v = B64_DEC[usize::from(c)];
        if v == PAD {
            break;
        }
        if v == SKIP {
            continue;
        }
        acc = (acc << 6) | u32::from(v);
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
        }
    }
    match n {
        2 => out.push((acc >> 4) as u8),
        3 => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]),
        _ => {}
    }
    out
}

/// [`encode_str`] of a string whose UTF-16 length `units` is known.
fn encode_str_units(s: &[u8], enc: Enc, units: usize) -> Vec<u8> {
    match enc {
        Enc::Utf16le => wtf8_to_utf16le(s, Some(units)),
        _ => encode_str(s, enc),
    }
}

/// The bytes of the string (WTF-8 `s`) under `enc`.
pub(crate) fn encode_str(s: &[u8], enc: Enc) -> Vec<u8> {
    match enc {
        Enc::Utf8 => wtf8_to_utf8(s),
        Enc::Utf16le => wtf8_to_utf16le(s, None),
        Enc::Latin1 | Enc::Ascii => {
            if s.is_ascii() {
                return s.to_vec();
            }
            let mut out = Vec::with_capacity(s.len());
            for_each_unit(s, |u| out.push(u as u8));
            out
        }
        Enc::Hex => hex_decode(s),
        Enc::Base64 | Enc::Base64Url => b64_decode(s),
    }
}

/// Whether the UTF-16 unit `u` takes three bytes in WTF-8 and is no
/// surrogate (U+0800..U+D7FF, U+E000..U+FFFF: most of the BMP, CJK
/// included).
#[inline]
fn three_byte_unit(u: u16) -> bool {
    u >= 0x800 && !(0xD800..0xE000).contains(&u)
}

/// WTF-8 → UTF-16LE bytes, of `units` UTF-16 units when known. The output
/// is reserved once at its exact size (else counted: one unit per byte
/// that is not a continuation, two for a 4-byte sequence) and never
/// zeroed. The input is walked in 32-byte windows: an all-ASCII one starts
/// a bulk run (eight bytes a step, one exact-length extend); otherwise
/// the window goes one sequence at a time, with a long run of 3-byte
/// sequences (most of the BMP, CJK included) converted in bulk too. (No
/// per-character lookahead: on text that changes class every few
/// characters it costs more in mispredicted branches than it saves.)
fn wtf8_to_utf16le(s: &[u8], units: Option<usize>) -> Vec<u8> {
    // (Counted in blocks with a narrow sum, which vectorizes.)
    let units = units.unwrap_or_else(|| {
        s.chunks(4096)
            .map(|c| {
                usize::from(c.iter().fold(0u16, |a, &b| {
                    a + u16::from((b as i8) >= -64) + u16::from(b >= 0xF0)
                }))
            })
            .sum()
    });
    let ascii = |q: &[u8]| q.iter().fold(0u8, |a, &b| a | b) < 0x80;
    let mut out: Vec<u8> = Vec::with_capacity(units * 2);
    let mut i = 0;
    while i < s.len() {
        let end = (i + 32).min(s.len());
        if end - i == 32 && ascii(&s[i..end]) {
            let mut e = end;
            while s.get(e..e + 8).is_some_and(ascii) {
                e += 8;
            }
            out.extend(s[i..e].iter().flat_map(|&b| [b, 0]));
            i = e;
            continue;
        }
        let at = |k: usize| u16::from(s.get(k).copied().unwrap_or(0) & 0x3F);
        while i < end {
            let c = s[i];
            if c < 0x80 {
                out.extend_from_slice(&[c, 0]);
                i += 1;
            } else if c < 0xE0 {
                out.extend_from_slice(&((u16::from(c & 0x1F) << 6) | at(i + 1)).to_le_bytes());
                i += 2;
            } else if c < 0xF0 {
                // (WTF-8 keeps a lone surrogate as its 3-byte form, which
                // is its unit.)
                if s.get(i + 21).is_some_and(|&b| b & 0xF0 == 0xE0) {
                    // Likely a long run (the eighth sequence is one too).
                    let (seqs, _) = s[i..].as_chunks::<3>();
                    let k = seqs.iter().take_while(|q| q[0] & 0xF0 == 0xE0).count();
                    out.extend(seqs[..k].iter().flat_map(|q| {
                        let u = (u16::from(q[0] & 0x0F) << 12)
                            | (u16::from(q[1] & 0x3F) << 6)
                            | u16::from(q[2] & 0x3F);
                        u.to_le_bytes()
                    }));
                    i += 3 * k;
                    break;
                }
                out.extend_from_slice(
                    &((u16::from(c & 0x0F) << 12) | (at(i + 1) << 6) | at(i + 2)).to_le_bytes(),
                );
                i += 3;
            } else {
                let (cp, n) = crate::wtf8::decode_code_point(s, i);
                i += n.max(1);
                let v = cp.wrapping_sub(0x1_0000);
                out.extend_from_slice(&((0xD800 | (v >> 10)) as u16).to_le_bytes());
                out.extend_from_slice(&((0xDC00 | (v & 0x3FF)) as u16).to_le_bytes());
            }
        }
    }
    out
}

/// UTF-16LE bytes (an odd last byte ignored) → WTF-8 (a pair combines; a
/// lone surrogate stays), with the number of UTF-16 code units. The output
/// is reserved for the worst case (3 bytes a unit) but never zeroed, and
/// filled a block at a time: four ASCII units, or eight 3-byte units (most
/// of the BMP, CJK included), checked and converted together; anything
/// else one unit (or pair) at a time.
fn utf16le_to_wtf8(b: &[u8]) -> (Vec<u8>, usize) {
    let (units, _) = b.as_chunks::<2>();
    let n = units.len();
    let mut out = Vec::with_capacity(n * 3);
    let mut i = 0;
    while let Some(&unit) = units.get(i) {
        let u = u16::from_le_bytes(unit);
        if u < 0x80 {
            while let Some(q) = b.get(2 * i..2 * i + 8) {
                let w = u64::from_le_bytes([q[0], q[1], q[2], q[3], q[4], q[5], q[6], q[7]]);
                if w & 0xFF80_FF80_FF80_FF80 != 0 {
                    break;
                }
                out.extend_from_slice(&[q[0], q[2], q[4], q[6]]);
                i += 4;
            }
            while let Some(&[lo, 0]) = units.get(i)
                && lo < 0x80
            {
                out.push(lo);
                i += 1;
            }
            continue;
        }
        if three_byte_unit(u) {
            // (Blocks only when the run likely lasts: its eighth unit is
            // one too.)
            while let Some(blk) = units
                .get(i..i + 8)
                .filter(|b| three_byte_unit(u16::from_le_bytes(b[7])))
            {
                let mut d = [0u8; 24];
                let mut ok = true;
                for (d, &[lo, hi]) in d.as_chunks_mut::<3>().0.iter_mut().zip(blk) {
                    let u = u16::from_le_bytes([lo, hi]);
                    ok &= three_byte_unit(u);
                    d[0] = 0xE0 | (u >> 12) as u8;
                    d[1] = 0x80 | ((u >> 6) & 0x3F) as u8;
                    d[2] = 0x80 | (u & 0x3F) as u8;
                }
                if !ok {
                    break;
                }
                out.extend_from_slice(&d);
                i += 8;
            }
            while let Some(&unit) = units.get(i) {
                let u = u16::from_le_bytes(unit);
                if !three_byte_unit(u) {
                    break;
                }
                out.extend_from_slice(&[
                    0xE0 | (u >> 12) as u8,
                    0x80 | ((u >> 6) & 0x3F) as u8,
                    0x80 | (u & 0x3F) as u8,
                ]);
                i += 1;
            }
            continue;
        }
        let u = u32::from(u);
        i += 1;
        if u < 0x800 {
            out.extend_from_slice(&[0xC0 | (u >> 6) as u8, 0x80 | (u & 0x3F) as u8]);
        } else if u < 0xDC00
            && let Some(&next) = units.get(i)
            && (0xDC00..0xE000).contains(&u16::from_le_bytes(next))
        {
            // A surrogate pair: 4 bytes for its 2 units.
            i += 1;
            let cp =
                0x10000 + ((u - 0xD800) << 10) + (u32::from(u16::from_le_bytes(next)) - 0xDC00);
            out.extend_from_slice(&[
                0xF0 | (cp >> 18) as u8,
                0x80 | ((cp >> 12) & 0x3F) as u8,
                0x80 | ((cp >> 6) & 0x3F) as u8,
                0x80 | (cp & 0x3F) as u8,
            ]);
        } else {
            // A lone surrogate, kept (3 bytes).
            out.extend_from_slice(&[
                0xE0 | (u >> 12) as u8,
                0x80 | ((u >> 6) & 0x3F) as u8,
                0x80 | (u & 0x3F) as u8,
            ]);
        }
    }
    (out, n)
}

/// Flattens the string `v` in place when it is a large rope (a slice or a
/// concatenation), so the encoders read its bytes without copying them out
/// on every call (unobservable: the string keeps its value).
fn flatten_big(cx: &mut Ctx<'_>, v: NanBox) {
    let Some(h) = v.as_handle().map(crate::heap::Handle::from_raw) else {
        return;
    };
    let realm = cx.interp_mut().realm_mut();
    if realm.is_string_handle(h)
        && realm
            .string_rope(h)
            .is_some_and(|r| r.as_leaf_bytes().is_none() && r.utf16_len() >= BIG_STRING)
    {
        realm.flatten_string(h);
    }
}

/// Strings at least this long (in bytes) count as external memory.
const BIG_STRING: usize = 16 * 1024;

/// Reports a decoded string of `len` bytes to the collector when it is
/// large: string storage lives outside the object heap, so a loop decoding
/// big buffers would otherwise grow the process (and fault in fresh pages
/// for every result) long before the object-count trigger runs a
/// collection. The estimate is dropped at the next full collection's
/// recount, which counts byte stores only.
fn note_big_string(cx: &mut Ctx<'_>, len: usize) {
    if len >= BIG_STRING {
        cx.interp_mut()
            .realm_mut()
            .adjust_external_memory(len as isize);
    }
}

/// The JS string of `bytes` decoded under `enc`.
pub(crate) fn decode_to_js(cx: &mut Ctx<'_>, bytes: &[u8], enc: Enc) -> NanBox {
    note_big_string(cx, bytes.len());
    match enc {
        Enc::Utf8 => {
            if bytes.is_ascii() {
                return cx.string_from_ascii(bytes);
            }
            match core::str::from_utf8(bytes) {
                Ok(_) => cx.string_from_wtf8(bytes.to_vec()),
                Err(_) => {
                    let s = String::from_utf8_lossy(bytes).into_owned();
                    cx.string_from_wtf8(s.into_bytes())
                }
            }
        }
        Enc::Utf16le => {
            let (s, units) = utf16le_to_wtf8(bytes);
            cx.string_from_wtf8_units(s, units)
        }
        Enc::Latin1 => {
            if bytes.is_ascii() {
                return cx.string_from_ascii(bytes);
            }
            let mut out = Vec::with_capacity(bytes.len() * 2);
            for &b in bytes {
                if b < 0x80 {
                    out.push(b);
                } else {
                    out.extend_from_slice(&[0xC0 | (b >> 6), 0x80 | (b & 0x3F)]);
                }
            }
            cx.string_from_wtf8(out)
        }
        Enc::Ascii => {
            if bytes.is_ascii() {
                return cx.string_from_ascii(bytes);
            }
            let v: Vec<u8> = bytes.iter().map(|b| b & 0x7F).collect();
            cx.string_from_ascii(&v)
        }
        Enc::Hex => {
            let v = hex_encode(bytes);
            cx.string_from_ascii(&v)
        }
        Enc::Base64 | Enc::Base64Url => {
            let v = b64_encode(bytes, enc == Enc::Base64Url);
            cx.string_from_ascii(&v)
        }
    }
}

/// How many of the encoded bytes `b` a `write()` of at most `max` bytes
/// stores: whole characters only for `utf8` / `utf16le`.
fn write_cut(b: &[u8], max: usize, enc: Enc) -> usize {
    let mut n = b.len().min(max);
    match enc {
        Enc::Utf8 => {
            while n > 0 && n < b.len() && (b[n] & 0xC0) == 0x80 {
                n -= 1;
            }
        }
        Enc::Utf16le => n &= !1,
        _ => {}
    }
    n
}

// ===========================================================================
// errors
// ===========================================================================

#[derive(Clone, Copy)]
enum Kind {
    Error,
    Type,
    Range,
}

fn coded(cx: &mut Ctx<'_>, kind: Kind, code: &str, msg: &str) -> NanBox {
    let e = match kind {
        Kind::Error => cx.error(msg),
        Kind::Type => cx.type_error(msg),
        Kind::Range => cx.range_error(msg),
    };
    let c = cx.string(code);
    cx.set(e, "code", c);
    e
}

/// JS `ToString` of a number.
fn num_str(cx: &mut Ctx<'_>, n: f64) -> String {
    cx.to_string(NanBox::number(n)).unwrap_or_default()
}

/// `1_234_567`-style grouping of a decimal integer string.
fn separated(s: &str) -> String {
    let (sign, digits) = s.strip_prefix('-').map_or(("", s), |d| ("-", d));
    let mut out = String::new();
    let lead = digits.len() % 3;
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (i + 3 - lead) % 3 == 0 {
            out.push('_');
        }
        out.push(ch);
    }
    format!("{sign}{out}")
}

/// How Node's `ERR_INVALID_ARG_TYPE` shows the received value.
fn received(cx: &mut Ctx<'_>, v: NanBox) -> String {
    match cx.type_of(v) {
        "undefined" => "Received undefined".into(),
        "object" if v.is_null() => "Received null".into(),
        "function" => {
            let n = cx
                .get(v, "name")
                .ok()
                .and_then(|n| cx.to_string(n).ok())
                .unwrap_or_default();
            if n.is_empty() {
                "Received function ".into()
            } else {
                format!("Received function {n}")
            }
        }
        "object" => {
            let name = cx
                .get(v, "constructor")
                .ok()
                .filter(|c| cx.is_callable(*c))
                .and_then(|c| cx.get(c, "name").ok())
                .and_then(|n| cx.to_string(n).ok())
                .unwrap_or_default();
            if name.is_empty() {
                "Received [Object: null prototype] {}".into()
            } else {
                format!("Received an instance of {name}")
            }
        }
        "string" => {
            let units: Vec<u16> = {
                let mut u = Vec::new();
                cx.with_string_wtf8(v, |b| for_each_unit(b, |x| u.push(x)));
                u
            };
            let shown = if units.len() > 28 {
                let mut s = String::from_utf16_lossy(&units[..25]);
                s.push_str("...");
                s
            } else {
                String::from_utf16_lossy(&units)
            };
            if shown.contains('\'') && !shown.contains('"') {
                format!("Received type string (\"{shown}\")")
            } else {
                format!("Received type string ('{}')", shown.replace('\'', "\\'"))
            }
        }
        "number" => {
            let n = v.as_number().unwrap_or(f64::NAN);
            let s = if n == 0.0 && n.is_sign_negative() {
                "-0".into()
            } else {
                num_str(cx, n)
            };
            format!("Received type number ({s})")
        }
        "bigint" => {
            let s = cx.to_string(v).unwrap_or_default();
            format!("Received type bigint ({s}n)")
        }
        "boolean" => format!("Received type boolean ({})", cx.to_boolean(v)),
        "symbol" => {
            let d = v
                .as_handle()
                .and_then(|h| {
                    cx.interp_mut()
                        .realm()
                        .symbol_descriptive_wtf8(crate::heap::Handle::from_raw(h))
                })
                .unwrap_or_default();
            format!("Received type symbol ({})", String::from_utf8_lossy(&d))
        }
        t => format!("Received type {t}"),
    }
}

/// `ERR_INVALID_ARG_TYPE`: `The "<name>" argument must be <expected>.`
pub(crate) fn arg_type(cx: &mut Ctx<'_>, name: &str, expected: &str, v: NanBox) -> NanBox {
    let r = received(cx, v);
    let msg = format!("The \"{name}\" argument must be {expected}. {r}");
    coded(cx, Kind::Type, "ERR_INVALID_ARG_TYPE", &msg)
}

/// How Node's `ERR_OUT_OF_RANGE` shows a received number / BigInt.
fn received_num(cx: &mut Ctx<'_>, v: NanBox) -> String {
    if cx.type_of(v) == "bigint" {
        let s = cx.to_string(v).unwrap_or_default();
        let big = match cx.bigint_i128(v) {
            Some(Some(n)) => n.unsigned_abs() > 1u128 << 32,
            _ => true,
        };
        return if big {
            format!("{}n", separated(&s))
        } else {
            format!("{s}n")
        };
    }
    match v.as_number() {
        Some(n) => {
            if n.is_finite() && n.fract() == 0.0 && n.abs() > 4_294_967_296.0 {
                separated(&num_str(cx, n))
            } else if n == 0.0 && n.is_sign_negative() {
                "-0".into()
            } else {
                num_str(cx, n)
            }
        }
        None => cx.to_string(v).unwrap_or_default(),
    }
}

fn out_of_range(cx: &mut Ctx<'_>, name: &str, range: &str, v: NanBox) -> NanBox {
    let r = received_num(cx, v);
    let msg = format!("The value of \"{name}\" is out of range. It must be {range}. Received {r}");
    coded(cx, Kind::Range, "ERR_OUT_OF_RANGE", &msg)
}

fn unknown_encoding(cx: &mut Ctx<'_>, name: &str) -> NanBox {
    coded(
        cx,
        Kind::Type,
        "ERR_UNKNOWN_ENCODING",
        &format!("Unknown encoding: {name}"),
    )
}

fn oob(cx: &mut Ctx<'_>, name: Option<&str>) -> NanBox {
    let msg = match name {
        Some(n) => format!("\"{n}\" is outside of buffer bounds"),
        None => "Attempt to access memory outside buffer bounds".into(),
    };
    coded(cx, Kind::Range, "ERR_BUFFER_OUT_OF_BOUNDS", &msg)
}

// ===========================================================================
// argument helpers
// ===========================================================================

#[inline]
fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn is_string(cx: &Ctx<'_>, v: NanBox) -> bool {
    cx.type_of(v) == "string"
}

/// `typeof v === "number"`'s value.
fn number_of(v: NanBox) -> Option<f64> {
    v.as_number()
}

/// Node's `normalizeEncoding`: `undefined` / `null` / `""` are UTF-8, an
/// unknown name (or a non-string) is `None`.
fn normalize_encoding(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Enc>, NanBox> {
    if v.is_undefined() || v.is_null() {
        return Ok(Some(Enc::Utf8));
    }
    if !is_string(cx, v) {
        return Ok(None);
    }
    let s = cx.to_string(v)?;
    if s.is_empty() {
        return Ok(Some(Enc::Utf8));
    }
    Ok(Enc::parse(&s))
}

/// Node's `getEncodingOps` for an explicitly given encoding: the name as a
/// string, or `ERR_UNKNOWN_ENCODING`.
fn encoding_ops(cx: &mut Ctx<'_>, v: NanBox) -> Result<Enc, NanBox> {
    let s = cx.to_string(v)?;
    Enc::parse(&s).ok_or_else(|| unknown_encoding(cx, &s))
}

/// Node's `validateOffset(value, name, min, max)`.
fn validate_offset(
    cx: &mut Ctx<'_>,
    v: NanBox,
    name: &str,
    min: f64,
    max: f64,
) -> Result<f64, NanBox> {
    let Some(n) = number_of(v) else {
        return Err(arg_type(cx, name, "of type number", v));
    };
    if n.fract() != 0.0 || !n.is_finite() {
        return Err(out_of_range(cx, name, "an integer", v));
    }
    if n < min || n > max {
        let range = format!(">= {} && <= {}", num_str(cx, min), num_str(cx, max));
        return Err(out_of_range(cx, name, &range, v));
    }
    Ok(n)
}

/// JS `ToUint8`.
fn to_uint8(n: f64) -> u8 {
    if !n.is_finite() {
        return 0;
    }
    (n.trunc().rem_euclid(256.0)) as u8
}

/// JS `ToUint32`.
fn to_uint32(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    (n.trunc().rem_euclid(4_294_967_296.0)) as u32
}

/// Whether `v` is a `Uint8Array` (a `Buffer` included).
fn is_uint8_array(cx: &Ctx<'_>, v: NanBox) -> bool {
    cx.typed_array_info(v).is_some_and(|(k, _)| k == 1)
}

/// The byte length of `this` (a `Uint8Array`), or a `TypeError`.
fn this_len(cx: &mut Ctx<'_>, this: NanBox) -> Result<usize, NanBox> {
    match cx.byte_length(this) {
        Some(n) if cx.typed_array_info(this).is_some() => Ok(n),
        _ => Err(coded(
            cx,
            Kind::Type,
            "ERR_INVALID_ARG_TYPE",
            "argument must be a buffer",
        )),
    }
}

// ===========================================================================
// construction
// ===========================================================================

/// `Buffer.prototype` (stashed on the global object at install).
pub(crate) fn buffer_proto(cx: &Ctx<'_>) -> NanBox {
    let g = cx.global();
    cx.hidden_get(g, PROTO_KEY)
        .unwrap_or_else(NanBox::undefined)
}

/// A fresh `Buffer` whose store is `bytes` itself (moved, not copied).
pub(crate) fn make_buffer(cx: &mut Ctx<'_>, bytes: Vec<u8>) -> R {
    let p = buffer_proto(cx);
    Ok(cx.new_uint8_array_with_proto(bytes, p))
}

/// A `Buffer` viewing `[off, off + len)` of `buffer`'s memory.
fn make_view(cx: &mut Ctx<'_>, buffer: NanBox, off: usize, len: usize) -> R {
    let p = buffer_proto(cx);
    match cx.uint8_view_with_proto(buffer, off, len, p) {
        Some(v) => Ok(v),
        None => Err(cx.type_error("cannot create a Buffer view")),
    }
}

/// A zeroed byte vector of `n` bytes, or the allocation `RangeError`.
fn zeroed(cx: &mut Ctx<'_>, n: usize) -> Result<Vec<u8>, NanBox> {
    let mut v = Vec::new();
    if v.try_reserve_exact(n).is_err() {
        return Err(cx.range_error("Array buffer allocation failed"));
    }
    v.resize(n, 0);
    Ok(v)
}

// ---------------------------------------------------------------------------
// the allocation pool
// ---------------------------------------------------------------------------
//
// As Node's: `allocUnsafe` (and `concat`, `from(string)`, `from(arrayLike)`,
// `copyBytesFrom`) carve a small buffer out of a shared `ArrayBuffer` of
// `Buffer.poolSize` bytes (read when a pool is made), so `buf.buffer` is the
// pool and `buf.byteOffset` where the slice starts; the next slice starts at
// the following multiple of 8, and a request that does not fit makes a new
// pool. A size of `Buffer.poolSize >>> 1` or more gets its own memory. The
// pool is zero-filled when made and no byte of it is handed out twice, so an
// `allocUnsafe` slice reads zeros unless the program wrote to the pool itself.

/// The pool's state, shared by the functions that slice it.
#[derive(Default)]
struct PoolState {
    /// The persistent slot of the pool's `ArrayBuffer`, its size and the
    /// next free offset.
    buf: Option<u32>,
    size: usize,
    off: usize,
    /// The persistent slots of `Buffer` (whose `poolSize` is read) and of
    /// `Object.prototype.valueOf` (which `Buffer.from` need not call).
    ctor: Option<u32>,
    value_of: Option<u32>,
}

type Pool = Rc<RefCell<PoolState>>;

/// `Buffer.poolSize` as a number (a plain, writable property).
fn pool_size(cx: &mut Ctx<'_>, pool: &Pool) -> Result<f64, NanBox> {
    let Some(slot) = pool.borrow().ctor else {
        return Ok(8192.0);
    };
    let c = cx.persistent(slot);
    let data = c.as_handle().and_then(|h| {
        let realm = cx.interp_mut().realm();
        let h = crate::heap::Handle::from_raw(h);
        if realm.accessor(h, "poolSize").is_some() {
            None
        } else {
            realm.get_property(h, "poolSize")
        }
    });
    let v = match data {
        Some(v) => v,
        None => cx.get(c, "poolSize")?,
    };
    match v.as_number() {
        Some(n) => Ok(n),
        None => cx.to_number(v),
    }
}

/// `Buffer.poolSize >>> 1`: requests below it come from the pool.
fn pool_half(cx: &mut Ctx<'_>, pool: &Pool) -> Result<usize, NanBox> {
    Ok((to_uint32(pool_size(cx, pool)?) >> 1) as usize)
}

/// Makes a new pool of `Buffer.poolSize` bytes: its `ArrayBuffer`.
fn new_pool(cx: &mut Ctx<'_>, pool: &Pool) -> R {
    let n = pool_size(cx, pool)?;
    let n = if n.is_nan() { 0.0 } else { n.trunc() };
    if !(0.0..=K_MAX_LENGTH).contains(&n) {
        let s = num_str(cx, n);
        return Err(cx.range_error(&format!("Invalid typed array length: {s}")));
    }
    let bytes = zeroed(cx, n as usize)?;
    let ab = cx.new_array_buffer(bytes);
    let slot = cx.persist(ab);
    let old = pool.borrow_mut().buf.replace(slot);
    if let Some(old) = old {
        cx.release_persistent(old);
    }
    let mut p = pool.borrow_mut();
    p.size = n as usize;
    p.off = 0;
    Ok(ab)
}

/// A `Buffer` of `len` bytes sliced from the pool, which is replaced first
/// when fewer than `need` bytes are left in it.
fn pool_slice(cx: &mut Ctx<'_>, pool: &Pool, len: usize, need: usize) -> R {
    let (buf, size, off) = {
        let p = pool.borrow();
        (p.buf, p.size, p.off)
    };
    let ab = match buf {
        Some(slot) if need <= size.saturating_sub(off) => cx.persistent(slot),
        _ => new_pool(cx, pool)?,
    };
    let off = pool.borrow().off;
    let view = match make_view(cx, ab, off, len) {
        Ok(v) => v,
        // (The pool's memory was taken away, by a transfer: a new one.)
        Err(_) => {
            let ab = new_pool(cx, pool)?;
            make_view(cx, ab, 0, len)?
        }
    };
    let mut p = pool.borrow_mut();
    let mut next = p.off + len;
    if next & 7 != 0 {
        next = (next | 7) + 1;
    }
    p.off = next;
    Ok(view)
}

/// `Buffer.allocUnsafe(n)`: a pool slice below half the pool size, its own
/// (zeroed) memory otherwise.
fn alloc_unsafe(cx: &mut Ctx<'_>, pool: &Pool, n: usize) -> R {
    if n > 0 && n < pool_half(cx, pool)? {
        return pool_slice(cx, pool, n, n);
    }
    let v = zeroed(cx, n)?;
    make_buffer(cx, v)
}

/// A `Buffer` holding `bytes`, sliced from the pool when they are few
/// (Node's `fromArrayLike`, and `concat`'s `allocUnsafe`).
fn pooled(cx: &mut Ctx<'_>, pool: &Pool, bytes: Vec<u8>) -> R {
    let n = bytes.len();
    if n == 0 || n >= pool_half(cx, pool)? {
        return make_buffer(cx, bytes);
    }
    let view = pool_slice(cx, pool, n, n)?;
    cx.with_bytes_mut(view, |b| b.copy_from_slice(&bytes));
    Ok(view)
}

/// Every byte of a `Buffer` / `Uint8Array` / array-like: a `BufferSource`'s
/// viewed bytes straight from its store, anything else element by element.
pub(crate) fn read_bytes(cx: &mut Ctx<'_>, v: NanBox) -> Vec<u8> {
    if let Some(b) = cx.copy_bytes(v) {
        return b;
    }
    array_like_bytes(cx, v).unwrap_or_default()
}

/// `ToUint8` of each element of the array-like `v`.
fn array_like_bytes(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
    if let Some(n) = cx.array_len(v) {
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let e = cx.array_get(v, i);
            let x = match e.as_number() {
                Some(x) => x,
                None => cx.to_number(e)?,
            };
            out.push(to_uint8(x));
        }
        return Ok(out);
    }
    let l = cx.get(v, "length")?;
    let n = cx.to_number(l)?;
    let n = if n.is_finite() && n > 0.0 {
        n as usize
    } else {
        0
    };
    let mut out = Vec::with_capacity(n.min(1 << 20));
    for i in 0..n {
        let e = cx.get(v, &i.to_string())?;
        let x = cx.to_number(e)?;
        out.push(to_uint8(x));
    }
    Ok(out)
}

/// The bytes `Buffer.from(typedArray)` copies: a byte-element array's
/// bytes, any other kind's elements each reduced modulo 256.
fn typed_elements(cx: &mut Ctx<'_>, v: NanBox, kind: u8) -> Result<Vec<u8>, NanBox> {
    let raw = cx.copy_bytes(v).unwrap_or_default();
    if kind <= 2 {
        return Ok(raw);
    }
    let el = match kind {
        3 | 4 | 11 => 2,
        5..=7 => 4,
        _ => 8,
    };
    Ok(raw
        .chunks_exact(el)
        .map(|e| {
            if kind == 9 || kind == 10 {
                e[0]
            } else {
                to_uint8(crate::nbexec::decode_typed_element(kind, e))
            }
        })
        .collect())
}

const FROM_EXPECTED: &str = "The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object.";

/// `Buffer.from(...)` (also the constructor's non-numeric path), in Node's
/// order: a string; an `ArrayBuffer`; the `valueOf()` of an object when it is
/// another string or object; an array-like (`length`, or a `buffer` that is
/// an `ArrayBuffer`); a `{ type: 'Buffer', data: [...] }`; and the string an
/// object's `Symbol.toPrimitive` gives for the hint `'string'`.
fn buffer_from(cx: &mut Ctx<'_>, pool: &Pool, args: &[NanBox]) -> R {
    let a0 = arg(args, 0);
    if is_string(cx, a0) {
        return from_string(cx, pool, a0, arg(args, 1));
    }
    if !cx.is_object(a0) || cx.is_callable(a0) {
        return Err(from_type_error(cx, a0));
    }
    let kind = cx.buffer_kind(a0);
    if matches!(
        kind,
        Some(crate::nbexec::BufferKind::ArrayBuffer | crate::nbexec::BufferKind::SharedArrayBuffer)
    ) {
        return from_array_buffer(cx, a0, arg(args, 1), arg(args, 2));
    }
    // `value.valueOf && value.valueOf()` (skipped when it is the intrinsic
    // `Object.prototype.valueOf`, which gives `value` back).
    let value_of = cx.get(a0, "valueOf")?;
    if cx.to_boolean(value_of) && !is_object_value_of(cx, pool, value_of) {
        if !cx.is_callable(value_of) {
            return Err(cx.type_error("value.valueOf is not a function"));
        }
        let p = cx.call(value_of, a0, &[])?;
        if !p.is_null()
            && !p.is_undefined()
            && p.to_bits() != a0.to_bits()
            && (is_string(cx, p) || (cx.is_object(p) && !cx.is_callable(p)))
        {
            let rest: Vec<NanBox> = [p, arg(args, 1), arg(args, 2)].to_vec();
            return buffer_from(cx, pool, &rest);
        }
    }
    if let Some(crate::nbexec::BufferKind::TypedArray) = kind {
        let (k, _) = cx.typed_array_info(a0).unwrap_or((1, 0));
        let bytes = typed_elements(cx, a0, k)?;
        return pooled(cx, pool, bytes);
    }
    if cx.is_array(a0) {
        let bytes = array_like_bytes(cx, a0)?;
        return pooled(cx, pool, bytes);
    }
    let len = cx.get(a0, "length")?;
    let array_like = !len.is_undefined() || {
        let b = cx.get(a0, "buffer")?;
        matches!(
            cx.buffer_kind(b),
            Some(
                crate::nbexec::BufferKind::ArrayBuffer
                    | crate::nbexec::BufferKind::SharedArrayBuffer
            )
        )
    };
    if array_like {
        if len.as_number().is_none() {
            return make_buffer(cx, Vec::new());
        }
        let bytes = array_like_bytes(cx, a0)?;
        return pooled(cx, pool, bytes);
    }
    let ty = cx.get(a0, "type")?;
    if is_string(cx, ty) && cx.to_string(ty)? == "Buffer" {
        let data = cx.get(a0, "data")?;
        if cx.is_array(data) {
            let bytes = array_like_bytes(cx, data)?;
            return pooled(cx, pool, bytes);
        }
    }
    let sym = cx.interp_mut().well_known_symbol("toPrimitive");
    let key = cx.interp_mut().member_key(sym);
    let to_prim = cx.get(a0, &key)?;
    if cx.is_callable(to_prim) {
        let hint = cx.string("string");
        let p = cx.call(to_prim, a0, &[hint])?;
        if is_string(cx, p) {
            return from_string(cx, pool, p, arg(args, 1));
        }
    }
    Err(from_type_error(cx, a0))
}

/// `Buffer.from`'s `ERR_INVALID_ARG_TYPE` for `v`.
fn from_type_error(cx: &mut Ctx<'_>, v: NanBox) -> NanBox {
    let r = received(cx, v);
    let msg = format!("{FROM_EXPECTED} {r}");
    coded(cx, Kind::Type, "ERR_INVALID_ARG_TYPE", &msg)
}

/// Whether `f` is the intrinsic `Object.prototype.valueOf`.
fn is_object_value_of(cx: &mut Ctx<'_>, pool: &Pool, f: NanBox) -> bool {
    let slot = pool.borrow().value_of;
    slot.is_some_and(|s| cx.persistent(s) == f)
}

/// `Buffer.from(string, encoding)`, as Node's `fromStringFast`: the empty
/// string and a long one get their own memory; otherwise the pool is
/// replaced when it has less room than the bytes' upper bound (4 per UTF-16
/// unit, or the exact length when that bound reaches half the pool size).
fn from_string(cx: &mut Ctx<'_>, pool: &Pool, s: NanBox, enc: NanBox) -> R {
    let enc = if is_string(cx, enc) {
        let name = cx.to_string(enc)?;
        if name.is_empty() {
            Enc::Utf8
        } else {
            Enc::parse(&name).ok_or_else(|| unknown_encoding(cx, &name))?
        }
    } else {
        Enc::Utf8
    };
    let units = cx.string_utf16_len(s).unwrap_or(0);
    flatten_big(cx, s);
    let bytes = cx
        .with_string_wtf8(s, |b| encode_str_units(b, enc, units))
        .unwrap_or_default();
    if units == 0 {
        return make_buffer(cx, Vec::new());
    }
    let half = pool_half(cx, pool)?;
    let mut need = units.saturating_mul(4);
    if need >= half {
        need = bytes.len();
    }
    if units >= half || need >= half {
        return make_buffer(cx, bytes);
    }
    let view = pool_slice(cx, pool, bytes.len(), need)?;
    cx.with_bytes_mut(view, |b| b.copy_from_slice(&bytes));
    Ok(view)
}

fn from_array_buffer(cx: &mut Ctx<'_>, ab: NanBox, off: NanBox, len: NanBox) -> R {
    let total = cx.byte_length(ab).unwrap_or(0) as f64;
    let off = if off.is_undefined() {
        0.0
    } else {
        let n = cx.to_number(off)?;
        if n.is_nan() { 0.0 } else { n.trunc() }
    };
    let max = total - off;
    if max < 0.0 {
        return Err(oob(cx, Some("offset")));
    }
    let len = if len.is_undefined() {
        max
    } else {
        let n = cx.to_number(len)?;
        if n > 0.0 {
            if n > max {
                return Err(oob(cx, Some("length")));
            }
            n.trunc()
        } else {
            0.0
        }
    };
    if off < 0.0 {
        return Err(cx.range_error("Start offset of Uint8Array should be a non-negative integer"));
    }
    make_view(cx, ab, off as usize, len as usize)
}

/// Node's `size` check for `alloc` / `allocUnsafe`.
fn size_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<usize, NanBox> {
    let Some(n) = number_of(v) else {
        return Err(arg_type(cx, "size", "of type number", v));
    };
    if !(0.0..=K_MAX_LENGTH).contains(&n) {
        return Err(out_of_range(cx, "size", ">= 0 && <= 9007199254740991", v));
    }
    Ok(n as usize)
}

// ===========================================================================
// fill / write / toString
// ===========================================================================

/// `buf.fill(value[, offset[, end]][, encoding])` (and `Buffer.alloc`'s
/// fill), on `this`.
fn fill_impl(
    cx: &mut Ctx<'_>,
    this: NanBox,
    value: NanBox,
    mut offset: NanBox,
    mut end: NanBox,
    mut encoding: NanBox,
) -> R {
    let len = this_len(cx, this)?;
    enum Fill {
        Byte(u8),
        Bytes(Vec<u8>),
    }
    let mut string_value = false;
    if is_string(cx, value) {
        string_value = true;
        if offset.is_undefined() || is_string(cx, offset) {
            encoding = offset;
            offset = NanBox::number(0.0);
            end = NanBox::number(len as f64);
        } else if is_string(cx, end) {
            encoding = end;
            end = NanBox::number(len as f64);
        }
    }
    let enc = if string_value {
        match normalize_encoding(cx, encoding)? {
            Some(e) => Some(e),
            None => {
                if !is_string(cx, encoding) {
                    return Err(arg_type(cx, "encoding", "of type string", encoding));
                }
                let n = cx.to_string(encoding)?;
                return Err(unknown_encoding(cx, &n));
            }
        }
    } else {
        None
    };
    let (start, stop) = if offset.is_undefined() {
        (0, len)
    } else {
        let o = validate_offset(cx, offset, "offset", 0.0, K_MAX_LENGTH)?;
        let e = if end.is_undefined() {
            len as f64
        } else {
            validate_offset(cx, end, "end", 0.0, len as f64)?
        };
        if o >= e {
            return Ok(this);
        }
        (o as usize, e as usize)
    };
    let fill = if let Some(enc) = enc {
        let bytes = cx
            .with_string_wtf8(value, |b| {
                if b.is_empty() {
                    None
                } else {
                    Some(encode_str(b, enc))
                }
            })
            .flatten();
        match bytes {
            None => Fill::Byte(0),
            Some(b) if b.is_empty() => {
                let shown = received(cx, value);
                let shown = shown.trim_start_matches("Received type string (");
                let shown = shown.strip_suffix(')').unwrap_or(shown).to_string();
                let msg = format!("The argument 'value' is invalid. Received {shown}");
                return Err(coded(cx, Kind::Type, "ERR_INVALID_ARG_VALUE", &msg));
            }
            Some(b) => Fill::Bytes(b),
        }
    } else if let Some(n) = value.as_number() {
        Fill::Byte(to_uint8(n))
    } else if let Some(b) = value.as_boolean() {
        Fill::Byte(u8::from(b))
    } else if cx.typed_array_info(value).is_some() || cx.buffer_kind(value).is_some() {
        let b = cx.copy_bytes(value).unwrap_or_default();
        if b.is_empty() {
            let name = cx
                .get(value, "constructor")
                .ok()
                .and_then(|c| cx.get(c, "name").ok())
                .and_then(|n| cx.to_string(n).ok())
                .unwrap_or_default();
            let msg = format!("The argument 'value' is invalid. Received {name}(0) []");
            return Err(coded(cx, Kind::Type, "ERR_INVALID_ARG_VALUE", &msg));
        }
        Fill::Bytes(b)
    } else {
        let n = cx.to_number(value)?;
        Fill::Byte(to_uint32(n) as u8)
    };
    if stop > len || start > stop {
        return Err(oob(cx, None));
    }
    // `value`'s coercion above may have run user code that shrank the store:
    // fill only what is still there.
    cx.with_bytes_mut(this, |dst| {
        let Some(dst) = dst.get_mut(start..stop) else {
            return;
        };
        match &fill {
            Fill::Byte(b) => dst.fill(*b),
            Fill::Bytes(p) if p.len() == 1 => dst.fill(p[0]),
            Fill::Bytes(p) => {
                for (d, s) in dst.iter_mut().zip(p.iter().cycle()) {
                    *d = *s;
                }
            }
        }
    });
    Ok(this)
}

/// Writes the string `s` (`enc`) into `this` at `offset`, at most `max`
/// bytes; returns the count written.
fn write_str(cx: &mut Ctx<'_>, this: NanBox, s: NanBox, offset: usize, max: usize, enc: Enc) -> R {
    if !is_string(cx, s) {
        return Err(coded(
            cx,
            Kind::Type,
            "ERR_INVALID_ARG_TYPE",
            "argument must be a string",
        ));
    }
    flatten_big(cx, s);
    let units = cx.string_utf16_len(s).unwrap_or(0);
    let bytes = cx
        .with_string_wtf8(s, |b| encode_str_units(b, enc, units))
        .unwrap_or_default();
    let n = cx
        .with_bytes_mut(this, |dst| {
            let room = dst.len().saturating_sub(offset).min(max);
            let n = write_cut(&bytes, room, enc);
            // Checked: `offset` was validated against a length read before
            // user code ran, and the store may have shrunk since.
            match dst.get_mut(offset..offset + n) {
                Some(d) => {
                    d.copy_from_slice(&bytes[..n]);
                    n
                }
                None => 0,
            }
        })
        .unwrap_or(0);
    Ok(NanBox::number(n as f64))
}

/// `buf.write(string[, offset[, length]][, encoding])`.
fn buf_write(cx: &mut Ctx<'_>, this: NanBox, args: &[NanBox]) -> R {
    let len = this_len(cx, this)?;
    let s = arg(args, 0);
    let (offset, length, encoding) = (arg(args, 1), arg(args, 2), arg(args, 3));
    if offset.is_undefined() {
        return write_str(cx, this, s, 0, len, Enc::Utf8);
    }
    let (off, max, encoding) = if length.is_undefined() && is_string(cx, offset) {
        (0, len, offset)
    } else {
        let off = validate_offset(cx, offset, "offset", 0.0, len as f64)? as usize;
        let remaining = len - off;
        if length.is_undefined() {
            (off, remaining, encoding)
        } else if is_string(cx, length) {
            (off, remaining, length)
        } else {
            let l = validate_offset(cx, length, "length", 0.0, len as f64)? as usize;
            (off, l.min(remaining), encoding)
        }
    };
    let enc = if cx.to_boolean(encoding) {
        encoding_ops(cx, encoding)?
    } else {
        Enc::Utf8
    };
    write_str(cx, this, s, off, max, enc)
}

/// `buf.toString([encoding[, start[, end]]])`.
fn buf_to_string(cx: &mut Ctx<'_>, this: NanBox, args: &[NanBox]) -> R {
    let len = this_len(cx, this)?;
    let (start, end) = if args.len() <= 1 {
        (0, len)
    } else {
        let lenf = len as f64;
        let s = arg(args, 1);
        let start = {
            let n = if s.is_undefined() {
                f64::NAN
            } else {
                cx.to_number(s)?
            };
            if n <= 0.0 {
                0.0
            } else if n >= lenf {
                return Ok(cx.string(""));
            } else if n.is_nan() {
                0.0
            } else {
                n.trunc()
            }
        };
        let e = arg(args, 2);
        let end = if e.is_undefined() {
            lenf
        } else {
            let n = cx.to_number(e)?;
            if n > lenf {
                lenf
            } else if n.is_nan() {
                0.0
            } else {
                n.trunc()
            }
        };
        if end <= start {
            return Ok(cx.string(""));
        }
        (start as usize, end as usize)
    };
    let enc = arg(args, 0);
    let enc = if enc.is_undefined() {
        Enc::Utf8
    } else {
        encoding_ops(cx, enc)?
    };
    slice_to_js(cx, this, start, end, enc)
}

fn slice_to_js(cx: &mut Ctx<'_>, this: NanBox, start: usize, end: usize, enc: Enc) -> R {
    if enc == Enc::Utf16le {
        // (Decoded straight from the store: no copy of the bytes first.)
        let (s, units) = cx
            .with_bytes(this, |b| {
                utf16le_to_wtf8(b.get(start..end.min(b.len())).unwrap_or(&[]))
            })
            .unwrap_or_default();
        note_big_string(cx, s.len());
        return Ok(cx.string_from_wtf8_units(s, units));
    }
    let bytes = cx
        .with_bytes(this, |b| b.get(start..end.min(b.len())).map(<[u8]>::to_vec))
        .flatten()
        .unwrap_or_default();
    Ok(decode_to_js(cx, &bytes, enc))
}

// ===========================================================================
// searching / comparing
// ===========================================================================

/// Node's `IndexOfOffset`: where a search starts, or `None` for "no match".
fn index_offset(len: i64, off: i64, needle: i64, forward: bool) -> Option<i64> {
    if off < 0 {
        if off + len >= 0 {
            Some(len + off)
        } else if forward || needle == 0 {
            Some(0)
        } else {
            None
        }
    } else if off + needle <= len {
        Some(off)
    } else if needle == 0 {
        Some(len)
    } else if forward {
        None
    } else {
        Some(len - 1)
    }
}

/// The index of `needle` in `hay` searching from `from` (forward) or at or
/// before it (backward); `step` 2 keeps a UTF-16 search unit-aligned.
fn search(hay: &[u8], needle: &[u8], from: i64, forward: bool, step: usize) -> i64 {
    if needle.is_empty() {
        return from;
    }
    if hay.len() < needle.len() || from < 0 {
        return -1;
    }
    let last = hay.len() - needle.len();
    if forward {
        let mut i = from as usize;
        if step == 2 && i % 2 == 1 {
            i += 1;
        }
        if needle.len() == 1 && step == 1 {
            return hay
                .get(i..)
                .and_then(|h| h.iter().position(|&b| b == needle[0]))
                .map_or(-1, |p| (i + p) as i64);
        }
        while i <= last {
            if &hay[i..i + needle.len()] == needle {
                return i as i64;
            }
            i += step;
        }
    } else {
        let mut i = (from as usize).min(last);
        if step == 2 && i % 2 == 1 {
            i -= 1;
        }
        loop {
            if &hay[i..i + needle.len()] == needle {
                return i as i64;
            }
            if i < step {
                break;
            }
            i -= step;
        }
    }
    -1
}

/// `indexOf` / `lastIndexOf` / `includes`.
fn index_of(cx: &mut Ctx<'_>, this: NanBox, args: &[NanBox], forward: bool) -> Result<i64, NanBox> {
    let len = this_len(cx, this)?;
    let val = arg(args, 0);
    let mut byte_offset = arg(args, 1);
    let mut encoding = arg(args, 2);
    if is_string(cx, byte_offset) {
        encoding = byte_offset;
        byte_offset = NanBox::undefined();
    }
    let n = if byte_offset.is_undefined() {
        f64::NAN
    } else {
        cx.to_number(byte_offset)?
    };
    let off = if n.is_nan() {
        if forward { 0.0 } else { len as f64 }
    } else {
        n
    };
    let off = if off.is_infinite() {
        if off > 0.0 {
            i64::MAX / 4
        } else {
            i64::MIN / 4
        }
    } else {
        off.trunc() as i64
    };
    let (needle, enc) = if is_string(cx, val) {
        let enc = if encoding.is_undefined() {
            Enc::Utf8
        } else {
            encoding_ops(cx, encoding)?
        };
        let b = cx
            .with_string_wtf8(val, |b| encode_str(b, enc))
            .unwrap_or_default();
        (b, enc)
    } else if let Some(x) = val.as_number() {
        (vec![to_uint32(x) as u8], Enc::Latin1)
    } else if is_uint8_array(cx, val) {
        (cx.copy_bytes(val).unwrap_or_default(), Enc::Latin1)
    } else {
        return Err(arg_type(
            cx,
            "value",
            "one of type number or string or an instance of Buffer or Uint8Array",
            val,
        ));
    };
    let Some(from) = index_offset(len as i64, off, needle.len() as i64, forward) else {
        return Ok(-1);
    };
    let step = if enc == Enc::Utf16le { 2 } else { 1 };
    Ok(cx
        .with_bytes(this, |hay| search(hay, &needle, from, forward, step))
        .unwrap_or(-1))
}

fn cmp_bytes(a: &[u8], b: &[u8]) -> f64 {
    match a.cmp(b) {
        core::cmp::Ordering::Less => -1.0,
        core::cmp::Ordering::Equal => 0.0,
        core::cmp::Ordering::Greater => 1.0,
    }
}

const BUF_OR_U8: &str = "an instance of Buffer or Uint8Array";

/// `buf.compare(target[, targetStart[, targetEnd[, sourceStart[, sourceEnd]]]])`.
fn buf_compare(cx: &mut Ctx<'_>, this: NanBox, args: &[NanBox]) -> R {
    let target = arg(args, 0);
    if !is_uint8_array(cx, target) {
        return Err(arg_type(cx, "target", BUF_OR_U8, target));
    }
    let src = cx.copy_bytes(this).unwrap_or_default();
    let tgt = cx.copy_bytes(target).unwrap_or_default();
    if args.len() <= 1 {
        return Ok(NanBox::number(cmp_bytes(&src, &tgt)));
    }
    let opt =
        |cx: &mut Ctx<'_>, v: NanBox, name: &str, max: f64, default: f64| -> Result<f64, NanBox> {
            if v.is_undefined() {
                Ok(default)
            } else {
                validate_offset(cx, v, name, 0.0, max)
            }
        };
    let ts = opt(cx, arg(args, 1), "targetStart", K_MAX_LENGTH, 0.0)?;
    let te = opt(
        cx,
        arg(args, 2),
        "targetEnd",
        tgt.len() as f64,
        tgt.len() as f64,
    )?;
    let ss = opt(cx, arg(args, 3), "sourceStart", K_MAX_LENGTH, 0.0)?;
    let se = opt(
        cx,
        arg(args, 4),
        "sourceEnd",
        src.len() as f64,
        src.len() as f64,
    )?;
    if ss >= se {
        return Ok(NanBox::number(if ts >= te { 0.0 } else { -1.0 }));
    }
    if ts >= te {
        return Ok(NanBox::number(1.0));
    }
    if ss > src.len() as f64 {
        return Err(coded(
            cx,
            Kind::Range,
            "ERR_OUT_OF_RANGE",
            "The value of \"sourceStart\" is out of range.",
        ));
    }
    if ts > tgt.len() as f64 {
        return Err(coded(
            cx,
            Kind::Range,
            "ERR_OUT_OF_RANGE",
            "The value of \"targetStart\" is out of range.",
        ));
    }
    let (ss, se, ts, te) = (ss as usize, se as usize, ts as usize, te as usize);
    Ok(NanBox::number(cmp_bytes(&src[ss..se], &tgt[ts..te])))
}

/// `buf.copy(target[, targetStart[, sourceStart[, sourceEnd]]])`.
fn buf_copy(cx: &mut Ctx<'_>, this: NanBox, args: &[NanBox]) -> R {
    if cx.view_parts(this).is_none() {
        return Err(arg_type(cx, "source", BUF_OR_U8, this));
    }
    let target = arg(args, 0);
    if cx.view_parts(target).is_none() {
        return Err(arg_type(cx, "target", BUF_OR_U8, target));
    }
    // Every argument is coerced (user `valueOf` may run, and may detach or
    // shrink either buffer) before the lengths are read; nothing runs after.
    // Node's `toInteger(n, 0)`.
    let int = |cx: &mut Ctx<'_>, v: NanBox| -> Result<f64, NanBox> {
        let n = cx.to_number(v)?;
        Ok(if n.is_nan() || n.abs() > 9_007_199_254_740_991.0 {
            0.0
        } else {
            n.floor()
        })
    };
    let ts = if arg(args, 1).is_undefined() {
        0.0
    } else {
        let n = int(cx, arg(args, 1))?;
        if n < 0.0 {
            return Err(out_of_range(cx, "targetStart", ">= 0", NanBox::number(n)));
        }
        n
    };
    let ss = if arg(args, 2).is_undefined() {
        None
    } else {
        Some(int(cx, arg(args, 2))?)
    };
    let se = if arg(args, 3).is_undefined() {
        None
    } else {
        let n = int(cx, arg(args, 3))?;
        if n < 0.0 {
            return Err(out_of_range(cx, "sourceEnd", ">= 0", NanBox::number(n)));
        }
        Some(n)
    };
    let src_len = cx.byte_length(this).unwrap_or(0) as f64;
    let tgt_len = cx.byte_length(target).unwrap_or(0) as f64;
    let ss = ss.unwrap_or(0.0);
    if ss < 0.0 || ss > src_len {
        let range = format!(">= 0 && <= {}", num_str(cx, src_len));
        return Err(out_of_range(cx, "sourceStart", &range, NanBox::number(ss)));
    }
    let mut se = se.unwrap_or(src_len);
    if ts >= tgt_len || ss >= se {
        return Ok(NanBox::number(0.0));
    }
    if se - ss > tgt_len - ts {
        se = ss + tgt_len - ts;
    }
    let nb = (se - ss).min(src_len - ss);
    if nb <= 0.0 {
        return Ok(NanBox::number(0.0));
    }
    let (ss, ts, nb) = (ss as usize, ts as usize, nb as usize);
    // Checked slicing: a store that changed size anyway copies nothing rather
    // than panicking.
    let Some(chunk) = cx
        .with_bytes(this, |b| b.get(ss..ss + nb).map(<[u8]>::to_vec))
        .flatten()
    else {
        return Ok(NanBox::number(0.0));
    };
    let copied = cx
        .with_bytes_mut(target, |d| match d.get_mut(ts..ts + nb) {
            Some(d) => {
                d.copy_from_slice(&chunk);
                true
            }
            None => false,
        })
        .unwrap_or(false);
    Ok(NanBox::number(if copied { nb as f64 } else { 0.0 }))
}

// ===========================================================================
// numeric accessors
// ===========================================================================

/// Node's `boundsError(value, length, name)` once an access failed.
fn bounds_error(cx: &mut Ctx<'_>, v: NanBox, room: i64, name: &str, min: u8) -> NanBox {
    let n = v.as_number().unwrap_or(f64::NAN);
    if n.floor() != n {
        if v.as_number().is_none() {
            return arg_type(cx, name, "of type number", v);
        }
        return out_of_range(cx, name, "an integer", v);
    }
    if room < 0 {
        return oob(cx, None);
    }
    out_of_range(cx, name, &format!(">= {min} and <= {room}"), v)
}

/// The validated byte offset of a `width`-byte access to `this`.
fn access_offset(cx: &mut Ctx<'_>, this: NanBox, v: NanBox, width: usize) -> Result<usize, NanBox> {
    let len = this_len(cx, this)?;
    let off = if v.is_undefined() {
        NanBox::number(0.0)
    } else {
        v
    };
    let Some(n) = off.as_number() else {
        return Err(arg_type(cx, "offset", "of type number", off));
    };
    let room = len as i64 - width as i64;
    if n.fract() == 0.0 && n >= 0.0 && n <= room as f64 {
        return Ok(n as usize);
    }
    Err(bounds_error(cx, off, room, "offset", 0))
}

fn read_raw(cx: &Ctx<'_>, this: NanBox, off: usize, width: usize, le: bool) -> u64 {
    cx.with_bytes(this, |b| {
        let mut v = 0u64;
        for k in 0..width {
            let byte = u64::from(b.get(off + k).copied().unwrap_or(0));
            let shift = if le { k } else { width - 1 - k } * 8;
            v |= byte << shift;
        }
        v
    })
    .unwrap_or(0)
}

fn write_raw(cx: &mut Ctx<'_>, this: NanBox, off: usize, width: usize, le: bool, v: u64) {
    cx.with_bytes_mut(this, |b| {
        for k in 0..width {
            let shift = if le { k } else { width - 1 - k } * 8;
            if let Some(d) = b.get_mut(off + k) {
                *d = (v >> shift) as u8;
            }
        }
    });
}

fn read_int(
    cx: &mut Ctx<'_>,
    this: NanBox,
    off: NanBox,
    width: usize,
    signed: bool,
    le: bool,
) -> R {
    let o = access_offset(cx, this, off, width)?;
    let raw = read_raw(cx, this, o, width, le);
    let v = if signed {
        let sh = 64 - width * 8;
        ((raw << sh) as i64 >> sh) as f64
    } else {
        raw as f64
    };
    Ok(NanBox::number(v))
}

/// The `It must be ...` range of a `width`-byte integer write.
fn int_range(width: usize, signed: bool, big: bool) -> String {
    let n = if big { "n" } else { "" };
    let bits = width * 8;
    if width > 4 {
        if signed {
            format!(
                ">= -(2{n} ** {}{n}) and < 2{n} ** {}{n}",
                bits - 1,
                bits - 1
            )
        } else {
            format!(">= 0{n} and < 2{n} ** {bits}{n}")
        }
    } else if signed {
        let m = 1i64 << (bits - 1);
        format!(">= {}{n} and <= {}{n}", -m, m - 1)
    } else {
        format!(">= 0{n} and <= {}{n}", (1i64 << bits) - 1)
    }
}

fn write_int(
    cx: &mut Ctx<'_>,
    this: NanBox,
    value: NanBox,
    off: NanBox,
    width: usize,
    signed: bool,
    le: bool,
) -> R {
    let v = match value.as_number() {
        Some(n) => n,
        None => cx.to_number(value)?,
    };
    let bits = width * 8;
    let (min, max) = if signed {
        (
            -((1u64 << (bits - 1)) as f64),
            ((1u64 << (bits - 1)) - 1) as f64,
        )
    } else {
        (0.0, ((1u64 << bits) - 1) as f64)
    };
    if width == 1 && !off.is_undefined() && off.as_number().is_none() {
        return Err(arg_type(cx, "offset", "of type number", off));
    }
    if v > max || v < min {
        let range = int_range(width, signed, false);
        return Err(out_of_range(cx, "value", &range, NanBox::number(v)));
    }
    let o = access_offset(cx, this, off, width)?;
    let iv = if v.is_finite() { v.trunc() as i64 } else { 0 };
    write_raw(cx, this, o, width, le, iv as u64);
    Ok(NanBox::number((o + width) as f64))
}

/// `byteLength` of `readUIntLE(offset, byteLength)` and friends.
fn var_width(cx: &mut Ctx<'_>, v: NanBox) -> Result<usize, NanBox> {
    match v.as_number() {
        Some(n) if n.fract() == 0.0 && (1.0..=6.0).contains(&n) => Ok(n as usize),
        _ => Err(bounds_error(cx, v, 6, "byteLength", 1)),
    }
}

fn read_float(cx: &mut Ctx<'_>, this: NanBox, off: NanBox, width: usize, le: bool) -> R {
    let o = access_offset(cx, this, off, width)?;
    let raw = read_raw(cx, this, o, width, le);
    let v = if width == 4 {
        f64::from(f32::from_bits(raw as u32))
    } else {
        f64::from_bits(raw)
    };
    Ok(NanBox::number(v))
}

fn write_float(
    cx: &mut Ctx<'_>,
    this: NanBox,
    value: NanBox,
    off: NanBox,
    width: usize,
    le: bool,
) -> R {
    let v = match value.as_number() {
        Some(n) => n,
        None => cx.to_number(value)?,
    };
    let o = access_offset(cx, this, off, width)?;
    // (A NaN is written in its canonical form, as V8 does.)
    let raw = if width == 4 {
        u64::from(if v.is_nan() { f32::NAN } else { v as f32 }.to_bits())
    } else {
        if v.is_nan() { f64::NAN } else { v }.to_bits()
    };
    write_raw(cx, this, o, width, le, raw);
    Ok(NanBox::number((o + width) as f64))
}

fn read_big(cx: &mut Ctx<'_>, this: NanBox, off: NanBox, signed: bool, le: bool) -> R {
    let o = access_offset(cx, this, off, 8)?;
    let raw = read_raw(cx, this, o, 8, le);
    let v = if signed {
        i128::from(raw as i64)
    } else {
        i128::from(raw)
    };
    Ok(cx.new_bigint_i128(v))
}

fn write_big(
    cx: &mut Ctx<'_>,
    this: NanBox,
    value: NanBox,
    off: NanBox,
    signed: bool,
    le: bool,
) -> R {
    let (min, max_excl): (i128, i128) = if signed {
        (-(1i128 << 63), 1i128 << 63)
    } else {
        (0, 1i128 << 64)
    };
    let v = match cx.bigint_i128(value) {
        Some(Some(v)) if v >= min && v < max_excl => v,
        Some(_) => {
            let range = int_range(8, signed, true);
            return Err(out_of_range(cx, "value", &range, value));
        }
        None => {
            if let Some(n) = value.as_number()
                && (n >= max_excl as f64 || n < min as f64)
            {
                let range = int_range(8, signed, true);
                return Err(out_of_range(cx, "value", &range, value));
            }
            return Err(
                cx.type_error("Cannot mix BigInt and other types, use explicit conversions")
            );
        }
    };
    let o = access_offset(cx, this, off, 8)?;
    write_raw(cx, this, o, 8, le, v as u64);
    Ok(NanBox::number((o + 8) as f64))
}

// ===========================================================================
// install
// ===========================================================================

fn set_fn<F>(interp: &mut Interp, obj: crate::heap::Handle, name: &str, length: u32, f: F)
where
    F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> R + 'static,
{
    let v = interp.register_fn(name, length, f);
    interp.realm_mut().set_property(obj, name, v);
}

/// [`set_fn`] under several names: one function (named after the first),
/// as Node's aliases are (`readUint8 === readUInt8`).
fn set_fn_aliased<F>(
    interp: &mut Interp,
    obj: crate::heap::Handle,
    names: &[String],
    length: u32,
    f: F,
) where
    F: FnMut(&mut Ctx<'_>, NanBox, &[NanBox]) -> R + 'static,
{
    let v = interp.register_fn(&names[0], length, f);
    for n in names {
        interp.realm_mut().set_property(obj, n, v);
    }
}

/// Installs the `Buffer` global (and the `node:buffer` extras).
pub(crate) fn install(interp: &mut Interp) {
    let pool: Pool = Rc::default();
    let ctor_pool = Rc::clone(&pool);
    let buffer = interp.register_global_constructor("Buffer", 3, move |cx, _this, args| {
        let a0 = arg(args, 0);
        if a0.as_number().is_some() {
            if is_string(cx, arg(args, 1)) {
                return Err(arg_type(cx, "string", "of type string", a0));
            }
            let n = size_arg(cx, a0)?;
            let v = zeroed(cx, n)?;
            return make_buffer(cx, v);
        }
        buffer_from(cx, &ctor_pool, args)
    });
    let Some(bctor) = buffer.as_handle().map(crate::heap::Handle::from_raw) else {
        return;
    };
    let Some((bproto, u8proto)) = proto_pair(interp, bctor) else {
        return;
    };
    interp.realm_mut().set_object_proto(bproto, Some(u8proto));
    interp
        .realm_mut()
        .set_hidden_property(bproto, BRAND, NanBox::boolean(true));
    if let Some(g) = interp.global_object() {
        interp
            .realm_mut()
            .set_hidden_property(g, PROTO_KEY, NanBox::handle(bproto.to_raw()));
    }
    let value_of = interp
        .intrinsic_proto("Object")
        .and_then(|p| interp.realm().get_property(p, "valueOf"));
    {
        let mut p = pool.borrow_mut();
        p.ctor = Some(interp.persist(buffer));
        p.value_of = value_of.map(|v| interp.persist(v));
    }
    install_statics(interp, bctor, &pool);
    install_proto(interp, bproto);
    install_module(interp);
    install_node_shape(interp, bctor, bproto);
}

/// What Node's `Buffer` also is: a subclass of `Uint8Array` (as a
/// constructor too), a non-enumerable global with a non-enumerable
/// `prototype`, and the legacy `parent` / `offset` accessors.
fn install_node_shape(
    interp: &mut Interp,
    bctor: crate::heap::Handle,
    bproto: crate::heap::Handle,
) {
    use crate::heap::Handle;
    if let Some(g) = interp.global_object() {
        if let Some(u8ctor) = interp
            .realm()
            .get_property(g, "Uint8Array")
            .and_then(|v| v.as_handle())
        {
            interp
                .realm_mut()
                .set_object_proto(bctor, Some(Handle::from_raw(u8ctor)));
            install_species(interp, bctor, bproto, Handle::from_raw(u8ctor));
        }
        interp.realm_mut().mark_hidden(g, "Buffer");
    }
    interp.realm_mut().mark_hidden(bctor, "prototype");
    let parent = interp.register_fn("get parent", 0, |cx, this, _args| {
        if !is_uint8_array(cx, this) {
            return Ok(NanBox::undefined());
        }
        let b = cx.get(this, "buffer")?;
        Ok(b)
    });
    let offset = interp.register_fn("get offset", 0, |cx, this, _args| {
        if !is_uint8_array(cx, this) {
            return Ok(NanBox::undefined());
        }
        cx.get(this, "byteOffset")
    });
    let realm = interp.realm_mut();
    realm.define_accessor(bproto, "parent", parent, NanBox::undefined());
    realm.define_accessor(bproto, "offset", offset, NanBox::undefined());
}

/// `Buffer.prototype.inspect(recurseTimes, options)`, also under
/// `util.inspect.custom`: what `util.inspect` prints for the buffer. The
/// inspectors recognize this very function (by [`INSPECT_KEY`]) and keep
/// formatting buffers themselves, the native one included.
fn install_inspect(interp: &mut Interp, proto: crate::heap::Handle) {
    let inspect = interp.register_fn("inspect", 2, |cx, this, args| {
        super::inspect::inspect_buffer(cx, this, arg(args, 1))
    });
    interp.realm_mut().set_property(proto, "inspect", inspect);
    #[cfg(feature = "std")]
    {
        let sym = interp.symbol_for("nodejs.util.inspect.custom");
        let key = interp.member_key(sym);
        interp.realm_mut().set_property(proto, &key, inspect);
    }
    if let Some(g) = interp.global_object() {
        interp
            .realm_mut()
            .set_hidden_property(g, INSPECT_KEY, inspect);
    }
}

/// `buffer.INSPECT_MAX_BYTES`, an accessor (as Node's) over [`MAX_KEY`]:
/// how many bytes an inspected buffer shows.
fn install_inspect_max(interp: &mut Interp, m: crate::heap::Handle) {
    if let Some(g) = interp.global_object() {
        interp
            .realm_mut()
            .set_hidden_property(g, MAX_KEY, NanBox::number(50.0));
    }
    let get = interp.register_fn("get", 0, |cx, _this, _args| {
        let g = cx.global();
        Ok(cx.hidden_get(g, MAX_KEY).unwrap_or(NanBox::number(50.0)))
    });
    let set = interp.register_fn("set", 1, |cx, _this, args| {
        let v = arg(args, 0);
        let Some(n) = v.as_number() else {
            return Err(arg_type(cx, "INSPECT_MAX_BYTES", "of type number", v));
        };
        if n.is_nan() || n < 0.0 {
            return Err(out_of_range(cx, "INSPECT_MAX_BYTES", ">= 0", v));
        }
        let g = cx.global();
        if let Some(gh) = g.as_handle().map(crate::heap::Handle::from_raw) {
            cx.interp_mut()
                .realm_mut()
                .set_hidden_property(gh, MAX_KEY, NanBox::number(n));
        }
        Ok(NanBox::undefined())
    });
    interp
        .realm_mut()
        .define_fresh_accessor(m, "INSPECT_MAX_BYTES", (get, set), true);
}

/// `buffer.INSPECT_MAX_BYTES` (50 unless a script set it).
pub(crate) fn inspect_max_bytes(interp: &Interp) -> f64 {
    interp
        .global_object()
        .and_then(|g| interp.realm().get_property(g, MAX_KEY))
        .and_then(NanBox::as_number)
        .unwrap_or(50.0)
}

/// The built-in `Buffer.prototype.inspect` (`None` before `Buffer` is
/// installed).
pub(crate) fn builtin_inspect(interp: &Interp) -> Option<NanBox> {
    let g = interp.global_object()?;
    interp.realm().get_property(g, INSPECT_KEY)
}

/// Node's `FastBuffer`, `Buffer[Symbol.species]`: a `Uint8Array` subclass
/// whose `prototype` is `Buffer.prototype`, so what a typed-array method
/// makes from a buffer (`map`, `filter`, ...) is a `Buffer`.
fn install_species(
    interp: &mut Interp,
    bctor: crate::heap::Handle,
    bproto: crate::heap::Handle,
    u8ctor: crate::heap::Handle,
) {
    use crate::heap::Handle;
    let u8slot = interp.persist(NanBox::handle(u8ctor.to_raw()));
    let fast = interp.register_constructor("FastBuffer", 3, move |cx, this, args| {
        // (Under `new`, `this` is the fresh object the call made.)
        if !cx.is_object(this) || is_uint8_array(cx, this) {
            return Err(
                cx.type_error("Class constructor FastBuffer cannot be invoked without 'new'")
            );
        }
        let u8 = cx.persistent(u8slot);
        let made = cx.construct(u8, args)?;
        let p = buffer_proto(cx);
        if let (Some(m), Some(p)) = (made.as_handle(), p.as_handle()) {
            cx.interp_mut()
                .realm_mut()
                .set_object_proto(Handle::from_raw(m), Some(Handle::from_raw(p)));
        }
        Ok(made)
    });
    let Some(fh) = fast.as_handle().map(Handle::from_raw) else {
        return;
    };
    let fslot = interp.persist(fast);
    let realm = interp.realm_mut();
    realm.set_object_proto(fh, Some(u8ctor));
    realm.set_property(fh, "prototype", NanBox::handle(bproto.to_raw()));
    realm.mark_hidden(fh, "prototype");
    realm.set_readonly_property(fh, "prototype");
    realm.set_non_configurable_property(fh, "prototype");
    let get = interp.register_fn("get", 0, move |cx, _this, _args| Ok(cx.persistent(fslot)));
    let sym = interp.well_known_symbol("species");
    let key = interp.member_key(sym);
    let realm = interp.realm_mut();
    realm.define_accessor(bctor, &key, get, NanBox::undefined());
    realm.mark_hidden(bctor, &key);
}

/// `(Buffer.prototype, Uint8Array.prototype)`.
fn proto_pair(
    interp: &Interp,
    bctor: crate::heap::Handle,
) -> Option<(crate::heap::Handle, crate::heap::Handle)> {
    use crate::heap::Handle;
    let g = interp.global_object()?;
    let realm = interp.realm();
    let u8ctor = Handle::from_raw(realm.get_property(g, "Uint8Array")?.as_handle()?);
    let u8proto = Handle::from_raw(realm.get_property(u8ctor, "prototype")?.as_handle()?);
    let bproto = Handle::from_raw(realm.get_property(bctor, "prototype")?.as_handle()?);
    Some((bproto, u8proto))
}

fn install_statics(interp: &mut Interp, bctor: crate::heap::Handle, pool: &Pool) {
    interp
        .realm_mut()
        .set_property(bctor, "poolSize", NanBox::number(8192.0));
    let p = Rc::clone(pool);
    set_fn(interp, bctor, "from", 3, move |cx, _t, args| {
        buffer_from(cx, &p, args)
    });
    set_fn(interp, bctor, "of", 0, |cx, _t, args| {
        let bytes: Vec<u8> = {
            let mut out = Vec::with_capacity(args.len());
            for &a in args {
                let n = match a.as_number() {
                    Some(n) => n,
                    None => cx.to_number(a)?,
                };
                out.push(to_uint8(n));
            }
            out
        };
        make_buffer(cx, bytes)
    });
    set_fn(interp, bctor, "alloc", 3, |cx, _t, args| {
        let n = size_arg(cx, arg(args, 0))?;
        let v = zeroed(cx, n)?;
        let buf = make_buffer(cx, v)?;
        let fill = arg(args, 1);
        if !fill.is_undefined() && fill.as_number() != Some(0.0) && n > 0 {
            return fill_impl(
                cx,
                buf,
                fill,
                NanBox::number(0.0),
                NanBox::number(n as f64),
                arg(args, 2),
            );
        }
        Ok(buf)
    });
    let p = Rc::clone(pool);
    set_fn(interp, bctor, "allocUnsafe", 1, move |cx, _t, args| {
        let n = size_arg(cx, arg(args, 0))?;
        alloc_unsafe(cx, &p, n)
    });
    // (Its own memory, zeroed: never uninitialized bytes.)
    set_fn(interp, bctor, "allocUnsafeSlow", 1, |cx, _t, args| {
        let n = size_arg(cx, arg(args, 0))?;
        let v = zeroed(cx, n)?;
        make_buffer(cx, v)
    });
    let pool_c = Rc::clone(pool);
    set_fn(interp, bctor, "concat", 2, move |cx, _t, args| {
        let pool = &pool_c;
        let list = arg(args, 0);
        let Some(n) = cx.array_len(list) else {
            return Err(arg_type(cx, "list", "an instance of Array", list));
        };
        if n == 0 {
            return make_buffer(cx, Vec::new());
        }
        let mut all: Vec<u8> = Vec::new();
        for i in 0..n {
            let item = cx.array_get(list, i);
            if !is_uint8_array(cx, item) {
                return Err(arg_type(cx, &format!("list[{i}]"), BUF_OR_U8, item));
            }
            cx.with_bytes(item, |b| all.extend_from_slice(b));
        }
        let total = arg(args, 1);
        if !total.is_undefined() {
            let t = validate_offset(cx, total, "length", 0.0, K_MAX_LENGTH)? as usize;
            all.resize(t, 0);
        }
        pooled(cx, pool, all)
    });
    set_fn(interp, bctor, "isBuffer", 1, |cx, _t, args| {
        let v = arg(args, 0);
        Ok(NanBox::boolean(cx.is_object(v) && cx.has(v, BRAND)))
    });
    set_fn(interp, bctor, "isEncoding", 1, |cx, _t, args| {
        let v = arg(args, 0);
        if !is_string(cx, v) {
            return Ok(NanBox::boolean(false));
        }
        let s = cx.to_string(v)?;
        Ok(NanBox::boolean(Enc::parse(&s).is_some()))
    });
    set_fn(interp, bctor, "byteLength", 2, |cx, _t, args| {
        let v = arg(args, 0);
        if !is_string(cx, v) {
            if let Some(n) = cx.byte_length(v) {
                return Ok(NanBox::number(n as f64));
            }
            return Err(arg_type(
                cx,
                "string",
                "of type string or an instance of Buffer or ArrayBuffer",
                v,
            ));
        }
        let e = arg(args, 1);
        let enc = if cx.to_boolean(e) {
            let s = cx.to_string(e)?;
            Enc::parse(&s).unwrap_or(Enc::Utf8)
        } else {
            Enc::Utf8
        };
        let units = cx.string_utf16_len(v).unwrap_or(0);
        if matches!(enc, Enc::Utf8 | Enc::Base64 | Enc::Base64Url) {
            flatten_big(cx, v);
        }
        let n = match enc {
            // (WTF-8 and the UTF-8 Node writes have the same length: a lone
            // surrogate is 3 bytes either way.)
            Enc::Utf8 => cx.with_string_wtf8(v, <[u8]>::len).unwrap_or(0),
            Enc::Utf16le => units * 2,
            Enc::Latin1 | Enc::Ascii => units,
            Enc::Hex => units / 2,
            Enc::Base64 | Enc::Base64Url => cx
                .with_string_wtf8(v, |b| {
                    let mut n = b.len();
                    if n > 0 && b[n - 1] == b'=' {
                        n -= 1;
                    }
                    if n > 1 && b[n - 1] == b'=' {
                        n -= 1;
                    }
                    (n * 3) >> 2
                })
                .unwrap_or(0),
        };
        Ok(NanBox::number(n as f64))
    });
    set_fn(interp, bctor, "compare", 2, |cx, _t, args| {
        let (a, b) = (arg(args, 0), arg(args, 1));
        if !is_uint8_array(cx, a) {
            return Err(arg_type(cx, "buf1", BUF_OR_U8, a));
        }
        if !is_uint8_array(cx, b) {
            return Err(arg_type(cx, "buf2", BUF_OR_U8, b));
        }
        let x = cx.copy_bytes(a).unwrap_or_default();
        let r = cx.with_bytes(b, |y| cmp_bytes(&x, y)).unwrap_or(0.0);
        Ok(NanBox::number(r))
    });
    let pool_c = Rc::clone(pool);
    set_fn(interp, bctor, "copyBytesFrom", 3, move |cx, _t, args| {
        let pool = &pool_c;
        let view = arg(args, 0);
        let Some((kind, count)) = cx.typed_array_info(view) else {
            return Err(arg_type(cx, "view", "an instance of TypedArray", view));
        };
        let el = [1usize, 1, 1, 2, 2, 4, 4, 4, 8, 8, 8, 2]
            .get(usize::from(kind))
            .copied()
            .unwrap_or(1);
        let (o, l) = (arg(args, 1), arg(args, 2));
        let mut start = 0usize;
        let mut end = count;
        if !o.is_undefined() {
            let n = validate_int(cx, o, "offset", 0.0)?;
            if n >= count as f64 {
                return make_buffer(cx, Vec::new());
            }
            start = n as usize;
        }
        if !l.is_undefined() {
            let n = validate_int(cx, l, "length", 0.0)?;
            end = (start as f64 + n).min(count as f64) as usize;
        }
        let bytes = cx
            .with_bytes(view, |b| {
                b.get(start * el..end.max(start) * el)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        pooled(cx, pool, bytes)
    });
}

/// Node's `validateInteger(value, name, min)`.
fn validate_int(cx: &mut Ctx<'_>, v: NanBox, name: &str, min: f64) -> Result<f64, NanBox> {
    let Some(n) = v.as_number() else {
        return Err(arg_type(cx, name, "of type number", v));
    };
    if n.fract() != 0.0 || !n.is_finite() {
        return Err(out_of_range(cx, name, "an integer", v));
    }
    if n < min || n > 9_007_199_254_740_991.0 {
        let range = format!(">= {} && <= 9007199254740991", num_str(cx, min));
        return Err(out_of_range(cx, name, &range, v));
    }
    Ok(n)
}

/// Node's `adjustOffset` for `slice` / `subarray`.
fn adjust_offset(n: f64, len: usize) -> usize {
    let n = n.trunc();
    if n == 0.0 || n.is_nan() {
        return 0;
    }
    if n < 0.0 {
        let v = n + len as f64;
        return if v > 0.0 { v as usize } else { 0 };
    }
    if n < len as f64 { n as usize } else { len }
}

fn install_proto(interp: &mut Interp, proto: crate::heap::Handle) {
    set_fn_aliased(
        interp,
        proto,
        &["toString".into(), "toLocaleString".into()],
        3,
        buf_to_string,
    );
    set_fn(interp, proto, "toJSON", 0, |cx, this, _args| {
        let bytes = read_bytes(cx, this);
        let data: Vec<NanBox> = bytes
            .iter()
            .map(|&b| NanBox::number(f64::from(b)))
            .collect();
        let arr = cx.new_array(data);
        let o = cx.new_object();
        let ty = cx.string("Buffer");
        cx.set(o, "type", ty);
        cx.set(o, "data", arr);
        Ok(o)
    });
    // `slice` / `subarray` share the backing store.
    for name in ["slice", "subarray"] {
        set_fn(interp, proto, name, 2, |cx, this, args| {
            let Some((ab, base, len)) = cx.view_parts(this) else {
                return Err(cx.type_error("this is not a typed array."));
            };
            let s = arg(args, 0);
            let s = if s.is_undefined() {
                0.0
            } else {
                cx.to_number(s)?
            };
            let start = adjust_offset(s, len);
            let e = arg(args, 1);
            let end = if e.is_undefined() {
                len
            } else {
                let n = cx.to_number(e)?;
                adjust_offset(n, len)
            };
            let n = end.saturating_sub(start);
            make_view(cx, ab, base + start, n)
        });
    }
    set_fn(interp, proto, "equals", 1, |cx, this, args| {
        let other = arg(args, 0);
        if !is_uint8_array(cx, other) {
            return Err(arg_type(cx, "otherBuffer", BUF_OR_U8, other));
        }
        let b = cx.copy_bytes(other).unwrap_or_default();
        let same = cx.with_bytes(this, |a| a == b.as_slice()).unwrap_or(false);
        Ok(NanBox::boolean(same))
    });
    set_fn(interp, proto, "compare", 5, buf_compare);
    set_fn(interp, proto, "write", 4, buf_write);
    set_fn(interp, proto, "fill", 4, |cx, this, args| {
        fill_impl(
            cx,
            this,
            arg(args, 0),
            arg(args, 1),
            arg(args, 2),
            arg(args, 3),
        )
    });
    set_fn(interp, proto, "copy", 4, buf_copy);
    set_fn(interp, proto, "indexOf", 3, |cx, this, args| {
        Ok(NanBox::number(index_of(cx, this, args, true)? as f64))
    });
    set_fn(interp, proto, "lastIndexOf", 3, |cx, this, args| {
        Ok(NanBox::number(index_of(cx, this, args, false)? as f64))
    });
    set_fn(interp, proto, "includes", 3, |cx, this, args| {
        Ok(NanBox::boolean(index_of(cx, this, args, true)? != -1))
    });
    for (name, width) in [("swap16", 2usize), ("swap32", 4), ("swap64", 8)] {
        set_fn(interp, proto, name, 0, move |cx, this, _args| {
            let len = this_len(cx, this)?;
            if len % width != 0 {
                let msg = format!("Buffer size must be a multiple of {}-bits", width * 8);
                return Err(coded(cx, Kind::Range, "ERR_INVALID_BUFFER_SIZE", &msg));
            }
            cx.with_bytes_mut(this, |b| {
                b.chunks_exact_mut(width).for_each(<[u8]>::reverse)
            });
            Ok(this)
        });
    }
    // `<encoding>Slice(start, end)` / `<encoding>Write(string, offset, length)`.
    // (Lengths as Node's: the slices declare no parameter, the writes one or
    // none.)
    for (prefix, enc, write_len) in [
        ("utf8", Enc::Utf8, 1),
        ("ucs2", Enc::Utf16le, 0),
        ("latin1", Enc::Latin1, 1),
        ("ascii", Enc::Ascii, 1),
        ("hex", Enc::Hex, 0),
        ("base64", Enc::Base64, 0),
        ("base64url", Enc::Base64Url, 0),
    ] {
        set_fn(
            interp,
            proto,
            &format!("{prefix}Slice"),
            0,
            move |cx, this, args| {
                this_len(cx, this)?;
                // Coerce first (user `valueOf` may resize the buffer), then
                // clamp against the length as it is now.
                let s = arg(args, 0);
                let s = if s.is_undefined() {
                    0.0
                } else {
                    cx.to_number(s)?
                };
                let e = arg(args, 1);
                let e = if e.is_undefined() {
                    None
                } else {
                    Some(cx.to_number(e)?)
                };
                let len = this_len(cx, this)?;
                let e = e.unwrap_or(len as f64);
                let (s, e) = (
                    s.max(0.0).min(len as f64) as usize,
                    e.max(0.0).min(len as f64) as usize,
                );
                if e <= s {
                    return Ok(cx.string(""));
                }
                slice_to_js(cx, this, s, e, enc)
            },
        );
        // (Node's `utf8Write` / `latin1Write` / `asciiWrite` are anonymous.)
        let key = format!("{prefix}Write");
        let fn_name = if write_len == 1 { "" } else { key.as_str() };
        let write = interp.register_fn(fn_name, write_len, move |cx, this, args| {
            this_len(cx, this)?;
            // Coerce both numbers (user `valueOf` may resize the buffer) before
            // reading the length they are checked against.
            let o = arg(args, 1);
            let o = if o.is_undefined() {
                0.0
            } else {
                cx.to_number(o)?
            };
            let l = arg(args, 2);
            let l = if l.is_undefined() {
                None
            } else {
                Some(cx.to_number(l)?)
            };
            let len = this_len(cx, this)?;
            if !(0.0..=len as f64).contains(&o) {
                return Err(coded(
                    cx,
                    Kind::Range,
                    "ERR_BUFFER_OUT_OF_BOUNDS",
                    "\"offset\" is outside of buffer bounds",
                ));
            }
            let max = l.map_or(len, |l| l.max(0.0) as usize);
            write_str(cx, this, arg(args, 0), o as usize, max, enc)
        });
        interp.realm_mut().set_property(proto, &key, write);
    }
    install_inspect(interp, proto);
    install_numeric(interp, proto);
}

fn install_numeric(interp: &mut Interp, proto: crate::heap::Handle) {
    // Fixed-width integers: (stem, width, signed); each in LE and BE (the
    // 8-bit ones without an endianness suffix), plus the `Uint` aliases.
    for (stem, width, signed) in [
        ("UInt8", 1usize, false),
        ("Int8", 1, true),
        ("UInt16", 2, false),
        ("Int16", 2, true),
        ("UInt32", 4, false),
        ("Int32", 4, true),
    ] {
        let ends: &[(&str, bool)] = if width == 1 {
            &[("", true)]
        } else {
            &[("LE", true), ("BE", false)]
        };
        for &(suffix, le) in ends {
            let mut names = vec![format!("{stem}{suffix}")];
            if let Some(bits) = stem.strip_prefix("UInt") {
                names.push(format!("Uint{bits}{suffix}"));
            }
            // (Node's `offset = 0` default: one declared parameter less.)
            let reads: Vec<String> = names.iter().map(|n| format!("read{n}")).collect();
            set_fn_aliased(interp, proto, &reads, 0, move |cx, this, args| {
                read_int(cx, this, arg(args, 0), width, signed, le)
            });
            let writes: Vec<String> = names.iter().map(|n| format!("write{n}")).collect();
            set_fn_aliased(interp, proto, &writes, 1, move |cx, this, args| {
                write_int(cx, this, arg(args, 0), arg(args, 1), width, signed, le)
            });
        }
    }
    // Variable width (1..=6 bytes).
    for (stems, signed) in [(&["UInt", "Uint"][..], false), (&["Int"][..], true)] {
        for (suffix, le) in [("LE", true), ("BE", false)] {
            let reads: Vec<String> = stems.iter().map(|s| format!("read{s}{suffix}")).collect();
            let writes: Vec<String> = stems.iter().map(|s| format!("write{s}{suffix}")).collect();
            set_fn_aliased(interp, proto, &reads, 2, move |cx, this, args| {
                let off = arg(args, 0);
                if off.is_undefined() {
                    return Err(arg_type(cx, "offset", "of type number", off));
                }
                let w = var_width(cx, arg(args, 1))?;
                read_int(cx, this, off, w, signed, le)
            });
            set_fn_aliased(interp, proto, &writes, 3, move |cx, this, args| {
                let w = var_width(cx, arg(args, 2))?;
                write_int(cx, this, arg(args, 0), arg(args, 1), w, signed, le)
            });
        }
    }
    for (stem, width) in [("Float", 4usize), ("Double", 8)] {
        for (suffix, le) in [("LE", true), ("BE", false)] {
            set_fn(
                interp,
                proto,
                &format!("read{stem}{suffix}"),
                0,
                move |cx, this, args| read_float(cx, this, arg(args, 0), width, le),
            );
            set_fn(
                interp,
                proto,
                &format!("write{stem}{suffix}"),
                1,
                move |cx, this, args| write_float(cx, this, arg(args, 0), arg(args, 1), width, le),
            );
        }
    }
    for (stems, signed) in [
        (&["BigInt64"][..], true),
        (&["BigUInt64", "BigUint64"][..], false),
    ] {
        for (suffix, le) in [("LE", true), ("BE", false)] {
            let reads: Vec<String> = stems.iter().map(|s| format!("read{s}{suffix}")).collect();
            let writes: Vec<String> = stems.iter().map(|s| format!("write{s}{suffix}")).collect();
            set_fn_aliased(interp, proto, &reads, 0, move |cx, this, args| {
                read_big(cx, this, arg(args, 0), signed, le)
            });
            set_fn_aliased(interp, proto, &writes, 1, move |cx, this, args| {
                write_big(cx, this, arg(args, 0), arg(args, 1), signed, le)
            });
        }
    }
}

// ===========================================================================
// node:buffer extras
// ===========================================================================

/// The encodings `transcode` converts between.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tc {
    Utf8,
    Ucs2,
    Latin1,
    Ascii,
}

fn transcode_enc(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Tc>, NanBox> {
    let enc = match normalize_encoding(cx, v)? {
        Some(e) => Some(e),
        None if is_string(cx, v) => None,
        None => {
            let s = cx.to_string(v)?;
            Enc::parse(&s)
        }
    };
    Ok(match enc {
        Some(Enc::Utf8) => Some(Tc::Utf8),
        Some(Enc::Utf16le) => Some(Tc::Ucs2),
        Some(Enc::Latin1) => Some(Tc::Latin1),
        Some(Enc::Ascii) => Some(Tc::Ascii),
        _ => None,
    })
}

/// Code points → `latin1` / `ascii` bytes, `?` for what does not fit.
fn narrow(cps: impl Iterator<Item = u32>, limit: u32) -> Vec<u8> {
    cps.map(|c| if c <= limit { c as u8 } else { b'?' })
        .collect()
}

/// UTF-16 units → code points, a lone surrogate as `U+FFFD`.
fn utf16_code_points(units: &[u16]) -> Vec<u32> {
    char::decode_utf16(units.iter().copied())
        .map(|r| r.map_or(0xFFFD, u32::from))
        .collect()
}

/// `transcode(source, fromEnc, toEnc)`; `Err` names the ICU error.
fn transcode_bytes(src: &[u8], from: Tc, to: Tc) -> Result<Vec<u8>, &'static str> {
    if from == to {
        return Ok(src.to_vec());
    }
    let units = |b: &[u8]| -> Vec<u16> {
        b.as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_le_bytes(p))
            .collect()
    };
    let ucs2_out = |it: &mut dyn Iterator<Item = u16>| -> Vec<u8> {
        let mut out = Vec::new();
        for u in it {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out
    };
    Ok(match (from, to) {
        (Tc::Utf8, Tc::Ucs2) => {
            let s = core::str::from_utf8(src).map_err(|_| "U_INVALID_CHAR_FOUND")?;
            ucs2_out(&mut s.encode_utf16())
        }
        (Tc::Utf8, t) => {
            let s = String::from_utf8_lossy(src);
            narrow(
                s.chars().map(u32::from),
                if t == Tc::Ascii { 0x7F } else { 0xFF },
            )
        }
        (Tc::Ucs2, Tc::Utf8) => {
            let s = String::from_utf16(&units(src)).map_err(|_| "U_INVALID_CHAR_FOUND")?;
            s.into_bytes()
        }
        (Tc::Ucs2, t) => narrow(
            utf16_code_points(&units(src)).into_iter(),
            if t == Tc::Ascii { 0x7F } else { 0xFF },
        ),
        (Tc::Latin1 | Tc::Ascii, Tc::Ucs2) => ucs2_out(&mut src.iter().map(|&b| u16::from(b))),
        (Tc::Latin1, Tc::Utf8) => src
            .iter()
            .map(|&b| char::from(b))
            .collect::<String>()
            .into_bytes(),
        (Tc::Ascii, Tc::Utf8) => src
            .iter()
            .map(|&b| if b < 0x80 { char::from(b) } else { '\u{FFFD}' })
            .collect::<String>()
            .into_bytes(),
        (Tc::Latin1, Tc::Ascii) | (Tc::Ascii, Tc::Latin1) => src
            .iter()
            .map(|&b| if b < 0x80 { b } else { b'?' })
            .collect(),
        _ => src.to_vec(),
    })
}

/// The `input` of `isUtf8` / `isAscii`: an `ArrayBuffer` or typed array.
fn validation_input(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
    match cx.buffer_kind(v) {
        Some(crate::nbexec::BufferKind::DataView) | None => Err(arg_type(
            cx,
            "input",
            "an instance of ArrayBuffer, Buffer, or TypedArray",
            v,
        )),
        Some(_) => Ok(cx.copy_bytes(v).unwrap_or_default()),
    }
}

fn install_module(interp: &mut Interp) {
    let m = interp.realm_mut().new_object();
    set_fn(interp, m, "transcode", 3, |cx, _t, args| {
        let src = arg(args, 0);
        if !is_uint8_array(cx, src) {
            return Err(arg_type(cx, "source", BUF_OR_U8, src));
        }
        let bytes = cx.copy_bytes(src).unwrap_or_default();
        if bytes.is_empty() {
            return make_buffer(cx, Vec::new());
        }
        let from = transcode_enc(cx, arg(args, 1))?;
        let to = transcode_enc(cx, arg(args, 2))?;
        let r = match (from, to) {
            (Some(f), Some(t)) => transcode_bytes(&bytes, f, t),
            _ => Err("U_ILLEGAL_ARGUMENT_ERROR"),
        };
        match r {
            Ok(out) => make_buffer(cx, out),
            Err(code) => {
                let e = coded(
                    cx,
                    Kind::Error,
                    code,
                    &format!("Unable to transcode Buffer [{code}]"),
                );
                Err(e)
            }
        }
    });
    set_fn(interp, m, "isUtf8", 1, |cx, _t, args| {
        let b = validation_input(cx, arg(args, 0))?;
        Ok(NanBox::boolean(core::str::from_utf8(&b).is_ok()))
    });
    set_fn(interp, m, "isAscii", 1, |cx, _t, args| {
        let b = validation_input(cx, arg(args, 0))?;
        Ok(NanBox::boolean(b.is_ascii()))
    });
    // (Deprecated, as Node's: a function inheriting `Uint8Array`, whose
    // own `prototype` its buffers do not inherit.)
    let slow = interp.register_constructor("SlowBuffer", 1, |cx, _t, args| {
        let n = size_arg(cx, arg(args, 0))?;
        let v = zeroed(cx, n)?;
        make_buffer(cx, v)
    });
    if let Some(sh) = slow.as_handle().map(crate::heap::Handle::from_raw) {
        let u8 = interp.intrinsic_global("Uint8Array");
        let u8proto = interp.intrinsic_proto("Uint8Array");
        let realm = interp.realm_mut();
        realm.set_property(m, "SlowBuffer", slow);
        realm.mark_hidden(sh, "prototype");
        realm.set_non_configurable_property(sh, "prototype");
        if let Some(u8) = u8.and_then(|v| v.as_handle()) {
            realm.set_object_proto(sh, Some(crate::heap::Handle::from_raw(u8)));
        }
        if let Some(sp) = realm
            .get_property(sh, "prototype")
            .and_then(|v| v.as_handle())
        {
            realm.set_object_proto(crate::heap::Handle::from_raw(sp), u8proto);
        }
    }
    install_inspect_max(interp, m);
    let realm = interp.realm_mut();
    realm.set_property(m, "kMaxLength", NanBox::number(K_MAX_LENGTH));
    realm.set_property(m, "kStringMaxLength", NanBox::number(K_STRING_MAX_LENGTH));
    let constants = realm.new_object();
    realm.set_property(constants, "MAX_LENGTH", NanBox::number(K_MAX_LENGTH));
    realm.set_property(
        constants,
        "MAX_STRING_LENGTH",
        NanBox::number(K_STRING_MAX_LENGTH),
    );
    realm.set_property(m, "constants", NanBox::handle(constants.to_raw()));
    // (Read-only, as Node's.)
    for (o, k) in [
        (constants, "MAX_LENGTH"),
        (constants, "MAX_STRING_LENGTH"),
        (m, "constants"),
    ] {
        realm.set_readonly_property(o, k);
    }
    if let Some(g) = interp.global_object() {
        interp
            .realm_mut()
            .set_hidden_property(g, MODULE_KEY, NanBox::handle(m.to_raw()));
    }
}

/// The `node:buffer` extras object (`transcode`, `isUtf8`, ...), if the
/// `Buffer` global was installed.
pub(crate) fn module_extras(interp: &Interp) -> Option<NanBox> {
    let g = interp.global_object()?;
    interp.realm().get_property(g, MODULE_KEY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_forgiving() {
        assert_eq!(b64_decode(b"aGVsbG8="), b"hello");
        assert_eq!(b64_decode(b"aGV sbG8"), b"hello");
        assert_eq!(b64_decode(b"aG=VsbG8"), b"h");
        assert_eq!(b64_decode(b"a"), b"");
        assert_eq!(b64_decode(b"abc"), [0x69, 0xb7]);
        assert_eq!(b64_encode(&[0xfb, 0xff], true), b"-_8");
        assert_eq!(b64_encode(&[0xfb, 0xff], false), b"+/8=");
    }

    #[test]
    fn hex_stops_at_invalid_pairs() {
        assert_eq!(hex_decode(b"abc"), [0xab]);
        assert_eq!(hex_decode(b"12zz34"), [0x12]);
        assert_eq!(hex_encode(&[0, 0xff]), b"00ff");
    }

    #[test]
    fn lone_surrogates() {
        // "a\uD800b" in WTF-8.
        let s = [b'a', 0xED, 0xA0, 0x80, b'b'];
        assert_eq!(encode_str(&s, Enc::Utf8), [b'a', 0xEF, 0xBF, 0xBD, b'b']);
        assert_eq!(encode_str(&s, Enc::Utf16le), [b'a', 0, 0, 0xD8, b'b', 0]);
        assert_eq!(encode_str(&s, Enc::Latin1), [b'a', 0, b'b']);
    }

    #[test]
    fn utf8_writes_whole_characters() {
        let b = "h€".as_bytes();
        assert_eq!(write_cut(b, 3, Enc::Utf8), 1);
        assert_eq!(write_cut(b, 4, Enc::Utf8), 4);
        assert_eq!(write_cut(&[1, 2, 3], 3, Enc::Utf16le), 2);
    }

    #[test]
    fn separators() {
        assert_eq!(
            separated("18446744073709551616"),
            "18_446_744_073_709_551_616"
        );
        assert_eq!(separated("-1099511627776"), "-1_099_511_627_776");
        assert_eq!(separated("123"), "123");
    }
}
