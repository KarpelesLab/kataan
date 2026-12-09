//! `util.inspect` / `util.format` / `console.log` fidelity (ROADMAP §4.3 /
//! §4.5): every fixture in `testdata/node/inspect/` runs under
//! `kataan run`, and its stdout must equal the `.expected` file recorded
//! from Node 22 byte for byte (`node` is not needed to run the tests).
//! The fixtures print only deterministic values — errors carry explicit
//! stacks, no timestamps or paths.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

fn dir() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.push("inspect");
    p
}

/// Runs the fixture `name` and compares its stdout with `name.expected`.
fn check(name: &str) {
    let path = dir().join(name);
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("run")
        .arg(&path)
        .current_dir(std::env::temp_dir())
        .env_remove("FORCE_COLOR")
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{name} failed:\n{stderr}");
    let expected = std::fs::read_to_string(dir().join(format!("{name}.expected")))
        .expect("expected file")
        .replace("\r\n", "\n");
    if stdout != expected {
        let (mut first, mut a, mut b) = (0, "", "");
        for (i, (x, y)) in stdout.lines().zip(expected.lines()).enumerate() {
            if x != y {
                (first, a, b) = (i + 1, x, y);
                break;
            }
        }
        panic!(
            "{name}: output differs from Node's (first difference at line {first}):\n  kataan: {a:?}\n  node:   {b:?}\n--- full kataan output ---\n{stdout}"
        );
    }
}

/// Every fixture in the directory has a test below (so a new fixture is not
/// silently skipped).
#[test]
fn every_fixture_is_listed() {
    let mut found: Vec<String> = std::fs::read_dir(dir())
        .expect("fixture dir")
        .filter_map(|e| {
            let n = e.ok()?.file_name().into_string().ok()?;
            (n.ends_with(".js") || n.ends_with(".mjs")).then_some(n)
        })
        .collect();
    found.sort();
    let mut listed: Vec<String> = FIXTURES.iter().map(ToString::to_string).collect();
    listed.sort();
    assert_eq!(found, listed);
}

const FIXTURES: &[&str] = &[
    "arrays.js",
    "binary.js",
    "circular.js",
    "classes.js",
    "collections.js",
    "colors.js",
    "errors.js",
    "errors_gen.js",
    "format.js",
    "misc.js",
    "native.js",
    "native_kinds.js",
    "native_hidden.js",
    "native_more.js",
    "objects.js",
    "primitives.js",
    "strings.js",
    "web.js",
];

#[test]
fn arrays() {
    check("arrays.js");
}
#[test]
fn binary() {
    check("binary.js");
}
#[test]
fn circular() {
    check("circular.js");
}
#[test]
fn classes() {
    check("classes.js");
}
#[test]
fn collections() {
    check("collections.js");
}
#[test]
fn colors() {
    check("colors.js");
}
#[test]
fn errors() {
    check("errors.js");
}
/// Errors the native path formats (generated shapes under several option
/// sets) and the ones whose reads could run code, left to the JS formatter.
#[test]
fn errors_gen() {
    check("errors_gen.js");
}
#[test]
fn format() {
    check("format.js");
}
#[test]
fn misc() {
    check("misc.js");
}
/// Plain objects / arrays / primitives (formatted natively) under many
/// options, and the values around them left to the JS formatter.
#[test]
fn native() {
    check("native.js");
}
/// Maps, Sets, class instances, typed arrays, Buffers, Dates, wrappers,
/// symbol keys, accessors, holes and cycles (formatted natively) under many
/// options, and the values around them left to the JS formatter.
#[test]
fn native_kinds() {
    check("native_kinds.js");
}
/// Functions, classes, promises, proxies and the options `colors`,
/// `sorted`, `showHidden`, `compact`, `breakLength`, `getters`,
/// `numericSeparator`, `maxStringLength` and `showProxy`, which the native
/// path formats too.
#[test]
fn native_more() {
    check("native_more.js");
}
/// `showHidden` on functions (a sloppy one's `arguments` / `caller`, an
/// async or generator function's prototype properties), class instances
/// (their prototypes' properties), errors and typed arrays; WeakMaps and
/// WeakSets, iterators, RegExps, ArrayBuffers and DataViews.
#[test]
fn native_hidden() {
    check("native_hidden.js");
}
#[test]
fn objects() {
    check("objects.js");
}
#[test]
fn primitives() {
    check("primitives.js");
}
#[test]
fn strings() {
    check("strings.js");
}
#[test]
fn web() {
    check("web.js");
}
