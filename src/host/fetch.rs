//! §4.4 — WHATWG `fetch` with `Headers`, `Request`, `Response`, plus the
//! `Blob` / `File` / `FormData` subset its bodies need (each installed only
//! if the global is absent). Bodies are byte streams from
//! [`super::streams`].
//!
//! The API surface is a JS prelude (`js/fetch.js`); the transport is the
//! pure-Rust `rsurl` crate on its `purecrypto` TLS backend. Each network
//! fetch runs one HTTP exchange (one redirect hop) on a worker thread that
//! never touches the interpreter: it posts the response head, then each body
//! chunk as it arrives, then the outcome, as completions into the event loop
//! (`src/host/pending.rs`). So a transfer never blocks other JS, `response.body`
//! is a `ReadableStream` that yields chunks while the download is still
//! running, and an `AbortSignal` cancels the socket ([`rsurl::CancelToken`]).
//!
//! **Download backpressure.** A worker may run at most [`WINDOW`] bytes ahead
//! of the body stream's consumer: past that it stops reading the socket (so
//! TCP flow control pushes back on the server) until the stream's `pull` asks
//! for more. While parked like that the transfer does not keep the event loop
//! alive, so a response whose body is never read does not hang the process.
//!
//! **Streamed uploads.** A request whose body is a `ReadableStream` is sent
//! with `Transfer-Encoding: chunked`, one chunk per stream chunk, pulled from
//! JS as the socket accepts them — never buffered whole. `rsurl` takes only
//! buffered bodies, so this case runs a small HTTP/1.1 client of its own
//! (TCP, TLS through `rsurl::tls`, `Content-Encoding` decoded with `compcol`).
//! Per the Fetch spec such a request can only follow a `303` redirect.
//!
//! The redirect policy (`follow` / `error` / `manual`, the 20-hop limit,
//! method rewriting, dropping body and credential headers) lives in the
//! prelude, which re-issues each hop. `data:` URLs are decoded in-process;
//! `file:` and other schemes are rejected as Node does (`TypeError: fetch
//! failed` with a `cause`).
//!
//! Not provided: cookies, caching modes, CORS (there is no origin), proxies
//! and HTTP/2 for streamed uploads (they always go over a direct HTTP/1.1
//! connection), and full-duplex (`duplex: 'full'`) exchanges.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::pending::{self, IoHandle};
use super::support::run_prelude;
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError, Interp};

/// How many body bytes a transfer may post ahead of its consumer before it
/// stops reading the socket.
pub const WINDOW: i64 = 64 * 1024;

/// How long a parked transfer waits for its consumer before giving up.
const PARK_LIMIT: Duration = Duration::from_secs(300);

/// Socket read timeout (as `rsurl`'s `read_timeout` for the buffered path).
const READ_TIMEOUT: Duration = Duration::from_secs(300);

/// One upload step handed from JS to the worker.
enum Upload {
    Data(Vec<u8>),
    End,
}

/// Flow-control state shared by a transfer's worker and the loop thread.
struct FlowState {
    /// Bytes the worker may still post before it must park.
    credit: i64,
    /// Set by `abort`: the worker stops at its next step.
    cancelled: bool,
    /// The worker gave up its pending-operation handle and waits for credit.
    parked: bool,
    /// A fresh handle for a parked worker (minted on the loop thread).
    handle: Option<IoHandle>,
    /// Upload chunks JS has supplied and the worker has not written yet.
    upload: VecDeque<Upload>,
    /// The streamed-upload socket, so `abort` can shut it down.
    sock: Option<TcpStream>,
}

type Flow = Arc<(Mutex<FlowState>, Condvar)>;

fn lock(flow: &Flow) -> MutexGuard<'_, FlowState> {
    flow.0.lock().unwrap_or_else(|p| p.into_inner())
}

/// An in-flight transfer, as the loop thread sees it.
struct Transfer {
    token: rsurl::CancelToken,
    flow: Flow,
}

std::thread_local! {
    /// In-flight transfers, by fetch id.
    static INFLIGHT: RefCell<(u64, HashMap<u64, Transfer>)> =
        RefCell::new((0, HashMap::new()));
}

fn transfer_flow(id: f64) -> Option<(rsurl::CancelToken, Flow)> {
    INFLIGHT.with(|m| {
        m.borrow()
            .1
            .get(&(id as u64))
            .map(|t| (t.token.clone(), t.flow.clone()))
    })
}

