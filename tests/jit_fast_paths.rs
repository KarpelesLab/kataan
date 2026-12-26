//! Differential tests of the generic tier's fast paths for method calls,
//! closure creation, array `push`/`pop`/`shift`/elements/`length`, `Map`/`Set`
//! and string methods, `Math` functions, the array higher-order and static
//! built-ins, `for-in` loops (their key lists, `o[k]`, `hasOwnProperty` and
//! `hasOwnProperty.call`), the receiver cache (the aarch64 baseline body's
//! inline paths, and the x86-64 tier's): each program prints what node
//! prints, under the interpreter (`KATAAN_JIT=0`), the default tiering, an
//! eager JIT, an eager JIT taking forced deoptimization exits, and with
//! frequent verified collections.
//! Every program warms its fast path first, then hits the cases that must
//! leave it (polymorphic and primitive receivers, methods redefined or
//! shadowed mid-loop, accessors, holes, out-of-bounds reads, frozen arrays,
//! setters on prototypes, objects from `vm` contexts, ...).

use std::process::Command;

fn run(source: &str, envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "-e", source])
        .envs(envs.iter().copied())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `source` prints `want` (node's output) in every tier.
fn same_everywhere(source: &str, want: &str) {
    for envs in [
        &[("KATAAN_JIT", "0")][..],
        &[][..],
        &[("KATAAN_JIT", "eager")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_DEOPT_STRESS", "1")][..],
        &[
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
        &[
            ("KATAAN_JIT", "eager"),
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// Method calls: polymorphic receivers (classes, literals, own function
/// properties, inherited through `Object.create`), a method redefined on its
/// prototype mid-loop, an accessor where a method was, an own property
/// shadowing and then deleted, non-callable and missing methods, `this`
/// and rest arguments, throws, a swapped prototype, primitive receivers,
/// recursion, a site of twelve receiver layouts and a runaway recursion.
#[test]
fn method_calls() {
    let source = r#"
    const log = [];
    class A { constructor(v) { this.v = v; } get() { return this.v; } twice(x) { return this.v * 2 + x; } }
    class B extends A { get() { return -this.v; } }
    class C { constructor() { this.v = 7; this.get = function () { return 'own' + this.v; }; } }
    const objs = [new A(1), new B(2), new C(), { v: 4, get() { return 'lit' + this.v; } }, Object.create(new A(5))];
    let acc = 0, s = '';
    function run(o) { return o.get(); }
    for (let i = 0; i < 3000; i++) { const r = run(objs[i % objs.length]); if (typeof r === 'number') acc += r; else if (i < 10) s += r; }
    log.push(acc, s);
    // Monomorphic warm, then the method redefined on the prototype mid-loop.
    function sum(o, n) { let t = 0; for (let i = 0; i < n; i++) { t += o.twice(i); if (i === 500) A.prototype.twice = function (x) { return x; }; } return t; }
    log.push(sum(new A(3), 1000));
    // An accessor where a method was: the getter runs, its function is called.
    const g = new A(9);
    function callGet(o) { return o.get(); }
    for (let i = 0; i < 1000; i++) callGet(g);
    Object.defineProperty(A.prototype, 'get', { get() { log.push('getter'); return () => 'from getter'; }, configurable: true });
    log.push(callGet(g));
    // An own property shadows mid-loop; then deleted again.
    const h = new A(11);
    let hs = 0;
    for (let i = 0; i < 1000; i++) {
      if (i === 300) h.twice = (x) => 1000;
      if (i === 600) delete h.twice;
      hs += h.twice(1);
    }
    log.push(hs);
    // Not callable: a TypeError at the call; a missing method too.
    const bad = { m: 5 };
    for (let i = 0; i < 2; i++) { try { bad.m(); } catch (e) { log.push(e.constructor.name); } }
    function callM(o) { return o.m(); }
    const good = { m() { return 1; } };
    let gm = 0;
    for (let i = 0; i < 1000; i++) gm += callM(good);
    try { callM({}); } catch (e) { log.push(e.constructor.name, gm); }
    // `this` and arguments, a rest parameter, and a throw inside the callee.
    class D { f(a, b, ...r) { return [this === d, a, b, r.length].join(); } t() { throw new Error('boom'); } }
    const d = new D();
    let last = '';
    for (let i = 0; i < 1000; i++) last = d.f(i, i + 1, 1, 2, 3);
    log.push(last);
    let caught = 0;
    for (let i = 0; i < 300; i++) { try { d.t(); } catch (e) { caught++; } }
    log.push(caught);
    // Prototype swapped under the receiver.
    const p1 = { k() { return 'p1'; } }, p2 = { k() { return 'p2'; } };
    const o = Object.create(p1);
    let ks = '';
    for (let i = 0; i < 1000; i++) { if (i === 700) Object.setPrototypeOf(o, p2); if (i % 100 === 0) ks += o.k(); else o.k(); }
    log.push(ks);
    // Primitive receivers and built-in methods through the same site.
    function up(x) { return x.toString(); }
    const vals = [1, 'a', true, [1, 2], { toString() { return 'obj'; } }];
    let us = '';
    for (let i = 0; i < 1000; i++) { const r = up(vals[i % 5]); if (i < 5) us += r + ';'; }
    log.push(us);
    // Recursion through a method; a method of many receiver shapes.
    class F { fib(n) { return n < 2 ? n : this.fib(n - 1) + this.fib(n - 2); } }
    log.push(new F().fib(20));
    const shapes = [];
    for (let k = 0; k < 12; k++) { const x = { ['p' + k]: k }; x.m = function () { return this['p' + k]; }; shapes.push(x); }
    let sm = 0;
    for (let i = 0; i < 2400; i++) sm += shapes[i % 12].m();
    log.push(sm);
    // Deep recursion through a method: a RangeError, caught.
    class R { d(n) { return 1 + this.d(n + 1); } }
    try { new R().d(0); } catch (e) { log.push(e.constructor.name); }
    console.log(log.join('|'));
"#;
    let want = "2400|own7lit4own7lit4|502506|getter|from getter|300700|TypeError|TypeError|TypeError|1000|true,999,1000,3|300|p1p1p1p1p1p1p1p2p2p2|1;a;true;1,2;obj;|6765|13200|RangeError\n";
    same_everywhere(source, want);
}

/// Closures made in loops: captures, `prototype` objects and identity,
/// `new` on fresh closures, `Function.prototype` changed mid-loop, async
/// functions and generators, more captures than fit inline, closures made
/// inside a `vm` context (its `Function.prototype`) and main-realm
/// closures passed into one.
#[test]
fn closure_creation() {
    let source = r#"
    const log = [];
    // Closures made in a loop: captures, `prototype` objects, identity.
    function make(n) {
      const fs = [];
      for (let i = 0; i < n; i++) {
        const k = i * 2;
        fs.push(function () { return i + k; });
        fs.push(() => i - k);
      }
      return fs;
    }
    const fs = make(2000);
    let t = 0;
    for (const f of fs) t += f();
    log.push(t, fs[0] !== fs[2], typeof fs[0].prototype, fs[0].prototype.constructor === fs[0]);
    log.push(fs[1].prototype === undefined, Object.getPrototypeOf(fs[0]) === Function.prototype);
    log.push(fs[4].name, fs[5].name, fs[4].length);
    // A closure's `prototype` read and replaced, and used with `new`.
    function ctorMaker() { return function P(x) { this.x = x; }; }
    let px = 0;
    for (let i = 0; i < 1000; i++) {
      const P = ctorMaker();
      if (i === 500) P.prototype.y = 3;
      const o = new P(i);
      px += o.x + (o.y || 0) + (o instanceof P ? 1 : 0);
    }
    log.push(px);
    // Function.prototype changed mid-loop: new closures see it.
    let fp = 0;
    for (let i = 0; i < 1000; i++) {
      if (i === 600) Function.prototype.extra = 5;
      const f = function () {};
      fp += f.extra || 0;
    }
    delete Function.prototype.extra;
    log.push(fp);
    // Async functions and generators made in a loop (not plain closures).
    let kinds = '';
    for (let i = 0; i < 300; i++) {
      const a = async function () { return i; };
      const g = function* () { yield i; };
      if (i === 299) kinds = [Object.getPrototypeOf(a).constructor.name, g().next().value, a() instanceof Promise].join();
    }
    log.push(kinds);
    // Many captures (past the inline count), and captured-variable updates.
    function many(n) {
      let a = 1, b = 2, c = 3, d = 4, s = 0;
      for (let i = 0; i < n; i++) {
        const f = () => a + b + c + d + i;
        const g = () => { a++; };
        g();
        s += f();
      }
      return s;
    }
    log.push(many(1000));
    // Closures in vm contexts: their realm's Function.prototype.
    const vm = require('vm');
    const ctx = vm.createContext({ out: [] });
    vm.runInContext(`
      Function.prototype.where = 'context';
      const made = [];
      for (let i = 0; i < 2000; i++) made.push(function () { return i; });
      out.push(made.length, made[1999](), made[7].where, made[3] instanceof Function, typeof made[9].prototype);
    `, ctx);
    log.push(ctx.out.join(), (function () {}).where === undefined);
    // Main-realm closures made after a context exists, crossing into it.
    const fromCtx = vm.runInContext('(function (f) { return f() + 1; })', ctx);
    let cross = 0;
    for (let i = 0; i < 1000; i++) cross += fromCtx(() => i);
    log.push(cross, Object.getPrototypeOf(() => 1) === Function.prototype);
    console.log(log.join('|'));
"#;
    let want = "3998000|true|object|true|true|true|||0|500503|2000|AsyncFunction,299,true|1010000|2000,1999,context,true,object|true|500500|true\n";
    same_everywhere(source, want);
}

/// Array `push`/`pop`/`length`/elements: holes answered by the
/// prototype, out-of-bounds reads, frozen, sealed and non-extensible
/// arrays, a non-writable `length`, a setter on `Array.prototype` at the
/// next index, `push`/`pop` replaced on the prototype and on one array,
/// subclass instances and array-likes, object values (the write barrier),
/// typed arrays, and arrays of a `vm` context with its own `push`.
#[test]
fn array_methods() {
    let source = r#"
    const log = [];
    // push / pop / length / element reads, warm then edge cases.
    function fill(a, n) { for (let i = 0; i < n; i++) a.push(i * 3); return a.length; }
    function drain(a) { let s = 0; while (a.length) s += a.pop(); return s; }
    function sum(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return s; }
    const a = [];
    log.push(fill(a, 3000), sum(a), drain(a), a.length, a.pop());
    // Holes and out-of-bounds reads (the prototype answers a hole).
    const h = [1, , 3];
    let hs = '';
    for (let i = 0; i < 1000; i++) { const v = h[i % 5]; if (i < 5) hs += String(v) + ','; }
    Array.prototype[1] = 'proto';
    log.push(hs, h[1], h[4], h.pop(), h.pop(), h.pop(), h.length);
    delete Array.prototype[1];
    // pop over a hole asks the prototype chain.
    const hp = [0, , ];
    Array.prototype[1] = 'P1';
    log.push(hp.length, hp.pop(), hp.length);
    delete Array.prototype[1];
    // Frozen, sealed and non-extensible arrays.
    const fz = Object.freeze([1, 2, 3]);
    function tryPush(x) { try { return x.push(4); } catch (e) { return e.constructor.name; } }
    function tryPop(x) { try { return x.pop(); } catch (e) { return e.constructor.name; } }
    const warm = [];
    for (let i = 0; i < 1000; i++) { tryPush(warm); tryPop(warm); }
    log.push(tryPush(fz), tryPop(fz), fz.length, tryPush(Object.seal([1])), tryPop(Object.seal([1])));
    log.push(tryPush(Object.preventExtensions([1])), tryPop(Object.preventExtensions([1, 2])));
    // A non-writable length.
    const nl = [1, 2];
    Object.defineProperty(nl, 'length', { writable: false });
    log.push(tryPush(nl), tryPop(nl), nl.length);
    // A setter on Array.prototype at the next index.
    const sp = [0, 1];
    for (let i = 0; i < 1000; i++) { sp.push(i); sp.pop(); }
    Object.defineProperty(Array.prototype, '2', { set(v) { log.push('setter ' + v); }, configurable: true });
    sp.push(9);
    log.push(sp.length, sp.hasOwnProperty(2));
    delete Array.prototype[2];
    // push / pop replaced on Array.prototype, then on one array, then restored.
    const origPush = Array.prototype.push, origPop = Array.prototype.pop;
    const r = [];
    let calls = 0;
    for (let i = 0; i < 2000; i++) {
      if (i === 800) Array.prototype.push = function (v) { calls++; return origPush.call(this, v * 2); };
      if (i === 1200) Array.prototype.push = origPush;
      if (i === 1500) r.push = function (v) { calls += 10; return 0; };
      r.push(i);
    }
    delete r.push;
    Array.prototype.pop = function () { return 'mine'; };
    log.push(calls, r.length, sum(r), r.pop());
    Array.prototype.pop = origPop;
    log.push(r.pop());
    // Subclass instances and array-likes through the same sites.
    class MyArr extends Array {}
    const ma = new MyArr();
    log.push(fill(ma, 100), drain(ma), ma instanceof MyArr);
    const like = { length: 0, push: Array.prototype.push, pop: Array.prototype.pop };
    log.push(fill(like, 50), drain(like), like.length);
    // Several values, objects (the write barrier), and a long array.
    const objs = [];
    for (let i = 0; i < 5000; i++) { objs.push({ i }); if (i % 7 === 0) objs.push([i], 'x' + i); }
    let os = 0;
    for (let i = 0; i < objs.length; i++) { const o = objs[i]; if (typeof o === 'object' && !Array.isArray(o)) os += o.i; }
    log.push(objs.length, os, objs.pop().i);
    // Typed-array lengths and element access next to arrays.
    const ta = new Float64Array(64);
    for (let i = 0; i < ta.length; i++) ta[i] = i / 2;
    let ts = 0;
    for (let i = 0; i < 1000; i++) ts += ta[i % 70] || 0;
    log.push(ts, ta.length);
    // Arrays from a vm context: their own Array.prototype.
    const vm = require('vm');
    const ctx = vm.createContext({});
    const ca = vm.runInContext('Array.prototype.push = function (v) { this[this.length] = v + 100; return this.length; }; []', ctx);
    const local = [];
    for (let i = 0; i < 1000; i++) { fill(local, 1); fill(ca, 1); }
    log.push(local[999], ca[999], ca.length, drain(ca) > 0, Array.isArray(ca));
    const cx = vm.runInContext('const xs = []; for (let i = 0; i < 2000; i++) xs.push(i); let s = 0; while (xs.length) s += xs.pop(); s', ctx);
    log.push(cx);
    console.log(log.join('|'));
"#;
    let want = "3000|13495500|13495500|0||1,undefined,3,undefined,undefined,|proto||3|proto|1|0|2|P1|1|TypeError|TypeError|3|TypeError|TypeError|TypeError|2|TypeError|TypeError|2|setter 9|3|false|5400|1500|1524050|mine|1499|100|14850|true|50|3675|0|6430|12497500|4999|14207|64|0|100|1000|true|true|2199000\n";
    same_everywhere(source, want);
}

/// `Map`/`Set` `get`/`set`/`has`/`add`/`delete` over every key kind
/// (`-0`, `NaN`, strings short and long, objects, symbols, BigInts),
/// methods replaced mid-loop, subclasses, own and swapped-prototype
/// methods, `WeakMap`, and collections of a `vm` context.
#[test]
fn collection_methods() {
    let source = r#"
    const log = [];
    // Map / Set get, set, has, add, delete over every key kind.
    function build(n) { const m = new Map(); for (let i = 0; i < n; i++) m.set(i, i * 2); return m; }
    function total(m, n) { let s = 0; for (let i = 0; i < n; i++) if (m.has(i)) s += m.get(i); return s; }
    const m = build(3000);
    log.push(m.size, total(m, 3100), m.get(-0), m.has(NaN));
    m.set(NaN, 'nan'); m.set(-0, 'zero');
    log.push(m.get(NaN), m.get(0), m.size);
    const small = new Map();
    const keys = ['a', 'bb', 1, 1.5, true, null, undefined, {}, [], 'a long string key that is not small at all', Symbol.iterator, 10n];
    for (let r = 0; r < 200; r++) for (let i = 0; i < keys.length; i++) small.set(keys[i], (small.get(keys[i]) || 0) + i);
    log.push(small.size, [...small.values()].join());
    log.push(small.has('a'), small.has('a long string key that is not small at all'), small.get(10n), small.has({}));
    for (let i = 0; i < 1000; i++) { small.delete('bb'); small.set('bb', i); }
    log.push(small.get('bb'), small.size, [...small.keys()].slice(0, 3).join());
    const s = new Set();
    for (let i = 0; i < 2000; i++) { s.add(i % 37); if (i % 5 === 0) s.delete(i % 11); }
    let sc = 0;
    for (let i = 0; i < 2000; i++) if (s.has(i % 50)) sc++;
    log.push(s.size, sc);
    // Methods replaced on the prototype mid-loop, and restored.
    const origGet = Map.prototype.get;
    let g = 0;
    for (let i = 0; i < 2000; i++) {
      if (i === 900) Map.prototype.get = function (k) { return 1; };
      if (i === 1400) Map.prototype.get = origGet;
      const v = m.get(1 + i % 100); g += typeof v === "number" ? v : 0;
    }
    log.push(g);
    // Subclasses, own properties, and a swapped prototype.
    class MyMap extends Map { get(k) { return 'sub'; } }
    const mm = new MyMap([[1, 1]]);
    function getOne(x) { return x.get(1); }
    let ss = '';
    for (let i = 0; i < 1000; i++) { const r = getOne(i % 2 ? mm : m); if (i < 4) ss += r + ','; }
    const own = new Map([[1, 'own']]);
    own.get = () => 'shadow';
    const swapped = new Map([[1, 'swapped']]);
    Object.setPrototypeOf(swapped, { get() { return 'proto'; } });
    log.push(ss, getOne(own), getOne(swapped));
    // WeakMap and a Map from a vm context.
    const wm = new WeakMap();
    const ks = [];
    for (let i = 0; i < 500; i++) { const k = { i }; ks.push(k); wm.set(k, i); }
    let ws = 0;
    for (const k of ks) if (wm.has(k)) ws += wm.get(k);
    log.push(ws);
    const vm = require('vm');
    const ctx = vm.createContext({});
    const cm = vm.runInContext('Map.prototype.get = function () { return "ctx"; }; new Map([[1, 2]])', ctx);
    let cs = '';
    for (let i = 0; i < 1000; i++) { const r = getOne(i % 2 ? cm : m); if (i < 2) cs += r; }
    log.push(cs, vm.runInContext('const q = new Map(); for (let i = 0; i < 3000; i++) q.set(i, i); let t = 0; for (let i = 0; i < 3000; i++) if (q.has(i)) t += q.get(i) === "ctx" ? 1 : 0; t', ctx));
    // Values that are objects (the write barrier), and many updates of one key.
    const om = new Map();
    for (let i = 0; i < 3000; i++) om.set(i % 10, { i });
    log.push(om.get(9).i, om.size);
    console.log(log.join('|'));
"#;
    let want = "3000|8997000|0|false|nan|zero|3001|12|0,200,400,600,800,1000,1200,1400,1600,1800,2000,2200|true|true|2200|false|999|12|a,1,1.5|33|1320|152000|2,sub,2,sub,|shadow|proto|124750|2ctx|3000|2999|10\n";
    same_everywhere(source, want);
}

/// The inline `Map`/`Set` scans and hash probes: String keys (literals and
/// concatenations, held in their node or not, a flat entry against a short
/// key), indexed collections that grow, lose entries to tombstones and
/// take them back, Sets of objects (the write barrier), `-0`, `NaN` and
/// other primitive keys, one site over both kinds and a `WeakSet`,
/// `set`/`add`/`delete` replaced mid-loop, chained `set`, a subclass and a
/// frozen `Map`.
#[test]
fn collection_inline_paths() {
    let source = r#"
    const log = [];
    // String keys: literals, concatenations, short and long, in small and indexed collections.
    function fillStr(m, n, p) { for (let i = 0; i < n; i++) m.set(p + i, i); return m; }
    function sumStr(m, n, p) { let s = 0; for (let i = 0; i < n; i++) { const k = p + i; if (m.has(k)) s += m.get(k); } return s; }
    const sm = fillStr(new Map(), 6, 'k');
    const big = fillStr(new Map(), 4000, 'key');
    const longP = 'a prefix long enough to leave the node behind ';
    const lm = fillStr(new Map(), 300, longP);
    log.push(sumStr(sm, 10, 'k'), sumStr(big, 4100, 'key'), sumStr(lm, 310, longP), sumStr(big, 50, 'kex'));
    log.push(sm.get('k3'), big.get('key3999'), big.get('key' + '4000'), lm.get(longP + 7));
    // Same text built differently: a flat long entry against a short key.
    const flat = new Map([['x'.repeat(30), 1], ['yy', 2], ['z'.repeat(5), 3]]);
    let fs = 0;
    for (let i = 0; i < 1000; i++) fs += (flat.get('yy') || 0) + (flat.get('zzzzz') || 0) + (flat.get('x'.repeat(30)) || 0) + (flat.has('q') ? 100 : 0);
    log.push(fs);
    // Indexed deletes and re-adds; tombstones; size.
    const d = new Map();
    for (let i = 0; i < 2000; i++) d.set(i, i);
    for (let i = 0; i < 2000; i += 3) d.delete(i);
    for (let i = 0; i < 2000; i += 6) d.set(i, -i);
    let ds = 0;
    for (let i = 0; i < 2000; i++) { const v = d.get(i); if (v !== undefined) ds += v; }
    log.push(d.size, ds, [...d.keys()].slice(0, 6).join());
    // Sets of strings, numbers, objects; deletes; -0, NaN, booleans, null.
    const st = new Set();
    const objs = [];
    for (let i = 0; i < 3000; i++) { const o = { i }; objs.push(o); st.add(o); st.add('s' + (i % 100)); st.add(i % 250); }
    let so = 0;
    for (let i = 0; i < 3000; i++) if (st.has(objs[i])) so++;
    for (let i = 0; i < 3000; i += 2) st.delete(objs[i]);
    let so2 = 0;
    for (let i = 0; i < 3000; i++) if (st.has(objs[i])) so2++;
    st.add(-0); st.add(NaN); st.add(true); st.add(null); st.add(undefined);
    log.push(st.size, so, so2, st.has(0), st.has(-0), st.has(NaN), st.has(false), st.has(null), st.has('s99'), st.has('s100'));
    // One site over Maps and Sets in turn (the proof's kind), and a site over a WeakSet.
    function has(c, k) { return c.has(k); }
    const mk = new Map([[1, 1]]), sk = new Set([1]), ws = new WeakSet(objs.slice(0, 10));
    let hk = 0;
    for (let i = 0; i < 1000; i++) hk += (has(i % 2 ? mk : sk, 1) ? 1 : 0) + (has(ws, objs[i % 20]) ? 10 : 0);
    log.push(hk);
    // set / add / delete replaced on the prototype mid-loop.
    const origSet = Map.prototype.set, origAdd = Set.prototype.add, origDel = Map.prototype.delete;
    const r = new Map(), rs = new Set();
    let calls = 0;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) { Map.prototype.set = function (k, v) { calls++; return origSet.call(this, k, v + 1); }; Set.prototype.add = function (v) { calls++; return origAdd.call(this, -v); }; }
      if (i === 2000) { Map.prototype.set = origSet; Set.prototype.add = origAdd; Map.prototype.delete = function () { calls++; return 'del'; }; }
      r.set(i, i); rs.add(i);
      if (i % 7 === 0) r.delete(i - 1);
    }
    Map.prototype.delete = origDel;
    let rsum = 0;
    for (const v of r.values()) rsum += v;
    log.push(calls, r.size, rs.size, rsum, rs.has(-1500), rs.has(1500));
    // Chained set returns the map; get of missing; values that are objects with collections.
    const ch = new Map();
    for (let i = 0; i < 500; i++) ch.set(i, { i }).set('k' + i, [i]);
    let cs = 0;
    for (let i = 0; i < 500; i++) cs += ch.get(i).i + ch.get('k' + i)[0];
    log.push(ch.size, cs, ch.get('nope'), ch.has(500));
    // A subclass that adds, and a frozen map.
    class Counting extends Map { set(k, v) { this.n = (this.n || 0) + 1; return super.set(k, v); } }
    const cm = new Counting();
    function put(m, k) { m.set(k, k); }
    for (let i = 0; i < 1000; i++) put(i % 2 ? cm : r, i);
    const fz = Object.freeze(new Map());
    for (let i = 0; i < 100; i++) fz.set(i, i);
    log.push(cm.n, cm.size, fz.size);
    console.log(log.join('|'));
"#;
    let want = "15|7998000|44850|0|3|3999||7|6000|1667|999001|1,2,4,5,7,8|1854|3000|1500|true|true|true|false|true|true|false|6000|2143|2715|3000|4214357|true|false|1000|249500||false|500|500|100\n";
    same_everywhere(source, want);
}

/// Binding cells made, read and written inline: a closure over each
/// iteration's fresh `let`, captured variables written with Numbers,
/// Strings and objects (old cells given young values across many
/// collections: the write barrier), a captured parameter's cell, loop
/// bindings mutated by their closures, and a TDZ read.
#[test]
fn binding_cells() {
    let source = r#"
    const log = [];
    // A closure over a fresh `let` per iteration, read later.
    function makeAll(n) { const fs = []; for (let i = 0; i < n; i++) fs.push(() => i); return fs; }
    const fs = makeAll(3000);
    let fsum = 0;
    for (const f of fs) fsum += f();
    log.push(fsum, fs[17](), fs[2999]());
    // Captured variables written in the loop and by the closures: Numbers, Strings, objects (the write barrier).
    function counter() { let n = 0, last = null, s = ''; return { inc(o) { n++; last = o; s = 'x' + n; return n; }, get() { return [n, last && last.k, s]; } }; }
    const c = counter();
    for (let i = 0; i < 5000; i++) c.inc({ k: i });
    log.push(c.get().join());
    // Old boxes given young objects across many collections.
    const keep = [];
    for (let i = 0; i < 50; i++) { let v = { i }; keep.push({ set(x) { v = x; }, get() { return v; } }); }
    let junk = [];
    for (let r = 0; r < 200; r++) { for (const k of keep) k.set({ r, pad: [r, r + 1] }); junk.push(new Array(50).fill(r)); if (junk.length > 20) junk = []; }
    let ks = 0;
    for (const k of keep) ks += k.get().r + k.get().pad[1];
    log.push(ks);
    // A captured parameter (its cell made per call), written and read.
    function param(a) { const g = () => a; for (let i = 0; i < 100; i++) a = a + i; return g(); }
    let ps = 0;
    for (let i = 0; i < 2000; i++) ps += param(i);
    log.push(ps);
    // Loop bindings captured and mutated by their closures, `const` in loops, TDZ.
    const incs = [];
    for (let i = 0; i < 1000; i++) { let j = i; incs.push(() => ++j); }
    let is = 0;
    for (const f of incs) { f(); is += f(); }
    log.push(is);
    let tdz = 'none';
    try { (function () { const f = () => late; f(); let late = 1; })(); } catch (e) { tdz = e.constructor.name; }
    log.push(tdz);
    let cs = 0;
    for (let i = 0; i < 3000; i++) { const k = i * 2; const f = function () { return k; }; cs += f(); }
    log.push(cs);
    console.log(log.join('|'));
"#;
    let want = "4498500|17|2999|5000,4999,x5000|19950|11899000|501500|ReferenceError|8997000\n";
    same_everywhere(source, want);
}

/// String methods: `charCodeAt` on ASCII leaves, short and append-built
/// strings, ropes, non-ASCII text and lone surrogates; indices negative,
/// fractional, NaN, infinite, huge or not Numbers; the direct calls of
/// `charAt`, `at`, `codePointAt`, `slice`, `indexOf`, ... and `length`;
/// String objects and other receivers at one site; `String.prototype`
/// methods replaced, shadowed by accessors and restored mid-loop; throwing
/// calls; regexp literals' `replace` / `match` / `split`; and a `vm`
/// context's own `String.prototype`.
#[test]
fn string_methods() {
    let source = r#"
    const log = [];
    // charCodeAt over ASCII leaves, short strings, append-built strings, surrogates, ropes.
    function codes(s, n) { let t = 0; for (let i = 0; i < n; i++) t += s.charCodeAt(i % (s.length + 2)) || 0; return t; }
    let built = '';
    for (let i = 0; i < 200; i++) built += String.fromCharCode(97 + (i % 26));
    const rope = 'abcdefghijklmnopqrstuvwxyz0123456789'.repeat(3) + 'tail of a rope'.repeat(4);
    log.push(codes('hello world', 3000), codes('a much longer leaf string than any node holds', 3000), codes(built, 3000), codes(rope, 3000));
    log.push(codes('h\u00e9llo w\u00f6rld', 3000), codes('emoji \u{1F600} and \ud800 lone', 3000), codes('', 100));
    // Indices: negative, fractional, NaN, Infinity, huge, strings, objects with valueOf, missing.
    const idx = [-1, -0.5, 0.9, 1.5, NaN, Infinity, -Infinity, 2 ** 31, 2 ** 53, '3', null, undefined, true, { valueOf() { return 4; } }, [], [2]];
    let is = [];
    for (let r = 0; r < 200; r++) for (const i of idx) { const v = 'abcdef'.charCodeAt(i); if (r === 199) is.push(Number.isNaN(v) ? 'N' : v); }
    log.push(is.join());
    function noArg(s) { return s.charCodeAt(); }
    let na = 0;
    for (let i = 0; i < 1000; i++) na += noArg('xyz');
    log.push(na);
    // charAt, at, codePointAt, slice, substring, indexOf, includes, case, trim, pad, split.
    function many(s, i) {
      return s.charAt(i) + s.at(-1 - (i % 3)) + s.codePointAt(i) + s.slice(i, i + 3) + s.substring(i + 4, i) + s.indexOf('o', i) +
        s.includes('lo') + s.toUpperCase().length + s.trim().length + s.padStart(20, '-').length + s.split('o').length + s.startsWith('he') + s.endsWith('d');
    }
    let ms = '';
    for (let i = 0; i < 2000; i++) { const r = many(i % 2 ? '  hello world  ' : 'h\u00e9llo \u{1F600} world', i % 9); if (i % 400 < 2) ms += r + ';'; }
    log.push(ms);
    // String objects, primitives, and other receivers at one site.
    function at3(s) { return s.charCodeAt(3); }
    const recvs = ['abcd', new String('wxyz'), 'ab\u00e7d', { charCodeAt() { return -1; } }, ['q']];
    let rr = 0;
    for (let i = 0; i < 3000; i++) { try { rr += at3(recvs[i % recvs.length]) || 0; } catch (e) { rr += 1000; } }
    log.push(rr);
    // String.prototype methods replaced, then shadowed, mid-loop; restored.
    const origCca = String.prototype.charCodeAt, origSlice = String.prototype.slice;
    let rp = 0;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) { String.prototype.charCodeAt = function (j) { return 7; }; String.prototype.slice = function () { return 'S'; }; }
      if (i === 2000) { String.prototype.charCodeAt = origCca; String.prototype.slice = origSlice; }
      rp += 'hello'.charCodeAt(i % 5) + 'hello'.slice(1, 3).length;
    }
    log.push(rp);
    let sh = 0;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) Object.defineProperty(Object.prototype, 'trimEnd', { value() { return 'never'; }, configurable: true, writable: true });
      if (i === 1500) Object.defineProperty(String.prototype, 'shadow', { get() { return 1; }, configurable: true });
      if (i === 2000) Object.defineProperty(String.prototype, 'charCodeAt', { get() { sh += 1000; return () => 1; }, configurable: true });
      sh += ' x '.trimEnd().length + 'xy'.charCodeAt(i % 2);
    }
    Object.defineProperty(String.prototype, 'charCodeAt', { value: origCca, configurable: true, writable: true, enumerable: false });
    delete Object.prototype.trimEnd; delete String.prototype.shadow;
    log.push(sh);
    // Lengths: leaves, short, ropes, append-built, surrogates, String objects.
    function lens(a) { let t = 0; for (let i = 0; i < 3000; i++) t += a[i % a.length].length; return t; }
    let grow = '';
    for (let i = 0; i < 100; i++) grow += 'ab\u00e9';
    log.push(lens(['', 'a', 'hello world', 'x'.repeat(40) + 'y'.repeat(50), grow, '\u{1F600}\u{1F600}', new String('abc'), [1, 2, 3, 4]]));
    // Throwing calls: a Symbol receiver's method, repeat with a bad count, normalize with a bad form.
    let th = '';
    for (let i = 0; i < 500; i++) { try { 'ab'.repeat(i === 499 ? -1 : 1); 'x'.normalize(i === 498 ? 'bad' : 'NFC'); } catch (e) { th += e.constructor.name; } }
    log.push(th);
    // replace / match with literal regexps (the lending path), and split by a regexp.
    let rx = 0;
    for (let i = 0; i < 2000; i++) { rx += 'a-b-c'.replace(/-/g, '+').length + ('x1y22z333'.match(/\d+/) || [''])[0].length + 'a1b2c3'.split(/\d/).length; }
    log.push(rx);
    // A cross-realm string method: a vm context's own String.prototype changed.
    const vm = require('vm');
    const ctx = vm.createContext({});
    const cr = vm.runInContext("String.prototype.charCodeAt = function () { return 42; }; String.prototype.slice = function () { return 'ctx'; }; (function (n) { let t = 0, u = ''; for (let i = 0; i < n; i++) { t += 'abc'.charCodeAt(1); u = 'abc'.slice(1); } return t + u; })", ctx);
    log.push(cr(2000), 'abc'.charCodeAt(1), 'abc'.slice(1));
    const ctxFn = vm.runInContext("(function (s, n) { let t = 0; for (let i = 0; i < n; i++) t += s.charCodeAt(i % 3) + s.indexOf('c'); return t; })", vm.createContext({}));
    log.push(ctxFn('abc', 2000), ctxFn(new String('abc'), 10));
    console.log(log.join('|'));
"#;
    let want = "257696|269190|324346|274758|319373|24150025|0|N,97,97,98,97,N,N,N,N,100,97,97,98,101,97,99|120000|hd104hélhéll4true1414203falsetrue;  32 he hel6true1511203falsefalse;ol111o �o 😀4true1414203falsetrue;ld108lo lo w6true1511203falsefalse; r32 wo wor10true1414203falsetrue;  32  h  he6true1511203falsefalse;ld108lo lo �4true1414203falsetrue;l 108llollo 6true1511203falsefalse;�l56832� w� wo10true1414203falsetrue;wd119worworl9true1511203falsefalse;|792600|224800|248000|154875|RangeErrorRangeError|20000|84000ctx|98|bc|199999|999\n";
    same_everywhere(source, want);
}

