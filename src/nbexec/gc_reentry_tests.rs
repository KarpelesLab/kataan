//! Adversarial tests for collection inside host functions the engine calls
//! on its own behalf: a rooted host function (a scoped one, or a raw one
//! running a script through `Interp::run_rooted`) installed as a getter, a
//! setter, a proxy trap, a coercion method or a `Symbol.hasInstance`, and
//! reached through as many engine paths as possible (member access with and
//! without a receiver, `in`, `delete`, spread, destructuring, `for-in`,
//! template literals, `instanceof`, `super`, `Reflect`, built-ins...).
//!
//! Each host function collects (many minor and full collections, a tiny
//! pinned trigger) whenever its call qualifies as active, then forwards to
//! a JS implementation. Whatever the Rust frames between the VM and the
//! host function hold must survive: the tests run in GC-verification mode
//! (a use of a swept object is counted) and check every result.

use crate::nanbox::NanBox;
use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use core::cell::Cell;

/// How many collections ran inside host functions (calls that qualified as
/// active), summed over the interpreter's life.
type Hits = Rc<Cell<u32>>;

fn parse_static(src: &str) -> &'static crate::ast::Program {
    let program = Parser::parse_program(src).expect("parse");
    alloc::boxed::Box::leak(alloc::boxed::Box::new(program))
}

/// The churn a host function runs: enough allocation to cross a pinned
/// trigger of 64 a few dozen times (every fourth collection a full one).
const CHURN: &str = "for (var _ci = 0; _ci < 1500; _ci++) { var _ct = { k: _ci, s: 'c' + _ci }; }";

/// An interpreter with the two collecting host functions:
///
/// * `H` — a scoped host function: calls `__churn()` (a VM function: it
///   collects when `H`'s call is active), then returns
///   `__impl.apply(this, arguments)`.
/// * `R` — a raw host function: runs [`CHURN`] through `run_rooted` (it
///   collects when the call is active), then returns
///   `__impl.apply(this, arguments)`.
fn reentry_interp(hits: &Hits) -> Interp {
    let mut interp = Interp::new();
    interp.realm_mut().enable_gc_verify(false);
    let h = hits.clone();
    interp.register_global_scoped_fn("H", 0, move |s, this, args| {
        let g = s.global();
        let churn = s.get(g, "__churn")?;
        let undef = s.undefined();
        let before = s.interp_cycles();
        s.call(churn, undef, &[])?;
        let after = s.interp_cycles();
        h.set(h.get() + (after - before));
        let imp = s.get(g, "__impl")?;
        s.call(imp, this, args)
    });
    let h = hits.clone();
    let churn = parse_static(CHURN);
    let r = interp.register_fn("R", 0, move |cx, this, args| {
        let interp = cx.interp_mut();
        let before = interp.realm().gc_cycle_count();
        let mut keep = alloc::vec![this];
        keep.extend_from_slice(args);
        interp
            .run_rooted(churn, &keep)
            .map_err(|e| interp.exec_error_value(e))?;
        let after = interp.realm().gc_cycle_count();
        h.set(h.get() + (after - before));
        let g = cx.global();
        let imp = cx.get(g, "__impl")?;
        cx.call(imp, this, args)
    });
    let h = hits.clone();
    let probe = interp.register_fn("hits", 0, move |_cx, _this, _args| {
        Ok(NanBox::number(f64::from(h.get())))
    });
    interp.with_ctx(|cx| {
        let g = cx.global();
        cx.set_property(g, "R", r).expect("define R");
        cx.set_property(g, "hits", probe).expect("define hits");
    });
    run_on(
        &mut interp,
        &format!("function __churn() {{ {CHURN} }} var __impl = function () {{}}; 0"),
    );
    interp.realm_mut().pin_gc_threshold(64);
    interp
}

fn run_on(interp: &mut Interp, src: &str) -> String {
    let program = parse_static(src);
    match interp.run(program) {
        Ok(v) => interp.realm().to_display_string(v),
        Err(e) => {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            format!("threw {}: {}", t.name, t.message)
        }
    }
}

/// One scenario: a program (`HOSTFN` stands for the host function) and the
/// result it must produce.
struct Case {
    name: &'static str,
    src: &'static str,
    want: &'static str,
}

