//! `String.prototype.replace` / `replaceAll` with a RegExp and a VM function,
//! its replacer calls made inside the VM.
//!
//! `s.replace(re, fn)` used to be one host call whose `RegExp.prototype
//! [@@replace]` called `fn` once per match through the host: each call built
//! and dropped a fresh VM context over a swapped-in realm and took the
//! general call path. Here the host runs the algorithm only up to the end of
//! its match collection ([`VmHost::replace_plan`](super::VmHost::replace_plan)) — every observable step
//! before the first replacer call: the `@@replace` lookup, `flags`,
//! `lastIndex`, the `exec` calls, the legacy `RegExp` statics — and hands
//! back the matches when what remains is exactly "call `fn` per match,
//! `ToString` its result, splice". This module does that remainder (ECMA-262
//! 22.2.6.11 steps 14–15) in the calling VM context, so each replacer call is
//! an ordinary VM call entered as the array higher-order built-ins enter
//! theirs ([`super::array_hof::Callee`]).
//!
//! GC: the caller's registers, the replacer and the subject are published in
//! [`Ctx::frame_shadow`] while the loop runs; the accumulated text is Rust
//! bytes, and each call's argument strings are made just before the call
//! (allocation never collects; only a safepoint inside the callee does, and
//! by then the arguments are the callee's inputs).

use super::{Ctx, FnProto, HostError, Reg, VmError, vm_error, with_host};
use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use alloc::rc::Rc;
use alloc::vec::Vec;

/// What [`VmHost::replace_plan`](super::VmHost::replace_plan) did.
pub enum ReplaceStep {
    /// The whole call ran (a user `@@replace`, a user `exec`, named groups,
    /// the string algorithm…): its result.
    Done(NanBox),
    /// The matches of the intrinsic `@@replace`, whose replacer calls are
    /// left to the caller.
    Plan(ReplacePlan),
}

/// The built-in matches of a `RegExp.prototype[@@replace]` with a function
/// replacer, collected (in order) and not yet replaced.
pub struct ReplacePlan {
    /// `S`, the subject string (each call's last argument).
    pub(crate) subject: NanBox,
    /// `S`'s text, as the matches index it.
    pub(crate) text: PlanText,
    /// Spans per match: the whole match, then each capture group.
    pub(crate) stride: usize,
    /// Every match's spans, `stride` per match (code-unit offsets; `None` for
    /// a group that did not participate).
    pub(crate) spans: Vec<Option<(usize, usize)>>,
    /// The program, when it has named groups: each call then gets the
    /// match's groups object as its last argument.
    #[cfg(feature = "regex")]
    pub(crate) named: Option<Rc<crate::regex::Regex>>,
}

/// The subject text of a [`ReplacePlan`]: its UTF-16 code units, or a flat
/// all-ASCII string whose byte indices are its unit indices (a subject the
/// host matched as bytes).
pub enum PlanText {
    /// The subject's code units.
    Units(Rc<Vec<u16>>),
    /// A flat, all-ASCII subject.
    Ascii(crate::rope::Rope),
}

/// `recv.replace(regs[args[0]], regs[args[1]])` (`all`: `replaceAll`) once
/// the call site has proven the method is the intrinsic one: when `recv` is a
/// string, the search value a RegExp object and the replacement a VM
/// function, the call's result; `None` (nothing done) otherwise.
pub(super) fn try_run(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    args: &[Reg],
    all: bool,
) -> Option<Result<NanBox, VmError>> {
    // (The built-in's activation, for stack traces: `at String.replace`.)
    let name = if all {
        super::stack_trace::NativeName::ReplaceAll
    } else {
        super::stack_trace::NativeName::Replace
    };
    let frame = ctx.realm.push_native_frame(name.code(), recv, false);
    let r = try_run_unframed(ctx, funcs, regs, recv, args, all);
    ctx.realm.pop_native_frame(frame);
    r
}

