//! `node:dgram` (UDP), driven through `kataan run` over the fixtures in
//! `testdata/node/dgram/`. Every fixture binds its own sockets on loopback
//! (port 0) and prints only what does not depend on ports or timing; the
//! `.expected` outputs were recorded from Node 22.
#![cfg(all(feature = "cli", feature = "net"))]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("dgram");
    p.push(rel);
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` and returns its stdout, asserting success.
fn run(rel: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

/// Argument checks and their error codes, bind / implicit bind, every
/// `send` overload, `rinfo`, `EMSGSIZE` / `EADDRINUSE` / lookup errors,
/// socket options, connected sockets (filtering, `disconnect`), `close`
/// order and an immediate rebind of the freed port, `AbortSignal`,
/// `unref`.
#[test]
fn dgram_sockets() {
    assert_eq!(run("dgram.js"), expected("dgram.js"));
}

/// IPv6 loopback from an ES module (skipped where `::1` cannot be bound).
#[test]
fn dgram_ipv6_from_esm() {
    if std::net::UdpSocket::bind("[::1]:0").is_err() {
        return;
    }
    assert_eq!(run("ipv6.mjs"), expected("ipv6.mjs"));
}

/// Multicast membership (Linux: other systems differ in what joining on
/// the loopback interface does and which errors they report).
#[cfg(target_os = "linux")]
#[test]
fn dgram_multicast_membership() {
    assert_eq!(run("multicast.js"), expected("multicast.js"));
}
