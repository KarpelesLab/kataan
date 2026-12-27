//! `node:worker_threads` (ROADMAP §4.5): a `Worker` runs a file (or, with
//! `eval: true`, a source string) in a separate [`Interp`] on an OS thread of
//! its own, with the full host runtime (the same set-up as `kataan run`),
//! and the two sides exchange messages.
//!
//! Like the Test262 `$262.agent` threads (`src/nbexec/agent.rs`), a worker
//! shares no heap with its parent: an interpreter holds `Rc`s and never
//! crosses threads. What crosses is a [`Serialized`] structured clone. The
//! worker and its parent talk over an entangled `MessagePort` pair
//! ([`super::messaging`]): the parent keeps one end inside the `Worker`, the
//! worker adopts the other as `parentPort`. `workerData` (with its
//! `transferList`) is serialized at `new Worker` and rebuilt in the worker;
//! the worker's uncaught error crosses the same way. Lifecycle events
//! (`online`, `error`, `exit`) reach the parent through an event source
//! ([`super::timers::open_source`]); the port messages a worker sent before
//! it exited are delivered before its `exit`.
//!
//! - The parent's source for a worker stays ref'd (keeps the parent alive)
//!   until the worker exits, unless `worker.unref()`.
//! - `parentPort` is a `MessagePort`: ref'd only while it has `message`
//!   listeners (as in Node, an idle worker exits).
//! - `worker.terminate()` trips the worker interpreter's
//!   [`Interrupt`](crate::interrupt::Interrupt) (so even a busy loop stops at
//!   its next back-edge), wakes its loop, and wakes it from an
//!   `Atomics.wait`; `process.exit()` inside a worker ends that worker only,
//!   the same way.
//! - A message holding a `SharedArrayBuffer` makes both sides agents of the
//!   engine's parallel agent pool (see [`super::messaging`]), so `Atomics.wait`
//!   in one thread is woken by `Atomics.notify` in another; both keep running
//!   in parallel.
//! - When a worker ends, the ports it still owned close (their peers get
//!   `close`).
//!
//! **No sandbox**: a worker has the same unrestricted `fs` / `child_process`
//! as its parent. `resourceLimits` are reported back but not enforced.

use crate::heap::Handle;
use crate::interrupt::Interrupt;
use crate::nanbox::NanBox;
use crate::nbexec::{AgentCanceller, Ctx, ExecError, Interp, Serialized};
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};

/// Native stack for a worker thread (as for a `$262.agent` worker: a full
/// interpreter recurses per AST node while compiling).
const WORKER_STACK_BYTES: usize = 64 * 1024 * 1024;

/// What the parent sends a worker (its messages go through its port).
enum ToWorker {
    Terminate,
}

/// What a worker sends its parent.
enum ToParent {
    Online,
    /// The worker's uncaught error (serialized).
    Error(Serialized),
    Exit(i32),
}

/// Where a worker publishes how to wake it from `Atomics.wait` once it
/// joined the agents' scheduler.
type CancelSlot = Arc<Mutex<Option<AgentCanceller>>>;

/// What runs in a worker.
enum Program {
    File(String),
    Eval(String),
}

/// This thread's view of itself when it is a worker.
struct WorkerSide {
    thread_id: u64,
    data: Option<Serialized>,
    env: Option<Vec<(String, String)>>,
    /// The id of the worker's end of its port pair (`parentPort`).
    port: u64,
    /// `resourceLimits` as given: `(name, value)`.
    limits: Vec<(String, f64)>,
    to_parent: super::timers::LoopSender,
    /// `process.exit(code)` was called.
    exit: Option<i32>,
    interrupt: Interrupt,
    cancel: CancelSlot,
}

/// A running worker, seen from its parent.
struct ParentSide {
    tx: Sender<ToWorker>,
    interrupt: Interrupt,
    cancel: CancelSlot,
}

std::thread_local! {
    static SELF: RefCell<Option<WorkerSide>> = const { RefCell::new(None) };
    /// The workers this thread started, by source id.
    static CHILDREN: RefCell<HashMap<u64, ParentSide>> = RefCell::new(HashMap::new());
}

