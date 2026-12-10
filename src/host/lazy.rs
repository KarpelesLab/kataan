//! The CLI's host runtime with its costly parts installed on first use.
//!
//! Every `kataan run` entry gets the whole host surface (ROADMAP §4): web
//! globals, `process` / `Buffer` / `path` / ..., timers, `crypto` (with
//! `crypto.subtle`), `fetch` and the web streams, and the Node shape of
//! `process` (an EventEmitter with `stdout` / `stderr` / `exit` / ...). The
//! cheap pieces install eagerly. The ones that evaluate a JS prelude —
//! `crypto`, `fetch` and the streams, `DOMException`, and the `node:` core
//! modules behind `process` — would multiply the startup of a short script,
//! so they are *deferred*:
//!
//! - each global such a group defines starts as a configurable accessor on a
//!   *trigger object* spliced into the global object's prototype chain (an
//!   accessor on the global object itself would cost more to define than the
//!   rest of the install); reading or assigning any of them installs the
//!   group (which defines the real globals and drops its accessors) and then
//!   performs the read or the assignment;
//! - `process`'s Node half sits behind a `Proxy` spliced into `process`'s
//!   prototype chain: the first lookup that misses `process`'s own eager
//!   properties (`process.on`, `process.stdout`, `process.exitCode = 1`, ...)
//!   installs it. `process.argv` / `env` / `platform` / ... never do.
//!
//! What a script observes differs from an eager install only before first
//! use, in reflection (`Object.getOwnPropertyNames(globalThis)` does not list
//! the deferred names; `"fetch" in globalThis` is true), in the global
//! object's prototype chain (one extra ordinary object). (Timer handles are
//! Node's `Timeout` / `Immediate` objects from the first call, whatever is
//! installed: `super::timers` makes them, evaluating their small classes
//! on the first timer.)

use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp};

/// The globals of each deferred group, in [`Group`] order. A test checks the
/// lists against what the installers define.
pub const DEFERRED_GLOBALS: [&[&str]; 7] = [
    &["Crypto", "crypto", "SubtleCrypto", "CryptoKey"],
    &[
        "Blob",
        "ByteLengthQueuingStrategy",
        "CompressionStream",
        "CountQueuingStrategy",
        "DecompressionStream",
        "File",
        "FormData",
        "Headers",
        "ReadableByteStreamController",
        "ReadableStream",
        "ReadableStreamBYOBReader",
        "ReadableStreamBYOBRequest",
        "ReadableStreamDefaultController",
        "ReadableStreamDefaultReader",
        "Request",
        "Response",
        "TextDecoderStream",
        "TextEncoderStream",
        "TransformStream",
        "TransformStreamDefaultController",
        "WritableStream",
        "WritableStreamDefaultController",
        "WritableStreamDefaultWriter",
        "fetch",
    ],
    // (`Group::Process` defines no globals.)
    &[],
    &["DOMException"],
    &["AbortSignal", "AbortController"],
    &[
        "BroadcastChannel",
        "CustomEvent",
        "Event",
        "EventTarget",
        "MessageChannel",
        "MessageEvent",
        "MessagePort",
        "Navigator",
        "WebSocket",
        "navigator",
    ],
    &[
        "Performance",
        "PerformanceEntry",
        "PerformanceMark",
        "PerformanceMeasure",
        "PerformanceObserver",
        "PerformanceObserverEntryList",
        "PerformanceResourceTiming",
    ],
];

/// A deferred group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Group {
    /// `crypto` and WebCrypto.
    Crypto = 0,
    /// The WHATWG streams, and `fetch` with its body types.
    Fetch = 1,
    /// The `node:` core modules and the EventEmitter / stdio side of
    /// `process`.
    Process = 2,
    /// `DOMException` (a class whose prelude costs as much as the rest of the
    /// eager web globals).
    Dom = 3,
    /// `AbortController` / `AbortSignal`.
    Abort = 4,
    /// `EventTarget` / `Event` / `MessageEvent` and `MessageChannel` /
    /// `MessagePort` / `BroadcastChannel`.
    Messaging = 5,
    /// The performance timeline's classes (`Performance`, `PerformanceEntry`,
    /// `PerformanceObserver`, ...): `node:perf_hooks`'s, which defines them
    /// as it loads.
    Perf = 6,
}

