//! Numeric code quality for the generic tier (`ROADMAP.md` §2.1): a static
//! register **type inference** over the bytecode, inline type-specialized
//! arithmetic that uses it, and **loop register promotion** (keeping a numeric
//! loop's registers in SSE registers across iterations).
//!
//! # Type inference
//!
//! [`infer`] runs a forward dataflow analysis over a function's bytecode and
//! records, for every pc, what each register is known to hold on entry to that
//! op: nothing yet ([`T_BOT`]), a Number ([`T_NUM`]), a boolean ([`T_BOOL`]) or
//! anything ([`T_ANY`]). The facts are about *JavaScript semantics*, not about
//! the native code: `x * 3` is a Number whatever `x` is (a BigInt operand mixed
//! with a Number throws), `a | 0` likewise, `i < n` is a boolean, a numeric
//! constant is a Number. Because the interpreter and the compiled body run the
//! same ops on the same register file, the facts hold for an activation that
//! started in the interpreter and entered the native code mid-function (on-stack
//! replacement at a loop header): it reached that pc along real control flow
//! from the function's start, where every register is assumed [`T_ANY`]. A
//! `catch` entry is assumed [`T_ANY`] throughout. An op the analysis does not
//! model makes every register it names [`T_ANY`].
//!
//! An operand proven a Number needs no type guard, so arithmetic over proven
//! operands compiles to straight SSE code with no slow path at all.
//!
//! # Loop register promotion
//!
//! An innermost loop whose body is made only of ops this module emits (numeric
//! ops, moves, constants and branches) is a *region*: up to 14 of the
//! registers it names live in `xmm2..=xmm15` (raw `NanBox` bits; a non-number
//! simply rides along) from the loop header to every exit. The register file in
//! memory is brought up to date ("flushed") before every call and on every
//! exit, and the SSE registers are reloaded after every call (they are
//! caller-saved), so the interpreter, the runtime helpers and the collector
//! always see the true values; calls only happen on slow paths and in the
//! back-edge poll, so a loop that stays on its fast paths runs with no memory
//! traffic for its promoted registers.
//!
//! A call-free **loop nest** of such generic loops is one region too
//! ([`plan_nests`]): the outer loop's registers stay in their SSE registers
//! across the inner loops (a register live into an inner header holds its
//! register over that whole loop), the inner loops' entries and exits are
//! plain branches, and their back-edges poll like the outer one. An entry at
//! an inner header (on-stack replacement) loads the registers live there;
//! in a speculative nest so does the plain copy's inner back-edge, so a
//! leave for the copy inside an inner loop costs the rest of that inner
//! iteration, not of the whole outer one. A speculative nest may have an
//! integer version over the whole nest (`int32`): its int registers hold
//! their GPR or frame slot across the inner loops as the SSE registers do,
//! its inner back-edges poll and go back to their headers in that version,
//! and an entry at an inner header tries it first (`int32::int_inner_entry`).
//!
//! In a speculative region's fast version, the NaN check a guarded op makes
//! (an operand not proven a Number shows as a NaN result) is **merged** into
//! a later op's check when what it computes only flows on by arithmetic to
//! it ([`plan_defer`]). A NaN there is told apart out of line: when every
//! operand the merged ops did not prove is a Number, it is a Number's NaN
//! and the fast version goes on; else it leaves for the plain copy at the
//! start of that side-effect-free stretch, which runs it again exactly.
//!
//! A value the native code produces is bit-identical to the interpreter's
//! `NanBox`. For `+ - * /` and `sqrt` over Numbers that takes no NaN fix-up:
//! the canonical NaN is the hardware's default NaN, which an invalid
//! operation makes and an operand NaN (only ever the canonical one) carries
//! through unchanged. A sign-bit operation (negation, `Math.abs`) does
//! rewrite a NaN result to the canonical one.

use super::{GenericOp, Label, X64Assembler};
use crate::nanbox::NanBox;

mod ident;
mod int32;
pub(super) use int32::DEMOTE_BITS;

/// A region's demotion sites (`NumGen::demote_heads`): `(header, end,
/// region, (pc, register) per mask bit)`.
pub(crate) type DemoteRegion = (usize, usize, usize, Vec<(usize, u16)>);
use crate::nbvm::Op;
use alloc::vec;
use alloc::vec::Vec;

/// Nothing is known to reach this point yet (the analysis' initial state).
pub(super) const T_BOT: u8 = 0;
/// A Number (any `f64`, NaN included).
pub(super) const T_NUM: u8 = 1;
/// A boolean (`true`/`false`).
pub(super) const T_BOOL: u8 = 2;
/// Anything.
pub(super) const T_ANY: u8 = 3;

/// The largest `ops × registers` state table [`infer`] builds; a bigger function
/// gets no facts (every register [`T_ANY`]), which is always sound.
const MAX_STATE: usize = 1 << 22;

/// `is_number(bits) == (bits & QNAN) != QNAN`.
const QNAN: u64 = 0x7ffc_0000_0000_0000;
/// The x86 "integer indefinite" a `cvttsd2si` of NaN / ±∞ / out-of-range yields.
const INDEFINITE: u64 = 0x8000_0000_0000_0000;
/// The `f64` sign bit.
const SIGN: u64 = 0x8000_0000_0000_0000;
/// The back-edge poll countdown frame slot (`[rbp-24]`, see `compile_generic`).
const COUNTDOWN: i8 = -24;
/// The first SSE register promotion uses (`xmm0`/`xmm1` are scratch).
const FIRST_XMM: u8 = 2;
/// How many registers a region may promote (`xmm2..=xmm15`).
const MAX_PROMOTED: usize = 14;

/// x86 condition codes (the low nibble of `Jcc`/`SETcc`).
const CC_B: u8 = 0x2;
const CC_AE: u8 = 0x3;
const CC_E: u8 = 0x4;
const CC_NE: u8 = 0x5;
const CC_BE: u8 = 0x6;
const CC_A: u8 = 0x7;
const CC_P: u8 = 0xa;

/// GPR numbers used by the encoders.
const RAX: u8 = 0;
const RCX: u8 = 1;
const RDX: u8 = 2;

/// The inferred register types: the in-state of every pc.
pub(super) struct Types {
    n_regs: usize,
    /// `st[pc * n_regs + r]`; empty when the analysis was skipped.
    st: Vec<u8>,
}

impl Types {
    /// What register `r` holds on entry to op `pc`.
    pub(super) fn get(&self, pc: usize, r: u16) -> u8 {
        if self.st.is_empty() {
            return T_ANY;
        }
        self.st
            .get(pc * self.n_regs + r as usize)
            .copied()
            .unwrap_or(T_ANY)
    }
}

/// [`join`] of `row` with `cur`, element by element, into `row`; whether
/// anything changed. Every fact is one of [`T_BOT`] `0`, [`T_NUM`] `1`,
/// [`T_BOOL`] `2` and [`T_ANY`] `3` (or [`I_INT`] `1` in place of
/// `T_NUM`), whose join is their bitwise or: one pass the compiler
/// vectorizes, with no branch per register.
fn join_row(row: &mut [u8], cur: &[u8]) -> bool {
    let mut grew = 0u8;
    for (x, &c) in row.iter_mut().zip(cur) {
        debug_assert!(*x <= T_ANY && c <= T_ANY);
        grew |= c & !*x;
        *x |= c;
    }
    grew != 0
}

/// Whether the type inference joins its states by [`join_row`]
/// (`KATAAN_JIT_ORJOIN=0`: one register at a time). Read once.
fn or_join_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ORJOIN").is_none_or(|v| v != "0"))
}

fn join(a: u8, b: u8) -> u8 {
    if a == b || b == T_BOT {
        a
    } else if a == T_BOT {
        b
    } else {
        T_ANY
    }
}

/// Every register `op` names (read or written), from the verifier's own operand
/// enumeration.
fn op_regs(op: &Op) -> RegList {
    let out = core::cell::RefCell::new(RegList::default());
    crate::bytecode::op_for_each_reg(op, &|r| out.borrow_mut().push(r));
    out.into_inner()
}

/// [`op_regs`]' list: most ops name a few registers, kept inline (the
/// analyses ask for them per op, many times per compile); a longer list
/// (a call's arguments) goes to the heap.
#[derive(Default)]
pub(super) struct RegList {
    /// The first registers, while `more` is empty.
    buf: [u16; 6],
    /// How many of `buf` are in use.
    n: usize,
    /// Every register, once more than `buf` holds.
    more: Vec<u16>,
}

impl RegList {
    /// Appends `r`.
    fn push(&mut self, r: u16) {
        if self.more.is_empty() && self.n < self.buf.len() {
            self.buf[self.n] = r;
            self.n += 1;
        } else {
            if self.more.is_empty() {
                self.more.extend_from_slice(&self.buf[..self.n]);
            }
            self.more.push(r);
        }
    }
}

impl core::ops::Deref for RegList {
    type Target = [u16];
    fn deref(&self) -> &[u16] {
        if self.more.is_empty() {
            &self.buf[..self.n]
        } else {
            &self.more
        }
    }
}

/// [`RegList`]'s registers, by value.
pub(super) struct RegListIter {
    list: RegList,
    at: usize,
}

impl Iterator for RegListIter {
    type Item = u16;
    fn next(&mut self) -> Option<u16> {
        let r = self.list.get(self.at).copied();
        self.at += 1;
        r
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.list.len().saturating_sub(self.at);
        (n, Some(n))
    }
}

impl IntoIterator for RegList {
    type Item = u16;
    type IntoIter = RegListIter;
    fn into_iter(self) -> RegListIter {
        RegListIter { list: self, at: 0 }
    }
}

/// Applies `op`'s effect on register types to `s`.
pub(super) fn transfer(op: &Op, s: &mut [u8]) {
    use crate::nbvm::{VB_BIT_AND, VB_LOOSE_EQ, VB_LOOSE_NEQ, VB_SHR, VB_USHR};
    let t = |s: &[u8], r: u16| s.get(r as usize).copied().unwrap_or(T_ANY);
    // `num_if(c)`: a Number when `c`, else anything.
    let num_if = |c: bool| if c { T_NUM } else { T_ANY };
    let (dst, v) = match op {
        Op::LoadConst { dst, value } => {
            let v = if value.is_number() {
                T_NUM
            } else if value.as_boolean().is_some() {
                T_BOOL
            } else {
                T_ANY
            };
            (*dst, v)
        }
        Op::Move { dst, src } => (*dst, t(s, *src)),
        // ToNumeric(x) <op> ToNumeric(y): a Number unless both are BigInts (a
        // BigInt mixed with a Number throws).
        Op::Sub { dst, a, b }
        | Op::Mul { dst, a, b }
        | Op::Div { dst, a, b }
        | Op::Mod { dst, a, b } => (*dst, num_if(t(s, *a) == T_NUM || t(s, *b) == T_NUM)),
        Op::ValueBin { dst, op, a, b } => {
            let v = match *op {
                // `>>>` has no BigInt form: a Number or a throw.
                VB_USHR => T_NUM,
                VB_LOOSE_EQ | VB_LOOSE_NEQ => T_BOOL,
                o if (VB_BIT_AND..=VB_SHR).contains(&o) || o == 0 => {
                    num_if(t(s, *a) == T_NUM || t(s, *b) == T_NUM)
                }
                _ => T_ANY,
            };
            (*dst, v)
        }
        // `+` is a Number only over two Numbers (a string operand concatenates).
        Op::Add { dst, a, b } | Op::AddValue { dst, a, b } => {
            (*dst, num_if(t(s, *a) == T_NUM && t(s, *b) == T_NUM))
        }
        // A switch's case pick is a Number (an index, or -1).
        Op::SwitchStr { dst, .. } | Op::SwitchNum { dst, .. } => (*dst, T_NUM),
        // (`in` and `instanceof` give a boolean, or throw; so does a loose
        // equality with a string literal.)
        Op::StrEqConst { dst, .. }
        | Op::Lt { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::Relational { dst, .. }
        | Op::PlainPrims { dst, .. } => (*dst, T_BOOL),
        Op::Compare { dst, op, .. } => (*dst, if *op <= 3 { T_BOOL } else { T_ANY }),
        Op::ToNumeric { dst, src } | Op::Step { dst, src, .. } => {
            (*dst, num_if(t(s, *src) == T_NUM))
        }
        Op::Neg { dst, a } | Op::BitNot { dst, a } => (*dst, num_if(t(s, *a) == T_NUM)),
        // `ToPropertyKey` of a computed key: a primitive is the key as it
        // is (an object's is a string or a symbol); its source is only read.
        Op::ToKey { dst, src } => {
            let v = t(s, *src);
            (*dst, if v == T_NUM || v == T_BOOL { v } else { T_ANY })
        }
        // A step writes only booleans to `done` (or leaves it as it was).
        Op::IterNext {
            dst, done, iter, ..
        } => {
            let d = if t(s, *done) == T_BOOL { T_BOOL } else { T_ANY };
            for r in [*dst, *iter] {
                if let Some(x) = s.get_mut(r as usize) {
                    *x = T_ANY;
                }
            }
            (*done, d)
        }
        // Ops that write their `dst` only.
        Op::GetProp { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::GetElem { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::CallNative { dst, .. }
        | Op::Call { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallWithMethod { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::TypeOf { dst, .. } => (*dst, T_ANY),
        // Ops that write no register (a `PushHandler`'s register is bound at its
        // catch entry, which the analysis assumes holds anything).
        // An inlined call's guard: a boolean, and the callee's captures.
        Op::InlineGuard {
            dst, caps, n_caps, ..
        } => {
            for i in 0..*n_caps {
                if let Some(x) = s.get_mut(caps.wrapping_add(i) as usize) {
                    *x = T_ANY;
                }
            }
            (*dst, T_BOOL)
        }
        Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::SetElem { .. }
        | Op::StoreGlobal { .. }
        | Op::InitProp { .. }
        | Op::InitGlobal { .. }
        | Op::CheckTdz { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::PushHandler { .. }
        | Op::PopHandler
        | Op::InlineLeave
        | Op::Jump { .. }
        | Op::JumpIfFalse { .. }
        | Op::Return { .. }
        | Op::Throw { .. } => return,
        _ => {
            for r in op_regs(op) {
                if let Some(x) = s.get_mut(r as usize) {
                    *x = T_ANY;
                }
            }
            return;
        }
    };
    if let Some(x) = s.get_mut(dst as usize) {
        *x = v;
    }
}

/// The successor pcs of op `pc` (a catch entry is seeded separately).
fn successors(op: &Op, pc: usize, out: &mut Vec<usize>) {
    out.clear();
    match op {
        Op::Jump { target } => out.push(*target),
        Op::JumpIfFalse { target, .. } => {
            out.push(pc + 1);
            out.push(*target);
        }
        Op::Return { .. }
        | Op::Throw { .. }
        | Op::ThrowTypeError { .. }
        | Op::ThrowReferenceError { .. } => {}
        _ => out.push(pc + 1),
    }
}

/// The integrality facts ([`infer_integral`]): a register is [`I_INT`] at a
/// pc when it surely holds a Number whose value has no fractional part (an
/// integer, `-0`, NaN or ±∞), [`T_ANY`] otherwise.
pub(super) const I_INT: u8 = 1;

/// Calls `f` with every register `op` may write (as [`transfer`] models
/// them: an op it does not list may write any register it names).
fn for_each_write(op: &Op, f: &mut dyn FnMut(u16)) {
    match op {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::Add { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::Lt { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::PlainPrims { dst, .. }
        | Op::Compare { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::Step { dst, .. }
        | Op::Neg { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::GetElem { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::CallNative { dst, .. }
        | Op::Call { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallWithMethod { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::ToKey { dst, .. }
        | Op::TypeOf { dst, .. } => f(*dst),
        Op::IterNext {
            dst, done, iter, ..
        } => {
            f(*dst);
            f(*done);
            f(*iter);
        }
        Op::InlineGuard {
            dst, caps, n_caps, ..
        } => {
            f(*dst);
            for i in 0..*n_caps {
                f(caps.wrapping_add(i));
            }
        }
        Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::SetElem { .. }
        | Op::StoreGlobal { .. }
        | Op::InitProp { .. }
        | Op::InitGlobal { .. }
        | Op::CheckTdz { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::PushHandler { .. }
        | Op::PopHandler
        | Op::InlineLeave
        | Op::Jump { .. }
        | Op::JumpIfFalse { .. }
        | Op::Return { .. }
        | Op::Throw { .. } => {}
        _ => {
            for r in op_regs(op) {
                f(r);
            }
        }
    }
}

/// Infers the register types of `ops` (see the module docs).
pub(super) fn infer(ops: &[Op], n_regs: usize) -> Types {
    infer_with(ops, n_regs, &transfer)
}

/// The integrality facts of `ops` ([`I_INT`]), for the registers that may
/// reach an element read's or write's index (the only consumers): those
/// indices, and the operands of the ops below that write a tracked register.
pub(super) struct Ints {
    /// Per register: its column, or `u32::MAX` (untracked: [`T_ANY`]).
    col: Vec<u32>,
    facts: Types,
}

impl Ints {
    /// The fact of register `r` on entry to op `pc`.
    pub(super) fn get(&self, pc: usize, r: u16) -> u8 {
        match self.col.get(r as usize) {
            Some(&c) if c != u32::MAX => self.facts.get(pc, c as u16),
            _ => T_ANY,
        }
    }
}

/// Infers [`Ints`]: an integral constant, a copy, `+` / `-` / `*` / `%` /
/// unary `-` / `++` / `--` over integral Numbers (whose result is an
/// integer, or NaN / ±∞ past the exact range), and a bitwise op with an
/// integral operand (a Number, so no BigInt result: mixing one in throws)
/// are integral; anything else written is not.
pub(super) fn infer_integral(ops: &[Op], n_regs: usize) -> Ints {
    use crate::nbvm::{VB_BIT_AND, VB_USHR};
    // The int-producing ops' operands: (dst, operands).
    let feeds = |op: &Op| -> Option<(u16, [Option<u16>; 2])> {
        match *op {
            Op::Move { dst, src }
            | Op::ToNumeric { dst, src }
            | Op::Step { dst, src, .. }
            | Op::Neg { dst, a: src } => Some((dst, [Some(src), None])),
            Op::Add { dst, a, b }
            | Op::AddValue { dst, a, b }
            | Op::Sub { dst, a, b }
            | Op::Mul { dst, a, b }
            | Op::Mod { dst, a, b } => Some((dst, [Some(a), Some(b)])),
            Op::ValueBin { dst, op, a, b } if (VB_BIT_AND..=VB_USHR).contains(&op) => {
                Some((dst, [Some(a), Some(b)]))
            }
            _ => None,
        }
    };
    let mut col = vec![u32::MAX; n_regs];
    let mut k = 0u32;
    let track = |r: u16, col: &mut Vec<u32>, k: &mut u32| -> bool {
        match col.get_mut(r as usize) {
            Some(c) if *c == u32::MAX => {
                *c = *k;
                *k += 1;
                true
            }
            _ => false,
        }
    };
    for op in ops {
        if let Op::GetKey { key, .. } | Op::SetKey { key, .. } | Op::SetKeyStrict { key, .. } = op {
            track(*key, &mut col, &mut k);
        }
    }
    let mut changed = k > 0;
    while changed {
        changed = false;
        for op in ops {
            if let Some((d, srcs)) = feeds(op)
                && col.get(d as usize).is_some_and(|&c| c != u32::MAX)
            {
                for r in srcs.into_iter().flatten() {
                    changed |= track(r, &mut col, &mut k);
                }
            }
        }
    }
    if k == 0 {
        return Ints {
            col,
            facts: Types {
                n_regs: 0,
                st: Vec::new(),
            },
        };
    }
    let c = |r: u16| {
        col.get(r as usize)
            .copied()
            .filter(|&c| c != u32::MAX)
            .map(|c| c as usize)
    };
    let step = |op: &Op, s: &mut [u8]| {
        let t = |s: &[u8], r: u16| c(r).map_or(T_ANY, |i| s[i]);
        let int_if = |b: bool| if b { I_INT } else { T_ANY };
        let v = match op {
            Op::LoadConst { value, .. } => Some(int_if(
                value
                    .as_number()
                    .is_some_and(|n| n.is_nan() || n == n.trunc()),
            )),
            Op::Move { src, .. } => Some(t(s, *src)),
            Op::ValueBin { op: vop, a, b, .. } if (VB_BIT_AND..=VB_USHR).contains(vop) => Some(
                int_if(*vop == VB_USHR || t(s, *a) == I_INT || t(s, *b) == I_INT),
            ),
            _ => match feeds(op) {
                Some((_, [Some(a), Some(b)])) => Some(int_if(t(s, a) == I_INT && t(s, b) == I_INT)),
                Some((_, [Some(a), None])) => Some(int_if(t(s, a) == I_INT)),
                _ => None,
            },
        };
        let dst = match op {
            Op::LoadConst { dst, .. } => Some(*dst),
            _ => feeds(op).map(|f| f.0),
        };
        match (dst, v) {
            (Some(d), Some(v)) => {
                if let Some(i) = c(d) {
                    s[i] = v;
                }
            }
            _ => for_each_write(op, &mut |r| {
                if let Some(i) = c(r) {
                    s[i] = T_ANY;
                }
            }),
        }
    };
    let facts = infer_with(ops, k as usize, &step);
    Ints { col, facts }
}

/// The forward analysis [`infer`] and [`infer_integral`] run, over the
/// `transfer` function of their lattice ([`T_BOT`] below every fact,
/// [`T_ANY`] above).
fn infer_with(ops: &[Op], n_regs: usize, transfer: &dyn Fn(&Op, &mut [u8])) -> Types {
    let n = ops.len();
    if n == 0 || n_regs == 0 || (n + 1).saturating_mul(n_regs) > MAX_STATE {
        return Types {
            n_regs,
            st: Vec::new(),
        };
    }
    let mut st = vec![T_BOT; (n + 1) * n_regs];
    let mut queued = vec![false; n + 1];
    let mut work: Vec<usize> = Vec::new();
    let seed = |st: &mut [u8], pc: usize, work: &mut Vec<usize>, queued: &mut [bool]| {
        if pc < n {
            st[pc * n_regs..(pc + 1) * n_regs].fill(T_ANY);
            if !queued[pc] {
                queued[pc] = true;
                work.push(pc);
            }
        }
    };
    seed(&mut st, 0, &mut work, &mut queued);
    for op in ops {
        if let Op::PushHandler { target, .. } = op {
            seed(&mut st, *target, &mut work, &mut queued);
        }
    }
    let mut cur = vec![T_BOT; n_regs];
    let mut succ = Vec::with_capacity(2);
    let or_join = or_join_enabled();
    while let Some(pc) = work.pop() {
        queued[pc] = false;
        cur.copy_from_slice(&st[pc * n_regs..(pc + 1) * n_regs]);
        transfer(&ops[pc], &mut cur);
        successors(&ops[pc], pc, &mut succ);
        for &s in &succ {
            if s >= n {
                continue;
            }
            let row = &mut st[s * n_regs..(s + 1) * n_regs];
            let changed = if or_join {
                join_row(row, &cur)
            } else {
                let mut changed = false;
                for (x, &c) in row.iter_mut().zip(cur.iter()) {
                    let j = join(*x, c);
                    if j != *x {
                        *x = j;
                        changed = true;
                    }
                }
                changed
            };
            if changed && !queued[s] {
                queued[s] = true;
                work.push(s);
            }
        }
    }
    Types { n_regs, st }
}

/// One promoted register of a region: register `reg` lives in `xmm` at pcs
/// `start..=end` (the whole region for a loop-carried register, else its live
/// interval within the body).
struct Slot {
    reg: u16,
    xmm: u8,
    start: usize,
    end: usize,
    /// Live on entry to the header: loaded there.
    carried: bool,
    /// Written by some op of the region (only such a slot is ever stored back).
    dirty: bool,
}

/// A **carried field** of a speculative region ([`plan_carried_fields`]):
/// the property read at `read` yields, from the second iteration of a fast
/// version's run on, the value the store at `store` stored last, which
/// register `src` still holds: the read's value is copied from it.
#[derive(Clone, Copy, Debug)]
struct FCarry {
    read: usize,
    store: usize,
    src: u16,
    /// Its native frame slot ([`NumGen::fcarry_disp`]): nonzero when the
    /// store has run since the fast version was entered.
    flag: u32,
}

/// A **run-proved guard** of a speculative region ([`plan_run_proofs`]):
/// the monomorphic method or accessor guard at `guard`, once it has hit in
/// a run of the fast version, identifies the same callee for the rest of
/// that run, which is then a copy of the one it found.
#[derive(Clone, Copy, Debug)]
struct GProof {
    guard: usize,
    /// Its native frame slot ([`NumGen::gproof_disp`]): the callee value
    /// the guard identified in this run of the fast version, or `0`.
    slot: u32,
}

/// A **run-proved property site** of a speculative region
/// ([`plan_site_proofs`]): the property read or in-place write at `site`,
/// once its receiver checks have passed in a run of the fast version, finds
/// the same object of the same layout (and, for a write, flags) for the rest
/// of that run.
#[derive(Clone, Copy, Debug)]
struct PProof {
    site: usize,
    /// Its native frame slot ([`NumGen::pproof_disp`]): the receiver's heap
    /// slot address the site's checks passed on in this run of the fast
    /// version, or `0`.
    slot: u32,
}

/// A **run-proved op** of a speculative region ([`plan_op_proofs`]): the
/// `Op::SuperCtor` / `Op::InitFields` at `op`, once its site's identity memo
/// has hit on an operand value in a run of the fast version, hits again on
/// that value for the rest of the run; the element store at `op`, once the
/// write barrier had nothing to do for a store into a container whatever
/// the value, has nothing to do for one into that container for the rest
/// of the run.
#[derive(Clone, Copy, Debug)]
struct IProof {
    op: usize,
    /// Its native frame slot ([`NumGen::iproof_disp`]): the operand's bits
    /// the memo hit on (the container's heap slot address) in this run of
    /// the fast version, or `u64::MAX`.
    slot: u32,
}

/// A **run-proved answer** of a speculative region ([`plan_answer_proofs`]):
/// the property read at `op` that found its key on no object of the
/// receiver's chain (through its site's chain cache), or the `key in obj`
/// at `op`, gives the same answer for the rest of a run of the fast version
/// once it has given one.
#[derive(Clone, Copy, Debug)]
struct AProof {
    op: usize,
    /// Its native frame slot ([`NumGen::aproof_disp`]): the answer's bits
    /// (`undefined`, or a boolean) in this run of the fast version, or `0`
    /// (no answer's bits).
    slot: u32,
}

/// A promoted loop: bytecode pcs `head..=end` (`end` the unconditional back-edge
/// `Jump` to `head`) and its promoted registers.
struct Region {
    /// Its leave arms ([`iter_arms`]), each of which must be a guard diamond
    /// of its speculative version's ([`Region::cold`]), else the loop is no
    /// region (`NumGen::new`).
    leave_arms: Vec<(usize, usize, usize)>,
    /// Whether its fast version's destructurings' iteration checks run
    /// once per entry instead of per statement ([`iter_check_hoistable`]).
    iter_hoist: bool,
    /// Its integer version is a speculative region's ([`NumGen::emit_spec_int_op`]).
    spec_int: bool,
    /// An element loop's other integer version (`int32::elems`), for when
    /// it has no speculative version after all.
    alt_int: Option<int32::IntPlan>,
    /// The guard diamonds its integer version was planned with
    /// ([`cold_arms`]): its guard diamonds must be these.
    arms: Vec<(usize, usize, usize)>,
    head: usize,
    end: usize,
    slots: Vec<Slot>,
    /// Bound just past the header's loads: where in-region branches to the
    /// header go.
    inner: Option<Label>,
    /// The region's integer version ([`int32`]), if planned.
    int: Option<int32::IntPlan>,
    /// Whether it contains ops the generic emitter emits
    /// ([`generic_region_op`]).
    generic: bool,
    /// The registers live on entry to the header (planned for a `generic`
    /// region only).
    live_head: Vec<u16>,
    /// Its speculative double version, if planned ([`plan_spec`]).
    spec: Option<Spec>,
    /// The property reads the speculative version replaces by a copy of the
    /// register already holding the value ([`plan_reuse`]): `(pc, src)`.
    reuse: Vec<(usize, u16)>,
    /// A loop nest's inner back-edges, as `(header, back-edge)` ([`plan_nests`]).
    loops: Vec<(usize, usize)>,
    /// Per inner header of a generic nest: the registers live on entry to
    /// it (its entry from the plain copy, [`NumGen::emit_inner_entries`]).
    live_inner: Vec<(usize, Vec<u16>)>,
    /// The speculative version's merged NaN checks ([`plan_defer`]).
    defer: DeferPlan,
    /// The speculative version's **hoisted typed-array views**
    /// ([`plan_views`]): `(register, first of its frame slots, where its
    /// entry check finds the value)`.
    views: Vec<(u16, u32, ViewSrc)>,
    /// The speculative version's **hoisted arrays** ([`plain_views_ok`]):
    /// `(register, first of its five frame slots, where its entry check
    /// finds the value)`, see [`ArraySlots`].
    aviews: Vec<(u16, u32, ViewSrc)>,
    /// The region's **guard diamonds** ([`guard_diamonds`]), as `(test,
    /// fallback, join)`: in the speculative version's fast version the
    /// guard's test (`test`, a `JumpIfFalse`) emits nothing and the
    /// fallback arm `fallback..join` is not there at all.
    cold: Vec<(usize, usize, usize)>,
    /// The **carried bindings** ([`plan_carried_globals`]): `(name, the
    /// register its one `StoreGlobal` stores, a `LoadGlobal` of it)`.
    gcarry: Vec<(alloc::string::String, u16, usize)>,
    /// The **carried fields** ([`plan_carried_fields`]).
    fcarry: Vec<FCarry>,
    /// The run-proved guards ([`plan_run_proofs`]).
    gproof: Vec<GProof>,
    /// The run-proved property sites ([`plan_site_proofs`]).
    pproof: Vec<PProof>,
    /// The run-proved ops ([`plan_op_proofs`]).
    iproof: Vec<IProof>,
    /// The run-proved answers ([`plan_answer_proofs`]).
    aproof: Vec<AProof>,
    /// The receivers whose `RequireObjectCoercible` checks its fast
    /// versions make once, on entry ([`roc_entry_regs`]).
    roc_entry: Vec<u16>,
    /// Whether no op of a fast version of it (outside the fallback arms)
    /// changes the shape of an object it did not just allocate
    /// ([`shape_quiet`]): what a compiled `for-in`'s run proofs need
    /// ([`NumGen::forin_run_proof`]).
    quiet: bool,
    /// The **entry-hoisted global reads** ([`plan_hoisted_globals`]): the
    /// `LoadGlobal`s its fast version leaves out, their registers loaded
    /// from the bindings on every entry into it ([`NumGen::hoist_views`]).
    ghoist: Vec<usize>,
    /// For a body that branches inside itself: the registers live on entry
    /// to each of its ops (`live_words` words per pc from `head`), which
    /// [`Region::defined`] reads; empty otherwise.
    live: Vec<u64>,
    live_words: usize,
    /// The speculative version's **numeric element reads**
    /// ([`plan_num_reads`]): the element reads whose value its fast versions
    /// take as a Number, every path of the read that may find another
    /// value leaving for the plain copy.
    num_reads: Vec<usize>,
    /// The loops' invariant prefixes ([`plan_licm`]), for its integer
    /// version (kept by `NumGen::new` for a speculative one).
    licm: Vec<Licm>,
    /// Its integer version's **row fills**: per inner loop `(header, end)`
    /// of a nest, the hoisted arrays ([`Region::aviews`]) of registers the
    /// region writes but that loop does not, which the loop reads: on every
    /// entry into the loop (falling into its header), the array the
    /// register holds becomes the hoisted one (`NumGen::irow_fill`), so
    /// every access of it in the loop is the inline one.
    fills: Vec<(usize, usize, Vec<u16>)>,
}

impl Region {
    /// Whether `pc` lies in a guard diamond's fallback arm ([`Region::cold`]).
    fn is_cold(&self, pc: usize) -> bool {
        self.cold.iter().any(|&(_, f, e)| f <= pc && pc < e)
    }

    /// Whether register `r` is live on entry to region op `pc` (`true`
    /// when not recorded).
    fn live_at(&self, pc: usize, r: u16) -> bool {
        if self.live_words == 0 || pc < self.head {
            return true;
        }
        let w = (pc - self.head) * self.live_words + r as usize / 64;
        self.live.get(w).is_none_or(|w| w & (1u64 << (r % 64)) != 0)
    }

    /// Whether slot `s`'s SSE register holds register `s.reg`'s value at op
    /// `pc` (whose own write is still to come) on every path there, so that
    /// storing it writes the register file a true value. A loop-carried
    /// slot is loaded at the region's entry. A temporary's interval runs
    /// from its first mention (a write, else the register would be live
    /// at the header) to its last, in pc order, which in a body that only
    /// branches forward (the back-edge aside) every path takes; but past a
    /// join a temporary one arm wrote and the other has not yet (`t = c ?
    /// x : y`, left in the second arm before its write) holds whatever
    /// that SSE register last held, maybe a heap handle since freed. Such a
    /// register is dead there (each path writes it before reading it), so
    /// it is stored only where it is live: on entry to `pc`, or to `to`,
    /// where a leave at `pc` resumes (a merged-check stretch's start,
    /// whose live registers no op of the stretch writes).
    fn defined(&self, s: &Slot, pc: usize, to: usize) -> bool {
        s.carried
            || (s.start < pc && (self.live_at(pc, s.reg) || (to != pc && self.live_at(to, s.reg))))
    }
}

/// Region `r`'s **guard diamonds**: a call whose arguments the compiler
/// guarded (`Op::PlainPrims`: every argument a primitive other than a
/// String, so evaluating them runs no code, and a `Math` function may be
/// called inline) has two arms ???
///
/// ```text
/// g     PlainPrims t, args
/// g+1   JumpIfFalse t -> F
///       the fast arm (the call with its arguments in place)
/// F-1   Jump E
/// F     the fallback arm (the method read, the arguments, a real call)
/// E     (the join)
/// ```
///
/// ??? as `(g + 1, F, E)`, where nothing but the test branches into
/// `F..E` and no entry lies there. A speculative version's fast version
/// keeps only the fast arm: its `PlainPrims` leaves for the plain copy
/// when the test would fail (`jit::compile_generic`), so the test needs no
/// code and the fallback arm, never reached, need not be there ??? nor does
/// its call keep the loop from having a fast version.
///
/// An inlined call (`super::inline`) has the same shape: its guard
/// (`Op::InlineGuard`), whose test is `g + 1`, the inlined body as the fast
/// arm, the call op itself as the fallback arm (a polymorphic site's last
/// way's guard; the earlier ways' misses branch to the next way's guard,
/// an ordinary in-body branch). In the fast version the guard's miss
/// leaves for the plain copy at the guard (`jit::compile_generic`), which
/// identifies the callee again and makes the call: the inlined body's ops
/// are the fast version's own, and its activation, pending from the guard
/// to its `InlineLeave`, is never materialized there (no Rust code runs in
/// a fast version; a leave inside the body resumes in the copy with the
/// activation still pending, which the copy's first call materializes).
fn guard_diamonds(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    entries: &[usize],
    catches: &[usize],
) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    for g in r.head..r.end {
        let (Some(guard), Some(&GenericOp::JumpIfFalse { cond, target: f })) =
            (ops.get(g), ops.get(g + 1))
        else {
            continue;
        };
        let iter = bytecode.get(g).and_then(|bc| iter_guard(guard, bc));
        let dst = match *guard {
            // A destructuring's iteration check (`iter_arms`).
            _ if iter.is_some() => iter.unwrap_or(u16::MAX),
            GenericOp::PlainPrims { dst, .. } => dst,
            // An inlined call's (last) guard: its fallback arm is the call
            // op alone. (Not a `super(…)`'s, whose guard allocates; nor a
            // `new`'s, unless `KATAAN_JIT_SPECALLOC` lets a fast version
            // allocate: a monomorphic `new`'s guard either makes `this`
            // or misses having changed nothing — `call_seq::
            // emit_inline_new_this` — so its miss may leave for the copy.)
            GenericOp::InlineGuard {
                dst, call, poly, ..
            } if call as usize == f
                && match ops.get(f) {
                    Some(GenericOp::Construct { .. }) => poly == 0 && specalloc_enabled(),
                    // (An inlined `super(…)`'s call op, `SA_CALL`.)
                    Some(GenericOp::Interp { .. }) => {
                        poly == 0
                            && specalloc_enabled()
                            && matches!(bytecode.get(f), Some(Op::SuperCallArgs { .. }))
                    }
                    _ => true,
                } =>
            {
                dst
            }
            _ => continue,
        };
        if cond != dst || f <= g + 2 || f > r.end {
            continue;
        }
        let Some(&GenericOp::Jump { target: e }) = ops.get(f - 1) else {
            continue;
        };
        if e <= f || e > r.end {
            continue;
        }
        // Only the test reaches the fallback arm (a branch inside it stays
        // inside it, its own business), and no entry lies there.
        let reached_only_by_test = ops.iter().enumerate().all(|(pc, op)| match *op {
            GenericOp::Jump { target: t } | GenericOp::JumpIfFalse { target: t, .. }
                if (f..e).contains(&t) =>
            {
                pc == g + 1 || ((f..e).contains(&pc) && t > pc)
            }
            // (A leave arm's own handler: pushed in it, its entry in it.)
            GenericOp::PushHandler { target: t, .. } => {
                !(f..e).contains(&t) || (iter.is_some() && (f..e).contains(&pc))
            }
            _ => true,
        });
        // And nothing in it branches out of it but to the join.
        let stays = ops[f..e].iter().all(|op| match *op {
            GenericOp::Jump { target: t } | GenericOp::JumpIfFalse { target: t, .. } => {
                t > f && t <= e
            }
            GenericOp::PushHandler { target: t, .. } => iter.is_some() && t > f && t < e,
            _ => true,
        });
        if reached_only_by_test
            && stays
            && !entries.iter().any(|x| (f..e).contains(x))
            && (iter.is_some() || !catches.iter().any(|x| (f..e).contains(x)))
        {
            out.push((g + 1, f, e));
        }
    }
    out
}

/// A speculative version's **merged NaN checks** ([`plan_defer`]): a guarded
/// arithmetic op whose result (and whose unproven operands) only flow, by
/// arithmetic, into another op's NaN check before anything observes them
/// leaves its own check out — a NaN-boxed operand makes a NaN, which every
/// SSE operation carries on, so the later check sees it. That check then
/// stands for both ([`Cover`]): a NaN there is a NaN of Numbers when every
/// operand it and the merged ops did not prove is a Number (the fast
/// version then goes on, as their own checks would have: a NaN of Numbers
/// is the canonical NaN); else something upstream was not a Number, and it leaves
/// for the plain copy at the start of the side-effect-free stretch it lies
/// in, which runs it all again exactly, as does every other leave from
/// inside the stretch.
#[derive(Default)]
struct DeferPlan {
    /// The region pcs whose NaN check is left out ([`DEFER_SKIP`]) or
    /// stands for others ([`DEFER_COVER`]), ascending.
    kind: Vec<(usize, u8)>,
    /// `(first, last, start)`: a leave of op `first..=last` goes to op
    /// `start` of the plain copy.
    spans: Vec<(usize, usize, usize)>,
    /// `(pc, register, xmm)`: before arithmetic op `pc`, store the register
    /// (live on entry to a stretch, its SSE register handed on there).
    saves: Vec<(usize, u16, u8)>,
    /// The checks that stand for others ([`DEFER_COVER`]), ascending.
    covers: Vec<Cover>,
}

/// A check that stands for merged ones ([`DeferPlan`]): what its stub
/// ([`StubKind::DeferNan`]) looks at when the op's result is a NaN.
struct Cover {
    pc: usize,
    /// The merged ops' operands not proven Numbers, each still where it was
    /// when its op read it: when they all are Numbers (as are the op's
    /// own), the NaN is a Number's.
    roots: Vec<u16>,
}

/// [`DeferPlan`]: the op's NaN check is left out.
const DEFER_SKIP: u8 = 1;
/// [`DeferPlan`]: the op's check stands for others ([`Cover`]).
const DEFER_COVER: u8 = 2;

/// A region's **speculative** double version: arithmetic whose operands are
/// not Numbers does not run its slow path in the region but leaves it — all
/// promoted registers flushed — for the op's own pc in a plain copy of the
/// loop body (emitted by the generic emitter, `compile_generic`), which runs
/// the op exactly as the interpreter would and loops back through the
/// region's entry. Every arithmetic result in the region is therefore a
/// Number, so the ops that consume it need no type guard. Loop-carried
/// registers the region assumes are Numbers are checked once at its entry
/// (else the copy runs the iteration).
///
/// Every other slow path that would run Rust code leaves for the copy the
/// same way (the numeric ones by [`NumGen::stub`], the generic emitter's
/// through [`NumGen::spec_bail`], a global binding's validation after it has
/// validated), as do a property add and a compiled-in layout's mismatch: the
/// fast version makes no call from the header to the back-edge, which lets
/// the receiver cache carry what one site proved to the next sites of the
/// iteration (`recv_cache::plan`).
struct Spec {
    /// The in-state register types of each region pc (`(pc - head) * n_regs
    /// + r`), under the speculation.
    types: Vec<u8>,
    /// The registers checked to be Numbers at the region's entry.
    checks: Vec<u16>,
    /// The **field facts** the fast version relies on, as `(mask address,
    /// slots)`: a property read whose layout is compiled in (which the fast
    /// version proves, or leaves) from a slot that layout records as
    /// Number-only (`Shape::may_be_non_number`) yields a Number, with no
    /// type check. A record changes only in Rust code (`jit::fieldrep`),
    /// which the fast version never runs: every entry into it (the
    /// region's, a back-edge poll's after its call, an inner header's)
    /// checks that the slots are still Number-only, else the plain copy
    /// runs (`spec_globals_ready`).
    fields: Vec<(u64, u64)>,
}

/// The helper entry points and frame facts the emitter calls into.
pub(super) struct NumEnv {
    pub(super) n_regs: usize,
    pub(super) bytecode: *const Op,
    pub(super) bytecode_len: usize,
    pub(super) add: u64,
    pub(super) arith: u64,
    pub(super) value_bin: u64,
    pub(super) lt: u64,
    /// `jit_helper_str_compare`, or `0` when `Op::Compare` runs the
    /// interpreter's op straight away (`KATAAN_JIT_STRCMP=0`).
    pub(super) str_compare: u64,
    pub(super) strict_eq: u64,
    pub(super) truthy: u64,
    pub(super) exec_op: u64,
    pub(super) backedge: u64,
    pub(super) global_ref: u64,
    /// `jit_helper_global_mirror` (`StubKind::Mirror`).
    pub(super) global_mirror: u64,
    pub(super) math1: u64,
    /// `jit_helper_site_fill` (an entry-proved `Math` call's chain-cache
    /// miss: [`NumGen::math_entry_checks`]).
    pub(super) site_fill: u64,
    /// `jit_helper_math_memo` (an entry-proved `Math` call's proof, kept
    /// across activations: [`NumGen::math_entry_checks`]).
    pub(super) math_memo: u64,
    /// The body's persistent global binding cache (`super::global_persist`).
    pub(super) persist: u64,
    /// The header pcs of the loops to give no speculative version (an
    /// earlier body's kept leaving it: [`SPEC_LEAVE_LIMIT`]).
    pub(super) no_spec: Vec<usize>,
    /// The first register no call fills (past the parameters, the
    /// captures and `this`: `ident`).
    pub(super) first_local: usize,
    /// The pcs of ops an earlier body's integer versions found results of
    /// no int32 (`int32::plan`'s `demote`).
    pub(super) demote: Vec<(usize, u16)>,
    /// `Ctx`-relative offset of the realm pointer (the inline heap reads').
    pub(super) realm: i32,
    /// The call sequence's layout (the back-edge poll's inline test).
    pub(super) layout: super::CallLayout,
    /// The heap layout (the integer version's element reads' walks).
    pub(super) heap: super::JitLayout,
    /// Per pc: for a `GetProp` whose layout is compiled in, and which that
    /// layout had as a Number-only slot when compiled, the address of the
    /// layout's may-be-non-Number mask and the slot (see [`Spec::fields`]).
    pub(super) fields: Vec<Option<(u64, u32)>>,
    /// Per pc: an allocating op (`allocating_region_op`) whose generic
    /// emission has a fast path that makes no call, and whose every other
    /// path the emitter turns into a leave for the plain copy in a fast
    /// version (`KATAAN_JIT_SPECALLOC`): it does not keep its loop from
    /// having a speculative version ([`region_call_in`]). Empty: none.
    pub(super) alloc_inline: Vec<u8>,
}

/// [`NumEnv::alloc_inline`] at `pc`.
fn sa_at(sa: &[u8], pc: usize) -> u8 {
    sa.get(pc).copied().unwrap_or(0)
}

/// [`NumEnv::alloc_inline`]: the op's fast path makes no call.
pub(super) const SA_INLINE: u8 = 1;
/// [`NumEnv::alloc_inline`]: the op is a call (an inlined `super(…)`'s
/// fallback arm), and a region op.
pub(super) const SA_CALL: u8 = 2;
/// [`NumEnv::alloc_inline`]: a compiled `for-in`'s key read or liveness
/// check (`super::forin::region_flags`), a region op whose fast path makes
/// no call and whose every other path leaves a speculative version.
pub(super) const SA_FORIN: u8 = 4;

/// A region truthiness test's receiver-cache way: its key and slot-address
/// frame slots (`rbp`-relative), whether to compare the key first, and the
/// layout the way proves (`recv_cache::shape_ways`), which a fill then
/// requires. An ordinary shaped, non-exotic object condition fills the way
/// (with its walk's slot address), so a later property op on the same
/// object skips the walk.
#[derive(Clone, Copy, Debug)]
pub(super) struct TruthyWay {
    pub(super) key: i32,
    pub(super) cell: i32,
    /// The way's prediction slot, for a walk register
    /// (`X64Assembler::p_fill_way`).
    pub(super) delta: Option<i32>,
    pub(super) check: bool,
    pub(super) shape: Option<u64>,
    /// The way's layout (`shape`) lacks the `[[IsHTMLDDA]]` brand.
    pub(super) plain: bool,
}

/// A strict equality's receiver-cache way: its `(key, cell)` frame slots and
/// the layout its fills prove, if any ([`NumGen::set_eq_ways`]).
pub(super) type EqWay = (i32, i32, Option<u64>);

/// Out-of-line slow paths, emitted after the body ([`NumGen::finish`]).
enum StubKind {
    /// `rax = helper(ctx, [a], [b], extra?)`, sentinel-checked when `throws`,
    /// stored to `dst`.
    Helper {
        helper: u64,
        a: u16,
        b: u16,
        extra: Option<u64>,
        dst: u16,
        throws: bool,
        /// A helper that may decline (the hole's bits): the interpreter
        /// then runs bytecode op `pc` (as [`StubKind::Exec`]).
        refuse: Option<u32>,
    },
    /// The interpreter runs bytecode op `pc`.
    Exec { pc: u32 },
    /// `[dst] = [a] === [b]` past its compare (an unordered one: a NaN or
    /// a value that is no Number), with no call where the words decide or
    /// either of two distinct heap values is compared by identity
    /// (`X64Assembler::p_identity_compared`); else `jit_helper_strict_eq`,
    /// or in a speculative region's fast version (`bail`: the leave's pc)
    /// the leave for the op in the plain copy.
    StrictEq {
        a: u16,
        b: u16,
        dst: u16,
        bail: Option<u32>,
        /// The way an object `a` fills (`NumGen::set_eq_ways`).
        way: Option<EqWay>,
    },
    /// The `StoreGlobal` at `pc` stored the heap handle in register `src`
    /// into its binding; its global-object mirror store (which needs the
    /// write barrier) goes through `jit_helper_global_mirror`, which runs no
    /// code that could retire a validated global address. Should it refuse,
    /// the interpreter runs the op (as [`StubKind::Exec`]).
    Mirror { pc: u32, src: u16 },
    /// `ToBoolean([cond])` through the helper, then branch: falsy → bytecode
    /// pc `target`, truthy → `resume` (the other way round when `neg`: an
    /// `if (!x)` tested on `x`, [`NumGen::not_test_any`]).
    Truthy { cond: u16, target: usize, neg: bool },
    /// `xmm0 = canonical NaN` (no call).
    CanonNan,
    /// `xmm x` is NaN-patterned: to `slow` unless it is a Number (a NaN),
    /// else resume (no call).
    NanCheck { x: u8, slow: Label },
    /// An arithmetic result in `xmm x` is a NaN (see `float_bin`): to
    /// `slow` if one of `regs` is not a Number, else resume (no call).
    DeferNan {
        x: u8,
        regs: [Option<u16>; 2],
        slow: Label,
        /// First `xmm x = xmm0` (the value the op's result replaced), and
        /// on resuming `xmm x = canonical NaN` (the op's result).
        restore: bool,
        /// The check stands for others ([`Cover`]): its merged ops'
        /// operands are checked too (`slow` leaves for the stretch's
        /// start).
        cover: bool,
    },
    /// Leave the region: flush, then jump to bytecode pc `target`.
    Exit { target: usize },
    /// A global op at `pc` found no validated binding address: validate it
    /// (`jit_helper_global_ref`) and retry at `retry`, or run the op through the
    /// interpreter if it does not qualify.
    GlobalRef { pc: usize, retry: Label },
    /// The integer version gives up at bytecode pc `pc` (see [`int32`]).
    Bail { pc: u32, store: bool },
    /// The speculative double version leaves for op `pc` in the plain copy
    /// (see [`Spec`]). `alloc`: an inline allocation's miss — when the
    /// heap's free list is empty (a collection is due, or the nursery
    /// outgrew the free slots a collection leaves), the leave is not
    /// counted ([`SPEC_LEAVE_LIMIT`]) and the copy's next back-edge polls,
    /// so a due collection runs there and refills the free list.
    ///
    /// `push`: an `a.push(x)` append's miss ([`spec_push_op`]), which leaves
    /// now and then (the array's storage full): from the integer version
    /// too it counts as a fast version's leave ([`SPEC_LEAVE_LIMIT`]),
    /// which back-edge polls decay, not as one of its bails, whose count
    /// only grows.
    SpecBail { pc: u32, alloc: bool, push: bool },
    /// A speculative region's integer version found the value an op wrote
    /// to int register `dst` not an int32: it leaves for op `pc` (the next
    /// one) in the plain copy, `dst` holding the value (`rax`).
    PostBail { pc: u32, dst: u16 },
}

struct Stub {
    entry: Label,
    resume: Label,
    region: Option<usize>,
    /// The pc of the op the stub belongs to (which promoted registers are live).
    pc: usize,
    kind: StubKind,
    /// A fused comparison's branch, taken after the slow op instead of resuming:
    /// `(cond, target, neg)` — truthy `cond` continues at pc `pc + 2`, falsy
    /// at `target` (the other way round when `neg`: a `Not` fused in, the
    /// fall-through then pc `pc + 3`).
    branch: Option<(u16, usize, bool)>,
    /// With `branch`, in an integer version (whose labels are its own, not
    /// the ones the stubs are emitted with): the label past the test, and
    /// the target's label when it is in the region.
    ibranch: Option<(Label, Option<Label>)>,
    /// With `branch`: nothing reads `cond` past the test (the fused
    /// comparison stores no result, [`Fused::store`]), so a stub that
    /// decides the comparison itself may branch without materializing it.
    nostore: bool,
    /// A [`StubKind::Bail`] of an integer version's op whose result was no
    /// int32: the bit of the region's overflow-bail mask it sets
    /// ([`NumGen::demote_sites`]).
    demote: Option<u8>,
    /// Emitted by a region's integer version (its flush / reload convert the
    /// int registers).
    int: bool,
    /// Emitted in a speculative region's plain copy (its branches stay in
    /// the copy: [`NumGen::branch_label`]).
    copy: bool,
    /// Emitted by the generic emitter's code for an op of a speculative
    /// region's integer version, which may have clobbered the int GPRs:
    /// they first come back from their save slots ([`NumGen::int_save`]).
    restore: bool,
    /// The plainly lazy activations its op lies in (`call_seq::PlainLazy`):
    /// a call the stub makes sets their markers first.
    plain: Vec<super::call_seq::PlainLazy>,
}

/// A lazily pending activation's arguments its guard left in their SSE
/// registers ([`NumGen::guard_args`]): `(guard pc, leave pc, in the integer
/// version, (xmm, register) each)`.
type LazyArgs = (usize, usize, bool, Vec<(u8, u16)>);

/// The per-compilation state of the numeric emitter.
pub(super) struct NumGen {
    /// The body's `switch` dispatches compiled to jump tables
    /// (`switch_tree::Dispatch`), by their first op (ascending).
    pub(super) dispatches: Vec<super::switch_tree::Dispatch>,
    /// Per op: a `CheckTdz` an earlier one makes redundant
    /// (`super::tdz_repeats`), emitted as nothing.
    pub(super) tdz_repeat: Vec<bool>,
    types: Types,
    /// Per register: never a Number, a String or a BigInt
    /// ([`ident::identity_regs`]), so `===` with it compares words.
    ident: Vec<bool>,
    /// Per region: the pcs of its integer version's ops whose overflow
    /// bails set a bit of its overflow-bail mask (site `k` bit
    /// `min(k, DEMOTE_BITS - 1)`): a recompilation demotes their results
    /// (`int32`'s demotion).
    demote_sites: Vec<Vec<(usize, u16)>>,
    /// The integrality facts ([`infer_integral`]).
    ints: Ints,
    regions: Vec<Region>,
    /// Per pc: the region it belongs to (`u32::MAX` for none).
    region_of: Vec<u32>,
    /// Per pc: a branch target or entry point (so the op's label can be reached
    /// other than by falling through from the previous op).
    is_target: Vec<bool>,
    /// The body's backward liveness, when given ([`NumGen::set_live`]): the
    /// words per pc, the live-in bitsets and the registers live at a
    /// `catch` entry (all `None` until then).
    live: Option<(usize, Vec<u64>, Vec<u64>)>,
    /// Per register: how many ops name it.
    mentions: Vec<u32>,
    /// Per region: per register no value of which flows into or out of the
    /// region, how many of its ops name it (else `u32::MAX`), see
    /// [`region_mentions`].
    rmentions: Vec<Vec<u32>>,
    stubs: Vec<Stub>,
    /// The lazily pending activations ([`NumGen::note_lazy`]): `(guard pc,
    /// leave pc, in the integer version, materialization stub, marker
    /// slot, callee copy, an inner level's `save` slot)`, an enclosing
    /// level's before its inner levels'.
    #[allow(clippy::type_complexity)]
    lazy: Vec<(
        usize,
        usize,
        bool,
        Label,
        i32,
        super::call_seq::CalleeCopy,
        Option<i32>,
    )>,
    /// The lazily pending activations' arguments left in SSE registers
    /// ([`NumGen::guard_args`]): `(guard pc, leave pc, in the integer
    /// version, (xmm, register) each)`.
    lazy_args: Vec<LazyArgs>,
    /// Per pc: a `JumpIfFalse` folded into the comparison before it (emits
    /// nothing).
    skip: Vec<bool>,
    /// Per pc: emitted already by the fused op before it in the version
    /// being emitted ([`NumGen::skip_fused`]), one bit per version (the
    /// body / a region's double version, a region's integer version): a
    /// version that did not fuse there emits the op itself.
    fused_skip: Vec<u8>,
    /// The pc being emitted (which promoted registers are live).
    cur_pc: usize,
    /// Per pc: the frame slot holding an in-region global op's validated
    /// binding address (`u32::MAX` for none); slot `k` is at `gbase - 8(k+1)`.
    gslot: Vec<u32>,
    /// Per region: its global-op frame slots.
    region_gslots: Vec<Vec<u32>>,
    n_gslots: usize,
    gbase: i32,
    env: NumEnv,
    /// While emitting a region's integer version (or one of its stubs): that
    /// region.
    imode: Option<usize>,
    canonical_nan: u64,
    tag_true: u64,
    tag_false: u64,
    /// While the generic emitter emits a speculative region's plain copy:
    /// no op is in a region (the copy runs on the register file).
    copy: bool,
    /// Per pc: its label in its region's plain copy ([`Spec`]).
    copy_labels: Vec<Option<Label>>,
    /// Per pc: the receiver-cache way of a region truthiness test on an
    /// object ([`Self::truthy_cacheable`]), as `recv_cache::plan` placed it.
    truthy_ways: Vec<Option<TruthyWay>>,
    /// Per `JumpIfFalse` testing an inlined call's callee right before its
    /// guard: the guard's proof slot, whose value (when it is the
    /// condition's) is a function, truthy.
    truthy_fns: Vec<Option<i32>>,
    /// Where a back-edge poll that asks the body to leave for the
    /// interpreter jumps (with the promoted registers flushed).
    pub(super) leave_exit: Option<Label>,
    /// The entries at a loop nest's inner headers (on-stack replacement
    /// there), as `(label, pc)` ([`Self::entry_label`]).
    nest_entries: Vec<(Label, usize)>,
    /// Per inner header of a speculative nest: the entry into its fast
    /// version there ([`Self::emit_inner_entries`]), which the plain copy's
    /// inner back-edge (and an on-stack replacement there) takes, as
    /// `(header, label)`.
    inner_entries: Vec<(usize, Label)>,
    /// The hoisted views' frame slots ([`Region::views`]), after the
    /// regions' epoch slots.
    n_view_slots: usize,
    /// The carried fields' flag slots ([`FCarry::flag`]), after the int
    /// GPRs' save slots.
    n_fcarry: usize,
    /// The run-proved guards' slots ([`GProof::slot`]), after those.
    n_gproof: usize,
    /// The run-proved property sites' slots ([`PProof::slot`]), after those.
    n_pproof: usize,
    /// The run-proved ops' slots ([`IProof::slot`]), after those.
    n_iproof: usize,
    /// The run-proved answers' slots ([`AProof::slot`]), after those.
    n_aproof: usize,
    /// The hoisted array steps' cursor slots ([`Self::iter_cursor`]), after
    /// those: the step pcs, ascending.
    icur: Vec<usize>,
    /// The compiled `for-in` run proofs' frame slots
    /// ([`NumGen::set_forin_zero`]).
    forin_zero: Vec<(usize, [i32; 2])>,
    /// Per pc: its label in its region's integer version, for a
    /// speculative region's ([`Self::spec_int`]).
    int_labels: Vec<Option<Label>>,
    /// While a speculative region's integer version is emitted: the body's
    /// labels with that version's in place of the region's.
    ilabels: Vec<Label>,
    /// While the generic emitter emits an op of a speculative region's
    /// integer version: the int registers live there are saved in their
    /// frame slots ([`Self::int_save`]), and come back after it.
    int_saved: bool,
    /// And they are reloaded after it (else its code kept them itself).
    int_reload: bool,
    /// The `Math.imul` op whose int result [`Self::emit_int_math`] computes.
    int_math: Option<usize>,
    /// The int register an element or `.length` read of a speculative
    /// region's integer version writes: checked after the generic
    /// emitter's code ([`Self::after_generic_op`]).
    int_post: Option<u16>,
    /// Where the inline fast path of a speculative region's integer
    /// version's element or `.length` read on a hoisted array goes when it
    /// has its value (past the generic emitter's code for the op, which is
    /// its slow path): bound by [`Self::after_generic_op`].
    int_skip: Option<Label>,
    /// With `int_skip`: the cold region its slow paths are in
    /// (`int32::NumGen::skip_cold`).
    int_skip_cold: Option<super::ColdMark>,
    /// The int GPRs (bits by their index in `int32::GPRS`) whose save
    /// slots hold their current values, so the next save may skip them
    /// (`int32::NumGen::int_save`), and that set before the op being
    /// emitted.
    int_clean: (u8, u8),
    /// Whether the op just emitted was the generic emitter's, its int GPRs
    /// saved around it (the clean set then carries on to the next op,
    /// unless a branch lands there).
    int_clean_ok: bool,
    /// Per pc: a later site of the iteration takes the receiver-cache way
    /// this op fills as filled (`typed::relied_on`).
    rc_relied: Vec<bool>,
    /// Per pc, a strict equality's receiver-cache way (`(key, cell,
    /// layout)` frame slots) its walk of an object first operand fills
    /// ([`Self::set_eq_ways`]).
    eq_ways: Vec<Option<EqWay>>,
    /// Per pc: a property op whose code (its every path in a speculative
    /// region's fast version, up to its leaves) keeps `rsi` and `rdi`
    /// ([`Self::set_keeps_si_di`]).
    keeps_si_di: Vec<bool>,
    /// Per pc: the int GPRs its code may clobber
    /// ([`Self::set_int_clobbers`]).
    int_clobbers: Vec<u8>,
    /// The op being emitted saved its int GPRs only for the check of
    /// `int32::int_keep_check` mode, which `after_generic_op` makes.
    int_keep_check: bool,
    /// The inline `Math.f(x)` calls whose receiver and method the fast
    /// version's entry checks prove ([`Self::plan_math_proofs`]).
    math_proofs: Vec<MathProof>,
    /// The plainly lazy activations the op being emitted lies in
    /// (`call_seq::PlainLazy`), which its stubs take along.
    plain_lazy: Vec<super::call_seq::PlainLazy>,
    /// While a speculative region's integer version is emitted: per loop
    /// header with an invariant prefix or row fills ([`Region::licm`],
    /// [`Region::fills`]), where its back-edge goes (past them), and whether
    /// its row fills were emitted.
    loop_body: Vec<(usize, Label, bool)>,
}

/// An inline `Math.f(x)` call of a speculative region's fast version that
/// its **entry check proves** ([`NumGen::plan_math_proofs`]): its receiver
/// is a global binding's value (`LoadGlobal`, its validated address in frame
/// slot `gslot`) that no op of the region writes, so from the entry to the
/// back-edge (no Rust code runs in a fast version) it is the value the entry
/// reads. The entry check does what the call's own cached path would (the
/// receiver walked and kept in the site's cache, the method looked up
/// through the site's chain cache and proved the built-in `native`, kept
/// too); only a call (never made there) empties those slots. Proved once
/// at every entry, it holds for every iteration (no op of the body stores
/// the method's key, `math_stores_key`, and a store under a computed key
/// that would replace the proved method leaves for the copy first:
/// [`NumGen::math_proofs_at`]), and the call itself is the bare
/// computation. A miss leaves for the plain copy, whose call refills what
/// it can.
#[derive(Clone, Copy)]
pub(super) struct MathProof {
    pc: usize,
    region: usize,
    gslot: u32,
    /// The site's cache slots: the receiver's bits, its heap slot address,
    /// the method last proved the built-in (`rbp`-relative).
    key: i32,
    cell: i32,
    proof: i32,
    /// The `Ctx` byte the cached path requires nonzero.
    hosted: i32,
    /// The site's chain cache (`props::MethodSite`).
    site: u64,
    native: u16,
    /// The receiver's `LoadGlobal`, when the fast version need not run it:
    /// right before the call's folded `RequireObjectCoercible`, its
    /// register named by those three ops alone and not promoted, and every
    /// argument a Number there (so the call never leaves for the copy,
    /// which would read the register).
    load: Option<usize>,
}

impl MathProof {
    /// A candidate site (its region and binding filled by
    /// [`NumGen::plan_math_proofs`]): the call at `pc`, its cache slots
    /// `[key, cell, proof]`, the `hosted` byte, its chain cache and method.
    pub(super) fn new(pc: usize, slots: [i32; 3], hosted: i32, site: u64, native: u16) -> Self {
        Self {
            pc,
            region: usize::MAX,
            gslot: u32::MAX,
            key: slots[0],
            cell: slots[1],
            proof: slots[2],
            hosted,
            site,
            native,
            load: None,
        }
    }
}

std::thread_local! {
    /// Per body pc of the compilation under way: whether it is the header
    /// of a loop of the function's own that encloses an inlined callee's
    /// loop ([`set_leave_heads`]).
    static LEAVE_HEADS: core::cell::RefCell<Vec<bool>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

/// Notes, for the body being compiled (`bytecode`, its pcs' own pcs
/// `pc_orig`, `u32::MAX` inside an inlined body; empty when it inlined
/// nothing), the headers of its own loops that enclose an inlined callee's
/// loop ([`leave_head`]).
pub(super) fn set_leave_heads(bytecode: &[Op], pc_orig: &[u32]) -> bool {
    let n = bytecode.len();
    let own = |pc: usize| pc_orig.get(pc).is_some_and(|&o| o != u32::MAX);
    let mut heads = vec![false; n];
    if !pc_orig.is_empty() {
        let loops: Vec<(usize, usize)> = bytecode
            .iter()
            .enumerate()
            .filter_map(|(pc, op)| match *op {
                Op::Jump { target } if target <= pc => Some((target, pc)),
                _ => None,
            })
            .collect();
        for &(h, e) in &loops {
            if own(h) && loops.iter().any(|&(h2, e2)| h < h2 && e2 <= e && !own(h2)) {
                heads[h] = true;
            }
        }
    }
    let any = heads.contains(&true);
    LEAVE_HEADS.with(|l| *l.borrow_mut() = heads);
    any
}

/// Whether body pc `header` heads a loop of the function's own that
/// encloses an inlined callee's loop ([`set_leave_heads`]): an activation
/// whose recompilation such an inner loop asked for can leave at its
/// back-edge (`call_seq::emit_leave_check`).
pub(super) fn leave_head(header: usize) -> bool {
    LEAVE_HEADS.with(|l| l.borrow().get(header).copied().unwrap_or(false))
}

/// Whether an integer version computes a promoted double result in its
/// own SSE register (`KATAAN_JIT_IFLOAT=0` turns it off; read once).
fn int_inplace_float() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_IFLOAT").is_none_or(|v| v != "0"))
}

/// [`NumGen::schedule`]'s passes: the body itself, a speculative region's
/// plain copy, its integer version.
pub(super) const PASS_MAIN: u8 = 0;
pub(super) const PASS_COPY: u8 = 1;
pub(super) const PASS_INT: u8 = 2;

/// The bail count past which a speculative region's integer version is no
/// longer entered ([`NumGen::emit_spec_int_op`]).
const INT_BAIL_LIMIT: i32 = 1024;

/// The recent leave count past which a speculative region's fast version is
/// no longer entered, and the body is worth a recompilation without it
/// (`JitProto::spec_off`): each leave for the plain copy counts one, and
/// each back-edge poll of the fast version halves the count, so a loop that
/// leaves now and then keeps it low and one that leaves (nearly) every
/// iteration reaches it.
pub(super) const SPEC_LEAVE_LIMIT: u64 = 1024;

/// The ops a region may contain: each is emitted here, with calls only on slow
/// paths.
fn region_op_ok(op: &GenericOp, bc: &Op, sa: u8) -> bool {
    match op {
        GenericOp::Const { .. }
        | GenericOp::Move { .. }
        | GenericOp::Nop
        | GenericOp::Add { .. }
        | GenericOp::NumAdd { .. }
        | GenericOp::Lt { .. }
        | GenericOp::Compare { .. }
        | GenericOp::StrictEq { .. }
        | GenericOp::ToNumeric { .. }
        | GenericOp::Step { .. }
        | GenericOp::Jump { .. }
        | GenericOp::JumpIfFalse { .. }
        | GenericOp::CheckTdz { .. }
        | GenericOp::Ret { .. } => true,
        GenericOp::Arith { .. } => true,
        GenericOp::ValueBin { op, .. } => *op != 0,
        GenericOp::Interp { .. } => {
            matches!(
                bc,
                Op::Neg { .. }
                    | Op::BitNot { .. }
                    | Op::LoadGlobal { .. }
                    | Op::StoreGlobal { .. }
                    | Op::RequireObjectCoercible { .. }
            ) || generic_region_op(op, bc, sa)
        }
        _ => generic_region_op(op, bc, sa),
    }
}

/// The region ops the generic emitter emits (`compile_generic`): a property or
/// element read, a property write, an array's `.length`, and a call (the
/// native call sequence, or a `Math` function the generic tier computes
/// inline). They read their operands from the register file, so the
/// registers they read are never promoted; a promoted register they write is
/// reloaded after them ([`NumGen::after_generic`]). Their calls (slow paths,
/// getters, setters, misses, the callee itself) store the promoted registers
/// first and reload them after ([`NumGen::call_spill`]), so a loop that reads
/// and writes object fields, or calls a function, keeps its arithmetic in SSE
/// registers. (A callee reaches the caller's registers only through the
/// register file: as the collector's roots, which a relocation may update.)
pub(super) fn generic_region_op(op: &GenericOp, bc: &Op, sa: u8) -> bool {
    if sa & SA_FORIN != 0 && matches!(op, GenericOp::ArrGet { .. } | GenericOp::Interp { .. }) {
        return true;
    }
    match op {
        GenericOp::GetProp { .. }
        | GenericOp::GetMethod { .. }
        | GenericOp::SetProp { .. }
        | GenericOp::GetElem { .. }
        | GenericOp::SetElem { .. }
        | GenericOp::ArrayLen { .. }
        | GenericOp::CallMethod { .. }
        | GenericOp::CallValue { .. }
        | GenericOp::CallWithMethod { .. }
        | GenericOp::CallKey { .. } => true,
        // An inlined call's guard and end (`super::inline`): no call.
        GenericOp::InlineGuard { .. } | GenericOp::InlineLeave => true,
        // A literal's or a class field's define: its transition cache's add
        // inline, else its helper (a call, `region_call_in`).
        GenericOp::InitProp { .. } => true,
        // A guard's type test (inline, its slow path a pure check).
        GenericOp::PlainPrims { .. } => true,
        // `!x` (a boolean or Number inline) and an array iteration's step in
        // by-index mode (`for (… of array)`, inline while the array lasts),
        // and a sloppy function's `this` binding (`OrdinaryCallBindThis`,
        // nothing to do for an object: an inlined method's).
        GenericOp::Not { .. } => true,
        GenericOp::Interp { .. } => {
            matches!(
                bc,
                Op::IterNext { iter, next, .. } if usize::from(*next) == usize::from(*iter) + 1
            ) || matches!(bc, Op::BindThis { .. })
                // A `throw`: the interpreter's op (its call stores the
                // promoted registers first); in a fast version, a leave.
                || matches!(bc, Op::Throw { .. })
                // A string switch's case pick: the memo inline, else its
                // leaf helper (in a fast version: a leave).
                || matches!(bc, Op::SwitchStr { .. })
                // A string literal: a load of its word (`realm::LitCells`),
                // a call only the first time (in a fast version: a leave).
                || matches!(bc, Op::NewString { .. })
                // A destructuring's iteration check: inline, its slow path
                // the interpreter's op (in a fast version: a leave).
                || matches!(bc, Op::FreshArrayIterPlain { .. })
                // An equality against a short string literal: inline, its
                // slow path the interpreter's op (in a fast version: a leave).
                || matches!(bc, Op::StrEqConst { lit, .. } if lit.len() <= crate::rope::SMALL_CAP)
                // `key in obj`: a memo's answer inline (`super::key_probe`),
                // its slow path the helper (in a fast version: a leave).
                || matches!(bc, Op::Relational { instanceof: false, .. })
                || allocating_region_op(op, bc, sa)
        }
        _ => allocating_region_op(op, bc, sa),
    }
}

/// The generic emitter's ops that may allocate or run code on their fast
/// path -- a literal, a closure, a binding cell, a `new` -- and a captured
/// binding's read or write: each is emitted as anywhere else (its calls
/// bracketed by the promoted registers' stores and reloads like every
/// generic region op's), so a loop that makes objects or closures, or
/// counts in a captured variable, still keeps its arithmetic in SSE
/// registers. Its every call can run Rust code ([`region_call_in`]), so such a
/// loop has no speculative version.
fn allocating_region_op(op: &GenericOp, bc: &Op, sa: u8) -> bool {
    match op {
        GenericOp::CellGet { .. } | GenericOp::CellSet { .. } | GenericOp::Construct { .. } => true,
        GenericOp::Interp { .. } => {
            matches!(
                bc,
                Op::NewObjectLit { .. }
                    | Op::NewObject { .. }
                    | Op::NewArray { .. }
                    | Op::NewArrayFrom { .. }
                    | Op::NewBox { .. }
                    | Op::MakeClosure { .. }
            ) || (sa & SA_INLINE != 0
                && matches!(
                    bc,
                    Op::InitFnPrototype { .. } | Op::SuperCtor { .. } | Op::InitFields { .. }
                ))
                || sa & SA_CALL != 0
        }
        _ => false,
    }
}

/// The body's `switch` dispatches that become jump tables
/// ([`super::switch_tree::dispatch`]), by their first op: one per
/// dispatch (none is looked for inside one found).
fn plan_dispatches(bytecode: &[Op]) -> Vec<super::switch_tree::Dispatch> {
    let mut out: Vec<super::switch_tree::Dispatch> = Vec::new();
    if !super::switch_tree::table_enabled() {
        return out;
    }
    for pc in 0..bytecode.len() {
        if out.last().is_some_and(|d| d.ops.binary_search(&pc).is_ok()) {
            continue;
        }
        if let Some(d) = super::switch_tree::dispatch(bytecode, pc) {
            out.push(d);
        }
    }
    out
}

/// Whether region `r`'s leave arms ([`iter_arms`]) are all guard diamonds
/// of its speculative version's, whose fast version leaves there.
fn leaves_ok(r: &Region) -> bool {
    r.leave_arms
        .iter()
        .all(|a| r.spec.is_some() && r.cold.contains(a))
}

/// Whether a destructuring's iterator-protocol fallback may be a loop's
/// **leave arm** ([`iter_arms`]; `KATAAN_JIT_DSTRARM=0` turns it off, read
/// once per process).
fn dstr_arm_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_DSTRARM").is_none_or(|v| v != "0"))
}

/// The register of a destructuring's `Op::FreshArrayIterPlain` test (op
/// `op`, bytecode `bc`), the guard of the diamond whose fallback arm is the
/// iterator protocol ([`iter_arms`]).
fn iter_guard(op: &GenericOp, bc: &Op) -> Option<u16> {
    match (op, bc) {
        (GenericOp::Interp { .. }, Op::FreshArrayIterPlain { dst }) if dstr_arm_enabled() => {
            Some(*dst)
        }
        _ => None,
    }
}

/// Loop `head..=end`'s **leave arms**: the guard diamonds (`(test,
/// fallback, join)`, by shape) of `[a, b] = [b, a]` statements
/// (`Compiler::plain_swap_stmt`), whose fallback arm destructures the
/// array by the iterator protocol inside a `try` region of its own — ops
/// a promoted loop cannot run. Its test is an inline check of the realm's
/// array iteration (`X64Assembler::p_array_iter_fresh`), so a speculative
/// version's fast version needs no arm at all: a miss leaves for the
/// plain copy, ordinary generic code, which runs the arm (its handler
/// entry, the catch pc, is the copy's: `NumGen::catch_label`). The loop
/// is a region only with such a fast version (`NumGen::new`).
fn iter_arms(
    ops: &[GenericOp],
    bytecode: &[Op],
    head: usize,
    end: usize,
) -> Vec<(usize, usize, usize)> {
    let mut out = Vec::new();
    for g in head..end {
        let (Some(guard), Some(bc), Some(&GenericOp::JumpIfFalse { cond, target: f })) =
            (ops.get(g), bytecode.get(g), ops.get(g + 1))
        else {
            continue;
        };
        if iter_guard(guard, bc) != Some(cond) || f <= g + 2 || f > end {
            continue;
        }
        if let Some(&GenericOp::Jump { target: e }) = ops.get(f - 1)
            && e > f
            && e <= end
        {
            out.push((g + 1, f, e));
        }
    }
    out
}

/// Whether region `r`'s destructuring iteration checks (the tests of its
/// leave arms, [`iter_arms`]) may run once on each entry into its fast
/// version (`NumGen::spec_globals_ready`) instead of at each statement
/// (`KATAAN_JIT_ITERHOIST=0` turns it off, read once per process).
///
/// The check reads the realm's published array-iteration open: the
/// prototype epoch and two property slots' values. In the fast version no
/// Rust code runs from its entry to its back-edge (every slow path leaves
/// for the plain copy), so the epoch stands, and when every op the fast
/// version runs (all but its leave arms') writes no heap state
/// ([`licm_quiet_op`]: arithmetic, compares, copies, branches, reads), no
/// inline store can change a slot either. A back-edge's poll that calls
/// out re-enters through the entry checks.
fn iter_check_hoistable(r: &Region, bytecode: &[Op]) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ITERHOIST").is_none_or(|v| v != "0")) {
        return false;
    }
    if r.leave_arms.is_empty() {
        return false;
    }
    let in_arm = |pc: usize| r.leave_arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    (r.head..=r.end).all(|pc| {
        in_arm(pc)
            || bytecode
                .get(pc)
                .is_some_and(|op| licm_quiet_op(op) || matches!(op, Op::FreshArrayIterPlain { .. }))
    })
}

/// Region `head..=end`'s likely guard diamonds, as [`guard_diamonds`]'
/// `(test, fallback, join)`, by their shape alone ([`guard_diamonds`]
/// decides which are).
fn cold_arms(
    ops: &[GenericOp],
    bytecode: &[Op],
    head: usize,
    end: usize,
) -> Vec<(usize, usize, usize)> {
    let mut out = iter_arms(ops, bytecode, head, end);
    for g in head..end {
        let (Some(guard), Some(&GenericOp::JumpIfFalse { cond, target: f })) =
            (ops.get(g), ops.get(g + 1))
        else {
            continue;
        };
        let dst = match *guard {
            GenericOp::PlainPrims { dst, .. } => dst,
            GenericOp::InlineGuard { dst, call, .. } if call as usize == f => dst,
            _ => continue,
        };
        if cond != dst || f <= g + 2 || f > end {
            continue;
        }
        if let Some(&GenericOp::Jump { target: e }) = ops.get(f - 1)
            && e > f
            && e <= end
        {
            out.push((g + 1, f, e));
        }
    }
    out
}

/// The generic emitter's ops a speculative region's integer version may run
/// outside its guard diamonds' fallback arms ([`NumGen::emit_spec_int_op`]): each
/// one's fast-version code reads its operands from the register file and
/// leaves for the plain copy on every path but its fast one, which ends at
/// the op's end (no branch to another op).
fn spec_int_op(op: &GenericOp, bc: &Op, sa: u8) -> bool {
    if sa & SA_FORIN != 0 {
        return true;
    }
    match op {
        GenericOp::InlineGuard { poly, .. } => *poly == 0,
        GenericOp::InlineLeave
        | GenericOp::PlainPrims { .. }
        | GenericOp::GetProp { .. }
        | GenericOp::GetMethod { .. }
        | GenericOp::SetProp { .. }
        | GenericOp::SetElem { .. }
        | GenericOp::GetElem { .. }
        | GenericOp::ArrayLen { .. }
        | GenericOp::CellGet { .. } => true,
        // (`!x` of a boolean or Number inline, else the interpreter's op.)
        GenericOp::Not { .. } => true,
        GenericOp::CallMethod { .. } => super::inline_math(bc).is_some() || spec_push_op(bc),
        GenericOp::CallWithMethod { .. } => super::inline_math_got(bc).is_some(),
        GenericOp::Interp { .. } => {
            matches!(
                bc,
                Op::BindThis { .. }
                    | Op::NewString { .. }
                    | Op::Throw { .. }
                    | Op::SwitchStr { .. }
                    | Op::FreshArrayIterPlain { .. }
                    | Op::Relational {
                        instanceof: false,
                        ..
                    }
            ) || matches!(bc, Op::StrEqConst { lit, .. } if lit.len() <= crate::rope::SMALL_CAP)
        }
        _ => false,
    }
}

/// Whether `bc` is an `a.push(x)` a speculative region's fast version runs
/// as an append in place (`jit::compile_generic`, `arr_push`): one argument,
/// every path but the append (no element left, a receiver that is no plain
/// array, one of the region's hoisted arrays, the method not proved the
/// built-in, ...) a leave for the plain copy before anything is done,
/// unless `KATAAN_JIT_SPECPUSH=0`.
pub(super) fn spec_push_op(bc: &Op) -> bool {
    matches!(bc, Op::CallMethod { key, args, .. } if key == "push" && args.len() == 1)
        && spec_push_enabled()
}

/// See [`NumGen::tonum_step`]. Read once.
fn tonum_step_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_TONUMSTEP").is_none_or(|v| v != "0"))
}

/// See [`spec_push_op`]. Read once.
fn spec_push_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SPECPUSH").is_none_or(|v| v != "0"))
}

/// Whether `bc`, in a guard diamond's fallback arm, is the call of an
/// `a.push(x)` whose fast arm is [`spec_push_op`]'s: a loop nest may keep
/// it ([`plan_nests`]), as only the plain copy (or, without a speculative
/// version, the double version, which stores and reloads around it) runs it.
fn push_fallback_op(bc: &Op) -> bool {
    matches!(bc, Op::CallWithMethod { key, args, .. } | Op::CallMethod { key, args, .. }
        if key == "push" && args.len() == 1)
        && spec_push_enabled()
}

/// A `Math.imul(a, b)` call (`CallMethod`), which a speculative region's
/// integer version computes on int registers (`NumGen::emit_int_math`): its
/// two arguments.
fn int_math_op(bc: &Op) -> Option<(u16, u16)> {
    match bc {
        Op::CallMethod { key, args, .. } if key == "imul" && args.len() == 2 => {
            super::inline_math(bc).map(|_| (args[0], args[1]))
        }
        Op::CallWithMethod { key, args, .. } if key == "imul" && args.len() == 2 => {
            super::inline_math_got(bc).map(|_| (args[0], args[1]))
        }
        _ => None,
    }
}

/// `ToInt32` of the constant register `r` holds at region op `pc`: the one
/// op of region `head..=end` writing it is a `LoadConst` of a Number before
/// `pc` (an integer version passes it to `Math.imul` as these bits).
fn const_int32_bits<'a>(
    bytecode: &dyn Fn(usize) -> Option<&'a Op>,
    head: usize,
    end: usize,
    r: u16,
    pc: usize,
) -> Option<i32> {
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let mut found = None;
    for q in head..=end {
        let op = bytecode(q)?;
        def_use(op, &mut d, &mut u);
        if !d.contains(&r) {
            continue;
        }
        let Op::LoadConst { value, .. } = op else {
            return None;
        };
        let n = value.as_number()?;
        if found.is_some() || q >= pc || n.is_nan() || n.abs() >= 9_007_199_254_740_992.0 {
            return None;
        }
        // (`as i64` truncates toward zero; the low 32 bits are ToInt32's.)
        found = Some(n as i64 as i32);
    }
    found
}

/// Whether op `pc` is a `new` that only ever makes what a `throw` right
/// after it throws (`default: throw new Error('bad op ' + op)` in an
/// interpreter loop's `switch`): a `Construct` no inlined guard serves,
/// then, straight on (no branch, handler or other call between), a `throw`.
/// In a speculative region's fast version it leaves for the plain copy
/// before doing anything, as that `throw` would (`jit::compile_generic`):
/// it is no call there, and changes nothing.
pub(super) fn throw_tail(ops: &[GenericOp], bytecode: &[Op], pc: usize) -> bool {
    if !matches!(ops.get(pc), Some(GenericOp::Construct { .. }))
        || ops
            .iter()
            .any(|o| matches!(o, GenericOp::InlineGuard { call, .. } if *call as usize == pc))
    {
        return false;
    }
    for (o, b) in ops.iter().zip(bytecode).take(pc + 8).skip(pc + 1) {
        match (o, Some(b)) {
            (GenericOp::Interp { .. }, Some(Op::Throw { .. })) => return true,
            (GenericOp::Const { .. } | GenericOp::Move { .. } | GenericOp::Nop, _) => {}
            _ => return false,
        }
    }
    false
}

/// Whether region op `op` may run arbitrary code (a call that is not an
/// inline `Math` function): a speculative version needs a call-free body.
/// In a loop nest's region (`nest`), an
/// `a.push(x)` is no call: in a fast version an append in place, every
/// other path a leave ([`spec_push_op`]). (Not in a single loop's: one
/// whose fast version would leave on most of its few iterations per
/// activation — a polymorphic read, a queue it empties — keeps its fast
/// version all the same, each activation's first poll halving its leave
/// count, and a push adds such loops by the hundred.)
fn region_call_in(op: &GenericOp, bc: &Op, sa: u8, nest: bool) -> bool {
    match op {
        GenericOp::CallMethod { .. } => {
            super::inline_math(bc).is_none() && !(nest && spec_push_op(bc))
        }
        // A `CallWithMethod` of a `Math` function computed inline
        // (`Math.min(a, Math.max(b, x))`, `Math.abs(p.x - q.x)`): in a
        // fast version every other case leaves for the plain copy
        // (`jit::emit_got_math`).
        GenericOp::CallWithMethod { .. } => super::inline_math_got(bc).is_none(),
        GenericOp::CallValue { .. } | GenericOp::CallKey { .. } => true,
        // (A define's helper: it may grow or convert the object.)
        GenericOp::InitProp { .. } => true,
        // A captured binding's read: its fast path is loads, and its slow
        // path leaves a fast version for the plain copy (`spec_bail`).
        GenericOp::CellGet { .. } => false,
        // An allocation whose fast path makes no call, every other path of
        // which leaves a fast version for the plain copy ([`NumEnv::alloc_inline`]).
        _ => sa & SA_INLINE == 0 && allocating_region_op(op, bc, sa),
    }
}

impl NumGen {
    /// Plans the numeric emission of `ops` (lowered from `bytecode`):
    /// infers the types and picks the promoted loop regions. `entries` are the
    /// body's OSR entry pcs and `catches` its catch entries.
    pub(super) fn new(
        ops: &[GenericOp],
        bytecode: &[Op],
        env: NumEnv,
        entries: &[usize],
        catches: &[usize],
    ) -> Self {
        let n = ops.len();
        let types = infer(bytecode, env.n_regs);
        let ints = infer_integral(bytecode, env.n_regs);
        let mut is_target = vec![false; n + 1];
        let mut mentions = vec![0u32; env.n_regs];
        for op in bytecode {
            match op {
                Op::Jump { target }
                | Op::JumpIfFalse { target, .. }
                | Op::PushHandler { target, .. } => {
                    if let Some(t) = is_target.get_mut(*target) {
                        *t = true;
                    }
                }
                _ => {}
            }
            for r in op_regs(op) {
                if let Some(m) = mentions.get_mut(r as usize) {
                    *m += 1;
                }
            }
        }
        for &e in entries.iter().chain(catches) {
            if let Some(t) = is_target.get_mut(e) {
                *t = true;
            }
        }
        let mut regions = plan_regions_sa(
            ops,
            bytecode,
            catches,
            env.n_regs,
            &env.alloc_inline,
            &env.demote,
        );
        let mut skip = vec![false; n + 1];
        for r in &mut regions {
            r.cold = guard_diamonds(r, ops, bytecode, entries, catches);
            r.num_reads = plan_num_reads(r, ops, bytecode);
            r.spec = if env.no_spec.contains(&r.head) {
                None
            } else {
                plan_spec_sa(
                    r,
                    ops,
                    bytecode,
                    &types,
                    env.n_regs,
                    &env.fields,
                    &env.alloc_inline,
                )
            };
            // (A loop with leave arms is a region only with a fast version
            // that leaves there: dropped below.)
            if !leaves_ok(r) {
                continue;
            }
            match &r.spec {
                // The fast version has no guard test and no fallback arm.
                Some(_) => {
                    for &(test, fallback, join) in &r.cold {
                        skip[test] = true;
                        for s in &mut skip[fallback..join] {
                            *s = true;
                        }
                    }
                }
                None => r.cold.clear(),
            }
        }
        regions.retain(leaves_ok);
        for r in &mut regions {
            r.iter_hoist = r.spec.is_some() && iter_check_hoistable(r, bytecode);
        }
        // A speculative region's integer version needs its speculative
        // version, the fallback arms it was planned without as that
        // version's, every guard's test among them, and a bail counter.
        for (ri, r) in regions.iter_mut().enumerate() {
            if !r.spec_int {
                continue;
            }
            let mut arms = r.cold.clone();
            arms.sort_unstable();
            let mut want = r.arms.clone();
            want.sort_unstable();
            let guards_cold = (r.head..=r.end).all(|pc| {
                !matches!(
                    ops[pc],
                    GenericOp::InlineGuard { .. } | GenericOp::PlainPrims { .. }
                ) || r.is_cold(pc)
                    || r.cold.iter().any(|c| c.0 == pc + 1)
            });
            if r.spec.is_none()
                || arms != want
                || !guards_cold
                || ri >= super::global_persist::COUNTERS
                || env.persist == 0
            {
                r.spec_int = false;
                // (An `elems` version goes with no speculative one.)
                r.int = if r.spec.is_none() {
                    r.alt_int.take()
                } else {
                    None
                };
            }
            r.alt_int = None;
        }
        // The entry-hoisted global reads ([`plan_hoisted_globals`]) of the
        // speculative versions, into registers neither version promotes.
        for r in &mut regions {
            if r.spec.is_none() || (r.int.is_some() && !r.spec_int) {
                r.ghoist.clear();
                continue;
            }
            let slots = &r.slots;
            let int = r.int.as_ref();
            r.ghoist.retain(|&pc| match bytecode.get(pc) {
                Some(&Op::LoadGlobal { dst, .. }) => {
                    !slots.iter().any(|s| s.reg == dst) && !int.is_some_and(|p| p.has_int(dst))
                }
                _ => false,
            });
            if ghoist_log() {
                for &pc in &r.ghoist {
                    std::eprintln!("[ghoist] region {}..={}: read {pc}", r.head, r.end);
                }
            }
        }
        if specalloc_log() {
            for r in &regions {
                std::eprintln!(
                    "[specalloc] region {}..={}: loops {:?} spec {} int {} spec_int {} xmm {:?} ints {:?} globals {:?}",
                    r.head,
                    r.end,
                    r.loops,
                    r.spec.is_some(),
                    r.int.is_some(),
                    r.spec_int,
                    r.slots.iter().map(|s| s.reg).collect::<Vec<_>>(),
                    r.int.as_ref().map(int32::IntPlan::regs),
                    r.gcarry.iter().map(|g| g.1).collect::<Vec<_>>(),
                );
            }
        }
        // The carried fields ([`plan_carried_fields`]) of the speculative
        // versions that leave out the arms they were planned with, on
        // Number-only fields; each gets its flag's frame slot.
        let mut n_fcarry = 0usize;
        for r in &mut regions {
            let keep = r.spec.is_some() && r.arms.iter().all(|a| r.cold.contains(a));
            let reuse = &r.reuse;
            let int = r.int.as_ref();
            r.fcarry.retain(|f| {
                keep && env.fields.get(f.read).is_some_and(Option::is_some)
                    && !reuse.iter().any(|x| x.0 == f.read)
                    && !int.is_some_and(|p| p.has_int(f.src))
            });
            for f in &mut r.fcarry {
                f.flag = n_fcarry as u32;
                n_fcarry += 1;
                if fcarry_log() {
                    std::eprintln!("[fcarry] read {} store {} src r{}", f.read, f.store, f.src);
                }
            }
        }
        // The run-proved guards ([`plan_run_proofs`]) of the same versions,
        // each with its slot.
        let mut n_gproof = 0usize;
        for r in &mut regions {
            let keep = r.spec.is_some() && r.arms.iter().all(|a| r.cold.contains(a));
            if !keep {
                r.gproof.clear();
            }
            for g in &mut r.gproof {
                g.slot = n_gproof as u32;
                n_gproof += 1;
                if gproof_log() {
                    std::eprintln!("[gproof] guard {}", g.guard);
                }
            }
        }
        // The receivers the same versions check once, on entry.
        for r in &mut regions {
            r.roc_entry = if r.spec.is_some() && roc_entry_enabled() {
                roc_entry_regs(bytecode, r, env.n_regs)
            } else {
                Vec::new()
            };
        }
        // The run-proved property sites ([`plan_site_proofs`]) of the same
        // versions, each with its slot.
        let mut n_pproof = 0usize;
        for r in &mut regions {
            let keep = r.spec.is_some() && r.arms.iter().all(|a| r.cold.contains(a));
            if pproof_log() {
                std::eprintln!(
                    "[pproof] region {}..={}: spec {} keep {keep} sites {}",
                    r.head,
                    r.end,
                    r.spec.is_some(),
                    r.pproof.len()
                );
            }
            if !keep {
                r.pproof.clear();
            }
            for g in &mut r.pproof {
                g.slot = n_pproof as u32;
                n_pproof += 1;
                if pproof_log() {
                    std::eprintln!("[pproof] site {}", g.site);
                }
            }
        }
        // The run-proved ops ([`plan_op_proofs`]) of the same
        // versions, each with its slot.
        let mut n_iproof = 0usize;
        for r in &mut regions {
            let keep = r.spec.is_some() && r.arms.iter().all(|a| r.cold.contains(a));
            if !keep {
                r.iproof.clear();
            }
            for g in &mut r.iproof {
                g.slot = n_iproof as u32;
                n_iproof += 1;
            }
        }
        // The run-proved answers ([`plan_answer_proofs`]) of the same
        // versions, each with its slot.
        let mut n_aproof = 0usize;
        for r in &mut regions {
            let keep = r.spec.is_some() && r.arms.iter().all(|a| r.cold.contains(a));
            if !keep {
                r.aproof.clear();
            }
            for g in &mut r.aproof {
                g.slot = n_aproof as u32;
                n_aproof += 1;
            }
        }
        // The numeric promoted bindings of the integer versions without a
        // speculative one, and the registers only their reads write.
        if regions
            .iter()
            .any(|r| !r.spec_int && r.int.as_ref().is_some_and(|p| !p.globals.is_empty()))
            && let Some((words, live)) = liveness(bytecode, env.n_regs, catches)
        {
            let live_at = |pc: usize, r: u16| {
                (r as usize) < env.n_regs
                    && live
                        .get(pc * words + r as usize / 64)
                        .is_none_or(|w| w & (1u64 << (r % 64)) != 0)
            };
            for r in &mut regions {
                let (head, end) = (r.head, r.end);
                if r.spec_int {
                    continue;
                }
                let Some(p) = r.int.as_mut() else {
                    continue;
                };
                let body = &bytecode[head..=end];
                let mut names: Vec<&str> = Vec::new();
                for g in &mut p.globals {
                    let Some(Op::LoadGlobal { name, .. } | Op::StoreGlobal { name, .. }) =
                        g.load_pc.or(g.store_pc).and_then(|q| bytecode.get(q))
                    else {
                        continue;
                    };
                    g.num = g.xmm.is_some()
                        && body.iter().enumerate().all(|(i, op)| match op {
                            Op::StoreGlobal { name: m, src, .. } if *m == *name => {
                                types.get(head + i, *src) == T_NUM
                            }
                            _ => true,
                        });
                    if g.num {
                        names.push(name.as_str());
                    }
                }
                let mut regs: Vec<u16> = Vec::new();
                for op in body {
                    if let Op::LoadGlobal { dst, name, .. } = op
                        && names.contains(&name.as_str())
                        && !regs.contains(dst)
                    {
                        regs.push(*dst);
                    }
                }
                regs.retain(|&x| {
                    !live_at(head, x)
                        && body.iter().all(|op| {
                            let mut hit = written_reg(op) == Some(x);
                            for_each_write(op, &mut |w| hit |= w == x);
                            !hit || matches!(op, Op::LoadGlobal { name, .. } if names.contains(&name.as_str()))
                        })
                });
                p.num_regs = regs;
            }
        }
        if regions.iter().any(|r| r.spec.is_some())
            && let Some((words, live)) = liveness(bytecode, env.n_regs, catches)
        {
            let live_at = |pc: usize, r: u16| {
                (r as usize) < env.n_regs
                    && live
                        .get(pc * words + r as usize / 64)
                        .is_some_and(|w| w & (1u64 << (r % 64)) != 0)
            };
            for r in &mut regions {
                r.defer = plan_defer(r, ops, bytecode, env.n_regs, &is_target, &live_at);
            }
        }
        let mut region_of = vec![u32::MAX; n];
        let mut gslot = vec![u32::MAX; n];
        let mut region_gslots = vec![Vec::new(); regions.len()];
        let mut n_gslots = 0u32;
        // The integer versions' promoted globals' binding addresses.
        for r in &mut regions {
            if let Some(p) = r.int.as_mut() {
                for g in &mut p.globals {
                    g.slot = n_gslots;
                    n_gslots += 1;
                }
            }
        }
        for (i, r) in regions.iter().enumerate() {
            for pc in r.head..=r.end {
                region_of[pc] = i as u32;
                if matches!(bytecode[pc], Op::LoadGlobal { .. } | Op::StoreGlobal { .. }) {
                    gslot[pc] = n_gslots;
                    region_gslots[i].push(n_gslots);
                    n_gslots += 1;
                }
            }
        }
        // The hoisted views' slots, past the epoch slots (one per region).
        // Only once typed arrays have been indexed: for an array the
        // hoisted path's test is one more compare per access.
        let mut n_view_slots = 0usize;
        if crate::realm::typed_elems_seen() {
            let first = n_gslots as usize + regions.len();
            for r in &mut regions {
                if r.spec.is_some() {
                    for (v, src) in plan_views(r, ops, bytecode, env.n_regs, false) {
                        if feedback_rules_out(r, bytecode, v, true) {
                            continue;
                        }
                        r.views.push((v, (first + n_view_slots) as u32, src));
                        // (Its kind, length, first element and fast length;
                        // for a register the region may write, also the
                        // value the facts are about, `ViewSlots::held`.)
                        n_view_slots += if src == ViewSrc::Fixed { 4 } else { 5 };
                    }
                }
            }
        }
        // The hoisted arrays' slots (five each), after the views'.
        let first = n_gslots as usize + regions.len();
        for r in &mut regions {
            if r.spec.is_some() && plain_views_ok(r, ops, bytecode) {
                let binding = |src: ViewSrc| match src {
                    ViewSrc::Global(pc) => match &bytecode[pc] {
                        Op::LoadGlobal { name, .. } => Some(name.as_str()),
                        _ => None,
                    },
                    _ => None,
                };
                for (v, src) in plan_views(r, ops, bytecode, env.n_regs, true) {
                    if feedback_rules_out(r, bytecode, v, false) {
                        continue;
                    }
                    // Registers that all read one global binding share
                    // its array's slots (one entry check).
                    let shared = binding(src).and_then(|n| {
                        r.aviews
                            .iter()
                            .find(|&&(_, _, s)| binding(s) == Some(n))
                            .map(|&(_, k, _)| k)
                    });
                    match shared {
                        Some(k) => r.aviews.push((v, k, src)),
                        None => {
                            r.aviews.push((v, (first + n_view_slots) as u32, src));
                            n_view_slots += 5;
                        }
                    }
                }
            }
        }
        // The speculative integer versions' invariant prefixes: only ops into
        // int registers, reading hoisted views or arrays (whose inline reads
        // walk nothing); their stops are where the loops' back-edges land.
        // And their inner loops' row fills.
        for r in &mut regions {
            let Some(p) = r.int.as_ref().filter(|_| r.spec_int && licm_enabled()) else {
                r.licm.clear();
                continue;
            };
            let hoisted =
                |x: u16| r.views.iter().any(|v| v.0 == x) || r.aviews.iter().any(|v| v.0 == x);
            let cold = &r.cold;
            r.licm.retain_mut(|l| {
                let mut stop = l.head;
                while stop < l.stop {
                    if (stop > l.head && is_target.get(stop).copied().unwrap_or(true))
                        || cold.iter().any(|&(_, f, e)| (f..e).contains(&stop))
                    {
                        break;
                    }
                    let ok = match &bytecode[stop] {
                        Op::GetKey { obj, dst, .. } => hoisted(*obj) && p.has_int(*dst),
                        Op::ArrayLen { arr, dst } => hoisted(*arr) && p.has_int(*dst),
                        op => written_reg(op).is_some_and(|d| p.has_int(d)),
                    };
                    if !ok {
                        break;
                    }
                    stop += 1;
                }
                l.regs.truncate(stop - l.head);
                l.stop = stop;
                stop > l.head
            });
            for l in &r.licm {
                if let Some(t) = is_target.get_mut(l.stop) {
                    *t = true;
                }
                if licm_log() {
                    std::eprintln!(
                        "[licm] loop {}..={}: prefix to {} {:?}",
                        l.head,
                        l.end,
                        l.stop,
                        l.regs
                    );
                }
            }
            let mut fills = Vec::new();
            for &(h, e) in &r.loops {
                // (Only an innermost loop, as an invariant prefix's: an entry
                // at the header of a loop inside it would skip its fills.)
                if r.loops
                    .iter()
                    .any(|&(h2, e2)| (h2, e2) != (h, e) && h <= h2 && e2 <= e)
                {
                    continue;
                }
                let body = &bytecode[h..=e];
                let regs: Vec<u16> = r
                    .views
                    .iter()
                    .chain(r.aviews.iter())
                    .filter(|&&(v, _, src)| {
                        src == ViewSrc::Held
                            && body.iter().any(|op| match op {
                                Op::GetKey { obj, .. }
                                | Op::SetKey { obj, .. }
                                | Op::SetKeyStrict { obj, .. } => *obj == v,
                                Op::ArrayLen { arr, .. } => *arr == v,
                                _ => false,
                            })
                            && !body.iter().any(|op| {
                                let mut hit = written_reg(op) == Some(v);
                                for_each_write(op, &mut |w| hit |= w == v);
                                hit
                            })
                    })
                    .map(|&(v, _, _)| v)
                    .collect();
                if !regs.is_empty() {
                    if licm_log() {
                        std::eprintln!("[licm] loop {h}..={e}: row fills {regs:?}");
                    }
                    fills.push((h, e, regs));
                }
            }
            if rowfill_enabled() {
                r.fills = fills;
            }
        }
        let rmentions = region_mentions(bytecode, &regions, env.n_regs, entries, catches);
        let mut me = Self {
            rmentions,
            ident: ident::identity_regs(bytecode, env.n_regs, env.first_local),
            demote_sites: Vec::new(),
            types,
            ints,
            regions,
            region_of,
            is_target,
            live: None,
            mentions,
            stubs: Vec::new(),
            lazy: Vec::new(),
            lazy_args: Vec::new(),
            fused_skip: vec![0; skip.len()],
            skip,
            cur_pc: 0,
            gslot,
            region_gslots,
            n_gslots: n_gslots as usize,
            gbase: 0,
            env,
            imode: None,
            canonical_nan: NanBox::number(f64::NAN).to_bits(),
            tag_true: NanBox::boolean(true).to_bits(),
            tag_false: NanBox::boolean(false).to_bits(),
            copy: false,
            copy_labels: vec![None; n],
            truthy_ways: Vec::new(),
            truthy_fns: Vec::new(),
            leave_exit: None,
            nest_entries: Vec::new(),
            inner_entries: Vec::new(),
            n_view_slots,
            n_fcarry,
            n_gproof,
            n_pproof,
            n_iproof,
            n_aproof,
            forin_zero: Vec::new(),
            int_labels: vec![None; n + 1],
            ilabels: Vec::new(),
            int_saved: false,
            int_reload: false,
            int_math: None,
            int_post: None,
            int_skip: None,
            int_skip_cold: None,
            int_clean: (0, 0),
            int_clean_ok: false,
            rc_relied: Vec::new(),
            eq_ways: Vec::new(),
            keeps_si_di: Vec::new(),
            int_clobbers: Vec::new(),
            int_keep_check: false,
            math_proofs: Vec::new(),
            plain_lazy: Vec::new(),
            icur: Vec::new(),
            loop_body: Vec::new(),
            dispatches: plan_dispatches(bytecode),
            tdz_repeat: Vec::new(),
        };
        me.icur = (0..n).filter(|&pc| me.iter_hoisted(pc).is_some()).collect();
        me
    }

    /// Allocates the labels of the speculative regions' plain copies.
    pub(super) fn alloc_copy_labels(&mut self, a: &mut X64Assembler) {
        for r in &mut self.regions {
            if r.spec_int
                && let Some(p) = r.int.as_mut()
            {
                for label in &mut self.int_labels[r.head..=r.end] {
                    *label = Some(a.new_label());
                }
                // (Its entry is its header op's label.)
                p.entry = self.int_labels[r.head];
                p.dbl_entry = Some(a.new_label());
            }
        }
        for r in &self.regions {
            if r.spec.is_some() {
                for label in &mut self.copy_labels[r.head..=r.end] {
                    *label = Some(a.new_label());
                }
                for &(h, _) in &r.loops {
                    if !self.inner_entries.iter().any(|e| e.0 == h) {
                        self.inner_entries.push((h, a.new_label()));
                    }
                }
            }
        }
    }

    /// The entry into speculative nest `ri`'s fast version at its inner
    /// header `h`, if it has one.
    fn inner_entry(&self, h: usize) -> Option<Label> {
        self.inner_entries.iter().find(|e| e.0 == h).map(|e| e.1)
    }

    /// The order the generic emitter emits the body in, as `(pc, pass)`
    /// ([`PASS_MAIN`], [`PASS_COPY`], [`PASS_INT`]): every op once, and after
    /// a speculative region its integer version ([`Self::spec_int`]), if it
    /// has one, then its plain copy.
    pub(super) fn schedule(&self, n: usize) -> Vec<(usize, u8)> {
        let mut out = Vec::with_capacity(n);
        for pc in 0..n {
            out.push((pc, PASS_MAIN));
            if let Some(ri) = self.region_at(pc)
                && self.regions[ri].end == pc
                && self.regions[ri].spec.is_some()
            {
                let head = self.regions[ri].head;
                if self.regions[ri].spec_int {
                    out.extend((head..=pc).map(|q| (q, PASS_INT)));
                }
                out.extend((head..=pc).map(|q| (q, PASS_COPY)));
            }
        }
        out
    }

    /// Enters the emission of op `pc` in pass `pass` ([`Self::schedule`]),
    /// and the label to bind there (`labels`: the body's).
    pub(super) fn begin_op(&mut self, labels: &[Label], pc: usize, pass: u8) -> Option<Label> {
        self.copy = pass == PASS_COPY;
        self.imode = None;
        match pass {
            PASS_COPY => self.copy_label(pc),
            PASS_INT => {
                self.imode = self.region_at(pc);
                self.int_labels.get(pc).copied().flatten()
            }
            _ => labels.get(pc).copied(),
        }
    }

    /// Where the body's entry at loop header `pc` (`0`, or an on-stack
    /// replacement) goes: an inner header of a loop nest is entered through
    /// a stub ([`Self::finish`]) that loads the promoted registers live
    /// there, or — in a speculative nest — runs the plain copy from there
    /// (which re-enters the fast version at the nest's own header).
    pub(super) fn entry_label(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        pc: usize,
    ) -> Option<Label> {
        match self.region_at(pc) {
            Some(ri) if self.regions[ri].head != pc => {
                let l = a.new_label();
                self.nest_entries.push((l, pc));
                Some(l)
            }
            _ => labels.get(pc).copied(),
        }
    }

    /// Sets where a back-edge poll that asks the body to leave jumps.
    pub(super) fn set_leave_exit(&mut self, l: Label) {
        self.leave_exit = Some(l);
    }

    /// The plainly lazy activations the op emitted next lies in
    /// (`X64Assembler::plain_lazy_now`), which its stubs take along.
    pub(super) fn set_plain_lazy(&mut self, levels: Vec<super::call_seq::PlainLazy>) {
        self.plain_lazy = levels;
    }

    /// Enters (or leaves) the emission of a speculative region's plain copy.
    /// Whether the generic emitter is emitting a speculative region's plain
    /// copy ([`Self::set_copy`]).
    pub(super) fn is_copy(&self) -> bool {
        self.copy
    }

    pub(super) fn set_copy(&mut self, on: bool) {
        self.copy = on;
        if !on {
            self.imode = None;
        }
    }

    /// Op `pc`'s label in its speculative region's integer version
    /// (`KATAAN_JIT_OPMAP`).
    pub(super) fn int_label(&self, pc: usize) -> Option<Label> {
        self.int_labels.get(pc).copied().flatten()
    }

    /// Op `pc`'s label in its region's plain copy.
    /// The label a throw's handler dispatch enters catch pc `t` at: inside
    /// a speculative region's guard diamond's fallback arm (a leave arm's
    /// own handler, [`iter_arms`]), which only its plain copy has, the
    /// copy's; else `None` (the body's own label).
    pub(super) fn catch_label(&self, t: usize) -> Option<Label> {
        let ri = *self.region_of.get(t)?;
        let r = self.regions.get(ri as usize)?;
        if r.spec.is_none() || !r.cold.iter().any(|&(_, f, e)| f <= t && t < e) {
            return None;
        }
        self.copy_label(t)
    }

    pub(super) fn copy_label(&self, pc: usize) -> Option<Label> {
        self.copy_labels.get(pc).copied().flatten()
    }

    /// How many 8-byte native frame slots the emitted code needs: the
    /// global binding addresses, then one epoch slot per region, then the
    /// hoisted views' ([`Region::views`]).
    pub(super) fn frame_slots(&self) -> usize {
        self.n_gslots
            + self.regions.len()
            + self.n_view_slots
            + self.int_save_slots()
            + self.n_fcarry
            + self.n_gproof
            + self.n_pproof
            + self.n_iproof
            + self.n_aproof
            + self.icur.len()
    }

    /// The frame slot of carried field flag `k` ([`FCarry::flag`]), after
    /// the int GPRs' save slots.
    fn fcarry_disp(&self, k: u32) -> i32 {
        self.gslot_disp(
            (self.n_gslots + self.regions.len() + self.n_view_slots + self.int_save_slots()) as u32
                + k,
        )
    }

    /// The frame slot of run-proved guard `k` ([`GProof::slot`]), after the
    /// carried fields' flags.
    fn gproof_disp(&self, k: u32) -> i32 {
        self.fcarry_disp(self.n_fcarry as u32 + k)
    }

    /// The frame slot of run-proved property site `k` ([`PProof::slot`]),
    /// after the run-proved guards'.
    fn pproof_disp(&self, k: u32) -> i32 {
        self.gproof_disp(self.n_gproof as u32 + k)
    }

    /// The frame slot of run-proved op `k` ([`IProof::slot`]),
    /// after the run-proved property sites'.
    fn iproof_disp(&self, k: u32) -> i32 {
        self.pproof_disp(self.n_pproof as u32 + k)
    }

    /// The frame slot of run-proved answer `k` ([`AProof::slot`]), after
    /// the run-proved ops'.
    fn aproof_disp(&self, k: u32) -> i32 {
        self.iproof_disp(self.n_iproof as u32 + k)
    }

    /// For a hoisted array step `pc` ([`Self::iter_hoisted`]) being emitted
    /// in the fast version: its **cursor slot**, which holds the cursor as
    /// an `i64` (the truncation of the `iter` register's Number, which a
    /// non-Number makes the negative "indefinite" integer). Every entry into
    /// the fast version fills it from the register ([`Self::iter_entry_checks`]),
    /// and inside it only the step writes `iter`, both of them at once: the
    /// step's loop-carried dependency is then an integer increment, not a
    /// round trip through a double.
    pub(super) fn iter_cursor(&self, pc: usize) -> Option<i32> {
        self.iter_hoisted(pc)?;
        let k = self.icur.binary_search(&pc).ok()?;
        Some(self.aproof_disp((self.n_aproof + k) as u32))
    }

    /// For the property read or `key in obj` at `pc` in a speculative
    /// region's fast version (either one): its run proof's frame slot, when
    /// it is a run-proved answer ([`plan_answer_proofs`]). The slot holds
    /// the op's answer once it has given one that the receiver's layout and
    /// chain decide (a key on no object of the chain, for a read) since the
    /// fast version was entered, else `0`: while it holds one, that is the
    /// answer, with no check.
    pub(crate) fn answer_run_proof(&self, pc: usize) -> Option<i32> {
        let ri = self.region_at(pc)?;
        let r = &self.regions[ri];
        if r.spec.is_none() || (self.imode.is_some() && !self.spec_int_mode()) {
            return None;
        }
        let g = r.aproof.iter().find(|g| g.op == pc)?;
        Some(self.aproof_disp(g.slot))
    }

    /// For the `Op::SuperCtor` / `Op::InitFields` / element store at `pc` in
    /// a speculative region's fast version (either one): its run proof's
    /// frame slot, when it is a run-proved op ([`plan_op_proofs`]). The slot
    /// holds the operand's bits once the site's identity memo has hit on
    /// them (the container's heap slot address once the container alone
    /// spared a store the write barrier) since the fast version was
    /// entered, else `u64::MAX` (no value's bits, nor any address): while
    /// the operand (container) equals it, the memo hits (the barrier has
    /// nothing to do).
    pub(crate) fn op_run_proof(&self, pc: usize) -> Option<i32> {
        let ri = self.region_at(pc)?;
        let r = &self.regions[ri];
        if r.spec.is_none() || (self.imode.is_some() && !self.spec_int_mode()) {
            return None;
        }
        let g = r.iproof.iter().find(|g| g.op == pc)?;
        Some(self.iproof_disp(g.slot))
    }

    /// For the property read or write at `pc` in a speculative region's fast
    /// version (either one): its run proof's frame slot, when it is a
    /// run-proved site ([`plan_site_proofs`]). The slot holds the receiver's
    /// heap slot address once the site's receiver checks have passed since
    /// the fast version was entered, or `0`: while it holds one, the site
    /// needs no receiver check.
    pub(crate) fn site_run_proof(&self, pc: usize) -> Option<i32> {
        let ri = self.region_at(pc)?;
        let r = &self.regions[ri];
        if r.spec.is_none() || (self.imode.is_some() && !self.spec_int_mode()) {
            return None;
        }
        let g = r.pproof.iter().find(|g| g.site == pc)?;
        Some(self.pproof_disp(g.slot))
    }

    /// For a compiled `for-in`'s key read or liveness check at `pc`
    /// (`super::forin`), whose loop's `EnumKeys` is at `enum_pc`: whether it
    /// is emitted with the loop's **run proofs** — the fast version of a
    /// speculative region that holds it, the `EnumKeys` before the region
    /// (so the loop's key array and object are registers no op of the
    /// region writes, `forin::plan`), and no op of the region changing the
    /// shape of an object it did not just allocate ([`Region::quiet`]).
    /// Then the key table its site holds (which only Rust code replaces),
    /// once a key read found it the key array's, is that array's for the
    /// rest of the run, and the object, once a liveness check found it of
    /// the table's layout, keeps that layout and its heap slot: the read
    /// takes the table from its frame slot, the check the object's slot
    /// from its own (both emptied by every entry into the fast version,
    /// [`Self::set_forin_zero`]), with no check of either.
    pub(crate) fn forin_run_proof(&self, pc: usize, enum_pc: usize) -> bool {
        let Some(ri) = self.region_at(pc) else {
            return false;
        };
        let r = &self.regions[ri];
        fproof_enabled()
            && r.spec.is_some()
            && !(self.imode.is_some() && !self.spec_int_mode())
            && r.quiet
            && enum_pc < r.head
    }

    /// The frame slots of the compiled `for-in` run proofs
    /// ([`Self::forin_run_proof`]): per key read's pc, the slots to empty
    /// at every entry into its region's fast version.
    pub(crate) fn set_forin_zero(&mut self, z: Vec<(usize, [i32; 2])>) {
        self.forin_zero = z;
    }

    /// Whether the property site at `pc` is a planned run-proved site
    /// ([`plan_site_proofs`]), whichever version is being emitted.
    pub(crate) fn site_proof_planned(&self, pc: usize) -> bool {
        self.region_of.get(pc).is_some_and(|&r| {
            r != u32::MAX && self.regions[r as usize].pproof.iter().any(|g| g.site == pc)
        })
    }

    /// For the inline guard at `pc` in a speculative region's fast version
    /// (either one): its run proof's frame slot, when it is a run-proved
    /// guard ([`plan_run_proofs`]). The slot holds the callee value the
    /// guard identified since the fast version was entered, or `0`: while
    /// it holds one, the guard is a copy of it into the callee slot.
    pub(crate) fn guard_run_proof(&self, pc: usize) -> Option<i32> {
        let ri = self.region_at(pc)?;
        let r = &self.regions[ri];
        if r.spec.is_none() || (self.imode.is_some() && !self.spec_int_mode()) {
            return None;
        }
        let g = r.gproof.iter().find(|g| g.guard == pc)?;
        Some(self.gproof_disp(g.slot))
    }

    /// The frame slots an integer version of a speculative region saves its
    /// int registers in around a generic op ([`Self::int_save`]): one per
    /// int GPR, after the hoisted views'.
    fn int_save_slots(&self) -> usize {
        // (Then the frame slots the int registers without a GPR live in: a
        // numeric nest's integer version has those too.)
        self.regions
            .iter()
            .filter_map(|r| r.int.as_ref().filter(|p| r.spec_int || p.n_mem > 0))
            .map(|p| int32::N_GPRS + p.n_mem)
            .max()
            .unwrap_or(0)
    }

    /// The frame slot int GPR number `i` is saved in (from
    /// [`int32::N_GPRS`] on: the int registers' frame slots).
    fn int_save_disp(&self, i: usize) -> i32 {
        self.gslot_disp((self.n_gslots + self.regions.len() + self.n_view_slots + i) as u32)
    }

    /// For a typed-array element op `pc` (`GetElem` / `SetElem` /
    /// `ArrayLen`) in a speculative region's fast version, on receiver
    /// register `r`: its hoisted view's slots, when the region hoists `r`
    /// ([`plan_views`]). Its entry check filled them (see
    /// [`super::typed::ViewSlots`]).
    pub(super) fn hoisted_view(&self, pc: usize, r: u16) -> Option<super::typed::ViewSlots> {
        let ri = self.region_at(pc)?;
        self.regions[ri].spec.as_ref()?;
        let mut v = self.hoisted_view_slots(ri, r)?;
        // (A register known to hold the value the entry check found, a
        // global binding's just read: no compare. Should the entry have found
        // no view there, the fast length is `0` and the kind slot `NO_VIEW`,
        // which every general path tests.)
        if v.held.is_some()
            && let Some(&(_, _, src)) = self.regions[ri].views.iter().find(|x| x.0 == r)
            && (self.src_known_at(ri, pc, r, src) || self.row_known(pc, r))
        {
            v.held = None;
        }
        Some(v)
    }

    /// Whether at op `pc` of the integer version being emitted, register
    /// `r` holds the array (or view) its hoisted slots hold, if any: `pc`
    /// lies in an inner loop whose entry filled them from `r`, which the
    /// loop does not write ([`Region::fills`]).
    pub(super) fn row_known(&self, pc: usize, r: u16) -> bool {
        let Some(ri) = self.imode else {
            return false;
        };
        self.regions[ri].fills.iter().any(|&(h, e, ref regs)| {
            h <= pc
                && pc <= e
                && regs.contains(&r)
                && self.loop_body.iter().any(|b| b.0 == h && b.2)
        })
    }

    /// Whether at op `pc` of region `ri`'s fast version, register `r`
    /// (hoisted from `src`) holds the value its entry check found: always
    /// for one no op of the region writes ([`ViewSrc::Fixed`]); for a global
    /// binding's reads ([`ViewSrc::Global`]), when such a read into `r` comes
    /// a few ops before, with no join and no other write of `r` between.
    fn src_known_at(&self, ri: usize, pc: usize, r: u16, src: ViewSrc) -> bool {
        match src {
            ViewSrc::Fixed => true,
            ViewSrc::Global(g) => {
                let Some(Op::LoadGlobal { name: n, .. }) = self.bc(g) else {
                    return false;
                };
                let head = self.regions[ri].head;
                let (mut d, mut u) = (Vec::new(), Vec::new());
                let mut q = pc;
                for _ in 0..8 {
                    if q <= head || self.is_target.get(q).copied().unwrap_or(true) {
                        return false;
                    }
                    q -= 1;
                    let Some(o) = self.bc(q) else {
                        return false;
                    };
                    if let Op::LoadGlobal { name, dst, .. } = o
                        && *dst == r
                    {
                        return name == n;
                    }
                    def_use(o, &mut d, &mut u);
                    let mut hit = d.contains(&r) || written_reg(o) == Some(r);
                    for_each_write(o, &mut |w| hit |= w == r);
                    if hit {
                        return false;
                    }
                }
                false
            }
            ViewSrc::Held | ViewSrc::Alias(_) => false,
        }
    }

    /// Whether register `r` may be live on entry to header `h` of region
    /// `ri` (its own, or an inner loop's of a nest): `false` only when the
    /// region's liveness says it is not.
    fn live_at_header(&self, ri: usize, h: usize, r: u16) -> bool {
        let reg = &self.regions[ri];
        if !reg.generic {
            return true;
        }
        if h == reg.head {
            return reg.live_head.contains(&r);
        }
        reg.live_inner
            .iter()
            .find(|x| x.0 == h)
            .is_none_or(|x| x.1.contains(&r))
    }

    /// Speculative region `ri`'s hoisted views' entry checks (see
    /// [`super::typed::ViewSlots`]), at a point where nothing promoted is
    /// live and the register file is up to date: on entry to its header
    /// `at` (the region's, or an inner loop's). A register the region writes
    /// that is not live there (written before it is read) gets no check: its
    /// slots only say there is no view (an access compares the register
    /// with them first). Clobbers `rax`, `rcx`, `rdx`, `r8`..`r11`.
    fn hoist_views(&self, a: &mut X64Assembler, ri: usize, at: usize) {
        // The entry-hoisted global reads ([`plan_hoisted_globals`]): their
        // registers from the bindings (`spec_globals_ready` just proved
        // the addresses filled). Not one the fast version leaves out anyway
        // (`spec_global`), when it has no integer version, whose own
        // reads may differ. Clobbers `rax`.
        for &pc in &self.regions[ri].ghoist {
            if self.regions[ri].int.is_none()
                && (self.math_load_dead(pc) || self.sunk_load(pc) || self.callee_load_sunk(pc))
            {
                continue;
            }
            if let (Some(&Op::LoadGlobal { dst, .. }), Some(&k)) = (self.bc(pc), self.gslot.get(pc))
                && k != u32::MAX
            {
                a.load_rax(self.gslot_disp(k));
                a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                a.store_rax(disp(dst));
            }
        }
        let l = super::compute_jit_layout();
        let av = &self.regions[ri].aviews;
        for (i, &(r, k, src)) in av.iter().enumerate() {
            // (Slots shared by an earlier register are filled already.)
            if av[..i].iter().any(|&(_, k2, _)| k2 == k) {
                continue;
            }
            let from = match src {
                ViewSrc::Global(pc) => match self.gslot.get(pc) {
                    Some(&g) if g != u32::MAX => {
                        super::typed::HoistFrom::Binding(self.gslot_disp(g))
                    }
                    _ => super::typed::HoistFrom::Reg(disp(r)),
                },
                ViewSrc::Alias(s) => super::typed::HoistFrom::Reg(disp(s)),
                _ => super::typed::HoistFrom::Reg(disp(r)),
            };
            let s = ArraySlots {
                held: self.gslot_disp(k),
                len: self.gslot_disp(k + 1),
                base: self.gslot_disp(k + 2),
                lend: self.gslot_disp(k + 3),
                wb: self.gslot_disp(k + 4),
            };
            if src == ViewSrc::Held && !self.live_at_header(ri, at, r) {
                // (No register holds the empty key; the count `0` rejects
                // every index of an access that does not compare.)
                a.g_movabs(
                    super::call_seq::r::RAX,
                    super::RECV_CACHE_EMPTY as i64 as u64,
                );
                a.g_store(super::call_seq::r::RBP, s.held, super::call_seq::r::RAX);
                a.g_store_imm32(super::call_seq::r::RBP, s.len, 0);
                continue;
            }
            a.p_hoist_array(l, self.env.realm, from, s);
        }
        if self.regions[ri].views.is_empty() {
            return;
        }
        let t = super::typed::typed_layout();
        for &(r, _, src) in &self.regions[ri].views {
            let Some(v) = self.hoisted_view_slots(ri, r) else {
                continue;
            };
            // A global binding's value through its op's validated address
            // (`spec_globals_ready` just proved them all filled).
            let from = match src {
                ViewSrc::Global(pc) => match self.gslot.get(pc) {
                    Some(&k) if k != u32::MAX => {
                        super::typed::HoistFrom::Binding(self.gslot_disp(k))
                    }
                    _ => super::typed::HoistFrom::Reg(disp(r)),
                },
                ViewSrc::Alias(s) => super::typed::HoistFrom::Reg(disp(s)),
                _ => super::typed::HoistFrom::Reg(disp(r)),
            };
            a.t_hoist(l, t, self.env.realm, from, v);
        }
    }

    /// For an element read or `.length` op `pc` in a speculative region's
    /// fast version, on receiver register `r`: its hoisted array's slots,
    /// when the region hoists `r` ([`plain_views_ok`]).
    pub(super) fn hoisted_array(&self, pc: usize, r: u16) -> Option<ArraySlots> {
        let ri = self.region_at(pc)?;
        self.regions[ri].spec.as_ref()?;
        let &(_, k, _) = self.regions[ri].aviews.iter().find(|v| v.0 == r)?;
        Some(ArraySlots {
            held: self.gslot_disp(k),
            len: self.gslot_disp(k + 1),
            base: self.gslot_disp(k + 2),
            lend: self.gslot_disp(k + 3),
            wb: self.gslot_disp(k + 4),
        })
    }

    /// Whether register `r` is dead past region op `pc` (not live on entry
    /// to `pc + 1`, its only successor): known only for a body that branches
    /// inside itself ([`Region::live`]), else `false`.
    pub(super) fn dead_after(&self, pc: usize, r: u16) -> bool {
        let Some(ri) = self.region_at(pc) else {
            return false;
        };
        let rg = &self.regions[ri];
        rg.live_words != 0 && pc < rg.end && !rg.live_at(pc + 1, r)
    }

    /// For the append in place of an `a.push(x)` at op `pc` of a speculative
    /// region's fast version ([`spec_push_op`]), receiver register `recv`:
    /// to `miss` when the receiver is the array one of the region's hoisted
    /// arrays holds ([`ArraySlots::held`]), whose count the append would
    /// change under its slots. Clobbers `rax`.
    pub(super) fn push_held_checks(&self, a: &mut X64Assembler, pc: usize, recv: u16, miss: Label) {
        let Some(ri) = self.region_at(pc) else {
            return;
        };
        let av = &self.regions[ri].aviews;
        let mut loaded = false;
        for (i, &(_, k, _)) in av.iter().enumerate() {
            if av[..i].iter().any(|&(_, k2, _)| k2 == k) {
                continue;
            }
            if !loaded {
                a.load_rax(disp(recv));
                loaded = true;
            }
            a.g_cmp_mem(
                super::call_seq::r::RAX,
                super::call_seq::r::RBP,
                self.gslot_disp(k),
            );
            a.jcc(CC_E, miss);
        }
    }

    /// For an element read or `.length` op `pc` on a hoisted array
    /// ([`hoisted_array`](Self::hoisted_array)) in the fast version, whose
    /// receiver register `r` is known to hold the value the entry check
    /// found: a register no op of the region writes ([`ViewSrc::Fixed`]),
    /// or one of a global binding's reads ([`ViewSrc::Global`]) that the
    /// op right before (no join between) wrote. `r` then is the held array
    /// exactly when the entry found an array at all: the op tests that
    /// slot (or, for an element read, only the bounds, the count `0` when
    /// none) instead of comparing the register.
    pub(super) fn hoisted_array_known(&self, pc: usize, r: u16) -> bool {
        !self.copy && self.imode.is_none() && self.array_known_fast(pc, r)
    }

    /// [`hoisted_array_known`](Self::hoisted_array_known) for the fast
    /// version, whichever version is being emitted.
    fn array_known_fast(&self, pc: usize, r: u16) -> bool {
        if self.hoisted_array(pc, r).is_none() {
            return false;
        }
        let Some(ri) = self.region_at(pc) else {
            return false;
        };
        let Some(&(_, _, src)) = self.regions[ri].aviews.iter().find(|v| v.0 == r) else {
            return false;
        };
        self.src_known_at(ri, pc, r, src)
    }

    /// For an array iteration's step `pc` (`IterNext`) in a speculative
    /// region's fast version: its array's hoisted slots, when the step can
    /// run there by index with no receiver walk and no `done` test — its
    /// array register (`next`) one no op of the region writes, hoisted
    /// ([`array_known_fast`](Self::array_known_fast)); the loop test right
    /// after it ([`iter_step_body`](Self::iter_step_body)'s shape) leaving
    /// the region on `done`; no other op of the region writing `done`, and
    /// none of the step's registers promoted. Every entry into the fast
    /// version then checks `done` is not `true` ([`Self::iter_entry_checks`]),
    /// and inside it only the step's end path latches it, which leaves.
    pub(super) fn iter_hoisted(&self, pc: usize) -> Option<ArraySlots> {
        if self.copy || self.imode.is_some() {
            return None;
        }
        self.iter_fast(pc)?;
        let Some(&Op::IterNext { next, .. }) = self.bc(pc) else {
            return None;
        };
        self.hoisted_array(pc, next)
    }

    /// [`iter_hoisted`](Self::iter_hoisted)'s conditions, whichever version
    /// is being emitted: the step's `done` register.
    fn iter_fast(&self, pc: usize) -> Option<u16> {
        let &Op::IterNext {
            dst,
            done,
            iter,
            next,
        } = self.bc(pc)?
        else {
            return None;
        };
        let n = self.env.n_regs;
        let ri = self.region_at(pc)?;
        let r = &self.regions[ri];
        r.spec.as_ref()?;
        let (Some(&Op::Not { dst: t, a: na }), Some(&Op::JumpIfFalse { cond, target })) =
            (self.bc(pc + 1), self.bc(pc + 2))
        else {
            return None;
        };
        let regs_ok = [dst, done, iter, next].iter().all(|&x| (x as usize) < n)
            && usize::from(next) == usize::from(iter) + 1
            && dst != done
            && dst != iter
            && done != iter
            && ![dst, done, iter].contains(&next)
            && !r.slots.iter().any(|s| [dst, done, iter].contains(&s.reg));
        let test_ok = na == done
            && cond == t
            && t != done
            && self.mentions_at(t, pc) == 2
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && !self.is_target.get(pc + 2).copied().unwrap_or(true)
            && self.ty(pc, done) == T_BOOL
            && pc + 3 <= r.end
            && (target < r.head || target > r.end);
        if !regs_ok || !test_ok || !self.array_known_fast(pc, next) {
            return None;
        }
        // No other op of the region writes `done`.
        let (mut d, mut u) = (Vec::new(), Vec::new());
        let others = (r.head..=r.end).filter(|&q| q != pc).any(|q| {
            self.bc(q).is_none_or(|o| {
                def_use(o, &mut d, &mut u);
                d.contains(&done) || written_reg(o) == Some(done)
            })
        });
        (!others).then_some(done)
    }

    /// Region `ri`'s hoisted steps' entry checks ([`Self::iter_hoisted`]):
    /// `done` not `true`, else to `copy`; and their cursor slots filled
    /// ([`Self::iter_cursor`]). Clobbers `rax`, `xmm0`.
    fn iter_entry_checks(&self, a: &mut X64Assembler, ri: usize, copy: Label) {
        let r = &self.regions[ri];
        for pc in r.head..=r.end {
            if let Some(done) = self.iter_fast(pc) {
                a.load_rax(disp(done));
                a.cmp_rax_const(self.tag_true);
                a.jcc(CC_E, copy);
                // (The cursor slot, from the cursor register.)
                if let (Ok(k), Some(&Op::IterNext { iter, .. })) =
                    (self.icur.binary_search(&pc), self.bc(pc))
                {
                    a.movsd_xmm0_mem(disp(iter));
                    a.cvttsd2si_rax_xmm0();
                    a.store_rax(self.aproof_disp((self.n_aproof + k) as u32));
                }
            }
        }
    }

    /// Whether the fast version's `LoadGlobal` at `pc` is
    /// **sunk** into the next op: an element read or `.length` on its
    /// register, a hoisted array known held there
    /// ([`hoisted_array_known`](Self::hoisted_array_known)), is the only
    /// other op naming that register (not promoted), so the fast path needs
    /// no value in it — only the op's other paths, which load it first
    /// ([`materialize_sunk`](Self::materialize_sunk)).
    pub(super) fn sunk_load(&self, pc: usize) -> bool {
        let Some(&Op::LoadGlobal { dst, .. }) = self.bc(pc) else {
            return false;
        };
        let Some(ri) = self.region_at(pc) else {
            return false;
        };
        let used = match self.bc(pc + 1) {
            Some(&Op::GetKey { obj, .. }) => obj == dst,
            Some(&Op::ArrayLen { arr, .. }) => arr == dst,
            _ => false,
        };
        used && self.region_at(pc + 1) == Some(ri)
            && self.mentions_at(dst, pc) == 2
            && !self.regions[ri].slots.iter().any(|s| s.reg == dst)
            && self.array_known_fast(pc + 1, dst)
    }

    /// At the start of the non-hoisted paths of op `pc` (see
    /// [`sunk_load`](Self::sunk_load)): the sunk `LoadGlobal` before it,
    /// its binding's value into its register. Clobbers `rax`.
    /// For the inlined plain call's guard at `g`, emitted now in a fast
    /// version where its run proof ([`plan_run_proofs`]) holds: the
    /// `LoadGlobal` of its callee a few ops before it, when that load is
    /// **sunk** into the guard. The callee register is named only there, by
    /// the guard and by the guard's call (the fallback arm, which the fast
    /// version leaves out), is not promoted, and only loads, constants and
    /// moves of other registers lie in between, which no branch enters:
    /// the guard is the one reader, and once its proof holds it reads
    /// nothing. Its own code (out of line, once per run) loads the binding
    /// first ([`materialize_callee`](Self::materialize_callee)).
    pub(crate) fn sunk_callee_load(&self, g: usize) -> Option<usize> {
        if self.copy {
            return None;
        }
        self.guard_run_proof(g)?;
        let ri = self.region_at(g)?;
        let Some(&Op::InlineGuard { callee, call, .. }) = self.bc(g) else {
            return None;
        };
        if !matches!(self.bc(call), Some(Op::CallValue { callee: c, .. }) if *c == callee)
            || self.mentions.get(callee as usize) != Some(&3)
            || self.regions[ri].slots.iter().any(|s| s.reg == callee)
            || self.is_int(callee)
        {
            return None;
        }
        let (mut d, mut u) = (Vec::new(), Vec::new());
        for q in (g.saturating_sub(4)..g).rev() {
            if self.region_at(q) != Some(ri) || self.is_target.get(q + 1).copied().unwrap_or(true) {
                return None;
            }
            let o = self.bc(q)?;
            match o {
                Op::LoadGlobal { dst, .. } if *dst == callee => {
                    return self
                        .gslot
                        .get(q)
                        .is_some_and(|&k| k != u32::MAX)
                        .then_some(q);
                }
                Op::LoadGlobal { .. } | Op::LoadConst { .. } | Op::Move { .. } => {
                    def_use(o, &mut d, &mut u);
                    if d.contains(&callee) || written_reg(o) == Some(callee) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        None
    }

    /// Whether the fast version's `LoadGlobal` at `pc` is sunk into a guard
    /// after it ([`sunk_callee_load`](Self::sunk_callee_load)).
    fn callee_load_sunk(&self, pc: usize) -> bool {
        (pc + 1..pc + 5).any(|g| self.sunk_callee_load(g) == Some(pc))
    }

    /// In the inlined call's guard at `g`, before its code reads the callee
    /// register: the sunk `LoadGlobal` ([`sunk_callee_load`](Self::sunk_callee_load)),
    /// its binding's value into that register. Clobbers `rax`.
    pub(crate) fn materialize_callee(&self, a: &mut X64Assembler, g: usize) {
        let Some(q) = self.sunk_callee_load(g) else {
            return;
        };
        let (Some(&Op::LoadGlobal { dst, .. }), Some(&k)) = (self.bc(q), self.gslot.get(q)) else {
            return;
        };
        a.load_rax(self.gslot_disp(k));
        a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
        a.store_rax(disp(dst));
    }

    pub(super) fn materialize_sunk(&self, a: &mut X64Assembler, pc: usize) {
        if pc == 0 || !self.sunk_load(pc - 1) {
            return;
        }
        let (Some(&Op::LoadGlobal { dst, .. }), Some(&k)) =
            (self.bc(pc - 1), self.gslot.get(pc - 1))
        else {
            return;
        };
        a.load_rax(self.gslot_disp(k));
        a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
        a.store_rax(disp(dst));
    }

    /// Takes the element and `.length` sites on a hoisted array
    /// ([`hoisted_array`](Self::hoisted_array)) out of the receiver cache
    /// (their fast path walks nothing, so fills nothing), and with them
    /// every site that takes a way as filled by one of them.
    pub(super) fn drop_hoisted_array_sites(
        &self,
        ops: &[GenericOp],
        rc: &mut super::recv_cache::RecvPlan,
    ) {
        let mut dropped = alloc::vec![false; rc.sites.len()];
        for (pc, op) in ops.iter().enumerate() {
            let recv = match (*op, self.bc(pc)) {
                (GenericOp::GetElem { obj, .. } | GenericOp::SetElem { obj, .. }, _) => obj,
                (GenericOp::ArrayLen { arr, .. }, _) => arr,
                (GenericOp::Interp { .. }, Some(&Op::IterNext { next, .. }))
                    if self.iter_fast(pc).is_some() =>
                {
                    next
                }
                _ => continue,
            };
            if self.hoisted_array(pc, recv).is_some()
                && let Some(s) = rc.sites.get_mut(pc)
                && s.is_some()
            {
                *s = None;
                dropped[pc] = true;
            }
        }
        let mut changed = dropped.iter().any(|&d| d);
        while changed {
            changed = false;
            for pc in 0..rc.sites.len() {
                if let Some(p) = rc.sites[pc]
                    && p.known
                    && p.pred
                        .is_some_and(|q| dropped.get(q).copied().unwrap_or(false))
                {
                    rc.sites[pc] = None;
                    dropped[pc] = true;
                    changed = true;
                }
            }
        }
    }

    fn hoisted_view_slots(&self, ri: usize, r: u16) -> Option<super::typed::ViewSlots> {
        let &(_, k, src) = self.regions[ri].views.iter().find(|v| v.0 == r)?;
        Some(super::typed::ViewSlots {
            kind: self.gslot_disp(k),
            len: self.gslot_disp(k + 1),
            base: self.gslot_disp(k + 2),
            flen: self.gslot_disp(k + 3),
            held: (src != ViewSrc::Fixed).then(|| self.gslot_disp(k + 4)),
            hint: self.view_hint(ri, r),
        })
    }

    /// The kind region `ri`'s accesses of hoisted view register `r` test
    /// first: the one `r` held when the body was compiled
    /// (`typed::kind_hint`), else the one the region's element access
    /// sites of `r` all saw (`typed::site_kind`), else none.
    fn view_hint(&self, ri: usize, r: u16) -> u8 {
        use super::typed::{NO_VIEW, kind_hint, site_kind};
        let h = kind_hint(r);
        if h != NO_VIEW {
            return h;
        }
        let (head, end) = (self.regions[ri].head, self.regions[ri].end);
        let mut seen = NO_VIEW;
        for pc in head..=end {
            let obj = match self.bc(pc) {
                Some(
                    Op::GetKey { obj, .. } | Op::SetKey { obj, .. } | Op::SetKeyStrict { obj, .. },
                ) => *obj,
                _ => continue,
            };
            if obj != r {
                continue;
            }
            match crate::ic::elem_fb::typed_kind(site_kind(pc)) {
                Some(k) if seen == NO_VIEW || seen == k => seen = k,
                Some(_) => return NO_VIEW,
                None => {}
            }
        }
        if seen != NO_VIEW {
            return seen;
        }
        // A global binding's view, read in a loop that had not run when the
        // body was compiled (a function's second loop nest): what the
        // function's other accesses of that binding's reads saw.
        let Some(&(_, _, ViewSrc::Global(g))) = self.regions[ri].views.iter().find(|v| v.0 == r)
        else {
            return NO_VIEW;
        };
        let Some(Op::LoadGlobal { name, .. }) = self.bc(g) else {
            return NO_VIEW;
        };
        let n = self.env.bytecode_len;
        let regs: Vec<u16> = (0..n)
            .filter_map(|q| match self.bc(q) {
                Some(Op::LoadGlobal { dst, name: m, .. }) if m == name => Some(*dst),
                _ => None,
            })
            .collect();
        let loads = |o: u16| regs.contains(&o);
        for pc in 0..n {
            let obj = match self.bc(pc) {
                Some(
                    Op::GetKey { obj, .. } | Op::SetKey { obj, .. } | Op::SetKeyStrict { obj, .. },
                ) => *obj,
                _ => continue,
            };
            let k = match crate::ic::elem_fb::typed_kind(site_kind(pc)) {
                Some(k) => k,
                None => match kind_hint(obj) {
                    NO_VIEW => continue,
                    k => k,
                },
            };
            if !loads(obj) {
                continue;
            }
            if seen != NO_VIEW && seen != k {
                return NO_VIEW;
            }
            seen = k;
        }
        seen
    }

    /// The frame slots the prologue must empty: the epoch slots of the
    /// regions with global ops (an empty slot is no epoch, so the first
    /// entry validates afresh).
    pub(super) fn entry_clear_slots(&self) -> Vec<i32> {
        (0..self.regions.len())
            .filter(|&ri| !self.region_gslots[ri].is_empty())
            .map(|ri| self.gslot_disp((self.n_gslots + ri) as u32))
            .collect()
    }

    /// Whether op `pc` lies in a promoted loop region (whose code this
    /// emitter owns).
    pub(super) fn in_region(&self, pc: usize) -> bool {
        !self.copy && self.region_of.get(pc).is_some_and(|&r| r != u32::MAX)
    }

    /// Whether `pc` lies in a promoted loop region, whichever version is
    /// being emitted (its registers may be held in SSE registers there).
    pub(super) fn in_any_region(&self, pc: usize) -> bool {
        self.region_of.get(pc).is_some_and(|&r| r != u32::MAX)
    }

    /// Whether `pc` lies in a speculative promoted loop region, whichever
    /// version is being emitted: such an op is emitted more than once
    /// ([`Self::schedule`]), and its slow paths leave for another version.
    /// [`NumEnv::alloc_inline`] at `pc`.
    pub(super) fn sa(&self, pc: usize) -> u8 {
        sa_at(&self.env.alloc_inline, pc)
    }

    /// Whether `pc` is an inlined call's guard whose test is a guard
    /// diamond's ([`guard_diamonds`]) in a speculative region: in the fast
    /// version its miss leaves for the plain copy.
    pub(super) fn cold_guard(&self, pc: usize) -> bool {
        self.region_of.get(pc).is_some_and(|&r| {
            r != u32::MAX && {
                let r = &self.regions[r as usize];
                r.spec.is_some() && r.cold.iter().any(|c| c.0 == pc + 1)
            }
        })
    }

    pub(super) fn in_any_spec(&self, pc: usize) -> bool {
        self.region_of
            .get(pc)
            .is_some_and(|&r| r != u32::MAX && self.regions[r as usize].spec.is_some())
    }

    /// Where those frame slots start: slot `k` is at `[rbp + base - 8(k+1)]`.
    /// Whether region op `pc` is a forward `JumpIfFalse` this emitter tests
    /// with [`Self::branch_if_false`]'s general path (its condition neither
    /// a proven Number nor a boolean): the receiver cache may give it a way,
    /// which an object condition then fills (see [`TruthyWay`]).
    pub(super) fn truthy_cacheable(&self, pc: usize, ops: &[GenericOp]) -> bool {
        matches!(ops.get(pc), Some(&GenericOp::JumpIfFalse { cond, target })
            if target > pc && self.in_region(pc) && self.ty(pc, cond) != T_NUM && self.ty(pc, cond) != T_BOOL)
    }

    /// Which ops' receiver-cache ways later sites rely on (per pc).
    pub(super) fn set_rc_relied(&mut self, relied: Vec<bool>) {
        self.rc_relied = relied;
    }

    /// Per pc, the receiver-cache way a strict equality's walk of an
    /// object first operand fills (`recv_cache::plan`'s fill-only sites).
    pub(super) fn set_eq_ways(&mut self, ways: Vec<Option<EqWay>>) {
        self.eq_ways = ways;
    }

    /// Which property ops' code keeps `rsi` and `rdi` on every path of a
    /// speculative region's fast version (per pc): a compiled-in layout's
    /// read or in-place write, whose slow paths there leave the version
    /// (their walks clobber `r8`/`r10`, a store's barrier check `r8`-`r11`,
    /// and nothing of it `rsi`/`rdi`). The integer version saves no int
    /// register around one where only those two are live
    /// (`int32::emit_spec_int_op`).
    pub(super) fn set_keeps_si_di(&mut self, keeps: Vec<bool>) {
        self.keeps_si_di = keeps;
    }

    /// Whether op `pc` keeps `rsi` and `rdi` ([`Self::set_keeps_si_di`]).
    pub(super) fn keeps_si_di(&self, pc: usize) -> bool {
        self.keeps_si_di.get(pc).copied().unwrap_or(false)
    }

    /// Per pc: the int GPRs (bits by their index in `int32::GPRS`) the
    /// generic emitter's code for the op may clobber on a path that comes
    /// back to the speculative region's fast version or leaves it (every
    /// other path leaving it, where the leave reads the GPRs in place);
    /// [`GPR_ALL`] for an op not so analysed. The integer version saves
    /// none around an op none of whose live int GPRs is in its mask
    /// (`int32::emit_spec_int_op`).
    pub(super) fn set_int_clobbers(&mut self, masks: Vec<u8>) {
        self.int_clobbers = masks;
    }

    /// Op `pc`'s mask of [`Self::set_int_clobbers`].
    pub(super) fn int_clobbers(&self, pc: usize) -> u8 {
        self.int_clobbers.get(pc).copied().unwrap_or(GPR_ALL)
    }

    /// The receiver-cache ways of the region truthiness tests (per pc).
    pub(super) fn set_truthy_fns(&mut self, fns: Vec<Option<i32>>) {
        self.truthy_fns = fns;
    }

    pub(super) fn set_truthy_ways(&mut self, ways: Vec<Option<TruthyWay>>) {
        self.truthy_ways = ways;
    }

    pub(super) fn set_frame_base(&mut self, base: i32) {
        self.gbase = base;
    }

    fn gslot_disp(&self, k: u32) -> i32 {
        self.gbase - 8 * (k as i32 + 1)
    }

    /// Drops the region's validated global binding addresses (after a call:
    /// Rust code may have moved or retired them, or changed what they mean).
    fn zero_globals(&self, a: &mut X64Assembler, reg: Option<usize>) {
        let Some(ri) = reg else { return };
        for &k in &self.region_gslots[ri] {
            a.mov_frame_zero(self.gslot_disp(k));
        }
    }

    /// After a slow path's call: drops the region's validated global
    /// binding addresses only when the global binding epoch is no longer the
    /// one the region noted (then noting it), as every call the generic
    /// emitter makes in such a region does (`recheck_globals_after_call`):
    /// Rust code that may move a binding or change what its address means
    /// bumps the epoch, so the addresses stay valid exactly as long as it does
    /// not change. Dropping them unconditionally made a loop whose every
    /// iteration takes some slow path (a `===` of two objects, a truthiness
    /// test of one) validate each of its globals afresh every iteration
    /// (`jit_helper_global_ref`). A speculative region's still are dropped.
    /// Clobbers `r11` and the flags.
    fn recheck_globals(&self, a: &mut X64Assembler, reg: Option<usize>) {
        let Some(ri) = reg else { return };
        if self.region_gslots[ri].is_empty() {
            return;
        }
        if self.regions[ri].spec.is_some() {
            self.zero_globals(a, reg);
            return;
        }
        let noted = self.gslot_disp((self.n_gslots + ri) as u32);
        let keep = a.new_label();
        a.g_load_abs(
            super::call_seq::r::R11,
            crate::env::global_binding_epoch_addr() as u64,
        );
        a.raw(&[0x4c, 0x3b, 0x9d]); // cmp r11, [rbp + noted]
        a.raw(&noted.to_le_bytes());
        a.jcc(CC_E, keep);
        a.raw(&[0x4c, 0x89, 0x9d]); // mov [rbp + noted], r11
        a.raw(&noted.to_le_bytes());
        self.zero_globals(a, reg);
        a.bind(keep);
    }

    /// Keeps region `ri`'s validated global binding addresses across a
    /// region entry or a back-edge poll while the global binding epoch they
    /// were validated under is current, else drops them (and notes the
    /// current epoch). Only Rust code changes the epoch, and the addresses
    /// stay valid exactly as long as it does not (`jit_helper_global_ref`'s
    /// contract, which the body's own global binding cache relies on too).
    /// Every slot was filled at or after the epoch the region noted, as the
    /// epoch only grows and every call in the region drops them all: a
    /// noted epoch that is still current proves every filled slot current.
    ///
    /// With `validate` (a speculative region, from a point where no
    /// promoted register is live yet: the entry before its loads, or a
    /// back-edge poll's before the reload), a changed epoch also validates
    /// every slot afresh (`jit_helper_global_ref`, which leaves a binding
    /// that does not qualify empty) — so the fast version, whose own
    /// validation leaves for the plain copy, finds them filled. Clobbers
    /// `rax`, `r11` (and, validating, every caller-saved register).
    fn refresh_globals(&self, a: &mut X64Assembler, ri: usize, validate: bool) {
        if self.region_gslots[ri].is_empty() {
            return;
        }
        let keep = a.new_label();
        let noted = self.gslot_disp((self.n_gslots + ri) as u32);
        a.movabs_r11(crate::env::global_binding_epoch_addr() as i64);
        a.raw(&[0x49, 0x8b, 0x03]); // mov rax, [r11]
        a.cmp_rax_mem(noted);
        a.jcc(CC_E, keep);
        a.g_store(super::call_seq::r::RBP, noted, RAX);
        self.zero_globals(a, Some(ri));
        if !validate && let Some((pn, entries)) = self.persisted_region_gslots(ri) {
            // The addresses another activation validated under this very
            // epoch (`super::global_persist::region_persist`).
            a.gp_restore_rax(self.env.persist, pn, &entries, keep);
        }
        if validate {
            // The addresses another activation validated under this very
            // epoch, when the region's global ops are all reads
            // (`super::global_persist`).
            let persisted = self.persisted_gslots(ri);
            if let Some((pn, entries)) = &persisted {
                a.gp_restore(self.env.persist, *pn, entries, keep);
            }
            let r = &self.regions[ri];
            for pc in r.head..=r.end {
                let k = self.gslot.get(pc).copied().unwrap_or(u32::MAX);
                if k == u32::MAX {
                    continue;
                }
                let op_ptr = self.env.bytecode.wrapping_add(pc) as i64;
                a.mov_rdi_r15();
                a.movabs_argreg(1, op_ptr);
                a.movabs_rax(self.env.global_ref as i64);
                a.call_rax();
                a.store_rax(self.gslot_disp(k));
            }
            // (Validating ran Rust code: its epoch is the one noted only if
            // it did not change it.)
            a.movabs_r11(crate::env::global_binding_epoch_addr() as i64);
            a.raw(&[0x49, 0x8b, 0x03]); // mov rax, [r11]
            a.cmp_rax_mem(noted);
            match &persisted {
                Some((pn, entries)) => {
                    let failed = a.new_label();
                    a.jcc(CC_NE, failed);
                    a.gp_save_all(self.env.persist, *pn, entries, noted);
                    a.jmp(keep);
                    a.bind(failed);
                }
                None => a.jcc(CC_E, keep),
            }
            self.zero_globals(a, Some(ri));
            a.store_empty(noted);
        }
        a.bind(keep);
    }

    /// Region `ri`'s persistent global binding entries, when its global ops
    /// are all reads and the body's array has room: the word its epoch is
    /// noted at, and per global op its `(word, frame displacement)`. (The
    /// array's words past the body's own cache: one epoch per region, then
    /// one per global slot.)
    fn persisted_gslots(&self, ri: usize) -> Option<(usize, Vec<(usize, i32)>)> {
        use super::global_persist::{BODY_WORDS, LEN};
        if self.env.persist == 0 || BODY_WORDS + self.regions.len() + self.n_gslots > LEN {
            return None;
        }
        let r = &self.regions[ri];
        let mut entries = Vec::new();
        for pc in r.head..=r.end {
            let k = self.gslot.get(pc).copied().unwrap_or(u32::MAX);
            if k == u32::MAX {
                continue;
            }
            if !matches!(self.bc(pc), Some(Op::LoadGlobal { .. })) {
                return None;
            }
            entries.push((
                BODY_WORDS + self.regions.len() + k as usize,
                self.gslot_disp(k),
            ));
        }
        Some((BODY_WORDS + ri, entries))
    }

    /// [`persisted_gslots`](Self::persisted_gslots) of a region that is no
    /// speculative one (`super::global_persist::region_persist`), whose
    /// writes may persist too when their code mirrors nothing onto the
    /// global object (`super::global_persist::writes_persist`), as the
    /// body's own cache's do.
    fn persisted_region_gslots(&self, ri: usize) -> Option<(usize, Vec<(usize, i32)>)> {
        use super::global_persist::{BODY_WORDS, LEN};
        if !super::global_persist::region_persist()
            || self.regions[ri].spec.is_some()
            || self.env.persist == 0
            || BODY_WORDS + self.regions.len() + self.n_gslots > LEN
        {
            return None;
        }
        let r = &self.regions[ri];
        let mut entries = Vec::new();
        for pc in r.head..=r.end {
            let k = self.gslot.get(pc).copied().unwrap_or(u32::MAX);
            if k == u32::MAX {
                continue;
            }
            match self.bc(pc) {
                Some(Op::LoadGlobal { .. }) => {}
                Some(op @ Op::StoreGlobal { .. })
                    if super::global_persist::writes_persist()
                        && super::global_mirror::mirror_cell(op).is_none() => {}
                _ => return None,
            }
            entries.push((
                BODY_WORDS + self.regions.len() + k as usize,
                self.gslot_disp(k),
            ));
        }
        (!entries.is_empty()).then_some((BODY_WORDS + ri, entries))
    }

    /// A global op `pc` of speculative region `ri`'s fast version, its
    /// binding address in frame slot `sd`. The region validated every one
    /// of its global ops' addresses before entering the fast version
    /// ([`spec_globals_ready`](Self::spec_globals_ready)), and from there to
    /// the back-edge no Rust code runs — nothing drops or retires them — so
    /// the address is used unchecked. For the same reason a read of a binding
    /// the iteration already read or wrote (with that value still in its
    /// register) is that value: only the region's own writes can change it.
    fn spec_global(&mut self, a: &mut X64Assembler, ri: usize, pc: usize, sd: i32) -> Option<bool> {
        let reg = Some(ri);
        match *self.bc(pc)? {
            Op::LoadGlobal { dst, .. } => {
                if (dst as usize) >= self.env.n_regs {
                    return None;
                }
                if self.math_load_dead(pc)
                    || (!self.copy && self.imode.is_none() && self.sunk_load(pc))
                    || self.callee_load_sunk(pc)
                {
                    return Some(true);
                }
                // Read at every entry into the fast version instead
                // ([`plan_hoisted_globals`]).
                if !self.copy
                    && (self.imode.is_none() || self.spec_int_mode())
                    && self.regions[ri].ghoist.contains(&pc)
                {
                    return Some(true);
                }
                if let Some(src) = self.carried_global(ri, pc) {
                    self.copy_reg(a, reg, dst, src);
                    return Some(true);
                }
                if let Some(src) = self.global_known(ri, pc) {
                    // (In an integer version an int register's double
                    // location is stale: its value converted, while it
                    // still holds it; else the binding, below.)
                    if !self.is_int(src) {
                        self.copy_reg(a, reg, dst, src);
                        return Some(true);
                    }
                    if self.int_copy_to(a, reg, dst, src).is_some() {
                        return Some(true);
                    }
                }
                a.load_rax(sd);
                match self.xmm_of(reg, dst) {
                    Some(x) => a.sse_mem_rax(0x10, x), // movsd xmm, [rax]
                    None => {
                        a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                        self.store_gpr(a, reg, RAX, dst);
                    }
                }
            }
            Op::StoreGlobal { src, .. } => {
                if (src as usize) >= self.env.n_regs {
                    return None;
                }
                let mirror = super::global_mirror::mirror_cell(self.bc(pc)?);
                a.load_rcx(sd);
                match self.xmm_of(reg, src) {
                    Some(x) => {
                        a.sse_mem_rcx(0x11, x); // movsd [rcx], xmm
                        // (A promoted register holds any value's bits, a
                        // heap handle's among them.)
                        if let Some(cell) = mirror {
                            a.movq_gpr_x(RAX, x);
                            let bail = self.spec_bail(a, pc)?;
                            a.gm_store_gpr(cell, RCX, RAX, bail);
                        }
                    }
                    None => {
                        self.load_gpr(a, reg, RAX, src);
                        a.raw(&[0x48, 0x89, 0x01]); // mov [rcx], rax
                        // (A heap handle's mirror needs the write barrier:
                        // the plain copy's op does it.)
                        if let Some(cell) = mirror {
                            let bail = self.spec_bail(a, pc)?;
                            a.gm_store_gpr(cell, RCX, RAX, bail);
                        }
                    }
                }
            }
            _ => return None,
        }
        Some(true)
    }

    /// For the `LoadGlobal` at `pc` of speculative region `ri`: the register
    /// still holding its binding's value, when an earlier global op of the
    /// iteration on the same name read it into one, or wrote it from one,
    /// that no op since has written. (Only back to the last join before
    /// `pc`: past it the value may come from another edge.)
    fn global_known(&self, ri: usize, pc: usize) -> Option<u16> {
        let Op::LoadGlobal { name, .. } = self.bc(pc)? else {
            return None;
        };
        let head = self.regions[ri].head;
        let (mut d, mut u) = (Vec::new(), Vec::new());
        for q in (head..pc).rev() {
            // (Not across a join: an arm's end, a loop nest's inner header
            // or exit.)
            if self.is_target.get(q + 1).copied().unwrap_or(true) {
                return None;
            }
            let bq = self.bc(q)?;
            let held = match bq {
                Op::LoadGlobal { name: n, dst, .. } if n == name => Some(*dst),
                Op::StoreGlobal { name: n, src, .. } if n == name => Some(*src),
                _ => None,
            };
            if let Some(r) = held {
                // Unwritten since (an op between writes no register but
                // the ones `def_use` names: the region's ops are all
                // modelled ones).
                let clean = (q + 1..pc).all(|x| {
                    self.bc(x).is_some_and(|o| {
                        def_use(o, &mut d, &mut u);
                        !d.contains(&r) && written_reg(o) != Some(r)
                    })
                });
                // And the value is still where `pc` would read it: a
                // promoted register's SSE register only holds it within
                // its live interval (past it the register file is stale).
                let slots = &self.regions[ri].slots;
                let held = !slots.iter().any(|s| s.reg == r)
                    || slots
                        .iter()
                        .any(|s| s.reg == r && s.start <= q && pc <= s.end);
                // (Not a load the fast version leaves out: `MathProof::load`,
                // `sunk_load`.)
                let loaded =
                    !self.math_proofs.iter().any(|m| m.load == Some(q)) && !self.sunk_load(q);
                return (clean
                    && held
                    && loaded
                    && self.gslot.get(q).is_some_and(|&k| k != u32::MAX))
                .then_some(r);
            }
        }
        None
    }

    /// For the `LoadGlobal` at `pc` of speculative region `ri`'s fast version:
    /// the register carrying its binding around the back-edge
    /// ([`plan_carried_globals`]), which kept its SSE register.
    fn carried_global(&self, ri: usize, pc: usize) -> Option<u16> {
        let Op::LoadGlobal { name, .. } = self.bc(pc)? else {
            return None;
        };
        // (In a speculative region's integer version, a register that is not
        // an int register keeps its double location: `spec_int_entry` loads
        // it from the binding too. An int one: `carried_int_global`.)
        if self.copy || (self.imode.is_some() && !self.spec_int_mode()) {
            return None;
        }
        let g = self.regions[ri].gcarry.iter().find(|g| &g.0 == name)?;
        if self.is_int(g.1) {
            return None;
        }
        if self.gslot.get(g.2).is_none_or(|&k| k == u32::MAX) {
            return None;
        }
        self.regions[ri]
            .slots
            .iter()
            .any(|s| s.reg == g.1 && s.carried)
            .then_some(g.1)
    }

    /// On entering speculative region `ri`'s fast version, before its carried
    /// registers load: the carried bindings' current values, as a read finds
    /// them (a store's address may be a binding the read's address mirrors),
    /// into their registers' frame slots, those registers being dead there.
    /// (The addresses are validated: `spec_globals_ready`.) Clobbers `rax`.
    fn load_carried_globals(&self, a: &mut X64Assembler, ri: usize) {
        for g in &self.regions[ri].gcarry {
            let slot = self.gslot.get(g.2).copied().unwrap_or(u32::MAX);
            if slot != u32::MAX {
                a.load_rax(self.gslot_disp(slot));
                a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                a.store_rax(disp(g.1));
            }
        }
    }

    /// For a `LoadGlobal` at `pc` in a speculative region's fast version that
    /// reads a value a register still holds ([`global_known`](Self::global_known)):
    /// that register (the op is a copy of it).
    pub(super) fn global_copy(&self, pc: usize) -> Option<u16> {
        let ri = self.region_at(pc)?;
        if self.regions[ri].spec.is_none() || self.gslot.get(pc).is_none_or(|&k| k == u32::MAX) {
            return None;
        }
        self.global_known(ri, pc)
    }

    /// Plans the entry-proved inline `Math.f(x)` calls ([`MathProof`]) among
    /// `sites`: the cached path's calls whose method key no op of the body
    /// stores. A call qualifies in a speculative region (with no integer
    /// version) whose receiver register the same iteration read, past the
    /// last join, from a global binding the region never writes. (A
    /// receiver that another op writes — a local, a parameter, a property
    /// read — is no candidate: its call checks the receiver it finds
    /// against its cache slots every time.)
    pub(super) fn plan_math_proofs(&mut self, sites: &[MathProof]) {
        for &m in sites {
            let pc = m.pc;
            let Some(ri) = self.region_at(pc) else {
                continue;
            };
            let r = &self.regions[ri];
            // (A speculative region's integer version enters through the
            // same checks, `spec_int_entry`: `KATAAN_JIT_INTMATH`.)
            if r.spec.is_none() || (r.int.is_some() && !(r.spec_int && int_math_proof_enabled())) {
                continue;
            }
            let Some(Op::CallMethod { recv, args, .. }) = self.bc(pc) else {
                continue;
            };
            let recv = *recv;
            // The op writing `recv` last before `pc`, with no join between.
            let mut def = None;
            let (mut d, mut u) = (Vec::new(), Vec::new());
            for q in (r.head..pc).rev() {
                if self.is_target.get(q + 1).copied().unwrap_or(true) {
                    break;
                }
                let Some(o) = self.bc(q) else { break };
                def_use(o, &mut d, &mut u);
                if d.contains(&recv) || written_reg(o) == Some(recv) {
                    def = Some(q);
                    break;
                }
            }
            let Some(q) = def else { continue };
            let Some(Op::LoadGlobal { name, dst, .. }) = self.bc(q) else {
                continue;
            };
            if *dst != recv {
                continue;
            }
            let Some(&k) = self.gslot.get(q) else {
                continue;
            };
            if k == u32::MAX {
                continue;
            }
            let writes = (r.head..=r.end)
                .any(|x| matches!(self.bc(x), Some(Op::StoreGlobal { name: n, .. }) if n == name));
            if writes {
                continue;
            }
            let dead = q + 2 == pc
                && self.roc_folded(q + 1)
                && self.mentions.get(recv as usize) == Some(&3)
                && !self.regions[ri].slots.iter().any(|s| s.reg == recv)
                && args.iter().all(|&x| self.is_number_at(pc, x));
            self.math_proofs.push(MathProof {
                region: ri,
                gslot: k,
                load: dead.then_some(q),
                ..m
            });
        }
    }

    /// For a store at `pc` under a computed String key that replaces an
    /// existing data property's value in place (the generic tier's
    /// `key_probe` path, which makes no call), emitted now in a speculative
    /// region's fast version: the region's entry-proved calls
    /// ([`MathProof`]), as each one's proof slot and method site (whose
    /// `MethodSite::fill_math` memo may be what proved it instead). The key
    /// may name such a call's method (`B[k] = f` on a receiver `{ sqrt:
    /// Math.sqrt }`), so a store replacing the value either one holds
    /// leaves for the copy first.
    pub(super) fn math_proofs_at(&self, pc: usize) -> Vec<(i32, u64)> {
        let Some(ri) = self.region_at(pc) else {
            return Vec::new();
        };
        if self.copy || (self.imode.is_some() && !self.spec_int_mode()) {
            return Vec::new();
        }
        self.math_proofs
            .iter()
            .filter(|m| m.region == ri)
            .map(|m| (m.proof, m.site))
            .collect()
    }

    /// Whether the inline `Math.f(x)` call at `pc`, emitted now, is the
    /// fast version's and its entry check proves it ([`MathProof`]): its
    /// receiver and method checks are left out.
    pub(super) fn math_proved(&self, pc: usize) -> bool {
        !self.copy
            && (self.imode.is_none() || self.spec_int_mode())
            && self.math_proofs.iter().any(|m| m.pc == pc)
    }

    /// Whether the `LoadGlobal` at `pc`, emitted now in a fast version, only
    /// fed an entry-proved call that does not read it ([`MathProof::load`]).
    fn math_load_dead(&self, pc: usize) -> bool {
        !self.copy
            && (self.imode.is_none() || self.spec_int_mode())
            && self.math_proofs.iter().any(|m| m.load == Some(pc))
    }

    /// Region `ri`'s [`MathProof`]s, at an entry into its fast version
    /// (after [`spec_globals_ready`](Self::spec_globals_ready)'s checks,
    /// which proved the binding addresses filled), to `copy` on a miss: the
    /// call's cached path for the binding's value, which fills the site's
    /// cache (a chain-cache miss through `jit_helper_site_fill`, as the
    /// call's own path does, then once more). Clobbers `rax`, `rcx`, `rdx`,
    /// `rsi`, `rdi`, `r8`..`r11`.
    fn math_entry_checks(&self, a: &mut X64Assembler, ri: usize, copy: Label) {
        use super::call_seq::r;
        let l = super::compute_jit_layout();
        let realm = self.env.realm;
        for m in self.math_proofs.iter().filter(|m| m.region == ri) {
            let walk = a.new_label();
            let have = a.new_label();
            let ok = a.new_label();
            let binding = |a: &mut X64Assembler| {
                a.load_rax(self.gslot_disp(m.gslot));
                a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
            };
            a.g_cmp_byte_imm(r::R15, m.hosted, 0);
            a.jcc(CC_E, copy);
            // The proof an earlier activation made, while it holds
            // (`MethodSite::fill_math`): no walk, no lookup.
            binding(a);
            a.p_math_memo_hit(m.site, ok);
            binding(a);
            a.g_cmp_mem(RAX, r::RBP, m.key);
            a.jcc(CC_NE, walk);
            a.cmp_frame_imm8(m.proof, super::RECV_CACHE_EMPTY as i8);
            a.jcc(CC_NE, ok);
            a.g_load(r::RCX, r::RBP, m.cell);
            a.jmp(have);
            // The receiver walked (a global binding's value is rooted).
            a.bind(walk);
            a.p_arena(realm, &l.props);
            binding(a);
            a.p_is_handle(r::RCX, copy);
            a.p_slot_rooted(l, r::RCX, copy);
            a.p_object_not_exotic(l, copy);
            a.g_store(r::RBP, m.key, RAX);
            a.g_store(r::RBP, m.cell, r::RCX);
            // (A new key's proof is its own: the copy's call trusts a
            // proof stored for the receiver its key names, and a lookup
            // below that misses leaves for the copy with no call.)
            a.store_empty(m.proof);
            a.bind(have);
            // A chain-cache miss is filled here, from the binding's value
            // (rooted), and the lookup tried once more: the copy's call
            // fills it only when it runs, and a call on a path the
            // iterations seldom take (`Math.sqrt` past a `disc < 0`
            // return in a polymorphically inlined `intersect`) would
            // otherwise keep every entry in the copy until one does.
            let filled = a.new_label();
            let got = a.new_label();
            a.p_method_lookup_walked(l, realm, m.site as *const _, filled, None);
            a.jmp(got);
            a.bind(filled);
            a.g_mov(r::RDI, r::R15);
            binding(a);
            a.g_mov(r::RSI, RAX);
            a.g_movabs(r::RDX, m.site);
            a.g_movabs(RAX, self.env.site_fill);
            a.call_rax();
            // (The receiver's slot, which the fill, allocating nothing,
            // left where it was.)
            a.g_load(r::RCX, r::RBP, m.cell);
            a.p_method_lookup_walked(l, realm, m.site as *const _, copy, None);
            a.bind(got);
            a.g_cmp_mem(RAX, r::RBP, m.proof);
            a.jcc(CC_E, ok);
            a.g_mov(r::R9, RAX);
            a.p_is_native(l, realm, m.native, copy);
            a.g_store(r::RBP, m.proof, r::R9);
            // Proved now: kept for later activations.
            a.g_mov(r::RDI, r::R15);
            binding(a);
            a.g_mov(r::RSI, RAX);
            a.g_movabs(r::RDX, m.site);
            a.g_movabs(r::RCX, u64::from(m.native));
            a.g_movabs(RAX, self.env.math_memo);
            a.call_rax();
            a.bind(ok);
        }
    }

    /// `x++` / `x--` on a promoted Number `x` — the compiler's `ToNumeric t1
    /// ← x; Step t2 ← t1; Move x ← t2`, with `t1` and `t2` named by nothing
    /// else and no entry into the sequence — as one `addsd`/`subsd` on
    /// `x`'s SSE register (the two temporaries' values go nowhere), the
    /// `Step` and the `Move` then emitting nothing. Regions without an
    /// integer version only (whose single emission the skip marks apply
    /// to). `true` if emitted.
    fn fused_step(
        &mut self,
        a: &mut X64Assembler,
        reg: Option<usize>,
        pc: usize,
        ops: &[GenericOp],
    ) -> bool {
        let Some(ri) = reg else { return false };
        if self.imode.is_some() || self.regions[ri].int.is_some() || pc + 2 > self.regions[ri].end {
            return false;
        }
        let (
            GenericOp::ToNumeric {
                dst: t1, src: x, ..
            },
            GenericOp::Step {
                dst: t2,
                src: s1,
                dec,
                ..
            },
            GenericOp::Move { dst: x2, src: s2 },
        ) = (ops[pc], ops[pc + 1], ops[pc + 2])
        else {
            return false;
        };
        let once = |r: u16| self.mentions_at(r, pc) == 2;
        let entered = |q: usize| self.is_target.get(q).copied().unwrap_or(true);
        if s1 != t1 || s2 != t2 || x2 != x || t1 == x || t2 == x || t1 == t2 {
            return false;
        }
        if !once(t1) || !once(t2) || entered(pc + 1) || entered(pc + 2) {
            return false;
        }
        if self.ty(pc, x) != T_NUM {
            return false;
        }
        let Some(xx) = self.xmm_of(reg, x) else {
            return false;
        };
        a.sse_rip_const(0xf2, if dec { 0x5c } else { 0x58 }, xx, 1.0f64.to_bits());
        self.skip[pc + 1] = true;
        self.skip[pc + 2] = true;
        true
    }

    /// `x++` / `x--` outside a promoted region — `ToNumeric t1 ← x; Step t2
    /// ← t1`, with no entry into the `Step` — when `x` may be other than a
    /// Number: the `ToNumeric`'s Number test also proves `t1` one for the
    /// step, so its path goes on through the step with no second test; the
    /// `ToNumeric`'s slow path (a BigInt, an object) comes back to the
    /// `Step`'s own test and slow path, emitted here after it, and the
    /// `Step` then emits nothing. `true` if emitted. `KATAAN_JIT_TONUMSTEP=0`
    /// turns it off (read once per process).
    fn tonum_step(
        &mut self,
        a: &mut X64Assembler,
        reg: Option<usize>,
        pc: usize,
        ops: &[GenericOp],
    ) -> bool {
        if reg.is_some() || self.imode.is_some() || !tonum_step_enabled() {
            return false;
        }
        let (
            Some(&GenericOp::ToNumeric {
                dst: t1,
                src: x,
                pc: to_pc,
            }),
            Some(&GenericOp::Step {
                dst: t2,
                src: s1,
                dec,
                pc: step_pc,
            }),
        ) = (ops.get(pc), ops.get(pc + 1))
        else {
            return false;
        };
        let entered = |q: usize| self.is_target.get(q).copied().unwrap_or(true);
        if s1 != t1 || entered(pc + 1) || self.ty(pc, x) == T_NUM {
            return false;
        }
        let step = |g: &mut Self, a: &mut X64Assembler| {
            g.load_xmm0(a, reg, t1);
            // addsd / subsd xmm0, [rip + 1.0] (`NaN ± 1` is that NaN.)
            a.sse_rip_const(0xf2, if dec { 0x5c } else { 0x58 }, 0, 1.0f64.to_bits());
            g.store_xmm0(a, reg, t2);
        };
        let (to_stub, to_back) = (a.new_label(), a.new_label());
        let done = a.new_label();
        if super::fused::step_nan_enabled() {
            // The step first (`KATAAN_JIT_STEPNAN`): every value but a Number
            // reads as a NaN, which stays one — then (as for a NaN Number)
            // the ops run as they compile, nothing stored.
            self.load_xmm0(a, reg, x);
            a.sse_rip_const(0xf2, if dec { 0x5c } else { 0x58 }, 0, 1.0f64.to_bits());
            a.sse_rr(0x66, 0x2e, 0, 0); // ucomisd xmm0, xmm0
            a.jcc(CC_P, to_stub);
            self.copy_reg(a, reg, t1, x);
            self.store_xmm0(a, reg, t2);
        } else {
            self.num_guard(a, reg, x, to_stub);
            self.copy_reg(a, reg, t1, x);
            step(self, a);
        }
        a.jmp(done);
        self.stub(to_stub, to_back, reg, StubKind::Exec { pc: to_pc });
        // The `ToNumeric`'s slow path's result: the `Step` as it compiles.
        a.bind(to_back);
        let (st_stub, st_back) = (a.new_label(), a.new_label());
        self.num_guard(a, reg, t1, st_stub);
        step(self, a);
        a.bind(st_back);
        self.stub(st_stub, st_back, reg, StubKind::Exec { pc: step_pc });
        a.bind(done);
        self.skip[pc + 1] = true;
        true
    }

    /// After the generic emitter's code for op `pc` of a speculative
    /// region's fast version (either one): a carried field's store sets its
    /// flag, and its read, when the flag is set, takes the stored register's
    /// value in place of the load's ([`plan_carried_fields`]). (Every path
    /// of either op that does not end here leaves the fast version.)
    fn fcarry_after(&self, a: &mut X64Assembler) {
        let pc = self.cur_pc;
        if self.copy {
            return;
        }
        let Some(ri) = self.region_at(pc) else { return };
        let r = &self.regions[ri];
        if r.spec.is_none() || (self.imode.is_some() && !self.spec_int_mode()) {
            return;
        }
        for f in &r.fcarry {
            if f.store == pc {
                a.g_store_imm32(super::call_seq::r::RBP, self.fcarry_disp(f.flag), 1);
            }
        }
        for f in &r.fcarry {
            if f.read == pc
                && let Some(Op::GetProp { dst, .. }) = self.bc(pc)
            {
                let skip = a.new_label();
                a.cmp_frame_imm8(self.fcarry_disp(f.flag), 0);
                a.jcc(CC_E, skip);
                self.copy_reg(a, Some(ri), *dst, f.src);
                a.bind(skip);
            }
        }
    }

    /// The entry check of speculative region `ri`'s fast version: every one
    /// of its global ops has a validated binding address (else, with
    /// nothing promoted yet, the plain copy runs the iteration) and its
    /// field facts ([`Spec::fields`]) still hold, and its entry-proved
    /// `Math` calls are proved ([`Self::math_entry_checks`], which clobbers
    /// more). Clobbers `r11` when it has any, else nothing.
    fn spec_globals_ready(&self, a: &mut X64Assembler, ri: usize, pc: usize) -> Option<()> {
        let copy = self.copy_label(pc)?;
        // (No carried field's store has run in this run of it yet.)
        for f in &self.regions[ri].fcarry {
            a.mov_frame_zero(self.fcarry_disp(f.flag));
        }
        // (Nor has any run-proved guard hit.)
        for g in &self.regions[ri].gproof {
            a.mov_frame_zero(self.gproof_disp(g.slot));
        }
        // (Nor has any run-proved property site passed its checks.)
        for g in &self.regions[ri].pproof {
            a.mov_frame_zero(self.pproof_disp(g.slot));
        }
        // (Nor has any run-proved op passed its checks.)
        for g in &self.regions[ri].iproof {
            a.mov_frame_all_ones(self.iproof_disp(g.slot));
        }
        // (Nor has any run-proved answer been given.)
        for g in &self.regions[ri].aproof {
            a.mov_frame_zero(self.aproof_disp(g.slot));
        }
        // (Nor has any compiled `for-in` proved its table or object.)
        for &(pc, slots) in &self.forin_zero {
            if self.region_of.get(pc) == Some(&(ri as u32)) {
                for d in slots {
                    a.mov_frame_zero(d);
                }
            }
        }
        for &k in &self.region_gslots[ri] {
            a.cmp_frame_imm8(self.gslot_disp(k), 0);
            a.jcc(CC_E, copy);
        }
        // The receivers checked once ([`roc_entry_regs`]): `undefined` or
        // `null` runs the plain copy, whose check throws where it should.
        // (`rax` too.)
        for &src in &self.regions[ri].roc_entry {
            a.load_rax(disp(src));
            a.movabs_r11(NanBox::undefined().to_bits() as i64);
            a.cmp_rax_r11();
            a.jcc(CC_E, copy);
            a.movabs_r11(NanBox::null().to_bits() as i64);
            a.cmp_rax_r11();
            a.jcc(CC_E, copy);
        }
        // The field facts ([`Spec::fields`]): still Number-only slots.
        if let Some(sp) = &self.regions[ri].spec {
            for &(addr, mask) in &sp.fields {
                a.p_fields_still_numbers(addr, mask, copy);
            }
            // (An inlined call's guard of a diamond that keeps missing —
            // each miss leaves for the copy, `guard_diamonds` — turns the
            // fast version off through the leave count, which decays
            // with the fast version's back-edges: a guard that misses
            // once per activation, after the iterations its other ways
            // served, keeps it on. Its own miss count only asks for a
            // recompilation, `tierup`.)
        }
        self.math_entry_checks(a, ri, copy);
        self.iter_entry_checks(a, ri, copy);
        // The destructurings' iteration check, once (`iter_check_hoistable`).
        if self.regions[ri].iter_hoist {
            a.p_array_iter_fresh(self.env.realm, copy);
        }
        Some(())
    }

    /// Whether the destructuring iteration check at `pc` (an
    /// `Op::FreshArrayIterPlain`), emitted now in a fast version, was made
    /// on entry to it ([`iter_check_hoistable`]): it then holds.
    pub(super) fn iter_check_hoisted(&self, pc: usize) -> bool {
        !self.copy
            && (self.imode.is_none() || self.spec_int_mode())
            && self
                .region_at(pc)
                .is_some_and(|ri| self.regions[ri].iter_hoist && self.in_spec(pc))
    }

    /// For a guard diamond's test op `pc` of a fast version (a hoisted
    /// destructuring iteration check, [`iter_check_hoisted`](Self::iter_check_hoisted),
    /// or a primitives test on Numbers): whether its boolean, `dst`, is
    /// read anywhere but by its own diamond's test right after it (which
    /// the fast version leaves out). Unread, the op emits nothing at all.
    pub(super) fn test_flag_read(&self, pc: usize, dst: u16) -> bool {
        (0..self.env.bytecode_len).any(|q| {
            q != pc
                && q != pc + 1
                && self
                    .bc(q)
                    .is_none_or(|op| crate::bytecode::op_mentions_reg(op, dst))
        }) || !matches!(self.bc(pc + 1), Some(Op::JumpIfFalse { cond, .. }) if *cond == dst)
    }

    /// Whether speculative region `ri` counts its fast version's leaves
    /// ([`SPEC_LEAVE_LIMIT`]).
    fn counts_leaves(&self, ri: usize) -> bool {
        self.env.persist != 0 && ri < super::global_persist::COUNTERS
    }

    /// A leave of speculative region `ri`'s fast version: counted. Clobbers
    /// `r11`.
    /// (`KATAAN_JIT_SPECALLOC=log` also counts it per pc `pc`, reported at
    /// exit.)
    fn count_leave_at(&self, a: &mut X64Assembler, ri: usize, pc: usize) {
        if specalloc_log() && pc < LEAVE_PCS {
            LEAVE_REPORT.with(|_| {});
            let at = core::ptr::from_ref(&LEAVES[pc]) as u64;
            a.g_movabs(super::call_seq::r::R11, at);
            a.g_inc_mem(super::call_seq::r::R11, 0);
        }
        if self.counts_leaves(ri) {
            a.g_movabs(super::call_seq::r::R11, self.env.persist);
            a.g_inc_mem(
                super::call_seq::r::R11,
                super::global_persist::leave_off(ri),
            );
        }
    }

    /// At an entry into speculative region `ri`'s fast version (at op
    /// `pc`, nothing promoted yet): to the plain copy once its leaves have
    /// reached [`SPEC_LEAVE_LIMIT`]. Clobbers `r11`.
    fn leaves_ok(&self, a: &mut X64Assembler, ri: usize, pc: usize) -> Option<()> {
        if self.counts_leaves(ri) {
            let copy = self.copy_label(pc)?;
            a.g_movabs(super::call_seq::r::R11, self.env.persist);
            a.g_mem(
                true,
                &[0x81],
                7,
                super::call_seq::r::R11,
                super::global_persist::leave_off(ri),
            );
            a.raw(&(SPEC_LEAVE_LIMIT as i32).to_le_bytes());
            a.jcc(CC_AE, copy);
        }
        Some(())
    }

    /// At a back-edge poll of speculative region `ri`'s fast version: its
    /// leave count halved. Clobbers `r11`.
    pub(super) fn decay_leaves(&self, a: &mut X64Assembler, ri: usize) {
        if self.counts_leaves(ri) {
            a.g_movabs(super::call_seq::r::R11, self.env.persist);
            // shr qword [r11 + off], 1
            a.g_mem(
                true,
                &[0xd1],
                5,
                super::call_seq::r::R11,
                super::global_persist::leave_off(ri),
            );
        }
    }

    /// `(header, region)` of the speculative regions that count their
    /// leaves (`tierup::TierUp::spec_regions`).
    pub(super) fn spec_heads(&self) -> Vec<(usize, usize)> {
        self.regions
            .iter()
            .enumerate()
            .filter(|&(ri, r)| r.spec.is_some() && self.counts_leaves(ri))
            .map(|(ri, r)| (r.head, ri))
            .collect()
    }

    /// The pcs where the integer version of a region with generic ops
    /// (`int32::elems`) may bail into its double version, which therefore
    /// may be entered there: the receiver cache plans them as entries.
    pub(super) fn int_bail_pcs(&self) -> Vec<usize> {
        self.regions
            .iter()
            .filter(|r| r.generic && r.int.is_some() && !r.spec_int)
            .flat_map(|r| r.head..=r.end)
            .collect()
    }

    /// Whether the op being emitted is in a region's integer version, whose
    /// numbers live in general-purpose registers.
    pub(super) fn int_version(&self) -> bool {
        self.imode.is_some()
    }

    /// Whether op `pc` lies in the fast version of a speculative region:
    /// none of its paths runs Rust code and then rejoins it (every one
    /// leaves for the region's plain copy instead), so from the region's
    /// header to its back-edge no call is made.
    /// Whether ops `p` and `q` lie in one promoted region.
    /// Whether the `JumpIfFalse` at `pc` of a speculative region's fast
    /// version tests the result of a compiled `for-in`'s liveness check
    /// right before it, which nothing else reaches: the check's only way
    /// on there is its `true` (its every other path leaves for the plain
    /// copy, `compile_generic`), so the branch is never taken.
    fn forin_true(&self, pc: usize) -> bool {
        pc > 0
            && self.in_spec(pc)
            && self.same_region(pc - 1, pc)
            && self.copy_label(pc - 1).is_some()
            && self.sa(pc - 1) & SA_FORIN != 0
            && !self.is_target.get(pc).copied().unwrap_or(true)
            && matches!(
                (self.bc(pc - 1), self.bc(pc)),
                (Some(Op::Relational { dst, .. }), Some(Op::JumpIfFalse { cond, .. })) if dst == cond
            )
    }

    pub(super) fn same_region(&self, p: usize, q: usize) -> bool {
        self.region_at(p).is_some() && self.region_at(p) == self.region_at(q)
    }

    /// Records that the fast version being emitted (integer or double) left
    /// the activation of the inlined call whose guard is at `g` and leave at
    /// `l` **lazily pending**: its marker (`[rbp + pend]`) unset, as no call
    /// runs in the body there. A leave of that version for the plain copy at
    /// a pc in the body, where the copy expects the activation pending, sets
    /// the marker on its way ([`lazy_pend`](Self::lazy_pend)), and, for a
    /// run-proved guard (`copy`: its run proof's slot and the callee slot,
    /// which its proved path leaves alone), the activation's callee value.
    pub(super) fn note_lazy(
        &mut self,
        g: usize,
        l: usize,
        stub: Label,
        pend: i32,
        copy: super::call_seq::CalleeCopy,
        save: Option<i32>,
    ) {
        let int = self.imode.is_some();
        self.lazy.push((g, l, int, stub, pend, copy, save));
    }

    /// Before a leave of a fast version (`int`: the integer one) for op `pc`
    /// of the plain copy: sets the marker of a lazily pending activation
    /// ([`note_lazy`](Self::note_lazy)) whose body `pc` lies in. Changes no
    /// register.
    pub(super) fn lazy_pend(&self, a: &mut X64Assembler, pc: usize, int: bool) {
        // (Nested ones, outermost first: their guards' order.)
        let mut levels: Vec<(usize, super::call_seq::LazyPend)> = self
            .lazy
            .iter()
            .filter(|w| w.0 < pc && pc <= w.1 && w.2 == int)
            .map(|&(g, _, _, stub, d, copy, save)| (g, (stub, d, copy, save)))
            .collect();
        if levels.is_empty() {
            return;
        }
        levels.sort_by_key(|w| w.0);
        let levels: Vec<super::call_seq::LazyPend> = levels.into_iter().map(|w| w.1).collect();
        a.lazy_pend_store(&levels);
    }

    pub(super) fn in_spec(&self, pc: usize) -> bool {
        self.region_at(pc)
            .is_some_and(|ri| self.regions[ri].spec.is_some())
    }

    /// For a generic op `pc` in the fast version of a speculative region
    /// ([`in_spec`](Self::in_spec)): a label that leaves for the op in the
    /// region's plain copy (the promoted registers written back), which its
    /// slow paths take instead of their own code. Taken before the op has
    /// done anything, it is the op from scratch.
    pub(super) fn spec_bail(&mut self, a: &mut X64Assembler, pc: usize) -> Option<Label> {
        self.spec_bail_kind(a, pc, false, false)
    }

    /// [`Self::spec_bail`] for an `a.push(x)` append's miss (see
    /// [`StubKind::SpecBail`]'s `push`).
    pub(super) fn spec_push_bail(&mut self, a: &mut X64Assembler, pc: usize) -> Option<Label> {
        self.spec_bail_kind(a, pc, false, true)
    }

    /// [`Self::spec_bail`] for an inline allocation's miss (see
    /// [`StubKind::SpecBail`]'s `alloc`).
    pub(super) fn spec_alloc_bail(&mut self, a: &mut X64Assembler, pc: usize) -> Option<Label> {
        self.spec_bail_kind(a, pc, true, false)
    }

    fn spec_bail_kind(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
        alloc: bool,
        push: bool,
    ) -> Option<Label> {
        if !self.in_spec(pc) || self.copy_label(pc).is_none() {
            return None;
        }
        let entry = a.new_label();
        self.stubs.push(Stub {
            entry,
            resume: entry,
            region: self.region_at(pc),
            pc,
            kind: StubKind::SpecBail {
                pc: self.bail_pc(pc) as u32,
                alloc,
                push,
            },
            branch: None,
            ibranch: None,
            nostore: false,
            demote: None,
            int: self.imode.is_some(),
            copy: self.copy,
            restore: self.int_saved,
            plain: self.plain_lazy.clone(),
        });
        Some(entry)
    }

    /// For an inlined call's guard at `pc` in a speculative region's fast
    /// version whose test (`pc + 1`) is a guard diamond's ([`guard_diamonds`]):
    /// the leave for the guard in the plain copy, which its miss takes (the
    /// fast version has neither the test nor the call). `None` elsewhere;
    /// `Some(None)` when there is no such leave (the body cannot compile).
    pub(super) fn guard_miss_bail(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
    ) -> Option<Option<Label>> {
        let ri = self.region_at(pc)?;
        if !self.regions[ri].cold.iter().any(|c| c.0 == pc + 1) {
            return None;
        }
        Some(self.spec_bail(a, pc))
    }

    /// Region `ri`'s [`Cover`] at `pc`: the operands its stub checks
    /// besides the op's own.
    fn cover(&self, ri: Option<usize>, pc: usize) -> Option<Vec<u16>> {
        let c = &self.regions[ri?].defer.covers;
        let i = c.binary_search_by_key(&pc, |c| c.pc).ok()?;
        Some(c[i].roots.clone())
    }

    /// Region op `pc`'s [`DeferPlan`] kind (`0`: its own check), in the
    /// fast version.
    fn defer_kind(&self, pc: usize) -> u8 {
        let Some(ri) = self.region_at(pc) else {
            return 0;
        };
        let k = &self.regions[ri].defer.kind;
        k.binary_search_by_key(&pc, |e| e.0).map_or(0, |i| k[i].1)
    }

    /// Where a leave of the fast version at op `pc` goes in the plain copy:
    /// the start of a merged-check stretch it lies in ([`DeferPlan`]), else
    /// the op itself.
    fn bail_pc(&self, pc: usize) -> usize {
        // (An integer version merges no checks.)
        if self.imode.is_some() {
            return pc;
        }
        let Some(ri) = self.region_at(pc) else {
            return pc;
        };
        self.regions[ri]
            .defer
            .spans
            .iter()
            .find(|&&(f, l, _)| f <= pc && pc <= l)
            .map_or(pc, |x| x.2)
    }

    fn region_at(&self, pc: usize) -> Option<usize> {
        if self.copy {
            return None;
        }
        match self.region_of.get(pc) {
            Some(&r) if r != u32::MAX => Some(r as usize),
            _ => None,
        }
    }

    /// The SSE register promoted register `r` lives in within region `reg`.
    fn xmm_of(&self, reg: Option<usize>, r: u16) -> Option<u8> {
        let pc = self.cur_pc;
        self.regions[reg?]
            .slots
            .iter()
            .find(|s| s.reg == r && s.start <= pc && pc <= s.end)
            .map(|s| s.xmm)
    }

    fn ty(&self, pc: usize, r: u16) -> u8 {
        // (A numeric promoted binding's read, in the integer version:
        // `IntPlan::num_regs`.)
        if let Some(ri) = self.imode
            && self.region_at(pc) == Some(ri)
            && self.regions[ri]
                .int
                .as_ref()
                .is_some_and(|p| p.num_regs.contains(&r))
        {
            return T_NUM;
        }
        if let Some(ri) = self.region_at(pc)
            && let Some(sp) = &self.regions[ri].spec
        {
            let n = self.env.n_regs;
            return sp
                .types
                .get((pc - self.regions[ri].head) * n + r as usize)
                .copied()
                .unwrap_or(T_ANY);
        }
        self.types.get(pc, r)
    }

    /// Emits op `pc` if this module handles it (returns `false`, having emitted
    /// nothing, otherwise). The op's label is already bound.
    #[allow(clippy::too_many_lines)]
    pub(super) fn emit(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        throw_exit: Label,
        pc: usize,
        ops: &[GenericOp],
    ) -> Option<bool> {
        let reg = self.region_at(pc);
        self.cur_pc = pc;
        if !self.copy
            && (self.skip.get(pc).copied().unwrap_or(false)
                || self
                    .fused_skip
                    .get(pc)
                    .is_some_and(|b| b & self.version_bit() != 0))
        {
            return Some(true);
        }
        if let Some(ri) = self.imode {
            if self.regions[ri].spec_int {
                // A speculative region's integer version, a pass of the
                // generic emitter's (`schedule`): its labels.
                if pc == self.regions[ri].head {
                    self.ilabels = labels.to_vec();
                    for q in self.regions[ri].head..=self.regions[ri].end {
                        self.ilabels[q] = self.int_labels[q]?;
                    }
                    self.spec_int_entry(a, ri)?;
                    // Where each loop's back-edge goes: past its invariant
                    // prefix (`Region::licm`).
                    self.loop_body.clear();
                    for l in &self.regions[ri].licm {
                        self.loop_body.push((l.head, self.ilabels[l.stop], false));
                    }
                } else if self.regions[ri].fills.iter().any(|f| f.0 == pc) {
                    // An inner loop's entry: its row fills, which its
                    // back-edge goes past (`Region::fills`).
                    self.irow_fills(a, pc)?;
                    match self.loop_body.iter_mut().find(|b| b.0 == pc) {
                        Some(b) => b.2 = true,
                        None => {
                            let past = a.new_label();
                            a.bind(past);
                            self.loop_body.push((pc, past, true));
                        }
                    }
                    self.cur_pc = pc;
                }
                let il = core::mem::take(&mut self.ilabels);
                let r = self.emit_spec_int_op(a, &il, throw_exit, pc, ops, reg);
                self.ilabels = il;
                return r;
            }
            if !self.emit_int_op(a, labels, throw_exit, pc, ops)? {
                self.ishadow_uses(a, pc)?;
                if !self.emit_dbl(a, labels, throw_exit, pc, ops, reg)? {
                    return None;
                }
            }
            return Some(true);
        }
        if let Some(ri) = reg
            && self.regions[ri].head == pc
        {
            // Region entry (fall-through, a branch from outside, OSR): try the
            // integer version first, else load the loop-carried registers,
            // then the in-region header.
            if let Some(p) = self.regions[ri].int.as_ref() {
                let entry = p.entry.unwrap_or_else(|| a.new_label());
                let dbl_entry = p.dbl_entry.unwrap_or_else(|| a.new_label());
                a.jmp(entry);
                a.bind(dbl_entry);
                if let Some(p) = self.regions[ri].int.as_mut() {
                    p.entry = Some(entry);
                    p.dbl_entry = Some(dbl_entry);
                }
            }
            let validate = self.regions[ri].spec.is_some();
            if validate {
                self.leaves_ok(a, ri, pc)?;
                self.refresh_globals(a, ri, true);
                self.spec_globals_ready(a, ri, pc)?;
                self.hoist_views(a, ri, pc);
                self.load_carried_globals(a, ri);
            }
            for s in &self.regions[ri].slots {
                if s.carried {
                    a.movsd_x_mem(s.xmm, disp(s.reg));
                }
            }
            // The speculation's entry checks (nothing is dirty yet: a failed
            // one runs the iteration in the plain copy).
            if let Some(sp) = &self.regions[ri].spec {
                let copy = self.copy_label(pc)?;
                for &r in &sp.checks {
                    self.num_guard(a, reg, r, copy);
                }
            }
            if !validate {
                self.refresh_globals(a, ri, false);
            }
            let inner = a.new_label();
            a.bind(inner);
            self.regions[ri].inner = Some(inner);
        }
        let done = self.emit_dbl(a, labels, throw_exit, pc, ops, reg)?;
        if done
            && let Some(ri) = reg
            && self.regions[ri].end == pc
            && self.regions[ri].int.is_some()
            && !self.regions[ri].spec_int
        {
            self.emit_int_region(a, labels, throw_exit, ri, ops)?;
        }
        Some(done)
    }

    /// The double emitter of op `pc` (see [`emit`](Self::emit)).
    #[allow(clippy::too_many_lines)]
    fn emit_dbl(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        throw_exit: Label,
        pc: usize,
        ops: &[GenericOp],
        reg: Option<usize>,
    ) -> Option<bool> {
        // A `switch` dispatch: one jump table.
        if self.emit_dispatch(a, labels, pc, ops)? {
            return Some(true);
        }
        let op = ops[pc];
        let bc = self.bc(pc)?;
        match op {
            // A constant only the `===` right after it reads, as the bits it
            // compares against (`CmpKind::Bits`): nothing reads the register.
            GenericOp::Const { dst, .. }
                if reg.is_some()
                    && matches!(ops.get(pc + 1), Some(GenericOp::StrictEq { .. }))
                    && self.const_only_bits(pc, dst) => {}
            // A constant only the arithmetic right after it reads, as its
            // memory operand (`const_float_folded`).
            GenericOp::Const { dst, .. }
                if reg.is_some()
                    && ops.get(pc + 1).is_some_and(|o| {
                        float_bin_folds(o).is_some_and(|(d, p, q, c)| {
                            (p == dst || q == dst)
                                && self.const_float_folded(pc + 1, d, p, q, c).is_some()
                        })
                    }) => {}
            // A constant only the `Move` right after it reads (an inlined
            // `return k`'s result): into the move's destination, which then
            // emits nothing.
            GenericOp::Const { imm, .. }
                if reg.is_some()
                    && matches!(ops.get(pc + 1), Some(GenericOp::Move { .. }))
                    && self.const_moved(pc).is_some() =>
            {
                // (Where the move's op would put it: the SSE register its
                // destination has from there, which no register live here
                // but the constant's own may hold.)
                let d = self.const_moved(pc)?;
                match self.result_xmm(pc + 1, d) {
                    Some(x) => a.sse_rip_const(0xf2, 0x10, x, imm),
                    None => {
                        a.movabs_rax(imm as i64);
                        a.mov_mem_gpr(disp(d), RAX);
                    }
                }
            }
            GenericOp::Move { .. }
                if reg.is_some()
                    && pc > 0
                    && matches!(ops[pc - 1], GenericOp::Const { .. })
                    && self.const_moved(pc - 1).is_some() => {}
            GenericOp::Const { dst, imm } if reg.is_some() => match self.xmm_of(reg, dst) {
                // (A promoted register: from the code's constant words, no
                // general-purpose detour.)
                Some(x) => a.sse_rip_const(0xf2, 0x10, x, imm),
                None => {
                    a.movabs_rax(imm as i64);
                    self.store_gpr(a, reg, RAX, dst);
                }
            },
            GenericOp::Move { dst, src } if reg.is_some() => {
                match (self.xmm_of(reg, src), self.xmm_of(reg, dst)) {
                    (Some(xs), Some(xd)) if xs == xd => {}
                    (Some(xs), Some(xd)) => a.movapd_xx(xd, xs),
                    (Some(xs), None) => Self::slot_from_xmm(a, dst, xs, RAX),
                    (None, Some(xd)) => Self::xmm_from_slot(a, xd, src, RAX),
                    (None, None) => {
                        a.load_rax(disp(src));
                        a.store_rax(disp(dst));
                    }
                }
            }
            GenericOp::Nop if reg.is_some() => {}
            GenericOp::Ret { src } if reg.is_some() => {
                self.flush(a, reg);
                a.load_rax(disp(src));
                a.frame_epilogue();
            }
            // A TDZ check already made, in the speculative version
            // (`plan_reuse`).
            GenericOp::CheckTdz { .. }
                if reg.is_some_and(|ri| self.regions[ri].spec.is_some())
                    && self.reuse_planned(pc).is_some() => {}
            GenericOp::CheckTdz { .. }
                if reg.is_some() && self.tdz_repeat.get(pc).copied().unwrap_or(false) => {}
            GenericOp::CheckTdz { src, pc: opc } if reg.is_some() => {
                let stub = a.new_label();
                let resume = a.new_label();
                self.load_gpr(a, reg, RCX, src);
                a.movabs_r11(NanBox::tdz().to_bits() as i64);
                a.cmp_rcx_r11();
                a.jcc(CC_E, stub);
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::Exec { pc: opc });
            }
            GenericOp::Add { dst, a: x, b: y } => {
                let helper = self.env.add;
                self.float_bin(a, pc, reg, 0x58, dst, x, y, |_| StubKind::Helper {
                    refuse: None,
                    helper,
                    a: x,
                    b: y,
                    extra: None,
                    dst,
                    throws: true,
                });
            }
            GenericOp::NumAdd {
                dst,
                a: x,
                b: y,
                pc: opc,
            } => {
                self.float_bin(a, pc, reg, 0x58, dst, x, y, |_| StubKind::Exec { pc: opc });
            }
            GenericOp::Arith {
                dst,
                a: x,
                b: y,
                op: gop,
            } => {
                let helper = self.env.arith;
                let slow = move |_: &Self| StubKind::Helper {
                    helper,
                    a: x,
                    b: y,
                    extra: Some(u64::from(gop)),
                    dst,
                    throws: true,
                    refuse: None,
                };
                match gop {
                    crate::nbvm::GA_SUB => self.float_bin(a, pc, reg, 0x5c, dst, x, y, slow),
                    crate::nbvm::GA_MUL => self.float_bin(a, pc, reg, 0x59, dst, x, y, slow),
                    crate::nbvm::GA_DIV => self.float_bin(a, pc, reg, 0x5e, dst, x, y, slow),
                    _ => self.int_mod(a, pc, reg, dst, x, y, slow),
                }
            }
            GenericOp::ValueBin {
                dst,
                a: x,
                b: y,
                op: vop,
            } => {
                use crate::nbvm::{VB_LOOSE_EQ, VB_LOOSE_NEQ};
                let helper = self.env.value_bin;
                let slow = StubKind::Helper {
                    helper,
                    a: x,
                    b: y,
                    extra: Some(u64::from(vop)),
                    dst,
                    throws: true,
                    refuse: None,
                };
                match vop {
                    0 => return Some(false),
                    VB_LOOSE_EQ | VB_LOOSE_NEQ
                        if self.imode.is_none() && self.nullish_operand(pc, x, y).is_some() =>
                    {
                        let v = self.nullish_operand(pc, x, y)?;
                        let fused = self.fusable(pc, ops, dst).filter(|f| !f.store);
                        self.nullish(a, labels, pc, reg, v, vop == VB_LOOSE_NEQ, dst, slow, fused)?;
                    }
                    VB_LOOSE_EQ | VB_LOOSE_NEQ => {
                        let fused = self.fusable(pc, ops, dst);
                        self.compare(
                            a,
                            labels,
                            pc,
                            reg,
                            CmpKind::Eq(vop == VB_LOOSE_NEQ),
                            dst,
                            x,
                            y,
                            slow,
                            fused,
                        )?;
                    }
                    _ => self.bitwise(a, (labels, ops), pc, reg, vop, dst, x, y, slow),
                }
            }
            GenericOp::Lt { dst, a: x, b: y } => {
                let slow = StubKind::Helper {
                    helper: self.env.lt,
                    a: x,
                    b: y,
                    extra: None,
                    dst,
                    throws: true,
                    refuse: None,
                };
                let fused = self.fusable(pc, ops, dst);
                self.compare(a, labels, pc, reg, CmpKind::Rel(0), dst, x, y, slow, fused)?;
            }
            GenericOp::Compare {
                dst,
                a: x,
                b: y,
                op: cop,
                pc: opc,
            } => {
                let fused = self.fusable(pc, ops, dst);
                self.compare(
                    a,
                    labels,
                    pc,
                    reg,
                    CmpKind::Rel(cop),
                    dst,
                    x,
                    y,
                    if self.env.str_compare != 0 {
                        StubKind::Helper {
                            helper: self.env.str_compare,
                            a: x,
                            b: y,
                            extra: Some(u64::from(cop)),
                            dst,
                            throws: false,
                            refuse: Some(opc),
                        }
                    } else {
                        StubKind::Exec { pc: opc }
                    },
                    fused,
                )?;
            }
            GenericOp::StrictEq { dst, a: x, b: y } => {
                let slow = StubKind::StrictEq {
                    a: x,
                    b: y,
                    dst,
                    bail: None,
                    way: self.eq_ways.get(pc).copied().flatten(),
                };
                let fused = self.fusable(pc, ops, dst);
                // Against a constant: the bits alone (in a general-purpose
                // register, no type test, no slow path).
                // So is one against `undefined`, `null` or a boolean: such a
                // value is `===` only to itself.
                let konst = |r| {
                    self.const_num_bits_at(pc, r)
                        .or_else(|| self.const_imm_bits_at(pc, r))
                };
                let id = |r: u16| self.ident.get(r as usize).copied().unwrap_or(false);
                let kind = match (konst(y), konst(x)) {
                    (Some(k), _) if x != y => CmpKind::Bits(x, k),
                    (_, Some(k)) if x != y => CmpKind::Bits(y, k),
                    _ if x != y && (id(x) || id(y)) => CmpKind::Same(x, y),
                    _ => CmpKind::Eq(false),
                };
                self.compare(a, labels, pc, reg, kind, dst, x, y, slow, fused)?;
            }
            GenericOp::ToNumeric { dst, src, pc: opc } => {
                if self.fused_step(a, reg, pc, ops) {
                    return Some(true);
                }
                if self.tonum_step(a, reg, pc, ops) {
                    return Some(true);
                }
                let resume = a.new_label();
                if self.ty(pc, src) != T_NUM {
                    let stub = a.new_label();
                    self.num_guard(a, reg, src, stub);
                    self.stub(stub, resume, reg, StubKind::Exec { pc: opc });
                }
                self.copy_reg(a, reg, dst, src);
                a.bind(resume);
            }
            GenericOp::Step {
                dst,
                src,
                dec,
                pc: opc,
            } => {
                let resume = a.new_label();
                if self.ty(pc, src) != T_NUM {
                    let stub = a.new_label();
                    self.num_guard(a, reg, src, stub);
                    self.stub(stub, resume, reg, StubKind::Exec { pc: opc });
                }
                // `x ± 1` of a canonical NaN is that NaN, so no fix-up is needed.
                self.load_xmm0(a, reg, src);
                // addsd / subsd xmm0, [rip + 1.0]
                a.sse_rip_const(0xf2, if dec { 0x5c } else { 0x58 }, 0, 1.0f64.to_bits());
                self.store_xmm0(a, reg, dst);
                a.bind(resume);
            }
            GenericOp::Interp { .. }
                if reg.is_some()
                    && matches!(bc, Op::LoadGlobal { .. } | Op::StoreGlobal { .. }) =>
            {
                let k = *self.gslot.get(pc)?;
                if k == u32::MAX {
                    return None;
                }
                let sd = self.gslot_disp(k);
                if let Some(ri) = reg
                    && self.regions[ri].spec.is_some()
                {
                    return self.spec_global(a, ri, pc, sd);
                }
                let retry = a.new_label();
                let stub = a.new_label();
                let resume = a.new_label();
                a.bind(retry);
                match *bc {
                    Op::LoadGlobal { dst, .. } => {
                        if (dst as usize) >= self.env.n_regs {
                            return None;
                        }
                        a.load_rax(sd);
                        a.test_rax_rax();
                        a.jcc(CC_E, stub);
                        match self.xmm_of(reg, dst) {
                            // movsd xmm, [rax]
                            Some(x) => a.sse_mem_rax(0x10, x),
                            None => {
                                a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                                self.store_gpr(a, reg, RAX, dst);
                            }
                        }
                    }
                    Op::StoreGlobal { src, .. } => {
                        if (src as usize) >= self.env.n_regs {
                            return None;
                        }
                        let mirror = super::global_mirror::mirror_cell(bc);
                        a.load_rcx(sd);
                        a.raw(&[0x48, 0x85, 0xc9]); // test rcx, rcx
                        a.jcc(CC_E, stub);
                        match self.xmm_of(reg, src) {
                            Some(x) => {
                                a.sse_mem_rcx(0x11, x); // movsd [rcx], xmm
                                // (A promoted register holds any value's
                                // bits, a heap handle's among them.)
                                if let Some(cell) = mirror {
                                    a.movq_gpr_x(RAX, x);
                                    let h = a.new_label();
                                    a.gm_store_gpr(cell, RCX, RAX, h);
                                    self.stub(
                                        h,
                                        resume,
                                        reg,
                                        StubKind::Mirror { pc: pc as u32, src },
                                    );
                                }
                            }
                            None => {
                                self.load_gpr(a, reg, RAX, src);
                                a.raw(&[0x48, 0x89, 0x01]); // mov [rcx], rax
                                // A heap handle's mirror needs the write
                                // barrier: `jit_helper_global_mirror`.
                                if let Some(cell) = mirror {
                                    let h = a.new_label();
                                    a.gm_store_gpr(cell, RCX, RAX, h);
                                    self.stub(
                                        h,
                                        resume,
                                        reg,
                                        StubKind::Mirror { pc: pc as u32, src },
                                    );
                                }
                            }
                        }
                    }
                    _ => return None,
                }
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::GlobalRef { pc, retry });
            }
            GenericOp::Interp { .. }
                if reg.is_none()
                    && matches!(
                        bc,
                        Op::LoadGlobal { .. } | Op::RequireObjectCoercible { .. }
                    ) =>
            {
                let op_ptr = self.env.bytecode.wrapping_add(pc) as i64;
                let slow = a.new_label();
                let done = a.new_label();
                match *bc {
                    Op::LoadGlobal { dst, .. } => {
                        if (dst as usize) >= self.env.n_regs {
                            return None;
                        }
                        // A plain binding: read it in place (no one-op
                        // interpreter frame).
                        a.mov_rdi_r15();
                        a.movabs_argreg(1, op_ptr);
                        a.movabs_rax(self.env.global_ref as i64);
                        a.call_rax();
                        a.test_rax_rax();
                        a.jcc(CC_E, slow);
                        a.raw(&[0x48, 0x8b, 0x00]); // mov rax, [rax]
                        a.store_rax(disp(dst));
                    }
                    Op::RequireObjectCoercible { src, .. } => {
                        if (src as usize) >= self.env.n_regs {
                            return None;
                        }
                        // Only `undefined` / `null` throw. (The usual
                        // receiver, a heap handle, passes at once.)
                        a.load_rax(disp(src));
                        a.p_cmp_handle_floor(super::call_seq::r::RAX);
                        a.g_jcc(super::call_seq::cc::AE, done);
                        a.movabs_r11(NanBox::undefined().to_bits() as i64);
                        a.cmp_rax_r11();
                        a.jcc(CC_E, slow);
                        a.movabs_r11(NanBox::null().to_bits() as i64);
                        a.cmp_rax_r11();
                        a.jcc(CC_E, slow);
                    }
                    _ => return None,
                }
                a.jmp(done);
                a.bind(slow);
                a.mov_rdi_r15();
                a.mov_rsi_rbx();
                a.movabs_argreg(2, self.env.n_regs as i64);
                a.movabs_argreg(3, op_ptr);
                a.movabs_rax(self.env.exec_op as i64);
                a.call_rax();
                a.movabs_r11(NanBox::jit_throw_bits() as i64);
                a.cmp_rax_r11();
                a.je(throw_exit);
                a.bind(done);
            }
            GenericOp::Interp { pc: opc } if matches!(bc, Op::Neg { .. } | Op::BitNot { .. }) => {
                let (dst, src, neg) = match *bc {
                    Op::Neg { dst, a } => (dst, a, true),
                    Op::BitNot { dst, a } => (dst, a, false),
                    _ => return Some(false),
                };
                if (src as usize) >= self.env.n_regs || (dst as usize) >= self.env.n_regs {
                    return None;
                }
                let resume = a.new_label();
                let stub = a.new_label();
                // (Untested, `KATAAN_JIT_NEGTAG`: every value but a Number
                // reads as a NaN `f64`, which stays one negated — the op's
                // stub then runs it, as it does a NaN Number's — and whose
                // truncation is the "indefinite" integer `to_int32` sends
                // to the stub.)
                let untested = self.ty(pc, src) != T_NUM && neg_tag_enabled();
                if self.ty(pc, src) != T_NUM && !untested {
                    self.num_guard(a, reg, src, stub);
                }
                if neg {
                    self.load_gpr(a, reg, RAX, src);
                    a.movabs_r11(SIGN as i64);
                    a.raw(&[0x4c, 0x31, 0xd8]); // xor rax, r11
                    a.movq_x_gpr(0, RAX);
                    if untested {
                        a.sse_rr(0x66, 0x2e, 0, 0); // ucomisd xmm0, xmm0
                        a.jcc(CC_P, stub);
                    } else {
                        self.canon_xmm0(a, reg);
                    }
                } else {
                    self.to_int32(a, reg, RAX, src, stub);
                    a.not_eax();
                    a.to_int32_rax();
                    a.cvtsi2sd_x_gpr(0, RAX);
                }
                self.store_xmm0(a, reg, dst);
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::Exec { pc: opc });
            }
            // `if (!x)` on a proven boolean or Number: the test branches on
            // `x`'s truthiness itself, the not's boolean never stored.
            GenericOp::Not { dst, a: x } if self.not_test(pc, ops, dst, x).is_some() => {
                let target = self.not_test(pc, ops, dst, x)?;
                if self.ty(pc, x) == T_BOOL {
                    self.load_gpr(a, reg, RAX, x);
                    a.movabs_r11(self.tag_true as i64);
                    a.cmp_rax_r11();
                    self.jcc_to(a, labels, reg, CC_E, target);
                } else {
                    // Truthy (to `target`) when neither zero nor NaN.
                    let xr = self.xmm_src(a, reg, x, 0);
                    a.sse_rr(0x66, 0x57, 1, 1); // xorpd xmm1, xmm1
                    a.sse_rr(0x66, 0x2e, xr, 1); // ucomisd x, xmm1 (ZF: zero or NaN)
                    self.jcc_to(a, labels, reg, CC_NE, target);
                }
                self.skip_op(pc + 1);
            }
            // `if (!x)` in a promoted loop, `x` of any type: the test
            // branches on `x`'s truthiness itself (`KATAAN_JIT_NOTANY`).
            GenericOp::Not { dst, a: x } if self.not_test_any(pc, ops, reg, dst, x).is_some() => {
                let target = self.not_test_any(pc, ops, reg, dst, x)?;
                self.branch_on_truthy(a, labels, (pc, reg), x, target, true);
                self.skip_op(pc + 1);
            }
            GenericOp::JumpIfFalse { cond, target } => {
                let back = target <= pc;
                if back && reg.is_none() {
                    return Some(false);
                }
                let t = self.ty(pc, cond);
                if reg.is_none() && t != T_NUM && t != T_BOOL {
                    return Some(false);
                }
                if back {
                    // An in-region backward conditional branch is never a region's
                    // (the planner admits only unconditional back-edges).
                    return None;
                }
                if !self.forin_true(pc) {
                    self.branch_if_false(a, labels, pc, reg, cond, target);
                }
            }
            GenericOp::Jump { target } if reg.is_some() => {
                let ri = reg?;
                if target <= pc {
                    // The region's back-edge (or, in a loop nest, an inner
                    // loop's): poll, then the in-region header.
                    let nested = pc != self.regions[ri].end || target != self.regions[ri].head;
                    if nested && !self.regions[ri].loops.contains(&(target, pc)) {
                        return None;
                    }
                    // (With nothing to do before the header, the quiet path
                    // goes straight there.)
                    let skip = if self.regions[ri].int.is_none() && self.imode.is_none() {
                        if nested {
                            *labels.get(target)?
                        } else {
                            self.regions[ri].inner?
                        }
                    } else {
                        a.new_label()
                    };
                    let direct = self.regions[ri].int.is_none() && self.imode.is_none();
                    let poll = a.new_label();
                    super::call_seq::emit_leave_check(a, &self.env.layout, target, poll);
                    a.dec_frame8(COUNTDOWN);
                    a.jne(skip);
                    a.bind(poll);
                    let validate = self.regions[ri].spec.is_some();
                    // (Every poll decays the leave count, the quiet ones
                    // too: an activation's first back-edge polls, so a
                    // loop that leaves once per activation after some
                    // fast iterations — a polymorphic call's way it could
                    // not inline, met last — keeps its fast version.)
                    if validate {
                        self.decay_leaves(a, ri);
                    }
                    super::call_seq::emit_quiet_poll(
                        a,
                        &self.env.layout,
                        i32::from(COUNTDOWN),
                        skip,
                    );
                    self.flush(a, reg);
                    a.mov_rdi_r15();
                    a.mov_rsi_rbx();
                    a.movabs_argreg(2, self.env.n_regs as i64);
                    a.movabs_argreg(3, self.env.bytecode as i64);
                    a.movabs_argreg(4, self.env.bytecode_len as i64);
                    a.movabs_argreg(5, target as i64);
                    a.movabs_rax(self.env.backedge as i64);
                    a.call_rax();
                    a.movabs_r11(NanBox::jit_throw_bits() as i64);
                    a.cmp_rax_r11();
                    a.je(throw_exit);
                    // Leaving at the header: the flush above wrote back
                    // everything the interpreter can read there.
                    a.movabs_r11(NanBox::jit_exit_bits() as i64);
                    a.cmp_rax_r11();
                    a.je(self.leave_exit?);
                    a.store_rax_frame8(COUNTDOWN);
                    if validate {
                        self.refresh_globals(a, ri, true);
                        self.spec_globals_ready(a, ri, target)?;
                        self.hoist_views(a, ri, target);
                    }
                    self.reload(a, reg);
                    if !validate {
                        self.refresh_globals(a, ri, false);
                    }
                    if !direct {
                        a.bind(skip);
                    }
                    if nested {
                        a.jmp(*labels.get(target)?);
                    } else {
                        self.retry_int(a, ri)?;
                        a.jmp(self.regions[ri].inner?);
                    }
                } else {
                    self.jump(a, labels, reg, target);
                }
            }
            GenericOp::Interp { pc: opc }
                if reg.is_some() && matches!(bc, Op::RequireObjectCoercible { .. }) =>
            {
                let Op::RequireObjectCoercible { src, .. } = *bc else {
                    return None;
                };
                if (src as usize) >= self.env.n_regs {
                    return None;
                }
                if self.roc_folded(pc) {
                    // The `Math.f(x)` call after it checks instead.
                    return Some(true);
                }
                // Checked on entry to the fast version, and unchanged since.
                if !self.copy
                    && self.copy_label(pc).is_some()
                    && reg.is_some_and(|ri| self.regions[ri].roc_entry.contains(&src))
                {
                    return Some(true);
                }
                // Only `undefined` / `null` throw (the interpreter's op).
                // (The usual receiver, a heap handle, passes at once.)
                let stub = a.new_label();
                let resume = a.new_label();
                self.load_gpr(a, reg, RAX, src);
                a.p_cmp_handle_floor(super::call_seq::r::RAX);
                a.g_jcc(super::call_seq::cc::AE, resume);
                a.movabs_r11(NanBox::undefined().to_bits() as i64);
                a.cmp_rax_r11();
                a.jcc(CC_E, stub);
                a.movabs_r11(NanBox::null().to_bits() as i64);
                a.cmp_rax_r11();
                a.jcc(CC_E, stub);
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::Exec { pc: opc });
            }
            // A captured binding's read whose value a register already
            // holds, in the speculative version (`plan_reuse`).
            GenericOp::CellGet { dst, .. }
                if reg.is_some_and(|ri| self.regions[ri].spec.is_some())
                    && let Some(src) = self.reuse_planned(pc) =>
            {
                if (dst as usize) >= self.env.n_regs || (src as usize) >= self.env.n_regs {
                    return None;
                }
                self.copy_reg(a, reg, dst, src);
            }
            // A property read whose value a register already holds, in the
            // speculative version (`plan_reuse`).
            GenericOp::GetProp { dst, .. }
                if reg.is_some_and(|ri| self.regions[ri].spec.is_some())
                    && let Some(src) = self.reuse_planned(pc) =>
            {
                if (dst as usize) >= self.env.n_regs || (src as usize) >= self.env.n_regs {
                    return None;
                }
                self.copy_reg(a, reg, dst, src);
            }
            // The generic emitter's (see `generic_region_op`).
            _ if reg.is_some() && generic_region_op(&op, bc, self.sa(pc)) => return Some(false),
            _ => {
                if reg.is_some() {
                    // The planner admitted an op this emitter does not handle.
                    return None;
                }
                return Some(false);
            }
        }
        Some(true)
    }

    /// For a deoptimization exit the generic emitter takes at the start of
    /// op `pc` (`super::sink`): outside a promoted region, nothing to do
    /// (`Some` of nothing); in one without a speculative or an integer
    /// version, the stores of its promoted registers live there (as a call's
    /// spill: the exit's interpreter then reads them from the register
    /// file); in any other, `None` (no exit there).
    pub(super) fn exit_spill(&self, pc: usize) -> Option<Vec<(u8, i32)>> {
        let Some(ri) = self.region_of.get(pc).copied().filter(|&r| r != u32::MAX) else {
            return Some(Vec::new());
        };
        let rg = self.regions.get(ri as usize)?;
        if rg.spec.is_some() || rg.int.is_some() || rg.alt_int.is_some() || self.imode.is_some() {
            return None;
        }
        Some(
            self.call_spill(pc)
                .into_iter()
                .filter(|e| e.2)
                .map(|(x, d, _)| (x, d))
                .collect(),
        )
    }

    /// The promoted registers live at region op `pc` that a call in the
    /// generic emitter's code for it must store before it and reload after
    /// it, as `(xmm, register-file displacement, store first)` (empty outside
    /// a region). A temporary op `pc` first defines holds nothing yet: it is
    /// reloaded but never stored.
    pub(super) fn call_spill(&self, pc: usize) -> Vec<(u8, i32, bool)> {
        let Some(ri) = self.region_at(pc) else {
            return Vec::new();
        };
        let rg = &self.regions[ri];
        rg.slots
            .iter()
            .filter(|s| s.start <= pc && pc <= s.end)
            .map(|s| (s.xmm, disp(s.reg), s.dirty && rg.defined(s, pc, pc)))
            .collect()
    }

    /// The global binding slots of op `pc`'s region that every call the
    /// generic emitter's code for the op makes re-checks after it returns
    /// (`X64Assembler::set_call_globals`): the region's epoch slot, then its
    /// validated binding address slots ??? when the region has global ops and
    /// no speculative version (whose fast version makes no call that rejoins
    /// it). A call (a slow path, a getter, a `valueOf`, a callee) may run
    /// Rust code that changes what those addresses mean, e.g. a
    /// `defineProperty` making a global `var` non-writable, or a new global
    /// binding moving the others; they are then dropped exactly as a
    /// back-edge poll drops them ([`Self::refresh_globals`]), else the loop
    /// would go on using them until its next poll. Empty otherwise.
    pub(super) fn call_globals(&self, pc: usize) -> Vec<i32> {
        let Some(ri) = self.region_at(pc) else {
            return Vec::new();
        };
        if self.regions[ri].spec.is_some() || self.region_gslots[ri].is_empty() {
            return Vec::new();
        }
        let mut v = vec![self.gslot_disp((self.n_gslots + ri) as u32)];
        v.extend(self.region_gslots[ri].iter().map(|&k| self.gslot_disp(k)));
        v
    }

    /// The SSE register a region op `pc`'s result register `dst` is promoted
    /// to: the generic emitter's fast path may leave the result there only
    /// (the register is dirty, so a flush stores it), and must then skip the
    /// reload [`after_generic`](Self::after_generic) emits for its slow
    /// paths.
    pub(super) fn result_xmm(&self, pc: usize, dst: u16) -> Option<u8> {
        let ri = self.region_at(pc)?;
        self.regions[ri]
            .slots
            .iter()
            .find(|s| s.reg == dst && s.start <= pc && pc <= s.end)
            .map(|s| s.xmm)
    }

    /// For a generic region op `pc` that may read operand `r` from an SSE
    /// register (a `SetProp`'s value, an inline `Math.f(x)`'s argument: see
    /// `plan_regions`): the register, when `r` is promoted there and the op
    /// is in a speculative fast version with `r` a Number — every path of
    /// the op but its inline one then leaves for the plain copy, through a
    /// flush that stores `r`. Otherwise `r` (if promoted) is first stored
    /// to the register file, which every path of the op then reads.
    /// (`inline`: whether the op's code has its inline path at all.)
    pub(super) fn operand_xmm(
        &self,
        a: &mut X64Assembler,
        pc: usize,
        r: u16,
        inline: bool,
    ) -> Option<u8> {
        let x = self.result_xmm(pc, r)?;
        if inline && self.in_spec(pc) && self.copy_label(pc).is_some() && self.is_number_at(pc, r) {
            return Some(x);
        }
        a.movsd_mem_x(disp(r), x);
        None
    }

    /// For an inlined call's guard at region op `pc`: stores its promoted
    /// arguments to the register file, where the activation's
    /// materialization reads them (`call_seq::emit_inline_stub`; the
    /// inlined body never writes them, so they stay true there until its
    /// end). `plan_regions` leaves them promoted: the guard itself does not
    /// read them.
    ///
    /// A lazily pending activation's (`lazy`: its `InlineLeave`, in a fast
    /// version) argument whose SSE register holds it through the whole body
    /// is left out: it is stored only on the way to where the activation
    /// may be materialized, a leave for the plain copy from inside the body
    /// (whose flush stores it, [`store_lazy_args`](Self::store_lazy_args))
    /// or a call there (`X64Assembler::inline_frame_hook`). Returns those,
    /// as `(xmm, register)`.
    pub(crate) fn guard_args(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
        args: &[u16],
        lazy: Option<usize>,
    ) -> Vec<(u8, u16)> {
        let mut deferred = Vec::new();
        let ri = self.region_at(pc);
        for (i, &r) in args.iter().enumerate() {
            if args[..i].contains(&r) {
                continue;
            }
            if self.is_int(r) {
                // (Its shadow, `ishadow_uses`, may be an SSE register.)
                self.int_to_file(a, r);
                continue;
            }
            if let Some(x) = self.result_xmm(pc, r) {
                let held = |l: usize| {
                    ri.is_some_and(|ri| {
                        self.regions[ri]
                            .slots
                            .iter()
                            .any(|s| s.reg == r && s.xmm == x && s.start <= pc && l <= s.end)
                    })
                };
                match lazy {
                    Some(l) if !self.copy && held(l) => deferred.push((x, r)),
                    _ => a.movsd_mem_x(disp(r), x),
                }
            }
        }
        if let (Some(l), false) = (lazy, deferred.is_empty()) {
            let int = self.imode.is_some();
            self.lazy_args.push((pc, l, int, deferred.clone()));
        }
        deferred
    }

    /// In a flush at the current pc of a fast version: the arguments of the
    /// lazily pending activation whose body the pc lies in that its guard
    /// left in their SSE registers ([`guard_args`](Self::guard_args)), into
    /// the register file, where the activation's materialization reads them.
    fn store_lazy_args(&self, a: &mut X64Assembler) {
        if self.copy {
            return;
        }
        let pc = self.cur_pc;
        let int = self.imode.is_some();
        for w in &self.lazy_args {
            if w.0 < pc && pc <= w.1 && w.2 == int {
                for &(x, r) in &w.3 {
                    a.movsd_mem_x(disp(r), x);
                }
            }
        }
    }

    /// Whether register `r` provably holds a Number on entry to op `pc` (in
    /// a speculative region, under its speculation).
    pub(super) fn is_number_at(&self, pc: usize, r: u16) -> bool {
        self.ty(pc, r) == T_NUM
    }

    /// Whether element read `pc`, emitted in a speculative region's fast
    /// version (or its integer version), is a numeric element read
    /// ([`plan_num_reads`]): every path of it that may find a value other
    /// than a Number must check it, and leave for the plain copy when it is
    /// none.
    pub(super) fn num_read(&self, pc: usize) -> bool {
        self.region_at(pc).is_some_and(|ri| {
            self.regions[ri].spec.is_some() && self.regions[ri].num_reads.contains(&pc)
        }) && self.copy_label(pc).is_some()
    }

    /// Whether the `RequireObjectCoercible` at `pc` of a speculative region's
    /// fast version emits nothing, its check folded into the inline
    /// `Math.f(x)` call on the same register right after it (no entry in
    /// between): that call's fast path proves its receiver an object (a
    /// heap handle walked to a plain object holding the built-in), and its
    /// every other path leaves for the plain copy *at this op* — which then
    /// runs the check, and throws, exactly as the interpreter would
    /// (nothing has happened since: the check has no other effect).
    pub(super) fn roc_folded(&self, pc: usize) -> bool {
        let (
            Some(&Op::RequireObjectCoercible { src, .. }),
            Some(call @ Op::CallMethod { recv, .. }),
        ) = (self.bc(pc), self.bc(pc + 1))
        else {
            return false;
        };
        src == *recv
            && super::inline_math(call).is_some()
            && self.in_spec(pc)
            && self.in_spec(pc + 1)
            && self.region_at(pc) == self.region_at(pc + 1)
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && self.copy_label(pc).is_some()
    }

    /// The register whose value the speculative version of region op `pc`
    /// (a `GetProp`) copies instead of reading the property ([`plan_reuse`]),
    /// in either version: the plain copy reads it, and the receiver cache
    /// must not count on that op's way access ([`recv_cache::plan`]).
    pub(super) fn reuse_planned(&self, pc: usize) -> Option<u16> {
        let ri = *self.region_of.get(pc)?;
        let r = self.regions.get(ri as usize)?;
        r.spec.as_ref()?;
        r.reuse.iter().find(|x| x.0 == pc).map(|x| x.1)
    }

    /// For an array iteration's step `pc` (`IterNext`) followed by the
    /// loop test `t = !done; if (!t) goto exit`: where the step's
    /// present-element path continues, the test skipped — that path leaves
    /// `done` as it found it, `false` (the step tests it is not `true`, and
    /// it is provably a boolean), so `t` is `true` and the branch falls
    /// through. Only when nothing else names `t` (dead past the branch),
    /// nothing branches to the test, and the loop body (`pc + 3`) lies in
    /// the same region (or both in none): the label in the version being
    /// emitted.
    pub(super) fn iter_step_body(&self, labels: &[Label], pc: usize) -> Option<Label> {
        let (
            Some(&Op::IterNext { done, .. }),
            Some(&Op::Not { dst: t, a }),
            Some(&Op::JumpIfFalse { cond, .. }),
        ) = (self.bc(pc), self.bc(pc + 1), self.bc(pc + 2))
        else {
            return None;
        };
        if a != done
            || cond != t
            || t == done
            || self.mentions_at(t, pc) != 2
            || self.is_target.get(pc + 1).copied().unwrap_or(true)
            || self.is_target.get(pc + 2).copied().unwrap_or(true)
            || !self.is_bool_at(pc, done)
            || pc + 3 >= self.region_of.len()
            || self.region_of[pc] != self.region_of[pc + 3]
        {
            return None;
        }
        // (No promoted register the step writes, which `after_generic`
        // would reload after it.)
        let (mut d, mut u) = (Vec::new(), Vec::new());
        def_use(self.bc(pc)?, &mut d, &mut u);
        if d.iter().any(|&r| self.result_xmm(pc, r).is_some()) {
            return None;
        }
        if self.copy {
            self.copy_label(pc + 3)
        } else {
            labels.get(pc + 3).copied()
        }
    }

    /// Whether register `r` provably holds a boolean on entry to op `pc` (in
    /// a speculative region, under its speculation).
    pub(super) fn is_bool_at(&self, pc: usize, r: u16) -> bool {
        self.ty(pc, r) == T_BOOL
    }

    /// `xmm = rax` (the bits).
    pub(super) fn set_xmm_from_rax(a: &mut X64Assembler, x: u8) {
        a.movq_x_gpr(x, RAX);
    }

    /// `xmm0 = (f64) (r8 + 1)`.
    pub(super) fn inc_r8_to_xmm0(a: &mut X64Assembler) {
        a.raw(&[0x49, 0xff, 0xc0]); // inc r8
        a.raw(&[0x0f, 0x57, 0xc0]); // xorps xmm0, xmm0 (no false dependency)
        a.raw(&[0xf2, 0x49, 0x0f, 0x2a, 0xc0]); // cvtsi2sd xmm0, r8
    }

    /// `rax` = the exact non-negative-or-not integer value of the Number in
    /// `xmm x` (an element read's promoted index), else to `miss` (a
    /// fraction, NaN, out of `i64`'s range). A non-Number (`check`: `x` is
    /// not proven a Number) needs no test of its own: every other `NanBox`
    /// reads as a NaN, which the exactness test rejects. Clobbers `xmm1`.
    pub(super) fn index_from_xmm(a: &mut X64Assembler, x: u8, check: bool, miss: Label) {
        let _ = check;
        a.cvttsd2si_gpr_x(RAX, x);
        a.cvtsi2sd_x_gpr(1, RAX);
        a.sse_rr(0x66, 0x2e, x, 1); // ucomisd x, xmm1
        a.jcc(CC_NE, miss);
        a.jcc(CC_P, miss);
    }

    /// `rax` = the truncation of the Number in `xmm x` (an element read's or
    /// write's promoted index proven integral, `is_integral_at`).
    pub(super) fn trunc_from_xmm(a: &mut X64Assembler, x: u8) {
        a.cvttsd2si_gpr_x(RAX, x);
    }

    /// Whether register `r` surely holds an integral Number on entry to op
    /// `pc` ([`I_INT`]).
    pub(super) fn is_integral_at(&self, pc: usize, r: u16) -> bool {
        self.ints.get(pc, r) == I_INT
    }

    /// `gpr = xmm x` (the bits; `gpr` one of `rax`/`rcx`/`rdx`).
    pub(super) fn gpr_from_xmm(a: &mut X64Assembler, gpr: u8, x: u8) {
        a.movq_gpr_x(gpr, x);
    }

    /// `xmm = (f64) rax`.
    pub(super) fn set_xmm_from_int_rax(a: &mut X64Assembler, x: u8) {
        a.cvtsi2sd_x_gpr(x, RAX);
    }

    /// `xmm0 = xmm x`.
    pub(super) fn xmm0_from_xmm(a: &mut X64Assembler, x: u8) {
        a.movapd_xx(0, x);
    }

    /// `xmm d = sqrt(xmm s)` (of a Number: a NaN result is the canonical NaN).
    pub(super) fn sqrt_xmm(a: &mut X64Assembler, d: u8, s: u8) {
        a.sse_rr(0xf2, 0x51, d, s); // sqrtsd d, s
    }

    /// `xmm = xmm0`.
    pub(super) fn set_xmm_from_xmm0(a: &mut X64Assembler, x: u8) {
        a.movapd_xx(x, 0);
    }

    /// After the generic emitter's code for region op `pc`: a promoted
    /// register it wrote (in the register file) is reloaded into its SSE
    /// register.
    pub(super) fn after_generic(&self, a: &mut X64Assembler, pc: usize) {
        let Some(ri) = self.region_at(pc) else { return };
        let Some(bc) = self.bc(pc) else { return };
        let (mut defs, mut uses) = (Vec::new(), Vec::new());
        def_use(bc, &mut defs, &mut uses);
        for s in &self.regions[ri].slots {
            if defs.contains(&s.reg) && s.start <= pc && pc <= s.end {
                a.movsd_x_mem(s.xmm, disp(s.reg));
            }
        }
    }

    /// Before the general `CallMethod` code of op `pc`: when it is a
    /// one-argument call of a `Math` function name, ask `jit_helper_math1`
    /// (the built-in still installed, a Number argument) for the result and
    /// jump to `done` with it stored; on a miss fall through to the general
    /// call. Emits nothing for any other call.
    pub(super) fn math_call(&self, a: &mut X64Assembler, pc: usize, done: Label) {
        let Some(Op::CallMethod {
            dst,
            recv,
            key,
            args,
        }) = self.bc(pc)
        else {
            return;
        };
        let n = self.env.n_regs;
        if args.len() != 1
            || (*dst as usize) >= n
            || (*recv as usize) >= n
            || (args[0] as usize) >= n
            || !matches!(
                key.as_str(),
                "sqrt"
                    | "abs"
                    | "floor"
                    | "ceil"
                    | "trunc"
                    | "round"
                    | "sign"
                    | "exp"
                    | "log"
                    | "sin"
                    | "cos"
                    | "tan"
                    | "atan"
                    | "cbrt"
            )
        {
            return;
        }
        let miss = a.new_label();
        a.mov_rdi_r15();
        a.load_argreg(1, disp(*recv));
        a.load_argreg(2, disp(args[0]));
        a.movabs_argreg(3, self.env.bytecode.wrapping_add(pc) as i64);
        a.movabs_rax(self.env.math1 as i64);
        a.call_rax();
        a.movabs_r11(NanBox::jit_throw_bits() as i64);
        a.cmp_rax_r11();
        a.jcc(CC_E, miss);
        a.store_rax(disp(*dst));
        a.jmp(done);
        a.bind(miss);
    }

    fn bc(&self, pc: usize) -> Option<&Op> {
        if pc >= self.env.bytecode_len {
            return None;
        }
        // SAFETY: `bytecode` points at `bytecode_len` ops that outlive the
        // compilation (`compile_generic`'s `bytecode` argument).
        #[allow(unsafe_code)]
        Some(unsafe { &*self.env.bytecode.add(pc) })
    }

    /// Whether the comparison at `pc` writing `dst` can branch directly into the
    /// `JumpIfFalse` that follows it, or into one after a `Not` of it (`t =
    /// !c; if (!t) …`, i.e. `if (c)` with the sense flipped: `!==`, `>=`,
    /// `if (!(a < b))`), see [`Fused`]. Never in a speculative loop's plain
    /// copy.
    pub(super) fn fusable(&self, pc: usize, ops: &[GenericOp], dst: u16) -> Option<Fused> {
        if self.copy {
            return None;
        }
        self.fuse_shape(pc, ops, dst)
    }

    /// A test the generic emitter's op at `pc` (one that writes a boolean
    /// into `dst`, which its code tells apart by branches anyway) may take
    /// over: the `JumpIfFalse` right after, with `dst` dead past it and
    /// nothing else reaching it, in the same region (not through a `Not`;
    /// not in a region's integer version or plain copy, whose labels are
    /// their own). The op's branches then go to the test's target or on
    /// past it ([`skip_fused`](Self::skip_fused)), as `jump_from(pc + 1,
    /// …)` would take them.
    pub(super) fn fused_branch(&self, pc: usize, ops: &[GenericOp], dst: u16) -> Option<Fused> {
        if self.imode.is_some() {
            return None;
        }
        self.fusable(pc, ops, dst).filter(|f| !f.store && !f.neg)
    }

    /// Gives the generator the body's backward liveness (`live`, over the
    /// bytecode it compiles, with `catches` its `catch` entries), for
    /// [`fusable`](Self::fusable)'s test of a boolean dead past its test
    /// (`KATAAN_JIT_FUSEDEAD=0`: not given).
    pub(super) fn set_live(&mut self, live: Option<&(usize, Vec<u64>)>, catches: &[usize]) {
        let Some((words, l)) = live.filter(|_| fuse_dead_enabled()) else {
            return;
        };
        let mut at_catch = vec![0u64; *words];
        for &c in catches {
            for (w, x) in at_catch.iter_mut().enumerate() {
                *x |= l.get(c * words + w).copied().unwrap_or(u64::MAX);
            }
        }
        self.live = Some((*words, l.clone(), at_catch));
    }

    /// Whether register `r` is dead on entry to op `pc` by the body's
    /// liveness ([`NumGen::set_live`]) and at every `catch` entry; `false`
    /// when unknown.
    fn dead_at(&self, pc: usize, r: u16) -> bool {
        let Some((words, live, at_catch)) = &self.live else {
            return false;
        };
        let (w, bit) = (r as usize / 64, 1u64 << (r % 64));
        (r as usize) < self.env.n_regs
            && at_catch.get(w).is_some_and(|x| x & bit == 0)
            && live.get(pc * words + w).is_some_and(|x| x & bit == 0)
    }

    /// [`fusable`](Self::fusable)'s test of the ops themselves. Through a
    /// `Not`, only when neither boolean is read by anything else (both dead
    /// past the test) and nothing branches to the `Not` or the test.
    /// (The test's boolean needs no store when nothing else names it, or —
    /// with the body's liveness, [`NumGen::set_live`] — when it is dead on
    /// both of the test's ways: every path on writes it before any read.)
    fn fuse_shape(&self, pc: usize, ops: &[GenericOp], dst: u16) -> Option<Fused> {
        let m = |r: u16| self.mentions_at(r, pc);
        let tgt = |q: usize| self.is_target.get(q).copied().unwrap_or(true);
        match ops.get(pc + 1) {
            Some(&GenericOp::JumpIfFalse { cond, target }) if cond == dst && target > pc + 1 => {
                let dead = || self.dead_at(pc + 2, dst) && self.dead_at(target, dst);
                let store = (m(dst) > 2 && !dead()) || tgt(pc + 1);
                // Fusing skips op `pc + 1`'s own code on the fast path, so that op
                // must belong to the same region as `pc`.
                (self.region_at(pc + 1) == self.region_at(pc)).then_some(Fused {
                    target,
                    store,
                    neg: false,
                })
            }
            Some(&GenericOp::Not { dst: n, a }) if a == dst => {
                let Some(&GenericOp::JumpIfFalse { cond, target }) = ops.get(pc + 2) else {
                    return None;
                };
                // (`Not { dst: c, a: c }`: the compare, the not twice, the
                // test.)
                let dead = if n == dst {
                    m(dst) == 4
                } else {
                    m(dst) == 2 && m(n) == 2
                };
                (cond == n
                    && target > pc + 2
                    && dead
                    && !tgt(pc + 1)
                    && !tgt(pc + 2)
                    && self.region_at(pc + 1) == self.region_at(pc)
                    && self.region_at(pc + 2) == self.region_at(pc))
                .then_some(Fused {
                    target,
                    store: false,
                    neg: true,
                })
            }
            _ => None,
        }
    }

    /// For `t = !x; if (!t) goto target` at `pc` with `x` a proven boolean
    /// or Number: `target`, when the test may branch on `x` itself (`t` read
    /// by nothing else, nothing else reaching the test, both ops in one
    /// region; not in a region's plain copy or integer version).
    fn not_test(&self, pc: usize, ops: &[GenericOp], dst: u16, x: u16) -> Option<usize> {
        let Some(&GenericOp::JumpIfFalse { cond, target }) = ops.get(pc + 1) else {
            return None;
        };
        let t = self.ty(pc, x);
        (!self.copy
            && self.imode.is_none()
            && cond == dst
            && dst != x
            && target > pc + 1
            && (t == T_BOOL || t == T_NUM)
            && self.mentions_at(dst, pc) == 2
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && self.region_at(pc + 1) == self.region_at(pc))
        .then_some(target)
    }

    /// [`not_test`](Self::not_test) in a promoted loop (`reg`), `x` of any
    /// type: the `JumpIfFalse` target of `dst = !x` when only that branch
    /// reads `dst` (`KATAAN_JIT_NOTANY`; the generic emitter's own
    /// `recv_cache::not_branches` does as much outside promoted loops).
    fn not_test_any(
        &self,
        pc: usize,
        ops: &[GenericOp],
        reg: Option<usize>,
        dst: u16,
        x: u16,
    ) -> Option<usize> {
        let Some(&GenericOp::JumpIfFalse { cond, target }) = ops.get(pc + 1) else {
            return None;
        };
        (reg.is_some()
            && not_any_enabled()
            && !self.copy
            && self.imode.is_none()
            && cond == dst
            && dst != x
            && target > pc + 1
            && self.mentions_at(dst, pc) == 2
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && self.region_at(pc + 1) == self.region_at(pc))
        .then_some(target)
    }

    /// [`not_test`](Self::not_test) in a speculative region's integer
    /// version, `x` an int register: the `JumpIfFalse` target of
    /// `dst = !x` when only that branch reads `dst`.
    fn int_not_test(&self, pc: usize, ops: &[GenericOp], dst: u16, x: u16) -> Option<usize> {
        let Some(&GenericOp::JumpIfFalse { cond, target }) = ops.get(pc + 1) else {
            return None;
        };
        (self.imode.is_some()
            && cond == dst
            && dst != x
            && target > pc + 1
            && self.mentions_at(dst, pc) == 2
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && self.region_at(pc + 1) == self.region_at(pc))
        .then_some(target)
    }

    /// Whether op `pc` is a `Not` the comparison right before it may fuse
    /// through ([`fusable`](Self::fusable)), its boolean then never stored:
    /// the `Not`'s start is no point where the register file is complete
    /// (`deopt`).
    pub(super) fn not_fused_through(&self, pc: usize, ops: &[GenericOp]) -> bool {
        let Some(q) = pc.checked_sub(1) else {
            return false;
        };
        let dst = match ops.get(q) {
            Some(
                &(GenericOp::Lt { dst, .. }
                | GenericOp::Compare { dst, .. }
                | GenericOp::StrictEq { dst, .. }
                | GenericOp::ValueBin { dst, .. }),
            ) => dst,
            _ => return false,
        };
        self.fuse_shape(q, ops, dst).is_some_and(|f| f.neg)
    }

    fn stub(&mut self, entry: Label, resume: Label, region: Option<usize>, kind: StubKind) {
        // The integer version runs no slow path itself: it hands the op to the
        // double version.
        let kind = match kind {
            // (`===` decides most pairs inline, the int GPRs kept: only
            // the helper's pairs bail, `emit_strict_eq_stub`.)
            StubKind::StrictEq { a, b, dst, way, .. } if self.imode.is_some() => {
                StubKind::StrictEq {
                    a,
                    b,
                    dst,
                    bail: Some(self.cur_pc as u32),
                    way,
                }
            }
            StubKind::Helper { .. }
            | StubKind::Exec { .. }
            | StubKind::Mirror { .. }
            | StubKind::Truthy { .. }
                if self.imode.is_some() =>
            {
                StubKind::Bail {
                    pc: self.cur_pc as u32,
                    store: true,
                }
            }
            // `===` decides most pairs with no call: only the rest leave.
            StubKind::StrictEq { a, b, dst, way, .. }
                if region.is_some_and(|ri| self.regions[ri].spec.is_some()) =>
            {
                StubKind::StrictEq {
                    a,
                    b,
                    dst,
                    bail: Some(self.bail_pc(self.cur_pc) as u32),
                    way,
                }
            }
            // In a speculative region every slow path that would run Rust
            // code leaves for the plain copy (the fast version makes no call:
            // see `in_spec`).
            StubKind::Helper { .. }
            | StubKind::Exec { .. }
            | StubKind::Mirror { .. }
            | StubKind::Truthy { .. }
                if region.is_some_and(|ri| self.regions[ri].spec.is_some()) =>
            {
                StubKind::SpecBail {
                    pc: self.bail_pc(self.cur_pc) as u32,
                    alloc: false,
                    push: false,
                }
            }
            k => k,
        };
        self.stubs.push(Stub {
            entry,
            resume,
            region,
            pc: self.cur_pc,
            kind,
            branch: None,
            ibranch: None,
            nostore: false,
            demote: None,
            int: self.imode.is_some(),
            copy: self.copy,
            restore: self.int_saved,
            plain: self.plain_lazy.clone(),
        });
    }

    /// Stores the promoted registers live at the current pc that the region
    /// writes back to the register file.
    fn flush(&self, a: &mut X64Assembler, reg: Option<usize>) {
        let Some(ri) = reg else { return };
        if self.imode == Some(ri) {
            self.iflush(a, ri);
            return;
        }
        let pc = self.cur_pc;
        let to = self.bail_pc(pc);
        let rg = &self.regions[ri];
        for s in &rg.slots {
            // A temporary op `pc` first defines holds no value yet (its first
            // mention is a write: a read would make it live at the header).
            if s.dirty && s.start <= pc && pc <= s.end && rg.defined(s, pc, to) {
                a.movsd_mem_x(disp(s.reg), s.xmm);
            }
        }
        self.store_lazy_args(a);
    }

    /// Reloads the promoted registers live at the current pc from the register
    /// file (after a call: the SSE registers are caller-saved).
    fn reload(&self, a: &mut X64Assembler, reg: Option<usize>) {
        let Some(ri) = reg else { return };
        if self.imode == Some(ri) {
            self.ireload(a, ri);
            return;
        }
        let pc = self.cur_pc;
        // A temporary op `pc` defines last: it may share its SSE register
        // with an operand that ends at `pc` (`plan_regions`).
        for first in [true, false] {
            for s in &self.regions[ri].slots {
                if s.start <= pc && pc <= s.end && (s.start != pc || s.carried) == first {
                    a.movsd_x_mem(s.xmm, disp(s.reg));
                }
            }
        }
    }

    /// `gpr = bits of register r`.
    fn load_gpr(&self, a: &mut X64Assembler, reg: Option<usize>, gpr: u8, r: u16) {
        match self.xmm_of(reg, r) {
            Some(x) => a.movq_gpr_x(gpr, x),
            None => a.mov_gpr_mem(gpr, disp(r)),
        }
    }

    /// `register r = bits in gpr`.
    fn store_gpr(&self, a: &mut X64Assembler, reg: Option<usize>, gpr: u8, r: u16) {
        match self.xmm_of(reg, r) {
            Some(x) => a.movq_x_gpr(x, gpr),
            None => a.mov_mem_gpr(disp(r), gpr),
        }
    }

    /// `xmm0 = register r`. (A register-file slot moves through `rax`, see
    /// [`xmm_from_slot`](Self::xmm_from_slot).)
    fn load_xmm0(&self, a: &mut X64Assembler, reg: Option<usize>, r: u16) {
        match self.xmm_of(reg, r) {
            Some(x) => a.movapd_xx(0, x),
            None => self.xmm_from_reg(a, 0, r),
        }
    }

    /// The SSE register holding register `r` (promoted), or `scratch` loaded
    /// with it (through `rax`).
    fn xmm_src(&self, a: &mut X64Assembler, reg: Option<usize>, r: u16, scratch: u8) -> u8 {
        match self.xmm_of(reg, r) {
            Some(x) => x,
            None => {
                self.xmm_from_reg(a, scratch, r);
                scratch
            }
        }
    }

    /// `xmm x = register r` (not promoted) for the op being emitted: the
    /// constant the `LoadConst` just before wrote, straight from the code's
    /// constant words (no dependency on that store), else the slot through
    /// `rax`.
    fn xmm_from_reg(&self, a: &mut X64Assembler, x: u8, r: u16) {
        match self.const_num_bits_at(self.cur_pc, r) {
            Some(k) => a.sse_rip_const(0xf2, 0x10, x, k), // movsd x, [rip + k]
            None => Self::xmm_from_slot(a, x, r, RAX),
        }
    }

    /// `register r = xmm0` (a register-file slot through `rax`).
    fn store_xmm0(&self, a: &mut X64Assembler, reg: Option<usize>, r: u16) {
        match self.xmm_of(reg, r) {
            Some(x) => a.movapd_xx(x, 0),
            None => {
                a.movq_gpr_x(RAX, 0);
                a.mov_mem_gpr(disp(r), RAX);
            }
        }
    }

    /// `xmm x = register-file slot r`, loaded through general-purpose
    /// register `via`. Almost everything else reads and writes the register
    /// file with general-purpose loads and stores (moves, calls, property
    /// reads and writes, type tests), and a value an SSE load takes from
    /// such a store, or a general-purpose load from an SSE store, is
    /// forwarded across domains: measured on this tier's targets, ~8-9
    /// cycles, against ~0 for a general-purpose store and load of the same
    /// slot (memory renaming) plus ~4 for each `movq`. Between two SSE ops
    /// both ways cost the same, so a value goes through a general-purpose
    /// register on its way in and out of every numeric op here.
    fn xmm_from_slot(a: &mut X64Assembler, x: u8, r: u16, via: u8) {
        a.mov_gpr_mem(via, disp(r));
        a.movq_x_gpr(x, via);
    }

    /// `register-file slot r = xmm x`, through general-purpose register
    /// `via` (see [`xmm_from_slot`](Self::xmm_from_slot)).
    fn slot_from_xmm(a: &mut X64Assembler, r: u16, x: u8, via: u8) {
        a.movq_gpr_x(via, x);
        a.mov_mem_gpr(disp(r), via);
    }

    /// `register dst = register src`.
    fn copy_reg(&self, a: &mut X64Assembler, reg: Option<usize>, dst: u16, src: u16) {
        if dst == src {
            return;
        }
        match (self.xmm_of(reg, src), self.xmm_of(reg, dst)) {
            (Some(xs), Some(xd)) => a.movapd_xx(xd, xs),
            (Some(xs), None) => Self::slot_from_xmm(a, dst, xs, RAX),
            (None, Some(xd)) => Self::xmm_from_slot(a, xd, src, RAX),
            (None, None) => {
                a.load_rax(disp(src));
                a.store_rax(disp(dst));
            }
        }
    }

    /// Jumps to `stub` unless registers `x` and `y` (those not proven) are
    /// Numbers. A promoted one is tested by `ucomisd` alone: only a
    /// NaN-patterned value (a NaN, or any non-Number) takes the exact test,
    /// out of line ([`StubKind::NanCheck`]). Clobbers `rcx`/`r11`.
    fn guard_numbers(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
        reg: Option<usize>,
        x: u16,
        y: u16,
        stub: Label,
    ) {
        let mut mask = false;
        for (i, r) in [x, y].into_iter().enumerate() {
            if self.ty(pc, r) == T_NUM || (i == 1 && y == x) {
                continue;
            }
            match self.xmm_of(reg, r) {
                Some(xr) if self.imode.is_none() => {
                    let check = a.new_label();
                    let back = a.new_label();
                    a.sse_rr(0x66, 0x2e, xr, xr); // ucomisd xr, xr
                    a.jcc(CC_P, check);
                    a.bind(back);
                    self.stub(check, back, reg, StubKind::NanCheck { x: xr, slow: stub });
                }
                _ => {
                    if !mask {
                        a.movabs_r11(QNAN as i64);
                        mask = true;
                    }
                    self.load_gpr(a, reg, RCX, r);
                    a.and_rcx_r11();
                    a.cmp_rcx_r11();
                    a.jcc(CC_E, stub);
                }
            }
        }
    }

    /// Jumps to `stub` unless register `r` is a Number. Clobbers `rcx`/`r11`.
    fn num_guard(&self, a: &mut X64Assembler, reg: Option<usize>, r: u16, stub: Label) {
        self.load_gpr(a, reg, RCX, r);
        a.movabs_r11(QNAN as i64);
        a.and_rcx_r11();
        a.cmp_rcx_r11();
        a.jcc(CC_E, stub);
    }

    /// Canonicalizes a NaN in `xmm0` (out of line).
    fn canon_xmm0(&mut self, a: &mut X64Assembler, reg: Option<usize>) {
        let stub = a.new_label();
        let resume = a.new_label();
        a.sse_rr(0x66, 0x2e, 0, 0); // ucomisd xmm0, xmm0
        a.jcc(CC_P, stub);
        a.bind(resume);
        self.stub(stub, resume, reg, StubKind::CanonNan);
    }

    /// `gpr = ToInt32(register r)` (in the low 32 bits) for a Number `r`, or a
    /// jump to `stub` for NaN / ±∞ / |x| ≥ 2^63 (the helper's case). Clobbers
    /// `r11` and `xmm1`.
    fn to_int32(&self, a: &mut X64Assembler, reg: Option<usize>, gpr: u8, r: u16, stub: Label) {
        // (Through `gpr` itself: the other operand's may be live in `rax`.)
        let x = match self.xmm_of(reg, r) {
            Some(x) => x,
            None => {
                Self::xmm_from_slot(a, 1, r, gpr);
                1
            }
        };
        a.cvttsd2si_gpr_x(gpr, x);
        if int_const_enabled() {
            a.cmp_gpr_const(gpr, INDEFINITE);
        } else {
            a.movabs_r11(INDEFINITE as i64);
            a.cmp_gpr_r11(gpr);
        }
        a.jcc(CC_E, stub);
    }

    /// `dst = x <sse op> y` over two Numbers (`opc`: `0x58` add, `0x5c` sub,
    /// `0x59` mul, `0x5e` div), guarded unless proven.
    #[allow(clippy::too_many_arguments)]
    fn float_bin(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
        reg: Option<usize>,
        opc: u8,
        dst: u16,
        x: u16,
        y: u16,
        slow: impl FnOnce(&Self) -> StubKind,
    ) {
        let resume = a.new_label();
        if let Some(ri) = reg.filter(|_| self.imode.is_none()) {
            for &(at, r, xmm) in &self.regions[ri].defer.saves {
                if at == pc {
                    a.movsd_mem_x(disp(r), xmm);
                }
            }
        }
        // A constant operand only this op reads: its memory operand
        // (`const_float_folded`), as the second one.
        let kfold = if reg.is_some() {
            self.const_float_folded(pc, dst, x, y, opc == 0x58 || opc == 0x59)
        } else {
            None
        };
        let (x, y) = match kfold {
            Some((_, true)) => (y, x),
            _ => (x, y),
        };
        let guarded = self.ty(pc, x) != T_NUM || self.ty(pc, y) != T_NUM;
        let stub = a.new_label();
        // An operand not proven a Number is checked *after* the arithmetic,
        // through the result: a NaN-boxed value (anything but a Number) is
        // a NaN to the hardware, so the result of any operation on it is a
        // NaN, and only then (out of line, `StubKind::DeferNan`) are the
        // operands looked at — one that is not a Number takes the slow
        // path, which runs the op from scratch (the operands are intact:
        // the result is computed where no operand lives); else the NaN is a
        // Number's, the canonical one.
        let defer = guarded && self.imode.is_none();
        // A check merged into a later one ([`DeferPlan`]): none here.
        let dk = if defer { self.defer_kind(pc) } else { 0 };
        let cover = dk == DEFER_COVER;
        if guarded && !defer {
            self.guard_numbers(a, pc, reg, x, y, stub);
        }
        let unproven = |s: &Self, r: u16| (s.ty(pc, r) != T_NUM).then_some(r);
        let (ux, uy) = (unproven(self, x), unproven(self, y).filter(|&r| r != x));
        match self.xmm_of(reg, dst) {
            Some(xd) if defer => {
                let (xx, xy) = (self.xmm_of(reg, x), self.xmm_of(reg, y));
                // Computed in its own register. When that holds a value a
                // slow path still needs (an operand's, or the register's
                // own before this op), the value is first saved in `xmm0`,
                // which the check's stub puts back (the result is then a
                // NaN anyway); a non-commuting op into its second operand's
                // register goes through `xmm0` instead.
                let fresh = reg.is_some_and(|ri| {
                    self.regions[ri]
                        .slots
                        .iter()
                        .any(|s| s.reg == dst && s.start == pc && !s.carried && s.xmm == xd)
                }) && xx != Some(xd)
                    && xy != Some(xd);
                let commutes = opc == 0x58 || opc == 0x59;
                let shared_y = xy == Some(xd) && xx != Some(xd);
                let st = if shared_y && !commutes { 0 } else { xd };
                let restore = !fresh && st == xd && dk != DEFER_SKIP;
                if restore {
                    a.movapd_xx(0, xd);
                }
                if shared_y && commutes {
                    let xs = self.xmm_src(a, reg, x, 1);
                    a.sse_rr(0xf2, opc, xd, xs);
                } else {
                    match xx {
                        Some(s) if s == st => {}
                        Some(s) => a.movapd_xx(st, s),
                        None => Self::xmm_from_slot(a, st, x, RAX),
                    }
                    let ys = self.xmm_src(a, reg, y, 1);
                    a.sse_rr(0xf2, opc, st, ys);
                }
                if dk != DEFER_SKIP {
                    let check = a.new_label();
                    let back = a.new_label();
                    a.sse_rr(0x66, 0x2e, st, st); // ucomisd st, st
                    a.jcc(CC_P, check);
                    a.bind(back);
                    self.stub(
                        check,
                        back,
                        reg,
                        StubKind::DeferNan {
                            x: st,
                            regs: [ux, uy],
                            slow: stub,
                            restore,
                            cover,
                        },
                    );
                }
                if st != xd {
                    a.movapd_xx(xd, st);
                }
            }
            // A promoted result in a region: computed in its own register
            // (`x` copied in first, or `y` when `+` / `*` can commute). (In
            // an integer version too: its operands were checked first, and
            // its slots are never handed on, so no other value lives in
            // the result's register.)
            Some(xd) if self.imode.is_none() || int_inplace_float() => {
                let (xx, xy) = (self.xmm_of(reg, x), self.xmm_of(reg, y));
                if let Some((k, _)) = kfold {
                    // (The constant's SSE register, never loaded, may be
                    // the result's: `x` is copied in first all the same.)
                    match xx {
                        Some(s) if s == xd => {}
                        Some(s) => a.movapd_xx(xd, s),
                        None => Self::xmm_from_slot(a, xd, x, RAX),
                    }
                    a.sse_rip_const(0xf2, opc, xd, k);
                } else if xy == Some(xd) && xx != Some(xd) {
                    if opc == 0x58 || opc == 0x59 {
                        let xs = self.xmm_src(a, reg, x, 1);
                        a.sse_rr(0xf2, opc, xd, xs);
                    } else {
                        self.load_xmm0(a, reg, x);
                        a.sse_rr(0xf2, opc, 0, xd);
                        a.movapd_xx(xd, 0);
                    }
                } else {
                    match xx {
                        Some(s) if s == xd => {}
                        Some(s) => a.movapd_xx(xd, s),
                        None => Self::xmm_from_slot(a, xd, x, RAX),
                    }
                    match (xy, self.const_num_bits_at(pc, y)) {
                        // `x <op> k`: the constant as the memory operand.
                        (None, Some(k)) if y != x => a.sse_rip_const(0xf2, opc, xd, k),
                        _ => {
                            let ys = self.xmm_src(a, reg, y, 1);
                            a.sse_rr(0xf2, opc, xd, ys);
                        }
                    }
                }
                // (A NaN of Numbers is the canonical NaN.)
            }
            _ => {
                self.load_xmm0(a, reg, x);
                match (self.xmm_of(reg, y), self.const_num_bits_at(pc, y)) {
                    _ if kfold.is_some() => {
                        a.sse_rip_const(0xf2, opc, 0, kfold.map_or(0, |f| f.0));
                    }
                    // `x <op> k`: the constant as the memory operand.
                    (None, Some(k)) if y != x => a.sse_rip_const(0xf2, opc, 0, k),
                    _ => {
                        let xy = self.xmm_src(a, reg, y, 1);
                        a.sse_rr(0xf2, opc, 0, xy);
                    }
                }
                if dk == DEFER_SKIP {
                    // (Checked later, [`DeferPlan`].)
                } else if defer {
                    let check = a.new_label();
                    let back = a.new_label();
                    a.sse_rr(0x66, 0x2e, 0, 0); // ucomisd xmm0, xmm0
                    a.jcc(CC_P, check);
                    a.bind(back);
                    self.stub(
                        check,
                        back,
                        reg,
                        StubKind::DeferNan {
                            x: 0,
                            regs: [ux, uy],
                            slow: stub,
                            restore: false,
                            cover,
                        },
                    );
                }
                // (A NaN of Numbers is the canonical NaN.)
                self.store_xmm0(a, reg, dst);
            }
        }
        a.bind(resume);
        if guarded && dk != DEFER_SKIP {
            let k = slow(self);
            self.stub(stub, resume, reg, k);
        }
    }

    /// The integer constant register `r` surely holds on entry to op `pc`: the
    /// `LoadConst` just before writes it, and nothing else reaches `pc`.
    fn const_int_at(&self, pc: usize, r: u16) -> Option<i64> {
        if pc == 0 || self.is_target.get(pc).copied().unwrap_or(true) {
            return None;
        }
        let Some(Op::LoadConst { dst, value }) = self.bc(pc - 1) else {
            return None;
        };
        let v = value.as_number().filter(|_| *dst == r)?;
        // (`-0.0` is not an integer constant here: `x % -0` is NaN.)
        (v == v.trunc() && v.abs() < 9.0e15 && !(v == 0.0 && v.is_sign_negative()))
            .then_some(v as i64)
    }

    /// The bits of the Number other than NaN that register `r` surely holds
    /// on entry to op `pc` (as [`const_int_at`](Self::const_int_at)).
    fn const_num_bits_at(&self, pc: usize, r: u16) -> Option<u64> {
        if pc == 0 || self.is_target.get(pc).copied().unwrap_or(true) {
            return None;
        }
        let Some(Op::LoadConst { dst, value }) = self.bc(pc - 1) else {
            return None;
        };
        let v = value.as_number().filter(|v| *dst == r && !v.is_nan())?;
        Some(v.to_bits())
    }

    /// For the region arithmetic op `pc` (`float_bin`'s, over two operands
    /// proven Numbers, so with no slow path): whether its operand is the
    /// constant the `LoadConst` right before it loads (no branch landing
    /// between, the constant's register named by those two ops alone, not
    /// an int register), which it then takes as its memory operand while
    /// the `LoadConst` emits nothing. Its bits, and whether it is the first
    /// operand (of a commuting op). Nothing leaves between the two ops: the
    /// op has no slow path, and no merged-check stretch starts at it or
    /// spans it, so no leave stores the register's (never loaded) SSE
    /// register, nor resumes where the register is read.
    /// How many ops name register `r`, for a test at op `pc` of whether ops
    /// next to `pc` alone name it: in `pc`'s region only when no value of
    /// `r` flows into or out of it ([`region_mentions`]), else in the body.
    pub(super) fn mentions_at(&self, r: u16, pc: usize) -> u32 {
        let g = self.mentions.get(r as usize).copied().unwrap_or(u32::MAX);
        match self.region_at(pc).and_then(|ri| self.rmentions.get(ri)) {
            Some(m) => match m.get(r as usize) {
                Some(&c) if c != u32::MAX => c,
                _ => g,
            },
            None => g,
        }
    }

    /// (`dst = p <op> q`, `commutes` for `+` and `*`.)
    fn const_float_folded(
        &self,
        pc: usize,
        dst: u16,
        p: u16,
        q: u16,
        commutes: bool,
    ) -> Option<(u64, bool)> {
        if !const_mem_enabled() || pc == 0 {
            return None;
        }
        let ri = self.region_at(pc)?;
        let Some(&Op::LoadConst { dst: r, .. }) = self.bc(pc - 1) else {
            return None;
        };
        let k = self.const_num_bits_at(pc, r)?;
        let first = if q == r && p != r {
            false
        } else if commutes && p == r && q != r {
            true
        } else {
            return None;
        };
        let other = if first { q } else { p };
        let d = &self.regions[ri].defer;
        let ok = self.region_at(pc - 1) == Some(ri)
            && self.mentions_at(r, pc) == 2
            && dst != r
            && !self.is_int(r)
            && !self.is_int(dst)
            && !self.is_int(other)
            && self.ty(pc, other) == T_NUM
            && self.ty(pc, r) == T_NUM
            && self.defer_kind(pc) == 0
            && !d
                .spans
                .iter()
                .any(|&(f, l, s)| (f <= pc && pc <= l) || s == pc || s == pc - 1);
        ok.then_some((k, first))
    }

    /// The bits of an immediate constant (`undefined`, `null`, a boolean)
    /// when the op just before `pc` (not a jump target) loads it into `r`:
    /// a value strictly equal to nothing but the same word.
    /// Whether the `LoadConst` of `r` at `pc` feeds only the `===` at
    /// `pc + 1`, which compares its other operand against the constant's
    /// bits ([`const_num_bits_at`](Self::const_num_bits_at),
    /// [`const_imm_bits_at`](Self::const_imm_bits_at)) and reads no
    /// register for it: `r` is named by those two ops alone, so the load
    /// is dead. (Not where either operand is an int register of an
    /// integer version: its emitter compares those itself.)
    fn const_only_bits(&self, pc: usize, r: u16) -> bool {
        let Some(&Op::StrictEq { a: x, b: y, .. }) = self.bc(pc + 1) else {
            return false;
        };
        let other = if y == r && x != r {
            x
        } else if x == r && y != r {
            y
        } else {
            return false;
        };
        let konst = self
            .const_num_bits_at(pc + 1, r)
            .or_else(|| self.const_imm_bits_at(pc + 1, r))
            .is_some();
        konst
            && self.mentions_at(r, pc) == 2
            && self.region_at(pc).is_some()
            && self.region_at(pc) == self.region_at(pc + 1)
            && !self.is_int(r)
            && !self.is_int(other)
    }

    /// For the `LoadConst` of `t` at `pc` followed by `Move { dst, src: t }`
    /// (no branch entering the move, `t` named by these two ops alone, one
    /// region, neither an int register of an integer version): `dst`, which
    /// the constant goes straight into.
    fn const_moved(&self, pc: usize) -> Option<u16> {
        let (Some(&Op::LoadConst { dst: t, .. }), Some(&Op::Move { dst, src })) =
            (self.bc(pc), self.bc(pc + 1))
        else {
            return None;
        };
        let ok = src == t
            && dst != t
            && self.mentions_at(t, pc) == 2
            && !self.is_target.get(pc + 1).copied().unwrap_or(true)
            && self.region_at(pc).is_some()
            && self.region_at(pc) == self.region_at(pc + 1)
            && !self.is_int(t)
            && !self.is_int(dst);
        ok.then_some(dst)
    }

    /// Whether register `r` holds, on entry to op `pc`, the immediate (no
    /// Number, no heap value: `undefined`, `null`, a boolean, ...) the
    /// `LoadConst` right before set (`pc` no branch target).
    pub(super) fn imm_const_at(&self, pc: usize, r: u16) -> bool {
        self.const_imm_bits_at(pc, r).is_some()
    }

    fn const_imm_bits_at(&self, pc: usize, r: u16) -> Option<u64> {
        if pc == 0 || self.is_target.get(pc).copied().unwrap_or(true) {
            return None;
        }
        let Some(Op::LoadConst { dst, value }) = self.bc(pc - 1) else {
            return None;
        };
        // (`===` compares any word that is neither a Number nor a handle
        // by its encoding: `NanBox::strict_equals`.)
        (*dst == r && !value.is_number() && !value.is_handle()).then(|| value.to_bits())
    }

    /// `dst = x % y`: inline when both are integral Numbers that convert
    /// exactly to i64, with `y` neither `0` nor `-1` (no `idiv` overflow): the
    /// integer remainder is then fmod's exact result (the sign of a zero
    /// result follows `x`, `-0` included); else the helper (`fmod`).
    ///
    /// The exactness test also rejects any operand that is not a Number:
    /// every other `NanBox` reads as a NaN `f64`, whose round trip through
    /// an integer compares unordered. A divisor the `LoadConst` just before
    /// sets (`const_int_at`) is compiled in.
    #[allow(clippy::too_many_arguments)]
    fn int_mod(
        &mut self,
        a: &mut X64Assembler,
        pc: usize,
        reg: Option<usize>,
        dst: u16,
        x: u16,
        y: u16,
        slow: impl FnOnce(&Self) -> StubKind,
    ) {
        let resume = a.new_label();
        let stub = a.new_label();
        let k = self.const_int_at(pc, y).filter(|&k| k != 0 && k != -1);
        // A compiled-in divisor `|k| >= 2` that fits an `imm32` takes no
        // `idiv` (whose ~12-cycle latency is most of the op's): a power of
        // two by a mask, any other by a multiply with its reciprocal
        // (`signed_magic`). (The remainder's sign follows the dividend's, so
        // `x % k == x % |k|`.)
        let by = k
            .map(i64::unsigned_abs)
            .filter(|&d| (2..=1 << 31).contains(&d));
        match k {
            // rcx = the divisor, compiled in.
            Some(k) if by.is_none() => a.g_movabs(RCX, k as u64),
            Some(_) => {}
            None => {
                // rcx = int(y), exact (an out-of-range y converts to
                // i64::MIN, which only -2^63 itself converts back to), neither
                // 0 nor -1.
                let xy = self.xmm_src(a, reg, y, 1);
                a.cvttsd2si_gpr_x(RCX, xy);
                a.raw(&[0x48, 0x85, 0xc9]); // test rcx, rcx
                a.jcc(CC_E, stub);
                a.raw(&[0x48, 0x83, 0xf9, 0xff]); // cmp rcx, -1
                a.jcc(CC_E, stub);
                a.cvtsi2sd_x_gpr(0, RCX);
                a.sse_rr(0x66, 0x2e, 0, xy); // ucomisd xmm0, y
                a.jcc(CC_NE, stub);
                a.jcc(CC_P, stub);
            }
        }
        // rax = int(x), exact.
        let xx = self.xmm_src(a, reg, x, 1);
        a.cvttsd2si_gpr_x(RAX, xx);
        a.cvtsi2sd_x_gpr(0, RAX);
        a.sse_rr(0x66, 0x2e, 0, xx); // ucomisd xmm0, x
        a.jcc(CC_NE, stub);
        a.jcc(CC_P, stub);
        // rdx = the truncated remainder of rax.
        match by {
            Some(d) if d.is_power_of_two() => {
                // r = n - ((n + (n < 0 ? d - 1 : 0)) & -d)
                let m = d.trailing_zeros() as u8;
                a.raw(&[0x48, 0x89, 0xc2]); // mov rdx, rax
                a.raw(&[0x48, 0xc1, 0xfa, 63]); // sar rdx, 63
                a.raw(&[0x48, 0xc1, 0xea, 64 - m]); // shr rdx, 64 - m
                a.raw(&[0x48, 0x01, 0xc2]); // add rdx, rax
                a.raw(&[0x48, 0x81, 0xe2]); // and rdx, imm32 (-d)
                a.raw(&(d.wrapping_neg() as u32).to_le_bytes());
                a.raw(&[0x48, 0x29, 0xd0]); // sub rax, rdx
                a.raw(&[0x48, 0x89, 0xc2]); // mov rdx, rax
            }
            Some(d) => {
                // q = trunc(n / d) by the reciprocal; r = n - q * d.
                let (magic, shift) = signed_magic(d);
                a.raw(&[0x49, 0x89, 0xc3]); // mov r11, rax (n)
                a.g_movabs(RCX, magic);
                a.raw(&[0x48, 0xf7, 0xe9]); // imul rcx: rdx = hi(n * M)
                if (magic as i64) < 0 {
                    a.raw(&[0x4c, 0x01, 0xda]); // add rdx, r11
                }
                if shift > 0 {
                    a.raw(&[0x48, 0xc1, 0xfa, shift]); // sar rdx, shift
                }
                a.raw(&[0x4c, 0x89, 0xd8]); // mov rax, r11
                a.raw(&[0x48, 0xc1, 0xe8, 63]); // shr rax, 63
                a.raw(&[0x48, 0x01, 0xc2]); // add rdx, rax (round toward 0)
                a.raw(&[0x48, 0x69, 0xd2]); // imul rdx, rdx, imm32 (d)
                a.raw(&(d as u32).to_le_bytes());
                a.raw(&[0x49, 0x29, 0xd3]); // sub r11, rdx
                a.raw(&[0x4c, 0x89, 0xda]); // mov rdx, r11
            }
            None => {
                // `y` is not -1, so the 64-bit `idiv` cannot overflow.
                a.cqo();
                a.idiv_rcx();
            }
        }
        // The result has the dividend's sign: a nonzero remainder has it
        // already, a zero one takes x's raw sign bit (`-0` included). So
        // the remainder's double with x's sign bit or'ed in, branch-free.
        a.cvtsi2sd_x_gpr(0, RDX);
        if xx != 1 {
            a.movapd_xx(1, xx);
        }
        a.raw(&[0x66, 0x0f, 0x73, 0xd1, 63]); // psrlq xmm1, 63
        a.raw(&[0x66, 0x0f, 0x73, 0xf1, 63]); // psllq xmm1, 63
        a.sse_rr(0x66, 0x56, 0, 1); // orpd xmm0, xmm1
        self.store_xmm0(a, reg, dst);
        a.bind(resume);
        let k = slow(self);
        self.stub(stub, resume, reg, k);
    }

    /// `dst = x <bitwise op> y` (`&`, `|`, `^`, `<<`, `>>`, `>>>`).
    #[allow(clippy::too_many_arguments)]
    fn bitwise(
        &mut self,
        a: &mut X64Assembler,
        (labels, ops): (&[Label], &[GenericOp]),
        pc: usize,
        reg: Option<usize>,
        vop: u8,
        dst: u16,
        x: u16,
        y: u16,
        slow: StubKind,
    ) {
        use crate::nbvm::{VB_BIT_AND, VB_BIT_OR, VB_BIT_XOR, VB_SHL, VB_SHR, VB_USHR};
        let resume = a.new_label();
        let stub = a.new_label();
        // (No type test: anything but a Number reads as a NaN, whose
        // truncation is the "indefinite" integer `to_int32` sends to `stub`.)
        // A constant operand (`x | 0`, `h & 0xff`, `n >> 3`) is its
        // `ToInt32`, compiled in.
        let k32 = |r: u16| {
            let v = f64::from_bits(self.const_num_bits_at(pc, r)?);
            (v.abs() < 9.0e18).then_some(v as i64 as i32)
        };
        match k32(x) {
            Some(k) if x != y => {
                a.raw(&[0xb8]); // mov eax, imm32
                a.raw(&k.to_le_bytes());
            }
            _ => self.to_int32(a, reg, RAX, x, stub),
        }
        match k32(y) {
            Some(k) if x != y => {
                a.raw(&[0xb9]); // mov ecx, imm32
                a.raw(&k.to_le_bytes());
            }
            _ => self.to_int32(a, reg, RCX, y, stub),
        }
        match vop {
            VB_BIT_AND => a.raw(&[0x21, 0xc8]), // and eax, ecx
            VB_BIT_OR => a.raw(&[0x09, 0xc8]),  // or eax, ecx
            VB_BIT_XOR => a.raw(&[0x31, 0xc8]), // xor eax, ecx
            VB_SHL => a.raw(&[0xd3, 0xe0]),     // shl eax, cl
            VB_SHR => a.raw(&[0xd3, 0xf8]),     // sar eax, cl
            VB_USHR => a.raw(&[0xd3, 0xe8]),    // shr eax, cl
            _ => {}
        }
        // `if (x & m)`, the result read by nothing but the test: the test
        // of the integer itself (an integer is falsy exactly when zero:
        // never NaN), the Number never made. The slow path stores the
        // result and runs the test, compiled as ever.
        if bit_test_enabled()
            && let Some(f) = self.fused_branch(pc, ops, dst)
            && let (Some(&past), Some(&test)) = (labels.get(f.past(pc)), labels.get(pc + 1))
        {
            a.raw(&[0x85, 0xc0]); // test eax, eax
            self.jcc_to(a, labels, reg, CC_E, f.target);
            a.jmp(past);
            self.stub(stub, test, reg, slow);
            return;
        }
        if vop == VB_USHR {
            a.raw(&[0x89, 0xc0]); // mov eax, eax (zero-extend: a uint32)
        } else {
            a.to_int32_rax(); // movsxd rax, eax
        }
        // An integer result is never NaN or -0.
        a.cvtsi2sd_x_gpr(0, RAX);
        self.store_xmm0(a, reg, dst);
        a.bind(resume);
        self.stub(stub, resume, reg, slow);
    }

    /// A comparison: `<`/`>`/`<=`/`>=` (`Rel`) or (loose/strict, same on two
    /// Numbers) equality (`Eq(negated)`), materialized as a boolean and/or fused
    /// into the test after it (`fused`, see [`Fused`]).
    #[allow(clippy::too_many_arguments)]
    fn compare(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        pc: usize,
        reg: Option<usize>,
        kind: CmpKind,
        dst: u16,
        x: u16,
        y: u16,
        slow: StubKind,
        fused: Option<Fused>,
    ) -> Option<()> {
        let stub = a.new_label();
        let bits = matches!(kind, CmpKind::Bits(..) | CmpKind::Same(..));
        let guarded = !bits && (self.ty(pc, x) != T_NUM || self.ty(pc, y) != T_NUM);
        // An operand not proven a Number is told apart by the compare
        // itself: anything but a Number reads as a NaN, so `ucomisd` comes
        // out unordered, and only then does the slow path run (which also
        // takes a Number's NaN, the rare case: its result is the same).
        let defer = guarded && self.imode.is_none();
        if guarded && !defer {
            self.guard_numbers(a, pc, reg, x, y, stub);
        }
        // `ucomisd p, q` then `a`/`ae` = p > q / p >= q (false when unordered).
        let (p, q, cc) = match kind {
            CmpKind::Rel(0) => (y, x, CC_A),
            CmpKind::Rel(1) => (x, y, CC_A),
            CmpKind::Rel(2) => (y, x, CC_AE),
            CmpKind::Rel(_) => (x, y, CC_AE),
            CmpKind::Eq(_) | CmpKind::Bits(..) | CmpKind::Same(..) => (x, y, CC_E),
        };
        if let CmpKind::Same(v, w) = kind {
            // ZF = the words are equal.
            self.load_gpr(a, reg, RAX, v);
            self.load_gpr(a, reg, RCX, w);
            a.raw(&[0x48, 0x39, 0xc8]); // cmp rax, rcx
        } else if let CmpKind::Bits(v, k) = kind {
            // ZF = the register's bits are k's (either zero, for a zero k).
            self.load_gpr(a, reg, RAX, v);
            if k << 1 == 0 {
                a.raw(&[0x48, 0x01, 0xc0]); // add rax, rax (the sign bit out)
            } else {
                a.movabs_r11(k as i64);
                a.cmp_rax_r11();
            }
        } else {
            let xp = self.xmm_src(a, reg, p, 0);
            let xq = self.xmm_src(a, reg, q, 1);
            a.sse_rr(0x66, 0x2e, xp, xq); // ucomisd p, q
        }
        if defer {
            a.jcc(CC_P, stub); // (leaves the flags for the branch below)
        }
        let store = fused.is_none_or(|f| f.store);
        if store {
            // rax = the 0/1 result (ordered equality needs ZF && !PF).
            match kind {
                CmpKind::Bits(..) | CmpKind::Same(..) => {
                    a.setcc_al(CC_E);
                    a.raw(&[0x0f, 0xb6, 0xc0]); // movzx eax, al
                }
                CmpKind::Eq(neg) => {
                    a.setcc_al(CC_E);
                    a.raw(&[0x0f, 0x9b, 0xc1]); // setnp cl
                    a.raw(&[0x20, 0xc8]); // and al, cl
                    a.raw(&[0x0f, 0xb6, 0xc0]); // movzx eax, al
                    if neg {
                        a.xor_rax_imm(1);
                    }
                }
                CmpKind::Rel(_) => {
                    a.setcc_al(cc);
                    a.raw(&[0x0f, 0xb6, 0xc0]); // movzx eax, al
                }
            }
            a.raw(&[0x48, 0x89, 0xc2]); // mov rdx, rax (the 0/1, for the branch)
            a.movabs_r11(self.tag_false as i64);
            a.raw(&[0x4c, 0x01, 0xd8]); // add rax, r11
            self.store_gpr(a, reg, RAX, dst);
        }
        match fused {
            None => {
                let resume = a.new_label();
                a.bind(resume);
                if guarded {
                    self.stub(stub, resume, reg, slow);
                }
            }
            Some(f) => {
                // The test branches to `f.target` when the result is false
                // (or, through a `Not`, true); else on past it.
                let target = f.target;
                let past = *labels.get(f.past(pc))?;
                if store {
                    a.raw(&[0x48, 0x85, 0xd2]); // test rdx, rdx
                    self.jcc_to(a, labels, reg, if f.neg { CC_NE } else { CC_E }, target);
                } else {
                    self.cmp_branch(a, labels, reg, kind, cc, f.neg, target);
                }
                // (A `Not` fused in is reachable from here only.)
                let jif_reachable = !f.neg && self.is_target.get(pc + 1).copied().unwrap_or(true);
                if jif_reachable {
                    a.jmp(past);
                }
                if guarded {
                    // The slow path materializes the boolean, then branches on
                    // it: through the `JumpIfFalse` emitted normally at pc + 1
                    // when that op is reachable otherwise, else by itself.
                    self.stub(stub, *labels.get(pc + 1)?, reg, slow);
                    let ibranch = (!jif_reachable && self.imode.is_some())
                        .then(|| (past, self.in_region_target(labels, reg, target)));
                    if !jif_reachable && let Some(st) = self.stubs.last_mut() {
                        st.branch = Some((dst, target, f.neg));
                        st.ibranch = ibranch;
                        st.nostore = !store;
                    }
                }
                if !jif_reachable {
                    // Nothing else reaches the test (nor the `Not`): the fast
                    // path falls straight through past it.
                    self.skip_fused(pc, f);
                }
            }
        }
        Some(())
    }

    /// For `x == y` at `pc` where one side is the constant `null` or
    /// `undefined` (the `LoadConst` right before), the other one.
    fn nullish_operand(&self, pc: usize, x: u16, y: u16) -> Option<u16> {
        let nullish = |r: u16| {
            self.const_imm_bits_at(pc, r).is_some_and(|b| {
                b == NanBox::null().to_bits() || b == NanBox::undefined().to_bits()
            })
        };
        if x == y {
            None
        } else if nullish(y) {
            Some(x)
        } else if nullish(x) {
            Some(y)
        } else {
            None
        }
    }

    /// `v == null` (`neg`: `!=`; `undefined` alike): true exactly for
    /// `undefined`, `null` and an `[[IsHTMLDDA]]` object (IsLooselyEqual
    /// takes no other value to either, and runs no code for them). Decided
    /// inline for those two words, any value that is no heap handle, and a
    /// function, array or shaped ordinary object without the brand; any
    /// other heap value (a String, a branded object, …) is the slow op's.
    /// Materialized as a boolean, or (`fused`, never stored) branching
    /// for the test after it.
    #[allow(clippy::too_many_arguments)]
    fn nullish(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        pc: usize,
        reg: Option<usize>,
        v: u16,
        neg: bool,
        dst: u16,
        slow: StubKind,
        fused: Option<Fused>,
    ) -> Option<()> {
        let stub = a.new_label();
        let (yes, no) = (a.new_label(), a.new_label());
        self.load_gpr(a, reg, RAX, v);
        a.movabs_r11(NanBox::undefined().to_bits() as i64);
        a.cmp_rax_r11();
        a.jcc(CC_E, yes);
        a.movabs_r11(NanBox::null().to_bits() as i64);
        a.cmp_rax_r11();
        a.jcc(CC_E, yes);
        a.p_cmp_handle_floor(RAX);
        a.jcc(CC_B, no);
        a.p_not_dda_handle(self.env.realm, no, stub);
        // `yes`: `v` is nullish; the result is `!neg`.
        match fused {
            Some(f) => {
                // The test branches to `f.target` when the result is false
                // (through a `Not`: true).
                let past = *labels.get(f.past(pc))?;
                let (to_target, to_past) = if neg != f.neg { (yes, no) } else { (no, yes) };
                a.bind(to_target);
                self.jump(a, labels, reg, f.target);
                a.bind(to_past);
                a.jmp(past);
                self.stub(stub, past, reg, slow);
                if let Some(st) = self.stubs.last_mut() {
                    st.branch = Some((dst, f.target, f.neg));
                }
                self.skip_fused(pc, f);
            }
            None => {
                let done = a.new_label();
                a.bind(yes);
                a.movabs_rax(NanBox::boolean(!neg).to_bits() as i64);
                a.jmp(done);
                a.bind(no);
                a.movabs_rax(NanBox::boolean(neg).to_bits() as i64);
                a.bind(done);
                self.store_gpr(a, reg, RAX, dst);
                let resume = a.new_label();
                a.bind(resume);
                self.stub(stub, resume, reg, slow);
            }
        }
        Some(())
    }

    /// The branch of a fused comparison whose boolean is not materialized,
    /// on the flags its compare left: to `target` when the result is false,
    /// or true when `when_true` (a `Not` fused in).
    #[allow(clippy::too_many_arguments)]
    fn cmp_branch(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        reg: Option<usize>,
        kind: CmpKind,
        cc: u8,
        when_true: bool,
        target: usize,
    ) {
        // Ordered equality is ZF && !PF; `Bits` is ZF; `Rel` its `cc`
        // (false when unordered).
        match (kind, when_true) {
            (CmpKind::Bits(..) | CmpKind::Same(..), false) => {
                self.jcc_to(a, labels, reg, CC_NE, target);
            }
            (CmpKind::Bits(..) | CmpKind::Same(..), true) => {
                self.jcc_to(a, labels, reg, CC_E, target);
            }
            (CmpKind::Eq(neg), w) if neg == w => {
                // To `target` when not ordered-equal.
                self.jcc_to(a, labels, reg, CC_NE, target);
                self.jcc_to(a, labels, reg, CC_P, target);
            }
            (CmpKind::Eq(_), _) => {
                // To `target` when ordered-equal.
                let not_eq = a.new_label();
                a.jcc(CC_NE, not_eq);
                a.jcc(CC_P, not_eq);
                self.jump(a, labels, reg, target);
                a.bind(not_eq);
            }
            (CmpKind::Rel(_), true) => self.jcc_to(a, labels, reg, cc, target),
            (CmpKind::Rel(_), false) => {
                let not_cc = if cc == CC_A { CC_BE } else { CC_B };
                self.jcc_to(a, labels, reg, not_cc, target);
            }
        }
    }

    /// The version being emitted, as its [`fused_skip`](Self::fused_skip)
    /// bit.
    fn version_bit(&self) -> u8 {
        if self.imode.is_some() { 2 } else { 1 }
    }

    /// Marks op `pc` as emitted already, in the version being emitted, by
    /// the fused code of an op before it.
    pub(super) fn skip_op(&mut self, pc: usize) {
        let bit = self.version_bit();
        if let Some(k) = self.fused_skip.get_mut(pc) {
            *k |= bit;
        }
    }

    /// Marks the ops a fused comparison at `pc` took over (its test, and a
    /// `Not` before it) as emitted, in the version being emitted.
    pub(super) fn skip_fused(&mut self, pc: usize, f: Fused) {
        for q in pc + 1..f.past(pc) {
            self.skip_op(q);
        }
    }

    /// `if !ToBoolean(register cond) goto target` for a branch from `pc`.
    fn branch_if_false(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        pc: usize,
        reg: Option<usize>,
        cond: u16,
        target: usize,
    ) {
        self.branch_on_truthy(a, labels, (pc, reg), cond, target, false);
    }

    /// `if ToBoolean(register cond) != neg goto target`... that is, without
    /// `neg` [`branch_if_false`](Self::branch_if_false)'s branch on a falsy
    /// `cond`, and with it the branch on a truthy one (an `if (!x)` tested
    /// on `x` itself, [`not_test_any`](Self::not_test_any)).
    fn branch_on_truthy(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        (pc, reg): (usize, Option<usize>),
        cond: u16,
        target: usize,
        neg: bool,
    ) {
        if neg {
            // (Only an untyped `cond`: `not_test_any`'s.)
            let num = a.new_label();
            let stub = a.new_label();
            let resume = a.new_label();
            let truthy = a.new_label();
            self.load_gpr(a, reg, RAX, cond);
            // `undefined`, `null`, `false` / `true` (one classification).
            a.p_imm_class(RCX);
            a.jcc(CC_B, resume);
            a.jcc(CC_E, truthy);
            a.mov_rcx_rax();
            a.movabs_r11(QNAN as i64);
            a.and_rcx_r11();
            a.cmp_rcx_r11();
            a.jcc(CC_NE, num);
            // An ordinary object or a function inline; anything else
            // through the helper.
            a.p_truthy_handle_any(self.env.realm, truthy);
            a.jmp(stub);
            a.bind(num);
            a.movq_x_gpr(0, RAX);
            a.sse_rr(0x66, 0x57, 1, 1); // xorpd xmm1, xmm1
            a.sse_rr(0x66, 0x2e, 0, 1); // ucomisd xmm0, xmm1 (ZF: zero or NaN)
            a.jcc(CC_E, resume);
            a.bind(truthy);
            self.jump(a, labels, reg, target);
            a.bind(resume);
            self.stub(stub, resume, reg, StubKind::Truthy { cond, target, neg });
            return;
        }
        match self.ty(pc, cond) {
            T_BOOL => {
                self.load_gpr(a, reg, RAX, cond);
                a.movabs_r11(self.tag_true as i64);
                a.cmp_rax_r11();
                self.jcc_to(a, labels, reg, CC_NE, target);
            }
            T_NUM => {
                let x = self.xmm_src(a, reg, cond, 0);
                a.sse_rr(0x66, 0x57, 1, 1); // xorpd xmm1, xmm1
                a.sse_rr(0x66, 0x2e, x, 1); // ucomisd x, xmm1 (ZF: zero or NaN)
                self.jcc_to(a, labels, reg, CC_E, target);
            }
            _ => {
                // Number / boolean inline, anything else through the helper.
                let num = a.new_label();
                let stub = a.new_label();
                let resume = a.new_label();
                self.load_gpr(a, reg, RAX, cond);
                if let Some(bits) = self.truthy_fns.get(pc).copied().flatten() {
                    a.g_cmp_mem(RAX, super::call_seq::r::RBP, bits);
                    a.jcc(CC_E, resume);
                }
                if let Some(w) = self.truthy_ways.get(pc).copied().flatten() {
                    // An object first (the usual condition here): through
                    // its way, filling it (anything else goes on below).
                    let other = a.new_label();
                    a.p_truthy_way(
                        self.env.realm,
                        (w.key, w.cell, w.delta),
                        w.check,
                        (w.shape, w.plain),
                        resume,
                        other,
                    );
                    a.bind(other);
                    self.load_gpr(a, reg, RAX, cond);
                }
                // `undefined`, `null`, `false` / `true` (one classification).
                a.p_imm_class(RCX);
                self.jcc_to(a, labels, reg, CC_B, target);
                a.jcc(CC_E, resume);
                a.mov_rcx_rax();
                a.movabs_r11(QNAN as i64);
                a.and_rcx_r11();
                a.cmp_rcx_r11();
                a.jcc(CC_NE, num);
                // An ordinary object or a function inline; anything else
                // through the helper.
                a.p_truthy_handle_any(self.env.realm, resume);
                a.jmp(stub);
                a.bind(num);
                a.movq_x_gpr(0, RAX);
                a.sse_rr(0x66, 0x57, 1, 1); // xorpd xmm1, xmm1
                a.sse_rr(0x66, 0x2e, 0, 1); // ucomisd xmm0, xmm1
                self.jcc_to(a, labels, reg, CC_E, target);
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::Truthy { cond, target, neg });
            }
        }
    }

    /// The fused length test (`KATAAN_JIT_LENBRANCH`): for the
    /// `JumpIfFalse { cond, target }` at `pc` right after an `ArrayLen` into
    /// `cond` whose fast path left the length's bits in `rax` (zero exactly
    /// when the length is falsy), emits the branch to `target` as the test
    /// would take it from its place (leaving a region through its exit
    /// stub) and returns the label of the op after the test, where a truthy
    /// length goes on — or, when the test is not one this can stand in for
    /// (a speculative or integer version, `cond` promoted, the op after it
    /// in another region), emits nothing and returns `None`.
    pub(super) fn len_branch(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        pc: usize,
        (cond, target): (u16, usize),
    ) -> Option<Label> {
        if self.copy || self.imode.is_some() || pc == 0 || target <= pc {
            return None;
        }
        let reg = self.region_at(pc);
        if reg != self.region_at(pc - 1) || reg != self.region_at(pc + 1) {
            return None;
        }
        if let Some(ri) = reg {
            let rg = &self.regions[ri];
            if rg.spec.is_some() || rg.int.is_some() || rg.slots.iter().any(|s| s.reg == cond) {
                return None;
            }
        }
        let next = *labels.get(pc + 1)?;
        let saved = self.cur_pc;
        self.cur_pc = pc;
        a.test_rax_rax();
        self.jcc_to(a, labels, reg, CC_E, target);
        self.cur_pc = saved;
        Some(next)
    }

    /// Where a branch from `from` (in region `reg`) to bytecode pc `target`
    /// lands without leaving the region, or `None` if it leaves it.
    fn in_region_target(
        &self,
        labels: &[Label],
        reg: Option<usize>,
        target: usize,
    ) -> Option<Label> {
        match reg {
            None => self.branch_label(labels, self.cur_pc, target),
            Some(ri) => {
                let rg = &self.regions[ri];
                if target == rg.head && self.imode == Some(ri) {
                    rg.int.as_ref().and_then(int32::IntPlan::inner)
                } else if target == rg.head {
                    rg.inner
                } else if target > rg.head && target <= rg.end {
                    labels.get(target).copied()
                } else {
                    None
                }
            }
        }
    }

    /// Where a branch from op `from` to `target` goes: in a speculative
    /// loop nest's plain copy, a target in the nest past its header is the
    /// copy's own op (the copy runs on the register file, the fast version
    /// on its SSE registers; only the outer back-edge goes back through the
    /// region's entry, which loads and checks them), else `target`'s label.
    pub(super) fn branch_label(
        &self,
        labels: &[Label],
        from: usize,
        target: usize,
    ) -> Option<Label> {
        if self.copy
            && let Some(&ri) = self.region_of.get(from)
            && ri != u32::MAX
            && self.region_of.get(target) == Some(&ri)
            && self.regions[ri as usize].head != target
        {
            // A speculative nest's inner back-edge goes back into the fast
            // version at that header (`emit_inner_entries`): after a leave
            // for the copy, the copy runs the rest of that inner iteration
            // only, not of the whole outer one.
            if self.regions[ri as usize].loops.contains(&(target, from))
                && let Some(l) = self.inner_entry(target)
            {
                return Some(l);
            }
            return self.copy_label(target);
        }
        labels.get(target).copied()
    }

    /// `goto target` as a branch of op `from` takes it, whichever emitter
    /// emits that op: flushing first if that leaves its region.
    pub(super) fn jump_from(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        from: usize,
        target: usize,
    ) {
        let pc = core::mem::replace(&mut self.cur_pc, from);
        let reg = self.region_at(from);
        self.jump(a, labels, reg, target);
        self.cur_pc = pc;
    }

    /// The label a branch of op `from` to `target` lands on directly, when
    /// it needs no code on the way ([`jump_from`](Self::jump_from)'s plain
    /// `jmp`).
    pub(super) fn direct_from(
        &mut self,
        labels: &[Label],
        from: usize,
        target: usize,
    ) -> Option<Label> {
        let pc = core::mem::replace(&mut self.cur_pc, from);
        let reg = self.region_at(from);
        let l = self.in_region_target(labels, reg, target);
        self.cur_pc = pc;
        l
    }

    /// `goto target` (flushing first if that leaves region `reg`).
    fn jump(&mut self, a: &mut X64Assembler, labels: &[Label], reg: Option<usize>, target: usize) {
        match self.in_region_target(labels, reg, target) {
            Some(l) => a.jmp(l),
            None => {
                self.flush(a, reg);
                if let Some(&l) = labels.get(target) {
                    a.jmp(l);
                }
            }
        }
    }

    /// `if cc goto target`, flushing out of line if that leaves region `reg`.
    fn jcc_to(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        reg: Option<usize>,
        cc: u8,
        target: usize,
    ) {
        match self.in_region_target(labels, reg, target) {
            Some(l) => a.jcc(cc, l),
            None => {
                let stub = a.new_label();
                let resume = a.new_label();
                a.jcc(cc, stub);
                a.bind(resume);
                self.stub(stub, resume, reg, StubKind::Exit { target });
            }
        }
    }

    /// A [`StubKind::SpecBail`] leave of stub `s` for op `pc` in the plain
    /// copy (see there).
    fn emit_spec_bail(&self, a: &mut X64Assembler, s: &Stub, pc: u32, alloc: bool, push: bool) {
        // (A leave of the fast version itself: counted — but
        // an allocation's for want of a free slot, which
        // has the copy's next back-edge poll instead.)
        let counted = a.new_label();
        if alloc {
            use super::call_seq::r;
            if specalloc_log() && (pc as usize) < LEAVE_PCS {
                let at = core::ptr::from_ref(&LEAVES[LEAVE_PCS - 1 - pc as usize]) as u64;
                a.g_movabs(r::R11, at);
                a.g_inc_mem(r::R11, 0);
            }
            let count = a.new_label();
            a.g_load(r::R11, r::R15, self.env.realm);
            a.g_load(r::R11, r::R11, self.env.heap.props.free_len);
            a.g_test(r::R11);
            a.g_jcc(super::call_seq::cc::NE, count);
            a.g_store_imm32(r::RBP, i32::from(COUNTDOWN), 1);
            a.jmp(counted);
            a.bind(count);
        }
        if (!s.int || push)
            && !s.copy
            && let Some(ri) = s.region
        {
            self.count_leave_at(a, ri, pc as usize);
        }
        // A leave of the integer version from a generic op's
        // slow path is one of its bails (`spec_int_bail`):
        // counted too, so a loop whose integer version keeps
        // leaving there (a String key's element read) stops
        // entering it.
        if s.int
            && !push
            && !s.copy
            && let Some(ri) = s.region
            && self.regions[ri].spec_int
        {
            let r11 = super::call_seq::r::R11;
            a.g_movabs(r11, self.env.persist);
            a.g_inc_mem(r11, super::global_persist::counter_off(ri));
        }
        a.bind(counted);
        self.flush(a, s.region);
        // Planned with every region pc's copy label.
        if let Some(l) = self.copy_label(pc as usize) {
            if !s.copy {
                self.lazy_pend(a, pc as usize, s.int);
            }
            a.jmp(l);
        }
    }

    /// For a fused comparison's stub `s` (its `branch`, `(target, neg)`)
    /// that found the comparison's answer `yes` itself: on as the test
    /// would go — past it for a true condition, to `target` for a false
    /// one (a `Not` fused in, `neg`, swaps them), as the stub's own branch
    /// after the boolean goes (see [`emit_strict_eq_stub`](Self::emit_strict_eq_stub)).
    fn stub_answer(
        &self,
        a: &mut X64Assembler,
        labels: &[Label],
        s: &Stub,
        (target, neg): (usize, bool),
        yes: bool,
    ) {
        if yes != neg
            && let Some(&past) = labels.get(s.pc + 2 + usize::from(neg))
        {
            a.jmp(past);
            return;
        }
        match self.in_region_target(labels, s.region, target) {
            Some(l) => a.jmp(l),
            None => {
                self.flush(a, s.region);
                if let Some(&l) = labels.get(target) {
                    a.jmp(l);
                }
            }
        }
    }

    /// The code of a [`StubKind::StrictEq`] stub `s`: the words decide,
    /// unless both are distinct heap values (Strings and BigInts compare by
    /// contents). Equal words are a non-Number's `true`, or a NaN's `false`
    /// (no other Number reaches the stub: its compare was ordered). Two
    /// distinct handles are unequal when either is compared by identity
    /// (`p_identity_compared`); any other pair is the helper's, or the
    /// leave's (`bail`). No promoted register is flushed on the way to an
    /// answer (only `rax`, `rcx`, `rdx`, `r8`-`r11` are clobbered).
    fn emit_strict_eq_stub(
        &mut self,
        a: &mut X64Assembler,
        labels: &[Label],
        s: &Stub,
        (x, y, dst): (u16, u16, u16),
        (bail, way): (Option<u32>, Option<EqWay>),
    ) {
        use super::call_seq::{cc, r};
        const HANDLE_TOP: i32 = 0x3fff;
        let (same, handles, no, have, slow) = (
            a.new_label(),
            a.new_label(),
            a.new_label(),
            a.new_label(),
            a.new_label(),
        );
        self.load_gpr(a, s.region, r::RAX, x);
        self.load_gpr(a, s.region, r::RCX, y);
        a.g_cmp(r::RAX, r::RCX);
        a.g_jcc(cc::E, same);
        a.g_and(r::RCX, r::RAX);
        a.g_shr_imm(r::RCX, 50);
        a.g_cmp_imm(r::RCX, HANDLE_TOP);
        a.g_jcc(cc::E, handles);
        // A fused test whose condition nothing reads after it, in no
        // integer version: each answer branches as the test would, with no
        // boolean made (`KATAAN_JIT_EQDIRECT`).
        let direct = s.nostore && s.ibranch.is_none() && !s.int && eq_direct_enabled();
        a.bind(no);
        if let (true, Some((_, target, neg))) = (direct, s.branch) {
            self.stub_answer(a, labels, s, (target, neg), false);
        } else {
            a.movabs_rax(self.tag_false as i64);
            a.jmp(have);
        }
        a.bind(same);
        a.movabs_r11(QNAN as i64);
        a.and_rax_r11();
        a.cmp_rax_r11();
        a.jcc(CC_NE, no);
        if let (true, Some((_, target, neg))) = (direct, s.branch) {
            self.stub_answer(a, labels, s, (target, neg), true);
        } else {
            a.movabs_rax(self.tag_true as i64);
            a.jmp(have);
        }
        a.bind(handles);
        // (An integer version's int GPRs `r8` and `r10`, which the walk
        // may clobber, kept on the stack meanwhile: no call is made.)
        let (no_w, slow_w) = if s.int {
            a.raw(&[0x41, 0x50, 0x41, 0x52]); // push r8; push r10
            (a.new_label(), a.new_label())
        } else {
            (no, slow)
        };
        a.p_arena(self.env.realm, &self.env.heap.props);
        self.load_gpr(a, s.region, r::RAX, x);
        if let Some((key, cell, layout)) = way {
            // An ordinary object first operand (of the way's layout, if it
            // proves one) fills its receiver-cache way on the way to `no`,
            // as a full walk proved it (`recv_cache::plan`). The walk keeps
            // `rax`.
            let l = super::compute_jit_layout();
            let other = a.new_label();
            a.p_slot_rooted(l, r::RCX, slow_w);
            a.p_object_not_exotic(l, other);
            if let Some(shape) = layout {
                a.p_cmp_shape(r::RCX, l.off_shape, shape, r::R11);
                a.g_jcc(cc::NE, no_w);
            }
            a.g_store(r::RBP, key, r::RAX);
            a.g_store(r::RBP, cell, r::RCX);
            a.jmp(no_w);
            a.bind(other);
            self.load_gpr(a, s.region, r::RAX, x);
        }
        a.p_identity_compared(no_w, slow_w);
        self.load_gpr(a, s.region, r::RAX, y);
        a.p_identity_compared(no_w, slow_w);
        a.jmp(slow_w);
        if s.int {
            a.bind(no_w);
            a.raw(&[0x41, 0x5a, 0x41, 0x58]); // pop r10; pop r8
            a.jmp(no);
            a.bind(slow_w);
            a.raw(&[0x41, 0x5a, 0x41, 0x58]); // pop r10; pop r8
            a.jmp(slow);
        }
        // The answer in `rax`: into `dst`, then on (or the fused branch).
        a.bind(have);
        self.store_gpr(a, s.region, r::RAX, dst);
        match s.branch {
            None => a.jmp(s.resume),
            Some((_, target, neg)) => {
                a.movabs_r11(self.tag_true as i64);
                a.cmp_rax_r11();
                let (past, to) = match s.ibranch {
                    Some((past, to)) => (Some(past), to),
                    None => (
                        labels.get(s.pc + 2 + usize::from(neg)).copied(),
                        self.in_region_target(labels, s.region, target),
                    ),
                };
                if let Some(past) = past {
                    a.jcc(if neg { CC_NE } else { CC_E }, past);
                }
                match to {
                    Some(l) => a.jmp(l),
                    None => {
                        self.flush(a, s.region);
                        if let Some(&l) = labels.get(target) {
                            a.jmp(l);
                        }
                    }
                }
            }
        }
        a.bind(slow);
        // An integer version's: a bail at the op.
        if s.int
            && let Some(ri) = s.region
        {
            if self.regions[ri].spec_int {
                self.spec_int_bail(a, ri, s.pc);
            } else {
                self.emit_bail(a, labels, ri, s.pc, true);
            }
            return;
        }
        if let Some(pc) = bail {
            self.emit_spec_bail(a, s, pc, false, false);
            return;
        }
        self.flush(a, s.region);
        // Two Strings held in their rope nodes: compared inline
        // (`str_cmp::p_small_str_eq`), else the helper.
        let have_rax = a.new_label();
        if super::str_cmp::enabled() {
            let call = a.new_label();
            a.p_small_str_eq(
                super::compute_jit_layout(),
                self.env.realm,
                (disp(x), disp(y)),
                self.tag_false,
                call,
            );
            a.jmp(have_rax);
            a.bind(call);
        }
        a.mov_rdi_r15();
        a.load_argreg(1, disp(x));
        a.load_argreg(2, disp(y));
        a.movabs_rax(self.env.strict_eq as i64);
        a.call_rax();
        a.bind(have_rax);
        a.store_rax(disp(dst));
        self.reload(a, s.region);
        self.recheck_globals(a, s.region);
        self.after_slow(a, labels, s);
    }

    /// Emits the out-of-line slow paths (after the body).
    pub(super) fn finish(&mut self, a: &mut X64Assembler, labels: &[Label], throw_exit: Label) {
        let stubs = core::mem::take(&mut self.stubs);
        for s in &stubs {
            a.bind(s.entry);
            a.dbg_mark(match s.kind {
                StubKind::Bail { .. } => "n-bail",
                StubKind::PostBail { .. } => "n-postbail",
                StubKind::SpecBail { .. } => "n-specbail",
                StubKind::StrictEq { .. } => "n-stricteq",
                StubKind::CanonNan => "n-canon",
                StubKind::NanCheck { .. } => "n-nancheck",
                StubKind::DeferNan { .. } => "n-defernan",
                StubKind::Exit { .. } => "n-exit",
                StubKind::Helper { .. } => "n-helper",
                StubKind::GlobalRef { .. } => "n-gref",
                StubKind::Mirror { .. } => "n-mirror",
                StubKind::Exec { .. } => "n-exec",
                StubKind::Truthy { .. } => "n-truthy",
            });
            a.set_plain_lazy(s.plain.clone());
            // (A helper it calls notes the op's site: `X64Assembler::noting`.)
            a.site_note = self
                .bc(s.pc)
                .map(|op| (self.env.realm, core::ptr::from_ref(op) as usize as u64 | 1));
            self.cur_pc = s.pc;
            self.copy = s.copy;
            self.imode = if s.int { s.region } else { None };
            if s.restore {
                self.int_restore(a, s.pc);
            }
            match s.kind {
                StubKind::Bail { pc, store } => {
                    if let Some(ri) = s.region {
                        if let Some(bit) = s.demote {
                            self.note_demote(a, ri, bit);
                        }
                        if self.regions[ri].spec_int {
                            self.spec_int_bail(a, ri, pc as usize);
                        } else {
                            self.emit_bail(a, labels, ri, pc as usize, store);
                        }
                    }
                }
                StubKind::PostBail { pc, dst } => {
                    if let Some(ri) = s.region {
                        if let Some(bit) = s.demote {
                            // (Clobbers `r11` only: the value is in `rax`.)
                            self.note_demote(a, ri, bit);
                        }
                        self.emit_post_bail(a, ri, pc as usize, dst);
                    }
                }
                StubKind::SpecBail { pc, alloc, push } => {
                    self.emit_spec_bail(a, s, pc, alloc, push)
                }
                StubKind::StrictEq {
                    a: x,
                    b: y,
                    dst,
                    bail,
                    way,
                } => self.emit_strict_eq_stub(a, labels, s, (x, y, dst), (bail, way)),
                StubKind::CanonNan => {
                    a.movabs_rax(self.canonical_nan as i64);
                    a.movq_x_gpr(0, RAX);
                    a.jmp(s.resume);
                }
                StubKind::NanCheck { x, slow } => {
                    a.movq_gpr_x(RCX, x);
                    a.movabs_r11(QNAN as i64);
                    a.and_rcx_r11();
                    a.cmp_rcx_r11();
                    a.jcc(CC_E, slow);
                    a.jmp(s.resume);
                }
                StubKind::DeferNan {
                    x,
                    regs,
                    slow,
                    restore,
                    cover,
                } => {
                    if restore {
                        a.movapd_xx(x, 0);
                    }
                    let roots = if cover {
                        let Some(roots) = self.cover(s.region, s.pc) else {
                            a.jmp(slow);
                            continue;
                        };
                        roots
                    } else {
                        Vec::new()
                    };
                    let mut first = true;
                    for r in regs.into_iter().flatten().chain(roots) {
                        self.load_gpr(a, s.region, RCX, r);
                        if core::mem::take(&mut first) {
                            a.movabs_r11(QNAN as i64);
                        }
                        a.and_rcx_r11();
                        a.cmp_rcx_r11();
                        a.jcc(CC_E, slow);
                    }
                    // A Number's NaN: the canonical one (every merged op's
                    // too), which the op's restored register is then given.
                    if restore {
                        a.movabs_rax(self.canonical_nan as i64);
                        a.movq_x_gpr(x, RAX);
                    }
                    a.jmp(s.resume);
                }
                StubKind::Exit { target } => {
                    self.flush(a, s.region);
                    if let Some(&l) = labels.get(target) {
                        a.jmp(l);
                    }
                }
                StubKind::Helper {
                    helper,
                    a: x,
                    b: y,
                    extra,
                    dst,
                    throws,
                    refuse,
                } => {
                    self.flush(a, s.region);
                    // Two short Strings' comparison: inline
                    // (`super::str_cmp`), stored as the helper's answer.
                    let inline = (helper == self.env.str_compare && super::str_cmp::enabled())
                        .then(|| a.new_label());
                    if let (Some(served), Some(op)) = (inline, extra) {
                        let miss = a.new_label();
                        a.p_small_str_cmp(
                            &self.env.heap,
                            (self.env.realm, self.env.layout.str_special),
                            (disp(x), disp(y)),
                            op as u8,
                            self.tag_false,
                            miss,
                        );
                        a.store_rax(disp(dst));
                        a.jmp(served);
                        a.bind(miss);
                    }
                    a.mov_rdi_r15();
                    a.load_argreg(1, disp(x));
                    a.load_argreg(2, disp(y));
                    if let Some(e) = extra {
                        a.movabs_argreg(3, e as i64);
                    }
                    a.movabs_rax(helper as i64);
                    a.call_rax();
                    if throws {
                        a.movabs_r11(NanBox::jit_throw_bits() as i64);
                        a.cmp_rax_r11();
                        a.je(throw_exit);
                    }
                    if let Some(pc) = refuse {
                        // Declined: the interpreter's op (which stores the
                        // result itself).
                        let served = a.new_label();
                        let joined = a.new_label();
                        a.movabs_r11(NanBox::hole().to_bits() as i64);
                        a.cmp_rax_r11();
                        a.jcc(CC_NE, served);
                        let op_ptr = self.env.bytecode.wrapping_add(pc as usize);
                        a.mov_rdi_r15();
                        a.mov_rsi_rbx();
                        a.movabs_argreg(2, self.env.n_regs as i64);
                        a.movabs_argreg(3, op_ptr as i64);
                        a.movabs_rax(self.env.exec_op as i64);
                        a.call_rax();
                        a.movabs_r11(NanBox::jit_throw_bits() as i64);
                        a.cmp_rax_r11();
                        a.je(throw_exit);
                        a.jmp(joined);
                        a.bind(served);
                        a.store_rax(disp(dst));
                        a.bind(joined);
                    } else {
                        a.store_rax(disp(dst));
                    }
                    if let Some(l) = inline {
                        a.bind(l);
                    }
                    self.reload(a, s.region);
                    self.recheck_globals(a, s.region);
                    self.after_slow(a, labels, s);
                }
                StubKind::GlobalRef { pc, retry } => {
                    let k = self.gslot.get(pc).copied().unwrap_or(u32::MAX);
                    let op_ptr = self.env.bytecode.wrapping_add(pc) as u64;
                    self.flush(a, s.region);
                    a.mov_rdi_r15();
                    a.movabs_argreg(1, op_ptr as i64);
                    a.movabs_rax(self.env.global_ref as i64);
                    a.call_rax();
                    if k != u32::MAX {
                        a.store_rax(self.gslot_disp(k));
                        // Recorded for the body's later activations
                        // (`super::global_persist::region_persist`).
                        if let Some(ri) = s.region
                            && let Some((pn, entries)) = self.persisted_region_gslots(ri)
                            && let Some(&(w, _)) =
                                entries.iter().find(|e| e.1 == self.gslot_disp(k))
                        {
                            let skip = a.new_label();
                            a.test_rax_rax();
                            a.jcc(CC_E, skip);
                            let group: Vec<usize> = entries.iter().map(|e| e.0).collect();
                            let noted = self.gslot_disp((self.n_gslots + ri) as u32);
                            a.gp_save_one_as(self.env.persist, pn, &group, w, noted, 0);
                            a.bind(skip);
                        }
                    }
                    // A speculative region's fast version makes no call that
                    // rejoins it: the copy runs the op (the next iteration
                    // finds the address validated).
                    if !s.int
                        && let Some(ri) = s.region
                        && self.regions[ri].spec.is_some()
                        && let Some(l) = self.copy_label(self.bail_pc(pc))
                    {
                        self.lazy_pend(a, self.bail_pc(pc), false);
                        a.jmp(l);
                        continue;
                    }
                    self.reload(a, s.region);
                    a.test_rax_rax();
                    a.jcc(CC_NE, retry);
                    if s.int
                        && let Some(ri) = s.region
                    {
                        // The double version runs the op.
                        self.emit_bail(a, labels, ri, pc, true);
                        continue;
                    }
                    // Not a plain global binding: the interpreter's op.
                    a.mov_rdi_r15();
                    a.mov_rsi_rbx();
                    a.movabs_argreg(2, self.env.n_regs as i64);
                    a.movabs_argreg(3, op_ptr as i64);
                    a.movabs_rax(self.env.exec_op as i64);
                    a.call_rax();
                    a.movabs_r11(NanBox::jit_throw_bits() as i64);
                    a.cmp_rax_r11();
                    a.je(throw_exit);
                    self.reload(a, s.region);
                    self.recheck_globals(a, s.region);
                    a.jmp(s.resume);
                }
                StubKind::Mirror { pc, src } => {
                    // (Flushed, the register file holds `src`'s value, as
                    // the interpreter would read it.)
                    self.flush(a, s.region);
                    let op_ptr = self.env.bytecode.wrapping_add(pc as usize);
                    a.mov_rdi_r15();
                    a.movabs_argreg(1, op_ptr as i64);
                    a.load_argreg(2, disp(src));
                    a.movabs_rax(self.env.global_mirror as i64);
                    a.call_rax();
                    let refused = a.new_label();
                    a.test_rax_rax();
                    a.jcc(CC_NE, refused);
                    self.reload(a, s.region);
                    self.after_slow(a, labels, s);
                    a.bind(refused);
                    a.mov_rdi_r15();
                    a.mov_rsi_rbx();
                    a.movabs_argreg(2, self.env.n_regs as i64);
                    a.movabs_argreg(3, op_ptr as i64);
                    a.movabs_rax(self.env.exec_op as i64);
                    a.call_rax();
                    a.movabs_r11(NanBox::jit_throw_bits() as i64);
                    a.cmp_rax_r11();
                    a.je(throw_exit);
                    self.reload(a, s.region);
                    self.recheck_globals(a, s.region);
                    self.after_slow(a, labels, s);
                }
                StubKind::Exec { pc } => {
                    self.flush(a, s.region);
                    let op_ptr = self.env.bytecode.wrapping_add(pc as usize);
                    a.mov_rdi_r15();
                    a.mov_rsi_rbx();
                    a.movabs_argreg(2, self.env.n_regs as i64);
                    a.movabs_argreg(3, op_ptr as i64);
                    a.movabs_rax(self.env.exec_op as i64);
                    a.call_rax();
                    a.movabs_r11(NanBox::jit_throw_bits() as i64);
                    a.cmp_rax_r11();
                    a.je(throw_exit);
                    self.reload(a, s.region);
                    self.recheck_globals(a, s.region);
                    self.after_slow(a, labels, s);
                }
                StubKind::Truthy { cond, target, neg } => {
                    self.flush(a, s.region);
                    a.mov_rdi_r15();
                    a.load_argreg(1, disp(cond));
                    a.movabs_rax(self.env.truthy as i64);
                    a.call_rax();
                    self.reload(a, s.region);
                    self.recheck_globals(a, s.region);
                    a.test_rax_rax();
                    // Truthy → resume; falsy → the target (already flushed).
                    // (`neg`: falsy → resume, truthy → the target.)
                    a.jcc(if neg { CC_E } else { CC_NE }, s.resume);
                    match self.in_region_target(labels, s.region, target) {
                        Some(l) => a.jmp(l),
                        None => {
                            if let Some(&l) = labels.get(target) {
                                a.jmp(l);
                            }
                        }
                    }
                }
            }
        }
        a.set_plain_lazy(Vec::new());
        self.imode = None;
        self.copy = false;
        a.dbg_mark("n-nest");
        for (l, pc) in core::mem::take(&mut self.nest_entries) {
            a.bind(l);
            let Some(ri) = self.region_at(pc) else {
                continue;
            };
            self.cur_pc = pc;
            if self.regions[ri].spec.is_some() {
                if let Some(c) = self.inner_entry(pc).or_else(|| self.copy_label(pc)) {
                    a.jmp(c);
                }
                continue;
            }
            // (A numeric nest's integer version first, when it has one.)
            self.plain_int_inner_entry(a, ri, pc);
            self.refresh_globals(a, ri, false);
            for s in &self.regions[ri].slots {
                if s.start <= pc && pc <= s.end {
                    a.movsd_x_mem(s.xmm, disp(s.reg));
                }
            }
            if let Some(&t) = labels.get(pc) {
                a.jmp(t);
            }
        }
        a.dbg_mark("n-inner");
        self.emit_inner_entries(a, labels);
    }

    /// The entries into the speculative nests' fast versions at their inner
    /// headers, taken from the plain copy (its inner back-edges) and by an
    /// on-stack replacement there, with the register file up to date: like
    /// the nest's own entry, the global bindings validated (else the copy
    /// runs on), then the promoted registers live at the header loaded and
    /// each one the fast version assumes there to be a Number checked (a
    /// failed check runs the inner iteration in the copy, whose back-edge
    /// tries again). A register live at the header whose speculative type
    /// there is neither its plain one nor a Number makes the header have no
    /// entry (the copy runs on to the outer back-edge, as without one).
    fn emit_inner_entries(&mut self, a: &mut X64Assembler, labels: &[Label]) {
        for (h, l) in core::mem::take(&mut self.inner_entries) {
            a.bind(l);
            let (Some(ri), Some(copy), Some(&fast)) =
                (self.region_at(h), self.copy_label(h), labels.get(h))
            else {
                continue;
            };
            self.cur_pc = h;
            let Some(sp) = self.regions[ri].spec.as_ref() else {
                a.jmp(copy);
                continue;
            };
            let n = self.env.n_regs;
            let row = (h - self.regions[ri].head) * n;
            let mut checks = Vec::new();
            let mut ok = true;
            let live: &[u16] = self.regions[ri]
                .live_inner
                .iter()
                .find(|x| x.0 == h)
                .map_or(&[], |x| x.1.as_slice());
            for &r in live {
                let spec = sp.types.get(row + r as usize).copied().unwrap_or(T_ANY);
                let plain = self.types.get(h, r);
                if spec == plain || spec == T_ANY {
                    continue;
                }
                if spec == T_NUM {
                    checks.push(r);
                } else {
                    ok = false;
                }
            }
            // (And the carried bindings' registers assumed Numbers, which
            // the entry loads from the bindings afresh: `plan_spec_sa`.)
            for g in &self.regions[ri].gcarry {
                if sp.checks.contains(&g.1) && !checks.contains(&g.1) {
                    checks.push(g.1);
                }
            }
            if !ok {
                a.jmp(copy);
                continue;
            }
            if self.leaves_ok(a, ri, h).is_none() {
                a.jmp(copy);
                continue;
            }
            self.refresh_globals(a, ri, true);
            if self.spec_globals_ready(a, ri, h).is_none() {
                a.jmp(copy);
                continue;
            }
            self.hoist_views(a, ri, h);
            self.load_carried_globals(a, ri);
            // (A nest's integer version first, when it has one: an
            // on-stack replacement at an inner header, or the copy after a
            // bail of it, then runs the rest of the nest there.)
            self.int_inner_entry(a, ri, h, &checks, copy);
            for s in &self.regions[ri].slots {
                if s.start <= h && h <= s.end {
                    a.movsd_x_mem(s.xmm, disp(s.reg));
                }
            }
            for r in checks {
                self.num_guard(a, Some(ri), r, copy);
            }
            a.jmp(fast);
        }
    }
}

impl NumGen {
    /// The tail of a slow-path stub: resume, or a fused comparison's branch on
    /// the boolean the slow op stored (in memory, which is up to date).
    fn after_slow(&self, a: &mut X64Assembler, labels: &[Label], s: &Stub) {
        let Some((cond, target, neg)) = s.branch else {
            a.jmp(s.resume);
            return;
        };
        a.load_rax(disp(cond));
        a.movabs_r11(self.tag_true as i64);
        a.cmp_rax_r11();
        if let Some(&past) = labels.get(s.pc + 2 + usize::from(neg)) {
            a.jcc(if neg { CC_NE } else { CC_E }, past);
        }
        match self.in_region_target(labels, s.region, target) {
            Some(l) => a.jmp(l),
            None => {
                if let Some(&l) = labels.get(target) {
                    a.jmp(l);
                }
            }
        }
    }
}

/// Whether a bitwise op whose result only a test reads branches on the
/// integer (`bitwise`; `KATAAN_JIT_BITTEST=0` turns it off, read once per
/// process).
fn bit_test_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_BITTEST").is_none_or(|v| v != "0"))
}

/// Whether a speculative region's integer version saves only the int GPRs
/// an op's code may clobber (`NumGen::set_int_clobbers`) around it
/// (`KATAAN_JIT_INTKEEP=0` turns it off, read once per process).
pub(super) fn int_keep_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INTKEEP").is_none_or(|v| v != "0"))
}

/// [`NumGen::set_int_clobbers`]'s mask of every int GPR.
pub(super) const GPR_ALL: u8 = 0x1f;

/// [`NumGen::set_int_clobbers`]'s bit of `r10` (`int32::GPRS`' last).
pub(super) const GPR_R10: u8 = 0x10;

/// [`NumGen::set_int_clobbers`]'s bit of `r9` (`int32::GPRS`' fourth).
pub(super) const GPR_R9: u8 = 0x08;

/// Whether a Number's truncation (`to_int32`: the bitwise operators' and
/// `~x`'s) is tested for the "indefinite" integer against the code's constant
/// word, one instruction (`KATAAN_JIT_INTCONST=0` turns it off, read once per
/// process).
pub(super) fn int_const_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INTCONST").is_none_or(|v| v != "0"))
}

/// Whether a unary `-x` / `~x` of a value not proven a Number skips its
/// Number test, which the NaN its bits read as covers (`KATAAN_JIT_NEGTAG=0`
/// turns it off, read once per process).
fn neg_tag_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_NEGTAG").is_none_or(|v| v != "0"))
}

/// Whether an `if (!x)` in a promoted loop, `x` of any type, branches on
/// `x`'s truthiness with no boolean made (`KATAAN_JIT_NOTANY=0` turns it
/// off, read once per process).
fn not_any_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_NOTANY").is_none_or(|v| v != "0"))
}

/// Whether a fused `===` test's slow stub that decides the comparison
/// itself branches straight on its answer when nothing reads the boolean
/// (`KATAAN_JIT_EQDIRECT=0` turns it off, read once per process).
fn eq_direct_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_EQDIRECT").is_none_or(|v| v != "0"))
}

/// A comparison's fusion into the test after it ([`NumGen::fusable`]): the
/// `JumpIfFalse`'s target, whether the boolean must still be stored (read
/// elsewhere, or the test reachable otherwise), and whether a `Not` lies
/// between (the branch then goes to `target` when the comparison is true).
#[derive(Clone, Copy)]
pub(super) struct Fused {
    pub(super) target: usize,
    pub(super) store: bool,
    pub(super) neg: bool,
}

impl Fused {
    /// The op the fall-through path goes on at: past the test.
    pub(super) fn past(self, pc: usize) -> usize {
        pc + 2 + usize::from(self.neg)
    }
}

#[derive(Clone, Copy)]
enum CmpKind {
    /// `Compare`'s op: 0 `<`, 1 `>`, 2 `<=`, 3 `>=`.
    Rel(u8),
    /// Equality over Numbers; `true` for the negated form.
    Eq(bool),
    /// `register === k` (either way round) for a Number constant `k` other
    /// than NaN: exactly a compare of the register's bits with `k`'s (with
    /// the sign bit left out for a zero `k`, so `-0 === 0`), whatever the
    /// register holds, since no other value's bits are a non-NaN Number's.
    Bits(u16, u64),
    /// `x === y` where one of the registers never holds a Number, a String
    /// or a BigInt ([`ident`]): exactly a compare of their words.
    Same(u16, u16),
}

/// Register `r`'s displacement in the register file.
/// The multiplier `M` and shift `s` of signed 64-bit division by the
/// constant `d` (`2 <= d < 2^63`, not a power of two): for every `i64` `n`,
/// `trunc(n / d) == ((hi64(n * M) [+ n when M < 0]) >> s) + (n < 0)`, the
/// arithmetic of `int_mod`'s compiled-in divisors. `M` is the smallest
/// `ceil(2^(64+s) / d)` exact over the whole `i64` range: `s` grows until the
/// error of the rounded-up reciprocal stays below one quotient step for the
/// largest dividend whose remainder is `d - 1`.
fn signed_magic(d: u64) -> (u64, u8) {
    const TWO63: u64 = 1 << 63;
    // The largest |n| (as 2^63 - 1 - (2^63 mod d)) whose remainder is d - 1.
    let anc = TWO63 - 1 - TWO63 % d;
    let mut p: u32 = 63;
    // q1 / r1: 2^p / anc; q2 / r2: 2^p / d (quotient and remainder).
    let (mut q1, mut r1) = (TWO63 / anc, TWO63 - (TWO63 / anc) * anc);
    let (mut q2, mut r2) = (TWO63 / d, TWO63 - (TWO63 / d) * d);
    loop {
        p += 1;
        q1 = q1.wrapping_mul(2);
        r1 = r1.wrapping_mul(2);
        if r1 >= anc {
            q1 = q1.wrapping_add(1);
            r1 -= anc;
        }
        q2 = q2.wrapping_mul(2);
        r2 = r2.wrapping_mul(2);
        if r2 >= d {
            q2 = q2.wrapping_add(1);
            r2 -= d;
        }
        let delta = d - r2;
        if !(q1 < delta || (q1 == delta && r1 == 0)) {
            break;
        }
    }
    (q2.wrapping_add(1), (p - 64) as u8)
}

fn disp(r: u16) -> i32 {
    i32::from(r) * 8
}

/// The registers `op` writes (`defs`) and reads (`uses`), for liveness: exact
/// for the ops regions are made of, and conservatively "reads everything it
/// names, writes nothing" for every other op.
pub(super) fn def_use(op: &Op, defs: &mut Vec<u16>, uses: &mut Vec<u16>) {
    defs.clear();
    uses.clear();
    match op {
        Op::LoadConst { dst, .. } => defs.push(*dst),
        Op::Move { dst, src }
        | Op::ToNumeric { dst, src }
        | Op::Step { dst, src, .. }
        | Op::Neg { dst, a: src }
        | Op::BitNot { dst, a: src }
        | Op::Not { dst, a: src } => {
            defs.push(*dst);
            uses.push(*src);
        }
        Op::Add { dst, a, b }
        | Op::AddValue { dst, a, b }
        | Op::Sub { dst, a, b }
        | Op::Mul { dst, a, b }
        | Op::Div { dst, a, b }
        | Op::Mod { dst, a, b }
        | Op::Lt { dst, a, b }
        | Op::StrictEq { dst, a, b }
        | Op::ValueBin { dst, a, b, .. }
        | Op::Compare { dst, a, b, .. } => {
            defs.push(*dst);
            uses.push(*a);
            uses.push(*b);
        }
        Op::JumpIfFalse { cond, .. } => uses.push(*cond),
        Op::PlainPrims { dst, regs } => {
            uses.extend(regs.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::LoadGlobal { dst, .. }
        | Op::NewBox { dst }
        | Op::NewObject { dst }
        | Op::NewArray { dst, .. }
        | Op::NewString { dst, .. } => defs.push(*dst),
        // (A source register may also be the destination.)
        Op::NewObjectLit { dst, lit } => {
            uses.extend(lit.srcs.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::NewArrayFrom { dst, elems: srcs }
        | Op::MakeClosure {
            dst,
            captures: srcs,
            ..
        } => {
            uses.extend(srcs.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::Construct { dst, ctor, args } => {
            uses.push(*ctor);
            uses.extend(args.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::CellGet { dst, cell } => {
            defs.push(*dst);
            uses.push(*cell);
        }
        Op::CellSet { cell, src } => {
            uses.push(*cell);
            uses.push(*src);
        }
        Op::Return { src } | Op::CheckTdz { src } | Op::StoreGlobal { src, .. } => uses.push(*src),
        Op::RequireObjectCoercible { src, .. } => uses.push(*src),
        Op::GetProp { dst, obj, .. }
        | Op::GetMethod { dst, obj, .. }
        | Op::ArrayLen { dst, arr: obj } => {
            defs.push(*dst);
            uses.push(*obj);
        }
        Op::GetKey { dst, obj, key } => {
            defs.push(*dst);
            uses.push(*obj);
            uses.push(*key);
        }
        Op::SetProp { obj, src, .. } | Op::SetPropStrict { obj, src, .. } => {
            uses.push(*obj);
            uses.push(*src);
        }
        Op::CallMethod {
            dst, recv, args, ..
        } => {
            uses.push(*recv);
            uses.extend(args.iter().copied());
            // An argument register may also be the destination.
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::CallWithMethod {
            dst,
            callee,
            recv,
            args,
            ..
        } => {
            uses.push(*callee);
            uses.push(*recv);
            uses.extend(args.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::CallValue {
            dst, callee, args, ..
        } => {
            uses.push(*callee);
            uses.extend(args.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        Op::Jump { .. } | Op::InlineLeave => {}
        // The guard writes its result and (on a hit) the inlined body's
        // captures, and reads the call's callee and arguments.
        Op::InlineGuard {
            dst,
            callee,
            args,
            caps,
            n_caps,
            ..
        } => {
            defs.push(*dst);
            defs.extend((0..*n_caps).map(|i| caps.wrapping_add(i)));
            uses.push(*callee);
            uses.extend(args.iter().copied());
        }
        // `this` bound in place (its slow path only): a use and a def.
        Op::BindThis { this } => {
            defs.push(*this);
            uses.push(*this);
        }
        // A step writes its value, `done` and the cursor, but not on every
        // path: each is a use as well (live across it), and a def (written).
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        } => {
            defs.extend([*dst, *done, *iter]);
            uses.extend([*dst, *done, *iter, *next]);
        }
        _ => uses.extend(op_regs(op)),
    }
}

std::thread_local! {
    /// Per pc, registers [`liveness`] takes as read there besides the op's
    /// own, while a body with sunk objects compiles (`super::sink`: a sunk
    /// object's stored fields wherever it is held, which an exit — in a
    /// speculative region's plain copy too — materializes from the register
    /// file, so a bail into the copy must write them back).
    pub(super) static EXTRA_USES: core::cell::RefCell<Vec<Vec<u16>>> =
        const { core::cell::RefCell::new(Vec::new()) };
}

/// Per region of `regions`: per register, how many of the region's ops name
/// it (as `NumGen::mentions` counts), when no value of the register flows
/// into the region or out of it — it is dead at the region's header, at
/// every entry and `catch` entry, and at every pc outside the region a
/// region op may go to — else `u32::MAX`. Such a register's every read in
/// the region is of a write there, and no read elsewhere sees one, so
/// "named by these two ops alone" may count in the region only: an inlined
/// body's temporaries are named again by the body's other copies.
fn region_mentions(
    bytecode: &[Op],
    regions: &[Region],
    n_regs: usize,
    entries: &[usize],
    catches: &[usize],
) -> Vec<Vec<u32>> {
    if regions.is_empty() || !local_mentions_enabled() {
        return Vec::new();
    }
    let Some((words, live)) = liveness(bytecode, n_regs, catches) else {
        return Vec::new();
    };
    let n = bytecode.len();
    let mut succ = Vec::with_capacity(2);
    regions
        .iter()
        .map(|r| {
            let mut out = vec![u32::MAX; n_regs];
            if r.end >= n {
                return out;
            }
            // The pcs where a value may flow in or out.
            let mut edge: Vec<usize> = vec![r.head];
            edge.extend(entries.iter().filter(|&&e| r.head <= e && e <= r.end));
            edge.extend(catches.iter().copied());
            for (pc, op) in bytecode.iter().enumerate().take(r.end + 1).skip(r.head) {
                successors(op, pc, &mut succ);
                edge.extend(succ.iter().filter(|&&t| t < r.head || t > r.end));
            }
            let mut counts = vec![0u32; n_regs];
            for op in &bytecode[r.head..=r.end] {
                for x in op_regs(op) {
                    if let Some(c) = counts.get_mut(x as usize) {
                        *c += 1;
                    }
                }
            }
            for (x, slot) in out.iter_mut().enumerate() {
                let (w, bit) = (x / 64, 1u64 << (x % 64));
                let flows = edge
                    .iter()
                    .any(|&q| q >= n || live[q * words + w] & bit != 0);
                if !flows {
                    *slot = counts[x];
                }
            }
            out
        })
        .collect()
}

/// Whether a compare's fused test drops the store of a boolean dead on both
/// of its ways by the body's liveness ([`NumGen::set_live`];
/// `KATAAN_JIT_FUSEDEAD=0`: only of one nothing else names). Read once.
fn fuse_dead_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FUSEDEAD").is_none_or(|v| v != "0"))
}

/// Whether "named by these ops alone" counts a register's mentions in its
/// region only ([`region_mentions`]): unless `KATAAN_JIT_LOCALMENT=0`. Read
/// once.
fn local_mentions_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LOCALMENT").is_none_or(|v| v != "0"))
}

/// Backward register liveness: the live-in set of every pc, as bitsets of
/// `words` words. A `catch` entry's live-in is live out of every op (any op
/// may throw to it). `None` if the table would be too large.
pub(super) fn liveness(ops: &[Op], n_regs: usize, catches: &[usize]) -> Option<(usize, Vec<u64>)> {
    let extra = EXTRA_USES.with(|e| e.borrow().clone());
    LiveMemo::get(ops, n_regs, catches, &extra, || {
        liveness_of(ops, n_regs, catches, &extra)
    })
}

/// A memo of [`liveness`] over the body one generic compile emits
/// (`JitFunction::compile_generic`), which asks the same question of it
/// from several of its analyses: open ([`LiveMemo::open`]) while that
/// compile borrows the body, so no other slice can sit at its address,
/// and answered by the body's address and length with the same register
/// count, catch entries and extra uses ([`EXTRA_USES`]). Unless
/// `KATAAN_JIT_LIVEMEMO=0`.
pub(crate) struct LiveMemo {
    _not_send: core::marker::PhantomData<*const ()>,
}

/// A [`LiveMemo`]'s answers: `(n_regs, catches, extra, answer)`.
type LiveAnswers = Vec<(usize, Vec<usize>, Vec<Vec<u16>>, Option<(usize, Vec<u64>)>)>;

std::thread_local! {
    /// The open [`LiveMemo`]: the body's address and length, and the
    /// answers so far.
    static LIVE_MEMO: core::cell::RefCell<Option<(usize, usize, LiveAnswers)>> =
        const { core::cell::RefCell::new(None) };
}

impl LiveMemo {
    /// Opens the memo for `body` until the result is dropped (one level:
    /// a compile inside another's, which no compile does, opens none).
    pub(crate) fn open(body: &[Op]) -> Option<Self> {
        if !live_memo_enabled() {
            return None;
        }
        LIVE_MEMO.with(|m| {
            let mut m = m.borrow_mut();
            if m.is_some() {
                return None;
            }
            *m = Some((body.as_ptr() as usize, body.len(), Vec::new()));
            Some(LiveMemo {
                _not_send: core::marker::PhantomData,
            })
        })
    }

    /// `compute()`'s answer for `ops`, from the memo when it is the open
    /// body's and this question was answered.
    fn get(
        ops: &[Op],
        n_regs: usize,
        catches: &[usize],
        extra: &[Vec<u16>],
        compute: impl FnOnce() -> Option<(usize, Vec<u64>)>,
    ) -> Option<(usize, Vec<u64>)> {
        let key = (ops.as_ptr() as usize, ops.len());
        let hit = LIVE_MEMO.with(|m| {
            let m = m.borrow();
            let (p, l, answers) = m.as_ref()?;
            if (*p, *l) != key {
                return None;
            }
            answers
                .iter()
                .find(|a| a.0 == n_regs && a.1 == catches && a.2 == extra)
                .map(|a| a.3.clone())
        });
        if let Some(h) = hit {
            return h;
        }
        let r = compute();
        LIVE_MEMO.with(|m| {
            if let Some((p, l, answers)) = m.borrow_mut().as_mut()
                && (*p, *l) == key
            {
                answers.push((n_regs, catches.to_vec(), extra.to_vec(), r.clone()));
            }
        });
        r
    }
}

impl Drop for LiveMemo {
    fn drop(&mut self) {
        LIVE_MEMO.with(|m| *m.borrow_mut() = None);
    }
}

/// Whether [`LiveMemo`] memoizes (unless `KATAAN_JIT_LIVEMEMO=0`). Read
/// once.
fn live_memo_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LIVEMEMO").is_none_or(|v| v != "0"))
}

/// [`liveness`] computed.
fn liveness_of(
    ops: &[Op],
    n_regs: usize,
    catches: &[usize],
    extra: &[Vec<u16>],
) -> Option<(usize, Vec<u64>)> {
    let n = ops.len();
    let words = n_regs.div_ceil(64);
    if n.saturating_mul(words).saturating_mul(64) > MAX_STATE * 8 {
        return None;
    }
    let mut live = vec![0u64; n * words];
    let mut defs = Vec::new();
    let mut uses = Vec::new();
    let mut succ = Vec::with_capacity(2);
    let mut out = vec![0u64; words];
    let mut catch_live = vec![0u64; words];
    loop {
        let mut changed = false;
        catch_live.fill(0);
        for &c in catches {
            if c < n {
                for w in 0..words {
                    catch_live[w] |= live[c * words + w];
                }
            }
        }
        for pc in (0..n).rev() {
            out.copy_from_slice(&catch_live);
            successors(&ops[pc], pc, &mut succ);
            for &t in &succ {
                if t < n {
                    for w in 0..words {
                        out[w] |= live[t * words + w];
                    }
                }
            }
            def_use(&ops[pc], &mut defs, &mut uses);
            for &d in &defs {
                if (d as usize) < n_regs {
                    out[d as usize / 64] &= !(1u64 << (d % 64));
                }
            }
            for &u in &uses {
                if (u as usize) < n_regs {
                    out[u as usize / 64] |= 1u64 << (u % 64);
                }
            }
            if let Some(x) = extra.get(pc) {
                for &u in x {
                    if (u as usize) < n_regs {
                        out[u as usize / 64] |= 1u64 << (u % 64);
                    }
                }
            }
            let row = &mut live[pc * words..(pc + 1) * words];
            if row != out.as_slice() {
                row.copy_from_slice(&out);
                changed = true;
            }
        }
        if !changed {
            return Some((words, live));
        }
    }
}

/// Picks the promoted loop regions of `ops` and allocates their SSE registers
/// (see the module docs).
#[cfg(test)]
fn plan_regions(
    ops: &[GenericOp],
    bytecode: &[Op],
    catches: &[usize],
    n_regs: usize,
) -> Vec<Region> {
    plan_regions_sa(ops, bytecode, catches, n_regs, &[], &[])
}

/// [`plan_regions`] with [`NumEnv::alloc_inline`] (`sa`) and
/// [`NumEnv::demote`].
fn plan_regions_sa(
    ops: &[GenericOp],
    bytecode: &[Op],
    catches: &[usize],
    n_regs: usize,
    sa: &[u8],
    demote_pcs: &[(usize, u16)],
) -> Vec<Region> {
    let n = ops.len();
    let branch_target = |op: &GenericOp| match *op {
        GenericOp::Jump { target } | GenericOp::JumpIfFalse { target, .. } => Some(target),
        GenericOp::PushHandler { target, .. } => Some(target),
        _ => None,
    };
    // The candidate loops.
    let mut cands: Vec<(usize, usize)> = Vec::new();
    for (end, op) in ops.iter().enumerate() {
        let GenericOp::Jump { target: head } = *op else {
            continue;
        };
        if head > end || cands.iter().any(|&(h, e)| h <= end && head <= e) {
            continue;
        }
        let body = head..=end;
        // Innermost and simple: every op emitted by this module, no other
        // backward branch inside, no catch entry inside — but in a leave
        // arm ([`iter_arms`]), whose ops only the plain copy runs, any op,
        // and the entry of a handler only the arm pushes.
        let leave = iter_arms(ops, bytecode, head, end);
        let arm_of = |pc: usize| leave.iter().find(|&&(_, f, e)| (f..e).contains(&pc));
        let caught = |c: usize| {
            arm_of(c).is_some_and(|&(_, f, e)| {
                ops.iter().enumerate().all(|(pc, o)| {
                    !matches!(o, GenericOp::PushHandler { target, .. } if *target == c)
                        || (f..e).contains(&pc)
                })
            })
        };
        let ok = body.clone().all(|pc| {
            (arm_of(pc).is_some() || region_op_ok(&ops[pc], &bytecode[pc], sa_at(sa, pc)))
                && (pc == end || branch_target(&ops[pc]).is_none_or(|t| t > pc))
        }) && !catches.iter().any(|&c| body.contains(&c) && !caught(c));
        if !ok && specalloc_log() {
            for pc in body.clone() {
                if arm_of(pc).is_none() && !region_op_ok(&ops[pc], &bytecode[pc], sa_at(sa, pc)) {
                    std::eprintln!(
                        "[specalloc] loop {head}..={end}: op {pc} not a region op: {:?} / {:?}",
                        ops[pc],
                        bytecode[pc]
                    );
                }
            }
        }
        // No branch from outside the region into its body (past the header).
        if ok
            && !ops.iter().enumerate().any(|(pc, o)| {
                !body.contains(&pc) && branch_target(o).is_some_and(|t| t > head && t <= end)
            })
        {
            cands.push((head, end));
        }
    }
    if cands.is_empty() {
        return Vec::new();
    }
    // Loop nests around them (each with the inner back-edges it contains).
    let cands = plan_nests(ops, bytecode, catches, cands, sa);
    let Some((words, live)) = liveness(bytecode, n_regs, catches) else {
        return Vec::new();
    };
    let is_live = |pc: usize, r: u16| {
        pc < n
            && (r as usize) < n_regs
            && live[pc * words + r as usize / 64] & (1u64 << (r % 64)) != 0
    };
    // Where a branch (or a `catch`) may land.
    let mut targets = vec![false; n + 1];
    for op in bytecode {
        if let Op::Jump { target } | Op::JumpIfFalse { target, .. } | Op::PushHandler { target, .. } =
            op
            && let Some(t) = targets.get_mut(*target)
        {
            *t = true;
        }
    }
    for &c in catches {
        if let Some(t) = targets.get_mut(c) {
            *t = true;
        }
    }
    let mut out = Vec::new();
    for (head, end, loops) in cands {
        // Per register named in the body: first / last mention, uses, written.
        let mut info: Vec<(u16, usize, usize, u32, bool)> = Vec::new();
        let mut exits: Vec<usize> = Vec::new();
        for pc in head..=end {
            for r in op_regs(&bytecode[pc]) {
                if (r as usize) >= n_regs {
                    continue;
                }
                match info.iter_mut().find(|x| x.0 == r) {
                    Some(x) => {
                        x.2 = pc;
                        x.3 += 1;
                    }
                    None => info.push((r, pc, pc, 1, false)),
                }
            }
            if let Some(d) = written_reg(&bytecode[pc])
                && let Some(x) = info.iter_mut().find(|x| x.0 == d)
            {
                x.4 = true;
            }
            // A generic op's fast path may leave its result in the SSE
            // register only (`NumGen::result_xmm`).
            if generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc)) {
                let (mut d, mut u) = (Vec::new(), Vec::new());
                def_use(&bytecode[pc], &mut d, &mut u);
                for r in d {
                    if let Some(x) = info.iter_mut().find(|x| x.0 == r) {
                        x.4 = true;
                    }
                }
            }
            if let Some(t) = branch_target(&ops[pc])
                && (t < head || t > end)
            {
                exits.push(t);
            }
        }
        if info.is_empty() {
            continue;
        }
        // A reused value's register lives on to the read that copies it.
        let reuse = plan_reuse(ops, bytecode, head, end);
        for &(pc, src) in &reuse {
            if let Some(x) = info.iter_mut().find(|x| x.0 == src) {
                x.2 = x.2.max(pc);
                x.3 += 1;
            }
        }
        // The registers the generic emitter's ops read stay in the register
        // file (see `generic_region_op`).
        let generic0 =
            (head..=end).any(|pc| generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc)));
        // A loop whose only generic ops are element and `.length` reads may
        // have an integer version (`int32::elems`), which shadows the slots
        // (so no SSE register is handed on); when it has none, its double
        // registers are allocated again with the hand-ons.
        let elem_cand = generic0
            && loops.is_empty()
            && (head..=end).all(|pc| match (&ops[pc], &bytecode[pc]) {
                (GenericOp::GetElem { .. }, Op::GetKey { obj, key, .. }) => obj != key,
                (GenericOp::ArrayLen { .. }, _) => true,
                (op, bc) => !generic_region_op(op, bc, sa_at(sa, pc)),
            });
        // A loop whose generic ops outside its guard diamonds' fallback
        // arms are all ones the integer version of a speculative region
        // runs (`spec_int_op`) may have one (`NumGen::emit_spec_int_op`).
        let arms = cold_arms(ops, bytecode, head, end);
        let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
        // The loops' invariant prefixes (for a speculative integer version:
        // `licm_live` spans their registers' intervals over their loops).
        let licm = if licm_enabled() {
            let mut all = alloc::vec![(head, end)];
            all.extend(loops.iter().copied());
            plan_licm(
                bytecode,
                &all,
                &arms,
                &|pc| targets.get(pc).copied().unwrap_or(true),
                &is_live,
            )
        } else {
            Vec::new()
        };
        let licm_live = |pc: usize, r: u16| {
            is_live(pc, r)
                || licm
                    .iter()
                    .any(|l| l.head <= pc && pc <= l.end && l.regs.contains(&r))
        };
        let spec_int_cand = generic0
            && (loops.is_empty() || nestint_enabled())
            && (head..=end).all(|pc| {
                in_arm(pc)
                    || !generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc))
                    || spec_int_op(&ops[pc], &bytecode[pc], sa_at(sa, pc))
                    || throw_tail(ops, bytecode, pc)
            })
            // (Nor a loop with an inlined `new` or `super(…)`: its fresh
            // adds take their values from the register file, which an
            // integer version would store each one to first, as a double,
            // and they make their adds one by one there.)
            && !(head..=end).any(|pc| {
                matches!(ops[pc], GenericOp::InlineGuard { call, .. }
                    if matches!(ops.get(call as usize), Some(GenericOp::Construct { .. }))
                        || sa_at(sa, call as usize) & SA_CALL != 0)
            });
        if specalloc_log() && generic0 && !spec_int_cand {
            for pc in head..=end {
                if !in_arm(pc)
                    && generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc))
                    && !spec_int_op(&ops[pc], &bytecode[pc], sa_at(sa, pc))
                {
                    std::eprintln!("[int32] {head}..={end}: no spec int: op {pc} {:?}", ops[pc]);
                }
            }
        }
        let mut generic = false;
        let mut pinned: Vec<u16> = Vec::new();
        // (A leave arm's ops run only in the plain copy, ordinary generic
        // code on the register file, which the leave there flushes the
        // promoted registers to: they pin nothing. A swap's temporaries,
        // which only its arm's array reads, stay promoted.)
        let leave = iter_arms(ops, bytecode, head, end);
        let in_leave = |pc: usize| leave.iter().any(|&(_, f, e)| (f..e).contains(&pc));
        {
            let (mut d, mut u) = (Vec::new(), Vec::new());
            for pc in head..=end {
                if generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc)) {
                    generic = true;
                    if in_leave(pc) {
                        continue;
                    }
                    def_use(&bytecode[pc], &mut d, &mut u);
                    // An element read's index may stay promoted: the
                    // emitter reads it from its SSE register
                    // (`NumGen::index_from_xmm`).
                    // So may a property store's value, an element store's
                    // index and value, and an inline `Math.f(x)`'s argument
                    // (`NumGen::operand_xmm`).
                    let free = match (&ops[pc], &bytecode[pc]) {
                        (_, Op::GetKey { obj, key, .. }) if key != obj => [Some(*key), None],
                        // `!x`: from its SSE register when it branches on a
                        // Number (`NumGen::not_test`), from its int register
                        // in an integer version; else the generic code reads
                        // it from the register file, where it is stored
                        // first (`NumGen::operand_xmm`).
                        (GenericOp::Not { .. }, Op::Not { dst, a }) if a != dst => [Some(*a), None],
                        // (A compiled `for-in`'s key read: its index from
                        // where the region keeps it, `forin::Idx`.)
                        (GenericOp::ArrGet { .. }, Op::GetElem { arr, index, .. })
                            if sa_at(sa, pc) & SA_FORIN != 0 && index != arr =>
                        {
                            [Some(*index), None]
                        }
                        (
                            GenericOp::SetProp { .. },
                            Op::SetProp { obj, src, .. } | Op::SetPropStrict { obj, src, .. },
                        ) if src != obj => [Some(*src), None],
                        (
                            GenericOp::SetElem { .. },
                            Op::SetKey { obj, key, src } | Op::SetKeyStrict { obj, key, src },
                        ) => [
                            Some(*key).filter(|k| k != obj),
                            Some(*src).filter(|v| v != obj),
                        ],
                        // (`Math.imul(a, b)`'s, which the integer version
                        // computes itself, `NumGen::emit_int_math`.)
                        (GenericOp::CallMethod { .. }, Op::CallMethod { recv, args, .. })
                            if spec_int_cand
                                && int_math_op(&bytecode[pc]).is_some()
                                && !args.contains(recv) =>
                        {
                            [Some(args[0]), Some(args[1])]
                        }
                        (
                            GenericOp::CallWithMethod { .. },
                            Op::CallWithMethod {
                                recv, callee, args, ..
                            },
                        ) if spec_int_cand
                            && int_math_op(&bytecode[pc]).is_some()
                            && !args.contains(recv)
                            && !args.contains(callee) =>
                        {
                            [Some(args[0]), Some(args[1])]
                        }
                        (GenericOp::CallMethod { .. }, Op::CallMethod { recv, args, .. })
                            if args.len() == 1
                                && args[0] != *recv
                                && super::inline_math(&bytecode[pc])
                                    .is_some_and(|(_, f)| f.float_like()) =>
                        {
                            [Some(args[0]), None]
                        }
                        _ => [None, None],
                    };
                    // An inlined call's guard does not read its arguments
                    // (only its activation's materialization does, from the
                    // register file, where the guard first stores the
                    // promoted ones: `NumGen::guard_args`).
                    // Nor does the call op a guard's miss reaches (the
                    // guard's `call`, whose arguments are the guard's: the
                    // miss jumps straight there, the arguments stored).
                    let guard = match &bytecode[pc] {
                        g @ Op::InlineGuard { .. } => Some(g),
                        _ => bytecode[head..=end]
                            .iter()
                            .find(|g| matches!(g, Op::InlineGuard { call, .. } if *call == pc)),
                    };
                    let (guard_args, callee): (&[u16], _) = match guard {
                        Some(Op::InlineGuard { args, callee, .. }) => (args, Some(*callee)),
                        _ => (&[], None),
                    };
                    // A primitives test reads none of a Number's bits: a
                    // register known a Number is no test at all, any other
                    // is stored first (`jit::GenericOp::PlainPrims`'s
                    // emitter, through `NumGen::operand_xmm`).
                    let plain = matches!(bytecode[pc], Op::PlainPrims { .. });
                    pinned.extend(u.iter().copied().filter(|&r| {
                        !plain
                            && !free.contains(&Some(r))
                            && (Some(r) == callee || !guard_args.contains(&r))
                    }));
                }
            }
        }
        info.retain(|x| !pinned.contains(&x.0));
        // In a generic region, only the registers some numeric op names
        // ([`numeric_op`]) are worth an SSE register. Any other is an
        // object, a key or a flag that only the generic emitter's GPR code
        // reads; an SSE register would put a GPR <-> SSE transfer (several
        // cycles each way, and a register-file store of one domain that
        // a load of the other cannot take forwarded) on its every use,
        // while the register file in memory costs a store and a load the
        // processor forwards for free.
        // (A speculative region's integer version may also keep the others
        // as int registers, whose double-version location is then the
        // register file: an element op's index, a counter copied into a
        // `var`, read only by GPR code.)
        let info_int = info.clone();
        if generic {
            let mut numeric: Vec<u16> = Vec::new();
            for pc in head..=end {
                if numeric_op(&ops[pc], &bytecode[pc]) {
                    numeric.extend(op_regs(&bytecode[pc]));
                }
            }
            // So is a carried field's read's result, a copy of the stored
            // SSE register ([`plan_carried_fields`]).
            if loops.is_empty() && fcarry_enabled() {
                let carried_pre = |r: u16| {
                    is_live(head, r)
                        || exits.iter().any(|&t| is_live(t, r))
                        || catches.iter().any(|&c| is_live(c, r))
                };
                let pre = plan_carried_fields(
                    ops,
                    bytecode,
                    (head, end),
                    &arms,
                    &|r| numeric.contains(&r),
                    &carried_pre,
                );
                for f in pre {
                    if let Op::GetProp { dst, .. } = bytecode[f.read] {
                        numeric.push(dst);
                    }
                }
            }
            info.retain(|x| numeric.contains(&x.0));
        }
        // (Those an int register only when some int op reads them.)
        let extra_int: Vec<u16> = info_int
            .iter()
            .map(|x| x.0)
            .filter(|&r| !info.iter().any(|x| x.0 == r))
            .collect();
        // In a nest, a register live into an inner loop's header holds its
        // value around that loop's back-edge too: its interval covers the
        // whole inner loop (to a fixpoint, for loops nested deeper).
        let mut grown = !loops.is_empty();
        while grown {
            grown = false;
            for x in &mut info {
                for &(h, e) in &loops {
                    if is_live(h, x.0) && (x.1 > h || x.2 < e) {
                        x.1 = x.1.min(h);
                        x.2 = x.2.max(e);
                        grown = true;
                    }
                }
            }
        }
        // Loop-carried: live into the header, at an exit, or at a catch entry.
        let carried_r = |r: u16| {
            is_live(head, r)
                || exits.iter().any(|&t| is_live(t, r))
                || catches.iter().any(|&c| is_live(c, r))
        };
        let mut carried: Vec<&(u16, usize, usize, u32, bool)> =
            info.iter().filter(|x| carried_r(x.0)).collect();
        carried.sort_by(|p, q| q.3.cmp(&p.3).then(p.0.cmp(&q.0)));
        // The carried bindings' registers (a loop that may get a speculative
        // version, whose integer version, if any, keeps them in step: its
        // entry loads them and its plan has them carried; an `elems`
        // version goes with no speculative one, `plan_spec`). A call in a
        // guard diamond's fallback arm only ever runs in the plain copy.
        let gcarry = if generic
            && !(head..=end).any(|pc| {
                !in_arm(pc)
                    && region_call_in(&ops[pc], &bytecode[pc], sa_at(sa, pc), !loops.is_empty())
                    && !throw_tail(ops, bytecode, pc)
            }) {
            let target = |q: usize| {
                ops.iter()
                    .any(|o| matches!(branch_target(o), Some(t) if t == q))
            };
            plan_carried_globals(
                bytecode,
                (head, end),
                &|r| info.iter().any(|x| x.0 == r),
                &carried_r,
                &target,
            )
        } else {
            Vec::new()
        };
        // The carried fields' registers (a loop that may get a speculative
        // version: `NumGen::new` keeps only those of one that has).
        let fcarry: Vec<FCarry> = if generic && loops.is_empty() && fcarry_enabled() {
            plan_carried_fields(
                ops,
                bytecode,
                (head, end),
                &arms,
                &|r| info.iter().any(|x| x.0 == r),
                &carried_r,
            )
        } else {
            Vec::new()
        };
        let gproof: Vec<GProof> = if generic && loops.is_empty() && gproof_enabled() {
            plan_run_proofs(ops, bytecode, (head, end), &arms, &carried_r)
        } else {
            Vec::new()
        };
        let pproof: Vec<PProof> = if generic && loops.is_empty() && pproof_enabled() {
            plan_site_proofs(ops, bytecode, (head, end), &arms, &carried_r)
        } else {
            Vec::new()
        };
        let iproof: Vec<IProof> = if generic && loops.is_empty() && iproof_enabled() {
            plan_op_proofs(ops, bytecode, (head, end), &arms)
        } else {
            Vec::new()
        };
        let aproof: Vec<AProof> = if generic && loops.is_empty() && aproof_enabled() {
            plan_answer_proofs(ops, bytecode, (head, end), &arms, &carried_r)
        } else {
            Vec::new()
        };
        let quiet = generic
            && loops.is_empty()
            && (head..=end).all(|q| in_arm(q) || shape_quiet(ops, bytecode, sa_at(sa, q), q));
        let ghoist: Vec<usize> = if generic && ghoist_enabled() {
            plan_hoisted_globals(ops, bytecode, (head, end), &arms, &carried_r, &gcarry)
        } else {
            Vec::new()
        };
        let in_gcarry =
            |r: u16| gcarry.iter().any(|g| g.1 == r) || fcarry.iter().any(|f| f.src == r);
        carried.extend(info.iter().filter(|x| in_gcarry(x.0)));
        carried.sort_by(|p, q| q.3.cmp(&p.3).then(p.0.cmp(&q.0)));
        // Body temporaries, by the start of their live intervals.
        let mut temps: Vec<&(u16, usize, usize, u32, bool)> = info
            .iter()
            .filter(|x| !carried_r(x.0) && !in_gcarry(x.0))
            .collect();
        temps.sort_by(|p, q| p.1.cmp(&q.1).then(p.0.cmp(&q.0)));
        // One linear scan: the loop-carried registers first (their interval
        // the whole region), then the temporaries. When the registers run
        // out in a generic region, the interval that loses one is the one
        // whose register buys the least (`spill_weight`): an operand that
        // is only read, once an iteration of a long interval (an outer
        // value an inner loop reads), costs one load from the register file
        // where it stays, while a temporary of the inner loop's arithmetic
        // left in memory puts a store and a reload on its dependency chain.
        let weights = spill_weights(bytecode, head, end, &loops, &reuse);
        let weight = |r: u16| weights.iter().find(|x| x.0 == r).map_or(0, |x| x.1);
        let mut no_reuse = elem_cand || spec_int_cand;
        // (A speculative region's integer version, planned over slots
        // without hand-ons, and its int registers: the slots are then
        // allocated again with the hand-ons between two registers neither
        // of which is one, whose SSE registers no shadow writes.)
        let mut kept: Option<(int32::IntPlan, Vec<u16>)> = None;
        let (slots, int, spec_int, alt_int) = 'alloc: loop {
            let may_reuse = |a: u16, b: u16| {
                !no_reuse
                    || kept
                        .as_ref()
                        .is_some_and(|k| !k.1.contains(&a) && !k.1.contains(&b))
            };
            let mut slots: Vec<Slot> = Vec::new();
            let mut free: Vec<u8> = (FIRST_XMM..FIRST_XMM + MAX_PROMOTED as u8).rev().collect();
            // (interval end, xmm, register, interval start, carried)
            let mut active: Vec<(usize, u8, u16, usize, bool)> = Vec::new();
            let ordered = carried
                .iter()
                .map(|x| (*x, true))
                .chain(temps.iter().map(|x| (*x, false)));
            for (x, is_carried) in ordered {
                let (start, stop) = if is_carried { (head, end) } else { (x.1, x.2) };
                active.retain(|&(e, xmm, ..)| {
                    if e < start {
                        free.push(xmm);
                        false
                    } else {
                        true
                    }
                });
                // An arithmetic op (`float_bin`'s) whose result only the `Move`
                // right after it reads, into the op's first operand (or,
                // commuting, its second), `s = s + t`: the result takes that
                // operand's SSE register, which holds no value the region
                // needs from the op's operand read to the move's write (two
                // adjacent ops, no branch landing on the move). The op then
                // computes in place, its slow paths as for the hand-on below,
                // and the move emits nothing. Its slot is not active: the
                // operand's keeps the register.
                if generic
                    && !is_carried
                    && fold_float_enabled()
                    && x.2 == x.1 + 1
                    && let Op::Move { dst: m, src } = bytecode[x.2]
                    && src == x.0
                    && m != x.0
                    && let Some((p, q, commutes)) = float_bin_operands(&ops[x.1], x.0)
                    && (p == m || (commutes && q == m))
                    && may_reuse(m, x.0)
                    && !ops
                        .iter()
                        .any(|o| matches!(branch_target(o), Some(t) if t == x.2))
                    && let Some(&(_, xm, ..)) = active
                        .iter()
                        .find(|&&(e, _, r, s0, _)| r == m && s0 <= x.1 && e >= x.2)
                {
                    slots.push(Slot {
                        reg: x.0,
                        xmm: xm,
                        start,
                        end: stop,
                        carried: false,
                        dirty: x.4,
                    });
                    continue;
                }
                // A `Move` that ends its source's interval hands the source's
                // SSE register to its destination (the move then emits nothing).
                // Generic regions only (no integer version shadows the slots).
                let mut reuse = None;
                if generic
                    && !is_carried
                    && let Op::Move { dst, src } = bytecode[x.1]
                    && dst == x.0
                    && may_reuse(dst, src)
                    && let Some(i) = active
                        .iter()
                        .position(|&(e, _, r, ..)| r == src && e == x.1)
                {
                    reuse = Some(active.remove(i).1);
                }
                // Likewise an arithmetic op (`float_bin`'s) whose first operand
                // (or, commuting, second) ends there: the result is computed in
                // place, with no copy. Every slow path of the op leaves before
                // the result is written (a stub that resumes reloads the result
                // last, `NumGen::reload`), so the operand's value is intact
                // wherever one stores it.
                if generic
                    && !is_carried
                    && reuse.is_none()
                    && let Some((p, q, commutes)) = float_bin_operands(&ops[x.1], x.0)
                {
                    let ends = |r: u16| {
                        active.iter().position(|&(e, _, ar, ..)| {
                            ar == r && e == x.1 && r != x.0 && may_reuse(r, x.0)
                        })
                    };
                    if let Some(i) = ends(p).or_else(|| if commutes { ends(q) } else { None }) {
                        reuse = Some(active.remove(i).1);
                    }
                }
                let xmm = match (reuse, free.pop()) {
                    (Some(m), f) => {
                        free.extend(f);
                        m
                    }
                    (None, Some(m)) => m,
                    // Out of registers: in a generic region the active interval
                    // whose register buys the least gives it up, unless that is
                    // this one (an interval only ever holds one register, from
                    // its start to its end, so the loser stays in memory).
                    (None, None) if generic => {
                        let w = |r: u16, a: usize, b: usize| {
                            weight(r).saturating_mul(1024) / (b.saturating_sub(a) as u64 + 1)
                        };
                        let mine = w(x.0, start, stop);
                        let victim = active
                            .iter()
                            .enumerate()
                            .map(|(i, &(e, _, r, s0, _))| (w(r, s0, e), core::cmp::Reverse(e), i))
                            .min();
                        match victim {
                            Some((vw, core::cmp::Reverse(ve), i))
                                if vw < mine || (vw == mine && ve > stop) =>
                            {
                                let (_, m, vr, vs, _) = active.remove(i);
                                slots.retain(|s| !(s.reg == vr && s.start == vs));
                                m
                            }
                            _ => continue,
                        }
                    }
                    (None, None) => continue,
                };
                active.push((stop, xmm, x.0, start, is_carried));
                slots.push(Slot {
                    reg: x.0,
                    xmm,
                    start,
                    end: stop,
                    carried: is_carried,
                    dirty: x.4,
                });
            }
            let dbl_xmm: Vec<u8> = slots.iter().map(|s| s.xmm).collect();
            // The integer version covers numeric ops, and element and `.length`
            // reads.
            // (A loop of element reads may have both: the speculative
            // region's, else, without a speculative version, `elems`'.)
            // (A speculative region's integer version has the carried
            // bindings' registers carried as well: its entry loads them from
            // the bindings, `NumGen::spec_int_entry`.)
            // (Not the carried fields': their registers need not hold the
            // field on entry, `FCarry::flag`.)
            let carried_spec = |r: u16| carried_r(r) || gcarry.iter().any(|g| g.1 == r);
            // (The results an earlier body's integer version found no
            // int32: `int32::plan`'s `demote`.)
            let demote: Vec<u16> = demote_pcs
                .iter()
                .filter(|&&(pc, _)| head <= pc && pc <= end)
                .map(|&(_, r)| r)
                .collect();
            let plan = |elems: bool, spec: bool| {
                int32::plan(
                    bytecode,
                    head,
                    end,
                    if spec { &info_int } else { &info },
                    if spec {
                        &carried_spec as &dyn Fn(u16) -> bool
                    } else {
                        &carried_r
                    },
                    n_regs,
                    &dbl_xmm,
                    elems,
                    spec.then_some(&arms[..]),
                    if spec {
                        &licm_live as &dyn Fn(usize, u16) -> bool
                    } else {
                        &is_live
                    },
                    if spec { &gcarry[..] } else { &[] },
                    if spec { &extra_int[..] } else { &[] },
                    &demote,
                    &loops,
                )
            };
            let (sp, el) = if generic && !elem_cand && !(spec_int_cand && no_reuse) {
                (None, None)
            } else {
                (
                    if spec_int_cand && no_reuse && kept.is_none() {
                        plan(false, true)
                    } else {
                        None
                    },
                    if elem_cand || !generic {
                        plan(elem_cand, false)
                    } else {
                        None
                    },
                )
            };
            if let Some((p, _)) = kept.take() {
                break (slots, Some(p), true, None);
            }
            if no_reuse && sp.is_none() && el.is_none() {
                no_reuse = false;
                continue 'alloc;
            }
            if let (Some(p), None) = (&sp, &el)
                && generic
            {
                let ints = p.regs();
                kept = sp.map(|p| (p, ints));
                continue 'alloc;
            }
            break match sp {
                Some(p) => (slots, Some(p), true, el),
                None => (slots, el, false, None),
            };
        };
        let live_head = if generic {
            (0..n_regs as u16).filter(|&r| is_live(head, r)).collect()
        } else {
            Vec::new()
        };
        let live_inner = if generic || !loops.is_empty() {
            loops
                .iter()
                .map(|&(h, _)| (h, (0..n_regs as u16).filter(|&r| is_live(h, r)).collect()))
                .collect()
        } else {
            Vec::new()
        };
        // A body that branches inside itself records its liveness
        // (`Region::defined`).
        let branchy =
            (head..end).any(|pc| branch_target(&ops[pc]).is_some_and(|t| t > head && t <= end));
        let live_rows = if branchy && generic {
            live[head * words..(end + 1) * words].to_vec()
        } else {
            Vec::new()
        };
        out.push(Region {
            leave_arms: iter_arms(ops, bytecode, head, end),
            iter_hoist: false,
            live: live_rows,
            live_words: if branchy && generic { words } else { 0 },
            spec_int,
            alt_int,
            arms,
            head,
            end,
            slots,
            inner: None,
            int,
            generic,
            live_head,
            spec: None,
            reuse,
            loops,
            live_inner,
            defer: DeferPlan::default(),
            views: Vec::new(),
            aviews: Vec::new(),
            cold: Vec::new(),
            gcarry,
            fcarry,
            gproof,
            pproof,
            iproof,
            aproof,
            roc_entry: Vec::new(),
            quiet,
            ghoist,
            num_reads: Vec::new(),
            licm,
            fills: Vec::new(),
        });
    }
    out
}

/// Whether an arithmetic result only moved into its operand by the next op
/// (`s = s + t`) takes that operand's SSE register (`plan_regions`): unless
/// `KATAAN_JIT_FFOLD=0`. Read once.
fn fold_float_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FFOLD").is_none_or(|v| v != "0"))
}

/// Whether a region's arithmetic takes a constant only it reads as its
/// memory operand, its `LoadConst` emitting nothing
/// (`NumGen::const_float_folded`): unless `KATAAN_JIT_CONSTMEM=0`. Read once.
fn const_mem_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_CONSTMEM").is_none_or(|v| v != "0"))
}

/// Whether speculative integer versions run their loops' invariant
/// prefixes once per entry ([`plan_licm`]) and fill their inner loops' rows
/// at their entries ([`Region::fills`]): unless `KATAAN_JIT_LICM=0`. Read
/// once per process.
fn licm_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LICM").is_none_or(|v| v != "0"))
}

/// Whether a speculative region with an integer version proves its
/// `Math.f(x)` calls at its entries too ([`NumGen::plan_math_proofs`]; the
/// integer version's entry, `spec_int_entry`, runs the same checks as the
/// double version's): unless `KATAAN_JIT_INTMATH=0`. Read once.
fn int_math_proof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INTMATH").is_none_or(|v| v != "0"))
}

/// Whether the invariant prefixes ([`plan_licm`]) of loops that have loops
/// inside them are run once per entry too: unless `KATAAN_JIT_OUTERLICM=0`.
/// Read once.
fn outer_licm_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_OUTERLICM").is_none_or(|v| v != "0"))
}

/// Whether the row fills ([`Region::fills`]) are made (with
/// [`licm_enabled`]): unless `KATAAN_JIT_ROWFILL=0`. Read once.
fn rowfill_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ROWFILL").is_none_or(|v| v != "0"))
}

/// `KATAAN_JIT_LICM=log`: report the invariant prefixes and row fills kept.
fn licm_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LICM").is_some_and(|v| v == "log"))
}

/// Whether a call-free nest of loops of numeric ops alone (no generic op)
/// is one region ([`plan_nests`]): unless `KATAAN_JIT_NUMNEST=0`. Read once
/// per process.
fn numnest_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_NUMNEST").is_none_or(|v| v != "0"))
}

/// Whether a speculative loop nest may have an integer version
/// (`int32::plan` over the whole nest): unless `KATAAN_JIT_NESTINT=0`.
/// Read once per process.
fn nestint_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_NESTINT").is_none_or(|v| v != "0"))
}

/// Whether entry-hoisted global reads ([`plan_hoisted_globals`]) are
/// planned: unless `KATAAN_JIT_GHOIST=0`. Read once per process.
fn ghoist_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GHOIST").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_GHOIST=log`: report each entry-hoisted read kept.
fn ghoist_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GHOIST").is_some_and(|v| v == "log"))
}

/// A loop's **entry-hoisted global reads**. A top-level loop reads the
/// bindings it uses (`const o = …; for (…) o[k] …`) every iteration. In a
/// speculative version's fast version no Rust code runs, so a binding
/// changes only by the region's own stores of it: a global object's own
/// data property (a `var`'s binding) is never stored in place by compiled
/// code (its flags byte has `JIT_FLAG_GLOBAL`, one of the
/// `props::FLAGS_NO_INLINE_STORE` bits every in-place property or element
/// store tests), and a declarative binding is no object's. With no store
/// of the name in the loop, a read finds the same value every iteration of
/// a run. And a register
/// that only that read writes in the loop, and that is dead where the loop
/// is entered and left (so the iteration's ops before the read never look
/// at it), holds that value from the run's entry on just as well: the read
/// is left out of the fast version, and every entry into it loads the
/// register from the binding instead (after validating the binding
/// addresses, `NumGen::spec_globals_ready`, as for the hoisted views). The
/// plain copy reads the binding op by op.
///
/// A candidate: a `LoadGlobal` outside the fallback arms (`arms`) of a
/// loop (or nest: an inner header's entry from the plain copy loads the
/// registers too), of a binding the loop never stores (by name, nor a carried one,
/// `gcarry`), its register written by no other op of the loop
/// ([`defs_in`]) and not one of `carried_r`.
/// `NumGen::new` keeps those whose register its versions keep in the
/// register file.
fn plan_hoisted_globals(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
    carried_r: &dyn Fn(u16) -> bool,
    gcarry: &[(alloc::string::String, u16, usize)],
) -> Vec<usize> {
    let mut out = Vec::new();
    if end >= ops.len() || end >= bytecode.len() || head >= end {
        return out;
    }
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for pc in head..=end {
        if in_arm(pc) {
            continue;
        }
        let Op::LoadGlobal { dst, name, .. } = &bytecode[pc] else {
            continue;
        };
        if name.starts_with('\u{1}') || gcarry.iter().any(|g| &g.0 == name) || carried_r(*dst) {
            continue;
        }
        let stored = (head..=end).any(|q| match &bytecode[q] {
            Op::StoreGlobal { name: n, .. } | Op::InitGlobal { name: n, .. } => n == name,
            _ => false,
        });
        if stored || defs_in(bytecode, (head, end), *dst, &mut d, &mut u) != [pc] {
            continue;
        }
        out.push(pc);
    }
    out
}

/// A loop's **carried bindings**. A top-level `s += x` loads the binding and
/// stores it back every iteration, and a store-to-load forward of an SSE value
/// (about 9 cycles on a current core) puts a memory round trip on the value's
/// dependency chain each time, which is what bounds such a loop. In a
/// speculative version's fast version only the region's own stores can change
/// a binding (no Rust code runs there, `NumGen::spec_global`), so a read of the
/// binding is the value its one store last stored, or what the entry read: the
/// stored register stays in its SSE register around the back-edge, and the
/// read is a copy of it. The store still happens, so every way out finds the
/// binding right; every way in loads the register from the binding first.
///
/// A candidate: one `StoreGlobal` of the name in the region, and a read of it,
/// whose source register holds nothing else there. It is dead at the header and
/// at the exits (the register's frame slot is free for the entry's value), is
/// written by one op, a modelled one, and between that write and the store
/// control runs straight with no read of the binding, so that everywhere a read
/// can be, the register equals the binding.
fn plan_carried_globals(
    bytecode: &[Op],
    (head, end): (usize, usize),
    in_info: &dyn Fn(u16) -> bool,
    carried_r: &dyn Fn(u16) -> bool,
    is_target: &dyn Fn(usize) -> bool,
) -> Vec<(alloc::string::String, u16, usize)> {
    let mut out: Vec<(alloc::string::String, u16, usize)> = Vec::new();
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for pc in head..=end {
        let Op::StoreGlobal { name, src, .. } = &bytecode[pc] else {
            continue;
        };
        let named = |o: &Op| match o {
            Op::LoadGlobal { name: n, .. } | Op::StoreGlobal { name: n, .. } => n == name,
            _ => false,
        };
        // The last store carries the binding. Earlier ones are allowed when
        // every path through the first goes on, straight, to this one (no
        // join between them), and every read of the binding comes before
        // the first (so before this store's source is written, below): an
        // iteration that stores at all ends with this store's value, and a
        // read finds the iteration's starting value. (`gforward` turns the
        // reads after a store of the same straight run into copies.)
        let stores: Vec<usize> = (head..=end)
            .filter(|&q| matches!(bytecode[q], Op::StoreGlobal { .. }) && named(&bytecode[q]))
            .collect();
        if stores.last() != Some(&pc) {
            continue;
        }
        let first = stores[0];
        let read = (head..=end)
            .find(|&q| matches!(bytecode[q], Op::LoadGlobal { .. }) && named(&bytecode[q]));
        let Some(read) = read else { continue };
        if !in_info(*src) || carried_r(*src) {
            continue;
        }
        if stores.len() > 1
            && ((first + 1..=pc).any(is_target)
                || (first..=end)
                    .any(|q| matches!(bytecode[q], Op::LoadGlobal { .. }) && named(&bytecode[q])))
        {
            continue;
        }
        // Its one write.
        let mut writes = Vec::new();
        let mut modelled = true;
        for (q, o) in bytecode.iter().enumerate().take(end + 1).skip(head) {
            def_use(o, &mut d, &mut u);
            let names = op_regs(o).contains(src);
            if d.contains(src) {
                writes.push(q);
            } else if names && !u.contains(src) {
                modelled = false;
            }
        }
        let &[w] = writes.as_slice() else { continue };
        if !modelled
            || w >= pc
            || (w + 1..=pc).any(|q| is_target(q) || (q < pc && named(&bytecode[q])))
        {
            continue;
        }
        out.push((name.clone(), *src, read));
    }
    out
}

/// Whether a speculative region's fast versions check invariant receivers
/// once, on entry ([`roc_entry_regs`]): unless `KATAAN_JIT_ROCENTRY=0`.
/// Read once per process.
fn roc_entry_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_ROCENTRY").is_none_or(|v| v != "0"))
}

/// A speculative region's **entry-checked receivers**: the registers of
/// its `RequireObjectCoercible` ops (a method call's or a property read's
/// receiver test, one per call: `a.dot(b)` inlined tests `a` again for
/// each `this.getX()` inside) outside its fast versions' fallback arms
/// that no op of the region outside those arms writes ([`defs_exact`]).
/// Such a register holds one value for a whole run of a fast version
/// (whose arms leave for the plain copy), so the test passes everywhere
/// once it passes on entry, where the register file is current (nothing
/// promoted yet): the fast versions test it there, running the plain copy
/// instead when it fails (whose own tests then throw in order), and emit
/// nothing for the ops.
fn roc_entry_regs(bytecode: &[Op], r: &Region, n_regs: usize) -> Vec<u16> {
    let in_arm = |pc: usize| r.cold.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let body = r.head..=r.end.min(bytecode.len().saturating_sub(1));
    let mut out: Vec<u16> = Vec::new();
    for pc in body.clone() {
        if let Op::RequireObjectCoercible { src, .. } = bytecode[pc]
            && !in_arm(pc)
            && (src as usize) < n_regs
            && !out.contains(&src)
        {
            out.push(src);
        }
    }
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for pc in body {
        if in_arm(pc) {
            continue;
        }
        defs_exact(&bytecode[pc], &mut d, &mut u);
        out.retain(|x| !d.contains(x));
    }
    out
}

/// Whether run-proved guards ([`plan_run_proofs`]) are planned: unless
/// `KATAAN_JIT_GPROOF=0`. Read once per process.
fn gproof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GPROOF").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_GPROOF=log`: report each run-proved guard kept.
fn gproof_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GPROOF").is_some_and(|v| v == "log"))
}

/// A loop's **run-proved guards**. An inlined getter, setter or method in a
/// loop is guarded every iteration: the receiver value its proof recorded
/// (`call_seq::MethodProof`), its flags and layout, the holder's value:
/// about a dozen memory operations each, which on a short body are the
/// loop's bound. In a speculative version's fast version no Rust code runs,
/// so what only Rust code changes (a binding, an accessor, a prototype, an
/// object's flags, the heap, the limits) holds from one iteration to the
/// next; compiled code there changes only the properties its stores name.
/// So once a guard on a receiver that is the same in every run of the fast
/// version has hit, while the loop stores no property of the guard's key
/// the same lookup finds the same callee: the guard's later runs, until the
/// fast version is entered again (which empties its slot), copy the callee
/// value it found.
///
/// A candidate: a monomorphic guard with no captures, outside the fallback
/// arms (`arms`), of a diamond, of a property read, write or method call
/// whose receiver is a register the loop never writes or whose writes all
/// load the same global binding, which the loop never stores; in a loop
/// whose control runs straight but for the diamonds and exits, and whose
/// ops outside the arms all run no Rust code and store no property of the
/// guard's key ([`stores_no_key`]).
///
/// `NumGen::new` keeps those of regions that got a speculative version
/// whose fast version leaves out these very arms.
fn plan_run_proofs(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
    carried_r: &dyn Fn(u16) -> bool,
) -> Vec<GProof> {
    let mut out = Vec::new();
    if end >= ops.len() || end >= bytecode.len() || head >= end {
        return out;
    }
    // (A plain call's guard needs no straight body: its receiver class
    // holds the one value on every path, branches or not.)
    let straight = straight_body(ops, (head, end), arms);
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for g in head..=end {
        if in_arm(g) || !arms.iter().any(|a| a.0 == g + 1) {
            continue;
        }
        let GenericOp::InlineGuard {
            poly: 0,
            call,
            n_caps: 0,
            ..
        } = ops[g]
        else {
            continue;
        };
        let call = call as usize;
        let (obj, key) = match (ops.get(call), bytecode.get(call)) {
            (Some(GenericOp::GetProp { .. }), Some(Op::GetProp { obj, key, .. }))
            | (
                Some(GenericOp::SetProp { .. }),
                Some(Op::SetProp { obj, key, .. } | Op::SetPropStrict { obj, key, .. }),
            )
            | (Some(GenericOp::CallMethod { .. }), Some(Op::CallMethod { recv: obj, key, .. })) => {
                (*obj, key.as_str())
            }
            // A plain call's guard identifies its callee by value alone (the
            // value's function, at the prototype epoch only Rust code bumps):
            // no property lookup, so no key the loop might store. (`""`: a
            // property key it may store too, which only keeps this out.)
            (Some(GenericOp::CallValue { .. }), Some(Op::CallValue { callee, .. })) => {
                (*callee, "")
            }
            _ => continue,
        };
        if !straight && !matches!(ops.get(call), Some(GenericOp::CallValue { .. })) {
            continue;
        }
        if key == "__proto__"
            || receiver_class(bytecode, (head, end), carried_r, obj, &mut d, &mut u).is_none()
            || !(head..=end).all(|q| in_arm(q) || stores_no_key(ops, bytecode, q, key))
        {
            continue;
        }
        out.push(GProof {
            guard: g,
            slot: u32::MAX,
        });
    }
    out
}

/// Whether a loop that allocates may have a speculative version
/// ([`NumEnv::alloc_inline`]): unless `KATAAN_JIT_SPECALLOC=0`. Read once per
/// process.
pub(super) fn specalloc_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SPECALLOC").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_SPECALLOC=log`: report why loops get no region or no
/// speculative version.
pub(super) fn specalloc_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SPECALLOC").is_some_and(|v| v == "log"))
}

/// `KATAAN_JIT_SPECALLOC=log`: the fast versions' leaves per bytecode pc.
const LEAVE_PCS: usize = 4096;
static LEAVES: [core::sync::atomic::AtomicU64; LEAVE_PCS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; LEAVE_PCS];

/// Reports [`LEAVES`] when the thread that compiled the bodies ends.
struct LeaveReport;
impl Drop for LeaveReport {
    fn drop(&mut self) {
        for (pc, n) in LEAVES.iter().enumerate() {
            let n = n.load(core::sync::atomic::Ordering::Relaxed);
            if n != 0 {
                std::eprintln!(
                    "[specalloc] leaves for pc {pc} (or alloc misses at {}): {n}",
                    LEAVE_PCS - 1 - pc
                );
            }
        }
    }
}
std::thread_local! {
    static LEAVE_REPORT: LeaveReport = const { LeaveReport };
}

/// Whether run-proved ops ([`plan_op_proofs`]) are planned:
/// unless `KATAAN_JIT_IPROOF=0`. Read once per process.
fn iproof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_IPROOF").is_none_or(|v| v != "0"))
}

/// A loop's **run-proved ops**. An `Op::SuperCtor` (a class
/// constructor's `[[Prototype]]`) or `Op::InitFields` (a constructor without
/// instance fields does nothing) compiles to its site's identity memo
/// (`call_seq::IdentMemo`): the operand against the memo's key, the
/// prototype epoch against the memo's stamp. In a speculative version's
/// fast version no Rust code runs, and only Rust code refills a memo or
/// bumps the epoch; so once the memo has hit on an operand value in a run
/// of the fast version, it hits on that value for the rest of the run: the
/// op's later runs on the same value, until the fast version is entered
/// again (which empties its slot), skip the memo's checks. Likewise an
/// element store's container: whether it has side-table state, is young or
/// due a whole rescan, and whether incremental marking runs, change only in
/// Rust code; once a store found them sparing every store into it the write
/// barrier's work, later stores into the same container (by its heap slot's
/// address, which no other object takes while none is freed) skip those
/// checks (`X64Assembler::p_barrier_check_proving`). And the first add of
/// a fresh object's chain (`recv_cache::fresh_adds`): its checks of the
/// world outside the object (`X64Assembler::p_add_fresh_prelude`: the
/// dictionary threshold, the prototype epoch and the chain's prototype,
/// which is the allocation's — its construct record's, which only Rust code
/// changes) pass for every later run once they have passed (the slot then
/// holds `0`).
///
/// A candidate: such an op outside the fallback arms (`arms`) of the loop
/// (whose ops a fast version leaves out). The operand is compared every
/// time, so it may vary. `NumGen::new` keeps those of regions that got a
/// speculative version whose fast version leaves out these very arms.
fn plan_op_proofs(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
) -> Vec<IProof> {
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    // (Without the entries and catch targets, which only end chains: every
    // chain's first add is one of these.)
    let fresh = super::recv_cache::fresh_adds(ops, bytecode, &[], &[]);
    (head..=end.min(ops.len().saturating_sub(1)))
        .filter(|&pc| {
            !in_arm(pc)
                && match ops[pc] {
                    GenericOp::Interp { .. } => matches!(
                        bytecode.get(pc),
                        Some(Op::SuperCtor { .. } | Op::InitFields { .. })
                    ),
                    GenericOp::SetElem { .. } => true,
                    GenericOp::SetProp { .. } => {
                        fresh.get(pc).copied().flatten().is_some_and(|f| f.k == 0)
                    }
                    _ => false,
                }
        })
        .map(|op| IProof { op, slot: u32::MAX })
        .collect()
}

/// Whether run-proved answers ([`plan_answer_proofs`]) are planned: unless
/// `KATAAN_JIT_APROOF=0`. Read once per process.
fn aproof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_APROOF").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_APROOF=log`: report each run-proved answer planned.
fn aproof_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_APROOF").is_some_and(|v| v == "log"))
}

/// A loop's **run-proved answers**. A property read whose key is on no
/// object of the receiver's chain (its site's chain cache: an absent
/// entry, which holds while the receiver has the entry's layout and
/// `[[Prototype]]` and the prototype epoch stands), and a `key in obj` (the
/// memos of `super::key_probe`: the receiver's layout, and for a key absent
/// from the chain its `[[Prototype]]` and the epoch), answer from facts
/// that only Rust code changes, or an inline add, which in a speculative
/// version's fast version leaves for the plain copy but for an object the
/// iteration has just allocated (no receiver of these: it holds one value
/// in every iteration, made before the loop; nor any prototype of one). So
/// once such an op on a receiver that is the same object wherever it runs
/// has answered so in a run of the fast version, it answers the same for
/// the rest of that run, for the same key: its later runs, until the fast
/// version is entered again (which empties its slot), take the answer from
/// the frame.
///
/// A candidate: a `GetProp` (whose emitted code decides whether its answer
/// came that way) or a `key in obj` whose key is a literal (a `NewString`
/// right before it, the key register's one write in the loop) or holds one
/// value wherever it runs, outside the fallback arms (`arms`) of a loop
/// whose ops outside the arms all run no Rust code and change no shape but
/// a fresh object's ([`shape_safe`]; an element store's inline paths store
/// into existing elements and slots only), on a receiver that holds the
/// same value wherever the op runs: one no op of the loop writes, or, when
/// the loop's control runs straight but for the diamonds and exits, one
/// [`invariant_at`] accepts.
fn plan_answer_proofs(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
    carried_r: &dyn Fn(u16) -> bool,
) -> Vec<AProof> {
    let mut out = Vec::new();
    if end >= ops.len() || end >= bytecode.len() || head >= end {
        return out;
    }
    // (A body that branches inside itself: only registers no op of the
    // loop writes hold one value wherever an op runs.)
    let straight = straight_body(ops, (head, end), arms);
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let safe = |q: usize| match (&ops[q], &bytecode[q]) {
        (GenericOp::SetElem { .. }, _) => true,
        (
            GenericOp::Interp { .. },
            Op::Relational {
                instanceof: false, ..
            },
        ) => true,
        // (A literal's word, a compare with a short literal: inline, every
        // other path a leave.)
        (
            GenericOp::Interp { .. },
            Op::NewString { .. } | Op::StrEqConst { .. } | Op::SwitchStr { .. },
        ) => true,
        _ => shape_safe(ops, bytecode, q),
    };
    if let Some(q) = (head..=end).find(|&q| !in_arm(q) && !safe(q)) {
        if aproof_log() {
            std::eprintln!(
                "[aproof] region {head}..={end}: op {q} {:?} / {:?}",
                ops[q],
                bytecode[q]
            );
        }
        return out;
    }
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let same = |r: u16, at: usize, d: &mut Vec<u16>, u: &mut Vec<u16>| {
        if straight {
            invariant_at(bytecode, (head, end), &in_arm, carried_r, r, at, 4, d, u)
        } else {
            defs_in(bytecode, (head, end), r, d, u).is_empty()
        }
    };
    for s in head..=end {
        if in_arm(s) {
            continue;
        }
        let (obj, key) = match (&ops[s], &bytecode[s]) {
            (GenericOp::GetProp { .. }, Op::GetProp { obj, key, .. }) => {
                if key == "__proto__" {
                    continue;
                }
                (*obj, None)
            }
            (
                GenericOp::Interp { .. },
                &Op::Relational {
                    instanceof: false,
                    a: key,
                    b: obj,
                    ..
                },
            ) => (obj, Some(key)),
            _ => continue,
        };
        if !same(obj, s, &mut d, &mut u) {
            continue;
        }
        if let Some(k) = key {
            // The key: one literal's String wherever the op runs (nothing
            // jumps between its `NewString` and the op).
            let lit = s > head
                && !in_arm(s - 1)
                && matches!(&bytecode[s - 1], Op::NewString { dst, .. } if *dst == k)
                && defs_in(bytecode, (head, end), k, &mut d, &mut u) == [s - 1]
                && !(head..=end).any(|q| match ops[q] {
                    GenericOp::Jump { target } | GenericOp::JumpIfFalse { target, .. } => {
                        target == s
                    }
                    _ => false,
                });
            if k == obj || !(lit || same(k, s, &mut d, &mut u)) {
                continue;
            }
        }
        if aproof_log() {
            std::eprintln!("[aproof] op {s}");
        }
        out.push(AProof {
            op: s,
            slot: u32::MAX,
        });
    }
    out
}

/// Whether run-proved property sites ([`plan_site_proofs`]) are planned:
/// unless `KATAAN_JIT_PPROOF=0`. Read once per process.
fn pproof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_PPROOF").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_PPROOF=log`: report each run-proved site kept.
fn pproof_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_PPROOF").is_some_and(|v| v == "log"))
}

/// A loop's **run-proved property sites**. A property read or in-place
/// write with a compiled-in layout checks its receiver every iteration:
/// the receiver's bits against its receiver-cache way's, the way's heap
/// slot, the object's shape word, and, for a write, its flags byte. In a
/// speculative version's fast version no Rust code runs, so an object's
/// flags and its kind hold from one iteration to the next, and its shape
/// changes only by an inline add — which there leaves the fast version, but
/// for the adds to an object the iteration has just allocated
/// (`recv_cache::fresh_adds`, an object literal's `InitProp`s). So once a
/// site whose receiver is the same object in every iteration of a run has
/// passed its checks, the checks pass again for the rest of the run, on
/// the same heap slot: the site's later runs, until the fast version is
/// entered again (which empties its slot), take that slot's address from
/// the frame.
///
/// A candidate: a `GetProp` or `SetProp` outside the fallback arms (`arms`)
/// of a loop whose control runs straight but for the diamonds and exits,
/// whose ops outside the arms all run no Rust code and change no shape but
/// a fresh object's ([`shape_safe`]), on a receiver that holds the same
/// value wherever the site runs ([`invariant_at`]).
///
/// `NumGen::new` keeps those of regions that got a speculative version
/// whose fast version leaves out these very arms; the generic emitter
/// keeps those whose code fits (a compiled-in layout's in-object slot, a
/// slow path that leaves the fast version, and no later site of the
/// iteration relying on the way it would no longer fill).
fn plan_site_proofs(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
    carried_r: &dyn Fn(u16) -> bool,
) -> Vec<PProof> {
    let mut out = Vec::new();
    if end >= ops.len() || end >= bytecode.len() || head >= end {
        return out;
    }
    if !straight_body(ops, (head, end), arms) {
        return out;
    }
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    if let Some(q) = (head..=end).find(|&q| !in_arm(q) && !shape_safe(ops, bytecode, q)) {
        if pproof_log() {
            std::eprintln!(
                "[pproof] region {head}..={end}: op {q} {:?} / {:?}",
                ops[q],
                bytecode[q]
            );
        }
        return out;
    }
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for s in head..=end {
        if in_arm(s) {
            continue;
        }
        let (obj, key) = match (&ops[s], &bytecode[s]) {
            (GenericOp::GetProp { .. }, Op::GetProp { obj, key, .. })
            | (
                GenericOp::SetProp { .. },
                Op::SetProp { obj, key, .. } | Op::SetPropStrict { obj, key, .. },
            ) => (*obj, key.as_str()),
            _ => continue,
        };
        if key == "__proto__" {
            continue;
        }
        if !invariant_at(
            bytecode,
            (head, end),
            &in_arm,
            carried_r,
            obj,
            s,
            4,
            &mut d,
            &mut u,
        ) {
            if pproof_log() {
                std::eprintln!("[pproof] site {s}: receiver r{obj} varies");
            }
            continue;
        }
        out.push(PProof {
            site: s,
            slot: u32::MAX,
        });
    }
    out
}

/// Whether register `r` holds the same value wherever op `at` of region
/// `head..=end` runs, in every run of a speculative version's fast version
/// (whose runs start at the header): no op of the loop writes it, or every
/// op of the loop that does is one before `at` outside the fallback arms
/// (so one runs before `at` in every iteration) and reads a binding no op
/// of the loop stores (a global's), or copies a register that holds the
/// same value there (`depth` levels of copies at most). Not one of
/// `carried_r`.
#[allow(clippy::too_many_arguments)]
fn invariant_at(
    bytecode: &[Op],
    (head, end): (usize, usize),
    in_arm: &dyn Fn(usize) -> bool,
    carried_r: &dyn Fn(u16) -> bool,
    r: u16,
    at: usize,
    depth: u32,
    d: &mut Vec<u16>,
    u: &mut Vec<u16>,
) -> bool {
    let ds = defs_in(bytecode, (head, end), r, d, u);
    if ds.is_empty() {
        return true;
    }
    if depth == 0 || carried_r(r) {
        return false;
    }
    ds.iter().all(|&pc| {
        if pc >= at || in_arm(pc) {
            return false;
        }
        match &bytecode[pc] {
            Op::LoadGlobal { name, .. } => {
                !name.starts_with('\u{1}')
                    && !(head..=end).any(|q| match &bytecode[q] {
                        Op::StoreGlobal { name: n, .. } | Op::InitGlobal { name: n, .. } => {
                            n == name
                        }
                        _ => false,
                    })
            }
            &Op::Move { src, .. } => invariant_at(
                bytecode,
                (head, end),
                in_arm,
                carried_r,
                src,
                pc,
                depth - 1,
                d,
                u,
            ),
            _ => false,
        }
    })
}

/// Whether op `pc` of a speculative region's fast version can run there
/// without running Rust code or changing an object's shape or flags, but
/// for adds to an object it has just allocated: a property store (an add
/// to another object leaves the fast version), a binding's, a register op,
/// a read, a branch, an inline guard or leave, an inlined `Math` call.
fn shape_safe(ops: &[GenericOp], bytecode: &[Op], pc: usize) -> bool {
    match (&ops[pc], &bytecode[pc]) {
        (GenericOp::SetProp { .. }, Op::SetProp { .. } | Op::SetPropStrict { .. }) => true,
        (_, Op::SetProp { .. } | Op::SetPropStrict { .. }) => false,
        _ => stores_no_key(ops, bytecode, pc, ""),
    }
}

/// [`shape_safe`], or one more op that changes no object's shape or flags
/// in a speculative region's fast version (`f`: its [`NumEnv::alloc_inline`]
/// flags): a method's lookup and a captured binding's read (loads, every
/// miss a leave), a captured binding's write (a box's value), an element
/// store (whose inline paths store into existing elements and own data
/// slots in place, or append to a plain array; every other path a leave),
/// a compiled `for-in`'s key read and liveness check, `key in obj`, a
/// string literal's word, a compare with a short literal, and an
/// allocation whose fast path makes no call ([`SA_INLINE`]: a fresh
/// object, box or closure, or a constructor's memo reads).
fn shape_quiet(ops: &[GenericOp], bytecode: &[Op], f: u8, pc: usize) -> bool {
    if shape_safe(ops, bytecode, pc) {
        return true;
    }
    match (&ops[pc], &bytecode[pc]) {
        (_, Op::SetProp { .. } | Op::SetPropStrict { .. }) => false,
        (GenericOp::GetMethod { .. }, Op::GetProp { .. })
        | (GenericOp::CellGet { .. }, Op::CellGet { .. })
        | (GenericOp::CellSet { .. }, Op::CellSet { .. })
        | (GenericOp::SetElem { .. }, _) => true,
        (GenericOp::ArrGet { .. } | GenericOp::Interp { .. }, _) if f & SA_FORIN != 0 => true,
        (
            GenericOp::Interp { .. },
            Op::Relational {
                instanceof: false, ..
            }
            | Op::NewString { .. }
            | Op::StrEqConst { .. }
            | Op::SwitchStr { .. },
        ) => true,
        (
            GenericOp::Interp { .. },
            Op::NewObjectLit { .. }
            | Op::NewObject { .. }
            | Op::NewArray { .. }
            | Op::NewArrayFrom { .. }
            | Op::NewBox { .. }
            | Op::MakeClosure { .. }
            | Op::InitFnPrototype { .. }
            | Op::SuperCtor { .. }
            | Op::InitFields { .. },
        ) => f & SA_INLINE != 0 && f & SA_CALL == 0,
        _ => false,
    }
}

/// Whether a carried binding's register is assumed a Number at a
/// speculative version's entry (see [`plan_spec_sa`]): unless
/// `KATAAN_JIT_GTYPES=0`. Read once per process.
fn gcarry_types_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GTYPES").is_none_or(|v| v != "0"))
}

/// Whether compiled `for-in` run proofs ([`NumGen::forin_run_proof`]) are
/// made: unless `KATAAN_JIT_FPROOF=0`. Read once per process.
fn fproof_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FPROOF").is_none_or(|v| v != "0"))
}

/// Whether carried fields ([`plan_carried_fields`]) are planned: unless
/// `KATAAN_JIT_FCARRY=0`. Read once per process.
fn fcarry_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FCARRY").is_none_or(|v| v != "0"))
}

/// Whether a receiver register written only by moves takes its sources'
/// class ([`receiver_class`]): unless `KATAAN_JIT_RCLASSMOVE=0`. Read once
/// per process.
fn rclass_move_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_RCLASSMOVE").is_none_or(|v| v != "0"))
}

/// Whether a loop with branches of its own may have carried fields
/// ([`plan_carried_fields`]): unless `KATAAN_JIT_FCARRYBR=0`. Read once per
/// process.
fn fcarry_branchy_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FCARRYBR").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_FCARRY=log`: report each carried field kept.
fn fcarry_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_FCARRY").is_some_and(|v| v == "log"))
}

/// Whether region `head..=end`'s control runs straight from its header to
/// its back-edge outside the fallback arms of its guard diamonds (`arms`):
/// a guard's test, a fast arm's jump to its join, an exit, the back-edge.
fn straight_body(
    ops: &[GenericOp],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
) -> bool {
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    // Straight control (outside the fallback arms): a guard's test, a fast
    // arm's jump to its join, an exit, the back-edge.
    for (pc, op) in ops.iter().enumerate().take(end + 1).skip(head) {
        if in_arm(pc) {
            continue;
        }
        let ok = match *op {
            GenericOp::JumpIfFalse { target, .. } => {
                arms.iter().any(|a| a.0 == pc) || target < head || target > end
            }
            GenericOp::Jump { target } => {
                (pc == end && target == head)
                    || arms.iter().any(|&(_, f, e)| f == pc + 1 && e == target)
                    || target < head
                    || target > end
            }
            GenericOp::PushHandler { .. } | GenericOp::PopHandler => false,
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// The pcs of region `head..=end` that write register `r` ([`defs_exact`]).
fn defs_in(
    bytecode: &[Op],
    (head, end): (usize, usize),
    r: u16,
    d: &mut Vec<u16>,
    u: &mut Vec<u16>,
) -> Vec<usize> {
    (head..=end)
        .filter(|&pc| {
            defs_exact(&bytecode[pc], d, u);
            d.contains(&r)
        })
        .collect()
}

/// [`def_use`] with writes that are never missed: the registers an op
/// [`def_use`] does not model may all be written (every one it names), so
/// that a register no op of a loop writes by this account truly holds one
/// value there. (A few more ops are modelled exactly here: an element
/// read, `in` / `instanceof`, a compare with a string literal, a
/// constructor's `[[Prototype]]` read, and ops that write no register.)
fn defs_exact(op: &Op, d: &mut Vec<u16>, u: &mut Vec<u16>) {
    def_use(op, d, u);
    match op {
        Op::GetElem { dst, .. }
        | Op::Relational { dst, .. }
        | Op::StrEqConst { dst, .. }
        | Op::SwitchStr { dst, .. }
        | Op::SuperCtor { dst, .. } => {
            d.clear();
            d.push(*dst);
        }
        Op::InitFields { .. }
        | Op::InitFnPrototype { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::SetElem { .. } => d.clear(),
        Op::LoadConst { .. }
        | Op::Move { .. }
        | Op::ToNumeric { .. }
        | Op::Step { .. }
        | Op::Neg { .. }
        | Op::BitNot { .. }
        | Op::Not { .. }
        | Op::Add { .. }
        | Op::AddValue { .. }
        | Op::Sub { .. }
        | Op::Mul { .. }
        | Op::Div { .. }
        | Op::Mod { .. }
        | Op::Lt { .. }
        | Op::StrictEq { .. }
        | Op::ValueBin { .. }
        | Op::Compare { .. }
        | Op::JumpIfFalse { .. }
        | Op::PlainPrims { .. }
        | Op::LoadGlobal { .. }
        | Op::NewBox { .. }
        | Op::NewObject { .. }
        | Op::NewArray { .. }
        | Op::NewString { .. }
        | Op::NewObjectLit { .. }
        | Op::NewArrayFrom { .. }
        | Op::MakeClosure { .. }
        | Op::Construct { .. }
        | Op::CellGet { .. }
        | Op::CellSet { .. }
        | Op::Return { .. }
        | Op::CheckTdz { .. }
        | Op::StoreGlobal { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::GetProp { .. }
        | Op::GetMethod { .. }
        | Op::ArrayLen { .. }
        | Op::GetKey { .. }
        | Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::CallMethod { .. }
        | Op::CallWithMethod { .. }
        | Op::CallValue { .. }
        | Op::Jump { .. }
        | Op::InlineLeave
        | Op::InlineGuard { .. }
        | Op::BindThis { .. }
        | Op::IterNext { .. } => {}
        _ => {
            d.clear();
            d.extend(op_regs(op));
        }
    }
}

/// A receiver register's value class in region `head..=end`: `(true, r)`
/// for a register the loop never writes, `(false, k)` for registers whose
/// writes all read global `k` (by position of its first such load) that
/// the loop never stores. Either holds one value in every run of a
/// speculative version's fast version (only Rust code changes a binding
/// otherwise). `None` for another, or one of `carried_r`.
///
/// A register whose every write is a move takes its sources' class, when
/// they all have the same one (`const p = o; p.x = p.x + 1`, an inlined
/// accessor's `this`): not carried, it is written in every iteration
/// before it is read, from a register that holds one value in the run
/// (`KATAAN_JIT_RCLASSMOVE=0` turns this off).
fn receiver_class(
    bytecode: &[Op],
    (head, end): (usize, usize),
    carried_r: &dyn Fn(u16) -> bool,
    r: u16,
    d: &mut Vec<u16>,
    u: &mut Vec<u16>,
) -> Option<(bool, usize)> {
    receiver_class_at(bytecode, (head, end), carried_r, r, d, u, 0)
}

/// [`receiver_class`], `depth` moves deep.
fn receiver_class_at(
    bytecode: &[Op],
    (head, end): (usize, usize),
    carried_r: &dyn Fn(u16) -> bool,
    r: u16,
    d: &mut Vec<u16>,
    u: &mut Vec<u16>,
    depth: u32,
) -> Option<(bool, usize)> {
    let ds = defs_in(bytecode, (head, end), r, d, u);
    if ds.is_empty() {
        return Some((true, r as usize));
    }
    if carried_r(r) {
        return None;
    }
    if rclass_move_enabled()
        && depth < 4
        && ds.iter().all(|&pc| matches!(bytecode[pc], Op::Move { .. }))
    {
        let mut class = None;
        for pc in ds {
            let Op::Move { src, .. } = bytecode[pc] else {
                return None;
            };
            if src == r {
                return None;
            }
            let c = receiver_class_at(bytecode, (head, end), carried_r, src, d, u, depth + 1)?;
            if class.is_some_and(|k| k != c) {
                return None;
            }
            class = Some(c);
        }
        return class;
    }
    let mut name: Option<&str> = None;
    for &pc in &ds {
        let Op::LoadGlobal { name: n, .. } = &bytecode[pc] else {
            return None;
        };
        if name.is_some_and(|m| m != n.as_str()) || n.starts_with('\u{1}') {
            return None;
        }
        name = Some(n.as_str());
    }
    let name = name?;
    let stored = (head..=end).any(|pc| match &bytecode[pc] {
        Op::StoreGlobal { name: n, .. } | Op::InitGlobal { name: n, .. } => n == name,
        _ => false,
    });
    if stored {
        return None;
    }
    (head..=end)
        .find(|&pc| matches!(&bytecode[pc], Op::LoadGlobal { name: n, .. } if n == name))
        .map(|k| (false, k))
}

/// Whether op `pc` of a speculative region's fast version can run there
/// without storing a property `key` or running Rust code: a store of
/// another key or binding, a register op, a read, a branch, an inline
/// guard or leave, an inlined `Math` call.
fn stores_no_key(ops: &[GenericOp], bytecode: &[Op], pc: usize, key: &str) -> bool {
    match (&ops[pc], &bytecode[pc]) {
        (_, Op::SetProp { key: k, .. } | Op::SetPropStrict { key: k, .. }) => k.as_str() != key,
        (_, Op::StoreGlobal { name, .. }) => name.as_str() != key,
        (GenericOp::GetProp { .. }, Op::GetProp { .. }) => true,
        // (A method's lookup: loads, every miss a leave.)
        (GenericOp::GetMethod { .. }, Op::GetProp { .. }) => true,
        (
            GenericOp::Const { .. }
            | GenericOp::Move { .. }
            | GenericOp::Nop
            | GenericOp::Add { .. }
            | GenericOp::NumAdd { .. }
            | GenericOp::Arith { .. }
            | GenericOp::Lt { .. }
            | GenericOp::Compare { .. }
            | GenericOp::StrictEq { .. }
            | GenericOp::ValueBin { .. }
            | GenericOp::Not { .. }
            | GenericOp::ToNumeric { .. }
            | GenericOp::Step { .. }
            | GenericOp::CheckTdz { .. }
            | GenericOp::GetElem { .. }
            | GenericOp::ArrayLen { .. }
            | GenericOp::Jump { .. }
            | GenericOp::JumpIfFalse { .. }
            | GenericOp::InlineGuard { .. }
            | GenericOp::InlineLeave
            // (A guard's type test: inline, its slow path a pure check.)
            | GenericOp::PlainPrims { .. },
            _,
        ) => true,
        (GenericOp::CallMethod { .. }, bc) => super::inline_math(bc).is_some(),
        (GenericOp::CallWithMethod { .. }, bc) => super::inline_math_got(bc).is_some(),
        (
            GenericOp::Interp { .. },
            Op::LoadGlobal { .. }
            | Op::RequireObjectCoercible { .. }
            | Op::Neg { .. }
            | Op::BitNot { .. },
        ) => true,
        _ => false,
    }
}

/// A loop's **carried fields**. `o.x = o.x + 1` reads the field and stores it
/// back every iteration; the store-to-load forward of the value through the
/// object's slot (a GPR store, then an SSE load: about 10 cycles) is then
/// on the value's dependency chain, and bounds the loop. In a speculative
/// version's fast version only the region's own property stores change a
/// field (no Rust code runs there), so once its one store of `x` has run,
/// a read of `x` on the same object is the value it stored: the stored
/// register stays in its SSE register around the back-edge, and the read
/// is a copy of it. The store still happens (every way out finds the field
/// right), and so does the read's own load (its receiver checks too:
/// nothing the receiver cache plans changes); the copy only replaces its
/// result, after a test of the flag the store sets ([`FCarry::flag`],
/// cleared at every entry into the fast version, whose first read takes
/// the field).
///
/// A candidate (`(read, store, src)`): a loop whose control runs straight
/// from its header to its back-edge but for guard diamonds (`arms`, whose
/// fallback arms the fast version leaves out) and exits; the one store of
/// key `x` outside the arms (`o.x = src`), `src` written by one op before
/// it, after the read (so from the store around the back-edge to the
/// read, `src` holds what it stored), dead at the header (its frame slot
/// is free: the region carries it); a read of `x` before that write, on a
/// receiver that is the store's in every run of the fast version (a
/// register the loop never writes, or registers whose every write reads
/// the same global binding, which the loop never stores); and between the
/// store and the read, around the back-edge, only ops that store no
/// property `x` (stores of other keys, register ops, reads, branches out,
/// inline guards). A loop with branches of its own (an `if` in the body)
/// qualifies too when `src`'s write runs straight into the store (no
/// branch between them, none landing between them: `src` then holds what
/// the field holds whenever the store has run, whichever iterations ran
/// it) and no other op of the loop stores `x`
/// (`KATAAN_JIT_FCARRYBR=0` turns this off).
///
/// `NumGen::new` keeps those of regions that got a speculative version
/// whose fast version leaves out these very arms, whose read is a
/// Number-only field of a compiled-in layout, and whose `src` is no int
/// register of the integer version.
fn plan_carried_fields(
    ops: &[GenericOp],
    bytecode: &[Op],
    (head, end): (usize, usize),
    arms: &[(usize, usize, usize)],
    in_info: &dyn Fn(u16) -> bool,
    carried_r: &dyn Fn(u16) -> bool,
) -> Vec<FCarry> {
    let mut out = Vec::new();
    if end >= ops.len() || end >= bytecode.len() || head >= end {
        return out;
    }
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let straight = straight_body(ops, (head, end), arms);
    if !straight && !fcarry_branchy_enabled() {
        return out;
    }
    // (A body with branches of its own: the pcs some branch of the fast
    // version lands on, and whether op `q` is one of its branches.)
    let target = |t: usize| {
        (head..=end).any(|q| {
            !in_arm(q)
                && match ops[q] {
                    GenericOp::JumpIfFalse { target, .. } => target == t,
                    GenericOp::Jump { target } => {
                        target == t && !arms.iter().any(|&(_, f, e)| f == q + 1 && e == target)
                    }
                    _ => false,
                }
        })
    };
    let branch = |q: usize| match ops[q] {
        GenericOp::JumpIfFalse { .. } => !arms.iter().any(|a| a.0 == q),
        GenericOp::Jump { target } => !arms.iter().any(|&(_, f, e)| f == q + 1 && e == target),
        GenericOp::PushHandler { .. } | GenericOp::PopHandler => true,
        _ => false,
    };
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let defs_of =
        |r: u16, d: &mut Vec<u16>, u: &mut Vec<u16>| defs_in(bytecode, (head, end), r, d, u);
    let class = |r: u16, d: &mut Vec<u16>, u: &mut Vec<u16>| {
        receiver_class(bytecode, (head, end), carried_r, r, d, u)
    };
    let harmless = |pc: usize, key: &str| stores_no_key(ops, bytecode, pc, key);
    for store in head..=end {
        if in_arm(store) {
            continue;
        }
        let (
            GenericOp::SetProp { .. },
            Op::SetProp { obj, key, src } | Op::SetPropStrict { obj, key, src },
        ) = (&ops[store], &bytecode[store])
        else {
            continue;
        };
        let (obj, src, key) = (*obj, *src, key.as_str());
        let stores = (head..=end)
            .filter(|&q| {
                !in_arm(q)
                    && matches!(&bytecode[q], Op::SetProp { key: k, .. } | Op::SetPropStrict { key: k, .. } if k.as_str() == key)
            })
            .count();
        if stores != 1 || obj == src || !in_info(src) || carried_r(src) {
            continue;
        }
        let ws = defs_of(src, &mut d, &mut u);
        let &[w] = ws.as_slice() else { continue };
        if w >= store || in_arm(w) {
            continue;
        }
        let Some(sclass) = class(obj, &mut d, &mut u) else {
            continue;
        };
        // Around the back-edge, from the store to the header.
        if !(store + 1..=end).all(|q| in_arm(q) || harmless(q, key)) {
            continue;
        }
        // In a body with branches of its own, whatever path an iteration
        // takes: `src`'s write runs straight into the store (no branch
        // between them, none landing between them), so `src` holds what the
        // field holds whenever the store has run; and no other op of the
        // loop stores `key`.
        if !straight
            && ((w..store).any(|q| !in_arm(q) && branch(q))
                || (w + 1..=store).any(&target)
                || !(head..=end).all(|q| q == store || in_arm(q) || harmless(q, key)))
        {
            continue;
        }
        for read in head..w {
            if in_arm(read) {
                continue;
            }
            let (
                GenericOp::GetProp { .. },
                Op::GetProp {
                    dst,
                    obj: ro,
                    key: rk,
                },
            ) = (&ops[read], &bytecode[read])
            else {
                continue;
            };
            if rk.as_str() != key || *dst == src || out.iter().any(|f: &FCarry| f.read == read) {
                continue;
            }
            if class(*ro, &mut d, &mut u) != Some(sclass) {
                continue;
            }
            if !(head..read).all(|q| in_arm(q) || harmless(q, key)) {
                continue;
            }
            out.push(FCarry {
                read,
                store,
                src,
                flag: u32::MAX,
            });
        }
    }
    out
}

/// What keeping each register of region `head..=end` in an SSE register is
/// worth ([`plan_regions`]' spill choice): its mentions in the region (and
/// the reads [`plan_reuse`] turns into copies of it), each weighted by how
/// often it runs: 8x per inner loop of a nest (`loops`) around it.
fn spill_weights(
    bytecode: &[Op],
    head: usize,
    end: usize,
    loops: &[(usize, usize)],
    reuse: &[(usize, u16)],
) -> Vec<(u16, u64)> {
    let mut w: Vec<(u16, u64)> = Vec::new();
    let add = |w: &mut Vec<(u16, u64)>, r: u16, pc: usize| {
        let depth = loops.iter().filter(|&&(h, e)| h <= pc && pc <= e).count();
        let k = 8u64.saturating_pow(depth.min(6) as u32);
        match w.iter_mut().find(|x| x.0 == r) {
            Some(x) => x.1 = x.1.saturating_add(k),
            None => w.push((r, k)),
        }
    };
    for (pc, op) in bytecode.iter().enumerate().take(end + 1).skip(head) {
        for r in op_regs(op) {
            add(&mut w, r, pc);
        }
    }
    for &(pc, src) in reuse {
        add(&mut w, src, pc);
    }
    w
}

/// Plans speculative region `r`'s merged NaN checks ([`DeferPlan`]).
///
/// The fast version's body is cut into **stretches**: runs of ops with no
/// effect a second run could see (none stores anything but registers, and
/// none writes a register live on entry to the stretch), no branch, no
/// join inside. A guarded arithmetic op ([`NumGen::float_bin`]'s check:
/// one operand not proven a Number) is
/// *deferred*, its check left out, when what it makes is then only carried
/// by arithmetic to the check of a later op of the stretch — as an operand
/// it did not prove, which the speculation then counts as a Number, or as
/// its result. A value carrying such a pending NaN is *tainted* by the
/// deferred ops it came through (a move or a property read the fast
/// version replaces by a copy passes the taint on; `+ - * /` and an inline
/// one-argument `Math` function combine it; a check of a guarded op clears
/// it, from every register, once that check passes). Anything else reading
/// a tainted value (a store, a branch, a comparison, an element index...)
/// makes the deferral it came from keep its check, as does reaching the
/// end of the stretch unchecked. A check that clears a taint *covers*
/// those deferrals ([`Cover`]). A NaN there is a Number's when every
/// operand the covered ops did not prove is a Number, so those must still
/// hold the values the ops read at the check: one written in between
/// makes its deferral keep its check, and one whose promoted interval
/// ends before the check is stored to the register file by the deferred
/// op (where the check's stub reads it). A NaN with some operand not a
/// Number leaves for the stretch's start in the plain copy, as does every
/// leave of the fast version from the first deferred op to the last
/// covering check — so every register live on entry to the stretch must
/// still hold its value there (its SSE register not handed on while the
/// stretch may still leave, unless the register file has it).
fn plan_defer(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    n_regs: usize,
    is_target: &[bool],
    live: &dyn Fn(usize, u16) -> bool,
) -> DeferPlan {
    let Some(sp) = r.spec.as_ref() else {
        return DeferPlan::default();
    };
    let (head, end) = (r.head, r.end);
    if end >= ops.len() || end >= bytecode.len() {
        return DeferPlan::default();
    }
    let ty = |pc: usize, x: u16| {
        sp.types
            .get((pc - head) * n_regs + x as usize)
            .copied()
            .unwrap_or(T_ANY)
    };
    let slot_at = |pc: usize, x: u16| {
        r.slots
            .iter()
            .position(|s| s.reg == x && s.start <= pc && pc <= s.end)
    };
    let is_float = |pc: usize| {
        written_reg(&bytecode[pc]).is_some_and(|dst| float_bin_operands(&ops[pc], dst).is_some())
    };
    let mut kept = vec![false; end - head + 1];
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for _ in 0..32 {
        let mut st = DeferState::new(n_regs);
        let mut plan = DeferPlan::default();
        let mut changed = false;
        st.start = head;
        for pc in head..=end {
            let (op, bc) = (&ops[pc], &bytecode[pc]);
            def_use(bc, &mut d, &mut u);
            // A join, or a write of a register live on entry to the stretch,
            // starts a new one.
            if pc > st.start
                && (is_target.get(pc).copied().unwrap_or(true)
                    || d.iter().any(|&x| live(st.start, x)))
            {
                changed |= st.close(r, &mut kept, &mut plan, head, live, &is_float);
                st.start = pc;
            }
            let float =
                written_reg(bc).and_then(|dst| float_bin_operands(op, dst).map(|o| (dst, o)));
            let math = match (op, bc) {
                (
                    GenericOp::CallMethod { .. },
                    Op::CallMethod {
                        dst, recv, args, ..
                    },
                ) if args.len() == 1
                    && super::inline_math(bc).is_some_and(|(_, f)| f.float_like()) =>
                {
                    Some((*dst, *recv, args[0]))
                }
                _ => None,
            };
            let mut boundary = false;
            if let Some((dst, (x, y, _))) = float {
                let guarded = ty(pc, x) != T_NUM || ty(pc, y) != T_NUM;
                let t = st.taint[x as usize] | st.taint[y as usize];
                if guarded && !kept[pc - head] && st.cands.len() < 64 {
                    let bit = 1u64 << st.cands.len();
                    st.cands.push(pc);
                    st.first.get_or_insert(pc);
                    let mut roots = [None; 2];
                    for (i, o) in [x, y].into_iter().enumerate() {
                        if ty(pc, o) != T_NUM {
                            st.taint[o as usize] |= bit;
                            if i == 0 || o != x {
                                roots[i] = Some(o);
                            }
                        }
                    }
                    st.roots.push(roots);
                    st.set(dst, t | bit, pc);
                } else if guarded {
                    if t != 0 {
                        changed |= st.cover(pc, t, &slot_at, &mut kept, head);
                        st.last = Some(pc);
                    }
                    st.set(dst, 0, pc);
                } else {
                    st.set(dst, t, pc);
                }
            } else if let Some((dst, recv, arg)) = math {
                changed |= st.observe(recv, &mut kept, head);
                if ty(pc, arg) != T_NUM {
                    changed |= st.observe(arg, &mut kept, head);
                }
                let t = st.taint[arg as usize];
                st.set(dst, t, pc);
            } else {
                match (op, bc) {
                    (GenericOp::Move { .. }, &Op::Move { dst, src }) => st.copy(dst, src, pc),
                    (GenericOp::Const { .. } | GenericOp::Nop, _) => {
                        for &x in &d {
                            st.set(x, 0, pc);
                        }
                    }
                    (GenericOp::GetProp { .. }, &Op::GetProp { dst, obj, .. }) => {
                        match r.reuse.iter().find(|x| x.0 == pc) {
                            Some(&(_, src)) => st.copy(dst, src, pc),
                            None => {
                                changed |= st.observe(obj, &mut kept, head);
                                st.set(dst, 0, pc);
                            }
                        }
                    }
                    (GenericOp::GetElem { .. } | GenericOp::ArrayLen { .. }, _)
                    | (
                        GenericOp::Interp { .. },
                        Op::LoadGlobal { .. } | Op::RequireObjectCoercible { .. },
                    ) => {
                        for &x in &u {
                            changed |= st.observe(x, &mut kept, head);
                        }
                        for &x in &d {
                            st.set(x, 0, pc);
                        }
                    }
                    _ => boundary = true,
                }
            }
            if boundary {
                for &x in &u {
                    changed |= st.observe(x, &mut kept, head);
                }
            }
            changed |= st.overwrite(&d, &mut kept, head);
            st.wrote.extend(d.iter().map(|&x| (pc, x)));
            // An op that ends the stretch (or writes what it reads, live on
            // entry to the stretch it starts) closes it.
            if boundary || d.iter().any(|&x| live(st.start, x)) || pc == end {
                changed |= st.close(r, &mut kept, &mut plan, head, live, &is_float);
                st.start = pc + 1;
            }
        }
        if !changed {
            plan.kind.sort_unstable();
            plan.covers.sort_unstable_by_key(|c| c.pc);
            return plan;
        }
    }
    DeferPlan::default()
}

/// [`plan_defer`]'s walk through one stretch.
struct DeferState {
    /// Per register: the deferred ops (bits of `cands`) whose pending NaN
    /// its value may carry.
    taint: Vec<u64>,
    /// Per register: the op that made its value (through copies).
    maker: Vec<usize>,
    /// The stretch's deferred ops.
    cands: Vec<usize>,
    /// Per deferred op: its operands not proven Numbers.
    roots: Vec<[Option<u16>; 2]>,
    /// The checks that clear a taint ([`DeferPlan::covers`]).
    covers: Vec<Cover>,
    /// `(pc, register)`: the stretch's register writes.
    wrote: Vec<(usize, u16)>,
    /// `(pc, register, slot)`: a [`Cover`]'s operand whose promoted
    /// interval ends before the check, stored by deferred op `pc`.
    root_saves: Vec<(usize, u16, usize)>,
    /// The cleared deferrals (bits of `cands`).
    verified: u64,
    start: usize,
    first: Option<usize>,
    last: Option<usize>,
    /// A read this walk already made keep a check (the stretch's other
    /// deferrals are judged on the next walk).
    revised: bool,
}

impl DeferState {
    fn new(n_regs: usize) -> Self {
        Self {
            taint: vec![0; n_regs],
            maker: vec![usize::MAX; n_regs],
            cands: Vec::new(),
            roots: Vec::new(),
            covers: Vec::new(),
            root_saves: Vec::new(),
            wrote: Vec::new(),
            verified: 0,
            start: 0,
            first: None,
            last: None,
            revised: false,
        }
    }

    fn set(&mut self, x: u16, t: u64, pc: usize) {
        if let Some(v) = self.taint.get_mut(x as usize) {
            *v = t;
            self.maker[x as usize] = pc;
        }
    }

    /// Op `pc` copies register `src` into `dst`.
    fn copy(&mut self, dst: u16, src: u16, pc: usize) {
        let (t, m) = match self.taint.get(src as usize) {
            Some(&t) => (t, self.maker[src as usize]),
            None => (0, pc),
        };
        self.set(dst, t, pc);
        if let Some(v) = self.maker.get_mut(dst as usize) {
            *v = m;
        }
    }

    /// Guarded op `pc`, whose operands carry the deferrals `t`, checks for
    /// them ([`Cover`]): each one's unproven operands must still be where
    /// they were (unwritten, `overwrite`, and in the same promoted interval
    /// or none, `slot_at`) for its stub to tell a Number's NaN from a type
    /// miss; a deferral whose are not keeps its own check. `true` if that
    /// changed the plan.
    fn cover(
        &mut self,
        pc: usize,
        t: u64,
        slot_at: &dyn Fn(usize, u16) -> Option<usize>,
        kept: &mut [bool],
        head: usize,
    ) -> bool {
        let mut changed = false;
        let mut roots = Vec::new();
        for (i, (&c, rs)) in self.cands.iter().zip(&self.roots).enumerate() {
            if t & (1u64 << i) == 0 {
                continue;
            }
            for r in rs.iter().flatten().copied() {
                let (then, now) = (slot_at(c, r), slot_at(pc, r));
                if then != now {
                    // Its interval ended (the register file then holds an
                    // older value): stored there by the merged op.
                    match then {
                        Some(k) if now.is_none() => {
                            if !self.root_saves.iter().any(|s| s.1 == r) {
                                self.root_saves.push((c, r, k));
                            }
                        }
                        _ => {
                            kept[c - head] = true;
                            changed = true;
                        }
                    }
                }
                if !roots.contains(&r) {
                    roots.push(r);
                }
            }
        }
        if changed {
            self.revised = true;
            return true;
        }
        self.covers.push(Cover { pc, roots });
        self.verify(t);
        false
    }

    /// Op writes registers `d`: a deferral still pending that one of them
    /// was an unproven operand of can no longer be told apart at a later
    /// check ([`cover`](Self::cover)), so it keeps its own. `true` if that
    /// changed the plan.
    fn overwrite(&mut self, d: &[u16], kept: &mut [bool], head: usize) -> bool {
        let mut changed = false;
        for (i, (&c, rs)) in self.cands.iter().zip(&self.roots).enumerate() {
            if self.verified & (1u64 << i) == 0
                && rs.iter().flatten().any(|r| d.contains(r))
                && !kept[c - head]
            {
                kept[c - head] = true;
                changed = true;
            }
        }
        self.revised |= changed;
        changed
    }

    /// A check passed: what it carried is cleared everywhere.
    fn verify(&mut self, t: u64) {
        self.verified |= t;
        for v in &mut self.taint {
            *v &= !t;
        }
    }

    /// Register `x` read by an op that is not arithmetic: what taints it
    /// keeps its own check — its maker if that is a deferral (which then
    /// clears the rest), else each deferral it came from. `true` if that
    /// changed the plan.
    fn observe(&mut self, x: u16, kept: &mut [bool], head: usize) -> bool {
        let t = self.taint.get(x as usize).copied().unwrap_or(0);
        if t == 0 {
            return false;
        }
        let maker = self.maker[x as usize];
        if self.cands.contains(&maker) {
            kept[maker - head] = true;
        } else {
            for (i, &c) in self.cands.iter().enumerate() {
                if t & (1u64 << i) != 0 {
                    kept[c - head] = true;
                }
            }
        }
        self.revised = true;
        true
    }

    /// The stretch ends: every deferral must have been cleared, and every
    /// register live on entry to it must still hold its value up to its
    /// last covering check; then its plan is recorded. `true` if that
    /// changed the plan (a deferral keeps its check).
    fn close(
        &mut self,
        r: &Region,
        kept: &mut [bool],
        plan: &mut DeferPlan,
        head: usize,
        live: &dyn Fn(usize, u16) -> bool,
        is_float: &dyn Fn(usize) -> bool,
    ) -> bool {
        let n = self.cands.len();
        let all = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
        let mut changed = self.revised;
        if self.revised {
            // (Judged again on the next walk.)
        } else if all & !self.verified != 0 {
            for (i, &c) in self.cands.iter().enumerate() {
                if self.verified & (1u64 << i) == 0 {
                    kept[c - head] = true;
                }
            }
            changed = true;
        } else if let (Some(first), Some(last)) = (self.first, self.last) {
            // Where a leave from `first..=last` restarts: the first deferred
            // op itself when nothing from there on writes a register live
            // there (the ops before it ran checked), else the stretch's
            // start (whose own such writes split stretches). A register
            // live at the restart whose SSE register is handed on while
            // the stretch may still leave: stored to the register file by
            // the arithmetic op that ends its interval, just before that
            // op (only there: other ops are not this module's to emit).
            let restart = |at: usize| {
                if at != self.start
                    && self
                        .wrote
                        .iter()
                        .any(|&(pc, x)| at <= pc && pc <= last && live(at, x))
                {
                    return None;
                }
                let lost: Vec<&Slot> = r
                    .slots
                    .iter()
                    .filter(|s| {
                        s.start <= at && at <= s.end && s.end < last && s.dirty && live(at, s.reg)
                    })
                    .collect();
                (!lost.iter().any(|s| !is_float(s.end))).then_some((at, lost))
            };
            let Some((start, lost)) = restart(first).or_else(|| restart(self.start)) else {
                for &c in &self.cands {
                    kept[c - head] = true;
                }
                let n_regs = self.taint.len();
                *self = Self::new(n_regs);
                return true;
            };
            {
                plan.kind
                    .extend(self.cands.iter().map(|&c| (c, DEFER_SKIP)));
                plan.kind
                    .extend(self.covers.iter().map(|c| (c.pc, DEFER_COVER)));
                plan.covers.append(&mut self.covers);
                plan.spans.push((first, last, start));
                plan.saves
                    .extend(lost.iter().map(|s| (s.end, s.reg, s.xmm)));
                plan.saves.extend(
                    self.root_saves
                        .iter()
                        .map(|&(pc, x, k)| (pc, x, r.slots[k].xmm)),
                );
            }
        }
        let n_regs = self.taint.len();
        *self = Self::new(n_regs);
        changed
    }
}

/// Grows the innermost candidate loops `cands` into **loop nests**: an outer
/// loop `head..=end` (its back-edge the unconditional `Jump` at `end`) whose
/// every op is a region op and whose every other backward branch is the
/// back-edge of a loop nested in it that is itself a candidate (or a nest),
/// with no catch entry inside and no branch from outside into its body, is
/// promoted as one region: the outer loop's registers stay in their SSE
/// registers across the inner loops, whose entries and exits are then plain
/// in-region branches. Only call-free nests (a call would store and reload
/// the outer registers around it); a nest of numeric ops alone, with no
/// generic op, too ([`numnest_enabled`]): its integer version then spans the
/// nest. The outermost qualifying loop wins. Returns the regions to plan as
/// `(head, end, inner back-edges)`.
#[allow(clippy::type_complexity)]
fn plan_nests(
    ops: &[GenericOp],
    bytecode: &[Op],
    catches: &[usize],
    cands: Vec<(usize, usize)>,
    sa: &[u8],
) -> Vec<(usize, usize, Vec<(usize, usize)>)> {
    // The back-edges of the body, innermost first.
    let mut backs: Vec<(usize, usize)> = ops
        .iter()
        .enumerate()
        .filter_map(|(e, op)| match *op {
            GenericOp::Jump { target: h } if h < e => Some((h, e)),
            _ => None,
        })
        .collect();
    let simple =
        |cands: &[(usize, usize)]| cands.iter().map(|&(h, e)| (h, e, Vec::new())).collect();
    if backs.len() < 2 {
        return simple(&cands);
    }
    backs.sort_by_key(|&(h, e)| e - h);
    // Every branch of the body, as `(from, to)`.
    let branches: Vec<(usize, usize)> = ops
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| match *op {
            GenericOp::Jump { target } | GenericOp::JumpIfFalse { target, .. } => {
                Some((pc, target))
            }
            GenericOp::PushHandler { target, .. } => Some((pc, target)),
            _ => None,
        })
        .collect();
    let generic_loop = |h: usize, e: usize| {
        // (A push's fallback call, in its guard diamond's fallback arm.)
        let arms = cold_arms(ops, bytecode, h, e);
        let push_arm = |pc: usize| {
            push_fallback_op(&bytecode[pc]) && arms.iter().any(|&(_, f, j)| (f..j).contains(&pc))
        };
        (numnest_enabled()
            || (h..=e).any(|pc| generic_region_op(&ops[pc], &bytecode[pc], sa_at(sa, pc))))
            && !(h..=e).any(|pc| {
                region_call_in(&ops[pc], &bytecode[pc], sa_at(sa, pc), true)
                    && !push_arm(pc)
                    && !throw_tail(ops, bytecode, pc)
            })
    };
    // Per back-edge (as in `backs`): the inner back-edges of the nest it heads.
    let mut nest: Vec<Option<Vec<(usize, usize)>>> = vec![None; backs.len()];
    for i in 0..backs.len() {
        let (head, end) = backs[i];
        let body = head..=end;
        if !body
            .clone()
            .all(|pc| region_op_ok(&ops[pc], &bytecode[pc], sa_at(sa, pc)))
            || catches.iter().any(|c| body.contains(c))
            || branches
                .iter()
                .any(|&(f, t)| !body.contains(&f) && t > head && t <= end)
            || !generic_loop(head, end)
        {
            continue;
        }
        // Every other backward branch: a nested loop's (a candidate or a
        // nest), properly inside.
        let mut inner: Vec<(usize, usize)> = Vec::new();
        let mut ok = true;
        for &(f, t) in &branches {
            if f == end || !body.contains(&f) || t > f {
                continue;
            }
            let edge = (t, f);
            let jump = matches!(ops[f], GenericOp::Jump { .. });
            let nested = cands.contains(&edge) && generic_loop(t, f)
                || backs[..i]
                    .iter()
                    .position(|&b| b == edge)
                    .and_then(|k| nest[k].as_ref())
                    .is_some();
            if !jump || t <= head || !nested {
                ok = false;
                break;
            }
            inner.push(edge);
        }
        if ok && !inner.is_empty() {
            nest[i] = Some(inner);
        }
    }
    // The outermost nests, then the candidates outside them.
    let mut out: Vec<(usize, usize, Vec<(usize, usize)>)> = Vec::new();
    for i in (0..backs.len()).rev() {
        let (h, e) = backs[i];
        if let Some(inner) = &nest[i]
            && !out.iter().any(|&(oh, oe, _)| oh <= e && h <= oe)
        {
            out.push((h, e, inner.clone()));
        }
    }
    if out.is_empty() {
        return simple(&cands);
    }
    for &(h, e) in &cands {
        if !out.iter().any(|&(oh, oe, _)| oh <= e && h <= oe) {
            out.push((h, e, Vec::new()));
        }
    }
    out.sort_by_key(|x| x.0);
    out
}

/// The operands of a region op the numeric emitter computes with
/// `float_bin` into `dst`: `(a, b, commutes)`.
/// Whether region op `op` (bytecode `bc`) computes over Numbers in SSE
/// registers: its registers are worth promoting ([`plan_regions`]).
fn numeric_op(op: &GenericOp, bc: &Op) -> bool {
    match op {
        GenericOp::Add { .. }
        | GenericOp::NumAdd { .. }
        | GenericOp::Lt { .. }
        | GenericOp::Compare { .. }
        | GenericOp::StrictEq { .. }
        | GenericOp::ToNumeric { .. }
        | GenericOp::Step { .. }
        | GenericOp::Arith { .. }
        | GenericOp::ValueBin { .. } => true,
        GenericOp::Interp { .. } => matches!(bc, Op::Neg { .. } | Op::BitNot { .. }),
        GenericOp::CallMethod { .. } | GenericOp::CallWithMethod { .. } => {
            super::inline_math(bc).is_some() || int_math_op(bc).is_some()
        }
        _ => false,
    }
}

fn float_bin_operands(op: &GenericOp, dst: u16) -> Option<(u16, u16, bool)> {
    match *op {
        GenericOp::Add { dst: d, a, b } | GenericOp::NumAdd { dst: d, a, b, .. } if d == dst => {
            Some((a, b, true))
        }
        GenericOp::Arith { dst: d, a, b, op } if d == dst => match op {
            crate::nbvm::GA_MUL => Some((a, b, true)),
            crate::nbvm::GA_SUB | crate::nbvm::GA_DIV => Some((a, b, false)),
            _ => None,
        },
        _ => None,
    }
}

/// [`float_bin_operands`] whatever the result: `(dst, a, b, commutes)`.
fn float_bin_folds(op: &GenericOp) -> Option<(u16, u16, u16, bool)> {
    let dst = match *op {
        GenericOp::Add { dst, .. }
        | GenericOp::NumAdd { dst, .. }
        | GenericOp::Arith { dst, .. } => dst,
        _ => return None,
    };
    float_bin_operands(op, dst).map(|(a, b, c)| (dst, a, b, c))
}

/// A loop's **invariant prefix** ([`plan_licm`]): ops `head..stop` of the
/// loop `head..=end` (its header's first ops, before any branch) compute
/// the same values every iteration, into registers `regs` that no other op
/// of the loop writes. A speculative region's integer version runs them
/// once per entry into the loop (falling into its header) and its
/// back-edge goes to `stop`, past them; their registers' int intervals span
/// the whole loop (`int32::plan`).
#[derive(Clone, Debug)]
struct Licm {
    head: usize,
    end: usize,
    stop: usize,
    regs: Vec<u16>,
}

/// Whether op `op` may stand in a loop whose invariant prefix reads an
/// element or a length ([`plan_licm`]): it writes no heap state (no store,
/// no call), so an element it did not write keeps its value.
fn licm_quiet_op(op: &Op) -> bool {
    matches!(
        op,
        Op::LoadConst { .. }
            | Op::Move { .. }
            | Op::Add { .. }
            | Op::AddValue { .. }
            | Op::Sub { .. }
            | Op::Mul { .. }
            | Op::Div { .. }
            | Op::Mod { .. }
            | Op::Neg { .. }
            | Op::BitNot { .. }
            | Op::ValueBin { .. }
            | Op::ToNumeric { .. }
            | Op::Step { .. }
            | Op::Lt { .. }
            | Op::Compare { .. }
            | Op::StrictEq { .. }
            | Op::Not { .. }
            | Op::Jump { .. }
            | Op::JumpIfFalse { .. }
            | Op::GetKey { .. }
            | Op::ArrayLen { .. }
            | Op::LoadGlobal { .. }
            | Op::CheckTdz { .. }
    )
}

/// The **invariant prefixes** ([`Licm`]) of the loops `loops` (a region's
/// own and its inner ones): from each header on, while no branch lands in
/// between, ops that compute a value from registers the loop does not write
/// (or that the prefix computed before) — constants, copies, `+ - *`, and
/// element and `.length` reads when no op of the loop writes heap state
/// ([`licm_quiet_op`]) — into a register that op alone writes in the loop
/// and that is not live into its header. `target`: whether a branch may
/// land at a pc. (The integer version keeps only the ones whose results
/// are int registers, reading hoisted views or arrays: `NumGen::new`.)
fn plan_licm(
    bytecode: &[Op],
    loops: &[(usize, usize)],
    arms: &[(usize, usize, usize)],
    target: &dyn Fn(usize) -> bool,
    live: &dyn Fn(usize, u16) -> bool,
) -> Vec<Licm> {
    let in_arm = |pc: usize| arms.iter().any(|&(_, f, e)| (f..e).contains(&pc));
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let mut out = Vec::new();
    for &(h, e) in loops {
        // (An outer loop's too, unless `KATAAN_JIT_OUTERLICM=0`: an entry at
        // the header of a loop inside it, from the plain copy, skips its
        // prefix, so that entry loads the prefix's registers, which the
        // copy computed in this iteration of the outer loop and no op of
        // the loop writes again, `int32::NumGen::int_inner_entry`.)
        if !outer_licm_enabled()
            && loops
                .iter()
                .any(|&(h2, e2)| (h2, e2) != (h, e) && h <= h2 && e2 <= e)
        {
            continue;
        }
        let Some(body) = bytecode.get(h..=e) else {
            continue;
        };
        let writes = |r: u16, d: &mut Vec<u16>, u: &mut Vec<u16>| {
            body.iter()
                .filter(|op| {
                    def_use(op, d, u);
                    let mut hit = d.contains(&r) || written_reg(op) == Some(r);
                    for_each_write(op, &mut |w| hit |= w == r);
                    hit
                })
                .count()
        };
        let quiet = body.iter().all(licm_quiet_op);
        let mut regs: Vec<u16> = Vec::new();
        let mut q = h;
        while q < e {
            if (q > h && target(q)) || in_arm(q) {
                break;
            }
            let op = &bytecode[q];
            let ok_op = match op {
                Op::LoadConst { .. }
                | Op::Move { .. }
                | Op::ToNumeric { .. }
                | Op::Add { .. }
                | Op::AddValue { .. }
                | Op::Sub { .. }
                | Op::Mul { .. } => true,
                Op::GetKey { obj, key, .. } => quiet && obj != key,
                Op::ArrayLen { .. } => quiet,
                _ => false,
            };
            if !ok_op {
                break;
            }
            def_use(op, &mut d, &mut u);
            let (Some(&dst), uses) = (d.first(), u.clone()) else {
                break;
            };
            if d.len() != 1
                || uses.contains(&dst)
                || live(h, dst)
                || regs.contains(&dst)
                || writes(dst, &mut d, &mut u) != 1
                || !uses
                    .iter()
                    .all(|&x| regs.contains(&x) || writes(x, &mut d, &mut u) == 0)
            {
                break;
            }
            regs.push(dst);
            q += 1;
        }
        if !regs.is_empty() {
            out.push(Licm {
                head: h,
                end: e,
                stop: q,
                regs,
            });
        }
    }
    out
}

/// The property reads of loop body `head..=end` whose value a register
/// already holds, for the loop's speculative version ([`Spec`]): `(pc,
/// src)` for a `GetProp` of `obj.key` after a `GetProp` of the same register's
/// `key` (into `src`) or a `SetProp` of it (of `src`), with neither register
/// written since, and since then only ops that write no property: register
/// ops, reads, branches out of the loop, and writes of other keys.
///
/// In that version every property op takes its inline path or leaves for the
/// plain copy before it has done anything (a getter, a setter, an add, a
/// miss), and no Rust code runs: the earlier op's value is the object's own
/// data property (no prototype walk is inline), and only those inline stores
/// change a property's value. Nothing else in the list can change an
/// object's own property or make it an accessor (a `SetElem` / global write
/// might, so either ends what is known), so the later read yields that very
/// value.
///
/// Likewise a captured binding's read (`CellGet`) after one of the same cell
/// register, with neither register written since: in that version nothing
/// writes a binding cell (a `CellSet` is a call, `region_call_in`). And a
/// `CheckTdz` of a register already checked (or a copy of one, unwritten
/// since) is listed as `(pc, src)` too: it has nothing to check.
fn plan_reuse(ops: &[GenericOp], bytecode: &[Op], head: usize, end: usize) -> Vec<(usize, u16)> {
    // (object register, key, register holding its value).
    let mut avail: Vec<(u16, &str, u16)> = Vec::new();
    // (cell register, register holding its value).
    let mut cells: Vec<(u16, u16)> = Vec::new();
    // Registers known not to hold the TDZ sentinel.
    let mut checked: Vec<u16> = Vec::new();
    let mut out = Vec::new();
    let (mut d, mut u) = (Vec::new(), Vec::new());
    // The body's in-body branch targets (an arm's end, a loop nest's inner
    // headers and exits) are joins: nothing is known there.
    let mut joins: Vec<usize> = Vec::new();
    for op in ops.get(head..=end).unwrap_or(&[]) {
        if let GenericOp::Jump { target } | GenericOp::JumpIfFalse { target, .. } = *op
            && target > head
            && target <= end
        {
            joins.push(target);
        }
    }
    for pc in head..end.min(ops.len()) {
        let (Some(op), Some(bc)) = (ops.get(pc), bytecode.get(pc)) else {
            break;
        };
        if joins.contains(&pc) {
            avail.clear();
            cells.clear();
            checked.clear();
        }
        match (op, bc) {
            (GenericOp::CellGet { .. }, Op::CellGet { dst, cell }) => {
                let (dst, cell) = (*dst, *cell);
                let hit = cells.iter().find(|e| e.0 == cell).map(|e| e.1);
                if let Some(src) = hit
                    && src != dst
                {
                    out.push((pc, src));
                }
                let known = hit.is_some_and(|src| checked.contains(&src));
                avail.retain(|e| e.0 != dst && e.2 != dst);
                cells.retain(|e| e.0 != dst && e.1 != dst);
                checked.retain(|&x| x != dst);
                if known {
                    checked.push(dst);
                }
                if hit.is_none() && cell != dst {
                    cells.push((cell, dst));
                }
                continue;
            }
            (GenericOp::CheckTdz { .. }, Op::CheckTdz { src }) => {
                if checked.contains(src) {
                    out.push((pc, *src));
                } else {
                    checked.push(*src);
                }
                continue;
            }
            (GenericOp::GetProp { .. }, Op::GetProp { dst, obj, key }) => {
                let (dst, obj) = (*dst, *obj);
                let hit = avail
                    .iter()
                    .find(|e| e.0 == obj && e.1 == key.as_str())
                    .map(|e| e.2);
                if let Some(src) = hit
                    && src != dst
                {
                    out.push((pc, src));
                }
                avail.retain(|e| e.0 != dst && e.2 != dst);
                cells.retain(|e| e.0 != dst && e.1 != dst);
                checked.retain(|&x| x != dst);
                if hit.is_none() && obj != dst {
                    avail.push((obj, key.as_str(), dst));
                }
            }
            (
                GenericOp::SetProp { .. },
                Op::SetProp { obj, key, src } | Op::SetPropStrict { obj, key, src },
            ) => {
                avail.retain(|e| e.1 != key.as_str());
                avail.push((*obj, key.as_str(), *src));
            }
            (
                GenericOp::Const { .. }
                | GenericOp::Move { .. }
                | GenericOp::Nop
                | GenericOp::Add { .. }
                | GenericOp::NumAdd { .. }
                | GenericOp::Arith { .. }
                | GenericOp::Lt { .. }
                | GenericOp::Compare { .. }
                | GenericOp::StrictEq { .. }
                | GenericOp::ValueBin { .. }
                | GenericOp::Not { .. }
                | GenericOp::ToNumeric { .. }
                | GenericOp::Step { .. }
                | GenericOp::CheckTdz { .. }
                | GenericOp::GetElem { .. }
                | GenericOp::ArrayLen { .. }
                | GenericOp::JumpIfFalse { .. },
                _,
            ) => {
                def_use(bc, &mut d, &mut u);
                avail.retain(|e| !d.contains(&e.0) && !d.contains(&e.2));
                cells.retain(|e| !d.contains(&e.0) && !d.contains(&e.1));
                checked.retain(|x| !d.contains(x));
            }
            (GenericOp::CallMethod { .. }, _) if super::inline_math(bc).is_some() => {
                def_use(bc, &mut d, &mut u);
                avail.retain(|e| !d.contains(&e.0) && !d.contains(&e.2));
                cells.retain(|e| !d.contains(&e.0) && !d.contains(&e.1));
                checked.retain(|x| !d.contains(x));
            }
            (
                GenericOp::Interp { .. },
                Op::LoadGlobal { .. }
                | Op::RequireObjectCoercible { .. }
                | Op::Neg { .. }
                | Op::BitNot { .. }
                | Op::IterNext { .. },
            ) => {
                def_use(bc, &mut d, &mut u);
                avail.retain(|e| !d.contains(&e.0) && !d.contains(&e.2));
                cells.retain(|e| !d.contains(&e.0) && !d.contains(&e.1));
                checked.retain(|x| !d.contains(x));
            }
            _ => {
                avail.clear();
                cells.clear();
                checked.clear();
            }
        }
    }
    out
}

/// The arithmetic a speculative region runs on Numbers only (see [`Spec`]):
/// each op's inline code computes a Number from Number operands, and any
/// other operand takes its slow path, which the speculation replaces by
/// leaving for the plain copy.
fn spec_num_op(op: &Op) -> bool {
    use crate::nbvm::{VB_BIT_AND, VB_USHR};
    match op {
        Op::Add { .. }
        | Op::AddValue { .. }
        | Op::Sub { .. }
        | Op::Mul { .. }
        | Op::Div { .. }
        | Op::Mod { .. }
        | Op::ToNumeric { .. }
        | Op::Step { .. }
        | Op::Neg { .. }
        | Op::BitNot { .. } => true,
        Op::ValueBin { op, .. } => (VB_BIT_AND..=VB_USHR).contains(op),
        _ => false,
    }
}

/// [`transfer`] under the speculation: a [`spec_num_op`]'s result is a
/// Number, and so is an `ArrayLen`'s (its fast path's array length: its
/// slow path, like every one of the fast version, leaves for the copy).
fn spec_transfer(op: &Op, s: &mut [u8]) {
    if let Op::ArrayLen { dst, .. } = op
        && let Some(x) = s.get_mut(*dst as usize)
    {
        *x = T_NUM;
        return;
    }
    if spec_num_op(op)
        && let Some(d) = written_reg(op)
        && let Some(x) = s.get_mut(d as usize)
    {
        *x = T_NUM;
        return;
    }
    transfer(op, s);
}

/// One op of a speculative region's straight-line body, `pc`, under the
/// speculation: [`spec_transfer`], plus what the fast version's continuing
/// past the op proves.
///
/// - A [`spec_num_op`] takes its inline path only on Number operands: every
///   other operand takes its slow path, which in the fast version leaves for
///   the plain copy ([`NumGen::stub`]). So past it each register it read
///   holds a Number (until written again): a later op reading one needs no
///   type guard.
/// - A property read the fast version replaces by a copy ([`plan_reuse`])
///   yields the copied register's value, so it has that register's type.
/// - A read of a carried binding ([`plan_carried_globals`]) yields what
///   the register carrying it holds there (the fast version's every read
///   of the binding finds it equal to that register, which its entry loads
///   from the binding and its one store stores), so it has that register's
///   type.
fn spec_step(op: &Op, pc: usize, r: &Region, fields: &[Option<(u64, u32)>], s: &mut [u8]) {
    // A numeric element read ([`plan_num_reads`]).
    if let Op::GetKey { dst, .. } = op
        && r.num_reads.contains(&pc)
    {
        spec_transfer(op, s);
        if let Some(x) = s.get_mut(*dst as usize) {
            *x = T_NUM;
        }
        return;
    }
    if let Op::GetProp { dst, .. } | Op::CellGet { dst, .. } = op
        && let Some(&(_, src)) = r.reuse.iter().find(|x| x.0 == pc)
        && let Some(&t) = s.get(src as usize)
        && let Some(x) = s.get_mut(*dst as usize)
    {
        *x = t;
        return;
    }
    if let Op::LoadGlobal { dst, name, .. } = op
        && let Some(g) = r.gcarry.iter().find(|g| &g.0 == name)
        && let Some(&t) = s.get(g.1 as usize)
        && let Some(x) = s.get_mut(*dst as usize)
    {
        *x = t;
        return;
    }
    // A Number-only slot of a compiled-in layout ([`Spec::fields`]).
    if let Op::GetProp { dst, .. } = op
        && fields.get(pc).is_some_and(Option::is_some)
        && let Some(x) = s.get_mut(*dst as usize)
    {
        *x = T_NUM;
        return;
    }
    spec_transfer(op, s);
    // `Math.f(x…)` computed inline: past it (in the fast version every other
    // case — another method, a non-Number argument — leaves for the copy)
    // each argument and the result are Numbers.
    if let Op::CallMethod { dst, args, .. } | Op::CallWithMethod { dst, args, .. } = op
        && (super::inline_math(op).is_some() || super::inline_math_got(op).is_some())
    {
        for &r in args.iter().chain(core::iter::once(dst)) {
            if let Some(x) = s.get_mut(r as usize) {
                *x = T_NUM;
            }
        }
        return;
    }
    if spec_num_op(op) {
        let (mut d, mut u) = (Vec::new(), Vec::new());
        def_use(op, &mut d, &mut u);
        for r in u {
            if let Some(x) = s.get_mut(r as usize) {
                *x = T_NUM;
            }
        }
    }
}

/// The **numeric element reads** of region `r` ([`Region::num_reads`]): the
/// element reads (`a[i]` into a register other than its operands') outside
/// its guard diamonds' fallback arms whose value every op of the region
/// that reads it takes as a Number in a fast version (arithmetic, a
/// [`spec_num_op`], or an inline `Math.f(x)` call's argument: their every
/// other case leaves for the plain copy) and which is not live into the
/// header. A fast version takes such a read's value as a Number: a path of
/// the read that may find another value (an array's element, a property's)
/// checks it, and leaves for the copy when it is none, which would leave at
/// its first reader anyway; a typed-array view's element is a Number. Off
/// with `KATAAN_JIT_NUMREAD=0`.
fn plan_num_reads(r: &Region, ops: &[GenericOp], bytecode: &[Op]) -> Vec<usize> {
    if !numread_enabled() || !r.generic {
        return Vec::new();
    }
    let (head, end) = (r.head, r.end.min(ops.len().saturating_sub(1)));
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let mut out = Vec::new();
    for (pc, op) in ops.iter().enumerate().take(end + 1).skip(head) {
        let (GenericOp::GetElem { .. }, Some(&Op::GetKey { dst, obj, key })) =
            (op, bytecode.get(pc))
        else {
            continue;
        };
        if dst == obj || dst == key || r.is_cold(pc) || r.live_head.contains(&dst) {
            continue;
        }
        let mut strong = 0usize;
        let mut ok = true;
        for (q, op) in bytecode.iter().enumerate().take(end + 1).skip(head) {
            def_use(op, &mut d, &mut u);
            if !u.contains(&dst) {
                continue;
            }
            let numeric = spec_num_op(op)
                || matches!(op, Op::CallMethod { args, recv, .. } | Op::CallWithMethod { args, recv, .. }
                    if *recv != dst && args.contains(&dst)
                        && (super::inline_math(op).is_some() || super::inline_math_got(op).is_some()));
            if !numeric {
                ok = false;
                break;
            }
            if !r.is_cold(q) {
                strong += 1;
            }
        }
        if ok && strong > 0 {
            out.push(pc);
        }
    }
    out
}

/// Whether numeric element reads ([`plan_num_reads`]) are planned: unless
/// `KATAAN_JIT_NUMREAD=0`. Read once per process.
fn numread_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_NUMREAD").is_none_or(|v| v != "0"))
}

/// Plans region `r`'s speculative double version ([`Spec`]): for a region of
/// generic ops (and no integer version) whose body makes no call. Its body
/// may branch inside itself (an `if`, `&&` / `||`, `?:`, a `continue` or an
/// early exit, a loop nest's inner loops): the facts then come from a
/// dataflow over the body's branches, a register's at a join being what
/// every edge into it agrees on ([`spec_nest_rows`]), and a leave for the
/// plain copy from inside an arm resumes at its op there, the copy's own
/// branches staying in the copy (`NumGen::branch_label`).
/// A loop-carried register an arithmetic op reads is assumed (and checked at
/// entry) to be a Number when the static types do not prove it, unless the
/// loop itself may leave a non-Number in it.
#[cfg(test)]
fn plan_spec(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    types: &Types,
    n_regs: usize,
    fields: &[Option<(u64, u32)>],
) -> Option<Spec> {
    plan_spec_sa(r, ops, bytecode, types, n_regs, fields, &[])
}

/// [`plan_spec`] with [`NumEnv::alloc_inline`] (`sa`).
fn plan_spec_sa(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    types: &Types,
    n_regs: usize,
    fields: &[Option<(u64, u32)>],
    sa: &[u8],
) -> Option<Spec> {
    let (head, end) = (r.head, r.end);
    if !r.generic || (r.int.is_some() && !r.spec_int) || end >= ops.len() || end >= bytecode.len() {
        return None;
    }
    let len = end - head + 1;
    if len.saturating_mul(n_regs) > MAX_STATE {
        return None;
    }
    // Whether the body branches inside itself (an `if`, `&&`, `?:`, a
    // `continue`, a loop nest's inner loops).
    let mut branches = false;
    for (pc, op) in ops.iter().enumerate().take(end + 1).skip(head) {
        // (A guard diamond's fallback arm is not in the fast version.)
        if r.is_cold(pc) {
            continue;
        }
        if region_call_in(op, &bytecode[pc], sa_at(sa, pc), !r.loops.is_empty())
            && !throw_tail(ops, bytecode, pc)
        {
            if specalloc_log() {
                std::eprintln!(
                    "[specalloc] region {head}..={end}: no spec, op {pc} calls: {op:?} / {:?}",
                    bytecode[pc]
                );
            }
            return None;
        }
        let t = match *op {
            GenericOp::Jump { target } | GenericOp::JumpIfFalse { target, .. } => target,
            GenericOp::PushHandler { .. } => return None,
            _ => continue,
        };
        // A guard diamond's test, and its fast arm's jump to the join.
        if r.cold.iter().any(|&(test, fallback, join)| {
            (pc, t) == (test, fallback) || (pc + 1, t) == (fallback, join)
        }) {
            continue;
        }
        // (An in-body branch of the fast version stays in it, the plain
        // copy's in the copy, `NumGen::branch_label`.)
        if pc != end && (head..=end).contains(&t) {
            branches = true;
        }
    }
    let (mut d, mut u) = (Vec::new(), Vec::new());
    let mut written = vec![false; n_regs];
    let mut num_read = vec![false; n_regs];
    for op in &bytecode[head..=end] {
        def_use(op, &mut d, &mut u);
        for &x in &d {
            if let Some(w) = written.get_mut(x as usize) {
                *w = true;
            }
        }
        if spec_num_op(op) {
            for &x in &u {
                if let Some(w) = num_read.get_mut(x as usize) {
                    *w = true;
                }
            }
        }
    }
    let mut assumed: Vec<u16> = r
        .live_head
        .iter()
        .copied()
        .filter(|&x| num_read[x as usize] && types.get(head, x) != T_NUM)
        .collect();
    // And a carried binding's register ([`plan_carried_globals`]) whose
    // reads feed the arithmetic (`s += x` on a top-level `s`): checked once
    // at the entry, which loads it from the binding, it is a Number at
    // every read, so no read needs its own check (the back-edge's
    // condition below holds it to coming back a Number).
    if gcarry_types_enabled() {
        for (name, src, _) in &r.gcarry {
            let feeds = bytecode[head..=end].iter().any(|o| {
                matches!(o, Op::LoadGlobal { name: n, dst, .. }
                    if n == name && num_read.get(*dst as usize).copied().unwrap_or(false))
            });
            if feeds && types.get(head, *src) != T_NUM && !assumed.contains(src) {
                assumed.push(*src);
            }
        }
    }
    loop {
        let mut cur: Vec<u8> = (0..n_regs).map(|x| types.get(head, x as u16)).collect();
        for &x in &assumed {
            cur[x as usize] = T_NUM;
        }
        let mut rows = Vec::with_capacity(len * n_regs);
        if !branches {
            for (i, op) in bytecode[head..=end].iter().enumerate() {
                rows.extend_from_slice(&cur);
                // (The fast arm's jump skips the fallback arm: its join
                // is reached with the fast arm's state.)
                if !r.is_cold(head + i) {
                    spec_step(op, head + i, r, fields, &mut cur);
                }
            }
        } else {
            cur = spec_nest_rows(r, ops, bytecode, n_regs, fields, cur, &mut rows);
        }
        // `cur` is the back-edge's state: an assumed register the loop writes
        // must come back a Number.
        let before = assumed.len();
        assumed.retain(|&x| !written[x as usize] || cur[x as usize] == T_NUM);
        if assumed.len() == before {
            let mut facts: Vec<(u64, u64)> = Vec::new();
            for (pc, op) in bytecode.iter().enumerate().take(end + 1).skip(head) {
                // (A read the fast version replaces by a copy reads no slot.)
                if r.reuse.iter().any(|x| x.0 == pc) {
                    continue;
                }
                if let Some(&Some((addr, slot))) = fields.get(pc)
                    && matches!(op, Op::GetProp { .. })
                {
                    match facts.iter_mut().find(|f| f.0 == addr) {
                        Some(f) => f.1 |= 1 << slot,
                        None => facts.push((addr, 1 << slot)),
                    }
                }
            }
            return Some(Spec {
                types: rows,
                checks: assumed,
                fields: facts,
            });
        }
    }
}

/// A **hoisted array**: the frame slots (`rbp`-relative) where a
/// speculative loop's fast version keeps what its entry check found about
/// an array a register holds ([`plain_views_ok`]): the register's value
/// (`held`; the throw sentinel, which no register holds, when it is not an
/// array without side-table state), the array's element count (`len`, and
/// as a Number `lend`) and the address of its first element (`base`). An element read or `.length`
/// on a register holding exactly `held` then needs no walk.
///
/// They stay right from that check to the back-edge: the fast version of a
/// region [`plain_views_ok`] admits changes no array's elements' count or
/// place (its element writes are inline in-bounds stores over no hole, it
/// has no `length` store and no call, every slow path leaves for the plain
/// copy), and nothing else runs there; every
/// way back into it (the loop's entry, a back-edge poll's return, an inner
/// header's entry from the copy) checks afresh, as for a hoisted typed-array
/// view (`super::typed::ViewSlots`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ArraySlots {
    pub(crate) held: i32,
    pub(crate) len: i32,
    pub(crate) base: i32,
    /// The element count as a Number (`f64` bits): `.length`'s value.
    pub(crate) lend: i32,
    /// Nonzero when a store of any value into the array needs nothing of
    /// the write barrier (no incremental marking runs, and the array is
    /// young or due a whole rescan by its next minor collection): only
    /// Rust code changes either, as for a run-proved store
    /// (`X64Assembler::p_barrier_check_proving`), and none runs between
    /// the entry check and the back-edge.
    pub(crate) wb: i32,
}

/// Whether speculative region `r`'s fast version may keep hoisted arrays
/// ([`ArraySlots`]): every op in it is one that cannot change an array's
/// element count or storage — reads, arithmetic, branches, element writes
/// (inline only in bounds over no hole), property writes of keys that are
/// neither `length` nor an array index (an array's named property lives
/// apart from its elements; an inline write is to an ordinary object
/// anyway), cell and binding reads and writes, and inline `Math` calls —
/// and it reads elements or `.length` at all.
fn plain_views_ok(r: &Region, ops: &[GenericOp], bytecode: &[Op]) -> bool {
    let index_like = |k: &str| k == "length" || k.parse::<u32>().is_ok();
    let mut reads = false;
    for pc in r.head..=r.end {
        // (A guard diamond's fallback arm is not in the fast version: its
        // test leaves for the plain copy, whose next entry hoists afresh.)
        if r.is_cold(pc) {
            continue;
        }
        let ok = match (ops[pc], &bytecode[pc]) {
            (GenericOp::GetElem { .. } | GenericOp::ArrayLen { .. }, _) => {
                reads = true;
                true
            }
            // (A `new` whose object a `throw` throws: a leave.)
            (GenericOp::Construct { .. }, _) if throw_tail(ops, bytecode, pc) => true,
            // (A return leaves the region.)
            (GenericOp::Ret { .. }, _) => true,
            (GenericOp::CallWithMethod { .. }, bc) => super::inline_math_got(bc).is_some(),
            // (Its inline store is in bounds and to no hole: a value
            // changes, never the count or the storage.)
            (GenericOp::SetElem { .. }, _) => true,
            (
                GenericOp::SetProp { .. },
                Op::SetProp { key, .. } | Op::SetPropStrict { key, .. },
            ) => !index_like(key.as_str()),
            (GenericOp::SetProp { .. }, _) => false,
            // (An append in place leaves when its receiver is a hoisted
            // array, `NumGen::push_held_checks`: it changes no hoisted
            // array's count, and moves no array's elements.)
            (GenericOp::CallMethod { .. }, bc) => {
                super::inline_math(bc).is_some() || spec_push_op(bc)
            }
            // An array iteration's step (by index, it reads the element;
            // anything else leaves for the plain copy).
            (GenericOp::Interp { .. }, Op::IterNext { iter, next, .. })
                if usize::from(*next) == usize::from(*iter) + 1 =>
            {
                reads = true;
                true
            }
            (
                GenericOp::Interp { .. },
                Op::LoadGlobal { .. }
                | Op::StoreGlobal { .. }
                | Op::Neg { .. }
                | Op::BitNot { .. }
                | Op::RequireObjectCoercible { .. },
            ) => true,
            // A string switch's case pick, a compare with a short literal,
            // a literal's word, a `throw`: inline reads, every other path
            // (a helper, the interpreter's op) a leave in the fast version
            // (`generic_region_op`).
            (
                GenericOp::Interp { .. },
                Op::SwitchStr { .. }
                | Op::StrEqConst { .. }
                | Op::NewString { .. }
                | Op::Throw { .. }
                | Op::FreshArrayIterPlain { .. },
            ) => true,
            (
                GenericOp::Const { .. }
                | GenericOp::Add { .. }
                | GenericOp::Move { .. }
                | GenericOp::GetProp { .. }
                | GenericOp::GetMethod { .. }
                | GenericOp::Arith { .. }
                | GenericOp::Lt { .. }
                | GenericOp::Compare { .. }
                | GenericOp::NumAdd { .. }
                | GenericOp::StrictEq { .. }
                | GenericOp::ValueBin { .. }
                | GenericOp::Not { .. }
                | GenericOp::Jump { .. }
                | GenericOp::JumpIfFalse { .. }
                | GenericOp::CheckTdz { .. }
                | GenericOp::ToNumeric { .. }
                | GenericOp::Step { .. }
                | GenericOp::ArrGet { .. }
                | GenericOp::CellGet { .. }
                | GenericOp::CellSet { .. }
                | GenericOp::PlainPrims { .. }
                | GenericOp::Nop
                | GenericOp::InlineGuard { .. }
                | GenericOp::InlineLeave,
                _,
            ) => true,
            _ => false,
        };
        if !ok {
            if specalloc_log() {
                std::eprintln!(
                    "[specalloc] region {}..={}: no hoisted arrays, op {pc}: {:?} / {:?}",
                    r.head,
                    r.end,
                    ops[pc],
                    bytecode[pc]
                );
            }
            return false;
        }
    }
    reads
}

/// The most typed-array views a speculative region hoists (three or four
/// frame slots and an entry check each): a sparse matrix product's row
/// pointers, columns, values, input and output.
const MAX_VIEWS: usize = 6;

/// Where a hoisted view's entry check finds the register's value
/// ([`plan_views`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewSrc {
    /// No op of the region writes the register: its value at entry is its
    /// value throughout (so an access needs no compare).
    Fixed,
    /// Only reads of one global binding the region never writes (the
    /// `LoadGlobal` at this pc among them) write it: the binding's value,
    /// which every such read in the fast version yields.
    Global(usize),
    /// Reads of captured variables or properties write it: its value at
    /// entry, likely what they read again.
    Held,
    /// Only copies of this register, which no op of the region writes,
    /// write it (`win[n++] = x` evaluates its receiver into a temporary
    /// first): that register's value at entry, which every copy yields.
    Alias(u16),
}

/// Whether the element access feedback (`ic::elem_fb`) of region `r`'s
/// element reads and writes on register `v` says it never held a
/// typed-array view (`typed`), or never a plain array (`!typed`): each of
/// those sites saw something, and none that kind of receiver. Its hoisted
/// view (or array) would then only cost its entry check and a compare per
/// access. A hint only.
fn feedback_rules_out(r: &Region, bytecode: &[Op], v: u16, typed: bool) -> bool {
    use crate::ic::elem_fb;
    let mut any = false;
    for (pc, op) in bytecode.iter().enumerate().take(r.end + 1).skip(r.head) {
        let obj = match op {
            Op::GetKey { obj, .. } | Op::SetKey { obj, .. } | Op::SetKeyStrict { obj, .. } => *obj,
            _ => continue,
        };
        if obj != v {
            continue;
        }
        let f = super::typed::site_kind(pc);
        let ruled_out = if typed {
            matches!(
                f,
                elem_fb::ARR_INT
                    | elem_fb::ARR_NUM
                    | elem_fb::ARR_FRAC
                    | elem_fb::ARR_ANY
                    | elem_fb::OTHER
            )
        } else {
            elem_fb::typed_kind(f).is_some() || f == elem_fb::OTHER
        };
        if !ruled_out {
            return false;
        }
        any = true;
    }
    any
}

/// The receivers speculative region `r`'s fast version keeps a **hoisted
/// view** of (`super::typed::ViewSlots`): the registers its element reads,
/// element writes and `.length` reads are on, found from the ops that name
/// them: each must be one known to leave the register alone (an element op
/// on it, or one whose only write is to another register) or, for a
/// register the region may write ([`ViewSrc`]), a read of a global
/// binding, a captured variable or a property into it — else the register
/// is not hoisted.
fn plan_views(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    n_regs: usize,
    iters: bool,
) -> Vec<(u16, ViewSrc)> {
    // (Per register: the deepest loop of the nest an access of it is in.)
    let mut regs: Vec<u16> = Vec::new();
    let mut depth: Vec<usize> = Vec::new();
    for (pc, op) in ops.iter().enumerate().take(r.end + 1).skip(r.head) {
        let recv = match (*op, &bytecode[pc]) {
            (GenericOp::GetElem { obj, .. } | GenericOp::SetElem { obj, .. }, _) => obj,
            (GenericOp::ArrayLen { arr, .. }, _) => arr,
            // (With `iters`: the array a step by index reads.)
            (GenericOp::Interp { .. }, &Op::IterNext { iter, next, .. })
                if iters && usize::from(next) == usize::from(iter) + 1 =>
            {
                next
            }
            _ => continue,
        };
        let d = r.loops.iter().filter(|&&(h, e)| h <= pc && pc <= e).count();
        if (recv as usize) >= n_regs {
            continue;
        }
        match regs.iter().position(|&x| x == recv) {
            Some(i) => depth[i] = depth[i].max(d),
            None => {
                regs.push(recv);
                depth.push(d);
            }
        }
    }
    // Past `MAX_VIEWS`, those an inner loop of a nest reads go first (a
    // stable sort: otherwise in order of first access).
    let mut order: Vec<usize> = (0..regs.len()).collect();
    order.sort_by_key(|&i| core::cmp::Reverse(depth[i]));
    let regs: Vec<u16> = order.into_iter().map(|i| regs[i]).collect();
    let body = &bytecode[r.head..=r.end];
    let mut out = Vec::new();
    for v in regs {
        // The ops that may write `v`: each must be a read of a binding,
        // a captured variable or a property into it.
        let mut writers = Vec::new();
        let mut ok = true;
        for (i, op) in body.iter().enumerate() {
            let leaves = match op {
                Op::GetKey { dst, .. } | Op::ArrayLen { dst, .. } | Op::GetProp { dst, .. }
                    if *dst != v =>
                {
                    true
                }
                // (A compound element assignment's check of its receiver,
                // `a[i] -= x`, writes nothing.)
                Op::SetKey { .. }
                | Op::SetKeyStrict { .. }
                | Op::JumpIfFalse { .. }
                | Op::RequireObjectCoercible { .. } => true,
                // (A step writes its value, `done` and cursor registers.)
                Op::IterNext {
                    dst, done, iter, ..
                } => *dst != v && *done != v && *iter != v,
                _ => written_reg(op).is_some_and(|d| d != v),
            };
            if leaves || !op_regs(op).contains(&v) {
                continue;
            }
            match op {
                Op::LoadGlobal { dst, .. } | Op::CellGet { dst, .. } if *dst == v => {
                    writers.push(r.head + i);
                }
                Op::GetProp { dst, obj, .. } if *dst == v && *obj != v => writers.push(r.head + i),
                Op::Move { dst, src } if *dst == v && *src != v && (*src as usize) < n_regs => {
                    writers.push(r.head + i);
                }
                _ => ok = false,
            }
        }
        if !ok {
            continue;
        }
        // Copies of one register the region never writes.
        let copied = |pc: usize| match bytecode[pc] {
            Op::Move { src, .. } => Some(src),
            _ => None,
        };
        let alias = writers.first().and_then(|&w| copied(w)).filter(|&s| {
            writers.iter().all(|&w| copied(w) == Some(s))
                && !body.iter().any(|op| {
                    let mut hit = false;
                    for_each_write(op, &mut |d| hit |= d == s);
                    hit
                })
        });
        // (Copies of one register that only reads of one global binding
        // write: their reads, as far as the binding goes, `ViewSrc::Global`.)
        let copied_global = writers.first().and_then(|&w| copied(w)).and_then(|s| {
            if !writers.iter().all(|&w| copied(w) == Some(s)) {
                return None;
            }
            let mut loads = (r.head..=r.end).filter(|&pc| {
                let mut hit = false;
                for_each_write(&bytecode[pc], &mut |d| hit |= d == s);
                hit || written_reg(&bytecode[pc]) == Some(s)
            });
            let first = loads.next()?;
            let Op::LoadGlobal { name: n, dst, .. } = &bytecode[first] else {
                return None;
            };
            (*dst == s
                && loads.all(|pc| {
                    matches!(&bytecode[pc], Op::LoadGlobal { name, dst, .. } if name == n && *dst == s)
                }))
            .then_some(first)
        });
        let src = match (writers.first(), alias) {
            (None, _) => ViewSrc::Fixed,
            (Some(_), Some(s)) => ViewSrc::Alias(s),
            (Some(&first), None) => {
                // One global binding the region never writes: its value
                // throughout the fast version (no Rust code runs there).
                let name = |pc: usize| match &bytecode[pc] {
                    Op::LoadGlobal { name, .. } => Some(name.as_str()),
                    _ => None,
                };
                let first = copied_global.unwrap_or(first);
                let writers: Vec<usize> = match copied_global {
                    Some(_) => (r.head..=r.end)
                        .filter(|&pc| matches!(&bytecode[pc], Op::LoadGlobal { .. }))
                        .filter(|&pc| name(pc) == name(first))
                        .collect(),
                    None => writers,
                };
                match name(first) {
                    Some(n)
                        if writers.iter().all(|&w| name(w) == Some(n))
                            && !body.iter().any(
                                |op| matches!(op, Op::StoreGlobal { name: m, .. } if m == n),
                            ) =>
                    {
                        ViewSrc::Global(first)
                    }
                    _ => ViewSrc::Held,
                }
            }
        };
        out.push((v, src));
    }
    out.truncate(MAX_VIEWS);
    out
}

/// [`plan_spec`]'s in-state rows for region `r`, whose body branches inside
/// itself (into `rows`), its entry state `entry`: a forward dataflow over
/// the body to a fixpoint, each join (an `if`'s end, a loop nest's inner
/// header or exit) taking the [`join`] of its incoming edges' states, so a
/// fact holds there only if it holds on every edge. Returns the state the
/// back-edges carry to the header.
fn spec_nest_rows(
    r: &Region,
    ops: &[GenericOp],
    bytecode: &[Op],
    n_regs: usize,
    fields: &[Option<(u64, u32)>],
    entry: Vec<u8>,
    rows: &mut Vec<u8>,
) -> Vec<u8> {
    let (head, end) = (r.head, r.end);
    let len = end - head + 1;
    rows.clear();
    rows.resize(len * n_regs, T_BOT);
    rows[..n_regs].copy_from_slice(&entry);
    let mut back = vec![T_BOT; n_regs];
    let mut cur = vec![T_BOT; n_regs];
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..len {
            let pc = head + i;
            cur.copy_from_slice(&rows[i * n_regs..(i + 1) * n_regs]);
            if cur.iter().all(|&t| t == T_BOT) && n_regs > 0 {
                continue;
            }
            // (Not in the fast version: a guard diamond's fallback arm, and
            // its test's branch there.)
            if r.is_cold(pc) {
                continue;
            }
            spec_step(&bytecode[pc], pc, r, fields, &mut cur);
            let (falls, target) = match ops[pc] {
                GenericOp::Jump { target } => (false, Some(target)),
                GenericOp::JumpIfFalse { .. } if r.cold.iter().any(|c| c.0 == pc) => (true, None),
                GenericOp::JumpIfFalse { target, .. } => (true, Some(target)),
                _ => (true, None),
            };
            let mut flow = |to: usize, rows: &mut Vec<u8>, changed: &mut bool| {
                if to == head {
                    for (b, &c) in back.iter_mut().zip(&cur) {
                        *b = join(*b, c);
                    }
                } else if to > head && to <= end {
                    let row = &mut rows[(to - head) * n_regs..(to - head + 1) * n_regs];
                    for (x, &c) in row.iter_mut().zip(&cur) {
                        let j = join(*x, c);
                        if j != *x {
                            *x = j;
                            *changed = true;
                        }
                    }
                }
            };
            if falls && pc < end {
                flow(pc + 1, rows, &mut changed);
            }
            if let Some(t) = target {
                flow(t, rows, &mut changed);
            }
        }
    }
    back
}

/// The register a region op writes (region ops write at most one, `dst`).
fn written_reg(op: &Op) -> Option<u16> {
    match op {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::Add { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::Lt { dst, .. }
        | Op::Compare { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::Step { dst, .. }
        | Op::Neg { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::Not { dst, .. }
        | Op::LoadGlobal { dst, .. } => Some(*dst),
        _ => None,
    }
}

// --- encoders (SSE / GPR forms with arbitrary registers) ---

impl X64Assembler {
    /// Before a `call`: stores the promoted registers the call brackets (see
    /// `X64Assembler::set_call_spill`).
    pub(super) fn spill_before_call(&mut self) {
        for i in 0..self.call_spill.len() {
            let (x, d, store) = self.call_spill[i];
            if store {
                self.movsd_mem_x(d, x);
            }
        }
    }

    /// After a `call`: reloads the promoted registers it brackets (the SSE
    /// registers are caller-saved, and the call may have changed the values,
    /// e.g. a collection relocating a handle).
    pub(super) fn reload_after_call(&mut self) {
        for i in 0..self.call_spill.len() {
            let (x, d, _) = self.call_spill[i];
            self.movsd_x_mem(x, d);
        }
        self.recheck_globals_after_call();
    }

    /// After a `call`, for the [`call_globals`](NumGen::call_globals) slots:
    /// when the global binding epoch is not the one the region noted, notes
    /// it and drops the validated binding addresses. Clobbers only `r11`
    /// (and the flags), so the call's result in `rax` survives.
    fn recheck_globals_after_call(&mut self) {
        let Some((&noted, slots)) = self.call_globals.split_first() else {
            return;
        };
        let slots = slots.to_vec();
        let keep = self.new_label();
        self.g_load_abs(
            super::call_seq::r::R11,
            crate::env::global_binding_epoch_addr() as u64,
        );
        self.raw(&[0x4c, 0x3b, 0x9d]); // cmp r11, [rbp + noted]
        self.raw(&noted.to_le_bytes());
        self.jcc(CC_E, keep);
        self.raw(&[0x4c, 0x89, 0x9d]); // mov [rbp + noted], r11
        self.raw(&noted.to_le_bytes());
        for d in slots {
            self.mov_frame_zero(d);
        }
        self.bind(keep);
    }

    /// Appends raw instruction bytes.
    pub(super) fn raw(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    /// `[pfx] [REX] 0F opc /r` with `reg`/`rm` registers (mod = 11).
    fn sse_rr_w(&mut self, pfx: u8, w: bool, opc: u8, reg: u8, rm: u8) {
        self.code.push(pfx);
        let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2) | (rm >> 3);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code
            .extend_from_slice(&[0x0f, opc, 0xc0 | ((reg & 7) << 3) | (rm & 7)]);
    }

    /// An SSE `xmm(reg), xmm(rm)` op.
    fn sse_rr(&mut self, pfx: u8, opc: u8, reg: u8, rm: u8) {
        self.sse_rr_w(pfx, false, opc, reg, rm);
    }

    /// `[pfx] [REX] 0F opc /r` with `[rbx + disp32]` (the register file).
    fn sse_rm(&mut self, pfx: u8, w: bool, opc: u8, reg: u8, disp: i32) {
        self.code.push(pfx);
        let rex = 0x40 | (u8::from(w) << 3) | ((reg >> 3) << 2);
        if rex != 0x40 {
            self.code.push(rex);
        }
        self.code.extend_from_slice(&[0x0f, opc]);
        self.modrm_disp(0x80 | ((reg & 7) << 3) | 3, disp, true);
    }

    /// A hoisted array's entry check ([`ArraySlots`]): when the value (a
    /// register at a frame displacement, or a global binding through its
    /// validated address) is an array without side-table state, it, its
    /// element count and its first element's address go to `s`'s slots;
    /// else `held` gets the receiver cache's empty key, which no register
    /// holds, and the count `0` (so a bounds check alone rejects every
    /// index: [`NumGen::hoisted_array_known`]).
    /// Clobbers `rax`, `rcx`, `r8`, `r9`, `r11`, `xmm0` (and, unpinned,
    /// `rdx` / `r10`).
    pub(super) fn p_hoist_array(
        &mut self,
        l: &super::JitLayout,
        realm: i32,
        from: super::typed::HoistFrom,
        s: ArraySlots,
    ) {
        use super::call_seq::r;
        let none = self.new_label();
        let done = self.new_label();
        self.p_arena(realm, &l.props);
        match from {
            super::typed::HoistFrom::Reg(d) => self.load_rax(d),
            super::typed::HoistFrom::Binding(slot) => {
                self.g_load(r::RAX, r::RBP, slot);
                self.g_load(r::RAX, r::RAX, 0);
            }
        }
        self.p_is_handle(r::RCX, none);
        self.p_slot_rooted(l, r::RCX, none);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_array_disc);
        self.jne(none);
        self.p_array_plain(l, realm, false, none);
        self.g_store(r::RBP, s.held, r::RAX);
        self.p_arr_len_ptr(l); // r8 = the count, r11 = the first element
        self.g_store(r::RBP, s.len, r::R8);
        self.g_store(r::RBP, s.base, r::R11);
        self.cvtsi2sd_x_gpr(0, r::R8);
        self.movq_gpr_x(r::RAX, 0);
        self.g_store(r::RBP, s.lend, r::RAX);
        // Whether its stores need nothing of the write barrier (`wb`).
        let spare = self.new_label();
        let no_wb = self.new_label();
        self.g_load(r::R11, r::R15, realm);
        self.g_cmp_byte_imm(r::R11, l.props.marking, 0);
        self.g_jcc(super::call_seq::cc::NE, no_wb);
        self.g_cmp_byte_imm(r::RCX, l.props.off_slot_age, crate::gc::OLD_AGE);
        self.g_jcc(super::call_seq::cc::B, spare);
        self.p_test_byte_imm(r::RCX, l.props.off_slot_dirty, crate::heap::JIT_DIRTY_WHOLE);
        self.g_jcc(super::call_seq::cc::NE, spare);
        self.bind(no_wb);
        self.g_movabs(r::RAX, 0);
        self.g_store(r::RBP, s.wb, r::RAX);
        self.jmp(done);
        self.bind(spare);
        self.g_movabs(r::RAX, 1);
        self.g_store(r::RBP, s.wb, r::RAX);
        self.jmp(done);
        self.bind(none);
        self.g_movabs(r::RAX, super::RECV_CACHE_EMPTY as i64 as u64);
        self.g_store(r::RBP, s.held, r::RAX);
        self.g_movabs(r::RAX, 0);
        self.g_store(r::RBP, s.len, r::RAX);
        self.g_store(r::RBP, s.wb, r::RAX);
        self.bind(done);
    }

    /// A row fill (`Region::fills`): [`p_hoist_array`](Self::p_hoist_array)
    /// of the value in `rax`, the arena pinned, touching only `rax`, `rcx`,
    /// `r11` and `xmm0`; the array's stores always take the write barrier's
    /// path (`wb` `0`).
    pub(super) fn p_fill_array(&mut self, l: &super::JitLayout, realm: i32, s: ArraySlots) {
        use super::call_seq::r;
        debug_assert!(self.pinned());
        let none = self.new_label();
        let done = self.new_label();
        self.p_is_handle(r::RCX, none);
        self.p_slot_rooted(l, r::RCX, none);
        self.cmp_byte_at_rcx_imm(l.off_cell_tag, l.cell_array_disc);
        self.jne(none);
        self.p_array_plain(l, realm, false, none);
        self.g_store(r::RBP, s.held, r::RAX);
        // (As `p_arr_len_ptr`, the count in `rax`.)
        self.p_load8(r::RAX, r::RCX, l.off_arr_inline_len);
        self.g_lea(r::R11, r::RCX, l.off_arr_inline);
        self.g_cmp_byte_reg_imm(r::RAX, crate::cell::ARRAY_ON_HEAP);
        self.g_cmove_mem(r::RAX, r::RCX, l.off_arr_len);
        self.g_cmove_mem(r::R11, r::RCX, l.off_arr_ptr);
        self.g_store(r::RBP, s.len, r::RAX);
        self.g_store(r::RBP, s.base, r::R11);
        self.cvtsi2sd_x_gpr(0, r::RAX);
        self.code.push(0xf2);
        self.g_mem(false, &[0x0f, 0x11], 0, r::RBP, s.lend); // movsd [rbp + lend], xmm0
        self.g_store_imm32(r::RBP, s.wb, 0);
        self.jmp(done);
        self.bind(none);
        self.g_movabs(r::RAX, super::RECV_CACHE_EMPTY as i64 as u64);
        self.g_store(r::RBP, s.held, r::RAX);
        self.g_store_imm32(r::RBP, s.len, 0);
        self.g_store_imm32(r::RBP, s.wb, 0);
        self.bind(done);
    }

    /// `movsd xmm(x), [rbp + disp32]` (a native frame slot).
    pub(super) fn movsd_x_frame(&mut self, x: u8, disp: i32) {
        self.code.push(0xf2);
        if x >= 8 {
            self.code.push(0x44);
        }
        self.code
            .extend_from_slice(&[0x0f, 0x10, 0x85 | ((x & 7) << 3)]);
        self.code.extend_from_slice(&disp.to_le_bytes());
    }

    /// The label of the code's constant word `value` (each once).
    fn const_word(&mut self, value: u64) -> Label {
        match self.consts.iter().find(|c| c.0 == value) {
            Some(&(_, l)) => l,
            None => {
                let l = self.new_label();
                self.consts.push((value, l));
                l
            }
        }
    }

    /// `cmp rax, [rip + c]`, `c` the constant word `value` (no scratch
    /// register, a `movabs` fewer).
    pub(super) fn cmp_rax_const(&mut self, value: u64) {
        let c = self.const_word(value);
        self.code.extend_from_slice(&[0x48, 0x3b, 0x05]);
        self.emit_rel32(c);
    }

    /// `cmp gpr, [rip + c]`, `c` the constant word `value` (as
    /// [`cmp_rax_const`](Self::cmp_rax_const), any general-purpose register).
    pub(super) fn cmp_gpr_const(&mut self, gpr: u8, value: u64) {
        let c = self.const_word(value);
        self.code
            .extend_from_slice(&[0x48 | ((gpr >> 3) & 1) << 2, 0x3b, ((gpr & 7) << 3) | 5]);
        self.emit_rel32(c);
    }

    /// `[pfx] [REX.R] 0F opc xmm(x), [rip + c]`, `c` a constant word with the
    /// value `value` (placed after the code, each once, as
    /// `handle::p_rip_const`'s).
    pub(super) fn sse_rip_const(&mut self, pfx: u8, opc: u8, x: u8, value: u64) {
        let c = self.const_word(value);
        self.code.push(pfx);
        if x >= 8 {
            self.code.push(0x44);
        }
        // ModRM mod=00 rm=101: [rip + disp32], the disp32 ending the
        // instruction (so it resolves as a jump's `rel32` does).
        self.code
            .extend_from_slice(&[0x0f, opc, ((x & 7) << 3) | 5]);
        self.emit_rel32(c);
    }

    /// `F2 [REX.R] 0F opc` with `xmm(x)` and `[rax]` (`10` load, `11` store).
    fn sse_mem_rax(&mut self, opc: u8, x: u8) {
        self.code.push(0xf2);
        if x >= 8 {
            self.code.push(0x44);
        }
        self.code.extend_from_slice(&[0x0f, opc, (x & 7) << 3]);
    }

    /// Likewise with `[rcx]`.
    fn sse_mem_rcx(&mut self, opc: u8, x: u8) {
        self.code.push(0xf2);
        if x >= 8 {
            self.code.push(0x44);
        }
        self.code
            .extend_from_slice(&[0x0f, opc, ((x & 7) << 3) | 1]);
    }

    /// `movsd xmm(x), [rbx + disp]`.
    fn movsd_x_mem(&mut self, x: u8, disp: i32) {
        self.sse_rm(0xf2, false, 0x10, x, disp);
    }

    /// `movsd [rbx + disp], xmm(x)`.
    pub(crate) fn movsd_mem_x(&mut self, disp: i32, x: u8) {
        self.sse_rm(0xf2, false, 0x11, x, disp);
    }

    /// `movapd xmm(d), xmm(s)`.
    fn movapd_xx(&mut self, d: u8, s: u8) {
        if d != s {
            self.sse_rr(0x66, 0x28, d, s);
        }
    }

    /// `movq gpr, xmm(x)`.
    fn movq_gpr_x(&mut self, gpr: u8, x: u8) {
        self.sse_rr_w(0x66, true, 0x7e, x, gpr);
    }

    /// `movq xmm(x), gpr`.
    fn movq_x_gpr(&mut self, x: u8, gpr: u8) {
        self.sse_rr_w(0x66, true, 0x6e, x, gpr);
    }

    /// `cvttsd2si gpr, xmm(x)` (64-bit).
    fn cvttsd2si_gpr_x(&mut self, gpr: u8, x: u8) {
        self.sse_rr_w(0xf2, true, 0x2c, gpr, x);
    }

    /// `xorpd xmm(x), xmm(x); cvtsi2sd xmm(x), gpr` (64-bit source; the zeroing
    /// breaks the false dependency on `x`'s old value).
    fn cvtsi2sd_x_gpr(&mut self, x: u8, gpr: u8) {
        self.sse_rr(0x66, 0x57, x, x);
        self.sse_rr_w(0xf2, true, 0x2a, x, gpr);
    }

    /// `mov gpr, [rbx + disp]` (rax / rcx / rdx).
    fn mov_gpr_mem(&mut self, gpr: u8, disp: i32) {
        let start = self.code.len();
        self.code.extend_from_slice(&[0x48, 0x8b]);
        self.modrm_disp(0x80 | ((gpr & 7) << 3) | 3, disp, false);
        self.note_load(start, gpr & 7, 3, disp);
    }

    /// `mov [rbx + disp], gpr` (rax / rcx / rdx).
    fn mov_mem_gpr(&mut self, disp: i32, gpr: u8) {
        self.code.extend_from_slice(&[0x48, 0x89]);
        self.modrm_disp(0x80 | ((gpr & 7) << 3) | 3, disp, false);
        self.note_store(3, disp, gpr & 7);
    }

    /// `cmp gpr, r11` (rax / rcx / rdx).
    fn cmp_gpr_r11(&mut self, gpr: u8) {
        self.code.extend_from_slice(&[0x4c, 0x39, 0xd8 | (gpr & 7)]);
    }

    /// `cmp qword [rbp + disp32], imm8` (a native frame slot).
    pub(super) fn cmp_frame_imm8(&mut self, disp: i32, imm: i8) {
        self.code.extend_from_slice(&[0x48, 0x83]);
        self.modrm_disp(0xbd, disp, false);
        self.code.push(imm as u8);
    }

    /// `mov qword [rbp + disp32], 0` (a native frame slot).
    fn mov_frame_zero(&mut self, disp: i32) {
        self.code.extend_from_slice(&[0x48, 0xc7]);
        self.modrm_disp(0x85, disp, false);
        self.code.extend_from_slice(&0i32.to_le_bytes());
    }

    /// `mov qword [rbp + disp], -1` (`u64::MAX`).
    fn mov_frame_all_ones(&mut self, disp: i32) {
        self.code.extend_from_slice(&[0x48, 0xc7]);
        self.modrm_disp(0x85, disp, false);
        self.code.extend_from_slice(&(-1i32).to_le_bytes());
    }

    /// `jcc rel32` to `label` (`cc` an x86 condition code).
    fn jcc(&mut self, cc: u8, label: Label) {
        self.code.extend_from_slice(&[0x0f, 0x80 | cc]);
        self.emit_rel32(label);
    }

    /// `setcc al`.
    fn setcc_al(&mut self, cc: u8) {
        self.code.extend_from_slice(&[0x0f, 0x90 | cc, 0xc0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiles `src` and returns the proto of function `name`.
    fn proto_of(src: &str, name: &str) -> crate::nbvm::FnProto {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        let funcs = crate::nbvm::compile_program(&program).expect("compile");
        funcs
            .into_iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("no function {name}"))
    }

    /// Compiles `src` as a hosted run does (the bytecode the tier compiles).
    fn hosted_protos(src: &str) -> Vec<crate::nbvm::FnProto> {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        let mut funcs = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut funcs).expect("compile");
        funcs
    }

    /// The pc of the first op of `proto` matching `pred`.
    fn pc_of(proto: &crate::nbvm::FnProto, pred: impl Fn(&Op) -> bool) -> usize {
        proto.ops.iter().position(pred).expect("op present")
    }

    #[test]
    fn inference_proves_numeric_loop_registers() {
        // `i` starts at 0 and only steps; `a * 3` is a Number whatever `a` is;
        // `x + 1` is unknown (`x` is a parameter: a string concatenates).
        let p = proto_of(
            "function f(x){ let a = x, s = 0; for (let i = 0; i < 10; i = i + 1) { s = (s + i * 3) | 0; a = a * 3; } return x + 1; }",
            "f",
        );
        let t = infer(&p.ops, p.n_regs);
        let mul = pc_of(&p, |o| matches!(o, Op::Mul { .. }));
        let Op::Mul { a, .. } = p.ops[mul] else {
            unreachable!()
        };
        assert_eq!(t.get(mul, a), T_NUM, "the loop counter is a Number");
        let or = pc_of(&p, |o| matches!(o, Op::ValueBin { .. }));
        let Op::ValueBin { a: lhs, .. } = p.ops[or] else {
            unreachable!()
        };
        assert_eq!(t.get(or, lhs), T_NUM, "s + i*3 is a Number");
        let cmp = pc_of(&p, |o| matches!(o, Op::Compare { .. } | Op::Lt { .. }));
        let jif = pc_of(&p, |o| matches!(o, Op::JumpIfFalse { .. }));
        let Op::JumpIfFalse { cond, .. } = p.ops[jif] else {
            unreachable!()
        };
        assert!(jif > cmp);
        assert_eq!(t.get(jif, cond), T_BOOL, "a comparison is a boolean");
        let add = p
            .ops
            .iter()
            .rposition(|o| matches!(o, Op::AddValue { .. }))
            .expect("x + 1");
        let Op::AddValue { a: xa, .. } = p.ops[add] else {
            unreachable!()
        };
        assert_eq!(t.get(add, xa), T_ANY, "a parameter is anything");
    }

    #[test]
    fn inference_is_conservative_across_unmodeled_ops_and_catches() {
        // `n` is a Number until an unmodeled op (`typeof`-free, a property get)
        // overwrites it; a catch entry knows nothing.
        let p = proto_of(
            "function f(o){ let n = 1; n = o.k; let r = n * 2; try { r = r + 1; } catch (e) { r = e; } return r; }",
            "f",
        );
        let t = infer(&p.ops, p.n_regs);
        let get = pc_of(&p, |o| matches!(o, Op::GetProp { .. }));
        let Op::GetProp { dst, .. } = p.ops[get] else {
            unreachable!()
        };
        assert_eq!(t.get(get + 1, dst), T_ANY);
        let Some(Op::PushHandler { target, .. }) =
            p.ops.iter().find(|o| matches!(o, Op::PushHandler { .. }))
        else {
            panic!("a try")
        };
        for r in 0..p.n_regs as u16 {
            assert_eq!(t.get(*target, r), T_ANY);
        }
    }

    #[test]
    fn regions_promote_carried_and_temporary_registers() {
        let p = proto_of(
            "function f(){ let a = 0, b = 1.5; for (let i = 0; i < 100; i = i + 1) { a = (a + i * 3) | 0; b = b * 0.5 + 1; } return a + b; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1, "one numeric loop");
        let r = &regions[0];
        assert!(matches!(ops[r.end], GenericOp::Jump { target } if target == r.head));
        let carried: Vec<u16> = r
            .slots
            .iter()
            .filter(|s| s.carried)
            .map(|s| s.reg)
            .collect();
        assert_eq!(carried.len(), 3, "a, b and i are loop-carried: {carried:?}");
        assert!(
            r.slots.iter().any(|s| !s.carried),
            "temporaries share registers"
        );
        // No two slots live at once share an SSE register (a move's source
        // may hand its register to the destination at the move).
        for x in &r.slots {
            for y in &r.slots {
                if !core::ptr::eq(x, y) && x.xmm == y.xmm {
                    let handoff = x.end == y.start
                        && matches!(p.ops[y.start], Op::Move { dst, src } if dst == y.reg && src == x.reg);
                    assert!(
                        x.end < y.start || y.end < x.start || handoff,
                        "overlapping intervals share xmm{}",
                        x.xmm
                    );
                }
            }
        }
        // A loop with a property access is a region of generic ops: the
        // object stays in the register file, the sum is promoted.
        let q = proto_of(
            "function g(o){ let s = 0; for (let i = 0; i < 100; i = i + 1) { s = s + o.x; } return s; }",
            "g",
        );
        let (qops, ..) = crate::jit::lower_nbvm_generic(&q).expect("generic");
        let regions = plan_regions(&qops, &q.ops, &[], q.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        assert!(r.generic);
        let get = pc_of(&q, |o| matches!(o, Op::GetProp { .. }));
        let Op::GetProp { dst, obj, .. } = q.ops[get] else {
            unreachable!()
        };
        // (Its counter may have an integer version, and so may the sum, the
        // field's read then held as an int32 too, checked where it is read:
        // `int32::plan`'s named reads. Never the field alone.)
        let sum = match q.ops[pc_of(&q, |o| matches!(o, Op::AddValue { .. }))] {
            Op::AddValue { dst, .. } => dst,
            _ => unreachable!(),
        };
        assert!(
            r.int
                .as_ref()
                .is_none_or(|p| !p.has_int(dst) || p.has_int(sum))
        );
        assert!(r.slots.iter().all(|s| s.reg != obj), "the object is pinned");
        assert!(
            r.slots.iter().any(|s| s.reg == dst && s.dirty),
            "the field value is promoted (and dirty)"
        );
        // Its speculative version assumes the sum is a Number at entry.
        let t = infer(&q.ops, q.n_regs);
        let sp = plan_spec(r, &qops, &q.ops, &t, q.n_regs, &[]).expect("speculative");
        let add = pc_of(&q, |o| matches!(o, Op::AddValue { .. }));
        let Op::AddValue { a: sum, .. } = q.ops[add] else {
            unreachable!()
        };
        assert!(sp.checks.contains(&sum), "checks {:?}", sp.checks);
        // A branch inside the body: a speculative version too (its facts
        // from the dataflow over the body's branches).
        let b = proto_of(
            "function h(o){ let s = 0; for (let i = 0; i < 100; i = i + 1) { if (o.x > 1) s = s + o.x; } return s; }",
            "h",
        );
        let (bops, ..) = crate::jit::lower_nbvm_generic(&b).expect("generic");
        let regions = plan_regions(&bops, &b.ops, &[], b.n_regs);
        assert_eq!(regions.len(), 1);
        let t = infer(&b.ops, b.n_regs);
        assert!(plan_spec(&regions[0], &bops, &b.ops, &t, b.n_regs, &[]).is_some());
    }

    #[test]
    fn spills_favour_the_inner_loops_arithmetic() {
        // More values live across the inner loop than there are SSE
        // registers: the outer loop's read-only values (and its
        // accumulators) give theirs up, the inner loop's arithmetic keeps
        // them (each temporary of `dx*dx + dy*dy + ...` in a register).
        let p = proto_of(
            "function f(bs, dt){ for (let i = 0; i < bs.length; i = i + 1) { const a = bs[i]; \
             const ax = a.x, ay = a.y, az = a.z, am = a.m, aw = a.w, au = a.u; \
             let avx = a.vx, avy = a.vy, avz = a.vz; \
             for (let j = i + 1; j < bs.length; j = j + 1) { const b = bs[j]; \
             const dx = ax - b.x, dy = ay - b.y, dz = az - b.z; \
             const d2 = dx * dx + dy * dy + dz * dz + aw * au; \
             const mag = dt / (d2 * d2); \
             avx = avx - dx * b.m * mag; avy = avy - dy * b.m * mag; avz = avz - dz * b.m * mag; \
             b.vx = b.vx + dx * am * mag; } a.vx = avx; a.vy = avy; a.vz = avz; } }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        let r = regions
            .iter()
            .find(|r| !r.loops.is_empty())
            .expect("one nest");
        let (h, e) = r.loops[0];
        let promoted = |reg: u16| r.slots.iter().any(|s| s.reg == reg);
        // Every product of the inner body is promoted.
        let products: Vec<u16> = (h..=e)
            .filter_map(|pc| match p.ops[pc] {
                Op::Mul { dst, .. } => Some(dst),
                _ => None,
            })
            .collect();
        assert!(products.len() >= 8);
        for d in &products {
            assert!(promoted(*d), "inner product r{d} promoted");
        }
        // The registers still fit: no two live slots share an SSE register
        // (but an arithmetic result only moved into its operand by the next
        // op, `s = s + t`, which takes that operand's: `fold_float_enabled`).
        let folded = |t: &Slot, m: &Slot| {
            t.end == t.start + 1
                && matches!(p.ops[t.end], Op::Move { dst, src } if dst == m.reg && src == t.reg)
        };
        for x in &r.slots {
            for y in &r.slots {
                if x.reg != y.reg && x.xmm == y.xmm && !folded(x, y) && !folded(y, x) {
                    assert!(
                        x.end < y.start || y.end < x.start || x.end == y.start || y.end == x.start
                    );
                }
            }
        }
    }

    #[test]
    fn nan_checks_merge_into_a_later_one() {
        // `d` and `e` (each from a property read) flow only into `f`, whose
        // operand check before the store stands for theirs; the unused
        // quotient keeps its own check, as does the op whose result the
        // store reads.
        let p = proto_of(
            "function f(xs, k){ let s = 0; for (let i = 0; i < xs.length; i = i + 1) { const o = xs[i]; \
             const d = o.a - 1; const e = o.b * 2; const u = o.c / 3; \
             const g = d * d + e * k; o.out = g + o.out; s = s + d; } return s; }",
            "f",
        );
        let plan = defer_plan(&p);
        let kind = |pc: usize| plan.kind.iter().find(|x| x.0 == pc).map_or(0, |x| x.1);
        let pc_mul2 = pc_of(&p, |o| matches!(o, Op::Mul { .. }));
        let pc_sub1 = pc_of(&p, |o| matches!(o, Op::Sub { .. }));
        let pc_div = pc_of(&p, |o| matches!(o, Op::Div { .. }));
        assert_eq!(kind(pc_sub1), DEFER_SKIP, "{:?}", plan.kind);
        assert_eq!(kind(pc_mul2), DEFER_SKIP, "{:?}", plan.kind);
        assert_eq!(kind(pc_div), 0, "the unused quotient keeps its check");
        // The store's operand: a covering check.
        let store = pc_of(&p, |o| matches!(o, Op::SetProp { .. }));
        assert!(
            plan.kind
                .iter()
                .any(|&(pc, k)| k == DEFER_COVER && pc < store)
        );
        // Every leave from the merged stretch restarts it.
        assert_eq!(plan.spans.len(), 1);
        let (first, last, start) = plan.spans[0];
        assert!(start <= pc_sub1 && first == pc_sub1 && last < store);
        // Its stub tells a Number's NaN by the merged ops' own unproven
        // operands: the reads of `o.a` and `o.b`.
        let read = |key: &str| {
            p.ops.iter().find_map(|o| match o {
                Op::GetProp { dst, key: k, .. } if &**k == key => Some(*dst),
                _ => None,
            })
        };
        assert_eq!(plan.covers.len(), 1);
        let roots = &plan.covers[0].roots;
        for key in ["a", "b"] {
            let r = read(key).expect("read");
            assert!(roots.contains(&r), "{key}: {roots:?}");
        }
    }

    /// The first speculative region of `p`, its merged NaN checks planned.
    fn defer_plan(p: &crate::nbvm::FnProto) -> DeferPlan {
        let (ops, ..) = crate::jit::lower_nbvm_generic(p).expect("generic");
        let mut regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        let types = infer(&p.ops, p.n_regs);
        let r = &mut regions[0];
        r.spec = plan_spec(r, &ops, &p.ops, &types, p.n_regs, &[]);
        assert!(r.spec.is_some());
        let mut is_target = vec![false; p.ops.len() + 1];
        for op in &p.ops {
            if let Op::Jump { target } | Op::JumpIfFalse { target, .. } = op {
                is_target[*target] = true;
            }
        }
        let (words, live) = liveness(&p.ops, p.n_regs, &[]).expect("liveness");
        let live_at =
            |pc: usize, x: u16| live[pc * words + x as usize / 64] & (1u64 << (x % 64)) != 0;
        plan_defer(r, &ops, &p.ops, p.n_regs, &is_target, &live_at)
    }

    #[test]
    fn a_merged_check_needs_its_operands_intact() {
        // `x` held the read the product did not prove, and is written
        // before the sum's check: that check could not tell a Number's NaN
        // from a non-Number there, so the product keeps its own.
        let p = proto_of(
            "function f(xs){ let t = 0; for (let i = 0; i < xs.length; i = i + 1) { const o = xs[i]; \
             let x = o.a; const y = x * 3; x = o.b; const z = y + x; o.out = z; t = t + z; } return t; }",
            "f",
        );
        let plan = defer_plan(&p);
        let mul = pc_of(&p, |o| matches!(o, Op::Mul { .. }));
        assert!(
            plan.kind.iter().all(|&(pc, _)| pc != mul),
            "{:?}",
            plan.kind
        );
    }

    #[test]
    fn loop_nests_promote_across_inner_loops() {
        // A call-free nest of generic loops: one region, its inner
        // back-edge recorded, the outer object and index live across the
        // inner loop held for all of it, and a speculative version.
        let p = proto_of(
            "function f(bs){ let s = 0; for (let i = 0; i < bs.length; i = i + 1) { const a = bs[i]; for (let j = i + 1; j < bs.length; j = j + 1) { s = s + a.x * bs[j].x; } } return s; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let mut regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1, "one nest");
        let types = infer(&p.ops, p.n_regs);
        let r = &mut regions[0];
        assert_eq!(r.loops.len(), 1, "one inner loop");
        let (h, e) = r.loops[0];
        assert!(r.head < h && e < r.end);
        assert!(matches!(ops[e], GenericOp::Jump { target } if target == h));
        // A register live into the inner header covers the whole inner loop.
        let (words, live) = liveness(&p.ops, p.n_regs, &[]).expect("liveness");
        for s in &r.slots {
            let at_h = live[h * words + s.reg as usize / 64] & (1u64 << (s.reg % 64)) != 0;
            if at_h {
                assert!(
                    s.start <= h && s.end >= e,
                    "slot r{} spans the inner loop",
                    s.reg
                );
            }
        }
        r.spec = plan_spec(r, &ops, &p.ops, &types, p.n_regs, &[]);
        assert!(r.spec.is_some(), "the nest has a speculative version");
        // Its inner header's live registers (its entry from the plain
        // copy): the outer object and index among them.
        let at_h = &r
            .live_inner
            .iter()
            .find(|x| x.0 == h)
            .expect("inner header")
            .1;
        for x in at_h {
            assert!(live[h * words + *x as usize / 64] & (1u64 << (x % 64)) != 0);
        }
        assert!(at_h.len() >= 3, "{at_h:?}");
        // An inner loop with a call keeps its own region (no nest).
        let q = proto_of(
            "function g(bs, f){ let s = 0; for (let i = 0; i < bs.length; i = i + 1) { const a = bs[i]; for (let j = 0; j < bs.length; j = j + 1) { s = s + f(a.x); } } return s; }",
            "g",
        );
        let (qops, ..) = crate::jit::lower_nbvm_generic(&q).expect("generic");
        let qr = plan_regions(&qops, &q.ops, &[], q.n_regs);
        assert!(qr.iter().all(|r| r.loops.is_empty()));
    }

    #[test]
    fn element_reads_feeding_arithmetic_are_numeric_reads() {
        // `a[i] * b[i]`: both reads only feed the product, so a fast version
        // takes them as Numbers; `k[i]`, used as a key, is no such read.
        let p = proto_of(
            "function f(a, b, k, o){ let s = 0; for (let i = 0; i < a.length; i = i + 1) { s = s + a[i] * b[i]; s = s + o[k[i]]; } return s; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        let reads = plan_num_reads(r, &ops, &p.ops);
        let keyed: Vec<usize> = (r.head..=r.end)
            .filter(|&pc| matches!(p.ops[pc], Op::GetKey { .. }))
            .collect();
        assert_eq!(keyed.len(), 4);
        let key_of = |pc: usize| match p.ops[pc] {
            Op::GetKey { dst, .. } => dst,
            _ => unreachable!(),
        };
        // The read whose value is the next read's key is not one.
        let as_key = keyed
            .iter()
            .copied()
            .find(|&pc| {
                keyed
                    .iter()
                    .any(|&q| matches!(p.ops[q], Op::GetKey { key, .. } if key == key_of(pc)))
            })
            .expect("a read used as a key");
        assert!(!reads.contains(&as_key));
        assert!(reads.len() >= 2, "{reads:?}");
    }

    #[test]
    fn branchy_loops_have_a_speculative_version() {
        // An `if` / `else` in the body: a speculative version, its liveness
        // recorded, and at the join only what both arms agree on: `x` is a
        // Number on one arm (`i * 0.5`) and an element on the other.
        let p = proto_of(
            "function f(a, strs){ let s = 0; for (let i = 0; i < a.length; i = i + 1) { let x; if (i & 1) x = i * 0.5; else x = strs[i]; s = s + x * 2; } return s; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let mut regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let types = infer(&p.ops, p.n_regs);
        let r = &mut regions[0];
        assert!(r.loops.is_empty() && r.live_words > 0);
        r.spec = plan_spec(r, &ops, &p.ops, &types, p.n_regs, &[]);
        let sp = r.spec.as_ref().expect("a speculative version");
        let n = p.n_regs;
        let muls: Vec<usize> = (r.head..=r.end)
            .filter(|&pc| matches!(p.ops[pc], Op::Mul { .. }))
            .collect();
        assert_eq!(muls.len(), 2);
        let ty = |pc: usize, x: u16| sp.types[(pc - r.head) * n + x as usize];
        // `i * 0.5`, on the first arm: `i` is a Number there.
        let Op::Mul { a: i, .. } = p.ops[muls[0]] else {
            unreachable!()
        };
        assert_eq!(ty(muls[0], i), T_NUM);
        // `x * 2`, past the join: `x` is not.
        let Op::Mul { a: x, .. } = p.ops[muls[1]] else {
            unreachable!()
        };
        assert_ne!(ty(muls[1], x), T_NUM);
    }

    #[test]
    fn inlined_call_loops_have_a_speculative_version() {
        // `t += sq(i % 7) + clamp(i - 20)`, both calls inlined: each guard's
        // test and fallback call form a guard diamond, the fast version has
        // neither, and the inlined bodies' arithmetic is proven.
        let src = "function sq(x){ return x * x; } function clamp(x){ return x < 0 ? 0 : (x > 255 ? 255 : x); } function f(n){ let t = 0; for (let i = 0; i < n; i = i + 1) { t = t + sq(i % 7) + clamp(i - 20); } return t; }";
        let funcs = hosted_protos(src);
        let by = |name: &str| funcs.iter().find(|p| p.name == name).expect("fn");
        let (f, sq, clamp) = (by("f"), by("sq"), by("clamp"));
        let calls: Vec<usize> = (0..f.ops.len())
            .filter(|&pc| matches!(f.ops[pc], Op::CallValue { .. }))
            .collect();
        assert_eq!(calls.len(), 2);
        let e = crate::jit::inline::expand(f, &[], &|pc, _| {
            let callee = if pc == calls[0] { sq } else { clamp };
            alloc::vec![crate::jit::inline::Candidate {
                key: 1 + u64::from(pc == calls[1]),
                proto: callee,
                warm: Vec::new(),
                nested: Vec::new(),
                demote: Vec::new(),
                kinds: Vec::new(),
            }]
        })
        .expect("inlined");
        let mut p = f.clone();
        p.ops = e.ops.into();
        p.n_regs = e.n_regs;
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let mut regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &mut regions[0];
        r.cold = guard_diamonds(r, &ops, &p.ops, &[], &[]);
        assert_eq!(r.cold.len(), 2, "both guards' diamonds");
        for &(test, fallback, join) in &r.cold {
            assert!(matches!(p.ops[test - 1], Op::InlineGuard { .. }));
            assert!(matches!(p.ops[fallback], Op::CallValue { .. }));
            assert_eq!(join, fallback + 1);
        }
        let types = infer(&p.ops, p.n_regs);
        r.spec = plan_spec(r, &ops, &p.ops, &types, p.n_regs, &[]);
        let sp = r.spec.as_ref().expect("a speculative version");
        // `x * x` in `sq`'s body: its operand (the argument `i % 7`) is a
        // Number there.
        let mul = (r.head..=r.end)
            .find(|&pc| matches!(p.ops[pc], Op::Mul { .. }))
            .expect("the inlined multiply");
        let Op::Mul { a, .. } = p.ops[mul] else {
            unreachable!()
        };
        assert_eq!(sp.types[(mul - r.head) * p.n_regs + a as usize], T_NUM);
        // The guards' arguments stay promoted (the guard does not read them).
        let Op::InlineGuard { args, .. } = &p.ops[r.cold[0].0 - 1] else {
            unreachable!()
        };
        assert!(r.slots.iter().any(|s| s.reg == args[0]));
    }

    #[test]
    fn tail_calling_callees_inline_with_their_tail_callee() {
        // `g`'s strict `return h(x + 1)` is a proper tail call; inlined into
        // `f`, it is an ordinary call (`inline::untail`) whose result is
        // `g`'s, and `h` is inlined into it in turn: no call op runs.
        let src = "'use strict'; function h(y){ return y * 2; } function g(x){ return h(x + 1); } function f(n){ let t = 0; for (let i = 0; i < n; i = i + 1) { t = t + g(i); } return t; }";
        let funcs = hosted_protos(src);
        let by = |name: &str| funcs.iter().find(|p| p.name == name).expect("fn");
        let (f, g, h) = (by("f"), by("g"), by("h"));
        let tail = pc_of(g, |o| matches!(o, Op::TailCallValue { .. }));
        assert!(crate::jit::inline::callee_ok(g));
        let call = pc_of(f, |o| matches!(o, Op::CallValue { .. }));
        let e = crate::jit::inline::expand(f, &[], &|pc, _| {
            if pc != call {
                return Vec::new();
            }
            alloc::vec![crate::jit::inline::Candidate {
                key: 1,
                proto: g,
                warm: Vec::new(),
                nested: alloc::vec![(
                    tail,
                    crate::jit::inline::Candidate {
                        key: 2,
                        proto: h,
                        warm: Vec::new(),
                        nested: Vec::new(),
                        demote: Vec::new(),
                        kinds: Vec::new(),
                    }
                )],
                demote: Vec::new(),
                kinds: Vec::new(),
            }]
        })
        .expect("inlined");
        assert!(!e.ops.iter().any(|o| matches!(o, Op::TailCallValue { .. })));
        let guards: Vec<u64> = e
            .ops
            .iter()
            .filter_map(|o| match o {
                Op::InlineGuard { key, .. } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(guards, [1, 2]);
        // Every op `g` and `h` brought maps back to their own pcs.
        for (i, &s) in e.src_of.iter().enumerate() {
            if s != crate::jit::inline::NO_SRC && e.orig_of[i] == u32::MAX {
                let fid = (s >> 32) as usize;
                let pc = (s & 0xffff_ffff) as usize;
                let proto = if fid == 1 { g } else { h };
                assert!(pc < proto.ops.len(), "op {i} from {fid}:{pc}");
            }
        }
        assert!(
            crate::jit::lower_nbvm_generic(&{
                let mut p = f.clone();
                p.ops = e.ops.into();
                p.n_regs = e.n_regs;
                p
            })
            .is_some()
        );
    }

    #[test]
    fn inlined_call_loops_have_an_integer_version() {
        // `t = t + sq(i % 7) + clamp(i - 20)`: the speculative version, and
        // an integer one beside it (planned without the fallback arms,
        // which must be the guard diamonds).
        let src = "function sq(x){ return x * x; } function clamp(x){ return x < 0 ? 0 : (x > 255 ? 255 : x); } function f(n){ let t = 0; for (let i = 0; i < n; i = i + 1) { t = (t + sq(i % 7) + clamp(i - 20)) | 0; } return t; }";
        let funcs = hosted_protos(src);
        let by = |name: &str| funcs.iter().find(|p| p.name == name).expect("fn");
        let (f, sq, clamp) = (by("f"), by("sq"), by("clamp"));
        let calls: Vec<usize> = (0..f.ops.len())
            .filter(|&pc| matches!(f.ops[pc], Op::CallValue { .. }))
            .collect();
        let e = crate::jit::inline::expand(f, &[], &|pc, _| {
            let callee = if pc == calls[0] { sq } else { clamp };
            alloc::vec![crate::jit::inline::Candidate {
                key: 1 + u64::from(pc == calls[1]),
                proto: callee,
                warm: Vec::new(),
                nested: Vec::new(),
                demote: Vec::new(),
                kinds: Vec::new(),
            }]
        })
        .expect("inlined");
        let mut p = f.clone();
        p.ops = e.ops.into();
        p.n_regs = e.n_regs;
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let mut regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &mut regions[0];
        assert!(r.spec_int, "an integer version of the speculative region");
        let plan = r.int.as_ref().expect("planned");
        // The loop counter is an int register.
        let test = (r.head..=r.end)
            .find(|&pc| matches!(p.ops[pc], Op::Compare { .. }))
            .expect("the loop's test");
        let Op::Compare { a: i, .. } = p.ops[test] else {
            unreachable!()
        };
        assert!(plan.has_int(i));
        r.cold = guard_diamonds(r, &ops, &p.ops, &[], &[]);
        let mut cold = r.cold.clone();
        cold.sort_unstable();
        let mut arms = r.arms.clone();
        arms.sort_unstable();
        assert_eq!(cold, arms);
        let types = infer(&p.ops, p.n_regs);
        assert!(plan_spec(r, &ops, &p.ops, &types, p.n_regs, &[]).is_some());
    }

    #[test]
    fn carried_fields_are_planned_only_without_aliasing_writes() {
        // `q.x = q.x + 1`: the read takes the stored register; with a second
        // store of `x` (through another reference), a computed-key store
        // around the back-edge, a different receiver register, or a branch
        // that may skip the store, it does not.
        let plan = |src: &str| {
            let funcs = hosted_protos(src);
            let f = funcs.iter().find(|p| p.name == "f").expect("fn");
            let (ops, ..) = crate::jit::lower_nbvm_generic(f).expect("generic");
            let regions = plan_regions(&ops, &f.ops, &[], f.n_regs);
            regions
                .iter()
                .flat_map(|r| r.fcarry.iter().map(|c| (c.read, c.store)))
                .collect::<Vec<_>>()
        };
        let one = plan(
            "function f(n){ const q = { x: 0 }; for (let i = 0; i < n; i++) { q.x = q.x + 1; } return q.x; }",
        );
        assert_eq!(one.len(), 1);
        assert!(one[0].0 < one[0].1);
        for src in [
            "function f(n){ const q = { x: 0 }; const b = q; for (let i = 0; i < n; i++) { q.x = q.x + 1; b.x = 2; } return q.x; }",
            "function f(n, k){ const q = { x: 0 }; for (let i = 0; i < n; i++) { q.x = q.x + 1; q[k] = 2; } return q.x; }",
            "function f(n){ const q = { x: 0 }; const b = q; for (let i = 0; i < n; i++) { b.x = q.x + 1; } return q.x; }",
            "function f(n){ const q = { x: 0 }; for (let i = 0; i < n; i++) { const t = q.x + 1; if (i & 1) q.x = t; } return q.x; }",
        ] {
            assert!(plan(src).is_empty(), "{src}");
        }
    }

    #[test]
    fn imul_constants_are_their_int32_bits() {
        let c = |v: f64| Op::LoadConst {
            dst: 3,
            value: NanBox::number(v),
        };
        let at = |ops: &[Op], pc| const_int32_bits(&|q| ops.get(q), 0, ops.len() - 1, 3, pc);
        let ops = [c(3432918353.0), Op::Jump { target: 0 }];
        assert_eq!(at(&ops, 1), Some(3432918353u32 as i32));
        let ops = [c(-1.5), Op::Jump { target: 0 }];
        assert_eq!(at(&ops, 1), Some(-1));
        // Two writes, a write after the use, a non-Number: none.
        let ops = [c(1.0), c(2.0), Op::Jump { target: 0 }];
        assert_eq!(at(&ops, 2), None);
        let ops = [Op::Jump { target: 0 }, c(1.0)];
        assert_eq!(at(&ops, 0), None);
        let ops = [c(f64::NAN), Op::Jump { target: 0 }];
        assert_eq!(at(&ops, 1), None);
    }

    #[test]
    fn reciprocal_remainders_are_exact() {
        // `int_mod`'s compiled-in divisor sequences, run here on the same
        // integer semantics, against `%` (truncated) over the whole range.
        let rem = |n: i64, d: u64| -> i64 {
            if d.is_power_of_two() {
                let m = d.trailing_zeros();
                let bias = ((n >> 63) as u64 >> (64 - m)) as i64;
                return n.wrapping_sub(n.wrapping_add(bias) & (d.wrapping_neg() as i64));
            }
            let (magic, shift) = signed_magic(d);
            let mut hi = ((i128::from(n) * i128::from(magic as i64)) >> 64) as i64;
            if (magic as i64) < 0 {
                hi = hi.wrapping_add(n);
            }
            let q = (hi >> shift).wrapping_add((n as u64 >> 63) as i64);
            n.wrapping_sub(q.wrapping_mul(d as i64))
        };
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut ds: Vec<u64> = (2..=300).collect();
        ds.extend([
            1013,
            1000,
            1 << 31,
            (1 << 31) - 1,
            (1 << 30) + 3,
            1_000_000_007,
            641,
        ]);
        for _ in 0..200 {
            ds.push(2 + next() % ((1 << 31) - 1));
        }
        for &d in &ds {
            let di = d as i64;
            let mut ns = alloc::vec![0, 1, -1, di, -di, di - 1, 1 - di, di + 1, -di - 1];
            ns.extend([i64::MAX, i64::MIN, i64::MIN + 1, 1 << 53, -(1 << 53)]);
            for _ in 0..500 {
                let r = next();
                ns.push(r as i64);
                ns.push((r >> 20) as i64 - (1 << 43));
            }
            for n in ns {
                assert_eq!(rem(n, d), n.wrapping_rem(di), "{n} % {d}");
            }
        }
    }

    #[test]
    fn callees_with_guarded_math_calls_inline() {
        // A hosted `Math.imul(…)` over operator arguments compiles to a
        // `PlainPrims` guard diamond, which the splice renumbers.
        let src =
            "function h(x){ x = Math.imul(x ^ (x >>> 16), 0x45d9f3b); return x ^ (x >>> 16); }";
        let funcs = hosted_protos(src);
        let h = funcs.iter().find(|p| p.name == "h").expect("fn");
        assert!(h.ops.iter().any(|o| matches!(o, Op::PlainPrims { .. })));
        assert!(crate::jit::inline::callee_ok(h));
    }

    #[test]
    fn nested_math_calls_are_not_region_calls() {
        // `Math.min(255, Math.max(0, a[i] - 50))`: the outer call's argument
        // is a call, so the compiler could not guard it (a `CallWithMethod`):
        // computed inline (its every other case leaving a fast version), it
        // keeps the loop call-free; a method of another name does not.
        let p = hosted_protos(
            "function f(a, o){ let s = 0; for (let i = 0; i < a.length; i = i + 1) { s = s + Math.min(255, Math.max(0, a[i] - 50)) + o.g(a[i]); } return s; }",
        )
        .into_iter()
        .find(|p| p.name == "f")
        .expect("f");
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let with = |key: &str| {
            p.ops
                .iter()
                .position(|o| matches!(o, Op::CallWithMethod { key: k, .. } if k.as_str() == key))
                .expect("a CallWithMethod")
        };
        let min = with("min");
        assert!(!region_call_in(&ops[min], &p.ops[min], 0, false));
        let g = with("g");
        assert!(region_call_in(&ops[g], &p.ops[g], 0, false));
    }

    #[test]
    fn element_read_loops_have_an_integer_version() {
        // A table CRC: element reads whose values only bitwise ops read,
        // the Uint32 table's element and `c >>> 8` held as their bits.
        let p = proto_of(
            "function f(t, b){ let c = -1; for (let i = 0; i < b.length; i = i + 1) { c = t[(c ^ b[i]) & 255] ^ (c >>> 8); } return c; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        assert!(r.generic && r.int.is_some(), "an integer version");
        // A loop summing elements has no `elems` version (at most a
        // speculative region's, for its counter: `plan_regions`).
        let q = proto_of(
            "function g(a){ let s = 0; for (let i = 0; i < a.length; i = i + 1) { s = s + a[i]; } return s; }",
            "g",
        );
        let (qops, ..) = crate::jit::lower_nbvm_generic(&q).expect("generic");
        let qr = plan_regions(&qops, &q.ops, &[], q.n_regs);
        assert_eq!(qr.len(), 1);
        assert!(qr[0].int.is_none() || qr[0].spec_int);
    }

    #[test]
    fn spec_facts_follow_guarded_operands() {
        // `o.x - o.y` passes only on Numbers: past it the two field values
        // are Numbers, and so is the reused read of `o.x` (a copy of the
        // first). A field read the arithmetic has not seen yet is not.
        let p = proto_of(
            "function f(o){ let s = 0; for (let i = 0; i < 100; i = i + 1) { const d = o.x - o.y; s = s + o.x * d + o.z; } return s; }",
            "f",
        );
        let (ops, ..) = crate::jit::lower_nbvm_generic(&p).expect("generic");
        let regions = plan_regions(&ops, &p.ops, &[], p.n_regs);
        assert_eq!(regions.len(), 1);
        let r = &regions[0];
        let t = infer(&p.ops, p.n_regs);
        let sp = plan_spec(r, &ops, &p.ops, &t, p.n_regs, &[]).expect("speculative");
        let ty = |pc: usize, reg: u16| sp.types[(pc - r.head) * p.n_regs + reg as usize];
        let sub = pc_of(&p, |o| matches!(o, Op::Sub { .. }));
        let Op::Sub { a: x, b: y, .. } = p.ops[sub] else {
            unreachable!()
        };
        assert_eq!(ty(sub, x), T_ANY, "o.x before the subtraction");
        assert_eq!(ty(sub + 1, x), T_NUM, "o.x past it");
        assert_eq!(ty(sub + 1, y), T_NUM, "o.y past it");
        let mul = pc_of(&p, |o| matches!(o, Op::Mul { .. }));
        let Op::Mul { a: x2, .. } = p.ops[mul] else {
            unreachable!()
        };
        assert!(
            r.reuse.iter().any(|&(_, src)| src == x),
            "the second o.x reuses the first: {:?}",
            r.reuse
        );
        assert_eq!(ty(mul, x2), T_NUM, "the reused read of o.x");
        let z = (r.head..=r.end)
            .rev()
            .find_map(|pc| match &p.ops[pc] {
                Op::GetProp { dst, key, .. } if key.as_str() == "z" => Some((pc, *dst)),
                _ => None,
            })
            .expect("o.z");
        assert_eq!(ty(z.0 + 1, z.1), T_ANY, "o.z is unchecked");
    }

    #[test]
    fn join_is_a_lattice() {
        assert_eq!(join(T_BOT, T_NUM), T_NUM);
        assert_eq!(join(T_NUM, T_NUM), T_NUM);
        assert_eq!(join(T_NUM, T_BOOL), T_ANY);
        assert_eq!(join(T_ANY, T_BOT), T_ANY);
    }

    #[test]
    fn sse_encodings() {
        let mut a = X64Assembler::new();
        a.movsd_x_mem(2, 8); // movsd xmm2, [rbx+8]
        assert_eq!(a.code(), &[0xf2, 0x0f, 0x10, 0x53, 8]);
        let mut a = X64Assembler::new();
        a.movsd_mem_x(16, 9); // movsd [rbx+16], xmm9
        assert_eq!(a.code(), &[0xf2, 0x44, 0x0f, 0x11, 0x4b, 16]);
        let mut a = X64Assembler::new();
        a.movq_gpr_x(RCX, 10); // movq rcx, xmm10
        assert_eq!(a.code(), &[0x66, 0x4c, 0x0f, 0x7e, 0xd1]);
        let mut a = X64Assembler::new();
        a.movq_x_gpr(0, RAX); // movq xmm0, rax
        assert_eq!(a.code(), &[0x66, 0x48, 0x0f, 0x6e, 0xc0]);
        let mut a = X64Assembler::new();
        a.cvttsd2si_gpr_x(RCX, 12); // cvttsd2si rcx, xmm12
        assert_eq!(a.code(), &[0xf2, 0x49, 0x0f, 0x2c, 0xcc]);
        let mut a = X64Assembler::new();
        a.sse_rr(0xf2, 0x59, 0, 15); // mulsd xmm0, xmm15
        assert_eq!(a.code(), &[0xf2, 0x41, 0x0f, 0x59, 0xc7]);
        let mut a = X64Assembler::new();
        a.sse_mem_rax(0x10, 9); // movsd xmm9, [rax]
        assert_eq!(a.code(), &[0xf2, 0x44, 0x0f, 0x10, 0x08]);
        let mut a = X64Assembler::new();
        a.sse_mem_rcx(0x11, 3); // movsd [rcx], xmm3
        assert_eq!(a.code(), &[0xf2, 0x0f, 0x11, 0x19]);
        let mut a = X64Assembler::new();
        a.mov_gpr_mem(RDX, 24); // mov rdx, [rbx+24]
        assert_eq!(a.code(), &[0x48, 0x8b, 0x53, 24]);
    }
}
