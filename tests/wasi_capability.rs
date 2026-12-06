//! The WASI capability model (`kataan::wasi`): a program reaches only the
//! preopened directories, and nothing outside them through `..`, absolute
//! paths or symbolic links — including links planted by the host. Each case
//! is a small WAT program (assembled at test time) that makes one call and
//! exits with its errno.
#![cfg(feature = "wasi")]

use kataan::wasi::{Wasi, WasiConfig, WasiInput, WasiOutput, run::default_limits, run_module};
use std::path::{Path, PathBuf};

const ENOENT: i32 = 44;
/// Only the symlink cases (Unix) expect it.
#[cfg(unix)]
const ELOOP: i32 = 32;
const ENOTCAPABLE: i32 = 76;

const SIGS: &[(&str, &str)] = &[
    (
        "path_open",
        "(param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)",
    ),
    (
        "path_filestat_get",
        "(param i32 i32 i32 i32 i32) (result i32)",
    ),
    ("path_create_directory", "(param i32 i32 i32) (result i32)"),
    ("path_unlink_file", "(param i32 i32 i32) (result i32)"),
    (
        "path_rename",
        "(param i32 i32 i32 i32 i32 i32) (result i32)",
    ),
    ("path_symlink", "(param i32 i32 i32 i32 i32) (result i32)"),
    (
        "path_readlink",
        "(param i32 i32 i32 i32 i32 i32) (result i32)",
    ),
    ("environ_sizes_get", "(param i32 i32) (result i32)"),
];

/// Paths are placed at 1024 and 2048; `body` is the expression whose value
/// becomes the exit code.
fn program(body: &str, p1: &str, p2: &str) -> Vec<u8> {
    let mut wat = String::from("(module\n");
    for (name, sig) in SIGS {
        wat.push_str(&format!(
            "(import \"wasi_snapshot_preview1\" \"{name}\" (func ${name} {sig}))\n"
        ));
    }
    wat.push_str(
        "(import \"wasi_snapshot_preview1\" \"proc_exit\" (func $exit (param i32)))\n\
         (memory (export \"memory\") 1)\n",
    );
    wat.push_str(&format!(
        "(data (i32.const 1024) \"{p1}\")\n(data (i32.const 2048) \"{p2}\")\n"
    ));
    wat.push_str(&format!("(func (export \"_start\") (call $exit {body})))"));
    kataan::wasm_spec::wat_to_binary(&wat).unwrap_or_else(|e| panic!("{e}\n{wat}"))
}

fn run(sandbox: &Path, bytes: &[u8]) -> i32 {
    let mut wasi = Wasi::new(WasiConfig {
        args: vec!["t".into()],
        preopens: vec![("/".into(), sandbox.to_path_buf())],
        stdin: WasiInput::Bytes(Vec::new()),
        stdout: WasiOutput::Capture,
        stderr: WasiOutput::Capture,
        ..WasiConfig::default()
    })
    .expect("context");
    run_module(bytes, &mut wasi, default_limits()).expect("runs")
}

/// `path_open(3, follow?, p1)` for reading.
fn open(sandbox: &Path, path: &str, follow: bool) -> i32 {
    let body = format!(
        "(call $path_open (i32.const 3) (i32.const {}) (i32.const 1024) (i32.const {}) \
         (i32.const 0) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 512))",
        u32::from(follow),
        path.len()
    );
    run(sandbox, &program(&body, path, ""))
}

