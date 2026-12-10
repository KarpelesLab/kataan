//! Stack traces (`Error.prototype.stack`, `Error.captureStackTrace`): what
//! an error records of the live VM activations when it is made, and the
//! V8-format text rendered from that on first read.
//!
//! **Capture** is cheap: it copies, innermost first and at most
//! `Error.stackTraceLimit` deep, each activation's function id, its bytecode
//! pc, its flags and its receiver from the realm's frame records
//! ([`Realm::vm_frames`]) into one internal array, held by the error's
//! `[[ErrorData]]` slot. Positions are not looked up and nothing is
//! formatted then.
//!
//! **Formatting** ([`frames_of`] then [`render`]) maps each pc through its
//! function's position table ([`super::srcpos`]) and names the frame the way
//! V8 does: `at f (file:line:col)`, `at new C (…)`, `at Type.method (…)`,
//! `at async f (…)`, or `at file:line:col` for top-level code.
//!
//! An engine-thrown error (a `TypeError` an op raises) does not know, when it
//! is made, which op of the innermost activation raises it: the unwinding
//! captures it again from the throwing op (`Realm::patch_stack_site`).
//!
//! Pure, safe `alloc`-only Rust.

use super::FnProto;
use super::srcpos::{OriginKind, Positions, ScriptOrigin};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::{FrameRec, Realm};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// What a stack trace needs of a function besides its name: its position
/// table and its script origin (registered per function id by
/// [`Realm::register_vm_fn_meta`]).
#[derive(Clone, Debug, Default)]
pub struct FnDebug {
    /// The resolved position table.
    pub positions: Positions,
    /// The script the function came from.
    pub origin: Option<Rc<ScriptOrigin>>,
    /// The register holding the activation's `this` (a suspended async
    /// function's receiver, read from its frame cell).
    pub this_reg: u32,
    /// The top level of a [`OriginKind::NodeScript`] script: its frame is
    /// `Object.<anonymous>`, as Node's CommonJS wrapper's.
    pub node_main: bool,
    /// The expression texts its engine-thrown errors name (see
    /// [`super::msg_hint`]).
    pub hints: super::msg_hint::Hints,
}

impl FnDebug {
    /// The debug record of `p`.
    #[must_use]
    pub fn of(p: &FnProto) -> Self {
        Self {
            positions: p.positions.clone(),
            origin: p.origin.clone(),
            this_reg: u32::try_from(p.n_params + p.n_captures).unwrap_or(u32::MAX),
            node_main: false,
            hints: p.msg_hints.clone(),
        }
    }
}

/// Values per captured frame in the raw array: the function id (`-1` for an
/// eval body), the pc (`-1` unknown; an eval body's line), the flags, the
/// receiver, an eval body's column (an inlined accessor's name, from its
/// op), and the callee.
const SLOTS: usize = 6;

/// The default `Error.stackTraceLimit`.
pub const DEFAULT_LIMIT: usize = 10;

/// The bytecode pc a frame-record site word names (`None`: unknown).
fn site_pc(site: u64) -> Option<u32> {
    (site >= 2 && site & 1 == 0).then(|| u32::try_from((site >> 1) - 1).unwrap_or(u32::MAX))
}

/// The activations a compiled-code site word (an odd `op address | 1`)
/// names, innermost first, as `(function id, pc)`: the inlined callees whose
/// op it is, then the function whose body it is. `None` when it names none.
fn op_site_chain(site: u64) -> Option<Vec<(u32, usize)>> {
    if site & 1 == 0 {
        return None;
    }
    #[cfg(all(feature = "jit", jit_native))]
    {
        // (`0b11`: a property site's inline cache, see
        // `jit_tier::note_cache_site`.)
        if site & 3 == 3 {
            return super::jit_tier::resolve_cache_site(usize::try_from(site & !3).ok()?);
        }
        super::jit_tier::resolve_op_site(usize::try_from(site & !1).ok()?)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        None
    }
}

/// The message hints and the pc of the op the innermost activation is at,
/// by its site word `site` (`Realm::vm_site`): an interpreted op's of the
/// innermost record's function (or eval code), a compiled op's of the
/// function — an inlined callee's, if so — whose op it is.
#[must_use]
pub fn site_hints(realm: &Realm, site: u64) -> Option<(super::msg_hint::Hints, u32)> {
    site_hints_at(realm, realm.vm_frames.len().checked_sub(1)?, site)
}

/// [`site_hints`] of the activation of record `at` (an eval body's only
/// when it is the innermost one) at its site word `site`.
#[must_use]
pub fn site_hints_at(realm: &Realm, at: usize, site: u64) -> Option<(super::msg_hint::Hints, u32)> {
    if let Some(pc) = site_pc(site) {
        let f = realm.vm_frames.get(at)?;
        if f.flags & FrameRec::EVAL != 0 && at + 1 != realm.vm_frames.len() {
            return None;
        }
        let debug = if f.flags & FrameRec::EVAL != 0 {
            realm.vm_eval_pos.last()?
        } else {
            realm.vm_fn_pos.get(f.func as usize)?
        };
        return Some((debug.hints.clone(), pc));
    }
    let &(func, pc) = op_site_chain(site)?.first()?;
    Some((
        realm.vm_fn_pos.get(func as usize)?.hints.clone(),
        u32::try_from(pc).ok()?,
    ))
}

/// [`op_site_chain`] of `site`, each entry with its raw-array values
/// `(this, callee, flags, name)` — an inlined activation's read from the
/// register window `regs` (see `jit_tier::site_frames`), none for the
/// body's own. `None` for no compiled-code site.
fn op_site_frames(
    realm: &mut Realm,
    site: u64,
    regs: u64,
) -> Option<Vec<(u32, usize, [NanBox; 4])>> {
    if site & 1 == 0 {
        return None;
    }
    #[cfg(all(feature = "jit", jit_native))]
    {
        super::jit_tier::site_frames(realm, site, regs)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = (realm, regs);
        None
    }
}

/// The flag of an inlined method call's raw frame whose callee is unknown
/// (`jit_tier::InlineAct::METHOD`): its name is the property of its receiver
/// (or a prototype) that holds a closure of its function, looked up when
/// the trace is formatted; without one, the receiver is not shown.
const INLINED_METHOD: u32 = 1 << 8;

