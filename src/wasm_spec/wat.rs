//! WebAssembly text format (WAT) → binary: the full module grammar of
//! WebAssembly 2.0 (SIMD included) — every module field and its inline
//! abbreviations (inline imports/exports, inline `elem`/`data`), symbolic
//! identifiers in every index space, type uses with implicit type insertion,
//! flat and folded instructions, labels, and all 2.0 instructions.
//!
//! While encoding it records which post-MVP features a module uses (so the
//! spec harness can report per-proposal pass counts).

use super::numlit::{parse_f32, parse_f64, parse_int, parse_u32};
use super::sexpr::Sx;
use crate::wasm_rt::{FuncType, ValType};
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Feature bit: sign-extension operators.
pub const F_SIGN_EXT: u32 = crate::wasm_rt::FEATURE_SIGN_EXT;
/// Feature bit: non-trapping float-to-int conversions.
pub const F_SAT: u32 = crate::wasm_rt::FEATURE_SAT;
/// Feature bit: multi-value (multiple results, block parameters).
pub const F_MULTI_VALUE: u32 = crate::wasm_rt::FEATURE_MULTI_VALUE;
/// Feature bit: bulk memory / table operations and passive segments.
pub const F_BULK: u32 = crate::wasm_rt::FEATURE_BULK;
/// Feature bit: reference types.
pub const F_REF_TYPES: u32 = crate::wasm_rt::FEATURE_REF_TYPES;
/// Feature bit: fixed-width SIMD.
pub const F_SIMD: u32 = crate::wasm_rt::FEATURE_SIMD;
/// Feature bit: exception handling.
pub const F_EXCEPTIONS: u32 = crate::wasm_rt::FEATURE_EXCEPTIONS;
/// Feature bit: threads (shared memories, atomics).
pub const F_THREADS: u32 = crate::wasm_rt::FEATURE_THREADS;
/// Feature bit: multi-memory.
pub const F_MULTI_MEMORY: u32 = crate::wasm_rt::FEATURE_MULTI_MEMORY;

/// The `0xfe` sub-opcode and natural alignment (log2) of the threads
/// proposal's memory instruction `kw` (`atomic.fence` excluded).
fn atomic_op(kw: &str) -> Option<(u32, u32)> {
    match kw {
        "memory.atomic.notify" => return Some((0, 2)),
        "memory.atomic.wait32" => return Some((1, 2)),
        "memory.atomic.wait64" => return Some((2, 3)),
        _ => {}
    }
    // Seven access shapes per group, in opcode order.
    const SHAPES: [(&str, &str, u32); 7] = [
        ("i32", "", 2),
        ("i64", "", 3),
        ("i32", "8", 0),
        ("i32", "16", 1),
        ("i64", "8", 0),
        ("i64", "16", 1),
        ("i64", "32", 2),
    ];
    let (ty, rest) = kw.split_once(".atomic.")?;
    let (group, suffix) = if let Some(w) = rest.strip_prefix("load") {
        (0, w)
    } else if let Some(w) = rest.strip_prefix("store") {
        (1, w)
    } else {
        let rest = rest.strip_prefix("rmw")?;
        let (w, op) = rest.split_once('.')?;
        let (op, unsigned) = match op.strip_suffix("_u") {
            Some(o) => (o, true),
            None => (op, false),
        };
        if unsigned == w.is_empty() {
            return None;
        }
        let g = ["add", "sub", "and", "or", "xor", "xchg", "cmpxchg"]
            .iter()
            .position(|n| *n == op)?;
        (2 + g as u32, w)
    };
    // Loads of a narrower width carry `_u`; stores and rmw widths do not.
    let width = if group == 0 && !suffix.is_empty() {
        suffix.strip_suffix("_u")?
    } else {
        suffix
    };
    let k = SHAPES
        .iter()
        .position(|(t, w, _)| *t == ty && *w == width)?;
    Some((0x10 + group * 7 + k as u32, SHAPES[k].2))
}

type R<T> = Result<T, String>;

fn e<T>(m: &str) -> R<T> {
    Err(String::from(m))
}

fn is_id(s: &str) -> bool {
    s.starts_with('$') && s.len() > 1
}

fn is_idx(s: &str) -> bool {
    is_id(s) || s.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

/// One index space's symbolic names.
#[derive(Default)]
struct Space {
    names: BTreeMap<String, u32>,
    count: u32,
}

impl Space {
    fn define(&mut self, id: Option<&str>) -> R<u32> {
        let i = self.count;
        if let Some(id) = id {
            if self.names.contains_key(id) {
                return Err(format!("duplicate identifier {id}"));
            }
            self.names.insert(String::from(id), i);
        }
        self.count += 1;
        Ok(i)
    }

    fn resolve(&self, s: &str) -> R<u32> {
        if is_id(s) {
            self.names
                .get(s)
                .copied()
                .ok_or_else(|| format!("unknown identifier {s}"))
        } else {
            parse_u32(s)
        }
    }
}

fn val_type(s: &str) -> R<ValType> {
    Ok(match s {
        "i32" => ValType::I32,
        "i64" => ValType::I64,
        "f32" => ValType::F32,
        "f64" => ValType::F64,
        "funcref" => ValType::FUNCREF,
        "externref" => ValType::EXTERNREF,
        "exnref" => ValType::EXNREF,
        "v128" => ValType::V128,
        _ => return Err(format!("unexpected token {s}")),
    })
}

fn ref_type(s: &str) -> R<ValType> {
    match s {
        "funcref" => Ok(ValType::FUNCREF),
        "externref" => Ok(ValType::EXTERNREF),
        "exnref" => Ok(ValType::EXNREF),
        _ => Err(format!("unexpected token {s}")),
    }
}

fn vt_byte(t: ValType) -> u8 {
    match t {
        ValType::I32 => 0x7f,
        ValType::I64 => 0x7e,
        ValType::F32 => 0x7d,
        ValType::F64 => 0x7c,
        ValType::FUNCREF => 0x70,
        ValType::EXTERNREF => 0x6f,
        ValType::EXNREF => 0x69,
        ValType::V128 => 0x7b,
        ValType::Ref(_) => 0x70,
    }
}

pub(crate) fn leb_u(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

pub(crate) fn leb_i(mut v: i64, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && byte & 0x40 == 0) || (v == -1 && byte & 0x40 != 0);
        out.push(if done { byte } else { byte | 0x80 });
        if done {
            break;
        }
    }
}

fn name_bytes(b: &[u8], out: &mut Vec<u8>) -> R<()> {
    if core::str::from_utf8(b).is_err() {
        return e("malformed UTF-8 encoding");
    }
    leb_u(b.len() as u64, out);
    out.extend_from_slice(b);
    Ok(())
}

/// Numeric instructions `0x45..=0xc4`, by opcode.
const NUMERIC: [&str; 128] = [
    "i32.eqz",
    "i32.eq",
    "i32.ne",
    "i32.lt_s",
    "i32.lt_u",
    "i32.gt_s",
    "i32.gt_u",
    "i32.le_s",
    "i32.le_u",
    "i32.ge_s",
    "i32.ge_u",
    "i64.eqz",
    "i64.eq",
    "i64.ne",
    "i64.lt_s",
    "i64.lt_u",
    "i64.gt_s",
    "i64.gt_u",
    "i64.le_s",
    "i64.le_u",
    "i64.ge_s",
    "i64.ge_u",
    "f32.eq",
    "f32.ne",
    "f32.lt",
    "f32.gt",
    "f32.le",
    "f32.ge",
    "f64.eq",
    "f64.ne",
    "f64.lt",
    "f64.gt",
    "f64.le",
    "f64.ge",
    "i32.clz",
    "i32.ctz",
    "i32.popcnt",
    "i32.add",
    "i32.sub",
    "i32.mul",
    "i32.div_s",
    "i32.div_u",
    "i32.rem_s",
    "i32.rem_u",
    "i32.and",
    "i32.or",
    "i32.xor",
    "i32.shl",
    "i32.shr_s",
    "i32.shr_u",
    "i32.rotl",
    "i32.rotr",
    "i64.clz",
    "i64.ctz",
    "i64.popcnt",
    "i64.add",
    "i64.sub",
    "i64.mul",
    "i64.div_s",
    "i64.div_u",
    "i64.rem_s",
    "i64.rem_u",
    "i64.and",
    "i64.or",
    "i64.xor",
    "i64.shl",
    "i64.shr_s",
    "i64.shr_u",
    "i64.rotl",
    "i64.rotr",
    "f32.abs",
    "f32.neg",
    "f32.ceil",
    "f32.floor",
    "f32.trunc",
    "f32.nearest",
    "f32.sqrt",
    "f32.add",
    "f32.sub",
    "f32.mul",
    "f32.div",
    "f32.min",
    "f32.max",
    "f32.copysign",
    "f64.abs",
    "f64.neg",
    "f64.ceil",
    "f64.floor",
    "f64.trunc",
    "f64.nearest",
    "f64.sqrt",
    "f64.add",
    "f64.sub",
    "f64.mul",
    "f64.div",
    "f64.min",
    "f64.max",
    "f64.copysign",
    "i32.wrap_i64",
    "i32.trunc_f32_s",
    "i32.trunc_f32_u",
    "i32.trunc_f64_s",
    "i32.trunc_f64_u",
    "i64.extend_i32_s",
    "i64.extend_i32_u",
    "i64.trunc_f32_s",
    "i64.trunc_f32_u",
    "i64.trunc_f64_s",
    "i64.trunc_f64_u",
    "f32.convert_i32_s",
    "f32.convert_i32_u",
    "f32.convert_i64_s",
    "f32.convert_i64_u",
    "f32.demote_f64",
    "f64.convert_i32_s",
    "f64.convert_i32_u",
    "f64.convert_i64_s",
    "f64.convert_i64_u",
    "f64.promote_f32",
    "i32.reinterpret_f32",
    "i64.reinterpret_f64",
    "f32.reinterpret_i32",
    "f64.reinterpret_i64",
    "i32.extend8_s",
    "i32.extend16_s",
    "i64.extend8_s",
    "i64.extend16_s",
    "i64.extend32_s",
];

