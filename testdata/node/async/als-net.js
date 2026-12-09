// AsyncLocalStorage across net callbacks: a server listening in one store,
// a client connecting in another; every event sees the store its handle was
// made in (an accepted socket's, none: Node makes its handle outside JS).
'use strict';
const { AsyncLocalStorage } = require('node:async_hooks');
const net = require('node:net');
const dns = require('node:dns');

const als = new AsyncLocalStorage();
const store = () => JSON.stringify(als.getStore());
const lines = [];
const log = (s) => lines.push(s);

const server = als.run('server', () => net.createServer((sock) => {
  log(`server connection ${store()}`);
  sock.on('data', (d) => {
    log(`server data ${d} ${store()}`);
    sock.end('pong');
  });
  sock.on('close', () => log(`server socket close ${store()}`));
}));

als.run('listen', () => server.listen(0, '127.0.0.1', () => {
  log(`listening ${store()}`);
  als.run('client', () => {
    const c = net.connect(server.address().port, '127.0.0.1', () => {
      log(`client connect ${store()}`);
      c.write('ping');
    });
    c.on('data', (d) => log(`client data ${d} ${store()}`));
    c.on('end', () => log(`client end ${store()}`));
    c.on('close', () => {
      log(`client close ${store()}`);
      als.run('closing', () => server.close(() => {
        log("server closed");
        als.run('dns', () => dns.lookup('localhost', { family: 4 }, (err) => {
          log(`dns.lookup cb ${err ? err.code : 'ok'} ${store()}`);
          // (The two sockets' close order is not fixed: sorted.)
          console.log(lines.sort().join('\n'));
        }));
      }));
    });
  });
}));
