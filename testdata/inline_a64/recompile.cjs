'use strict';
// Loops whose call sites had no callee when their body was compiled (a
// later loop of top-level code or of a long function, entered by on-stack
// replacement when the first loop got hot), which the body is recompiled
// to inline once they settle: computed-key calls of closures, method
// calls, plain calls, a callee that throws (and its stack), a loop in a
// `try`, and a callee replaced after the recompile.
const frames = (e) => e.stack.split('\n').slice(1, 3).map((l) => {
  const m = /at (.*) \(.*:(\d+):\d+\)$/.exec(l);
  return m ? `${m[1].replace(/^.*\./, '')}:${m[2]}` : l.trim();
});
let total = 0;
const fs = [];
for (let i = 0; i < 300; i++) fs.push((x) => x + i);
for (let r = 0; r < 300; r++) for (let i = 0; i < fs.length; i++) total = (total + fs[i](r)) | 0;
console.log('closures', total);

const pts = [];
for (let i = 0; i < 2000; i++) pts.push({ x: i, y: i * 2, sum() { return this.x + this.y; } });
let s = 0;
for (let r = 0; r < 20; r++) for (let i = 0; i < pts.length; i++) s += pts[i].sum();
console.log('methods', s);

function sq(x) { return x * x; }
let t = 0;
for (let i = 0; i < 3000; i++) t += i & 1;
for (let i = 0; i < 30000; i++) t += sq(i & 255);
console.log('plain', t);

function thrower(x) { if (x === 29999) throw new RangeError('late ' + x); return x & 3; }
let u = 0;
for (let i = 0; i < 3000; i++) u += i;
try {
  for (let i = 0; i < 30000; i++) u += thrower(i);
} catch (e) {
  console.log('caught', u, e.message, frames(e).join(' '));
}

let v = 0;
let f = (x) => x + 1;
for (let i = 0; i < 3000; i++) v ^= i;
for (let i = 0; i < 40000; i++) {
  if (i === 30000) f = (x) => x - 1;
  v += f(i & 7);
}
console.log('replaced', v);

function long(n) {
  let a = 0;
  for (let i = 0; i < n; i++) a += i % 7;
  const g = (x) => x * 3;
  const h = [g, (x) => x + 2];
  for (let i = 0; i < n; i++) a += h[i & 1](i) + g(i);
  return a;
}
console.log('long', long(20000));
