//! `fetch` / `Headers` / `Request` / `Response` (ROADMAP §4.4), against a
//! local HTTP/1.1 server started by the test on `127.0.0.1:0` — no external
//! network. Each test runs a script (an async IIFE) on an `Interp` with the
//! full host runtime, drives the event loop to completion, and compares the
//! captured `console.log` output.
#![cfg(feature = "fetch")]

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use kataan::Interp;
use kataan::parser::Parser;

/// The test server's base URL (`http://127.0.0.1:<port>`), started once.
fn base() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                thread::spawn(move || {
                    let _ = serve(conn);
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    })
}

/// Upload keys whose first body chunk the server has received.
fn flags() -> &'static Mutex<HashSet<String>> {
    static FLAGS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    FLAGS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Size of the `/big` body, and how many of its bytes the server has written.
const BIG: usize = 24 << 20;
static BIG_WRITTEN: AtomicUsize = AtomicUsize::new(0);

/// `text` gzip-compressed (with `compcol`, already a `fetch` dependency).
fn gzip(text: &[u8]) -> Vec<u8> {
    use compcol::Encoder;
    let mut enc = compcol::gzip::Encoder::new();
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut input = text;
    while !input.is_empty() {
        let (p, _) = enc.encode(input, &mut buf).unwrap();
        out.extend_from_slice(&buf[..p.written]);
        input = &input[p.consumed..];
    }
    loop {
        let (p, s) = enc.finish(&mut buf).unwrap();
        out.extend_from_slice(&buf[..p.written]);
        if s == compcol::Status::StreamEnd {
            break;
        }
    }
    out
}

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_request(conn: &TcpStream) -> std::io::Result<Req> {
    let mut r = BufReader::new(conn.try_clone()?);
    let (method, path, headers) = read_request_head(&mut r)?;
    if path == "/duplex" {
        duplex_echo(&mut r, conn)?;
        return Err(std::io::ErrorKind::Other.into());
    }
    read_request_body(&mut r, method, path, headers)
}

type ReqHead = (String, String, Vec<(String, String)>);

fn read_request_head(r: &mut BufReader<TcpStream>) -> std::io::Result<ReqHead> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        r.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Ok((method, path, headers))
}

/// `/duplex`: answers at once (a chunked response), then echoes each chunk
/// of the chunked request body as it arrives (`echo:<chunk>`), and ends with
/// `end` once the request body has.
fn duplex_echo(r: &mut BufReader<TcpStream>, conn: &TcpStream) -> std::io::Result<()> {
    let mut w = conn.try_clone()?;
    w.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n")?;
    w.flush()?;
    let mut send = |part: &[u8]| -> std::io::Result<()> {
        w.write_all(format!("{:x}\r\n", part.len()).as_bytes())?;
        w.write_all(part)?;
        w.write_all(b"\r\n")?;
        w.flush()
    };
    loop {
        let mut size = String::new();
        r.read_line(&mut size)?;
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        let mut chunk = vec![0; n];
        r.read_exact(&mut chunk)?;
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf)?;
        let mut echo = b"echo:".to_vec();
        echo.extend_from_slice(&chunk);
        send(&echo)?;
    }
    send(b"end")?;
    w.write_all(b"0\r\n\r\n")?;
    w.flush()
}

fn read_request_body(
    r: &mut BufReader<TcpStream>,
    method: String,
    path: String,
    headers: Vec<(String, String)>,
) -> std::io::Result<Req> {
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked"));
    let mut body = Vec::new();
    if chunked {
        // De-chunk; `/upload-signal?k=K` records K once the first chunk is in.
        let mut first = true;
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 {
                let mut end = String::new();
                r.read_line(&mut end)?;
                break;
            }
            let mut chunk = vec![0; n];
            r.read_exact(&mut chunk)?;
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf)?;
            body.extend_from_slice(&chunk);
            if first {
                first = false;
                if let Some(k) = path.strip_prefix("/upload-signal?k=") {
                    flags().lock().unwrap().insert(k.to_string());
                }
            }
        }
    } else {
        let len = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        body = vec![0; len];
        r.read_exact(&mut body)?;
    }
    Ok(Req {
        method,
        path,
        headers,
        body,
    })
}

