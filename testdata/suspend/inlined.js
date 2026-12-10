// Hot generator and async bodies whose small callees the compiled tier
// inlines (their registers a sub-window above the body's own), and the
// generator start: what only an inlined callee's register or a dead
// prologue temporary held is collected while the frame stays suspended, and
// every value read after a resumption survives (recorded from
// `node --expose-gc`; kataan collects on its own as the churn allocates).
'use strict';
const collect = typeof gc === 'function'
  ? gc
  : () => {
    const n = process.env.KATAAN_GC_THRESHOLD ? 5000 : 200000;
    const s = [];
    for (let i = 0; i < n; i++) s[i & 1023] = { i };
  };
const tick = () => new Promise((r) => setTimeout(r, 0));
const cleaned = new Set();
const fr = new FinalizationRegistry((k) => cleaned.add(k));
async function settle() {
  for (let i = 0; i < 3; i++) { collect(); await tick(); }
}
// The last of `n` objects is registered under `tag`.
const mk = (i, n, tag) => {
  const o = { i };
  if (i === n - 1) fr.register(o, tag);
  return o;
};

// Small callees (inlined into hot callers): each holds its argument in a
// register of its own.
function wrap(a) { const t = [a, a]; return t.length + t[0].i; }
function add(a, b) { const s = { v: a.v + b.v }; return s; }
class Vec {
  constructor(x, y) { this.x = x; this.y = y; }
  plus(o) { return new Vec(this.x + o.x, this.y + o.y); }
  get len() { return this.x + this.y; }
}

// 1. A generator: the inlined `wrap`'s array (holding the last object) is
// dead at the `yield`.
function* gen(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    s += wrap(mk(i, n, 'gen-inlined'));
    yield s;
  }
  return s;
}

// 2. A generator whose inlined calls' results are read after the
// resumption, and whose sent values feed them.
function* acc(n) {
  let t = { v: 0 };
  let p = new Vec(0, 0);
  for (let i = 0; i < n; i++) {
    t = add(t, { v: i });
    p = p.plus(new Vec(i, 1));
    const r = yield t.v + p.len;
    if (r) t = add(t, { v: r });
  }
  return [t.v, p.x, p.y, p.len].join();
}

// 3. An async function: the inlined callee's register is dead at each
// `await`; its results live across them.
async function asyncLoop(n) {
  let t = { v: 0 };
  let s = 0;
  for (let i = 0; i < n; i++) {
    s += wrap(mk(i, n, 'async-inlined'));
    t = add(t, { v: i });
    const p = new Vec(i, t.v).plus(new Vec(1, 1));
    await null;
    s += p.len + t.v;
  }
  return s;
}

// 4. An async generator with inlined calls around its `yield` and `await`.
async function* agen(n) {
  let p = new Vec(0, 0);
  for (let i = 0; i < n; i++) {
    p = p.plus(new Vec(1, i));
    const q = add({ v: p.x }, { v: p.y });
    yield q.v;
    await null;
    p = p.plus(new Vec(q.v & 1, 0));
  }
}

// 5. The generator start: a default parameter's and a destructured
// parameter's temporaries are dead before the first `next()`.
function* startDefault(a = mk(0, 1, 'start-default').i + 1) {
  yield a;
}
function* startPattern({ x: { y } }) {
  yield y;
}
// What the body reads after the start is kept: parameters, `arguments`,
// `this`, captures.
function* startKeeps(a, b) {
  const c = arguments.length;
  yield [a.k, b, c, this === undefined].join();
}
// A plain prologue (the creation fast path's): a dead parameter, a live
// one, a capture.
const plainBase = { v: 3 };
function* plainStart(unused, b) {
  yield b.k + plainBase.v;
}
// Many generators started (from compiled code, the generator creation fast
// path once the function is hot), each resumed once.
function manyStarts(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    const g = startKeeps({ k: i }, i);
    s += g.next().value.length;
    const p = plainStart({ k: -1 }, { k: i });
    s += p.next().value;
  }
  return s;
}
function makeCounter(base) {
  return function* counter(step) {
    yield base.v + step;
    yield base.v + 2 * step;
  };
}

(async () => {
  // 1.
  const it = gen(3000);
  let r;
  for (let i = 0; i < 3000; i++) r = it.next();
  await settle();
  console.log('gen value:', r.value);
  console.log('gen inlined temp collected while suspended:', cleaned.has('gen-inlined'));
  console.log('gen done:', it.next().done);
  // 2.
  const a = acc(3000);
  let sum = 0;
  let x = a.next();
  for (let i = 0; !x.done; i++) {
    sum += x.value;
    x = a.next(i % 7);
  }
  console.log('acc:', sum, x.value);
  // 3.
  const s3 = asyncLoop(3000);
  console.log('async loop:', await s3);
  await settle();
  console.log('async inlined temp collected:', cleaned.has('async-inlined'));
  // 4.
  let s4 = 0;
  for await (const v of agen(2000)) s4 += v;
  console.log('async generator:', s4);
  // 5.
  const d = startDefault();
  // (Only the destructuring's temporary holds the inner object once the
  // call returned and its source lost it.)
  const src = { x: { y: 7 } };
  fr.register(src.x, 'start-pattern');
  const pat = startPattern(src);
  delete src.x;
  const k = startKeeps({ k: 'kept' }, 2, 3);
  const c = makeCounter({ v: 10 })(5);
  await settle();
  console.log('start default temp collected:', cleaned.has('start-default'));
  console.log('start pattern temp collected:', cleaned.has('start-pattern'));
  console.log('start values:', d.next().value, pat.next().value, k.next().value,
    c.next().value, c.next().value);
  console.log('many starts:', manyStarts(3000));
})();
