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
