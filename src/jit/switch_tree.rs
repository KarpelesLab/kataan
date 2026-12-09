//! A string `switch`'s case pick by a compare tree (`KATAAN_JIT_SWITCHTREE`).
//!
//! `Op::SwitchStr` leaves the index of the first matching case (a Number,
//! `-1` for none) in its destination, and the bytecode compiler then picks
//! the case body by a chain of `index === k` tests, one per distinct case
//! (`Compiler::switch_dispatch` below its tree threshold): each a
//! `LoadConst` of `k`, a `StrictEq`, a `JumpIfFalse` to the next test and a
//! `Jump` to the body, the last test's miss a `Jump` to the default. A
//! case near the end of a long chain pays for every test before it.
//!
//! Compiled code goes from the index to the case's jump by a binary search
//! instead: the index is a small non-negative integer Number or `-1`, and
//! the bits of non-negative Numbers order as the Numbers do (as unsigned
//! words; `-1`'s, with the sign bit, above them all), so the search compares
//! the index's bits with each case's, equal bits being exactly `===` for
//! them. The chain's own ops stay compiled (whatever else reaches them runs
//! them as before); this path skips them, which only leaves their
//! temporaries unwritten: [`pick_chain`] takes a chain only when no other op
//! reads one.

use super::call_seq::cc;
use super::{Label, X64Assembler};
use crate::nbvm::Op;
use alloc::vec::Vec;

/// Whether string-switch picks compile to a compare tree
/// (`KATAAN_JIT_SWITCHTREE=0` turns it off; read once per process).
pub(super) fn enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SWITCHTREE").is_none_or(|v| v != "0"))
}

/// The pick chain after an `Op::SwitchStr` (see the module docs).
pub(super) struct PickChain {
    /// Per test: the case index's bits and the pc of the test's `Jump` to
    /// its body.
    pub(super) picks: Vec<(u64, usize)>,
    /// The pc of the last test's miss `Jump`.
    pub(super) default: usize,
}

/// The fewest tests a chain must have to be searched.
const MIN_PICKS: usize = 3;

/// The chain right after the `Op::SwitchStr` at `pc` of `bytecode`, when it
/// is exactly the compiler's (each test on the switch's destination, its
/// miss going to the next test, every jump forward), and no op outside it
/// reads a register its tests write.
pub(super) fn pick_chain(bytecode: &[Op], pc: usize) -> Option<PickChain> {
    let Some(Op::SwitchStr { dst: idx, .. }) = bytecode.get(pc) else {
        return None;
    };
    let idx = *idx;
    let mut picks = Vec::new();
    let mut temps: Vec<u16> = Vec::new();
    let mut i = pc + 1;
    let default = loop {
        match bytecode.get(i..i + 4) {
            Some(
                [
                    Op::LoadConst { dst: k, value },
                    Op::StrictEq { dst: t, a, b },
                    Op::JumpIfFalse { cond, target: next },
                    Op::Jump { target },
                ],
            ) if *a == idx
                && b == k
                && cond == t
                && *k != idx
                && *t != idx
                && *next == i + 4
                && *target > i + 3
                && value
                    .as_number()
                    .is_some_and(|n| !n.is_sign_negative() && f64::from(n as u32) == n) =>
            {
                picks.push((value.to_bits(), i + 3));
                temps.extend([*k, *t]);
                i += 4;
            }
            _ => match bytecode.get(i) {
                Some(Op::Jump { target }) if *target > i => break i,
                _ => return None,
            },
        }
    };
    if picks.len() < MIN_PICKS {
        return None;
    }
    let (mut defs, mut uses) = (Vec::new(), Vec::new());
    for (j, op) in bytecode.iter().enumerate() {
        if (pc + 1..=default).contains(&j) {
            continue;
        }
        super::numeric::def_use(op, &mut defs, &mut uses);
        if uses.iter().any(|u| temps.contains(u)) {
            return None;
        }
    }
    picks.sort_unstable_by_key(|&(bits, _)| bits);
    Some(PickChain { picks, default })
}

/// The most tests a leaf of the tree makes one by one.
const LEAF: usize = 3;

impl X64Assembler {
    /// To the label of `keys` (sorted by their bits) whose bits are `rax`'s,
    /// else to `miss`. Each test compares `rax` with the code's constant
    /// word for the key (`cmp rax, [rip + c]`: one instruction, no `movabs`);
    /// a test whose key the flags already compared (a node's split key, on
    /// its upper side) is just its branch. Clobbers nothing but the flags.
    pub(super) fn pick_tree(&mut self, keys: &[(u64, Label)], miss: Label) {
        self.pick_tree_from(keys, miss, None);
    }

