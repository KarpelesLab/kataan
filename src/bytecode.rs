//! A portable serialization codec for the bytecode VM's compiled programs
//! (`ROADMAP.md` Phase D′ — serializable bytecode / code cache).
//!
//! A compiled program is a `Vec<FnProto>` (function 0 is the top-level body).
//! `serialize` turns it into a self-describing `KTBC` artifact — the common
//! [`crate::artifact`] envelope (magic, byte order, version, flags, payload
//! length, checksum) around the function table — that `deserialize` reloads
//! after checking the envelope. This is the artifact behind
//! `kataan compile app.js -o app.ktbc` / `kataan run app.ktbc`: parse and compile
//! once, then run from bytecode without re-parsing.
//!
//! Integers are in the writing host's byte order (recorded in the envelope;
//! a reader of either order decodes both); strings and lists are
//! length-prefixed; a `LoadConst` value is encoded by its primitive kind
//! (compile-time constants are never heap handles).
//!
//! # Loading
//!
//! - [`deserialize`](crate::bytecode::deserialize) is the **trusted** path: envelope + decode, no structural
//!   verification — for artifacts this process or its private cache wrote,
//!   whose checksum vouches they are what was written.
//! - [`deserialize_verified`](crate::bytecode::deserialize_verified) is the **untrusted** path: the same, then
//!   [`verify`](crate::bytecode::verify) — every register, function, jump/handler target, constant and
//!   proto header bound — before a single op runs.
//!
//! Pure, safe `alloc`-only Rust.

use crate::artifact::ByteOrder;
use crate::nanbox::{NanBox, Unpacked};
use crate::nbvm::{DeadRegs, FnProto, Op, Reg};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

const MAGIC: &[u8; 4] = b"KTBC";
/// Format version.
///
/// | version | change |
/// |---|---|
/// | 4 | the `EXT` (255) opcode prefix exists; `Op::CallSpreadMid` moved from primary tag 232 to extended sub-op 0 |
/// | 5 | the common [`crate::artifact`] envelope (byte order, flags, payload length, FNV-1a checksum) replaces `magic + u16 LE version`; integers in the writer's byte order; each proto record gains a `kind` byte (generator / class constructor / derived constructor) after `is_async`; trailing bytes are an error |
/// | 5 + flag 1 | [`FLAG_BODY_INDEX`]: a `u32` body byte length after each record's op count, for lazy loading ([`deserialize_lazy`]); additive — flagless v5 artifacts still load, and older builds reject the flag (`BadFlags` → recompile) |
/// | 6 | each proto record ends, after its body (outside the body length, so a lazy loader reads it with the header, eagerly), with its debug section: its source positions (a length-prefixed [`crate::nbvm::srcpos::Positions`] table, checked when read) and its script origin (`0` none, `1` the previous record's, `2` a new one: name, line offset `u32`, kind `u8`), for stack traces; v5 artifacts are rejected (`BadVersion` → recompile) |
/// | 6 + value tags 5-7 | a `LoadConst` of the hole / empty-completion / TDZ sentinel keeps its identity (it decoded as `undefined` before); additive — older builds reject the tag (`BadTag` → recompile) |
/// | 6 + EXT 2 | [`EXT_NAMED`]: the callee text of `CallValue` / `CallSpread` and the key of `RequireObjectCoercible` (their `TypeError` messages) survive a round trip (they decoded as `None` before); additive — older builds reject the sub-op (`BadExtTag` → recompile) |
const VERSION: u16 = 6;

// --- opcode tag allocation ---------------------------------------------------
//
// Every op is written as ONE primary tag byte followed by its fields
// (`write_op` / `read_op` below). Primary tags are never renumbered: changing
// what a tag means requires bumping `VERSION`.
//
// Primary tags (u8), as of VERSION 5 (unchanged since 4):
//   used   0-122, 140-141, 150-152, 160-164, 169-175, 180-184, 195-197,
//          200-201, 210-211, 225-231, 233-234
//   free   123-139, 142-149, 153-159, 165-168, 176-179, 185-194, 198-199,
//          202-209, 212-224, 232, 235-254 (232 was freed by moving
//          CallSpreadMid to EXT; 128-144 were handed out to in-flight
//          branches on 2026-11-28, so prefer EXT for anything new)
//   255    `EXT`: the extended prefix (below). Never assign 255 to an op.
//
// Extended ops: `EXT` + a little-endian `u16` sub-opcode + the op's fields,
// giving 65536 further encodings. To allocate a new op: take the next free
// sub-op, add a `const EXT_<NAME>: u16` next to `EXT_CALL_SPREAD_MID`, write
// it with `w_ext(EXT_<NAME>, out)` in `write_op`, and add an
// `EXT_<NAME> => Op::...` arm to `read_ext_op`. An unknown sub-op decodes to
// `DecodeError::BadExtTag`; a stream ending inside the prefix to `Truncated`.
// Adding a new sub-op does not need a `VERSION` bump (older builds reject it
// as `BadExtTag`); changing an existing one does.
//
// Extended sub-ops (u16):
//   0        Op::CallSpreadMid
//   1        Op::Decorator
//   2        EXT_NAMED: the error-message name of the op that follows
//   3-65535  free (allocate upward, one per op; record it on this line)

/// The primary tag that introduces an extended (`EXT` + `u16`) opcode.
const EXT: u8 = 255;
/// Extended sub-opcode of `Op::CallSpreadMid`.
const EXT_CALL_SPREAD_MID: u16 = 0;
/// Extended sub-opcode of `Op::Decorator`.
const EXT_DECORATOR: u16 = 1;
/// Extended sub-opcode `EXT_NAMED`: a prefix, not an op — a string, then an
/// ordinary `Op::CallValue` / `Op::CallSpread` / `Op::RequireObjectCoercible`
/// record whose error-message name (`name` / `key`) it is. Written only when
/// the op has one, so a nameless op encodes as before.
const EXT_NAMED: u16 = 2;

/// Why a bytecode artifact failed to load.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DecodeError {
    /// The `KTBC` magic was missing.
    BadMagic,
    /// The version is not understood by this build.
    BadVersion(u16),
    /// The buffer ended mid-record.
    Truncated,
    /// An unknown opcode/value tag (a corrupt or incompatible artifact).
    BadTag(u8),
    /// An unknown extended (`EXT`-prefixed) sub-opcode.
    BadExtTag(u16),
    /// The envelope's checksum, length or flags do not match its payload (a
    /// truncated write, bit rot): recompile.
    Corrupt,
    /// Bytes left over after the last function record.
    TrailingBytes,
    /// The artifact decoded cleanly but failed verification (a reference
    /// outside its declared bounds). Returned by load paths that must hand back
    /// a *runnable* function table from untrusted bytes, so verification is not
    /// optional — see [`VerifyError`].
    Unverified(VerifyError),
}

impl From<VerifyError> for DecodeError {
    fn from(e: VerifyError) -> Self {
        DecodeError::Unverified(e)
    }
}

// --- writers ---

/// The output of the encoder: the payload bytes and the byte order every
/// multi-byte field is written in.
struct Out {
    buf: Vec<u8>,
    order: ByteOrder,
}

impl Out {
    fn new(order: ByteOrder) -> Self {
        Out {
            buf: Vec::new(),
            order,
        }
    }
    fn push(&mut self, b: u8) {
        self.buf.push(b);
    }
    fn extend_from_slice(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
}

fn w_u8(v: u8, out: &mut Out) {
    out.push(v);
}
fn w_u16(v: u16, out: &mut Out) {
    let b = out.order.u16_bytes(v);
    out.extend_from_slice(&b);
}
fn w_u32(v: u32, out: &mut Out) {
    let b = out.order.u32_bytes(v);
    out.extend_from_slice(&b);
}
fn w_u64(v: u64, out: &mut Out) {
    let b = out.order.u64_bytes(v);
    out.extend_from_slice(&b);
}
fn w_usize(v: usize, out: &mut Out) {
    w_u32(v as u32, out);
}
/// Writes the `EXT` prefix and an extended sub-opcode (see the tag table at
/// the top of this file); the op's fields follow.
fn w_ext(sub: u16, out: &mut Out) {
    w_u8(EXT, out);
    w_u16(sub, out);
}
fn w_reg(v: Reg, out: &mut Out) {
    w_u16(v, out);
}
fn w_bool(v: bool, out: &mut Out) {
    out.push(u8::from(v));
}
fn w_str(s: &str, out: &mut Out) {
    w_u32(s.len() as u32, out);
    out.extend_from_slice(s.as_bytes());
}
/// A length-prefixed byte blob — the same wire shape as [`w_str`], but for
/// payloads that are WTF-8 rather than UTF-8 (a regex literal's source).
fn w_bytes(s: &[u8], out: &mut Out) {
    w_u32(s.len() as u32, out);
    out.extend_from_slice(s);
}
fn w_regs(rs: &[Reg], out: &mut Out) {
    w_u32(rs.len() as u32, out);
    for r in rs {
        w_reg(*r, out);
    }
}
fn w_u32s(xs: &[u32], out: &mut Out) {
    w_u32(xs.len() as u32, out);
    for x in xs {
        w_u32(*x, out);
    }
}
fn w_strs(xs: &[String], out: &mut Out) {
    w_u32(xs.len() as u32, out);
    for x in xs {
        w_str(x, out);
    }
}

/// Encodes a `LoadConst` value by its primitive kind.
fn w_value(v: NanBox, out: &mut Out) {
    // The internal sentinels unpack as `undefined` but are not it: the TDZ
    // marker a `let` / `const` / `class` binding starts with (a read throws a
    // ReferenceError), the array hole and the empty completion. Value tags
    // 5-7 (additive: an older build rejects them as `BadTag` and recompiles).
    if v.is_hole() {
        return w_u8(5, out);
    }
    if v.is_empty_completion() {
        return w_u8(6, out);
    }
    if v.is_tdz() {
        return w_u8(7, out);
    }
    match v.unpack() {
        Unpacked::Undefined => w_u8(0, out),
        Unpacked::Null => w_u8(1, out),
        Unpacked::Bool(b) => {
            w_u8(2, out);
            w_bool(b, out);
        }
        Unpacked::Number(n) => {
            w_u8(3, out);
            w_u64(n.to_bits(), out);
        }
        Unpacked::Handle(h) => {
            w_u8(4, out);
            w_u64(h, out);
        }
    }
}

// --- readers ---

/// A cursor over the artifact bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    order: ByteOrder,
}

