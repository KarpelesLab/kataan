//! `kataan test` — the built-in test runner (ROADMAP §4.6).
//!
//! Finds test files the way `node --test` does (plus TypeScript): under each
//! directory argument (default: the current directory), skipping
//! `node_modules` and dot-directories, every `.js` / `.mjs` / `.cjs` / `.ts` /
//! `.mts` / `.cts` file that is named `*.test.*`, `*-test.*`, `*_test.*`,
//! `test-*.*` or `test.*`, or that sits in a `test/` directory. A file
//! argument is run as given.
//!
//! Each file runs in its own `kataan run` process (so one file's globals,
//! `process.exit` or crash cannot affect another) with `KATAAN_TEST_CHILD=1`:
//! its `node:test` tests print their result lines and end with a one-line
//! machine-readable summary, which this command removes from the output and
//! sums (`--test-reporter=tap`: each file's tests print as TAP, renumbered
//! here into one TAP stream). A file that fails without reporting (a syntax error, an uncaught
//! throw at load) counts as one failed test; a file that exits cleanly
//! without using `node:test` counts as one passing test, as in Node. The exit
//! status is 1 when anything failed.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The extensions a test file may have.
const EXTS: [&str; 6] = ["js", "mjs", "cjs", "ts", "mts", "cts"];

/// The marker line a child prints before its JSON summary.
const MARKER: &str = "\u{0}kataan-test ";

fn print_help() {
    println!(
        "kataan test [OPTIONS] [FILES or DIRECTORIES..]\n\
         \n\
         Runs node:test test files, each in its own process, and sums the results.\n\
         With no paths, searches the current directory. Test files are *.test.*, *-test.*,\n\
         *_test.*, test-*.*, test.* and anything under a test/ directory, with a .js, .mjs,\n\
         .cjs, .ts, .mts or .cts extension (node_modules and dot-directories are skipped).\n\
         \n\
         OPTIONS:\n    \
         --filter <PATTERN>              run only tests whose name matches (a regex, or /re/flags);\n    \
         --test-name-pattern <PATTERN>   same as --filter (repeatable; any match selects)\n    \
         --test-skip-pattern <PATTERN>   skip tests whose name matches\n    \
         --test-only                     run only tests and suites marked `only` (test.only,\n    \
                                         describe.only, {{ only: true }}); others are skipped\n    \
         --test-reporter <spec|tap>      the output format: spec (default) or TAP version 13\n    \
         -h, --help                      show this help"
    );
}

#[derive(Default)]
struct Totals {
    tests: u64,
    suites: u64,
    pass: u64,
    fail: u64,
    cancelled: u64,
    skipped: u64,
    todo: u64,
    errors: u64,
}

/// The output format (`--test-reporter`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reporter {
    Spec,
    Tap,
}

/// The options every child gets.
struct Opts {
    names: Vec<String>,
    skips: Vec<String>,
    only: bool,
    reporter: Reporter,
}

/// Runs `kataan test ARGS…`.
pub(crate) fn run_tests(args: &[&str]) -> ExitCode {
    let mut names: Vec<String> = Vec::new();
    let mut skips: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    let mut only = false;
    let mut reporter = Reporter::Spec;
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (a, None),
        };
        match flag {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--test-only" if inline.is_none() => only = true,
            "--test-reporter" => {
                let v = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i).copied().unwrap_or("")
                    }
                };
                reporter = match v {
                    "spec" => Reporter::Spec,
                    "tap" => Reporter::Tap,
                    _ => {
                        eprintln!("kataan test: unknown reporter {v:?} (spec or tap)");
                        return ExitCode::FAILURE;
                    }
                };
            }
            "--filter" | "--test-name-pattern" | "--test-skip-pattern" => {
                let v = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        match args.get(i) {
                            Some(v) => (*v).to_string(),
                            None => {
                                eprintln!("kataan test: {flag} needs a pattern");
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                };
                if flag == "--test-skip-pattern" {
                    skips.push(v);
                } else {
                    names.push(v);
                }
            }
            _ if a.starts_with('-') && a.len() > 1 => {
                eprintln!("kataan test: unknown option {a} (try `kataan test --help`)");
                return ExitCode::FAILURE;
            }
            _ => paths.push(a.to_string()),
        }
        i += 1;
    }
    if paths.is_empty() {
        paths.push(".".to_string());
    }
    let mut files = Vec::new();
    for p in &paths {
        let path = Path::new(p);
        if path.is_dir() {
            let mut found = Vec::new();
            collect(path, false, &mut found);
            found.sort();
            files.extend(found);
        } else if path.is_file() {
            files.push(path.to_path_buf());
        } else {
            eprintln!("kataan test: {p}: no such file or directory");
            return ExitCode::FAILURE;
        }
    }
    files.dedup();
    if files.is_empty() {
        eprintln!("kataan test: no test files found");
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("kataan test: cannot locate the kataan executable: {e}");
            return ExitCode::FAILURE;
        }
    };
    let opts = Opts {
        names,
        skips,
        only,
        reporter,
    };
    let started = std::time::Instant::now();
    let mut totals = Totals::default();
    let mut broken: Vec<String> = Vec::new();
    let mut tap_count = 0u64;
    if reporter == Reporter::Tap {
        println!("TAP version 13");
    }
    for file in &files {
        run_file(&exe, file, &opts, &mut totals, &mut broken, &mut tap_count);
    }
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    if reporter == Reporter::Tap {
        return tap_summary(&totals, &broken, tap_count, ms);
    }
    println!("\u{2139} tests {}", totals.tests);
    println!("\u{2139} suites {}", totals.suites);
    println!("\u{2139} pass {}", totals.pass);
    println!("\u{2139} fail {}", totals.fail);
    println!("\u{2139} cancelled {}", totals.cancelled);
    println!("\u{2139} skipped {}", totals.skipped);
    println!("\u{2139} todo {}", totals.todo);
    println!("\u{2139} duration_ms {:.3}", ms);
    if !broken.is_empty() {
        println!();
        println!("\u{2716} failing files:");
        for f in &broken {
            println!("  {f}");
        }
    }
    if totals.fail + totals.cancelled + totals.errors > 0 || !broken.is_empty() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The TAP plan and totals that end a `--test-reporter=tap` run.
