//! The WebAssembly JS API against the vendored web-platform-tests
//! `wasm/jsapi/` suite (`testdata/wpt/wasm/`, see `testdata/wpt/README.md`
//! for the upstream commit and license).
//!
//! Every `*.any.js` file runs on a fresh `Interp` with the host web globals
//! and timers, under the same minimal `testharness.js` re-implementation as
//! the streams suite (`tests/wpt/testharness.js`); its `// META: script=`
//! helpers (`wasm-module-builder.js`, `assertions.js`, …) are loaded from the
//! vendored tree first. The event loop is driven to completion and each
//! subtest's result collected.
//!
//! Gate: every subtest passes unless it is listed in
//! `tests/wasm-wpt-status.txt` (known failures, one `file :: subtest` per
//! line). A listed subtest that now passes is reported so the list can
//! shrink; regenerate it with `WPT_BLESS=1 cargo test --test wasm_wpt`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use kataan::nbexec::Interp;
use kataan::parser::Parser;

/// One subtest's `(name, status, message)`.
type SubResult = (String, String, String);

const HARNESS: &str = include_str!("wpt/testharness.js");

fn wpt_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/wpt")
}

fn status_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/wasm-wpt-status.txt")
}

/// All test files, as paths relative to `testdata/wpt`.
fn test_files() -> Vec<String> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, base, out);
            } else if p.to_string_lossy().ends_with(".any.js") {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push(rel);
            }
        }
    }
    let base = wpt_root();
    let mut out = Vec::new();
    walk(&base.join("wasm"), &base, &mut out);
    out.sort();
    out
}

/// The `// META: script=` dependencies of a test file, resolved to paths under
/// `testdata/wpt` (absolute ones from the WPT root, others from the file's
/// directory).
fn meta_scripts(rel: &str, src: &str) -> Vec<String> {
    let dir = Path::new(rel).parent().unwrap_or(Path::new(""));
    let mut out = Vec::new();
    for line in src.lines() {
        let Some(rest) = line.strip_prefix("// META: script=") else {
            continue;
        };
        let s = rest.trim();
        let joined = match s.strip_prefix('/') {
            Some(abs) => PathBuf::from(abs),
            None => dir.join(s),
        };
        let mut p = PathBuf::new();
        for part in joined.components() {
            match part {
                std::path::Component::ParentDir => {
                    p.pop();
                }
                std::path::Component::Normal(n) => p.push(n),
                _ => {}
            }
        }
        out.push(p.to_string_lossy().replace('\\', "/"));
    }
    out
}

fn run_source(interp: &mut Interp, keep: &mut Vec<kataan::ast::Program>, src: &str) -> bool {
    let Ok(program) = Parser::parse_program(src) else {
        return false;
    };
    keep.push(program);
    let program = keep.last().unwrap();
    interp.run(program).is_ok()
}

/// Runs one test file; `(subtest name, status, message)` per subtest.
fn run_file(rel: &str) -> Vec<SubResult> {
    let src = std::fs::read_to_string(wpt_root().join(rel)).expect("read test file");
    let mut keep: Vec<kataan::ast::Program> = Vec::new();
    let mut interp = Interp::new();
    kataan::host::web::install(&mut interp);
    kataan::host::timers::install(&mut interp);
    let mut errors = Vec::new();
    assert!(
        run_source(&mut interp, &mut keep, HARNESS),
        "harness must run"
    );
    for dep in meta_scripts(rel, &src) {
        let dsrc = std::fs::read_to_string(wpt_root().join(&dep)).unwrap_or_default();
        if !run_source(&mut interp, &mut keep, &dsrc) {
            errors.push(format!("dependency {dep} failed to load"));
        }
    }
    match Parser::parse_program(&src) {
        Ok(p) => {
            keep.push(p);
            if let Err(e) = interp.run(keep.last().unwrap()) {
                errors.push(format!("file threw: {e:?}"));
            }
        }
        Err(e) => errors.push(format!("parse error: {e}")),
    }
    run_source(&mut interp, &mut keep, "__wpt_loaded();");
    for _ in 0..8 {
        if kataan::host::timers::run_event_loop(&mut interp).is_ok() {
            break;
        }
    }
    let mut out: Vec<SubResult> = interp
        .output()
        .lines()
        .filter_map(|l| l.strip_prefix('\u{1}'))
        .filter_map(|l| l.strip_prefix("WPT\t"))
        .map(|l| {
            let mut parts = l.splitn(3, '\t');
            let status = parts.next().unwrap_or("").to_string();
            let name = parts.next().unwrap_or("").to_string();
            let msg = parts.next().unwrap_or("").to_string();
            (name, status, msg)
        })
        .collect();
    if out.is_empty() && errors.is_empty() {
        errors.push("no results (harness did not finish)".into());
    }
    for e in errors {
        out.push(("(file)".into(), "FAIL".into(), e));
    }
    drop(interp);
    out
}

