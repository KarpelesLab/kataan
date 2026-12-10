//! TCP sockets and servers for `node:net`, TLS for `node:tls` /
//! `node:https`, and `dns.lookup` — ROADMAP §4.5.
//!
//! Everything here is std sockets (no `unsafe`, no libc) on threads that
//! complete into the event loop through sources
//! ([`super::timers::open_source`]):
//!
//! - a **connection** owns two threads: a *reader* (which first resolves and
//!   connects, for a client, and runs the TLS handshake when there is one)
//!   that reads a chunk, posts it, and waits for a **credit** before reading
//!   the next — the JavaScript socket grants credits while its readable
//!   buffer is under the high-water mark, so a paused socket stops reading
//!   and TCP flow control pushes back on the peer — and a *writer* draining
//!   a queue the loop thread fills. A write is accepted at once while less
//!   than [`WRITE_HIGH`] bytes are queued; above it the JavaScript side holds
//!   the write's callback until the writer has drained the queue to
//!   [`WRITE_LOW`] (a `drain` event), which is what makes `socket.write`
//!   return `false` under backpressure;
//! - a **server** owns one thread blocked in `accept`; accepted connections
//!   wait in a table until the JavaScript side adopts them (`netStart`), so
//!   no byte is read before a `Socket` exists. `close` wakes the thread with
//!   a connection to itself.
//!
//! The threads have small stacks (address space is reserved lazily anyway),
//! so thousands of connections are practical; a readiness reactor
//! (epoll/kqueue/IOCP) needs OS bindings std does not offer without
//! `unsafe`.
//!
//! **TLS** runs `purecrypto`'s sans-IO engine: the handshake on the reader
//! thread, then the engine behind a mutex the reader feeds (outside the
//! lock while blocked in a socket read) and the writer encrypts with. Only
//! the writer ever writes wire bytes, so records leave in sequence order (the
//! reader nudges the writer to flush records the engine queued while
//! reading, such as key updates). Client certificates are verified against
//! purecrypto's embedded CA roots (or the `ca` given); a server needs `key`
//! and `cert` PEMs (RSA, ECDSA or Ed25519 keys).

use super::node::make_buffer;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::nbexec::Ctx;
use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use super::timers::{JobCall, LoopSender, SourceEvent};

/// The largest chunk one socket read delivers.
const READ_CHUNK: usize = 64 * 1024;
/// A write is accepted at once while fewer bytes than this are queued.
const WRITE_HIGH: usize = 64 * 1024;
/// A held write callback is released once the queue drains to this.
const WRITE_LOW: usize = 16 * 1024;
/// Stack size of a plain connection's threads.
const PLAIN_STACK: usize = 128 * 1024;
/// Stack size of a TLS connection's threads (handshake signatures and
/// bignum arithmetic).
const TLS_STACK: usize = 1024 * 1024;

// ------------------------------------------------------------- streams

/// A connected socket: TCP, or (on Unix) a Unix-domain stream socket.
/// Connections of both kinds share the reader / writer / TLS machinery.
enum NetStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl NetStream {
    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
            #[cfg(unix)]
            Self::Unix(s) => s.try_clone().map(Self::Unix),
        }
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            Self::Unix(s) => s.shutdown(how),
        }
    }

    fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nonblocking(on),
            #[cfg(unix)]
            Self::Unix(s) => s.set_nonblocking(on),
        }
    }

    /// `TCP_NODELAY` (nothing to do for a Unix-domain socket).
    fn set_nodelay(&self, on: bool) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nodelay(on),
            #[cfg(unix)]
            Self::Unix(_) => {
                let _ = on;
                Ok(())
            }
        }
    }

    /// The local and peer addresses of a TCP socket (`None` for a
    /// Unix-domain one: Node reports no addresses for those).
    fn ends(&self) -> Option<Ends> {
        match self {
            Self::Tcp(s) => Some((s.local_addr().ok()?, s.peer_addr().ok()?)),
            #[cfg(unix)]
            Self::Unix(_) => None,
        }
    }
}

impl Read for NetStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for NetStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

// ------------------------------------------------------------- errors

/// A socket error, Node-shaped on the loop thread ([`error_value`]).
pub(super) struct NetError {
    pub(super) code: String,
    /// libuv's (negative) error number; 0 for none (TLS errors).
    pub(super) errno: i32,
    pub(super) desc: String,
    /// `connect`, `listen`, `read`, `write`, `getaddrinfo`, or empty (a TLS
    /// error: the message is `desc`).
    pub(super) syscall: &'static str,
    pub(super) address: Option<String>,
    pub(super) port: Option<u16>,
    hostname: Option<String>,
}

impl NetError {
    pub(super) fn io(e: &io::Error, syscall: &'static str) -> Self {
        let (code, errno, desc) = classify(e);
        Self {
            code: code.to_string(),
            errno,
            desc,
            syscall,
            address: None,
            port: None,
            hostname: None,
        }
    }

    pub(super) fn at(mut self, addr: &SocketAddr) -> Self {
        self.address = Some(addr.ip().to_string());
        self.port = Some(addr.port());
        self
    }

    /// The error of an operation on the socket path `path`.
    #[cfg(unix)]
    fn at_path(mut self, path: &str) -> Self {
        self.address = Some(path.to_string());
        self
    }

    pub(super) fn plain(code: &str, desc: &str) -> Self {
        Self {
            code: code.to_string(),
            errno: 0,
            desc: desc.to_string(),
            syscall: "",
            address: None,
            port: None,
            hostname: None,
        }
    }
}

/// libuv's error number for `code` on this platform (negative).
pub(super) fn uv_errno(code: &str) -> i32 {
    #[cfg(windows)]
    let n = match code {
        "ECONNREFUSED" => -4078,
        "ECONNRESET" => -4077,
        "EADDRINUSE" => -4091,
        "EADDRNOTAVAIL" => -4090,
        "EPIPE" => -4047,
        "ETIMEDOUT" => -4039,
        "ECONNABORTED" => -4079,
        "ENOTCONN" => -4053,
        "EHOSTUNREACH" => -4065,
        "ENETUNREACH" => -4062,
        "EACCES" => -4092,
        "EINVAL" => -4071,
        "ENOENT" => -4058,
        "ENOTFOUND" => -3008,
        _ => -4094,
    };
    #[cfg(target_vendor = "apple")]
    let n = match code {
        "ECONNREFUSED" => -61,
        "ECONNRESET" => -54,
        "EADDRINUSE" => -48,
        "EADDRNOTAVAIL" => -49,
        "EPIPE" => -32,
        "ETIMEDOUT" => -60,
        "ECONNABORTED" => -53,
        "ENOTCONN" => -57,
        "EHOSTUNREACH" => -65,
        "ENETUNREACH" => -51,
        "EACCES" => -13,
        "EINVAL" => -22,
        "ENOENT" => -2,
        "ENOTFOUND" => -3008,
        _ => -4094,
    };
    #[cfg(not(any(windows, target_vendor = "apple")))]
    let n = match code {
        "ECONNREFUSED" => -111,
        "ECONNRESET" => -104,
        "EADDRINUSE" => -98,
        "EADDRNOTAVAIL" => -99,
        "EPIPE" => -32,
        "ETIMEDOUT" => -110,
        "ECONNABORTED" => -103,
        "ENOTCONN" => -107,
        "EHOSTUNREACH" => -113,
        "ENETUNREACH" => -101,
        "EACCES" => -13,
        "EINVAL" => -22,
        "ENOENT" => -2,
        "ENOTFOUND" => -3008,
        _ => -4094,
    };
    n
}

/// The libuv code, errno and description of a socket error.
fn classify(e: &io::Error) -> (&'static str, i32, String) {
    use io::ErrorKind as K;
    let (code, desc) = match e.kind() {
        K::ConnectionRefused => ("ECONNREFUSED", "connection refused"),
        K::ConnectionReset => ("ECONNRESET", "connection reset by peer"),
        K::AddrInUse => ("EADDRINUSE", "address already in use"),
        K::AddrNotAvailable => ("EADDRNOTAVAIL", "address not available"),
        K::BrokenPipe => ("EPIPE", "broken pipe"),
        K::TimedOut => ("ETIMEDOUT", "connection timed out"),
        K::ConnectionAborted => ("ECONNABORTED", "software caused connection abort"),
        K::NotConnected => ("ENOTCONN", "socket is not connected"),
        K::HostUnreachable => ("EHOSTUNREACH", "host is unreachable"),
        K::NetworkUnreachable => ("ENETUNREACH", "network is unreachable"),
        K::PermissionDenied => ("EACCES", "permission denied"),
        K::InvalidInput => ("EINVAL", "invalid argument"),
        K::NotFound => ("ENOENT", "no such file or directory"),
        _ => return ("UNKNOWN", -4094, e.to_string()),
    };
    (code, uv_errno(code), desc.to_string())
}

