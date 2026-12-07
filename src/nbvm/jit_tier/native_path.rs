//! The compiled activations natively entered between a Rust-entered one and
//! an op site of compiled code, reconstructed from the register stack for a
//! stack capture (`nbvm::stack_trace`).
//!
//! A native call leaves no record a capture could read unless it pushed a
//! header (`crate::jit::call_seq`): a headerless one (any call of a strict
//! function whose arguments fit) only lays the callee's register window at
//! the stack top. What a capture has is where each Rust-entered activation's
//! window starts ([`note_entry`], kept while it runs) and the window of the
//! op it stopped at. Between them the windows lie end to end: an activation
//! of a body with `n` registers puts the window of what it calls at its own
//! window plus `n` words — after that call's header (and its pending inlined
//! activations' ones), when it pushed one, which the header list names.
//! What it called and from which call site is what its body's call sites
//! cached (`JitProto::call_ways`): each way names the callee's function and
//! the code it entered, so the callee's body too. Among the sites that
//! could have made the call, the one whose callee register holds the callee
//! and whose arguments are the callee's parameters is taken first; the walk
//! must land exactly on the op's window, with the op's function — or, for a
//! property helper's site (which knows only the stack top), on the innermost
//! activation of the op's function that fits below it.

use super::{BODIES, NanBox, Op, STACK_PTR};
use crate::heap::Handle;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// A Rust-entered compiled activation, while it runs: the realm it runs in,
/// how many activation records that realm had (its own is the last), its
/// register window, the stack top past it and its body.
#[derive(Clone, Copy)]
struct Entry {
    realm: usize,
    records: usize,
    window: u64,
    top: u64,
    /// The body's bytecode address (its key in [`BODIES`]).
    body: usize,
}

std::thread_local! {
    /// The running Rust-entered compiled activations of this thread,
    /// innermost last ([`note_entry`]).
    static ENTRIES: core::cell::RefCell<Vec<Entry>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Notes that compiled body `body` runs on the register window `window..top`
/// entered from Rust, as the activation of the last of `realm`'s `records`
/// records; [`leave`] takes it back. Returns the depth to hand [`leave`].
#[inline]
pub(super) fn note_entry(
    realm: &crate::realm::Realm,
    records: usize,
    window: u64,
    top: u64,
    body: &crate::jit::JitProto,
) -> usize {
    ENTRIES.with(|e| {
        let mut e = e.borrow_mut();
        e.push(Entry {
            realm: core::ptr::from_ref(realm) as usize,
            records,
            window,
            top,
            body: body.bytecode_span().map_or(0, |s| s.0),
        });
        e.len() - 1
    })
}

/// Ends the activation [`note_entry`] noted at `depth` (and any noted
/// above it that did not end: an unwind past them).
#[inline]
pub(super) fn leave(depth: usize) {
    ENTRIES.with(|e| e.borrow_mut().truncate(depth));
}

/// The window of the innermost running Rust-entered activation whose
/// window ends at `top`, if one does.
pub(super) fn window_ending_at(top: u64) -> Option<u64> {
    ENTRIES.with(|e| {
        e.borrow()
            .iter()
            .rev()
            .find(|x| x.top == top)
            .map(|x| x.window)
    })
}

/// One native call between two activations of a captured stack: the site
/// word of the caller's call op (`op address | 1`, which
/// `site_frames` maps to the activations it inlined there and its own pc)
/// and its window; the callee's function, its receiver and whether it was
/// constructed, and the callee value, when known.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NativeStep {
    pub(crate) word: u64,
    pub(crate) window: u64,
    pub(crate) callee: u32,
    pub(crate) this: NanBox,
    pub(crate) construct: bool,
    pub(crate) callee_val: NanBox,
}

/// The bodies of function `func` still alive.
fn bodies_of(func: u32) -> Vec<Rc<crate::jit::JitProto>> {
    BODIES.with(|b| {
        b.borrow()
            .values()
            .filter(|e| e.1 == func)
            .filter_map(|e| e.2.upgrade())
            .collect()
    })
}

