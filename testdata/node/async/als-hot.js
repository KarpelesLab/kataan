// AsyncLocalStorage across hot await loops: interleaved async functions in
// different stores, enough iterations for the compiled tiers' await paths
// (batched resumptions, in-place continuation of settled awaits).
'use strict';
const { AsyncLocalStorage } = require('node:async_hooks');
const als = new AsyncLocalStorage();

async function loop(name, n) {
  let bad = 0;
  for (let i = 0; i < n; i++) {
    await null;
    if (als.getStore() !== name) bad++;
    if (i % 3 === 0) await Promise.resolve(i);
    if (als.getStore() !== name) bad++;
    if (i % 7 === 0) await new Promise((r) => r());
    if (als.getStore() !== name) bad++;
  }
  return bad;
}

async function thenChain(name, n) {
  let bad = 0;
  let p = Promise.resolve();
  for (let i = 0; i < n; i++) {
    p = p.then(() => { if (als.getStore() !== name) bad++; });
  }
  await p;
  return bad;
}

async function switching(n) {
  // The store changes inside the loop: each await resumes in the store
  // current when it suspended.
  let bad = 0;
  for (let i = 0; i < n; i++) {
    const want = 'sw' + (i % 4);
    await als.run(want, async () => {
      await null;
      if (als.getStore() !== want) bad++;
    });
    if (als.getStore() !== undefined) bad++;
  }
  return bad;
}

(async () => {
  const n = 20000;
  const r = await Promise.all([
    als.run('a', () => loop('a', n)),
    als.run('b', () => loop('b', n)),
    loop(undefined, n),
    als.run('c', () => thenChain('c', n)),
    thenChain(undefined, n),
    switching(5000),
  ]);
  console.log('mismatches', r.join(','));
  console.log('store at end', als.getStore());
})();