fn respond(
    conn: &mut TcpStream,
    status: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut out = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    conn.write_all(out.as_bytes())?;
    conn.write_all(body)?;
    conn.flush()
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn serve(mut conn: TcpStream) -> std::io::Result<()> {
    let req = read_request(&conn)?;
    let (path, _query) = req.path.split_once('?').unwrap_or((&req.path, ""));
    match path {
        "/text" => respond(
            &mut conn,
            "200 OK",
            &[("Content-Type", "text/plain; charset=utf-8")],
            "héllo wörld".as_bytes(),
        ),
        "/json" => respond(
            &mut conn,
            "200 OK",
            &[("Content-Type", "application/json")],
            br#"{"a":1,"b":[true,null]}"#,
        ),
        "/flag" => {
            let k = _query.strip_prefix("k=").unwrap_or("");
            let seen = flags().lock().unwrap().contains(k);
            respond(&mut conn, "200 OK", &[], if seen { b"yes" } else { b"no" })
        }
        "/big-progress" => {
            let n = BIG_WRITTEN.load(Ordering::SeqCst).to_string();
            respond(&mut conn, "200 OK", &[], n.as_bytes())
        }
        // A large body (byte i = i % 251), counting what the socket accepted.
        "/big" => {
            BIG_WRITTEN.store(0, Ordering::SeqCst);
            conn.write_all(
                format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {BIG}\r\n\r\n")
                    .as_bytes(),
            )?;
            let piece = 64 * 1024;
            let mut off = 0;
            while off < BIG {
                let chunk: Vec<u8> = (off..off + piece).map(|i| (i % 251) as u8).collect();
                conn.write_all(&chunk)?;
                off += piece;
                BIG_WRITTEN.store(off, Ordering::SeqCst);
            }
            conn.flush()
        }
        // A gzip-encoded, chunked response.
        "/gz" => {
            let mut text = format!("{} ", req.body.len()).into_bytes();
            text.extend_from_slice(&b"compressed hello ".repeat(100));
            let z = gzip(&text);
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\r\n",
            )?;
            for part in z.chunks(100) {
                conn.write_all(format!("{:x}\r\n", part.len()).as_bytes())?;
                conn.write_all(part)?;
                conn.write_all(b"\r\n")?;
            }
            conn.write_all(b"0\r\n\r\n")?;
            conn.flush()
        }
        "/echo" | "/upload-signal" => {
            let hs: Vec<String> = req
                .headers
                .iter()
                .filter(|(k, _)| k != "host")
                .map(|(k, v)| format!("[{},{}]", json_str(k), json_str(v)))
                .collect();
            let body = format!(
                "{{\"method\":{},\"path\":{},\"headers\":[{}],\"body\":{}}}",
                json_str(&req.method),
                json_str(&req.path),
                hs.join(","),
                json_str(&String::from_utf8_lossy(&req.body)),
            );
            respond(
                &mut conn,
                "200 OK",
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            )
        }
        "/bytes" => {
            let body: Vec<u8> = (0..=255u8).collect();
            respond(
                &mut conn,
                "200 OK",
                &[("Content-Type", "application/octet-stream")],
                &body,
            )
        }
        "/headers" => respond(
            &mut conn,
            "200 OK",
            &[
                ("Set-Cookie", "a=1"),
                ("Set-Cookie", "b=2"),
                ("X-Multi", "one"),
                ("X-Multi", "two"),
            ],
            b"",
        ),
        "/r301" => respond(&mut conn, "301 Moved", &[("Location", "/echo")], b"moved"),
        "/r302" => respond(&mut conn, "302 Found", &[("Location", "/echo")], b""),
        "/r303" => respond(&mut conn, "303 See Other", &[("Location", "/echo")], b""),
        "/r307" => respond(&mut conn, "307 Temporary", &[("Location", "/echo")], b""),
        "/r308" => respond(&mut conn, "308 Permanent", &[("Location", "/echo")], b""),
        "/rel/deep" => respond(&mut conn, "302 Found", &[("Location", "../text#x")], b""),
        "/loop" => respond(&mut conn, "302 Found", &[("Location", "/loop")], b""),
        "/to-file" => respond(
            &mut conn,
            "302 Found",
            &[("Location", "file:///etc/passwd")],
            b"",
        ),
        "/204" => respond(&mut conn, "204 No Content", &[], b""),
        "/404" => respond(&mut conn, "404 Not Found", &[], b"nope"),
        "/form" => respond(
            &mut conn,
            "200 OK",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            b"a=1&b=x+y&a=2",
        ),
        "/multipart" => {
            let body = "--XyZ\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\nv\r\n\
                        --XyZ\r\nContent-Disposition: form-data; name=\"up\"; filename=\"a.txt\"\r\n\
                        Content-Type: text/plain\r\n\r\nfile body\r\n--XyZ--\r\n";
            respond(
                &mut conn,
                "200 OK",
                &[("Content-Type", "multipart/form-data; boundary=XyZ")],
                body.as_bytes(),
            )
        }
        // Chunked body: three chunks 150 ms apart.
        "/slow" => {
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n",
            )?;
            conn.flush()?;
            for part in ["one,", "two,", "three"] {
                thread::sleep(Duration::from_millis(150));
                conn.write_all(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes())?;
                conn.flush()?;
            }
            conn.write_all(b"0\r\n\r\n")?;
            conn.flush()
        }
        // Headers, one chunk, then nothing until the client goes away.
        "/hang" => {
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n",
            )?;
            conn.flush()?;
            conn.set_read_timeout(Some(Duration::from_secs(20)))?;
            let mut buf = [0u8; 64];
            while conn.read(&mut buf)? > 0 {}
            Ok(())
        }
        // No response head at all until the client goes away.
        "/stall" => {
            conn.set_read_timeout(Some(Duration::from_secs(20)))?;
            let mut buf = [0u8; 64];
            while conn.read(&mut buf)? > 0 {}
            Ok(())
        }
        _ => respond(&mut conn, "404 Not Found", &[], b""),
    }
}

/// Runs `body` (the statements of an async function, with `BASE` bound to the
/// server URL) and returns the console output, or the uncaught error.
fn run(body: &str) -> String {
    let src = format!(
        "const BASE = {base:?};\n(async () => {{\n{body}\n}})().catch(e => console.log('UNCAUGHT', e && e.name, e && e.message));",
        base = base()
    );
    let mut interp = Interp::new();
    kataan::host::install_all(&mut interp);
    let program = Parser::parse_program(&src).expect("parse");
    let program: &'static _ = Box::leak(Box::new(program));
    interp.run(program).expect("run");
    kataan::host::timers::run_event_loop(&mut interp).expect("event loop");
    interp.output().to_string()
}

#[track_caller]
fn check(body: &str, expected: &str) {
    assert_eq!(run(body), expected);
}

