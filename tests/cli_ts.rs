//! TypeScript type stripping on load (ROADMAP §4.6), through the `kataan`
//! binary over the fixtures in `testdata/ts/`. Each `X.expected` holds the
//! stdout `kataan run X` must print; for the files Node 22 can run, it was
//! recorded from `node --experimental-strip-types` (or
//! `--experimental-transform-types` for enums / namespaces / parameter
//! properties). Node is not needed to run these tests.
#![cfg(feature = "cli")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/ts")
}

/// Runs `kataan ARGS` in `cwd`: (stdout, stderr, success).
fn kataan(cwd: &Path, args: &[&str]) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

/// `kataan run REL` (relative to `testdata/ts`) must succeed and print
/// `REL.expected`.
fn check(rel: &str) {
    let path = dir().join(rel);
    let cwd = path.parent().unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let (stdout, stderr, ok) = kataan(cwd, &["run", name]);
    let expected =
        std::fs::read_to_string(dir().join(format!("{rel}.expected"))).expect("read .expected");
    assert!(ok, "{rel} failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(stdout, expected, "{rel} stdout differs (stderr: {stderr})");
}

/// The erasable syntax: annotations, interfaces, generics vs comparisons,
/// `as` / `satisfies` / `!`, overloads, `declare`, abstract classes, …
#[test]
fn erasable_syntax_matches_node() {
    check("basics.ts");
}

/// ASI around erased syntax, multi-line arrow return types, `<T>x`
/// assertions, regex vs division, comparisons that look like generics.
#[test]
fn erasure_edge_cases_match_node() {
    check("tricky.ts");
}

/// Enums, parameter properties and namespaces are rewritten in place.
#[test]
fn enums_namespaces_parameter_properties_match_node() {
    check("transform.ts");
}

/// An ES module graph of `.mts` / `.ts` files: `./x.js` names `x.ts`,
/// extensionless imports find `.ts`, type-only imports and exports vanish,
/// dynamic `import()` of a `.ts` file.
#[test]
fn esm_graph() {
    check("esm/main.mts");
}

/// CommonJS TypeScript: `import x = require()`, `export =`, `require` of
/// `.ts` / `.cts` (with and without the extension).
#[test]
fn commonjs_graph() {
    check("cjs/main.cts");
}

/// `kataan strip` prints the erased text with every line in place.
#[test]
fn strip_keeps_positions() {
    let src = std::fs::read_to_string(dir().join("basics.ts")).unwrap();
    let (stdout, stderr, ok) = kataan(&dir(), &["strip", "basics.ts"]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout.lines().count(), src.lines().count());
    for (a, b) in src.lines().zip(stdout.lines()) {
        // Erasure never moves a kept token: each output line is the source
        // line with some characters blanked.
        assert_eq!(a.chars().count(), b.chars().count(), "{a:?} vs {b:?}");
    }
    let line = stdout
        .lines()
        .find(|l| l.contains("function add("))
        .unwrap();
    assert_eq!(
        line,
        "function add(a        , b         = 2, c         )         {"
    );
}

/// A TypeScript syntax error is reported at its own line and column.
#[test]
fn ts_syntax_error_has_position() {
    let (_, stderr, ok) = kataan(&dir().join("errors"), &["run", "syntax.ts"]);
    assert!(!ok);
    assert!(stderr.contains("syntax.ts:4:6:"), "stderr: {stderr}");
    assert!(stderr.contains("(TypeScript)"), "stderr: {stderr}");
}

/// A JavaScript syntax error in the stripped text points at the source line
/// (as Node's report: the stripped line, carets under the token).
#[test]
fn js_syntax_error_keeps_line() {
    let (_, stderr, ok) = kataan(&dir().join("errors"), &["run", "jsline.ts"]);
    assert!(!ok);
    let stderr = stderr.replace("\r\n", "\n");
    assert!(
        stderr.contains(
            "jsline.ts:5\n  const missing   ;\n        ^^^^^^^\n\n\
             SyntaxError: Missing initializer in const declaration\n"
        ),
        "stderr: {stderr}"
    );
}

/// Unsupported constructs are refused with a clear message.
#[test]
fn unsupported_syntax_is_rejected() {
    let e = dir().join("errors");
    let (_, stderr, ok) = kataan(&e, &["run", "alias.ts"]);
    assert!(!ok);
    assert!(stderr.contains("aliases are not supported"), "{stderr}");
    let (_, stderr, ok) = kataan(&e, &["run", "app.tsx"]);
    assert!(!ok);
    assert!(stderr.contains(".tsx files"), "{stderr}");
    let (_, stderr, ok) = kataan(&e, &["run", "ctor.ts"]);
    assert!(!ok);
    assert!(stderr.contains("super("), "{stderr}");
}

/// `require` of a `.tsx` file and a stripping error inside a required
/// module surface as `SyntaxError`s in the requiring program.
#[test]
fn errors_in_required_modules() {
    check("errors/req.cjs");
}
