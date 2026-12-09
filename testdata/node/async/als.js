// AsyncLocalStorage: the store follows promise continuations, timers,
// nextTick / queueMicrotask, fs callbacks and AsyncResource, but not plain
// EventEmitter listeners.
'use strict';
const { AsyncLocalStorage, AsyncResource } = require('node:async_hooks');
const EventEmitter = require('node:events');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');

const als = new AsyncLocalStorage();
const other = new AsyncLocalStorage();
const log = (...a) => console.log(...a);
const store = () => JSON.stringify(als.getStore());

const steps = [];
const step = (name, fn) => steps.push([name, fn]);

step('sync run / nesting / return value', () => {
  log('outside', store());
  const r = als.run({ id: 1 }, (a, b) => {
    log('inside', store(), a, b);
    als.run({ id: 2 }, () => log('nested', store()));
    log('back', store());
    return 'ret';
  }, 'x', 'y');
  log('result', r, 'after', store());
  try {
    als.run({ id: 3 }, () => { throw new Error('boom'); });
  } catch (e) {
    log('caught', e.message, 'store', store());
  }
});

step('two storages are independent', () => {
  als.run('A', () => {
    other.run('B', () => log('both', als.getStore(), other.getStore()));
    log('only A', als.getStore(), other.getStore());
  });
});

step('await and then', () => als.run('await', async () => {
  await null;
  log('after await null', store());
  await new Promise((r) => setTimeout(r, 1));
  log('after await timer', store());
  const v = await Promise.resolve(5).then((x) => { log('in then', store()); return x + 1; });
  log('then result', v, store());
  await { then(res) { log('in thenable', store()); res(); } };
  log('after thenable', store());
  const all = await Promise.all([1, 2].map(async (n) => { await null; return `${n}:${store()}`; }));
  log('all', all.join(' '));
  for await (const x of (async function* () { yield 1; await null; yield 2; })()) {
    log('for await', x, store());
  }
  try {
    await Promise.reject(new Error('rej'));
  } catch (e) {
    log('catch after await', e.message, store());
  }
}));

step('then registered inside run, settled outside', () => {
  let resolve;
  const p = new Promise((r) => { resolve = r; });
  const done = als.run('registered', () => p.then(() => log('then sees', store())));
  als.run('settler', () => resolve());
  return done;
});

step('timers', () => new Promise((done) => {
  als.run('timeout', () => setTimeout((a) => log('setTimeout', store(), a), 1, 'arg'));
  als.run('immediate', () => setImmediate(() => log('setImmediate', store())));
  als.run('interval', () => {
    let n = 0;
    const t = setInterval(() => {
      log('setInterval', ++n, store());
      if (n === 2) { clearInterval(t); setTimeout(done, 5); }
    }, 1);
  });
  setTimeout(() => log('unrelated timer', store()), 2);
}));

step('nextTick and queueMicrotask', () => new Promise((done) => {
  als.run('tick', () => process.nextTick((a) => log('nextTick', store(), a), 'targ'));
  als.run('micro', () => queueMicrotask(() => log('queueMicrotask', store())));
  setTimeout(done, 1);
}));

step('enterWith / exit / disable', () => new Promise((done) => {
  setTimeout(() => {
    als.enterWith('entered');
    log('entered', store());
    setTimeout(() => {
      log('timer after enterWith', store());
      log('exit', als.exit((x) => `${store()} ${x}`, 'arg'));
      log('after exit', store());
      als.disable();
      log('disabled', store());
      als.run('re-enabled', () => log('run after disable', store()));
      done();
    }, 1);
  }, 1);
}));

step('EventEmitter does not propagate', () => {
  const ee = new EventEmitter();
  als.run('listener', () => ee.on('ev', () => log('listener sees', store())));
  als.run('emitter', () => ee.emit('ev'));
  ee.emit('ev');
});

step('AsyncResource', () => new Promise((done) => {
  const res = als.run('resource', () => new AsyncResource('MyResource'));
  als.run('elsewhere', () => {
    res.runInAsyncScope(function (a) { log('runInAsyncScope', store(), this.t, a); }, { t: 'this' }, 'arg');
    log('after scope', store());
  });
  const bound = als.run('bound', () => res.bind(function () { return store(); }));
  log('resource.bind keeps resource store', bound());
  const sbound = als.run('static', () => AsyncResource.bind(() => store()));
  log('AsyncResource.bind', sbound(), typeof sbound.asyncResource);
  log('emitDestroy returns', res.emitDestroy() === res);
  const ee = new EventEmitter();
  als.run('ar-listener', () => {
    const r2 = new AsyncResource('Listener');
    ee.on('x', r2.bind(() => log('bound listener', store())));
  });
  als.run('ar-emitter', () => ee.emit('x'));
  done();
}));

step('snapshot and AsyncLocalStorage.bind', () => {
  const snap = als.run('snap', () => AsyncLocalStorage.snapshot());
  const bound = als.run('als-bind', () => AsyncLocalStorage.bind((x) => `${store()} ${x}`));
  als.run('caller', () => {
    log('snapshot', snap((x) => `${store()} ${x}`, 'arg'));
    log('bind', bound('arg'));
    log('caller still', store());
  });
});

step('fs callbacks', () => new Promise((done) => {
  const file = path.join(os.tmpdir(), `kataan-als-${process.pid}.txt`);
  als.run('fs', () => {
    fs.writeFile(file, 'data', (err) => {
      log('writeFile cb', err, store());
      fs.readFile(file, 'utf8', (err2, text) => {
        log('readFile cb', err2, text, store());
        fs.promises.unlink(file).then(() => {
          log('fs.promises', store());
          done();
        });
      });
    });
  });
}));

step('async function chain', async () => {
  async function inner(n) {
    await null;
    return `${n}:${store()}`;
  }
  const results = await Promise.all([
    als.run('c1', () => inner(1)),
    als.run('c2', () => inner(2)),
    inner(3),
  ]);
  log('chain', results.join(' '));
});

(async () => {
  for (const [name, fn] of steps) {
    log(`== ${name}`);
    await fn();
  }
  log('end', store());
})();