#[test]
fn get_text_json_and_response_fields() {
    check(
        r#"
        const r = await fetch(BASE + '/text');
        console.log(r.status, r.ok, r.statusText, r.type, r.redirected, r.url === BASE + '/text');
        console.log(r.headers.get('content-type'), r.bodyUsed);
        console.log(await r.text(), r.bodyUsed);
        const j = await fetch(new URL('/json', BASE));
        console.log(JSON.stringify(await j.json()));
        "#,
        "200 true OK basic false true\ntext/plain; charset=utf-8 false\nhéllo wörld true\n{\"a\":1,\"b\":[true,null]}\n",
    );
}

#[test]
fn body_mixins() {
    check(
        r#"
        const ab = await (await fetch(BASE + '/bytes')).arrayBuffer();
        const u = new Uint8Array(ab);
        console.log(ab instanceof ArrayBuffer, ab.byteLength, u[0], u[255]);
        const b = await (await fetch(BASE + '/bytes')).bytes();
        console.log(b instanceof Uint8Array, b.length, b[128]);
        const blob = await (await fetch(BASE + '/json')).blob();
        console.log(blob instanceof Blob, blob.size, blob.type, await blob.text());
        const r = await fetch(BASE + '/text');
        await r.text();
        try { await r.text(); } catch (e) { console.log(e.name, e.message); }
        const f = await (await fetch(BASE + '/form')).formData();
        console.log(f.getAll('a').join(), f.get('b'));
        const m = await (await fetch(BASE + '/multipart')).formData();
        const up = m.get('up');
        console.log(m.get('f'), up instanceof File, up.name, up.type, await up.text());
        "#,
        "true 256 0 255\ntrue 256 128\ntrue 23 application/json {\"a\":1,\"b\":[true,null]}\n\
         TypeError Body is unusable: Body has already been read\n1,2 x y\nv true a.txt text/plain file body\n",
    );
}

#[test]
fn request_method_headers_and_body_reach_the_server() {
    check(
        r#"
        const r = await fetch(BASE + '/echo?q=1', {
          method: 'post',
          headers: { 'X-Test': ' padded ', 'Content-Type': 'application/x-custom' },
          body: 'payload',
        });
        const e = await r.json();
        const h = Object.fromEntries(e.headers);
        console.log(e.method, e.path, e.body, h['x-test'], h['content-type'], h['content-length']);
        console.log(h['user-agent'], h['accept']);
        const s = await (await fetch(BASE + '/echo', { method: 'PUT', body: new URLSearchParams({ a: '1 2' }) })).json();
        console.log(s.method, s.body, Object.fromEntries(s.headers)['content-type']);
        const bin = await (await fetch(BASE + '/echo', { method: 'POST', body: new Uint8Array([104, 105]) })).json();
        console.log(bin.body, Object.fromEntries(bin.headers)['content-type']);
        const req = new Request(BASE + '/echo', { method: 'PATCH', body: 'from-request', headers: [['x-a', '1']] });
        const viaReq = await (await fetch(req)).json();
        console.log(viaReq.method, viaReq.body, Object.fromEntries(viaReq.headers)['x-a'], req.bodyUsed);
        "#,
        "POST /echo?q=1 payload padded application/x-custom 7\nkataan */*\n\
         PUT a=1+2 application/x-www-form-urlencoded;charset=UTF-8\nhi undefined\nPATCH from-request 1 true\n",
    );
}

#[test]
fn redirects_follow_rewrite_and_limits() {
    check(
        r#"
        for (const code of [301, 302, 303, 307, 308]) {
          const r = await fetch(BASE + '/r' + code, { method: 'POST', body: 'data', headers: { 'content-type': 'text/x' } });
          const e = await r.json();
          const h = Object.fromEntries(e.headers);
          console.log(code, r.status, r.redirected, r.url === BASE + '/echo', e.method, JSON.stringify(e.body), h['content-type'] || '-');
        }
        const rel = await fetch(BASE + '/rel/deep');
        console.log(rel.url === BASE + '/text', await rel.text());
        const manual = await fetch(BASE + '/r302', { redirect: 'manual' });
        console.log(manual.status, manual.headers.get('location'), manual.redirected);
        try { await fetch(BASE + '/r302', { redirect: 'error' }); } catch (e) { console.log(e.name, e.message, e.cause.message); }
        try { await fetch(BASE + '/loop'); } catch (e) { console.log(e.message, e.cause.message); }
        try { await fetch(BASE + '/to-file'); } catch (e) { console.log(e.message, e.cause.message); }
        "#,
        "301 200 true true GET \"\" -\n302 200 true true GET \"\" -\n303 200 true true GET \"\" -\n\
         307 200 true true POST \"data\" text/x\n308 200 true true POST \"data\" text/x\n\
         true héllo wörld\n302 /echo false\nTypeError fetch failed unexpected redirect\n\
         fetch failed redirect count exceeded\nfetch failed URL scheme must be a HTTP(S) scheme\n",
    );
}

#[test]
fn response_headers_and_null_bodies() {
    check(
        r#"
        const r = await fetch(BASE + '/headers');
        console.log(r.headers.get('x-multi'), r.headers.get('set-cookie'));
        console.log(JSON.stringify(r.headers.getSetCookie()));
        console.log(JSON.stringify([...r.headers].filter(([k]) => k !== 'content-length')));
        try { r.headers.set('x', '1'); } catch (e) { console.log(e.name); }
        const n = await fetch(BASE + '/204');
        console.log(n.status, n.body, await n.text() === '');
        const h = await fetch(BASE + '/text', { method: 'HEAD' });
        console.log(h.status, h.body);
        const nf = await fetch(BASE + '/404');
        console.log(nf.status, nf.ok, nf.statusText, await nf.text());
        "#,
        "one, two a=1, b=2\n[\"a=1\",\"b=2\"]\n\
         [[\"connection\",\"close\"],[\"set-cookie\",\"a=1\"],[\"set-cookie\",\"b=2\"],[\"x-multi\",\"one, two\"]]\n\
         TypeError\n204 null true\n200 null\n404 false Not Found nope\n",
    );
}

