//! The VM side of the generic machine-code tier (`ROADMAP.md` §2.1): entering
//! compiled bodies on a call or mid-loop (on-stack replacement), the runtime
//! helpers that let a body hand an op back to the interpreter or poll at a loop
//! back-edge, and the `KATAAN_JIT_LOG` diagnostics.
//!
//! A generic body runs on the **interpreter's own register file** and numbers
//! its ops exactly as the bytecode does (see `crate::jit::JitFunction::
//! compile_generic`). That shared state is what makes the tier simple to keep
//! correct: there is no value translation at the boundary, any op the native
//! code does not lower is executed by [`run_frame`] itself on the same registers,
//! and a loop that got hot in the interpreter can continue in native code from
//! its header with nothing to reconstruct.

use super::{
    Ctx, FnProto, FrameExit, Handle, NanBox, Op, Reg, VmError, jit_for, run_frame, vm_agent_tick,
    vm_error, vm_load_global, vm_safepoint, vm_store_global_fast,
};
use crate::jit::{CallSite, CalleeInfo, FRAME_HEADER, JitStack};
use alloc::rc::Rc;

mod deopt;
pub(crate) use deopt::{jit_helper_deopt, jit_helper_get_virtual};
mod getkey;
mod native_path;
pub(crate) use getkey::{jit_helper_get_elem_acc, jit_helper_get_elem_site};
pub(crate) use native_path::{NativeStep, native_path};

/// Back-edges an interpreted activation runs before it tries to continue in
/// native code (on-stack replacement).
const OSR_THRESHOLD: u32 = 500;

/// How the tier is engaged, from `KATAAN_JIT` (read once per process): `0` turns
/// it off, `eager` compiles every eligible function on its first call and enters
/// every eligible loop on its first back-edge (to exercise the native code as
/// widely as possible, e.g. under the conformance corpus); anything else — or
/// unset — is the normal hotness-driven tiering.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Normal,
    Eager,
}

fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("KATAAN_JIT").as_deref() {
        Ok("0" | "off") => Mode::Off,
        // (`KATAAN_JIT_A64GEN=0` on AArch64: see `jit::backend_enabled`.)
        _ if !crate::jit::backend_enabled() => Mode::Off,
        Ok("eager") => Mode::Eager,
        _ => Mode::Normal,
    })
}

/// Whether a call should try the native tier: the function has tiered up
/// (`tiered`), or the tier is eager.
pub(super) fn call_is_hot(tiered: bool) -> bool {
    match mode() {
        Mode::Off => false,
        Mode::Normal => tiered,
        Mode::Eager => true,
    }
}

/// Back-edges before an interpreted activation tries on-stack replacement
/// (`u32::MAX`, never, when the tier is off).
pub(super) fn osr_threshold() -> u32 {
    match mode() {
        Mode::Off => u32::MAX,
        Mode::Normal => OSR_THRESHOLD,
        Mode::Eager => 1,
    }
}

/// Back-edges a compiled loop runs between polls of [`jit_helper_backedge`]
/// while no agent is scheduling (with agents, it polls every iteration, as the
/// interpreter does).
const POLL_INTERVAL: u64 = 1024;

/// [`POLL_INTERVAL`] while realms are being made: a dead realm is freed
/// only by a collection, and a loop making realms in built-ins (`new
/// ShadowRealm()`, `vm.createContext`) reaches no other safepoint, so its
/// polls come often enough that few realms wait.
const REALM_POLL_INTERVAL: u64 = 32;

/// Points [`TierRuntime::poll_interval`] at the interval for the realm's
/// state: [`REALM_POLL_INTERVAL`] when a realm was made since the last
/// back-edge poll (`Realm::realms_made`), else [`POLL_INTERVAL`]. `poll`:
/// this is a back-edge poll, which then counts as the last look (an entry
/// into compiled code — a call the polling loop makes — does not, so a
/// loop making realms through calls keeps the short interval).
#[inline]
fn refresh_poll_interval(ctx: &mut Ctx, poll: bool) {
    if !ctx.realm.multi_realm || exit_stress() {
        return;
    }
    let made = ctx.realm.realms_made;
    ctx.jit_rt.poll_interval = if made == ctx.jit_rt.realms_seen {
        POLL_INTERVAL
    } else {
        REALM_POLL_INTERVAL
    };
    if poll {
        ctx.jit_rt.realms_seen = made;
    }
}

/// The generic tier's per-context runtime state.
pub(super) struct TierRuntime {
    /// The exception-handler stacks of the running compiled activations: one
    /// shared `Vec` of `(catch_pc, catch_reg)` (the interpreter's `handlers`
    /// layout, innermost last), where the innermost compiled activation owns the
    /// entries from `base` up. [`run_compiled`] opens a segment on entry and drops
    /// it on exit, so an activation never sees (or pops) its callers' handlers,
    /// and the common case reuses the allocation.
    pub(super) handlers: alloc::vec::Vec<(usize, Reg)>,
    base: usize,
    /// By function id: the compiled body [`call_compiled`] may enter directly —
    /// set once the function passed its (static) eligibility test, compiled and
    /// got hot, none of which is ever undone.
    direct: alloc::vec::Vec<Option<Rc<crate::jit::JitProto>>>,
    /// The bodies a recompilation replaced in `direct`, kept for the
    /// context's life as `direct` keeps its own: compiled call sites filled
    /// from `direct` hold their raw entry addresses. The function need not
    /// keep a replaced body itself: `direct` is by function id, and a table
    /// eval code extended holds a copy of each function with a tier slot of
    /// its own, so the body can be an older copy's (whose table may be gone),
    /// owned by nothing else.
    direct_retired: alloc::vec::Vec<Rc<crate::jit::JitProto>>,
    /// This thread's register stack (see [`JitStack`]), set before any
    /// compiled body runs. The emitted call sequence reads it at a fixed offset.
    pub(super) stack: StackPtr,
    /// Whether the context has a host (`Ctx::host` is `Some`; it never
    /// changes). Compiled method calls read it inline.
    pub(super) hosted: bool,
    /// Whether the context runs in the main realm (`Ctx::in_realm` is
    /// `None`; it never changes): a closure it makes needs no realm tag.
    /// Compiled code's inline closure allocation reads it.
    pub(super) main_realm: bool,
    /// The innermost activation that may leave at a loop header to be
    /// recompiled (one [`osr`] entered): its register window's address and
    /// its body (`0, null` for none). Only the back-edge polls of that very
    /// activation — whose caller can continue it — may ask it to leave.
    exit_regs: usize,
    exit_jit: *const crate::jit::JitProto,
    /// The register file off the register stack that the activation about
    /// to be entered on it runs on, rooted by its Rust caller
    /// ([`run_generator_body_in_place`]; `0` for none): its entry lets it
    /// make native calls, as one on the register stack (see
    /// `crate::jit::call_seq::emit_act_ok`).
    pub(super) rooted_regs: usize,
    /// What a native generator resumption's end hands
    /// [`jit_helper_gen_native_finish`] (`crate::jit::gen_native`): the
    /// body's raw outcome, the frame cell's handle bits and the caller's
    /// handler segment base.
    pub(super) gen_scratch: [u64; 3],
    /// How many compiled activations run off the register stack on a
    /// register file no Rust frame roots ([`run_compiled_at`]'s and
    /// [`run_generator_window`]'s full-stack fallback): while any does, a
    /// runtime helper does not let the code it runs collect (see
    /// [`window_rooted`]).
    off_stack: u32,
    /// The loop header such an activation left at.
    resume: Option<usize>,
    /// Where the activation that just left continues: that header and its
    /// handler stack there (see [`run_compiled_at`]).
    left: Option<(usize, alloc::vec::Vec<(usize, Reg)>)>,
    /// What a back-edge poll returns to its loop: polls until the next one.
    poll_interval: u64,
    /// `Realm::realms_made` as the last back-edge poll saw it
    /// ([`refresh_poll_interval`]).
    realms_seen: u32,
    /// Set by a compiled integer version's overflow bail (or entry
    /// failure) that asked for a register's demotion: the next back-edge
    /// poll calls [`jit_helper_backedge`], which has the polling body
    /// recompiled ([`demote_poll`]).
    demote: bool,
    /// Set while the activation that may leave ([`TierRuntime::exit_regs`])
    /// should leave at the next loop header of its function's own that it
    /// can: its body wants to be recompiled for a demotion that an inlined
    /// callee's loop (with no header of the function's own, where it
    /// cannot leave) asked for. The back-edges of the loops that enclose an
    /// inlined callee's loop then poll (`jit::numeric::leave_head`). See
    /// [`leave_soon`]; `leave_tries` is how many such polls may still find
    /// a header where it does not leave.
    leave_soon: bool,
    leave_tries: u32,
    /// A sync generator's compiled body that just suspended
    /// ([`jit_helper_suspend`], or the compiled suspension itself, which
    /// writes it in line: `crate::jit::CallLayout::susp`): the pc its
    /// resumption continues at (the function's own), the value it yields
    /// and the register a `next(v)` lands `v` in.
    pub(super) suspended: Suspension,
    /// An activation that just left its compiled body at a deoptimization
    /// exit (`crate::jit::deopt`, [`jit_helper_deopt`]): the function's own
    /// pc the interpreter continues it at and its handler stack there.
    deopt: Option<(usize, alloc::vec::Vec<(usize, Reg)>)>,
    /// A proper tail call the activation that just left its compiled body
    /// handed to the trampoline ([`jit_helper_tail_call`]).
    tail: Option<TailCall>,
    /// Set by a property site's cache path every so many hits (the
    /// address of its body's bytecode; `0`: none): the next back-edge poll
    /// calls [`jit_helper_backedge`], which may have that body recompiled
    /// ([`site_request`]).
    site_req: u64,
    /// What each running cross-realm call (compiled code's, through the
    /// trampoline: `crate::jit::call_seq::XRealmWay`) changed, innermost
    /// last: the function table it replaced, and what it keeps alive while
    /// the callee runs.
    xrealm: alloc::vec::Vec<XRealmSaved>,
    /// The last body a [`site_request`] looked for: its bytecode's address
    /// and the function id it found (`usize::MAX`: none).
    site_memo: (usize, usize),
}

/// A proper tail call handed back to `call_with_inner`'s trampoline: what
/// `FrameExit::Tail` carries.
pub(super) struct TailCall {
    id: usize,
    args: alloc::vec::Vec<NanBox>,
    captures: alloc::vec::Vec<NanBox>,
    this: NanBox,
}

impl TailCall {
    fn into_exit(self) -> FrameExit {
        FrameExit::Tail {
            id: self.id,
            args: self.args,
            captures: self.captures,
            this: self.this,
        }
    }
}

impl Default for TierRuntime {
    fn default() -> Self {
        Self {
            handlers: alloc::vec::Vec::new(),
            base: 0,
            direct: alloc::vec::Vec::new(),
            direct_retired: alloc::vec::Vec::new(),
            stack: StackPtr::default(),
            hosted: false,
            main_realm: true,
            exit_regs: 0,
            exit_jit: core::ptr::null(),
            rooted_regs: 0,
            gen_scratch: [0; 3],
            off_stack: 0,
            resume: None,
            left: None,
            poll_interval: if exit_stress() { 1 } else { POLL_INTERVAL },
            realms_seen: 0,
            demote: false,
            leave_soon: false,
            leave_tries: 0,
            suspended: Suspension::NONE,
            deopt: None,
            tail: None,
            site_req: 0,
            site_memo: (0, usize::MAX),
            xrealm: alloc::vec::Vec::new(),
        }
    }
}

impl TierRuntime {
    /// The state of a hosted context.
    pub(super) fn hosted() -> Self {
        Self {
            hosted: true,
            ..Self::default()
        }
    }

    /// Readies the state of a pooled hosted context (`hosted_pool`) whose
    /// call has returned for its next one, as if it were [`Self::hosted`]
    /// (keeping only the thread's register stack and the allocations):
    /// `false` when anything is in a state a finished call does not leave,
    /// and the context should be dropped instead. The compiled-callee memo
    /// goes, with the bodies it kept alive, as when the context is dropped.
    pub(super) fn reset_hosted(&mut self) -> bool {
        if self.base != 0
            || self.exit_regs != 0
            || self.off_stack != 0
            || !self.exit_jit.is_null()
            || self.resume.is_some()
            || self.left.is_some()
            || self.demote
            || self.suspended.is_some()
            || self.deopt.is_some()
            || self.tail.is_some()
            || !self.hosted
        {
            return false;
        }
        self.handlers.clear();
        if !self.direct.is_empty() {
            self.direct.clear();
        }
        if !self.direct_retired.is_empty() {
            self.direct_retired.clear();
        }
        true
    }
}

/// A pointer to the running thread's [`JitStack`] (null until first use).
#[repr(transparent)]
pub(super) struct StackPtr(pub(super) *mut JitStack);

impl Default for StackPtr {
    fn default() -> Self {
        Self(core::ptr::null_mut())
    }
}

/// Words in a thread's register stack: far more than the deepest legal call
/// chain needs (`max_call_depth` activations of typical size). Committed by the
/// OS only as it is touched.
const STACK_WORDS: usize = 1 << 20;

/// The granule (in words) by which [`reserve`] raises a register stack's
/// `limit`, and the most of it a collection leaves above `top` (see
/// [`scrub_stack`]): small enough that zeroing it at a collection is cheap,
/// large enough that a call chain rarely outgrows it between collections.
const STACK_CHUNK: usize = 1 << 11;

/// Makes room for `words` more words at the top of `st` if the stack has
/// them: raises its `limit` (see [`JitStack`]) when `top + words` lies past
/// it. Returns the room under `limit` afterwards.
///
/// # Safety
/// `st` is this thread's live register stack, which nothing else borrows.
#[allow(unsafe_code)]
unsafe fn reserve(st: *mut JitStack, words: usize) -> usize {
    // SAFETY: see the function contract; every pointer is inside (or one past)
    // the allocation.
    unsafe {
        let top = (*st).top;
        let room = (*st).limit.offset_from(top) as usize;
        if room >= words {
            return room;
        }
        let left = (*st).end.offset_from(top) as usize;
        let want = words.saturating_add(STACK_CHUNK).min(left);
        if want > room {
            // `top + room..top + want` held no handle (it was at or past
            // `limit`), so admitting it keeps the invariant.
            (*st).limit = top.add(want);
        }
        (*st).limit.offset_from(top) as usize
    }
}

/// Mirrors `crate::legacy_reach::reachable` turning on into this thread's
/// register stack ([`JitStack::legacy`]), if it has one yet.
pub(crate) fn note_legacy_reachable() {
    let p = STACK_PTR.with(core::cell::Cell::get);
    if p.is_null() {
        return;
    }
    // SAFETY: `p` is this thread's live stack (`STACK_PTR` is cleared when
    // its owner drops); compiled code only reads this word, and what of it
    // runs on this thread is suspended below this Rust code.
    #[allow(unsafe_code)]
    unsafe {
        (*p).legacy = 1;
    }
}

/// Before a collection — **every** collection on this thread, whatever
/// path asked for it (a VM safepoint, the host's event loop between two
/// jobs, a host built-in): zeroes what finished activations left in the
/// thread's register stack above `top`, so no word of it names an object
/// this collection frees, pulls `limit` down to at most a chunk past `top`
/// (see [`JitStack`]), and pushes every handle of the live part
/// (`base..top`: every compiled activation's window and native-call header)
/// into `roots`. Nothing when the thread never made its stack.
///
/// Called from `Realm::maybe_collect_with`, the one door every collection
/// goes through, rather than from the VM's safepoint: a collection that
/// skipped the scrub (the event loop's, which sees no VM context) left
/// what a finished activation had written above `top` naming objects it
/// freed, and the next activation laid out over those words without
/// filling them (`prologue::entry_fill`) exposed the dead handles to the
/// next collection as roots.
pub(crate) fn collection_roots(roots: &mut alloc::vec::Vec<crate::heap::Handle>) {
    let p = STACK_PTR.with(core::cell::Cell::get);
    if p.is_null() {
        return;
    }
    // SAFETY: `p` is this thread's live stack (`STACK_PTR` is cleared when
    // its owner drops); no compiled code runs while a collection does, and
    // `top..limit` belongs to no activation while `base..top` is initialized
    // (every word below `top` was written when its activation was laid out,
    // or is a word the scrub below zeroed before an earlier collection).
    #[allow(unsafe_code)]
    unsafe {
        let top = (*p).top;
        let limit = (*p).limit;
        let dirty = limit.offset_from(top);
        if dirty > 0 {
            core::ptr::write_bytes(top, 0, dirty as usize);
        }
        let keep = ((*p).end.offset_from(top) as usize).min(STACK_CHUNK);
        if dirty > keep as isize {
            (*p).limit = top.add(keep);
        }
        let base = (*p).base;
        let n = top.offset_from(base) as usize;
        for v in core::slice::from_raw_parts(base.cast::<NanBox>(), n) {
            if let Some(raw) = v.as_handle() {
                roots.push(crate::heap::Handle::from_raw(raw));
            }
        }
    }
}

/// Owns one thread's register stack memory.
struct StackOwner {
    stack: *mut JitStack,
}

impl StackOwner {
    fn new() -> Self {
        let layout = std::alloc::Layout::array::<u64>(STACK_WORDS).expect("stack layout");
        // SAFETY: a non-zero-sized layout; the result is checked for null.
        #[allow(unsafe_code)]
        let mem = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<u64>();
        if mem.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        let stack = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(JitStack {
            top: mem,
            // SAFETY: one past the end of the allocation.
            #[allow(unsafe_code)]
            limit: unsafe { mem.add(STACK_CHUNK.min(STACK_WORDS)) },
            frames: core::ptr::null_mut(),
            base: mem,
            // SAFETY: one past the end of the allocation.
            #[allow(unsafe_code)]
            end: unsafe { mem.add(STACK_WORDS) },
            // Made on the thread's first compiled call, after the thread
            // declared its stack (`crate::stack::set_thread_stack_size`).
            sp_limit: crate::stack::limit_address(),
            legacy: usize::from(crate::legacy_reach::reachable()),
        }));
        STACK_PTR.with(|c| c.set(stack));
        Self { stack }
    }
}

impl Drop for StackOwner {
    fn drop(&mut self) {
        // (Gone already if the thread's locals are torn down in that order.)
        let _ = STACK_PTR.try_with(|c| c.set(core::ptr::null_mut()));
        // SAFETY: `stack` came from `Box::into_raw` and its memory from
        // `alloc_zeroed` with this layout; the thread is exiting, so no context
        // (and no compiled code) uses either any more.
        #[allow(unsafe_code)]
        unsafe {
            let st = alloc::boxed::Box::from_raw(self.stack);
            let layout = std::alloc::Layout::array::<u64>(STACK_WORDS).expect("stack layout");
            std::alloc::dealloc(st.base.cast::<u8>(), layout);
        }
    }
}

std::thread_local! {
    static STACK: StackOwner = StackOwner::new();
    /// [`STACK`]'s register stack once the thread made it (null before and
    /// after): what [`collection_roots`] reads without making one.
    static STACK_PTR: core::cell::Cell<*mut JitStack> =
        const { core::cell::Cell::new(core::ptr::null_mut()) };
}

/// What a suspending compiled body records ([`TierRuntime::suspended`]):
/// the resumption pc (the function's own; [`Suspension::NONE_PC`] while no
/// suspension is pending), the yielded value and the register a `next(v)`
/// lands `v` in. A plain C layout: compiled code writes it in line at a
/// `yield` / `await` (`crate::jit::CallLayout::susp`, `pc` at `+0`, `value`
/// at `+8`, `dst` at `+16`).
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Suspension {
    pc: usize,
    value: NanBox,
    dst: u64,
}

impl Suspension {
    /// The `pc` of no pending suspension.
    pub(super) const NONE_PC: usize = usize::MAX;
    const NONE: Self = Suspension {
        pc: Self::NONE_PC,
        value: NanBox::undefined(),
        dst: 0,
    };

    fn new(pc: usize, value: NanBox, dst: Reg) -> Self {
        Suspension {
            pc,
            value,
            dst: u64::from(dst),
        }
    }

    fn is_some(&self) -> bool {
        self.pc != Self::NONE_PC
    }

    /// The pending suspension `(pc, value, dst)`, cleared.
    #[inline]
    pub(super) fn take(&mut self) -> Option<(usize, NanBox, Reg)> {
        if self.pc == Self::NONE_PC {
            return None;
        }
        let pc = core::mem::replace(&mut self.pc, Self::NONE_PC);
        Some((pc, self.value, self.dst as Reg))
    }
}

/// The running thread's register stack, recorded in `ctx`.
fn stack_of(ctx: &mut Ctx) -> *mut JitStack {
    if ctx.jit_rt.stack.0.is_null() {
        let p = STACK.with(|o| o.stack);
        // A context's first compiled call re-reads the thread's native-stack
        // limit, which the thread may have declared since the stack was made.
        // SAFETY: `p` is this thread's live register stack; nothing borrows it
        // while no compiled code runs.
        #[allow(unsafe_code)]
        unsafe {
            (*p).sp_limit = crate::stack::limit_address();
        }
        ctx.jit_rt.stack.0 = p;
    }
    ctx.jit_rt.stack.0
}

/// Whether `regs` lies in the running thread's register stack (below its
/// top): a compiled activation's window, which the GC roots already.
pub(super) fn on_register_stack(ctx: &Ctx, regs: &[NanBox]) -> bool {
    let p = ctx.jit_rt.stack.0;
    if p.is_null() {
        return false;
    }
    // SAFETY: `p` is this thread's live stack; only its bounds are read.
    #[allow(unsafe_code)]
    let (base, top) = unsafe { ((*p).base as usize, (*p).top as usize) };
    let a = regs.as_ptr() as usize;
    a >= base && a + regs.len() * 8 <= top
}

/// Whether a runtime helper the running compiled activation called may let
/// the code it runs (a getter, a setter, a `valueOf`, a proxy trap, a
/// constructor) collect, the activation's register window being a GC root
/// already: it is on the register stack, which every collection roots from
/// its base to its top, or it is a register file its Rust caller keeps
/// rooted (`TierRuntime::rooted_regs`: a running generator's), and compiled
/// code keeps every live boxed value of the activation in that window
/// across a `call` (machine registers hold only raw addresses, unboxed
/// numbers and caches every `call` drops or re-checks). The collector moves
/// nothing, so the window needs no update afterwards.
///
/// The helper then passes the VM operation an empty register file to lend
/// (`nbvm::jit_lent`), which counts the activation as a published frame
/// (`frames_published + 1 == call_depth` below it, as for an interpreted
/// frame lending its registers) with nothing more to root. `false` while an
/// activation runs off the register stack on a file no one roots.
#[inline(always)]
pub(super) fn window_rooted(ctx: &Ctx) -> bool {
    ctx.jit_rt.off_stack == 0
}

/// Runs compiled `jit` on `regs` from bytecode pc `entry` with the activation's
/// handler stack `handlers` (non-empty only for an on-stack replacement inside a
/// `try`), translating its raw result word into the interpreter's frame outcome.
/// `None` if nothing ran (not a generic body, short register file, or not an
/// entry point).
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn run_compiled(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    entry: usize,
    handlers: &[(usize, Reg)],
) -> Option<Result<FrameExit, VmError>> {
    run_compiled_at(ctx, funcs, jit, regs, entry, handlers, false, true)
}

/// [`run_compiled`] for a caller that drops `regs` afterwards: the
/// activation's final register values are not copied back.
fn run_compiled_fresh(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
) -> Option<Result<FrameExit, VmError>> {
    run_compiled_at(ctx, funcs, jit, regs, 0, &[], false, false)
}

/// [`run_compiled`]; when `exitable`, the activation's back-edge polls may
/// make it leave at a loop header: then it returns `Ok(Return(None))` and
/// [`TierRuntime::left`] holds the header and the handler stack there (the
/// register file is up to date). Otherwise `regs` holds the activation's
/// final registers only when `keep` (a caller that drops them need not have
/// them copied back).
#[inline]
#[allow(clippy::too_many_arguments)]
fn run_compiled_at(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    entry: usize,
    handlers: &[(usize, Reg)],
    exitable: bool,
    keep: bool,
) -> Option<Result<FrameExit, VmError>> {
    refresh_poll_interval(ctx, false);
    let saved = ctx.jit_funcs.replace(funcs as *const [FnProto]);
    let outer_base = ctx.jit_rt.base;
    let base = ctx.jit_rt.handlers.len();
    ctx.jit_rt.base = base;
    ctx.jit_rt.handlers.extend_from_slice(handlers);
    let ctx_ptr = ctx as *mut Ctx as *mut core::ffi::c_void;
    // The activation runs on the register stack (where the GC sees it and its
    // calls can stay native), on a copy of `regs` written back afterwards; on
    // the rare full stack, on `regs` itself.
    let st = stack_of(ctx);
    // A body that inlined calls has a larger window than the function's own
    // registers (its inlined bodies' sub-window, which starts `undefined`).
    let n = regs.len().max(jit.n_regs());
    // SAFETY: `st` is this thread's live stack; nothing else borrows it.
    #[allow(unsafe_code)]
    let (top, room) = unsafe { ((*st).top, reserve(st, n)) };
    let raw = if n <= room {
        // SAFETY: `top..top + n` is free, in-bounds stack memory; it is
        // claimed (by moving `top`) for exactly this activation.
        #[allow(unsafe_code)]
        let window = unsafe {
            core::ptr::copy_nonoverlapping(regs.as_ptr().cast::<u64>(), top, regs.len());
            let window = core::slice::from_raw_parts_mut(top.cast::<NanBox>(), n);
            window[regs.len()..].fill(NanBox::undefined());
            (*st).top = top.add(n);
            window
        };
        let outer = (ctx.jit_rt.exit_regs, ctx.jit_rt.exit_jit);
        let outer_leave = (ctx.jit_rt.leave_soon, ctx.jit_rt.leave_tries);
        if exitable {
            ctx.jit_rt.exit_regs = window.as_ptr() as usize;
            ctx.jit_rt.exit_jit = jit as *const crate::jit::JitProto;
            (ctx.jit_rt.leave_soon, ctx.jit_rt.leave_tries) = (false, 0);
        }
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let frames = unsafe { (*st).frames };
        // (Its window, until an op of its notes it: see `note_cache_site`.)
        ctx.realm.vm_site_regs = window.as_ptr() as u64;
        let w = window.as_ptr() as u64;
        let noted = native_path::note_entry(
            &ctx.realm,
            ctx.realm.vm_frames.len(),
            w,
            w + (n * 8) as u64,
            jit,
        );
        let raw = jit.call_frame_raw(ctx_ptr, window, entry);
        native_path::leave(noted);
        // Every activation the body pushed (calls, inlined calls) is gone.
        #[allow(unsafe_code)]
        let after = unsafe { (*st).frames };
        debug_assert_eq!(frames, after, "a compiled activation left a call header");
        (ctx.jit_rt.exit_regs, ctx.jit_rt.exit_jit) = outer;
        if exitable {
            (ctx.jit_rt.leave_soon, ctx.jit_rt.leave_tries) = outer_leave;
        }
        if keep || raw == Some(NanBox::jit_exit_bits()) {
            let k = regs.len();
            regs.copy_from_slice(&window[..k]);
        }
        // SAFETY: as above; the activation is over.
        #[allow(unsafe_code)]
        unsafe {
            (*st).top = top;
        }
        raw
    } else {
        // (The rare full stack: such an activation never leaves. A body
        // whose window is larger than `regs` does not run: `call_frame_raw`
        // refuses it.)
        ctx.jit_rt.off_stack += 1;
        let raw = jit.call_frame_raw(ctx_ptr, regs, entry);
        ctx.jit_rt.off_stack -= 1;
        raw
    };
    if raw == Some(NanBox::jit_exit_bits()) {
        return Some(left_at(ctx, base, outer_base, saved));
    }
    ctx.jit_rt.handlers.truncate(base);
    ctx.jit_rt.base = outer_base;
    ctx.jit_funcs = saved;
    Some(finish_raw(ctx, raw?))
}

/// The end of [`run_compiled_at`] for an activation that left at a loop
/// header (its handlers are `handlers[base..]`).
#[cold]
fn left_at(
    ctx: &mut Ctx,
    base: usize,
    outer_base: usize,
    saved: Option<*const [FnProto]>,
) -> Result<FrameExit, VmError> {
    let handlers = ctx.jit_rt.handlers.split_off(base);
    ctx.jit_rt.base = outer_base;
    ctx.jit_funcs = saved;
    // A proper tail call handed to the trampoline: the activation is over.
    if let Some(t) = ctx.jit_rt.tail.take() {
        return Ok(t.into_exit());
    }
    // A sync generator's body suspended (the register file is up to date):
    // the interpreter's own suspension outcome.
    if let Some((pc, value, dst)) = ctx.jit_rt.suspended.take() {
        return Ok(FrameExit::Yield {
            value,
            pc,
            handlers,
            dst,
        });
    }
    // A deoptimization exit: the interpreter continues the frame (see
    // `run_tiering`; the exit took the handler stack).
    if ctx.jit_rt.deopt.is_some() {
        return Ok(FrameExit::Return(None));
    }
    match ctx.jit_rt.resume.take() {
        Some(pc) => {
            ctx.jit_rt.left = Some((pc, handlers));
            Ok(FrameExit::Return(None))
        }
        None => Err(VmError::Unsupported),
    }
}

/// The frame an on-stack replacement ([`osr`]) entered, which left its
/// compiled body at a deoptimization exit: the pc its interpreter loop
/// continues at and the handler stack there.
pub(super) fn take_deopt(ctx: &mut Ctx) -> Option<(usize, alloc::vec::Vec<(usize, Reg)>)> {
    ctx.jit_rt.deopt.take()
}

/// Names the expression at fault in the message of the engine-thrown error
/// a compiled helper left pending, made while it ran the op it noted last
/// (`Realm::vm_site`, where its stack was captured), as the interpreter's
/// unwinding does for its own ops (`Realm::patch_thrown_message`).
#[cold]
fn patch_pending_site(ctx: &mut Ctx) {
    if ctx.realm.vm_stack_patch.is_none() {
        return;
    }
    if let Some(VmError::Thrown(v)) = &ctx.jit_pending_fault {
        let (v, site) = (*v, ctx.realm.vm_site);
        ctx.realm.patch_thrown_message(v, site);
    }
}

/// A compiled activation's raw result word as the interpreter's frame
/// outcome.
fn finish_raw(ctx: &mut Ctx, raw: u64) -> Result<FrameExit, VmError> {
    if raw == NanBox::jit_falloff_bits() {
        return Ok(FrameExit::Return(None));
    }
    let nb = NanBox::from_bits(raw);
    if nb.is_jit_throw_sentinel() {
        patch_pending_site(ctx);
        let err = ctx
            .jit_pending_fault
            .take()
            .or_else(|| ctx.jit_pending.take().map(VmError::Thrown))
            .unwrap_or_else(|| {
                VmError::Thrown(vm_error(ctx, "Error", "JIT throw without pending value"))
            });
        // (Thrown in compiled code, at a site not noted: an interpreted
        // caller must not take its own call for where it was thrown.)
        if let VmError::Thrown(v) = &err
            && ctx.realm.vm_throw_at.0 != v.to_bits()
        {
            ctx.realm.vm_throw_at = (v.to_bits(), u32::MAX, 0);
        }
        return Err(err);
    }
    Ok(FrameExit::Return(Some(nb)))
}

/// The call-entry hook (`call_with_inner`, once function `id` is hot): compile
/// it if it is eligible and run it on the activation's register file `regs`
/// (already bound by the caller: parameters, captures, `this`). `None` means
/// "not compiled — interpret it"; the outcome is a return or a proper tail
/// call (`FrameExit::Tail`, which the caller's trampoline makes).
pub(super) fn enter_on_call(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    args: &[NanBox],
    regs: &mut [NanBox],
    ic: &[crate::ic::PropertyCache],
) -> Option<Result<FrameExit, VmError>> {
    let proto = funcs.get(id)?;
    if proto.is_async || proto.is_generator {
        return None;
    }
    if proto.tier.jit().is_none() {
        super::global_mirror::prefill(ctx, proto);
        note_kind_hints(ctx, proto, regs);
    }
    let mut jit = jit_for(funcs, id, ic)?;
    if jit.is_generic() {
        // A call site it could not inline has settled since: recompile
        // first (`JitProto::wants_recompile_on_entry`).
        if jit.wants_recompile_on_entry(u32::try_from(id).unwrap_or(u32::MAX), &|k| {
            could_inline(funcs, k)
        }) && let Some(new) = recompile(ctx, funcs, id, &jit, ic, "recompile/entry")
        {
            jit = new;
        }
        return match run_tiering(ctx, funcs, id, jit, regs, 0, &[], ic, false, false)? {
            Ok(FrameExit::Yield { .. }) => Some(Err(VmError::Unsupported)),
            // A return, or a proper tail call the caller's trampoline makes.
            r => Some(r),
        };
    }
    // The Int/Float tiers model only the parameters (no captures, no `this`, no
    // rest array), and deopt (`None`) on any argument they cannot represent.
    if proto.rest_from.is_some() || proto.n_captures != 0 {
        return None;
    }
    // Arguments past the parameters are unobservable to such a body (it has
    // no `arguments` object), so a callback a built-in passes `(value, index,
    // array)` still runs compiled.
    jit.call_guarded(args.get(..proto.n_params)?)
        .map(|v| Ok(FrameExit::Return(Some(v))))
}

/// [`enter_on_call`] for an async function (hosted): its body compiled (on
/// first use) and run from the start on the activation's register file, to
/// its first `await` (a suspension, as its resumption runs: see
/// [`resume_generator`]) or its end. `None` — not compiled — interprets it.
pub(super) fn enter_async_on_call(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    regs: &mut [NanBox],
    ic: &[crate::ic::PropertyCache],
) -> Option<Result<FrameExit, VmError>> {
    let proto = funcs.get(id)?;
    if !proto.is_async || proto.is_generator {
        return None;
    }
    if proto.tier.jit().is_none() {
        super::global_mirror::prefill(ctx, proto);
    }
    let jit = jit_for(funcs, id, ic)?;
    if !jit.is_generic() {
        return None;
    }
    run_tiering(ctx, funcs, id, jit, regs, 0, &[], ic, false, false)
}

/// Notes the element kinds of the typed-array views `proto`'s activation's
/// registers `regs` hold as it gets compiled (`jit::typed::set_kind_hints`):
/// its accesses of those registers test that kind first.
fn note_kind_hints(ctx: &Ctx, proto: &FnProto, regs: &[NanBox]) {
    let n = proto.n_regs.min(regs.len());
    let hints: alloc::vec::Vec<u8> = regs[..n]
        .iter()
        .map(|&v| {
            ctx.realm
                .typed_kind_of(v)
                .unwrap_or(crate::jit::typed::NO_VIEW)
        })
        .collect();
    if hints.iter().any(|&k| k != crate::jit::typed::NO_VIEW) {
        crate::jit::typed::set_kind_hints(proto, hints);
    }
}

/// On-stack replacement from a hot interpreted loop: `program` is the running
/// body, `regs` its register file, and `target` the loop header the back-edge is
/// about to jump to. If `program` is a function-table body (or its optimized
/// tier, which keeps every pc) that compiles, the rest of the activation runs in
/// native code from `target` — inheriting the frame's `handlers` — and its
/// outcome is returned; `None` means "keep interpreting" (and the caller stops
/// asking for this activation).
pub(super) fn osr(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    program: &[Op],
    regs: &mut [NanBox],
    target: usize,
    handlers: &[(usize, Reg)],
    ic: &[crate::ic::PropertyCache],
) -> Option<Result<FrameExit, VmError>> {
    if mode() == Mode::Off {
        return None;
    }
    let ptr = program.as_ptr();
    let id = funcs
        .iter()
        .position(|f| core::ptr::eq(f.ops.as_ptr(), ptr) && f.ops.len() == program.len())
        .or_else(|| {
            funcs.iter().position(|f| {
                f.tier
                    .body()
                    .is_some_and(|b| core::ptr::eq(b.as_ptr(), ptr) && b.len() == program.len())
            })
        })?;
    let proto = funcs.get(id)?;
    if proto.ops.len() != program.len() {
        return None;
    }
    if proto.tier.jit().is_none() {
        super::global_mirror::prefill(ctx, proto);
        note_kind_hints(ctx, proto, regs);
    }
    let jit: Rc<crate::jit::JitProto> = jit_for(funcs, id, ic)?;
    if !jit.has_entry(target) {
        return None;
    }
    if jit_log_enabled() {
        jit_log(
            id,
            proto,
            &alloc::format!("on-stack replacement at pc {target}"),
        );
    }
    run_tiering(ctx, funcs, id, jit, regs, target, handlers, ic, true, true)
}

/// Resumes the suspended sync generator of function `id` in native code: its
/// register file `regs` (with the resumption's value and kind already bound),
/// from `pc` with its handler stack `handlers` — exactly what the
/// interpreter's run of the frame from there does. `ic` is the body's
/// inline caches; `resumes` the function's resumptions so far. `None`
/// (nothing ran) when the body has no compiled code entered there: interpret
/// it.
#[allow(clippy::too_many_arguments)]
pub(super) fn resume_generator(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    regs: &mut [NanBox],
    pc: usize,
    handlers: &[(usize, Reg)],
    ic: &[crate::ic::PropertyCache],
    resumes: u32,
) -> Option<Result<FrameExit, VmError>> {
    let proto = funcs.get(id)?;
    if proto.tier.jit().is_none() {
        super::global_mirror::prefill(ctx, proto);
    }
    let jit = jit_for(funcs, id, ic)?;
    if !jit.is_generic() || !jit.has_entry(pc) {
        return None;
    }
    // A resumption typically runs a loop's single iteration, whose back-edge
    // poll would be the slow one of an activation that may leave to be
    // recompiled: only one resumption in `RECOMPILE_EVERY` may (each one
    // under `KATAAN_JIT_EXIT_STRESS`), which still recompiles a body whose
    // sites learned more.
    if resumes.is_multiple_of(RECOMPILE_EVERY) || exit_stress() {
        run_tiering(ctx, funcs, id, jit, regs, pc, handlers, ic, true, false)
    } else {
        run_compiled_at(ctx, funcs, &jit, regs, pc, handlers, false, true)
    }
}

/// Whether the `n`th resumption of a generator function's generators is
/// one that may leave its compiled body to be recompiled (see
/// [`resume_generator`]).
pub(super) fn resume_may_recompile(n: u32) -> bool {
    n.is_multiple_of(RECOMPILE_EVERY) || exit_stress()
}

/// The outcome of [`run_generator_body`].
pub(super) enum GenRun {
    /// The body suspended: it yields `value`, and its resumption continues
    /// at `pc` with the sent value in `dst` (its handlers are back in the
    /// caller's vector).
    Yield { value: NanBox, pc: usize, dst: Reg },
    /// Any other end, as the interpreter's frame outcome.
    Exit(Result<FrameExit, VmError>),
    /// The body refused to run (nothing ran).
    Refused,
}

