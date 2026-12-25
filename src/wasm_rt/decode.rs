//! The binary decoder: section framing, LEB128, names, types, imports and the
//! module-level entities. Function bodies are returned raw (with their local
//! declarations decoded) for the validator to type-check and lower.

use super::types::{CompType, FieldType, StorageType, SubType};
use super::{
    ConstExpr, ConstOp, DataMode, DataSegment, ElemMode, ElemSegment, Export, ExternKind, FuncType,
    GlobalType, HeapType, Import, ImportDesc, MemType, Module, RefType, TableType, ValType,
    WasmRtError,
};
use alloc::string::String;
use alloc::vec::Vec;

/// A cap on speculative `Vec::with_capacity` reserves driven by a declared
/// count, so an attacker-chosen count can't pre-reserve a huge buffer.
const MAX_RESERVE: usize = 1024;

/// The WebAssembly 2.0 limit on memory size, in pages (4 GiB).
pub(crate) const MAX_PAGES: u32 = 65536;

/// The most locals (summed over every function) one module may declare.
/// Each costs a type while decoding and up to two slots once validated, and
/// a function's few bytes may declare up to the per-function limit, so
/// without a module-wide bound a ~1 MB module could ask for ~100 GB. Real
/// modules stay far below (binaryen's output averages tens per function).
pub(crate) const MAX_MODULE_LOCALS: u64 = 8_000_000;

/// A raw function body: declared locals plus the instruction bytes.
pub(crate) struct RawBody<'a> {
    pub(crate) locals: Vec<ValType>,
    pub(crate) code: &'a [u8],
}

/// A cursor over a byte slice with the binary format's primitive readers.
pub(crate) struct Reader<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) pos: usize,
}

