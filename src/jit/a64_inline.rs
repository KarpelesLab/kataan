//! **Inlined calls** in the aarch64 baseline body: the x86-64 tier's
//! `Op::InlineGuard` / `Op::InlineLeave` (`super::inline`, whose splice of
//! the callee's bytecode into the caller's is shared) lowered for this
//! backend.
//!
//! The body compiles the spliced copy of its function's bytecode
//! (`inline::expand`) exactly as it compiles any bytecode, with its pcs
//! mapped back where they cross into the interpreter: an on-stack entry is
//! one of the function's own loop headers (an inlined callee's loop is
//! never one), a suspension records the function's own pc, a handler its
//! own catch pc. The body keeps the maps (`JitProto::pc_map`), which a stack
//! trace reads to name the inlined activations an op runs in
//! (`JitProto::inline_chain`) and which a back-edge's exit request
//! consults (`jit_tier::wants_to_leave` never leaves at an inlined header).
//!
//! **The guard** identifies the callee as the call op's own sequence would
//! — a register's value, a method through the call op's chain cache, an
//! inherited accessor through the entries the property op's slow path
//! records (`MethodSite::fill_get` / `fill_set`), the function whose body a
//! `new` runs as the site's `jit_construct_info` reports it (which also
//! makes the `this` the construct starts with) —
//! as the VM closure of the inlined function (its key, `function id |
//! capture count << 32`), and checks the native call sequence's limits
//! (the depths, one realm, the native stack, this window on the register
//! stack and room for the header); then the activation is **pending**: the
//! callee value in a frame word, its captures loaded into the inlined
//! body's registers, `dst` `true`. Anything else is `false`, nothing else
//! changed: the call op after the guard's ways makes the call. The guard
//! makes no call (but a `new`'s, to its leaf, before the activation is
//! pending: as the construct's own sequence, before its header).
//!
//! **Materialization.** A pending activation lacks only what the call
//! sequence would have pushed — its native-call header on the register
//! stack and the depth counts — which only Rust code can observe. So every
//! call emitted inside the inlined body (`blr`, through the assembler's
//! pre-call hook, `super::a64::PreCall`) first tests the activation's
//! header slot and, while it is empty, calls the site's stub, which pushes
//! the header and the arguments and counts the depths exactly as
//! `a64_generic::emit_native_call` does at its commit, preserving every
//! register. (A native call sequence in the body runs the hook before it
//! reads the register stack.) Nothing between the guard and that first
//! call can change what the header would hold: the arguments are the
//! caller's registers, which the inlined body never writes, and the stack
//! top and the depths only move in Rust code.
//!
//! **The end.** `Op::InlineLeave` pops a materialized header (and restores
//! the depths) as the call sequence does after its callee returns, and
//! empties the slot; a pending one needs nothing. A throw out of the
//! inlined body (only a helper call can throw, so the activation is
//! materialized then) ends it at the body's throw exit, before the
//! handlers are consulted.
//!
//! **Levels.** An inlined callee's own calls may be inlined in turn
//! (`inline::Candidate::nested`, three levels at most): an inner body runs
//! inside the outer one, whose activation may still be pending when the
//! inner guard hits. Each level has its own header and callee words; an
//! inner stub first materializes the enclosing activation (if it is not
//! yet), so the headers lie outermost first on the register stack, and
//! the leaves and the throw exit pop them innermost first. Every guard
//! checks the limits for as many activations as the body has levels.
//!
//! **Calls from an inlined body** that inlined nothing are the native call
//! sequence (`a64_generic::emit_native_call`), as on x86-64: its pre-call
//! hook makes the enclosing activations concrete before it reads the
//! register stack, and a stack capture tells which inlined copy made the
//! call by the caller's registers at its call sites (the copies share
//! their registers, but each passes its own arguments:
//! `jit_tier::native_path`). Any other call (a spread's, a `super(…)`'s)
//! is the interpreter's, whose helper notes the site exactly; such a call
//! costs more than the call inlining saved, so a site whose body would
//! still make one — but for an inner guard's fallback, a built-in the body
//! serves in line, or a call on the way to a `throw` — is left out
//! ([`heavy_sites`]). (`KATAAN_JIT_A64INLCALL=0`: every call from an
//! inlined body is the interpreter's, [`native_calls_enabled`].) A
//! compiled callee's call sites tell an inlining caller what they called
//! (`JitProto::a64_call_hints`), from which its own calls' callees are
//! found.
//!
//! Which sites a body inlines here ([`site_ok`], [`callee_ok`]): method
//! calls, calls of a value, of a method read before their arguments and of
//! a computed key's, with spread arguments, property reads and writes of
//! getters and setters (inherited, or the receiver's own), and `new` and
//! `super(…)` of constructors (a derived class's of the one shape
//! `inline::construct_ok` takes), at up to three levels. Every
//! other site keeps its call. `KATAAN_JIT_A64INL=0` turns inlining off
//! here.

// Only an aarch64 build runs this (the emitter is built and tested
// everywhere).
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use super::Label;
use super::a64::{A64Assembler, Cond, FP, IP0, IP1, SP, ZR};
use super::a64_generic::{CTX, Layout, REGS, slot};
use crate::nanbox::NanBox;
use crate::nbvm::{FnProto, Op, Reg};
use alloc::vec::Vec;

/// Whether the aarch64 body inlines calls (`KATAAN_JIT_A64INL=0` turns it
/// off; read once per process).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64INL").is_none_or(|v| v != "0"))
}

/// Whether a call site of this kind gets its callee inlined here: a method
/// call, a call of a value, a call of a method read before its arguments
/// or of a computed key's (`recv[key](…)`, which `inline::expand` splits
/// into the element read and the call of what it read), a call with
/// spread arguments (`f(...a)`, which it splits into the spread into
/// registers, `Op::SpreadInto`, and the plain call of them, its guard's
/// fallback a `CallWithMethod`), a property read or write that calls an
/// inherited getter or setter, and `new` and `super(…)` with their
/// arguments in registers (`Op::SuperCallArgs`) of a constructor — a
/// derived one's of the one shape `inline::construct_ok` takes, whose
/// `this` starts unbound and which its own `super(…)` binds.
#[must_use]
pub(super) fn site_ok(op: &Op) -> bool {
    matches!(
        op,
        Op::CallMethod { .. }
            | Op::CallValue { .. }
            | Op::CallWithMethod { .. }
            | Op::CallKey { .. }
            | Op::CallSpreadPlain { .. }
            | Op::GetProp { .. }
            | Op::SetProp { .. }
            | Op::SetPropStrict { .. }
            | Op::Construct { .. }
            | Op::SuperCallArgs { .. }
    )
}

/// Whether `p`'s body may be inlined here: one `inline::expand` takes but
/// for a proper tail call's (whose `inline::untail` this backend leaves
/// out). Which calls its spliced body may still make is [`spliced`]'s
/// choice ([`heavy_sites`]).
#[must_use]
pub(super) fn callee_ok(p: &FnProto) -> bool {
    !p.ops
        .iter()
        .any(|o| matches!(o, Op::TailCallValue { .. } | Op::InlineGuard { .. }))
}

/// The candidates `pick` names at the call `op` that this backend inlines
/// ([`site_ok`], [`callee_ok`]), each with those of its own call sites it
/// inlines in turn (`inline::Candidate::nested`, two levels deeper at
/// most), filtered alike.
pub(super) fn filter<'a>(
    op: &Op,
    cands: Vec<super::inline::Candidate<'a>>,
) -> Vec<super::inline::Candidate<'a>> {
    if !site_ok(op) {
        return Vec::new();
    }
    let construct = matches!(op, Op::Construct { .. } | Op::SuperCallArgs { .. });
    cands
        .into_iter()
        .filter(|c| callee_ok(c.proto) && (construct || !c.proto.derived))
        .map(|mut c| {
            let proto = c.proto;
            let nested = core::mem::take(&mut c.nested);
            c.nested = nested
                .into_iter()
                .filter_map(|(pc, n)| {
                    let site = proto.ops.get(pc)?;
                    let mut kept = filter(site, alloc::vec![n]);
                    (kept.len() == 1).then(|| (pc, kept.remove(0)))
                })
                .collect();
            c
        })
        .collect()
}

/// Whether call op `op` is one the body serves with no call when its
/// callee is the built-in its key names (an inline `Math` function, a
/// direct static built-in, an array's `push` / `pop` / `shift`, a
/// collection's method, a string's, a `DataView` accessor) or runs through
/// the built-in's own loop (`a.map(f)`, …): not worth leaving uninlined a
/// callee for, as a script callee's call would be.
fn lean_call(op: &Op) -> bool {
    let (Op::CallMethod { key, args, .. } | Op::CallWithMethod { key, args, .. }) = op else {
        return false;
    };
    super::a64_math::of(key, args.len()).is_some()
        || super::direct_call::kind_of(key, args.len()).is_some()
        || super::a64_str::call_code(key, args).is_some()
        || crate::nbexec::dv_access_for(key.as_bytes()).is_some()
        || crate::nbvm::array_hof::hof_for(key.as_bytes()).is_some()
        || matches!(
            key.as_str(),
            "push" | "pop" | "shift" | "get" | "set" | "has" | "add" | "delete"
        )
}

/// Whether a call an inlined body makes by the native call sequence is that
/// sequence (as on x86-64), the enclosing activations made concrete first
/// by the pre-call hook (`KATAAN_JIT_A64INLCALL=0`: the interpreter's, and
/// a site whose body would make one is not inlined; read once per
/// process).
pub(super) fn native_calls_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64INLCALL").is_none_or(|v| v != "0"))
}

/// Whether call op `op` is made by the native call sequence (from an
/// inlined body too, [`native_calls_enabled`]): a call of a value, of a
/// method read first, of a computed key's method, a method call, a `new`.
fn native_call(op: &Op) -> bool {
    matches!(
        op,
        Op::CallMethod { .. }
            | Op::CallValue { .. }
            | Op::CallWithMethod { .. }
            | Op::CallKey { .. }
            | Op::Construct { .. }
    )
}