/// A hot generator's resumption that may not leave its compiled body (see
/// [`resume_generator`]): `jit` (a generic body) run from `pc` on the
/// generator's register file and its handler stack `handlers` — at a
/// suspension the body's handlers are moved back into `handlers` (no new
/// vector), and what the body yields is returned without making a frame
/// outcome. Exactly [`run_compiled_at`]'s run otherwise.
pub(super) fn run_generator_body(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    pc: usize,
    handlers: &mut alloc::vec::Vec<(usize, Reg)>,
) -> GenRun {
    run_generator_body_with(ctx, funcs, jit, regs, pc, handlers, false)
}

/// [`run_generator_body`] on `regs` itself — a register file the caller
/// keeps rooted (a running generator's, left in its frame cell: see
/// `gen_fast::run_in_cell`) and sizes to the body's register count — rather
/// than on a window of the register stack, so with no copy in and out. The
/// callees' windows still go on the register stack.
pub(super) fn run_generator_body_in_place(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    pc: usize,
    handlers: &mut alloc::vec::Vec<(usize, Reg)>,
) -> GenRun {
    run_generator_body_with(ctx, funcs, jit, regs, pc, handlers, true)
}

#[inline(always)]
fn run_generator_body_with(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    pc: usize,
    handlers: &mut alloc::vec::Vec<(usize, Reg)>,
    in_place: bool,
) -> GenRun {
    let saved = ctx.jit_funcs.replace(funcs as *const [FnProto]);
    let outer_base = ctx.jit_rt.base;
    let base = ctx.jit_rt.handlers.len();
    ctx.jit_rt.base = base;
    if !handlers.is_empty() {
        ctx.jit_rt.handlers.extend_from_slice(handlers);
    }
    let ctx_ptr = ctx as *mut Ctx as *mut core::ffi::c_void;
    let raw = if in_place {
        let st = stack_of(ctx);
        // (Room for the callees' windows, as a window's own reservation
        // leaves: emitted call sequences that find none take their slow
        // path.)
        // SAFETY: as `run_compiled_at`.
        #[allow(unsafe_code)]
        unsafe {
            reserve(st, STACK_CHUNK);
        }
        let outer = core::mem::replace(&mut ctx.jit_rt.rooted_regs, regs.as_ptr() as usize);
        let raw = jit.call_frame_raw(ctx_ptr, regs, pc);
        ctx.jit_rt.rooted_regs = outer;
        raw
    } else {
        run_generator_window(ctx, jit, regs, pc, ctx_ptr)
    };
    let Some(raw) = raw else {
        ctx.jit_rt.handlers.truncate(base);
        ctx.jit_rt.base = outer_base;
        ctx.jit_funcs = saved;
        return GenRun::Refused;
    };
    if raw == NanBox::jit_exit_bits() {
        if let Some((pc, value, dst)) = ctx.jit_rt.suspended.take() {
            handlers.clear();
            if ctx.jit_rt.handlers.len() > base {
                handlers.extend(ctx.jit_rt.handlers.drain(base..));
            }
            ctx.jit_rt.base = outer_base;
            ctx.jit_funcs = saved;
            return GenRun::Yield { value, pc, dst };
        }
        return GenRun::Exit(left_at(ctx, base, outer_base, saved));
    }
    ctx.jit_rt.handlers.truncate(base);
    ctx.jit_rt.base = outer_base;
    ctx.jit_funcs = saved;
    GenRun::Exit(finish_raw(ctx, raw))
}

/// [`run_generator_body`]'s run on a window of the register stack: `regs`
/// copied in, and back out after the run.
#[inline(always)]
fn run_generator_window(
    ctx: &mut Ctx,
    jit: &crate::jit::JitProto,
    regs: &mut [NanBox],
    pc: usize,
    ctx_ptr: *mut core::ffi::c_void,
) -> Option<u64> {
    let st = stack_of(ctx);
    let n = regs.len().max(jit.n_regs());
    // SAFETY: as `run_compiled_at`.
    #[allow(unsafe_code)]
    let (top, room) = unsafe { ((*st).top, reserve(st, n)) };
    if n <= room {
        // SAFETY: as `run_compiled_at`: `top..top + n` is free stack memory,
        // claimed for exactly this activation.
        #[allow(unsafe_code)]
        let window = unsafe {
            core::ptr::copy_nonoverlapping(regs.as_ptr().cast::<u64>(), top, regs.len());
            let window = core::slice::from_raw_parts_mut(top.cast::<NanBox>(), n);
            window[regs.len()..].fill(NanBox::undefined());
            (*st).top = top.add(n);
            window
        };
        let raw = jit.call_frame_raw(ctx_ptr, window, pc);
        if raw.is_some() {
            regs.copy_from_slice(&window[..regs.len()]);
        }
        // SAFETY: as above; the activation is over.
        #[allow(unsafe_code)]
        unsafe {
            (*st).top = top;
        }
        raw
    } else {
        ctx.jit_rt.off_stack += 1;
        let raw = jit.call_frame_raw(ctx_ptr, regs, pc);
        ctx.jit_rt.off_stack -= 1;
        raw
    }
}

/// [`resume_generator`] for a frame that owns its handler stack: a
/// resumption that may not leave the body runs [`run_generator_body`], whose
/// suspension moves the body's handlers back into `handlers` (handed out in
/// the outcome) instead of making a new vector.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(super) fn resume_frame(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    regs: &mut [NanBox],
    pc: usize,
    handlers: &mut alloc::vec::Vec<(usize, Reg)>,
    ic: &[crate::ic::PropertyCache],
    resumes: u32,
) -> Option<Result<FrameExit, VmError>> {
    let jit = match funcs.get(id)?.tier.jit() {
        Some(Some(j)) if j.is_generic() && !resume_may_recompile(resumes) => j,
        _ => return resume_generator(ctx, funcs, id, regs, pc, handlers, ic, resumes),
    };
    match run_generator_body(ctx, funcs, &jit, regs, pc, handlers) {
        GenRun::Yield { value, pc, dst } => Some(Ok(FrameExit::Yield {
            value,
            pc,
            handlers: core::mem::take(handlers),
            dst,
        })),
        GenRun::Exit(r) => Some(r),
        GenRun::Refused => None,
    }
}

/// How often a generator's resumption may leave its compiled body to be
/// recompiled (see [`resume_generator`]).
const RECOMPILE_EVERY: u32 = 64;

/// Whether a resumption of a generator whose function has been resumed
/// `resumes` times should run compiled code.
pub(super) fn resume_is_hot(resumes: u32) -> bool {
    match mode() {
        Mode::Off => false,
        Mode::Normal => resumes >= RESUME_THRESHOLD,
        Mode::Eager => true,
    }
}

/// Resumptions of a generator function's generators before they run in
/// native code.
const RESUME_THRESHOLD: u32 = 32;

jit_extern! {
/// A sync generator's suspension op in compiled code
/// (`crate::jit::JitSuspendHelper`): `Op::YieldResume` and
/// `Op::GeneratorStart` suspend (recording what is yielded and where the
/// resumption continues, `pc + 1`), and an `Op::YieldDelegate` step runs as
/// its interpreter arm does — a not-done inner result suspends at the op
/// itself (it runs again on resumption), a done one falls through.
///
/// # Safety
/// As [`jit_helper_exec_op`]; `pc` is the op's pc in the function's own
/// numbering.
pub(crate) fn jit_helper_suspend(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    op: *const Op,
    pc: usize,
) -> u64 {
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs) };
    // SAFETY: the calling `JitProto`'s owned bytecode.
    #[allow(unsafe_code)]
    let op = unsafe { &*op };
    match op {
        // (An async function's `await` suspends as a `yield` does: its
        // resumption binds the awaited value to `dst`, or throws there.)
        // The suspended frame keeps no dead register (`suspend_live`).
        Op::YieldResume { dst, src, dead, .. } | Op::Await { dst, src, dead } => {
            ctx.jit_rt.suspended = Suspension::new(pc + 1, regs[*src as usize], *dst);
            dead.clear_known(regs);
            NanBox::jit_exit_bits()
        }
        Op::GeneratorStart { dead } => {
            ctx.jit_rt.suspended = Suspension::new(pc + 1, NanBox::undefined(), 0);
            dead.clear_known(regs);
            NanBox::jit_exit_bits()
        }
        Op::YieldDelegate {
            dst,
            iter,
            next,
            mode,
            dead,
        } => {
            // SAFETY: `jit_funcs` outlives this call.
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            match super::yield_delegate_op(ctx, funcs, regs, *dst, *iter, *next, *mode) {
                Ok(Some(res)) => {
                    ctx.jit_rt.suspended = Suspension::new(pc, res, *dst);
                    dead.clear_known(regs);
                    NanBox::jit_exit_bits()
                }
                Ok(None) => 0,
                Err(e) => {
                    ctx.jit_pending_fault = Some(e);
                    NanBox::jit_throw_bits()
                }
            }
        }
        _ => {
            ctx.jit_pending_fault = Some(VmError::Unsupported);
            NanBox::jit_throw_bits()
        }
    }
}
}

/// Runs function `id`'s compiled body `jit` on `regs` from `entry` with
/// `handlers` (as [`run_compiled`]) as an activation that may leave at a loop
/// header to be recompiled, continuing there in the new code; `ic` is the
/// activation's interpreter caches, if it holds them. `keep`: as
/// [`run_compiled_at`]'s.
///
/// An activation that leaves at a deoptimization exit (`crate::jit::deopt`)
/// continues in the interpreter: here, or — `own_loop`, an on-stack
/// replacement — in the interpreter loop that entered it, which
/// [`take_deopt`] tells where.
#[allow(clippy::too_many_arguments)]
fn run_tiering(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    mut jit: Rc<crate::jit::JitProto>,
    regs: &mut [NanBox],
    entry: usize,
    handlers: &[(usize, Reg)],
    ic: &[crate::ic::PropertyCache],
    keep: bool,
    own_loop: bool,
) -> Option<Result<FrameExit, VmError>> {
    let mut r = run_compiled_at(ctx, funcs, &jit, regs, entry, handlers, true, keep)?;
    // The body left at loop header `pc` to be recompiled: continue there in
    // the function's newest code (the old body, which can always be entered
    // there, if the recompilation failed).
    while let Some((pc, h)) = ctx.jit_rt.left.take() {
        let new = recompile(ctx, funcs, id, &jit, ic, "recompile/leave")
            .unwrap_or_else(|| Rc::clone(&jit));
        // (A recompilation with a larger window may not fit a full stack;
        // the old body, which ran here, does.)
        r = match run_compiled_at(ctx, funcs, &new, regs, pc, &h, true, keep) {
            Some(x) => {
                jit = new;
                x
            }
            None => run_compiled_at(ctx, funcs, &jit, regs, pc, &h, true, keep)?,
        };
    }
    if !own_loop && let Some((pc, h)) = ctx.jit_rt.deopt.take() {
        // (`regs` holds the frame: the exit's sentinel had it copied back.)
        let proto = funcs.get(id)?;
        return Some(super::run_frame_at(
            ctx, funcs, &proto.ops, regs, pc, h, None,
        ));
    }
    Some(r)
}

/// Function `id`'s generic body `old`, compiled again with what its property
/// sites' caches learned (and, for sites it never ran, the interpreter's
/// caches `ic`): the function's code from now on. If another activation
/// already replaced `old`, that newer code. `None` if neither has an entry
/// wherever `old` has (it always does: both are lowered from the same
/// bytecode), or nothing compiled. `why`: what asked for it, for
/// `KATAAN_JIT_CTIME`'s report (`recompile/leave`, `/entry`, `/poll`,
/// `/site`, `/demote`).
fn recompile(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    id: usize,
    old: &Rc<crate::jit::JitProto>,
    ic: &[crate::ic::PropertyCache],
    why: &str,
) -> Option<Rc<crate::jit::JitProto>> {
    let proto = funcs.get(id)?;
    super::global_mirror::prefill(ctx, proto);
    if let Some(Some(cur)) = proto.tier.jit()
        && !Rc::ptr_eq(&cur, old)
    {
        return cur.is_generic().then_some(cur);
    }
    if old.generation() >= crate::jit::MAX_GENERATION {
        return None; // (only under `KATAAN_JIT_EXIT_STRESS`)
    }
    let mut warm = old.runtime_warm();
    if warm.len() < ic.len() {
        warm.resize(ic.len(), None);
    }
    for (w, c) in warm.iter_mut().zip(ic) {
        if w.is_none() {
            *w = c.warm_entry();
        }
    }
    // The callees its call sites settled on, else the interpreter's.
    let mut hints = old.call_hints();
    if hints.len() < ic.len() {
        hints.resize(ic.len(), crate::ic::CalleeHint::None);
    }
    for (h, c) in hints.iter_mut().zip(ic) {
        if *h == crate::ic::CalleeHint::None {
            *h = crate::jit::poly::hint_of(c);
        }
    }
    // (And no speculative version for a loop whose fast version kept
    // leaving it.)
    let cold = cold_call_pcs(proto, &hints, ic);
    // (Its element access feedback: the old body's, and the caches'.)
    let kinds = crate::jit::typed::merge_kinds(old.elem_kinds(), &super::elem_kinds_of(ic));
    // (And what its inlined callees' sites learned.)
    let inl = if crate::jit::inl_warm_enabled() {
        old.inlined_warm()
    } else {
        alloc::vec::Vec::new()
    };
    let prev = INLINED_WARM.with(|iw| core::mem::replace(&mut *iw.borrow_mut(), inl));
    // (And the accessors its inlined callees' property sites called.)
    let prev_acc = INLINED_ACCESSORS
        .with(|ia| core::mem::replace(&mut *ia.borrow_mut(), old.inlined_accessor_hints()));
    let hdr = call_hdr_pcs(funcs, &hints);
    let new = timed_compile(
        proto,
        why,
        |j: &Option<crate::jit::JitProto>| j.as_ref().map_or(0, |j| j.code_len()),
        || {
            crate::jit::typed::with_own_kinds(kinds, || {
                crate::jit::with_entry_poll(!cold.is_empty(), || {
                    crate::jit::with_call_hdr(hdr, || {
                        crate::jit::JitProto::compile_generic_respec(
                            proto,
                            &super::jit_generic_helpers(),
                            &warm,
                            &|f| {
                                funcs
                                    .get(f as usize)
                                    .is_some_and(|p| !(p.is_async && !p.is_generator))
                            },
                            &|pc, _| inline_candidate(funcs, id, &hints, pc),
                            &old.spec_off(),
                            &old.int_demote(),
                        )
                    })
                })
            })
        },
    );
    INLINED_WARM.with(|iw| *iw.borrow_mut() = prev);
    INLINED_ACCESSORS.with(|ia| *ia.borrow_mut() = prev_acc);
    let mut new = new?;
    new.note_cold_calls(&cold);
    new.note_function(id);
    new.set_generation(old.generation() + 1);
    let new = Rc::new(new);
    if jit_log_enabled() {
        jit_log(
            id,
            proto,
            &alloc::format!(
                "recompiled (generation {}, {} bytes at {:#x}, {} calls inlined: {:?})",
                new.generation(),
                new.code_len(),
                new.code_ptr(),
                new.inlined(),
                new.inlined_sites()
            ),
        );
    }
    // The old code stays alive with the function: compiled callers may hold
    // its address.
    register_body(id, &new);
    proto.tier.replace_jit(Rc::clone(&new));
    if let Some(d) = ctx.jit_rt.direct.get_mut(id)
        && let Some(prev) = d.as_mut()
    {
        // (Compiled call sites may still enter the body it replaces: see
        // `direct_retired`.)
        let prev = core::mem::replace(prev, Rc::clone(&new));
        ctx.jit_rt.direct_retired.push(prev);
    }
    retarget(ctx, funcs, id, old, &new);
    Some(new)
}

/// Points the compiled call sites that enter function `id`'s body `old`
/// at its recompilation `new` (`JitProto::retarget_calls`), when the call
/// sequence may enter `new` (as [`fill_call_site`] tests): every body of
/// the function table's functions, and the bodies [`direct_jit`] handed
/// out.
fn retarget(
    ctx: &Ctx,
    funcs: &[FnProto],
    id: usize,
    old: &crate::jit::JitProto,
    new: &Rc<crate::jit::JitProto>,
) {
    let (Some(proto), Ok(fid)) = (funcs.get(id), u32::try_from(id)) else {
        return;
    };
    if new.native_entry().is_none() || new.n_regs() < proto.n_regs {
        return;
    }
    for f in funcs {
        for b in f.tier.bodies() {
            b.retarget_calls(fid, old, new);
        }
    }
    for b in ctx.jit_rt.direct.iter().flatten() {
        b.retarget_calls(fid, old, new);
    }
    for b in &ctx.jit_rt.direct_retired {
        b.retarget_calls(fid, old, new);
    }
}

jit_extern! {
/// The native-call entry's recompilation poll (`GenericHelpers::entry_poll`,
/// `crate::jit::tierup`'s `ENTRY_POLL`): its countdown, the word at `word`,
/// ran out. The function whose code polls is recompiled now if it asks
/// for it (`JitProto::entry_poll`, which sets the next countdown); the
/// activation that polled continues in the old code. Code that is no
/// longer any function's stops polling. Runs no JavaScript, allocates
/// nothing on the heap, never throws: returns `0`.
///
/// # Safety
/// `ctx` the live `Ctx`; `word` the polling body's countdown word.
pub(crate) fn jit_helper_entry_poll(ctx: *mut core::ffi::c_void, word: u64) -> u64 {
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let found = funcs
        .iter()
        .enumerate()
        .find_map(|(id, p)| match p.tier.jit() {
            Some(Some(j)) if j.entry_poll_addr() == word => Some((id, j)),
            _ => None,
        });
    let Some((id, jit)) = found else {
        // SAFETY: the polling body's own countdown word, which only its
        // code (suspended in this call) writes.
        #[allow(unsafe_code)]
        unsafe {
            *(word as *mut u64) = u64::MAX;
        }
        return 0;
    };
    let yes = jit.entry_poll(u32::try_from(id).unwrap_or(u32::MAX), &|k| {
        could_inline(funcs, k)
    });
    if jit_log_enabled() {
        jit_log(
            id,
            &funcs[id],
            &alloc::format!("entry poll: {}", if yes { "recompile" } else { "not yet" }),
        );
    }
    if yes {
        let _ = recompile(ctx, funcs, id, &jit, &[], "recompile/poll");
    }
    0
}
}

jit_extern! {
/// `Op::PushHandler` in compiled code: push `(target, reg)` onto the running
/// activation's handler stack, bounded as the interpreter bounds its own (a
/// catchable `RangeError`, returned as the throw sentinel, on overflow).
///
/// # Safety
/// `ctx` must be the live, otherwise-unborrowed `Ctx` the body was entered with.
pub(crate) fn jit_helper_push_handler(
    ctx: *mut core::ffi::c_void,
    target: u64,
    reg: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let h = &mut ctx.jit_rt;
    if h.handlers.len() - h.base >= ctx.realm.limits.max_handler_depth {
        let e = vm_error(ctx, "RangeError", "Handler stack overflow");
        ctx.jit_pending_fault = Some(VmError::Thrown(e));
        return NanBox::jit_throw_bits();
    }
    // Lossless: the emitter passes a bytecode pc and a register index.
    h.handlers.push((target as usize, reg as Reg));
    0
}
}

jit_extern! {
/// [`jit_helper_push_handler`]'s lean form, which compiled code calls as a
/// leaf: the push, else (the push would overflow) `1` with nothing done,
/// for the full helper to throw. No allocation on the managed heap, no
/// throw.
///
/// # Safety
/// As [`jit_helper_push_handler`].
pub(crate) fn jit_helper_push_handler_fast(
    ctx: *mut core::ffi::c_void,
    target: u64,
    reg: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let h = &mut ctx.jit_rt;
    if h.handlers.len() - h.base >= ctx.realm.limits.max_handler_depth {
        return 1;
    }
    // Lossless: the emitter passes a bytecode pc and a register index.
    h.handlers.push((target as usize, reg as Reg));
    0
}
}

jit_extern! {
/// A natively entered body's handler-stack segment
/// (`crate::jit::GenericHelpers::handler_frame`): with `leave == 0`, open a
/// segment of its own (from the stack's current top) and return the caller's
/// base; otherwise drop what the body left in its segment and restore the
/// caller's base `saved` — what [`run_compiled_at`] does around an
/// interpreter-entered activation.
///
/// # Safety
/// As [`jit_helper_push_handler`].
pub(crate) fn jit_helper_handler_frame(
    ctx: *mut core::ffi::c_void,
    leave: u64,
    saved: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let h = &mut ctx.jit_rt;
    if leave == 0 {
        let outer = h.base;
        h.base = h.handlers.len();
        return outer as u64;
    }
    h.handlers.truncate(h.base);
    h.base = saved as usize;
    0
}
}

jit_extern! {
/// `Op::PopHandler` in compiled code: drop the innermost handler of the running
/// activation (a no-op on an empty stack, as in the interpreter).
///
/// # Safety
/// As [`jit_helper_push_handler`].
pub(crate) fn jit_helper_pop_handler(ctx: *mut core::ffi::c_void, _: u64) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let h = &mut ctx.jit_rt;
    if h.handlers.len() > h.base {
        h.handlers.pop();
    }
    0
}
}

jit_extern! {
/// The throw exit of a compiled body with `try` regions — the interpreter's
/// `handle_throw!`: if the pending fault is a thrown value and the activation
/// has a handler, pop it, bind the value in its register and return its catch pc
/// (the body resumes there); otherwise leave the fault pending and return
/// [`crate::jit::NO_HANDLER`] (the body returns the throw sentinel).
///
/// # Safety
/// As [`jit_helper_exec_op`]: `regs` is the activation's `n_regs`-long register
/// file.
pub(crate) fn jit_helper_unwind(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased for this call.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs) };
    patch_pending_site(ctx);
    if ctx.jit_rt.handlers.len() <= ctx.jit_rt.base {
        return crate::jit::NO_HANDLER;
    }
    // The same precedence `run_compiled` reads the pending fault with.
    let thrown = match ctx.jit_pending_fault.take() {
        Some(VmError::Thrown(v)) => v,
        Some(other) => {
            ctx.jit_pending_fault = Some(other);
            return crate::jit::NO_HANDLER;
        }
        None => match ctx.jit_pending.take() {
            Some(v) => v,
            None => return crate::jit::NO_HANDLER,
        },
    };
    let Some((target, reg)) = ctx.jit_rt.handlers.pop() else {
        return crate::jit::NO_HANDLER; // unreachable: checked above
    };
    match regs.get_mut(reg as usize) {
        Some(slot) => *slot = thrown,
        None => {
            ctx.jit_pending = Some(thrown);
            return crate::jit::NO_HANDLER;
        }
    }
    target as u64
}
}

jit_extern! {
/// The generic-tier helper that validates a global binding for direct access
/// from a compiled loop (`crate::jit::numeric`): for `Op::LoadGlobal`, the
/// address of the global scope's own initialized binding of the name — exactly
/// where [`vm_load_global`]'s first step reads; for `Op::StoreGlobal`, the
/// address of that binding when [`vm_store_global_fast`] would assign it without
/// mirroring the write onto the global object (the binding is plain and
/// initialized, the global object has no
/// like-named own property — and is a global object, `JIT_FLAG_GLOBAL`, whose
/// key changes the global binding epoch tracks) — or, for an op whose compiled
/// code mirrors the write (`super::global_mirror`), when it would mirror it
/// onto a writable data property it can store into directly, whose address it
/// leaves in the op's mirror cache. `0` otherwise. The address
/// stays valid, and the facts true, until Rust code next runs (which alone can
/// add or free a binding, change the realm, or give the global object a
/// property) — and past that for as long as the global binding epoch
/// (`crate::env`) is unchanged, since every such change bumps it. (The scope
/// running when the op executes — a caller's direct eval or `with` body —
/// never matters: a global-environment reference resolves in the global
/// scope. The generic tier's cache, which also starts over in a `catch`
/// handler, relies on this; promoted loops drop the address after a call.)
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with and `op` a
/// pointer into the bytecode the calling `JitProto` owns.
pub(crate) fn jit_helper_global_ref(ctx: *mut core::ffi::c_void, op: u64) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // SAFETY: `op` points into the `JitProto`'s owned bytecode, alive while its
    // code runs.
    #[allow(unsafe_code)]
    let op = unsafe { &*(op as usize as *const Op) };
    // A global write validated by an earlier activation (`StoreRefMemo`):
    // the common case, kept small.
    if let Op::StoreGlobal { cache, .. } = op
        && let Some(p) = store_memo_hit(ctx, cache)
    {
        return p;
    }
    global_ref_slow(ctx, op)
}
}

/// The memo hit of [`global_store_ref`], when there is one: the binding
/// address, with the op's mirror target restored. (The memo is filled only
/// for a write `global_store_ref` validates.)
#[inline(always)]
fn store_memo_hit(ctx: &Ctx, cache: &super::StoreGlobalCache) -> Option<u64> {
    let (e, mg, p, m) = cache.jit_memo.v.get();
    if e != crate::env::global_binding_epoch() {
        return None;
    }
    let (_, global) = ctx.host.as_deref()?.global_env()?;
    if global.as_handle() != Some(mg) {
        return None;
    }
    if m == u64::MAX {
        cache.jit.set(0);
    } else {
        if !cache.jit.on() {
            return None;
        }
        cache.jit.set(m);
    }
    Some(p)
}

/// [`jit_helper_global_ref`] past the write memo.
#[inline(never)]
fn global_ref_slow(ctx: &mut Ctx, op: &Op) -> u64 {
    let p = match op {
        // A module's own top-level binding (`module_binding_ref`).
        Op::LoadGlobal { name, cache, .. } if name.starts_with('\u{1}') => {
            module_binding_ref(ctx, name, cache, false)
        }
        Op::StoreGlobal {
            name,
            strict,
            resolved,
            cache,
            ..
        } if !(*strict && resolved.is_some()) && name.starts_with('\u{1}') => {
            module_binding_ref(ctx, name, &cache.slot, true)
        }
        Op::LoadGlobal { name, cache, .. } => ctx
            .host
            .as_deref()
            .and_then(|host| host.global_scope().jit_binding_ptr(name, cache, false))
            .or_else(|| super::global_obj::jit_load_ref(ctx, name, cache)),
        Op::StoreGlobal {
            name,
            strict,
            resolved,
            cache,
            ..
        } if !(*strict && resolved.is_some()) && !name.starts_with('\u{1}') => {
            global_store_ref(ctx, name, cache)
        }
        _ => None,
    };
    p.map_or(0, |p| p as usize as u64)
}

/// [`jit_helper_global_ref`] of a module-tagged name
/// (`super::split_module_name`): the address of its module's own top-level
/// binding of the name, when that is initialized and — for a write
/// (`plain`) — mutable, exactly where `vm_load_global` reads it and
/// `vm_store_global_fast` assigns it. A module's top-level scope retires
/// such addresses as a root scope does (the global binding epoch, see
/// `crate::env`), and nothing else reads or writes the binding's word.
fn module_binding_ref(
    ctx: &Ctx,
    name: &str,
    cache: &crate::env::SlotCache,
    plain: bool,
) -> Option<*mut NanBox> {
    let (m, plain_name) = super::split_module_name(name)?;
    ctx.host
        .as_deref()?
        .module_scope(m)?
        .jit_binding_ptr(plain_name, cache, plain)
}

/// [`jit_helper_global_ref`] of a `StoreGlobal` of `name`.
fn global_store_ref(
    ctx: &mut Ctx,
    name: &str,
    cache: &super::StoreGlobalCache,
) -> Option<*mut NanBox> {
    // (Read before validating: a validation that bumped it is not memoized
    // as current.)
    let epoch = crate::env::global_binding_epoch();
    let host = ctx.host.as_deref()?;
    let Some((p, g)) = host.global_env().and_then(|(scope, global)| {
        let p = scope.jit_binding_ptr(name, &cache.slot, true)?;
        Some((p, Handle::from_raw(global.as_handle()?)))
    }) else {
        // No plain global-scope binding: an existing writable data property
        // of the global object, written as a binding-less mirror write.
        return super::global_obj::jit_store_ref(ctx, name, cache);
    };
    // Only a global object whose key changes bump the global binding epoch
    // (which the compiled cache holds the answer across calls under).
    let tracked = ctx
        .realm
        .jit_object(g)
        .is_some_and(|o| o.jit_flags() & crate::object::JIT_FLAG_GLOBAL != 0);
    if !tracked {
        return None;
    }
    // A global `let`/`const`/`class` is not the like-named property's binding.
    // (The lexical test, a search of the scope's lexical names, only matters
    // for a name the global object owns: asked second, as most such writes
    // are a script's `let` counter's, run once per activation.)
    if !super::global_owns_cached(&ctx.realm, g, name, cache)
        || ctx
            .host
            .as_deref()
            .and_then(|h| h.global_env())
            .is_some_and(|(scope, _)| scope.has_lexical(name))
    {
        cache.jit.set(0);
        cache
            .jit_memo
            .v
            .set((epoch, g.to_raw(), p as usize as u64, u64::MAX));
        return Some(p);
    }
    // A global `var`: the write also goes to the global object's property,
    // when the op's code mirrors it (`super::global_mirror`).
    if !cache.jit.on() {
        return None;
    }
    let m = ctx.realm.jit_data_ptr(g, name)?;
    cache.jit.set(m as usize as u64);
    cache
        .jit_memo
        .v
        .set((epoch, g.to_raw(), p as usize as u64, m as usize as u64));
    Some(p)
}

jit_extern! {
/// `Math.f(x)` for an `Op::CallMethod` of one argument at `op`: the result
/// bits when `recv`'s own `key` is still the built-in `Math` function and `x` a
/// Number (`math_fast::call`, the interpreter's own shortcut: then the call has
/// no other effect), else the throw sentinel, on which the compiled code runs
/// the op through the interpreter instead (nothing has happened yet).
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with and `op` a
/// pointer into the bytecode the calling `JitProto` owns.
pub(crate) fn jit_helper_math1(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    x: u64,
    op: u64,
) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &*(ctx as *const Ctx) };
    // SAFETY: `op` points into the `JitProto`'s owned bytecode, alive while its
    // code runs.
    #[allow(unsafe_code)]
    let op = unsafe { &*(op as usize as *const Op) };
    let Op::CallMethod { key, .. } = op else {
        return NanBox::jit_throw_bits();
    };
    super::math_fast::call(
        &ctx.realm,
        NanBox::from_bits(recv),
        key,
        &[0],
        &[NanBox::from_bits(x)],
    )
    .map_or(NanBox::jit_throw_bits(), NanBox::to_bits)
}
}

jit_extern! {
/// Records an inline `Math.f(x)` site's proof that `recv`'s method is the
/// built-in `native` (`crate::jit::MethodSite::fill_math`, a pure read of
/// the receiver's chain that watches its links), which later activations
/// then take with no walk. Returns 0.
///
/// # Safety
/// As [`jit_helper_site_fill`].
pub(crate) fn jit_helper_math_memo(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    site: u64,
    native: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            &mut *(site as usize as *mut crate::jit::MethodSite),
        )
    };
    if ctx.host.is_some()
        && let Some(h) = NanBox::from_bits(recv).as_handle()
        && let Ok(native) = u16::try_from(native)
    {
        site.fill_math(&mut ctx.realm, Handle::from_raw(h), native);
    }
    0
}
}

jit_extern! {
/// Records where a method site's key is found on `recv`
/// (`crate::jit::MethodSite::fill`, a pure read of the receiver's chain) so
/// the site's inline chain cache hits next time — for compiled code that
/// computes a built-in `Math.f(x)` inline after finding the method there.
/// Returns 0.
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with and `site`
/// the calling `JitProto`'s method site for the call.
pub(crate) fn jit_helper_site_fill(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    site: u64,
    _unused: u64,
) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`,
    // and the site is the calling `JitProto`'s (touched only by this helper
    // while it runs).
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            &mut *(site as usize as *mut crate::jit::MethodSite),
        )
    };
    if ctx.host.is_some()
        && let Some(h) = NanBox::from_bits(recv).as_handle()
    {
        site.fill(&mut ctx.realm, Handle::from_raw(h));
    }
    0
}
}

jit_extern! {
/// A direct built-in call site's miss (`crate::jit::direct_call`): refills
/// the site's memo of the receiver `recv`'s own method and proves it the
/// built-in of kind `kind` (`MethodSite::fill_direct`). Returns `0`; runs no
/// code and allocates nothing.
///
/// # Safety
/// As [`jit_helper_site_fill`].
pub(crate) fn jit_helper_direct_fill(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    site: u64,
    kind: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            &mut *(site as usize as *mut crate::jit::MethodSite),
        )
    };
    if ctx.host.is_some()
        && let Some(h) = NanBox::from_bits(recv).as_handle()
    {
        let h = Handle::from_raw(h);
        if kind as u8 == crate::jit::direct_call::K_PROTO_HAS_OWN {
            site.fill_direct_chain(&mut ctx.realm, h);
        } else {
            site.fill_direct(&mut ctx.realm, h, |realm, v| {
                super::native_call::direct_proves(realm, v, kind as u8)
            });
        }
    }
    0
}
}

jit_extern! {
/// A direct built-in call (`crate::jit::direct_call`) of kind `kind` on the
/// argument values `a0`, `a1`, at a site that proved its method that
/// built-in: the result's bits, or the throw sentinel (which it never
/// returns otherwise) when the general call must make it — having done
/// nothing. Runs no code, allocates nothing and never throws.
///
/// # Safety
/// As [`jit_helper_site_fill`].
pub(crate) fn jit_helper_direct_call(
    ctx: *mut core::ffi::c_void,
    kind: u64,
    a0: u64,
    a1: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    super::native_call::direct_run(
        &mut ctx.realm,
        kind as u8,
        NanBox::from_bits(a0),
        NanBox::from_bits(a1),
    )
    .map_or(NanBox::jit_throw_bits(), NanBox::to_bits)
}
}

jit_extern! {
/// [`jit_helper_direct_call`] for a direct `Object.hasOwn(o, k)` at the
/// method site `site`, which also notes an answer the site's compiled code
/// can then give itself (`MethodSite::note_own_key`).
///
/// # Safety
/// As [`jit_helper_site_fill`].
pub(crate) fn jit_helper_direct_has_own(
    ctx: *mut core::ffi::c_void,
    o: u64,
    k: u64,
    site: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            &mut *(site as usize as *mut crate::jit::MethodSite),
        )
    };
    let (o, k) = (NanBox::from_bits(o), NanBox::from_bits(k));
    match super::native_call::direct_run(&mut ctx.realm, crate::jit::direct_call::K_HAS_OWN, o, k) {
        Some(r) => {
            site.note_own_key(&ctx.realm, o, k, r);
            r.to_bits()
        }
        None => NanBox::jit_throw_bits(),
    }
}
}

jit_extern! {
/// `Op::ToStr` (`lazy` zero) or `Op::ToStrLazy` of `v` when that runs no code:
/// a string is itself, and a primitive is its text (`ToStr`) or itself
/// (`ToStrLazy`, whose `Concat` makes the text). `0`, having done nothing, for
/// any other value (and for a `+0` a lazy op keeps: its op does that too).
pub(crate) fn jit_helper_to_str(
    ctx: *mut core::ffi::c_void,
    v: u64,
    lazy: u64,
    _unused: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let value = NanBox::from_bits(v);
    match value.as_handle() {
        Some(h) if ctx.realm.is_string_handle(Handle::from_raw(h)) => v,
        Some(_) => 0,
        None if lazy != 0 => v,
        None => NanBox::handle(ctx.realm.new_primitive_string(value).to_raw()).to_bits(),
    }
}
}

jit_extern! {
/// `x instanceof f` (an `Op::Relational` with `instanceof`) when the
/// interpreter arm's fast path decides it (`instance_of_fast`: `f` a VM
/// closure with the default `[[HasInstance]]`, `x`'s chain ordinary): the
/// boolean's bits; `0`, having done nothing observable, for anything else
/// (the op itself runs). Runs no JavaScript and never throws.
///
/// With `memo` (the address of the site's three-word memo,
/// `crate::jit::instof`, else `0`), an answer also records `f`, its
/// `prototype` and the prototype epoch there, `f` watched first.
pub(crate) fn jit_helper_instance_of(
    ctx: *mut core::ffi::c_void,
    x: u64,
    f: u64,
    memo: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let r = super::instance_of_fast(&mut ctx.realm, NanBox::from_bits(x), NanBox::from_bits(f));
    if memo != 0 && r.is_some() {
        instance_of_memo_fill(&mut ctx.realm, NanBox::from_bits(f), memo);
    }
    r.map_or(0, |r| NanBox::boolean(r).to_bits())
}
}

/// Records in the memo at `memo` (`crate::jit::instof`) that `f`, a VM
/// closure `instance_of_fast` just answered for (the default
/// `[[HasInstance]]`), holds its `prototype` as a data property at an
/// address of its auxiliary object (shaped, no accessors), as of the
/// prototype epoch read after watching `f` and that object: any change to
/// their layout (an own `@@hasInstance` added, `prototype` deleted or made an
/// accessor, the object's slots moved) or to `f`'s `[[Prototype]]` retires
/// the stamp, while the value at the address is read live. Nothing in a
/// multi-realm run (which `instance_of_fast`'s memo does not serve either).
fn instance_of_memo_fill(realm: &mut crate::realm::Realm, f: NanBox, memo: u64) {
    if realm.in_created_realm {
        return;
    }
    let Some(fh) = f.as_handle().map(Handle::from_raw) else {
        return;
    };
    if !matches!(realm.instance_of_target(fh), Some(Some(_))) {
        return;
    }
    let Some(aux) = realm.jit_aux_of(fh) else {
        return;
    };
    let Some(ptr) = realm.jit_object(aux).and_then(|o| {
        if !o.has_no_accessors() {
            return None;
        }
        let slot = o.shaped_shape()?.lookup("prototype")?;
        o.jit_slot_ptr(slot)
    }) else {
        return;
    };
    realm.watch_cell(fh.to_raw());
    let stamp = crate::object::proto_epoch();
    // SAFETY: `memo` addresses three words of the calling body's persistent
    // array (`global_persist::Persist::with_extra`), alive while its code
    // runs, which only that code (suspended in this call) and this helper
    // touch.
    #[allow(unsafe_code)]
    unsafe {
        let w = memo as usize as *mut u64;
        *w = f.to_bits();
        *w.add(1) = ptr as usize as u64;
        *w.add(2) = stamp;
    }
}

jit_extern! {
/// `Op::SwitchStr` at `op` of the discriminant `v`: the index of the first
/// case whose literal is `v`'s contents, `-1` for none, as a Number's bits
/// (what its interpreter arm writes). Reads the heap only: no allocation, no
/// throw, no JavaScript.
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with and `op` a
/// pointer into the bytecode the calling `JitProto` owns.
pub(crate) fn jit_helper_switch_str(
    ctx: *mut core::ffi::c_void,
    v: u64,
    op: u64,
    _unused: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx, op) = unsafe { (&*(ctx as *const Ctx), &*(op as usize as *const Op)) };
    let i = match op {
        Op::SwitchStr { table, memo, .. } => {
            ctx.realm
                .string_switch_index_memo(NanBox::from_bits(v), table, memo)
        }
        _ => None,
    };
    NanBox::number(i.map_or(-1.0, f64::from)).to_bits()
}
}

jit_extern! {
/// An inline `Map`/`Set` lookup's out-of-line probe (`crate::jit::coll`):
/// `Map.prototype.get` (`op` 0), `Map.prototype.has` (1) or
/// `Set.prototype.has` (2) of `key` on the strong collection `recv`, whose
/// method the compiled code proved that built-in and whose kind it checked
/// (`Realm::coll_fast`, which may build the collection's hash index). The
/// result's bits, or the hole's when it is not served here. Runs no code.
pub(crate) fn jit_helper_coll_lookup(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    key: u64,
    op: u64,
) -> u64 {
    use crate::realm::coll_fast::CollOp;
    // SAFETY: see `jit_helper_site_fill` — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let op = match op {
        0 => CollOp::MapGet,
        1 => CollOp::MapHas,
        _ => CollOp::SetHas,
    };
    NanBox::from_bits(recv)
        .as_handle()
        .and_then(|h| {
            ctx.realm.coll_fast(
                Handle::from_raw(h),
                op,
                NanBox::from_bits(key),
                NanBox::undefined(),
            )
        })
        .unwrap_or(NanBox::hole())
        .to_bits()
}
}

jit_extern! {
/// An inline `Map`/`Set` update's out-of-line write (`crate::jit::coll`):
/// `Map.prototype.set(key, val)`, `Set.prototype.add(key)` (`val` is the
/// key) or the kind's `delete(key)` (`val` is the hole) on the strong
/// collection `recv`, whose method the compiled code proved that built-in
/// and whose kind it checked (`Realm::coll_fast`, which may build the
/// collection's hash index and does the write barrier). The result's bits,
/// or the hole's when it is not served here. Runs no code.
pub(crate) fn jit_helper_coll_write(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    key: u64,
    val: u64,
) -> u64 {
    use crate::realm::coll_fast::CollOp;
    // SAFETY: see `jit_helper_site_fill` — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let Some(h) = NanBox::from_bits(recv).as_handle().map(Handle::from_raw) else {
        return NanBox::hole().to_bits();
    };
    let Some(is_set) = ctx.realm.collection_kind(h) else {
        return NanBox::hole().to_bits();
    };
    let val = NanBox::from_bits(val);
    let op = match (val.is_hole(), is_set) {
        (true, false) => CollOp::MapDelete,
        (true, true) => CollOp::SetDelete,
        (false, false) => CollOp::MapSet,
        (false, true) => CollOp::SetAdd,
    };
    ctx.realm
        .coll_fast(h, op, NanBox::from_bits(key), val)
        .unwrap_or(NanBox::hole())
        .to_bits()
}
}

jit_extern! {
/// Proves (or finds it cannot) what an inline `s.charCodeAt(i)` relies on:
/// see [`MethodSite::set_str_proof`](crate::jit::MethodSite::set_str_proof).
pub(crate) fn jit_helper_str_proof(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    site: u64,
    _unused: u64,
) -> u64 {
    // SAFETY: as `jit_helper_site_fill`.
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            &mut *(site as usize as *mut crate::jit::MethodSite),
        )
    };
    if let Some(acc) = crate::nbexec::dv_access_for(site.key().as_bytes()) {
        // An inline `DataView` accessor's memo (`crate::jit::dataview`):
        // `1` when filled for `recv`, so the access is retried.
        return u64::from(
            ctx.host.is_some()
                && NanBox::from_bits(recv).as_handle().is_some_and(|h| {
                    super::native_call::prove_dataview(
                        &mut ctx.realm,
                        site,
                        Handle::from_raw(h),
                        acc,
                    )
                }),
        );
    }
    if matches!(site.key(), "get" | "has" | "set" | "add" | "delete") {
        // An inline `Map`/`Set` lookup's or update's proof (`crate::jit::coll`): `1`
        // when made, so the lookup is retried.
        return u64::from(
            ctx.host.is_some()
                && NanBox::from_bits(recv).as_handle().is_some_and(|h| {
                    super::native_call::prove_coll(&mut ctx.realm, site, Handle::from_raw(h))
                }),
        );
    }
    if super::native_call::str_call_code(site.key()).is_some() {
        return u64::from(super::native_call::prove_str_method(&mut ctx.realm, site));
    }
    if super::array_hof::hof_for(site.key().as_bytes()).is_some() {
        super::native_call::prove_array_hof(&mut ctx.realm, site);
    } else if site.key() == "push" {
        super::native_call::prove_array_push(&mut ctx.realm, site);
    } else if site.key() == "pop" {
        super::native_call::prove_array_pop(&mut ctx.realm, site);
    } else if site.key() == "shift" {
        super::native_call::prove_array_shift(&mut ctx.realm, site);
    } else {
        super::native_call::prove_char_code_at(&mut ctx.realm, site);
    }
    0
}
}

jit_extern! {
/// `Op::NewObject` from compiled code: a fresh ordinary object's handle bits
/// (exactly the interpreter arm, which cannot fail). It allocates and runs no
/// JavaScript.
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with.
pub(crate) fn jit_helper_new_object(
    ctx: *mut core::ffi::c_void,
    _unused: u64,
) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    NanBox::handle(ctx.realm.new_object().to_raw()).to_bits()
}
}

jit_extern! {
/// `Op::InitFnPrototype` of the closure `f` compiled code has just made
/// inline (in the main realm of a single-realm run, so with no auxiliary
/// object): what the interpreter arm does, without the one-op dispatch.
///
/// # Safety
/// As [`jit_helper_new_object`].
pub(crate) fn jit_helper_owe_fn_proto(ctx: *mut core::ffi::c_void, f: u64) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    if let Some(fh) = NanBox::from_bits(f).as_handle().map(Handle::from_raw)
        && !ctx.realm.defer_fresh_vm_fn_prototype(fh)
    {
        super::init_fn_prototype(&mut ctx.realm, fh);
    }
    0
}
}

jit_extern! {
/// `Op::NewArrayFrom` (and a small `Op::NewArray`) from compiled code: the
/// array literal, written to the op's destination register — exactly the
/// interpreter arm, without the one-op dispatch. Any other op (an `Op::NewArray`
/// past the length cap) is [`jit_helper_exec_op`]'s.
///
/// # Safety
/// As [`jit_helper_exec_op`].
pub(crate) fn jit_helper_new_array(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    op: *const Op,
) -> u64 {
    // SAFETY: `op` points into the `JitProto`'s owned bytecode, alive while its
    // code runs.
    #[allow(unsafe_code)]
    let op_ref = unsafe { &*op };
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`,
    // and `regs` the activation's `n_regs`-long register file (`NanBox` is
    // `repr(transparent)` over `u64`), live and unaliased for this call.
    #[allow(unsafe_code)]
    let (cx, file) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs),
        )
    };
    let (dst, vals) = match op_ref {
        Op::NewArrayFrom { dst, elems } => {
            let h = cx
                .realm
                .new_array_from_iter(elems.iter().map(|r| file[*r as usize]));
            file[*dst as usize] = NanBox::handle(h.to_raw());
            return 0;
        }
        Op::NewArray { dst, len } if *len <= cx.realm.limits.max_array_len => {
            (*dst, alloc::vec![NanBox::undefined(); *len])
        }
        // A regular expression literal's new object: the interpreter arm.
        Op::NewRegExp {
            dst,
            source,
            flags,
            lend,
        } => {
            if let Some(h) = cx.realm.new_regexp_literal(source, flags, *lend) {
                file[*dst as usize] = NanBox::handle(h.to_raw());
                return 0;
            }
            file[*dst as usize] = match super::with_host(cx, |h| h.new_regexp(source, flags)) {
                Some(v) => v,
                None => NanBox::handle(cx.realm.new_regexp(source, flags).to_raw()),
            };
            return 0;
        }
        _ => return jit_helper_exec_op(ctx, regs, n_regs, op),
    };
    file[dst as usize] = NanBox::handle(cx.realm.new_array(vals).to_raw());
    0
}
}

