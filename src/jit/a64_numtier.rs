//! The aarch64 numeric tier (`ROADMAP.md` §2.1, as the x86-64 tier's
//! `numeric`): **loop regions** of the baseline body (`a64_generic`) whose
//! arithmetic runs on Numbers held in FP registers, with no type guard
//! where the types are proven and no memory traffic for the values they
//! keep in registers.
//!
//! # Regions
//!
//! A region is a loop `head..=end` (`end` the unconditional back-edge
//! `Jump` to `head`) whose ops are all ones this module emits
//! ([`region_op`]): constants, moves, arithmetic, `%`, the bitwise operators
//! and shifts, the comparisons, `!`, branches, global binding reads and
//! writes through their sites' caches, property and element reads and
//! writes, `Math.f(…)` and a `for (… of …)` step over a plain array. No
//! branch enters it but at its header, no catch entry or other entry point
//! lies inside it, and nothing inside it branches backward but its
//! back-edge and the back-edges of the loops it contains: a **loop nest**
//! is one region ([`candidates`]), whose inner loops ([`Inner`]) poll at
//! their back-edges as the region does and have an entry of their own at
//! their headers, which the baseline takes after a leave inside them (its
//! own back-edge of that loop), after a leave before them (falling into
//! the header) and on an on-stack replacement there.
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
//! the region again). An op no region emits on a path the loop does not
//! always take is a **leave point** ([`run_ops`]): the region leaves there,
//! and what only it leads to is the baseline's (a call in an arm the loop
//! seldom takes). A region whose leaves (and failed entries) reach
//! [`LEAVE_LIMIT`], each back-edge poll halving the count, is off for good
//! (its entry goes straight to the baseline). Its back-edge polls as the
//! baseline's does (the countdown in `x21`), with the registers flushed
//! around the call; after it, the region is entered afresh (the poll may
//! have run the collector, changed a global binding, …).
//!
//! # Types
//!
//! The region's register types are the function's (`numeric::infer`, the
//! JavaScript semantics of each op) narrowed by what the region's fast
//! paths write (an arithmetic op computes only over Numbers, any other
//! operand a leave, so its result is a Number) and by what the entry checks:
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
//!
//! # Objects and arrays
//!
//! No op of a region changes an object's layout, an array or a cache, so
//! what a walk of a receiver finds holds until the region is left: a
//! receiver no op of the region writes is walked on every entry into it,
//! its sites' slot addresses kept in native frame words ([`Region::inv`]),
//! as are the length and elements of an array it does not write or reads
//! from a global binding it does not write ([`Region::arrays`]); one an
//! inner loop does not write, on every entry into that loop
//! ([`Inner::inv`]). Any other receiver is walked once per straight stretch
//! of the body.

// Only an aarch64 build runs this tier (the emitter is built and tested
// everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, FReg, Reg, SP, Shift, ZR};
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
/// The leave count (an operand the fast path does not handle, a leave
/// point, a failed entry: each counts one, each back-edge poll halves the
/// count) at which a region is off for good: one that leaves on about half
/// its iterations or more reaches it.
const LEAVE_LIMIT: u64 = 1024;
/// The canonical Number NaN (`nanbox::CANONICAL_NAN`).
const CANONICAL_NAN: u64 = 0xfff8_0000_0000_0000;
/// [`Region::fused`]: the result only the test reads.
const FUSED: u8 = 1;
/// [`Region::fused`]: the result read past the test too.
const FUSED_KEPT: u8 = 2;
/// The inline slots of an object (`crate::object::INLINE_SLOTS`), and
/// where its far spill begins.
const INLINE: i64 = crate::object::INLINE_SLOTS as i64;
const FAR_FROM: i64 = crate::object::FAR_FROM as i64;
/// How many receivers' walks the emitter holds at once (in `x0..=x3`).
const RECV_PAIRS: u8 = 2;
/// The most invariant-receiver sites a region keeps frame words for.
const MAX_SITE_WORDS: i64 = 64;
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

/// Whether the planner reports its regions on stderr
/// (`KATAAN_JIT_A64NUM_LOG=1`; read once per process).
fn log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64NUM_LOG").is_some_and(|v| v != "0"))
}

/// A set of a region's promoted values (indices into
/// [`Region::promos`], which has no bound: values whose intervals do not
/// overlap share a register).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mask(Vec<u64>);

impl Mask {
    /// No value of `n`.
    fn empty(n: usize) -> Self {
        Self(alloc::vec![0; n.div_ceil(64)])
    }

    /// Every value of `n`.
    fn all(n: usize) -> Self {
        let mut m = Self::empty(n);
        for i in 0..n {
            m.set(i);
        }
        m
    }

    fn set(&mut self, i: usize) {
        if let Some(w) = self.0.get_mut(i / 64) {
            *w |= 1u64 << (i % 64);
        }
    }

    fn clear(&mut self, i: usize) {
        if let Some(w) = self.0.get_mut(i / 64) {
            *w &= !(1u64 << (i % 64));
        }
    }

    fn has(&self, i: usize) -> bool {
        self.0
            .get(i / 64)
            .is_some_and(|w| w & (1u64 << (i % 64)) != 0)
    }

    /// `self` ∩ `other`.
    fn and_with(&mut self, other: &Mask) {
        for (k, w) in self.0.iter_mut().enumerate() {
            *w &= other.0.get(k).copied().unwrap_or(0);
        }
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&w| w == 0)
    }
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
    /// An integer value ([`int_regs`]): `d` is then a general register
    /// holding the integer, sign-extended.
    int: bool,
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
    defs: Vec<Mask>,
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
    /// Per region pc: for a property op, its site's inline cache
    /// (`a64_generic::Sites::caches`).
    csite: Vec<Option<u64>>,
    /// Per region pc: for a `Math.f(…)` call, its method site
    /// (`a64_generic::Sites::call_methods`) and, when the region proves the
    /// built-in once on entry, the global binding its receiver is read from.
    msite: Vec<Option<(u64, Option<alloc::string::String>)>>,
    /// Per region pc: whether a branch lands there (what the emitter knows
    /// of the receivers it walked ends there).
    lands: Vec<bool>,
    /// The **invariant receivers**: registers the region does not write
    /// that its property sites read or write, each with its sites' pcs.
    /// Each is walked once, on entry, where each of its sites is checked to
    /// hit (its cache's shape the object's, its slot the object's; for a
    /// write, no flag keeping stores out of line) and the slot's address
    /// kept in a native frame word ([`Region::site_word`]): no op of the
    /// region changes an object's layout or a cache.
    inv: Vec<(Src, Vec<usize>)>,
    /// Per region pc: for a site of an invariant receiver, its frame
    /// word's offset from the native stack pointer.
    site_word: Vec<Option<i64>>,
    /// Per region pc: where a leave from the op before it runs goes (its
    /// own pc, or the first of the ops [`fold`] folded it with).
    leave_at: Vec<usize>,
    /// The callee-saved registers integers are kept in ([`INT_REGS`]), each
    /// with the frame word its caller's value is kept in while the region
    /// runs.
    saves: Vec<(Reg, i64)>,
    /// The bytes the region's entry reserves below the native stack
    /// pointer for those words (`0`: none), released at every exit.
    frame: i64,
    /// Per region pc: for a `LoadGlobal` whose value the region takes as a
    /// Number (some arithmetic reads it) without promoting the binding, and
    /// for a property or element read some arithmetic reads, `true` (a
    /// leave after the read when it is not a Number).
    spec: Vec<bool>,
    /// The registers not live at the header whose every write in the region
    /// is one Number constant: `(register, its bits)`.
    konsts: Vec<(u16, u64)>,
    /// A loop nest's inner loops, by header (empty for an innermost loop).
    loops: Vec<Inner>,
    /// The **invariant arrays**: where each is found, the first of the two
    /// frame words its length and the address of its elements are kept in,
    /// and the inner loop (an index into [`Region::loops`]) on every entry
    /// into which it is walked, if not the region's.
    arrays: Vec<(Src, i64, Option<usize>)>,
    /// Per region pc: for an element read, `.length` or array step on an
    /// invariant array, its index in [`Region::arrays`].
    arr_at: Vec<Option<usize>>,
    /// Per region pc: a `LoadGlobal` left out, its register only read by
    /// the hoisted array op after it.
    sunk: Vec<bool>,
    /// Per region pc: whether the region runs the op ([`run_ops`]; a leave
    /// point is a `PopHandler` in [`Region::body`]).
    run: Vec<bool>,
    /// Per region pc: for a `CallWithMethod` of a `Math` function, its
    /// call site (`a64_generic::Sites::calls`), whose identity memo says
    /// which built-in the method read before the arguments is.
    wsite: Vec<Option<u64>>,
    /// Per region pc: for a `GetMethod`, its method site, whose chain
    /// cache (an own data property of the receiver's layout, its slot) its
    /// helper fills for a method read so (`Math.min` before the arguments
    /// of the call it is for): where the read finds the method when the
    /// site's own cache does not have it.
    gmsite: Vec<Option<u64>>,
    /// Per region pc: a `RequireObjectCoercible` of a receiver walked on
    /// entry (an object), which emits nothing.
    roc_free: Vec<bool>,
    /// Whether this is the **double version** of the region with the same
    /// header: planned with no integer kept in a general register, it is
    /// emitted beneath that one, whose entries go to its entries (at the
    /// header, at an inner loop's) when an integer they would load is no
    /// int32.
    is_alt: bool,
}

/// Where an invariant receiver ([`Region::inv`], [`Inner::inv`]) or array
/// ([`Region::arrays`]) is found.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Src {
    /// In a register.
    Reg(u16),
    /// In a global binding.
    Global(alloc::string::String),
}

/// An inner loop of a nest ([`Region::loops`]): its back-edge polls as the
/// region's does, and the baseline enters the region at its header (the
/// baseline's own back-edge of it after a leave inside it, falling into it
/// after a leave before it, an on-stack replacement there) through an entry
/// of its own ([`Emitter::run_inner`]).
#[derive(Debug)]
struct Inner {
    head: usize,
    end: usize,
    /// The registers that entry checks to be Numbers (live at the header,
    /// assumed Numbers there by the region, not proven so).
    checks: Vec<u16>,
    /// Whether there is that entry at all (no register live at the header
    /// is assumed of a narrower type that is no Number).
    entry: bool,
    /// The registers live at the header (the promoted ones that entry
    /// loads).
    live: Vec<u16>,
    /// The loop's own invariant receivers ([`Region::inv`]'s, for registers
    /// the region writes but this loop does not): walked on every entry
    /// into it, falling into its header in the region or entering there
    /// from the baseline.
    inv: Vec<(Src, Vec<usize>)>,
}

/// The numeric tier's plan for one body: its regions, and a leave counter
/// per region (the code points into it; the plan lives with the body).
#[derive(Default)]
pub(crate) struct Plan {
    regions: Vec<Region>,
    leaves: Vec<core::cell::UnsafeCell<u64>>,
    /// While a body is emitted: per inner loop header of a region emitted
    /// so far, `(header, the region's label past that loop's entry walks,
    /// the baseline's own code for the header past its entry)`
    /// ([`Emitter::run_inner`]).
    inner: core::cell::RefCell<Vec<InnerLabels>>,
}

/// [`Plan::inner`]'s labels of an inner loop's header: `(header, the
/// region's label past that loop's walks, the baseline's own code for the
/// header, and the double version's label past them and its entry there)`.
type InnerLabels = (usize, Label, Label, Option<(Label, Label)>);

