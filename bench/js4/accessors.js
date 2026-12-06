// Accessor-heavy loops (original): class getters/setters, an object-literal
// accessor pair, and a getter installed with Object.defineProperty, read and
// written inside a hot loop.
const N = typeof AC_N === 'number' ? AC_N : 3000000;

class Vec {
  constructor(x, y) { this._x = x; this._y = y; }
  get x() { return this._x; }
  set x(v) { this._x = v; }
  get y() { return this._y; }
  set y(v) { this._y = v; }
  get len2() { return this._x * this._x + this._y * this._y; }
}
const counter = {
  _n: 0,
  get n() { return this._n; },
  set n(v) { this._n = v & 0xffff; },
};
const box = { v: 3 };
Object.defineProperty(box, 'twice', { get() { return this.v * 2; } });

const v = new Vec(1, 2);
let acc = 0;
for (let i = 0; i < N; i++) {
  v.x = (v.x + 1) & 1023;
  v.y = v.x ^ (i & 255);
  acc = (acc + v.len2) | 0;
  counter.n = counter.n + 3;
  acc = (acc + counter.n + box.twice) | 0;
}
console.log(acc, v.x, v.y, counter.n);