    /// [`pick_tree`](Self::pick_tree), the flags holding `rax`'s compare
    /// with `flags` (when `Some`).
    fn pick_tree_from(&mut self, keys: &[(u64, Label)], miss: Label, flags: Option<u64>) {
        if keys.len() <= LEAF {
            let mut flags = flags;
            for &(bits, to) in keys {
                if flags != Some(bits) {
                    self.cmp_rax_const(bits);
                    flags = Some(bits);
                }
                self.g_jcc(cc::E, to);
            }
            self.jmp(miss);
            return;
        }
        let mid = keys.len() / 2;
        let lower = self.new_label();
        if flags != Some(keys[mid].0) {
            self.cmp_rax_const(keys[mid].0);
        }
        self.g_jcc(cc::B, lower);
        self.pick_tree_from(&keys[mid..], miss, Some(keys[mid].0));
        self.bind(lower);
        self.pick_tree_from(&keys[..mid], miss, Some(keys[mid].0));
    }

    /// The case pick of [`pick_tree`](Self::pick_tree) by a jump table
    /// ([`jump_table`](Self::jump_table)) when its keys are close integers
    /// (as a string switch's case indices are), else by the tree. The pick
    /// in `rax` is a NaN-boxed Number (or anything else, which misses).
    /// Clobbers `rax`, `rcx`, `rdx`, `xmm0`.
    pub(super) fn pick_dispatch(&mut self, keys: &[(u64, Label)], miss: Label) {
        let ints: Option<Vec<i32>> = keys
            .iter()
            .map(|&(bits, _)| {
                let k = f64::from_bits(bits);
                let i = k as i32;
                (f64::from(i) == k && bits != (-0.0f64).to_bits()).then_some(i)
            })
            .collect();
        let dense = ints.as_ref().and_then(|ints| {
            let (min, max) = (*ints.iter().min()?, *ints.iter().max()?);
            let span = (i64::from(max) - i64::from(min) + 1) as usize;
            (table_enabled()
                && ints.len() >= TABLE_MIN_KEYS_CONVERT
                && span <= TABLE_MAX_SPAN
                && span <= ints.len() * TABLE_MAX_SPREAD)
                .then_some((min, span))
        });
        let (Some(ints), Some((min, span))) = (ints, dense) else {
            self.pick_tree(keys, miss);
            return;
        };
        let mut targets = alloc::vec![miss; span];
        // (The first of equal keys wins, as the tree's search finds it.)
        for (i, &(_, l)) in ints.iter().zip(keys).rev() {
            targets[(i64::from(*i) - i64::from(min)) as usize] = l;
        }
        self.raw(&[0x66, 0x48, 0x0f, 0x6e, 0xc0]); // movq xmm0, rax
        self.exact_i32_of_xmm0(miss);
        self.jump_table(min, &targets, miss);
    }
}

/// Whether a `switch` dispatch on a Number compiles to a jump table
/// ([`dispatch`]; `KATAAN_JIT_SWITCHTABLE=0` turns it off, read once per
/// process).
pub(super) fn table_enabled() -> bool {
    use std::sync::OnceLock;
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SWITCHTABLE").is_none_or(|v| v != "0"))
}

/// A `switch`'s dispatch on the Number in one register, as a **jump
/// table**: what the bytecode compiler's compare chain or decision tree
/// (`Compiler::switch_dispatch`, and the case pick after an
/// `Op::SwitchStr`) decides, for every value at once.
///
/// The dispatch is the ops reachable from its first one through constants
/// (each read by the compare right after it), `x === k`, `x < k`, the
/// `PlainPrims` test of `x`, and forward branches on those compares'
/// results. None of them has an effect (a `<` is reached only past the
/// `PlainPrims` test, so it converts nothing that runs code), so the
/// dispatch is a function from `x` to the pc where control leaves it,
/// which [`dispatch`] evaluates for each integer in the keys' range (the
/// table) and, for any other value, follows down every path on which no
/// `===` holds (all must leave at one pc, the default). A table lookup of
/// an exact int32 (`-0` is `0`, as `===` has it) then stands for the
/// dispatch; any other value (a fraction, NaN, a non-Number) goes to the
/// default. The dispatch's own ops are then dead: no other op may enter
/// one of them past the first or read a register they write.
#[derive(Debug)]
pub(super) struct Dispatch {
    /// The register switched on.
    pub(super) x: u16,
    /// The dispatch's ops (ascending; the first is where it starts).
    pub(super) ops: Vec<usize>,
    /// The value the table's first entry is for.
    pub(super) min: i32,
    /// Per value from `min` on: the pc the dispatch leaves for.
    pub(super) table: Vec<usize>,
    /// Where any other value leaves for.
    pub(super) default: usize,
    /// How many distinct keys it compares with.
    pub(super) keys: usize,
}

