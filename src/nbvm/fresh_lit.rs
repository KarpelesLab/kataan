//! A compile-time bytecode pass over **fresh literals** and dead register
//! writes (`ROADMAP.md` §2.1).
//!
//! An object or array literal nothing else has seen yet is plain data: until
//! its register reaches an op that can pass it on, no code can change it or
//! tell when it was made. So, within a basic block:
//!
//! * a read of a key the literal has (`o.a`, `a[1]` by a constant in range,
//!   `a.length`) is the value the literal was built from, while that value's
//!   register still holds it: the read becomes a `Move` (or a `LoadConst`);
//! * when that leaves the literal unread, its allocation goes: it is deleted
//!   if nothing reads its register later, and otherwise, when only the arm of
//!   the `if` ending the block reads it, moved into that arm.
//!
//! Then, in a function with a loop or a rewritten literal, any `LoadConst` or
//! `Move` whose register is dead goes (a script's completion-value writes that
//! a later statement overwrites, the constants those reads named), and the
//! stream is closed up over them.
//!
//! Moving and deleting ops keeps every other op's meaning: only `Jump`,
//! `JumpIfFalse` and `PushHandler` name a pc, the pass renumbers the first two,
//! and it leaves any function with a handler alone (any op could throw to it,
//! which makes "dead" and "unread" more than a question of the stream's order).
//! Nor does it touch code whose registers are read other than by naming them
//! or that keeps them across a suspension: generators, async functions, class
//! constructors, a mapped `arguments` object, direct `eval`.
//!
//! Its cost grows with the function's size and nothing else: one liveness of
//! the rewritten stream settles every block's literals, and the liveness sets
//! are per basic block over the registers live across blocks only, with a
//! budget past which a register counts as live everywhere. (A per-op liveness
//! made it `ops × registers`; skipping the functions over a cap on that made
//! a function just under it the costliest thing a startup compiled.)

use super::{FnProto, Op, Reg};
use crate::nanbox::NanBox;
use alloc::vec;
use alloc::vec::Vec;

/// How many `blocks × registers` bits the liveness analysis keeps. A function
/// with more registers live across its blocks than that allows has the rest
/// taken as live everywhere (their writes stay): a round of the analysis costs
/// at most that many bits besides a visit of each op, and a large function
/// loses precision, not the pass.
const LIVENESS_BITS: usize = 1 << 22;

/// How many rounds of dead-write removal a function gets (each round can
/// expose the writes that only fed the last round's in another block).
const DEAD_WRITE_ROUNDS: usize = 4;

/// Runs the pass over freshly compiled functions.
pub(super) fn optimize(protos: &mut [FnProto]) {
    for p in protos {
        optimize_one(p);
    }
}

fn optimize_one(p: &mut FnProto) {
    if p.is_async || p.is_generator || p.class_ctor || p.derived || p.ops.is_empty() {
        return;
    }
    if p.ops.iter().any(|o| {
        matches!(
            o,
            Op::PushHandler { .. } | Op::DirectEval { .. } | Op::MakeArguments { .. }
        )
    }) {
        return;
    }
    let has_loop = p.ops.iter().enumerate().any(|(pc, o)| match o {
        Op::Jump { target } | Op::JumpIfFalse { target, .. } => *target <= pc,
        _ => false,
    });
    let is_lit = |o: &Op| matches!(o, Op::NewObjectLit { .. } | Op::NewArrayFrom { .. });
    let has_lit = p.ops.iter().any(is_lit);
    if !has_loop && !has_lit {
        return;
    }
    let mut changed = false;
    if has_lit {
        let leaders = leaders_of(&p.ops);
        // First every block's reads are rewritten, then one liveness of the
        // rewritten stream settles every block's literals (see `settle` for
        // why the deletions and moves of one block leave it sound for the
        // others).
        let mut scan = Scan::new(p.n_regs);
        let mut pending: Vec<((usize, usize), Vec<Lit>)> = Vec::new();
        let mut start = 0;
        while start < p.ops.len() {
            let end = block_end(&p.ops, &leaders, start);
            if p.ops[start..=end].iter().any(is_lit) {
                let lits = scan.block(p, &mut changed, (start, end));
                if lits.iter().any(|l| !l.escaped && !l.overwritten) {
                    pending.push(((start, end), lits));
                }
            }
            start = end + 1;
        }
        if !pending.is_empty() {
            let live = Liveness::of(&p.ops, p.n_regs);
            let mut nops = vec![false; p.ops.len()];
            for (block, lits) in pending {
                changed |= settle(p, &leaders, &live, &mut nops, block, &lits);
            }
            if nops.iter().any(|&n| n) {
                remove(&mut p.ops, &mut p.positions, &mut p.msg_hints, &nops);
            }
        }
    }
    if changed || has_loop {
        drop_dead_writes(p);
    }
}

