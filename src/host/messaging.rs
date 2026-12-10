//! Message passing between event loops (ROADMAP §4.3 / §4.5): the
//! transport under `MessageChannel` / `MessagePort` / `BroadcastChannel`
//! (`js/messaging.js`) and `worker_threads` (whose `Worker` / `parentPort`
//! are an entangled port pair), and the host's structured-clone hooks.
//!
//! Every value crosses as a [`Serialized`] structured clone, made on the
//! sender's thread and rebuilt on the receiver's. A port lives in a
//! process-wide registry: its entangled peer, the queue of messages sent to
//! it, whether it is started, and its **owner** — the event loop (a *hub*,
//! one event source per thread) that delivers it. Sending queues the message
//! on the peer and, when the peer is started, pings the peer's hub; the hub
//! takes one message off the queue per ping and dispatches it on its loop
//! (so microtasks run between messages). Transferring a port in a message
//! clears its owner; the receiving thread adopts it (its queue travels with
//! it, as in the HTML spec's port message queue). A `BroadcastChannel`
//! message is cloned to every other open channel of the same name.
//!
//! A message holding a `SharedArrayBuffer` makes its sender, and then its
//! receiver, agents of the engine's parallel agent pool
//! (`Interp::join_host_agents`) before the memory crosses, so
//! `Atomics.wait` / `notify` reach between the threads. The threads keep
//! running in parallel: the shared block is race-safe by construction.
//!
//! The clone hooks: a `DataCloneError` is the global `DOMException`; a
//! platform object the preludes tagged (`Blob`, `MessagePort`) is serialized
//! by the functions registered for its tag (the `cloneRegister` primitive).

use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, Interp, Serialized};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};

use super::timers::{HandlerResult, JobCall, LoopSender, SourceEvent};

/// An entry of a port's queue.
enum Item {
    Msg(Serialized),
    /// The peer closed the channel.
    Close,
}

/// The event loop delivering a port or channel.
#[derive(Clone)]
struct Owner {
    hub: u64,
    sender: LoopSender,
}

struct Port {
    peer: Option<u64>,
    queue: VecDeque<Item>,
    owner: Option<Owner>,
    started: bool,
}

#[derive(Default)]
struct Registry {
    next: u64,
    ports: HashMap<u64, Port>,
    /// Open broadcast channels by name: `(channel id, owner)`.
    channels: HashMap<String, Vec<(u64, Owner)>>,
    /// Each open broadcast channel's name.
    channel_names: HashMap<u64, String>,
}

fn registry() -> MutexGuard<'static, Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Hub ids, unique in the process (0 is "none").
static NEXT_HUB: AtomicU64 = AtomicU64::new(1);

/// What a hub receives.
enum HubEvent {
    /// Port `id` has something queued.
    Port(u64),
    /// A message for broadcast channel `id`.
    Broadcast(u64, Serialized),
}

/// This thread's hub.
struct Hub {
    id: u64,
    sender: LoopSender,
    /// The ports and channels that keep this loop alive.
    active: HashSet<u64>,
    /// The broadcast channels open here.
    channels: HashSet<u64>,
}

