//! Node's permission model (`kataan --permission`, ROADMAP §4.6), driven
//! through `kataan run` over the fixtures in `testdata/node/permission/`.
//! Each fixture builds what it needs in a temporary directory and runs
//! `kataan` children under permission flags (`--allow-fs-read=…`,
//! `--allow-child-process`, …), printing what they could do and how each
//! refusal looked; the `.expected` outputs were recorded from Node 22.13
//! (`node <fixture> > <fixture>.expected`), so the tests do not need `node`.
//! (Unix only: the fixtures make symbolic links and spell paths with `/`.)
#![cfg(all(feature = "cli", unix))]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("permission");
    p.push(rel);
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
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// `node:fs` under the model: the permission each operation needs on each
/// path, in Node's order, over four zones (read and write granted, read,
/// write, nothing); a refusal thrown by the Sync forms, passed to (or, for
/// the few Node throws from, thrown by) the callback forms, rejecting the
/// promises; streams, watchers, `opendir`, `exists`, `openAsBlob`,
/// `chdir`; lexical paths, followed links, file descriptors unchecked,
/// relative symbolic link targets refused.
#[test]
fn fs_operations() {
    assert_eq!(run("fs.js"), expected("fs.js"));
}

/// The grant rules (`*`, wildcards, directories, missing paths, relative
/// grants, links) and `process.permission.has`.
#[test]
fn path_rules_and_has() {
    assert_eq!(run("paths.js"), expected("paths.js"));
}

/// Child processes, workers, WASI, addons and `process.binding` refused or
/// granted by their flags; the start-up warnings; `process.execArgv`
/// handed to a forked child; a worker under the same model.
#[cfg(feature = "wasi")]
#[test]
fn scopes_flags_and_inheritance() {
    assert_eq!(run("scopes.js"), expected("scopes.js"));
}

/// The command line: an entry file not granted, `require` / `import` of
/// files not granted, `-e`, and the flags' usage errors.
#[test]
fn entry_and_module_loading() {
    assert_eq!(run("cli.js"), expected("cli.js"));
}

/// Without `--permission` nothing changes: no `process.permission`, an
/// empty `process.execArgv`, every path reachable.
#[test]
fn off_by_default() {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([
            "-e",
            "console.log(typeof process.permission, JSON.stringify(process.execArgv), require('fs').existsSync('/'))",
        ])
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("spawn kataan");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "undefined [] true\n");
}

/// The flags work from `NODE_OPTIONS` too (which `process.execArgv` does
/// not list), as in Node.
#[test]
fn flags_from_node_options() {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([
            "-e",
            "console.log(process.execArgv.length, process.permission.has('fs.read', '/x'), process.permission.has('fs.write', '/x'))",
        ])
        .env("NODE_OPTIONS", "--permission --allow-fs-read=*")
        .output()
        .expect("spawn kataan");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0 true false\n");
}
