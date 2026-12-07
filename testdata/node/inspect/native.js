// Plain objects, arrays and primitives, which kataan formats natively
// (src/host/inspect_fast.rs), under many options; and the values next to
// them that the native path must leave to the JS formatter.
const util = require('util');

// A deterministic generator of nested values.
let seed = 12345;
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
const strs = ['', 'a', 'hello world', "it's", 'say "hi"', 'both \' and "', 'both \' " and `', "x'y\"z${",
  'line1\nline2\nline3', 'tab\there', 'ünïcödé', '日本語テキスト', '😀 emoji 😀', '\u0001\u007f\u009f',
  'back\\slash', 'a'.repeat(20), 'b'.repeat(90), 'long line with newline at end that is long enough\n',
  'multi\nline\nstring that is rather long and keeps going on and on', '\ud800lone', 'x\udc00'];
const keys = ['a', 'b', 'key', '_x', 'x1', '1', '0', 'with space', "q'uote", 'é', 'ab-cd', '$dollar', 'constructor'];
function gen(d) {
  switch (rnd(d > 3 ? 6 : 10)) {
    case 0: return rnd(1000) - 500;
    case 1: return [0, -0, 1.5, NaN, Infinity, -Infinity, 1e21, 123456789.125, 5e-7][rnd(9)];
    case 2: case 5: return strs[rnd(strs.length)];
    case 3: return [true, false, null, undefined][rnd(4)];
    case 4: return BigInt(rnd(100000)) * (rnd(2) ? 1n : -1n);
    case 6: case 7: {
      const o = {};
      const n = rnd(6);
      for (let i = 0; i < n; i++) o[keys[rnd(keys.length)]] = gen(d + 1);
      return o;
    }
    default: {
      const n = rnd(3) === 0 ? rnd(40) : rnd(8);
      const a = [];
      const numeric = rnd(2);
      for (let i = 0; i < n; i++) a.push(numeric ? rnd(1000) * (rnd(2) ? 1 : -1) : gen(d + 1));
      if (rnd(10) === 0) a.push(new Map([[1, 2]]));
      if (rnd(10) === 0) a.push(new Date(0));
      if (rnd(15) === 0 && a.length) delete a[0];
      return a;
    }
  }
}
const optsList = [undefined, { depth: 0 }, { depth: 1 }, { depth: null }, { depth: Infinity },
  { breakLength: 40 }, { breakLength: Infinity }, { compact: false }, { compact: 1 }, { compact: 5 },
  { maxArrayLength: 3 }, { maxArrayLength: 0 }, { maxStringLength: 5 }, { maxArrayLength: null },
  { compact: true }, { sorted: true }, { colors: true }, { breakLength: 120, compact: 2 }, { maxArrayLength: -1 }];
for (let i = 0; i < 400; i++) {
  const v = gen(0);
  const o = optsList[rnd(optsList.length)];
  console.log(i, JSON.stringify(o) || '-');
  console.log(util.inspect(v, o));
}

// Layout: grouped columns, long strings at depth, wide characters.
console.log(util.inspect(Array.from({ length: 120 }, (_, i) => i * 3)));
console.log(util.inspect(Array.from({ length: 30 }, (_, i) => 'item' + i)));
console.log(util.inspect(Array.from({ length: 30 }, (_, i) => ({ i }))));
console.log(util.inspect({ arr: Array.from({ length: 26 }, (_, i) => String.fromCharCode(97 + i).repeat(i % 5 + 1)) }));
console.log(util.inspect(['日本', '語', 'テキスト', '😀', 'a', 'bb', 'ccc', '中文字符']));
console.log(util.inspect([1n, 22n, 333n, 4444n, 55555n, 6n, 7n, 8n]));
console.log(util.inspect([1, 2, 3, 4, 5, 6, 'x', 8, 9]));
console.log(util.inspect({ a: { b: { c: { d: 'a string long enough to be split when nested\nacross lines, yes' } } } }, { depth: 5 }));
console.log(util.inspect({ a: { b: { c: { d: { e: { f: 1 } } } } } }, { depth: null }));
console.log(util.inspect({ a: [[[[1]]]], b: { c: [{}] } }, { depth: 1 }));
console.log({ a: 1, b: 'x', c: [1, 2] }, [{ deep: { deeper: { deepest: {} } } }]);
console.log(util.inspect('x', false, 0, false), util.inspect({ a: { b: {} } }, false, 0));

// Shared and circular references.
const c = { a: 1, list: [1, 2] };
c.self = c;
c.list.push(c);
console.log(util.inspect(c));
console.log(util.inspect([c, c, { c }]));
const shared = { s: 1 };
console.log(util.inspect({ x: shared, y: shared, z: [shared] }));

// Values next to plain ones that the JS formatter takes.
console.log(util.inspect({ m: new Map([['k', { deep: { er: { est: 1 } } }]]), arr: [{ a: [{ b: [{ c: 1 }] }] }] }, { depth: 4 }));
const custom = { a: 1, [util.inspect.custom]() { return 'CUSTOM'; } };
console.log(util.inspect({ x: custom, y: [custom] }));
console.log(util.inspect({ x: [function f() {}, Symbol('s'), class A {}] }));
console.log(util.inspect(Object.create(null)), util.inspect({ __proto__: { inherited: 1 }, own: 2 }));
class K { constructor() { this.k = 1; } }
console.log(util.inspect({ k: new K(), arr: [new K()] }));
const getter = { get g() { return 1; }, v: 2 };
console.log(util.inspect({ getter, arr: [getter] }));
const nonEnum = { v: 1 };
Object.defineProperty(nonEnum, 'hidden', { value: 2, enumerable: false });
console.log(util.inspect([nonEnum]), util.inspect([nonEnum], { showHidden: true }));
console.log(util.inspect({ withSym: { v: 1, [Symbol('k')]: 2 } }));
const protoKey = {};
Object.defineProperty(protoKey, '__proto__', { value: { x: 1 }, enumerable: true });
console.log(util.inspect([protoKey]));
const named = [1, 2];
named.extra = true;
console.log(util.inspect({ named, ctor: { constructor: 'not a function' } }));
console.log(util.format('%s %o %O %j', { a: [1, { b: 2 }] }, { a: 1 }, { b: [1, 2] }, { c: 3 }));

// Changed prototypes (the native path checks them on every call).
Object.prototype[Symbol.toStringTag] = 'Tagged';
console.log(util.inspect({ a: 1 }), util.inspect([1]));
delete Object.prototype[Symbol.toStringTag];
Object.prototype[util.inspect.custom] = function () { return 'PROTO CUSTOM'; };
console.log(util.inspect([{ a: 1 }]), util.inspect({ a: 1 }, { customInspect: false }));
delete Object.prototype[util.inspect.custom];
console.log(util.inspect([{ a: 1 }]));
const defaults = { ...util.inspect.defaultOptions };
util.inspect.defaultOptions = { breakLength: 20, depth: 0 };
console.log(util.inspect({ alpha: 1, beta: [1, 2, 3], gamma: { d: 1 } }));
util.inspect.defaultOptions = defaults;
console.log(util.inspect({ alpha: 1, beta: [1, 2, 3], gamma: { d: 1 } }));
