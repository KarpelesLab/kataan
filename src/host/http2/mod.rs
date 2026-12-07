//! The native half of `node:http2` (ROADMAP §4.5): HPACK ([`hpack`]) and an
//! I/O-free HTTP/2 connection ([`session`]), driven by the engine-owned
//! module source `js/http2.js`, which owns Node's API (sessions, streams,
//! the compatibility request / response, servers, `connect`) over node:net
//! and node:tls sockets: it feeds what a socket reads to the session and
//! writes what the session produces.
//!
//! The primitives are installed on the module registry's host object the
//! first time `require('http2')` / `import 'node:http2'` evaluates the lazy
//! module. A session is a plain JS object carrying its [`Session`] as native
//! state.

pub(crate) mod hpack;
pub(crate) mod session;

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

use session::{Event, Kind, Options, OutField, Padding, Session, Settings};

type R = Result<NanBox, NanBox>;
type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> R;
type Shared = Rc<RefCell<Session>>;

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or_else(NanBox::undefined)
}

fn session(cx: &mut Ctx<'_>, v: NanBox) -> Result<Shared, NanBox> {
    match cx.native_state::<Shared>(v) {
        Some(s) => Ok(s.clone()),
        None => Err(cx.type_error("not an HTTP/2 session")),
    }
}

/// A string's code units as bytes (Latin-1, as header octets are).
fn latin1(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<u8>, NanBox> {
    let s = cx.to_string(v)?;
    Ok(s.chars().map(|c| c as u32 as u8).collect())
}

/// Bytes as a string of the same code units.
fn from_latin1(cx: &mut Ctx<'_>, b: &[u8]) -> NanBox {
    if b.is_ascii() {
        return cx.string_from_ascii(b);
    }
    let s: String = b.iter().map(|&c| char::from(c)).collect();
    cx.string(&s)
}

fn u32_arg(cx: &mut Ctx<'_>, v: NanBox) -> Result<u32, NanBox> {
    let n = cx.to_number(v)?;
    Ok(if n.is_finite() && n > 0.0 {
        n.min(f64::from(u32::MAX)) as u32
    } else {
        0
    })
}

/// A flat `[name, value, ...]` array plus the names in `sensitive` (an
/// array of lowercase names) as fields to send.
fn out_fields(cx: &mut Ctx<'_>, flat: NanBox, sensitive: NanBox) -> Result<Vec<OutField>, NanBox> {
    let mut sens = Vec::new();
    if cx.is_array(sensitive) {
        for i in 0..cx.array_len(sensitive).unwrap_or(0) {
            let v = cx.array_get(sensitive, i);
            sens.push(latin1(cx, v)?);
        }
    }
    let n = cx.array_len(flat).unwrap_or(0);
    let mut out = Vec::with_capacity(n / 2);
    let mut i = 0;
    while i + 1 < n {
        let nv = cx.array_get(flat, i);
        let vv = cx.array_get(flat, i + 1);
        let name = latin1(cx, nv)?;
        let value = latin1(cx, vv)?;
        let sensitive = sens.contains(&name);
        out.push(OutField {
            name,
            value,
            sensitive,
        });
        i += 2;
    }
    Ok(out)
}

fn settings_from(cx: &mut Ctx<'_>, base: Settings, o: NanBox) -> Result<Settings, NanBox> {
    let mut s = base;
    if !cx.is_object(o) {
        return Ok(s);
    }
    let get = |cx: &mut Ctx<'_>, k: &str| -> Result<Option<NanBox>, NanBox> {
        let v = cx.get(o, k)?;
        Ok(if cx.type_of(v) == "undefined" {
            None
        } else {
            Some(v)
        })
    };
    if let Some(v) = get(cx, "headerTableSize")? {
        s.header_table_size = u32_arg(cx, v)?;
    }
    if let Some(v) = get(cx, "enablePush")? {
        s.enable_push = cx.to_boolean(v);
    }
    if let Some(v) = get(cx, "maxConcurrentStreams")? {
        s.max_concurrent_streams = u32_arg(cx, v)?;
    }
    if let Some(v) = get(cx, "initialWindowSize")? {
        s.initial_window_size = u32_arg(cx, v)?;
    }
    if let Some(v) = get(cx, "maxFrameSize")? {
        s.max_frame_size = u32_arg(cx, v)?;
    }
    if let Some(v) = get(cx, "maxHeaderListSize")? {
        s.max_header_list_size = u32_arg(cx, v)?;
    }
    if let Some(v) = get(cx, "enableConnectProtocol")? {
        s.enable_connect_protocol = cx.to_boolean(v);
    }
    Ok(s)
}

