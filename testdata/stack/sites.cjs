// Natively entered methods whose compiled caller reaches them from more
// than one call site, or whose callers' bodies differ in window size: the
// frame still names the receiver the call was made on, and the caller the
// site it was made from (`sites.cjs.expected`, recorded with
// `node sites.cjs`). The capture reads them off the register stack
// (`jit_tier::native_path`).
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
function hot(f) {
  let last;
  for (let i = 0; i < N; i++) {
    try {
      const e = f(i);
      if (e) last = e;
    } catch (e) {
      last = e;
    }
  }
  console.log(clean(last.stack));
}
class P {
  far(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k * i;
    if (i === N - 1) return new Error('far ' + s);
    return null;
  }
  thrower(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k;
    if (i === N - 1) null.x;
    return s;
  }
  a(i) { let s = 0; for (let k = 0; k < 2; k++) s += k; return this.b(i + s - 1) || this.b(i - 7); }
  b(i) { let s = 0; for (let k = 0; k < 2; k++) s += k; return this.c(i + s - 1) || this.c(i - 9); }
  c(i) { let s = 0; for (let k = 0; k < 2; k++) s += k; return this.far(i + s - 1) || this.far(i - 11); }
}
class Q extends P {}
class R {
  far(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k * i;
    if (i === N - 1) return new Error('rfar ' + s);
    return null;
  }
}
class W {
  constructor(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k;
    this.e = i === N - 1 ? new Error('ctor ' + s) : null;
  }
}
const p = new P();
const p2 = new P();
const q = new Q();
const r = new R();

// One method from two sites of one caller (the second or the first erring).
function two(i) {
  const a = p.far(i - 1);
  const b = p2.far(i);
  return a || b;
}
hot(two);
function twoB(i) {
  const a = p.far(i);
  const b = p2.far(i - 1);
  return a || b;
}
hot(twoB);
// Sites naming two different methods.
function mixed(i) {
  const a = (i & 1) ? p.far(i) : r.far(i);
  return a;
}
hot(mixed);
// One method entered from callers of different window sizes.
function big(i) {
  let a1 = i, a2 = i + 1, a3 = i + 2, a4 = i + 3, a5 = i + 4, a6 = a1 + a2 + a3 + a4 + a5;
  const e = p.far(i);
  return e || (a6 < 0 ? 1 : null);
}
function small(i) { const e = p.far(i); return e; }
function both(i) { return (i & 1) ? big(i) : small(i); }
hot(both);
// A method calling a method, entered from two sites.
class M {
  mid(i) {
    let s = 0;
    for (let k = 0; k < 2; k++) s += k;
    return p.far(i + s - 1);
  }
}
const m = new M();
const m2 = new M();
function midTwo(i) {
  const a = m.mid(i - 5);
  const b = m2.mid(i);
  return a || b;
}
hot(midTwo);
// Constructs from two sites.
function ctor2(i) { const a = new W(i - 1).e; const b = new W(i).e; return a || b; }
hot(ctor2);
// Receivers of two classes at one site.
function poly(i) { const o = (i & 1) ? p : q; return o.far(i); }
hot(poly);
// A chain three methods deep, each entered from two sites.
function deep(i) { return p.a(i + 2); }
hot(deep);
// A throw from the second of two sites.
function thr2(i) { p.thrower(i - 1); return p.thrower(i); }
hot(thr2);
// Through `.call` with two receivers.
function viaCall(i) { const f = p.far; return f.call(p, i - 1) || f.call(q, i); }
hot(viaCall);
