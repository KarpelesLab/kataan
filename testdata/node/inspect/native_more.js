// Functions (classes, bound, async, generator), proxies (`showProxy` too),
// promises, and the options `colors`, `sorted`, `showHidden`, `compact`,
// `breakLength`, `getters`, `numericSeparator` and `maxStringLength`, which
// kataan formats natively (src/host/inspect_fast.rs): generated values under
// many option sets, then hand-picked layouts. The seed may be given as the
// first argument (for differential runs against Node); the recorded output
// is that of the default seed.
const util = require('util');
const N = +(process.argv[3] || 600);
let seed = +(process.argv[2] || 777);
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
const strs = ['', 'a', 'hello world', "it's", 'say "hi"', 'line1\nline2', 'ünïcödé', '日本語',
  'b'.repeat(30), 'x'.repeat(90), 'tab\there', 'esc\x1b[31mred'];
const keys = ['a', 'b', 'key', '_x', '1', '0', 'with space', 'zeta', '__proto__', 'é', 'B', 'aa'];
const syms = [Symbol('s'), Symbol(), Symbol('with space'), Symbol.iterator, Symbol.for('reg')];
class Point { constructor(x, y) { this.x = x; this.y = y; } }
class Point3 extends Point { constructor(x, y, z) { super(x, y); this.z = z; } }
class Empty {}
class WithStatic { static s = 1; static m() {} }
class Base {}
class Derived extends Base {}
const anonClass = (() => class {})();
const anonExt = (() => class extends Point {})();
function named(a, b) { return a + b; }
const arrow = () => 1;
const asyncArrow = async () => 1;
async function asyncNamed() {}
function* genFn() {}
async function* asyncGen() {}
const obj = { method() {}, get acc() { return 1; }, async am() {}, *gm() {} };
const bound = named.bind(null);
const boundClass = Point.bind(null);
const withProps = function wp() {};
withProps.a = 1;
withProps.b = 'two';
const nullProtoFn = function np() {};
Object.setPrototypeOf(nullProtoFn, null);
const taggedFn = function tf() {};
Object.defineProperty(taggedFn, Symbol.toStringTag, { value: 'Tg' });
const renamed = function orig() {};
Object.defineProperty(renamed, 'name', { value: 'new name' });
const noName = function () {};
Object.defineProperty(noName, 'name', { value: '' });
const fns = [named, arrow, asyncArrow, asyncNamed, genFn, asyncGen, obj.method,
  Object.getOwnPropertyDescriptor(obj, 'acc').get, obj.am, obj.gm, bound, boundClass,
  Point, Point3, Empty, WithStatic, Derived, anonClass, anonExt, withProps, nullProtoFn,
  taggedFn, renamed, noName, Math.max, Map, Array.prototype.push, function () {}, class {}];
