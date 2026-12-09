//! `node:repl` and `node:inspector` / `node:inspector/promises`, driven
//! through `kataan run` over the fixtures in `testdata/node/repl/` and
//! `testdata/node/inspector/`.
//!
//! The REPL fixtures drive a REPL through `PassThrough` input / output
//! streams (no TTY), one line at a time, and print the whole session; their
//! `.expected` outputs were recorded from Node 22 (`node <fixture> >
//! <fixture>.expected`). The local Node is built without the inspector
//! (there `require('inspector')` itself throws ERR_INSPECTOR_NOT_AVAILABLE),
//! so `inspector.js.expected` and `esm.mjs.expected` follow what a Node 22
//! with no inspector active reports per its documentation (url()
//! undefined, waitForDebugger() ERR_INSPECTOR_NOT_ACTIVE, post() before a
//! connection ERR_INSPECTOR_NOT_CONNECTED, connectToMainThread() on the main
//! thread ERR_INSPECTOR_NOT_WORKER), plus Kataan's ERR_INSPECTOR_NOT_AVAILABLE
//! for what would start or attach to the (unimplemented) protocol.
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

/// Completion values through the writer, persistent `let` / `const` /
/// `class` / functions, multi-line input, `_` / `_error`, top-level await,
/// `.break` / `.help` / `.exit`, `ignoreUndefined` and a custom prompt.
#[test]
fn repl_sessions() {
    assert_eq!(run("repl/basic.js"), expected("repl/basic.js"));
}

/// Error reports (own properties, stacks without the REPL's frames, thrown
/// non-errors, a syntax error's caret), `_` / `_error` assignment,
/// top-level await declarations, and every kind of incomplete input.
#[test]
fn repl_errors_and_recoverable_input() {
    assert_eq!(run("repl/errors.js"), expected("repl/errors.js"));
}

/// Custom `eval` (with `Recoverable`) and `writer`, `defineCommand`,
/// `displayPrompt`, strict mode, colors, `.save` / `.load`, 'reset' /
/// 'exit', the exports, builtin modules as globals, end of input.
#[test]
fn repl_api() {
    assert_eq!(run("repl/api.js"), expected("repl/api.js"));
}

/// A REPL's own vm context (no `useGlobal`): bindings kept out of the main
/// global, the main global's properties and a `console` on the REPL's
/// output inside, top-level await and errors there, `.clear` replacing it;
/// `useGlobal: true` in the main global.
#[test]
fn repl_vm_context() {
    assert_eq!(run("repl/context.js"), expected("repl/context.js"));
}

/// The modules' named exports from an ES module.
#[test]
fn repl_and_inspector_from_esm() {
    assert_eq!(run("repl/esm.mjs"), expected("repl/esm.mjs"));
}

/// `kataan repl` runs `node:repl` on stdin / stdout in the global scope
/// (as `kataan` alone does on a terminal).
#[test]
fn cli_repl_over_stdin() {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("repl")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kataan");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"1 + 1\nlet q = [1, 2]\nq.map((x) => x * 2)\nawait Promise.resolve('ok')\nvar v = 3; globalThis.v\n.exit\n")
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait for kataan");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let want = format!(
        "Welcome to Kataan v{}.\nType \".help\" for more information.\n> 2\n> undefined\n> [ 2, 4 ]\n> 'ok'\n> 3\n> ",
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(stdout, want);
}

/// `node:inspector` with no protocol: what fails, and how.
#[test]
fn inspector_without_a_protocol() {
    assert_eq!(
        run("inspector/inspector.js"),
        expected("inspector/inspector.js")
    );
}