/// [`try_run`] once the built-in's frame is entered.
fn try_run_unframed(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    args: &[Reg],
    all: bool,
) -> Option<Result<NanBox, VmError>> {
    let arg = |i: usize| {
        args.get(i)
            .map_or(NanBox::undefined(), |r| regs[*r as usize])
    };
    let (search, replace) = (arg(0), arg(1));
    // The replacement is a VM function (its calls are made here) or a
    // string (a template the host substitutes, with no replacer calls: the
    // plan is then always run to completion by the host, skipping only the
    // general method call's lookup of `String.prototype.replace`).
    let rh = Handle::from_raw(replace.as_handle()?);
    let replace_ok = ctx.realm.is_vm_function(rh)
        || (ctx.realm.is_string_handle(rh) && ctx.realm.typeof_is_string(rh));
    let recv_h = Handle::from_raw(recv.as_handle()?);
    if ctx.realm.in_created_realm
        || !ctx.realm.is_string_handle(recv_h)
        || !ctx.realm.typeof_is_string(recv_h)
        || ctx
            .realm
            .regexp_flags(Handle::from_raw(search.as_handle()?))
            .is_none()
        || !replace_ok
    {
        return None;
    }
    let step = with_host(ctx, |h| h.replace_plan(recv, search, replace, all))??;
    Some(finish(ctx, funcs, regs, [recv, search, replace], step))
}

/// Whether a direct string call of `replace` tries [`try_lean`] first
/// (`KATAAN_REPLACE_LEAN=0` never does).
#[cfg(all(feature = "jit", jit_native))]
pub(super) fn lean_on() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_REPLACE_LEAN").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// `recv.replace(regs[args[0]], regs[args[1]])` at a site that proved the
/// intrinsic `replace`, for the string cell `recv_h` (`recv`): when it is a
/// plain string, the search value a RegExp cell and the replacement a VM
/// function or a plain string, and the host runs the call as its one-step
/// algorithm over a pristine RegExp ([`VmHost::replace_lean`](super::VmHost::replace_lean)),
/// the call's result. `None`, with nothing done, otherwise ([`try_run`]
/// then takes it from the top).
#[cfg(all(feature = "jit", jit_native))]
#[inline]
pub(super) fn try_lean(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    recv_h: Handle,
    args: &[Reg],
) -> Option<Result<NanBox, VmError>> {
    let frame =
        ctx.realm
            .push_native_frame(super::stack_trace::NativeName::Replace.code(), recv, false);
    let r = try_lean_unframed(ctx, funcs, regs, recv, recv_h, args);
    ctx.realm.pop_native_frame(frame);
    r
}

/// [`try_lean`] once the built-in's frame is entered.
#[cfg(all(feature = "jit", jit_native))]
fn try_lean_unframed(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    recv: NanBox,
    recv_h: Handle,
    args: &[Reg],
) -> Option<Result<NanBox, VmError>> {
    let &[a, b] = args else {
        return None;
    };
    let (search, replace) = (regs[a as usize], regs[b as usize]);
    let sh = Handle::from_raw(search.as_handle()?);
    let rh = Handle::from_raw(replace.as_handle()?);
    let realm = &ctx.realm;
    if !realm.typeof_is_string(recv_h) || realm.regexp_flags(sh).is_none() {
        return None;
    }
    let func = realm.is_vm_function(rh);
    if !func && !realm.typeof_is_string(rh) {
        return None;
    }
    let step = with_host(ctx, |h| h.replace_lean(recv, search, replace, func))??;
    Some(finish(ctx, funcs, regs, [recv, search, replace], step))
}