/// Memory instructions `0x28..=0x3e`, by opcode, with their natural
/// alignment (log2).
const MEMORY: [(&str, u32); 23] = [
    ("i32.load", 2),
    ("i64.load", 3),
    ("f32.load", 2),
    ("f64.load", 3),
    ("i32.load8_s", 0),
    ("i32.load8_u", 0),
    ("i32.load16_s", 1),
    ("i32.load16_u", 1),
    ("i64.load8_s", 0),
    ("i64.load8_u", 0),
    ("i64.load16_s", 1),
    ("i64.load16_u", 1),
    ("i64.load32_s", 2),
    ("i64.load32_u", 2),
    ("i32.store", 2),
    ("i64.store", 3),
    ("f32.store", 2),
    ("f64.store", 3),
    ("i32.store8", 0),
    ("i32.store16", 1),
    ("i64.store8", 0),
    ("i64.store16", 1),
    ("i64.store32", 2),
];

/// SIMD instructions without immediates: `(name, 0xfd sub-opcode)`.
const SIMD_PLAIN: &[(&str, u32)] = &[
    ("i8x16.relaxed_swizzle", 0x100),
    ("i32x4.relaxed_trunc_f32x4_s", 0x101),
    ("i32x4.relaxed_trunc_f32x4_u", 0x102),
    ("i32x4.relaxed_trunc_f64x2_s_zero", 0x103),
    ("i32x4.relaxed_trunc_f64x2_u_zero", 0x104),
    ("f32x4.relaxed_madd", 0x105),
    ("f32x4.relaxed_nmadd", 0x106),
    ("f64x2.relaxed_madd", 0x107),
    ("f64x2.relaxed_nmadd", 0x108),
    ("i8x16.relaxed_laneselect", 0x109),
    ("i16x8.relaxed_laneselect", 0x10a),
    ("i32x4.relaxed_laneselect", 0x10b),
    ("i64x2.relaxed_laneselect", 0x10c),
    ("f32x4.relaxed_min", 0x10d),
    ("f32x4.relaxed_max", 0x10e),
    ("f64x2.relaxed_min", 0x10f),
    ("f64x2.relaxed_max", 0x110),
    ("i16x8.relaxed_q15mulr_s", 0x111),
    ("i16x8.relaxed_dot_i8x16_i7x16_s", 0x112),
    ("i32x4.relaxed_dot_i8x16_i7x16_add_s", 0x113),
    ("i8x16.swizzle", 14),
    ("i8x16.splat", 15),
    ("i16x8.splat", 16),
    ("i32x4.splat", 17),
    ("i64x2.splat", 18),
    ("f32x4.splat", 19),
    ("f64x2.splat", 20),
    ("i8x16.eq", 35),
    ("i8x16.ne", 36),
    ("i8x16.lt_s", 37),
    ("i8x16.lt_u", 38),
    ("i8x16.gt_s", 39),
    ("i8x16.gt_u", 40),
    ("i8x16.le_s", 41),
    ("i8x16.le_u", 42),
    ("i8x16.ge_s", 43),
    ("i8x16.ge_u", 44),
    ("i16x8.eq", 45),
    ("i16x8.ne", 46),
    ("i16x8.lt_s", 47),
    ("i16x8.lt_u", 48),
    ("i16x8.gt_s", 49),
    ("i16x8.gt_u", 50),
    ("i16x8.le_s", 51),
    ("i16x8.le_u", 52),
    ("i16x8.ge_s", 53),
    ("i16x8.ge_u", 54),
    ("i32x4.eq", 55),
    ("i32x4.ne", 56),
    ("i32x4.lt_s", 57),
    ("i32x4.lt_u", 58),
    ("i32x4.gt_s", 59),
    ("i32x4.gt_u", 60),
    ("i32x4.le_s", 61),
    ("i32x4.le_u", 62),
    ("i32x4.ge_s", 63),
    ("i32x4.ge_u", 64),
    ("f32x4.eq", 65),
    ("f32x4.ne", 66),
    ("f32x4.lt", 67),
    ("f32x4.gt", 68),
    ("f32x4.le", 69),
    ("f32x4.ge", 70),
    ("f64x2.eq", 71),
    ("f64x2.ne", 72),
    ("f64x2.lt", 73),
    ("f64x2.gt", 74),
    ("f64x2.le", 75),
    ("f64x2.ge", 76),
    ("v128.not", 77),
    ("v128.and", 78),
    ("v128.andnot", 79),
    ("v128.or", 80),
    ("v128.xor", 81),
    ("v128.bitselect", 82),
    ("v128.any_true", 83),
    ("f32x4.demote_f64x2_zero", 94),
    ("f64x2.promote_low_f32x4", 95),
    ("i8x16.abs", 96),
    ("i8x16.neg", 97),
    ("i8x16.popcnt", 98),
    ("i8x16.all_true", 99),
    ("i8x16.bitmask", 100),
    ("i8x16.narrow_i16x8_s", 101),
    ("i8x16.narrow_i16x8_u", 102),
    ("f32x4.ceil", 103),
    ("f32x4.floor", 104),
    ("f32x4.trunc", 105),
    ("f32x4.nearest", 106),
    ("i8x16.shl", 107),
    ("i8x16.shr_s", 108),
    ("i8x16.shr_u", 109),
    ("i8x16.add", 110),
    ("i8x16.add_sat_s", 111),
    ("i8x16.add_sat_u", 112),
    ("i8x16.sub", 113),
    ("i8x16.sub_sat_s", 114),
    ("i8x16.sub_sat_u", 115),
    ("f64x2.ceil", 116),
    ("f64x2.floor", 117),
    ("i8x16.min_s", 118),
    ("i8x16.min_u", 119),
    ("i8x16.max_s", 120),
    ("i8x16.max_u", 121),
    ("f64x2.trunc", 122),
    ("i8x16.avgr_u", 123),
    ("i16x8.extadd_pairwise_i8x16_s", 124),
    ("i16x8.extadd_pairwise_i8x16_u", 125),
    ("i32x4.extadd_pairwise_i16x8_s", 126),
    ("i32x4.extadd_pairwise_i16x8_u", 127),
    ("i16x8.abs", 128),
    ("i16x8.neg", 129),
    ("i16x8.q15mulr_sat_s", 130),
    ("i16x8.all_true", 131),
    ("i16x8.bitmask", 132),
    ("i16x8.narrow_i32x4_s", 133),
    ("i16x8.narrow_i32x4_u", 134),
    ("i16x8.extend_low_i8x16_s", 135),
    ("i16x8.extend_high_i8x16_s", 136),
    ("i16x8.extend_low_i8x16_u", 137),
    ("i16x8.extend_high_i8x16_u", 138),
    ("i16x8.shl", 139),
    ("i16x8.shr_s", 140),
    ("i16x8.shr_u", 141),
    ("i16x8.add", 142),
    ("i16x8.add_sat_s", 143),
    ("i16x8.add_sat_u", 144),
    ("i16x8.sub", 145),
    ("i16x8.sub_sat_s", 146),
    ("i16x8.sub_sat_u", 147),
    ("f64x2.nearest", 148),
    ("i16x8.mul", 149),
    ("i16x8.min_s", 150),
    ("i16x8.min_u", 151),
    ("i16x8.max_s", 152),
    ("i16x8.max_u", 153),
    ("i16x8.avgr_u", 155),
    ("i16x8.extmul_low_i8x16_s", 156),
    ("i16x8.extmul_high_i8x16_s", 157),
    ("i16x8.extmul_low_i8x16_u", 158),
    ("i16x8.extmul_high_i8x16_u", 159),
    ("i32x4.abs", 160),
    ("i32x4.neg", 161),
    ("i32x4.all_true", 163),
    ("i32x4.bitmask", 164),
    ("i32x4.extend_low_i16x8_s", 167),
    ("i32x4.extend_high_i16x8_s", 168),
    ("i32x4.extend_low_i16x8_u", 169),
    ("i32x4.extend_high_i16x8_u", 170),
    ("i32x4.shl", 171),
    ("i32x4.shr_s", 172),
    ("i32x4.shr_u", 173),
    ("i32x4.add", 174),
    ("i32x4.sub", 177),
    ("i32x4.mul", 181),
    ("i32x4.min_s", 182),
    ("i32x4.min_u", 183),
    ("i32x4.max_s", 184),
    ("i32x4.max_u", 185),
    ("i32x4.dot_i16x8_s", 186),
    ("i32x4.extmul_low_i16x8_s", 188),
    ("i32x4.extmul_high_i16x8_s", 189),
    ("i32x4.extmul_low_i16x8_u", 190),
    ("i32x4.extmul_high_i16x8_u", 191),
    ("i64x2.abs", 192),
    ("i64x2.neg", 193),
    ("i64x2.all_true", 195),
    ("i64x2.bitmask", 196),
    ("i64x2.extend_low_i32x4_s", 199),
    ("i64x2.extend_high_i32x4_s", 200),
    ("i64x2.extend_low_i32x4_u", 201),
    ("i64x2.extend_high_i32x4_u", 202),
    ("i64x2.shl", 203),
    ("i64x2.shr_s", 204),
    ("i64x2.shr_u", 205),
    ("i64x2.add", 206),
    ("i64x2.sub", 209),
    ("i64x2.mul", 213),
    ("i64x2.eq", 214),
    ("i64x2.ne", 215),
    ("i64x2.lt_s", 216),
    ("i64x2.gt_s", 217),
    ("i64x2.le_s", 218),
    ("i64x2.ge_s", 219),
    ("i64x2.extmul_low_i32x4_s", 220),
    ("i64x2.extmul_high_i32x4_s", 221),
    ("i64x2.extmul_low_i32x4_u", 222),
    ("i64x2.extmul_high_i32x4_u", 223),
    ("f32x4.abs", 224),
    ("f32x4.neg", 225),
    ("f32x4.sqrt", 227),
    ("f32x4.add", 228),
    ("f32x4.sub", 229),
    ("f32x4.mul", 230),
    ("f32x4.div", 231),
    ("f32x4.min", 232),
    ("f32x4.max", 233),
    ("f32x4.pmin", 234),
    ("f32x4.pmax", 235),
    ("f64x2.abs", 236),
    ("f64x2.neg", 237),
    ("f64x2.sqrt", 239),
    ("f64x2.add", 240),
    ("f64x2.sub", 241),
    ("f64x2.mul", 242),
    ("f64x2.div", 243),
    ("f64x2.min", 244),
    ("f64x2.max", 245),
    ("f64x2.pmin", 246),
    ("f64x2.pmax", 247),
    ("i32x4.trunc_sat_f32x4_s", 248),
    ("i32x4.trunc_sat_f32x4_u", 249),
    ("f32x4.convert_i32x4_s", 250),
    ("f32x4.convert_i32x4_u", 251),
    ("i32x4.trunc_sat_f64x2_s_zero", 252),
    ("i32x4.trunc_sat_f64x2_u_zero", 253),
    ("f64x2.convert_low_i32x4_s", 254),
    ("f64x2.convert_low_i32x4_u", 255),
];