/// The `Map` lookup memo (a `get` after a `has`, a `set` after a `get` of
/// the same key): present and absent keys of small and indexed maps, the
/// map changed in between (deleted inline and by a call, set, re-set), the
/// counting idiom, a site over Maps and Sets, two maps with one key in
/// turn, `-0` and `NaN` keys, and collections between the two calls.
#[test]
fn collection_lookup_memo() {
    let source = r#"
    const log = [];
    // has then get, small and indexed maps, present and absent keys, String and Number keys.
    function hg(m, n) { let s = 0; for (let i = 0; i < n; i++) { const k = i % 50; if (m.has(k)) s += m.get(k); else s -= 1; if (m.has('s' + k)) s += m.get('s' + k); } return s; }
    const small = new Map([[1, 10], [3, 30], ['s3', 300]]);
    const big = new Map();
    for (let i = 0; i < 40; i += 2) { big.set(i, i * 2); big.set('s' + i, i); }
    log.push(hg(small, 2000), hg(big, 2000));
    // The map changed between has and get: deleted, set, cleared, by a call and inline.
    const m = new Map();
    for (let i = 0; i < 20; i++) m.set(i, i);
    let ch = 0;
    function drop(mm, k) { mm.delete(k); }
    for (let i = 0; i < 3000; i++) {
      const k = i % 20;
      if (m.has(k)) {
        if (i % 3 === 0) m.delete(k);
        else if (i % 3 === 1) drop(m, k);
        else m.set(k, -k);
        const v = m.get(k);
        ch += v === undefined ? 1000 : v;
        m.set(k, k);
      }
    }
    log.push(ch, m.size);
    // set(k, get(k) + 1): the counting idiom; a Set receiver at the same shape of code.
    const cnt = new Map();
    const words = ['a', 'b', 'c', 'a', 'd', 'a', 'b'];
    for (let i = 0; i < 7000; i++) { const w = words[i % 7]; cnt.set(w, (cnt.get(w) || 0) + 1); }
    log.push([...cnt].join());
    const big2 = new Map();
    for (let i = 0; i < 100; i++) big2.set(i, 0);
    for (let i = 0; i < 5000; i++) { const k = i % 120; if (big2.has(k)) big2.set(k, big2.get(k) + 1); else big2.set(k, 1); }
    let b2 = 0; for (const [k, v] of big2) b2 += k * v;
    log.push(big2.size, b2);
    const st = new Set([1, 2, 3]);
    function either(c, k) { return c.has(k) ? (c.get ? c.get(k) : 'set') : 'no'; }
    let es = '';
    for (let i = 0; i < 1000; i++) { const r = either(i % 2 ? st : small, i % 4); if (i < 8) es += r + ','; }
    log.push(es);
    // Two maps with the same key in turn; a key that is -0 / NaN; get through a subclass.
    const ma = new Map([[0, 'a'], [NaN, 'na']]), mb = new Map([[0, 'b']]);
    let ab = '';
    for (let i = 0; i < 1000; i++) { const mm = i % 2 ? ma : mb; const k = i % 3 === 0 ? -0 : (i % 3 === 1 ? 0 : NaN); if (mm.has(k)) { const v = mm.get(k); if (i < 12) ab += v; } else if (i < 12) ab += '-'; }
    log.push(ab);
    // GC between has and get (allocation in between).
    const gm = new Map();
    for (let i = 0; i < 30; i++) gm.set('k' + i, { i });
    let gs = 0, junk = [];
    for (let i = 0; i < 3000; i++) { const k = 'k' + (i % 35); if (gm.has(k)) { junk.push(new Array(20).fill(i)); if (junk.length > 50) junk = []; gs += gm.get(k).i; } }
    log.push(gs);
    console.log(log.join('|'));
"#;
    let want = "11680|44400|1990500|20|a,3000,b,2000,c,1000,d,1000|120|295900|no,set,no,set,no,set,no,set,|ba-abnaba-abna|37275\n";
    same_everywhere(source, want);
}

