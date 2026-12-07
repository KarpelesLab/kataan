//! The host runtime's own nested runs collect garbage: a deferred group's
//! preludes (`super::lazy`), a lazily loaded `node:` module and its factory
//! (`super::nodelib`), and scripts the host runs from inside a call
//! (`super::cjs::run_source`, `super::support::run_prelude`) — while every
//! value the calls below them hold survives. Also run under
//! `KATAAN_GC_THRESHOLD=256 KATAAN_GC_VERIFY=panic`.

use crate::nanbox::NanBox;
use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::format;
use alloc::string::String;

/// A loop allocating 400k short-lived objects (20k under
/// `KATAAN_GC_VERIFY`, which keeps every swept one and checks no bound).
fn churn() -> String {
    let n = if verifying() { 20_000 } else { 400_000 };
    format!("for (var _i = 0; _i < {n}; _i++) {{ var _t = {{ k: _i }}; }}")
}

/// Whether `KATAAN_GC_VERIFY` is on (swept objects are kept: nothing
/// shrinks).
fn verifying() -> bool {
    std::env::var_os("KATAAN_GC_VERIFY").is_some()
}

fn run_on(interp: &mut Interp, src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let program: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
    match interp.run(program) {
        Ok(v) => interp.display(v),
        Err(e) => {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            panic!("{}: {}", t.name, t.message)
        }
    }
}

/// The CLI's host runtime: everything deferred that can be (`lazy::install`),
/// the CommonJS loader and its `node:` registry installed unless
/// `defer_process`; plus `gcCycles()`, the number of collections run so far
/// (a host function: calling it collects nothing).
fn cli_interp(defer_process: bool) -> Interp {
    let mut interp = Interp::new();
    let _ = super::lazy::install(&mut interp, defer_process);
    if !defer_process {
        let _ = super::cjs::install(&mut interp);
    }
    let f = interp.register_fn("gcCycles", 0, |cx, _this, _args| {
        Ok(NanBox::number(f64::from(
            cx.interp_mut().realm().gc_cycle_count(),
        )))
    });
    interp.with_ctx(|cx| {
        let g = cx.global();
        cx.set_property(g, "gcCycles", f).expect("define gcCycles");
    });
    interp
}

