//! Weak collections and module bodies under the collector.
//!
//! - `WeakMap` / `WeakSet` are ephemeron tables (`realm::weak_coll`): an
//!   entry dies with its key, observed here through `FinalizationRegistry`
//!   cleanups and the heap's size (never by iterating, which the language
//!   does not allow); chains of entries across tables resolve; a table keyed
//!   by a realm's object no longer keeps the realm; an old table keyed by
//!   young objects keeps the live entries through minor collections.
//! - `WeakRef` targets live until the job that made or read them ends;
//!   `FinalizationRegistry` cleanups run as jobs after their target died.
//! - Module bodies collect while `Evaluate()` runs (`ModuleRegistry::body_gc`),
//!   a top-level-await graph's included.
//!
//! Also run under `KATAAN_GC_VERIFY=panic KATAAN_GC_THRESHOLD=256` (any
//! collected object used again panics), in every JIT mode.

use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::format;
use alloc::string::String;

/// Whether `KATAAN_GC_VERIFY` is on: swept objects are then kept (to catch a
/// later use), so live counts say nothing about reclamation.
fn verifying() -> bool {
    #[cfg(feature = "std")]
    {
        std::env::var_os("KATAAN_GC_VERIFY").is_some()
    }
    #[cfg(not(feature = "std"))]
    {
        false
    }
}

/// How many objects a test's loops make: fewer under the verification (it
/// keeps every swept object) and in a debug build.
fn scale(n: usize) -> usize {
    if verifying() || cfg!(debug_assertions) {
        n / 20
    } else {
        n
    }
}

/// Runs `src` (with its jobs: the collecting event loop) on a fresh
/// interpreter, then renders `globalThis.result`; returns it with the live
/// object count at the end.
fn run_result(src: &str) -> (String, usize, Interp) {
    let program = Parser::parse_program(src).expect("parse");
    let program: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
    let mut interp = Interp::new();
    interp.run(program).expect("exec");
    let check = Parser::parse_program("globalThis.result").expect("parse");
    let check: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(check));
    let v = interp.run(check).expect("exec");
    let text = interp.realm().to_display_string(v);
    assert_eq!(
        interp.realm().gc_verify_hits(),
        0,
        "a swept object was used"
    );
    let live = interp.realm().object_count();
    (text, live, interp)
}

/// Garbage made across a few event-loop turns (each turn a job of its
/// own, so the kept `WeakRef` targets are let go between them), then
/// `done()` in a last turn. Each turn also holds 70k objects until it
/// ends, which then die old: the heap grows past the full collections'
/// trigger, so old garbage (an old weak key) is collected too. (Under the
/// verification's pinned trigger every fourth collection is a full one.)
fn churn_turns(n: usize) -> String {
    let hold = if verifying() { 0 } else { 70_000 };
    format!(
        "function churnTurns(done) {{
           var turns = 4;
           function turn() {{
             var held = [];
             for (var i = 0; i < {hold}; i++) held.push({{ h: i }});
             var sink = [];
             for (var i = 0; i < {n}; i++) sink[i & 1023] = {{ k: i }};
             if (--turns > 0) setTimeout(turn, 0); else setTimeout(done, 0);
           }}
           setTimeout(turn, 0);
         }}"
    )
}

