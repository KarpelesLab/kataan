//! The native half of `node:vm` (`js/vm.js`): compiling Scripts with the
//! Script goal symbol, contextifying objects, and running a Script in the
//! main realm or in a context, under a timeout watchdog. The engine side
//! (contexts as realms whose global object is the sandbox) is
//! `crate::nbexec::vm_context`.

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A compiled Script: its (leaked, as every script's: closures outlive the
/// run) program, and the text it was parsed from, which the context head
/// of an error it throws quotes.
struct Compiled {
    program: &'static crate::ast::Program,
    /// Where the text sits in the source the user gave.
    layout: Layout,
}

/// How a compiled text is laid out: a wrapper head on its first line
/// (`vm.compileFunction`'s), then the padding that places the code at its
/// line and column offsets, then the code.
#[derive(Clone)]
struct Layout {
    text: Rc<str>,
    /// The length of the wrapper head the first line starts with.
    head_len: usize,
    /// The column offset applied to the code's first line (by padding it).
    column_offset: usize,
    /// The line the code's first line is on.
    first_line: u32,
}

std::thread_local! {
    /// The Scripts compiled so far, by id (what `compile` returns).
    static SCRIPTS: RefCell<Vec<Compiled>> = const { RefCell::new(Vec::new()) };
    /// The id of the Script compiled from a text, so that compiling the
    /// same code again (`vm.runInThisContext` in a loop) reuses it.
    static BY_TEXT: RefCell<HashMap<Rc<str>, usize>> = RefCell::new(HashMap::new());
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn int_arg(args: &[NanBox], i: usize) -> i64 {
    arg(args, i)
        .as_number()
        .filter(|n| n.is_finite())
        .map_or(0, |n| n as i64)
}

fn opt_str_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    let v = arg(args, i);
    if v.is_undefined() {
        Ok(String::new())
    } else {
        cx.to_string(v)
    }
}

/// `compile(code, filename, lineOffset, columnOffset, _, wrapHead,
/// wrapTail)`: the id of the compiled Script, or the
/// `SyntaxError` (its stack headed with where it is, as Node's) the code
/// fails with. `wrapHead`/`wrapTail` (`vm.compileFunction`'s) enclose the
/// code; the head is on the first line, before the code's padding.
fn compile(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let code = cx.to_string(arg(args, 0))?;
    let file = cx.to_string(arg(args, 1))?;
    let wrap_head = opt_str_arg(cx, args, 5)?;
    let wrap_tail = opt_str_arg(cx, args, 6)?;
    // V8 places the code `lineOffset` lines and (on its first line)
    // `columnOffset` columns in: the text is padded so, which the recorded
    // positions then count. (A negative offset is subtracted when shown.)
    let lines = usize::try_from(int_arg(args, 2).clamp(0, 1 << 20)).unwrap_or(0);
    let cols = usize::try_from(int_arg(args, 3).clamp(0, 1 << 20)).unwrap_or(0);
    let mut text =
        String::with_capacity(wrap_head.len() + code.len() + lines + cols + wrap_tail.len());
    text.push_str(&wrap_head);
    text.extend(core::iter::repeat_n('\n', lines));
    text.extend(core::iter::repeat_n(' ', cols));
    text.push_str(&code);
    text.push_str(&wrap_tail);
    let text: Rc<str> = Rc::from(text);
    if let Some(id) = BY_TEXT.with(|m| m.borrow().get(&text).copied()) {
        return Ok(NanBox::number(id as f64));
    }
    match crate::nbexec::Interp::vm_parse_script(&text, &file, wrap_head.len(), wrap_tail.len()) {
        Ok(program) => {
            let program: &'static crate::ast::Program = Box::leak(Box::new(program));
            let layout = Layout {
                text: text.clone(),
                head_len: wrap_head.len(),
                column_offset: cols,
                first_line: lines as u32 + 1,
            };
            let id = SCRIPTS.with(|s| {
                let mut s = s.borrow_mut();
                s.push(Compiled { program, layout });
                s.len() - 1
            });
            BY_TEXT.with(|m| m.borrow_mut().insert(text, id));
            Ok(NanBox::number(id as f64))
        }
        Err(e) => {
            let g = cx.global();
            let ctor = cx.get(g, "SyntaxError")?;
            let m = cx.string(&e.message);
            let err = cx.construct(ctor, &[m]).unwrap_or(m);
            // (Whatever `displayErrors` says: Node heads a compile error so.)
            cx.interp_mut().decorate_error_stack(err, &e.head);
            Err(err)
        }
    }
}

/// `contextify(object, strings, afterEvaluate)`: makes `object` a context's
/// global object and returns the global object its realm was built with
/// (the built-ins' holder), or `undefined` for an object that already is
/// one. For `null`, a new context keeping its own ordinary global object,
/// which it returns (`vm.constants.DONT_CONTEXTIFY`). `afterEvaluate`: the
/// context's `microtaskMode` is `'afterEvaluate'` (kept by its realm, so
/// that no table outside it keeps the context alive).
fn contextify(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let obj = arg(args, 0);
    let strings = cx.to_boolean(arg(args, 1));
    let own_jobs = cx.to_boolean(arg(args, 2));
    if obj.is_null() {
        let g = cx.interp_mut().vm_new_context(strings, own_jobs);
        return Ok(NanBox::handle(g.to_raw()));
    }
    let Some(h) = obj
        .as_handle()
        .map(Handle::from_raw)
        .filter(|_| cx.is_object(obj))
    else {
        return Err(cx.type_error("contextify: not an object"));
    };
    if cx.interp_mut().vm_context_realm(h).is_some() {
        return Ok(NanBox::undefined());
    }
    Ok(cx.interp_mut().vm_contextify(h, strings, own_jobs))
}

/// `setGlobalProxy(context, proxy)`: the context's global `this` value and
/// `globalThis`, in front of its contextified object.
fn set_global_proxy(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let (obj, proxy) = (arg(args, 0), arg(args, 1));
    if let Some(h) = obj.as_handle().map(Handle::from_raw)
        && cx.is_object(obj)
        && cx.is_object(proxy)
    {
        cx.interp_mut().vm_set_global_proxy(h, proxy);
    }
    Ok(NanBox::undefined())
}

/// `isContext(object)`.
fn is_context(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let obj = arg(args, 0);
    let yes = obj
        .as_handle()
        .map(Handle::from_raw)
        .filter(|_| cx.is_object(obj))
        .and_then(|h| cx.interp_mut().vm_context_realm(h))
        .is_some();
    Ok(NanBox::boolean(yes))
}

/// A watchdog that trips the realm's interrupt flag once `ms` pass (or
/// once the flag it stands in for trips: a worker's `terminate()`).
struct Watchdog {
    done: Arc<(Mutex<bool>, Condvar)>,
    flag: crate::interrupt::Interrupt,
    outer: Option<crate::interrupt::Interrupt>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn start(cx: &mut Ctx<'_>, ms: u64) -> Self {
        let flag = crate::interrupt::Interrupt::new();
        let realm = cx.interp_mut().realm_mut();
        let outer = realm.interrupt.replace(flag.clone());
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let (d, f, o) = (done.clone(), flag.clone(), outer.clone());
        let thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(ms);
            let (lock, cvar) = &*d;
            let Ok(mut finished) = lock.lock() else {
                return;
            };
            loop {
                if *finished {
                    return;
                }
                let now = Instant::now();
                if now >= deadline
                    || o.as_ref()
                        .is_some_and(crate::interrupt::Interrupt::is_tripped)
                {
                    f.trip();
                    return;
                }
                // (Wakes at least every 10ms to look at the outer flag.)
                let wait = (deadline - now).min(Duration::from_millis(10));
                match cvar.wait_timeout(finished, wait) {
                    Ok((g, _)) => finished = g,
                    Err(_) => return,
                }
            }
        });
        Self {
            done,
            flag,
            outer,
            thread: Some(thread),
        }
    }

    /// Stops the watchdog and restores the realm's own flag; whether the
    /// deadline (not the outer flag) is what tripped.
    fn stop(mut self, cx: &mut Ctx<'_>) -> bool {
        {
            let (lock, cvar) = &*self.done;
            if let Ok(mut finished) = lock.lock() {
                *finished = true;
            }
            cvar.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let outer_tripped = self
            .outer
            .as_ref()
            .is_some_and(crate::interrupt::Interrupt::is_tripped);
        cx.interp_mut().realm_mut().interrupt = self.outer.take();
        self.flag.is_tripped() && !outer_tripped
    }
}

