// What an inlined body assumed stops holding while it runs
// (`deopt.cjs.expected`, recorded with `node deopt.cjs`): a field that
// becomes a string, an accessor, then is deleted; operands that stop being
// Numbers; and an inlined callee's own loop, whose back-edges poll.
'use strict';
const N = 3000;
class P {
  constructor() { this.x = 1; }
  m(i) { return this.x + i; }
}
function fields() {
  const p = new P();
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1500) p.x = 's';
    if (i === 2000) Object.defineProperty(p, 'x', { get() { return 7; }, configurable: true });
    if (i === 2500) delete p.x;
    const r = p.m(i);
    s += typeof r === 'number' ? (Number.isNaN(r) ? 1 : r) : r.length;
  }
  return s;
}
console.log(fields());

const add = (a, b) => a + b * 2;
function operands() {
  let s = 0;
  const vs = [1, 2.5, 'z', null, undefined, true, 7n];
  for (let i = 0; i < N; i++) {
    const v = i < 2000 ? i : vs[i % vs.length];
    try {
      s = add(s, v);
    } catch (e) {
      s = 0;
    }
  }
  return String(s).slice(0, 40);
}
console.log(operands());

function sumTo(n) {
  let s = 0;
  for (let j = 0; j < n; j++) s += j;
  return s;
}
function loops() {
  let t = 0;
  for (let i = 0; i < N; i++) t += sumTo(i % 50);
  return t;
}
console.log(loops());

function findIn(xs, v) {
  for (let j = 0; j < xs.length; j++) if (xs[j] === v) return j;
  return -1;
}
function loops2() {
  const xs = [];
  for (let i = 0; i < 64; i++) xs.push(i * 3);
  let t = 0;
  for (let i = 0; i < N; i++) {
    if (i === 2000) xs[5] = 'q';
    t += findIn(xs, (i * 3) % 200);
  }
  return t;
}
console.log(loops2());
