// Contexts are copies of one pristine realm: each has its own built-ins,
// a change to one context's built-ins reaches no other (nor contexts made
// later), and `instanceof` across contexts behaves as in Node.
'use strict';
const vm = require('node:vm');

const names = [
  'Object', 'Function', 'Array', 'String', 'Number', 'Boolean', 'Symbol',
  'Error', 'TypeError', 'RangeError', 'Promise', 'Map', 'Set', 'WeakMap',
  'RegExp', 'Date', 'Math', 'JSON', 'Reflect', 'Proxy', 'ArrayBuffer',
  'Uint8Array', 'DataView', 'BigInt', 'Intl', 'Iterator',
];
const a = vm.createContext({});
const b = vm.createContext({});
const builtinsA = vm.runInContext(`[${names.join(',')}]`, a);
const builtinsB = vm.runInContext(`[${names.join(',')}]`, b);
let distinct = 0;
for (let i = 0; i < names.length; i++) {
  const x = builtinsA[i];
  const y = builtinsB[i];
  if (x !== y && x !== globalThis[names[i]]) distinct++;
  else console.log('shared built-in', names[i]);
}
console.log('distinct built-ins', distinct, 'of', names.length);
const protoPairs = [
  'Object.prototype', 'Array.prototype', 'Function.prototype',
  'Array.prototype.push', 'Map.prototype.get', 'Promise.prototype.then',
  'String.prototype.slice', 'Object.prototype.toString', 'Math.max',
  'JSON.stringify', 'Intl.NumberFormat.prototype',
];
for (const p of protoPairs) {
  const x = vm.runInContext(p, a);
  const y = vm.runInContext(p, b);
  console.log(p, x !== y, typeof x === typeof y);
}
console.log('same layout',
  JSON.stringify(vm.runInContext('Object.getOwnPropertyNames(Array.prototype)', a)) ===
  JSON.stringify(vm.runInContext('Object.getOwnPropertyNames(Array.prototype)', b)));
console.log('names', vm.runInContext('Array.prototype.push.name + Array.prototype.push.length', a));
console.log('ctor link', vm.runInContext('Array.prototype.constructor === Array && Object.getPrototypeOf(Array) === Function.prototype', b));

// A change to one context's built-ins reaches no other, nor a later one.
vm.runInContext(`
  Array.prototype.extra = 42;
  Array.prototype.push = function () { return 'patched'; };
  Object.prototype.leak = 'a';
  Math.max = () => 'patched';
  delete String.prototype.trim;
`, a);
console.log('in a', vm.runInContext('[].extra + " " + [].push(1) + " " + ({}).leak + " " + Math.max(1, 2) + " " + typeof "".trim', a));
console.log('in b', vm.runInContext('[].extra + " " + [].push(1) + " " + ({}).leak + " " + Math.max(1, 2) + " " + typeof "".trim', b));
const c = vm.createContext({});
console.log('in c', vm.runInContext('[].extra + " " + [].push(1) + " " + ({}).leak + " " + Math.max(1, 2) + " " + typeof "".trim', c));
console.log('main', [].extra, [].push(1), ({}).leak, Math.max(1, 2), typeof ''.trim);
vm.runInContext('Object.freeze(Array.prototype); Object.freeze(Object)', b);
const d = vm.createContext({});
console.log('frozen in b', vm.runInContext('Object.isFrozen(Array.prototype) + " " + Object.isFrozen(Object)', b));
console.log('frozen in d', vm.runInContext('Object.isFrozen(Array.prototype) + " " + Object.isFrozen(Object)', d));

// `instanceof` across contexts.
const arrA = vm.runInContext('[1, 2, 3]', a);
const objA = vm.runInContext('({ x: 1 })', a);
const errA = vm.runInContext('new TypeError("t")', a);
const fnA = vm.runInContext('(function f() {})', a);
const mapA = vm.runInContext('new Map([[1, 2]])', a);
console.log('array', arrA instanceof Array, Array.isArray(arrA), arrA instanceof vm.runInContext('Array', a), arrA instanceof vm.runInContext('Array', b));
console.log('object', objA instanceof Object, objA instanceof vm.runInContext('Object', a));
console.log('error', errA instanceof Error, errA instanceof TypeError, errA instanceof vm.runInContext('TypeError', a), errA instanceof vm.runInContext('Error', a));
console.log('function', fnA instanceof Function, fnA instanceof vm.runInContext('Function', a));
console.log('map', mapA instanceof Map, mapA instanceof vm.runInContext('Map', a), mapA.get(1));
b.probe = [1];
console.log('sandbox value in b', vm.runInContext('probe instanceof Array', b), vm.runInContext('Array.isArray(probe)', b));
console.log('string tags', Object.prototype.toString.call(arrA), Object.prototype.toString.call(errA), Object.prototype.toString.call(mapA));

// Code generation, classes, generators, async functions in a copy.
const e = vm.createContext({ out: [] });
vm.runInContext(`
  class P { constructor(x) { this.x = x; } get twice() { return this.x * 2; } }
  class Q extends P {}
  function* g() { yield 1; yield 2; }
  out.push(new Q(4).twice, [...g()].join('+'), new Function('a', 'return a + 1')(1));
  out.push(eval('typeof Q'), /a(b)/.exec('ab')[1], JSON.stringify({ a: [1] }));
  out.push(new Intl.NumberFormat('en-US').format(1234.5), [3, 1, 2].sort().join());
  out.push(Object.getPrototypeOf(async function () {}).constructor.name);
  (async () => { await null; out.push('async'); })();
`, e);
Promise.resolve().then(() => console.log('copy runs', e.out.join(' | ')));

// A context made after heavy collection works.
let keep = [];
for (let i = 0; i < 300000; i++) {
  keep.push({ i, s: 'x' + i });
  if (keep.length > 1000) keep = [];
}
if (typeof gc === 'function') gc();
const many = [];
for (let i = 0; i < 50; i++) {
  many.push(vm.createContext({ i }));
  for (let j = 0; j < 2000; j++) keep.push([j]);
  keep = [];
}
let ok = 0;
for (const ctx of many) {
  if (vm.runInContext('[i, i + 1].map((x) => x * 2).reduce((s, x) => s + x) === 4 * i + 2 && new Map([[i, 1]]).has(i)', ctx)) ok++;
}
console.log('after collection', ok, 'of', many.length);
const late = vm.createContext({});
console.log('late context', vm.runInContext('[1, 2, 3].map(String).join("-") + " " + typeof Array.prototype.push + " " + [].extra', late));