jit_extern! {
/// The generic-tier helper that runs one bytecode op — any op without a native
/// lowering — through the interpreter itself, on the body's register file. The
/// op is run as a one-op program, which is exact for every op the tier accepts:
/// those touch only the register file and the context, never the frame's pc or
/// handler stack (`crate::jit::lower_nbvm_generic` refuses the ones that do). A
/// fault is stashed in `ctx.jit_pending_fault` and the throw sentinel returned.
///
/// # Safety
/// `ctx` must be the live `Ctx` (with `jit_funcs` set) the compiled body was
/// entered with, `regs` its `n_regs`-long register file, and `op` a pointer into
/// the bytecode the calling `JitProto` owns. The reentrancy is single-threaded:
/// the native caller holds no Rust borrow of either while this runs.
/// `Op::IterNext` in compiled code (the exec-op ABI): a `for-of` step over
/// a hot VM generator resumes it directly (`gen_fast::jit_for_of_step`);
/// any other step is exactly the interpreter arm's.
///
/// # Safety
/// As [`jit_helper_exec_op`].
pub(crate) fn jit_helper_iter_next(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    op: *const Op,
) -> u64 {
    // SAFETY: the calling `JitProto`'s owned bytecode.
    #[allow(unsafe_code)]
    let Op::IterNext {
        dst,
        done,
        iter,
        next,
    } = (unsafe { &*op })
    else {
        return jit_helper_exec_op(ctx, regs, n_regs, op);
    };
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs) };
    let (dst, done, iter, next) = (*dst, *done, *iter, *next);
    // A by-index iteration (`iter_fast`; an array's that compiled code did
    // not step inline, or a string's): its step, with nothing else tried.
    if regs[iter as usize].is_number() {
        return match super::iter_fast::step(ctx, regs, done, iter) {
            Ok(v) => {
                regs[dst as usize] = v.unwrap_or(NanBox::undefined());
                0
            }
            Err(e) => {
                ctx.jit_pending_fault = Some(e);
                NanBox::jit_throw_bits()
            }
        };
    }
    // A built-in Set/Map (or snapshot) iterator whose `next` is the one the
    // last such step confirmed (`nbexec::builtin_iter_next`): the step that
    // `vm_iter_step` would come to, with no generator test first.
    let (it, nx) = (regs[iter as usize], regs[next as usize]);
    if it.as_handle().is_some()
        && nx.to_bits() == ctx.realm.coll_iter_next
        && regs[done as usize].as_boolean() != Some(true)
        && let Some(step) = crate::nbexec::coll_iter_step_lean(&mut ctx.realm, it)
            .or_else(|| crate::nbexec::realm_builtin_iter_step(&mut ctx.realm, nx, it))
    {
        if step.is_none() {
            regs[done as usize] = NanBox::boolean(true);
        }
        regs[dst as usize] = step.unwrap_or(NanBox::undefined());
        return 0;
    }
    // (A step that may run code: where this activation is, for a stack
    // trace made under it.)
    // SAFETY: the calling `JitProto`'s owned bytecode.
    #[allow(unsafe_code)]
    note_jit_site(ctx, funcs, regs.as_mut_ptr().cast(), unsafe { &*op });
    let r = match super::gen_fast::jit_for_of_step(ctx, funcs, regs, done, iter, next) {
        Some(r) => r,
        None => super::vm_iter_step(ctx, funcs, regs, done, iter, next),
    };
    match r {
        Ok(v) => {
            regs[dst as usize] = v.unwrap_or(NanBox::undefined());
            0
        }
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

jit_extern! {
/// A compiled string literal's first evaluation (`Op::NewString`, see
/// `crate::realm::LitCells`), with the exec-op ABI plus the body's literal
/// table (`cells`) and the site's word in it (`index`): the literal's String,
/// written to its register and kept in the word, which the code loads from
/// then on. Never throws.
///
/// # Safety
/// As [`jit_helper_exec_op`]; `cells` must be `Rc::as_ptr` of the body's
/// live `LitCells` (the body's `JitProto` holds it while its code runs).
pub(crate) fn jit_helper_lit_string(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cells: *mut core::ffi::c_void,
    index: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: as `jit_helper_exec_op`; `cells` came from `Rc::as_ptr` of a
    // table whose owner is alive, so taking one more strong count for the
    // duration of this call is sound.
    #[allow(unsafe_code)]
    let (ctx, regs, op, cells) = unsafe {
        let p = cells.cast_const().cast::<crate::realm::LitCells>();
        Rc::increment_strong_count(p);
        (
            &mut *(ctx_raw as *mut Ctx),
            core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs),
            &*op_raw,
            Rc::from_raw(p),
        )
    };
    match op {
        Op::NewString { dst, value } => {
            regs[*dst as usize] = ctx.realm.fill_lit_cell(&cells, index as usize, value);
        }
        // A BigInt literal (`crate::jit::lit_site`): one cell for the site.
        Op::NewBigInt { dst, value } => {
            let v = NanBox::handle(ctx.realm.new_bigint((**value).clone()).to_raw());
            ctx.realm.fill_lit_word(&cells, index as usize, v);
            regs[*dst as usize] = v;
        }
        _ => {}
    }
    0
}
}

jit_extern! {
/// A compiled `for-in` loop's `Op::EnumKeys` (`crate::jit::forin`), with the
/// exec-op ABI plus its `ForInSite` (`site`): a memoized key list's array
/// (its interpreter arm's first step), the site then holding the list's key
/// table, else (the site holding none) the interpreter's op.
///
/// # Safety
/// As [`jit_helper_exec_op`]; `site` must be the body's live `ForInSite`.
pub(crate) fn jit_helper_enum_keys(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    {
        // SAFETY: as `jit_helper_exec_op`; these borrows end before it runs.
        #[allow(unsafe_code)]
        let (ctx, regs, op, site) = unsafe {
            (
                &mut *(ctx_raw as *mut Ctx),
                core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs),
                &*op_raw,
                &*site.cast_const().cast::<crate::realm::ForInSite>(),
            )
        };
        // The table the site holds, when it still is the object's.
        if let Op::EnumKeys { dst, obj } = op
            && let Some(h) = regs[*obj as usize].as_handle()
            && ctx.host.is_some()
            && let Some(keys) = site
                .held()
                .as_deref()
                .and_then(|t| ctx.realm.for_in_table_hit(Handle::from_raw(h), t))
        {
            regs[*dst as usize] = keys;
            return 0;
        }
        if let Op::EnumKeys { dst, obj } = op
            && ctx.host.is_some()
            && let Some(h) = regs[*obj as usize].as_handle()
            && let Some((keys, table)) = ctx.realm.for_in_cached_table(Handle::from_raw(h))
        {
            if let Some(t) = &table
                && t.shape_word.get() == 0
            {
                t.shape_word.set(crate::jit::shape_word(t.shape()));
            }
            site.hold(table);
            regs[*dst as usize] = keys;
            return 0;
        }
        site.hold(None);
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}
}

jit_extern! {
/// A fused `typeof v === 'lit'` (`crate::jit::typeof_test`) whose operand
/// the word alone does not decide: `op` is the `TypeOf`, directly followed
/// by the `StrEqConst` that alone reads its result. Stores that compare's
/// boolean — `typeof`'s name of the value, compared with the literal byte
/// for byte (two Strings are equal under `==` exactly when under `===`) —
/// without making the name's String. Never throws (`typeof` runs no code).
///
/// # Safety
/// As [`jit_helper_exec_op`]; `op` is followed by its pair in the same
/// bytecode.
pub(crate) fn jit_helper_typeof_test(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    op: *const Op,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx_ref, regs_ref, pair) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs),
            (&*op, &*op.add(1)),
        )
    };
    if let (
        Op::TypeOf { dst: t, a: v },
        Op::StrEqConst {
            dst: d,
            src,
            lit,
            kind,
        },
    ) = pair
        && src == t
    {
        let name = ctx_ref.realm.type_of_value(regs_ref[*v as usize]);
        let eq = name.as_bytes() == lit.as_slice();
        regs_ref[*d as usize] = NanBox::boolean(eq != (kind & super::STR_EQ_NEGATE != 0));
        return 0;
    }
    // (Not the fused pair: both ops, as the interpreter runs them.)
    let r = jit_helper_exec_op(ctx, regs, n_regs, op);
    if r != 0 {
        return r;
    }
    // SAFETY: as above.
    #[allow(unsafe_code)]
    jit_helper_exec_op(ctx, regs, n_regs, unsafe { op.add(1) })
}
}

/// Places the innermost frame of the engine-thrown error `e` (made while a
/// compiled property helper ran the op whose inline cache is at `cache`) at
/// that op — the interpreter's unwinding does as much for its own ops.
#[cold]
pub(crate) fn patch_cache_throw(ctx: &mut Ctx, funcs: &[FnProto], cache: usize, e: &VmError) {
    let VmError::Thrown(v) = e else {
        return;
    };
    if ctx.realm.vm_stack_patch.is_none() {
        return;
    }
    // The body owning the cache: the innermost record's function's, or one
    // a compiled caller entered with no record.
    let own = ctx
        .realm
        .vm_frames
        .last()
        .and_then(|f| funcs.get(f.func as usize))
        .map(|p| p.tier.bodies())
        .unwrap_or_default();
    let found = own
        .into_iter()
        .chain(live_bodies())
        .find_map(|j| Some((j.cache_site_pc(cache)?, j.bytecode_span()?.0)));
    if let Some((body_pc, lo)) = found {
        let op = lo + body_pc * core::mem::size_of::<Op>();
        ctx.realm.patch_stack_site(*v, (op as u64) | 1);
    }
}

/// [`note_jit_site`] from a helper's raw context, before the helper takes
/// its own borrow of it.
fn note_jit_site_raw(ctx: *mut core::ffi::c_void, regs: *mut u64, op: &Op) {
    // SAFETY: the helper's live `Ctx`, not otherwise borrowed: this borrow
    // ends before the helper takes its own.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let Some(funcs) = ctx.jit_funcs else {
        return;
    };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe { &*funcs };
    note_jit_site(ctx, funcs, regs, op);
}

/// Notes the op `op` compiled code hands back as where the innermost
/// activation is (`Realm::vm_site`): its address, tagged (see
/// [`crate::realm::FrameRec::site`]), which a stack capture maps to the
/// function and pc — and the inlined activations — it belongs to through
/// the bodies registered as they were compiled ([`resolve_op_site`]); and
/// that activation's register window `regs` (`Realm::vm_site_regs`), where
/// the capture finds the receivers of the calls it inlined.
#[inline]
fn note_jit_site(ctx: &mut Ctx, _funcs: &[FnProto], regs: *mut u64, op: &Op) {
    ctx.realm.vm_site = (core::ptr::from_ref(op) as usize as u64) | 1;
    ctx.realm.vm_site_regs = regs as u64;
}

/// The activations an op of compiled code at address `addr` (a tagged site
/// word's) runs in, innermost first, as `(function id, pc)`: the inlined
/// callees whose op it is, then the function whose body it is. `None` for
/// an op of no registered body.
pub(crate) fn resolve_op_site(addr: usize) -> Option<alloc::vec::Vec<(u32, usize)>> {
    let (lo, _, func, j) = registered_body(addr)?;
    let mut chain = j.inline_chain((addr - lo) / core::mem::size_of::<Op>());
    if let Some(last) = chain.last_mut() {
        last.0 = func;
    }
    Some(chain)
}

std::thread_local! {
    /// The compiled generic bodies of this thread by their bytecode's
    /// address range (start → end, function id, body), for
    /// [`resolve_op_site`].
    #[allow(clippy::type_complexity)]
    static BODIES: core::cell::RefCell<
        alloc::collections::BTreeMap<usize, (usize, u32, alloc::rc::Weak<crate::jit::JitProto>)>,
    > = const { core::cell::RefCell::new(alloc::collections::BTreeMap::new()) };
}

/// Registers `j`, a compiled body of function `id`, for [`resolve_op_site`]
/// (a stack trace maps its handed-back ops to their function and pc). The
/// entries of bodies freed since are dropped as the registry grows, and at
/// once those whose range the new body's bytecode now occupies: a freed
/// body's entry starting inside a live body's range would otherwise be the
/// nearest one below that body's later ops, which then resolved to
/// nothing (frames without a position, depending on where the allocator
/// placed the bytecode).
pub(super) fn register_body(id: usize, j: &Rc<crate::jit::JitProto>) {
    let Some((lo, hi)) = j.bytecode_span() else {
        return;
    };
    let id = u32::try_from(id).unwrap_or(u32::MAX);
    BODIES.with(|b| {
        let mut b = b.borrow_mut();
        if b.get(&lo)
            .is_some_and(|e| e.1 == id && e.0 == hi && e.2.strong_count() > 0)
        {
            return;
        }
        if b.len() >= 64 && b.len().is_power_of_two() {
            b.retain(|_, e| e.2.strong_count() > 0);
        }
        // (Live bodies' bytecode never overlaps: those are freed bodies'.)
        let stale: alloc::vec::Vec<usize> = b
            .range(..hi)
            .filter(|(_, e)| e.0 > lo)
            .map(|(&k, _)| k)
            .collect();
        for k in stale {
            b.remove(&k);
        }
        b.insert(lo, (hi, id, Rc::downgrade(j)));
    });
}

/// Where the compiled bodies of function `caller` entered function `callee`
/// with a compiled native call (which notes no site): their call op that
/// has (`None` when there is none) — its pc in `caller`'s bytecode when
/// every such op is at one (`None` for one a callee's body inlined there),
/// its site word when there is one such op, and what a stack trace reads
/// of it (the body's window size, a method call's receiver register,
/// whether it constructs).
pub(crate) fn caller_site(caller: u32, callee: u32) -> Option<super::stack_trace::CallerSite> {
    let bodies: alloc::vec::Vec<Rc<crate::jit::JitProto>> = BODIES.with(|b| {
        b.borrow()
            .values()
            .filter(|e| e.1 == caller)
            .filter_map(|e| e.2.upgrade())
            .collect()
    });
    let mut out: Option<super::stack_trace::CallerSite> = None;
    let mut pc_ok = true;
    for j in bodies {
        let lo = j.bytecode_span().map(|s| s.0);
        for body_pc in j.call_pcs_to(callee) {
            let pc = j.orig_pc(body_pc);
            let pc = (pc != usize::MAX).then(|| u32::try_from(pc).ok()).flatten();
            let word = lo.map_or(0, |lo| {
                (lo + body_pc * core::mem::size_of::<Op>()) as u64 | 1
            });
            match &mut out {
                None => {
                    let (recv, construct) = match j.ops().get(body_pc) {
                        Some(
                            Op::CallMethod { recv, .. }
                            | Op::CallWithMethod { recv, .. }
                            | Op::CallSpread { this: recv, .. }
                            | Op::CallSpreadPlain { this: recv, .. }
                            | Op::CallSpreadMid { this: recv, .. },
                        ) => (Some(*recv), false),
                        Some(
                            Op::Construct { .. } | Op::SuperCallArgs { .. } | Op::SuperCall { .. },
                        ) => (None, true),
                        _ => (None, false),
                    };
                    pc_ok = pc.is_some();
                    out = Some(super::stack_trace::CallerSite {
                        pc,
                        word,
                        n_regs: j.n_regs(),
                        recv,
                        construct,
                    });
                }
                Some(site) => {
                    if site.pc != pc {
                        pc_ok = false;
                    }
                    if site.word != word {
                        site.word = 0;
                    }
                }
            }
        }
    }
    if let Some(site) = &mut out
        && !pc_ok
    {
        site.pc = None;
    }
    out
}

/// The value in the word of this thread's live register stack at address
/// `at` (`None` unless the word lies in its `base..top`, each word of which
/// is an initialized value the collector roots).
pub(crate) fn stack_word(at: u64) -> Option<NanBox> {
    if at == 0 || !at.is_multiple_of(8) {
        return None;
    }
    let p = STACK_PTR.with(core::cell::Cell::get);
    if p.is_null() {
        return None;
    }
    let at = usize::try_from(at).ok()?;
    // SAFETY: `p` is this thread's live stack; a capture runs while the
    // compiled activations whose windows it reads are suspended in a call,
    // and every word of `base..top` is an initialized value (`JitStack`).
    #[allow(unsafe_code)]
    unsafe {
        let (base, top) = ((*p).base as usize, (*p).top as usize);
        (at >= base && at.checked_add(8)? <= top)
            .then(|| NanBox::from_bits((at as *const u64).read()))
    }
}

/// The activations compiled code entered natively outside the innermost
/// one of function `inner`, innermost first, up to (not including) one of
/// `outer` or the last — read from the register stack's native-call headers,
/// each naming its callee (see [`JitStack::frames`]) — each as its function,
/// its header's callee value, the header's address and that of its register
/// window (after the header and its arguments); and the address of the
/// header of the innermost one of `inner` (`None` when no header names it:
/// it was entered headerless, and none is listed). A stack capture takes
/// from it the activations between an op site's and the innermost record's
/// (it checks that each called the one inside it).
#[allow(clippy::type_complexity)]
pub(crate) fn native_acts(
    realm: &crate::realm::Realm,
    inner: u32,
    outer: u32,
) -> (Option<u64>, alloc::vec::Vec<(u32, NanBox, u64, u64)>) {
    let p = STACK_PTR.with(core::cell::Cell::get);
    if p.is_null() {
        return (None, alloc::vec::Vec::new());
    }
    let func = |bits: u64| {
        NanBox::from_bits(bits)
            .as_handle()
            .and_then(|h| realm.vm_function(Handle::from_raw(h)))
            .map(|(id, _)| id)
    };
    let mut acts = alloc::vec::Vec::new();
    let mut first = None;
    // SAFETY: `p` is this thread's live register stack; a capture runs while
    // the compiled activations whose headers it holds are suspended in a
    // call, so every header on the list (`frames`, then each one's first
    // word) is initialized and unchanged while this reads it.
    #[allow(unsafe_code)]
    unsafe {
        let mut h = (*p).frames;
        for _ in 0..1024 {
            if h.is_null() {
                break;
            }
            let callee = h.add(1).read();
            let f = func(callee);
            let window =
                h as u64 + ((FRAME_HEADER + crate::jit::header_argc(h.add(3).read())) * 8) as u64;
            if first.is_none() {
                if f == Some(inner) {
                    first = Some(h as u64);
                }
            } else if f == Some(outer) {
                break;
            } else {
                match f {
                    Some(f) => acts.push((f, NanBox::from_bits(callee), h as u64, window)),
                    None => break,
                }
            }
            h = h.read() as *mut u64;
        }
    }
    if first.is_none() {
        acts.clear();
    }
    (first, acts)
}

/// Notes the property site whose inline cache is at `cache` as where the
/// innermost activation is (`Realm::vm_site`): its address tagged `0b11`
/// (an op's is tagged `0b1`; both are aligned), which a stack capture maps
/// to its op through the registered bodies ([`resolve_cache_site`]) — a
/// getter or setter that site runs is then called from there.
#[inline(always)]
pub(crate) fn note_cache_site(ctx: &mut Ctx, cache: usize) {
    ctx.realm.vm_site = (cache as u64) | 3;
    // A property helper has no register window at hand, but the running
    // activation's ends at the stack top: noted tagged `0b10`, which a
    // capture turns into the window by the site's body's size
    // ([`site_regs`]).
    let st = ctx.jit_rt.stack.0;
    if !st.is_null() {
        // SAFETY: `st` is this thread's live register stack; compiled code
        // called this helper, so nothing writes it meanwhile.
        #[allow(unsafe_code)]
        let top = unsafe { (*st).top } as u64;
        ctx.realm.vm_site_regs = top | 2;
    }
}

/// The register window a site word `site` and window word `regs` (see
/// [`note_cache_site`]) name: `regs` itself, or for a stack top tagged
/// `0b10` the window of the site's body ending there.
pub(crate) fn site_regs(site: u64, regs: u64) -> u64 {
    if regs & 2 == 0 {
        return regs;
    }
    let top = regs & !7;
    // (A Rust-entered activation's window may be larger than its body's.)
    if let Some(w) = native_path::window_ending_at(top) {
        return w;
    }
    let body = if site & 3 == 3 {
        usize::try_from(site & !3)
            .ok()
            .and_then(cache_body)
            .map(|b| b.1)
    } else if site & 1 == 1 {
        usize::try_from(site & !1)
            .ok()
            .and_then(registered_body)
            .map(|b| b.3)
    } else {
        None
    };
    body.and_then(|j| top.checked_sub((j.n_regs() * 8) as u64))
        .unwrap_or(0)
}

/// The activations the property site whose inline cache is at `cache` runs
/// in (as [`resolve_op_site`]'s): the registered body owning that cache,
/// at the site's op. `None` for a cache of no registered body.
pub(crate) fn resolve_cache_site(cache: usize) -> Option<alloc::vec::Vec<(u32, usize)>> {
    let (func, j, pc) = cache_body(cache)?;
    let mut chain = j.inline_chain(pc);
    if let Some(last) = chain.last_mut() {
        last.0 = func;
    }
    Some(chain)
}

std::thread_local! {
    /// [`cache_body`]'s last answer: the cache address, the body's key in
    /// [`BODIES`] and the site's pc.
    static LAST_CACHE: core::cell::Cell<(usize, usize, usize)> =
        const { core::cell::Cell::new((0, 0, 0)) };
}

/// The registered body owning the property site whose inline cache is at
/// `cache`: its function, the body and the site's pc (the last answer
/// remembered: a capture asks about one site several times, and a throwing
/// loop about the same one each time).
fn cache_body(cache: usize) -> Option<(u32, Rc<crate::jit::JitProto>, usize)> {
    let (c, lo, pc) = LAST_CACHE.with(core::cell::Cell::get);
    if c == cache
        && let Some((func, j)) = BODIES.with(|b| {
            b.borrow()
                .get(&lo)
                .and_then(|e| Some((e.1, e.2.upgrade()?)))
        })
        && j.cache_site_pc(cache) == Some(pc)
    {
        return Some((func, j, pc));
    }
    let bodies: alloc::vec::Vec<(usize, u32, Rc<crate::jit::JitProto>)> = BODIES.with(|b| {
        b.borrow()
            .iter()
            .filter_map(|(&lo, e)| Some((lo, e.1, e.2.upgrade()?)))
            .collect()
    });
    let (lo, func, j, pc) = bodies
        .into_iter()
        .find_map(|(lo, func, j)| Some((lo, func, j.clone(), j.cache_site_pc(cache)?)))?;
    LAST_CACHE.with(|l| l.set((cache, lo, pc)));
    Some((func, j, pc))
}

/// An inlined activation as a stack trace shows it ([`site_frames`]).
#[derive(Clone, Debug)]
pub(crate) struct InlineAct {
    /// Its receiver (`undefined` when it is a plain call's, or unknown).
    pub this: NanBox,
    /// The function called (`undefined` when unknown).
    pub callee: NanBox,
    /// `FrameRec::CONSTRUCT` for an inlined `new`; [`Self::METHOD`] for a
    /// method call whose callee is not at hand (its name is the receiver's
    /// property holding the function, looked up when the trace is
    /// formatted); else `0`.
    pub flags: u32,
    /// An inlined accessor's name (`get key` / `set key`), from its op.
    pub accessor: Option<(&'static str, alloc::string::String)>,
}

impl InlineAct {
    /// See [`Self::flags`].
    pub(crate) const METHOD: u32 = 1 << 8;
}

/// The activations the compiled-code site word `site` (an `op address |
/// 0b01` or a `cache address | 0b11`) runs in, as [`resolve_op_site`]
/// gives them, each with what a stack trace shows of it as its raw array
/// holds that (`this`, callee, flags, an accessor's name; nothing for the
/// body's own activation, the last). For an inlined one: the receiver and callee
/// of the call op its guard inlined, read from `regs` — the register window
/// of the compiled activation whose op it is ([`Realm::vm_site_regs`]),
/// each word bounds-checked against the live register stack. A callee read
/// is kept only when it is a closure of the inlined function; a method
/// call's receiver is kept to be checked when the trace is formatted (no
/// lookup here: a capture stays cheap). One walk of the body's pc maps.
pub(crate) fn site_frames(
    realm: &mut crate::realm::Realm,
    site: u64,
    regs: u64,
) -> Option<alloc::vec::Vec<(u32, usize, [NanBox; 4])>> {
    let (own, j, pc) = if site & 3 == 3 {
        cache_body(usize::try_from(site & !3).ok()?)?
    } else {
        let addr = usize::try_from(site & !1).ok()?;
        let (lo, _, func, j) = registered_body(addr)?;
        (func, j, (addr - lo) / core::mem::size_of::<Op>())
    };
    let walk = j.inline_walk(pc);
    let ops = j.ops();
    // A register of the window, when it is one of the live register stack's
    // words (each a value the collector roots).
    let read = |r: u16| -> Option<NanBox> {
        if regs == 0 || !regs.is_multiple_of(8) {
            return None;
        }
        let p = STACK_PTR.with(core::cell::Cell::get);
        if p.is_null() {
            return None;
        }
        let at = usize::try_from(regs)
            .ok()?
            .checked_add(usize::from(r) * 8)?;
        // SAFETY: `p` is this thread's live stack; a capture runs while the
        // compiled activation owning `regs` is suspended in a call, and every
        // word of `base..top` is an initialized value (see `JitStack`).
        #[allow(unsafe_code)]
        unsafe {
            let (base, top) = ((*p).base as usize, (*p).top as usize);
            (at >= base && at + 8 <= top).then(|| NanBox::from_bits((at as *const u64).read()))
        }
    };
    let is_closure_of = |realm: &crate::realm::Realm, v: NanBox, func: u32| {
        v.as_handle()
            .and_then(|h| realm.vm_function(Handle::from_raw(h)))
            .is_some_and(|(f, _)| f == func)
    };
    let last = walk.len().saturating_sub(1);
    let mut out = alloc::vec::Vec::with_capacity(walk.len());
    for (k, &(func, at, g)) in walk.iter().enumerate() {
        let mut act = InlineAct {
            this: NanBox::undefined(),
            callee: NanBox::undefined(),
            flags: 0,
            accessor: None,
        };
        let call = match ops.get(g) {
            Some(Op::InlineGuard { call, .. }) => ops.get(*call),
            _ => None,
        };
        match call {
            Some(Op::CallMethod { recv, .. }) => {
                if let Some(t) = read(*recv).filter(|t| t.as_handle().is_some()) {
                    act.this = t;
                    act.flags = InlineAct::METHOD;
                }
            }
            Some(Op::CallWithMethod { callee, recv, .. }) => {
                if let (Some(c), Some(t)) = (read(*callee), read(*recv))
                    && is_closure_of(realm, c, func)
                {
                    act.this = t;
                    act.callee = c;
                }
            }
            Some(Op::CallValue { callee, .. }) => {
                if let Some(c) = read(*callee).filter(|&c| is_closure_of(realm, c, func)) {
                    act.callee = c;
                }
            }
            Some(Op::Construct { ctor, .. } | Op::SuperCallArgs { ctor, .. }) => {
                act.flags = crate::realm::FrameRec::CONSTRUCT;
                if let Some(c) = read(*ctor).filter(|&c| is_closure_of(realm, c, func)) {
                    act.callee = c;
                }
            }
            // (An accessor's frame shows no receiver: `at get x`.)
            Some(Op::GetProp { key, .. }) => act.accessor = Some(("get ", key.clone())),
            Some(Op::SetProp { key, .. } | Op::SetPropStrict { key, .. }) => {
                act.accessor = Some(("set ", key.clone()));
            }
            _ => {}
        }
        // (As a stack capture's raw array holds it: `this`, the callee,
        // the flags, an accessor's name.)
        let name = match &act.accessor {
            Some((prefix, key)) => {
                NanBox::handle(realm.new_string(&alloc::format!("{prefix}{key}")).to_raw())
            }
            None => NanBox::number(0.0),
        };
        let func = if k == last { own } else { func };
        out.push((
            func,
            at,
            [
                act.this,
                act.callee,
                NanBox::number(f64::from(act.flags)),
                name,
            ],
        ));
    }
    Some(out)
}

/// Every registered body still alive.
fn live_bodies() -> alloc::vec::Vec<Rc<crate::jit::JitProto>> {
    BODIES.with(|b| b.borrow().values().filter_map(|e| e.2.upgrade()).collect())
}

/// The registered body whose bytecode holds address `a`: its range, its
/// function id and the body.
fn registered_body(a: usize) -> Option<(usize, usize, u32, Rc<crate::jit::JitProto>)> {
    BODIES.with(|b| {
        let b = b.borrow();
        // (The nearest live entry holding `a`: past a freed body's, should
        // one still start inside the live body's range.)
        b.range(..=a).rev().take(8).find_map(|(&lo, (hi, id, w))| {
            let j = w.upgrade()?;
            ((lo..*hi).contains(&a) && j.bytecode_span() == Some((lo, *hi)))
                .then_some((lo, *hi, *id, j))
        })
    })
}

/// Whether compiled code's handed-back `Op::DefineMethod` runs its
/// interpreter arm directly, without a one-op frame
/// (`KATAAN_DIRECT_DEFINE=0` turns it off, read once per process).
fn direct_define_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_DIRECT_DEFINE").is_none_or(|v| v != "0"))
}

/// Whether compiled code's `Op::CallValue` slow path answers a conversion
/// built-in's call of plain primitives (`String(s)`, `Number(x)`, …) before
/// any call machinery (`KATAAN_JIT_CONV_CALL=0` turns it off, read once per
/// process).
fn conv_call_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_CONV_CALL").is_none_or(|v| v != "0"))
}