/// Whether `op` makes a call (of a value, a method, a constructor, a
/// computed key's method or with spread arguments).
fn is_call(op: &Op) -> bool {
    matches!(
        op,
        Op::CallMethod { .. }
            | Op::CallValue { .. }
            | Op::CallWithMethod { .. }
            | Op::CallKey { .. }
            | Op::CallSpreadPlain { .. }
            | Op::CallSpread { .. }
            | Op::Construct { .. }
            | Op::ConstructSpread { .. }
            | Op::SuperCallArgs { .. }
            | Op::SuperCall { .. }
    )
}

/// The function's own pcs of the inlined sites whose bodies (at any level)
/// make a call that is none of: the fallback of an inner guard (a callee
/// that was inlined in turn), a [`lean_call`], one on a straight path to a
/// `throw` (the `new RangeError(…)` of a validation), or one the native
/// call sequence makes ([`native_call`], [`native_calls_enabled`]). Such a
/// call runs as the interpreter's, which would cost more than the call
/// inlining saved.
fn heavy_sites(ops: &[Op], plan: &Plan) -> Vec<usize> {
    let fallback = |pc: usize| plan.guards.iter().any(|g| g.call == pc);
    let throws = |pc: usize| {
        for o in ops.iter().skip(pc + 1) {
            match o {
                Op::Throw { .. } => return true,
                Op::Jump { .. }
                | Op::JumpIfFalse { .. }
                | Op::Return { .. }
                | Op::InlineGuard { .. }
                | Op::InlineLeave => return false,
                _ => {}
            }
        }
        false
    };
    let mut out = Vec::new();
    for (pc, op) in ops.iter().enumerate() {
        let Some(mut g) = plan.region.get(pc).copied().flatten() else {
            continue;
        };
        if !is_call(op)
            || fallback(pc)
            || lean_call(op)
            || throws(pc)
            || (native_calls_enabled() && native_call(op))
        {
            continue;
        }
        while let Some(p) = plan.guards.get(g as usize).and_then(|x| x.parent) {
            g = p;
        }
        let own = plan
            .guards
            .get(g as usize)
            .map_or(usize::MAX, |x| plan.own(x.pc));
        if own != usize::MAX && !out.contains(&own) {
            out.push(own);
        }
    }
    out
}

/// Where an inlined call's callee comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Src {
    /// A register's value (`CallValue`, `CallWithMethod`).
    Reg(Reg),
    /// The receiver's method through the call op's chain cache: the
    /// receiver register, and the call op's index among the body's
    /// `CallMethod` ops (its `Sites::call_methods` entry).
    Method(Reg, usize),
    /// The receiver's inherited getter (a property read) or setter (a
    /// write) through the read's or write's accessor site (its
    /// `Sites::accessors` entry, which its slow path fills): the receiver
    /// register.
    Accessor(Reg),
    /// `new` of the constructor register's value (also its `new.target`),
    /// or a `super(…)` of it (its `new.target` the op's, see
    /// [`Guard::sup`]): the site's construct record or its
    /// `jit_construct_info` reports the function whose body runs and makes
    /// the `this` the construct starts with (a derived constructor's
    /// unbound).
    Construct(Reg),
}

/// One inlined call's guard (an `Op::InlineGuard` of the body).
#[derive(Clone, Debug)]
pub(crate) struct Guard {
    /// The guard's pc.
    pub pc: usize,
    /// Its `InlineLeave`'s pc.
    pub leave: usize,
    /// The pc of the call op it falls back to.
    pub call: usize,
    /// Where its callee comes from.
    pub src: Src,
    /// The call's argument registers (the header's arguments).
    pub args: Vec<Reg>,
    /// Whether the guard lies in a loop of the body (a backward branch's
    /// span), where its proof ([`Proof`]) pays.
    pub in_loop: bool,
    /// Its inlining level: `1`, or (inside the inlined body of `parent`,
    /// `inline::Candidate::nested`) `2` or `3`.
    pub level: u8,
    pub parent: Option<u32>,
    /// How a polymorphic site's ways share one identification ([`Share`]).
    pub share: Option<Share>,
    /// A [`Src::Accessor`] guard's call is a write (it calls a setter).
    pub setter: bool,
    /// A [`Src::Construct`] guard's call is a `super(…)`
    /// (`Op::SuperCallArgs`): its `new.target` register, and the caller's
    /// `this` register its result binds (which must be unbound).
    pub sup: Option<(Reg, Reg)>,
    /// A [`Src::Construct`] guard's inlined constructor is a derived one:
    /// its body's own `super(…)` binds the `this` the guard leaves unbound.
    /// (Its function, `key`'s, fixes that: a record that names it says the
    /// same.)
    pub derived: bool,
}

/// A polymorphic site's ways (`Op::InlineGuard::poly`), whose guards run in
/// a row — each later way is reached only by the miss of the one before —
/// identify the callee once: the first way leaves the callee it found (its
/// key, its captures' pointer and the value, or no key when it found no VM
/// closure or the limits do not hold) in the body's [`PolySlots`], which
/// the later ways only compare their keys with. (They are read right after
/// they are written, by the same site's next guards: one set of words
/// serves every site.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Share {
    /// The first way: identifies, and leaves what it found.
    First,
    /// A later way: takes what the first left.
    Later,
}

/// Whether the later-way guard at `pc` (of a polymorphic site) is reached
/// only by the miss of the previous way's guard of the same call (the test
/// right after it): the op before it is the previous way's closing jump,
/// and nothing else branches to it.
fn chained(ops: &[Op], pc: usize) -> bool {
    let Some(Op::InlineGuard { call, poly, .. }) = ops.get(pc) else {
        return false;
    };
    let Some(prev) = (0..pc).rev().find(|&g| {
        matches!(ops[g], Op::InlineGuard { call: c, poly: p, .. } if c == *call && p + 1 == *poly)
    }) else {
        return false;
    };
    let Op::InlineGuard { dst, .. } = ops[prev] else {
        return false;
    };
    matches!(ops.get(prev + 1), Some(Op::JumpIfFalse { target, cond }) if *target == pc && *cond == dst)
        && matches!(
            pc.checked_sub(1).and_then(|p| ops.get(p)),
            Some(Op::Jump { .. })
        )
        && !ops.iter().enumerate().any(|(j, o)| {
            j != prev + 1
                && matches!(o, Op::Jump { target } | Op::JumpIfFalse { target, .. }
                    | Op::PushHandler { target, .. } if *target == pc)
        })
}

/// The frame words a polymorphic site's first way leaves its callee in
/// ([`Share`], `fp`-relative): its key (all ones for none: no key is), its
/// captures' pointer and its value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PolySlots {
    pub key: i64,
    pub caps: i64,
    pub callee: i64,
}

impl PolySlots {
    /// The frame bytes they take.
    pub(crate) const BYTES: i32 = 32;

    /// At frame offset `base`.
    #[must_use]
    pub(crate) fn at(base: i64) -> Self {
        Self {
            key: base,
            caps: base + 8,
            callee: base + 16,
        }
    }
}

/// A spliced body's inlined calls, as the emitter lowers them.
pub(crate) struct Plan {
    /// Per body pc (and one past the end): the function's own pc, or
    /// `u32::MAX` inside an inlined body (`inline::Expanded::orig_of`).
    pub orig_of: Vec<u32>,
    /// The guards, in op order.
    pub guards: Vec<Guard>,
    /// Per body pc: the guard (its index in `guards`) whose inlined body
    /// holds the op — reached only past that guard's hit, before its leave.
    pub region: Vec<Option<u32>>,
    /// Per body pc: the guard there, if any.
    pub guard_at: Vec<Option<u32>>,
    /// Per body pc: the guard whose `InlineLeave` is there, if any.
    pub leave_at: Vec<Option<u32>>,
    /// The deepest level of the guards ([`Guard::level`]).
    pub levels: u8,
    /// The most arguments any guard's call passes: every guard checks
    /// room for that many (so a proof of one is a proof of all).
    pub max_argc: usize,
}

