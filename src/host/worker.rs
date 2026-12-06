//! `node:worker_threads` (ROADMAP §4.5): a `Worker` runs a file in a
//! separate [`Interp`] on an OS thread of its own, with the full host
//! runtime (the same set-up as `kataan run`), and the two sides exchange
//! messages.
//!
//! Like the Test262 `$262.agent` threads (`src/nbexec/agent.rs`), a worker
//! shares no heap with its parent: an interpreter holds `Rc`s and never
//! crosses threads. What crosses is a message's **wire form** — a string the
//! JavaScript side (`js/worker_threads.js`) builds by structured-cloning a
//! value (primitives, plain objects and arrays, `Date`, `RegExp`, `Map`,
//! `Set`, `ArrayBuffer` / typed arrays, errors, shared and cyclic
//! references) — and each side delivers it on its own event loop through an
//! event source ([`super::timers::open_source`]).
//!
//! - The parent's source for a worker stays ref'd (keeps the parent alive)
//!   until the worker exits, unless `worker.unref()`.
//! - The worker's `parentPort` source is ref'd only while the port has
//!   `message` listeners (as in Node, an idle worker exits).
//! - `worker.terminate()` trips the worker interpreter's
//!   [`Interrupt`](crate::interrupt::Interrupt) (so even a busy loop stops at
//!   its next back-edge) and wakes its loop; `process.exit()` inside a worker
//!   ends that worker only, the same way.
//!
//! **No sandbox**: a worker has the same unrestricted `fs` / `child_process`
//! as its parent.

use crate::heap::Handle;
use crate::interrupt::Interrupt;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError, Interp};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};

/// Native stack for a worker thread (as for a `$262.agent` worker: a full
/// interpreter recurses per AST node while compiling).
const WORKER_STACK_BYTES: usize = 64 * 1024 * 1024;

/// What the parent sends a worker.
enum ToWorker {
    Msg(String),
    Terminate,
}

/// What a worker sends its parent.
enum ToParent {
    Online,
    Msg(String),
    /// The worker's uncaught error (wire form).
    Error(String),
    Exit(i32),
}

/// This thread's view of itself when it is a worker.
struct WorkerSide {
    thread_id: u64,
    data: Option<String>,
    env: Option<Vec<(String, String)>>,
    to_parent: super::timers::LoopSender,
    /// The `parentPort` source, once open.
    port: Option<u64>,
    /// `process.exit(code)` was called.
    exit: Option<i32>,
    interrupt: Interrupt,
}

/// A running worker, seen from its parent.
struct ParentSide {
    tx: Sender<ToWorker>,
    interrupt: Interrupt,
}

std::thread_local! {
    static SELF: RefCell<Option<WorkerSide>> = const { RefCell::new(None) };
    /// The workers this thread started, by source id.
    static CHILDREN: RefCell<HashMap<u64, ParentSide>> = RefCell::new(HashMap::new());
    /// `(onPortMessage, encode)` registered by the JS side (persistent
    /// handles of this thread's interpreter).
    static CODEC: RefCell<Option<(u32, u32)>> = const { RefCell::new(None) };
}

/// `threadId`s: 0 is the main thread.
static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn pairs(cx: &mut Ctx<'_>, list: NanBox) -> Result<Option<Vec<(String, String)>>, NanBox> {
    if !cx.is_array(list) {
        return Ok(None);
    }
    let mut out = Vec::new();
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let p = cx.array_get(list, i);
        let k = cx.array_get(p, 0);
        let v = cx.array_get(p, 1);
        out.push((cx.to_string(k)?, cx.to_string(v)?));
    }
    Ok(Some(out))
}

