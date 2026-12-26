// Getters and setters a receiver owns, called from hot loops
// (`ownacc.cjs.expected`, recorded with `node ownacc.cjs`): an object
// literal's, `Object.defineProperty`'s, one redefined, deleted or turned
// into a data property mid-loop, two receivers taking turns at one site,
// an own accessor shadowing an inherited one, a setter that throws, and
// an accessor on a function object.
'use strict';
const N = 5000;

const counter = {
  n: 0,
  get next() { return ++this.n; },
  set reset(v) { this.n = v; },
};
function literal() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    s += counter.next;
    if (i % 1000 === 999) counter.reset = 0;
  }
  return [s, counter.n];
}
console.log('literal', literal().join(' '));

const box = { v: 2 };
Object.defineProperty(box, 'twice', { get() { return this.v * 2; }, set(x) { this.v = x / 2; }, configurable: true });
function defined() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 2000) Object.defineProperty(box, 'twice', { get() { return this.v * 3; }, configurable: true });
    if (i === 3000) delete box.twice;
    if (i === 4000) Object.defineProperty(box, 'twice', { value: 7, writable: true, configurable: true });
    s += box.twice === undefined ? -1 : box.twice;
    if (i < 1000) box.twice = i;
  }
  return [s, box.v, box.twice];
}
console.log('defined', defined().join(' '));

const a = { get k() { return 'a'; } };
const b = { get k() { return 'b'; } };
function turns() {
  let t = '';
  for (let i = 0; i < N; i++) {
    const o = i % 3 === 0 ? b : a;
    if (i % 997 === 0) t += o.k;
    else o.k;
  }
  return t;
}
console.log('turns', turns());

class Base { get name() { return 'base'; } }
const shadow = new Base();
Object.defineProperty(shadow, 'name', { get() { return 'own'; }, configurable: true });
function shadowing() {
  let t = 0;
  for (let i = 0; i < N; i++) {
    if (i === 2500) delete shadow.name;
    t += shadow.name.length;
  }
  return t;
}
console.log('shadow', shadowing());

const guarded = {
  _v: 0,
  get v() { return this._v; },
  set v(x) { if (x < 0) throw new RangeError('negative ' + x); this._v = x; },
};
function throwing() {
  let errs = 0;
  let s = 0;
  for (let i = 0; i < N; i++) {
    try { guarded.v = i % 500 === 0 ? -i : i; } catch (e) { errs++; }
    s += guarded.v;
  }
  return [s, errs];
}
console.log('throwing', throwing().join(' '));

function fn() {}
Object.defineProperty(fn, 'meta', { get() { return 3; } });
function onFunction() {
  let s = 0;
  for (let i = 0; i < N; i++) s += fn.meta;
  return s;
}
console.log('function', onFunction());
