// structuredClone: the HTML structured clone (primitives, wrappers, Date,
// RegExp, Map / Set with cycles and shared references, ArrayBuffers and
// views with transfer, errors, BigInt, Blob, SharedArrayBuffer sharing) and
// DataCloneError for what cannot be cloned.
const { markAsUntransferable, isMarkedAsUntransferable } = require('worker_threads');

const show = (v) => (Object.is(v, -0) ? '-0' : typeof v === 'bigint' ? `${v}n` : String(v));

// Primitives and wrappers.
console.log('prims', [0, -0, NaN, Infinity, 1.5, 'héllo 😀', true, null, undefined, 123456789012345678901234567890n, -5n]
  .map((v) => show(structuredClone(v))).join(' '));
const wrapped = structuredClone([new Number(3), new String('ab'), new Boolean(false), Object(7n)]);
console.log('wrappers', wrapped.map((w) => `${typeof w}:${Object.prototype.toString.call(w)}:${show(w.valueOf())}`).join(' '));

// Date, RegExp (lastIndex resets).
const re = /x+y/gimsu;
re.lastIndex = 3;
const cre = structuredClone(re);
console.log('regexp', cre !== re, cre.source, cre.flags, cre.lastIndex);
console.log('date', structuredClone(new Date(Date.UTC(2020, 1, 29))).toISOString(), String(structuredClone(new Date(NaN))));

// Objects: own enumerable string keys only, getters read, prototype dropped.
class Point { constructor() { this.x = 1; } get y() { return 2; } }
const sym = Symbol('s');
const obj = { a: 1, [sym]: 'skipped', get g() { return 'got'; }, nested: { deep: [1, { two: 2 }] } };
Object.defineProperty(obj, 'hidden', { value: 1, enumerable: false });
const cobj = structuredClone(obj);
console.log('object', JSON.stringify(cobj), Object.getOwnPropertySymbols(cobj).length, 'hidden' in cobj);
const cp = structuredClone(new Point());
console.log('class instance', cp instanceof Point, Object.getPrototypeOf(cp) === Object.prototype, JSON.stringify(cp));

// Arrays keep holes, length and extra properties.
const arr = [1, , 3];
arr.length = 5;
arr.extra = 'x';
const carr = structuredClone(arr);
console.log('array', carr.length, 1 in carr, carr[2], carr.extra);

// Cycles and shared references, through Map / Set too.
const shared = { s: true };
const m = new Map([['k', shared], [shared, 'as key']]);
const set = new Set([shared, m]);
const root = { m, set, shared, self: null };
root.self = root;
m.set('root', root);
const croot = structuredClone(root);
console.log('cycle', croot.self === croot, croot.m.get('root') === croot);
console.log('shared', croot.m.get('k') === croot.shared, [...croot.set][0] === croot.shared,
  [...croot.set][1] === croot.m, croot.m.get(croot.shared));