/// Install `fetch`, `Headers`, `Request`, `Response` (and, where absent,
/// `Blob`, `File`, `FormData`) into `interp`.
///
/// Installs the streams globals first ([`super::streams::install`]); use
/// [`install_with_streams`] when they are already installed.
pub fn install(interp: &mut Interp) {
    let streams = super::streams::install(interp);
    install_with_streams(interp, streams);
}

/// [`install`] over an already-installed streams module: `streams` is the
/// internals object [`super::streams::install`] returned.
pub fn install_with_streams(interp: &mut Interp, streams: NanBox) {
    let streams = interp.with_ctx(|cx| cx.persist(streams));
    INFLIGHT.with(|m| *m.borrow_mut() = (0, HashMap::new()));
    super::support::ensure_dom_exception(interp);
    let prims = [
        interp.register_fn("start", 8, |cx, _this, args| start(cx, args)),
        interp.register_fn("abort", 1, |cx, _this, args| {
            let id = cx.to_number(arg(args, 0))?;
            let t = INFLIGHT.with(|m| m.borrow_mut().1.remove(&(id as u64)));
            if let Some(t) = t {
                t.token.cancel();
                let mut st = lock(&t.flow);
                st.cancelled = true;
                if let Some(s) = st.sock.take() {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
                // A parked worker needs a handle to report its (ignored)
                // outcome, which releases the prelude's callbacks.
                if st.parked && st.handle.is_none() {
                    st.handle = Some(pending::begin());
                }
                t.flow.1.notify_all();
            }
            Ok(cx.undefined())
        }),
        interp.register_fn("resume", 1, |cx, _this, args| {
            let id = cx.to_number(arg(args, 0))?;
            if let Some((_, flow)) = transfer_flow(id) {
                let mut st = lock(&flow);
                st.credit = WINDOW;
                if st.parked && st.handle.is_none() {
                    st.handle = Some(pending::begin());
                }
                flow.1.notify_all();
            }
            Ok(cx.undefined())
        }),
        interp.register_fn("uploadChunk", 2, |cx, _this, args| {
            let id = cx.to_number(arg(args, 0))?;
            let item = match cx.copy_bytes(arg(args, 1)) {
                Some(b) => Upload::Data(b),
                None => Upload::End,
            };
            if let Some((_, flow)) = transfer_flow(id) {
                lock(&flow).upload.push_back(item);
                flow.1.notify_all();
            }
            Ok(cx.undefined())
        }),
        interp.register_fn("dataUrl", 1, |cx, _this, args| {
            let url = cx.to_string(arg(args, 0))?;
            match parse_data_url(&url) {
                Some((mime, body)) => {
                    let m = cx.string(&mime);
                    let b = cx.new_uint8_array(body);
                    Ok(cx.new_array(alloc::vec![m, b]))
                }
                None => Ok(cx.null()),
            }
        }),
        interp.register_fn("utf8Encode", 1, |cx, _this, args| {
            let s = cx.to_string(arg(args, 0))?;
            Ok(cx.new_uint8_array(s.into_bytes()))
        }),
        interp.register_fn("utf8Decode", 1, |cx, _this, args| {
            // Decoded straight from the buffer's store (no intermediate copy).
            let text = cx.with_bytes(arg(args, 0), |bytes| {
                let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
                String::from_utf8_lossy(bytes).into_owned()
            });
            match text {
                Some(s) => Ok(cx.string(&s)),
                None => Err(cx.type_error("data must be an ArrayBuffer, TypedArray or DataView")),
            }
        }),
    ];
    let clone = super::messaging::primitives(interp);
    let factory = run_prelude(interp, "fetch", include_str!("js/fetch.js"));
    let out = interp.with_ctx(|cx| {
        let u = cx.undefined();
        let streams = {
            let v = cx.persistent(streams);
            cx.release_persistent(streams);
            v
        };
        let mut args = prims.to_vec();
        args.push(streams);
        args.push(clone);
        cx.call(factory, u, &args)
    });
    out.expect("kataan fetch prelude must install");
}

fn arg(args: &[NanBox], i: usize) -> NanBox {
    args.get(i).copied().unwrap_or_else(NanBox::undefined)
}

/// One HTTP exchange, as the prelude asks for it.
struct Exchange {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    /// The body is a stream JS feeds through `onPull` / `uploadChunk`.
    streamed: bool,
}

/// `start(method, url, headers, body, onHead, onChunk, onDone, onPull?)` →
/// fetch id.
///
/// `headers` is an array of `[name, value]` pairs, `body` a `Uint8Array` or
/// `null`. Later, on the loop thread: `onHead(status, statusText, headers)`
/// once, `onChunk(Uint8Array)` per body chunk, then `onDone(error?)` with a
/// message string on failure. With an `onPull` function the request body is
/// streamed instead: `onPull()` asks for the next chunk, which JS hands over
/// with `uploadChunk(id, bytes)` (`null` ends the body).
fn start(cx: &mut Ctx<'_>, args: &[NanBox]) -> Result<NanBox, NanBox> {
    let method = cx.to_string(arg(args, 0))?;
    let url = cx.to_string(arg(args, 1))?;
    let hv = arg(args, 2);
    let n = cx.array_len(hv).unwrap_or(0);
    let mut headers = Vec::with_capacity(n);
    for i in 0..n {
        let pair = cx.array_get(hv, i);
        let k = cx.array_get(pair, 0);
        let v = cx.array_get(pair, 1);
        headers.push((cx.to_string(k)?, cx.to_string(v)?));
    }
    let body = cx.copy_bytes(arg(args, 3));
    let streamed = matches!(cx.type_of(arg(args, 7)), "function");
    let on_head = cx.persist(arg(args, 4));
    let on_chunk = cx.persist(arg(args, 5));
    let on_done = cx.persist(arg(args, 6));
    let on_pull = streamed.then(|| cx.persist(arg(args, 7)));
    let cbs = Callbacks {
        on_head,
        on_chunk,
        on_done,
        on_pull,
    };

    let token = rsurl::CancelToken::new();
    let flow: Flow = Arc::new((
        Mutex::new(FlowState {
            credit: WINDOW,
            cancelled: false,
            parked: false,
            handle: None,
            upload: VecDeque::new(),
            sock: None,
        }),
        Condvar::new(),
    ));
    let id = INFLIGHT.with(|m| {
        let mut m = m.borrow_mut();
        m.0 += 1;
        let id = m.0;
        m.1.insert(
            id,
            Transfer {
                token: token.clone(),
                flow: flow.clone(),
            },
        );
        id
    });
    let ex = Exchange {
        method,
        url,
        headers,
        body,
        streamed,
    };
    let link = Link {
        handle: Some(pending::begin()),
        flow,
        cbs,
        id,
    };
    let spawned = std::thread::Builder::new()
        .name("kataan-fetch".to_string())
        .spawn(move || run_exchange(ex, token, link));
    if spawned.is_err() {
        INFLIGHT.with(|m| m.borrow_mut().1.remove(&id));
        cbs.release(cx);
        return Err(cx.type_error("fetch failed: cannot start a transfer thread"));
    }
    Ok(cx.number(id as f64))
}

/// The prelude's callbacks for one exchange (persistent-handle indices).
#[derive(Clone, Copy)]
struct Callbacks {
    on_head: u32,
    on_chunk: u32,
    on_done: u32,
    on_pull: Option<u32>,
}

fn throw(e: NanBox) -> ExecError {
    ExecError::Throw(e)
}

impl Callbacks {
    fn release(self, cx: &mut Ctx<'_>) {
        cx.release_persistent(self.on_head);
        cx.release_persistent(self.on_chunk);
        cx.release_persistent(self.on_done);
        if let Some(p) = self.on_pull {
            cx.release_persistent(p);
        }
    }

    fn head(
        self,
        status: u16,
        reason: String,
        headers: Vec<(String, String)>,
    ) -> pending::Completion {
        Box::new(move |interp: &mut Interp| {
            interp.with_ctx(|cx| {
                let f = cx.persistent(self.on_head);
                let mut list = Vec::with_capacity(headers.len());
                for (k, v) in &headers {
                    let k = cx.string(&k.to_ascii_lowercase());
                    let v = cx.string(v);
                    list.push(cx.new_array(alloc::vec![k, v]));
                }
                let hs = cx.new_array(list);
                let st = cx.number(f64::from(status));
                let rs = cx.string(&reason);
                let u = cx.undefined();
                cx.call(f, u, &[st, rs, hs]).map(|_| ()).map_err(throw)
            })
        })
    }

    fn chunk(self, bytes: Vec<u8>) -> pending::Completion {
        Box::new(move |interp: &mut Interp| {
            interp.with_ctx(|cx| {
                let f = cx.persistent(self.on_chunk);
                // The chunk's buffer becomes the array's store: no copy.
                let b = cx.new_uint8_array(bytes);
                let u = cx.undefined();
                cx.call(f, u, &[b]).map(|_| ()).map_err(throw)
            })
        })
    }

    fn pull(self) -> pending::Completion {
        Box::new(move |interp: &mut Interp| {
            interp.with_ctx(|cx| match self.on_pull {
                Some(p) => {
                    let f = cx.persistent(p);
                    let u = cx.undefined();
                    cx.call(f, u, &[]).map(|_| ()).map_err(throw)
                }
                None => Ok(()),
            })
        })
    }

    fn done(self, id: u64, error: Option<String>) -> pending::Completion {
        Box::new(move |interp: &mut Interp| {
            INFLIGHT.with(|m| m.borrow_mut().1.remove(&id));
            interp.with_ctx(|cx| {
                let f = cx.persistent(self.on_done);
                let e = match &error {
                    Some(msg) => cx.string(msg),
                    None => cx.undefined(),
                };
                self.release(cx);
                let u = cx.undefined();
                cx.call(f, u, &[e]).map(|_| ()).map_err(throw)
            })
        })
    }
}

/// The worker's side of a transfer: its pending-operation handle (absent
/// while parked) and the flow-control state it shares with the loop.
struct Link {
    handle: Option<IoHandle>,
    flow: Flow,
    cbs: Callbacks,
    id: u64,
}

/// The transfer was cancelled (or its consumer went away).
struct Stopped;

impl Link {
    fn post(&self, c: pending::Completion) {
        if let Some(h) = &self.handle {
            h.post(c);
        }
    }

    /// Posts one body chunk, then waits (parked, not keeping the loop alive)
    /// while the consumer is more than [`WINDOW`] bytes behind.
    fn chunk(&mut self, bytes: &[u8]) -> Result<(), Stopped> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.post(self.cbs.chunk(bytes.to_vec()));
        let flow = self.flow.clone();
        let mut st = lock(&flow);
        st.credit -= bytes.len() as i64;
        loop {
            if let Some(h) = st.handle.take() {
                self.handle = Some(h);
                st.parked = false;
            }
            if st.cancelled {
                return Err(Stopped);
            }
            if st.credit > 0 && self.handle.is_some() {
                return Ok(());
            }
            if !st.parked {
                st.parked = true;
                // Retire the operation: the loop may exit while we wait.
                self.handle = None;
            }
            let (next, timeout) = flow
                .1
                .wait_timeout(st, PARK_LIMIT)
                .unwrap_or_else(|p| p.into_inner());
            st = next;
            if timeout.timed_out() && st.handle.is_none() {
                st.cancelled = true;
                return Err(Stopped);
            }
        }
    }

    /// Asks JS for the next upload chunk and waits for it.
    fn next_upload(&mut self) -> Result<Upload, Stopped> {
        self.post(self.cbs.pull());
        let flow = self.flow.clone();
        let mut st = lock(&flow);
        loop {
            if st.cancelled {
                return Err(Stopped);
            }
            if let Some(u) = st.upload.pop_front() {
                return Ok(u);
            }
            st = flow.1.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn head(&self, status: u16, reason: String, headers: Vec<(String, String)>) {
        self.post(self.cbs.head(status, reason, headers));
    }

    fn finish(mut self, error: Option<String>) {
        if let Some(h) = self.handle.take() {
            h.finish(self.cbs.done(self.id, error));
        }
    }

    fn cancelled(&self) -> bool {
        lock(&self.flow).cancelled
    }
}

/// Headers `fetch` sends unless the request sets them (as Node's does).
const DEFAULT_HEADERS: [(&str, &str); 4] = [
    ("accept", "*/*"),
    ("accept-language", "*"),
    ("user-agent", "kataan"),
    ("accept-encoding", "gzip, deflate, br"),
];

const ABORTED: &str = "This operation was aborted";

/// Worker thread: run one exchange and post its head, chunks and outcome.
fn run_exchange(ex: Exchange, token: rsurl::CancelToken, link: Link) {
    if ex.streamed {
        let link = RefCell::new(link);
        let r = streamed_exchange(&ex, &link);
        let link = link.into_inner();
        let r = if link.cancelled() {
            Err(ABORTED.to_string())
        } else {
            r
        };
        return link.finish(r.err());
    }
    let built = rsurl::Request::new(&ex.method, &ex.url).map(|req| {
        let mut req = req
            .strict_headers(true)
            .keep_method_case(true)
            .follow_redirects(false)
            .decompress(true)
            .read_timeout(Some(READ_TIMEOUT))
            .cancel_token(token);
        for (k, v) in &ex.headers {
            req = req.header(k, v);
        }
        for (k, v) in DEFAULT_HEADERS {
            if !ex.headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(k)) {
                req = req.header(k, v);
            }
        }
        if let Some(body) = ex.body {
            req = req.body(body);
        }
        req
    });
    let req = match built {
        Ok(r) => r,
        Err(e) => return link.finish(Some(error_text(&e))),
    };
    let head_sent = core::cell::Cell::new(false);
    let link = RefCell::new(link);
    let result = req.send_streaming(
        |head| {
            head_sent.set(true);
            link.borrow()
                .head(head.status, head.reason.clone(), head.headers.clone());
        },
        |chunk| {
            link.borrow_mut()
                .chunk(chunk)
                .map_err(|Stopped| rsurl::Error::Cancelled)
        },
    );
    let mut link = link.into_inner();
    match result {
        Ok(resp) => {
            if !head_sent.get() {
                link.head(resp.status, resp.reason.clone(), resp.headers.clone());
            }
            if link.chunk(&resp.body).is_err() {
                return link.finish(Some(ABORTED.to_string()));
            }
            link.finish(None);
        }
        Err(e) => link.finish(Some(error_text(&e))),
    }
}

/// A byte stream the streamed-upload client can drive (TCP or TLS over TCP).
trait Conn: Read + Write {}
impl<T: Read + Write> Conn for T {}

fn io_text(e: &std::io::Error) -> String {
    e.to_string()
}

/// The streamed-upload exchange: a direct HTTP/1.1 connection whose request
/// body is sent chunked as JS supplies it.
fn streamed_exchange(ex: &Exchange, link: &RefCell<Link>) -> Result<(), String> {
    let url = rsurl::Url::parse(&ex.url).map_err(|e| error_text(&e))?;
    let tls = match url.scheme.as_str() {
        "http" => false,
        "https" => true,
        other => return Err(alloc::format!("unsupported scheme {other}")),
    };
    let host = url.host_unbracketed().to_string();
    let addrs = (host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| io_text(&e))?;
    let mut tcp = None;
    let mut last = String::from("could not resolve host");
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_secs(30)) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = io_text(&e),
        }
    }
    let tcp = tcp.ok_or(last)?;
    tcp.set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|e| io_text(&e))?;
    let _ = tcp.set_nodelay(true);
    {
        let l = link.borrow();
        let mut st = lock(&l.flow);
        if st.cancelled {
            return Err(ABORTED.to_string());
        }
        st.sock = tcp.try_clone().ok();
    }
    let mut conn: Box<dyn Conn> = if tls {
        Box::new(rsurl::tls::connect_over(tcp, &host).map_err(|e| error_text(&e))?)
    } else {
        Box::new(tcp)
    };

    // Request head.
    let default_port = if tls { 443 } else { 80 };
    let host_header = if url.port == default_port {
        url.host.clone()
    } else {
        alloc::format!("{}:{}", url.host, url.port)
    };
    let mut head = alloc::format!(
        "{} {} HTTP/1.1\r\nHost: {host_header}\r\n",
        ex.method,
        url.path
    );
    const SKIP: [&str; 4] = ["host", "content-length", "transfer-encoding", "connection"];
    for (k, v) in &ex.headers {
        if !SKIP.iter().any(|s| k.eq_ignore_ascii_case(s)) {
            head.push_str(&alloc::format!("{k}: {v}\r\n"));
        }
    }
    for (k, v) in DEFAULT_HEADERS {
        if !ex.headers.iter().any(|(h, _)| h.eq_ignore_ascii_case(k)) {
            head.push_str(&alloc::format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    conn.write_all(head.as_bytes()).map_err(|e| io_text(&e))?;
    conn.flush().map_err(|e| io_text(&e))?;

    // Body: one HTTP chunk per stream chunk, as JS produces them.
    loop {
        let next = link
            .borrow_mut()
            .next_upload()
            .map_err(|Stopped| ABORTED.to_string())?;
        match next {
            Upload::Data(b) => {
                if b.is_empty() {
                    continue;
                }
                let mut framed = alloc::format!("{:x}\r\n", b.len()).into_bytes();
                framed.extend_from_slice(&b);
                framed.extend_from_slice(b"\r\n");
                conn.write_all(&framed).map_err(|e| io_text(&e))?;
                conn.flush().map_err(|e| io_text(&e))?;
            }
            Upload::End => {
                conn.write_all(b"0\r\n\r\n").map_err(|e| io_text(&e))?;
                conn.flush().map_err(|e| io_text(&e))?;
                break;
            }
        }
    }

    // Response head (skipping interim 1xx responses).
    let mut r = BufReader::with_capacity(16 * 1024, conn);
    let (status, reason, headers) = loop {
        let (status, reason, headers) = read_head(&mut r)?;
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        break (status, reason, headers);
    };
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
    };
    let chunked = header("transfer-encoding").is_some_and(|v| v.ends_with("chunked"));
    let length = header("content-length").and_then(|v| v.parse::<u64>().ok());
    let mut decoder = header("content-encoding").and_then(|v| decoder_for(&v));
    link.borrow().head(status, reason, headers);
    let no_body = ex.method.eq_ignore_ascii_case("HEAD") || matches!(status, 204 | 304);
    if no_body {
        return Ok(());
    }

    let mut emit = |raw: &[u8]| -> Result<(), String> {
        let mut l = link.borrow_mut();
        match &mut decoder {
            Some(d) => decode_into(d.as_mut(), raw, &mut |b| l.chunk(b)),
            None => l.chunk(raw).map_err(|Stopped| ABORTED.to_string()),
        }
    };
    if chunked {
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).map_err(|e| io_text(&e))? == 0 {
                return Err("unexpected end of chunked body".into());
            }
            let size = line.trim().split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size, 16).map_err(|_| String::from("bad chunk size"))?;
            if size == 0 {
                // Trailers, up to the blank line.
                loop {
                    let mut t = String::new();
                    if r.read_line(&mut t).map_err(|e| io_text(&e))? == 0 || t.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            copy_exact(&mut r, size, &mut emit)?;
            let mut crlf = String::new();
            r.read_line(&mut crlf).map_err(|e| io_text(&e))?;
        }
    } else if let Some(n) = length {
        copy_exact(&mut r, n, &mut emit)?;
    } else {
        let mut buf = alloc::vec![0u8; 16 * 1024];
        loop {
            let n = r.read(&mut buf).map_err(|e| io_text(&e))?;
            if n == 0 {
                break;
            }
            emit(&buf[..n])?;
        }
    }
    if let Some(d) = &mut decoder {
        finish_decoder(d.as_mut(), &mut |b| link.borrow_mut().chunk(b))?;
    }
    Ok(())
}

