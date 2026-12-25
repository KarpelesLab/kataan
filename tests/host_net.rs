//! The networking core of the Node runtime (ROADMAP §4.5): `node:net`,
//! `node:http`, `node:https` / `node:tls`, `node:dns` and `node:readline`,
//! driven through `kataan run` over the fixtures in `testdata/node/net/`.
//! Every fixture talks to its own servers on `127.0.0.1` (port 0) and prints
//! only what does not depend on ports or timing; the `.expected` outputs
//! were recorded from Node 22 (`node <fixture> > <fixture>.expected`), so
//! the tests do not need `node`.
#![cfg(all(feature = "cli", feature = "net"))]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("net");
    p.extend(rel.split('/'));
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` (with `stdin` piped in) and returns its
/// stdout, asserting success.
fn run_with(rel: &str, stdin: &[u8]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kataan");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin)
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait for kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

fn run(rel: &str) -> String {
    run_with(rel, b"")
}

/// TCP: address syntax, a round trip with its event order, half-open
/// sockets, idle timeouts, `ECONNREFUSED` / `EADDRINUSE`, bad ports, write
/// after end, 50 concurrent echo connections.
#[test]
fn net_sockets_and_servers() {
    assert_eq!(run("net.js"), expected("net.js"));
}

/// Unix-domain sockets: `listen(path)` / `connect(path)` / `{ path }`,
/// `server.address()` as the path, the socket file removed on `close`,
/// `ENOENT` / `EADDRINUSE`, many clients, and HTTP over a socket path
/// (`listen(path)` + `http.request({ socketPath })`). (Windows has no
/// Unix-domain sockets in std; there `ERR_NOT_SUPPORTED` stands.)
#[cfg(unix)]
#[test]
fn net_unix_domain_sockets() {
    assert_eq!(run("unix.js"), expected("unix.js"));
}

/// A paused reader stops an 8 MiB transfer (`write()` returns `false`,
/// `drain` follows) and every byte arrives intact once it resumes.
#[test]
fn net_backpressure() {
    assert_eq!(run("backpressure.js"), expected("backpressure.js"));
}

/// HTTP/1.1: headers, length and chunked bodies both ways, keep-alive
/// socket reuse, HEAD / 204 / 404, pipelining and trailers on the wire,
/// HTTP/1.0, a malformed request, 100-continue, upgrade, response
/// backpressure, errors, `close()` dropping idle keep-alive connections.
#[test]
fn http_server_and_client() {
    assert_eq!(run("http.js"), expected("http.js"));
}

/// HTTP/1.1 framing and injection guards (llhttp's strict mode, on the
/// server and the client parser): bare LF / lone CR, Transfer-Encoding with
/// Content-Length, obs-fold, control characters in values, chunk-size
/// overflow, bounded trailers and chunk ends; request paths past U+00FF,
/// CR / LF in a statusMessage or in early hints.
#[test]
fn http_strict_parsing_and_injection_guards() {
    assert_eq!(run("http-strict.js"), expected("http-strict.js"));
}

/// The diagnostics channels node:http and node:net publish to (client
/// request created / start / error, response finish; server request start,
/// response created / finish; `net.client.socket` / `net.server.socket`;
/// the `net.server.listen` tracing channel), in Node's order and shape.
#[test]
fn http_and_net_diagnostics_channels() {
    assert_eq!(run("http-channels.js"), expected("http-channels.js"));
}

/// fetch's `undici:*` diagnostics channels: request create (with
/// `addHeader` reaching the server) / sendHeaders / bodySent / headers /
/// trailers / error, with the fields APM tools read, a redirect hop as a
/// request of its own.
#[cfg(feature = "fetch")]
#[test]
fn fetch_undici_diagnostics_channels() {
    assert_eq!(run("fetch-channels.js"), expected("fetch-channels.js"));
}

/// HTTP server limits: `headersTimeout` / `requestTimeout` (408, or
/// `clientError`), their defaults and validation, idle keep-alive
/// connections left alone, `maxRequestsPerSocket` with `'dropRequest'`.
#[test]
fn http_server_timeouts_and_request_limits() {
    assert_eq!(run("http-timeouts.js"), expected("http-timeouts.js"));
}

/// TLS 1.3 against a test CA: ALPN, peer certificate details, a large
/// echo, the verification failures by OpenSSL's codes
/// (`UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `ERR_TLS_CERT_ALTNAME_INVALID`),
/// `rejectUnauthorized: false`; https requests through the keep-alive agent.
#[test]
fn tls_and_https() {
    assert_eq!(run("tls.js"), expected("tls.js"));
}