/// The JavaScript error for `e`, with Node's message shape per syscall
/// (`connect ECONNREFUSED 127.0.0.1:1`, `listen EADDRINUSE: address
/// already in use :::80`, `getaddrinfo ENOTFOUND host`, `read ECONNRESET`).
pub(super) fn error_value(cx: &mut Ctx<'_>, e: &NetError) -> NanBox {
    let target = match (&e.address, e.port) {
        (Some(a), Some(p)) => alloc::format!(" {a}:{p}"),
        (Some(a), None) => alloc::format!(" {a}"),
        _ => String::new(),
    };
    let msg = match e.syscall {
        "" => e.desc.clone(),
        "listen" => alloc::format!("listen {}: {}{}", e.code, e.desc, target),
        "getaddrinfo" => alloc::format!(
            "getaddrinfo {} {}",
            e.code,
            e.hostname.as_deref().unwrap_or("")
        ),
        s => alloc::format!("{s} {}{}", e.code, target),
    };
    let err = cx.error(&msg);
    if e.errno != 0 {
        cx.set(err, "errno", NanBox::number(f64::from(e.errno)));
    }
    let c = cx.string(&e.code);
    cx.set(err, "code", c);
    if !e.syscall.is_empty() {
        let s = cx.string(e.syscall);
        cx.set(err, "syscall", s);
    }
    if let Some(h) = &e.hostname {
        let v = cx.string(h);
        cx.set(err, "hostname", v);
    }
    if let Some(a) = &e.address {
        let v = cx.string(a);
        cx.set(err, "address", v);
    }
    if let Some(p) = e.port {
        cx.set(err, "port", NanBox::number(f64::from(p)));
    }
    err
}

/// A TLS engine error as Node / OpenSSL name it.
pub(super) fn tls_error(e: &purecrypto::tls::Error) -> NetError {
    use purecrypto::tls::Error as E;
    let (code, desc) = match e {
        E::UnknownIssuer => (
            "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
            "unable to get local issuer certificate",
        ),
        E::CertificateExpired => ("CERT_HAS_EXPIRED", "certificate has expired"),
        E::CertificateRevoked => ("CERT_REVOKED", "certificate revoked"),
        E::BadCertificate => ("CERT_REJECTED", "certificate rejected"),
        E::CertificateRequired => (
            "ERR_SSL_PEER_DID_NOT_RETURN_A_CERTIFICATE",
            "peer did not return a certificate",
        ),
        E::AlertReceived(a) => {
            use purecrypto::tls::AlertDescription as A;
            // OpenSSL's names for the alerts a peer sends most.
            let (code, desc) = match a {
                A::CertificateRequired => (
                    "ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED",
                    "tlsv13 alert certificate required",
                ),
                A::BadCertificate => (
                    "ERR_SSL_SSLV3_ALERT_BAD_CERTIFICATE",
                    "sslv3 alert bad certificate",
                ),
                A::CertificateExpired => (
                    "ERR_SSL_SSLV3_ALERT_CERTIFICATE_EXPIRED",
                    "sslv3 alert certificate expired",
                ),
                A::CertificateUnknown => (
                    "ERR_SSL_SSLV3_ALERT_CERTIFICATE_UNKNOWN",
                    "sslv3 alert certificate unknown",
                ),
                A::HandshakeFailure => (
                    "ERR_SSL_SSLV3_ALERT_HANDSHAKE_FAILURE",
                    "sslv3 alert handshake failure",
                ),
                A::ProtocolVersion => (
                    "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION",
                    "tlsv1 alert protocol version",
                ),
                A::NoApplicationProtocol => (
                    "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL",
                    "tlsv1 alert no application protocol",
                ),
                A::Unknown(48) => ("ERR_SSL_TLSV1_ALERT_UNKNOWN_CA", "tlsv1 alert unknown ca"),
                other => {
                    return NetError::plain(
                        "ERR_SSL_TLSV1_ALERT",
                        &alloc::format!("TLS alert received from the peer: {other:?}"),
                    );
                }
            };
            return NetError::plain(code, desc);
        }
        other => {
            return NetError::plain(
                "ERR_SSL_HANDSHAKE_FAILURE",
                &alloc::format!("TLS handshake failed: {other:?}"),
            );
        }
    };
    NetError::plain(code, desc)
}

/// A client's certificate verification failure, refined by the chain the
/// server sent and the name it was checked against (OpenSSL's codes).
pub(super) fn cert_error(e: &purecrypto::tls::Error, chain: &[Vec<u8>], host: &str) -> NetError {
    use purecrypto::tls::Error as E;
    use purecrypto::x509::Certificate;
    let self_issued = |der: &Vec<u8>| {
        Certificate::from_der(der.clone()).is_ok_and(|c| {
            matches!((c.subject(), c.issuer()), (Ok(s), Ok(i)) if alloc::format!("{s:?}") == alloc::format!("{i:?}"))
        })
    };
    match e {
        E::UnknownIssuer => {
            let (code, desc) = match chain {
                [leaf] if self_issued(leaf) => {
                    ("DEPTH_ZERO_SELF_SIGNED_CERT", "self-signed certificate")
                }
                [_] | [] => (
                    "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
                    "unable to verify the first certificate",
                ),
                [.., top] if self_issued(top) => (
                    "SELF_SIGNED_CERT_IN_CHAIN",
                    "self-signed certificate in certificate chain",
                ),
                _ => (
                    "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
                    "unable to get local issuer certificate",
                ),
            };
            NetError::plain(code, desc)
        }
        E::BadCertificate => {
            if let Some(leaf) = chain
                .first()
                .and_then(|d| Certificate::from_der(d.clone()).ok())
                && !host.is_empty()
                && !name_matches(&leaf, host)
            {
                let alt = alt_names(&leaf);
                let msg = if host.parse::<IpAddr>().is_ok() {
                    let ips: Vec<&str> = alt
                        .split(", ")
                        .filter_map(|s| s.strip_prefix("IP Address:"))
                        .collect();
                    alloc::format!(
                        "Hostname/IP does not match certificate's altnames: IP: {host} is not in the cert's list: {}",
                        ips.join(", ")
                    )
                } else {
                    alloc::format!(
                        "Hostname/IP does not match certificate's altnames: Host: {host}. is not in the cert's altnames: {alt}"
                    )
                };
                return NetError::plain("ERR_TLS_CERT_ALTNAME_INVALID", &msg);
            }
            tls_error(e)
        }
        _ => tls_error(e),
    }
}

/// The certificate's subject alternative names, as OpenSSL prints them
/// (`DNS:localhost, IP Address:127.0.0.1`).
fn alt_names(c: &purecrypto::x509::Certificate) -> String {
    let mut out: Vec<String> = c
        .subject_alt_names()
        .unwrap_or_default()
        .into_iter()
        .map(|n| alloc::format!("DNS:{n}"))
        .collect();
    for ip in c.subject_alt_ips().unwrap_or_default() {
        let ip = match ip {
            purecrypto::x509::SanIp::V4(b) => IpAddr::from(b),
            purecrypto::x509::SanIp::V6(b) => IpAddr::from(b),
        };
        out.push(alloc::format!("IP Address:{ip}"));
    }
    out.join(", ")
}

/// Whether `host` is one the certificate names (an IP against its IP
/// addresses, a DNS name against its DNS names with one-label wildcards).
fn name_matches(c: &purecrypto::x509::Certificate, host: &str) -> bool {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return c
            .subject_alt_ips()
            .unwrap_or_default()
            .into_iter()
            .any(|s| {
                let s = match s {
                    purecrypto::x509::SanIp::V4(b) => IpAddr::from(b),
                    purecrypto::x509::SanIp::V6(b) => IpAddr::from(b),
                };
                s == ip
            });
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    c.subject_alt_names().unwrap_or_default().iter().any(|n| {
        let n = n.to_ascii_lowercase();
        match n.strip_prefix("*.") {
            Some(rest) => host
                .split_once('.')
                .is_some_and(|(first, tail)| !first.is_empty() && tail == rest),
            None => n == host,
        }
    })
}

// ------------------------------------------------------------- events

/// Addresses of a connected socket: (local, remote).
type Ends = (SocketAddr, SocketAddr);

/// What a negotiated TLS session reports.
pub(super) struct SecureInfo {
    protocol: &'static str,
    alpn: Option<String>,
    cipher: Option<&'static str>,
    /// The peer's leaf certificate (DER).
    peer_cert: Option<Vec<u8>>,
    /// The server name the client asked for (server side).
    servername: Option<String>,
    /// The handshake resumed an earlier session.
    resumed: bool,
    /// The negotiated suite's IANA code.
    cipher_id: Option<u16>,
    /// The key-exchange group.
    group: Option<purecrypto::tls::NamedGroup>,
    /// The peer's whole chain as sent (DER, leaf first).
    chain: Vec<Vec<u8>>,
    /// This side's own leaf certificate, if it presented one.
    own_cert: Option<Vec<u8>>,
}

/// What a connection's threads report.
enum Ev {
    Connect(Box<Ends>),
    /// A Unix-domain socket connected (it has no addresses).
    ConnectPipe,
    Secure(Box<SecureInfo>),
    /// The peer's hello started a handshake (a renegotiation); `true` when
    /// the engine's reply waits for the loop: it is flushed once the
    /// 'handshakestart' handlers ran, and only if the socket still exists.
    HandshakeStart(bool),
    /// A client got a resumable session (its `getSession()` token).
    Session(Vec<u8>),
    Data(Vec<u8>),
    End,
    Drain,
    /// The write side shut down after everything queued was written.
    Finish,
    Error(Box<NetError>),
}

/// The writer thread's queue.
enum WMsg {
    Data(Vec<u8>),
    /// Write whatever records the TLS engine has queued; `true` when
    /// counted in `Shared::flushes` (a destroy waits for it).
    Flush(bool),
    /// Shut the write side down once everything before it is written.
    Shutdown,
    /// The socket was destroyed: close it once what is queued before this
    /// is written (as far as the kernel takes it at once).
    Close,
}