fn tap_summary(totals: &Totals, broken: &[String], tap_count: u64, ms: f64) -> ExitCode {
    println!("1..{tap_count}");
    println!("# tests {}", totals.tests);
    println!("# suites {}", totals.suites);
    println!("# pass {}", totals.pass);
    println!("# fail {}", totals.fail);
    println!("# cancelled {}", totals.cancelled);
    println!("# skipped {}", totals.skipped);
    println!("# todo {}", totals.todo);
    println!("# duration_ms {ms:.3}");
    if totals.fail + totals.cancelled + totals.errors > 0 || !broken.is_empty() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// A file's own TAP entry (it did not report through `node:test`): `ok` when
/// it ran cleanly, else `not ok` with its stderr as the error.
fn tap_file_entry(shown: &str, ok: bool, ms: f64, stderr: &str, tap_count: &mut u64) {
    *tap_count += 1;
    println!("# Subtest: {shown}");
    let not = if ok { "" } else { "not " };
    println!("{not}ok {tap_count} - {shown}");
    println!("  ---");
    println!("  duration_ms: {ms:.3}");
    if !ok {
        println!("  failureType: 'testCodeFailure'");
        println!("  error: |-");
        for line in stderr.lines() {
            println!("    {line}");
        }
    }
    println!("  ...");
}

/// `line` with a top-level TAP test point (`ok N - …` / `not ok N - …`)
/// renumbered from the run-wide count, which it advances.
fn tap_renumber(line: &str, tap_count: &mut u64) -> Option<String> {
    let (head, rest) = if let Some(r) = line.strip_prefix("not ok ") {
        ("not ok", r)
    } else {
        ("ok", line.strip_prefix("ok ")?)
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    *tap_count += 1;
    Some(format!("{head} {tap_count}{}", &rest[digits..]))
}

/// Runs one test file in a child process and adds its results to `totals`.
fn run_file(
    exe: &Path,
    file: &Path,
    opts: &Opts,
    totals: &mut Totals,
    broken: &mut Vec<String>,
    tap_count: &mut u64,
) {
    let (names, skips) = (&opts.names, &opts.skips);
    let tap = opts.reporter == Reporter::Tap;
    let shown = file.display().to_string();
    let started = std::time::Instant::now();
    let mut cmd = Command::new(exe);
    cmd.arg("run").arg(file).env("KATAAN_TEST_CHILD", "1");
    if !names.is_empty() {
        cmd.env("KATAAN_TEST_NAME_PATTERN", names.join("\n"));
    }
    if !skips.is_empty() {
        cmd.env("KATAAN_TEST_SKIP_PATTERN", skips.join("\n"));
    }
    if opts.only {
        cmd.env("KATAAN_TEST_ONLY", "1");
    }
    if tap {
        cmd.env("KATAAN_TEST_REPORTER", "tap");
    }
    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) if tap => {
            tap_file_entry(&shown, false, 0.0, &format!("cannot run: {e}"), tap_count);
            totals.tests += 1;
            totals.fail += 1;
            broken.push(shown);
            return;
        }
        Err(e) => {
            println!("\u{2716} {shown}");
            println!("  cannot run: {e}");
            totals.tests += 1;
            totals.fail += 1;
            broken.push(shown);
            return;
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut summary = None;
    let mut text = String::with_capacity(stdout.len());
    for line in stdout.split_inclusive('\n') {
        match line.strip_prefix(MARKER) {
            Some(json) => summary = Some(json.trim_end().to_string()),
            None => match tap_renumber(line, tap_count).filter(|_| tap) {
                Some(l) => text.push_str(&l),
                None => text.push_str(line),
            },
        }
    }
    print!("{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    if tap {
        tap_tally(
            &shown, &output, summary, &stderr, ms, totals, broken, tap_count,
        );
        return;
    }
    match summary {
        Some(json) => {
            let n = |k: &str| json_number(&json, k);
            totals.tests += n("tests");
            totals.suites += n("suites");
            totals.pass += n("pass");
            totals.fail += n("fail");
            totals.cancelled += n("cancelled");
            totals.skipped += n("skipped");
            totals.todo += n("todo");
            totals.errors += n("errors");
            eprint!("{stderr}");
            if !output.status.success() && n("fail") + n("cancelled") + n("errors") == 0 {
                // It reported, then failed anyway (an uncaught error later).
                println!("\u{2716} {shown} ({ms:.3}ms)");
                indent_lines(&stderr);
                broken.push(shown);
            }
        }
        None if output.status.success() => {
            // A file that does not use node:test passes by running cleanly.
            println!("\u{2714} {shown} ({ms:.3}ms)");
            eprint!("{stderr}");
            totals.tests += 1;
            totals.pass += 1;
        }
        None => {
            println!("\u{2716} {shown} ({ms:.3}ms)");
            indent_lines(&stderr);
            totals.tests += 1;
            totals.fail += 1;
            broken.push(shown);
        }
    }
}

/// [`run_file`]'s tally for the TAP reporter: as the spec one, with a file
/// that did not report through `node:test` as a TAP test point of its own.
#[allow(clippy::too_many_arguments)]
fn tap_tally(
    shown: &str,
    output: &std::process::Output,
    summary: Option<String>,
    stderr: &str,
    ms: f64,
    totals: &mut Totals,
    broken: &mut Vec<String>,
    tap_count: &mut u64,
) {
    let ok = output.status.success();
    match summary {
        Some(json) => {
            let n = |k: &str| json_number(&json, k);
            for k in [
                "tests",
                "suites",
                "pass",
                "fail",
                "cancelled",
                "skipped",
                "todo",
            ] {
                let v = n(k);
                match k {
                    "tests" => totals.tests += v,
                    "suites" => totals.suites += v,
                    "pass" => totals.pass += v,
                    "fail" => totals.fail += v,
                    "cancelled" => totals.cancelled += v,
                    "skipped" => totals.skipped += v,
                    _ => totals.todo += v,
                }
            }
            totals.errors += n("errors");
            if !ok && n("fail") + n("cancelled") + n("errors") == 0 {
                tap_file_entry(shown, false, ms, stderr, tap_count);
                broken.push(shown.to_string());
            } else {
                eprint!("{stderr}");
            }
        }
        None => {
            tap_file_entry(shown, ok, ms, stderr, tap_count);
            totals.tests += 1;
            if ok {
                eprint!("{stderr}");
                totals.pass += 1;
            } else {
                totals.fail += 1;
                broken.push(shown.to_string());
            }
        }
    }
}

fn indent_lines(text: &str) {
    for line in text.lines() {
        println!("  {line}");
    }
}

/// The non-negative integer value of `"key":N` in a flat JSON object.
fn json_number(json: &str, key: &str) -> u64 {
    let pat = format!("\"{key}\":");
    json.find(&pat)
        .map(|i| {
            json[i + pat.len()..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|d| d.parse().ok())
        .unwrap_or(0)
}

/// Collects the test files under `dir` (`in_test_dir`: an ancestor is named
/// `test`, so every source file counts).
fn collect(dir: &Path, in_test_dir: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let path = e.path();
        let Ok(ft) = e.file_type() else { continue };
        let is_dir = ft.is_dir() || (ft.is_symlink() && path.is_dir());
        if is_dir {
            if name == "node_modules" || name.starts_with('.') {
                continue;
            }
            collect(&path, in_test_dir || name == "test", out);
        } else if is_test_file(&name, in_test_dir) {
            out.push(path);
        }
    }
}

/// Whether a file named `name` is a test file.
fn is_test_file(name: &str, in_test_dir: bool) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !EXTS.contains(&ext) || name.ends_with(".d.ts") {
        return false;
    }
    in_test_dir
        || stem == "test"
        || stem.starts_with("test-")
        || stem.ends_with(".test")
        || stem.ends_with("-test")
        || stem.ends_with("_test")
}