/// `workerInfo()` — `{ isMain, threadId, data?, env? }` for this thread
/// (`data` / `env` are handed out once).
fn worker_info(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let info = SELF.with(|s| {
        s.borrow_mut()
            .as_mut()
            .map(|w| (w.thread_id, w.data.take(), w.env.take()))
    });
    let o = cx.new_object();
    let Some((id, data, env)) = info else {
        cx.set(o, "isMain", NanBox::boolean(true));
        cx.set(o, "threadId", NanBox::number(0.0));
        return Ok(o);
    };
    cx.set(o, "isMain", NanBox::boolean(false));
    cx.set(o, "threadId", NanBox::number(id as f64));
    if let Some(d) = data {
        let d = cx.string(&d);
        cx.set(o, "data", d);
    }
    if let Some(env) = env {
        let mut items = Vec::with_capacity(env.len());
        for (k, v) in env {
            let (k, v) = (cx.string(&k), cx.string(&v));
            items.push(cx.new_array(alloc::vec![k, v]));
        }
        let list = cx.new_array(items);
        cx.set(o, "env", list);
    }
    Ok(o)
}

/// `workerStart(path, wire, argv, envPairs, onEvent)` — starts a worker and
/// returns `{ id, threadId }`. `onEvent` runs on this thread as
/// `("online")`, `("message", wire)`, `("error", wire)`, `("exit", code)`.
fn worker_start(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let path = cx.to_string(arg(args, 0))?;
    let data = cx.to_string(arg(args, 1))?;
    let list = arg(args, 2);
    let mut argv = Vec::new();
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        argv.push(cx.to_string(v)?);
    }
    let env = pairs(cx, arg(args, 3))?;
    let on_event = arg(args, 4);
    if !cx.is_callable(on_event) {
        return Err(cx.type_error("workerStart: onEvent must be a function"));
    }
    let cb = cx.persist(on_event);
    let to_parent = super::timers::open_source(move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(ev) = b.downcast::<ToParent>() else {
                return Ok(());
            };
            let f = cx.persistent(cb);
            let call_args = match *ev {
                ToParent::Online => alloc::vec![cx.string("online")],
                ToParent::Msg(w) => alloc::vec![cx.string("message"), cx.string(&w)],
                ToParent::Error(w) => alloc::vec![cx.string("error"), cx.string(&w)],
                ToParent::Exit(code) => {
                    alloc::vec![cx.string("exit"), NanBox::number(f64::from(code))]
                }
            };
            cx.call(f, NanBox::undefined(), &call_args).map(|_| ())
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(())
        }
    });
    let id = to_parent.id();
    let thread_id = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    let interrupt = Interrupt::new();
    let side = WorkerSide {
        thread_id,
        data: Some(data),
        env,
        to_parent,
        port: None,
        exit: None,
        interrupt: interrupt.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name(alloc::format!("kataan-worker-{thread_id}"))
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || worker_main(path, argv, side, rx));
    if spawned.is_err() {
        super::timers::close_source(id);
        let e = cx.error("cannot start a worker thread");
        let c = cx.string("ERR_WORKER_INIT_FAILED");
        cx.set(e, "code", c);
        return Err(e);
    }
    CHILDREN.with(|m| m.borrow_mut().insert(id, ParentSide { tx, interrupt }));
    let res = cx.new_object();
    cx.set(res, "id", NanBox::number(id as f64));
    cx.set(res, "threadId", NanBox::number(thread_id as f64));
    Ok(res)
}

/// `workerPost(id, wire)` — queues a message for worker `id`; `false` once
/// it is gone.
fn worker_post(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    let w = cx.to_string(arg(args, 1))?;
    let ok = CHILDREN.with(|m| {
        m.borrow()
            .get(&id)
            .is_some_and(|c| c.tx.send(ToWorker::Msg(w)).is_ok())
    });
    Ok(NanBox::boolean(ok))
}

/// `workerTerminate(id)` — stops worker `id` at its next check point.
fn worker_terminate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    CHILDREN.with(|m| {
        if let Some(c) = m.borrow().get(&id) {
            c.interrupt.trip();
            let _ = c.tx.send(ToWorker::Terminate);
        }
    });
    Ok(NanBox::undefined())
}

/// `workerGone(id)` — the worker exited: drop its channel (which ends its
/// forwarding thread).
fn worker_gone(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    CHILDREN.with(|m| m.borrow_mut().remove(&id));
    Ok(NanBox::undefined())
}