std::thread_local! {
    static HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
    /// The JS dispatcher `(kind, id, value)` (a persistent slot).
    static ON_EVENT: RefCell<Option<u32>> = const { RefCell::new(None) };
    /// The clone hooks by tag: `(serialize, deserialize)` persistent slots.
    static TAGS: RefCell<HashMap<String, (u32, u32)>> = RefCell::new(HashMap::new());
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

fn id_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<u64, NanBox> {
    Ok(cx.to_number(arg(args, i))? as u64)
}

/// This thread's hub (opened, unref'd, on first use).
fn hub() -> Owner {
    if let Some(o) = HUB.with(|h| {
        h.borrow().as_ref().map(|h| Owner {
            hub: h.id,
            sender: h.sender.clone(),
        })
    }) {
        return o;
    }
    let sender = super::timers::open_source_job(on_hub_event);
    super::timers::set_source_ref(sender.id(), false);
    let id = NEXT_HUB.fetch_add(1, Ordering::Relaxed);
    let o = Owner {
        hub: id,
        sender: sender.clone(),
    };
    HUB.with(|h| {
        *h.borrow_mut() = Some(Hub {
            id,
            sender,
            active: HashSet::new(),
            channels: HashSet::new(),
        });
    });
    o
}

fn my_hub_id() -> u64 {
    HUB.with(|h| h.borrow().as_ref().map_or(0, |h| h.id))
}

/// Before shared memory crosses threads: this interpreter becomes an agent
/// of the scheduler (see the module docs).
fn share_memory(cx: &mut Ctx<'_>, s: &Serialized) {
    if s.has_shared() && !cx.interp_mut().in_agent_pool() {
        cx.interp_mut().join_host_agents();
        #[cfg(feature = "module")]
        super::worker::joined_agents(cx.interp_mut());
    }
}

/// Whether this thread is a worker on its way out (`process.exit()`).
fn exiting() -> bool {
    #[cfg(feature = "module")]
    {
        super::worker::is_exiting()
    }
    #[cfg(not(feature = "module"))]
    {
        false
    }
}

/// This thread is ending (a worker exits): the ports and channels its hub
/// delivered close, so their peers see `close`.
pub(super) fn close_thread_ports() {
    let me = my_hub_id();
    if me == 0 {
        return;
    }
    let mine: Vec<u64> = registry()
        .ports
        .iter()
        .filter(|(_, p)| p.owner.as_ref().is_some_and(|o| o.hub == me))
        .map(|(id, _)| *id)
        .collect();
    for id in mine {
        close(id);
    }
    let channels: Vec<u64> = HUB.with(|h| {
        h.borrow()
            .as_ref()
            .map(|h| h.channels.iter().copied().collect())
            .unwrap_or_default()
    });
    let mut reg = registry();
    for id in channels {
        if let Some(name) = reg.channel_names.remove(&id)
            && let Some(list) = reg.channels.get_mut(&name)
        {
            list.retain(|(c, _)| *c != id);
        }
    }
    drop(reg);
    HUB.with(|h| h.borrow_mut().take());
}

/// The call of the JS dispatcher, made by the loop as a job that may
/// collect.
fn dispatch(cx: &mut Ctx<'_>, kind: &str, id: u64, v: NanBox) -> HandlerResult {
    let Some(f) = ON_EVENT.with(|o| *o.borrow()) else {
        return Ok(None);
    };
    let f = cx.persistent(f);
    let k = cx.string(kind);
    Ok(Some(JobCall::new(
        f,
        alloc::vec![k, NanBox::number(id as f64), v],
    )))
}

/// Delivers a received message: `message` with the value, or
/// `messageerror` when it cannot be deserialized here.
fn deliver(cx: &mut Ctx<'_>, kind: &str, id: u64, s: Serialized) -> HandlerResult {
    share_memory(cx, &s);
    match cx.deserialize(s) {
        Ok(v) => dispatch(cx, kind, id, v),
        Err(e) => dispatch(cx, "messageerror", id, e),
    }
}

fn on_hub_event(cx: &mut Ctx<'_>, ev: SourceEvent) -> HandlerResult {
    let SourceEvent::Data(b) = ev else {
        return Ok(None);
    };
    let Ok(ev) = b.downcast::<HubEvent>() else {
        return Ok(None);
    };
    match *ev {
        HubEvent::Port(id) => {
            let me = my_hub_id();
            let item = {
                let mut reg = registry();
                let Some(p) = reg.ports.get_mut(&id) else {
                    return Ok(None);
                };
                if p.owner.as_ref().map(|o| o.hub) != Some(me) {
                    return Ok(None);
                }
                match p.queue.front() {
                    Some(Item::Close) => {
                        reg.ports.remove(&id);
                        Some(Item::Close)
                    }
                    Some(Item::Msg(_)) if p.started => p.queue.pop_front(),
                    _ => None,
                }
            };
            match item {
                Some(Item::Msg(s)) => deliver(cx, "message", id, s),
                Some(Item::Close) => dispatch(cx, "close", id, NanBox::undefined()),
                None => Ok(None),
            }
        }
        HubEvent::Broadcast(id, s) => {
            let open = HUB.with(|h| {
                h.borrow()
                    .as_ref()
                    .is_some_and(|h| h.channels.contains(&id))
            });
            if open {
                deliver(cx, "message", id, s)
            } else {
                Ok(None)
            }
        }
    }
}

/// Pings port `p`'s owner once per queued entry (when it may deliver).
fn ping_queued(id: u64, p: &Port) {
    let Some(o) = &p.owner else { return };
    let n = if p.started {
        p.queue.len()
    } else {
        usize::from(matches!(p.queue.front(), Some(Item::Close)))
    };
    for _ in 0..n {
        o.sender.send(Box::new(HubEvent::Port(id)));
    }
}

/// Creates an entangled pair of ports owned by this thread.
pub(super) fn new_pair() -> (u64, u64) {
    let owner = hub();
    let mut reg = registry();
    reg.next += 2;
    let (a, b) = (reg.next - 1, reg.next);
    for (me, peer) in [(a, b), (b, a)] {
        reg.ports.insert(
            me,
            Port {
                peer: Some(peer),
                queue: VecDeque::new(),
                owner: Some(owner.clone()),
                started: false,
            },
        );
    }
    (a, b)
}

/// Clears port `id`'s owner (it is transferred away; another thread adopts
/// it).
pub(super) fn detach(id: u64) {
    if let Some(p) = registry().ports.get_mut(&id) {
        p.owner = None;
        p.started = false;
    }
}

/// This thread takes port `id` over (a transferred port arrived).
pub(super) fn adopt(id: u64) -> bool {
    let owner = hub();
    let mut reg = registry();
    let Some(p) = reg.ports.get_mut(&id) else {
        return false;
    };
    p.owner = Some(owner);
    p.started = false;
    ping_queued(id, p);
    true
}

/// Starts port `id`: its queued messages are delivered from now on.
pub(super) fn start(id: u64) {
    let mut reg = registry();
    if let Some(p) = reg.ports.get_mut(&id)
        && !p.started
    {
        p.started = true;
        ping_queued(id, p);
    }
}

/// Queues `s` on port `id`'s peer; `false` once the channel is closed.
pub(super) fn post(id: u64, s: Serialized) -> bool {
    let mut reg = registry();
    let Some(peer) = reg.ports.get(&id).and_then(|p| p.peer) else {
        return false;
    };
    let Some(p) = reg.ports.get_mut(&peer) else {
        return false;
    };
    p.queue.push_back(Item::Msg(s));
    if p.started
        && let Some(o) = &p.owner
    {
        o.sender.send(Box::new(HubEvent::Port(peer)));
    }
    true
}

/// Closes port `id` (and so the channel): its peer gets `close` once what
/// was sent before is delivered.
pub(super) fn close(id: u64) {
    let mut reg = registry();
    let Some(p) = reg.ports.remove(&id) else {
        return;
    };
    if let Some(peer) = p.peer
        && let Some(q) = reg.ports.get_mut(&peer)
    {
        q.peer = None;
        q.queue.push_back(Item::Close);
        if let Some(o) = &q.owner
            && (q.started || q.queue.len() == 1)
        {
            o.sender.send(Box::new(HubEvent::Port(peer)));
        }
    }
}

/// Sets whether port or channel `id` keeps this thread's loop alive.
fn set_active(id: u64, on: bool) {
    let change = HUB.with(|h| {
        let mut h = h.borrow_mut();
        let hub = h.as_mut()?;
        let before = !hub.active.is_empty();
        if on {
            hub.active.insert(id);
        } else {
            hub.active.remove(&id);
        }
        let after = !hub.active.is_empty();
        (before != after).then(|| (hub.sender.id(), after))
    });
    if let Some((src, refed)) = change {
        super::timers::set_source_ref(src, refed);
    }
}

// ------------------------------------------------------------ primitives

/// `portPair()` — `[id1, id2]`, an entangled pair owned by this thread.
fn port_pair(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let (a, b) = new_pair();
    Ok(cx.new_array(alloc::vec![
        NanBox::number(a as f64),
        NanBox::number(b as f64)
    ]))
}

/// `portPost(id, value, transfer)` — serializes `value` (detaching what
/// `transfer` lists) and sends it; `false` once the channel is closed.
fn port_post(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    let s = cx.serialize(arg(args, 1), arg(args, 2))?;
    if exiting() {
        return Ok(NanBox::boolean(false));
    }
    share_memory(cx, &s);
    Ok(NanBox::boolean(post(id, s)))
}

/// `portStart(id)`.
fn port_start(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    start(id_arg(cx, args, 0)?);
    Ok(NanBox::undefined())
}

/// `portRef(id, refed)` — whether port (or channel) `id` keeps the loop
/// alive.
fn port_ref(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    let on = cx.to_boolean(arg(args, 1));
    if on {
        hub();
    }
    set_active(id, on);
    Ok(NanBox::undefined())
}

/// `portClose(id)`.
fn port_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    close(id);
    set_active(id, false);
    Ok(NanBox::undefined())
}

