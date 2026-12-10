//! The registers a suspended generator or async frame no longer needs.
//!
//! A frame suspended at an `await`, a `yield`, a `yield*` step or a
//! generator's start keeps its whole register file until it resumes — the dead temporaries among it
//! too: a finished call's arguments, a spent destructuring source, the
//! previous loop iteration's values. Those kept garbage alive for as long as
//! the frame stayed suspended (`fr.register({}, k); await …` never saw its
//! cleanup before the function returned; a long-lived generator held what a
//! dead temporary last pointed at).
//!
//! So each suspension op carries [`DeadRegs`]: the registers no resumption
//! reads before writing, and that may hold a heap reference at the
//! suspension. Every tier clears them to `undefined` as the frame
//! suspends — the interpreter's arm, the compiled code's suspension helper
//! (both backends), the x86-64 body's in-line suspension and the
//! generator creation fast path (`gen_fast::create`, a start) — after
//! taking what the op yields or awaits. A compiled body's copy of the
//! bytecode also clears the sub-window its inlined calls run in ([`widen`]).
//!
//! **Soundness** is a backward register liveness over the body (computed
//! here, `annotate`), which may only over-approximate what is live:
//!
//! - an op's *uses* are every register it names (through
//!   [`crate::bytecode::op_for_each_reg`], the verifier's own enumeration),
//!   but for the destination of the ops listed in `sure_def` — ops whose
//!   every normal completion writes it last;
//! - the control flow is the body's: `Jump` and `JumpIfFalse` targets, the
//!   fall-through of every other op but a `Return` or a throw, and a
//!   suspension's resumption (`pc + 1`, or the `yield*` step itself, which
//!   runs again; a generator's first `next()` continues after its start, a
//!   `return()` or `throw()` there runs none of the body); every handler's catch entry is live *everywhere* (its
//!   live-in is added to every op's, never killed: an op may throw before
//!   its write), so no handler stack shape needs knowing;
//! - a resumption lands the sent or awaited value in the op's destination
//!   (and a captured `yield`'s kind in its mode register) before the next op
//!   runs, or throws there (to a handler: live everywhere), or completes the
//!   generator (a plain `yield`'s `return()`), so those are written there.
//!
//! The `this` register (`n_params + n_captures`) is never cleared: an async
//! stack trace reads it from a suspended frame (`stack_trace`).
//!
//! **When.** A body's sets are worked out the first time one of its
//! suspensions runs (a body that never suspends costs nothing past
//! compiling: the compiler only records its register count and inputs in
//! each suspension op, `annotate`), for all its suspension ops at once,
//! each keeping its own in a cell; a compiled body asks for them before it
//! copies the bytecode ([`ensure`]), so its copies carry them.
//!
//! **Cost.** A register is cleared only where it may hold a heap reference
//! written since the frame was entered or last suspended (a forward pass: a
//! constant, a boolean or a `typeof` name holds none, a `Move` copies the
//! fact, a suspension's clears remove what they cleared), so straight-line
//! code clears each temporary once, and a loop's suspension the temporaries
//! of one iteration. A set is stored as the list of its registers in short
//! runs (a store each) and its long runs (a fill each), with the value it
//! clears to ([`Clears`]): a range's fill costs ~30 instructions to set up
//! where most sets are a few scattered registers. A body too large for the
//! analysis (`MAX_BITS`) clears nothing; `KATAAN_SUSPEND_CLEAR=0` turns the
//! clearing off.

use super::{Op, Reg};
use crate::nanbox::NanBox;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

/// A clear set, if any.
type Ranges = Option<Rc<Clears>>;

/// The shortest run of registers a suspension clears as a range (a shorter
/// one is cleared register by register: a range's fill costs ~30
/// instructions to set up, a single store ~7).
const LONG_RUN: usize = 16;

/// A suspension's clear set, as [`DeadRegs::clear`] runs it.
#[derive(Debug)]
pub struct Clears {
    /// What it clears to ([`fill_value`], read when the set was made).
    fill: NanBox,
    /// The registers of its runs shorter than [`LONG_RUN`], one by one.
    short: Box<[Reg]>,
    /// Its runs of at least [`LONG_RUN`] registers, `[start, end)`.
    long: Box<[(Reg, Reg)]>,
    /// All of it as half-open ranges (the compiled tiers' in-line stores).
    ranges: Box<[(Reg, Reg)]>,
}

impl Clears {
    /// The set of `ranges` (none when empty).
    fn of(ranges: Vec<(Reg, Reg)>) -> Ranges {
        if ranges.is_empty() {
            return None;
        }
        let mut short = Vec::new();
        let mut long = Vec::new();
        for &(a, b) in &ranges {
            if usize::from(b.saturating_sub(a)) >= LONG_RUN {
                long.push((a, b));
            } else {
                short.extend(a..b);
            }
        }
        Some(Rc::new(Clears {
            fill: fill_value(),
            short: short.into(),
            long: long.into(),
            ranges: ranges.into(),
        }))
    }

