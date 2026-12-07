//! The host half of stack traces: `Error.stackTraceLimit`, the capture an
//! error makes when it is constructed (see [`crate::nbvm::stack_trace`]),
//! the lazily rendered and then cached `stack` text, `Error.captureStackTrace`
//! and V8's `Error.prepareStackTrace` hook with its `CallSite` objects.

use super::{ERROR_DATA, ExecError, Interp};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbvm::stack_trace::{self, FrameInfo};
use alloc::string::String;
use alloc::vec::Vec;

/// `Error.captureStackTrace(targetObject[, constructorOpt])`.
pub(crate) const N_ERROR_CAPTURE_STACK_TRACE: u16 = 1720;
/// The first `CallSite.prototype` method; the others follow in
/// [`CALLSITE_METHODS`] order.
pub(crate) const N_CALLSITE_FIRST: u16 = 1721;
/// The `CallSite.prototype` methods, in native-id order from
/// [`N_CALLSITE_FIRST`].
pub(crate) const CALLSITE_METHODS: [&str; 20] = [
    "getThis",
    "getTypeName",
    "getFunction",
    "getFunctionName",
    "getMethodName",
    "getFileName",
    "getLineNumber",
    "getColumnNumber",
    "getEvalOrigin",
    "isToplevel",
    "isEval",
    "isNative",
    "isConstructor",
    "isAsync",
    "isPromiseAll",
    "getPromiseIndex",
    "getScriptNameOrSourceURL",
    "getEnclosingLineNumber",
    "getEnclosingColumnNumber",
    "toString",
];
/// One past the last `CallSite.prototype` method id.
pub(crate) const N_CALLSITE_END: u16 = N_CALLSITE_FIRST + CALLSITE_METHODS.len() as u16;
/// The getter of a `captureStackTrace` target's own `stack`.
pub(crate) const N_CAPTURED_STACK_GET: u16 = 1745;
/// The setter of a `captureStackTrace` target's own `stack`.
pub(crate) const N_CAPTURED_STACK_SET: u16 = 1746;

/// Hidden key of an error's rendered `stack` (the value its first read
/// produced, kept for later reads as V8 keeps it).
pub(crate) const STACK_CACHE: &str = "\u{0}stackstr";
/// Hidden key marking an error whose `stack` starts with the source context
/// of a syntax error (Node's decorated stack: an uncaught report shows no
/// other).
pub(crate) const DECORATED: &str = "\u{0}decorated";
/// Hidden key of a `CallSite`'s data (see [`Interp::make_callsite`]).
const CALLSITE_DATA: &str = "\u{0}callsite";
/// Hidden key, on `%Error%`, of the shared `CallSite.prototype`.
const CALLSITE_PROTO: &str = "\u{0}callsiteproto";
/// Hidden key of a `captureStackTrace` target's raw capture (`true`: no
/// frames; `null` once rendered or assigned, or when there was no
/// `Error.stackTraceLimit` to capture with).
const CAPTURED: &str = "\u{0}capstack";
/// Hidden key of a `captureStackTrace` target's rendered (or assigned)
/// `stack` (`undefined` until then).
const CAPTURED_TEXT: &str = "\u{0}capstacktext";

// The slots of a `CallSite`'s data array.
const CS_FN_NAME: usize = 0;
const CS_TYPE_NAME: usize = 1;
const CS_FILE: usize = 2;
const CS_LINE: usize = 3;
const CS_COL: usize = 4;
const CS_FLAGS: usize = 5;
const CS_THIS: usize = 6;
const CS_TEXT: usize = 7;
const CS_PROMISE_INDEX: usize = 8;
const CS_EVAL_ORIGIN: usize = 9;

const CSF_CONSTRUCT: u32 = 1;
const CSF_ASYNC: u32 = 2;
const CSF_EVAL: u32 = 4;
const CSF_TOPLEVEL: u32 = 8;
const CSF_PROMISE_ALL: u32 = 16;

