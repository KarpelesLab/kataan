//! The aarch64 baseline body's **receiver cache**, the core of the x86-64
//! tier's (`super::recv_cache`): property and element sites that keep the
//! heap slot address of their receiver in a frame word for a later site on
//! the same object, so that one skips the arena walk (handle check, bounds,
//! the stride multiply) and the receiver family's tag checks.
//!
//! A *way* is two frame words: the bitwise NOT of the receiver's bits (the
//! key) and the address of its heap slot as a full walk and the family's
//! checks proved it. The prologue and every call (`blr`,
//! `A64Assembler::clear_after_calls`) empty every key, and only Rust code,
//! behind a call, can allocate into the arena's growth, collect, move or
//! free a heap slot, or change what the family checks test (an object
//! turning into a dictionary or host-exotic one, an array gaining side-table
//! state). So a key equal to the NOT of a register's value names the same
//! object, walked and checked with no Rust code run since: its slot address
//! and its family still hold. The emptied key, `0`, is the NOT of
//! `u64::MAX`, no value's bits. A key that differs just walks again and
//! refills the way.
//!
//! Soundness does not depend on the plan ([`plan`]), which only decides
//! where a way is worth its instructions: a site *checks* its way first
//! when an earlier site on the same register (and family) may have filled
//! it with no call between them on their fast paths (following the op
//! stream: a branch target ends what is known, but a loop header keeps the
//! receivers its loop's sites walk when the loop's fast paths make no call
//! and nothing in it writes their registers), and a site fills its way
//! after its walk when a later site's check may read it (a checking site
//! refills it on its own miss).
//!
//! The ways are per family ([`Family`]): a way filled by an object site
//! proves an ordinary shaped object without the host-exotic flag, one
//! filled by an element site a `Cell::Array` without side-table state, one
//! filled by a binding cell's site (`CellGet`, `CellSet`, or the `NewBox`
//! that made it) a `Cell::Box`, and a site only reads the ways of its own
//! family.
//!
//! A way whose sites all compile in one layout ([`Plan::prove_shapes`], as
//! x86-64's `recv_cache::shape_ways`; sites cold when the body was compiled
//! take no part, and do not fill it) skips the shape compare too; an inline
//! add empties such a way only when it holds the object added to. An
//! inlined method call's or accessor's guard that walks its receiver fills
//! the way of that register for the inlined body's own sites on its `this`
//! ([`guard_recv`]: a fill-only site, which for a way of a proved layout
//! fills only with an object of it).
//!
//! What x86-64's has on top (not here): ways that survive a call when the
//! arena did not move (`recv_cache::survivors`), the stride prediction of a
//! walk register (`recv_cache::walk_regs`), the speculative loops' `known`
//! sites, and the ways of truthiness tests.

use super::a64::{A64Assembler, Cond, FP};
use crate::nbvm::{Op, Reg};
use alloc::vec;
use alloc::vec::Vec;

/// Whether the aarch64 body uses the receiver cache
/// (`KATAAN_JIT_A64RECV=0` turns it off; read once per process).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64RECV").is_none_or(|v| v != "0"))
}

/// Whether a loop header carries the receivers its loop's sites walk on
/// registers the loop never writes even when its fast paths make calls
/// ([`plan`]; `KATAAN_JIT_A64RECVLOOP=0` turns it off; read once per
/// process).
fn loop_carry_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64RECVLOOP").is_none_or(|v| v != "0"))
}

/// Whether a property site that compiles in no layout leaves its way's
/// proof of one standing, filling it no more ([`Plan::prove_shapes`];
/// `KATAAN_JIT_A64UNBAKED=0` makes such a site's way prove no layout; read
/// once per process).
fn unbaked_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64UNBAKED").is_none_or(|v| v != "0"))
}

/// At most this many ways per body (each one store after every call).
pub(super) const MAX_WAYS: usize = 8;