#[test]
fn streaming_body_arrives_incrementally_without_blocking_the_loop() {
    check(
        r#"
        let ticks = 0;
        const iv = setInterval(() => ticks++, 20);
        const r = await fetch(BASE + '/slow');
        const chunks = [];
        const dec = new TextDecoder();
        let ticksAtFirst = -1;
        for await (const c of r.body) {
          if (ticksAtFirst < 0) ticksAtFirst = ticks;
          chunks.push(dec.decode(c));
        }
        clearInterval(iv);
        console.log(chunks.join('|'), chunks.length >= 2, ticksAtFirst < ticks, ticks > 0);
        const reader = (await fetch(BASE + '/slow')).body.getReader();
        const first = await reader.read();
        console.log(first.done, dec.decode(first.value));
        await reader.cancel();
        console.log(JSON.stringify(await reader.read()));
        "#,
        "one,|two,|three true true true\nfalse one,\n{\"done\":true}\n",
    );
}

#[test]
fn abort_before_during_and_by_timeout() {
    check(
        r#"
        try { await fetch(BASE + '/text', { signal: AbortSignal.abort() }); }
        catch (e) { console.log('pre', e.name, e instanceof DOMException); }
        const ac = new AbortController();
        const p = fetch(BASE + '/stall', { signal: ac.signal });
        setTimeout(() => ac.abort(), 50);
        try { await p; } catch (e) { console.log('stall', e.name); }
        const ac2 = new AbortController();
        const r = await fetch(BASE + '/hang', { signal: ac2.signal });
        const reader = r.body.getReader();
        console.log(new TextDecoder().decode((await reader.read()).value));
        ac2.abort(new Error('custom'));
        try { await reader.read(); } catch (e) { console.log('body', e.message); }
        // A timer counts from the loop's cached time (as libuv's), so take
        // t0 at the start of a fresh iteration, not after this one's work.
        await new Promise((r) => setTimeout(r, 0));
        const t0 = performance.now();
        try { await fetch(BASE + '/stall', { signal: AbortSignal.timeout(100) }); }
        catch (e) { console.log('timeout', e.name, performance.now() - t0 >= 90); }
        "#,
        "pre AbortError true\nstall AbortError\nfirst\nbody custom\ntimeout TimeoutError true\n",
    );
}

#[test]
fn network_errors_and_schemes() {
    check(
        r#"
        try { await fetch('http://127.0.0.1:1/'); } catch (e) { console.log(e.name, e.message, typeof e.cause.message); }
        try { await fetch('file:///etc/hosts'); } catch (e) { console.log(e.message, e.cause.message); }
        try { await fetch('ftp://example.invalid/'); } catch (e) { console.log(e.message, e.cause.message); }
        try { await fetch('/relative'); } catch (e) { console.log(e.name, e.message); }
        try { await fetch('http://user:pw@127.0.0.1/'); } catch (e) { console.log(e.name); }
        try { await fetch(BASE + '/text', { method: 'GET', body: 'x' }); } catch (e) { console.log(e.message); }
        const d = await fetch('data:application/json,%7B%22k%22%3A2%7D');
        console.log(d.status, d.statusText, d.headers.get('content-type'), (await d.json()).k);
        const d2 = await fetch('data:;base64,AAEC');
        console.log(d2.headers.get('content-type'), (await d2.bytes()).join());
        "#,
        "TypeError fetch failed string\nfetch failed not implemented... yet...\n\
         fetch failed unknown scheme\nTypeError Failed to parse URL from /relative\nTypeError\n\
         Request with GET/HEAD method cannot have body.\n200 OK application/json 2\n\
         text/plain;charset=US-ASCII 0,1,2\n",
    );
}

#[test]
fn headers_class() {
    check(
        r#"
        const h = new Headers({ 'B': '2', 'a': ' 1 ' });
        h.append('a', 'x');
        console.log(JSON.stringify([...h]), h.get('A'), h.has('b'), h.get('zz'));
        h.set('a', 'y'); h.delete('B');
        console.log(JSON.stringify([...h.entries()]), [...h.keys()].join(), [...h.values()].join());
        try { h.append('bad name', 'v'); } catch (e) { console.log(e.name); }
        try { h.append('x', 'a\nb'); } catch (e) { console.log(e.name); }
        try { new Headers([['only-one']]); } catch (e) { console.log(e.name); }
        const copy = new Headers(h); copy.set('c', '3');
        console.log(h.has('c'), copy.get('c'), Object.prototype.toString.call(h));
        const seen = []; copy.forEach((v, k) => seen.push(k + '=' + v)); console.log(seen.join('&'));
        "#,
        "[[\"a\",\"1, x\"],[\"b\",\"2\"]] 1, x true null\n[[\"a\",\"y\"]] a y\nTypeError\nTypeError\nTypeError\n\
         false 3 [object Headers]\na=y&c=3\n",
    );
}