/// A parsed response head: status, reason phrase, headers.
type Head = (u16, String, Vec<(String, String)>);

/// Reads one response head.
fn read_head(r: &mut impl BufRead) -> Result<Head, String> {
    let mut line = String::new();
    if r.read_line(&mut line).map_err(|e| io_text(&e))? == 0 {
        return Err("connection closed before the response head".into());
    }
    let line = line.trim_end();
    let mut parts = line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err("malformed response status line".into());
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| String::from("malformed response status code"))?;
    let reason = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).map_err(|e| io_text(&e))? == 0 {
            return Err("connection closed inside the response head".into());
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((status, reason, headers))
}

/// Reads exactly `n` body bytes, handing them to `emit` in pieces.
fn copy_exact(
    r: &mut impl Read,
    mut n: u64,
    emit: &mut impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut buf = alloc::vec![0u8; 16 * 1024];
    while n > 0 {
        let want = (buf.len() as u64).min(n) as usize;
        let got = r.read(&mut buf[..want]).map_err(|e| io_text(&e))?;
        if got == 0 {
            return Err("connection closed before the body was complete".into());
        }
        emit(&buf[..got])?;
        n -= got as u64;
    }
    Ok(())
}

/// A decoder for a single `Content-Encoding`; `None` passes bytes through.
fn decoder_for(coding: &str) -> Option<Box<dyn compcol::Decoder>> {
    match coding {
        "gzip" | "x-gzip" => Some(Box::new(compcol::gzip::Decoder::new())),
        "deflate" => Some(Box::new(compcol::zlib::Decoder::new())),
        "br" => Some(Box::new(compcol::brotli::Decoder::new())),
        _ => None,
    }
}

