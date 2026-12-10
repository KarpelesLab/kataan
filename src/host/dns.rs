//! A small DNS stub resolver for `node:dns`'s query functions (`resolve*`,
//! `reverse`, `Resolver`) — ROADMAP §4.5.
//!
//! Node runs these through c-ares; here each query is an RFC 1035 message
//! sent over UDP (`std::net::UdpSocket`) on a thread of its own, so a slow
//! or silent server never blocks the event loop or the I/O pool. The
//! servers are tried in order, each `tries` times with `timeout` per
//! attempt; a truncated answer is asked again over TCP. Replies are
//! matched by id and question, and parsed with name decompression into
//! [`Record`]s (A, AAAA, CNAME, NS, PTR, MX, TXT, SRV, SOA, CAA, NAPTR),
//! which the JavaScript side (`js/dns.js`) shapes as Node does.
//!
//! The system's name servers come from `/etc/resolv.conf` on Unix. Windows
//! keeps its resolver configuration in the registry, which std cannot read
//! without OS bindings; there (and wherever no server is configured) the
//! default is `127.0.0.1`, c-ares' own fallback — `dns.setServers` /
//! `Resolver#setServers` choose others.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use crate::nanbox::NanBox;
use crate::nbexec::Ctx;

/// Record types by their wire numbers.
const T_A: u16 = 1;
const T_NS: u16 = 2;
const T_CNAME: u16 = 5;
const T_SOA: u16 = 6;
const T_PTR: u16 = 12;
const T_MX: u16 = 15;
const T_TXT: u16 = 16;
const T_AAAA: u16 = 28;
const T_SRV: u16 = 33;
const T_NAPTR: u16 = 35;
const T_ANY: u16 = 255;
const T_CAA: u16 = 257;

/// The record type named `name` (`"A"`, `"MX"`, ...).
pub(super) fn type_code(name: &str) -> Option<u16> {
    Some(match name {
        "A" => T_A,
        "AAAA" => T_AAAA,
        "ANY" => T_ANY,
        "CAA" => T_CAA,
        "CNAME" => T_CNAME,
        "MX" => T_MX,
        "NAPTR" => T_NAPTR,
        "NS" => T_NS,
        "PTR" => T_PTR,
        "SOA" => T_SOA,
        "SRV" => T_SRV,
        "TXT" => T_TXT,
        _ => return None,
    })
}

fn type_name(t: u16) -> &'static str {
    match t {
        T_A => "A",
        T_AAAA => "AAAA",
        T_CAA => "CAA",
        T_CNAME => "CNAME",
        T_MX => "MX",
        T_NAPTR => "NAPTR",
        T_NS => "NS",
        T_PTR => "PTR",
        T_SOA => "SOA",
        T_SRV => "SRV",
        T_TXT => "TXT",
        _ => "",
    }
}

/// A resource record's data.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rdata {
    A(Ipv4Addr),
    Aaaa(Ipv6Addr),
    /// CNAME, NS and PTR: a domain name.
    Name(String),
    Mx {
        preference: u16,
        exchange: String,
    },
    Txt(Vec<Vec<u8>>),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Soa {
        mname: String,
        rname: String,
        serial: u32,
        refresh: u32,
        retry: u32,
        expire: u32,
        minimum: u32,
    },
    Caa {
        flags: u8,
        tag: String,
        value: Vec<u8>,
    },
    Naptr {
        order: u16,
        preference: u16,
        flags: Vec<u8>,
        service: Vec<u8>,
        regexp: Vec<u8>,
        replacement: String,
    },
    /// A type this resolver does not decode.
    Other,
}

/// One answer record.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Record {
    pub rtype: u16,
    pub ttl: u32,
    pub data: Rdata,
}

/// A failed query, by c-ares' (Node's) error code.
pub(super) type QueryError = &'static str;

/// A parsed reply: its answers and whether it was truncated, or the error
/// its response code means.
pub(super) type Reply = Result<(Vec<Record>, bool), QueryError>;