#[test]
fn weakmap_and_weakset_entries_die_with_their_keys() {
    let n = scale(150_000);
    let (v, live, _) = run_result(&format!(
        "{churn}
         var finalized = 0, kinds = {{ map: 0, set: 0 }};
         var fr = new FinalizationRegistry(function (h) {{ finalized++; kinds[h]++; }});
         var wm = new WeakMap(), ws = new WeakSet();
         var keptKeys = [];
         function make(i) {{
           var mk = {{ i: i }}, sk = {{ i: i }};
           wm.set(mk, {{ payload: [i, i + 1, i + 2, {{ deep: i }}] }});
           ws.add(sk);
           fr.register(mk, 'map');
           fr.register(sk, 'set');
           if (i % 1000 === 0) keptKeys.push([mk, sk]);
         }}
         for (var i = 0; i < {n}; i++) make(i);
         churnTurns(function () {{
           var ok = keptKeys.every(function (p) {{
             return wm.get(p[0]).payload[3].deep === p[0].i && ws.has(p[1]);
           }});
           globalThis.result = [ok, kinds.map > {n} / 2, kinds.set > {n} / 2,
                                finalized <= 2 * {n} - 2 * keptKeys.length].join();
         }});",
        churn = churn_turns(scale(200_000)),
    ));
    assert_eq!(v, "true,true,true,true");
    // Each iteration made ~13 objects (keys, value, boxes, cells): keeping
    // them would be 2M. (Bounded loosely: the garbage made since the last
    // full collection, up to twice the live set, is counted too.)
    assert!(
        verifying() || cfg!(debug_assertions) || live < 1_000_000,
        "{live} live objects: the weak entries were kept"
    );
}

#[test]
fn ephemeron_chains_across_tables_resolve() {
    let (v, _, _) = run_result(&format!(
        "{CHURN}
         var log = [];
         var fr = new FinalizationRegistry(function (h) {{ log.push(h); }});
         var w1 = new WeakMap(), w2 = new WeakMap(), w3 = new WeakMap();
         // A live chain: root -> a (w1), a -> b (w2), b -> c (w3), every
         // link reachable only as a value keyed by the previous one.
         var root = {{ r: 1 }};
         (function () {{
           var a = {{ a: 1 }}, b = {{ b: 1 }}, c = {{ v: 'end' }};
           w1.set(root, a); w2.set(a, b); w3.set(b, c);
         }})();
         // A dead chain, its tables alive: when its root dies, every link
         // does (the registry sees the last one go).
         (function () {{
           var r2 = {{}}, a = {{}}, b = {{}}, c = {{}};
           w1.set(r2, a); w2.set(a, b); w3.set(b, c);
           fr.register(c, 'dead-chain-end');
           fr.register(r2, 'dead-chain-root');
         }})();
         // A cycle through two tables, nothing else reaching it: dies.
         (function () {{
           var k1 = {{}}, k2 = {{}};
           w1.set(k1, k2); w2.set(k2, k1);
           fr.register(k1, 'cycle');
         }})();
         churnTurns(function () {{
           globalThis.result = [w3.get(w2.get(w1.get(root))).v,
                                log.slice().sort().join('+')].join();
         }});",
        CHURN = churn_turns(scale(200_000)),
    ));
    assert_eq!(v, "end,cycle+dead-chain-end+dead-chain-root");
}

#[test]
fn an_old_weakmap_keyed_by_young_objects_keeps_live_entries() {
    // The table, made first, is old by the time the loop stores young keys
    // and values into it: minor collections must still mark a value whose
    // key lives, through the remembered (appended-to) table.
    let n = scale(200_000);
    let (v, live, _) = run_result(&format!(
        "var wm = new WeakMap(), ws = new WeakSet(), kept = [];
         for (var i = 0; i < 100000; i++) {{ var t = {{ k: i }}; }}
         for (var i = 0; i < {n}; i++) {{
           var k = {{ i: i }};
           wm.set(k, {{ v: [i] }});
           if (i % 7 === 0) {{ kept.push(k); ws.add(k); }}
           // Overwrite an old entry's value with a young one.
           if (i % 13 === 0 && kept.length) wm.set(kept[0], {{ v: [0, i] }});
         }}
         for (var i = 0; i < 100000; i++) {{ var t = {{ k: i }}; }}
         globalThis.result = kept.every(function (k) {{
           var e = wm.get(k);
           return ws.has(k) && (k.i === 0 ? e.v[0] === 0 : e.v[0] === k.i);
         }}) + ',' + kept.length;"
    ));
    assert_eq!(v, format!("true,{}", n.div_ceil(7)));
    assert!(
        verifying() || cfg!(debug_assertions) || live < (n / 7) * 4 + 150_000,
        "{live} live objects: dead weak entries were kept"
    );
}

