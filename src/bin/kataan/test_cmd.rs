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
//! sums. A file that fails without reporting (a syntax error, an uncaught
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

/// Runs `kataan test ARGS…`.
pub(crate) fn run_tests(args: &[&str]) -> ExitCode {
    let mut names: Vec<String> = Vec::new();
    let mut skips: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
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
    let started = std::time::Instant::now();
    let mut totals = Totals::default();
    let mut broken: Vec<String> = Vec::new();
    for file in &files {
        run_file(&exe, file, &names, &skips, &mut totals, &mut broken);
    }
    let ms = started.elapsed().as_secs_f64() * 1000.0;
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

/// Runs one test file in a child process and adds its results to `totals`.
fn run_file(
    exe: &Path,
    file: &Path,
    names: &[String],
    skips: &[String],
    totals: &mut Totals,
    broken: &mut Vec<String>,
) {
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
    let output = match cmd.output() {
        Ok(o) => o,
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
            None => text.push_str(line),
        }
    }
    print!("{text}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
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