/// [`try_lean`]'s answer when it is the receiver itself, found without the
/// host: `recv` (the string cell `recv_h`) is flat and all-ASCII, the search
/// value a RegExp that the realm's copy of the host's protocol proof shows
/// pristine for `exec` and `@@replace` (`Realm::regexp_pristine_mirrored`),
/// with no named group, and none of `recv`'s units can begin a match of its
/// program (`Regex::ascii_never_matches`). Then `RegExp.prototype
/// [@@replace]` runs no user code (the replacement is a VM function, never
/// called, or a string, whose `ToString` is itself), finds no match — a
/// global or sticky RegExp's `lastIndex` is left 0, the legacy match record
/// as it was — and returns the subject. `None`, having done nothing,
/// otherwise.
#[cfg(all(feature = "jit", feature = "regex", jit_native))]
#[inline]
pub(super) fn try_never(
    ctx: &mut Ctx,
    regs: &[NanBox],
    recv: NanBox,
    recv_h: Handle,
    args: &[Reg],
) -> Option<NanBox> {
    let &[a, b] = args else {
        return None;
    };
    let sh = Handle::from_raw(regs[a as usize].as_handle()?);
    let rh = Handle::from_raw(regs[b as usize].as_handle()?);
    let realm = &mut ctx.realm;
    // The match test first (pure, two cell reads and a scan of the
    // subject): a replace that may match leaves at once, for the host.
    let reset = realm.regexp_ascii_never(sh, recv_h)?;
    if !realm.typeof_is_string(recv_h)
        || !(realm.is_vm_function(rh) || realm.typeof_is_string(rh))
        || !realm.regexp_pristine_mirrored(sh, NEED_EXEC_REPLACE)
    {
        return None;
    }
    if reset {
        realm.set_regex_last_index(sh, 0);
    }
    Some(recv)
}

/// The host's `NEED_EXEC | NEED_REPLACE` (`nbexec::regexp::lean`): the
/// methods a replace reads.
#[cfg(all(feature = "jit", feature = "regex", jit_native))]
const NEED_EXEC_REPLACE: u32 = 1 | 2;

/// The rest of a replace call whose host step is `step`: its result, or the
/// replacer calls of a plan made here.
fn finish(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    regs: &[NanBox],
    [recv, search, replace]: [NanBox; 3],
    step: Result<ReplaceStep, HostError>,
) -> Result<NanBox, VmError> {
    match step {
        Err(e) => Err(VmError::from(e)),
        Ok(ReplaceStep::Done(v)) => Ok(v),
        Ok(ReplaceStep::Plan(plan)) => {
            let mark = ctx.frame_shadow.len();
            ctx.frame_shadow.extend_from_slice(regs);
            ctx.frame_shadow
                .extend_from_slice(&[recv, search, replace, plan.subject]);
            ctx.frames_published += 1;
            let r = replace_matches(ctx, funcs, replace, &plan);
            ctx.frames_published -= 1;
            ctx.frame_shadow.truncate(mark);
            r
        }
    }
}

/// `RegExp.prototype[@@replace]` steps 14–15 over `plan` with the function
/// `replace`: per match, `Call(replace, undefined, «matched, ...captures,
/// position, S»)` and `ToString` of its result, spliced in when the match
/// starts at or past the text already consumed.
fn replace_matches(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    replace: NanBox,
    plan: &ReplacePlan,
) -> Result<NanBox, VmError> {
    match &plan.text {
        PlanText::Units(units) => replace_matches_on(ctx, funcs, replace, plan, &units[..]),
        PlanText::Ascii(rope) => {
            let bytes = rope.as_leaf_bytes().ok_or(VmError::Unsupported)?;
            replace_matches_on(ctx, funcs, replace, plan, bytes)
        }
    }
}

/// A run of a [`PlanText`]'s units: UTF-16 code units, or ASCII bytes.
trait PlanUnits: Copy {
    /// Appends the run's text to the WTF-8 buffer `out`.
    fn append(out: &mut Vec<u8>, run: &[Self]);
    /// The run as a new string.
    fn string(realm: &mut crate::realm::Realm, run: &[Self]) -> Handle;
}

impl PlanUnits for u16 {
    fn append(out: &mut Vec<u8>, run: &[u16]) {
        crate::wtf8::append_utf16(out, run);
    }
    fn string(realm: &mut crate::realm::Realm, run: &[u16]) -> Handle {
        realm.new_string_units(run)
    }
}

