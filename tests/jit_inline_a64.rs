//! Calls a hot caller's compiled body inlines (`jit::inline`; on aarch64
//! `jit::a64_inline`), driven through `kataan run` over the fixtures in
//! `testdata/inline_a64/`. Each fixture's output is compared with
//! `<fixture>.expected`, recorded from Node 22 (`node <fixture>`): callees
//! that throw (the error's stack naming the inlined frame as Node does),
//! that are redefined mid-loop, polymorphic receivers, recursion, callees
//! using `arguments` and the legacy `f.caller` / `f.arguments`, callees
//! whose ops allocate (and collect), getters and setters, `new` with
//! `new.target`, closures and their captured variables, assumptions that
//! stop holding in the middle of an inlined body, generators and async
//! functions as callers, callees from another realm, calls inlined two
//! and three levels deep, the objects compiled code allocates and grows
//! inline (`objects.cjs`, `literals.cjs`), `new` of derived classes and
//! their `super(…)` (`derived.cjs`), proper tail calls (`tailcalls.cjs`; and
//! `ptc.cjs`, deep enough to overflow any stack that keeps their frames,
//! recorded from the interpreter: Node has no proper tail calls),
//! accessors a receiver owns (`ownacc.cjs`), calls with spread
//! arguments (`spread.cjs`), calls of a computed key's method, which a
//! body not inlining them makes by the native call sequence
//! (`callkey.cjs`), and literal definitions (object literals' members,
//! class fields) and adds past the near spill, which compiled code makes
//! inline (`defines.cjs`), conditions on values of every kind, which it
//! tests inline (`truthy.cjs`), and built-in functions' own properties and
//! `f.call(…)` calls, which it makes with no helper (`fncall.cjs`), and
//! calls whose callee a site's identity memos remember (`callmemo.cjs`),
//! inlined calls on receivers made afresh each iteration (`layouts.cjs`),
//! and loops recompiled once their cold call sites settle
//! (`recompile.cjs`), and property sites compiled in with the layouts
//! they settled on while interpreted, with the receiver-cache ways that
//! prove them (`baked.cjs`), pointer-chasing loops, which compiled code
//! steps along while the next object has that layout (`chase.cjs`), calls
//! inlined bodies make by the native call sequence, recursive functions
//! inlined into themselves (`inlcalls.cjs`), polymorphic method sites
//! whose ways remember their classes' methods (`polymemo.cjs`), a
//! constructor's run of writes to its fresh `this`, made at once
//! (`runs.cjs`), writes of values of every kind through sites compiled in
//! with a layout (`stores.cjs`), ways of such a layout kept across adds to
//! other objects (`addways.cjs`), captured variables through their binding
//! cells (`cells.cjs`) and methods read before their arguments
//! (`methods.cjs`). Every fixture runs interpreted
//! (`KATAAN_JIT=0`), with the default tiering, and with every function
//! compiled on its first call (`KATAAN_JIT=eager`), which must all print
//! Node's output.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

/// The fixture `name` (in `testdata/inline_a64/`).
fn fixture(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("inline_a64");
    p.push(name);
    p
}

/// Runs `kataan run <fixture>` with `KATAAN_JIT=<jit>` and the extra
/// environment `env`: (stdout, stderr, exit code).
fn run(name: &str, jit: &str, env: &[(&str, &str)]) -> (String, String, Option<i32>) {
    let path = fixture(name);
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("run")
        .arg(path.to_str().expect("utf-8 path"))
        .env("KATAAN_JIT", jit)
        .envs(env.iter().copied())
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
        out.status.code(),
    )
}

