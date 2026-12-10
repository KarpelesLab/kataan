// Expressions whose evaluation spans an `await`: every value computed
// before the suspension and read after it must survive it. Each case runs
// many times (so the compiled tiers take over part-way) and prints its
// result once, with whether every run agreed.
'use strict';
const p = (v) => Promise.resolve(v);
const later = (v) => new Promise((r) => setTimeout(() => r(v), 0));
const show = (v) => JSON.stringify(v, (k, x) => (typeof x === 'bigint' ? x + 'n' : x));

const cases = {
  async binary() {
    const a = { n: 2 };
    return a.n + (await p(3)) * a.n - (await p(1));
  },
  async callArgs() {
    const f = (...xs) => xs.join('|');
    const x = { v: 'x' }, z = ['z'];
    return f(x.v, await p('y'), z[0], await later('w'), x.v + z[0]);
  },
  async methodCall() {
    const o = { k: 10, m(a, b) { return this.k + a + b; } };
    return o.m(await p(1), await p(2)) + o.m(3, await p(4));
  },
  async newExpr() {
    class P { constructor(a, b, c) { this.s = a + b + c; } }
    const pre = 'a';
    return new P(pre, await p('b'), pre.toUpperCase()).s;
  },
  async destructuring() {
    const { a, b: [c, d = await p('dflt')], ...rest } = await p({ a: 1, b: [2], e: 3, f: 4 });
    const [x, , y = await later(9)] = [await p(7), 8];
    return [a, c, d, rest, x, y];
  },
  async assignTargets() {
    const o = { k: 'key' }, arr = [0, 0, 0];
    o[await p('dyn')] = await p(5);
    arr[await p(1)] = (await p(2)) + arr.length;
    let s = 'x';
    s += await p('y');
    o.n ??= await p('nn');
    o.n ||= await p('unused');
    return [o, arr, s];
  },
  async conditional() {
    const t = { v: true }, f = { v: 0 };
    const a = t.v ? await p('yes') : await p('no');
    const b = f.v ? await p('no') : (await p(1)) + (f.v ? 1 : await p(2));
    const c = (await p(null)) ?? (await p('nullish'));
    const d = (await p(0)) || ((await p('')) && 'x') || 'or';
    return [a, b, c, d];
  },
  async templates() {
    const who = { n: 'w' };
    const tag = (s, ...v) => s.raw.join('_') + v.join('+');
    return [`${who.n}-${await p(1)}-${who.n}${await later(2)}`, tag`a${await p(3)}b${who.n}c`];
  },
  async literals() {
    const k = 'k';
    const o = { [k]: 1, [await p('d')]: await p(2), ...(await p({ s: 3 })), last: k };
    const a = [k, await p('m'), ...(await p([1, 2])), k + k];
    return [o, a];
  },
  async classBody() {
    const base = 'base';
    const key = await p('m');
    const C = class extends Object {
      [key]() { return base; }
      static [await p('s')] = base + '!';
      [await p('g')] = (() => base)();
    };
    const c = new C();
    return [c.m(), C.s, c.g];
  },
  async closures() {
    let n = 0;
    const inc = () => ++n;
    const before = inc();
    await p();
    const fns = [];
    for (let i = 0; i < 3; i++) { fns.push(() => i + n); await p(); }
    return [before, inc(), fns.map((f) => f())];
  },
  async argumentsAndThis() {
    const o = {
      v: 'this',
      async m(a, b) {
        const x = arguments.length;
        await p();
        return [this.v, a, b, x, arguments[1]];
      },
    };
    return o.m('A', 'B');
  },
  async superAccess() {
    class A { who() { return 'A'; } }
    class B extends A { async who() { const s = super.who; await p(); return s.call(this) + super.who() + 'B'; } }
    return new B().who();
  },
  async loops() {
    const out = [];
    let i = 0;
    while ((await p(i)) < 3) { out.push(i++ + (await p(10))); }
    do { out.push('do' + i); } while ((await p(--i)) > 1);
    for (const k in { a: 1, b: 2 }) out.push(k + (await p('!')));
    for (const v of [1, 2]) out.push(v * (await p(3)));
    lbl: for (let j = 0; j < 3; j++) {
      for (let k = 0; k < 3; k++) {
        if ((await p(k)) === 1) continue lbl;
        out.push(j + ':' + k);
      }
    }
    return out;
  },
  async switchCases() {
    const out = [];
    for (const v of [1, 2, 3]) {
      switch (await p(v)) {
        case await p(1): out.push('one'); break;
        case 2: out.push('two' + (await p('!')));
        default: out.push('d' + v);
      }
    }
    return out;
  },
  async tryCatchFinally() {
    const out = [];
    const keep = { v: 'keep' };
    try {
      out.push(await p(1));
      await Promise.reject(new Error('boom'));
      out.push('unreached');
    } catch (e) {
      out.push(e.message, await p(keep.v));
    } finally {
      out.push(await later('fin'), keep.v);
    }
    const f = async () => { try { return await p('ret'); } finally { out.push('f-fin'); } };
    out.push(await f());
    return out;
  },
  async forAwait() {
    const out = [];
    const src = { v: 'k' };
    for await (const x of [p(1), 2, later(3)]) out.push(x + src.v);
    async function* gen() { yield 'a'; await p(); yield 'b'; }
    for await (const y of gen()) { out.push(y + (await p(src.v))); }
    try {
      for await (const z of gen()) { out.push(z); break; }
    } finally { out.push('after-break'); }
    return out;
  },
  async optionalAndComma() {
    const o = { f: { g: () => 'g' } };
    const a = o?.f?.g?.call(null) + (await p('!'));
    const b = (o.f, await p('comma'), o.f.g());
    const c = o.missing?.[await p('never')];
    return [a, b, c];
  },
  async nested() {
    const inner = async (v) => (await p(v)) * 2;
    const vals = [1, 2, 3];
    const r = await Promise.all(vals.map(async (v) => v + (await inner(v))));
    return r.reduce((s, v) => s + v, await p(100));
  },
  async bigintsAndStrings() {
    const a = 10n;
    const s = 'str';
    return [show(a * (await p(3n))), s.repeat(await p(2)) + s.length];
  },
  async spreadCall() {
    const f = (...a) => a.length + ':' + a.join('');
    const pre = ['a'];
    return f(...pre, ...(await p(['b', 'c'])), await p('d'), ...pre);
  },
  async typeofDelete() {
    const o = { x: 1 };
    return [typeof (await p(1)), delete o[await p('x')], 'x' in o, (await p(o)) instanceof Object];
  },
};

(async () => {
  for (const [name, f] of Object.entries(cases)) {
    let first, same = true;
    for (let i = 0; i < 40; i++) {
      let r;
      try { r = show(await f()); } catch (e) { r = 'threw ' + e; }
      if (i === 0) first = r;
      else if (r !== first) { same = false; console.log(name, 'run', i, 'differs:', r); break; }
    }
    console.log(name + ':', first, same ? '' : 'MISMATCH');
  }
})();