impl Plan {
    /// The plan of the spliced bytecode `ops` (`orig_of` its own pcs), or
    /// `None` when it has a guard this backend does not lower: an inlined
    /// body more than [`MAX_LEVELS`] deep, or a call kind other than
    /// [`site_ok`]'s. Every inlined body is its guard, the test of its
    /// result, then its ops, then its one leave (`inline::expand`), so
    /// guards and leaves nest as brackets.
    #[must_use]
    pub(crate) fn new(ops: &[Op], orig_of: Vec<u32>) -> Option<Self> {
        if orig_of.len() != ops.len() + 1 {
            return None;
        }
        let n = ops.len();
        let mut guards: Vec<Guard> = Vec::new();
        let mut region = alloc::vec![None; n];
        let mut guard_at = alloc::vec![None; n];
        let mut leave_at = alloc::vec![None; n];
        // (Each call op's index among the `CallMethod` ops.)
        let mut cmethod = alloc::vec![usize::MAX; n];
        let mut k = 0;
        for (pc, op) in ops.iter().enumerate() {
            if matches!(op, Op::CallMethod { .. }) {
                cmethod[pc] = k;
                k += 1;
            }
        }
        // The open guards, outermost first: (index, first pc of its body).
        let mut open: Vec<(u32, usize)> = Vec::new();
        for (pc, op) in ops.iter().enumerate() {
            // (The innermost body whose ops have begun: a guard and the
            // test after it are its enclosing body's.)
            region[pc] = open
                .iter()
                .rev()
                .find(|&&(_, from)| from <= pc)
                .map(|&(g, _)| g);
            match *op {
                Op::InlineGuard {
                    call,
                    callee,
                    ref args,
                    dst,
                    poly,
                    ..
                } => {
                    if !matches!(ops.get(pc + 1), Some(Op::JumpIfFalse { cond, .. }) if *cond == dst)
                        || open.len() >= MAX_LEVELS
                    {
                        return None;
                    }
                    let src = match ops.get(call)? {
                        Op::CallValue { callee: c, .. } | Op::CallWithMethod { callee: c, .. }
                            if *c == callee =>
                        {
                            Src::Reg(callee)
                        }
                        Op::CallMethod { recv, .. } if *recv == callee => {
                            Src::Method(callee, cmethod[call])
                        }
                        Op::GetProp { obj, .. }
                        | Op::SetProp { obj, .. }
                        | Op::SetPropStrict { obj, .. }
                            if *obj == callee =>
                        {
                            Src::Accessor(callee)
                        }
                        Op::Construct { ctor, .. } | Op::SuperCallArgs { ctor, .. }
                            if *ctor == callee =>
                        {
                            Src::Construct(callee)
                        }
                        _ => return None,
                    };
                    let sup = match ops.get(call)? {
                        Op::SuperCallArgs {
                            new_target, this, ..
                        } => Some((*new_target, *this)),
                        _ => None,
                    };
                    let g = u32::try_from(guards.len()).ok()?;
                    guard_at[pc] = Some(g);
                    let in_loop = ops.iter().enumerate().any(|(b, o)| {
                        matches!(o, Op::Jump { target } | Op::JumpIfFalse { target, .. }
                            if *target <= pc && pc <= b)
                    });
                    guards.push(Guard {
                        pc,
                        leave: usize::MAX,
                        call,
                        src,
                        args: args.clone(),
                        in_loop,
                        level: u8::try_from(open.len() + 1).ok()?,
                        parent: open.last().map(|&(p, _)| p),
                        share: match (poly & 0xff, poly >> 8) {
                            (_, 0 | 1) => None,
                            (0, _) => Some(Share::First),
                            _ if chained(ops, pc) => Some(Share::Later),
                            _ => None,
                        },
                        setter: matches!(
                            ops.get(call),
                            Some(Op::SetProp { .. } | Op::SetPropStrict { .. })
                        ),
                        sup,
                        derived: false,
                    });
                    open.push((g, pc + 2));
                }
                Op::InlineLeave => {
                    let (g, _) = open.pop()?;
                    guards.get_mut(g as usize)?.leave = pc;
                    leave_at[pc] = Some(g);
                    region[pc] = open.last().map(|&(p, _)| p);
                }
                _ => {}
            }
        }
        if !open.is_empty() {
            return None;
        }
        // (A construct whose body binds its `this` by a `super(…)` of its
        // own is a derived constructor's.)
        for (gi, g) in guards.iter_mut().enumerate() {
            let this = match ops.get(g.pc) {
                Some(Op::InlineGuard { caps, n_caps, .. }) if *n_caps > 0 => caps + n_caps - 1,
                _ => continue,
            };
            g.derived = matches!(g.src, Src::Construct(_))
                && ops.iter().enumerate().any(|(pc, o)| {
                    region[pc] == u32::try_from(gi).ok()
                        && matches!(o, Op::SuperCallArgs { this: t, .. } if *t == this)
                });
        }
        let max_argc = guards.iter().map(|g| g.args.len()).max().unwrap_or(0);
        let levels = guards.iter().map(|g| g.level).max().unwrap_or(0);
        Some(Self {
            orig_of,
            guards,
            region,
            guard_at,
            leave_at,
            levels,
            max_argc,
        })
    }

    /// Whether a polymorphic site's ways share their identification
    /// ([`Share`]): the body then keeps [`PolySlots`].
    #[must_use]
    pub(crate) fn shares(&self) -> bool {
        self.guards.iter().any(|g| g.share == Some(Share::First))
    }

    /// The guards' proofs ([`Proof`]), the words from frame offset `base`
    /// on (at most `budget` bytes, and [`MAX_PROOFS`]): those of the
    /// guards in loops. Returns them and the bytes they take.
    #[must_use]
    pub(crate) fn proofs(&self, base: i64, budget: i64) -> (Vec<Option<Proof>>, i64) {
        let mut at = base;
        let mut n = 0;
        let proofs = self
            .guards
            .iter()
            .map(|g| {
                if g.share == Some(Share::Later) {
                    return None;
                }
                let layout = layout_proofs_enabled();
                let bytes = match g.src {
                    Src::Reg(_) => 16,
                    Src::Method(..) | Src::Accessor(_) if layout => 48,
                    Src::Method(..) | Src::Accessor(_) => 32,
                    // (Its `this` is made each time: the proof covers the
                    // record's checks and the limits, `emit_guard`.)
                    Src::Construct(_) if super::a64_obj::enabled() && g.sup.is_none() => 16,
                    Src::Construct(_) => return None,
                };
                if !g.in_loop || n == MAX_PROOFS || at + bytes > base + budget || !proofs_enabled()
                {
                    return None;
                }
                n += 1;
                let p = Proof {
                    key: at,
                    caps: at + 8,
                    holder: at + 16,
                    method: at + 24,
                    shape: (bytes == 48).then_some(at + 32),
                    proto: at + 40,
                };
                at += bytes;
                Some(p)
            })
            .collect();
        (proofs, at - base)
    }

    /// Each inlined `new`'s **fresh** words (`a64_obj::emit_note_fresh`),
    /// from frame offset `base` on (at most `budget` bytes, and
    /// [`MAX_FRESH`] of them): the object its guard allocated inline, whose
    /// adds in its body then skip what only Rust code changes of a fresh
    /// object (`a64_obj::emit_add`). Returns them and the bytes they take.
    #[must_use]
    pub(crate) fn fresh(&self, base: i64, budget: i64) -> (Vec<Option<i64>>, i64) {
        let mut at = base;
        let fresh = self
            .guards
            .iter()
            .map(|g| {
                if !matches!(g.src, Src::Construct(_))
                    || !super::a64_obj::enabled()
                    || (at - base) / 16 == MAX_FRESH as i64
                    || at + 16 > base + budget
                {
                    return None;
                }
                at += 16;
                Some(at - 16)
            })
            .collect();
        (fresh, at - base)
    }

    /// The function's own pc of body pc `pc` (`usize::MAX` inside an
    /// inlined body).
    #[must_use]
    pub(crate) fn own(&self, pc: usize) -> usize {
        match self.orig_of.get(pc) {
            Some(&p) if p != u32::MAX => p as usize,
            _ => usize::MAX,
        }
    }
}

/// The frame words of a body's inlined calls (`fp`-relative), per
/// inlining level: the materialized header's address (all ones while none
/// is: no address, and the bits of no value), and the active activation's
/// callee value (the header's second word), written by its guard before
/// anything reads it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Slots {
    base: i64,
    pub levels: u8,
}

impl Slots {
    /// The frame bytes they take (with the limits word's).
    pub(crate) fn bytes(&self) -> i32 {
        16 * i32::from(self.levels) + 16
    }

    /// The **limits** word: nonzero while a guard's check of the call
    /// sequence's limits holds — set when one passes, emptied by the
    /// prologue and after every call (`A64Assembler::clear_after_calls`).
    /// Every guard of a body checks the same limits (for the body's largest
    /// argument count and its deepest level, `emit_guard`), and only Rust
    /// code, behind a call, changes what they read (the depths, the stacks,
    /// the realm), so while the word is set a guard skips its own check — a
    /// guard whose proof misses (a closure of the same function with other
    /// captures, `fs[i](r)`) still decodes its callee, no more.
    #[must_use]
    pub(crate) fn limits(&self) -> i64 {
        self.base + 16 * i64::from(self.levels)
    }

    /// At frame offset `base`, for `levels` levels.
    #[must_use]
    pub(crate) fn at(base: i64, levels: u8) -> Self {
        Self { base, levels }
    }

    /// Level `level`'s header slot (`1` the outermost).
    #[must_use]
    pub(crate) fn hdr(&self, level: u8) -> i64 {
        self.base + 16 * i64::from(level.max(1) - 1)
    }

    /// Level `level`'s callee slot.
    #[must_use]
    pub(crate) fn callee(&self, level: u8) -> i64 {
        self.hdr(level) + 8
    }
}

/// The most inlining levels a body has (`inline::Candidate::nested`: a
/// callee's calls, and theirs).
pub(crate) const MAX_LEVELS: usize = 3;

/// The empty header slot.
const EMPTY: u64 = u64::MAX;

/// At most this many guards keep a proof (each one store after every call).
pub(crate) const MAX_PROOFS: usize = 8;

/// At most this many inlined `new`s keep fresh words (each one store after
/// every call).
pub(crate) const MAX_FRESH: usize = 4;

/// Whether guards keep proofs (`KATAAN_JIT_A64INLPROOF=0` turns them off;
/// read once per process).
fn proofs_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64INLPROOF").is_none_or(|v| v != "0"))
}

/// Whether a method's or accessor's guard proof also records the layout it
/// found the method through ([`Proof::shape`]; `KATAAN_JIT_A64LAYOUTPROOF=0`
/// turns it off; read once per process).
fn layout_proofs_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64LAYOUTPROOF").is_none_or(|v| v != "0"))
}

/// A guard's **proof** (the x86-64 tier's run-proved guards): frame words
/// (`fp`-relative) recording what its last full identification found. The
/// key, the bitwise NOT of the callee value's bits (a [`Src::Reg`] guard)
/// or of the receiver's ([`Src::Method`]), is emptied by the prologue and
/// after every call (`A64Assembler::clear_after_calls`); the emptied key,
/// `0`, is the NOT of `u64::MAX`, no value's bits. While the key holds a
/// value no Rust code has run since that identification, so nothing it
/// checked can have changed but what compiled code itself changes: the
/// depths, the stack top, the realm, the heap and every object's layout,
/// `[[Prototype]]` and accessors move only in Rust code (this body stores
/// only into existing data slots). So the same callee value is the same
/// closure of `key`'s function with its captures at `caps` and the limits
/// hold (each guard checks room for the body's largest argument count);
/// for a method, the same receiver finds its method in the same holder
/// slot (`holder`), whose value compiled code may store, so that value is
/// compared with the one found (`method`).
///
/// A method's or an inherited accessor's proof also records the **layout**
/// its last identification found the method through (`shape`, `proto`:
/// the receiver's shape word and `[[Prototype]]` when the entry that hit
/// was an inherited one, else `0`), emptied with the key and on every
/// failed identification (x86-64's `GuardMemo`, kept in the frame): while
/// it holds, no Rust code has run since either, so another receiver of
/// that layout with no accessors of its own finds the method in the same
/// holder slot too — the receiver a loop makes afresh each iteration
/// (`v = v.add(d)`) skips the lookup and the callee's decode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Proof {
    pub key: i64,
    pub caps: i64,
    pub holder: i64,
    pub method: i64,
    pub shape: Option<i64>,
    pub proto: i64,
}