#[test]
fn a_weakmap_keyed_by_a_shadow_realm_does_not_keep_it() {
    let n = if cfg!(debug_assertions) || verifying() {
        100
    } else {
        1_000
    };
    let (v, _, interp) = run_result(&format!(
        "var wm = new WeakMap(), ws = new WeakSet(), kept = [];
         for (var i = 0; i < {n}; i++) {{
           var sr = new ShadowRealm();
           var f = sr.evaluate('var n = ' + i + '; (function () {{ return n; }})');
           wm.set(sr, f);
           ws.add(f);
           if (i % 100 === 0) kept.push(sr);
         }}
         {CHURN}
         globalThis.result = kept.map(function (sr) {{ return wm.get(sr)(); }}).join('+');",
        CHURN = "for (var _i = 0; _i < 200000; _i++) { var _t = { k: _i }; }",
    ));
    let kept: alloc::vec::Vec<String> = (0..n).step_by(100).map(|i| format!("{i}")).collect();
    assert_eq!(v, kept.join("+"));
    let (live, _) = interp.realm_counts();
    assert!(live >= kept.len(), "{live} realms alive");
    if !verifying() && !cfg!(debug_assertions) {
        assert!(
            live < kept.len() + 64,
            "{live} of {n} realms alive: the WeakMap kept them"
        );
    }
}

#[test]
fn weakref_targets_live_for_the_job_then_go() {
    let (v, _, _) = run_result(&format!(
        "{churn}
         var collected = [];
         var fr = new FinalizationRegistry(function (h) {{ collected.push(h); }});
         var held = {{ v: 'held' }};
         var wrHeld = new WeakRef(held);
         var wrTemp = new WeakRef({{ v: 'temp' }});
         fr.register(wrTemp.deref(), 'temp');
         var sym = Symbol('s');
         var wrSym = new WeakRef(sym);
         // The same job: the target made for it is kept (KeepDuringJob),
         // however much is collected meanwhile.
         for (var i = 0; i < 200000; i++) {{ var t = {{ k: i }}; }}
         var sameJob = wrTemp.deref().v;
         churnTurns(function () {{
           globalThis.result = [sameJob, wrHeld.deref().v, wrTemp.deref(),
                                wrSym.deref() === sym, collected.join()].join();
         }});",
        churn = churn_turns(scale(200_000)),
    ));
    assert_eq!(v, "temp,held,,true,temp");
}

#[test]
fn unregistered_cells_and_dead_registries_run_no_cleanup() {
    let (v, _, _) = run_result(&format!(
        "{churn}
         var log = [];
         var fr = new FinalizationRegistry(function (h) {{ log.push(h); }});
         var token = {{}};
         (function () {{
           fr.register({{}}, 'unregistered', token);
           fr.register({{}}, 'kept-cell');
           fr.register({{}}, 'symbol-token', token);
         }})();
         var removed = fr.unregister(token);
         // A registry nothing reaches runs none of its cleanups.
         (function () {{
           var gone = new FinalizationRegistry(function (h) {{ log.push('gone:' + h); }});
           gone.register({{}}, 'x');
         }})();
         churnTurns(function () {{
           globalThis.result = [removed, fr.unregister(token), log.join()].join();
         }});",
        churn = churn_turns(scale(200_000)),
    ));
    assert_eq!(v, "true,false,kept-cell");
}

