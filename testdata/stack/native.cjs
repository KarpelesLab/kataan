// Frames of methods a hot caller's compiled body calls without inlining
// them (each too large to inline, or holding a loop): the method still
// names its receiver's type and its name (`at P.far`), entered directly
// or from another method, and a constructor `at new W`
// (`native.cjs.expected`, recorded with `node native.cjs`).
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
  outer(i) {
    let s = 0;
    for (let k = 0; k < 2; k++) s += k;
    const r = this.far(i + s - 1);
    return r;
  }
}
class Q extends P {}
const p = new P();
const q = new Q();
const o = {
  lit(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k;
    return i === N - 1 ? new Error('literal ' + s) : null;
  },
};
class W {
  constructor(i) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k;
    this.e = i === N - 1 ? new Error('ctor ' + s) : null;
  }
}

function direct(i) { const r = p.far(i); return r; }
hot(direct);
function sub(i) { const r = q.far(i); return r; }
hot(sub);
function thrown(i) { const r = p.thrower(i); return r; }
hot(thrown);
function nested(i) { const r = p.outer(i); return r; }
hot(nested);
function literal(i) { const r = o.lit(i); return r; }
hot(literal);
function ctor(i) { const r = new W(i).e; return r; }
hot(ctor);

// The error made in a callee of the natively entered method: the method is
// a frame between (`at R.via`), also when called from a method its caller
// inlined (`at R.mid`).
function leaf(i) {
  let s = 0;
  for (let k = 0; k < 2; k++) s += k;
  return i === N - 1 ? new Error('leaf ' + s) : null;
}
class R {
  via(i) { let s = 0; for (let k = 0; k < 2; k++) s += k; return leaf(i + s - 1); }
  short(i) { return leaf(i); }
  mid(i) { let s = 0; for (let k = 0; k < 2; k++) s += k; return this.via(i + s - 1); }
}
const r = new R();
const lit = { m(i) { return leaf(i); } };
function viaMethod(i) { return r.via(i); }
hot(viaMethod);
function viaShort(i) { return r.short(i); }
hot(viaShort);
function viaMid(i) { return r.mid(i); }
hot(viaMid);
function viaLiteral(i) { return lit.m(i); }
hot(viaLiteral);