    /// Sets every register it names to its fill (any outside `regs`
    /// skipped). Out of line: the interpreter's dispatch loop only calls it.
    #[inline(never)]
    fn clear(&self, regs: &mut [NanBox]) {
        let v = self.fill;
        for &r in &self.short {
            if let Some(slot) = regs.get_mut(r as usize) {
                *slot = v;
            }
        }
        if !self.long.is_empty() {
            self.clear_long(regs);
        }
    }

    /// [`Self::clear`]'s long runs (rare: a large straight-line body's).
    #[cold]
    #[inline(never)]
    fn clear_long(&self, regs: &mut [NanBox]) {
        for &(a, b) in &self.long {
            let end = (b as usize).min(regs.len());
            if let Some(s) = regs.get_mut(a as usize..end) {
                s.fill(self.fill);
            }
        }
    }
}

/// The registers a suspension clears, worked out on first use (see the
/// module docs). The default clears nothing: an op of a body `annotate` did
/// not see (or one too large).
#[derive(Clone, Debug, Default)]
pub struct DeadRegs {
    /// The body's register count (`0`: nothing is ever cleared).
    n_regs: u32,
    /// Its call's inputs: parameters, captures and `this`.
    n_inputs: u32,
    /// The set, once worked out (`None`: none).
    set: core::cell::OnceCell<Ranges>,
}

impl DeadRegs {
    /// The ranges, if worked out ([`ensure`]); else none.
    #[must_use]
    pub fn ranges(&self) -> &[(Reg, Reg)] {
        self.set
            .get()
            .and_then(Option::as_deref)
            .map_or(&[], |c| &c.ranges)
    }

    /// Whether it clears nothing (or is not worked out).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ranges().is_empty()
    }

    /// Sets every register it names to `undefined` ([`fill_value`]; any
    /// outside `regs` skipped), working the sets of `body` — the function's
    /// own bytecode, holding this op — out first if they are not yet.
    #[inline(always)]
    pub fn clear(&self, regs: &mut [NanBox], body: &[Op]) {
        match self.set.get() {
            Some(Some(c)) => c.clear(regs),
            Some(None) => {}
            None => self.clear_first(regs, body),
        }
    }

    /// [`Self::clear`] of a set not worked out yet (or of an op that clears
    /// nothing).
    #[cold]
    #[inline(never)]
    fn clear_first(&self, regs: &mut [NanBox], body: &[Op]) {
        // (Only from the op's own body: a one-op frame of a compiled body's
        // op handed back is no body to analyze — and a compiled body's
        // copies are worked out before they are made, `ensure`.)
        let me = core::ptr::from_ref(self).cast::<u8>();
        let range = body.as_ptr_range();
        if self.n_regs == 0
            || body.len() < 2
            || !(range.start.cast::<u8>() <= me && me < range.end.cast::<u8>())
        {
            return;
        }
        if let Some(c) = self.work_out(body) {
            c.clear(regs);
        }
    }

    /// [`Self::clear`] when the sets are worked out (a compiled body's
    /// copy, see [`ensure`]); nothing otherwise.
    #[inline]
    pub fn clear_known(&self, regs: &mut [NanBox]) {
        if let Some(Some(c)) = self.set.get() {
            c.clear(regs);
        }
    }

    #[cold]
    #[inline(never)]
    fn work_out(&self, body: &[Op]) -> &Ranges {
        fill(body, self.n_regs as usize, self.n_inputs as usize);
        // (A body not holding this op: none.)
        self.set.get_or_init(|| None)
    }

    /// The set of the set registers of `bits` (one bit per register).
    fn from_bits(bits: &[u64], n_regs: usize) -> Ranges {
        Clears::of(Self::bit_ranges(bits, n_regs))
    }

    /// The half-open ranges of the set registers of `bits`.
    fn bit_ranges(bits: &[u64], n_regs: usize) -> Vec<(Reg, Reg)> {
        let mut out: Vec<(Reg, Reg)> = Vec::new();
        // The first set bit at or after `r`, and the first clear one (both
        // `n_regs` past the end), a word at a time.
        let next = |r: usize, want: bool| {
            let mut w = r / 64;
            let mut word = if want { bits[w] } else { !bits[w] } & (!0u64 << (r % 64));
            loop {
                if word != 0 {
                    return (w * 64 + word.trailing_zeros() as usize).min(n_regs);
                }
                w += 1;
                if w >= bits.len() || w * 64 >= n_regs {
                    return n_regs;
                }
                word = if want { bits[w] } else { !bits[w] };
            }
        };
        let mut r = 0usize;
        while r < n_regs {
            let start = next(r, true);
            if start >= n_regs {
                break;
            }
            r = next(start, false);
            // (`n_regs` fits a `Reg` plus one: the end may be `Reg::MAX + 1`
            // only for a register `Reg::MAX`, which no body names.)
            if let (Ok(a), Ok(b)) = (Reg::try_from(start), Reg::try_from(r)) {
                out.push((a, b));
            }
        }
        out
    }
}

