//! The smaller Node builtins (ROADMAP §4.5): `node:v8`'s serializer,
//! `node:tty`, `node:punycode`, `node:stream/consumers`, `node:stream/web`,
//! `node:console`, `node:constants`, the `sys` / `util/types` /
//! `path/posix` / `path/win32` aliases and `module.builtinModules`, driven
//! through `kataan run` over the fixtures in `testdata/node/builtins/`.
//!
//! The `.expected` outputs were recorded from Node 22.13 with stdout piped
//! (`node <fixture> | cat > <fixture>.expected`: `tty.WriteStream` refuses a
//! regular file, and the tests pipe it), so the tests do not need `node`.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("builtins");
    p.extend(rel.split('/'));
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` with piped stdio (no terminal) and returns
/// (stdout, stderr), asserting success.
fn run_full(rel: &str) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
    assert!(
        out.status.success(),
        "{rel} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    (stdout, stderr)
}

fn run(rel: &str) -> String {
    run_full(rel).0
}

/// The aliases and subpaths are the very objects of their modules;
/// `builtinModules` lists them (and not `test`); `util.types` has Node's
/// keys; `Console` writes to its own streams; `node:constants` merges the
/// `os` / `fs` / `crypto` constants. `sys` warns DEP0025 once.
#[test]
fn aliases_console_and_constants() {
    let (stdout, stderr) = run_full("aliases.js");
    assert_eq!(stdout, expected("aliases.js"));
    assert_eq!(
        stderr
            .matches("[DEP0025] DeprecationWarning: sys is deprecated. Use util instead.")
            .count(),
        1,
        "{stderr}"
    );
}

/// `node:v8`: the bytes `serialize` writes are Node's, Node's bytes
/// deserialize (objects, cycles, maps, sets, errors, views as host objects,
/// a plain serializer's views, a version-13 view), the raw read / write
/// API, transfers, host-object hooks, and the rest of the module's shape.
#[test]
fn v8_serializer_wire_format() {
    assert_eq!(run("v8.js"), expected("v8.js"));
}

/// `node:punycode`: RFC 3492's samples, IDNA mapping, errors; DEP0040 on
/// stderr once.
#[test]
fn punycode() {
    let (stdout, stderr) = run_full("punycode.js");
    assert_eq!(stdout, expected("punycode.js"));
    assert_eq!(
        stderr
            .matches("[DEP0040] DeprecationWarning: The `punycode` module is deprecated. Please use a userland alternative instead.")
            .count(),
        1,
        "{stderr}"
    );
}

/// `node:stream/consumers` over Node streams, web streams and iterables
/// (a UTF-8 character split across chunks included).
#[test]
fn stream_consumers() {
    assert_eq!(run("consumers.js"), expected("consumers.js"));
}

/// `node:tty` with no terminal: `isatty`, the classes' shape, the color
/// depth rules, the cursor escape sequences; `process.stdout` is no
/// `tty.WriteStream` on a pipe.
#[test]
fn tty_without_a_terminal() {
    assert_eq!(run("tty.js"), expected("tty.js"));
}

/// `getColorDepth` from the terminal type, which Windows does not consult.
#[cfg(not(windows))]
#[test]
fn tty_color_depth_from_the_environment() {
    assert_eq!(run("tty-colors.js"), expected("tty-colors.js"));
}

/// Named and default imports of the new builtins from an ES module.
#[test]
fn builtins_from_esm() {
    assert_eq!(run("esm.mjs"), expected("esm.mjs"));
}

/// `os.constants` and `node:constants`' key set, number for number with
/// Node on Linux.
#[cfg(target_os = "linux")]
#[test]
fn os_constants_on_linux() {
    assert_eq!(run("os-constants.js"), expected("os-constants.js"));
}

/// `fs.constants`' extra `O_*` flags (`O_DIRECTORY`, `O_NOFOLLOW`,
/// `O_SYNC`, …) with Linux x86-64's numbers, honored by `open` / `openSync`
/// / `fs.promises.open` / the streams.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn fs_extra_open_flags() {
    assert_eq!(run("fs-oflags.js"), expected("fs-oflags.js"));
}