/// What both the loop thread and a connection's threads see.
struct Shared {
    /// A handle on the socket for the loop thread (`setNoDelay`,
    /// `destroy`), once connected; `dead` once destroyed.
    ctl: Mutex<(Option<NetStream>, bool)>,
    /// Bytes queued for the writer and not yet written.
    out: AtomicUsize,
    /// Counted TLS flushes (a handshake's last flight) queued for the
    /// writer and not yet written.
    flushes: AtomicUsize,
    /// Whether the loop side waits for a `Drain`.
    want_drain: AtomicBool,
    /// The reader has seen the end of the peer's data.
    read_done: AtomicBool,
    /// The writer is inside a socket write (it may block there).
    writing: AtomicBool,
    /// The writer thread is done (set under the `ctl` lock).
    writer_done: AtomicBool,
    /// The TLS engine once the handshake is done (keying-material exports).
    tls: std::sync::OnceLock<Arc<Tls>>,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ctl: Mutex::new((None, false)),
            out: AtomicUsize::new(0),
            flushes: AtomicUsize::new(0),
            want_drain: AtomicBool::new(false),
            read_done: AtomicBool::new(false),
            writing: AtomicBool::new(false),
            writer_done: AtomicBool::new(false),
            tls: std::sync::OnceLock::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Option<NetStream>, bool)> {
        self.ctl
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn dead(&self) -> bool {
        self.lock().1
    }

    /// Records the connected stream; `false` if the socket was destroyed
    /// meanwhile (the stream is then shut down).
    fn attach(&self, s: &NetStream) -> bool {
        let mut g = self.lock();
        if g.1 {
            let _ = s.shutdown(Shutdown::Both);
            return false;
        }
        g.0 = s.try_clone().ok();
        true
    }
}

/// The loop thread's side of a connection.
struct Sock {
    tx: Option<Sender<WMsg>>,
    credit: Option<Sender<()>>,
    shared: Arc<Shared>,
}

/// An accepted connection waiting to be adopted.
struct Accepted {
    stream: NetStream,
    /// Local and remote addresses (TCP only).
    ends: Option<Ends>,
}

/// A listening server's control.
struct ServerCtl {
    closed: Arc<AtomicBool>,
    /// Where to connect to wake the accepting thread.
    wake: Wake,
}

/// How to wake a server's accepting thread: a connection to itself.
enum Wake {
    Tcp(SocketAddr),
    /// A Unix-domain server's socket path (removed once it is closed, as
    /// libuv does).
    #[cfg(unix)]
    Unix(std::path::PathBuf),
}

std::thread_local! {
    static SOCKS: RefCell<HashMap<u64, Sock>> = RefCell::new(HashMap::new());
    static ACCEPTED: RefCell<HashMap<u64, Accepted>> = RefCell::new(HashMap::new());
    static SERVERS: RefCell<HashMap<u64, ServerCtl>> = RefCell::new(HashMap::new());
    static CONTEXTS: RefCell<HashMap<u64, Arc<purecrypto::tls::Config>>> = RefCell::new(HashMap::new());
    static NEXT: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

pub(super) fn next_id() -> u64 {
    NEXT.with(|n| {
        n.set(n.get() + 1);
        n.get()
    })
}

// ------------------------------------------------------------- TLS

/// A TLS engine shared by a connection's reader and writer.
struct Tls {
    eng: Mutex<Eng>,
}

pub(super) struct Eng {
    pub(super) conn: purecrypto::tls::Connection,
    /// Wire bytes the engine did not take yet.
    pub(super) pending: Vec<u8>,
    /// This side's own leaf certificate, if it presents one.
    pub(super) own: Option<Vec<u8>>,
    /// The engine is a server's.
    server: bool,
    /// Renegotiations completed as last reported.
    renegotiated: u32,
    /// A renegotiation handshake was in flight as last seen.
    renegotiating: bool,
}

/// What TLS 1.2 renegotiation did since the engine was last asked.
#[derive(Default)]
pub(super) struct Reneg {
    /// A server took a client's hello for a new handshake (Node's
    /// `onhandshakestart`, which its renegotiation limits count).
    pub(super) started: bool,
    /// The session details once one completed (another `'secure'`).
    pub(super) secure: Option<SecureInfo>,
}

impl Tls {
    fn lock(&self) -> std::sync::MutexGuard<'_, Eng> {
        self.eng
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

type TlsResult<T> = Result<T, purecrypto::tls::Error>;

impl Eng {
    pub(super) fn new(
        conn: purecrypto::tls::Connection,
        own: Option<Vec<u8>>,
        server: bool,
    ) -> Self {
        Eng {
            conn,
            pending: Vec::new(),
            own,
            server,
            renegotiated: 0,
            renegotiating: false,
        }
    }

    /// What renegotiation did since the last call. (A server's handshake
    /// starts when it takes the client's hello and lasts at least another
    /// round trip, so sampling after each read sees every one.)
    pub(super) fn reneg(&mut self) -> Reneg {
        let mut r = Reneg::default();
        let now = self.conn.is_renegotiating();
        r.started = self.server && now && !self.renegotiating;
        self.renegotiating = now;
        let count = self.conn.renegotiation_count();
        if count != self.renegotiated {
            self.renegotiated = count;
            r.secure = Some(secure_info(&self.conn, self.own.clone()));
        }
        r
    }

    /// Everything the engine wants to send.
    pub(super) fn take_out(&mut self) -> TlsResult<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let rec = self.conn.pop()?;
            if rec.is_empty() {
                return Ok(out);
            }
            out.extend_from_slice(&rec);
        }
    }

    /// Feeds `wire` to the engine (it may take a prefix per call).
    pub(super) fn feed(&mut self, wire: &[u8]) -> TlsResult<()> {
        self.pending.extend_from_slice(wire);
        let mut taken = 0;
        while taken < self.pending.len() {
            let n = self.conn.feed(&self.pending[taken..])?;
            if n == 0 {
                break;
            }
            taken += n;
        }
        self.pending.drain(..taken);
        Ok(())
    }

    /// All the application data decrypted so far.
    pub(super) fn take_plain(&mut self) -> TlsResult<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let app = self.conn.recv()?;
            if app.is_empty() {
                return Ok(out);
            }
            out.extend_from_slice(&app);
        }
    }
}

/// How a connection speaks.
enum Mode {
    Plain,
    Client(Box<ClientTls>),
    Server(Arc<purecrypto::tls::Config>),
}

/// A TLS client's options.
pub(super) struct ClientTls {
    pub(super) servername: String,
    pub(super) verify: bool,
    /// Trust anchors (DER) replacing the embedded roots.
    ca: Option<Vec<Vec<u8>>>,
    alpn: Vec<Vec<u8>>,
    /// A client certificate chain and its key (mTLS).
    identity: Option<(Vec<Vec<u8>>, purecrypto::tls::SigningKey)>,
    /// A session to resume (`session` option).
    session: Option<purecrypto::tls::ResumptionSession>,
    /// Versions, groups and suites (`minVersion`, `ecdhCurve`, `ciphers`…).
    tune: super::tls::Tuning,
}

impl ClientTls {
    /// The client's own leaf certificate, if it has one.
    pub(super) fn own_cert(&self) -> Option<Vec<u8>> {
        self.identity.as_ref().and_then(|(c, _)| c.first().cloned())
    }
}

/// purecrypto's embedded CA roots, parsed once per process.
pub(super) fn embedded_roots() -> purecrypto::tls::RootCertStore {
    static ROOTS: std::sync::OnceLock<purecrypto::tls::RootCertStore> = std::sync::OnceLock::new();
    ROOTS
        .get_or_init(purecrypto::tls::RootCertStore::with_embedded_roots)
        .clone()
}

pub(super) fn client_config(t: &ClientTls) -> Result<purecrypto::tls::Config, NetError> {
    use purecrypto::tls::{Config, RootCertStore};
    let roots = if !t.verify {
        RootCertStore::new()
    } else if let Some(ca) = &t.ca {
        let mut r = RootCertStore::new();
        for der in ca {
            r.add_der(der.clone())
                .map_err(|_| NetError::plain("ERR_TLS_INVALID_CA", "invalid CA certificate"))?;
        }
        r
    } else {
        embedded_roots()
    };
    // (An IP literal is no SNI; without verification it need not be named.)
    let is_ip = t.servername.parse::<IpAddr>().is_ok();
    let name = if is_ip && !t.verify {
        String::new()
    } else {
        t.servername.clone()
    };
    let mut b = Config::builder()
        .tls_only()
        .roots(roots)
        .server_name(name)
        .verify_certificates(t.verify)
        .rng(Arc::new(purecrypto::rng::OsRng));
    if !t.alpn.is_empty() {
        b = b.alpn(t.alpn.clone());
    }
    if let Some((chain, key)) = &t.identity {
        b = b.identity(chain.clone(), key.clone());
    }
    if let Some(s) = &t.session {
        b = b.resumption_session(s.clone());
    }
    Ok(t.tune.apply(b).build())
}

/// The DER bodies of the PEM blocks labelled `label` in `pem`.
pub(super) fn pem_blocks(pem: &str, label: &str) -> Vec<Vec<u8>> {
    let begin = alloc::format!("-----BEGIN {label}-----");
    let end = alloc::format!("-----END {label}-----");
    let mut out = Vec::new();
    let mut rest = pem;
    while let Some(i) = rest.find(&begin) {
        let after = &rest[i + begin.len()..];
        let Some(j) = after.find(&end) else { break };
        let body: String = after[..j].chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(der) = super::support::b64_decode(&body) {
            out.push(der);
        }
        rest = &after[j + end.len()..];
    }
    out
}

