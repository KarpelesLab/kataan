//! §4.4 — WHATWG `fetch` with `Headers`, `Request`, `Response`, plus the
//! `Blob` / `File` / `FormData` / `ReadableStream` subset its bodies need
//! (each installed only if the global is absent).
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
//! The redirect policy (`follow` / `error` / `manual`, the 20-hop limit,
//! method rewriting, dropping body and credential headers) lives in the
//! prelude, which re-issues each hop. `data:` URLs are decoded in-process;
//! `file:` and other schemes are rejected as Node does (`TypeError: fetch
//! failed` with a `cause`).
//!
//! Not provided: request bodies from a `ReadableStream` (bodies are buffered),
//! backpressure (a worker pushes chunks as fast as the network delivers them),
//! cookies, caching modes, CORS (there is no origin), and multipart
//! `formData()` parsing of a response body (URL-encoded parsing works).

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use super::pending::{self, IoHandle};
use super::support::{Bridge, run_prelude};
use crate::nanbox::NanBox;
use crate::nbexec::{Ctx, ExecError, Interp};

std::thread_local! {
    /// Cancellation tokens of in-flight transfers, by fetch id.
    static INFLIGHT: RefCell<(u64, HashMap<u64, rsurl::CancelToken>)> =
        RefCell::new((0, HashMap::new()));
}

/// Install `fetch`, `Headers`, `Request`, `Response` (and, where absent,
/// `Blob`, `File`, `FormData`, `ReadableStream`) into `interp`.
pub fn install(interp: &mut Interp) {
    INFLIGHT.with(|m| *m.borrow_mut() = (0, HashMap::new()));
    let bridge = Bridge::install(interp);
    let prims = [
        interp.register_fn("start", 7, move |cx, _this, args| start(cx, bridge, args)),
        interp.register_fn("abort", 1, |cx, _this, args| {
            let id = cx.to_number(arg(args, 0))?;
            let token = INFLIGHT.with(|m| m.borrow_mut().1.remove(&(id as u64)));
            if let Some(t) = token {
                t.cancel();
            }
            Ok(cx.undefined())
        }),
        interp.register_fn("dataUrl", 1, move |cx, _this, args| {
            let url = cx.to_string(arg(args, 0))?;
            match parse_data_url(&url) {
                Some((mime, body)) => {
                    let m = cx.string(&mime);
                    let b = bridge.u8array(cx, &body)?;
                    Ok(cx.new_array(alloc::vec![m, b]))
                }
                None => Ok(cx.null()),
            }
        }),
        interp.register_fn("utf8Encode", 1, move |cx, _this, args| {
            let s = cx.to_string(arg(args, 0))?;
            bridge.u8array(cx, s.as_bytes())
        }),
        interp.register_fn("utf8Decode", 1, move |cx, _this, args| {
            let bytes = bridge.bytes(cx, arg(args, 0), "data")?;
            let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
            let s = String::from_utf8_lossy(bytes);
            Ok(cx.string(&s))
        }),
    ];
    let factory = run_prelude(interp, "fetch", include_str!("js/fetch.js"));
    let out = interp.with_ctx(|cx| {
        let u = cx.undefined();
        cx.call(factory, u, &prims)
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
}

/// `start(method, url, headers, body, onHead, onChunk, onDone)` → fetch id.
///
/// `headers` is an array of `[name, value]` pairs, `body` a `Uint8Array` or
/// `null`. Later, on the loop thread: `onHead(status, statusText, headers)`
/// once, `onChunk(Uint8Array)` per body chunk, then `onDone(error?)` with a
/// message string on failure.
fn start(cx: &mut Ctx<'_>, bridge: Bridge, args: &[NanBox]) -> Result<NanBox, NanBox> {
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
    let body = bridge.try_bytes(cx, arg(args, 3))?;
    let on_head = cx.persist(arg(args, 4));
    let on_chunk = cx.persist(arg(args, 5));
    let on_done = cx.persist(arg(args, 6));
    let cbs = Callbacks {
        on_head,
        on_chunk,
        on_done,
        bridge,
    };

    let token = rsurl::CancelToken::new();
    let id = INFLIGHT.with(|m| {
        let mut m = m.borrow_mut();
        m.0 += 1;
        let id = m.0;
        m.1.insert(id, token.clone());
        id
    });
    let ex = Exchange {
        method,
        url,
        headers,
        body,
    };
    let handle = pending::begin();
    let spawned = std::thread::Builder::new()
        .name("kataan-fetch".to_string())
        .spawn(move || run_exchange(ex, token, id, cbs, handle));
    if spawned.is_err() {
        INFLIGHT.with(|m| m.borrow_mut().1.remove(&id));
        cx.release_persistent(on_head);
        cx.release_persistent(on_chunk);
        cx.release_persistent(on_done);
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
    bridge: Bridge,
}

fn throw(e: NanBox) -> ExecError {
    ExecError::Throw(e)
}

impl Callbacks {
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
                let b = self.bridge.u8array(cx, &bytes).map_err(throw)?;
                let u = cx.undefined();
                cx.call(f, u, &[b]).map(|_| ()).map_err(throw)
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
                cx.release_persistent(self.on_head);
                cx.release_persistent(self.on_chunk);
                cx.release_persistent(self.on_done);
                let u = cx.undefined();
                cx.call(f, u, &[e]).map(|_| ()).map_err(throw)
            })
        })
    }
}

/// Headers `fetch` sends unless the request sets them (as Node's does).
const DEFAULT_HEADERS: [(&str, &str); 4] = [
    ("accept", "*/*"),
    ("accept-language", "*"),
    ("user-agent", "kataan"),
    ("accept-encoding", "gzip, deflate, br"),
];

/// Worker thread: run one exchange and post its head, chunks and outcome.
fn run_exchange(
    ex: Exchange,
    token: rsurl::CancelToken,
    id: u64,
    cbs: Callbacks,
    handle: IoHandle,
) {
    let built = rsurl::Request::new(&ex.method, &ex.url).map(|req| {
        let mut req = req
            .strict_headers(true)
            .keep_method_case(true)
            .follow_redirects(false)
            .decompress(true)
            .read_timeout(Some(Duration::from_secs(300)))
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
        Err(e) => return handle.finish(cbs.done(id, Some(error_text(&e)))),
    };
    let head_sent = core::cell::Cell::new(false);
    let h = &handle;
    let result = req.send_streaming(
        |head| {
            head_sent.set(true);
            h.post(cbs.head(head.status, head.reason.clone(), head.headers.clone()));
        },
        |chunk| {
            if !chunk.is_empty() {
                h.post(cbs.chunk(chunk.to_vec()));
            }
            Ok(())
        },
    );
    match result {
        Ok(resp) => {
            if !head_sent.get() {
                handle.post(cbs.head(resp.status, resp.reason.clone(), resp.headers.clone()));
            }
            if !resp.body.is_empty() {
                handle.post(cbs.chunk(resp.body));
            }
            handle.finish(cbs.done(id, None));
        }
        Err(e) => handle.finish(cbs.done(id, Some(error_text(&e)))),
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
