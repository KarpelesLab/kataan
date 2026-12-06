//! WASI through the `kataan` binary: `node:wasi` (the official preview1
//! suite again, driven by `testdata/wasi/node_driver.mjs` over the
//! WebAssembly JS API, plus the `WASI` class's own behavior) and the
//! `kataan wasm` command.
#![cfg(all(feature = "wasi", feature = "cli"))]

use kataan::host::resolve::Json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const SUITE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/wasi/testsuite");
const DRIVER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/wasi/node_driver.mjs");

fn kataan(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn kataan")
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("kataan-wasi-node-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("scratch dir");
    d
}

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

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn wat_file(dir: &Path, name: &str, wat: &str) -> PathBuf {
    let bytes = kataan::wasm_spec::wat_to_binary(wat).expect("assemble WAT");
    let p = dir.join(name);
    std::fs::write(&p, bytes).expect("write wasm");
    p
}

/// The official suite's preview1 tests through `node:wasi` (same ledger and
/// gating as `tests/wasi_testsuite.rs`).
#[test]
fn node_wasi_runs_the_wasi_testsuite() {
    let ledger: Vec<String> = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/wasi-testsuite-status.txt"
    ))
    .expect("ledger")
    .lines()
    .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
    .filter(|l| !l.is_empty())
    .collect();
    let strict_fs = cfg!(target_os = "linux");
    let (mut total, mut passed) = (0, 0);
    let mut problems = Vec::new();
    for suite in ["assemblyscript", "c", "rust"] {
        let dir = Path::new(SUITE).join(suite);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .expect("suite dir")
            .filter_map(|e| {
                let n = e.ok()?.file_name().into_string().ok()?;
                n.strip_suffix(".wasm").map(str::to_string)
            })
            .collect();
        names.sort();
        for name in names {
            let id = format!("{suite}/{name}");
            let spec = std::fs::read_to_string(dir.join(format!("{name}.json")))
                .ok()
                .and_then(|t| Json::parse(&t));
            let get = |k: &str| spec.as_ref().and_then(|s| s.get(k));
            let mut args = vec![json_str(&format!("{name}.wasm"))];
            if let Some(Json::Arr(a)) = get("args") {
                args.extend(a.iter().map(|v| json_str(v.as_str().unwrap_or(""))));
            }
            let env: Vec<String> = match get("env") {
                Some(Json::Obj(o)) => o
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_str(k), json_str(v.as_str().unwrap_or(""))))
                    .collect(),
                _ => Vec::new(),
            };
            let root = get("root").and_then(Json::as_str).map(|r| {
                let tmp = scratch(&format!("{suite}-{name}"));
                copy_tree(&dir.join(r), &tmp);
                tmp
            });
            let wasm = dir.join(format!("{name}.wasm"));
            let out = kataan(&[
                "run",
                DRIVER,
                wasm.to_str().unwrap(),
                root.as_deref().map_or("-", |p| p.to_str().unwrap()),
                &format!("[{}]", args.join(",")),
                &format!("{{{}}}", env.join(",")),
            ]);
            if let Some(r) = &root {
                let _ = std::fs::remove_dir_all(r);
            }
            let want_code = match get("exit_code") {
                Some(Json::Num(n)) => *n as i32,
                _ => 0,
            };
            let stdout = String::from_utf8_lossy(&out.stdout);
            let ok = out.status.code() == Some(want_code)
                && get("stdout")
                    .and_then(Json::as_str)
                    .is_none_or(|w| w == stdout);
            total += 1;
            if ok {
                passed += 1;
            }
            let gated = strict_fs || root.is_none();
            match (ok, ledger.contains(&id)) {
                (false, false) if gated => problems.push(format!(
                    "FAIL {id}: status {:?}, stdout {stdout:?}, stderr {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr)
                )),
                (true, true) if gated => problems.push(format!("PASS {id} is in the ledger")),
                _ => {}
            }
        }
    }
    eprintln!("node:wasi wasi-testsuite preview1: {passed}/{total} pass");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

const HELLO: &str = r#"(module
  (import "wasi_snapshot_preview1" "fd_write" (func $w (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "hi\n")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 3))
    (drop (call $w (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $exit (i32.const 3))))"#;

