// A callee redefined while a compiled caller runs (`redefine.cjs.expected`,
// recorded with `node redefine.cjs`): a global reassigned, a prototype
// method replaced and then shadowed by an own one, closures of one
// function with different captures, and a method that stops being a
// function.
'use strict';
const N = 3000;
let g = (x) => x + 1;
function viaGlobal() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === N / 2) g = (x) => x * 2;
    s += g(i);
  }
  return s;
}
console.log(viaGlobal());

class A { m(x) { return x + 1; } }
const a = new A();
function viaMethod() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1000) A.prototype.m = function (x) { return x - 1; };
    if (i === 2000) a.m = (x) => x * 3;
    s += a.m(i);
  }
  return s;
}
console.log(viaMethod());

function mk(k) { return (x) => x + k; }
function closures() {
  let s = 0;
  const fs = [mk(1), mk(2), mk(3)];
  for (let i = 0; i < N; i++) {
    const f = fs[i % 3];
    s += f(i);
  }
  return s;
}
console.log(closures());

function toNonFn() {
  let s = 0;
  const o = { m(x) { return x; } };
  try {
    for (let i = 0; i < N; i++) {
      if (i === 2500) o.m = 5;
      s += o.m(i);
    }
  } catch (e) {
    console.log(e.constructor.name, s);
  }
}
toNonFn();

// The same method with a different body each round.
function rounds() {
  let s = 0;
  const o = {};
  for (let r = 0; r < 6; r++) {
    o.f = new Function('x', 'return x + ' + r + ';');
    for (let i = 0; i < 600; i++) s += o.f(i);
  }
  return s;
}
console.log(rounds());