/// The prologue's part: no activation materialized. Clobbers `x9`.
pub(crate) fn emit_prologue(a: &mut A64Assembler, s: &Slots) {
    a.mov_imm(9, EMPTY);
    for level in 1..=s.levels {
        a.str(9, FP, s.hdr(level));
    }
    if limits_proofs_enabled() {
        a.str(ZR, FP, s.limits());
    }
}

/// Whether a body keeps an activation limits proof ([`emit_limits`];
/// `KATAAN_JIT_A64ACTLIM=0` checks every limit at every call; read once per
/// process).
pub(crate) fn act_limits_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64ACTLIM").is_none_or(|v| v != "0"))
}

/// Room below the stack pointer the activation limits proof asks for past
/// the thread's limit: a `new`'s call sequence calls with the slot of its
/// `this` (16 bytes) below the body's stack pointer.
const ACT_SP_MARGIN: i64 = 64;

/// The limits of a native call sequence (and of an inlined call's guard):
/// a nested call (`ctx.call_depth != 0`, as `call_compiled_with` requires)
/// under both depth limits with `extra` more activations, no realm being
/// built, the native stack above its limit, this window on the register
/// stack and room under the stack's limit for `room` bytes above its top
/// (plus `x17` with `plus_x17`), else to `fail`. At most `counted` of the
/// inlined activations enclosing the code are counted in the context's
/// depth here (materialized). Leaves `x11` = the realm,
/// `x0` / `x2` = the context's and the realm's depths, `x4` = the register
/// stack, `x6` = its top and `x7` = the top plus the room; clobbers `x1`,
/// `x3`, `x5`.
///
/// With the body's **activation limits proof** (`A64Assembler::act_limits`:
/// a frame word every entry's prologue empties, which calls keep), most of
/// that holds for the activation's whole life once one check passed with a
/// margin. The window and the stack pointer at a call site are the
/// activation's own (a `new`'s `this` slot aside, [`ACT_SP_MARGIN`]), the
/// thread's stack limit is fixed while it runs, and the depths at any site
/// are the activation's own plus its inlined activations materialized
/// there (at most the body's levels), every call restoring them before it
/// returns. So a check that finds the context's depth above `counted`
/// (the activation's own, then, nonzero) and both depths the margin below
/// the limit proves the depth limits for every later site and guard of
/// the activation (the margin twice the body's levels: a guard counts its
/// pending levels on top of the materialized ones); later checks then test
/// only the realm guard (a callee may have built a realm) and the room (a
/// collection may have pulled the stack's limit down). A check that passes
/// without the margin still calls, proving nothing.
pub(crate) fn emit_limits(
    a: &mut A64Assembler,
    l: &Layout,
    (extra, counted): (i64, i64),
    (room, plus_x17): (i64, bool),
    fail: Label,
) {
    use super::call_seq::{STACK_BASE, STACK_LIMIT, STACK_SP_LIMIT, STACK_TOP};
    let act = a.act_limits().filter(|_| act_limits_enabled());
    let have_top = a.new_label();
    let proved = a.new_label();
    a.ldr(11, CTX, i64::from(l.realm));
    a.ldr(0, CTX, i64::from(l.call_depth));
    a.ldr(2, 11, i64::from(l.total_depth));
    a.ldr(4, CTX, i64::from(l.stack));
    if let Some((w, _)) = act {
        a.ldr(3, FP, w);
        a.cbnz(3, proved);
    }
    a.cbz(0, fail);
    a.ldr(1, 11, i64::from(l.max_depth));
    if extra > 0 {
        a.add_imm(3, 0, extra);
        a.cmp(3, 1);
    } else {
        a.cmp(0, 1);
    }
    a.b_cond(Cond::Hs, fail);
    if extra > 0 {
        a.add_imm(3, 2, extra);
        a.cmp(3, 1);
    } else {
        a.cmp(2, 1);
    }
    a.b_cond(Cond::Hs, fail);
    a.ldrb(3, 11, i64::from(l.multi_realm));
    a.cbnz(3, fail);
    a.ldr(5, 4, i64::from(STACK_SP_LIMIT));
    a.mov_sp(6, SP);
    a.cmp(6, 5);
    a.b_cond(Cond::Lo, fail);
    a.ldr(5, 4, i64::from(STACK_BASE));
    a.cmp(REGS, 5);
    a.b_cond(Cond::Lo, fail);
    a.ldr(6, 4, i64::from(STACK_TOP));
    a.cmp(REGS, 6);
    a.b_cond(Cond::Hs, fail);
    if let Some((w, margin)) = act {
        // (The proof, when the activation's own depth is nonzero and the
        // margin holds too.)
        a.cmp_imm(0, counted);
        a.b_cond(Cond::Ls, have_top);
        a.add_imm(3, 0, margin);
        a.cmp(3, 1);
        a.b_cond(Cond::Hs, have_top);
        a.add_imm(3, 2, margin);
        a.cmp(3, 1);
        a.b_cond(Cond::Hs, have_top);
        a.mov_sp(3, SP);
        a.sub_imm(3, 3, ACT_SP_MARGIN);
        a.ldr(5, 4, i64::from(STACK_SP_LIMIT));
        a.cmp(3, 5);
        a.b_cond(Cond::Lo, have_top);
        a.mov_imm(3, 1);
        a.str(3, FP, w);
        a.b(have_top);
        a.bind(proved);
        a.ldrb(3, 11, i64::from(l.multi_realm));
        a.cbnz(3, fail);
        a.ldr(6, 4, i64::from(STACK_TOP));
    }
    a.bind(have_top);
    a.ldr(5, 4, i64::from(STACK_LIMIT));
    a.add_imm(7, 6, room);
    if plus_x17 {
        a.add(7, 7, 17);
    }
    a.cmp(7, 5);
    a.b_cond(Cond::Hi, fail);
}

/// Whether a body's guards share the proof of their limits ([`Slots::limits`];
/// `KATAAN_JIT_A64LIMITS=0` turns it off; read once per process).
pub(crate) fn limits_proofs_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64LIMITS").is_none_or(|v| v != "0"))
}

/// A [`Src::Construct`] guard's call site (the construct op's), its leaf
/// (`jit_construct_info`) and its fresh words, if it keeps them
/// (`a64_obj::emit_note_fresh`).
#[derive(Clone, Copy)]
pub(crate) struct Ctor {
    pub site: u64,
    pub info: u64,
    pub fresh: Option<i64>,
}

/// The chain-cache walk of the body (`a64_generic`'s: with `x14` the
/// receiver's slot, the method in `x9` and to `hit`, else to `other` or
/// `lookup`) and its arena walk (`x14` = the slot of the handle in `x9`,
/// else to the label).
pub(crate) struct Walks<'a> {
    pub walk: &'a dyn Fn(&mut A64Assembler, Label),
    pub chain: &'a super::a64_direct::ChainWays<'a>,
    /// The receiver cache's way the guard's walk of its receiver fills for
    /// the inlined body's sites on it (`a64_recv::guard_recv`), if any.
    pub way: Option<super::a64_recv::Site>,
    /// A polymorphic method site's first way: its ways' memos (the address
    /// of its [`PolyMemos`]) and each way's callee key, in way order.
    pub memos: Option<(u64, &'a [u64])>,
}

/// One way's memo of a polymorphic method site ([`PolyMemos`]): the
/// method-site entry (`props::MethodEntry`) whose lookup last found the
/// way's callee on an inherited data property (`entry`, `0` while empty),
/// the receiver's `[[Prototype]]` then, the callee value's bits, its
/// captures' pointer and the prototype epoch it was recorded at.
///
/// While the epoch is still `stamp` no heap cell moved since (every swap
/// bumps it), so the bits still name that closure and its captures are
/// still at `caps`. A receiver of the entry's shape (which the entry's own
/// reference keeps alive, so its word is no other shape's) with no
/// accessors of its own, whose `[[Prototype]]` is the entry's, at the
/// entry's stamp, finds the method in the entry's holder slot (the
/// chain-cache walk's reasoning, `a64_generic`'s `chain_ways`): if the
/// slot still holds the memo's bits, the callee is identified with no
/// lookup of the ways and no decode. Unlike a guard's proof, it survives
/// calls: everything it relies on is checked each time.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct PolyMemo {
    pub entry: u64,
    pub proto: u64,
    pub bits: u64,
    pub caps: u64,
    pub stamp: u64,
}

impl PolyMemo {
    const EMPTY: Self = Self {
        entry: 0,
        proto: 0,
        bits: 0,
        caps: 0,
        stamp: 0,
    };
}

/// A polymorphic method site's ways' memos (see [`PolyMemo`]), one per way.
pub(crate) type PolyMemos = [PolyMemo; crate::ic::CalleeHint::POLY_MAX];

/// An empty [`PolyMemos`].
pub(crate) const POLY_MEMOS_EMPTY: PolyMemos = [PolyMemo::EMPTY; crate::ic::CalleeHint::POLY_MAX];

/// Whether a polymorphic method site's first way keeps its ways' memos
/// ([`PolyMemo`]; `KATAAN_JIT_A64POLYMEMO=0` turns them off; read once per
/// process).
pub(crate) fn poly_memos_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_A64POLYMEMO").is_none_or(|v| v != "0"))
}

/// Whether the guard `op` (at `pc` of `ops`) is a polymorphic method site's
/// first way, which keeps its ways' memos ([`PolyMemo`]).
pub(crate) fn keeps_poly_memos(ops: &[Op], pc: usize) -> bool {
    let Some(&Op::InlineGuard {
        call, callee, poly, ..
    }) = ops.get(pc)
    else {
        return false;
    };
    let ways = usize::from(poly >> 8);
    poly_memos_enabled()
        && poly & 0xff == 0
        && (2..=crate::ic::CalleeHint::POLY_MAX).contains(&ways)
        && matches!(ops.get(call), Some(Op::CallMethod { recv, .. }) if *recv == callee)
}

/// With `x14` the slot of the receiver in register `recv`, walked and of
/// the object family (an ordinary shaped object of no host-exotic flag):
/// the guard's receiver-cache way filled (`Walks::way`) — for a way of a
/// proved layout (`a64_recv::Site::shape`) only with an object of that
/// layout. Clobbers `x10`, `x11`.
fn fill_way(a: &mut A64Assembler, l: &Layout, way: Option<super::a64_recv::Site>, recv: Reg) {
    let Some(w) = way.filter(|w| w.fill) else {
        return;
    };
    let skip = a.new_label();
    if let Some(shape) = w.shape {
        a.ldr(10, 14, i64::from(l.off_shape));
        a.mov_wide(11, shape);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, skip);
    }
    a.ldr(10, REGS, slot(recv));
    a.mvn(10, 10);
    a.str(10, FP, w.key);
    a.str(14, FP, w.key + 8);
    a.bind(skip);
}