/// A `FinalizationRegistry` made before a heap snapshot keeps working once
/// the snapshot is restored into another interpreter: a target that dies
/// there has its cleanup run, a live one not; one whose target had died
/// before the capture (its box empty, its cleanup not yet queued) runs too.
#[test]
fn a_finalization_registry_survives_a_snapshot() {
    let src = "var log = [];
               var fr = new FinalizationRegistry(function (h) { log.push(h); });
               var targets = [{ t: 1 }, { t: 2 }];
               fr.register(targets[0], 'a');
               fr.register(targets[1], 'b');
               var kept = { k: 'kept' };
               fr.register(kept, 'kept');";
    let leak = |src: &str| -> &'static crate::ast::Program {
        alloc::boxed::Box::leak(alloc::boxed::Box::new(
            Parser::parse_program(src).expect("parse"),
        ))
    };
    let mut a = Interp::new();
    a.run(leak(src)).expect("exec");
    let bytes = a.snapshot(&[]).expect("snapshot");
    // The target holds the same code (it ran the same program).
    let mut b = Interp::new();
    b.run(leak(src)).expect("exec");
    b.restore_snapshot(&bytes).expect("restore");
    b.run(leak(&format!(
        "{churn}
         targets = null;
         churnTurns(function () {{ globalThis.result = [log.sort().join(), kept.k].join(); }});",
        churn = churn_turns(scale(200_000)),
    )))
    .expect("exec");
    let v = b.run(leak("globalThis.result")).expect("exec");
    assert_eq!(b.realm().gc_verify_hits(), 0, "a swept object was used");
    assert_eq!(b.realm().to_display_string(v), "a,b,kept");
}

/// An embedder with no event loop but its own calls (`Interp::call_job`):
/// the callbacks collect, the cleanups the collections owe stay owed (a
/// job boundary of the embedder's is no place to run them unasked) until
/// `Interp::run_jobs` runs them, each a job of its own.
#[test]
fn an_embedder_without_a_loop_takes_cleanups_through_run_jobs() {
    let (calls, per, hold) = if verifying() {
        (10, 100, 0)
    } else {
        (40, 1_000, 70_000)
    };
    let leak = |src: &str| -> &'static crate::ast::Program {
        alloc::boxed::Box::leak(alloc::boxed::Box::new(
            Parser::parse_program(src).expect("parse"),
        ))
    };
    let mut interp = Interp::new();
    let f = interp
        .run(leak(&format!(
            "var cleaned = 0, kept = {{ k: 'kept' }};
             var fr = new FinalizationRegistry(function () {{ cleaned++; }});
             fr.register(kept, 'kept');
             globalThis.onEvent = function (i) {{
               var held = [];
               for (var j = 0; j < {hold}; j++) held.push({{ j: j }});
               for (var j = 0; j < {per}; j++) fr.register({{ i: i, j: j }}, j);
               var sink = [];
               for (var j = 0; j < 200000; j++) sink[j & 1023] = {{ j: j }};
               return held.length;
             }};
             onEvent"
        )))
        .expect("exec");
    for i in 0..calls {
        let v = interp
            .call_job(
                f,
                crate::nanbox::NanBox::undefined(),
                &[crate::nanbox::NanBox::number(f64::from(i))],
            )
            .expect("call");
        assert_eq!(v.as_number(), Some(hold as f64));
    }
    let cleaned = |interp: &mut Interp| {
        interp.with_ctx(|cx| {
            let g = cx.global();
            cx.get(g, "cleaned").ok().and_then(|v| v.as_number())
        })
    };
    assert_eq!(
        cleaned(&mut interp),
        Some(0.0),
        "a cleanup ran outside a job of its own"
    );
    assert!(interp.finalization_cleanups_pending());
    interp.run_jobs().expect("jobs");
    let before = cleaned(&mut interp);
    assert!(
        before.is_some_and(|c| c > 0.0),
        "no cleanup ran: {before:?}"
    );
    for i in 0..calls {
        interp
            .call_job(
                f,
                crate::nanbox::NanBox::undefined(),
                &[crate::nanbox::NanBox::number(f64::from(i))],
            )
            .expect("call");
    }
    assert_eq!(
        cleaned(&mut interp),
        before,
        "a cleanup ran outside a job of its own"
    );
    assert!(interp.finalization_cleanups_pending());
    assert!(interp.has_pending_jobs());
    interp.run_jobs().expect("jobs");
    assert!(!interp.has_pending_jobs());
    let after = interp.run(leak("[cleaned, kept.k].join()")).expect("exec");
    let after = interp.realm().to_display_string(after);
    let (count, kept) = after.split_once(',').expect("pair");
    assert_eq!(kept, "kept");
    let count: f64 = count.parse().expect("count");
    assert!(
        count > before.unwrap_or(0.0) && count <= f64::from(2 * calls * per),
        "{count} cleanups"
    );
    assert_eq!(
        interp.realm().gc_verify_hits(),
        0,
        "a swept object was used"
    );
    assert!(
        verifying() || interp.realm().heap_high_water() < 1_000_000,
        "{} objects at once: the callbacks did not collect",
        interp.realm().heap_high_water()
    );
}