impl Interp {
    /// Whether a call of `callee` is a built-in's activation that stack
    /// traces show (V8 shows its built-ins' frames, but not the `Error`
    /// constructors', `Error.captureStackTrace`'s, `Reflect.apply`'s or
    /// `Reflect.construct`'s, nor `new Array`'s; `Function.prototype.call`
    /// and `apply` are left out when rendered). Anonymous built-ins (a
    /// promise's resolve functions) are recorded but never shown.
    #[inline]
    pub(crate) fn builtin_has_frame(&self, callee: NanBox) -> bool {
        let Some(h) = callee.as_handle().map(Handle::from_raw) else {
            return false;
        };
        match self.realm.native_at(h) {
            Some(id) => !matches!(
                id,
                N_ERROR_CAPTURE_STACK_TRACE
                    | super::N_REFLECT_APPLY
                    | super::N_REFLECT_CONSTRUCT
                    | super::N_BASE_ARRAY
                    | super::N_SUPPRESSED_ERROR
                    | super::N_ERROR_BASE..=super::N_EVAL_ERROR
            ),
            None => self.realm.bound_native_at(h).is_some(),
        }
    }

    /// The running realm's `%Error%` constructor.
    fn error_ctor_handle(&mut self) -> Option<Handle> {
        self.error_ctor_cached(0)
            .or_else(|| self.intrinsic_global("Error"))
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
    }

    /// `Error.stackTraceLimit` as a frame count: `None` when it is not a
    /// Number (or was deleted), in which case errors capture no stack.
    pub(crate) fn stack_trace_limit(&mut self) -> Option<usize> {
        let ctor = self.error_ctor_handle()?;
        let n = self
            .realm
            .get_property(ctor, "stackTraceLimit")?
            .as_number()?;
        Some(if n.is_nan() || n <= 0.0 {
            0
        } else if n >= 1e9 {
            usize::MAX
        } else {
            n as usize
        })
    }

    /// The `[[ErrorData]]` value of the error `err` being made: the stack it
    /// captures (`true` when there is none; `false` when
    /// `Error.stackTraceLimit` is no Number, so there is no `stack` in V8's
    /// shape). `exact`: the error is made by an `Error` constructor, whose
    /// call op noted where the innermost activation is; otherwise (an
    /// engine-thrown error) that position is the op that throws it, filled
    /// in as it unwinds.
    pub(crate) fn capture_error_stack(&mut self, err: Handle, exact: bool) -> NanBox {
        let limit = self.stack_trace_limit();
        if self.realm.vm_frames.is_empty() {
            return NanBox::boolean(limit.is_some());
        }
        match stack_trace::capture(
            &mut self.realm,
            limit.unwrap_or(0),
            None,
            (!exact).then_some(err),
        ) {
            Some(a) => NanBox::handle(a.to_raw()),
            None => {
                // (No frames to record, but the unwinding still names the
                // expression at fault in the message: `msg_hint`.)
                if !exact {
                    self.realm.vm_stack_patch = Some((err.to_raw(), self.realm.vm_frames.len(), 0));
                }
                NanBox::boolean(limit.is_some())
            }
        }
    }

    /// [`capture_error_stack`](Self::capture_error_stack) for an `Error`
    /// constructor's error: positioned at the constructing call, and below
    /// the innermost frame of `skip` (a subclass constructor) when it runs.
    pub(crate) fn capture_error_stack_ctor(&mut self, skip: Option<u32>) -> NanBox {
        let Some(limit) = self.stack_trace_limit() else {
            return NanBox::boolean(false);
        };
        if self.realm.vm_frames.is_empty() {
            return NanBox::boolean(true);
        }
        let skip = skip.filter(|&f| {
            self.realm
                .vm_frames
                .iter()
                .any(|r| r.func == f && r.flags & crate::realm::FrameRec::EVAL == 0)
        });
        match stack_trace::capture(&mut self.realm, limit, skip, None) {
            Some(a) => NanBox::handle(a.to_raw()),
            None => NanBox::boolean(true),
        }
    }

    /// An error's `stack` header: `name: message` as `Error.prototype.toString`
    /// renders it.
    fn error_stack_header(&mut self, h: Handle) -> Result<String, ExecError> {
        let name = self.read_member(h, "name")?;
        let name = if name.is_undefined() {
            String::from("Error")
        } else {
            self.realm.to_display_string(name)
        };
        let msg = self.read_member(h, "message")?;
        let msg = if msg.is_undefined() {
            String::new()
        } else {
            self.realm.to_display_string(msg)
        };
        Ok(if msg.is_empty() {
            name
        } else if name.is_empty() {
            msg
        } else {
            alloc::format!("{name}: {msg}")
        })
    }

