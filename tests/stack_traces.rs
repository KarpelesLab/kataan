//! Stack traces (`Error.prototype.stack`, `Error.captureStackTrace`,
//! `Error.stackTraceLimit`, `Error.prepareStackTrace`) driven through
//! `kataan run` over the fixtures in `testdata/stack/`. Each fixture prints
//! the frames of its own files and of the built-ins between them (Node's
//! runtime's are left out, the directory stripped) and is compared with `<fixture>.expected`, recorded from Node 22:
//! user frames name the same functions at the same lines and columns. Every
//! fixture runs interpreted (`KATAAN_JIT=0`), with the default tiering, and
//! with every function compiled on its first call (`KATAAN_JIT=eager`), which
//! must all give the same stacks.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

/// The fixture at `rel`, joined with the platform's separator.
fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("stack");
    p.extend(rel.split('/'));
    p
}

/// Runs `kataan run <fixture>` with `KATAAN_JIT=<jit>` from an unrelated
/// working directory: (stdout, stderr, exit code).
fn run(rel: &str, jit: &str) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .env("KATAAN_JIT", jit)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
        out.status.code(),
    )
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// The fixture's output matches Node's, interpreted and compiled alike.
fn check(rel: &str) {
    let want = expected(rel);
    for jit in ["0", "1", "eager"] {
        let (stdout, stderr, code) = run(rel, jit);
        assert_eq!(code, Some(0), "{rel} (KATAAN_JIT={jit}) failed: {stderr}");
        assert_eq!(stdout, want, "{rel} (KATAAN_JIT={jit})\nstderr: {stderr}");
    }
}

#[test]
fn script_frames_match_node() {
    check("basic.cjs");
}

#[test]
fn module_frames_match_node() {
    check("esm.mjs");
}

#[test]
fn typescript_keeps_positions() {
    check("strip.ts");
}

#[test]
fn resumed_frames_match_node() {
    check("async.cjs");
}

/// Built-ins between user frames (`at Array.map (<anonymous>)`,
/// `at new Promise (<anonymous>)`, `at g.next (<anonymous>)`).
#[test]
fn builtin_frames_match_node() {
    check("builtins.cjs");
}

/// Eval and `Function(…)` code's frames name where it was compiled
/// (`at eval (eval at f (file:l:c), <anonymous>:l:c)`).
#[test]
fn eval_origins_match_node() {
    check("eval.cjs");
}

/// Errors made in hot code: compiled bodies, callees they inlined or
/// entered by a compiled call.
#[test]
fn compiled_frames_match_node() {
    check("hot.cjs");
}

/// Uncaught errors print as Node prints them (`uncaught/*.expected`, recorded
/// from Node 22 without its own runtime's frames and version line): the
/// line thrown at with a caret under the throw (a module's: under the
/// error's first frame), a blank line, then the stack.
#[test]
fn uncaught_reports_match_node() {
    let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    root.push("testdata");
    root.push("stack");
    let dir = root.to_str().expect("utf-8 path");
    // (`file:///C:/…` on Windows: the URL form of the directory.)
    let url_dir = format!(
        "file://{}{}",
        if dir.starts_with('/') { "" } else { "/" },
        dir.replace('\\', "/")
    );
    for rel in ["rethrow.cjs", "engine.cjs", "builtin.cjs", "module.mjs"] {
        let want = expected(&format!("uncaught/{rel}"));
        for jit in ["0", "1", "eager"] {
            let (_, stderr, code) = run(&format!("uncaught/{rel}"), jit);
            assert_eq!(code, Some(1), "{rel} (KATAAN_JIT={jit}): {stderr}");
            let got: String = stderr
                .replace(&url_dir, "file://<dir>")
                .replace(dir, "<dir>")
                .replace('\\', "/")
                .lines()
                .filter(|l| !l.starts_with("Kataan v") && !l.contains("node:internal"))
                .map(|l| format!("{l}\n"))
                .collect();
            assert_eq!(got, want, "{rel} (KATAAN_JIT={jit})");
        }
    }
}

/// An uncaught error is printed as Node prints it: the throwing line with a
/// caret, then the stack with its frames.
#[test]
fn uncaught_error_prints_its_frames() {
    for jit in ["0", "eager"] {
        let (stdout, stderr, code) = run("uncaught.cjs", jit);
        assert_eq!(code, Some(1), "stdout: {stdout}\nstderr: {stderr}");
        let stderr = stderr.replace('\\', "/");
        assert!(
            stderr.contains("uncaught.cjs:6\n  throw new Error(`bad ${what}`);\n"),
            "KATAAN_JIT={jit}: {stderr}"
        );
        assert!(
            stderr.contains("Error: bad input\n    at check ("),
            "KATAAN_JIT={jit}: {stderr}"
        );
        for frame in [
            "uncaught.cjs:6:9)",
            "uncaught.cjs:9:3)",
            "uncaught.cjs:11:1)",
        ] {
            assert!(
                stderr.contains(frame),
                "KATAAN_JIT={jit}: no {frame} in {stderr}"
            );
        }
    }
}