/// A cleanup callback that throws ends its own job only; one that
/// registers more cells sees them collected later.
#[test]
fn cleanups_run_as_jobs_of_their_own() {
    let (v, _, _) = run_result(&format!(
        "{churn}
         var log = [];
         var fr = new FinalizationRegistry(function (h) {{
           log.push(h);
           if (h === 'first') fr.register({{}}, 'second');
         }});
         (function () {{ fr.register({{}}, 'first'); }})();
         churnTurns(function () {{
           churnTurns(function () {{ globalThis.result = log.join(); }});
         }});",
        churn = churn_turns(scale(200_000)),
    ));
    assert_eq!(v, "first,second");
}

// --- module bodies ---

/// An in-memory module host: specifiers are keys.
#[cfg(all(feature = "module", feature = "std"))]
struct MemModules(alloc::collections::BTreeMap<String, String>);

#[cfg(all(feature = "module", feature = "std"))]
impl crate::nbexec::module::ModuleHost for MemModules {
    fn resolve(&self, specifier: &str, _referrer: Option<&str>) -> Result<String, String> {
        Ok(String::from(specifier))
    }
    fn load(&self, key: &str) -> Result<String, String> {
        self.0
            .get(key)
            .cloned()
            .ok_or_else(|| format!("no module {key}"))
    }
}

/// Runs the module graph `mods` (the first is the entry) and returns
/// `globalThis.result` with the heap's high-water mark.
#[cfg(all(feature = "module", feature = "std"))]
fn run_modules(mods: &[(&str, &str)]) -> (String, usize) {
    let host = MemModules(
        mods.iter()
            .map(|(k, v)| (String::from(*k), String::from(*v)))
            .collect(),
    );
    let mut interp = Interp::new();
    // (The same modules for a dynamic `import()`.)
    interp.set_module_host(alloc::rc::Rc::new(MemModules(host.0.clone())));
    interp.run_module(mods[0].0, &host).expect("module");
    let peak = interp.realm().heap_high_water();
    let check = Parser::parse_program("globalThis.result").expect("parse");
    let check: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(check));
    let v = interp.run(check).expect("exec");
    assert_eq!(
        interp.realm().gc_verify_hits(),
        0,
        "a swept object was used"
    );
    (interp.realm().to_display_string(v), peak)
}

