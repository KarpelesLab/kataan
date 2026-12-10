//! UDP sockets for `node:dgram` (ROADMAP §4.5), over `std::net::UdpSocket`.
//!
//! A bound socket owns one *receiver* thread blocked in `recv_from` that
//! posts each datagram to the event loop through a source
//! ([`super::timers::open_source`]); sends run synchronously on the loop
//! thread (a UDP send does not wait for the peer). `close` wakes the
//! receiver with an empty datagram the socket sends itself and waits
//! (briefly) for the thread to let go of the socket, so the port is free
//! again when `close()` returns, as in Node. The receiver also polls a
//! closed flag on a read timeout, should that datagram not arrive.
//!
//! What std offers decides the rest:
//!
//! - `connect` is emulated: std cannot dissolve a UDP association
//!   (`disconnect`), so a "connected" socket stays unconnected at the OS
//!   level; sends go to the remembered peer and datagrams from anyone else
//!   are dropped. ICMP errors a real association would report are not.
//! - `reuseAddr`, `ipv6Only`, `setMulticastInterface`, the buffer sizes and
//!   the IPv6 hop limits (`setTTL` / `setMulticastTTL` on `udp6`) have no
//!   std setter: they are validated and remembered, not applied.

use super::net::{NetError, arg, error_value, id_arg, uv_errno};
use super::node::make_buffer;
use super::timers::{LoopSender, SourceEvent};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

/// The largest datagram a receive takes whole.
const RECV_BUF: usize = 64 * 1024 + 1;
/// How often the receiver looks at its closed flag when nothing arrives.
const POLL: Duration = Duration::from_millis(250);
/// How long `close` waits for the receiver to let go of the socket.
const CLOSE_WAIT: Duration = Duration::from_millis(600);
const STACK: usize = 128 * 1024;

/// What the receiver thread reports.
enum Ev {
    Message(Vec<u8>, SocketAddr),
    Error(Box<NetError>),
}

/// The loop thread's side of a bound socket.
struct Udp {
    sock: Arc<UdpSocket>,
    closed: Arc<AtomicBool>,
    /// The emulated association's peer (see the module docs).
    peer: Arc<Mutex<Option<SocketAddr>>>,
    /// Signalled once the receiver has dropped its socket.
    done: Receiver<()>,
    /// The local address the kernel picks for the peer, when the socket
    /// is bound to the unspecified address (what `address()` shows of a
    /// connected socket).
    local_ip: Option<IpAddr>,
}

std::thread_local! {
    static UDPS: RefCell<HashMap<u64, Udp>> = RefCell::new(HashMap::new());
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// libuv's error number for the codes [`uv_errno`] does not know.
fn errno_of(code: &str) -> i32 {
    let (msgsize, badf) = if cfg!(windows) {
        (-4064, -4083)
    } else if cfg!(target_vendor = "apple") {
        (-40, -9)
    } else {
        (-90, -9)
    };
    match code {
        "EMSGSIZE" => msgsize,
        "EBADF" => badf,
        c => uv_errno(c),
    }
}

/// The OS error number of `EMSGSIZE` (std has no error kind for it).
fn is_msgsize(e: &io::Error) -> bool {
    let n = if cfg!(windows) {
        10040
    } else if cfg!(target_vendor = "apple") {
        40
    } else {
        90
    };
    e.raw_os_error() == Some(n)
}

/// A socket error from `syscall` (`bind`, `send`, `setTTL`, …).
fn io_error(e: &io::Error, syscall: &'static str) -> NetError {
    if is_msgsize(e) {
        return coded("EMSGSIZE", "message too long", syscall);
    }
    NetError::io(e, syscall)
}

/// An error with a given libuv code.
fn coded(code: &str, desc: &str, syscall: &'static str) -> NetError {
    let mut e = NetError::plain(code, desc);
    e.errno = errno_of(code);
    e.syscall = syscall;
    e
}

/// `{ address, family, port }` of `a`.
fn addr_value(cx: &mut Ctx<'_>, a: &SocketAddr) -> NanBox {
    let o = cx.new_object();
    let ip = cx.string(&a.ip().to_string());
    cx.set(o, "address", ip);
    let f = cx.string(if a.is_ipv4() { "IPv4" } else { "IPv6" });
    cx.set(o, "family", f);
    cx.set(o, "port", NanBox::number(f64::from(a.port())));
    o
}

/// Parses an IP literal (an IPv6 one may carry a numeric `%scope`).
fn parse_ip(s: &str) -> Option<(IpAddr, u32)> {
    let (ip, scope) = match s.split_once('%') {
        Some((ip, scope)) => (ip, scope.parse().unwrap_or(0)),
        None => (s, 0),
    };
    ip.parse().ok().map(|ip| (ip, scope))
}

fn sock_addr(ip: IpAddr, scope: u32, port: u16) -> SocketAddr {
    match ip {
        IpAddr::V6(v6) => SocketAddr::V6(std::net::SocketAddrV6::new(v6, port, 0, scope)),
        IpAddr::V4(v4) => SocketAddr::new(IpAddr::V4(v4), port),
    }
}

/// Where a socket bound to `a` reaches itself.
fn self_addr(a: SocketAddr) -> SocketAddr {
    let ip = match a.ip() {
        IpAddr::V4(v) if v.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v) if v.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, a.port())
}

