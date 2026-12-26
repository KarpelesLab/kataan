'use strict';
// Inlined method calls and getters on receivers made afresh each iteration
// (the guard's layout proof: another receiver of the layout the last
// identification found the method through): the method or getter replaced
// on the prototype mid-loop, an own data property or an own accessor
// shadowing it on some receivers, a receiver of another layout or another
// `[[Prototype]]`, two classes taking turns, and collections during the
// loops.
class Vec {
  constructor(x, y) { this.x = x; this.y = y; }
  add(o) { return new Vec(this.x + o.x, this.y + o.y); }
  get len2() { return this.x * this.x + this.y * this.y; }
}
function chain(n) {
  let v = new Vec(0, 0);
  const d = new Vec(1, 2);
  let t = 0;
  for (let i = 0; i < n; i++) {
    v = v.add(d);
    t += v.len2 % 7;
  }
  return [v.x, v.y, t];
}
console.log('chain', chain(5000));

function replaced(n) {
  const saved = Vec.prototype.add;
  const savedLen = Object.getOwnPropertyDescriptor(Vec.prototype, 'len2');
  let v = new Vec(0, 0);
  const d = new Vec(1, 1);
  let t = 0;
  for (let i = 0; i < n; i++) {
    if (i === 1000) Vec.prototype.add = function (o) { return new Vec(this.x - o.x, this.y); };
    if (i === 1500) Vec.prototype.add = saved;
    if (i === 2000) Object.defineProperty(Vec.prototype, 'len2', { get() { return 3; }, configurable: true });
    if (i === 2500) Object.defineProperty(Vec.prototype, 'len2', savedLen);
    v = v.add(d);
    t += v.len2 % 11;
  }
  return [v.x, v.y, t];
}
console.log('replaced', replaced(3000));

function shadowed(n) {
  let t = 0;
  for (let i = 0; i < n; i++) {
    const v = new Vec(i & 7, 1);
    if (i % 97 === 5) v.add = function () { return new Vec(-1, -1); };
    if (i % 89 === 7) Object.defineProperty(v, 'len2', { get() { return 1000; } });
    if (i % 83 === 9) Object.defineProperty(v, 'add', { get() { return () => new Vec(7, 7); } });
    t += v.add(v).x + v.len2;
  }
  return t;
}
console.log('shadowed', shadowed(4000));

class Vec3 extends Vec { constructor(x, y, z) { super(x, y); this.z = z; } add(o) { return new Vec3(this.x + o.x, this.y + o.y, this.z); } }
function layoutsAndProtos(n) {
  let t = 0;
  const altProto = { add(o) { return new Vec(100, 0); }, get len2() { return 5; } };
  for (let i = 0; i < n; i++) {
    let v = (i & 3) === 0 ? new Vec3(i & 3, 1, 2) : new Vec(i & 7, 2);
    if (i % 101 === 3) v.extra = 1;
    if (i % 103 === 4) Object.setPrototypeOf(v, altProto);
    t += v.add(v).x + v.len2;
  }
  return t;
}
console.log('layoutsAndProtos', layoutsAndProtos(4000));

function churn(n) {
  const keep = [];
  let v = new Vec(0, 0);
  const d = new Vec(1, 0);
  let t = 0;
  for (let i = 0; i < n; i++) {
    v = v.add(d);
    if ((i & 255) === 0) keep.push(v, { i, s: 'x' + i });
    t += v.len2 & 3;
  }
  return [v.x, keep.length, t];
}
console.log('churn', churn(30000));