#[test]
fn request_and_response_classes() {
    check(
        r#"
        const r = new Request('http://example.com/a#f', { method: 'delete', headers: { x: '1' }, redirect: 'manual' });
        console.log(r.method, r.url, r.headers.get('x'), r.redirect, r.signal instanceof AbortSignal, r.body);
        const r2 = new Request(r, { method: 'POST', body: 'b' });
        console.log(r2.method, r2.url, r2.headers.get('content-type'), await r2.clone().text(), await r2.text());
        try { new Request('http://x/', { method: 'TRACE' }); } catch (e) { console.log(e.name); }
        try { new Request('http://x/', { redirect: 'nope' }); } catch (e) { console.log(e.name); }

        const res = new Response('body', { status: 201, statusText: 'Created', headers: { a: 'b' } });
        console.log(res.status, res.ok, res.statusText, res.headers.get('a'), res.headers.get('content-type'), res.type, res.url);
        const c = res.clone();
        console.log(await res.text(), await c.text());
        try { new Response('x', { status: 700 }); } catch (e) { console.log(e.name); }
        try { new Response('x', { status: 204 }); } catch (e) { console.log(e.name); }
        const err = Response.error();
        console.log(err.type, err.status, err.ok);
        const red = Response.redirect('http://example.com/x', 307);
        console.log(red.status, red.headers.get('location'));
        try { Response.redirect('http://example.com/', 200); } catch (e) { console.log(e.name); }
        const j = Response.json({ a: [1] }, { status: 202 });
        console.log(j.status, j.headers.get('content-type'), JSON.stringify(await j.json()));
        const empty = new Response();
        console.log(empty.body, await empty.text() === '');
        const st = new Response(new ReadableStream({ start(c) { c.enqueue(new Uint8Array([97, 98])); c.close(); } }));
        console.log(await st.text());
        const bl = new Response(new Blob(['x', new Uint8Array([121])], { type: 'Text/Plain' }));
        console.log(bl.headers.get('content-type'), await bl.text());
        const fd = new FormData(); fd.append('k', 'v'); fd.append('file', new Blob(['data']), 'f.bin');
        const back = await new Response(fd).formData();
        console.log(back.get('k'), back.get('file').name, await back.get('file').text());
        "#,
        "DELETE http://example.com/a#f 1 manual true null\n\
         POST http://example.com/a#f text/plain;charset=UTF-8 b b\nTypeError\nTypeError\n\
         201 true Created b text/plain;charset=UTF-8 default \nbody body\nRangeError\nTypeError\n\
         error 0 false\n307 http://example.com/x\nRangeError\n202 application/json {\"a\":[1]}\n\
         null true\nab\ntext/plain xy\nv f.bin data\n",
    );
}

#[test]
fn readable_stream_and_blob_basics() {
    check(
        r#"
        const rs = new ReadableStream({
          n: 0,
          pull(c) { if (this.n < 3) c.enqueue(this.n++); else c.close(); },
        });
        const out = [];
        for await (const v of rs) out.push(v);
        console.log(out.join(), rs.locked);
        const [a, b] = new ReadableStream({ start(c) { c.enqueue('x'); c.enqueue('y'); c.close(); } }).tee();
        const ra = []; for await (const v of a) ra.push(v);
        const rb = []; for await (const v of b) rb.push(v);
        console.log(ra.join(), rb.join());
        const from = ReadableStream.from([1, 2]);
        const rf = []; for await (const v of from) rf.push(v); console.log(rf.join());
        const blob = new Blob(['héllo']);
        console.log(blob.size, blob.slice(1, 3).size, await blob.slice(-2).text(), blob.type === '');
        const file = new File(['abc'], 'n.txt', { type: 'text/plain', lastModified: 5 });
        console.log(file.name, file.lastModified, file.size, file instanceof Blob, Object.prototype.toString.call(file));
        "#,
        "0,1,2 false\nx,y x,y\n1,2\n6 2 lo true\nn.txt 5 3 true [object File]\n",
    );
}

#[test]
fn bodies_are_byte_streams() {
    // Network and constructed bodies are byte streams: BYOB readers work,
    // `pipeThrough` composes with the encoding / compression streams, and a
    // byte-stream tee clones the chunks.
    check(
        r#"
        const res = await fetch(BASE + '/text');
        const reader = res.body.getReader({ mode: 'byob' });
        let buf = new Uint8Array(4), got = [];
        for (;;) {
          const { value, done } = await reader.read(buf);
          if (done) break;
          got.push(...value);
          buf = new Uint8Array(value.buffer);
        }
        console.log(new TextDecoder().decode(new Uint8Array(got)), res.bodyUsed);
        const z = new Response('round trip ' + 'x'.repeat(1000)).body
          .pipeThrough(new CompressionStream('gzip'));
        const zipped = new Uint8Array(await new Response(z).arrayBuffer());
        let text = '';
        for await (const s of new Response(zipped).body
          .pipeThrough(new DecompressionStream('gzip'))
          .pipeThrough(new TextDecoderStream())) text += s;
        console.log(zipped[0], zipped[1], zipped.length < 100, text.length, text.slice(0, 12));
        const [a, b] = (await fetch(BASE + '/json')).body.tee();
        console.log(await new Response(a).text() === await new Response(b).text());
        "#,
        "héllo wörld true\n31 139 true 1011 round trip x\ntrue\n",
    );
}

