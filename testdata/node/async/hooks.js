// async_hooks.createHook over timers, immediates, nextTicks, promises (made
// by `new Promise` and `then`) and AsyncResource: init / before / after /
// destroy / promiseResolve, the trigger ids, and executionAsyncId() inside
// callbacks. The events are recorded (no I/O inside a hook) and printed with
// ids renumbered in order of appearance.
'use strict';
const ah = require('node:async_hooks');

const TYPES = new Set(['Timeout', 'Immediate', 'TickObject', 'PROMISE', 'MyResource']);
const events = [];
const known = new Map(); // asyncId -> type
const hook = ah.createHook({
  init(id, type, trigger, resource) {
    if (!TYPES.has(type)) return;
    known.set(id, type);
    events.push(['init', id, type, trigger, typeof resource]);
  },
  before(id) { if (known.has(id)) events.push(['before', id]); },
  after(id) { if (known.has(id)) events.push(['after', id]); },
  // (A promise's destroy comes with its collection: not recorded.)
  destroy(id) { if (known.has(id) && known.get(id) !== 'PROMISE') events.push(['destroy', id]); },
  promiseResolve(id) { if (known.has(id)) events.push(['promiseResolve', id]); },
});

const names = new Map([[0, 'root'], [1, 'main']]);
function name(id) {
  if (!names.has(id)) names.set(id, known.has(id) ? `${known.get(id)}#${names.size}` : `other#${names.size}`);
  return names.get(id);
}
const seen = [];
function mark(label) {
  seen.push([label, ah.executionAsyncId(), ah.triggerAsyncId()]);
}

console.log('start');
const enabled = hook.enable();
mark('main');
setTimeout(function timer() {
  mark('timeout');
  setImmediate(function imm() {
    mark('immediate');
    process.nextTick(function tick() {
      mark('tick');
      const p = new Promise((resolve) => resolve(1));
      p.then(function then1() {
        mark('then');
      }).then(function then2() {
        mark('then2');
        const r = new ah.AsyncResource('MyResource');
        r.runInAsyncScope(() => mark('resource'));
        r.emitDestroy();
        setTimeout(finish, 1);
      });
    });
  });
}, 1);

function finish() {
  hook.disable();
  // (A disabled hook records nothing more.)
  setTimeout(() => {
    console.log('enable returns hook', enabled === hook);
    // (Node destroys some resources in batches later: the destroy events
    // are listed apart, sorted.)
    const destroyed = [];
    for (const e of events) {
      const [ev, id, ...rest] = e;
      if (ev === 'init') console.log(ev, name(id), 'trigger', name(rest[1]), rest[2]);
      else if (ev === 'destroy') destroyed.push(name(id));
      else console.log(ev, name(id));
    }
    console.log('destroyed', destroyed.sort().join(' '));
    for (const [label, exec, trigger] of seen) {
      console.log('in', label, 'exec', name(exec), 'trigger', name(trigger));
    }
    console.log('disable returns hook', hook.disable() === hook);
  }, 1);
}