impl Dispatch {
    /// Whether the table is worth its lookup when the subject is a double
    /// (or any value) rather than an int32 already: its exactness test
    /// (a conversion there and back) costs as much as a few compares.
    pub(super) fn worth_converting(&self) -> bool {
        self.keys >= TABLE_MIN_KEYS_CONVERT
    }
}

/// The fewest distinct `===` keys a dispatch must have to become a table
/// on an int32, and on any other value (which takes a conversion first:
/// [`X64Assembler::exact_i32_of_xmm0`]).
const TABLE_MIN_KEYS: usize = 5;
const TABLE_MIN_KEYS_CONVERT: usize = 8;
/// The most entries a table may have, and how many times the number of
/// keys it may span.
const TABLE_MAX_SPAN: usize = 4096;
const TABLE_MAX_SPREAD: usize = 4;

/// Whether `op` (at `pc`, `next` the op after it) may be in a dispatch on
/// `x` (see [`Dispatch`]).
fn dispatch_op(op: &Op, next: Option<&Op>, x: u16, pc: usize) -> bool {
    match op {
        Op::LoadConst { dst, value } => {
            *dst != x
                && value.as_number().is_some()
                && match next {
                    Some(Op::StrictEq { a, b, .. }) => {
                        (*a == x && b == dst) || (*b == x && a == dst)
                    }
                    Some(Op::Lt { a, b, .. }) => *a == x && b == dst,
                    _ => false,
                }
        }
        Op::StrictEq { dst, a, b } => *dst != x && ((*a == x) != (*b == x)),
        Op::Lt { dst, a, b } => *dst != x && *a == x && *b != x,
        Op::PlainPrims { dst, regs } => *dst != x && regs.as_slice() == [x],
        Op::JumpIfFalse { cond, target } => *cond != x && *target > pc,
        Op::Jump { target } => *target > pc,
        _ => false,
    }
}

/// A value the dispatch's evaluation tracks in a register it wrote.
#[derive(Clone, Copy, PartialEq)]
enum Val {
    Num(f64),
    Bool(bool),
    /// Either boolean (a test the default's search takes both ways).
    Any,
}

/// What the dispatch's evaluation assumes of `x`.
#[derive(Clone, Copy)]
enum Subject {
    /// That Number.
    Is(f64),
    /// Equal to no key (every `===` fails); any `<` and the `PlainPrims`
    /// test either way.
    Other,
}

/// Where the dispatch on `x` over `ops` (ascending) leaves for when `x` is
/// `s`: every such pc (more than one only for [`Subject::Other`]), or
/// `None` when it reads a register it did not write on the way.
fn dispatch_exits(bytecode: &[Op], ops: &[usize], x: u16, s: Subject) -> Option<Vec<usize>> {
    fn get(regs: &[(u16, Val)], r: u16) -> Option<Val> {
        regs.iter().rev().find(|e| e.0 == r).map(|e| e.1)
    }
    fn set(regs: &mut Vec<(u16, Val)>, r: u16, v: Val) {
        regs.retain(|e| e.0 != r);
        regs.push((r, v));
    }
    let mut exits: Vec<usize> = Vec::new();
    // (Forward branches only: a work list of paths, each a pc and the
    // values of the registers written on the way.)
    let mut work: Vec<(usize, Vec<(u16, Val)>)> = alloc::vec![(*ops.first()?, Vec::new())];
    let mut steps = 0usize;
    while let Some((mut pc, mut regs)) = work.pop() {
        loop {
            steps += 1;
            if steps > 1 << 16 {
                return None;
            }
            if ops.binary_search(&pc).is_err() {
                if !exits.contains(&pc) {
                    exits.push(pc);
                }
                break;
            }
            match bytecode.get(pc)? {
                Op::LoadConst { dst, value } => set(&mut regs, *dst, Val::Num(value.as_number()?)),
                Op::StrictEq { dst, a, b } => {
                    let k = if *a == x { *b } else { *a };
                    let Val::Num(k) = get(&regs, k)? else {
                        return None;
                    };
                    let v = match s {
                        Subject::Is(v) => v == k,
                        Subject::Other => false,
                    };
                    set(&mut regs, *dst, Val::Bool(v));
                }
                Op::Lt { dst, b, .. } => {
                    let Val::Num(k) = get(&regs, *b)? else {
                        return None;
                    };
                    let v = match s {
                        Subject::Is(v) => Val::Bool(v < k),
                        Subject::Other => Val::Any,
                    };
                    set(&mut regs, *dst, v);
                }
                Op::PlainPrims { dst, .. } => {
                    let v = match s {
                        Subject::Is(_) => Val::Bool(true),
                        Subject::Other => Val::Any,
                    };
                    set(&mut regs, *dst, v);
                }
                Op::JumpIfFalse { cond, target } => match get(&regs, *cond)? {
                    Val::Bool(true) => {}
                    Val::Bool(false) => {
                        pc = *target;
                        continue;
                    }
                    Val::Any => work.push((*target, regs.clone())),
                    Val::Num(_) => return None,
                },
                Op::Jump { target } => {
                    pc = *target;
                    continue;
                }
                _ => return None,
            }
            pc += 1;
        }
    }
    Some(exits)
}

