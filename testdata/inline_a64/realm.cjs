// Callees from another realm (`vm` contexts) at hot call sites
// (`realm.cjs.expected`, recorded with `node realm.cjs`).
'use strict';
const vm = require('vm');
const N = 3000;
const ctx = vm.createContext({});
const f = vm.runInContext('(function (x) { return x + 1; })', ctx);
const o = vm.runInContext('({ k: 3, m(x) { return x * this.k; } })', ctx);
function run() {
  let s = 0;
  for (let i = 0; i < N; i++) s += f(i) + o.m(i);
  return s;
}
console.log(run());

const thrower = vm.runInContext('(function (x) { if (x === 5) null.y; return x; })', ctx);
function run2() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    try {
      s += thrower(i % 10);
    } catch (e) {
      if (i === N - 5) console.log(e instanceof TypeError, e.constructor.name);
    }
  }
  return s;
}
console.log(run2());

// A local callee and a foreign one at the same site.
const local = (x) => x - 1;
function mixed() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const g = i % 4 === 0 ? f : local;
    s += g(i);
  }
  return s;
}
console.log(mixed());
