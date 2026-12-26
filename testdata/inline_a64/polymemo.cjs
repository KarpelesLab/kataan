'use strict';
// A polymorphic method site inlined for several classes, whose first way
// remembers which method each class's receivers found (its ways' memos):
// classes taking turns, a method replaced on one class's prototype
// mid-loop, a receiver's prototype swapped, a receiver with an own
// property or an own accessor shadowing the method, a class arriving
// mid-loop (more classes than ways), two classes sharing a base's method,
// collections moving the objects during the loop, a throwing method.
class A { constructor(v) { this.v = v; } run(k) { return this.v + k; } }
class B { constructor(v) { this.v = v; } run(k) { return this.v * 2 + k; } }
class C { constructor(v) { this.v = v; } run(k) { return this.v - k; } }
class D { constructor(v) { this.v = v; } run(k) { return 1000 + k; } }
class Base { constructor(v) { this.v = v; } run(k) { return this.v * 3 + k; } }
class E extends Base {}
class F extends Base {}

function loop(objs, n, hook) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (hook) hook(i, objs);
    s += objs[i % objs.length].run(i & 7);
  }
  return s;
}
const abc = () => [new A(1), new B(2), new C(3)];
console.log('turns', loop(abc(), 9000));

const savedB = B.prototype.run;
console.log('replaced', loop(abc(), 9000, (i) => {
  if (i === 3000) B.prototype.run = function (k) { return -k; };
  if (i === 6000) B.prototype.run = savedB;
}));

console.log('proto swapped', loop(abc(), 9000, (i, objs) => {
  if (i === 3001) Object.setPrototypeOf(objs[1], C.prototype);
  if (i === 6002) Object.setPrototypeOf(objs[1], B.prototype);
}));

console.log('shadowed', loop(abc(), 9000, (i, objs) => {
  if (i === 2000) objs[0].run = function (k) { return 77 + k; };
  if (i === 4000) delete objs[0].run;
  if (i === 5000) Object.defineProperty(objs[2], 'run', { get() { return (k) => 55 - k; }, configurable: true });
  if (i === 7000) delete objs[2].run;
}));

console.log('arriving', loop(abc(), 9000, (i, objs) => {
  if (i === 4500) objs.push(new D(4));
}));

console.log('shared base', loop([new E(1), new F(2), new A(3)], 9000));

console.log('collected', loop(abc(), 9000, (i, objs) => {
  if (i % 3 === 0) { const junk = []; for (let k = 0; k < 30; k++) junk.push({ k, a: [k] }); }
  if (i % 1000 === 999) objs[i % 3] = [new A(i), new B(i), new C(i)][i % 3];
}));

class T { constructor(v) { this.v = v; } run(k) { if (k === 99) throw new Error('t' + this.v); return k; } }
function throwing(n) {
  const objs = [new A(1), new T(2), new C(3)];
  let s = 0;
  for (let i = 0; i < n; i++) {
    try {
      s += objs[i % 3].run(i % 1000 === 997 ? 99 : i & 7);
    } catch (e) {
      console.log(e.message, e.stack.split('\n').slice(1, 3).map((l) => l.trim().split(' ')[1]).join(' < '));
    }
  }
  return s;
}
console.log('throwing', throwing(6000));