jit_extern! {
pub(crate) fn jit_helper_exec_op(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    op: *const Op,
) -> u64 {
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the whole call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    // SAFETY: `regs` is the activation's register file (`NanBox` is
    // `repr(transparent)` over `u64`), live and unaliased for this call.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs.cast::<NanBox>(), n_regs) };
    // SAFETY: `op` points into the `JitProto`'s owned bytecode, alive while its
    // code runs.
    #[allow(unsafe_code)]
    let op = unsafe { &*op };
    if !matches!(op, Op::LoadGlobal { .. } | Op::StoreGlobal { .. }) {
        note_jit_site(ctx, funcs, regs.as_mut_ptr().cast(), op);
    }
    // Direct forms of the hottest handed-back ops — each exactly its
    // interpreter arm, without setting up a one-op frame.
    let direct = match op {
        Op::LoadGlobal { dst, name, cache } => {
            Some(vm_load_global(ctx, name, cache, regs).map(|v| regs[*dst as usize] = v))
        }
        // `StoreGlobal`'s plain-binding fast path (the interpreter arm's first
        // step; its strict unresolvable-reference check precedes it).
        Op::StoreGlobal {
            name,
            src,
            strict,
            resolved,
            cache,
        } if !(*strict && resolved.is_some()) => {
            vm_store_global_fast(ctx, name, cache, regs[*src as usize]).then_some(Ok(()))
        }
        Op::CallValue {
            dst, callee, args, ..
        } => {
            let callee = regs[*callee as usize];
            match call_compiled(ctx, funcs, regs, callee, args, NanBox::undefined()) {
                Some(r) => Some(r.map(|v| regs[*dst as usize] = v)),
                // Any other VM closure (an interpreted, async or generator
                // function): the interpreter arm's call, without a one-op
                // frame around it.
                None if let Some((id, caps)) = callee.as_handle().and_then(|h| {
                    ctx.realm
                        .vm_function(Handle::from_raw(h))
                        .map(|(f, c)| (f as usize, super::ArgBuf::from_slice(c)))
                }) =>
                {
                    let argv = super::ArgBuf::from_regs(regs, args);
                    ctx.pending_callee = Some(callee);
                    // (A window on the register stack is a GC root already.)
                    let pub_mark = ctx.frame_shadow.len();
                    if !on_register_stack(ctx, regs) {
                        ctx.frame_shadow.extend_from_slice(regs);
                    }
                    ctx.frames_published += 1;
                    let r = super::call_with(ctx, funcs, id, &argv, &caps, NanBox::undefined());
                    ctx.frames_published -= 1;
                    ctx.frame_shadow.truncate(pub_mark);
                    Some(r.map(|v| regs[*dst as usize] = v))
                }
                // A bound VM function: its target's call, as the arm above
                // makes a VM closure's.
                None if let Some((t, bthis, all)) = ctx
                    .host
                    .is_some()
                    .then(|| {
                        let argv = super::ArgBuf::from_regs(regs, args);
                        super::bound_vm_target(&mut ctx.realm, funcs, callee, &argv)
                    })
                    .flatten()
                    && let Some((id, caps)) = t.as_handle().and_then(|h| {
                        ctx.realm
                            .vm_function(Handle::from_raw(h))
                            .map(|(f, c)| (f as usize, super::ArgBuf::from_slice(c)))
                    }) =>
                {
                    ctx.pending_callee = Some(t);
                    let pub_mark = ctx.frame_shadow.len();
                    if !on_register_stack(ctx, regs) {
                        ctx.frame_shadow.extend_from_slice(regs);
                    }
                    ctx.frames_published += 1;
                    let r = super::call_with(ctx, funcs, id, &all, &caps, bthis);
                    ctx.frames_published -= 1;
                    ctx.frame_shadow.truncate(pub_mark);
                    Some(r.map(|v| regs[*dst as usize] = v))
                }
                // `String(n)`, `parseInt(s)`, …: `call_closure`'s own first step.
                None if ctx.host.is_some() => {
                    let argv = super::ArgBuf::from_regs(regs, args);
                    super::native_call::try_call_value(&mut ctx.realm, callee, &argv).map(|v| {
                        regs[*dst as usize] = v;
                        Ok(())
                    })
                }
                None => None,
            }
        }
        // `new C(…)` of a VM function: the interpreter arm's construct,
        // without a one-op frame around it (anything else takes the frame).
        Op::Construct { dst, ctor, args }
            if regs[*ctor as usize]
                .as_handle()
                .is_some_and(|h| ctx.realm.is_vm_function(Handle::from_raw(h))) =>
        {
            let c = regs[*ctor as usize];
            let argv = super::ArgBuf::from_regs(regs, args);
            let pub_mark = ctx.frame_shadow.len();
            if !on_register_stack(ctx, regs) {
                ctx.frame_shadow.extend_from_slice(regs);
            }
            ctx.frames_published += 1;
            let r = super::vm_construct(ctx, funcs, c, &argv, c);
            ctx.frames_published -= 1;
            ctx.frame_shadow.truncate(pub_mark);
            Some(r.map(|v| regs[*dst as usize] = v))
        }
        // `o[k](…)`: the interpreter arm's element read and call, a compiled
        // callee entered directly, without a one-op frame around it.
        Op::CallKey {
            dst,
            recv,
            key,
            args,
        } => {
            let recv_val = regs[*recv as usize];
            let argv = super::ArgBuf::from_regs(regs, args);
            Some(
                match super::vm_get_elem(ctx, funcs, recv_val, regs[*key as usize], Some(regs)) {
                    Err(e) => Err(e),
                    Ok(method) => {
                        match call_compiled_with(ctx, funcs, Some(regs), method, recv_val, &argv) {
                            Some(r) => r,
                            None => {
                                let pub_mark = ctx.frame_shadow.len();
                                if !on_register_stack(ctx, regs) {
                                    ctx.frame_shadow.extend_from_slice(regs);
                                }
                                ctx.frames_published += 1;
                                let r = super::call_closure(ctx, funcs, method, &argv, recv_val);
                                ctx.frames_published -= 1;
                                ctx.frame_shadow.truncate(pub_mark);
                                r
                            }
                        }
                    }
                }
                .map(|v| regs[*dst as usize] = v),
            )
        }
        // `f(...xs)` over a plain array (its interpreter arm), entering a
        // compiled callee directly; when the spread is not plain, `ok` says
        // so and nothing else happens.
        Op::CallSpreadPlain {
            dst,
            callee,
            this,
            items,
            src,
            ok,
        } => match super::plain_spread_argv(ctx, regs, items, regs[*src as usize]) {
            None => {
                regs[*ok as usize] = NanBox::boolean(false);
                Some(Ok(()))
            }
            Some(argv) => {
                let (f, t) = (regs[*callee as usize], regs[*this as usize]);
                call_compiled_with(ctx, funcs, Some(regs), f, t, &argv).map(|r| {
                    regs[*ok as usize] = NanBox::boolean(true);
                    r.map(|v| regs[*dst as usize] = v)
                })
            }
        },
        // `f(...xs, a)` over a plain array: as `CallSpreadPlain` above.
        Op::CallSpreadMid {
            dst,
            callee,
            this,
            items,
            src,
            after,
            ok,
        } => match super::plain_spread_mid_argv(ctx, regs, items, regs[*src as usize], after) {
            None => {
                regs[*ok as usize] = NanBox::boolean(false);
                Some(Ok(()))
            }
            Some(argv) => {
                let (f, t) = (regs[*callee as usize], regs[*this as usize]);
                call_compiled_with(ctx, funcs, Some(regs), f, t, &argv).map(|r| {
                    regs[*ok as usize] = NanBox::boolean(true);
                    r.map(|v| regs[*dst as usize] = v)
                })
            }
        },
        // An inlined spread's elements (its interpreter arm, which cannot
        // fail).
        Op::SpreadInto { ok, src, dsts } => {
            super::spread_into(ctx, regs, *ok, *src, dsts);
            Some(Ok(()))
        }
        // Whether a fresh array destructures without running code (its
        // interpreter arm, which cannot fail).
        Op::FreshArrayIterPlain { dst } => {
            regs[*dst as usize] =
                NanBox::boolean(super::iter_fast::fresh_array_is_plain(&mut ctx.realm));
            Some(Ok(()))
        }
        // A fresh function's own `prototype` (its interpreter arm, which
        // cannot fail).
        Op::InitFnPrototype { f } => {
            if let Some(fh) = regs[*f as usize].as_handle().map(Handle::from_raw) {
                super::init_fn_prototype(&mut ctx.realm, fh);
            }
            Some(Ok(()))
        }
        // Literal allocations (an object or array literal per loop iteration):
        // exactly their interpreter arms, which cannot fail.
        Op::NewObject { dst } => {
            regs[*dst as usize] = NanBox::handle(ctx.realm.new_object().to_raw());
            Some(Ok(()))
        }
        // A method, getter or setter definition (an object literal's
        // `get p() {}`, a class's methods): its interpreter arm.
        Op::DefineMethod {
            obj,
            key,
            func,
            kind,
        } if direct_define_on() => {
            let (o, k, f) = (
                regs[*obj as usize],
                regs[*key as usize],
                regs[*func as usize],
            );
            super::with_host(ctx, |h| h.define_method(o, k, f, *kind))
                .map(|r| r.map_err(VmError::from))
        }
        // An object literal with a constant key set (its interpreter arm).
        Op::NewObjectLit { dst, lit } => {
            Some(super::objlit::vm_new_object_lit(ctx, lit, regs).map(|o| regs[*dst as usize] = o))
        }
        // A closure (its interpreter arm, which cannot fail).
        Op::MakeClosure {
            dst,
            func,
            captures,
        } => {
            let cells = super::ArgBuf::from_regs(regs, captures);
            let handle = ctx.realm.new_vm_function_from(*func, &cells);
            super::install_fn_name_length(&mut ctx.realm, handle, funcs.get(*func as usize));
            super::link_function_proto(ctx, handle);
            super::link_async_proto(ctx, funcs.get(*func as usize), handle);
            super::tag_new_fn_realm(ctx, handle);
            regs[*dst as usize] = NanBox::handle(handle.to_raw());
            Some(Ok(()))
        }
        // (A capture cell — a one-element array — per loop iteration.) The
        // interpreter's length cap stays its own (an error path).
        Op::NewArray { dst, len } if *len <= ctx.realm.limits.max_array_len => {
            let vals = alloc::vec![NanBox::undefined(); *len];
            regs[*dst as usize] = NanBox::handle(ctx.realm.new_array(vals).to_raw());
            Some(Ok(()))
        }
        Op::NewBox { dst } => {
            regs[*dst as usize] = NanBox::handle(ctx.realm.new_box().to_raw());
            Some(Ok(()))
        }
        // Object spread / rest of a plain object into an empty one (the
        // interpreter arm's first step); anything else takes the one-op frame.
        Op::ObjectSpread { dst, src } => {
            super::spread_plain_vm(ctx, regs[*dst as usize], regs[*src as usize], &[])
                .then_some(Ok(()))
        }
        Op::ObjectRest { dst, src, exclude } => {
            let t = NanBox::handle(ctx.realm.new_object().to_raw());
            super::spread_plain_vm(ctx, t, regs[*src as usize], exclude).then(|| {
                regs[*dst as usize] = t;
                Ok(())
            })
        }
        // A class field's define: its interpreter arm.
        Op::DefineData {
            obj,
            key,
            src,
            attrs,
            cache,
        } => Some(super::vm_define_data(
            ctx,
            regs[*obj as usize],
            regs[*key as usize],
            regs[*src as usize],
            *attrs,
            cache,
        )),
        // `this.#x`, `this.#x = v`, `#x in o`, a private field's add: exactly
        // their interpreter arm.
        Op::PrivateGet { .. }
        | Op::PrivateSet { .. }
        | Op::PrivateIn { .. }
        | Op::PrivateDefine { .. } => Some(super::private_ops::exec(ctx, funcs, op, regs)),
        // `super.k` / `super.k = v` over ordinary prototypes: exactly the
        // interpreter arm's first step.
        Op::SuperGet {
            dst,
            home,
            key,
            this,
            cache,
        } => {
            let (h, k, t) = (
                regs[*home as usize],
                regs[*key as usize],
                regs[*this as usize],
            );
            super::super_fast::get(ctx, funcs, regs, (h, k, t), cache)
                .map(|r| r.map(|v| regs[*dst as usize] = v))
        }
        Op::SuperSet {
            home,
            key,
            src,
            this,
            cache,
            ..
        } => {
            let (h, k, v, t) = (
                regs[*home as usize],
                regs[*key as usize],
                regs[*src as usize],
                regs[*this as usize],
            );
            super::super_fast::set(ctx, funcs, regs, (h, k, v, t), cache)
        }
        Op::SuperSetBase {
            base,
            key,
            src,
            this,
            cache,
            ..
        } => {
            let (b, k, v, t) = (
                regs[*base as usize],
                regs[*key as usize],
                regs[*src as usize],
                regs[*this as usize],
            );
            super::super_fast::set_base(ctx, funcs, regs, (b, k, v, t), cache)
        }
        // (Its interpreter arm, which cannot fail on a home object.)
        Op::SuperBase { dst, home } => regs[*home as usize]
            .as_handle()
            .map(Handle::from_raw)
            .filter(|&h| ctx.realm.jit_object(h).is_some())
            .map(|h| {
                regs[*dst as usize] = ctx
                    .realm
                    .object_proto(h)
                    .map_or(NanBox::null(), |p| NanBox::handle(p.to_raw()));
                Ok(())
            }),
        // `x instanceof F` decided from the heap alone (the interpreter arm's
        // own first step); anything else takes the one-op frame.
        Op::Relational {
            dst,
            instanceof: true,
            a,
            b,
        } => {
            let (x, y) = (regs[*a as usize], regs[*b as usize]);
            if let Some(r) = super::instance_of_fast(&mut ctx.realm, x, y) {
                regs[*dst as usize] = NanBox::boolean(r);
                Some(Ok(()))
            } else {
                let lent = super::jit_lent(ctx);
                super::user_has_instance(ctx, funcs, lent, x, y)
                    .map(|r| r.map(|b| regs[*dst as usize] = NanBox::boolean(b)))
            }
        }
        // `key in obj` over an ordinary chain (the interpreter arm's first
        // step, also a `for-in`'s per-key liveness check).
        Op::Relational {
            dst,
            instanceof: false,
            a,
            b,
        } => {
            let (x, y) = (regs[*a as usize], regs[*b as usize]);
            if let Some(r) = ctx.realm.has_property_by_string_noting(x, y) {
                regs[*dst as usize] = NanBox::boolean(r);
                Some(Ok(()))
            } else if super::is_proxy(ctx, y) {
                // `key in proxy`: its `has` trap (or the forward) in the VM.
                let lent = super::jit_lent(ctx);
                super::proxy_ops::has(ctx, funcs, lent, y, x)
                    .map(|r| r.map(|b| regs[*dst as usize] = NanBox::boolean(b)))
            } else {
                None
            }
        }
        // A `for-in`'s memoized key list (the hosted interpreter arm's first
        // step).
        Op::EnumKeys { dst, obj } if ctx.host.is_some() => regs[*obj as usize]
            .as_handle()
            .and_then(|h| ctx.realm.for_in_cached_array(Handle::from_raw(h)))
            .map(|keys| {
                regs[*dst as usize] = keys;
                Ok(())
            }),
        // `typeof v` (its interpreter arm, which cannot fail).
        Op::TypeOf { dst, a } => {
            let t = ctx.realm.type_of_value(regs[*a as usize]);
            regs[*dst as usize] = NanBox::handle(ctx.realm.type_name_string(t).to_raw());
            Some(Ok(()))
        }
        // `typeof name` for a plain global (the interpreter arm's first step).
        Op::TypeofGlobal { dst, name, cache } => {
            super::typeof_fast::type_of(ctx, name, cache).map(|t| {
                regs[*dst as usize] = NanBox::handle(ctx.realm.type_name_string(t).to_raw());
                Ok(())
            })
        }
        // A sloppy function's `this`: the interpreter arm's fast path
        // (`undefined`/`null` binds the running realm's global `this` — the
        // main global `this`, or a created realm's, a context's proxy
        // included; an object is its own ToObject).
        Op::BindThis { this } => {
            let t = regs[*this as usize];
            match ctx.host.as_deref() {
                Some(h) if t.is_undefined() || t.is_null() => {
                    regs[*this as usize] = if ctx.realm.in_created_realm {
                        h.global_this_value()
                    } else {
                        h.global_this()
                    };
                    Some(Ok(()))
                }
                Some(_) if super::is_object_value(&ctx.realm, t) => Some(Ok(())),
                _ => None,
            }
        }
        Op::StrEqConst {
            dst,
            src,
            lit,
            kind,
        } => Some(
            super::vm_str_eq_const_in(ctx, funcs, regs[*src as usize], lit, *kind, Some(regs))
                .map(|v| regs[*dst as usize] = v),
        ),
        Op::SwitchStr {
            dst,
            src,
            table,
            memo,
        } => {
            let i = ctx
                .realm
                .string_switch_index_memo(regs[*src as usize], table, memo);
            regs[*dst as usize] = NanBox::number(i.map_or(-1.0, f64::from));
            Some(Ok(()))
        }
        Op::SwitchNum {
            dst,
            src,
            table,
            dense,
        } => {
            regs[*dst as usize] =
                NanBox::number(super::num_switch::lookup(table, dense, regs[*src as usize]));
            Some(Ok(()))
        }
        // `${v}` / `String(v)`'s ToString of a primitive (the interpreter
        // arm's non-object cases: a string is itself, anything else its
        // digits or name, a small integer's interned); an object runs code
        // and takes the one-op frame.
        Op::ToStr { dst, src } | Op::ToStrLazy { dst, src } => {
            let v = regs[*src as usize];
            match v.as_handle() {
                Some(h) if ctx.realm.is_string_handle(Handle::from_raw(h)) => {
                    regs[*dst as usize] = v;
                    Some(Ok(()))
                }
                Some(_) => None,
                None if matches!(op, Op::ToStrLazy { .. }) => {
                    regs[*dst as usize] = v;
                    Some(Ok(()))
                }
                None => {
                    regs[*dst as usize] =
                        NanBox::handle(ctx.realm.new_primitive_string(v).to_raw());
                    Some(Ok(()))
                }
            }
        }
        // A template literal's concatenation when every part is a string or a
        // primitive (its interpreter arm's first step, which runs no code);
        // anything else takes the one-op frame.
        Op::Concat { dst, parts } if parts.len() <= 16 => {
            let mut vals = [NanBox::undefined(); 16];
            for (slot, r) in vals.iter_mut().zip(parts.iter()) {
                *slot = regs[*r as usize];
            }
            match ctx.realm.concat_parts(&vals[..parts.len()]) {
                Some(Some(h)) => {
                    regs[*dst as usize] = NanBox::handle(h.to_raw());
                    Some(Ok(()))
                }
                _ => None,
            }
        }
        // A relational comparison of two strings (a sort comparator's
        // `a[0] < b[0]`): the interpreter arm's string case, which runs no
        // code. Anything else takes the one-op frame.
        Op::Compare { dst, op, a, b } => {
            super::string_compare(&mut ctx.realm, regs[*a as usize], regs[*b as usize], *op).map(
                |v| {
                    regs[*dst as usize] = NanBox::boolean(v);
                    Ok(())
                },
            )
        }
        // A string literal (`'k' + i` evaluates its `'k'` every iteration).
        Op::NewString { dst, value } => {
            regs[*dst as usize] = NanBox::handle(ctx.realm.new_literal_string(value).to_raw());
            Some(Ok(()))
        }
        Op::CellGet { dst, cell } => regs[*cell as usize].as_handle().map(|h| {
            regs[*dst as usize] = super::vm_cell_get(ctx, Handle::from_raw(h));
            Ok(())
        }),
        Op::CellSet { cell, src } => regs[*cell as usize].as_handle().map(|h| {
            super::vm_cell_set(ctx, Handle::from_raw(h), regs[*src as usize]);
            Ok(())
        }),
        Op::NewArrayFrom { dst, elems } => {
            let h = ctx
                .realm
                .new_array_from_iter(elems.iter().map(|r| regs[*r as usize]));
            regs[*dst as usize] = NanBox::handle(h.to_raw());
            Some(Ok(()))
        }
        // The array-iteration fast path (`iter_fast`) of a destructuring or a
        // spread: exactly the interpreter arms (a throw goes to the caller's
        // handlers either way).
        Op::IterOpen { iter, next, src }
            if *next == iter.wrapping_add(1)
                && super::iter_fast::can_open(&mut ctx.realm, regs[*src as usize]) =>
        {
            regs[*next as usize] = regs[*src as usize];
            regs[*iter as usize] = NanBox::number(0.0);
            Some(Ok(()))
        }
        // An array destructuring's values at once: its interpreter arm.
        Op::ArrayUnpack {
            ok,
            src,
            dsts,
            rest,
        } => {
            let r = super::dstr_fast::unpack(ctx, regs, *src, dsts, *rest);
            regs[*ok as usize] = NanBox::boolean(r);
            Some(Ok(()))
        }
        // A generator's open (the interpreter arm's first step).
        // A string's by-index open (the interpreter arm's first step).
        Op::IterOpen { iter, next, src }
            if *next == iter.wrapping_add(1)
                && super::iter_fast::open_string(&mut ctx.realm, regs[*src as usize]) =>
        {
            regs[*next as usize] = regs[*src as usize];
            regs[*iter as usize] = NanBox::number(0.0);
            Some(Ok(()))
        }
        Op::IterOpen { iter, next, src } => {
            let v = regs[*src as usize];
            let fast = super::gen_fast::open(ctx, funcs, v)
                .or_else(|| super::iter_fast::open_self_iterator(&ctx.realm, v))
                .map(|n| (v, n))
                .or_else(|| super::iter_fast::open_collection(&mut ctx.realm, v));
            if let Some((i, n)) = fast {
                regs[*iter as usize] = i;
                regs[*next as usize] = n;
                Some(Ok(()))
            } else {
                // A user `[Symbol.iterator]()` (the compiled window is rooted).
                let lent = super::jit_lent(ctx);
                super::iter_fast::open_vm_call(ctx, funcs, lent, v).map(|r| {
                    r.and_then(|it| {
                        regs[*iter as usize] = it;
                        super::iter_fast::open_vm_next(ctx, funcs, it)
                    })
                    .map(|n| regs[*next as usize] = n)
                })
            }
        }
        Op::IterNext {
            dst,
            done,
            iter,
            next,
        } => Some(
            super::vm_iter_step(ctx, funcs, regs, *done, *iter, *next)
                .map(|v| regs[*dst as usize] = v.unwrap_or(NanBox::undefined())),
        ),
        // A `for await` step's `next()` call, and the check of what it
        // resolved to: exactly their interpreter arms.
        Op::AsyncIterStep {
            dst,
            iter,
            next,
            sync,
        } => Some(super::async_iter_step(
            ctx, funcs, regs, *dst, *iter, *next, *sync,
        )),
        Op::CheckObject { src } if super::is_object_value(&ctx.realm, regs[*src as usize]) => {
            Some(Ok(()))
        }
        // `for (const [k, v] of map)`: exactly its interpreter arm.
        Op::IterNextEntry {
            dst,
            fused,
            key,
            val,
            done,
            iter,
            next,
        } => Some(
            if let Some(step) = super::iter_fast::entry_step(ctx, regs, *done, *iter, *next) {
                regs[*fused as usize] = NanBox::boolean(true);
                match step {
                    Some((k, v)) => {
                        regs[*key as usize] = k;
                        regs[*val as usize] = v;
                    }
                    None => regs[*done as usize] = NanBox::boolean(true),
                }
                Ok(())
            } else {
                regs[*fused as usize] = NanBox::boolean(false);
                super::vm_iter_step(ctx, funcs, regs, *done, *iter, *next)
                    .map(|v| regs[*dst as usize] = v.unwrap_or(NanBox::undefined()))
            },
        ),
        Op::IterClose { iter, done, quiet } if regs[*iter as usize].is_number() => {
            if regs[*done as usize].as_boolean() == Some(true) {
                Some(Ok(()))
            } else {
                regs[*done as usize] = NanBox::boolean(true);
                match super::iter_fast::close(ctx, regs, *iter) {
                    Err(super::HostError::Fault) => Some(Err(VmError::Unsupported)),
                    Err(super::HostError::Thrown(e)) if !*quiet => Some(Err(VmError::Thrown(e))),
                    _ => Some(Ok(())),
                }
            }
        }
        _ => None,
    };
    if let Some(r) = direct {
        return match r {
            Ok(()) => 0,
            Err(e) => {
                // A global op notes no site on its way (the common case
                // succeeds): the error it made is placed at it now.
                if matches!(op, Op::LoadGlobal { .. } | Op::StoreGlobal { .. }) {
                    note_jit_site(ctx, funcs, regs.as_mut_ptr().cast(), op);
                    if let VmError::Thrown(v) = &e {
                        let site = ctx.realm.vm_site;
                        ctx.realm.patch_stack_site(*v, site);
                    }
                }
                ctx.jit_pending_fault = Some(e);
                NanBox::jit_throw_bits()
            }
        };
    }
    // A property op keeps its inline cache across executions, in a table
    // keyed by the op's address: the op lives in bytecode the `JitProto` owns.
    // That bytecode can be freed while the table lives (a recompiled body's,
    // a `Function`-made function's that died) and its address reused by
    // another op, so each entry also records which op it is (kind and
    // property name) and a mismatch starts from an empty cache. (A fresh
    // cache per execution would miss, and re-arm, every single time.)
    let sig = match op {
        Op::GetProp { key, .. } => Some((0u8, key)),
        Op::SetProp { key, .. } => Some((1, key)),
        Op::SetPropStrict { key, .. } => Some((2, key)),
        Op::InitProp { key, .. } => Some((3, key)),
        Op::CallMethod { key, .. } => Some((4, key)),
        Op::CallWithMethod { key, .. } => Some((5, key)),
        _ => None,
    };
    let r = if let Some((kind, name)) = sig {
        let key = core::ptr::from_ref(op) as usize;
        let mut ic = core::mem::take(&mut ctx.exec_op_ic);
        ic.clear();
        // Taken out of its entry, not removed (no tree rebalancing per run);
        // a reentrant run of the same op meanwhile sees an empty cache, as
        // a removed entry would show it.
        ic.push(
            ctx.exec_op_ics
                .get_mut(&key)
                .filter(|e| e.0 == kind && e.1 == *name)
                .map(|e| core::mem::take(&mut e.2))
                .unwrap_or_default(),
        );
        let r = super::run_frame_at_ic(
            ctx,
            funcs,
            core::slice::from_ref(op),
            regs,
            0,
            alloc::vec::Vec::new(),
            None,
            &mut ic,
        );
        if let Some(c) = ic.pop() {
            match ctx.exec_op_ics.get_mut(&key) {
                Some(slot) if slot.0 == kind && slot.1 == *name => slot.2 = c,
                Some(slot) => *slot = (kind, name.clone(), c),
                None => {
                    ctx.exec_op_ics.insert(key, (kind, name.clone(), c));
                }
            }
        }
        ctx.exec_op_ic = ic;
        r
    } else {
        run_frame(ctx, funcs, core::slice::from_ref(op), regs)
    };
    match r {
        Ok(FrameExit::Return(None)) => 0,
        Ok(_) => {
            ctx.jit_pending_fault = Some(VmError::Unsupported);
            NanBox::jit_throw_bits()
        }
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

/// `Op::CallValue` from compiled code to a callee that is itself compiled: the
/// interpreter's call (`Op::CallValue` → `call_with` → `call_with_inner`) with
/// everything that cannot apply to such a callee left out, entering the
/// callee's native body directly. `None` — nothing done, run the ordinary call —
/// unless the callee is a plain VM closure (not a class constructor, async,
/// generator, rest-parameter, `arguments` or `new.target` body) whose generic
/// body is already compiled and hot, in a single-realm run.
///
/// It keeps every piece of interpreter state the ordinary call keeps: the call
/// depth limits (a catchable `RangeError`), the callee/arguments stacks the
/// `arguments`/`caller` machinery reads, the GC publication of the caller's
/// registers and the callee's inputs, and the tier-up counter.
fn call_compiled(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    callee_val: NanBox,
    args: &[Reg],
    this: NanBox,
) -> Option<Result<NanBox, VmError>> {
    let argv = super::ArgBuf::from_regs(regs, args);
    call_compiled_with(ctx, funcs, Some(regs), callee_val, this, &argv)
}

/// [`call_compiled_with`] of a callee whose home realm `home` is not the
/// running one: the callee's realm entered (`VmHost::enter_fn_realm`, as the
/// general call enters it), the compiled call made there, the caller's realm
/// back. `None` — nothing done — when the realm cannot be entered so (a
/// realm being built, a callee whose realm is not its home's) or the call
/// declines. `KATAAN_JIT_XREALM=0` leaves every such call to the general one.
#[inline(never)]
fn call_compiled_across(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    publish: Option<&[NanBox]>,
    callee_val: NanBox,
    this: NanBox,
    args: &[NanBox],
    home: u32,
) -> Option<Result<NanBox, VmError>> {
    if !ctx.realm.multi_realm
        || ctx.realm.jit_calls_off
        || home == crate::realm::Realm::REALM_BUILDING
        || !xrealm_calls_enabled()
    {
        return None;
    }
    if !super::with_host(ctx, |h| h.enter_fn_realm(callee_val)).unwrap_or(false) {
        return None;
    }
    let r = if ctx.realm.running_realm == home {
        call_compiled_with(ctx, funcs, publish, callee_val, this, args)
    } else {
        None
    };
    super::with_host(ctx, |h| h.leave_fn_realm());
    r
}

/// What a running cross-realm call through the trampoline changed
/// ([`TierRuntime::xrealm`]): the function table it replaced (`jit_funcs`),
/// the callee's table and body, kept alive while it runs.
pub(super) struct XRealmSaved {
    funcs: Option<*const [FnProto]>,
    _table: Option<super::FnTable>,
    _body: Rc<crate::jit::JitProto>,
}

/// Lends the realm to the host for `f` as `with_host` does, but without what
/// a host *call* needs (the owed closures made, the crossing counted): for
/// the realm switches of compiled code's cross-realm calls, which neither
/// collect nor look at a closure (`VmHost::enter_realm_no`).
#[inline]
fn with_host_switch<R>(ctx: &mut Ctx, f: impl FnOnce(&mut dyn super::VmHost) -> R) -> Option<R> {
    let host = ctx.host.as_deref_mut()?;
    core::mem::swap(&mut ctx.realm, host.realm_slot());
    let r = f(host);
    core::mem::swap(&mut ctx.realm, host.realm_slot());
    Some(r)
}

jit_extern! {
/// The cross-realm trampoline's entry step (`crate::jit::call_seq::
/// xrealm_trampoline`): enters the realm of the callee `callee` its way's
/// record `rec` names (and that record's function table), answering the
/// callee's native-call entry; `0`, having changed nothing, when the callee
/// is not of that realm or the realm cannot be entered so (the trampoline
/// then makes the call the general way, [`jit_xrealm_fallback`]).
///
/// # Safety
/// `ctx` is the live `Ctx` compiled code runs with; `rec` a record a call
/// site keeps (alive for this call).
pub(crate) fn jit_xrealm_enter(
    ctx_raw: *mut core::ffi::c_void,
    rec: *const crate::jit::XRealmWay,
    callee: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx, rec) = unsafe { (&mut *(ctx_raw as *mut Ctx), &*rec) };
    let Some(h) = NanBox::from_bits(callee).as_handle().map(Handle::from_raw) else {
        return 0;
    };
    let home = rec.realm;
    if !ctx.realm.multi_realm
        || ctx.realm.jit_calls_off
        || home == ctx.realm.running_realm
        || u32::from(ctx.realm.fn_realm_no(h)) != home
    {
        return 0;
    }
    if !with_host_switch(ctx, |host| host.enter_realm_no(home)).unwrap_or(false) {
        return 0;
    }
    if ctx.realm.running_realm != home {
        with_host_switch(ctx, |host| host.leave_fn_realm());
        return 0;
    }
    let funcs = match &rec.table {
        Some(t) => ctx.jit_funcs.replace(&**t as *const [FnProto]),
        None => ctx.jit_funcs,
    };
    ctx.jit_rt.xrealm.push(XRealmSaved {
        funcs,
        _table: rec.table.clone(),
        _body: Rc::clone(&rec.body),
    });
    rec.entry
}
}

jit_extern! {
/// The cross-realm trampoline's exit step: back to the realm (and function
/// table) the innermost [`jit_xrealm_enter`] left.
///
/// # Safety
/// `ctx` is the live `Ctx` compiled code runs with, after a successful
/// [`jit_xrealm_enter`].
pub(crate) fn jit_xrealm_leave(ctx_raw: *mut core::ffi::c_void) {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    let saved = ctx.jit_rt.xrealm.pop();
    with_host_switch(ctx, |host| host.leave_fn_realm());
    if let Some(s) = saved {
        ctx.jit_funcs = s.funcs;
    }
}
}

jit_extern! {
/// The cross-realm trampoline's call when [`jit_xrealm_enter`] declined:
/// the general call of the callee (which enters its realm), over the
/// arguments the call sequence laid out. `rec` is the way's record; `saved`
/// holds what the trampoline kept of the entry's arguments: `this`, the
/// captures, the arguments, their count and the callee's window. The
/// window, laid out but not yet filled, is filled with `undefined` first
/// (the collector roots it). Returns the result, or the throw sentinel with
/// the error pending. (Not reached in practice — a way is made only for a
/// callee of its realm, which only a realm being built stops entering, and
/// the call sequence leaves that case to its helper before it calls — but
/// kept exact rather than trusted: the call is right, though a stack
/// captured inside it lacks the native activations below.)
///
/// # Safety
/// `ctx` is the live `Ctx` compiled code runs with; `rec` a record a call
/// site keeps; `saved` the trampoline's five words.
pub(crate) fn jit_xrealm_fallback(
    ctx_raw: *mut core::ffi::c_void,
    rec: *const crate::jit::XRealmWay,
    saved: *const u64,
) -> u64 {
    // SAFETY: see the function contract: the arguments right past the
    // callee's header (on the register stack) and its window, laid out up
    // to the stack top, as the call sequence left them.
    #[allow(unsafe_code)]
    let (ctx, callee, this, argv) = unsafe {
        let ctx = &mut *(ctx_raw as *mut Ctx);
        let this = NanBox::from_bits(*saved);
        let argv = *saved.add(2) as *const u64;
        let argc = *saved.add(3) as usize & 0x7fff_ffff;
        let window = *saved.add(4) as *mut u64;
        let words = ((*rec).frame / 8) as usize;
        for i in 0..words {
            window.add(i).write(NanBox::undefined().to_bits());
        }
        let callee = NanBox::from_bits(*argv.sub(4));
        let args: alloc::vec::Vec<NanBox> = (0..argc)
            .map(|i| NanBox::from_bits(*argv.add(i)))
            .collect();
        (ctx, callee, this, args)
    };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let pub_mark = ctx.frame_shadow.len();
    ctx.frames_published += 1;
    let r = super::call_closure(ctx, funcs, callee, &argv, this);
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(pub_mark);
    match r {
        Ok(v) => v.to_bits(),
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

/// Points `site` at the compiled function `fid` of another realm (whose
/// closure `callee` with `n_caps` captures it was called with) by a
/// cross-realm way ([`crate::jit::XRealmWay`]), when compiled code may call
/// it so: several realms, none being built,
/// `KATAAN_JIT_XREALM` not `0`; a function of a realm other than the running
/// one (its home, which the closure names too), with a compiled body that
/// has a native-call entry over its own register count. Returns whether it
/// did.
fn fill_xrealm_way(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    site: &mut CallSite,
    callee: Handle,
    (fid, n_caps): (u32, usize),
) -> bool {
    #[cfg(all(jit_native, feature = "std"))]
    {
        if !ctx.realm.multi_realm || ctx.realm.jit_calls_off || !xrealm_calls_enabled() {
            return false;
        }
        let id = fid as usize;
        // The callee's own table: the caller's, or (a function code
        // defined after it was taken) the host's newest.
        let (table, newer) = match funcs.get(id) {
            Some(_) => (None, None),
            None => {
                let Some(t) = super::with_host(ctx, |h| h.vm_table_now())
                    .flatten()
                    .filter(|t| id < t.len())
                else {
                    return false;
                };
                (Some(t.clone()), Some(t))
            }
        };
        let proto = match &newer {
            Some(t) => &t[id],
            None => &funcs[id],
        };
        let home = proto.tier.home();
        if home == ctx.realm.running_realm
            || home == crate::realm::Realm::REALM_BUILDING
            || home >= u32::from(crate::realm::Realm::FN_REALM_FAR)
            || u32::from(ctx.realm.fn_realm_no(callee)) != home
            || proto.is_generator
            || n_caps < proto.n_captures
        {
            return false;
        }
        let Some(jit) = direct_jit(ctx, proto, id) else {
            return false;
        };
        if jit.n_regs() < proto.n_regs {
            return false;
        }
        let Some(entry) = jit.xrealm_entry_for(site) else {
            return false;
        };
        let tramp = match crate::jit::xrealm_trampoline_addr() {
            0 => crate::jit::xrealm_trampoline(
                jit_xrealm_enter as *const () as u64,
                jit_xrealm_leave as *const () as u64,
                jit_xrealm_fallback as *const () as u64,
                super::jit_generic_helpers().call_layout.stack,
            ),
            t => t,
        };
        if tramp == 0 {
            return false;
        }
        let rec = crate::jit::XRealmWay {
            entry,
            realm: home,
            frame: jit.native_frame_bytes(),
            table,
            body: Rc::clone(&jit),
        };
        site.fill_xrealm(
            u64::from(fid) | ((n_caps as u64) << 32),
            jit.native_frame_bytes(),
            tramp,
            rec,
        );
        true
    }
    #[cfg(not(all(jit_native, feature = "std")))]
    {
        let _ = (ctx, funcs, site, callee, fid, n_caps);
        false
    }
}

/// Whether a compiled call of another realm's compiled function enters its
/// realm around a direct call ([`call_compiled_across`]) rather than taking
/// the general call (`KATAAN_JIT_XREALM=0` turns it off, read once per
/// process).
fn xrealm_calls_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("KATAAN_JIT_XREALM").map_or(true, |v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// [`call_compiled`] with the arguments `args`, and the caller's registers
/// `publish` published for the GC — or, for a call from a Rust frame that
/// holds values the collector cannot see (`None`), not, which declines
/// collection inside the callee exactly as the ordinary call from there does.
/// (A property helper's getter or setter call publishes an empty file when
/// the compiled caller's window is rooted already: [`window_rooted`].)
///
/// A body with a native-call entry is entered there ([`enter_native`]), as a
/// compiled caller's call sequence enters it: its window is laid out on the
/// register stack by the entry itself, with nothing copied in or out.
pub(super) fn call_compiled_with(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    publish: Option<&[NanBox]>,
    callee_val: NanBox,
    this: NanBox,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    let handle = Handle::from_raw(callee_val.as_handle()?);
    let (fid, _) = ctx.realm.vm_function(handle)?;
    let id = fid as usize;
    if ctx.call_depth == 0 {
        return None;
    }
    let Some(proto) = funcs.get(id) else {
        // A function code defined after this table was taken (another
        // realm's, typically) lives in the host's newer table, as
        // `call_with` finds it.
        if !ctx.realm.multi_realm || !xrealm_calls_enabled() {
            return None;
        }
        let newer = super::with_host(ctx, |h| h.vm_table_now())
            .flatten()
            .filter(|t| id < t.len())?;
        // (Only another realm's: one of the running realm's the general
        // call takes, as before.)
        if newer[id].tier.home() == ctx.realm.running_realm {
            return None;
        }
        return call_compiled_with(ctx, &newer, publish, callee_val, this, args);
    };
    // A callee of another realm: its realm entered around the call (what
    // the general call does too), unless a realm is being built.
    if proto.tier.home() != ctx.realm.running_realm {
        // (Only for a compiled body: entering a realm to decline would
        // cost the switch twice.)
        direct_jit(ctx, proto, id)?;
        return call_compiled_across(
            ctx,
            funcs,
            publish,
            callee_val,
            this,
            args,
            proto.tier.home(),
        );
    }
    let rest = proto.rest_from;
    let jit = direct_jit(ctx, proto, id)?;
    // `call_with`'s recursion guard.
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
        || super::args_exhausted(ctx, args.len())
    {
        let e = vm_error(ctx, "RangeError", "Maximum call stack size exceeded");
        return Some(Err(VmError::Thrown(e)));
    }
    // The bookkeeping of `Op::CallValue` + `call_with` (+ `call_with_inner`'s
    // input publication), restored below on every outcome. A caller window on
    // the register stack is a GC root already.
    let mark = ctx.frame_shadow.len();
    let published = ctx.frames_published;
    if let Some(regs) = publish {
        if !on_register_stack(ctx, regs) {
            ctx.frame_shadow.extend_from_slice(regs);
        }
        ctx.frames_published += 1;
    }
    // (A rest-parameter body's native-call entry makes its rest array from
    // the arguments itself: `crate::jit::call_seq::MadeArgs`.)
    if jit.native_entry().is_some()
        && jit.n_regs() >= proto.n_regs
        && let Some(caps) = ctx
            .realm
            .vm_function(handle)
            .and_then(|(_, c)| (c.len() >= proto.n_captures).then_some(c.as_ptr()))
    {
        // (The callee's stack-trace record.)
        let frame = ctx.realm.push_frame(fid, 0, this, callee_val);
        // SAFETY: `jit` is the callee's compiled body with a native-call entry
        // over its own register count; `caps` points at the closure's
        // captures, which the callee value (held by the caller) keeps alive.
        #[allow(unsafe_code)]
        let r = unsafe {
            enter_native(
                ctx,
                funcs,
                &jit,
                jit.n_regs(),
                callee_val,
                caps.cast::<u64>(),
                this,
                args,
            )
        };
        ctx.realm.pop_frame(frame);
        if let Some(r) = r {
            ctx.frames_published = published;
            ctx.frame_shadow.truncate(mark);
            return Some(r);
        }
    }
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    let callee_mark = ctx.realm.vm_callee_stack.len();
    let args_mark = ctx.realm.vm_args_buf.len();
    ctx.realm.vm_callee_stack.push(callee_val);
    ctx.realm.sync_callee_mark();
    ctx.realm
        .vm_callee_args
        .push(args_mark | ctx.realm.callee_hidden());
    ctx.realm.vm_args_buf.extend_from_slice(args);
    // The callee's register file: parameters, captures, `this` (undefined).
    let mut cregs: alloc::vec::Vec<NanBox> = ctx.realm.vm_reg_pool.pop().unwrap_or_default();
    cregs.resize(proto.n_regs, NanBox::undefined());
    let mut rest_arr = None;
    match rest {
        None => {
            for (slot, a) in cregs.iter_mut().zip(
                ctx.realm.vm_args_buf[args_mark..]
                    .iter()
                    .take(proto.n_params),
            ) {
                *slot = *a;
            }
        }
        // The fixed parameters, then the rest of the arguments as an array
        // in register `fixed` (`call_with_inner`'s binding).
        Some(fixed) => {
            for (slot, a) in cregs.iter_mut().zip(args.iter().take(fixed)) {
                *slot = *a;
            }
            let arr = ctx
                .realm
                .new_array(args.get(fixed..).unwrap_or(&[]).to_vec());
            let arr = NanBox::handle(arr.to_raw());
            cregs[fixed] = arr;
            rest_arr = Some(arr);
        }
    }
    if let Some((_, caps)) = ctx.realm.vm_function(handle) {
        for (i, c) in caps.iter().enumerate().take(proto.n_captures) {
            cregs[proto.n_params + i] = *c;
        }
    }
    if let Some(slot) = cregs.get_mut(proto.n_params + proto.n_captures) {
        *slot = this;
    }
    // The `arguments` object (`Op::MakeArguments`), as `call_with_inner`
    // makes it.
    let made = entry_arguments(ctx, proto, callee_val, args);
    if let Some((dst, v)) = made
        && let Some(slot) = cregs.get_mut(dst)
    {
        *slot = v;
    }
    if ctx.gc_enabled {
        let n = ctx.realm.vm_args_buf.len();
        ctx.frame_shadow
            .extend_from_slice(&ctx.realm.vm_args_buf[args_mark..n]);
        if let Some((_, caps)) = ctx.realm.vm_function(handle) {
            ctx.frame_shadow.extend_from_slice(caps);
        }
        ctx.frame_shadow.push(this);
        ctx.frame_shadow.extend(rest_arr);
        ctx.frame_shadow.extend(made.map(|m| m.1));
    }
    proto.tier.bump();
    let frame = ctx.realm.push_frame(fid, 0, this, callee_val);
    let outcome = run_compiled_fresh(ctx, funcs, &jit, &mut cregs);
    ctx.realm.pop_frame(frame);
    ctx.realm.vm_callee_stack.truncate(callee_mark);
    ctx.realm.sync_callee_mark();
    ctx.realm.vm_callee_args.truncate(callee_mark);
    ctx.realm.vm_args_buf.truncate(args_mark);
    ctx.frames_published = published;
    ctx.frame_shadow.truncate(mark);
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    if ctx.realm.vm_reg_pool.len() < 64 {
        cregs.clear();
        ctx.realm.vm_reg_pool.push(cregs);
    }
    Some(match outcome? {
        Ok(FrameExit::Return(v)) => Ok(v.unwrap_or(NanBox::undefined())),
        Ok(_) => Err(VmError::Unsupported),
        Err(e) => Err(e),
    })
}

/// The `arguments` object a body whose first op is `Op::MakeArguments`
/// starts with, as `call_with_inner` makes it on entry — over every argument
/// passed (`args`), with the callee value `callee` — and the register it goes
/// in; `None` for any other body.
fn entry_arguments(
    ctx: &mut Ctx,
    proto: &FnProto,
    callee: NanBox,
    args: &[NanBox],
) -> Option<(usize, NanBox)> {
    let Some(Op::MakeArguments { dst, mapped }) = proto.ops.first() else {
        return None;
    };
    let v = match ctx.realm.new_arguments_object(args, callee, *mapped) {
        Some(h) => NanBox::handle(h.to_raw()),
        None => super::with_host(ctx, |h| h.make_arguments(args, callee, *mapped))
            .unwrap_or(NanBox::undefined()),
    };
    Some((*dst as usize, v))
}

/// `Call(callee, this, args)` of a VM closure from a host built-in (a
/// callback: a `JSON.parse` reviver, a getter the host reads, a
/// comparator…), in the fresh hosted context `ctx` that
/// `super::call_vm_function` made for it (call depth 0, no collection): when
/// the closure is a [`direct_target`] with a native-call entry, its compiled
/// body is entered there ([`enter_native`]), as a compiled caller enters it
/// — none of `call_closure` → `call_with` → `call_with_inner`'s generic
/// activation. `None` (nothing done) for anything else, which takes that
/// ordinary call.
///
/// What the ordinary call keeps is kept: the call-depth limits and the
/// native-stack check (a catchable `RangeError`), the callee's
/// `vm_callee_stack` entry (the native-call header stands in for it), and a
/// throw's propagation (the pending value or fault).
pub(super) fn call_hosted(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    callee: NanBox,
    this: NanBox,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    let handle = Handle::from_raw(callee.as_handle()?);
    let (fid, caps) = ctx.realm.vm_function(handle)?;
    let proto = funcs.get(fid as usize)?;
    if proto.tier.home() != ctx.realm.running_realm || caps.len() < proto.n_captures {
        return None;
    }
    let caps = caps.as_ptr();
    let jit = direct_target(proto)?;
    register_body(fid as usize, &jit);
    let n_regs = jit.n_regs();
    if jit.native_entry().is_none() || n_regs < proto.n_regs {
        return None;
    }
    // `call_with`'s recursion guard.
    if ctx.call_depth >= ctx.realm.limits.max_call_depth
        || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
        || crate::stack::exhausted()
    {
        let e = vm_error(ctx, "RangeError", super::STACK_EXHAUSTED);
        return Some(Err(VmError::Thrown(e)));
    }
    // SAFETY: `jit` is the callee's compiled body with a native-call entry
    // over `n_regs` registers; `caps` points at the closure's captures, which
    // the callee value (held by the host caller) keeps alive, and nothing
    // runs between taking it and the entry copying them.
    #[allow(unsafe_code)]
    unsafe {
        enter_native(
            ctx,
            funcs,
            &jit,
            n_regs,
            callee,
            caps.cast::<u64>(),
            this,
            args,
        )
    }
}

/// `Call(callee, this, args)` of the VM closure `callee` through `jit`'s
/// native-call entry, from Rust — the compiled call sequence's
/// (`crate::jit::call_seq`) layout: the native-call header, the arguments and
/// the callee's `n_regs` register window go on the register stack (so they
/// are GC roots, and the header stands in for the `vm_callee_stack` entry),
/// and the entry fills the window itself. `None` (nothing done) when the
/// register stack has no room. The caller has checked the depth limits and
/// published its own frame (or declined collection).
///
/// # Safety
/// `jit` is `callee`'s function's compiled body, with a native-call entry
/// over `n_regs` registers; `caps` points at the closure's `n_captures`
/// captured values, valid until the entry has run (it copies them first).
#[allow(unsafe_code, clippy::too_many_arguments)]
#[inline(always)]
unsafe fn enter_native(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    n_regs: usize,
    callee: NanBox,
    caps: *const u64,
    this: NanBox,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    use crate::jit::FRAME_HEADER;
    let st = stack_of(ctx);
    let argc = args.len();
    // SAFETY: `st` is this thread's live register stack, which nothing else
    // borrows while this runs; every word written is in `top..limit`
    // (checked first), claimed by moving `top` and released before
    // returning, exactly as the compiled call sequence claims it.
    #[allow(unsafe_code)]
    let (hdr, window) = unsafe {
        let hdr = (*st).top;
        let room = reserve(st, FRAME_HEADER + argc + n_regs);
        if room < FRAME_HEADER + argc + n_regs {
            return None;
        }
        hdr.write((*st).frames as u64);
        hdr.add(1).write(callee.to_bits());
        hdr.add(2).write(ctx.realm.vm_mark);
        hdr.add(3).write(argc as u64);
        hdr.add(4).write(NanBox::undefined().to_bits());
        let argv = hdr.add(FRAME_HEADER);
        // Unrolled for the built-ins' fixed arities (a loop over the
        // slice is a `memcpy` call).
        match *args {
            [a, b, c] => {
                argv.write(a.to_bits());
                argv.add(1).write(b.to_bits());
                argv.add(2).write(c.to_bits());
            }
            [a, b] => {
                argv.write(a.to_bits());
                argv.add(1).write(b.to_bits());
            }
            _ => {
                for (i, a) in args.iter().enumerate() {
                    argv.add(i).write(a.to_bits());
                }
            }
        }
        let window = hdr.add(FRAME_HEADER + argc);
        (*st).frames = hdr;
        (*st).top = window.add(n_regs);
        (hdr, window)
    };
    let published = ctx.frames_published;
    ctx.call_depth += 1;
    ctx.realm.vm_total_depth += 1;
    let saved = ctx.jit_funcs.replace(funcs as *const [FnProto]);
    let ctx_ptr = ctx as *mut Ctx as *mut core::ffi::c_void;
    // SAFETY: the window, header and arguments were laid out above as the
    // entry's contract requires; `caps` is the caller's (see the function
    // contract).
    let w = window as u64;
    let noted = native_path::note_entry(
        &ctx.realm,
        ctx.realm.vm_frames.len(),
        w,
        w + (n_regs * 8) as u64,
        jit,
    );
    #[allow(unsafe_code)]
    let raw = unsafe {
        jit.call_native_entry(
            ctx_ptr,
            window,
            argc as u64,
            hdr.add(FRAME_HEADER),
            caps,
            this.to_bits(),
        )
    };
    native_path::leave(noted);
    ctx.jit_funcs = saved;
    // SAFETY: as above; the activation is over (the callee restored the
    // stack it used), so its header and window are released.
    #[allow(unsafe_code)]
    unsafe {
        (*st).top = hdr;
        (*st).frames = hdr.read() as *mut u64;
    }
    ctx.frames_published = published;
    ctx.call_depth -= 1;
    ctx.realm.vm_total_depth -= 1;
    let raw = raw?;
    if raw == NanBox::jit_falloff_bits() {
        return Some(Ok(NanBox::undefined()));
    }
    let nb = NanBox::from_bits(raw);
    if nb.is_jit_throw_sentinel() {
        patch_pending_site(ctx);
        let err = ctx
            .jit_pending_fault
            .take()
            .or_else(|| ctx.jit_pending.take().map(VmError::Thrown))
            .unwrap_or_else(|| {
                VmError::Thrown(vm_error(ctx, "Error", "JIT throw without pending value"))
            });
        return Some(Err(err));
    }
    Some(Ok(nb))
}

/// A callee an array built-in's lean loop (`super::array_hof::run_direct`)
/// calls through its native-call entry: its compiled generic body and that
/// body's window size. Only for a closure that [`CompiledCallback`] would
/// call the same way and that has no Int/Float-tier code (whose loop
/// `array_hof` runs itself).
pub(super) struct DirectCallee {
    jit: Rc<crate::jit::JitProto>,
    n_regs: usize,
    n_caps: usize,
}

impl DirectCallee {
    /// The direct call of the VM closure `callee` (function `id`), when its
    /// compiled body has a native-call entry right now.
    pub(super) fn new(ctx: &mut Ctx, proto: &FnProto, id: usize) -> Option<Self> {
        if proto.tier.home() != ctx.realm.running_realm
            || ctx.call_depth == 0
            || unboxed_target(proto).is_some()
        {
            return None;
        }
        let jit = direct_jit(ctx, proto, id)?;
        let n_regs = jit.n_regs();
        (jit.native_entry().is_some() && n_regs >= proto.n_regs).then_some(Self {
            jit,
            n_regs,
            n_caps: proto.n_captures,
        })
    }

    /// `Call(callee, this, args)`, exactly as [`CompiledCallback::call`]'s
    /// native call makes it (the caller published its own frame); `None`
    /// (nothing done) when the register stack has no room or the closure's
    /// captures are not all there.
    #[inline(always)]
    pub(super) fn call(
        &self,
        ctx: &mut Ctx,
        funcs: &[FnProto],
        callee: NanBox,
        this: NanBox,
        args: &[NanBox],
    ) -> Option<Result<NanBox, VmError>> {
        if ctx.call_depth >= ctx.realm.limits.max_call_depth
            || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
            || crate::stack::exhausted()
            || super::args_exhausted(ctx, args.len())
        {
            let e = vm_error(ctx, "RangeError", "Maximum call stack size exceeded");
            return Some(Err(VmError::Thrown(e)));
        }
        let (fid, caps) = ctx
            .realm
            .vm_function(Handle::from_raw(callee.as_handle()?))?;
        if caps.len() < self.n_caps {
            return None;
        }
        let caps = caps.as_ptr();
        // (The callee's stack-trace record.)
        let frame = ctx.realm.push_frame(fid, 0, this, callee);
        // SAFETY: `jit` is the callee's compiled body with a native-call
        // entry over `n_regs` registers; `caps` points at the closure's
        // captures, which the callee value (rooted by the caller) keeps
        // alive, and nothing runs between taking it and the entry copying
        // them (as `call_hosted`). (Pushing the frame record above touched
        // only the realm's record stack.)
        #[allow(unsafe_code)]
        let r = unsafe {
            enter_native(
                ctx,
                funcs,
                &self.jit,
                self.n_regs,
                callee,
                caps.cast::<u64>(),
                this,
                args,
            )
        };
        ctx.realm.pop_frame(frame);
        r
    }
}

/// One callee, called many times from a Rust loop (the array higher-order
/// built-ins, `super::array_hof`), entered as [`call_compiled_with`] enters
/// it — with the lookups that cannot change between calls done once: the
/// closure's function, its compiled body, its captures (a closure's capture
/// list is fixed at creation), and a register file reused across calls.
///
/// When the body has a native-call entry, a call is the compiled call
/// sequence's (`crate::jit::call_seq`), done from Rust: the native-call
/// header, the arguments and the callee's register window are laid out on
/// the register stack (so they are GC roots, and the header stands in for
/// the `vm_callee_stack` entry, as for a compiled caller), and the entry fills
/// the window itself. No register file is copied in or out.
pub(super) struct CompiledCallback {
    callee: NanBox,
    id: usize,
    jit: Rc<crate::jit::JitProto>,
    /// The closure's captures: in `caps_inline` (their count `n_caps`) when
    /// they fit and the lean loop is on (`super::array_hof::lean_on`), else
    /// in `caps_heap`. (Copies: a closure's inline captures move with its
    /// heap slot.)
    caps_inline: [NanBox; crate::cell::CAPTURES_INLINE_CAP],
    caps_heap: alloc::vec::Vec<NanBox>,
    n_caps: usize,
    n_params: usize,
    /// The window size, when the native-call entry may be used.
    native_regs: Option<usize>,
    regs: alloc::vec::Vec<NanBox>,
}

impl CompiledCallback {
    /// The prepared call of `callee`, when [`call_compiled_with`] would enter
    /// its compiled body directly right now; `None` otherwise.
    pub(super) fn new(ctx: &mut Ctx, funcs: &[FnProto], callee: NanBox) -> Option<Self> {
        let handle = Handle::from_raw(callee.as_handle()?);
        let (fid, _) = ctx.realm.vm_function(handle)?;
        let id = fid as usize;
        let proto = funcs.get(id)?;
        if proto.tier.home() != ctx.realm.running_realm || ctx.call_depth == 0 {
            return None;
        }
        let jit = direct_jit(ctx, proto, id)?;
        let (_, caps) = ctx.realm.vm_function(handle)?;
        if caps.len() < proto.n_captures {
            return None;
        }
        let caps = &caps[..proto.n_captures];
        let mut caps_inline = [NanBox::undefined(); crate::cell::CAPTURES_INLINE_CAP];
        let caps_heap = if caps.len() <= caps_inline.len() && super::array_hof::lean_on() {
            caps_inline[..caps.len()].copy_from_slice(caps);
            alloc::vec::Vec::new()
        } else {
            caps.to_vec()
        };
        let n_caps = caps.len();
        // What `fill_call_site` requires of a native-call target.
        let native_regs =
            (jit.native_entry().is_some() && jit.n_regs() >= proto.n_regs).then_some(jit.n_regs());
        Some(Self {
            callee,
            id,
            jit,
            caps_inline,
            caps_heap,
            n_caps,
            n_params: proto.n_params,
            native_regs,
            regs: alloc::vec::Vec::new(),
        })
    }

    /// The closure's captures (see [`Self::caps_inline`]).
    #[inline]
    fn captures(&self) -> &[NanBox] {
        if self.caps_heap.is_empty() {
            &self.caps_inline[..self.n_caps]
        } else {
            &self.caps_heap
        }
    }

    /// `Call(callee, this, args)` from a caller that published its own frame
    /// (so the callee may collect) — exactly [`call_compiled_with`]'s
    /// activation.
    pub(super) fn call(
        &mut self,
        ctx: &mut Ctx,
        funcs: &[FnProto],
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, VmError> {
        if ctx.call_depth >= ctx.realm.limits.max_call_depth
            || ctx.realm.vm_total_depth >= ctx.realm.limits.max_call_depth
            || crate::stack::exhausted()
            || super::args_exhausted(ctx, args.len())
        {
            let e = vm_error(ctx, "RangeError", "Maximum call stack size exceeded");
            return Err(VmError::Thrown(e));
        }
        if let Some(n_regs) = self.native_regs {
            let frame = ctx.realm.push_frame(
                u32::try_from(self.id).unwrap_or(u32::MAX),
                0,
                this,
                self.callee,
            );
            let r = self.call_native(ctx, funcs, n_regs, this, args);
            ctx.realm.pop_frame(frame);
            if let Some(r) = r {
                return r;
            }
        }
        self.call_framed(ctx, funcs, this, args)
    }

    /// [`Self::call`] through the body's native-call entry; `None` (nothing
    /// done) when the register stack has no room.
    #[inline]
    fn call_native(
        &mut self,
        ctx: &mut Ctx,
        funcs: &[FnProto],
        n_regs: usize,
        this: NanBox,
        args: &[NanBox],
    ) -> Option<Result<NanBox, VmError>> {
        // SAFETY: `self.captures()` holds the closure's `n_captures` captured
        // values (kept alive by the closure, which the caller roots).
        #[allow(unsafe_code)]
        unsafe {
            enter_native(
                ctx,
                funcs,
                &self.jit,
                n_regs,
                self.callee,
                self.captures().as_ptr().cast::<u64>(),
                this,
                args,
            )
        }
    }

    /// [`Self::call`] on a register file of its own, copied onto the register
    /// stack by [`run_compiled`].
    fn call_framed(
        &mut self,
        ctx: &mut Ctx,
        funcs: &[FnProto],
        this: NanBox,
        args: &[NanBox],
    ) -> Result<NanBox, VmError> {
        let proto = &funcs[self.id];
        let mark = ctx.frame_shadow.len();
        let published = ctx.frames_published;
        ctx.call_depth += 1;
        ctx.realm.vm_total_depth += 1;
        let callee_mark = ctx.realm.vm_callee_stack.len();
        let args_mark = ctx.realm.vm_args_buf.len();
        ctx.realm.vm_callee_stack.push(self.callee);
        ctx.realm.sync_callee_mark();
        ctx.realm
            .vm_callee_args
            .push(args_mark | ctx.realm.callee_hidden());
        ctx.realm.vm_args_buf.extend_from_slice(args);
        // The register file: parameters (missing ones `undefined`), captures,
        // `this`, the rest `undefined`.
        let mut regs = core::mem::take(&mut self.regs);
        regs.clear();
        regs.resize(proto.n_regs, NanBox::undefined());
        let n = self.n_params.min(args.len()).min(regs.len());
        regs[..n].copy_from_slice(&args[..n]);
        for (slot, c) in regs.iter_mut().skip(self.n_params).zip(self.captures()) {
            *slot = *c;
        }
        if let Some(slot) = regs.get_mut(self.n_params + self.n_caps) {
            *slot = this;
        }
        // What `call_with_inner` binds on entry beyond those: a rest
        // parameter's array, the `arguments` object.
        let rest = proto.rest_from.map(|fixed| {
            let arr = ctx
                .realm
                .new_array(args.get(fixed..).unwrap_or(&[]).to_vec());
            let arr = NanBox::handle(arr.to_raw());
            if let Some(slot) = regs.get_mut(fixed) {
                *slot = arr;
            }
            arr
        });
        let made = entry_arguments(ctx, proto, self.callee, args);
        if let Some((dst, v)) = made
            && let Some(slot) = regs.get_mut(dst)
        {
            *slot = v;
        }
        if ctx.gc_enabled {
            ctx.frame_shadow.extend_from_slice(args);
            ctx.frame_shadow.extend_from_slice(self.captures());
            ctx.frame_shadow.push(this);
            ctx.frame_shadow.extend(rest);
            ctx.frame_shadow.extend(made.map(|m| m.1));
        }
        proto.tier.bump();
        let frame = ctx.realm.push_frame(
            u32::try_from(self.id).unwrap_or(u32::MAX),
            0,
            this,
            self.callee,
        );
        let outcome = run_compiled_fresh(ctx, funcs, &self.jit, &mut regs);
        ctx.realm.pop_frame(frame);
        self.regs = regs;
        ctx.realm.vm_callee_stack.truncate(callee_mark);
        ctx.realm.sync_callee_mark();
        ctx.realm.vm_callee_args.truncate(callee_mark);
        ctx.realm.vm_args_buf.truncate(args_mark);
        ctx.frames_published = published;
        ctx.frame_shadow.truncate(mark);
        ctx.call_depth -= 1;
        ctx.realm.vm_total_depth -= 1;
        match outcome {
            Some(Ok(FrameExit::Return(v))) => Ok(v.unwrap_or(NanBox::undefined())),
            Some(Ok(_)) | None => Err(VmError::Unsupported),
            Some(Err(e)) => Err(e),
        }
    }
}

/// The Int/Float-tier native code of `proto`, when [`super::unboxed_fast_call`]
/// would call it right now. Once true it stays true (a function's tier-up and
/// its compiled code are both permanent), so a loop calling `proto` many times
/// can look it up once and call [`crate::jit::JitProto::call_guarded`] itself.
pub(super) fn unboxed_target(proto: &FnProto) -> Option<Rc<crate::jit::JitProto>> {
    if proto.rest_from.is_some() || proto.n_captures != 0 || proto.is_async || proto.is_generator {
        return None;
    }
    let t = proto.tier.0.try_borrow().ok()?;
    if !call_is_hot(t.body.is_some()) {
        return None;
    }
    let j = t.jit.as_ref()?.as_ref()?;
    (!j.is_generic()).then(|| Rc::clone(j))
}

/// The getter half of a compiled body's static-key property read
/// (`jit_helper_get_prop`): when `vm_get_prop` would begin by calling a VM
/// getter found through the site's prototype-chain cache — the receiver an
/// ordinary object (not host-exotic, not an array `length`) without the key
/// as a cached own data slot — and that getter is a [`call_compiled`] target,
/// call it directly, `this` the receiver, no arguments. `None`: do the
/// ordinary read. `publish` is what [`call_compiled_with`] publishes for the
/// getter's collections (`nbvm::jit_lent`'s: the compiled caller's window is
/// rooted already, or `None`, no collection).
pub(crate) fn compiled_getter(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    recv: NanBox,
    key: &str,
    cache: &mut crate::ic::PropertyCache,
    publish: Option<&[NanBox]>,
) -> Option<Result<NanBox, VmError>> {
    // Only a site whose chain cache is armed on an accessor can hit one (and
    // only there is the repeated lookup below worth it).
    if !cache.chain.as_ref().is_some_and(|c| c.any_accessor()) {
        return None;
    }
    let h = recv.as_handle().map(Handle::from_raw)?;
    if ctx.realm.is_host_exotic(h)
        || (key == "length" && ctx.realm.plain_array_length(h).is_some())
        || ctx.realm.object_cached_get(h, key, cache).is_some()
    {
        return None;
    }
    let hit = if ctx.realm.is_vm_function(h) {
        // A static getter (`C.kind`): through the closure-chain cache, as
        // `vm_get_prop` reads it.
        ctx.realm.fn_chain_get(h, key, cache)?
    } else {
        ctx.realm.chain_cached_get(h, key, cache)?
    };
    match hit {
        crate::realm::ChainHit::Accessor(getter, _, _)
            if getter
                .as_handle()
                .is_some_and(|g| ctx.realm.is_vm_function(Handle::from_raw(g))) =>
        {
            call_compiled_with(ctx, funcs, publish, getter, recv, &[])
        }
        _ => None,
    }
}

/// [`compiled_getter`] for a static-key property write: when the site's
/// prototype-chain cache finds an accessor (own or inherited, which takes
/// precedence over everything `vm_set_prop_mode` would do) whose setter is a
/// [`call_compiled`] target, on an ordinary object that is not host-exotic and
/// not the global object, call it directly, `this` the receiver, the value its
/// argument. `None`: do the ordinary write.
pub(crate) fn compiled_setter(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    recv: NanBox,
    key: &str,
    value: NanBox,
    cache: &crate::ic::PropertyCache,
    publish: Option<&[NanBox]>,
) -> Option<Result<NanBox, VmError>> {
    if !cache.chain.as_ref().is_some_and(|c| c.any_accessor()) {
        return None;
    }
    let h = recv.as_handle().map(Handle::from_raw)?;
    if ctx.realm.is_host_exotic(h) || ctx.host.as_deref().is_none_or(|x| x.is_global_object(recv)) {
        return None;
    }
    match ctx.realm.chain_cached_get(h, key, cache)? {
        crate::realm::ChainHit::Accessor(_, setter, _)
            if setter
                .as_handle()
                .is_some_and(|s| ctx.realm.is_vm_function(Handle::from_raw(s))) =>
        {
            call_compiled_with(ctx, funcs, publish, setter, recv, &[value])
        }
        _ => None,
    }
}

jit_extern! {
/// `Op::CallMethod` in compiled code. The one case it runs itself is the hot
/// one: a hosted call whose method (looked up through the site's persistent
/// cache `cache`) is a VM closure with a compiled body, which it enters
/// directly ([`call_compiled`]) — exactly what `run_frame_at`'s `Op::CallMethod`
/// arm does for such a method, minus the generic call path. Everything else
/// (built-ins, `Math` fast paths, accessors, primitives, the legacy `caller`,
/// an unhosted run) is that arm itself, via [`jit_helper_exec_op`].
///
/// # Safety
/// As [`jit_helper_exec_op`]; `cache` is the site's `PropertyCache`, owned by
/// the calling `JitProto` and not otherwise borrowed while this runs.
pub(crate) fn jit_helper_call_method(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    if let Op::CallMethod {
        dst,
        recv,
        key,
        args,
    } = op
    {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
        // SAFETY: the activation's register file, live and unaliased here.
        #[allow(unsafe_code)]
        let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
        // SAFETY: the site's own cache (see the function contract).
        #[allow(unsafe_code)]
        let cache = unsafe { &mut *cache.cast::<crate::ic::PropertyCache>() };
        let recv_val = regs[*recv as usize];
        // A built-in method the site has resolved before: called directly
        // (the interpreter arm's first step too).
        {
            // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            if let Some(r) =
                super::native_call::try_call(ctx, funcs, recv_val, key, regs, args, cache, true)
            {
                if key == "call"
                    && r.is_ok()
                    && !call_site.is_null()
                    && let Some(method) = super::native_call::fn_call_method(cache)
                {
                    // SAFETY: the op's own `CallSite` (see the function contract).
                    #[allow(unsafe_code)]
                    let site = unsafe { &mut *call_site.cast::<CallSite>() };
                    fill_fncall_memo(ctx, site, recv_val, method);
                }
                // A generator's `next` resumed: the compiled sequence tries
                // the lean helper first from now on (`jit_helper_gen_call`).
                if r.is_ok()
                    && !call_site.is_null()
                    && args.len() <= 1
                    && super::native_call::gen_resume_mode(cache) == Some(0)
                {
                    // SAFETY: the op's own `CallSite` (see the function contract).
                    #[allow(unsafe_code)]
                    let site = unsafe { &mut *call_site.cast::<CallSite>() };
                    site.gen_next = true;
                }
                return match r {
                    Ok(v) => {
                        regs[*dst as usize] = v;
                        0
                    }
                    Err(e) => {
                        ctx.jit_pending_fault = Some(e);
                        NanBox::jit_throw_bits()
                    }
                };
            }
        }
        if ctx.host.is_some()
            && key != "caller"
            && let Some(closure) = super::vm_method_of_cached(ctx, recv_val, key, cache)
        {
            // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            if !call_site.is_null() {
                // SAFETY: the op's own `CallSite` (see the function contract).
                #[allow(unsafe_code)]
                let site = unsafe { &mut *call_site.cast::<CallSite>() };
                fill_call_site(ctx, closure, site);
            }
            if let Some(r) = call_compiled(ctx, funcs, regs, closure, args, recv_val) {
                return match r {
                    Ok(v) => {
                        regs[*dst as usize] = v;
                        0
                    }
                    Err(e) => {
                        ctx.jit_pending_fault = Some(e);
                        NanBox::jit_throw_bits()
                    }
                };
            }
        } else if ctx.host.is_some()
            && key != "caller"
            && host_method_direct_on()
            // (A module namespace's method is the interpreter arm's: its
            // `[[Get]]`, which may evaluate a deferred module, then the call.)
            && !recv_val
                .as_handle()
                .is_some_and(|h| ctx.realm.is_host_exotic(Handle::from_raw(h)))
        {
            // Not a VM function: the interpreter arm's other steps (`Math.f`,
            // an array higher-order built-in over a VM callback, then the
            // host's method call), without setting up a one-op frame.
            // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            let r = match super::math_fast::call(&ctx.realm, recv_val, key, args, regs) {
                Some(v) => Ok(v),
                None => {
                    let argv = super::ArgBuf::from_regs(regs, args);
                    match super::array_hof::try_call(ctx, funcs, regs, recv_val, key, &argv) {
                        Some(r) => r,
                        None => super::with_host_regs(ctx, regs, |h| {
                            h.call_method(recv_val, key, &argv)
                        })
                        .unwrap_or(Err(super::HostError::Fault))
                        .map_err(VmError::from),
                    }
                }
            };
            return match r {
                Ok(v) => {
                    regs[*dst as usize] = v;
                    0
                }
                Err(e) => {
                    ctx.jit_pending_fault = Some(e);
                    NanBox::jit_throw_bits()
                }
            };
        }
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}

/// Whether compiled code's method call of a non-VM method goes straight to
/// the host (`KATAAN_JIT_HOSTCALL`, default on) instead of through a one-op
/// interpreter frame.
fn host_method_direct_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_HOSTCALL").is_none_or(|v| v != "0"))
}
}

jit_extern! {
/// `Op::CallMethod` of a `get`/`set`/`has`/`add`/`delete` key in compiled
/// code, tried before the call sequence: when the site last called that
/// `Map.prototype`/`Set.prototype` method on this very receiver and still
/// proves it ([`super::native_call::try_coll`]), the result is stored to the
/// destination register and `0` returned; anything else returns `1`, having
/// done nothing, and the compiled code takes its ordinary call. Never throws.
///
/// # Safety
/// As [`jit_helper_call_method`] (`call_site` is unused).
pub(crate) fn jit_helper_coll_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    _call_site: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let Op::CallMethod {
        dst, recv, args, ..
    } = op
    else {
        return 1;
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: the site's own cache (see the function contract).
    #[allow(unsafe_code)]
    let cache = unsafe { &mut *cache.cast::<crate::ic::PropertyCache>() };
    match super::native_call::try_coll_inline(ctx, regs[*recv as usize], regs, args, cache) {
        Some(v) => {
            regs[*dst as usize] = v;
            0
        }
        None => 1,
    }
}
}

jit_extern! {
/// A direct array higher-order built-in call from compiled code
/// (`crate::jit`): `Op::CallMethod` of one of `array_hof`'s built-ins
/// (`code`: its `array_hof::hof_code`) on a plain array (an array cell
/// without side-table state or a set `[[Prototype]]`, which owns no named
/// property) whose site proves that method of the realm's first
/// `%Array.prototype%` the built-in (`native_call::prove_array_hof`), the
/// method `try_call` would find and run: `array_hof::run` called directly,
/// its result stored to the op's `dst` and `0`; `1`, having done nothing,
/// for the general call; the throw sentinel when it threw.
///
/// # Safety
/// As [`jit_helper_coll_call`].
pub(crate) fn jit_helper_hof_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    _site: *mut core::ffi::c_void,
    code: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let Op::CallMethod {
        dst, recv, args, ..
    } = op
    else {
        return 1;
    };
    let Some(hof) = super::array_hof::hof_of_code(code as usize) else {
        return 1;
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    if ctx.host.is_none() || ctx.realm.in_created_realm {
        return 1;
    }
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let argv = super::ArgBuf::from_regs(regs, args);
    match super::array_hof::run(ctx, funcs, regs, regs[*recv as usize], hof, &argv) {
        None => 1,
        Some(Ok(v)) => {
            regs[*dst as usize] = v;
            0
        }
        Some(Err(e)) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

jit_extern! {
/// `Op::Concat` in compiled code: the parts joined by
/// `Realm::concat_parts` when it serves them (each a string, Number,
/// boolean, `null` or `undefined`: no conversion runs code), the result
/// stored to the op's `dst` and `0`; `1`, having done nothing, for the
/// interpreter's op.
///
/// # Safety
/// As [`jit_helper_coll_call`].
pub(crate) fn jit_helper_concat(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    _: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let Op::Concat { dst, parts } = op else {
        return 1;
    };
    let mut vals = [NanBox::undefined(); 16];
    if parts.len() > vals.len() {
        return 1;
    }
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    for (v, r) in vals.iter_mut().zip(parts.iter()) {
        *v = regs[*r as usize];
    }
    match ctx.realm.concat_parts(&vals[..parts.len()]) {
        Some(Some(h)) => {
            regs[*dst as usize] = NanBox::handle(h.to_raw());
            0
        }
        _ => 1,
    }
}
}

jit_extern! {
/// A direct string call from compiled code (`crate::jit`): `Op::CallMethod`
/// of a `String.prototype` method on a plain string cell whose site
/// (`site`, a `MethodSite`) proves the method the built-in of `code`
/// (`native_call::str_call_code`): its result stored to the op's `dst`
/// and `0`; `1`, having done nothing, for the general call; the throw
/// sentinel when the op threw.
///
/// # Safety
/// As [`jit_helper_coll_call`]; `site` is the op's `MethodSite`.
pub(crate) fn jit_helper_str_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    code: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let (dst, recv, args) = match op {
        Op::CallMethod {
            dst, recv, args, ..
        }
        | Op::CallWithMethod {
            dst, recv, args, ..
        } => (dst, recv, args),
        _ => return 1,
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx, method) = unsafe {
        (
            &mut *(ctx_raw as *mut Ctx),
            (*site.cast::<crate::jit::MethodSite>()).str_proof_method(),
        )
    };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let Ok(code) = u8::try_from(code as usize) else {
        return 1;
    };
    match super::native_call::str_call(ctx, funcs, regs, regs[*recv as usize], args, method, code) {
        Some(Ok(v)) => {
            regs[*dst as usize] = v;
            0
        }
        Some(Err(e)) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
        None => 1,
    }
}
}

jit_extern! {
/// `Op::CallMethod` of a `next` key with at most one argument in compiled
/// code, tried before the call sequence at a site whose last call resumed a
/// VM generator (`crate::jit::CallSite::gen_next`): when the site's built-in
/// is still `%GeneratorPrototype%.next` and the receiver a VM generator whose
/// lookup of `next` finds it (`gen_fast::site_call`, exactly the interpreter
/// arm's first step), the generator is resumed, its iterator result stored to
/// the destination register and `0` returned (the throw sentinel, with the
/// fault pending, when the resumption threw). Anything else returns `1`,
/// having done nothing (and clears the site's flag): the compiled code takes
/// its ordinary call.
///
/// # Safety
/// As [`jit_helper_call_method`]; `call_site` is the op's own `CallSite`.
pub(crate) fn jit_helper_gen_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    gen_call(ctx_raw, regs_raw, n_regs, op_raw, cache, call_site, false)
}
}

jit_extern! {
/// [`jit_helper_gen_call`] for a site whose iterator results never escape
/// (`crate::jit`'s `iter_noescape`): a yield's result is the site's one
/// reused object ([`CallSite::iter_reuse`]) while it lives.
///
/// # Safety
/// As [`jit_helper_gen_call`].
pub(crate) fn jit_helper_gen_call_reuse(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    gen_call(ctx_raw, regs_raw, n_regs, op_raw, cache, call_site, true)
}
}

jit_extern! {
/// The end of a native generator resumption (`crate::jit::gen_native`)
/// other than a plain `yield` it records itself: the Rust path's ending
/// (`gen_fast::native_finish`) from the body's raw outcome, with the frame
/// cell and the caller's handler segment base the sequence left in
/// [`TierRuntime::gen_scratch`]; `reuse` non-null for a site whose
/// iterator results never escape. Stores the iterator result to the op's
/// destination register and returns `0`, or the throw sentinel with the
/// fault pending.
///
/// # Safety
/// As [`jit_helper_gen_call`] (`reuse` is not dereferenced).
pub(crate) fn jit_helper_gen_native_finish(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    reuse: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let [raw, fh, outer_base] = ctx.jit_rt.gen_scratch;
    // SAFETY: the op's own `CallSite` (see the function contract).
    #[allow(unsafe_code)]
    let slot =
        (!reuse.is_null()).then(|| unsafe { &mut (*call_site.cast::<CallSite>()).iter_reuse });
    let r = super::gen_fast::native_finish(
        ctx,
        funcs,
        Handle::from_raw(fh),
        raw,
        outer_base as usize,
        slot,
    );
    let Op::CallMethod { dst, .. } = op else {
        return NanBox::jit_throw_bits();
    };
    match r {
        Ok(v) => {
            regs[*dst as usize] = v;
            0
        }
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

jit_extern! {
/// A native generator resumption's iterator result for the yielded `value`
/// (`crate::jit::gen_native`): the site's reused one when `reuse` (its
/// results never escape) and it still serves, else a fresh one. Runs no
/// JavaScript and never throws.
///
/// # Safety
/// `ctx_raw` is the live `Ctx`; `call_site` the op's own `CallSite`.
pub(crate) fn jit_helper_gen_native_result(
    ctx_raw: *mut core::ffi::c_void,
    value: u64,
    call_site: *mut core::ffi::c_void,
    reuse: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the op's own `CallSite` (see the function contract).
    #[allow(unsafe_code)]
    let slot = (reuse != 0).then(|| unsafe { &mut (*call_site.cast::<CallSite>()).iter_reuse });
    super::gen_fast::yield_result(ctx, NanBox::from_bits(value), slot).to_bits()
}
}

/// A native resumption's body's handler segment closed (its handlers
/// dropped) and the caller's base `outer_base` restored, for an end that
/// is not a suspension.
pub(super) fn native_close_segment(ctx: &mut Ctx, outer_base: usize) {
    let base = ctx.jit_rt.base;
    ctx.jit_rt.handlers.truncate(base);
    ctx.jit_rt.base = outer_base;
}

/// [`run_generator_body_with`]'s ending, for a native resumption's body
/// that ran with its own handler segment from the context's current
/// `base` (`outer_base` the caller's): what it ran to, and the handlers
/// its segment held at a suspension.
pub(super) fn native_run_outcome(
    ctx: &mut Ctx,
    raw: u64,
    outer_base: usize,
) -> (GenRun, alloc::vec::Vec<(usize, Reg)>) {
    let base = ctx.jit_rt.base;
    let saved = ctx.jit_funcs;
    let mut handlers = alloc::vec::Vec::new();
    if raw == NanBox::jit_exit_bits() {
        if let Some((pc, value, dst)) = ctx.jit_rt.suspended.take() {
            if ctx.jit_rt.handlers.len() > base {
                handlers.extend(ctx.jit_rt.handlers.drain(base..));
            }
            ctx.jit_rt.base = outer_base;
            return (GenRun::Yield { value, pc, dst }, handlers);
        }
        return (
            GenRun::Exit(left_at(ctx, base, outer_base, saved)),
            handlers,
        );
    }
    ctx.jit_rt.handlers.truncate(base);
    ctx.jit_rt.base = outer_base;
    (GenRun::Exit(finish_raw(ctx, raw)), handlers)
}

/// Whether the VM's settings let compiled `g.next(v)` sites resume compiled
/// generator bodies natively (`crate::jit::gen_native`): a resumption that
/// may recompile is one in [`RECOMPILE_EVERY`] (not each one, as under
/// `KATAAN_JIT_EXIT_STRESS`), and the tier is on.
pub(super) fn gen_native_allowed() -> bool {
    !exit_stress() && mode() != Mode::Off
}

/// The body of [`jit_helper_gen_call`] / [`jit_helper_gen_call_reuse`].
#[inline(always)]
fn gen_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
    reuse: bool,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let Op::CallMethod {
        dst, recv, args, ..
    } = op
    else {
        return 1;
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: the site's own cache (see the function contract).
    #[allow(unsafe_code)]
    let cache = unsafe { &*cache.cast::<crate::ic::PropertyCache>() };
    let r = match super::native_call::gen_resume_site(cache) {
        Some((0, method)) if ctx.host.is_some() => {
            // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            let arg = args
                .first()
                .map_or(NanBox::undefined(), |r| regs[*r as usize]);
            // SAFETY: the op's own `CallSite` (see the function contract).
            #[allow(unsafe_code)]
            let slot = reuse.then(|| unsafe { &mut (*call_site.cast::<CallSite>()).iter_reuse });
            let r = super::gen_fast::jit_next(
                ctx,
                funcs,
                regs,
                regs[*recv as usize],
                method,
                arg,
                window_rooted(ctx),
                slot,
            );
            // (A resumption through the lean path: the native one may take
            // the next ones.)
            if matches!(r, Some(Ok(_))) && super::gen_fast::native_resume_on() {
                // SAFETY: the op's own `CallSite` (see the function contract).
                #[allow(unsafe_code)]
                let site = unsafe { &mut *call_site.cast::<CallSite>() };
                super::gen_fast::native_fill(
                    ctx,
                    funcs,
                    regs[*recv as usize],
                    method,
                    &mut site.gnat,
                );
            }
            r
        }
        _ => None,
    };
    match r {
        Some(Ok(v)) => {
            regs[*dst as usize] = v;
            0
        }
        Some(Err(e)) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
        None => {
            // SAFETY: the op's own `CallSite` (see the function contract).
            #[allow(unsafe_code)]
            unsafe {
                (*call_site.cast::<CallSite>()).gen_next = false;
            }
            1
        }
    }
}

jit_extern! {
/// `Op::CallWithMethod` in compiled code (the native call sequence's
/// fallback): point the site's call cache `call_site` at the method when the
/// sequence can enter it, then make the call as the interpreter's arm does
/// (`call_got_method`, with the site's persistent `cache` for its built-in
/// memo), entering a compiled VM callee directly.
///
/// # Safety
/// As [`jit_helper_call_method`].
pub(crate) fn jit_helper_call_with_method(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let Op::CallWithMethod {
        dst,
        callee,
        recv,
        key,
        args,
    } = op
    else {
        return jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw);
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: the activation's register file, live and unaliased here.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: the site's own cache (see the function contract).
    #[allow(unsafe_code)]
    let cache = unsafe { &mut *cache.cast::<crate::ic::PropertyCache>() };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let method = regs[*callee as usize];
    let recv_val = regs[*recv as usize];
    let r = if method
        .as_handle()
        .is_some_and(|h| ctx.realm.is_vm_function(Handle::from_raw(h)))
    {
        if !call_site.is_null() {
            // SAFETY: the op's own `CallSite` (see the function contract).
            #[allow(unsafe_code)]
            let site = unsafe { &mut *call_site.cast::<CallSite>() };
            fill_call_site(ctx, method, site);
        }
        match call_compiled(ctx, funcs, regs, method, args, recv_val) {
            Some(r) => r,
            None => super::call_got_method(ctx, funcs, regs, method, recv_val, key, args, cache),
        }
    } else {
        let served =
            super::native_call::try_call_got(ctx, funcs, method, recv_val, regs, args, cache);
        if !call_site.is_null() {
            // SAFETY: the op's own `CallSite` (see the function contract).
            #[allow(unsafe_code)]
            let site = unsafe { &mut *call_site.cast::<CallSite>() };
            // A built-in served here: the compiled code's shortcut to
            // [`jit_helper_call_native_got`] (see `IDENT_KEY`).
            site.ident.key = if served.is_some() {
                method.to_bits()
            } else {
                CallSite::EMPTY
            };
            // Which built-in it is (its id + 1, `0` for none): compiled code
            // computes `Math.imul` / `Math.clz32` of that very function
            // itself (`JitProto::compile_generic`'s `CallWithMethod`).
            // (One of the built-ins compiled code calls directly is that
            // instead: `direct_call::got_value`.)
            let direct = super::native_call::direct_kind(&ctx.realm, method);
            site.ident.value = if served.is_none() {
                0
            } else if direct != 0 {
                crate::jit::direct_call::got_value(direct)
            } else {
                method
                    .as_handle()
                    .and_then(|h| ctx.realm.native_at(Handle::from_raw(h)))
                    .map_or(0, |id| u64::from(id) + 1)
            };
            // The same memo is an inlined guard's of this call
            // (`call_seq::emit_inline_guard`), which takes a key at the
            // current epoch as its VM function: no epoch is `u64::MAX`, so
            // the guard never takes a built-in for its inlined callee.
            site.ident.stamp = u64::MAX;
        }
        match served {
            Some(r) => r,
            None => super::call_got_method(ctx, funcs, regs, method, recv_val, key, args, cache),
        }
    };
    match r {
        Ok(v) => {
            regs[*dst as usize] = v;
            0
        }
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

jit_extern! {
/// `Op::CallWithMethod` in compiled code for the built-in its site's
/// identity memo names (the one [`jit_helper_call_with_method`] last served):
/// `native_call::try_call_got` directly, else that helper.
///
/// # Safety
/// As [`jit_helper_call_with_method`].
pub(crate) fn jit_helper_call_native_got(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    cache: *mut core::ffi::c_void,
    call_site: *mut core::ffi::c_void,
) -> u64 {
    {
        // SAFETY: see the function contract (as `jit_helper_exec_op`).
        #[allow(unsafe_code)]
        let op = unsafe { &*op_raw };
        note_jit_site_raw(ctx_raw, regs_raw, op);
    note_jit_site_raw(ctx_raw, regs_raw, op);
        let Op::CallWithMethod {
            dst,
            callee,
            recv,
            args,
            ..
        } = op
        else {
            return jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw);
        };
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let (ctx, regs, cache) = unsafe {
            (
                &mut *(ctx_raw as *mut Ctx),
                core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs),
                &mut *cache.cast::<crate::ic::PropertyCache>(),
            )
        };
        // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
        #[allow(unsafe_code)]
        let funcs = unsafe {
            &*ctx
                .jit_funcs
                .expect("jit_funcs set before generic dispatch")
        };
        let (method, recv_val) = (regs[*callee as usize], regs[*recv as usize]);
        if let Some(r) =
            super::native_call::try_call_got(ctx, funcs, method, recv_val, regs, args, cache)
        {
            return match r {
                Ok(v) => {
                    regs[*dst as usize] = v;
                    0
                }
                Err(e) => {
                    ctx.jit_pending_fault = Some(e);
                    NanBox::jit_throw_bits()
                }
            };
        }
    }
    jit_helper_call_with_method(ctx_raw, regs_raw, n_regs, op_raw, cache, call_site)
}
}

jit_extern! {
/// `Op::GetMethod`'s read in compiled code (the bytecode the tier compiles
/// holds it as a `GetProp`) when the site's inline caches missed: a built-in
/// the site's memo proves (`native_call::try_get`), else
/// [`jit_helper_get_prop_site`].
///
/// # Safety
/// As [`jit_helper_get_prop_site`].
pub(crate) fn jit_helper_get_method_site(
    ctx_raw: *mut core::ffi::c_void,
    obj: u64,
    site: *mut crate::jit::MethodSite,
    call: *const CallSite,
) -> u64 {
    {
        // SAFETY: the calling `JitProto`'s site and its property cache,
        // touched only by this helper while it runs; `ctx` the live `Ctx`.
        #[allow(unsafe_code)]
        let (ctx, site_ref) = unsafe { (&mut *(ctx_raw as *mut Ctx), &*site) };
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let cache = unsafe { &mut *site_ref.cache.cast::<crate::ic::PropertyCache>() };
        // A Map/Set method on a default collection: no inline chain cache
        // can serve a collection receiver, so there is nothing to fill.
        if let Some(v) = super::native_call::try_get_coll(ctx, NanBox::from_bits(obj), cache) {
            return v.to_bits();
        }
        // `re.exec` of a pristine RegExp (the realm's mirror of the host's
        // proof): the intrinsic, with no lookup (no inline chain cache can
        // serve a RegExp receiver either).
        if site_ref.key() == "exec"
            && let Some(h) = NanBox::from_bits(obj).as_handle()
            && let Some(v) = ctx.realm.regexp_pristine_exec(Handle::from_raw(h))
        {
            return v.to_bits();
        }
        if let Some(v) =
            super::native_call::try_get_general(ctx, NanBox::from_bits(obj), site_ref.key(), cache)
        {
            // (And where the site's inline chain cache finds it, so the
            // compiled read hits inline next time: `Math.min` read for a
            // `CallWithMethod` the tier computes inline.)
            if let Some(h) = NanBox::from_bits(obj).as_handle() {
                // SAFETY: as above (the site is touched only here now).
                #[allow(unsafe_code)]
                let site = unsafe { &mut *site };
                site.fill(&mut ctx.realm, Handle::from_raw(h));
                // (A built-in function's own method: `Array.isArray`. An
                // array's are inherited.)
                if ctx.realm.native_at(Handle::from_raw(h)).is_some() {
                    site.fill_native_own(&mut ctx.realm, Handle::from_raw(h));
                }
            }
            return v.to_bits();
        }
    }
    jit_helper_get_prop_site(ctx_raw, obj, site, call)
}
}

/// [`direct_target`], memoized per function id.
fn direct_jit(ctx: &mut Ctx, proto: &FnProto, id: usize) -> Option<Rc<crate::jit::JitProto>> {
    match ctx.jit_rt.direct.get(id) {
        Some(Some(j)) => Some(Rc::clone(j)),
        _ => {
            let j = direct_target(proto)?;
            register_body(id, &j);
            if ctx.jit_rt.direct.len() <= id {
                ctx.jit_rt.direct.resize(id + 1, None);
            }
            ctx.jit_rt.direct[id] = Some(Rc::clone(&j));
            Some(j)
        }
    }
}

jit_extern! {
/// `Op::CallValue`'s slow path in compiled code (the native call sequence's
/// fallback, see `crate::jit::call_seq`): point the site's cache `site` at the
/// callee when the sequence can enter it (a [`call_compiled`] target with a
/// native-call entry), then run the call as the interpreter would
/// ([`jit_helper_exec_op`], which enters a compiled callee directly).
///
/// # Safety
/// As [`jit_helper_exec_op`]; `site` is the op's `CallSite`, owned by the
/// calling `JitProto` and not otherwise borrowed while this runs.
pub(crate) fn jit_helper_call_value(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    if let Op::CallValue {
        callee, dst, args, ..
    } = op
    {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
        // SAFETY: the activation's register file, live and unaliased here.
        #[allow(unsafe_code)]
        let callee_val = unsafe { *regs_raw.add(*callee as usize) };
        // `String(x)`, `Number(x)`, `parseInt(s)`, … of plain primitives:
        // the conversion built-in's answer straight away — exactly what the
        // one-op interpreter's arm below ends in for a native callee (it
        // first tries a compiled or VM closure, which a native is not), with
        // no call machinery around it.
        if args.len() <= 2
            && ctx.host.is_some()
            && conv_call_on()
            && let Some(h) = NanBox::from_bits(callee_val).as_handle()
            && ctx.realm.native_at(Handle::from_raw(h)).is_some()
        {
            // SAFETY: as `jit_helper_exec_op`'s register file.
            #[allow(unsafe_code)]
            let regs =
                unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
            let mut argv = [NanBox::undefined(); 2];
            for (slot, r) in argv.iter_mut().zip(args) {
                *slot = regs[*r as usize];
            }
            if let Some(v) = super::native_call::try_call_value(
                &mut ctx.realm,
                NanBox::from_bits(callee_val),
                &argv[..args.len()],
            ) {
                regs[*dst as usize] = v;
                return 0;
            }
        }
        // SAFETY: the site's own cache (see the function contract).
        #[allow(unsafe_code)]
        let site = unsafe { &mut *site.cast::<CallSite>() };
        // A generator function (which has no direct entry, so no site to
        // fill): when hot with a plain prologue, its generator made
        // directly (`gen_fast::create`).
        if fill_call_site_or_gen(ctx, NanBox::from_bits(callee_val), site) {
            // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
            #[allow(unsafe_code)]
            let funcs = unsafe {
                &*ctx
                    .jit_funcs
                    .expect("jit_funcs set before generic dispatch")
            };
            // SAFETY: as `jit_helper_exec_op`'s register file.
            #[allow(unsafe_code)]
            let regs =
                unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
            if let Some(r) =
                super::gen_fast::create(ctx, funcs, regs, NanBox::from_bits(callee_val), args)
            {
                return match r {
                    Ok(v) => {
                        regs[*dst as usize] = v;
                        0
                    }
                    Err(e) => {
                        ctx.jit_pending_fault = Some(e);
                        NanBox::jit_throw_bits()
                    }
                };
            }
        }
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}
}

jit_extern! {
/// A proper tail call (`Op::TailCall` / `Op::TailCallValue`) in compiled code
/// (`crate::jit::GenericOp::CallValue::tail`): its slow path (`deep` null:
/// the native call sequence could not make the ordinary call; `site`, when
/// not null, is the op's `CallSite`, refilled as `Op::CallValue`'s helper
/// does) and its deep path (`deep` non-null: the realm's call depth is half
/// its limit or more). Returns what the activation returns.
///
/// On the deep path, an activation [`run_tiering`] entered (its window is
/// `exit_regs`, and its caller is `call_with_inner`'s trampoline or an
/// interpreter loop that returns the frame's outcome to one) hands the call
/// to the trampoline exactly as the interpreter's arm of the op does — the
/// exit sentinel, with the call in [`TierRuntime::tail`] — so a chain of tail
/// calls runs in constant space. Anything else makes the ordinary call
/// (nested once: its callee, which the trampoline enters, hands its own tail
/// calls back).
///
/// # Safety
/// As [`jit_helper_exec_op`]; `site` is null or the op's `CallSite`, owned by
/// the calling `JitProto` and not otherwise borrowed while this runs.
pub(crate) fn jit_helper_tail_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    deep: *mut core::ffi::c_void,
) -> u64 {
    let regs_addr = regs_raw as usize;
    // SAFETY: see the function contract — a live, otherwise-unborrowed `Ctx`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the whole call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    // SAFETY: the activation's register file, live and unaliased for this call.
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs) };
    // SAFETY: `op` points into the `JitProto`'s owned bytecode.
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    let hand_back = !deep.is_null() && regs_addr == ctx.jit_rt.exit_regs;
    // A tail call guard (`Op::TailCallGuard` and kin, always on its deep
    // path): `this` is the call's receiver, and a callee that is not a VM
    // function of this table in this realm (or a spread that would run code)
    // declines with the fall-off sentinel, after which the compiled code
    // runs the guarded call op.
    let declined = NanBox::jit_falloff_bits();
    let (callee, this, argv, static_id, guard) = match op {
        Op::TailCall { func, args } => (
            NanBox::undefined(),
            NanBox::undefined(),
            super::ArgBuf::from_regs(regs, args),
            Some(*func as usize),
            false,
        ),
        Op::TailCallValue { callee, args } => (
            regs[*callee as usize],
            NanBox::undefined(),
            super::ArgBuf::from_regs(regs, args),
            None,
            false,
        ),
        Op::TailCallGuard { callee, this, args } => (
            regs[*callee as usize],
            regs[*this as usize],
            super::ArgBuf::from_regs(regs, args),
            None,
            true,
        ),
        Op::TailSpreadGuard {
            callee,
            this,
            items,
            src,
        } => match super::plain_spread_argv(ctx, regs, items, regs[*src as usize]) {
            Some(argv) => (
                regs[*callee as usize],
                regs[*this as usize],
                argv,
                None,
                true,
            ),
            None => return declined,
        },
        Op::TailMethodGuard { recv, key, args } => {
            let r = regs[*recv as usize];
            match super::tail_method_of(ctx, r, key) {
                Some(f) => (f, r, super::ArgBuf::from_regs(regs, args), None, true),
                None => return declined,
            }
        }
        _ => {
            ctx.jit_pending_fault = Some(VmError::Unsupported);
            return NanBox::jit_throw_bits();
        }
    };
    if guard {
        let Some((id, captures)) = super::tail_target(ctx, funcs, callee) else {
            return declined;
        };
        if hand_back {
            ctx.pending_callee = Some(callee);
            ctx.jit_rt.tail = Some(TailCall {
                id,
                args: argv.to_vec(),
                captures,
                this,
            });
            return NanBox::jit_exit_bits();
        }
        // The ordinary call, through `call_with` (whose trampoline takes the
        // callee's own tail calls), the caller's registers published.
        let pub_mark = ctx.frame_shadow.len();
        if !on_register_stack(ctx, regs) {
            ctx.frame_shadow.extend_from_slice(regs);
        }
        ctx.frames_published += 1;
        let r = super::call_closure(ctx, funcs, callee, &argv, this);
        ctx.frames_published -= 1;
        ctx.frame_shadow.truncate(pub_mark);
        return match r {
            Ok(v) => v.to_bits(),
            Err(e) => {
                ctx.jit_pending_fault = Some(e);
                NanBox::jit_throw_bits()
            }
        };
    }
    if static_id.is_none() && !site.is_null() {
        // SAFETY: the site's own cache (see the function contract).
        #[allow(unsafe_code)]
        let site = unsafe { &mut *site.cast::<CallSite>() };
        fill_call_site(ctx, callee, site);
    }
    if hand_back {
        // The interpreter arm's tail call (`Op::TailCall` / `TailCallValue`).
        let target = match static_id {
            Some(id) => Some((id, alloc::vec::Vec::new())),
            None => callee
                .as_handle()
                .map(Handle::from_raw)
                .filter(|&h| ctx.realm.is_vm_function(h))
                .and_then(|h| ctx.realm.vm_function(h))
                .filter(|(f, _)| (*f as usize) < funcs.len())
                .map(|(f, c)| (f as usize, c.to_vec()))
                .filter(|_| !super::tail_call_changes_realm(ctx, callee)),
        };
        if let Some((id, captures)) = target {
            ctx.pending_callee = static_id.is_none().then_some(callee);
            ctx.jit_rt.tail = Some(TailCall {
                id,
                args: argv.to_vec(),
                captures,
                this: NanBox::undefined(),
            });
            return NanBox::jit_exit_bits();
        }
    }
    // The ordinary call (the interpreter arm's fallback), the caller's
    // registers published for the GC. A deep one goes through `call_with`,
    // whose trampoline then takes the callee's own tail calls (a compiled
    // callee entered natively would only nest again).
    let compiled = match op {
        Op::TailCallValue { args, .. } if deep.is_null() => {
            call_compiled(ctx, funcs, regs, callee, args, NanBox::undefined())
        }
        _ => None,
    };
    let r = match compiled {
        Some(r) => r,
        None => {
            let pub_mark = ctx.frame_shadow.len();
            if !on_register_stack(ctx, regs) {
                ctx.frame_shadow.extend_from_slice(regs);
            }
            ctx.frames_published += 1;
            let r = match static_id {
                Some(id) => super::vm_call(ctx, funcs, id, NanBox::undefined(), &argv),
                None => super::call_closure(ctx, funcs, callee, &argv, NanBox::undefined()),
            };
            ctx.frames_published -= 1;
            ctx.frame_shadow.truncate(pub_mark);
            r
        }
    };
    match r {
        Ok(v) => v.to_bits(),
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

/// Points `site` at `callee` if the native call sequence may enter it: a VM
/// closure whose function [`direct_jit`] accepts and whose compiled body has
/// a native-call entry over the function's own register count.
fn fill_call_site(ctx: &mut Ctx, callee: NanBox, site: &mut CallSite) {
    fill_call_site_or_gen(ctx, callee, site);
}

/// [`fill_call_site`], answering whether the callee is a VM generator
/// function (whose site it then leaves as it is: such a function has no
/// direct entry).
#[inline(always)]
fn fill_call_site_or_gen(ctx: &mut Ctx, callee: NanBox, site: &mut CallSite) -> bool {
    let Some(raw) = callee.as_handle() else {
        return false;
    };
    let Some((fid, n_caps)) = ctx
        .realm
        .vm_function(Handle::from_raw(raw))
        .map(|(f, caps)| (f, caps.len()))
    else {
        return false;
    };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let id = fid as usize;
    let Some(proto) = funcs.get(id) else {
        // (Another realm's function, defined after this table was taken.)
        fill_xrealm_way(ctx, funcs, site, Handle::from_raw(raw), (fid, n_caps));
        return false;
    };
    if proto.is_generator {
        return true;
    }
    // (A callee of another realm is entered through the cross-realm
    // trampoline, which switches realms, or else by the general path.)
    if proto.tier.home() != ctx.realm.running_realm {
        fill_xrealm_way(ctx, funcs, site, Handle::from_raw(raw), (fid, n_caps));
        return false;
    }
    if n_caps < proto.n_captures {
        return false;
    }
    let Some(jit) = direct_jit(ctx, proto, id) else {
        return false;
    };
    let Some(target) = jit.call_target(u64::from(fid) | ((n_caps as u64) << 32), site) else {
        return false;
    };
    // (An inlining body's window is larger than the function's own.)
    if jit.n_regs() < proto.n_regs {
        return false;
    }
    // The site keeps the body alive while a way enters it: neither the
    // context's `direct` memo (reset with a pooled context) nor the function
    // table (a copy may be dropped with its tier slots) need outlive the
    // body the site belongs to.
    site.fill_from(target, &jit);
    false
}

jit_extern! {
/// The call sequence's callee identification (`crate::jit::CalleeHelper`): a VM
/// closure's function id and capture count (`CalleeInfo::key`) and its
/// captures. A leaf read: no allocation, no throw.
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with.
pub(crate) fn jit_callee_info(
    ctx: *mut core::ffi::c_void,
    callee: u64,
) -> CalleeInfo {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &*(ctx as *const Ctx) };
    match NanBox::from_bits(callee)
        .as_handle()
        .and_then(|h| ctx.realm.vm_function(Handle::from_raw(h)))
    {
        Some((fid, caps)) => CalleeInfo {
            key: u64::from(fid) | ((caps.len() as u64) << 32),
            caps: caps.as_ptr().cast::<u64>(),
        },
        None => CalleeInfo {
            key: u64::MAX,
            caps: core::ptr::null(),
        },
    }
}
}

jit_extern! {
/// `Op::Construct`'s slow path in compiled code: point the site's cache at
/// the constructor when the native sequence can run its `[[Construct]]`
/// ([`construct_target`]), then construct as the interpreter does.
///
/// # Safety
/// As [`jit_helper_call_value`].
pub(crate) fn jit_helper_construct(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    if let Op::Construct { dst, ctor, args } = op {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let (ctx, regs, site) = unsafe {
            (
                &mut *(ctx_raw as *mut Ctx),
                core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs),
                &mut *site.cast::<CallSite>(),
            )
        };
        let ctor_val = regs[*ctor as usize];
        // `new Map()` / `new Set()` of the default constructors (the
        // interpreter arm's step for a built-in constructor).
        // And `new Array()` / `new Array(x)` of the intrinsic `Array`.
        if args.len() <= 1 {
            let argv = super::ArgBuf::from_regs(regs, args);
            if let Some(v) = ctx
                .realm
                .new_default_collection(ctor_val, &argv)
                .or_else(|| ctx.realm.new_default_array(ctor_val, &argv))
            {
                regs[*dst as usize] = v;
                // (The compiled sequence's lean form takes this constructor
                // next time: `jit_helper_new_coll`.)
                site.coll_ctor = ctor_val.to_bits();
                return 0;
            }
            // `new Set(array)` (no lean form: it reads its argument).
            if let Some(v) = super::coll_from::new_set_from_array(ctx, ctor_val, &argv) {
                regs[*dst as usize] = v;
                return 0;
            }
        }
        // `new Date(…)` of the intrinsic `Date` over Numbers.
        {
            let argv = super::ArgBuf::from_regs(regs, args);
            if let Some(v) = ctx.realm.new_default_date(ctor_val, &argv) {
                regs[*dst as usize] = v;
                return 0;
            }
        }
        fill_construct_site(ctx, ctor_val, site);
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}
}

jit_extern! {
/// `new C()` / `new C(x)` (`argc` 0 or 1, `x` in `arg0`) in compiled code,
/// `C` (`ctor`) the value the site last saw be a default collection
/// constructor or the intrinsic `Array` (`crate::jit::CallSite::coll_ctor`):
/// the new `Map` / `Set` / array, as [`jit_helper_construct`]'s first step
/// makes it, or `0` (nothing done) when `ctor` is no longer such a
/// constructor or the arguments need the interpreter (the call sequence then
/// runs). An allocation only: no call, no throw.
///
/// # Safety
/// `ctx` must be the live `Ctx` the compiled body was entered with.
pub(crate) fn jit_helper_new_coll(
    ctx: *mut core::ffi::c_void,
    ctor: u64,
    argc: u64,
    arg0: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let buf = [NanBox::from_bits(arg0)];
    let args = &buf[..usize::from(argc != 0)];
    let ctor = NanBox::from_bits(ctor);
    ctx.realm
        .new_default_collection(ctor, args)
        .or_else(|| ctx.realm.new_default_array(ctor, args))
        .map_or(0, NanBox::to_bits)
}
}

jit_extern! {
/// `Op::CallSpreadPlain`'s slow path in compiled code: point the site's
/// cache at the callee when the native sequence can enter it, and — for a
/// plain array whose iteration is the built-in one — publish that open to
/// the sequence's inline test (`iter_fast::can_open`, whose answer is
/// side-effect free), then run the op as the interpreter does (which says
/// in `ok` whether it made the call).
///
/// # Safety
/// As [`jit_helper_call_value`].
pub(crate) fn jit_helper_call_spread(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    if let Op::CallSpreadPlain { callee, src, .. } = op {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let (ctx, callee_val, src_val, site) = unsafe {
            (
                &mut *(ctx_raw as *mut Ctx),
                NanBox::from_bits(*regs_raw.add(*callee as usize)),
                NanBox::from_bits(*regs_raw.add(*src as usize)),
                &mut *site.cast::<CallSite>(),
            )
        };
        let _ = super::iter_fast::can_open(&mut ctx.realm, src_val);
        fill_call_site(ctx, callee_val, site);
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}
}

jit_extern! {
/// `Op::SuperCallArgs`'s slow path in compiled code: point the site's cache
/// at the super constructor when the native sequence can run its
/// `[[Construct]]` ([`construct_target`]), then run `super(…)` as the
/// interpreter does.
///
/// # Safety
/// As [`jit_helper_call_value`].
pub(crate) fn jit_helper_super_call(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let op = unsafe { &*op_raw };
    note_jit_site_raw(ctx_raw, regs_raw, op);
    if let Op::SuperCallArgs { ctor, .. } | Op::SuperCall { ctor, .. } = op {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        let (ctx, ctor_val, site) = unsafe {
            (
                &mut *(ctx_raw as *mut Ctx),
                NanBox::from_bits(*regs_raw.add(*ctor as usize)),
                &mut *site.cast::<CallSite>(),
            )
        };
        fill_construct_site(ctx, ctor_val, site);
    }
    jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw)
}
}

/// Whether `fh` is a **forwarding** constructor: a derived class's default
/// constructor (`constructor(...args) { super(...args); }`, which forwards
/// its arguments list without iterating it) with no instance fields of its
/// own. Its `[[Construct]]` with `new.target` `nt` is its super
/// constructor's with the same arguments and `nt`: the binding of `this`
/// and its (absent) fields add nothing. Recognized by its shape — a derived
/// class constructor whose one parameter is the rest array in register 0,
/// passed as is to `Op::SuperCall` (the compiler builds a fresh array for
/// any spread a program writes, so only the synthesized constructor
/// forwards register 0).
fn is_forwarding_ctor(ctx: &Ctx, funcs: &[FnProto], fh: Handle) -> bool {
    let Some(p) = ctx
        .realm
        .vm_function(fh)
        .and_then(|(id, _)| funcs.get(id as usize))
    else {
        return false;
    };
    p.derived
        && p.class_ctor
        && p.n_params == 1
        && p.rest_from == Some(0)
        && p.ops
            .iter()
            .any(|o| matches!(o, Op::SuperCall { args: 0, .. }))
        && ctx.realm.jit_aux_of(fh).is_some()
        && ctx.realm.get_property(fh, super::FIELDS_KEY).is_none()
}

/// The constructor a construct of `fh` runs the body of: `fh` itself, or —
/// through a chain of forwarding constructors ([`is_forwarding_ctor`]) —
/// the first super constructor (a VM class constructor) that is not one,
/// with the forwarding ones passed (whose cells a cache relying on the chain
/// watches).
fn construct_body_of(
    ctx: &Ctx,
    funcs: &[FnProto],
    fh: Handle,
) -> Option<(Handle, alloc::vec::Vec<Handle>)> {
    let mut cur = fh;
    let mut passed = alloc::vec::Vec::new();
    while is_forwarding_ctor(ctx, funcs, cur) {
        if passed.len() >= 8 {
            return None;
        }
        passed.push(cur);
        let parent = ctx.realm.object_proto(cur)?;
        let class = ctx
            .realm
            .vm_function(parent)
            .and_then(|(id, _)| funcs.get(id as usize))
            .is_some_and(|p| p.class_ctor);
        if !class {
            return None;
        }
        cur = parent;
    }
    Some((cur, passed))
}

/// The callee key (`function id | capture count << 32`) a construct of the
/// VM function `fh` notes as its site's feedback: the function whose body
/// runs ([`construct_body_of`], past forwarding default constructors), the
/// callee an inlined construct of it splices in — its guard identifies it by
/// the site's `ConstructFast` record (`ident`), which names that body too.
/// `None` for anything else (no VM function).
pub(super) fn construct_hint_key(ctx: &Ctx, funcs: &[FnProto], fh: Handle) -> Option<u64> {
    let (fid, caps) = ctx.realm.vm_function(fh)?;
    let own = u64::from(fid) | ((caps.len() as u64) << 32);
    // (Only a derived class constructor taking a rest array can forward.)
    if !funcs
        .get(fid as usize)
        .is_some_and(|p| p.derived && p.rest_from == Some(0))
    {
        return Some(own);
    }
    let Some((body, passed)) = construct_body_of(ctx, funcs, fh) else {
        return Some(own);
    };
    if passed.is_empty() {
        return Some(own);
    }
    let (bid, bcaps) = ctx.realm.vm_function(body)?;
    Some(u64::from(bid) | ((bcaps.len() as u64) << 32))
}

/// Points `site` at the constructor `ctor` if the native call sequence may
/// run its `[[Construct]]` ([`construct_target`]) — for a forwarding
/// constructor, the one whose body it runs ([`construct_body_of`]).
fn fill_construct_site(ctx: &mut Ctx, ctor: NanBox, site: &mut CallSite) {
    let Some(raw) = ctor.as_handle() else {
        return;
    };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let Some((body, _)) = construct_body_of(ctx, funcs, Handle::from_raw(raw)) else {
        return;
    };
    let Some((fid, n_caps)) = ctx.realm.vm_function(body).map(|(f, caps)| (f, caps.len())) else {
        return;
    };
    if let Some(proto) = funcs.get(fid as usize)
        && n_caps >= proto.n_captures
        && proto.tier.home() == ctx.realm.running_realm
        && let Some(jit) = construct_target(proto)
        && let Some(target) = jit.call_target(u64::from(fid) | ((n_caps as u64) << 32), site)
        && jit.n_regs() >= proto.n_regs
    {
        site.fill_from(target, &jit);
    }
}

jit_extern! {
/// `Op::SuperCtor` / `Op::InitFields` in compiled code when the site's
/// identity cache (`crate::jit::IdentMemo`) missed: the interpreter's op,
/// then the cache refilled for a VM class constructor operand (`f` /
/// `ctor`, with an auxiliary object), its cell and auxiliary object watched
/// first: `SuperCtor`'s result is the constructor's `[[Prototype]]`, which
/// only a change to the watched cell (or a default intrinsic prototype)
/// changes; an `InitFields` of a constructor without an own instance-field
/// initializer does nothing, which only an addition to its watched
/// auxiliary object changes.
///
/// # Safety
/// As [`jit_helper_call_value`].
pub(crate) fn jit_helper_ident_op(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    _: *mut core::ffi::c_void,
) -> u64 {
    let r = jit_helper_exec_op(ctx_raw, regs_raw, n_regs, op_raw);
    if r == NanBox::jit_throw_bits() {
        return r;
    }
    // SAFETY: see the function contract (as `jit_helper_exec_op`): the op is
    // done, the register file is live and unaliased again.
    #[allow(unsafe_code)]
    let (op, ctx, regs, site) = unsafe {
        (
            &*op_raw,
            &mut *(ctx_raw as *mut Ctx),
            core::slice::from_raw_parts(regs_raw.cast_const().cast::<NanBox>(), n_regs),
            &mut *site.cast::<CallSite>(),
        )
    };
    let (key, value) = match op {
        Op::SuperCtor { dst, f } => (regs[*f as usize], regs[*dst as usize]),
        Op::InitFields { ctor, .. } => (regs[*ctor as usize], NanBox::undefined()),
        _ => return r,
    };
    let Some(fh) = key
        .as_handle()
        .map(Handle::from_raw)
        .filter(|&h| ctx.realm.is_vm_function(h))
    else {
        return r;
    };
    let Some(aux) = ctx.realm.jit_aux_of(fh) else {
        return r;
    };
    if matches!(op, Op::InitFields { .. })
        && ctx.realm.get_property(fh, super::FIELDS_KEY).is_some()
    {
        return r;
    }
    ctx.realm.watch_link(fh.to_raw(), Some(aux.to_raw()));
    site.ident = crate::jit::IdentMemo {
        key: key.to_bits(),
        stamp: crate::object::proto_epoch(),
        value: value.to_bits(),
    };
    r
}
}

jit_extern! {
/// `Op::CallKey`'s call half in compiled code (the native sequence's
/// fallback): the method `recv[key]` was already read (once, by the body);
/// point the site's cache at it when the sequence can enter it, then call it
/// with `this` the receiver exactly as `run_frame_at`'s `Op::CallKey` arm does
/// after its read.
///
/// # Safety
/// As [`jit_helper_call_value`].
pub(crate) fn jit_helper_call_this(
    ctx_raw: *mut core::ffi::c_void,
    regs_raw: *mut u64,
    n_regs: usize,
    op_raw: *const Op,
    site: *mut core::ffi::c_void,
    method: u64,
) -> u64 {
    // SAFETY: see the function contract (as `jit_helper_exec_op`).
    #[allow(unsafe_code)]
    let (op, ctx, regs, site) = unsafe {
        (
            &*op_raw,
            &mut *(ctx_raw as *mut Ctx),
            core::slice::from_raw_parts_mut(regs_raw.cast::<NanBox>(), n_regs),
            &mut *site.cast::<CallSite>(),
        )
    };
    let Op::CallKey {
        dst, recv, args, ..
    } = op
    else {
        ctx.jit_pending_fault = Some(VmError::Unsupported);
        return NanBox::jit_throw_bits();
    };
    let method = NanBox::from_bits(method);
    fill_call_site(ctx, method, site);
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    let recv_val = regs[*recv as usize];
    let argv: alloc::vec::Vec<NanBox> = args.iter().map(|a| regs[*a as usize]).collect();
    let pub_mark = ctx.frame_shadow.len();
    ctx.frame_shadow.extend_from_slice(regs);
    ctx.frames_published += 1;
    let r = super::call_closure(ctx, funcs, method, &argv, recv_val);
    ctx.frames_published -= 1;
    ctx.frame_shadow.truncate(pub_mark);
    match r {
        Ok(v) => {
            regs[*dst as usize] = v;
            0
        }
        Err(e) => {
            ctx.jit_pending_fault = Some(e);
            NanBox::jit_throw_bits()
        }
    }
}
}

/// Whether the native sequence may run `new f()` for function `id`
/// (`proto`): what [`direct_target`] accepts for a call, except that a class
/// constructor is fine (this *is* its `[[Construct]]`), derived or not.
fn construct_target(proto: &FnProto) -> Option<Rc<crate::jit::JitProto>> {
    if proto.is_async
        || proto.is_generator
        || (proto.rest_from.is_some() && !rest_direct_on())
        || !call_is_hot(proto.tier.has_body())
    {
        return None;
    }
    match proto.tier.jit() {
        Some(Some(j)) if j.is_generic() => Some(j),
        _ => None,
    }
}

jit_extern! {
/// A construct's preparation for the native call sequence
/// (`crate::jit::ConstructHelper`) — `new ctor()` (`nt` is `ctor`) or
/// `super()` (`nt` the `new.target`): when `ctor` is the VM function `site`
/// names and `vm_construct` would run it as an ordinary `[[Construct]]` —
/// a constructor (`VM_CTOR`) that is either a derived class constructor
/// (`this` starts unbound) or has no instance-field initializer to run first
/// and a VM function `nt` whose `prototype` is an object — prepare `this`
/// exactly as it does (`OrdinaryCreateFromConstructor` from `nt`, or the
/// unbound sentinel), store it to `out` and report the callee as
/// [`jit_callee_info`]. Anything else changes nothing and reports the
/// not-a-closure key.
///
/// # Safety
/// `ctx` the live `Ctx` (with `jit_funcs` set), `out` writable, `site` the
/// calling sequence's cache.
pub(crate) fn jit_construct_info(
    ctx_raw: *mut core::ffi::c_void,
    ctor: u64,
    nt: u64,
    out: *mut u64,
    site: *const CallSite,
) -> CalleeInfo {
    const NONE: CalleeInfo = CalleeInfo {
        key: u64::MAX,
        caps: core::ptr::null(),
    };
    // SAFETY: see the function contract (the site is the calling `JitProto`'s,
    // interior-mutable: only this helper touches its construct cache).
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe { (&mut *(ctx_raw as *mut Ctx), &mut *site.cast_mut()) };
    let Some(called) = NanBox::from_bits(ctor).as_handle().map(Handle::from_raw) else {
        return NONE;
    };
    // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    // The constructor whose body runs (past forwarding default constructors).
    let Some((fh, passed)) = construct_body_of(ctx, funcs, called) else {
        return NONE;
    };
    let body_val = NanBox::handle(fh.to_raw()).to_bits();
    let Some((fid, n_caps)) = ctx.realm.vm_function(fh).map(|(f, c)| (f, c.len())) else {
        return NONE;
    };
    if !site.holds(u64::from(fid) | ((n_caps as u64) << 32)) {
        return NONE;
    }
    let store = |out: *mut u64, v: NanBox| {
        // SAFETY: see the function contract.
        #[allow(unsafe_code)]
        unsafe {
            *out = v.to_bits();
        }
    };
    // The site's last constructor, still as it was: no lookups.
    if nt == ctor
        && passed.is_empty()
        && let Some(p) = site.construct.hit(&ctx.realm, ctor)
    {
        fill_construct_fast(ctx, site, (fh, fid), (ctor, &passed), nt, Some(p));
        let obj = ctx.realm.jit_new_object_with_proto(p);
        store(out, NanBox::handle(obj.to_raw()));
        return jit_callee_info(ctx_raw, ctor);
    }
    let Some(proto) = funcs.get(fid as usize) else {
        return NONE;
    };
    if ctx.realm.get_property(fh, super::VM_CTOR).is_none() {
        return NONE;
    }
    if proto.derived {
        // `this` is bound by `super(...)`.
        if proto.class_ctor {
            fill_construct_fast(ctx, site, (fh, fid), (ctor, &passed), nt, None);
        }
        store(out, NanBox::tdz());
        return jit_callee_info(ctx_raw, body_val);
    }
    if proto.class_ctor && ctx.realm.get_property(fh, super::FIELDS_KEY).is_some() {
        return NONE;
    }
    // `new.target.prototype`, read as `vm_construct` reads it for a VM
    // function `new.target`.
    let Some(nth) = NanBox::from_bits(nt)
        .as_handle()
        .map(Handle::from_raw)
        .filter(|&h| ctx.realm.is_vm_function(h))
    else {
        return NONE;
    };
    ctx.realm.materialize_fn_proto(nth);
    let Some(p) = ctx
        .realm
        .get_property(nth, "prototype")
        .filter(|p| super::is_object_value(&ctx.realm, *p))
        .and_then(|p| p.as_handle())
    else {
        return NONE;
    };
    if nt == ctor && passed.is_empty() {
        site.construct.fill(&ctx.realm, ctor, NanBox::handle(p));
    }
    fill_construct_fast(
        ctx,
        site,
        (fh, fid),
        (ctor, &passed),
        nt,
        Some(Handle::from_raw(p)),
    );
    let obj = ctx.realm.jit_new_object_with_proto(Handle::from_raw(p));
    store(out, NanBox::handle(obj.to_raw()));
    jit_callee_info(ctx_raw, body_val)
}
}

/// Fills `site`'s [`crate::jit::FnCallMemo`] for the method call
/// `recv.call(…)` that just reached `%Function.prototype.call%` (the value
/// `method`), when its terms hold now: `recv` a VM function whose auxiliary
/// object owns no `call`, whose `[[Prototype]]` is an ordinary shaped
/// object holding `method` as its `call` data property; all three objects
/// watched. Also points the site at `recv` itself, the callee the compiled
/// sequence then calls.
fn fill_fncall_memo(ctx: &mut Ctx, site: &mut CallSite, recv: NanBox, method: u64) {
    let epoch = crate::object::proto_epoch();
    if site.fncall.recv == recv.to_bits() && site.fncall.stamp == epoch {
        return;
    }
    let Some(fh) = recv.as_handle().map(Handle::from_raw) else {
        return;
    };
    // A built-in function (`hasOwnProperty.call(o, k)`): the memo alone,
    // which compiled code may use to identify `f` (`compile_generic`); the
    // call sequence knows no native callee (its slow path calls it).
    let native = ctx.realm.native_at(fh).is_some();
    if !native && !ctx.realm.is_vm_function(fh) {
        return;
    }
    // (The memo watches the closure's own properties where they live.)
    ctx.realm.materialize_fn_proto(fh);
    let Some(aux) = ctx.realm.jit_aux_of(fh) else {
        return;
    };
    if ctx
        .realm
        .jit_object(aux)
        .is_none_or(|o| o.has_own_key("call"))
    {
        return;
    }
    let Some(holder) = ctx.realm.object_proto(fh) else {
        return;
    };
    let Some(slot) = ctx.realm.jit_object(holder).and_then(|o| {
        let k = o.shaped_shape()?.lookup("call")?;
        (o.slot(k).map(NanBox::to_bits) == Some(method))
            .then(|| o.jit_slot_ptr(k))
            .flatten()
    }) else {
        return;
    };
    ctx.realm.watch_link(fh.to_raw(), Some(aux.to_raw()));
    ctx.realm.watch_link(holder.to_raw(), None);
    if !native {
        fill_call_site(ctx, recv, site);
    }
    site.fncall = crate::jit::FnCallMemo {
        recv: recv.to_bits(),
        stamp: crate::object::proto_epoch(),
        slot: slot.cast::<u64>(),
        method,
    };
}

/// Records a construct of the value `ctor` with `new.target` `nt`, which
/// runs the body of the constructor `fh` (function `fid`: `ctor` itself, or
/// past the forwarding constructors `passed`), in `site`'s inline
/// constructor cache (`crate::jit::ConstructFast`) when the identities fix
/// its `[[Construct]]` (`jit_construct_info` having checked the rest): a
/// derived class constructor (`proto` `None`: `this` starts unbound), or a
/// base constructor without an instance-field initializer whose `new.target`
/// is a class constructor, whose `prototype` (`proto`) is then non-writable
/// and non-configurable, or an ordinary function, whose `prototype` data
/// property's slot the record then checks for `proto` on every use; the site
/// holding a way for it. Every cell involved
/// and its auxiliary object are watched, so a later change to their own
/// properties or `[[Prototype]]` (which picks a forwarding constructor's
/// super constructor) retires the record with the prototype epoch.
fn fill_construct_fast(
    ctx: &mut Ctx,
    site: &mut CallSite,
    (fh, fid): (Handle, u32),
    (ctor, passed): (u64, &[Handle]),
    nt: u64,
    proto: Option<Handle>,
) {
    if site.fast.ctor == ctor
        && site.fast.nt == nt
        && site.fast.stamp == crate::object::proto_epoch()
        && proto.map_or(0, Handle::to_raw) == site.fast.proto
    {
        return;
    }
    let Some((n_caps, caps)) = ctx
        .realm
        .vm_function(fh)
        .map(|(_, c)| (c.len(), c.as_ptr().cast::<u64>()))
    else {
        return;
    };
    let Some(target) = site.way_of(u64::from(fid) | ((n_caps as u64) << 32)) else {
        return;
    };
    let Some(aux) = ctx.realm.jit_aux_of(fh) else {
        return;
    };
    if ctx.realm.get_property(fh, super::VM_CTOR).is_none()
        || (proto.is_some() && ctx.realm.get_property(fh, super::FIELDS_KEY).is_some())
    {
        return;
    }
    let mut pslot: *const u64 = core::ptr::null();
    if let Some(p) = proto {
        // `new.target`: a class constructor, its `prototype` fixed, or an
        // ordinary function, its `prototype` checked on every use.
        let Some(nth) = NanBox::from_bits(nt).as_handle().map(Handle::from_raw) else {
            return;
        };
        // SAFETY: `jit_funcs` outlives this call (borrowed down the call tree).
        #[allow(unsafe_code)]
        let funcs = unsafe {
            &*ctx
                .jit_funcs
                .expect("jit_funcs set before generic dispatch")
        };
        let class = ctx
            .realm
            .vm_function(nth)
            .and_then(|(id, _)| funcs.get(id as usize))
            .is_some_and(|f| f.class_ctor);
        let Some(nt_aux) = ctx.realm.jit_aux_of(nth) else {
            return;
        };
        let pv = NanBox::handle(p.to_raw());
        let Some(o) = ctx.realm.jit_object(nt_aux) else {
            return;
        };
        if class
            && o.is_readonly("prototype")
            && o.is_non_configurable("prototype")
            && o.get("prototype").and_then(|v| v.as_handle()) == Some(p.to_raw())
        {
            // Fixed: no per-use check.
        } else {
            // An ordinary function's `prototype`, a writable data property:
            // the record checks its value where it lives (the auxiliary
            // object's slot, which stays put while the watched object keeps
            // its layout).
            let Some(ptr) = o
                .shaped_shape()
                .and_then(|sh| sh.lookup("prototype"))
                .filter(|&k| o.slot(k).map(NanBox::to_bits) == Some(pv.to_bits()))
                .and_then(|k| o.jit_slot_ptr(k))
            else {
                return;
            };
            pslot = ptr.cast::<u64>();
        }
        ctx.realm.watch_link(nth.to_raw(), Some(nt_aux.to_raw()));
    }
    ctx.realm.watch_link(fh.to_raw(), Some(aux.to_raw()));
    for &f in passed {
        let a = ctx.realm.jit_aux_of(f).map(Handle::to_raw);
        ctx.realm.watch_link(f.to_raw(), a);
    }
    site.fast = crate::jit::ConstructFast {
        ctor,
        nt,
        stamp: crate::object::proto_epoch(),
        proto: proto.map_or(0, Handle::to_raw),
        derived: u64::from(proto.is_none()),
        pslot,
        pbits: proto.map_or(0, |p| NanBox::handle(p.to_raw()).to_bits()),
        target,
        caps,
        // (The function whose body the way enters — the constructor's own,
        // or past forwarding constructors the one they forward to, whose
        // `[[Construct]]` with these arguments and `new.target` theirs is:
        // an inlined copy of that body serves either.)
        ident: u64::from(fid) | ((n_caps as u64) << 32),
    };
}

jit_extern! {
/// The `arguments` object a native-call entry makes for its body
/// (`crate::jit::call_seq::MadeArgs`), as `call_with_inner` makes it on
/// entry: over every argument passed (`argc` of them at `argv`), with the
/// callee the native-call header just below them names (a mapped object's
/// `callee`). Never runs user code, never collects.
///
/// # Safety
/// `ctx` the live `Ctx`; `argv` the arguments of a complete native-call
/// header (`FRAME_HEADER` words below it).
pub(crate) fn jit_helper_make_arguments(
    ctx: *mut core::ffi::c_void,
    argc: u64,
    argv: *const u64,
    mapped: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx, args, callee) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            core::slice::from_raw_parts(argv.cast::<NanBox>(), argc as usize),
            NanBox::from_bits(*argv.sub(crate::jit::FRAME_HEADER - 1)),
        )
    };
    let mapped = mapped != 0;
    match ctx.realm.new_arguments_object(args, callee, mapped) {
        Some(h) => NanBox::handle(h.to_raw()).to_bits(),
        None => super::with_host(ctx, |h| h.make_arguments(args, callee, mapped))
            .unwrap_or(NanBox::undefined())
            .to_bits(),
    }
}
}

jit_extern! {
/// The rest parameter's array a native-call entry makes for its body
/// (`crate::jit::call_seq::MadeArgs`), as `call_with_inner` binds it: the
/// arguments past the `fixed` parameters before it (`argc` of them in all
/// at `argv`). Never runs user code, never collects.
///
/// # Safety
/// `ctx` the live `Ctx`; `argv` points at `argc` arguments.
pub(crate) fn jit_helper_make_rest(
    ctx: *mut core::ffi::c_void,
    argc: u64,
    argv: *const u64,
    fixed: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx, args) = unsafe {
        (
            &mut *(ctx as *mut Ctx),
            core::slice::from_raw_parts(argv.cast::<NanBox>(), argc as usize),
        )
    };
    let rest = args.get(fixed as usize..).unwrap_or(&[]).to_vec();
    NanBox::handle(ctx.realm.new_array(rest).to_raw()).to_bits()
}
}

jit_extern! {
/// The `this` of a `new` its site's inline constructor cache serves
/// (`crate::jit::ConstructAllocHelper`): a fresh ordinary object whose
/// `[[Prototype]]` is `proto`, as `jit_construct_info` makes it.
///
/// # Safety
/// `ctx` the live `Ctx`; `proto` the raw handle of a live object.
pub(crate) fn jit_construct_alloc(ctx: *mut core::ffi::c_void, proto: u64) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let obj = ctx.realm.jit_new_object_with_proto(Handle::from_raw(proto));
    NanBox::handle(obj.to_raw()).to_bits()
}
}

jit_extern! {
/// A construct's result when the constructor body returned the heap value
/// `result`, or `this` started unbound (`crate::jit::ConstructResultHelper`):
/// `result` if it is an object, else `this` — `vm_construct`'s last step;
/// for a derived constructor, the `ReferenceError` (unbound `this`) or
/// `TypeError` (anything else) it throws, pending.
///
/// # Safety
/// `ctx` the live `Ctx`.
pub(crate) fn jit_construct_result(
    ctx: *mut core::ffi::c_void,
    result: u64,
    this: u64,
) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    if super::is_object_value(&ctx.realm, NanBox::from_bits(result)) {
        return result;
    }
    if !NanBox::from_bits(this).is_tdz() {
        return this;
    }
    // A derived constructor's body result (`Op::DerivedResult`), checked as
    // `vm_construct` checks it.
    let e = if NanBox::from_bits(result).is_tdz() {
        super::vm_error(
            ctx,
            "ReferenceError",
            "Must call super constructor in derived class before accessing 'this' or returning from derived constructor",
        )
    } else {
        super::vm_error(
            ctx,
            "TypeError",
            "Derived constructors may only return object or undefined",
        )
    };
    ctx.jit_pending_fault = Some(VmError::Thrown(e));
    NanBox::jit_throw_bits()
}
}

jit_extern! {
/// `super(…)` when `this` is already bound (`crate::jit::SuperTwiceHelper`):
/// the `ReferenceError` the interpreter's `super(…)` throws, pending.
///
/// # Safety
/// `ctx` the live `Ctx`.
pub(crate) fn jit_super_twice(ctx: *mut core::ffi::c_void) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    let e = super::vm_error(
        ctx,
        "ReferenceError",
        "Super constructor may only be called once",
    );
    ctx.jit_pending_fault = Some(VmError::Thrown(e));
    NanBox::jit_throw_bits()
}
}

jit_extern! {
/// A method call's callee lookup for the native call sequence
/// (`crate::jit::MethodHelper`), when the site's inline chain cache missed:
/// exactly the case `jit_helper_call_method` enters directly — a hosted call,
/// not the legacy `caller`, whose method (through the site's property cache's
/// chain cache) is a VM closure — reported as [`jit_callee_info`] does, with
/// the closure stored to `out`; and the site's inline cache refilled from the
/// receiver. Pure: it only reads (and refills the caches), so the slow path
/// may repeat it.
///
/// # Safety
/// `ctx` the live `Ctx`; `site` the calling `JitProto`'s method site; `out`
/// writable.
pub(crate) fn jit_method_info(
    ctx: *mut core::ffi::c_void,
    recv: u64,
    site: *mut crate::jit::MethodSite,
    out: *mut u64,
) -> CalleeInfo {
    const NONE: CalleeInfo = CalleeInfo {
        key: u64::MAX,
        caps: core::ptr::null(),
    };
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let (ctx_ref, site) = unsafe { (&mut *(ctx as *mut Ctx), &mut *site) };
    // SAFETY: the site's property cache, owned by the same `JitProto`.
    #[allow(unsafe_code)]
    let cache = unsafe { &mut *site.cache.cast::<crate::ic::PropertyCache>() };
    let key = site.key();
    debug_assert_eq!(ctx_ref.host.is_some(), ctx_ref.jit_rt.hosted);
    // A site that last called a built-in (`s.charCodeAt`, `m.get`, …) goes
    // straight to its helper, which serves it (and, if the method has become
    // a VM closure, enters that compiled too).
    if ctx_ref.host.is_none() || key == "caller" || super::native_call::is_native_site(cache) {
        return NONE;
    }
    match super::vm_method_of_cached(ctx_ref, NanBox::from_bits(recv), key, cache) {
        Some(f) => {
            if let Some(h) = NanBox::from_bits(recv).as_handle() {
                site.fill(&mut ctx_ref.realm, Handle::from_raw(h));
            }
            // SAFETY: see the function contract.
            #[allow(unsafe_code)]
            unsafe {
                *out = f.to_bits();
            }
            jit_callee_info(ctx, f.to_bits())
        }
        None => NONE,
    }
}
}

/// Where the call sequence finds the state it maintains (see
/// `crate::jit::CallLayout`).
pub(super) fn call_layout() -> crate::jit::CallLayout {
    use core::mem::offset_of;
    let i = |v: usize| i32::try_from(v).expect("layout offset fits in i32");
    // A `Vec`'s length word sits at the same offset whatever its element type.
    let probe: alloc::vec::Vec<NanBox> = alloc::vec::Vec::with_capacity(5);
    let len_off = vec_len_offset(&probe);
    // The handler stack's other two words and its entries' layout, for the
    // inline push (`None`, and no inline push, unless both are known).
    let words = handler_vec_words(len_off);
    let (h_ptr, h_cap) = words.unwrap_or((0, 0));
    let handler_entry = (words.is_some()
        && core::mem::size_of::<(usize, Reg)>() == 16
        && core::mem::align_of::<(usize, Reg)>() == 8)
        .then(|| {
            (
                i(offset_of!((usize, Reg), 0)),
                i(offset_of!((usize, Reg), 1)),
            )
        });
    crate::jit::CallLayout {
        stack: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, stack)),
        call_depth: i(offset_of!(Ctx<'static>, call_depth)),
        realm: i(offset_of!(Ctx<'static>, realm)),
        total_depth: i(offset_of!(crate::realm::Realm, vm_total_depth)),
        hl: i(offset_of!(crate::realm::Realm, vm_mark)),
        max_depth: i(offset_of!(crate::realm::Realm, limits)
            + offset_of!(crate::limits::Limits, max_call_depth)),
        // (The guard of the main realm's fast paths: the running realm is a
        // created one.)
        multi_realm: i(offset_of!(crate::realm::Realm, in_created_realm)),
        calls_off: i(offset_of!(crate::realm::Realm, jit_calls_off)),
        tagless: i(offset_of!(crate::realm::Realm, jit_tagless)),
        str_special: i(offset_of!(crate::realm::Realm, str_special)),
        callee_len: i(offset_of!(crate::realm::Realm, vm_mark)),
        hosted: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, hosted)),
        main_realm: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, main_realm)),
        vmfn_plain: i(crate::realm::Realm::jit_vmfn_plain_offset()),
        rooted: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, rooted_regs)),
        susp: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, suspended)),
        handlers_len: i(offset_of!(Ctx<'static>, jit_rt)
            + offset_of!(TierRuntime, handlers)
            + len_off),
        handlers_base: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, base)),
        handlers_ptr: i(offset_of!(Ctx<'static>, jit_rt)
            + offset_of!(TierRuntime, handlers)
            + h_ptr),
        handlers_cap: i(offset_of!(Ctx<'static>, jit_rt)
            + offset_of!(TierRuntime, handlers)
            + h_cap),
        max_handlers: i(offset_of!(crate::realm::Realm, limits)
            + offset_of!(crate::limits::Limits, max_handler_depth)),
        handler_entry,
        poll: poll_layout(),
        gens: gen_layout(),
    }
}