/// A PEM private key (PKCS#8, SEC1 or PKCS#1) as a handshake signing key.
pub(super) fn signing_key(pem: &str) -> Option<purecrypto::tls::SigningKey> {
    use purecrypto::ec::{BoxedEcdsaPrivateKey, Ed25519PrivateKey};
    use purecrypto::rsa::BoxedRsaPrivateKey;
    use purecrypto::tls::SigningKey;
    if let Ok(k) = Ed25519PrivateKey::from_pkcs8_pem(pem) {
        return Some(SigningKey::Ed25519(k));
    }
    if let Ok(k) = BoxedEcdsaPrivateKey::from_sec1_pem(pem) {
        return Some(SigningKey::Ecdsa(k));
    }
    if let Ok(k) = BoxedEcdsaPrivateKey::from_pkcs8_pem(pem) {
        return Some(SigningKey::Ecdsa(k));
    }
    if let Ok(k) = BoxedRsaPrivateKey::from_pkcs1_pem(pem) {
        return Some(SigningKey::Rsa(k));
    }
    if let Ok(k) = BoxedRsaPrivateKey::from_pkcs8_pem(pem) {
        return Some(SigningKey::Rsa(k));
    }
    None
}

/// Whether a server's handshake failed on the client's certificate chain.
pub(super) fn refused_client_cert(e: &purecrypto::tls::Error) -> bool {
    use purecrypto::tls::Error as E;
    matches!(
        e,
        E::UnknownIssuer | E::CertificateExpired | E::CertificateRevoked | E::BadCertificate
    )
}

/// Runs a TLS handshake to completion over `s`.
/// `host`: the name a client checks the server's certificate against.
fn handshake(eng: &mut Eng, s: &mut NetStream, host: Option<&str>) -> Result<(), NetError> {
    use purecrypto::tls::HandshakeStatus;
    let mut buf = alloc::vec![0u8; 16 * 1024];
    let fail = |eng: &mut Eng, s: &mut NetStream, e: &purecrypto::tls::Error| {
        // Tell the peer why (the engine queued an alert), best effort — except
        // a client certificate a server refuses: Node verifies those after
        // the handshake and just closes the connection.
        if let Ok(out) = eng.take_out()
            && !(host.is_none() && refused_client_cert(e))
        {
            let _ = s.write_all(&out);
        }
        match host {
            Some(h) => cert_error(e, eng.conn.peer_certificates(), h),
            None => tls_error(e),
        }
    };
    loop {
        let out = eng.take_out().map_err(|e| tls_error(&e))?;
        if !out.is_empty() {
            s.write_all(&out).map_err(|e| NetError::io(&e, "write"))?;
        }
        match eng.conn.handshake() {
            Err(e) => return Err(fail(eng, s, &e)),
            Ok(HandshakeStatus::Complete) => {
                let out = eng.take_out().map_err(|e| tls_error(&e))?;
                if !out.is_empty() {
                    s.write_all(&out).map_err(|e| NetError::io(&e, "write"))?;
                }
                return Ok(());
            }
            Ok(HandshakeStatus::WantWrite) => {}
            Ok(HandshakeStatus::WantRead) => {
                let n = match s.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => 0,
                };
                if n == 0 {
                    return Err(NetError::plain(
                        "ECONNRESET",
                        "Client network socket disconnected before secure TLS connection was established",
                    ));
                }
                if let Err(e) = eng.feed(&buf[..n]) {
                    return Err(fail(eng, s, &e));
                }
            }
        }
    }
}

/// What `conn` negotiated; `own_cert`: the leaf this side presented.
pub(super) fn secure_info(
    conn: &purecrypto::tls::Connection,
    own_cert: Option<Vec<u8>>,
) -> SecureInfo {
    let protocol = match conn.negotiated_version() {
        Some(purecrypto::tls::ProtocolVersion::TLSv1_3) => "TLSv1.3",
        Some(_) => "TLSv1.2",
        None => "unknown",
    };
    SecureInfo {
        protocol,
        alpn: conn
            .alpn_selected()
            .map(|a| String::from_utf8_lossy(a).into_owned()),
        cipher: conn.negotiated_cipher_suite_name(),
        peer_cert: conn.peer_certificates().first().cloned(),
        servername: conn.peer_server_name().map(ToString::to_string),
        resumed: conn.resumed(),
        cipher_id: conn.negotiated_cipher_suite(),
        group: conn.negotiated_group(),
        chain: conn.peer_certificates().to_vec(),
        own_cert,
    }
}

// ------------------------------------------------------------- threads

fn spawn(stack: usize, f: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name("kataan-net".into())
        .stack_size(stack)
        .spawn(f)
        .map(|_| ())
}

/// Everything a connection's reader thread needs.
struct Conn {
    ev: LoopSender,
    rx: Receiver<WMsg>,
    /// The reader's handle on the writer's queue (TLS flush nudges).
    nudge: Sender<WMsg>,
    credit: Receiver<()>,
    shared: Arc<Shared>,
}

/// Resolves `host`: an IP literal as is, else through the system resolver.
fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, NetError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(alloc::vec![SocketAddr::new(ip, port)]);
    }
    let not_found = || NetError {
        hostname: Some(host.to_string()),
        ..NetError::io(&io::Error::other("lookup"), "getaddrinfo")
    };
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| NetError {
            code: "ENOTFOUND".into(),
            errno: uv_errno("ENOTFOUND"),
            ..not_found()
        })?
        .collect();
    if addrs.is_empty() {
        return Err(NetError {
            code: "ENOTFOUND".into(),
            errno: uv_errno("ENOTFOUND"),
            ..not_found()
        });
    }
    Ok(addrs)
}

/// A client connection's reader thread: connect, then [`run_conn`].
fn connect_thread(host: &str, port: u16, mode: Mode, c: Conn) {
    let addrs = match resolve(host, port) {
        Ok(a) => a,
        Err(e) => {
            c.ev.send(Box::new(Ev::Error(Box::new(e))));
            return;
        }
    };
    let mut last = None;
    let mut stream = None;
    for a in &addrs {
        if c.shared.dead() {
            return;
        }
        match TcpStream::connect(a) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = Some(NetError::io(&e, "connect").at(a)),
        }
    }
    let Some(stream) = stream else {
        if let Some(e) = last {
            c.ev.send(Box::new(Ev::Error(Box::new(e))));
        }
        return;
    };
    run_conn(NetStream::Tcp(stream), mode, c);
}