/// `settings.customSettings` (`{ id: value }`) as pairs.
fn custom_from(cx: &mut Ctx<'_>, o: NanBox) -> Result<Vec<(u16, u32)>, NanBox> {
    let mut out = Vec::new();
    if !cx.is_object(o) {
        return Ok(out);
    }
    let c = cx.get(o, "customSettings")?;
    if !cx.is_object(c) {
        return Ok(out);
    }
    let keys = cx.own_keys(c);
    for k in keys {
        let v = cx.get(c, &k)?;
        let id = k.parse::<u32>().unwrap_or(0);
        let v = cx.to_number(v)?;
        if id > 0 && id <= 0xffff && v >= 0.0 && v <= f64::from(u32::MAX) {
            out.push((id as u16, v as u32));
        }
    }
    Ok(out)
}

/// Pairs as a `{ id: value }` object.
fn custom_obj(cx: &mut Ctx<'_>, pairs: &[(u16, u32)]) -> NanBox {
    let o = cx.new_object();
    for &(id, v) in pairs {
        let n = cx.number(f64::from(v));
        cx.set(o, &alloc::format!("{id}"), n);
    }
    o
}

/// The session options of `create`'s third argument.
fn options_from(cx: &mut Ctx<'_>, o: NanBox) -> Result<Options, NanBox> {
    let mut opts = Options::default();
    if !cx.is_object(o) {
        return Ok(opts);
    }
    let num = |cx: &mut Ctx<'_>, k: &str| -> Result<Option<f64>, NanBox> {
        let v = cx.get(o, k)?;
        if cx.type_of(v) != "number" {
            return Ok(None);
        }
        let n = cx.to_number(v)?;
        Ok(n.is_finite().then_some(n))
    };
    if let Some(n) = num(cx, "maxHeaderListPairs")? {
        opts.max_header_list_pairs = n.max(0.0) as usize;
    }
    if let Some(n) = num(cx, "maxSendHeaderBlockLength")? {
        opts.max_send_header_block = n.max(0.0) as usize;
    }
    if let Some(n) = num(cx, "peerMaxConcurrentStreams")? {
        opts.peer_max_concurrent_streams = n.clamp(0.0, f64::from(u32::MAX)) as u32;
    }
    if let Some(n) = num(cx, "paddingStrategy")? {
        opts.padding = match n as u32 {
            1 => Padding::Aligned,
            2 => Padding::Max,
            _ => Padding::None,
        };
    }
    if let Some(n) = num(cx, "maxSessionMemory")? {
        // (In megabytes of 10^6 octets, a whole number of them: Node keeps
        // the option in a 32-bit integer.)
        let mb = n.clamp(1.0, f64::from(u32::MAX)).floor() as usize;
        opts.max_session_memory = mb.saturating_mul(1_000_000);
    }
    if let Some(n) = num(cx, "maxSessionRejectedStreams")? {
        opts.max_rejected_streams = n.clamp(0.0, f64::from(u32::MAX)) as u32;
    }
    let settings = cx.get(o, "settings")?;
    opts.custom_settings = custom_from(cx, settings)?;
    let rc = cx.get(o, "remoteCustomSettings")?;
    if cx.is_array(rc) {
        let mut ids = Vec::new();
        for i in 0..cx.array_len(rc).unwrap_or(0) {
            let v = cx.array_get(rc, i);
            let n = cx.to_number(v)?;
            if (0.0..=65535.0).contains(&n) {
                ids.push(n as u16);
            }
        }
        opts.remote_custom = Some(ids);
    }
    Ok(opts)
}