fn error_result(cx: &mut Ctx<'_>, e: &NetError) -> NanBox {
    let res = cx.new_object();
    let v = error_value(cx, e);
    cx.set(res, "error", v);
    res
}

/// `udpBind(ipv6, address, port, onEvent)` — binds and starts receiving;
/// returns `{ id, address, family, port }` or `{ error }`. `onEvent` gets
/// `("message", buffer, address, family, port)`, `("error", err)` and,
/// once the receiver is gone, `("close")`.
fn udp_bind(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let v6 = cx.to_boolean(arg(args, 0));
    let host = cx.to_string(arg(args, 1))?;
    let port = cx.to_number(arg(args, 2))? as u16;
    let Some((ip, scope)) = parse_ip(&host) else {
        return Ok(error_result(
            cx,
            &coded("EINVAL", "invalid argument", "bind"),
        ));
    };
    let want = sock_addr(ip, scope, port);
    let fail = |e: NetError| {
        let mut e = e;
        e.address = Some(ip.to_string());
        e.port = (port != 0).then_some(port);
        e
    };
    if ip.is_ipv6() != v6 {
        let e = fail(coded("EINVAL", "invalid argument", "bind"));
        return Ok(error_result(cx, &e));
    }
    let sock = match UdpSocket::bind(want) {
        Ok(s) => s,
        Err(e) => {
            let e = fail(io_error(&e, "bind"));
            return Ok(error_result(cx, &e));
        }
    };
    let local = match sock.local_addr() {
        Ok(a) => a,
        Err(e) => {
            let e = fail(io_error(&e, "bind"));
            return Ok(error_result(cx, &e));
        }
    };
    let _ = sock.set_read_timeout(Some(POLL));
    let sock = Arc::new(sock);
    let slot = cx.persist(arg(args, 3));
    let ev = super::timers::open_source_job(move |cx, e| {
        let f = cx.persistent(slot);
        let call: Vec<NanBox> = match e {
            SourceEvent::Data(b) => {
                let Ok(e) = b.downcast::<Ev>() else {
                    return Ok(None);
                };
                match *e {
                    Ev::Message(bytes, from) => {
                        let k = cx.string("message");
                        let buf = make_buffer(cx, bytes)?;
                        let a = cx.string(&from.ip().to_string());
                        let fam = cx.string(if from.is_ipv4() { "IPv4" } else { "IPv6" });
                        alloc::vec![k, buf, a, fam, NanBox::number(f64::from(from.port()))]
                    }
                    Ev::Error(err) => {
                        let k = cx.string("error");
                        let v = error_value(cx, &err);
                        alloc::vec![k, v]
                    }
                }
            }
            SourceEvent::Closed => {
                cx.release_persistent(slot);
                alloc::vec![cx.string("close")]
            }
        };
        // (Called by the loop, as a job that may collect.)
        Ok(Some(super::timers::JobCall::new(f, call)))
    });
    let id = ev.id();
    let closed = Arc::new(AtomicBool::new(false));
    let peer = Arc::new(Mutex::new(None));
    let (done_tx, done) = mpsc::channel();
    let started = {
        let (sock, closed, peer) = (sock.clone(), closed.clone(), peer.clone());
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                receive(&sock, &closed, &peer, &ev);
                drop(sock);
                drop(ev);
                let _ = done_tx.send(());
            })
    };
    if started.is_err() {
        super::timers::set_source_ref(id, false);
        let e = coded("EAGAIN", "cannot start a thread", "bind");
        return Ok(error_result(cx, &e));
    }
    UDPS.with(|m| {
        m.borrow_mut().insert(
            id,
            Udp {
                sock,
                closed,
                peer,
                done,
                local_ip: None,
            },
        );
    });
    let res = addr_value(cx, &local);
    cx.set(res, "id", NanBox::number(id as f64));
    Ok(res)
}