/// What a way's fill proved of its receiver beyond the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Family {
    /// An ordinary shaped object without the host-exotic flag (a property
    /// site: `GetProp`, `GetMethod`, `SetProp`, `InitProp`).
    Obj,
    /// A `Cell::Array` without side-table state (an element site: `GetKey`,
    /// `SetKey`, `ArrayLen`).
    Arr,
    /// A `Cell::Box`, a captured variable's binding cell (`CellGet`,
    /// `CellSet`; `NewBox` fills the way of the box it makes). A cell's
    /// kind changes only in Rust code, as an object's family does.
    Cell,
}

/// How one site uses the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Site {
    /// Its way's key word (`fp`-relative); the slot address is the next
    /// word.
    pub(super) key: i64,
    /// Compare the receiver with the way's key first (a hit skips the walk
    /// and the family's checks).
    pub(super) check: bool,
    /// Record the walked receiver in the way (a later site checks it).
    pub(super) fill: bool,
    /// The layout every site of its way compiles in, if they all compile
    /// in the same one ([`Plan::prove_shapes`]): the way then only ever
    /// holds an object of that layout, so a hit needs no compare.
    pub(super) shape: Option<u64>,
}

/// A body's plan: how many ways it uses and each op's site.
#[derive(Default)]
pub(super) struct Plan {
    pub(super) ways: usize,
    pub(super) sites: Vec<Option<Site>>,
}

impl Plan {
    /// Op `pc`'s site, if it uses the cache.
    pub(super) fn site(&self, pc: usize) -> Option<Site> {
        self.sites.get(pc).copied().flatten()
    }

    /// Marks the ways whose sites (of `ops`) all compile in one layout
    /// (`baked(pc)`: the shape word op `pc`'s code compares its receiver
    /// with, x86-64's `recv_cache::shape_ways`), each site's
    /// [`Site::shape`]. Such a way only ever holds an object of that
    /// layout:
    ///
    /// - each of its sites fills it only once the receiver's shape compared
    ///   equal (`a64_generic`'s `prop_slot_at`);
    /// - an object's shape changes only in Rust code (behind a call, which
    ///   empties every way) or in an inline add (`a64_obj`'s commit, after
    ///   which the emitter empties every such way: the add may be to an
    ///   object such a way holds, `A64Assembler::clear_after_adds`, which
    ///   compares the way's slot word with the object's).
    ///
    /// So a hit on it, at a site compiling in that layout, needs no shape
    /// compare. A property site that compiles in no layout (one cold when
    /// the body was compiled: the reads after a loop, a guard's fallback)
    /// takes no part: it may still check the way (a hit's object is of the
    /// way's layout, which its own cache then compares), but it does not
    /// fill it. Returns the ways' key words (`fp`-relative).
    pub(super) fn prove_shapes(
        &mut self,
        ops: &[Op],
        baked: &dyn Fn(usize) -> Option<u64>,
    ) -> Vec<i64> {
        // Per key: `None` no site yet, `Some(None)` mixed, `Some(Some(s))`.
        let mut per: Vec<(i64, Option<Option<u64>>)> = Vec::new();
        // (The property sites of no layout: they fill no proved way.)
        let mut unbaked = Vec::new();
        for (pc, site) in self.sites.iter().enumerate() {
            let Some(s) = site else { continue };
            // (A guard fills its way only with an object of the way's
            // layout: it proves none.)
            if guard_recv(ops, pc).is_some() {
                continue;
            }
            let b = match ops.get(pc).and_then(site_recv) {
                Some((_, Family::Obj)) => match baked(pc) {
                    Some(b) => Some(b),
                    None if unbaked_enabled() => {
                        unbaked.push(pc);
                        continue;
                    }
                    None => None,
                },
                _ => None,
            };
            let at = match per.iter().position(|e| e.0 == s.key) {
                Some(i) => i,
                None => {
                    per.push((s.key, None));
                    per.len() - 1
                }
            };
            per[at].1 = match (per[at].1, b) {
                (None, b) => Some(b),
                (Some(Some(x)), Some(b)) if x == b => Some(Some(x)),
                _ => Some(None),
            };
        }
        for s in self.sites.iter_mut().flatten() {
            s.shape = per
                .iter()
                .find(|e| e.0 == s.key)
                .and_then(|e| e.1)
                .flatten();
        }
        for pc in unbaked {
            if let Some(s) = self.sites.get_mut(pc).and_then(Option::as_mut)
                && s.shape.is_some()
            {
                s.fill = false;
            }
        }
        per.iter()
            .filter(|e| matches!(e.1, Some(Some(_))))
            .map(|e| e.0)
            .collect()
    }
}