/// The pcs a branch can reach.
fn leaders_of(ops: &[Op]) -> Vec<bool> {
    let mut l = vec![false; ops.len() + 1];
    for op in ops {
        if let Op::Jump { target } | Op::JumpIfFalse { target, .. } = op
            && let Some(x) = l.get_mut(*target)
        {
            *x = true;
        }
    }
    l
}

/// Whether control never simply falls through `op`.
fn ends_block(op: &Op) -> bool {
    matches!(
        op,
        Op::Jump { .. }
            | Op::JumpIfFalse { .. }
            | Op::Return { .. }
            | Op::Throw { .. }
            | Op::ThrowTypeError { .. }
            | Op::ThrowReferenceError { .. }
    )
}

/// The last pc of the basic block starting at `start`.
fn block_end(ops: &[Op], leaders: &[bool], start: usize) -> usize {
    let mut e = start;
    while e + 1 < ops.len() && !ends_block(&ops[e]) && !leaders[e + 1] {
        e += 1;
    }
    e
}

/// `op`'s successors.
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

/// How an op touches a register.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Acc {
    /// It reads it.
    Use,
    /// It surely writes it (the value before the op is dead).
    Def,
    /// It may write it: the value before may survive the op.
    MaybeDef,
}

/// Calls `f` with each register `op` touches and how. An op not modelled here
/// counts as reading and maybe writing every register it names (the liveness
/// analysis must not take a maybe-write as a write). A register can come more
/// than once.
fn access(op: &Op, f: &mut dyn FnMut(Reg, Acc)) {
    use Acc::{Def, Use};
    match op {
        Op::LoadConst { dst, .. } | Op::LoadGlobal { dst, .. } => f(*dst, Def),
        Op::Move { dst, src }
        | Op::ToNumeric { dst, src }
        | Op::Step { dst, src, .. }
        | Op::Neg { dst, a: src }
        | Op::BitNot { dst, a: src }
        | Op::Not { dst, a: src }
        | Op::GetProp { dst, obj: src, .. }
        | Op::ArrayLen { dst, arr: src } => {
            f(*src, Use);
            f(*dst, Def);
        }
        Op::Add { dst, a: x, b }
        | Op::AddValue { dst, a: x, b }
        | Op::Sub { dst, a: x, b }
        | Op::Mul { dst, a: x, b }
        | Op::Div { dst, a: x, b }
        | Op::Mod { dst, a: x, b }
        | Op::Lt { dst, a: x, b }
        | Op::StrictEq { dst, a: x, b }
        | Op::ValueBin { dst, a: x, b, .. }
        | Op::Compare { dst, a: x, b, .. }
        | Op::GetKey {
            dst,
            obj: x,
            key: b,
        } => {
            f(*x, Use);
            f(*b, Use);
            f(*dst, Def);
        }
        Op::NewString { dst, .. }
        | Op::NewArray { dst, .. }
        | Op::NewObject { dst }
        | Op::NewBox { dst } => f(*dst, Def),
        Op::CellGet { dst, cell: src }
        | Op::TypeOf { dst, a: src }
        | Op::StrEqConst { dst, src, .. }
        | Op::GetMethod { dst, obj: src, .. } => {
            f(*src, Use);
            f(*dst, Def);
        }
        Op::MakeClosure { dst, captures, .. } => {
            for &r in captures {
                f(r, Use);
            }
            f(*dst, Def);
        }
        // (A cell or an object is written through, not its register.)
        Op::CellSet { cell: x, src: y } | Op::SetPropStrict { obj: x, src: y, .. } => {
            f(*x, Use);
            f(*y, Use);
        }
        Op::RequireObjectCoercible { src, .. } | Op::InitFnPrototype { f: src } => f(*src, Use),
        // (A call's result is left a maybe-write, as the ops not modelled.)
        Op::CallValue {
            dst, callee, args, ..
        }
        | Op::CallMethod {
            dst,
            recv: callee,
            args,
            ..
        } => {
            f(*callee, Use);
            for &r in args {
                f(r, Use);
            }
            f(*dst, Acc::MaybeDef);
        }
        Op::CallWithMethod {
            dst,
            callee,
            recv,
            args,
            ..
        } => {
            f(*callee, Use);
            f(*recv, Use);
            for &r in args {
                f(r, Use);
            }
            f(*dst, Acc::MaybeDef);
        }
        Op::JumpIfFalse { cond, .. } => f(*cond, Use),
        Op::Jump { .. } => {}
        Op::Return { src } | Op::StoreGlobal { src, .. } | Op::CheckTdz { src } => f(*src, Use),
        Op::NewObjectLit { dst, lit } => {
            for &r in &lit.srcs {
                f(r, Use);
            }
            f(*dst, Def);
        }
        Op::NewArrayFrom { dst, elems } => {
            for &r in elems {
                f(r, Use);
            }
            f(*dst, Def);
        }
        _ => {
            let f = core::cell::RefCell::new(f);
            crate::bytecode::op_for_each_reg(op, &|r| {
                let mut f = f.borrow_mut();
                f(r, Use);
                f(r, Acc::MaybeDef);
            });
        }
    }
}

