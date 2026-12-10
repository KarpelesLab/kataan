// Calls between realms from compiled code (ROADMAP §5.1, "Calls across
// realms"): a hot loop calling a context's function (and a context calling
// the main realm's) runs each call in the callee's realm — its globals, its
// intrinsics, its errors — and back in the caller's after, whether the call
// returns, throws or the callee calls back across; the main realm's closures
// made between such calls stay the main realm's, also when the context is
// the first to read their `prototype`.
const vm = require('node:vm');
const out = [];
const log = (...a) => out.push(a.map(String).join(' '));

const ctx = vm.createContext({ log, tag: 'ctx' });
globalThis.tag = 'main';
const lib = vm.runInContext(`({
  add(a, b) { return a + b; },
  where() { return tag; },
  arr(n) { return [n, n + 1]; },
  obj(n) { return { n }; },
  fail(n) { if (n < 0) throw new TypeError('neg ' + n); return n; },
  failRange() { [].length = -1; },
  protoOf(f) { return Object.getPrototypeOf(f.prototype); },
  fnProtoOf(f) { return Object.getPrototypeOf(f); },
  back(f, x) { return f(x) + 1; },
  deep(n) { return n === 0 ? new Error('deep').stack : this.deep(n - 1); },
  sum(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return s; },
})`, ctx);
const CTE = vm.runInContext('TypeError', ctx);
const CRE = vm.runInContext('RangeError', ctx);
const CAP = vm.runInContext('Array.prototype', ctx);
const COP = vm.runInContext('Object.prototype', ctx);
const CFP = vm.runInContext('Function.prototype', ctx);

// 1. Bare calls, as a value and as a method.
const add = lib.add;
let s = 0;
for (let i = 0; i < 30000; i++) s = add(s, 1);
for (let i = 0; i < 30000; i++) s = lib.add(s, 2);
log('calls', s);

// 2. The callee runs in its realm: its globals and intrinsics, made fresh
// every call; the caller's are back after.
let wh = '', arrsOk = 0, objsOk = 0, mainArr = 0;
for (let i = 0; i < 20000; i++) {
  wh = lib.where();
  const a = lib.arr(i);
  if (Object.getPrototypeOf(a) === CAP && !(a instanceof Array) && Array.isArray(a)) arrsOk++;
  if (Object.getPrototypeOf(lib.obj(i)) === COP) objsOk++;
  if ([i] instanceof Array && Object.getPrototypeOf({}) === Object.prototype) mainArr++;
}
log('realm', wh, tag, arrsOk, objsOk, mainArr);

// 3. Throws: the callee's realm's errors, caught by the caller in its own.
let te = 0, ce = 0, re = 0, after = 0;
for (let i = 0; i < 20000; i++) {
  try {
    lib.fail(i % 100 === 0 ? -i : i);
  } catch (e) {
    if (e instanceof CTE && !(e instanceof TypeError)) te++;
    if (e.message === 'neg -' + i || i === 0) ce++;
  }
  if (i % 1000 === 0) {
    try { lib.failRange(); } catch (e) { if (e instanceof CRE && !(e instanceof RangeError)) re++; }
  }
  try { null.x; } catch (e) { if (e instanceof TypeError) after++; }
}
log('throws', te, ce, re, after);

// 4. Main-realm closures made between calls into the context: the main
// realm's, also when the context reads their `prototype` first.
function mk(i) { return function () { return i; }; }
let own = 0, protoMain = 0, fpMain = 0, total = 0;
for (let i = 0; i < 20000; i++) {
  const f = mk(i);
  const g = (x) => x + i;
  total = add(total, f() + g(0));
  if (i % 50 === 0) {
    if (lib.protoOf(f) === Object.prototype) protoMain++;
    if (lib.fnProtoOf(f) === Function.prototype) fpMain++;
  }
  if (Object.getPrototypeOf(f) === Function.prototype && Object.getPrototypeOf(g) !== CFP) own++;
}
log('closures', total, own, protoMain, fpMain);

// 5. Calls back across: the context calling a main-realm function it was
// handed, from its own compiled loop and from a main loop's call.
const twice = (x) => { if (Object.getPrototypeOf([]) !== Array.prototype) throw 0; return x * 2; };
let bk = 0;
for (let i = 0; i < 20000; i++) bk += lib.back(twice, i);
const ctxLoop = vm.runInContext(`(function (f) {
  let t = 0;
  for (let i = 0; i < 20000; i++) t += f(i);
  return [t, Object.getPrototypeOf([]) === Array.prototype];
})`, ctx);
log('back', bk, ctxLoop(twice).join(' '));

// 6. A polymorphic site: main and context functions through one call.
const fns = [(x) => x + 1, lib.add, (x) => x * 3, lib.fail];
let poly = 0;
for (let i = 0; i < 40000; i++) poly += fns[i & 3](i & 255, 1);
log('poly', poly);

// 7. Stack traces across realms: the frames of both realms.
let st = '';
for (let i = 0; i < 2000; i++) st = lib.deep(3);
log('stack', st.split('\n').filter((l) => l.includes('at ')).length);
function mainCaller() { return lib.fail(-1); }
let trace = '';
for (let i = 0; i < 2000; i++) {
  try { mainCaller(); } catch (e) { trace = e.stack; }
}
log('trace', trace.split('\n').slice(0, 3).map((l) => l.trim().replace(/\(.*\)/, '').trim()).join(' | '));

// 8. Recursion through both realms hits the depth limit with a catchable
// RangeError of the realm that overflowed, leaving both realms whole.
const bounce = vm.runInContext('(function bounce(f, n) { return f(f, n + 1); })', ctx);
function pong(f, n) { return bounce(pong, n); }
let deepOk = false;
try { pong(pong, 0); } catch (e) { deepOk = e instanceof RangeError || e instanceof CRE; }
log('deep', deepOk, lib.where(), tag, lib.sum([1, 2, 3]));

// 9. A sloppy function's `this` inside a context, compiled and called hot:
// the context's global `this` when it is read (bare calls, `undefined` and
// `null` receivers), the receiver itself for an object, a wrapper for a
// primitive; one that never reads it runs the same.
const th = vm.runInContext(`(function () {
  function who(x) { return this === globalThis ? x : this && typeof this === 'object' ? x * 2 : -1; }
  function blind(a, b) { return a + b; }
  const o = { who };
  let s = 0, n = 0, w = 0;
  for (let i = 0; i < 20000; i++) {
    s += who(1) + who.call(undefined, 1) + who.call(null, 1) + o.who(1);
    n = blind(n, 1);
    if (typeof who.call(i, 1) === 'number' && Object(i) instanceof Number) w++;
  }
  return [s, n, w, Object.getPrototypeOf(who.call(7, 1) && (function () { return this; }).call(7)) === Number.prototype];
})()`, ctx);
log('this', th.join(' '));
console.log(out.join('\n'));