    /// `get Error.prototype.stack` for the error `h` (it has `[[ErrorData]]`):
    /// its rendered trace — produced on the first read from the captured
    /// frames (through `Error.prepareStackTrace` when that is a function) and
    /// kept for every later read.
    pub(crate) fn error_stack_get(&mut self, h: Handle) -> Result<NanBox, ExecError> {
        if let Some(v) = self.realm.get_property(h, STACK_CACHE) {
            return Ok(v);
        }
        let raw = self
            .realm
            .get_property(h, ERROR_DATA)
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw);
        let v = self.render_stack(NanBox::handle(h.to_raw()), h, raw)?;
        if raw.is_some() {
            self.set_slot(h, STACK_CACHE, v);
            self.set_slot(h, ERROR_DATA, NanBox::boolean(true));
        }
        Ok(v)
    }

    /// The `stack` value of `err` (header source `h`) from its raw capture
    /// `raw`: `Error.prepareStackTrace(err, callSites)` when that is a
    /// function, else the V8-format text.
    fn render_stack(
        &mut self,
        err: NanBox,
        h: Handle,
        raw: Option<Handle>,
    ) -> Result<NanBox, ExecError> {
        let global = self.global_this.as_handle().map(Handle::from_raw);
        let tag = self
            .well_known_symbols
            .get("toStringTag")
            .copied()
            .map(|s| self.member_key(s));
        let mut frames = raw.map_or_else(Vec::new, |r| {
            stack_trace::frames_of(&self.realm, r, global, tag.as_deref())
        });
        if let Some(sm) = self.source_maps.as_deref_mut() {
            sm.map_frames(&mut frames);
        }
        if !self.in_prepare_stack
            && let Some(ctor) = self.error_ctor_handle()
            && let Some(prep) = self.realm.get_property(ctor, "prepareStackTrace")
            && self.is_callable_value(prep)
        {
            let mut sites = Vec::with_capacity(frames.len());
            for f in &frames {
                sites.push(self.make_callsite(f));
            }
            let arr = NanBox::handle(self.realm.new_array(sites).to_raw());
            self.in_prepare_stack = true;
            let r = self.call_with_this(prep, NanBox::handle(ctor.to_raw()), &[err, arr]);
            self.in_prepare_stack = false;
            return r;
        }
        let mut text = self.error_stack_header(h)?;
        text.push_str(&stack_trace::render(&frames));
        Ok(self.new_str(&text))
    }

    /// `Error.captureStackTrace(targetObject, constructorOpt)`: gives
    /// `targetObject` an own `stack` accessor (as V8 does) over the live
    /// activations, omitting those up to and including the innermost call of
    /// `constructorOpt` — rendered on its first read, like an error's.
    pub(crate) fn capture_stack_trace(&mut self, args: &[NanBox]) -> Result<NanBox, ExecError> {
        let target = args.first().copied().unwrap_or(NanBox::undefined());
        if !self.is_object_value(target) {
            return Err(self.type_error("Invalid argument"));
        }
        let th = Handle::from_raw(target.as_handle().unwrap_or_default());
        let skip = args
            .get(1)
            .and_then(|v| v.as_handle())
            .and_then(|f| self.realm.vm_function(Handle::from_raw(f)))
            .map(|(id, _)| id);
        // (No `Error.stackTraceLimit` Number: a `stack` reading `undefined`.)
        let limit = self.stack_trace_limit();
        // The caller of `captureStackTrace` is the innermost frame.
        let raw = limit.map(|n| {
            stack_trace::capture(&mut self.realm, n, skip, None)
                .map_or(NanBox::boolean(true), |a| NanBox::handle(a.to_raw()))
        });
        let (get, set) = self.captured_stack_accessors();
        let d = self.realm.new_object();
        self.realm.set_property(d, "get", get);
        self.realm.set_property(d, "set", set);
        self.realm
            .set_property(d, "enumerable", NanBox::boolean(false));
        self.realm
            .set_property(d, "configurable", NanBox::boolean(true));
        if !self.apply_descriptor(th, "stack", d, true)? {
            return Err(self.type_error("Cannot define property stack, object is not extensible"));
        }
        self.realm
            .set_hidden_property(th, CAPTURED, raw.unwrap_or(NanBox::null()));
        self.realm
            .set_hidden_property(th, CAPTURED_TEXT, NanBox::undefined());
        Ok(NanBox::undefined())
    }

    /// The getter and setter of every own `stack` (an error's in V8's shape,
    /// a `captureStackTrace` target's): made once, shared by every realm.
    fn captured_stack_accessors(&mut self) -> (NanBox, NanBox) {
        if let Some((g, s)) = self.stack_pair
            && let (Some(g), Some(s)) = (self.realm.persistent(g), self.realm.persistent(s))
        {
            return (g, s);
        }
        let g = NanBox::handle(self.new_named_native("", N_CAPTURED_STACK_GET).to_raw());
        let s = NanBox::handle(self.new_named_native("", N_CAPTURED_STACK_SET).to_raw());
        self.stack_pair = Some((self.realm.persist(g), self.realm.persist(s)));
        (g, s)
    }

    /// The data value `key` reads on `h` with no code run: `None` when an
    /// accessor or a proxy is on the way (`undefined` when nothing has it).
    #[cfg(feature = "host")]
    pub(crate) fn data_without_code(&self, h: Handle, key: &str) -> Option<NanBox> {
        let mut link = Some(h);
        for _ in 0..64 {
            let Some(o) = link else {
                return Some(NanBox::undefined());
            };
            if self.realm.proxy_at(o).is_some() || self.realm.is_host_exotic(o) {
                return None;
            }
            if self.realm.has_own(o, key) {
                if self.realm.accessor(o, key).is_some() {
                    return None;
                }
                return self.realm.get_property(o, key);
            }
            link = self.realm.object_proto(o);
        }
        None
    }

    /// What reading `h.stack` gives when that runs no script code (the
    /// shared own accessor over a trace kept or rendered here, with no
    /// `Error.prepareStackTrace` to call and data `name` / `message`
    /// strings to head it, or a data property); `None` when it could run
    /// some. A trace rendered here is kept, as a read keeps it.
    #[cfg(feature = "host")]
    pub(crate) fn stack_without_code(&mut self, h: Handle) -> Option<NanBox> {
        let mut link = Some(h);
        let mut found = None;
        for _ in 0..64 {
            let Some(o) = link else {
                return Some(NanBox::undefined());
            };
            if self.realm.proxy_at(o).is_some() || self.realm.is_host_exotic(o) {
                return None;
            }
            if self.realm.has_own(o, "stack") {
                match self.realm.accessor(o, "stack") {
                    Some((g, _)) => found = Some(g),
                    None => return self.realm.get_property(o, "stack"),
                }
                break;
            }
            link = self.realm.object_proto(o);
        }
        let g = Handle::from_raw(found?.as_handle()?);
        if self.realm.native_at(g) != Some(N_CAPTURED_STACK_GET) {
            return None;
        }
        let Some((holder, captured)) = self.stack_holder(h) else {
            return Some(NanBox::undefined());
        };
        let kept = if captured {
            self.realm
                .get_property(holder, CAPTURED)
                .filter(|v| v.is_null())
                .map(|_| {
                    self.realm
                        .get_property(holder, CAPTURED_TEXT)
                        .unwrap_or(NanBox::undefined())
                })
        } else {
            self.realm.get_property(holder, STACK_CACHE)
        };
        if kept.is_some() {
            return kept;
        }
        // (Rendering here must run nothing either.)
        let ctor = self.error_ctor_handle()?;
        if self.realm.accessor(ctor, "prepareStackTrace").is_some()
            || self
                .realm
                .get_property(ctor, "prepareStackTrace")
                .is_some_and(|p| self.is_callable_value(p))
        {
            return None;
        }
        for key in ["name", "message"] {
            let v = self.data_without_code(holder, key)?;
            if !v.is_undefined() && self.realm.type_of_value(v) != "string" {
                return None;
            }
        }
        if captured {
            let saved = core::mem::replace(&mut self.this_val, NanBox::handle(holder.to_raw()));
            let r = self.captured_stack_get();
            self.this_val = saved;
            r.ok()
        } else {
            self.error_stack_get(holder).ok()
        }
    }

    /// Puts `head` (a syntax error's source context) above the error `err`'s
    /// stack, as Node decorates a module's syntax error, and marks it so the
    /// report of it uncaught shows no other context.
    pub fn decorate_error_stack(&mut self, err: NanBox, head: &str) {
        let Some(h) = err
            .as_handle()
            .map(Handle::from_raw)
            .filter(|h| self.realm.has_own(*h, ERROR_DATA))
        else {
            return;
        };
        let Ok(v) = self.error_stack_get(h) else {
            return;
        };
        if self.realm.type_of_value(v) != "string" {
            return;
        }
        let text = alloc::format!("{head}{}", self.realm.to_display_string(v));
        let s = self.new_str(&text);
        self.set_slot(h, STACK_CACHE, s);
        self.set_slot(h, ERROR_DATA, NanBox::boolean(true));
        self.set_slot(h, DECORATED, NanBox::boolean(true));
    }

    /// Whether `v` is an error whose stack [`Self::decorate_error_stack`]
    /// headed with its source context.
    #[must_use]
    pub fn is_decorated_error(&self, v: NanBox) -> bool {
        v.as_handle()
            .is_some_and(|h| self.realm.has_own(Handle::from_raw(h), DECORATED))
    }

    /// The head of Node's report of the last module that failed to parse
    /// (`file:///…:line`, the line, carets under the offending text, a
    /// blank line), taken.
    #[cfg(all(feature = "module", feature = "std"))]
    pub fn take_module_syntax_context(&mut self) -> Option<String> {
        self.module_syntax_note.take()
    }

    /// Writes the hidden stack slot `key` of `h`, a frozen object's too (V8's
    /// `stack` setter ignores frozenness).
    fn set_slot(&mut self, h: Handle, key: &str, v: NanBox) {
        self.realm.force_set_property(h, key, v);
        self.realm.mark_hidden(h, key);
    }

    /// The object whose `stack` the shared accessor reads for receiver `h`
    /// (as V8's): the first of `h`'s prototype chain that an error
    /// constructor or `captureStackTrace` gave a trace (no trap runs), and
    /// whether it was `captureStackTrace`.
    fn stack_holder(&self, h: Handle) -> Option<(Handle, bool)> {
        let mut link = Some(h);
        for _ in 0..64 {
            let o = link?;
            if self.realm.proxy_at(o).is_some() {
                return None;
            }
            if self.realm.has_own(o, CAPTURED) {
                return Some((o, true));
            }
            if self.realm.has_own(o, ERROR_DATA) {
                return Some((o, false));
            }
            link = self.realm.object_proto(o);
        }
        None
    }

    /// The getter of an error's own `stack` (V8 shape, [`Self::own_stack`])
    /// or a `captureStackTrace` target's: its trace, rendered on the first
    /// read (or what was assigned to it since); `undefined` for an object
    /// with no trace on its chain.
    pub(crate) fn captured_stack_get(&mut self) -> Result<NanBox, ExecError> {
        let Some(h) = self
            .this_val
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(self.this_val))
        else {
            return Ok(NanBox::undefined());
        };
        let Some((h, captured)) = self.stack_holder(h) else {
            return Ok(NanBox::undefined());
        };
        if !captured {
            return self.error_stack_get(h);
        }
        let raw = self
            .realm
            .get_property(h, CAPTURED)
            .unwrap_or(NanBox::null());
        if raw.is_null() {
            return Ok(self
                .realm
                .get_property(h, CAPTURED_TEXT)
                .unwrap_or(NanBox::undefined()));
        }
        let raw = raw.as_handle().map(Handle::from_raw);
        let v = self.render_stack(NanBox::handle(h.to_raw()), h, raw)?;
        self.set_slot(h, CAPTURED_TEXT, v);
        self.set_slot(h, CAPTURED, NanBox::null());
        Ok(v)
    }

    /// The setter of an error's or a `captureStackTrace` target's `stack`:
    /// later reads return `v`, whatever it is (V8 keeps the accessor).
    pub(crate) fn captured_stack_set(&mut self, v: NanBox) -> NanBox {
        let Some((h, captured)) = self
            .this_val
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(self.this_val))
            .and_then(|h| self.stack_holder(h))
        else {
            return NanBox::undefined();
        };
        if captured {
            self.set_slot(h, CAPTURED_TEXT, v);
            self.set_slot(h, CAPTURED, NanBox::null());
        } else {
            self.set_slot(h, STACK_CACHE, v);
            self.set_slot(h, ERROR_DATA, NanBox::boolean(true));
        }
        NanBox::undefined()
    }

    /// Gives the new error `h` V8's own `stack` accessor (the one
    /// `captureStackTrace` installs), before any other own key. `traced`:
    /// whether `Error.stackTraceLimit` was a Number when it was made — one
    /// made without reads `undefined`, as in V8.
    pub(crate) fn install_own_stack(&mut self, h: Handle, traced: bool) {
        let (g, s) = self.captured_stack_accessors();
        self.realm.define_accessor(h, "stack", g, s);
        self.realm.mark_hidden(h, "stack");
        if !traced {
            self.realm
                .set_hidden_property(h, STACK_CACHE, NanBox::undefined());
        }
    }

    /// Gives errors V8's shape (`on`): an own `stack` accessor on each
    /// error (a native error, an `AggregateError`, an engine-thrown or a
    /// host's), rendered on its first read, and no `Error.prototype.stack`.
    /// That is Node's behaviour, which the error-stack-accessor proposal
    /// (Test262's `Error/prototype/stack` tests: no own `stack`, an
    /// inherited accessor whose setter takes only strings) contradicts: a
    /// Node host turns it on, the bare engine keeps the proposal's shape.
    pub fn set_v8_error_stack(&mut self, on: bool) {
        self.own_stack = on;
        if on {
            self.drop_proto_stack();
        }
    }

    /// Removes the running realm's `Error.prototype.stack` (V8 shape).
    pub(crate) fn drop_proto_stack(&mut self) {
        if let Some(p) = self.intrinsic_proto("Error") {
            self.realm.delete_property(p, "stack");
        }
    }

    /// The shared `CallSite.prototype` (made on first use, kept on `%Error%`).
    fn callsite_proto(&mut self) -> Handle {
        let ctor = self.error_ctor_handle();
        if let Some(p) = ctor
            .and_then(|c| self.realm.get_property(c, CALLSITE_PROTO))
            .and_then(|v| v.as_handle())
        {
            return Handle::from_raw(p);
        }
        let proto = self.realm.new_object();
        for (i, name) in CALLSITE_METHODS.iter().enumerate() {
            let f = self.new_named_native(name, N_CALLSITE_FIRST + i as u16);
            self.realm
                .set_property(proto, name, NanBox::handle(f.to_raw()));
            self.realm.mark_hidden(proto, name);
        }
        if let Some(c) = ctor {
            self.realm
                .set_hidden_property(c, CALLSITE_PROTO, NanBox::handle(proto.to_raw()));
        }
        proto
    }

    /// A V8 `CallSite` object for frame `f`.
    fn make_callsite(&mut self, f: &FrameInfo) -> NanBox {
        let proto = self.callsite_proto();
        let o = self.realm.new_object();
        self.realm.set_object_proto(o, Some(proto));
        let s = |me: &mut Self, v: Option<&str>| v.map_or(NanBox::null(), |t| me.new_str(t));
        let mut flags = 0;
        if f.is_construct {
            flags |= CSF_CONSTRUCT;
        }
        if f.is_async {
            flags |= CSF_ASYNC;
        }
        if f.is_eval {
            flags |= CSF_EVAL;
        }
        if f.is_toplevel {
            flags |= CSF_TOPLEVEL;
        }
        if f.promise_index.is_some() {
            flags |= CSF_PROMISE_ALL;
        }
        let (line, col) = f
            .line_col
            .map_or((NanBox::null(), NanBox::null()), |(l, c)| {
                (NanBox::number(f64::from(l)), NanBox::number(f64::from(c)))
            });
        let text = f.render();
        let data = alloc::vec![
            s(self, f.function_name.as_deref()),
            s(self, f.type_name.as_deref()),
            s(self, f.file.as_deref()),
            line,
            col,
            NanBox::number(f64::from(flags)),
            // (A built-in's receiver may be an engine-internal cell.)
            if f.is_native {
                NanBox::undefined()
            } else {
                f.this
            },
            s(self, Some(&text)),
            f.promise_index
                .map_or(NanBox::null(), |i| NanBox::number(f64::from(i))),
            f.eval_origin
                .as_deref()
                .map_or(NanBox::undefined(), |o| self.new_str(o)),
        ];
        let arr = self.realm.new_array(data);
        self.realm
            .set_hidden_property(o, CALLSITE_DATA, NanBox::handle(arr.to_raw()));
        NanBox::handle(o.to_raw())
    }

    /// A `CallSite.prototype` method (native id `id`) on `this`.
    pub(crate) fn callsite_method(&mut self, id: u16) -> Result<NanBox, ExecError> {
        let data = self
            .this_val
            .as_handle()
            .map(Handle::from_raw)
            .and_then(|h| self.realm.get_property(h, CALLSITE_DATA))
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|a| self.realm.array_elements(a).map(<[NanBox]>::to_vec));
        let Some(d) = data.filter(|d| d.len() > CS_EVAL_ORIGIN) else {
            return Err(self.type_error("CallSite method called on a non-CallSite"));
        };
        let flags = d[CS_FLAGS].as_number().unwrap_or(0.0) as u32;
        let b = |bit: u32| NanBox::boolean(flags & bit != 0);
        let name = CALLSITE_METHODS
            .get(usize::from(id - N_CALLSITE_FIRST))
            .copied()
            .unwrap_or("");
        Ok(match name {
            "getThis" => d[CS_THIS],
            "getTypeName" => {
                if flags & CSF_TOPLEVEL != 0 {
                    NanBox::null()
                } else {
                    d[CS_TYPE_NAME]
                }
            }
            "getFunction" => NanBox::undefined(),
            "getEvalOrigin" => d[CS_EVAL_ORIGIN],
            "getPromiseIndex" => d[CS_PROMISE_INDEX],
            "getFunctionName" | "getMethodName" => d[CS_FN_NAME],
            "getFileName" | "getScriptNameOrSourceURL" => d[CS_FILE],
            "getLineNumber" | "getEnclosingLineNumber" => d[CS_LINE],
            "getColumnNumber" | "getEnclosingColumnNumber" => d[CS_COL],
            "isToplevel" => b(CSF_TOPLEVEL),
            "isEval" => b(CSF_EVAL),
            "isConstructor" => b(CSF_CONSTRUCT),
            "isAsync" => b(CSF_ASYNC),
            "isPromiseAll" => b(CSF_PROMISE_ALL),
            "isNative" => NanBox::boolean(false),
            _ => d[CS_TEXT],
        })
    }
}