/// `portDetach(id)` — the port is transferred away.
fn port_detach(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    detach(id);
    set_active(id, false);
    Ok(NanBox::undefined())
}

/// `portAdopt(id)` — a transferred port arrived here; `false` when it is
/// gone (closed meanwhile).
fn port_adopt(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    Ok(NanBox::boolean(adopt(id)))
}

/// `portReceive(id)` — `receiveMessageOnPort`: `[value]` for the next
/// queued message, or `undefined`.
fn port_receive(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    let me = my_hub_id();
    let s = {
        let mut reg = registry();
        match reg.ports.get_mut(&id) {
            Some(p)
                if p.owner.as_ref().map(|o| o.hub) == Some(me)
                    && matches!(p.queue.front(), Some(Item::Msg(_))) =>
            {
                match p.queue.pop_front() {
                    Some(Item::Msg(s)) => Some(s),
                    _ => None,
                }
            }
            _ => None,
        }
    };
    let Some(s) = s else {
        return Ok(NanBox::undefined());
    };
    share_memory(cx, &s);
    let v = cx.deserialize(s)?;
    Ok(cx.new_array(alloc::vec![v]))
}

/// `bcOpen(name)` — opens a broadcast channel here; returns its id.
fn bc_open(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let name = cx.to_string(arg(args, 0))?;
    let owner = hub();
    let mut reg = registry();
    reg.next += 1;
    let id = reg.next;
    reg.channels
        .entry(name.clone())
        .or_default()
        .push((id, owner));
    reg.channel_names.insert(id, name);
    drop(reg);
    HUB.with(|h| {
        if let Some(h) = h.borrow_mut().as_mut() {
            h.channels.insert(id);
        }
    });
    Ok(NanBox::number(id as f64))
}

