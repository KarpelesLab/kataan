// Objects a compiled body allocates and grows inline (`objects.cjs.expected`,
// recorded with `node objects.cjs`): `new` of base constructors whose adds
// differ by branch and order, a getter or setter on the prototype, class
// fields, objects grown past their inline slots and their near spill,
// frozen and sealed objects and prototypes, `Object.defineProperty` in a
// constructor, a prototype that gains a setter or a read-only property in
// the middle of a loop, a constructor's `prototype` replaced, and values of
// every kind into fields that held only Numbers.
'use strict';
const N = 6000;

class P2 { constructor(x, y) { this.x = x; this.y = y; } }
function pairs() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const p = new P2(i, 2 * i);
    s += p.x + p.y;
  }
  return s;
}
console.log('pairs', pairs());

// Adds that depend on a branch, in two orders.
class C {
  constructor(i) {
    if (i % 3 === 0) { this.a = i; this.b = 'b' + (i % 7); } else { this.b = i; this.a = -i; }
    if (i % 5 === 0) this.c = [i];
  }
}
function branches() {
  let s = 0;
  let t = '';
  for (let i = 0; i < N; i++) {
    const o = new C(i);
    s += typeof o.a === 'number' ? o.a : 0;
    if (o.c) s += o.c[0];
    if (i % 1000 === 3) t += Object.keys(o).join('') + typeof o.b + ';';
  }
  return [s, t];
}
console.log('branches', branches().join(' '));

// A getter and a setter on the prototype: the adds of other keys still
// take place, the accessor's key goes through the setter.
class G {
  constructor(v) { this.v = v; this.w = v + 1; this.z = v; }
  get twice() { return this.v * 2; }
  set z(q) { this._z = q * 3; }
  get z() { return this._z; }
}
function getters() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const g = new G(i);
    s += g.twice + g.w + g.z;
    if (Object.prototype.hasOwnProperty.call(g, 'z')) s = -1;
  }
  return s;
}
console.log('getters', getters());

// Class fields (their initializer runs first), with a computed default.
let made = 0;
class F {
  a = 1;
  b = ++made;
  ['c' + 'd'] = 'cd';
  constructor(x) { this.x = x; }
}
function fields() {
  let s = 0;
  let last;
  for (let i = 0; i < N; i++) {
    last = new F(i);
    s += last.a + last.b + last.x + last.cd.length;
  }
  return [s, Object.keys(last).join(','), made];
}
console.log('fields', fields().join(' '));

// Objects grown past the inline slots (4), and past the near spill (12).
function Wide(i) {
  this.k0 = i; this.k1 = i + 1; this.k2 = i + 2; this.k3 = i + 3;
  this.k4 = i + 4; this.k5 = 'five'; this.k6 = i + 6; this.k7 = null;
  this.k8 = i + 8; this.k9 = i + 9; this.k10 = i + 10; this.k11 = i + 11;
  this.k12 = i + 12; this.k13 = { i }; this.k14 = i + 14;
}
function wide() {
  let s = 0;
  let keep = [];
  for (let i = 0; i < N; i++) {
    const w = new Wide(i);
    s += w.k0 + w.k4 + w.k11 + w.k12 + w.k13.i + w.k14 + w.k5.length;
    if (i % 500 === 0) keep.push(w);
  }
  return [s, keep.length, Object.keys(keep[3]).length, keep[3].k13.i, keep[3].k7];
}
console.log('wide', wide().join(' '));

// The same object grown one key at a time by a write site in a loop.
function grow() {
  const keys = [];
  for (let k = 0; k < 20; k++) keys.push('p' + k);
  let s = 0;
  for (let r = 0; r < 300; r++) {
    const o = {};
    for (let k = 0; k < 20; k++) o[keys[k]] = k + r;
    const q = {};
    q.a = r; q.b = r; q.c = r; q.d = r; q.e = r; q.f = 'f'; q.g = r;
    s += o.p0 + o.p19 + q.e + q.g + q.f.length;
  }
  return s;
}
console.log('grow', grow());

// A frozen prototype: adds to instances still work (no key of the
// prototype's), a frozen or sealed instance takes none.
const fp = Object.freeze({ shared: 7, get g() { return 1; } });
function Fz(i) { this.i = i; this.j = i; }
Fz.prototype = fp;
function frozen() {
  let s = 0;
  let errs = 0;
  for (let i = 0; i < N; i++) {
    const o = new Fz(i);
    s += o.i + o.j + o.shared;
    if (i % 100 === 0) {
      Object.freeze(o);
      try { o.k = 1; } catch (e) { errs++; }
      try { o.i = 2; } catch (e) { errs++; }
    } else if (i % 100 === 1) {
      Object.seal(o);
      try { o.k = 1; } catch (e) { errs++; }
      o.i = 5;
      s += o.i;
    } else if (i % 100 === 2) {
      Object.preventExtensions(o);
      try { o.k = 1; } catch (e) { errs++; }
    }
  }
  return [s, errs];
}
console.log('frozen', frozen().join(' '));