/// The flag of a natively entered activation's raw frame whose receiver was
/// read off its caller's register window: it is shown only if it holds the
/// frame's function as a method ([`method_key`]), else the frame is shown
/// without one.
const GUESSED_RECEIVER: u32 = 1 << 9;
#[cfg(all(feature = "jit", jit_native))]
const _: () = assert!(INLINED_METHOD == super::jit_tier::InlineAct::METHOD);

/// The key of the data property of `this` or its prototypes holding a
/// closure of function `func` (nothing runs: accessors are not called).
fn method_key(realm: &Realm, this: NanBox, func: u32) -> Option<String> {
    let mut h = Handle::from_raw(this.as_handle()?);
    for _ in 0..64 {
        for k in realm.own_property_names(h).unwrap_or_default() {
            if let Some(v) = realm.get_property(h, &k)
                && v.as_handle()
                    .and_then(|f| realm.vm_function(Handle::from_raw(f)))
                    .is_some_and(|(f, _)| f == func)
            {
                return Some(k);
            }
        }
        h = realm.object_proto(h)?;
    }
    None
}

/// Where a compiled body of `caller` entered `callee` by a native call
/// (which notes no site): its one call op that did (`jit_tier::caller_site`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct CallerSite {
    /// The op's pc in `caller`'s bytecode (`None`: the op is a callee's the
    /// body inlined, or the bodies' sites differ).
    pub pc: Option<u32>,
    /// The op's site word (`0`: none, the bodies' ops differ).
    pub word: u64,
    /// The body's register-window size in words.
    pub n_regs: usize,
    /// A method call's receiver register.
    pub recv: Option<u16>,
    /// A `new` (or `super(…)`).
    pub construct: bool,
}

/// The call sites a capture looks up, each once.
#[derive(Default)]
struct CallerSites(Vec<(u32, u32, Option<CallerSite>)>);

impl CallerSites {
    /// The site where `caller` entered `callee` (see [`CallerSite`]).
    fn get(&mut self, caller: u32, callee: u32) -> Option<CallerSite> {
        if let Some(e) = self.0.iter().find(|e| e.0 == caller && e.1 == callee) {
            return e.2;
        }
        #[cfg(all(feature = "jit", jit_native))]
        let site = super::jit_tier::caller_site(caller, callee);
        #[cfg(not(all(feature = "jit", jit_native)))]
        let site = None;
        self.0.push((caller, callee, site));
        site
    }

    /// The pc of an activation of `caller` that entered `callee` by a
    /// compiled native call, when its compiled body has one call site that
    /// did.
    fn pc(&mut self, caller: u32, callee: u32) -> Option<u32> {
        self.get(caller, callee)?.pc
    }

    /// The receiver the activation of `caller` whose window is at `window`
    /// passed `callee` at the call site that entered it, or `undefined` and
    /// `true` for one that constructed it (a receiver that is not an object
    /// is none).
    fn receiver(&mut self, caller: u32, callee: u32, window: u64) -> Option<(NanBox, bool)> {
        let site = self.get(caller, callee)?;
        if site.construct {
            return Some((NanBox::undefined(), true));
        }
        let at = window.checked_add(u64::from(site.recv?) * 8)?;
        stack_word(at)
            .filter(|t| t.as_handle().is_some())
            .map(|t| (t, false))
    }
}

/// The value in the word of the live register stack at address `at` (see
/// `jit_tier::stack_word`).
fn stack_word(at: u64) -> Option<NanBox> {
    #[cfg(all(feature = "jit", jit_native))]
    {
        super::jit_tier::stack_word(at)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = at;
        None
    }
}

/// The raw-frame flags of a natively entered activation whose call site
/// [`call_receiver`] read: `[[Construct]]`'s, or a method call's receiver
/// to check when formatted.
fn receiver_flags(construct: bool) -> u32 {
    if construct {
        FrameRec::CONSTRUCT
    } else {
        GUESSED_RECEIVER | INLINED_METHOD
    }
}

/// A compiled activation natively entered between an op site's and the
/// record's (see [`native_acts`]), as a capture shows it.
struct NativeAct {
    /// Its function.
    func: u32,
    /// The pc of its call site that entered the one inside it.
    at: u32,
    /// The function value its header names.
    callee: NanBox,
    /// Its header's address.
    hdr: u64,
    /// Its register window's address.
    window: u64,
}

/// The compiled activations natively entered between one of `inner` and
/// the nearest one of `outer`, with their headers' callees and addresses
/// and their windows; and the header of the one of `inner`, if it has one
/// (see `jit_tier::native_acts`).
#[allow(clippy::type_complexity)]
fn native_acts(
    realm: &Realm,
    inner: u32,
    outer: u32,
) -> (Option<u64>, Vec<(u32, NanBox, u64, u64)>) {
    #[cfg(all(feature = "jit", jit_native))]
    {
        super::jit_tier::native_acts(realm, inner, outer)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = (realm, inner, outer);
        (None, Vec::new())
    }
}

/// The register window a record's site word `site` and window word `regs`
/// name (see `jit_tier::site_regs`).
fn site_regs(site: u64, regs: u64) -> u64 {
    #[cfg(all(feature = "jit", jit_native))]
    {
        super::jit_tier::site_regs(site, regs)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = site;
        regs
    }
}

/// The native calls from the activation of record `record` (function
/// `outer`) to that of the op whose activations are `chain` (the op's
/// function's last), outermost first, with the op's register window, when
/// the register stack shows them (see `jit_tier::native_path`; `raw` is
/// the record's window word).
fn native_steps(
    realm: &Realm,
    record: usize,
    outer: u32,
    chain: &[(u32, usize, [NanBox; 4])],
    raw: u64,
) -> Option<(u64, Vec<NativeStepOf>)> {
    #[cfg(all(feature = "jit", jit_native))]
    {
        let inner = chain.last()?.0;
        let p = super::jit_tier::native_path(realm, record, outer, inner, raw)?;
        Some((p.window, p.steps))
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = (realm, record, outer, chain, raw);
        None
    }
}

#[cfg(all(feature = "jit", jit_native))]
type NativeStepOf = super::jit_tier::NativeStep;
#[cfg(not(all(feature = "jit", jit_native)))]
type NativeStepOf = ();