/// Calls whose method is read before their arguments (`CallWithMethod`):
/// `Map`/`Set` lookups and updates with element-read and call arguments,
/// a subclass's own `get`, `Map.prototype.get` replaced and restored
/// mid-loop, a Set given Map's `has` (the wrong kind), a `WeakMap`, string
/// methods with computed arguments (one replaced mid-loop, String objects)
/// and a `vm` context's own prototypes.
#[test]
fn method_read_first_calls() {
    let source = r#"
    const log = [];
    // Arguments that are element reads and calls: the method is read first.
    const keys = [];
    for (let i = 0; i < 64; i++) keys.push(i % 3 ? i : 'k' + i);
    const m = new Map(), st = new Set();
    for (let i = 0; i < 3000; i++) { m.set(keys[i % 64], (m.get(keys[i % 64]) || 0) + 1); st.add(keys[(i * 7) % 64]); }
    let hs = 0;
    for (let i = 0; i < 3000; i++) hs += (m.has(keys[i % 70]) ? 1 : 0) + (st.has(keys[i % 70]) ? 2 : 0) + (m.get(keys[i % 64]) || 0);
    for (let i = 0; i < 64; i += 4) m.delete(keys[i]);
    log.push(m.size, st.size, hs, [...m.values()].slice(0, 5).join());
    // A subclass instance (its own get), and Map.prototype.get replaced mid-loop, then restored.
    class Sub extends Map { get(k) { return 'sub' + super.get(k); } }
    const sub = new Sub([[1, 'a']]);
    const mm = new Map([[1, 'b']]);
    const origGet = Map.prototype.get;
    let rs = '';
    for (let i = 0; i < 1500; i++) {
      if (i === 500) Map.prototype.get = function (k) { return 'patched' + origGet.call(this, k); };
      if (i === 1000) Map.prototype.get = origGet;
      const r = (i % 2 ? sub : mm).get(keys[1]);
      if (i % 250 < 2) rs += r + ',';
    }
    log.push(rs);
    // A Set given Map's own `has`: the wrong kind (TypeError), and a WeakMap.
    const odd = new Set([1]);
    odd.has = Map.prototype.has;
    let te = 0;
    const wm = new WeakMap([[keys, 5]]);
    for (let i = 0; i < 500; i++) { try { odd.has(keys[1]); } catch (e) { te++; } te += wm.get([keys][0]) === 5 ? 0 : 1000; }
    log.push(te);
    // String methods with computed arguments; one replaced mid-loop; String objects.
    const seps = [',', ';', ' '];
    const text = 'a,b;c d,e;f g';
    let sp = 0;
    const origIdx = String.prototype.indexOf;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) String.prototype.indexOf = function (x) { return 100; };
      if (i === 2000) String.prototype.indexOf = origIdx;
      sp += text.split(seps[i % 3]).length + text.indexOf(seps[i % 3]) + (i % 2 ? new String(text) : text).slice(seps.length - 2, seps.length).length;
    }
    log.push(sp);
    // A vm context's Map and String methods, through its own prototypes.
    const vm = require('vm');
    const ctx = vm.createContext({});
    const f = vm.runInContext("Map.prototype.get = function () { return 'ctx'; }; String.prototype.slice = function () { return 'cs'; }; (function (n, xs) { const m = new Map([[1, 1]]); let r = ''; for (let i = 0; i < n; i++) r = m.get(xs[0]) + 'x'.slice(xs[0]); return r; })", ctx);
    log.push(f(2000, [1]), new Map([[1, 'main']]).get(keys[1]), 'xyz'.slice(keys[1]));
    console.log(log.join('|'));
"#;
    let want = "48|64|148876|47,47,47,47,47|b,suba,b,suba,patchedb,subpatcheda,patchedb,subpatcheda,b,suba,b,suba,|500|121000|ctxcs|main|yz\n";
    same_everywhere(source, want);
}

/// String equality: `v === 'lit'` (`!==`, `==`, `!=`) over short strings
/// held in their nodes, leaves, append-built strings, ropes, lone and paired
/// surrogates, NUL bytes, literals at and past the 32-byte word boundary, String
/// objects, objects with `toString`/`valueOf` (loose), Symbols and BigInts;
/// the booleans stored as well as branched on, a loop driven by a comparison,
/// and `a === b` of two variables (equal and distinct strings, ropes, objects,
/// `NaN`, `-0`, BigInts).
#[test]
fn string_equality() {
    let source = r#"
    const log = [];
    // s === 'lit' / !== / == / != over short strings, leaves, append-built strings, ropes, surrogates.
    let built = '';
    for (let i = 0; i < 40; i++) built += 'ab';
    const rope = 'hello'.repeat(5) + 'world'.repeat(5);
    const vals = ['o', 'oo', '', 'O', 'hello', 'hell', 'helloo', 'h\u00e9llo', '\u{1F600}', '\ud800', '\udc00', 'a\0', 'a',
      'abcdefghijklmnopqrstuvwxyz0123456789A', 'abcdefghijklmnopqrstuvwxyz0123456789', 'abcdefghijklmnopqrstuvwxyz012345678B',
      built, rope, 'x'.repeat(100), new String('o'), 0, null, undefined, NaN, -0, true, {}, [], ['o'], { toString() { return 'o'; } },
      { valueOf() { return 'hello'; } }, Symbol.iterator, 1n];
    function cmp(v) {
      return (v === 'o' ? 1 : 0) + (v !== 'hello' ? 2 : 0) + (v == 'o' ? 4 : 0) + (v != 'hello' ? 8 : 0) +
        (v === '' ? 16 : 0) + (v === 'h\u00e9llo' ? 32 : 0) + (v === '\u{1F600}' ? 64 : 0) + (v === '\ud800' ? 128 : 0) +
        (v === 'a\0' ? 256 : 0) + (v === 'abcdefghijklmnopqrstuvwxyz0123456789A' ? 512 : 0) +
        (v === 'abcdefghijklmnopqrstuvwxyz0123456789' ? 1024 : 0) + (v == 'abcdefghijklmnopqrstuvwxyz012345678B' ? 2048 : 0);
    }
    const res = [];
    for (let r = 0; r < 300; r++) for (let i = 0; i < vals.length; i++) { const x = cmp(vals[i]); if (r === 299) res.push(x); }
    log.push(res.join());
    // Stored booleans, not only branched on.
    function eqs(v) { const a = v === 'abc', b = v !== 'abc', c = v == 'abc', d = v != 'abc'; return [a, b, c, d].join(''); }
    let es = '';
    for (let i = 0; i < 2000; i++) { const r = eqs(i % 3 ? 'ab' + 'c' : 'abd'); if (i < 3) es += r + ';'; }
    log.push(es);
    // A loop driven by a comparison (a backward branch on the test), and one built by concatenation.
    function scan(s) { let i = 0, n = 0; while (s[i] !== 'z') { if (s[i] === 'a') n++; i++; } return n * 1000 + i; }
    let sc = 0;
    for (let i = 0; i < 300; i++) sc += scan('banana bandana z');
    log.push(sc);
    let cc = 0;
    for (let i = 0; i < 3000; i++) { const s = 'ab'.slice(0, i % 3) + (i % 2 ? 'c' : ''); if (s === 'abc') cc++; if (s !== 'a') cc += 2; if (s === '') cc += 4; }
    log.push(cc);
    // Two variables compared: same and distinct strings, ropes, objects, mixed types.
    const ps = ['o', 'o', 'hello', 'hel' + 'lo', rope, 'hello'.repeat(5) + 'world'.repeat(5), built, 'ab'.repeat(40), 'a\0', 'a', {}, [], null, undefined, 0, -0, NaN, 1n, 1n, 'abcdefghijklmnopqrstuvwxyz0123456789A', 'abcdefghijklmnopqrstuvwxyz0123456789B'];
    function same(a, b) { return a === b; }
    let pr = [];
    for (let r = 0; r < 50; r++) for (let i = 0; i + 1 < ps.length; i++) { const x = same(ps[i], ps[i + 1]) ? 1 : 0; if (r === 49) pr.push(x); }
    const o = {};
    log.push(pr.join(''), same(o, o), same(ps, ps), same('x', 'x'), same(NaN, NaN), same(0, -0));
    console.log(log.join('|'));
"#;
    let want = "15,10,26,10,0,10,10,42,74,138,10,266,10,522,1034,2058,10,10,10,14,10,10,10,10,10,10,10,10,14,14,2,10,10|falsetruefalsetrue;truefalsetruefalse;truefalsetruefalse;|1804500|7500|10101010000000100100|true|true|true|false|true\n";
    same_everywhere(source, want);
}