/// [`crate::jit::GenLayout`]: where a native generator resumption finds the
/// frame cell's fields, the running list and the heap's epoch.
fn gen_layout() -> crate::jit::GenLayout {
    use core::mem::offset_of;
    let i = |v: usize| i32::try_from(v).expect("layout offset fits in i32");
    let f = crate::cell::jit_frame_layout();
    let (live, live_n, heap_epoch, poison) = crate::realm::Realm::jit_gen_native_offsets();
    crate::jit::GenLayout {
        frame_disc: f.disc,
        frame_box: i(f.boxed),
        f_func: i(f.func),
        f_pc: i(f.pc),
        f_dst: i(f.dst),
        f_state: i(f.state),
        f_regs_ptr: i(f.regs_ptr),
        f_regs_len: i(f.regs_len),
        f_handlers_len: i(f.handlers_len),
        s_yield: super::GEN_SUSPENDED_YIELD as u8,
        s_start: super::GEN_SUSPENDED_START as u8,
        s_executing: super::GEN_EXECUTING as u8,
        live: i(live),
        live_n: i(live_n),
        live_max: i(crate::realm::GEN_NATIVE_MAX),
        heap_epoch: i(heap_epoch),
        poison: i(poison),
        scratch: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, gen_scratch)),
    }
}