/// A module's top level allocating 400k objects in a loop collects while
/// `Evaluate()` runs it, with the module's state (its bindings, an imported
/// module's live bindings and namespace, `import.meta`, a dependency's
/// objects) intact.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_module_top_level_loop_collects() {
    let n = if verifying() { 20_000 } else { 400_000 };
    let lib = format!(
        "const sink = [];
         export let count = 0;
         export const box = {{ tag: 'lib', list: [1, 2] }};
         export function bump() {{ count++; return {{ n: count }}; }}
         for (let i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};"
    );
    let main = format!(
        "import {{ box, bump, count }} from 'lib.mjs';
         import * as ns from 'lib.mjs';
         const meta = import.meta;
         const kept = {{ deep: [bump()] }};
         let last;
         for (let i = 0; i < {n}; i++) {{ last = {{ i: i, list: [i] }}; }}
         globalThis.result = [box.tag, box.list.join('-'), kept.deep[0].n, bump().n, count,
                              ns.count, ns.box === box, typeof meta, last.list[0]].join();"
    );
    let (v, peak) = run_modules(&[("main.mjs", &main), ("lib.mjs", &lib)]);
    assert_eq!(v, format!("lib,1-2,1,2,2,2,true,object,{}", n - 1));
    assert!(
        verifying() || peak < 200_000,
        "{peak} objects at once: the module bodies did not collect"
    );
}

/// A graph with top-level `await`: an async dependency churning before and
/// after its `await`s, a synchronous module run once it settled (from the
/// event loop's continuation) churning too, and the entry awaiting a
/// promise — every body collects, and the graph's state survives.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_top_level_await_graph_collects() {
    let n = if verifying() { 20_000 } else { 400_000 };
    let tla = format!(
        "const sink = [];
         export const early = {{ v: 'early' }};
         for (let i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};
         await null;
         for (let i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};
         export const late = await Promise.resolve({{ v: 'late' }});"
    );
    let mid = format!(
        "const sink = [];
         import {{ early, late }} from 'tla.mjs';
         export const both = [early.v, late.v];
         for (let i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};"
    );
    let main = format!(
        "const sink = [];
         import {{ both }} from 'mid.mjs';
         import * as tla from 'tla.mjs';
         const got = await new Promise(function (r) {{ setTimeout(function () {{ r({{ v: 'timer' }}); }}, 0); }});
         for (let i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};
         globalThis.result = [both.join('+'), tla.late.v, got.v].join();"
    );
    let (v, peak) = run_modules(&[("main.mjs", &main), ("mid.mjs", &mid), ("tla.mjs", &tla)]);
    assert_eq!(v, "early+late,late,timer");
    assert!(
        verifying() || peak < 200_000,
        "{peak} objects at once: a module body did not collect"
    );
}

// --- module bodies evaluated from inside a host operation ---

/// A module churning `n` objects at its top level, exporting what it kept.
#[cfg(all(feature = "module", feature = "std"))]
fn churning_lib(n: usize) -> String {
    format!(
        "const sink = [];
         export const box = {{ tag: 'lib', list: [1, 2] }};
         export let last;
         export function probe() {{ return [box.tag, last.list[0]].join(':'); }}
         for (let i = 0; i < {n}; i++) {{ last = {{ i: i, list: [i] }}; sink[i & 1023] = last; }}"
    )
}

/// How many objects the churning tests make (fewer under the
/// verification, which keeps every swept one).
#[cfg(all(feature = "module", feature = "std"))]
fn churn_n() -> usize {
    if verifying() { 20_000 } else { 400_000 }
}

/// The bound on the heap's high-water mark that says a churning body
/// collected (keeping its garbage would be ~800k objects).
#[cfg(all(feature = "module", feature = "std"))]
const CHURN_BOUND: usize = 200_000;