const GROUPS: [Group; 7] = [
    Group::Crypto,
    Group::Fetch,
    Group::Process,
    Group::Dom,
    Group::Abort,
    Group::Messaging,
    Group::Perf,
];

/// A global trigger: its group, name and getter (a persistent slot).
type Trigger = (Group, &'static str, u32);

/// Which deferred groups have been installed (shared with the trigger
/// closures).
#[derive(Clone, Debug, Default)]
pub struct Deferred {
    loaded: Rc<[Cell<bool>; 7]>,
    /// Each global trigger: its group, name and getter (a persistent slot),
    /// so installing a group removes only accessors that are still ours.
    triggers: Rc<RefCell<Vec<Trigger>>>,
    /// The trigger object (a persistent slot).
    holder: Rc<Cell<Option<u32>>>,
    /// The core modules' registry (a persistent slot), once the deferred
    /// `process` group installed them: what [`Group::Perf`] loads
    /// `node:perf_hooks` from.
    #[cfg_attr(not(feature = "module"), allow(dead_code))]
    lib: Rc<Cell<Option<u32>>>,
}

impl Deferred {
    /// Whether `group` is installed (or was never deferred).
    #[must_use]
    pub fn is_loaded(&self, group: Group) -> bool {
        self.loaded[group as usize].get()
    }
}

/// Installs the full host runtime on `interp` with the costly groups
/// deferred (see the module docs): the `crypto` and `fetch` groups always,
/// and the `process` group when `defer_process` (a caller that installs the
/// CommonJS loader needs the core modules at once, and passes `false`). The
/// triggers are host functions and a `Proxy` built from Rust: no JS runs.
pub fn install(interp: &mut Interp, defer_process: bool) -> Deferred {
    let deferred = Deferred::default();
    let defer_process = defer_process && cfg!(feature = "module");
    for g in GROUPS {
        let on = match g {
            Group::Crypto => cfg!(feature = "crypto"),
            Group::Fetch => true,
            Group::Process => defer_process,
            Group::Dom | Group::Abort | Group::Messaging => true,
            Group::Perf => cfg!(feature = "module"),
        };
        deferred.loaded[g as usize].set(!on);
    }
    let Some(global) = interp.global_object() else {
        return deferred;
    };
    // The trigger object: between the global object and its prototype.
    let holder = interp.realm_mut().new_object();
    let proto = interp.realm().object_proto(global);
    interp.realm_mut().set_object_proto(holder, proto);
    interp.realm_mut().set_object_proto(global, Some(holder));
    let slot = interp.persist(NanBox::handle(holder.to_raw()));
    deferred.holder.set(Some(slot));
    // The `DOMException` trigger goes in first: the web installer then finds
    // the name taken and leaves it to the trigger.
    define_triggers(interp, holder, &deferred, Group::Dom);
    super::web::install(interp);
    super::node::install(interp);
    super::timers::install_without_abort(interp);
    // Timers hand out Node's `Timeout` / `Immediate` objects from the first
    // call (their classes evaluate then, not now).
    super::timers::enable_node_handles();
    define_triggers(interp, holder, &deferred, Group::Abort);
    define_triggers(interp, holder, &deferred, Group::Messaging);
    super::messaging::install_clone_hooks(interp);
    define_triggers(interp, holder, &deferred, Group::Crypto);
    define_triggers(interp, holder, &deferred, Group::Fetch);
    define_triggers(interp, holder, &deferred, Group::Perf);
    if defer_process {
        defer_node_process(interp, &deferred);
        // A promise rejection nobody handles must reach `process`'s
        // `unhandledRejection` handling (and its default: print, exit 1)
        // even when the script never touched `process`: a stand-in handler
        // installs the Node half, which replaces it, and forwards the event.
        let st = deferred.clone();
        let me: Rc<Cell<Option<u32>>> = Rc::default();
        let me2 = me.clone();
        let hook = interp.register_fn("onRejections", 1, move |cx, _this, args| {
            // (`args` are forwarded afterwards.)
            cx.holding(args, |cx| load_group(cx, &st, Group::Process))?;
            // The Node half's own handler, now in place (unless this build
            // has none: then the stand-in is still there).
            let me = me2.get().map(|slot| cx.persistent(slot));
            let real = super::timers::rejection_hook(cx)
                .filter(|f| cx.is_callable(*f) && f.as_handle() != me.and_then(NanBox::as_handle));
            match real {
                Some(f) => {
                    let u = cx.undefined();
                    cx.call(f, u, args)
                }
                None => Ok(NanBox::undefined()),
            }
        });
        me.set(Some(interp.persist(hook)));
        interp.with_ctx(|cx| super::timers::set_rejection_hook(cx, hook));
    }
    deferred
}

/// Loads `node:perf_hooks` (which defines the [`Group::Perf`] globals) when
/// the core modules were installed eagerly (by the CommonJS loader): the way
/// a script would, through `process.getBuiltinModule` where there is one,
/// else the loader's builtin table.
#[cfg(feature = "module")]
const PERF_LOADER: &str = r#"
(function () {
  var g = globalThis;
  var p = g.process;
  if (p && typeof p.getBuiltinModule === 'function') {
    try { if (p.getBuiltinModule('perf_hooks')) return; } catch (e) { /* the loader's turn */ }
  }
  var cjs = typeof __kataan_cjs === 'object' ? __kataan_cjs : undefined;
  if (cjs && typeof cjs.builtin === 'function') cjs.builtin('perf_hooks');
})();
"#;

/// Defines the accessor triggers of `group`'s globals on the trigger object
/// `holder` (none if the group is not deferred).
/// Whether this build's installers define the deferred global `name`
/// (`fetch` and the compression streams are features of their own).
fn built(name: &str) -> bool {
    match name {
        "Blob" | "File" | "FormData" | "Headers" | "Request" | "Response" | "fetch" => {
            cfg!(feature = "fetch")
        }
        "CompressionStream" | "DecompressionStream" => cfg!(feature = "compression"),
        n if n.starts_with("Performance") => cfg!(feature = "module"),
        _ => true,
    }
}

fn define_triggers(interp: &mut Interp, holder: Handle, deferred: &Deferred, group: Group) {
    if deferred.is_loaded(group) {
        return;
    }
    for &name in DEFERRED_GLOBALS[group as usize] {
        if !built(name) {
            continue;
        }
        let st = deferred.clone();
        let get = interp.register_fn(name, 0, move |cx, _this, _args| {
            load_group(cx, &st, group)?;
            let g = cx.global();
            cx.get(g, name)
        });
        let st = deferred.clone();
        let set = interp.register_fn(name, 1, move |cx, _this, args| {
            let v = args.first().copied().unwrap_or(NanBox::undefined());
            cx.holding(&[v], |cx| load_group(cx, &st, group))?;
            let g = cx.global();
            cx.set_property(g, name, v)?;
            Ok(NanBox::undefined())
        });
        interp
            .realm_mut()
            .define_fresh_accessor(holder, name, (get, set), false);
        let slot = interp.persist(get);
        deferred.triggers.borrow_mut().push((group, name, slot));
    }
}

/// Splices a `Proxy` between `process` and its prototype whose `get` / `set`
/// / `has` traps restore the prototype, install the `process` group, and
/// redo the operation on `process`.
fn defer_node_process(interp: &mut Interp, deferred: &Deferred) {
    let setup = interp.with_ctx(|cx| -> Result<(), NanBox> {
        let g = cx.global();
        let proc = cx.get(g, "process")?;
        let reflect = cx.get(g, "Reflect")?;
        let proxy_ctor = cx.get(g, "Proxy")?;
        let Some(ph) = proc.as_handle().map(Handle::from_raw) else {
            return Ok(());
        };
        let interp = cx.interp_mut();
        let base = interp.realm().object_proto(ph);
        let target = interp.realm_mut().new_object();
        interp.realm_mut().set_object_proto(target, base);
        let base = base.map_or(NanBox::null(), |b| NanBox::handle(b.to_raw()));
        let target = NanBox::handle(target.to_raw());
        let proc_slot = cx.persist(proc);
        let base_slot = cx.persist(base);
        let handler = cx.new_object();
        for (trap, arity) in [("get", 3usize), ("set", 4), ("has", 2)] {
            let op = cx.get(reflect, trap)?;
            let op_slot = cx.persist(op);
            let st = deferred.clone();
            let f = cx.register_fn(trap, arity as u32, move |cx, _this, args| {
                let proc = cx.persistent(proc_slot);
                if let Some(ph) = proc.as_handle().map(Handle::from_raw) {
                    let base = cx.persistent(base_slot).as_handle().map(Handle::from_raw);
                    cx.interp_mut().realm_mut().set_object_proto(ph, base);
                }
                // (`args` are forwarded afterwards — the target among them,
                // which the proxy's invariant checks read once the trap
                // returns, though the proxy is off `process`'s chain now.)
                cx.holding(args, |cx| load_group(cx, &st, Group::Process))?;
                let proc = cx.persistent(proc_slot);
                // Reflect.<trap>(process, key, ...rest), with the receiver
                // (`get` / `set`) left as it came.
                let mut call: Vec<NanBox> = args.iter().copied().take(arity).collect();
                call.resize(arity, NanBox::undefined());
                call[0] = proc;
                let op = cx.persistent(op_slot);
                let u = cx.undefined();
                cx.call(op, u, &call)
            });
            cx.set(handler, trap, f);
        }
        let proxy = cx.construct(proxy_ctor, &[target, handler])?;
        if let Some(px) = proxy.as_handle().map(Handle::from_raw) {
            cx.interp_mut().realm_mut().set_object_proto(ph, Some(px));
        }
        Ok(())
    });
    setup.expect("the deferred `process` trigger installs");
}

/// Installs `group` now, if it is not yet: removes its triggers, then runs
/// its installer.
///
/// The installer's preludes may collect garbage (`super::support::run_prelude`):
/// a caller holds nothing across this but persistent handles and what it
/// roots (`Ctx::holding`).
///
/// # Errors
/// A throw while installing (a bug in a bundled module).
pub fn load_group(cx: &mut Ctx<'_>, state: &Deferred, group: Group) -> Result<(), NanBox> {
    let slot = &state.loaded[group as usize];
    if slot.replace(true) {
        return Ok(());
    }
    // Remove the group's triggers — those still in place (a script may have
    // redefined a name on the trigger object by now).
    let g = match state.holder.get() {
        Some(slot) => cx.persistent(slot),
        None => cx.global(),
    };
    let mine: Vec<(&str, u32)> = {
        let mut t = state.triggers.borrow_mut();
        let (mine, rest) = t.drain(..).partition(|(tg, ..)| *tg == group);
        *t = rest;
        mine.into_iter().map(|(_, n, slot)| (n, slot)).collect()
    };
    for (name, slot) in mine {
        let ours = cx.persistent(slot);
        cx.release_persistent(slot);
        let still = g.as_handle().map(Handle::from_raw).is_some_and(|gh| {
            cx.interp_mut()
                .realm()
                .accessor(gh, name)
                .is_some_and(|(get, _)| get.as_handle() == ours.as_handle())
        });
        if still {
            cx.delete(g, name);
        }
    }
    // Their installers construct `DOMException`s (and `fetch` wires
    // `AbortSignal`s).
    if matches!(group, Group::Crypto | Group::Fetch | Group::Messaging) {
        load_group(cx, state, Group::Dom)?;
    }
    if group == Group::Fetch {
        load_group(cx, state, Group::Abort)?;
    }
    // `node:perf_hooks` comes with the core modules (and makes `Performance`
    // an `EventTarget`).
    #[cfg(feature = "module")]
    if group == Group::Perf {
        load_group(cx, state, Group::Process)?;
        load_group(cx, state, Group::Messaging)?;
        match state.lib.get() {
            // (The registry's `perf_hooks` getter loads it.)
            Some(slot) => {
                let lib = cx.persistent(slot);
                cx.get(lib, "perf_hooks")?;
            }
            None => {
                let _ = super::support::run_prelude(cx.interp_mut(), "perf", PERF_LOADER, &[]);
            }
        }
        return Ok(());
    }
    let interp = cx.interp_mut();
    match group {
        #[cfg(feature = "crypto")]
        Group::Crypto => super::subtle::install(interp),
        #[cfg(feature = "fetch")]
        Group::Fetch => super::fetch::install(interp),
        #[cfg(not(feature = "fetch"))]
        Group::Fetch => {
            let _ = super::streams::install(interp);
        }
        #[cfg(feature = "module")]
        Group::Process => {
            let lib = super::nodelib::install(interp);
            state.lib.set(Some(interp.persist(lib)));
        }
        Group::Dom => super::support::install_dom_exception(interp),
        Group::Abort => super::timers::install_abort(interp),
        Group::Messaging => super::messaging::install(interp),
        #[allow(unreachable_patterns)]
        _ => {}
    }
    Ok(())
}