fn settings_obj(cx: &mut Ctx<'_>, s: Settings) -> NanBox {
    let o = cx.new_object();
    let num = |cx: &mut Ctx<'_>, k: &str, v: u32| {
        let n = cx.number(f64::from(v));
        cx.set(o, k, n);
    };
    num(cx, "headerTableSize", s.header_table_size);
    let b = cx.boolean(s.enable_push);
    cx.set(o, "enablePush", b);
    num(cx, "initialWindowSize", s.initial_window_size);
    num(cx, "maxFrameSize", s.max_frame_size);
    num(cx, "maxConcurrentStreams", s.max_concurrent_streams);
    num(cx, "maxHeaderListSize", s.max_header_list_size);
    num(cx, "maxHeaderSize", s.max_header_list_size);
    let b = cx.boolean(s.enable_connect_protocol);
    cx.set(o, "enableConnectProtocol", b);
    o
}

/// `create(isServer, settings, options)` → a session object; its first
/// bytes (the preface, our SETTINGS) are ready to `take`.
fn create(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let server = cx.to_boolean(arg(a, 0));
    let settings = settings_from(cx, Settings::default(), arg(a, 1))?;
    let opts = options_from(cx, arg(a, 2))?;
    let o = cx.new_object();
    let s: Shared = Rc::new(RefCell::new(Session::new(server, settings, opts)));
    cx.set_native_state(o, s);
    Ok(o)
}

/// `receive(session, bytes)`.
fn receive(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let bytes = cx.copy_bytes(arg(a, 1)).unwrap_or_default();
    s.borrow_mut().receive(&bytes);
    Ok(cx.undefined())
}

fn kind_code(k: Kind) -> f64 {
    match k {
        Kind::Request => 0.0,
        Kind::Response => 1.0,
        Kind::Informational => 2.0,
        Kind::Trailers => 3.0,
        Kind::PushResponse => 4.0,
    }
}

fn header_list(cx: &mut Ctx<'_>, fields: &[hpack::Field]) -> (NanBox, NanBox) {
    let mut flat = Vec::with_capacity(fields.len() * 2);
    let mut sens = Vec::new();
    for f in fields {
        let n = from_latin1(cx, &f.name);
        let v = from_latin1(cx, &f.value);
        flat.push(n);
        flat.push(v);
        if f.never_index {
            sens.push(n);
        }
    }
    (cx.new_array(flat), cx.new_array(sens))
}