/// The jump-table dispatch starting at `pc` of `bytecode` (see
/// [`Dispatch`]), when there is one with enough close integer keys.
pub(super) fn dispatch(bytecode: &[Op], pc: usize) -> Option<Dispatch> {
    // Its subject, from its first test.
    let x = match (bytecode.get(pc)?, bytecode.get(pc + 1)) {
        (Op::PlainPrims { regs, .. }, _) if regs.len() == 1 => regs[0],
        (Op::LoadConst { dst, .. }, Some(Op::StrictEq { a, b, .. })) if a == dst => *b,
        (Op::LoadConst { dst, .. }, Some(Op::StrictEq { a, b, .. })) if b == dst => *a,
        (Op::LoadConst { dst, .. }, Some(Op::Lt { a, b, .. })) if b == dst => *a,
        _ => return None,
    };
    if !dispatch_op(&bytecode[pc], bytecode.get(pc + 1), x, pc) {
        return None;
    }
    // Its ops: those reachable from `pc` through ops that may be in it.
    let mut ops: Vec<usize> = Vec::new();
    let mut work = alloc::vec![pc];
    while let Some(q) = work.pop() {
        if ops.contains(&q) {
            continue;
        }
        let Some(op) = bytecode.get(q) else {
            continue;
        };
        if !dispatch_op(op, bytecode.get(q + 1), x, q) {
            continue;
        }
        ops.push(q);
        if ops.len() > 4 * TABLE_MAX_SPAN {
            return None;
        }
        match op {
            Op::Jump { target } => work.push(*target),
            Op::JumpIfFalse { target, .. } => {
                work.push(*target);
                work.push(q + 1);
            }
            _ => work.push(q + 1),
        }
    }
    ops.sort_unstable();
    // A `<` only past the `PlainPrims` test (its first op), whose miss
    // leaves the dispatch: else a `<` might convert an object (run code).
    if ops.iter().any(|&q| matches!(bytecode[q], Op::Lt { .. })) {
        let Op::PlainPrims { dst: plain, .. } = bytecode[pc] else {
            return None;
        };
        match bytecode.get(pc + 1) {
            Some(Op::JumpIfFalse { cond, target })
                if *cond == plain && ops.binary_search(target).is_err() => {}
            _ => return None,
        }
        if ops
            .iter()
            .any(|&q| q != pc && matches!(bytecode[q], Op::PlainPrims { .. }))
        {
            return None;
        }
    }
    // The keys: every `===`'s constant (the `LoadConst` right before it),
    // all integers.
    let mut keys: Vec<i32> = Vec::new();
    for &q in &ops {
        if let Op::StrictEq { .. } = bytecode[q] {
            let Some(Op::LoadConst { value, .. }) = q.checked_sub(1).and_then(|p| bytecode.get(p))
            else {
                return None;
            };
            let k = value.as_number()?;
            let i = k as i32;
            if f64::from(i) != k || (k == 0.0 && k.is_sign_negative()) {
                return None;
            }
            keys.push(i);
        }
    }
    keys.sort_unstable();
    keys.dedup();
    let (&min, &max) = (keys.first()?, keys.last()?);
    let span = (i64::from(max) - i64::from(min) + 1) as usize;
    if keys.len() < TABLE_MIN_KEYS || span > TABLE_MAX_SPAN || span > keys.len() * TABLE_MAX_SPREAD
    {
        return None;
    }
    // Nothing else enters it past its first op, or names what it writes.
    let mut written: Vec<u16> = Vec::new();
    for &q in &ops {
        match &bytecode[q] {
            Op::LoadConst { dst, .. }
            | Op::StrictEq { dst, .. }
            | Op::Lt { dst, .. }
            | Op::PlainPrims { dst, .. } => written.push(*dst),
            _ => {}
        }
    }
    written.sort_unstable();
    written.dedup();
    for (q, op) in bytecode.iter().enumerate() {
        if ops.binary_search(&q).is_ok() {
            continue;
        }
        if let Op::Jump { target } | Op::JumpIfFalse { target, .. } | Op::PushHandler { target, .. } =
            op
            && *target != pc
            && ops.binary_search(target).is_ok()
        {
            return None;
        }
        let named = core::cell::Cell::new(false);
        crate::bytecode::op_for_each_reg(op, &|r| {
            if written.binary_search(&r).is_ok() {
                named.set(true);
            }
        });
        if named.get() {
            return None;
        }
    }
    // Where each value leaves for.
    let one = |s: Subject| match dispatch_exits(bytecode, &ops, x, s)?.as_slice() {
        &[e] => Some(e),
        _ => None,
    };
    let default = one(Subject::Other)?;
    let table = (min..=max)
        .map(|v| one(Subject::Is(f64::from(v))))
        .collect::<Option<Vec<usize>>>()?;
    Some(Dispatch {
        x,
        ops,
        min,
        table,
        default,
        keys: keys.len(),
    })
}