/// A literal being followed through a block.
struct Lit {
    pc: usize,
    /// `(key, register)`; an array's keys are its indices (`key` empty).
    members: Vec<(Option<alloc::string::String>, Reg)>,
    is_array: bool,
    /// Per member: its register was written since.
    clobbered: Vec<bool>,
    /// Passed on, or read in a way that was not rewritten.
    escaped: bool,
    /// A register holding it was overwritten (it cannot be moved past that).
    overwritten: bool,
    /// Its own `Move`s, `(pc, dst)`.
    moves: Vec<(usize, Reg)>,
    /// The registers holding it, current.
    regs: Vec<Reg>,
    /// The literals it was made from.
    children: Vec<usize>,
    /// How many literals were made from it.
    parents: u32,
}

/// The per-register state of following a block's literals, kept from block to
/// block (a block resets what it set), so a function of many blocks with
/// literals does not pay its register count for each.
struct Scan {
    /// The literal a register holds.
    holds: Vec<Option<usize>>,
    /// The number a register holds.
    consts: Vec<Option<f64>>,
    /// Per register: the `(literal, member)` pairs built from it that are not
    /// yet clobbered, so a write marks exactly those (a scan of every literal
    /// per write made a block of n literals — a generated data table — cost
    /// n² to compile).
    watch: Vec<Vec<(u32, u32)>>,
    /// The registers this block set an entry of.
    touched: Vec<Reg>,
}

impl Scan {
    fn new(n_regs: usize) -> Self {
        Self {
            holds: vec![None; n_regs],
            consts: vec![None; n_regs],
            watch: vec![Vec::new(); n_regs],
            touched: Vec::new(),
        }
    }

    /// A write of `r`: whatever it held is gone.
    fn kill(&mut self, lits: &mut [Lit], r: Reg) {
        let ru = r as usize;
        if ru >= self.holds.len() {
            return;
        }
        self.consts[ru] = None;
        if let Some(i) = self.holds[ru].take() {
            lits[i].regs.retain(|&x| x != r);
            lits[i].overwritten = true;
        }
        for (i, k) in self.watch[ru].drain(..) {
            lits[i as usize].clobbered[k as usize] = true;
        }
    }

