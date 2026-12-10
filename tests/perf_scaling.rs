//! Asymptotic-complexity regression gate.
//!
//! The Test262 corpus is structurally blind to performance: a test that passes
//! in 23 seconds passes. Three severe cliffs landed and survived clean corpus
//! runs before anyone noticed them by hand —
//!
//! | | before | after | how it surfaced |
//! | --- | --- | --- | --- |
//! | `Array.prototype.sort` (insertion sort) | 23 s | 23 ms | one test *timing out* |
//! | anchored regex scanning the whole subject | 13.4 s | 25 ms | a benchmark re-run by habit |
//! | every string property access materializing | 3.9 s | 78 ms | an ad-hoc scaling probe |
//!
//! Two of those three were found by luck. This file makes the check routine.
//!
//! # Why ratios, not milliseconds
//!
//! These tests assert on the *shape* of the cost curve, never on wall-clock
//! time. Each workload runs at `n` and `4n` and asserts on `t(4n) / t(n)`: ~1
//! for O(1), ~4 for linear, ~4.3 for `n log n`, ~16 for quadratic. Both
//! measurements move together under machine load, so the ratio survives a box
//! that swings between load 9 and load 78 — which this one does. An
//! absolute-time budget would either flake constantly or be set so loose it
//! catches nothing.
//!
//! # Why the script times itself
//!
//! Each workload brackets *only* its hot loop with `Date.now()` and prints the
//! elapsed milliseconds. Timing the whole process instead would fold in `O(n)`
//! setup (`'x'.repeat(n)`, filling an array), which at large `n` dominates and
//! makes every workload look linear; subtracting a separately-measured setup
//! run is worse still, because the noise in two independent measurements swamps
//! the difference. Both drafts of this file produced false results that way —
//! the second reported `delete` as quadratic when direct measurement showed it
//! linear.
//!
//! Bounds are deliberately slack: they catch a *category* error (linear became
//! quadratic, O(1) became O(n)), not constant-factor drift.

use kataan::limits::Limits;

/// Runs `src`, which must print exactly one number: the milliseconds its hot
/// loop took.
fn timed_ms(src: &str) -> f64 {
    let (out, _) = kataan::nbvm::execute_typed(src, Limits::default())
        .unwrap_or_else(|e| panic!("workload threw: {e:?}"));
    out.trim()
        .lines()
        .next_back()
        .and_then(|l| l.trim().parse::<f64>().ok())
        .unwrap_or_else(|| panic!("workload printed no timing: {out:?}"))
        .max(1.0) // floor: sub-millisecond noise must not inflate the ratio
}

/// Best-of-3 of `small` and `large`, measured interleaved (small, large,
/// small, …) so a load swing during the measurement hits both alike — the
/// minimum is the least noisy estimator under contention.
fn best_pair_ms(small: &str, large: &str) -> (f64, f64) {
    (0..3).fold((f64::INFINITY, f64::INFINITY), |(s, l), _| {
        (s.min(timed_ms(small)), l.min(timed_ms(large)))
    })
}

/// Asserts that scaling `n` by 4 does not scale the timed loop by more than
/// `bound`. `make(n)` must print the loop's elapsed milliseconds.
///
/// A ratio over the bound is measured again, up to three attempts in all, and
/// the best one counts: a complexity regression (~16 for quadratic against a
/// bound of 8) fails every attempt, a load spike on a shared CI runner does
/// not recur three times in a row.
fn assert_scaling(name: &str, n: usize, bound: f64, make: impl Fn(usize) -> String) {
    let (small_src, large_src) = (make(n), make(n * 4));
    let (mut small, mut large) = best_pair_ms(&small_src, &large_src);
    let mut ratio = large / small;
    for _ in 1..3 {
        if ratio <= bound {
            break;
        }
        let (s, l) = best_pair_ms(&small_src, &large_src);
        if l / s < ratio {
            (small, large, ratio) = (s, l, l / s);
        }
    }
    assert!(
        ratio <= bound,
        "{name}: scaling n x4 scaled the work x{ratio:.1} (bound {bound:.1}) — \
         {small:.0}ms at n={n} vs {large:.0}ms at n={}. Linear is ~4, quadratic ~16.",
        n * 4
    );
}

