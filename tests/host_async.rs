//! `node:async_hooks`, `node:diagnostics_channel`, `node:perf_hooks` and
//! `node:trace_events` (ROADMAP §4.5), driven through `kataan run` over the
//! fixtures in `testdata/node/async/`. The `.expected` outputs were recorded
//! from Node 22 (`node <fixture> > <fixture>.expected`); the fixtures print
//! no timing values, only shapes, booleans and orderings.
//!
//! The AsyncLocalStorage fixtures run in each execution tier
//! (`KATAAN_JIT=0`, `eager` and the default), since the store must follow
//! `await` through the compiled tiers' resumption paths too.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("async");
    p.push(rel);
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` with `env` set and returns its stdout,
/// asserting success.
fn run_env(rel: &str, env: &[(&str, &str)]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kataan"));
    cmd.args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{rel} ({env:?}) failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

/// The fixture's output matches Node's in every tier.
fn check_tiers(rel: &str) {
    let want = expected(rel);
    for tier in ["0", "eager", "default"] {
        assert_eq!(
            run_env(rel, &[("KATAAN_JIT", tier)]),
            want,
            "{rel} with KATAAN_JIT={tier}"
        );
    }
}

/// AsyncLocalStorage's store follows `await`, `then`, thenables,
/// `Promise.all`, async generators, timers, immediates, intervals,
/// `process.nextTick`, `queueMicrotask`, fs callbacks and `fs.promises`,
/// AsyncResource (`runInAsyncScope`, `bind`, `AsyncResource.bind`), snapshot
/// and `AsyncLocalStorage.bind`, `enterWith` / `exit` / `disable`; a plain
/// EventEmitter listener sees the emitter's store.
#[test]
fn async_local_storage_propagation() {
    check_tiers("als.js");
}

/// Interleaved hot await loops in different stores (the compiled tiers'
/// batched and in-place resumptions), long `then` chains, and a store
/// switched every iteration.
#[test]
fn async_local_storage_hot_awaits() {
    check_tiers("als-hot.js");
}

/// The store survives collections: the context a job, timer or callback
/// captured is rooted while it waits (under the GC verifier, collecting
/// every 256 allocations).
#[test]
fn async_local_storage_under_gc_stress() {
    let env = [
        ("KATAAN_GC_VERIFY", "panic"),
        ("KATAAN_GC_THRESHOLD", "256"),
    ];
    assert_eq!(run_env("als.js", &env), expected("als.js"));
}

/// `createHook`: init / before / after / destroy / promiseResolve for
/// timers, immediates, nextTicks, promises and AsyncResource, their trigger
/// ids, and `executionAsyncId()` / `triggerAsyncId()` inside each callback.
#[test]
fn async_hooks_create_hook() {
    check_tiers("hooks.js");
}

/// Async resources: ids 0 in promise jobs with no hook, the Timeout /
/// Immediate objects as their callbacks' resources, and the provider types
/// and resource classes of nextTicks, fs requests, DNS lookups, TCP sockets
/// and servers.
#[test]
fn async_hooks_resources() {
    check_tiers("resources.js");
}

/// `queueMicrotask`'s `Microtask` resource: an AsyncResource triggered by
/// the code that queued it, wrapping its callback in before / after, with
/// no PROMISE resource of the host's showing.
#[test]
fn async_hooks_microtask_resource() {
    check_tiers("microtask.js");
}

/// diagnostics_channel: channels, stores and tracing channels.
#[test]
fn diagnostics_channel() {
    check_tiers("dc.js");
}

/// perf_hooks: the timeline, observers, timerify, histograms (HdrHistogram
/// buckets and percentiles), `monitorEventLoopDelay` and
/// `eventLoopUtilization`.
#[test]
fn perf_hooks() {
    assert_eq!(run_env("perf.js", &[]), expected("perf.js"));
}

/// trace_events without tracing flags.
#[test]
fn trace_events() {
    assert_eq!(run_env("trace.js", &[]), expected("trace.js"));
}

/// The modules' named exports from an ES module, and a store across a
/// module's top-level await.
#[test]
fn modules_from_esm() {
    assert_eq!(run_env("esm.mjs", &[]), expected("esm.mjs"));
}

/// AsyncLocalStorage across net events (a server's connections see the
/// store `listen` ran in, a client's socket the one it connected in, an
/// accepted socket none) and a `dns.lookup` callback.
#[cfg(feature = "net")]
#[test]
fn async_local_storage_net_callbacks() {
    check_tiers("als-net.js");
}
