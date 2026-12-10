//! The registers a suspended generator or async frame no longer needs.
//!
//! A frame suspended at an `await`, a `yield` or a `yield*` step keeps its
//! whole register file until it resumes — the dead temporaries among it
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
//! (both backends) and the x86-64 body's in-line suspension — after
//! taking what the op yields or awaits.
//!
//! **Soundness** is a backward register liveness over the body (computed
//! here, [`annotate`]), which may only over-approximate what is live:
//!
//! - an op's *uses* are every register it names (through
//!   [`crate::bytecode::op_for_each_reg`], the verifier's own enumeration),
//!   but for the destination of the ops listed in [`sure_def`] — ops whose
//!   every normal completion writes it last;
//! - the control flow is the body's: `Jump` and `JumpIfFalse` targets, the
//!   fall-through of every other op but a `Return` or a throw, and a
//!   suspension's resumption (`pc + 1`, or the `yield*` step itself, which
//!   runs again); every handler's catch entry is live *everywhere* (its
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
//! **Cost.** A register is cleared only where it may hold a heap reference
//! written since the frame was entered or last suspended (a forward pass: a
//! constant, a boolean or a `typeof` name holds none, a `Move` copies the
//! fact, a suspension's clears remove what they cleared), so straight-line
//! code clears each temporary once, and a loop's suspension the temporaries
//! of one iteration. The sets are stored as ranges. A body too large for the
//! analysis ([`MAX_BITS`]) clears nothing; `KATAAN_SUSPEND_CLEAR=0` turns the
//! clearing off.

use super::{Op, Reg};
use crate::nanbox::NanBox;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

/// The registers a suspension clears, as half-open ranges `[start, end)`
/// (empty: none — the default, which every op starts with, and an artifact's
/// op until it is annotated again).
#[derive(Clone, Debug, Default)]
pub struct DeadRegs(Option<Rc<[(Reg, Reg)]>>);

impl DeadRegs {
    /// The ranges.
    #[must_use]
    pub fn ranges(&self) -> &[(Reg, Reg)] {
        self.0.as_deref().unwrap_or(&[])
    }

    /// How many registers it clears.
    #[must_use]
    pub fn count(&self) -> usize {
        self.ranges()
            .iter()
            .map(|&(a, b)| usize::from(b.saturating_sub(a)))
            .sum()
    }

    /// Whether it clears nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// Sets every register it names to `undefined` ([`fill_value`]; any
    /// outside `regs` skipped).
    #[inline]
    pub fn clear(&self, regs: &mut [NanBox]) {
        if let Some(rs) = &self.0 {
            clear_ranges(rs, regs);
        }
    }