/// Wraps `body` so only it is timed, and prints the elapsed milliseconds.
fn timed(setup: &str, body: &str) -> String {
    format!("{setup}\nconst __t=Date.now();\n{body}\nconsole.log(Date.now()-__t);")
}

/// `Array.prototype.sort` must be `n log n` (~4.3), not the insertion sort it
/// once was: a 262 144-element typed array took 23 s.
#[test]
fn sort_is_linearithmic() {
    assert_scaling("Array.prototype.sort", 20_000, 8.0, |n| {
        timed(
            &format!("const a=new Array({n}); for(let i=0;i<{n};i++)a[i]=(i*7919)%{n};"),
            "a.sort();",
        )
    });
}

/// A `^`-anchored match can only start at one offset, so growing the *subject*
/// must not grow the cost. This regressed to a full scan per call when the
/// class start-filter searched past the last candidate offset.
#[test]
fn anchored_regex_ignores_subject_length() {
    assert_scaling("anchored regex", 200_000, 2.5, |n| {
        timed(
            &format!("const re=/^(?:(?:a)+|(?:b)+)/, s='x'.repeat({n});"),
            "for(let i=0;i<5000;i++) re.test(s);",
        )
    });
}

/// `s.length` is O(1). It was O(n) — every string property access materialized
/// the string — which made every `for (i = 0; i < s.length; i++)` quadratic.
#[test]
fn string_length_is_constant_time() {
    assert_scaling("String.length", 100_000, 2.5, |n| {
        timed(
            &format!("const s='x'.repeat({n});"),
            "let c=0; for(let i=0;i<100000;i++) c+=s.length;",
        )
    });
}

/// Indexed string reads are O(1) on an ASCII string (byte index == unit index).
#[test]
fn string_index_is_constant_time() {
    assert_scaling("String charCodeAt", 100_000, 2.5, |n| {
        timed(
            &format!("const s='x'.repeat({n});"),
            "let c=0; for(let i=0;i<100000;i++) c+=s.charCodeAt(i%1000);",
        )
    });
}

/// Tearing down a dictionary-mode object is linear. `delete` was a linear scan
/// of the insertion-order vector, so this was quadratic; later the collections
/// the key strings trigger re-traced the whole dictionary (see
/// `allocation_beside_a_large_object_is_linear`), and periodic tombstone
/// compaction rebuilt the key order through an ordered set, which kept the
/// ratio near its bound.
#[test]
fn property_delete_is_linear() {
    assert_scaling("delete", 20_000, 8.0, |n| {
        timed(
            &format!("const o={{}}; for(let i=0;i<{n};i++)o['k'+i]=i;"),
            &format!("for(let i=0;i<{n};i++)delete o['k'+i];"),
        )
    });
}

/// Allocating beside one large live object is linear. The collector's
/// trigger counted live *objects*, so a single dictionary with n properties
/// kept the threshold at its minimum and was re-traced every few thousand
/// allocations — and each trace rebuilt its ordered key list to look for
/// symbol keys. That made `delete o['k'+i]` (and any loop allocating next to a
/// big dictionary) quadratic.
#[test]
fn allocation_beside_a_large_object_is_linear() {
    assert_scaling("allocation beside a large object", 80_000, 8.0, |n| {
        timed(
            &format!("const o={{}}; for(let i=0;i<{n};i++)o['k'+i]=i;"),
            &format!("let c=0; for(let i=0;i<{n};i++) c+=('k'+i).length;"),
        )
    });
}

/// Reading one array element is O(1). `at`/`indexOf` copied the whole backing
/// store per call.
#[test]
fn array_element_read_is_constant_time() {
    assert_scaling("Array.at", 100_000, 2.5, |n| {
        timed(
            &format!("const a=new Array({n}).fill(1);"),
            "let c=0; for(let i=0;i<100000;i++) c+=a.at(0);",
        )
    });
}

/// Appending is amortised O(1); `push` paid for a whole-array hole mask built
/// before its own fast path.
#[test]
fn array_push_is_linear() {
    assert_scaling("Array.push", 20_000, 8.0, |n| {
        timed("", &format!("const a=[]; for(let i=0;i<{n};i++)a.push(i);"))
    });
}

