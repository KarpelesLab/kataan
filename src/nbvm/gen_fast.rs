//! The resumption of a suspended sync generator (`%GeneratorPrototype%`'s
//! `next` / `throw` / `return`), and its direct forms for the VM's own
//! callers.
//!
//! A generator object keeps its suspended frame in a hidden slot ([`VM_GEN`])
//! naming its frame cell (`crate::cell::VmFrame`: function, state, resume
//! point, register file, handler stack). A resume moves the register file
//! and handler stack out of the cell and runs the frame; a `yield` moves
//! them back and updates the rest in place, so a `yield` costs no
//! allocation beyond its iterator result.
//!
//! Called from the VM itself — `gen.next(v)` at a method-call site that
//! proved the method is the intrinsic (`native_call`), or a `for-of` step
//! whose `next` is the intrinsic — the resume runs in the caller's VM
//! context, without the host round trip (which would swap the whole realm
//! out and back), and a `for-of` step reads the yielded value without making
//! the result object at all: CreateIterResultObject's fresh object is not
//! observable there, its `done` and `value` being ordinary own data
//! properties. Either is what the host's call of the intrinsic does: the
//! same brand check, the same resume, and (without a host, or with several
//! realms) the ordinary path instead.

use super::{
    Ctx, FnProto, FrameExit, GEN_COMPLETED, GEN_EXECUTING, GEN_SUSPENDED_START,
    GEN_SUSPENDED_YIELD, Op, STACK_EXHAUSTED, VM_GEN, VmError, run_frame_at_ic, vm_error,
};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use alloc::vec::Vec;

/// What one resume of a generator ended in.
pub(super) enum GenOut {
    /// A `yield value`.
    Yield(NanBox),
    /// A `yield*` step handing the inner iterator's result object through.
    Delegated(NanBox),
    /// The generator completed (a `return`, or a `return(v)` resumption)
    /// with this value.
    Done(NanBox),
}

/// The generator states, as a frame cell holds them.
const S_START: u8 = GEN_SUSPENDED_START as u8;
const S_YIELD: u8 = GEN_SUSPENDED_YIELD as u8;
const S_EXECUTING: u8 = GEN_EXECUTING as u8;
const S_COMPLETED: u8 = GEN_COMPLETED as u8;

/// Whether a hot generator's register file stays at its compiled body's size
/// between resumptions (`KATAAN_JIT_GENKEEP`, default on): the registers past
/// the function's own — its inlined callees' sub-windows, which every inlined
/// call initializes itself before use, as a window's are — keep their last
/// values (rooted by the cell, so they stay valid) instead of being cut off at
/// each `yield` and refilled with `undefined` at each resumption. Every path
/// that hands the file to the interpreter cuts it back to the function's own.
#[cfg(all(feature = "jit", jit_native))]
fn keep_regs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GENKEEP").is_none_or(|v| v != "0"))
}

/// Whether a hot resumption writes its frame back at a `yield` through the
/// pointer its first borrow of the cell gave when no sweep ran meanwhile
/// (`KATAAN_JIT_GENPTR`, default on), rather than looking the cell up again.
#[cfg(all(feature = "jit", jit_native))]
fn reuse_frame_ptr() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GENPTR").is_none_or(|v| v != "0"))
}

/// Whether compiled code's `g.next(v)` method call (`site_call` from
/// `jit_helper_call_method`, whose register window is a GC root already)
/// skips publishing its caller's registers: it only counts as published
/// (`KATAAN_JIT_GENSITE`, default on).
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn jit_site_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GENSITE").is_none_or(|v| v != "0"))
}

/// Whether compiled code's call of a sync generator function whose prologue
/// is plain makes the generator directly ([`create`], `KATAAN_JIT_GENNEW`,
/// default on).
#[cfg(all(feature = "jit", jit_native))]
fn create_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GENNEW").is_none_or(|v| v != "0"))
}

/// The most ops a plain prologue ([`create`]) runs before its
/// `Op::GeneratorStart`.
#[cfg(all(feature = "jit", jit_native))]
const PLAIN_PROLOGUE_MAX: usize = 8;

/// The index of the `Op::GeneratorStart` that ends a plain prologue at the
/// start of `ops` (see [`create`]), if it is one.
#[cfg(all(feature = "jit", jit_native))]
fn plain_prologue(ops: &[Op]) -> Option<usize> {
    ops.iter()
        .take(PLAIN_PROLOGUE_MAX + 1)
        .position(|op| {
            !matches!(
                op,
                Op::BindThis { .. } | Op::LoadConst { .. } | Op::Move { .. }
            )
        })
        .filter(|&i| matches!(ops[i], Op::GeneratorStart { .. }))
}

/// `f(...args)` from compiled code (`Op::CallValue`, `this` undefined) when
/// `f` is a VM closure of a hot sync generator function whose prologue —
/// the ops before its `Op::GeneratorStart` — is plain: only `BindThis`,
/// `LoadConst` and `Move`, none of which runs code, allocates or can
/// throw (`BindThis` of the undefined `this` is the global `this` of the one
/// realm). The call's outcome is then exactly the general call's
/// (`call_with`: the register window filled from the arguments, captures and
/// `this`, the prologue interpreted, `make_generator` at its suspension):
/// the window is filled, the prologue's effects done here, and the
/// generator made, with nothing else of an activation. `None` (nothing done)
/// for anything else, including a call at the recursion limits (whose
/// `RangeError` the general path throws).
#[cfg(all(feature = "jit", jit_native))]
#[inline(never)]
pub(super) fn create(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    callee: NanBox,
    args: &[super::Reg],
) -> Option<Result<NanBox, VmError>> {
    if !create_on() || ctx.host.is_none() {
        return None;
    }
    let ch = Handle::from_raw(callee.as_handle()?);
    let (fid, n_caps) = ctx.realm.vm_function(ch).map(|(f, c)| (f, c.len()))?;
    let id = fid as usize;
    let proto = funcs.get(id)?;
    if !proto.is_generator
        || proto.tier.home() != ctx.realm.running_realm
        || proto.is_async
        || proto.class_ctor
        || proto.rest_from.is_some()
        || n_caps < proto.n_captures
    {
        return None;
    }
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
        || super::args_exhausted(ctx, args.len())
    {
        return None;
    }
    // Hot (already past the general path's tier-up), counted as it counts;
    // the prologue looked at once.
    let start = {
        let mut t = proto.tier.0.try_borrow_mut().ok()?;
        if t.calls < super::TIER_UP_THRESHOLD {
            return None;
        }
        if t.gen_plain == 0 {
            t.gen_plain = plain_prologue(&proto.ops)
                .and_then(|i| u32::try_from(i + 1).ok())
                .unwrap_or(u32::MAX);
        }
        if t.gen_plain == u32::MAX {
            return None;
        }
        t.calls = t.calls.saturating_add(1);
        // (A file kept at a compiled body's size, `keep_regs`, from the
        // start: its first resumption, natively too, need not resize it.)
        let n = match &t.jit {
            Some(Some(j)) if keep_regs() && j.is_generic() => j.n_regs().max(proto.n_regs),
            _ => proto.n_regs,
        };
        (t.gen_plain as usize - 1, n)
    };
    let (start, n) = start;
    let mut w: Vec<NanBox> = ctx.realm.vm_reg_pool.pop().unwrap_or_default();
    w.clear();
    w.resize(n, NanBox::undefined());
    for (i, &a) in args.iter().enumerate().take(proto.n_params) {
        if let (Some(slot), Some(&v)) = (w.get_mut(i), regs.get(a as usize)) {
            *slot = v;
        }
    }
    if let Some((_, caps)) = ctx.realm.vm_function(ch) {
        for (i, &c) in caps.iter().enumerate().take(proto.n_captures) {
            if let Some(slot) = w.get_mut(proto.n_params + i) {
                *slot = c;
            }
        }
    }
    // (The `this` slot, after the captures, holds `undefined`, as the
    // resize left it.)
    // (The callee is the running realm's (its home, checked above): its
    // global `this` value, a context's proxy in front of its global object
    // included.)
    let global_this = ctx.host.as_deref().map(|h| {
        if ctx.realm.in_created_realm {
            h.global_this_value()
        } else {
            h.global_this()
        }
    });
    for op in &proto.ops[..start] {
        match *op {
            Op::BindThis { this } => {
                if let (Some(slot), Some(g)) = (w.get_mut(this as usize), global_this)
                    && (slot.is_undefined() || slot.is_null())
                {
                    *slot = g;
                } else {
                    // (A `this` slot that is not the undefined one: the
                    // general path.)
                    recycle(ctx, w);
                    return None;
                }
            }
            Op::LoadConst { dst, value } => w[dst as usize] = value,
            Op::Move { dst, src } => w[dst as usize] = w[src as usize],
            // (Nothing else is in a plain prologue: see `start`.)
            _ => {}
        }
    }
    // The start keeps no dead register, as its op's arm leaves it
    // (`suspend_live`).
    if let Some(Op::GeneratorStart { dead }) = proto.ops.get(start) {
        dead.clear(&mut w, &proto.ops);
    }
    Some(super::make_generator(
        ctx,
        funcs,
        id,
        Some(callee),
        w,
        start + 1,
        Vec::new(),
    ))
}