/// The frames of the activations from an op's (`chain`, innermost first)
/// out to the record's of function `outer` through the native calls
/// `steps` (outermost first) — each natively entered activation's
/// receiver and `[[Construct]]` read at the call that entered it — pushed
/// onto `vals`, but for the record's own; returns the record's pc.
fn steps_frames(
    realm: &mut Realm,
    outer: u32,
    chain: &[(u32, usize, [NanBox; 4])],
    steps: &[NativeStepOf],
    vals: &mut Vec<NanBox>,
    limit: usize,
) -> Option<u32> {
    #[cfg(all(feature = "jit", jit_native))]
    {
        let push = |vals: &mut Vec<NanBox>,
                    frames: &[(u32, usize, [NanBox; 4])],
                    entered: Option<&NativeStepOf>| {
            let last = frames.len().saturating_sub(1);
            for (k, &(func, p, [this, callee, flags, name])) in frames.iter().enumerate() {
                if vals.len() >= limit.saturating_mul(SLOTS) {
                    return;
                }
                let mut v = frame_vals(func, u32::try_from(p).ok(), 0, this, callee);
                v[2] = flags;
                v[4] = name;
                if k == last
                    && let Some(s) = entered
                {
                    if s.construct {
                        v[2] = NanBox::number(f64::from(receiver_flags(true)));
                        v[3] = NanBox::undefined();
                    } else if s.this.as_handle().is_some() {
                        v[2] = NanBox::number(f64::from(receiver_flags(false)));
                        v[3] = s.this;
                    } else {
                        v[2] = NanBox::number(0.0);
                        v[3] = NanBox::undefined();
                    }
                    if !s.callee_val.is_undefined() {
                        v[5] = s.callee_val;
                    }
                }
                vals.extend_from_slice(&v);
            }
        };
        push(vals, chain, steps.last());
        for k in (1..steps.len()).rev() {
            let s = &steps[k];
            let frames = op_site_frames(realm, s.word, s.window).unwrap_or_default();
            push(vals, &frames, Some(&steps[k - 1]));
        }
        let s = steps.first()?;
        let frames = op_site_frames(realm, s.word, s.window).unwrap_or_default();
        let (own, rest) = frames.split_last()?;
        push(vals, rest, None);
        (own.0 == outer)
            .then(|| u32::try_from(own.1).ok())
            .flatten()
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = (realm, outer, chain, steps, vals, limit);
        None
    }
}

/// The raw-array values of frame `func` at `pc` (`None`: unknown).
fn frame_vals(
    func: u32,
    pc: Option<u32>,
    flags: u32,
    this: NanBox,
    callee: NanBox,
) -> [NanBox; SLOTS] {
    [
        NanBox::number(f64::from(func)),
        NanBox::number(pc.map_or(-1.0, f64::from)),
        NanBox::number(f64::from(flags)),
        this,
        NanBox::number(0.0),
        callee,
    ]
}

/// A built-in the VM runs itself, without its function value at hand (an
/// array's `map` loop, `JSON.parse`): a [`FrameRec::NATIVE`] record's
/// `callee` is its code as a Number ([`NativeName::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NativeName {
    /// `JSON.parse`.
    JsonParse,
    /// `JSON.stringify`.
    JsonStringify,
    /// `Array.from`.
    ArrayFrom,
    /// `Object.keys`.
    ObjectKeys,
    /// `Object.values`.
    ObjectValues,
    /// `Object.entries`.
    ObjectEntries,
    /// `String(…)`.
    String,
    /// `Number(…)`.
    Number,
    /// `forEach` of the receiver (an array, a `Map`, a `Set`).
    ForEach,
    /// `Array.prototype.map`.
    Map,
    /// `Array.prototype.filter`.
    Filter,
    /// `Array.prototype.some`.
    Some,
    /// `Array.prototype.every`.
    Every,
    /// `Array.prototype.find`.
    Find,
    /// `Array.prototype.findIndex`.
    FindIndex,
    /// `Array.prototype.findLast`.
    FindLast,
    /// `Array.prototype.findLastIndex`.
    FindLastIndex,
    /// `Array.prototype.reduce`.
    Reduce,
    /// `Array.prototype.reduceRight`.
    ReduceRight,
    /// `Array.prototype.flatMap`.
    FlatMap,
    /// `Array.prototype.sort`.
    Sort,
    /// `Array.prototype.toSorted`.
    ToSorted,
    /// `String.prototype.replace`.
    Replace,
    /// `String.prototype.replaceAll`.
    ReplaceAll,
    /// A generator's `next` (the record's receiver is its frame cell).
    GenNext,
    /// A generator's `throw`.
    GenThrow,
    /// A generator's `return`.
    GenReturn,
}

impl NativeName {
    const ALL: [Self; 27] = [
        Self::JsonParse,
        Self::JsonStringify,
        Self::ArrayFrom,
        Self::ObjectKeys,
        Self::ObjectValues,
        Self::ObjectEntries,
        Self::String,
        Self::Number,
        Self::ForEach,
        Self::Map,
        Self::Filter,
        Self::Some,
        Self::Every,
        Self::Find,
        Self::FindIndex,
        Self::FindLast,
        Self::FindLastIndex,
        Self::Reduce,
        Self::ReduceRight,
        Self::FlatMap,
        Self::Sort,
        Self::ToSorted,
        Self::Replace,
        Self::ReplaceAll,
        Self::GenNext,
        Self::GenThrow,
        Self::GenReturn,
    ];

    /// The record `callee` naming it.
    #[must_use]
    pub fn code(self) -> NanBox {
        NanBox::number(f64::from(self as u8))
    }

    /// The built-in method a call by the name `key` runs (an array's
    /// higher-order method, a string's `replace`).
    #[must_use]
    pub fn of_method(key: &[u8]) -> Option<Self> {
        Some(match key {
            b"forEach" => Self::ForEach,
            b"map" => Self::Map,
            b"filter" => Self::Filter,
            b"some" => Self::Some,
            b"every" => Self::Every,
            b"find" => Self::Find,
            b"findIndex" => Self::FindIndex,
            b"findLast" => Self::FindLast,
            b"findLastIndex" => Self::FindLastIndex,
            b"reduce" => Self::Reduce,
            b"reduceRight" => Self::ReduceRight,
            b"flatMap" => Self::FlatMap,
            b"sort" => Self::Sort,
            b"toSorted" => Self::ToSorted,
            b"replace" => Self::Replace,
            b"replaceAll" => Self::ReplaceAll,
            _ => return None,
        })
    }

