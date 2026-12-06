//! The binary decoder: section framing, LEB128, names, types, imports and the
//! module-level entities. Function bodies are returned raw (with their local
//! declarations decoded) for the validator to type-check and lower.

use super::{
    ConstExpr, ConstOp, DataMode, DataSegment, ElemMode, ElemSegment, Export, ExternKind, FuncType,
    GlobalType, Import, ImportDesc, MemType, Module, TableType, ValType, WasmRtError,
};
use alloc::string::String;
use alloc::vec::Vec;

/// A cap on speculative `Vec::with_capacity` reserves driven by a declared
/// count, so an attacker-chosen count can't pre-reserve a huge buffer.
const MAX_RESERVE: usize = 1024;

/// The WebAssembly 2.0 limit on memory size, in pages (4 GiB).
pub(crate) const MAX_PAGES: u32 = 65536;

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
    fn uleb(&mut self, bits: u32) -> Result<u64, WasmRtError> {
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

pub(crate) fn val_type(b: u8) -> Result<ValType, WasmRtError> {
    Ok(match b {
        0x7f => ValType::I32,
        0x7e => ValType::I64,
        0x7d => ValType::F32,
        0x7c => ValType::F64,
        0x70 => ValType::FuncRef,
        0x6f => ValType::ExternRef,
        0x69 => ValType::ExnRef,
        0x7b => ValType::V128,
        _ => return err("malformed value type"),
    })
}

pub(crate) fn ref_type(b: u8) -> Result<ValType, WasmRtError> {
    match b {
        0x70 => Ok(ValType::FuncRef),
        0x6f => Ok(ValType::ExternRef),
        0x69 => Ok(ValType::ExnRef),
        _ => err("malformed reference type"),
    }
}

/// Reads limits; `shareable` admits the threads proposal's shared flag
/// (bit 1: `0x02` shared without a maximum — rejected by validation —
/// and `0x03` shared with one). Returns `(min, max, shared)`.
fn limits(s: &mut Reader, shareable: bool) -> Result<(u32, Option<u32>, bool), WasmRtError> {
    let flag = s.byte()?;
    let shared = match flag {
        0x00 | 0x01 => false,
        0x02 | 0x03 if shareable => true,
        _ => return err("integer too large"),
    };
    let min = s.u32()?;
    let max = if flag & 1 == 1 { Some(s.u32()?) } else { None };
    Ok((min, max, shared))
}

fn table_type(s: &mut Reader) -> Result<TableType, WasmRtError> {
    let elem = ref_type(s.byte()?)?;
    let (min, max, _) = limits(s, false)?;
    Ok(TableType { elem, min, max })
}

fn mem_type(s: &mut Reader) -> Result<MemType, WasmRtError> {
    let (min, max, shared) = limits(s, true)?;
    Ok(MemType { min, max, shared })
}

fn global_type(s: &mut Reader) -> Result<GlobalType, WasmRtError> {
    let ty = val_type(s.byte()?)?;
    let mutable = match s.byte()? {
        0 => false,
        1 => true,
        _ => return err("malformed mutability"),
    };
    Ok(GlobalType { ty, mutable })
}

/// Reads a constant expression up to and including its `end`. Unknown or
/// non-constant instructions are rejected here; typing is the validator's job.
pub(crate) fn const_expr(s: &mut Reader) -> Result<ConstExpr, WasmRtError> {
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
            0xd0 => ConstOp::RefNull(ref_type(s.byte()?)?),
            0xd2 => ConstOp::RefFunc(s.u32()?),
            0x23 => ConstOp::GlobalGet(s.u32()?),
            0x6a | 0x6b | 0x6c | 0x7c | 0x7d | 0x7e => ConstOp::Arith(op),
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
            1 => {
                let n = s.count()?;
                m.types.reserve(n.min(MAX_RESERVE));
                for _ in 0..n {
                    if s.byte()? != 0x60 {
                        return err("integer representation too long");
                    }
                    let np = s.count()?;
                    let mut params = Vec::with_capacity(np.min(MAX_RESERVE));
                    for _ in 0..np {
                        params.push(val_type(s.byte()?)?);
                    }
                    let nr = s.count()?;
                    let mut results = Vec::with_capacity(nr.min(MAX_RESERVE));
                    for _ in 0..nr {
                        results.push(val_type(s.byte()?)?);
                    }
                    m.types.push(FuncType { params, results });
                }
            }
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
                            let t = table_type(&mut s)?;
                            m.tables.push(t.clone());
                            m.n_table_imports += 1;
                            ImportDesc::Table(t)
                        }
                        2 => {
                            let t = mem_type(&mut s)?;
                            m.mems.push(t);
                            m.n_mem_imports += 1;
                            ImportDesc::Memory(t)
                        }
                        3 => {
                            let t = global_type(&mut s)?;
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
                    let t = table_type(&mut s)?;
                    m.tables.push(t);
                }
            }
            5 => {
                let n = s.count()?;
                for _ in 0..n {
                    let t = mem_type(&mut s)?;
                    m.mems.push(t);
                }
            }
            6 => {
                let n = s.count()?;
                for _ in 0..n {
                    let t = global_type(&mut s)?;
                    let init = const_expr(&mut s)?;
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
                    m.elems.push(elem_segment(&mut s)?);
                }
            }
            12 => m.data_count = Some(s.u32()?),
            10 => {
                let n = s.count()?;
                if n != n_declared_funcs.unwrap_or(0) {
                    return err("function and code section have inconsistent lengths");
                }
                for _ in 0..n {
                    let size = s.u32()? as usize;
                    let fb = s.bytes(size)?;
                    let mut b = Reader::new(fb);
                    let groups = b.count()?;
                    let mut total: u64 = 0;
                    let mut locals = Vec::new();
                    for _ in 0..groups {
                        let cnt = b.u32()?;
                        let t = val_type(b.byte()?)?;
                        total += u64::from(cnt);
                        if total > u64::from(u32::MAX) {
                            return err("too many locals");
                        }
                        if total > u64::from(limits.max_locals) {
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
                            offset: const_expr(&mut s)?,
                        },
                        1 => DataMode::Passive,
                        2 => {
                            let mem = s.u32()?;
                            DataMode::Active {
                                mem,
                                offset: const_expr(&mut s)?,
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

fn elem_segment(s: &mut Reader) -> Result<ElemSegment, WasmRtError> {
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
            offset: const_expr(s)?,
        }
    };
    // Forms 0 and 4 have an implicit `funcref`; the others an explicit kind.
    let ty = if flags & 3 == 0 {
        ValType::FuncRef
    } else if exprs {
        ref_type(s.byte()?)?
    } else {
        if s.byte()? != 0x00 {
            return err("malformed element kind");
        }
        ValType::FuncRef
    };
    let n = s.count()?;
    let mut items = Vec::with_capacity(n.min(MAX_RESERVE));
    for _ in 0..n {
        items.push(if exprs {
            const_expr(s)?
        } else {
            ConstExpr(alloc::vec![ConstOp::RefFunc(s.u32()?)])
        });
    }
    Ok(ElemSegment { mode, ty, items })
}