/// The generator object `gh`'s frame cell, when it is a sync VM generator.
#[inline]
fn state_of(ctx: &mut Ctx, gh: Handle) -> Option<Handle> {
    ctx.realm.generator_frame(gh, VM_GEN, &mut ctx.gen_ic)
}

/// GeneratorResume / GeneratorResumeAbrupt of the VM generator `gh`: `mode`
/// 0 = `next(v)`, 1 = `throw(v)`, 2 = `return(v)`.
pub(super) fn resume(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    gh: Handle,
    mode: u8,
    v: NanBox,
) -> Result<GenOut, VmError> {
    let fh = state_of(ctx, gh).ok_or(VmError::NotAnObject)?;
    resume_state(ctx, funcs, fh, mode, v)
}

/// Marks the frame `fh` completed.
fn complete(ctx: &mut Ctx, fh: Handle) {
    if let Some(f) = ctx.realm.vm_frame_mut(fh) {
        f.state = S_COMPLETED;
    }
}

/// [`resume`] of the generator whose frame cell is `fh`.
fn resume_state(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    fh: Handle,
    mode: u8,
    v: NanBox,
) -> Result<GenOut, VmError> {
    let at = FrameAt::read(ctx, fh).ok_or(VmError::NotAnObject)?;
    let traced = enter_traced(ctx, fh, at.id, mode);
    let r = resume_state_at(ctx, funcs, fh, at, mode, v);
    leave_traced(ctx, traced);
    r
}

/// What [`enter_traced`] entered.
type Traced = (Option<(usize, u64)>, (usize, u64));

/// Enters the stack-trace records of a resumption by `mode` (0 `next`, 1
/// `throw`, 2 `return`) of the generator whose frame cell is `fh`: the
/// resuming built-in (`at g.next (<anonymous>)`, named by the cell's
/// function) and the activation of the generator's function `id`.
#[inline(always)]
fn enter_traced(ctx: &mut Ctx, fh: Handle, id: usize, mode: u8) -> Traced {
    let name = match mode {
        0 => super::stack_trace::NativeName::GenNext,
        1 => super::stack_trace::NativeName::GenThrow,
        _ => super::stack_trace::NativeName::GenReturn,
    };
    let native = ctx
        .realm
        .push_native_frame(name.code(), NanBox::handle(fh.to_raw()), false);
    let frame = ctx.realm.push_frame(
        u32::try_from(id).unwrap_or(u32::MAX),
        0,
        NanBox::undefined(),
        NanBox::undefined(),
    );
    (native, frame)
}

/// Leaves what [`enter_traced`] entered.
#[inline(always)]
fn leave_traced(ctx: &mut Ctx, (native, frame): Traced) {
    ctx.realm.pop_frame(native.unwrap_or(frame));
}

/// What a resumption reads of a generator's frame cell before it runs.
#[derive(Clone, Copy)]
struct FrameAt {
    id: usize,
    state: u8,
    pc: usize,
    dst: u16,
    has_handlers: bool,
}

impl FrameAt {
    #[inline]
    fn read(ctx: &Ctx, fh: Handle) -> Option<Self> {
        let f = ctx.realm.vm_frame(fh)?;
        Some(FrameAt {
            id: f.func as usize,
            state: f.state,
            pc: f.pc as usize,
            dst: f.dst,
            has_handlers: !f.handlers.is_empty(),
        })
    }
}

