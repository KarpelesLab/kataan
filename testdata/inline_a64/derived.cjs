// `new` of derived classes, whose `super(…)` a hot caller inlines too
// (`derived.cjs.expected`, recorded with `node derived.cjs`): two and three
// levels of classes, `new.target` seen by the base, fields on the derived
// class, a base constructor that throws, the class's parent swapped
// mid-loop, a derived constructor that returns its own object, a method
// and a getter of the derived class on the result, and collections during
// the loop.
'use strict';
const N = 5000;

class A { constructor(x) { this.x = x; } sum() { return this.x; } }
class B extends A { constructor(x) { super(x * 2); this.y = x; } sum() { return this.x + this.y; } }
class C extends B { constructor(x) { super(x + 1); this.z = 'c'; } get tag() { return this.z + this.y; } }
function levels() {
  let s = 0;
  let t = '';
  for (let i = 0; i < N; i++) {
    const b = new B(i);
    const c = new C(i);
    s += b.sum() + c.sum() + c.tag.length;
    if (i % 1000 === 1) t += Object.keys(c).join('') + (c instanceof A) + (c.constructor === C) + ';';
  }
  return [s, t];
}
console.log('levels', levels().join(' '));

class T { constructor() { this.nt = new.target.name; } }
class U extends T { constructor(k) { super(); this.k = k; } }
function target() {
  let t = '';
  for (let i = 0; i < N; i++) {
    const u = new U(i);
    if (i % 1000 === 0) t += u.nt + u.k + ';';
  }
  return t;
}
console.log('target', target());

let counter = 0;
class F extends A { f1 = ++counter; f2 = 'two'; constructor(x) { super(x); this.after = this.f1 + 1; } }
function fields() {
  let s = 0;
  let last;
  for (let i = 0; i < N; i++) {
    last = new F(i);
    s += last.x + last.f1 + last.after + last.f2.length;
  }
  return [s, Object.keys(last).join(','), counter];
}
console.log('fields', fields().join(' '));

class Picky { constructor(x) { if (x % 1000 === 13) throw new RangeError('bad ' + x); this.x = x; } }
class Kid extends Picky { constructor(x) { super(x); this.ok = true; } }
function throwing() {
  let s = 0;
  let errs = '';
  for (let i = 0; i < N; i++) {
    try { s += new Kid(i).x; } catch (e) { errs += e.message + (e instanceof RangeError) + ';'; }
  }
  return [s, errs];
}
console.log('throwing', throwing().join(' '));

class P1 { constructor(x) { this.p = 'p1:' + x; } }
class P2 { constructor(x) { this.p = 'p2:' + x; this.extra = 1; } }
class Child extends P1 { constructor(x) { super(x); this.c = x; } }
function swapped() {
  let t = '';
  for (let i = 0; i < N; i++) {
    if (i === 2500) Object.setPrototypeOf(Child, P2);
    const o = new Child(i);
    if (i % 1000 === 0 || i === 2500) t += o.p + (o.extra || 0) + ';';
  }
  return t;
}
console.log('swapped', swapped());

class Own extends A { constructor(x) { super(x); if (x % 2) return { own: x }; } }
function returns() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const o = new Own(i);
    s += o.own === undefined ? o.x : -o.own;
  }
  return s;
}
console.log('returns', returns());

class Node2 extends A { constructor(x, next) { super(x); this.next = next; this.arr = [x, 'n' + x]; } }
function lists() {
  let head = null;
  let s = 0;
  for (let i = 0; i < N; i++) {
    head = new Node2(i, i % 50 === 0 ? null : head);
    s += head.x + head.arr[0] + head.arr[1].length;
  }
  let n = 0;
  for (let p = head; p; p = p.next) n++;
  return [s, n];
}
console.log('lists', lists().join(' '));
