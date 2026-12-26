// Calls with spread arguments at sites a hot caller inlines
// (`spread.cjs.expected`, recorded with `node spread.cjs`): of a function
// and of a method, with items before the spread, arrays shorter and longer
// than the callee's parameters, holes, a string and a `Set` spread (no
// plain array), an array whose iterator is replaced mid-loop, and a callee
// that reads `arguments`.
'use strict';
const N = 4000;

function add3(a, b, c) { return a + b + c; }
const calc = { k: 10, scale(a, b) { return (a + b) * this.k; } };
function plain() {
  let s = 0;
  const arr = [1, 2, 3];
  for (let i = 0; i < N; i++) {
    arr[0] = i;
    s += add3(...arr) + calc.scale(...arr) + add3(i, ...arr);
  }
  return s;
}
console.log('plain', plain());

function lengths() {
  let t = '';
  const shapes = [[], [1], [1, 2], [1, 2, 3, 4, 5], [, 2, ], 'xyz', new Set([7, 8, 9])];
  for (let i = 0; i < N; i++) {
    const r = String(add3(...shapes[i % shapes.length]));
    if (i % 997 < 7) t += r + ';';
  }
  return t;
}
console.log('lengths', lengths());

function countArgs() { return arguments.length; }
function args() {
  let s = 0;
  const arr = [1, 2];
  for (let i = 0; i < N; i++) {
    if (i === 2000) arr.push(3);
    s += countArgs(...arr) + countArgs(0, ...arr);
  }
  return s;
}
console.log('args', args());

function iterator() {
  let s = 0;
  const arr = [1, 2, 3];
  const saved = Array.prototype[Symbol.iterator];
  for (let i = 0; i < N; i++) {
    if (i === 1500) Array.prototype[Symbol.iterator] = function* () { yield 100; yield 200; yield 300; };
    if (i === 2500) Array.prototype[Symbol.iterator] = saved;
    s += add3(...arr);
  }
  return s;
}
console.log('iterator', iterator());