/// The fixture's output matches Node's, interpreted and compiled alike.
fn check(name: &str) {
    let want = std::fs::read_to_string(fixture(&format!("{name}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n");
    for jit in ["0", "1", "eager"] {
        let (stdout, stderr, code) = run(name, jit, &[]);
        assert_eq!(code, Some(0), "{name} (KATAAN_JIT={jit}) failed: {stderr}");
        assert_eq!(stdout, want, "{name} (KATAAN_JIT={jit})\nstderr: {stderr}");
    }
}

#[test]
fn throwing_callees_match_node() {
    check("throws.cjs");
}

#[test]
fn redefined_callees_match_node() {
    check("redefine.cjs");
}

#[test]
fn polymorphic_sites_match_node() {
    check("poly.cjs");
}

#[test]
fn recursion_matches_node() {
    check("recursion.cjs");
}

#[test]
fn arguments_and_legacy_reads_match_node() {
    check("arguments.cjs");
}

#[test]
fn allocating_callees_match_node() {
    check("gc.cjs");
}

#[test]
fn accessors_match_node() {
    check("getters.cjs");
}

#[test]
fn constructors_match_node() {
    check("newtarget.cjs");
}

#[test]
fn closures_match_node() {
    check("closures.cjs");
}

#[test]
fn broken_assumptions_match_node() {
    check("deopt.cjs");
}

#[test]
fn generator_and_async_callers_match_node() {
    check("callers.cjs");
}

#[test]
fn foreign_realm_callees_match_node() {
    check("realm.cjs");
}

#[test]
fn nested_inlining_matches_node() {
    check("nested.cjs");
}

#[test]
fn inline_objects_match_node() {
    check("objects.cjs");
}

#[test]
fn inline_literals_match_node() {
    check("literals.cjs");
}

#[test]
fn derived_constructors_match_node() {
    check("derived.cjs");
}

#[test]
fn tail_calls_match_node() {
    check("tailcalls.cjs");
}

/// Proper tail calls run in bounded space in every mode (`ptc.cjs`, whose
/// expected output is the interpreter's: each value in closed form).
#[test]
fn deep_tail_calls_do_not_overflow() {
    check("ptc.cjs");
}

#[test]
fn own_accessors_match_node() {
    check("ownacc.cjs");
}

#[test]
fn spread_calls_match_node() {
    check("spread.cjs");
}

#[test]
fn computed_key_calls_match_node() {
    check("callkey.cjs");
}

#[test]
fn literal_definitions_and_far_adds_match_node() {
    check("defines.cjs");
}

#[test]
fn truthiness_tests_match_node() {
    check("truthy.cjs");
}

#[test]
fn builtin_reads_and_fn_calls_match_node() {
    check("fncall.cjs");
}

#[test]
fn call_memos_match_node() {
    check("callmemo.cjs");
}

#[test]
fn fresh_receivers_match_node() {
    check("layouts.cjs");
}

#[test]
fn recompiled_loops_match_node() {
    check("recompile.cjs");
}

#[test]
fn compiled_in_layouts_match_node() {
    check("baked.cjs");
}

#[test]
fn pointer_chasing_loops_match_node() {
    check("chase.cjs");
}

#[test]
fn calls_from_inlined_bodies_match_node() {
    check("inlcalls.cjs");
}

#[test]
fn polymorphic_memos_match_node() {
    check("polymemo.cjs");
}

#[test]
fn fresh_add_runs_match_node() {
    check("runs.cjs");
}

/// Writes of values of every kind through sites compiled in with a layout,
/// on receivers a way holds and on walked ones (`stores.cjs`).
#[test]
fn compiled_in_stores_match_node() {
    check("stores.cjs");
}

/// Ways of a compiled-in layout kept across adds to other objects
/// (`addways.cjs`).
#[test]
fn ways_across_adds_match_node() {
    check("addways.cjs");
}

/// Captured variables through their binding cells' ways (`cells.cjs`).
#[test]
fn binding_cells_match_node() {
    check("cells.cjs");
}

/// Methods read before their arguments, whose reads keep proofs
/// (`methods.cjs`).
#[test]
fn method_reads_match_node() {
    check("methods.cjs");
}

/// A recursive function compiled before its calls of itself had a callee
/// is recompiled at its native-call entry's poll, inlining itself (one
/// level: the inlined copy's own calls are native calls).
#[test]
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn recursive_functions_inline_themselves() {
    let (_, stderr, code) = run("inlcalls.cjs", "1", &[("KATAAN_JIT_LOG", "1")]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.lines().any(|l| l.contains(" fib (")
            && l.contains("recompiled (generation")
            && l.contains("2 calls inlined")),
        "fib was not recompiled to inline itself\n{stderr}"
    );
}

/// A loop whose call sites had no callee when its body was compiled (the
/// later loops of `recompile.cjs`'s top level and of its `long`) is
/// recompiled to inline them once they settle.
#[test]
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn cold_call_sites_are_recompiled() {
    let (_, stderr, code) = run("recompile.cjs", "1", &[("KATAAN_JIT_LOG", "1")]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stderr.lines().any(|l| l.contains(" long (")
            && l.contains("recompiled (generation")
            && !l.contains(" 0 calls inlined")),
        "long was not recompiled to inline its calls\n{stderr}"
    );
}

/// The hot callers of the fixtures do inline their calls (the compile log
/// says how many each body inlined): a regression that stopped inlining
/// would still print Node's output.
#[test]
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn hot_callers_inline() {
    for (name, callers) in [
        ("throws.cjs", &["catchInLoop", "valueCall"][..]),
        ("poly.cjs", &["run", "vals"][..]),
        ("closures.cjs", &["run2", "run3"][..]),
        ("callers.cjs", &["gen", "af"][..]),
        ("getters.cjs", &["rd", "wr"][..]),
        ("closures.cjs", &["run6"][..]),
        ("newtarget.cjs", &["run", "protos"][..]),
        ("nested.cjs", &["vecs", "run", "outer"][..]),
        ("objects.cjs", &["pairs", "getters", "lists"][..]),
        ("literals.cjs", &["kinds"][..]),
        ("derived.cjs", &["levels", "fields", "lists"][..]),
        ("ownacc.cjs", &["literal", "defined"][..]),
        ("spread.cjs", &["plain", "lengths"][..]),
    ] {
        let (_, stderr, code) = run(name, "1", &[("KATAAN_JIT_LOG", "1")]);
        assert_eq!(code, Some(0), "{name}: {stderr}");
        for c in callers {
            assert!(
                stderr
                    .lines()
                    .any(|l| l.contains(&format!(" {c} (")) && l.contains("calls inlined")),
                "{name}: {c} inlined nothing\n{stderr}"
            );
        }
    }
}