/// `portPost(wire)` — a worker's message to its parent (dropped once the
/// worker called `process.exit`).
fn port_post(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let w = cx.to_string(arg(args, 0))?;
    let ok = SELF.with(|s| {
        s.borrow()
            .as_ref()
            .filter(|me| me.exit.is_none())
            .is_some_and(|me| me.to_parent.send(Box::new(ToParent::Msg(w))))
    });
    Ok(NanBox::boolean(ok))
}

/// `portRef(refed)` — whether `parentPort` keeps the worker alive.
fn port_ref(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let refed = cx.to_boolean(arg(args, 0));
    if let Some(id) = SELF.with(|s| s.borrow().as_ref().and_then(|me| me.port)) {
        super::timers::set_source_ref(id, refed);
    }
    Ok(NanBox::undefined())
}

/// `workerCodec(onPortMessage, encode)` — the JS side's hooks.
fn worker_codec(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let on = cx.persist(arg(args, 0));
    let enc = cx.persist(arg(args, 1));
    CODEC.with(|c| *c.borrow_mut() = Some((on, enc)));
    Ok(NanBox::undefined())
}

/// `workerExit(code)` — `process.exit(code)` in a worker: ends this worker
/// (not the process) at the next check point.
fn worker_exit(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let code = cx.to_number(arg(args, 0)).unwrap_or(0.0) as i32;
    SELF.with(|s| {
        if let Some(me) = s.borrow_mut().as_mut() {
            me.exit = Some(code);
            me.interrupt.trip();
        }
    });
    Ok(NanBox::undefined())
}

/// Adds the worker primitives to the host object `h` (from
/// [`super::nodelib::install`]).
pub(super) fn install(interp: &mut Interp, h: Handle) {
    CODEC.with(|c| *c.borrow_mut() = None);
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 9] = [
        ("workerInfo", 0, worker_info),
        ("workerStart", 5, worker_start),
        ("workerPost", 2, worker_post),
        ("workerTerminate", 1, worker_terminate),
        ("workerGone", 1, worker_gone),
        ("portPost", 1, port_post),
        ("portRef", 1, port_ref),
        ("workerCodec", 2, worker_codec),
        ("workerExit", 1, worker_exit),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}

/// The wire form of a thrown value, through the JS encoder (a plain error
/// built from its name and message when that fails).
fn encode_thrown(interp: &mut Interp, v: NanBox) -> String {
    let enc = CODEC.with(|c| c.borrow().map(|(_, e)| e));
    let encoded = enc.and_then(|e| {
        interp.with_ctx(|cx| {
            let f = cx.persistent(e);
            let r = cx.call(f, NanBox::undefined(), &[v]).ok()?;
            cx.to_string(r).ok()
        })
    });
    encoded.unwrap_or_else(|| {
        let t =
            interp.exec_error_to_thrown(ExecError::Throw(v), crate::nbexec::ErrorPhase::Runtime);
        error_wire(&t.name, &t.message)
    })
}

/// The wire form of an error from just its name and message.
fn error_wire(name: &str, message: &str) -> String {
    let q = super::cjs::js_string;
    alloc::format!("[\"e\",0,{},{},null]", q(name), q(message))
}

/// Whether `path` runs as an ES module (as `kataan run` decides it for an
/// entry, minus the plain-script case: a worker file is CommonJS otherwise).
fn is_module(path: &str) -> bool {
    if path.ends_with(".mjs") || path.ends_with(".mts") {
        return true;
    }
    if path.ends_with(".cjs") || path.ends_with(".cts") {
        return false;
    }
    let resolver = super::resolve::Resolver::new();
    if resolver
        .declared_type(std::path::Path::new(path))
        .as_deref()
        == Some("module")
    {
        return true;
    }
    std::fs::read_to_string(path).is_ok_and(|s| super::resolve::looks_like_esm(&s))
}

/// How a worker's run ended.
enum Ended {
    Code(i32),
    Threw(NanBox),
    Failed(String),
}