/// `name` as a query name, or `EBADNAME`.
fn encode_name(name: &str, out: &mut Vec<u8>) -> Result<(), QueryError> {
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.len() > 253 {
        return Err("EBADNAME");
    }
    if !trimmed.is_empty() {
        for label in trimmed.split('.') {
            if label.is_empty() || label.len() > 63 {
                return Err("EBADNAME");
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    Ok(())
}

/// A standard query (recursion desired) for `name` / `qtype` with `id`.
pub(super) fn build_query(id: u16, name: &str, qtype: u16) -> Result<Vec<u8>, QueryError> {
    let mut q = Vec::with_capacity(32 + name.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00]); // RD
    q.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // QD=1
    encode_name(name, &mut q)?;
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&[0, 1]); // IN
    Ok(q)
}

/// A reader over a DNS message, for names with compression pointers.
struct Msg<'a> {
    b: &'a [u8],
}

impl Msg<'_> {
    fn u8(&self, at: usize) -> Option<u8> {
        self.b.get(at).copied()
    }
    fn u16(&self, at: usize) -> Option<u16> {
        Some(u16::from_be_bytes([self.u8(at)?, self.u8(at + 1)?]))
    }
    fn u32(&self, at: usize) -> Option<u32> {
        Some(u32::from_be_bytes([
            self.u8(at)?,
            self.u8(at + 1)?,
            self.u8(at + 2)?,
            self.u8(at + 3)?,
        ]))
    }

    /// The name at `at` (dotted, no trailing dot) and the offset after it in
    /// place (pointers followed, with a bound against loops).
    fn name(&self, mut at: usize) -> Option<(String, usize)> {
        let mut out = String::new();
        let mut end = None;
        let mut hops = 0;
        loop {
            let len = self.u8(at)?;
            match len & 0xc0 {
                0x00 => {
                    if len == 0 {
                        return Some((out, end.unwrap_or(at + 1)));
                    }
                    let label = self.b.get(at + 1..at + 1 + usize::from(len))?;
                    if !out.is_empty() {
                        out.push('.');
                    }
                    for &c in label {
                        // (Dots and odd bytes inside a label, escaped as
                        // c-ares prints them.)
                        if c == b'.' || c == b'\\' {
                            out.push('\\');
                            out.push(char::from(c));
                        } else if c.is_ascii_graphic() {
                            out.push(char::from(c));
                        } else {
                            out.push_str(&alloc::format!("\\{c:03}"));
                        }
                    }
                    at += 1 + usize::from(len);
                }
                0xc0 => {
                    let ptr = usize::from(self.u16(at)? & 0x3fff);
                    if end.is_none() {
                        end = Some(at + 2);
                    }
                    hops += 1;
                    if hops > 64 {
                        return None;
                    }
                    at = ptr;
                }
                _ => return None,
            }
        }
    }

    /// The character-strings filling `[at, end)`.
    fn strings(&self, mut at: usize, end: usize) -> Option<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        while at < end {
            let n = usize::from(self.u8(at)?);
            out.push(self.b.get(at + 1..at + 1 + n)?.to_vec());
            at += 1 + n;
        }
        Some(out)
    }

    /// One character-string at `at` and the offset after it.
    fn string(&self, at: usize) -> Option<(Vec<u8>, usize)> {
        let n = usize::from(self.u8(at)?);
        Some((self.b.get(at + 1..at + 1 + n)?.to_vec(), at + 1 + n))
    }

    fn rdata(&self, rtype: u16, at: usize, len: usize) -> Option<Rdata> {
        let end = at + len;
        if end > self.b.len() {
            return None;
        }
        Some(match rtype {
            T_A if len == 4 => Rdata::A(Ipv4Addr::new(
                self.b[at],
                self.b[at + 1],
                self.b[at + 2],
                self.b[at + 3],
            )),
            T_AAAA if len == 16 => {
                let mut o = [0u8; 16];
                o.copy_from_slice(&self.b[at..end]);
                Rdata::Aaaa(Ipv6Addr::from(o))
            }
            T_CNAME | T_NS | T_PTR => Rdata::Name(self.name(at)?.0),
            T_MX => Rdata::Mx {
                preference: self.u16(at)?,
                exchange: self.name(at + 2)?.0,
            },
            T_TXT => Rdata::Txt(self.strings(at, end)?),
            T_SRV => Rdata::Srv {
                priority: self.u16(at)?,
                weight: self.u16(at + 2)?,
                port: self.u16(at + 4)?,
                target: self.name(at + 6)?.0,
            },
            T_SOA => {
                let (mname, p) = self.name(at)?;
                let (rname, p) = self.name(p)?;
                Rdata::Soa {
                    mname,
                    rname,
                    serial: self.u32(p)?,
                    refresh: self.u32(p + 4)?,
                    retry: self.u32(p + 8)?,
                    expire: self.u32(p + 12)?,
                    minimum: self.u32(p + 16)?,
                }
            }
            T_CAA => {
                let flags = self.u8(at)?;
                let tl = usize::from(self.u8(at + 1)?);
                let tag = self.b.get(at + 2..at + 2 + tl)?;
                Rdata::Caa {
                    flags,
                    tag: String::from_utf8_lossy(tag).into_owned(),
                    value: self.b.get(at + 2 + tl..end)?.to_vec(),
                }
            }
            T_NAPTR => {
                let order = self.u16(at)?;
                let preference = self.u16(at + 2)?;
                let (flags, p) = self.string(at + 4)?;
                let (service, p) = self.string(p)?;
                let (regexp, p) = self.string(p)?;
                let (replacement, _) = self.name(p)?;
                Rdata::Naptr {
                    order,
                    preference,
                    flags,
                    service,
                    regexp,
                    replacement,
                }
            }
            _ => Rdata::Other,
        })
    }
}

