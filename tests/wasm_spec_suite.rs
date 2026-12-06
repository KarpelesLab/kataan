//! The official WebAssembly spec test suite (`testdata/wasm-spec/core/*.wast`,
//! tag `wg-2.0`, plus `proposals/<name>/*.wast` for implemented post-2.0
//! proposals) run through Kataan's WebAssembly engine as a regression gate.
//!
//! Every command of every script (each `module`, `register`, action and
//! assertion) is one test, identified by its path under `testdata/wasm-spec/`
//! and line, e.g. `core/<file>.wast:<line>`. The
//! known-failing ones are listed in `tests/wasm-spec-status.txt`; the gate
//! fails when a command outside the ledger fails (a regression) **or** when a
//! ledgered command now passes (so a fix is locked in by removing its line).
//! Regenerate the ledger with `KATAAN_WASM_SPEC_BLESS=1`.
//!
//! The summary breaks the pass counts down per proposal: a command is counted
//! under every post-MVP feature its module uses (as recorded by the WAT
//! encoder), and under `mvp` when it uses none.

use kataan::wasm_rt::{
    FEATURE_EXCEPTIONS, FEATURE_EXTENDED_CONST, FEATURE_FUNC_REFS, FEATURE_GC, FEATURE_MEMORY64,
    FEATURE_MULTI_MEMORY, FEATURE_RELAXED_SIMD, FEATURE_SIMD, FEATURE_TAIL_CALL, FEATURE_THREADS,
};
use kataan::wasm_spec::{
    F_BULK, F_MULTI_VALUE, F_REF_TYPES, F_SAT, F_SIGN_EXT, Outcome, run_script,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn ledger_path() -> PathBuf {
    root().join("tests/wasm-spec-status.txt")
}

fn read_ledger() -> BTreeSet<String> {
    let text = std::fs::read_to_string(ledger_path()).unwrap_or_default();
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

const PROPOSALS: [(&str, u32); 15] = [
    ("sign-ext", F_SIGN_EXT),
    ("sat-conversion", F_SAT),
    ("multi-value", F_MULTI_VALUE),
    ("bulk-memory", F_BULK),
    ("reference-types", F_REF_TYPES),
    ("extended-const", FEATURE_EXTENDED_CONST),
    ("tail-call", FEATURE_TAIL_CALL),
    ("simd", FEATURE_SIMD),
    ("exceptions", FEATURE_EXCEPTIONS),
    ("threads", FEATURE_THREADS),
    ("multi-memory", FEATURE_MULTI_MEMORY),
    ("relaxed-simd", FEATURE_RELAXED_SIMD),
    ("function-refs", FEATURE_FUNC_REFS),
    ("gc", FEATURE_GC),
    ("memory64", FEATURE_MEMORY64),
];

/// Test directories written against WebAssembly 3.0 rules (GC relaxations
/// of constant expressions, multi-memory).
const WASM3_DIRS: [&str; 3] = [
    "proposals/function-references/",
    "proposals/gc/",
    "proposals/memory64/",
];

/// Every `.wast` under `dir`, recursively, as `(path relative to base, path)`.
fn collect(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            collect(base, &p, out);
        } else if p.extension().is_some_and(|x| x == "wast") {
            let rel = p
                .strip_prefix(base)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, p));
        }
    }
}