/// [`resume_state`] with the frame cell `fh`'s fields already read (`at`).
fn resume_state_at(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    fh: Handle,
    at: FrameAt,
    mode: u8,
    v: NanBox,
) -> Result<GenOut, VmError> {
    let FrameAt {
        id,
        state,
        pc,
        dst,
        has_handlers,
    } = at;
    if state == S_EXECUTING {
        let e = vm_error(ctx, "TypeError", "Generator is already running");
        return Err(VmError::Thrown(e));
    }
    #[cfg(all(feature = "jit", jit_native))]
    if mode == 0
        && let Some(r) = hot_next(ctx, funcs, fh, id, state, pc, dst, v)
    {
        return r;
    }
    if mode == 0
        && state == S_YIELD
        && ctx.gen_site_memo.pending.is_none()
        && let Some(r) = delegate_chain(ctx, funcs, fh, v)
    {
        return r;
    }
    let proto = funcs.get(id);
    // Suspended inside a `yield*` (the delegation step) or at a capturing
    // `YieldResume`: every resumption kind lands in registers.
    let delegate = (state == S_YIELD).then_some(proto).flatten().and_then(|p| {
        if let Some(Op::YieldDelegate { dst, mode, .. }) = p.ops.get(pc) {
            return Some((*dst, *mode));
        }
        match pc.checked_sub(1).and_then(|i| p.ops.get(i)) {
            Some(Op::YieldResume { dst, mode, .. }) => Some((*dst, *mode)),
            _ => None,
        }
    });
    // A `return(v)` at a `yield` inside a try / for-of / destructuring region
    // must run that region's cleanup (iterator closes) — the interpreter's.
    if delegate.is_none() && mode == 2 && state == S_YIELD && has_handlers {
        return Err(VmError::Unsupported);
    }
    if delegate.is_none() && (state == S_COMPLETED || (state == S_START && mode != 0) || mode == 2)
    {
        complete(ctx, fh);
        return match mode {
            1 => Err(VmError::Thrown(v)),
            2 => Ok(GenOut::Done(v)),
            _ => Ok(GenOut::Done(NanBox::undefined())),
        };
    }
    let Some(proto) = proto else {
        return Err(VmError::Unsupported);
    };
    // The register file and handler stack move out of the frame for the run
    // (and back in at the next `yield`); a completed generator's stay empty.
    let (mut regs, handlers) = match ctx.realm.vm_frame_mut(fh) {
        Some(f) => {
            f.state = S_EXECUTING;
            (
                core::mem::take(&mut f.regs),
                core::mem::take(&mut f.handlers),
            )
        }
        None => return Err(VmError::NotAnObject),
    };
    // (A file a compiled run left at its body's size: the function's own.)
    regs.truncate(proto.n_regs);
    let inject = if let Some((ddst, dmode)) = delegate {
        regs[ddst as usize] = v;
        regs[dmode as usize] = NanBox::number(f64::from(mode));
        None
    } else {
        if mode == 0
            && state == S_YIELD
            && let Some(slot) = regs.get_mut(dst as usize)
        {
            *slot = v;
        }
        (mode == 1).then_some(v)
    };
    // The body's inline caches persist across resumptions, as they do across
    // calls (see `TierState`): taken out for the run (a nested resume of
    // the same function runs cold) and put back after it.
    let body = proto.ops.as_ptr() as usize;
    #[cfg(all(feature = "jit", jit_native))]
    let (mut hot, mut resumes) = (false, 0);
    let mut ic = match proto.tier.0.try_borrow_mut() {
        Ok(mut t) => {
            #[cfg(all(feature = "jit", jit_native))]
            {
                t.resumes = t.resumes.saturating_add(1);
                resumes = t.resumes;
                hot = inject.is_none()
                    && !matches!(t.jit, Some(None))
                    && super::jit_tier::resume_is_hot(t.resumes);
            }
            if t.ic_body == body {
                core::mem::take(&mut t.ic)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    // A hot generator's body resumes in native code (see
    // `jit_tier::resume_generator`), on the same register file.
    #[cfg(all(feature = "jit", jit_native))]
    let compiled = if hot {
        super::jit_tier::resume_generator(ctx, funcs, id, &mut regs, pc, &handlers, &ic, resumes)
    } else {
        None
    };
    #[cfg(not(all(feature = "jit", jit_native)))]
    let compiled = None;
    let r = match compiled {
        Some(r) => r,
        None => run_frame_at_ic(
            ctx, funcs, &proto.ops, &mut regs, pc, handlers, inject, &mut ic,
        ),
    };
    if let Ok(mut t) = proto.tier.0.try_borrow_mut() {
        t.ic = ic;
        t.ic_body = body;
    }
    finish(ctx, proto, fh, regs, r)
}

/// The end of a resumption that ran: the frame's new state (and, at a
/// `yield`, its register file and handlers back in it) and the outcome.
fn finish(
    ctx: &mut Ctx,
    proto: &FnProto,
    fh: Handle,
    regs: Vec<NanBox>,
    r: Result<FrameExit, VmError>,
) -> Result<GenOut, VmError> {
    match r {
        Ok(FrameExit::Yield {
            value,
            pc,
            handlers,
            dst,
        }) => {
            if let Some(f) = ctx.realm.vm_frame_mut(fh) {
                f.regs = regs;
                f.handlers = handlers;
                f.pc = pc as u32;
                f.dst = dst;
                f.state = S_YIELD;
            }
            ctx.realm.vm_frame_stored(fh);
            // A `yield*` step hands the inner result object through as is.
            Ok(suspended_out(ctx, proto, pc, value))
        }
        Ok(FrameExit::Return(ret)) => {
            complete(ctx, fh);
            recycle(ctx, regs);
            Ok(GenOut::Done(ret.unwrap_or(NanBox::undefined())))
        }
        Ok(FrameExit::Tail { .. }) => {
            complete(ctx, fh);
            Err(VmError::Unsupported)
        }
        Err(err) => {
            complete(ctx, fh);
            recycle(ctx, regs);
            Err(err)
        }
    }
}

/// What a generator suspended at `pc` with `value` hands its resumer: a
/// plain `yield`'s value, or a `yield*` step's — the inner result object,
/// handed through as is, unless the step passed the value of an inner VM
/// generator's plain `yield` up unwrapped ([`SiteMemo::fresh`]): the fresh
/// `{ value, done: false }` that `next` call stood for, whose `done` read
/// ran no code, is made (if at all) by whoever finally needs it.
#[inline]
fn suspended_out(ctx: &mut Ctx, proto: &FnProto, pc: usize, value: NanBox) -> GenOut {
    if !matches!(proto.ops.get(pc), Some(Op::YieldDelegate { .. })) {
        return GenOut::Yield(value);
    }
    if ctx.gen_site_memo.fresh.take() == Some(value.to_bits()) {
        GenOut::Yield(value)
    } else {
        GenOut::Delegated(value)
    }
}

/// A `next(v)` resumption of a generator whose function's compiled body is
/// hot, straight into that body: the general path's decisions (see
/// [`resume_state`]) for the common states — suspended at its start, or at a
/// plain or capturing `yield` (not inside a `yield*` step) — without its
/// per-resumption bookkeeping (the inline caches stay with the function:
/// compiled code does not use them). `None` (nothing done) for anything
/// else, including a resumption due to recompile or exit-stress the body,
/// which the general path makes.
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
#[inline]
fn hot_next(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    fh: Handle,
    id: usize,
    state: u8,
    pc: usize,
    dst: u16,
    v: NanBox,
) -> Option<Result<GenOut, VmError>> {
    let proto = funcs.get(id)?;
    // Where the sent value lands: a capturing `YieldResume`'s `dst` (and
    // its `mode` register, 0 = next), or the frame's `dst`.
    let land = match state {
        S_START => None,
        S_YIELD => {
            if matches!(proto.ops.get(pc), Some(Op::YieldDelegate { .. })) {
                return None;
            }
            match pc.checked_sub(1).and_then(|i| proto.ops.get(i)) {
                Some(Op::YieldResume { dst, mode, .. }) => Some((*dst, Some(*mode))),
                _ => Some((dst, None)),
            }
        }
        _ => return None,
    };
    let jit = {
        let mut t = proto.tier.0.try_borrow_mut().ok()?;
        let n = t.resumes.saturating_add(1);
        if !super::jit_tier::resume_is_hot(n) || super::jit_tier::resume_may_recompile(n) {
            return None;
        }
        // (`run_generator_body` refuses a body without an entry at `pc`.)
        let j = match &t.jit {
            Some(Some(j)) if j.is_generic() => alloc::rc::Rc::clone(j),
            _ => return None,
        };
        t.resumes = n;
        j
    };
    Some(run_in_cell(ctx, funcs, proto, &jit, fh, pc, land, v))
}

/// Where a `next(v)` resumption's sent value lands: a capturing
/// `YieldResume`'s `dst` and its `mode` register (set to 0 = next), or the
/// frame's `dst`; `None` at the generator's start.
#[cfg(all(feature = "jit", jit_native))]
type Land = Option<(u16, Option<u16>)>;

/// The run of a hot generator's compiled body for a `next(v)` resumption
/// ([`hot_next`], [`site_next_hot`]), its register file left in the frame
/// cell `fh`: sized there to the body's register count (the registers past
/// the function's own, its inlined callees', start undefined, as on a
/// window), the sent value landed (`land`), and run in place. While it runs
/// the cell is on `Realm::vm_gen_running`, which roots the registers and
/// keeps the cell remembered; a resumption of the running generator throws
/// before touching them. At a `yield` they stay there (truncated back to
/// the function's own); any other end moves them out for [`finish`] (or,
/// for a body that refuses to run, the interpreter).
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn run_in_cell(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    proto: &FnProto,
    jit: &crate::jit::JitProto,
    fh: Handle,
    pc: usize,
    land: Land,
    v: NanBox,
) -> Result<GenOut, VmError> {
    use super::jit_tier::GenRun;
    let own = proto.n_regs;
    let n = jit.n_regs().max(own);
    let keep = keep_regs();
    let epoch = ctx.realm.heap_epoch();
    let (fp, ptr, len, mut handlers) = match ctx.realm.vm_frame_mut(fh) {
        Some(f) if f.regs.len() == own || (keep && f.regs.len() == n) => {
            f.state = S_EXECUTING;
            // (A file kept at the body's size since the last run — see
            // `keep_regs` — is not refilled.)
            if f.regs.len() != n {
                f.regs.resize(n, NanBox::undefined());
            }
            match land {
                Some((d, Some(m))) => {
                    f.regs[d as usize] = v;
                    f.regs[m as usize] = NanBox::number(0.0);
                }
                Some((d, None)) => {
                    if let Some(slot) = f.regs.get_mut(d as usize) {
                        *slot = v;
                    }
                }
                None => {}
            }
            let (ptr, len) = (f.regs.as_mut_ptr(), f.regs.len());
            let hs = core::mem::take(&mut f.handlers);
            (f as *mut crate::cell::VmFrame, ptr, len, hs)
        }
        Some(_) => return run_on_window(ctx, funcs, proto, jit, fh, pc, land, v),
        None => return Err(VmError::NotAnObject),
    };
    ctx.realm.vm_gen_running.push(fh);
    // SAFETY: the buffer belongs to the frame cell's register file, which
    // nothing resizes, moves or frees while the generator runs (the cell is
    // reachable from the generator its resumer published; a resumption of a
    // running generator throws before touching it; a collection only reads
    // it).
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(ptr, len) };
    let run =
        super::jit_tier::run_generator_body_in_place(ctx, funcs, jit, regs, pc, &mut handlers);
    ctx.realm.vm_gen_running.pop();
    if let GenRun::Yield { value, pc, dst } = run {
        // With no sweep since the borrow above, the cell is where it was and
        // still remembered (or young): its frame is written through the
        // pointer that borrow gave, with no second barrier.
        let f = if ctx.realm.heap_epoch() == epoch && reuse_frame_ptr() {
            // SAFETY: the frame cell is live (rooted by its generator, which
            // the resumer holds) and unswept since `fp` was taken; its boxed
            // frame does not move; nothing else borrows it here.
            #[allow(unsafe_code)]
            Some(unsafe { &mut *fp })
        } else {
            ctx.realm.vm_frame_mut(fh)
        };
        if let Some(f) = f {
            if !keep {
                f.regs.truncate(own);
            }
            f.handlers = handlers;
            f.pc = pc as u32;
            f.dst = dst;
            f.state = S_YIELD;
        }
        ctx.realm.vm_frame_stored(fh);
        // A `yield*` step hands the inner result object through as is.
        return Ok(suspended_out(ctx, proto, pc, value));
    }
    cell_exit(ctx, funcs, proto, fh, pc, handlers, run)
}

/// The end of an in-place run ([`run_in_cell`], [`lean_next`]) other than a
/// `yield`: the register file moved out of the cell (cut back to the
/// function's own) for [`finish`] — after the interpreter's run from `pc`
/// for a body that refused to run.
#[cfg(all(feature = "jit", jit_native))]
#[cold]
#[inline(never)]
fn cell_exit(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    proto: &FnProto,
    fh: Handle,
    pc: usize,
    handlers: Vec<(usize, super::Reg)>,
    run: super::jit_tier::GenRun,
) -> Result<GenOut, VmError> {
    use super::jit_tier::GenRun;
    let mut regs = match ctx.realm.vm_frame_mut(fh) {
        Some(f) => core::mem::take(&mut f.regs),
        None => return Err(VmError::NotAnObject),
    };
    regs.truncate(proto.n_regs);
    let r = match run {
        GenRun::Exit(r) => r,
        // (A body that refuses to run — no entry at `pc` — is interpreted,
        // cold.)
        _ => run_frame_at_ic(
            ctx,
            funcs,
            &proto.ops,
            &mut regs,
            pc,
            handlers,
            None,
            &mut Vec::new(),
        ),
    };
    finish(ctx, proto, fh, regs, r)
}

/// What [`lean_next`] did.
#[cfg(all(feature = "jit", jit_native))]
enum Lean {
    /// Nothing: the generator is not one it resumes (the general path does).
    Untaken,
    /// The body yielded this value (a plain `yield`).
    Yield(NanBox),
    /// Any other outcome of the resumption.
    Other(Result<GenOut, VmError>),
}

/// Whether compiled code's `g.next(v)` resumes a hot generator through
/// [`lean_next`] (`KATAAN_JIT_GENLEAN`, default on).
#[cfg(all(feature = "jit", jit_native))]
fn lean_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_GENLEAN").is_none_or(|v| v != "0"))
}

/// [`site_next_hot`] + [`run_in_cell`] in one pass over the frame cell `fh`,
/// for a caller whose registers are rooted already (compiled code's): the
/// cell borrowed once (through the generational barrier) for every read and
/// write before the run, and written back through that borrow at a `yield`
/// when no sweep ran meanwhile; the same decisions otherwise — `Untaken`
/// (nothing done) for a generator not suspended at its start or at a plain
/// or capturing `yield`, one past the recursion limits, a body not compiled
/// or not hot, a resumption that may recompile it, or a register file of
/// another size.
#[cfg(all(feature = "jit", jit_native))]
#[inline(always)]
fn lean_next(ctx: &mut Ctx, funcs: &[FnProto], fh: Handle, v: NanBox) -> Lean {
    use super::jit_tier::GenRun;
    let epoch = ctx.realm.heap_epoch();
    let Some(f) = ctx.realm.vm_frame_mut(fh) else {
        return Lean::Untaken;
    };
    let fp: *mut crate::cell::VmFrame = f;
    let (id, state, pc, fdst, len) = (f.func as usize, f.state, f.pc as usize, f.dst, f.regs.len());
    let Some(proto) = funcs.get(id) else {
        return Lean::Untaken;
    };
    // Where the sent value lands (as `hot_next`).
    let land = match state {
        S_START => None,
        S_YIELD => {
            if matches!(proto.ops.get(pc), Some(Op::YieldDelegate { .. })) {
                return Lean::Untaken;
            }
            match pc.checked_sub(1).and_then(|i| proto.ops.get(i)) {
                Some(Op::YieldResume { dst, mode, .. }) => Some((*dst, Some(*mode))),
                _ => Some((fdst, None)),
            }
        }
        _ => return Lean::Untaken,
    };
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
    {
        return Lean::Untaken;
    }
    let own = proto.n_regs;
    let keep = keep_regs();
    let jit = {
        let Ok(mut t) = proto.tier.0.try_borrow_mut() else {
            return Lean::Untaken;
        };
        let n = t.resumes.saturating_add(1);
        if !super::jit_tier::resume_is_hot(n) || super::jit_tier::resume_may_recompile(n) {
            return Lean::Untaken;
        }
        let j = match &t.jit {
            Some(Some(j)) if j.is_generic() => alloc::rc::Rc::clone(j),
            _ => return Lean::Untaken,
        };
        let nr = j.n_regs().max(own);
        if len != own && !(keep && len == nr) {
            return Lean::Untaken;
        }
        t.resumes = n;
        j
    };
    let n = jit.n_regs().max(own);
    // SAFETY: `fp` is the frame cell's frame, borrowed just above; nothing
    // else borrowed the realm since.
    #[allow(unsafe_code)]
    let f = unsafe { &mut *fp };
    f.state = S_EXECUTING;
    if len != n {
        f.regs.resize(n, NanBox::undefined());
    }
    match land {
        Some((d, Some(m))) => {
            f.regs[d as usize] = v;
            f.regs[m as usize] = NanBox::number(0.0);
        }
        Some((d, None)) => {
            if let Some(slot) = f.regs.get_mut(d as usize) {
                *slot = v;
            }
        }
        None => {}
    }
    let (ptr, rlen) = (f.regs.as_mut_ptr(), f.regs.len());
    let mut handlers = core::mem::take(&mut f.handlers);
    // (The caller's registers — the generator, the sent value — are rooted:
    // it only counts as published.)
    ctx.frames_published += 1;
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    ctx.realm.vm_gen_running.push(fh);
    // SAFETY: as `run_in_cell`.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(ptr, rlen) };
    let traced = enter_traced(ctx, fh, id, 0);
    let run =
        super::jit_tier::run_generator_body_in_place(ctx, funcs, &jit, regs, pc, &mut handlers);
    leave_traced(ctx, traced);
    ctx.realm.vm_gen_running.pop();
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    ctx.frames_published -= 1;
    if let GenRun::Yield { value, pc, dst } = run {
        let f = if ctx.realm.heap_epoch() == epoch && reuse_frame_ptr() {
            // SAFETY: as `run_in_cell`'s.
            #[allow(unsafe_code)]
            Some(unsafe { &mut *fp })
        } else {
            ctx.realm.vm_frame_mut(fh)
        };
        if let Some(f) = f {
            if !keep {
                f.regs.truncate(own);
            }
            f.handlers = handlers;
            f.pc = pc as u32;
            f.dst = dst;
            f.state = S_YIELD;
        }
        ctx.realm.vm_frame_stored(fh);
        // A `yield*` step hands the inner result object through as is.
        return match suspended_out(ctx, proto, pc, value) {
            GenOut::Yield(value) => Lean::Yield(value),
            out => Lean::Other(Ok(out)),
        };
    }
    Lean::Other(cell_exit(ctx, funcs, proto, fh, pc, handlers, run))
}

/// Compiled code's `g.next(v)` (`jit_tier::jit_helper_gen_call`): the
/// iterator result, or `None` (nothing done) for the site's ordinary call.
/// [`site_call`] for mode 0, a hot generator resumed by [`lean_next`] when
/// the caller's registers (`rooted`) are a GC root already.
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
pub(super) fn jit_next(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    method: u64,
    v: NanBox,
    rooted: bool,
    reuse: Option<&mut u64>,
) -> Option<Result<NanBox, VmError>> {
    if !(rooted && lean_on()) {
        return site_call(ctx, funcs, regs, recv, "next", 0, method, v, rooted);
    }
    if !own_builtin(ctx, NanBox::from_bits(method)) {
        return None;
    }
    let gh = Handle::from_raw(recv.as_handle()?);
    let fh = site_frame(ctx, gh, "next", 0, method).filter(|&fh| home_ok(ctx, funcs, fh))?;
    match lean_next(ctx, funcs, fh, v) {
        Lean::Yield(value) => Some(Ok(yield_result(ctx, value, reuse))),
        Lean::Other(r) => Some(r.map(|o| result_object(ctx, o))),
        Lean::Untaken => site_resume(ctx, funcs, regs, recv, fh, 0, v, rooted),
    }
}

/// The iterator result of a plain `yield value` at a compiled `g.next(v)`
/// site: with `reuse` (a site whose results never escape) its one result
/// object while it lives, else a fresh one.
#[cfg(all(feature = "jit", jit_native))]
#[inline]
pub(super) fn yield_result(ctx: &mut Ctx, value: NanBox, reuse: Option<&mut u64>) -> NanBox {
    match reuse {
        // (A site whose results never escape: its one result object,
        // while it lives.)
        Some(slot) => {
            let held = NanBox::from_bits(*slot);
            match held.as_handle() {
                Some(h)
                    if ctx
                        .realm
                        .reuse_iter_result(Handle::from_raw(h), value, false) =>
                {
                    held
                }
                _ => {
                    let r = NanBox::handle(ctx.realm.new_iter_result(value, false).to_raw());
                    *slot = r.to_bits();
                    r
                }
            }
        }
        None => NanBox::handle(ctx.realm.new_iter_result(value, false).to_raw()),
    }
}

/// Whether compiled `g.next(v)` sites resume compiled generator bodies
/// natively (`crate::jit::gen_native`): enabled, the register files kept at
/// the body's size ([`keep_regs`], which the native sequence relies on),
/// the lean path on and the tier's settings allowing it.
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn native_resume_on() -> bool {
    crate::jit::gen_native::enabled()
        && keep_regs()
        && lean_on()
        && reuse_frame_ptr()
        && super::jit_tier::gen_native_allowed()
}

/// After the lean path resumed the generator `recv` at a compiled
/// `g.next(v)` site (it suspended at a `yield` again), records in the site's
/// memo `memo` what a native resumption of its function's generators there
/// relies on (see `crate::jit::gen_native`), when the way serving its layout
/// and prototype wants a refill (its proof is of an older epoch, or its
/// countdown ran out) and all of it holds: the `[[Get]]` of `next` from its
/// prototype proved by the site memo ([`site_frame`]'s) at the current
/// epoch, still finding the intrinsic `method`; the frame at a resumption pc
/// its compiled body has a stub for, its register file at the body's size,
/// no handler on its stack. A frame that fails those is not resumed
/// natively for the next [`RUNS`](crate::jit::gen_native::RUNS) slow
/// resumptions of the way (it is recorded with no epoch: the sequence
/// declines it at once, and this path counts down before it tries again).
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn native_fill(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    recv: NanBox,
    method: u64,
    memo: &mut crate::jit::GenMemo,
) {
    let Some(gh) = recv.as_handle().map(Handle::from_raw) else {
        return;
    };
    let Some((proto, fh)) = ctx
        .realm
        .generator_proto_and_frame(gh, VM_GEN, &mut ctx.gen_ic)
    else {
        return;
    };
    let Some(shape) = ctx
        .realm
        .jit_object(gh)
        .and_then(|o| o.shaped_shape())
        .map(crate::jit::shape_word)
    else {
        return;
    };
    let epoch = crate::object::proto_epoch();
    if memo.serving(shape, proto.to_raw(), epoch) {
        return;
    }
    let Some(at) = ctx
        .gen_site_memo
        .entries
        .iter()
        .flatten()
        .find(|e| e.proto == proto.to_raw() && e.mode == 0 && e.stamp == epoch)
        .map(|e| (e.at.0, alloc::rc::Rc::clone(&e.at.1), e.at.2))
    else {
        return;
    };
    let Some(value) = ctx
        .realm
        .jit_object(Handle::from_raw(at.0))
        .filter(|o| {
            o.shaped_shape()
                .is_some_and(|s| alloc::rc::Rc::ptr_eq(s, &at.1))
        })
        .and_then(|o| o.jit_slot_ptr(at.2))
    else {
        return;
    };
    // SAFETY: the slot of a live object, just found.
    #[allow(unsafe_code)]
    if unsafe { *value }.to_bits() != method {
        return;
    }
    let way = match native_way(ctx, funcs, fh) {
        // (A frame not suspended at a plain `yield` — one that completed, or
        // whose register file is not at the body's size yet — says nothing
        // of the next ones.)
        Err(false) => return,
        r => r.ok(),
    };
    let way = way.map(|(func, code, n_regs, tab, tab_len)| crate::jit::GenWay {
        shape,
        proto: proto.to_raw(),
        stamp: epoch,
        value: value as u64,
        method,
        func,
        code,
        n_regs,
        tab,
        tab_len,
        countdown: crate::jit::gen_native::RUNS,
    });
    if let Some(s) = ctx.realm.iter_result_shape_word() {
        memo.iter_shape = s;
    }
    memo.fill(way.unwrap_or(crate::jit::GenWay {
        shape,
        proto: proto.to_raw(),
        stamp: crate::jit::GenWay::NO_STAMP,
        countdown: crate::jit::gen_native::RUNS,
        ..crate::jit::GenWay::EMPTY
    }));
}

/// [`native_fill`]'s frame checks, for the frame cell `fh`: its function
/// id, its compiled body's code address, the register-file size, and the
/// body's resumption stub table (address and length), when the frame is
/// suspended at a `yield` with no handler, at a pc the table has a stub
/// for, its register file at the body's size. `Err(true)` when the frame's
/// suspension is one the sequence declines (a handler on its stack, a pc
/// without a stub, a body not generic), `Err(false)` for anything else.
#[cfg(all(feature = "jit", jit_native))]
fn native_way(ctx: &Ctx, funcs: &[FnProto], fh: Handle) -> Result<(u64, u64, u64, u64, u64), bool> {
    let f = ctx.realm.vm_frame(fh).ok_or(false)?;
    let (id, pc, len) = (f.func as usize, f.pc as usize, f.regs.len());
    if f.state != S_YIELD {
        return Err(false);
    }
    if !f.handlers.is_empty() {
        return Err(true);
    }
    let p = funcs.get(id).ok_or(false)?;
    let Some(Some(j)) = p.tier.jit() else {
        return Err(false);
    };
    let n = j.n_regs().max(p.n_regs);
    let (tab, tab_len) = j.gen_resume_table();
    if len != n {
        return Err(false);
    }
    if !j.is_generic() || (pc as u64) >= tab_len {
        return Err(true);
    }
    // (The stub of the pc it is suspended at, a `yield`'s: the next
    // resumption's.)
    // SAFETY: `tab` is the live body's table of `tab_len` entries.
    #[allow(unsafe_code)]
    let e = unsafe { *(tab as *const u32).add(pc) };
    if e == 0 || e & crate::jit::gen_native::START_STUB != 0 {
        return Err(true);
    }
    Ok((id as u64, j.code_ptr() as u64, n as u64, tab, tab_len))
}

/// The end of a native resumption (`crate::jit::gen_native`) that the
/// sequence does not record itself, from the body's raw outcome `raw` with
/// the frame cell `fh` still executing and the body's handler segment open
/// over the caller's base `outer_base` — exactly [`lean_next`]'s ending of
/// the same run (whose bookkeeping before it, the running list, the depth
/// and the rooted file, the sequence has undone already): the iterator
/// result.
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn native_finish(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    fh: Handle,
    raw: u64,
    outer_base: usize,
    reuse: Option<&mut u64>,
) -> Result<NanBox, VmError> {
    use super::jit_tier::GenRun;
    // The body returned (fell off its end or ran a `return`): the generator
    // completes with that value — `cell_exit` + `finish`'s outcome for it,
    // in one borrow of the cell.
    let ret = NanBox::from_bits(raw);
    if raw != NanBox::jit_exit_bits() && !ret.is_jit_throw_sentinel() {
        super::jit_tier::native_close_segment(ctx, outer_base);
        let value = if raw == NanBox::jit_falloff_bits() {
            NanBox::undefined()
        } else {
            ret
        };
        let regs = match ctx.realm.vm_frame_mut(fh) {
            Some(f) => {
                f.state = S_COMPLETED;
                core::mem::take(&mut f.regs)
            }
            None => return Err(VmError::NotAnObject),
        };
        recycle(ctx, regs);
        return Ok(NanBox::handle(
            ctx.realm.new_iter_result(value, true).to_raw(),
        ));
    }
    let (run, handlers) = super::jit_tier::native_run_outcome(ctx, raw, outer_base);
    let Some(id) = ctx.realm.vm_frame(fh).map(|f| f.func as usize) else {
        return Err(VmError::NotAnObject);
    };
    let Some(proto) = funcs.get(id) else {
        return Err(VmError::NotAnObject);
    };
    if let GenRun::Yield { value, pc, dst } = run {
        if let Some(f) = ctx.realm.vm_frame_mut(fh) {
            f.handlers = handlers;
            f.pc = pc as u32;
            f.dst = dst;
            f.state = S_YIELD;
        }
        ctx.realm.vm_frame_stored(fh);
        // A `yield*` step hands the inner result object through as is.
        return Ok(match suspended_out(ctx, proto, pc, value) {
            GenOut::Delegated(r) => r,
            _ => yield_result(ctx, value, reuse),
        });
    }
    cell_exit(ctx, funcs, proto, fh, 0, handlers, run).map(|o| result_object(ctx, o))
}

/// [`run_in_cell`] for a register file not of the function's own size:
/// moved out of the cell and run on a window of the register stack.
#[cfg(all(feature = "jit", jit_native))]
#[allow(clippy::too_many_arguments)]
#[cold]
fn run_on_window(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    proto: &FnProto,
    jit: &crate::jit::JitProto,
    fh: Handle,
    pc: usize,
    land: Land,
    v: NanBox,
) -> Result<GenOut, VmError> {
    use super::jit_tier::GenRun;
    let (mut regs, mut handlers) = match ctx.realm.vm_frame_mut(fh) {
        Some(f) => {
            f.state = S_EXECUTING;
            (
                core::mem::take(&mut f.regs),
                core::mem::take(&mut f.handlers),
            )
        }
        None => return Err(VmError::NotAnObject),
    };
    match land {
        Some((d, Some(m))) => {
            regs[d as usize] = v;
            regs[m as usize] = NanBox::number(0.0);
        }
        Some((d, None)) => {
            if let Some(slot) = regs.get_mut(d as usize) {
                *slot = v;
            }
        }
        None => {}
    }
    let r = match super::jit_tier::run_generator_body(ctx, funcs, jit, &mut regs, pc, &mut handlers)
    {
        GenRun::Yield { value, pc, dst } => {
            if let Some(f) = ctx.realm.vm_frame_mut(fh) {
                f.regs = regs;
                f.handlers = handlers;
                f.pc = pc as u32;
                f.dst = dst;
                f.state = S_YIELD;
            }
            ctx.realm.vm_frame_stored(fh);
            return Ok(suspended_out(ctx, proto, pc, value));
        }
        GenRun::Exit(r) => r,
        GenRun::Refused => run_frame_at_ic(
            ctx,
            funcs,
            &proto.ops,
            &mut regs,
            pc,
            handlers,
            None,
            &mut Vec::new(),
        ),
    };
    finish(ctx, proto, fh, regs, r)
}

/// The compiled tier's `for-of` step (`jit_tier::jit_helper_iter_next`)
/// over a sync VM generator whose `next` is the intrinsic and whose body
/// runs compiled: [`for_of_step`]'s outcome, written to the loop's `done`
/// register as `vm_iter_step` writes it, with the checks and the resume
/// folded into one pass. `None` (nothing done) for anything else, which
/// takes the general step.
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn jit_for_of_step(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &mut [NanBox],
    done: super::Reg,
    iter: super::Reg,
    next: super::Reg,
) -> Option<Result<Option<NanBox>, VmError>> {
    let gh = Handle::from_raw(regs[iter as usize].as_handle()?);
    let nx = Handle::from_raw(regs[next as usize].as_handle()?);
    if regs[done as usize].as_boolean() == Some(true)
        || ctx.host.is_none()
        || !ctx.realm.is_running_realm_fn(nx)
        || ctx.realm.native_at(nx) != Some(crate::nbexec::N_GEN_NEXT)
    {
        return None;
    }
    let fh = state_of(ctx, gh).filter(|&fh| home_ok(ctx, funcs, fh))?;
    // (A compiled caller's window is a GC root: the lean resumption.)
    if super::jit_tier::window_rooted(ctx) && lean_on() {
        let out = match lean_next(ctx, funcs, fh, NanBox::undefined()) {
            Lean::Yield(v) => {
                regs[done as usize] = NanBox::boolean(false);
                return Some(Ok(Some(v)));
            }
            Lean::Other(r) => Some(r),
            Lean::Untaken => None,
        };
        if let Some(r) = out {
            return Some(for_of_outcome(ctx, regs, done, r));
        }
    }
    let (id, state, pc, dst) = {
        let f = ctx.realm.vm_frame(fh)?;
        (f.func as usize, f.state, f.pc as usize, f.dst)
    };
    // (Past the recursion limits, the general step throws.)
    if id >= funcs.len()
        || ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
    {
        return None;
    }
    let mark = publish(ctx, regs, regs[iter as usize], NanBox::undefined());
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    let traced = enter_traced(ctx, fh, id, 0);
    let r = hot_next(ctx, funcs, fh, id, state, pc, dst, NanBox::undefined());
    leave_traced(ctx, traced);
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    unpublish(ctx, mark);
    Some(for_of_outcome(ctx, regs, done, r?))
}

/// [`jit_for_of_step`]'s outcome of a resumption that ran: the step's value
/// (`None` once done), with the loop's `done` register written.
#[cfg(all(feature = "jit", jit_native))]
fn for_of_outcome(
    ctx: &mut Ctx,
    regs: &mut [NanBox],
    done: super::Reg,
    r: Result<GenOut, VmError>,
) -> Result<Option<NanBox>, VmError> {
    let out = match r {
        Ok(o) => o,
        Err(e) => {
            regs[done as usize] = NanBox::boolean(true);
            return Err(e);
        }
    };
    let step = match out {
        GenOut::Yield(v) => Ok(Some(v)),
        GenOut::Done(_) => Ok(None),
        GenOut::Delegated(r) => (|| {
            let d = super::get_str_plain(ctx, r, "done")?;
            if ctx.realm.truthy(d) {
                return Ok(None);
            }
            super::get_str_plain(ctx, r, "value").map(Some)
        })(),
    };
    regs[done as usize] = NanBox::boolean(!matches!(step, Ok(Some(_))));
    step
}

/// `GetIterator(g)` for a sync VM generator `g` of `funcs` when it runs no
/// code: `g[@@iterator]` is a data property (own or inherited, no accessor
/// or proxy on the way) holding `%IteratorPrototype%[@@iterator]`, which
/// returns its receiver, and `g.next` likewise is the intrinsic
/// `%GeneratorPrototype%.next`. `Some(next)` — the iterator is `g` itself —
/// or `None` (nothing done) for the general protocol.
///
/// A generator owning nothing but its state slot defers both lookups to its
/// prototype, whose chain's outcome is memoized ([`OpenMemo`]).
pub(super) fn open(ctx: &mut Ctx, funcs: &[FnProto], g: NanBox) -> Option<NanBox> {
    direct_target(ctx, funcs, g)?;
    let gh = Handle::from_raw(g.as_handle()?);
    let Some(proto) = ctx.realm.generator_owns_only_state(gh) else {
        let realm = &ctx.realm;
        let key = realm.vm_array_iter().iter_key.as_deref()?;
        let f = super::iter_fast::plain_lookup(realm, gh, key)??;
        let n = super::iter_fast::plain_lookup(realm, gh, "next")??;
        return open_fns_ok(ctx, f, n);
    };
    let epoch = crate::object::proto_epoch();
    if let Some(m) = &ctx.gen_open_memo
        && m.proto == proto.to_raw()
        && m.stamp == epoch
    {
        let f = ctx.realm.stamped_slot(&m.iter_at)?;
        let n = ctx.realm.stamped_slot(&m.next_at)?;
        return open_fns_ok(ctx, f, n);
    }
    ctx.gen_open_memo = None;
    let key: alloc::boxed::Box<str> = ctx.realm.vm_array_iter().iter_key.clone()?;
    let iter_at = ctx.realm.watch_get_chain(proto, &key)??;
    let next_at = ctx.realm.watch_get_chain(proto, "next")??;
    let f = ctx.realm.stamped_slot(&iter_at)?;
    let n = ctx.realm.stamped_slot(&next_at)?;
    ctx.gen_open_memo = Some(OpenMemo {
        proto: proto.to_raw(),
        stamp: crate::object::proto_epoch(),
        iter_at,
        next_at,
    });
    open_fns_ok(ctx, f, n)
}

/// [`open`]'s test of what the lookups found: `f` (`@@iterator`) returns
/// its receiver and `n` is the intrinsic `next` (in a created realm, its
/// own).
fn open_fns_ok(ctx: &Ctx, f: NanBox, n: NanBox) -> Option<NanBox> {
    let realm = &ctx.realm;
    (realm.native_at(Handle::from_raw(f.as_handle()?))
        == Some(crate::nbexec::N_ITERATOR_PROTO_SELF)
        && realm.native_at(Handle::from_raw(n.as_handle()?)) == Some(crate::nbexec::N_GEN_NEXT)
        && own_builtin(ctx, n))
    .then_some(n)
}

/// Whether the built-in `f` a direct resumption stands in for may be
/// called so: in a created realm, only one of its own (another realm's is
/// called by the general path, which enters that realm). In the main realm
/// as before.
fn own_builtin(ctx: &Ctx, f: NanBox) -> bool {
    !ctx.realm.in_created_realm
        || f.as_handle()
            .is_some_and(|h| ctx.realm.is_running_realm_fn(Handle::from_raw(h)))
}

/// [`open`]'s memo: where the chain from the generators' prototype `proto`
/// holds `@@iterator` and `next`, found at prototype epoch `stamp`. While
/// the epoch stands, no object on either (watched) chain changed its keys,
/// layout or `[[Prototype]]`, so both are still data properties at those
/// slots: only their values are re-read.
pub(super) struct OpenMemo {
    proto: u64,
    stamp: u64,
    iter_at: crate::realm::builtins_fast::StampedSlot,
    next_at: crate::realm::builtins_fast::StampedSlot,
}

/// A finished frame's register file goes back to the pool, as an ordinary
/// call's does.
fn recycle(ctx: &mut Ctx, mut regs: Vec<NanBox>) {
    if ctx.realm.vm_reg_pool.len() < 64 {
        regs.clear();
        ctx.realm.vm_reg_pool.push(regs);
    }
}

/// The iterator result of a resume's outcome.
pub(super) fn result_object(ctx: &mut Ctx, out: GenOut) -> NanBox {
    let (v, done) = match out {
        GenOut::Delegated(r) => return r,
        GenOut::Yield(v) => (v, false),
        GenOut::Done(v) => (v, true),
    };
    NanBox::handle(ctx.realm.new_iter_result(v, done).to_raw())
}

/// Runs `f` — a resume in the caller's own context — as a nested activation:
/// counted against the recursion limits (a catchable `RangeError` past
/// them), and with the calling frame published for a collection inside the
/// resumed body (see [`publish`]). (The host's path never collects: its
/// context forbids it.)
fn nested<T>(
    ctx: &mut Ctx,
    regs: &[NanBox],
    g: NanBox,
    v: NanBox,
    f: impl FnOnce(&mut Ctx) -> Result<T, VmError>,
) -> Result<T, VmError> {
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
    {
        let e = vm_error(ctx, "RangeError", STACK_EXHAUSTED);
        return Err(VmError::Thrown(e));
    }
    let mark = publish(ctx, regs, g, v);
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    let r = f(ctx);
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    unpublish(ctx, mark);
    r
}

/// Publishes the frame that resumes the generator `g` — its registers
/// `regs`, the generator and the sent value `v` — as an audited call does
/// (`Ctx::frame_shadow`), so the safepoints of the resumed body may collect:
/// that body runs on a register file moved out of the generator's frame
/// cell, which is then this activation's own (rooted by the safepoint that
/// runs on it), and nothing else of the resume lives in a Rust local the
/// collector cannot see. A window on the JIT register stack is rooted
/// already. Returns the mark [`unpublish`] restores.
#[inline]
pub(super) fn publish(ctx: &mut Ctx, regs: &[NanBox], g: NanBox, v: NanBox) -> usize {
    let mark = ctx.frame_shadow.len();
    #[cfg(all(feature = "jit", jit_native))]
    let rooted = super::jit_tier::on_register_stack(ctx, regs);
    #[cfg(not(all(feature = "jit", jit_native)))]
    let rooted = false;
    if !rooted {
        ctx.frame_shadow.extend_from_slice(regs);
    }
    ctx.frame_shadow.extend_from_slice(&[g, v]);
    ctx.frames_published += 1;
    mark
}

/// Undoes [`publish`].
#[inline]
pub(super) fn unpublish(ctx: &mut Ctx, mark: usize) {
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(mark);
}

/// The frame cell of the generator object `g` when the direct path may
/// resume it: a hosted run, and `g` a sync VM generator of a function in
/// `funcs` whose home is the running realm. (The resumption method the
/// caller found must be the running realm's: [`own_builtin`].)
fn direct_target(ctx: &mut Ctx, funcs: &[FnProto], g: NanBox) -> Option<Handle> {
    ctx.host.as_ref()?;
    let fh = state_of(ctx, Handle::from_raw(g.as_handle()?))?;
    home_ok(ctx, funcs, fh).then_some(fh)
}

/// Whether the VM frame cell `fh` is an activation of a function of
/// `funcs` whose home realm is the running one (a frame of another realm
/// resumes in its own, by the general path).
fn home_ok(ctx: &Ctx, funcs: &[FnProto], fh: Handle) -> bool {
    ctx.realm.vm_frame(fh).is_some_and(|f| {
        funcs
            .get(f.func as usize)
            .is_some_and(|p| p.tier.home() == ctx.realm.running_realm)
    })
}

/// Whether `g` is a VM generator this module resumes directly (see
/// [`delegate_next`]).
pub(super) fn direct_target_ok(ctx: &mut Ctx, funcs: &[FnProto], g: NanBox) -> bool {
    direct_target(ctx, funcs, g).is_some()
}

/// The method names of the resumption modes.
const MODE_KEYS: [&str; 3] = ["next", "throw", "return"];

/// [`site_call`]'s memo: for a few generator prototypes (a call site such as
/// a scheduler's `gen.next(v)` resumes generators of several functions, each
/// with its own prototype), where the `[[Get]]` of a resumption method from
/// that prototype finds its data property, validated at prototype epoch
/// `stamp`. While the epoch stands, no object on the (watched) chain changed
/// its keys, layout or `[[Prototype]]`, so the property is still at that
/// slot: only its value is re-read.
#[derive(Default)]
pub(super) struct SiteMemo {
    entries: [Option<SiteEntry>; 4],
    /// The entry the next fill replaces.
    next: usize,
    /// The entry the last lookup found (tried first).
    last: usize,
    /// [`delegate_chain`]'s hand-over to a `yield*` step it resumes: the
    /// inner generator (its bits) whose `next` call that step would make,
    /// and what the call returned (`PEND_*`; the value is the sent one).
    pending: Option<(u64, u8)>,
    /// Set by a `yield*` step about to suspend with the unwrapped value (its
    /// bits) of an inner VM generator's plain `yield` (see
    /// [`take_fresh_yield`]); taken by the suspension's [`suspended_out`].
    fresh: Option<u64>,
}

/// A `yield*` step's suspension value for the inner VM generator's plain
/// `yield value`: `value` itself, marked fresh for [`suspended_out`] (which
/// the suspension reaches next, nothing running in between), when the
/// unwrapped form is on (`KATAAN_GEN_FRESH`, default on); else the result
/// object the inner `next` call would have made.
pub(super) fn delegate_yield_value(ctx: &mut Ctx, value: NanBox) -> NanBox {
    if fresh_on() {
        ctx.gen_site_memo.fresh = Some(value.to_bits());
        value
    } else {
        result_object(ctx, GenOut::Yield(value))
    }
}

/// Clears a stale [`SiteMemo::fresh`] mark (a `yield*` step starting).
#[inline]
pub(super) fn take_fresh_yield(ctx: &mut Ctx) {
    ctx.gen_site_memo.fresh = None;
}

/// Whether a `yield*` step passes an inner VM generator's yielded value up
/// unwrapped (`KATAAN_GEN_FRESH`, default on).
fn fresh_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_GEN_FRESH").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// [`SiteMemo::pending`]'s outcomes: the inner generator completed, an
/// inner `yield*` handed a result object through, or it threw.
const PEND_DONE: u8 = 1;
const PEND_DELEGATED: u8 = 2;
const PEND_THROW: u8 = 3;

/// The levels [`delegate_chain`] walks down at once (a deeper chain resumes
/// its innermost level the same way, recursively).
const CHAIN_MAX: usize = 32;

/// Whether `next(v)` on a generator suspended in a `yield*` over another VM
/// generator resumes the innermost one directly (`KATAAN_GEN_CHAIN`,
/// default on).
fn chain_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_GEN_CHAIN").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    true
}