/// `tls.connect({ checkServerIdentity })` judging the verified peer (an
/// Error it returns destroys the socket with it), and
/// `tls.checkServerIdentity` over escaped (quoted) subjectaltname entries.
#[test]
fn tls_check_server_identity() {
    assert_eq!(run("tls-identity.js"), expected("tls-identity.js"));
}

/// Client certificates (`requestCert` / `rejectUnauthorized` / `ca` on the
/// server, `key` + `cert` or a secure context on the client, over https
/// too), PKCS#12 identities and their errors, session resumption
/// (`'session'`, `session`, `isSessionReused`), `tls.rootCertificates`.
#[test]
fn tls_client_certificates_pfx_and_sessions() {
    assert_eq!(run("tls-mtls.js"), expected("tls-mtls.js"));
}

/// TLS over an existing stream: STARTTLS upgrading both ends of a plain
/// socket, `tls.connect({ socket })` over a socket still connecting and
/// over a Duplex that is not a socket.
#[test]
fn tls_over_existing_streams() {
    assert_eq!(run("tls-upgrade.js"), expected("tls-upgrade.js"));
}

/// A server TLSSocket wrapped around a plain socket by hand: `requestCert`
/// asks for the client's certificate, but (no tls.Server behind it) nothing
/// judges it after the handshake — `authorized` false, `authorizationError`
/// null, not destroyed — and only an explicit `rejectUnauthorized: true`
/// refuses a client without one.
#[test]
fn tls_wrapped_server_request_cert() {
    assert_eq!(
        run("tls-wrap-requestcert.js"),
        expected("tls-wrap-requestcert.js")
    );
}

/// Session and certificate details: `getPeerCertificate(true)` (RSA and EC
/// fields, the issuer chain to a self-signed root), `getCertificate`,
/// `getX509Certificate` / `getPeerX509Certificate`, `getCipher` /
/// `getEphemeralKeyInfo`, `exportKeyingMaterial` agreeing on both ends
/// (sockets and wrapped streams), `renegotiate` under TLS 1.3, a server's
/// `getSession`, `minVersion` / `maxVersion` / `ecdhCurve` / `ciphers`, and
/// encrypted PEM keys with `passphrase`.
#[test]
fn tls_session_and_certificate_details() {
    assert_eq!(run("tls-details.js"), expected("tls-details.js"));
}

/// TLS 1.2 renegotiation: client- and server-initiated `renegotiate()` over
/// sockets and wrapped streams (`'secure'` on both ends, the callback, data
/// across it), `tls.CLIENT_RENEG_LIMIT` / `CLIENT_RENEG_WINDOW` and
/// `ERR_TLS_SESSION_ATTACK`, `disableRenegotiation()`, argument checks.
#[test]
fn tls_renegotiation() {
    assert_eq!(run("tls-reneg.js"), expected("tls-reneg.js"));
}

/// Key exchange: Node 22's default groups (x25519 first, no post-quantum
/// hybrid), `ecdhCurve` on either end, `getEphemeralKeyInfo()`.
#[test]
fn tls_key_exchange_groups() {
    assert_eq!(run("tls-kex.js"), expected("tls-kex.js"));
}

/// `X25519MLKEM768` when `ecdhCurve` names it (recorded from Node 24, which
/// has it): `getEphemeralKeyInfo()` is `{ type: 'TLSGroup', name }`.
#[test]
fn tls_post_quantum_key_exchange() {
    assert_eq!(run("tls-kex-pq.js"), expected("tls-kex-pq.js"));
}

/// readline over in-memory streams: line splitting, `question`, async
/// iteration, the promise API, the cursor escapes.
#[test]
fn readline_interfaces() {
    assert_eq!(run("readline.js"), expected("readline.js"));
}

/// readline over the process's stdin, a pipe.
#[test]
fn readline_over_stdin_pipe() {
    assert_eq!(
        run_with("readline-stdin.js", b"Ada\nline one\r\nline two\n\nlast"),
        expected("readline-stdin.js")
    );
}

/// `dns.lookup` (callback and promise forms) on literals and `localhost`.
#[test]
fn dns_lookup() {
    assert_eq!(run("dns.js"), expected("dns.js"));
}

/// The modules from ES modules (named exports from the lazy facades).
#[test]
fn networking_from_esm() {
    assert_eq!(run("esm.mjs"), expected("esm.mjs"));
}

