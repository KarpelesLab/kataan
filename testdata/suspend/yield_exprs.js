// Expressions and statements whose evaluation spans a `yield` (sync and
// async generators, `yield*`, `return()` / `throw()` through `finally`):
// every value computed before the suspension and read after it must
// survive it. Each case runs many times (so the compiled tiers take over
// part-way) and prints its result once, with whether every run agreed.
'use strict';
const show = (v) => JSON.stringify(v);
const p = (v) => Promise.resolve(v);

// Drives a sync generator, sending back what each yield gave, doubled.
function drive(g, opts = {}) {
  const out = [];
  let r = g.next();
  let n = 0;
  while (!r.done) {
    out.push(r.value);
    n++;
    if (opts.returnAt === n) r = g.return('R');
    else if (opts.throwAt === n) {
      try { r = g.throw(new Error('T')); } catch (e) { out.push('caught ' + e.message); break; }
    } else r = g.next(typeof r.value === 'number' ? r.value * 2 : r.value);
  }
  if (r.done) out.push('done:' + show(r.value));
  return out;
}

const gens = {
  binary: () => drive((function* () {
    const a = { n: 3 };
    return a.n + (yield 1) * a.n - (yield 2);
  })()),
  callArgs: () => drive((function* () {
    const f = (...xs) => xs.join('|');
    const x = { v: 'x' };
    return f(x.v, yield 'y', [x.v][0], yield 5, x.v);
  })()),
  destructuring: () => drive((function* () {
    const { a, b: [c = yield 'dflt'] } = yield { a: 1, b: [] };
    const [d, e = yield 4] = [yield 3];
    return [a, c, d, e];
  })()),
  conditionalTemplate: () => drive((function* () {
    const o = { t: 1 };
    const a = o.t ? yield 'yes' : yield 'no';
    const s = `${o.t}-${yield 7}-${o.t}`;
    return [a, s, (yield null) ?? 'nn'];
  })()),
  literals: () => drive((function* () {
    const k = 'k';
    return [{ [k]: yield 1, [yield 'key']: k }, [k, ...(yield [1, 2]), k]];
  })()),
  loopCarried: () => drive((function* () {
    let acc = 0;
    const big = new Array(100).fill(1);
    for (let i = 0; i < 5; i++) {
      const t = { i };
      acc += (yield i) + t.i + big[i];
    }
    return acc;
  })()),
  delegate: () => drive((function* () {
    const pre = 'pre';
    function* inner(x) { const r = (yield x) + (yield x + 1); return r; }
    const got = yield* inner(10);
    const again = [...(function* () { yield* [1, 2]; })()];
    return [pre, got, again];
  })()),
  tryFinallyReturn: () => drive((function* () {
    const keep = { v: 'keep' };
    try {
      yield 1;
      yield 2;
    } finally {
      yield keep.v;
      yield keep.v + '2';
    }
  })(), { returnAt: 2 }),
  tryFinallyThrow: () => drive((function* () {
    const keep = { v: 'keep' };
    try {
      try { yield 1; } catch (e) { yield 'c:' + e.message + keep.v; }
      yield 3;
    } finally {
      yield 'fin' + keep.v;
    }
  })(), { throwAt: 1 }),
  delegateReturn: () => drive((function* () {
    const keep = 'outer';
    function* inner() { try { yield 1; yield 2; } finally { yield 'inner-fin'; } }
    try { yield* inner(); } finally { yield keep; }
  })(), { returnAt: 1 }),
  forOfClose: () => drive((function* () {
    const out = [];
    const src = { tag: 't' };
    function* items() { try { yield 'a'; yield 'b'; yield 'c'; } finally { out.push('closed'); } }
    for (const x of items()) {
      out.push(x + src.tag + (yield x));
      if (x === 'b') break;
    }
    return out;
  })()),
  argsThis: () => {
    const o = { v: 'this', *g(a) { const n = arguments.length; yield a; return [this.v, a, n, arguments[0]]; } };
    return drive(o.g('A'));
  },
};

const agens = {
  basic: async () => {
    async function* g() {
      const k = { v: 'k' };
      const a = (yield 1) + (await p(10));
      yield a + k.v;
      for await (const x of [p('x'), 'y']) yield x + k.v;
      return k.v;
    }
    const it = g();
    const out = [];
    let r = await it.next();
    while (!r.done) { out.push(r.value); r = await it.next(5); }
    out.push('done:' + r.value);
    return out;
  },
  returnThroughFinally: async () => {
    async function* g() {
      const keep = { v: 'keep' };
      try { yield 1; yield 2; } finally { await p(); yield keep.v; }
    }
    const it = g();
    return [await it.next(), await it.return('R'), await it.next(), await it.next()];
  },
  delegateAsync: async () => {
    async function* inner() { const r = yield 'i1'; yield 'got' + r; return 'ir'; }
    async function* outer() { const pre = 'pre'; const v = yield* inner(); yield pre + v; }
    const out = [];
    const it = outer();
    for (let r = await it.next(); !r.done; r = await it.next('S')) out.push(r.value);
    return out;
  },
  forAwaitBreak: async () => {
    const out = [];
    async function* g() { try { yield 1; yield 2; } finally { out.push('agen-closed'); } }
    const keep = 'keep';
    for await (const v of g()) { out.push(v + keep + (await p('!'))); break; }
    return out;
  },
};

(async () => {
  for (const [name, f] of Object.entries(gens)) {
    let first, same = true;
    for (let i = 0; i < 60; i++) {
      let r;
      try { r = show(f()); } catch (e) { r = 'threw ' + e; }
      if (i === 0) first = r;
      else if (r !== first) { same = false; console.log(name, 'run', i, 'differs:', r); break; }
    }
    console.log(name + ':', first, same ? '' : 'MISMATCH');
  }
  for (const [name, f] of Object.entries(agens)) {
    let first, same = true;
    for (let i = 0; i < 40; i++) {
      let r;
      try { r = show(await f()); } catch (e) { r = 'threw ' + e; }
      if (i === 0) first = r;
      else if (r !== first) { same = false; console.log(name, 'run', i, 'differs:', r); break; }
    }
    console.log('async ' + name + ':', first, same ? '' : 'MISMATCH');
  }
})();