/// Runs a connected socket: report it, handshake when TLS, start the writer,
/// then read until the end.
fn run_conn(mut stream: NetStream, mode: Mode, c: Conn) {
    let _ = stream.set_nodelay(true);
    if !c.shared.attach(&stream) {
        return;
    }
    match stream.ends() {
        Some(ends) => c.ev.send(Box::new(Ev::Connect(Box::new(ends)))),
        None => c.ev.send(Box::new(Ev::ConnectPipe)),
    };
    let report = |ev: &LoopSender, e: NetError| {
        ev.send(Box::new(Ev::Error(Box::new(e))));
    };
    let tls = match mode {
        Mode::Plain => None,
        Mode::Client(t) => {
            let cfg = match client_config(&t) {
                Ok(cfg) => cfg,
                Err(e) => return report(&c.ev, e),
            };
            match purecrypto::tls::Connection::client(&cfg) {
                Ok(conn) => Some((conn, Some(t.servername.clone()), t.own_cert())),
                Err(e) => return report(&c.ev, tls_error(&e)),
            }
        }
        Mode::Server(cfg) => match purecrypto::tls::Connection::server(&cfg) {
            Ok(conn) => Some((
                conn,
                None,
                cfg.identity
                    .as_ref()
                    .and_then(|i| i.cert_chain.first().cloned()),
            )),
            Err(e) => return report(&c.ev, tls_error(&e)),
        },
    };
    let tls = match tls {
        None => None,
        Some((conn, host, own)) => {
            let server = host.is_none();
            let mut eng = Eng::new(conn, own, server);
            if let Err(e) = handshake(&mut eng, &mut stream, host.as_deref()) {
                if !c.shared.dead() {
                    report(&c.ev, e);
                }
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            let own = eng.own.clone();
            let info = secure_info(&eng.conn, own);
            let t = Arc::new(Tls {
                eng: Mutex::new(eng),
            });
            // The engine is reachable (`with_sock_tls`: `renegotiate()`,
            // `exportKeyingMaterial()`) before 'secure' runs, whose handlers
            // may call them at once.
            let _ = c.shared.tls.set(t.clone());
            c.ev.send(Box::new(Ev::Secure(Box::new(info))));
            Some(t)
        }
    };
    let Ok(wstream) = stream.try_clone() else {
        return report(&c.ev, NetError::plain("EMFILE", "too many open files"));
    };
    let (ev, shared, wtls) = (c.ev.clone(), c.shared.clone(), tls.clone());
    let rx = c.rx;
    let stack = if tls.is_some() {
        TLS_STACK
    } else {
        PLAIN_STACK
    };
    if spawn(stack, move || {
        writer(wstream, wtls.as_deref(), &rx, &shared, &ev)
    })
    .is_err()
    {
        return report(&c.ev, NetError::plain("EAGAIN", "cannot start a thread"));
    }
    let nudge = if tls.is_some() { Some(c.nudge) } else { None };
    reader(
        stream,
        tls.as_deref(),
        &c.ev,
        &c.credit,
        nudge.as_ref(),
        &c.shared,
    );
}

/// Reads until the end of the stream, one credit per chunk.
fn reader(
    mut s: NetStream,
    tls: Option<&Tls>,
    ev: &LoopSender,
    credit: &Receiver<()>,
    nudge: Option<&Sender<WMsg>>,
    shared: &Shared,
) {
    let mut buf = alloc::vec![0u8; READ_CHUNK];
    let mut paced = true;
    let mut eof = false;
    let deliver = |bytes: Vec<u8>, paced: &mut bool| -> bool {
        if !ev.send(Box::new(Ev::Data(bytes))) {
            return false;
        }
        // Wait until the socket wants more (a dropped credit sender: unpaced
        // from now on).
        if *paced && credit.recv().is_err() {
            *paced = false;
        }
        true
    };
    loop {
        if let Some(t) = tls {
            let plain = t.lock().take_plain();
            // (A client's tickets arrive after the handshake, read with the
            // records around them.)
            let session = t.lock().conn.take_session();
            if let Some(s) = session {
                ev.send(Box::new(Ev::Session(super::tls::store_session(s))));
            }
            match plain {
                Ok(p) if !p.is_empty() => {
                    if !deliver(p, &mut paced) {
                        return;
                    }
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    let notify = t.lock().conn.received_close_notify();
                    if !notify && !shared.dead() {
                        ev.send(Box::new(Ev::Error(Box::new(tls_error(&e)))));
                        return;
                    }
                    eof = true;
                }
            }
            if !eof && t.lock().conn.received_close_notify() {
                eof = true;
            }
        }
        if eof {
            shared.read_done.store(true, Ordering::Release);
            ev.send(Box::new(Ev::End));
            return;
        }
        let n = match s.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if !shared.dead() {
                    ev.send(Box::new(Ev::Error(Box::new(NetError::io(&e, "read")))));
                }
                return;
            }
        };
        if n == 0 {
            eof = true;
            continue;
        }
        match tls {
            None => {
                if !deliver(buf[..n].to_vec(), &mut paced) {
                    return;
                }
            }
            Some(t) => {
                let mut e = t.lock();
                if let Err(err) = e.feed(&buf[..n]) {
                    drop(e);
                    if !shared.dead() {
                        ev.send(Box::new(Ev::Error(Box::new(tls_error(&err)))));
                    }
                    return;
                }
                let r = e.reneg();
                drop(e);
                // A peer's hello reports before the reply is flushed: as
                // in Node (whose handshake-start callback runs inside the
                // TLS library, before it writes), a `destroy()` there may
                // keep the reply from going out. A handshake's end reports
                // after its last flight is queued for the writer, and
                // counted: a `destroy()` from a 'secure' handler still
                // sends it (`net_destroy` waits for counted flushes).
                // A hello alone (the handshake not done in this read):
                // the reply waits until the loop has run 'handshakestart'
                // (Node checks its limits inside OpenSSL's callback, before
                // the reply is written, so a `destroy()` there sends none).
                let held = r.started && r.secure.is_none() && nudge.is_some();
                if r.started {
                    ev.send(Box::new(Ev::HandshakeStart(held)));
                }
                if let Some(n) = nudge.filter(|_| !held) {
                    let counted = r.secure.is_some();
                    if counted {
                        shared.flushes.fetch_add(1, Ordering::AcqRel);
                    }
                    if n.send(WMsg::Flush(counted)).is_err() && counted {
                        shared.flushes.fetch_sub(1, Ordering::AcqRel);
                    }
                }
                if let Some(info) = r.secure {
                    ev.send(Box::new(Ev::Secure(Box::new(info))));
                }
            }
        }
    }
}

/// Writes the queue to the socket until it is shut down or closed.
fn writer(
    mut s: NetStream,
    tls: Option<&Tls>,
    rx: &Receiver<WMsg>,
    shared: &Shared,
    ev: &LoopSender,
) {
    write_queue(&mut s, tls, rx, shared, ev);
    // (Under the lock: `net_destroy` either sees the writer gone and shuts
    // the socket down itself, or leaves that to it.)
    let g = shared.lock();
    shared.writer_done.store(true, Ordering::Release);
    if g.1 {
        let _ = s.shutdown(Shutdown::Both);
    }
}

/// The writer's work: the queue, until it is shut down, closed or failing.
fn write_queue(
    s: &mut NetStream,
    tls: Option<&Tls>,
    rx: &Receiver<WMsg>,
    shared: &Shared,
    ev: &LoopSender,
) {
    let put = |s: &mut NetStream, tls: Option<&Tls>, data: Option<&[u8]>, close: bool| {
        let bytes = match tls {
            None => return data.map_or(Ok(()), |d| s.write_all(d)),
            Some(t) => {
                let mut e = t.lock();
                let r = (|| -> TlsResult<Vec<u8>> {
                    if let Some(d) = data {
                        e.conn.send(d)?;
                    }
                    if close {
                        // (Best effort: the peer may have closed already.)
                        let _ = e.conn.close();
                    }
                    e.take_out()
                })();
                r.map_err(|e| io::Error::other(alloc::format!("TLS: {e:?}")))?
            }
        };
        if bytes.is_empty() {
            Ok(())
        } else {
            s.write_all(&bytes)
        }
    };
    let wire = |s: &mut NetStream, tls: Option<&Tls>, data: Option<&[u8]>, close: bool| {
        // Once the socket is destroyed, what the kernel does not take at
        // once is dropped. (SeqCst: `net_destroy` marks the socket dead,
        // then reads `writing`; a write it does not see sees it dead.)
        shared.writing.store(true, Ordering::SeqCst);
        if shared.dead() {
            let _ = s.set_nonblocking(true);
        }
        let r = put(s, tls, data, close);
        shared.writing.store(false, Ordering::SeqCst);
        r
    };
    for msg in rx {
        let r = match msg {
            WMsg::Close => return,
            WMsg::Data(b) => {
                let r = wire(s, tls, Some(&b), false);
                let left = shared.out.fetch_sub(b.len(), Ordering::AcqRel) - b.len();
                if left <= WRITE_LOW && shared.want_drain.swap(false, Ordering::AcqRel) {
                    ev.send(Box::new(Ev::Drain));
                }
                r
            }
            WMsg::Flush(counted) => {
                let r = wire(s, tls, None, false);
                if counted {
                    shared.flushes.fetch_sub(1, Ordering::AcqRel);
                }
                r
            }
            WMsg::Shutdown => {
                // A TLS `close_notify` ends the whole session for the
                // engine (no half-close), so it goes out only once the peer
                // is done sending too; a half-close is a bare TCP one.
                let full = shared.read_done.load(Ordering::Acquire);
                let r = wire(s, tls, None, full);
                if r.is_ok() {
                    // (Reported before the peer can see the end, so it
                    // precedes anything the peer sends in reply.)
                    ev.send(Box::new(Ev::Finish));
                    let _ = s.shutdown(Shutdown::Write);
                    return;
                }
                r
            }
        };
        if let Err(e) = r {
            if !shared.dead() {
                ev.send(Box::new(Ev::Error(Box::new(NetError::io(&e, "write")))));
            }
            return;
        }
    }
}

// ------------------------------------------------------------- JS glue

pub(super) fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or(NanBox::undefined())
}

pub(super) fn id_arg(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<u64, NanBox> {
    Ok(cx.to_number(arg(args, 0))? as u64)
}

pub(super) fn opt(cx: &mut Ctx<'_>, o: NanBox, k: &str) -> NanBox {
    if cx.is_object(o) {
        cx.get(o, k).unwrap_or(NanBox::undefined())
    } else {
        NanBox::undefined()
    }
}

fn family(a: &SocketAddr) -> &'static str {
    if a.is_ipv4() { "IPv4" } else { "IPv6" }
}

/// `{ address, family, port }` of `a`.
fn addr_value(cx: &mut Ctx<'_>, a: &SocketAddr) -> NanBox {
    let o = cx.new_object();
    let ip = cx.string(&a.ip().to_string());
    cx.set(o, "address", ip);
    let f = cx.string(family(a));
    cx.set(o, "family", f);
    cx.set(o, "port", NanBox::number(f64::from(a.port())));
    o
}

/// `{ protocol, alpn, cipher, servername, resumed, cert, chain, ownCert,
/// group }` of a negotiated session.
pub(super) fn secure_value(cx: &mut Ctx<'_>, info: SecureInfo) -> Result<NanBox, NanBox> {
    let o = cx.new_object();
    let p = cx.string(info.protocol);
    cx.set(o, "protocol", p);
    if let Some(a) = &info.alpn {
        let v = cx.string(a);
        cx.set(o, "alpn", v);
    }
    if let Some(c) = info.cipher {
        let v = cx.string(c);
        cx.set(o, "cipher", v);
    }
    if let Some(s) = &info.servername {
        let v = cx.string(s);
        cx.set(o, "servername", v);
    }
    cx.set(o, "resumed", NanBox::boolean(info.resumed));
    if let Some(id) = info.cipher_id {
        cx.set(o, "cipherId", NanBox::number(f64::from(id)));
        if let Some(n) = super::tls::openssl_suite_name(id) {
            let v = cx.string(n);
            cx.set(o, "cipherName", v);
        }
    }
    if let Some(g) = info.group {
        let v = super::tls::group_value(cx, g);
        cx.set(o, "group", v);
    }
    let mut chain = Vec::with_capacity(info.chain.len());
    for der in info.chain {
        chain.push(make_buffer(cx, der)?);
    }
    let chain = cx.new_array(chain);
    cx.set(o, "chain", chain);
    if let Some(der) = info.own_cert {
        let v = make_buffer(cx, der)?;
        cx.set(o, "ownCert", v);
    }
    if let Some(der) = info.peer_cert {
        let v = make_buffer(cx, der)?;
        cx.set(o, "cert", v);
    }
    Ok(o)
}