/// Draining a built-in iterator is linear; `next` cloned the whole backing
/// buffer per step, in two separate implementations.
#[test]
fn iterator_drain_is_linear() {
    assert_scaling("iterator drain", 20_000, 8.0, |n| {
        timed(
            &format!("const s='x'.repeat({n});"),
            "let c=0; for(const ch of s) c++;",
        )
    });
}

/// Template and `concat` string building must be as linear as `+=` — both once
/// copied into a flat buffer per append.
#[test]
fn string_building_is_linear() {
    assert_scaling("string building", 20_000, 8.0, |n| {
        timed(
            "",
            &format!(
                "let s=''; for(let i=0;i<{n};i++) s=`${{s}}x`; \
                 let t=''; for(let i=0;i<{n};i++) t=t.concat('y');"
            ),
        )
    })
}

/// Building objects that each start with a distinct key is linear. A shape
/// cached its children in a list scanned on every add, and the root shape
/// collects one child per distinct first key, so `o['u' + i] = i` on fresh
/// objects, a JSON array of single-key objects, and add-after-`delete` (which
/// rebuilds the layout from the root) each cost O(n): 80 000 such objects
/// took 8.4 s, a JSON.parse of 80 000 of them 13 s.
#[test]
fn distinct_first_keys_are_linear() {
    assert_scaling("distinct first keys", 10_000, 8.0, |n| {
        timed(
            "const keep=[];",
            &format!(
                "for(let i=0;i<{n};i++){{const o={{}}; o['u'+i]=i; keep.push(o);}} \
                 const d={{}}; for(let i=0;i<{n};i++){{d['k'+i]=i; if(i>5) delete d['k'+(i-5)];}}"
            ),
        )
    });
}

/// Taking the tail of a string is O(1) in its length: `substring`, `slice`
/// and `substr` copied the result, so `s.substring(i)` over every `i` (and
/// `s = s.slice(1)` as a consuming parser does) was quadratic. A long result
/// now shares the receiver's buffer; a non-ASCII receiver also resumes its
/// unit-to-byte scan from the previous slice's start.
#[test]
fn string_tail_slicing_is_linear() {
    assert_scaling("substring tails", 20_000, 8.0, |n| {
        timed(
            &format!("const s='abc'.repeat({n});"),
            "let c=0; for(let i=0;i<s.length;i++) c+=s.substring(i).length;",
        )
    });
    assert_scaling("slice(1) consumer", 20_000, 8.0, |n| {
        timed(
            &format!("let s='abc'.repeat({n});"),
            "let c=0; while(s.length){ c+=s.charCodeAt(0); s=s.slice(1); }",
        )
    });
    assert_scaling("non-ASCII substr tails", 10_000, 8.0, |n| {
        timed(
            &format!("const s='ab\\u00e9\\u{{1F600}}'.repeat({n});"),
            "let c=0; for(let i=0;i<s.length;i+=2) c+=s.substr(i).length;",
        )
    });
}

/// A `shift`-based queue is linear: `shift` moved every element down, so a
/// BFS-style `push`/`shift` loop was quadratic. A long array now shifts by
/// advancing a start offset.
#[test]
fn array_shift_queue_is_linear() {
    assert_scaling("shift queue", 20_000, 8.0, |n| {
        timed(
            &format!("const q=[]; for(let i=0;i<{n};i++) q.push(i);"),
            "let c=0; while(q.length){ const x=q.shift(); c+=x; if(x%3===0 && x<1e9) q.push(x+1e9); }",
        )
    });
}

