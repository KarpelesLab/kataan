//! Call inlining for the generic tier (`ROADMAP.md` §2.1): a call site whose
//! callee the interpreter (or an earlier compilation) saw always be one small
//! VM function gets that function's body spliced into the caller's bytecode,
//! behind a guard, so the call costs no call sequence and the callee's code is
//! optimized together with its caller's (the receiver cache, the numeric
//! types, the promoted loop registers all see through it). The sites are
//! method calls, calls of a value, property reads that call an inherited
//! getter, and `new` of a small base constructor (whose guard also
//! allocates `this`, as the site's `call_seq::ConstructFast` record says,
//! into the callee's `this` register; see [`construct_ok`]).
//!
//! The splice happens on the tier's **own copy** of the caller's bytecode,
//! before lowering, and uses only ordinary ops besides two of its own
//! ([`Op::InlineGuard`], [`Op::InlineLeave`]), so every analysis of the
//! emitter applies to the inlined code unchanged. A call `dst = f(args)` at
//! pc `P` becomes:
//!
//! ```text
//! G     InlineGuard { dst: t, call: F, key, … }  -- the callee is `key`'s
//!                                               -- function: activation
//!                                               -- pending, captures loaded
//! G+1   JumpIfFalse t → F
//!       parameters, `this` and every other callee register initialized
//!       exactly as a call's register window is (a parameter or `this` the
//!       body never writes is not copied: the body reads the caller's
//!       register, which nothing writes while it runs: see `copied_param`)
//!       the callee's body, registers moved up into a sub-window above the
//!       caller's (`return r` becomes `dst = r` and a jump to L)
//!       dst = undefined                          -- falling off its end
//! L     InlineLeave                              -- activation ended
//! L+1   Jump E
//! F     the call op itself                       -- any other callee
//! E     (the op after the call)
//! ```
//!
//! The inlined activation is exact. The guard identifies the callee as the
//! call sequence does and checks the same limits (a call at the depth limit
//! throws its `RangeError` from the call op). The native-call header and
//! depth counts the call sequence would push are pushed when Rust code is
//! about to run inside the inlined body — at its first `call` — which is
//! the only code that can observe them (`f.caller`, `f.arguments`, the depth
//! of a nested call, a collection's audit); see
//! `call_seq::emit_inline_guard`. A throw out of the inlined body ends the
//! activation at the body's throw exit. Only small callees are inlined — no
//! `try`, `arguments`, `new.target`, `super`, eval or suspension in them —
//! so nothing can leave the compiled code inside one. A callee may loop
//! (`loop_ok`): an on-stack exit is at a loop header, and an inlined
//! loop's back-edge polls (interrupts, agents, the GC safepoint, all of
//! which run Rust code, so it first pushes the pending activation as a call
//! would) but never leaves there (`jit_tier::wants_to_leave` refuses a
//! header that is not the function's own, and the header is never an
//! on-stack-replacement entry). An inlined body may call: a call op in it (or a getter, a
//! `valueOf`, … that a property access or an operator calls) first pushes
//! the pending activation, like any Rust code run inside it, and a throw
//! out of the callee ends the inlined activation as any other throw does.
//! (A native call sequence instead pushes the activations still pending
//! with its own header and pops them with it, so they stay pending: see
//! `call_seq::InlineCtx`.)
//!
//! A callee's proper tail call through a value (a getter's `return
//! lowBit(this.dom)`) is an ordinary call in its spliced body, whose result
//! is the body's (`untail`), when that call inlines its own callee in
//! turn.
//!
//! An inlined callee's own call sites may be inlined into its spliced body
//! in turn ([`Candidate::nested`], two more levels): such an inner
//! activation runs inside the outer one, which may still be pending when the
//! inner guard hits, and the inner stub then pushes the outer activations
//! first (`call_seq::NestedSlots`). A `Vec.add` that returns `new Vec(…)`
//! inlines both the method and the constructor this way, and a method that
//! calls a helper that calls another (`run` → `route` → `give`) all three.
//!
//! The spliced bytecode numbers its ops differently from the function's own:
//! the body keeps both maps (`orig_of`, `new_of`), and every pc that crosses
//! between it and the interpreter — an on-stack-replacement entry, the header
//! a recompilation exit resumes at, a handler's catch pc — is the function's
//! own.

use crate::ic::WarmEntry;
use crate::nanbox::NanBox;
use crate::nbvm::{FnProto, Op, Reg};
use alloc::vec::Vec;

/// The largest callee body inlined (in ops).
const MAX_CALLEE_OPS: usize = 40;
/// The most callee registers inlined.
const MAX_CALLEE_REGS: usize = 48;
/// The largest callee body inlined once it has inlined calls of its own
/// (in ops; the callee itself is at most [`MAX_CALLEE_OPS`]).
const MAX_SPLICED_OPS: usize = 100;
/// The most registers of such a body.
const MAX_SPLICED_REGS: usize = 96;

/// The largest callee body inlined at a call site inside one of its
/// caller's loops (in ops; see [`limits`]).
const MAX_LOOP_CALLEE_OPS: usize = 64;
/// The most callee registers inlined at such a site.
const MAX_LOOP_CALLEE_REGS: usize = 64;
/// The largest body inlined at such a site once it has inlined calls of its
/// own (in ops).
const MAX_LOOP_SPLICED_OPS: usize = 128;

/// The op and register limits of an inlined body (`spliced`: one that
/// inlined calls of its own) at a site in one of its caller's loops when
/// `in_loop`. A loop site may take a larger body
/// ([`MAX_LOOP_CALLEE_OPS`], [`MAX_LOOP_SPLICED_OPS`]): a call made on
/// every iteration costs its call sequence on every iteration (a
/// constraint solver's `c.propagate(s)` in its fixpoint loop, whose callee
/// with its two inlined getters is just past the plain limits), while the
/// caller's budget ([`MAX_ADDED_OPS`]) still bounds what it adds in all.
/// `KATAAN_JIT_LOOPINL=0` keeps the plain limits everywhere.
fn limits(spliced: bool, in_loop: bool) -> (usize, usize) {
    match (spliced, in_loop && loop_inl_enabled()) {
        (true, false) => (MAX_SPLICED_OPS, MAX_SPLICED_REGS),
        (true, true) => (MAX_LOOP_SPLICED_OPS, MAX_SPLICED_REGS),
        (false, false) => (MAX_CALLEE_OPS, MAX_CALLEE_REGS),
        (false, true) => (MAX_LOOP_CALLEE_OPS, MAX_LOOP_CALLEE_REGS),
    }
}

/// Whether call sites in loops take the larger inlining limits and a
/// polymorphic way may call outside its own loops ([`limits`],
/// [`poly_calls_ok`]; `KATAAN_JIT_LOOPINL=0` turns both off, read once per
/// process).
#[cfg(feature = "std")]
fn loop_inl_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LOOPINL").is_none_or(|v| v != "0"))
}

/// [`loop_inl_enabled`] without `std`: on.
#[cfg(not(feature = "std"))]
const fn loop_inl_enabled() -> bool {
    true
}

/// The most inlining may add to one caller, as each way's ops and
/// registers (a bound on its code size and compile time, which grow with
/// both). Sites in loops take it first (see [`expand`]).
const MAX_ADDED_OPS: usize = 600;
/// The most callees one polymorphic site inlines (`Op::InlineGuard::poly`).
const MAX_WAYS: usize = crate::ic::CalleeHint::POLY_MAX;

/// A callee to inline at a call site, as the caller's compiler is told it.
pub struct Candidate<'a> {
    /// `function id | capture count << 32` (the call sequence's callee key).
    pub key: u64,
    /// The callee's function.
    pub proto: &'a FnProto,
    /// The callee's warm inline caches, by its own pc.
    pub warm: Vec<Option<WarmEntry>>,
    /// The callee's own call sites to inline into its spliced body, by its
    /// own pc, each with its own call sites' candidates in turn (the third
    /// level, see `third_level`; at a `super(…)` site only its derived
    /// callee's own `super(…)` sites, see `super_nested`), whose `nested`
    /// are ignored.
    pub nested: Vec<(usize, Candidate<'a>)>,
    /// The callee's own integer-version demotion sites (`(own pc,
    /// register)`, `JitProto::int_demote` of its compiled body): values its
    /// loops found no int32, which the spliced copies of those loops keep
    /// as doubles from the start ([`Expanded::demote`]).
    pub demote: Vec<(usize, Reg)>,
    /// The callee's element access sites' feedback (`(own pc, feedback)`,
    /// `crate::ic::elem_fb`), which the spliced copies of those sites are
    /// compiled with ([`Expanded::kinds`]).
    pub kinds: Vec<(usize, u8)>,
}

/// A site's callee as spliced: its function, or (when it inlines calls of
/// its own, see [`Candidate::nested`]) a copy of it with those calls
/// spliced in, and its warm caches by that body's pc.
struct Site<'a> {
    key: u64,
    proto: alloc::borrow::Cow<'a, FnProto>,
    warm: Vec<Option<WarmEntry>>,
    /// The keys of the derived class constructors among it and the calls
    /// spliced into it ([`Expanded::derived`]).
    derived: Vec<u64>,
    /// The keys of the sloppy ordinary functions among it and the calls
    /// spliced into it ([`Expanded::legacy`]).
    legacy: Vec<u64>,
    /// Its demotion sites ([`Candidate::demote`]), by this body's pc.
    demote: Vec<(usize, Reg)>,
    /// Its element access feedback ([`Candidate::kinds`]), by this body's pc.
    kinds: Vec<(usize, u8)>,
    /// Per op of this body: where it came from ([`Expanded::src_of`]).
    src: Vec<u64>,
}

/// A way a site could inline ([`expand`]), before the caller's budget
/// picks it.
struct Way<'a> {
    /// The body as spliced.
    site: Site<'a>,
    /// What it costs of the budget ([`MAX_ADDED_OPS`]).
    cost: usize,
    /// The registers its window needs above the caller's.
    window: usize,
}

/// Per op of `p`: how many loops (backward branches' ranges) it is in.
fn loop_depth(p: &FnProto) -> Vec<u8> {
    let mut d = alloc::vec![0u8; p.ops.len()];
    for (pc, o) in p.ops.iter().enumerate() {
        if let Op::Jump { target } = o
            && *target <= pc
        {
            for x in &mut d[*target..=pc] {
                *x = x.saturating_add(1);
            }
        }
    }
    d
}

/// The third inlining level (`Candidate::nested`): the `super(…)` sites of
/// `n`, a derived constructor inlined at a `super(…)` site itself, with
/// their candidates (and none deeper). A chain of derived class
/// constructors is inlined whole that way, `new C` through `super(…)` to
/// the base constructor that allocates.
fn super_nested<'a>(n: &Candidate<'a>) -> Vec<(usize, Candidate<'a>)> {
    if !n.proto.derived {
        return Vec::new();
    }
    n.nested
        .iter()
        .filter(|(p, _)| n.proto.ops.get(*p).and_then(super_parts).is_some())
        .map(|(p, m)| {
            (
                *p,
                Candidate {
                    key: m.key,
                    proto: m.proto,
                    warm: m.warm.clone(),
                    nested: Vec::new(),
                    demote: m.demote.clone(),
                    kinds: m.kinds.clone(),
                },
            )
        })
        .collect()
}

