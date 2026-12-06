//! CommonJS, Node-style resolution and ESM↔CJS interop (ROADMAP §4.2), driven
//! through `kataan run` over the fixture trees in `testdata/node/` (fake
//! `node_modules` packages with `exports` / `imports` maps, a CJS/ESM mix, a
//! require cycle).
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

/// The fixture at `rel` (`/`-separated), joined with the platform's
/// separator.
fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.extend(rel.split('/'));
    p
}

/// Runs `kataan <mode> <fixture>` from an unrelated working directory and
/// returns (stdout, stderr, success).
fn run_mode(mode: &str, rel: &str) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([mode, fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

fn run(rel: &str) -> String {
    let (stdout, stderr, ok) = run_mode("run", rel);
    assert!(ok, "{rel} failed\nstdout:\n{stdout}\nstderr:\n{stderr}");
    stdout
}

/// The CommonJS entry exercises the whole `require` surface. Every line but
/// the `require`-of-ESM ones matches Node 22 (which, unlike this runtime,
/// loads synchronous ES modules from `require`), and the last two lines
/// settle in the other order there (Node's dynamic `import()` does file I/O
/// off the main thread).
#[test]
fn commonjs_entry() {
    let expected = "\
builtin true function true
wrapper main.js app object true true
argv main.js
relative util 42
relative-ext true
json 42 true
dir-index index
cycle true true false
exports-require cjs
exports-node-cond node
exports-pattern a deep/b
exports-json dual
not-exported dual/private/x ERR_PACKAGE_PATH_NOT_EXPORTED
not-exported dual/cjs/index.js ERR_PACKAGE_PATH_NOT_EXPORTED
not-exported dual/nope ERR_PACKAGE_PATH_NOT_EXPORTED
legacy-main legacy other
scoped scoped 0.1.0
dir-pkg noindex
walk-up legacy-deep
imports true x cjs require
resolve lib/util.js path node:os
cache true 1 2 object true
thrower try 1
thrower try 2
require-esm ERR_REQUIRE_ESM
missing MODULE_NOT_FOUND
missing-builtin ERR_UNKNOWN_BUILTIN_MODULE
esm-only ERR_REQUIRE_ESM
createRequire legacy-deep legacy
dynamic-import esm esm-default
timers ok
";
    assert_eq!(run("app/main.js"), expected);
}

/// An ES-module entry: `node:` builtins (default + named), conditional
/// exports picking `import`, named imports from CommonJS (including a
/// re-export through `...require()` and `Object.defineProperty`, which Node's
/// stricter lexer does not see), JSON with an attribute, `createRequire`,
/// `import.meta.url`, `#imports` and dynamic `import()`.
#[test]
fn esm_entry() {
    let expected = "\
esm-builtin true b.txt
esm-exports esm esm-default node
esm-cjs util 8 util default,name,twice
esm-cjs-pkg 5 2.0.0 more defined function
esm-only esm-only-default esm-only
esm-json 42 2
esm-require true cjs
esm-meta esm-main.mjs
esm-dynamic true true
";
    assert_eq!(run("app/esm-main.mjs"), expected);
}

/// A `.js` file in a `"type": "module"` package is ESM (no `module` /
/// `exports` bindings) and a `.cjs` file next to it is CommonJS.
#[test]
fn type_module_package() {
    assert_eq!(
        run("modpkg/main.js"),
        "type-module helper cjs-in-module-pkg undefined undefined\nrequire-esm ERR_REQUIRE_ESM\nrequire-cjs true\n"
    );
}

/// CommonJS and ESM share one module instance: the CJS module required
/// first is the one the ES module later imports (its state carries over).
/// A typeless `.js` file with module syntax is detected as ESM.
#[test]
fn cjs_esm_mix_shares_instances() {
    assert_eq!(run("mix/main.cjs"), "mix-cjs 1\nmix-esm 2 esm-default\n");
    assert_eq!(run("mix/syntax.js"), "detected-esm 1\n");
}

/// Leniencies beyond Node: an ESM import may omit the extension or name a
/// directory, and may import JSON without a `type` attribute.
#[test]
fn esm_import_leniencies() {
    assert_eq!(run("app/lenient.mjs"), "lenient 42 10 index\n");
}

/// Failures name the module: a syntax error in a required file, a named
/// import a CommonJS module does not provide (a link-time `SyntaxError`).
/// A CommonJS body may `return` at top level.
#[test]
fn errors_and_top_level_return() {
    let (stdout, stderr, ok) = run_mode("run", "errors/syntax.js");
    assert_eq!(stdout, "before\n");
    assert!(
        stderr.contains("SyntaxError") && stderr.contains("bad.js"),
        "stderr: {stderr}"
    );
    assert!(!ok);
    let (stdout, stderr, ok) = run_mode("run", "errors/missing-named.mjs");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("SyntaxError") && stderr.contains("nope"),
        "stderr: {stderr}"
    );
    assert!(!ok);
    assert_eq!(run("errors/early-return.cjs"), "ran\n");
}

/// `hostrun` routes module files through the same loader.
#[test]
fn hostrun_uses_the_loader() {
    let (stdout, stderr, ok) = run_mode("hostrun", "mix/main.cjs");
    assert_eq!(
        stdout, "mix-cjs 1\nmix-esm 2 esm-default\n",
        "stderr: {stderr}"
    );
    assert!(ok);
}

/// Runs `kataan run <fixture>` and returns (stdout, stderr, exit code).
fn run_code(rel: &str) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The `<fixture>.expected` output, recorded from Node 22 (`node <fixture>
/// > <fixture>.expected`); the tests compare against it without needing
/// `node` installed.
fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// `node:fs`: sync, callback and promise forms, `Stats` / `Dirent`,
/// Node-shaped errors (`code`, `errno`, `syscall`, `path`, `dest`), file
/// descriptors and file streams — in a fresh temp directory the fixture
/// removes at the end. (Symlinks, permission bits and POSIX errno values:
/// Unix only.)
#[cfg(unix)]
#[test]
fn node_fs() {
    assert_eq!(run("core/fs.js"), expected("core/fs.js"));
}

/// `node:events`: EventEmitter ordering, `once` / `prepend*`, `error`
/// semantics, `newListener` / `removeListener`, subclassing (class and
/// `util.inherits`), `events.once` / `events.on`, the max-listeners warning.
#[test]
fn node_events() {
    let (stdout, stderr, code) = run_code("core/events.js");
    assert_eq!(stdout, expected("core/events.js"), "stderr: {stderr}");
    assert!(
        stderr.contains(
            "MaxListenersExceededWarning: Possible EventEmitter memory leak detected. \
             2 z listeners added to [EventEmitter]."
        ),
        "stderr: {stderr}"
    );
    assert_eq!(code, Some(0));
}

/// `node:assert`: the equality family with Node's generated messages (diffs
/// included), deep equality, throws / rejects, `assert.strict`.
#[test]
fn node_assert() {
    assert_eq!(run("core/assert.js"), expected("core/assert.js"));
}

/// `node:stream`: Readable.from, pipe, Transform, pipeline (callback and
/// promise, with an async-generator stage and error propagation),
/// backpressure / `drain`, `finished`, paused-mode `read()`, destroy.
#[test]
fn node_stream() {
    assert_eq!(run("core/stream.js"), expected("core/stream.js"));
}

/// `process` is an EventEmitter; `stdout.write` (no newline), `exit()` runs
/// the `exit` event and ends the process with the code.
#[test]
fn node_process_exit() {
    let (stdout, stderr, code) = run_code("core/process.cjs");
    assert_eq!(stdout, expected("core/process.cjs"), "stderr: {stderr}");
    assert_eq!(code, Some(7));
}

/// The new builtins through ESM `import` (default + named, bare and
/// `node:`), shared with `require`; `child_process` sync forms;
/// `process.exitCode`.
#[cfg(unix)]
#[test]
fn node_builtins_from_esm() {
    let (stdout, stderr, code) = run_code("core/esm.mjs");
    assert_eq!(stdout, expected("core/esm.mjs"), "stderr: {stderr}");
    assert_eq!(code, Some(3));
}

/// A relative `import()` in a nested CommonJS module resolves against that
/// module; `import.meta.filename` / `dirname` / `resolve`.
#[test]
fn import_meta_and_nested_dynamic_import() {
    assert_eq!(run("meta/main.cjs"), expected("meta/main.cjs"));
}

/// A syntax error in a required file is reported at its own line and
/// column, not the wrapper's.
#[test]
fn cjs_syntax_error_position() {
    let (stdout, stderr, ok) = run_mode("run", "meta/syntax.cjs");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("SyntaxError") && stderr.contains("bad.cjs:3:13"),
        "stderr: {stderr}"
    );
    assert!(!ok);
}