/// SIMD lane extract/replace instructions (immediate: a lane index).
const SIMD_LANE: &[(&str, u32)] = &[
    ("i8x16.extract_lane_s", 21),
    ("i8x16.extract_lane_u", 22),
    ("i8x16.replace_lane", 23),
    ("i16x8.extract_lane_s", 24),
    ("i16x8.extract_lane_u", 25),
    ("i16x8.replace_lane", 26),
    ("i32x4.extract_lane", 27),
    ("i32x4.replace_lane", 28),
    ("i64x2.extract_lane", 29),
    ("i64x2.replace_lane", 30),
    ("f32x4.extract_lane", 31),
    ("f32x4.replace_lane", 32),
    ("f64x2.extract_lane", 33),
    ("f64x2.replace_lane", 34),
];

/// SIMD memory instructions: `(name, sub-opcode, natural alignment log2)`;
/// sub-opcodes `84..=91` also take a lane index after the memarg.
const SIMD_MEM: &[(&str, u32, u32)] = &[
    ("v128.load", 0, 4),
    ("v128.load8x8_s", 1, 3),
    ("v128.load8x8_u", 2, 3),
    ("v128.load16x4_s", 3, 3),
    ("v128.load16x4_u", 4, 3),
    ("v128.load32x2_s", 5, 3),
    ("v128.load32x2_u", 6, 3),
    ("v128.load8_splat", 7, 0),
    ("v128.load16_splat", 8, 1),
    ("v128.load32_splat", 9, 2),
    ("v128.load64_splat", 10, 3),
    ("v128.store", 11, 4),
    ("v128.load8_lane", 84, 0),
    ("v128.load16_lane", 85, 1),
    ("v128.load32_lane", 86, 2),
    ("v128.load64_lane", 87, 3),
    ("v128.store8_lane", 88, 0),
    ("v128.store16_lane", 89, 1),
    ("v128.store32_lane", 90, 2),
    ("v128.store64_lane", 91, 3),
    ("v128.load32_zero", 92, 2),
    ("v128.load64_zero", 93, 3),
];

const TRUNC_SAT: [&str; 8] = [
    "i32.trunc_sat_f32_s",
    "i32.trunc_sat_f32_u",
    "i32.trunc_sat_f64_s",
    "i32.trunc_sat_f64_u",
    "i64.trunc_sat_f32_s",
    "i64.trunc_sat_f32_u",
    "i64.trunc_sat_f64_s",
    "i64.trunc_sat_f64_u",
];

/// The module being compiled: index spaces and the type table.
struct Ctx {
    types: Vec<FuncType>,
    type_names: Space,
    funcs: Space,
    tables: Space,
    mems: Space,
    globals: Space,
    elems: Space,
    datas: Space,
    tags: Space,
    features: u32,
    uses_data_ops: bool,
}

/// A function body's local names and label stack.
struct FuncCtx {
    locals: Space,
    labels: Vec<Option<String>>,
}

/// A parsed type use: explicit type index, parameters (with names) and
/// results.
struct TypeUse {
    type_ref: Option<String>,
    params: Vec<(Option<String>, ValType)>,
    results: Vec<ValType>,
}

/// Named parameters of a type use.
type Params = Vec<(Option<String>, ValType)>;

/// A list cursor.
pub(crate) struct Cur<'a> {
    items: &'a [Sx],
    pos: usize,
}

impl<'a> Cur<'a> {
    pub(crate) fn new(items: &'a [Sx], pos: usize) -> Self {
        Cur { items, pos }
    }
    fn peek(&self) -> Option<&'a Sx> {
        self.items.get(self.pos)
    }
    fn peek_atom(&self) -> Option<&'a str> {
        self.peek().and_then(Sx::atom)
    }
    fn peek_head(&self) -> Option<&'a str> {
        self.peek().and_then(Sx::head)
    }
    fn next(&mut self) -> Option<&'a Sx> {
        let x = self.items.get(self.pos);
        if x.is_some() {
            self.pos += 1;
        }
        x
    }
    fn done(&self) -> bool {
        self.pos >= self.items.len()
    }
    /// Consumes an `$id` atom if present.
    fn id(&mut self) -> Option<&'a str> {
        match self.peek_atom() {
            Some(a) if is_id(a) => {
                self.pos += 1;
                Some(a)
            }
            _ => None,
        }
    }
    /// Whether another index atom follows the next one, past any
    /// `offset=`/`align=` (so the next one is a memory index, not a lane).
    fn later_index(&self) -> bool {
        self.items[self.pos + 1..]
            .iter()
            .map_while(Sx::atom)
            .find(|a| !a.starts_with("offset=") && !a.starts_with("align="))
            .is_some_and(is_idx)
    }
    /// Consumes an index (number or `$id`) atom if present.
    fn idx(&mut self) -> Option<&'a str> {
        match self.peek_atom() {
            Some(a) if is_idx(a) => {
                self.pos += 1;
                Some(a)
            }
            _ => None,
        }
    }
    fn atom(&mut self) -> R<&'a str> {
        match self.next() {
            Some(Sx::Atom(a)) => Ok(a),
            _ => e("unexpected token"),
        }
    }
    fn string(&mut self) -> R<&'a [u8]> {
        match self.next() {
            Some(Sx::Str(s)) => Ok(s),
            _ => e("unexpected token"),
        }
    }
    fn end(&self) -> R<()> {
        if self.done() {
            Ok(())
        } else {
            e("unexpected token")
        }
    }
}

/// Section byte buffers with their element counts.
#[derive(Default)]
struct Sec {
    bytes: Vec<u8>,
    count: u32,
}

impl Sec {
    fn add(&mut self, f: impl FnOnce(&mut Vec<u8>)) {
        f(&mut self.bytes);
        self.count += 1;
    }
}