/// Array `push` of several values (`CallMethod`) and of values read after the
/// method (`CallWithMethod`): inline elements filling up into the `Vec`, the
/// new length as the result, old arrays given objects (the write barrier),
/// receivers the inline append leaves alone (frozen, sealed, non-extensible,
/// a non-writable `length`, array-likes, a subclass, typed arrays, strings),
/// past the length limit, a setter on `Array.prototype`, `push` redefined,
/// shadowed and replaced with a non-callable (also a string and a `Map`
/// method replaced with `0`, which the empty proofs must never match), and a
/// `vm` context's arrays.
#[test]
fn array_push_values() {
    let source = r#"
    const log = [];
    // push of 2..5 values (5: past the inline count), inline elements filling up into the Vec.
    function fill(n) { const a = []; for (let i = 0; i < n; i++) { a.push(i, -i); a.push(i, i, i); a.push(i, 1, 2, 3); a.push(9, 8, 7, 6, 5); } return a; }
    const f = fill(300);
    log.push(f.length, f.slice(0, 16).join(), f[f.length - 1], fill(1).join());
    // The new length as the result; pushes of objects, strings, holes' neighbours, old arrays (barrier).
    const keep = [];
    for (let i = 0; i < 50; i++) keep.push([]);
    let lens = 0;
    for (let r = 0; r < 200; r++) for (let i = 0; i < 50; i++) { lens += keep[i].push({ r }, 's' + r); if (keep[i].length > 40) keep[i].length = 0; }
    log.push(lens, keep[7].length, keep[7].slice(0, 2).map((x) => (typeof x === 'object' ? x.r : x)).join('+'));
    // The method read before the arguments: one and several values, call arguments.
    const xs = [1, 2, 3];
    function id(v) { return v; }
    let w = [], ws = 0;
    for (let i = 0; i < 3000; i++) { ws += w.push(xs[i % 3], id(i)); ws += w.push(xs[(i + 1) % 3]); if (w.length > 100) w = []; }
    log.push(ws, w.length);
    // Receivers the inline append leaves alone: frozen, non-extensible, sealed, a non-writable length,
    // an array with a setter on its prototype, a subclass, array-likes, typed arrays, strings.
    const odd = [Object.freeze([1]), Object.preventExtensions([2]), Object.seal([3]), Object.defineProperty([4], 'length', { writable: false }),
      { length: 1, push: Array.prototype.push }, { push: Array.prototype.push }, new (class extends Array {})(), new Uint8Array(2), 'str', null];
    let oe = [];
    for (let r = 0; r < 100; r++) for (const o of odd) { try { const n = o.push(xs[r % 3], 7); if (r === 99) oe.push(n); } catch (e) { if (r === 99) oe.push(e.constructor.name); } }
    log.push(oe.join());
    // Past the length limit (2^32 - 1): a RangeError, the elements set anyway as the spec says.
    const big = [];
    big.length = 2 ** 32 - 3;
    let br = '';
    for (let i = 0; i < 4; i++) { try { br += big.push(xs[i % 3], xs[i % 3]) + ','; } catch (e) { br += e.constructor.name + big.length + ','; } }
    log.push(br, big[2 ** 32 - 3], big[2 ** 32 - 2]);
    // A setter on Array.prototype at an index, then push redefined, then shadowed, then restored.
    const orig = Array.prototype.push;
    let st = 0, sl = '';
    for (let i = 0; i < 3000; i++) {
      const a = [];
      if (i === 1000) Object.defineProperty(Array.prototype, '1', { set(v) { st += v; }, configurable: true });
      if (i === 1500) delete Array.prototype[1];
      if (i === 2000) Array.prototype.push = function (...v) { st += 1000 * v.length; return -1; };
      if (i === 2500) Array.prototype.push = orig;
      st += a.push(i, xs[i % 3]) + a.push(id(3), 4);
      if (i === 2700) a.push = function () { return 'own'; };
      if (i === 2700) sl = a.push(1, 2);
    }
    log.push(st, sl);
    // push replaced with a non-callable, at both kinds of site.
    const z = [];
    let zr = '';
    Array.prototype.push = 0;
    for (let i = 0; i < 50; i++) { try { z.push(xs[i % 3], 1); } catch (e) { if (i === 49) zr += e.constructor.name; } try { z.push(1, 2); } catch (e) { if (i === 49) zr += e.constructor.name; } }
    Array.prototype.push = orig;
    log.push(zr, z.length);
    // A string method and a Map method replaced with a non-callable, read before computed arguments.
    const os = String.prototype.slice, og = Map.prototype.get;
    const mp = new Map([[1, 2]]);
    let zz = 0;
    for (let i = 0; i < 60; i++) {
      if (i === 30) { String.prototype.slice = 0; Map.prototype.get = 0; }
      try { zz += 'abc'.slice(xs[i & 1]).length; } catch (e) { zz += 100; }
      try { zz += mp.get(xs[i & 1]) || 0; } catch (e) { zz += 1000; }
    }
    String.prototype.slice = os; Map.prototype.get = og;
    log.push(zz);
    // A vm context's arrays (another realm's push and Array.prototype).
    const vm = require('vm');
    const cf = vm.runInContext("(function (n, xs) { const a = []; let s = 0; for (let i = 0; i < n; i++) { s += a.push(xs[i % 2], i); if (a.length > 50) a.length = 0; } return s; })", vm.createContext({}));
    log.push(cf(2000, [5, 6]), cf(10, xs));
    console.log(log.join('|'));
"#;
    let want = "4200|0,0,0,0,0,0,1,2,3,9,8,7,6,5,1,-1|5|0,0,0,0,0,0,1,2,3,9,8,7,6,5|214500|22|189+s189|311376|24|TypeError,TypeError,TypeError,TypeError,201,200,200,TypeError,TypeError,TypeError|4294967295,RangeError4294967295,RangeError4294967295,RangeError4294967295,|1|1|14000|own|TypeErrorTypeError|0|33075|53952|110\n";
    same_everywhere(source, want);
}

/// Branches on a length (`while (q.length)`): arrays drained, strings sliced,
/// typed arrays over offsets, receivers whose length is not read inline
/// (objects, getters, array-likes, holes, functions), a view over a buffer
/// detached mid-loop, a resizable buffer shrinking, and a `do`-`while`
/// (a backward branch) on the length.
#[test]
fn length_branches() {
    let source = r#"
    const log = [];
    // while (q.length) over arrays, strings, typed arrays; the length changing in the body.
    function drain(q) { let s = 0; while (q.length) s += q.pop(); return s; }
    let d = 0;
    for (let r = 0; r < 300; r++) { const q = []; for (let i = 0; i < r % 20; i++) q.push(i); d += drain(q); }
    log.push(d);
    function chars(s) { let n = 0; while (s.length) { n += s.charCodeAt(0); s = s.slice(1); } return n; }
    let c = 0;
    for (let r = 0; r < 200; r++) c += chars('ab\u00e9\u{1F600}' + 'x'.repeat(r % 5));
    log.push(c);
    function tl(t) { let n = 0; if (t.length) n++; if (!t.length) n += 10; return n; }
    let tt = 0;
    const tas = [new Uint8Array(0), new Float64Array(3), new Uint8Array(new ArrayBuffer(8), 8), new Int32Array(new ArrayBuffer(16), 4)];
    for (let r = 0; r < 500; r++) tt += tl(tas[r % 4]);
    log.push(tt);
    // Receivers whose length is not read inline: objects, getters, array-likes, holes, a length of NaN-like values.
    const odd = [{ length: 0 }, { length: 2 }, { length: '' }, { length: 'x' }, { get length() { return NaN; } }, { length: -0 }, { length: null }, [, ,], Object.assign([], { length: 0 }), function (a, b) {}, 'x', ''];
    let oo = '';
    for (let r = 0; r < 100; r++) for (const o of odd) { let k = 0; while (o.length && k < 2) k++; if (r === 99) oo += k; }
    log.push(oo);
    // A detached buffer's view (length 0) and a resizable buffer shrinking.
    const ab = new ArrayBuffer(8);
    const u = new Uint8Array(ab);
    let dt = '';
    for (let r = 0; r < 300; r++) { if (r === 200) ab.transfer(); dt += u.length ? 'y' : 'n'; }
    log.push(dt.slice(195, 205));
    const rab = new ArrayBuffer(8, { maxByteLength: 16 });
    const rv = new Uint8Array(rab);
    let rs = 0;
    for (let r = 0; r < 300; r++) { if (r === 100) rab.resize(2); if (r === 200) rab.resize(0); if (rv.length) rs += rv.length; }
    log.push(rs);
    // A loop whose test reads the length backward-branching (do-while), and length stored for later use.
    function dw(a) { let n = 0, len; do { a.pop(); n++; len = a.length; } while (a.length); return n * 100 + len; }
    let dws = 0;
    for (let r = 0; r < 300; r++) dws += dw([1, 2, 3, r]);
    log.push(dws);
    console.log(log.join('|'));
"#;
    let want = "17100|22571400|2750|020200020220|yyyyynnnnn|1000|120000\n";
    same_everywhere(source, want);
}

/// `DataView` accessors: every Number type in both byte orders at every
/// offset of a view with an offset, values that wrap, truncate, round or
/// overflow (`-0`, infinities, `2 ** 63`, subnormals), `NaN`s read back as
/// floats only (their bits are the engine's), offsets out of range,
/// negative, fractional, non-Number and huge, `littleEndian` non-Boolean,
/// several views at one site, length-tracking views over a resizing buffer,
/// a shared buffer, a buffer detached mid-loop, a subclass, an accessor
/// replaced on the prototype and shadowed on the view, the method read
/// before computed arguments (replaced with a non-callable), and a `vm`
/// context's views.
#[test]
fn dataview_accessors() {
    let source = r#"
    const log = [];
    // Every accessor, both byte orders, at every offset, over a fixed buffer.
    const ab = new ArrayBuffer(24);
    const dv = new DataView(ab, 4, 16);
    const kinds = ['Int8', 'Uint8', 'Int16', 'Uint16', 'Int32', 'Uint32', 'Float32', 'Float64'];
    const vals = [0, -0, 1, -1, 127, -128, 255, 256, 65535, -32769, 2 ** 31, -(2 ** 31) - 1, 2 ** 32 + 5, 1.5, -1.5, 0.1, Infinity, -Infinity, 2 ** 63, -(2 ** 64), 1e300, 3.4e38, 1e-45];
    function rw(k, off, v, le) { dv['set' + k](off, v, le); return dv['get' + k](off, le); }
    function getset(off, v, le) {
      let r = '';
      dv.setInt8(off, v); r += dv.getInt8(off) + ',' + dv.getUint8(off) + ',';
      dv.setUint8(off, v); r += dv.getUint8(off) + ',';
      dv.setInt16(off, v, le); r += dv.getInt16(off, le) + ',' + dv.getUint16(off, !le) + ',';
      dv.setUint16(off, v, le); r += dv.getUint16(off, le) + ',';
      dv.setInt32(off, v, le); r += dv.getInt32(off, le) + ',' + dv.getUint32(off, !le) + ',';
      dv.setUint32(off, v, le); r += dv.getUint32(off, le) + ',';
      dv.setFloat32(off, v, le); r += Object.is(dv.getFloat32(off, le), -0) + ',' + dv.getFloat32(off, le) + ',' + dv.getUint32(off, le) + ',';
      dv.setFloat64(off, v, le); r += Object.is(dv.getFloat64(off, le), -0) + ',' + dv.getFloat64(off, le) + ',' + dv.getFloat64(off, !le) + ',' + dv.getUint8(off);
      return r;
    }
    const out = [];
    for (let r = 0; r < 30; r++) for (let i = 0; i < vals.length; i++) { const x = getset(i % 9, vals[i], (i + r) % 3 === 0 ? true : (i % 3 === 1 ? false : undefined)); if (r === 29) out.push(x); }
    log.push(out.join(';'));
    // A NaN's bit pattern written through Uint32 and read back as floats; canonical NaN results.
    let nn = '';
    for (let r = 0; r < 200; r++) { dv.setUint32(0, 0x7fc00001); dv.setUint32(4, 0xffffffff); const a = dv.getFloat32(0), b = dv.getFloat64(0); if (r === 199) nn += Number.isNaN(a) + ',' + Number.isNaN(b) + ',' + dv.getUint32(0); }
    log.push(nn);
    // Offsets out of range, negative, fractional, -0, NaN, strings, huge; le non-boolean; missing values.
    const offs = [-1, -0, 0.5, NaN, '2', 13, 15, 16, 17, 2 ** 53, Infinity, null, undefined, { valueOf() { return 1; } }];
    let oe = [];
    for (let r = 0; r < 60; r++) for (const o of offs) { let x; try { x = dv.getUint16(o, r % 2 ? 1 : 'yes') + '/' + dv.setInt8(o, r) + '/' + dv.getInt32(o); } catch (e) { x = e.constructor.name; } if (r === 59) oe.push(x); }
    log.push(oe.join());
    // NaN values (their bit patterns are the engine's to choose: only read back as floats and integers).
    let mv = '';
    for (let r = 0; r < 100; r++) {
      dv.setFloat64(0); dv.setUint8(9, 'x'); dv.setFloat32(12, NaN, r % 2 === 0); dv.setInt16(10, NaN); dv.setUint32(4, -0);
      if (r === 99) mv += Number.isNaN(dv.getFloat64(0)) + ',' + dv.getUint8(9) + ',' + Number.isNaN(dv.getFloat32(12, r % 2 === 0)) + ',' + dv.getInt16(10) + ',' + Object.is(dv.getUint32(4), 0);
    }
    log.push(mv);
    // Several views at one site (each refills the memo), length-tracking views, a resizing buffer, shared buffers.
    const rab = new ArrayBuffer(16, { maxByteLength: 32 });
    const views = [new DataView(new ArrayBuffer(8)), new DataView(rab), new DataView(rab, 4), new DataView(new SharedArrayBuffer(8)), new DataView(new ArrayBuffer(12), 2, 8)];
    function touch(v, i) { v.setUint16(i, i * 257, true); return v.getUint16(i, true) + v.getUint8(i + 1); }
    let mt = '';
    for (let r = 0; r < 400; r++) {
      if (r === 200) rab.resize(6);
      if (r === 300) rab.resize(32);
      let s = 0;
      for (const v of views) { try { s += touch(v, r % 7); } catch (e) { s += 100000; } }
      if (r % 50 === 49) mt += s + ',';
    }
    log.push(mt);
    // A detached buffer mid-loop; an immutable-looking (frozen) view object; a subclass; an accessor redefined.
    const db = new ArrayBuffer(8);
    const dd = new DataView(db);
    let de = '';
    for (let r = 0; r < 300; r++) { if (r === 150) db.transfer(); try { dd.setUint8(0, r); de = dd.getUint8(0) + ''; } catch (e) { de = e.constructor.name; } }
    log.push(de);
    class DV extends DataView { getUint8(i) { return 'sub' + super.getUint8(i); } }
    const sub = new DV(new ArrayBuffer(4));
    const plain = new DataView(new ArrayBuffer(4));
    const og = DataView.prototype.getInt16;
    let sr = '';
    for (let r = 0; r < 600; r++) {
      if (r === 200) DataView.prototype.getInt16 = function () { return 'patched'; };
      if (r === 300) DataView.prototype.getInt16 = og;
      if (r === 400) plain.getInt16 = () => 'own';
      if (r === 500) delete plain.getInt16;
      const v = r % 2 ? sub : plain;
      const x = v.getUint8(r % 4) + '' + v.getInt16(0);
      if (r % 100 === 1 || r % 100 === 2) sr += x + ',';
    }
    log.push(sr);
    // The method read before computed arguments (CallWithMethod), and replaced with a non-callable.
    const xs = [0, 2, 4];
    const cw = new DataView(new ArrayBuffer(8));
    let cs = 0;
    const os = DataView.prototype.setInt16;
    for (let r = 0; r < 300; r++) {
      if (r === 250) DataView.prototype.setInt16 = 0;
      try { cw.setInt16(xs[r % 3], xs[(r + 1) % 3] * 1000, xs[r % 2] === 0); cs += cw.getInt16(xs[r % 3], xs[r % 2] === 0) + cw.getUint8(xs[r % 3]); } catch (e) { cs += 7; }
    }
    DataView.prototype.setInt16 = os;
    log.push(cs);
    // A vm context's DataView.
    const vm = require('vm');
    const f = vm.runInContext("(function (n) { const d = new DataView(new ArrayBuffer(8)); let s = 0; for (let i = 0; i < n; i++) { d.setUint32(i & 3, i); s += d.getUint32(i & 3) + d.getInt8(3); } return s; })", vm.createContext({}));
    log.push(f(1000));
    console.log(log.join('|'));
"#;
    let want = "0,0,0,0,0,0,0,0,0,false,0,0,false,0,0,0;0,0,0,0,0,0,0,0,0,true,0,2147483648,true,0,6.3e-322,0;1,1,1,1,256,1,1,16777216,1,false,1,1065353216,false,1,3.03865e-319,63;-1,255,255,-1,65535,65535,-1,4294967295,4294967295,false,-1,3212836864,false,-1,3.045e-319,191;127,127,127,127,32512,127,127,2130706432,127,false,127,1123942400,false,127,6.228832e-317,0;-128,128,128,-128,33023,65408,-128,2164260863,4294967168,false,-128,3271557120,false,-128,1.2237e-319,192;-1,255,255,255,65280,255,255,4278190080,255,false,255,1132396544,false,255,7.2669863e-317,64;0,0,0,256,1,256,256,65536,256,false,256,1132462080,false,256,1.41975e-319,0;-1,255,255,-1,65535,65535,65535,4294901760,65535,false,65535,1199570688,false,65535,1.8650332446e-314,64;-1,255,255,32767,65407,32767,-32769,4286578687,4294934527,false,-32769,3338666240,false,-32769,2.652779004e-315,192;0,0,0,0,0,0,-2147483648,128,2147483648,false,2147483648,1325400064,false,2147483648,2.8364e-319,0;-1,255,255,-1,65535,65535,2147483647,4294967167,2147483647,false,-2147483648,3472883712,false,-2147483649,1.73833895480146e-310,193;5,5,5,5,1280,5,5,83886080,5,false,4294967296,1333788672,false,4294967301,4.34584738293563e-310,65;1,1,1,1,256,1,1,16777216,1,false,1.5,1069547520,false,1.5,3.13984e-319,0;-1,255,255,-1,65535,65535,-1,4294967295,4294967295,false,-1.5,3217031168,false,-1.5,3.14616e-319,191;0,0,0,0,0,0,0,0,0,false,0.10000000149011612,1036831949,false,0.1,-1.5423487136675799e-180,63;0,0,0,0,0,0,0,0,0,false,Infinity,2139095040,false,Infinity,3.0418e-319,0;0,0,0,0,0,0,0,0,0,false,-Infinity,4286578688,false,-Infinity,3.04814e-319,255;0,0,0,0,0,0,0,0,0,false,9223372036854776000,1593835520,false,9223372036854776000,2.8365e-319,67;0,0,0,0,0,0,0,0,0,false,-18446744073709552000,3749707776,false,-18446744073709552000,3.04517e-319,0;0,0,0,0,0,0,0,0,0,false,Infinity,2139095040,false,1e+300,-1.3586411504376828e-171,126;0,0,0,0,0,0,0,0,0,false,3.3999999521443642e+38,2139081118,false,3.4e+38,-9.91241469306196e-88,71;0,0,0,0,0,0,0,0,0,false,1.401298464324817e-45,1,false,1e-45,-4.039442943171463e-32,185|true,false,2143289345|RangeError,14906/undefined/993671681,14907/undefined/993671681,14907/undefined/993671681,314/undefined/989986815,RangeError,RangeError,RangeError,RangeError,RangeError,RangeError,14907/undefined/993671937,14907/undefined/993671937,15162/undefined/993722879|true,0,true,0,true|0,1290,2580,3870,104128,203870,7740,0,|TypeError|sub00,00,sub00,00,sub0patched,0patched,sub00,00,sub00,0own,sub00,00,|516570|499438\n";
    same_everywhere(source, want);
}