/// Parses the reply `b` to query `id` for (`name`, `qtype`): the answer
/// records, or the error its response code means. `None`: not a reply to
/// this query (ignored).
pub(super) fn parse_reply(b: &[u8], id: u16, name: &str, qtype: u16) -> Option<Reply> {
    let m = Msg { b };
    if m.u16(0)? != id {
        return None;
    }
    let flags = m.u16(2)?;
    if flags & 0x8000 == 0 {
        return None; // not a response
    }
    let qd = m.u16(4)?;
    let an = m.u16(6)?;
    let mut at = 12;
    for _ in 0..qd {
        let (qn, p) = m.name(at)?;
        let qt = m.u16(p)?;
        if qt != qtype || !qn.eq_ignore_ascii_case(name.strip_suffix('.').unwrap_or(name)) {
            return None;
        }
        at = p + 4;
    }
    let truncated = flags & 0x0200 != 0;
    match flags & 0x000f {
        0 => {}
        1 => return Some(Err("EFORMERR")),
        2 => return Some(Err("ESERVFAIL")),
        3 => return Some(Err("ENOTFOUND")),
        4 => return Some(Err("ENOTIMP")),
        5 => return Some(Err("EREFUSED")),
        _ => return Some(Err("EBADRESP")),
    }
    let mut out = Vec::new();
    for _ in 0..an {
        let Some((_, p)) = m.name(at) else {
            return Some(Err("EBADRESP"));
        };
        let (Some(rtype), Some(ttl), Some(len)) = (m.u16(p), m.u32(p + 4), m.u16(p + 8)) else {
            return Some(Err("EBADRESP"));
        };
        let len = usize::from(len);
        let Some(data) = m.rdata(rtype, p + 10, len) else {
            return Some(Err("EBADRESP"));
        };
        out.push(Record { rtype, ttl, data });
        at = p + 10 + len;
    }
    Some(Ok((out, truncated)))
}

/// A query id from std's randomly seeded hasher (an unpredictable id is
/// the stub resolver's defence against spoofed replies).
fn random_id() -> u16 {
    use core::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    h.finish() as u16
}