/// The inner generator's frame cell of the generator whose frame cell is
/// `fh`, when that generator is suspended in a `yield*` step whose inner
/// iterator is a VM generator with the intrinsic `next` (which the step
/// would resume directly, see [`delegate_next`]), and the inner generator's
/// bits.
fn chain_link(ctx: &mut Ctx, funcs: &[FnProto], fh: Handle) -> Option<(Handle, u64)> {
    let f = ctx.realm.vm_frame(fh)?;
    if f.state != S_YIELD {
        return None;
    }
    let Some(Op::YieldDelegate { iter, next, .. }) =
        funcs.get(f.func as usize)?.ops.get(f.pc as usize)
    else {
        return None;
    };
    let (it, nx) = (*f.regs.get(*iter as usize)?, *f.regs.get(*next as usize)?);
    if ctx.realm.native_at(Handle::from_raw(nx.as_handle()?)) != Some(crate::nbexec::N_GEN_NEXT)
        || !own_builtin(ctx, nx)
    {
        return None;
    }
    let inner = direct_target(ctx, funcs, it)?;
    Some((inner, it.to_bits()))
}

/// `next(v)` of the generator whose frame cell is `fh`, suspended in a
/// `yield*` step over a VM generator: the step's resumption of the inner
/// generator, made directly on the innermost generator of the chain of such
/// steps (ECMA-262 14.4.14) instead of through every level's step.
///
/// Every level's step is a call of the intrinsic `next` with `v` (a direct
/// resume, [`delegate_next`]); what it returns decides that level: a fresh
/// not-done result object of a plain `yield` (whose `done` read runs no
/// code) is yielded as is, the level staying suspended at its step — so the
/// innermost `yield`'s value passes up unchanged, as the result object would
/// have, and the levels stay suspended without running. Any other outcome (a
/// completion, a result object an inner `yield*` handed through, a throw)
/// resumes that level at its step, which takes it as its inner call's
/// outcome ([`SiteMemo::pending`]) — its done value, its own `done` read, its
/// handlers. While the innermost level runs, the levels above it are
/// executing (a resumption of one throws, as it would).
///
/// `None` (nothing done) when the first level's step is not over such a
/// generator.
fn delegate_chain(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    fh: Handle,
    v: NanBox,
) -> Option<Result<GenOut, VmError>> {
    if !chain_on() || crate::stack::exhausted() {
        return None;
    }
    let mut chain = [(Handle::from_raw(0), 0u64); CHAIN_MAX];
    let mut n = 0;
    let mut cur = fh;
    while n < CHAIN_MAX {
        let Some((inner, bits)) = chain_link(ctx, funcs, cur) else {
            break;
        };
        chain[n] = (cur, bits);
        n += 1;
        cur = inner;
    }
    if n == 0 {
        return None;
    }
    for &(h, _) in &chain[..n] {
        if let Some(f) = ctx.realm.vm_frame_mut(h) {
            f.state = S_EXECUTING;
        }
    }
    let mut out = resume_state(ctx, funcs, cur, 0, v);
    for &(h, bits) in chain[..n].iter().rev() {
        if let Some(f) = ctx.realm.vm_frame_mut(h) {
            f.state = S_YIELD;
        }
        let (kind, x) = match out {
            Ok(GenOut::Yield(_)) => continue,
            Ok(GenOut::Done(x)) => (PEND_DONE, x),
            Ok(GenOut::Delegated(r)) => (PEND_DELEGATED, r),
            Err(VmError::Thrown(e)) => (PEND_THROW, e),
            Err(e) => {
                complete(ctx, h);
                out = Err(e);
                continue;
            }
        };
        ctx.gen_site_memo.pending = Some((bits, kind));
        out = resume_state(ctx, funcs, h, 0, x);
        ctx.gen_site_memo.pending = None;
    }
    Some(out)
}