    /// Its frame's receiver type (`None`: the receiver's; empty: a plain
    /// call) and function name.
    fn parts(self) -> (Option<&'static str>, &'static str) {
        match self {
            Self::JsonParse => (Some("JSON"), "parse"),
            Self::JsonStringify => (Some("JSON"), "stringify"),
            Self::ArrayFrom => (Some("Function"), "from"),
            Self::ObjectKeys => (Some("Function"), "keys"),
            Self::ObjectValues => (Some("Function"), "values"),
            Self::ObjectEntries => (Some("Function"), "entries"),
            Self::String => (Some(""), "String"),
            Self::Number => (Some(""), "Number"),
            Self::ForEach => (None, "forEach"),
            Self::Map => (None, "map"),
            Self::Filter => (None, "filter"),
            Self::Some => (None, "some"),
            Self::Every => (None, "every"),
            Self::Find => (None, "find"),
            Self::FindIndex => (None, "findIndex"),
            Self::FindLast => (None, "findLast"),
            Self::FindLastIndex => (None, "findLastIndex"),
            Self::Reduce => (None, "reduce"),
            Self::ReduceRight => (None, "reduceRight"),
            Self::FlatMap => (None, "flatMap"),
            Self::Sort => (None, "sort"),
            Self::ToSorted => (None, "toSorted"),
            Self::Replace => (None, "replace"),
            Self::ReplaceAll => (None, "replaceAll"),
            Self::GenNext => (None, "next"),
            Self::GenThrow => (None, "throw"),
            Self::GenReturn => (None, "return"),
        }
    }
}

/// The raw-array function id of a built-in's frame (see
/// [`FrameRec::NATIVE`]).
const NATIVE_FRAME: f64 = -3.0;

/// The raw-array function id of a `Promise` combinator's frame
/// (`at async Promise.all (index i)`): its pc slot holds the index, its
/// column slot the combinator (see [`crate::nbexec::promise::combinator_of_reaction`]).
const COMBINATOR_FRAME: f64 = -2.0;

/// The async activation one reaction of a promise resumes: the suspended
/// async function's frame cell an `await` registered it for.
fn awaiting_cell(realm: &Realm, r: &crate::cell::Reaction) -> Option<Handle> {
    let h = Handle::from_raw(r.on_fulfilled.as_handle()?);
    if r.resume {
        return realm.vm_frame(h).map(|_| h);
    }
    match realm.bound_native_at(h) {
        Some((crate::nbexec::N_ASYNC_RESUME_FULFILL, t)) => realm.vm_frame(t).map(|_| t),
        _ => None,
    }
}

/// Appends to `vals`, up to `limit` frames in all, the chain of async
/// functions awaiting the one whose frame cell is `holder` (the activation
/// a promise job resumed): from its result promise, the one async function
/// whose `await` is that promise's only reaction (`at async f`, at that
/// `await`), then the one awaiting that function's promise, and so on — or
/// a `Promise.all`-like combinator (`at async Promise.all (index i)`),
/// continued from the promise it settles, or the promise this one resolves
/// (an async function returning it), continued from there. Nothing runs
/// and nothing is allocated: only the reactions the promises hold are read.
fn async_chain(realm: &Realm, holder: NanBox, vals: &mut Vec<NanBox>, limit: usize) {
    let Some(mut promise) = holder
        .as_handle()
        .and_then(|h| realm.vm_frame(Handle::from_raw(h)))
        .map(|f| f.aux)
    else {
        return;
    };
    // (A promise resolved with another adds no frame: the walk is bounded
    // by steps as well as by frames.)
    for _ in 0..limit.saturating_mul(2).min(1 << 16) {
        if vals.len() >= limit.saturating_mul(SLOTS) {
            return;
        }
        let Some(state) = promise
            .as_handle()
            .and_then(|h| realm.promise_state(Handle::from_raw(h)))
        else {
            return;
        };
        let [r] = state.reactions.as_slice() else {
            return;
        };
        if let Some(cell) = awaiting_cell(realm, r) {
            let Some(f) = realm.vm_frame(cell) else {
                return;
            };
            let this = realm
                .vm_fn_pos
                .get(f.func as usize)
                .and_then(|d| f.regs.get(d.this_reg as usize))
                .copied()
                .unwrap_or(NanBox::undefined());
            // (The cell's pc is the resumption's, just past the `await`.)
            vals.extend_from_slice(&frame_vals(
                f.func,
                Some(f.pc.saturating_sub(1)),
                FrameRec::ASYNC,
                this,
                f.callee,
            ));
            promise = f.aux;
        } else if let Some((kind, next, index)) =
            crate::nbexec::promise::combinator_of_reaction(realm, r.on_fulfilled, r.on_rejected)
        {
            vals.extend_from_slice(&[
                NanBox::number(COMBINATOR_FRAME),
                NanBox::number(f64::from(index)),
                NanBox::number(f64::from(FrameRec::ASYNC)),
                NanBox::undefined(),
                NanBox::number(f64::from(kind)),
                NanBox::undefined(),
            ]);
            promise = next;
        } else if let Some(next) =
            crate::nbexec::promise::resolved_by_reaction(realm, r.on_fulfilled)
        {
            promise = next;
        } else {
            return;
        }
    }
}