/// Compiles the fields of a text module (the items after `module` and its
/// optional id) to a binary module, returning it with its feature bits.
pub(crate) fn compile(fields: &[Sx]) -> R<(Vec<u8>, u32)> {
    let mut cx = Ctx {
        types: Vec::new(),
        type_names: Space::default(),
        funcs: Space::default(),
        tables: Space::default(),
        mems: Space::default(),
        globals: Space::default(),
        elems: Space::default(),
        datas: Space::default(),
        tags: Space::default(),
        features: 0,
        uses_data_ops: false,
    };
    // Pass 1: types first (type uses may refer forward), then every other
    // index space in field order, enforcing imports-before-definitions.
    for f in fields {
        if f.head() == Some("type") {
            let l = f.list().unwrap_or(&[]);
            let mut c = Cur::new(l, 1);
            let id = c.id();
            let ft = match c.next() {
                Some(Sx::List(fl, _)) if fl.first().and_then(Sx::atom) == Some("func") => {
                    let mut fc = Cur::new(fl, 1);
                    let tu = parse_typeuse(&mut fc, true, false)?;
                    fc.end()?;
                    FuncType {
                        params: tu.params.into_iter().map(|p| p.1).collect(),
                        results: tu.results,
                    }
                }
                _ => return e("unexpected token"),
            };
            c.end()?;
            cx.type_names.define(id)?;
            if ft.results.len() > 1 {
                cx.features |= F_MULTI_VALUE;
            }
            cx.types.push(ft);
        }
    }
    let mut seen_def = false;
    for f in fields {
        let l = f.list().ok_or("unexpected token")?;
        let head = f.head().ok_or("unexpected token")?;
        let mut c = Cur::new(l, 1);
        match head {
            "type" | "export" | "start" => {}
            "import" => {
                if seen_def {
                    return e("import after definition");
                }
                c.string()?;
                c.string()?;
                let d = c.next().and_then(Sx::list).ok_or("unexpected token")?;
                let kind = d.first().and_then(Sx::atom).ok_or("unexpected token")?;
                let mut dc = Cur::new(d, 1);
                let id = dc.id();
                match kind {
                    "func" => cx.funcs.define(id)?,
                    "table" => cx.tables.define(id)?,
                    "memory" => cx.mems.define(id)?,
                    "global" => cx.globals.define(id)?,
                    "tag" => cx.tags.define(id)?,
                    _ => return e("unexpected token"),
                };
            }
            "func" | "table" | "memory" | "global" | "tag" => {
                let id = c.id();
                while c.peek_head() == Some("export") {
                    c.next();
                }
                let imported = c.peek_head() == Some("import");
                if imported {
                    if seen_def {
                        return e("import after definition");
                    }
                } else {
                    seen_def = true;
                }
                match head {
                    "func" => {
                        cx.funcs.define(id)?;
                    }
                    "table" => {
                        cx.tables.define(id)?;
                        // `(table reftype (elem …))` declares an elem segment.
                        if !imported && l.iter().any(|x| x.head() == Some("elem")) {
                            cx.elems.define(None)?;
                        }
                    }
                    "memory" => {
                        cx.mems.define(id)?;
                        if !imported && l.iter().any(|x| x.head() == Some("data")) {
                            cx.datas.define(None)?;
                        }
                    }
                    "tag" => {
                        cx.tags.define(id)?;
                    }
                    _ => {
                        cx.globals.define(id)?;
                    }
                }
            }
            "elem" => {
                cx.elems.define(c.id())?;
            }
            "data" => {
                cx.datas.define(c.id())?;
            }
            _ => return Err(format!("unknown module field {head}")),
        }
    }

    // Pass 2: encode.
    let mut imports = Sec::default();
    let mut funcs = Sec::default();
    let mut tables = Sec::default();
    let mut mems = Sec::default();
    let mut globals = Sec::default();
    let mut exports = Sec::default();
    let mut start: Option<u32> = None;
    let mut elems = Sec::default();
    let mut codes = Sec::default();
    let mut datas = Sec::default();
    let mut tags = Sec::default();
    let mut tag_idx = 0u32;
    let mut func_idx = 0u32;
    let mut table_idx = 0u32;
    let mut mem_idx = 0u32;
    let mut global_idx = 0u32;

    let add_export = |name: &[u8], kind: u8, idx: u32, exports: &mut Sec| -> R<()> {
        let mut b = Vec::new();
        name_bytes(name, &mut b)?;
        b.push(kind);
        leb_u(u64::from(idx), &mut b);
        exports.add(|o| o.extend_from_slice(&b));
        Ok(())
    };

    for f in fields {
        let l = f.list().unwrap_or(&[]);
        let head = f.head().unwrap_or("");
        let mut c = Cur::new(l, 1);
        match head {
            "type" => {}
            "import" => {
                let m = c.string()?;
                let n = c.string()?;
                let d = c.next().and_then(Sx::list).ok_or("unexpected token")?;
                c.end()?;
                let kind = d.first().and_then(Sx::atom).unwrap_or("");
                let mut dc = Cur::new(d, 1);
                dc.id();
                let mut b = Vec::new();
                name_bytes(m, &mut b)?;
                name_bytes(n, &mut b)?;
                cx.import_desc(kind, &mut dc, &mut b)?;
                dc.end()?;
                match kind {
                    "func" => func_idx += 1,
                    "table" => table_idx += 1,
                    "memory" => mem_idx += 1,
                    "tag" => tag_idx += 1,
                    _ => global_idx += 1,
                }
                imports.add(|o| o.extend_from_slice(&b));
            }
            "func" | "table" | "memory" | "global" | "tag" => {
                c.id();
                let my_idx = match head {
                    "func" => func_idx,
                    "table" => table_idx,
                    "memory" => mem_idx,
                    "tag" => tag_idx,
                    _ => global_idx,
                };
                let kind_byte = match head {
                    "func" => 0,
                    "table" => 1,
                    "memory" => 2,
                    "tag" => 4,
                    _ => 3,
                };
                while c.peek_head() == Some("export") {
                    let x = c.next().and_then(Sx::list).unwrap_or(&[]);
                    let mut xc = Cur::new(x, 1);
                    let name = xc.string()?;
                    xc.end()?;
                    add_export(name, kind_byte, my_idx, &mut exports)?;
                }
                if c.peek_head() == Some("import") {
                    let x = c.next().and_then(Sx::list).unwrap_or(&[]);
                    let mut xc = Cur::new(x, 1);
                    let m = xc.string()?;
                    let n = xc.string()?;
                    xc.end()?;
                    let mut b = Vec::new();
                    name_bytes(m, &mut b)?;
                    name_bytes(n, &mut b)?;
                    cx.import_desc(head, &mut c, &mut b)?;
                    c.end()?;
                    imports.add(|o| o.extend_from_slice(&b));
                } else {
                    match head {
                        "func" => {
                            let tu = parse_typeuse(&mut c, true, true)?;
                            let ti = cx.resolve_typeuse(&tu)?;
                            funcs.add(|o| leb_u(u64::from(ti), o));
                            let body = cx.func_body(&tu, ti, &mut c)?;
                            codes.add(|o| {
                                leb_u(body.len() as u64, o);
                                o.extend_from_slice(&body);
                            });
                        }
                        "table" => {
                            cx.table_def(&mut c, my_idx, &mut tables, &mut elems)?;
                        }
                        "memory" => {
                            cx.memory_def(&mut c, my_idx, &mut mems, &mut datas)?;
                        }
                        "tag" => {
                            let tu = parse_typeuse(&mut c, true, true)?;
                            let ti = cx.resolve_typeuse(&tu)?;
                            c.end()?;
                            cx.features |= F_EXCEPTIONS;
                            tags.add(|o| {
                                o.push(0);
                                leb_u(u64::from(ti), o);
                            });
                        }
                        _ => {
                            let mut b = Vec::new();
                            cx.global_type(&mut c, &mut b)?;
                            cx.const_expr(&mut c, &mut b)?;
                            globals.add(|o| o.extend_from_slice(&b));
                        }
                    }
                }
                match head {
                    "func" => func_idx += 1,
                    "table" => table_idx += 1,
                    "memory" => mem_idx += 1,
                    "tag" => tag_idx += 1,
                    _ => global_idx += 1,
                }
            }
            "export" => {
                let name = c.string()?;
                let d = c.next().and_then(Sx::list).ok_or("unexpected token")?;
                c.end()?;
                let mut dc = Cur::new(d, 0);
                let kind = dc.atom()?;
                let target = dc.atom()?;
                dc.end()?;
                let (k, i) = match kind {
                    "func" => (0, cx.funcs.resolve(target)?),
                    "table" => (1, cx.tables.resolve(target)?),
                    "memory" => (2, cx.mems.resolve(target)?),
                    "global" => (3, cx.globals.resolve(target)?),
                    "tag" => (4, cx.tags.resolve(target)?),
                    _ => return e("unexpected token"),
                };
                add_export(name, k, i, &mut exports)?;
            }
            "start" => {
                if start.is_some() {
                    return e("multiple start sections");
                }
                let t = c.atom()?;
                c.end()?;
                start = Some(cx.funcs.resolve(t)?);
            }
            "elem" => {
                c.id();
                let mut b = Vec::new();
                cx.elem_def(&mut c, &mut b)?;
                elems.add(|o| o.extend_from_slice(&b));
            }
            "data" => {
                c.id();
                let mut b = Vec::new();
                cx.data_def(&mut c, &mut b)?;
                datas.add(|o| o.extend_from_slice(&b));
            }
            _ => return Err(format!("unknown module field {head}")),
        }
    }

    if table_idx > 1 {
        cx.features |= F_REF_TYPES;
    }
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let mut types = Sec::default();
    for t in &cx.types {
        types.add(|o| {
            o.push(0x60);
            leb_u(t.params.len() as u64, o);
            o.extend(t.params.iter().map(|v| vt_byte(*v)));
            leb_u(t.results.len() as u64, o);
            o.extend(t.results.iter().map(|v| vt_byte(*v)));
        });
    }
    let emit = |id: u8, s: &Sec, out: &mut Vec<u8>| {
        if s.count == 0 {
            return;
        }
        let mut content = Vec::new();
        leb_u(u64::from(s.count), &mut content);
        content.extend_from_slice(&s.bytes);
        out.push(id);
        leb_u(content.len() as u64, out);
        out.extend_from_slice(&content);
    };
    emit(1, &types, &mut out);
    emit(2, &imports, &mut out);
    emit(3, &funcs, &mut out);
    emit(4, &tables, &mut out);
    emit(5, &mems, &mut out);
    emit(13, &tags, &mut out);
    emit(6, &globals, &mut out);
    emit(7, &exports, &mut out);
    if let Some(s) = start {
        let mut content = Vec::new();
        leb_u(u64::from(s), &mut content);
        out.push(8);
        leb_u(content.len() as u64, &mut out);
        out.extend_from_slice(&content);
    }
    emit(9, &elems, &mut out);
    if datas.count > 0 || cx.uses_data_ops {
        let mut content = Vec::new();
        leb_u(u64::from(datas.count), &mut content);
        out.push(12);
        leb_u(content.len() as u64, &mut out);
        out.extend_from_slice(&content);
    }
    emit(10, &codes, &mut out);
    emit(11, &datas, &mut out);
    Ok((out, cx.features))
}

/// Parses `(type x)? (param …)* (result …)*`. `allow_names` permits
/// `(param $x t)`; `allow_type` permits the `(type x)` reference.
fn parse_typeuse(c: &mut Cur, allow_names: bool, allow_type: bool) -> R<TypeUse> {
    let mut tu = TypeUse {
        type_ref: None,
        params: Vec::new(),
        results: Vec::new(),
    };
    let mut type_ref: Option<&str> = None;
    if allow_type && c.peek_head() == Some("type") {
        let l = c.next().and_then(Sx::list).unwrap_or(&[]);
        let mut tc = Cur::new(l, 1);
        type_ref = Some(tc.atom()?);
        tc.end()?;
    }
    while c.peek_head() == Some("param") {
        let l = c.next().and_then(Sx::list).unwrap_or(&[]);
        let mut pc = Cur::new(l, 1);
        if let Some(id) = pc.id() {
            if !allow_names {
                return e("unexpected token");
            }
            let t = val_type(pc.atom()?)?;
            pc.end()?;
            tu.params.push((Some(String::from(id)), t));
        } else {
            while !pc.done() {
                tu.params.push((None, val_type(pc.atom()?)?));
            }
        }
    }
    while c.peek_head() == Some("result") {
        let l = c.next().and_then(Sx::list).unwrap_or(&[]);
        let mut rc = Cur::new(l, 1);
        while !rc.done() {
            tu.results.push(val_type(rc.atom()?)?);
        }
    }
    tu.type_ref = type_ref.map(String::from);
    Ok(tu)
}

impl Ctx {
    /// Resolves a type use's `(type x)` reference, returning it with the
    /// inline parameters.
    fn take_type_ref(&self, tu: &TypeUse) -> R<(Option<u32>, Params)> {
        let idx = match &tu.type_ref {
            Some(t) => Some(self.type_names.resolve(t)?),
            None => None,
        };
        Ok((idx, tu.params.clone()))
    }

    fn find_or_add(&mut self, ft: FuncType) -> u32 {
        if let Some(i) = self.types.iter().position(|t| *t == ft) {
            return i as u32;
        }
        if ft.results.len() > 1 {
            self.features |= F_MULTI_VALUE;
        }
        self.types.push(ft);
        (self.types.len() - 1) as u32
    }