struct SiteEntry {
    proto: u64,
    mode: u8,
    stamp: u64,
    at: crate::realm::builtins_fast::StampedSlot,
}

/// `g.next(v)` / `g.throw(v)` / `g.return(v)` (`mode` 0 / 1 / 2) at a method
/// call site `g[key](v)` whose memo says it called the intrinsic `method`
/// before, proved here without the site's general receiver walk: `g` is a
/// generator object owning nothing but its state slot, so `g[key]` is the
/// `[[Get]]` of `key` from its prototype, which [`SiteMemo`] answers. The
/// iterator result, or `None` (nothing done) for the site's general path.
#[allow(clippy::too_many_arguments)]
pub(super) fn site_call(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    key: &str,
    mode: u8,
    method: u64,
    v: NanBox,
    rooted: bool,
) -> Option<Result<NanBox, VmError>> {
    if MODE_KEYS.get(usize::from(mode)) != Some(&key)
        || ctx.host.is_none()
        || !own_builtin(ctx, NanBox::from_bits(method))
    {
        return None;
    }
    let gh = Handle::from_raw(recv.as_handle()?);
    let fh = site_frame(ctx, gh, key, mode, method).filter(|&fh| home_ok(ctx, funcs, fh))?;
    site_resume(ctx, funcs, regs, recv, fh, mode, v, rooted)
}