/// One attempt over UDP: `Ok(None)` on a timeout.
fn ask_udp(
    server: SocketAddr,
    query: &[u8],
    id: u16,
    name: &str,
    qtype: u16,
    timeout: Duration,
) -> io::Result<Option<Reply>> {
    let bind: SocketAddr = if server.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let sock = UdpSocket::bind(bind)?;
    sock.connect(server)?;
    sock.send(query)?;
    let deadline = Instant::now() + timeout;
    let mut buf = alloc::vec![0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        sock.set_read_timeout(Some(left))?;
        match sock.recv(&mut buf) {
            Ok(n) => {
                if let Some(r) = parse_reply(&buf[..n], id, name, qtype) {
                    return Ok(Some(r));
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The query again over TCP (after a truncated UDP answer).
fn ask_tcp(
    server: SocketAddr,
    query: &[u8],
    id: u16,
    name: &str,
    qtype: u16,
    timeout: Duration,
) -> io::Result<Option<Reply>> {
    let mut s = TcpStream::connect_timeout(&server, timeout)?;
    s.set_read_timeout(Some(timeout))?;
    s.set_write_timeout(Some(timeout))?;
    let mut framed = Vec::with_capacity(query.len() + 2);
    framed.extend_from_slice(&(query.len() as u16).to_be_bytes());
    framed.extend_from_slice(query);
    s.write_all(&framed)?;
    let mut len = [0u8; 2];
    s.read_exact(&mut len)?;
    let mut buf = alloc::vec![0u8; usize::from(u16::from_be_bytes(len))];
    s.read_exact(&mut buf)?;
    Ok(parse_reply(&buf, id, name, qtype))
}

/// Resolves (`name`, `qtype`) against `servers`: every server in turn,
/// `tries` rounds, `timeout` per attempt.
pub(super) fn query(
    name: &str,
    qtype: u16,
    servers: &[SocketAddr],
    timeout: Duration,
    tries: u32,
) -> Result<Vec<Record>, QueryError> {
    let id = random_id();
    let q = build_query(id, name, qtype)?;
    if servers.is_empty() {
        return Err("ECONNREFUSED");
    }
    let mut last: QueryError = "ETIMEOUT";
    for _ in 0..tries.max(1) {
        for &server in servers {
            match ask_udp(server, &q, id, name, qtype, timeout) {
                Ok(Some(Ok((records, false)))) => return Ok(records),
                Ok(Some(Ok((records, true)))) => {
                    return match ask_tcp(server, &q, id, name, qtype, timeout) {
                        Ok(Some(Ok((r, _)))) => Ok(r),
                        Ok(Some(Err(e))) => Err(e),
                        _ => Ok(records),
                    };
                }
                // (A server's error answer is final, as in c-ares.)
                Ok(Some(Err(e))) => return Err(e),
                Ok(None) => last = "ETIMEOUT",
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => last = "ECONNREFUSED",
                Err(_) => last = "ECONNREFUSED",
            }
        }
    }
    Err(last)
}

/// The name servers of `/etc/resolv.conf` (port 53), else `127.0.0.1`.
pub(super) fn system_servers() -> Vec<SocketAddr> {
    let mut out = Vec::new();
    #[cfg(unix)]
    if let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") {
        out = parse_resolv_conf(&text);
    }
    if out.is_empty() {
        out.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 53));
    }
    out
}

/// The `nameserver` lines of a resolv.conf (a zone index on a link-local
/// IPv6 address is dropped: std cannot parse it). Read on Unix only; the
/// parser is unit-tested everywhere.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let mut words = line.split_whitespace();
        if words.next() != Some("nameserver") {
            continue;
        }
        let Some(addr) = words.next() else { continue };
        let addr = addr.split('%').next().unwrap_or(addr);
        if let Ok(ip) = addr.parse::<IpAddr>() {
            out.push(SocketAddr::new(ip, 53));
        }
    }
    out
}

/// The `in-addr.arpa` / `ip6.arpa` name for `ip`.
pub(super) fn reverse_name(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            alloc::format!("{}.{}.{}.{}.in-addr.arpa", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(v) => {
            let mut s = String::new();
            for b in v.octets().iter().rev() {
                s.push_str(&alloc::format!("{:x}.{:x}.", b & 0xf, b >> 4));
            }
            s.push_str("ip6.arpa");
            s
        }
    }
}

// ------------------------------------------------------------- JS glue

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