/// [`fill_way`] with the bitwise NOT of the receiver's bits in register
/// `not` (kept). Clobbers `x11`, `x12`.
fn fill_way_not(a: &mut A64Assembler, l: &Layout, way: Option<super::a64_recv::Site>, not: u8) {
    let Some(w) = way.filter(|w| w.fill) else {
        return;
    };
    let skip = a.new_label();
    if let Some(shape) = w.shape {
        a.ldr(11, 14, i64::from(l.off_shape));
        a.mov_wide(12, shape);
        a.cmp(11, 12);
        a.b_cond(Cond::Ne, skip);
    }
    a.str(not, FP, w.key);
    a.str(14, FP, w.key + 8);
    a.bind(skip);
}

/// Emits guard `g` (`Op::InlineGuard { dst, key, caps, n_caps, .. }`): see
/// the module docs. `ms` is the call op's method site for a
/// [`Src::Method`] guard, the accessor site for a [`Src::Accessor`] one,
/// and for a [`Src::Construct`] one `ctor` its [`Ctor`]; `room` the argument count whose header room it
/// checks, for `levels` activations; `proof` its proof words, if it keeps
/// one. On a hit, `dst` =
/// `true` and to `hit` (the inlined body); else `dst` = `false` and to
/// `miss` (the call). With `fused` (the test of `dst` right after the
/// guard is emitted as these branches, and nothing else reads it), `dst`
/// is not written.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_guard(
    a: &mut A64Assembler,
    l: &Layout,
    g: &Guard,
    (dst, key, caps, n_caps): (Reg, u64, Reg, u16),
    (ms, room, proof): (u64, usize, Option<Proof>),
    levels: u8,
    (ctor, poly): (Option<Ctor>, Option<PolySlots>),
    s: &Slots,
    walks: &Walks<'_>,
    (hit, miss, fused): (Label, Label, bool),
) {
    use super::call_seq::FRAME_HEADER;
    let fail = a.new_label();
    let proven = a.new_label();
    // A polymorphic site's later way: the callee its first way found, the
    // limits it checked (`Share`).
    let later = g.share == Some(Share::Later) && poly.is_some();
    let first = g.share == Some(Share::First) && poly.is_some();
    let early = if first { a.new_label() } else { fail };
    // A `super(…)`'s `this` must be unbound (else the call op runs the
    // super constructor and throws). (A polymorphic site's first way that
    // misses here leaves no callee for the later ways: `early`.)
    if let Some((_, t)) = g.sup {
        a.ldr(10, REGS, slot(t));
        a.mov_imm(11, NanBox::tdz().to_bits());
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, early);
    }
    if let (true, Some(ps)) = (later, poly) {
        a.ldr(10, FP, ps.key);
        a.mov_wide(11, key);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, fail);
        a.ldr(12, FP, ps.caps);
        a.ldr(9, FP, ps.callee);
    } else {
        // (A polymorphic site's first way: where its ways' memos identified
        // the callee, `emit_poly_memos`.)
        let memo_hit = a.new_label();
        let mut memo_noted: Option<(i64, i64)> = None;
        // 0. The proof: the same callee value (a method: the same receiver,
        //    whose holder still holds the method found) since the last call.
        if let Some(p) = proof {
            let full = a.new_label();
            let r = match g.src {
                Src::Reg(c) | Src::Method(c, _) | Src::Accessor(c) | Src::Construct(c) => c,
            };
            a.ldr(9, REGS, slot(r));
            a.mvn(10, 9);
            a.ldr(11, FP, p.key);
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, full);
            if let Src::Method(..) | Src::Accessor(_) = g.src {
                a.ldr(15, FP, p.holder);
                a.ldr(9, 15, 0);
                a.ldr(10, FP, p.method);
                a.cmp(9, 10);
                a.b_cond(Cond::Ne, full);
            }
            if let (Src::Construct(_), Some(Ctor { site, fresh, .. })) = (g.src, ctor) {
                // (A construct's proof covers its record's checks, made
                // with no Rust code run since: `this` is allocated afresh,
                // its prototype read where compiled code may store it — or,
                // for a derived constructor's record, left unbound.)
                if g.derived {
                    a.mov_imm(13, NanBox::tdz().to_bits());
                } else {
                    a.mov_wide(13, site);
                    super::a64_obj::emit_record_proto(a, full);
                    super::a64_obj::emit_alloc_object(a, l, full);
                    if let Some(f) = fresh {
                        super::a64_obj::emit_note_fresh(a, f);
                    }
                    a.mov(13, 0);
                }
            }
            a.ldr(12, FP, p.caps);
            a.b(proven);
            a.bind(full);
            if let (Some(sh), Src::Method(recv, _) | Src::Accessor(recv)) = (p.shape, g.src) {
                // 0b. The layout proof: a receiver of the layout the last
                //     identification found the method through (an ordinary
                //     shaped object, not host-exotic, with no accessors of
                //     its own), since the last call, its holder still
                //     holding the method found.
                let deep = a.new_label();
                let no_acc = a.new_label();
                a.ldr(11, FP, sh);
                a.cbz(11, deep);
                a.ldr(9, REGS, slot(recv));
                (walks.walk)(a, deep);
                super::a64_generic::emit_object_family(a, l, true, deep);
                if l.off_proto == l.off_shape + 8 && p.proto == sh + 8 {
                    // (The shape word and `[[Prototype]]` as a pair, against
                    // the proof's pair.)
                    a.ldp(10, 12, 14, l.off_shape);
                    a.ldp(11, 13, FP, sh as i32);
                    a.cmp(10, 11);
                    a.ccmp(12, 13, 0, Cond::Eq);
                    a.b_cond(Cond::Ne, deep);
                } else {
                    a.ldr(10, 14, i64::from(l.off_shape));
                    a.ldr(11, FP, sh);
                    a.cmp(10, 11);
                    a.b_cond(Cond::Ne, deep);
                    a.ldr(10, 14, i64::from(l.off_proto));
                    a.ldr(11, FP, p.proto);
                    a.cmp(10, 11);
                    a.b_cond(Cond::Ne, deep);
                }
                a.ldr(10, 14, i64::from(l.off_extra));
                a.cbz(10, no_acc);
                a.ldr(10, 10, i64::from(l.extra_rare));
                a.cbz(10, no_acc);
                a.ldr(10, 10, i64::from(l.rare_acc_len));
                a.cbnz(10, deep);
                a.bind(no_acc);
                a.ldp(15, 10, FP, p.holder as i32);
                a.ldr(9, 15, 0);
                a.cmp(9, 10);
                a.b_cond(Cond::Ne, deep);
                // (This receiver's identity proof from here, and its way.)
                a.ldr(10, REGS, slot(recv));
                a.mvn(10, 10);
                a.str(10, FP, p.key);
                fill_way_not(a, l, walks.way, 10);
                a.ldr(12, FP, p.caps);
                a.b(proven);
                a.bind(deep);
            }
        }
        // 1. The callee value, in x9 (a method's holder slot address in x8).
        match g.src {
            Src::Reg(c) => a.ldr(9, REGS, slot(c)),
            Src::Method(recv, _) => {
                // (A hosted run's chain cache, as the call op's lookup.)
                let got = a.new_label();
                a.ldrb(10, CTX, i64::from(l.hosted));
                a.cbz(10, early);
                a.ldr(9, REGS, slot(recv));
                (walks.walk)(a, early);
                // (A polymorphic site's first way: its ways' memos first.)
                if let (true, Some(m)) = (first, walks.memos) {
                    emit_poly_memos(a, l, m, (memo_hit, early));
                    if let Some(sh) = proof.and_then(|p| p.shape.map(|sh| (sh, p.proto))) {
                        memo_noted = Some(sh);
                    }
                }
                (walks.chain)(a, ms, (got, early, early));
                a.bind(got);
                a.mov(8, 15);
                fill_way(a, l, walks.way, recv);
                if let (true, Some(_)) = (first, walks.memos) {
                    // (For the memo: the receiver's `[[Prototype]]`, and the
                    // entry that hit, `x3`, kept.)
                    a.ldr(6, 14, i64::from(l.off_proto));
                }
                // (The layout, when the entry that hit, `x3`, is an
                // inherited one.)
                if let Some(sh) = proof.and_then(|p| p.shape.map(|sh| (sh, p.proto))) {
                    use super::props::entry_off as E;
                    let own = a.new_label();
                    let noted = a.new_label();
                    a.ldr_w(10, 3, i64::from(E::DEPTH));
                    a.cbz(10, own);
                    note_layout(a, l, sh);
                    a.b(noted);
                    a.bind(own);
                    a.str(ZR, FP, sh.0);
                    a.bind(noted);
                }
            }
            Src::Accessor(recv) => {
                let got = a.new_label();
                a.ldrb(10, CTX, i64::from(l.hosted));
                a.cbz(10, early);
                a.ldr(9, REGS, slot(recv));
                (walks.walk)(a, early);
                emit_accessor_lookup(a, l, (ms, g.setter), (got, early));
                a.bind(got);
                a.mov(8, 15);
                fill_way(a, l, walks.way, recv);
                // (The layout, when an entry hit: `x3` is the entry, `0`
                // when the own-accessor memo did.)
                if let Some(sh) = proof.and_then(|p| p.shape.map(|sh| (sh, p.proto))) {
                    let own = a.new_label();
                    let noted = a.new_label();
                    a.cbz(3, own);
                    note_layout(a, l, sh);
                    a.b(noted);
                    a.bind(own);
                    a.str(ZR, FP, sh.0);
                    a.bind(noted);
                }
            }
            Src::Construct(_) => {}
        }
        // 2. The VM closure of `key`'s function: x12 = its captures. (A
        //    construct: the function whose body the site's construct info
        //    reports, with its captures, and the `this` it made, in x13.)
        let identified = a.new_label();
        if let (Src::Construct(c), Some(Ctor { site, info, fresh })) = (g.src, ctor) {
            // (A `super(…)`'s `new.target` is its own register's.)
            let nt = g.sup.map(|(nt, _)| nt);
            if super::a64_obj::enabled() {
                // The site's construct record, for this very constructor
                // (its own key): `this` allocated inline (`a64_obj`) — a
                // derived constructor's left unbound — and the guard
                // proved by the record (`x8` = 1).
                let leaf = a.new_label();
                let derived = a.new_label();
                let made = a.new_label();
                a.ldr(9, REGS, slot(c));
                super::a64_obj::emit_construct_record(
                    a,
                    (site, nt),
                    Some(key),
                    (g.derived.then_some(derived), leaf),
                );
                super::a64_obj::emit_alloc_object(a, l, leaf);
                if let Some(f) = fresh {
                    super::a64_obj::emit_note_fresh(a, f);
                }
                a.mov(13, 0);
                a.b(made);
                a.bind(derived);
                a.mov_imm(13, NanBox::tdz().to_bits());
                a.bind(made);
                super::a64_obj::emit_record_caps(a, site);
                a.ldr(9, REGS, slot(c));
                a.mov_imm(8, 1);
                a.b(identified);
                a.bind(leaf);
            }
            a.sub_imm(SP, SP, 16);
            a.mov(0, CTX);
            a.ldr(1, REGS, slot(c));
            match nt {
                Some(r) => a.ldr(2, REGS, slot(r)),
                None => a.mov(2, 1),
            }
            a.mov_sp(3, SP);
            a.mov_wide(4, site);
            a.call_abs(info);
            a.ldr(13, SP, 0);
            a.add_imm(SP, SP, 16);
            a.mov_wide(11, key);
            a.cmp(0, 11);
            a.b_cond(Cond::Ne, early);
            a.mov(12, 1);
            a.ldr(9, REGS, slot(c));
            // (The leaf's `this`: no record proved the guard, `x8` = 0.)
            a.mov_imm(8, 0);
            a.b(identified);
        }
        let caps_heap = a.new_label();
        let have_caps = a.new_label();
        a.mov_imm(10, NanBox::handle(0).to_bits());
        a.cmp(9, 10);
        a.b_cond(Cond::Lo, early);
        a.ldr(11, CTX, i64::from(l.realm));
        a.ldr(12, 11, i64::from(l.heap_ptr));
        a.ldr(13, 11, i64::from(l.heap_len));
        a.mov_w(14, 9);
        a.cmp(14, 13);
        a.b_cond(Cond::Hs, early);
        super::a64_generic::emit_slot_addr(a, l, (14, 14, 12, 15));
        a.ldrb(10, 14, i64::from(l.off_cell_tag));
        a.cmp_imm(10, i64::from(l.vmfn_disc));
        a.b_cond(Cond::Ne, early);
        a.ldrb(11, 14, i64::from(l.off_vmfn_caps_inline_len));
        a.cmp_imm(11, i64::from(crate::cell::ARRAY_ON_HEAP));
        a.b_cond(Cond::Eq, caps_heap);
        a.add_imm(12, 14, i64::from(l.off_vmfn_caps_inline));
        a.b(have_caps);
        a.bind(caps_heap);
        a.ldr(12, 14, i64::from(l.off_vmfn_caps_ptr));
        a.ldr(11, 14, i64::from(l.off_vmfn_caps_len));
        a.bind(have_caps);
        a.ldr_w(10, 14, i64::from(l.off_vmfn_func));
        a.add_shifted(10, 10, 11, super::a64::Shift::Lsl, 32);
        match (first, poly) {
            // (A polymorphic site's first way: the callee for the later ways
            // too, before its own key is compared, past the limits.)
            (true, Some(ps)) => {
                if let (Src::Method(..), Some(m)) = (g.src, walks.memos) {
                    // The way whose key it has memoizes it, when the entry
                    // that found it (`x3`) is an inherited one.
                    fill_poly_memo(a, m);
                    let stash = a.new_label();
                    a.b(stash);
                    a.bind(memo_hit);
                    // (Its layout, for this way's layout proof; then its
                    // key where the lookup's leaves it.)
                    if let Some(sh) = memo_noted {
                        note_layout(a, l, sh);
                    }
                    a.mov(10, 4);
                    a.bind(stash);
                }
                a.str(10, FP, ps.key);
                a.str(12, FP, ps.caps);
                a.str(9, FP, ps.callee);
            }
            _ => {
                a.mov_wide(11, key);
                a.cmp(10, 11);
                a.b_cond(Cond::Ne, early);
            }
        }
        a.bind(identified);
        // 3. The call sequence's limits: a nested call under both depth
        //    limits, no realm being built, the native stack above its limit,
        //    this window on the register stack and room for the header — for
        //    as many activations as the body's levels (`levels`: an inner one
        //    may find the outer ones pending, which its materialization pushes
        //    first), so that one guard's checks are every guard's.
        let extra = i64::from(levels.max(1) - 1);
        let hdr_bytes =
            8 * i64::from(levels.max(1)) * (FRAME_HEADER + room.max(g.args.len())) as i64;
        // (Unless they were checked since the last call: `Slots::limits`.)
        let limits_ok = a.new_label();
        let shared = limits_proofs_enabled() && g.args.len() <= room;
        if shared {
            a.ldr(11, FP, s.limits());
            a.cbnz(11, limits_ok);
        }
        // (The enclosing levels may be materialized, counted in the
        // context's depth, or pending.)
        emit_limits(
            a,
            l,
            (extra, i64::from(g.level) - 1),
            (hdr_bytes, false),
            early,
        );
        if shared {
            a.mov_imm(11, 1);
            a.str(11, FP, s.limits());
            a.bind(limits_ok);
        }
        if first {
            a.mov_wide(11, key);
            a.cmp(10, 11);
            a.b_cond(Cond::Ne, fail);
        }
        // (Proved from here until the next call: a construct's only when
        // its record did, `x8`.)
        if let Some(p) = proof {
            let r = match g.src {
                Src::Reg(c) | Src::Method(c, _) | Src::Accessor(c) | Src::Construct(c) => c,
            };
            let unproved = a.new_label();
            match g.src {
                Src::Method(..) | Src::Accessor(_) => {
                    a.str(8, FP, p.holder);
                    a.str(9, FP, p.method);
                }
                Src::Construct(_) => a.cbz(8, unproved),
                Src::Reg(_) => {}
            }
            a.str(12, FP, p.caps);
            a.ldr(10, REGS, slot(r));
            a.mvn(10, 10);
            a.str(10, FP, p.key);
            a.bind(unproved);
        }
    }
    // 4. Pending: the callee kept for the header, the captures in the
    //    inlined body's registers.
    a.bind(proven);
    a.str(9, FP, s.callee(g.level));
    // (A construct's last one is its `this`.)
    let construct = matches!(g.src, Src::Construct(_));
    let n_loaded = n_caps - u16::from(construct);
    for i in 0..n_loaded {
        a.ldr(10, 12, 8 * i64::from(i));
        a.str(10, REGS, slot(caps + i));
    }
    if construct {
        a.str(13, REGS, slot(caps + n_loaded));
    }
    if !fused {
        a.mov_imm(10, NanBox::boolean(true).to_bits());
        a.str(10, REGS, slot(dst));
    }
    a.b(hit);
    if let (true, Some(ps)) = (first, poly) {
        // (No callee for the later ways.)
        a.bind(early);
        a.mov_imm(10, EMPTY);
        a.str(10, FP, ps.key);
    }
    a.bind(fail);
    // (A failed identification proves no layout.)
    if let Some(sh) = proof.and_then(|p| p.shape) {
        a.str(ZR, FP, sh);
    }
    if !fused {
        a.mov_imm(10, NanBox::boolean(false).to_bits());
        a.str(10, REGS, slot(dst));
    }
    a.b(miss);
}