/// The byte offsets of the buffer pointer and capacity words inside a
/// handler stack `Vec<(usize, Reg)>` (three words in an unspecified order),
/// found on a probe whose three words all differ; `None` when they could
/// not be told apart, or its length word is not where `len_off` says (the
/// inline handler push is then not used).
fn handler_vec_words(len_off: usize) -> Option<(usize, usize)> {
    type V = alloc::vec::Vec<(usize, Reg)>;
    if core::mem::size_of::<V>() != 3 * 8 {
        return None;
    }
    let mut v: V = alloc::vec::Vec::with_capacity(7);
    v.extend_from_slice(&[(1, 1), (2, 2), (3, 3)]);
    // SAFETY: a `Vec` is exactly three `usize`-sized words (checked above).
    #[allow(unsafe_code)]
    let w = unsafe { core::ptr::read((&v as *const V).cast::<[usize; 3]>()) };
    let (ptr, cap, len) = (v.as_ptr() as usize, v.capacity(), v.len());
    if ptr == cap || cap == len || ptr == len {
        return None;
    }
    let at = |x: usize| {
        let mut k = (0..3).filter(|&k| w[k] == x);
        match (k.next(), k.next()) {
            (Some(k), None) => Some(k * 8),
            _ => None,
        }
    };
    (at(len)? == len_off).then_some(())?;
    Some((at(ptr)?, at(cap)?))
}