/// A record as the object `js/dns.js` shapes: `{ type, ttl, ... }`.
fn record_value(cx: &mut Ctx<'_>, r: &Record) -> NanBox {
    let o = cx.new_object();
    let t = cx.string(type_name(r.rtype));
    cx.set(o, "type", t);
    cx.set(o, "ttl", NanBox::number(f64::from(r.ttl)));
    let put = |cx: &mut Ctx<'_>, k: &str, v: &str| {
        let s = cx.string(v);
        cx.set(o, k, s);
    };
    match &r.data {
        Rdata::A(a) => put(cx, "address", &a.to_string()),
        Rdata::Aaaa(a) => put(cx, "address", &a.to_string()),
        Rdata::Name(n) => put(cx, "value", n),
        Rdata::Mx {
            preference,
            exchange,
        } => {
            put(cx, "exchange", exchange);
            cx.set(o, "priority", NanBox::number(f64::from(*preference)));
        }
        Rdata::Txt(parts) => {
            let list: Vec<NanBox> = parts.iter().map(|p| cx.string(&latin1(p))).collect();
            let a = cx.new_array(list);
            cx.set(o, "entries", a);
        }
        Rdata::Srv {
            priority,
            weight,
            port,
            target,
        } => {
            put(cx, "name", target);
            cx.set(o, "port", NanBox::number(f64::from(*port)));
            cx.set(o, "priority", NanBox::number(f64::from(*priority)));
            cx.set(o, "weight", NanBox::number(f64::from(*weight)));
        }
        Rdata::Soa {
            mname,
            rname,
            serial,
            refresh,
            retry,
            expire,
            minimum,
        } => {
            put(cx, "nsname", mname);
            put(cx, "hostmaster", rname);
            for (k, v) in [
                ("serial", serial),
                ("refresh", refresh),
                ("retry", retry),
                ("expire", expire),
                ("minttl", minimum),
            ] {
                cx.set(o, k, NanBox::number(f64::from(*v)));
            }
        }
        Rdata::Caa { flags, tag, value } => {
            cx.set(o, "critical", NanBox::number(f64::from(*flags)));
            put(cx, "tag", tag);
            put(cx, "value", &latin1(value));
        }
        Rdata::Naptr {
            order,
            preference,
            flags,
            service,
            regexp,
            replacement,
        } => {
            put(cx, "flags", &latin1(flags));
            put(cx, "service", &latin1(service));
            put(cx, "regexp", &latin1(regexp));
            put(cx, "replacement", replacement);
            cx.set(o, "order", NanBox::number(f64::from(*order)));
            cx.set(o, "preference", NanBox::number(f64::from(*preference)));
        }
        Rdata::Other => {}
    }
    o
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

/// `dnsQuery(name, type, servers, timeoutMs, tries, onDone)` — runs the
/// query on a thread of its own; `onDone(code | null, records)`. `servers`
/// is a list of `[address, port]`. Returns the query's event-source id (a
/// cancelled query's source is unref'd so it no longer holds the loop).
pub(super) fn dns_query(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let name = cx.to_string(arg(args, 0))?;
    let tname = cx.to_string(arg(args, 1))?;
    let Some(qtype) = type_code(&tname) else {
        return Err(cx.type_error("unknown record type"));
    };
    let list = arg(args, 2);
    let mut servers = Vec::new();
    for i in 0..cx.array_len(list).unwrap_or(0) {
        let pair = cx.array_get(list, i);
        let a = cx.array_get(pair, 0);
        let a = cx.to_string(a)?;
        let p = cx.array_get(pair, 1);
        let p = cx.to_number(p)? as u16;
        if let Ok(ip) = a.parse::<IpAddr>() {
            servers.push(SocketAddr::new(ip, p));
        }
    }
    let ms = cx.to_number(arg(args, 3)).unwrap_or(2000.0);
    let timeout = Duration::from_millis(if ms > 0.0 { ms as u64 } else { 2000 });
    let tries = cx.to_number(arg(args, 4)).unwrap_or(4.0).max(1.0) as u32;
    let slot = cx.persist(arg(args, 5));
    let mut done = Some(
        move |cx: &mut Ctx<'_>, r: Result<Vec<Record>, QueryError>| {
            let f = cx.persistent(slot);
            cx.release_persistent(slot);
            let call = match r {
                Ok(records) => {
                    let list: Vec<NanBox> = records.iter().map(|r| record_value(cx, r)).collect();
                    let a = cx.new_array(list);
                    alloc::vec![NanBox::null(), a]
                }
                Err(code) => alloc::vec![cx.string(code)],
            };
            Ok(Some(super::timers::JobCall::new(f, call)))
        },
    );
    let sender = super::timers::open_source_job_as(cx, "QUERYWRAP", move |cx, ev| match ev {
        super::timers::SourceEvent::Data(b) => {
            match (b.downcast::<Result<Vec<Record>, QueryError>>(), done.take()) {
                (Ok(v), Some(d)) => d(cx, *v),
                _ => Ok(None),
            }
        }
        super::timers::SourceEvent::Closed => Ok(None),
    });
    let id = sender.id();
    let fallback = sender.clone();
    let started = std::thread::Builder::new()
        .name("kataan-dns".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let r = query(&name, qtype, &servers, timeout, tries);
            sender.send(Box::new(r));
        });
    if started.is_err() {
        fallback.send(Box::new(Err::<Vec<Record>, QueryError>("ENOMEM")));
    }
    Ok(NanBox::number(id as f64))
}