/// The receiver thread's loop.
fn receive(
    sock: &UdpSocket,
    closed: &AtomicBool,
    peer: &Mutex<Option<SocketAddr>>,
    ev: &LoopSender,
) {
    let mut buf = alloc::vec![0u8; RECV_BUF];
    loop {
        if closed.load(Ordering::Acquire) {
            return;
        }
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                if closed.load(Ordering::Acquire) {
                    return;
                }
                if let Some(p) = *lock(peer)
                    && p != from
                {
                    continue;
                }
                let msg = Ev::Message(buf[..n.min(RECV_BUF - 1)].to_vec(), from);
                if !ev.send(Box::new(msg)) {
                    return;
                }
            }
            Err(e) => {
                use io::ErrorKind as K;
                match e.kind() {
                    // (The poll timeout; Windows reports an ICMP port
                    // unreachable for an earlier send as a reset.)
                    K::WouldBlock
                    | K::TimedOut
                    | K::Interrupted
                    | K::ConnectionReset
                    | K::ConnectionRefused => {}
                    _ if is_msgsize(&e) => {}
                    _ => {
                        if closed.load(Ordering::Acquire) {
                            return;
                        }
                        let err = Ev::Error(Box::new(io_error(&e, "recvmsg")));
                        if !ev.send(Box::new(err)) {
                            return;
                        }
                        std::thread::sleep(POLL);
                    }
                }
            }
        }
    }
}

/// Runs `f` on socket `id`; `EBADF` when it is not bound (or closed).
fn with_udp<T>(id: u64, f: impl FnOnce(&mut Udp) -> T) -> Option<T> {
    UDPS.with(|m| m.borrow_mut().get_mut(&id).map(f))
}

