// Calls inlined two and three levels deep (`nested.cjs.expected`,
// recorded with `node nested.cjs`): a method returning a `new` of its
// class, a getter calling a method, a router calling a method calling
// another (whose throw names all three frames), a nested callee redefined
// mid-loop, and two inlined copies of one method calling the same callee.
// (Sloppy code: a strict function's `return f()` is a proper tail call,
// which keeps the aarch64 baseline body from compiling it.)
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
const N = 3000;
class Vec {
  constructor(x, y) { this.x = x; this.y = y; }
  add(o) { return new Vec(this.x + o.x, this.y + o.y); }
  get len2() { return this.dot(this); }
  dot(o) { return this.x * o.x + this.y * o.y; }
}
function vecs() {
  let v = new Vec(0, 0);
  const d = new Vec(1, 2);
  let t = 0;
  for (let i = 0; i < N; i++) {
    v = v.add(d);
    t += v.len2 % 7;
  }
  return [v.x, v.y, t].join(' ');
}
console.log(vecs());

class T {
  constructor(id) { this.id = id; this.c = 0; }
  give(p) { this.c += p; return this.check(p); }
  check(p) { if (p === N - 1) null.boom; return p & 1; }
}
class Sched {
  constructor() { this.n = 0; this.ts = [new T(0), new T(1)]; }
  route(p, to) { this.n++; return this.ts[to].give(p); }
}
const s = new Sched();
function run() {
  let r = 0;
  for (let i = 0; i < N; i++) {
    try {
      r += s.route(i, i & 1);
    } catch (e) {
      console.log(clean(e.stack));
    }
  }
  return [r, s.n, s.ts[0].c, s.ts[1].c].join(' ');
}
console.log(run());

let helper = (x) => x + 1;
function mid(x) { return helper(x) * 2; }
function outer() {
  let t = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1500) helper = (x) => x - 1;
    t += mid(i);
  }
  return t;
}
console.log(outer());

function far(i) { return i === N - 1 ? new Error('far').stack : null; }
class M { mid(i) { return far(i); } }
const m = new M();
const m2 = new M();
function two() {
  let last;
  for (let i = 0; i < N; i++) {
    const a = m.mid(i - 5);
    const b = m2.mid(i);
    if (a || b) last = a || b;
  }
  console.log(clean(last));
}
two();