impl Interp {
    /// What an uncaught `thrown` prints as (Node's form): its `stack` when
    /// it is an object whose `stack` reads as a String, and where it was
    /// thrown — the first frame the throw left (`Realm::vm_throw_at`), else
    /// the first frame of the stack naming a script — as `(file, line,
    /// column)`, and whether that went through a source map.
    pub fn uncaught_parts(
        &mut self,
        thrown: NanBox,
    ) -> (Option<String>, Option<(String, u32, u32)>, bool) {
        // (The site first: reading `stack` may run code.)
        // (Node places a module's at the error's own first frame.)
        let (bits, func, site) = self.realm.vm_throw_at;
        let module = self
            .realm
            .vm_fn_pos
            .get(func as usize)
            .and_then(|d| d.origin.as_deref())
            .is_some_and(|o| o.kind == crate::nbvm::srcpos::OriginKind::Module);
        // (A decorated stack carries its own context.)
        let decorated = thrown
            .as_handle()
            .is_some_and(|h| self.realm.has_own(Handle::from_raw(h), DECORATED));
        let thrown_at = (bits != 0 && bits == thrown.to_bits() && !module && !decorated)
            .then(|| stack_trace::site_location(&self.realm, func, site))
            .flatten();
        let stack = thrown
            .as_handle()
            .map(Handle::from_raw)
            .filter(|_| self.is_object_value(thrown))
            .and_then(|h| self.read_member(h, "stack").ok())
            .filter(|v| self.realm.type_of_value(*v) == "string")
            .map(|v| self.realm.to_display_string(v));
        // (With source maps, the original line: the stack's first frame is
        // mapped already.)
        let mut mapped = false;
        let thrown_at = match (self.source_maps.as_deref_mut(), thrown_at) {
            (Some(sm), Some((f, l, c))) => match sm.map(&f, l, c) {
                Some(m) => {
                    mapped = true;
                    Some(m)
                }
                None => Some((f, l, c)),
            },
            (_, t) => t,
        };
        let at = thrown_at.or_else(|| {
            stack
                .as_deref()
                .filter(|_| !decorated)
                .and_then(first_script_frame)
        });
        // (A stack frame's position is mapped already: an original source
        // is a file no script lookup went through.)
        if let (Some(sm), Some(a), false) = (self.source_maps.as_deref(), &at, mapped) {
            mapped = !sm.maps.contains_key(&a.0);
        }
        (stack, at, mapped)
    }
}