/// Attribute and accessor bookkeeping is O(log n) per property: the
/// non-writable / non-enumerable / non-configurable marks and the accessor
/// list were searched linearly, so `defineProperty` on a big object,
/// `Object.keys` past many hidden keys and getter reads on an object with
/// many accessors (a bundled module's exports) were quadratic.
#[test]
fn property_attributes_scale_linearly() {
    assert_scaling("defineProperty on a large object", 4_000, 8.0, |n| {
        timed(
            "const o={};",
            &format!(
                "for(let i=0;i<{n};i++) Object.defineProperty(o,'k'+i,{{value:i,writable:false,enumerable:false,configurable:true}}); \
                 let c=0; for(let i=0;i<{n};i++) c+=o['k'+i];"
            ),
        )
    });
    assert_scaling("Object.keys past hidden keys", 4_000, 8.0, |n| {
        timed(
            &format!(
                "const o={{}}; for(let i=0;i<{n};i++){{ o['e'+i]=i; \
                 Object.defineProperty(o,'h'+i,{{value:i,enumerable:false,writable:true,configurable:true}}); }}"
            ),
            "let c=0; for(let r=0;r<5;r++) c+=Object.keys(o).length;",
        )
    });
    // n=2000 timed ~1 ms (the floor), so one millisecond of rounding decided the ratio.
    assert_scaling("getters on many accessors", 8_000, 8.0, |n| {
        timed(
            &format!(
                "const o={{}}; for(let i=0;i<{n};i++) Object.defineProperty(o,'k'+i,{{get(){{return i;}},enumerable:true}});"
            ),
            &format!("let c=0; for(let r=0;r<4*{n};r++) c+=o['k'+(r%{n})];"),
        )
    });
}

/// `Symbol.keyFor` is O(log n) in the size of the global symbol registry (it
/// scanned the whole registry, so a `Symbol.for`/`keyFor` loop was quadratic:
/// 32 000 keys took 1.3 s), and so is the registered-symbol test of
/// CanBeHeldWeakly behind `WeakMap`/`WeakRef`/`FinalizationRegistry`.
#[test]
fn symbol_registry_lookups_are_logarithmic() {
    assert_scaling("Symbol.keyFor", 8_000, 8.0, |n| {
        timed(
            "",
            &format!("let c=0; for(let i=0;i<{n};i++) c+=Symbol.keyFor(Symbol.for('k'+i)).length;"),
        )
    });
    assert_scaling("WeakMap key check against the registry", 20_000, 8.0, |n| {
        timed(
            &format!("for(let i=0;i<{n};i++) Symbol.for('k'+i); const wm=new WeakMap();"),
            &format!("for(let i=0;i<{n};i++) wm.set(Symbol('u'+i), i);"),
        )
    });
}

/// Dynamic code is linear in the number of functions it creates. Every
/// `Function(…)` body (and every `eval` that defines a function) extends the
/// interpreter's shared function table, which was copied whole on each
/// extension: 32 000 `Function` calls took 84 s. The table now grows in place
/// (`FnTable::extended`).
#[test]
fn dynamic_functions_are_linear() {
    for (name, make) in [
        ("Function", "Function('a','return a+'+i)"),
        ("new Function", "new Function('a','return a+'+i)"),
        ("GeneratorFunction", "GF('a','yield a+'+i)"),
        ("AsyncFunction", "AF('a','return a+'+i)"),
        ("AsyncGeneratorFunction", "AGF('a','yield a+'+i)"),
        ("indirect eval", "(0,eval)('(function(a){return a+'+i+'})')"),
    ] {
        assert_scaling(name, 2_000, 8.0, |n| {
            timed(
                "const GF=Object.getPrototypeOf(function*(){}).constructor, \
                 AF=Object.getPrototypeOf(async function(){}).constructor, \
                 AGF=Object.getPrototypeOf(async function*(){}).constructor;",
                &format!("for(let i=0;i<{n};i++) {make};"),
            )
        });
    }
}

