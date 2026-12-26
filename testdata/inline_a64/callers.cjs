// Generators and async functions whose bodies inline calls
// (`callers.cjs.expected`, recorded with `node callers.cjs`).
'use strict';
const N = 3000;
class P {
  constructor() { this.k = 2; }
  m(i) { return i * this.k; }
  t(i) { if (i % 1000 === 999) null.x; return i; }
}
const p = new P();
function* gen(n) {
  for (let i = 0; i < n; i++) yield p.m(i);
}
let s = 0;
for (const v of gen(N)) s += v;
console.log(s);

function* gen2(n) {
  for (let i = 0; i < n; i++) {
    try {
      yield p.t(i);
    } catch (e) {
      yield -1;
    }
  }
}
let c = 0;
for (const v of gen2(N)) c += v;
console.log(c);

const f = (x) => x + 1;
async function af(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    s += p.m(i) + f(i);
    if (i % 500 === 0) await null;
  }
  return s;
}
async function af2(n) {
  let caught = 0;
  for (let i = 0; i < n; i++) {
    try {
      p.t(i);
    } catch (e) {
      caught++;
      await null;
    }
  }
  return caught;
}
af(N).then((v) => console.log('async', v));
af2(N).then((v) => console.log('async2', v));