/// The `(file, line, column)` of the first frame of the V8-format `stack`
/// that names a script (not a built-in's `<anonymous>`, nor Node's own
/// `node:` code).
fn first_script_frame(stack: &str) -> Option<(String, u32, u32)> {
    stack.lines().find_map(|l| {
        let l = l.trim_start().strip_prefix("at ")?;
        let loc = match l.rfind('(') {
            Some(i) if l.ends_with(')') => &l[i + 1..l.len() - 1],
            _ => l,
        };
        // (An eval frame's location ends with its eval code's position.)
        let loc = loc.rsplit(", ").next().unwrap_or(loc);
        let (rest, col) = loc.rsplit_once(':')?;
        let (file, line) = rest.rsplit_once(':')?;
        if file.is_empty() || file.starts_with("node:") || file == "<anonymous>" {
            return None;
        }
        Some((String::from(file), line.parse().ok()?, col.parse().ok()?))
    })
}

/// `--enable-source-maps`' state: the host's file reader and the maps read
/// so far, per script name.
pub(crate) struct SourceMaps {
    /// Reads a file's text (a local path).
    read: fn(&str) -> Option<String>,
    /// Per script name: its map and the location its sources resolve
    /// against (`None`: it has none).
    maps: alloc::collections::BTreeMap<
        String,
        Option<alloc::rc::Rc<(String, crate::nbvm::source_map::SourceMap)>>,
    >,
}