fn decode_into(
    d: &mut dyn compcol::Decoder,
    mut input: &[u8],
    out: &mut dyn FnMut(&[u8]) -> Result<(), Stopped>,
) -> Result<(), String> {
    let mut buf = alloc::vec![0u8; 32 * 1024];
    loop {
        let (p, status) = d.decode(input, &mut buf).map_err(|e| e.to_string())?;
        input = &input[p.consumed..];
        out(&buf[..p.written]).map_err(|Stopped| ABORTED.to_string())?;
        match status {
            compcol::Status::OutputFull => {}
            compcol::Status::InputEmpty | compcol::Status::StreamEnd => return Ok(()),
        }
        if input.is_empty() && p.written == 0 {
            return Ok(());
        }
    }
}

fn finish_decoder(
    d: &mut dyn compcol::Decoder,
    out: &mut dyn FnMut(&[u8]) -> Result<(), Stopped>,
) -> Result<(), String> {
    let mut buf = alloc::vec![0u8; 32 * 1024];
    loop {
        let (p, status) = d.finish(&mut buf).map_err(|e| e.to_string())?;
        out(&buf[..p.written]).map_err(|Stopped| ABORTED.to_string())?;
        if matches!(status, compcol::Status::StreamEnd) || p.written == 0 {
            return Ok(());
        }
    }
}

