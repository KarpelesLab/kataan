// Code running inside a context, calls across realms, and the realm of a
// context's built-ins: what the fast paths for each realm must keep.
const vm = require('node:vm');

const ctx = vm.createContext({});
const run = (src) => vm.runInContext(src, ctx);
const C = run('({ Array, Object, Function, TypeError, String, Map })');

// A context's built-ins belong to it, those reached through a prototype
// (`%TypedArray%`) included: what they throw is its realm's.
const TA = run('Object.getPrototypeOf(Int8Array)');
try { TA(); } catch (e) { console.log('%TypedArray%()', e instanceof C.TypeError, e instanceof TypeError); }
try { TA.from.call({}, []); } catch (e) { console.log('%TypedArray%.from', e instanceof C.TypeError, e instanceof TypeError); }

// Hot code inside the context makes the context's objects.
console.log(run(`
  function add(a, b) { return a + b; }
  let s = 0;
  for (let i = 0; i < 20000; i++) s = add(s, i);
  const arr = [];
  for (let i = 0; i < 2000; i++) { arr.push(i); if (arr.length > 50) arr.pop(); }
  const mapped = arr.map((x) => x * 2).filter((x) => x % 3);
  const keys = Object.keys({ a: 1, b: 2 });
  const sl = arr.slice(1, 3);
  const m = new Map(); for (let i = 0; i < 300; i++) m.set(i % 7, (m.get(i % 7) || 0) + 1);
  class P { constructor(x) { this.x = x; } }
  let p; for (let i = 0; i < 1000; i++) p = new P(i);
  let str = ''; for (let i = 0; i < 300; i++) str += 'ab'.toUpperCase().slice(0, 1) + String(i % 3);
  [s, mapped.length, Object.getPrototypeOf(mapped) === Array.prototype,
   Object.getPrototypeOf(keys) === Array.prototype, Object.getPrototypeOf(sl) === Array.prototype,
   m.get(3), p instanceof P, p.x, str.length, 'x'.charCodeAt(0), [1, 2].indexOf(2)].join(',')
`));
const fromCtx = run('[[1, 2].map((x) => x), Object.keys({ k: 1 }), [3, 4].slice(1), new Map()]');
console.log(fromCtx.map((v) => v instanceof C.Array || v instanceof C.Map), fromCtx.map((v) => v instanceof Array || v instanceof Map));

// Main code calling a context's function in a hot loop, with property reads
// between the calls; each realm sees its own `String.prototype`.
String.prototype.tag = function () { return 'main'; };
run('String.prototype.tag = function () { return "ctx"; }');
const ctxTag = run('(function (s) { return s.tag() + ":" + s.length; })');
const mainTag = (s) => s.tag() + ':' + s.length;
let out = '';
for (let i = 0; i < 3000; i++) {
  const a = ctxTag('abc');
  const b = mainTag('abcd');
  if (i % 1000 === 0) out += a + '/' + b + ' ';
}
console.log(out.trim());

// A prototype changed between the calls is seen by both realms at once.
class Q { get v() { return 1; } }
const q = new Q();
const readV = run('(function (o) { return o.v; })');
let seen = '';
for (let i = 0; i < 3000; i++) {
  if (i === 1500) Object.defineProperty(Q.prototype, 'v', { get() { return 2; } });
  const x = readV(q) + q.v;
  if (i % 500 === 0 || i === 1499 || i === 1500) seen += x + ' ';
}
console.log(seen.trim());

// A context's function changing a main object's prototype mid-loop.
const bump = run('(function (proto, i) { if (i === 700) proto.w = 5; return 1; })');
const o = {};
let w = '';
for (let i = 0; i < 1500; i++) {
  bump(Object.prototype, i);
  if (i === 699 || i === 700 || i === 1499) w += String(o.w) + ' ';
}
delete Object.prototype.w;
console.log(w.trim());

// Closures made inside the context, called from main.
const makeCounter = run('(function () { let n = 0; return function () { return ++n; }; })');
const counter = makeCounter();
let last = 0;
for (let i = 0; i < 2000; i++) last = counter();
console.log(last, Object.getPrototypeOf(counter) === C.Function.prototype);