/// Whether bodies get their [`DeadRegs`]: unless `KATAAN_SUSPEND_CLEAR=0`
/// (a suspension then keeps its whole register file, as before). Read once.
fn enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_SUSPEND_CLEAR").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// What a suspension clears a dead register to: `undefined`, or — with
/// `KATAAN_SUSPEND_POISON=1`, a test aid — the TDZ sentinel, which no
/// correct code ever reads from a register it did not write (a read of one
/// throws or shows, where a stray `undefined` might go unnoticed). Read once.
#[must_use]
#[inline]
pub fn fill_value() -> NanBox {
    #[cfg(feature = "std")]
    {
        static POISON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *POISON
            .get_or_init(|| std::env::var_os("KATAAN_SUSPEND_POISON").is_some_and(|v| v == "1"))
        {
            return NanBox::tdz();
        }
    }
    NanBox::undefined()
}

/// The largest `ops × registers` (or `blocks × registers`) table the
/// analysis builds; a larger body clears nothing at its suspensions.
const MAX_BITS: usize = 1 << 25;

/// Whether `op` suspends the frame, and where its resumption continues.
fn resume_pc(op: &Op, pc: usize) -> Option<usize> {
    match op {
        Op::Await { .. }
        | Op::Yield { .. }
        | Op::YieldResume { .. }
        | Op::GeneratorStart { .. } => Some(pc + 1),
        // A `yield*` step runs again on resumption.
        Op::YieldDelegate { .. } => Some(pc),
        _ => None,
    }
}

/// The op's [`DeadRegs`], if it suspends.
fn dead_of(op: &Op) -> Option<&DeadRegs> {
    match op {
        Op::Await { dead, .. }
        | Op::Yield { dead, .. }
        | Op::YieldResume { dead, .. }
        | Op::YieldDelegate { dead, .. }
        | Op::GeneratorStart { dead } => Some(dead),
        _ => None,
    }
}

/// The op's [`DeadRegs`] slot, if it suspends.
fn dead_slot(op: &mut Op) -> Option<&mut DeadRegs> {
    match op {
        Op::Await { dead, .. }
        | Op::Yield { dead, .. }
        | Op::YieldResume { dead, .. }
        | Op::YieldDelegate { dead, .. }
        | Op::GeneratorStart { dead } => Some(dead),
        _ => None,
    }
}