const CASES: &[Case] = &[
    Case {
        name: "getter on the prototype chain",
        src: "__impl = function () { return { v: 'g' + 1 }; };
              var o = Object.create(Object.defineProperty({}, 'x', { get: HOSTFN }));
              function f(o) { var a = { keep: [1, 2] }; var r = o.x; return a.keep[1] + r.v; }
              f(o)",
        want: "2g1",
    },
    Case {
        name: "getter, computed fresh key",
        src: "__impl = function () { return 'v' + this.n; };
              var p = Object.defineProperty({ n: 7 }, 'key7', { get: HOSTFN });
              function f(o, n) { return o['key' + n] + '/' + o.n; }
              f(p, 7)",
        want: "v7/7",
    },
    Case {
        name: "getter on a primitive's prototype",
        src: "__impl = function () { 'use strict'; return typeof this + ':' + this.length; };
              Object.defineProperty(String.prototype, 'zz', { get: HOSTFN, configurable: true });
              function f(s) { return s.zz; }
              var r = f('ab' + 'cd'); delete String.prototype.zz; r",
        want: "string:4",
    },
    Case {
        name: "setter",
        src: "__impl = function (v) { this.seen = v; };
              var o = Object.defineProperty({}, 'y', { set: HOSTFN });
              function f(o) { o.y = { a: 'set' + 1 }; return o.seen.a; }
              f(o)",
        want: "set1",
    },
    Case {
        name: "setter, computed key and compound assignment",
        src: "__impl = function (v) { if (arguments.length) this._z = v; return this._z; };
              var o = Object.defineProperty({ _z: 'a' }, 'zk', { get: HOSTFN, set: HOSTFN });
              function f(o, k) { o['z' + k] += 'b'; return o._z; }
              f(o, 'k')",
        want: "ab",
    },
    Case {
        name: "proxy get trap",
        src: "__impl = function (t, k, r) { return Reflect.get(t, k, r); };
              var p = new Proxy({ a: { b: 'deep' } }, { get: HOSTFN });
              function f(p) { return p.a.b + p['a'].b; }
              f(p)",
        want: "deepdeep",
    },
    Case {
        name: "proxy get trap, fresh index key",
        src: "__impl = function (t, k) { return k + '=' + t[k]; };
              var p = new Proxy([10, 20, 30], { get: HOSTFN });
              function f(p, i) { return p[i + 1]; }
              f(p, 1)",
        want: "2=30",
    },
    Case {
        name: "proxy has trap (in)",
        src: "__impl = function (t, k) { return k in t; };
              var p = new Proxy({ ab: 1 }, { has: HOSTFN });
              function f(p, a) { return [(a + 'b') in p, 'zz' in p].join(); }
              f(p, 'a')",
        want: "true,false",
    },
    Case {
        name: "proxy deleteProperty trap",
        src: "__impl = function (t, k) { return delete t[k]; };
              var t = { ab: 1, cd: 2 };
              var p = new Proxy(t, { deleteProperty: HOSTFN });
              function f(p, a) { return delete p[a + 'b']; }
              [f(p, 'a'), Object.keys(t).join()].join('|')",
        want: "true|cd",
    },
    Case {
        name: "proxy set trap",
        src: "__impl = function (t, k, v) { t[k] = v; return true; };
              var t = {};
              var p = new Proxy(t, { set: HOSTFN });
              function f(p, a) { p[a + 'x'] = { v: a }; return t.qx.v; }
              f(p, 'q')",
        want: "q",
    },
    Case {
        name: "proxy ownKeys trap (for-in)",
        src: "__impl = function (t) { return Reflect.ownKeys(t); };
              var p = new Proxy({ a: 1, b: 2 }, { ownKeys: HOSTFN });
              function f(p) { var ks = []; for (var k in p) ks.push(k); return ks.join(); }
              f(p)",
        want: "a,b",
    },
    Case {
        name: "for-in, a proxy prototype's ownKeys trap",
        src: "__impl = function (t) { return Reflect.ownKeys(t); };
              var proto = new Proxy({ pa: 1 }, { ownKeys: HOSTFN });
              function f() {
                var o = Object.create(proto);
                o[0] = 'x'; o[1] = 'y'; o[2] = 'z'; o['k' + 1] = 1;
                var ks = []; for (var k in o) ks.push(k); return ks.join();
              }
              f()",
        want: "0,1,2,k1,pa",
    },
    Case {
        name: "for-in, a proxy prototype's getOwnPropertyDescriptor trap",
        src: "__impl = function (t, k) { return Reflect.getOwnPropertyDescriptor(t, k); };
              var proto = new Proxy({ pa: 1, pb: 2 }, { getOwnPropertyDescriptor: HOSTFN });
              function f() {
                var o = Object.create(proto);
                o[0] = 'x'; o[1] = 'y'; o['k' + 1] = 1;
                var ks = []; for (var k in o) ks.push(k); return ks.join();
              }
              f()",
        want: "0,1,k1,pa,pb",
    },
    Case {
        name: "for-in, a proxy prototype's getPrototypeOf trap",
        src: "__impl = function (t) { return Reflect.getPrototypeOf(t); };
              var proto = new Proxy(Object.create({ deep: 1 }, { pa: { value: 1, enumerable: true } }),
                                    { getPrototypeOf: HOSTFN });
              function f() {
                var o = Object.create(proto);
                o[0] = 'x'; o[1] = 'y'; o['k' + 1] = 1;
                var ks = []; for (var k in o) ks.push(k); return ks.join();
              }
              f()",
        want: "0,1,k1,pa,deep",
    },
    Case {
        name: "object spread, own enumerable getter",
        src: "__impl = function () { return { g: 1 }; };
              function f() {
                var o = { 0: { a: 1 }, 1: { b: 2 } };
                o['k' + 1] = { c: 3 };
                Object.defineProperty(o, 'g', { get: HOSTFN, enumerable: true });
                o.z = { d: 4 };
                var c = { ...o };
                return [c[0].a, c[1].b, c.k1.c, c.g.g, c.z.d, Object.keys(c).join()].join();
              }
              f()",
        want: "1,2,3,1,4,0,1,k1,g,z",
    },
    Case {
        name: "object spread, proxy traps",
        src: "__impl = function (t, k) { return arguments.length === 1 ? Reflect.ownKeys(t)
                  : Reflect.getOwnPropertyDescriptor(t, k); };
              function f() {
                var t = { 0: { a: 1 }, 1: { b: 2 } };
                t['k' + 1] = { c: 3 };
                var p1 = new Proxy(t, { ownKeys: HOSTFN });
                var p2 = new Proxy(t, { getOwnPropertyDescriptor: HOSTFN });
                var c1 = { ...p1 }, c2 = { ...p2 };
                return [c1[0].a, c1.k1.c, Object.keys(c1).join(), c2[1].b, Object.keys(c2).join()].join();
              }
              f()",
        want: "1,3,0,1,k1,2,0,1,k1",
    },
    Case {
        name: "object rest destructuring",
        src: "__impl = function () { return 'G'; };
              function f() {
                var o = { 0: { a: 1 }, x: 1 };
                o['k' + 1] = { c: 3 };
                Object.defineProperty(o, 'g', { get: HOSTFN, enumerable: true });
                var { x, ...rest } = o;
                return [x, rest[0].a, rest.k1.c, rest.g, Object.keys(rest).join()].join();
              }
              f()",
        want: "1,1,3,G,0,k1,g",
    },
    Case {
        name: "destructuring through a getter",
        src: "__impl = function () { return { inner: ['q' + 1] }; };
              function f() {
                var o = Object.defineProperty({}, 'g', { get: HOSTFN });
                var { g: { inner: [first] } } = o;
                return first;
              }
              f()",
        want: "q1",
    },
    Case {
        name: "template literal, valueOf / toString / @@toPrimitive",
        src: "__impl = function () { return 'P' + 1; };
              function f() {
                var a = { toString: HOSTFN }, b = { [Symbol.toPrimitive]: HOSTFN };
                var c = { valueOf: HOSTFN, toString: null };
                return `${a}|${b}|${'x' + 1}` + '|' + (c + '') + '|' + String(a);
              }
              f()",
        want: "P1|P1|x1|P1|P1",
    },
    Case {
        name: "@@toPrimitive read through a getter",
        src: "__impl = function () { return function () { return 'tp'; }; };
              function f() {
                var o = Object.defineProperty({}, Symbol.toPrimitive, { get: HOSTFN });
                return `${o}` + (o + '!');
              }
              f()",
        want: "tptp!",
    },
    Case {
        name: "property key coercion",
        src: "__impl = function () { return 'k' + 2; };
              function f() {
                var key = { toString: HOSTFN };
                var o = { k2: { v: 'ok' } };
                o[key].w = 1;
                return o[key].v + (key in o) + delete o[key];
              }
              f()",
        want: "oktruetrue",
    },
    Case {
        name: "relational operators with valueOf",
        src: "__impl = function () { return 5; };
              function f() {
                var o = { valueOf: HOSTFN };
                return [o < 6, o > 4, o == 5, +o, -o, o * 2, o - 1].join();
              }
              f()",
        want: "true,true,true,5,-5,10,4",
    },
    Case {
        name: "instanceof with Symbol.hasInstance",
        src: "__impl = function (v) { return v.tag === 'z' + 1; };
              function f() {
                var C = { [Symbol.hasInstance]: HOSTFN };
                var D = Object.defineProperty(function () {}, Symbol.hasInstance, { get: function () { return HOSTFN; } });
                return [({ tag: 'z1' }) instanceof C, ({ tag: 'no' }) instanceof C, ({ tag: 'z1' }) instanceof D].join();
              }
              f()",
        want: "true,false,true",
    },
    Case {
        name: "Symbol.hasInstance read through a getter",
        src: "__impl = function () { return function (v) { return v.k === 1; }; };
              function f() {
                var C = Object.defineProperty({}, Symbol.hasInstance, { get: HOSTFN });
                return [({ k: 1 }) instanceof C, ({ k: 2 }) instanceof C].join();
              }
              f()",
        want: "true,false",
    },
    Case {
        name: "super property get and set",
        src: "__impl = function (v) { if (arguments.length) { this.sv = v; return; } return { s: 'sup' }; };
              class A {}
              Object.defineProperty(A.prototype, 'x', { get: HOSTFN, set: HOSTFN });
              class B extends A {
                m(k) { var r = super.x.s; super[k] = { w: r }; return this.sv.w; }
              }
              new B().m('x')",
        want: "sup",
    },
    Case {
        name: "proxy handler chain (meta trap)",
        src: "__impl = function (t, k) { return k === 'get' ? function (t2, k2) { return 'via-' + k2; } : undefined; };
              var handler = new Proxy({}, { get: HOSTFN });
              var p = new Proxy({}, handler);
              function f(p, k) { return p[k + 1]; }
              f(p, 'n')",
        want: "via-n1",
    },
    Case {
        name: "proxy of proxy",
        src: "__impl = function (t, k, r) { return Reflect.get(t, k, r); };
              var inner = new Proxy({ a: { v: 'in' } }, { get: HOSTFN });
              var outer = new Proxy(inner, {});
              function f(p) { return p.a.v + ('a' in p); }
              f(outer)",
        want: "intrue",
    },
    Case {
        name: "callable proxy apply and construct traps",
        src: "__impl = function (t, th, args) { return Array.isArray(th) ? { n: th[0] + 1 } : { n: args[0] + 1 }; };
              var p = new Proxy(function () {}, { apply: HOSTFN, construct: HOSTFN });
              function f(p) { var a = p(1).n; var b = new p(2).n; return a + b; }
              f(p)",
        want: "5",
    },
    Case {
        name: "a host function as an iterator's next",
        src: "var __n = 0;
              __impl = function () { return __n < 3 ? { value: { i: __n++ }, done: false } : { done: true }; };
              function f() {
                var it = { [Symbol.iterator]() { return { next: HOSTFN }; } };
                var out = [];
                for (var v of it) out.push(v.i);
                __n = 0;
                var [a, b] = it;
                __n = 0;
                var arr = [...it];
                return out.join() + '|' + a.i + b.i + '|' + arr.length;
              }
              f()",
        want: "0,1,2|01|3",
    },
    Case {
        name: "@@iterator read through a getter",
        src: "__impl = function () { return function* () { yield { v: 'a' }; yield { v: 'b' }; }; };
              function f() {
                var o = Object.defineProperty({}, Symbol.iterator, { get: HOSTFN });
                var out = ''; for (var x of o) out += x.v;
                return out + [...o].length;
              }
              f()",
        want: "ab2",
    },
    Case {
        name: "a host function as a method call",
        src: "__impl = function (x) { return { r: this.base + x }; };
              function f() { var o = { base: 'b', m: HOSTFN }; return o.m('1').r + o['m']('2').r; }
              f()",
        want: "b1b2",
    },
    Case {
        name: "a method read through a getter, then called",
        src: "__impl = function () { return function (x) { return { r: x + 1 }; }; };
              function f() { var o = Object.defineProperty({}, 'm', { get: HOSTFN }); return o.m(1).r; }
              f()",
        want: "2",
    },
    Case {
        name: "built-ins reading through getters",
        src: "__impl = function () { return { k: this === undefined ? 'u' : 'g' }; };
              function f() {
                var al = Object.defineProperty({ length: 2, 1: 'b' }, 0, { get: HOSTFN, enumerable: true });
                var a = Array.prototype.map.call(al, function (x) { return typeof x === 'object' ? x.k : x; });
                var j = JSON.stringify(Object.defineProperty({ z: 1 }, 'q', { get: HOSTFN, enumerable: true }));
                var e = Object.entries(Object.defineProperty({}, 'w', { get: HOSTFN, enumerable: true }));
                var as = Object.assign({}, Object.defineProperty({}, 'v', { get: HOSTFN, enumerable: true }));
                return [a.join(), j, e[0][1].k, as.v.k, Reflect.get(al, 0, {}).k].join('|');
              }
              f()",
        want: "g,b|{\"z\":1,\"q\":{\"k\":\"g\"}}|g|g|g",
    },
    Case {
        name: "built-ins calling the host function as a callback",
        src: "__impl = function (x) { return typeof x === 'number' ? { v: x * 2 } : x; };
              function f() {
                var m = [1, 2, 3].map(HOSTFN).map(function (o) { return o.v; });
                var s = [3, 1, 2].sort(function (a, b) { return HOSTFN(a).v - HOSTFN(b).v; });
                var r = [1, 2].reduce(function (acc, x) { return acc + HOSTFN(x).v; }, 0);
                var fm = Array.from([4, 5], HOSTFN).map(function (o) { return o.v; });
                var st = JSON.stringify({ a: 1, b: [2] }, function (k, v) { return typeof v === 'number' ? v + 1 : v; });
                return [m.join(), s.join(), r, fm.join(), st].join('|');
              }
              f()",
        want: "2,4,6|1,2,3|6|8,10|{\"a\":2,\"b\":[3]}",
    },
    Case {
        name: "JSON.stringify toJSON and replacer as the host function",
        src: "__impl = function (k, v) { return arguments.length === 1 ? { j: 'J' + k } : v; };
              function f() {
                var o = { a: { toJSON: HOSTFN }, b: [1, { toJSON: HOSTFN }] };
                return JSON.stringify(o) + JSON.stringify({ x: [1, 'y'] }, HOSTFN);
              }
              f()",
        want: "{\"a\":{\"j\":\"Ja\"},\"b\":[1,{\"j\":\"J1\"}]}{\"x\":[1,\"y\"]}",
    },
    Case {
        name: "string methods with a host replacer / coercions",
        src: "__impl = function (m) { return '<' + m + '>'; };
              function f() {
                var s = 'abcabc'.replace(/b/g, HOSTFN) + 'x'.replace('x', HOSTFN);
                var o = { toString: function () { return 'Q'; }, valueOf: HOSTFN };
                return s + 'pad'.padStart(5, { toString: HOSTFN }) + [1, 2].join({ toString: HOSTFN });
              }
              f()",
        want: "a<b>ca<b>c<x><upad1<undefined>2",
    },
    Case {
        name: "with statement and global accessor",
        src: "__impl = function () { return { w: 'W' }; };
              Object.defineProperty(globalThis, 'gAcc', { get: HOSTFN, configurable: true });
              function f() { var a = gAcc.w; with ({ get q() { return 1; } }) { a += gAcc.w; } return a; }
              var r = f(); delete globalThis.gAcc; r",
        want: "WW",
    },
    Case {
        name: "optional chains and nullish reads",
        src: "__impl = function () { return { n: null, d: { e: 'E' } }; };
              function f() { var o = Object.defineProperty({}, 'g', { get: HOSTFN }); return (o?.g?.d?.e ?? 'x') + (o.g.n?.z ?? 'N'); }
              f()",
        want: "EN",
    },
    Case {
        name: "Reflect and Object built-ins over proxies",
        src: "__impl = function (t, k) { return arguments.length === 1 ? Reflect.ownKeys(t) : Reflect.getOwnPropertyDescriptor(t, k); };
              function f() {
                var t = { a: { v: 1 }, b: { v: 2 } };
                var p = new Proxy(t, { ownKeys: HOSTFN, getOwnPropertyDescriptor: HOSTFN });
                return [Object.keys(p).join(), Object.entries(p).length, Reflect.ownKeys(p).length,
                        JSON.stringify(p), Object.getOwnPropertyDescriptor(p, 'a').value.v].join('|');
              }
              f()",
        want: "a,b|2|2|{\"a\":{\"v\":1},\"b\":{\"v\":2}}|1",
    },
    Case {
        name: "proxy defineProperty and getPrototypeOf traps",
        src: "__impl = function (t, k, d) { return arguments.length === 1 ? Array.prototype : Reflect.defineProperty(t, k, d); };
              function f() {
                var t = {};
                var p = new Proxy(t, { defineProperty: HOSTFN, getPrototypeOf: HOSTFN });
                Object.defineProperty(p, 'k' + 1, { value: { v: 'dp' }, enumerable: true });
                p['k' + 2] = { v: 'set' };
                return [t.k1.v, t.k2.v, p instanceof Array, Object.getPrototypeOf(p) === Array.prototype].join();
              }
              f()",
        want: "dp,set,true,true",
    },
    Case {
        name: "RegExp methods called directly",
        src: "__impl = function (m) { return arguments.length > 1 ? '<' + m + '>' : 'b' + 'cab'; };
              function f() {
                var re = /b/g;
                var r1 = re[Symbol.replace]('abcabc', HOSTFN);
                var r2 = /(c)(a)/.exec({ toString: HOSTFN });
                var r3 = /a/g[Symbol.split]({ toString: HOSTFN });
                var r4 = /c/.test({ toString: HOSTFN });
                var r5 = /b/g[Symbol.match]({ toString: HOSTFN });
                return [r1, r2[0] + r2[1] + r2[2] + r2.index, r3.join('-'), r4, r5.join()].join('|');
              }
              f()",
        want: "a<b>ca<b>c|caca1|bc-b|true|b,b",
    },
    Case {
        name: "RegExp protocol with a host exec",
        src: "__impl = function (s) { return Object.assign(['m' + s.length], { index: 0, input: s }); };
              function f() {
                var re = /x/; re.exec = HOSTFN;
                var a = re.test('ab' + 'c');
                var b = RegExp.prototype[Symbol.match].call(re, 'q' + 1);
                var c = re[Symbol.replace]('zz' + 'z', '<$&>');
                return [a, b[0], c].join('|');
              }
              f()",
        want: "true|m2|<m3>z",
    },
    Case {
        name: "built-ins through call / apply / Reflect.apply",
        src: "__impl = function (x) { return { v: 'c' + x }; };
              function f() {
                var a = HOSTFN.call(null, 1).v + HOSTFN.apply(null, [2]).v + Reflect.apply(HOSTFN, null, [3]).v;
                var b = Array.prototype.map.call([4], HOSTFN)[0].v;
                var bound = HOSTFN.bind(null, 5);
                return a + b + bound().v + new Proxy(HOSTFN, {})(6).v;
              }
              f()",
        want: "c1c2c3c4c5c6",
    },
    Case {
        name: "a meta trap revoking the proxy it serves",
        src: "var __r;
              __impl = function (t, k) {
                __r.revoke();
                // (A `get` trap's third argument is the receiver: the proxy,
                // revoked now, so reading it throws. The trap ignores it.)
                return function (t2, k2, v) { return t2.secret.v + (v === undefined || k2 === 'secret' ? '' : '+' + v.w); };
              };
              function mk() {
                __r = Proxy.revocable({ secret: { v: 's' + 1 } }, new Proxy({}, { get: HOSTFN }));
                return __r.proxy;
              }
              function attempt(g) { try { return String(g()); } catch (e) { return e.constructor.name; } }
              function f() {
                return [attempt(function () { return mk().secret; }),
                        attempt(function () { return 'secret' in mk(); }),
                        attempt(function () { mk().x = { w: 'w' + 1 }; return 'set'; }),
                        attempt(function () { return Object.keys(mk()).length; })].join();
              }
              f()",
        want: "s1,true,set,TypeError",
    },
    Case {
        name: "a trap revoking its own proxy",
        src: "var __r;
              __impl = function (t, k) { __r.revoke(); return arguments.length === 1 ? ['a'] : t[k]; };
              function mk(h) {
                __r = Proxy.revocable({ a: { v: 'r' + 1 } }, h);
                return __r.proxy;
              }
              function attempt(g) { try { return String(g()); } catch (e) { return e.constructor.name; } }
              function f() {
                return [attempt(function () { return mk({ get: HOSTFN }).a.v; }),
                        attempt(function () { return Object.keys(mk({ ownKeys: HOSTFN })).join(); }),
                        attempt(function () { return JSON.stringify({ ...mk({ ownKeys: HOSTFN }) }); }),
                        attempt(function () { return Reflect.ownKeys(mk({ ownKeys: HOSTFN })).join(); })].join('|');
              }
              f()",
        want: "r1|TypeError|TypeError|a",
    },
    Case {
        name: "a trap emptying the key list it returned",
        src: "var __keys;
              __impl = function (t, k) { __keys.length = 0; return Reflect.getOwnPropertyDescriptor(t, k); };
              function f() {
                var s1 = Symbol('s' + 1), k1 = 'k' + 1;
                var t = {}; t[k1] = { v: 1 }; t[s1] = { v: 2 };
                var p = new Proxy(t, {
                  ownKeys: function () { __keys = ['k' + 1, s1]; s1 = null; return __keys; },
                  getOwnPropertyDescriptor: HOSTFN,
                });
                var c = { ...p };
                var syms = Object.getOwnPropertySymbols(c);
                return [c.k1.v, syms.length, String(syms[0]), c[syms[0]].v].join();
              }
              f()",
        want: "1,1,Symbol(s1),2",
    },
    Case {
        name: "bare global read, a lazy global's trigger",
        src: "__impl = function () {
                Object.defineProperty(globalThis, 'lazyG', { value: { v: 'L' + 1 }, writable: true, configurable: true });
                return globalThis.lazyG;
              };
              Object.defineProperty(globalThis, 'lazyG', { get: HOSTFN, configurable: true });
              function f() { var keep = { k: ['a', 'b'] }; var x = lazyG; return keep.k[1] + x.v + lazyG.v; }
              f()",
        want: "bL1L1",
    },
    Case {
        name: "bare global reads of an accessor, in a loop and as a callee",
        src: "var __n = 0;
              __impl = function () { __n++; return function (a) { return { r: a + __n }; }; };
              Object.defineProperty(globalThis, 'gFn', { get: HOSTFN, configurable: true });
              function f() {
                var out = [];
                for (var i = 0; i < 3; i++) out.push(gFn('x' + i).r);
                var t = typeof gFn;
                return out.join() + '|' + t + '|' + gFn.length;
              }
              var r = f(); delete globalThis.gFn; r",
        want: "x01,x12,x23|function|1",
    },
    Case {
        name: "bare global read, a proxy on the global object's chain",
        src: "__impl = function (t, k, r) { return k === 'pz' ? { v: 'P' + 1 } : Reflect.get(t, k, r); };
              var gp = Object.getPrototypeOf(globalThis);
              Object.setPrototypeOf(globalThis, new Proxy(Object.create(gp), {
                has: function (t, k) { return k === 'pz' || k in t; },
                get: HOSTFN,
              }));
              function f() { var keep = [{ a: 1 }]; var v = pz.v; return v + keep[0].a + pz.v; }
              var r = f(); Object.setPrototypeOf(globalThis, gp); r",
        want: "P11P1",
    },
    Case {
        name: "for-in over a proxy, its descriptor and prototype traps",
        src: "__impl = function (t, k) {
                return arguments.length === 2 ? Reflect.getOwnPropertyDescriptor(t, k) : Reflect.getPrototypeOf(t);
              };
              function f() {
                var t = Object.create({ inh: { v: 9 } });
                t.a = { v: 1 };
                t['k' + 1] = { v: 2 };
                Object.defineProperty(t, 'hid', { value: 3, enumerable: false });
                var p = new Proxy(t, { getOwnPropertyDescriptor: HOSTFN, getPrototypeOf: HOSTFN });
                var keys = [], vals = [];
                for (var k in p) { keys.push(k); vals.push(t[k].v); }
                var q = Object.create(p);
                q['z' + 1] = 0;
                for (var k2 in q) keys.push('q' + k2);
                return keys.join() + '|' + vals.join();
              }
              f()",
        want: "a,k1,inh,qz1,qa,qk1,qinh|1,2,9",
    },
    Case {
        name: "for-in over a proxy whose trap deletes keys and swaps the chain",
        src: "var __t, __s = 0;
              __impl = function (t, k) {
                if (arguments.length === 1) {
                  var ks = Reflect.ownKeys(t);
                  Object.setPrototypeOf(t, { ['x' + (++__s)]: 1 });
                  return ks;
                }
                if (k === 'b') delete __t.c;
                return Reflect.getOwnPropertyDescriptor(t, k);
              };
              function f() {
                __t = { a: 1, b: 2, c: 3 };
                var p = new Proxy(__t, { ownKeys: HOSTFN, getOwnPropertyDescriptor: HOSTFN });
                var ks = [];
                for (var k in p) ks.push(k + (k in __t));
                return ks.join();
              }
              f()",
        want: "atrue,btrue,x1true",
    },
];