/// Array `push` / `pop` / `shift` read before their arguments (the method
/// read a `CallWithMethod` calls): warmed on plain arrays, then holey
/// arrays, an array with an own property or an own `push`, another
/// prototype, a subclass, array-likes, a frozen array and primitives; the
/// method replaced while the arguments are evaluated (the value read is
/// the one called), replaced mid-loop, made a getter, and replaced with `0`
/// (which no proof may match); and a `vm` context's arrays.
#[test]
fn array_method_reads() {
    let source = r#"
    const log = [];
    // push / pop / shift read before their (computed) arguments, warmed, then every receiver the read leaves alone.
    const xs = [1, 2, 3];
    function id(v) { return v; }
    function run(a, n) { let s = 0; for (let i = 0; i < n; i++) { s += a.push(xs[i % 3], id(i)); s += a.pop(xs[i % 3]); s += a.shift(id(i)) | 0; if (a.length > 20) a.length = 0; } return s; }
    log.push(run([], 2000), run([7, 8, 9], 2000));
    // Holey arrays, an own property (side state), another prototype, a subclass, array-likes, primitives.
    const holey = [1, , 3];
    const own = [1, 2]; own.extra = 1;
    const ownPush = [1]; ownPush.push = function (v) { return 'own' + v; };
    const proto = Object.setPrototypeOf([1, 2], { push(v) { return 'proto' + v; }, pop() { return 'ppop'; }, shift() { return 'pshift'; } });
    const sub = new (class extends Array {})(); sub.push(4, 5);
    const like = { length: 0, push: Array.prototype.push, pop: Array.prototype.pop, shift: Array.prototype.shift };
    const odd = [holey, own, ownPush, proto, sub, like, Object.freeze([1, 2]), 'str', 5];
    let r = [];
    for (let k = 0; k < 40; k++) for (const o of odd) { let t = ''; for (const m of ['push', 'pop', 'shift']) { try { t += String(m === 'push' ? o.push(xs[k % 3]) : m === 'pop' ? o.pop(xs[k % 3]) : o.shift(xs[k % 3])) + ','; } catch (e) { t += e.constructor.name + ','; } } if (k === 39) r.push(t); }
    log.push(r.join('/'));
    // The method replaced while the arguments are evaluated (the read value is called), then mid-loop, then a getter, then 0.
    const orig = { push: Array.prototype.push, pop: Array.prototype.pop, shift: Array.prototype.shift };
    function swap(v) { Array.prototype.push = function () { return 'swapped'; }; return v; }
    const b = [];
    let sw = '';
    for (let i = 0; i < 300; i++) { const n = b.push(i === 200 ? swap(i) : xs[i % 3]); if (i >= 199 && i <= 202) sw += n + ','; Array.prototype.push = orig.push; }
    log.push(sw, b.length);
    let mid = 0;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) Array.prototype.shift = function () { return 1000; };
      if (i === 1500) Array.prototype.shift = orig.shift;
      if (i === 2000) Object.defineProperty(Array.prototype, 'pop', { get() { mid += 7; return orig.pop; }, configurable: true });
      if (i === 2500) Object.defineProperty(Array.prototype, 'pop', { value: orig.pop, writable: true, configurable: true });
      const a = [i, 1];
      mid += a.shift(xs[i % 3]) + a.pop(id(i));
    }
    log.push(mid);
    let zr = '';
    for (const m of ['push', 'pop', 'shift']) {
      Array.prototype[m] = 0;
      for (let i = 0; i < 30; i++) { try { [1, 2][m](xs[i % 3]); } catch (e) { if (i === 29) zr += e.constructor.name; } }
      Array.prototype[m] = orig[m];
    }
    log.push(zr);
    // A vm context's arrays.
    const vm = require('vm');
    const cf = vm.runInContext("(function (n, xs) { const a = []; let s = 0; for (let i = 0; i < n; i++) { s += a.push(xs[i % 2]); s += a.shift(xs[0]); } return s; })", vm.createContext({}));
    log.push(cf(2000, [5, 6]), cf(10, xs));
    console.log(log.join('|'));
"#;
    let want = "2006999|2013017|1,1,undefined,/1,1,undefined,/own1,undefined,undefined,/proto1,ppop,pshift,/1,1,undefined,/1,1,undefined,/TypeError,TypeError,TypeError,/TypeError,TypeError,TypeError,/TypeError,TypeError,TypeError,|200,201,202,203,|300|4376750|TypeErrorTypeErrorTypeError|13000|25\n";
    same_everywhere(source, want);
}

/// `Math.f(x)` computed inline: every function warmed, then `-0`, `NaN`,
/// `±Infinity`, halves (`Math.round(-0.5)`, `Math.round(2.5)`), the
/// largest non-integers, subnormals and values past `2^63`; two to four
/// arguments with `NaN` anywhere and `-0` against `+0`, `Math.imul`'s
/// wrap-around; no arguments and more than four; non-Number arguments
/// (converted, `valueOf` run); arguments read after the method
/// (`CallWithMethod`); `Math.f` replaced mid-loop and restored, made a
/// getter, replaced with `0` and deleted; another receiver with the same
/// method names; and another realm's `Math`.
#[test]
fn math_functions() {
    let source = r#"
    const log = [];
    const show = (v) => (Object.is(v, -0) ? '-0' : String(v));
    // Every inline function warmed on ordinary Numbers, then the edge values: -0, NaN, ±Infinity, halves, huge, tiny.
    const edge = [0, -0, NaN, Infinity, -Infinity, 0.5, -0.5, 1.5, 2.5, -2.5, -1.5, 0.49999999999999994, -0.49999999999999994,
      4503599627370495.5, 4503599627370497, -4503599627370497, 1e300, -1e300, 5e-324, -5e-324, 2 ** 31, -(2 ** 31), 2 ** 32 + 5, 2 ** 63, -(2 ** 63), 2 ** 64, 3.7, -3.7, -0.3, 7];
    function one(x) {
      return [Math.sqrt(x), Math.abs(x), Math.floor(x), Math.ceil(x), Math.trunc(x), Math.round(x), Math.clz32(x), Math.max(x), Math.min(x)].map(show).join(' ');
    }
    let warm = 0;
    for (let i = 0; i < 3000; i++) warm += one(i * 0.25 - 300).length;
    log.push(warm);
    for (const x of edge) log.push(one(x));
    // Two to four arguments: NaN anywhere, -0 against +0, Infinity; imul's wrap-around and its out-of-range arguments.
    function two(a, b) { return [Math.max(a, b), Math.min(a, b), Math.max(a, b, 1, -1), Math.min(b, a, 3), Math.imul(a, b)].map(show).join(' '); }
    for (let i = 0; i < 3000; i++) warm += two(i, 3000 - i).length;
    const pairs = [[0, -0], [-0, 0], [-0, -0], [NaN, 1], [1, NaN], [Infinity, -Infinity], [0xffffffff, 5], [2 ** 31, 2], [-(2 ** 31), -1], [123456789, 987654321], [2 ** 63, 3], [3.9, -2.9], [1e20, 7], [NaN, NaN]];
    for (const [a, b] of pairs) log.push(two(a, b));
    // No arguments, and more than four (the call's); non-Number arguments (converted, valueOf runs).
    log.push([Math.max(), Math.min(), Math.max(1, 2, 3, 4, 5), Math.min(5, 4, 3, 2, 1), Math.round()].map(show).join(' '));
    let calls = 0;
    const obj = { valueOf() { calls++; return -2.5; } };
    let conv = '';
    for (let i = 0; i < 300; i++) { const v = i % 3 === 0 ? obj : i % 3 === 1 ? '4.5' : i; const r = [Math.round(v), Math.abs(v), Math.max(v, 1), Math.imul(v, 3)].map(show).join(','); if (i < 3) conv += r + ';'; }
    log.push(conv, calls);
    // Arguments read after the method (`CallWithMethod`): element reads and nested calls.
    const xs = [-0, NaN, 2.5, -2.5, Infinity, -7.25, 0.5, -0.5];
    let w = '';
    for (let i = 0; i < 4000; i++) { const r = [Math.round(xs[i & 7]), Math.sqrt(xs[i & 7]), Math.max(xs[i & 7], Math.min(xs[(i + 1) & 7], 1)), Math.floor(xs[i & 7]), Math.clz32(xs[i & 7]), Math.abs(xs[i & 7])].map(show).join(','); if (i >= 3992) w += r + ';'; }
    log.push(w);
    // Math.f replaced mid-loop (then restored), at both kinds of site; a getter; a non-callable; another receiver with the same method names.
    const orig = Math.sqrt, ofloor = Math.floor, ys = [1, 4, 9, 16.5];
    let rs = 0, rw = 0;
    for (let i = 0; i < 4000; i++) {
      if (i === 1000) Math.sqrt = (v) => -v;
      if (i === 1500) Math.sqrt = orig;
      if (i === 2000) Object.defineProperty(Math, 'floor', { get() { rs += 0.5; return (v) => 100; }, configurable: true });
      if (i === 2500) Object.defineProperty(Math, 'floor', { value: ofloor, writable: true, configurable: true });
      rs += Math.sqrt(i) + Math.floor(i / 3);
      rw += Math.sqrt(ys[i & 3]) + Math.floor(ys[i & 3] / 3);
    }
    log.push(rs, rw);
    let nc = '';
    Math.abs = 0;
    for (let i = 0; i < 20; i++) { try { Math.abs(i); } catch (e) { if (i === 19) nc += e.constructor.name; } try { Math.abs(xs[i & 7]); } catch (e) { if (i === 19) nc += e.constructor.name; } }
    delete Math.abs;
    try { Math.abs(1); } catch (e) { nc += e.constructor.name; }
    log.push(nc);
    const fake = { max(a, b) { return 'fake' + a + b; }, sqrt(v) { return 'fs' + v; } };
    let fk = '';
    for (let i = 0; i < 300; i++) { const m = i % 2 ? fake : Math; const r = String(m.max(i, 2)) + String(m.sqrt(4)); if (i < 4) fk += r + ','; }
    log.push(fk);
    // Another realm's Math.
    const vm = require('vm');
    const cf = vm.runInContext("(function (n) { let s = 0; for (let i = 0; i < n; i++) s += Math.sqrt(i) + Math.max(i, 5) + Math.round(i / 2); return s; })", vm.createContext({}));
    log.push(cf(2000), cf(3));
    console.log(log.join('|'));
"#;
    let want = "145353|0 0 0 0 0 0 32 0 0|-0 0 -0 -0 -0 -0 32 -0 -0|NaN NaN NaN NaN NaN NaN 32 NaN NaN|Infinity Infinity Infinity Infinity Infinity Infinity 32 Infinity Infinity|NaN Infinity -Infinity -Infinity -Infinity -Infinity 32 -Infinity -Infinity|0.7071067811865476 0.5 0 1 0 1 32 0.5 0.5|NaN 0.5 -1 -0 -0 -0 32 -0.5 -0.5|1.224744871391589 1.5 1 2 1 2 31 1.5 1.5|1.5811388300841898 2.5 2 3 2 3 30 2.5 2.5|NaN 2.5 -3 -2 -2 -2 0 -2.5 -2.5|NaN 1.5 -2 -1 -1 -1 0 -1.5 -1.5|0.7071067811865475 0.49999999999999994 0 1 0 0 32 0.49999999999999994 0.49999999999999994|NaN 0.49999999999999994 -1 -0 -0 -0 32 -0.49999999999999994 -0.49999999999999994|67108863.99999999 4503599627370495.5 4503599627370495 4503599627370496 4503599627370495 4503599627370496 0 4503599627370495.5 4503599627370495.5|67108864 4503599627370497 4503599627370497 4503599627370497 4503599627370497 4503599627370497 31 4503599627370497 4503599627370497|NaN 4503599627370497 -4503599627370497 -4503599627370497 -4503599627370497 -4503599627370497 0 -4503599627370497 -4503599627370497|1e+150 1e+300 1e+300 1e+300 1e+300 1e+300 32 1e+300 1e+300|NaN 1e+300 -1e+300 -1e+300 -1e+300 -1e+300 32 -1e+300 -1e+300|2.2227587494850775e-162 5e-324 0 1 0 0 32 5e-324 5e-324|NaN 5e-324 -1 -0 -0 -0 32 -5e-324 -5e-324|46340.95001184158 2147483648 2147483648 2147483648 2147483648 2147483648 0 2147483648 2147483648|NaN 2147483648 -2147483648 -2147483648 -2147483648 -2147483648 0 -2147483648 -2147483648|65536.00003814697 4294967301 4294967301 4294967301 4294967301 4294967301 29 4294967301 4294967301|3037000499.97605 9223372036854776000 9223372036854776000 9223372036854776000 9223372036854776000 9223372036854776000 32 9223372036854776000 9223372036854776000|NaN 9223372036854776000 -9223372036854776000 -9223372036854776000 -9223372036854776000 -9223372036854776000 32 -9223372036854776000 -9223372036854776000|4294967296 18446744073709552000 18446744073709552000 18446744073709552000 18446744073709552000 18446744073709552000 32 18446744073709552000 18446744073709552000|1.9235384061671346 3.7 3 4 3 4 30 3.7 3.7|NaN 3.7 -4 -3 -3 -4 0 -3.7 -3.7|NaN 0.3 -1 -0 -0 -0 32 -0.3 -0.3|2.6457513110645907 7 7 7 7 7 29 7 7|0 -0 1 -0 0|0 -0 1 -0 0|-0 -0 1 -0 0|NaN NaN NaN NaN 0|NaN NaN NaN NaN 0|Infinity -Infinity Infinity -Infinity 0|4294967295 5 4294967295 3 -5|2147483648 2 2147483648 2 0|-1 -2147483648 1 -2147483648 -2147483648|987654321 123456789 987654321 3 -67153019|9223372036854776000 3 9223372036854776000 3 0|3.9 -2.9 3.9 -2.9 -6|100000000000000000000 7 100000000000000000000 3 -1250951168|NaN NaN NaN NaN 0|-Infinity Infinity 5 1 NaN|-2,2.5,1,-6;5,4.5,4.5,12;2,2,2,6;|400|-0,-0,NaN,-0,32,0;NaN,NaN,NaN,NaN,32,NaN;3,1.5811388300841898,2.5,2,30,2.5;-2,NaN,1,-3,0,2.5;Infinity,Infinity,Infinity,Infinity,32,Infinity;-7,NaN,0.5,-8,0,7.25;1,0.7071067811865476,0.5,0,32,0.5;-0,NaN,-0,-1,32,0.5;|1866395.5499142262|62866.76680202908|TypeErrorTypeErrorTypeError|22,fake12fs4,22,fake32fs4,|3058620.911765691|19.414213562373096\n";
    same_everywhere(source, want);
}

