//! The structured clone and message passing between threads (ROADMAP §4.3 /
//! §4.5), driven through `kataan run` over the fixtures in
//! `testdata/node/threads/` and `testdata/node/fork/`, whose `.expected`
//! outputs were recorded from Node 22 (the tests do not need `node`).
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.extend(rel.split('/'));
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` from an unrelated directory; checks it exits
/// 0 and prints the expected output.
fn check(rel: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout, expected(rel), "{rel}\nstderr:\n{stderr}");
    assert_eq!(out.status.code(), Some(0), "{rel}\nstderr:\n{stderr}");
}

/// `structuredClone`: primitives and wrappers, Date / RegExp, Map / Set with
/// cycles and shared references, buffers and views (resizable, length
/// tracking), transfer (detaching), `markAsUntransferable`,
/// SharedArrayBuffer sharing, errors (constructor, message, cause, stack),
/// Blob / File, and V8's `DataCloneError` messages as `DOMException`s.
#[test]
fn structured_clone() {
    check("threads/clone.js");
}

/// `EventTarget` / `Event` / `MessageEvent`, and `MessageChannel` /
/// `MessagePort` (ordering, `on` / `addEventListener` / `onmessage`, `start`,
/// `close` on both ends, `receiveMessageOnPort`, transfer lists, a port
/// moved through another port with its queue, `ref` / `unref`) and
/// `BroadcastChannel` on one thread.
#[test]
fn message_channels() {
    check("threads/channel.js");
}

/// `worker_threads`: `workerData` with a `transferList`, a `MessagePort`
/// transferred to a worker, transfer lists both ways, structured clones
/// through a worker, `BroadcastChannel` across threads, environment data,
/// `eval: true` workers (and their errors), `resourceLimits`.
#[test]
fn worker_messaging() {
    check("threads/workers.js");
}

/// SharedArrayBuffer and Atomics across workers: shared memory, a
/// cross-thread `Atomics.wait` / `notify` handshake, `Atomics.waitAsync`,
/// four workers' `Atomics.add` on one counter, `terminate()` of a worker
/// blocked in `Atomics.wait`, a shared `WebAssembly.Memory`'s buffer.
#[test]
fn shared_memory_atomics() {
    check("threads/atomics.js");
}

/// `child_process.fork` with `serialization: 'advanced'`: structured clones
/// over the IPC channel.
#[test]
fn fork_advanced_serialization() {
    check("fork/advanced.js");
}
