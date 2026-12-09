//! End-to-end tests for garbage collection inside hosted bytecode-VM runs (the
//! VM's safepoints root its frames; the interpreter's state is rooted by
//! [`gc`](super::gc)).
//!
//! Stress the same programs with a tiny pinned trigger and use-after-free
//! detection: `KATAAN_GC_THRESHOLD=256 KATAAN_GC_VERIFY=panic cargo test
//! --release --lib nbexec` (any collected object used again panics).
//!
//! Each one builds a deliberately awkward live set — a reference cycle, a
//! `WeakMap` value reachable only through a live key, a suspended generator, a
//! pending promise chain, an in-flight `for-of` iterator, a `try`/`finally`
//! pending completion, a mapped `arguments` object — and then allocates enough at
//! the top level to force several real collections *around* it. A collector that
//! frees something live fails the assertion; one that frees nothing fails
//! [`top_level_churn_is_reclaimed_not_retained`].

use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::format;
use alloc::string::String;

/// Runs `src` on the hosted VM and renders its completion value.
fn run(src: &str) -> String {
    run_with_live(src).0
}

/// Runs `src` and returns `(rendered value, live heap objects at the end)`.
fn run_with_live(src: &str) -> (String, usize) {
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    let text = interp.realm().to_display_string(value);
    (text, interp.realm().object_count())
}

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

/// Enough top-level allocation to cross the collector's trigger many times over,
/// so every test below really collects rather than merely not crashing.
const CHURN: &str = "for (var _i = 0; _i < 400000; _i++) { var _t = { k: _i }; }";

#[test]
fn top_level_churn_is_reclaimed_not_retained() {
    let (v, live) = run_with_live(&format!("{CHURN} 'done'"));
    assert_eq!(v, "done");
    // The collector triggers every ~65k allocations (`GC_MIN_THRESHOLD`), so at
    // most that much garbage is live at the end — never the 400k the loop made.
    assert!(
        verifying() || live < 100_000,
        "top-level garbage was retained: {live} live objects"
    );
}

#[test]
fn objects_live_across_a_collection_survive() {
    // A cycle, an array graph, and a closure capture — all reachable only through
    // top-level bindings — must be intact after collecting around them.
    assert_eq!(
        run(&format!(
            "var a = {{ n: 1 }}; var b = {{ a: a }}; a.b = b;
             var arr = [a, b, 'text', [1, 2, 3]];
             var f = (function () {{ var hidden = {{ v: 42 }};
                                     return function () {{ return hidden.v; }}; }})();
             {CHURN}
             (a.b.a === a) && arr[3][2] === 3 && arr[2] === 'text' && f() === 42"
        )),
        "true"
    );
}

#[test]
fn a_weakmap_value_survives_while_its_key_is_live() {
    // The ephemeron rule: the payload is reachable ONLY as a WeakMap value, and
    // survives exactly because its key is still rooted.
    assert_eq!(
        run(&format!(
            "var key = {{ id: 'k' }}; var wm = new WeakMap();
             wm.set(key, {{ deep: {{ v: 'payload' }} }});
             {CHURN}
             wm.get(key).deep.v"
        )),
        "payload"
    );
}

#[test]
fn a_suspended_generator_keeps_its_objects() {
    assert_eq!(
        run(&format!(
            "function* g() {{ var held = {{ v: 'held' }};
                              yield held; yield held.v + '!'; }}
             var it = g(); var first = it.next().value;
             {CHURN}
             first.v + '/' + it.next().value"
        )),
        "held/held!"
    );
}

#[test]
fn the_event_loop_collects_between_jobs() {
    // An async loop whose every `await` is a job of its own allocates far past
    // the trigger; the event loop collects between jobs, so the garbage does
    // not pile up, while the suspended frame, its result promise, the pending
    // jobs and the script's completion value (an object) all survive.
    let (v, live) = run_with_live(
        "var log = [];
         async function churn(n) {
           var keep = { tag: 'kept' };
           for (var i = 0; i < n; i++) { var o = await { k: i, s: [i] }; }
           log.push(keep.tag);
           return keep;
         }
         churn(150000).then(function (k) { log.push(k.tag + '!'); globalThis.res = log.join(); });
         Promise.all([churn(1000), churn(2000)]).then(function (r) { log.push(r.length); });
         ['completion', 'value']",
    );
    assert_eq!(v, "completion,value");
    assert!(
        verifying() || live < 200_000,
        "the event loop retained its garbage: {live} live objects"
    );
}

#[test]
fn a_pending_promise_chain_settles_after_a_collection() {
    assert_eq!(
        run(&format!(
            "var log = [];
             var p = new Promise(function (res) {{ res({{ v: 'resolved' }}); }});
             p.then(function (o) {{ log.push(o.v); }})
              .then(function () {{ log.push('tail'); }});
             {CHURN}
             p.then(function (o) {{ log.push(o.v + '2'); }});
             'scheduled'"
        )),
        "scheduled"
    );
}

