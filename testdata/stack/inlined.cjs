// Frames of calls a hot caller's compiled body inlined name their function
// and receiver as when they run on their own (`inlined.cjs.expected`,
// recorded with `node inlined.cjs`): a method (`at P.b`), one inherited by
// a subclass's instance (`at Q.b`), an object literal's (`at Object.m`), a
// getter (`at get g`), a constructor (`at new V`) and a method an inlined
// method inlined.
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
  b(i) { if (i === N - 1) return new Error('method'); return null; }
  t(i) { if (i === N - 1) null.x; return null; }
  get g() { return this.n === N - 1 ? new Error('getter') : null; }
  outer(i) { return this.b(i); }
}
class Q extends P {}
const p = new P();
const q = new Q();
const o = { m(i) { if (i === N - 1) return new Error('literal'); return null; } };
class V { constructor(i) { this.e = i === N - 1 ? new Error('ctor') : null; } }

function viaMethod(i) { const r = p.b(i); return r; }
hot(viaMethod);
function viaSub(i) { const r = q.b(i); return r; }
hot(viaSub);
function viaLiteral(i) { const r = o.m(i); return r; }
hot(viaLiteral);
function viaThrow(i) { const r = p.t(i); return r; }
hot(viaThrow);
function viaGetter(i) { p.n = i; const r = p.g; return r; }
hot(viaGetter);
function viaNew(i) { const r = new V(i).e; return r; }
hot(viaNew);
function viaNested(i) { const r = p.outer(i); return r; }
hot(viaNested);