    /// The type index a type use denotes (inserting an implicit type).
    fn resolve_typeuse(&mut self, tu: &TypeUse) -> R<u32> {
        let (idx, params) = self.take_type_ref(tu)?;
        let ft = FuncType {
            params: params.iter().map(|p| p.1).collect(),
            results: tu.results.clone(),
        };
        if ft.params.iter().chain(&ft.results).any(|t| t.is_ref()) {
            self.features |= F_REF_TYPES;
        }
        match idx {
            Some(i) => {
                // An out-of-range index is left for the validator to reject.
                if let Some(t) = self.types.get(i as usize)
                    && (!ft.params.is_empty() || !ft.results.is_empty())
                    && *t != ft
                {
                    return e("inline function type");
                }
                Ok(i)
            }
            None => Ok(self.find_or_add(ft)),
        }
    }

    fn limits(c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let min = parse_u32(c.atom()?)?;
        match c.peek_atom() {
            Some(a) if is_idx(a) && !is_id(a) => {
                c.next();
                let max = parse_u32(a)?;
                out.push(1);
                leb_u(u64::from(min), out);
                leb_u(u64::from(max), out);
            }
            _ => {
                out.push(0);
                leb_u(u64::from(min), out);
            }
        }
        Ok(())
    }

    /// A memory type's limits, with the threads proposal's `shared` flag.
    fn mem_limits(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let at = out.len();
        Self::limits(c, out)?;
        if c.peek_atom() == Some("shared") {
            c.next();
            out[at] |= 2;
            self.features |= F_THREADS;
        }
        Ok(())
    }

    fn global_type(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let (t, m) = match c.next() {
            Some(Sx::Atom(a)) => (val_type(a)?, 0),
            Some(Sx::List(l, _)) if l.first().and_then(Sx::atom) == Some("mut") => {
                let mut mc = Cur::new(l, 1);
                let t = val_type(mc.atom()?)?;
                mc.end()?;
                (t, 1)
            }
            _ => return e("unexpected token"),
        };
        if t.is_ref() {
            self.features |= F_REF_TYPES;
        }
        out.push(vt_byte(t));
        out.push(m);
        Ok(())
    }

    fn import_desc(&mut self, kind: &str, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        match kind {
            "func" => {
                let tu = parse_typeuse(c, true, true)?;
                let ti = self.resolve_typeuse(&tu)?;
                out.push(0);
                leb_u(u64::from(ti), out);
            }
            "table" => {
                out.push(1);
                let mut lim = Vec::new();
                Self::limits(c, &mut lim)?;
                let t = ref_type(c.atom()?)?;
                if t == ValType::EXTERNREF {
                    self.features |= F_REF_TYPES;
                }
                out.push(vt_byte(t));
                out.extend_from_slice(&lim);
            }
            "memory" => {
                out.push(2);
                self.mem_limits(c, out)?;
            }
            "global" => {
                out.push(3);
                self.global_type(c, out)?;
            }
            "tag" => {
                let tu = parse_typeuse(c, true, true)?;
                let ti = self.resolve_typeuse(&tu)?;
                self.features |= F_EXCEPTIONS;
                out.push(4);
                out.push(0);
                leb_u(u64::from(ti), out);
            }
            _ => return e("unexpected token"),
        }
        Ok(())
    }

    fn table_def(&mut self, c: &mut Cur, idx: u32, tables: &mut Sec, elems: &mut Sec) -> R<()> {
        if let Some(a) = c.peek_atom()
            && ref_type(a).is_ok()
        {
            // (table reftype (elem …))
            c.next();
            let t = ref_type(a)?;
            let el = c.next().and_then(Sx::list).ok_or("unexpected token")?;
            c.end()?;
            if el.first().and_then(Sx::atom) != Some("elem") {
                return e("unexpected token");
            }
            let mut ec = Cur::new(el, 1);
            let mut items = Vec::new();
            let exprs = matches!(ec.peek(), Some(Sx::List(..)));
            let n = self.elem_items(&mut ec, exprs, &mut items)?;
            if t == ValType::EXTERNREF {
                self.features |= F_REF_TYPES;
            }
            tables.add(|o| {
                o.push(vt_byte(t));
                o.push(1);
                leb_u(u64::from(n), o);
                leb_u(u64::from(n), o);
            });
            let mut b = Vec::new();
            let offset = [0x41u8, 0x00, 0x0b];
            if !exprs && idx == 0 && t == ValType::FUNCREF {
                b.push(0);
                b.extend_from_slice(&offset);
            } else if !exprs {
                b.push(2);
                leb_u(u64::from(idx), &mut b);
                b.extend_from_slice(&offset);
                b.push(0x00);
            } else {
                b.push(6);
                leb_u(u64::from(idx), &mut b);
                b.extend_from_slice(&offset);
                b.push(vt_byte(t));
            }
            leb_u(u64::from(n), &mut b);
            b.extend_from_slice(&items);
            elems.add(|o| o.extend_from_slice(&b));
            return Ok(());
        }
        let mut lim = Vec::new();
        Self::limits(c, &mut lim)?;
        let t = ref_type(c.atom()?)?;
        c.end()?;
        if t == ValType::EXTERNREF {
            self.features |= F_REF_TYPES;
        }
        tables.add(|o| {
            o.push(vt_byte(t));
            o.extend_from_slice(&lim);
        });
        Ok(())
    }

    fn memory_def(&mut self, c: &mut Cur, idx: u32, mems: &mut Sec, datas: &mut Sec) -> R<()> {
        if c.peek_head() == Some("data") {
            let dl = c.next().and_then(Sx::list).unwrap_or(&[]);
            c.end()?;
            let mut dc = Cur::new(dl, 1);
            let mut bytes = Vec::new();
            while !dc.done() {
                bytes.extend_from_slice(dc.string()?);
            }
            let pages = bytes.len().div_ceil(65536) as u64;
            mems.add(|o| {
                o.push(1);
                leb_u(pages, o);
                leb_u(pages, o);
            });
            let mut b = Vec::new();
            if idx == 0 {
                b.push(0);
            } else {
                b.push(2);
                leb_u(u64::from(idx), &mut b);
            }
            b.extend_from_slice(&[0x41, 0x00, 0x0b]);
            leb_u(bytes.len() as u64, &mut b);
            b.extend_from_slice(&bytes);
            datas.add(|o| o.extend_from_slice(&b));
            return Ok(());
        }
        let mut b = Vec::new();
        self.mem_limits(c, &mut b)?;
        c.end()?;
        mems.add(|o| o.extend_from_slice(&b));
        Ok(())
    }

    /// An offset: `(offset instr*)` or a single folded instruction.
    fn offset(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let l = c.next().and_then(Sx::list).ok_or("unexpected token")?;
        let mut fc = FuncCtx {
            locals: Space::default(),
            labels: Vec::new(),
        };
        if l.first().and_then(Sx::atom) == Some("offset") {
            let mut oc = Cur::new(l, 1);
            self.seq(&mut fc, &mut oc, out, &[])?;
        } else {
            self.folded(&mut fc, l, out)?;
        }
        out.push(0x0b);
        Ok(())
    }

    /// Element items: function indices, or expressions (`(item instr*)` or a
    /// folded instruction). Returns the count.
    fn elem_items(&mut self, c: &mut Cur, exprs: bool, out: &mut Vec<u8>) -> R<u32> {
        let mut n = 0u32;
        while !c.done() {
            if exprs {
                let l = c.next().and_then(Sx::list).ok_or("unexpected token")?;
                let mut fc = FuncCtx {
                    locals: Space::default(),
                    labels: Vec::new(),
                };
                if l.first().and_then(Sx::atom) == Some("item") {
                    let mut ic = Cur::new(l, 1);
                    self.seq(&mut fc, &mut ic, out, &[])?;
                } else {
                    self.folded(&mut fc, l, out)?;
                }
                out.push(0x0b);
            } else {
                let a = c.atom()?;
                leb_u(u64::from(self.funcs.resolve(a)?), out);
            }
            n += 1;
        }
        Ok(n)
    }

    fn elem_def(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        enum Mode {
            Active(u32),
            Passive,
            Declarative,
        }
        let mut offset = Vec::new();
        let mode = if c.peek_atom() == Some("declare") {
            c.next();
            Mode::Declarative
        } else if c.peek_head() == Some("table") {
            let l = c.next().and_then(Sx::list).unwrap_or(&[]);
            let mut tc = Cur::new(l, 1);
            let t = self.tables.resolve(tc.atom()?)?;
            tc.end()?;
            self.offset(c, &mut offset)?;
            Mode::Active(t)
        } else if matches!(c.peek(), Some(Sx::List(..))) {
            self.offset(c, &mut offset)?;
            Mode::Active(0)
        } else if let Some(a) = c.peek_atom()
            && is_idx(a)
            && matches!(c.items.get(c.pos + 1), Some(Sx::List(..)))
        {
            // Legacy `(elem tableidx (offset …) …)`.
            c.next();
            let t = self.tables.resolve(a)?;
            self.offset(c, &mut offset)?;
            Mode::Active(t)
        } else {
            Mode::Passive
        };
        // Element list: `func idx*`, `reftype expr*`, or (active only) bare
        // function indices.
        let (ty, exprs) = match c.peek_atom() {
            Some("func") => {
                c.next();
                (ValType::FUNCREF, false)
            }
            Some(a) if ref_type(a).is_ok() => {
                c.next();
                (ref_type(a)?, true)
            }
            _ => {
                if !matches!(mode, Mode::Active(_)) && !c.done() {
                    return e("unexpected token");
                }
                (ValType::FUNCREF, false)
            }
        };
        let mut items = Vec::new();
        let n = self.elem_items(c, exprs, &mut items)?;
        if !matches!(mode, Mode::Active(0)) || exprs {
            self.features |= F_BULK;
        }
        if ty == ValType::EXTERNREF || exprs {
            self.features |= F_REF_TYPES;
        }
        match mode {
            Mode::Active(t) => {
                if t == 0 && !exprs {
                    out.push(0);
                    out.extend_from_slice(&offset);
                } else if t == 0 && ty == ValType::FUNCREF {
                    out.push(4);
                    out.extend_from_slice(&offset);
                } else if !exprs {
                    out.push(2);
                    leb_u(u64::from(t), out);
                    out.extend_from_slice(&offset);
                    out.push(0);
                } else {
                    out.push(6);
                    leb_u(u64::from(t), out);
                    out.extend_from_slice(&offset);
                    out.push(vt_byte(ty));
                }
            }
            Mode::Passive => {
                if exprs {
                    out.push(5);
                    out.push(vt_byte(ty));
                } else {
                    out.push(1);
                    out.push(0);
                }
            }
            Mode::Declarative => {
                if exprs {
                    out.push(7);
                    out.push(vt_byte(ty));
                } else {
                    out.push(3);
                    out.push(0);
                }
            }
        }
        leb_u(u64::from(n), out);
        out.extend_from_slice(&items);
        Ok(())
    }