/// `bcPost(id, value)` — clones `value` to every other open channel of the
/// same name.
fn bc_post(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    let s = cx.serialize(arg(args, 1), NanBox::undefined())?;
    if exiting() {
        return Ok(NanBox::boolean(false));
    }
    share_memory(cx, &s);
    let reg = registry();
    let Some(name) = reg.channel_names.get(&id) else {
        return Ok(NanBox::boolean(false));
    };
    for (other, o) in reg.channels.get(name).into_iter().flatten() {
        if *other != id {
            o.sender
                .send(Box::new(HubEvent::Broadcast(*other, s.clone())));
        }
    }
    Ok(NanBox::boolean(true))
}

/// `bcClose(id)`.
fn bc_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args, 0)?;
    let mut reg = registry();
    if let Some(name) = reg.channel_names.remove(&id)
        && let Some(list) = reg.channels.get_mut(&name)
    {
        list.retain(|(c, _)| *c != id);
        if list.is_empty() {
            reg.channels.remove(&name);
        }
    }
    drop(reg);
    HUB.with(|h| {
        if let Some(h) = h.borrow_mut().as_mut() {
            h.channels.remove(&id);
        }
    });
    set_active(id, false);
    Ok(NanBox::undefined())
}

/// `hubInit(onEvent)` — the JS dispatcher, called as `(kind, id, value)`
/// with `kind` one of `message`, `messageerror`, `close`.
fn hub_init(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let f = cx.persist(arg(args, 0));
    if let Some(old) = ON_EVENT.with(|o| o.borrow_mut().replace(f)) {
        cx.release_persistent(old);
    }
    Ok(NanBox::undefined())
}

