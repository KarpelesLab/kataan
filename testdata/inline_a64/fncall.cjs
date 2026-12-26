// Reads of a built-in function's own data properties (`Object.prototype`,
// `Number.MAX_SAFE_INTEGER`; the site's `NativeOwn` memo) and
// `f.call(thisArg, …)` calls of VM functions (the site's `FnCallMemo`),
// which compiled code makes with no helper: in `for-in` loops, two
// receivers at one site, a property added, changed and deleted on a
// built-in mid-loop, `call` redefined on `Function.prototype` and owned by
// a function, sloppy and strict `this`, arrows, bound functions, class
// constructors and more or fewer arguments than parameters.
function hasOwnLoop(n) {
  const o = { a: 1, b: 2, c: 3, d: 4 };
  const p = Object.create(o);
  p.e = 5;
  let s = 0;
  for (let i = 0; i < n; i++) {
    for (const k in o) if (Object.prototype.hasOwnProperty.call(o, k)) s += o[k];
    for (const k in p) if (Object.prototype.hasOwnProperty.call(p, k)) s += p[k] * 10;
  }
  return s;
}
console.log('hasOwn', hasOwnLoop(2000));

function natives(n) {
  let s = 0;
  const ctors = [Array, Object, Number, String];
  for (let i = 0; i < n; i++) {
    if (Number.MAX_SAFE_INTEGER > i) s += 1;
    s += Number.EPSILON > 0 ? 1 : 0;
    s += typeof Symbol.iterator === 'symbol' ? 1 : 0;
    s += ctors[i & 3].prototype === Array.prototype ? 2 : 0;
    s += Math.max.length + Math.PI;
    if (i === 500) Array.extra = 7;
    if (i === 1000) Array.extra = 'x';
    if (i === 1500) delete Array.extra;
    s += Array.extra === undefined ? 0 : typeof Array.extra === 'number' ? Array.extra : 100;
  }
  return Math.round(s);
}
console.log('natives', natives(2000));

function add(a, b) { 'use strict'; return this.k + a + (b === undefined ? 0 : b); }
function sloppyThis() { return typeof this; }
function strictThis() { 'use strict'; return typeof this; }
const arrow = (a) => (this === undefined ? 'u' : typeof this) + a;
class K { constructor() { this.v = 1; } }
function calls(n) {
  const o = { k: 1 };
  const bound = add.bind({ k: 100 });
  let s = 0, kinds = [];
  for (let i = 0; i < n; i++) {
    s += add.call(o, i, 1) + add.call(o, i) + add.call({ k: 2 }, 1, 2, 3);
    s += bound.call(o, 1, 1);
    if (i === n - 1) {
      kinds.push(sloppyThis.call(5), sloppyThis.call(undefined), strictThis.call(5), strictThis.call(undefined), arrow.call(o, 1));
    }
    try { K.call(o); } catch (e) { if (i === n - 1) kinds.push(e.constructor.name); }
  }
  return [s, kinds.join(',')];
}
console.log('calls', calls(2000));

function Base(x) { this.x = x; }
Base.prototype.get = function (d) { return this.x + d; };
function Sub(x) { Base.call(this, x); this.y = x * 2; }
Sub.prototype = Object.create(Base.prototype);
Sub.prototype.get = function (d) { return Base.prototype.get.call(this, d) * 2 + this.y; };
function inherit(n) {
  let s = 0;
  for (let i = 0; i < n; i++) { const o = new Sub(i & 7); s += o.get(i); }
  return s;
}
console.log('inherit', inherit(3000));

function redefined(n) {
  const f = function (a) { return a + 1; };
  const saved = Function.prototype.call;
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 700) Function.prototype.call = function (t, a) { return -a; };
    if (i === 900) Function.prototype.call = saved;
    if (i === 1200) f.call = function (t, a) { return 1000; };
    if (i === 1400) delete f.call;
    s += f.call(null, i);
  }
  return s;
}
console.log('redefined', redefined(2000));

function throwing(n) {
  function t(x) { 'use strict'; if (x % 100 === 99) throw new RangeError('at ' + x); return x; }
  let s = 0, msgs = [];
  for (let i = 0; i < n; i++) {
    try { s += t.call(null, i); } catch (e) { s -= 1; if (msgs.length < 2) msgs.push(e.message + ' ' + (e.stack.split('\n')[1].includes('at t') ? 't' : '?')); }
  }
  return [s, msgs.join('; ')];
}
console.log('throwing', throwing(1000));
