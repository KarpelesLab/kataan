// What a domain does not take: a domain without 'error' listeners leaves a
// throw to 'uncaughtException' (not augmented, with no domain set), a
// rejection outside a domain stays one, and a microtask's throw is not its
// domain's. (Node gives a rejection made inside a domain to the domain:
// kataan does not, so it is not exercised here.) A synchronous throw inside
// run() at the top level is the domain's: the rest of the main script is
// skipped and the loop goes on.
'use strict';
const domain = require('domain');
const steps = [];
let n = 0;
const next = () => { const s = steps[n++]; if (s) setImmediate(s); };
process.on('uncaughtException', (e, origin) => {
  console.log('uncaughtException', e.message, origin, e.domainThrown, e.domain === undefined, process.domain);
  next();
});
process.on('unhandledRejection', (r) => {
  console.log('unhandledRejection', r.message, r.domainThrown, process.domain);
  next();
});
const quiet = domain.create();
const p = domain.create();
p.on('error', (e) => { console.log('p caught', e.message); next(); });
steps.push(() => quiet.run(() => setTimeout(() => { throw new Error('no listener'); }, 1)));
steps.push(() => setTimeout(() => { throw new Error('no domain'); }, 1));
steps.push(() => { Promise.reject(new Error('rejected')); });
steps.push(() => p.run(() => queueMicrotask(() => {
  console.log('microtask in p', process.domain === p);
  throw new Error('microtask');
})));
steps.push(() => p.run(() => setTimeout(() => { throw 'a string'; }, 1)));
steps.push(() => console.log('done', process.domain, domain._stack.length));
p.on('error', (e) => { if (typeof e === 'string') console.log('string thrown', e); });
const top = domain.create();
top.on('error', (e) => {
  console.log('top caught', e.message, e.domainThrown, process.domain, domain._stack.length);
  next();
});
console.log('before');
top.run(() => { throw new Error('sync'); });
console.log('never printed');
