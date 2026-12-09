// `showHidden` on functions (a sloppy one's own `arguments` / `caller`,
// the prototype properties of async and generator functions), class
// instances (their prototypes' non-function properties, faint under
// `colors`), errors and typed arrays; WeakMaps and WeakSets (their entries
// under `showHidden`), Map / Set / Array iterators, RegExps, ArrayBuffers,
// SharedArrayBuffers and DataViews — each under many option sets. Kataan
// formats these natively (src/host/inspect_fast.rs) where it can.
'use strict';
const util = require('util');

function sloppy() {
  return function f(a, b) {};
}
const f = sloppy();
async function af() {}
function* gf() {}
async function* agf() {}
const arrow = () => 1;
const strictFn = function s(x) {};
const withProps = sloppy();
withProps.a = 1;
Object.defineProperty(withProps, 'hidden', { value: 'h', enumerable: false });
class A {
  constructor() { this.x = 1; }
  m() {}
  get g() { return 1; }
  static s() {}
}
A.prototype.data = [1, 2];
class B extends A {
  constructor() { super(); this.y = { z: 2 }; }
  n() {}
  get h() { return 2; }
  set h(v) {}
}
class C extends B {}
Object.defineProperty(C.prototype, Symbol('cs'), { value: 'sym', enumerable: false });
class D extends C {}
class E extends D {}
E.prototype.deep = 'e';
class MyMap extends Map {}
MyMap.prototype.extra = 1;
class MyArr extends Array {}
const proto = { inherited: 1, get acc() { return 'a'; } };
const fromProto = Object.create(proto);
fromProto.own = 2;
const nullObj = Object.create(Object.create(null, { p: { value: 1, enumerable: true } }));
const err = new Error('boom');
err.stack = 'Error: boom\n    at x (/a.js:1:1)';
const terr = new TypeError('bad');
terr.stack = 'TypeError: bad\n    at y (/b.js:2:2)';
terr.code = 'E_X';
class MyErr extends Error {}
const merr = new MyErr('mine');
merr.stack = 'Error: mine\n    at z (/c.js:3:3)';
const k1 = { k: 1 };
const k2 = [2];
const k3 = { k: 3 };
const wm = new WeakMap([[k1, 'one'], [k2, { v: 2 }], [k3, 3]]);
const ws = new WeakSet([k1, k2]);
const emptyWm = new WeakMap();
const emptyWs = new WeakSet();
const ab = new ArrayBuffer(8);
new Uint8Array(ab).set([1, 2, 3, 250, 255, 0, 16, 17]);
const bigAb = new ArrayBuffer(60);
const sab = new SharedArrayBuffer(3);
const dv = new DataView(ab, 2, 4);
const re = /a(b)+c/gi;
const reProps = /x/y;
reProps.extra = 'e';
reProps.lastIndex = 3;
const values = {
  f, af, gf, agf, arrow, strictFn, withProps, A, B, bound: f.bind(null),
  max: Math.max, a: new A(), b: new B(), c: new C(), e: new E(), mymap: new MyMap([[1, 2]]),
  myarr: MyArr.from([1, 2]), fromProto, nullObj, err, terr, merr,
  u8: new Uint8Array([1, 2, 3]), f64: new Float64Array([1.5, -2]), big: new BigInt64Array([1n, -2n]),
  emptyU16: new Uint16Array(0), sub: new Uint8Array(ab, 2, 3),
  wm, ws, emptyWm, emptyWs, ab, bigAb, sab, dv, re, reProps,
  mapIt: new Map([[1, 'a'], [2, 'b']]).entries(), mapKeys: new Map([[1, 'a']]).keys(),
  setIt: new Set([1, 2, 3]).values(), arrIt: [1, 2][Symbol.iterator](), strIt: 'ab'[Symbol.iterator](),
  emptyIt: new Set().values(),
};
const opts = [undefined, { showHidden: true }, { showHidden: true, colors: true },
  { showHidden: true, compact: true }, { showHidden: true, compact: false },
  { showHidden: true, depth: 0 }, { showHidden: true, sorted: true },
  { showHidden: true, getters: true }, { showHidden: true, maxArrayLength: 1 },
  { colors: true }, { depth: 0 }, { compact: false }, { maxArrayLength: 2 },
  { showHidden: true, breakLength: 40 }, { sorted: true, colors: true }];
for (const [name, v] of Object.entries(values)) {
  for (const o of opts) {
    // (Which of a weak collection's entries come first is V8's hash order.)
    if ((name === 'wm' || name === 'ws') && o && o.maxArrayLength) continue;
    console.log(name, JSON.stringify(o) || '-');
    console.log(util.inspect(v, o));
  }
}
console.log(util.inspect(values, { showHidden: true, depth: 1 }));
console.log(util.inspect(values, { showHidden: true, depth: 3, breakLength: 120 }));
console.log(util.inspect([values.a, values.b, [values.ab, values.dv]], { showHidden: true, colors: true, compact: 1 }));
console.log(util.inspect({ wm, ws }, { showHidden: true, sorted: true }));
console.log(util.inspect(new Map([[re, ab]]), { colors: true }));