impl SourceMaps {
    /// The map of the script named `file` (a path or a `file://` URL) and
    /// the location its sources resolve against, read on first use.
    fn map_of(
        &mut self,
        file: &str,
    ) -> Option<alloc::rc::Rc<(String, crate::nbvm::source_map::SourceMap)>> {
        use crate::nbvm::source_map as sm;
        if let Some(m) = self.maps.get(file) {
            return m.clone();
        }
        let read = self.read;
        let load = || {
            let text = read(&sm::file_path(file))?;
            let url = sm::mapping_url(&text)?;
            let (json, base) = match sm::data_url_text(url) {
                Some(j) => (j, String::from(file)),
                None => {
                    let at = sm::resolve(file, url);
                    (read(&sm::file_path(&at))?, at)
                }
            };
            // (An index map's sections may name their maps by URL, beside it.)
            let mut fetch = |u: &str| match sm::data_url_text(u) {
                Some(j) => Some(j),
                None => read(&sm::file_path(&sm::resolve(&base, u))),
            };
            let map = sm::SourceMap::parse_with(&json, &mut fetch)?;
            Some(alloc::rc::Rc::new((base, map)))
        };
        let m = load();
        self.maps.insert(String::from(file), m.clone());
        m
    }

    /// `(file, line, col)` (1-based) mapped to its original position, when
    /// its script has a source map that covers it.
    pub(crate) fn map(&mut self, file: &str, line: u32, col: u32) -> Option<(String, u32, u32)> {
        let m = self.map_of(file)?;
        let (src, l, c) = m.1.lookup(line.checked_sub(1)?, col.checked_sub(1)?)?;
        // (Node shows an original source as a path, a module's included.)
        let src = crate::nbvm::source_map::file_path(&crate::nbvm::source_map::resolve(&m.0, src));
        Some((src, l + 1, c + 1))
    }