    /// Follows the literals made in the block `start..=end` and rewrites the
    /// reads their members answer; returns them, for `settle`.
    fn block(
        &mut self,
        p: &mut FnProto,
        changed: &mut bool,
        (start, end): (usize, usize),
    ) -> Vec<Lit> {
        let n_regs = p.n_regs;
        let mut lits: Vec<Lit> = Vec::new();

        fn escape(lits: &mut [Lit], i: usize) {
            if !lits[i].escaped {
                lits[i].escaped = true;
                for c in lits[i].children.clone() {
                    escape(lits, c);
                }
            }
        }

        for (pc, slot) in p.ops.iter_mut().enumerate().take(end + 1).skip(start) {
            // A read of a fresh literal that its members answer.
            let holds = &self.holds;
            let rewrite = match &*slot {
                Op::GetProp { dst, obj, key } => {
                    holds.get(*obj as usize).copied().flatten().and_then(|i| {
                        let l = &lits[i];
                        if l.escaped {
                            None
                        } else if l.is_array {
                            (key == "length").then(|| Op::LoadConst {
                                dst: *dst,
                                value: NanBox::number(l.members.len() as f64),
                            })
                        } else {
                            let k = l
                                .members
                                .iter()
                                .position(|m| m.0.as_deref() == Some(key.as_str()))?;
                            (!l.clobbered[k]).then(|| Op::Move {
                                dst: *dst,
                                src: l.members[k].1,
                            })
                        }
                    })
                }
                Op::ArrayLen { dst, arr } => {
                    holds.get(*arr as usize).copied().flatten().and_then(|i| {
                        let l = &lits[i];
                        (l.is_array && !l.escaped).then(|| Op::LoadConst {
                            dst: *dst,
                            value: NanBox::number(l.members.len() as f64),
                        })
                    })
                }
                Op::GetKey { dst, obj, key } => {
                    holds.get(*obj as usize).copied().flatten().and_then(|i| {
                        let l = &lits[i];
                        if !l.is_array || l.escaped {
                            return None;
                        }
                        let n = self.consts.get(*key as usize).copied().flatten()?;
                        // (`-0` reads index 0 as well: `ToPropertyKey(-0)` is "0".)
                        if !(n >= 0.0 && n < l.members.len() as f64 && (n as usize) as f64 == n) {
                            return None;
                        }
                        let k = n as usize;
                        (!l.clobbered[k]).then(|| Op::Move {
                            dst: *dst,
                            src: l.members[k].1,
                        })
                    })
                }
                _ => None,
            };
            if let Some(op) = rewrite {
                *slot = op;
                *changed = true;
            }
            match &*slot {
                Op::LoadConst { dst, value } => {
                    let (dst, n) = (*dst, value.as_number());
                    self.kill(&mut lits, dst);
                    if let Some(c) = self.consts.get_mut(dst as usize)
                        && n.is_some()
                    {
                        *c = n;
                        self.touched.push(dst);
                    }
                }
                Op::Move { dst, src } => {
                    let (dst, src) = (*dst, *src);
                    if dst == src {
                        continue;
                    }
                    let held = self.holds.get(src as usize).copied().flatten();
                    let cv = self.consts.get(src as usize).copied().flatten();
                    self.kill(&mut lits, dst);
                    if let Some(c) = self.consts.get_mut(dst as usize)
                        && cv.is_some()
                    {
                        *c = cv;
                        self.touched.push(dst);
                    }
                    if let Some(i) = held
                        && (dst as usize) < n_regs
                    {
                        self.holds[dst as usize] = Some(i);
                        self.touched.push(dst);
                        lits[i].regs.push(dst);
                        lits[i].moves.push((pc, dst));
                    }
                }
                op @ (Op::NewObjectLit { .. } | Op::NewArrayFrom { .. }) => {
                    let (dst, members, is_array): (Reg, Vec<_>, bool) = match op {
                        Op::NewObjectLit { dst, lit } => (
                            *dst,
                            lit.keys
                                .iter()
                                .cloned()
                                .map(Some)
                                .zip(lit.srcs.iter().copied())
                                .collect(),
                            false,
                        ),
                        Op::NewArrayFrom { dst, elems } => {
                            (*dst, elems.iter().map(|&r| (None, r)).collect(), true)
                        }
                        _ => unreachable!("matched above"),
                    };
                    let mut children = Vec::new();
                    for m in &members {
                        if let Some(c) = self.holds.get(m.1 as usize).copied().flatten()
                            && !children.contains(&c)
                        {
                            children.push(c);
                        }
                    }
                    let writes_member = members.iter().any(|m| m.1 == dst);
                    self.kill(&mut lits, dst);
                    let id = lits.len();
                    for &c in &children {
                        lits[c].parents += 1;
                        if writes_member {
                            // (Its register is gone from under the new literal:
                            // not followed.)
                            escape(&mut lits, c);
                        }
                    }
                    if !writes_member && (dst as usize) < n_regs {
                        let n = members.len();
                        for (k, m) in members.iter().enumerate() {
                            if let Some(w) = self.watch.get_mut(m.1 as usize) {
                                w.push((id as u32, k as u32));
                                self.touched.push(m.1);
                            }
                        }
                        lits.push(Lit {
                            pc,
                            members,
                            is_array,
                            clobbered: vec![false; n],
                            escaped: false,
                            overwritten: false,
                            moves: Vec::new(),
                            regs: vec![dst],
                            children,
                            parents: 0,
                        });
                        self.holds[dst as usize] = Some(id);
                        self.touched.push(dst);
                    }
                }
                op => {
                    // (A register's read comes before its write.)
                    access(op, &mut |r, a| {
                        if a != Acc::Use {
                            self.kill(&mut lits, r);
                        } else if let Some(i) = self.holds.get(r as usize).copied().flatten() {
                            escape(&mut lits, i);
                        }
                    });
                }
            }
        }
        for r in self.touched.drain(..) {
            let r = r as usize;
            self.holds[r] = None;
            self.consts[r] = None;
            self.watch[r].clear();
        }
        lits
    }
}