/// [`site_call`]'s proof that `g[key]` is the intrinsic `method`, for the
/// generator object `gh`: its frame cell, or `None`.
#[inline]
fn site_frame(ctx: &mut Ctx, gh: Handle, key: &str, mode: u8, method: u64) -> Option<Handle> {
    // (A generator owning nothing but its state slot: `g[key]` is the
    // `[[Get]]` from its prototype, and the slot names its frame cell.)
    let (proto, fh) = ctx
        .realm
        .generator_proto_and_frame(gh, VM_GEN, &mut ctx.gen_ic)?;
    let raw = proto.to_raw();
    let epoch = crate::object::proto_epoch();
    let m = &mut ctx.gen_site_memo;
    let is = |e: &Option<SiteEntry>| {
        e.as_ref()
            .is_some_and(|e| e.proto == raw && e.mode == mode && e.stamp == epoch)
    };
    // (The last hit first: a site mostly resumes the generators of one
    // function at a time.)
    let hit = if is(&m.entries[m.last]) {
        Some(m.last)
    } else {
        let i = m.entries.iter().position(is);
        if let Some(i) = i {
            m.last = i;
        }
        i
    };
    let found = match hit.and_then(|i| m.entries[i].as_ref()) {
        Some(e) => ctx.realm.stamped_slot(&e.at)?,
        None => {
            let at = ctx.realm.watch_get_chain(proto, key)??;
            let found = ctx.realm.stamped_slot(&at)?;
            let m = &mut ctx.gen_site_memo;
            let i = m.next;
            m.next = (i + 1) % m.entries.len();
            m.last = i;
            m.entries[i] = Some(SiteEntry {
                proto: raw,
                mode,
                stamp: crate::object::proto_epoch(),
                at,
            });
            found
        }
    };
    (found.to_bits() == method).then_some(fh)
}