/// Runs every [`CASES`] scenario with `host` (`H` or `R`) in a fresh
/// interpreter; returns the failures and the collections run inside the
/// host function per case.
fn run_cases(
    host: &str,
) -> (
    alloc::vec::Vec<String>,
    alloc::vec::Vec<(&'static str, u32)>,
) {
    let mut bad = alloc::vec::Vec::new();
    let mut active = alloc::vec::Vec::new();
    for case in CASES {
        let hits = Hits::default();
        let mut interp = reentry_interp(&hits);
        let src = case.src.replace("HOSTFN", host);
        let got = run_on(&mut interp, &src);
        let verify = interp.realm().gc_verify_hits();
        if got != case.want || verify != 0 {
            bad.push(format!(
                "[{host}] {}: got {got:?}, want {:?}; {verify} uses of swept objects",
                case.name, case.want
            ));
        }
        active.push((case.name, hits.get()));
    }
    (bad, active)
}

/// Which scenarios must collect inside the host function, and which must
/// not: a member access, a setter, a proxy trap, a coercion reached from a
/// VM frame, a bare global read, a `for-in` enumeration (rooting its key
/// list and chain across the traps), a call site's callee are vouched-for
/// positions (an audited VM operation, or the callee itself); a `RegExp`
/// method dispatched without a numbered call of its own is not.
fn check_activity(host: &str, active: &[(&'static str, u32)]) -> alloc::vec::Vec<String> {
    let must = [
        "getter on the prototype chain",
        "setter",
        "proxy get trap",
        "proxy has trap (in)",
        "proxy ownKeys trap (for-in)",
        "for-in, a proxy prototype's ownKeys trap",
        "for-in, a proxy prototype's getOwnPropertyDescriptor trap",
        "for-in, a proxy prototype's getPrototypeOf trap",
        "for-in over a proxy, its descriptor and prototype traps",
        "for-in over a proxy whose trap deletes keys and swaps the chain",
        "object spread, own enumerable getter",
        "template literal, valueOf / toString / @@toPrimitive",
        "a host function as an iterator's next",
        "a host function as a method call",
        "bare global read, a lazy global's trigger",
        "bare global reads of an accessor, in a loop and as a callee",
        "bare global read, a proxy on the global object's chain",
    ];
    let never = ["RegExp protocol with a host exec"];
    let mut bad = alloc::vec::Vec::new();
    for &(name, n) in active {
        #[cfg(feature = "std")]
        std::eprintln!("[{host}] {n:>4} collections inside: {name}");
        if must.contains(&name) && n == 0 {
            bad.push(format!("[{host}] {name}: no collection inside"));
        }
        if never.contains(&name) && n != 0 {
            bad.push(format!("[{host}] {name}: {n} collections inside"));
        }
    }
    bad
}

#[test]
fn host_accessors_traps_and_coercions_collect_soundly_scoped() {
    let (mut bad, active) = run_cases("H");
    bad.extend(check_activity("H", &active));
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn host_accessors_traps_and_coercions_collect_soundly_raw_run() {
    let (mut bad, active) = run_cases("R");
    bad.extend(check_activity("R", &active));
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