/// Captures at most `limit` of the live activations, innermost first, into
/// the internal array an error keeps. `skip`: drop every activation up to
/// and including the innermost one of that function (`captureStackTrace`'s
/// `constructorOpt`; none at all when it is not running). `provisional`:
/// the engine-thrown error the capture is for, whose innermost position the
/// unwinding fills in. `None` when there is nothing to record.
pub fn capture(
    realm: &mut Realm,
    limit: usize,
    skip: Option<u32>,
    provisional: Option<Handle>,
) -> Option<Handle> {
    let n = realm.vm_frames.len();
    if n == 0 || limit == 0 {
        return None;
    }
    let mut vals: Vec<NanBox> = Vec::with_capacity(limit.min(n) * SLOTS);
    let mut skipping = skip.is_some();
    let mut eval_k = realm.vm_eval_pos.len();
    let mut sites = CallerSites::default();
    for i in (0..n).rev() {
        let f = realm.vm_frames[i];
        let site = if i + 1 == n { realm.vm_site } else { f.site };
        let is_eval = f.flags & FrameRec::EVAL != 0;
        if is_eval {
            eval_k = eval_k.saturating_sub(1);
        }
        if skipping {
            if !is_eval && Some(f.func) == skip {
                skipping = false;
            }
            continue;
        }
        if vals.len() >= limit.saturating_mul(SLOTS) {
            break;
        }
        if f.flags & FrameRec::NATIVE != 0 {
            vals.extend_from_slice(&[
                NanBox::number(NATIVE_FRAME),
                NanBox::number(-1.0),
                NanBox::number(f64::from(f.flags)),
                f.this,
                NanBox::number(0.0),
                f.callee,
            ]);
            continue;
        }
        let mut pc = site_pc(site);
        // A compiled-code site: the activations its op runs in. Those of
        // inlined callees (and of a compiled activation a compiled caller
        // entered with no record of its own) come before the record's.
        let raw = if i + 1 == n {
            realm.vm_site_regs
        } else {
            f.regs
        };
        let mut regs = site_regs(site, raw);
        let mut chain = op_site_frames(realm, site, regs);
        // The native calls between the record's activation and the op's,
        // read off the register stack (`jit_tier::native_path`), which also
        // tells the op's window exactly.
        let mut steps = Vec::new();
        if let Some(c) = &chain
            && !is_eval
            && let Some((window, s)) = native_steps(realm, i, f.func, c, raw)
        {
            if window != regs {
                regs = window;
                chain = op_site_frames(realm, site, regs);
            }
            steps = s;
        }
        if let Some(chain) = &chain
            && !steps.is_empty()
        {
            pc = steps_frames(realm, f.func, chain, &steps, &mut vals, limit);
            if vals.len() >= limit.saturating_mul(SLOTS) {
                break;
            }
        } else if let Some(chain) = chain {
            let (own, own_pc) = chain.last().map_or((u32::MAX, usize::MAX), |e| (e.0, e.1));
            let ours = own == f.func && !is_eval;
            let extra = if ours {
                &chain[..chain.len() - 1]
            } else {
                &chain[..]
            };
            // (Compiled activations that natively entered one another
            // between the op's and the record's, from the register stack's
            // call headers: each the caller, at its one call site, of the
            // one inside it, and the record's function the caller of the
            // outermost — else none is shown.)
            let (own_hdr, acts) = if ours {
                (None, Vec::new())
            } else {
                native_acts(realm, own, f.func)
            };
            let mut mids: Vec<NativeAct> = Vec::new();
            let mut inner = own;
            for &(mid, callee, hdr, window) in &acts {
                if sites.pc(f.func, inner).is_some() {
                    break;
                }
                let Some(at) = sites.pc(mid, inner) else {
                    break;
                };
                mids.push(NativeAct {
                    func: mid,
                    at,
                    callee,
                    hdr,
                    window,
                });
                inner = mid;
            }
            let own_at = if ours { None } else { sites.pc(f.func, inner) };
            if !ours && own_at.is_none() {
                mids.clear();
            }
            // The receivers of the natively entered activations: each read
            // off its caller's window at the call site that entered it (the
            // record's window ends where the outermost one's header, or
            // window, begins), kept when formatted only if they hold the
            // method (`GUESSED_RECEIVER`).
            let receiver =
                |sites: &mut CallerSites, k: usize, func: u32, area: u64| match mids.get(k) {
                    Some(caller) => sites.receiver(caller.func, func, caller.window),
                    None => {
                        let n = sites.get(f.func, func)?.n_regs;
                        let w = area.checked_sub(u64::try_from(n * 8).ok()?)?;
                        sites.receiver(f.func, func, w)
                    }
                };
            let own_this = if ours || regs == 0 {
                None
            } else {
                receiver(&mut sites, 0, own, own_hdr.unwrap_or(regs))
            };
            let last = extra.len().saturating_sub(1);
            for (k, &(func, p, [this, callee, flags, name])) in extra.iter().enumerate() {
                if vals.len() >= limit.saturating_mul(SLOTS) {
                    break;
                }
                let mut v = frame_vals(func, u32::try_from(p).ok(), 0, this, callee);
                v[2] = flags;
                v[4] = name;
                if k == last
                    && let Some((t, construct)) = own_this
                {
                    v[3] = t;
                    v[2] = NanBox::number(f64::from(receiver_flags(construct)));
                }
                vals.extend_from_slice(&v);
            }
            pc = if ours {
                u32::try_from(own_pc).ok()
            } else {
                for (k, m) in mids.iter().enumerate() {
                    if vals.len() >= limit.saturating_mul(SLOTS) {
                        break;
                    }
                    let how = receiver(&mut sites, k + 1, m.func, m.hdr);
                    vals.extend_from_slice(&frame_vals(
                        m.func,
                        Some(m.at),
                        how.map_or(0, |(_, c)| receiver_flags(c)),
                        how.map_or(NanBox::undefined(), |(t, _)| t),
                        m.callee,
                    ));
                }
                if own_at.is_some() {
                    own_at
                } else if let Some(site) = sites.get(f.func, own).filter(|s| s.word != 0) {
                    // (A call from a callee the record's body inlined: that
                    // activation's frames, at the call, then the record's.)
                    let word = site.word;
                    let window = own_hdr
                        .or((regs != 0).then_some(regs))
                        .and_then(|a| a.checked_sub(u64::try_from(site.n_regs * 8).ok()?))
                        .unwrap_or(0);
                    let chain = op_site_frames(realm, word, window).unwrap_or_default();
                    let own_pc = chain.last().filter(|e| e.0 == f.func).map(|e| e.1);
                    if own_pc.is_some() {
                        for &(func, p, [this, callee, flags, name]) in &chain[..chain.len() - 1] {
                            if vals.len() >= limit.saturating_mul(SLOTS) {
                                break;
                            }
                            let mut v = frame_vals(func, u32::try_from(p).ok(), 0, this, callee);
                            v[2] = flags;
                            v[4] = name;
                            vals.extend_from_slice(&v);
                        }
                    }
                    own_pc.and_then(|p| u32::try_from(p).ok())
                } else {
                    None
                }
            };
            if vals.len() >= limit.saturating_mul(SLOTS) {
                break;
            }
        }
        if is_eval {
            let debug = realm.vm_eval_pos.get(eval_k);
            let (line, col) = debug
                .and_then(|d| d.positions.lookup(pc.unwrap_or(0)))
                .unwrap_or((0, 0));
            // (Its callee slot holds where the eval code was compiled.)
            let origin = debug
                .and_then(|d| d.origin.as_deref())
                .and_then(|o| o.eval_origin.clone());
            vals.extend_from_slice(&[
                NanBox::number(-1.0),
                NanBox::number(f64::from(line)),
                NanBox::number(f64::from(f.flags)),
                f.this,
                NanBox::number(f64::from(col)),
                origin.map_or(NanBox::undefined(), |o| {
                    NanBox::handle(realm.new_string(&o).to_raw())
                }),
            ]);
        } else {
            vals.extend_from_slice(&frame_vals(f.func, pc, f.flags, f.this, f.callee));
        }
        // The activation a promise job resumed: below it is the job loop,
        // and after it come the async functions awaiting it.
        if let Some((at, holder)) = realm.vm_resumed
            && at == i
        {
            async_chain(realm, holder, &mut vals, limit);
            break;
        }
    }
    if vals.is_empty() {
        return None;
    }
    let arr = realm.new_array(vals);
    if let Some(e) = provisional {
        realm.vm_stack_patch = Some((e.to_raw(), n, limit));
    }
    Some(arr)
}