/// Array `shift()`: queues of at most one element (the inline removal) and
/// longer ones (the call's), inline elements and the `Vec`; length 0, a
/// length past the elements and a hole as the only element; holes read
/// through an index on `Array.prototype` and `Object.prototype`, and an
/// accessor at index 0 on `Array.prototype`; frozen, sealed,
/// non-extensible and non-writable-length arrays of length 0 and 1;
/// `shift` replaced mid-loop and restored, an own `shift`, another
/// prototype, a subclass, an array-like and primitives; and a `vm`
/// context's arrays.
#[test]
fn array_shift() {
    let source = r#"
    const log = [];
    // A queue of at most one element (the inline removal), and longer ones (the call's), inline elements and the Vec.
    function drain(n, k) { const q = []; let s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < k; j++) q.push(i * k + j); while (q.length) s += q.shift(); } return s; }
    log.push(drain(3000, 1), drain(500, 3), drain(100, 40));
    const big = []; for (let i = 0; i < 200; i++) big.push({ i });
    let bs = 0; for (let i = 0; i < 200; i++) bs += big.shift().i;
    log.push(bs, big.length);
    // Length 0: undefined, the length still 0; an empty array with extra length; a hole as the only element.
    const e = [];
    let es = '';
    for (let i = 0; i < 300; i++) { const r = e.shift(); if (i === 299) es += String(r) + e.length; }
    const sparse = []; sparse.length = 1;
    const holey = [, 1]; holey.length = 1;
    log.push(es, String(sparse.shift()), sparse.length, String(holey.shift()), holey.length);
    // A hole read through the prototype: an index on Array.prototype (and Object.prototype), then a setter there.
    Array.prototype[0] = 'proto0';
    let ph = '';
    for (let i = 0; i < 100; i++) { const a = []; a.length = 1; const r = a.shift(); if (i === 99) ph += r + a.length; }
    delete Array.prototype[0];
    Object.prototype[0] = 'obj0';
    { const a = [, 2]; a.length = 1; ph += ',' + a.shift(); }
    delete Object.prototype[0];
    let sets = 0;
    Object.defineProperty(Array.prototype, '0', { get() { return 'g'; }, set(v) { sets++; }, configurable: true });
    let gs = '';
    for (let i = 0; i < 200; i++) { const a = [i]; const r = a.shift(); if (i === 199) gs += r + ',' + a.length; const b = [i, i + 1]; const r2 = b.shift(); if (i === 199) gs += ',' + r2 + ',' + b.length + ',' + b[0]; }
    delete Array.prototype[0];
    log.push(ph, gs, sets);
    // Frozen, sealed, non-extensible, non-writable length, length 0 and 1.
    const odd = [Object.freeze([]), Object.freeze([1]), Object.seal([2]), Object.seal([]), Object.preventExtensions([3]), Object.defineProperty([4], 'length', { writable: false }), Object.defineProperty([], 'length', { writable: false })];
    let oe = [];
    for (let r = 0; r < 60; r++) for (const o of odd) { try { const v = o.shift(); if (r === 59) oe.push(String(v) + o.length); } catch (x) { if (r === 59) oe.push(x.constructor.name + o.length); } }
    log.push(oe.join());
    // shift replaced mid-loop, restored; own shift; another prototype; a subclass; array-likes and primitives.
    const orig = Array.prototype.shift;
    let ms = 0;
    for (let i = 0; i < 3000; i++) {
      if (i === 1000) Array.prototype.shift = function () { return 1000; };
      if (i === 1500) Array.prototype.shift = orig;
      const a = [i];
      ms += a.shift();
      if (i === 2000) a.shift = () => -5;
      if (i === 2000) ms += a.shift();
    }
    log.push(ms);
    const others = [Object.setPrototypeOf([1], { shift() { return 'p'; } }), new (class extends Array {})(), { length: 1, 0: 'like', shift: orig }, 'str', 5];
    let ot = '';
    for (let r = 0; r < 50; r++) for (const o of others) { try { const v = o.shift(); if (r === 49) ot += String(v) + ','; } catch (x) { if (r === 49) ot += x.constructor.name + ','; } }
    log.push(ot);
    // A vm context's arrays.
    const vm = require('vm');
    const cf = vm.runInContext("(function (n) { const q = []; let s = 0; for (let i = 0; i < n; i++) { q.push(i); s += q.shift(); } return s; })", vm.createContext({}));
    log.push(cf(2000), cf(3));
    console.log(log.join('|'));
"#;
    let want = "4498500|1124250|7998000|19900|0|undefined0|undefined|0|undefined|0|proto00,obj0|199,0,199,1,200|0|TypeError0,TypeError1,TypeError1,undefined0,undefined0,TypeError1,TypeError0|4373745|p,undefined,undefined,TypeError,TypeError,|1999000|3\n";
    same_everywhere(source, want);
}

/// Array higher-order built-ins (`forEach`, `map`, `filter`, `reduce`,
/// `reduceRight`, `some`, `every`, the `find` family, `flatMap`, `sort`),
/// the direct run on a proved site: callbacks that grow, shrink and write
/// the array mid-iteration; holes (and one read through `Array.prototype`);
/// `thisArg` with sloppy and strict callbacks; a callback that throws;
/// non-callable callbacks; `Array.prototype.map` replaced mid-loop and
/// restored, and an own `map`; subclasses, `Symbol.species` (on a subclass,
/// on a `constructor` and on `Array` mid-loop); array-likes, a proxy, a
/// frozen array and a `vm` context's arrays; nested and recursive calls.
#[test]
fn array_higher_order() {
    let source = r#"
const log = [];
// Warm every built-in on a plain array, then the cases that leave the direct run.
function all(a, k) {
  let s = 0;
  a.forEach((x, i) => { s += x * i; });
  s += a.map((x) => x + k).length;
  s += a.filter((x) => x & 1).length;
  s += a.reduce((p, x) => p + x, 0) + a.reduceRight((p, x) => p * 2 + x, 1);
  s += a.some((x) => x > k) ? 1 : 0;
  s += a.every((x) => x < 100) ? 2 : 0;
  s += (a.find((x) => x === k) ?? -1) + a.findIndex((x) => x === k) + (a.findLast((x) => x < k) ?? -2) + a.findLastIndex((x) => x > k);
  s += a.flatMap((x) => [x, x]).length;
  s += a.slice().sort((x, y) => y - x)[0];
  return s;
}
let w = 0;
for (let i = 0; i < 2000; i++) w += all([1, 2, 3, 4, 5, 6], i % 7);
log.push(w);
// A callback that grows, shrinks and writes the array mid-iteration.
function mut(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const a = [1, 2, 3, 4, 5];
    const seen = [];
    a.forEach((x, i, arr) => { seen.push(x); if (i === 1) arr.pop(); if (i === 2) arr.push(9); if (i === 0) arr[3] = 40; });
    const b = [1, 2, 3, 4];
    const m = b.map((x, i, arr) => { if (i === 0) arr.length = 2; return x * 10; });
    const c = [5, 6, 7];
    const f = c.filter((x, i, arr) => { arr[i + 1] = -1; return x > 0; });
    const d = [1, 2, 3];
    const red = d.reduce((p, x, i, arr) => { if (i === 1) arr.shift(); return p + x; });
    if (r === n - 1) out = seen.join() + ';' + JSON.stringify(m) + ';' + f.join() + ';' + red + ';' + a.join();
  }
  return out;
}
log.push(mut(500));
// Holes: skipped by forEach/map/filter/some/every/reduce, visited by find/findIndex.
function holes(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const a = [1, , 3, , 5];
    let c = 0;
    a.forEach(() => c++);
    const m = a.map((x) => x * 2);
    let fc = 0;
    a.find(() => { fc++; return false; });
    const ki = a.findIndex((x) => x === undefined);
    const red = a.reduce((p, x) => p + x, 0);
    if (r === n - 1) out = c + ',' + m.length + ',' + (1 in m) + ',' + fc + ',' + ki + ',' + red + ',' + a.filter(() => true).length;
  }
  return out;
}
log.push(holes(500));
Array.prototype[1] = 'P';
log.push(holes(3));
delete Array.prototype[1];
// thisArg, strict and sloppy callbacks.
const ctx = { k: 3 };
let ta = 0;
for (let i = 0; i < 500; i++) { [1, 2].forEach(function (x) { ta += x * this.k; }, ctx); ta += [1, 2].map(function () { return typeof this; }, 5)[0] === 'object' ? 1 : 0; ta += [1].some(function () { 'use strict'; return this === 7; }, 7) ? 1 : 0; }
log.push(ta);
// A callback that throws: the exception and how far the loop got.
let th = '';
for (let i = 0; i < 300; i++) {
  let seen = 0;
  try { [1, 2, 3].map((x) => { seen++; if (x === 2) throw new Error('at' + x); return x; }); } catch (e) { if (i === 299) th = e.message + seen; }
}
log.push(th);
// Non-callable callbacks.
const bad = [undefined, null, 1, 'f', {}, Symbol('s')];
let nc = '';
for (let i = 0; i < 60; i++) for (const b of bad) { try { [1].forEach(b); } catch (e) { if (i === 59) nc += e.constructor.name + ','; } try { [].map(b); } catch (e) { if (i === 59) nc += 'm' + e.constructor.name + ','; } }
log.push(nc);
// Array.prototype.map replaced mid-loop and restored; an own map; forEach deleted.
const origMap = Array.prototype.map;
let rm = 0;
for (let i = 0; i < 3000; i++) {
  if (i === 1000) Array.prototype.map = function (f) { return [f(100)]; };
  if (i === 1500) Array.prototype.map = origMap;
  const a = [i, 1];
  rm += a.map((x) => x + 1)[0];
  if (i === 2000) { a.map = () => [-7]; rm += a.map((x) => x)[0]; }
}
log.push(rm);
// Subclasses and species: the result's constructor.
class MyArr extends Array {}
let sp = '';
for (let i = 0; i < 300; i++) {
  const m = MyArr.from([1, 2, 3]);
  const r = m.map((x) => x * 2);
  const f = m.filter((x) => x > 1);
  if (i === 299) sp += (r instanceof MyArr) + ',' + (f instanceof MyArr) + ',' + r.join() + ',' + f.length;
}
class NoSpecies extends Array { static get [Symbol.species]() { return Array; } }
const ns = NoSpecies.from([1, 2]);
sp += ',' + (ns.map((x) => x) instanceof NoSpecies);
const plain = [1, 2, 3];
plain.constructor = { [Symbol.species]: function (n) { return { length: 0, n }; } };
const pm = plain.map((x) => x);
sp += ',' + pm.n + ',' + pm[2];
log.push(sp);
// Array.prototype.constructor's species changed mid-loop.
let sp2 = 0;
for (let i = 0; i < 1000; i++) {
  if (i === 500) Object.defineProperty(Array, Symbol.species, { get() { return function (n) { const o = []; o.tag = 'T'; return o; }; }, configurable: true });
  const r = [1, 2].map((x) => x);
  if (r.tag === 'T') sp2++;
}
log.push(sp2);
// Other receivers: array-likes, strings via call, a proxy, a frozen array, a vm context's array.
let ot = '';
const like = { length: 2, 0: 'a', 1: 'b', map: Array.prototype.map };
const px = new Proxy([1, 2, 3], {});
for (let i = 0; i < 200; i++) {
  const r = like.map((x) => x + i) + ';' + px.map((x) => x * 2).join() + ';' + Object.freeze([4, 5]).filter((x) => x > 4).join();
  if (i === 199) ot = r;
}
const vm = require('vm');
const cf = vm.runInContext('(function (n) { let s = 0; for (let i = 0; i < n; i++) s += [1, 2, 3].map((x) => x * i).reduce((p, x) => p + x); return s; })', vm.createContext({}));
log.push(ot, cf(2000), cf(3));
// Nested and recursive higher-order calls.
function deep(a, d) { return d === 0 ? a.length : a.map((x) => deep(a, d - 1)).reduce((p, x) => p + x, 0); }
let dp = 0;
for (let i = 0; i < 50; i++) dp += deep([1, 2, 3], 3);
log.push(dp);
console.log(log.join('|'));
"#;
    let want = "1032846|1,2,3,40,9;[10,20,null,null];5;3;1,2,3,40,9|3,5,false,5,1,9,3|4,5,true,5,3,1P35,4|5500|at22|TypeError,mTypeError,TypeError,mTypeError,TypeError,mTypeError,TypeError,mTypeError,TypeError,mTypeError,TypeError,mTypeError,|3926743|true,true,2,4,6,2,false,3,3|500|a199,b199;2,4,6;5|11994000|18|4050\n";
    same_everywhere(source, want);
}