// ArrayBuffer and views: views over one buffer still share it.
const ab = new ArrayBuffer(16);
const u8 = new Uint8Array(ab);
u8.set([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
const views = structuredClone({ a: new Uint16Array(ab, 2, 3), b: new DataView(ab, 4, 8), c: new Float64Array(ab, 8, 1), ab });
console.log('views', views.a.buffer === views.b.buffer, views.a.buffer === views.ab, views.a.byteOffset, views.a.length,
  views.b.byteOffset, views.b.byteLength, views.b.getUint8(0), views.c.length, views.ab.byteLength);
console.log('view kinds', [new Int8Array(2), new Uint8ClampedArray(2), new Int32Array(1), new BigInt64Array(1), new Float32Array(1)]
  .map((v) => structuredClone(v).constructor.name).join(','));
const rab = new ArrayBuffer(4, { maxByteLength: 64 });
const crab = structuredClone(rab);
console.log('resizable', crab.resizable, crab.maxByteLength);
const tracking = structuredClone(new Uint8Array(rab));
rab.resize(8);
console.log('length tracking', tracking.length, tracking.buffer.resizable);

// Transfer: the original is detached, the clone owns the bytes.
const t = new ArrayBuffer(8);
new Uint8Array(t)[0] = 42;
const tview = new Uint8Array(t, 2, 4);
const moved = structuredClone({ t, tview }, { transfer: [t] });
console.log('transfer', t.byteLength, t.detached, tview.length, moved.t.byteLength, new Uint8Array(moved.t)[0], moved.tview.buffer === moved.t);
for (const [label, fn] of [
  ['detached', () => structuredClone(t)],
  ['detached in transfer', () => structuredClone(1, { transfer: [t] })],
  ['duplicate', () => { const d = new ArrayBuffer(1); structuredClone(1, { transfer: [d, d] }); }],
  ['not transferable', () => structuredClone(1, { transfer: [{}] })],
  ['sab in transfer', () => { const s = new SharedArrayBuffer(4); structuredClone(s, { transfer: [s] }); }],
]) {
  try { fn(); console.log(label, 'ok'); } catch (e) { console.log(label, e.name, e.message); }
}
const keep = new ArrayBuffer(4);
markAsUntransferable(keep);
try { structuredClone(keep, { transfer: [keep] }); } catch (e) { console.log('untransferable', e.name, e.message, keep.byteLength); }
console.log('marked', isMarkedAsUntransferable(keep), isMarkedAsUntransferable(new ArrayBuffer(1)), isMarkedAsUntransferable(1));

// SharedArrayBuffer: the clone shares memory.
const sab = new SharedArrayBuffer(8);
const csab = structuredClone(sab);
new Int32Array(csab)[1] = 99;
console.log('sab', csab !== sab, csab instanceof SharedArrayBuffer, new Int32Array(sab)[1]);
const sview = structuredClone(new Int32Array(sab));
Atomics.store(sview, 0, 7);
console.log('sab view', Atomics.load(new Int32Array(sab), 0));

// Errors: the standard constructors, message, cause, stack.
const errs = [new Error('e'), new TypeError('t', { cause: { why: 1 } }), new RangeError('r'), new SyntaxError('s'),
  new EvalError('v'), new URIError('u'), new ReferenceError('f')];
for (const e of errs) {
  const c = structuredClone(e);
  console.log('error', c.constructor.name, c.message, c.stack === e.stack, JSON.stringify(c.cause), Object.keys(c).length);
}
class MyError extends RangeError {}
const custom = new MyError('mine');
custom.extra = 'dropped';
const ccustom = structuredClone(custom);
console.log('subclass', ccustom.constructor.name, ccustom.name, ccustom.extra);
const renamed = new Error('n');
renamed.name = 'TypeError';
console.log('renamed', structuredClone(renamed).constructor.name);
const looped = new Error('loop');
looped.cause = looped;
const cl = structuredClone(looped);
console.log('cause cycle', cl.cause === cl);

// Records read straight from their layout, and what user code reached
// while they are read does to them.
const recs = [];
for (let i = 0; i < 5; i++) recs.push({ id: i, name: 'r' + i, tags: ['t', i], inner: { v: i * 1.5 } });
const crecs = structuredClone(recs);
console.log('records', JSON.stringify(crecs), crecs[0] !== recs[0], crecs[1].tags !== recs[1].tags);
console.log('key order', Object.keys(structuredClone({ b: 1, 2: 'two', a: 2, 1: 'one', ['__proto__']: 7 })).join(','),
  Object.getPrototypeOf(structuredClone({ ['__proto__']: { x: 1 } })) === Object.prototype);
const victim = { first: { get g() { delete victim.gone; victim.later = 'new'; victim.changed = 'after'; return 1; } }, gone: 'x', changed: 'before' };
console.log('reshaped by a getter', JSON.stringify(structuredClone(victim)));
const hidden2 = { a: { get g() { Object.defineProperty(hidden2, 'b', { enumerable: false }); return 2; } }, b: 'b', c: 'c' };
console.log('made non-enumerable', JSON.stringify(structuredClone(hidden2)));
const garr = [{ get g() { garr.pop(); garr.push('p'); return 3; } }, 'one', 'two'];
const cgarr = structuredClone(garr);
console.log('array changed by a getter', cgarr.length, JSON.stringify(cgarr));
const harr = [{ get g() { delete harr[1]; return 4; } }, 'one', 'two'];
const charr = structuredClone(harr);
console.log('array hole made by a getter', charr.length, 1 in charr, charr[2]);
class Priv { #p = 1; constructor() { this.q = 2; } }
console.log('private fields', JSON.stringify(structuredClone(new Priv())));
const dict = {};
for (let i = 0; i < 300; i++) dict['k' + i] = i;
delete dict.k5;
const cdict = structuredClone(dict);
console.log('dictionary', Object.keys(cdict).length, cdict.k299, 'k5' in cdict);
const sameShape = structuredClone([{ x: 1, y: 'a' }, { x: 2, y: 'b' }, { y: 'c', x: 3 }, { x: 4 }]);
console.log('shapes', sameShape.map((o) => Object.keys(o).join('') + Object.values(o).join('')).join(' '));
const big = new Array(3);
big[0] = 'a'; big[2] = 'c';
const bigc = structuredClone([big, [1, 2, 3], []]);
console.log('arrays', bigc[0].length, 1 in bigc[0], bigc[0][2], bigc[1].join(), bigc[2].length);

// Blob and File (a File's clone is a Blob, as in Node).
(async () => {
  const blob = structuredClone(new Blob(['hello ', 'blob'], { type: 'Text/Plain' }));
  console.log('blob', blob instanceof Blob, blob.size, blob.type, await blob.text());
  const file = structuredClone(new File(['f'], 'a.txt', { type: 'x/y', lastModified: 1 }));
  console.log('file', file instanceof Blob, file instanceof File, file.size, file.type);

  // Not cloneable.
  for (const [label, v] of [
    ['function', function named() {}], ['arrow', () => 1], ['symbol', Symbol('q')], ['symbol prop', { s: Symbol('w') }],
    ['weakmap', new WeakMap()], ['weakset', new WeakSet()], ['promise', Promise.resolve()],
    ['proxy', new Proxy({}, {})], ['generator', (function* () {})()], ['symbol object', Object(Symbol('o'))],
  ]) {
    try { structuredClone(v); console.log(label, 'cloned'); } catch (e) {
      console.log(label, e.name, e.message, e.code, e instanceof DOMException);
    }
  }
  try { structuredClone(); } catch (e) { console.log('no args', e.name); }
  try { structuredClone(1, 1); } catch (e) { console.log('bad options', e.name); }
  console.log('options null', structuredClone(5, null), structuredClone(6, { transfer: undefined }));
})();
