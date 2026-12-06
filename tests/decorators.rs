//! Decorators (the TC39 proposal, with decorator metadata), end to end
//! through the CLI: each fixture in `testdata/decorators/` prints what its
//! `.out` file holds — the same under the interpreter (`KATAAN_JIT=0`), the
//! default tiering, an eager JIT, and an eager JIT taking forced
//! deoptimization exits. (Node has no decorators to diff against: the
//! expected outputs follow the proposal's spec text — evaluation order,
//! application order, `addInitializer` timing, access objects, metadata.)

use std::process::Command;

const TIERS: &[&[(&str, &str)]] = &[
    &[("KATAAN_JIT", "0")],
    &[],
    &[("KATAAN_JIT", "eager")],
    &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_DEOPT_STRESS", "1")],
];

fn run(args: &[&str], envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(args)
        .envs(envs.iter().copied())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn fixture(name: &str) -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/decorators/").to_owned() + name
}

/// `file` prints `want` in every tier.
fn same_everywhere(file: &str, want: &str) {
    for envs in TIERS {
        let (got, err) = run(&["run", file], envs);
        assert_eq!(got, want, "{file} {envs:?}: stderr: {err}");
    }
}

fn check(name: &str) {
    let want = std::fs::read_to_string(fixture(&format!("{name}.out"))).expect("expected output");
    same_everywhere(&fixture(&format!("{name}.js")), &want);
}

#[test]
fn evaluation_and_application_order() {
    check("semantics");
}

#[test]
fn every_element_kind() {
    check("elements");
}

#[test]
fn decorated_classes_in_every_code_context() {
    check("contexts");
}

#[test]
fn typescript_keeps_standard_decorators() {
    same_everywhere(&fixture("typed.ts"), "call add(2, 3)\n5 x svc\n");
}

/// Inline snippets: early errors, and a decorated class in a module.
#[test]
fn early_errors_and_modules() {
    for (src, want) in [
        (
            "try { eval('class C { @d constructor() {} }'); } catch (e) { console.log(e.constructor.name); }",
            "SyntaxError\n",
        ),
        (
            "try { eval('class C { @d static {} }'); } catch (e) { console.log(e.constructor.name); }",
            "SyntaxError\n",
        ),
        (
            "try { eval('class C { @this.#x m() {} }'); } catch (e) { console.log(e.constructor.name); }",
            "SyntaxError\n",
        ),
        // `accessor` without decorators, and its computed key evaluated once.
        (
            "let n = 0; class C { accessor [(n++, 'x')] = 1; static accessor #y = 2; static y() { return C.#y; } } \
             console.log(n, new C().x, C.y());",
            "1 1 2\n",
        ),
    ] {
        for envs in TIERS {
            let (got, err) = run(&["run", "-e", src], envs);
            assert_eq!(got, want, "{src} {envs:?}: stderr: {err}");
        }
    }
}
