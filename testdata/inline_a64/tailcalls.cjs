// Proper tail calls a compiled strict body makes (`tailcalls.cjs.expected`,
// recorded with `node tailcalls.cjs`; the recursion stays shallow enough
// for Node, which has no proper tail calls: `ptc.cjs` goes deep): a
// self-recursive `return f(n - 1)`, mutual recursion, tail calls with more
// and fewer arguments than parameters, of a closure, a method (a tail call
// guard), with spread arguments, of a built-in, of a static function and
// through a value redefined mid-loop, and tail calls that throw — the
// error's stack as Node prints it, up to the module frame.
'use strict';
const N = 3000;

function count(n, acc) { if (n === 0) return acc; return count(n - 1, acc + 1); }
function loopCount() {
  let s = 0;
  for (let i = 0; i < N; i++) s += count(i % 50, 0);
  return s;
}
console.log('count', loopCount());

function isEven(n) { return n === 0 ? true : isOdd(n - 1); }
function isOdd(n) { return n === 0 ? false : isEven(n - 1); }
function mutual() {
  let e = 0;
  for (let i = 0; i < N; i++) if (isEven(i % 101)) e++;
  return e;
}
console.log('mutual', mutual());

// More and fewer arguments than the callee's parameters.
function three(a, b, c) { return [a, b, c].map(String).join('/'); }
function fewer(x) { return three(x); }
function more(x) { return three(x, x + 1, x + 2, x + 3, x + 4); }
function useArgs() { return arguments.length + ':' + Array.prototype.join.call(arguments, ','); }
function viaArgs(x) { return useArgs(x, 'y'); }
function rest(...r) { return r.length; }
function toRest(a, b) { return rest(a, b, a, b); }
function argc() {
  let t = '';
  for (let i = 0; i < N; i++) {
    const r = fewer(i) + '|' + more(i) + '|' + viaArgs(i) + '|' + toRest(i, 1);
    if (i % 1000 === 7) t += r + ';';
  }
  return t;
}
console.log('argc', argc());

// A closure's tail call, a method's (a guard), spread arguments, a
// built-in callee and a static function.
function makeAdder(k) { return function add(x, n) { return n === 0 ? x : add(x + k, n - 1); }; }
const add3 = makeAdder(3);
const obj = {
  base: 10,
  sum(n, acc) { return n === 0 ? acc + this.base : this.sum(n - 1, acc + n); },
};
function spreadTo(arr) { return Math.max(...arr); }
function spreadSelf(n, ...xs) { return n === 0 ? xs.length : spreadSelf(n - 1, ...xs, n); }
function builtin(x) { return Math.abs(x); }
function kinds() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    s += add3(i, 5) + obj.sum(i % 20, 0) + spreadTo([i, 2, 9]) + spreadSelf(i % 7) + builtin(-i);
  }
  return s;
}
console.log('kinds', kinds());

// The callee value changes mid-loop.
let target = function (x) { return x + 1; };
function via(x) { return target(x); }
function redefine() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1500) target = function (x) { return x * 2; };
    if (i === 2500) target = (x) => -x;
    s += via(i);
  }
  return s;
}
console.log('redefine', redefine());

// Tail calls that throw: the stack as far as the module frame.
function frames(e) {
  const out = [];
  for (const l of String(e.stack).split('\n').slice(1)) {
    const m = /at (\S+)/.exec(l);
    if (!m) continue;
    out.push(m[1]);
    if (m[1] === 'Object.<anonymous>') break;
  }
  return out.join(' < ');
}
function thrower(n) { if (n === 0) throw new Error('deep'); return thrower(n - 1); }
function mid(n) { return thrower(n); }
function outer(n) { const r = mid(n); return r; }
function viaMethod(n) { return obj.fail(n); }
obj.fail = function fail(n) { if (n === 0) null.x; return this.fail(n - 1); };
function throws() {
  let t = '';
  for (let i = 0; i < N; i++) {
    try { outer(i % 4); } catch (e) { if (i % 1000 === 3) t += e.message + ' @ ' + frames(e) + ';'; }
    try { viaMethod(i % 3); } catch (e) { if (i % 1000 === 5) t += e.constructor.name + ' @ ' + frames(e) + ';'; }
  }
  return t;
}
console.log('throws', throws());
