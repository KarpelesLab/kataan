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
}

impl FnDebug {
    /// The debug record of `p`.
    #[must_use]
    pub fn of(p: &FnProto) -> Self {
        Self {
            positions: p.positions.clone(),
            origin: p.origin.clone(),
        }
    }
}

/// Values per captured frame in the raw array: the function id (`-1` for an
/// eval body), the pc (`-1` unknown; an eval body's line), the flags, the
/// receiver, an eval body's column, and the callee.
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
        super::jit_tier::resolve_op_site(usize::try_from(site & !1).ok()?)
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        None
    }
}

/// The pc of an activation of `caller` that entered `callee` by a compiled
/// native call (which notes no site), when its compiled body has one call
/// site that did.
fn hidden_caller_pc(caller: u32, callee: u32) -> Option<u32> {
    #[cfg(all(feature = "jit", jit_native))]
    {
        super::jit_tier::caller_site_of(caller, callee).and_then(|p| u32::try_from(p).ok())
    }
    #[cfg(not(all(feature = "jit", jit_native)))]
    {
        let _ = (caller, callee);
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
        if vals.len() >= limit * SLOTS {
            break;
        }
        let mut pc = site_pc(site);
        // A compiled-code site: the activations its op runs in. Those of
        // inlined callees (and of a compiled activation a compiled caller
        // entered with no record of its own) come before the record's.
        if let Some(chain) = op_site_chain(site) {
            let (own, own_pc) = chain.last().copied().unwrap_or((u32::MAX, usize::MAX));
            let ours = own == f.func && !is_eval;
            let extra = if ours {
                &chain[..chain.len() - 1]
            } else {
                &chain[..]
            };
            for &(func, p) in extra {
                if vals.len() >= limit * SLOTS {
                    break;
                }
                vals.extend_from_slice(&frame_vals(
                    func,
                    u32::try_from(p).ok(),
                    0,
                    NanBox::undefined(),
                    NanBox::undefined(),
                ));
            }
            pc = if ours {
                u32::try_from(own_pc).ok()
            } else {
                hidden_caller_pc(f.func, own)
            };
            if vals.len() >= limit * SLOTS {
                break;
            }
        }
        if is_eval {
            let (line, col) = realm
                .vm_eval_pos
                .get(eval_k)
                .and_then(|d| d.positions.lookup(pc.unwrap_or(0)))
                .unwrap_or((0, 0));
            vals.extend_from_slice(&[
                NanBox::number(-1.0),
                NanBox::number(f64::from(line)),
                NanBox::number(f64::from(f.flags)),
                f.this,
                NanBox::number(f64::from(col)),
                f.callee,
            ]);
        } else {
            vals.extend_from_slice(&frame_vals(f.func, pc, f.flags, f.this, f.callee));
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
}

impl FrameInfo {
    /// The frame's location: `file:line:col` (`<anonymous>` for an unnamed
    /// script).
    #[must_use]
    pub fn location(&self) -> String {
        let file = self.file.as_deref().unwrap_or("<anonymous>");
        match self.line_col {
            Some((l, c)) => alloc::format!("{file}:{l}:{c}"),
            None => String::from(file),
        }
    }

    /// The frame's text after `at ` (a `CallSite`'s `toString`).
    #[must_use]
    pub fn render(&self) -> String {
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
        if self.is_async && !name.is_empty() {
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

/// The frames of the raw capture `raw` (see [`capture`]), resolved: names,
/// receiver types and positions. `global` is the global object (a receiver
/// that makes a frame top level).
#[must_use]
pub fn frames_of(realm: &Realm, raw: Handle, global: Option<Handle>) -> Vec<FrameInfo> {
    let Some(vals) = realm.array_elements(raw) else {
        return Vec::new();
    };
    let num = |v: NanBox| v.as_number().unwrap_or(-1.0);
    let mut out = Vec::with_capacity(vals.len() / SLOTS);
    for c in vals.as_chunks::<SLOTS>().0 {
        let flags = num(c[2]) as u32;
        let this = c[3];
        let is_toplevel = match this.as_handle() {
            None => true,
            Some(h) => Some(Handle::from_raw(h)) == global,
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
        };
        let func = num(c[0]);
        if func < 0.0 {
            info.function_name = Some(String::from("eval"));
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
            .filter(|s| !s.is_empty());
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
            if matches!(o.kind, OriginKind::Eval) {
                info.is_eval = true;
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
        if !info.is_toplevel && !info.is_construct {
            info.type_name = type_name(realm, this);
        }
        out.push(info);
    }
    out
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