// Generated trees of these kinds under random option sets. The seed may be
// given as the first argument (for differential runs against Node); the
// recorded output is that of the default seed.
let seed = +(process.argv[2] || 4242);
const N = +(process.argv[3] || 300);
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
const leaves = [0, -1.5, 12345678, 'str', "it's", '', null, undefined, true, 10n, Symbol('q')];
const kinds = Object.values(values);
function gen(d) {
  const r = rnd(d > 2 ? 4 : 12);
  if (r < 3) return leaves[rnd(leaves.length)];
  if (r === 3) return kinds[rnd(kinds.length)];
  if (r === 4) return [gen(d + 1), gen(d + 1)];
  if (r === 5) return { k: gen(d + 1), [rnd(2) ? 'x y' : 'z']: gen(d + 1) };
  if (r === 6) return new Map([[gen(d + 1), gen(d + 1)]]).entries();
  if (r === 7) return new Set([gen(d + 1), gen(d + 1), 3]).values();
  if (r === 8) {
    const o = new (rnd(2) ? A : E)();
    o.extra = gen(d + 1);
    return o;
  }
  if (r === 9) {
    const w = new WeakMap();
    w.set(rnd(2) ? {} : k1, gen(d + 1));
    return w;
  }
  if (r === 10) {
    const b = new ArrayBuffer(rnd(130));
    return rnd(2) ? b : new DataView(b);
  }
  const rx = new RegExp('a' + 'b'.repeat(rnd(3)), ['', 'g', 'imsy', 'dgu'][rnd(4)]);
  if (rnd(3) === 0) rx.tag = gen(d + 1);
  return rx;
}
for (let i = 0; i < N; i++) {
  const v = gen(0);
  const o = opts[rnd(opts.length)];
  // (Which of a weak collection's entries come first is V8's hash order.)
  if (o && o.maxArrayLength) continue;
  console.log('gen', i, JSON.stringify(o) || '-');
  console.log(util.inspect(v, o));
}

// Hand-picked: sorted / colored / compact functions, static class fields,
// errors with a cause or errors, typed array subclasses, Buffers, `getters`
// modes over inherited accessors, started and finished iterators, buffers
// at `maxArrayLength`, a null-prototype RegExp, a `new Function`, a function
// whose `name` was deleted.
{
  const I = (v, o) => console.log(util.inspect(v, o));
  function f() {}
  f.z = 1; f.a = { b: 2 };
  I(f, { showHidden: true, sorted: true });
  I(f, { showHidden: true, colors: true, compact: true });
  class S { static n = 5; static o = { p: 1 }; }
  class T extends S {}
  I(S, { showHidden: true }); I(T, { showHidden: true });
  I(new T(), { showHidden: true });
  const e = new Error('top', { cause: new TypeError('inner') });
  e.stack = 'Error: top\n    at a (/x.js:1:1)';
  e.cause.stack = 'TypeError: inner\n    at b (/y.js:2:2)';
  I(e, { showHidden: true });
  const ag = new AggregateError([new Error('one')], 'many');
  ag.stack = 'AggregateError: many\n    at c (/z.js:3:3)';
  ag.errors[0].stack = 'Error: one\n    at d (/w.js:4:4)';
  I(ag, { showHidden: true });
  class U8 extends Uint8Array {}
  I(new U8(2), { showHidden: true });
  I(Buffer.from('hi'), { showHidden: true });
  const g = { get a() { return 1; }, set b(v) {} };
  const og = Object.create(g); og.own = 1;
  I(og, { showHidden: true, getters: 'set' });
  I(og, { showHidden: true, getters: 'get' });
  I([new Map([[1, { a: [1, 2, { b: 3 }] }]]).entries()], { depth: 1 });
  I(new Set(Array.from({ length: 120 }, (_, i) => i)).values());
  I(new Map(Array.from({ length: 8 }, (_, i) => [i, 'v' + i])).entries(), { compact: false });
  const it = new Map([[1, 2], [3, 4]]).entries(); it.next();
  I(it);
  const done = new Set([1]).values(); done.next(); done.next();
  I(done);
  I(new ArrayBuffer(200));
  I(new ArrayBuffer(0)); I(new DataView(new ArrayBuffer(0)));
  I(new ArrayBuffer(3), { maxArrayLength: 0 });
  I(new ArrayBuffer(3), { maxArrayLength: 1, numericSeparator: true });
  I([new ArrayBuffer(3), new Uint8Array(2)], { showHidden: true, depth: 0 });
  I(Object.assign(new ArrayBuffer(2), { tag: 1 }));
  const ws = new WeakSet(); const objs = [{ a: 1 }, { b: 2 }, [3]]; objs.forEach((o) => ws.add(o));
  I(ws, { showHidden: true }); I(ws, { showHidden: true, colors: true });
  I(/x\/y\n[z]/gimsuy, { colors: true });
  I(new RegExp(''), { showHidden: true });
  const rr = /q/; Object.defineProperty(rr, Symbol('s'), { value: 1, enumerable: true });
  I(rr); I(rr, { showHidden: true });
  class R2 extends RegExp {}
  I(new R2('a', 'g')); I(new R2('a', 'g'), { showHidden: true });
  I(Object.setPrototypeOf(/n/, null));
  const strict = function () { 'use strict'; };
  I([strict, async () => {}, function* () {}, class {}, Math.max, f.bind(null)], { showHidden: true });
  I({ f }, { showHidden: true, depth: 0 });
  I(new Function('a', 'return a'), { showHidden: true });
  const deleted = function del() {}; delete deleted.name;
  I(deleted, { showHidden: true });
  I(Object.create(null, { x: { value: 1 } }), { showHidden: true });
  I(new (class Q extends Map { get q() { return 1; } })(), { showHidden: true });
  I(new (class P extends Promise {})(() => {}), { showHidden: true });
}
