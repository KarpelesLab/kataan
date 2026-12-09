//! `node:domain`, driven through `kataan run` over the fixtures in
//! `testdata/node/domain/`. The `.expected` outputs were recorded from Node
//! 22 (`node <fixture> > <fixture>.expected`); every fixture orders its
//! steps so the output does not depend on timing.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::{Command, Output};

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("domain");
    p.push(rel);
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

fn run_raw(rel: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` and returns its stdout, asserting success.
fn run(rel: &str) -> String {
    let out = run_raw(rel);
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        out.status,
        stdout(&out),
        String::from_utf8_lossy(&out.stderr)
    );
    stdout(&out)
}

/// The module's shape, the domain stack, members, emitter 'error' routing,
/// bind / intercept, and the capture-callback exclusion.
#[test]
fn domain_basics() {
    assert_eq!(run("basics.js"), expected("basics.js"));
}

/// Throws in timers, immediates, intervals, nextTicks, `node:timers`, bound
/// callbacks and emitters go to the domain; promise reactions and
/// microtasks run inside it.
#[test]
fn domain_async_routing() {
    assert_eq!(run("async.js"), expected("async.js"));
}

/// A domain followed through async_hooks and the async context:
/// `process.domain` across `await`, timers, fs callbacks, fs.promises and
/// socket events; unhandled rejections, throws in reactions and after an
/// `await` reaching the domain's 'error'; a throw in an fs callback;
/// `domain.add(timer)` only marking the timer, as in Node 22.
#[test]
fn domain_propagation() {
    assert_eq!(run("propagation.js"), expected("propagation.js"));
}

/// `domain._stack` in `await` continuations, promise reactions, microtasks
/// and timers: the domain their async context carries is on it, as Node's
/// promise hooks enter it; nested and explicitly entered domains.
#[test]
fn domain_stack_in_continuations() {
    assert_eq!(run("stack-await.js"), expected("stack-await.js"));
}

/// What a domain leaves to 'uncaughtException', and a synchronous throw in
/// `run()` at the top level.
#[test]
fn domain_uncaught() {
    assert_eq!(run("uncaught.js"), expected("uncaught.js"));
}

/// A throwing 'error' listener ends the process with code 7.
#[test]
fn domain_handler_throws() {
    let out = run_raw("handler-throws.js");
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(stdout(&out), expected("handler-throws.js"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error: rethrown deep"));
}

/// A domain without 'error' listeners: the fatal report, code 1.
#[test]
fn domain_without_listener_is_fatal() {
    let out = run_raw("no-listener.js");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), expected("no-listener.js"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error: unhandled in a domain"));
}

/// The named exports from an ES module.
#[test]
fn domain_from_esm() {
    assert_eq!(run("esm.mjs"), expected("esm.mjs"));
}
