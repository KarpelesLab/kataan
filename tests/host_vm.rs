//! `node:vm` (ROADMAP §4.5): Scripts, contexts with contextified globals,
//! `compileFunction`, the run options (timeout, `microtaskMode`, code
//! generation) and the errors' stacks, driven through `kataan run` over the
//! fixtures in `testdata/node/vm/`. The `.expected` outputs were recorded
//! from Node 22 (`node <fixture> > <fixture>.expected`), so the tests do not
//! need `node`.
#![cfg(all(feature = "cli", feature = "module"))]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("vm");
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
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// The module's shape, contextified globals (assignments, `var` and
/// function declarations, `globalThis`, `delete`, live sandbox reads and
/// writes, the global proxy), `runInThisContext`, Scripts and cached data,
/// code generation from strings, timeouts, `compileFunction`, error stacks
/// and argument validation, and the microtask order of `afterEvaluate`.
#[test]
fn vm_scripts_and_contexts() {
    assert_eq!(run("vm.js"), expected("vm.js"));
}

/// `import` of `node:vm`: the default export and the named ones.
#[test]
fn vm_from_esm() {
    assert_eq!(run("esm.mjs"), expected("esm.mjs"));
}

/// Code running inside a context (calls, array, string, `Map` and
/// `instanceof` fast paths making the context's objects), main code calling
/// a context's function in a hot loop with each realm's own
/// `String.prototype`, prototype changes seen across a realm switch, and the
/// realm of a context's built-ins reached only through a prototype
/// (`%TypedArray%`).
#[test]
fn vm_realms_fast_paths() {
    assert_eq!(run("realms.js"), expected("realms.js"));
}
