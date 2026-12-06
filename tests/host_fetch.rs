//! `fetch` / `Headers` / `Request` / `Response` (ROADMAP §4.4), against a
//! local HTTP/1.1 server started by the test on `127.0.0.1:0` — no external
//! network. Each test runs a script (an async IIFE) on an `Interp` with the
//! full host runtime, drives the event loop to completion, and compares the
//! captured `console.log` output.
#![cfg(feature = "fetch")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::OnceLock;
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

struct Req {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn read_request(conn: &TcpStream) -> std::io::Result<Req> {
    let mut r = BufReader::new(conn.try_clone()?);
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
    let len = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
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
        "/echo" => {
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
        console.log(chunks.join('|'), chunks.length >= 2, ticksAtFirst < ticks, ticks >= 10);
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