/// A polymorphic method site's first way's look at its ways' memos
/// (`memos`: their address and the ways' keys; see [`PolyMemo`]), with
/// `x14` the walked receiver's slot (and `x9` its bits): the receiver must
/// be an ordinary shaped object, not host-exotic, with no accessors of its
/// own (else to `fail`, as the lookup would); then a way's memo whose entry
/// still finds its callee for this receiver gives `x9` = the callee, `x4`
/// = its key, `x12` = its captures and `x8` = the holder slot's address,
/// to `hit`; else on (no memo holds). Clobbers `x3..x7`, `x10..x12`,
/// `x15`.
fn emit_poly_memos(
    a: &mut A64Assembler,
    l: &Layout,
    (memos, keys): (u64, &[u64]),
    (hit, fail): (Label, Label),
) {
    use super::props::entry_off as E;
    let none = a.new_label();
    let no_acc = a.new_label();
    super::a64_generic::emit_object_family(a, l, true, fail);
    a.ldr(10, 14, i64::from(l.off_extra));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.extra_rare));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.rare_acc_len));
    // (Accessors of its own: the lookup's to tell.)
    a.cbnz(10, none);
    a.bind(no_acc);
    // x5 = the shape, x6 = the `[[Prototype]]`, x7 = the epoch.
    a.ldr(5, 14, i64::from(l.off_shape));
    a.ldr(6, 14, i64::from(l.off_proto));
    a.mov_wide(7, crate::object::proto_epoch_addr() as u64);
    a.ldr(7, 7, 0);
    let size = core::mem::size_of::<PolyMemo>() as i64;
    let f = |o: usize| o as i64;
    use core::mem::offset_of;
    for (w, &key) in keys.iter().enumerate() {
        let next = a.new_label();
        a.mov_wide(3, memos + (w as i64 * size) as u64);
        a.ldr(4, 3, f(offset_of!(PolyMemo, entry)));
        a.cbz(4, next);
        a.ldr(10, 3, f(offset_of!(PolyMemo, proto)));
        a.cmp(10, 6);
        a.b_cond(Cond::Ne, next);
        a.ldr(10, 3, f(offset_of!(PolyMemo, stamp)));
        a.cmp(10, 7);
        a.b_cond(Cond::Ne, next);
        // The entry still for this layout, inherited data, validated at
        // this epoch for this `[[Prototype]]`.
        a.ldr(10, 4, i64::from(E::SHAPE));
        a.cmp(10, 5);
        a.b_cond(Cond::Ne, next);
        a.ldr(10, 4, i64::from(E::STAMP));
        a.cmp(10, 7);
        a.b_cond(Cond::Ne, next);
        a.ldr(10, 4, i64::from(E::PROTO));
        a.cmp(10, 6);
        a.b_cond(Cond::Ne, next);
        a.ldr_w(10, 4, i64::from(E::DEPTH));
        a.cbz(10, next);
        a.ldr_w(10, 4, i64::from(E::ACC));
        a.cbnz(10, next);
        a.ldr(15, 4, i64::from(E::VALUE));
        a.cbz(15, next);
        // Its holder slot still holding the memo's callee.
        a.ldr(11, 15, 0);
        a.ldr(10, 3, f(offset_of!(PolyMemo, bits)));
        a.cmp(11, 10);
        a.b_cond(Cond::Ne, next);
        a.mov(9, 11);
        a.ldr(12, 3, f(offset_of!(PolyMemo, caps)));
        a.mov(8, 15);
        a.mov_wide(4, key);
        a.b(hit);
        a.bind(next);
    }
    a.bind(none);
}

