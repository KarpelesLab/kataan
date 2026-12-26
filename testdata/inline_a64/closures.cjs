// Inlined closures and the variables they capture
// (`closures.cjs.expected`, recorded with `node closures.cjs`).
'use strict';
const N = 3000;
function counter() {
  let c = 0;
  return { inc: () => ++c, get: () => c };
}
function run() {
  const k = counter();
  let s = 0;
  for (let i = 0; i < N; i++) {
    k.inc();
    s += k.get();
  }
  return s;
}
console.log(run());

function run2() {
  let base = 0;
  const add = (x) => x + base;
  let s = 0;
  for (let i = 0; i < N; i++) {
    base = i & 3;
    s += add(i);
  }
  return s;
}
console.log(run2());

function run3() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const f = () => i * 2;
    s += f();
  }
  return s;
}
console.log(run3());

function make(a, b) {
  const o = { a };
  return (x) => {
    o.a += x;
    return o.a + b;
  };
}
function run4() {
  const f = make(1, 2);
  const g = make(10, 20);
  let s = 0;
  for (let i = 0; i < N; i++) s += (i & 1 ? f : g)(i & 7);
  return s;
}
console.log(run4());

let shared = 0;
const bump = () => { shared += 1; return shared; };
function run5() {
  let s = 0;
  for (let i = 0; i < N; i++) s += bump() - shared;
  return [s, shared];
}
console.log(run5().join(' '));

// Closures called through a computed key (`fs[k](…)`).
function run6() {
  const fs = [(x) => x + 1, (x) => x * 3];
  let s = 0;
  for (let i = 0; i < N; i++) s += fs[i & 1](i);
  return s;
}
console.log(run6());