/// Whether this thread runs a worker (set before its runtime installs).
pub(super) fn on_worker_thread() -> bool {
    SELF.with(|s| s.borrow().is_some())
}

/// `threadId`s: 0 is the main thread.
static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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

/// This interpreter joined the agents' scheduler (shared memory crossed):
/// in a worker, let its parent's `terminate()` wake it from `Atomics.wait`.
pub(super) fn joined_agents(interp: &Interp) {
    let Some(c) = interp.agent_canceller() else {
        return;
    };
    SELF.with(|s| {
        if let Some(me) = s.borrow().as_ref() {
            *lock(&me.cancel) = Some(c);
        }
    });
}

/// Whether this thread is a worker on its way out — it called
/// `process.exit()` or was `terminate()`d — so what it posts now is dropped.
pub(super) fn is_exiting() -> bool {
    SELF.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|me| me.exit.is_some() || me.interrupt.is_tripped())
    })
}

/// `workerInfo()` — `{ isMain, threadId, port?, data?, env?, limits? }` for
/// this thread (`data` / `env` are handed out once).
fn worker_info(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let info = SELF.with(|s| {
        s.borrow_mut().as_mut().map(|w| {
            (
                w.thread_id,
                w.port,
                w.data.take(),
                w.env.take(),
                w.limits.clone(),
            )
        })
    });
    let o = cx.new_object();
    let Some((id, port, data, env, limits)) = info else {
        cx.set(o, "isMain", NanBox::boolean(true));
        cx.set(o, "threadId", NanBox::number(0.0));
        return Ok(o);
    };
    cx.set(o, "isMain", NanBox::boolean(false));
    cx.set(o, "threadId", NanBox::number(id as f64));
    cx.set(o, "port", NanBox::number(port as f64));
    if let Some(d) = data {
        if d.has_shared() {
            cx.interp_mut().join_host_agents();
            joined_agents(cx.interp_mut());
        }
        let d = cx.deserialize(d)?;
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
    let lim = cx.new_object();
    for (k, v) in limits {
        cx.set(lim, &k, NanBox::number(v));
    }
    cx.set(o, "limits", lim);
    Ok(o)
}

/// `workerStart(spec, isEval, data, transferList, argv, envPairs, onEvent,
/// port, limits)` — starts a worker running the file (or, `isEval`, the
/// source) `spec`, whose `parentPort` is port `port` (detached here), and
/// returns `{ id, threadId }`. `onEvent` runs on this thread as
/// `("online")`, `("error", value)`, `("exit", code)`.
fn worker_start(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    super::permission::check(cx, super::permission::Scope::WorkerThreads)?;
    let spec = cx.to_string(arg(args, 0))?;
    let program = if cx.to_boolean(arg(args, 1)) {
        Program::Eval(spec)
    } else {
        Program::File(spec)
    };
    let data = cx.serialize(arg(args, 2), arg(args, 3))?;
    if data.has_shared() {
        cx.interp_mut().join_host_agents();
    }
    let list = arg(args, 4);
    let mut argv = Vec::new();
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        argv.push(cx.to_string(v)?);
    }
    let env = pairs(cx, arg(args, 5))?;
    let on_event = arg(args, 6);
    if !cx.is_callable(on_event) {
        return Err(cx.type_error("workerStart: onEvent must be a function"));
    }
    let port = cx.to_number(arg(args, 7))? as u64;
    let lim = arg(args, 8);
    let mut limits = Vec::new();
    if cx.is_object(lim) {
        for k in cx.own_keys(lim) {
            let v = cx.get(lim, &k)?;
            if let Some(n) = v.as_number() {
                limits.push((k, n));
            }
        }
    }
    let cb = cx.persist(on_event);
    let to_parent = super::timers::open_source_job(move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            let Ok(ev) = b.downcast::<ToParent>() else {
                return Ok(None);
            };
            let f = cx.persistent(cb);
            let call_args = match *ev {
                ToParent::Online => alloc::vec![cx.string("online")],
                ToParent::Error(s) => {
                    let v = cx.deserialize(s).unwrap_or_else(|e| e);
                    alloc::vec![cx.string("error"), v]
                }
                ToParent::Exit(code) => {
                    alloc::vec![cx.string("exit"), NanBox::number(f64::from(code))]
                }
            };
            // (Called by the loop, as a job that may collect.)
            Ok(Some(super::timers::JobCall::new(f, call_args)))
        }
        super::timers::SourceEvent::Closed => {
            cx.release_persistent(cb);
            Ok(None)
        }
    });
    let id = to_parent.id();
    let thread_id = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    let interrupt = Interrupt::new();
    let cancel = CancelSlot::default();
    let side = WorkerSide {
        thread_id,
        data: Some(data),
        env,
        port,
        limits,
        to_parent,
        exit: None,
        interrupt: interrupt.clone(),
        cancel: cancel.clone(),
    };
    let spawned = std::thread::Builder::new()
        .name(alloc::format!("kataan-worker-{thread_id}"))
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || worker_main(program, argv, side, rx));
    if spawned.is_err() {
        super::timers::close_source(id);
        let e = cx.error("cannot start a worker thread");
        let c = cx.string("ERR_WORKER_INIT_FAILED");
        cx.set(e, "code", c);
        return Err(e);
    }
    CHILDREN.with(|m| {
        m.borrow_mut().insert(
            id,
            ParentSide {
                tx,
                interrupt,
                cancel,
            },
        )
    });
    let res = cx.new_object();
    cx.set(res, "id", NanBox::number(id as f64));
    cx.set(res, "threadId", NanBox::number(thread_id as f64));
    Ok(res)
}