#[test]
fn download_backpressure_pauses_the_socket() {
    let out = run(r#"
        const r = await fetch(BASE + '/big');
        const reader = r.body.getReader();
        const first = await reader.read();
        let total = first.value.length, ok = first.value[0] === 0;
        await new Promise(res => setTimeout(res, 300));
        const a = Number(await (await fetch(BASE + '/big-progress')).text());
        await new Promise(res => setTimeout(res, 200));
        const b = Number(await (await fetch(BASE + '/big-progress')).text());
        console.log('paused', a, b);
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          if (value[0] !== total % 251 || value[value.length - 1] !== (total + value.length - 1) % 251) ok = false;
          total += value.length;
        }
        console.log('total', total, ok);
        "#);
    let mut lines = out.lines();
    let paused: Vec<usize> = lines
        .next()
        .unwrap()
        .split(' ')
        .skip(1)
        .map(|n| n.parse().unwrap())
        .collect();
    // The server stalls (socket buffers + the 64 KiB window), well short of
    // the whole body, and makes no progress while the consumer waits.
    assert!(paused[0] < BIG / 2, "server wrote {} of {BIG}", paused[0]);
    assert_eq!(paused[0], paused[1], "no progress while paused");
    assert_eq!(lines.next().unwrap(), format!("total {BIG} true"));
}

#[test]
fn unread_body_does_not_keep_the_loop_alive() {
    check(
        r#"
        const r = await fetch(BASE + '/big');
        console.log(r.status, r.bodyUsed);
        "#,
        "200 false\n",
    );
}

#[test]
fn streamed_upload_is_chunked() {
    check(
        r#"
        const te = new TextEncoder();
        const parts = ['alpha,', 'beta,', '', 'gamma'];
        let i = 0;
        const rs = new ReadableStream({
          pull(c) { if (i < parts.length) c.enqueue(te.encode(parts[i++])); else c.close(); },
        });
        const r = await fetch(BASE + '/echo', {
          method: 'POST', body: rs, duplex: 'half', headers: { 'content-type': 'text/x' },
        });
        const e = await r.json();
        const h = Object.fromEntries(e.headers);
        console.log(e.method, e.body, h['transfer-encoding'], h['content-length'], h['content-type'], rs.locked);
        const req = new Request(BASE + '/echo', {
          method: 'PUT', duplex: 'half',
          body: ReadableStream.from([te.encode('x'), te.encode('y')]),
        });
        const e2 = await (await fetch(req)).json();
        console.log(e2.method, e2.body, req.bodyUsed);
        const gz = await fetch(BASE + '/gz', { method: 'POST', duplex: 'half', body: ReadableStream.from([te.encode('12345')]) });
        const text = await gz.text();
        console.log(gz.headers.get('content-encoding'), text.length, text.slice(0, 24));
        const plain = await (await fetch(BASE + '/gz', { method: 'POST', body: '1234' })).text();
        console.log(plain.length, plain.slice(0, 5));
        "#,
        "POST alpha,beta,gamma chunked undefined text/x true\nPUT xy true\n\
         gzip 1702 5 compressed hello compr\n1702 4 com\n",
    );
}

#[test]
fn streamed_upload_reaches_the_server_before_the_body_ends() {
    check(
        r#"
        const te = new TextEncoder();
        const K = 'k' + Math.random().toString(36).slice(2);
        let step = 0;
        const rs = new ReadableStream({
          async pull(c) {
            if (step === 0) { step++; c.enqueue(te.encode('first')); return; }
            if (step === 1) {
              step++;
              let seen = false;
              for (let n = 0; n < 200 && !seen; n++) {
                seen = (await (await fetch(BASE + '/flag?k=' + K)).text()) === 'yes';
                if (!seen) await new Promise(res => setTimeout(res, 10));
              }
              console.log('server had the first chunk before the last was produced:', seen);
              c.enqueue(te.encode('-last'));
              return;
            }
            c.close();
          },
        }, { highWaterMark: 0 });
        const r = await fetch(BASE + '/upload-signal?k=' + K, { method: 'POST', body: rs, duplex: 'half' });
        console.log((await r.json()).body);
        "#,
        "server had the first chunk before the last was produced: true\nfirst-last\n",
    );
}

#[test]
fn streamed_upload_errors_abort_and_redirects() {
    check(
        r#"
        const te = new TextEncoder();
        const boom = new ReadableStream({
          start(c) { c.enqueue(te.encode('x')); },
          pull(c) { c.error(new Error('boom')); },
        });
        try { await fetch(BASE + '/echo', { method: 'POST', body: boom, duplex: 'half' }); }
        catch (e) { console.log(e.name, e.message, e.cause.message); }
        const ac = new AbortController();
        let cancelled = null;
        const endless = new ReadableStream({
          start(c) { c.enqueue(te.encode('x')); },
          pull() { return new Promise(() => {}); },
          cancel(reason) { cancelled = reason && reason.name; },
        });
        setTimeout(() => ac.abort(), 50);
        try { await fetch(BASE + '/echo', { method: 'POST', body: endless, duplex: 'half', signal: ac.signal }); }
        catch (e) { console.log('abort', e.name, cancelled); }
        try {
          await fetch(BASE + '/r307', { method: 'POST', duplex: 'half', body: ReadableStream.from([te.encode('a')]) });
        } catch (e) { console.log(e.message, e.cause.message); }
        const r = await fetch(BASE + '/r303', { method: 'POST', duplex: 'half', body: ReadableStream.from([te.encode('a')]) });
        const e = await r.json();
        console.log(r.redirected, e.method, JSON.stringify(e.body));
        "#,
        "TypeError fetch failed boom\nabort AbortError AbortError\n\
         fetch failed cannot follow a redirect with a streamed request body\ntrue GET \"\"\n",
    );
}