    fn data_def(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let mut offset = Vec::new();
        let mem = if c.peek_head() == Some("memory") {
            let l = c.next().and_then(Sx::list).unwrap_or(&[]);
            let mut mc = Cur::new(l, 1);
            let m = self.mems.resolve(mc.atom()?)?;
            mc.end()?;
            self.offset(c, &mut offset)?;
            Some(m)
        } else if matches!(c.peek(), Some(Sx::List(..))) {
            self.offset(c, &mut offset)?;
            Some(0)
        } else if let Some(a) = c.peek_atom()
            && is_idx(a)
        {
            c.next();
            let m = self.mems.resolve(a)?;
            self.offset(c, &mut offset)?;
            Some(m)
        } else {
            None
        };
        let mut bytes = Vec::new();
        while !c.done() {
            bytes.extend_from_slice(c.string()?);
        }
        match mem {
            Some(0) => {
                out.push(0);
                out.extend_from_slice(&offset);
            }
            Some(m) => {
                out.push(2);
                leb_u(u64::from(m), out);
                out.extend_from_slice(&offset);
            }
            None => {
                self.features |= F_BULK;
                out.push(1);
            }
        }
        leb_u(bytes.len() as u64, out);
        out.extend_from_slice(&bytes);
        Ok(())
    }

    /// A constant expression (`instr*` up to the end of the list) + `end`.
    fn const_expr(&mut self, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        let mut fc = FuncCtx {
            locals: Space::default(),
            labels: Vec::new(),
        };
        self.seq(&mut fc, c, out, &[])?;
        out.push(0x0b);
        Ok(())
    }

    /// A function's locals and body (after its type use), encoded.
    fn func_body(&mut self, tu: &TypeUse, ti: u32, c: &mut Cur) -> R<Vec<u8>> {
        let mut fc = FuncCtx {
            locals: Space::default(),
            labels: Vec::new(),
        };
        let (idx, params) = self.take_type_ref(tu)?;
        if idx.is_some() && params.is_empty() {
            let n = self.types.get(ti as usize).map_or(0, |t| t.params.len());
            for _ in 0..n {
                fc.locals.define(None)?;
            }
        } else {
            for (name, _) in &params {
                fc.locals.define(name.as_deref())?;
            }
        }
        let mut locals: Vec<ValType> = Vec::new();
        while c.peek_head() == Some("local") {
            let l = c.next().and_then(Sx::list).unwrap_or(&[]);
            let mut lc = Cur::new(l, 1);
            if let Some(id) = lc.id() {
                let t = val_type(lc.atom()?)?;
                lc.end()?;
                fc.locals.define(Some(id))?;
                locals.push(t);
            } else {
                while !lc.done() {
                    locals.push(val_type(lc.atom()?)?);
                    fc.locals.define(None)?;
                }
            }
        }
        if locals.iter().any(|t| t.is_ref()) {
            self.features |= F_REF_TYPES;
        }
        let mut body = Vec::new();
        // Run-length encode the locals.
        let mut runs: Vec<(u32, ValType)> = Vec::new();
        for t in locals {
            match runs.last_mut() {
                Some((n, lt)) if *lt == t => *n += 1,
                _ => runs.push((1, t)),
            }
        }
        leb_u(runs.len() as u64, &mut body);
        for (n, t) in runs {
            leb_u(u64::from(n), &mut body);
            body.push(vt_byte(t));
        }
        self.seq(&mut fc, c, &mut body, &[])?;
        body.push(0x0b);
        Ok(body)
    }