#[test]
fn wpt_wasm_jsapi() {
    let files = test_files();
    assert!(
        !files.is_empty(),
        "no vendored WPT files under testdata/wpt/wasm"
    );
    let only = std::env::var("WPT_FILTER").ok();
    let results: Mutex<BTreeMap<String, Vec<SubResult>>> = Mutex::new(BTreeMap::new());
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(8);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(rel) = files.get(i) else {
                        break;
                    };
                    if only.as_ref().is_some_and(|f| !rel.contains(f.as_str())) {
                        continue;
                    }
                    let rel = rel.clone();
                    let r = std::thread::Builder::new()
                        .stack_size(256 << 20)
                        .spawn({
                            let rel = rel.clone();
                            move || run_file(&rel)
                        })
                        .unwrap()
                        .join()
                        .unwrap_or_else(|_| {
                            vec![("(file)".into(), "FAIL".into(), "panicked".into())]
                        });
                    results.lock().unwrap().insert(rel, r);
                }
            });
        }
    });
    let results = results.into_inner().unwrap();

    let expected: std::collections::BTreeSet<String> = std::fs::read_to_string(status_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    let mut summary = String::new();
    let mut failing = Vec::new();
    let mut unexpected = Vec::new();
    let mut fixed = Vec::new();
    let mut by_area: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for (file, subs) in &results {
        let area = file
            .rsplit_once('/')
            .map_or(file.as_str(), |x| x.0)
            .to_string();
        for (name, status, msg) in subs {
            let key = format!("{file} :: {name}");
            let e = by_area.entry(area.clone()).or_default();
            e.1 += 1;
            if status == "PASS" {
                e.0 += 1;
                if expected.contains(&key) {
                    fixed.push(key);
                }
            } else {
                if !expected.contains(&key) || std::env::var_os("WPT_VERBOSE").is_some() {
                    unexpected.push(format!("{key}\n    {status}: {msg}"));
                }
                failing.push(key);
            }
        }
    }
    let (mut pass, mut total) = (0, 0);
    for (area, (p, t)) in &by_area {
        let _ = writeln!(summary, "  {area}: {p}/{t}");
        pass += p;
        total += t;
    }
    println!("WPT wasm/jsapi: {pass}/{total} subtests pass\n{summary}");
    if std::env::var_os("WPT_BLESS").is_some() {
        let mut s = String::from(
            "# Known-failing WPT wasm/jsapi subtests (tests/wasm_wpt.rs). Regenerate with\n\
             # `WPT_BLESS=1 cargo test --test wasm_wpt`.\n",
        );
        for k in &failing {
            s.push_str(k);
            s.push('\n');
        }
        std::fs::write(status_path(), s).expect("write status file");
        return;
    }
    for k in &fixed {
        println!("now passing (remove from tests/wasm-wpt-status.txt): {k}");
    }
    assert!(
        unexpected.is_empty(),
        "{} unexpected WPT failure(s):\n{}",
        unexpected.len(),
        unexpected.join("\n")
    );
}