/// A streamed request body keeps going while the response is read (Node 22
/// does this over HTTP/1.1 with `duplex: 'half'`, its only value): each
/// chunk waits for the echo of the one before. An upload failing after the
/// response head ends the response body (`terminated`); chunks of other
/// types are written as Node's fetch writes them. (Recorded from Node 22.)
#[test]
fn full_duplex_upload_runs_while_the_response_is_read() {
    check(
        r#"
        const te = new TextEncoder(), td = new TextDecoder();
        // Each chunk after the first waits for the echo of the one before:
        // only an upload that goes on while the response is read finishes.
        let n = 0, echoed = 0, wake = null;
        const body = new ReadableStream({
          async pull(c) {
            if (n === 3) { c.close(); return; }
            while (echoed < n) await new Promise((r) => { wake = r; });
            c.enqueue(te.encode('m' + n++));
          },
        }, { highWaterMark: 0 });
        const ac = new AbortController();
        const guard = setTimeout(() => ac.abort(), 20000);
        const res = await fetch(BASE + '/duplex', { method: 'POST', body, duplex: 'half', signal: ac.signal });
        console.log('response', res.status, 'before the upload ended:', n < 3);
        let got = '';
        for await (const chunk of res.body) {
          got += td.decode(chunk);
          echoed = got.split('echo:').length - 1;
          if (wake) { const w = wake; wake = null; w(); }
        }
        clearTimeout(guard);
        console.log(got);

        // The upload failing once the response is out ends the response body.
        let step = 0;
        const failing = new ReadableStream({
          async pull(c) {
            if (step++ === 0) { c.enqueue(te.encode('a')); return; }
            while (echoed < 1) await new Promise((r) => { wake = r; });
            c.error(new Error('boom'));
          },
        }, { highWaterMark: 0 });
        echoed = 0;
        const r2 = await fetch(BASE + '/duplex', { method: 'POST', body: failing, duplex: 'half' });
        console.log('response', r2.status);
        try {
          let text = '';
          for await (const chunk of r2.body) {
            text += td.decode(chunk);
            echoed = text.split('echo:').length - 1;
            if (wake) { const w = wake; wake = null; w(); }
          }
          console.log('body ended', text);
        } catch (e) { console.log('body error', e.name, e.message, e.cause && e.cause.message); }

        // Chunks of other types, as Node's fetch writes them.
        for (const v of ['stré', new Uint16Array([0x6968]), new DataView(new Uint8Array([111, 107]).buffer), new ArrayBuffer(2), { a: 1 }, null, 7]) {
          const s = new ReadableStream({ start(c) { c.enqueue(v); c.close(); } });
          try {
            const e = await (await fetch(BASE + '/echo', { method: 'POST', body: s, duplex: 'half' })).json();
            console.log('sent', JSON.stringify(e.body));
          } catch (e) { console.log(e.name, e.message, e.cause.name, e.cause.code, e.cause.message); }
        }
        "#,
        "response 200 before the upload ended: true\n\
         echo:m0echo:m1echo:m2end\n\
         response 200\n\
         body error TypeError terminated boom\n\
         sent \"stré\"\n\
         sent \"hi\"\n\
         sent \"ok\"\n\
         TypeError fetch failed TypeError ERR_INVALID_ARG_TYPE The \"chunk\" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received an instance of ArrayBuffer\n\
         TypeError fetch failed TypeError ERR_INVALID_ARG_TYPE The \"string\" argument must be of type string or an instance of Buffer or ArrayBuffer. Received an instance of Object\n\
         TypeError fetch failed TypeError ERR_INVALID_ARG_TYPE The \"string\" argument must be of type string or an instance of Buffer or ArrayBuffer. Received null\n\
         TypeError fetch failed TypeError ERR_INVALID_ARG_TYPE The \"string\" argument must be of type string or an instance of Buffer or ArrayBuffer. Received type number (7)\n",
    );
}

/// `RequestInit` checks in Node's order and words: every enum (and a
/// symbol in any string member) before anything else, `duplex: 'full'`
/// refused like any unknown value. (Recorded from Node 22.)
#[test]
fn request_init_conversion_matches_node() {
    check(
        r#"
        const rs = () => new ReadableStream();
        const tries = [
          { method: 'POST', body: rs(), duplex: 'full' },
          { method: 'POST', body: rs() },
          { method: 'POST', body: rs(), duplex: undefined },
          { method: 'POST', body: rs(), duplex: null },
          { duplex: 'full' },
          { duplex: '' },
          { duplex: Symbol('s') },
          { duplex: 'x', redirect: 'y' },
          { duplex: 'x', mode: 'y' },
          { cache: 'x', duplex: 'y' },
          { credentials: 'x' },
          { referrerPolicy: 'x', mode: 'y' },
          { duplex: 'x', method: 'TRACE' },
          { duplex: 'x', body: 'z' },
          { redirect: Symbol('r') },
          { mode: 'navigate' },
          { method: 'POST', body: rs(), duplex: { toString() { return 'half'; } } },
          { duplex: 'half' },
        ];
        for (const init of tries) {
          try { const r = new Request('http://a/', init); console.log('ok', r.duplex); }
          catch (e) { console.log(e.name, e.message); }
        }
        try { await fetch('http://127.0.0.1:1/', { method: 'POST', body: rs(), duplex: 'full' }); }
        catch (e) { console.log('fetch', e.name, e.message); }
        "#,
        "TypeError Request constructor: full is not an accepted type. Expected one of half.\n\
         TypeError RequestInit: duplex option is required when sending a body.\n\
         TypeError RequestInit: duplex option is required when sending a body.\n\
         TypeError Request constructor: null is not an accepted type. Expected one of half.\n\
         TypeError Request constructor: full is not an accepted type. Expected one of half.\n\
         TypeError Request constructor:  is not an accepted type. Expected one of half.\n\
         TypeError Request constructor: init.duplex is a symbol, which cannot be converted to a DOMString.\n\
         TypeError Request constructor: y is not an accepted type. Expected one of follow, manual, error.\n\
         TypeError Request constructor: y is not an accepted type. Expected one of navigate, same-origin, no-cors, cors.\n\
         TypeError Request constructor: x is not an accepted type. Expected one of default, no-store, reload, no-cache, force-cache, only-if-cached.\n\
         TypeError Request constructor: x is not an accepted type. Expected one of omit, same-origin, include.\n\
         TypeError Request constructor: x is not an accepted type. Expected one of , no-referrer, no-referrer-when-downgrade, same-origin, origin, strict-origin, origin-when-cross-origin, strict-origin-when-cross-origin, unsafe-url.\n\
         TypeError Request constructor: x is not an accepted type. Expected one of half.\n\
         TypeError Request constructor: x is not an accepted type. Expected one of half.\n\
         TypeError Request constructor: init.redirect is a symbol, which cannot be converted to a DOMString.\n\
         TypeError Request constructor: invalid request mode navigate.\n\
         ok half\n\
         ok half\n\
         fetch TypeError Request constructor: full is not an accepted type. Expected one of half.\n",
    );
}

