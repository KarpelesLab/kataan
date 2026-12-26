'use strict';
// A constructor's straight run of writes to its fresh `this`, which
// compiled code makes at once once the adds settled: values of every kind
// into fields that held only Numbers, a setter and then a read-only
// property for one of the keys appearing on the prototype chain mid-loop,
// the prototype replaced, a field written twice, `this` stored into a
// field, runs of two to four fields, collections during the loop.
class P2 { constructor(a, b) { this.a = a; this.b = b; } }
class P3 { constructor(a, b, c) { this.a = a; this.b = b; this.c = c; } }
class P4 { constructor(a, b, c, d) { this.a = a; this.b = b; this.c = c; this.d = d; } }
class Twice { constructor(a) { this.a = a; this.b = a; this.a = a + 1; } }
class Self { constructor(a) { this.a = a; this.me = this; this.b = a; } }

function sum(n, make) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = make(i);
    s += (typeof o.a === 'number' ? o.a : 1) + (typeof o.b === 'number' ? o.b : 2);
  }
  return s;
}
console.log('two', sum(6000, (i) => new P2(i, 1)));
console.log('three', sum(6000, (i) => new P3(i, 1, 2)));
console.log('four', sum(6000, (i) => new P4(i, 1, 2, 3)));
console.log('kinds', sum(6000, (i) => new P3(i % 100 === 99 ? 'x' : i, i % 7 === 0 ? null : 1, i % 50 === 0 ? {} : 2)));
console.log('twice', sum(6000, (i) => new Twice(i)));
console.log('self', sum(6000, (i) => new Self(i)), new Self(3).me.a);

const log = [];
function setters(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 2000) Object.defineProperty(Object.prototype, 'b', { set(v) { log.push(v); }, configurable: true });
    if (i === 2100) delete Object.prototype.b;
    if (i === 3000) Object.defineProperty(P3.prototype, 'c', { value: 9, writable: false, configurable: true });
    if (i === 3100) delete P3.prototype.c;
    let o;
    try {
      o = new P3(i, 1, 2);
    } catch (e) {
      if (i === 3000) console.log('read-only', e.constructor.name);
      continue;
    }
    s += o.a + (o.b === undefined ? 100 : o.b) + (Object.hasOwn(o, 'c') ? o.c : 7);
  }
  return s;
}
console.log('setters', setters(4000), log.length, log[0], log[99]);

function swapped(n) {
  let s = 0;
  const alt = { get a() { return 5; }, set a(v) { s += 1000; } };
  for (let i = 0; i < n; i++) {
    if (i === 1500) Object.setPrototypeOf(P2.prototype, alt);
    if (i === 2500) Object.setPrototypeOf(P2.prototype, Object.prototype);
    const o = new P2(i, 1);
    s += o.a + o.b;
  }
  return s;
}
console.log('swapped', swapped(4000));

function collected(n) {
  const keep = [];
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = new P4(i, [i], { i }, 'v' + (i & 15));
    if (keep.length > 3000) keep.length = 0;
    keep.push(o);
    s += o.a + o.b[0] + o.c.i + o.d.length;
  }
  return s + keep.length;
}
console.log('collected', collected(8000));