/// The live body whose code holds `code`, among function `func`'s.
fn body_at(func: u32, code: u64) -> Option<Rc<crate::jit::JitProto>> {
    let code = usize::try_from(code).ok()?;
    bodies_of(func)
        .into_iter()
        .find(|j| (j.code_ptr()..j.code_ptr() + j.code_len()).contains(&code))
}

/// The register stack's native-call headers: address, callee bits and
/// argument-count word.
fn headers() -> Vec<(u64, u64, u64)> {
    let p = STACK_PTR.with(core::cell::Cell::get);
    let mut out = Vec::new();
    if p.is_null() {
        return out;
    }
    // SAFETY: `p` is this thread's live register stack; a capture runs while
    // the compiled activations whose headers it holds are suspended in a
    // call, so every header on the list (`frames`, then each one's first
    // word) is initialized and unchanged while this reads it.
    #[allow(unsafe_code)]
    unsafe {
        let mut h = (*p).frames;
        for _ in 0..4096 {
            if h.is_null() {
                break;
            }
            out.push((h as u64, h.add(1).read(), h.add(3).read()));
            h = h.read() as *mut u64;
        }
    }
    out
}

/// The function id of the VM closure `v`.
fn func_of(realm: &crate::realm::Realm, v: NanBox) -> Option<u32> {
    v.as_handle()
        .and_then(|h| realm.vm_function(Handle::from_raw(h)))
        .map(|(f, _)| f)
}

/// A call op's callee register, argument registers, receiver register and
/// whether it constructs (what a site that cached a callee can be checked by).
fn call_parts(op: &Op) -> (Option<u16>, &[u16], Option<u16>, bool) {
    match op {
        Op::CallValue { callee, args, .. } => (Some(*callee), args, None, false),
        Op::CallWithMethod {
            callee, recv, args, ..
        } => (Some(*callee), args, Some(*recv), false),
        Op::CallMethod { recv, args, .. } => (None, args, Some(*recv), false),
        Op::Construct { ctor, args, .. } => (Some(*ctor), args, None, true),
        Op::GetMethod { obj, .. } => (None, &[], Some(*obj), false),
        Op::GetProp { obj, .. } | Op::SetProp { obj, .. } | Op::SetPropStrict { obj, .. } => {
            (None, &[], Some(*obj), false)
        }
        Op::SuperCallArgs { ctor, args, .. } => (Some(*ctor), args, None, true),
        Op::SuperCall { ctor, .. } => (Some(*ctor), &[], None, true),
        Op::ConstructSpread { ctor, .. } => (Some(*ctor), &[], None, true),
        Op::CallSpread { callee, this, .. }
        | Op::CallSpreadPlain { callee, this, .. }
        | Op::CallSpreadMid { callee, this, .. } => (Some(*callee), &[], Some(*this), false),
        Op::TailCallValue { callee, args } => (Some(*callee), args, None, false),
        Op::TailCallThis { callee, this, args }
        | Op::TailCallGuard { callee, this, args }
        | Op::CallValueThis {
            callee,
            recv: this,
            args,
            ..
        } => (Some(*callee), args, Some(*this), false),
        Op::CallKey { recv, args, .. } => (None, args, Some(*recv), false),
        Op::TailCall { args, .. } | Op::Call { args, .. } => (None, args, None, false),
        // (Any other site that cached a callee: nothing to check it by.)
        _ => (None, &[], None, false),
    }
}

/// What [`native_path`] found: the register window of the op's activation,
/// and the native calls from the record's activation to it, outermost
/// first (none: the op runs in the record's own activation).
pub(crate) struct Path {
    pub(crate) window: u64,
    pub(crate) steps: Vec<NativeStep>,
}

/// Where the op's activation is: its exact window, or (a property helper's
/// site, see `note_cache_site`) somewhere below the stack top `top` — the
/// innermost activation of the op's function that fits there.
#[derive(Clone, Copy)]
enum Target {
    Window(u64),
    Below(u64),
}