/// The receiver register and family of a site whose fast path walks it.
fn site_recv(op: &Op) -> Option<(Reg, Family)> {
    match *op {
        Op::GetProp { obj, .. }
        | Op::GetMethod { obj, .. }
        | Op::SetProp { obj, .. }
        | Op::SetPropStrict { obj, .. }
        | Op::InitProp { obj, .. } => Some((obj, Family::Obj)),
        Op::GetKey { obj, .. } | Op::SetKey { obj, .. } | Op::SetKeyStrict { obj, .. } => {
            Some((obj, Family::Arr))
        }
        Op::ArrayLen { arr, .. } => Some((arr, Family::Arr)),
        Op::CellGet { cell, .. } | Op::CellSet { cell, .. } if cell_ways_enabled() => {
            Some((cell, Family::Cell))
        }
        _ => None,
    }
}

/// Whether binding cells have ways ([`Family::Cell`];
/// `KATAAN_JIT_A64CELLWAY=0` turns them off; read once per process).
pub(super) fn cell_ways_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64CELLWAY").is_none_or(|v| v != "0"))
}

/// A fill-only site of a family besides its walking sites: an inlined
/// call's guard that walks its receiver ([`guard_recv`], [`Family::Obj`])
/// and a `NewBox`, whose box is in hand once made ([`Family::Cell`]).
fn fill_recv(ops: &[Op], pc: usize) -> Option<(Reg, Family)> {
    match ops.get(pc)? {
        Op::NewBox { dst } if cell_ways_enabled() => Some((*dst, Family::Cell)),
        _ => Some((guard_recv(ops, pc)?, Family::Obj)),
    }
}

/// The receiver register of an inlined call's guard (`Op::InlineGuard`,
/// `a64_inline`) at `pc` that identifies its callee by walking it: a
/// method call's or an inherited accessor's, whose walk proves the object
/// family ([`Family::Obj`]) and so fills a way for the inlined body's own
/// sites on its `this` (a fill-only site: it never checks).
pub(super) fn guard_recv(ops: &[Op], pc: usize) -> Option<Reg> {
    let Some(&Op::InlineGuard { call, callee, .. }) = ops.get(pc) else {
        return None;
    };
    match ops.get(call)? {
        Op::CallMethod { recv, .. } if *recv == callee => Some(callee),
        Op::GetProp { obj, .. } | Op::SetProp { obj, .. } | Op::SetPropStrict { obj, .. }
            if *obj == callee =>
        {
            Some(callee)
        }
        _ => None,
    }
}

/// Whether `op`'s fast path makes no call (its slow path may: the plan is
/// a guess of the profit, every hit is checked).
fn calm(op: &Op) -> bool {
    matches!(
        op,
        Op::InlineGuard { .. }
            | Op::InlineLeave
            | Op::LoadConst { .. }
            | Op::Move { .. }
            | Op::Jump { .. }
            | Op::GetProp { .. }
            | Op::GetMethod { .. }
            | Op::SetProp { .. }
            | Op::SetPropStrict { .. }
            | Op::InitProp { .. }
            | Op::GetKey { .. }
            | Op::SetKey { .. }
            | Op::SetKeyStrict { .. }
            | Op::ArrayLen { .. }
            | Op::CellGet { .. }
            | Op::CellSet { .. }
            | Op::CheckTdz { .. }
            | Op::RequireObjectCoercible { .. }
            | Op::Lt { .. }
            | Op::Compare { .. }
            | Op::StrictEq { .. }
            | Op::StrEqConst { .. }
            | Op::Add { .. }
            | Op::AddValue { .. }
            | Op::Sub { .. }
            | Op::Mul { .. }
            | Op::Div { .. }
            | Op::Mod { .. }
            | Op::Neg { .. }
            | Op::PlainPrims { .. }
            | Op::LoadGlobal { .. }
            | Op::StoreGlobal { .. }
            | Op::NewBox { .. }
            | Op::Step { .. }
            | Op::ToNumeric { .. }
            | Op::ValueBin { .. }
    )
}

