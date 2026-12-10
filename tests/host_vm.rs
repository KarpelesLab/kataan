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

/// A context's own default prototypes (`Realm::realm_defaults`): its
/// arrays, closures, built-ins and collections carry its own prototypes
/// seen from either realm, its compiled loops see a change to its `push` or
/// `Map.prototype.get`, main code pushing onto its array goes through its
/// `push`, its objects outlive it while other contexts come and go, and
/// hundreds of contexts live at once.
#[test]
fn vm_realm_default_protos() {
    assert_eq!(run("realm_defaults.js"), expected("realm_defaults.js"));
}

/// Contexts are copies of one pristine realm (`nbexec::realm_template`):
/// two contexts' built-ins are distinct objects with the same layout, a
/// change to one context's built-ins (`Array.prototype`, `Object.prototype`,
/// `Math`, a frozen `Array.prototype`) reaches neither another context nor
/// one made later, `instanceof` across contexts answers as in Node, and
/// contexts made after heavy collection work.
/// A context's own records for the fast paths: its closures' owed
/// `prototype`s, RegExps, promises, generators (whose lazily built
/// `next` is the context's own) and arrays' iteration and spreads, hot in
/// loops, seen from either realm; a patched `exec` or `@@iterator` reaches
/// only its realm's code.
#[test]
fn vm_realm_records() {
    assert_eq!(run("realm_records.js"), expected("realm_records.js"));
}

#[test]
fn vm_contexts_copied_from_a_template() {
    assert_eq!(run("realm_template.js"), expected("realm_template.js"));
}

/// A context's closures made by compiled code carry their realm in their
/// cell (`Cell::VmFunction::realm`): the context's `Function.prototype`
/// and owed `Object.prototype`, its errors, seen from either realm, and
/// a kept closure keeps its context (and its realm's number) while
/// hundreds of others come and go.
#[test]
fn vm_realm_closures() {
    assert_eq!(run("realm_closures.js"), expected("realm_closures.js"));
}

/// Compiled code's calls between realms: a hot loop's calls into a
/// context's functions (and the context's back into the main realm's) run
/// in the callee's realm — its globals, intrinsics and errors — and return
/// to the caller's, through throws, recursion to the depth limit and
/// polymorphic sites; the main realm's closures made between them stay
/// the main realm's, also when the context is first to read their
/// `prototype`; stack traces show both realms' frames.
#[test]
fn vm_realm_calls() {
    assert_eq!(run("realm_calls.js"), expected("realm_calls.js"));
}