impl X64Assembler {
    /// `eax` = the Number whose bits are in `xmm0`, as an int32, when it is
    /// exactly one (`-0` as `0`), else to `miss` (a fraction, an
    /// out-of-range value, NaN, or any non-Number, whose bits are a NaN's).
    /// Clobbers `rcx`, `rdx`, `xmm0`.
    pub(super) fn exact_i32_of_xmm0(&mut self, miss: Label) {
        let ok = self.new_label();
        self.raw(&[0xf2, 0x0f, 0x2c, 0xc0]); // cvttsd2si eax, xmm0
        self.raw(&[0x66, 0x48, 0x0f, 0x7e, 0xc1]); // movq rcx, xmm0
        self.raw(&[0xf2, 0x0f, 0x2a, 0xc0]); // cvtsi2sd xmm0, eax
        self.raw(&[0x66, 0x48, 0x0f, 0x7e, 0xc2]); // movq rdx, xmm0
        self.raw(&[0x48, 0x39, 0xd1]); // cmp rcx, rdx
        self.g_jcc(cc::E, ok);
        // (Not the same bits: only `-0` is still the int32 `0`.)
        self.raw(&[0x48, 0x01, 0xc9]); // add rcx, rcx
        self.g_jcc(cc::NE, miss);
        self.bind(ok);
    }

    /// To `targets[eax - min]` (`eax` an int32), else to `miss`: an
    /// indirect jump through a table of `targets.len()` entries placed out
    /// of line. Each entry is the instruction `lea rax, [rip + target]`
    /// padded to 8 bytes — data, never run, laid out so that the assembler
    /// resolves (and relocates) its `rel32` like any other label reference
    /// — and the jump adds the entry's displacement to the entry's end.
    /// Clobbers `rax`, `rcx`, `rdx`.
    pub(super) fn jump_table(&mut self, min: i32, targets: &[Label], miss: Label) {
        let Ok(len) = i32::try_from(targets.len()) else {
            self.jmp(miss);
            return;
        };
        if min != 0 {
            self.raw(&[0x2d]); // sub eax, imm32
            self.raw(&min.to_le_bytes());
        }
        self.raw(&[0x3d]); // cmp eax, imm32
        self.raw(&len.to_le_bytes());
        self.g_jcc(cc::AE, miss);
        let table = self.new_label();
        self.raw(&[0x89, 0xc2]); // mov edx, eax
        self.raw(&[0x48, 0x8d, 0x0d]); // lea rcx, [rip + table]
        self.emit_rel32(table);
        self.raw(&[0x48, 0x63, 0x44, 0xd1, 0x03]); // movsxd rax, dword [rcx + rdx*8 + 3]
        self.raw(&[0x48, 0x8d, 0x4c, 0xd1, 0x07]); // lea rcx, [rcx + rdx*8 + 7]
        self.raw(&[0x48, 0x01, 0xc8]); // add rax, rcx
        self.raw(&[0xff, 0xe0]); // jmp rax
        let cold = self.cold_begin();
        self.bind(table);
        for &t in targets {
            self.raw(&[0x48, 0x8d, 0x05]); // lea rax, [rip + t]
            self.emit_rel32(t);
            self.raw(&[0xcc]); // int3 (padding)
        }
        self.cold_end(cold);
    }
}