/// Direct calls of static built-ins (`Array.isArray`, the `Number`
/// predicates, `Object.hasOwn`, `o.hasOwnProperty`, `String.fromCharCode`,
/// `Object.getPrototypeOf`, `Object.is`), with the method read at the call
/// and before the arguments: every kind of input (arrays, array subclasses,
/// proxies, revoked proxies, functions, primitives, BigInts, Symbols, edge
/// Numbers); `Object.hasOwn` on proxies (whose trap runs), strings, String
/// objects, arrays, symbols and objects whose shape and accessors change at
/// one site; `hasOwnProperty` shadowed on the object, replaced on
/// `Object.prototype` and on a class; the built-ins replaced, deleted and
/// restored mid-loop, and replaced by the Number `0` after a prototype
/// change (a memo whose empty proof was `0` took that for the built-in);
/// another realm's built-ins.
#[test]
fn static_builtins() {
    let source = r#"
const log = [];
const trap = [];
// Every built-in on every kind of input, at a CallMethod site and with the method read first (CallWithMethod).
const id = (x) => x;
const px = new Proxy([1], {});
const pxo = new Proxy({ a: 1 }, { has() { return true; }, getOwnPropertyDescriptor(t, k) { trap.push(String(k)); return Reflect.getOwnPropertyDescriptor(t, k); } });
const vals = [[], [1, 2], {}, { a: 1 }, px, pxo, function () {}, () => 1, 'str', '', 0, -0, 1.5, 2 ** 53, 2 ** 53 - 1, -(2 ** 53 - 1), 2 ** 52 + 0.5, 1e300, NaN, Infinity, -Infinity, null, undefined, true, 7n, Symbol.iterator, new Date(0), /x/, new Map(), Object.create(null), new (class extends Array {})()];
function preds(v) {
  return [Array.isArray(v), Number.isInteger(v), Number.isSafeInteger(v), Number.isFinite(v), Number.isNaN(v), Array.isArray(id(v)), Number.isInteger(id(v)), Number.isNaN(id(v))].map((b) => (b ? 1 : 0)).join('');
}
let pr = '';
for (let r = 0; r < 300; r++) { const s = vals.map(preds).join(','); if (r === 299) pr = s; }
log.push(pr);
// Object.is of every pair.
function same(a, b) { return Object.is(a, b) ? 1 : 0; }
function same2(a, b) { return Object.is(id(a), b) ? 1 : 0; }
let si = '';
const isv = [0, -0, NaN, 0 / 0, -NaN, 1, '1', 'a', 'a' + '', 1n, 1n, null, undefined, vals[0], vals[0], Infinity];
for (let r = 0; r < 50; r++) { let s = ''; for (const a of isv) for (const b of isv) s += '' + same(a, b) + same2(a, b); if (r === 49) si = s; }
log.push(si);
// Object.hasOwn and hasOwnProperty: own, inherited, accessors, arrays, strings, proxies, symbols, numbers as keys, objects whose shape changes.
const sym = Symbol('k');
const base = { inh: 1 };
const objs = [{ a: 1 }, Object.create(base), { get a() { return 1; } }, [1, 2], 'abc', new String('xy'), pxo, { [sym]: 1 }, { 1: 'one' }, Object.create(null)];
const keys = ['a', 'inh', '0', 1, 'length', sym, 'x', 'toString'];
let ho = '';
for (let r = 0; r < 100; r++) {
  let s = '';
  for (const o of objs) for (const k of keys) { try { s += Object.hasOwn(o, k) ? 1 : 0; } catch (e) { s += 'E'; } try { s += Object.prototype.hasOwnProperty.call(o, k) ? 1 : 0; } catch (e) { s += 'F'; } }
  if (r === 99) ho = s;
}
log.push(ho, trap.length);
let hn = '';
for (const k of [undefined, null]) { try { Object.hasOwn(k, 'a'); } catch (e) { hn += e.constructor.name; } }
log.push(hn);
// One site, one shape, then the shape changes (a property added, deleted, the key's answer changes).
function has(o, k) { return Object.hasOwn(o, k); }
function hop(o, k) { return o.hasOwnProperty(k); }
let sc = 0;
const o1 = { a: 1, b: 2 };
for (let i = 0; i < 3000; i++) {
  if (i === 1000) delete o1.a;
  if (i === 1500) o1.a = 5;
  if (i === 2000) Object.defineProperty(o1, 'c', { get() { return 1; }, configurable: true });
  if (i === 2500) delete o1.c;
  sc += has(o1, 'a') * 1 + has(o1, 'c') * 10 + hop(o1, 'a') * 100 + hop(o1, 'b') * 1000;
}
log.push(sc);
// hasOwnProperty shadowed on the object, replaced on Object.prototype, and on a class prototype.
let sh = '';
const o2 = { a: 1 };
for (let i = 0; i < 2000; i++) {
  if (i === 500) o2.hasOwnProperty = () => 'own';
  if (i === 700) delete o2.hasOwnProperty;
  const orig = Object.prototype.hasOwnProperty;
  if (i === 1000) Object.prototype.hasOwnProperty = function (k) { return 'patched' + k; };
  if (i === 1200) Object.prototype.hasOwnProperty = orig;
  const r = hop(o2, 'a');
  if (i === 600 || i === 800 || i === 1100 || i === 1999) sh += r + ',';
}
class K { hasOwnProperty() { return 'K'; } }
sh += hop(new K(), 'x') + ',';
try { hop(Object.create(null), 'a'); } catch (e) { sh += e.constructor.name; }
log.push(sh);
// The static built-ins replaced, deleted and restored mid-loop, and replaced by a non-function after a prototype change.
function many(i, v) { return [Array.isArray(v), Number.isInteger(i), Object.hasOwn({ q: 1 }, 'q'), Object.getPrototypeOf(v) === Array.prototype, Object.is(i, i), String.fromCharCode(65 + (i % 26))].map(String).join(''); }
let rp = '';
const saved = { isArray: Array.isArray, isInteger: Number.isInteger, hasOwn: Object.hasOwn, is: Object.is, gp: Object.getPrototypeOf, fcc: String.fromCharCode };
for (let i = 0; i < 3000; i++) {
  if (i === 1000) { Array.isArray = () => 'A'; Number.isInteger = () => 'I'; Object.hasOwn = () => 'H'; Object.is = () => 'S'; Object.getPrototypeOf = () => 'P'; String.fromCharCode = () => 'C'; }
  if (i === 1200) { Array.isArray = saved.isArray; Number.isInteger = saved.isInteger; Object.hasOwn = saved.hasOwn; Object.is = saved.is; Object.getPrototypeOf = saved.gp; String.fromCharCode = saved.fcc; }
  if (i === 1500) delete Array.isArray;
  if (i === 1600) Array.isArray = saved.isArray;
  let r;
  try { r = many(i, i & 1 ? [] : {}); } catch (e) { r = e.constructor.name; }
  if (i % 250 === 0 || i === 1100 || i === 1550) rp += r + ';';
}
log.push(rp);
let z = '';
for (const [obj, k] of [[Array, 'isArray'], [Number, 'isInteger'], [Object, 'hasOwn'], [Object, 'is']]) {
  const f = new Function('o', 'x', 'return o.' + k + '(x, x);');
  for (let i = 0; i < 2000; i++) f(obj, []);
  const keep = obj[k];
  obj[k] = 0;
  Array.prototype['zz' + k] = 1;
  try { z += String(f(obj, [])); } catch (e) { z += e.constructor.name; }
  try { z += String(f(obj, [])); } catch (e) { z += e.constructor.name; }
  obj[k] = keep;
  delete Array.prototype['zz' + k];
}
log.push(z);
// String.fromCharCode and getPrototypeOf on edge inputs.
let fc = '';
const units = [65, 65.9, -1, 255, 256, 65535, 65536 + 66, NaN, '67', 0x1f600, 233];
for (let r = 0; r < 100; r++) { let s = ''; for (const u of units) s += String.fromCharCode(u).charCodeAt(0) + ':'; if (r === 99) fc = s; }
log.push(fc);
let gp = '';
const gps = [{}, [], Object.create(null), function () {}, 'a', 5, true, Object.create({ tag: 'p' }), new Proxy({}, { getPrototypeOf() { return Array.prototype; } })];
for (let r = 0; r < 100; r++) { let s = ''; for (const g of gps) { const p = Object.getPrototypeOf(g); s += (p === null ? 'n' : p === Object.prototype ? 'O' : p === Array.prototype ? 'A' : p === Function.prototype ? 'F' : p === String.prototype ? 'S' : p.tag || '?'); } if (r === 99) gp = s; }
try { Object.getPrototypeOf(undefined); } catch (e) { gp += e.constructor.name; }
log.push(gp);
// A revoked proxy.
const rv = Proxy.revocable([], {});
rv.revoke();
let rr = '';
for (let i = 0; i < 300; i++) { try { Array.isArray(rv.proxy); } catch (e) { if (i === 299) rr = e.constructor.name; } }
log.push(rr);
// A vm context's built-ins.
const vm = require('vm');
const cf = vm.runInContext('(function (n) { let s = 0; const o = { a: 1 }; for (let i = 0; i < n; i++) { if (Array.isArray([i])) s++; if (Object.hasOwn(o, "a")) s++; if (o.hasOwnProperty("a")) s++; if (Number.isInteger(i / 2)) s++; s += String.fromCharCode(65).length; } return s; })', vm.createContext({}));
log.push(cf(2000), cf(3), Array.isArray(vm.runInContext('[]', vm.createContext({}))));
console.log(log.join('|'));
"#;
    let want = "10000100,10000100,00000000,00000000,10000100,00000000,00000000,00000000,00000000,00000000,01110010,01110010,00010000,01010010,01110010,01110010,01110010,01010010,00001001,00000000,00000000,00000000,00000000,00000000,00000000,00000000,00000000,00000000,00000000,00000000,10000100|11000000000000000000000000000000001100000000000000000000000000000000111111000000000000000000000000001111110000000000000000000000000011111100000000000000000000000000000000110000000000000000000000000000000011000000000000000000000000000000001111000000000000000000000000000011110000000000000000000000000000000011110000000000000000000000000000111100000000000000000000000000000000110000000000000000000000000000000011000000000000000000000000000000001111000000000000000000000000000011110000000000000000000000000000000011|1100000000000000000000000000000011000000000000000000111111000000000011111100000000001111110000001100000000000000000000000011000000000011000000000000000000000000|1600|TypeErrorTypeError|3257500|own,true,patcheda,patcheda,K,TypeError|falsetruetruefalsetrueA;falsetruetruefalsetrueQ;falsetruetruefalsetrueG;falsetruetruefalsetrueW;AIHfalseSC;AIHfalseSC;falsetruetruefalsetrueC;TypeError;TypeError;falsetruetruefalsetrueI;falsetruetruefalsetrueY;falsetruetruefalsetrueO;falsetruetruefalsetrueE;falsetruetruefalsetrueU;|TypeErrorTypeErrorTypeErrorTypeErrorTypeErrorTypeErrorTypeErrorTypeError|65:65:65535:255:256:65535:66:0:67:62976:233:|OAnFS??pATypeError|TypeError|9000|14|true\n";
    same_everywhere(source, want);
}

/// Compiled `for-in` loops (the key read, the liveness check, `o[k]` and
/// `o.hasOwnProperty(k)` through the loop's memo): objects of a few
/// layouts; inherited enumerable keys, an own key shadowing one, a
/// non-enumerable own key; the shape changing during the loop (keys deleted
/// before and after the current one, added, rewritten), an accessor defined
/// mid-loop by the body and a getter that deletes; `hasOwnProperty`
/// shadowed on the object, replaced on `Object.prototype` and restored, a
/// null-prototype object; the loop variable's object swapped for another
/// of the same keys; the prototype's keys changing mid-loop, nested loops
/// over one object, a key used on another object; arrays, strings, String
/// objects, a proxy, a `Map`, primitives, a class with a getter; a large
/// object turned into a dictionary mid-loop; a `vm` context's loop.
#[test]
fn for_in_loops() {
    let source = r#"
const log = [];
// The plain loop: own keys, their values, hasOwnProperty, on objects of a few layouts.
function sum(o) { let s = 0, ks = ''; for (const k in o) { if (o.hasOwnProperty(k)) { s += o[k]; ks += k; } else ks += '!' + k; } return ks + s; }
const shapes = [{ a: 1, b: 2, c: 3 }, { x: 10, y: 20 }, { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: 7, h: 8, i: 9, j: 10, k: 11, l: 12 }, {}];
let pl = '';
for (let r = 0; r < 600; r++) { const s = shapes.map(sum).join(','); if (r === 599) pl = s; }
log.push(pl);
// Inherited enumerable properties (and one shadowed by an own one), a non-enumerable own one.
const proto = { inh: 100, shadow: 1 };
const child = Object.create(proto);
child.own = 5; child.shadow = 7;
Object.defineProperty(child, 'hidden', { value: 99, enumerable: false });
let ih = '';
for (let r = 0; r < 300; r++) { const s = sum(child); if (r === 299) ih = s; }
log.push(ih);
// The shape changes during the loop: a later key deleted, a key added, an earlier key deleted, a value rewritten.
function mut(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const o = { a: 1, b: 2, c: 3, d: 4 };
    let s = '';
    for (const k in o) {
      if (k === 'a') { delete o.c; o.e = 5; }
      if (k === 'b') { delete o.a; o.d = 40; }
      s += k + (o.hasOwnProperty(k) ? 'y' : 'n') + o[k] + ';';
    }
    if (r === n - 1) out = s + Object.entries(o).join(' ');
  }
  return out;
}
log.push(mut(400));
// An accessor added mid-loop, a getter that deletes, a getter on the prototype.
function acc(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const o = { a: 1, b: 2, c: 3 };
    let s = '';
    for (const k in o) {
      if (k === 'a') Object.defineProperty(o, 'b', { get() { delete o.c; return 'G'; }, enumerable: true, configurable: true });
      s += k + o[k] + (o.hasOwnProperty(k) ? 1 : 0);
    }
    if (r === n - 1) out = s;
  }
  return out;
}
log.push(acc(300));
// hasOwnProperty shadowed on the object, replaced on Object.prototype mid-loop, and an object with a null prototype.
let hs = '';
const orig = Object.prototype.hasOwnProperty;
for (let r = 0; r < 600; r++) {
  const o = { a: 1, b: 2 };
  if (r === 200) o.hasOwnProperty = function (k) { return 'own:' + k; };
  if (r === 300) Object.prototype.hasOwnProperty = function (k) { return 'patched:' + k; };
  if (r === 400) Object.prototype.hasOwnProperty = orig;
  let s = '';
  for (const k in o) s += o.hasOwnProperty(k) + ',';
  if (r === 199 || r === 200 || r === 300 || r === 599) hs += s + '|';
}
const np = Object.create(null); np.z = 1;
for (const k in np) { try { np.hasOwnProperty(k); } catch (e) { hs += e.constructor.name; } }
log.push(hs);
// The loop's object replaced with a different-shaped object of the same key list mid-loop (the variable, not the loop's object).
let rp = '';
for (let r = 0; r < 300; r++) {
  let o = { a: 1, b: 2 };
  const other = { b: 20, a: 10 };
  let s = '';
  for (const k in o) { s += o[k]; o = other; s += o[k] + (o.hasOwnProperty(k) ? 'h' : '-'); }
  if (r === 299) rp = s;
}
log.push(rp);
// The prototype's enumerable keys change mid-loop; nested loops over the same object; a key used on another object.
let ne = '';
for (let r = 0; r < 300; r++) {
  const p = { pa: 1 };
  const o = Object.create(p); o.x = 1; o.y = 2;
  const o2 = { x: 'X', q: 'Q' };
  let s = '';
  for (const k in o) {
    if (k === 'x') p.pb = 2;
    for (const k2 in o) s += k + k2 + (o.hasOwnProperty(k2) ? '1' : '0');
    s += String(o2[k]) + o2.hasOwnProperty(k) + ';';
  }
  if (r === 299) ne = s;
}
log.push(ne);
// Other receivers: arrays (index keys), strings, String objects, a proxy, a Map, numbers, null, a class instance with a getter.
class G { constructor() { this.v = 1; } get g() { return 'gg'; } }
const odd = [[1, 2], 'ab', new String('cd'), new Proxy({ p: 1, q: 2 }, {}), new Map([[1, 2]]), 5, null, undefined, new G(), Object.assign(Object.create({ i: 1 }), { o: 2 })];
let od = '';
for (let r = 0; r < 200; r++) {
  let s = '';
  for (const v of odd) { for (const k in v) s += k + String(v[k]) + (Object.prototype.hasOwnProperty.call(v, k) ? 'o' : 'i') + (typeof v === 'object' && v !== null && 'hasOwnProperty' in v ? v.hasOwnProperty(k) : '') + ','; s += '/'; }
  if (r === 199) od = s;
}
log.push(od);
// Keys that are Number-like strings, Symbols (skipped), and a huge object turned into a dictionary mid-loop.
let dk = '';
for (let r = 0; r < 100; r++) {
  const o = { 2: 'two', 1: 'one', b: 'B', [Symbol('s')]: 'S' };
  for (let i = 0; i < 40; i++) o['p' + i] = i;
  let s = 0, t = '';
  for (const k in o) { if (k === 'p5') { for (let i = 10; i < 30; i++) delete o['p' + i]; } if (o.hasOwnProperty(k)) { const v = o[k]; s += typeof v === 'number' ? v : v.length; t += k[0]; } }
  if (r === 99) dk = t + s;
}
log.push(dk);
// A vm context's loop.
const vm = require('vm');
const cf = vm.runInContext('(function (n) { let s = 0; const o = { a: 1, b: 2, c: 3 }; for (let i = 0; i < n; i++) for (const k in o) if (o.hasOwnProperty(k)) s += o[k]; return s; })', vm.createContext({}));
log.push(cf(2000), cf(3));
console.log(log.join('|'));
"#;
    let want = "abc6,xy30,abcdefghijkl78,0|ownshadow!inh12|ay1;by2;dy40;b,2 d,40 e,5|a11bG1|true,true,|own:a,own:b,own:hasOwnProperty,|patched:a,patched:b,|true,true,|TypeError|110h2020h|xx1xy1xpa0xpb0Xtrue;yx1yy1ypa0ypb0undefinedfalse;pax1pay1papa0papb0undefinedfalse;|01otrue,12otrue,/0ao,1bo,/0cotrue,1dotrue,/p1otrue,q2otrue,/////v1otrue,/o2otrue,i1ifalse,/|12bpppppppppppppppppppp397|12000|18\n";
    same_everywhere(source, want);
}

