// Maps, Sets, class instances, null-prototype objects, typed arrays,
// Buffers, Dates, wrappers, symbol keys, accessors, holes and cycles, which
// kataan formats natively (src/host/inspect_fast.rs), as generated values
// under many option sets; then hand-picked layouts and the values next to
// them that the native path must leave to the JS formatter.
const util = require('util');
const N = 400;
let seed = 4242;
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
const strs = ['', 'a', 'hello world', "it's", 'say "hi"', 'line1\nline2', 'ünïcödé', '日本語',
  'b'.repeat(30), 'x'.repeat(90), 'tab\there'];
const keys = ['a', 'b', 'key', '_x', '1', '0', 'with space', 'constructor', '__proto__', 'é'];
const syms = [Symbol('s'), Symbol(), Symbol('with space'), Symbol.iterator, Symbol("q'uote"), Symbol.for('reg')];
class Point { constructor(x, y) { this.x = x; this.y = y; } }
class Point3 extends Point { constructor(x, y, z) { super(x, y); this.z = z; } }
class Empty {}
class Tagged { get [Symbol.toStringTag]() { return 'T'; } }
class DataTag {}
Object.defineProperty(DataTag.prototype, Symbol.toStringTag, { value: 'DT' });
class MyMap extends Map {}
class MySet extends Set {}
class MyArr extends Array {}
class MyU8 extends Uint8Array {}
class MyDate extends Date {}
function Legacy(a) { this.a = a; }
const anonClass = (() => class {})();
const protoObj = { inherited: 1 };
function gen(d) {
  switch (rnd(d > 3 ? 8 : 26)) {
    case 0: return rnd(1000) - 500;
    case 1: return [0, -0, 1.5, NaN, Infinity, -Infinity, 1e21, 5e-7][rnd(8)];
    case 2: return strs[rnd(strs.length)];
    case 3: return [true, false, null, undefined][rnd(4)];
    case 4: return BigInt(rnd(100000)) * (rnd(2) ? 1n : -1n);
    case 5: return syms[rnd(syms.length)];
    case 6: return new Date([0, 1e12, -1e13, 8.64e15, NaN, 253402300800000][rnd(6)]);
    case 7: return [new Number(rnd(10) - 5), new String(strs[rnd(strs.length)]), new Boolean(rnd(2)), Object(BigInt(rnd(50))), new Number(-0)][rnd(5)];
    case 8: case 9: {
      const m = rnd(4) === 0 ? new MyMap() : new Map();
      const n = rnd(3) === 0 ? rnd(30) : rnd(5);
      for (let i = 0; i < n; i++) m.set(rnd(3) ? keys[rnd(keys.length)] + i : gen(d + 1), gen(d + 1));
      return m;
    }
    case 10: case 11: {
      const s = rnd(4) === 0 ? new MySet() : new Set();
      const n = rnd(3) === 0 ? rnd(30) : rnd(6);
      for (let i = 0; i < n; i++) s.add(rnd(2) ? rnd(1000) : gen(d + 1));
      return s;
    }
    case 12: case 13: {
      const C = [Point, Point3, Empty, Tagged, DataTag, Legacy, anonClass][rnd(7)];
      const o = new C(gen(d + 1), gen(d + 1), gen(d + 1));
      if (rnd(3) === 0) o[keys[rnd(keys.length)]] = gen(d + 1);
      return o;
    }
    case 14: {
      const o = rnd(2) ? Object.create(null) : Object.create(protoObj);
      const n = rnd(4);
      for (let i = 0; i < n; i++) o[keys[rnd(keys.length)]] = gen(d + 1);
      return o;
    }
    case 15: {
      const len = rnd(3) === 0 ? rnd(140) : rnd(9);
      const kinds = [Uint8Array, Int8Array, Uint16Array, Int32Array, Float32Array, Float64Array, BigInt64Array, BigUint64Array, Uint8ClampedArray, MyU8];
      const K = kinds[rnd(kinds.length)];
      const a = new K(len);
      for (let i = 0; i < len; i++) a[i] = (K === BigInt64Array || K === BigUint64Array) ? BigInt(rnd(1000)) : rnd(600) - 300 + (K === Float32Array || K === Float64Array ? 0.5 : 0);
      return a;
    }
    case 16: {
      const len = rnd(3) === 0 ? rnd(80) : rnd(9);
      const b = Buffer.alloc(len);
      for (let i = 0; i < len; i++) b[i] = rnd(256);
      return rnd(5) === 0 ? b.subarray(1) : b;
    }
    case 17: case 18: {
      const o = {};
      const n = rnd(5);
      for (let i = 0; i < n; i++) {
        const r = rnd(6);
        const k = rnd(4) === 0 ? syms[rnd(syms.length)] : keys[rnd(keys.length)];
        if (r === 0) Object.defineProperty(o, k, { get() { return 1; }, enumerable: true, configurable: true });
        else if (r === 1) Object.defineProperty(o, k, { set(v) {}, enumerable: true, configurable: true });
        else if (r === 2) Object.defineProperty(o, k, { get() { return 2; }, set(v) {}, enumerable: true, configurable: true });
        else if (r === 3) Object.defineProperty(o, k, { value: gen(d + 1), enumerable: false, configurable: true });
        else o[k] = gen(d + 1);
      }
      return o;
    }
    case 19: {
      const n = rnd(3) === 0 ? rnd(40) : rnd(9);
      const a = rnd(5) === 0 ? new MyArr() : [];
      const numeric = rnd(2);
      for (let i = 0; i < n; i++) a.push(numeric ? rnd(1000) : gen(d + 1));
      const holes = rnd(4);
      for (let i = 0; i < holes && a.length; i++) delete a[rnd(a.length)];
      if (rnd(6) === 0) a.length += rnd(5);
      return a;
    }
    case 20: {
      const o = { a: gen(d + 1) };
      o.self = o;
      if (rnd(2)) o.list = [o, { back: o }];
      if (rnd(3) === 0) o.m = new Map([[1, o]]);
      return o;
    }
    case 21: {
      const a = [gen(d + 1)];
      a.push(a);
      return a;
    }
    case 22: case 23: {
      const o = {};
      const n = rnd(5);
      for (let i = 0; i < n; i++) o[keys[rnd(keys.length)] + i] = gen(d + 1);
      return o;
    }
    default: {
      const n = rnd(6);
      const a = [];
      for (let i = 0; i < n; i++) a.push(gen(d + 1));
      return a;
    }
  }
}
const optsList = [undefined, { depth: 0 }, { depth: 1 }, { depth: null }, { depth: Infinity },
  { breakLength: 40 }, { breakLength: Infinity }, { compact: false }, { compact: 1 }, { compact: 5 },
  { maxArrayLength: 3 }, { maxArrayLength: 0 }, { maxStringLength: 5 }, { maxArrayLength: null },
  { compact: true }, { sorted: true }, { colors: true }, { breakLength: 120, compact: 2 },
  { maxArrayLength: -1 }, { showHidden: true }, { getters: true }, { customInspect: false },
  { getters: 'get' }, { depth: 0, compact: false }];