fn setup(tag: &str) -> (PathBuf, PathBuf) {
    let top = std::env::temp_dir().join(format!("kataan-wasi-cap-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&top);
    let sandbox = top.join("sandbox");
    std::fs::create_dir_all(sandbox.join("inner")).unwrap();
    std::fs::create_dir_all(top.join("outside")).unwrap();
    std::fs::write(top.join("outside/secret.txt"), "secret").unwrap();
    std::fs::write(sandbox.join("inner/f.txt"), "inside").unwrap();
    (top, sandbox)
}

#[test]
fn dotdot_and_absolute_paths_stay_inside() {
    let (top, sb) = setup("dotdot");
    assert_eq!(open(&sb, "inner/f.txt", true), 0);
    assert_eq!(open(&sb, "inner/../inner/./f.txt", true), 0);
    assert_eq!(open(&sb, "../outside/secret.txt", true), ENOTCAPABLE);
    assert_eq!(
        open(&sb, "inner/../../outside/secret.txt", true),
        ENOTCAPABLE
    );
    assert_eq!(open(&sb, "/inner/f.txt", true), ENOTCAPABLE);
    assert_eq!(open(&sb, "missing/../inner/f.txt", true), ENOENT);
    // From a descriptor for a subdirectory, `..` may not climb above it.
    let body = "(block (result i32) \
        (drop (call $path_open (i32.const 3) (i32.const 0) (i32.const 1024) (i32.const 5) \
            (i32.const 2) (i64.const -65) (i64.const -1) (i32.const 0) (i32.const 512))) \
        (call $path_open (i32.load (i32.const 512)) (i32.const 0) (i32.const 2048) (i32.const LEN) \
            (i32.const 0) (i64.const 2) (i64.const 0) (i32.const 0) (i32.const 516)))";
    let from_inner = |p: &str| {
        run(
            &sb,
            &program(&body.replace("LEN", &p.len().to_string()), "inner", p),
        )
    };
    assert_eq!(from_inner("f.txt"), 0);
    assert_eq!(from_inner("../inner/f.txt"), ENOTCAPABLE);
    assert_eq!(from_inner("./.."), ENOTCAPABLE);
    // Moving a file out, or creating a directory out, is refused.
    let mv = "(call $path_rename (i32.const 3) (i32.const 1024) (i32.const 11) \
              (i32.const 3) (i32.const 2048) (i32.const 9))";
    assert_eq!(
        run(&sb, &program(mv, "inner/f.txt", "../stolen")),
        ENOTCAPABLE
    );
    assert!(sb.join("inner/f.txt").exists() && !top.join("stolen").exists());
    let mk = "(call $path_create_directory (i32.const 3) (i32.const 1024) (i32.const 9))";
    assert_eq!(run(&sb, &program(mk, "../newdir", "")), ENOTCAPABLE);
    assert!(!top.join("newdir").exists());
    let _ = std::fs::remove_dir_all(&top);
}

#[test]
fn environment_is_only_what_was_given() {
    let (top, sb) = setup("env");
    // The host has variables; the guest must see none of them.
    let body = "(block (result i32) \
        (drop (call $environ_sizes_get (i32.const 0) (i32.const 4))) (i32.load (i32.const 0)))";
    assert_eq!(run(&sb, &program(body, "", "")), 0);
    let _ = std::fs::remove_dir_all(&top);
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_escape() {
    use std::os::unix::fs::symlink;
    let (top, sb) = setup("symlink");
    let secret = top.join("outside/secret.txt");
    symlink(&secret, sb.join("esc_abs")).unwrap();
    symlink("../outside/secret.txt", sb.join("esc_rel")).unwrap();
    symlink("..", sb.join("esc_dir")).unwrap();
    symlink("inner/f.txt", sb.join("ok_link")).unwrap();
    symlink("../inner/f.txt", sb.join("inner/up")).unwrap();
    symlink("loop", sb.join("loop")).unwrap();
    symlink("inner/../esc_dir", sb.join("chain")).unwrap();

    assert_eq!(open(&sb, "esc_abs", true), ENOTCAPABLE);
    assert_eq!(open(&sb, "esc_rel", true), ENOTCAPABLE);
    assert_eq!(open(&sb, "esc_dir/outside/secret.txt", true), ENOTCAPABLE);
    assert_eq!(open(&sb, "esc_dir/outside/secret.txt", false), ENOTCAPABLE);
    assert_eq!(open(&sb, "chain/outside/secret.txt", true), ENOTCAPABLE);
    assert_eq!(open(&sb, "ok_link", true), 0);
    assert_eq!(open(&sb, "inner/up", true), 0);
    assert_eq!(open(&sb, "loop", true), ELOOP);
    // Not following the last link: the link itself is not opened.
    assert_eq!(open(&sb, "esc_abs", false), ELOOP);
    // A link may be inspected and read, just not traversed out.
    let lstat = "(call $path_filestat_get (i32.const 3) (i32.const 0) (i32.const 1024) (i32.const 7) (i32.const 512))";
    assert_eq!(run(&sb, &program(lstat, "esc_abs", "")), 0);
    let stat = lstat.replace("(i32.const 3) (i32.const 0)", "(i32.const 3) (i32.const 1)");
    assert_eq!(run(&sb, &program(&stat, "esc_abs", "")), ENOTCAPABLE);
    let rl = "(call $path_readlink (i32.const 3) (i32.const 1024) (i32.const 7) (i32.const 3000) (i32.const 512) (i32.const 600))";
    assert_eq!(run(&sb, &program(rl, "esc_rel", "")), 0);
    // Operations through an escaping directory link touch nothing outside.
    let rm = "(call $path_unlink_file (i32.const 3) (i32.const 1024) (i32.const 25))";
    assert_eq!(
        run(&sb, &program(rm, "esc_dir/outside/secret.txt", "")),
        ENOTCAPABLE
    );
    assert!(secret.exists());
    let mk = "(call $path_create_directory (i32.const 3) (i32.const 1024) (i32.const 10))";
    assert_eq!(run(&sb, &program(mk, "esc_dir/xx", "")), ENOTCAPABLE);
    assert!(!top.join("xx").exists());
    // The guest cannot plant an absolute link.
    let ln = "(call $path_symlink (i32.const 1024) (i32.const 4) (i32.const 3) (i32.const 2048) (i32.const 3))";
    assert_eq!(run(&sb, &program(ln, "/etc", "etc")), ENOTCAPABLE);
    assert!(!sb.join("etc").exists());
    // A relative link it plants that points out is refused when used.
    let ln = "(call $path_symlink (i32.const 1024) (i32.const 2) (i32.const 3) (i32.const 2048) (i32.const 2))";
    assert_eq!(run(&sb, &program(ln, "..", "up")), 0);
    assert_eq!(open(&sb, "up/outside/secret.txt", true), ENOTCAPABLE);
    let _ = std::fs::remove_dir_all(&top);
}
