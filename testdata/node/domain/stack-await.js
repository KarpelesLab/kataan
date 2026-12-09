// `domain._stack` in the code a domain's async context reaches: `await`
// continuations, promise reactions, microtasks and timers see the domain on
// the stack, as Node's promise hooks enter it there; nested domains, an
// explicit enter inside a continuation, a throw after an `await`.
'use strict';
const domain = require('domain');
const names = () => domain._stack.map((x) => x.name).join(',') || '-';
const active = () => (process.domain ? process.domain.name : String(process.domain));
const steps = [];
const log = (s) => console.log(s, names(), active());

const d1 = domain.create();
d1.name = 'd1';
const d2 = domain.create();
d2.name = 'd2';
const d3 = domain.create();
d3.name = 'd3';

d1.run(async () => {
  log('sync');
  await null;
  log('after await');
  await new Promise((r) => setTimeout(r, 1));
  log('after timer await');
  Promise.resolve().then(() => log('then'));
  queueMicrotask(() => log('microtask'));
  setTimeout(() => log('timeout'), 1);
  d2.run(() => log('explicit run in continuation'));
  log('after explicit run');
  steps.push('d1 done');
});
log('outside');
Promise.resolve().then(() => log('outside then'));

d1.run(() => d2.run(async () => {
  await null;
  log('nested');
}));

d3.on('error', (e) => {
  console.log('d3 error', e.message, names());
});
d3.run(async () => {
  await null;
  log('d3 continuation');
  throw new Error('thrown after await');
});

process.on('exit', () => console.log(steps.join()));