    /// The text a map read so far carries (`sourcesContent`) for the
    /// original source `file` (as [`Self::map`] names it).
    fn content(&self, file: &str) -> Option<String> {
        use crate::nbvm::source_map as sm;
        self.maps.values().flatten().find_map(|m| {
            m.1.sources()
                .find(|s| sm::file_path(&sm::resolve(&m.0, s)) == file)
                .and_then(|s| m.1.content_of(s))
                .map(String::from)
        })
    }

    /// Maps each script frame of `frames` to its original position.
    fn map_frames(&mut self, frames: &mut [FrameInfo]) {
        for f in frames {
            if let (Some(file), Some((l, c)), None) = (&f.file, f.line_col, &f.eval_origin)
                && let Some((file, l, c)) = self.map(file, l, c)
            {
                f.file = Some(file);
                f.line_col = Some((l, c));
                // (Node names an unnamed mapped frame `<anonymous>`.)
                if f.function_name.is_none() && !f.is_async {
                    f.function_name = Some(String::from("<anonymous>"));
                }
            }
        }
    }
}

impl Interp {
    /// The text of the original source `file` (a position
    /// [`Self::uncaught_parts`] mapped names it) that its source map
    /// carries (`sourcesContent`): what Node shows that file's line from,
    /// rather than reading it.
    #[must_use]
    pub fn source_map_content(&self, file: &str) -> Option<String> {
        self.source_maps.as_deref()?.content(file)
    }

    /// Turns on `--enable-source-maps`: stack traces (and an uncaught
    /// error's source line) show the original positions of code whose
    /// script names a source map (`//# sourceMappingURL=`, a file beside it
    /// or an inline `data:` URL), read with `read`.
    pub fn enable_source_maps(&mut self, read: fn(&str) -> Option<String>) {
        self.source_maps = Some(alloc::boxed::Box::new(SourceMaps {
            read,
            maps: alloc::collections::BTreeMap::new(),
        }));
    }
}
