'use strict';
// Methods read before their arguments (`o.m(f(x))`: a `GetMethod`, then
// the call) in loops, whose reads compiled code keeps proofs of: the same
// receiver again and again, the method replaced on the prototype mid-loop
// (an in-place store) and by an own property (an add), the prototype
// swapped, a getter where the method was, receivers of two classes taking
// turns, collections during the loop, and a throw from the method with its
// stack.
class S {
  constructor() { this.n = 0; this.tasks = [1, 2, 3]; }
  route(p, to) { this.n += p + to; return this.n; }
}
class T extends S { route(p, to) { this.n -= p; return to; } }
const bump = (x) => x + 1;

function steady(s, k) {
  let r = 0;
  for (let i = 0; i < k; i++) r += s.route(bump(i), i % s.tasks.length);
  return r;
}
const s = new S();
console.log('steady', steady(s, 5000), s.n);

function replaced(s, k) {
  let r = 0;
  for (let i = 0; i < k; i++) {
    r += s.route(bump(i), i & 3);
    if (i === 2000) S.prototype.route = function (p) { return p * 2; };
    if (i === 3000) s.route = function (p) { return -p; };
    if (i === 4000) delete s.route;
  }
  return r;
}
const s2 = new S();
console.log('replaced', replaced(s2, 5000));
S.prototype.route = function (p, to) { this.n += p + to; return this.n; };

function swapped(objs, k) {
  let r = 0;
  for (let i = 0; i < k; i++) {
    const o = objs[(i >> 7) & 1];
    r += o.route(bump(i), 1);
    if (i === 3000) Object.setPrototypeOf(objs[0], T.prototype);
  }
  return r;
}
const a = new S(), b = new T();
console.log('swapped', swapped([a, b], 5000), a.n, b.n);

function getter(k) {
  class G { constructor() { this.n = 0; } m(x) { return x; } }
  const g = new G();
  let r = 0;
  for (let i = 0; i < k; i++) {
    r += g.m(bump(i));
    if (i === 2500) Object.defineProperty(G.prototype, 'm', { get() { return (x) => -x; }, configurable: true });
  }
  return r;
}
console.log('getter', getter(5000));

function collected(k) {
  const o = new S();
  let r = 0;
  let junk = [];
  for (let i = 0; i < k; i++) {
    r += o.route(bump(i), 0) & 1023;
    junk.push({ i, s: 'j' + i });
    if (junk.length > 500) junk = [];
  }
  return r;
}
console.log('collected', collected(8000));

class U { m(x) { if (x > 4000) throw new Error('big ' + x); return x; } }
function thrower(u, k) {
  let r = 0;
  for (let i = 0; i < k; i++) r += u.m(bump(i));
  return r;
}
try {
  thrower(new U(), 6000);
} catch (e) {
  console.log('thrown', e.message, e.stack.split('\n').slice(1, 3).map((l) => l.trim().split(' ')[1]).join(' < '));
}