impl PlanUnits for u8 {
    fn append(out: &mut Vec<u8>, run: &[u8]) {
        out.extend_from_slice(run);
    }
    fn string(realm: &mut crate::realm::Realm, run: &[u8]) -> Handle {
        realm.new_string_ascii(run)
    }
}

/// [`replace_matches`] over the subject's units `units`.
fn replace_matches_on<T: PlanUnits>(
    ctx: &mut Ctx,
    funcs: &[FnProto],
    replace: NanBox,
    plan: &ReplacePlan,
    units: &[T],
) -> Result<NanBox, VmError> {
    let length = units.len();
    let mut callee = super::array_hof::Callee::new(ctx, funcs, replace);
    let mut out: Vec<u8> = Vec::with_capacity(length);
    let mut next = 0usize;
    let mut argv: Vec<NanBox> = Vec::with_capacity(plan.stride + 2);
    for m in plan.spans.chunks(plan.stride.max(1)) {
        let Some(Some((start, end))) = m.first().copied() else {
            continue;
        };
        let pos = start.min(length);
        argv.clear();
        for g in m {
            argv.push(match *g {
                Some((a, b)) => {
                    let a = a.min(length);
                    let b = b.min(length).max(a);
                    NanBox::handle(T::string(&mut ctx.realm, &units[a..b]).to_raw())
                }
                None => NanBox::undefined(),
            });
        }
        argv.push(NanBox::number(pos as f64));
        argv.push(plan.subject);
        // `namedCaptures` (when the pattern has group names): the groups
        // object of this match, from the captures just made.
        #[cfg(feature = "regex")]
        if let Some(re) = &plan.named {
            let groups = ctx.realm.named_groups_object(re, &argv[..m.len()], |i| {
                m.get(i).is_some_and(Option::is_some)
            });
            argv.push(groups);
        }
        let r = callee.invoke(ctx, &argv, NanBox::undefined())?;
        if pos >= next {
            T::append(&mut out, &units[next.min(pos)..pos]);
            append_to_string(ctx, &mut out, r)?;
            next = pos + (end - start);
            if out.len() > ctx.realm.limits.max_string_len {
                let e = vm_error(ctx, "RangeError", "Invalid string length");
                return Err(VmError::Thrown(e));
            }
        } else {
            // `ToString(replValue)` runs for every result.
            append_to_string(ctx, &mut Vec::new(), r)?;
        }
    }
    if next < length {
        T::append(&mut out, &units[next..]);
    }
    Ok(NanBox::handle(ctx.realm.new_string_wtf8(out).to_raw()))
}

/// Appends `ToString(v)`'s WTF-8 bytes to `out`: a string's own, a number's
/// or another primitive's directly, anything else through the host (an
/// object's `ToPrimitive` runs user code; a symbol throws).
fn append_to_string(ctx: &mut Ctx, out: &mut Vec<u8>, v: NanBox) -> Result<(), VmError> {
    match v.unpack() {
        Unpacked::Undefined => out.extend_from_slice(b"undefined"),
        Unpacked::Null => out.extend_from_slice(b"null"),
        Unpacked::Bool(b) => out.extend_from_slice(if b { b"true" } else { b"false" }),
        _ => {
            if let Some(n) = v.as_number() {
                out.extend_from_slice(crate::realm::js_number_string(n).as_bytes());
                return Ok(());
            }
            let s = match v.as_handle().map(Handle::from_raw) {
                Some(h) if ctx.realm.is_string_handle(h) => h,
                _ => {
                    let s = with_host(ctx, |h| h.to_string(v))
                        .unwrap_or(Err(HostError::Fault))
                        .map_err(VmError::from)?;
                    Handle::from_raw(s.as_handle().ok_or(VmError::Unsupported)?)
                }
            };
            if ctx.realm.string_leaf_bytes(s).is_none() {
                ctx.realm.flatten_string(s);
            }
            let bytes = ctx.realm.string_leaf_bytes(s).ok_or(VmError::Unsupported)?;
            crate::wtf8::append(out, bytes);
        }
    }
    Ok(())
}