/// Deletes the literals of the block `start..=end` that the rewrites left
/// unread, or sinks them into the arm of its closing `if` that reads them.
/// Whether anything changed.
///
/// `live` is the liveness of the stream before any block was settled, and it
/// stays sound for the next blocks: settling a block only removes reads, and
/// the writes it removes (a literal's, or its copies') are of registers dead
/// where that block's control leaves it, so the block's live-in is what it
/// was (the old liveness is still a solution of the new stream's equations,
/// so at least as live as the new stream's least one).
fn settle(
    p: &mut FnProto,
    leaders: &[bool],
    live: &Liveness,
    nops: &mut [bool],
    (start, end): (usize, usize),
    lits: &[Lit],
) -> bool {
    debug_assert!(lits.iter().all(|l| (start..=end).contains(&l.pc)));
    let mut changed = false;
    let last = &p.ops[end];
    let arm = match last {
        Op::JumpIfFalse { target, .. }
            if *target > end + 1
                && *target <= p.ops.len()
                && (end + 2..*target).all(|q| !leaders[q])
                && !leaders[end + 1] =>
        {
            Some(*target)
        }
        _ => None,
    };
    let mut sunk: Vec<usize> = Vec::new();
    let mut succ = Vec::new();
    successors(last, end, &mut succ);
    // Parents first: a literal stays while one that refers to it stays, and
    // cannot be deleted under one that moved.
    #[derive(Clone, Copy, PartialEq)]
    enum Fate {
        Stays,
        Deleted,
        Sunk,
    }
    let mut fate = vec![Fate::Stays; lits.len()];
    // Who refers to each literal (the inverse of `children`).
    let mut referrers_of: Vec<Vec<usize>> = vec![Vec::new(); lits.len()];
    for (j, o) in lits.iter().enumerate() {
        for &c in &o.children {
            if c != j {
                referrers_of[c].push(j);
            }
        }
    }
    for i in (0..lits.len()).rev() {
        let l = &lits[i];
        if l.escaped || l.overwritten {
            continue;
        }
        let referrers: Vec<Fate> = referrers_of[i].iter().map(|&j| fate[j]).collect();
        if referrers.contains(&Fate::Stays) {
            continue;
        }
        let read_after = |at: usize| l.regs.iter().any(|&r| live.live_at(at, r));
        if !referrers.contains(&Fate::Sunk) && succ.iter().all(|&s| !read_after(s)) {
            nops[l.pc] = true;
            for &(m, _) in &l.moves {
                nops[m] = true;
            }
            fate[i] = Fate::Deleted;
            changed = true;
        } else if let Some(t) = arm
            // Its members still hold their values at the arm.
            && !l.clobbered.contains(&true)
            && !read_after(t)
        {
            sunk.push(l.pc);
            // A copy only the rewritten reads named is dead now.
            for &(m, r) in &l.moves {
                if l.regs.contains(&r) && live.live_at(end + 1, r) {
                    sunk.push(m);
                } else {
                    nops[m] = true;
                }
            }
            fate[i] = Fate::Sunk;
            changed = true;
        }
    }
    if !sunk.is_empty() {
        // The block's other ops close up, its control op among them, and the
        // moved ones follow it in their own order, right before the arm: no
        // pc outside the block changes, and no branch targets one inside.
        sunk.sort_unstable();
        let first = sunk[0];
        let mut kept = Vec::with_capacity(end + 1 - first);
        let mut moved = Vec::with_capacity(sunk.len());
        let mut kept_nops = Vec::with_capacity(end + 1 - first);
        let mut moved_nops = Vec::with_capacity(sunk.len());
        #[allow(clippy::needless_range_loop)] // (the op and its mark, same index)
        for pc in first..=end {
            let op = core::mem::replace(&mut p.ops[pc], Op::Jump { target: 0 });
            if sunk.binary_search(&pc).is_ok() {
                moved.push(op);
                moved_nops.push(nops[pc]);
            } else {
                kept.push(op);
                kept_nops.push(nops[pc]);
            }
        }
        for (k, (op, n)) in kept
            .into_iter()
            .zip(kept_nops)
            .chain(moved.into_iter().zip(moved_nops))
            .enumerate()
        {
            p.ops[first + k] = op;
            nops[first + k] = n;
        }
    }
    changed
}

/// What a register is to the liveness analysis.
const LOCAL: u32 = u32::MAX;
const UNTRACKED: u32 = u32::MAX - 1;

/// Backward register liveness of a stream without handlers, per basic block.
///
/// Only a register some block reads before writing it can be live where a
/// block starts; the others (most temporaries) are dead at every block
/// boundary, so the sets hold just the former, and a block's inside is
/// recovered by walking it back from its live-out (`drop_dead_writes`). That
/// keeps the cost at `blocks × such registers` bits per round instead of
/// `ops × registers`, and `LIVENESS_BITS` bounds it.
struct Liveness {
    /// Per pc: its block.
    block_of: Vec<u32>,
    /// Per block: its first pc (and one past the last block).
    starts: Vec<usize>,
    /// Per block: the blocks control can go to from it.
    succs: Vec<[u32; 2]>,
    /// Per register: its bit, or `LOCAL` (dead at every block boundary) or
    /// `UNTRACKED` (taken as live at every one).
    slot: Vec<u32>,
    /// Words per block.
    words: usize,
    /// Per block: the tracked registers live where it starts.
    live_in: Vec<u64>,
}

