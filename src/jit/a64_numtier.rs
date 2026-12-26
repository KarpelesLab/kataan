//! The aarch64 numeric tier (`ROADMAP.md` §2.1, as the x86-64 tier's
//! `numeric`): **loop regions** of the baseline body (`a64_generic`) whose
//! arithmetic runs on Numbers held in FP registers, with no type guard
//! where the types are proven and no memory traffic for the values they
//! keep in registers.
//!
//! # Regions
//!
//! A region is an innermost loop `head..=end` (`end` the unconditional
//! back-edge `Jump` to `head`) whose ops are all ones this module emits
//! ([`region_op`]): constants, moves, arithmetic, `%`, the bitwise operators
//! and shifts, the comparisons, `!`, branches and global binding reads and
//! writes through their sites' caches. No branch enters it but at its
//! header, no catch entry or other entry point lies inside it, and nothing
//! inside it branches backward but its back-edge.
//!
//! Its code is emitted at the header, before the baseline's own code for
//! that op, so every way into the loop (falling in, the baseline's own
//! back-edge, an on-stack-replacement entry) enters the region first. The
//! **entry** checks what the region assumes (below) and loads the values it
//! keeps in registers; when a check fails the baseline's header runs
//! instead, with nothing changed. A region **exits** to the baseline's code
//! for an op (its label in the body) with every value it keeps in a
//! register stored back first ("flushed"): at a branch out of the loop, at a
//! `return` or `throw`, and wherever an operand is not what the region's
//! fast path handles (a **leave**: the baseline then runs that op exactly as
//! the interpreter would, finishes the iteration, and its back-edge enters
//! the region again). A region that leaves [`LEAVE_LIMIT`] times with no
//! back-edge poll in between is off for good (its entry goes straight to the
//! baseline). Its back-edge polls as the baseline's does (the countdown in
//! `x21`), with the registers flushed around the call; after it, the
//! region is entered afresh (the poll may have run the collector, changed a
//! global binding, …).
//!
//! # Types
//!
//! The region's register types are the function's (`numeric::infer`, the
//! JavaScript semantics of each op) narrowed by what the entry checks:
//! every register live at the header that some arithmetic op of the region
//! reads and every write in the region keeps a Number (a loop counter that
//! started as a parameter, a bound read once) is checked to be a Number on
//! entry ([`Region::checks`]), and every global binding's value the region
//! reads is checked once too, when every write of it in the region is a
//! Number. An operand still not known to be a Number is checked where it
//! is read (a leave when it is not).
//!
//! # Registers
//!
//! Up to sixteen of the Number-valued registers and global bindings the
//! region names live in `d16..=d31` from its entry to every exit (the
//! caller-saved half of the FP file: the fast path makes no call, and the
//! poll flushes them before its call and the region reloads them after it,
//! so nothing need be saved). A register is promoted when every write the
//! region makes to it is a Number and, when it is live at the header, its
//! value there is a Number (proven, or checked on entry); a temporary whose
//! only writes are one constant is loaded at the entry and its writes emit
//! nothing. An exit flushes the promoted registers written in the region
//! that hold a value on every path to it in the iteration
//! ([`Region::defs`]: a temporary not written yet is dead there), each
//! stored as its `NanBox` (a NaN as the canonical one). Every other
//! register stays in the register file, as in the baseline.

// Only an aarch64 build runs this tier (the emitter is built and tested
// everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, FReg, Reg, Shift, ZR};
use super::a64_generic::{COUNT, CTX, QNAN_R, REGS, slot};
use super::numeric::{T_ANY, T_BOOL, T_BOT, T_NUM};
use crate::nanbox::NanBox;
use crate::nbvm::{Op, VB_BIT_AND, VB_BIT_OR, VB_BIT_XOR, VB_SHL, VB_SHR, VB_USHR};
use alloc::vec::Vec;

/// The first FP register a region keeps a value in (`d16..=d31`: the
/// caller-saved half of the FP file).
const FIRST_D: FReg = 16;
/// How many FP registers a region keeps values in.
const N_D: usize = 16;
/// How many leaves (an operand the fast path does not handle) a region
/// takes with no back-edge poll in between before it is off for good.
const LEAVE_LIMIT: u64 = 1024;
/// The canonical Number NaN (`nanbox::CANONICAL_NAN`).
const CANONICAL_NAN: u64 = 0xfff8_0000_0000_0000;
/// [`Region::fused`]: the result only the test reads.
const FUSED: u8 = 1;
/// [`Region::fused`]: the result read past the test too.
const FUSED_KEPT: u8 = 2;
/// The longest loop body made a region.
const MAX_OPS: usize = 2048;
/// The largest type table (`ops × registers`) a region keeps.
const MAX_TYPES: usize = 1 << 20;

/// Whether the numeric tier makes regions (`KATAAN_JIT_A64NUM=0` turns it
/// off; read once per process).
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64NUM").is_none_or(|v| v != "0"))
}

/// What a promoted value is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Home {
    /// Register `r` of the register file.
    Reg(u16),
    /// The global binding named so (every site of it in the region resolves
    /// to one binding, checked on entry).
    Global(alloc::string::String),
}

/// One promoted value: kept in `d` at the region pcs `start..=end` (the
/// whole region for a carried value, a binding or a constant; else the
/// register's live interval in the body).
#[derive(Clone, Debug)]
struct Promo {
    home: Home,
    d: FReg,
    start: usize,
    end: usize,
    /// Loaded on entry (live at the header; a global binding always is).
    carried: bool,
    /// Written somewhere in the region (only such a value is flushed).
    dirty: bool,
    /// A temporary whose every write in the region is this constant: loaded
    /// on entry, its writes emit nothing.
    konst: Option<u64>,
}

/// A loop region (see the module docs).
#[derive(Debug)]
pub(crate) struct Region {
    head: usize,
    end: usize,
    n_regs: usize,
    /// The region's ops as it emits them: the body's, with copies folded
    /// into the ops around them ([`fold`]; a folded-away op is a move of a
    /// register to itself, which emits nothing).
    body: Vec<Op>,
    /// The promoted values.
    promos: Vec<Promo>,
    /// The registers checked to be Numbers on entry.
    checks: Vec<u16>,
    /// Per region pc, per register: what it holds on entry to that op
    /// (`(pc - head) * n_regs + r`), under the entry checks.
    types: Vec<u8>,
    /// Per region pc: the promoted values (a mask over [`Region::promos`])
    /// written on every path from the loop's top to that op in an
    /// iteration.
    defs: Vec<u32>,
    /// Per region pc: whether what the op writes is read by no later op
    /// (its store may be left out).
    dead: Vec<bool>,
    /// Per region pc: for a comparison the next op (a `JumpIfFalse` no
    /// other branch reaches) tests, which branches on the comparison's
    /// flags, [`FUSED`], or [`FUSED_KEPT`] when its result is read past that
    /// test too (and so stored); else `0`.
    fused: Vec<u8>,
    /// Per region pc: for a global binding op, its site's `[epoch,
    /// address]` pair (`a64_generic::Sites::globals`).
    gsite: Vec<Option<u64>>,
    /// Per region pc: for a `LoadGlobal` whose value the region takes as a
    /// Number (some arithmetic reads it) without promoting the binding,
    /// `true` (a leave after the read when it is not one).
    spec: Vec<bool>,
    /// The registers not live at the header whose every write in the region
    /// is one Number constant: `(register, its bits)`.
    konsts: Vec<(u16, u64)>,
}

/// The numeric tier's plan for one body: its regions, and a leave counter
/// per region (the code points into it; the plan lives with the body).
#[derive(Default)]
pub(crate) struct Plan {
    regions: Vec<Region>,
    leaves: Vec<core::cell::UnsafeCell<u64>>,
}

#[cfg(test)]
impl Plan {
    /// How many regions the body has.
    fn len(&self) -> usize {
        self.regions.len()
    }

    /// Whether the body has none.
    fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }
}