// `Object.defineProperty` in a constructor, between adds.
class D {
  constructor(i) {
    this.a = i;
    Object.defineProperty(this, 'hidden', { value: i * 2, enumerable: false, writable: i % 2 === 0 });
    this.b = i + 1;
  }
}
function defines() {
  let s = 0;
  let errs = 0;
  for (let i = 0; i < N; i++) {
    const d = new D(i);
    try { d.hidden = 0; } catch (e) { errs++; }
    s += d.a + d.b + d.hidden;
  }
  return [s, errs, Object.keys(new D(1)).join(',')];
}
console.log('defines', defines().join(' '));

// The prototype gains a setter, then a read-only property, mid-loop: the
// adds after that must not make own properties.
function Q(i) { this.a = i; this.b = i; }
function proto() {
  let s = 0;
  let errs = 0;
  let hits = 0;
  for (let i = 0; i < N; i++) {
    if (i === 2000) Object.defineProperty(Q.prototype, 'b', { set(v) { hits++; }, get() { return 3; }, configurable: true });
    if (i === 4000) Object.defineProperty(Q.prototype, 'b', { value: 9, writable: false, configurable: true });
    let q;
    try { q = new Q(i); } catch (e) { errs++; continue; }
    s += q.a + q.b;
  }
  return [s, errs, hits];
}
console.log('proto', proto().join(' '));

// A constructor's `prototype` replaced mid-loop.
function R(i) { this.r = i; }
function replaced() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 3000) R.prototype = { tag: 5 };
    const r = new R(i);
    s += r.r + (r.tag || 0) + (Object.getPrototypeOf(r) === R.prototype ? 1 : 0);
  }
  return s;
}
console.log('replaced', replaced());

// Values of every kind into a field that held Numbers only, and objects
// stored into an object that lives long enough to be old.
class V { constructor(v) { this.v = v; this.n = 1; } }
function kinds() {
  const old = new V(0);
  const vals = [1.5, 'str', null, undefined, true, { o: 1 }, [2], NaN, -0, 10n, Symbol.for('s')];
  let out = [];
  let junk = [];
  for (let i = 0; i < N; i++) {
    const x = i < 3000 ? i : vals[i % vals.length];
    const o = new V(x);
    old.n = { i };
    old.v = o;
    if (i % 4 === 0) junk.push([i, String(i)]);
    if (junk.length > 50) junk = [];
    if (i % 997 === 0 || i > N - 12) out.push(typeof o.v === 'symbol' ? 'sym' : String(o.v));
  }
  return [out.join(','), old.n.i, old.v.n];
}
console.log('kinds', kinds().join(' '));

// A constructor that returns an object, and one that throws after its adds.
function Ret(i) { this.a = i; if (i % 2) return { other: i }; }
function Thr(i) { this.a = i; if (i % 1000 === 7) throw new Error('bad ' + i); this.b = i; }
function returns() {
  let s = 0;
  let errs = '';
  for (let i = 0; i < N; i++) {
    const r = new Ret(i);
    s += r.a === undefined ? r.other : r.a;
    try { s += new Thr(i).b; } catch (e) { errs += e.message + ';'; }
  }
  return [s, errs];
}
console.log('returns', returns().join(' '));

// A null-prototype receiver and objects made by `Object.create`.
function bare() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const o = Object.create(null);
    o.a = i; o.b = i + 1;
    const p = Object.create(P2.prototype);
    p.x = i; p.y = 1;
    s += o.a + o.b + p.x + p.y + (p instanceof P2 ? 1 : 0);
  }
  return s;
}
console.log('bare', bare());

// Many objects kept alive while more are made (collections during the
// loop), each made by a constructor that allocates too.
class Node2 { constructor(v, next) { this.v = v; this.next = next; this.tag = 'n' + (v % 10); this.arr = [v]; } }
function lists() {
  let head = null;
  let s = 0;
  for (let i = 0; i < N; i++) {
    head = new Node2(i, i % 64 === 0 ? null : head);
    s += head.v + head.arr[0] + head.tag.length;
  }
  let n = 0;
  for (let p = head; p; p = p.next) n++;
  return [s, n, head.tag];
}
console.log('lists', lists().join(' '));

// Derived classes: one with its own constructor, one forwarding to its
// base's (the record of the construct then names the base's body).
class Base { constructor(x) { this.x = x; this.k = 'base'; } }
class Own extends Base { constructor(x) { super(x * 2); this.y = x; } }
class Fwd extends Base {}
class Fwd2 extends Fwd { get z() { return this.x + 1; } }
function derived() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const o = new Own(i);
    const f = new Fwd(i);
    const g = new Fwd2(i);
    s += o.x + o.y + f.x + g.z + (g instanceof Base ? 1 : 0) + o.k.length;
  }
  return [s, Object.keys(new Own(1)).join(','), Object.keys(new Fwd2(1)).join(',')];
}
console.log('derived', derived().join(' '));