impl Liveness {
    fn of(ops: &[Op], n_regs: usize) -> Self {
        Self::with_bits(ops, n_regs, LIVENESS_BITS)
    }

    /// The liveness, keeping at most about `bits` bits.
    fn with_bits(ops: &[Op], n_regs: usize, bits: usize) -> Self {
        let n = ops.len();
        // The blocks: a branch target or the op after one that never falls
        // through starts one.
        let mut leader = leaders_of(ops);
        leader[0] = true;
        for (pc, op) in ops.iter().enumerate() {
            if ends_block(op) {
                leader[pc + 1] = true;
            }
        }
        let mut starts = Vec::new();
        let mut block_of = Vec::with_capacity(n);
        for (pc, &l) in leader.iter().enumerate().take(n) {
            if l {
                starts.push(pc);
            }
            block_of.push((starts.len() - 1) as u32);
        }
        let n_blocks = starts.len();
        starts.push(n);
        let mut succ = Vec::with_capacity(2);
        let succs: Vec<[u32; 2]> = (0..n_blocks)
            .map(|b| {
                let end = starts[b + 1] - 1;
                successors(&ops[end], end, &mut succ);
                let mut s = [u32::MAX; 2];
                for (k, &t) in succ.iter().enumerate() {
                    if t < n {
                        s[k] = block_of[t];
                    }
                }
                s
            })
            .collect();

        // Per block: the registers it reads before writing (`gen`) and the
        // ones it surely writes (`kill`), each listed once.
        let mut seen_def = vec![u32::MAX; n_regs];
        let mut seen_gen = vec![u32::MAX; n_regs];
        let mut gens: Vec<Reg> = Vec::new();
        let mut kills: Vec<Reg> = Vec::new();
        let mut gen_at = Vec::with_capacity(n_blocks + 1);
        let mut kill_at = Vec::with_capacity(n_blocks + 1);
        let mut global = vec![false; n_regs];
        for b in 0..n_blocks {
            gen_at.push(gens.len());
            kill_at.push(kills.len());
            let tag = b as u32;
            for op in &ops[starts[b]..starts[b + 1]] {
                // (A register's read comes before its write.)
                access(op, &mut |r, a| {
                    let ru = r as usize;
                    if ru >= n_regs || seen_def[ru] == tag {
                        return;
                    }
                    if a == Acc::Use {
                        if seen_gen[ru] != tag {
                            seen_gen[ru] = tag;
                            global[ru] = true;
                            gens.push(r);
                        }
                    } else if a == Acc::Def {
                        seen_def[ru] = tag;
                        kills.push(r);
                    }
                });
            }
        }
        gen_at.push(gens.len());
        kill_at.push(kills.len());

        // The registers that can be live across a boundary, as many as the
        // bit budget allows; the rest of them count as always live.
        let cap = bits / n_blocks.max(1);
        let mut slot = vec![LOCAL; n_regs];
        let mut tracked = 0usize;
        for (r, s) in slot.iter_mut().enumerate() {
            if global[r] {
                if tracked < cap {
                    *s = tracked as u32;
                    tracked += 1;
                } else {
                    *s = UNTRACKED;
                }
            }
        }
        let words = tracked.div_ceil(64).max(1);
        let tracked_bit = |r: Reg| {
            let s = slot[r as usize];
            (s < UNTRACKED).then_some(s as usize)
        };
        // (Per block `b`, its bits are `bits[ends[b]..ends[b + 1]]`.)
        let bits_of = |list: &[Reg], at: &[usize]| {
            let mut bits = Vec::new();
            let mut ends = Vec::with_capacity(n_blocks + 1);
            ends.push(0);
            for b in 0..n_blocks {
                bits.extend(
                    list[at[b]..at[b + 1]]
                        .iter()
                        .filter_map(|&r| tracked_bit(r)),
                );
                ends.push(bits.len());
            }
            (bits, ends)
        };
        let (gen_bits, gen_ends) = bits_of(&gens, &gen_at);
        let (kill_bits, kill_ends) = bits_of(&kills, &kill_at);

        let mut live_in = vec![0u64; n_blocks * words];
        let mut out = vec![0u64; words];
        loop {
            let mut changed = false;
            for b in (0..n_blocks).rev() {
                out.fill(0);
                for &s in &succs[b] {
                    if s != u32::MAX {
                        let s = s as usize;
                        for (o, w) in out.iter_mut().zip(&live_in[s * words..(s + 1) * words]) {
                            *o |= w;
                        }
                    }
                }
                for &k in &kill_bits[kill_ends[b]..kill_ends[b + 1]] {
                    out[k / 64] &= !(1u64 << (k % 64));
                }
                for &g in &gen_bits[gen_ends[b]..gen_ends[b + 1]] {
                    out[g / 64] |= 1u64 << (g % 64);
                }
                let row = &mut live_in[b * words..(b + 1) * words];
                if row != out.as_slice() {
                    row.copy_from_slice(&out);
                    changed = true;
                }
            }
            if !changed {
                return Self {
                    block_of,
                    starts,
                    succs,
                    slot,
                    words,
                    live_in,
                };
            }
        }
    }