/// `take(session)` → `null`, or `[bytes | null, ...events]`, each event an
/// array led by its type:
/// `[1, id, [name, value, ...], end, kind, [sensitive names]]` headers,
/// `[2, id, Buffer, end]` data, `[3, id, code, remote]` close,
/// `[4, id]` drain, `[5]` settings, `[6]` settings ack,
/// `[7, Buffer, ack]` ping, `[8, code, lastId, Buffer]` goaway,
/// `[9, code, message]` connection error,
/// `[10, parent, id, [name, value, ...], [sensitive names]]` push promise,
/// `[11, id, origin, value]` altsvc, `[12, [origin, ...]]` origin,
/// `[13, id, type, code]` a frame that could not be sent.
fn take(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let (out, events) = {
        let mut s = s.borrow_mut();
        if !s.has_output() {
            return Ok(cx.null());
        }
        (s.take_output(), s.take_events())
    };
    let mut items = Vec::with_capacity(events.len() + 1);
    items.push(if out.is_empty() {
        cx.null()
    } else {
        crate::host::buffer::make_buffer(cx, out)?
    });
    for e in events {
        let vals: Vec<NanBox> = match e {
            Event::Headers {
                id,
                fields,
                end,
                kind,
            } => {
                let (flat, sens) = header_list(cx, &fields);
                alloc::vec![
                    cx.number(1.0),
                    cx.number(f64::from(id)),
                    flat,
                    cx.boolean(end),
                    cx.number(kind_code(kind)),
                    sens,
                ]
            }
            Event::Data { id, data, end } => {
                let b = crate::host::buffer::make_buffer(cx, data)?;
                alloc::vec![cx.number(2.0), cx.number(f64::from(id)), b, cx.boolean(end)]
            }
            Event::Close { id, code, remote } => alloc::vec![
                cx.number(3.0),
                cx.number(f64::from(id)),
                cx.number(f64::from(code)),
                cx.boolean(remote),
            ],
            Event::Drain { id } => alloc::vec![cx.number(4.0), cx.number(f64::from(id))],
            Event::Settings => alloc::vec![cx.number(5.0)],
            Event::SettingsAck => alloc::vec![cx.number(6.0)],
            Event::Ping { payload, ack } => {
                let b = crate::host::buffer::make_buffer(cx, payload.to_vec())?;
                alloc::vec![cx.number(7.0), b, cx.boolean(ack)]
            }
            Event::Goaway { code, last, data } => {
                let b = crate::host::buffer::make_buffer(cx, data)?;
                alloc::vec![
                    cx.number(8.0),
                    cx.number(f64::from(code)),
                    cx.number(f64::from(last)),
                    b,
                ]
            }
            Event::Error { code, msg } => {
                let m = cx.string(msg);
                alloc::vec![cx.number(9.0), cx.number(f64::from(code)), m]
            }
            Event::Push { parent, id, fields } => {
                let (flat, sens) = header_list(cx, &fields);
                alloc::vec![
                    cx.number(10.0),
                    cx.number(f64::from(parent)),
                    cx.number(f64::from(id)),
                    flat,
                    sens,
                ]
            }
            Event::AltSvc { id, origin, value } => {
                let o = from_latin1(cx, &origin);
                let v = from_latin1(cx, &value);
                alloc::vec![cx.number(11.0), cx.number(f64::from(id)), o, v]
            }
            Event::Origin { origins } => {
                let list: Vec<NanBox> = origins.iter().map(|o| from_latin1(cx, o)).collect();
                let arr = cx.new_array(list);
                alloc::vec![cx.number(12.0), arr]
            }
            Event::FrameError { id, ty, code } => alloc::vec![
                cx.number(13.0),
                cx.number(f64::from(id)),
                cx.number(f64::from(ty)),
                cx.number(f64::from(code)),
            ],
        };
        let ev = cx.new_array(vals);
        items.push(ev);
    }
    Ok(cx.new_array(items))
}

/// `request(session, flat, sensitive, end)` → the new stream's id, or a
/// string naming why none could open (`"goaway"`, `"ids"`, `"dead"`).
fn request(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let fields = out_fields(cx, arg(a, 1), arg(a, 2))?;
    let end = cx.to_boolean(arg(a, 3));
    let r = s.borrow_mut().request(fields, end);
    Ok(match r {
        Ok(id) => cx.number(f64::from(id)),
        Err(why) => cx.string(why),
    })
}

/// `pushPromise(session, parent, flat, sensitive)` → the promised stream's
/// id, or a string naming why none could be (`"disabled"`, `"closed"`,
/// `"goaway"`, `"ids"`, `"dead"`).
fn push_promise(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let parent = u32_arg(cx, arg(a, 1))?;
    let fields = out_fields(cx, arg(a, 2), arg(a, 3))?;
    let r = s.borrow_mut().push_promise(parent, fields);
    Ok(match r {
        Ok(id) => cx.number(f64::from(id)),
        Err(why) => cx.string(why),
    })
}

