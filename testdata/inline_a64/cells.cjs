'use strict';
// Captured variables read and written in loops through their binding
// cells (`CellGet`, `CellSet`, the `NewBox` that makes one): counters made
// afresh each iteration and called a few times, a closure's cell shared by
// two closures, a cell replaced mid-loop by another closure's, objects and
// strings stored into a cell that outlives collections, a variable read
// in its temporal dead zone, a captured loop variable per iteration, and
// a throw from inside a closure that updates its cell, with its stack.
function counter() { let c = 0; return () => ++c; }
let total = 0;
for (let i = 0; i < 4000; i++) { const f = counter(); total += f() + f() + f(); }
console.log('counters', total);

function pair() {
  let n = 0;
  return { inc: () => { n += 2; return n; }, get: () => n };
}
let ps = 0;
const p0 = pair();
for (let i = 0; i < 6000; i++) {
  ps += p0.inc() - p0.get();
  if (i % 1000 === 0) ps += pair().inc();
}
console.log('pair', ps, p0.get());

// A cell swapped mid-loop: the same call site, another closure's cell.
const fs = [counter(), counter()];
let sw = 0;
for (let i = 0; i < 6000; i++) {
  const f = fs[i < 3000 ? 0 : 1];
  sw += f();
  if (i === 4500) fs[1] = counter();
}
console.log('swapped', sw);

// Objects and strings through a cell kept across collections.
function holder() {
  let v = null;
  return { set: (x) => { v = x; }, get: () => v };
}
const h = holder();
let junk = [];
let hs = '';
for (let r = 0; r < 30; r++) {
  for (let i = 0; i < 1500; i++) junk.push({ r, i, s: 'x' + i });
  junk = [];
  h.set({ r, tag: 'young' + r });
  if (r % 7 === 0) h.set('str' + r);
  const g = h.get();
  hs += typeof g === 'string' ? g[3] : g.tag.length;
}
console.log('holder', hs, JSON.stringify(h.get()));

// Captured loop variables: a fresh binding per iteration.
const keep = [];
for (let i = 0; i < 2000; i++) { let j = i * 2; keep.push(() => j + i); if (i % 2) j++; }
let ks = 0;
for (const k of keep) ks += k();
console.log('per-iteration', ks);

// The temporal dead zone.
function tdz(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    try { s += (() => late)(); } catch (e) { s += e instanceof ReferenceError ? 1 : 100; }
    if (i === n - 1) break;
  }
  let late = 5;
  return s + (() => late)();
}
console.log('tdz', tdz(3000));

// A throw from a closure updating its cell, and its stack.
function thrower() {
  let c = 0;
  return function bump(limit) {
    c++;
    if (c > limit) throw new Error('over ' + c);
    return c;
  };
}
const b = thrower();
let bs = 0;
try {
  for (let i = 0; i < 10000; i++) bs += b(7000);
} catch (e) {
  console.log('thrown', bs, e.message, e.stack.split('\n').slice(0, 3).map((l) => l.trim().split(' (')[0]).join(' | '));
}