/// The context head (`file:line`, the line, a caret, a blank line) of an
/// error a Script threw at `(line, col)` of its text.
fn throw_head(l: &Layout, file: &str, line: u32, shown: u32, col: u32) -> String {
    let Some(src) = l
        .text
        .split('\n')
        .nth(line.saturating_sub(1) as usize)
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
    else {
        return String::new();
    };
    // (The first line's wrapper head and padding are not the code's.)
    let mut skip = 0;
    if line == 1 {
        skip += l.head_len;
    }
    if line == l.first_line {
        skip += l.column_offset;
    }
    let (src, col) = match (src.get(skip..), src.get(..skip)) {
        (Some(rest), Some(cut)) if skip > 0 => {
            let units = cut.encode_utf16().count();
            (rest, (col as usize).saturating_sub(units) as u32)
        }
        _ => (src, col),
    };
    let pad: String = src
        .encode_utf16()
        .take(col.saturating_sub(1) as usize)
        .map(|u| if u == u16::from(b'\t') { '\t' } else { ' ' })
        .collect();
    alloc::format!("{file}:{shown}\n{src}\n{pad}^\n\n")
}

/// `run(id, context, filename, lineSub, timeout, displayErrors,
/// afterEvaluate)`: runs Script `id` in `context` (a contextified object)
/// or, when it is `null`, in the main realm, its promise jobs right after
/// it when `afterEvaluate` or the context was made so. (It holds no heap value
/// across the run, which may collect.)
fn run(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = usize::try_from(int_arg(args, 0)).unwrap_or(usize::MAX);
    let Some((program, layout)) =
        SCRIPTS.with(|s| s.borrow().get(id).map(|c| (c.program, c.layout.clone())))
    else {
        return Err(cx.type_error("vm: not a compiled script"));
    };
    let ctx = arg(args, 1);
    let realm = match ctx.as_handle().map(Handle::from_raw) {
        Some(h) if cx.is_object(ctx) => match cx.interp_mut().vm_context_realm(h) {
            Some(r) => Some(r),
            None => return Err(cx.type_error("vm: not a context")),
        },
        _ => None,
    };
    let file = cx.to_string(arg(args, 2))?;
    let line_sub = u32::try_from(int_arg(args, 3).clamp(0, i64::from(u32::MAX))).unwrap_or(0);
    let timeout = arg(args, 4)
        .as_number()
        .filter(|n| *n > 0.0 && n.is_finite());
    let display_errors = cx.to_boolean(arg(args, 5));
    let after_evaluate = cx.to_boolean(arg(args, 6))
        || realm.is_some_and(|r| cx.interp_mut().vm_context_own_jobs(r));
    let dog = timeout.map(|ms| Watchdog::start(cx, ms.ceil() as u64));
    // (Under the watchdog, as its jobs are in Node's: they belong to the
    // evaluation.)
    let interp = cx.interp_mut();
    let r = if after_evaluate {
        interp.vm_run_script_own_jobs(program, &file, line_sub, realm)
    } else {
        interp.vm_run_script(program, &file, line_sub, realm)
    };
    let timed_out = dog.is_some_and(|d| d.stop(cx));
    match r {
        Ok(v) => Ok(v),
        Err(ExecError::Interrupted) if timed_out => {
            let ms = timeout.unwrap_or(0.0);
            let e = cx.error(&alloc::format!("Script execution timed out after {ms}ms"));
            let code = cx.string("ERR_SCRIPT_EXECUTION_TIMEOUT");
            cx.set(e, "code", code);
            Err(e)
        }
        Err(ExecError::Throw(v)) => {
            if display_errors {
                let interp = cx.interp_mut();
                if !interp.is_decorated_error(v) {
                    let (_, at, _) = interp.uncaught_parts(v);
                    if let Some((f, line, col)) = at.filter(|a| a.0 == file) {
                        let head = throw_head(&layout, &f, line + line_sub, line, col);
                        if !head.is_empty() {
                            interp.decorate_error_stack(v, &head);
                        }
                    }
                }
            }
            Err(v)
        }
        Err(e) => Err(cx.interp_mut().exec_error_value(e)),
    }
}

type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;

/// Installs the primitives as the `vm` object of the module registry's
/// host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    let prims: [(&str, Prim); 5] = [
        ("compile", compile),
        ("contextify", contextify),
        ("isContext", is_context),
        ("run", run),
        ("setGlobalProxy", set_global_proxy),
    ];
    let obj = cx.new_object();
    for (name, f) in prims {
        let v = cx.register_fn(name, 0, move |cx, _t, args| f(cx, args));
        cx.set(obj, name, v);
    }
    cx.set(NanBox::handle(h.to_raw()), "vm", obj);
}