const handlers = [{}, { get() { return 42; } }];
function gen(d) {
  switch (rnd(d > 3 ? 9 : 24)) {
    case 0: return rnd(2000000) - 1000000;
    case 1: return [0, -0, 1.5, NaN, Infinity, -Infinity, 1e21, 5e-7, 1234567.891, -98765.4321, 1000][rnd(11)];
    case 2: return strs[rnd(strs.length)];
    case 3: return [true, false, null, undefined][rnd(4)];
    case 4: return BigInt(rnd(10000000)) * (rnd(2) ? 1n : -1n);
    case 5: return syms[rnd(syms.length)];
    case 6: case 7: return fns[rnd(fns.length)];
    case 8: return [new Number(rnd(100000) - 5), new String(strs[rnd(strs.length)]), new Boolean(rnd(2)), Object(BigInt(rnd(50000)))][rnd(4)];
    case 9: case 10: {
      const r = rnd(5);
      let p;
      if (r === 0) p = new Promise(() => {});
      else if (r === 1 || r === 2) p = Promise.resolve(gen(d + 1));
      else {
        p = Promise.reject(gen(d + 1));
        p.catch(() => {});
      }
      if (rnd(5) === 0) p.extra = gen(d + 1);
      return p;
    }
    case 11: case 12: {
      const inner = rnd(3) === 0 ? [gen(d + 1), gen(d + 1)] : rnd(2) ? { a: gen(d + 1) } : fns[rnd(fns.length)];
      let p = new Proxy(inner, handlers[rnd(handlers.length)]);
      if (rnd(4) === 0) p = new Proxy(p, {});
      if (rnd(8) === 0) {
        const r = Proxy.revocable({}, {});
        r.revoke();
        p = r.proxy;
      }
      return p;
    }
    case 13: {
      const m = new Map();
      const n = rnd(3) === 0 ? rnd(20) : rnd(5);
      for (let i = 0; i < n; i++) m.set(rnd(3) ? keys[rnd(keys.length)] + i : gen(d + 1), gen(d + 1));
      return m;
    }
    case 14: {
      const s = new Set();
      const n = rnd(3) === 0 ? rnd(20) : rnd(6);
      for (let i = 0; i < n; i++) s.add(rnd(2) ? rnd(100000) : gen(d + 1));
      return s;
    }
    case 15: {
      const C = [Point, Point3, Empty][rnd(3)];
      return new C(gen(d + 1), gen(d + 1), gen(d + 1));
    }
    case 16: {
      const o = {};
      const n = rnd(5);
      for (let i = 0; i < n; i++) {
        const r = rnd(7);
        const k = rnd(4) === 0 ? syms[rnd(syms.length)] : keys[rnd(keys.length)];
        if (r === 0) Object.defineProperty(o, k, { get() { return 1; }, enumerable: true, configurable: true });
        else if (r === 1) Object.defineProperty(o, k, { set(v) {}, enumerable: true, configurable: true });
        else if (r === 2) Object.defineProperty(o, k, { get() { return 'g'; }, set(v) {}, enumerable: true, configurable: true });
        else if (r === 3) Object.defineProperty(o, k, { value: gen(d + 1), enumerable: false, configurable: true });
        else o[k] = gen(d + 1);
      }
      return o;
    }
    case 17: {
      const len = rnd(3) === 0 ? rnd(60) : rnd(9);
      const a = rnd(2) ? new Uint16Array(len) : new Float64Array(len);
      for (let i = 0; i < len; i++) a[i] = rnd(60000) + (a instanceof Float64Array ? 0.25 : 0);
      return a;
    }
    case 18: {
      const o = { a: gen(d + 1) };
      o.self = o;
      if (rnd(2)) o.f = fns[rnd(fns.length)];
      return o;
    }
    case 19: {
      const n = rnd(3) === 0 ? rnd(40) : rnd(9);
      const a = [];
      const numeric = rnd(2);
      for (let i = 0; i < n; i++) a.push(numeric ? rnd(2000000) : gen(d + 1));
      if (rnd(4) === 0 && a.length) delete a[rnd(a.length)];
      return a;
    }
    case 20: return new Date([0, 1e12, NaN][rnd(3)]);
    default: {
      const o = {};
      const n = rnd(6);
      for (let i = 0; i < n; i++) o[keys[rnd(keys.length)] + (rnd(2) ? i : '')] = gen(d + 1);
      return o;
    }
  }
}
const optsList = [undefined, { colors: true }, { sorted: true }, { showHidden: true },
  { compact: true }, { compact: false }, { compact: 1 }, { breakLength: 40 },
  { breakLength: Infinity }, { getters: true }, { numericSeparator: true },
  { maxStringLength: 5 }, { depth: 0 }, { depth: null }, { showProxy: true },
  { colors: true, compact: true }, { sorted: true, colors: true, numericSeparator: true },
  { compact: true, breakLength: 30 }, { showHidden: true, colors: true }, { getters: 'get' },
  { getters: 'set' }, { maxArrayLength: 3, colors: true }, { showProxy: true, depth: 0 },
  { compact: true, sorted: true, depth: 1 }, { colors: true, maxStringLength: 4, breakLength: 50 },
  { compact: 2, breakLength: 60, numericSeparator: true }, { showHidden: true, compact: true }];
for (let i = 0; i < N; i++) {
  const v = gen(0);
  const o = optsList[rnd(optsList.length)];
  console.log(i, JSON.stringify(o) || '-');
  console.log(util.inspect(v, o));
}