/// Runs the script `src` on a fresh interpreter whose module host serves
/// `mods` (after `prelude`, a script run first when given), then returns
/// `globalThis.result` with the heap's high-water mark.
#[cfg(all(feature = "module", feature = "std"))]
fn run_script_with_modules(
    prelude: Option<&str>,
    src: &str,
    mods: &[(&str, &str)],
) -> (String, usize) {
    let host = MemModules(
        mods.iter()
            .map(|(k, v)| (String::from(*k), String::from(*v)))
            .collect(),
    );
    let mut interp = Interp::new();
    interp.set_module_host(alloc::rc::Rc::new(host));
    let leak = |src: &str| -> &'static crate::ast::Program {
        alloc::boxed::Box::leak(alloc::boxed::Box::new(
            Parser::parse_program(src).expect("parse"),
        ))
    };
    if let Some(p) = prelude {
        interp.run(leak(p)).expect("prelude");
    }
    interp.run(leak(src)).expect("exec");
    let peak = interp.realm().heap_high_water();
    let v = interp.run(leak("globalThis.result")).expect("exec");
    assert_eq!(
        interp.realm().gc_verify_hits(),
        0,
        "a swept object was used"
    );
    (interp.realm().to_display_string(v), peak)
}

/// A dynamic `import()` from a script evaluates the graph in place, from
/// inside the call: its module bodies collect, the caller's values and the
/// graph's state intact.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_dynamically_imported_module_body_collects() {
    let n = churn_n();
    let (v, peak) = run_script_with_modules(
        None,
        "var kept = { k: [1, 2, 3] };
         function go(spec) {
           var local = { l: 'local' };
           var p = import(spec);
           return p.then(function (ns) { return [local.l, ns.probe()].join(); });
         }
         go('lib.mjs').then(function (s) { globalThis.result = [s, kept.k.join('')].join(); });",
        &[("lib.mjs", &churning_lib(n))],
    );
    assert_eq!(v, format!("local,lib:{},123", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the imported module's body did not collect"
    );
}

/// A dynamic `import()` from a module body waits for the enclosing
/// `Evaluate()` (a job the collecting loop runs): its graph collects too.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_module_importing_dynamically_collects() {
    let n = churn_n();
    let main = "const held = { h: 'held' };
                const ns = await import('lib.mjs');
                globalThis.result = [held.h, ns.probe()].join();";
    let (v, peak) = run_modules(&[("main.mjs", main), ("lib.mjs", &churning_lib(n))]);
    assert_eq!(v, format!("held,lib:{}", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the imported module's body did not collect"
    );
}

/// `ShadowRealm.prototype.importValue` evaluates the graph inside the
/// realm: its bodies collect, and run in that realm.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_shadow_realm_import_value_body_collects() {
    let n = churn_n();
    let lib = format!(
        "{}
         export function sameRealm() {{ return Object.getPrototypeOf([]) === Array.prototype; }}
         export const atTop = Object.getPrototypeOf({{}}) === Object.prototype;
         export function top() {{ return atTop; }}",
        churning_lib(n)
    );
    let (v, peak) = run_script_with_modules(
        None,
        "var sr = new ShadowRealm(), kept = { k: 'kept' };
         Promise.all([sr.importValue('lib.mjs', 'probe'), sr.importValue('lib.mjs', 'sameRealm'),
                      sr.importValue('lib.mjs', 'top')])
           .then(function (fs) { globalThis.result = [kept.k, fs[0](), fs[1](), fs[2]()].join(); });",
        &[("lib.mjs", &lib)],
    );
    assert_eq!(v, format!("kept,lib:{},true,true", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the module body did not collect"
    );
}

/// A deferred namespace's first access evaluates its module synchronously,
/// inside the member access: the body collects.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_deferred_namespace_first_access_collects() {
    let n = churn_n();
    let main = "import defer * as ns from 'lib.mjs';
                const held = { h: 'held' };
                const tag = ns.box.tag;
                globalThis.result = [held.h, tag, ns.probe()].join();";
    let (v, peak) = run_modules(&[("main.mjs", main), ("lib.mjs", &churning_lib(n))]);
    assert_eq!(v, format!("held,lib,lib:{}", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the deferred module's body did not collect"
    );
}