/// Runs the worker's program like `kataan run` does: the entry, the event
/// loop with `beforeExit`, then the `exit` event.
fn run_program(interp: &mut Interp, path: &str) -> Ended {
    let host = super::cjs::install(interp);
    super::timers::update_loop_time();
    // A throw from the main program goes to the worker's `process`
    // uncaught-exception handling first (its listeners may handle it).
    let outcome = if is_module(path) {
        match crate::nbvm::evaluate_module_on_value(interp, path, &host) {
            Ok(()) => Ok(()),
            Err(Ok(v)) => super::timers::handle_uncaught(interp, ExecError::Throw(v), true),
            Err(Err(t)) => return Ended::Failed(error_wire(&t.name, &t.message)),
        }
    } else {
        interp.set_script_import_base(Some(path.to_string()));
        match super::cjs::run_main(interp, path) {
            Ok(_) => Ok(()),
            Err(e) => super::timers::handle_uncaught(interp, e, false),
        }
    };
    let outcome = outcome.and_then(|()| {
        loop {
            super::timers::run_event_loop(interp)?;
            super::cjs::before_exit(interp)?;
            if !super::timers::is_alive() {
                return Ok(());
            }
        }
    });
    match outcome.and_then(|()| super::cjs::finish(interp)) {
        Ok(code) => Ended::Code(code),
        Err(ExecError::Throw(v)) => Ended::Threw(v),
        Err(e) => {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            Ended::Failed(error_wire(&t.name, &t.message))
        }
    }
}

/// The worker thread: a fresh interpreter with the host runtime, the
/// `parentPort` source fed from the parent's channel, then the program.
fn worker_main(path: String, argv: Vec<String>, side: WorkerSide, inbox: Receiver<ToWorker>) {
    crate::stack::set_thread_stack_size(WORKER_STACK_BYTES);
    let interrupt = side.interrupt.clone();
    let to_parent = side.to_parent.clone();
    SELF.with(|s| *s.borrow_mut() = Some(side));
    let mut interp = Interp::new_with_limits(crate::limits::Limits::default());
    interp.realm_mut().interrupt = Some(interrupt.clone());
    super::install_all(&mut interp);
    // Messages from the parent, delivered on this thread's loop.
    let port = super::timers::open_source(|cx, ev| {
        let super::timers::SourceEvent::Data(b) = ev else {
            return Ok(());
        };
        match b.downcast::<ToWorker>().map(|b| *b) {
            Ok(ToWorker::Msg(w)) => {
                let Some((on, _)) = CODEC.with(|c| *c.borrow()) else {
                    return Ok(());
                };
                let f = cx.persistent(on);
                let w = cx.string(&w);
                cx.call(f, NanBox::undefined(), &[w]).map(|_| ())
            }
            // Unwind the loop (the interrupt is already tripped).
            Ok(ToWorker::Terminate) => Err(cx.string("terminated")),
            Err(_) => Ok(()),
        }
    });
    super::timers::set_source_ref(port.id(), false);
    SELF.with(|s| {
        if let Some(me) = s.borrow_mut().as_mut() {
            me.port = Some(port.id());
        }
    });
    let _ = std::thread::Builder::new()
        .name("kataan-worker-port".to_string())
        .spawn(move || {
            for m in inbox {
                if !port.send(Box::new(m)) {
                    break;
                }
            }
        });
    let mut args: Vec<&str> = alloc::vec!["kataan", &path];
    args.extend(argv.iter().map(String::as_str));
    to_parent.send(Box::new(ToParent::Online));
    super::node::set_argv(&mut interp, &args);
    let ended = run_program(&mut interp, &path);
    let exit = SELF.with(|s| s.borrow().as_ref().and_then(|me| me.exit));
    let code = match (exit, ended) {
        (Some(code), _) => code,
        (None, _) if interrupt.is_tripped() => 1,
        (None, Ended::Code(c)) => c,
        (None, Ended::Threw(v)) => {
            interrupt.clear();
            let w = encode_thrown(&mut interp, v);
            to_parent.send(Box::new(ToParent::Error(w)));
            1
        }
        (None, Ended::Failed(w)) => {
            to_parent.send(Box::new(ToParent::Error(w)));
            1
        }
    };
    // What the engine's own `console.log` captured.
    super::stdio::write_stdout(interp.output().as_bytes());
    to_parent.send(Box::new(ToParent::Exit(code)));
    SELF.with(|s| s.borrow_mut().take());
    drop(to_parent);
}