/// One rendered frame of a stack trace (what a `CallSite` reports).
#[derive(Clone, Debug)]
pub struct FrameInfo {
    /// The function's name (`None`: anonymous).
    pub function_name: Option<String>,
    /// The receiver's type name, for a method call (`None`: top level).
    pub type_name: Option<String>,
    /// The script name (`None`: unnamed).
    pub file: Option<String>,
    /// The 1-based line and column (`None`: unknown).
    pub line_col: Option<(u32, u32)>,
    /// A `[[Construct]]` activation.
    pub is_construct: bool,
    /// A resumed `async` function.
    pub is_async: bool,
    /// Eval code.
    pub is_eval: bool,
    /// The receiver is the global object, `undefined` or `null`.
    pub is_toplevel: bool,
    /// The activation's receiver.
    pub this: NanBox,
    /// The function id (`None` for an eval body).
    pub func: Option<u32>,
    /// A `Promise.all` / `allSettled` / `any` frame: the element's index.
    pub promise_index: Option<u32>,
    /// A built-in's frame (`at Array.map (<anonymous>)`).
    pub is_native: bool,
    /// Eval or `Function(…)` code's: where it was compiled (`eval at f
    /// (file:line:col)`, a `CallSite`'s `getEvalOrigin`).
    pub eval_origin: Option<String>,
}

impl FrameInfo {
    /// The frame's location: `file:line:col` (`<anonymous>` for an unnamed
    /// script).
    #[must_use]
    pub fn location(&self) -> String {
        let file = self.file.as_deref().unwrap_or("<anonymous>");
        let loc = match self.line_col {
            Some((l, c)) => alloc::format!("{file}:{l}:{c}"),
            None => String::from(file),
        };
        // Eval code's leads with where it was compiled, as V8's does.
        match &self.eval_origin {
            Some(o) => alloc::format!("{o}, {loc}"),
            None => loc,
        }
    }

    /// The frame's text after `at ` (a `CallSite`'s `toString`).
    #[must_use]
    pub fn render(&self) -> String {
        if let Some(i) = self.promise_index {
            let name = self.function_name.as_deref().unwrap_or("Promise.all");
            return alloc::format!("async {name} (index {i})");
        }
        let loc = self.location();
        let fname = self.function_name.as_deref().filter(|n| !n.is_empty());
        let mut name = if self.is_construct {
            alloc::format!("new {}", fname.unwrap_or("<anonymous>"))
        } else if let (Some(t), false, false) = (
            &self.type_name,
            self.is_toplevel,
            // (An accessor's frame is `at get x`, without the receiver.)
            fname.is_some_and(|n| n.starts_with("get ") || n.starts_with("set ")),
        ) {
            alloc::format!("{t}.{}", fname.unwrap_or("<anonymous>"))
        } else {
            String::from(fname.unwrap_or(""))
        };
        if self.is_async {
            if name.is_empty() {
                return alloc::format!("async {loc}");
            }
            name = alloc::format!("async {name}");
        }
        if name.is_empty() {
            loc
        } else {
            alloc::format!("{name} ({loc})")
        }
    }
}

/// The receiver type name V8 shows for a method frame: a function
/// receiver's own name (a static method's class), else the `name` of the
/// `constructor` its prototype chain holds as a plain data property
/// (`Object` when there is none). No user code runs.
fn type_name(realm: &Realm, this: NanBox) -> Option<String> {
    let h = Handle::from_raw(this.as_handle()?);
    if realm.string_value(h).is_some() {
        return Some(String::from("String"));
    }
    let name_of = |f: Handle| -> Option<String> {
        realm
            .get_property(f, "name")
            .filter(|v| realm.type_of_value(*v) == "string")
            .map(|v| realm.to_display_string(v))
            .filter(|s| !s.is_empty())
    };
    let is_fn = |f: Handle| realm.is_callable_cell(f) || realm.is_vm_function(f);
    if is_fn(h) {
        return name_of(h).or_else(|| Some(String::from("Function")));
    }
    let mut cur = Some(h);
    let mut depth = 0;
    while let Some(o) = cur {
        if let Some(c) = realm.get_property(o, "constructor") {
            if let Some(ch) = c.as_handle().map(Handle::from_raw)
                && is_fn(ch)
            {
                return name_of(ch).or_else(|| Some(String::from("Object")));
            }
            break;
        }
        depth += 1;
        if depth > 64 {
            break;
        }
        cur = realm.object_proto(o);
    }
    Some(String::from("Object"))
}

