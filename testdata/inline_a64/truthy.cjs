'use strict';
// ToBoolean in conditions and `!` (`JumpIfFalse`, `Not`), which compiled
// code decides inline for booleans, `undefined` / `null`, Numbers and
// objects: values of every kind taking turns at one test, a dictionary-mode
// object, wrappers, functions (a class's field initializer tested before
// its call), arrays, strings, BigInts, symbols, proxies and built-ins.
const dict = { a: 1 };
for (let i = 0; i < 40; i++) dict['k' + i] = i;
for (let i = 0; i < 40; i += 2) delete dict['k' + i];
const values = [
  true, false, undefined, null, 0, -0, NaN, 1, -1, 0.5, Infinity, -Infinity,
  '', 'a', '0', {}, [], [0], function () {}, () => 0, class {}, dict,
  new Boolean(false), new Number(0), new String(''), 0n, 1n, -1n, Symbol('s'),
  new Proxy({}, {}), Math.max, Math, new Map(), /x/, new Date(0), Object.create(null),
];
function test(v) { if (v) return 1; return 0; }
function not(v) { return !v; }
function both(v) { return v && !v ? 2 : v || 'falsy'; }
function loopCount(n) { let c = 0, x = n; while (x) { c++; x = x < 0 ? x + 0.5 : x - 1; } return c; }
function linked(n) {
  let head = null;
  for (let i = 0; i < n; i++) head = { v: i, next: head };
  let s = 0;
  for (let p = head; p; p = p.next) s += p.v;
  let q = head; while (q.next) q = q.next;
  return [s, q.v];
}
let out = [];
for (let r = 0; r < 300; r++) {
  let s = 0, t = 0, u = [];
  for (let i = 0; i < values.length; i++) {
    s += test(values[i]) << (i % 31);
    t += not(values[i]) ? 1 : 0;
    if (r === 299) {
      const b = both(values[i]);
      u.push(typeof b === 'symbol' ? 'sym' : typeof b === 'object' && b !== null ? typeof b : String(b));
    }
  }
  if (r === 299) out = [s, t, u.join(' ')];
}
console.log(out[0], out[1]);
console.log(out[2]);
let lc = 0;
for (let i = 0; i < 2000; i++) lc += loopCount(i & 15) + loopCount(-(i & 3));
console.log('loops', lc);
console.log('linked', linked(2000));
class WithFields { a = 1; b = [2]; c = { d: 3 }; }
class NoFields { constructor() { this.a = 1; } }
let fs = 0;
for (let i = 0; i < 3000; i++) { const w = new WithFields(); const n = new NoFields(); fs += w.a + w.b[0] + w.c.d + n.a; }
console.log('fields', fs);
// A condition whose kind changes mid-loop.
let mix = 0;
for (let i = 0; i < 3000; i++) {
  const v = i < 1000 ? { i } : i < 2000 ? (i & 1 ? i : 0) : i & 1 ? 'x' : '';
  if (v) mix++;
  if (!v) mix += 2;
}
console.log('mix', mix);
