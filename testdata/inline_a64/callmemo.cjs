'use strict';
// Calls whose callee a site's identity memos remember (`CallMemo`): the
// same closure again and again, fresh closures of one function at one site
// (each its own captures), more functions at one site than it has ways, a
// callee replaced mid-loop, and collections that move cells while the
// loops run.
function adder(k) { return (x) => x + k; }
function stable(n) {
  const f = adder(3);
  let s = 0;
  for (let i = 0; i < n; i++) s += f(i);
  return s;
}
console.log('stable', stable(5000));

function fresh(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const f = adder(i & 31);
    s += f(1) + f(2);
  }
  const g = adder(100);
  for (let i = 0; i < n; i++) s += g(i);
  return s;
}
console.log('fresh', fresh(4000));

function many(n) {
  const fs = [(x) => x + 1, (x) => x * 2, (x) => x - 3, (x) => -x, (x) => x >> 1, (x) => x | 8, function (x) { return x % 5; }];
  let s = 0;
  for (let i = 0; i < n; i++) {
    const f = fs[(i * 7 + (i >> 3)) % fs.length];
    s += f(i);
  }
  return s;
}
console.log('many', many(6000));

function replaced(n) {
  let f = (x) => x + 1;
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 1000) f = (x) => x + 2;
    if (i === 2000) f = adder(-5);
    if (i === 3000) f = function (x) { return this === undefined ? x * 3 : 0; };
    s += f(i);
  }
  return s;
}
console.log('replaced', replaced(4000));

function moved(n) {
  const keep = [];
  const fs = [adder(1), adder(2)];
  let s = 0;
  for (let i = 0; i < n; i++) {
    s += fs[i & 1](i);
    keep.push({ i, a: [i, i + 1], s: 'v' + i });
    if (keep.length > 500) keep.length = 0;
    if (i % 997 === 0) fs[i & 1] = adder(i & 7);
  }
  return s;
}
console.log('moved', moved(30000));

function rec(n) { return n <= 1 ? n : rec(n - 1) + rec(n - 2); }
console.log('rec', rec(20));