/// The receiver type name V8 shows for a built-in's frame: `Function` for
/// a function (`Function.from`), a primitive's wrapper (`String.replace`),
/// a generator's function (`gen.next`), else the constructor its prototype
/// chain names when that is not `Object`, else its `@@toStringTag` (own or
/// inherited data property, `tag_key` its storage key: `JSON.parse`), else
/// `Object`. No user code runs.
fn native_type_name(realm: &Realm, this: NanBox, tag_key: Option<&str>) -> String {
    let Some(h) = this.as_handle().map(Handle::from_raw) else {
        return String::from(if this.is_number() {
            "Number"
        } else if this.as_boolean().is_some() {
            "Boolean"
        } else {
            "Object"
        });
    };
    if realm.string_value(h).is_some() {
        return String::from("String");
    }
    if realm.symbol_at(h).is_some() {
        return String::from("Symbol");
    }
    if realm.is_bigint(h) {
        return String::from("BigInt");
    }
    if realm.is_callable_cell(h) || realm.is_vm_function(h) {
        return String::from("Function");
    }
    // (A generator, or its frame cell.)
    if let Some(f) = realm.vm_frame(h).or_else(|| {
        realm
            .get_property(h, super::VM_GEN)
            .or_else(|| realm.get_property(h, super::VM_AGEN))
            .and_then(|v| v.as_handle())
            .and_then(|c| realm.vm_frame(Handle::from_raw(c)))
    }) && let Some(name) = realm
        .vm_fn_name(f.func)
        .and_then(|n| realm.string_value(n))
        .filter(|s| !s.is_empty())
    {
        return name;
    }
    if let Some(t) = type_name(realm, this).filter(|t| t != "Object") {
        return t;
    }
    to_string_tag(realm, this, tag_key).unwrap_or_else(|| String::from("Object"))
}

/// The `@@toStringTag` of `this` (`tag_key` its storage key), an own or
/// inherited data property holding a String: no user code runs.
fn to_string_tag(realm: &Realm, this: NanBox, tag_key: Option<&str>) -> Option<String> {
    let key = tag_key?;
    let mut cur = this.as_handle().map(Handle::from_raw);
    for _ in 0..64 {
        let o = cur?;
        if let Some(t) = realm
            .get_property(o, key)
            .filter(|v| realm.type_of_value(*v) == "string")
        {
            return Some(realm.to_display_string(t));
        }
        cur = realm.object_proto(o);
    }
    None
}

/// The frame of a built-in (`at Array.map (<anonymous>)`, `at new Promise
/// (<anonymous>)`, `at JSON.parse (<anonymous>)`) whose record's callee is
/// `callee` (the function, or a [`NativeName`] code). `None` for an
/// anonymous one, which V8 does not show either.
fn native_frame(
    realm: &Realm,
    mut info: FrameInfo,
    callee: NanBox,
    tag_key: Option<&str>,
) -> Option<FrameInfo> {
    let (ty, name) = if let Some(code) = callee.as_number() {
        let (ty, name) = NativeName::ALL.get(code as usize)?.parts();
        (ty.map(String::from), String::from(name))
    } else {
        let f = Handle::from_raw(callee.as_handle()?);
        let name = realm
            .get_property(f, "name")
            .filter(|v| realm.type_of_value(*v) == "string")
            .map(|v| realm.to_display_string(v))?;
        (None, name)
    };
    let this = info.this;
    // (V8 shows no frame for `Function.prototype.call` / `apply`.)
    let callable = |v: NanBox| {
        v.as_handle()
            .map(Handle::from_raw)
            .is_some_and(|h| realm.is_callable_cell(h) || realm.is_vm_function(h))
    };
    if name.is_empty() || (matches!(name.as_str(), "call" | "apply") && callable(this)) {
        return None;
    }
    info.is_native = true;
    info.function_name = Some(name);
    // (The global object, `undefined` or `null`: a plain call.)
    info.is_toplevel = ty.as_deref() == Some("")
        || this.is_undefined()
        || this.is_null()
        || (info.is_toplevel && this.as_handle().is_some());
    if !info.is_toplevel && !info.is_construct {
        info.type_name = Some(ty.unwrap_or_else(|| native_type_name(realm, this, tag_key)));
    }
    Some(info)
}