/// The ALPN protocols a TLS ClientHello offers (`None` without the
/// extension), parsed from the handshake bytes read off `conn`.
fn client_hello_alpn(conn: &mut TcpStream) -> std::io::Result<Option<Vec<String>>> {
    let bad = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    // The handshake message, gathered across records.
    let mut hs = Vec::new();
    loop {
        let mut head = [0u8; 5];
        conn.read_exact(&mut head)?;
        if head[0] != 22 {
            return Err(bad());
        }
        let mut rec = vec![0u8; usize::from(u16::from_be_bytes([head[3], head[4]]))];
        conn.read_exact(&mut rec)?;
        hs.extend_from_slice(&rec);
        if hs.len() >= 4 {
            let len = (usize::from(hs[1]) << 16) | (usize::from(hs[2]) << 8) | usize::from(hs[3]);
            if hs.len() >= 4 + len {
                break;
            }
        }
    }
    if hs[0] != 1 {
        return Err(bad());
    }
    fn take_at<'a>(hs: &'a [u8], at: &mut usize, n: usize) -> std::io::Result<&'a [u8]> {
        let s = hs
            .get(*at..*at + n)
            .ok_or(std::io::ErrorKind::InvalidData)?;
        *at += n;
        Ok(s)
    }
    let mut at = 4 + 2 + 32;
    let hs = &hs[..];
    let mut take = |n: usize| take_at(hs, &mut at, n);
    let sid = usize::from(take(1)?[0]);
    take(sid)?;
    let suites = take(2)?;
    let suites = usize::from(u16::from_be_bytes([suites[0], suites[1]]));
    take(suites)?;
    let comp = usize::from(take(1)?[0]);
    take(comp)?;
    let exts = take(2)?;
    let mut left = usize::from(u16::from_be_bytes([exts[0], exts[1]]));
    while left >= 4 {
        let h = take(4)?;
        let ty = u16::from_be_bytes([h[0], h[1]]);
        let len = usize::from(u16::from_be_bytes([h[2], h[3]]));
        let body = take(len)?;
        left = left.saturating_sub(4 + len);
        if ty == 16 {
            let mut protos = Vec::new();
            let mut i = 2;
            while i < body.len() {
                let n = usize::from(body[i]);
                let p = body.get(i + 1..i + 1 + n).ok_or_else(bad)?;
                protos.push(String::from_utf8_lossy(p).into_owned());
                i += 1 + n;
            }
            return Ok(Some(protos));
        }
    }
    Ok(None)
}

/// Node 22's fetch speaks HTTP/1.1 only: undici offers ALPN `http/1.1`
/// alone (recorded from Node 22.13 with a TLS server's `ALPNCallback`), so
/// a server that would pick h2 never gets the chance. A raw listener reads
/// each ClientHello, notes its ALPN offer and hangs up (the fetch fails).
/// The streamed-upload path offers `http/1.1` as undici does; rsurl's
/// HTTP/1.1 mode, which carries the other requests, sends no ALPN at all.
#[test]
fn https_fetch_never_offers_h2() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let offers = Arc::new(Mutex::new(Vec::new()));
    let seen = offers.clone();
    thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let alpn = client_hello_alpn(&mut conn).ok();
            seen.lock().unwrap().push(alpn);
        }
    });
    let out = run(&format!(
        r#"
        const url = 'https://127.0.0.1:{port}/';
        const tries = [
          ['buffered GET', {{}}],
          ['buffered POST', {{ method: 'POST', body: 'x' }}],
          ['streamed POST', {{ method: 'POST', duplex: 'half', body: new ReadableStream({{
            start(c) {{ c.enqueue(new Uint8Array([1])); c.close(); }} }}) }}],
        ];
        for (const [name, init] of tries) {{
          try {{ await fetch(url, init); console.log(name, 'resolved'); }}
          catch (e) {{ console.log(name, e.name, e.message); }}
        }}
        "#
    ));
    assert_eq!(
        out,
        "buffered GET TypeError fetch failed\n\
         buffered POST TypeError fetch failed\n\
         streamed POST TypeError fetch failed\n"
    );
    let offers = offers.lock().unwrap().clone();
    assert_eq!(
        offers,
        vec![
            Some(None),
            Some(None),
            Some(Some(vec!["http/1.1".to_string()]))
        ],
        "ALPN offered per connection"
    );
}