/// [`crate::jit::PollLayout`]: where the inline back-edge poll reads the
/// conditions of [`jit_helper_backedge`]'s early return.
fn poll_layout() -> crate::jit::PollLayout {
    use core::mem::offset_of;
    let i = |v: usize| i32::try_from(v).expect("layout offset fits in i32");
    let (allocs, threshold) = crate::realm::Realm::jit_gc_trigger_offsets();
    crate::jit::PollLayout {
        agents: i(offset_of!(crate::realm::Realm, agents_active)),
        interrupt: interrupt_none_is_null().then(|| i(offset_of!(crate::realm::Realm, interrupt))),
        allocs: i(allocs),
        threshold: i(threshold),
        exit_regs: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, exit_regs)),
        interval: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, poll_interval)),
        demote: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, demote)),
        leave_soon: i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, leave_soon)),
        site_req: site_poll_enabled()
            .then(|| i(offset_of!(Ctx<'static>, jit_rt) + offset_of!(TierRuntime, site_req))),
    }
}

/// Whether an `Option<Interrupt>` is one word that is zero exactly when it is
/// `None` (the null-pointer niche of the `Arc` inside), so compiled code can
/// test "no interrupt handle" with one compare.
fn interrupt_none_is_null() -> bool {
    type Opt = Option<crate::interrupt::Interrupt>;
    if core::mem::size_of::<Opt>() != 8 {
        return false;
    }
    let word = |o: &Opt| {
        // SAFETY: `Opt` is exactly eight bytes (checked above), all of them
        // initialized (a pointer-sized niche-optimized enum has no padding).
        #[allow(unsafe_code)]
        unsafe {
            core::ptr::read((o as *const Opt).cast::<u64>())
        }
    };
    word(&None) == 0 && word(&Some(crate::interrupt::Interrupt::new())) != 0
}

/// The byte offset of the length word inside `v` (a `Vec` is three words —
/// pointer, capacity, length — in an unspecified order), found by pushing an
/// element and seeing which word changed by one.
fn vec_len_offset(v: &[NanBox]) -> usize {
    let words = |v: &alloc::vec::Vec<NanBox>| -> [usize; 3] {
        // SAFETY: a `Vec` is exactly three `usize`-sized words (checked below).
        #[allow(unsafe_code)]
        unsafe {
            core::ptr::read((v as *const alloc::vec::Vec<NanBox>).cast::<[usize; 3]>())
        }
    };
    assert_eq!(core::mem::size_of::<alloc::vec::Vec<NanBox>>(), 3 * 8);
    let mut w = v.to_vec();
    w.reserve(8);
    let before = words(&w);
    w.push(NanBox::undefined());
    let after = words(&w);
    let at = (0..3)
        .find(|&k| after[k] == before[k] + 1 && after[k] == w.len())
        .expect("Vec length word");
    at * 8
}

/// The realm's activation stack (`vm_callee_stack`, `vm_callee_args`,
/// `vm_args_buf`) merged with the native-call headers on the register stack —
/// the full innermost-last list of VM activations the legacy `f.caller` /
/// `f.arguments` read, with each one's recorded count of activations no
/// record shows (`Realm::vm_mark`). `None` when no native call is in flight
/// (the realm's stacks are already the whole list).
#[allow(clippy::type_complexity)]
pub(super) fn callee_view(
    ctx: &Ctx,
) -> Option<(
    alloc::vec::Vec<NanBox>,
    alloc::vec::Vec<usize>,
    alloc::vec::Vec<NanBox>,
    alloc::vec::Vec<u32>,
)> {
    let st = STACK.with(|o| o.stack);
    // Native activations, innermost first: (stack mark, callee, arguments,
    // hidden count).
    let mut natives: alloc::vec::Vec<(usize, NanBox, &[NanBox], u32)> = alloc::vec::Vec::new();
    // SAFETY: this thread's stack; every header below `top` was written by a
    // call sequence and is linked from `frames`. No compiled code runs now.
    #[allow(unsafe_code)]
    unsafe {
        let mut f = (*st).frames;
        while !f.is_null() {
            let argc = crate::jit::header_argc(*f.add(3));
            // (The mark and the count share a word: `Realm::vm_mark`.)
            let mark = *f.add(2);
            natives.push((
                (mark & 0xffff_ffff) as usize,
                NanBox::from_bits(*f.add(1)),
                core::slice::from_raw_parts(f.add(FRAME_HEADER).cast::<NanBox>(), argc),
                (mark >> 32) as u32,
            ));
            f = (*f) as *mut u64;
        }
    }
    if natives.is_empty() {
        return None;
    }
    natives.reverse();
    let r = &ctx.realm;
    let n = r.vm_callee_stack.len();
    let mut callees = alloc::vec::Vec::new();
    let mut starts = alloc::vec::Vec::new();
    let mut buf = alloc::vec::Vec::new();
    let mut hidden = alloc::vec::Vec::new();
    let mut push = |c: NanBox, a: &[NanBox], h: u32| {
        callees.push(c);
        starts.push(buf.len());
        buf.extend_from_slice(a);
        hidden.push(h);
    };
    // (A realm entry's argument start, without its hidden count.)
    let start_of = |w: usize| w & 0xffff_ffff;
    let mut k = 0;
    for i in 0..=n {
        // A native activation whose call saw `i` realm entries sits above them.
        while k < natives.len() && (natives[k].0 <= i || i == n) {
            push(natives[k].1, natives[k].2, natives[k].3);
            k += 1;
        }
        if i < n {
            let w = r.vm_callee_args[i];
            let end = r
                .vm_callee_args
                .get(i + 1)
                .map_or(r.vm_args_buf.len(), |&e| start_of(e));
            push(
                r.vm_callee_stack[i],
                &r.vm_args_buf[start_of(w)..end],
                (w as u64 >> 32) as u32,
            );
        }
    }
    Some((callees, starts, buf, hidden))
}

/// Whether the function `proto` may be entered by [`call_compiled`]: a plain
/// VM closure body (not a class constructor, async or generator one) that is
/// hot and already compiled to the generic tier — its compiled body, if so.
fn direct_target(proto: &FnProto) -> Option<Rc<crate::jit::JitProto>> {
    // (`new.target` is fine: the callee's register starts `undefined`, a
    // call's `new.target`. So is an `arguments` object: a native-call entry
    // makes it from its header, `crate::jit::call_seq::MadeArgs`, and
    // `call_compiled_with`'s framed call as `call_with_inner` does.)
    if proto.class_ctor
        || proto.is_async
        || proto.is_generator
        || (proto.rest_from.is_some() && !rest_direct_on())
        || !call_is_hot(proto.tier.has_body())
    {
        return None;
    }
    match proto.tier.jit() {
        Some(Some(j)) if j.is_generic() => Some(j),
        Some(Some(_)) => generic_twin(proto),
        _ => None,
    }
}

/// Whether a call of a rest-parameter function may enter its compiled body
/// directly ([`direct_target`], [`construct_target`]; `KATAAN_JIT_REST_DIRECT=0`
/// turns it off, read once per process).
fn rest_direct_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_REST_DIRECT").is_none_or(|v| v != "0"))
}

/// The generic-tier body compiled callers enter for a function whose own
/// native code is an Int/Float-tier body: those have no native-call entry,
/// so without it every call from compiled code took the interpreter's call
/// (several times the cost of the call sequence). Only for a body without a
/// loop or a static call — straight-line code, where the unboxed tier gains
/// nothing over the generic one; a loop or a recursion (`fib`) keeps its
/// Int-tier body. Both are compilations of the same bytecode, so either one
/// runs any call exactly.
fn generic_twin(proto: &FnProto) -> Option<Rc<crate::jit::JitProto>> {
    if let Some(t) = proto.tier.twin() {
        return t;
    }
    let straight = !proto.ops.iter().enumerate().any(|(pc, op)| match op {
        Op::Jump { target } | Op::JumpIfFalse { target, .. } => *target <= pc,
        Op::Call { .. } => true,
        _ => false,
    });
    let twin = straight
        .then(|| {
            crate::jit::JitProto::compile_generic_warm(
                proto,
                &super::jit_generic_helpers(),
                &super::tier_warm(proto),
            )
        })
        .flatten()
        .filter(|j| j.is_generic())
        .map(Rc::new);
    proto.tier.set_twin(twin.clone());
    twin
}

jit_extern! {
/// The generic-tier loop back-edge poll — what the interpreter does on a
/// backward `Jump`: observe a host interrupt, give a scheduled agent its turn,
/// and offer the GC a safepoint over this frame's registers. Returns the number
/// of back-edges until the next poll, or the throw sentinel (with
/// `VmError::Interrupted` pending).
///
/// # Safety
/// As [`jit_helper_exec_op`]; `ops`/`n_ops` is the running bytecode.
pub(crate) fn jit_helper_backedge(
    ctx: *mut core::ffi::c_void,
    regs: *mut u64,
    n_regs: usize,
    ops: *const Op,
    n_ops: usize,
    header: usize,
) -> u64 {
    let regs_addr = regs as usize;
    // SAFETY: as `jit_helper_exec_op`.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx as *mut Ctx) };
    // The usual poll has nothing to do: no interrupt, no agents, no
    // collection due, and not the activation that may leave (the body of a
    // short loop polls at its first back-edge on every call).
    if !ctx.realm.agents_active
        && regs_addr != ctx.jit_rt.exit_regs
        && !ctx.jit_rt.demote
        && ctx.jit_rt.site_req == 0
        && !super::vm_safepoint_due(ctx)
        && !ctx
            .realm
            .interrupt
            .as_ref()
            .is_some_and(crate::interrupt::Interrupt::is_tripped)
    {
        refresh_poll_interval(ctx, true);
        return ctx.jit_rt.poll_interval;
    }
    #[allow(unsafe_code)]
    let funcs = unsafe {
        &*ctx
            .jit_funcs
            .expect("jit_funcs set before generic dispatch")
    };
    #[allow(unsafe_code)]
    let regs = unsafe { core::slice::from_raw_parts(regs.cast::<NanBox>(), n_regs) };
    // SAFETY: the `JitProto`'s owned bytecode, alive while its code runs.
    #[allow(unsafe_code)]
    let program = unsafe { core::slice::from_raw_parts(ops, n_ops) };
    if ctx
        .realm
        .interrupt
        .as_ref()
        .is_some_and(crate::interrupt::Interrupt::is_tripped)
    {
        ctx.jit_pending_fault = Some(VmError::Interrupted);
        return NanBox::jit_throw_bits();
    }
    if ctx.realm.agents_active {
        if vm_agent_tick(ctx) {
            ctx.jit_pending_fault = Some(VmError::Interrupted);
            return NanBox::jit_throw_bits();
        }
        vm_safepoint(ctx, funcs, program, regs);
        return if regs_addr == ctx.jit_rt.exit_regs && wants_to_leave(ctx, funcs, header) {
            NanBox::jit_exit_bits()
        } else {
            1
        };
    }
    vm_safepoint(ctx, funcs, program, regs);
    if regs_addr == ctx.jit_rt.exit_regs && wants_to_leave(ctx, funcs, header) {
        ctx.jit_rt.leave_soon = false;
        return NanBox::jit_exit_bits();
    }
    if regs_addr == ctx.jit_rt.exit_regs {
        leave_soon(ctx);
    }
    if core::mem::take(&mut ctx.jit_rt.demote) {
        demote_poll(ctx, funcs, ops);
    }
    // (A property site's request: `site_request`.)
    let req = core::mem::take(&mut ctx.jit_rt.site_req);
    if req != 0 {
        site_request(ctx, funcs, req);
    }
    // (As the usual poll: the realm-making interval lasts only while realms
    // are made. The activation that may leave polls here every time, and
    // kept [`REALM_POLL_INTERVAL`] for good once a realm had been made.)
    refresh_poll_interval(ctx, true);
    ctx.jit_rt.poll_interval
}
}

/// How many back-edge polls [`leave_soon`] lets find a header where the
/// activation does not leave before it gives up.
const LEAVE_TRIES: u32 = 256;

/// For a back-edge poll of the activation that may leave, at a loop header
/// where it does not (an inlined callee's, which has no header of the
/// function's own): when its body wants to be recompiled for a demotion
/// (`JitProto::wants_demote`: an integer version found a value no int32,
/// most likely in that inlined loop) and has loops of its own that enclose
/// an inlined callee's loop (`JitProto::leaves_soon`), their back-edges
/// poll from now on ([`TierRuntime::leave_soon`]), so the activation leaves
/// at the first header of its own where the recompilation helps (the body
/// [`demote_poll`] compiles), instead of finishing in a body whose integer
/// version keeps bailing (or is never tried again). At most
/// [`LEAVE_TRIES`] polls per wait.
fn leave_soon(ctx: &mut Ctx) {
    if ctx.jit_rt.exit_jit.is_null() {
        return;
    }
    // SAFETY: as in `wants_to_leave`.
    #[allow(unsafe_code)]
    let jit = unsafe { &*ctx.jit_rt.exit_jit };
    if !jit.leaves_soon() {
        ctx.jit_rt.leave_soon = false;
        return;
    }
    if !ctx.jit_rt.leave_soon {
        if ctx.jit_rt.leave_tries != u32::MAX {
            ctx.jit_rt.leave_soon = true;
            ctx.jit_rt.leave_tries = LEAVE_TRIES;
        }
    } else if ctx.jit_rt.leave_tries <= 1 {
        // (Given up: the activation finishes in its body.)
        ctx.jit_rt.leave_soon = false;
        ctx.jit_rt.leave_tries = u32::MAX;
    } else {
        ctx.jit_rt.leave_tries -= 1;
    }
}

/// Whether a property site's cache path asks for its body's recompilation
/// ([`site_request`]); `KATAAN_JIT_SITEPOLL=0` turns it off (read once per
/// process).
pub(crate) fn site_poll_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SITEPOLL").is_none_or(|v| v != "0"))
}

/// A back-edge poll that found a property site's request
/// ([`TierRuntime::site_req`]): the body running bytecode `ops` took that
/// site's cache path many times (a layout its code does not have compiled
/// in). Nothing else may ever recompile it — a body compiled callers enter
/// never leaves at a back-edge, so one compiled in one phase of a program
/// would keep that phase's layouts — so when one of its sites has settled
/// on a layout its code lacks (`JitProto::wants_site_recompile`), the
/// function is recompiled now: its later calls run the new code, while
/// running activations finish in the old one.
fn site_request(ctx: &mut Ctx, funcs: &[FnProto], ops: u64) {
    let body = |id: usize| match funcs.get(id).map(|p| p.tier.jit()) {
        Some(Some(Some(j))) if j.runs(ops as usize as *const Op) => Some(j),
        _ => None,
    };
    let (at, memo) = ctx.jit_rt.site_memo;
    let found = if at == ops as usize {
        body(memo).map(|j| (memo, j))
    } else {
        let f = (0..funcs.len()).find_map(|id| body(id).map(|j| (id, j)));
        // (A body no function runs any longer, superseded: remembered as
        // none, until another asks.)
        ctx.jit_rt.site_memo = (ops as usize, f.as_ref().map_or(usize::MAX, |f| f.0));
        f
    };
    if let Some((id, jit)) = found
        && jit.wants_site_recompile()
    {
        let _ = recompile(ctx, funcs, id, &jit, &[], "recompile/site");
    }
}

/// A back-edge poll after an integer version asked for a register's
/// demotion (`TierRuntime::demote`), in an activation that cannot leave to
/// be recompiled (one a compiled caller called): the polling body's
/// function, if its body `wants_demote`, is recompiled now — its later
/// calls run the new code; this activation finishes in the old one.
fn demote_poll(ctx: &mut Ctx, funcs: &[FnProto], ops: *const Op) {
    let Some((id, jit)) = funcs
        .iter()
        .enumerate()
        .find_map(|(id, p)| match p.tier.jit() {
            Some(Some(j)) if j.runs(ops) => Some((id, j)),
            _ => None,
        })
    else {
        return;
    };
    if jit.wants_demote() {
        let _ = recompile(ctx, funcs, id, &jit, &[], "recompile/demote");
    }
}

/// `KATAAN_JIT_EXIT_STRESS` (a test knob, read once per process): every
/// back-edge of an activation that may leave at a loop header polls and
/// leaves there, to be recompiled while the budget lasts and re-entered
/// unchanged after.
fn exit_stress() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_EXIT_STRESS").is_some_and(|v| v != "0"))
}