    /// The ranges of the set registers of `bits` (one bit per register).
    fn from_bits(bits: &[u64], n_regs: usize) -> Self {
        let mut out: Vec<(Reg, Reg)> = Vec::new();
        let mut r = 0usize;
        while r < n_regs {
            if bits[r / 64] & (1u64 << (r % 64)) == 0 {
                r += 1;
                continue;
            }
            let start = r;
            while r < n_regs && bits[r / 64] & (1u64 << (r % 64)) != 0 {
                r += 1;
            }
            // (`n_regs` fits a `Reg` plus one: the end may be `Reg::MAX + 1`
            // only for a register `Reg::MAX`, which no body names.)
            if let (Ok(a), Ok(b)) = (Reg::try_from(start), Reg::try_from(r)) {
                out.push((a, b));
            }
        }
        if out.is_empty() {
            DeadRegs(None)
        } else {
            DeadRegs(Some(out.into()))
        }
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

/// [`DeadRegs::clear`]'s work, kept out of line (out of the interpreter's
/// dispatch loop).
#[inline(never)]
fn clear_ranges(rs: &[(Reg, Reg)], regs: &mut [NanBox]) {
    let v = fill_value();
    for &(a, b) in rs {
        let end = (b as usize).min(regs.len());
        if let Some(s) = regs.get_mut(a as usize..end) {
            s.fill(v);
        }
    }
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
        Op::Await { .. } | Op::Yield { .. } | Op::YieldResume { .. } => Some(pc + 1),
        // A `yield*` step runs again on resumption.
        Op::YieldDelegate { .. } => Some(pc),
        _ => None,
    }
}

/// The op's [`DeadRegs`] slot, if it suspends.
fn dead_slot(op: &mut Op) -> Option<&mut DeadRegs> {
    match op {
        Op::Await { dead, .. }
        | Op::Yield { dead, .. }
        | Op::YieldResume { dead, .. }
        | Op::YieldDelegate { dead, .. } => Some(dead),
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

/// One op's step of the forward pass: which registers may hold a heap
/// reference after it. A register holding only a primitive (a constant, a
/// boolean, a `typeof` name) keeps nothing alive, so it need not be
/// cleared. An op not modelled here may write any register it names.
fn forward(op: &Op, (defs, uses): &(Vec<Reg>, Vec<Reg>), cur: &mut [u64], n_regs: usize) {
    let get = |cur: &[u64], r: Reg| {
        (r as usize) < n_regs && cur[r as usize / 64] & (1u64 << (r % 64)) != 0
    };
    match op {
        Op::Move { dst, src } => {
            if get(cur, *src) {
                set(cur, *dst, n_regs);
            } else {
                unset(cur, *dst, n_regs);
            }
        }
        Op::LoadConst { dst, value } if value.as_handle().is_none() => unset(cur, *dst, n_regs),
        Op::Lt { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Not { dst, .. }
        | Op::Compare { dst, .. }
        | Op::Relational { dst, .. }
        | Op::TypeOf { dst, .. }
        | Op::TypeofGlobal { dst, .. }
            if defs.contains(dst) && !uses.contains(dst) =>
        {
            unset(cur, *dst, n_regs);
        }
        // Reads only.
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
        | Op::StoreGlobal { .. } => {}
        _ if sure_def(op).is_some_and(|d| defs.contains(&d) && !uses.contains(&d)) => {
            for &d in defs {
                set(cur, d, n_regs);
            }
        }
        _ => {
            for &r in defs.iter().chain(uses) {
                set(cur, r, n_regs);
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
        // (A `yield*` step also runs again: its own block, see `annotate`.)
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
    let n = ops.len();
    let sites: Vec<(usize, usize)> = ops
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| resume_pc(op, pc).map(|r| (pc, r)))
        .collect();
    if sites.is_empty() {
        return;
    }
    let words = n_regs.div_ceil(64);
    if n.saturating_mul(words).saturating_mul(64) > MAX_BITS {
        return;
    }
    let Some(dead) = analyze(ops, n_regs, n_inputs, &sites) else {
        return;
    };
    for ((pc, _), d) in sites.iter().zip(dead) {
        if let Some(slot) = dead_slot(&mut ops[*pc]) {
            *slot = d;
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
) -> Option<Vec<DeadRegs>> {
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
        if matches!(op, Op::YieldDelegate { .. }) {
            leader[pc] = true;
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
    let mut acc: Vec<(Vec<Reg>, Vec<Reg>)> = Vec::with_capacity(n);
    for op in ops {
        let (mut d, mut u) = (Vec::new(), Vec::new());
        access(op, &mut d, &mut u);
        acc.push((d, u));
    }
    let mut gen_b = vec![0u64; nb * words];
    let mut kill_b = vec![0u64; nb * words];
    for b in 0..nb {
        let (g, k) = (
            &mut gen_b[b * words..(b + 1) * words],
            &mut kill_b[b * words..(b + 1) * words],
        );
        for pc in (starts[b]..end_of(b)).rev() {
            let (d, u) = &acc[pc];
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
        out.extend_from_slice(&live_out[b * words..(b + 1) * words]);
        for q in (pc..end_of(b)).rev() {
            let (d, u) = &acc[q];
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
    let site_at: alloc::collections::BTreeMap<usize, usize> = sites
        .iter()
        .enumerate()
        .map(|(i, &(pc, _))| (pc, i))
        .collect();
    // --- forward: the registers that may hold a heap reference ----
    // At entry the call's inputs; at a catch entry whatever may hold one
    // anywhere (a throw comes from some op of the body).
    let mut may_in = vec![0u64; nb * words];
    let mut seen = vec![false; nb];
    for r in 0..n_inputs.min(n_regs) {
        may_in[r / 64] |= 1u64 << (r % 64);
    }
    seen[0] = true;
    let mut anywhere = vec![0u64; words];
    let mut clears: Vec<Vec<u64>> = vec![vec![0u64; words]; sites.len()];
    let mut cur = vec![0u64; words];
    loop {
        let mut changed = false;
        for &t in &catches {
            if t < n {
                let b = block_of[t];
                if !seen[b] {
                    seen[b] = true;
                    changed = true;
                }
                changed |= or_into(&mut may_in[b * words..(b + 1) * words], &anywhere);
            }
        }
        for b in 0..nb {
            if !seen[b] {
                continue;
            }
            cur.copy_from_slice(&may_in[b * words..(b + 1) * words]);
            for pc in starts[b]..end_of(b) {
                forward(&ops[pc], &acc[pc], &mut cur, n_regs);
                if let Some(&i) = site_at.get(&pc) {
                    or_into(&mut anywhere, &cur);
                    // What it clears: what may hold a heap reference and is dead.
                    for w in 0..words {
                        clears[i][w] |= cur[w] & site_dead[i][w];
                        cur[w] &= !site_dead[i][w];
                    }
                    // What the resumption lands is written again.
                    match &ops[pc] {
                        Op::Await { dst, .. } | Op::Yield { dst, .. } => {
                            set(&mut cur, *dst, n_regs);
                        }
                        Op::YieldResume { dst, mode, .. } | Op::YieldDelegate { dst, mode, .. } => {
                            set(&mut cur, *dst, n_regs);
                            set(&mut cur, *mode, n_regs);
                        }
                        _ => {}
                    }
                }
                or_into(&mut anywhere, &cur);
            }
            for &s in &bsucc[b] {
                if s != usize::MAX {
                    if !seen[s] {
                        seen[s] = true;
                        changed = true;
                    }
                    changed |= or_into(&mut may_in[s * words..(s + 1) * words], &cur);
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
        let Op::Await { dead, .. } = &ops[2] else {
            unreachable!()
        };
        // (The catch register is written by the throw: dead here.)
        assert_eq!(dead.ranges(), &[(3, 4)]);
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
        let Op::Await { dead, .. } = &ops[2] else {
            unreachable!()
        };
        assert_eq!(dead.ranges(), &[(2, 3)]);
    }
}
