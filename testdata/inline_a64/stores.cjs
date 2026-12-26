'use strict';
// Writes of values of every kind through property sites compiled in with
// the layout they settled on while interpreted (`a64_generic`'s `Baked`),
// on receivers a receiver-cache way holds and on walked ones: Numbers
// first, then strings, objects, `undefined`, booleans and `null` into the
// same Number-only fields; another object's read between the way's fill
// and its hit (a polymorphic read through its cache); inline, near-spill
// and far slots; objects kept old across collections while young values
// go into them; and the values read back.
class P { constructor(a, b) { this.a = a; this.b = b; } }
class Q1 { constructor() { this.k = 1; } }
class Q2 { constructor() { this.z = 0; this.k = 2; } }
class Q3 { constructor() { this.y = 0; this.z = 0; this.k = 3; } }

function f(o, q, v) {
  const s = o.a;
  const t = q.k;
  o.b = v;
  return s + t;
}
const qs = [new Q1(), new Q2(), new Q3()];
const ps = [];
for (let i = 0; i < 64; i++) ps.push(new P(i, i));
let acc = 0;
for (let i = 0; i < 3000; i++) acc += f(ps[i & 63], qs[i % 3], i);
for (let r = 0; r < 3; r++) {
  for (let i = 0; i < 3000; i++) acc += f(ps[i & 63], qs[r], 'v' + (i & 7));
}
for (let i = 0; i < 3000; i++) acc += f(ps[i & 63], qs[i % 3], i & 1 ? 'w' : i);
const kinds = (xs) => xs.map((p) => typeof p.b).join('');
console.log('way hit', acc, kinds(ps.slice(0, 8)), ps[5].b, ps[6].b);

// The same write with no read of the receiver before it (a walk), values
// of every kind.
function g(o, q, v) {
  const t = q.k;
  o.b = v;
  return t;
}
const vals = ['s', { n: 1 }, undefined, true, null, 2.5, [1, 2], -0];
const ws = [];
for (let i = 0; i < 32; i++) ws.push(new P(i, i));
let gs = 0;
for (let i = 0; i < 3000; i++) gs += g(ws[i & 31], qs[i % 3], i);
for (let i = 0; i < 6000; i++) gs += g(ws[i & 31], qs[(i >> 4) % 3], vals[i & 7]);
console.log('walked', gs, ws.slice(0, 8).map((p) => String(p.b)).join(','));

// Wider objects: the written field in the near spill and past it.
class W {
  constructor(i) {
    this.f0 = i; this.f1 = i; this.f2 = i; this.f3 = i; this.f4 = i;
    this.f5 = i; this.f6 = i; this.f7 = i; this.f8 = i; this.f9 = i;
    this.f10 = i; this.f11 = i; this.f12 = i; this.f13 = i; this.f14 = i;
    this.f15 = i; this.f16 = i; this.f17 = i; this.f18 = i; this.f19 = i;
  }
}
function h(o, q, v) {
  const s = o.f0;
  const t = q.k;
  o.f5 = v;
  o.f19 = v;
  return s + t + o.f1;
}
const wide = [];
for (let i = 0; i < 16; i++) wide.push(new W(i));
let hs = 0;
for (let i = 0; i < 3000; i++) hs += h(wide[i & 15], qs[i % 3], i);
for (let i = 0; i < 6000; i++) hs += h(wide[i & 15], qs[(i >> 5) % 3], i & 3 ? 'x' + (i & 3) : { i });
console.log('wide', hs, wide.slice(0, 4).map((w) => [typeof w.f5, typeof w.f19, w.f1].join('/')).join(' '));

// Old objects taking young values, with collections between (their slots
// must keep the objects alive and reachable).
const old = [];
for (let i = 0; i < 16; i++) old.push(new P(i, i));
for (let i = 0; i < 3000; i++) f(old[i & 15], qs[i % 3], i);
let junk = [];
for (let r = 0; r < 20; r++) {
  for (let i = 0; i < 2000; i++) junk.push({ r, i });
  junk = [];
  for (let i = 0; i < 16; i++) f(old[i], qs[(r + i) % 3], { r, i, tag: 'young' + r });
}
let ok = 0;
for (let i = 0; i < 16; i++) if (old[i].b.r === 19 && old[i].b.i === i && old[i].b.tag === 'young19') ok++;
console.log('old', ok);
