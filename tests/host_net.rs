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

/// TLS 1.3 against a test CA: ALPN, peer certificate details, a large
/// echo, the verification failures by OpenSSL's codes
/// (`UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `ERR_TLS_CERT_ALTNAME_INVALID`),
/// `rejectUnauthorized: false`; https requests through the keep-alive agent.
#[test]
fn tls_and_https() {
    assert_eq!(run("tls.js"), expected("tls.js"));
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
    for (name, ..) in kataan::host::nodelib::LAZY {
        src.push_str(&format!(
            "console.log({name:?} + ': ' + Object.keys(require({name:?})).sort().join(','));\n"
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
    for (name, _, exports, _) in kataan::host::nodelib::LAZY {
        let mut e: Vec<&str> = exports.to_vec();
        e.sort_unstable();
        want.push_str(&format!("{name}: {}\n", e.join(",")));
    }
    assert_eq!(stdout, want);
}
