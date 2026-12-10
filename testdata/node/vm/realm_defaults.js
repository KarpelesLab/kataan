// A context's own default prototypes: the arrays, closures, built-ins and
// `Map`/`Set`s it makes carry its own `%Array.prototype%`,
// `%Function.prototype%`, `%Map.prototype%`… (seen from both realms), its
// code sees a change to them while its loops run compiled, main code using
// its objects goes through its prototypes, and its objects outlive it.
const vm = require('node:vm');

const ctx = vm.createContext({});
const r = vm.runInContext(`
  var out = {};
  function mk(i) { return [i, i + 1]; }
  var arrs = []; for (var i = 0; i < 2000; i++) arrs.push(mk(i));
  var m = new Map(); for (var i = 0; i < 2000; i++) m.set(i % 7, (m.get(i % 7) || 0) + 1);
  var s = new Set(); for (var i = 0; i < 2000; i++) s.add(i % 5);
  var fns = []; for (var i = 0; i < 2000; i++) fns.push(function (x) { return x + i; });
  out.arr = arrs[5]; out.m = m; out.s = s; out.f = fns[3];
  out.protos = [
    Object.getPrototypeOf(arrs[1999]) === Array.prototype,
    Object.getPrototypeOf(m) === Map.prototype,
    Object.getPrototypeOf(s) === Set.prototype,
    Object.getPrototypeOf(fns[1999]) === Function.prototype,
    Object.getPrototypeOf(Array) === Function.prototype,
    arrs[3] instanceof Array && m instanceof Map && fns[0] instanceof Function,
  ];
  var log = 0;
  var oldPush = Array.prototype.push;
  Array.prototype.push = function (x) { log++; return oldPush.call(this, x); };
  var a = []; for (var i = 0; i < 1000; i++) a.push(i);
  out.pushLog = log;
  Array.prototype.push = oldPush;
  var mg = Map.prototype.get; var cnt = 0;
  Map.prototype.get = function (k) { cnt++; return mg.call(this, k); };
  for (var i = 0; i < 1000; i++) m.get(1);
  Map.prototype.get = mg;
  out.getLog = cnt;
  out.sizes = [m.size, s.size, m.get(3), arrs.length, a.length];
  out;
`, ctx);
console.log('in the context:', r.protos.join(' '), r.pushLog, r.getLog, r.sizes.join(' '));

const own = (expr) => vm.runInContext(expr, ctx);
console.log('seen from main:', [
  r.arr instanceof Array,
  Array.isArray(r.arr),
  Object.getPrototypeOf(r.arr) === Array.prototype,
  Object.getPrototypeOf(r.arr) === own('Array.prototype'),
  Object.getPrototypeOf(r.m) === Map.prototype,
  Object.getPrototypeOf(r.m) === own('Map.prototype'),
  Object.getPrototypeOf(r.s) === own('Set.prototype'),
  Object.getPrototypeOf(r.f) === Function.prototype,
  Object.getPrototypeOf(r.f) === own('Function.prototype'),
  Object.getPrototypeOf(own('Array')) === Function.prototype,
  Object.getPrototypeOf(own('Array')) === own('Function.prototype'),
  Object.getPrototypeOf(own('[].push')) === own('Function.prototype'),
].join(' '));

// Main code pushing onto a context's array goes through the context's push.
own('Array.prototype.push = function (x) { this.pushed = (this.pushed || 0) + 1; this[this.length] = x; return this.length; }');
const ca = r.arr;
for (let i = 0; i < 1000; i++) ca.push(i);
const ma = [];
for (let i = 0; i < 1000; i++) ma.push(i);
console.log('main pushes:', ca.pushed, ca.length, ma.pushed, ma.length);

// Main's in-place mutators on a context's array keep its prototype.
const sa = own('[1, 2, 3, 4, 5]');
Array.prototype.splice.call(sa, 0, 2);
Array.prototype.unshift.call(sa, 0);
const sb = sa.splice(0, 1);
console.log('spliced:', sa.length, Object.getPrototypeOf(sa) === own('Array.prototype'),
  sb.constructor === own('Array'), sa.constructor === own('Array'));

// A context's objects outlive it, while many more contexts come and go.
const keep = [];
for (let k = 0; k < 300; k++) {
  const c = vm.createContext({});
  keep.push(vm.runInContext('var a = [1, 2, 3]; var m = new Map([[1, 2]]); [a, m, function () { return 7; }]', c));
}
for (let k = 0; k < 1500; k++) {
  const c = vm.createContext({});
  vm.runInContext('[1, 2].map((x) => x)', c);
}
let ok = 0;
for (const [a, m, f] of keep) {
  a.push(4);
  m.set(2, 3);
  if (Array.isArray(a) && a.length === 4 && Object.getPrototypeOf(a) !== Array.prototype
      && Object.getPrototypeOf(a).constructor.name === 'Array'
      && m.get(1) === 2 && m.size === 2 && Object.getPrototypeOf(m).constructor.name === 'Map'
      && f() === 7) {
    ok++;
  }
}
console.log('kept:', ok);

// Many contexts alive at once.
const many = [];
for (let k = 0; k < 300; k++) many.push(vm.createContext({}));
let good = 0;
for (const c of many) {
  const v = vm.runInContext(`var q = []; for (var i = 0; i < 50; i++) q.push(i);
    var mm = new Map(); mm.set(1, 2);
    [q.length, Object.getPrototypeOf(q) === Array.prototype, Object.getPrototypeOf(mm) === Map.prototype,
     Object.getPrototypeOf(function () {}) === Function.prototype]`, c);
  if (v[0] === 50 && v[1] && v[2] && v[3]) good++;
}
console.log('many:', good);