/// One way the walk may go on: the call op's site word and the step's
/// facts, the callee's body and window, and how well the caller's
/// registers fit it.
struct Cand {
    step: NativeStep,
    body: Rc<crate::jit::JitProto>,
    window: u64,
    score: u32,
}

/// The native calls from the activation of `realm`'s record `record`
/// (function `outer`) to the op site's activation of function `inner`,
/// whose window word is `regs` (`Realm::vm_site_regs`: a window, or a stack
/// top tagged `0b10`). `None` when the record's activation is no
/// Rust-entered compiled one, or the walk finds no way to the op's.
pub(crate) fn native_path(
    realm: &crate::realm::Realm,
    record: usize,
    outer: u32,
    inner: u32,
    regs: u64,
) -> Option<Path> {
    if regs == 0 {
        return None;
    }
    let me = core::ptr::from_ref(realm) as usize;
    let target = if regs & 2 != 0 {
        Target::Below(regs & !7)
    } else {
        Target::Window(regs)
    };
    let own = |entry: &Entry| Path {
        window: entry.window,
        steps: Vec::new(),
    };
    // The innermost activation entered as the record's: the op's own when
    // it runs there (the common case, told without a lookup).
    let first = ENTRIES.with(|e| {
        e.borrow()
            .iter()
            .rev()
            .find(|x| x.realm == me && x.records == record + 1)
            .copied()
    })?;
    match target {
        Target::Window(w) if w == first.window => return (outer == inner).then(|| own(&first)),
        Target::Below(t) if t <= first.top && outer == inner => return Some(own(&first)),
        _ => {}
    }
    // (Else the innermost one of the record's function: an activation a
    // host call entered with no record of its own counts as its caller's.)
    let func_of_body = |lo: usize| BODIES.with(|b| b.borrow().get(&lo).map(|e| e.1));
    let entry = ENTRIES.with(|e| {
        e.borrow()
            .iter()
            .rev()
            .find(|x| {
                x.realm == me && x.records == record + 1 && func_of_body(x.body) == Some(outer)
            })
            .copied()
    })?;
    match target {
        Target::Window(w) if w == entry.window => return (outer == inner).then(|| own(&entry)),
        Target::Window(w) if w < entry.top => return None,
        Target::Below(t) if t <= entry.top => return (outer == inner).then(|| own(&entry)),
        _ => {}
    }
    let body = BODIES.with(|b| b.borrow().get(&entry.body).and_then(|e| e.2.upgrade()))?;
    let hdrs = headers();
    let mut steps = Vec::new();
    let mut budget = 4096u32;
    match walk(
        realm,
        &hdrs,
        (&body, entry.window, entry.top),
        (inner, target),
        &mut steps,
        &mut budget,
    ) {
        Some(window) => Some(Path { window, steps }),
        // (Below the top: no native activation of the op's function fits,
        // so the op is the record's own.)
        None if matches!(target, Target::Below(_)) && outer == inner => Some(own(&entry)),
        None => None,
    }
}

/// The depth-first walk of [`native_path`] from the activation of `body`
/// whose window is `window..top`: the op's activation's window, `steps`
/// holding the calls to it; `None` (with `steps` as it was) when no way
/// leads there.
fn walk(
    realm: &crate::realm::Realm,
    hdrs: &[(u64, u64, u64)],
    (body, window, top): (&Rc<crate::jit::JitProto>, u64, u64),
    target: (u32, Target),
    steps: &mut Vec<NativeStep>,
    budget: &mut u32,
) -> Option<u64> {
    let limit = match target.1 {
        Target::Window(w) => w,
        Target::Below(t) => t,
    };
    if *budget == 0 || top > limit {
        return None;
    }
    *budget -= 1;
    let cands = candidates(realm, hdrs, (body, window, top));
    for c in cands {
        steps.push(c.step);
        let ctop = c.window + (c.body.n_regs() * 8) as u64;
        match target.1 {
            Target::Window(w) => {
                if c.step.callee == target.0 && c.window == w {
                    return Some(w);
                }
                if let Some(w) = walk(
                    realm,
                    hdrs,
                    (&c.body, c.window, ctop),
                    target,
                    steps,
                    budget,
                ) {
                    return Some(w);
                }
            }
            Target::Below(t) => {
                if ctop <= t {
                    // The innermost activation that fits: deeper first.
                    if let Some(w) = walk(
                        realm,
                        hdrs,
                        (&c.body, c.window, ctop),
                        target,
                        steps,
                        budget,
                    ) {
                        return Some(w);
                    }
                    if c.step.callee == target.0 {
                        return Some(c.window);
                    }
                }
            }
        }
        steps.pop();
    }
    None
}