fn error_text(e: &rsurl::Error) -> String {
    match e {
        rsurl::Error::Cancelled => "This operation was aborted".to_string(),
        other => other.to_string(),
    }
}

/// The fetch spec's `data:` URL processor: `(MIME type, body)`, or `None` if
/// `url` is not a well-formed `data:` URL.
fn parse_data_url(url: &str) -> Option<(String, Vec<u8>)> {
    url.get(..5).filter(|s| s.eq_ignore_ascii_case("data:"))?;
    let rest = url[5..].split('#').next().unwrap_or("");
    let comma = rest.find(',')?;
    let (mime, body) = (rest[..comma].trim_matches(is_http_ws), &rest[comma + 1..]);
    let mut body = percent_decode(body.as_bytes());
    let mut mime = mime.to_string();
    let lower = mime.to_ascii_lowercase();
    if let Some(stripped) = lower.strip_suffix("base64") {
        let before = stripped.trim_end_matches(' ');
        if let Some(semi) = before.strip_suffix(';') {
            let cleaned: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            let text = core::str::from_utf8(&cleaned).ok()?;
            if text.trim_end_matches('=').contains('=') {
                return None;
            }
            body = super::support::b64_decode(text)?;
            mime.truncate(semi.len());
        }
    }
    let mime = if mime.starts_with(';') {
        alloc::format!("text/plain{mime}")
    } else {
        mime
    };
    let mime = if mime.is_empty() {
        "text/plain;charset=US-ASCII".to_string()
    } else {
        mime
    };
    Some((mime, body))
}

fn is_http_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

fn percent_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%' && i + 2 < s.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(a), Some(b)) = (hex(s[i + 1]), hex(s[i + 2])) {
                out.push((a * 16 + b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls() {
        assert_eq!(
            parse_data_url("data:,Hello%2C%20World!"),
            Some((
                "text/plain;charset=US-ASCII".into(),
                b"Hello, World!".to_vec()
            ))
        );
        assert_eq!(
            parse_data_url("data:text/plain;base64,SGVsbG8=#frag"),
            Some(("text/plain".into(), b"Hello".to_vec()))
        );
        assert_eq!(
            parse_data_url("DATA:;charset=utf-8,x"),
            Some(("text/plain;charset=utf-8".into(), b"x".to_vec()))
        );
        assert_eq!(parse_data_url("data:nocomma"), None);
        assert_eq!(parse_data_url("data:;base64,=AB"), None);
    }
}
