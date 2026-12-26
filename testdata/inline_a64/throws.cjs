// Inlined callees that throw: the error's stack names the inlined frame
// as Node does (`throws.cjs.expected`, recorded with `node throws.cjs`),
// whether the caller catches it, an outer function does, or the throw
// leaves the inlined body of a caller with a `try` around a loop.
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
const N = 3000;
class P {
  constructor() { this.k = 1; }
  t(i) { if (i === N - 1) null.x; return i + this.k; }
  u(o, i) { return o.v.w + i; }
}
const p = new P();
const q = { m(i) { return i === N - 1 ? undefined.y : i; } };
const f = (i, o) => o.a.b + i;

function catchInLoop() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    try {
      s += p.t(i);
    } catch (e) {
      console.log(clean(e.stack));
    }
  }
  return s;
}
console.log(catchInLoop());

function noTry(i) { return q.m(i); }
function outer() {
  let s = 0;
  try {
    for (let i = 0; i < N; i++) s += noTry(i);
  } catch (e) {
    console.log(clean(e.stack));
  }
  return s;
}
console.log(outer());

function valueCall() {
  let s = 0;
  const good = { a: { b: 2 } };
  for (let i = 0; i < N; i++) {
    try {
      s += f(i, i === N - 1 ? {} : good);
    } catch (e) {
      console.log(clean(e.stack));
    }
  }
  return s;
}
console.log(valueCall());

// A throw after the loop, from the same inlined site, many times over.
function many() {
  let n = 0;
  for (let i = 0; i < N; i++) {
    try {
      p.u(i % 7 === 0 ? {} : { v: { w: 1 } }, i);
    } catch (e) {
      n++;
      if (n === 400) console.log(clean(e.stack));
    }
  }
  return n;
}
console.log(many());