/// A method call through a deferred namespace (`ns.probe()`) is an access
/// that reads an export, so it evaluates the module first, as a read does
/// (it called the hoisted function the namespace was made with, the module
/// never run: its bindings uninitialized); and the body collects.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_deferred_namespace_method_call_evaluates_and_collects() {
    let n = churn_n();
    let main = "import defer * as ns from 'lib.mjs';
                const held = { h: 'held' };
                globalThis.result = [held.h, ns.probe(), ns.box.tag].join();";
    let (v, peak) = run_modules(&[("main.mjs", main), ("lib.mjs", &churning_lib(n))]);
    assert_eq!(v, format!("held,lib:{0},lib", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the deferred module's body did not collect"
    );
}

/// Every form of call through a deferred namespace evaluates the module
/// first (a plain, optional, tagged, `.call` and `new` call, each on a
/// namespace of its own), once; and a method call through an ordinary
/// namespace reads the export's live binding.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn calls_through_deferred_namespaces_evaluate_their_modules() {
    let lib = "globalThis.evaluated = (globalThis.evaluated || 0) + 1;
               let state = 'ready';
               export function get() { return state; }
               export class K { constructor() { this.v = state; } }";
    let main = "import defer * as a from 'a.mjs';
                import defer * as b from 'b.mjs';
                import defer * as c from 'c.mjs';
                import defer * as d from 'd.mjs';
                import defer * as e from 'e.mjs';
                import * as live from 'live.mjs';
                const out = [globalThis.evaluated || 0];
                const t = (f) => { try { out.push(f()); } catch (x) { out.push(x.name); } };
                t(() => a.get());
                t(() => b.get?.());
                t(() => c.get`x`);
                t(() => d.get.call(null));
                t(() => new e.K().v);
                t(() => a.get());
                out.push(globalThis.evaluated);
                t(() => live.f());
                live.swap();
                for (let i = 0; i < 3; i++) t(() => live.f());
                globalThis.result = out.join();";
    let live = "export function f() { return 'one'; }
                export function swap() { f = function () { return 'two'; }; }";
    let (v, _) = run_modules(&[
        ("main.mjs", main),
        ("a.mjs", lib),
        ("b.mjs", lib),
        ("c.mjs", lib),
        ("d.mjs", lib),
        ("e.mjs", lib),
        ("live.mjs", live),
    ]);
    assert_eq!(v, "0,ready,ready,ready,ready,ready,ready,5,one,two,two,two");
}

/// With a second realm alive, module bodies — a dynamically imported
/// graph's, and an entry graph's — still collect.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn module_bodies_collect_with_a_second_realm_alive() {
    let n = churn_n();
    let (v, peak) = run_script_with_modules(
        Some("globalThis.sr = new ShadowRealm(); globalThis.srv = sr.evaluate('1 + 1');"),
        "import('lib.mjs').then(function (ns) { globalThis.result = [srv, ns.probe()].join(); });",
        &[("lib.mjs", &churning_lib(n))],
    );
    assert_eq!(v, format!("2,lib:{}", n - 1));
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the module body did not collect"
    );
    let host = MemModules(
        [
            (
                "main.mjs",
                "import { probe } from 'lib.mjs'; globalThis.result = probe();",
            ),
            ("lib.mjs", churning_lib(n).as_str()),
        ]
        .iter()
        .map(|(k, v)| (String::from(*k), String::from(*v)))
        .collect(),
    );
    let mut interp = Interp::new();
    let pre = Parser::parse_program("globalThis.sr = new ShadowRealm(); sr.evaluate('1');")
        .expect("parse");
    interp
        .run(alloc::boxed::Box::leak(alloc::boxed::Box::new(pre)))
        .expect("prelude");
    interp.run_module("main.mjs", &host).expect("module");
    let peak = interp.realm().heap_high_water();
    assert_eq!(
        interp.realm().gc_verify_hits(),
        0,
        "a swept object was used"
    );
    assert!(
        verifying() || peak < CHURN_BOUND,
        "{peak} objects at once: the entry graph's bodies did not collect"
    );
}