    /// Encodes instructions from `c` until its end or a stop keyword (which
    /// is consumed and returned).
    fn seq<'a>(
        &mut self,
        fc: &mut FuncCtx,
        c: &mut Cur<'a>,
        out: &mut Vec<u8>,
        stops: &[&str],
    ) -> R<Option<&'a str>> {
        while let Some(x) = c.next() {
            match x {
                Sx::List(l, _) => self.folded(fc, l, out)?,
                Sx::Atom(kw) => {
                    if stops.contains(&kw.as_str()) {
                        return Ok(Some(kw.as_str()));
                    }
                    match kw.as_str() {
                        "block" | "loop" => {
                            let label = c.id();
                            let bt = self.block_type(c)?;
                            out.push(if kw == "block" { 0x02 } else { 0x03 });
                            out.extend_from_slice(&bt);
                            fc.labels.push(label.map(String::from));
                            let stop = self.seq(fc, c, out, &["end"])?;
                            fc.labels.pop();
                            if stop != Some("end") {
                                return e("unexpected end");
                            }
                            Self::end_label(c, label)?;
                            out.push(0x0b);
                        }
                        "if" => {
                            let label = c.id();
                            let bt = self.block_type(c)?;
                            out.push(0x04);
                            out.extend_from_slice(&bt);
                            fc.labels.push(label.map(String::from));
                            let mut stop = self.seq(fc, c, out, &["else", "end"])?;
                            if stop == Some("else") {
                                Self::end_label(c, label)?;
                                out.push(0x05);
                                stop = self.seq(fc, c, out, &["end"])?;
                            }
                            fc.labels.pop();
                            if stop != Some("end") {
                                return e("unexpected end");
                            }
                            Self::end_label(c, label)?;
                            out.push(0x0b);
                        }
                        "try_table" => {
                            let label = c.id();
                            let bt = self.block_type(c)?;
                            let catches = self.catch_clauses(fc, c)?;
                            out.push(0x1f);
                            out.extend_from_slice(&bt);
                            out.extend_from_slice(&catches);
                            fc.labels.push(label.map(String::from));
                            let stop = self.seq(fc, c, out, &["end"])?;
                            fc.labels.pop();
                            if stop != Some("end") {
                                return e("unexpected end");
                            }
                            Self::end_label(c, label)?;
                            out.push(0x0b);
                        }
                        "try" => {
                            let label = c.id();
                            let bt = self.block_type(c)?;
                            self.features |= F_EXCEPTIONS;
                            out.push(0x06);
                            out.extend_from_slice(&bt);
                            fc.labels.push(label.map(String::from));
                            let mut stop =
                                self.seq(fc, c, out, &["catch", "catch_all", "delegate", "end"])?;
                            if stop == Some("delegate") {
                                fc.labels.pop();
                                let l = Self::label(fc, c.idx().ok_or("unexpected token")?)?;
                                out.push(0x18);
                                leb_u(u64::from(l), out);
                                continue;
                            }
                            while stop == Some("catch") {
                                let t = self.tags.resolve(c.idx().ok_or("unexpected token")?)?;
                                out.push(0x07);
                                leb_u(u64::from(t), out);
                                stop = self.seq(fc, c, out, &["catch", "catch_all", "end"])?;
                            }
                            if stop == Some("catch_all") {
                                out.push(0x19);
                                stop = self.seq(fc, c, out, &["end"])?;
                            }
                            fc.labels.pop();
                            if stop != Some("end") {
                                return e("unexpected end");
                            }
                            Self::end_label(c, label)?;
                            out.push(0x0b);
                        }
                        "end" | "else" | "then" | "catch" | "catch_all" | "delegate" => {
                            return e("unexpected token");
                        }
                        _ => {
                            let mut b = Vec::new();
                            self.plain(fc, kw, c, &mut b)?;
                            out.extend_from_slice(&b);
                        }
                    }
                }
                Sx::Str(_) => return e("unexpected token"),
            }
        }
        Ok(None)
    }

    /// A `try_table`'s catch clauses `(catch x l)`, `(catch_ref x l)`,
    /// `(catch_all l)`, `(catch_all_ref l)`, encoded with their count (the
    /// labels are those around the `try_table`).
    fn catch_clauses(&mut self, fc: &FuncCtx, c: &mut Cur) -> R<Vec<u8>> {
        self.features |= F_EXCEPTIONS;
        let mut body = Vec::new();
        let mut n = 0u32;
        while let Some(kw @ ("catch" | "catch_ref" | "catch_all" | "catch_all_ref")) = c.peek_head()
        {
            let l = c.next().and_then(Sx::list).unwrap_or(&[]);
            let mut cc = Cur::new(l, 1);
            let (kind, tagged) = match kw {
                "catch" => (0u8, true),
                "catch_ref" => (1, true),
                "catch_all" => (2, false),
                _ => (3, false),
            };
            body.push(kind);
            if tagged {
                let t = self.tags.resolve(cc.idx().ok_or("unexpected token")?)?;
                leb_u(u64::from(t), &mut body);
            }
            let label = Self::label(fc, cc.idx().ok_or("unexpected token")?)?;
            leb_u(u64::from(label), &mut body);
            cc.end()?;
            n += 1;
        }
        let mut out = Vec::new();
        leb_u(u64::from(n), &mut out);
        out.extend_from_slice(&body);
        Ok(out)
    }

    /// An optional label after `end`/`else`, which must match the block's.
    fn end_label(c: &mut Cur, label: Option<&str>) -> R<()> {
        if let Some(id) = c.id()
            && Some(id) != label
        {
            return e("mismatching label");
        }
        Ok(())
    }

    /// A block type: `(type x)? (param t*)* (result t*)*`.
    fn block_type(&mut self, c: &mut Cur) -> R<Vec<u8>> {
        let tu = parse_typeuse(c, false, true)?;
        let (idx, params) = self.take_type_ref(&tu)?;
        let mut out = Vec::new();
        if idx.is_none() && params.is_empty() && tu.results.len() <= 1 {
            match tu.results.first() {
                None => out.push(0x40),
                Some(t) => {
                    if t.is_ref() {
                        self.features |= F_REF_TYPES;
                    }
                    out.push(vt_byte(*t));
                }
            }
            return Ok(out);
        }
        let ti = self.resolve_typeuse(&tu)?;
        if let Some(ft) = self.types.get(ti as usize)
            && (!ft.params.is_empty() || ft.results.len() > 1)
        {
            self.features |= F_MULTI_VALUE;
        }
        leb_i(i64::from(ti), &mut out);
        Ok(out)
    }

    fn label(fc: &FuncCtx, s: &str) -> R<u32> {
        if is_id(s) {
            let n = fc.labels.len();
            for (depth, l) in fc.labels.iter().rev().enumerate() {
                if l.as_deref() == Some(s) {
                    return Ok(depth as u32);
                }
            }
            let _ = n;
            Err(format!("unknown label {s}"))
        } else {
            parse_u32(s)
        }
    }

    /// A folded instruction `(op imm* folded*)` / `(block …)` / `(if …)`.
    fn folded(&mut self, fc: &mut FuncCtx, l: &[Sx], out: &mut Vec<u8>) -> R<()> {
        let kw = l.first().and_then(Sx::atom).ok_or("unexpected token")?;
        let mut c = Cur::new(l, 1);
        match kw {
            "block" | "loop" => {
                let label = c.id();
                let bt = self.block_type(&mut c)?;
                out.push(if kw == "block" { 0x02 } else { 0x03 });
                out.extend_from_slice(&bt);
                fc.labels.push(label.map(String::from));
                let stop = self.seq(fc, &mut c, out, &[])?;
                fc.labels.pop();
                if stop.is_some() {
                    return e("unexpected token");
                }
                out.push(0x0b);
            }
            "try_table" => {
                let label = c.id();
                let bt = self.block_type(&mut c)?;
                let catches = self.catch_clauses(fc, &mut c)?;
                out.push(0x1f);
                out.extend_from_slice(&bt);
                out.extend_from_slice(&catches);
                fc.labels.push(label.map(String::from));
                let stop = self.seq(fc, &mut c, out, &[])?;
                fc.labels.pop();
                if stop.is_some() {
                    return e("unexpected token");
                }
                out.push(0x0b);
            }
            "try" => {
                // (try label? bt (do …) (catch x …)* (catch_all …)?)
                // | (try label? bt (do …) (delegate l))
                let label = c.id();
                let bt = self.block_type(&mut c)?;
                self.features |= F_EXCEPTIONS;
                out.push(0x06);
                out.extend_from_slice(&bt);
                fc.labels.push(label.map(String::from));
                let body = c.next().ok_or("unexpected token")?;
                if body.head() != Some("do") {
                    return e("unexpected token");
                }
                let mut dc = Cur::new(body.list().unwrap_or(&[]), 1);
                if self.seq(fc, &mut dc, out, &[])?.is_some() {
                    return e("unexpected token");
                }
                if c.peek_head() == Some("delegate") {
                    let d = c.next().and_then(Sx::list).unwrap_or(&[]);
                    let mut dc = Cur::new(d, 1);
                    fc.labels.pop();
                    let l = Self::label(fc, dc.idx().ok_or("unexpected token")?)?;
                    dc.end()?;
                    c.end()?;
                    out.push(0x18);
                    leb_u(u64::from(l), out);
                    return Ok(());
                }
                let mut seen_all = false;
                while let Some(kw @ ("catch" | "catch_all")) = c.peek_head() {
                    if seen_all {
                        return e("unexpected token");
                    }
                    let cl = c.next().and_then(Sx::list).unwrap_or(&[]);
                    let mut cc = Cur::new(cl, 1);
                    if kw == "catch" {
                        let t = self.tags.resolve(cc.idx().ok_or("unexpected token")?)?;
                        out.push(0x07);
                        leb_u(u64::from(t), out);
                    } else {
                        seen_all = true;
                        out.push(0x19);
                    }
                    if self.seq(fc, &mut cc, out, &[])?.is_some() {
                        return e("unexpected token");
                    }
                }
                c.end()?;
                fc.labels.pop();
                out.push(0x0b);
            }
            "if" => {
                let label = c.id();
                let bt = self.block_type(&mut c)?;
                // Condition operands, then (then …) and an optional (else …).
                while let Some(x) = c.peek() {
                    match x.head() {
                        Some("then") | Some("else") => break,
                        Some(_) => {
                            c.next();
                            let sub = x.list().unwrap_or(&[]);
                            self.folded(fc, sub, out)?;
                        }
                        None => return e("unexpected token"),
                    }
                }
                out.push(0x04);
                out.extend_from_slice(&bt);
                fc.labels.push(label.map(String::from));
                let then = c.next().ok_or("unexpected token")?;
                if then.head() != Some("then") {
                    return e("unexpected token");
                }
                let mut tc = Cur::new(then.list().unwrap_or(&[]), 1);
                if self.seq(fc, &mut tc, out, &[])?.is_some() {
                    return e("unexpected token");
                }
                if let Some(els) = c.next() {
                    if els.head() != Some("else") {
                        return e("unexpected token");
                    }
                    out.push(0x05);
                    let mut ec = Cur::new(els.list().unwrap_or(&[]), 1);
                    if self.seq(fc, &mut ec, out, &[])?.is_some() {
                        return e("unexpected token");
                    }
                }
                c.end()?;
                fc.labels.pop();
                out.push(0x0b);
            }
            _ => {
                let mut op = Vec::new();
                self.plain(fc, kw, &mut c, &mut op)?;
                while let Some(x) = c.next() {
                    match x {
                        Sx::List(sub, _) => self.folded(fc, sub, out)?,
                        _ => return e("unexpected token"),
                    }
                }
                out.extend_from_slice(&op);
            }
        }
        Ok(())
    }

    /// A memory immediate: an optional memory index (multi-memory), then
    /// `offset=`/`align=`. `lane` says a lane index follows, so a lone
    /// number is that lane rather than a memory index.
    fn memarg(&mut self, c: &mut Cur, natural: u32, lane: bool, out: &mut Vec<u8>) -> R<()> {
        let mem = match c.peek_atom() {
            Some(a) if is_id(a) => {
                c.next();
                self.mems.resolve(a)?
            }
            Some(a) if is_idx(a) && (!lane || c.later_index()) => {
                c.next();
                parse_u32(a)?
            }
            _ => 0,
        };
        if mem != 0 {
            self.features |= F_MULTI_MEMORY;
        }
        let mut offset = 0u32;
        let mut align = natural;
        if let Some(a) = c.peek_atom()
            && let Some(v) = a.strip_prefix("offset=")
        {
            c.next();
            offset = parse_u32(v)?;
        }
        if let Some(a) = c.peek_atom()
            && let Some(v) = a.strip_prefix("align=")
        {
            c.next();
            let n = parse_u32(v)?;
            if n == 0 || !n.is_power_of_two() {
                return e("alignment");
            }
            align = n.trailing_zeros();
        }
        if mem == 0 {
            leb_u(u64::from(align), out);
        } else {
            leb_u(u64::from(align | 0x40), out);
            leb_u(u64::from(mem), out);
        }
        leb_u(u64::from(offset), out);
        Ok(())
    }

    /// An optional memory index (`memory.size`, `memory.fill`, …).
    fn opt_mem(&mut self, c: &mut Cur) -> R<u32> {
        let m = match c.idx() {
            Some(a) => self.mems.resolve(a)?,
            None => 0,
        };
        if m != 0 {
            self.features |= F_MULTI_MEMORY;
        }
        Ok(m)
    }

    /// A plain instruction `kw` with its immediates from `c`.
    #[allow(clippy::too_many_lines)]
    fn plain(&mut self, fc: &mut FuncCtx, kw: &str, c: &mut Cur, out: &mut Vec<u8>) -> R<()> {
        if let Some(i) = NUMERIC.iter().position(|n| *n == kw) {
            let op = 0x45 + i as u8;
            if (0xc0..=0xc4).contains(&op) {
                self.features |= F_SIGN_EXT;
            }
            out.push(op);
            return Ok(());
        }
        if let Some(i) = MEMORY.iter().position(|(n, _)| *n == kw) {
            out.push(0x28 + i as u8);
            return self.memarg(c, MEMORY[i].1, false, out);
        }
        if kw == "atomic.fence" {
            self.features |= F_THREADS;
            out.extend_from_slice(&[0xfe, 0x03, 0x00]);
            return Ok(());
        }
        if let Some((sub, natural)) = atomic_op(kw) {
            self.features |= F_THREADS;
            out.push(0xfe);
            leb_u(u64::from(sub), out);
            return self.memarg(c, natural, false, out);
        }
        if let Some(&(_, sub)) = SIMD_PLAIN.iter().find(|(n, _)| *n == kw) {
            self.features |= F_SIMD;
            if sub >= 0x100 {
                self.features |= crate::wasm_rt::FEATURE_RELAXED_SIMD;
            }
            out.push(0xfd);
            leb_u(u64::from(sub), out);
            return Ok(());
        }
        if let Some(&(_, sub)) = SIMD_LANE.iter().find(|(n, _)| *n == kw) {
            self.features |= F_SIMD;
            let lane = lane_index(c.atom()?)?;
            out.push(0xfd);
            leb_u(u64::from(sub), out);
            out.push(lane);
            return Ok(());
        }
        if let Some(&(_, sub, natural)) = SIMD_MEM.iter().find(|(n, _, _)| *n == kw) {
            self.features |= F_SIMD;
            out.push(0xfd);
            leb_u(u64::from(sub), out);
            self.memarg(c, natural, (84..=91).contains(&sub), out)?;
            if (84..=91).contains(&sub) {
                out.push(lane_index(c.atom()?)?);
            }
            return Ok(());
        }
        if kw == "v128.const" {
            self.features |= F_SIMD;
            out.push(0xfd);
            out.push(12);
            out.extend_from_slice(&v128_const(c)?.to_le_bytes());
            return Ok(());
        }
        if kw == "i8x16.shuffle" {
            self.features |= F_SIMD;
            out.push(0xfd);
            out.push(13);
            for _ in 0..16 {
                out.push(lane_index(c.atom()?)?);
            }
            return Ok(());
        }
        if let Some(i) = TRUNC_SAT.iter().position(|n| *n == kw) {
            self.features |= F_SAT;
            out.push(0xfc);
            leb_u(i as u64, out);
            return Ok(());
        }
        fn need<'a>(c: &mut Cur<'a>) -> R<&'a str> {
            match c.idx() {
                Some(a) => Ok(a),
                None => e("unexpected token"),
            }
        }
        match kw {
            "unreachable" => out.push(0x00),
            "nop" => out.push(0x01),
            "return" => out.push(0x0f),
            "drop" => out.push(0x1a),
            "br" | "br_if" => {
                let l = Self::label(fc, need(c)?)?;
                out.push(if kw == "br" { 0x0c } else { 0x0d });
                leb_u(u64::from(l), out);
            }
            "throw" => {
                let t = self.tags.resolve(need(c)?)?;
                self.features |= F_EXCEPTIONS;
                out.push(0x08);
                leb_u(u64::from(t), out);
            }
            "throw_ref" => {
                self.features |= F_EXCEPTIONS;
                out.push(0x0a);
            }
            "rethrow" => {
                let l = Self::label(fc, need(c)?)?;
                self.features |= F_EXCEPTIONS;
                out.push(0x09);
                leb_u(u64::from(l), out);
            }
            "br_table" => {
                let mut ls = Vec::new();
                while let Some(a) = c.idx() {
                    ls.push(Self::label(fc, a)?);
                }
                if ls.is_empty() {
                    return e("unexpected token");
                }
                out.push(0x0e);
                leb_u((ls.len() - 1) as u64, out);
                for l in ls {
                    leb_u(u64::from(l), out);
                }
            }
            "call" => {
                let f = self.funcs.resolve(need(c)?)?;
                out.push(0x10);
                leb_u(u64::from(f), out);
            }
            "return_call" => {
                let f = self.funcs.resolve(need(c)?)?;
                out.push(0x12);
                leb_u(u64::from(f), out);
            }
            "call_indirect" | "return_call_indirect" => {
                let t = match c.idx() {
                    Some(a) => self.tables.resolve(a)?,
                    None => 0,
                };
                if t != 0 {
                    self.features |= F_REF_TYPES;
                }
                let tu = parse_typeuse(c, false, true)?;
                let ti = self.resolve_typeuse(&tu)?;
                out.push(if kw == "call_indirect" { 0x11 } else { 0x13 });
                leb_u(u64::from(ti), out);
                leb_u(u64::from(t), out);
            }
            "select" => {
                let mut ts = Vec::new();
                let mut typed = false;
                while c.peek_head() == Some("result") {
                    typed = true;
                    let l = c.next().and_then(Sx::list).unwrap_or(&[]);
                    let mut rc = Cur::new(l, 1);
                    while !rc.done() {
                        ts.push(val_type(rc.atom()?)?);
                    }
                }
                if typed {
                    self.features |= F_REF_TYPES;
                    out.push(0x1c);
                    leb_u(ts.len() as u64, out);
                    out.extend(ts.iter().map(|t| vt_byte(*t)));
                } else {
                    out.push(0x1b);
                }
            }
            "local.get" | "local.set" | "local.tee" => {
                let i = fc.locals.resolve(need(c)?)?;
                out.push(match kw {
                    "local.get" => 0x20,
                    "local.set" => 0x21,
                    _ => 0x22,
                });
                leb_u(u64::from(i), out);
            }
            "global.get" | "global.set" => {
                let i = self.globals.resolve(need(c)?)?;
                out.push(if kw == "global.get" { 0x23 } else { 0x24 });
                leb_u(u64::from(i), out);
            }
            "table.get" | "table.set" | "table.size" | "table.grow" | "table.fill" => {
                self.features |= F_REF_TYPES;
                let t = match c.idx() {
                    Some(a) => self.tables.resolve(a)?,
                    None => 0,
                };
                match kw {
                    "table.get" => out.push(0x25),
                    "table.set" => out.push(0x26),
                    _ => {
                        out.push(0xfc);
                        out.push(match kw {
                            "table.grow" => 15,
                            "table.size" => 16,
                            _ => 17,
                        });
                    }
                }
                leb_u(u64::from(t), out);
            }
            "table.copy" => {
                self.features |= F_BULK;
                let (d, s) = match c.idx() {
                    Some(a) => {
                        let d = self.tables.resolve(a)?;
                        let s = self.tables.resolve(need(c)?)?;
                        (d, s)
                    }
                    None => (0, 0),
                };
                out.extend_from_slice(&[0xfc, 14]);
                leb_u(u64::from(d), out);
                leb_u(u64::from(s), out);
            }
            "table.init" => {
                self.features |= F_BULK;
                let a = need(c)?;
                let (t, el) = match c.idx() {
                    Some(b) => (self.tables.resolve(a)?, self.elems.resolve(b)?),
                    None => (0, self.elems.resolve(a)?),
                };
                out.extend_from_slice(&[0xfc, 12]);
                leb_u(u64::from(el), out);
                leb_u(u64::from(t), out);
            }
            "elem.drop" => {
                self.features |= F_BULK;
                let el = self.elems.resolve(need(c)?)?;
                out.extend_from_slice(&[0xfc, 13]);
                leb_u(u64::from(el), out);
            }
            "memory.size" | "memory.grow" => {
                let m = self.opt_mem(c)?;
                out.push(if kw == "memory.size" { 0x3f } else { 0x40 });
                leb_u(u64::from(m), out);
            }
            "memory.copy" => {
                self.features |= F_BULK;
                let d = self.opt_mem(c)?;
                let s = if c.peek_atom().is_some_and(is_idx) {
                    self.opt_mem(c)?
                } else {
                    d
                };
                out.extend_from_slice(&[0xfc, 10]);
                leb_u(u64::from(d), out);
                leb_u(u64::from(s), out);
            }
            "memory.fill" => {
                self.features |= F_BULK;
                let m = self.opt_mem(c)?;
                out.extend_from_slice(&[0xfc, 11]);
                leb_u(u64::from(m), out);
            }
            "memory.init" => {
                self.features |= F_BULK;
                self.uses_data_ops = true;
                let a = need(c)?;
                let (m, d) = match c.idx() {
                    Some(b) => (self.mems.resolve(a)?, self.datas.resolve(b)?),
                    None => (0, self.datas.resolve(a)?),
                };
                if m != 0 {
                    self.features |= F_MULTI_MEMORY;
                }
                out.extend_from_slice(&[0xfc, 8]);
                leb_u(u64::from(d), out);
                leb_u(u64::from(m), out);
            }
            "data.drop" => {
                self.features |= F_BULK;
                self.uses_data_ops = true;
                let d = self.datas.resolve(need(c)?)?;
                out.extend_from_slice(&[0xfc, 9]);
                leb_u(u64::from(d), out);
            }
            "i32.const" => {
                let v = parse_int(c.atom()?, 32)?;
                out.push(0x41);
                leb_i(i64::from(v as u32 as i32), out);
            }
            "i64.const" => {
                let v = parse_int(c.atom()?, 64)?;
                out.push(0x42);
                leb_i(v as i64, out);
            }
            "f32.const" => {
                let v = parse_f32(c.atom()?)?;
                out.push(0x43);
                out.extend_from_slice(&v.to_le_bytes());
            }
            "f64.const" => {
                let v = parse_f64(c.atom()?)?;
                out.push(0x44);
                out.extend_from_slice(&v.to_le_bytes());
            }
            "ref.null" => {
                self.features |= F_REF_TYPES;
                let t = match c.atom()? {
                    "func" => 0x70,
                    "extern" => 0x6f,
                    _ => return e("unexpected token"),
                };
                out.push(0xd0);
                out.push(t);
            }
            "ref.is_null" => {
                self.features |= F_REF_TYPES;
                out.push(0xd1);
            }
            "ref.func" => {
                self.features |= F_REF_TYPES;
                let f = self.funcs.resolve(need(c)?)?;
                out.push(0xd2);
                leb_u(u64::from(f), out);
            }
            _ => return Err(format!("unknown operator {kw}")),
        }
        Ok(())
    }
}

