// The async resources node:async_hooks reports: async ids 0 in promise jobs
// when no hook is enabled, the Timeout / Immediate objects the timer
// functions return as the resources of their callbacks, the provider types
// (and resource classes) of nextTicks, fs requests, DNS lookups, TCP sockets
// and servers, in hooks and in `executionAsyncResource()`.
const ah = require('async_hooks');
const fs = require('fs');
const net = require('net');
const dns = require('dns');
const cls = (x) => (x && x.constructor ? x.constructor.name : typeof x);
const top = ah.executionAsyncResource();

console.log('main ids', ah.executionAsyncId(), ah.triggerAsyncId());
Promise.resolve().then(() => {
  console.log('promise job ids', ah.executionAsyncId(), ah.triggerAsyncId(),
    'resource', cls(ah.executionAsyncResource()));
});
(async () => {
  await null;
  console.log('await continuation id', ah.executionAsyncId());
})();

const t = setTimeout(() => {
  const id = ah.executionAsyncId();
  console.log('timeout: resource is the Timeout', ah.executionAsyncResource() === t,
    cls(ah.executionAsyncResource()), 'id > 1', id > 1);
  Promise.resolve().then(() => console.log('promise job in a timeout: id', ah.executionAsyncId()));
  const im = setImmediate(() => {
    console.log('immediate: resource is the Immediate', ah.executionAsyncResource() === im,
      cls(ah.executionAsyncResource()), 'trigger is the timeout', ah.triggerAsyncId() === id);
    process.nextTick(() => {
      console.log('nextTick resource', cls(ah.executionAsyncResource()));
      fs.stat(__filename, () => {
        const r = ah.executionAsyncResource();
        console.log('fs callback resource', cls(r), 'stable', r === ah.executionAsyncResource());
        hooked();
      });
    });
  });
}, 1);

function hooked() {
  const types = new Map();
  let promiseJobs = 0;
  const hook = ah.createHook({
    init(id, type, trigger, resource) {
      if (type === 'PROMISE') return;
      if (!types.has(type)) types.set(type, cls(resource));
    },
    before(id) {
      if (ah.executionAsyncId() === id && ah.executionAsyncResource() !== top) promiseJobs++;
    },
  }).enable();
  const timer = setTimeout(() => {}, 1);
  console.log('init saw the Timeout object', types.get('Timeout') === 'Timeout', timer.hasRef());
  Promise.resolve().then(() => {
    console.log('promise job with a hook: id > 0', ah.executionAsyncId() > 0);
  });
  setImmediate(() => {
    fs.readFile(__filename, () => {
      dns.lookup('localhost', () => {
        const srv = net.createServer((s) => {
          s.on('error', () => {});
          s.end('x');
        });
        srv.on('error', (e) => console.log('server error', e.code));
        srv.listen(0, '127.0.0.1', () => {
          const c = net.connect(srv.address().port, '127.0.0.1');
          c.on('error', (e) => console.log('client error', e.code));
          c.on('data', () => console.log('socket data resource', cls(ah.executionAsyncResource())));
          c.on('close', () => {
            srv.close();
            hook.disable();
            const want = ['Timeout', 'Immediate', 'TickObject', 'FSREQCALLBACK',
              'GETADDRINFOREQWRAP', 'TCPWRAP', 'TCPSERVERWRAP'];
            for (const w of want) console.log('init', w, types.has(w) ? types.get(w) : 'missing');
            console.log('hooked callbacks ran', promiseJobs > 0);
          });
        });
      });
    });
  });
}
