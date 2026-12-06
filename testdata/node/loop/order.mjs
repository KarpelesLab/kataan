// In an ES module the body runs as a promise job, so its promise reactions
// come before its nextTicks (the reverse of a CommonJS main module); a
// top-level await yields to both, and timers / immediates come after.
import { setTimeout as sleep } from 'node:timers/promises';
import { promisify } from 'node:util';
const log = (s) => console.log(s);

process.nextTick(() => log('tick 1'));
Promise.resolve().then(() => {
  log('promise 1');
  process.nextTick(() => log('tick from promise'));
});
queueMicrotask(() => log('microtask'));
log('before await');
await null;
log('after await null');
await new Promise((r) => setImmediate(r));
log('after immediate');
const v = await sleep(10, 'slept');
log(v);
const wait = promisify(setTimeout);
log(await wait(5, 'promisified setTimeout'));
const t = setTimeout(() => {}, 1);
log(typeof t.ref + ' ' + typeof t[Symbol.toPrimitive]);
setTimeout(() => log('timer after main'), 1);
log('end of body');
