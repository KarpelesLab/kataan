// Hot code calling hot code natively, several levels deep, and accessors
// entered from compiled code: every activation keeps its frame and its
// position (`compiled.cjs.expected`, recorded with `node compiled.cjs`).
'use strict';
const dir = __dirname;
function clean(s) { return s.split('\n').filter((l) => !l.includes('node:')).map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/')).join('\n'); }
function l5(i) { if (i === 2999) return new Error('deep5'); return null; }
function l4(i) { const r = l5(i); return r; }
function l3(i) { const r = l4(i); return r; }
function l2(i) { const r = l3(i); return r; }
function l1(i) { const r = l2(i); return r; }
let last;
for (let i = 0; i < 3000; i++) { const e = l1(i); if (e) last = e; }
console.log(clean(last.stack));
// two call sites of the same callee in one function
function leaf(i) { if (i === 2999) return new Error('two sites'); return null; }
function two(i) { const a = leaf(i - 1); const b = leaf(i); return a || b; }
function top2(i) { return two(i); }
for (let i = 0; i < 3000; i++) { const e = top2(i); if (e) last = e; }
console.log(clean(last.stack));
// getter entered from compiled code
const o = { get g() { if (this.n === 2999) return new Error('getter'); return null; }, n: 0 };
function readG(i) { o.n = i; const v = o.g; return v; }
function callRead(i) { const v = readG(i); return v; }
for (let i = 0; i < 3000; i++) { const e = callRead(i); if (e) last = e; }
console.log(clean(last.stack));
// setter throwing from compiled code
const s = { set v(x) { if (x === 2999) throw new RangeError('setter'); } };
function writeV(i) { s.v = i; return i; }
for (let i = 0; i < 3000; i++) { try { writeV(i); } catch (e) { last = e; } }
console.log(clean(last.stack));
// recursion through two functions
function ping(n, stop) { if (n === 0) return stop ? new Error('pingpong') : null; return pong(n - 1, stop); }
function pong(n, stop) { return ping(n - 1, stop) || null; }
for (let i = 0; i < 3000; i++) { const e = ping(6, i === 2999); if (e) last = e; }
console.log(clean(last.stack));