/// The early-error checks of a scope are linear in its declarations: the
/// duplicate-lexical-name and lexical/var-clash checks compared every pair,
/// so a scope with thousands of declarations (a bundle's top level, a big
/// function, a module's exports) was quadratic. Wall clock around the whole
/// run, since the checks run before any of the script does.
#[test]
fn scope_early_errors_are_linear() {
    let run = |src: &str| -> f64 {
        let t = std::time::Instant::now();
        kataan::nbvm::execute_typed(src, Limits::default())
            .unwrap_or_else(|e| panic!("workload threw: {e:?}"));
        (t.elapsed().as_secs_f64() * 1000.0).max(1.0)
    };
    for (name, decl, open, close) in [
        ("top-level let", "let", "", ""),
        ("block const", "const", "{", "}"),
        ("function-body let", "let", "(function () {", "})();"),
    ] {
        let make = |n: usize| {
            let mut src = String::from(open);
            for i in 0..n {
                src.push_str(&format!("{decl} d{i} = {i};\n"));
            }
            src.push_str(close);
            src
        };
        let best = |n: usize| {
            let src = make(n);
            (0..3).map(|_| run(&src)).fold(f64::INFINITY, f64::min)
        };
        let (small, large) = (best(4_000), best(16_000));
        let ratio = large / small;
        assert!(
            ratio <= 8.0,
            "{name}: scaling n x4 scaled the work x{ratio:.1} (bound 8.0) — \
             {small:.0}ms at n=4000 vs {large:.0}ms at n=16000. Linear is ~4, quadratic ~16."
        );
    }
}

/// An in-memory module host for the module workloads: `entry` is the given
/// source, any other key `m<i>` a tiny module exporting `i`.
#[cfg(all(feature = "module", feature = "std"))]
struct GenHost(String);

#[cfg(all(feature = "module", feature = "std"))]
impl kataan::nbexec::module::ModuleHost for GenHost {
    fn resolve(&self, specifier: &str, _referrer: Option<&str>) -> Result<String, String> {
        Ok(specifier.to_string())
    }
    fn load(&self, key: &str) -> Result<String, String> {
        if key == "entry" {
            return Ok(self.0.clone());
        }
        let i = key.trim_start_matches('m');
        Ok(format!(
            "export default {i}; export function f() {{ return {i}; }}"
        ))
    }
}

/// Loading modules is linear in their number: each link compiled the modules
/// the loader had just added by scanning every loaded module for untried
/// ones, so an N-module graph (or N dynamic imports) was O(N²) — 16 000
/// modules took 0.6-0.8 s. Untried modules are now queued at load.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn module_loading_is_linear() {
    // Wall clock around the whole run: the imports load and link before any
    // module code runs, so the script cannot time them itself. Realm setup
    // is a small constant next to thousands of modules.
    let run = |n: usize| -> f64 {
        let mut src = String::new();
        for i in 0..n {
            src.push_str(&format!("import m{i} from 'm{i}';\n"));
        }
        src.push_str(&format!("console.log(m0 + m{});", n - 1));
        let t = std::time::Instant::now();
        let (out, _) = kataan::nbvm::execute_module_typed(
            "entry",
            &GenHost(src),
            kataan::limits::Limits::default(),
        )
        .unwrap_or_else(|e| panic!("module workload threw: {}: {}", e.name, e.message));
        assert_eq!(out.trim(), (n - 1).to_string());
        (t.elapsed().as_secs_f64() * 1000.0).max(1.0)
    };
    let best = |n: usize| (0..3).map(|_| run(n)).fold(f64::INFINITY, f64::min);
    let (small, large) = (best(2_000), best(8_000));
    let ratio = large / small;
    assert!(
        ratio <= 8.0,
        "module graph: scaling n x4 scaled the work x{ratio:.1} (bound 8.0) — \
         {small:.0}ms at n=2000 vs {large:.0}ms at n=8000. Linear is ~4, quadratic ~16."
    );
}

/// [`assert_scaling`] at `n`, `2n` and `4n`: doubling `n` must not scale the
/// timed loop by more than `bound2`, nor quadrupling it by more than `bound4`.
fn assert_scaling3(name: &str, n: usize, bounds: (f64, f64), make: impl Fn(usize) -> String) {
    let (bound2, bound4) = bounds;
    let srcs = [make(n), make(n * 2), make(n * 4)];
    // Interleaved best-of-3, measured again (three attempts in all) while
    // over a bound, as `assert_scaling` does.
    let measure = || {
        (0..3).fold([f64::INFINITY; 3], |best, _| {
            core::array::from_fn(|i| best[i].min(timed_ms(&srcs[i])))
        })
    };
    let over = |[t1, t2, t4]: [f64; 3]| (t2 / t1 / bound2).max(t4 / t1 / bound4);
    let mut t = measure();
    for _ in 1..3 {
        if over(t) <= 1.0 {
            break;
        }
        let again = measure();
        if over(again) < over(t) {
            t = again;
        }
    }
    let [t1, t2, t4] = t;
    let (r2, r4) = (t2 / t1, t4 / t1);
    assert!(
        r2 <= bound2 && r4 <= bound4,
        "{name}: n x2 scaled the work x{r2:.1} (bound {bound2:.1}), n x4 x{r4:.1} (bound \
         {bound4:.1}) — {t1:.0}ms / {t2:.0}ms / {t4:.0}ms at n={n} / {} / {}.",
        n * 2,
        n * 4
    );
}