for (let i = 0; i < N; i++) {
  const v = gen(0);
  const o = optsList[rnd(optsList.length)];
  console.log(i, JSON.stringify(o) || '-');
  console.log(util.inspect(v, o));
}

// Hand-picked layouts and the values next to them that the native path
// must leave to the JS formatter (each gives up before printing anything).
class P { constructor() { this.a = 1; } }
console.log(util.inspect([new P(), new P()]), util.inspect({ p: new P() }, { depth: 0 }));
console.log(util.inspect(new Map([[new P(), new Set([[1, 2]])]])), util.inspect(new Set()), util.inspect(new Map()));
console.log(util.inspect(Object.create(null)), util.inspect(Object.assign(Object.create(null), { a: [1] })));
console.log(util.inspect(Buffer.from('hello world, this is more than fifty bytes long, really it is')));
console.log(util.inspect({ b: Buffer.from('hi') }, { depth: 0 }), util.inspect([Buffer.alloc(0)]));
console.log(util.inspect(new Float64Array([1.5, -0, NaN])), util.inspect(new BigInt64Array([1n, -2n])), util.inspect(new Uint8Array(200)));
console.log(util.inspect([new Date(0), new Date(NaN), new MyDate(0)]), util.inspect(Object.assign(new Date(0), { x: 1 })));
console.log(util.inspect([new Number(-0), new String('ab'), new Boolean(false), Object(3n)]));
console.log(util.inspect(new String('a long string that keeps going and going well past the line width of eighty')));
console.log(util.inspect({ get a() { return 1; }, set b(v) {}, get c() { return 1; }, set c(v) {} }));
console.log(util.inspect({ get a() { return { deep: 1 }; } }, { getters: true }), util.inspect({ get a() { throw new Error('no'); } }, { getters: true }));
console.log(util.inspect({ [Symbol('a')]: 1, b: 2, [Symbol('new\nline')]: 3, [Symbol()]: 4 }));
console.log(util.inspect([1, , 3]), util.inspect([, , ,]), util.inspect(new Array(5)), util.inspect([1, , 3, , , 6, 7, 8, , 10]));
console.log(util.inspect(Array.from({ length: 30 }, (_, i) => (i % 3 ? i : undefined)).map((v, i) => (i % 7 === 0 ? undefined : v))));
const sparse = [1, 2, 3, 4, 5, 6, 7, 8];
delete sparse[2];
console.log(util.inspect(sparse), util.inspect(sparse, { maxArrayLength: 4 }), util.inspect(sparse, { maxArrayLength: 2 }));
Array.prototype[2] = 99;
console.log(util.inspect(sparse));
delete Array.prototype[2];
console.log(util.inspect(sparse));
const cyc = { name: 'root', kids: [] };
cyc.kids.push({ parent: cyc, kids: [cyc] });
const other = { o: 1 };
other.me = other;
cyc.other = other;
console.log(util.inspect(cyc), util.inspect([cyc]), util.inspect(new Map([['c', cyc]])));
const cycArr = [1];
cycArr.push(cycArr, { a: cycArr });
console.log(util.inspect(cycArr), util.inspect({ x: [new Proxy({}, {}), other] }));