/// `workerTerminate(id)` — stops worker `id` at its next check point (or
/// out of an `Atomics.wait`).
fn worker_terminate(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    CHILDREN.with(|m| {
        if let Some(c) = m.borrow().get(&id) {
            c.interrupt.trip();
            let _ = c.tx.send(ToWorker::Terminate);
            if let Some(w) = lock(&c.cancel).as_ref() {
                w.cancel();
            }
        }
    });
    Ok(NanBox::undefined())
}

/// `workerGone(id)` — the worker exited: drop its channel.
fn worker_gone(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = cx.to_number(arg(args, 0))? as u64;
    CHILDREN.with(|m| m.borrow_mut().remove(&id));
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

/// Adds the worker primitives (and the message-passing ones) to the host
/// object `h` (from [`super::nodelib::install`]).
pub(super) fn install(interp: &mut Interp, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 5] = [
        ("workerInfo", 0, worker_info),
        ("workerStart", 9, worker_start),
        ("workerTerminate", 1, worker_terminate),
        ("workerGone", 1, worker_gone),
        ("workerExit", 1, worker_exit),
    ];
    for (name, len, f) in prims {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
    super::messaging::add_primitives(interp, h);
}

/// The serialized form of a thrown value (an Error from its name and
/// message when it is not cloneable).
fn serialize_thrown(interp: &mut Interp, v: NanBox) -> Option<Serialized> {
    let direct = interp.with_ctx(|cx| cx.serialize(v, NanBox::undefined()).ok());
    if direct.is_some() {
        return direct;
    }
    let t = interp.exec_error_to_thrown(ExecError::Throw(v), crate::nbexec::ErrorPhase::Runtime);
    error_serialized(interp, &t.name, &t.message)
}

/// A serialized Error built from just its name and message.
fn error_serialized(interp: &mut Interp, name: &str, message: &str) -> Option<Serialized> {
    interp.with_ctx(|cx| {
        let e = cx.error(message);
        if name != "Error" {
            let n = cx.string(name);
            cx.set(e, "name", n);
        }
        cx.serialize(e, NanBox::undefined()).ok()
    })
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
    /// Failed outside JS: the error's name and message.
    Failed(String, String),
}

/// Runs the worker's program like `kataan run` does: the entry, the event
/// loop with `beforeExit`, then the `exit` event.
fn run_program(interp: &mut Interp, program: &Program) -> Ended {
    let host = super::cjs::install(interp);
    super::timers::update_loop_time();
    // A throw from the main program goes to the worker's `process`
    // uncaught-exception handling first (its listeners may handle it).
    let outcome = match program {
        Program::Eval(src) => match super::cjs::run_eval_main(interp, src) {
            Ok(_) => Ok(()),
            Err(e) => super::timers::handle_uncaught(interp, e, false),
        },
        Program::File(path) if is_module(path) => {
            match crate::nbvm::evaluate_module_on_value(interp, path, &host) {
                Ok(()) => Ok(()),
                Err(Ok(v)) => super::timers::handle_uncaught(interp, ExecError::Throw(v), true),
                Err(Err(t)) => return Ended::Failed(t.name, t.message),
            }
        }
        Program::File(path) => {
            interp.set_script_import_base(Some(path.clone()));
            match super::cjs::run_main(interp, path) {
                Ok(_) => Ok(()),
                Err(e) => super::timers::handle_uncaught(interp, e, false),
            }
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
            Ended::Failed(t.name, t.message)
        }
    }
}

/// The worker thread: a fresh interpreter with the host runtime, a control
/// source for `terminate()`, then the program.
fn worker_main(program: Program, argv: Vec<String>, side: WorkerSide, inbox: Receiver<ToWorker>) {
    crate::stack::set_thread_stack_size(WORKER_STACK_BYTES);
    let interrupt = side.interrupt.clone();
    let to_parent = side.to_parent.clone();
    SELF.with(|s| *s.borrow_mut() = Some(side));
    let mut interp = Interp::new_with_limits(crate::limits::Limits::default());
    interp.realm_mut().interrupt = Some(interrupt.clone());
    super::install_all(&mut interp);
    // `terminate()` wakes this thread's loop to unwind it (the interrupt is
    // already tripped).
    let control = super::timers::open_source(|cx, ev| {
        let super::timers::SourceEvent::Data(b) = ev else {
            return Ok(());
        };
        match b.downcast::<ToWorker>().map(|b| *b) {
            Ok(ToWorker::Terminate) => Err(cx.string("terminated")),
            Err(_) => Ok(()),
        }
    });
    super::timers::set_source_ref(control.id(), false);
    let _ = std::thread::Builder::new()
        .name("kataan-worker-control".to_string())
        .spawn(move || {
            for m in inbox {
                if !control.send(Box::new(m)) {
                    break;
                }
            }
        });
    let name = match &program {
        Program::File(p) => p.clone(),
        Program::Eval(_) => "[worker eval]".to_string(),
    };
    let mut args: Vec<&str> = alloc::vec!["kataan", &name];
    args.extend(argv.iter().map(String::as_str));
    to_parent.send(Box::new(ToParent::Online));
    super::node::set_argv(&mut interp, &args);
    let ended = run_program(&mut interp, &program);
    let exit = SELF.with(|s| s.borrow().as_ref().and_then(|me| me.exit));
    let code = match (exit, ended) {
        (Some(code), _) => code,
        (None, _) if interrupt.is_tripped() => 1,
        (None, Ended::Code(c)) => c,
        (None, Ended::Threw(v)) => {
            interrupt.clear();
            if let Some(s) = serialize_thrown(&mut interp, v) {
                to_parent.send(Box::new(ToParent::Error(s)));
            }
            1
        }
        (None, Ended::Failed(name, message)) => {
            interrupt.clear();
            if let Some(s) = error_serialized(&mut interp, &name, &message) {
                to_parent.send(Box::new(ToParent::Error(s)));
            }
            1
        }
    };
    // What the engine's own `console.log` captured.
    super::stdio::write_stdout(interp.output().as_bytes());
    // The ports this worker still owns close (their peers see `close`)
    // before the parent sees `exit`.
    super::messaging::close_thread_ports();
    interp.leave_host_agents();
    to_parent.send(Box::new(ToParent::Exit(code)));
    SELF.with(|s| s.borrow_mut().take());
    drop(to_parent);
}
