'use strict';
// Literal definitions (`Op::InitProp`: an object literal's members past its
// one-step part, class fields) and adds past the near spill into the far
// spill, which compiled code makes inline: members of every kind, a setter
// and a read-only property on `Object.prototype` for a defined key (a
// define calls no setter and ignores read-only inherited properties),
// literals of more keys than the inline slots and the near spill hold,
// class fields (base and derived, shadowing a prototype accessor, many of
// them), objects grown far by writes, frozen, given an accessor or a
// deleted key between adds, and collections during the loops.
const K = 'k';
function desc(o) {
  return Object.keys(o).map((k) => {
    const d = Object.getOwnPropertyDescriptor(o, k);
    return `${k}:${typeof d.value === 'object' ? JSON.stringify(d.value) : String(d.value)}${d.writable ? 'w' : ''}${d.enumerable ? 'e' : ''}${d.configurable ? 'c' : ''}`;
  }).join(',');
}

function computed() {
  let s = 0, last;
  for (let i = 0; i < 3000; i++) {
    const o = { a: i, b: 'x' + (i & 3), c: [i], [K]: 4, d: i & 1 ? { n: i } : null };
    s += o.a + o.b.length + o.c[0] + o[K] + (o.d ? o.d.n : 1);
    last = o;
  }
  return [s, desc(last)];
}
console.log('computed', computed());

function many(n) {
  let s = 0, last;
  for (let i = 0; i < n; i++) {
    const o = { a0: i, a1: 1, a2: 2, a3: 3, a4: 4, a5: 5, a6: 6, a7: 7, a8: 8, a9: 9, a10: 10, a11: 11,
      a12: i & 1 ? 'odd' : i, a13: 13, a14: { i }, a15: 15, a16: 16, a17: [i], a18: 18, a19: i };
    s += o.a0 + o.a13 + o.a19 + o.a14.i + o.a17[0] + (typeof o.a12 === 'string' ? 1 : o.a12);
    last = o;
  }
  return [s, Object.keys(last).length, last.a12, last.a19, desc(last).length];
}
console.log('many', many(4000));

function grown(n) {
  let s = 0, last;
  for (let i = 0; i < n; i++) {
    const o = {};
    for (let k = 0; k < 6; k++) o['p' + k] = k;
    o.q0 = i; o.q1 = 1; o.q2 = 2; o.q3 = 3; o.q4 = 4; o.q5 = 5; o.q6 = 6; o.q7 = 7;
    o.q8 = 'far'; o.q9 = { i }; o.q10 = i; o.q11 = 11; o.q12 = 12; o.q13 = 13;
    s += o.q0 + o.q10 + o.q9.i + o.q13 + o.p5;
    last = o;
  }
  return [s, Object.keys(last).join('')];
}
console.log('grown', grown(3000));

function fixedFar(n) {
  let s = 0, last;
  for (let i = 0; i < n; i++) {
    const o = {};
    o.k0 = i; o.k1 = 1; o.k2 = 2; o.k3 = 3; o.k4 = 4; o.k5 = 5; o.k6 = 6; o.k7 = 7; o.k8 = 8;
    o.k9 = 9; o.k10 = 10; o.k11 = 11; o.k12 = 12; o.k13 = 13; o.k14 = 14; o.k15 = i;
    if (i === 1000) Object.freeze(o);
    if (i === 1500) Object.defineProperty(o, 'k3', { get() { return 33; } });
    if (i === 2000) delete o.k5;
    if (i === 2500) { Object.defineProperty(o, 'k16', { value: 16, enumerable: false }); }
    try { o.k16 = i; o.k17 = 'x'; } catch (e) { s += 1000; }
    s += o.k15 + o.k3 + (o.k16 | 0) + (o.k17 ? 1 : 0);
    last = o;
  }
  return [s, desc(last)];
}
console.log('fixedFar', fixedFar(3000));

class Base { x = 1; y = 'two'; z = [3]; constructor(v) { this.v = v; } }
class Many { f0 = 0; f1 = 1; f2 = 2; f3 = 3; f4 = 4; f5 = 5; f6 = 6; f7 = 7; f8 = 8; f9 = 9; f10 = 10; f11 = 11; f12 = 12; f13 = 'thirteen'; f14 = { a: 14 }; }
class Child extends Base { w = 5; constructor(v) { super(v); this.u = v * 2; } }
function fields(n) {
  let s = 0, a, b, c;
  for (let i = 0; i < n; i++) {
    a = new Base(i); b = new Many(); c = new Child(i);
    s += a.x + a.y.length + a.z[0] + a.v + b.f12 + b.f14.a + b.f13.length + c.w + c.u + c.x;
  }
  return [s, desc(a), Object.keys(b).length, desc(c)];
}
console.log('fields', fields(3000));

// An accessor or a read-only property on the prototype chain for a defined
// key: defines ignore both.
let setterCalls = 0;
Object.defineProperty(Object.prototype, 'sa', { set(v) { setterCalls++; }, get() { return 'inherited'; }, configurable: true });
Object.defineProperty(Object.prototype, 'ro', { value: 'proto', writable: false, configurable: true });
class Shadow { sa = 1; ro = 2; }
function shadows(n) {
  let s = 0, o, p;
  for (let i = 0; i < n; i++) {
    o = { sa: i, ro: i + 1, [K]: 0 };
    p = new Shadow();
    s += o.sa + o.ro + p.sa + p.ro;
  }
  return [s, setterCalls, desc(o), desc(p)];
}
console.log('shadows', shadows(2000));
delete Object.prototype.sa;
delete Object.prototype.ro;

// A literal's and a class's define while collections run (garbage kept
// in an array, some of it old).
function churn(n) {
  const keep = [];
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = { a: i, b: { c: i }, [K]: [i, i], d: 'd' + (i % 7), e0: 0, e1: 1, e2: 2, e3: 3, e4: 4, e5: 5, e6: 6, e7: 7, e8: 8, e9: 9, e10: { i } };
    if ((i & 63) === 0) keep.push(o);
    const m = new Many();
    m.f14.a = i;
    if ((i & 127) === 0) keep.push(m);
    s += o.b.c + o.e10.i + m.f14.a;
  }
  let t = 0;
  for (const o of keep) t += o.a !== undefined ? o.a + o.e10.i + o[K][1] : o.f14.a + o.f12;
  return [s, keep.length, t];
}
console.log('churn', churn(20000));
