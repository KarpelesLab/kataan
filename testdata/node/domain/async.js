// node:domain's asynchronous routing: a throw in a callback scheduled
// inside a domain (setTimeout, setInterval, setImmediate, process.nextTick,
// node:timers, a bound callback, an emitter made inside the domain) goes to
// its 'error' listeners with the stack emptied; promise reactions and
// microtasks run inside the domain. Each step starts the next one, so the
// order does not depend on timing.
'use strict';
const domain = require('domain');
const timers = require('timers');
const EE = require('events');
const d = domain.create();
d.name = 'd';
const nm = (x) => (x === undefined ? 'undefined' : x === null ? 'null' : x.name);
const steps = [];
let n = 0;
function next() {
  const s = steps[n++];
  if (s) d.run(s);
  else console.log('done', domain._stack.length);
}
d.on('error', (e) => {
  console.log('caught', e.message, Object.keys(e).join(','), e.domain === d, e.domainThrown,
    nm(process.domain), nm(domain.active), domain._stack.length);
  setImmediate(next);
});
steps.push(() => setTimeout((a, b) => {
  console.log('timeout', a, b, process.domain === d, domain._stack.length);
  throw new Error('from setTimeout');
}, 1, 'A', 'B'));
steps.push(() => process.nextTick((a) => {
  console.log('nextTick', a, process.domain === d);
  throw new Error('from nextTick');
}, 'T'));
steps.push(() => setImmediate(() => {
  console.log('immediate', process.domain === d);
  throw new Error('from setImmediate');
}));
steps.push(() => {
  let k = 0;
  const iv = setInterval(() => {
    k++;
    console.log('interval', k, process.domain === d);
    if (k === 2) { clearInterval(iv); throw new Error('from setInterval'); }
  }, 1);
});
steps.push(() => timers.setTimeout(() => {
  console.log('timers.setTimeout', process.domain === d);
  throw new Error('from node:timers');
}, 1));
steps.push(() => {
  const em = new EE();
  setTimeout(() => {
    console.log('emitter outside', nm(process.domain));
    em.emit('error', new Error('from an emitter'));
  }, 1).unref();
  setTimeout(() => {}, 5);
});
steps.push(() => {
  Promise.resolve(1).then((v) => {
    console.log('then', v, process.domain === d);
    return Promise.reject(new Error('r'));
  }).catch((e) => {
    console.log('catch', e.message, process.domain === d);
  }).finally(() => {
    console.log('finally', process.domain === d);
    queueMicrotask(() => {
      console.log('microtask', process.domain === d);
      setTimeout(() => { throw new Error('after promises'); }, 1);
    });
  });
});
const other = domain.create();
other.name = 'other';
other.on('error', (e) => console.log('other caught', e.message));
const bound = d.bind(() => {
  console.log('bound runs in d', process.domain === d);
  throw new Error('from a bound callback');
});
steps.push(() => other.run(() => setTimeout(bound, 1)));
steps.push(() => {
  const inner = domain.create();
  inner.name = 'inner';
  inner.on('error', (e) => {
    console.log('inner caught', e.message, nm(process.domain), domain._stack.length);
    setImmediate(next);
  });
  inner.run(() => setTimeout(() => {
    console.log('nested stack', domain._stack.length, domain._stack[0] === d, process.domain === inner);
    throw new Error('from inner');
  }, 1));
});
next();
console.log('main done', process.domain, domain._stack.length);
