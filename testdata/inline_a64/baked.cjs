'use strict';
// Property reads and writes compiled in with the layout their sites
// settled on while interpreted, and receiver-cache ways that prove that
// layout: receivers of another layout (the key at another slot) swapped
// in mid-loop, adds to an object a way holds between its reads (through
// another name too), inline, near-spill and far slots, frozen, sealed and
// non-extensible receivers, a property turned into an accessor, deleted
// or redefined mid-loop, dictionary-mode receivers, inlined methods on
// receivers of two layouts, collections moving objects during the loops,
// throws from an inlined body and their stacks.
class P {
  constructor(x, y) { this.x = x; this.y = y; }
  sum() { return this.x + this.y; }
  scaled(k) { return this.x * k + this.y; }
}
class Q {
  constructor(x, y) { this.pad = 0; this.y = y; this.x = x; }
  sum() { return this.x + this.y; }
  scaled(k) { return this.x * k - this.y; }
}

function reads(o, n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += o.x + o.y + o.x;
  return s;
}
const p = new P(1, 2);
console.log('warm', reads(p, 3000), reads(p, 3000));
console.log('other layout', reads(new Q(3, 4), 3000), reads({ y: 5, x: 6 }, 3000));
console.log('mixed', reads(p, 100), reads(new Q(1, 1), 100), reads(Object.create(p), 100));

function swapped(n) {
  const a = new P(1, 2);
  const b = new Q(10, 20);
  let o = a;
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 1500) o = b;
    if (i === 2000) o = { x: 100, y: 200 };
    if (i === 2500) o = a;
    s += o.x * 3 + o.y;
  }
  return s;
}
console.log('swapped', swapped(3000));

function addsBetween(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = new P(i, 1);
    const alias = o;
    s += o.x;
    alias.z = i & 3;
    s += o.x + o.y + o.z;
    if (i % 7 === 0) alias.w = 1;
    s += o.y + (o.w || 0);
  }
  return s;
}
console.log('adds between', addsBetween(4000));

function grown(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = { a: i, b: 1, c: 2, d: 3 };
    o.e = 4; o.f = 5; o.g = 6; o.h = 7; o.i = 8; o.j = 9; o.k = 10; o.l = 11;
    o.m = 12; o.n = 13; o.o = 14; o.p = 15;
    s += o.a + o.d + o.e + o.l + o.m + o.p;
    o.l = o.l + 1;
    o.p = o.p * 2;
    s += o.l + o.p;
  }
  return s;
}
console.log('grown', grown(3000));

function writes(o, n) {
  for (let i = 0; i < n; i++) { o.x = i; o.y = o.x + 1; }
  return [o.x, o.y];
}
console.log('writes', writes(new P(0, 0), 3000));
for (const make of [
  () => Object.freeze(new P(1, 2)),
  () => Object.seal(new P(1, 2)),
  () => Object.preventExtensions(new P(1, 2)),
]) {
  try { console.log('locked', writes(make(), 3000)); } catch (e) { console.log('locked threw', e.constructor.name); }
}

function mutated(n) {
  const o = new P(1, 2);
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 1000) Object.defineProperty(o, 'x', { get() { return 50; }, configurable: true });
    if (i === 1500) Object.defineProperty(o, 'x', { value: 7, writable: true, configurable: true, enumerable: true });
    if (i === 2000) delete o.y;
    if (i === 2500) o.y = 9;
    s += o.x + (o.y === undefined ? -1 : o.y);
  }
  return s;
}
console.log('mutated', mutated(3000));

function dictionary(n) {
  const o = new P(1, 2);
  for (let k = 0; k < 40; k++) o['k' + k] = k;
  for (let k = 0; k < 40; k += 2) delete o['k' + k];
  let s = 0;
  for (let i = 0; i < n; i++) s += o.x + o.k39 + o.y;
  return s;
}
console.log('dictionary', dictionary(3000));

function methods(n) {
  const ps = [new P(1, 2), new Q(3, 4), new P(5, 6), new Q(7, 8)];
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = ps[i & 3];
    s += o.sum() + o.scaled(i & 7);
  }
  return s;
}
console.log('methods', methods(4000));

function collected(n) {
  const keep = [];
  let s = 0;
  for (let i = 0; i < n; i++) {
    const o = new P(i, i + 1);
    if (keep.length > 2000) keep.length = 0;
    for (let k = 0; k < 4; k++) keep.push({ k, pad: [k] });
    s += o.sum() + o.x + keep[keep.length - 1].k;
  }
  return s;
}
console.log('collected', collected(5000));

class R { constructor(v) { this.v = v; } get() { return this.v.x; } }
function throwing(n) {
  const rs = [];
  for (let i = 0; i < 50; i++) rs.push(new R(new P(i, 0)));
  let s = 0;
  for (let i = 0; i < n; i++) {
    const r = rs[i % 50];
    if (i === n - 3) r.v = undefined;
    try {
      s += r.get();
    } catch (e) {
      console.log(e.constructor.name, e.message);
      console.log(e.stack.split('\n').slice(0, 3).map((l) => l.replace(/\(.*[\\/]/, '(')).join('\n'));
      r.v = new P(1, 1);
    }
  }
  return s;
}
console.log('throwing', throwing(3000));