/// Whether the polling activation, the one that may leave
/// ([`TierRuntime`]'s exit fields: its window is the one polling), should
/// leave at loop header `header` to be recompiled: its body wants it
/// (`JitProto::wants_recompile`). Records the header if so.
fn wants_to_leave(ctx: &mut Ctx, funcs: &[FnProto], header: usize) -> bool {
    if ctx.jit_rt.exit_jit.is_null() {
        return false;
    }
    // SAFETY: `exit_jit` is the body of the activation whose window is
    // `regs`, alive (its caller holds it) while that activation runs.
    #[allow(unsafe_code)]
    let jit = unsafe { &*ctx.jit_rt.exit_jit };
    // (The function's own pc: an inlining body numbers its ops otherwise.
    // An inlined callee's loop has none — its activation is pending, the
    // interpreter has no frame to resume — so it never leaves.)
    let own = jit.orig_pc(header);
    if own == usize::MAX
        || (!exit_stress() && !jit.wants_recompile(header, &|k| could_inline(funcs, k)))
    {
        return false;
    }
    ctx.jit_rt.resume = Some(own);
    true
}

/// Whether the function with callee key `key` (`function id | capture count
/// << 32`) could be inlined at a call site ([`inline_candidate_key`]'s own
/// test of the callee): a call site that settled on any other is no reason
/// to recompile its caller, which would inline nothing more
/// (`JitProto::wants_recompile`). `KATAAN_JIT_COLDINL=0` (read once per
/// process) counts every callee.
fn could_inline(funcs: &[FnProto], key: u64) -> bool {
    if !crate::jit::cold_inl_enabled() {
        return true;
    }
    funcs
        .get((key & 0xffff_ffff) as usize)
        .is_some_and(|p| crate::jit::inline::callee_ok(p) || crate::jit::inline::construct_ok(p))
}

/// Whether the generic tier inlines calls (`KATAAN_JIT_INLINE=0` turns it
/// off; read once per process).
fn inline_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_INLINE").is_none_or(|v| v != "0"))
}

/// Per pc of a body whose call sites' callee feedback is `hints`: whether
/// every callee the site called needs a native-call header (`crate::jit::
/// with_call_hdr`): a sloppy ordinary function while code can read its
/// legacy `f.caller` / `f.arguments` (`crate::legacy_reach`: they find
/// its activation by it), one reading `new.target`, or
/// one with `try` regions (entered through its handler-segment entry).
pub(super) fn call_hdr_pcs(
    funcs: &[FnProto],
    hints: &[crate::ic::CalleeHint],
) -> alloc::vec::Vec<bool> {
    use crate::ic::CalleeHint;
    let needs = |fid: u32| {
        funcs.get(fid as usize).is_some_and(|p| {
            (p.legacy && crate::legacy_reach::reachable())
                || p.ops.iter().any(|o| {
                    matches!(o, Op::LoadNewTarget { .. })
                        || (!crate::jit::inline_hframe_enabled()
                            && matches!(o, Op::PushHandler { .. } | Op::PopHandler))
                })
        })
    };
    hints
        .iter()
        .map(|h| match h {
            CalleeHint::One(k) => needs(*k as u32),
            CalleeHint::Poly(_) => h.poly_fns().into_iter().all(needs),
            CalleeHint::None | CalleeHint::Mixed => false,
        })
        .collect()
}

/// The pcs of `proto`'s call sites with no callee feedback in `hints` (none
/// to inline when it is compiled): a body recompiles when one of them settles
/// on a single callee (`JitProto::note_cold_calls`). A property read or
/// write counts as a call site when its cache in `ic` (the interpreter's)
/// found an inherited accessor on the chain ([`accessor_site`]): a setter
/// the site reached once or twice before the body was compiled, too few
/// times to note it, is inlined once the compiled site's call cache takes it.
pub(super) fn cold_call_pcs(
    proto: &FnProto,
    hints: &[crate::ic::CalleeHint],
    ic: &[crate::ic::PropertyCache],
) -> alloc::vec::Vec<usize> {
    if !inline_enabled() {
        return alloc::vec::Vec::new();
    }
    proto
        .ops
        .iter()
        .enumerate()
        .filter(|&(pc, op)| {
            (matches!(
                op,
                Op::CallMethod { .. }
                    | Op::CallValue { .. }
                    | Op::CallWithMethod { .. }
                    | Op::CallKey { .. }
                    | Op::Construct { .. }
                    | Op::SuperCallArgs { .. }
                    | Op::CallSpreadPlain { .. }
            ) || (matches!(
                op,
                Op::GetProp { .. } | Op::SetProp { .. } | Op::SetPropStrict { .. }
            ) && ic.get(pc).is_some_and(accessor_site)))
                && hints
                    .get(pc)
                    .is_none_or(|h| *h == crate::ic::CalleeHint::None)
        })
        .map(|(pc, _)| pc)
        .collect()
}

/// Whether a property site's cache found an accessor on the receiver's
/// prototype chain (any entry of its chain cache).
fn accessor_site(c: &crate::ic::PropertyCache) -> bool {
    let mut e = c.chain.as_deref();
    while let Some(ch) = e {
        if ch.accessor {
            return true;
        }
        e = ch.alt.as_deref();
    }
    false
}

/// The callee functions `caller`'s call site at pc `pc` inlines: the VM
/// functions its feedback `hints` names (one, or each of a polymorphic
/// site's), each with its warm inline caches (its compiled body's, else its
/// interpreter's) and the callees of its own call sites (by its own
/// feedback: its compiled body's, else its interpreter's), which its spliced
/// body inlines in turn. Whether they can be inlined at all is
/// `crate::jit::inline`'s to decide.
pub(super) fn inline_candidate<'a>(
    funcs: &'a [FnProto],
    caller: usize,
    hints: &[crate::ic::CalleeHint],
    pc: usize,
) -> alloc::vec::Vec<crate::jit::inline::Candidate<'a>> {
    let keys: alloc::vec::Vec<u64> = match hints.get(pc) {
        Some(&crate::ic::CalleeHint::One(key)) => alloc::vec![key],
        Some(h) => h
            .poly_fns()
            .into_iter()
            .filter_map(|f| {
                let p = funcs.get(f as usize)?;
                Some(u64::from(f) | ((p.n_captures as u64) << 32))
            })
            .collect(),
        None => alloc::vec::Vec::new(),
    };
    keys.into_iter()
        .filter_map(|k| inline_candidate_one(funcs, caller, k))
        .collect()
}

/// [`inline_candidate`] for the callee key `key`.
fn inline_candidate_one(
    funcs: &[FnProto],
    caller: usize,
    key: u64,
) -> Option<crate::jit::inline::Candidate<'_>> {
    let mut c = inline_candidate_key(funcs, caller, key)?;
    c.nested = nested_candidates(funcs, caller, &c, false);
    // (A derived constructor's `super(…)` callee, itself derived, brings its
    // own `super(…)` callee: `inline::super_nested`.)
    // (Any other callee brings the callees of its own call sites: the third
    // level, `inline::third_level`.)
    for (p, n) in &mut c.nested {
        if matches!(c.proto.ops.get(*p), Some(Op::SuperCallArgs { .. })) {
            if n.proto.derived {
                n.nested = nested_candidates(funcs, caller, n, true);
            }
        } else {
            n.nested = nested_candidates(funcs, caller, n, false);
        }
    }
    Some(c)
}

/// The callees of `c`'s own call sites, by its feedback (its compiled
/// body's, else its interpreter's) — of its `super(…)` sites only when
/// `supers` — never `caller` itself, whose body is being compiled.
fn nested_candidates<'a>(
    funcs: &'a [FnProto],
    caller: usize,
    c: &crate::jit::inline::Candidate<'a>,
    supers: bool,
) -> alloc::vec::Vec<(usize, crate::jit::inline::Candidate<'a>)> {
    let fid = (c.key & 0xffff_ffff) as usize;
    let proto = c.proto;
    let own = match proto.tier.jit() {
        Some(Some(j)) if j.is_generic() => j.call_hints(),
        _ => alloc::vec::Vec::new(),
    };
    let interp = super::tier_hints(proto);
    // (A callee key list of a hint: one function, or a polymorphic site's.)
    let keys_of = |h: &crate::ic::CalleeHint| -> alloc::vec::Vec<u64> {
        match *h {
            crate::ic::CalleeHint::One(k) => alloc::vec![k],
            crate::ic::CalleeHint::Poly(_) => h
                .poly_fns()
                .into_iter()
                .filter_map(|f| {
                    let q = funcs.get(f as usize)?;
                    Some(u64::from(f) | ((q.n_captures as u64) << 32))
                })
                .collect(),
            _ => alloc::vec::Vec::new(),
        }
    };
    let mut out = alloc::vec::Vec::new();
    for (p, op) in proto.ops.iter().enumerate() {
        if supers && !matches!(op, Op::SuperCallArgs { .. }) {
            continue;
        }
        let none = crate::ic::CalleeHint::None;
        let (h_own, h_int) = (own.get(p).unwrap_or(&none), interp.get(p).unwrap_or(&none));
        let accessor = matches!(
            op,
            Op::GetProp { .. } | Op::SetProp { .. } | Op::SetPropStrict { .. }
        );
        let keys: alloc::vec::Vec<u64> = if accessor {
            // A property site's accessors, polymorphic or not (a base-class
            // method's `this.x = v` over subclasses that override the
            // setter: each way, as at a site of the caller's own,
            // `inline::expand`), as the compiled body's and the
            // interpreter's caches saw them together: the compiled body
            // may have been made before the site was reached much.
            let mut ks = keys_of(h_own);
            for k in keys_of(h_int) {
                if !ks.contains(&k) {
                    ks.push(k);
                }
            }
            // (What the copies of this site in the body being recompiled
            // learned: `INLINED_ACCESSORS`; a key without its capture count
            // is a polymorphic hint's, completed from the function table.)
            INLINED_ACCESSORS.with(|ia| {
                for (f, pc, keys) in ia.borrow().iter() {
                    if *f as usize != fid || *pc != p {
                        continue;
                    }
                    for &k in keys {
                        let k = match funcs.get((k & 0xffff_ffff) as usize) {
                            Some(q) if k >> 32 == 0 => {
                                (k & 0xffff_ffff) | ((q.n_captures as u64) << 32)
                            }
                            _ => k,
                        };
                        if !ks.contains(&k) {
                            ks.push(k);
                        }
                    }
                }
            });
            if ks.len() > crate::ic::CalleeHint::POLY_MAX {
                continue;
            }
            ks
        } else {
            match (h_own, h_int) {
                (&crate::ic::CalleeHint::One(k), _)
                | (&crate::ic::CalleeHint::None, &crate::ic::CalleeHint::One(k)) => {
                    alloc::vec![k]
                }
                _ => continue,
            }
        };
        for k in keys {
            let Some(n) = inline_candidate_key(funcs, fid, k) else {
                continue;
            };
            // (Within the plain limits: only a call site of the caller's own
            // loops takes the larger ones, `inline::limits`.)
            let plain = crate::jit::inline::callee_ok_plain(n.proto)
                || crate::jit::inline::construct_ok(n.proto);
            // (Not the outer caller again: its body is being compiled.)
            if plain && (n.key & 0xffff_ffff) as usize != caller {
                out.push((p, n));
            }
        }
    }
    out
}

std::thread_local! {
    /// While a body is recompiled: the accessors its inlined callees'
    /// property sites inlined or called since
    /// (`JitProto::inlined_accessor_hints`, `(function id, pc, keys)`), which
    /// [`nested_candidates`] adds to the callees' own feedback: a base-class
    /// method inlined into a subclass's sees the subclass's override there.
    static INLINED_ACCESSORS: core::cell::RefCell<alloc::vec::Vec<(u32, usize, alloc::vec::Vec<u64>)>> =
        const { core::cell::RefCell::new(alloc::vec::Vec::new()) };
}

std::thread_local! {
    /// While a body is recompiled: what the property-site caches of the
    /// callees the old body inlined learned (`JitProto::inlined_warm`),
    /// which [`inline_candidate_key`] lays over the callees' own feedback.
    static INLINED_WARM: core::cell::RefCell<alloc::vec::Vec<(u32, usize, crate::ic::WarmEntry, bool)>> =
        const { core::cell::RefCell::new(alloc::vec::Vec::new()) };
}

/// [`inline_candidate_one`] without the callee's own inlined calls.
fn inline_candidate_key(
    funcs: &[FnProto],
    caller: usize,
    key: u64,
) -> Option<crate::jit::inline::Candidate<'_>> {
    let fid = (key & 0xffff_ffff) as usize;
    if (fid == caller && !self_inline_enabled()) || !inline_enabled() {
        return None;
    }
    let proto = funcs.get(fid)?;
    if !crate::jit::inline::callee_ok(proto) && !crate::jit::inline::construct_ok(proto) {
        return None;
    }
    // (Only a function of the caller's own realm runs spliced into its body:
    // a call into another realm switches realms.)
    if funcs
        .get(caller)
        .is_none_or(|c| c.tier.home() != proto.tier.home())
    {
        return None;
    }
    let (mut warm, demote, kinds) = match proto.tier.jit() {
        Some(Some(j)) if j.is_generic() => (j.runtime_warm(), j.own_int_demote(), j.elem_kinds()),
        _ => (
            alloc::vec::Vec::new(),
            alloc::vec::Vec::new(),
            alloc::vec::Vec::new(),
        ),
    };
    let interp = super::tier_warm(proto);
    if warm.len() < interp.len() {
        warm.resize(interp.len(), None);
    }
    for (w, i) in warm.iter_mut().zip(interp) {
        if w.is_none() {
            *w = i;
        }
    }
    // (What the inlined copies of its sites in the body being recompiled
    // learned: `INLINED_WARM`.)
    INLINED_WARM.with(|iw| {
        for (f, pc, e, live) in iw.borrow().iter() {
            if *f as usize != fid {
                continue;
            }
            if warm.len() <= *pc {
                warm.resize(*pc + 1, None);
            }
            let w = &mut warm[*pc];
            if *live || !w.as_ref().is_some_and(crate::ic::WarmEntry::is_stable) {
                *w = Some(e.clone());
            }
        }
    });
    Some(crate::jit::inline::Candidate {
        key,
        proto,
        warm,
        nested: alloc::vec::Vec::new(),
        demote,
        kinds: crate::jit::typed::merge_kinds(kinds, &super::tier_elem_kinds(proto)),
    })
}

/// Whether a function's calls of itself may be inlined into its own body
/// (one level: the spliced copy's own calls of it stay calls, see
/// [`nested_candidates`]; `KATAAN_JIT_SELFINL=0` turns it off, read once
/// per process).
fn self_inline_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_SELFINL").is_none_or(|v| v != "0"))
}

/// Whether `KATAAN_JIT_LOG` is set: report, per function, whether the JIT
/// compiled it and why not (to stderr; `=2` also dumps the bytecode). Read once
/// per process.
pub(super) fn jit_log_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_LOG").is_some_and(|v| v != "0"))
}

/// Whether `KATAAN_JIT_CTIME` is set: time every compilation and report it
/// (to stderr, one line per compile with the running total). A diagnostic
/// only: never consulted for a compile decision. Read once per process.
pub(super) fn ctime_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KATAAN_JIT_CTIME").is_some_and(|v| v != "0"))
}

std::thread_local! {
    /// [`ctime_enabled`]'s running totals: compiles and nanoseconds.
    static CTIME: core::cell::Cell<(u64, u64)> = const { core::cell::Cell::new((0, 0)) };
}

/// Runs `f` (a compilation of function `proto`, `what` it is), reporting
/// its wall time when [`ctime_enabled`].
pub(super) fn timed_compile<T>(
    proto: &FnProto,
    what: &str,
    size: impl Fn(&T) -> usize,
    f: impl FnOnce() -> T,
) -> T {
    if !ctime_enabled() {
        return f();
    }
    let _ = ctime_epoch();
    let t0 = std::time::Instant::now();
    crate::jit::EMIT_ATTEMPTS.with(|c| c.set(0));
    let r = f();
    let tries = crate::jit::EMIT_ATTEMPTS.with(core::cell::Cell::get);
    let ns = t0.elapsed().as_nanos() as u64;
    let (n, tot) = CTIME.with(|c| {
        let (n, tot) = c.get();
        c.set((n + 1, tot + ns));
        (n + 1, tot + ns)
    });
    std::eprintln!(
        "[ctime] {what} {} ({} ops): {} us, {} bytes, {tries} emits; total {n} compiles {} us; at {} us",
        if proto.name.is_empty() {
            "<anonymous>"
        } else {
            proto.name.as_str()
        },
        proto.ops.len(),
        ns / 1000,
        size(&r),
        tot / 1000,
        ctime_epoch().elapsed().as_micros()
    );
    r
}

/// When [`timed_compile`] first ran (its report's time line).
fn ctime_epoch() -> std::time::Instant {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *T0.get_or_init(std::time::Instant::now)
}

/// One `KATAAN_JIT_LOG` line for function `id`.
pub(super) fn jit_log(id: usize, proto: &FnProto, what: &str) {
    let name = if proto.name.is_empty() {
        "<anonymous>"
    } else {
        proto.name.as_str()
    };
    std::eprintln!(
        "[jit] fn #{id} {name} ({} ops, {} regs, {} params): {what}",
        proto.ops.len(),
        proto.n_regs,
        proto.n_params
    );
    if std::env::var_os("KATAAN_JIT_LOG").is_some_and(|v| v == "2") {
        for (pc, op) in proto.ops.iter().enumerate() {
            std::eprintln!("[jit]   {pc:4} {op:?}");
        }
    }
}

/// Test entry: runs compiled `jit` as a plain call of `args` (no captures, `this`
/// undefined), laying the register file out as `call_with_inner` does.
#[cfg(test)]
pub(super) fn call_generic(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    jit: &crate::jit::JitProto,
    args: &[NanBox],
) -> Option<Result<NanBox, VmError>> {
    let mut regs = alloc::vec![NanBox::undefined(); jit.n_regs()];
    for (slot, a) in regs.iter_mut().zip(args.iter().take(jit.n_params())) {
        *slot = *a;
    }
    match run_compiled(ctx, funcs, jit, &mut regs, 0, &[])? {
        Ok(FrameExit::Return(v)) => Some(Ok(v.unwrap_or(NanBox::undefined()))),
        Ok(_) => Some(Err(VmError::Unsupported)),
        Err(e) => Some(Err(e)),
    }
}

jit_extern! {
/// `Op::SetProp`'s slow path in compiled code (`crate::jit::JitSetSiteHelper`):
/// a write the site's add cache recorded is made directly (see
/// `crate::jit::MethodSite::try_add`); anything else is the interpreter's
/// write ([`jit_set_prop_impl`](super::jit_set_prop_impl)), after which an add
/// it made is recorded.
///
/// # Safety
/// `ctx` the live `Ctx`; `site` the calling `JitProto`'s site for this write.
pub(crate) fn jit_helper_set_prop_site(
    ctx_raw: *mut core::ffi::c_void,
    obj: u64,
    site: *mut crate::jit::MethodSite,
    val: u64,
    strict: u64,
    call: *const CallSite,
) -> u64 {
    // SAFETY: see the function contract; the site is the calling `JitProto`'s
    // (interior-mutable, touched only by this helper while it runs).
    #[allow(unsafe_code)]
    let (ctx, site) = unsafe { (&mut *(ctx_raw as *mut Ctx), &mut *site) };
    // `re.lastIndex = n` (a canonical index) of a RegExp with no auxiliary
    // object: the slot store `vm_set_prop_mode` makes, with nothing for the
    // site to learn.
    if let Some(h) = NanBox::from_bits(obj).as_handle().map(Handle::from_raw)
        && let Some(n) = super::canonical_last_index(NanBox::from_bits(val))
        && site.key() == "lastIndex"
        && ctx.realm.regexp_lean_last_index(h)
    {
        ctx.realm.set_regex_last_index(h, n);
        return NanBox::undefined().to_bits();
    }
    if site.try_add(&mut ctx.realm, obj, NanBox::from_bits(val)) {
        return NanBox::undefined().to_bits();
    }
    let recv = NanBox::from_bits(obj).as_handle().map(Handle::from_raw);
    let before = recv.and_then(|h| {
        ctx.realm
            .jit_object(h)
            .and_then(|o| o.shaped_shape().cloned())
    });
    let key = site.key();
    let r = super::jit_set_prop_impl(
        ctx_raw,
        obj,
        key.as_ptr(),
        key.len(),
        site.cache,
        val,
        strict != 0,
    );
    if let (Some(h), Some(before)) = (recv, before)
        && r != NanBox::jit_throw_bits()
    {
        // SAFETY: as above; the write's own borrow of the context has ended.
        #[allow(unsafe_code)]
        let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
        // A write whose chain cache found an accessor: the site's setter
        // entry, for an inlined setter's guard (`MethodSite::fill_set`).
        // SAFETY: the site's own `PropertyCache`, not borrowed elsewhere
        // while this helper runs.
        #[allow(unsafe_code)]
        let accessor = unsafe { &*(site.cache as *const crate::ic::PropertyCache) }
            .chain
            .as_ref()
            .is_some_and(|c| c.accessor);
        if accessor && !site.inlined_keys().is_empty() {
            let setter = site_setter(ctx, h, site);
            note_inlined_accessor(ctx, site, setter);
        }
        if accessor
            && let Some(setter) = site.fill_set(&mut ctx.realm, h)
            && !call.is_null()
        {
            // (The setter's way in the write's call cache: the callee
            // feedback a caller inlining this body reads, `call_hints`.)
            // SAFETY: the calling `JitProto`'s call cache for this write
            // (interior-mutable, touched only by this helper while it runs).
            #[allow(unsafe_code)]
            let call = unsafe { &mut *call.cast_mut() };
            fill_call_site(ctx, setter, call);
        } else if crate::jit::own_acc_enabled()
            && let Some(setter) = site.fill_own_acc(&ctx.realm, h, true)
        {
            // An own accessor's setter (`MethodSite::fill_own_acc`).
            note_inlined_accessor(ctx, site, Some(setter));
            if !call.is_null() {
                // SAFETY: as above.
                #[allow(unsafe_code)]
                let call = unsafe { &mut *call.cast_mut() };
                fill_call_site(ctx, setter, call);
            }
        }
        site.fill_add(&mut ctx.realm, h, &before);
    }
    r
}
}

/// The setter the chain of `recv` finds for `site`'s key (an inherited
/// accessor's), if any.
fn site_setter(ctx: &Ctx, recv: Handle, site: &crate::jit::MethodSite) -> Option<NanBox> {
    let key = site.key();
    let mut cur = Some(recv);
    for _ in 0..16 {
        let h = cur?;
        if let Some((_, s)) = ctx.realm.accessor(h, key) {
            return Some(s);
        }
        if ctx.realm.has_own(h, key) {
            return None;
        }
        cur = ctx.realm.object_proto(h);
    }
    None
}

/// An inlined accessor's site (`MethodSite::set_inlined`) whose slow path
/// just called `f`: when that is a VM function the body did not inline, the
/// body asks for its recompilation at the next back-edge poll
/// ([`site_request`]; `JitProto::wants_site_recompile`).
fn note_inlined_accessor(ctx: &mut Ctx, site: &mut crate::jit::MethodSite, f: Option<NanBox>) {
    if site.inlined_keys().is_empty() {
        return;
    }
    let Some((fid, caps)) = f
        .and_then(|f| f.as_handle())
        .and_then(|h| ctx.realm.vm_function(Handle::from_raw(h)))
        .map(|(f, c)| (f, c.len()))
    else {
        return;
    };
    if let Some(body) = site.note_inlined_callee(u64::from(fid) | ((caps as u64) << 32))
        && site_poll_enabled()
        && ctx.jit_rt.site_req == 0
    {
        ctx.jit_rt.site_req = body;
    }
}

/// Whether the array-iteration open memo published to compiled code
/// (`realm::builtins_fast::ArrayIterJit`, see `iter_fast::publish_open`)
/// holds now, as compiled code's own test makes it
/// (`X64Assembler::p_array_iter_open`): its stamp is the prototype epoch
/// and both watched slots still hold the intrinsics it recorded. Then an
/// array with no side-table state whose prototype is the first
/// `%Array.prototype%` iterates the built-in way.
pub(super) fn array_iter_open_holds(realm: &crate::realm::Realm) -> bool {
    let j = &realm.array_iter_jit;
    if j.stamp != crate::object::proto_epoch() || j.iter_ptr == 0 || j.next_ptr == 0 {
        return false;
    }
    // SAFETY: while the stamp is the current prototype epoch the two slot
    // pointers address live slots of the watched holders (a change to
    // either's layout, or a move of its slots, moves the epoch); compiled
    // code reads them the same way.
    #[allow(unsafe_code)]
    unsafe {
        core::ptr::read(j.iter_ptr as *const u64) == j.iter_fn
            && core::ptr::read(j.next_ptr as *const u64) == j.next_fn
    }
}

jit_extern! {
/// An inline array destructuring's rest element (`Op::ArrayUnpack` in
/// compiled code, `crate::jit::GenericHelpers::unpack_rest`), the array
/// `src` found plain by the inline checks (a plain array of at least `n`
/// elements whose iteration is the built-in one): a fresh array of its
/// elements from `n` on, as `dstr_fast::unpack` makes it; `0`, having made
/// nothing, when one of those is a hole (whose read the protocol must do)
/// or the array is no longer plain.
///
/// # Safety
/// `ctx` the live `Ctx`.
pub(crate) fn jit_helper_unpack_rest(ctx_raw: *mut core::ffi::c_void, src: u64, n: u64, _: u64) -> u64 {
    // SAFETY: see the function contract.
    #[allow(unsafe_code)]
    let ctx = unsafe { &mut *(ctx_raw as *mut Ctx) };
    let Some(h) = NanBox::from_bits(src).as_handle().map(Handle::from_raw) else {
        return 0;
    };
    let Some((_, elems)) = ctx.realm.plain_root_array_elems(h) else {
        return 0;
    };
    let tail = elems.get(n as usize..).unwrap_or(&[]);
    if tail.iter().any(|e| e.is_hole()) {
        return 0;
    }
    let tail = super::ArgBuf::from_slice(tail);
    NanBox::handle(ctx.realm.new_array_from_slice(&tail).to_raw()).to_bits()
}
}

jit_extern! {
/// `Op::GetProp`'s slow path in compiled code (`crate::jit::JitGetSiteHelper`):
/// the interpreter's read ([`jit_helper_get_prop`](super::jit_helper_get_prop)),
/// after which the site's chain cache is refilled from the receiver and, when
/// the read is an inherited VM getter's, the site's call cache from it.
///
/// # Safety
/// `ctx` the live `Ctx`; `site`/`call` the calling `JitProto`'s caches for
/// this read.
pub(crate) fn jit_helper_get_prop_site(
    ctx_raw: *mut core::ffi::c_void,
    obj: u64,
    site: *mut crate::jit::MethodSite,
    call: *const CallSite,
) -> u64 {
    // SAFETY: the calling `JitProto`'s site, touched only by this helper.
    #[allow(unsafe_code)]
    let site = unsafe { &mut *site };
    let key = site.key();
    // An Array's named own data property (a match result's `index`): the
    // read's answer, with nothing for the site to learn.
    if let Some(h) = NanBox::from_bits(obj).as_handle().map(Handle::from_raw) {
        // SAFETY: as `jit_helper_get_prop`; these borrows end here. `cache`
        // is the site's `PropertyCache`, touched only by its helpers.
        #[allow(unsafe_code)]
        let (realm, cache) = unsafe {
            (
                &mut (*(ctx_raw as *mut Ctx)).realm,
                &mut *site.cache.cast::<crate::ic::PropertyCache>(),
            )
        };
        if let Some(v) = realm.array_named_data(h, key, cache) {
            // (Compiled code's next read of it takes its link, or for a
            // receiver the site keeps meeting its own-property memo.)
            realm.relink_aux(h);
            site.fill_native_own(realm, h);
            return v.to_bits();
        }
    }
    // (A getter it runs is called from here.)
    // SAFETY: as `jit_helper_get_prop`; this borrow ends here.
    #[allow(unsafe_code)]
    note_cache_site(unsafe { &mut *(ctx_raw as *mut Ctx) }, site.cache as usize);
    // `re.lastIndex` of a RegExp with no auxiliary object: its slot, with
    // nothing for the site to learn (`Realm::regexp_lean_last_index`).
    if key == "lastIndex"
        && let Some(h) = NanBox::from_bits(obj).as_handle().map(Handle::from_raw)
    {
        // SAFETY: as `jit_helper_get_prop`; this borrow ends here.
        #[allow(unsafe_code)]
        let realm = unsafe { &(*(ctx_raw as *const Ctx)).realm };
        if realm.regexp_lean_last_index(h) {
            return NanBox::number(realm.regex_last_index(h) as f64).to_bits();
        }
    }
    let r = super::jit_helper_get_prop(ctx_raw, obj, key.as_ptr(), key.len(), site.cache);
    if r != NanBox::jit_throw_bits()
        && let Some(h) = NanBox::from_bits(obj).as_handle().map(Handle::from_raw)
    {
        // SAFETY: the read's own borrow of the context has ended; the call
        // cache is the site's (interior-mutable).
        #[allow(unsafe_code)]
        let (ctx, call) = unsafe { (&mut *(ctx_raw as *mut Ctx), &mut *call.cast_mut()) };
        if let Some(getter) = site.fill_get(&mut ctx.realm, h) {
            note_inlined_accessor(ctx, site, Some(getter));
            fill_call_site(ctx, getter, call);
        } else if crate::jit::own_acc_enabled()
            && let Some(getter) = site.fill_own_acc(&ctx.realm, h, false)
        {
            // An own accessor's getter (`MethodSite::fill_own_acc`).
            note_inlined_accessor(ctx, site, Some(getter));
            fill_call_site(ctx, getter, call);
        }
        site.fill_native_own(&mut ctx.realm, h);
    }
    r
}
}

#[cfg(test)]
mod site_registry_tests {
    use super::super::{FnProto, Op, compile_program, jit_generic_helpers};
    use super::{BODIES, Rc, register_body, resolve_op_site};
    use alloc::vec::Vec;

    /// An op of a registered body resolves to its function and pc even when
    /// a freed body's entry starts inside the live body's range (its
    /// bytecode was allocated where the freed body's had been): the lookup
    /// passes over it, and registering a body drops the entries it
    /// overlaps. (Which addresses the allocator reuses differs by platform:
    /// on Windows the module top level's later ops lost their positions.)
    #[test]
    fn a_freed_body_inside_a_live_ones_range_hides_none_of_its_ops() {
        let program = crate::parser::Parser::parse_program(
            "function f(o, k) { let s = 0; for (const x of o) s += x.a + k; return s; }",
        )
        .expect("parse");
        let funcs: Vec<FnProto> = compile_program(&program).expect("compile");
        let f = funcs.iter().position(|p| p.name == "f").expect("f");
        let h = jit_generic_helpers();
        let j = Rc::new(crate::jit::JitProto::compile_generic(&funcs[f], &h).expect("body"));
        let (lo, hi) = j.bytecode_span().expect("span");
        let size = core::mem::size_of::<Op>();
        let n = (hi - lo) / size;
        assert!(n >= 4, "{n} ops");
        register_body(f, &j);
        let stale = lo + size;
        let freed = alloc::rc::Weak::new();
        BODIES.with(|b| {
            b.borrow_mut()
                .insert(stale, (stale + size, 7, freed.clone()))
        });
        let at = |pc: usize| resolve_op_site(lo + pc * size).and_then(|c| c.last().copied());
        assert_eq!(at(n - 1).map(|e| e.0), Some(f as u32));
        assert_eq!(at(0).map(|e| e.0), Some(f as u32));
        // Registering it again (as a recompilation's body would be, over
        // the freed one's memory) drops the overlapped entry.
        BODIES.with(|b| b.borrow_mut().remove(&lo));
        register_body(f, &j);
        assert!(BODIES.with(|b| !b.borrow().contains_key(&stale)));
        assert_eq!(at(n - 1).map(|e| e.0), Some(f as u32));
        BODIES.with(|b| b.borrow_mut().remove(&lo));
    }
}

#[cfg(test)]
mod direct_memo_tests {
    use super::super::{Ctx, FnProto, PropertyCache, Realm, compile_program, jit_generic_helpers};
    use super::{Rc, TierRuntime, recompile};
    use alloc::boxed::Box;
    use alloc::string::String;
    use alloc::vec::Vec;

    fn ctx() -> Ctx<'static> {
        Ctx {
            realm: Box::new(Realm::new()),
            host: None,
            output: String::new(),
            microtasks: alloc::collections::VecDeque::new(),
            gen_ic: PropertyCache::new(),
            gen_open_memo: None,
            gen_site_memo: super::super::gen_fast::SiteMemo::default(),
            gen_proto_ic: crate::ic::PropertyCache::new(),
            agen_ic: PropertyCache::new(),
            jit_pending: None,
            jit_pending_fault: None,
            jit_funcs: None,
            jit_rt: TierRuntime::default(),
            jit_shadow: Vec::new(),
            call_depth: 0,
            gc_enabled: false,
            gc_lock: 0,
            in_job: false,
            frame_shadow: Vec::new(),
            frames_published: 0,
            top_frame_roots: Vec::new(),
            pending_callee: None,
            pending_new_target: None,
            exec_op_ic: Vec::new(),
            exec_op_ics: alloc::collections::BTreeMap::new(),
            in_realm: None,
        }
    }

    /// A recompilation that replaces the direct-entry memo keeps the body it
    /// replaces alive for the context's life, even when the function does
    /// not own that body (the memo is by id, and the body can be an earlier
    /// table copy's: compiled call sites still enter it), and it gives no
    /// memo to a function that had none (a generator's body has no native
    /// entry a call may take).
    #[test]
    fn recompile_keeps_replaced_direct_body() {
        let program = crate::parser::Parser::parse_program(
            "function f(o, k) { return o.a + k; }\nfunction g(o) { return o.b; }",
        )
        .expect("parse");
        let funcs: Vec<FnProto> = compile_program(&program).expect("compile");
        let f = funcs.iter().position(|p| p.name == "f").expect("f");
        let g = funcs.iter().position(|p| p.name == "g").expect("g");
        let h = jit_generic_helpers();
        let compile = |id: usize| {
            Rc::new(crate::jit::JitProto::compile_generic(&funcs[id], &h).expect("generic body"))
        };
        // The memo holds a body the function's own slot does not (an
        // older copy's): the only owner of that body.
        let foreign = compile(f);
        let weak = Rc::downgrade(&foreign);
        let own = compile(f);
        funcs[f].tier.set_jit(Some(Rc::clone(&own)));
        let mut cx = ctx();
        cx.jit_rt.direct.resize(funcs.len(), None);
        cx.jit_rt.direct[f] = Some(foreign);
        let new = recompile(&mut cx, &funcs, f, &own, &[], "recompile").expect("recompiled");
        assert!(
            cx.jit_rt.direct[f]
                .as_ref()
                .is_some_and(|d| Rc::ptr_eq(d, &new))
        );
        assert!(
            weak.upgrade().is_some(),
            "the replaced direct body was freed"
        );
        // No memo: a recompilation does not make one.
        let own_g = compile(g);
        funcs[g].tier.set_jit(Some(Rc::clone(&own_g)));
        let _ = recompile(&mut cx, &funcs, g, &own_g, &[], "recompile").expect("recompiled");
        assert!(cx.jit_rt.direct[g].is_none());
    }
}

#[cfg(test)]
mod poll_layout_tests {
    use super::poll_layout;

    /// The inline back-edge poll's realm offsets read exactly what the safe
    /// accessors do, on a live realm, before and after the fields change.
    #[test]
    fn poll_layout_matches_safe_reads() {
        let p = poll_layout();
        let interrupt = p
            .interrupt
            .expect("Option<Interrupt> has the null niche here");
        let mut realm = crate::realm::Realm::new();
        #[allow(unsafe_code)]
        let read = |realm: &crate::realm::Realm, off: i32| -> u64 {
            let base = (realm as *const crate::realm::Realm).cast::<u8>();
            // SAFETY: every offset is a field's, from `offset_of!`, inside the
            // realm (the 8-byte fields read whole; of the `bool`, the low
            // byte is compared).
            unsafe { core::ptr::read_unaligned(base.add(off as usize).cast::<u64>()) }
        };
        let check = |realm: &crate::realm::Realm| {
            assert_eq!(read(realm, p.agents) & 0xff, u64::from(realm.agents_active));
            assert_eq!(read(realm, interrupt) == 0, realm.interrupt.is_none());
            assert_eq!(read(realm, p.allocs), realm.gc_pressure() as u64);
            assert_eq!(read(realm, p.threshold), realm.gc_next_threshold() as u64);
        };
        check(&realm);
        for _ in 0..5 {
            realm.new_object();
        }
        realm.agents_active = true;
        realm.interrupt = Some(crate::interrupt::Interrupt::new());
        check(&realm);
        assert!(realm.gc_pressure() >= 5);
    }
}

#[cfg(test)]
mod stack_scrub_tests {
    use super::{STACK, reserve};
    use crate::heap::Handle;
    use crate::nanbox::NanBox;
    use crate::realm::Realm;

    /// Allocates until the pressure trigger runs a collection through
    /// `Realm::maybe_collect` — a collection no VM safepoint asked for, as
    /// the host's event loop runs between two jobs.
    fn collect_once(realm: &mut Realm, roots: &[Handle]) {
        for _ in 0..1_000_000 {
            realm.new_object();
            if realm.maybe_collect(roots).is_some() {
                return;
            }
        }
        panic!("no collection ran");
    }

    /// Every collection, not only a VM safepoint's, zeroes what a finished
    /// activation left above the register stack's top and roots the words
    /// below it. (A collection that skipped the scrub freed an object a
    /// word above `top` still named; the next native-call entry laid its
    /// window over that word without filling it — a register its body
    /// writes before reading — and the next collection, at a loop's
    /// back-edge, found the collected object among its roots.)
    #[test]
    fn a_collection_outside_a_safepoint_scrubs_and_roots_the_register_stack() {
        let st = STACK.with(|o| o.stack);
        let mut realm = Realm::new();
        let dead = realm.new_object();
        let live = realm.new_object();
        let word = |h: Handle| NanBox::handle(h.to_raw()).to_bits();
        // SAFETY: this thread's register stack, which nothing else uses
        // while the test runs; every word touched is in `top..limit`
        // (reserved first), and `top` is restored below.
        #[allow(unsafe_code)]
        let top = unsafe {
            let top = (*st).top;
            assert!(reserve(st, 8) >= 8);
            // `live` in a word of a window (below the new top), `dead` in
            // a word a finished activation left above it.
            top.write(word(live));
            top.add(3).write(word(dead));
            (*st).top = top.add(1);
            top
        };
        collect_once(&mut realm, &[]);
        // SAFETY: as above.
        #[allow(unsafe_code)]
        let (kept, left) = unsafe {
            let words = (top.read(), top.add(3).read());
            (*st).top = top;
            top.write(0);
            words
        };
        assert_eq!(kept, word(live));
        assert!(realm.is_live(live), "a window's word was not a root");
        assert_eq!(left, 0, "the word above top was not scrubbed");
        assert!(realm.gc_verify() || !realm.is_live(dead));
    }
}