/// Opens the event source of a connection whose events go to `cb` (on the
/// loop thread) as `(kind, …)`: `("connect", local, remote)`, `("secure",
/// info)`, `("data", buffer)`, `("end")`, `("drain")`, `("finish")`,
/// `("error", err)` and, once its threads are gone, `("close")`.
///
/// The events run in the async context current now (an `AsyncLocalStorage`
/// store), except for an `accepted` connection's: as in Node, those run in
/// none.
fn open_conn(cx: &mut Ctx<'_>, cb: NanBox, accepted: bool) -> (u64, Conn) {
    let slot = cx.persist(cb);
    // (The source's id, for a held TLS reply's flush; set once it is open.)
    let conn_id = Arc::new(AtomicU64::new(0));
    let handler_id = conn_id.clone();
    let handler = move |cx: &mut Ctx<'_>, e| {
        let conn_id = &handler_id;
        let f = cx.persistent(slot);
        let call: Vec<NanBox> = match e {
            SourceEvent::Data(b) => {
                let Ok(e) = b.downcast::<Ev>() else {
                    return Ok(None);
                };
                match *e {
                    Ev::Connect(ends) => {
                        let k = cx.string("connect");
                        let l = addr_value(cx, &ends.0);
                        let r = addr_value(cx, &ends.1);
                        alloc::vec![k, l, r]
                    }
                    Ev::ConnectPipe => {
                        let k = cx.string("connect");
                        alloc::vec![k, NanBox::undefined(), NanBox::undefined()]
                    }
                    Ev::Secure(info) => {
                        let k = cx.string("secure");
                        let o = secure_value(cx, *info)?;
                        alloc::vec![k, o]
                    }
                    Ev::HandshakeStart(held) => {
                        let k = cx.string("handshakestart");
                        let call = JobCall::new(f, alloc::vec![k]);
                        if !held {
                            return Ok(Some(call));
                        }
                        // (The held reply, once the handlers ran, if they
                        // left the socket: `flush_sock` finds none gone.)
                        let id = conn_id.load(Ordering::Acquire);
                        return Ok(Some(call.then(move || flush_sock(id))));
                    }
                    Ev::Session(token) => {
                        let k = cx.string("session");
                        let v = make_buffer(cx, token)?;
                        alloc::vec![k, v]
                    }
                    Ev::Data(bytes) => {
                        let k = cx.string("data");
                        let buf = make_buffer(cx, bytes)?;
                        alloc::vec![k, buf]
                    }
                    Ev::End => alloc::vec![cx.string("end")],
                    Ev::Drain => alloc::vec![cx.string("drain")],
                    Ev::Finish => alloc::vec![cx.string("finish")],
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
        Ok(Some(JobCall::new(f, call)))
    };
    let ev = if accepted {
        super::timers::open_source_job(handler)
    } else {
        super::timers::open_source_job_as(cx, "TCPWRAP", handler)
    };
    let id = ev.id();
    conn_id.store(id, Ordering::Release);
    let (tx, rx) = mpsc::channel();
    let (ctx, crx) = mpsc::channel();
    let shared = Shared::new();
    SOCKS.with(|m| {
        m.borrow_mut().insert(
            id,
            Sock {
                tx: Some(tx.clone()),
                credit: Some(ctx),
                shared: shared.clone(),
            },
        );
    });
    (
        id,
        Conn {
            ev,
            rx,
            nudge: tx,
            credit: crx,
            shared,
        },
    )
}

/// The DER certificates of the PEM strings in array `v` (`None` when `v` is
/// `undefined` / `null`).
pub(super) fn ca_list(cx: &mut Ctx<'_>, v: NanBox) -> Result<Option<Vec<Vec<u8>>>, NanBox> {
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    let mut ders = Vec::new();
    for i in 0..cx.array_len(v).unwrap_or(0) {
        let pem = cx.array_get(v, i);
        let pem = cx.to_string(pem)?;
        ders.extend(pem_blocks(&pem, "CERTIFICATE"));
    }
    Ok(Some(ders))
}

/// The strings of array `v` as bytes (ALPN protocol names).
pub(super) fn string_list(cx: &mut Ctx<'_>, v: NanBox) -> Result<Vec<Vec<u8>>, NanBox> {
    let mut out = Vec::new();
    for i in 0..cx.array_len(v).unwrap_or(0) {
        let p = cx.array_get(v, i);
        out.push(cx.to_string(p)?.into_bytes());
    }
    Ok(out)
}

/// The TLS client options in `o` (`{ servername, rejectUnauthorized, ca,
/// alpn, key, cert, pfx, passphrase, session }`), or `None` without TLS.
/// Throws on a client identity that does not load.
pub(super) fn client_tls(cx: &mut Ctx<'_>, o: NanBox) -> Result<Option<Box<ClientTls>>, NanBox> {
    if !cx.is_object(o) {
        return Ok(None);
    }
    let servername = opt(cx, o, "servername");
    let servername = cx.to_string(servername)?;
    let verify = opt(cx, o, "rejectUnauthorized");
    let verify = verify.is_undefined() || cx.to_boolean(verify);
    let ca_v = opt(cx, o, "ca");
    let mut ca = ca_list(cx, ca_v)?;
    let alpn_v = opt(cx, o, "alpn");
    let alpn = string_list(cx, alpn_v)?;
    let ident = super::tls::identity(cx, o, false)?;
    let mut extra_ca = Vec::new();
    let identity = ident.map(|i| {
        extra_ca = i.extra;
        (i.chain, i.key)
    });
    if !extra_ca.is_empty() {
        // (A PKCS#12 file's CA certificates are trusted too, as in Node.)
        ca.get_or_insert_with(Vec::new).extend(extra_ca);
    }
    let session = opt(cx, o, "session");
    let session = if session.is_undefined() || session.is_null() {
        None
    } else {
        super::tls::find_session(&super::node::read_bytes(cx, session))
    };
    let tune = super::tls::tuning(cx, o)?;
    Ok(Some(Box::new(ClientTls {
        servername,
        verify,
        ca,
        alpn,
        identity,
        session,
        tune,
    })))
}

/// `netConnect(host, port, tls, onEvent)` — starts connecting (resolution,
/// connection and the TLS handshake run on the socket's reader thread) and
/// returns the socket's id.
fn net_connect(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let host = cx.to_string(arg(args, 0))?;
    let port = cx.to_number(arg(args, 1))? as u16;
    let mode = match client_tls(cx, arg(args, 2))? {
        Some(t) => Mode::Client(t),
        None => Mode::Plain,
    };
    let stack = if matches!(mode, Mode::Plain) {
        PLAIN_STACK
    } else {
        TLS_STACK
    };
    let (id, conn) = open_conn(cx, arg(args, 3), false);
    let ev = conn.ev.clone();
    if spawn(stack, move || connect_thread(&host, port, mode, conn)).is_err() {
        ev.send(Box::new(Ev::Error(Box::new(NetError::plain(
            "EAGAIN",
            "cannot start a thread",
        )))));
    }
    Ok(NanBox::number(id as f64))
}

/// `netStart(acceptId, ctx, onEvent)` — adopts an accepted connection (a TLS
/// server's when `ctx` names a secure context) and returns its socket id.
fn net_start(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let aid = id_arg(cx, args)?;
    let Some(acc) = ACCEPTED.with(|m| m.borrow_mut().remove(&aid)) else {
        return Ok(NanBox::null());
    };
    let ctx = arg(args, 1);
    let mode = if ctx.is_undefined() || ctx.is_null() {
        Mode::Plain
    } else {
        let cid = cx.to_number(ctx)? as u64;
        match context(cid) {
            Some(cfg) => Mode::Server(cfg),
            None => Mode::Plain,
        }
    };
    let stack = if matches!(mode, Mode::Plain) {
        PLAIN_STACK
    } else {
        TLS_STACK
    };
    let (id, conn) = open_conn(cx, arg(args, 2), true);
    let ev = conn.ev.clone();
    let stream = acc.stream;
    if spawn(stack, move || run_conn(stream, mode, conn)).is_err() {
        ev.send(Box::new(Ev::Error(Box::new(NetError::plain(
            "EAGAIN",
            "cannot start a thread",
        )))));
    }
    Ok(NanBox::number(id as f64))
}

/// `netDiscard(acceptId)` — drops an accepted connection nobody adopts.
fn net_discard(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let aid = id_arg(cx, args)?;
    if let Some(acc) = ACCEPTED.with(|m| m.borrow_mut().remove(&aid)) {
        let _ = acc.stream.shutdown(Shutdown::Both);
    }
    Ok(NanBox::undefined())
}

/// `netWrite(id, bytes)` — queues bytes; `true` when the caller may go on at
/// once, `false` when it should wait for the `drain` event.
fn net_write(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let v = arg(args, 1);
    let data = if cx.type_of(v) == "string" {
        cx.to_string(v)?.into_bytes()
    } else {
        super::node::read_bytes(cx, v)
    };
    let len = data.len();
    let ok = SOCKS.with(|m| {
        let m = m.borrow();
        let Some(s) = m.get(&id) else { return true };
        let Some(tx) = &s.tx else { return true };
        let sh = &s.shared;
        let total = sh.out.fetch_add(len, Ordering::AcqRel) + len;
        if tx.send(WMsg::Data(data)).is_err() {
            sh.out.fetch_sub(len, Ordering::AcqRel);
            return true;
        }
        if total <= WRITE_HIGH {
            return true;
        }
        sh.want_drain.store(true, Ordering::Release);
        // (The writer may have drained meanwhile.)
        !(sh.out.load(Ordering::Acquire) > WRITE_LOW
            || !sh.want_drain.swap(false, Ordering::AcqRel))
    });
    Ok(NanBox::boolean(ok))
}

/// `netShutdown(id)` — shuts the write side down once the queue is written
/// (a `finish` event follows).
fn net_shutdown(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    SOCKS.with(|m| {
        if let Some(s) = m.borrow_mut().get_mut(&id)
            && let Some(tx) = s.tx.take()
        {
            let _ = tx.send(WMsg::Shutdown);
        }
    });
    Ok(NanBox::undefined())
}

/// `netFlow(id, more)` — `more`: let the reader read its next chunk;
/// otherwise stop pacing it.
fn net_flow(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let more = cx.to_boolean(arg(args, 1));
    SOCKS.with(|m| {
        if let Some(s) = m.borrow_mut().get_mut(&id) {
            if more {
                if let Some(c) = &s.credit
                    && c.send(()).is_err()
                {
                    s.credit = None;
                }
            } else {
                s.credit = None;
            }
        }
    });
    Ok(NanBox::undefined())
}

/// How long a destroyed socket's writer may stay blocked in a write (a
/// peer that does not read) before the socket is closed under it.
const CLOSE_GRACE: Duration = Duration::from_secs(1);

/// `netDestroy(id)` — closes the socket (both directions). Its source no
/// longer keeps the loop alive.
///
/// Bytes already queued still go out as far as the kernel takes them at
/// once: libuv writes synchronously when it can, so in Node `end(data)` or
/// `write(data)` followed by `destroy()` delivers `data` (the `400 Bad
/// Request` an HTTP server answers a malformed request with). Shutting the
/// socket down at once would race the writer thread and drop them.
fn net_destroy(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    if let Some(s) = SOCKS.with(|m| m.borrow_mut().remove(&id)) {
        let sh = &s.shared;
        let mut g = sh.lock();
        g.1 = true;
        if let Some(st) = g.0.take() {
            // The writer still has bytes to write: queued ones, or (once
            // `end()` queued the shutdown) the last ones before it.
            let busy = !sh.writer_done.load(Ordering::Acquire)
                && (sh.out.load(Ordering::Acquire) > 0
                    || sh.flushes.load(Ordering::Acquire) > 0
                    || s.tx.is_none());
            if !busy {
                let _ = st.shutdown(Shutdown::Both);
            } else {
                // It shuts the socket down once done (seeing it dead); the
                // `Close` stops it waiting for more (a TLS reader holds a
                // sender too).
                if let Some(tx) = &s.tx {
                    let _ = tx.send(WMsg::Close);
                }
                if sh.writing.load(Ordering::SeqCst) {
                    // A write that began blocking may wait on a peer that
                    // does not read forever.
                    let _ = spawn(PLAIN_STACK, move || {
                        std::thread::sleep(CLOSE_GRACE);
                        let _ = st.shutdown(Shutdown::Both);
                    });
                }
            }
        }
    }
    super::timers::set_source_ref(id, false);
    Ok(NanBox::undefined())
}

/// `netNoDelay(id, on)` — `TCP_NODELAY`.
fn net_no_delay(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    let on = cx.to_boolean(arg(args, 1));
    SOCKS.with(|m| {
        if let Some(s) = m.borrow().get(&id)
            && let Some(st) = &s.shared.lock().0
        {
            let _ = st.set_nodelay(on);
        }
    });
    Ok(NanBox::undefined())
}

/// The address a server bound to `addr` can be reached at locally.
fn wake_addr(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(v) if v.is_unspecified() => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        IpAddr::V6(v) if v.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

/// `netListen(host, port, onEvent)` — binds and listens; returns `{ id,
/// address, family, port }` or `{ error }`. `onEvent` gets
/// `("connection", acceptId, local, remote)` and, once the server has
/// stopped accepting, `("close")`. `host` empty: every interface (`::`
/// where IPv6 is available and dual-stack by default, else `0.0.0.0`).
fn net_listen(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let host = cx.to_string(arg(args, 0))?;
    let port = cx.to_number(arg(args, 1))? as u16;
    let bound = if host.is_empty() {
        // (Windows sockets are IPv6-only by default: `::` would not take
        // IPv4 clients there.)
        let any6 = if cfg!(windows) {
            Err(io::Error::other("v6only"))
        } else {
            TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, port))
        };
        any6.or_else(|_| TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)))
            .map_err(|e| {
                let a = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), port);
                NetError::io(&e, "listen").at(&a)
            })
    } else {
        match resolve(&host, port) {
            Err(e) => Err(e),
            Ok(addrs) => {
                let mut r = Err(NetError::plain("EADDRNOTAVAIL", "address not available"));
                for a in &addrs {
                    match TcpListener::bind(a) {
                        Ok(l) => {
                            r = Ok(l);
                            break;
                        }
                        Err(e) => r = Err(NetError::io(&e, "listen").at(a)),
                    }
                }
                r
            }
        }
    };
    let res = cx.new_object();
    let listener = match bound.and_then(|l| {
        l.local_addr()
            .map(|a| (l, a))
            .map_err(|e| NetError::io(&e, "listen"))
    }) {
        Ok(l) => l,
        Err(e) => {
            let v = error_value(cx, &e);
            cx.set(res, "error", v);
            return Ok(res);
        }
    };
    let (listener, local) = listener;
    let slot = cx.persist(arg(args, 2));
    let ev = super::timers::open_source_job_as(cx, "TCPSERVERWRAP", move |cx, e| {
        let f = cx.persistent(slot);
        let call = match e {
            SourceEvent::Data(b) => {
                let Ok(acc) = b.downcast::<Accepted>() else {
                    return Ok(None);
                };
                let aid = next_id();
                let k = cx.string("connection");
                let (l, r) = match &acc.ends {
                    Some((l, r)) => (addr_value(cx, l), addr_value(cx, r)),
                    None => (NanBox::undefined(), NanBox::undefined()),
                };
                ACCEPTED.with(|m| m.borrow_mut().insert(aid, *acc));
                alloc::vec![k, NanBox::number(aid as f64), l, r]
            }
            SourceEvent::Closed => {
                cx.release_persistent(slot);
                alloc::vec![cx.string("close")]
            }
        };
        Ok(Some(JobCall::new(f, call)))
    });
    let id = ev.id();
    let closed = Arc::new(AtomicBool::new(false));
    SERVERS.with(|m| {
        m.borrow_mut().insert(
            id,
            ServerCtl {
                closed: closed.clone(),
                wake: Wake::Tcp(wake_addr(local)),
            },
        );
    });
    let started = spawn(PLAIN_STACK, move || {
        loop {
            match listener.accept() {
                Ok((stream, remote)) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    let local = stream.local_addr().unwrap_or(local);
                    let acc = Accepted {
                        stream: NetStream::Tcp(stream),
                        ends: Some((local, remote)),
                    };
                    if !ev.send(Box::new(acc)) {
                        break;
                    }
                }
                Err(e) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    if e.kind() != io::ErrorKind::Interrupted
                        && e.kind() != io::ErrorKind::ConnectionAborted
                    {
                        // (Out of descriptors, say: back off a little.)
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    });
    if started.is_err() {
        let v = error_value(cx, &NetError::plain("EAGAIN", "cannot start a thread"));
        cx.set(res, "error", v);
        return Ok(res);
    }
    cx.set(res, "id", NanBox::number(id as f64));
    let ip = cx.string(&local.ip().to_string());
    cx.set(res, "address", ip);
    let f = cx.string(family(&local));
    cx.set(res, "family", f);
    cx.set(res, "port", NanBox::number(f64::from(local.port())));
    Ok(res)
}

/// `netConnectPath(path, onEvent)` — connects to the Unix-domain socket at
/// `path` (on the socket's reader thread) and returns the socket's id.
#[cfg(unix)]
fn net_connect_path(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let path = cx.to_string(arg(args, 0))?;
    let (id, conn) = open_conn(cx, arg(args, 1), false);
    let ev = conn.ev.clone();
    let started = spawn(
        PLAIN_STACK,
        move || match std::os::unix::net::UnixStream::connect(&path) {
            Ok(s) => run_conn(NetStream::Unix(s), Mode::Plain, conn),
            Err(e) => {
                let err = NetError::io(&e, "connect").at_path(&path);
                conn.ev.send(Box::new(Ev::Error(Box::new(err))));
            }
        },
    );
    if started.is_err() {
        ev.send(Box::new(Ev::Error(Box::new(NetError::plain(
            "EAGAIN",
            "cannot start a thread",
        )))));
    }
    Ok(NanBox::number(id as f64))
}

/// `netListenPath(path, onEvent)` — a Unix-domain server on `path`: `{ id }`
/// or `{ error }`; events as [`net_listen`]'s, without addresses.
#[cfg(unix)]
fn net_listen_path(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    use std::os::unix::net::UnixListener;
    let path = cx.to_string(arg(args, 0))?;
    let res = cx.new_object();
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            let v = error_value(cx, &NetError::io(&e, "listen").at_path(&path));
            cx.set(res, "error", v);
            return Ok(res);
        }
    };
    let slot = cx.persist(arg(args, 1));
    let ev = super::timers::open_source_job_as(cx, "PIPESERVERWRAP", move |cx, e| {
        let f = cx.persistent(slot);
        let call = match e {
            SourceEvent::Data(b) => {
                let Ok(acc) = b.downcast::<Accepted>() else {
                    return Ok(None);
                };
                let aid = next_id();
                let k = cx.string("connection");
                ACCEPTED.with(|m| m.borrow_mut().insert(aid, *acc));
                alloc::vec![
                    k,
                    NanBox::number(aid as f64),
                    NanBox::undefined(),
                    NanBox::undefined()
                ]
            }
            SourceEvent::Closed => {
                cx.release_persistent(slot);
                alloc::vec![cx.string("close")]
            }
        };
        Ok(Some(JobCall::new(f, call)))
    });
    let id = ev.id();
    let closed = Arc::new(AtomicBool::new(false));
    SERVERS.with(|m| {
        m.borrow_mut().insert(
            id,
            ServerCtl {
                closed: closed.clone(),
                wake: Wake::Unix(std::path::PathBuf::from(&path)),
            },
        );
    });
    let started = spawn(PLAIN_STACK, move || {
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    let acc = Accepted {
                        stream: NetStream::Unix(stream),
                        ends: None,
                    };
                    if !ev.send(Box::new(acc)) {
                        break;
                    }
                }
                Err(e) => {
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                    if e.kind() != io::ErrorKind::Interrupted
                        && e.kind() != io::ErrorKind::ConnectionAborted
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
    });
    if started.is_err() {
        let v = error_value(cx, &NetError::plain("EAGAIN", "cannot start a thread"));
        cx.set(res, "error", v);
        return Ok(res);
    }
    cx.set(res, "id", NanBox::number(id as f64));
    Ok(res)
}

