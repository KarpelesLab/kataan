//! The built-in test runner (ROADMAP §4.6): `kataan test` over the fixture
//! trees in `testdata/testrunner/`, and `node:test` files run directly with
//! `kataan run`. Durations vary, so the checks are on lines and counts.
#![cfg(feature = "cli")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/testrunner")
}

/// Runs `kataan ARGS` in `testdata/testrunner`: (stdout, stderr, success).
fn kataan(args: &[&str]) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(args)
        .current_dir(dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

/// `text` without the `(1.234ms)` durations.
fn strip_durations(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let mut l = line.to_string();
        while let Some(i) = l.find(" (") {
            let Some(j) = l[i..].find("ms)") else { break };
            l.replace_range(i..i + j + 3, "");
        }
        if !l.starts_with("\u{2139} duration_ms") {
            out.push_str(&l);
            out.push('\n');
        }
    }
    out
}

fn has_line(text: &str, line: &str) -> bool {
    text.lines().any(|l| l == line)
}

/// A passing tree: discovery (`*.test.*`, `*_test.*`, `test/`, TypeScript),
/// skipping `node_modules`, dot-directories and non-test files; the summary
/// sums every file; exit status 0.
#[test]
fn passing_tree() {
    let (stdout, stderr, ok) = kataan(&["test", "pass"]);
    assert!(ok, "stdout:\n{stdout}\nstderr:\n{stderr}");
    let out = strip_durations(&stdout);
    for line in [
        "\u{25b6} arith",
        "  \u{2714} adds",
        "  \u{2714} async",
        "  \u{2714} callback",
        "  \u{fe63} skipped # SKIP",
        "  \u{2714} todo later # TODO",
        "  \u{25b6} nested",
        "    \u{2714} deep",
        "  \u{2714} nested",
        "\u{2714} arith",
        "\u{25b6} subtests",
        "  \u{2714} one",
        "  \u{2714} two",
        "  \u{2139} note from two",
        "\u{2714} subtests",
        "\u{fe63} runtime skip # not today",
        "\u{fe63} options skip # reason",
        "\u{2714} plan",
        "\u{2714} mock",
        "hook order: root before, suite before, each adds, after each, each async, after each, each callback, after each, each todo later, after each, each deep, after each, suite after",
        "\u{2714} sum 1+2",
        "\u{2714} sum -1+1",
        "plain ran",
        "\u{2714} in test dir",
        // basic 13 + math 2 + plain 1 + inner 1
        "\u{2139} tests 17",
        "\u{2139} suites 2",
        "\u{2139} pass 13",
        "\u{2139} fail 0",
        "\u{2139} skipped 3",
        "\u{2139} todo 1",
    ] {
        assert!(has_line(&out, line), "missing {line:?} in:\n{out}");
    }
    assert!(out.contains("plain.test.cjs"), "{out}");
    assert!(!stdout.contains("must not") && !stderr.contains("must not"));
}

/// A failing tree: assertion failures, a rejected async test, a timeout and
/// a file that does not even parse; exit status 1.
#[test]
fn failing_tree() {
    let (stdout, _stderr, ok) = kataan(&["test", "fail"]);
    assert!(!ok);
    let out = strip_durations(&stdout);
    for line in [
        "\u{25b6} group",
        "  \u{2714} passes",
        "  \u{2716} fails",
        "    AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:",
        "\u{2716} group",
        "\u{2716} rejects",
        "  TypeError: async boom",
        "\u{2716} times out",
        "  Error [ERR_TEST_FAILURE]: test timed out after 20ms",
        // failing.test.mjs: 4 tests, broken.test.js: 1
        "\u{2139} tests 5",
        "\u{2139} pass 1",
        "\u{2139} fail 4",
        "\u{2716} failing files:",
    ] {
        assert!(has_line(&out, line), "missing {line:?} in:\n{out}");
    }
    assert!(out.contains("broken.test.js"), "{out}");
}

/// `--filter` (alias `--test-name-pattern`) runs only matching tests; a
/// matching suite keeps its tests.
#[test]
fn name_filter() {
    let (stdout, stderr, ok) = kataan(&["test", "--filter", "^ad", "pass/basic.test.js"]);
    assert!(ok, "{stdout}\n{stderr}");
    let out = strip_durations(&stdout);
    assert!(has_line(&out, "  \u{2714} adds"), "{out}");
    assert!(!out.contains("async"), "{out}");
    assert!(has_line(&out, "\u{2139} tests 1"), "{out}");
    let (stdout, _, ok) = kataan(&[
        "test",
        "--test-name-pattern=/NESTED/i",
        "pass/basic.test.js",
    ]);
    assert!(ok);
    let out = strip_durations(&stdout);
    assert!(has_line(&out, "    \u{2714} deep"), "{out}");
    assert!(has_line(&out, "\u{2139} tests 1"), "{out}");
}

/// A `node:test` file run directly prints Node's spec-style report with its
/// own summary and sets the exit code from the results.
#[test]
fn node_test_via_run() {
    let (stdout, _, ok) = kataan(&["run", "pass/basic.test.js"]);
    assert!(ok);
    let out = strip_durations(&stdout);
    assert!(has_line(&out, "\u{2139} tests 13"), "{out}");
    assert!(has_line(&out, "\u{2139} pass 9"), "{out}");
    let (stdout, _, ok) = kataan(&["run", "fail/failing.test.mjs"]);
    assert!(!ok);
    let out = strip_durations(&stdout);
    assert!(has_line(&out, "\u{2139} fail 3"), "{out}");
    assert!(has_line(&out, "\u{2716} failing tests:"), "{out}");
    // `node:test` needs its scheme.
    let (stdout, stderr, ok) = kataan(&["run", "run/bare.cjs"]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout, "MODULE_NOT_FOUND\nfunction\n");
}

