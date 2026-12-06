// An error made in a resumed async function or generator names that
// function at its position, then the async functions awaiting it, each at
// its `await` (`at async f`), as V8's zero-cost async stack traces do
// (`async.cjs.expected`, recorded with `node async.cjs`). Frames of Node's
// own runtime (`node:internal/...`) are left out.
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (!l.includes('node:') && (l.includes(dir) || l.includes('<anonymous>') || / \(index \d+\)$/.test(l))))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
async function af() { await null; throw new Error('after await'); }
async function ag() { await af(); }
function* gen() { yield 1; yield new Error('in generator'); }
const it = gen();
it.next();
console.log(clean(it.next().value.stack));

async function a() { await null; throw new Error('chain'); }
async function b() { await a(); }
async function c() { const x = await b(); return x; }
async function d() { throw new Error('sync part'); }
async function e() { await d(); }
async function f() { await new Promise((r) => setTimeout(r, 1)); throw new Error('timer'); }
async function g() { try { return await f(); } finally { /* nothing */ } }
async function h() { return Promise.all([1, f()]); }
async function settled() { const [r] = await Promise.allSettled([f()]); throw r.reason; }
async function any() { return Promise.any([f()]); }
class K {
  async m() { await null; throw new Error('method'); }
  async n() { await this.m(); }
  static async s() { await new K().n(); }
}
async function made() { await null; return new Error('made').stack; }
async function shows() { return clean(await made()); }
async function sync() { return helper(); }
function helper() { return new Error('sync helper'); }
async function resumedSync() { await null; return helper(); }
async function outer() { const e = await resumedSync(); return e; }

(async () => {
  for (const [label, run] of [
    ['resumed', ag], ['chain', c], ['sync part', e], ['timer', g], ['Promise.all', h],
    ['Promise.allSettled', settled], ['Promise.any', any], ['methods', K.s],
  ]) {
    try { await run(); } catch (err) { console.log('--- ' + label); console.log(clean(err.stack)); }
  }
  console.log('--- made after await');
  console.log(await shows());
  console.log('--- sync call');
  console.log(clean((await sync()).stack));
  console.log('--- resumed then sync');
  console.log(clean((await outer()).stack));
})();