/// A `switch` over integer cases dispatches in logarithmic time, not one
/// compare per case: a 16 000-case switch called 16 000 times took 743 ms
/// (node: 30 ms, with a jump table even when jitless). It now dispatches by a
/// binary decision tree over the case values (this loop, 1 000 / 2 000 /
/// 4 000 cases: 29 / 57 / 654 ms before). That tree is about five ops per
/// case value, so from about 1 700 cases the function outgrew what the JIT
/// compiles and ran interpreted (38 / 62 / 66 ms, 75 / 83 / 88 ms with
/// `KATAAN_JIT=0`). A switch of 512 values or more now finds its case with
/// one lookup op (`Op::SwitchNum`: a direct table over close integers, else a
/// binary search) whose answer is the case the match lands on, a run of
/// empty cases being one, then a tree over those few: 31 / 32 / 33 ms
/// (57 / 58 / 58 ms interpreted); the sparse switch, which searches,
/// 38 / 41 / 47 ms. Most case bodies are empty (falling through to every
/// 50th): a body per case would give the function a register per case, and
/// every call initializes its whole register file, which is linear in it
/// whatever the dispatch costs. The number of calls is fixed; only the
/// number of cases grows.
#[test]
fn switch_dispatch_is_not_linear_in_cases() {
    // (`label` spells case `i`'s test, `value` the value it matches.)
    for (name, label, value) in [
        ("integer switch", "String(i*3-7)", "i*3-7"),
        (
            "sparse integer switch",
            "String(i*7919-100000)",
            "i*7919-100000",
        ),
    ] {
        assert_scaling3(name, 1_000, (1.8, 2.5), |n| {
            let setup = format!(
                "let src='switch(x){{'; for(let i=0;i<{n};i++) src+='case '+{label}+':'+(i%50===49?' return '+i+';':''); \
                 const f=Function('x', src+'default: return -1; }}'); \
                 const v=[]; for(let i=0;i<{n};i++) v.push({value}); \
                 for(let i=0;i<2000;i++) f(v[i%{n}]);"
            );
            timed(
                &setup,
                &format!(
                    "let s=0; for(let i=0;i<300000;i++) s+=f(v[(i*7919)%{n}]); if(s<0) console.log(s);"
                ),
            )
        });
    }
}

/// A minor collection costs what is young, not what the program declared:
/// it rooted every global binding (and walked every op of the program for
/// constants, and every function name ever registered), so a script with
/// tens of thousands of global functions made each of its many minor
/// collections that much slower (this loop: 111 / 197 / 342 ms beside
/// 16 000 / 32 000 / 64 000 functions; 92 / 91 / 115 ms now, 88 / 106 /
/// 149 ms with only the global bindings' write log off). Global bindings now
/// keep a write log (`env::WriteLog`). The allocation loop is fixed; only the
/// number of globals grows. (Release builds only: in a debug build the work
/// that does grow with the heap, such as the full collections tracing it,
/// weighs far more, x1.7 at 4n where a release build shows x1.25.)
#[test]
#[cfg_attr(debug_assertions, ignore = "a debug build's collector timing")]
fn minor_collections_ignore_old_globals() {
    assert_scaling3("global functions", 16_000, (1.45, 1.6), |n| {
        let mut decls = String::new();
        for i in 0..n {
            decls.push_str(&format!("function f{i}() {{ return {i}; }}\n"));
        }
        timed(
            &decls,
            "const ring=[]; for(let i=0;i<1000000;i++) ring[i&255]={i};",
        )
    });
}