/// The calls an activation of `body` whose window is `window..top` may be
/// suspended in, best fitting first.
fn candidates(
    realm: &crate::realm::Realm,
    hdrs: &[(u64, u64, u64)],
    (body, window, top): (&Rc<crate::jit::JitProto>, u64, u64),
) -> Vec<Cand> {
    // A header right at the top: the call pushed one (after its pending
    // inlined activations' ones), naming the callee; the window follows
    // the last header and its arguments.
    let header_at = |a: u64| hdrs.iter().find(|h| h.0 == a);
    let mut called: Option<(u32, NanBox, u64, bool)> = None;
    if let Some(mut h) = header_at(top) {
        loop {
            let w = h.0 + ((crate::jit::FRAME_HEADER + crate::jit::header_argc(h.2)) * 8) as u64;
            match header_at(w) {
                Some(n) => h = n,
                None => {
                    let v = NanBox::from_bits(h.1);
                    let Some(g) = func_of(realm, v) else {
                        return Vec::new();
                    };
                    called = Some((g, v, w, h.2 & crate::jit::HDR_CONSTRUCT != 0));
                    break;
                }
            }
        }
    }
    let ops = body.ops();
    let lo = body.bytecode_span().map_or(0, |s| s.0);
    let read = |w: u64, r: u16| super::stack_word(w + u64::from(r) * 8);
    let mut cands: Vec<Cand> = Vec::new();
    for (pc, ways) in body.call_ways() {
        let Some(op) = ops.get(pc) else { continue };
        let (callee_reg, args, recv, construct) = call_parts(op);
        for t in &ways {
            let g = (t.key & 0xffff_ffff) as u32;
            let (cw, code, cv, hdr_construct) = match called {
                Some((hg, v, w, c)) => {
                    if hg != g {
                        continue;
                    }
                    (w, t.code, v, c)
                }
                None => {
                    if t.hl_code == 0 || t.hl_frame == crate::jit::CallTarget::NO_HL {
                        continue;
                    }
                    (top, t.hl_code, NanBox::undefined(), false)
                }
            };
            let Some(cbody) = body_at(g, code).or_else(|| bodies_of(g).into_iter().next()) else {
                continue;
            };
            // How well the caller's registers fit: its callee register holds
            // a closure of the callee, its arguments are the callee's
            // parameters.
            let mut score = 0;
            let mut callee_val = cv;
            if let Some(r) = callee_reg
                && let Some(v) = read(window, r)
            {
                if func_of(realm, v) == Some(g) {
                    score += 4;
                    callee_val = v;
                } else if called.is_none() {
                    continue;
                }
            }
            for (k, &a) in args.iter().enumerate() {
                if let (Some(x), Some(y)) = (read(window, a), read(cw, k as u16))
                    && x.to_bits() == y.to_bits()
                {
                    score += 1;
                }
            }
            let this = if construct || hdr_construct {
                NanBox::undefined()
            } else {
                recv.and_then(|r| read(window, r))
                    .unwrap_or(NanBox::undefined())
            };
            cands.push(Cand {
                step: NativeStep {
                    word: (lo + pc * core::mem::size_of::<Op>()) as u64 | 1,
                    window,
                    callee: g,
                    this,
                    construct: construct || hdr_construct,
                    callee_val,
                },
                body: cbody,
                window: cw,
                score,
            });
        }
    }
    cands.sort_by_key(|c| core::cmp::Reverse(c.score));
    cands
}