/// The third inlining level of an ordinary call (`Candidate::nested`): the
/// call sites of `n`, a callee inlined into an inlined body, with their
/// candidates (and none deeper). A method that calls a helper that calls
/// another (`run` → `route` → `give`) is then inlined whole, which a
/// polymorphic site requires of each way (`calls_only_inlined`).
fn third_level<'a>(n: &Candidate<'a>) -> Vec<(usize, Candidate<'a>)> {
    n.nested
        .iter()
        .map(|(p, m)| {
            (
                *p,
                Candidate {
                    key: m.key,
                    proto: m.proto,
                    warm: m.warm.clone(),
                    nested: Vec::new(),
                    demote: m.demote.clone(),
                    kinds: m.kinds.clone(),
                },
            )
        })
        .collect()
}

/// Whether inlined bodies take proper tail calls as ordinary calls
/// ([`untail`]; `KATAAN_JIT_INLTAIL=0` turns it off, read once per process).
#[cfg(feature = "std")]
fn inltail_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INLTAIL").is_none_or(|v| v != "0"))
}

/// [`inltail_enabled`] without `std`: on.
#[cfg(not(feature = "std"))]
const fn inltail_enabled() -> bool {
    true
}

/// Whether `op` is a proper tail call an inlined body makes as an ordinary
/// call ([`untail`]).
fn is_tail(op: &Op) -> bool {
    matches!(op, Op::TailCallValue { .. }) && inltail_enabled()
}

/// `p` with each proper tail call through a value (`Op::TailCallValue`) as
/// the ordinary call it is in an inlined body — `CallValue` into a fresh
/// register (`p.n_regs`), then `Return` of it — with, per own pc (and one
/// past the end), its pc there. An inlined body is no activation of its
/// own: its frame is the caller's, which a tail call must not end, so its
/// tail call is a call whose result is the body's result. Proper tail
/// calls still hold: the site the body is inlined at, in tail position, is
/// preceded by its caller's own tail call guard (which ends the caller's
/// activation when the stack is deep), and inlining is at most three
/// levels deep, so the calls an inlined body makes add a bounded number of
/// activations; the callee's own body, compiled or interpreted, keeps its
/// tail calls.
fn untail(p: &FnProto) -> (FnProto, Vec<usize>) {
    let r = p.n_regs as Reg;
    let mut new_of = Vec::with_capacity(p.ops.len() + 1);
    let mut n = 0usize;
    for o in &p.ops {
        new_of.push(n);
        n += if is_tail(o) { 2 } else { 1 };
    }
    new_of.push(n);
    let at = |t: usize| new_of[t.min(p.ops.len())];
    let mut ops = Vec::with_capacity(n);
    for o in &p.ops {
        match o {
            Op::TailCallValue { callee, args } if is_tail(o) => {
                ops.push(Op::CallValue {
                    dst: r,
                    callee: *callee,
                    args: args.clone(),
                    name: None,
                });
                ops.push(Op::Return { src: r });
            }
            Op::Jump { target } => ops.push(Op::Jump {
                target: at(*target),
            }),
            Op::JumpIfFalse { cond, target } => ops.push(Op::JumpIfFalse {
                cond: *cond,
                target: at(*target),
            }),
            _ => ops.push(o.clone()),
        }
    }
    let mut q = p.clone();
    q.ops = ops.into();
    q.n_regs += 1;
    (q, new_of)
}

