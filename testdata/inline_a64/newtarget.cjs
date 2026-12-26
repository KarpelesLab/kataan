// `new` of small constructors, with `new.target` (`newtarget.cjs.expected`,
// recorded with `node newtarget.cjs`).
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
const N = 3000;
class V { constructor(x) { this.x = x; this.t = new.target === V ? 1 : 2; } }
class W extends V { constructor(x) { super(x); this.y = 1; } }
function F(x) { if (!new.target) return new F(x + 1); this.x = x; }
function R(x) { this.x = x; return { r: x }; }
function run() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    const v = new V(i);
    s += v.x + v.t;
    const w = new W(i);
    s += w.y + w.t;
    s += F(i).x + new F(i).x;
    s += new R(i).r;
  }
  return s;
}
console.log(run());

class Bad { constructor(i) { this.v = i === N - 1 ? null.z : i; } }
function ctorThrows() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    try {
      s += new Bad(i).v;
    } catch (e) {
      console.log(clean(e.stack));
    }
  }
  return s;
}
console.log(ctorThrows());

class Pt { constructor(x, y) { this.x = x; this.y = y; } }
function protos() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1500) Pt.prototype.k = 5;
    const p = new Pt(i, 1);
    s += p.x + p.y + (p.k || 0) + (p instanceof Pt ? 1 : 0);
  }
  return s;
}
console.log(protos());