/// Whether the region emitter emits `op` (see the module docs).
fn region_op(op: &Op) -> bool {
    match op {
        Op::LoadConst { .. }
        | Op::Move { .. }
        | Op::Add { .. }
        | Op::AddValue { .. }
        | Op::Sub { .. }
        | Op::Mul { .. }
        | Op::Div { .. }
        | Op::Mod { .. }
        | Op::BitNot { .. }
        | Op::Neg { .. }
        | Op::Step { .. }
        | Op::ToNumeric { .. }
        | Op::Lt { .. }
        | Op::StrictEq { .. }
        | Op::Not { .. }
        | Op::JumpIfFalse { .. }
        | Op::Jump { .. }
        | Op::LoadGlobal { .. }
        | Op::Return { .. }
        | Op::Throw { .. } => true,
        Op::ValueBin { op, .. } => (VB_BIT_AND..=VB_USHR).contains(op),
        Op::Compare { op, .. } => *op <= 3,
        // (Not a mirrored global `var`'s write, nor a strict one that
        // checks the reference first.)
        Op::StoreGlobal {
            resolved, cache, ..
        } => resolved.is_none() && !cache.jit.on(),
        _ => false,
    }
}

/// Whether `op` ends the region's run where it is (the baseline runs it).
fn exit_op(op: &Op) -> bool {
    matches!(op, Op::Return { .. } | Op::Throw { .. })
}

/// The registers `op` reads as Numbers when its fast path runs (an
/// arithmetic or comparison operand).
fn num_reads(op: &Op) -> ([u16; 2], usize) {
    match *op {
        Op::Add { a, b, .. }
        | Op::AddValue { a, b, .. }
        | Op::Sub { a, b, .. }
        | Op::Mul { a, b, .. }
        | Op::Div { a, b, .. }
        | Op::Mod { a, b, .. }
        | Op::ValueBin { a, b, .. }
        | Op::Lt { a, b, .. }
        | Op::Compare { a, b, .. }
        | Op::StrictEq { a, b, .. } => ([a, b], 2),
        Op::BitNot { a, .. } | Op::Neg { a, .. } => ([a, 0], 1),
        Op::Step { src, .. } | Op::ToNumeric { src, .. } => ([src, 0], 1),
        _ => ([0, 0], 0),
    }
}

/// Every register a region op reads.
fn reads(op: &Op) -> ([u16; 2], usize) {
    match *op {
        Op::Move { src, .. }
        | Op::StoreGlobal { src, .. }
        | Op::Return { src }
        | Op::Throw { src } => ([src, 0], 1),
        Op::JumpIfFalse { cond, .. } => ([cond, 0], 1),
        Op::Not { a, .. } => ([a, 0], 1),
        _ => num_reads(op),
    }
}

