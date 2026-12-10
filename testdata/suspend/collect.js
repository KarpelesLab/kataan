// What a suspended generator or async frame holds only in a dead temporary
// is collected while the frame stays suspended (recorded from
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
const big = (tag) => { const a = new Array(50000).fill(tag); fr.register(a, tag); return a; };
const use = (a) => a.length;
// Settles a few turns: collect, let the cleanups run.
async function settle() {
  for (let i = 0; i < 3; i++) { collect(); await tick(); }
}

// 1. An async function: the registered object sits in the argument
// temporary of the `register` call.
async function registerThenAwait() {
  fr.register({}, 'arg');
  await null;
  await settle();
  return cleaned.has('arg');
}

// 2. A generator: a large array in a temporary dead after the `yield`,
// collected while the generator is suspended.
function* holdsTemp() {
  use(big('gen-temp'));
  const kept = big('gen-kept');
  yield 1;
  yield kept.length;
}

// 3. An async loop: each iteration's temporary is dead at the next await.
async function loop() {
  let total = 0;
  for (let i = 0; i < 3; i++) {
    total += use(big('loop-' + i));
    await settle();
  }
  return [total, cleaned.has('loop-0'), cleaned.has('loop-1')].join();
}

// 4. A value read after the await, through try/finally, is kept.
async function keptThroughFinally() {
  const b = big('fin-kept');
  try {
    await settle();
  } finally {
    await settle();
  }
  return [cleaned.has('fin-kept'), b.length].join();
}

// 5. An async generator: the temporary of its `yield` operand is dead.
async function* agen() {
  yield use(big('agen-temp'));
  await settle();
  yield cleaned.has('agen-temp');
}

(async () => {
  console.log('register then await:', await registerThenAwait());
  const g = holdsTemp();
  console.log('gen first:', g.next().value);
  await settle();
  console.log('gen temp collected while suspended:', cleaned.has('gen-temp'));
  console.log('gen kept alive:', !cleaned.has('gen-kept'));
  console.log('gen second:', g.next().value);
  console.log('loop:', await loop());
  console.log('finally:', await keptThroughFinally());
  const out = [];
  for await (const v of agen()) out.push(v);
  console.log('async generator:', out.join());
})();
