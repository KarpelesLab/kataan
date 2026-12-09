// How a domain follows the asynchronous work started inside it (Node does
// it through async_hooks): `process.domain` across `await`, timers, native
// fs callbacks, fs.promises and socket events; a promise rejected with no
// handler inside a domain goes to its 'error' listeners (not
// 'unhandledRejection', and without `domainThrown`), as does a throw in a
// reaction or after an `await`; a throw in a native I/O callback is the
// domain's (`domainThrown: true`); `domain.add(timer)` only marks the
// timer. Each step starts the next.
'use strict';
const domain = require('domain');
const fs = require('fs');
const net = require('net');
const log = (...a) => console.log(...a);
const nm = () => (process.domain ? process.domain.name : 'none');
process.on('unhandledRejection', (r) => log('unhandledRejection', r && r.message));

const steps = [];
// (Each step starts outside any domain: the one it is called from is left.)
function next() {
  while (process.domain) process.domain.exit();
  const s = steps.shift();
  if (s) setImmediate(s);
}

function named(name, onError) {
  const d = domain.create();
  d.name = name;
  d.on('error', (e) => {
    log(name, 'error:', e.message, 'domainThrown', e.domainThrown, 'e.domain is it', e.domain === d,
      'active in listener', nm());
    if (onError) onError(e);
    next();
  });
  return d;
}

steps.push(() => {
  const d = named('A');
  d.run(async () => {
    log('sync:', nm());
    await null;
    log('after await:', nm());
    await new Promise((r) => setTimeout(r, 1));
    log('after awaiting a timer:', nm());
    fs.stat(__filename, () => {
      log('fs.stat callback:', nm());
      fs.readFile(__filename, () => {
        log('fs.readFile callback:', nm());
        fs.promises.stat(__filename).then(() => {
          log('fs.promises reaction:', nm());
          setImmediate(() => { log('immediate:', nm()); next(); });
        });
      });
    });
  });
  log('outside:', nm());
});

steps.push(() => {
  const d = named('B');
  d.run(() => { Promise.reject(new Error('rejected inside B')); });
  log('after B.run:', nm());
});

steps.push(() => {
  const d = named('C');
  d.run(() => {
    Promise.resolve().then(() => {
      log('reaction in:', nm());
      throw new Error('thrown in a reaction in C');
    });
  });
});

steps.push(() => {
  const d = named('D');
  d.run(async () => {
    await null;
    throw new Error('async function in D throws after await');
  });
});

steps.push(() => {
  const d = named('E');
  d.run(() => {
    fs.stat(__filename, () => { throw new Error('thrown in an fs callback in E'); });
  });
});

steps.push(() => {
  const d = named('F');
  const t = setTimeout(() => {
    log('added timer runs in a domain:', !!process.domain);
    next();
  }, 1);
  d.add(t);
  log('timer domain:', t.domain && t.domain.name, 'member:', d.members.includes(t));
});

steps.push(() => {
  const d = named('H');
  let server;
  d.run(() => {
    server = net.createServer((s) => {
      log('server connection:', nm());
      s.on('error', () => {});
      s.end('hi');
    });
    server.on('error', (e) => log('server error', e.code));
    server.listen(0, '127.0.0.1', () => {
      log('listening callback:', nm());
      const c = net.connect(server.address().port, '127.0.0.1');
      c.on('error', (e) => log('client error', e.code));
      c.on('data', (b) => log('client data:', String(b), nm()));
      c.on('close', () => {
        log('client close:', nm());
        server.close(() => { log('server closed:', nm()); next(); });
      });
    });
  });
});

steps.push(() => log('done:', nm(), domain._stack.length));

next();