/// `c` as [`untail`] rewrites its function: its warm caches, its own call
/// sites' candidates, its demotion sites and its element feedback by the
/// rewritten body's pc, and per op of that body the own pc it came from.
/// `None` when its function makes no tail call.
#[allow(clippy::type_complexity)]
fn untail_candidate<'a>(
    c: &Candidate<'a>,
) -> Option<(
    FnProto,
    Vec<Option<WarmEntry>>,
    Vec<(usize, Candidate<'a>)>,
    Vec<(usize, Reg)>,
    Vec<(usize, u8)>,
    Vec<u64>,
)> {
    if !c.proto.ops.iter().any(is_tail) {
        return None;
    }
    // (Only a body whose every tail call inlines its callee in turn: one
    // that would make the call from its inlined frame, pushing the pending
    // activation, costs about what the two calls it replaces did.)
    if !c
        .proto
        .ops
        .iter()
        .enumerate()
        .all(|(pc, o)| !is_tail(o) || c.nested.iter().any(|(p, _)| *p == pc))
    {
        return None;
    }
    let (q, new_of) = untail(c.proto);
    let n = c.proto.ops.len();
    let mut warm = alloc::vec![None; q.ops.len()];
    for (pc, w) in c.warm.iter().enumerate().take(n) {
        warm[new_of[pc]] = w.clone();
    }
    let nested = c
        .nested
        .iter()
        .filter(|(p, _)| *p < n)
        .map(|(p, m)| {
            (
                new_of[*p],
                Candidate {
                    key: m.key,
                    proto: m.proto,
                    warm: m.warm.clone(),
                    nested: third_level(m),
                    demote: m.demote.clone(),
                    kinds: m.kinds.clone(),
                },
            )
        })
        .collect();
    let demote = c
        .demote
        .iter()
        .filter(|(p, _)| *p < n)
        .map(|&(p, r)| (new_of[p], r))
        .collect();
    let kinds = c
        .kinds
        .iter()
        .filter(|(p, _)| *p < n)
        .map(|&(p, k)| (new_of[p], k))
        .collect();
    let fid = c.key & 0xffff_ffff;
    // (Per op of the rewrite: the own pc it came from.)
    let mut src = Vec::with_capacity(q.ops.len());
    for (pc, o) in c.proto.ops.iter().enumerate() {
        src.push(fid << 32 | pc as u64);
        if is_tail(o) {
            src.push(fid << 32 | pc as u64);
        }
    }
    Some((q, warm, nested, demote, kinds, src))
}

/// `c`'s body as spliced (see [`Site`]).
fn site_body(c: Candidate<'_>) -> Site<'_> {
    if let Some((q, warm, nested, demote, kinds, src)) = untail_candidate(&c) {
        let c2 = Candidate {
            key: c.key,
            proto: &q,
            warm,
            nested,
            demote,
            kinds,
        };
        let s = site_body(c2);
        // Each call a tail call became must have inlined its callee (be the
        // fallback of a guard), else the function is not inlined: its body
        // as it is, whose tail call `expand` refuses.
        let r = c.proto.n_regs as Reg;
        let ops = &s.proto.ops;
        let guarded = |pc: usize| {
            ops.iter()
                .any(|g| matches!(g, Op::InlineGuard { call, .. } if *call == pc))
        };
        if !ops
            .iter()
            .enumerate()
            .all(|(pc, o)| !matches!(o, Op::CallValue { dst, .. } if *dst == r) || guarded(pc))
        {
            return Site {
                key: c.key,
                proto: alloc::borrow::Cow::Borrowed(c.proto),
                warm: Vec::new(),
                derived: Vec::new(),
                legacy: Vec::new(),
                demote: Vec::new(),
                kinds: Vec::new(),
                src: Vec::new(),
            };
        }
        // (Owned either way: the rewritten function is this frame's. Its
        // own ops' sources are the function's pcs, not the rewrite's; its
        // inlined calls' are their own.)
        let fid = c.key & 0xffff_ffff;
        let src = s
            .src
            .iter()
            .map(|&x| match src.get((x & 0xffff_ffff) as usize) {
                Some(&o) if x != NO_SRC && x >> 32 == fid => o,
                _ => x,
            })
            .collect();
        return Site {
            key: s.key,
            proto: alloc::borrow::Cow::Owned(s.proto.into_owned()),
            warm: s.warm,
            derived: s.derived,
            legacy: s.legacy,
            demote: s.demote,
            kinds: s.kinds,
            src,
        };
    }
    let Candidate {
        key,
        proto,
        warm,
        nested,
        demote,
        kinds,
    } = c;
    let inner = (!nested.is_empty())
        .then(|| {
            expand(proto, &warm, &|pc, _| {
                nested
                    .iter()
                    .filter(|(p, _)| *p == pc)
                    .map(|(p, n)| Candidate {
                        key: n.key,
                        proto: n.proto,
                        warm: n.warm.clone(),
                        nested: if super_parts(&proto.ops[*p]).is_some() {
                            super_nested(n)
                        } else {
                            third_level(n)
                        },
                        demote: n.demote.clone(),
                        kinds: n.kinds.clone(),
                    })
                    .collect()
            })
        })
        .flatten();
    let own = proto.derived.then_some(key);
    let own_legacy = proto.legacy.then_some(key);
    let fid = key & 0xffff_ffff;
    match inner {
        Some(e) => {
            let mut p = proto.clone();
            let fallbacks: Vec<(usize, u32)> = e
                .ops
                .iter()
                .enumerate()
                .filter_map(|(g, op)| match op {
                    Op::InlineGuard { call, .. } => {
                        let o = *e.orig_of.get(g)?;
                        (o != u32::MAX).then_some((*call, o))
                    }
                    _ => None,
                })
                .collect();
            p.ops = e.ops.into();
            p.n_regs = e.n_regs;
            let mut derived = e.derived;
            derived.extend(own);
            let mut legacy = e.legacy;
            legacy.extend(own_legacy);
            // (Its own sites by the spliced body's pc, and its inlined
            // calls' as that splice placed them.)
            let mut sites: Vec<(usize, Reg)> = demote
                .iter()
                .filter_map(|&(pc, r)| Some((*e.new_of.get(pc)? as usize, r)))
                .collect();
            sites.extend(e.demote);
            let mut ks: Vec<(usize, u8)> = kinds
                .iter()
                .filter_map(|&(pc, k)| Some((*e.new_of.get(pc)? as usize, k)))
                .collect();
            ks.extend(e.kinds);
            // (Its own ops come from it, its inlined calls' from where
            // that splice says.)
            let mut src: Vec<u64> = e
                .src_of
                .iter()
                .zip(&e.orig_of)
                .map(|(&s, &o)| {
                    if o == u32::MAX {
                        s
                    } else {
                        fid << 32 | u64::from(o)
                    }
                })
                .collect();
            // (So does the call op an inlined site of its own falls back to,
            // whose pc is its first guard's: an inlined accessor's site keeps
            // its origin, `JitProto::inlined_accessor_hints`.)
            for (call, o) in fallbacks {
                if src.get(call) == Some(&NO_SRC) {
                    src[call] = fid << 32 | u64::from(o);
                }
            }
            Site {
                key,
                proto: alloc::borrow::Cow::Owned(p),
                warm: e.warm,
                derived,
                legacy,
                demote: sites,
                kinds: ks,
                src,
            }
        }
        None => Site {
            key,
            proto: alloc::borrow::Cow::Borrowed(proto),
            warm,
            derived: own.into_iter().collect(),
            legacy: own_legacy.into_iter().collect(),
            demote,
            kinds,
            src: (0..proto.ops.len() as u64).map(|j| fid << 32 | j).collect(),
        },
    }
}

/// [`Expanded::src_of`] of an op no inlined body brought.
pub const NO_SRC: u64 = u64::MAX;

/// A caller's bytecode with its inlined calls spliced in.
pub struct Expanded {
    /// The ops.
    pub ops: Vec<Op>,
    /// The register count (the caller's plus the inlined sub-window).
    pub n_regs: usize,
    /// The warm inline caches, by new pc.
    pub warm: Vec<Option<WarmEntry>>,
    /// Per new pc (and one past the end): the function's own pc, or
    /// `u32::MAX` inside an inlined body.
    pub orig_of: Vec<u32>,
    /// Per own pc (and one past the end): its new pc.
    pub new_of: Vec<u32>,
    /// Per new pc: for an op an inlined body brought (at any depth), the
    /// function it came from and its pc there (`function id << 32 | pc`);
    /// [`NO_SRC`] for the function's own ops and the splice's own.
    pub src_of: Vec<u64>,
    /// The callee keys (`Op::InlineGuard::key`) of the inlined calls, at
    /// any depth, whose function is a derived class constructor (whose
    /// construct leaves `this` unbound: `call_seq::ConstructFast::derived`).
    pub derived: Vec<u64>,
    /// The callee keys of the inlined calls, at any depth, whose function is
    /// a sloppy ordinary one (whose activation's arguments the legacy
    /// `f.arguments` reads: `crate::jit::sink` never passes it a sunk
    /// object).
    pub legacy: Vec<u64>,
    /// The inlined callees' demotion sites ([`Candidate::demote`]) as
    /// spliced: `(new pc, register)`.
    pub demote: Vec<(usize, Reg)>,
    /// The inlined callees' element access feedback ([`Candidate::kinds`])
    /// as spliced: `(new pc, feedback)`.
    pub kinds: Vec<(usize, u8)>,
}

/// Whether `proto` can be inlined: small, a plain call target, and every op
/// one the splice can renumber and that cannot leave the activation other
/// than by its return or a throw.
#[must_use]
pub fn callee_ok(proto: &FnProto) -> bool {
    callee_ok_sized(proto, false, true)
}

/// [`callee_ok`] within the plain limits (see `limits`): a callee of an
/// inlined body's own call sites ([`Candidate::nested`]).
#[must_use]
pub fn callee_ok_plain(proto: &FnProto) -> bool {
    callee_ok_sized(proto, false, false)
}

/// [`callee_ok`], for a callee body that inlined calls of its own when
/// `spliced` (see [`Candidate::nested`]; the function itself was small
/// enough, and its inlined calls may add up to [`MAX_SPLICED_OPS`]), at a
/// site in a loop of its caller when `in_loop` (see [`limits`]; without
/// it, as [`callee_ok`] takes it, the loop sites' larger limits).
fn callee_ok_sized(proto: &FnProto, spliced: bool, in_loop: bool) -> bool {
    let (max_ops, max_regs) = limits(spliced, in_loop);
    if proto.class_ctor
        || proto.is_async
        || proto.is_generator
        || proto.rest_from.is_some()
        || proto.ops.is_empty()
        || !size_ok(proto, max_ops)
        || proto.n_regs > max_regs
        || proto.n_params + proto.n_captures >= proto.n_regs
    {
        return false;
    }
    let n = proto.ops.len();
    proto.ops.iter().enumerate().all(|(pc, op)| match op {
        Op::Jump { target } => loop_ok(proto, pc, *target),
        Op::JumpIfFalse { target, .. } => *target > pc && *target <= n,
        // (Only a derived constructor's own, inlined at a construct site.)
        Op::SuperCtor { .. }
        | Op::InitFields { .. }
        | Op::DerivedResult { .. }
        | Op::SuperCallArgs { .. } => false,
        // (A call whose result is the body's, as spliced: `untail`.)
        _ if is_tail(op) => true,
        _ => {
            let mut o = op.clone();
            remap(&mut o, &|r| r, &|t| t)
        }
    })
}

/// Whether an op costs next to nothing in compiled code, and so does not
/// count towards an inlined body's size ([`weight`]): a constant or a copy
/// (a `let`'s initialization to `undefined`, a temporary's move into its
/// variable: a store or two), a jump, a receiver's coercibility check (one
/// compare, usually proved away).
fn free_op(op: &Op) -> bool {
    matches!(
        op,
        Op::LoadConst { .. }
            | Op::Move { .. }
            | Op::Jump { .. }
            | Op::RequireObjectCoercible { .. }
    )
}

/// An inlined body's size as it counts against the limits: its ops but the
/// nearly free ones ([`free_op`]).
fn weight(p: &FnProto) -> usize {
    p.ops.iter().filter(|o| !free_op(o)).count()
}

/// Whether `p` fits a body limit of `max_ops`: its [`weight`], and (bounding
/// the code a body of free ops still makes) twice that in ops.
fn size_ok(p: &FnProto, max_ops: usize) -> bool {
    p.ops.len() <= 2 * max_ops && weight(p) <= max_ops
}

/// Whether the function `p` itself (not spliced) fits the plain callee
/// limits, which a site outside its caller's loops keeps ([`limits`]).
fn plain_size_ok(p: &FnProto) -> bool {
    let (max_ops, max_regs) = limits(false, false);
    size_ok(p, max_ops) && p.n_regs <= max_regs
}

/// Whether callee op `pc`, `Jump { target }`, is a branch the splice takes:
/// forward (to an op or the end), or a loop's back-edge — to an earlier op
/// no branch from outside the loop enters it past (a loop the body enters
/// only at its header). An inlined loop is never left at its header: its
/// back-edge polls as any other, but the activation it runs in is pending,
/// so the interpreter could not resume there (`jit_tier::wants_to_leave`
/// refuses).
fn loop_ok(proto: &FnProto, pc: usize, target: usize) -> bool {
    if target > pc {
        return target <= proto.ops.len();
    }
    proto.ops.iter().enumerate().all(|(i, o)| match o {
        Op::Jump { target: t } | Op::JumpIfFalse { target: t, .. } => {
            (target..=pc).contains(&i) || !(target < *t && *t <= pc)
        }
        _ => true,
    })
}

/// Whether `p` has a loop (a backward branch).
fn loops(p: &FnProto) -> bool {
    p.ops
        .iter()
        .enumerate()
        .any(|(pc, o)| matches!(o, Op::Jump { target } if *target <= pc))
}

/// Whether `proto` can be inlined at a `new` site (`Op::Construct`): a
/// small base constructor (a base class constructor or an ordinary
/// function) — the kinds a site's `call_seq::ConstructFast` record, which
/// the guard requires, serves with an allocated `this` — whose body never returns explicitly (falling off its
/// end yields `this`), reads `new.target` only through `Op::LoadNewTarget`
/// (the constructor itself, which such a `new` passes as `new.target`), and
/// is otherwise what [`callee_ok`] accepts.
#[must_use]
pub fn construct_ok(proto: &FnProto) -> bool {
    construct_ok_sized(proto, false, true)
}

/// [`construct_ok`] as [`callee_ok_sized`] is [`callee_ok`]: a `new` in a
/// loop of its caller takes the loop sites' larger limits too, which a
/// constructor of a couple of dozen fields needs (its adds to the fresh
/// object then take their fresh-chain fast paths, `recv_cache::fresh_adds`,
/// instead of a called body's general adds).
fn construct_ok_sized(proto: &FnProto, spliced: bool, in_loop: bool) -> bool {
    let (max_ops, max_regs) = limits(spliced, in_loop);
    if proto.is_async
        || proto.is_generator
        || proto.rest_from.is_some()
        || proto.ops.is_empty()
        || !size_ok(proto, max_ops)
        || proto.n_regs > max_regs
        || proto.n_params + proto.n_captures >= proto.n_regs
        || (proto.derived && !derived_ok(proto))
    {
        return false;
    }
    let n = proto.ops.len();
    proto.ops.iter().enumerate().all(|(pc, op)| match op {
        Op::Jump { target } => loop_ok(proto, pc, *target),
        Op::JumpIfFalse { target, .. } => *target > pc && *target <= n,
        Op::LoadNewTarget { .. } => true,
        // (A derived constructor's own end, see `derived_ok`.)
        Op::Return { .. } => proto.derived && pc + 1 == n,
        _ => {
            let mut o = op.clone();
            remap(&mut o, &|r| r, &|t| t)
        }
    })
}

/// Whether the derived class constructor `p` has the one shape inlined at a
/// construct site (see [`construct_site`]): its `this` (the register after
/// the captures, which the guard leaves unbound) is written by exactly one
/// op, a `super(…)` with its arguments in registers (`Op::SuperCallArgs`)
/// that every run reaches once — no branch before it, none after it back
/// to it or before it — and the body ends with the implicit
/// `return undefined` (`LoadConst undefined`, `Op::DerivedResult` of it,
/// `return`), which nothing branches past the `LoadConst` into and no
/// other `return` precedes. Then a run that does not throw binds `this`
/// exactly once, to the object its super constructor made, and returns
/// it: `[[Construct]]`'s checks (an object result; `this` bound) hold, so
/// the inlined body's result is that `this`.
fn derived_ok(p: &FnProto) -> bool {
    let n = p.ops.len();
    let this = (p.n_params + p.n_captures) as Reg;
    let [
        ..,
        Op::LoadConst { dst: u, value },
        Op::DerivedResult {
            dst: d,
            src,
            this: t,
        },
        Op::Return { src: r },
    ] = &p.ops[..]
    else {
        return false;
    };
    if value.to_bits() != NanBox::undefined().to_bits() || src != u || *t != this || r != d {
        return false;
    }
    // The `super(…)`: the one call op writing `this`. (In a body that
    // inlined it, `Candidate::nested`, its guards' blocks precede it, from
    // `g`, each binding `this` after its leave, and branch only within
    // them or to just past the call.)
    let Some(s) = p.ops.iter().position(
        |o| matches!(o, Op::SuperCallArgs { this: st, dst, .. } if *st == this && *dst != this),
    ) else {
        return false;
    };
    let g = p
        .ops
        .iter()
        .position(|o| matches!(o, Op::InlineGuard { call, .. } if *call == s))
        .unwrap_or(s);
    let binds = |pc: usize| {
        (g..s).contains(&pc)
            && pc > 0
            && matches!(p.ops[pc - 1], Op::InlineLeave)
            && matches!(p.ops[pc], Op::Move { dst, .. } if dst == this)
    };
    if p.ops
        .iter()
        .enumerate()
        .any(|(pc, o)| pc != s && !binds(pc) && writes_reg(o, this))
    {
        return false;
    }
    p.ops.iter().enumerate().all(|(pc, o)| match o {
        Op::Jump { target } | Op::JumpIfFalse { target, .. } => {
            if (g..=s).contains(&pc) {
                *target > g && *target <= s + 1
            } else {
                pc > s && *target > s && *target <= n - 3
            }
        }
        Op::Return { .. } => pc + 1 == n,
        // (An inlined super constructor's own is its body's.)
        Op::DerivedResult { this: t, .. } => *t != this || pc + 2 == n,
        // (`super(...spread)`, `eval`, `arguments`: not this shape.)
        Op::SuperCall { .. } => false,
        _ => true,
    })
}

/// Whether `op` is a construct site an inlined body allocates or leaves
/// unbound `this` for: a `new` (whose `new.target` is the constructor) or
/// a `super(…)` with its arguments in registers (`new.target` a register;
/// the result also binds the caller's `this`).
fn construct_site(op: &Op) -> bool {
    matches!(op, Op::Construct { .. } | Op::SuperCallArgs { .. })
}

/// Whether call op `o` is one the tier serves without a call sequence when
/// its callee is the built-in its key names: a `Math` function computed in
/// line (`super::inline_math`), or a small static built-in called directly
/// as a pure leaf (`Number.isFinite(v)`, `Array.isArray(x)`:
/// `super::direct_call`), neither of which pushes the pending activation.
fn lean_builtin(o: &Op) -> bool {
    super::inline_math(o).is_some()
        || match o {
            Op::CallMethod { key, args, .. } => {
                super::direct_call::kind_of(key, args.len()).is_some()
            }
            _ => false,
        }
}

/// Whether op `pc` of `p` is on a straight path to a `throw` (the
/// `new RangeError(…)` of a setter's validation): the ops after it reach a
/// `Throw` with no branch or return between, so a call there is made only
/// when the body throws, which is no path inlining is for.
fn throw_path(p: &FnProto, pc: usize) -> bool {
    for o in p.ops.iter().skip(pc + 1) {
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
}

/// Whether every call op in `p` (a callee body, maybe with calls of its own
/// spliced in) is the fallback of one of its inlined calls' guards: run as
/// guarded, it makes no call.
fn calls_only_inlined(p: &FnProto) -> bool {
    let fallbacks: Vec<usize> = p
        .ops
        .iter()
        .filter_map(|o| match o {
            Op::InlineGuard { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    p.ops.iter().enumerate().all(|(pc, o)| {
        // (A `Math` function the tier computes in line, or a small static
        // built-in it calls directly as a leaf, pushes nothing when it is
        // the built-in: `lean_builtin`.)
        lean_builtin(o)
            || throw_path(p, pc)
            || !matches!(
                o,
                Op::CallMethod { .. }
                    | Op::CallValue { .. }
                    | Op::CallWithMethod { .. }
                    | Op::CallKey { .. }
                    | Op::Construct { .. }
                    | Op::SuperCallArgs { .. }
                    | Op::SuperCall { .. }
            )
            || fallbacks.contains(&pc)
    })
}

/// Whether a way of a polymorphic site may inline the callee body `p`
/// (maybe with calls of its own spliced in): one whose every call is the
/// fallback of its inlined calls' guards ([`calls_only_inlined`]), or, at a
/// site in a loop of the caller (`in_loop`), one whose calls the
/// activation pushes for at most once per call of the body as
/// [`loop_calls_lean`] takes them and that has a way to its return making
/// none of them ([`call_free_return`]) — a constraint's `propagate` that
/// calls `s.set(…)` only when it narrows a domain: its call sequence costs
/// every iteration of the caller's loop, the push only the iterations that
/// call. (A body that calls on every path, a closure that resumes a
/// coroutine, would push on every call: what inlining saved.)
/// `KATAAN_JIT_LOOPINL=0`: the first kind only.
fn poly_calls_ok(p: &FnProto, in_loop: bool) -> bool {
    calls_only_inlined(p)
        || (in_loop && loop_inl_enabled() && loop_calls_lean(p) && call_free_return(p))
}

/// Whether some path through the callee body `p` reaches a `return`
/// without passing a call op other than an inline `Math` function's (an
/// inlined call's guard hit skips its fallback call).
fn call_free_return(p: &FnProto) -> bool {
    let n = p.ops.len();
    let mut seen = alloc::vec![false; n];
    let mut work = alloc::vec![0usize];
    while let Some(pc) = work.pop() {
        if pc >= n || seen[pc] {
            continue;
        }
        seen[pc] = true;
        let op = &p.ops[pc];
        if is_call(op) && !lean_builtin(op) {
            continue;
        }
        match op {
            Op::Return { .. } => return true,
            Op::Throw { .. } => {}
            Op::Jump { target } => work.push(*target),
            Op::JumpIfFalse { target, .. } => {
                work.push(*target);
                work.push(pc + 1);
            }
            _ => work.push(pc + 1),
        }
    }
    false
}

/// Whether `op` makes a call (of a value, a method, a constructor or
/// `super`).
fn is_call(op: &Op) -> bool {
    matches!(
        op,
        Op::CallMethod { .. }
            | Op::CallValue { .. }
            | Op::CallWithMethod { .. }
            | Op::CallKey { .. }
            | Op::Construct { .. }
            | Op::SuperCallArgs { .. }
            | Op::SuperCall { .. }
    )
}

/// Whether a looping callee `p` (a callee body, maybe with calls of its
/// own spliced in) pushes its pending activation on no iteration of its
/// loops as its calls were seen to go: every call inside a loop (a
/// back-edge's span) is one [`calls_only_inlined`] takes, or one never
/// seen calling a JavaScript function (`native_call::no_script_callee`: a
/// built-in its site serves, `m.has(k)`, `a.push(x)`, ...; or one not made
/// yet). A call outside every loop pushes the activation at most once per
/// call of the body, as a body without loops may (`return m.get(k)` after
/// a lookup loop's `m.has(k)`, a `throw new Error(...)` after the loop, a
/// heap's `h.push(x)` before its sift-up loop). The guess only decides
/// where inlining pays: an inlined call is compiled with its full slow
/// path either way. `KATAAN_JIT_INLLOOP=0` keeps [`calls_only_inlined`]
/// (read once per process).
fn loop_calls_lean(p: &FnProto) -> bool {
    if !inl_loop_enabled() {
        return calls_only_inlined(p);
    }
    let fallbacks: Vec<usize> = p
        .ops
        .iter()
        .filter_map(|o| match o {
            Op::InlineGuard { call, .. } => Some(*call),
            _ => None,
        })
        .collect();
    let spans: Vec<(usize, usize)> = p
        .ops
        .iter()
        .enumerate()
        .filter_map(|(pc, o)| match o {
            Op::Jump { target } if *target <= pc => Some((*target, pc)),
            _ => None,
        })
        .collect();
    p.ops.iter().enumerate().all(|(pc, o)| {
        !is_call(o)
            || !spans.iter().any(|&(lo, hi)| (lo..=hi).contains(&pc))
            || super::inline_math(o).is_some()
            || fallbacks.contains(&pc)
            || crate::nbvm::native_call::no_script_callee(p, pc)
    })
}

/// Whether a looping callee may make script-free calls in its loops and any
/// call outside them ([`loop_calls_lean`]; `KATAAN_JIT_INLLOOP=0` turns it
/// off, read once per process).
#[cfg(feature = "std")]
fn inl_loop_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INLLOOP").is_none_or(|v| v != "0"))
}

/// [`inl_loop_enabled`] without `std`: on.
#[cfg(not(feature = "std"))]
const fn inl_loop_enabled() -> bool {
    true
}

/// Whether every `super(…)` in `p` (a callee body, maybe with calls of its
/// own spliced in) is the fallback of one of its inlined calls' guards.
fn super_inlined(p: &FnProto) -> bool {
    p.ops.iter().enumerate().all(|(pc, o)| {
        !matches!(o, Op::SuperCallArgs { .. } | Op::SuperCall { .. })
            || p.ops
                .iter()
                .any(|g| matches!(g, Op::InlineGuard { call, .. } if *call == pc))
    })
}

/// Renumbers `op`'s registers by `reg` and its branch targets by `target`;
/// `false` (leaving `op` partly changed) for an op the splice does not take.
fn remap(op: &mut Op, reg: &dyn Fn(Reg) -> Reg, target: &dyn Fn(usize) -> usize) -> bool {
    match op {
        Op::LoadConst { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::TypeofGlobal { dst, .. }
        | Op::NewObject { dst }
        | Op::NewBox { dst }
        | Op::NewString { dst, .. }
        | Op::NewArray { dst, .. } => *dst = reg(*dst),
        Op::Add { dst, a, b }
        | Op::Sub { dst, a, b }
        | Op::Mul { dst, a, b }
        | Op::Div { dst, a, b }
        | Op::Mod { dst, a, b }
        | Op::ValueBin { dst, a, b, .. }
        | Op::Compare { dst, a, b, .. }
        | Op::Lt { dst, a, b }
        | Op::AddValue { dst, a, b }
        | Op::StrictEq { dst, a, b }
        | Op::Relational { dst, a, b, .. } => {
            *dst = reg(*dst);
            *a = reg(*a);
            *b = reg(*b);
        }
        Op::TypeOf { dst, a } | Op::BitNot { dst, a } | Op::Neg { dst, a } | Op::Not { dst, a } => {
            *dst = reg(*dst);
            *a = reg(*a);
        }
        Op::Move { dst, src }
        | Op::SwitchStr { dst, src, .. }
        | Op::SwitchNum { dst, src, .. }
        | Op::StrEqConst { dst, src, .. }
        | Op::ToStr { dst, src }
        | Op::ToStrLazy { dst, src }
        | Op::ToNumeric { dst, src }
        | Op::Step { dst, src, .. }
        | Op::ToKey { dst, src }
        | Op::CellGet { dst, cell: src }
        | Op::ArrayLen { dst, arr: src }
        | Op::GetProp { dst, obj: src, .. } => {
            *dst = reg(*dst);
            *src = reg(*src);
        }
        Op::GetElem {
            dst,
            arr: a,
            index: b,
        }
        | Op::GetKey {
            dst,
            obj: a,
            key: b,
        } => {
            *dst = reg(*dst);
            *a = reg(*a);
            *b = reg(*b);
        }
        Op::SetElem {
            arr: a,
            index: b,
            src,
        }
        | Op::SetKey {
            obj: a,
            key: b,
            src,
        }
        | Op::SetKeyStrict {
            obj: a,
            key: b,
            src,
        } => {
            *a = reg(*a);
            *b = reg(*b);
            *src = reg(*src);
        }
        Op::SetProp { obj, src, .. }
        | Op::SetPropStrict { obj, src, .. }
        | Op::CellSet { cell: obj, src } => {
            *obj = reg(*obj);
            *src = reg(*src);
        }
        Op::Concat { dst, parts }
        | Op::NewArrayFrom { dst, elems: parts }
        | Op::PlainPrims { dst, regs: parts } => {
            *dst = reg(*dst);
            for p in parts.iter_mut() {
                *p = reg(*p);
            }
        }
        Op::StoreGlobal { src, resolved, .. } => {
            *src = reg(*src);
            if let Some(r) = resolved {
                *r = reg(*r);
            }
        }
        Op::RequireObjectCoercible { src, .. }
        | Op::CheckTdz { src }
        | Op::Throw { src }
        | Op::Return { src }
        | Op::BindThis { this: src } => *src = reg(*src),
        Op::ThrowTypeError { .. } | Op::ThrowReferenceError { .. } => {}
        Op::MakeClosure { dst, captures, .. } => {
            *dst = reg(*dst);
            for a in captures.iter_mut() {
                *a = reg(*a);
            }
        }
        Op::LoadFunc { dst, .. } => *dst = reg(*dst),
        Op::InitProp { obj, src, .. } => {
            *obj = reg(*obj);
            *src = reg(*src);
        }
        Op::NewObjectLit { dst, lit } => {
            *dst = reg(*dst);
            for s in lit.srcs.iter_mut() {
                *s = reg(*s);
            }
        }
        Op::HasProp { dst, key, obj } => {
            *dst = reg(*dst);
            *key = reg(*key);
            *obj = reg(*obj);
        }
        Op::InstanceOf { dst, obj, .. } => {
            *dst = reg(*dst);
            *obj = reg(*obj);
        }
        Op::ArrayUnpack {
            ok,
            src,
            dsts,
            rest,
        } => {
            *ok = reg(*ok);
            *src = reg(*src);
            for d in dsts.iter_mut() {
                *d = reg(*d);
            }
            if let Some(r) = rest {
                *r = reg(*r);
            }
        }
        // (A `super` site's chain cache starts cold in the splice's copy.)
        Op::SuperGet {
            dst,
            home,
            key,
            this,
            ..
        } => {
            *dst = reg(*dst);
            *home = reg(*home);
            *key = reg(*key);
            *this = reg(*this);
        }
        Op::SuperSet {
            home,
            key,
            src,
            this,
            ..
        }
        | Op::SuperSetBase {
            base: home,
            key,
            src,
            this,
            ..
        } => {
            *home = reg(*home);
            *key = reg(*key);
            *src = reg(*src);
            *this = reg(*this);
        }
        Op::SuperBase { dst, home } => {
            *dst = reg(*dst);
            *home = reg(*home);
        }
        // An array pattern's protocol steps (a fast-mode iterator keeps its
        // array in the register after `iter`, which the renumbering keeps
        // adjacent: both are the body's own).
        Op::IterOpen { iter, next, src } => {
            *iter = reg(*iter);
            *next = reg(*next);
            *src = reg(*src);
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
            *dst = reg(*dst);
            *done = reg(*done);
            *iter = reg(*iter);
            *next = reg(*next);
        }
        Op::IterClose { iter, done, .. } => {
            *iter = reg(*iter);
            *done = reg(*done);
        }
        // (A private element's site memo starts cold in the splice's copy.)
        Op::PrivateGet { dst, obj, key, .. } | Op::PrivateIn { dst, obj, key, .. } => {
            *dst = reg(*dst);
            *obj = reg(*obj);
            *key = reg(*key);
        }
        Op::PrivateSet { obj, key, src, .. } => {
            *obj = reg(*obj);
            *key = reg(*key);
            *src = reg(*src);
        }
        // A call the callee's body inlined itself (see `Candidate::nested`).
        Op::InlineGuard {
            dst,
            call,
            callee,
            args,
            caps,
            ..
        } => {
            *dst = reg(*dst);
            *call = target(*call);
            *callee = reg(*callee);
            *caps = reg(*caps);
            for a in args.iter_mut() {
                *a = reg(*a);
            }
        }
        Op::InlineLeave => {}
        // A derived constructor's own steps (`derived_ok`).
        Op::SuperCtor { dst, f } => {
            *dst = reg(*dst);
            *f = reg(*f);
        }
        Op::InitFields { ctor, this } => {
            *ctor = reg(*ctor);
            *this = reg(*this);
        }
        Op::DerivedResult { dst, src, this } => {
            *dst = reg(*dst);
            *src = reg(*src);
            *this = reg(*this);
        }
        Op::SuperCallArgs {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            *dst = reg(*dst);
            *ctor = reg(*ctor);
            *new_target = reg(*new_target);
            *this = reg(*this);
            for a in args.iter_mut() {
                *a = reg(*a);
            }
        }
        // Calls: an inlined body may call (see the module docs).
        Op::GetMethod { dst, obj, .. } => {
            *dst = reg(*dst);
            *obj = reg(*obj);
        }
        Op::CallMethod {
            dst, recv: c, args, ..
        }
        | Op::CallValue {
            dst,
            callee: c,
            args,
            ..
        }
        | Op::Construct { dst, ctor: c, args } => {
            *dst = reg(*dst);
            *c = reg(*c);
            for a in args.iter_mut() {
                *a = reg(*a);
            }
        }
        Op::CallWithMethod {
            dst,
            callee: c,
            recv: k,
            args,
            ..
        }
        | Op::CallKey {
            dst,
            recv: c,
            key: k,
            args,
        } => {
            *dst = reg(*dst);
            *c = reg(*c);
            *k = reg(*k);
            for a in args.iter_mut() {
                *a = reg(*a);
            }
        }
        Op::Jump { target: t } => *t = target(*t),
        Op::JumpIfFalse { cond, target: t } => {
            *cond = reg(*cond);
            *t = target(*t);
        }
        // An environment op (a free name of a `Function`-made body, a
        // CommonJS module's say): it reads and writes only the registers
        // it names (its interpreter arm runs it). A direct `eval` names
        // its caller's frame: never spliced.
        Op::Env {
            kind, dst, regs, ..
        } if *kind != crate::nbvm::EK_EVAL => {
            *dst = reg(*dst);
            for r in regs.iter_mut() {
                *r = reg(*r);
            }
        }
        // A tail call guard: an inlined body is no activation of its own
        // (its frame is the caller's, which the guard must not end), and
        // its depth is bounded, so the guarded call is just the call: the
        // guard becomes a no-op (a register's copy to itself).
        Op::TailCallGuard { callee: r, .. }
        | Op::TailSpreadGuard { callee: r, .. }
        | Op::TailMethodGuard { recv: r, .. } => {
            let r = reg(*r);
            *op = Op::Move { dst: r, src: r };
        }
        _ => return false,
    }
    true
}

/// The call op at a site, as `(dst, callee or receiver, args, this)`: a
/// method call (`this` its receiver), a call of a value (`this` undefined),
/// a call of a method read before its arguments, a property read that
/// calls an inherited getter, or a property write that calls an inherited
/// setter (whose result is dropped: `dst` is [`Reg::MAX`], see
/// [`discards`]).
fn call_parts(op: &Op) -> Option<(Reg, Reg, &[Reg], Option<Reg>)> {
    match op {
        Op::GetProp { dst, obj, .. } => Some((*dst, *obj, &[], Some(*obj))),
        Op::SetProp { obj, src, .. } | Op::SetPropStrict { obj, src, .. } => {
            Some((Reg::MAX, *obj, core::slice::from_ref(src), Some(*obj)))
        }
        // (`this` is the object the guard allocates.)
        Op::Construct { dst, ctor, args } => Some((*dst, *ctor, args, None)),
        // (Likewise; `new.target` and the `this` the result binds are
        // the op's own, see `super_parts`.)
        Op::SuperCallArgs {
            dst, ctor, args, ..
        } => Some((*dst, *ctor, args, None)),
        Op::CallMethod {
            dst,
            recv,
            key,
            args,
        } if key != "caller" => Some((*dst, *recv, args, Some(*recv))),
        Op::CallValue {
            dst, callee, args, ..
        } => Some((*dst, *callee, args, None)),
        Op::CallWithMethod {
            dst,
            callee,
            recv,
            args,
            ..
        } => Some((*dst, *callee, args, Some(*recv))),
        _ => None,
    }
}

/// Whether the call at a site has no destination (a property write's
/// setter, whose result is dropped): its inlined body's result goes to a
/// scratch register above every way's window instead.
fn discards(op: &Op) -> bool {
    matches!(op, Op::SetProp { .. } | Op::SetPropStrict { .. })
}

/// A computed-key call `recv[key](args)` (`Op::CallKey`) is inlined as its
/// two halves: the element read into the scratch register `m` (above the
/// callee's window), then the call of `m` with `this` the receiver —
/// `Op::CallWithMethod` with no key, the plain call, exactly `Op::CallKey`'s
/// call half (the arguments are registers the read cannot change). `None`
/// for any other op.
fn split_call_key(op: &Op, m: Reg) -> Option<(Op, Op)> {
    let Op::CallKey {
        dst,
        recv,
        key,
        args,
    } = op
    else {
        return None;
    };
    Some((
        Op::GetKey {
            dst: m,
            obj: *recv,
            key: *key,
        },
        Op::CallWithMethod {
            dst: *dst,
            callee: m,
            recv: *recv,
            key: alloc::string::String::new(),
            args: args.clone(),
        },
    ))
}

/// A spread call `f(items…, ...src)` (`Op::CallSpreadPlain`) is inlined,
/// for a callee of `n_params` parameters, as its spread into the scratch
/// registers from `from` on — `Op::SpreadInto`, which takes only a spread
/// that runs no code and yields exactly the `k` elements the parameters
/// leave after the items (so the inlined activation's arguments are the
/// call's), its `ok` the scratch register `flag` — then the plain call of
/// `items…` and those registers with `this` the call's (`Op::CallWithMethod`
/// with no key, the guard's fallback). The site, as spliced:
///
/// ```text
///       SpreadInto { ok: flag, src, dsts }
///       JumpIfFalse flag → S
///       the way (guard … InlineLeave), then ok = flag, Jump E
///       CallWithMethod { dst, callee, recv: this, args: items… dsts… }
///       ok = flag
///       Jump E
/// S     the CallSpreadPlain itself (any other spread)
/// E     past the site: the op after it, or the spread's own test of `ok`
///       jumped over (it would fall through to its jump)
/// ```
///
/// `None` for any other op. (Returns the spread, the call, `ok` and the
/// argument count.)
fn split_spread(op: &Op, n_params: usize, from: Reg) -> Option<(Op, Op, Reg, usize)> {
    let Op::CallSpreadPlain {
        dst,
        callee,
        this,
        items,
        src,
        ok,
    } = op
    else {
        return None;
    };
    let k = n_params.saturating_sub(items.len());
    let dsts: Vec<Reg> = (0..k).map(|i| from + i as Reg).collect();
    let flag = from + k as Reg;
    let mut args = items.clone();
    args.extend_from_slice(&dsts);
    Some((
        Op::SpreadInto {
            ok: flag,
            src: *src,
            dsts,
        },
        Op::CallWithMethod {
            dst: *dst,
            callee: *callee,
            recv: *this,
            key: alloc::string::String::new(),
            args,
        },
        *ok,
        items.len() + k,
    ))
}

/// The ops a spread site (`split_spread`) adds to its way's block and its
/// call: the spread and its test, the way's `ok` move, the call's `ok` move
/// and jump, and the spread call itself.
const SPREAD_EXTRA: usize = 6;

/// Splices the callees `pick` names into `proto`'s bytecode (see the module
/// docs); `warm` is the caller's warm inline caches by its own pc. `None` when
/// no call was inlined.
#[must_use]
pub fn expand<'a>(
    proto: &FnProto,
    warm: &[Option<WarmEntry>],
    pick: &dyn Fn(usize, &Op) -> Vec<Candidate<'a>>,
) -> Option<Expanded> {
    let base = proto.n_regs;
    // Each site's ways that can be inlined, with their costs (see
    // `Way`), before the budget picks among them.
    let mut cands_at: Vec<(usize, Vec<Way<'a>>)> = Vec::new();
    let depth = loop_depth(proto);
    for (pc, op) in proto.ops.iter().enumerate() {
        // (A computed-key call's callee is its read's scratch register, above
        // the caller's: its receiver and key must be the caller's.)
        let split = split_call_key(op, Reg::MAX);
        // (A spread call's: its items' call; its spread and `ok` registers
        // must be the caller's.)
        let spread = match op {
            Op::CallSpreadPlain { src, ok, .. }
                if (*src as usize) < base && (*ok as usize) < base =>
            {
                split_spread(op, 0, 0)
            }
            _ => None,
        };
        let parts = match (&split, &spread, op) {
            (Some((_, call)), _, Op::CallKey { key, .. }) if (*key as usize) < base => {
                call_parts(call).map(|(d, _, a, t)| (d, 0, a, t))
            }
            (Some(_), _, _) => None,
            (None, Some((_, call, _, _)), _) => call_parts(call),
            (None, None, Op::CallSpreadPlain { .. }) => None,
            (None, None, _) => call_parts(op),
        };
        let Some((dst, callee, args, this)) = parts else {
            continue;
        };
        if args.len() > 32
            || ((dst as usize) >= base && !discards(op))
            || (callee as usize) >= base
            || this.is_some_and(|t| (t as usize) >= base)
            || args.iter().any(|&a| (a as usize) >= base)
            || super_parts(op).is_some_and(|(nt, t)| (nt as usize) >= base || (t as usize) >= base)
        {
            continue;
        }
        let cands = pick(pc, op);
        // A polymorphic site's ways: a call of a method or of a value
        // (whose later guards reuse the callee the first found, or read
        // its register again).
        let poly_ok = matches!(
            op,
            Op::CallMethod { .. }
                | Op::CallValue { .. }
                | Op::CallWithMethod { .. }
                | Op::CallKey { .. }
                | Op::GetProp { .. }
                | Op::SetProp { .. }
                | Op::SetPropStrict { .. }
        );
        if cands.len() > 1 && !poly_ok {
            continue;
        }
        let mut ways: Vec<Way<'a>> = Vec::new();
        let poly = cands.len() > 1;
        // (A site in a loop of the caller takes the larger limits: `limits`.)
        let in_loop = depth[pc] > 0;
        for c in cands.into_iter().take(MAX_WAYS) {
            // (Elsewhere, the function itself within the plain limits, as
            // before its own calls were spliced in.)
            if !in_loop && !plain_size_ok(c.proto) {
                continue;
            }
            let c = site_body(c);
            // (A tail call `untail` left: its callee would not inline.)
            if c.proto.ops.iter().any(is_tail) {
                continue;
            }
            // A polymorphic site's way inlines only a body that calls
            // nothing but through its own inlined calls' guards (an inner
            // call's activation pushes cost about what the call saved) —
            // but at a site in a loop, one may also call as a looping body
            // may (`poly_calls_ok`). So does one that loops: its calls
            // would push the activation on every iteration — but for the
            // calls outside its loops and those a built-in serves without
            // one (`loop_calls_lean`).
            if (poly && !poly_calls_ok(&c.proto, in_loop))
                || (loops(&c.proto) && !loop_calls_lean(&c.proto))
            {
                continue;
            }
            // A derived constructor only with its own `super(…)` inlined
            // too: else that call would push the inlined activations on
            // every construct, costing about what inlining saved.
            if c.proto.derived && !super_inlined(&c.proto) {
                continue;
            }
            let spliced = matches!(c.proto, alloc::borrow::Cow::Owned(_));
            let ok = if construct_site(op) {
                construct_ok_sized(&c.proto, spliced, in_loop)
            } else {
                callee_ok_sized(&c.proto, spliced, in_loop)
            };
            if !ok
                || (c.key >> 32) as usize != c.proto.n_captures
                || ways.iter().any(|w| w.site.key == c.key)
            {
                continue;
            }
            // (A spread's scratch registers: its arguments and its flag.)
            let spread_regs = match &spread {
                Some(_) => match split_spread(op, c.proto.n_params, 0) {
                    Some((_, _, _, argc)) if argc <= 32 => argc + 1,
                    _ => continue,
                },
                None => 0,
            };
            ways.push(Way {
                cost: c.proto.ops.len() + c.proto.n_regs + 6 + SPREAD_EXTRA,
                window: c.proto.n_regs
                    + 1
                    + usize::from(split.is_some() || discards(op))
                    + spread_regs,
                site: c,
            });
        }
        if !ways.is_empty() {
            cands_at.push((pc, ways));
        }
    }
    // The budget: sites in loops first, the most deeply nested first, then
    // in order — a site's ways in order — while what the caller adds stays
    // within [`MAX_ADDED_OPS`].
    let mut order: Vec<usize> = (0..cands_at.len()).collect();
    order.sort_by_key(|&i| (core::cmp::Reverse(depth[cands_at[i].0]), cands_at[i].0));
    let mut picked: Vec<Vec<Site<'a>>> = (0..cands_at.len()).map(|_| Vec::new()).collect();
    let mut pending: Vec<Vec<Option<Way<'a>>>> = cands_at
        .iter_mut()
        .map(|(_, ws)| core::mem::take(ws).into_iter().map(Some).collect())
        .collect();
    let mut added = 0usize;
    let mut window = 0usize;
    for &i in &order {
        for w in pending[i].iter_mut() {
            let Some(way) = w.take() else { continue };
            if added + way.cost > MAX_ADDED_OPS {
                continue;
            }
            added += way.cost;
            window = window.max(way.window);
            picked[i].push(way.site);
        }
    }
    let sites: Vec<(usize, Vec<Site<'a>>)> = cands_at
        .into_iter()
        .zip(picked)
        .filter(|(_, ws)| !ws.is_empty())
        .map(|((pc, _), ws)| (pc, ws))
        .collect();
    if sites.is_empty() || base + window > 0xffff {
        return None;
    }
    let n_regs = base + window;
    let undefined = NanBox::undefined();
    let mut windows = Windows(Vec::new());
    let mut ops: Vec<Op> = Vec::with_capacity(proto.ops.len() + added);
    let mut nwarm: Vec<Option<WarmEntry>> = Vec::with_capacity(proto.ops.len() + added);
    let mut orig_of: Vec<u32> = Vec::with_capacity(proto.ops.len() + added + 1);
    let mut nsrc: Vec<u64> = Vec::with_capacity(proto.ops.len() + added);
    let mut new_of: Vec<u32> = Vec::with_capacity(proto.ops.len() + 1);
    let mut demote: Vec<(usize, Reg)> = Vec::new();
    let mut kinds: Vec<(usize, u8)> = Vec::new();
    // First pass: each own pc's new pc (an inlined site's own pc is its
    // guard's, so a branch to the call enters the guard).
    let mut next = 0usize;
    let mut si = 0usize;
    for (pc, op) in proto.ops.iter().enumerate() {
        new_of.push(u32::try_from(next).ok()?);
        if si < sites.len() && sites[si].0 == pc {
            next += sites[si]
                .1
                .iter()
                .map(|c| way_len(&c.proto, op, &mut windows))
                .sum::<usize>()
                + 1;
            if matches!(op, Op::CallKey { .. }) {
                next += 1;
            }
            // (A spread's own two before its way, three after its call.)
            if matches!(op, Op::CallSpreadPlain { .. }) {
                next += 5;
            }
            si += 1;
        } else {
            next += 1;
        }
    }
    new_of.push(u32::try_from(next).ok()?);
    let own = |t: usize| new_of[t.min(proto.ops.len())] as usize;
    let mut si = 0usize;
    for (pc, op) in proto.ops.iter().enumerate() {
        let w = warm.get(pc).cloned().flatten();
        if si < sites.len() && sites[si].0 == pc {
            let site_ways = &sites[si].1;
            si += 1;
            // A `new`: the guard also allocates `this`, into the register
            // after the captures (the callee's `this` slot).
            let construct = construct_site(op);
            // A `super(…)`: its `new.target` register, and the caller's
            // `this` its result binds (after the inlined body leaves).
            let sup = super_parts(op);
            let rb = |r: Reg| -> Reg { (base + r as usize) as Reg };
            // (A computed-key call's method register is above every way's
            // window.)
            let top = site_ways.iter().map(|c| c.proto.n_regs).max().unwrap_or(0);
            let split = split_call_key(op, rb((top + 1) as Reg));
            let mut w = w;
            // A spread call (monomorphic): its spread first (a branch to
            // the call enters it), then the way and the plain call of its
            // arguments; the spread call itself after those, for any other
            // spread (see `split_spread`).
            let spread = match site_ways.first() {
                Some(c) if split.is_none() => {
                    split_spread(op, c.proto.n_params, rb((top + 1) as Reg))
                }
                _ => None,
            };
            // (Past the site: over the spread's own test of `ok` when it
            // falls through to a jump.)
            let spread_end = match (proto.ops.get(pc + 1), proto.ops.get(pc + 2)) {
                (Some(Op::JumpIfFalse { cond, target }), Some(Op::Jump { target: t }))
                    if spread.as_ref().is_some_and(|s| s.2 == *cond) && *target == pc + 3 =>
                {
                    own(*t)
                }
                _ => own(pc + 1),
            };
            let mut spread_tail: Option<(Reg, Reg, Option<WarmEntry>)> = None;
            let op = match (split, spread) {
                (_, Some((pre, call, ok, _))) => {
                    let Op::SpreadInto { ok: flag, .. } = pre else {
                        return None;
                    };
                    let ways_len = site_ways
                        .iter()
                        .map(|c| way_len(&c.proto, op, &mut windows))
                        .sum::<usize>();
                    let target = ops.len() + 2 + ways_len + 3;
                    for o in [pre, Op::JumpIfFalse { cond: flag, target }] {
                        ops.push(o);
                        nwarm.push(None);
                        nsrc.push(NO_SRC);
                        orig_of.push(u32::MAX);
                    }
                    spread_tail = Some((ok, flag, w.take()));
                    alloc::borrow::Cow::Owned(call)
                }
                (Some((read, call)), None) => {
                    // The read first (a branch to the call enters it); a
                    // throw from it is the call's, as `Op::CallKey`'s is.
                    ops.push(read);
                    nwarm.push(None);
                    nsrc.push(NO_SRC);
                    orig_of.push(u32::MAX);
                    w = None;
                    alloc::borrow::Cow::Owned(call)
                }
                (None, None) => alloc::borrow::Cow::Borrowed(op),
            };
            let spread_op = spread_tail.as_ref().map(|_| proto.ops[pc].clone());
            let op = &*op;
            let (dst, callee, args, this) = call_parts(op)?;
            // (A spread's way also sets its `ok`, before its jump past it.)
            let tail_move = usize::from(sup.is_some() || spread_tail.is_some());
            // (A dropped result: the scratch register above every way's
            // window.)
            let dst = if discards(op) {
                rb((top + 1) as Reg)
            } else {
                dst
            };
            // The ways' blocks in a row, then the call op itself.
            let shape = (args.len(), this.is_some());
            let fallback = ops.len()
                + site_ways
                    .iter()
                    .map(|c| {
                        block_len(&c.proto, op, &mut windows) + usize::from(spread_tail.is_some())
                    })
                    .sum::<usize>();
            let end = if spread_tail.is_some() {
                spread_end
            } else {
                fallback + 1
            };
            let n_ways = site_ways.len();
            for (way, c) in site_ways.iter().enumerate() {
                let p: &FnProto = &c.proto;
                let g = ops.len();
                let tmp = rb(p.n_regs as Reg);
                let next_way =
                    g + block_len(p, op, &mut windows) + usize::from(spread_tail.is_some());
                let leave = next_way - 2 - tail_move;
                macro_rules! emit {
                    ($o:expr, $w:expr, $ops:expr $(,)?) => {{
                        $ops.push($o);
                        nwarm.push($w);
                        nsrc.push(NO_SRC);
                        orig_of.push(u32::MAX);
                    }};
                }
                emit!(
                    Op::InlineGuard {
                        dst: tmp,
                        call: fallback,
                        key: c.key,
                        callee,
                        args: args.to_vec(),
                        caps: rb(p.n_params as Reg),
                        n_caps: (p.n_captures + usize::from(construct)) as u16,
                        poly: if n_ways > 1 {
                            (way | n_ways << 8) as u16
                        } else {
                            0
                        },
                    },
                    None,
                    ops
                );
                // The first guard's own pc is the call's (an entry, a branch to
                // it).
                if way == 0 {
                    *orig_of.last_mut()? = u32::try_from(pc).ok()?;
                }
                emit!(
                    Op::JumpIfFalse {
                        cond: tmp,
                        target: next_way,
                    },
                    None,
                    ops
                );
                // The register window, as `call_with_inner` lays it out — the
                // registers the body may read before writing them (the others'
                // values are never seen).
                let this_slot = p.n_params + p.n_captures;
                // The body's view of its registers: above the caller's, but
                // for those it shares with the caller.
                let shared: Vec<Option<Reg>> = (0..p.n_regs)
                    .map(|r| {
                        if !copied_param(p, r, construct, shape) {
                            None
                        } else if r < p.n_params {
                            args.get(r).copied()
                        } else {
                            this
                        }
                    })
                    .collect();
                let view = |r: Reg| -> Reg {
                    shared
                        .get(r as usize)
                        .copied()
                        .flatten()
                        .unwrap_or_else(|| rb(r))
                };
                for &r in windows.get(p, construct) {
                    if (construct && r == this_slot) || shared[r].is_some() {
                        continue;
                    }
                    let o = if r < p.n_params {
                        match args.get(r) {
                            Some(&a) => Op::Move {
                                dst: rb(r as Reg),
                                src: a,
                            },
                            None => Op::LoadConst {
                                dst: rb(r as Reg),
                                value: undefined,
                            },
                        }
                    } else if let Some(t) = this.filter(|_| r == this_slot) {
                        Op::Move {
                            dst: rb(r as Reg),
                            src: t,
                        }
                    } else {
                        Op::LoadConst {
                            dst: rb(r as Reg),
                            value: undefined,
                        }
                    };
                    emit!(o, None, ops);
                }
                // The body: callee pc `j` at `body + body_pc(p, j)`.
                let body = ops.len();
                let tgt = |t: usize| body + body_pc(p, t, construct);
                // (The callee's demotion sites, where its ops land.)
                for &(q, r) in &c.demote {
                    if q < p.ops.len() && width(p, q, construct) > 0 && (r as usize) < p.n_regs {
                        demote.push((tgt(q), view(r)));
                    }
                }
                // (And its element access feedback.)
                for &(q, k) in &c.kinds {
                    if q < p.ops.len() && width(p, q, construct) > 0 {
                        kinds.push((tgt(q), k));
                    }
                }
                for (j, bop) in p.ops.iter().enumerate() {
                    let bw = c.warm.get(j).cloned().flatten();
                    match width(p, j, construct) {
                        0 => continue,
                        w if matches!(bop, Op::Return { .. }) => {
                            let Op::Return { src } = bop else {
                                return None;
                            };
                            // (A derived constructor's: `this`, see
                            // `derived_tail`.)
                            let this_reg = this_slot as Reg;
                            let src = if derived_tail(p, construct) {
                                &this_reg
                            } else {
                                src
                            };
                            // `return r`: the call's result, then (but from the
                            // last op) to the end.
                            emit!(
                                Op::Move {
                                    dst,
                                    src: view(*src)
                                },
                                None,
                                ops,
                            );
                            if w == 2 {
                                emit!(Op::Jump { target: leave }, None, ops);
                            }
                        }
                        // `new.target`: the constructor (see `construct_ok`),
                        // or a `super(…)`'s own.
                        _ if construct && let Op::LoadNewTarget { dst: d } = bop => {
                            emit!(
                                Op::Move {
                                    dst: rb(*d),
                                    src: sup.map_or(callee, |(nt, _)| nt),
                                },
                                None,
                                ops
                            );
                        }
                        _ => {
                            let mut o = bop.clone();
                            if !remap(&mut o, &view, &tgt) {
                                return None;
                            }
                            emit!(o, bw, ops);
                            if let Some(l) = nsrc.last_mut() {
                                *l = c.src.get(j).copied().unwrap_or(NO_SRC);
                            }
                        }
                    }
                }
                if falls_off(p) {
                    // A constructor's end yields `this`, a function's `undefined`.
                    let o = if construct {
                        Op::Move {
                            dst,
                            src: rb(this_slot as Reg),
                        }
                    } else {
                        Op::LoadConst {
                            dst,
                            value: undefined,
                        }
                    };
                    emit!(o, None, ops);
                }
                debug_assert_eq!(ops.len(), leave);
                emit!(Op::InlineLeave, None, ops);
                // `super(…)` binds the caller's `this` to its result (the
                // guard saw it unbound, and nothing but the caller's own
                // code writes its registers).
                if let Some((_, t)) = sup {
                    emit!(Op::Move { dst: t, src: dst }, None, ops);
                }
                if let Some((ok, flag, _)) = spread_tail {
                    emit!(Op::Move { dst: ok, src: flag }, None, ops);
                }
                emit!(Op::Jump { target: end }, None, ops);
                debug_assert_eq!(ops.len(), next_way);
            }
            debug_assert_eq!(ops.len(), fallback);
            // The call itself, with its warm cache.
            ops.push(op.clone());
            nwarm.push(w);
            nsrc.push(NO_SRC);
            orig_of.push(u32::MAX);
            // A spread's: `ok`, the jump past the site, the spread call.
            if let (Some((ok, flag, sw)), Some(sop)) = (spread_tail, spread_op) {
                for o in [Op::Move { dst: ok, src: flag }, Op::Jump { target: end }] {
                    ops.push(o);
                    nwarm.push(None);
                    nsrc.push(NO_SRC);
                    orig_of.push(u32::MAX);
                }
                ops.push(sop);
                nwarm.push(sw);
                nsrc.push(NO_SRC);
                orig_of.push(u32::MAX);
            }
            continue;
        }
        let mut o = op.clone();
        match &mut o {
            Op::Jump { target }
            | Op::JumpIfFalse { target, .. }
            | Op::PushHandler { target, .. } => {
                *target = own(*target);
            }
            Op::InlineGuard { .. } | Op::InlineLeave => return None,
            _ => {}
        }
        ops.push(o);
        nwarm.push(w);
        nsrc.push(NO_SRC);
        orig_of.push(u32::try_from(pc).ok()?);
    }
    orig_of.push(u32::try_from(proto.ops.len()).ok()?);
    debug_assert_eq!(ops.len() + 1, orig_of.len());
    debug_assert_eq!(ops.len(), nsrc.len());
    let mut derived: Vec<u64> = sites
        .iter()
        .flat_map(|(_, ways)| ways.iter().flat_map(|w| w.derived.iter().copied()))
        .collect();
    derived.sort_unstable();
    derived.dedup();
    let mut legacy: Vec<u64> = sites
        .iter()
        .flat_map(|(_, ways)| ways.iter().flat_map(|w| w.legacy.iter().copied()))
        .collect();
    legacy.sort_unstable();
    legacy.dedup();
    Some(Expanded {
        ops,
        n_regs,
        warm: nwarm,
        orig_of,
        new_of,
        src_of: nsrc,
        derived,
        legacy,
        demote,
        kinds,
    })
}

/// How many ops callee op `j` takes in the spliced body: a `return` is a
/// move of the result and (but for the last op) a jump to the end; a sloppy
/// function's `this` binding is dropped when nothing reads `this` (as the
/// lowering drops it in the function's own code: computing the bound value
/// has no effect) or, at a `new` site (`construct`), when it binds the
/// guard's freshly allocated object (`OrdinaryCallBindThis` of an object is
/// that object); a derived constructor's implicit `return undefined`, at a
/// construct site, is its `return` of `this` alone (see [`derived_tail`]);
/// anything else is itself.
fn width(p: &FnProto, j: usize, construct: bool) -> usize {
    if derived_tail(p, construct) && j + 3 >= p.ops.len() && j + 1 < p.ops.len() {
        return 0;
    }
    match &p.ops[j] {
        Op::Return { .. } => {
            if j + 1 == p.ops.len() && !falls_off(p) {
                1
            } else {
                2
            }
        }
        Op::BindThis { this } if construct && *this as usize == p.n_params + p.n_captures => 0,
        Op::BindThis { this }
            if !p
                .ops
                .iter()
                .enumerate()
                .any(|(i, o)| i != j && crate::bytecode::op_mentions_reg(o, *this)) =>
        {
            0
        }
        _ => 1,
    }
}

/// Whether `p`, inlined at a construct site (`construct`), is a derived
/// constructor: its last three ops are the implicit `return undefined`
/// (`derived_ok`), whose result is the `this` its one `super(…)` bound — so
/// the splice makes them one move of `this` to the call's result (the
/// `LoadConst` and `Op::DerivedResult`, which nothing else reads, take no
/// op).
fn derived_tail(p: &FnProto, construct: bool) -> bool {
    construct && p.derived && p.ops.len() >= 3
}

/// Whether control can fall off the callee's end (its last op is not a
/// `return`, or a branch goes to its end): the spliced body then ends with
/// `dst = undefined`.
fn falls_off(p: &FnProto) -> bool {
    let n = p.ops.len();
    !matches!(p.ops.last(), Some(Op::Return { .. }))
        || p.ops.iter().any(
            |o| matches!(o, Op::Jump { target } | Op::JumpIfFalse { target, .. } if *target == n),
        )
}

/// The offset, in the spliced body, of callee pc `t`; `t == len` is its end
/// (the fall-off op, if any).
fn body_pc(p: &FnProto, t: usize, construct: bool) -> usize {
    (0..t.min(p.ops.len()))
        .map(|j| width(p, j, construct))
        .sum()
}

/// The ops one inlined site (the call op `site`) takes before its call op:
/// guard, branch, window, body, fall-off, leave, a `super(…)`'s binding of
/// `this`, jump. (A construct site's guard writes `this`, see
/// [`construct_site`]; the site's shape is [`copied_param`]'s.)
fn block_len(p: &FnProto, site: &Op, windows: &mut Windows) -> usize {
    let (construct, shape) = (construct_site(site), site_shape(site));
    let this_slot = p.n_params + p.n_captures;
    let window = windows
        .get(p, construct)
        .iter()
        .filter(|&&r| !(construct && r == this_slot) && !copied_param(p, r, construct, shape))
        .count();
    2 + window
        + body_pc(p, p.ops.len(), construct)
        + usize::from(falls_off(p))
        + 2
        + usize::from(super_parts(site).is_some())
}

/// The ops one way of an inlined site takes ([`block_len`]; a spread
/// call's also sets its `ok`, see [`split_spread`]).
fn way_len(p: &FnProto, site: &Op, windows: &mut Windows) -> usize {
    match split_spread(site, p.n_params, 0) {
        Some((_, call, _, _)) => block_len(p, &call, windows) + 1,
        None => block_len(p, site, windows),
    }
}

/// [`window_regs`] of the callees one [`expand`] splices, each computed
/// once: by the callee's address (every one outlives the expansion) and
/// whether its site is a construct.
struct Windows(Vec<(*const FnProto, bool, Vec<usize>)>);

impl Windows {
    fn get(&mut self, p: &FnProto, construct: bool) -> &[usize] {
        let key = core::ptr::from_ref(p);
        let i = match self.0.iter().position(|e| e.0 == key && e.1 == construct) {
            Some(i) => i,
            None => {
                self.0.push((key, construct, window_regs(p, construct)));
                self.0.len() - 1
            }
        };
        &self.0[i].2
    }
}

/// A `super(…)` site's `(new.target, this)` registers (`Op::SuperCallArgs`:
/// the `this` its result binds); `None` for any other op.
fn super_parts(op: &Op) -> Option<(Reg, Reg)> {
    match op {
        Op::SuperCallArgs {
            new_target, this, ..
        } => Some((*new_target, *this)),
        _ => None,
    }
}

/// A call op's `(arguments, has a receiver)`, as [`copied_param`] asks them.
fn site_shape(op: &Op) -> (usize, bool) {
    // (A computed-key call inlines its call half, with the same parts.)
    if let Op::CallKey { args, .. } = op {
        return (args.len(), true);
    }
    call_parts(op).map_or((0, false), |(_, _, args, this)| {
        (args.len(), this.is_some())
    })
}

/// Whether callee register `r` is a parameter with an argument, or `this` with
/// a receiver (`shape`: the site's argument count, and whether it has one), that
/// the body never writes: it then needs no copy, and the body reads the
/// caller's register directly. Nothing can change that register while the
/// body runs: the caller is suspended at the call, the body writes only its
/// own registers and (at its returns, just before leaving) the call's
/// destination, and a captured variable lives in a box, not a register.
fn copied_param(p: &FnProto, r: usize, construct: bool, (argc, this): (usize, bool)) -> bool {
    let is_arg = r < p.n_params && r < argc;
    let is_this = this && !construct && r == p.n_params + p.n_captures;
    (is_arg || is_this) && !p.ops.iter().any(|o| writes_reg(o, r as Reg))
}

/// Whether `op`, one the splice takes ([`remap`]), may write register `r`.
fn writes_reg(op: &Op, r: Reg) -> bool {
    match op {
        Op::SetProp { .. }
        | Op::SetPropStrict { .. }
        | Op::CellSet { .. }
        | Op::SetElem { .. }
        | Op::SetKey { .. }
        | Op::SetKeyStrict { .. }
        | Op::InitProp { .. }
        | Op::StoreGlobal { .. }
        | Op::RequireObjectCoercible { .. }
        | Op::CheckTdz { .. }
        | Op::Throw { .. }
        | Op::Return { .. }
        | Op::ThrowTypeError { .. }
        | Op::ThrowReferenceError { .. }
        | Op::Jump { .. }
        | Op::JumpIfFalse { .. }
        | Op::InlineLeave
        | Op::InitFields { .. }
        | Op::PrivateSet { .. }
        | Op::SuperSet { .. }
        | Op::SuperSetBase { .. } => false,
        Op::BindThis { this } => *this == r,
        Op::SuperCallArgs { dst, this, .. } => *dst == r || *this == r,
        Op::SuperCtor { dst, .. } | Op::DerivedResult { dst, .. } => *dst == r,
        Op::InlineGuard {
            dst, caps, n_caps, ..
        } => *dst == r || (*caps..caps.saturating_add(*n_caps)).contains(&r),
        Op::LoadConst { dst, .. }
        | Op::LoadGlobal { dst, .. }
        | Op::TypeofGlobal { dst, .. }
        | Op::NewObject { dst }
        | Op::NewBox { dst }
        | Op::NewString { dst, .. }
        | Op::NewArray { dst, .. }
        | Op::Add { dst, .. }
        | Op::Sub { dst, .. }
        | Op::Mul { dst, .. }
        | Op::Div { dst, .. }
        | Op::Mod { dst, .. }
        | Op::ValueBin { dst, .. }
        | Op::Compare { dst, .. }
        | Op::Lt { dst, .. }
        | Op::AddValue { dst, .. }
        | Op::StrictEq { dst, .. }
        | Op::Relational { dst, .. }
        | Op::TypeOf { dst, .. }
        | Op::BitNot { dst, .. }
        | Op::Neg { dst, .. }
        | Op::Not { dst, .. }
        | Op::Move { dst, .. }
        | Op::ToStr { dst, .. }
        | Op::ToStrLazy { dst, .. }
        | Op::ToNumeric { dst, .. }
        | Op::Step { dst, .. }
        | Op::ToKey { dst, .. }
        | Op::CellGet { dst, .. }
        | Op::ArrayLen { dst, .. }
        | Op::GetProp { dst, .. }
        | Op::GetElem { dst, .. }
        | Op::GetKey { dst, .. }
        | Op::Concat { dst, .. }
        | Op::NewArrayFrom { dst, .. }
        | Op::PlainPrims { dst, .. }
        | Op::MakeClosure { dst, .. }
        | Op::LoadFunc { dst, .. }
        | Op::NewObjectLit { dst, .. }
        | Op::HasProp { dst, .. }
        | Op::InstanceOf { dst, .. }
        | Op::GetMethod { dst, .. }
        | Op::CallMethod { dst, .. }
        | Op::CallValue { dst, .. }
        | Op::Construct { dst, .. }
        | Op::CallWithMethod { dst, .. }
        | Op::CallKey { dst, .. }
        | Op::PrivateGet { dst, .. }
        | Op::PrivateIn { dst, .. }
        | Op::SuperGet { dst, .. }
        | Op::LoadNewTarget { dst } => *dst == r,
        // (Not one the splice takes: assume the worst.)
        _ => true,
    }
}

/// `numeric::def_use`, exact for a constructor's own ops (which it takes as
/// using every register they name): `new.target`'s read and the steps of a
/// derived constructor (`derived_ok`).
fn def_use(op: &Op, defs: &mut Vec<Reg>, uses: &mut Vec<Reg>) {
    match op {
        Op::LoadNewTarget { dst } => {
            defs.clear();
            uses.clear();
            defs.push(*dst);
        }
        Op::SuperCtor { dst, f } => {
            defs.clear();
            uses.clear();
            uses.push(*f);
            if dst != f {
                defs.push(*dst);
            }
        }
        Op::DerivedResult { dst, src, this } => {
            defs.clear();
            uses.clear();
            uses.extend([*src, *this]);
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        // (`this` is read, to be checked unbound, then bound.)
        Op::SuperCallArgs {
            dst,
            ctor,
            new_target,
            args,
            this,
        } => {
            defs.clear();
            uses.clear();
            uses.extend([*ctor, *new_target, *this]);
            uses.extend(args.iter().copied());
            if !uses.contains(dst) {
                defs.push(*dst);
            }
        }
        _ => super::numeric::def_use(op, defs, uses),
    }
}

/// The callee registers an inlined site initializes as a call's register
/// window would be (its parameters, `this`, every other register
/// `undefined`; the captures are the guard's): those the spliced body may
/// read before it writes them, ascending (`construct`: as for [`width`]).
fn window_regs(p: &FnProto, construct: bool) -> Vec<usize> {
    let n = p.ops.len();
    let nr = p.n_regs;
    // Backward liveness over the spliced body: `live[j]`, the registers live
    // into callee op `j` (one pass when every branch goes forward; a loop's
    // back-edge takes more, until nothing changes).
    // (With no back-edge every successor comes later, so the one backward
    // pass is the fixpoint.)
    let mut live: Vec<Vec<bool>> = alloc::vec![alloc::vec![false; nr]; n + 1];
    let (mut defs, mut uses) = (Vec::new(), Vec::new());
    let mut out = alloc::vec![false; nr];
    let back = p.ops.iter().enumerate().any(
        |(j, o)| matches!(o, Op::Jump { target } | Op::JumpIfFalse { target, .. } if *target <= j),
    );
    let mut changed = true;
    while core::mem::take(&mut changed) {
        for j in (0..n).rev() {
            live_step(
                p,
                j,
                construct,
                &mut live,
                (&mut defs, &mut uses, &mut out),
                &mut changed,
            );
        }
        if !back {
            break;
        }
    }
    let caps = p.n_params..p.n_params + p.n_captures;
    (0..nr)
        .filter(|r| !caps.contains(r) && live[0][*r])
        .collect()
}

/// One step of [`window_regs`]' liveness: `live[j]` from its successors'
/// (`changed` set when it grows).
fn live_step(
    p: &FnProto,
    j: usize,
    construct: bool,
    live: &mut [Vec<bool>],
    (defs, uses, out): (&mut Vec<Reg>, &mut Vec<Reg>, &mut [bool]),
    changed: &mut bool,
) {
    let n = p.ops.len();
    {
        let op = &p.ops[j];
        let succ: [Option<usize>; 2] = match op {
            Op::Jump { target } => [Some(*target), None],
            Op::JumpIfFalse { target, .. } => [Some(j + 1), Some(*target)],
            Op::Return { .. }
            | Op::Throw { .. }
            | Op::ThrowTypeError { .. }
            | Op::ThrowReferenceError { .. } => [None, None],
            _ => [Some(j + 1), None],
        };
        out.fill(false);
        for s in succ.into_iter().flatten() {
            for (o, l) in out.iter_mut().zip(&live[s.min(n)]) {
                *o |= *l;
            }
        }
        if derived_tail(p, construct) && j + 1 == n {
            // (The move of `this`, which the guard writes.)
        } else if width(p, j, construct) > 0 {
            def_use(op, defs, uses);
            for &d in defs.iter() {
                if let Some(x) = out.get_mut(d as usize) {
                    *x = false;
                }
            }
            for &u in uses.iter() {
                if let Some(x) = out.get_mut(u as usize) {
                    *x = true;
                }
            }
        }
        if live[j] != *out {
            live[j].copy_from_slice(out);
            *changed = true;
        }
    }
}