#[test]
fn wasm_spec_suite() {
    let base = root().join("testdata/wasm-spec");
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect(&base, &base.join("core"), &mut files);
    collect(&base, &base.join("proposals"), &mut files);
    files.sort();
    assert!(!files.is_empty(), "no .wast files found");

    // The harness raises the call-depth cap (the interpreter is not native-stack
    // recursive) and disables fuel; both still bound runaway programs.
    let limits = kataan::limits::WasmLimits {
        max_call_depth: 20_000,
        fuel: Some(20_000_000_000),
        ..Default::default()
    };

    let filter = std::env::var("KATAAN_WASM_SPEC_FILTER").ok();
    let mut fails: BTreeMap<String, String> = BTreeMap::new();
    let mut per_file: Vec<(String, usize, usize)> = Vec::new();
    let mut per_prop: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut total = (0usize, 0usize);
    for (name, path) in &files {
        let name = name.clone();
        if let Some(f) = &filter
            && !name.contains(f.as_str())
        {
            continue;
        }
        let src = std::fs::read_to_string(path).expect("read .wast");
        // Multi-memory (WebAssembly 3.0) changes 2.0 rules the other suites
        // check ("multiple memories", zero bytes): on for its own tests only.
        let wasm3 = WASM3_DIRS.iter().any(|d| name.starts_with(d));
        let limits = kataan::limits::WasmLimits {
            multi_memory: name.starts_with("proposals/multi-memory/") || wasm3,
            gc: wasm3,
            memory64: wasm3,
            ..limits
        };
        let outcomes: Vec<Outcome> = match run_script(&src, &limits) {
            Ok(o) => o,
            Err(e) => {
                fails.insert(format!("{name}:0"), format!("script parse error: {e}"));
                per_file.push((name, 0, 1));
                total.1 += 1;
                continue;
            }
        };
        let mut pass = 0;
        for o in &outcomes {
            let id = format!("{name}:{}", o.line);
            let mut props: Vec<&str> = PROPOSALS
                .iter()
                .filter(|(_, bit)| o.features & bit != 0)
                .map(|(n, _)| *n)
                .collect();
            if props.is_empty() {
                props.push("mvp");
            }
            for p in props {
                let e = per_prop.entry(p).or_default();
                e.1 += 1;
                if o.passed {
                    e.0 += 1;
                }
            }
            if o.passed {
                pass += 1;
            } else {
                let mut d = o.detail.replace('\n', " ");
                d.truncate(160);
                fails.insert(id, format!("{}: {d}", o.kind));
            }
        }
        total.0 += pass;
        total.1 += outcomes.len();
        per_file.push((name, pass, outcomes.len()));
    }

    eprintln!("\nWebAssembly spec suite (wg-2.0 core + proposals), per file:");
    for (n, p, t) in &per_file {
        if p != t {
            eprintln!("  {n:40} {p:6}/{t:<6}");
        }
    }
    let full = per_file.iter().filter(|(_, p, t)| p == t).count();
    eprintln!("  ({full} of {} files pass completely)", per_file.len());
    eprintln!("Per proposal (commands whose module uses the feature):");
    for (p, (a, b)) in &per_prop {
        eprintln!("  {p:16} {a:6}/{b:<6}");
    }
    eprintln!("TOTAL {}/{} commands pass\n", total.0, total.1);

    if std::env::var("KATAAN_WASM_SPEC_BLESS").is_ok_and(|v| v == "1") {
        let mut out = String::from(
            "# WebAssembly spec-suite known-failures ledger (paths under testdata/wasm-spec/).\n\
             # One `<dir>/<file>.wast:<line>` per failing command. Regenerate with\n\
             # KATAAN_WASM_SPEC_BLESS=1 cargo test --test wasm_spec_suite. Target: empty.\n",
        );
        for (id, why) in &fails {
            out.push_str(&format!("{id}  # {why}\n"));
        }
        std::fs::write(ledger_path(), out).expect("write ledger");
        eprintln!("ledger written: {} entries", fails.len());
        return;
    }

    let ledger = read_ledger();
    let in_subset = |id: &str| filter.as_ref().is_none_or(|f| id.contains(f.as_str()));
    let regressions: Vec<_> = fails.keys().filter(|id| !ledger.contains(*id)).collect();
    let fixed: Vec<_> = ledger
        .iter()
        .filter(|id| in_subset(id) && !fails.contains_key(*id))
        .collect();
    for id in &regressions {
        eprintln!("REGRESSION {id}  ({})", fails[*id]);
    }
    for id in &fixed {
        eprintln!("NOW PASSING {id}  (remove it from tests/wasm-spec-status.txt)");
    }
    assert!(
        regressions.is_empty() && fixed.is_empty(),
        "{} regressions, {} ledger entries now pass (bless with KATAAN_WASM_SPEC_BLESS=1)",
        regressions.len(),
        fixed.len()
    );
}

/// Debug helper: runs the script file named by `KATAAN_WAST` and prints every
/// failing command.
#[test]
#[ignore]
fn wast_debug() {
    let Ok(path) = std::env::var("KATAAN_WAST") else {
        return;
    };
    let src = std::fs::read_to_string(path).expect("read script");
    let limits = kataan::limits::WasmLimits {
        max_call_depth: 20_000,
        ..Default::default()
    };
    for o in run_script(&src, &limits).unwrap() {
        if !o.passed {
            eprintln!("line {} {}: {}", o.line, o.kind, o.detail);
        }
    }
}