/// The export names an ES module `import` sees (the lazy modules' static
/// lists in `nodelib::LAZY`) are exactly the keys each module returns.
#[test]
fn lazy_export_lists_match_the_modules() {
    let dir = std::env::temp_dir().join(format!("kataan-net-exports-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let script = dir.join("exports.js");
    let mut src = String::new();
    let lazy = || {
        kataan::host::nodelib::LAZY
            .iter()
            .filter(|l| kataan::host::nodelib::lazy_built(l.0))
    };
    for (name, ..) in lazy() {
        // (`node:test` is reachable only with its scheme.)
        src.push_str(&format!(
            "console.log({name:?} + ': ' + Object.keys(require(\"node:{name}\")).sort().join(','));\n"
        ));
    }
    std::fs::write(&script, src).expect("write script");
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", script.to_str().expect("utf-8 path")])
        .output()
        .expect("spawn kataan");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let mut want = String::new();
    for (name, _, exports, _) in lazy() {
        let mut e: Vec<&str> = exports.to_vec();
        e.sort_unstable();
        want.push_str(&format!("{name}: {}\n", e.join(",")));
    }
    assert_eq!(stdout, want);
}

// ------------------------------------------------------------------ DNS

/// A tiny authoritative DNS responder for the `resolve*` fixture: a fixed
/// zone over UDP and TCP on one `127.0.0.1` port (no external network).
mod dns_responder {
    use std::io::{Read, Write};
    use std::net::{TcpListener, UdpSocket};

    fn name_bytes(name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for l in name.split('.').filter(|l| !l.is_empty()) {
            out.push(l.len() as u8);
            out.extend_from_slice(l.as_bytes());
        }
        out.push(0);
        out
    }

    fn strs(parts: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts {
            out.push(p.len() as u8);
            out.extend_from_slice(p.as_bytes());
        }
        out
    }

    type Answer = (u16, u32, Vec<u8>);

    /// The answers (type, ttl, rdata) for a question, or the rcode to send
    /// (0x80: truncated, 0xff: no reply at all).
    fn zone(name: &str, qtype: u16, tcp: bool) -> Result<Vec<Answer>, u8> {
        let a = |o: [u8; 4], ttl| (1u16, ttl, o.to_vec());
        let n = name.to_ascii_lowercase();
        Ok(match (n.as_str(), qtype) {
            ("a.test", 1) => vec![a([192, 0, 2, 1], 300), a([192, 0, 2, 2], 60)],
            ("a.test", 28) => {
                let mut v = vec![0x20, 0x01, 0x0d, 0xb8];
                v.extend_from_slice(&[0; 11]);
                v.push(1);
                vec![(28, 120, v)]
            }
            ("alias.test", 1) => vec![(5, 30, name_bytes("a.test")), a([192, 0, 2, 1], 300)],
            ("alias.test", 5) => vec![(5, 30, name_bytes("a.test"))],
            ("mx.test", 15) => {
                let mut m1 = vec![0, 10];
                m1.extend(name_bytes("mail1.test"));
                let mut m2 = vec![0, 20];
                m2.extend(name_bytes("mail2.test"));
                vec![(15, 300, m1), (15, 300, m2)]
            }
            ("txt.test", 16) => vec![
                (16, 300, strs(&["v=spf1 -all"])),
                (16, 300, strs(&["part1", "part2"])),
            ],
            ("srv.test", 33) => {
                let mut v = vec![0, 0, 0, 5, 0x13, 0xc4];
                v.extend(name_bytes("sip.test"));
                vec![(33, 300, v)]
            }
            ("ns.test", 2) => vec![
                (2, 300, name_bytes("ns1.test")),
                (2, 300, name_bytes("ns2.test")),
            ],
            ("soa.test", 6) => {
                let mut v = name_bytes("ns1.test");
                v.extend(name_bytes("hostmaster.test"));
                for x in [2_024_010_101u32, 7200, 3600, 1_209_600, 300] {
                    v.extend_from_slice(&x.to_be_bytes());
                }
                vec![(6, 300, v)]
            }
            ("caa.test", 257) => {
                let mut v = vec![0, 5];
                v.extend_from_slice(b"issue");
                v.extend_from_slice(b"ca.example");
                vec![(257, 300, v)]
            }
            ("naptr.test", 35) => {
                let mut v = vec![0, 100, 0, 10];
                v.extend(strs(&["S", "SIP+D2U", ""]));
                v.extend(name_bytes("_sip._udp.test"));
                vec![(35, 300, v)]
            }
            ("1.2.0.192.in-addr.arpa", 12) => vec![(12, 300, name_bytes("host.test"))],
            ("any.test", 255) => vec![a([192, 0, 2, 9], 300), (16, 300, strs(&["any txt"]))],
            ("big.test", 16) if !tcp => return Err(0x80),
            ("big.test", 16) => (0..20)
                .map(|i| {
                    let text = format!("record number {i:02} {}", "x".repeat(40));
                    (16u16, 300u32, strs(&[text.as_str()]))
                })
                .collect(),
            ("nx.test", _) => return Err(3),
            ("fail.test", _) => return Err(2),
            ("refused.test", _) => return Err(5),
            ("slow.test", _) => return Err(0xff),
            _ => vec![],
        })
    }

    /// The reply to `q`, or `None` to stay silent.
    fn answer(q: &[u8], tcp: bool) -> Option<Vec<u8>> {
        let mut at = 12;
        let mut labels = Vec::new();
        while *q.get(at)? != 0 {
            let n = q[at] as usize;
            labels.push(String::from_utf8_lossy(q.get(at + 1..at + 1 + n)?).into_owned());
            at += 1 + n;
        }
        let qend = at + 5;
        let qtype = u16::from_be_bytes([*q.get(at + 1)?, *q.get(at + 2)?]);
        let name = labels.join(".");
        let mut r = q.get(..qend)?.to_vec();
        r[2] = 0x84 | (q[2] & 1); // QR, AA, RD copied
        r[3] = 0x80; // RA
        match zone(&name, qtype, tcp) {
            Err(0xff) => return None,
            Err(0x80) => r[2] |= 0x02,
            Err(rcode) => r[3] |= rcode,
            Ok(answers) => {
                r[6..8].copy_from_slice(&(answers.len() as u16).to_be_bytes());
                for (t, ttl, data) in answers {
                    r.extend_from_slice(&[0xc0, 12]);
                    r.extend_from_slice(&t.to_be_bytes());
                    r.extend_from_slice(&[0, 1]);
                    r.extend_from_slice(&ttl.to_be_bytes());
                    r.extend_from_slice(&(data.len() as u16).to_be_bytes());
                    r.extend_from_slice(&data);
                }
            }
        }
        Some(r)
    }

    /// Starts the responder; returns its port.
    pub(crate) fn start() -> u16 {
        loop {
            let tcp = TcpListener::bind("127.0.0.1:0").expect("bind tcp");
            let port = tcp.local_addr().expect("addr").port();
            let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)) else {
                continue;
            };
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                while let Ok((n, from)) = udp.recv_from(&mut buf) {
                    if let Some(r) = answer(&buf[..n], false) {
                        let _ = udp.send_to(&r, from);
                    }
                }
            });
            std::thread::spawn(move || {
                for mut s in tcp.incoming().flatten() {
                    let mut len = [0u8; 2];
                    if s.read_exact(&mut len).is_err() {
                        continue;
                    }
                    let mut q = vec![0u8; u16::from_be_bytes(len) as usize];
                    if s.read_exact(&mut q).is_err() {
                        continue;
                    }
                    if let Some(r) = answer(&q, true) {
                        let mut framed = (r.len() as u16).to_be_bytes().to_vec();
                        framed.extend_from_slice(&r);
                        let _ = s.write_all(&framed);
                    }
                }
            });
            return port;
        }
    }
}

/// `dns.resolve*` / `reverse` / `Resolver` / `dns.promises` against the
/// local responder: every record type, CNAME chains, TTLs, `ANY`, a
/// truncated answer retried over TCP, NXDOMAIN / NODATA / SERVFAIL /
/// REFUSED / timeout errors, `setServers` / `getServers`, `cancel`.
/// (`KATAAN_RECORD_DNS=1` re-records the expected output with `node`.)
#[test]
fn dns_resolve_queries() {
    let port = dns_responder::start().to_string();
    let path = fixture("dns-resolve.js");
    let record = std::env::var_os("KATAAN_RECORD_DNS").is_some();
    let mut cmd = if record {
        Command::new("node")
    } else {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kataan"));
        c.arg("run");
        c
    };
    let out = cmd
        .arg(&path)
        .arg(&port)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(
        out.status.success(),
        "{}\n{}",
        stdout,
        String::from_utf8_lossy(&out.stderr)
    );
    if record {
        std::fs::write(fixture("dns-resolve.js.expected"), &stdout).expect("record");
    }
    assert_eq!(stdout, expected("dns-resolve.js"));
}