/// The address from `(address, port)` arguments at `i`, `i + 1`.
fn target(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<Option<SocketAddr>, NanBox> {
    let a = arg(args, i);
    if a.is_undefined() || a.is_null() {
        return Ok(None);
    }
    let host = cx.to_string(a)?;
    let port = cx.to_number(arg(args, i + 1))? as u16;
    Ok(parse_ip(&host).map(|(ip, scope)| sock_addr(ip, scope, port)))
}

/// `udpSend(id, bytes, address?, port?)` — sends one datagram, to the
/// address or (none given) the connected peer; returns `null` or the
/// error.
fn udp_send(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let v = arg(args, 1);
    let data = if cx.type_of(v) == "string" {
        cx.to_string(v)?.into_bytes()
    } else {
        super::node::read_bytes(cx, v)
    };
    let to = target(cx, args, 2)?;
    let r = with_udp(id, |u| {
        let Some(to) = to.or(*lock(&u.peer)) else {
            return Err(coded("EINVAL", "invalid argument", "send"));
        };
        u.sock
            .send_to(&data, to)
            .map(|_| ())
            .map_err(|e| io_error(&e, "send").at(&to))
    });
    match r {
        None => Ok(error_value(
            cx,
            &coded("EBADF", "bad file descriptor", "send"),
        )),
        Some(Ok(())) => Ok(NanBox::null()),
        Some(Err(e)) => Ok(error_value(cx, &e)),
    }
}

/// `udpConnect(id, address, port)` — associates the socket with a peer
/// (emulated: see the module docs); returns `null` or the error.
fn udp_connect(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let Some(to) = target(cx, args, 1)? else {
        return Ok(error_value(
            cx,
            &coded("EINVAL", "invalid argument", "connect"),
        ));
    };
    let r = with_udp(id, |u| {
        let local = u.sock.local_addr().map_err(|e| io_error(&e, "connect"))?;
        if local.is_ipv4() != to.is_ipv4() {
            return Err(coded(
                "EAFNOSUPPORT",
                "address family not supported",
                "connect",
            ));
        }
        // The local address a real association would get, from a
        // throwaway socket the kernel routes for us.
        u.local_ip = None;
        if local.ip().is_unspecified() {
            let any = SocketAddr::new(local.ip(), 0);
            if let Ok(probe) = UdpSocket::bind(any)
                && probe.connect(to).is_ok()
                && let Ok(a) = probe.local_addr()
            {
                u.local_ip = Some(a.ip());
            }
        }
        *lock(&u.peer) = Some(to);
        Ok(())
    });
    match r {
        None => Ok(error_value(
            cx,
            &coded("EBADF", "bad file descriptor", "connect"),
        )),
        Some(Ok(())) => Ok(NanBox::null()),
        Some(Err(e)) => Ok(error_value(cx, &e)),
    }
}

/// `udpDisconnect(id)` — forgets the peer.
fn udp_disconnect(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    with_udp(id, |u| {
        *lock(&u.peer) = None;
        u.local_ip = None;
    });
    Ok(NanBox::undefined())
}

/// `udpAddress(id)` — `{ address, family, port }`, or `null` when closed.
fn udp_address(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let a = with_udp(id, |u| {
        u.sock.local_addr().ok().map(|a| match u.local_ip {
            Some(ip) => SocketAddr::new(ip, a.port()),
            None => a,
        })
    })
    .flatten();
    Ok(match a {
        Some(a) => addr_value(cx, &a),
        None => NanBox::null(),
    })
}

/// `udpClose(id)` — stops receiving and releases the socket (waiting a
/// little for the receiver to let go of it).
fn udp_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    if let Some(u) = UDPS.with(|m| m.borrow_mut().remove(&id)) {
        u.closed.store(true, Ordering::Release);
        if let Ok(local) = u.sock.local_addr() {
            let _ = u.sock.send_to(&[], self_addr(local));
        }
        drop(u.sock);
        let _ = u.done.recv_timeout(CLOSE_WAIT);
    }
    super::timers::set_source_ref(id, false);
    Ok(NanBox::undefined())
}

