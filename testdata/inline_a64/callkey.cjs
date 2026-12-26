'use strict';
// Computed-key calls (`recv[key](args)`, `Op::CallKey`) from hot callers and
// top-level loops: closures in an array, methods by a computed name, `this`
// the receiver, holes and getters and non-callables, built-in methods,
// recursion through the site, callees replaced mid-loop and throws.
function t1() {
  const fs = []; for (let i = 0; i < 50; i++) fs.push((x) => x + i);
  let total = 0;
  for (let r = 0; r < 300; r++) for (let i = 0; i < fs.length; i++) total = (total + fs[i](r)) | 0;
  return total;
}
console.log('t1', t1());
function t2() {
  const o = { a(x) { return this.k + x; }, b(x) { return this.k * x; }, k: 3 };
  const ks = ['a', 'b'];
  let s = 0;
  for (let i = 0; i < 2000; i++) s += o[ks[i & 1]](i);
  return s;
}
console.log('t2', t2());
function t3() {
  // this is the array
  const arr = [function () { return this.length; }, function (a, b) { return a + b + this.length; }];
  let s = 0;
  for (let i = 0; i < 3000; i++) s += arr[i & 1](i, 1);
  return s;
}
console.log('t3', t3());
function t4() {
  // holes, out of bounds, non-callables, getters
  const arr = [(x) => x, , 5];
  Object.defineProperty(arr, 3, { get() { return (x) => -x; } });
  let s = 0, errs = 0;
  for (let i = 0; i < 2000; i++) {
    try { s += arr[i & 7](i); } catch (e) { errs++; if (i < 8) console.log(i, e.constructor.name, e.message); }
  }
  return [s, errs];
}
console.log('t4', t4());
function t5() {
  // builtins via computed key
  const a = [3, 1, 2];
  let s = 0;
  const m = ['indexOf', 'includes'];
  for (let i = 0; i < 2000; i++) s += +a[m[i & 1]](i % 4);
  return s;
}
console.log('t5', t5());
function t6() {
  // recursion through a CallKey site, throwing deep
  const tbl = [];
  tbl.push(function f(n) { if (n === 0) throw new Error('bottom'); return tbl[0](n - 1) + 1; });
  let s = 0;
  for (let i = 0; i < 200; i++) { try { s += tbl[0](i % 20); } catch (e) { s += e.message.length; } }
  return s;
}
console.log('t6', t6());
function t7() {
  // callee replaced mid-loop, arrays mutated
  const fs = [(x) => x + 1, (x) => x + 2];
  let s = 0;
  for (let i = 0; i < 3000; i++) {
    if (i === 1500) fs[0] = (x) => x * 2;
    if (i === 2000) fs.length = 1;
    try { s += fs[i & 1](i); } catch (e) { s -= 1; }
  }
  return s;
}
console.log('t7', t7());
let top = 0;
const gfs = []; for (let i = 0; i < 100; i++) gfs.push((x) => x + i);
for (let r = 0; r < 100; r++) for (let i = 0; i < gfs.length; i++) top = (top + gfs[i](r)) | 0;
console.log('top', top);
// a stack trace through a CallKey call
function thrower() { throw new Error('boom'); }
const tt = [thrower];
function callIt() { return tt[0](); }
// (Only the frames' function names and lines: a method frame's receiver
// type is left out.)
const frames = (e) => e.stack.split('\n').slice(1, 4).map((l) => {
  const m = /at (.*) \(.*:(\d+):\d+\)$/.exec(l);
  return m ? `${m[1].replace(/^.*\./, '')}:${m[2]}` : l.trim();
});
for (let i = 0; i < 300; i++) { try { callIt(); } catch (e) { if (i === 299) console.log(e.message, frames(e).join(' ')); } }
// a throwing element read (a getter) and a non-callable's TypeError, by a hot caller
const og = { get [3]() { throw new RangeError('getter'); } };
function viaGetter(i) { return og[i & 3](i); }
let caught = 0;
for (let i = 0; i < 400; i++) { try { viaGetter(i); } catch (e) { caught++; if (i === 1 || i === 3 || i === 7) console.log(i, e.constructor.name, e.message, frames(e)[0]); } }
console.log('caught', caught);