#[cfg(test)]
impl Plan {
    /// How many regions the body has (double versions aside).
    fn len(&self) -> usize {
        self.regions.iter().filter(|r| !r.is_alt).count()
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
        | Op::GetProp { .. }
        | Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::GetKey { .. }
        | Op::ArrayLen { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::Return { .. }
        | Op::Throw { .. } => true,
        // `Math.f(…)` of the functions computed in place (`math_of`), the
        // method read first or not (`Math.max(a.m, 0.5)`: `GetMethod`, the
        // arguments, `CallWithMethod`).
        Op::CallMethod { key, args, .. } | Op::CallWithMethod { key, args, .. } => {
            math_of(key, args.len()).is_some()
        }
        Op::GetMethod { .. } => true,
        // A `for (… of …)` step, by index over a plain array (its cursor
        // and array in a pair of registers: `nbvm::iter_fast`).
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        } => {
            usize::from(*next) == usize::from(*iter) + 1
                && dst != done
                && dst != iter
                && dst != next
                && done != iter
                && done != next
        }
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

/// The inline `Math` function a `CallMethod` of `key` with `argc`
/// arguments is, if any (`a64_math::of`).
fn math_of(key: &str, argc: usize) -> Option<(u16, super::a64_math::MathF)> {
    super::a64_math::of(key, argc)
}

/// Up to six registers.
type Regs = ([u16; 6], usize);

/// `rs` as a [`Regs`] (at most six).
fn regs_of(rs: &[u16]) -> Regs {
    let mut out = [0u16; 6];
    let k = rs.len().min(6);
    out[..k].copy_from_slice(&rs[..k]);
    (out, k)
}

/// The registers `op` reads as Numbers when its fast path runs (an
/// arithmetic or comparison operand, an index, a value stored in place, a
/// `Math` function's argument).
fn num_reads(op: &Op) -> Regs {
    match op {
        Op::GetKey { key, .. } => regs_of(&[*key]),
        Op::SetProp { src, .. } | Op::SetPropStrict { src, .. } => regs_of(&[*src]),
        Op::CallMethod { args, .. } | Op::CallWithMethod { args, .. } if args.len() <= 5 => {
            regs_of(args)
        }
        _ => num_reads2(op),
    }
}

/// [`num_reads`] of the arithmetic ops.
fn num_reads2(op: &Op) -> Regs {
    let (rs, k) = num_reads_ab(op);
    regs_of(&rs[..k])
}

/// The arithmetic and comparison operands of `op`.
fn num_reads_ab(op: &Op) -> ([u16; 2], usize) {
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
fn reads(op: &Op) -> Regs {
    match op {
        Op::Move { src, .. }
        | Op::StoreGlobal { src, .. }
        | Op::Return { src }
        | Op::Throw { src }
        | Op::RequireObjectCoercible { src, .. } => regs_of(&[*src]),
        Op::JumpIfFalse { cond, .. } => regs_of(&[*cond]),
        Op::Not { a, .. } => regs_of(&[*a]),
        Op::GetProp { obj, .. } | Op::GetMethod { obj, .. } => regs_of(&[*obj]),
        Op::ArrayLen { arr, .. } => regs_of(&[*arr]),
        Op::SetProp { obj, src, .. } | Op::SetPropStrict { obj, src, .. } => regs_of(&[*obj, *src]),
        Op::GetKey { obj, key, .. } => regs_of(&[*obj, *key]),
        Op::CallMethod { recv, args, .. } if args.len() <= 5 => {
            let mut v = alloc::vec![*recv];
            v.extend_from_slice(args);
            regs_of(&v)
        }
        Op::IterNext {
            done, iter, next, ..
        } => regs_of(&[*done, *iter, *next]),
        Op::CallWithMethod {
            callee, recv, args, ..
        } if args.len() <= 4 => {
            let mut v = alloc::vec![*callee, *recv];
            v.extend_from_slice(args);
            regs_of(&v)
        }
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
        | Op::LoadGlobal { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallWithMethod { dst, .. } => Some(dst),
        _ => None,
    }
}

/// Every register `op` writes: [`written`]'s, and an array step's
/// (`IterNext`) `done` and cursor besides its value.
fn writes(op: &Op) -> Regs {
    match *op {
        Op::IterNext {
            dst, done, iter, ..
        } => regs_of(&[dst, done, iter]),
        _ => written(op).map_or(([0; 6], 0), |d| regs_of(&[d])),
    }
}

/// Whether `op` writes register `r` (a folded-away op writes nothing).
fn writes_reg(op: &Op, r: u16) -> bool {
    let (ws, k) = writes(op);
    !is_nop(op) && ws[..k].contains(&r)
}

/// The registers of a by-index array step (`IterNext`): its value, its
/// `done` flag, its cursor and its array, which the region keeps in the
/// register file.
fn step_regs(op: &Op) -> Regs {
    match *op {
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        } => regs_of(&[dst, done, iter, next]),
        _ => ([0; 6], 0),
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
        | Op::LoadGlobal { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallWithMethod { dst, .. } => *dst = to,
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

/// The addresses of a body's sites a region's code reads, in op order
/// (`a64_generic::Sites`): each global binding op's `[epoch, address]`
/// pair, each property op's inline cache, each `CallMethod`'s method site.
pub(crate) struct SiteAddrs {
    pub globals: Vec<u64>,
    pub caches: Vec<u64>,
    pub call_methods: Vec<u64>,
    /// Each call op's call site (`a64_generic::Sites::calls`).
    pub calls: Vec<u64>,
    /// Each `GetMethod`'s method site (`a64_generic::Sites::methods`),
    /// whose chain cache its helper fills.
    pub methods: Vec<u64>,
}

impl SiteAddrs {
    /// `sites`' addresses.
    pub(crate) fn of(sites: &super::a64_generic::Sites) -> Self {
        Self {
            globals: sites.globals.iter().map(|g| g.get() as u64).collect(),
            caches: sites.caches.iter().map(|c| c.get() as u64).collect(),
            call_methods: sites.call_methods.iter().map(|m| m.get() as u64).collect(),
            calls: sites.calls.iter().map(|c| c.get() as u64).collect(),
            methods: sites.methods.iter().map(|(m, _)| m.get() as u64).collect(),
        }
    }
}

/// Per pc: each global op's site pair, each property op's cache, each
/// `CallMethod`'s method site ([`SiteAddrs`] by pc).
struct PcSites {
    globals: Vec<Option<u64>>,
    caches: Vec<Option<u64>>,
    methods: Vec<Option<u64>>,
    calls: Vec<Option<u64>>,
    gmethods: Vec<Option<u64>>,
}

/// Plans the numeric tier's regions of `ops` (a baseline body over
/// `n_regs` registers whose entry points are `entries`, its sites at
/// `addrs`).
pub(crate) fn plan(ops: &[Op], n_regs: usize, entries: &[usize], addrs: &SiteAddrs) -> Plan {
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
    // The candidate loops, each with its inner loops (a nest's).
    let cands = candidates(ops, n_regs, entries, &catches);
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
    // Each site, by pc.
    let mut ps = PcSites {
        globals: alloc::vec![None; n],
        caches: alloc::vec![None; n],
        methods: alloc::vec![None; n],
        calls: alloc::vec![None; n],
        gmethods: alloc::vec![None; n],
    };
    let (mut kg, mut kc, mut km, mut kk, mut kgm) = (0, 0, 0, 0, 0);
    for (pc, op) in ops.iter().enumerate() {
        if super::a64_generic::global_op(op) {
            ps.globals[pc] = addrs.globals.get(kg).copied();
            kg += 1;
        }
        if super::a64_generic::cache_op(op) {
            ps.caches[pc] = addrs.caches.get(kc).copied();
            kc += 1;
        }
        if matches!(op, Op::CallMethod { .. }) {
            ps.methods[pc] = addrs.call_methods.get(km).copied();
            km += 1;
        }
        if super::a64_generic::call_op(op) {
            ps.calls[pc] = addrs.calls.get(kk).copied();
            kk += 1;
        }
        if matches!(op, Op::GetMethod { .. }) {
            ps.gmethods[pc] = addrs.methods.get(kgm).copied();
            kgm += 1;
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
    // Outermost first: a loop inside a region is part of it.
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for (head, end, loops) in cands.into_iter().rev() {
        if taken.iter().any(|&(h, e)| h <= end && head <= e) {
            continue;
        }
        let mut cx = Cx {
            ops,
            head,
            end,
            n_regs,
            types: &types,
            is_live: &is_live,
            landing: &landing,
            loops: &loops,
            ints: true,
        };
        let r = plan_region(&cx, &ps);
        if r.is_some() {
            taken.push((head, end));
        }
        // A region with integers gets a double version, which its entries
        // go to when an integer they load is no int32 (an `i++` past
        // 2^31 - 1 left for the baseline, whose back-edge enters again).
        cx.ints = false;
        let alt = r
            .as_ref()
            .filter(|r| r.promos.iter().any(|p| p.int))
            .and_then(|_| plan_region(&cx, &ps))
            .map(|mut a| {
                a.is_alt = true;
                a
            });
        if log_enabled() {
            match &r {
                Some(r) => std::eprintln!(
                    "[a64num] region {head}..={end}: checks {:?}, promoted {:?}, Number reads at {:?}",
                    r.checks,
                    r.promos.iter().map(|p| (&p.home, p.d)).collect::<Vec<_>>(),
                    r.spec
                        .iter()
                        .enumerate()
                        .filter(|&(_, &s)| s)
                        .map(|(i, _)| head + i)
                        .collect::<Vec<_>>()
                ),
                None => std::eprintln!("[a64num] loop {head}..={end}: no region"),
            }
            if alt.is_some() {
                std::eprintln!("[a64num] region {head}..={end}: and its double version");
            }
        }
        for r in r.into_iter().chain(alt) {
            out.regions.push(r);
            out.leaves.push(core::cell::UnsafeCell::new(0));
        }
    }
    // (In pc order, as the emitter meets their headers; a double version
    // after its region. Each region keeps its leave counter.)
    let mut order: Vec<usize> = (0..out.regions.len()).collect();
    order.sort_by_key(|&k| (out.regions[k].head, out.regions[k].is_alt));
    let mut leaves: Vec<Option<core::cell::UnsafeCell<u64>>> =
        out.leaves.into_iter().map(Some).collect();
    out.leaves = order.iter().filter_map(|&k| leaves[k].take()).collect();
    let mut regions: Vec<Option<Region>> = out.regions.into_iter().map(Some).collect();
    out.regions = order.iter().filter_map(|&k| regions[k].take()).collect();
    out
}

/// A loop that may be a region ([`candidates`]): its header, its
/// back-edge, its inner loops' headers and back-edges.
type Cand = (usize, usize, Vec<(usize, usize)>);

/// The loops of `ops` that may be regions, smallest first, each as
/// `(header, back-edge, inner loops)`: every op one a region emits, no
/// catch entry inside, no branch from outside into the body past the
/// header, no entry point inside but an inner loop's header, and no
/// backward branch inside but the back-edges of inner loops that may be
/// regions themselves (a **loop nest**: its inner loops, at every depth,
/// as `(header, back-edge)`).
fn candidates(ops: &[Op], n_regs: usize, entries: &[usize], catches: &[usize]) -> Vec<Cand> {
    let n = ops.len();
    let mut backs: Vec<(usize, usize)> = ops
        .iter()
        .enumerate()
        .filter_map(|(e, op)| match *op {
            Op::Jump { target: h } if h <= e => Some((h, e)),
            _ => None,
        })
        .collect();
    backs.sort_by_key(|&(h, e)| (e - h, h));
    let mut out: Vec<Cand> = Vec::new();
    for &(head, end) in &backs {
        if end - head + 1 > MAX_OPS || (end - head + 1) * n_regs > MAX_TYPES {
            continue;
        }
        let body = head..=end;
        let (run, leave) = run_ops(ops, head, end);
        let runs = |pc: usize| (head..=end).contains(&pc) && run[pc - head];
        let mut inner: Vec<(usize, usize)> = Vec::new();
        // (The back-edge reached past no leave point.)
        let mut ok = run[end - head];
        for pc in body.clone() {
            let Some(t) = target(&ops[pc]) else {
                continue;
            };
            if !runs(pc) {
                continue;
            }
            if pc == end || (t > pc && t <= n) {
                continue;
            }
            // (Backward: an inner loop's back-edge, the loop a candidate.)
            let nested = t > head
                && matches!(ops[pc], Op::Jump { .. })
                && out.iter().any(|&(h, e, _)| (h, e) == (t, pc));
            if !nested {
                ok = false;
                break;
            }
            inner.push((t, pc));
        }
        ok = ok
            && !catches.iter().any(|&c| runs(c))
            && !entries
                .iter()
                .any(|&e| e > head && runs(e) && !inner.iter().any(|&(h, _)| h == e))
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
            inner.sort_unstable();
            if log_enabled() {
                let leaves: Vec<&Op> = body
                    .clone()
                    .filter(|&pc| leave[pc - head])
                    .map(|pc| &ops[pc])
                    .collect();
                if !leaves.is_empty() {
                    std::eprintln!("[a64num] loop {head}..={end}: leaves at {leaves:?}");
                }
            }
            out.push((head, end, inner));
        } else if log_enabled() {
            let bad: Vec<&Op> = body
                .clone()
                .filter(|&pc| runs(pc) && !region_op(&ops[pc]))
                .map(|pc| &ops[pc])
                .collect();
            std::eprintln!("[a64num] loop {head}..={end}: not a region: {bad:?}");
        }
    }
    out
}

/// Per op of loop `head..=end`: whether a region of it runs it, and
/// whether it is a **leave point**, where the region leaves for the
/// baseline, which runs it and the rest of the iteration. An op is doomed
/// when it is one no region emits, or when every way on from it (in the
/// iteration) reaches such an op before the back-edge or an exit: the
/// first doomed op on a path is a leave point (a call in an arm a loop
/// seldom takes, `if (i === k) log(i)`, leaves where the arm begins, the
/// arm's own reads and global sites the baseline's). The region runs what
/// it reaches from the header in pc order (the body branches forward but
/// for its loops' back-edges), a leave point going nowhere.
fn run_ops(ops: &[Op], head: usize, end: usize) -> (Vec<bool>, Vec<bool>) {
    let len = end - head + 1;
    let succ = |pc: usize| -> [usize; 2] {
        match ops[pc] {
            Op::Jump { target } => [target, usize::MAX],
            Op::JumpIfFalse { target, .. } => [pc + 1, target],
            _ => [pc + 1, usize::MAX],
        }
    };
    let mut doomed = alloc::vec![false; len];
    for pc in (head..=end).rev() {
        let op = &ops[pc];
        doomed[pc - head] = !region_op(op)
            || (pc != end
                && !exit_op(op)
                && succ(pc)
                    .iter()
                    .filter(|&&t| t != usize::MAX)
                    .all(|&t| t > pc && t <= end && doomed[t - head]));
    }
    let mut run = alloc::vec![false; len];
    run[0] = true;
    for (i, op) in ops[head..=end].iter().enumerate() {
        let pc = head + i;
        if !run[i] || pc == end || exit_op(op) || doomed[i] {
            continue;
        }
        for t in succ(pc) {
            if t > head && t <= end {
                run[t - head] = true;
            }
        }
    }
    let leave: Vec<bool> = run.iter().zip(&doomed).map(|(&r, &d)| r && d).collect();
    (run, leave)
}

/// Per op of region `head..=end` (`run` and `leave` from [`run_ops`]):
/// whether the innermost loop around it (an inner loop of `loops`, else
/// the region's) may finish an iteration without running it — a jump the
/// region runs, inside that loop, passes over it. What the entry or an
/// inner loop's walks check of an op that is not (a site, an array, a
/// `Math.f` proof) the baseline makes true by running a whole iteration of
/// that loop after the check fails; one in an arm the loop seldom takes,
/// it might not for a long while, so the region checks that op where it
/// runs.
fn bypassed(
    ops: &[Op],
    (head, end): (usize, usize),
    loops: &[(usize, usize)],
    (run, leave): (&[bool], &[bool]),
) -> Vec<bool> {
    let len = end - head + 1;
    // The innermost loop around each op, as `(header, back-edge)`.
    let inner = |pc: usize| {
        loops
            .iter()
            .filter(|&&(h, e)| h <= pc && pc <= e)
            .max_by_key(|&&(h, _)| h)
            .copied()
            .unwrap_or((head, end))
    };
    let mut out = alloc::vec![false; len];
    for (i, op) in ops[head..=end].iter().enumerate() {
        let u = head + i;
        if !run[i] || leave[i] {
            continue;
        }
        let Some(v) = target(op) else {
            continue;
        };
        // (A jump over ops, to one the region runs, within one loop.)
        if v <= u + 1 || v > end || !run[v - head] {
            continue;
        }
        if v > inner(u).1 {
            continue;
        }
        for o in &mut out[i + 1..v - head] {
            *o = true;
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
    /// A nest's inner loops, as `(header, back-edge)`.
    loops: &'a [(usize, usize)],
    /// Whether the region may keep integers in general registers (else it
    /// is a double version, [`Region::is_alt`]).
    ints: bool,
}

impl Cx<'_> {
    /// Whether register `r` is live at the region's header or at an inner
    /// loop's: its value there is carried around a loop.
    fn carried(&self, r: u16) -> bool {
        (self.is_live)(self.head, r) || self.loops.iter().any(|&(h, _)| (self.is_live)(h, r))
    }
}

/// The types of the region's `body` (see [`Region::types`]) from `seed`
/// on entry to its header, with what the ops at the pcs `num_out` says
/// write taken as Numbers (their fast paths write only Numbers, or check
/// what they read); and the out-state of the op at each region pc.
fn region_types(
    cx: &Cx,
    body: &[Op],
    seed: &[u8],
    num_out: &dyn Fn(usize) -> bool,
) -> (Vec<u8>, Vec<u8>) {
    let (head, end, n_regs) = (cx.head, cx.end, cx.n_regs);
    let len = end - head + 1;
    let mut rows = alloc::vec![T_BOT; len * n_regs];
    let mut outs = alloc::vec![T_BOT; len * n_regs];
    let mut reached = alloc::vec![false; len];
    rows[..n_regs].copy_from_slice(seed);
    reached[0] = true;
    let mut s = alloc::vec![T_BOT; n_regs];
    // In pc order (the body branches forward but for its inner loops'
    // back-edges, after which it is gone over again until nothing grows).
    let mut again = true;
    while again {
        again = false;
        for pc in head..=end {
            let i = pc - head;
            if !reached[i] {
                continue;
            }
            let op = &body[i];
            s.copy_from_slice(&rows[i * n_regs..(i + 1) * n_regs]);
            super::numeric::transfer(op, &mut s);
            if let Some(dst) = written(op)
                && !is_nop(op)
                && num_out(pc)
                && let Some(x) = s.get_mut(dst as usize)
            {
                *x = T_NUM;
            }
            outs[i * n_regs..(i + 1) * n_regs].copy_from_slice(&s);
            if pc == end || exit_op(op) || !region_op(op) {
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
                        let mut grew = false;
                        for (x, &c) in row.iter_mut().zip(&s) {
                            grew |= *x | c != *x;
                            *x |= c;
                        }
                        again |= grew && t <= pc;
                    } else {
                        row.copy_from_slice(&s);
                        reached[j] = true;
                        again |= t <= pc;
                    }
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
fn fold(cx: &Cx, unfolded: &[Op], types: &[u8]) -> (Vec<Op>, Vec<usize>, Vec<usize>) {
    let (head, end, n_regs) = (cx.head, cx.end, cx.n_regs);
    let mut body: Vec<Op> = unfolded.to_vec();
    let mut after: Vec<usize> = (head..=end).map(|pc| pc + 1).collect();
    let mut leave_at: Vec<usize> = (head..=end).collect();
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
                // (An integer's step leaves when it leaves int32: for the
                // baseline's `ToNumeric`, which the copy skipped.)
                leave_at[i + 1] = pc;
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
        // (Not a read that checks its value after it: its leave stores
        // what it read to the register it names.)
        if is_nop(&body[i])
            || matches!(
                body[i],
                Op::LoadGlobal { .. } | Op::GetProp { .. } | Op::GetKey { .. }
            )
        {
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
    // A property read of what an earlier read of the same receiver and
    // key in the same straight stretch already holds (no branch lands in
    // between, neither register written, no property of that name
    // stored): a copy of it.
    for pc in head..end {
        let i = pc - head;
        let Op::GetProp { dst, obj, ref key } = body[i] else {
            continue;
        };
        let key = key.clone();
        let mut j = i + 1;
        while head + j < end && !lands(head + j) {
            let op = &body[j];
            match op {
                Op::GetProp {
                    dst: d2,
                    obj: o2,
                    key: k2,
                } if *o2 == obj && *k2 == key => {
                    let d2 = *d2;
                    body[j] = Op::Move { dst: d2, src: dst };
                    if d2 == dst || d2 == obj {
                        break;
                    }
                }
                Op::SetProp { key: k, .. } | Op::SetPropStrict { key: k, .. } if *k == key => break,
                _ if writes_reg(op, dst) || writes_reg(op, obj) => break,
                _ if exit_op(op) => break,
                _ => {}
            }
            j += 1;
        }
    }
    (body, after, leave_at)
}

/// The general registers a region keeps integer values in: `x4..=x7`
/// (caller-saved, free past the receivers' `x0..=x3`) and `x23..=x28`
/// (callee-saved: their values are kept in the region's frame words while
/// it runs and put back at every exit).
const INT_REGS: [Reg; 10] = [4, 5, 6, 7, 23, 24, 25, 26, 27, 28];

/// Whether regions keep integer values in general registers
/// (`KATAAN_JIT_A64INT=0` turns it off; read once per process).
fn int_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64INT").is_none_or(|v| v != "0"))
}

/// The exact integer `bits` is as a Number, if it is one (not `-0`) whose
/// magnitude is at most 2^53.
fn int_of(bits: u64) -> Option<i64> {
    let v = f64::from_bits(bits);
    let i = v as i64;
    (i as f64 == v && (i != 0 || bits == 0) && i.unsigned_abs() <= 1 << 53).then_some(i)
}

/// The registers of the region's `body` (typed `rows`) that hold an exact
/// integer, kept sign-extended in a general register: every write of one
/// in the body makes one — an int32 constant, a bitwise operator or shift
/// (`>>>`: a uint32), `~`, `Math.imul` / `Math.clz32`, a plain array's
/// `.length`, a copy of one, `++` / `--` of an int32 (a leave when it
/// leaves int32), and `+` / `-` / `*` of two whose result's magnitude is
/// at most 2^53 (exact as a double) — and a register live at the header
/// is an int32 there (checked on entry) whose writes keep it one. A
/// product is `-0` where the double one would be (`0 * -1`), so one
/// written by `*` is only read by the bitwise operators, which see no
/// difference. No integer is ever `-0`, NaN or an infinity.
fn int_regs(
    cx: &Cx,
    body: &[Op],
    rows: &[u8],
    konsts: &[(u16, u64)],
    excluded: &[u16],
) -> Vec<u16> {
    let (head, n_regs) = (cx.head, cx.n_regs);
    let is_live = cx.is_live;
    let ty = |pc: usize, r: u16| rows[(pc - head) * n_regs + r as usize];
    const I32: u64 = 1 << 31;
    let kint = |r: u16| {
        konsts
            .iter()
            .find(|&&(k, _)| k == r)
            .and_then(|&(_, b)| int_of(b))
    };
    // Candidates: registers some non-nop op writes, or carried Numbers.
    let mut cand: Vec<u16> = Vec::new();
    for op in body {
        if let Some(d) = written(op)
            && !is_nop(op)
            && !cand.contains(&d)
        {
            cand.push(d);
        }
    }
    // (A constant is an operand as it is: it needs no register.)
    cand.retain(|&r| {
        (!is_live(head, r) || ty(head, r) == T_NUM)
            && cx
                .loops
                .iter()
                .all(|&(h, _)| !is_live(h, r) || ty(h, r) == T_NUM)
            && !excluded.contains(&r)
            && !konsts.iter().any(|&(k, _)| k == r)
    });
    loop {
        // Each candidate's bound (the largest magnitude it holds), from its
        // writes in pc order (one carried around a loop, the region's or
        // an inner one's, an int32 there); `None`: no integer after all.
        let mut bound: Vec<(u16, u64)> = cand
            .iter()
            .map(|&r| (r, if cx.carried(r) { I32 } else { 0 }))
            .collect();
        let mut bad: Vec<u16> = Vec::new();
        let mut wide: Vec<u16> = Vec::new();
        for op in body {
            let Some(d) = written(op) else {
                continue;
            };
            if is_nop(op) || !cand.contains(&d) {
                continue;
            }
            let b = |r: u16, bound: &[(u16, u64)]| -> Option<u64> {
                if let Some(k) = kint(r) {
                    return Some(k.unsigned_abs());
                }
                bound
                    .iter()
                    .find(|&&(x, _)| x == r)
                    .filter(|_| cand.contains(&r))
                    .map(|&(_, v)| v)
            };
            let made: Option<u64> = match op {
                Op::LoadConst { value, .. } => int_of(value.to_bits()).map(i64::unsigned_abs),
                Op::ValueBin { op: VB_USHR, .. } => Some(1 << 32),
                Op::ValueBin { .. } | Op::BitNot { .. } => Some(I32),
                Op::Move { src, .. } | Op::ToNumeric { src, .. } => b(*src, &bound),
                // (Checked to stay an int32.)
                Op::Step { src, .. } => b(*src, &bound).filter(|&v| v <= I32).map(|_| I32),
                Op::ArrayLen { .. } => Some(1 << 32),
                Op::CallMethod { key, args, .. } | Op::CallWithMethod { key, args, .. } => {
                    match math_of(key, args.len()) {
                        Some((_, super::a64_math::MathF::Imul)) => Some(I32),
                        Some((_, super::a64_math::MathF::Clz32)) => Some(32),
                        _ => None,
                    }
                }
                Op::Add { a, b: y, .. }
                | Op::AddValue { a, b: y, .. }
                | Op::Sub { a, b: y, .. } => match (b(*a, &bound), b(*y, &bound)) {
                    (Some(x), Some(y)) => Some(x.saturating_add(y)),
                    _ => None,
                },
                Op::Mul { a, b: y, .. } => match (b(*a, &bound), b(*y, &bound)) {
                    (Some(x), Some(y)) => {
                        wide.push(d);
                        Some(x.saturating_mul(y))
                    }
                    _ => None,
                },
                _ => None,
            };
            match made {
                Some(v) if v <= 1 << 53 && (!cx.carried(d) || v <= I32) => {
                    if let Some(e) = bound.iter_mut().find(|e| e.0 == d) {
                        e.1 = e.1.max(v);
                    }
                }
                _ => bad.push(d),
            }
        }
        // A carried integer's writes keep it an int32; one written by `*`
        // is read only by the bitwise operators.
        for &(r, v) in &bound {
            if cx.carried(r) && v > I32 {
                bad.push(r);
            }
        }
        for &r in &wide {
            let only_bitwise = body.iter().all(|o| {
                let (rs, k) = reads(o);
                !rs[..k].contains(&r) || matches!(o, Op::ValueBin { .. } | Op::BitNot { .. })
            });
            if !only_bitwise || cx.carried(r) || is_live_out_of_body(cx, r) {
                bad.push(r);
            }
        }
        if bad.is_empty() {
            break;
        }
        cand.retain(|r| !bad.contains(r));
    }
    // Only the integers a bitwise operator (or `Math.imul` / `clz32`, or
    // an element read as its index) reads or writes, and those whose
    // value flows to or from one through integer arithmetic and copies,
    // are worth a general register: any other read as a double costs a
    // conversion.
    let bitwise_read = |o: &Op| -> Vec<u16> {
        match o {
            Op::ValueBin { a, b, .. } => alloc::vec![*a, *b],
            Op::BitNot { a, .. } => alloc::vec![*a],
            Op::GetKey { key, .. } => alloc::vec![*key],
            Op::CallMethod { key, args, .. } | Op::CallWithMethod { key, args, .. }
                if matches!(
                    math_of(key, args.len()),
                    Some((
                        _,
                        super::a64_math::MathF::Imul | super::a64_math::MathF::Clz32
                    ))
                ) =>
            {
                args.clone()
            }
            _ => Vec::new(),
        }
    };
    let mut useful: Vec<u16> = Vec::new();
    for o in body {
        for r in bitwise_read(o) {
            if cand.contains(&r) && !useful.contains(&r) {
                useful.push(r);
            }
        }
        if let Some(d) = written(o)
            && !is_nop(o)
            && cand.contains(&d)
            && !bitwise_read(o).is_empty()
            && !useful.contains(&d)
            && !matches!(o, Op::GetKey { .. })
        {
            useful.push(d);
        }
    }
    loop {
        let mut grew = false;
        for o in body {
            let (srcs, dst): (Vec<u16>, Option<u16>) = match o {
                Op::Add { dst, a, b }
                | Op::AddValue { dst, a, b }
                | Op::Sub { dst, a, b }
                | Op::Mul { dst, a, b } => (alloc::vec![*a, *b], Some(*dst)),
                Op::Move { dst, src } | Op::ToNumeric { dst, src } | Op::Step { dst, src, .. }
                    if dst != src =>
                {
                    (alloc::vec![*src], Some(*dst))
                }
                _ => (Vec::new(), None),
            };
            let Some(d) = dst else {
                continue;
            };
            if !cand.contains(&d) {
                continue;
            }
            // Forward (from a useful source) and backward (into a useful
            // destination).
            let any_src = srcs.iter().any(|r| useful.contains(r));
            if useful.contains(&d) {
                for r in srcs {
                    if cand.contains(&r) && !useful.contains(&r) {
                        useful.push(r);
                        grew = true;
                    }
                }
            } else if any_src {
                useful.push(d);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    cand.retain(|r| useful.contains(r));
    cand
}

/// Whether register `r` is live where the region's exits land (outside
/// the body), as far as the body's exits go.
fn is_live_out_of_body(cx: &Cx, r: u16) -> bool {
    (cx.head..=cx.end).any(|pc| match cx.ops[pc] {
        Op::Jump { target } | Op::JumpIfFalse { target, .. }
            if target < cx.head || target > cx.end =>
        {
            (cx.is_live)(target, r)
        }
        _ => false,
    })
}

/// Plans the region `head..=end`, or `None` when it would not run.
fn plan_region(cx: &Cx, ps: &PcSites) -> Option<Region> {
    let (head, end, n_regs) = (cx.head, cx.end, cx.n_regs);
    let (types, is_live) = (cx.types, cx.is_live);
    let len = end - head + 1;
    let body_pcs = head..=end;
    // The body as the region sees it: a leave point ([`run_ops`]), and
    // what only it leads to, a `PopHandler`, which names no register and
    // which the region does not run past (it leaves there).
    let (run, leave) = run_ops(cx.ops, head, end);
    let byp = bypassed(cx.ops, (head, end), cx.loops, (&run, &leave));
    let unfolded: Vec<Op> = body_pcs
        .clone()
        .map(|pc| {
            if run[pc - head] && !leave[pc - head] {
                cx.ops[pc].clone()
            } else {
                Op::PopHandler
            }
        })
        .collect();
    let ops = |pc: usize| &unfolded[pc - head];
    // Every global op's site is known.
    if body_pcs.clone().any(|pc| {
        (global_name(ops(pc)).is_some() && ps.globals[pc].is_none())
            || (super::a64_generic::cache_op(ops(pc)) && ps.caches[pc].is_none())
            || (matches!(ops(pc), Op::CallMethod { .. }) && ps.methods[pc].is_none())
            || (matches!(ops(pc), Op::CallWithMethod { .. }) && ps.calls[pc].is_none())
            || (matches!(ops(pc), Op::GetMethod { .. }) && ps.gmethods[pc].is_none())
    }) {
        return None;
    }
    // Nothing to gain: no arithmetic at all.
    if !body_pcs.clone().any(|pc| num_reads(ops(pc)).1 > 0) {
        return None;
    }
    // The registers an arithmetic op reads (as a Number on its fast path).
    let mut num_read = alloc::vec![false; n_regs];
    for pc in body_pcs.clone() {
        let (rs, k) = num_reads(ops(pc));
        for &r in &rs[..k] {
            if let Some(x) = num_read.get_mut(r as usize) {
                *x = true;
            }
        }
    }
    // (A copy of a register some arithmetic reads is read so too.)
    for pc in body_pcs.clone().rev() {
        if let Op::Move { dst, src } = *ops(pc)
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
        if let Some(name) = global_name(ops(pc))
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    let read_numerically = |name: &str| {
        body_pcs.clone().any(|pc| match ops(pc) {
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
    let mut body = unfolded.clone();
    let mut after: Vec<usize> = (head..=end).map(|pc| pc + 1).collect();
    let mut leave_at: Vec<usize> = (head..=end).collect();
    let mut folded = false;
    let (rows, outs) = loop {
        let mut seed: Vec<u8> = (0..n_regs as u16).map(|r| types.get(head, r)).collect();
        for &r in &checks {
            seed[r as usize] = T_NUM;
        }
        // (What an op's fast path writes: arithmetic only ever computes
        // over Numbers, every other operand a leave.)
        let num_out = |pc: usize| match ops(pc) {
            Op::LoadGlobal { name, .. } => num_names.contains(&name.as_str()),
            Op::GetProp { dst, .. } | Op::GetKey { dst, .. } => num_read[*dst as usize],
            Op::ArrayLen { .. }
            | Op::CallMethod { .. }
            | Op::CallWithMethod { .. }
            | Op::Add { .. }
            | Op::AddValue { .. }
            | Op::Sub { .. }
            | Op::Mul { .. }
            | Op::Div { .. }
            | Op::Mod { .. }
            | Op::ValueBin { .. }
            | Op::BitNot { .. }
            | Op::Neg { .. }
            | Op::Step { .. }
            | Op::ToNumeric { .. } => true,
            _ => false,
        };
        let (rows, outs) = region_types(cx, &body, &seed, &num_out);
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
            leave_at = (head..=end).collect();
            folded = false;
            continue;
        }
        if folded {
            break (rows, outs);
        }
        // The folds, by these types; then the types of the folded body.
        (body, after, leave_at) = fold(cx, &unfolded, &rows);
        folded = true;
    };
    let ty = |pc: usize, r: u16| rows[(pc - head) * n_regs + r as usize];
    let ty_out = |pc: usize, r: u16| outs[(pc - head) * n_regs + r as usize];
    // The registers of the array steps, kept in the register file; and
    // those some op of the body writes.
    let mut stepped: Vec<u16> = Vec::new();
    let mut wrote = alloc::vec![false; n_regs];
    for op in &body {
        let (rs, k) = step_regs(op);
        stepped.extend_from_slice(&rs[..k]);
        if !is_nop(op) {
            let (ws, k) = writes(op);
            for &w in &ws[..k] {
                if let Some(x) = wrote.get_mut(w as usize) {
                    *x = true;
                }
            }
        }
    }
    // The constant temporaries.
    let mut konsts: Vec<(u16, u64)> = Vec::new();
    let mut not_konst: Vec<u16> = stepped.clone();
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
    // The integer values ([`int_regs`]), kept in general registers.
    let mut excluded: Vec<u16> = stepped.clone();
    let interval = |r: u16, konst: bool| {
        if is_live(head, r) || konst {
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
        }
    };
    // The integers, each in the first general register free over its
    // interval; one left without (more than `INT_REGS` at once) is no
    // integer, and the classification is made again without it.
    let mut promos: Vec<Promo> = Vec::new();
    while cx.ints && int_enabled() {
        let ints = int_regs(cx, &body, &rows, &konsts, &excluded);
        let mut icands: Vec<(u16, u32, usize, usize)> = ints
            .iter()
            .map(|&r| {
                let (s, e) = interval(r, false);
                (r, mentions[r as usize], s, e)
            })
            .collect();
        icands.sort_by_key(|c| core::cmp::Reverse(c.1));
        let mut ibusy: Vec<Vec<(usize, usize)>> = alloc::vec![Vec::new(); INT_REGS.len()];
        let mut placed: Vec<(u16, usize, usize, usize)> = Vec::new();
        let mut left: Vec<u16> = Vec::new();
        for (r, _, s, e) in icands {
            match ibusy
                .iter()
                .position(|iv| iv.iter().all(|&(a, b)| e < a || b < s))
            {
                Some(k) => {
                    ibusy[k].push((s, e));
                    placed.push((r, k, s, e));
                }
                None => left.push(r),
            }
        }
        if !left.is_empty() {
            excluded.extend(left);
            continue;
        }
        for (r, k, s, e) in placed {
            promos.push(Promo {
                home: Home::Reg(r),
                d: INT_REGS[k],
                start: s,
                end: e,
                carried: is_live(head, r),
                dirty: wrote[r as usize],
                konst: None,
                int: true,
            });
        }
        break;
    }
    let mut cands: Vec<(Home, u32, usize, usize)> = Vec::new();
    for r in 0..n_regs as u16 {
        let m = mentions[r as usize];
        if m == 0
            || !writes_num[r as usize]
            || stepped.contains(&r)
            || promos.iter().any(|p| p.home == Home::Reg(r))
        {
            continue;
        }
        let carried = is_live(head, r);
        if carried && ty(head, r) != T_NUM
            || cx
                .loops
                .iter()
                .any(|&(h, _)| is_live(h, r) && ty(h, r) != T_NUM)
        {
            continue;
        }
        let written_here = wrote[r as usize];
        if !written_here && !carried {
            continue;
        }
        let konst = konsts.iter().any(|&(k, _)| k == r);
        let (s, e) = interval(r, konst);
        cands.push((Home::Reg(r), m, s, e));
    }
    for &name in &num_names {
        let m = body.iter().filter(|o| global_name(o) == Some(name)).count() as u32;
        cands.push((Home::Global(name.into()), m + 1, head, end));
    }
    cands.sort_by_key(|c| core::cmp::Reverse(c.1));
    // Each in the first FP register free over its interval.
    let mut busy: Vec<Vec<(usize, usize)>> = alloc::vec![Vec::new(); N_D];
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
                let dirty = wrote[r as usize];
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
            int: false,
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
            // A property or element read some arithmetic reads: taken as
            // a Number (a leave after the read when it is not one).
            Op::GetProp { dst, .. } | Op::GetKey { dst, .. } => num_read[*dst as usize],
            _ => false,
        })
        .collect();
    // Must-written promoted values per pc (forward, in pc order: the body
    // only branches forward).
    let index_of = |r: u16| promos.iter().position(|p| p.home == Home::Reg(r));
    let gindex_of = |name: &str| {
        promos
            .iter()
            .position(|p| matches!(&p.home, Home::Global(n) if n == name))
    };
    let mut defs = alloc::vec![Mask::empty(promos.len()); len];
    let mut seen = alloc::vec![false; len];
    seen[0] = true;
    for pc in head..end {
        let i = pc - head;
        if !seen[i] {
            continue;
        }
        let op = &body[i];
        let mut out = defs[i].clone();
        if let Some(k) = written(op).and_then(index_of) {
            out.set(k);
        }
        if let Op::StoreGlobal { name, .. } = op
            && let Some(k) = gindex_of(name)
        {
            out.set(k);
        }
        if exit_op(op) || !region_op(op) {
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
                    defs[j].and_with(&out);
                } else {
                    defs[j] = out.clone();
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
    // (Only the sites of the ops the region runs.)
    let runs = |pc: usize| !matches!(ops(pc), Op::PopHandler);
    let gsite: Vec<Option<u64>> = body_pcs
        .clone()
        .map(|pc| ps.globals[pc].filter(|_| runs(pc)))
        .collect();
    let csite: Vec<Option<u64>> = body_pcs
        .clone()
        .map(|pc| ps.caches[pc].filter(|_| runs(pc)))
        .collect();
    let wsite: Vec<Option<u64>> = body_pcs
        .clone()
        .map(|pc| ps.calls[pc].filter(|_| matches!(ops(pc), Op::CallWithMethod { .. })))
        .collect();
    let gmsite: Vec<Option<u64>> = body_pcs
        .clone()
        .map(|pc| ps.gmethods[pc].filter(|_| matches!(ops(pc), Op::GetMethod { .. })))
        .collect();
    // Each `Math.f(…)` call's method site, and the binding its receiver is
    // read from when the region proves the built-in once, on entry: the
    // receiver register written only by reads of that binding, not live at
    // the header (so read from it on every path to the call), the binding
    // not written and no property of the method's name stored in the
    // region (so nothing there changes the method).
    let msite: Vec<Option<(u64, Option<alloc::string::String>)>> = body_pcs
        .clone()
        .map(|pc| {
            let Op::CallMethod { recv, key, .. } = ops(pc) else {
                return None;
            };
            let ms = ps.methods[pc]?;
            let mut from: Option<&str> = None;
            let mut ok = !cx.carried(*recv);
            for op in &body {
                if writes_reg(op, *recv) {
                    match op {
                        Op::LoadGlobal { name, .. } if from.is_none_or(|f| f == name) => {
                            from = Some(name);
                        }
                        _ => ok = false,
                    }
                }
                match op {
                    Op::SetProp { key: k, .. } | Op::SetPropStrict { key: k, .. } if k == key => {
                        ok = false;
                    }
                    _ => {}
                }
            }
            let stored = |name: &str| {
                body.iter()
                    .any(|o| matches!(o, Op::StoreGlobal { name: m, .. } if m == name))
            };
            let proof = from
                .filter(|&f| ok && !stored(f) && !byp[pc - head])
                .map(Into::into);
            Some((ms, proof))
        })
        .collect();
    let lands: Vec<bool> = body_pcs.clone().map(lands).collect();
    // The invariant receivers and their sites' frame words: a register no
    // op of the region writes, live at its header (walked on every entry
    // into the region), else one no op of an inner loop writes, live at
    // that loop's header (walked on every entry into that loop: the
    // outermost such loop around the site).
    let mut inv: Vec<(Src, Vec<usize>)> = Vec::new();
    let mut inner_inv: Vec<Vec<(Src, Vec<usize>)>> = alloc::vec![Vec::new(); cx.loops.len()];
    let mut site_word: Vec<Option<i64>> = alloc::vec![None; len];
    let mut words = 0i64;
    let unwritten = |r: u16, from: usize, to: usize| {
        !body[from - head..=to - head]
            .iter()
            .any(|o| writes_reg(o, r))
    };
    // (A register whose every write in the region reads one global
    // binding the region does not write, not carried: read on every path
    // to an op that reads the register, it holds the binding's value.)
    let stored = |name: &str| {
        body.iter()
            .any(|o| matches!(o, Op::StoreGlobal { name: m, .. } if m == name))
    };
    let global_of = |r: u16| -> Option<&str> {
        if cx.carried(r) {
            return None;
        }
        let mut from: Option<&str> = None;
        for o in &body {
            if writes_reg(o, r) {
                match o {
                    Op::LoadGlobal { name, .. } if from.is_none_or(|f| f == name) => {
                        from = Some(name);
                    }
                    _ => return None,
                }
            }
        }
        from.filter(|&b| !stored(b) && !num_names.contains(&b))
    };
    // Where an invariant object or array register `r` read at `pc` is
    // found, and the inner loop it is walked on every entry into, if not
    // the region.
    let invariant = |r: u16, pc: usize| -> Option<(Src, Option<usize>)> {
        if unwritten(r, head, end) && is_live(head, r) {
            Some((Src::Reg(r), None))
        } else if let Some(b) = global_of(r) {
            Some((Src::Global(b.into()), None))
        } else {
            cx.loops
                .iter()
                .position(|&(h, e)| h <= pc && pc <= e && unwritten(r, h, e) && is_live(h, r))
                .map(|k| (Src::Reg(r), Some(k)))
        }
    };
    for (i, op) in body.iter().enumerate() {
        let obj = match op {
            Op::GetProp { obj, .. }
            | Op::GetMethod { obj, .. }
            | Op::SetProp { obj, .. }
            | Op::SetPropStrict { obj, .. } => *obj,
            _ => continue,
        };
        let pc = head + i;
        let promoted = promos.iter().any(|p| p.home == Home::Reg(obj));
        if promoted || stepped.contains(&obj) || byp[i] || words >= MAX_SITE_WORDS {
            continue;
        }
        let Some((src, lvl)) = invariant(obj, pc) else {
            continue;
        };
        let list = match lvl {
            None => &mut inv,
            Some(k) => &mut inner_inv[k],
        };
        match list.iter_mut().find(|(r, _)| *r == src) {
            Some((_, sites)) => sites.push(pc),
            None => list.push((src, alloc::vec![pc])),
        }
        site_word[i] = Some(8 * words);
        words += 1;
    }
    // A `RequireObjectCoercible` of an invariant receiver walked (an
    // object) on every entry into the region, or into an inner loop around
    // it: nothing to check.
    let roc_free: Vec<bool> = body_pcs
        .clone()
        .map(|pc| {
            let Op::RequireObjectCoercible { src, .. } = *ops(pc) else {
                return false;
            };
            let at = |list: &[(Src, Vec<usize>)], s: &Src| list.iter().any(|(x, _)| x == s);
            invariant(src, pc).is_some_and(|(s, lvl)| match lvl {
                None => at(&inv, &s),
                Some(k) => at(&inner_inv[k], &s),
            })
        })
        .collect();
    // The invariant arrays: what an element read, a `.length` or an array
    // step reads its array from is a register no op of the region writes,
    // live at its header, or one that only reads of a global binding the
    // region does not write fill (read on every path to the op: not
    // carried); else a register no op of an inner loop writes, live at its
    // header. Each is walked, checked to be a plain array and its length
    // and elements kept in two frame words on every entry into the region
    // (into that inner loop): no op of a region changes an array.
    let mut arrays: Vec<(Src, i64, Option<usize>)> = Vec::new();
    let mut arr_at: Vec<Option<usize>> = alloc::vec![None; len];
    for (i, op) in body.iter().enumerate() {
        let r = match *op {
            Op::GetKey { obj, key, .. } if obj != key => obj,
            Op::ArrayLen { arr, .. } => arr,
            Op::IterNext { next, .. } => next,
            _ => continue,
        };
        let pc = head + i;
        if promos.iter().any(|p| p.home == Home::Reg(r)) || byp[i] || words + 2 > MAX_SITE_WORDS {
            continue;
        }
        let Some(src) = invariant(r, pc) else {
            continue;
        };
        let x = match arrays
            .iter()
            .position(|(s, _, l)| (s, l) == (&src.0, &src.1))
        {
            Some(x) => x,
            None => {
                arrays.push((src.0, 8 * words, src.1));
                words += 2;
                arrays.len() - 1
            }
        };
        arr_at[i] = Some(x);
    }
    // A `LoadGlobal` whose register only the hoisted array op right after
    // it reads is left out (**sunk**): a leave of that op runs the load
    // first.
    let mut sunk = alloc::vec![false; len];
    for i in 0..len.saturating_sub(1) {
        let (pc, Op::LoadGlobal { dst, .. }) = (head + i, &body[i]) else {
            continue;
        };
        let reads_it = match body[i + 1] {
            Op::GetKey { obj, key, .. } => obj == *dst && key != *dst,
            Op::ArrayLen { arr, .. } => arr == *dst,
            _ => false,
        };
        if reads_it
            && arr_at[i + 1].is_some()
            && !lands[i + 1]
            && !is_live(pc + 2, *dst)
            && !promos.iter().any(|p| p.home == Home::Reg(*dst))
            && !spec[i]
        {
            sunk[i] = true;
            leave_at[i + 1] = leave_at[i];
        }
    }
    // The inner loops' entries from the baseline: the registers live at
    // the header whose type the region assumes there is not what the
    // function's analysis proves are checked to be Numbers (a type the
    // region assumes narrower, other than a Number, makes no entry).
    let loops: Vec<Inner> = cx
        .loops
        .iter()
        .zip(inner_inv)
        .map(|(&(h, e), inv)| {
            let live: Vec<u16> = (0..n_regs as u16).filter(|&r| is_live(h, r)).collect();
            let mut checks: Vec<u16> = Vec::new();
            let mut entry = true;
            for &r in &live {
                let (want, have) = (ty(h, r), types.get(h, r));
                if want & have == have {
                    continue;
                }
                if want == T_NUM {
                    checks.push(r);
                } else {
                    entry = false;
                }
            }
            Inner {
                head: h,
                end: e,
                checks,
                entry,
                live,
                inv,
            }
        })
        .collect();
    // The callee-saved registers integers take: their values in the frame
    // words after the sites'.
    let mut saves: Vec<(Reg, i64)> = Vec::new();
    for p in &promos {
        if p.int && p.d >= 19 && !saves.iter().any(|&(x, _)| x == p.d) {
            saves.push((p.d, 8 * (words + saves.len() as i64)));
        }
    }
    let frame = (8 * (words + saves.len() as i64) + 15) & !15;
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
        csite,
        msite,
        lands,
        inv,
        site_word,
        leave_at,
        saves,
        frame,
        spec,
        konsts,
        loops,
        arrays,
        arr_at,
        sunk,
        run,
        wsite,
        gmsite,
        roc_free,
        is_alt: false,
    })
}

/// `tbnz xt, #bit, label` for a label maybe beyond `tbnz`'s ±32 KiB (a
/// region's exits lie after its whole body): `tbz` over a `b`.
fn tbnz_far(a: &mut A64Assembler, t: Reg, bit: u8, label: Label) {
    let skip = a.new_label();
    a.tbz(t, bit, skip);
    a.b(label);
    a.bind(skip);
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
    /// The heap layout (the inline property and element paths').
    pub layout: &'a super::a64_generic::Layout,
}

/// An exit of a region: flush `flush` (a mask over the promoted values),
/// store `x9` to register `store` if any, count a leave when `leave`, and
/// go to the baseline's op `to` (the region's base label for its header).
struct Exit {
    label: Label,
    flush: Mask,
    store: Option<u16>,
    leave: bool,
    to: usize,
}

/// What an [`Exit`] does before its branch: `(flush, store, leave)`.
type ExitKind = (Mask, Option<u16>, bool);

/// Emits the region of `plan` whose header is `pc`, if any (at the
/// baseline's label for `pc`, before its own code for that op), or the
/// entry at `pc` of a region whose inner loop's header it is.
pub(crate) fn emit(a: &mut A64Assembler, plan: &Plan, pc: usize, env: &Env) {
    let at = |alt: bool| {
        plan.regions
            .iter()
            .position(|r| r.head == pc && r.is_alt == alt)
    };
    if let Some(k) = at(false) {
        let r = &plan.regions[k];
        let ka = at(true);
        let labels = |a: &mut A64Assembler| -> Vec<Label> {
            (r.head..=r.end).map(|_| a.new_label()).collect()
        };
        let rl = labels(a);
        let rla = ka.map(|_| labels(a));
        // Its inner loops' entries, emitted at their headers later on.
        let mut inner = plan.inner.borrow_mut();
        inner.retain(|x| x.0 < r.head || x.0 > r.end);
        for l in &r.loops {
            let i = l.head - r.head;
            let alt = rla.as_ref().map(|v| (v[i], a.new_label()));
            inner.push((l.head, rl[i], a.new_label(), alt));
        }
        let ibase: Vec<(usize, Label)> = inner
            .iter()
            .filter(|x| x.0 > r.head && x.0 <= r.end)
            .map(|x| (x.0, x.2))
            .collect();
        drop(inner);
        let base = a.new_label();
        let mut e = Emitter::new(a, plan, k, env, rl, ibase.clone());
        e.base = base;
        e.int_fail = ka.map(|_| a.new_label());
        e.run(a);
        if let (Some(ka), Some(rla), Some(entry)) = (ka, rla, e.int_fail) {
            let mut e = Emitter::new(a, plan, ka, env, rla, ibase);
            e.base = base;
            e.entry = entry;
            e.run(a);
        }
        a.bind(base);
        return;
    }
    let found = plan.inner.borrow().iter().find(|x| x.0 == pc).copied();
    let Some((_, into, base, alt)) = found else {
        return;
    };
    let inner_of = |is_alt: bool| {
        plan.regions.iter().position(|r| {
            r.head < pc && pc <= r.end && r.is_alt == is_alt && r.loops.iter().any(|l| l.head == pc)
        })
    };
    let Some(k) = inner_of(false) else {
        return;
    };
    let mut e = Emitter::new(a, plan, k, env, Vec::new(), alloc::vec![(pc, base)]);
    e.base = base;
    e.int_fail = alt.map(|(_, entry)| entry);
    e.run_inner(a, pc, into);
    if let (Some((into, entry)), Some(ka)) = (alt, inner_of(true)) {
        let mut e = Emitter::new(a, plan, ka, env, Vec::new(), alloc::vec![(pc, base)]);
        e.base = base;
        e.entry = entry;
        e.run_inner(a, pc, into);
    }
    a.bind(base);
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
    /// Where an entry whose check fails goes (counted as a leave).
    fail_entry: Label,
    /// The same once the entry has reserved the region's frame words.
    fail_frame: Label,
    /// The double version's entry ([`Region::is_alt`]), where an entry
    /// whose integer is no int32 goes, if there is one.
    int_fail: Option<Label>,
    /// Where such an entry goes once it has reserved the frame words.
    int_frame: Label,
    /// The region's label of each of its ops.
    rl: Vec<Label>,
    /// Per inner loop header: the baseline's own code for it, past the
    /// region's entry there (where an exit to that op goes).
    ibase: Vec<(usize, Label)>,
    /// Per region pc of an inner loop's header with receivers of its own
    /// ([`Inner::inv`]): where falling into it walks them, before its
    /// label in [`Emitter::rl`] (which its back-edge takes).
    fill: Vec<Option<Label>>,
    exits: Vec<Exit>,
    /// The receivers walked since the last place a branch lands, as
    /// `(register, k)`: its arena slot in `x{2k}`, its shape in `x{2k+1}`
    /// (`k < RECV_PAIRS`; valid while the register is not written: no op
    /// of a region changes an object's layout).
    recv: Vec<(u16, u8)>,
    /// The next pair to reuse once all four are taken.
    recv_next: u8,
}

impl<'a> Emitter<'a> {
    /// The emitter of region `k` of `plan`, with its ops' labels `rl` and
    /// its inner headers' baseline labels `ibase`.
    fn new(
        a: &mut A64Assembler,
        plan: &'a Plan,
        k: usize,
        env: &'a Env<'a>,
        rl: Vec<Label>,
        ibase: Vec<(usize, Label)>,
    ) -> Self {
        let r = &plan.regions[k];
        let fill = if rl.is_empty() {
            Vec::new()
        } else {
            (r.head..=r.end)
                .map(|pc| {
                    let k = r.loops.iter().position(|l| l.head == pc)?;
                    let walks =
                        !r.loops[k].inv.is_empty() || r.arrays.iter().any(|x| x.2 == Some(k));
                    walks.then(|| a.new_label())
                })
                .collect()
        };
        Emitter {
            r,
            env,
            leaves: plan.leaves[k].get() as u64,
            entry: a.new_label(),
            top: a.new_label(),
            base: a.new_label(),
            fail_entry: a.new_label(),
            fail_frame: a.new_label(),
            int_fail: None,
            int_frame: a.new_label(),
            rl,
            ibase,
            fill,
            exits: Vec::new(),
            recv: Vec::new(),
            recv_next: 0,
        }
    }
}

/// Scratch FP registers.
const F0: FReg = 0;
const F1: FReg = 1;
const F2: FReg = 2;

impl Emitter<'_> {
    fn run(&mut self, a: &mut A64Assembler) {
        let r = self.r;
        a.bind(self.entry);
        self.entry_code(a, r.head);
        a.bind(self.top);
        for pc in r.head..=r.end {
            let i = pc - r.head;
            if let Some(l) = self.fill.get(i).copied().flatten() {
                // Falling into an inner loop: its own receivers walked.
                a.bind(l);
                self.recv.clear();
                let leave = self.leave(a, pc);
                if let Some(k) = r.loops.iter().position(|l| l.head == pc) {
                    self.hoist(a, &r.loops[k].inv, leave);
                    self.hoist_arrays(a, Some(k), leave);
                }
            }
            a.bind(self.rl[i]);
            if !r.run[i] {
                // (Past a leave point: the baseline's.)
                continue;
            }
            if r.lands[i] {
                self.recv.clear();
            }
            self.op(a, pc);
            let (ws, k) = writes(&r.body[i]);
            self.recv.retain(|&(o, _)| !ws[..k].contains(&o));
        }
        // The exits, out of line: those that flush alike share one flush,
        // each going there with its target in `x17` (no code here
        // touches it; a large displacement's address is made in `x16`).
        let exits = core::mem::take(&mut self.exits);
        let kind = |x: &Exit| -> ExitKind { (x.flush.clone(), x.store, x.leave) };
        let mut shared: Vec<(ExitKind, Label)> = Vec::new();
        for x in &exits {
            let key = kind(x);
            let n = exits.iter().filter(|y| kind(y) == key).count();
            if n > 1 && !shared.iter().any(|(k, _)| *k == key) {
                shared.push((key, a.new_label()));
            }
        }
        for x in &exits {
            let Some(&(_, s)) = shared.iter().find(|(k, _)| *k == kind(x)) else {
                continue;
            };
            a.bind(x.label);
            a.adr(17, self.to_label(x.to));
            a.b(s);
        }
        for ((flush, store, leave), s) in &shared {
            a.bind(*s);
            if let Some(dst) = *store {
                a.str(9, REGS, slot(dst));
            }
            self.flush(a, flush);
            if *leave {
                self.count_leave(a);
            }
            self.release(a);
            a.br(17);
        }
        for x in &exits {
            if shared.iter().any(|(k, _)| *k == kind(x)) {
                continue;
            }
            a.bind(x.label);
            if let Some(dst) = x.store {
                a.str(9, REGS, slot(dst));
            }
            self.flush(a, &x.flush);
            if x.leave {
                self.count_leave(a);
            }
            self.release(a);
            a.b(self.to_label(x.to));
        }
        self.failures(a);
    }

    /// The entry of an inner loop at its header `at` from the baseline
    /// (see [`Inner`]): the region's entry checks and loads as there, then
    /// into the region's code for that op (`into`, past the loop's own
    /// walks, which the entry makes); its failure counted as a leave.
    fn run_inner(&mut self, a: &mut A64Assembler, at: usize, into: Label) {
        let r = self.r;
        a.bind(self.entry);
        if r.loops.iter().any(|l| l.head == at && l.entry) {
            self.entry_code(a, at);
            a.b(into);
        } else {
            a.b(self.base);
        }
        self.failures(a);
    }

    /// An entry whose check failed, counted as a leave; then the
    /// baseline's own code for the op.
    fn failures(&self, a: &mut A64Assembler) {
        if let Some(alt) = self.int_fail {
            a.bind(self.int_frame);
            self.release(a);
            a.b(alt);
        }
        a.bind(self.fail_frame);
        self.release(a);
        a.bind(self.fail_entry);
        self.count_leave(a);
        a.b(self.base);
    }

    /// Counts a leave (or a failed entry).
    fn count_leave(&self, a: &mut A64Assembler) {
        a.mov_wide(10, self.leaves);
        a.ldr(11, 10, 0);
        a.add_imm(11, 11, 1);
        a.str(11, 10, 0);
    }

    /// Where an exit to op `to` goes: the baseline's code for it, past the
    /// region's entry there when it has one.
    fn to_label(&self, to: usize) -> Label {
        if to == self.r.head {
            return self.base;
        }
        match self.ibase.iter().find(|x| x.0 == to) {
            Some(&(_, l)) => l,
            None => self.env.labels[to],
        }
    }

    /// The region's entry at op `at` (its header, or an inner loop's
    /// [`Inner`]): what the region assumes checked and its values loaded,
    /// else to the entry's failure.
    fn entry_code(&mut self, a: &mut A64Assembler, at: usize) {
        let r = self.r;
        let inner = r.loops.iter().find(|l| l.head == at && at != r.head);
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
            a.b_cond(Cond::Ne, self.fail_entry);
            a.ldr(13, 11, 8);
            a.cbz(13, self.fail_entry);
            match first_of.iter().find(|(n, _)| *n == name) {
                Some(&(_, s)) => {
                    a.mov_wide(11, s);
                    a.ldr(12, 11, 8);
                    a.cmp(12, 13);
                    a.b_cond(Cond::Ne, self.fail_entry);
                }
                None => first_of.push((name, site)),
            }
        }
        // The entry checks.
        for &c in inner.map_or(&r.checks, |l| &l.checks) {
            a.ldr(9, REGS, slot(c));
            a.and(11, 9, QNAN_R);
            a.cmp(11, QNAN_R);
            a.b_cond(Cond::Eq, self.fail_entry);
        }
        // The `Math.f(…)` calls proved once: the receiver's binding holds
        // the receiver its site's memo proved the built-in for.
        for pc in r.head..=r.end {
            let Some((ms, Some(name))) = &r.msite[pc - r.head] else {
                continue;
            };
            let Some(&(_, site)) = first_of.iter().find(|(n, _)| *n == name.as_str()) else {
                a.fail();
                continue;
            };
            a.ldrb(10, CTX, i64::from(self.env.layout.hosted));
            a.cbz(10, self.fail_entry);
            a.mov_wide(11, site);
            a.ldr(13, 11, 8);
            a.ldr(9, 13, 0);
            self.math_hit(a, *ms, self.fail_entry);
        }
        // The invariant receivers' sites: the region's, and those of the
        // inner loops entered here (from the outermost).
        if r.frame != 0 {
            a.sub_imm(SP, SP, r.frame);
            for &(x, off) in &r.saves {
                a.str(x, SP, off);
            }
            let fail = self.fail_frame;
            self.hoist(a, &r.inv, fail);
            self.hoist_arrays(a, None, fail);
            if let Some(l) = inner {
                for (k, o) in r.loops.iter().enumerate() {
                    if o.head <= l.head && l.head <= o.end {
                        self.hoist(a, &o.inv, fail);
                        self.hoist_arrays(a, Some(k), fail);
                    }
                }
            }
        }
        // The promoted values (live at `at`).
        let live = |reg: u16| match inner {
            Some(l) => l.live.contains(&reg),
            None => r
                .promos
                .iter()
                .any(|p| p.home == Home::Reg(reg) && p.carried),
        };
        for p in &r.promos {
            if p.int {
                let Home::Reg(reg) = p.home else {
                    a.fail();
                    continue;
                };
                if let Some(v) = p.konst.and_then(int_of) {
                    a.mov_imm(p.d, v as u64);
                } else if live(reg) {
                    // An int32 (not `-0`), else the double version's entry
                    // (or the entry fails).
                    let fail = if self.int_fail.is_some() {
                        self.int_frame
                    } else {
                        self.fail_frame
                    };
                    let ok = a.new_label();
                    a.ldr_d(F0, REGS, slot(reg));
                    a.fcvtzs_w(15, F0);
                    a.scvtf_w(F1, 15);
                    a.fcmp(F0, F1);
                    a.b_cond(Cond::Ne, fail);
                    a.cbnz(15, ok);
                    a.fmov_to_x(9, F0);
                    tbnz_far(a, 9, 63, fail);
                    a.bind(ok);
                    a.sxtw(p.d, 15);
                }
                continue;
            }
            match (&p.home, p.konst) {
                (_, Some(bits)) => self.konst(a, p.d, bits),
                (Home::Reg(reg), None) => {
                    if live(*reg) {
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
                    a.b_cond(Cond::Eq, self.fail_frame);
                    a.fmov_from_x(p.d, 9);
                }
            }
        }
    }

    /// Puts back the callee-saved registers the region took and releases
    /// its frame words (at every way out once the entry reserved them).
    fn release(&self, a: &mut A64Assembler) {
        let r = self.r;
        if r.frame != 0 {
            for &(x, off) in &r.saves {
                a.ldr(x, SP, off);
            }
            a.add_imm(SP, SP, r.frame);
        }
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
            .find(|(_, p)| !p.int && p.home == Home::Reg(reg))
    }

    /// Whether register `reg` is kept in a register (so holds a Number).
    fn held(&self, reg: u16) -> bool {
        self.d_of(reg).is_some() || self.x_of(reg).is_some()
    }

    /// The general register keeping register `reg`'s integer, if any.
    fn x_of(&self, reg: u16) -> Option<Reg> {
        self.r
            .promos
            .iter()
            .find(|p| p.int && p.home == Home::Reg(reg))
            .map(|p| p.d)
    }

    /// The general register holding register `reg`'s integer on entry to
    /// op `pc`: its own, or `scratch` made from its int32 constant.
    fn int_in(&self, a: &mut A64Assembler, reg: u16, scratch: Reg) -> Option<Reg> {
        if let Some(x) = self.x_of(reg) {
            return Some(x);
        }
        let &(_, bits) = self.r.konsts.iter().find(|&&(k, _)| k == reg)?;
        let v = int_of(bits)?;
        a.mov_imm(scratch, v as u64);
        Some(scratch)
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
    fn flush_at(&self, pc: usize) -> Mask {
        let defs = &self.r.defs[pc - self.r.head];
        let mut m = Mask::empty(self.r.promos.len());
        for (i, p) in self.r.promos.iter().enumerate() {
            // (Only those written in the region: the others' homes are up
            // to date. A temporary's register is its own only over its
            // interval.)
            let flush = p.dirty && (p.carried || (defs.has(i) && p.start <= pc && pc <= p.end));
            if flush {
                m.set(i);
            }
        }
        m
    }

    /// A new exit (see [`Exit`]).
    fn exit(
        &mut self,
        a: &mut A64Assembler,
        flush: Mask,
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

    /// The leave from op `pc` (before it runs: the baseline runs it, from
    /// the first of the ops folded with it).
    fn leave(&mut self, a: &mut A64Assembler, pc: usize) -> Label {
        let to = self.r.leave_at[pc - self.r.head];
        // Every promoted value: the ones live there hold their values, a
        // temporary not live there is stored a Number no op reads (a
        // register keeps only Numbers), and every leave then shares one
        // flush ([`Emitter::run`]).
        let f = self.all_promos();
        self.exit(a, f, None, true, to)
    }

    /// The mask of every promoted value.
    fn all_promos(&self) -> Mask {
        Mask::all(self.r.promos.len())
    }

    /// Stores the promoted values `mask` to their homes, as `NanBox`es.
    /// Clobbers `x9..x13`.
    fn flush(&self, a: &mut A64Assembler, mask: &Mask) {
        if mask.is_empty() {
            return;
        }
        a.mov_imm(10, CANONICAL_NAN);
        for (i, p) in self.r.promos.iter().enumerate() {
            if !mask.has(i) {
                continue;
            }
            if p.int {
                // (Exact: at most 2^53.)
                a.scvtf(F0, p.d);
                a.fmov_to_x(9, F0);
            } else {
                a.fmov_to_x(9, p.d);
                a.fcmp(p.d, p.d);
                a.csel(9, 9, 10, Cond::Vc);
            }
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
        if let Some(x) = self.x_of(reg) {
            a.scvtf(tmp, x);
            return tmp;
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
        if self.x_of(dst).is_some() {
            // (The planner makes integers only of what the integer paths
            // write.)
            a.fail();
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
            // (Into an inner loop from before it: through its walks.)
            match self.fill.get(t - r.head).copied().flatten() {
                Some(l) if pc < t => l,
                _ => self.rl[t - r.head],
            }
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

    /// The walk of each invariant receiver of `inv` ([`Region::inv`],
    /// [`Inner::inv`]) and the check of each of its sites, each site's slot
    /// address stored to its frame word; to `fail` otherwise. Clobbers
    /// `x0`, `x1`, `x9..x15`.
    fn hoist(&mut self, a: &mut A64Assembler, inv: &[(Src, Vec<usize>)], fail: Label) {
        let r = self.r;
        let l = self.env.layout;
        for (src, sites) in inv {
            self.load_src(a, src);
            self.walk(a, fail);
            a.ldrb(10, 14, i64::from(l.off_cell_tag));
            a.cmp_imm(10, i64::from(l.cell_object_disc));
            a.b_cond(Cond::Ne, fail);
            if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
                a.ldrb(10, 14, i64::from(l.off_od_tag));
                a.cmp_imm(10, i64::from(l.obj_shaped_disc));
                a.b_cond(Cond::Ne, fail);
            }
            a.ldrb(10, 14, i64::from(l.off_jit_flags));
            tbnz_far(
                a,
                10,
                crate::object::JIT_FLAG_EXOTIC.trailing_zeros() as u8,
                fail,
            );
            a.mov(0, 14);
            a.ldr(1, 14, i64::from(l.off_shape));
            for &pc in sites {
                let i = pc - r.head;
                let (Some(cache), Some(word)) = (r.csite[i], r.site_word[i]) else {
                    a.fail();
                    continue;
                };
                if matches!(r.body[i], Op::SetProp { .. } | Op::SetPropStrict { .. }) {
                    a.ldrb(10, 0, i64::from(l.off_jit_flags));
                    a.mov_imm(11, u64::from(l.no_inline_store));
                    a.tst(10, 11);
                    a.b_cond(Cond::Ne, fail);
                    a.ldrb(13, 1, i64::from(l.shape_brands));
                    tbnz_far(a, 13, 0, fail);
                }
                match r.gmsite[i] {
                    Some(ms) => {
                        let (ways, have) = (a.new_label(), a.new_label());
                        self.cached_slot(a, cache, (0, 1), ways);
                        a.b(have);
                        a.bind(ways);
                        self.method_slot(a, ms, (0, 1), fail);
                        a.bind(have);
                    }
                    None => self.cached_slot(a, cache, (0, 1), fail),
                }
                a.str(15, SP, word);
            }
        }
    }

    /// The walk of each invariant array of the region (`lvl` `None`) or
    /// of its inner loop `lvl` ([`Region::arrays`]): a plain array, else to
    /// `fail`; its length and the address of its elements into its frame
    /// words. Clobbers `x9..x15`.
    fn hoist_arrays(&mut self, a: &mut A64Assembler, lvl: Option<usize>, fail: Label) {
        for (src, word, l) in &self.r.arrays {
            if *l != lvl {
                continue;
            }
            self.load_src(a, src);
            self.walk(a, fail);
            self.array(a, fail);
            a.str(12, SP, *word);
            a.str(13, SP, *word + 8);
        }
    }

    /// `x9` = the value an invariant receiver or array is found in
    /// (`src`). Clobbers `x11`, `x13`.
    fn load_src(&self, a: &mut A64Assembler, src: &Src) {
        match src {
            Src::Reg(r) => a.ldr(9, REGS, slot(*r)),
            Src::Global(name) => {
                a.mov_wide(11, self.site_of(name));
                a.ldr(13, 11, 8);
                a.ldr(9, 13, 0);
            }
        }
    }

    /// `x12` = the length of the array op `pc` reads and `x13` = the
    /// address of its elements: from its frame words when it is an
    /// invariant array, else the array register `arr` holds walked (to
    /// `miss` when it is no plain array). Clobbers `x9..x15`.
    fn array_of(&mut self, a: &mut A64Assembler, pc: usize, arr: u16, miss: Label) {
        if let Some(&(_, word, _)) =
            self.r.arr_at[pc - self.r.head].and_then(|x| self.r.arrays.get(x))
        {
            a.ldr(12, SP, word);
            a.ldr(13, SP, word + 8);
            return;
        }
        a.ldr(9, REGS, slot(arr));
        self.walk(a, miss);
        self.array(a, miss);
    }

    /// `x14` = the arena slot of the heap handle in `x9`, else to `miss`.
    /// Clobbers `x10..x13`, `x15`.
    fn walk(&self, a: &mut A64Assembler, miss: Label) {
        let l = self.env.layout;
        a.mov_imm(10, NanBox::handle(0).to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Lo, miss);
        a.ldr(11, CTX, i64::from(l.realm));
        a.ldr(12, 11, i64::from(l.heap_ptr));
        a.ldr(13, 11, i64::from(l.heap_len));
        a.mov_w(14, 9);
        a.cmp(14, 13);
        a.b_cond(Cond::Hs, miss);
        a.mov_imm(15, l.stride as u64);
        a.mul(14, 14, 15);
        a.add(14, 14, 12);
    }

    /// With `x14` the arena slot of a plain array (no side-table state),
    /// `x12` = its length and `x13` = the address of its first element;
    /// else to `miss`. Clobbers `x10`.
    fn array(&self, a: &mut A64Assembler, miss: Label) {
        let l = self.env.layout;
        let on_heap = a.new_label();
        let have = a.new_label();
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.cell_array_disc));
        a.b_cond(Cond::Ne, miss);
        a.ldrb(10, 14, i64::from(l.off_arr_side));
        a.cbnz(10, miss);
        a.ldrb(12, 14, i64::from(l.off_arr_inline_len));
        a.cmp_imm(12, i64::from(crate::cell::ARRAY_ON_HEAP));
        a.b_cond(Cond::Eq, on_heap);
        a.add_imm(13, 14, i64::from(l.off_arr_inline));
        a.b(have);
        a.bind(on_heap);
        a.ldr(12, 14, i64::from(l.off_arr_len));
        a.ldr(13, 14, i64::from(l.off_arr_ptr));
        a.bind(have);
    }

    /// The registers holding the arena slot and the shape of the object
    /// register `obj` holds on entry to op `pc`, walked here unless the
    /// emitter holds them already ([`Emitter::recv`]): an ordinary shaped
    /// object, not host-exotic, else a leave from `pc`. `None` for a
    /// promoted register (a Number). Clobbers `x9..x15`.
    fn receiver(&mut self, a: &mut A64Assembler, pc: usize, obj: u16) -> Option<(Reg, Reg)> {
        if self.held(obj) {
            return None;
        }
        if let Some(&(_, k)) = self.recv.iter().find(|&&(o, _)| o == obj) {
            return Some((2 * k, 2 * k + 1));
        }
        let k = match (0..RECV_PAIRS).find(|k| !self.recv.iter().any(|&(_, j)| j == *k)) {
            Some(k) => k,
            None => {
                let k = self.recv_next;
                self.recv_next = (k + 1) % RECV_PAIRS;
                self.recv.retain(|&(_, j)| j != k);
                k
            }
        };
        let leave = self.leave(a, pc);
        let l = self.env.layout;
        a.ldr(9, REGS, slot(obj));
        self.walk(a, leave);
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.cell_object_disc));
        a.b_cond(Cond::Ne, leave);
        if (l.off_od_tag, l.obj_shaped_disc) != (l.off_cell_tag, l.cell_object_disc) {
            a.ldrb(10, 14, i64::from(l.off_od_tag));
            a.cmp_imm(10, i64::from(l.obj_shaped_disc));
            a.b_cond(Cond::Ne, leave);
        }
        a.ldrb(10, 14, i64::from(l.off_jit_flags));
        tbnz_far(
            a,
            10,
            crate::object::JIT_FLAG_EXOTIC.trailing_zeros() as u8,
            leave,
        );
        a.mov(2 * k, 14);
        a.ldr(2 * k + 1, 14, i64::from(l.off_shape));
        self.recv.push((obj, k));
        Some((2 * k, 2 * k + 1))
    }

    /// `x15` = the address of the value slot the property cache at
    /// `cache` names on the object whose arena slot is in `ra` and shape
    /// in `rs`: of that shape, the slot within the object's; else to
    /// `miss`. Clobbers `x11..x13`.
    fn cached_slot(&self, a: &mut A64Assembler, cache: u64, (ra, rs): (Reg, Reg), miss: Label) {
        let l = self.env.layout;
        a.mov_wide(11, cache);
        a.ldr(12, 11, i64::from(l.cache_shape_off));
        a.cmp(rs, 12);
        a.b_cond(Cond::Ne, miss);
        a.ldr_w(12, 11, i64::from(l.cache_slot_off));
        a.ldrh(13, ra, i64::from(l.off_slots_len));
        a.cmp(12, 13);
        a.b_cond(Cond::Hs, miss);
        self.slot_addr(a, ra);
    }

    /// `x15` = the address of the value slot of the own data property the
    /// method site at `ms` records for the layout of the object whose arena
    /// slot is in `ra` and shape in `rs` (a way of its chain cache with that
    /// shape, no accessor, depth `0`: as the baseline's method read finds
    /// it), else to `miss` (an object with accessors of its own too, as
    /// there). Clobbers `x9..x13`.
    fn method_slot(&self, a: &mut A64Assembler, ms: u64, (ra, rs): (Reg, Reg), miss: Label) {
        use super::props::entry_off as E;
        let l = self.env.layout;
        let (no_acc, way, next, have) =
            (a.new_label(), a.new_label(), a.new_label(), a.new_label());
        a.ldr(10, ra, i64::from(l.off_extra));
        a.cbz(10, no_acc);
        a.ldr(10, 10, i64::from(l.extra_rare));
        a.cbz(10, no_acc);
        a.ldr(10, 10, i64::from(l.rare_acc_len));
        a.cbnz(10, miss);
        a.bind(no_acc);
        a.mov_wide(11, ms + E::ENTRIES as u64);
        a.mov_imm(9, super::props::METHOD_WAYS as u64);
        a.bind(way);
        a.ldr(10, 11, i64::from(E::SHAPE));
        a.cmp(10, rs);
        a.b_cond(Cond::Ne, next);
        a.ldr_w(10, 11, i64::from(E::ACC));
        a.cbnz(10, next);
        a.ldr_w(10, 11, i64::from(E::DEPTH));
        a.cbnz(10, next);
        a.ldr_w(12, 11, i64::from(E::SLOT));
        a.ldrh(13, ra, i64::from(l.off_slots_len));
        a.cmp(12, 13);
        a.b_cond(Cond::Hs, next);
        self.slot_addr(a, ra);
        a.b(have);
        a.bind(next);
        a.add_imm(11, 11, i64::from(E::SIZE));
        a.sub_imm(9, 9, 1);
        a.cbnz(9, way);
        a.b(miss);
        a.bind(have);
    }

    /// `x15` = the address of slot `x12` (below the object's slot count)
    /// of the object whose arena slot is in `ra`: inline, near or far.
    fn slot_addr(&self, a: &mut A64Assembler, ra: Reg) {
        let l = self.env.layout;
        let (spill, far, have) = (a.new_label(), a.new_label(), a.new_label());
        a.cmp_imm(12, INLINE);
        a.b_cond(Cond::Hs, spill);
        a.add_shifted(15, ra, 12, Shift::Lsl, 3);
        a.add_imm(15, 15, i64::from(l.off_inline));
        a.b(have);
        a.bind(spill);
        a.ldr(15, ra, i64::from(l.off_extra));
        a.cmp_imm(12, FAR_FROM);
        a.b_cond(Cond::Hs, far);
        a.add_shifted(15, 15, 12, Shift::Lsl, 3);
        a.add_imm(15, 15, i64::from(l.extra_near) - 8 * INLINE);
        a.b(have);
        a.bind(far);
        a.ldr(15, 15, i64::from(l.extra_rare));
        a.ldr(15, 15, i64::from(l.rare_far_ptr));
        a.add_shifted(15, 15, 12, Shift::Lsl, 3);
        a.sub_imm(15, 15, 8 * FAR_FROM);
        a.bind(have);
    }

    /// Completes a read of op `pc` that left its value in `x9` for
    /// register `dst`: into its promoted register, or the register file
    /// (unless no later op reads it); a value taken as a Number checked
    /// first (a leave after the read when it is not one, the value stored
    /// to `dst`). Clobbers `x11`.
    fn loaded(&mut self, a: &mut A64Assembler, pc: usize, dst: u16) {
        let i = pc - self.r.head;
        let promoted = self.d_of(dst).map(|(k, p)| (k, p.d));
        if self.r.spec[i] || promoted.is_some() {
            let mut f = self.flush_at(pc);
            if let Some((k, _)) = promoted {
                f.clear(k);
            }
            let not_num = self.exit(a, f, Some(dst), true, pc + 1);
            a.and(11, 9, QNAN_R);
            a.cmp(11, QNAN_R);
            a.b_cond(Cond::Eq, not_num);
        }
        match promoted {
            Some((_, d)) => a.fmov_from_x(d, 9),
            None if !self.r.dead[i] => a.str(9, REGS, slot(dst)),
            None => {}
        }
    }

    /// To `miss` unless the `MathMemo` of the method site at `ms` proves
    /// the method of the receiver in `x9` the built-in it names: that
    /// receiver, at the current prototype epoch, the slot still holding
    /// the proved function (`a64_math`'s proof). Clobbers `x10..x12`.
    fn math_hit(&self, a: &mut A64Assembler, ms: u64, miss: Label) {
        let [m_recv, m_stamp, m_ptr, m_method] = super::MethodSite::math_offsets();
        a.mov_wide(12, ms);
        a.ldr(10, 12, i64::from(m_recv));
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, miss);
        a.mov_imm(10, crate::object::proto_epoch_addr() as u64);
        a.ldr(10, 10, 0);
        a.ldr(11, 12, i64::from(m_stamp));
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, miss);
        a.ldr(10, 12, i64::from(m_ptr));
        a.ldr(10, 10, 0);
        a.ldr(11, 12, i64::from(m_method));
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, miss);
    }

    /// `Math.f` of the Numbers in `ds` (op `pc`'s arguments), into `F4`
    /// (a leave from `pc` when `imul` / `clz32` truncates beyond `i64`).
    /// Clobbers `x9..x12`, `x15`, `d5..d7`.
    fn math(
        &mut self,
        a: &mut A64Assembler,
        pc: usize,
        f: super::a64_math::MathF,
        ds: &[FReg],
    ) -> FReg {
        use super::a64_math::MathF;
        const R: FReg = 4;
        let Some(&x) = ds.first() else {
            a.fail();
            return R;
        };
        match f {
            MathF::Sqrt => a.fsqrt(R, x),
            MathF::Floor => a.frintm(R, x),
            MathF::Ceil => a.frintp(R, x),
            MathF::Trunc => a.frintz(R, x),
            MathF::Abs => a.fabs(R, x),
            MathF::MaxMin(max) => {
                // (NaN when either is, `+0` above `-0`, as `Math.max`.)
                a.fmov(R, x);
                for &m in &ds[1..] {
                    if max {
                        a.fmax(R, R, m);
                    } else {
                        a.fmin(R, R, m);
                    }
                }
            }
            MathF::Round => {
                // The floor, plus one when the fraction it drops is at
                // least a half (`x - floor(x)` is exact; unordered, for a
                // NaN or an infinity, is not); a zero takes the argument's
                // sign (`round(-0.3)` is `-0`).
                let rounded = a.new_label();
                let nonzero = a.new_label();
                a.frintm(R, x);
                a.fsub(6, x, R);
                a.fmov_imm8(7, 0x60); // 0.5
                a.fcmp(6, 7);
                a.b_cond(Cond::Lt, rounded);
                a.fmov_imm8(7, 0x70); // 1.0
                a.fadd(R, R, 7);
                a.bind(rounded);
                a.fmov_to_x(9, R);
                a.lsl_imm(10, 9, 1);
                a.cbnz(10, nonzero);
                a.fmov_to_x(9, x);
                a.lsr_imm(9, 9, 63);
                a.lsl_imm(9, 9, 63);
                a.fmov_from_x(R, 9);
                a.bind(nonzero);
            }
            MathF::Imul => {
                let Some(&y) = ds.get(1) else {
                    a.fail();
                    return R;
                };
                self.int32_of(a, pc, x, 11);
                self.int32_of(a, pc, y, 12);
                a.mul(11, 11, 12);
                a.scvtf_w(R, 11);
            }
            MathF::Clz32 => {
                self.int32_of(a, pc, x, 11);
                a.clz_w(11, 11);
                a.scvtf_w(R, 11);
            }
        }
        R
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
            Op::Jump { target } if r.loops.iter().any(|l| (l.head, l.end) == (target, pc)) => {
                self.inner_back_edge(a, target);
            }
            Op::Jump { target } => {
                let l = self.branch_label(a, pc, target);
                a.b(l);
            }
            Op::LoadConst { dst, value } => {
                if let Some(x) = self.x_of(dst) {
                    let konst = r.promos.iter().any(|p| {
                        p.int && p.d == x && p.konst.is_some() && p.home == Home::Reg(dst)
                    });
                    match int_of(value.to_bits()) {
                        Some(v) if !konst => a.mov_imm(x, v as u64),
                        Some(_) => {}
                        None => a.fail(),
                    }
                } else if let Some((_, p)) = self.d_of(dst) {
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
            Op::Move { dst, src } | Op::ToNumeric { dst, src } if self.x_of(dst).is_some() => {
                let xd = self.x_of(dst).unwrap_or(15);
                match self.int_in(a, src, 15) {
                    Some(xs) if xs != xd => a.mov(xd, xs),
                    Some(_) => {}
                    None => a.fail(),
                }
            }
            Op::Move { dst, src } | Op::ToNumeric { dst, src } if self.x_of(src).is_some() => {
                let xs = self.x_of(src).unwrap_or(15);
                let d = self.out(dst);
                a.scvtf(d, xs);
                self.put(a, pc, dst, d);
            }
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
                if self.x_of(dst).is_some() =>
            {
                // Two integers whose result stays within 2^53 (the
                // planner's bound): exact.
                let xd = self.x_of(dst).unwrap_or(15);
                let (Some(xa), Some(xb)) = (self.int_in(a, x, 14), self.int_in(a, y, 15)) else {
                    a.fail();
                    return;
                };
                match r.body[i] {
                    Op::Sub { .. } => a.sub(xd, xa, xb),
                    Op::Mul { .. } => a.mul(xd, xa, xb),
                    _ => a.add(xd, xa, xb),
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
                // ToInt32 of each (an integer's low 32 bits, an int32
                // constant as it is), the 32-bit operation (a shift's count
                // mod 32, as `ToUint32(y) & 31`), and the result as a
                // signed int32 (`>>>`: unsigned).
                let (cx, cy) = (self.int_const(x), self.int_const(y));
                let (ix, iy) = (self.x_of(x), self.x_of(y));
                let identity = matches!(
                    (vb, cy),
                    (VB_BIT_OR | VB_BIT_XOR | VB_SHL | VB_SHR | VB_USHR, Some(0))
                        | (VB_BIT_AND, Some(-1))
                );
                // (Both operands first: a check clobbers `x9` and `x11`.)
                let dx = (ix.is_none() && cx.is_none()).then(|| self.num(a, pc, x, F0));
                let dy =
                    (!identity && iy.is_none() && cy.is_none()).then(|| self.num(a, pc, y, F1));
                let ra = match (ix, cx, dx) {
                    (Some(r), _, _) => r,
                    (None, Some(c), _) => {
                        a.mov_imm(11, i64::from(c) as u64);
                        11
                    }
                    (None, None, Some(dx)) => {
                        self.int32_of(a, pc, dx, 11);
                        11
                    }
                    _ => {
                        a.fail();
                        return;
                    }
                };
                let xd = self.x_of(dst);
                let res = xd.unwrap_or(11);
                if identity {
                    if xd.is_some() {
                        if vb == VB_USHR {
                            a.mov_w(res, ra);
                        } else {
                            a.sxtw(res, ra);
                        }
                    } else if res != ra {
                        a.mov(res, ra);
                    }
                } else {
                    let rb = match (iy, cy, dy) {
                        (Some(r), _, _) => r,
                        (None, Some(c), _) => {
                            a.mov_imm(12, i64::from(c) as u64);
                            12
                        }
                        (None, None, Some(dy)) => {
                            self.int32_of(a, pc, dy, 12);
                            12
                        }
                        _ => {
                            a.fail();
                            return;
                        }
                    };
                    match vb {
                        VB_BIT_AND => a.and_w(res, ra, rb),
                        VB_BIT_OR => a.orr_w(res, ra, rb),
                        VB_BIT_XOR => a.eor_w(res, ra, rb),
                        VB_SHL => a.lsl_w(res, ra, rb),
                        VB_SHR => a.asr_w(res, ra, rb),
                        _ => a.lsr_w(res, ra, rb),
                    }
                    if xd.is_some() && vb != VB_USHR {
                        a.sxtw(res, res);
                    }
                }
                if xd.is_none() {
                    let d = self.out(dst);
                    if vb == VB_USHR {
                        a.ucvtf_w(d, res);
                    } else {
                        a.scvtf_w(d, res);
                    }
                    self.put(a, pc, dst, d);
                }
            }
            Op::BitNot { dst, a: x } => {
                let ra = match self.x_of(x) {
                    Some(r) => r,
                    None => {
                        let dx = self.num(a, pc, x, F0);
                        self.int32_of(a, pc, dx, 11);
                        11
                    }
                };
                match self.x_of(dst) {
                    Some(xd) => {
                        a.mvn_w(xd, ra);
                        a.sxtw(xd, xd);
                    }
                    None => {
                        a.mvn_w(11, ra);
                        let d = self.out(dst);
                        a.scvtf_w(d, 11);
                        self.put(a, pc, dst, d);
                    }
                }
            }
            Op::Neg { dst, a: x } => {
                let dx = self.num(a, pc, x, F0);
                let d = self.out(dst);
                a.fneg(d, dx);
                self.put(a, pc, dst, d);
            }
            Op::Step { dst, src, dec } if self.x_of(dst).is_some() => {
                // An int32 plus or minus one, a leave when it leaves int32.
                let xd = self.x_of(dst).unwrap_or(15);
                let Some(xs) = self.int_in(a, src, 15) else {
                    a.fail();
                    return;
                };
                let leave = self.leave(a, pc);
                a.adds_w_imm(15, xs, if dec { -1 } else { 1 });
                a.b_cond(Cond::Vs, leave);
                a.sxtw(xd, 15);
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
                let int = |e: &Self, r: u16| e.x_of(r).is_some() || e.int_const(r).is_some();
                let cond = if int(self, x) && int(self, y) {
                    // Two integers: the signed comparison.
                    let (Some(xa), Some(xb)) = (self.int_in(a, x, 14), self.int_in(a, y, 15))
                    else {
                        a.fail();
                        return;
                    };
                    a.cmp(xa, xb);
                    match r.body[i] {
                        Op::Compare { op: 1, .. } => Cond::Gt,
                        Op::Compare { op: 2, .. } => Cond::Le,
                        Op::Compare { op: 3, .. } => Cond::Ge,
                        Op::StrictEq { .. } => Cond::Eq,
                        _ => Cond::Lt,
                    }
                } else {
                    let dx = self.num(a, pc, x, F0);
                    let dy = self.num(a, pc, y, F1);
                    a.fcmp(dx, dy);
                    match r.body[i] {
                        Op::Compare { op: 1, .. } => Cond::Gt,
                        Op::Compare { op: 2, .. } => Cond::Ls,
                        Op::Compare { op: 3, .. } => Cond::Ge,
                        Op::StrictEq { .. } => Cond::Eq,
                        _ => Cond::Mi,
                    }
                };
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
                if let Some(x) = self.x_of(cond) {
                    // An integer: false when 0.
                    a.cbz(x, l);
                } else if let Some((_, p)) = self.d_of(cond) {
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
                if let Some(xi) = self.x_of(x) {
                    a.cmp_imm(xi, 0);
                    a.cset(11, Cond::Eq);
                } else if let Some((_, p)) = self.d_of(x) {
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
            Op::LoadGlobal { .. } if r.sunk[i] => {}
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
                    let mut f = self.flush_at(pc);
                    if let Some((k, _)) = self.d_of(dst) {
                        f.clear(k);
                    }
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
                match (self.d_of(src), self.x_of(src)) {
                    (Some((_, p)), _) => {
                        let d = p.d;
                        a.fmov_to_x(9, d);
                        a.mov_imm(10, CANONICAL_NAN);
                        a.fcmp(d, d);
                        a.csel(9, 9, 10, Cond::Vc);
                    }
                    (None, Some(x)) => {
                        a.scvtf(F0, x);
                        a.fmov_to_x(9, F0);
                    }
                    (None, None) => a.ldr(9, REGS, slot(src)),
                }
                a.mov_wide(11, site);
                a.ldr(13, 11, 8);
                a.str(9, 13, 0);
            }
            Op::GetProp { dst, obj, .. } | Op::GetMethod { dst, obj, .. } => {
                // The monomorphic hit inline (the cache's shape, its slot);
                // anything else a leave (the baseline's read, which arms
                // the cache).
                let Some(cache) = r.csite[i] else {
                    a.fail();
                    return;
                };
                if let Some(word) = r.site_word[i] {
                    // (Checked on entry.)
                    a.ldr(15, SP, word);
                    a.ldr(9, 15, 0);
                    self.loaded(a, pc, dst);
                    return;
                }
                let leave = self.leave(a, pc);
                let Some(recv) = self.receiver(a, pc, obj) else {
                    a.b(leave);
                    return;
                };
                match r.gmsite[i] {
                    Some(ms) => {
                        let (ways, have) = (a.new_label(), a.new_label());
                        self.cached_slot(a, cache, recv, ways);
                        a.b(have);
                        a.bind(ways);
                        self.method_slot(a, ms, recv, leave);
                        a.bind(have);
                    }
                    None => self.cached_slot(a, cache, recv, leave),
                }
                a.ldr(9, 15, 0);
                self.loaded(a, pc, dst);
            }
            Op::SetProp { obj, src, .. } | Op::SetPropStrict { obj, src, .. } => {
                // A Number into the cache's slot of an object of its shape,
                // in place (nothing for the write barrier; the layout's
                // record of Number-only slots holds either way), as the
                // baseline's; anything else a leave. `x8` = the Number.
                let Some(cache) = r.csite[i] else {
                    a.fail();
                    return;
                };
                let leave = self.leave(a, pc);
                match self.d_of(src).map(|(_, p)| p.d) {
                    None if self.x_of(src).is_some() => {
                        a.scvtf(F0, self.x_of(src).unwrap_or(15));
                        a.fmov_to_x(8, F0);
                    }
                    Some(d) => {
                        a.fmov_to_x(8, d);
                        a.mov_imm(10, CANONICAL_NAN);
                        a.fcmp(d, d);
                        a.csel(8, 8, 10, Cond::Vc);
                    }
                    None => {
                        a.ldr(8, REGS, slot(src));
                        if self.ty(pc, src) != T_NUM {
                            a.and(11, 8, QNAN_R);
                            a.cmp(11, QNAN_R);
                            a.b_cond(Cond::Eq, leave);
                        }
                    }
                }
                if let Some(word) = r.site_word[i] {
                    // (Checked on entry.)
                    a.ldr(15, SP, word);
                    a.str(8, 15, 0);
                    return;
                }
                let Some((ra, rs)) = self.receiver(a, pc, obj) else {
                    a.b(leave);
                    return;
                };
                let l = self.env.layout;
                a.ldrb(10, ra, i64::from(l.off_jit_flags));
                a.mov_imm(11, u64::from(l.no_inline_store));
                a.tst(10, 11);
                a.b_cond(Cond::Ne, leave);
                a.ldrb(13, rs, i64::from(l.shape_brands));
                tbnz_far(a, 13, 0, leave);
                self.cached_slot(a, cache, (ra, rs), leave);
                a.str(8, 15, 0);
            }
            Op::GetKey { dst, obj, key } => {
                // A plain array's present element at an integral index
                // below its length; anything else a leave.
                let leave = self.leave(a, pc);
                if self.held(obj) {
                    a.b(leave);
                    return;
                }
                let ik = self.x_of(key);
                let dk = ik.is_none().then(|| self.num(a, pc, key, F0));
                self.array_of(a, pc, obj, leave);
                let k = match (ik, dk) {
                    (Some(x), _) => x,
                    (None, Some(dk)) => {
                        a.fcvtzs(11, dk);
                        a.scvtf(F1, 11);
                        a.fcmp(dk, F1);
                        a.b_cond(Cond::Ne, leave);
                        11
                    }
                    _ => {
                        a.fail();
                        return;
                    }
                };
                a.cmp(k, 12);
                a.b_cond(Cond::Hs, leave); // (also a negative index)
                a.ldr_idx(9, 13, k);
                a.mov_imm(10, NanBox::hole().to_bits());
                a.cmp(9, 10);
                a.b_cond(Cond::Eq, leave);
                self.loaded(a, pc, dst);
            }
            Op::ArrayLen { dst, arr } => {
                // A plain array's length; anything else a leave.
                let leave = self.leave(a, pc);
                if self.held(arr) {
                    a.b(leave);
                    return;
                }
                self.array_of(a, pc, arr, leave);
                if let Some(xd) = self.x_of(dst) {
                    a.mov(xd, 12);
                    return;
                }
                let d = self.out(dst);
                a.scvtf(d, 12);
                self.put(a, pc, dst, d);
            }
            Op::RequireObjectCoercible { .. } if r.roc_free[i] => {}
            Op::RequireObjectCoercible { src, .. } => {
                // Nothing unless the value reads as `undefined` or `null`
                // (`QNAN | 1, 2, 5, 6, 7`), which leaves (the baseline
                // throws). (A promoted register holds a Number.)
                if !self.held(src) {
                    let leave = self.leave(a, pc);
                    let fine = a.new_label();
                    a.ldr(9, REGS, slot(src));
                    a.mov_imm(10, 0x7ffc_0000_0000_0000);
                    a.sub(10, 9, 10);
                    a.cmp_imm(10, 7);
                    a.b_cond(Cond::Hi, fine);
                    a.cmp_imm(10, 3);
                    a.b_cond(Cond::Eq, fine);
                    a.cmp_imm(10, 4);
                    a.b_cond(Cond::Eq, fine);
                    a.b(leave);
                    a.bind(fine);
                }
            }
            Op::CallMethod {
                dst,
                recv,
                ref key,
                ref args,
            } => {
                // `Math.f(…)` in place while the built-in is proved: on
                // entry (`Region::msite`), else here; and every argument a
                // Number. Anything else a leave (the baseline's call).
                let (Some((_, f)), Some((ms, proof))) = (math_of(key, args.len()), &r.msite[i])
                else {
                    a.fail();
                    return;
                };
                let leave = self.leave(a, pc);
                if proof.is_none() {
                    if self.held(recv) {
                        a.b(leave);
                        return;
                    }
                    a.ldrb(10, CTX, i64::from(self.env.layout.hosted));
                    a.cbz(10, leave);
                    a.ldr(9, REGS, slot(recv));
                    self.math_hit(a, *ms, leave);
                }
                self.math_call(a, pc, f, dst, args);
            }
            Op::CallWithMethod {
                dst,
                callee,
                ref key,
                ref args,
                ..
            } => {
                // `Math.f(…)` whose method was read first, in place while
                // that method is the very built-in the call site's helper
                // last served (its identity memo, as the baseline's); and
                // every argument a Number. Anything else a leave.
                use super::call_seq::{IDENT_KEY, IDENT_STAMP, IDENT_VALUE};
                let (Some((native, f)), Some(site)) = (math_of(key, args.len()), r.wsite[i]) else {
                    a.fail();
                    return;
                };
                let leave = self.leave(a, pc);
                if self.held(callee) {
                    a.b(leave);
                    return;
                }
                a.ldr(9, REGS, slot(callee));
                a.mov_wide(12, site);
                a.ldr(10, 12, i64::from(IDENT_KEY));
                a.cmp(9, 10);
                a.b_cond(Cond::Ne, leave);
                a.ldr(10, 12, i64::from(IDENT_STAMP));
                a.cmp_imm(10, -1); // (`cmn x10, #1`: u64::MAX)
                a.b_cond(Cond::Ne, leave);
                a.ldr(10, 12, i64::from(IDENT_VALUE));
                a.cmp_imm(10, i64::from(native) + 1);
                a.b_cond(Cond::Ne, leave);
                self.math_call(a, pc, f, dst, args);
            }
            Op::Return { .. } | Op::Throw { .. } => {
                let f = self.flush_at(pc);
                let l = self.exit(a, f, None, false, pc);
                a.b(l);
            }
            _ => self.op2(a, pc),
        }
    }

    /// `Math.f` (op `pc`'s, proved the built-in) of `args` into `dst`, in
    /// place: an integer `imul` / `clz32` into its general register, else
    /// the FP result (a leave when an argument is no Number, or `imul` /
    /// `clz32` truncates beyond `i64`).
    fn math_call(
        &mut self,
        a: &mut A64Assembler,
        pc: usize,
        f: super::a64_math::MathF,
        dst: u16,
        args: &[u16],
    ) {
        if let Some(xd) = self.x_of(dst) {
            // `imul` / `clz32` into an integer: of each argument's ToInt32.
            let mut rs: Vec<Reg> = Vec::new();
            let ds: Vec<Option<FReg>> = args
                .iter()
                .enumerate()
                .map(|(k, &x)| {
                    self.x_of(x)
                        .is_none()
                        .then(|| self.num(a, pc, x, k as FReg))
                })
                .collect();
            for (k, (&x, d)) in args.iter().zip(&ds).enumerate() {
                match (self.x_of(x), d) {
                    (Some(r), _) => rs.push(r),
                    (None, Some(d)) => {
                        let t = 11 + k as Reg;
                        self.int32_of(a, pc, *d, t);
                        rs.push(t);
                    }
                    _ => a.fail(),
                }
            }
            match (f, rs.as_slice()) {
                (super::a64_math::MathF::Imul, &[p, q]) => {
                    a.mul(xd, p, q);
                    a.sxtw(xd, xd);
                }
                (super::a64_math::MathF::Clz32, &[p]) => a.clz_w(xd, p),
                _ => a.fail(),
            }
            return;
        }
        let ds: Vec<FReg> = args
            .iter()
            .enumerate()
            .map(|(k, &x)| self.num(a, pc, x, k as FReg))
            .collect();
        let d = self.math(a, pc, f, &ds);
        self.put(a, pc, dst, d);
    }

    /// [`Emitter::op`]'s other ops.
    fn op2(&mut self, a: &mut A64Assembler, pc: usize) {
        let r = self.r;
        let i = pc - r.head;
        match r.body[i] {
            Op::IterNext {
                dst,
                done,
                iter,
                next,
            } => self.array_step(a, pc, (dst, done, iter, next)),
            // A leave point ([`run_ops`]): the baseline runs it.
            Op::PopHandler => {
                let l = self.leave(a, pc);
                a.b(l);
            }
            _ => a.fail(),
        }
    }

    /// A `for (… of …)` step at `pc` in by-index mode (`nbvm::iter_fast`:
    /// a Number cursor in `iter`, the array in `next`), as the
    /// interpreter's: `done` already true, `undefined`; past the array's
    /// length, `done` latched and `undefined`; else the cursor moved on and
    /// the present element of a plain array. Anything else (another
    /// iterator, a string, a hole, an array with side-table state) a leave,
    /// with nothing changed. Clobbers `x8..x15`, `d0`, `d1`.
    fn array_step(&mut self, a: &mut A64Assembler, pc: usize, regs: (u16, u16, u16, u16)) {
        let (dst, done, iter, next) = regs;
        let leave = self.leave(a, pc);
        let false_bits = NanBox::boolean(false).to_bits();
        let undef = NanBox::undefined().to_bits();
        let (go, ended, fin) = (a.new_label(), a.new_label(), a.new_label());
        a.ldr(9, REGS, slot(done));
        a.mov_imm(10, false_bits);
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, go);
        a.add_imm(10, 10, 1);
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, leave);
        a.mov_wide(9, undef);
        a.str(9, REGS, slot(dst));
        a.b(fin);
        a.bind(go);
        // The cursor: an exact integer, not negative.
        a.ldr(9, REGS, slot(iter));
        a.and(11, 9, QNAN_R);
        a.cmp(11, QNAN_R);
        a.b_cond(Cond::Eq, leave);
        a.fmov_from_x(F0, 9);
        a.fcvtzs(8, F0);
        a.scvtf(F1, 8);
        a.fcmp(F0, F1);
        a.b_cond(Cond::Ne, leave);
        tbnz_far(a, 8, 63, leave);
        self.array_of(a, pc, next, leave);
        a.cmp(8, 12);
        a.b_cond(Cond::Hs, ended);
        a.ldr_idx(9, 13, 8);
        a.mov_imm(10, NanBox::hole().to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Eq, leave);
        a.str(9, REGS, slot(dst));
        a.add_imm(8, 8, 1);
        a.scvtf(F0, 8);
        a.str_d(F0, REGS, slot(iter));
        a.b(fin);
        a.bind(ended);
        a.mov_imm(9, NanBox::boolean(true).to_bits());
        a.str(9, REGS, slot(done));
        a.mov_wide(9, undef);
        a.str(9, REGS, slot(dst));
        a.bind(fin);
    }

    /// The back-edge: the poll every countdown, else on to the top.
    fn back_edge(&mut self, a: &mut A64Assembler) {
        let r = self.r;
        a.sub_imm(COUNT, COUNT, 1);
        a.cbnz(COUNT, self.top);
        // The poll: everything flushed (the helper may run the collector,
        // or ask the body to leave at the header), then the region afresh.
        let mut m = Mask::empty(r.promos.len());
        for (k, p) in r.promos.iter().enumerate() {
            if p.carried && p.dirty {
                m.set(k);
            }
        }
        self.poll(a, &m, r.head);
        a.b(self.entry);
    }

    /// An inner loop's back-edge to `head`: the poll every countdown, else
    /// on to its header (past its walks). After the poll, the region's
    /// entry there.
    fn inner_back_edge(&mut self, a: &mut A64Assembler, head: usize) {
        a.sub_imm(COUNT, COUNT, 1);
        a.cbnz(COUNT, self.rl[head - self.r.head]);
        // (Every value stored: the ones live at the header hold theirs.)
        let all = self.all_promos();
        self.poll(a, &all, head);
        a.b(self.env.labels[head]);
    }

    /// The back-edge poll at the loop `header`: the values `flush` stored,
    /// the frame released, the leaves forgiven, the helper called (to the
    /// body's throw or exit when it says so). Its countdown into `x21`.
    fn poll(&mut self, a: &mut A64Assembler, flush: &Mask, header: usize) {
        self.flush(a, flush);
        self.release(a);
        // (The count halved: a region that leaves now and then keeps it
        // low, one that leaves on most iterations reaches the limit.)
        a.mov_wide(10, self.leaves);
        a.ldr(11, 10, 0);
        a.lsr_imm(11, 11, 1);
        a.str(11, 10, 0);
        a.mov(0, CTX);
        a.mov(1, REGS);
        a.mov_imm(2, self.env.n_regs as u64);
        a.mov_wide(3, self.env.ops.as_ptr() as u64);
        a.mov_imm(4, self.env.ops.len() as u64);
        a.mov_imm(5, header as u64);
        a.call_abs(self.env.backedge);
        a.mov_imm(9, NanBox::jit_throw_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, self.env.thrown);
        a.mov_imm(9, NanBox::jit_exit_bits());
        a.cmp(0, 9);
        a.b_cond(Cond::Eq, self.env.epilogue);
        a.mov(COUNT, 0);
    }
}

/// The planner and emitter on any host (running the code is the aarch64
/// suite's job: `tests/jit_numeric_a64.rs`).
#[cfg(test)]
mod tests {
    use super::super::a64_generic::Sites;
    use super::*;

    fn protos(src: &str) -> Vec<crate::nbvm::FnProto> {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        let mut table = Vec::new();
        crate::nbvm::compile_program_into(&program, true, &mut table).expect("compile");
        table
    }

    /// `proto`'s plan over a fresh set of its sites (which it points into).
    fn plan_of(proto: &crate::nbvm::FnProto) -> (Plan, alloc::boxed::Box<Sites>) {
        let entries = super::super::a64_generic::osr_entries(&proto.ops);
        let sites = alloc::boxed::Box::new(Sites::for_ops(&proto.ops));
        let plan = plan(&proto.ops, proto.n_regs, &entries, &SiteAddrs::of(&sites));
        (plan, sites)
    }

    /// Compiles `proto` to the baseline body with `plan`'s regions (the
    /// fake helpers and layout of `a64_generic`'s tests).
    fn encodes(
        proto: &crate::nbvm::FnProto,
        plan: Plan,
        mut sites: alloc::boxed::Box<Sites>,
    ) -> bool {
        use super::super::a64_generic::tests::{H, L};
        sites.num = plan;
        let entries = super::super::a64_generic::osr_entries(&proto.ops);
        super::super::a64_generic::compile(
            &proto.ops,
            proto.n_regs,
            (proto.is_async, proto.is_generator),
            &entries,
            (&H, &L, &sites),
            None,
        )
        .is_some()
    }

    #[test]
    fn a_counted_sum_is_a_region_with_its_bound_checked() {
        let ps = protos(
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s; } f(3);",
        );
        let f = &ps[1];
        let (plan, sites) = plan_of(f);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        // The bound (the parameter, register 0) is checked on entry; the sum
        // and the counter live in FP registers.
        assert_eq!(r.checks, [0]);
        assert!(r.promos.len() >= 2, "{:?}", r.promos);
        assert!(r.promos.iter().all(|p| if p.int {
            INT_REGS.contains(&p.d)
        } else {
            (FIRST_D..FIRST_D + N_D as u8).contains(&p.d)
        }));
        // No value is an integer: nothing bitwise reads one, and every
        // read of the counter as a double would cost a conversion.
        assert!(!r.promos.iter().any(|p| p.int), "{:?}", r.promos);
        // `i++` is one step of the counter (its `ToNumeric` and the move
        // after it folded away), `s += i` one add into `s`.
        let steps: Vec<&Op> = r.body.iter().filter(|o| !is_nop(o)).collect();
        assert!(
            steps
                .iter()
                .any(|o| matches!(o, Op::Step { dst, src, .. } if dst == src)),
            "{:?}",
            r.body
        );
        assert!(
            !steps.iter().any(|o| matches!(o, Op::ToNumeric { .. })),
            "{:?}",
            r.body
        );
        assert!(encodes(f, plan, sites));
    }

    #[test]
    fn loops_with_calls_or_handlers_are_not_regions() {
        for src in [
            "function f(n, g) { let s = 0; for (let i = 0; i < n; i++) s += g(i); return s; } f(3, Math.abs);",
            "function f(o, n) { let s = 0; for (let i = 0; i < n; i++) s += o.f(i); return s; } f({ f(x) { return x; } }, 3);",
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) { try { s += i; } catch (e) {} } return s; } f(3);",
        ] {
            let ps = protos(src);
            assert!(plan_of(&ps[1]).0.is_empty(), "{src}");
        }
    }

    #[test]
    fn global_bindings_are_promoted() {
        let ps = protos(
            "let a = 0, b = 1.5; for (let i = 0; i < 100; i++) { a = (a + i * 3) | 0; b = b * 0.5 + 1; }",
        );
        let (plan, sites) = plan_of(&ps[0]);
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
        assert!(encodes(&ps[0], plan, sites));
    }

    #[test]
    fn arithmetic_results_are_numbers_and_other_values_stay_in_the_register_file() {
        let ps = protos(
            "function f(n) { let s = 0, t; for (let i = 0; i < n; i++) { t = (i === 5 ? true : i); s += t; } return s; } f(3);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let ops = &ps[1].ops;
        // The sum is promoted: its fast path adds two Numbers, an operand
        // that is none (`true`) a leave.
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
            r.promos.iter().any(|p| p.home == Home::Reg(s)),
            "{:?}",
            r.promos
        );
        // `t`, written `true` on one path, is not.
        let t = ops
            .iter()
            .find_map(|o| match *o {
                Op::AddValue { b, .. } => Some(b),
                _ => None,
            })
            .expect("its operand");
        assert!(
            r.promos.iter().all(|p| p.home != Home::Reg(t)),
            "{:?}",
            r.promos
        );
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn every_arithmetic_op_encodes() {
        let src = "function f(n, m) { let a = 0, b = 1, c = 0.5, d = 0, e = 0, t; \
            for (let i = 0; i < n; i++) { \
              a = (a + i * 3) | 0; b = (b ^ -i) >>> 0; c = c / 1.5 - i % 7; d = ~d + (i << 3) + (i >> 1); \
              e = -e + (i & 255) + (m % 3); t = !(i & 1); if (t) d--; if (i % 3) e++; \
              if (i === m) break; if (c > 1e9) return c; \
            } return a + b + c + d + e; } f(3, 1);";
        let ps = protos(src);
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn property_element_and_math_loops_are_regions() {
        // nbody's inner loop: elements of a global array, property reads
        // and in-place writes on two objects, `Math.sqrt` proved on entry.
        let src = "const bodies = [{ x: 1, y: 2, vx: 0, vy: 0, m: 1 }, { x: 3, y: 4, vx: 0, vy: 0, m: 2 }]; \
            function step(dt) { for (let i = 0; i < bodies.length; i++) { const a = bodies[i]; \
              for (let j = i + 1; j < bodies.length; j++) { const b = bodies[j]; \
                const dx = a.x - b.x, dy = a.y - b.y, d2 = dx * dx + dy * dy + 0.01; \
                const mag = dt / (d2 * Math.sqrt(d2)); \
                a.vx -= dx * b.m * mag; a.vy -= dy * b.m * mag; b.vx += dx * a.m * mag; \
                b.vy += dy * Math.max(dx, 0.5) * Math.round(mag); } } } step(0.1);";
        let ps = protos(src);
        let step = &ps[1];
        let (plan, sites) = plan_of(step);
        assert_eq!(plan.len(), 1, "the nest");
        let r = &plan.regions[0];
        assert_eq!(r.loops.len(), 1, "one inner loop");
        // The `Math` calls are proved on entry (their receiver is the
        // global `Math`, not written in the loop).
        let proved = r
            .msite
            .iter()
            .flatten()
            .filter(|(_, p)| p.as_deref() == Some("Math"))
            .count();
        assert_eq!(proved, 3, "{:?}", r.msite);
        // The coordinates read are taken as Numbers.
        assert!(r.spec.iter().filter(|&&s| s).count() >= 6);
        // `a`, which the outer loop writes and the inner one does not, is
        // walked on every entry into the inner loop; `bodies` once per
        // entry into the region, its every read there sunk.
        let inner = &r.loops[0];
        assert_eq!(inner.inv.len(), 1, "{:?}", inner.inv);
        assert!(inner.inv[0].1.len() >= 5, "{:?}", inner.inv);
        assert!(r.inv.is_empty(), "{:?}", r.inv);
        assert_eq!(
            r.arrays.iter().map(|x| (&x.0, x.2)).collect::<Vec<_>>(),
            [(&Src::Global("bodies".into()), None)]
        );
        assert_eq!(r.sunk.iter().filter(|&&s| s).count(), 4, "{:?}", r.sunk);
        assert!(encodes(step, plan, sites));
    }

    #[test]
    fn loop_nests_are_one_region() {
        for src in [
            // A triangle, its inner bound the outer counter.
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) for (let j = i; j < n; j++) s += i * j; return s; } f(3);",
            // `break` and `continue` to the outer label, and a `return`.
            "function f(n) { let s = 0; o: for (let i = 0; i < n; i++) { for (let j = 0; j < n; j++) { if (j > i) continue o; if (s > 1e9) break o; if (s < -1) return s; s += j; } s -= 1; } return s; } f(3);",
            // Three deep, a row of arrays.
            "function f(rows, n) { let s = 0; for (let k = 0; k < n; k++) for (let i = 0; i < rows.length; i++) { const row = rows[i]; for (let j = 0; j < row.length; j++) s = (s + row[j]) | 0; } return s; } f([[1]], 3);",
        ] {
            let ps = protos(src);
            let f = &ps[1];
            let (plan, sites) = plan_of(f);
            assert_eq!(plan.len(), 1, "{src}");
            let r = &plan.regions[0];
            assert!(!r.loops.is_empty(), "{src}");
            // Each inner loop has its entry, checking what the region
            // assumes there.
            assert!(r.loops.iter().all(|l| l.entry), "{src}: {:?}", r.loops);
            assert!(encodes(f, plan, sites), "{src}");
        }
        // The row: an array of the inner loop.
        let ps = protos(
            "function f(rows, n) { let s = 0; for (let i = 0; i < rows.length; i++) { const row = rows[i]; for (let j = 0; j < row.length; j++) s += row[j]; } return s; } f([[1]], 3);",
        );
        let (plan, _) = plan_of(&ps[1]);
        let r = &plan.regions[0];
        assert!(r.arrays.iter().any(|x| x.2 == Some(0)), "{:?}", r.arrays);
        assert!(r.arrays.iter().any(|x| x.2.is_none()), "{:?}", r.arrays);
    }

    #[test]
    fn a_nest_with_a_call_inside_is_not_one() {
        let ps = protos(
            "function f(n, g) { let s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < n; j++) s += j; g(s); } return s; } f(3, Math.abs);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        // Only the inner loop.
        assert_eq!(plan.len(), 1);
        assert!(plan.regions[0].loops.is_empty());
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn calls_on_paths_a_loop_does_not_always_take_are_leave_points() {
        let ps = protos(
            "function f(n, h) { let s = 0; for (let i = 0; i < n; i++) { if (i === 1000) { console.log(h(i)); s = -s; } s += i; } return s; } f(3, Math.abs);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let ops = &ps[1].ops;
        // The arm leaves where it begins (its every way on reaches a call):
        // the region runs none of it, nor do its sites count (the entry
        // validates no `console` binding).
        let call = (r.head..=r.end)
            .find(|&pc| matches!(ops[pc], Op::LoadGlobal { ref name, .. } if &**name == "console"))
            .expect("the arm");
        assert!(r.run[call - r.head]);
        assert!(
            matches!(r.body[call - r.head], Op::PopHandler),
            "{:?}",
            r.body[call - r.head]
        );
        let past: Vec<usize> = (call + 1..=r.end)
            .filter(|&pc| !r.run[pc - r.head])
            .collect();
        assert!(past.len() >= 5, "{past:?}");
        assert!(r.gsite[call - r.head].is_none());
        // The sum stays promoted past the join.
        assert!(
            r.promos.iter().any(|p| p.carried && p.dirty),
            "{:?}",
            r.promos
        );
        assert!(encodes(&ps[1], plan, sites));
        // A site, an array or a `Math.f` proof the loop may pass over is
        // checked where it runs, not on entry (a cold cache there would
        // fail every entry); one it always runs, on entry.
        let ps = protos(
            "function f(o, a, n) { let s = 0; for (let i = 0; i < n; i++) { s += o.x + a[0] + Math.sqrt(i); if (i === 9) s += o.y + a.length + Math.abs(s); } return s; } f({ x: 1, y: 2 }, [1], 3);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        let r = &plan.regions[0];
        assert_eq!(r.inv.len(), 1, "{:?}", r.inv);
        assert_eq!(r.inv[0].1.len(), 1, "o.x only: {:?}", r.inv);
        assert_eq!(
            r.arr_at.iter().flatten().count(),
            1,
            "a[0] only: {:?}",
            r.arr_at
        );
        assert_eq!(
            r.msite
                .iter()
                .flatten()
                .filter(|(_, p)| p.is_some())
                .count(),
            1,
            "Math.sqrt only: {:?}",
            r.msite
        );
        assert!(encodes(&ps[1], plan, sites));
        // A call on every path (both arms of an `if`) keeps the loop out.
        let ps = protos(
            "function f(n, g, h) { let s = 0; for (let i = 0; i < n; i++) { if (i & 1) s += g(i); else s -= h(i); } return s; } f(3, Math.abs, Math.abs);",
        );
        assert!(plan_of(&ps[1]).0.is_empty());
    }

    #[test]
    fn math_calls_whose_method_is_read_first_are_computed_in_place() {
        let ps = protos(
            "function f(o, n) { let s = 0; for (let i = 0; i < n; i++) s += Math.max(o.m, 0.5) + Math.imul(o.k | 0, i); return s; } f({ m: 1, k: 2 }, 3);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let calls: Vec<usize> = (r.head..=r.end)
            .filter(|&pc| matches!(ps[1].ops[pc], Op::CallWithMethod { .. }))
            .collect();
        assert_eq!(calls.len(), 2, "{:?}", r.body);
        assert!(calls.iter().all(|&pc| r.wsite[pc - r.head].is_some()));
        // Each method read finds its method through its method site's
        // chain cache too (which its helper fills for `Math.max`).
        let reads: Vec<usize> = (r.head..=r.end)
            .filter(|&pc| matches!(ps[1].ops[pc], Op::GetMethod { .. }))
            .collect();
        assert_eq!(reads.len(), 2);
        assert!(reads.iter().all(|&pc| r.gmsite[pc - r.head].is_some()));
        // `Math`, read from its binding (which the loop does not write), is
        // walked on entry: its methods' reads are frame words, its
        // `RequireObjectCoercible`s nothing.
        assert!(
            r.inv
                .iter()
                .any(|(s, sites)| *s == Src::Global("Math".into()) && sites.len() == 2),
            "{:?}",
            r.inv
        );
        assert_eq!(r.roc_free.iter().filter(|&&f| f).count(), 2);
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn array_steps_are_regions() {
        let ps = protos(
            "function f(a) { let s = 0; for (const x of a) s += x * 2; return s; } f([1, 2]);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let step = r
            .body
            .iter()
            .find(|o| matches!(o, Op::IterNext { .. }))
            .expect("the step");
        let (rs, k) = step_regs(step);
        // The step's registers stay in the register file; its array is
        // walked once per entry.
        for &x in &rs[..k] {
            assert!(
                r.promos.iter().all(|p| p.home != Home::Reg(x)),
                "{:?}",
                r.promos
            );
        }
        assert_eq!(r.arrays.len(), 1, "{:?}", r.arrays);
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn bitwise_loops_keep_integers_in_general_registers() {
        let ps = protos(
            "function f(n) { let h = 0x9e3779b9 | 0, a = 1; \
               for (let i = 0; i < n; i++) { h = (h ^ i) | 0; h = (h + (h << 10)) | 0; \
                 h ^= h >> 6; a = (a + (h & 0xffff)) | 0; a = Math.imul(a, 31) ^ (i * 3); } \
               return (h >>> 0) + a; } f(3);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        let r = &plan.regions[0];
        let ints: Vec<u16> = r
            .promos
            .iter()
            .filter(|p| p.int)
            .filter_map(|p| match p.home {
                Home::Reg(x) => Some(x),
                Home::Global(_) => None,
            })
            .collect();
        // The counter, `h` and `a` at least (carried int32s), and every
        // general register one of `INT_REGS`.
        assert!(ints.len() >= 3, "{:?}", r.promos);
        assert!(
            r.promos
                .iter()
                .filter(|p| p.int)
                .all(|p| INT_REGS.contains(&p.d))
        );
        // Its double version, beneath it: no integer in a general register.
        assert_eq!(plan.regions.len(), 2);
        let alt = &plan.regions[1];
        assert!(!r.is_alt && alt.is_alt && (alt.head, alt.end) == (r.head, r.end));
        assert!(alt.promos.iter().all(|p| !p.int), "{:?}", alt.promos);
        assert!(encodes(&ps[1], plan, sites));
        // A nest's too, with the inner loops' entries of both.
        let ps = protos(
            "function f(n) { let h = 0; for (let i = 0; i < n; i++) for (let j = i; j < n; j++) h = (h ^ (i << 3) ^ j) | 0; return h; } f(3);",
        );
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.regions.len(), 2);
        assert!(plan.regions.iter().all(|r| r.loops.len() == 1));
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn a_long_body_still_encodes() {
        // The entry's checks branch to its failure past the whole body,
        // beyond a bit-test branch's ±32 KiB.
        let mut body = alloc::string::String::new();
        for k in 0..70 {
            body.push_str(&alloc::format!(
                "s = (((s + o.x * {k}) % 1000003 + i) % 1000033 % 999983) % 999979; "
            ));
        }
        let src = alloc::format!(
            "function f(o, n) {{ let s = 0; for (let i = 0; i < n; i++) {{ {body} }} return s; }} f({{ x: 1 }}, 3);"
        );
        let ps = protos(&src);
        let (plan, sites) = plan_of(&ps[1]);
        assert_eq!(plan.len(), 1);
        assert!(!plan.regions[0].inv.is_empty(), "`o` is walked on entry");
        assert!(encodes(&ps[1], plan, sites));
    }

    #[test]
    fn masks_hold_any_number_of_values() {
        // (Values whose intervals do not overlap share a register: a
        // region may promote far more than 32 or 64 of them.)
        for n in [0usize, 1, 31, 32, 33, 63, 64, 65, 127, 128, 129, 300] {
            let all = Mask::all(n);
            assert!((0..n).all(|i| all.has(i)), "{n}");
            assert!(!all.has(n), "{n}");
            assert_eq!(all.is_empty(), n == 0);
            let mut m = Mask::empty(n);
            assert!(m.is_empty());
            for i in (0..n).step_by(3) {
                m.set(i);
            }
            let mut both = all.clone();
            both.and_with(&m);
            assert_eq!(both, m, "{n}");
            if n > 0 {
                let mut cut = all.clone();
                cut.clear(n - 1);
                assert!(!cut.has(n - 1) && (0..n - 1).all(|i| cut.has(i)), "{n}");
            }
        }
    }

    /// A loop of `k` statements, each with its own temporaries and a mix
    /// of the region's ops (bitwise, `%`, a property read, `Math.sqrt`, a
    /// global), so that its promoted values number several times `k`.
    fn big_loop(k: usize) -> alloc::string::String {
        let mut body = alloc::string::String::new();
        for j in 0..k {
            body.push_str(&alloc::format!(
                "t = (s * {j} + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; \
                 s = s + Math.sqrt(t) * o.x - G; "
            ));
        }
        alloc::format!(
            "let G = 0.5; function f(o, n) {{ let s = 0, h = 7, t = 0, u = 0; \
             for (let i = 0; i < n; i++) {{ {body} if (s > 1e9) break; }} return s + h; }} \
             f({{ x: 1 }}, 3);"
        )
    }

    #[test]
    fn large_bodies_plan_and_encode() {
        // Every size from one statement up to the type table's bound, a
        // debug build checking every shift and mask on the way.
        let mut most = 0;
        for k in [1usize, 2, 4, 8, 12, 16, 24, 32, 40, 48, 56] {
            let ps = protos(&big_loop(k));
            let f = ps.iter().find(|p| &*p.name == "f").expect("f");
            let (plan, sites) = plan_of(f);
            if plan.is_empty() {
                continue;
            }
            let r = &plan.regions[0];
            let n = r.promos.len();
            most = most.max(n);
            let mut a = A64Assembler::new();
            let l = a.new_label();
            assert!(
                r.defs
                    .iter()
                    .all(|d| (n..d.0.len() * 64).all(|i| !d.has(i)))
            );
            // The loop's exit stores every carried value it writes.
            let e = Emitter {
                r,
                env: &Env {
                    labels: &[],
                    epilogue: l,
                    thrown: l,
                    n_regs: f.n_regs,
                    ops: &f.ops,
                    backedge: 0,
                    layout: &super::super::a64_generic::tests::L,
                },
                leaves: 0,
                entry: l,
                top: l,
                base: l,
                fail_entry: l,
                fail_frame: l,
                int_fail: None,
                int_frame: l,
                rl: Vec::new(),
                ibase: Vec::new(),
                fill: Vec::new(),
                exits: Vec::new(),
                recv: Vec::new(),
                recv_next: 0,
            };
            let at_test = r.head + 1;
            let m = e.flush_at(at_test);
            for (i, p) in r.promos.iter().enumerate() {
                assert_eq!(m.has(i), p.carried && p.dirty, "{k}: {p:?}");
            }
            assert!(encodes(f, plan, sites), "{k} statements");
        }
        assert!(most > 64, "promoted values: {most}");
    }

    #[test]
    fn fp_immediates() {
        for v in [1.0f64, 0.5, -2.0, 31.0, 0.125, 1.5, -0.25, 16.0] {
            assert!(fp_imm8(v.to_bits()).is_some(), "{v}");
        }
        for v in [
            0.0f64,
            -0.0,
            0.1,
            33.0,
            1e10,
            f64::NAN,
            f64::INFINITY,
            0.999,
        ] {
            assert!(fp_imm8(v.to_bits()).is_none(), "{v}");
        }
        assert_eq!(fp_imm8(1.0f64.to_bits()), Some(0x70));
        assert_eq!(fp_imm8(0.5f64.to_bits()), Some(0x60));
        assert_eq!(fp_imm8((-2.0f64).to_bits()), Some(0x80));
    }
}
