// Inlined callees whose ops allocate (and so may collect) while compiled
// callers keep their results (`gc.cjs.expected`, recorded with
// `node gc.cjs`).
'use strict';
const N = 9000;
class P {
  constructor(x) { this.x = x; }
  mk(i) { return { a: i + this.x, b: [i, i + 1], s: 'v' + i }; }
  str(i) { return 'k' + (i % 97) + ':' + this.x; }
}
const p = new P(2);
function run() {
  const keep = [];
  let s = 0;
  for (let i = 0; i < N; i++) {
    const o = p.mk(i);
    s += o.a + o.b[1] + o.s.length;
    if (i % 100 === 0) keep.push(o);
  }
  return [s, keep.length, keep[keep.length - 1].s, keep[3].b.join()];
}
console.log(run().join(' '));

function strs() {
  const m = new Map();
  for (let i = 0; i < N; i++) {
    const k = p.str(i);
    m.set(k, (m.get(k) || 0) + 1);
  }
  return [m.size, m.get('k5:2')];
}
console.log(strs().join(' '));

const mkPair = (a, b) => [a, { b }];
function pairs() {
  let s = 0;
  let last;
  for (let i = 0; i < N; i++) {
    last = mkPair(i, 'x'.repeat(i % 5));
    s += last[0] + last[1].b.length;
  }
  return [s, last[1].b];
}
console.log(pairs().join(' '));