/// [`calm`] for op `pc` of `ops`, where a `JumpIfFalse` and a `Not` are
/// calm: `ToBoolean` of a boolean, `undefined`, `null`, a Number and an
/// ordinary object or a function is decided inline (only a string's or
/// another cell's is a helper call).
fn calm_at(ops: &[Op], pc: usize) -> bool {
    match ops[pc] {
        Op::JumpIfFalse { .. } | Op::Not { .. } => true,
        ref op => calm(op),
    }
}

/// Whether `op` may write register `r`: the destination of the ops that
/// write only that, nothing for a store or a test, else (conservatively)
/// every register it names.
fn writes(op: &Op, r: Reg) -> bool {
    match *op {
        Op::LoadConst { dst, .. }
        | Op::Move { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::CellGet { dst, .. }
        | Op::Lt { dst, .. }
        | Op::Compare { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::StrEqConst { dst, .. }
        | Op::Add { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::Neg { dst, .. }
        | Op::Not { dst, .. }
        | Op::PlainPrims { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::Step { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::NewBox { dst } => dst == r,
        // (A call writes its result only: the callee's own registers are
        // another window.)
        Op::CallMethod { dst, .. }
        | Op::CallValue { dst, .. }
        | Op::CallWithMethod { dst, .. }
        | Op::CallKey { dst, .. }
        | Op::Construct { dst, .. } => dst == r,
        // (A guard writes its result and its callee's captures into the
        // inlined body's registers; a leave nothing.)
        Op::InlineGuard {
            dst, caps, n_caps, ..
        } => dst == r || (caps <= r && u32::from(r) < u32::from(caps) + u32::from(n_caps)),
        Op::InlineLeave => false,
        Op::Jump { .. }
        | Op::JumpIfFalse { .. }
        | Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::InitProp { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::CellSet { .. }
        | Op::CheckTdz { .. }
        | Op::StoreGlobal { .. }
        | Op::RequireObjectCoercible { .. } => false,
        _ => {
            let hit = core::cell::Cell::new(false);
            crate::bytecode::op_for_each_reg(op, &|x| hit.set(hit.get() || x == r));
            hit.get()
        }
    }
}

/// Plans the ways of a body of `ops` whose ways start at `[fp + base]`
/// (see the module docs); `entries` are its entries besides pc `0` and its
/// branch targets.
pub(super) fn plan(ops: &[Op], entries: &[usize], base: i64) -> Plan {
    let n = ops.len();
    let mut target = vec![false; n + 1];
    let mut loop_end: Vec<Option<usize>> = vec![None; n + 1];
    for (pc, op) in ops.iter().enumerate() {
        match *op {
            Op::Jump { target: t }
            | Op::JumpIfFalse { target: t, .. }
            | Op::PushHandler { target: t, .. } => {
                if let Some(x) = target.get_mut(t) {
                    *x = true;
                }
                if t <= pc && !matches!(op, Op::PushHandler { .. }) {
                    loop_end[t] = Some(loop_end[t].map_or(pc, |e: usize| e.max(pc)));
                }
            }
            _ => {}
        }
    }
    for &e in entries {
        if let Some(x) = target.get_mut(e) {
            *x = true;
        }
    }
    let mut check = vec![false; n];
    // Whether a site's fill is some later check's (a checking site
    // refills on its own miss path anyway).
    let mut needed = vec![false; n];
    // What is known: a receiver and the site that walked it (`None`: the
    // loop's own sites, carried round its back-edge).
    let mut known: Vec<((Reg, Family), Option<usize>)> = Vec::new();
    for (pc, op) in ops.iter().enumerate() {
        if target[pc] {
            known.clear();
            // A loop header: what its sites walk on registers the loop never
            // writes, carried round the back-edge (when the loop made no
            // call meanwhile: a call empties the ways, and the check then
            // just misses and walks; `KATAAN_JIT_A64RECVLOOP=0` carries them
            // only round a loop whose fast paths make no call).
            if let Some(end) = loop_end[pc]
                && (loop_carry_enabled() || (pc..=end).all(|q| calm_at(ops, q)))
            {
                // (Each receiver once, then one pass over the loop for the
                // registers it writes: at most `CANDS` of them, the rest as
                // before.)
                const CANDS: usize = 16;
                let mut cands = [(0 as Reg, Family::Obj); CANDS];
                let mut n = 0;
                for o in &ops[pc..=end] {
                    if let Some(rf) = site_recv(o)
                        && !cands[..n].contains(&rf)
                        && !known.iter().any(|k| k.0 == rf)
                    {
                        if n < CANDS {
                            cands[n] = rf;
                            n += 1;
                        } else if !ops[pc..=end].iter().any(|w| writes(w, rf.0)) {
                            known.push((rf, None));
                        }
                    }
                }
                let mut written = 0u32;
                for w in &ops[pc..=end] {
                    for (i, &(r, _)) in cands[..n].iter().enumerate() {
                        if written & (1 << i) == 0 && writes(w, r) {
                            written |= 1 << i;
                        }
                    }
                }
                for (i, &rf) in cands[..n].iter().enumerate() {
                    if written & (1 << i) == 0 {
                        known.push((rf, None));
                    }
                }
            }
        }
        if let Some(rf) = site_recv(op) {
            match known.iter().find(|k| k.0 == rf) {
                Some(&(_, filler)) => {
                    check[pc] = true;
                    if let Some(p) = filler {
                        needed[p] = true;
                    }
                }
                None => known.push((rf, Some(pc))),
            }
        }
        if calm_at(ops, pc) {
            known.retain(|&((r, _), _)| !writes(op, r));
        } else {
            known.clear();
        }
        // (A fill-only site's receiver, after what it writes: a `NewBox`'s
        // register holds its new box.)
        if let Some(rf) = fill_recv(ops, pc)
            && !known.iter().any(|k| k.0 == rf)
        {
            known.push((rf, Some(pc)));
        }
    }
    // The receivers some site checks, the most checked first.
    let mut counts: Vec<((Reg, Family), usize)> = Vec::new();
    for (pc, op) in ops.iter().enumerate() {
        if let (true, Some(rf)) = (check[pc], site_recv(op)) {
            match counts.iter_mut().find(|(x, _)| *x == rf) {
                Some((_, c)) => *c += 1,
                None => counts.push((rf, 1)),
            }
        }
    }
    counts.sort_by_key(|c| core::cmp::Reverse(c.1));
    counts.truncate(MAX_WAYS);
    let sites = ops
        .iter()
        .enumerate()
        .map(|(pc, op)| {
            let rf = site_recv(op).or_else(|| fill_recv(ops, pc))?;
            let way = counts.iter().position(|(x, _)| *x == rf)?;
            Some(Site {
                key: base + 16 * way as i64,
                check: check[pc],
                fill: check[pc] || needed[pc],
                shape: None,
            })
        })
        .collect();
    Plan {
        ways: counts.len(),
        sites,
    }
}

/// With the receiver's bits in `x9`: `x14` = its heap slot, of the site's
/// family. Through the site's way when it checks and its key is the
/// receiver's, else by `walk_checks` (the walk and the family's checks,
/// which leave on their own labels), after which the way is filled.
/// Clobbers what `walk_checks` does and `x10`, `x11`.
pub(super) fn emit(
    a: &mut A64Assembler,
    site: Option<Site>,
    walk_checks: &mut dyn FnMut(&mut A64Assembler),
) {
    let Some(s) = site else {
        walk_checks(a);
        return;
    };
    let walked = a.new_label();
    if s.check {
        let walk = a.new_label();
        a.ldr(10, FP, s.key);
        a.mvn(11, 9);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, walk);
        a.ldr(14, FP, s.key + 8);
        a.b(walked);
        a.bind(walk);
    }
    walk_checks(a);
    if s.fill {
        a.mvn(11, 9);
        a.str(11, FP, s.key);
        a.str(14, FP, s.key + 8);
    }
    a.bind(walked);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nanbox::NanBox;

    fn get(dst: Reg, obj: Reg, key: &str) -> Op {
        Op::GetProp {
            dst,
            obj,
            key: key.into(),
        }
    }

    #[test]
    fn a_second_read_of_one_object_checks() {
        let ops = [get(1, 0, "x"), get(2, 0, "y"), Op::Return { src: 2 }];
        let p = plan(&ops, &[], 64);
        assert_eq!(p.ways, 1);
        assert_eq!(
            p.site(0),
            Some(Site {
                key: 64,
                check: false,
                fill: true,
                shape: None,
            })
        );
        assert_eq!(
            p.site(1),
            Some(Site {
                key: 64,
                check: true,
                fill: true,
                shape: None,
            })
        );
    }

    #[test]
    fn a_write_or_a_call_ends_what_is_known() {
        let ops = [
            get(1, 0, "x"),
            Op::LoadConst {
                dst: 0,
                value: NanBox::undefined(),
            },
            get(2, 0, "y"),
            Op::Return { src: 2 },
        ];
        let p = plan(&ops, &[], 64);
        assert_eq!(p.ways, 0);
        assert_eq!(p.site(2), None);
    }

    #[test]
    fn a_calm_loop_carries_its_receivers() {
        let ops = [
            get(1, 0, "x"),
            get(2, 0, "y"),
            Op::Lt { dst: 3, a: 1, b: 2 },
            Op::JumpIfFalse { cond: 3, target: 0 },
            Op::Return { src: 2 },
        ];
        let p = plan(&ops, &[], 64);
        assert_eq!(
            p.site(0),
            Some(Site {
                key: 64,
                check: true,
                fill: true,
                shape: None,
            })
        );
        assert_eq!(
            p.site(1),
            Some(Site {
                key: 64,
                check: true,
                fill: true,
                shape: None,
            })
        );
    }

    #[test]
    fn a_calling_loop_carries_its_invariant_receivers() {
        let ops = [
            get(1, 0, "x"),
            Op::CallValue {
                dst: 2,
                callee: 1,
                args: alloc::vec![],
                name: None,
            },
            get(3, 0, "y"),
            Op::Jump { target: 0 },
        ];
        let p = plan(&ops, &[], 64);
        // (Its first site checks the way the last iteration filled.)
        assert!(p.site(0).is_some_and(|s| s.check));
    }

    #[test]
    fn a_new_box_fills_the_way_its_cell_sites_check() {
        let ops = [
            Op::NewBox { dst: 0 },
            Op::LoadConst {
                dst: 1,
                value: NanBox::number(1.0),
            },
            Op::CellSet { cell: 0, src: 1 },
            Op::CellGet { dst: 2, cell: 0 },
            Op::Return { src: 2 },
        ];
        let p = plan(&ops, &[], 64);
        assert!(p.site(0).is_some_and(|s| s.fill && !s.check));
        assert!(p.site(2).is_some_and(|s| s.check));
        assert!(p.site(3).is_some_and(|s| s.check));
    }

    #[test]
    fn an_unbaked_site_keeps_a_ways_layout_but_fills_none() {
        let ops = [
            get(1, 0, "x"),
            get(2, 0, "y"),
            get(3, 0, "z"),
            Op::Return { src: 3 },
        ];
        let mut p = plan(&ops, &[], 64);
        // (Sites 0 and 1 compile in one layout; site 2 none.)
        let ways = p.prove_shapes(&ops, &|pc| (pc < 2).then_some(0x1000));
        assert_eq!(ways, [64]);
        assert!(p.site(1).is_some_and(|s| s.shape == Some(0x1000) && s.fill));
        assert!(
            p.site(2)
                .is_some_and(|s| s.shape == Some(0x1000) && s.check && !s.fill)
        );
    }
}
