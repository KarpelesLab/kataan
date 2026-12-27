'use strict';
// Receiver-cache ways of a layout compiled in, kept across inline adds to
// other objects: a loop reading one object while it makes and grows fresh
// ones of the same class (method_calls' `v.add(d)`), adds to the read
// object itself mid-loop through another name and through an inlined
// method's `this`, another object of its layout growing, reads after the
// loop that were cold when it was compiled, and collections between.
class V {
  constructor(x, y) { this.x = x; this.y = y; }
  add(o) { return new V(this.x + o.x, this.y + o.y); }
  get len2() { return this.x * this.x + this.y * this.y; }
  grow(k) { this.extra = k; return this; }
}
function run(n, k) {
  let v = new V(0, 0);
  const d = new V(1, 2);
  const alias = [d];
  let t = 0;
  for (let i = 0; i < n; i++) {
    v = v.add(d);
    t += v.len2 % 7;
    if (i === k) alias[0].z = 5;
    if (i === k + 10) d.grow(i);
    if (i === k + 20) new V(3, 4).grow(1);
    t += d.x + (d.z | 0) + (d.extra | 0);
  }
  return [v.x, v.y, t, d.z, d.extra];
}
console.log(run(3000, 2000).join(' '));
console.log(run(3000, 100).join(' '));
console.log(run(3000, 5000).join(' '));

// Adds between reads of one object, the add to a fresh object of the
// same layout, then to the object itself.
function mixed(n) {
  const o = new V(1, 1);
  let s = 0;
  let junk = [];
  for (let i = 0; i < n; i++) {
    s += o.x;
    const f = new V(i, i);
    f.w = i;
    s += o.y + f.w;
    if (i === n >> 1) o.w = 7;
    s += o.w | 0;
    junk.push(f);
    if (junk.length > 300) junk = [];
  }
  return s;
}
console.log('mixed', mixed(4000), mixed(4000));
