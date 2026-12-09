//! `node:cluster`, driven through `kataan run` over the fixtures in
//! `testdata/node/cluster/`: the primary forks kataan workers (over
//! `child_process.fork`'s IPC channel), only the primary prints, and
//! nothing printed depends on ports, PIDs or timing. The `.expected`
//! outputs were recorded from Node 22.
#![cfg(all(feature = "cli", feature = "net"))]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("cluster");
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

/// `isPrimary` / `isWorker`, `settings` / `setupPrimary`, `fork(env)`,
/// `workers`, `Worker` (`send`, `disconnect` from either side, `kill`,
/// `isDead`, `isConnected`, `exitedAfterDisconnect`, `state`), the
/// `fork` / `online` / `message` / `disconnect` / `exit` / `setup`
/// events, and a worker's listen failing on a port in use.
#[test]
fn cluster_workers_and_events() {
    assert_eq!(run("basics.js"), expected("basics.js"));
}

/// Two workers `http.createServer().listen(0, "127.0.0.1")`: one shared
/// port, connections spread round-robin by the primary, the client's
/// address and the shared port seen by the workers, `cluster.disconnect`.
#[test]
fn cluster_workers_share_an_http_port() {
    assert_eq!(run("http.js"), expected("http.js"));
}