// Hand-picked layouts.
console.log(util.inspect(fns));
console.log(util.inspect(fns, { colors: true }));
console.log(util.inspect({ fns: fns.slice(0, 6) }, { compact: true, breakLength: 50 }));
console.log(util.inspect([Promise.resolve(1), new Promise(() => {}), Promise.resolve({ a: [1, 2] })]));
const rej = Promise.reject(new String('no'));
rej.catch(() => {});
console.log(util.inspect(rej), util.inspect(rej, { colors: true }));
const px = new Proxy({ a: 1, b: [1, 2] }, {});
console.log(util.inspect(px), util.inspect(px, { showProxy: true }), util.inspect([px, px], { showProxy: true, depth: 0 }));
console.log(util.inspect(new Proxy(px, {}), { showProxy: true }), util.inspect(new Proxy(named, {})));
const rv = Proxy.revocable({}, {});
rv.revoke();
console.log(util.inspect([rv.proxy]), util.inspect(rv.proxy, { colors: true }));
console.log(util.inspect({ z: 1, a: 2, m: { y: 1, b: 2 } }, { sorted: true }));
console.log(util.inspect(new Map([['z', 1], ['a', 2]]), { sorted: true }), util.inspect(new Set([3, 1, 2]), { sorted: true }));
console.log(util.inspect({ b: 1, a: 2 }, { sorted: (x, y) => (x < y ? 1 : -1) }));
console.log(util.inspect([1234567, 0.0001234, -1234.5678, 12345678901234567890n, 1e21], { numericSeparator: true }));
console.log(util.inspect(new Float32Array([12345.5, 1e6]), { numericSeparator: true }));
console.log(util.inspect({ a: [1, 2, 3], s: 'x'.repeat(200) }, { compact: true }));
console.log(util.inspect({ a: { b: { c: { d: 1 } } }, arr: new Array(30).fill(7) }, { compact: true, breakLength: 40 }));
console.log(util.inspect([1, [2, [3, [4]]]], { showHidden: true }));
const hid = { v: 1 };
Object.defineProperty(hid, 'h', { value: [1, 2], enumerable: false });
console.log(util.inspect(hid, { showHidden: true }), util.inspect(hid, { showHidden: true, colors: true }));
console.log(util.inspect({ s: 'abcdefghij', l: ['xyz'.repeat(5)] }, { maxStringLength: 3 }));
console.log(util.inspect({ get g() { return { n: 1 }; }, get t() { throw new Error('boom'); }, set s(v) {} }, { getters: true }));
console.log(util.inspect({ a: 1, b: 'x', c: null, d: undefined, e: Symbol('q'), f: 10n, g: true, h: new Date(0), i: /re/g, j: [1] }, { colors: true }));
const deep = { l1: { l2: { l3: { l4: {} } } }, fn: named, p: Promise.resolve(named) };
deep.self = deep;
console.log(util.inspect(deep, { colors: true, compact: true }));
console.log(util.inspect(deep, { colors: true, depth: 0 }));
const colored = Object.assign(Object.create(null), { 'quoted key': 1, [Symbol('sym')]: 2, plain: 3 });
console.log(util.inspect(colored, { colors: true }));
console.log(util.inspect(Array.from({ length: 30 }, (_, i) => i * 1001), { colors: true }));
console.log(util.inspect(Array.from({ length: 30 }, (_, i) => 'w' + i), { colors: true, breakLength: 60 }));

// Error frames under colors, edited styles and colors, `getters` modes,
// class sources, functions over other prototypes, numeric separators,
// `compact: true` breaks, hidden keys, proxies, escapes in raw names.
const I = (v, o) => console.log(util.inspect(v, o));
const ee = new Error('boom');
ee.stack = 'Error: boom\n    at f (/app/node_modules/@scope/pkg/index.js:1:1)\n    at g (node:nope:2:2)\n    at node:internal/main/run_main_module:28:49\n    at x (node:fs:1:2)\n    at y (/a/node_modules/b/node_modules/@c/d/e.js:1:1)\n    at z (node_modules/q/r.js:1:1)\n    at h (/app/node_modules/plain/a.js:3:3)\n    at Module._compile (node:internal/modules/cjs/loader:1:1)\n    at k (/app/src/main.js:4:4)';
I(ee, { colors: true });
I({ ee }, { colors: true });
I({ ee, x: 1 }, { colors: true, compact: true });
const ee2 = new TypeError('inner');
ee2.stack = 'TypeError: inner\n    at a (/x.js:1:1)\n    at b (/x.js:2:2)\n    at c (/x.js:3:3)\n    at d (/x.js:4:4)\n    at e (/x.js:5:5)';
const ee3 = new Error('outer', { cause: ee2 });
ee3.stack = 'Error: outer\n    at z (/y.js:1:1)\n    at b (/x.js:2:2)\n    at c (/x.js:3:3)\n    at d (/x.js:4:4)\n    at e (/x.js:5:5)';
I(ee3, { colors: true });
I(ee3, { sorted: true });
I([ee3], { compact: true });
util.inspect.styles.number = 'red';
util.inspect.styles.name = 'blue';
I({ a: 1, 'b c': 2, [Symbol('q')]: 3n }, { colors: true });
util.inspect.colors.weird = ['38;5;208', 39];
util.inspect.styles.string = 'weird';
I({ s: 'str', n: [1, 2, 3] }, { colors: true });
util.inspect.colors.bad = [123456, 39];
util.inspect.styles.string = 'bad';
I({ s: 'str' }, { colors: true });
util.inspect.styles.string = 'green';
util.inspect.styles.number = 'yellow';
delete util.inspect.styles.name;
I({ get a() { return 1; }, set b(v) {}, get c() { return 2; }, set c(v) {} }, { getters: 'set' });
I({ get a() { return 1; }, set b(v) {}, get c() { return 2; }, set c(v) {} }, { getters: 'get' });
I([class /* ( */ A {}, class B extends (Object) {}, class C extends Map { m() { return (1); } },
  class // x(
  D {}, eval('(class E/*(*/extends Array{})')]);