/// `altsvc(session, id, origin, value)`.
fn altsvc(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let origin = latin1(cx, arg(a, 2))?;
    let value = latin1(cx, arg(a, 3))?;
    s.borrow_mut().altsvc(id, &origin, &value);
    Ok(cx.undefined())
}

/// `origin(session, [origin, ...])`.
fn origin(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let list = arg(a, 1);
    let mut origins = Vec::new();
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let v = cx.array_get(list, i);
        origins.push(latin1(cx, v)?);
    }
    s.borrow_mut().origin(&origins);
    Ok(cx.undefined())
}

/// `consume(session, id, n)`: the stream's reader took `n` octets.
fn consume(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let n = u32_arg(cx, arg(a, 2))?;
    s.borrow_mut().consume(id, n);
    Ok(cx.undefined())
}

/// `headers(session, id, flat, sensitive, end)` → whether it was sent.
fn headers(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let fields = out_fields(cx, arg(a, 2), arg(a, 3))?;
    let end = cx.to_boolean(arg(a, 4));
    let ok = s.borrow_mut().send_headers(id, fields, end);
    Ok(cx.boolean(ok))
}

/// `trailers(session, id, flat, sensitive)` → whether they were queued.
fn trailers(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let fields = out_fields(cx, arg(a, 2), arg(a, 3))?;
    let ok = s.borrow_mut().send_trailers(id, fields);
    Ok(cx.boolean(ok))
}

/// `data(session, id, bytes, end)` → `false` (queued for the next `send`;
/// a drain event follows once it is all framed), `true` (nothing to queue),
/// `null` (the stream is gone or ended).
fn data(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let bytes = cx.copy_bytes(arg(a, 2)).unwrap_or_default();
    let end = cx.to_boolean(arg(a, 3));
    let r = s.borrow_mut().send_data(id, bytes, end);
    Ok(match r {
        Some(b) => cx.boolean(b),
        None => cx.null(),
    })
}

/// `send(session)`: frames the queued data, END_STREAMs and trailers (the
/// embedder's scheduled write).
fn send(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    s.borrow_mut().send();
    Ok(cx.undefined())
}

/// `sendPending(session)` → whether a [`send`] has something to frame.
fn send_pending(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let p = s.borrow().send_pending();
    Ok(cx.boolean(p))
}

/// `rst(session, id, code)`.
fn rst(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let code = u32_arg(cx, arg(a, 2))?;
    s.borrow_mut().rst(id, code);
    Ok(cx.undefined())
}

/// `ping(session, payload8)`.
fn ping(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let b = cx.copy_bytes(arg(a, 1)).unwrap_or_default();
    let mut p = [0u8; 8];
    for (d, v) in p.iter_mut().zip(b) {
        *d = v;
    }
    s.borrow_mut().ping(p);
    Ok(cx.undefined())
}

/// `goaway(session, code, lastId | -1, data)`.
fn goaway(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let code = u32_arg(cx, arg(a, 1))?;
    let last = cx.to_number(arg(a, 2))?;
    let last = (last >= 0.0).then_some(last as u32);
    let d = cx.copy_bytes(arg(a, 3)).unwrap_or_default();
    s.borrow_mut().goaway(code, last, &d);
    Ok(cx.undefined())
}

/// `settings(session, partial)`: sends the changed settings.
fn settings(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    // (Merged over the latest we sent, acknowledged or not.)
    let base = s.borrow().latest_local_settings();
    let new = settings_from(cx, base, arg(a, 1))?;
    let custom = custom_from(cx, arg(a, 1))?;
    s.borrow_mut().send_settings(new, false, &custom);
    Ok(cx.undefined())
}

/// `localSettings(session)` / `remoteSettings(session)`.
fn local_settings(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let (v, custom) = {
        let s = s.borrow();
        (s.local_settings(), s.local_custom().to_vec())
    };
    let o = settings_obj(cx, v);
    if !custom.is_empty() {
        let c = custom_obj(cx, &custom);
        cx.set(o, "customSettings", c);
    }
    Ok(o)
}