    fn blocks(&self) -> usize {
        self.succs.len()
    }

    /// Whether `r` is live where block `b` starts.
    fn live_in(&self, b: usize, r: Reg) -> bool {
        match self.slot.get(r as usize) {
            None | Some(&UNTRACKED) => true,
            Some(&LOCAL) => false,
            Some(&s) => {
                let s = s as usize;
                self.live_in[b * self.words + s / 64] & (1u64 << (s % 64)) != 0
            }
        }
    }

    /// Whether `r` is live where block `b` ends.
    fn live_out(&self, b: usize, r: Reg) -> bool {
        self.succs[b]
            .iter()
            .any(|&s| s != u32::MAX && self.live_in(s as usize, r))
    }

    /// Whether `r` is live on entry to `pc`, which starts a block (or is past
    /// the end). Anywhere else the answer is a conservative yes.
    fn live_at(&self, pc: usize, r: Reg) -> bool {
        match self.block_of.get(pc) {
            None => false,
            Some(&b) if self.starts[b as usize] == pc => self.live_in(b as usize, r),
            Some(_) => true,
        }
    }
}

/// Removes every `LoadConst`/`Move` whose register nothing reads afterwards.
fn drop_dead_writes(p: &mut FnProto) {
    let n_regs = p.n_regs;
    // Within a block, per register: the block that last saw it walking back
    // (`u32::MAX`: none) and whether it was live there.
    let mut seen = vec![u32::MAX; n_regs];
    let mut alive = vec![false; n_regs];
    let mut uses = Vec::new();
    for _ in 0..DEAD_WRITE_ROUNDS {
        let live = Liveness::of(&p.ops, n_regs);
        let n = p.ops.len();
        let mut nops = vec![false; n];
        let mut any = false;
        seen.fill(u32::MAX);
        for b in 0..live.blocks() {
            let tag = b as u32;
            for pc in (live.starts[b]..live.starts[b + 1]).rev() {
                let op = &p.ops[pc];
                if let Op::LoadConst { dst, .. } | Op::Move { dst, .. } = op {
                    let d = *dst as usize;
                    let is_live = if d >= n_regs {
                        true
                    } else if seen[d] == tag {
                        alive[d]
                    } else {
                        live.live_out(b, *dst)
                    };
                    if !is_live {
                        // (Gone, so its read is too: a chain of copies goes
                        // in one round.)
                        nops[pc] = true;
                        any = true;
                        continue;
                    }
                }
                // Walking back, the op's writes end what was live after it
                // before its reads start what is live before it.
                uses.clear();
                access(op, &mut |r, a| {
                    if (r as usize) < n_regs {
                        if a == Acc::Use {
                            uses.push(r);
                        } else if a == Acc::Def {
                            seen[r as usize] = tag;
                            alive[r as usize] = false;
                        }
                    }
                });
                for &r in &uses {
                    seen[r as usize] = tag;
                    alive[r as usize] = true;
                }
            }
        }
        if !any {
            return;
        }
        remove(&mut p.ops, &mut p.positions, &mut p.msg_hints, &nops);
    }
}

