// `queueMicrotask`'s own async resource: type `Microtask`, an AsyncResource
// triggered by the code that queued it, whose before / after wrap the
// callback (its ids and executionAsyncResource inside), and destroyed after
// (when exactly is Node's batching: only the set is printed). No PROMISE
// resource shows for it.
'use strict';
const ah = require('async_hooks');
const fs = require('fs');
const log = (...a) => fs.writeSync(1, a.join(' ') + '\n');
const names = new Map();
const destroyed = [];
let n = 0;
const name = (id) => (names.has(id) ? names.get(id) : id === 1 ? 'top' : 'other');
const hook = ah.createHook({
  init(id, type, trigger, res) {
    if (type === 'PROMISE') { log('unexpected promise'); return; }
    if (type !== 'Microtask') return;
    names.set(id, 'm' + (++n));
    log('init', name(id), type, 'trigger', name(trigger), res.constructor.name, res instanceof ah.AsyncResource);
  },
  before(id) { if (names.has(id)) log('before', name(id)); },
  after(id) { if (names.has(id)) log('after', name(id)); },
  destroy(id) { if (names.has(id)) destroyed.push(name(id)); },
}).enable();
log(typeof queueMicrotask, queueMicrotask.name, queueMicrotask.length);
let firstResource;
queueMicrotask(() => {
  firstResource = ah.executionAsyncResource();
  log('cb1 eid', name(ah.executionAsyncId()), 'tid', name(ah.triggerAsyncId()), firstResource.constructor.name);
  queueMicrotask(() => {
    log('cb2 eid', name(ah.executionAsyncId()), 'tid', name(ah.triggerAsyncId()), ah.executionAsyncResource() !== firstResource);
    setTimeout(() => {
      hook.disable();
      log('destroyed', destroyed.sort().join());
      queueMicrotask(() => log('disabled: no hooks', name(ah.executionAsyncId())));
    }, 1);
  });
});
log('top eid', name(ah.executionAsyncId()));
try {
  queueMicrotask(42);
} catch (e) {
  log(e.name, e.code);
}