#[test]
fn a_for_of_iterator_and_its_items_survive_the_loop() {
    // The iterator record, its cached `next`, and each item live in Rust locals
    // across the body, which allocates enough to collect mid-iteration.
    assert_eq!(
        run("var seen = [];
             var iterable = { [Symbol.iterator]() {
                 var i = 0;
                 return { next() { i++;
                     return i > 5 ? { done: true } : { done: false, value: { n: i } }; } };
             } };
             for (var item of iterable) {
               for (var j = 0; j < 200000; j++) { var t = { j: j }; }
               seen.push(item.n);
             }
             seen.join(',')"),
        "1,2,3,4,5"
    );
}

#[test]
fn a_for_in_key_list_survives_the_loop() {
    assert_eq!(
        run("var o = { a: 1, b: 2, c: 3 }; var seen = [];
             for (var k in o) {
               for (var j = 0; j < 100000; j++) { var t = { j: j }; }
               seen.push(k);
             }
             seen.join(',')"),
        "a,b,c"
    );
}

#[test]
fn a_try_finally_pending_completion_survives() {
    // The in-flight thrown object is a Rust local while the collecting `finally`
    // body runs.
    assert_eq!(
        run(&format!(
            "var caught = 'none';
             try {{
               try {{ throw {{ tag: 'boom' }}; }} finally {{ {CHURN} }}
             }} catch (e) {{ caught = e.tag; }}
             caught"
        )),
        "boom"
    );
}

#[test]
fn a_switch_discriminant_survives_its_case_bodies() {
    assert_eq!(
        run(&format!(
            "var d = {{ toString: function () {{ return 'x'; }} }};
             var out = 'no';
             switch (d) {{ case d: {CHURN} out = String(d); break; }}
             out"
        )),
        "x"
    );
}

#[test]
fn mapped_arguments_still_alias_after_a_collection() {
    // `arg_maps` is pruned as a weak-key table; a *live* arguments object must
    // still alias its parameter binding across a cycle.
    assert_eq!(
        run(&format!(
            "var esc;
             function f(a) {{ esc = arguments; a = 'changed'; return arguments[0]; }}
             var before = f('orig');
             {CHURN}
             before + '/' + esc[0]"
        )),
        "changed/changed"
    );
}

#[test]
fn a_live_binding_read_through_an_accessor_survives() {
    assert_eq!(
        run(&format!(
            "var holder = {{ v: 'live' }};
             var ns = Object.freeze({{ get value() {{ return holder.v; }} }});
             {CHURN}
             holder.v = 'updated';
             ns.value"
        )),
        "updated"
    );
}

#[test]
fn class_state_survives_a_collection() {
    assert_eq!(
        run(&format!(
            "class C {{ static tag = {{ s: 'static' }};
                        #p = {{ s: 'private' }};
                        get p() {{ return this.#p.s; }} }}
             var c = new C();
             {CHURN}
             C.tag.s + '/' + c.p + '/' + (c instanceof C)"
        )),
        "static/private/true"
    );
}

#[test]
fn symbols_used_as_property_keys_survive() {
    assert_eq!(
        run(&format!(
            "var s = Symbol('tag'); var o = {{}}; o[s] = 'kept';
             var g = Symbol.for('reg');
             {CHURN}
             o[s] + '/' + (Symbol.for('reg') === g) + '/'
               + (Object.getOwnPropertySymbols(o)[0] === s)"
        )),
        "kept/true/true"
    );
}

#[test]
fn symbol_keys_survive_on_dictionary_accessor_and_lazy_prototype_objects() {
    // The collector finds key symbols while marking each object, so a symbol
    // reached only as a key of an object that is itself reached late (a
    // function's lazily built `.prototype`, an ephemeron value) or stored in
    // dictionary mode or as an accessor must survive too.
    assert_eq!(
        run(&format!(
            "function F() {{}}
             (function () {{
               F.prototype[Symbol('p')] = 'proto';
               var d = {{}};
               for (var i = 0; i < 64; i++) d['k' + i] = i;
               delete d.k1;
               d[Symbol('d')] = 'dict';
               Object.defineProperty(d, Symbol('a'), {{ get: function () {{ return 'acc'; }} }});
               globalThis.dd = d;
             }})();
             {CHURN}
             var ps = Object.getOwnPropertySymbols(F.prototype);
             var ds = Object.getOwnPropertySymbols(dd);
             String(ps[0]) + '=' + F.prototype[ps[0]] + '/'
               + ds.map(function (s) {{ return String(s) + '=' + dd[s]; }}).join(',')"
        )),
        "Symbol(p)=proto/Symbol(d)=dict,Symbol(a)=acc"
    );
}

#[test]
fn regexp_and_string_state_survive() {
    // The realm memoizes the last regex subject's UTF-16 units and the Annex B.2.5
    // legacy match record; both hold string state across a cycle.
    assert_eq!(
        run(&format!(
            "var re = /(\\w+)@(\\w+)/g; var subject = 'alice@example bob@other';
             var m = re.exec(subject);
             {CHURN}
             m[1] + '/' + RegExp.$2 + '/' + re.exec(subject)[1]"
        )),
        "alice/example/bob"
    );
}

// --- collection inside function bodies (published VM frames) ---

/// The same churn as [`CHURN`], inside a function body: the VM collects at
/// safepoints below the outermost frame when every frame on the way down
/// published its registers (an ordinary JS-to-JS call does).
const FN_CHURN: &str =
    "function churn() { for (var i = 0; i < 400000; i++) { var t = { k: i }; } return 'churned'; }";

#[test]
fn churn_inside_a_function_body_is_reclaimed() {
    let (v, live) = run_with_live(&format!(
        "{FN_CHURN}
         function outer() {{ return churn(); }}
         outer()"
    ));
    assert_eq!(v, "churned");
    assert!(
        verifying() || live < 100_000,
        "garbage made inside a function body was retained: {live} live objects"
    );
}

#[test]
fn caller_frames_keep_their_registers_across_a_collection() {
    // `held` lives only in `outer`'s register window (and a closure's captured
    // cell) while `churn` collects underneath it.
    assert_eq!(
        run(&format!(
            "{FN_CHURN}
             function outer() {{
               var held = {{ deep: {{ v: 'reg' }} }};
               var cell = {{ v: 'cell' }};
               var get = function () {{ return cell.v; }};
               var r = churn();
               return held.deep.v + '/' + get() + '/' + r;
             }}
             outer()"
        )),
        "reg/cell/churned"
    );
}

#[test]
fn a_suspended_vm_generator_frame_survives_collections_in_a_function() {
    // The generator's suspended registers live in its hidden state array; the
    // collection runs inside a function called between two resumptions.
    assert_eq!(
        run(&format!(
            "{FN_CHURN}
             function* g() {{ var held = {{ v: 'held' }}; yield 1; yield held.v; }}
             function drive() {{
               var it = g(); it.next();
               churn();
               return it.next().value;
             }}
             drive()"
        )),
        "held"
    );
}

// --- generational collection: young objects stored into old containers ---

#[test]
fn young_objects_stored_into_old_containers_survive_minor_collections() {
    // Every container is old (it survived the first collections) when a callee
    // — whose registers are gone by the next safepoint — stores a fresh object
    // into it, so only the write barrier keeps that object alive through the
    // minor collections the churn triggers before it is read back.
    assert_eq!(
        run(&format!(
            "var o = {{ x: null }}, a = [null], m = new Map(), s = new Set();
             var box = null; function setBox(v) {{ box = v; }}
             var p = new Promise(function () {{}}), pend = [];
             var sym = Symbol('k'), fnObj = function () {{}};
             {CHURN}
             function put(r) {{
               o.x = {{ r: r }}; a[0] = {{ r: r }}; m.set(r % 3, {{ r: r }});
               s.add({{ r: r }}); setBox({{ r: r }}); o[sym] = {{ r: r }};
               fnObj.extra = {{ r: r }}; pend.push(p.then(function () {{ return r; }}));
             }}
             var ok = true;
             for (var r = 0; r < 20; r++) {{
               put(r);
               for (var j = 0; j < 40000; j++) {{ var t = {{ j: j }}; }}
               ok = ok && o.x.r === r && a[0].r === r && m.get(r % 3).r === r
                  && box.r === r && o[sym].r === r && fnObj.extra.r === r;
             }}
             var total = 0; s.forEach(function (v) {{ total += v.r; }});
             ok && total === 190 && pend.length === 20"
        )),
        "true"
    );
}

#[test]
fn an_async_function_result_promise_survives_collections_in_its_body() {
    // The result promise lives only in a Rust local while the body runs — both
    // on the first call and after each resumption (the reaction that resumed
    // the frame has been dequeued, so nothing else references its controller).
    // Collections in the body must not free it before it settles.
    let program = Parser::parse_program(&format!(
        "{FN_CHURN}
         var log = [];
         async function f() {{
           churn();
           await null;
           churn();
           await using r = {{ async [Symbol.asyncDispose]() {{ churn(); log.push('disposed'); }} }};
           var i = 0;
           for (await using _ = {{ [Symbol.asyncDispose]() {{}} }}; i < 1; i++) churn();
           return 'done';
         }}
         f().then(function (v) {{ log.push(v); }});
         'scheduled'"
    ))
    .expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    let check = Parser::parse_program("log.join()").expect("parse");
    let v = interp.run(&check).expect("exec");
    assert_eq!(interp.realm().to_display_string(v), "disposed,done");
}

// --- collection inside resumed generator and async bodies ---

/// Runs `src` and returns `(rendered value, the heap's high-water mark)`:
/// with no collection inside a loop's body, the mark passes what that loop
/// allocated.
fn run_with_high_water(src: &str) -> (String, usize) {
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    let text = interp.realm().to_display_string(value);
    (text, interp.realm().heap_high_water())
}

/// A generator body that allocates 400k objects between two yields.
const GEN_CHURN: &str = "function* gchurn(held) {
       yield held.v;
       for (var i = 0; i < 400000; i++) { var t = { k: i }; }
       yield held.v + '/' + t.k;
     }";

#[test]
fn churn_inside_a_resumed_generator_body_is_reclaimed() {
    // Resumed by `next()`, by a `for-of` step (inside a function and at the
    // top level) and by a spread: the resumption publishes its caller, so the
    // body's own back-edges collect.
    let (v, peak) = run_with_high_water(&format!(
        "{GEN_CHURN}
         function viaNext() {{ var it = gchurn({{ v: 'a' }}); it.next(); return it.next().value; }}
         function viaForOf() {{ var out = []; for (var x of gchurn({{ v: 'b' }})) out.push(x); return out.join(); }}
         var top = [];
         for (var y of gchurn({{ v: 'c' }})) top.push(y);
         viaNext() + ' ' + viaForOf() + ' ' + top.join() + ' ' + [...gchurn({{ v: 'd' }})].join()"
    ));
    assert_eq!(v, "a/399999 b,b/399999 c,c/399999 d,d/399999");
    assert!(
        verifying() || peak < 200_000,
        "no collection ran inside a resumed generator body: {peak} objects at once"
    );
}

#[test]
fn resuming_frames_keep_their_registers_across_a_collection_in_the_body() {
    // `held` lives only in the caller's registers, `own` only in the
    // generator's (moved out of its frame cell for the run), and the spread's
    // gathered values only in the spread, while the body collects.
    assert_eq!(
        run("function* g(tag) {
               var own = { tag: tag, list: [] };
               for (var r = 0; r < 3; r++) {
                 for (var i = 0; i < 200000; i++) { var t = { k: i }; }
                 own.list.push({ r: r });
                 yield own.tag + own.list.length;
               }
             }
             function drive() {
               var held = { deep: { v: 'reg' } };
               var out = [];
               var it = g('n');
               for (var s = it.next(); !s.done; s = it.next()) out.push(s.value);
               for (var x of g('f')) out.push(x);
               return held.deep.v + ':' + out.join() + ':' + [...g('s')].join();
             }
             drive()"),
        "reg:n1,n2,n3,f1,f2,f3:s1,s2,s3"
    );
}

#[test]
fn churn_inside_resumed_async_bodies_is_reclaimed() {
    // An async function and an async generator allocating between
    // suspensions: their resumptions run as the collecting event loop's own
    // jobs, which may collect inside the body (the `for await` step resumes
    // the generator directly, publishing its caller).
    let program = Parser::parse_program(
        "var log = [];
         async function f(held) {
           await null;
           for (var i = 0; i < 400000; i++) { var t = { k: i }; }
           await null;
           return held.v + t.k;
         }
         async function* ag(held) {
           await null;
           for (var i = 0; i < 400000; i++) { var t = { k: i }; }
           yield held.v + t.k;
           for (var j = 0; j < 400000; j++) { var u = { k: j }; }
           yield held.v + u.k;
         }
         async function main() {
           log.push(await f({ v: 'f' }));
           for await (var x of ag({ v: 'g' })) log.push(x);
         }
         main();
         'scheduled'",
    )
    .expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    let peak = interp.realm().heap_high_water();
    let check = Parser::parse_program("log.join()").expect("parse");
    let v = interp.run(&check).expect("exec");
    assert_eq!(
        interp.realm().to_display_string(v),
        "f399999,g399999,g399999"
    );
    assert!(
        verifying() || peak < 200_000,
        "no collection ran inside resumed async bodies: {peak} objects at once"
    );
}

// --- collection inside generator bodies a host built-in drains ---

#[test]
fn churn_inside_a_generator_drained_by_a_builtin_is_reclaimed() {
    // `Array.from`, `new Set`, `Object.fromEntries` over a user iterator, an
    // iterator helper chain and `Promise.all` each drain a churning generator
    // under a root scope (`host_roots`), so its body's back-edges collect.
    let program = Parser::parse_program(&format!(
        "{GEN_CHURN}
         var log = [];
         function entries() {{ var it = gchurn({{ v: 'e' }}); return {{ [Symbol.iterator]() {{ return this; }}, next() {{ var s = it.next(); return {{ done: s.done, value: [s.value, 1] }}; }} }}; }}
         log.push(Array.from(gchurn({{ v: 'a' }})).join());
         log.push(Array.from(gchurn({{ v: 'm' }}), function (x) {{ return x + '!'; }}).join());
         log.push([...new Set(gchurn({{ v: 's' }}))].join());
         log.push(Object.keys(Object.fromEntries(entries())).join());
         log.push(gchurn({{ v: 'h' }}).map(function (x) {{ return x + '?'; }}).toArray().join());
         Promise.all(gchurn({{ v: 'p' }})).then(function (v) {{ log.push(v.join()); }});
         'scheduled'"
    ))
    .expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    let peak = interp.realm().heap_high_water();
    let check = Parser::parse_program("log.join(' ')").expect("parse");
    let v = interp.run(&check).expect("exec");
    assert_eq!(
        interp.realm().to_display_string(v),
        "a,a/399999 m!,m/399999! s,s/399999 e,e/399999 h?,h/399999? p,p/399999"
    );
    assert!(
        verifying() || peak < 200_000,
        "no collection ran inside a generator a built-in drained: {peak} objects at once"
    );
}

#[test]
fn a_builtin_draining_a_generator_keeps_what_it_holds_across_a_collection() {
    // What only the built-in's frame holds while the body collects: the
    // values gathered so far, the mapping function and its `this`, the
    // collection being filled, the reduce accumulator, the caller's
    // registers; and a built-in called by another one (`map(Object.fromEntries)`)
    // must not collect under the caller's unrooted state.
    assert_eq!(
        run("function* g(tag, n) {
               for (var r = 0; r < n; r++) {
                 for (var i = 0; i < 150000; i++) { var t = { k: i }; }
                 yield { tag: tag, r: r, box: [r] };
               }
             }
             function* pairs(tag) { for (var o of g(tag, 3)) yield [tag + o.r, o]; }
             function drive() {
               var held = { deep: { v: 'reg' } };
               var a = Array.from(g('a', 3), function (o) { return { s: this.p + o.tag + o.box[0] }; }, { p: '>' });
               var s = new Map(pairs('m'));
               var red = g('r', 3).reduce(function (acc, o) { return { n: acc.n + o.box[0] + 1 }; }, { n: 0 });
               var objs = [pairs('x'), pairs('y')].map(Object.fromEntries);
               return held.deep.v + ':' + a.map(function (x) { return x.s; }).join() + ':' +
                 s.get('m2').box[0] + ':' + red.n + ':' + objs.map(function (o) { return o.x2 ? o.x2.tag : o.y2.tag; }).join();
             }
             drive()"),
        "reg:>a0,>a1,>a2:2:6:x,y"
    );
}

#[test]
fn old_containers_storing_numbers_then_young_objects_keep_them() {
    // Old Maps, Sets and arrays first only count into numbers (the precise
    // barrier records nothing for them), then take young objects — as a
    // replaced value, an appended entry, a pushed or written element, or a
    // value stored while a live iterator walks the map — that only they
    // reference across the collections that follow.
    assert_eq!(
        run(&format!(
            "var m = new Map(); var s = new Set(); var a = [];
             for (var i = 0; i < 100; i++) {{ m.set('k' + i, i); s.add(i); a.push(i); }}
             {CHURN}
             for (var r = 0; r < 3; r++) {{
               for (var i = 0; i < 100; i++) {{ m.set('k' + i, m.get('k' + i) + 1); a[i] = a[i] + 1; }}
               m.set('k7', {{ v: 'replaced' + r }});
               m.set('new' + r, {{ v: 'appended' + r }});
               s.add({{ v: 'added' + r }});
               a.push({{ v: 'pushed' + r }});
               a[3] = {{ v: 'written' + r }};
               for (var e of m) {{ if (e[0] === 'k9') m.set('k9', {{ v: 'iter' + r }}); }}
               {CHURN}
             }}
             var n = 0; s.forEach(function (x) {{ if (typeof x === 'object') n++; }});
             [m.get('k7').v, m.get('new2').v, m.get('k9').v, n, a[a.length - 1].v, a[3].v, m.get('k50')].join()"
        )),
        "replaced2,appended2,iter2,3,pushed2,written2,53"
    );
}

// --- collection with host functions registered (`gc`, "Host functions") ---

/// A `Drop` counter for native state: its finalizer.
struct Finalized(alloc::rc::Rc<core::cell::Cell<usize>>, usize);

impl Drop for Finalized {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}

/// An interpreter with a few host functions registered: `keep(v)` persists
/// `v` (returning the slot), `kept(slot)` reads it back, `pair(a, b)` builds
/// `[{ first: b }, a]`, `times(f, n)` collects fresh objects and `f(0..n)`
/// into an array (holding every one in a Rust `Vec` across the calls), and
/// `wrap(n)` / `unwrap(o)` attach / read native state whose finalizer counts
/// into `finalized`.
fn host_interp(finalized: &alloc::rc::Rc<core::cell::Cell<usize>>) -> Interp {
    use crate::nanbox::NanBox;
    let mut interp = Interp::new();
    interp.register_global_fn("keep", 1, |cx, _t, args| {
        let v = args.first().copied().unwrap_or(NanBox::undefined());
        let slot = cx.persist(v);
        Ok(cx.number(f64::from(slot)))
    });
    interp.register_global_fn("kept", 1, |cx, _t, args| {
        let i = cx.to_number(args.first().copied().unwrap_or(NanBox::undefined()))?;
        Ok(cx.persistent(i as u32))
    });
    interp.register_global_fn("pair", 2, |cx, _t, args| {
        let a = args.first().copied().unwrap_or(NanBox::undefined());
        let b = args.get(1).copied().unwrap_or(NanBox::undefined());
        let o = cx.new_object();
        cx.set(o, "first", b);
        Ok(cx.new_array(alloc::vec![o, a]))
    });
    interp.register_global_fn("times", 2, |cx, _t, args| {
        let f = args.first().copied().unwrap_or(NanBox::undefined());
        let n = cx.to_number(args.get(1).copied().unwrap_or(NanBox::undefined()))? as usize;
        let mut out = alloc::vec::Vec::new();
        for i in 0..n {
            let fresh = cx.new_object();
            cx.set(fresh, "i", NanBox::number(i as f64));
            out.push(fresh);
            out.push(cx.call(f, NanBox::undefined(), &[NanBox::number(i as f64)])?);
        }
        Ok(cx.new_array(out))
    });
    let fc = finalized.clone();
    interp.register_global_fn("wrap", 1, move |cx, _t, args| {
        let n = cx.to_number(args.first().copied().unwrap_or(NanBox::undefined()))?;
        let o = cx.new_object();
        cx.set_native_state(o, Finalized(fc.clone(), n as usize));
        Ok(o)
    });
    interp.register_global_fn("unwrap", 1, |cx, _t, args| {
        let o = args.first().copied().unwrap_or(NanBox::undefined());
        let n = cx.native_state::<Finalized>(o).map_or(-1.0, |f| f.1 as f64);
        Ok(cx.number(n))
    });
    interp
}

/// Runs `src` on `interp`, rendering the completion value.
fn run_on(interp: &mut Interp, src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    // (The AST must outlive the interpreter: closures it made may run later.)
    let program: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
    let v = interp.run(program).expect("exec");
    interp.realm().to_display_string(v)
}

#[test]
fn registered_host_functions_do_not_stop_collection() {
    let fin = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = host_interp(&fin);
    // The loop calls host functions too: their results are garbage at once.
    let v = run_on(
        &mut interp,
        &format!("{CHURN} for (var j = 0; j < 20000; j++) pair({{ j: j }}, j); 'done'"),
    );
    assert_eq!(v, "done");
    let live = interp.realm().object_count();
    assert!(
        verifying() || live < 100_000,
        "garbage was retained with host functions registered: {live} live objects"
    );
}

#[test]
fn host_persisted_values_survive_collections() {
    let fin = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = host_interp(&fin);
    // Each persisted object is reachable *only* through its persistent slot:
    // the script keeps nothing but the slot numbers.
    let v = run_on(
        &mut interp,
        "var slots = [];
         for (var i = 0; i < 200; i++)
           slots.push(keep({ v: i, inner: { s: 'n' + i }, arr: [i, i * 2] }));
         slots.join()",
    );
    let slots: alloc::vec::Vec<u32> = v.split(',').map(|s| s.parse().expect("slot")).collect();
    assert_eq!(slots.len(), 200);
    // Collect many times, minor and full, in separate runs and inside one.
    for _ in 0..3 {
        run_on(&mut interp, &format!("{CHURN} 0"));
    }
    let v = run_on(
        &mut interp,
        &format!(
            "var bad = 0;
             for (var k = 0; k < 4; k++) {{
               {CHURN}
               var o = kept(slots[k]);
               if (o.v !== k || o.inner.s !== 'n' + k || o.arr[1] !== k * 2) bad++;
             }}
             for (var k = 0; k < slots.length; k++) {{
               var o = kept(slots[k]);
               if (o.v !== k || o.inner.s !== 'n' + k || o.arr[1] !== k * 2) bad++;
             }}
             bad"
        ),
    );
    assert_eq!(v, "0");
    // The host reads them directly too.
    for (k, &slot) in slots.iter().enumerate() {
        let o = interp.persistent(slot).expect("persisted");
        let got = interp.with_ctx(|cx| cx.get(o, "v").ok().and_then(|n| n.as_number()));
        assert_eq!(got, Some(k as f64));
    }
    // Released, a value stops being a root (and the slot reads `None`).
    for &slot in &slots {
        interp.release_persistent(slot);
    }
    assert!(interp.persistent(slots[0]).is_none());
    run_on(&mut interp, &format!("{CHURN} 0"));
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

#[test]
fn values_a_host_call_holds_across_reentry_survive() {
    // `times` keeps every object it made and every callback result in a Rust
    // `Vec` while the callbacks allocate heavily: nothing collects under a
    // host frame, so all of them are intact afterwards.
    let fin = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = host_interp(&fin);
    let v = run_on(
        &mut interp,
        "var r = times(function (i) {
                   for (var z = 0; z < 30000; z++) { var t = { z: z }; }
                   return { got: i, tail: t.z };
                 }, 8);
         var ok = r.length === 16;
         for (var i = 0; i < 8; i++)
           ok = ok && r[2 * i].i === i && r[2 * i + 1].got === i && r[2 * i + 1].tail === 29999;
         ok",
    );
    assert_eq!(v, "true");
    // A host function called from a generator a built-in drains (the root
    // scope path, whose nested runs may collect) re-entering JS the same way.
    let v = run_on(
        &mut interp,
        "function* g() {
           for (var i = 0; i < 6; i++) {
             var r = times(function (j) {
               for (var z = 0; z < 30000; z++) { var t = { z: z }; }
               return { j: j, i: i };
             }, 3);
             yield r[5].j + r[5].i + r[4].i;
           }
         }
         Array.from(g()).join()",
    );
    assert_eq!(v, "4,5,6,7,8,9");
    // And collection resumes once the host call has returned.
    run_on(&mut interp, &format!("{CHURN} 0"));
    let live = interp.realm().object_count();
    assert!(verifying() || live < 100_000, "{live} live objects");
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

#[test]
fn native_state_finalizer_runs_at_collection_not_teardown() {
    let fin = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = host_interp(&fin);
    let v = run_on(
        &mut interp,
        &format!(
            "var held = wrap(7);
             // (In a function: a top-level loop's last value is the script's
             // completion value, which stays live.)
             (function () {{ for (var i = 0; i < 50; i++) wrap(i); }})();
             {CHURN}
             unwrap(held)"
        ),
    );
    assert_eq!(v, "7");
    // The 50 dropped wrappers were finalized by a collection, with the
    // interpreter still alive; the held one was not.
    assert_eq!(fin.get(), 50, "finalizers run by the collector");
    // `held` is old by now, and minor collections presume old objects
    // alive: growing the heap past the full-collection limit (a big live
    // array, then dropped) makes the next collection a full one.
    let v = run_on(
        &mut interp,
        &format!(
            "held = null;
             var big = []; for (var i = 0; i < 300000; i++) big.push({{ i: i }});
             big = null;
             {CHURN} 0"
        ),
    );
    assert_eq!(v, "0");
    assert_eq!(fin.get(), 51, "the last wrapper, once unreachable");
    drop(interp);
    assert_eq!(fin.get(), 51);
}

// --- scoped host functions: collection inside a long host call (`HostScope`) ---

/// An interpreter with scoped host functions: `pump(f, n)` calls `f(i)` for
/// `i` in `0..n` (each call in a nested scope), checking every result, while
/// holding values it made before the loop, its arguments, and every
/// [`keep_every`]th result; it records the most live objects it saw into `peak` and
/// returns a summary of what it held, re-read after the loop.
/// How often `pump` keeps a result: every 100,000th, or every 1,000th under
/// `KATAAN_GC_VERIFY` (whose kept-alive swept objects make a million calls
/// with a tiny trigger quadratic), with the call counts scaled to match.
fn keep_every() -> usize {
    if verifying() { 1_000 } else { 100_000 }
}

fn scoped_interp(peak: &alloc::rc::Rc<core::cell::Cell<usize>>) -> Interp {
    use super::{HostScope, Local};
    let mut interp = Interp::new();
    let pk = peak.clone();
    interp.register_global_scoped_fn("pump", 2, move |s, _this, args| {
        let f = args.first().copied().unwrap_or(s.undefined());
        let n = match args.get(1) {
            Some(&v) => s.to_number(v)? as usize,
            None => 0,
        };
        // Held across every call: an object graph, a string, an array of kept
        // results, and the arguments themselves.
        let held = s.new_object();
        let tag = s.string("held-tag");
        s.set(held, "tag", tag);
        let one = s.number(1.0);
        let x = s.string("x".repeat(40).as_str());
        let inner = s.new_array(&[one, x]);
        s.set(held, "inner", inner);
        let kept = s.new_array(&[]);
        let mut bad = 0usize;
        for i in 0..n {
            let r = s.scope_escape(|s: &mut HostScope<'_>| {
                let arg = s.number(i as f64);
                let undef = s.undefined();
                let r = s.call(f, undef, &[arg])?;
                let got = s.get(r, "i")?;
                Ok(s.boolean(got.as_number() == Some(i as f64)))
            })?;
            if r.as_boolean() != Some(true) {
                bad += 1;
            }
            if i % keep_every() == 0 {
                // Keep this one (called again: the nested scope's is gone).
                let arg = s.number(i as f64);
                let undef = s.undefined();
                let v = s.call(f, undef, &[arg])?;
                let len = s.array_len(kept).unwrap_or(0);
                s.array_set(kept, len, v);
                pk.set(pk.get().max(s.live_objects()));
            }
        }
        // Everything held is intact (and the slots did not pile up).
        let tag = s.get(held, "tag")?;
        let tag = s.to_string(tag)?;
        let inner = s.get(held, "inner")?;
        let x = s.array_get(inner, 1);
        let x = s.to_string(x)?;
        let mut kept_ok = 0;
        for k in 0..s.array_len(kept).unwrap_or(0) {
            let v = s.array_get(kept, k);
            let i = s.get(v, "i")?;
            let sv = s.get(v, "s")?;
            let sv = s.to_string(sv)?;
            let want = k * keep_every();
            if i.as_number() == Some(want as f64) && sv == format!("v{want}") {
                kept_ok += 1;
            }
        }
        let still_callable = s.is_callable(f);
        let summary = format!(
            "{tag},{},{bad},{kept_ok},{still_callable},{}",
            x.len(),
            s.slots()
        );
        Ok(s.string(&summary))
    });
    // `twice(f, x)`: `f(f(x))`, through `scope_escape`.
    interp.register_global_scoped_fn("twice", 2, |s, _this, args| {
        let (f, x) = (args[0], args[1]);
        let undef = s.undefined();
        let once = s.scope_escape(|s| s.call(f, undef, &[x]))?;
        s.call(f, undef, &[once])
    });
    interp.register_global_scoped_constructor("Box2", 1, |s, this, args| {
        let v = args.first().copied().unwrap_or(s.undefined());
        s.set(this, "v", v);
        if v.is_null() {
            return Err(s.type_error("null box"));
        }
        Ok(s.undefined())
    });
    interp.register_global_scoped_fn("make", 2, |s, _this, args| {
        let (c, v) = (args[0], args[1]);
        s.construct(c, &[v])
    });
    interp.register_global_scoped_fn(
        "boom",
        0,
        |_s, _this, _args| -> Result<Local<'_>, Local<'_>> {
            panic!("scoped host function panics")
        },
    );
    interp
}

#[test]
fn scoped_host_function_collects_while_it_loops_calling_js() {
    let peak = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = scoped_interp(&peak);
    // A million calls, each allocating an object and a string: 2M heap cells
    // if nothing were collected before `pump` returns (it holds ~17k at most).
    let k = keep_every();
    let v = run_on(
        &mut interp,
        &format!(
            "pump(function (i) {{ return {{ i: i, s: 'v' + i }}; }}, {})",
            10 * k
        ),
    );
    assert_eq!(v, "held-tag,40,0,10,true,39");
    assert!(
        verifying() || peak.get() < 300_000,
        "the host call's callees were not collected: peak {} live objects",
        peak.get()
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    // From a callback a built-in calls (relayed to), and from inside
    // another scoped call.
    let v = run_on(
        &mut interp,
        &format!(
            "var out = [];
             [3, 4].forEach(function (k) {{
               out.push(pump(function (i) {{ return {{ i: i, s: 'v' + i, k: k }}; }}, {}));
             }});
             out.push(twice(function (x) {{
               return pump(function (i) {{ return {{ i: i, s: 'v' + i }}; }}, {}) + '|' + x;
             }}, 'a'));
             out.join(';')",
            k + k / 2 + 1,
            k + 1
        ),
    );
    assert_eq!(
        v,
        "held-tag,40,0,2,true,15;held-tag,40,0,2,true,15;\
         held-tag,40,0,2,true,15|held-tag,40,0,2,true,15|a"
    );
    assert!(
        verifying() || peak.get() < 300_000,
        "peak {} live objects",
        peak.get()
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

#[test]
fn scoped_host_functions_construct_throw_and_unwind() {
    let peak = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let mut interp = scoped_interp(&peak);
    let v = run_on(
        &mut interp,
        "var b = new Box2(5);
         var r = [b.v, b instanceof Box2, make(Box2, 'm').v];
         try { new Box2(null); } catch (e) { r.push(e instanceof TypeError, e.message); }
         try { make(Box2, null); } catch (e) { r.push(e.message); }
         try { twice(function (x) { throw new RangeError('in ' + x); }, 'cb'); } catch (e) { r.push(e.message); }
         try { boom(); } catch (e) { r.push(e.message); }
         function C(x) { this.x = x; for (var z = 0; z < 50000; z++) { var t = { z: z }; } }
         r.push(make(C, 9).x, twice(function (x) { return x + 1; }, 1));
         r.join()",
    );
    assert_eq!(
        v,
        "5,true,m,true,null box,null box,in cb,host function panicked,9,3"
    );
    // A panicking scoped call left no slots or root-scope state behind.
    let hr = &interp.realm().host_roots;
    assert!(hr.handles.is_empty() && hr.vals.is_empty() && hr.scope == 0);
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

#[test]
fn new_of_a_scoped_host_constructor_collects_inside() {
    let peak = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let pk = peak.clone();
    let mut interp = Interp::new();
    // `new Pump(f, n)`: stores a fresh object on `this`, calls `f(i)` n
    // times, then checks what it stored survived.
    interp.register_global_scoped_constructor("Pump", 2, move |s, this, args| {
        let (f, n) = (args[0], s.to_number(args[1])? as usize);
        let kept = s.new_object();
        let tag = s.string("kept");
        s.set(kept, "tag", tag);
        s.set(this, "kept", kept);
        let undef = s.undefined();
        for i in 0..n {
            let ok = s.scope(|s| {
                let arg = s.number(i as f64);
                s.call(f, undef, &[arg]).is_ok()
            });
            if !ok {
                return Err(s.error("callee threw"));
            }
            if i % 1000 == 0 {
                pk.set(pk.get().max(s.live_objects()));
            }
        }
        s.set(this, "n", args[1]);
        Ok(s.undefined())
    });
    // (Ctx-flavoured `register_rooted_fn`, as the C ABI registers callbacks:
    // a closure holding only persistent slots across `call_rooted`.)
    let pk = peak.clone();
    interp.with_ctx(|cx| {
        let pump2 = cx.register_rooted_fn("pump2", 2, false, move |cx, _this, args| {
            let f = cx.persist(args[0]);
            let n = cx.to_number(args[1])? as usize;
            let held = cx.new_object();
            let tag = cx.string("held");
            cx.set(held, "tag", tag);
            let held = cx.persist(held);
            for i in 0..n {
                let callee = cx.persistent(f);
                cx.call_rooted(
                    callee,
                    crate::nanbox::NanBox::undefined(),
                    &[crate::nanbox::NanBox::number(i as f64)],
                )?;
                if i % 1000 == 0 {
                    pk.set(pk.get().max(cx.interp.realm.object_count()));
                }
            }
            let held = cx.persistent(held);
            cx.release_persistent(f);
            cx.get(held, "tag")
        });
        let g = cx.global();
        cx.set(g, "pump2", pump2);
    });
    let n = keep_every();
    let v = run_on(
        &mut interp,
        &format!(
            "var p = new Pump(function (i) {{ return {{ i: i, s: 'v' + i }}; }}, {n});
             [p instanceof Pump, p.kept.tag, p.n,
              pump2(function (i) {{ return {{ i: i, s: 'v' + i }}; }}, {n})].join()"
        ),
    );
    assert_eq!(v, format!("true,kept,{n},held"));
    assert!(
        verifying() || peak.get() < 100_000,
        "the host constructor's callees were not collected: peak {} live objects",
        peak.get()
    );
    assert!(interp.realm().host_roots.handles.is_empty());
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

#[test]
fn with_scope_reads_and_builds_values_at_top_level() {
    let mut interp = Interp::new();
    let slot = interp.with_scope(|s| {
        let o = s.new_object();
        let name = s.string("kept");
        s.set(o, "name", name);
        let n = s.number(2.5);
        let arr = s.new_array(&[o, n]);
        let first = s.array_get(arr, 0);
        assert!(s.is_array(arr) && s.strict_equals(o, first));
        assert_eq!(s.slots(), 4);
        s.scope(|inner| {
            let tmp = inner.new_object();
            assert_eq!(inner.slots(), 1);
            assert!(!inner.strict_equals(tmp, o));
        });
        assert_eq!(s.slots(), 4);
        s.persist(arr)
    });
    assert!(interp.realm().host_roots.handles.is_empty());
    let v = run_on(&mut interp, &format!("{CHURN} 0"));
    assert_eq!(v, "0");
    let got = interp.with_scope(|s| {
        let a = s.persistent(slot);
        let o = s.array_get(a, 0);
        let name = s.get(o, "name").expect("name");
        let name = s.to_string(name).expect("string");
        let n = s.array_get(a, 1).as_number();
        format!("{name},{n:?}")
    });
    assert_eq!(got, "kept,Some(2.5)");
}

/// An interpreter with `nested(src)`: a host function that runs `src` as a
/// script of its own from inside the call, as the CLI host runs a lazily
/// installed global's prelude or a bundled module `require` loads.
#[cfg(feature = "host")]
fn nested_run_interp() -> Interp {
    use crate::nanbox::NanBox;
    let mut interp = Interp::new();
    let f = interp.register_fn("nested", 1, |cx, _this, args| {
        let src = args.first().copied().unwrap_or(NanBox::undefined());
        let src = cx.to_string(src)?;
        let program = Parser::parse_program(&src).expect("parse");
        let program: &'static crate::ast::Program =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
        cx.interp_mut()
            .run(program)
            .map_err(|_| NanBox::undefined())
    });
    // `nestedRooted(src)`: the same run through `run_rooted`, the closure
    // holding nothing across it (it reads its argument first).
    let rooted = interp.register_fn("nestedRooted", 1, |cx, _this, args| {
        let src = args.first().copied().unwrap_or(NanBox::undefined());
        let src = cx.to_string(src)?;
        let program = Parser::parse_program(&src).expect("parse");
        let program: &'static crate::ast::Program =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
        let interp = cx.interp_mut();
        interp
            .run_rooted(program, &[])
            .map_err(|e| interp.exec_error_value(e))
    });
    // `nestedScoped(src)`: a scoped host function running `src`, holding an
    // object graph of its own (locals) across the run; returns the run's
    // completion value and the graph's tag, read back afterwards.
    interp.register_global_scoped_fn("nestedScoped", 1, |s, _this, args| {
        let src = args.first().copied().unwrap_or(s.undefined());
        let held = s.new_object();
        let tag = s.string("held");
        let inner = s.new_array(&[tag]);
        s.set(held, "inner", inner);
        let src = s.to_string(src)?;
        let program = Parser::parse_program(&src).expect("parse");
        let program: &'static crate::ast::Program =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
        let v = s.run_script(program)?;
        let v = s.to_string(v)?;
        let inner = s.get(held, "inner")?;
        let tag = s.array_get(inner, 0);
        let tag = s.to_string(tag)?;
        Ok(s.string(&format!("{v}/{tag}")))
    });
    interp.with_ctx(|cx| {
        let g = cx.global();
        cx.set_property(g, "nested", f).expect("define nested");
        cx.set_property(g, "nestedRooted", rooted)
            .expect("define nestedRooted");
    });
    interp
}

/// The ways [`nested_run_interp`] runs a script from inside a call: the
/// plain run (never collects) and the two that may (`Interp::run_rooted`,
/// `HostScope::run_script`).
#[cfg(feature = "host")]
const NESTED_RUNS: [&str; 3] = ["nested", "nestedRooted", "nestedScoped"];

/// A script run from inside a call is not the outermost run: it may not
/// collect, as the activations below it are invisible to its safepoints.
/// Here the run is reached from an async function resumed by a job of an
/// event loop that does not collect (the CLI host's): the resumed frame's
/// context is not linked for collection, so its frame cell and registers
/// were held by nothing a collection saw. A collection in the nested run
/// freed the frame cell, and the function faulted at its next `await`
/// ("bytecode VM fault").
///
/// A rooted run (`Interp::run_rooted`, `HostScope::run_script`) from the same
/// places must not collect either: the crossing below it is not linked.
#[cfg(feature = "host")]
#[test]
fn a_nested_script_run_does_not_collect_the_frames_below_it() {
    use crate::nanbox::NanBox;
    // How the body reaches the nested run: directly, and through the
    // activations of a constructor, a getter and a promise executor between.
    for (i, reach) in [
        "nested(CHURN)",
        "new C()",
        "o.g",
        "new Promise(function (r) { o.g; r(); })",
    ]
    .iter()
    .enumerate()
    {
        for run in NESTED_RUNS {
            let reach = reach.replace("nested(", &format!("{run}("));
            let mut interp = nested_run_interp();
            run_on(
                &mut interp,
                &format!(
                    "var CHURN = {CHURN:?};
                 class C {{ constructor() {{ {run}(CHURN); }} }}
                 var o = {{ get g() {{ return new C(); }} }};
                 var out = 'pending', go;
                 async function f() {{
                   await new Promise(function (r) {{ go = r; }});
                   var keep = {{ v: 42 }};
                   {reach};
                   await null;
                   return keep.v;
                 }}
                 f().then(function (v) {{ out = v; }}, function (e) {{ out = 'threw ' + e; }});
                 0"
                ),
            );
            // Settle the awaited promise from the host, then run the jobs as a
            // loop that does not collect itself.
            interp.with_ctx(|cx| {
                let g = cx.global();
                let go = cx.get(g, "go").expect("go");
                cx.call(go, NanBox::undefined(), &[]).expect("settle");
            });
            interp.run_event_loop().expect("jobs");
            // (Allocation that would reuse a wrongly freed slot.)
            run_on(&mut interp, &format!("{CHURN} 0"));
            assert_eq!(run_on(&mut interp, "out"), "42", "case {i}: {reach}");
            assert_eq!(interp.realm().gc_verify_hits(), 0, "case {i}: {reach}");
        }
    }
}

/// The CHURN script with a completion value, for a nested run.
#[cfg(feature = "host")]
fn churn_script() -> String {
    format!("{CHURN} 'ran'")
}

/// A rooted nested run (a script a host function runs from inside its call
/// through `Interp::run_rooted` or `HostScope::run_script`, as a bundled
/// module `require` loads) collects its own garbage: a module body
/// allocating heavily, run from a function, stays bounded. Everything below
/// it survives: the caller's registers, a suspended generator, a pending
/// promise's reaction, the scoped function's own locals. A plain nested
/// run still never collects (the contrast that shows the bound is the
/// collector's work).
#[cfg(feature = "host")]
#[test]
fn a_rooted_nested_run_collects_its_garbage() {
    for run in NESTED_RUNS {
        let mut interp = nested_run_interp();
        run_on(
            &mut interp,
            &format!(
                "var CHURN = {:?};
                 var log = [];
                 function* gen(o) {{ yield o.v; yield o.v + 1; }}
                 function load(tag) {{
                   var keep = {{ v: 42, deep: [{{ s: tag }}] }};
                   var it = gen({{ v: 7 }});
                   it.next();
                   var p = Promise.resolve({{ w: 'job' }});
                   p.then(function (x) {{ log.push(x.w + keep.v); }});
                   var r = {run}(CHURN);
                   return [r, keep.v, keep.deep[0].s, it.next().value].join();
                 }}
                 var out = load('a') + ';' + load('b');
                 0",
                churn_script()
            ),
        );
        let peak = interp.realm().heap_high_water();
        let ran = if run == "nestedScoped" {
            "ran/held"
        } else {
            "ran"
        };
        assert_eq!(
            run_on(&mut interp, "out + ';' + log.join()"),
            format!("{ran},42,a,8;{ran},42,b,8;job42,job42"),
            "{run}"
        );
        assert_eq!(interp.realm().gc_verify_hits(), 0, "{run}");
        if verifying() {
            continue;
        }
        if run == "nested" {
            assert!(peak > 400_000, "{run}: {peak} objects at once");
        } else {
            assert!(
                peak < 200_000,
                "{run}: no collection ran inside the nested run: {peak} objects at once"
            );
        }
    }
}

/// A rooted nested run below an async function's resumed frame — resumed
/// by the outermost run's own event loop, which collects — collects, and
/// the awaiting frame (its frame cell, its registers) survives into its
/// next `await`: the reproducer of the fix that made nested runs never
/// collect, with collection back on.
#[cfg(feature = "host")]
#[test]
fn a_rooted_nested_run_keeps_an_awaiting_async_frame() {
    for (i, reach) in [
        "nested(CHURN)",
        "new C()",
        "o.g",
        "new Promise(function (r) { o.g; r(); })",
    ]
    .iter()
    .enumerate()
    {
        for run in NESTED_RUNS {
            let reach = reach.replace("nested(", &format!("{run}("));
            let mut interp = nested_run_interp();
            run_on(
                &mut interp,
                &format!(
                    "var CHURN = {:?};
                     class C {{ constructor() {{ {run}(CHURN); }} }}
                     var o = {{ get g() {{ return new C(); }} }};
                     var out = 'pending';
                     async function f() {{
                       await null;
                       var keep = {{ v: 42 }};
                       {reach};
                       await null;
                       return keep.v;
                     }}
                     f().then(function (v) {{ out = v; }}, function (e) {{ out = 'threw ' + e; }});
                     0",
                    churn_script()
                ),
            );
            // (A rooted run collected under the awaiting frame — through
            // the constructor, getter and executor between too.)
            let peak = interp.realm().heap_high_water();
            assert!(
                verifying() || (run == "nested") == (peak > 400_000),
                "case {i}: {reach}: {peak} objects at once"
            );
            run_on(&mut interp, &format!("{CHURN} 0"));
            assert_eq!(run_on(&mut interp, "out"), "42", "case {i}: {reach}");
            assert_eq!(interp.realm().gc_verify_hits(), 0, "case {i}: {reach}");
        }
    }
}

/// A rooted nested run started from a host function the embedder called at
/// the top (no VM frame below, the closure's own frame the caller) does not
/// collect: nothing vouches for the closure's Rust frame.
#[cfg(feature = "host")]
#[test]
fn a_rooted_run_from_a_top_level_host_call_does_not_collect() {
    use crate::nanbox::NanBox;
    let mut interp = nested_run_interp();
    run_on(&mut interp, "0");
    let before = interp.realm().heap_high_water();
    interp.with_ctx(|cx| {
        let g = cx.global();
        let f = cx.get(g, "nestedRooted").expect("nestedRooted");
        let src = cx.string(&churn_script());
        let r = cx.call(f, NanBox::undefined(), &[src]).expect("runs");
        assert_eq!(cx.to_string(r).expect("string"), "ran");
    });
    let peak = interp.realm().heap_high_water();
    assert!(
        verifying() || peak >= before + 400_000,
        "a run nothing vouched for collected: {before} -> {peak}"
    );
}

/// A straight-line script (no loop, so no back-edge safepoint: a lazily
/// installed global's prelude, a bundled module's body) run rooted from a
/// function collects once its body has returned, before its jobs run: its
/// completion value, its own pending promise jobs and everything below the
/// run survive. A plain nested run still does not collect.
#[cfg(feature = "host")]
#[test]
fn a_rooted_straight_line_run_collects_at_its_end() {
    use crate::nanbox::NanBox;
    let mut body = String::from("var __nl = typeof __nl === 'number' ? __nl + 1 : 1;\n");
    for i in 0..400 {
        body.push_str(&format!("({{ s: 'x' + {i}, t: [{i}] }});\n"));
    }
    body.push_str(
        "Promise.resolve({ q: 'job' + __nl }).then(function (x) { __jobs.push(x.q); });\n\
         ({ done: 'end' + __nl })",
    );
    for run in NESTED_RUNS {
        let mut interp = nested_run_interp();
        let probe = interp.register_fn("gcCount", 0, |cx, _this, _args| {
            Ok(NanBox::number(f64::from(
                cx.interp_mut().realm().gc_cycle_count(),
            )))
        });
        interp.with_ctx(|cx| {
            let g = cx.global();
            cx.set_property(g, "gcCount", probe)
                .expect("define gcCount");
        });
        run_on(
            &mut interp,
            &format!(
                "var BODY = {body:?};
                 var __jobs = [], ran = 0;
                 function load(tag) {{
                   var keep = {{ v: 42, deep: [{{ s: tag }}] }};
                   var before = gcCount();
                   var r = {run}(BODY);
                   ran += gcCount() - before;
                   return [typeof r === 'string' ? r : r.done, keep.v, keep.deep[0].s].join();
                 }}
                 var out = load('a') + ';' + load('b');
                 0"
            ),
        );
        interp.realm_mut().pin_gc_threshold(64);
        let out = run_on(&mut interp, "out = load('c') + ';' + load('d'); 0");
        assert_eq!(out, "0", "{run}");
        let got = run_on(&mut interp, "out + '|' + __jobs.join()");
        let want_out = if run == "nestedScoped" {
            "[object Object]/held,42,c;[object Object]/held,42,d"
        } else {
            "end3,42,c;end4,42,d"
        };
        assert_eq!(got, format!("{want_out}|job1,job2,job3,job4"), "{run}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "{run}");
        let ran = run_on(&mut interp, "ran");
        if run == "nested" {
            assert_eq!(ran, "0", "{run}: a plain nested run collected");
        } else {
            assert_ne!(ran, "0", "{run}: no collection at the run's end");
        }
    }
}

/// Nor does a nested run drain the job queue: a promise job queued before
/// it runs after the code that made the call, not in the middle of it.
#[cfg(feature = "host")]
#[test]
fn a_nested_script_run_leaves_pending_jobs_queued() {
    let mut interp = nested_run_interp();
    run_on(
        &mut interp,
        "var log = [];
         Promise.resolve().then(function () { log.push('job'); });
         nested('1 + 1');
         log.push('sync');
         0",
    );
    assert_eq!(run_on(&mut interp, "log.join()"), "sync,job");
}

/// A script run from a host function the embedder called (no VM activation
/// below it, the host function's own Rust frame the only caller) is nested
/// too: it leaves the jobs queued for the embedder's loop.
#[cfg(feature = "host")]
#[test]
fn a_script_run_from_a_host_call_at_the_top_is_nested() {
    use crate::nanbox::NanBox;
    let mut interp = nested_run_interp();
    run_on(
        &mut interp,
        "var log = [];
         function queue() { Promise.resolve().then(function () { log.push('job'); }); }
         0",
    );
    interp.with_ctx(|cx| {
        let g = cx.global();
        let queue = cx.get(g, "queue").expect("queue");
        cx.call(queue, NanBox::undefined(), &[]).expect("queue");
        let nested = cx.get(g, "nested").expect("nested");
        let src = cx.string("log.push('nested')");
        cx.call(nested, NanBox::undefined(), &[src])
            .expect("nested");
    });
    interp.run_event_loop().expect("jobs");
    assert_eq!(run_on(&mut interp, "log.join()"), "nested,job");
}

// --- created realms (`ShadowRealm`; `node:vm` contexts in `host::gc_tests`) ---

/// A program that keeps a `ShadowRealm` alive still collects (it never did
/// once a second realm existed), and everything that crosses the boundary
/// survives the collections around it: the realm's own global state, the
/// wrapped functions the caller keeps and calls later, the objects the
/// realm's code builds and keeps, the realm's intrinsics.
#[test]
fn collection_goes_on_while_a_shadow_realm_lives() {
    let (v, live) = run_with_live(&format!(
        "var sr = new ShadowRealm();
         sr.evaluate('var store = []; globalThis.tag = \"in\";');
         var push = sr.evaluate('(function (x) {{ store.push({{ x: x, a: [x] }}); return store.length; }})');
         var get = sr.evaluate('(function (i) {{ return store[i].x + store[i].a[0]; }})');
         var proto = sr.evaluate('(function () {{ return Object.getPrototypeOf([]) === Array.prototype; }})');
         push(1);
         {CHURN}
         push(2);
         {CHURN}
         [push(3), get(0), get(1), sr.evaluate('tag + store.length'),
          typeof globalThis.tag, proto(), sr.evaluate('[1, 2].map(function (x) {{ return x * 2; }}).join(\"-\")')].join()"
    ));
    assert_eq!(v, "3,2,4,in3,undefined,true,2-4");
    assert!(
        verifying() || live < 100_000,
        "garbage retained beside a ShadowRealm: {live} live objects"
    );
}

/// Realms nothing reaches are freed: a loop making `ShadowRealm`s (each
/// with state of its own) keeps only the realms still referenced — through
/// the instance or a wrapped function — and the heap stays bounded, where
/// every realm (its whole set of built-ins) used to stay for good.
#[test]
fn unreachable_shadow_realms_are_freed() {
    let n = if cfg!(debug_assertions) { 300 } else { 2_000 };
    let program = Parser::parse_program(&format!(
        "var kept = [], realms = [];
         function make(i) {{
           var sr = new ShadowRealm();
           var f = sr.evaluate('var n = ' + i + '; var o = {{ v: n }}; (function () {{ return o.v; }})');
           if (i % 100 === 0) kept.push(f);
           if (i % 250 === 0) realms.push(sr);
         }}
         for (var i = 0; i < {n}; i++) make(i);
         {CHURN}
         [kept.map(function (f) {{ return f(); }}).join('+'),
          realms.map(function (r) {{ return r.evaluate('n'); }}).join('+')].join('|')"
    ))
    .expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    let text = interp.realm().to_display_string(value);
    let kept: alloc::vec::Vec<String> = (0..n).step_by(100).map(|i| format!("{i}")).collect();
    let realms: alloc::vec::Vec<String> = (0..n).step_by(250).map(|i| format!("{i}")).collect();
    assert_eq!(text, format!("{}|{}", kept.join("+"), realms.join("+")));
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    let (live, slots) = interp.realm_counts();
    // (The kept ones, plus those made since the last full collection.)
    let held = (0..n).filter(|i| i % 100 == 0 || i % 250 == 0).count();
    assert!(live >= held, "{live} realms alive, {held} held");
    if !verifying() {
        assert!(
            live < held + 64,
            "{live} of {n} realms alive ({slots} slots), {held} held"
        );
        // (Slots are reused: as many as were alive at once between two full
        // collections, whose schedule bounds them, not `n`.)
        assert!(slots < n, "{slots} realm slots for {n} realms");
        let objects = interp.realm().object_count();
        // (Every realm kept would be ~3,300 objects each: 6.6M for 2,000.)
        assert!(
            objects < 1_000_000,
            "{objects} live objects after {n} realms"
        );
    }
}

// --- module graphs ---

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

/// A module graph no longer stops collection for good: once `Evaluate()`
/// returned, the event loop collects — here inside an async function of the
/// module churning between `await`s (400k objects) — and the module state
/// survives: its bindings and an imported module's (live bindings
/// included), a namespace object, `import.meta`, objects the module keeps.
/// (The module bodies themselves, run by `Evaluate()`, do not collect yet.)
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn a_module_graph_collects_once_evaluated() {
    let lib = "export let count = 0;
               export const box = { tag: 'lib', list: [1, 2] };
               export function bump() { count++; return { n: count }; }";
    let main = "import { box, bump, count } from 'lib.mjs';
                import * as ns from 'lib.mjs';
                const meta = import.meta;
                const kept = { deep: [bump()] };
                async function churn() {
                  for (let r = 0; r < 40; r++) {
                    await null;
                    for (let i = 0; i < 10000; i++) { let t = { i: i }; }
                  }
                  return [box.tag, box.list.join('-'), kept.deep[0].n, bump().n, count,
                          ns.count, ns.box === box, typeof meta].join();
                }
                churn().then(function (v) { globalThis.result = v; });";
    let host = MemModules(
        [("lib.mjs", lib), ("main.mjs", main)]
            .into_iter()
            .map(|(k, v)| (String::from(k), String::from(v)))
            .collect(),
    );
    let mut interp = Interp::new();
    interp.run_module("main.mjs", &host).expect("module");
    let peak = interp.realm().heap_high_water();
    assert_eq!(
        run_on(&mut interp, "globalThis.result"),
        "lib,1-2,1,2,2,2,true,object"
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    assert!(
        verifying() || peak < 200_000,
        "{peak} objects at once: the module's event loop did not collect"
    );
}