/// Every lazily loaded `node:` module (its script run and its factory's
/// call) loads from a function, `require`'s path, with a threshold pinned
/// far below what a load allocates; the caller's values, the loaded
/// modules and the registry survive. The loads collect: between the two
/// `gcCycles()` probes nothing but the load runs a loop (the only VM
/// safepoints), so the collections counted there ran inside it — through
/// its rooted run, the factory's rooted call and the modules it loads in
/// turn. (Before, a load never collected: 0 for each.)
#[test]
fn a_lazy_node_module_load_collects() {
    for (name, ..) in super::nodelib::LAZY {
        if !super::nodelib::lazy_built(name) {
            continue;
        }
        let mut interp = cli_interp(false);
        run_on(
            &mut interp,
            "var cjs = globalThis[Symbol.for('kataan.cjs')];
             function load(n) {
               var keep = { v: 42, deep: [{ s: n }] };
               var c0 = gcCycles();
               var m = cjs.builtin(n);
               var c1 = gcCycles();
               return [keep.v, keep.deep[0].s, m === cjs.builtin(n),
                       typeof m === 'object' || typeof m === 'function', c1 - c0].join();
             }
             0",
        );
        interp.realm_mut().pin_gc_threshold(64);
        let got = run_on(&mut interp, &format!("load({name:?})"));
        let (head, ran) = got.rsplit_once(',').expect("result");
        assert_eq!(head, format!("42,{name},true,true"), "node:{name}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "node:{name}");
        let ran: u32 = ran.parse().expect("count");
        assert!(ran > 0, "node:{name}: no collection while it loaded");
        // (Its exports work after the collections.)
        let keys = run_on(
            &mut interp,
            &format!("Object.keys(cjs.builtin({name:?})).length > 0"),
        );
        assert_eq!(keys, "true", "node:{name}");
    }
}

/// The deferred groups install from inside host calls — a global's trigger
/// getter or setter, `process`'s proxy traps — and their preludes collect
/// when that call is reached from a VM call or member access with nothing
/// unrooted between (a bare global read, `crypto`, is a host crossing of
/// another kind: it installs without collecting). What the calls below hold
/// survives: the caller's locals, the trap's target and arguments (the
/// proxy is off `process`'s chain by then), a setter's value. `touch`
/// triggers the install; `check` uses what it installed afterwards;
/// `collects` is whether collections ran inside the install (`None`: its
/// preludes run no loop, so they reach no safepoint either way — the
/// `AbortController` one, the `process` group's modules).
#[test]
fn deferred_group_installs_collect_and_keep_what_their_callers_hold() {
    for (i, (touch, check, want, collects)) in [
        (
            "globalThis.crypto",
            "typeof r.getRandomValues",
            "function",
            Some(true),
        ),
        ("crypto", "typeof r.subtle.digest", "function", Some(false)),
        (
            "globalThis.Response",
            "typeof new r('x').text",
            "function",
            Some(true),
        ),
        (
            "globalThis.ReadableStream",
            "typeof new r().getReader",
            "function",
            Some(true),
        ),
        (
            "globalThis.DOMException",
            "new r('m', 'AbortError').name",
            "AbortError",
            Some(true),
        ),
        (
            "globalThis.AbortController",
            "typeof new r().signal",
            "object",
            None,
        ),
        (
            "globalThis.MessageChannel",
            "typeof new r().port1",
            "object",
            None,
        ),
        ("process.on", "typeof r", "function", None),
        ("'exitCode' in process", "r", "true", None),
        ("(process.exitCode = 0)", "process.exitCode", "0", None),
        (
            "(globalThis.fetch = 7)",
            "globalThis.fetch",
            "7",
            Some(true),
        ),
    ]
    .iter()
    .enumerate()
    {
        let mut interp = cli_interp(true);
        run_on(
            &mut interp,
            &format!(
                "function f() {{
                   var keep = {{ v: 42, deep: [{{ s: 'k' }}] }};
                   var c0 = gcCycles();
                   var r = {touch};
                   var c1 = gcCycles();
                   return [keep.v, keep.deep[0].s, {check}, c1 - c0].join();
                 }}
                 0"
            ),
        );
        interp.realm_mut().pin_gc_threshold(64);
        let got = run_on(&mut interp, "f()");
        let (head, ran) = got.rsplit_once(',').expect("result");
        assert_eq!(head, format!("42,k,{want}"), "case {i}: {touch}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "case {i}: {touch}");
        let ran: u32 = ran.parse().expect("count");
        if let Some(c) = collects {
            assert_eq!(ran > 0, *c, "case {i}: {touch}: {ran} collections");
        }
    }
}

/// A heavy script the host runs from inside a call — through
/// `cjs::run_source` (the bundled modules' path) or `support::run_prelude`
/// (the preludes') — collects its own garbage, its caller's frame intact;
/// the never-collecting prelude path (`run_prelude_unrooted`) is the
/// contrast.
#[test]
fn a_heavy_nested_host_run_stays_bounded() {
    for how in ["source", "prelude", "unrooted"] {
        let mut interp = cli_interp(true);
        let f = interp.register_fn("nestedHost", 1, move |cx, _this, args| {
            let src = args.first().copied().unwrap_or(NanBox::undefined());
            let src = cx.to_string(src)?;
            let interp = cx.interp_mut();
            Ok(match how {
                "source" => match super::cjs::run_source(interp, &src, &[]) {
                    Ok(v) => v,
                    Err(e) => return Err(interp.exec_error_value(e)),
                },
                "prelude" => super::support::run_prelude(interp, "test", &src, &[]),
                _ => super::support::run_prelude_unrooted(interp, "test", &src),
            })
        });
        interp.with_ctx(|cx| {
            let g = cx.global();
            cx.set_property(g, "nestedHost", f).expect("define");
        });
        let out = run_on(
            &mut interp,
            &format!(
                "var CHURN = {:?};
                 function load(tag) {{
                   var keep = {{ v: 42, deep: [{{ s: tag }}] }};
                   var r = nestedHost(CHURN);
                   return [r, keep.v, keep.deep[0].s].join();
                 }}
                 load('a') + ';' + load('b')",
                format!("{} 'ran'", churn())
            ),
        );
        let peak = interp.realm().heap_high_water();
        assert_eq!(out, "ran,42,a;ran,42,b", "{how}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "{how}");
        if verifying() {
            continue;
        }
        if how == "unrooted" {
            assert!(peak > 400_000, "{how}: {peak} objects at once");
        } else {
            assert!(peak < 200_000, "{how}: {peak} objects at once");
        }
    }
}