/// The rest of [`site_call`], once [`site_frame`] proved the method: the
/// resumption of the generator `recv` (frame cell `fh`).
#[allow(clippy::too_many_arguments)]
fn site_resume(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    fh: Handle,
    mode: u8,
    v: NanBox,
    rooted: bool,
) -> Option<Result<NanBox, VmError>> {
    #[cfg(not(all(feature = "jit", jit_native)))]
    let _ = rooted;
    #[cfg(all(feature = "jit", jit_native))]
    if mode == 0
        && let Some(r) = site_next_hot(ctx, funcs, regs, rooted, recv, fh, v)
    {
        return Some(r);
    }
    let at = FrameAt::read(ctx, fh)?;
    if at.id >= funcs.len() {
        return None;
    }
    Some(
        nested(ctx, regs, recv, v, |ctx| {
            let traced = enter_traced(ctx, fh, at.id, mode);
            let r = resume_state_at(ctx, funcs, fh, at, mode, v);
            leave_traced(ctx, traced);
            r
        })
        .map(|o| result_object(ctx, o)),
    )
}

/// [`site_call`]'s `g.next(v)` when `g`'s function's compiled body is hot
/// and `g` is suspended at its start or at a plain or capturing `yield`:
/// [`nested`] + [`resume_state_at`] + [`hot_next`] + [`result_object`] in one
/// pass over the frame cell, the iterator result made straight from the
/// yielded value. `None` (nothing done) for anything else, including a
/// resumption past the recursion limits (the general path throws).
#[cfg(all(feature = "jit", jit_native))]
#[inline]
fn site_next_hot(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    caller: &[NanBox],
    rooted: bool,
    g: NanBox,
    fh: Handle,
    v: NanBox,
) -> Option<Result<NanBox, VmError>> {
    let (id, state, pc, dst) = {
        let f = ctx.realm.vm_frame(fh)?;
        (f.func as usize, f.state, f.pc as usize, f.dst)
    };
    let proto = funcs.get(id)?;
    // Where the sent value lands (as `hot_next`).
    let land = match state {
        S_START => None,
        S_YIELD => {
            if matches!(proto.ops.get(pc), Some(Op::YieldDelegate { .. })) {
                return None;
            }
            match pc.checked_sub(1).and_then(|i| proto.ops.get(i)) {
                Some(Op::YieldResume { dst, mode, .. }) => Some((*dst, Some(*mode))),
                _ => Some((dst, None)),
            }
        }
        _ => return None,
    };
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
    {
        return None;
    }
    let jit = {
        let mut t = proto.tier.0.try_borrow_mut().ok()?;
        let n = t.resumes.saturating_add(1);
        if !super::jit_tier::resume_is_hot(n) || super::jit_tier::resume_may_recompile(n) {
            return None;
        }
        let j = match &t.jit {
            Some(Some(j)) if j.is_generic() => alloc::rc::Rc::clone(j),
            _ => return None,
        };
        t.resumes = n;
        j
    };
    // (A caller whose registers — holding the generator and the sent value —
    // are rooted already only counts as published.)
    let mark = if rooted {
        ctx.frames_published += 1;
        usize::MAX
    } else {
        publish(ctx, caller, g, v)
    };
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    let traced = enter_traced(ctx, fh, id, 0);
    let out = run_in_cell(ctx, funcs, proto, &jit, fh, pc, land, v);
    leave_traced(ctx, traced);
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    if mark == usize::MAX {
        ctx.frames_published -= 1;
    } else {
        unpublish(ctx, mark);
    }
    Some(out.map(|o| result_object(ctx, o)))
}