/// No test files: an error, not a silent pass.
#[test]
fn no_files_found() {
    let (_, stderr, ok) = kataan(&["test", "run"]);
    assert!(!ok);
    assert!(stderr.contains("no test files"), "{stderr}");
}

/// `--test-only` (Node's semantics): top-level tests and suites without
/// `only` are skipped; an `only` suite runs all its tests unless some of them
/// set `only`; a plain suite holding an `only` test runs just that one; an
/// `only` test runs all its subtests unless it calls `t.runOnly(true)`.
/// Without the flag `.only` runs like any test.
#[test]
fn test_only() {
    let (stdout, stderr, ok) = kataan(&["test", "--test-only", "only"]);
    assert!(ok, "{stdout}\n{stderr}");
    let out = strip_durations(&stdout);
    for line in [
        "\u{fe63} plain top # 'only' option not set",
        "\u{2714} only top",
        "  \u{2714} sub b",
        "  \u{2714} all run 2",
        "  \u{fe63} not this # 'only' option not set",
        "  \u{2714} just this",
        "  \u{fe63} skipped inside # 'only' option not set",
        "  \u{2714} only inside",
        "\u{fe63} ignored suite # 'only' option not set",
        "  \u{fe63} dropped # 'only' option not set",
        "  \u{2714} kept",
        "ran: only top, option only, sub a, sub b, all run 1, all run 2, just this, only inside, kept",
        "\u{2139} tests 14",
        "\u{2139} pass 10",
        "\u{2139} skipped 4",
    ] {
        assert!(has_line(&out, line), "missing {line:?} in:\n{out}");
    }
    let (stdout, stderr, ok) = kataan(&["test", "only"]);
    assert!(ok, "{stdout}\n{stderr}");
    let out = strip_durations(&stdout);
    assert!(
        has_line(
            &out,
            "ran: plain top, only top, option only, sub a, sub b, all run 1, all run 2, \
             not this, just this, skipped inside, only inside, nope, kept"
        ),
        "{out}"
    );
    assert!(has_line(&out, "\u{2139} skipped 1"), "{out}");
}

/// `text` with every YAML `duration_ms:` value and the final
/// `# duration_ms` line dropped.
fn strip_tap_durations(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if line.starts_with("# duration_ms ") {
            continue;
        }
        match line.find("duration_ms: ") {
            Some(i) if line[..i].trim().is_empty() => out.push_str(&line[..i + 12]),
            _ => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// `--test-reporter=tap`: one TAP version 13 stream over every file, the
/// files' top-level test points numbered in one sequence.
#[test]
fn tap_reporter() {
    let (stdout, _, ok) = kataan(&["test", "--test-reporter=tap", "tap/tap.test.js"]);
    assert!(!ok);
    let want = [
        "TAP version 13",
        "# Subtest: group",
        "    # Subtest: passes",
        "    ok 1 - passes",
        "      ---",
        "      duration_ms:",
        "      ...",
        "    # Subtest: fails",
        "    not ok 2 - fails",
        "      ---",
        "      duration_ms:",
        "      failureType: 'testCodeFailure'",
        "      error: |-",
        "        Expected values to be strictly equal:",
        "        ",
        "        1 !== 2",
        "        ",
        "      code: 'ERR_ASSERTION'",
        "      name: 'AssertionError'",
        "      ...",
        "    1..2",
        "not ok 1 - group",
        "  ---",
        "  duration_ms:",
        "  type: 'suite'",
        "  failureType: 'subtestsFailed'",
        "  error: '1 subtest failed'",
        "  code: 'ERR_TEST_FAILURE'",
        "  ...",
        "# Subtest: skipped",
        "ok 2 - skipped # SKIP not now",
        "  ---",
        "  duration_ms:",
        "  ...",
        "# Subtest: todo",
        "ok 3 - todo # TODO",
        "  ---",
        "  duration_ms:",
        "  ...",
        "# Subtest: parent",
        "    # Subtest: child",
        "    ok 1 - child",
        "      ---",
        "      duration_ms:",
        "      ...",
        "    1..1",
        "ok 4 - parent",
        "  ---",
        "  duration_ms:",
        "  ...",
        "# a note",
        "1..4",
        "# tests 6",
        "# suites 1",
        "# pass 3",
        "# fail 1",
        "# cancelled 0",
        "# skipped 1",
        "# todo 1",
        "",
    ]
    .join("\n");
    assert_eq!(strip_tap_durations(&stdout), want);
    // Two files (the space form of the flag): numbering runs on across
    // files, and a file without node:test is a test point of its own.
    let (stdout, _, ok) = kataan(&["test", "--test-reporter", "tap", "tap"]);
    assert!(!ok);
    let out = strip_tap_durations(&stdout);
    assert_eq!(out.matches("TAP version 13").count(), 1, "{out}");
    assert!(
        out.lines()
            .any(|l| l.starts_with("ok 1 - ") && l.ends_with("plain.test.js")),
        "{out}"
    );
    for line in [
        "not ok 2 - group",
        "ok 5 - parent",
        "1..5",
        "# tests 7",
        "# pass 4",
    ] {
        assert!(has_line(&out, line), "missing {line:?} in:\n{out}");
    }
    // A file run directly with the TAP reporter prints its own header.
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "tap/tap.test.js"])
        .env("KATAAN_TEST_REPORTER", "tap")
        .current_dir(dir())
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("TAP version 13\n"), "{stdout}");
    assert!(has_line(&stdout, "1..4"), "{stdout}");
    // An unknown reporter is an error.
    let (_, stderr, ok) = kataan(&["test", "--test-reporter=xml", "tap"]);
    assert!(!ok);
    assert!(stderr.contains("unknown reporter"), "{stderr}");
}