/// The frames of the raw capture `raw` (see [`capture`]), resolved: names,
/// receiver types and positions. `global` is the global object (a receiver
/// that makes a frame top level); `tag_key`, the property key of
/// `@@toStringTag` (a built-in's frame may be named by it).
#[must_use]
pub fn frames_of(
    realm: &Realm,
    raw: Handle,
    global: Option<Handle>,
    tag_key: Option<&str>,
) -> Vec<FrameInfo> {
    let Some(vals) = realm.array_elements(raw) else {
        return Vec::new();
    };
    let num = |v: NanBox| v.as_number().unwrap_or(-1.0);
    let mut out = Vec::with_capacity(vals.len() / SLOTS);
    for c in vals.as_chunks::<SLOTS>().0 {
        let flags = num(c[2]) as u32;
        let this = c[3];
        // (Any realm's global object, and a `node:vm` context's global
        // proxy, in front of the global object its realm was built with.)
        let is_toplevel = match this.as_handle().map(Handle::from_raw) {
            None => true,
            Some(h) => {
                Some(h) == global
                    || realm.is_flagged_global(h)
                    || realm
                        .proxy_at(h)
                        .is_some_and(|(t, _)| realm.is_flagged_global(t))
            }
        };
        let mut info = FrameInfo {
            is_construct: flags & FrameRec::CONSTRUCT != 0,
            is_async: flags & FrameRec::ASYNC != 0,
            is_eval: flags & FrameRec::EVAL != 0,
            is_toplevel,
            this,
            function_name: None,
            type_name: None,
            file: None,
            line_col: None,
            func: None,
            promise_index: None,
            is_native: false,
            eval_origin: None,
        };
        let func = num(c[0]);
        if func == NATIVE_FRAME {
            if let Some(info) = native_frame(realm, info, c[5], tag_key) {
                out.push(info);
            }
            continue;
        }
        if func == COMBINATOR_FRAME {
            let name = match num(c[4]) as u32 {
                1 => "Promise.allSettled",
                2 => "Promise.any",
                _ => "Promise.all",
            };
            info.function_name = Some(String::from(name));
            info.promise_index = Some(num(c[1]) as u32);
            info.is_toplevel = true;
            out.push(info);
            continue;
        }
        if func < 0.0 {
            info.function_name = Some(String::from("eval"));
            info.eval_origin = c[5]
                .as_handle()
                .and_then(|h| realm.string_value(Handle::from_raw(h)));
            let (l, col) = (num(c[1]), num(c[4]));
            if l > 0.0 {
                info.line_col = Some((l as u32, col as u32));
            }
            out.push(info);
            continue;
        }
        let id = func as u32;
        info.func = Some(id);
        // The closure's own `name` (a method's, set when it was defined),
        // else the function's compiled name.
        let callee = c[5];
        info.function_name = callee
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|f| realm.get_property(f, "name"))
            .filter(|v| realm.type_of_value(*v) == "string")
            .map(|v| realm.to_display_string(v))
            .or_else(|| realm.vm_fn_name(id).and_then(|h| realm.string_value(h)))
            .filter(|s| !s.is_empty())
            // (An inlined accessor's, by its op.)
            .or_else(|| {
                c[4].as_handle()
                    .and_then(|h| realm.string_value(Handle::from_raw(h)))
            });
        let key = if flags & (GUESSED_RECEIVER | INLINED_METHOD) != 0 {
            method_key(realm, this, id)
        } else {
            None
        };
        if flags & GUESSED_RECEIVER != 0 && key.is_none() {
            info.this = NanBox::undefined();
            info.is_toplevel = true;
        }
        if flags & INLINED_METHOD != 0 && info.function_name.is_none() {
            info.function_name = key;
            if info.function_name.is_none() {
                info.is_toplevel = true;
            }
        }
        let debug = realm.vm_fn_pos.get(id as usize);
        let origin = debug.and_then(|d| d.origin.as_deref());
        // (An activation whose position nobody noted shows none.)
        let pc = num(c[1]);
        let line_col = if pc < 0.0 {
            None
        } else {
            debug.and_then(|d| d.positions.lookup(pc as u32))
        };
        let line_offset = origin.map_or(0, |o| o.line_offset);
        info.line_col = line_col.map(|(l, c)| (l.saturating_sub(line_offset).max(1), c));
        if let Some(o) = origin {
            if !o.name.is_empty() {
                info.file = Some(o.name.clone());
            }
            if matches!(o.kind, OriginKind::Eval | OriginKind::Function) {
                info.is_eval = true;
                info.eval_origin.clone_from(&o.eval_origin);
            }
            // The CommonJS wrapper is `Object.<anonymous>`, as Node's; V8
            // names a `Function(…)` body's frame `eval`.
            if info.function_name.as_deref() == Some("anonymous") {
                match o.kind {
                    OriginKind::CommonJs => info.function_name = None,
                    OriginKind::Function => info.function_name = Some(String::from("eval")),
                    _ => {}
                }
            }
        }
        // (Node runs a script's code as a CommonJS module's, called with
        // `module.exports` as its receiver.)
        if debug.is_some_and(|d| d.node_main) && info.is_toplevel && !info.is_async {
            info.is_toplevel = false;
            info.function_name = None;
            info.type_name = Some(String::from("Object"));
        } else if !info.is_toplevel && !info.is_construct {
            // (No constructor naming it: its `@@toStringTag`, as V8 names a
            // module namespace receiver `Module`.)
            info.type_name = type_name(realm, this).map(|t| {
                if t == "Object"
                    && let Some(tag) = to_string_tag(realm, this, tag_key)
                {
                    tag
                } else {
                    t
                }
            });
        }
        out.push(info);
    }
    out
}

/// Where eval or `Function(…)` code compiled now is compiled from, as V8
/// names it: `eval at f (file:line:col)` for the innermost activation (past
/// built-ins' frames), the location an eval code's own origin when that
/// activation is eval code (`eval at <anonymous> (eval at f (…))`), and
/// `<anonymous>` for an unnamed function. `global`: the global object.
#[must_use]
pub fn eval_origin(realm: &mut Realm, global: Option<Handle>) -> String {
    let rec = realm
        .vm_frames
        .iter()
        .rev()
        .find(|f| f.flags & FrameRec::NATIVE == 0)
        .copied();
    if let Some(f) = rec
        && f.flags & FrameRec::EVAL != 0
    {
        let outer = realm
            .vm_eval_pos
            .last()
            .and_then(|d| d.origin.as_deref())
            .and_then(|o| o.eval_origin.clone())
            .unwrap_or_else(|| String::from("unknown location"));
        return alloc::format!("eval at <anonymous> ({outer})");
    }
    let frames = capture(realm, 8, None, None)
        .map(|raw| frames_of(realm, raw, global, None))
        .unwrap_or_default();
    let Some(f) = frames.iter().find(|f| !f.is_native) else {
        return String::from("eval at <anonymous> (unknown location)");
    };
    let name = f.function_name.as_deref().unwrap_or("<anonymous>");
    let loc = if f.file.is_some() || f.eval_origin.is_none() {
        let mut g = f.clone();
        g.eval_origin = None;
        if g.file.is_none() && g.line_col.is_none() {
            String::from("unknown location")
        } else {
            g.location()
        }
    } else {
        f.eval_origin.clone().unwrap_or_default()
    };
    alloc::format!("eval at {name} ({loc})")
}

/// The V8-format trace lines of `frames` (`\n    at …` each).
#[must_use]
pub fn render(frames: &[FrameInfo]) -> String {
    let mut s = String::new();
    for f in frames {
        s.push_str("\n    at ");
        s.push_str(&f.render());
    }
    s
}

/// The source location of the site word `site` (see [`FrameRec::site`]) in
/// an activation of function `func`: its script's name, 1-based line and
/// column (`None` when unknown, or the script is unnamed). Where an uncaught
/// throw happened, for the line the host prints with a caret under it.
#[must_use]
pub fn site_location(realm: &Realm, func: u32, site: u64) -> Option<(String, u32, u32)> {
    let (func, pc) = match op_site_chain(site) {
        Some(chain) => {
            let &(f, p) = chain.first()?;
            (f, u32::try_from(p).ok()?)
        }
        None => (func, site_pc(site)?),
    };
    let debug = realm.vm_fn_pos.get(func as usize)?;
    let origin = debug.origin.as_deref()?;
    if origin.name.is_empty() {
        return None;
    }
    let (line, col) = debug.positions.lookup(pc)?;
    let line = line.saturating_sub(origin.line_offset).max(1);
    Some((origin.name.clone(), line, col))
}