/// The destination of an op whose every normal completion writes it (after
/// reading all its operands): a register live after it is dead before it,
/// unless the op reads it too. Ops whose destination is also an operand
/// (an in-place step), that write it on some paths only, or that are rare
/// are left out: their destination counts as read, which only keeps a
/// register (never clears one wrongly).
fn sure_def(op: &Op) -> Option<Reg> {
    match op {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::Add { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::Compare { dst, .. }
        | Op::Relational { dst, .. }
        | Op::Lt { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::StrEqConst { dst, .. }
        | Op::Not { dst, .. }
        | Op::Neg { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::TypeOf { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::ToKey { dst, .. }
        | Op::ToStr { dst, .. }
        | Op::Step { dst, .. }
        | Op::Concat { dst, .. }
        | Op::NewString { dst, .. }
        | Op::NewStringWtf8 { dst, .. }
        | Op::NewObject { dst }
        | Op::NewArray { dst, .. }
        | Op::NewArrayFrom { dst, .. }
        | Op::NewObjectLit { dst, .. }
        | Op::NewBox { dst }
        | Op::NewRegExp { dst, .. }
        | Op::NewBigInt { dst, .. }
        | Op::TemplateObject { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::TypeofGlobal { dst, .. }
        | Op::LoadFunc { dst, .. }
        | Op::MakeClosure { dst, .. }
        | Op::CellGet { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::GetElem { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::Call { dst, .. }
        | Op::CallValue { dst, .. }
        | Op::CallValueThis { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallWithMethod { dst, .. }
        | Op::CallNative { dst, .. }
        | Op::Construct { dst, .. } => Some(*dst),
        _ => None,
    }
}

/// `op`'s definite writes and its reads (see the module docs).
fn access(op: &Op, defs: &mut Vec<Reg>, uses: &mut Vec<Reg>) {
    defs.clear();
    uses.clear();
    match op {
        // A suspension reads what it yields or awaits; its resumption writes
        // the landed value (and a captured kind) before the next op.
        Op::Await { dst, src, .. } | Op::Yield { dst, src, .. } => {
            uses.push(*src);
            defs.push(*dst);
            return;
        }
        Op::YieldResume { dst, mode, src, .. } => {
            uses.push(*src);
            defs.extend([*dst, *mode]);
            return;
        }
        _ => {}
    }
    let named = core::cell::RefCell::new(core::mem::take(uses));
    crate::bytecode::op_for_each_reg(op, &|r| named.borrow_mut().push(r));
    *uses = named.into_inner();
    if let Some(d) = sure_def(op) {
        // Named once: the destination alone (else an operand too, which
        // stays a use: the uses are added after the kill).
        if uses.iter().filter(|&&r| r == d).count() == 1 {
            uses.retain(|&r| r != d);
        }
        defs.push(d);
    }
}

/// Every op's [`access`], in two flat lists.
struct Accesses {
    /// Per op, its definite writes then its reads (registers of the body
    /// only: one past its file names nothing to track).
    regs: Vec<Reg>,
    /// Per op: where its writes start, where its reads start and end.
    at: Vec<(u32, u32, u32)>,
    /// Per op: its step of the forward pass ([`fwd_kind`]).
    kind: Vec<Fwd>,
}

impl Accesses {
    fn of(ops: &[Op], n_regs: usize) -> Self {
        let mut regs = Vec::with_capacity(ops.len() * 3);
        let mut at = Vec::with_capacity(ops.len());
        let mut kind = Vec::with_capacity(ops.len());
        let (mut d, mut u) = (Vec::new(), Vec::new());
        for op in ops {
            access(op, &mut d, &mut u);
            kind.push(fwd_kind(op, &d, &u));
            let a = regs.len() as u32;
            regs.extend(d.iter().filter(|&&r| (r as usize) < n_regs));
            let b = regs.len() as u32;
            regs.extend(u.iter().filter(|&&r| (r as usize) < n_regs));
            at.push((a, b, regs.len() as u32));
        }
        Accesses { regs, at, kind }
    }

    /// Op `pc`'s definite writes and reads.
    #[inline]
    fn get(&self, pc: usize) -> (&[Reg], &[Reg]) {
        let (a, b, c) = self.at[pc];
        (
            &self.regs[a as usize..b as usize],
            &self.regs[b as usize..c as usize],
        )
    }
}

/// An op's step of the forward pass: which registers may hold a heap
/// reference after it. A register holding only a primitive (a constant, a
/// boolean, a `typeof` name) keeps nothing alive, so it need not be
/// cleared. An op not modelled here may write any register it names.
#[derive(Clone, Copy)]
enum Fwd {
    /// May write any register it names.
    Any,
    /// Writes its definite writes (with whatever).
    Defs,
    /// Writes a primitive to its one definite write.
    Prim,
    /// A `Move`: its write holds what its read did.
    Move,
    /// Writes nothing.
    Reads,
}

/// `op`'s [`Fwd`], given its [`access`].
fn fwd_kind(op: &Op, defs: &[Reg], uses: &[Reg]) -> Fwd {
    let only_def = |d: &Reg| defs == [*d] && !uses.contains(d);
    match op {
        Op::Move { dst, src } if dst != src && only_def(dst) => Fwd::Move,
        Op::LoadConst { dst, value } if value.as_handle().is_none() && only_def(dst) => Fwd::Prim,
        Op::Lt { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::Compare { dst, .. }
        | Op::Relational { dst, .. }
        | Op::TypeOf { dst, .. }
        | Op::TypeofGlobal { dst, .. }
            if only_def(dst) =>
        {
            Fwd::Prim
        }
        Op::Jump { .. }
        | Op::JumpIfFalse { .. }
        | Op::Return { .. }
        | Op::Throw { .. }
        | Op::PopHandler
        | Op::CheckTdz { .. }
        | Op::CheckObject { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::CellSet { .. }
        | Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::SetElem { .. }
        | Op::StoreGlobal { .. } => Fwd::Reads,
        _ if sure_def(op).is_some_and(|d| only_def(&d)) => Fwd::Defs,
        _ => Fwd::Any,
    }
}

/// One op's step of the forward pass on `cur`, every register it may set
/// also set in `any`. `defs` / `uses` hold registers of the body only.
#[inline]
fn forward(kind: Fwd, (defs, uses): (&[Reg], &[Reg]), cur: &mut [u64], any: &mut [u64]) {
    let bit = |r: Reg| (r as usize / 64, 1u64 << (r % 64));
    let mut put = |cur: &mut [u64], r: Reg| {
        let (w, b) = bit(r);
        cur[w] |= b;
        any[w] |= b;
    };
    match kind {
        Fwd::Reads => {}
        Fwd::Prim => {
            for &d in defs {
                let (w, b) = bit(d);
                cur[w] &= !b;
            }
        }
        Fwd::Move => {
            if let (Some(&d), Some(&s)) = (defs.first(), uses.first()) {
                let (sw, sb) = bit(s);
                if cur[sw] & sb != 0 {
                    put(cur, d);
                } else {
                    let (w, b) = bit(d);
                    cur[w] &= !b;
                }
            }
        }
        Fwd::Defs => {
            for &d in defs {
                put(cur, d);
            }
        }
        Fwd::Any => {
            for &r in defs.iter().chain(uses) {
                put(cur, r);
            }
        }
    }
}

/// The ops that end their block, and where control goes after `pc`.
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
        // (A `yield*` step also runs again: its own block, see `analyze`.)
        Op::YieldDelegate { .. } => {
            out.push(pc + 1);
            out.push(pc);
        }
        _ => out.push(pc + 1),
    }
}

/// Fills every suspension op's [`DeadRegs`] in a generator's or an async
/// function's body of `n_regs` registers whose first `n_inputs` (its
/// parameters, captures and `this`) the call fills. Leaves them empty when
/// the body is too large for the analysis; any other body is untouched.
pub(crate) fn annotate(
    ops: &mut [Op],
    n_regs: usize,
    n_inputs: usize,
    is_async: bool,
    is_generator: bool,
) {
    if !(is_async || is_generator) || n_regs == 0 || n_regs > usize::from(Reg::MAX) {
        return;
    }
    if !enabled() {
        return;
    }
    let (Ok(nr), Ok(ni)) = (u32::try_from(n_regs), u32::try_from(n_inputs)) else {
        return;
    };
    for op in ops {
        if let Some(d) = dead_slot(op) {
            *d = DeadRegs {
                n_regs: nr,
                n_inputs: ni,
                set: core::cell::OnceCell::new(),
            };
        }
    }
}

/// Works the [`DeadRegs`] of `body`'s suspension ops out, if they are not
/// yet: what a compiled body does before it copies the bytecode.
pub fn ensure(body: &[Op]) {
    if let Some(d) = body
        .iter()
        .filter_map(dead_of)
        .find(|d| d.n_regs != 0 && d.set.get().is_none())
    {
        fill(body, d.n_regs as usize, d.n_inputs as usize);
    }
}

/// Widens the [`DeadRegs`] of the suspension ops of a compiled body's copy
/// of a generator's or async function's bytecode — `ops`, over `n_regs`
/// registers: the function's own `base` (whose sets [`ensure`] worked out
/// before the copy) and above them the sub-window the compiled tier's
/// inlined calls run in (`crate::jit::inline`) — to the sub-window's
/// registers that may hold a heap reference.
///
/// The whole sub-window is dead at every suspension: no callee that
/// suspends is inlined (an async or generator body never is), so every
/// suspension op of the copy is the function's own, outside any inlined
/// activation; and an inlined activation reads none of its registers before
/// writing it (its window starts as a call's does, its scratch registers
/// are written before they are read, within the site), so no value from
/// before a suspension is read after it. Of those, only a register some op
/// of the copy may write a heap reference to needs clearing (a register
/// only ever written a primitive keeps nothing alive): `fwd_kind`, taken
/// flow-insensitively (a body's suspension may follow any of its ops, and a
/// compiled generator's register file — kept at the body's size between
/// resumptions, `nbvm::gen_fast` — may have come from any earlier run).
///
/// Ops not annotated (`KATAAN_SUSPEND_CLEAR=0`) are left as they are.
pub fn widen(ops: &mut [Op], base: usize, n_regs: usize) {
    if n_regs <= base || n_regs > usize::from(Reg::MAX) {
        return;
    }
    let Ok(nr) = u32::try_from(n_regs) else {
        return;
    };
    let mut bits = vec![0u64; n_regs.div_ceil(64)];
    let (mut d, mut u) = (Vec::new(), Vec::new());
    for op in ops.iter() {
        access(op, &mut d, &mut u);
        let written: &[Reg] = match fwd_kind(op, &d, &u) {
            Fwd::Reads | Fwd::Prim => &[],
            Fwd::Move | Fwd::Defs => &d,
            Fwd::Any => {
                d.extend_from_slice(&u);
                &d
            }
        };
        for &r in written {
            if (r as usize) >= base {
                set(&mut bits, r, n_regs);
            }
        }
    }
    let window = DeadRegs::bit_ranges(&bits, n_regs);
    if window.is_empty() {
        return;
    }
    for op in ops.iter_mut() {
        let Some(dead) = dead_slot(op) else {
            continue;
        };
        if dead.n_regs == 0 {
            continue;
        }
        let mut rs: Vec<(Reg, Reg)> = dead.ranges().to_vec();
        rs.extend_from_slice(&window);
        *dead = DeadRegs {
            n_regs: nr,
            n_inputs: dead.n_inputs,
            set: core::cell::OnceCell::from(Clears::of(rs)),
        };
    }
}

/// Works out and stores the [`DeadRegs`] of every suspension op of `body`
/// (none when it is too large for the analysis).
fn fill(body: &[Op], n_regs: usize, n_inputs: usize) {
    let n = body.len();
    let sites: Vec<(usize, usize)> = body
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| resume_pc(op, pc).map(|r| (pc, r)))
        .collect();
    let words = n_regs.div_ceil(64);
    let dead = if n.saturating_mul(words).saturating_mul(64) > MAX_BITS {
        None
    } else {
        analyze(body, n_regs, n_inputs, &sites)
    };
    for (i, &(pc, _)) in sites.iter().enumerate() {
        if let Some(d) = dead_of(&body[pc]) {
            let _ = d
                .set
                .set(dead.as_ref().and_then(|v| v.get(i).cloned().flatten()));
        }
    }
}

/// A bitset row helper: `a |= b`.
#[inline]
fn or_into(a: &mut [u64], b: &[u64]) -> bool {
    let mut changed = false;
    for (x, y) in a.iter_mut().zip(b) {
        let v = *x | *y;
        changed |= v != *x;
        *x = v;
    }
    changed
}

#[inline]
fn set(bits: &mut [u64], r: Reg, n_regs: usize) {
    if (r as usize) < n_regs {
        bits[r as usize / 64] |= 1u64 << (r % 64);
    }
}

#[inline]
fn unset(bits: &mut [u64], r: Reg, n_regs: usize) {
    if (r as usize) < n_regs {
        bits[r as usize / 64] &= !(1u64 << (r % 64));
    }
}

/// The analysis proper: per site of `sites` (`(pc, resumption pc)`), its
/// clear set.
fn analyze(
    ops: &[Op],
    n_regs: usize,
    n_inputs: usize,
    sites: &[(usize, usize)],
) -> Option<Vec<Ranges>> {
    let n = ops.len();
    let words = n_regs.div_ceil(64);
    // --- blocks ---------------------------------------------------------
    let mut leader = vec![false; n + 1];
    leader[0] = true;
    let mut catches: Vec<usize> = Vec::new();
    let mut succ = Vec::with_capacity(2);
    for (pc, op) in ops.iter().enumerate() {
        successors(op, pc, &mut succ);
        let falls = succ.len() == 1 && succ[0] == pc + 1;
        if !falls {
            leader[pc + 1] = true;
            for &t in &succ {
                if t <= n {
                    leader[t] = true;
                }
            }
        }
        // (A suspension ends its block: its resumption's live-in is the
        // next block's; a `yield*` step is its own block.)
        if matches!(op, Op::YieldDelegate { .. }) {
            leader[pc] = true;
        }
        if resume_pc(op, pc).is_some() {
            leader[pc + 1] = true;
        }
        if let Op::PushHandler { target, .. } = op
            && *target <= n
        {
            leader[*target] = true;
            catches.push(*target);
        }
    }
    let starts: Vec<usize> = (0..n).filter(|&pc| leader[pc]).collect();
    let nb = starts.len();
    if nb.saturating_mul(words).saturating_mul(64 * 4) > MAX_BITS {
        return None;
    }
    let mut block_of = vec![0usize; n];
    for (b, &s) in starts.iter().enumerate() {
        let e = starts.get(b + 1).copied().unwrap_or(n);
        for slot in &mut block_of[s..e] {
            *slot = b;
        }
    }
    let end_of = |b: usize| starts.get(b + 1).copied().unwrap_or(n);
    // Per block: its successor blocks (`usize::MAX`: off the end).
    let mut bsucc: Vec<Vec<usize>> = Vec::with_capacity(nb);
    for b in 0..nb {
        let last = end_of(b) - 1;
        successors(&ops[last], last, &mut succ);
        bsucc.push(
            succ.iter()
                .map(|&t| if t < n { block_of[t] } else { usize::MAX })
                .collect(),
        );
    }
    // --- per-op access, per-block gen / kill -----------------------------
    let acc = Accesses::of(ops, n_regs);
    let mut gen_b = vec![0u64; nb * words];
    let mut kill_b = vec![0u64; nb * words];
    for b in 0..nb {
        let (g, k) = (
            &mut gen_b[b * words..(b + 1) * words],
            &mut kill_b[b * words..(b + 1) * words],
        );
        for pc in (starts[b]..end_of(b)).rev() {
            let (d, u) = acc.get(pc);
            for &r in d {
                unset(g, r, n_regs);
                set(k, r, n_regs);
            }
            for &r in u {
                set(g, r, n_regs);
            }
        }
    }
    // --- backward liveness, the catch entries' live-in everywhere --------
    let mut live_in = vec![0u64; nb * words];
    let mut live_out = vec![0u64; nb * words];
    let mut catch_live = vec![0u64; words];
    let mut tmp = vec![0u64; words];
    loop {
        loop {
            let mut changed = false;
            for b in (0..nb).rev() {
                tmp.fill(0);
                for &s in &bsucc[b] {
                    if s != usize::MAX {
                        or_into(&mut tmp, &live_in[s * words..(s + 1) * words]);
                    }
                }
                live_out[b * words..(b + 1) * words].copy_from_slice(&tmp);
                for w in 0..words {
                    tmp[w] =
                        gen_b[b * words + w] | (tmp[w] & !kill_b[b * words + w]) | catch_live[w];
                }
                if or_into(&mut live_in[b * words..(b + 1) * words], &tmp) {
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut grew = false;
        for &t in &catches {
            if t < n {
                let b = block_of[t];
                let row: Vec<u64> = live_in[b * words..(b + 1) * words].to_vec();
                grew |= or_into(&mut catch_live, &row);
            }
        }
        if !grew {
            break;
        }
    }
    // The live-in of `pc` (inside its block): from the block's live-out,
    // back through its ops.
    let live_at = |pc: usize, out: &mut Vec<u64>| {
        out.clear();
        if pc >= n {
            out.extend_from_slice(&catch_live);
            return;
        }
        let b = block_of[pc];
        // (A resumption starts its block: its live-in is the block's.)
        if starts[b] == pc {
            out.extend_from_slice(&live_in[b * words..(b + 1) * words]);
            return;
        }
        out.extend_from_slice(&live_out[b * words..(b + 1) * words]);
        for q in (pc..end_of(b)).rev() {
            let (d, u) = acc.get(q);
            for &r in d {
                unset(out, r, n_regs);
            }
            for &r in u {
                set(out, r, n_regs);
            }
            or_into(out, &catch_live);
        }
    };
    // Per site: the registers dead at its resumption.
    let mut site_dead: Vec<Vec<u64>> = Vec::with_capacity(sites.len());
    let mut buf = Vec::with_capacity(words);
    let this_reg = n_inputs.checked_sub(1).filter(|&t| t < n_regs);
    for &(_, r) in sites {
        live_at(r, &mut buf);
        let mut dead: Vec<u64> = buf.iter().map(|w| !w).collect();
        if !n_regs.is_multiple_of(64)
            && let Some(last) = dead.last_mut()
        {
            *last &= (1u64 << (n_regs % 64)) - 1;
        }
        if let Some(t) = this_reg {
            dead[t / 64] &= !(1u64 << (t % 64));
        }
        site_dead.push(dead);
    }
    let mut site_at = vec![usize::MAX; n];
    for (i, &(pc, _)) in sites.iter().enumerate() {
        site_at[pc] = i;
    }
    // --- forward: the registers that may hold a heap reference ----
    // At entry the call's inputs; at a catch entry whatever may hold one
    // anywhere (a throw comes from some op of the body).
    // (A worklist: a block runs again only once its entry grew.)
    let mut may_in = vec![0u64; nb * words];
    let mut dirty = vec![false; nb];
    for r in 0..n_inputs.min(n_regs) {
        may_in[r / 64] |= 1u64 << (r % 64);
    }
    dirty[0] = true;
    let mut anywhere = vec![0u64; words];
    let mut clears: Vec<Vec<u64>> = vec![vec![0u64; words]; sites.len()];
    let mut cur = vec![0u64; words];
    let mut first = true;
    // (A block reached with nothing to carry still runs once.)
    let mut visited = vec![false; nb];
    visited[0] = true;
    loop {
        let mut changed = false;
        for &t in &catches {
            if t < n {
                let b = block_of[t];
                if or_into(&mut may_in[b * words..(b + 1) * words], &anywhere) || first {
                    dirty[b] = true;
                    changed = true;
                }
            }
        }
        first = false;
        for b in 0..nb {
            if !core::mem::take(&mut dirty[b]) {
                continue;
            }
            changed = true;
            cur.copy_from_slice(&may_in[b * words..(b + 1) * words]);
            // (Every state of the block is within its entry's and what its
            // ops set: `forward` sets those in `anywhere` too.)
            or_into(&mut anywhere, &cur);
            #[allow(clippy::needless_range_loop)] // (the op and its access, same index)
            for pc in starts[b]..end_of(b) {
                forward(acc.kind[pc], acc.get(pc), &mut cur, &mut anywhere);
                if let Some(i) = site_at.get(pc).copied().filter(|&i| i != usize::MAX) {
                    // What it clears: what may hold a heap reference and is dead.
                    for w in 0..words {
                        clears[i][w] |= cur[w] & site_dead[i][w];
                        cur[w] &= !site_dead[i][w];
                    }
                    // What the resumption lands is written again.
                    match &ops[pc] {
                        Op::Await { dst, .. } | Op::Yield { dst, .. } => {
                            set(&mut cur, *dst, n_regs);
                            set(&mut anywhere, *dst, n_regs);
                        }
                        Op::YieldResume { dst, mode, .. } | Op::YieldDelegate { dst, mode, .. } => {
                            for r in [*dst, *mode] {
                                set(&mut cur, r, n_regs);
                                set(&mut anywhere, r, n_regs);
                            }
                        }
                        _ => {}
                    }
                }
            }
            for &s in &bsucc[b] {
                if s != usize::MAX
                    && (or_into(&mut may_in[s * words..(s + 1) * words], &cur) || !visited[s])
                {
                    visited[s] = true;
                    dirty[s] = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    Some(
        clears
            .iter()
            .map(|c| DeadRegs::from_bits(c, n_regs))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A straight-line async body: the call's argument temporaries are
    /// dead at the `await`, the local read after it is not, nor `this`.
    #[test]
    fn dead_arguments_cleared_live_local_kept() {
        // r0 = this (no params), r1 local, r2..r4 temporaries, r5 awaited.
        let mut ops = alloc::vec![
            Op::LoadConst {
                dst: 1,
                value: NanBox::number(1.0)
            },
            Op::NewObject { dst: 2 },
            Op::LoadConst {
                dst: 3,
                value: NanBox::number(2.0)
            },
            Op::CallValue {
                dst: 4,
                callee: 3,
                args: alloc::vec![2],
                name: None
            },
            Op::Await {
                dst: 5,
                src: 4,
                dead: DeadRegs::default()
            },
            Op::Add { dst: 6, a: 1, b: 5 },
            Op::Return { src: 6 },
        ];
        annotate(&mut ops, 7, 1, true, false);
        ensure(&ops);
        let Op::Await { dead, .. } = &ops[4] else {
            unreachable!()
        };
        // (`r3` holds a number: nothing to free.)
        assert_eq!(dead.ranges(), &[(2, 3), (4, 5)]);
    }

    /// A register a catch block reads stays, wherever the suspension is.
    /// (`r1` is read only by the handler.)
    #[test]
    fn handler_reads_stay_live() {
        let mut ops = alloc::vec![
            Op::NewObject { dst: 1 },
            Op::PushHandler { target: 5, reg: 3 },
            Op::Await {
                dst: 2,
                src: 1,
                dead: DeadRegs::default()
            },
            Op::PopHandler,
            Op::Return { src: 2 },
            Op::Return { src: 1 },
        ];
        annotate(&mut ops, 4, 1, true, false);
        ensure(&ops);
        let Op::Await { dead, .. } = &ops[2] else {
            unreachable!()
        };
        // (The catch register is written by the throw: dead here.)
        assert_eq!(dead.ranges(), &[(3, 4)]);
    }

    /// A generator's start clears a dead parameter and a prologue
    /// temporary; a parameter read after it and `this` stay.
    #[test]
    fn generator_start_clears_dead_inputs() {
        // r0, r1 parameters, r2 `this`, r3 a prologue temporary.
        let mut ops = alloc::vec![
            Op::NewObject { dst: 3 },
            Op::Move { dst: 4, src: 3 },
            Op::GeneratorStart {
                dead: DeadRegs::default()
            },
            Op::Yield {
                dst: 5,
                src: 1,
                dead: DeadRegs::default()
            },
            Op::Return { src: 5 },
        ];
        annotate(&mut ops, 6, 3, false, true);
        ensure(&ops);
        let Op::GeneratorStart { dead } = &ops[2] else {
            unreachable!()
        };
        // (`r0` is never read; `r4` holds what `r3` does.)
        assert_eq!(dead.ranges(), &[(0, 1), (3, 5)]);
        let Op::Yield { dead, .. } = &ops[3] else {
            unreachable!()
        };
        // (The parameter it yields is dead after it.)
        assert_eq!(dead.ranges(), &[(1, 2)]);
    }

    /// A set's short runs are cleared register by register, its long runs
    /// filled; registers past the file are skipped.
    #[test]
    fn clears_short_and_long_runs() {
        let set =
            Clears::of(alloc::vec![(1, 3), (5, 5 + LONG_RUN as Reg), (40, 41)]).expect("a set");
        assert_eq!(&*set.short, &[1, 2, 40]);
        assert_eq!(&*set.long, &[(5, 5 + LONG_RUN as Reg)]);
        let mut regs = alloc::vec![NanBox::number(7.0); 30];
        set.clear(&mut regs);
        let fill = fill_value();
        for (r, v) in regs.iter().enumerate() {
            let cleared = (1..3).contains(&r) || (5..5 + LONG_RUN).contains(&r);
            assert_eq!(v.to_bits() == fill.to_bits(), cleared, "register {r}");
        }
        assert!(Clears::of(Vec::new()).is_none());
    }

    /// A compiled copy's sub-window (registers from `base` up): the ones an
    /// op may write a heap reference to join every suspension's set; one
    /// only ever written a primitive does not.
    #[test]
    fn widen_adds_the_inlined_sub_window() {
        // Own registers r0..r3 (r0 `this`); the sub-window r3..r6.
        let mut ops = alloc::vec![
            Op::NewObject { dst: 1 },
            Op::LoadConst {
                dst: 3,
                value: NanBox::number(1.0)
            },
            Op::NewArray { dst: 4, len: 0 },
            Op::Move { dst: 5, src: 4 },
            Op::Await {
                dst: 2,
                src: 1,
                dead: DeadRegs::default()
            },
            Op::Return { src: 2 },
        ];
        annotate(&mut ops, 3, 1, true, false);
        ensure(&ops);
        let Op::Await { dead, .. } = &ops[4] else {
            unreachable!()
        };
        assert_eq!(dead.ranges(), &[(1, 2)]);
        widen(&mut ops, 3, 6);
        let Op::Await { dead, .. } = &ops[4] else {
            unreachable!()
        };
        assert_eq!(dead.ranges(), &[(1, 2), (4, 6)]);
    }

    /// A set is worked out only from the body holding its op: a one-op
    /// frame of a copied op clears nothing.
    #[test]
    fn a_foreign_body_works_nothing_out() {
        let mut ops = alloc::vec![
            Op::NewObject { dst: 1 },
            Op::Await {
                dst: 2,
                src: 1,
                dead: DeadRegs::default()
            },
            Op::Return { src: 1 },
        ];
        annotate(&mut ops, 3, 1, true, false);
        let one = [ops[1].clone()];
        let mut regs = alloc::vec![NanBox::number(7.0); 3];
        let Op::Await { dead, .. } = &one[0] else {
            unreachable!()
        };
        dead.clear(&mut regs, &one);
        dead.clear(&mut regs, &ops);
        assert!(
            regs.iter()
                .all(|v| v.to_bits() == NanBox::number(7.0).to_bits())
        );
        assert!(dead.set.get().is_none());
    }

    /// A loop: a value carried around the back-edge stays live; the
    /// iteration's temporary is cleared at the `await`.
    #[test]
    fn loop_carried_value_stays() {
        let mut ops = alloc::vec![
            Op::LoadConst {
                dst: 1,
                value: NanBox::number(0.0)
            },
            // loop head (1)
            Op::NewObject { dst: 2 },
            Op::Await {
                dst: 3,
                src: 2,
                dead: DeadRegs::default()
            },
            Op::Add { dst: 1, a: 1, b: 3 },
            Op::JumpIfFalse { cond: 1, target: 6 },
            Op::Jump { target: 1 },
            Op::Return { src: 1 },
        ];
        annotate(&mut ops, 4, 1, true, false);
        ensure(&ops);
        let Op::Await { dead, .. } = &ops[2] else {
            unreachable!()
        };
        assert_eq!(dead.ranges(), &[(2, 3)]);
    }
}