impl<'a> Reader<'a> {
    /// Bytes left to read. Used to bound any pre-allocation against the input
    /// size so an attacker-controlled count can't request a huge reservation
    /// before the bytes that would fill it are even read (mirrors SNAP-1).
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let slice = self
            .bytes
            .get(self.pos..end)
            .ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        let o = self.order;
        let b = self.take(2)?;
        Ok(o.read_u16([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        let o = self.order;
        let b = self.take(4)?;
        Ok(o.read_u32([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        let o = self.order;
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(o.read_u64(a))
    }
    fn usize(&mut self) -> Result<usize, DecodeError> {
        Ok(self.u32()? as usize)
    }
    fn reg(&mut self) -> Result<Reg, DecodeError> {
        self.u16()
    }
    fn boolean(&mut self) -> Result<bool, DecodeError> {
        Ok(self.u8()? != 0)
    }
    fn string(&mut self) -> Result<String, DecodeError> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
    /// A length-prefixed byte blob written by `w_bytes` (WTF-8, kept verbatim).
    fn byte_string(&mut self) -> Result<Vec<u8>, DecodeError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    fn regs(&mut self) -> Result<Vec<Reg>, DecodeError> {
        let n = self.u32()? as usize;
        // Each `Reg` is a u16 (2 bytes); clamp the reservation to what the
        // remaining input could possibly hold so a hostile count can't trigger
        // a giant allocation before the bytes are read.
        let mut v = Vec::with_capacity(n.min(self.remaining() / 2));
        for _ in 0..n {
            v.push(self.reg()?);
        }
        Ok(v)
    }
    fn u32s(&mut self) -> Result<Vec<u32>, DecodeError> {
        let n = self.u32()? as usize;
        // Each element is 4 bytes.
        let mut v = Vec::with_capacity(n.min(self.remaining() / 4));
        for _ in 0..n {
            v.push(self.u32()?);
        }
        Ok(v)
    }
    fn strings(&mut self) -> Result<Vec<String>, DecodeError> {
        let n = self.u32()? as usize;
        // Each string is at least its 4-byte length prefix.
        let mut v = Vec::with_capacity(n.min(self.remaining() / 4));
        for _ in 0..n {
            v.push(self.string()?);
        }
        Ok(v)
    }
    fn value(&mut self) -> Result<NanBox, DecodeError> {
        match self.u8()? {
            0 => Ok(NanBox::undefined()),
            1 => Ok(NanBox::null()),
            2 => Ok(NanBox::boolean(self.boolean()?)),
            3 => Ok(NanBox::number(f64::from_bits(self.u64()?))),
            5 => Ok(NanBox::hole()),
            6 => Ok(NanBox::empty_completion()),
            7 => Ok(NanBox::tdz()),
            // (4, a heap handle, names an object of the run that wrote it, not
            // of this one: no compiler makes such a constant, and the
            // collector relies on there being none — `nbvm::vm_safepoint`.)
            t => Err(DecodeError::BadTag(t)),
        }
    }
}

/// Why a (well-decoded) artifact failed verification — a reference outside its
/// declared bounds, which an untrusted artifact must not be allowed to run with.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum VerifyError {
    /// A register index `>= n_regs`.
    Register(Reg),
    /// A function index `>= the function-table length`.
    Function(u32),
    /// A jump/handler target outside `0..=ops.len()`.
    Target(usize),
    /// A `NewArray` length above the allocation cap (a hostile snapshot).
    ArrayLen(usize),
    /// A `LoadConst` carrying a raw heap handle — a portable artifact's constant
    /// pool only holds primitives (undefined/null/bool/number); a handle constant
    /// is a forged/corrupt reference that could alias a live heap slot, so it is
    /// rejected rather than run.
    ConstHandle,
    /// An artifact with no function (function 0 is the program's body).
    Empty,
    /// A proto header inconsistent with itself: more parameters and captures
    /// than registers, a rest register outside the frame, or a register file
    /// beyond [`MAX_FRAME_REGS`].
    Header {
        /// the function index
        func: u32,
        /// what is wrong
        what: &'static str,
    },
    /// A suspension op (`yield`, `await`, a generator's start) in a function
    /// whose kind cannot suspend that way.
    Suspension {
        /// the function index
        func: u32,
        /// the offending op's index
        pc: usize,
    },
    /// An op only the JIT creates, in its own working copies of a body
    /// (`InlineGuard` / `InlineLeave`): the compiler never emits one, so a
    /// loaded artifact carrying one is forged.
    InternalOp {
        /// the function index
        func: u32,
        /// the offending op's index
        pc: usize,
    },
    /// A `MapArguments` parameter index beyond any frame's parameters (the
    /// compiler only maps parameters, which live in the `u16` register
    /// space).
    ArgumentIndex(u32),
}

/// The largest register file a frame may declare: every register operand is
/// a `u16`, so no op can name a register beyond this — a larger `n_regs` is
/// only a stack-size bomb.
pub const MAX_FRAME_REGS: usize = 1 << 16;

/// Maximum eager `NewArray` length accepted by the verifier — mirrors the
/// `NewArrayCtor` / `Array(n)` cap so a crafted snapshot can't request an
/// `usize::MAX`-element allocation that aborts at run time.
pub const MAX_ARRAY_LEN: usize = crate::limits::DEFAULT_MAX_ARRAY_LEN;

/// Verifies a decoded program is **safe to run**: every register reference is in
/// `0..n_regs`, every function index addresses a real function, and every jump /
/// handler target is a valid instruction index. This is the untrusted-load
/// check (`ROADMAP.md` Phase D′) — a corrupt or malicious artifact is rejected
/// here instead of causing an out-of-bounds access during execution.
///
/// # Errors
/// Returns the first [`VerifyError`] found.
pub fn verify(protos: &[FnProto]) -> Result<(), VerifyError> {
    let num_funcs = protos.len();
    if num_funcs == 0 {
        return Err(VerifyError::Empty);
    }
    for (i, p) in protos.iter().enumerate() {
        verify_header(i as u32, p)?;
        verify_body(
            i as u32,
            p.is_generator,
            p.is_async,
            p.n_regs,
            num_funcs,
            &p.ops,
        )?;
    }
    Ok(())
}

/// The per-op half of [`verify`] for one function's body.
fn verify_body(
    func: u32,
    is_generator: bool,
    is_async: bool,
    n_regs: usize,
    num_funcs: usize,
    ops: &[Op],
) -> Result<(), VerifyError> {
    for (pc, op) in ops.iter().enumerate() {
        verify_op(op, n_regs, num_funcs, ops.len())?;
        let ok = match op {
            Op::GeneratorStart { .. }
            | Op::Yield { .. }
            | Op::YieldResume { .. }
            | Op::YieldDelegate { .. } => is_generator,
            Op::Await { .. } => is_async,
            Op::InlineGuard { .. } | Op::InlineLeave => {
                return Err(VerifyError::InternalOp { func, pc });
            }
            _ => true,
        };
        if !ok {
            return Err(VerifyError::Suspension { func, pc });
        }
    }
    Ok(())
}

/// The frame-shape checks of one proto (see [`VerifyError::Header`]).
fn verify_header(func: u32, p: &FnProto) -> Result<(), VerifyError> {
    let bad = |what| Err(VerifyError::Header { func, what });
    if p.n_regs > MAX_FRAME_REGS {
        return bad("register file beyond the u16 operand space");
    }
    if p.n_params
        .checked_add(p.n_captures)
        .is_none_or(|n| n > p.n_regs)
    {
        return bad("parameters and captures exceed the registers");
    }
    if let Some(r) = p.rest_from
        && (r >= p.n_regs || r > p.n_params)
    {
        return bad("rest parameter register outside the frame");
    }
    if (p.is_generator || p.is_async) && p.n_regs == 0 {
        return bad("a suspendable function without a register for its resumption");
    }
    Ok(())
}

/// Decodes *and* verifies an artifact in one step — the safe entry point for
/// loading untrusted bytecode.
///
/// # Errors
/// `Err(Ok(VerifyError))` if it decodes but fails verification; `Err(Err(..))`
/// if decoding itself fails.
#[allow(clippy::result_large_err)]
pub fn deserialize_verified(
    bytes: &[u8],
) -> Result<Vec<FnProto>, Result<VerifyError, DecodeError>> {
    let protos = deserialize(bytes).map_err(Err)?;
    verify(&protos).map_err(Ok)?;
    Ok(protos)
}

fn verify_op(op: &Op, n_regs: usize, num_funcs: usize, n_ops: usize) -> Result<(), VerifyError> {
    verify_op_with(op, &|r| (r as usize) < n_regs, num_funcs, n_ops)
}

/// Whether `op` names register `r` in any operand (read or write). Shares the
/// verifier's per-op register enumeration, so it cannot miss an operand the
/// verifier checks. Used by the JIT to prove a register dead.
#[must_use]
pub fn op_mentions_reg(op: &Op, r: Reg) -> bool {
    verify_op_with(op, &|x| x != r, usize::MAX, usize::MAX).is_err()
}

/// Calls `f` with every register `op` names (read or written), in the
/// verifier's operand order (a register named twice is reported twice). Used by
/// the JIT's register type inference and loop register promotion.
pub fn op_for_each_reg(op: &Op, f: &dyn Fn(Reg)) {
    let _ = verify_op_with(
        op,
        &|r| {
            f(r);
            true
        },
        usize::MAX,
        usize::MAX,
    );
}

fn verify_op_with(
    op: &Op,
    reg_ok: &dyn Fn(Reg) -> bool,
    num_funcs: usize,
    n_ops: usize,
) -> Result<(), VerifyError> {
    let reg = |r: Reg| {
        if reg_ok(r) {
            Ok(())
        } else {
            Err(VerifyError::Register(r))
        }
    };
    let func = |f: u32| {
        if (f as usize) < num_funcs {
            Ok(())
        } else {
            Err(VerifyError::Function(f))
        }
    };
    let target = |t: usize| {
        if t <= n_ops {
            Ok(())
        } else {
            Err(VerifyError::Target(t))
        }
    };
    let regs = |rs: &[Reg]| -> Result<(), VerifyError> { rs.iter().try_for_each(|r| reg(*r)) };
    match op {
        Op::Add { dst, a, b }
        | Op::Sub { dst, a, b }
        | Op::Mul { dst, a, b }
        | Op::Div { dst, a, b }
        | Op::Mod { dst, a, b }
        | Op::Lt { dst, a, b }
        | Op::AddValue { dst, a, b }
        | Op::StrictEq { dst, a, b }
        | Op::ValueBin { dst, a, b, .. } => {
            reg(*dst)?;
            reg(*a)?;
            reg(*b)
        }
        Op::HasProp { dst, key, obj } | Op::DeleteProp { dst, obj, key } => {
            reg(*dst)?;
            reg(*key)?;
            reg(*obj)
        }
        Op::GetElem {
            dst,
            arr: a,
            index: b,
        }
        | Op::ArraySliceFrom {
            dst,
            src: a,
            from: b,
        }
        | Op::GetKey {
            dst,
            obj: a,
            key: b,
        } => {
            reg(*dst)?;
            reg(*a)?;
            reg(*b)
        }
        Op::SetElem {
            arr: a,
            index: b,
            src: c,
        }
        | Op::SetKey {
            obj: a,
            key: b,
            src: c,
        } => {
            reg(*a)?;
            reg(*b)?;
            reg(*c)
        }
        Op::DefineAccessor {
            obj,
            getter,
            setter,
            ..
        } => {
            reg(*obj)?;
            reg(*getter)?;
            reg(*setter)
        }
        Op::NewArray { dst, len } => {
            reg(*dst)?;
            if *len > MAX_ARRAY_LEN {
                return Err(VerifyError::ArrayLen(*len));
            }
            Ok(())
        }
        Op::LoadConst { dst, value } => {
            reg(*dst)?;
            // A portable constant pool never holds a heap handle; a handle here is
            // a forged/corrupt reference (it could collide with a live slot).
            if value.as_handle().is_some() {
                return Err(VerifyError::ConstHandle);
            }
            Ok(())
        }
        Op::NewString { dst, .. }
        | Op::NewStringWtf8 { dst, .. }
        | Op::NewRegExp { dst, .. }
        | Op::NewObject { dst } => reg(*dst),
        Op::IsBuiltin { dst, obj, .. }
        | Op::InstanceOf { dst, obj, .. }
        | Op::ObjectSpread { dst, src: obj }
        | Op::EnumKeys { dst, obj }
        | Op::ArrayLen { dst, arr: obj }
        | Op::CollectionSize { dst, recv: obj }
        | Op::ObjectRest { dst, src: obj, .. }
        | Op::TypeOf { dst, a: obj }
        | Op::BitNot { dst, a: obj }
        | Op::Neg { dst, a: obj }
        | Op::Not { dst, a: obj }
        | Op::Move { dst, src: obj }
        | Op::NewArrayCtor { dst, arg: obj }
        | Op::CellGet { dst, cell: obj }
        | Op::CellSet {
            cell: dst,
            src: obj,
        }
        | Op::GetProp { dst, obj, .. }
        | Op::GetMethod { dst, obj, .. } => {
            reg(*dst)?;
            reg(*obj)
        }
        Op::IterValues { dst: a, src: b }
        | Op::ArrayPush { arr: a, src: b }
        | Op::ArrayExtend { arr: a, src: b } => {
            reg(*a)?;
            reg(*b)
        }
        Op::SetProp { obj, src, .. }
        | Op::SetHidden { obj, src, .. }
        | Op::InitProp { obj, src, .. } => {
            reg(*obj)?;
            reg(*src)
        }
        Op::SetProto { obj, proto } => {
            reg(*obj)?;
            reg(*proto)
        }
        Op::SetClassTag { obj, .. } => reg(*obj),
        Op::NewCollection { dst, seed, .. } => {
            reg(*dst)?;
            seed.map_or(Ok(()), reg)
        }
        Op::JumpIfFalse { cond, target: t } => {
            reg(*cond)?;
            target(*t)
        }
        Op::Jump { target: t } => target(*t),
        Op::PushHandler { target: t, reg: r } => {
            target(*t)?;
            reg(*r)
        }
        Op::Call { dst, func: f, args } => {
            reg(*dst)?;
            func(*f)?;
            regs(args)
        }
        Op::LoadFunc { dst, func: f } => {
            reg(*dst)?;
            func(*f)
        }
        Op::MakeClosure {
            dst,
            func: f,
            captures,
        } => {
            reg(*dst)?;
            func(*f)?;
            regs(captures)
        }
        Op::NewArrayFrom { dst, elems } => {
            reg(*dst)?;
            regs(elems)
        }
        Op::NewObjectLit { dst, lit } => {
            reg(*dst)?;
            regs(&lit.srcs)
        }
        Op::CallValue {
            dst, callee, args, ..
        } => {
            reg(*dst)?;
            reg(*callee)?;
            regs(args)
        }
        Op::CallValueThis {
            dst,
            callee,
            recv,
            args,
        } => {
            reg(*dst)?;
            reg(*callee)?;
            reg(*recv)?;
            regs(args)
        }
        Op::CallMethod {
            dst, recv, args, ..
        } => {
            reg(*dst)?;
            reg(*recv)?;
            regs(args)
        }
        Op::CallWithMethod {
            dst,
            callee,
            recv,
            args,
            ..
        } => {
            reg(*dst)?;
            reg(*callee)?;
            reg(*recv)?;
            regs(args)
        }
        Op::PlainPrims { dst, regs: rs } => {
            reg(*dst)?;
            regs(rs)
        }
        Op::CallCtor {
            ctor, recv, args, ..
        } => {
            func(*ctor)?;
            reg(*recv)?;
            regs(args)
        }
        Op::CallNative { dst, args, .. } => {
            reg(*dst)?;
            regs(args)
        }
        Op::Throw { src } | Op::Return { src } => reg(*src),
        Op::TailCall { func: f, args } => {
            func(*f)?;
            regs(args)
        }
        Op::TailCallValue { callee, args } => {
            reg(*callee)?;
            regs(args)
        }
        Op::TailCallThis { callee, this, args } | Op::TailCallGuard { callee, this, args } => {
            reg(*callee)?;
            reg(*this)?;
            regs(args)
        }
        Op::TailSpreadGuard {
            callee,
            this,
            items,
            src,
        } => {
            reg(*callee)?;
            reg(*this)?;
            reg(*src)?;
            regs(items)
        }
        Op::TailMethodGuard { recv, args, .. } => {
            reg(*recv)?;
            regs(args)
        }
        Op::LoadGlobal { dst, .. } | Op::TypeofGlobal { dst, .. } => reg(*dst),
        Op::StoreGlobal { src, resolved, .. } => {
            if let Some(r) = resolved {
                reg(*r)?;
            }
            reg(*src)
        }
        Op::InitGlobal { src, .. } => reg(*src),
        Op::ImportMeta { dst, .. } => reg(*dst),
        Op::DynImport {
            dst, spec, opts, ..
        } => {
            reg(*dst)?;
            reg(*spec)?;
            opts.map_or(Ok(()), reg)
        }
        Op::GlobalExists { dst, .. } | Op::MakeArguments { dst, .. } => reg(*dst),
        Op::InitFnPrototype { f } | Op::BindThis { this: f } => reg(*f),
        Op::ToKey { dst, src } => {
            reg(*dst)?;
            reg(*src)
        }
        Op::HostDelete { dst, obj, key, .. } => {
            reg(*dst)?;
            reg(*obj)?;
            reg(*key)
        }
        Op::DeleteGlobal { dst, .. } | Op::NewBox { dst } => reg(*dst),
        Op::RequireObjectCoercible { src, .. } | Op::CheckTdz { src } => reg(*src),
        Op::SwitchStr { dst, src, .. }
        | Op::SwitchNum { dst, src, .. }
        | Op::StrEqConst { dst, src, .. } => {
            reg(*dst)?;
            reg(*src)
        }
        Op::NewBigInt { dst, .. } | Op::LoadNewTarget { dst } => reg(*dst),
        Op::MakeClass { dst, f, sup } => {
            reg(*dst)?;
            reg(*f)?;
            if let Some(r) = sup {
                reg(*r)?;
            }
            Ok(())
        }
        Op::DefineMethod { obj, key, func, .. } => {
            reg(*obj)?;
            reg(*key)?;
            reg(*func)
        }
        Op::DefineData { obj, key, src, .. } => {
            reg(*obj)?;
            reg(*key)?;
            reg(*src)
        }
        Op::SuperCall {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            reg(*dst)?;
            reg(*ctor)?;
            reg(*new_target)?;
            reg(*args)?;
            reg(*this)
        }
        Op::SuperCallArgs {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            reg(*dst)?;
            reg(*ctor)?;
            reg(*new_target)?;
            regs(args)?;
            reg(*this)
        }
        Op::SuperGet {
            dst,
            home,
            key,
            this,
            ..
        } => {
            reg(*dst)?;
            reg(*home)?;
            reg(*key)?;
            reg(*this)
        }
        Op::SuperSet {
            home,
            key,
            src,
            this,
            ..
        } => {
            reg(*home)?;
            reg(*key)?;
            reg(*src)?;
            reg(*this)
        }
        Op::SuperCtor { dst, f } => {
            reg(*dst)?;
            reg(*f)
        }
        Op::InitFields { ctor, this } => {
            reg(*ctor)?;
            reg(*this)
        }
        Op::DerivedResult { dst, src, this } => {
            reg(*dst)?;
            reg(*src)?;
            reg(*this)
        }
        Op::SetProtoIfObject { obj, src } => {
            reg(*obj)?;
            reg(*src)
        }
        Op::NewPrivateName { dst, .. } => reg(*dst),
        Op::Yield { dst, src, .. } | Op::Await { dst, src, .. } => {
            reg(*dst)?;
            reg(*src)
        }
        Op::GeneratorStart { .. } => Ok(()),
        Op::AsyncIterOpen {
            iter,
            next,
            sync,
            src,
        } => {
            reg(*iter)?;
            reg(*next)?;
            reg(*sync)?;
            reg(*src)
        }
        Op::AsyncIterStep {
            dst,
            iter,
            next,
            sync,
        } => {
            reg(*dst)?;
            reg(*iter)?;
            reg(*next)?;
            reg(*sync)
        }
        Op::AsyncIterClose {
            dst,
            do_await,
            iter,
            sync,
        } => {
            reg(*dst)?;
            reg(*do_await)?;
            reg(*iter)?;
            reg(*sync)
        }
        Op::CheckObject { src } => reg(*src),
        Op::YieldResume { dst, mode, src, .. } => {
            reg(*dst)?;
            reg(*mode)?;
            reg(*src)
        }
        Op::AsyncDelegateCall {
            dst,
            act,
            iter,
            next,
            sync,
            mode,
            val,
        } => {
            for r in [dst, act, iter, next, sync, mode, val] {
                reg(*r)?;
            }
            Ok(())
        }
        Op::ThrowTypeError { .. } | Op::ThrowReferenceError { .. } => Ok(()),
        Op::SuperSnapshot { dst, home } | Op::SuperBase { dst, home } => {
            reg(*dst)?;
            reg(*home)
        }
        Op::SuperSetBase {
            base,
            key,
            src,
            this,
            ..
        } => {
            reg(*base)?;
            reg(*key)?;
            reg(*src)?;
            reg(*this)
        }
        Op::Compare { dst, a, b, .. } => {
            reg(*dst)?;
            reg(*a)?;
            reg(*b)
        }
        Op::AnnexBGlobal { src, .. } => reg(*src),
        Op::AddDisposable { stack, src } | Op::AddAsyncDisposable { stack, src } => {
            reg(*stack)?;
            reg(*src)
        }
        Op::AsyncDisposeStep { state, dst, done } => {
            reg(*state)?;
            reg(*dst)?;
            reg(*done)
        }
        Op::DisposeResources { stack, exc } => {
            reg(*stack)?;
            if let Some(e) = exc {
                reg(*e)?;
            }
            Ok(())
        }
        Op::ObjectRestDyn { dst, src, keys, .. } => {
            reg(*dst)?;
            reg(*src)?;
            for k in keys {
                reg(*k)?;
            }
            Ok(())
        }
        Op::MapArguments { args, cells } => {
            reg(*args)?;
            for (i, r) in cells {
                // A parameter index: parameters are registers, so the index
                // is below the largest frame (the realm sizes its map by it).
                if *i as usize >= MAX_FRAME_REGS {
                    return Err(VerifyError::ArgumentIndex(*i));
                }
                reg(*r)?;
            }
            Ok(())
        }
        Op::DirectEval { dst, args, .. } => {
            reg(*dst)?;
            for a in args {
                reg(*a)?;
            }
            Ok(())
        }
        Op::Env { dst, regs, .. } => {
            reg(*dst)?;
            for a in regs {
                reg(*a)?;
            }
            Ok(())
        }
        Op::YieldDelegate {
            dst,
            iter,
            next,
            mode,
            ..
        } => {
            reg(*dst)?;
            reg(*iter)?;
            reg(*next)?;
            reg(*mode)
        }
        Op::InitGenerator { f } => reg(*f),
        Op::PrivateGet { dst, obj, key, .. } | Op::PrivateIn { dst, obj, key, .. } => {
            reg(*dst)?;
            reg(*obj)?;
            reg(*key)
        }
        Op::PrivateSet { obj, key, src, .. } | Op::PrivateDefine { obj, key, src, .. } => {
            reg(*obj)?;
            reg(*key)?;
            reg(*src)
        }
        Op::PrivateDefineAccessor {
            obj,
            key,
            getter,
            setter,
        } => {
            reg(*obj)?;
            reg(*key)?;
            reg(*getter)?;
            reg(*setter)
        }
        Op::Decorator { dst, args, .. } => {
            reg(*dst)?;
            regs(args)
        }
        Op::CallSpread {
            dst,
            callee,
            this,
            args,
            ..
        } => {
            reg(*dst)?;
            reg(*callee)?;
            reg(*this)?;
            reg(*args)
        }
        Op::CallSpreadPlain {
            dst,
            callee,
            this,
            items,
            src,
            ok,
        } => {
            for x in [dst, callee, this, src, ok] {
                reg(*x)?;
            }
            regs(items)
        }
        Op::FreshArrayIterPlain { dst } => reg(*dst),
        Op::SpreadInto { ok, src, dsts } => {
            reg(*ok)?;
            reg(*src)?;
            regs(dsts)
        }
        Op::ConstructSpread { dst, ctor, args } => {
            reg(*dst)?;
            reg(*ctor)?;
            reg(*args)
        }
        Op::ToNumeric { dst, src } | Op::Step { dst, src, .. } => {
            reg(*dst)?;
            reg(*src)
        }
        Op::ToStr { dst, src } | Op::ToStrLazy { dst, src } => {
            reg(*dst)?;
            reg(*src)
        }
        Op::Concat { dst, parts } => {
            reg(*dst)?;
            regs(parts)
        }
        Op::TemplateObject { dst, .. } => reg(*dst),
        Op::IterOpen { iter, next, src } => {
            reg(*iter)?;
            reg(*next)?;
            reg(*src)
        }
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        }
        | Op::IterRest {
            dst,
            done,
            iter,
            next,
        } => {
            reg(*dst)?;
            reg(*done)?;
            reg(*iter)?;
            reg(*next)
        }
        Op::CallSpreadMid {
            dst,
            callee,
            this,
            items,
            src,
            after,
            ok,
        } => {
            reg(*dst)?;
            reg(*callee)?;
            reg(*this)?;
            regs(items)?;
            reg(*src)?;
            regs(after)?;
            reg(*ok)
        }
        Op::ArrayUnpack {
            ok,
            src,
            dsts,
            rest,
        } => {
            reg(*ok)?;
            reg(*src)?;
            regs(dsts)?;
            rest.map_or(Ok(()), reg)
        }
        Op::IterNextEntry {
            dst,
            fused,
            key,
            val,
            done,
            iter,
            next,
        } => {
            for x in [dst, fused, key, val, done, iter] {
                reg(*x)?;
            }
            reg(*next)
        }
        Op::IterClose { iter, done, .. } => {
            reg(*iter)?;
            reg(*done)
        }
        Op::SetPropStrict { obj, src, .. } => {
            reg(*obj)?;
            reg(*src)
        }
        Op::SetKeyStrict { obj, key, src } => {
            reg(*obj)?;
            reg(*key)?;
            reg(*src)
        }
        Op::CallKey {
            dst,
            recv,
            key,
            args,
        } => {
            reg(*dst)?;
            reg(*recv)?;
            reg(*key)?;
            regs(args)
        }
        Op::Construct { dst, ctor, args } => {
            reg(*dst)?;
            reg(*ctor)?;
            regs(args)
        }
        Op::Relational { dst, a, b, .. } => {
            reg(*dst)?;
            reg(*a)?;
            reg(*b)
        }
        Op::PopHandler | Op::InlineLeave => Ok(()),
        Op::InlineGuard {
            dst,
            call,
            callee,
            args,
            caps,
            n_caps,
            ..
        } => {
            reg(*dst)?;
            target(*call)?;
            reg(*callee)?;
            regs(args)?;
            (0..*n_caps).try_for_each(|i| {
                // Non-wrapping: a run past the last register is out of range.
                Reg::try_from(u32::from(*caps) + u32::from(i))
                    .map_err(|_| VerifyError::Register(*caps))
                    .and_then(reg)
            })
        }
    }
}

/// The 64-bit FNV-1a content hash of an artifact — the key a content-addressed
/// store uses so identical bytecode dedups to a single entry.
#[must_use]
pub fn content_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV offset basis
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
    }
    h
}

/// A **content-addressed store** of compiled bytecode artifacts (`ROADMAP.md`
/// §2.2 / Phase D′): an artifact is keyed by its content hash, so byte-identical
/// bytecode — e.g. the same library loaded by many tenants — is stored once and
/// shared. Read-only artifacts are held behind an `Rc`, cheap to hand out across
/// contexts. Supports the load → run → evict → reload churn of a multi-tenant
/// cache.
#[derive(Default)]
pub struct ContentStore {
    entries: alloc::collections::BTreeMap<u64, Rc<[u8]>>,
}

impl ContentStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts `artifact` (deduplicating on content) and returns its key. A
    /// second insert of identical bytes is a no-op that returns the same key.
    pub fn put(&mut self, artifact: &[u8]) -> u64 {
        let key = content_hash(artifact);
        self.entries
            .entry(key)
            .or_insert_with(|| Rc::from(artifact));
        key
    }