/// After a polymorphic method site's first way identified its callee by
/// the lookup (`x3` the entry that hit, `x6` the receiver's
/// `[[Prototype]]`, `x9` the callee, `x10` its key, `x12` its captures):
/// the memo of the way whose key it is records it (see [`PolyMemo`]), when
/// the entry is an inherited data property's. Keeps `x9`, `x10`, `x12`;
/// clobbers `x4`, `x7`, `x11`.
fn fill_poly_memo(a: &mut A64Assembler, (memos, keys): (u64, &[u64])) {
    use super::props::entry_off as E;
    use core::mem::offset_of;
    let done = a.new_label();
    let f = |o: usize| o as i64;
    let size = core::mem::size_of::<PolyMemo>() as i64;
    a.ldr_w(4, 3, i64::from(E::DEPTH));
    a.cbz(4, done);
    a.mov_wide(7, crate::object::proto_epoch_addr() as u64);
    a.ldr(7, 7, 0);
    for (w, &key) in keys.iter().enumerate() {
        let next = a.new_label();
        a.mov_wide(11, key);
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, next);
        a.mov_wide(11, memos + (w as i64 * size) as u64);
        a.str(6, 11, f(offset_of!(PolyMemo, proto)));
        a.str(9, 11, f(offset_of!(PolyMemo, bits)));
        a.str(12, 11, f(offset_of!(PolyMemo, caps)));
        a.str(7, 11, f(offset_of!(PolyMemo, stamp)));
        a.str(3, 11, f(offset_of!(PolyMemo, entry)));
        a.b(done);
        a.bind(next);
    }
    a.bind(done);
}

/// Records the walked receiver's (`x14`) layout in a proof's layout words
/// (`shape`, `proto`: see [`Proof`]). Clobbers `x10`.
fn note_layout(a: &mut A64Assembler, l: &Layout, (shape, proto): (i64, i64)) {
    a.ldr(10, 14, i64::from(l.off_shape));
    a.str(10, FP, shape);
    a.ldr(10, 14, i64::from(l.off_proto));
    a.str(10, FP, proto);
}

/// With `x14` the walked receiver's slot (and `x9` its bits): its
/// inherited accessor through the accessor site `ms` (a getter for a
/// read's site, a setter for a write's — `setter`: what its slow path
/// records, `MethodSite::fill_get` / `fill_set`) in `x9`, the address it
/// was read from in `x15`, then to `got`; anything else to `fail`. The
/// receiver must be an ordinary shaped object, not host-exotic, with no
/// accessors of its own (what the entries record), and an entry of its
/// layout must hold an accessor (a data property is a miss) found at a
/// prototype level as validated at the prototype epoch the entry was
/// stamped with — its `[[Prototype]]` the recorded one, the accessor at
/// its recorded address. A receiver with accessors of its own is the
/// site's **own-accessor memo**'s (`MethodSite::fill_own_acc`, as the
/// x86-64 tier's `emit_own_acc`; `call_seq::own_acc_enabled`), or a miss:
/// the memo's receiver (the same bits, so the same live object, whose
/// cell's generation they carry) at the memo's key epoch (the same
/// accessor list: every change to it bumps the epoch), whose getter or
/// setter, read from the memo's word (its address in `x15`), goes to
/// `got`. At `got`, `x3` is the entry that hit, or `0` for the own-accessor
/// memo. Clobbers `x3..x5`, `x10..x12`.
fn emit_accessor_lookup(
    a: &mut A64Assembler,
    l: &Layout,
    (ms, setter): (u64, bool),
    (got, fail): (Label, Label),
) {
    use super::props::entry_off as E;
    super::a64_generic::emit_object_family(a, l, true, fail);
    let no_acc = a.new_label();
    a.ldr(10, 14, i64::from(l.off_extra));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.extra_rare));
    a.cbz(10, no_acc);
    a.ldr(10, 10, i64::from(l.rare_acc_len));
    if super::call_seq::own_acc_enabled() {
        // Accessors of its own: the site's memo of them, or a miss.
        let (o_recv, o_epoch, o_get, o_set) = super::props::MethodSite::own_acc_offsets();
        a.cbz(10, no_acc);
        a.mov_wide(3, ms);
        a.ldr(10, 3, i64::from(o_recv));
        a.cmp(9, 10);
        a.b_cond(Cond::Ne, fail);
        a.ldr_w(
            10,
            14,
            i64::from(super::compute_jit_layout().props.off_epoch),
        );
        a.ldr(11, 3, i64::from(o_epoch));
        a.cmp(10, 11);
        a.b_cond(Cond::Ne, fail);
        a.add_imm(15, 3, i64::from(if setter { o_set } else { o_get }));
        a.ldr(9, 15, 0);
        // (No entry: `x3` = 0.)
        a.mov_imm(3, 0);
        a.b(got);
    } else {
        a.cbnz(10, fail);
    }
    a.bind(no_acc);
    // x3 = the way, x4 = ways left, x5 = the receiver's layout.
    let way = a.new_label();
    let next = a.new_label();
    a.mov_wide(3, ms + E::ENTRIES as u64);
    a.mov_imm(4, super::props::METHOD_WAYS as u64);
    a.ldr(5, 14, i64::from(l.off_shape));
    a.bind(way);
    a.ldr(10, 3, i64::from(E::SHAPE));
    a.cmp(10, 5);
    a.b_cond(Cond::Ne, next);
    a.ldr_w(10, 3, i64::from(E::ACC));
    a.cbz(10, next);
    a.ldr_w(10, 3, i64::from(E::DEPTH));
    a.cbz(10, next);
    a.mov_wide(11, crate::object::proto_epoch_addr() as u64);
    a.ldr(11, 11, 0);
    a.ldr(12, 3, i64::from(E::STAMP));
    a.cmp(11, 12);
    a.b_cond(Cond::Ne, next);
    a.ldr(11, 14, i64::from(l.off_proto));
    a.ldr(12, 3, i64::from(E::PROTO));
    a.cmp(11, 12);
    a.b_cond(Cond::Ne, next);
    a.ldr(15, 3, i64::from(E::VALUE));
    a.cbz(15, next);
    a.ldr(9, 15, 0);
    a.b(got);
    a.bind(next);
    a.add_imm(3, 3, i64::from(E::SIZE));
    a.sub_imm(4, 4, 1);
    a.cbnz(4, way);
    a.b(fail);
}

/// Emits guard `g`'s materialization stub at `stub`: called (`bl`, by the
/// pre-call hook) with its activation pending, it lays out the native-call
/// header (the previous header, the callee, the realm's mark word, the
/// count, `undefined`) and the arguments at the register stack's top and
/// counts the depths, as `a64_generic::emit_native_call` does, records the
/// header in its slot and returns. An inner level's (`parent`: the stub of
/// the guard whose inlined body holds this one) first makes the enclosing
/// activation concrete, if it is not yet. Preserves every register but
/// `x30`.
pub(crate) fn emit_stub(
    a: &mut A64Assembler,
    l: &Layout,
    g: &Guard,
    s: &Slots,
    (stub, parent): (Label, Option<Label>),
) {
    use super::call_seq::{FRAME_HEADER, STACK_FRAMES, STACK_TOP};
    let hdr_bytes = 8 * (FRAME_HEADER + g.args.len()) as i64;
    a.bind(stub);
    a.stp_pre(9, 10, SP, -16);
    a.stp_pre(11, 12, SP, -16);
    a.stp_pre(IP0, IP1, SP, -16);
    if let Some(outer) = parent {
        let have = a.new_label();
        a.ldr(9, FP, s.hdr(g.level - 1));
        a.cmp_imm(9, -1);
        a.b_cond(Cond::Ne, have);
        a.push(super::a64::LR);
        a.bl(outer);
        a.pop(super::a64::LR);
        a.bind(have);
    }
    a.ldr(9, CTX, i64::from(l.stack));
    a.ldr(10, 9, i64::from(STACK_TOP)); // x10 = the header
    a.ldr(11, 9, i64::from(STACK_FRAMES));
    a.str(11, 10, 0);
    a.ldr(11, FP, s.callee(g.level));
    a.str(11, 10, 8);
    a.ldr(12, CTX, i64::from(l.realm));
    a.ldr(11, 12, i64::from(l.vm_mark));
    a.str(11, 10, 16);
    // (A construct's count carries its mark, and `new.target` follows: the
    // constructor, or a `super(…)`'s own.)
    match g.src {
        Src::Construct(c) => {
            a.mov_imm(11, g.args.len() as u64 | super::call_seq::HDR_CONSTRUCT);
            a.str(11, 10, 24);
            a.ldr(11, REGS, slot(g.sup.map_or(c, |(nt, _)| nt)));
        }
        _ => {
            a.mov_imm(11, g.args.len() as u64);
            a.str(11, 10, 24);
            a.mov_imm(11, NanBox::undefined().to_bits());
        }
    }
    a.str(11, 10, 32);
    for (i, &r) in g.args.iter().enumerate() {
        a.ldr(11, REGS, slot(r));
        a.str(11, 10, 8 * (FRAME_HEADER + i) as i64);
    }
    a.str(10, 9, i64::from(STACK_FRAMES));
    a.add_imm(11, 10, hdr_bytes);
    a.str(11, 9, i64::from(STACK_TOP));
    a.ldr(11, CTX, i64::from(l.call_depth));
    a.add_imm(11, 11, 1);
    a.str(11, CTX, i64::from(l.call_depth));
    a.ldr(11, 12, i64::from(l.total_depth));
    a.add_imm(11, 11, 1);
    a.str(11, 12, i64::from(l.total_depth));
    a.str(10, FP, s.hdr(g.level));
    a.ldp_post(IP0, IP1, SP, 16);
    a.ldp_post(11, 12, SP, 16);
    a.ldp_post(9, 10, SP, 16);
    a.ret();
}