/// The register `op` writes, if any (the region ops write at most one).
fn written(op: &Op) -> Option<u16> {
    match *op {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::Add { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::Neg { dst, .. }
        | Op::Step { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::Lt { dst, .. }
        | Op::Compare { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::LoadGlobal { dst, .. } => Some(dst),
        _ => None,
    }
}

/// `op` writing `dst` instead (an op [`written`] names).
fn with_dst(op: &Op, to: u16) -> Op {
    let mut o = op.clone();
    match &mut o {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::Add { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::Neg { dst, .. }
        | Op::Step { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::Lt { dst, .. }
        | Op::Compare { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::LoadGlobal { dst, .. } => *dst = to,
        _ => {}
    }
    o
}

/// A folded-away op: a move of `r` (a register holding a value there) to
/// itself.
fn nop(r: u16) -> Op {
    Op::Move { dst: r, src: r }
}

/// Whether `op` is a folded-away op.
fn is_nop(op: &Op) -> bool {
    matches!(*op, Op::Move { dst, src } if dst == src)
}

/// The in-body branch target of `op`, if it branches.
fn target(op: &Op) -> Option<usize> {
    match *op {
        Op::Jump { target } | Op::JumpIfFalse { target, .. } => Some(target),
        _ => None,
    }
}

/// The global binding `op` names, if it is a global binding op.
fn global_name(op: &Op) -> Option<&str> {
    match op {
        Op::LoadGlobal { name, .. } | Op::StoreGlobal { name, .. } => Some(name),
        _ => None,
    }
}

/// The 8-bit FP immediate of the double `bits` (`fmov dd, #imm`), if it
/// has one: `±n/16 × 2^r`, `16 <= n <= 31`, `-3 <= r <= 4`.
fn fp_imm8(bits: u64) -> Option<u8> {
    if bits & 0x0000_ffff_ffff_ffff != 0 {
        return None;
    }
    let b = (bits >> 61) & 1;
    let rep = (bits >> 54) & 0xff;
    let b62 = (bits >> 62) & 1;
    if b62 == b || rep != if b == 1 { 0xff } else { 0 } {
        return None;
    }
    Some((((bits >> 63) << 7) | (b << 6) | ((bits >> 48) & 0x3f)) as u8)
}

/// Plans the numeric tier's regions of `ops` (a baseline body over
/// `n_regs` registers whose entry points are `entries`), with `globals`
/// its global binding ops' site pairs in op order
/// (`a64_generic::Sites::globals`).
pub(crate) fn plan(ops: &[Op], n_regs: usize, entries: &[usize], globals: &[u64]) -> Plan {
    let mut out = Plan::default();
    if !enabled() || n_regs == 0 || n_regs > 0xffff {
        return out;
    }
    let n = ops.len();
    let catches: Vec<usize> = ops
        .iter()
        .filter_map(|op| match op {
            Op::PushHandler { target, .. } => Some(*target),
            _ => None,
        })
        .collect();
    // The candidate loops.
    let mut cands: Vec<(usize, usize)> = Vec::new();
    for (end, op) in ops.iter().enumerate() {
        let Op::Jump { target: head } = *op else {
            continue;
        };
        if head > end || end - head + 1 > MAX_OPS || (end - head + 1) * n_regs > MAX_TYPES {
            continue;
        }
        let body = head..=end;
        let ok = body.clone().all(|pc| {
            let op = &ops[pc];
            region_op(op)
                // (Forward only, the back-edge aside.)
                && target(op).is_none_or(|t| pc == end || (t > pc && t <= n))
        }) && !catches.iter().any(|c| body.contains(c))
            && !entries.iter().any(|&e| e > head && e <= end)
            // No branch from outside into the body past the header.
            && !ops.iter().enumerate().any(|(pc, o)| {
                !body.contains(&pc)
                    && match o {
                        Op::Jump { target }
                        | Op::JumpIfFalse { target, .. }
                        | Op::PushHandler { target, .. } => *target > head && *target <= end,
                        _ => false,
                    }
            });
        if ok {
            cands.push((head, end));
        }
    }
    if cands.is_empty() {
        return out;
    }
    let types = super::numeric::infer(ops, n_regs);
    let Some((words, live)) = super::numeric::liveness(ops, n_regs, &catches) else {
        return out;
    };
    let is_live = |pc: usize, r: u16| {
        pc < n
            && (r as usize) < n_regs
            && live[pc * words + r as usize / 64] & (1u64 << (r % 64)) != 0
    };
    // Each global op's site pair, by pc.
    let mut gsites: Vec<Option<u64>> = alloc::vec![None; n];
    let mut k = 0;
    for (pc, op) in ops.iter().enumerate() {
        if super::a64_generic::global_op(op) {
            gsites[pc] = globals.get(k).copied();
            k += 1;
        }
    }
    // Where a branch lands.
    let mut landing = alloc::vec![false; n + 1];
    for op in ops {
        if let Some(t) = target(op)
            && let Some(x) = landing.get_mut(t)
        {
            *x = true;
        }
    }
    for (head, end) in cands {
        let cx = Cx {
            ops,
            head,
            end,
            n_regs,
            types: &types,
            is_live: &is_live,
            landing: &landing,
        };
        if let Some(r) = plan_region(&cx, &gsites) {
            out.regions.push(r);
            out.leaves.push(core::cell::UnsafeCell::new(0));
        }
    }
    out
}

/// What planning one region reads.
struct Cx<'a> {
    ops: &'a [Op],
    head: usize,
    end: usize,
    n_regs: usize,
    types: &'a super::numeric::Types,
    is_live: &'a dyn Fn(usize, u16) -> bool,
    /// Per pc: whether a branch lands there.
    landing: &'a [bool],
}

/// The types of the region's `body` (see [`Region::types`]) from `seed`
/// on entry to its header, with the `LoadGlobal`s at the pcs `num_global`
/// says taken as Numbers; and the out-state of the op at each region pc.
fn region_types(
    cx: &Cx,
    body: &[Op],
    seed: &[u8],
    num_global: &dyn Fn(usize) -> bool,
) -> (Vec<u8>, Vec<u8>) {
    let (head, end, n_regs) = (cx.head, cx.end, cx.n_regs);
    let len = end - head + 1;
    let mut rows = alloc::vec![T_BOT; len * n_regs];
    let mut outs = alloc::vec![T_BOT; len * n_regs];
    let mut reached = alloc::vec![false; len];
    rows[..n_regs].copy_from_slice(seed);
    reached[0] = true;
    let mut s = alloc::vec![T_BOT; n_regs];
    for pc in head..=end {
        let i = pc - head;
        if !reached[i] {
            continue;
        }
        let op = &body[i];
        s.copy_from_slice(&rows[i * n_regs..(i + 1) * n_regs]);
        super::numeric::transfer(op, &mut s);
        if let Op::LoadGlobal { dst, .. } = *op
            && num_global(pc)
            && let Some(x) = s.get_mut(dst as usize)
        {
            *x = T_NUM;
        }
        outs[i * n_regs..(i + 1) * n_regs].copy_from_slice(&s);
        if pc == end || exit_op(op) {
            continue;
        }
        let succ: [usize; 2] = match *op {
            Op::Jump { target } => [target, usize::MAX],
            Op::JumpIfFalse { target, .. } => [pc + 1, target],
            _ => [pc + 1, usize::MAX],
        };
        for t in succ {
            if t > head && t <= end {
                let j = t - head;
                let row = &mut rows[j * n_regs..(j + 1) * n_regs];
                if reached[j] {
                    for (x, &c) in row.iter_mut().zip(&s) {
                        *x |= c;
                    }
                } else {
                    row.copy_from_slice(&s);
                    reached[j] = true;
                }
            }
        }
    }
    (rows, outs)
}

/// The body's copies folded into the ops around them (`types`: the
/// region's types of the unfolded body), each fold leaving a [`nop`] where
/// an op was, with `after[i]` the pc whose live-in says whether what op
/// `i` now writes is read later:
///
/// - `ToNumeric t, s; Step u, t; Move d, u` of a Number `s`, `t` and `u`
///   read nowhere else (a `++` / `--`): `Step d, s`;
/// - `op t, …; Move d, t`, `t` read nowhere else: `op d, …`.
///
/// No branch lands inside a folded group, and the ops folded have no leave
/// between them, so the baseline (where every exit goes) runs the ops as
/// they were.
fn fold(cx: &Cx, types: &[u8]) -> (Vec<Op>, Vec<usize>) {
    let (head, end, n_regs) = (cx.head, cx.end, cx.n_regs);
    let mut body: Vec<Op> = cx.ops[head..=end].to_vec();
    let mut after: Vec<usize> = (head..=end).map(|pc| pc + 1).collect();
    let live = cx.is_live;
    let lands = |pc: usize| cx.landing.get(pc).copied().unwrap_or(true);
    let mut pc = head;
    while pc + 2 < end {
        let i = pc - head;
        if let (
            Op::ToNumeric { dst: t, src: s },
            Op::Step {
                dst: u,
                src: t2,
                dec,
            },
            Op::Move { dst: d, src: u2 },
        ) = (&body[i], &body[i + 1], &body[i + 2])
        {
            let (t, s, u, t2, dec, d, u2) = (*t, *s, *u, *t2, *dec, *d, *u2);
            if t == t2
                && u == u2
                && t != s
                && u != d
                && types[i * n_regs + s as usize] == T_NUM
                && !live(pc + 2, t)
                && !live(pc + 3, u)
                && !lands(pc + 1)
                && !lands(pc + 2)
            {
                body[i] = nop(s);
                body[i + 1] = Op::Step {
                    dst: d,
                    src: s,
                    dec,
                };
                body[i + 2] = nop(d);
                after[i + 1] = pc + 3;
                pc += 3;
                continue;
            }
        }
        pc += 1;
    }
    for pc in head..end {
        let i = pc - head;
        let Some(t) = written(&body[i]) else {
            continue;
        };
        if is_nop(&body[i]) || matches!(body[i], Op::LoadGlobal { .. }) {
            continue;
        }
        let Op::Move { dst: d, src } = body[i + 1] else {
            continue;
        };
        if src != t || d == t || lands(pc + 1) || pc + 1 >= end || live(pc + 2, t) {
            continue;
        }
        body[i] = with_dst(&body[i], d);
        body[i + 1] = nop(d);
        after[i] = after[i].max(pc + 2);
    }
    (body, after)
}

/// Plans the region `head..=end`, or `None` when it would not run.
fn plan_region(cx: &Cx, gsites: &[Option<u64>]) -> Option<Region> {
    let (ops, head, end, n_regs) = (cx.ops, cx.head, cx.end, cx.n_regs);
    let (types, is_live) = (cx.types, cx.is_live);
    let len = end - head + 1;
    let body_pcs = head..=end;
    // Every global op's site is known.
    if body_pcs
        .clone()
        .any(|pc| global_name(&ops[pc]).is_some() && gsites[pc].is_none())
    {
        return None;
    }
    // Nothing to gain: no arithmetic at all.
    if !body_pcs.clone().any(|pc| num_reads(&ops[pc]).1 > 0) {
        return None;
    }
    // The registers an arithmetic op reads (as a Number on its fast path).
    let mut num_read = alloc::vec![false; n_regs];
    for pc in body_pcs.clone() {
        let (rs, k) = num_reads(&ops[pc]);
        for &r in &rs[..k] {
            if let Some(x) = num_read.get_mut(r as usize) {
                *x = true;
            }
        }
    }
    // (A copy of a register some arithmetic reads is read so too.)
    for pc in body_pcs.clone().rev() {
        if let Op::Move { dst, src } = ops[pc]
            && num_read.get(dst as usize) == Some(&true)
            && let Some(x) = num_read.get_mut(src as usize)
        {
            *x = true;
        }
    }
    // The global bindings the region reads as Numbers: each checked on
    // entry (and kept in an FP register) when every write of it in the
    // region is a Number. Settled with the register types below.
    let mut names: Vec<&str> = Vec::new();
    for pc in body_pcs.clone() {
        if let Some(name) = global_name(&ops[pc])
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    let read_numerically = |name: &str| {
        body_pcs.clone().any(|pc| match &ops[pc] {
            Op::LoadGlobal { dst, name: m, .. } if m == name => {
                num_read.get(*dst as usize).copied().unwrap_or(false)
            }
            _ => false,
        })
    };
    let mut num_names: Vec<&str> = names
        .iter()
        .copied()
        .filter(|&n| read_numerically(n))
        .collect();
    // The entry checks: registers live at the header, not known to be
    // Numbers there, that some arithmetic reads.
    let mut checks: Vec<u16> = (0..n_regs as u16)
        .filter(|&r| is_live(head, r) && types.get(head, r) != T_NUM && num_read[r as usize])
        .collect();
    let unfolded: Vec<Op> = ops[head..=end].to_vec();
    let mut body = unfolded.clone();
    let mut after: Vec<usize> = (head..=end).map(|pc| pc + 1).collect();
    let mut folded = false;
    let (rows, outs) = loop {
        let mut seed: Vec<u8> = (0..n_regs as u16).map(|r| types.get(head, r)).collect();
        for &r in &checks {
            seed[r as usize] = T_NUM;
        }
        let num_global = |pc: usize| matches!(&ops[pc], Op::LoadGlobal { name, .. } if num_names.contains(&name.as_str()));
        let (rows, outs) = region_types(cx, &body, &seed, &num_global);
        // A checked register must still be a Number at the back-edge; a
        // binding taken as a Number must only be written Numbers.
        let at_end = &rows[(len - 1) * n_regs..];
        let bad_checks: Vec<u16> = checks
            .iter()
            .copied()
            .filter(|&r| at_end[r as usize] != T_NUM)
            .collect();
        let bad_names: Vec<&str> = num_names
            .iter()
            .copied()
            .filter(|&name| {
                body_pcs.clone().any(|pc| match &body[pc - head] {
                    Op::StoreGlobal { name: m, src, .. } if m == name => {
                        rows[(pc - head) * n_regs + *src as usize] != T_NUM
                    }
                    _ => false,
                })
            })
            .collect();
        if !bad_checks.is_empty() || !bad_names.is_empty() {
            checks.retain(|r| !bad_checks.contains(r));
            num_names.retain(|n| !bad_names.contains(n));
            // (Typed again from the unfolded body.)
            body.clone_from(&unfolded);
            after = (head..=end).map(|pc| pc + 1).collect();
            folded = false;
            continue;
        }
        if folded {
            break (rows, outs);
        }
        // The folds, by these types; then the types of the folded body.
        (body, after) = fold(cx, &rows);
        folded = true;
    };
    let ty = |pc: usize, r: u16| rows[(pc - head) * n_regs + r as usize];
    let ty_out = |pc: usize, r: u16| outs[(pc - head) * n_regs + r as usize];
    // The constant temporaries.
    let mut konsts: Vec<(u16, u64)> = Vec::new();
    let mut not_konst: Vec<u16> = Vec::new();
    for op in &body {
        let Some(d) = written(op) else {
            continue;
        };
        if is_nop(op) || not_konst.contains(&d) {
            continue;
        }
        match (op, konsts.iter().position(|&(r, _)| r == d)) {
            (Op::LoadConst { value, .. }, None) if value.is_number() && !is_live(head, d) => {
                konsts.push((d, value.to_bits()));
            }
            (Op::LoadConst { value, .. }, Some(k)) if value.to_bits() == konsts[k].1 => {}
            (_, k) => {
                if let Some(k) = k {
                    konsts.remove(k);
                }
                not_konst.push(d);
            }
        }
    }
    // The promotion candidates: registers every write of which in the
    // region is a Number, a Number at the header when live there; and the
    // Number bindings. By how often the region names them.
    let mut writes_num = alloc::vec![true; n_regs];
    let mut mentions = alloc::vec![0u32; n_regs];
    let mut first = alloc::vec![usize::MAX; n_regs];
    let mut last = alloc::vec![0usize; n_regs];
    for pc in body_pcs.clone() {
        let op = &body[pc - head];
        if is_nop(op) {
            continue;
        }
        let mut mention = |r: u16| {
            if let Some(m) = mentions.get_mut(r as usize) {
                *m += 1;
                first[r as usize] = first[r as usize].min(pc);
                last[r as usize] = last[r as usize].max(pc);
            }
        };
        let (rs, k) = reads(op);
        for &r in &rs[..k] {
            mention(r);
        }
        if let Some(d) = written(op) {
            mention(d);
            if ty_out(pc, d) != T_NUM {
                writes_num[d as usize] = false;
            }
        }
    }
    let mut cands: Vec<(Home, u32, usize, usize)> = Vec::new();
    for r in 0..n_regs as u16 {
        let m = mentions[r as usize];
        if m == 0 || !writes_num[r as usize] {
            continue;
        }
        let carried = is_live(head, r);
        if carried && ty(head, r) != T_NUM {
            continue;
        }
        let written_here = body.iter().any(|o| written(o) == Some(r) && !is_nop(o));
        if !written_here && !carried {
            continue;
        }
        let konst = konsts.iter().any(|&(k, _)| k == r);
        let (s, e) = if carried || konst {
            (head, end)
        } else {
            // A temporary: from its first mention to where it is last
            // live in the body (an exit's target reads it there).
            let e = (head..=end)
                .rev()
                .find(|&pc| is_live(pc, r))
                .unwrap_or(0)
                .max(last[r as usize]);
            (first[r as usize], e)
        };
        cands.push((Home::Reg(r), m, s, e));
    }
    for &name in &num_names {
        let m = body.iter().filter(|o| global_name(o) == Some(name)).count() as u32;
        cands.push((Home::Global(name.into()), m + 1, head, end));
    }
    cands.sort_by_key(|c| core::cmp::Reverse(c.1));
    // Each in the first FP register free over its interval.
    let mut busy: Vec<Vec<(usize, usize)>> = alloc::vec![Vec::new(); N_D];
    let mut promos: Vec<Promo> = Vec::new();
    for (home, _, s, e) in cands {
        let Some(k) = busy
            .iter()
            .position(|iv| iv.iter().all(|&(a, b)| e < a || b < s))
        else {
            continue;
        };
        busy[k].push((s, e));
        let (carried, dirty, konst) = match &home {
            Home::Reg(r) => {
                let r = *r;
                let konst = konsts.iter().find(|&&(k, _)| k == r).map(|&(_, b)| b);
                let dirty = body.iter().any(|o| written(o) == Some(r) && !is_nop(o));
                (is_live(head, r), dirty, konst)
            }
            Home::Global(name) => {
                let dirty = body
                    .iter()
                    .any(|o| matches!(o, Op::StoreGlobal { name: m, .. } if m == name));
                (true, dirty, None)
            }
        };
        promos.push(Promo {
            home,
            d: FIRST_D + k as u8,
            start: s,
            end: e,
            carried,
            dirty,
            konst,
        });
    }
    // A Number binding not promoted (more than sixteen values): its reads
    // check their value.
    let spec: Vec<bool> = body
        .iter()
        .map(|op| match op {
            Op::LoadGlobal { name, dst, .. } => {
                num_names.contains(&name.as_str())
                    && !promos
                        .iter()
                        .any(|p| matches!(&p.home, Home::Global(n) if n == name))
                    && num_read.get(*dst as usize).copied().unwrap_or(false)
            }
            _ => false,
        })
        .collect();
    // Must-written promoted values per pc (forward, in pc order: the body
    // only branches forward).
    let mask_of = |r: u16| -> u32 {
        promos
            .iter()
            .position(|p| p.home == Home::Reg(r))
            .map_or(0, |i| 1u32 << i)
    };
    let gmask_of = |name: &str| -> u32 {
        promos
            .iter()
            .position(|p| matches!(&p.home, Home::Global(n) if n == name))
            .map_or(0, |i| 1u32 << i)
    };
    let mut defs = alloc::vec![0u32; len];
    let mut seen = alloc::vec![false; len];
    seen[0] = true;
    for pc in head..end {
        let i = pc - head;
        if !seen[i] {
            continue;
        }
        let op = &body[i];
        let mut out = defs[i];
        if let Some(d) = written(op) {
            out |= mask_of(d);
        }
        if let Op::StoreGlobal { name, .. } = op {
            out |= gmask_of(name);
        }
        if exit_op(op) {
            continue;
        }
        let succ: [usize; 2] = match *op {
            Op::Jump { target } => [target, usize::MAX],
            Op::JumpIfFalse { target, .. } => [pc + 1, target],
            _ => [pc + 1, usize::MAX],
        };
        for t in succ {
            if t > head && t <= end {
                let j = t - head;
                if seen[j] {
                    defs[j] &= out;
                } else {
                    defs[j] = out;
                    seen[j] = true;
                }
            }
        }
    }
    // Dead writes: the written register read after the op on no path.
    let dead: Vec<bool> = body
        .iter()
        .enumerate()
        .map(|(i, op)| written(op).is_some_and(|d| !is_live(after[i], d)))
        .collect();
    // Comparisons only the next op tests.
    let lands = |pc: usize| cx.landing.get(pc).copied().unwrap_or(true);
    let fused: Vec<u8> = (0..len)
        .map(|i| {
            let pc = head + i;
            let dst = match body[i] {
                Op::Lt { dst, .. } | Op::Compare { dst, .. } | Op::StrictEq { dst, .. } => dst,
                _ => return 0,
            };
            match body.get(i + 1) {
                Some(&Op::JumpIfFalse { cond, target }) if cond == dst && !lands(pc + 1) => {
                    if is_live(pc + 2, dst) || is_live(target, dst) {
                        FUSED_KEPT
                    } else {
                        FUSED
                    }
                }
                _ => 0,
            }
        })
        .collect();
    let gsite: Vec<Option<u64>> = body_pcs.clone().map(|pc| gsites[pc]).collect();
    Some(Region {
        head,
        end,
        n_regs,
        body,
        promos,
        checks,
        types: rows,
        defs,
        dead,
        fused,
        gsite,
        spec,
        konsts,
    })
}

/// What a region's code needs from the baseline body it is part of.
pub(crate) struct Env<'a> {
    /// The baseline's label of every op (and of the end).
    pub labels: &'a [Label],
    /// Where the body returns `x0`.
    pub epilogue: Label,
    /// Where a throw goes (the sentinel in `x0`).
    pub thrown: Label,
    pub n_regs: usize,
    /// The body's bytecode (the back-edge helper's operands).
    pub ops: &'a [Op],
    /// `jit_helper_backedge`.
    pub backedge: u64,
}

/// An exit of a region: flush `flush` (a mask over the promoted values),
/// store `x9` to register `store` if any, count a leave when `leave`, and
/// go to the baseline's op `to` (the region's base label for its header).
struct Exit {
    label: Label,
    flush: u32,
    store: Option<u16>,
    leave: bool,
    to: usize,
}

/// Emits the region of `plan` whose header is `pc`, if any (at the
/// baseline's label for `pc`, before its own code for that op).
pub(crate) fn emit(a: &mut A64Assembler, plan: &Plan, pc: usize, env: &Env) {
    let Some(k) = plan.regions.iter().position(|r| r.head == pc) else {
        return;
    };
    let r = &plan.regions[k];
    let leaves = plan.leaves[k].get() as u64;
    let mut e = Emitter {
        r,
        env,
        leaves,
        entry: a.new_label(),
        top: a.new_label(),
        base: a.new_label(),
        rl: (r.head..=r.end).map(|_| a.new_label()).collect(),
        exits: Vec::new(),
    };
    e.run(a);
}

/// One region's emission.
struct Emitter<'a> {
    r: &'a Region,
    env: &'a Env<'a>,
    /// The region's leave counter.
    leaves: u64,
    /// Its entry (its checks and loads).
    entry: Label,
    /// The loop's top, past the entry.
    top: Label,
    /// The baseline's own code for the header, right after the region.
    base: Label,
    /// The region's label of each of its ops.
    rl: Vec<Label>,
    exits: Vec<Exit>,
}

/// Scratch FP registers.
const F0: FReg = 0;
const F1: FReg = 1;
const F2: FReg = 2;

impl Emitter<'_> {
    fn run(&mut self, a: &mut A64Assembler) {
        let r = self.r;
        a.bind(self.entry);
        // Off for good after too many leaves.
        a.mov_wide(10, self.leaves);
        a.ldr(11, 10, 0);
        a.cmp_imm(11, LEAVE_LIMIT as i64);
        a.b_cond(Cond::Hs, self.base);
        // The global sites: valid at the current binding epoch; each
        // binding's sites resolve to one address.
        let epoch = crate::env::global_binding_epoch_addr() as u64;
        let mut first_of: Vec<(&str, u64)> = Vec::new();
        let mut checked: Vec<u64> = Vec::new();
        if r.gsite.iter().any(Option::is_some) {
            a.mov_imm(10, epoch);
            a.ldr(10, 10, 0);
        }
        for pc in r.head..=r.end {
            let (Some(site), Some(name)) = (r.gsite[pc - r.head], global_name(&self.env.ops[pc]))
            else {
                continue;
            };
            if checked.contains(&site) {
                continue;
            }
            checked.push(site);
            a.mov_wide(11, site);
            a.ldr(12, 11, 0);
            a.cmp(10, 12);
            a.b_cond(Cond::Ne, self.base);
            a.ldr(13, 11, 8);
            a.cbz(13, self.base);
            match first_of.iter().find(|(n, _)| *n == name) {
                Some(&(_, s)) => {
                    a.mov_wide(11, s);
                    a.ldr(12, 11, 8);
                    a.cmp(12, 13);
                    a.b_cond(Cond::Ne, self.base);
                }
                None => first_of.push((name, site)),
            }
        }
        // The entry checks.
        for &c in &r.checks {
            a.ldr(9, REGS, slot(c));
            a.and(11, 9, QNAN_R);
            a.cmp(11, QNAN_R);
            a.b_cond(Cond::Eq, self.base);
        }
        // The promoted values.
        for p in &r.promos {
            match (&p.home, p.konst) {
                (_, Some(bits)) => self.konst(a, p.d, bits),
                (Home::Reg(reg), None) => {
                    if p.carried {
                        a.ldr_d(p.d, REGS, slot(*reg));
                    }
                }
                (Home::Global(name), None) => {
                    let site = first_of
                        .iter()
                        .find(|(n, _)| *n == name.as_str())
                        .map(|&(_, s)| s);
                    let Some(site) = site else {
                        a.fail();
                        continue;
                    };
                    a.mov_wide(11, site);
                    a.ldr(13, 11, 8);
                    a.ldr(9, 13, 0);
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, self.base);
                    a.fmov_from_x(p.d, 9);
                }
            }
        }
        a.bind(self.top);
        for pc in r.head..=r.end {
            a.bind(self.rl[pc - r.head]);
            self.op(a, pc);
        }
        // The exits, out of line.
        let exits = core::mem::take(&mut self.exits);
        for x in &exits {
            a.bind(x.label);
            if let Some(dst) = x.store {
                a.str(9, REGS, slot(dst));
            }
            self.flush(a, x.flush);
            if x.leave {
                a.mov_wide(10, self.leaves);
                a.ldr(11, 10, 0);
                a.add_imm(11, 11, 1);
                a.str(11, 10, 0);
            }
            let to = if x.to == r.head {
                self.base
            } else {
                self.env.labels[x.to]
            };
            a.b(to);
        }
        a.bind(self.base);
    }

    /// `d` = the Number `bits`. Clobbers `x9`.
    fn konst(&self, a: &mut A64Assembler, d: FReg, bits: u64) {
        if bits == 0 {
            a.fmov_from_x(d, ZR);
        } else if let Some(imm8) = fp_imm8(bits) {
            a.fmov_imm8(d, imm8);
        } else {
            a.mov_wide(9, bits);
            a.fmov_from_x(d, 9);
        }
    }

    /// The int32 constant register `reg` holds wherever the region reads
    /// it, if it is one ([`Region::konsts`]).
    fn int_const(&self, reg: u16) -> Option<i32> {
        let &(_, bits) = self.r.konsts.iter().find(|&&(k, _)| k == reg)?;
        let v = f64::from_bits(bits);
        let i = v as i32;
        (f64::from(i) == v && (i != 0 || bits == 0)).then_some(i)
    }

    /// The promoted value of register `reg`, if any.
    fn d_of(&self, reg: u16) -> Option<(usize, &Promo)> {
        self.r
            .promos
            .iter()
            .enumerate()
            .find(|(_, p)| p.home == Home::Reg(reg))
    }

    /// The promoted value of the global binding `name`, if any.
    fn g_of(&self, name: &str) -> Option<(usize, &Promo)> {
        self.r
            .promos
            .iter()
            .enumerate()
            .find(|(_, p)| matches!(&p.home, Home::Global(n) if n == name))
    }

    /// What register `reg` holds on entry to op `pc`.
    fn ty(&self, pc: usize, reg: u16) -> u8 {
        self.r
            .types
            .get((pc - self.r.head) * self.r.n_regs + reg as usize)
            .copied()
            .unwrap_or(T_ANY)
    }

    /// The promoted values to flush at an exit from op `pc` (before it
    /// runs): the carried ones written in the region, and the ones written
    /// on every path to it in this iteration.
    fn flush_at(&self, pc: usize) -> u32 {
        let defs = self.r.defs[pc - self.r.head];
        let mut m = 0;
        for (i, p) in self.r.promos.iter().enumerate() {
            // (Only those written in the region: the others' homes are up
            // to date. A temporary's register is its own only over its
            // interval.)
            let flush =
                p.dirty && (p.carried || (defs & (1 << i) != 0 && p.start <= pc && pc <= p.end));
            if flush {
                m |= 1 << i;
            }
        }
        m
    }

    /// A new exit (see [`Exit`]).
    fn exit(
        &mut self,
        a: &mut A64Assembler,
        flush: u32,
        store: Option<u16>,
        leave: bool,
        to: usize,
    ) -> Label {
        if let Some(x) = self
            .exits
            .iter()
            .find(|x| x.flush == flush && x.store == store && x.leave == leave && x.to == to)
        {
            return x.label;
        }
        let label = a.new_label();
        self.exits.push(Exit {
            label,
            flush,
            store,
            leave,
            to,
        });
        label
    }

    /// The leave from op `pc` (before it runs: the baseline runs it).
    fn leave(&mut self, a: &mut A64Assembler, pc: usize) -> Label {
        let f = self.flush_at(pc);
        self.exit(a, f, None, true, pc)
    }

    /// Stores the promoted values `mask` to their homes, as `NanBox`es.
    /// Clobbers `x9..x13`.
    fn flush(&self, a: &mut A64Assembler, mask: u32) {
        if mask == 0 {
            return;
        }
        a.mov_imm(10, CANONICAL_NAN);
        for (i, p) in self.r.promos.iter().enumerate() {
            if mask & (1 << i) == 0 {
                continue;
            }
            a.fmov_to_x(9, p.d);
            a.fcmp(p.d, p.d);
            a.csel(9, 9, 10, Cond::Vc);
            match &p.home {
                Home::Reg(reg) => a.str(9, REGS, slot(*reg)),
                Home::Global(name) => {
                    let site = self.site_of(name);
                    a.mov_wide(11, site);
                    a.ldr(13, 11, 8);
                    a.str(9, 13, 0);
                }
            }
        }
    }

    /// The site pair of the first site of binding `name` in the region.
    fn site_of(&self, name: &str) -> u64 {
        let r = self.r;
        (r.head..=r.end)
            .find_map(|pc| {
                (global_name(&self.env.ops[pc]) == Some(name))
                    .then(|| r.gsite[pc - r.head])
                    .flatten()
            })
            .unwrap_or(0)
    }

    /// The Number register `reg` holds on entry to op `pc`, in an FP
    /// register: its own when promoted, else `tmp` loaded from the register
    /// file (a leave from `pc` when it is not a Number and not known to be
    /// one). Clobbers `x9`, `x11`.
    fn num(&mut self, a: &mut A64Assembler, pc: usize, reg: u16, tmp: FReg) -> FReg {
        if let Some((_, p)) = self.d_of(reg) {
            return p.d;
        }
        if self.ty(pc, reg) == T_NUM {
            a.ldr_d(tmp, REGS, slot(reg));
        } else {
            let leave = self.leave(a, pc);
            a.ldr(9, REGS, slot(reg));
            a.and(11, 9, QNAN_R);
            a.cmp(11, QNAN_R);
            a.b_cond(Cond::Eq, leave);
            a.fmov_from_x(tmp, 9);
        }
        tmp
    }

    /// Where op `pc`'s Number result for register `dst` is computed: its
    /// promoted register, else `F0` (stored by [`Self::put`]).
    fn out(&self, dst: u16) -> FReg {
        self.d_of(dst).map_or(F0, |(_, p)| p.d)
    }

    /// Completes a Number result `d` for register `dst` of op `pc`: moved to
    /// its promoted register, else stored to the register file as a
    /// `NanBox` (unless no later op reads it). Clobbers `x9`, `x10`.
    fn put(&self, a: &mut A64Assembler, pc: usize, dst: u16, d: FReg) {
        if let Some((_, p)) = self.d_of(dst) {
            if p.d != d {
                a.fmov(p.d, d);
            }
            return;
        }
        if self.r.dead[pc - self.r.head] {
            return;
        }
        a.fmov_to_x(9, d);
        a.mov_imm(10, CANONICAL_NAN);
        a.fcmp(d, d);
        a.csel(9, 9, 10, Cond::Vc);
        a.str(9, REGS, slot(dst));
    }

    /// The branch to `t` from op `pc` (an in-region op's label, else an
    /// exit).
    fn branch_label(&mut self, a: &mut A64Assembler, pc: usize, t: usize) -> Label {
        let r = self.r;
        if t > r.head && t <= r.end {
            self.rl[t - r.head]
        } else {
            let f = self.flush_at(pc);
            self.exit(a, f, None, false, t)
        }
    }

    /// `x11` = ToInt32 of the Number in `d` (its low 32 bits; the upper
    /// ones are the truncation's), or a leave from `pc` when the truncation
    /// saturates (beyond ±2^63, an infinity). Clobbers `x15`.
    fn int32_of(&mut self, a: &mut A64Assembler, pc: usize, d: FReg, x: Reg) {
        let leave = self.leave(a, pc);
        a.fcvtzs(x, d);
        // (`i64::MAX` and `i64::MIN` both become `i64::MAX` here, which
        // `+ 1` overflows.)
        a.eor_shifted(15, x, x, Shift::Asr, 63);
        a.adds_imm(ZR, 15, 1);
        a.b_cond(Cond::Vs, leave);
    }

    /// Emits region op `pc`.
    fn op(&mut self, a: &mut A64Assembler, pc: usize) {
        let r = self.r;
        let i = pc - r.head;
        let false_bits = NanBox::boolean(false).to_bits();
        match r.body[i] {
            Op::Jump { target } if pc == r.end => {
                let _ = target;
                self.back_edge(a);
            }
            Op::Jump { target } => {
                let l = self.branch_label(a, pc, target);
                a.b(l);
            }
            Op::LoadConst { dst, value } => {
                if let Some((_, p)) = self.d_of(dst) {
                    if p.konst.is_none() {
                        let d = p.d;
                        self.konst(a, d, value.to_bits());
                    }
                } else if !r.dead[i] {
                    a.mov_wide(9, value.to_bits());
                    a.str(9, REGS, slot(dst));
                }
            }
            Op::Move { dst, src } if dst == src => {}
            Op::Move { dst, src } | Op::ToNumeric { dst, src } => {
                let to_num = matches!(r.body[i], Op::ToNumeric { .. });
                match (
                    self.d_of(dst).map(|(_, p)| p.d),
                    self.d_of(src).map(|(_, p)| p.d),
                ) {
                    (Some(d), Some(s)) => {
                        if d != s {
                            a.fmov(d, s);
                        }
                    }
                    (Some(d), None) => {
                        // (A Number by the promotion's terms; checked when
                        // not known.)
                        let s = self.num(a, pc, src, F0);
                        a.fmov(d, s);
                    }
                    (None, Some(s)) => self.put(a, pc, dst, s),
                    (None, None) if to_num => {
                        let s = self.num(a, pc, src, F0);
                        self.put(a, pc, dst, s);
                    }
                    (None, None) => {
                        if !r.dead[i] {
                            a.ldr(9, REGS, slot(src));
                            a.str(9, REGS, slot(dst));
                        }
                    }
                }
            }
            Op::Add { dst, a: x, b: y }
            | Op::AddValue { dst, a: x, b: y }
            | Op::Sub { dst, a: x, b: y }
            | Op::Mul { dst, a: x, b: y }
            | Op::Div { dst, a: x, b: y } => {
                let dx = self.num(a, pc, x, F0);
                let dy = self.num(a, pc, y, F1);
                let d = self.out(dst);
                match r.body[i] {
                    Op::Sub { .. } => a.fsub(d, dx, dy),
                    Op::Mul { .. } => a.fmul(d, dx, dy),
                    Op::Div { .. } => a.fdiv(d, dx, dy),
                    _ => a.fadd(d, dx, dy),
                }
                self.put(a, pc, dst, d);
            }
            Op::Mod { dst, a: x, b: y } => {
                // Two integers within ±2^53 and a divisor not 0: the
                // integer remainder (the dividend's sign; a zero one `-0`
                // when the dividend is negative); else a leave.
                let dx = self.num(a, pc, x, F0);
                let dy = self.num(a, pc, y, F1);
                let leave = self.leave(a, pc);
                for (dv, xr) in [(dx, 11), (dy, 12)] {
                    a.fcvtzs(xr, dv);
                    a.scvtf(F2, xr);
                    a.fcmp(dv, F2);
                    a.b_cond(Cond::Ne, leave);
                    a.mov_imm(15, 1 << 53);
                    a.add(14, xr, 15);
                    a.mov_imm(15, 1 << 54);
                    a.cmp(14, 15);
                    a.b_cond(Cond::Hi, leave);
                }
                a.cbz(12, leave);
                a.sdiv(13, 11, 12);
                a.msub(11, 13, 12, 11);
                let nonzero = a.new_label();
                let done = a.new_label();
                let d = self.out(dst);
                a.cbnz(11, nonzero);
                // A zero remainder: the dividend's sign.
                a.fmov_to_x(9, dx);
                a.lsr_imm(9, 9, 63);
                a.lsl_imm(9, 9, 63);
                a.fmov_from_x(d, 9);
                a.b(done);
                a.bind(nonzero);
                a.scvtf(d, 11);
                a.bind(done);
                self.put(a, pc, dst, d);
            }
            Op::ValueBin {
                dst,
                op: vb,
                a: x,
                b: y,
            } => {
                // ToInt32 of each (an int32 constant as it is), the 32-bit
                // operation (a shift's count mod 32, as `ToUint32(y) & 31`),
                // and the result as a signed int32 (`>>>`: unsigned).
                let (cx, cy) = (self.int_const(x), self.int_const(y));
                let identity = matches!(
                    (vb, cy),
                    (VB_BIT_OR | VB_BIT_XOR | VB_SHL | VB_SHR | VB_USHR, Some(0))
                        | (VB_BIT_AND, Some(-1))
                );
                // (Both operands first: a check clobbers `x9` and `x11`.)
                let dx = cx.is_none().then(|| self.num(a, pc, x, F0));
                let dy = (!identity && cy.is_none()).then(|| self.num(a, pc, y, F1));
                match (cx, dx) {
                    (Some(c), _) => a.mov_imm(11, i64::from(c) as u64),
                    (None, Some(dx)) => self.int32_of(a, pc, dx, 11),
                    (None, None) => a.fail(),
                }
                if !identity {
                    match (cy, dy) {
                        (Some(c), _) => a.mov_imm(12, i64::from(c) as u64),
                        (None, Some(dy)) => self.int32_of(a, pc, dy, 12),
                        (None, None) => a.fail(),
                    }
                    match vb {
                        VB_BIT_AND => a.and_w(11, 11, 12),
                        VB_BIT_OR => a.orr_w(11, 11, 12),
                        VB_BIT_XOR => a.eor_w(11, 11, 12),
                        VB_SHL => a.lsl_w(11, 11, 12),
                        VB_SHR => a.asr_w(11, 11, 12),
                        _ => a.lsr_w(11, 11, 12),
                    }
                }
                let d = self.out(dst);
                if vb == VB_USHR {
                    a.ucvtf_w(d, 11);
                } else {
                    a.scvtf_w(d, 11);
                }
                self.put(a, pc, dst, d);
            }
            Op::BitNot { dst, a: x } => {
                let dx = self.num(a, pc, x, F0);
                self.int32_of(a, pc, dx, 11);
                a.mvn_w(11, 11);
                let d = self.out(dst);
                a.scvtf_w(d, 11);
                self.put(a, pc, dst, d);
            }
            Op::Neg { dst, a: x } => {
                let dx = self.num(a, pc, x, F0);
                let d = self.out(dst);
                a.fneg(d, dx);
                self.put(a, pc, dst, d);
            }
            Op::Step { dst, src, dec } => {
                let dx = self.num(a, pc, src, F0);
                a.fmov_imm8(F1, 0x70); // 1.0
                let d = self.out(dst);
                if dec {
                    a.fsub(d, dx, F1);
                } else {
                    a.fadd(d, dx, F1);
                }
                self.put(a, pc, dst, d);
            }
            Op::Lt { dst, a: x, b: y }
            | Op::Compare {
                dst, a: x, b: y, ..
            }
            | Op::StrictEq { dst, a: x, b: y } => {
                // (Unordered — a NaN operand — makes every one false.)
                let cond = match r.body[i] {
                    Op::Compare { op: 1, .. } => Cond::Gt,
                    Op::Compare { op: 2, .. } => Cond::Ls,
                    Op::Compare { op: 3, .. } => Cond::Ge,
                    Op::StrictEq { .. } => Cond::Eq,
                    _ => Cond::Mi,
                };
                let dx = self.num(a, pc, x, F0);
                let dy = self.num(a, pc, y, F1);
                a.fcmp(dx, dy);
                if r.fused[i] != 0 {
                    // The test right after branches on the flags; the
                    // boolean is stored only when read later.
                    if r.fused[i] == FUSED_KEPT {
                        a.cset(11, cond);
                        a.mov_imm(9, false_bits);
                        a.add(9, 9, 11);
                        a.str(9, REGS, slot(dst));
                    }
                    let Op::JumpIfFalse { target, .. } = r.body[i + 1] else {
                        a.fail();
                        return;
                    };
                    let l = self.branch_label(a, pc + 1, target);
                    a.b_cond(cond.invert(), l);
                } else if !r.dead[i] {
                    a.cset(11, cond);
                    a.mov_imm(9, false_bits);
                    a.add(9, 9, 11);
                    a.str(9, REGS, slot(dst));
                }
            }
            Op::JumpIfFalse { cond, target } => {
                if i > 0 && r.fused[i - 1] != 0 {
                    return;
                }
                let l = self.branch_label(a, pc, target);
                if let Some((_, p)) = self.d_of(cond) {
                    // A Number: false when 0 or NaN.
                    let d = p.d;
                    a.fcmp_zero(d);
                    a.b_cond(Cond::Eq, l);
                    a.b_cond(Cond::Vs, l);
                } else if self.ty(pc, cond) == T_BOOL {
                    a.ldr(9, REGS, slot(cond));
                    a.mov_imm(10, false_bits);
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, l);
                } else {
                    // A boolean inline, a Number by its value; else a leave
                    // (ToBoolean is the baseline's).
                    let leave = self.leave(a, pc);
                    let fall = a.new_label();
                    a.ldr(9, REGS, slot(cond));
                    a.mov_imm(10, false_bits);
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, l);
                    a.add_imm(10, 10, 1);
                    a.cmp(9, 10);
                    a.b_cond(Cond::Eq, fall);
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, leave);
                    a.fmov_from_x(F0, 9);
                    a.fcmp_zero(F0);
                    a.b_cond(Cond::Eq, l);
                    a.b_cond(Cond::Vs, l);
                    a.bind(fall);
                }
            }
            Op::Not { dst, a: x } => {
                // `!` of a boolean or a Number inline; else a leave.
                let true_bits = NanBox::boolean(true).to_bits();
                if let Some((_, p)) = self.d_of(x) {
                    let d = p.d;
                    a.fcmp_zero(d);
                    a.cset(11, Cond::Eq);
                    a.cset(12, Cond::Vs);
                    a.orr(11, 11, 12);
                } else if self.ty(pc, x) == T_BOOL {
                    a.ldr(9, REGS, slot(x));
                    a.mov_imm(10, false_bits);
                    a.cmp(9, 10);
                    a.cset(11, Cond::Eq);
                } else {
                    let leave = self.leave(a, pc);
                    let done = a.new_label();
                    let num = a.new_label();
                    a.ldr(9, REGS, slot(x));
                    a.mov_imm(10, false_bits);
                    a.cmp(9, 10);
                    a.cset(11, Cond::Eq);
                    a.b_cond(Cond::Eq, done);
                    a.mov_imm(10, true_bits);
                    a.cmp(9, 10);
                    a.b_cond(Cond::Ne, num);
                    a.mov_imm(11, 0);
                    a.b(done);
                    a.bind(num);
                    a.and(12, 9, QNAN_R);
                    a.cmp(12, QNAN_R);
                    a.b_cond(Cond::Eq, leave);
                    a.fmov_from_x(F0, 9);
                    a.fcmp_zero(F0);
                    a.cset(11, Cond::Eq);
                    a.cset(12, Cond::Vs);
                    a.orr(11, 11, 12);
                    a.bind(done);
                }
                if !r.dead[i] {
                    a.mov_imm(9, false_bits);
                    a.add(9, 9, 11);
                    a.str(9, REGS, slot(dst));
                }
            }
            Op::LoadGlobal { dst, ref name, .. } => {
                if let Some((_, p)) = self.g_of(name) {
                    // The binding's value is in its register.
                    let g = p.d;
                    if let Some((_, q)) = self.d_of(dst) {
                        if q.d != g {
                            a.fmov(q.d, g);
                        }
                    } else {
                        self.put(a, pc, dst, g);
                    }
                    return;
                }
                let Some(site) = r.gsite[i] else {
                    a.fail();
                    return;
                };
                // Through the address the entry validated.
                a.mov_wide(11, site);
                a.ldr(13, 11, 8);
                a.ldr(9, 13, 0);
                if r.spec[i] || self.d_of(dst).is_some() {
                    // Taken as a Number: a leave after the read when it is
                    // not one (the value stored, the baseline goes on).
                    let f = self.flush_at(pc) & !self.d_of(dst).map_or(0, |(k, _)| 1u32 << k);
                    let not_num = self.exit(a, f, Some(dst), true, pc + 1);
                    a.and(11, 9, QNAN_R);
                    a.cmp(11, QNAN_R);
                    a.b_cond(Cond::Eq, not_num);
                    if let Some((_, q)) = self.d_of(dst) {
                        a.fmov_from_x(q.d, 9);
                    } else if !r.dead[i] {
                        a.str(9, REGS, slot(dst));
                    }
                } else if !r.dead[i] {
                    a.str(9, REGS, slot(dst));
                }
            }
            Op::StoreGlobal { src, ref name, .. } => {
                if let Some((_, p)) = self.g_of(name) {
                    // Into the binding's register (flushed on exit).
                    let g = p.d;
                    let s = self.num(a, pc, src, F0);
                    if s != g {
                        a.fmov(g, s);
                    }
                    return;
                }
                let Some(site) = r.gsite[i] else {
                    a.fail();
                    return;
                };
                match self.d_of(src) {
                    Some((_, p)) => {
                        let d = p.d;
                        a.fmov_to_x(9, d);
                        a.mov_imm(10, CANONICAL_NAN);
                        a.fcmp(d, d);
                        a.csel(9, 9, 10, Cond::Vc);
                    }
                    None => a.ldr(9, REGS, slot(src)),
                }
                a.mov_wide(11, site);
                a.ldr(13, 11, 8);
                a.str(9, 13, 0);
            }
            Op::Return { .. } | Op::Throw { .. } => {
                let f = self.flush_at(pc);
                let l = self.exit(a, f, None, false, pc);
                a.b(l);
            }
            _ => a.fail(),
        }
    }

    /// The back-edge: the poll every countdown, else on to the top.
    fn back_edge(&mut self, a: &mut A64Assembler) {
        let r = self.r;
        a.sub_imm(COUNT, COUNT, 1);
        a.cbnz(COUNT, self.top);
        // The poll: everything flushed (the helper may run the collector,
        // or ask the body to leave at the header), then the region afresh.
        let mut m = 0u32;
        for (k, p) in r.promos.iter().enumerate() {
            if p.carried && p.dirty {
                m |= 1 << k;
            }
        }
        self.flush(a, m);
        a.mov_wide(10, self.leaves);
        a.str(ZR, 10, 0);
        a.mov(0, CTX);
        a.mov(1, REGS);
        a.mov_imm(2, self.env.n_regs as u64);
        a.mov_wide(3, self.env.ops.as_ptr() as u64);
        a.mov_imm(4, self.env.ops.len() as u64);
        a.mov_imm(5, r.head as u64);
        a.call_abs(self.env.backedge);
        a.mov_imm(9, NanBox::jit_throw_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, self.env.thrown);
        a.mov_imm(9, NanBox::jit_exit_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, self.env.epilogue);
        a.mov(COUNT, 0);
        a.b(self.entry);
    }
}

