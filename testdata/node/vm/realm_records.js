// A context's own records for the fast paths (ROADMAP §5.1, "Realm-aware
// fast paths"): its closures' owed `prototype`s, its RegExps, promises and
// generators, its arrays' iteration and spreads, each hot enough for the
// fast paths, seen from either realm, with a change to one realm's
// built-ins reaching only that realm's code.
const vm = require('node:vm');
const out = [];
const log = (...a) => out.push(a.map(String).join(' '));
const ctx = vm.createContext({ log });
// (Each script a block of its own: its declarations stay its own.)
const C = (src) => vm.runInContext('{' + src + '\n}', ctx);

// Closures made in a loop: each its own `prototype`, inheriting the
// context's `Object.prototype`, read from either realm.
const fns = C(`
  const mk = () => function g() {};
  const fs = [];
  for (let i = 0; i < 3000; i++) fs.push(mk());
  log('closures', fs.every(f => Object.getPrototypeOf(f.prototype) === Object.prototype
    && f.prototype.constructor === f && Object.getPrototypeOf(f) === Function.prototype));
  fs;
`);
const CObjectProto = C('Object.prototype');
log('closures from main', fns.slice(0, 50).every(f => Object.getPrototypeOf(f.prototype) === CObjectProto),
  Object.getPrototypeOf(fns[2999].prototype) === Object.prototype);
function mainMk() { return function () {}; }
const mainFns = [];
for (let i = 0; i < 2000; i++) mainFns.push(mainMk());
log('main closures', C('(fs) => fs.every(f => Object.getPrototypeOf(f.prototype) !== Object.prototype)')(mainFns),
  mainFns.every(f => Object.getPrototypeOf(f.prototype) === Object.prototype));

// RegExps: literals, `exec`, `replace`, `split`, `match`, `search` in hot
// loops; their prototype from either realm; a patched `exec` reaching the
// context's RegExps only.
C(`
  let s = 0, r = '';
  for (let i = 0; i < 3000; i++) {
    const m = /(\\d+)-(\\w+)/.exec('ab 12-cd ' + i);
    s += m[1].length + m.index;
    r = ('x' + i).replace(/\\d/g, '#');
    s += 'a,b,c'.split(/,/).length + ('a1b22'.match(/\\d+/g) || []).length + 'xyz'.search(/z/);
  }
  log('regexp loop', s, r, Object.getPrototypeOf(/q/) === RegExp.prototype,
    Object.getPrototypeOf(new RegExp('q')) === RegExp.prototype, /q/ instanceof RegExp);
`);
const ctxRe = C('/a(b)/g');
log('ctx regexp from main', Object.getPrototypeOf(ctxRe) === C('RegExp.prototype'), ctxRe instanceof RegExp,
  JSON.stringify('xabyab'.replace(ctxRe, '[$1]')), JSON.stringify(ctxRe.exec('zab')));
C(`
  const exec = RegExp.prototype.exec;
  RegExp.prototype.exec = function (s) { log('ctx exec', this.source); return exec.call(this, s); };
  let n = 0;
  for (let i = 0; i < 3; i++) n += /a/.test('a') ? 1 : 0;
  log('patched exec', n, 'q1'.replace(/\\d/, '#'));
`);
let m = 0;
for (let i = 0; i < 3000; i++) m += /a/.test('ba') ? 1 : 0;
log('main regexp unpatched', m, 'q1'.replace(/\d/, '#'));

// Promises and async functions: a context's own, awaited in hot loops.
const ctxDone = C(`
  (async () => {
    async function f(x) { return x + 1; }
    let s = 0;
    for (let i = 0; i < 3000; i++) s += await f(i);
    for (let i = 0; i < 300; i++) s += await Promise.resolve(i);
    const p = Promise.resolve(1);
    log('ctx async', s, Object.getPrototypeOf(p) === Promise.prototype,
      Object.getPrototypeOf(f(1)) === Promise.prototype);
    return s;
  })()
`);

// Generators: hot `for-of` and `next` sites; `next` is the context's own.
C(`
  function* gen(n) { for (let i = 0; i < n; i++) yield i; }
  let s = 0;
  for (let k = 0; k < 2000; k++) for (const x of gen(5)) s += x;
  const it = gen(3);
  let t = 0, r;
  for (let k = 0; k < 2000; k++) { const g = gen(2); while (!(r = g.next()).done) t += r.value; }
  const GP = Object.getPrototypeOf(gen).prototype;
  let err;
  try { GP.next.call({}); } catch (e) { err = e instanceof TypeError; }
  log('generators', s, t, Object.getPrototypeOf(Object.getPrototypeOf(it)) === GP, err,
    Object.getPrototypeOf(GP.next) === Function.prototype);
`);
const ctxGen = C('(function* () { yield 1; yield 2; })');
const gi = ctxGen();
log('ctx generator from main', JSON.stringify(gi.next()), JSON.stringify([...gi]),
  Object.getPrototypeOf(gi.next) === C('Function.prototype'));
try { C('Object.getPrototypeOf(function*(){}).prototype.next').call({}); } catch (e) {
  log('ctx next error realm', e instanceof C('TypeError'), e instanceof TypeError);
}

// Arrays: `for-of`, spreads and destructuring in hot loops, over the
// context's arrays and the main realm's; a patched `@@iterator` reaching
// only its realm's arrays.
const ctxArr = C(`
  const a = []; for (let i = 0; i < 50; i++) a.push(i);
  let s = 0;
  for (let k = 0; k < 2000; k++) { for (const x of a) s += x; const [p, q, ...rest] = a; s += p + q + rest.length; }
  function f3(x, y, z) { return x + y + z; }
  for (let k = 0; k < 2000; k++) { const b = [...a, k]; s += b.length + f3(...a) + Math.max(...a); }
  log('ctx arrays', s);
  a;
`);
const mainArr = [1, 2, 3];
let ms = 0;
for (let k = 0; k < 2000; k++) { for (const x of ctxArr) ms += x; for (const x of mainArr) ms += x; ms += [...ctxArr].length; }
log('main over both', ms);
log('ctx over main', C('(m) => { let s = 0; for (let k = 0; k < 2000; k++) { for (const x of m) s += x; s += [...m].length; } return s; }')(mainArr));
C(`
  const it = Array.prototype[Symbol.iterator];
  Array.prototype[Symbol.iterator] = function* () { yield 'patched'; };
  const seen = [];
  for (const x of [1, 2]) seen.push(x);
  log('ctx patched iterator', seen.join(), [...[3, 4]].join());
  Array.prototype[Symbol.iterator] = it;
  const again = []; for (const x of [5, 6]) again.push(x);
  log('ctx restored iterator', again.join());
`);
const seen = [];
for (const x of [7, 8]) seen.push(x);
log('main iterator', seen.join(), [...[9]].join(), [...ctxArr.slice(0, 2)].join());

ctxDone.then((v) => {
  log('done', v);
  console.log(out.join('\n'));
});