// Classes and prototype chains the native path gives up on.
class StaticName { static get name() { return 'Renamed'; } }
class HasInst { static [Symbol.hasInstance]() { return false; } }
const accessorCtor = Object.create({ get constructor() { return P; } });
const viaProxy = Object.create(new Proxy({}, {}));
const errLike = Object.create(Error.prototype);
console.log(util.inspect([new StaticName(), new HasInst(), accessorCtor, viaProxy]));
console.log(util.inspect(errLike).split('\n')[0]);
class URL2 {}
class URLSearchParams {}
console.log(util.inspect([new URL2(), new URLSearchParams()]));
function Plain() { this.v = 1; }
Plain.prototype = { constructor: Plain };
console.log(util.inspect(new Plain()), util.inspect(new (class extends Plain {})()));
const deepProto = Object.create(Object.create(Object.create(null)));
console.log(util.inspect(deepProto), util.inspect(Object.create(Object.create(null))));
const tagged = { a: 1 };
Object.defineProperty(tagged, Symbol.toStringTag, { value: 'Own', enumerable: false });
console.log(util.inspect(tagged), util.inspect(Object.create(tagged)));
const bufProps = Buffer.from('ab');
bufProps.extra = 1;
const mapProps = new Map([[1, 2]]);
mapProps.extra = 1;
console.log(util.inspect([bufProps, mapProps]), util.inspect(Buffer.from('ab'), { customInspect: false }));
const customMap = new Map();
customMap[util.inspect.custom] = () => 'CUSTOM MAP';
console.log(util.inspect({ customMap, n: new Number(1) }));
console.log(util.inspect(new Map([[1, { a: { b: { c: {} } } }]]), { depth: 1 }), util.inspect(new Set([[[[1]]]]), { depth: 0 }));
console.log(util.inspect(new Uint8Array([1, 2]), { depth: -1 }), util.inspect([new Map([[1, 2]])], { depth: 0 }));