fn remote_settings(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let (v, custom) = {
        let s = s.borrow();
        (s.remote_settings(), s.remote_custom().to_vec())
    };
    let o = settings_obj(cx, v);
    if !custom.is_empty() {
        let c = custom_obj(cx, &custom);
        cx.set(o, "customSettings", c);
    }
    Ok(o)
}

/// `state(session)` → Node's `session.state` numbers (plus
/// `pendingSettingsAck`, `goawayReceived`, `streams`, `dead`).
fn state(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let s = s.borrow();
    let o = cx.new_object();
    let nums: [(&str, f64); 12] = [
        ("effectiveLocalWindowSize", s.conn_recv_target() as f64),
        ("effectiveRecvDataLength", f64::from(s.conn_recv_unacked())),
        ("nextStreamID", f64::from(s.next_stream_id())),
        ("localWindowSize", s.conn_recv_window() as f64),
        ("lastProcStreamID", f64::from(s.last_proc_id())),
        ("remoteWindowSize", s.conn_send_window() as f64),
        ("outboundQueueSize", s.queued() as f64),
        ("deflateDynamicTableSize", s.deflate_table_size() as f64),
        ("inflateDynamicTableSize", s.inflate_table_size() as f64),
        ("pendingSettingsAck", s.pending_settings_acks() as f64),
        (
            "goawayReceived",
            s.goaway_received().map_or(-1.0, f64::from),
        ),
        ("streams", s.stream_count() as f64),
    ];
    for (k, v) in nums {
        let n = cx.number(v);
        cx.set(o, k, n);
    }
    let d = cx.boolean(s.is_dead());
    cx.set(o, "dead", d);
    let m = cx.number(s.memory() as f64);
    cx.set(o, "memory", m);
    let sv = cx.boolean(s.is_server());
    cx.set(o, "server", sv);
    Ok(o)
}

/// `streamState(session, id)` → `{ state, localWindowSize, remoteWindowSize,
/// queued }` or `null`.
fn stream_state(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let id = u32_arg(cx, arg(a, 1))?;
    let Some((st, send, recv, queued)) = s.borrow().stream_info(id) else {
        return Ok(cx.null());
    };
    let o = cx.new_object();
    let vals: [(&str, f64); 4] = [
        ("state", f64::from(st)),
        ("localWindowSize", recv as f64),
        ("remoteWindowSize", send as f64),
        ("queued", queued as f64),
    ];
    for (k, v) in vals {
        let n = cx.number(v);
        cx.set(o, k, n);
    }
    Ok(o)
}

/// `setLocalWindowSize(session, size)`.
fn set_local_window_size(cx: &mut Ctx<'_>, a: &[NanBox]) -> R {
    let s = session(cx, arg(a, 0))?;
    let n = u32_arg(cx, arg(a, 1))?;
    s.borrow_mut().set_local_window_size(n);
    Ok(cx.undefined())
}

/// Installs the primitives as the `http2` object of the module registry's
/// host object `h`.
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    let prims: [(&str, Prim); 22] = [
        ("send", send),
        ("sendPending", send_pending),
        ("pushPromise", push_promise),
        ("altsvc", altsvc),
        ("origin", origin),
        ("consume", consume),
        ("create", create),
        ("receive", receive),
        ("take", take),
        ("request", request),
        ("headers", headers),
        ("trailers", trailers),
        ("data", data),
        ("rst", rst),
        ("ping", ping),
        ("goaway", goaway),
        ("settings", settings),
        ("localSettings", local_settings),
        ("remoteSettings", remote_settings),
        ("state", state),
        ("streamState", stream_state),
        ("setLocalWindowSize", set_local_window_size),
    ];
    let obj = cx.new_object();
    for (name, f) in prims {
        let v = cx.register_fn(name, 0, move |cx, _t, args| f(cx, args));
        cx.set(obj, name, v);
    }
    cx.set(NanBox::handle(h.to_raw()), "http2", obj);
}