    /// The shared artifact bytes for `key`, if present.
    #[must_use]
    pub fn get(&self, key: u64) -> Option<Rc<[u8]>> {
        self.entries.get(&key).cloned()
    }

    /// Loads, decodes, **and verifies** the artifact at `key` to a runnable
    /// function table. Verification is mandatory: the returned protos are fed
    /// directly to the direct-indexing VM, which trusts that every register /
    /// function / jump reference is in bounds.
    ///
    /// # Errors
    /// Returns [`DecodeError`] if the stored bytes are corrupt or fail
    /// verification ([`DecodeError::Unverified`]); `None` if absent.
    pub fn load(&self, key: u64) -> Option<Result<Vec<FnProto>, DecodeError>> {
        self.entries.get(&key).map(|bytes| {
            let protos = deserialize(bytes)?;
            verify(&protos)?;
            Ok(protos)
        })
    }

    /// Whether an artifact with `key` is present.
    #[must_use]
    pub fn contains(&self, key: u64) -> bool {
        self.entries.contains_key(&key)
    }

    /// Evicts `key`, returning whether it was present.
    pub fn evict(&mut self, key: u64) -> bool {
        self.entries.remove(&key).is_some()
    }

    /// The number of distinct artifacts held (post-dedup).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the store holds no artifacts.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// [`FnProto`] flag bits in a proto record's `kind` byte.
const PROTO_GENERATOR: u8 = 1;
/// A class constructor.
const PROTO_CLASS_CTOR: u8 = 2;
/// A derived class constructor.
const PROTO_DERIVED: u8 = 4;

/// Serializes a compiled program (the function table) to a `KTBC` artifact in
/// this host's byte order.
#[must_use]
pub fn serialize(protos: &[FnProto]) -> Vec<u8> {
    serialize_in(protos, ByteOrder::native())
}

/// [`serialize`] in a chosen byte order (a cross-host artifact; the artifact
/// store converts one written by a host of the other order).
#[must_use]
pub fn serialize_in(protos: &[FnProto], order: ByteOrder) -> Vec<u8> {
    let mut out = Out::new(order);
    w_u32(protos.len() as u32, &mut out);
    let mut prev_origin: Option<&alloc::rc::Rc<crate::nbvm::srcpos::ScriptOrigin>> = None;
    for p in protos {
        w_usize(p.n_regs, &mut out);
        w_usize(p.n_params, &mut out);
        w_usize(p.n_captures, &mut out);
        match p.rest_from {
            Some(r) => {
                w_u8(1, &mut out);
                w_usize(r, &mut out);
            }
            None => w_u8(0, &mut out),
        }
        w_bool(p.is_async, &mut out);
        let mut kind = 0;
        if p.is_generator {
            kind |= PROTO_GENERATOR;
        }
        if p.class_ctor {
            kind |= PROTO_CLASS_CTOR;
        }
        if p.derived {
            kind |= PROTO_DERIVED;
        }
        w_u8(kind, &mut out);
        w_usize(p.length, &mut out);
        w_str(&p.name, &mut out);
        w_u32(p.ops.len() as u32, &mut out);
        // The body's byte length (`FLAG_BODY_INDEX`), patched once written,
        // so a lazy loader can step over a body without decoding it.
        let at = out.buf.len();
        w_u32(0, &mut out);
        for op in &p.ops {
            write_op(op, &mut out);
        }
        let body_len = (out.buf.len() - at - 4) as u32;
        out.buf[at..at + 4].copy_from_slice(&order.u32_bytes(body_len));
        w_bytes(p.positions.bytes(), &mut out);
        // (`ORIGIN_HINTS` set: the message hints follow the origin.)
        let hinted = if p.msg_hints.is_empty() {
            0
        } else {
            ORIGIN_HINTS
        };
        match &p.origin {
            None => w_u8(hinted, &mut out),
            Some(o) if prev_origin.is_some_and(|q| alloc::rc::Rc::ptr_eq(q, o) || **q == **o) => {
                w_u8(1 | hinted, &mut out);
            }
            Some(o) => {
                w_u8(2 | hinted, &mut out);
                w_str(&o.name, &mut out);
                w_u32(o.line_offset, &mut out);
                w_u8(o.kind as u8, &mut out);
            }
        }
        if hinted != 0 {
            let mut b = Vec::new();
            crate::nbvm::msg_hint::encode(&p.msg_hints, &mut b);
            w_bytes(&b, &mut out);
        }
        if p.origin.is_some() {
            prev_origin = p.origin.as_ref();
        }
    }
    crate::artifact::seal(MAGIC, order, VERSION, FLAG_BODY_INDEX, &out.buf)
}

/// Envelope flag: every proto record's op count is followed by its body's
/// byte length (`u32`), so a loader can index the bodies without decoding
/// them ([`deserialize_lazy`]). Written by every serializer of this build;
/// an artifact without it (an older build's) still decodes eagerly.
pub const FLAG_BODY_INDEX: u32 = 1;

/// A proto record's header: everything before its body.
struct ProtoHeader {
    n_regs: usize,
    n_params: usize,
    n_captures: usize,
    rest_from: Option<usize>,
    is_async: bool,
    kind: u8,
    length: usize,
    name: String,
    n_ops: usize,
    /// The body's byte length (`FLAG_BODY_INDEX` artifacts).
    body_len: Option<usize>,
}

impl ProtoHeader {
    fn read(r: &mut Reader, indexed: bool) -> Result<Self, DecodeError> {
        let n_regs = r.usize()?;
        let n_params = r.usize()?;
        let n_captures = r.usize()?;
        let rest_from = match r.u8()? {
            0 => None,
            1 => Some(r.usize()?),
            t => return Err(DecodeError::BadTag(t)),
        };
        let is_async = r.boolean()?;
        let kind = r.u8()?;
        if kind & !(PROTO_GENERATOR | PROTO_CLASS_CTOR | PROTO_DERIVED) != 0 {
            return Err(DecodeError::BadTag(kind));
        }
        let length = r.usize()?;
        let name = r.string()?;
        let n_ops = r.u32()? as usize;
        let body_len = if indexed {
            Some(r.u32()? as usize)
        } else {
            None
        };
        Ok(ProtoHeader {
            n_regs,
            n_params,
            n_captures,
            rest_from,
            is_async,
            kind,
            length,
            name,
            n_ops,
            body_len,
        })
    }