/// `netServerClose(id)` — stops accepting (the server's `close` event
/// follows once its thread is gone).
fn net_server_close(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let id = id_arg(cx, args)?;
    if let Some(ctl) = SERVERS.with(|m| m.borrow_mut().remove(&id)) {
        ctl.closed.store(true, Ordering::Release);
        match ctl.wake {
            Wake::Tcp(wake) => {
                let _ = spawn(PLAIN_STACK, move || {
                    let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(2));
                });
            }
            #[cfg(unix)]
            Wake::Unix(path) => {
                // (Synchronous: a local connect does not block, and the file
                // must be gone when `close` is reported.)
                let _ = std::os::unix::net::UnixStream::connect(&path);
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(NanBox::undefined())
}

/// `dnsLookup(host, family, onDone)` — resolves `host` on the I/O pool;
/// `onDone(err, [[address, family], …])` (family 0: any).
fn dns_lookup(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let host = cx.to_string(arg(args, 0))?;
    let fam = cx.to_number(arg(args, 1)).unwrap_or(0.0) as u8;
    let slot = cx.persist(arg(args, 2));
    super::timers::spawn_blocking_as(
        cx,
        "GETADDRINFOREQWRAP",
        move || {
            resolve(&host, 0).map(|v| {
                let mut out: Vec<IpAddr> = Vec::new();
                for a in v {
                    let ip = a.ip();
                    let ok = match fam {
                        4 => ip.is_ipv4(),
                        6 => ip.is_ipv6(),
                        _ => true,
                    };
                    if ok && !out.contains(&ip) {
                        out.push(ip);
                    }
                }
                (out, host)
            })
        },
        move |cx, r| {
            let f = cx.persistent(slot);
            cx.release_persistent(slot);
            let args = match r {
                Ok((list, host)) if list.is_empty() => {
                    let e = NetError {
                        code: "ENOTFOUND".into(),
                        errno: uv_errno("ENOTFOUND"),
                        hostname: Some(host),
                        ..NetError::io(&io::Error::other("lookup"), "getaddrinfo")
                    };
                    alloc::vec![error_value(cx, &e)]
                }
                Ok((list, _)) => {
                    let arr = cx.new_array(Vec::new());
                    for (i, ip) in list.iter().enumerate() {
                        let a = cx.string(&ip.to_string());
                        let fam = NanBox::number(if ip.is_ipv4() { 4.0 } else { 6.0 });
                        let pair = cx.new_array(alloc::vec![a, fam]);
                        cx.array_set(arr, i, pair);
                    }
                    alloc::vec![NanBox::null(), arr]
                }
                Err(e) => alloc::vec![error_value(cx, &e)],
            };
            Ok(Some(JobCall::new(f, args)))
        },
    );
    Ok(NanBox::undefined())
}

/// Adds the networking primitives to the host object `h` (on first use of
/// one of the networking modules).
pub(super) fn install(cx: &mut Ctx<'_>, h: Handle) {
    type Prim = fn(&mut Ctx<'_>, &[NanBox]) -> Result<NanBox, NanBox>;
    let prims: [(&str, u32, Prim); 16] = [
        ("netConnect", 4, net_connect),
        ("netStart", 3, net_start),
        ("netDiscard", 1, net_discard),
        ("netWrite", 2, net_write),
        ("netShutdown", 1, net_shutdown),
        ("netFlow", 2, net_flow),
        ("netDestroy", 1, net_destroy),
        ("netNoDelay", 2, net_no_delay),
        ("netListen", 3, net_listen),
        ("netServerClose", 1, net_server_close),
        ("dnsLookup", 3, dns_lookup),
        ("dnsQuery", 6, super::dns::dns_query),
        ("dnsSystemServers", 0, super::dns::dns_system_servers),
        ("dnsReverseName", 1, super::dns::dns_reverse_name),
        ("netHasTls", 0, |_, _| Ok(NanBox::boolean(true))),
        // Unix-domain sockets (`listen(path)` / `connect({ path })`); Windows
        // named pipes would need OS bindings std does not expose.
        ("netHasPipes", 0, |_, _| Ok(NanBox::boolean(cfg!(unix)))),
    ];
    let h = NanBox::handle(h.to_raw());
    for (name, len, f) in prims {
        let v = cx.register_fn(name, len, move |cx, _t, args| f(cx, args));
        cx.set(h, name, v);
    }
    #[cfg(unix)]
    {
        let pipes: [(&str, u32, Prim); 2] = [
            ("netConnectPath", 2, net_connect_path),
            ("netListenPath", 2, net_listen_path),
        ];
        for (name, len, f) in pipes {
            let v = cx.register_fn(name, len, move |cx, _t, args| f(cx, args));
            cx.set(h, name, v);
        }
    }
    super::tls::install(cx, h);
}

/// Runs `f` on socket `id`'s TLS engine, once its handshake is done.
pub(super) fn with_sock_tls<T>(id: u64, f: impl FnOnce(&mut Eng) -> T) -> Option<T> {
    let t = SOCKS.with(|m| {
        m.borrow()
            .get(&id)
            .and_then(|s| s.shared.tls.get().cloned())
    })?;
    let mut e = t.lock();
    Some(f(&mut e))
}

/// Has the writer of socket `id` send what its TLS engine queued (records
/// an engine call made outside a read or a write, such as a
/// renegotiation's hello).
pub(super) fn flush_sock(id: u64) {
    SOCKS.with(|m| {
        if let Some(tx) = m.borrow().get(&id).and_then(|s| s.tx.as_ref()) {
            let _ = tx.send(WMsg::Flush(false));
        }
    });
}

/// Registers a server's TLS configuration; returns its id.
pub(super) fn add_context(cfg: purecrypto::tls::Config) -> u64 {
    let id = next_id();
    CONTEXTS.with(|m| m.borrow_mut().insert(id, Arc::new(cfg)));
    id
}

/// The server TLS configuration `id` names.
pub(super) fn context(id: u64) -> Option<Arc<purecrypto::tls::Config>> {
    CONTEXTS.with(|m| m.borrow().get(&id).cloned())
}

// ------------------------------------------------------------- cluster

/// Takes accepted TCP connection `aid` out of the adoption table (for
/// `super::cluster` to hand on), with its local and remote addresses.
pub(super) fn take_accepted_tcp(aid: u64) -> Option<(TcpStream, Option<Ends>)> {
    let acc = ACCEPTED.with(|m| m.borrow_mut().remove(&aid))?;
    match acc.stream {
        NetStream::Tcp(s) => Some((s, acc.ends)),
        // (A Unix-domain connection: only Unix has the variant.)
        #[cfg(unix)]
        other @ NetStream::Unix(_) => {
            let _ = other.shutdown(Shutdown::Both);
            None
        }
    }
}

/// Puts a TCP connection that `super::cluster` accepted into the adoption
/// table, as if a server had accepted it from `remote` on `local`;
/// returns its id (for `netStart` / `netDiscard`).
pub(super) fn stash_accepted_tcp(stream: TcpStream, local: SocketAddr, remote: SocketAddr) -> u64 {
    let aid = next_id();
    let acc = Accepted {
        stream: NetStream::Tcp(stream),
        ends: Some((local, remote)),
    };
    ACCEPTED.with(|m| m.borrow_mut().insert(aid, acc));
    aid
}

/// Registers the accepting thread of a `super::cluster` listener as
/// server `id`, so `netServerClose` stops it (setting `closed`, then
/// connecting to `wake`).
pub(super) fn register_tcp_server(id: u64, closed: Arc<AtomicBool>, wake: SocketAddr) {
    SERVERS.with(|m| {
        m.borrow_mut().insert(
            id,
            ServerCtl {
                closed,
                wake: Wake::Tcp(wake_addr(wake)),
            },
        );
    });
}
