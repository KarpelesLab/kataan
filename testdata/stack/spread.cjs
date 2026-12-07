// Spreads in hot code — compiled, optimized — place their frames as when
// interpreted (`spread.cjs.expected`, recorded with `node spread.cjs`): a
// spread call's callee, an iterator's `next` a spread runs, a value that is
// not iterable, in array literals and arguments.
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
function callee(a, b, c) { if (a === N - 1) return new Error('callee'); return a + b + c; }
function thrower(a) { if (a === N - 1) throw new RangeError('thrower'); return a; }
function iter(i) {
  let k = 0;
  return {
    [Symbol.iterator]() { return this; },
    next() {
      if (i === N - 1 && k === 1) throw new TypeError('next');
      return k++ < 2 ? { value: k, done: false } : { value: undefined, done: true };
    },
  };
}
function spreadCall(i) { const args = [i, 1, 2]; const r = callee(...args); return r instanceof Error ? r : null; }
hot(spreadCall);
function spreadThrow(i) { const args = [i]; const x = 1 + thrower(...args); return x && null; }
hot(spreadThrow);
function spreadIter(i) { const a = [0, ...iter(i), 3]; return a.length && null; }
hot(spreadIter);
function spreadArgsIter(i) { const n = Math.max(0, ...iter(i)); return n && null; }
hot(spreadArgsIter);
function notIterable(i) { const v = i === N - 1 ? 7 : [i]; const a = [...v]; return a.length && null; }
hot(notIterable);
function mixed(i) {
  let s = 0;
  for (let k = 0; k < 3; k++) s += k;
  const r = callee(i, ...[s, 1]);
  return r instanceof Error ? r : null;
}
hot(mixed);
const o = {
  m(a, b) { if (a === N - 1) return new Error('method'); return a + b; },
  big(a, b) {
    let s = 0;
    for (let k = 0; k < 3; k++) s += k;
    if (a === N - 1) return new Error('big ' + s);
    return a + b;
  },
};
function spreadMethod(i) { const r = o.m(...[i, 1]); return r instanceof Error ? r : null; }
hot(spreadMethod);
function spreadBig(i) { const r = o.big(...[i, 1]); return r instanceof Error ? r : null; }
hot(spreadBig);
class C { constructor(a) { this.e = a === N - 1 ? new Error('ctor') : null; } }
function spreadNew(i) { return new C(...[i]).e; }
hot(spreadNew);
class D extends C { constructor(...a) { super(...a); } }
function spreadSuper(i) { return new D(i).e; }
hot(spreadSuper);
function tail(i) { 'use strict'; return callee(...[i, 1, 2]); }
function spreadTail(i) { const r = tail(i); return r instanceof Error ? r : null; }
hot(spreadTail);

// The error made below a callee a spread call entered (natively, when
// compiled): the callee is a frame between, a method naming its receiver.
function leaf(i) {
  let s = 0;
  for (let k = 0; k < 2; k++) s += k;
  return i === N - 1 ? new Error('leaf ' + s) : null;
}
function mid(a, b) { let s = 0; for (let k = 0; k < 2; k++) s += k; return leaf(a + s - 1 + b); }
const host = { m(a, b) { let s = 0; for (let k = 0; k < 2; k++) s += k; return leaf(a + s - 1 + b); } };
function viaSpread(i) { const args = [i, 0]; return mid(...args); }
hot(viaSpread);
function viaSpreadMethod(i) { return host.m(...[i, 0]); }
hot(viaSpreadMethod);
function viaSpreadTail(i) { const x = [0]; return mid(i, ...x); }
hot(viaSpreadTail);
function rest(...args) { let s = 0; for (let k = 0; k < 2; k++) s += k; return mid(...args); }
function viaRest(i) { return rest(i, 0); }
hot(viaRest);
