//! The official WASI test suite's preview1 tests (`testdata/wasi/testsuite/`,
//! vendored from WebAssembly/wasi-testsuite) run through `kataan::wasi`.
//!
//! Each test is a prebuilt `.wasm` command (AssemblyScript, C over
//! wasi-libc, Rust `std`) with an optional JSON specification: arguments,
//! environment, a fixture directory preopened as `/`, the expected exit code
//! and standard output. The fixture is copied to a fresh temporary directory
//! per test (the tests create, rename and delete files in it).
//!
//! The gate: every test passes except those listed in
//! `tests/wasi-testsuite-status.txt`, and every listed test still fails (a
//! fixed one must come off the list). The filesystem tests are gated on
//! Linux; on other hosts the tests with no fixture directory are gated and
//! the rest are run and reported (their errno and link semantics are the
//! host's, which the suite's own expectations vary on).
#![cfg(all(feature = "wasi", feature = "host"))]

use kataan::host::resolve::Json;
use kataan::wasi::{Wasi, WasiConfig, WasiInput, WasiOutput, run::default_limits, run_module};
use std::path::{Path, PathBuf};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/wasi/testsuite");
const SUITES: [&str; 3] = ["assemblyscript", "c", "rust"];

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create fixture dir");
    for ent in std::fs::read_dir(from).expect("read fixture dir") {
        let ent = ent.expect("fixture entry");
        let dst = to.join(ent.file_name());
        if ent.file_type().expect("file type").is_dir() {
            copy_tree(&ent.path(), &dst);
        } else {
            std::fs::copy(ent.path(), &dst).expect("copy fixture file");
        }
    }
}

struct Outcome {
    passed: bool,
    detail: String,
    has_root: bool,
}

fn run_test(dir: &Path, name: &str) -> Outcome {
    let spec = std::fs::read_to_string(dir.join(format!("{name}.json")))
        .ok()
        .map(|t| Json::parse(&t).expect("valid test JSON"));
    let get = |k: &str| spec.as_ref().and_then(|s| s.get(k));
    let mut cfg = WasiConfig {
        stdin: WasiInput::Bytes(Vec::new()),
        stdout: WasiOutput::Capture,
        stderr: WasiOutput::Capture,
        ..WasiConfig::default()
    };
    cfg.args.push(format!("{name}.wasm"));
    if let Some(Json::Arr(a)) = get("args") {
        cfg.args
            .extend(a.iter().map(|v| v.as_str().unwrap_or("").to_string()));
    }
    if let Some(Json::Obj(o)) = get("env") {
        for (k, v) in o {
            cfg.env
                .push((k.clone(), v.as_str().unwrap_or("").to_string()));
        }
    }
    let mut scratch: Option<PathBuf> = None;
    if let Some(root) = get("root").and_then(Json::as_str) {
        let tmp = std::env::temp_dir().join(format!(
            "kataan-wasi-testsuite-{}-{}-{name}",
            std::process::id(),
            dir.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        copy_tree(&dir.join(root), &tmp);
        cfg.preopens.push(("/".to_string(), tmp.clone()));
        scratch = Some(tmp);
    }
    let want_code = match get("exit_code") {
        Some(Json::Num(n)) => *n as i32,
        _ => 0,
    };
    let want_out = get("stdout").and_then(Json::as_str).map(str::to_string);
    let bytes = std::fs::read(dir.join(format!("{name}.wasm"))).expect("read test wasm");
    let mut wasi = Wasi::new(cfg).expect("wasi context");
    let r = run_module(&bytes, &mut wasi, default_limits());
    let out = String::from_utf8_lossy(&wasi.take_stdout()).into_owned();
    let err = String::from_utf8_lossy(&wasi.take_stderr()).into_owned();
    if let Some(tmp) = &scratch {
        let _ = std::fs::remove_dir_all(tmp);
    }
    let (passed, why) = match &r {
        Ok(code) if *code != want_code => (false, format!("exit code {code}, want {want_code}")),
        Ok(_) if want_out.as_ref().is_some_and(|w| *w != out) => {
            (false, format!("stdout {out:?}, want {want_out:?}"))
        }
        Ok(_) => (true, String::new()),
        Err(e) => (false, e.to_string()),
    };
    let tail: String = err
        .chars()
        .rev()
        .take(400)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    Outcome {
        passed,
        detail: if passed {
            why
        } else {
            format!("{why}; stderr: {tail}")
        },
        has_root: scratch.is_some(),
    }
}

fn expected_failures() -> Vec<String> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/wasi-testsuite-status.txt"
    ))
    .expect("read tests/wasi-testsuite-status.txt");
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

#[test]
fn wasi_testsuite_preview1() {
    let ledger = expected_failures();
    let strict_fs = cfg!(target_os = "linux");
    let mut problems = Vec::new();
    let (mut total, mut passed) = (0, 0);
    let mut per_suite = Vec::new();
    for suite in SUITES {
        let dir = Path::new(ROOT).join(suite);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("read suite dir")
            .filter_map(|e| {
                let n = e.ok()?.file_name().into_string().ok()?;
                n.strip_suffix(".wasm").map(str::to_string)
            })
            .collect();
        names.sort();
        let (mut s_total, mut s_passed) = (0, 0);
        for name in &names {
            let id = format!("{suite}/{name}");
            let o = run_test(&dir, name);
            total += 1;
            s_total += 1;
            if o.passed {
                passed += 1;
                s_passed += 1;
            }
            let gated = strict_fs || !o.has_root;
            let listed = ledger.contains(&id);
            match (o.passed, listed) {
                (false, false) if gated => problems.push(format!("FAIL {id}: {}", o.detail)),
                (false, false) => eprintln!("(not gated here) FAIL {id}: {}", o.detail),
                (true, true) if gated => problems.push(format!(
                    "PASS {id} is listed in tests/wasi-testsuite-status.txt: remove it"
                )),
                _ => {}
            }
        }
        per_suite.push(format!("{suite} {s_passed}/{s_total}"));
    }
    eprintln!(
        "wasi-testsuite preview1: {passed}/{total} pass ({})",
        per_suite.join(", ")
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
