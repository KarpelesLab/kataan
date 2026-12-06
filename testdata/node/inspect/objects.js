// Plain objects: keys, quoting, nesting depth, wrapping, symbols, getters.
const util = require('util');
console.log({});
console.log({ a: 1 });
console.log({ a: 1, b: 'two', c: [3], d: { e: null } });
console.log({ 'needs quote': 1, valid_id: 2, $dollar: 3, _u: 4, '1abc': 5, 123: 6, 'it\'s': 7, '': 8, 'a-b': 9, ä: 10 });
console.log({ a: { b: { c: { d: { e: 1 } } } } });
console.log({ a: { b: { c: {} } } });
console.log({ a: { b: { c: [] } } });
console.log({ a: { b: { c: [1] } } });
console.log({ a: [{ b: { c: 1 } }] });
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: 0 }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: 1 }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: null }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: Infinity }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: -1 }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, 1));
console.log(util.inspect({ a: 1 }, false, 0, false));
const many = {};
for (let i = 0; i < 30; i++) many['key' + i] = i;
console.log(many);
console.log({ aaaaaaaaaaaa: 1, bbbbbbbbbbbbbb: 2, cccccccccccccc: 3, ddddddddddddd: 4, eeee: 5 });
console.log({ aaaaaaaaaaaa: 1, bbbbbbbbbbbbbb: 2, cccccccccccccc: 3, ddddddddddddd: 4, eeeeeeee: 5 });
console.log({ x: { y: { z: 1, w: 2 }, v: 3 }, u: 4 });
console.log({ a: { b: { c: 1 } }, d: { e: { f: 2 } } });
console.log({ a: [1, 2, { b: [3, { c: 4 }] }] });
const sym = Symbol('s');
console.log({ [sym]: 1, [Symbol()]: 2, [Symbol.iterator]: 3, regular: 4, [Symbol('with space')]: 5 });
const hidden = { visible: 1 };
Object.defineProperty(hidden, 'hidden', { value: 2, enumerable: false });
Object.defineProperty(hidden, Symbol('hs'), { value: 3, enumerable: false });
console.log(hidden);
console.log(util.inspect(hidden, { showHidden: true }));
const acc = {
  get g() { return 1; },
  set s(v) {},
  get gs() { return 2; },
  set gs(v) {},
  plain: 0,
};
console.log(acc);
console.log(util.inspect(acc, { getters: true }));
console.log(util.inspect(acc, { getters: 'get' }));
console.log(util.inspect(acc, { getters: 'set' }));
const objGet = { get o() { return { deep: [1, 2] }; }, get n() { return null; }, get t() { throw new Error('boom'); }, get s() { return 'str'; } };
console.log(util.inspect(objGet, { getters: true }));
console.log({ __proto__: { inherited: 1 }, own: 2 });
const protoKey = {};
Object.defineProperty(protoKey, '__proto__', { value: 1, enumerable: true });
console.log(protoKey);
console.log({ f() {}, g: function () {}, h: () => {}, i: async () => {}, j: function* () {}, k: async function* () {} });
console.log({ undef: undefined, nul: null, nan: NaN });
console.log(util.inspect({ b: 2, a: 1, c: { z: 1, y: 2 } }, { sorted: true }));
console.log(util.inspect({ b: 2, a: 1, c: 3 }, { sorted: (a, b) => (a < b ? 1 : -1) }));
console.log(util.inspect(new Map([['b', 1], ['a', 2]]), { sorted: true }));
console.log(util.inspect(new Set(['b', 'a', 'c']), { sorted: true }));
console.log(util.inspect({ a: 1, b: { c: 2 } }, { compact: false }));
console.log(util.inspect({ a: 1, b: { c: 2 } }, { compact: true }));
console.log(util.inspect({ a: 1, b: { c: 2 } }, { compact: 0 }));
console.log(util.inspect({ a: { b: { c: { d: 1 } } } }, { compact: 1 }));
console.log(util.inspect({ a: { b: { c: { d: 1 } } } }, { compact: 2 }));
console.log(util.inspect({ a: { b: { c: { d: 1 } } } }, { compact: 3, depth: 5 }));
console.log(util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { compact: 3, depth: 5 }));
console.log(util.inspect({ a: 'x'.repeat(40), b: 'y'.repeat(40) }, { compact: true }));
console.log(util.inspect({ a: 'x'.repeat(100) }, { compact: true }));
console.log(util.inspect({ a: 1, b: 2 }, { breakLength: 3 }));
console.log(Object.create(null));
const np = Object.create(null);
np.x = 1;
console.log(np);
console.log([np]);
console.log(util.inspect({ a: { b: np } }, { depth: 0 }));
console.log(util.inspect({ a: np }, { depth: 0 }));
console.log(Object.create({}));
console.log(Object.create(Object.create(null)));
console.log({ a: 1, b: { c: 2, d: { e: 3, f: { g: 4 } } }, h: [5, { i: 6 }] });