/// `cloneRegister(tag, serialize, deserialize)` — the clone steps of the
/// platform objects tagged `tag`.
fn clone_register(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let tag = cx.to_string(arg(args, 0))?;
    let ser = cx.persist(arg(args, 1));
    let de = cx.persist(arg(args, 2));
    TAGS.with(|t| t.borrow_mut().insert(tag, (ser, de)));
    Ok(NanBox::undefined())
}

/// `cloneTag(obj, tag)` — marks `obj` a platform object of kind `tag`.
fn clone_tag(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let tag = cx.to_string(arg(args, 1))?;
    cx.set_clone_tag(arg(args, 0), &tag);
    Ok(NanBox::undefined())
}

/// `markUntransferable(obj)` / `isUntransferable(obj)`.
fn mark_untransferable(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let v = arg(args, 0);
    if cx.is_object(v) {
        cx.mark_untransferable(v);
    }
    Ok(NanBox::undefined())
}

fn is_untransferable(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    Ok(NanBox::boolean(cx.is_marked_untransferable(arg(args, 0))))
}

/// The hidden global slot holding the messaging prelude's internals (what
/// `node:worker_threads` builds its ports with).
const INTERNALS_SLOT: &str = "\u{0}kataanMessaging";

/// `messaging()` — the messaging prelude's internals, installing the
/// deferred group first (through its `MessagePort` global) when needed;
/// `undefined` if a script replaced the global before it installed.
fn messaging_internals(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let g = cx.global();
    let _ = cx.get(g, "MessagePort")?;
    let v = cx
        .interp_mut()
        .global_object()
        .and_then(|g| cx.interp_mut().realm().get_property(g, INTERNALS_SLOT));
    Ok(v.unwrap_or_else(NanBox::undefined))
}

/// `hardwareConcurrency()` — `navigator.hardwareConcurrency`: the
/// parallelism available to this process (as `os.availableParallelism()`).
fn hardware_concurrency(_cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let n = std::thread::available_parallelism().map_or(1, core::num::NonZeroUsize::get);
    Ok(NanBox::number(n as f64))
}

/// The primitives, by name (for the preludes' host objects).
type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
const PRIMS: [(&str, u32, Prim); 18] = [
    ("messaging", 0, messaging_internals),
    ("hardwareConcurrency", 0, hardware_concurrency),
    ("portPair", 0, port_pair),
    ("portPost", 3, port_post),
    ("portStart", 1, port_start),
    ("portRef", 2, port_ref),
    ("portClose", 1, port_close),
    ("portDetach", 1, port_detach),
    ("portAdopt", 1, port_adopt),
    ("portReceive", 1, port_receive),
    ("bcOpen", 1, bc_open),
    ("bcPost", 2, bc_post),
    ("bcClose", 1, bc_close),
    ("hubInit", 1, hub_init),
    ("cloneRegister", 3, clone_register),
    ("cloneTag", 2, clone_tag),
    ("markUntransferable", 1, mark_untransferable),
    ("isUntransferable", 1, is_untransferable),
];