/// The planner and emitter on any host (running the code is the aarch64
/// suite's job: `tests/jit_numeric_a64.rs`).
#[cfg(test)]
mod tests {
    use super::*;

    fn protos(src: &str) -> Vec<crate::nbvm::FnProto> {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        let mut table = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut table).expect("compile");
        table
    }

    /// `proto`'s plan, with fake global site addresses.
    fn plan_of(proto: &crate::nbvm::FnProto) -> Plan {
        let entries = super::super::a64_generic::osr_entries(&proto.ops);
        let globals: Vec<u64> = (0..proto.ops.len() as u64)
            .map(|k| 0x1_0000 + 16 * k)
            .collect();
        plan(&proto.ops, proto.n_regs, &entries, &globals)
    }

    /// Emits every region of `proto` into a body of bare labels and
    /// finishes it.
    fn encodes(proto: &crate::nbvm::FnProto, plan: &Plan) -> bool {
        let mut a = A64Assembler::new();
        let labels: Vec<Label> = (0..=proto.ops.len()).map(|_| a.new_label()).collect();
        let epilogue = a.new_label();
        let thrown = a.new_label();
        let env = Env {
            labels: &labels,
            epilogue,
            thrown,
            n_regs: proto.n_regs,
            ops: &proto.ops,
            backedge: 0x3000,
        };
        for (pc, &l) in labels.iter().enumerate().take(proto.ops.len()) {
            a.bind(l);
            emit(&mut a, plan, pc, &env);
            a.nop();
        }
        a.bind(labels[proto.ops.len()]);
        a.bind(epilogue);
        a.bind(thrown);
        a.ret();
        a.finish().is_some()
    }

    #[test]
    fn a_counted_sum_is_a_region_with_its_bound_checked() {
        let ps = protos(
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s; } f(3);",
        );
        let f = &ps[1];
        let plan = plan_of(f);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        // The bound (the parameter, register 0) is checked on entry; the sum
        // and the counter live in FP registers.
        assert_eq!(r.checks, [0]);
        assert!(r.promos.len() >= 2, "{:?}", r.promos);
        assert!(
            r.promos
                .iter()
                .all(|p| (FIRST_D..FIRST_D + N_D as u8).contains(&p.d))
        );
        assert!(encodes(f, &plan));
    }

    #[test]
    fn loops_with_calls_or_property_ops_are_not_regions() {
        for src in [
            "function f(n, g) { let s = 0; for (let i = 0; i < n; i++) s += g(i); return s; } f(3, Math.abs);",
            "function f(o, n) { let s = 0; for (let i = 0; i < n; i++) s += o.x; return s; } f({ x: 1 }, 3);",
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) { try { s += i; } catch (e) {} } return s; } f(3);",
        ] {
            let ps = protos(src);
            assert!(plan_of(&ps[1]).is_empty(), "{src}");
        }
    }

    #[test]
    fn global_bindings_are_promoted() {
        let ps = protos(
            "let a = 0, b = 1.5; for (let i = 0; i < 100; i++) { a = (a + i * 3) | 0; b = b * 0.5 + 1; }",
        );
        let plan = plan_of(&ps[0]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let names: Vec<&str> = r
            .promos
            .iter()
            .filter_map(|p| match &p.home {
                Home::Global(n) => Some(n.as_str()),
                Home::Reg(_) => None,
            })
            .collect();
        assert!(
            names.contains(&"a") && names.contains(&"b"),
            "{:?}",
            r.promos
        );
        assert!(encodes(&ps[0], &plan));
    }

    #[test]
    fn a_value_written_a_non_number_stays_in_the_register_file() {
        let ps = protos(
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) { s += (i === 5 ? true : i); } return s; } f(3);",
        );
        let plan = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        // The sum (`AddValue`'s result, and `s` it is moved to) is no
        // promoted value: one of its writes may be no Number (`s + true`
        // is one, but the analysis does not know it).
        let ops = &ps[1].ops;
        let sum = ops
            .iter()
            .find_map(|o| match *o {
                Op::AddValue { dst, .. } => Some(dst),
                _ => None,
            })
            .expect("an AddValue");
        let s = ops
            .iter()
            .find_map(|o| match *o {
                Op::Move { dst, src } if src == sum => Some(dst),
                _ => None,
            })
            .expect("its move");
        assert!(
            r.promos
                .iter()
                .all(|p| p.home != Home::Reg(sum) && p.home != Home::Reg(s)),
            "{:?}",
            r.promos
        );
        assert!(encodes(&ps[1], &plan));
    }

    #[test]
    fn every_region_op_encodes() {
        let src = "function f(n, m) { let a = 0, b = 1, c = 0.5, d = 0, e = 0, t; \
            for (let i = 0; i < n; i++) { \
              a = (a + i * 3) | 0; b = (b ^ -i) >>> 0; c = c / 1.5 - i % 7; d = ~d + (i << 3) + (i >> 1); \
              e = -e + (i & 255) + (m % 3); t = !(i & 1); if (t) d--; if (i % 3) e++; \
              if (i === m) break; if (c > 1e9) return c; \
            } return a + b + c + d + e; } f(3, 1);";
        let ps = protos(src);
        let plan = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        assert!(encodes(&ps[1], &plan));
    }
}