/// A lane index immediate (`0..=255`; the validator checks the lane count).
fn lane_index(s: &str) -> R<u8> {
    if s.starts_with('+') || s.starts_with('-') {
        return e("malformed lane index");
    }
    let v = parse_u32(s).map_err(|_| String::from("malformed lane index"))?;
    u8::try_from(v).map_err(|_| String::from("malformed lane index"))
}

/// The lanes of a `v128.const SHAPE lane*` (or an argument constant), packed
/// little-endian.
pub(crate) fn v128_const(c: &mut Cur) -> R<u128> {
    let shape = c.atom()?;
    let (n, bits, float) = match shape {
        "i8x16" => (16, 8, false),
        "i16x8" => (8, 16, false),
        "i32x4" => (4, 32, false),
        "i64x2" => (2, 64, false),
        "f32x4" => (4, 32, true),
        "f64x2" => (2, 64, true),
        _ => return e("unexpected token"),
    };
    let mut v: u128 = 0;
    for i in 0..n {
        let a = c.atom()?;
        let lane: u64 = match (float, bits) {
            (true, 32) => u64::from(parse_f32(a)?),
            (true, _) => parse_f64(a)?,
            (false, _) => parse_int(a, bits)?,
        };
        v |= u128::from(lane) << (bits * i);
    }
    Ok(v)
}

/// Compiles a whole text module source: either `(module …)` or bare fields.
pub(crate) fn compile_source(src: &str) -> R<(Vec<u8>, u32)> {
    let items = super::sexpr::parse(src)?;
    if items.len() == 1
        && let Some(l) = items[0].list()
        && l.first().and_then(Sx::atom) == Some("module")
    {
        let mut c = Cur::new(l, 1);
        c.id();
        if c.peek_atom() == Some("binary") {
            c.next();
            let mut bytes = Vec::new();
            while !c.done() {
                bytes.extend_from_slice(c.string()?);
            }
            return Ok((bytes, 0));
        }
        return compile(&l[c.pos..]);
    }
    if items.iter().any(|x| x.head() == Some("module")) {
        return e("unexpected token");
    }
    compile(&items)
}
