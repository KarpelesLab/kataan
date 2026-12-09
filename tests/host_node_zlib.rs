//! `node:zlib` (ROADMAP §4.5), driven through `kataan run` over the
//! fixtures in `testdata/node/zlib/`.
//!
//! Compressed bytes differ between zlib implementations, so the fixtures
//! print only what decompression gives back. `vectors.json` holds data
//! Node 22's real zlib / brotli compressed (`make_vectors.js`), which the
//! fixtures decompress here (Node → kataan); each `.expected` was recorded
//! from Node 22 (`node <fixture> > <fixture>.expected`), so these tests do
//! not need `node`. The kataan → Node direction is checked by
//! [`node_reads_what_kataan_compresses`] when `node` is installed.
#![cfg(all(feature = "cli", feature = "compression"))]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("zlib");
    p.push(rel);
    p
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

fn check(rel: &str) {
    let got = run(rel);
    let want = std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n");
    if got != want {
        let first = got
            .lines()
            .zip(want.lines())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| got.lines().count().min(want.lines().count()));
        panic!(
            "{rel}: output differs from Node's at line {}\n  got:  {:?}\n  want: {:?}",
            first + 1,
            got.lines().nth(first),
            want.lines().nth(first)
        );
    }
}

/// The asynchronous forms, which run on the I/O pool: large round trips,
/// concurrent calls, the async context in their callbacks, errors, a stream
/// destroyed or reset with a write in flight, brotli, a stream's event
/// order ('finish' before the last output and 'end').
#[test]
fn async_forms_on_the_pool() {
    check("async.js");
}

/// Exports, constants, codes, legacy names, classes, stream internals,
/// `crc32`, `flush` / `params` / `reset` / `close`, `bytesWritten`, `info`.
#[test]
fn api_surface_and_stream_methods() {
    check("api.js");
}

/// zlib's messages / codes / errnos for corrupt and truncated data, option
/// and argument validation, `maxOutputLength`, dictionaries, async errors.
#[test]
fn errors_match_node() {
    check("errors.js");
}

/// Node-compressed vectors decompress (sync, callback, streams, flush
/// points), and our own output round-trips.
#[test]
fn node_vectors_round_trip() {
    check("roundtrip.js");
}

/// `import` of `node:zlib`: the named and default exports.
#[test]
fn es_module_import() {
    check("esm.mjs");
}

/// What kataan compresses (every format, levels, strategies, window sizes,
/// dictionaries, flushed streams) decompresses with Node's real zlib /
/// brotli. Skipped when `node` is not installed.
#[test]
fn node_reads_what_kataan_compresses() {
    let has_node = Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_node {
        eprintln!("node is not installed: skipping the kataan -> node round trip");
        return;
    }
    let exported = run("export.js");
    let dir = std::env::temp_dir().join(format!("kataan-zlib-export-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let json = dir.join("export.json");
    std::fs::write(&json, &exported).expect("write export");
    let out = Command::new("node")
        .arg(fixture("verify.js"))
        .arg(&json)
        .output()
        .expect("spawn node");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(
        out.status.success(),
        "verify.js failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let last = stdout.lines().last().unwrap_or_default();
    assert!(
        last.starts_with("verified ") && !last.contains("failed"),
        "node could not read kataan's output:\n{stdout}"
    );
}