/// `udpOption(id, name, a, b)` — `broadcast`, `ttl`, `multicastTTL`,
/// `multicastLoopback`, `addMembership` / `dropMembership` (`a` the group,
/// `b` the interface address); returns `null` or the error (its syscall
/// named after the method).
fn udp_option(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let name = cx.to_string(arg(args, 1))?;
    let syscall: &'static str = match name.as_str() {
        "setBroadcast" => "setBroadcast",
        "setTTL" => "setTTL",
        "setMulticastTTL" => "setMulticastTTL",
        "setMulticastLoopback" => "setMulticastLoopback",
        "addMembership" => "addMembership",
        "dropMembership" => "dropMembership",
        _ => return Ok(NanBox::undefined()),
    };
    let a = arg(args, 2);
    let num = cx.to_number(a).unwrap_or(f64::NAN);
    let on = cx.to_boolean(a);
    let group = cx.to_string(a).unwrap_or_default();
    let iface = arg(args, 3);
    let iface_text = if iface.is_undefined() || iface.is_null() {
        None
    } else {
        Some(cx.to_string(iface)?)
    };
    let einval = || coded("EINVAL", "invalid argument", syscall);
    let r = with_udp(id, |u| -> Result<(), NetError> {
        let s = &u.sock;
        let v4 = s.local_addr().map(|a| a.is_ipv4()).unwrap_or(true);
        let io = |r: io::Result<()>| r.map_err(|e| io_error(&e, syscall));
        match syscall {
            "setBroadcast" => io(s.set_broadcast(on)),
            "setTTL" => {
                if !(1.0..=255.0).contains(&num) {
                    return Err(einval());
                }
                if v4 {
                    io(s.set_ttl(num as u32))
                } else {
                    Ok(())
                }
            }
            "setMulticastTTL" => {
                if !(0.0..=255.0).contains(&num) {
                    return Err(einval());
                }
                if v4 {
                    io(s.set_multicast_ttl_v4(num as u32))
                } else {
                    Ok(())
                }
            }
            "setMulticastLoopback" => {
                if v4 {
                    io(s.set_multicast_loop_v4(on))
                } else {
                    io(s.set_multicast_loop_v6(on))
                }
            }
            _ => {
                let join = syscall == "addMembership";
                match parse_ip(&group) {
                    Some((IpAddr::V4(g), _)) if v4 && g.is_multicast() => {
                        let ifa = match &iface_text {
                            None => Ipv4Addr::UNSPECIFIED,
                            Some(t) => t.parse().map_err(|_| einval())?,
                        };
                        if join {
                            io(s.join_multicast_v4(&g, &ifa))
                        } else {
                            io(s.leave_multicast_v4(&g, &ifa))
                        }
                    }
                    Some((IpAddr::V6(g), scope)) if !v4 && g.is_multicast() => {
                        let idx = iface_text
                            .as_deref()
                            .and_then(|t| t.rsplit_once('%'))
                            .and_then(|(_, i)| i.parse().ok())
                            .unwrap_or(scope);
                        if join {
                            io(s.join_multicast_v6(&g, idx))
                        } else {
                            io(s.leave_multicast_v6(&g, idx))
                        }
                    }
                    _ => Err(einval()),
                }
            }
        }
    });
    match r {
        None => Ok(error_value(
            cx,
            &coded("EBADF", "bad file descriptor", syscall),
        )),
        Some(Ok(())) => Ok(NanBox::null()),
        Some(Err(e)) => Ok(error_value(cx, &e)),
    }
}

/// `udpError(code, syscall)` — the Node-shaped error `syscall CODE` (for
/// the JavaScript side's `EBADF` / `EINVAL` before a socket exists).
fn udp_error(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let code = cx.to_string(arg(args, 0))?;
    let syscall: &'static str = match cx.to_string(arg(args, 1))?.as_str() {
        "getsockname" => "getsockname",
        "setTTL" => "setTTL",
        "setBroadcast" => "setBroadcast",
        "setMulticastTTL" => "setMulticastTTL",
        "setMulticastLoopback" => "setMulticastLoopback",
        "setMulticastInterface" => "setMulticastInterface",
        "addMembership" => "addMembership",
        "dropMembership" => "dropMembership",
        "send" => "send",
        "connect" => "connect",
        _ => "bind",
    };
    let desc = match code.as_str() {
        "EBADF" => "bad file descriptor",
        "ENOTSUP" => "operation not supported on socket",
        _ => "invalid argument",
    };
    Ok(error_value(cx, &coded(&code, desc, syscall)))
}

/// Adds the `node:dgram` primitives to the host object `h` (on its first
/// load).
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 8] = [
        ("udpBind", 4, udp_bind),
        ("udpSend", 4, udp_send),
        ("udpConnect", 3, udp_connect),
        ("udpDisconnect", 1, udp_disconnect),
        ("udpAddress", 1, udp_address),
        ("udpClose", 1, udp_close),
        ("udpOption", 4, udp_option),
        ("udpError", 2, udp_error),
    ];
    let h = NanBox::handle(h.to_raw());
    for (name, len, f) in prims {
        let v = cx.register_fn(name, len, move |cx, _t, args| f(cx, args));
        cx.set(h, name, v);
    }
}
