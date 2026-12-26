// Polymorphic receivers and callees at one call site
// (`poly.cjs.expected`, recorded with `node poly.cjs`).
'use strict';
const N = 3000;
class A { f(x) { return x + 1; } }
class B { f(x) { return x * 2; } }
class C { f(x) { return x - 3; } }
class D extends A {}
const objs = [new A(), new B(), new C(), new D(), { f(x) { return -x; } }];
function run(k) {
  let s = 0;
  for (let i = 0; i < N; i++) s += objs[i % k].f(i);
  return s;
}
console.log(run(1), run(2), run(3), run(5));

const fs = [(x) => x + 1, (x) => x * 2, function (x) { return x ^ 5; }];
function vals(k) {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const f = fs[i % k];
    s += f(i);
  }
  return s;
}
console.log(vals(1), vals(2), vals(3));

// One class, receivers of several layouts.
class P { constructor(v) { this.v = v; } get2(x) { return this.v + x; } }
const ps = [new P(1), Object.assign(new P(2), { z: 1 }), Object.assign(new P(3), { y: 2, z: 3 })];
function shapes() {
  let s = 0;
  for (let i = 0; i < N; i++) s += ps[i % 3].get2(i);
  return s;
}
console.log(shapes());

// A receiver that is a primitive, then an object.
String.prototype.twice = function () { return this + this; };
function prims() {
  let s = '';
  const xs = ['a', 'b', new String('c')];
  for (let i = 0; i < 300; i++) s = xs[i % 3].twice().slice(0, 2) + s.slice(0, 8);
  return s;
}
console.log(prims());