/// The `WASI` class: option validation, `getImportObject`, `start`'s checks
/// and exit code, a second `start`, `returnOnExit: false`, `initialize`.
#[test]
fn node_wasi_class_behaves_like_node() {
    let dir = scratch("class");
    let wasm = wat_file(&dir, "hello.wasm", HELLO);
    let reactor = wat_file(
        &dir,
        "reactor.wasm",
        r#"(module (memory (export "memory") 1) (global $g (mut i32) (i32.const 0))
             (func (export "_initialize") (global.set $g (i32.const 42)))
             (func (export "get") (result i32) (global.get $g)))"#,
    );
    let script = dir.join("t.mjs");
    std::fs::write(
        &script,
        format!(
            r#"import {{ WASI }} from 'node:wasi';
import {{ readFileSync }} from 'node:fs';
const bytes = readFileSync({wasm});
const t = (f) => {{ try {{ f(); return 'ok'; }} catch (e) {{ return e.name + ':' + (e.code || ''); }} }};
console.log(t(() => new WASI()), t(() => new WASI({{ version: 'x' }})), t(() => WASI({{ version: 'preview1' }})));
const w = new WASI({{ version: 'preview1' }});
const io = w.getImportObject();
console.log(Object.keys(io).join(), typeof io.wasi_snapshot_preview1.fd_write, io.wasi_snapshot_preview1 === w.wasiImport);
console.log(t(() => w.start({{}})));
const {{ instance }} = await WebAssembly.instantiate(bytes, io);
console.log('code', w.start(instance));
console.log(t(() => w.start(instance)));
const r = new WASI({{ version: 'preview1' }});
const ri = (await WebAssembly.instantiate(readFileSync({reactor}), r.getImportObject())).instance;
console.log(t(() => r.start(ri)), t(() => r.initialize(ri)), ri.exports.get());
const x = new WASI({{ version: 'preview1', returnOnExit: false }});
const xi = (await WebAssembly.instantiate(bytes, x.getImportObject())).instance;
x.start(xi);
console.log('not reached');
"#,
            wasm = json_str(wasm.to_str().unwrap()),
            reactor = json_str(reactor.to_str().unwrap()),
        ),
    )
    .unwrap();
    let out = kataan(&["run", script.to_str().unwrap()]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        stdout,
        "TypeError:ERR_INVALID_ARG_TYPE TypeError:ERR_INVALID_ARG_VALUE TypeError:\n\
         wasi_snapshot_preview1 function true\n\
         TypeError:ERR_INVALID_ARG_TYPE\n\
         hi\ncode 3\n\
         Error:ERR_WASI_ALREADY_STARTED\n\
         TypeError:ERR_INVALID_ARG_TYPE ok 42\n\
         hi\n",
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(3));
}

/// `kataan wasm`: arguments, `--env`, `--dir host::guest`, the exit code,
/// the `run` alias, a `.wat` file, and a trap.
#[test]
fn kataan_wasm_command() {
    let dir = scratch("cli");
    std::fs::write(dir.join("in.txt"), "file contents\n").unwrap();
    // Prints argv[1], $NAME, then copies /data/in.txt to stdout; exits 5.
    let wat = r#"(module
  (import "wasi_snapshot_preview1" "args_get" (func $args_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_get" (func $environ_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $fd_read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open" (func $path_open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 900) "in.txt")
  (func $strlen (param $p i32) (result i32) (local $n i32)
    (block $done (loop $l
      (br_if $done (i32.eqz (i32.load8_u (i32.add (local.get $p) (local.get $n)))))
      (local.set $n (i32.add (local.get $n) (i32.const 1)))
      (br $l)))
    (local.get $n))
  (func $puts (param $p i32)
    (i32.store (i32.const 0) (local.get $p))
    (i32.store (i32.const 4) (call $strlen (local.get $p)))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (i32.store8 (i32.const 12) (i32.const 10))
    (i32.store (i32.const 0) (i32.const 12))
    (i32.store (i32.const 4) (i32.const 1))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8))))
  (func (export "_start") (local $fd i32) (local $n i32)
    (drop (call $args_get (i32.const 100) (i32.const 200)))
    (call $puts (i32.load (i32.const 104)))
    (drop (call $environ_get (i32.const 100) (i32.const 200)))
    (call $puts (i32.load (i32.const 100)))
    (if (call $path_open (i32.const 3) (i32.const 1) (i32.const 900) (i32.const 6)
          (i32.const 0) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 20))
      (then (call $exit (i32.const 99))))
    (i32.store (i32.const 0) (i32.const 1000))
    (i32.store (i32.const 4) (i32.const 100))
    (drop (call $fd_read (i32.load (i32.const 20)) (i32.const 0) (i32.const 1) (i32.const 24)))
    (i32.store (i32.const 4) (i32.load (i32.const 24)))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $exit (i32.const 5))))"#;
    let wat_path = dir.join("prog.wat");
    std::fs::write(&wat_path, wat).unwrap();
    let wasm = wat_file(&dir, "prog.wasm", wat);
    let spec = format!("{}::/data", dir.display());
    for (sub, file) in [("wasm", &wasm), ("run", &wasm), ("wasm", &wat_path)] {
        let out = kataan(&[
            sub,
            "--dir",
            &spec,
            "--env",
            "NAME=value",
            file.to_str().unwrap(),
            "arg one",
        ]);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "arg one\nNAME=value\nfile contents\n",
            "{sub} {}: stderr {}",
            file.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(5));
    }
    // Without the preopen the open fails (fd 3 is not a directory).
    let out = kataan(&["wasm", wasm.to_str().unwrap(), "x"]);
    assert_eq!(out.status.code(), Some(99));
    // The host environment is not inherited.
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["wasm", "--dir", &spec, wasm.to_str().unwrap(), "y"])
        .env("NAME", "leaked")
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("leaked"),
        "host env leaked"
    );
    // A trap exits with 134 and a message.
    let trap = wat_file(
        &dir,
        "trap.wasm",
        r#"(module (memory (export "memory") 1) (func (export "_start") unreachable))"#,
    );
    let out = kataan(&["wasm", trap.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(134));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unreachable"));
    // An import that is not preview1 is a link error.
    let bad = wat_file(
        &dir,
        "bad.wasm",
        r#"(module (import "env" "f" (func)) (memory (export "memory") 1) (func (export "_start")))"#,
    );
    let out = kataan(&["wasm", bad.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown import env.f"));
    let _ = std::fs::remove_dir_all(&dir);
}