/// Deletes the marked ops, renumbering the branches. A stream's last op is
/// never a plain fall-through off its end, and a removed op is never one that
/// transfers control, so every target maps to the next op that stays.
fn remove(
    ops: &mut Vec<Op>,
    positions: &mut super::srcpos::Positions,
    hints: &mut super::msg_hint::Hints,
    nops: &[bool],
) {
    let mut map = Vec::with_capacity(nops.len() + 1);
    let mut k = 0;
    for &gone in nops {
        map.push(k);
        if !gone {
            k += 1;
        }
    }
    map.push(k);
    positions.remap(&map);
    super::msg_hint::remap(hints, &map);
    let mut i = 0;
    ops.retain_mut(|op| {
        let gone = nops[i];
        i += 1;
        if !gone && let Op::Jump { target } | Op::JumpIfFalse { target, .. } = op {
            *target = map.get(*target).copied().unwrap_or(k);
        }
        !gone
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;

    fn compile(src: &str) -> Vec<FnProto> {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        // (Hosted: object literals compile to one `NewObjectLit` there.)
        let mut table = Vec::new();
        super::super::compile_program_into(&program, true, &mut table).expect("compile");
        table
    }

    /// Live-in per pc and register, by the textbook per-op fixpoint.
    fn per_op_liveness(ops: &[Op], n_regs: usize) -> Vec<Vec<bool>> {
        let n = ops.len();
        let mut live = vec![vec![false; n_regs]; n];
        let mut succ = Vec::new();
        loop {
            let mut changed = false;
            for pc in (0..n).rev() {
                let mut row = vec![false; n_regs];
                successors(&ops[pc], pc, &mut succ);
                for &t in &succ {
                    if t < n {
                        for (r, x) in row.iter_mut().enumerate() {
                            *x |= live[t][r];
                        }
                    }
                }
                let mut uses = Vec::new();
                access(&ops[pc], &mut |r, a| {
                    if (r as usize) < n_regs {
                        match a {
                            Acc::Use => uses.push(r),
                            Acc::Def => row[r as usize] = false,
                            Acc::MaybeDef => {}
                        }
                    }
                });
                for r in uses {
                    row[r as usize] = true;
                }
                if row != live[pc] {
                    live[pc] = row;
                    changed = true;
                }
            }
            if !changed {
                return live;
            }
        }
    }

    const SAMPLES: &str = r#"
function f(a, b) {
  let s = 0;
  for (let i = 0; i < a.length; i++) {
    if (a[i] > b) s += a[i];
    else { const o = { x: i, y: s }; s -= o.x; }
  }
  return s;
}
function g(n) {
  let x = 1, y = 2;
  while (n-- > 0) { const t = x; x = y; y = t + y; if (y > 100) break; }
  const p = [x, y];
  return p[0] + p.length;
}
function h(k) {
  const o = { a: k, b: [k, k + 1] };
  if (k > 2) return o.b[1];
  return o.a;
}
let z = 0;
for (let k = 0; k < 3; k++) { z += k; if (z > 1) z = f([k, 2, 3], 1) + g(k) + h(k); }
z;
"#;

    /// The per-block liveness answers as the per-op one where a block starts,
    /// and with no bits to spare it errs only towards live.
    #[test]
    fn block_liveness_matches_per_op_liveness() {
        for p in compile(SAMPLES) {
            let ops: &[Op] = &p.ops;
            if ops.is_empty() {
                continue;
            }
            let want = per_op_liveness(ops, p.n_regs);
            let exact = Liveness::with_bits(ops, p.n_regs, LIVENESS_BITS);
            let starved = Liveness::with_bits(ops, p.n_regs, 0);
            for b in 0..exact.blocks() {
                let pc = exact.starts[b];
                for r in 0..p.n_regs as Reg {
                    let w = want[pc][r as usize];
                    assert_eq!(exact.live_at(pc, r), w, "{:?} pc {pc} r{r}", p.name);
                    assert!(!w || starved.live_at(pc, r), "{:?} pc {pc} r{r}", p.name);
                }
            }
        }
    }

    /// The pass keeps what the samples compute.
    #[test]
    fn samples_compute_the_same() {
        let (_, got) = super::super::execute(SAMPLES).expect("run");
        assert_eq!(got, "14");
    }

    /// A function far past what the per-op analysis could afford (thousands of
    /// ops times thousands of registers) still has its literals folded, block
    /// by block, and computes the same.
    #[test]
    fn a_huge_function_is_still_folded() {
        let mut body = String::from("function big(s) {\n");
        for k in 0..1500 {
            body.push_str(&format!(
                "  const v{k} = {{ a: {k}, b: s }}, w{k} = [s, {k}];\n  s += v{k}.a + w{k}.length;\n  if (s < 0) s = 0;\n"
            ));
        }
        body.push_str("  return s;\n}\n");
        let src = format!("{body}big(1);");
        let protos = compile(&src);
        let big = protos.iter().find(|p| p.name == "big").expect("big");
        assert!(
            big.ops.len() * big.n_regs > 1 << 24,
            "{} ops x {} registers",
            big.ops.len(),
            big.n_regs
        );
        let left = |pred: fn(&Op) -> bool| big.ops.iter().filter(|o| pred(o)).count();
        assert_eq!(
            left(|o| matches!(o, Op::GetProp { .. } | Op::ArrayLen { .. })),
            0
        );
        assert_eq!(
            left(|o| matches!(o, Op::NewObjectLit { .. } | Op::NewArrayFrom { .. })),
            0
        );
        let want = 1 + (0..1500).map(|k| k + 2).sum::<usize>();
        let (_, got) = super::super::execute(&src).expect("run");
        assert_eq!(got, format!("{want}"));
    }
}
