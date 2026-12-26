// Recursion through inlined calls (`recursion.cjs.expected`, recorded with
// `node recursion.cjs`): a leaf inlined into a recursive function, a
// method calling itself, mutual recursion, and recursion that reaches the
// call depth limit through an inlined call.
'use strict';
const N = 3000;
function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
console.log(fib(20));

function leaf(x) { return x + 1; }
function rec(n) { return n === 0 ? 0 : leaf(n) + rec(n - 1); }
let t = 0;
for (let i = 0; i < 200; i++) t += rec(i % 40);
console.log(t);

class T { constructor(d) { this.d = d; } depth(n) { return n === 0 ? this.d : this.depth(n - 1); } }
const tt = new T(7);
let s = 0;
for (let i = 0; i < N; i++) s += tt.depth(i % 5);
console.log(s);

function even(n) { return n === 0 ? true : odd(n - 1); }
function odd(n) { return n === 0 ? false : even(n - 1); }
let e = 0;
for (let i = 0; i < N; i++) e += even(i % 30) ? 1 : 0;
console.log(e);

function down(n) { return n === 0 ? 0 : leaf(n) - n + down(n - 1); }
for (let i = 0; i < 3; i++) {
  try {
    down(1e7);
    console.log('no overflow');
  } catch (err) {
    console.log(err.constructor.name);
  }
}
console.log(down(100));