/// Emits an inlined activation's end (`Op::InlineLeave`), or the end of one
/// a throw left: a materialized header popped and the depths restored, as
/// the call sequence does after its callee returns, the slot emptied;
/// nothing for a pending one. Of the activation at level `level`, the
/// innermost one materialized (the levels materialize outermost first and
/// end innermost first). Preserves `x0` (clobbers `x9..x12`, `x16`).
pub(crate) fn emit_leave(a: &mut A64Assembler, l: &Layout, s: &Slots, level: u8) {
    use super::call_seq::{STACK_FRAMES, STACK_TOP};
    let done = a.new_label();
    a.ldr(9, FP, s.hdr(level));
    a.cmp_imm(9, -1);
    a.b_cond(Cond::Eq, done);
    a.ldr(10, CTX, i64::from(l.stack));
    a.str(9, 10, i64::from(STACK_TOP));
    a.ldr(11, 9, 0);
    a.str(11, 10, i64::from(STACK_FRAMES));
    a.ldr(11, CTX, i64::from(l.call_depth));
    a.sub_imm(11, 11, 1);
    a.str(11, CTX, i64::from(l.call_depth));
    a.ldr(12, CTX, i64::from(l.realm));
    a.ldr(11, 12, i64::from(l.total_depth));
    a.sub_imm(11, 11, 1);
    a.str(11, 12, i64::from(l.total_depth));
    a.mov_imm(11, EMPTY);
    a.str(11, FP, s.hdr(level));
    a.bind(done);
}

/// A spliced body for `JitProto::compile_a64_body`: its bytecode and
/// register count, its plan and its pc maps (`JitProto::pc_map`).
pub(crate) struct Spliced {
    pub ops: alloc::boxed::Box<[Op]>,
    pub n_regs: usize,
    pub plan: Plan,
    pub pc_map: alloc::boxed::Box<super::PcMap>,
    /// The warm memos of its property sites, by its pc (`inline::Expanded`).
    pub warm: Vec<Option<crate::ic::WarmEntry>>,
}

impl super::JitProto {
    /// The aarch64 baseline body of `proto` (`a64_generic`) with the calls
    /// `pick` names inlined where this backend inlines them (see the
    /// module docs), else without.
    pub(crate) fn compile_a64_inlining<'a>(
        proto: &FnProto,
        helpers: &super::GenericHelpers,
        warm: &[Option<crate::ic::WarmEntry>],
        plain: &dyn Fn(u32) -> bool,
        pick: &dyn Fn(usize, &Op) -> Vec<super::inline::Candidate<'a>>,
    ) -> Option<Self> {
        if enabled()
            && let Some(s) = spliced(proto, warm, pick)
            && let Some(j) = Self::compile_a64_body(proto, helpers, plain, Some(s), warm)
        {
            return Some(j);
        }
        Self::compile_a64_baseline(proto, helpers, warm, plain)
    }
}

impl super::JitProto {
    /// `JitProto::call_hints` of an aarch64 baseline body (whose sites are
    /// `a64_generic::Sites`): what its call sites learned of their callees,
    /// by the function's own pc — the callees its call sequences' ways
    /// hold (which their slow paths fill), an inlined site's guards' keys
    /// with its call op's ways, and a property site's accessor as its call
    /// site (an inlined accessor's fallback) and its inline cache noted it.
    /// A caller inlining this function takes its own calls' callees from
    /// here (`jit_tier::nested_candidates`).
    #[must_use]
    pub(crate) fn a64_call_hints(&self) -> Vec<crate::ic::CalleeHint> {
        use crate::ic::CalleeHint;
        use core::cell::UnsafeCell;
        let (Some(a), Some(bc)) = (self.a64.as_ref(), self.bytecode.as_ref()) else {
            return Vec::new();
        };
        let keys = |c: &UnsafeCell<super::CallSite>| -> Vec<u64> {
            // SAFETY: the body is not running (no other borrow is live).
            #[allow(unsafe_code)]
            let c = unsafe { &*c.get() };
            c.targets
                .iter()
                .map(|t| t.key)
                .filter(|&k| k != super::CallSite::EMPTY)
                .collect()
        };
        // (Each op's call site and inline cache, by op order.)
        let (mut call_at, mut cache_at) =
            (alloc::vec![None; bc.len()], alloc::vec![None; bc.len()]);
        let mut super_at = alloc::vec![None; bc.len()];
        let (mut nc, mut nk, mut ns) = (0, 0, 0);
        for (pc, op) in bc.iter().enumerate() {
            if super::a64_generic::call_op(op) {
                call_at[pc] = Some(nc);
                nc += 1;
            }
            if matches!(op, Op::SuperCallArgs { .. }) {
                super_at[pc] = Some(ns);
                ns += 1;
            }
            if super::a64_generic::cache_op(op) {
                cache_at[pc] = Some(nk);
                nk += 1;
            }
        }
        let site_keys = |pc: usize| -> Vec<u64> {
            // (A `super(…)`'s site: the ways its slow path points at the
            // super constructor, `Sites::supers`.)
            let mut k = call_at
                .get(pc)
                .copied()
                .flatten()
                .and_then(|i| a.calls.get(i))
                .or_else(|| {
                    super_at
                        .get(pc)
                        .copied()
                        .flatten()
                        .and_then(|i| a.supers.get(i))
                })
                .map(keys)
                .unwrap_or_default();
            if let Some((_, c)) = a
                .accessor_at
                .get(pc)
                .copied()
                .flatten()
                .and_then(|i| a.accessors.get(i))
            {
                for x in keys(c) {
                    if !k.contains(&x) {
                        k.push(x);
                    }
                }
            }
            k
        };
        let mut out = alloc::vec![CalleeHint::None; self.orig_pc(bc.len()).min(bc.len()) + 1];
        for (pc, op) in bc.iter().enumerate() {
            let Some(slot) = out.get_mut(self.orig_pc(pc)) else {
                continue;
            };
            let k = match op {
                // (The first guard of a site is at its own pc.)
                Op::InlineGuard { call, .. } => {
                    let mut ks: Vec<u64> = bc
                        .iter()
                        .filter_map(|o| match o {
                            Op::InlineGuard { call: c, key, .. } if c == call => Some(*key),
                            _ => None,
                        })
                        .collect();
                    for x in site_keys(*call) {
                        if !ks.contains(&x) {
                            ks.push(x);
                        }
                    }
                    ks
                }
                Op::CallMethod { .. }
                | Op::CallValue { .. }
                | Op::CallWithMethod { .. }
                | Op::CallKey { .. }
                | Op::Construct { .. }
                | Op::SuperCallArgs { .. } => site_keys(pc),
                Op::GetProp { .. } | Op::SetProp { .. } | Op::SetPropStrict { .. } => {
                    let mut k = site_keys(pc);
                    // (What its inline cache's slow path noted.)
                    let noted = cache_at[pc].and_then(|i| a.caches.get(i)).map(|c| {
                        // SAFETY: as above.
                        #[allow(unsafe_code)]
                        let c = unsafe { &*c.get() };
                        super::poly::hint_of(c)
                    });
                    match noted {
                        Some(CalleeHint::One(n)) if !k.contains(&n) => k.push(n),
                        Some(h @ CalleeHint::Poly(_)) => {
                            for f in h.poly_fns() {
                                if !k.iter().any(|&x| x as u32 == f) {
                                    k.push(u64::from(f));
                                }
                            }
                        }
                        _ => {}
                    }
                    k
                }
                _ => continue,
            };
            if !k.is_empty() {
                *slot = CalleeHint::of_keys(&k);
            }
        }
        out
    }
}

/// `proto`'s bytecode with the calls `pick` names spliced in where this
/// backend inlines them, or `None` when none is.
fn spliced<'a>(
    proto: &FnProto,
    warm: &[Option<crate::ic::WarmEntry>],
    pick: &dyn Fn(usize, &Op) -> Vec<super::inline::Candidate<'a>>,
) -> Option<Spliced> {
    if !super::a64_generic::eligible(&proto.ops, proto.is_async, proto.is_generator) {
        return None;
    }
    // (Sites whose inlined bodies would still call are left out, and the
    // rest spliced again: `heavy_sites`.)
    let mut excluded: Vec<usize> = Vec::new();
    let e = loop {
        let e = super::inline::expand(proto, warm, &|pc, op| {
            if excluded.contains(&pc) {
                Vec::new()
            } else {
                filter(op, pick(pc, op))
            }
        })?;
        let heavy = heavy_sites(&e.ops, &Plan::new(&e.ops, e.orig_of.clone())?);
        if heavy.is_empty() {
            break e;
        }
        if excluded.len() > 64 {
            return None;
        }
        excluded.extend(heavy);
    };
    let mut ops: alloc::boxed::Box<[Op]> = e.ops.into_boxed_slice();
    // (A suspension also clears the inlined calls' sub-window, dead at
    // every suspension: `nbvm::suspend_live::widen`.)
    if (proto.is_async || proto.is_generator) && e.n_regs > proto.n_regs {
        crate::nbvm::suspend_live::widen(&mut ops, proto.n_regs, e.n_regs);
    }
    let plan = Plan::new(&ops, e.orig_of.clone())?;
    // (A handler's catch pc is the function's own: one whose first op the
    // splice added, a computed-key call's read, has none.)
    if ops
        .iter()
        .any(|o| matches!(o, Op::PushHandler { target, .. } if plan.own(*target) == usize::MAX))
    {
        return None;
    }
    Some(Spliced {
        ops,
        n_regs: e.n_regs,
        plan,
        pc_map: alloc::boxed::Box::new((e.new_of, e.orig_of, e.src_of)),
        warm: e.warm,
    })
}