fn err<T>(m: &'static str) -> Result<T, WasmRtError> {
    Err(WasmRtError(m))
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn done(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    pub(crate) fn byte(&mut self) -> Result<u8, WasmRtError> {
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or(WasmRtError("unexpected end"))?;
        self.pos += 1;
        Ok(b)
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Result<&'a [u8], WasmRtError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|e| *e <= self.bytes.len())
            .ok_or(WasmRtError("unexpected end"))?;
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    /// An unsigned LEB128 of at most `bits` significant bits.
    pub(crate) fn uleb(&mut self, bits: u32) -> Result<u64, WasmRtError> {
        let mut result: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.byte()?;
            let low = u64::from(b & 0x7f);
            if shift + 7 > bits {
                // The final permitted byte: no continuation, and the bits past
                // `bits` must be zero.
                let avail = bits - shift;
                if b & 0x80 != 0 {
                    return err("integer representation too long");
                }
                if low >> avail != 0 {
                    return err("integer too large");
                }
            }
            result |= low << shift;
            if b & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    /// A signed LEB128 of at most `bits` significant bits.
    fn sleb(&mut self, bits: u32) -> Result<i64, WasmRtError> {
        let mut result: i64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.byte()?;
            let low = i64::from(b & 0x7f);
            if shift + 7 >= bits {
                // Final byte: no continuation; the unused high bits must be a
                // sign extension of the last significant bit.
                if b & 0x80 != 0 {
                    return err("integer representation too long");
                }
                let avail = bits - shift; // significant bits in this byte (1..=7)
                if avail < 7 {
                    let sign = (b >> (avail - 1)) & 1;
                    let mask = (0x7fu8 >> avail) << avail; // the unused bits
                    let expect = if sign == 1 { mask } else { 0 };
                    if b & mask != expect {
                        return err("integer too large");
                    }
                }
            }
            result |= low << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if shift < 64 && b & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32, WasmRtError> {
        Ok(self.uleb(32)? as u32)
    }

    pub(crate) fn i32(&mut self) -> Result<i32, WasmRtError> {
        Ok(self.sleb(32)? as i32)
    }

    pub(crate) fn i64(&mut self) -> Result<i64, WasmRtError> {
        self.sleb(64)
    }

    /// A block type's signed 33-bit index form.
    pub(crate) fn s33(&mut self) -> Result<i64, WasmRtError> {
        self.sleb(33)
    }

    pub(crate) fn f32_bits(&mut self) -> Result<u32, WasmRtError> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn f64_bits(&mut self) -> Result<u64, WasmRtError> {
        let b = self.bytes(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }

    fn name(&mut self) -> Result<String, WasmRtError> {
        let n = self.u32()? as usize;
        let b = self.bytes(n)?;
        core::str::from_utf8(b)
            .map(String::from)
            .map_err(|_| WasmRtError("malformed UTF-8 encoding"))
    }

    /// A vector length, sanity-checked against the bytes left (every element
    /// takes at least one byte), so a huge count fails fast.
    fn count(&mut self) -> Result<usize, WasmRtError> {
        let n = self.u32()? as usize;
        if n > self.bytes.len() - self.pos.min(self.bytes.len()) {
            return err("unexpected end");
        }
        Ok(n)
    }
}

impl Reader<'_> {
    /// A 16-byte little-endian `v128` immediate.
    pub(crate) fn v128(&mut self) -> Result<u128, WasmRtError> {
        let b = self.bytes(16)?;
        let mut a = [0u8; 16];
        a.copy_from_slice(b);
        Ok(u128::from_le_bytes(a))
    }
}

/// The abstract heap type with binary code `b` (also the nullable
/// shorthand reference type's byte).
pub(crate) fn abstract_heap(b: u8) -> Option<HeapType> {
    Some(match b {
        0x70 => HeapType::Func,
        0x6f => HeapType::Extern,
        0x6e => HeapType::Any,
        0x6d => HeapType::Eq,
        0x6c => HeapType::I31,
        0x6b => HeapType::Struct,
        0x6a => HeapType::Array,
        0x73 => HeapType::NoFunc,
        0x72 => HeapType::NoExtern,
        0x71 => HeapType::None,
        0x69 => HeapType::Exn,
        0x74 => HeapType::NoExn,
        _ => return None,
    })
}

/// Resolves a type index to its heap type (`None`: unknown type).
pub(crate) type Kinds<'k> = &'k dyn Fn(u32) -> Option<HeapType>;

/// The [`Kinds`] of a module's type section.
pub(crate) fn module_kinds(m: &Module) -> impl Fn(u32) -> Option<HeapType> + '_ {
    |i| m.defs.get(i as usize).map(|d| d.heap(i))
}

/// A heap type (`s33`): an abstract type's code, or a type index.
pub(crate) fn heap_type(s: &mut Reader, kinds: Kinds) -> Result<HeapType, WasmRtError> {
    let v = s.s33()?;
    if v >= 0 {
        return kinds(v as u32).ok_or(WasmRtError("unknown type"));
    }
    abstract_heap((v & 0x7f) as u8).ok_or(WasmRtError("malformed heap type"))
}

/// Whether `b` starts a value type.
pub(crate) fn is_val_type_byte(b: u8) -> bool {
    matches!(b, 0x7b..=0x7f | 0x63 | 0x64) || abstract_heap(b).is_some()
}

/// A value type: a number type, `v128`, `(ref null? ht)` or a shorthand.
pub(crate) fn val_type(s: &mut Reader, kinds: Kinds) -> Result<ValType, WasmRtError> {
    let b = s.byte()?;
    Ok(match b {
        0x7f => ValType::I32,
        0x7e => ValType::I64,
        0x7d => ValType::F32,
        0x7c => ValType::F64,
        0x7b => ValType::V128,
        _ => ValType::Ref(ref_type_after(s, b, kinds, "malformed value type")?),
    })
}

/// A reference type.
pub(crate) fn ref_type(s: &mut Reader, kinds: Kinds) -> Result<ValType, WasmRtError> {
    let b = s.byte()?;
    Ok(ValType::Ref(ref_type_after(
        s,
        b,
        kinds,
        "malformed reference type",
    )?))
}

fn ref_type_after(
    s: &mut Reader,
    b: u8,
    kinds: Kinds,
    bad: &'static str,
) -> Result<RefType, WasmRtError> {
    match b {
        0x63 => Ok(RefType::null(heap_type(s, kinds)?)),
        0x64 => Ok(RefType::non_null(heap_type(s, kinds)?)),
        b => abstract_heap(b).map(RefType::null).ok_or(WasmRtError(bad)),
    }
}

/// A struct field / array element type.
fn field_type(s: &mut Reader, kinds: Kinds) -> Result<FieldType, WasmRtError> {
    let storage = match s.bytes.get(s.pos) {
        Some(0x78) => {
            s.pos += 1;
            StorageType::I8
        }
        Some(0x77) => {
            s.pos += 1;
            StorageType::I16
        }
        _ => StorageType::Val(val_type(s, kinds)?),
    };
    let mutable = match s.byte()? {
        0 => false,
        1 => true,
        _ => return err("malformed mutability"),
    };
    Ok(FieldType { storage, mutable })
}

/// One `subtype` of a recursion group.
fn sub_type(s: &mut Reader, kinds: Kinds) -> Result<SubType, WasmRtError> {
    let mut b = s.byte()?;
    let (is_final, sup) = if b == 0x50 || b == 0x4f {
        let n = s.count()?;
        if n > 1 {
            return err("multiple supertypes");
        }
        let sup = if n == 1 { Some(s.u32()?) } else { None };
        let f = b == 0x4f;
        b = s.byte()?;
        (f, sup)
    } else {
        (true, None)
    };
    let comp = match b {
        0x60 => {
            let np = s.count()?;
            let mut params = Vec::with_capacity(np.min(MAX_RESERVE));
            for _ in 0..np {
                params.push(val_type(s, kinds)?);
            }
            let nr = s.count()?;
            let mut results = Vec::with_capacity(nr.min(MAX_RESERVE));
            for _ in 0..nr {
                results.push(val_type(s, kinds)?);
            }
            CompType::Func(FuncType { params, results })
        }
        0x5f => {
            let n = s.count()?;
            let mut fields = Vec::with_capacity(n.min(MAX_RESERVE));
            for _ in 0..n {
                fields.push(field_type(s, kinds)?);
            }
            CompType::Struct(fields)
        }
        0x5e => CompType::Array(field_type(s, kinds)?),
        _ => return err("malformed type definition"),
    };
    Ok(SubType {
        is_final,
        sup,
        comp,
    })
}

/// The type section: recursion groups of type definitions. References
/// into a group are decoded before the group's kinds are known, then fixed.
fn type_section(s: &mut Reader, m: &mut Module) -> Result<(), WasmRtError> {
    let n = s.count()?;
    for _ in 0..n {
        let start = m.defs.len() as u32;
        let count = if s.bytes.get(s.pos) == Some(&0x4e) {
            s.pos += 1;
            s.count()?
        } else {
            1
        };
        let end = start as u64 + count as u64;
        if end > u64::from(u32::MAX >> 1) {
            return err("too many types");
        }
        let end = end as u32;
        let mut group = Vec::with_capacity(count.min(MAX_RESERVE));
        {
            let defs = &m.defs;
            let kinds = |i: u32| {
                if i < start {
                    defs.get(i as usize).map(|d| d.heap(i))
                } else if i < end {
                    Some(HeapType::DefFunc(i))
                } else {
                    None
                }
            };
            for _ in 0..count {
                group.push(sub_type(s, &kinds)?);
            }
        }
        // Fix the kinds of references into the group.
        let kinds_in: Vec<HeapType> = group
            .iter()
            .enumerate()
            .map(|(k, d)| d.heap(start + k as u32))
            .collect();
        let fix = |t: ValType| match t {
            ValType::Ref(rt) => match rt.heap.def_index() {
                Some(i) if (start..end).contains(&i) => ValType::Ref(RefType {
                    nullable: rt.nullable,
                    heap: kinds_in[(i - start) as usize],
                }),
                _ => t,
            },
            t => t,
        };
        let fix_field = |f: FieldType| FieldType {
            storage: match f.storage {
                StorageType::Val(t) => StorageType::Val(fix(t)),
                st => st,
            },
            mutable: f.mutable,
        };
        for d in &mut group {
            match &mut d.comp {
                CompType::Func(ft) => {
                    for t in ft.params.iter_mut().chain(ft.results.iter_mut()) {
                        *t = fix(*t);
                    }
                }
                CompType::Struct(fs) => {
                    for f in fs.iter_mut() {
                        *f = fix_field(*f);
                    }
                }
                CompType::Array(f) => *f = fix_field(*f),
            }
        }
        for d in group {
            m.types.push(match &d.comp {
                CompType::Func(ft) => ft.clone(),
                _ => FuncType::default(),
            });
            m.defs.push(d);
            m.rec_group.push((start, count as u32));
        }
    }
    Ok(())
}

/// Limits as decoded: minimum, optional maximum, shared, 64-bit addresses.
type Limits = (u64, Option<u64>, bool, bool);

/// Reads limits. The flags byte: bit 0 a maximum follows, bit 1 shared
/// (threads; only when `shareable` — `0x02`, shared without a maximum, is
/// rejected by validation), bit 2 `i64` addresses (memory64, whose sizes
/// are 64-bit LEB128s).
fn limits(s: &mut Reader, shareable: bool, memory64: bool) -> Result<Limits, WasmRtError> {
    let flag = s.byte()?;
    let known = if memory64 { 0x07 } else { 0x03 };
    if flag & !known != 0 || (!shareable && flag & 0x02 != 0) {
        return err("integer too large");
    }
    let (shared, addr64) = (flag & 0x02 != 0, flag & 0x04 != 0);
    let mut size = || {
        if addr64 {
            s.uleb(64)
        } else {
            s.u32().map(u64::from)
        }
    };
    let min = size()?;
    let max = if flag & 1 == 1 { Some(size()?) } else { None };
    Ok((min, max, shared, addr64))
}

fn table_type(s: &mut Reader, kinds: Kinds, memory64: bool) -> Result<TableType, WasmRtError> {
    let elem = ref_type(s, kinds)?;
    let (min, max, _, addr64) = limits(s, false, memory64)?;
    Ok(TableType {
        elem,
        min,
        max,
        addr64,
    })
}

fn mem_type(s: &mut Reader, memory64: bool) -> Result<MemType, WasmRtError> {
    let (min, max, shared, addr64) = limits(s, true, memory64)?;
    Ok(MemType {
        min,
        max,
        shared,
        addr64,
    })
}

fn global_type(s: &mut Reader, kinds: Kinds) -> Result<GlobalType, WasmRtError> {
    let ty = val_type(s, kinds)?;
    let mutable = match s.byte()? {
        0 => false,
        1 => true,
        _ => return err("malformed mutability"),
    };
    Ok(GlobalType { ty, mutable })
}

/// Reads a constant expression up to and including its `end`. Unknown or
/// non-constant instructions are rejected here; typing is the validator's job.
pub(crate) fn const_expr(s: &mut Reader, kinds: Kinds) -> Result<ConstExpr, WasmRtError> {
    let mut ops = Vec::new();
    loop {
        let op = s.byte()?;
        ops.push(match op {
            0x0b => return Ok(ConstExpr(ops)),
            0x41 => ConstOp::Const(ValType::I32, u128::from(s.i32()? as u32)),
            0x42 => ConstOp::Const(ValType::I64, u128::from(s.i64()? as u64)),
            0x43 => ConstOp::Const(ValType::F32, u128::from(s.f32_bits()?)),
            0x44 => ConstOp::Const(ValType::F64, u128::from(s.f64_bits()?)),
            0xfd => {
                if s.u32()? != 12 {
                    return err("constant expression required");
                }
                ConstOp::Const(ValType::V128, s.v128()?)
            }
            0xd0 => ConstOp::RefNull(ValType::Ref(RefType::null(heap_type(s, kinds)?))),
            0xd2 => ConstOp::RefFunc(s.u32()?),
            0x23 => ConstOp::GlobalGet(s.u32()?),
            0x6a | 0x6b | 0x6c | 0x7c | 0x7d | 0x7e => ConstOp::Arith(op),
            0xfb => match s.u32()? {
                0 => ConstOp::StructNew(s.u32()?),
                1 => ConstOp::StructNewDefault(s.u32()?),
                6 => ConstOp::ArrayNew(s.u32()?),
                7 => ConstOp::ArrayNewDefault(s.u32()?),
                8 => {
                    let t = s.u32()?;
                    ConstOp::ArrayNewFixed(t, s.u32()?)
                }
                26 => ConstOp::AnyConvertExtern,
                27 => ConstOp::ExternConvertAny,
                28 => ConstOp::RefI31,
                _ => return err("constant expression required"),
            },
            _ => return err("constant expression required"),
        });
        if ops.len() > 1 << 16 {
            return err("constant expression too long");
        }
    }
}

/// The ordering rank of a non-custom section id (the data-count section, id
/// 12, sits between element and code).
fn section_rank(id: u8) -> Option<u8> {
    // (The tag section, id 13, sits between memory and global.)
    Some(match id {
        1..=5 => id,
        13 => 6,
        6..=9 => id + 1,
        12 => 11,
        10 => 12,
        11 => 13,
        _ => return None,
    })
}

/// A tag type: the attribute byte (0, exception) and a type index.
fn tag_type(s: &mut Reader) -> Result<u32, WasmRtError> {
    if s.byte()? != 0 {
        return err("malformed tag attribute");
    }
    s.u32()
}

/// Decodes `bytes` into a module plus the raw function bodies.
pub(crate) fn decode<'a>(
    bytes: &'a [u8],
    limits: &crate::limits::WasmLimits,
) -> Result<(Module, Vec<RawBody<'a>>), WasmRtError> {
    let mut r = Reader::new(bytes);
    if r.bytes(4).map_err(|_| WasmRtError("unexpected end"))? != b"\0asm" {
        return err("magic header not detected");
    }
    if r.bytes(4).map_err(|_| WasmRtError("unexpected end"))? != [1, 0, 0, 0] {
        return err("unknown binary version");
    }
    let mut m = Module {
        limits: *limits,
        ..Module::default()
    };
    let mut bodies: Vec<RawBody<'a>> = Vec::new();
    let mut n_declared_funcs: Option<usize> = None;
    let mut last_rank = 0u8;
    while !r.done() {
        let id = r.byte()?;
        let size = r.u32()? as usize;
        let body = r
            .bytes(size)
            .map_err(|_| WasmRtError("length out of bounds"))?;
        let mut s = Reader::new(body);
        if id == 0 {
            // Custom section: a valid UTF-8 name, then opaque bytes (kept for
            // `WebAssembly.Module.customSections`).
            let name = s.name()?;
            let rest = s.bytes.get(s.pos..).unwrap_or(&[]).to_vec();
            m.customs.push((name, rest));
            continue;
        }
        let rank = section_rank(id).ok_or(WasmRtError("malformed section id"))?;
        if rank <= last_rank {
            return err("unexpected content after last section");
        }
        last_rank = rank;
        match id {
            1 => type_section(&mut s, &mut m)?,
            2 => {
                let n = s.count()?;
                for _ in 0..n {
                    let module = s.name()?;
                    let name = s.name()?;
                    let desc = match s.byte()? {
                        0 => {
                            let t = s.u32()?;
                            m.funcs.push(t);
                            m.n_func_imports += 1;
                            ImportDesc::Func(t)
                        }
                        1 => {
                            let t = table_type(&mut s, &module_kinds(&m), limits.memory64)?;
                            m.tables.push(t.clone());
                            m.n_table_imports += 1;
                            ImportDesc::Table(t)
                        }
                        2 => {
                            let t = mem_type(&mut s, limits.memory64)?;
                            m.mems.push(t);
                            m.n_mem_imports += 1;
                            ImportDesc::Memory(t)
                        }
                        3 => {
                            let t = global_type(&mut s, &module_kinds(&m))?;
                            m.globals.push(t);
                            m.n_global_imports += 1;
                            ImportDesc::Global(t)
                        }
                        4 => {
                            let t = tag_type(&mut s)?;
                            m.tags.push(t);
                            m.n_tag_imports += 1;
                            ImportDesc::Tag(t)
                        }
                        _ => return err("malformed import kind"),
                    };
                    m.imports.push(Import { module, name, desc });
                }
            }
            3 => {
                let n = s.count()?;
                for _ in 0..n {
                    m.funcs.push(s.u32()?);
                }
                n_declared_funcs = Some(n);
            }
            4 => {
                let n = s.count()?;
                for _ in 0..n {
                    // `0x40 0x00`: a table type with an initializer.
                    let init = if s.bytes.get(s.pos) == Some(&0x40) {
                        s.pos += 1;
                        if s.byte()? != 0 {
                            return err("malformed table");
                        }
                        let t = table_type(&mut s, &module_kinds(&m), limits.memory64)?;
                        Some((t, const_expr(&mut s, &module_kinds(&m))?))
                    } else {
                        None
                    };
                    match init {
                        Some((t, e)) => {
                            m.tables.push(t);
                            m.table_inits.push(Some(e));
                        }
                        None => {
                            let t = table_type(&mut s, &module_kinds(&m), limits.memory64)?;
                            m.tables.push(t);
                            m.table_inits.push(None);
                        }
                    }
                }
            }
            5 => {
                let n = s.count()?;
                for _ in 0..n {
                    let t = mem_type(&mut s, limits.memory64)?;
                    m.mems.push(t);
                }
            }
            6 => {
                let n = s.count()?;
                for _ in 0..n {
                    let t = global_type(&mut s, &module_kinds(&m))?;
                    let init = const_expr(&mut s, &module_kinds(&m))?;
                    m.globals.push(t);
                    m.global_inits.push(init);
                }
            }
            7 => {
                let n = s.count()?;
                for _ in 0..n {
                    let name = s.name()?;
                    let kind = match s.byte()? {
                        0 => ExternKind::Func,
                        1 => ExternKind::Table,
                        2 => ExternKind::Memory,
                        3 => ExternKind::Global,
                        4 => ExternKind::Tag,
                        _ => return err("malformed export kind"),
                    };
                    let index = s.u32()?;
                    m.exports.push(Export { name, kind, index });
                }
            }
            13 => {
                let n = s.count()?;
                for _ in 0..n {
                    m.tags.push(tag_type(&mut s)?);
                }
            }
            8 => m.start = Some(s.u32()?),
            9 => {
                let n = s.count()?;
                for _ in 0..n {
                    let e = elem_segment(&mut s, &module_kinds(&m))?;
                    m.elems.push(e);
                }
            }
            12 => m.data_count = Some(s.u32()?),
            10 => {
                let n = s.count()?;
                if n != n_declared_funcs.unwrap_or(0) {
                    return err("function and code section have inconsistent lengths");
                }
                let mut module_locals: u64 = 0;
                for _ in 0..n {
                    let size = s.u32()? as usize;
                    let fb = s.bytes(size)?;
                    let mut b = Reader::new(fb);
                    let groups = b.count()?;
                    let mut total: u64 = 0;
                    let mut locals = Vec::new();
                    for _ in 0..groups {
                        let cnt = b.u32()?;
                        let t = val_type(&mut b, &module_kinds(&m))?;
                        total += u64::from(cnt);
                        if total > u64::from(u32::MAX) {
                            return err("too many locals");
                        }
                        if total > u64::from(limits.max_locals) {
                            return err("too many locals");
                        }
                        // Locals are expanded eagerly (a type each here,
                        // default slots at validation), and a few bytes
                        // declare thousands: bound the whole module too.
                        module_locals += u64::from(cnt);
                        if module_locals > MAX_MODULE_LOCALS {
                            return err("too many locals");
                        }
                        locals.extend(core::iter::repeat_n(t, cnt as usize));
                    }
                    bodies.push(RawBody {
                        locals,
                        code: &fb[b.pos..],
                    });
                }
            }
            11 => {
                let n = s.count()?;
                if let Some(dc) = m.data_count
                    && dc as usize != n
                {
                    return err("data count and data section have inconsistent lengths");
                }
                for _ in 0..n {
                    let mode = match s.u32()? {
                        0 => DataMode::Active {
                            mem: 0,
                            offset: const_expr(&mut s, &module_kinds(&m))?,
                        },
                        1 => DataMode::Passive,
                        2 => {
                            let mem = s.u32()?;
                            DataMode::Active {
                                mem,
                                offset: const_expr(&mut s, &module_kinds(&m))?,
                            }
                        }
                        _ => return err("malformed data segment kind"),
                    };
                    let len = s.u32()? as usize;
                    let bytes = s.bytes(len)?.to_vec();
                    m.datas.push(DataSegment { mode, bytes });
                }
            }
            _ => return err("malformed section id"),
        }
        if !s.done() {
            return err("section size mismatch");
        }
    }
    if bodies.len() != n_declared_funcs.unwrap_or(0) {
        return err("function and code section have inconsistent lengths");
    }
    if let Some(dc) = m.data_count
        && dc as usize != m.datas.len()
    {
        return err("data count and data section have inconsistent lengths");
    }
    Ok((m, bodies))
}

fn elem_segment(s: &mut Reader, kinds: Kinds) -> Result<ElemSegment, WasmRtError> {
    let flags = s.u32()?;
    if flags > 7 {
        return err("malformed elements segment kind");
    }
    let passive_or_decl = flags & 1 != 0;
    let explicit_table = flags & 2 != 0;
    let exprs = flags & 4 != 0;
    let mode = if passive_or_decl {
        if explicit_table {
            ElemMode::Declarative
        } else {
            ElemMode::Passive
        }
    } else {
        let table = if explicit_table { s.u32()? } else { 0 };
        ElemMode::Active {
            table,
            offset: const_expr(s, kinds)?,
        }
    };
    // Forms 0 and 4 have an implicit `funcref`; the others an explicit kind.
    let ty = if flags & 3 == 0 {
        ValType::FUNCREF
    } else if exprs {
        ref_type(s, kinds)?
    } else {
        if s.byte()? != 0x00 {
            return err("malformed element kind");
        }
        ValType::FUNCREF
    };
    let n = s.count()?;
    let mut items = Vec::with_capacity(n.min(MAX_RESERVE));
    for _ in 0..n {
        items.push(if exprs {
            const_expr(s, kinds)?
        } else {
            ConstExpr(alloc::vec![ConstOp::RefFunc(s.u32()?)])
        });
    }
    Ok(ElemSegment { mode, ty, items })
}
