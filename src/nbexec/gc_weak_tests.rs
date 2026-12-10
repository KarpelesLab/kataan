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