/// `g.next(v)` / `g.throw(v)` / `g.return(v)` (`mode` 0 / 1 / 2) for a call
/// site that proved the method is the intrinsic: the iterator result, or
/// `None` (nothing done) to take the host's call.
pub(super) fn call(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    g: NanBox,
    mode: u8,
    v: NanBox,
) -> Option<Result<NanBox, VmError>> {
    let sh = direct_target(ctx, funcs, g)?;
    Some(
        nested(ctx, regs, g, v, |ctx| resume_state(ctx, funcs, sh, mode, v))
            .map(|o| result_object(ctx, o)),
    )
}

/// A `yield*` step's `next(v)` on the inner iterator `g` whose captured
/// `next` method is `next`: when that is the intrinsic
/// `%GeneratorPrototype%.next` and `g` a VM generator it may resume, the
/// resume's outcome (a `yield`'s value, a completion, or a result object an
/// inner `yield*` handed through) — what calling `next` would return, before
/// its result object is made. `None` (nothing done) for the general call.
pub(super) fn delegate_next(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    g: NanBox,
    next: NanBox,
    v: NanBox,
) -> Option<Result<GenOut, VmError>> {
    if ctx.realm.native_at(Handle::from_raw(next.as_handle()?)) != Some(crate::nbexec::N_GEN_NEXT)
        || !own_builtin(ctx, next)
    {
        return None;
    }
    // (A step `delegate_chain` resumed: the inner call's outcome is known.)
    if let Some((bits, kind)) = ctx.gen_site_memo.pending
        && bits == g.to_bits()
    {
        ctx.gen_site_memo.pending = None;
        return Some(match kind {
            PEND_DONE => Ok(GenOut::Done(v)),
            PEND_DELEGATED => Ok(GenOut::Delegated(v)),
            _ => Err(VmError::Thrown(v)),
        });
    }
    let sh = direct_target(ctx, funcs, g)?;
    Some(nested(ctx, regs, g, v, |ctx| {
        resume_state(ctx, funcs, sh, 0, v)
    }))
}

/// A `for-of` step over the generator `it` whose `next` is the intrinsic
/// `%GeneratorPrototype%.next`: the yielded value (`Some`), or `None` once
/// done; `None` from the outer `Option` (nothing done) to take the general
/// step. A `yield*` step's inner result object is read as IteratorStep
/// reads any result: `done`, then `value`, through `[[Get]]`.
pub(super) fn for_of_step(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    it: NanBox,
) -> Option<Result<Option<NanBox>, VmError>> {
    let sh = direct_target(ctx, funcs, it)?;
    let u = NanBox::undefined();
    let out = match nested(ctx, regs, it, u, |ctx| resume_state(ctx, funcs, sh, 0, u)) {
        Ok(o) => o,
        Err(e) => return Some(Err(e)),
    };
    Some(match out {
        GenOut::Yield(v) => Ok(Some(v)),
        GenOut::Done(_) => Ok(None),
        GenOut::Delegated(r) => (|| {
            let done = super::get_str_plain(ctx, r, "done")?;
            if ctx.realm.truthy(done) {
                return Ok(None);
            }
            super::get_str_plain(ctx, r, "value").map(Some)
        })(),
    })
}
