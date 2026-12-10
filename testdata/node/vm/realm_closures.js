// A context's closures made by compiled code (ROADMAP §5.1, "Realm-aware
// fast paths"): each carries its realm in its cell, so it reports the
// context's own `Function.prototype`, owes the context's `Object.prototype`
// for its `prototype`, throws the context's errors, and keeps its context
// alive (and its realm's number taken) while contexts come and go.
const vm = require('node:vm');
const out = [];
const log = (...a) => out.push(a.map(String).join(' '));

const ctx = vm.createContext({ log });
const made = vm.runInContext(`(function () {
  const fs = [];
  let s = 0;
  function mk(i) { return function (x) { return x + i; }; }
  for (let i = 0; i < 20000; i++) {
    const f = mk(i);
    const g = (y) => y * 2 + i;
    s += f(1) + g(1);
    if (i % 1000 === 0) fs.push(f, g);
  }
  log('ctx loop', s, fs.length, fs.every((f) => Object.getPrototypeOf(f) === Function.prototype),
    fs.every((f, k) => k % 2 === 1 || Object.getPrototypeOf(f.prototype) === Object.prototype),
    fs.every((f, k) => k % 2 === 0 || !('prototype' in f)));
  return fs;
})()`, ctx);
const CFP = vm.runInContext('Function.prototype', ctx);
const COP = vm.runInContext('Object.prototype', ctx);
const CTE = vm.runInContext('TypeError', ctx);
log('from main', made.every((f) => Object.getPrototypeOf(f) === CFP),
  made.every((f) => Object.getPrototypeOf(f) !== Function.prototype),
  Object.getPrototypeOf(made[0].prototype) === COP, made[4](10), made[5](10));
// A context's closure throws its own realm's errors.
const thrower = vm.runInContext(`(function () {
  let t;
  for (let i = 0; i < 5000; i++) t = function () { return null.x; };
  return t;
})()`, ctx);
try { thrower(); } catch (e) { log('ctx error', e instanceof CTE, e instanceof TypeError); }

// Contexts made and dropped in a loop, a closure of every tenth kept: each
// still names its own realm (its own `Function.prototype`, arrays of its
// own `Array.prototype`) after collections freed the others.
const kept = [];
for (let n = 0; n < 300; n++) {
  const c = vm.createContext({});
  const pair = vm.runInContext(`(function () {
    let f, g;
    for (let i = 0; i < 300; i++) { f = () => [i]; g = function () { return [i, i]; }; }
    return [f, g];
  })()`, c);
  if (n % 10 === 0) kept.push(pair);
  // Garbage for the collector.
  const junk = [];
  for (let i = 0; i < 2000; i++) junk.push({ i, a: [i] });
}
let ok = 0;
const protos = new Set();
for (const [f, g] of kept) {
  const a = f(), b = g();
  if (Object.getPrototypeOf(f) === Object.getPrototypeOf(g)
    && Object.getPrototypeOf(a) === Object.getPrototypeOf(b)
    && Object.getPrototypeOf(a) !== Array.prototype
    && !(a instanceof Array) && Array.isArray(a)
    && a[0] === 299 && b.length === 2) ok++;
  protos.add(Object.getPrototypeOf(f));
}
log('kept', kept.length, ok, protos.size);

// Main-realm closures while contexts exist stay the main realm's.
function mainMk(i) { return () => i; }
let ms = 0, mainOwn = true;
for (let i = 0; i < 20000; i++) {
  const f = mainMk(i);
  ms += f();
  if (Object.getPrototypeOf(f) !== Function.prototype) mainOwn = false;
}
log('main', ms, mainOwn);
console.log(out.join('\n'));
