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
    run_with(rel, jit, &[])
}

/// [`run`] with the CLI flags `flags` before the fixture.
fn run_with(rel: &str, jit: &str, flags: &[&str]) -> (String, String, Option<i32>) {
    let path = fixture(rel);
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("run")
        .args(flags)
        .arg(path.to_str().expect("utf-8 path"))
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

/// A plain script (one `kataan run` runs as a classic script) names its
/// top level as Node does a CommonJS file's: `at Object.<anonymous>`.
#[test]
fn plain_script_frames_match_node() {
    check("plain.js");
}

/// A caught syntax error of a required module: its stack starts with
/// where it is in that module (the decorated head), then the frames of the
/// code that required it, Node's and kataan's loader frames aside (with
/// `Error.stackTraceLimit = Infinity`, which once overflowed the frame
/// count).
#[test]
fn caught_syntax_error_frames_match_node() {
    check("syntax_caught.cjs");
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

/// Deep native call chains of compiled code, two call sites of one callee,
/// getters and setters entered from compiled code.
#[test]
fn deep_compiled_frames_match_node() {
    check("compiled.cjs");
}

/// Callees a hot caller's compiled body inlined: a method (`at P.b`, also
/// one inherited by a subclass's instance), an object literal's method, a
/// getter, a constructor, a method an inlined method inlined.
#[test]
fn inlined_frames_match_node() {
    check("inlined.cjs");
}

/// The columns V8 gives throwing expressions: operators, assignments,
/// template substitutions, iteration, destructuring, class heritage.
#[test]
fn columns_match_node() {
    check("columns.cjs");
}

/// Destructuring steps at their elements: a nested pattern's check at its
/// first target, a property read at its property, an array step at its
/// element, in declarations, assignments, parameters and `for-of` heads.
#[test]
fn destructuring_columns_match_node() {
    check("dstr.cjs");
}

/// Methods a hot compiled caller calls natively (not inlined) name their
/// receiver's type and themselves (`at P.far`), as V8's frames do.
#[test]
fn natively_called_methods_match_node() {
    check("native.cjs");
}

/// A natively entered method its compiled caller reaches from several
/// sites, or from callers whose windows differ in size, still names its
/// receiver, and the caller the site it was called from.
#[test]
fn methods_entered_from_several_sites_match_node() {
    check("sites.cjs");
}

/// Spreads in hot code: a spread call's callee (a method, a constructor,
/// `super(...)`, a tail call), an iterator a spread steps, a value that is
/// not iterable, compiled or not.
#[test]
fn spread_frames_match_node() {
    check("spread.cjs");
}

/// Engine error messages worded as V8's (`o.nope is not a function`,
/// `Cannot destructure property 'a' of 'u' as it is undefined.`, `Cannot
/// mix BigInt and other types, use explicit conversions`, `JSON.parse`'s
/// positions, …), interpreted and compiled alike.
#[test]
fn error_messages_match_node() {
    check("messages.cjs");
}

/// Errors with no prototype — made at the stack-depth limit or not — are
/// shown as Node shows them: cut at `util.inspect`'s depth limit, by the
/// native class that made them (`[URIError: null prototype]`).
#[test]
fn null_prototype_errors_match_node() {
    check("null_proto.cjs");
}

/// Syntax errors are worded and placed as V8 words and places them
/// (`syntax/cases.txt.expected`, recorded by `syntax/record.cjs` from Node
/// 22): each case's message, its report's `file:line` head, the caret's
/// column (-1: none) and the number of carets, as `kataan run` prints them.
#[test]
fn syntax_errors_match_node() {
    let cases = std::fs::read_to_string(fixture("syntax/cases.txt")).expect("cases");
    let want = expected("syntax/cases.txt");
    let mut got = String::new();
    for line in cases.lines().filter(|l| !l.is_empty()) {
        let src = line.replace("\\n", "\n");
        match kataan::parser::Parser::parse_program(&src) {
            Ok(_) => got.push_str(&format!("{line}\t(ok)\n")),
            Err(e) => {
                let context = e.source_context("f", src.as_bytes(), 0);
                let lines: Vec<&str> = context.split('\n').collect();
                let caret = lines.get(2).copied().unwrap_or("");
                let col = caret.find('^').map_or(-1, |c| c as i64);
                let len = caret.matches('^').count();
                got.push_str(&format!(
                    "{line}\t{}\t{}:{col}+{len}\n",
                    e.js_message(src.as_bytes()),
                    lines[0]
                ));
            }
        }
    }
    for (g, w) in got.lines().zip(want.lines()) {
        assert_eq!(g, w);
    }
    assert_eq!(got.lines().count(), want.lines().count());
}

/// Errors carry their own `stack` accessor as V8's do (first own key,
/// rendered on the first read, any value assignable, kept by `delete`,
/// `JSON.stringify`, spread, `structuredClone`, `Object.freeze`).
#[test]
fn own_stack_matches_node() {
    check("own.cjs");
}

/// Errors made in hot code: compiled bodies, callees they inlined or
/// entered by a compiled call.
#[test]
fn compiled_frames_match_node() {
    check("hot.cjs");
}

/// With `--enable-source-maps`, frames show the original file, line and
/// column a script's source map gives (`sourcemap/*.expected`, recorded with
/// `node --enable-source-maps`): a map file beside the script, an inline
/// `data:` URL map, a module's (whose original source shows as a path).
#[test]
fn source_mapped_frames_match_node() {
    for rel in [
        "sourcemap/gen.cjs",
        "sourcemap/inline.cjs",
        "sourcemap/mod.mjs",
        // An index map (`sections`; Node 22's `--enable-source-maps` reads
        // none, so `index.cjs.expected` holds what its `module.SourceMap`'s
        // `findEntry` gives for each frame).
        "sourcemap/index.cjs",
        // (An index map whose sections name their maps by `url`, beside it,
        // their sources relative to them: the same positions as
        // `index.cjs`'s inline sections give.)
        "sourcemap/url.cjs",
    ] {
        let want = expected(rel);
        for jit in ["0", "1", "eager"] {
            let (stdout, stderr, code) = run_with(rel, jit, &["--enable-source-maps"]);
            assert_eq!(code, Some(0), "{rel} (KATAAN_JIT={jit}): {stderr}");
            assert_eq!(stdout, want, "{rel} (KATAAN_JIT={jit})");
        }
        // (Without the flag, the generated positions.)
        let (stdout, _, _) = run(rel, "0");
        assert!(!stdout.contains("orig.ts"), "{rel}: {stdout}");
    }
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
    for rel in [
        "uncaught/rethrow.cjs",
        "uncaught/engine.cjs",
        "uncaught/builtin.cjs",
        "uncaught/module.mjs",
        // (A file that does not parse: its line with carets under the
        // offending text — a plain script's, a CommonJS module's, an ES
        // module's by its URL, a required module's from its decorated
        // stack.)
        "uncaught/syntax.js",
        "uncaught/syntax.cjs",
        "uncaught/syntax.mjs",
        "uncaught/syntax_req.cjs",
        // (V8's reason and place: a call's arguments left open.)
        "uncaught/syntax_args.js",
        // (Source-mapped: the original line, after one more blank line.)
        "sourcemap/uncaught.cjs",
        // (From the map's `sourcesContent`: the original file is not there.)
        "sourcemap/content.cjs",
    ] {
        let want = expected(rel);
        for jit in ["0", "1", "eager"] {
            let (_, stderr, code) = run_with(rel, jit, &["--enable-source-maps"]);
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
