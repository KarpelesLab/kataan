// Empty object literals a compiled body allocates inline and grows with
// writes (`literals.cjs.expected`, recorded with `node literals.cjs`):
// adds of every kind of value, past the inline slots and the near spill,
// a literal frozen or given an accessor between its adds, one kept in an
// old array while it grows, and `Object.prototype` gaining a setter and
// then a read-only property for a key the literals add, mid-loop.
'use strict';
const N = 5000;

function mk(i) {
  const o = {};
  o.a = i; o.b = 'x' + (i % 3); o.c = i + 0.5; o.d = null; o.e = [i]; o.f = { i };
  return o;
}
function kinds() {
  let s = 0;
  let t = '';
  for (let i = 0; i < N; i++) {
    const o = mk(i);
    s += o.a + o.c + o.e[0] + o.f.i + o.b.length;
    if (i % 1000 === 9) t += Object.keys(o).join('') + JSON.stringify(o) + ';';
  }
  return [s, t];
}
console.log('kinds', kinds().join(' '));

function wide() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const o = {};
    for (const k of ['p0', 'p1']) o[k] = i;
    o.q0 = 1; o.q1 = 2; o.q2 = 3; o.q3 = 4; o.q4 = 5; o.q5 = 6; o.q6 = 7;
    o.q7 = 8; o.q8 = 9; o.q9 = 10; o.q10 = 11; o.q11 = 12; o.q12 = 13;
    s += o.p0 + o.q4 + o.q9 + o.q12 + Object.keys(o).length;
  }
  return s;
}
console.log('wide', wide());

function interrupted() {
  let s = 0;
  let errs = 0;
  for (let i = 0; i < N; i++) {
    const o = {};
    o.a = i;
    if (i % 7 === 0) Object.freeze(o);
    if (i % 7 === 1) Object.defineProperty(o, 'g', { get() { return 2; }, enumerable: true });
    try { o.b = 1; } catch (e) { errs++; }
    s += o.a + (o.b || 0) + (o.g || 0);
  }
  return [s, errs];
}
console.log('interrupted', interrupted().join(' '));

function kept() {
  const keep = [];
  for (let i = 0; i < 3000; i++) keep.push({ i });
  let junk = 0;
  for (let i = 0; i < N; i++) {
    const o = {};
    keep[i % keep.length] = o;
    o.x = keep[(i + 1) % keep.length];
    o.y = 'v' + i;
    junk += [i, i].length;
  }
  let n = 0;
  for (const o of keep) if (o.y) n++;
  return [n, keep[5].y, junk];
}
console.log('kept', kept().join(' '));

function proto() {
  let s = 0;
  let hits = 0;
  let errs = 0;
  for (let i = 0; i < N; i++) {
    if (i === 2000) Object.defineProperty(Object.prototype, 'zz', { set(v) { hits++; }, get() { return 4; }, configurable: true });
    if (i === 3500) Object.defineProperty(Object.prototype, 'zz', { value: 6, writable: false, configurable: true });
    const o = {};
    o.a = i;
    try { o.zz = i; } catch (e) { errs++; }
    s += o.a + o.zz + (Object.prototype.hasOwnProperty.call(o, 'zz') ? 1 : 0);
  }
  delete Object.prototype.zz;
  return [s, hits, errs];
}
console.log('proto', proto().join(' '));