const fo = function fo() {};
Object.setPrototypeOf(fo, {});
const fn2 = function f2() {};
Object.setPrototypeOf(fn2, null);
fn2.z = 1;
I([fo, fn2], { depth: 0 });
I({ fn2 }, { depth: 0 });
I([-0.5, 1e-7, 1e21, NaN, -1234.5, 0.000001, 123456789.123456789, -0, 1234n, -123456n], { numericSeparator: true });
I(new Map([[{ long: 'x'.repeat(50) }, [1, 2, 3, 'y'.repeat(60)]]]), { compact: true });
I({ a: [1, 2, 3], s: 'z'.repeat(70), o: { p: { q: 'w'.repeat(75) } } }, { compact: true, breakLength: 60 });
I(new Map([['z', 1], ['a', { y: 1, b: 2 }]]), { sorted: true });
I({ [Symbol('b')]: 1, [Symbol('a')]: 2, c: 3, A: 4 }, { sorted: true });
I(Array.from({ length: 30 }, (_, i) => i), { showHidden: true });
I(Array.from({ length: 30 }, (_, i) => 'v' + i), { showHidden: true });
I([], { showHidden: true });
I([[]], { showHidden: true, depth: 0 });
const rv2 = Proxy.revocable(function () {}, {});
rv2.revoke();
I([rv2.proxy, new Proxy(function pf() {}, {}), new Proxy([1, 2], { get() { return 9; } })], { showProxy: true });
I(new Proxy(new Proxy({ a: 1 }, {}), {}), { showProxy: true, depth: 0 });
const evil = Symbol('\x1b[31mred');
I([evil], { colors: true });
I({ [evil]: 1 }, { colors: true });
class Esc {}
Object.defineProperty(Esc, 'name', { value: 'E\x1b[1msc' });
I([new Esc()], { colors: true });
I([Promise.resolve(Promise), new Promise(() => {})], { colors: true, compact: true });
const pp = Promise.resolve(1);
pp.self = pp;
I(pp);
I({ pp }, { compact: true });
const cycFn = function cyc() {};
cycFn.me = cycFn;
I(cycFn);
I(cycFn, { compact: true });
I(Object.assign(Object.create(null), { a: 1 }), { showHidden: true });
const hidArr = [1, 2];
hidArr.extra = 1;
I(hidArr, { showHidden: true });
I(new Map([[1, 2]]), { showHidden: true, colors: true });
I(Object.defineProperty({}, 'x', { value: 1, enumerable: false }), { showHidden: true, compact: true });
I({ 'a-b': 1, '0': 2, __proto__: { inherited: 1 } }, { colors: true });
I({ ['__proto__']: 5 }, { colors: true });
I({ d: new Date(0), nd: new Date(NaN), n: new Number(3), s: new String('ab'), b: Object(5n) }, { colors: true, numericSeparator: true });
I({ s: new String('ab') }, { showHidden: true });
I({ n: new Number(12345) }, { showHidden: true, numericSeparator: true });
I(new Uint8Array([1, 2]), { showHidden: true });
I({ u: new Float64Array([1234.5, 2]) }, { numericSeparator: true, colors: true });
I(Buffer.from('ab'), { colors: true });
I([[1, [2, [3, [4, [5]]]]]], { depth: 2, colors: true, compact: true });
I({ a: 'x'.repeat(20) + '\n' + 'y'.repeat(20) }, { breakLength: 30, colors: true });
I({ a: 'x'.repeat(20) + '\n' + 'y'.repeat(20) }, { breakLength: 30, compact: true });
I(Object.assign(() => {}, { a: 1, b: { c: 2 } }), { compact: true, breakLength: 20 });
I([async () => {}, async function* () {}, function* () {}], { colors: true });
I((function () { return arguments; })(1, 2), { colors: true });
I(new WeakMap(), { colors: true });
I([new Set([1]).values(), new Map([[1, 2]]).entries()], { colors: true, sorted: true });
I(/re/g, { colors: true });
I({ r: /x/ }, { colors: true });