/// Adds the primitives to the host object `h`.
pub(super) fn add_primitives(interp: &mut Interp, h: crate::heap::Handle) {
    for (name, len, f) in PRIMS {
        let v = interp.register_fn(name, len, move |cx, _t, args| f(cx, args));
        interp.realm_mut().set_property(h, name, v);
    }
}

/// A fresh host object holding the primitives.
pub(super) fn primitives(interp: &mut Interp) -> NanBox {
    let h = interp.realm_mut().new_object();
    add_primitives(interp, h);
    NanBox::handle(h.to_raw())
}

/// The clone hook for a tagged object: the registered functions for `tag`,
/// installing the global named `tag` first when none are (a deferred group
/// registers them as it installs).
fn tag_hooks(cx: &mut Ctx<'_>, tag: &str) -> Result<Option<(u32, u32)>, NanBox> {
    if let Some(h) = TAGS.with(|t| t.borrow().get(tag).copied()) {
        return Ok(Some(h));
    }
    let g = cx.global();
    cx.get(g, tag)?;
    Ok(TAGS.with(|t| t.borrow().get(tag).copied()))
}

/// Installs the structured-clone hooks on `interp`: `DataCloneError` is the
/// global `DOMException`, and tagged platform objects go to the functions
/// registered for their tag. Cheap (no JS runs).
pub fn install_clone_hooks(interp: &mut Interp) {
    HUB.with(|h| h.borrow_mut().take());
    ON_EVENT.with(|o| o.borrow_mut().take());
    TAGS.with(|t| t.borrow_mut().clear());
    let error = interp.register_fn("cloneError", 1, |cx, _t, args| {
        let g = cx.global();
        let ctor = cx.get(g, "DOMException")?;
        if !cx.is_constructor(ctor) {
            let msg = cx.to_string(arg(args, 0)).unwrap_or_default();
            let e = cx.error(&msg);
            let n = cx.string("DataCloneError");
            cx.set(e, "name", n);
            return Ok(e);
        }
        let name = cx.string("DataCloneError");
        cx.construct(ctor, &[arg(args, 0), name])
    });
    let ser = interp.register_fn("cloneSerialize", 3, |cx, _t, args| {
        let tag = cx.to_string(arg(args, 1))?;
        let Some((f, _)) = tag_hooks(cx, &tag)? else {
            return Err(cx.type_error("platform object could not be cloned"));
        };
        let f = cx.persistent(f);
        let u = cx.undefined();
        cx.call(f, u, &[arg(args, 0), arg(args, 2)])
    });
    let de = interp.register_fn("cloneDeserialize", 2, |cx, _t, args| {
        let tag = cx.to_string(arg(args, 0))?;
        let Some((_, f)) = tag_hooks(cx, &tag)? else {
            return Err(cx.type_error("platform object could not be deserialized"));
        };
        let f = cx.persistent(f);
        let u = cx.undefined();
        cx.call(f, u, &[arg(args, 1)])
    });
    interp.with_ctx(|cx| cx.set_clone_hooks(error, ser, de));
}

/// Installs `MessageChannel` / `MessagePort` / `BroadcastChannel` and
/// `EventTarget` / `Event` / `MessageEvent` (where absent).
pub fn install(interp: &mut Interp) {
    let prims = primitives(interp);
    let factory = super::support::run_prelude(
        interp,
        "messaging",
        include_str!("js/messaging.js"),
        &[prims],
    );
    let out = interp.with_ctx(|cx| {
        let u = cx.undefined();
        cx.call(factory, u, &[prims])
    });
    let internals = out.expect("kataan messaging prelude must install");
    if internals.as_handle().is_some()
        && let Some(g) = interp.global_object()
    {
        interp
            .realm_mut()
            .set_hidden_property(g, INTERNALS_SLOT, internals);
    }
}