/// `dnsSystemServers()` — `[[address, port], ...]` from the system
/// configuration.
pub(super) fn dns_system_servers(cx: &mut Ctx<'_>, _args: &[NanBox]) -> Result<NanBox, NanBox> {
    let list: Vec<NanBox> = system_servers()
        .into_iter()
        .map(|a| {
            let ip = cx.string(&a.ip().to_string());
            cx.new_array(alloc::vec![ip, NanBox::number(f64::from(a.port()))])
        })
        .collect();
    Ok(cx.new_array(list))
}

/// `dnsReverseName(ip)` — the PTR query name for an IP literal, or `null`.
pub(super) fn dns_reverse_name(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let s = cx.to_string(arg(args, 0))?;
    match s.parse::<IpAddr>() {
        Ok(ip) => Ok(cx.string(&reverse_name(ip))),
        Err(_) => Ok(NanBox::null()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_wire_format() {
        let q = build_query(0x1234, "example.com", T_MX).unwrap();
        assert_eq!(
            q,
            [
                0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 7, b'e', b'x', b'a', b'm', b'p', b'l',
                b'e', 3, b'c', b'o', b'm', 0, 0, 15, 0, 1
            ]
        );
        assert_eq!(build_query(1, &"a".repeat(64), T_A), Err("EBADNAME"));
        assert_eq!(build_query(1, "a..b", T_A), Err("EBADNAME"));
    }

    #[test]
    fn reply_with_compression() {
        // A reply to example.com/A: one CNAME (compressed) and one A record.
        let mut r = build_query(7, "example.com", T_A).unwrap();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = 2; // AN=2
        r.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 6]);
        r.extend_from_slice(&[3, b'w', b'w', b'w', 0xc0, 12]);
        r.extend_from_slice(&[0xc0, 29, 0, 1, 0, 1, 0, 0, 1, 0, 0, 4, 10, 0, 0, 1]);
        let (recs, tc) = parse_reply(&r, 7, "example.com", T_A).unwrap().unwrap();
        assert!(!tc);
        assert_eq!(recs[0].data, Rdata::Name("www.example.com".into()));
        assert_eq!(recs[1].data, Rdata::A(Ipv4Addr::new(10, 0, 0, 1)));
        assert_eq!(recs[1].ttl, 256);
        // Another id or question: not ours.
        assert!(parse_reply(&r, 8, "example.com", T_A).is_none());
        assert!(parse_reply(&r, 7, "example.org", T_A).is_none());
        // NXDOMAIN.
        r[3] = 0x83;
        assert_eq!(
            parse_reply(&r, 7, "example.com", T_A),
            Some(Err("ENOTFOUND"))
        );
    }

    #[test]
    fn resolv_conf_and_reverse_names() {
        let s = parse_resolv_conf(
            "# comment\nnameserver 192.0.2.1\nsearch x\nnameserver fe80::1%eth0\nnameserver ::1\n",
        );
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], "192.0.2.1:53".parse().unwrap());
        assert_eq!(
            reverse_name("192.0.2.5".parse().unwrap()),
            "5.2.0.192.in-addr.arpa"
        );
        assert!(
            reverse_name("2001:db8::1".parse().unwrap())
                .starts_with("1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2.")
        );
    }
}
