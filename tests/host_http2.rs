//! `node:http2` (ROADMAP §4.5) driven through `kataan run` over the
//! `testdata/node/net/http2*.js` fixtures: h2c with prior knowledge and h2
//! over TLS (ALPN), the core stream API both ways, flow control, trailers,
//! resets, PING / SETTINGS / GOAWAY, the compatibility API, `allowHTTP1`
//! and `respondWithFile`, receive-side flow control, server push, ALTSVC /
//! ORIGIN, the socket proxies, custom settings, the limits and shutdown
//! ordering. Every fixture serves itself on `127.0.0.1:0` and
//! prints only what does not depend on ports or timing; the `.expected`
//! outputs were recorded from Node 22 (`node <fixture> > <fixture>.expected`).
#![cfg(all(feature = "cli", feature = "net"))]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn fixture(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("net");
    p.push(name);
    p
}

fn expected(name: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{name}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` and returns its stdout, asserting success.
fn run(name: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(name).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .output()
        .expect("run kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{name} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

/// h2c: the helpers (constants, default / packed settings), the core
/// stream API (respond, bodies past the flow-control windows both ways,
/// backpressure, trailers, HEAD / 204, informational headers, header
/// validation errors, resets either way and their codes, 20 concurrent
/// streams), PING, SETTINGS, GOAWAY with and without an error, and the
/// compatibility request / response.
#[test]
fn http2_cleartext() {
    assert_eq!(run("http2.js"), expected("http2.js"));
}

/// h2 over TLS with a test CA: a secure server (ALPN `h2`), `allowHTTP1`
/// serving an https client on the same port, verification failures and
/// `rejectUnauthorized: false`, `unknownProtocol`, `respondWithFile`.
#[test]
fn http2_over_tls() {
    assert_eq!(run("http2-tls.js"), expected("http2-tls.js"));
}

/// Receive-side flow control: a stream nobody reads stalls its sender at
/// the initial window (seen from a raw-socket peer, both directions), and a
/// paused download between http2 endpoints resumes cleanly.
#[test]
fn http2_flow_control() {
    assert_eq!(run("http2-flow.js"), expected("http2-flow.js"));
}

/// Server push: `pushStream`, `pushAllowed`, the client's `stream` / `push`
/// events, nested pushes, `enablePush: false`, a reset pushed stream and
/// `createPushResponse`.
#[test]
fn http2_push() {
    assert_eq!(run("http2-push.js"), expected("http2-push.js"));
}

/// ALTSVC and ORIGIN frames, the guarding `session.socket` proxies, and
/// custom SETTINGS parameters.
#[test]
fn http2_extensions() {
    assert_eq!(run("http2-ext.js"), expected("http2-ext.js"));
}

/// Header list and header block limits, `maxSessionMemory` (about where
/// Node refuses) and `maxSessionRejectedStreams`, `peerMaxConcurrentStreams`,
/// `paddingStrategy`.
#[test]
fn http2_limits() {
    assert_eq!(run("http2-limits.js"), expected("http2-limits.js"));
}

/// Both sides closing or destroying their sessions at once.
#[test]
fn http2_shutdown() {
    assert_eq!(run("http2-shutdown.js"), expected("http2-shutdown.js"));
}

/// The wire as a raw-socket peer sees it: END_STREAM folded into the last
/// DATA frame (or not) for each way a response or request ends, and the
/// padding strategies with `selectPadding`.
#[test]
fn http2_wire() {
    assert_eq!(run("http2-wire.js"), expected("http2-wire.js"));
}

/// Stream priorities as Node 22 has them: the options validated, then
/// ignored both ways; malformed PRIORITY frames and self-dependencies.
#[test]
fn http2_priority() {
    assert_eq!(run("http2-priority.js"), expected("http2-priority.js"));
}

/// Server push past the client's `maxConcurrentStreams`: responses held
/// back on the server, promises refused on the client.
#[test]
fn http2_push_limit() {
    assert_eq!(run("http2-push-limit.js"), expected("http2-push-limit.js"));
}

/// Abuse limits: a PING flood whose acknowledgements are never read ends
/// with a flooding error, streams opened and reset before an answer (rapid
/// reset) end the connection, a well-behaved PING exchange stays up.
#[test]
fn http2_flood_limits() {
    assert_eq!(run("http2-flood.js"), expected("http2-flood.js"));
}