/// A compiled `for-in`'s key list served from its loop's table with no
/// call: loops entered again and again over objects of one layout, keys
/// added and deleted between entries and by the body, enumerable keys
/// appearing on the prototype between entries and mid-loop, the prototype
/// swapped for one of the same layout and back, a prototype key made
/// non-enumerable; non-enumerable, frozen and accessor own keys, a
/// null-prototype object, a proxy, a dictionary; objects of one key list
/// but other prototypes, arrays and String objects.
#[test]
fn for_in_key_lists() {
    let source = r#"
const log = [];
// The loop entered again and again over objects of one layout (the key list
// served from the loop's table), then keys added and deleted between entries
// and during the loop.
function keys(o) { let s = ''; for (const k in o) s += k + o[k]; return s; }
const objs = [];
for (let i = 0; i < 8; i++) objs.push({ a: i, b: 2, c: 3 });
let ks = '';
for (let r = 0; r < 800; r++) {
  const o = objs[r & 7];
  if (r === 300) o.d = 4;
  if (r === 400) delete objs[1].b;
  if (r === 500) { objs[2].b = 'B'; delete objs[2].a; objs[2].a = 'A'; }
  const s = keys(o);
  if (r % 100 === 0 || r === 301 || r === 401 || r === 501 || r === 300 || r === 404 || r === 506) ks += s + ',';
}
log.push(ks);
// Keys added and deleted by the body, on every entry.
function grow(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const o = { a: 1, b: 2, c: 3 };
    let s = '';
    for (const k in o) { s += k; if (k === 'a') { o.z = 9; delete o.c; } }
    for (const k in o) s += k;
    if (r === n - 1) out = s;
  }
  return out;
}
log.push(grow(400));
// Enumerable keys appearing on the prototype mid-loop and between entries; the prototype swapped for one of the same layout.
const P = { pa: 1 };
const Q = { pa: 2 };
function inh(o) { let s = ''; for (const k in o) { s += k + o[k]; if (k === 'x' && o.x === 7) P.pz = 'Z'; } return s; }
let ih = '';
const ch = Object.create(P); ch.x = 1;
for (let r = 0; r < 700; r++) {
  if (r === 200) P.pb = 'b';
  if (r === 300) Object.setPrototypeOf(ch, Q);
  if (r === 400) Object.setPrototypeOf(ch, P);
  if (r === 500) ch.x = 7;
  if (r === 501) ch.x = 1;
  if (r === 600) Object.defineProperty(P, 'pb', { enumerable: false });
  const s = inh(ch);
  if (r % 100 === 0 || r === 199 || r === 501 || r === 502) ih += s + ',';
}
log.push(ih);
// Non-enumerable, frozen and accessor own keys; a null-prototype object; a proxy; a dictionary.
const np = Object.create(null); np.m = 1; np.n = 2;
const hid = { a: 1, b: 2 }; Object.defineProperty(hid, 'h', { value: 3, enumerable: false });
const fr = Object.freeze({ a: 1, b: 2 });
const ac = { a: 1, get g() { return 'G'; } };
const px = new Proxy({ a: 1, b: 2 }, { ownKeys(t) { return ['b', 'a']; } });
const dict = { a: 1, b: 2 }; for (let i = 0; i < 50; i++) dict['k' + i] = i; for (let i = 0; i < 48; i++) delete dict['k' + i];
let ot = '';
for (let r = 0; r < 300; r++) {
  let s = '';
  for (const o of [np, hid, fr, ac, px, dict]) s += keys(o) + '/';
  if (r === 0 || r === 299) ot += s;
}
log.push(ot);
// Objects that share a layout but not a prototype, one turning exotic (a host wrapper) - an array, a String object.
let mx = '';
for (let r = 0; r < 300; r++) {
  const o = r % 3 === 0 ? { a: 1 } : r % 3 === 1 ? Object.create({ q: 1 }, { a: { value: 2, enumerable: true } }) : Object.assign(Object.create(null), { a: 3 });
  const s = keys(o) + keys([r & 1, 2]) + keys(new String('xy'));
  if (r >= 297) mx += s + ',';
}
log.push(mx);
console.log(log.join('|'));
"#;
    let want = "a0b2c3,a4b2c3,a0b2c3,a4b2c3d4,a5b2c3,a0b2c3,a1c3,a4b2c3d4,a4b2c3d4,a5b2c3,bBc3aA,a0b2c3,a4b2c3d4,|ababz|x1pa1,x1pa1,x1pa1,x1pa1pbb,x1pa2,x1pa1pbb,x7pa1pbb,x1pa1pbbpzZ,x1pa1pbbpzZ,x1pa1pzZ,|m1n2/a1b2/a1b2/a1gG/b2a1/a1b2k4848k4949/m1n2/a1b2/a1b2/a1gG/b2a1/a1b2k4848k4949/|a101120x1y,a2q100120x1y,a301120x1y,\n";
    same_everywhere(source, want);
}

/// `Object.prototype.hasOwnProperty.call(o, k)` and `has.call(o, k)`
/// (the method read into a variable) in compiled `for-in` loops: objects
/// of a few layouts, inherited keys; keys deleted and added by the body;
/// `hasOwnProperty` replaced on `Object.prototype` and restored;
/// `Function.prototype.call` replaced and restored, an own `call` on the
/// function added and deleted; the variable rebound to another function;
/// another object tested with the loop's key; a proxy, a null-prototype
/// object, arrays, strings, String objects, primitives, `null` and
/// `undefined` receivers.
#[test]
fn for_in_has_own_call() {
    let source = r#"
const log = [];
// `Object.prototype.hasOwnProperty.call(o, k)` and the method read once into a variable, in a for-in.
const has = Object.prototype.hasOwnProperty;
function own1(o) { let s = ''; for (const k in o) s += k + (Object.prototype.hasOwnProperty.call(o, k) ? 1 : 0); return s; }
function own2(o) { let s = ''; for (const k in o) if (has.call(o, k)) s += k + o[k]; return s; }
const pr = { inh: 1 };
const shapes = [{ a: 1, b: 2 }, Object.assign(Object.create(pr), { x: 5 }), { p: 1, q: 2, r: 3 }];
let w = '';
for (let r = 0; r < 600; r++) { const s = shapes.map(own1).join() + ';' + shapes.map(own2).join(); if (r === 599) w = s; }
log.push(w);
// Keys deleted and added by the body before the test; an own key deleted from the prototype.
function mut(n) {
  let out = '';
  for (let r = 0; r < n; r++) {
    const o = Object.assign(Object.create({ pk: 0 }), { a: 1, b: 2, c: 3 });
    let s = '';
    for (const k in o) {
      if (k === 'a') { delete o.b; o.d = 4; }
      if (k === 'c') { o.pk = 'own'; }
      s += k + (has.call(o, k) ? 'y' : 'n') + (Object.prototype.hasOwnProperty.call(o, k) ? 'Y' : 'N');
    }
    if (r === n - 1) out = s;
  }
  return out;
}
log.push(mut(400));
// hasOwnProperty replaced on Object.prototype (the variable keeps the original), then restored.
const orig = Object.prototype.hasOwnProperty;
let rep = '';
for (let r = 0; r < 600; r++) {
  if (r === 200) Object.prototype.hasOwnProperty = function (k) { return 'P' + k; };
  if (r === 400) Object.prototype.hasOwnProperty = orig;
  const o = { a: 1, b: 2 };
  let s = '';
  for (const k in o) s += Object.prototype.hasOwnProperty.call(o, k) + ':' + has.call(o, k) + ',';
  if (r === 199 || r === 200 || r === 399 || r === 400) rep += s + '|';
}
log.push(rep);
// `.call` replaced on Function.prototype mid-run, an own `call` on the function, then both restored.
const fcall = Function.prototype.call;
let fc = '';
for (let r = 0; r < 700; r++) {
  if (r === 200) Function.prototype.call = function (t, k) { return 'C' + k; };
  if (r === 300) Function.prototype.call = fcall;
  if (r === 400) has.call = function (t, k) { return 'own' + k; };
  if (r === 500) delete has.call;
  const o = { a: 1 };
  let s = '';
  for (const k in o) s += String(has.call(o, k)) + String(Object.prototype.hasOwnProperty.call(o, k));
  if (r % 100 === 0 || r === 199 || r === 299 || r === 399 || r === 499) fc += s + ',';
}
log.push(fc);
// The variable rebound to another function mid-loop; another object (not the loop's) tested.
let hv = has;
let rb = '';
for (let r = 0; r < 300; r++) {
  if (r === 150) hv = function (k) { return 'f' + this.a + k; };
  if (r === 250) hv = has;
  const o = { a: 1, b: 2 };
  const o2 = { b: 3 };
  let s = '';
  for (const k in o) s += hv.call(o, k) + '' + has.call(o2, k) + ',';
  if (r === 149 || r === 150 || r === 299) rb += s;
}
log.push(rb);
// Proxies, null-prototype objects, arrays, strings and primitives.
const px = new Proxy({ a: 1, b: 2 }, { getOwnPropertyDescriptor(t, k) { return k === 'a' ? undefined : Reflect.getOwnPropertyDescriptor(t, k); } });
const np = Object.create(null); np.m = 1; np.n = 2;
let ex = '';
for (let r = 0; r < 300; r++) {
  let s = '';
  for (const v of [px, np, [7, 8], 'st', new String('S'), 5, null]) { for (const k in v) s += k + (has.call(v, k) ? 1 : 0) + (Object.prototype.hasOwnProperty.call(v, k) ? 1 : 0); s += '/'; }
  if (r === 299) ex = s;
}
let th = '';
for (const v of [null, undefined]) { try { has.call(v, 'x'); } catch (e) { th += e.constructor.name; } }
log.push(ex, th);
console.log(log.join('|'));
"#;
    let want = "a1b1,x1inh0,p1q1r1;a1b2,x5,p1q2r3|ayYcyYpkyY|true:true,true:true,|Pa:true,Pb:true,|Pa:true,Pb:true,|true:true,true:true,||truetrue,truetrue,truetrue,CaCa,CaCa,truetrue,truetrue,ownaowna,ownaowna,truetrue,truetrue,|truefalse,truetrue,f1afalse,f1btrue,truefalse,truetrue,|b11/m11n11/011111/011111/011///|TypeErrorTypeError\n";
    same_everywhere(source, want);
}

/// The receiver cache (a property or element site taking the heap slot an
/// earlier site on the same object walked): one object read and written
/// several times per call, its shape changing between calls (a key
/// deleted, frozen, an accessor defined, a getter that writes its
/// receiver); one register holding an object, an array, a typed array, a
/// string, a proxy and an array with a named property; an array grown and
/// shrunk between reads of its length and elements, then given a named
/// property and an index accessor; objects of one key set in other
/// layouts, a null-prototype one, the register replaced mid-iteration; a
/// getter that changes its receiver's layout between two reads.
#[test]
fn receiver_cache() {
    let source = r#"
const log = [];
// One object read and written several times per call, its shape changing between calls (and within one, by the body).
function rw(o) { let s = o.x + (o.y | 0); o.x = s % 9973; s += o.x * 2 + (o.z === undefined ? 0 : o.z); return s + (o.y | 0); }
const shapes = [{ x: 1, y: 2 }, { y: 2, x: 1 }, { x: 1, y: 2, z: 3 }, Object.create({ y: 5 }, { x: { value: 1, writable: true } })];
let a1 = 0;
for (let i = 0; i < 3000; i++) {
  const o = shapes[i & 3];
  if (i === 1000) delete shapes[0].y;
  if (i === 1500) { shapes[1].z = 7; Object.freeze(shapes[1]); }
  if (i === 2000) Object.defineProperty(shapes[2], 'y', { get() { return 100; } });
  if (i === 2500) shapes[3] = { x: 1, get y() { this.x = 50; return 2; } };
  a1 = (a1 + rw(o)) % 1000003;
}
log.push(a1, JSON.stringify(shapes));
// A register that holds an object, then an array, a typed array, a string, a proxy: the property and element sites on it.
function mix(v) { let s = ''; s += v.length; s += v[0]; s += v.length; s += v.k; s += v[1]; s += v.k; return s; }
const vals = [[1, 2], { length: 9, 0: 'z', k: 'K' }, new Uint8Array([3, 4]), 'st', new Proxy([5, 6], {}), Object.assign([7, 8], { k: 'ak' })];
let a2 = '';
for (let i = 0; i < 1200; i++) { const s = mix(vals[i % 6]); if (i >= 1194) a2 += s + ','; }
log.push(a2);
// An array grown and shrunk between reads of its length and elements; a named property added (side state) mid-run.
function grow(arr, n) { let s = 0; for (let i = 0; i < n; i++) { s += arr.length; arr.push(i); s += arr[arr.length - 1] + arr.length; if (arr.length > 5) { arr.pop(); arr.pop(); } s += arr[0]; } return s; }
const ga = [1];
let a3 = 0;
for (let r = 0; r < 300; r++) { if (r === 150) ga.extra = 'e'; if (r === 200) Object.defineProperty(ga, 0, { get() { return 42; }, configurable: true }); a3 += grow(ga, 10); }
log.push(a3, ga.length, ga[0]);
// A loop over objects of one key set whose layouts differ, and an object replaced in the loop's register mid-iteration.
function walk(list) { let s = 0; for (let i = 0; i < list.length; i++) { let o = list[i]; s += o.a + o.b; if (o.a === 3) o = { a: 100, b: 200 }; s += o.a * o.b; } return s; }
const list = [{ a: 1, b: 2 }, { b: 2, a: 3 }, { a: 5, b: 6, c: 7 }, Object.assign(Object.create(null), { a: 8, b: 9 })];
let a4 = 0;
for (let r = 0; r < 500; r++) a4 += walk(list);
log.push(a4);
// A getter that changes its receiver's layout between two reads of the same object.
const g = { v: 1, get w() { delete this.v; this.v = 2; this.u = 3; return 10; } };
function gr(o) { return o.v + o.w + o.v + (o.u || 0); }
let a5 = 0;
for (let r = 0; r < 400; r++) { a5 += gr(r % 2 ? g : { v: 5, w: 6 }); }
log.push(a5);
console.log(log.join('|'));
"#;
    let want = "496254|[{\"x\":501},{\"y\":2,\"x\":751,\"z\":7},{\"x\":6055,\"y\":100,\"z\":3},{\"x\":50,\"y\":2}]|212undefined2undefined,9z9KundefinedK,232undefined4undefined,2s2undefinedtundefined,252undefined6undefined,272ak8ak,|87484|5|42|10070000|6599\n";
    same_everywhere(source, want);
}