    fn into_proto(self, ops: crate::nbvm::Body) -> FnProto {
        FnProto {
            ops,
            n_regs: self.n_regs,
            n_params: self.n_params,
            n_captures: self.n_captures,
            rest_from: self.rest_from,
            is_async: self.is_async,
            length: self.length,
            name: self.name,
            legacy: false,
            class_ctor: self.kind & PROTO_CLASS_CTOR != 0,
            derived: self.kind & PROTO_DERIVED != 0,
            is_generator: self.kind & PROTO_GENERATOR != 0,
            source_span: None,
            source: None,
            positions: Default::default(),
            msg_hints: Default::default(),
            origin: None,
            tier: Default::default(),
        }
    }
}

/// The bit of a debug section's origin tag saying that the function's
/// message hints ([`crate::nbvm::msg_hint`], a length-prefixed record)
/// follow the origin. Additive within VERSION 6: an older build rejects the
/// tag (`BadTag` → recompile).
const ORIGIN_HINTS: u8 = 0x80;

/// What a proto record's debug section holds.
type DebugSection = (
    crate::nbvm::srcpos::Positions,
    Option<Rc<crate::nbvm::srcpos::ScriptOrigin>>,
    crate::nbvm::msg_hint::Hints,
);

/// Reads a proto record's debug section (after its body, VERSION 6): its
/// source positions, script origin (`1` repeats `prev`'s, which a new
/// origin replaces) and message hints ([`ORIGIN_HINTS`]).
fn read_debug(
    r: &mut Reader,
    prev: &mut Option<Rc<crate::nbvm::srcpos::ScriptOrigin>>,
) -> Result<DebugSection, DecodeError> {
    let positions = crate::nbvm::srcpos::Positions::from_bytes(&r.byte_string()?)
        .ok_or(DecodeError::Corrupt)?;
    let tag = r.u8()?;
    let origin = match tag & !ORIGIN_HINTS {
        0 => None,
        1 => prev.clone(),
        2 => {
            let name = r.string()?;
            let line_offset = r.u32()?;
            let k = r.u8()?;
            let kind = crate::nbvm::srcpos::OriginKind::from_u8(k).ok_or(DecodeError::BadTag(k))?;
            Some(Rc::new(crate::nbvm::srcpos::ScriptOrigin {
                name,
                line_offset,
                kind,
                eval_origin: None,
            }))
        }
        t => return Err(DecodeError::BadTag(t)),
    };
    if origin.is_some() {
        prev.clone_from(&origin);
    }
    let hints = if tag & ORIGIN_HINTS != 0 {
        crate::nbvm::msg_hint::decode(&r.byte_string()?).ok_or(DecodeError::Corrupt)?
    } else {
        crate::nbvm::msg_hint::Hints::default()
    };
    Ok((positions, origin, hints))
}

/// Decodes `n_ops` ops from `r`, clamping the reservation to the input.
fn read_ops(r: &mut Reader, n_ops: usize) -> Result<Vec<Op>, DecodeError> {
    // The smallest op record is a single tag byte, so `remaining()` bounds
    // the count of ops the buffer could actually contain.
    let mut ops = Vec::with_capacity(n_ops.min(r.remaining()));
    for _ in 0..n_ops {
        ops.push(read_op(r)?);
    }
    Ok(ops)
}

/// Loads a `KTBC` artifact **lazily**: the envelope (version, length,
/// checksum) and every proto header are checked and verified now; each body
/// stays a byte range of `bytes` until it is first read — normally its
/// function's first call — when it is decoded *and verified*
/// ([`verify`]'s per-op checks), so lazily loaded code is as checked as
/// [`deserialize_verified`]'s. A body that fails then runs as a `TypeError`
/// throw (its bytes passed the checksum, so only a writer bug or a forged
/// artifact gets there). Every loader of the same `bytes` shares them.
///
/// An artifact without [`FLAG_BODY_INDEX`] (an older build's) loads eagerly
/// and fully verified.
///
/// # Errors
/// [`DecodeError`] for a bad envelope, a malformed header or a header failing
/// verification ([`DecodeError::Unverified`]).
pub fn deserialize_lazy(bytes: crate::artifact::SharedBytes) -> Result<Vec<FnProto>, DecodeError> {
    deserialize_lazy_at(bytes, 0)
}

/// [`deserialize_lazy`] of the `KTBC` artifact that fills `bytes` from
/// offset `at` on (one embedded at the end of a container such as the hosted
/// script artifact, [`crate::artifact::script`]): the bodies read the shared
/// buffer in place, with no copy of the embedded artifact.
///
/// # Errors
/// As [`deserialize_lazy`]; [`DecodeError::Truncated`] when `at` is past the
/// end.
pub fn deserialize_lazy_at(
    bytes: crate::artifact::SharedBytes,
    at: usize,
) -> Result<Vec<FnProto>, DecodeError> {
    crate::legacy_reach::note();
    let art = bytes.get(at..).ok_or(DecodeError::Truncated)?;
    let (h, payload) = crate::artifact::open(art, MAGIC, VERSION, FLAG_BODY_INDEX)?;
    if h.flags & FLAG_BODY_INDEX == 0 {
        let protos = deserialize(art)?;
        verify(&protos)?;
        return Ok(protos);
    }
    let base = at + crate::artifact::HEADER_LEN;
    let mut r = Reader {
        bytes: payload,
        pos: 0,
        order: h.order,
    };
    let n = r.u32()? as usize;
    if n == 0 {
        return Err(VerifyError::Empty.into());
    }
    let mut protos = Vec::with_capacity(n.min(r.remaining() / MIN_PROTO_BYTES));
    let mut prev_origin = None;
    for func in 0..n {
        let hd = ProtoHeader::read(&mut r, true)?;
        let body_len = hd.body_len.unwrap_or(0);
        let start = r.pos;
        r.take(body_len)?;
        let (positions, origin, msg_hints) = read_debug(&mut r, &mut prev_origin)?;
        let lazy = crate::nbvm::body::LazyBody {
            bytes: bytes.clone(),
            start: base + start,
            end: base + start + body_len,
            n_ops: hd.n_ops,
            order: h.order,
            n_regs: hd.n_regs,
            n_inputs: hd.n_params.saturating_add(hd.n_captures).saturating_add(1),
            num_funcs: n,
            func: func as u32,
            is_generator: hd.kind & PROTO_GENERATOR != 0,
            is_async: hd.is_async,
        };
        let mut p = hd.into_proto(crate::nbvm::Body::lazy(lazy));
        p.positions = positions;
        p.origin = origin;
        p.msg_hints = msg_hints;
        verify_header(func as u32, &p)?;
        protos.push(p);
    }
    if r.remaining() != 0 {
        return Err(DecodeError::TrailingBytes);
    }
    Ok(protos)
}

#[cfg(feature = "std")]
std::thread_local! {
    static LAZY_FAULTS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// How many lazily loaded function bodies this thread has faulted in
/// (decoded on first use, see [`deserialize_lazy`]) — a diagnostic for
/// checking that a load decodes only what runs.
#[cfg(feature = "std")]
#[must_use]
pub fn lazy_body_faults() -> u64 {
    LAZY_FAULTS.with(core::cell::Cell::get)
}

/// Decodes and verifies a lazy body (see [`deserialize_lazy`]); a body that
/// fails becomes one that throws.
pub(crate) fn fault_in_body(src: &crate::nbvm::body::LazyBody) -> Vec<Op> {
    #[cfg(feature = "std")]
    LAZY_FAULTS.with(|c| c.set(c.get() + 1));
    let decoded = (|| -> Result<Vec<Op>, ()> {
        let bytes = src.bytes.get(src.start..src.end).ok_or(())?;
        let mut r = Reader {
            bytes,
            pos: 0,
            order: src.order,
        };
        let ops = read_ops(&mut r, src.n_ops).map_err(|_| ())?;
        if r.remaining() != 0 || ops.len() != src.n_ops {
            return Err(());
        }
        verify_body(
            src.func,
            src.is_generator,
            src.is_async,
            src.n_regs,
            src.num_funcs,
            &ops,
        )
        .map_err(|_| ())?;
        let mut ops = ops;
        crate::nbvm::suspend_live::annotate(
            &mut ops,
            src.n_regs,
            src.n_inputs,
            src.is_async,
            src.is_generator,
        );
        Ok(ops)
    })();
    decoded.unwrap_or_else(|()| {
        alloc::vec![Op::ThrowTypeError {
            msg: alloc::format!("corrupt bytecode body (function {})", src.func),
        }]
    })
}

impl From<crate::artifact::EnvelopeError> for DecodeError {
    fn from(e: crate::artifact::EnvelopeError) -> Self {
        use crate::artifact::EnvelopeError as E;
        match e {
            E::Truncated => DecodeError::Truncated,
            E::BadMagic | E::BadOrder(_) => DecodeError::BadMagic,
            E::BadVersion(v) => DecodeError::BadVersion(v),
            E::BadFlags(_) | E::BadChecksum | E::BadLength { .. } => DecodeError::Corrupt,
        }
    }
}

/// The byte order a `KTBC` artifact was written in, after checking its
/// envelope (magic, version, length, checksum) but not decoding it.
///
/// # Errors
/// [`DecodeError`] for an envelope this build does not accept.
pub fn artifact_order(bytes: &[u8]) -> Result<ByteOrder, DecodeError> {
    Ok(
        crate::artifact::open(bytes, MAGIC, VERSION, FLAG_BODY_INDEX)?
            .0
            .order,
    )
}

/// The smallest proto record: a fixed header (n_regs..n_ops, each a u32/u8)
/// of at least this many bytes — bounds reservations on untrusted counts.
const MIN_PROTO_BYTES: usize = 32;

/// Reloads a compiled program from a `KTBC` artifact (either byte order),
/// checking the envelope — version, exact payload length, checksum — and that
/// every record decodes with nothing left over. It does **not** run the
/// structural [`verify`]: this is the *trusted* fast path, for an artifact
/// this process (or its private cache) wrote, where the checksum stands in
/// for corruption. Bytes of unknown origin go through
/// [`deserialize_verified`].
///
/// # Errors
/// Returns [`DecodeError`] for a bad magic/version, corruption, truncation, a
/// corrupt tag, or trailing bytes.
pub fn deserialize(bytes: &[u8]) -> Result<Vec<FnProto>, DecodeError> {
    // (Code no lexer saw may read a legacy `f.caller`: `crate::legacy_reach`.)
    crate::legacy_reach::note();
    let (h, payload) = crate::artifact::open(bytes, MAGIC, VERSION, FLAG_BODY_INDEX)?;
    let indexed = h.flags & FLAG_BODY_INDEX != 0;
    let mut r = Reader {
        bytes: payload,
        pos: 0,
        order: h.order,
    };
    let n = r.u32()? as usize;
    // Do not pre-reserve on the untrusted count: a header claiming
    // `n = 0xFFFF_FFFF` would otherwise request a multi-hundred-GB reservation
    // that aborts the allocator before any proto bytes are read. Clamp to what
    // the remaining input could possibly hold.
    let mut protos = Vec::with_capacity(n.min(r.remaining() / MIN_PROTO_BYTES));
    let mut prev_origin: Option<alloc::rc::Rc<crate::nbvm::srcpos::ScriptOrigin>> = None;
    for _ in 0..n {
        let hd = ProtoHeader::read(&mut r, indexed)?;
        let start = r.pos;
        let mut ops = read_ops(&mut r, hd.n_ops)?;
        if hd.body_len.is_some_and(|len| r.pos - start != len) {
            return Err(DecodeError::Corrupt);
        }
        // (What a suspension clears is not in the artifact: it is the
        // body's, worked out again.)
        crate::nbvm::suspend_live::annotate(
            &mut ops,
            hd.n_regs,
            hd.n_params.saturating_add(hd.n_captures).saturating_add(1),
            hd.is_async,
            hd.kind & PROTO_GENERATOR != 0,
        );
        let (positions, origin, msg_hints) = read_debug(&mut r, &mut prev_origin)?;
        let mut p = hd.into_proto(ops.into());
        p.positions = positions;
        p.origin = origin;
        p.msg_hints = msg_hints;
        protos.push(p);
    }
    if r.remaining() != 0 {
        return Err(DecodeError::TrailingBytes);
    }
    Ok(protos)
}

/// Rewrites a `KTBC` artifact in this host's byte order — the one-time
/// conversion for an artifact a host of the other order wrote. The artifact is
/// verified on the way (its origin is another host).
///
/// # Errors
/// [`DecodeError`] when `bytes` is not a valid, verifiable artifact.
pub fn to_native(bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let protos = deserialize(bytes)?;
    verify(&protos)?;
    Ok(serialize(&protos))
}

/// Writes one op: a tag byte followed by its fields.
fn write_op(op: &Op, out: &mut Out) {
    // An error-message name rides in front of its op (`EXT_NAMED`).
    if let Op::CallValue { name: Some(n), .. }
    | Op::CallSpread { name: Some(n), .. }
    | Op::RequireObjectCoercible { key: Some(n), .. } = op
    {
        w_ext(EXT_NAMED, out);
        w_str(n, out);
    }
    // A 3-register op: `tag dst a b`.
    let bin = |tag: u8, dst: Reg, a: Reg, b: Reg, out: &mut Out| {
        w_u8(tag, out);
        w_reg(dst, out);
        w_reg(a, out);
        w_reg(b, out);
    };
    let un = |tag: u8, dst: Reg, a: Reg, out: &mut Out| {
        w_u8(tag, out);
        w_reg(dst, out);
        w_reg(a, out);
    };
    match op {
        Op::LoadConst { dst, value } => {
            w_u8(0, out);
            w_reg(*dst, out);
            w_value(*value, out);
        }
        Op::Add { dst, a, b } => bin(1, *dst, *a, *b, out),
        Op::Sub { dst, a, b } => bin(2, *dst, *a, *b, out),
        Op::Mul { dst, a, b } => bin(3, *dst, *a, *b, out),
        Op::Div { dst, a, b } => bin(4, *dst, *a, *b, out),
        Op::Mod { dst, a, b } => bin(5, *dst, *a, *b, out),
        Op::ValueBin { dst, op, a, b } => {
            w_u8(6, out);
            w_reg(*dst, out);
            w_u8(*op, out);
            w_reg(*a, out);
            w_reg(*b, out);
        }
        Op::HasProp { dst, key, obj } => bin(7, *dst, *key, *obj, out),
        Op::IsBuiltin { dst, obj, kind } => {
            w_u8(8, out);
            w_reg(*dst, out);
            w_reg(*obj, out);
            w_u8(*kind, out);
        }
        Op::DeleteProp { dst, obj, key } => bin(9, *dst, *obj, *key, out),
        Op::SetClassTag { obj, class_id } => {
            w_u8(10, out);
            w_reg(*obj, out);
            w_u32(*class_id, out);
        }
        Op::DefineAccessor {
            obj,
            key,
            getter,
            setter,
        } => {
            w_u8(11, out);
            w_reg(*obj, out);
            w_str(key, out);
            w_reg(*getter, out);
            w_reg(*setter, out);
        }
        Op::InstanceOf { dst, obj, ids } => {
            w_u8(12, out);
            w_reg(*dst, out);
            w_reg(*obj, out);
            w_u32s(ids, out);
        }
        Op::TypeOf { dst, a } => un(13, *dst, *a, out),
        Op::BitNot { dst, a } => un(14, *dst, *a, out),
        Op::Neg { dst, a } => un(15, *dst, *a, out),
        Op::Not { dst, a } => un(16, *dst, *a, out),
        Op::Lt { dst, a, b } => bin(17, *dst, *a, *b, out),
        Op::Move { dst, src } => un(18, *dst, *src, out),
        Op::JumpIfFalse { cond, target } => {
            w_u8(19, out);
            w_reg(*cond, out);
            w_usize(*target, out);
        }
        Op::Jump { target } => {
            w_u8(20, out);
            w_usize(*target, out);
        }
        Op::AddValue { dst, a, b } => bin(21, *dst, *a, *b, out),
        Op::StrictEq { dst, a, b } => bin(22, *dst, *a, *b, out),
        Op::NewString { dst, value } => {
            w_u8(23, out);
            w_reg(*dst, out);
            w_str(value, out);
        }
        Op::NewArray { dst, len } => {
            w_u8(24, out);
            w_reg(*dst, out);
            w_usize(*len, out);
        }
        Op::NewArrayCtor { dst, arg } => {
            w_u8(54, out);
            w_reg(*dst, out);
            w_reg(*arg, out);
        }
        Op::GetElem { dst, arr, index } => bin(25, *dst, *arr, *index, out),
        Op::SetElem { arr, index, src } => bin(26, *arr, *index, *src, out),
        Op::GetKey { dst, obj, key } => bin(27, *dst, *obj, *key, out),
        Op::SetKey { obj, key, src } => bin(28, *obj, *key, *src, out),
        Op::ObjectSpread { dst, src } => un(29, *dst, *src, out),
        Op::EnumKeys { dst, obj } => un(30, *dst, *obj, out),
        Op::ArrayLen { dst, arr } => un(31, *dst, *arr, out),
        Op::CollectionSize { dst, recv } => un(32, *dst, *recv, out),
        Op::ArrayPush { arr, src } => un(33, *arr, *src, out),
        Op::ArrayExtend { arr, src } => un(34, *arr, *src, out),
        Op::IterValues { dst, src } => un(55, *dst, *src, out),
        Op::ArraySliceFrom { dst, src, from } => bin(35, *dst, *src, *from, out),
        Op::ObjectRest { dst, src, exclude } => {
            w_u8(36, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_strs(exclude, out);
        }
        Op::NewCollection { dst, is_set, seed } => {
            w_u8(37, out);
            w_reg(*dst, out);
            w_bool(*is_set, out);
            match seed {
                Some(s) => {
                    w_u8(1, out);
                    w_reg(*s, out);
                }
                None => w_u8(0, out),
            }
        }
        Op::NewStringWtf8 { dst, bytes } => {
            w_u8(150, out);
            w_reg(*dst, out);
            w_bytes(bytes, out);
        }
        // (`lend` is a compiler hint about the op after it, never
        // serialized: a decoded op is an ordinary literal.)
        Op::NewRegExp {
            dst, source, flags, ..
        } => {
            w_u8(38, out);
            w_reg(*dst, out);
            w_bytes(source, out);
            w_str(flags, out);
        }
        Op::NewObject { dst } => {
            w_u8(39, out);
            w_reg(*dst, out);
        }
        Op::SetProp { obj, key, src } => {
            w_u8(40, out);
            w_reg(*obj, out);
            w_str(key, out);
            w_reg(*src, out);
        }
        Op::NewArrayFrom { dst, elems } => {
            w_u8(181, out);
            w_reg(*dst, out);
            w_regs(elems, out);
        }
        Op::NewBox { dst } => {
            w_u8(182, out);
            w_reg(*dst, out);
        }
        Op::CellGet { dst, cell } => un(183, *dst, *cell, out),
        Op::CellSet { cell, src } => un(184, *cell, *src, out),
        Op::NewObjectLit { dst, lit } => {
            w_u8(162, out);
            w_reg(*dst, out);
            w_strs(&lit.keys, out);
            w_regs(&lit.srcs, out);
        }
        Op::InitProp { obj, key, src } => {
            w_u8(180, out);
            w_reg(*obj, out);
            w_str(key, out);
            w_reg(*src, out);
        }
        Op::SetHidden { obj, key, src } => {
            w_u8(56, out);
            w_reg(*obj, out);
            w_str(key, out);
            w_reg(*src, out);
        }
        Op::SetProto { obj, proto } => {
            w_u8(57, out);
            w_reg(*obj, out);
            w_reg(*proto, out);
        }
        Op::GetProp { dst, obj, key } => {
            w_u8(41, out);
            w_reg(*dst, out);
            w_reg(*obj, out);
            w_str(key, out);
        }
        Op::Call { dst, func, args } => {
            w_u8(42, out);
            w_reg(*dst, out);
            w_u32(*func, out);
            w_regs(args, out);
        }
        Op::LoadFunc { dst, func } => {
            w_u8(43, out);
            w_reg(*dst, out);
            w_u32(*func, out);
        }
        Op::MakeClosure {
            dst,
            func,
            captures,
        } => {
            w_u8(44, out);
            w_reg(*dst, out);
            w_u32(*func, out);
            w_regs(captures, out);
        }
        Op::CallValue {
            dst, callee, args, ..
        } => {
            w_u8(45, out);
            w_reg(*dst, out);
            w_reg(*callee, out);
            w_regs(args, out);
        }
        Op::CallValueThis {
            dst,
            callee,
            recv,
            args,
        } => {
            w_u8(46, out);
            w_reg(*dst, out);
            w_reg(*callee, out);
            w_reg(*recv, out);
            w_regs(args, out);
        }
        Op::CallMethod {
            dst,
            recv,
            key,
            args,
        } => {
            w_u8(47, out);
            w_reg(*dst, out);
            w_reg(*recv, out);
            w_str(key, out);
            w_regs(args, out);
        }
        Op::PlainPrims { dst, regs } => {
            w_u8(175, out);
            w_reg(*dst, out);
            w_regs(regs, out);
        }
        Op::GetMethod { dst, obj, key } => {
            w_u8(173, out);
            w_reg(*dst, out);
            w_reg(*obj, out);
            w_str(key, out);
        }
        Op::CallWithMethod {
            dst,
            callee,
            recv,
            key,
            args,
        } => {
            w_u8(174, out);
            w_reg(*dst, out);
            w_reg(*callee, out);
            w_reg(*recv, out);
            w_str(key, out);
            w_regs(args, out);
        }
        Op::CallCtor { ctor, recv, args } => {
            w_u8(48, out);
            w_u32(*ctor, out);
            w_reg(*recv, out);
            w_regs(args, out);
        }
        Op::CallNative { dst, native, args } => {
            w_u8(49, out);
            w_reg(*dst, out);
            w_u16(*native, out);
            w_regs(args, out);
        }
        Op::PushHandler { target, reg } => {
            w_u8(50, out);
            w_usize(*target, out);
            w_reg(*reg, out);
        }
        Op::PopHandler => w_u8(51, out),
        Op::Throw { src } => {
            w_u8(52, out);
            w_reg(*src, out);
        }
        Op::Return { src } => {
            w_u8(53, out);
            w_reg(*src, out);
        }
        Op::TailCall { func, args } => {
            w_u8(58, out);
            w_u32(*func, out);
            w_regs(args, out);
        }
        Op::TailCallValue { callee, args } => {
            w_u8(59, out);
            w_reg(*callee, out);
            w_regs(args, out);
        }
        Op::TailCallThis { callee, this, args } => {
            w_u8(201, out);
            w_reg(*callee, out);
            w_reg(*this, out);
            w_regs(args, out);
        }
        Op::TailCallGuard { callee, this, args } => {
            w_u8(228, out);
            w_reg(*callee, out);
            w_reg(*this, out);
            w_regs(args, out);
        }
        Op::TailSpreadGuard {
            callee,
            this,
            items,
            src,
        } => {
            w_u8(229, out);
            w_reg(*callee, out);
            w_reg(*this, out);
            w_regs(items, out);
            w_reg(*src, out);
        }
        Op::TailMethodGuard { recv, key, args } => {
            w_u8(230, out);
            w_reg(*recv, out);
            w_str(key, out);
            w_regs(args, out);
        }
        Op::InlineGuard {
            dst,
            call,
            key,
            callee,
            args,
            caps,
            n_caps,
            poly,
        } => {
            w_u8(163, out);
            w_reg(*dst, out);
            w_usize(*call, out);
            w_u32((*key >> 32) as u32, out);
            w_u32(*key as u32, out);
            w_reg(*callee, out);
            w_regs(args, out);
            w_reg(*caps, out);
            w_u16(*n_caps, out);
            w_u16(*poly, out);
        }
        Op::InlineLeave => w_u8(164, out),
        Op::LoadGlobal { dst, name, .. } => {
            w_u8(60, out);
            w_reg(*dst, out);
            w_str(name, out);
        }
        Op::TypeofGlobal { dst, name, .. } => {
            w_u8(61, out);
            w_reg(*dst, out);
            w_str(name, out);
        }
        Op::StoreGlobal {
            name,
            src,
            strict,
            resolved,
            ..
        } => {
            w_u8(62, out);
            w_str(name, out);
            w_reg(*src, out);
            w_bool(*strict, out);
            w_bool(resolved.is_some(), out);
            w_reg(resolved.unwrap_or(0), out);
        }
        Op::GlobalExists { dst, name, .. } => {
            w_u8(66, out);
            w_reg(*dst, out);
            w_str(name, out);
        }
        Op::MakeArguments { dst, mapped } => {
            w_u8(67, out);
            w_reg(*dst, out);
            w_bool(*mapped, out);
        }
        Op::InitFnPrototype { f } => {
            w_u8(68, out);
            w_reg(*f, out);
        }
        Op::BindThis { this } => {
            w_u8(70, out);
            w_reg(*this, out);
        }
        Op::ToKey { dst, src } => {
            w_u8(73, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::HostDelete {
            dst,
            obj,
            key,
            strict,
        } => {
            w_u8(78, out);
            w_reg(*dst, out);
            w_reg(*obj, out);
            w_reg(*key, out);
            w_bool(*strict, out);
        }
        Op::DeleteGlobal { dst, name } => {
            w_u8(79, out);
            w_reg(*dst, out);
            w_str(name, out);
        }
        Op::RequireObjectCoercible { src, .. } => {
            w_u8(80, out);
            w_reg(*src, out);
        }
        Op::StrEqConst {
            dst,
            src,
            lit,
            kind,
        } => {
            w_u8(196, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_bytes(lit, out);
            w_u8(*kind, out);
        }
        Op::SwitchStr {
            dst, src, table, ..
        } => {
            w_u8(195, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_u32(table.len() as u32, out);
            for (k, i) in table {
                w_bytes(k, out);
                w_u32(*i, out);
            }
        }
        Op::SwitchNum {
            dst, src, table, ..
        } => {
            w_u8(197, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_u32(table.len() as u32, out);
            for (k, i) in table {
                let bits = k.to_bits();
                w_u32(bits as u32, out);
                w_u32((bits >> 32) as u32, out);
                w_u32(*i, out);
            }
        }
        Op::CheckTdz { src } => {
            w_u8(83, out);
            w_reg(*src, out);
        }
        Op::NewBigInt { dst, value } => {
            w_u8(84, out);
            w_reg(*dst, out);
            // (The literal's digits, as `parse_bigint` reads them back.)
            let mut digits = alloc::string::String::from("0x");
            digits.push_str(&value.to_str_radix(16));
            w_str(&digits, out);
        }
        Op::ToNumeric { dst, src } => {
            w_u8(85, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::Step { dst, src, dec } => {
            w_u8(86, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_bool(*dec, out);
        }
        Op::CallSpread {
            dst,
            callee,
            this,
            args,
            ..
        } => {
            w_u8(87, out);
            w_reg(*dst, out);
            w_reg(*callee, out);
            w_reg(*this, out);
            w_reg(*args, out);
        }
        Op::LoadNewTarget { dst } => {
            w_u8(89, out);
            w_reg(*dst, out);
        }
        Op::MakeClass { dst, f, sup } => {
            w_u8(90, out);
            w_reg(*dst, out);
            w_reg(*f, out);
            w_bool(sup.is_some(), out);
            w_reg(sup.unwrap_or(0), out);
        }
        Op::DefineMethod {
            obj,
            key,
            func,
            kind,
        } => {
            w_u8(91, out);
            w_reg(*obj, out);
            w_reg(*key, out);
            w_reg(*func, out);
            w_u8(*kind, out);
        }
        Op::DefineData {
            obj,
            key,
            src,
            attrs,
            ..
        } => {
            w_u8(92, out);
            w_reg(*obj, out);
            w_reg(*key, out);
            w_reg(*src, out);
            w_u8(*attrs, out);
        }
        Op::SuperCall {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            w_u8(93, out);
            for r in [dst, ctor, new_target, args, this] {
                w_reg(*r, out);
            }
        }
        Op::SuperCallArgs {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            w_u8(169, out);
            for r in [dst, ctor, new_target, this] {
                w_reg(*r, out);
            }
            w_regs(args, out);
        }
        Op::SuperGet {
            dst,
            home,
            key,
            this,
            ..
        } => {
            w_u8(94, out);
            for r in [dst, home, key, this] {
                w_reg(*r, out);
            }
        }
        Op::SuperSet {
            home,
            key,
            src,
            this,
            strict,
            ..
        } => {
            w_u8(95, out);
            for r in [home, key, src, this] {
                w_reg(*r, out);
            }
            w_bool(*strict, out);
        }
        Op::Yield { dst, src, .. } => {
            w_u8(104, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::GeneratorStart { .. } => w_u8(105, out),
        Op::AsyncIterOpen {
            iter,
            next,
            sync,
            src,
        } => {
            w_u8(109, out);
            for r in [iter, next, sync, src] {
                w_reg(*r, out);
            }
        }
        Op::AsyncIterStep {
            dst,
            iter,
            next,
            sync,
        } => {
            w_u8(110, out);
            for r in [dst, iter, next, sync] {
                w_reg(*r, out);
            }
        }
        Op::AsyncIterClose {
            dst,
            do_await,
            iter,
            sync,
        } => {
            w_u8(111, out);
            for r in [dst, do_await, iter, sync] {
                w_reg(*r, out);
            }
        }
        Op::CheckObject { src } => {
            w_u8(112, out);
            w_reg(*src, out);
        }
        Op::YieldResume { dst, mode, src, .. } => {
            w_u8(113, out);
            for r in [dst, mode, src] {
                w_reg(*r, out);
            }
        }
        Op::AsyncDelegateCall {
            dst,
            act,
            iter,
            next,
            sync,
            mode,
            val,
        } => {
            w_u8(114, out);
            for r in [dst, act, iter, next, sync, mode, val] {
                w_reg(*r, out);
            }
        }
        Op::ThrowTypeError { msg } => {
            w_u8(115, out);
            w_str(msg, out);
        }
        Op::Compare { dst, op, a, b } => {
            w_u8(120, out);
            w_reg(*dst, out);
            w_u8(*op, out);
            w_reg(*a, out);
            w_reg(*b, out);
        }
        Op::ObjectRestDyn {
            dst,
            src,
            exclude,
            keys,
        } => {
            w_u8(119, out);
            w_reg(*dst, out);
            w_reg(*src, out);
            w_u32(exclude.len() as u32, out);
            for e in exclude {
                w_str(e, out);
            }
            w_u32(keys.len() as u32, out);
            for k in keys {
                w_reg(*k, out);
            }
        }
        Op::AddDisposable { stack, src } => {
            w_u8(121, out);
            w_reg(*stack, out);
            w_reg(*src, out);
        }
        Op::AddAsyncDisposable { stack, src } => {
            w_u8(151, out);
            w_reg(*stack, out);
            w_reg(*src, out);
        }
        Op::ThrowReferenceError { msg } => {
            w_u8(170, out);
            w_str(msg, out);
        }
        Op::SuperSnapshot { dst, home } => {
            w_u8(171, out);
            w_reg(*dst, out);
            w_reg(*home, out);
        }
        Op::SuperBase { dst, home } => {
            w_u8(233, out);
            w_reg(*dst, out);
            w_reg(*home, out);
        }
        Op::SuperSetBase {
            base,
            key,
            src,
            this,
            strict,
            ..
        } => {
            w_u8(234, out);
            for r in [base, key, src, this] {
                w_reg(*r, out);
            }
            w_bool(*strict, out);
        }
        Op::AsyncDisposeStep { state, dst, done } => {
            w_u8(152, out);
            w_reg(*state, out);
            w_reg(*dst, out);
            w_reg(*done, out);
        }
        Op::DisposeResources { stack, exc } => {
            w_u8(122, out);
            w_reg(*stack, out);
            w_bool(exc.is_some(), out);
            w_reg(exc.unwrap_or(0), out);
        }
        Op::ImportMeta { dst, module } => {
            w_u8(140, out);
            w_reg(*dst, out);
            w_u32(*module, out);
        }
        Op::DynImport {
            dst,
            spec,
            opts,
            module,
            phase,
        } => {
            w_u8(141, out);
            w_reg(*dst, out);
            w_reg(*spec, out);
            w_bool(opts.is_some(), out);
            w_reg(opts.unwrap_or(0), out);
            w_u32(*module, out);
            w_u8(*phase, out);
        }
        Op::AnnexBGlobal {
            name,
            start,
            end,
            src,
        } => {
            w_u8(118, out);
            w_str(name, out);
            w_u32(*start, out);
            w_u32(*end, out);
            w_reg(*src, out);
        }
        Op::MapArguments { args, cells } => {
            w_u8(117, out);
            w_reg(*args, out);
            w_u32(cells.len() as u32, out);
            for (i, r) in cells {
                w_u32(*i, out);
                w_reg(*r, out);
            }
        }
        Op::Env {
            kind,
            dst,
            regs,
            name,
            flags,
        } => {
            w_u8(200, out);
            w_u8(*kind, out);
            w_reg(*dst, out);
            w_regs(regs, out);
            w_str(name, out);
            w_u8(*flags, out);
        }
        Op::DirectEval { dst, args, strict } => {
            w_u8(116, out);
            w_reg(*dst, out);
            w_u32(args.len() as u32, out);
            for a in args {
                w_reg(*a, out);
            }
            w_bool(*strict, out);
        }
        Op::YieldDelegate {
            dst,
            iter,
            next,
            mode,
            ..
        } => {
            w_u8(108, out);
            for r in [dst, iter, next, mode] {
                w_reg(*r, out);
            }
        }
        Op::Await { dst, src, .. } => {
            w_u8(107, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::InitGenerator { f } => {
            w_u8(106, out);
            w_reg(*f, out);
        }
        Op::NewPrivateName { dst, name, kind } => {
            w_u8(98, out);
            w_reg(*dst, out);
            w_str(name, out);
            w_u8(*kind, out);
        }
        Op::PrivateGet { dst, obj, key, .. } => {
            w_u8(99, out);
            for r in [dst, obj, key] {
                w_reg(*r, out);
            }
        }
        Op::PrivateSet { obj, key, src, .. } => {
            w_u8(100, out);
            for r in [obj, key, src] {
                w_reg(*r, out);
            }
        }
        Op::PrivateIn { dst, obj, key, .. } => {
            w_u8(101, out);
            for r in [dst, obj, key] {
                w_reg(*r, out);
            }
        }
        Op::PrivateDefine { obj, key, src, .. } => {
            w_u8(102, out);
            for r in [obj, key, src] {
                w_reg(*r, out);
            }
        }
        Op::PrivateDefineAccessor {
            obj,
            key,
            getter,
            setter,
        } => {
            w_u8(103, out);
            for r in [obj, key, getter, setter] {
                w_reg(*r, out);
            }
        }
        Op::SetProtoIfObject { obj, src } => {
            w_u8(97, out);
            w_reg(*obj, out);
            w_reg(*src, out);
        }
        Op::SuperCtor { dst, f } => {
            w_u8(211, out);
            w_reg(*dst, out);
            w_reg(*f, out);
        }
        Op::InitFields { ctor, this } => {
            w_u8(210, out);
            w_reg(*ctor, out);
            w_reg(*this, out);
        }
        Op::DerivedResult { dst, src, this } => {
            w_u8(96, out);
            for r in [dst, src, this] {
                w_reg(*r, out);
            }
        }
        Op::FreshArrayIterPlain { dst } => {
            w_u8(226, out);
            w_reg(*dst, out);
        }
        Op::SpreadInto { ok, src, dsts } => {
            w_u8(227, out);
            w_reg(*ok, out);
            w_reg(*src, out);
            w_regs(dsts, out);
        }
        Op::CallSpreadPlain {
            dst,
            callee,
            this,
            items,
            src,
            ok,
        } => {
            w_u8(225, out);
            for x in [dst, callee, this, src, ok] {
                w_reg(*x, out);
            }
            w_regs(items, out);
        }
        Op::ConstructSpread { dst, ctor, args } => {
            w_u8(88, out);
            w_reg(*dst, out);
            w_reg(*ctor, out);
            w_reg(*args, out);
        }
        Op::ToStr { dst, src } => {
            w_u8(81, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::ToStrLazy { dst, src } => {
            w_u8(160, out);
            w_reg(*dst, out);
            w_reg(*src, out);
        }
        Op::Concat { dst, parts } => {
            w_u8(161, out);
            w_reg(*dst, out);
            w_regs(parts, out);
        }
        Op::TemplateObject {
            dst,
            site,
            cooked,
            raw,
        } => {
            w_u8(82, out);
            w_reg(*dst, out);
            w_u32((*site >> 32) as u32, out);
            w_u32(*site as u32, out);
            w_u32(cooked.len() as u32, out);
            for c in cooked {
                w_bool(c.is_some(), out);
                w_bytes(c.as_deref().unwrap_or(&[]), out);
            }
            w_strs(raw, out);
        }
        Op::IterOpen { iter, next, src } => {
            w_u8(74, out);
            w_reg(*iter, out);
            w_reg(*next, out);
            w_reg(*src, out);
        }
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        } => {
            w_u8(75, out);
            w_reg(*dst, out);
            w_reg(*done, out);
            w_reg(*iter, out);
            w_reg(*next, out);
        }
        Op::IterNextEntry {
            dst,
            fused,
            key,
            val,
            done,
            iter,
            next,
        } => {
            w_u8(172, out);
            for x in [dst, fused, key, val, done, iter, next] {
                w_reg(*x, out);
            }
        }
        Op::IterRest {
            dst,
            done,
            iter,
            next,
        } => {
            w_u8(76, out);
            w_reg(*dst, out);
            w_reg(*done, out);
            w_reg(*iter, out);
            w_reg(*next, out);
        }
        Op::Decorator {
            mode,
            flags,
            dst,
            args,
        } => {
            w_ext(EXT_DECORATOR, out);
            w_u8(*mode, out);
            w_u8(*flags, out);
            w_reg(*dst, out);
            w_regs(args, out);
        }
        Op::CallSpreadMid {
            dst,
            callee,
            this,
            items,
            src,
            after,
            ok,
        } => {
            w_ext(EXT_CALL_SPREAD_MID, out);
            w_reg(*dst, out);
            w_reg(*callee, out);
            w_reg(*this, out);
            w_regs(items, out);
            w_reg(*src, out);
            w_regs(after, out);
            w_reg(*ok, out);
        }
        Op::ArrayUnpack {
            ok,
            src,
            dsts,
            rest,
        } => {
            w_u8(231, out);
            w_reg(*ok, out);
            w_reg(*src, out);
            w_regs(dsts, out);
            match rest {
                Some(r) => {
                    w_u8(1, out);
                    w_reg(*r, out);
                }
                None => w_u8(0, out),
            }
        }
        Op::IterClose { iter, done, quiet } => {
            w_u8(77, out);
            w_reg(*iter, out);
            w_reg(*done, out);
            w_bool(*quiet, out);
        }
        Op::SetPropStrict { obj, key, src } => {
            w_u8(71, out);
            w_reg(*obj, out);
            w_str(key, out);
            w_reg(*src, out);
        }
        Op::SetKeyStrict { obj, key, src } => {
            w_u8(72, out);
            w_reg(*obj, out);
            w_reg(*key, out);
            w_reg(*src, out);
        }
        Op::CallKey {
            dst,
            recv,
            key,
            args,
        } => {
            w_u8(69, out);
            w_reg(*dst, out);
            w_reg(*recv, out);
            w_reg(*key, out);
            w_regs(args, out);
        }
        Op::InitGlobal { name, src, konst } => {
            w_u8(63, out);
            w_str(name, out);
            w_reg(*src, out);
            w_bool(*konst, out);
        }
        Op::Construct { dst, ctor, args } => {
            w_u8(64, out);
            w_reg(*dst, out);
            w_reg(*ctor, out);
            w_regs(args, out);
        }
        Op::Relational {
            dst,
            instanceof,
            a,
            b,
        } => {
            w_u8(65, out);
            w_reg(*dst, out);
            w_bool(*instanceof, out);
            w_reg(*a, out);
            w_reg(*b, out);
        }
    }
}

/// Reads one op (the inverse of [`write_op`]).
fn read_op(r: &mut Reader) -> Result<Op, DecodeError> {
    let tag = r.u8()?;
    Ok(match tag {
        0 => Op::LoadConst {
            dst: r.reg()?,
            value: r.value()?,
        },
        1 => Op::Add {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        2 => Op::Sub {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        3 => Op::Mul {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        4 => Op::Div {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        5 => Op::Mod {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        6 => Op::ValueBin {
            dst: r.reg()?,
            op: r.u8()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        7 => Op::HasProp {
            dst: r.reg()?,
            key: r.reg()?,
            obj: r.reg()?,
        },
        8 => Op::IsBuiltin {
            dst: r.reg()?,
            obj: r.reg()?,
            kind: r.u8()?,
        },
        9 => Op::DeleteProp {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.reg()?,
        },
        10 => Op::SetClassTag {
            obj: r.reg()?,
            class_id: r.u32()?,
        },
        11 => Op::DefineAccessor {
            obj: r.reg()?,
            key: r.string()?,
            getter: r.reg()?,
            setter: r.reg()?,
        },
        12 => Op::InstanceOf {
            dst: r.reg()?,
            obj: r.reg()?,
            ids: Rc::from(r.u32s()?.as_slice()),
        },
        13 => Op::TypeOf {
            dst: r.reg()?,
            a: r.reg()?,
        },
        14 => Op::BitNot {
            dst: r.reg()?,
            a: r.reg()?,
        },
        15 => Op::Neg {
            dst: r.reg()?,
            a: r.reg()?,
        },
        16 => Op::Not {
            dst: r.reg()?,
            a: r.reg()?,
        },
        17 => Op::Lt {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        18 => Op::Move {
            dst: r.reg()?,
            src: r.reg()?,
        },
        19 => Op::JumpIfFalse {
            cond: r.reg()?,
            target: r.usize()?,
        },
        20 => Op::Jump { target: r.usize()? },
        21 => Op::AddValue {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        22 => Op::StrictEq {
            dst: r.reg()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        23 => Op::NewString {
            dst: r.reg()?,
            value: r.string()?,
        },
        24 => Op::NewArray {
            dst: r.reg()?,
            len: r.usize()?,
        },
        25 => Op::GetElem {
            dst: r.reg()?,
            arr: r.reg()?,
            index: r.reg()?,
        },
        26 => Op::SetElem {
            arr: r.reg()?,
            index: r.reg()?,
            src: r.reg()?,
        },
        27 => Op::GetKey {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.reg()?,
        },
        28 => Op::SetKey {
            obj: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
        },
        29 => Op::ObjectSpread {
            dst: r.reg()?,
            src: r.reg()?,
        },
        30 => Op::EnumKeys {
            dst: r.reg()?,
            obj: r.reg()?,
        },
        31 => Op::ArrayLen {
            dst: r.reg()?,
            arr: r.reg()?,
        },
        32 => Op::CollectionSize {
            dst: r.reg()?,
            recv: r.reg()?,
        },
        33 => Op::ArrayPush {
            arr: r.reg()?,
            src: r.reg()?,
        },
        34 => Op::ArrayExtend {
            arr: r.reg()?,
            src: r.reg()?,
        },
        35 => Op::ArraySliceFrom {
            dst: r.reg()?,
            src: r.reg()?,
            from: r.reg()?,
        },
        36 => Op::ObjectRest {
            dst: r.reg()?,
            src: r.reg()?,
            exclude: Rc::from(r.strings()?.as_slice()),
        },
        37 => Op::NewCollection {
            dst: r.reg()?,
            is_set: r.boolean()?,
            seed: if r.u8()? == 1 { Some(r.reg()?) } else { None },
        },
        150 => Op::NewStringWtf8 {
            dst: r.reg()?,
            bytes: r.byte_string()?,
        },
        38 => Op::NewRegExp {
            dst: r.reg()?,
            source: r.byte_string()?,
            flags: r.string()?,
            lend: false,
        },
        39 => Op::NewObject { dst: r.reg()? },
        40 => Op::SetProp {
            obj: r.reg()?,
            key: r.string()?,
            src: r.reg()?,
        },
        181 => Op::NewArrayFrom {
            dst: r.reg()?,
            elems: r.regs()?,
        },
        182 => Op::NewBox { dst: r.reg()? },
        183 => Op::CellGet {
            dst: r.reg()?,
            cell: r.reg()?,
        },
        184 => Op::CellSet {
            cell: r.reg()?,
            src: r.reg()?,
        },
        162 => {
            let dst = r.reg()?;
            let keys = r.strings()?;
            let srcs = r.regs()?;
            if keys.len() != srcs.len() {
                return Err(DecodeError::BadTag(162));
            }
            Op::NewObjectLit {
                dst,
                lit: alloc::boxed::Box::new(crate::nbvm::objlit::ObjLit {
                    keys: keys.into_boxed_slice(),
                    srcs: srcs.into_boxed_slice(),
                    cache: crate::nbvm::objlit::LitShapeCache::default(),
                }),
            }
        }
        180 => Op::InitProp {
            obj: r.reg()?,
            key: r.string()?,
            src: r.reg()?,
        },
        56 => Op::SetHidden {
            obj: r.reg()?,
            key: r.string()?,
            src: r.reg()?,
        },
        57 => Op::SetProto {
            obj: r.reg()?,
            proto: r.reg()?,
        },
        41 => Op::GetProp {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.string()?,
        },
        42 => Op::Call {
            dst: r.reg()?,
            func: r.u32()?,
            args: r.regs()?,
        },
        43 => Op::LoadFunc {
            dst: r.reg()?,
            func: r.u32()?,
        },
        44 => Op::MakeClosure {
            dst: r.reg()?,
            func: r.u32()?,
            captures: r.regs()?,
        },
        45 => Op::CallValue {
            dst: r.reg()?,
            callee: r.reg()?,
            args: r.regs()?,
            name: None,
        },
        46 => Op::CallValueThis {
            dst: r.reg()?,
            callee: r.reg()?,
            recv: r.reg()?,
            args: r.regs()?,
        },
        47 => Op::CallMethod {
            dst: r.reg()?,
            recv: r.reg()?,
            key: r.string()?,
            args: r.regs()?,
        },
        175 => Op::PlainPrims {
            dst: r.reg()?,
            regs: r.regs()?,
        },
        173 => Op::GetMethod {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.string()?,
        },
        174 => Op::CallWithMethod {
            dst: r.reg()?,
            callee: r.reg()?,
            recv: r.reg()?,
            key: r.string()?,
            args: r.regs()?,
        },
        48 => Op::CallCtor {
            ctor: r.u32()?,
            recv: r.reg()?,
            args: r.regs()?,
        },
        49 => Op::CallNative {
            dst: r.reg()?,
            native: r.u16()?,
            args: r.regs()?,
        },
        50 => Op::PushHandler {
            target: r.usize()?,
            reg: r.reg()?,
        },
        51 => Op::PopHandler,
        52 => Op::Throw { src: r.reg()? },
        53 => Op::Return { src: r.reg()? },
        54 => Op::NewArrayCtor {
            dst: r.reg()?,
            arg: r.reg()?,
        },
        55 => Op::IterValues {
            dst: r.reg()?,
            src: r.reg()?,
        },
        58 => Op::TailCall {
            func: r.u32()?,
            args: r.regs()?,
        },
        59 => Op::TailCallValue {
            callee: r.reg()?,
            args: r.regs()?,
        },
        201 => Op::TailCallThis {
            callee: r.reg()?,
            this: r.reg()?,
            args: r.regs()?,
        },
        228 => Op::TailCallGuard {
            callee: r.reg()?,
            this: r.reg()?,
            args: r.regs()?,
        },
        229 => Op::TailSpreadGuard {
            callee: r.reg()?,
            this: r.reg()?,
            items: r.regs()?,
            src: r.reg()?,
        },
        230 => Op::TailMethodGuard {
            recv: r.reg()?,
            key: r.string()?,
            args: r.regs()?,
        },
        60 => Op::LoadGlobal {
            dst: r.reg()?,
            name: r.string()?,
            cache: crate::env::SlotCache::default(),
        },
        61 => Op::TypeofGlobal {
            dst: r.reg()?,
            name: r.string()?,
            cache: crate::nbvm::TypeofGlobalCache::default(),
        },
        62 => Op::StoreGlobal {
            name: r.string()?,
            src: r.reg()?,
            strict: r.boolean()?,
            resolved: {
                let has = r.boolean()?;
                let reg = r.reg()?;
                has.then_some(reg)
            },
            cache: alloc::boxed::Box::default(),
        },
        66 => Op::GlobalExists {
            dst: r.reg()?,
            name: r.string()?,
            cache: crate::env::SlotCache::default(),
        },
        67 => Op::MakeArguments {
            dst: r.reg()?,
            mapped: r.boolean()?,
        },
        68 => Op::InitFnPrototype { f: r.reg()? },
        70 => Op::BindThis { this: r.reg()? },
        73 => Op::ToKey {
            dst: r.reg()?,
            src: r.reg()?,
        },
        78 => Op::HostDelete {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.reg()?,
            strict: r.boolean()?,
        },
        79 => Op::DeleteGlobal {
            dst: r.reg()?,
            name: r.string()?,
        },
        80 => Op::RequireObjectCoercible {
            src: r.reg()?,
            key: None,
        },
        195 => {
            let dst = r.reg()?;
            let src = r.reg()?;
            let n = r.u32()? as usize;
            let mut table = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                table.push((r.byte_string()?, r.u32()?));
            }
            // The lookup binary-searches: keep the order it relies on.
            table.sort_by(|a, b| crate::realm::switch_key_order(&a.0, &b.0));
            Op::SwitchStr {
                dst,
                src,
                table,
                memo: crate::realm::SwitchMemo::default(),
            }
        }
        197 => {
            let dst = r.reg()?;
            let src = r.reg()?;
            let n = r.u32()? as usize;
            let mut table = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                let lo = u64::from(r.u32()?);
                let hi = u64::from(r.u32()?);
                table.push((f64::from_bits(lo | (hi << 32)), r.u32()?));
            }
            // The lookup binary-searches distinct, ordered, non-NaN keys
            // (`+0` for `-0`): keep what it relies on.
            table.retain(|(k, _)| !k.is_nan());
            for e in &mut table {
                if e.0 == 0.0 {
                    e.0 = 0.0;
                }
            }
            table.sort_by(|a, b| a.0.total_cmp(&b.0));
            table.dedup_by(|b, a| a.0 == b.0);
            Op::SwitchNum {
                dst,
                src,
                dense: crate::nbvm::num_switch::dense_index(&table),
                table: table.into_boxed_slice(),
            }
        }
        196 => Op::StrEqConst {
            dst: r.reg()?,
            src: r.reg()?,
            lit: r.byte_string()?,
            kind: r.u8()?,
        },
        83 => Op::CheckTdz { src: r.reg()? },
        84 => Op::NewBigInt {
            dst: r.reg()?,
            value: alloc::boxed::Box::new(crate::nbexec::parse_bigint(&r.string()?)),
        },
        85 => Op::ToNumeric {
            dst: r.reg()?,
            src: r.reg()?,
        },
        86 => Op::Step {
            dst: r.reg()?,
            src: r.reg()?,
            dec: r.boolean()?,
        },
        87 => Op::CallSpread {
            dst: r.reg()?,
            callee: r.reg()?,
            this: r.reg()?,
            args: r.reg()?,
            name: None,
        },
        89 => Op::LoadNewTarget { dst: r.reg()? },
        90 => Op::MakeClass {
            dst: r.reg()?,
            f: r.reg()?,
            sup: {
                let has = r.boolean()?;
                let reg = r.reg()?;
                has.then_some(reg)
            },
        },
        91 => Op::DefineMethod {
            obj: r.reg()?,
            key: r.reg()?,
            func: r.reg()?,
            kind: r.u8()?,
        },
        92 => Op::DefineData {
            obj: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
            attrs: r.u8()?,
            cache: crate::realm::FieldCache::default(),
        },
        93 => Op::SuperCall {
            dst: r.reg()?,
            ctor: r.reg()?,
            new_target: r.reg()?,
            args: r.reg()?,
            this: r.reg()?,
        },
        169 => Op::SuperCallArgs {
            dst: r.reg()?,
            ctor: r.reg()?,
            new_target: r.reg()?,
            this: r.reg()?,
            args: r.regs()?,
        },
        94 => Op::SuperGet {
            dst: r.reg()?,
            home: r.reg()?,
            key: r.reg()?,
            this: r.reg()?,
            cache: Default::default(),
        },
        95 => Op::SuperSet {
            home: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
            this: r.reg()?,
            strict: r.boolean()?,
            cache: Default::default(),
        },
        104 => Op::Yield {
            dst: r.reg()?,
            src: r.reg()?,
            dead: DeadRegs::default(),
        },
        105 => Op::GeneratorStart {
            dead: DeadRegs::default(),
        },
        109 => Op::AsyncIterOpen {
            iter: r.reg()?,
            next: r.reg()?,
            sync: r.reg()?,
            src: r.reg()?,
        },
        110 => Op::AsyncIterStep {
            dst: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
            sync: r.reg()?,
        },
        111 => Op::AsyncIterClose {
            dst: r.reg()?,
            do_await: r.reg()?,
            iter: r.reg()?,
            sync: r.reg()?,
        },
        112 => Op::CheckObject { src: r.reg()? },
        113 => Op::YieldResume {
            dst: r.reg()?,
            mode: r.reg()?,
            src: r.reg()?,
            dead: DeadRegs::default(),
        },
        114 => Op::AsyncDelegateCall {
            dst: r.reg()?,
            act: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
            sync: r.reg()?,
            mode: r.reg()?,
            val: r.reg()?,
        },
        115 => Op::ThrowTypeError { msg: r.string()? },
        120 => Op::Compare {
            dst: r.reg()?,
            op: r.u8()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        119 => {
            let dst = r.reg()?;
            let src = r.reg()?;
            let n = r.u32()? as usize;
            let mut exclude = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                exclude.push(r.string()?);
            }
            let m = r.u32()? as usize;
            let mut keys = Vec::with_capacity(m.min(r.remaining()));
            for _ in 0..m {
                keys.push(r.reg()?);
            }
            Op::ObjectRestDyn {
                dst,
                src,
                exclude,
                keys,
            }
        }
        121 => Op::AddDisposable {
            stack: r.reg()?,
            src: r.reg()?,
        },
        151 => Op::AddAsyncDisposable {
            stack: r.reg()?,
            src: r.reg()?,
        },
        170 => Op::ThrowReferenceError { msg: r.string()? },
        171 => Op::SuperSnapshot {
            dst: r.reg()?,
            home: r.reg()?,
        },
        233 => Op::SuperBase {
            dst: r.reg()?,
            home: r.reg()?,
        },
        234 => Op::SuperSetBase {
            base: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
            this: r.reg()?,
            strict: r.boolean()?,
            cache: Default::default(),
        },
        152 => Op::AsyncDisposeStep {
            state: r.reg()?,
            dst: r.reg()?,
            done: r.reg()?,
        },
        140 => Op::ImportMeta {
            dst: r.reg()?,
            module: r.u32()?,
        },
        141 => Op::DynImport {
            dst: r.reg()?,
            spec: r.reg()?,
            opts: {
                let has = r.boolean()?;
                let reg = r.reg()?;
                has.then_some(reg)
            },
            module: r.u32()?,
            phase: r.u8()?,
        },
        122 => Op::DisposeResources {
            stack: r.reg()?,
            exc: {
                let has = r.boolean()?;
                let reg = r.reg()?;
                has.then_some(reg)
            },
        },
        118 => Op::AnnexBGlobal {
            name: r.string()?,
            start: r.u32()?,
            end: r.u32()?,
            src: r.reg()?,
        },
        117 => {
            let args = r.reg()?;
            let n = r.u32()? as usize;
            let mut cells = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                cells.push((r.u32()?, r.reg()?));
            }
            Op::MapArguments { args, cells }
        }
        200 => Op::Env {
            kind: r.u8()?,
            dst: r.reg()?,
            regs: r.regs()?,
            name: r.string()?,
            flags: r.u8()?,
        },
        116 => {
            let dst = r.reg()?;
            let n = r.u32()? as usize;
            let mut args = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                args.push(r.reg()?);
            }
            Op::DirectEval {
                dst,
                args,
                strict: r.boolean()?,
            }
        }
        108 => Op::YieldDelegate {
            dst: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
            mode: r.reg()?,
            dead: DeadRegs::default(),
        },
        107 => Op::Await {
            dst: r.reg()?,
            src: r.reg()?,
            dead: DeadRegs::default(),
        },
        106 => Op::InitGenerator { f: r.reg()? },
        98 => Op::NewPrivateName {
            dst: r.reg()?,
            name: r.string()?,
            kind: r.u8()?,
        },
        99 => Op::PrivateGet {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.reg()?,
            cache: crate::realm::PrivCache::default(),
        },
        100 => Op::PrivateSet {
            obj: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
            cache: crate::realm::PrivCache::default(),
        },
        101 => Op::PrivateIn {
            dst: r.reg()?,
            obj: r.reg()?,
            key: r.reg()?,
            cache: crate::realm::PrivCache::default(),
        },
        102 => Op::PrivateDefine {
            obj: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
            cache: crate::realm::FieldCache::default(),
        },
        103 => Op::PrivateDefineAccessor {
            obj: r.reg()?,
            key: r.reg()?,
            getter: r.reg()?,
            setter: r.reg()?,
        },
        97 => Op::SetProtoIfObject {
            obj: r.reg()?,
            src: r.reg()?,
        },
        211 => Op::SuperCtor {
            dst: r.reg()?,
            f: r.reg()?,
        },
        210 => Op::InitFields {
            ctor: r.reg()?,
            this: r.reg()?,
        },
        96 => Op::DerivedResult {
            dst: r.reg()?,
            src: r.reg()?,
            this: r.reg()?,
        },
        226 => Op::FreshArrayIterPlain { dst: r.reg()? },
        227 => Op::SpreadInto {
            ok: r.reg()?,
            src: r.reg()?,
            dsts: r.regs()?,
        },
        225 => {
            let (dst, callee, this, src, ok) = (r.reg()?, r.reg()?, r.reg()?, r.reg()?, r.reg()?);
            Op::CallSpreadPlain {
                dst,
                callee,
                this,
                items: r.regs()?,
                src,
                ok,
            }
        }
        88 => Op::ConstructSpread {
            dst: r.reg()?,
            ctor: r.reg()?,
            args: r.reg()?,
        },
        81 => Op::ToStr {
            dst: r.reg()?,
            src: r.reg()?,
        },
        160 => Op::ToStrLazy {
            dst: r.reg()?,
            src: r.reg()?,
        },
        163 => Op::InlineGuard {
            dst: r.reg()?,
            call: r.usize()?,
            key: (u64::from(r.u32()?) << 32) | u64::from(r.u32()?),
            callee: r.reg()?,
            args: r.regs()?,
            caps: r.reg()?,
            n_caps: r.u16()?,
            poly: r.u16()?,
        },
        164 => Op::InlineLeave,
        161 => Op::Concat {
            dst: r.reg()?,
            parts: r.regs()?,
        },
        82 => {
            let dst = r.reg()?;
            let site = (u64::from(r.u32()?) << 32) | u64::from(r.u32()?);
            let n = r.u32()? as usize;
            let mut cooked = Vec::with_capacity(n.min(r.remaining()));
            for _ in 0..n {
                let present = r.boolean()?;
                let bytes = r.byte_string()?;
                cooked.push(present.then_some(bytes));
            }
            Op::TemplateObject {
                dst,
                site,
                cooked,
                raw: r.strings()?,
            }
        }
        74 => Op::IterOpen {
            iter: r.reg()?,
            next: r.reg()?,
            src: r.reg()?,
        },
        75 => Op::IterNext {
            dst: r.reg()?,
            done: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
        },
        172 => Op::IterNextEntry {
            dst: r.reg()?,
            fused: r.reg()?,
            key: r.reg()?,
            val: r.reg()?,
            done: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
        },
        76 => Op::IterRest {
            dst: r.reg()?,
            done: r.reg()?,
            iter: r.reg()?,
            next: r.reg()?,
        },
        EXT => {
            let sub = r.u16()?;
            read_ext_op(sub, r)?
        }
        231 => Op::ArrayUnpack {
            ok: r.reg()?,
            src: r.reg()?,
            dsts: r.regs()?,
            rest: if r.u8()? == 1 { Some(r.reg()?) } else { None },
        },
        77 => Op::IterClose {
            iter: r.reg()?,
            done: r.reg()?,
            quiet: r.boolean()?,
        },
        71 => Op::SetPropStrict {
            obj: r.reg()?,
            key: r.string()?,
            src: r.reg()?,
        },
        72 => Op::SetKeyStrict {
            obj: r.reg()?,
            key: r.reg()?,
            src: r.reg()?,
        },
        69 => Op::CallKey {
            dst: r.reg()?,
            recv: r.reg()?,
            key: r.reg()?,
            args: r.regs()?,
        },
        63 => Op::InitGlobal {
            name: r.string()?,
            src: r.reg()?,
            konst: r.boolean()?,
        },
        64 => Op::Construct {
            dst: r.reg()?,
            ctor: r.reg()?,
            args: r.regs()?,
        },
        65 => Op::Relational {
            dst: r.reg()?,
            instanceof: r.boolean()?,
            a: r.reg()?,
            b: r.reg()?,
        },
        t => return Err(DecodeError::BadTag(t)),
    })
}

/// Reads the fields of an extended op whose `EXT` prefix and sub-opcode
/// `sub` were already consumed (the inverse of `w_ext` + fields).
fn read_ext_op(sub: u16, r: &mut Reader) -> Result<Op, DecodeError> {
    Ok(match sub {
        EXT_NAMED => {
            let text = r.string()?;
            let mut op = read_op(r)?;
            match &mut op {
                Op::CallValue { name, .. }
                | Op::CallSpread { name, .. }
                | Op::RequireObjectCoercible { key: name, .. }
                    if name.is_none() =>
                {
                    *name = Some(text.into_boxed_str());
                }
                _ => return Err(DecodeError::BadExtTag(sub)),
            }
            op
        }
        EXT_CALL_SPREAD_MID => Op::CallSpreadMid {
            dst: r.reg()?,
            callee: r.reg()?,
            this: r.reg()?,
            items: r.regs()?,
            src: r.reg()?,
            after: r.regs()?,
            ok: r.reg()?,
        },
        EXT_DECORATOR => Op::Decorator {
            mode: r.u8()?,
            flags: r.u8()?,
            dst: r.reg()?,
            args: r.regs()?,
        },
        s => return Err(DecodeError::BadExtTag(s)),
    })
}

/// Loads, decodes, and verifies a `KTBC` artifact from a file. Available when
/// the standard library is present.
#[cfg(feature = "std")]
pub use file_load::load_file;

/// File loading for the `KTBC` container. The bytes are read into an owned
/// buffer with [`std::fs::read`] and then decoded + verified — the input is
/// untrusted, so this path must not (a) hand the direct-indexing VM unverified
/// protos (VM-7), nor (b) `mmap` the file and risk a SIGBUS if it is truncated
/// concurrently (VM-9). The file contents are copied into owned `FnProto`s
/// regardless, so a zero-copy mapping bought nothing here.
#[cfg(feature = "std")]
mod file_load {
    use super::{FnProto, deserialize_verified};
    use alloc::vec::Vec;

    /// Loads, decodes, and **verifies** a compiled program from `path`.
    ///
    /// The file is read into an owned buffer (no memory mapping), so a
    /// concurrent truncation cannot raise SIGBUS, and the decoded protos are
    /// verified before being returned — they are handed to the direct-indexing
    /// VM, which assumes every reference is in bounds.
    ///
    /// # Errors
    /// Returns an `io::Error` on a failed open/read, or `InvalidData` if the
    /// bytes are not a valid, verifiable `KTBC` artifact.
    pub fn load_file(path: &str) -> std::io::Result<Vec<FnProto>> {
        let bytes = std::fs::read(path)?;
        if bytes.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "empty artifact",
            ));
        }
        deserialize_verified(&bytes).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, alloc::format!("{e:?}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Parser;
    use crate::realm::Realm;

    /// Compiling a program, serializing it, and reloading it via the file load
    /// path reproduces the same bytecode and runs identically.
    #[cfg(feature = "std")]
    #[test]
    fn mmap_reload_runs_identically() {
        let src = "function f(n){ let s=0; for(let i=1;i<=n;i++) s+=i; return s; } f(10) + 1";
        let program = Parser::parse_program(src).expect("parse");
        let protos = crate::nbvm::compile_program(&program).expect("compile");
        let bytes = serialize(&protos);

        // Write to a unique temp file, mmap-load it back, compare.
        let dir = std::env::temp_dir();
        let path = dir.join(alloc::format!(
            "kataan_mmap_{}.ktbc",
            std::process::id() as u64
        ));
        let path_str = path.to_str().unwrap();
        std::fs::write(&path, &bytes).expect("write artifact");

        let reloaded = load_file(path_str).expect("mmap load");
        std::fs::remove_file(&path).ok();

        // The mmap-loaded program is byte-identical to the original.
        assert_eq!(
            serialize(&reloaded),
            bytes,
            "mmap reload not byte-identical"
        );
        // ...and runs to the same result (sum 1..=10 = 55, +1 = 56).
        let mut realm = Realm::new();
        let (value, _out) =
            crate::nbvm::run_program_capturing(&mut realm, &reloaded, 0, &[]).expect("run");
        assert_eq!(realm.to_display_string(value), "56");
    }

    /// `load_file` rejects a non-artifact (bad magic) without UB.
    #[cfg(feature = "std")]
    #[test]
    fn mmap_reload_rejects_garbage() {
        let path = std::env::temp_dir().join(alloc::format!(
            "kataan_mmap_bad_{}.ktbc",
            std::process::id() as u64
        ));
        std::fs::write(&path, b"not a ktbc file at all").unwrap();
        let r = load_file(path.to_str().unwrap());
        std::fs::remove_file(&path).ok();
        assert!(r.is_err(), "garbage must be rejected");
    }

    /// Compiles `src`, round-trips its bytecode through the codec, runs the
    /// reloaded program, and returns its completion display string.
    fn roundtrip_run(src: &str) -> String {
        let program = Parser::parse_program(src).expect("parse");
        let protos = crate::nbvm::compile_program(&program).expect("compile");
        let bytes = serialize(&protos);
        // It's a KTBC container.
        assert_eq!(&bytes[0..4], MAGIC);
        let reloaded = deserialize(&bytes).expect("deserialize");
        // The decode is structurally exact (same byte image when re-serialized).
        assert_eq!(
            serialize(&reloaded),
            bytes,
            "round-trip is not byte-identical"
        );

        let mut realm = Realm::new();
        let (value, _out) =
            crate::nbvm::run_program_capturing(&mut realm, &reloaded, 0, &[]).expect("run");
        realm.to_display_string(value)
    }

    #[test]
    fn roundtrips_and_runs_a_varied_program() {
        // Exercises constants, arithmetic, closures, classes, arrays, control
        // flow, strings, and calls — a broad span of opcodes.
        assert_eq!(roundtrip_run("1 + 2 * 3"), "7");
        assert_eq!(
            roundtrip_run("function makeAdder(x){ return y => x + y; } makeAdder(10)(5)"),
            "15"
        );
        assert_eq!(
            roundtrip_run(
                "class P { constructor(x){ this.x = x; } get(){ return this.x; } } new P(9).get()"
            ),
            "9"
        );
        assert_eq!(
            roundtrip_run("let s = 0; for (let i = 0; i < 5; i++) { s += i; } s"),
            "10"
        );
        assert_eq!(
            roundtrip_run("[1,2,3,4].map(x => x * x).filter(x => x > 4).join(',')"),
            "9,16"
        );
        assert_eq!(roundtrip_run("`hi ${'a' + 'b'}`"), "hi ab");
    }

    fn compile(src: &str) -> Vec<u8> {
        let program = Parser::parse_program(src).expect("parse");
        serialize(&crate::nbvm::compile_program(&program).expect("compile"))
    }

    #[test]
    fn content_store_dedups_and_supports_churn() {
        let mut store = ContentStore::new();

        // Two "tenants" compile the *same* library → one stored entry (dedup).
        let lib = compile("function v(){ return 42; } v()");
        let k1 = store.put(&lib);
        let k2 = store.put(&compile("function v(){ return 42; } v()"));
        assert_eq!(k1, k2, "identical bytecode hashes the same");
        assert_eq!(store.len(), 1, "cross-tenant dedup");

        // A different program is a distinct key/entry.
        let other = compile("function w(){ return 7; } w()");
        let k3 = store.put(&other);
        assert_ne!(k1, k3);
        assert_eq!(store.len(), 2);

        // Load → run the stored artifact.
        let protos = store.load(k1).expect("present").expect("decoded");
        let mut realm = Realm::new();
        let (value, _) =
            crate::nbvm::run_program_capturing(&mut realm, &protos, 0, &[]).expect("run");
        assert_eq!(realm.to_display_string(value), "42");

        // Evict → reload churn: gone after evict, same key on re-put.
        assert!(store.evict(k1));
        assert!(!store.contains(k1) && store.get(k1).is_none());
        assert_eq!(store.len(), 1);
        let k1b = store.put(&lib);
        assert_eq!(k1b, k1, "content addressing is stable across reload");
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn verifier_accepts_valid_and_rejects_out_of_bounds() {
        // A normally-compiled program verifies.
        let program = Parser::parse_program("function f(x){ return x * x; } f(6)").unwrap();
        let mut protos = crate::nbvm::compile_program(&program).unwrap();
        assert_eq!(verify(&protos), Ok(()));

        // Tamper: an out-of-range register reference is rejected.
        let bad_reg = protos[0].n_regs as Reg + 5;
        protos[0].ops.push(Op::Return { src: bad_reg });
        assert_eq!(verify(&protos), Err(VerifyError::Register(bad_reg)));

        // Tamper: a call to a non-existent function index is rejected.
        let mut p2 = crate::nbvm::compile_program(
            &Parser::parse_program("function g(){ return 1; } g()").unwrap(),
        )
        .unwrap();
        let nf = p2.len() as u32;
        p2[0].ops.push(Op::Call {
            dst: 0,
            func: nf + 9,
            args: alloc::vec![],
        });
        assert_eq!(verify(&p2), Err(VerifyError::Function(nf + 9)));

        // Tamper: a jump past the end is rejected.
        let mut p3 =
            crate::nbvm::compile_program(&Parser::parse_program("let x = 1; x").unwrap()).unwrap();
        let beyond = p3[0].ops.len() + 100;
        p3[0].ops.push(Op::Jump { target: beyond });
        assert_eq!(verify(&p3), Err(VerifyError::Target(beyond)));

        // Tamper: a `LoadConst` carrying a raw heap handle (a forged reference
        // never emitted by the compiler) is rejected (M3).
        let mut p4 =
            crate::nbvm::compile_program(&Parser::parse_program("let y = 1; y").unwrap()).unwrap();
        p4[0].ops.push(Op::LoadConst {
            dst: 0,
            value: NanBox::handle(0xDEAD_BEEF),
        });
        assert_eq!(verify(&p4), Err(VerifyError::ConstHandle));
    }

    #[test]
    fn deserialize_verified_round_trips_and_runs() {
        let program = Parser::parse_program(
            "function fib(n){ return n < 2 ? n : fib(n-1)+fib(n-2); } fib(10)",
        )
        .unwrap();
        let bytes = serialize(&crate::nbvm::compile_program(&program).unwrap());
        let protos = deserialize_verified(&bytes).expect("decode+verify");
        let mut realm = Realm::new();
        let (value, _) =
            crate::nbvm::run_program_capturing(&mut realm, &protos, 0, &[]).expect("run");
        assert_eq!(realm.to_display_string(value), "55");
    }

    /// VM-7: a crafted artifact with an out-of-range register index must be
    /// *rejected at load* by every public load path that returns runnable
    /// protos — not handed to the direct-indexing VM (which would panic).
    #[test]
    fn load_paths_reject_unverifiable_bytecode() {
        // One proto: n_regs = 1, a single `Return { src: 9 }` — register 9 is
        // out of range, so the VM would index past its register file.
        let proto = FnProto {
            ops: alloc::vec![Op::Return { src: 9 }].into(),
            n_regs: 1,
            n_params: 0,
            n_captures: 0,
            rest_from: None,
            is_async: false,
            length: 0,
            name: String::new(),
            legacy: false,
            class_ctor: false,
            derived: false,
            is_generator: false,
            source_span: None,
            source: None,
            positions: Default::default(),
            msg_hints: Default::default(),
            origin: None,
            tier: Default::default(),
        };
        let bytes = serialize(&[proto]);

        // Bare decode still succeeds (it doesn't verify)...
        assert!(deserialize(&bytes).is_ok());
        // ...but the verifying entry point rejects it.
        assert_eq!(
            deserialize_verified(&bytes).map(|_| ()),
            Err(Ok(VerifyError::Register(9)))
        );

        // ContentStore::load must verify before returning a runnable table.
        let mut store = ContentStore::new();
        let key = store.put(&bytes);
        // Discard the protos so the result is comparable (FnProto isn't Eq).
        let loaded = store.load(key).map(|r| r.map(|_| ()));
        assert_eq!(
            loaded,
            Some(Err(DecodeError::Unverified(VerifyError::Register(9)))),
            "ContentStore::load must reject unverifiable bytecode"
        );

        // load_file (the file path) must also reject it cleanly — no panic.
        #[cfg(feature = "std")]
        {
            let path = std::env::temp_dir().join(alloc::format!(
                "kataan_hostile_reg_{}.ktbc",
                std::process::id() as u64
            ));
            std::fs::write(&path, &bytes).unwrap();
            let r = load_file(path.to_str().unwrap());
            std::fs::remove_file(&path).ok();
            assert!(r.is_err(), "load_file must reject unverifiable bytecode");
        }
    }

    /// Wraps a little-endian payload in a valid envelope (hand-built records).
    fn sealed(payload: &[u8]) -> Vec<u8> {
        crate::artifact::seal(MAGIC, ByteOrder::Little, VERSION, 0, payload)
    }

    /// The fixed part of a one-proto record (`n_regs` registers, nothing
    /// else), up to and including its `n_ops` field.
    fn one_proto_header(n_regs: u32, n_ops: u32) -> Vec<u8> {
        let mut bytes = 1u32.to_le_bytes().to_vec(); // 1 proto
        bytes.extend_from_slice(&n_regs.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // n_params
        bytes.extend_from_slice(&0u32.to_le_bytes()); // n_captures
        bytes.push(0); // rest_from = None
        bytes.push(0); // is_async = false
        bytes.push(0); // kind = plain
        bytes.extend_from_slice(&0u32.to_le_bytes()); // length
        bytes.extend_from_slice(&0u32.to_le_bytes()); // name len = 0
        bytes.extend_from_slice(&n_ops.to_le_bytes());
        bytes
    }

    /// VM-8: a tiny header claiming an astronomically large count must produce a
    /// clean `Truncated` error, not a multi-hundred-GB pre-reservation that
    /// aborts the allocator. We exercise the proto count, the op count, and the
    /// inline list counts (`regs`/`u32s`/`strings`).
    #[test]
    fn huge_counts_do_not_abort_allocator() {
        // A payload of just a proto count = 0xFFFF_FFFF.
        let bytes = sealed(&u32::MAX.to_le_bytes());
        assert_eq!(deserialize(&bytes).unwrap_err(), DecodeError::Truncated);

        // A single proto whose op count is huge but with no op bytes following.
        let bytes = sealed(&one_proto_header(0, u32::MAX));
        assert_eq!(deserialize(&bytes).unwrap_err(), DecodeError::Truncated);

        // An inline arg list (a `Call`) claiming a huge length with no bytes.
        let mut payload = one_proto_header(0, 1);
        payload.push(42); // tag for Op::Call
        payload.extend_from_slice(&0u16.to_le_bytes()); // dst
        payload.extend_from_slice(&0u32.to_le_bytes()); // func
        payload.extend_from_slice(&u32::MAX.to_le_bytes()); // args len = huge
        assert_eq!(
            deserialize(&sealed(&payload)).unwrap_err(),
            DecodeError::Truncated
        );
    }

    #[test]
    fn rejects_corrupt_artifacts() {
        assert_eq!(deserialize(b"XXXX...").unwrap_err(), DecodeError::BadMagic);
        // Right magic, wrong version.
        let bad = crate::artifact::seal(MAGIC, ByteOrder::Little, 999, 0, &[0; 4]);
        assert_eq!(deserialize(&bad).unwrap_err(), DecodeError::BadVersion(999));
        // The version-4 layout (magic + LE u16 version) is not misread.
        let mut v4 = MAGIC.to_vec();
        v4.extend_from_slice(&4u16.to_le_bytes());
        v4.resize(64, 0);
        assert!(deserialize(&v4).is_err());
        // Truncated, flipped, or padded: corrupt.
        let program = Parser::parse_program("1 + 1").unwrap();
        let protos = crate::nbvm::compile_program(&program).unwrap();
        let bytes = serialize(&protos);
        assert_eq!(
            deserialize(&bytes[..bytes.len() - 1]).unwrap_err(),
            DecodeError::Corrupt
        );
        let mut flipped = bytes.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x10;
        assert_eq!(deserialize(&flipped).unwrap_err(), DecodeError::Corrupt);
        // A well-sealed payload with a byte after the last record.
        let mut padded = bytes[crate::artifact::HEADER_LEN..].to_vec();
        padded.push(0);
        let padded = crate::artifact::seal(
            MAGIC,
            ByteOrder::native(),
            VERSION,
            FLAG_BODY_INDEX,
            &padded,
        );
        assert_eq!(
            deserialize(&padded).unwrap_err(),
            DecodeError::TrailingBytes
        );
    }

    /// Both byte orders decode to the same program, and `to_native` turns a
    /// foreign-order artifact into this host's bytes.
    #[test]
    fn foreign_byte_order_decodes_and_converts() {
        let src = "function* g(a, ...r) { yield a + r.length + 0.5; } \
                   class A {} class B extends A { constructor() { super(); } } \
                   [...g(1, 2, 3)][0]";
        let program = Parser::parse_program(src).unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        let native = serialize(&protos);
        let foreign = serialize_in(&protos, ByteOrder::native().swapped());
        assert_ne!(native, foreign);
        assert_eq!(artifact_order(&foreign), Ok(ByteOrder::native().swapped()));
        let back = deserialize_verified(&foreign).expect("decodes");
        assert_eq!(serialize(&back), native, "same program either way");
        assert_eq!(to_native(&foreign).unwrap(), native);
        // The proto kinds survive (the JIT trusts them).
        assert!(back.iter().any(|p| p.is_generator));
        assert!(back.iter().any(|p| p.derived && p.class_ctor));
    }

    /// The verifier's header and suspension rules.
    #[test]
    fn verify_rejects_bad_headers_and_misplaced_suspensions() {
        assert_eq!(verify(&[]), Err(VerifyError::Empty));
        let program = Parser::parse_program("function* g() { yield 1; } g().next().value").unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        assert_eq!(verify(&protos), Ok(()));
        let gi = protos.iter().position(|p| p.is_generator).unwrap();
        let mut not_gen = deserialize(&serialize(&protos)).unwrap();
        not_gen[gi].is_generator = false;
        assert!(matches!(
            verify(&not_gen),
            Err(VerifyError::Suspension { .. })
        ));
        let mut wide = deserialize(&serialize(&protos)).unwrap();
        wide[0].n_params = wide[0].n_regs + 1;
        assert!(matches!(verify(&wide), Err(VerifyError::Header { .. })));
        let mut huge = deserialize(&serialize(&protos)).unwrap();
        huge[0].n_regs = MAX_FRAME_REGS + 1;
        assert!(matches!(verify(&huge), Err(VerifyError::Header { .. })));
    }

    /// A loaded `MapArguments` naming a parameter index beyond the register
    /// space is rejected (the realm would size its parameter map by it).
    #[test]
    fn verify_rejects_wild_argument_index() {
        let program = Parser::parse_program("function f(a) { return a; } f(1)").unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        let with = |cells: Vec<(u32, Reg)>| {
            let mut p = deserialize(&serialize(&protos)).unwrap();
            p[0].ops.insert(0, Op::MapArguments { args: 0, cells });
            p
        };
        assert_eq!(
            verify(&with(alloc::vec![(u32::MAX, 0)])),
            Err(VerifyError::ArgumentIndex(u32::MAX))
        );
        assert_eq!(verify(&with(alloc::vec![(0, 0)])), Ok(()));
    }

    /// Loaded code may not carry the JIT's internal inline ops, nor an
    /// `InlineGuard` capture run past the register space.
    #[test]
    fn verify_rejects_jit_internal_ops() {
        let program = Parser::parse_program("function f(a) { return a; } f(1)").unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        assert_eq!(verify(&protos), Ok(()));
        let with = |op: Op| {
            let mut p = deserialize(&serialize(&protos)).unwrap();
            p[0].ops.insert(0, op);
            p
        };
        let leave = with(Op::InlineLeave);
        assert!(matches!(
            verify(&leave),
            Err(VerifyError::InternalOp { func: 0, pc: 0 })
        ));
        // The same through the file path (tags 163/164 still decode).
        assert!(matches!(
            deserialize_verified(&serialize(&leave)),
            Err(Ok(VerifyError::InternalOp { .. }))
        ));
        let guard = |caps: Reg, n_caps: u16| Op::InlineGuard {
            dst: 1,
            call: 0,
            key: 0,
            callee: 1,
            args: Vec::new(),
            caps,
            n_caps,
            poly: 0,
        };
        assert!(matches!(
            verify(&with(guard(0, 0))),
            Err(VerifyError::InternalOp { .. })
        ));
        // `caps + n_caps` past `u16::MAX` must not wrap back into range.
        let wraps = guard(u16::MAX, 2);
        let mut seen = Vec::new();
        let cell = core::cell::RefCell::new(&mut seen);
        op_for_each_reg(&wraps, &|r| cell.borrow_mut().push(r));
        assert!(!seen.contains(&0), "a capture run wrapped to register 0");
        assert!(matches!(
            verify_op_with(&wraps, &|_| true, 1, 1),
            Err(VerifyError::Register(_))
        ));
    }

    /// A one-proto artifact whose op stream is exactly `op_bytes` (`n_ops`
    /// ops declared), for hand-built extended-op records.
    fn artifact_with_ops(n_ops: u32, op_bytes: &[u8]) -> Vec<u8> {
        let mut payload = one_proto_header(8, n_ops);
        payload.extend_from_slice(op_bytes);
        sealed(&payload)
    }

    /// `Op::Decorator` (EXT sub-op 1), as a hosted compile of a decorated
    /// class emits it, round-trips through encode, decode and verify.
    #[test]
    fn decorator_ops_round_trip() {
        let src = "function d(v) { return v; } \
                   @d class C { @d m() {} @d static accessor #a = 1; @d f = 2; }";
        let program = Parser::parse_program(src).unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        let n = protos
            .iter()
            .flat_map(|p| p.ops.iter())
            .filter(|op| matches!(op, Op::Decorator { .. }))
            .count();
        assert!(n >= 5, "expected decorator steps, found {n}");
        for op in protos.iter().flat_map(|p| p.ops.iter()) {
            if let Op::Decorator { .. } = op {
                let mut out = Out::new(ByteOrder::Little);
                write_op(op, &mut out);
                let enc = out.buf;
                assert_eq!(u16::from_le_bytes([enc[1], enc[2]]), EXT_DECORATOR);
                let mut r = Reader {
                    bytes: &enc,
                    pos: 0,
                    order: ByteOrder::Little,
                };
                let back = read_op(&mut r).unwrap();
                assert_eq!(r.remaining(), 0);
                let mut enc2 = Out::new(ByteOrder::Little);
                write_op(&back, &mut enc2);
                assert_eq!(enc, enc2.buf);
            }
        }
        let bytes = serialize(&protos);
        let reloaded = deserialize_verified(&bytes).expect("verified reload");
        assert_eq!(serialize(&reloaded), bytes);
    }

    /// `EXT_NAMED`: the error-message names of `CallValue`, `CallSpread`
    /// and `RequireObjectCoercible` survive a round trip, and a prefix in
    /// front of any other op (or of a second prefix) is refused.
    #[test]
    fn error_message_names_round_trip() {
        let src = "var o = { m() {} }; function f(u) { u.k(); o.m(...[1]); missing(); }";
        let program = Parser::parse_program(src).unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        let named = |ps: &[FnProto]| {
            ps.iter()
                .flat_map(|p| p.ops.iter())
                .filter(|op| {
                    matches!(
                        op,
                        Op::CallValue { name: Some(_), .. }
                            | Op::CallSpread { name: Some(_), .. }
                            | Op::RequireObjectCoercible { key: Some(_), .. }
                    )
                })
                .map(|op| alloc::format!("{op:?}"))
                .collect::<Vec<_>>()
        };
        let before = named(&protos);
        assert!(before.len() >= 2, "{before:?}");
        let reloaded = deserialize_verified(&serialize(&protos)).expect("reload");
        assert_eq!(named(&reloaded), before);
        // `EXT_NAMED` + "x" in front of an op that has no name.
        let mut bad = alloc::vec![EXT, 2, 0, 1, 0, 0, 0, b'x'];
        let mut out = Out::new(ByteOrder::Little);
        write_op(&Op::Return { src: 0 }, &mut out);
        bad.extend_from_slice(&out.buf);
        assert_eq!(
            deserialize(&artifact_with_ops(1, &bad)).unwrap_err(),
            DecodeError::BadExtTag(EXT_NAMED)
        );
    }

    /// The `EXT` prefix: an extended op round-trips through encode, decode,
    /// and verify, and a malformed prefix is a decode error.
    #[test]
    fn extended_ops_round_trip_and_reject_malformed_prefixes() {
        // A real extended op, compiled from source: `f(items, ...src, after)`
        // (a hosted compile emits `Op::CallSpreadMid` for it).
        let src = "function f(a,b,c,d){ return a*1000+b*100+c*10+d; } \
                   var xs = [2,3]; f(1, ...xs, 4)";
        let program = Parser::parse_program(src).unwrap();
        let mut protos = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut protos).unwrap();
        let mut found = false;
        for op in protos.iter().flat_map(|p| p.ops.iter()) {
            if let Op::CallSpreadMid { .. } = op {
                let mut out = Out::new(ByteOrder::Little);
                write_op(op, &mut out);
                let enc = out.buf;
                assert_eq!(enc[0], EXT);
                assert_eq!(u16::from_le_bytes([enc[1], enc[2]]), EXT_CALL_SPREAD_MID);
                let mut r = Reader {
                    bytes: &enc,
                    pos: 0,
                    order: ByteOrder::Little,
                };
                let back = read_op(&mut r).unwrap();
                assert_eq!(r.remaining(), 0);
                let mut enc2 = Out::new(ByteOrder::Little);
                write_op(&back, &mut enc2);
                assert_eq!(enc, enc2.buf);
                found = true;
            }
        }
        assert!(found, "expected the compiler to emit CallSpreadMid");
        let bytes = serialize(&protos);
        let reloaded = deserialize_verified(&bytes).expect("verified reload");
        assert_eq!(serialize(&reloaded), bytes);
        // Every truncation of an artifact holding an extended op is an
        // error, never a panic.
        for cut in 0..bytes.len() {
            assert!(deserialize(&bytes[..cut]).is_err());
        }

        // Hand-built records: a prefix cut short anywhere is `Truncated`; an
        // unallocated sub-op is `BadExtTag`.
        for ops in [&[EXT][..], &[EXT, 0], &[EXT, 0, 0], &[EXT, 0, 0, 1]] {
            assert_eq!(
                deserialize(&artifact_with_ops(1, ops)).unwrap_err(),
                DecodeError::Truncated
            );
        }
        assert_eq!(
            deserialize(&artifact_with_ops(1, &[EXT, 0xff, 0xff])).unwrap_err(),
            DecodeError::BadExtTag(0xffff)
        );
        assert_eq!(
            deserialize(&artifact_with_ops(1, &[EXT, 0xfe, 0xff, 0, 0])).unwrap_err(),
            DecodeError::BadExtTag(0xfffe)
        );
        // A freed primary tag (CallSpreadMid's old 232) is now unknown.
        assert_eq!(
            deserialize(&artifact_with_ops(1, &[232, 0, 0])).unwrap_err(),
            DecodeError::BadTag(232)
        );
        assert!(deserialize_verified(&artifact_with_ops(1, &[EXT, 0xff, 0xff])).is_err());
    }

    fn compiled(src: &str) -> Vec<FnProto> {
        let program = Parser::parse_program(src).expect("parse");
        crate::nbvm::compile_program(&program).expect("compile")
    }

    /// A lazily loaded program decodes only the bodies that run, each the
    /// same ops the compiler made, all reading the one shared buffer.
    #[cfg(feature = "std")]
    #[test]
    fn lazy_bodies_fault_in_on_first_call() {
        let src = "function a() { return 1; } function b() { return a() + 2; } \
                   function c(x) { return x * 3; } function d(n) { var s = 0; \
                   for (var i = 0; i < n; i++) s += i; return s; } c(14)";
        let protos = compiled(src);
        assert!(protos.len() >= 5);
        let bytes = crate::artifact::SharedBytes::from(serialize(&protos));
        let lazy = deserialize_lazy(bytes.clone()).expect("lazy load");
        assert_eq!(lazy.len(), protos.len());
        for (l, p) in lazy.iter().zip(&protos) {
            assert!(!l.ops.is_loaded(), "{} decoded at load", l.name);
            assert_eq!(l.ops.len_hint(), p.ops.len());
            assert_eq!(
                (&l.name, l.n_regs, l.n_params),
                (&p.name, p.n_regs, p.n_params)
            );
            assert!(crate::artifact::SharedBytes::ptr_eq(
                l.ops.backing().expect("lazy"),
                &bytes
            ));
        }
        let before = lazy_body_faults();
        let mut realm = Realm::new();
        let (v, _) = crate::nbvm::run_program_capturing(&mut realm, &lazy, 0, &[]).expect("run");
        assert_eq!(realm.to_display_string(v), "42");
        let loaded: Vec<&str> = lazy
            .iter()
            .filter(|p| p.ops.is_loaded())
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(loaded.len(), 2, "only the body and `c` ran: {loaded:?}");
        assert!(loaded.contains(&"c"));
        assert_eq!(lazy_body_faults() - before, 2);
        // Each body decodes to exactly what was compiled.
        for (l, p) in lazy.iter().zip(&protos) {
            assert_eq!(
                alloc::format!("{:?}", *l.ops),
                alloc::format!("{:?}", *p.ops)
            );
        }
        // The eager decoder reads the same artifact to the same program.
        assert_eq!(serialize(&deserialize(&bytes).unwrap()), serialize(&lazy));
    }

    /// A lazy body that fails its (fault-time) verification runs as a throw,
    /// never as out-of-bounds code; a bad header is refused at load.
    #[test]
    fn a_corrupt_lazy_body_throws_instead_of_running() {
        let mut protos = compiled("function f(x) { return x + 1; } f(1)");
        let fid = protos.iter().position(|p| p.name == "f").expect("f");
        let bad_reg = protos[fid].n_regs as u16 + 7;
        protos[fid].ops.insert(0, Op::Return { src: bad_reg });
        let bytes = crate::artifact::SharedBytes::from(serialize(&protos));
        assert!(
            deserialize_verified(&bytes).is_err(),
            "the eager verifier refuses it"
        );
        let lazy = deserialize_lazy(bytes).expect("headers are fine");
        let mut realm = Realm::new();
        let r = crate::nbvm::run_program_capturing(&mut realm, &lazy, 0, &[]);
        assert!(r.is_err(), "the bad body must throw, not run");
        assert!(matches!(lazy[fid].ops[0], Op::ThrowTypeError { .. }));

        let mut p2 = compiled("1");
        p2[0].n_regs = MAX_FRAME_REGS + 1;
        let b2 = crate::artifact::SharedBytes::from(serialize(&p2));
        assert!(matches!(
            deserialize_lazy(b2),
            Err(DecodeError::Unverified(VerifyError::Header { .. }))
        ));
    }

    /// An artifact of an older writer (no body index) still loads, eagerly.
    #[test]
    fn flagless_artifacts_load_eagerly() {
        let protos = compiled("var t = 0; for (var i = 0; i < 5; i++) t += i; t");
        // Re-seal the payload without the body lengths: decode, re-encode by
        // hand without the index, seal with flags 0.
        let mut out = Out::new(ByteOrder::native());
        w_u32(protos.len() as u32, &mut out);
        for p in &protos {
            w_usize(p.n_regs, &mut out);
            w_usize(p.n_params, &mut out);
            w_usize(p.n_captures, &mut out);
            w_u8(0, &mut out);
            w_bool(p.is_async, &mut out);
            w_u8(0, &mut out);
            w_usize(p.length, &mut out);
            w_str(&p.name, &mut out);
            w_u32(p.ops.len() as u32, &mut out);
            for op in &p.ops {
                write_op(op, &mut out);
            }
            // The debug section (VERSION 6) is not part of the index.
            w_bytes(p.positions.bytes(), &mut out);
            assert!(p.origin.is_none());
            w_u8(0, &mut out);
        }
        let old = crate::artifact::seal(MAGIC, ByteOrder::native(), VERSION, 0, &out.buf);
        let eager = deserialize(&old).expect("flagless decodes");
        assert_eq!(serialize(&eager), serialize(&protos));
        let lazy = deserialize_lazy(old.into()).expect("falls back to eager");
        assert!(lazy.iter().all(|p| p.ops.is_loaded()));
        let mut realm = Realm::new();
        let (v, _) = crate::nbvm::run_program_capturing(&mut realm, &lazy, 0, &[]).expect("run");
        assert_eq!(realm.to_display_string(v), "10");
    }
}
