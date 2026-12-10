//! A suspended generator or async frame clears its dead registers
//! (`nbvm::suspend_live`): what only a dead temporary held is collected
//! while the frame is suspended, and nothing a resumption reads is lost.
//! Driven through `kataan run` over the fixtures in `testdata/suspend/`,
//! whose `.expected` outputs were recorded from Node 22
//! (`node --expose-gc <fixture> > <fixture>.expected`).
//!
//! Every fixture runs in each execution tier (`KATAAN_JIT=0`, `eager` and
//! the default), plain and under the collector's stress settings
//! (`KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256`); the expression and
//! inlining fixtures also with `KATAAN_SUSPEND_POISON=1`, which clears to a
//! sentinel no correct code reads (a wrongly cleared register then shows).
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("suspend");
    p.push(rel);
    p
}

fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// Runs `kataan run <fixture>` with `env` set and returns its stdout,
/// asserting success.
fn run_env(rel: &str, env: &[(&str, &str)]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kataan"));
    cmd.args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kataan");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "{rel} ({env:?}) failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    stdout
}

/// The fixture's output matches Node's in every tier, plain and under the
/// collector's stress settings (and with poisoned clears when `poison`).
fn check(rel: &str, poison: bool) {
    let want = expected(rel);
    let stress = [
        ("KATAAN_GC_VERIFY", "panic"),
        ("KATAAN_GC_THRESHOLD", "256"),
    ];
    for tier in ["0", "eager", "default"] {
        let mut envs: Vec<Vec<(&str, &str)>> = vec![
            vec![("KATAAN_JIT", tier)],
            [("KATAAN_JIT", tier)].into_iter().chain(stress).collect(),
        ];
        if poison {
            envs.push(vec![("KATAAN_JIT", tier), ("KATAAN_SUSPEND_POISON", "1")]);
        }
        for env in envs {
            assert_eq!(run_env(rel, &env), want, "{rel} with {env:?}");
        }
    }
}

/// `fr.register({}, k); await …` sees its cleanup before the function
/// returns; a generator's dead temporary (a large array) is collected while
/// the generator is suspended, its live local is not; an async loop's
/// per-iteration temporaries, a value kept through `try` / `finally`, an
/// async generator's `yield` operand.
#[test]
fn dead_temporaries_of_suspended_frames_collect() {
    check("collect.js", false);
}

/// Expressions spanning `await` (operands, call arguments, `new`,
/// destructuring, assignment targets, conditionals, templates, literals,
/// class bodies, closures, `arguments` / `this` / `super`, loops, `switch`,
/// `try` / `catch` / `finally`, `for await`, spreads) keep every value read
/// after the resumption.
#[test]
fn values_live_across_await_survive() {
    check("await_exprs.js", true);
}

/// The same for `yield`: sync and async generators, `yield*`, `return()` /
/// `throw()` through `finally`, `for-of` closing, `for await` breaking.
#[test]
fn values_live_across_yield_survive() {
    check("yield_exprs.js", true);
}

/// Hot generator, async and async generator bodies whose small callees the
/// compiled tier inlines (a sub-window of registers above the body's own,
/// kept with a compiled generator's register file between resumptions):
/// what only an inlined callee's register held is collected while the frame
/// is suspended, and values computed by inlined calls survive every
/// resumption. A generator's start clears the dead temporaries of its
/// prologue (a default parameter's, a destructured parameter's) and keeps
/// what its body reads (parameters, `arguments`, `this`, captures), also on
/// the generator creation fast path.
#[test]
fn inlined_calls_and_generator_start() {
    check("inlined.js", true);
}
