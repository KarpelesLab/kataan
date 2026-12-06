// node:net — address syntax, a server / client round trip, half-open
// sockets, idle timeouts, errors (by code), server lifecycle. Every line is
// printed in an order that does not depend on thread timing.
const net = require('net');
const assert = require('assert');

console.log('isIP', ['127.0.0.1', '::1', 'fe80::1%eth0', '::ffff:10.0.0.1', '1.2.3', '256.1.1.1', '1::2::3', 'x', ''].map((s) => net.isIP(s)).join(','));
console.log('isIPv4', net.isIPv4('10.0.0.255'), net.isIPv4('::1'), 'isIPv6', net.isIPv6('2001:db8::'), net.isIPv6('2001:db8:::1'));

function listen(server, ...args) {
  return new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(...args, () => { server.removeListener('error', reject); resolve(server.address().port); });
  });
}

async function roundTrip() {
  const log = [];
  const server = net.createServer((sock) => {
    log.push('server: connection ' + sock.remoteAddress + ' ' + (sock.remotePort > 0) + ' ' + sock.remoteFamily);
    log.push('server: local ' + sock.localAddress + ' ' + (sock.localPort === server.address().port));
    sock.setEncoding('utf8');
    let got = '';
    sock.on('data', (d) => { got += d; });
    sock.on('end', () => {
      log.push('server: end, got ' + JSON.stringify(got));
      sock.end('reply:' + got.toUpperCase());
    });
    sock.on('close', (hadError) => log.push('server: close ' + hadError));
  });
  const port = await listen(server, 0, '127.0.0.1');
  const a = server.address();
  console.log('listening', a.address, a.family, typeof a.port, server.listening);
  await new Promise((resolve) => {
    const c = net.connect({ port, host: '127.0.0.1' });
    console.log('connecting', c.connecting, c.readyState, c.pending);
    c.on('connect', () => {
      console.log('client: connect', c.remoteAddress, c.remotePort === port, c.readyState, c.connecting);
      const ok = c.write('hello ');
      c.end('world', () => console.log('client: end callback (finished)', c.writableFinished));
      console.log('client: write returned', ok, 'bytesWritten', c.bytesWritten);
    });
    c.on('ready', () => console.log('client: ready'));
    let reply = '';
    c.setEncoding('utf8');
    c.on('data', (d) => { reply += d; });
    c.on('end', () => console.log('client: end', JSON.stringify(reply), 'bytesRead', c.bytesRead));
    c.on('close', (hadError) => {
      console.log('client: close', hadError, c.destroyed, c.readyState);
      resolve();
    });
  });
  await new Promise((resolve) => server.close(resolve));
  log.forEach((l) => console.log(l));
  console.log('server closed', server.listening, server.address());
}

async function halfOpen() {
  const server = net.createServer({ allowHalfOpen: true }, (sock) => {
    sock.on('end', () => {
      // The client's write side ended; ours is still open.
      setTimeout(() => sock.end('late reply'), 20);
    });
    sock.resume();
  });
  const port = await listen(server, 0, '127.0.0.1');
  const reply = await new Promise((resolve) => {
    const c = net.connect(port, '127.0.0.1', () => c.end());
    let d = '';
    c.on('data', (x) => { d += x; });
    c.on('close', () => resolve(d));
  });
  console.log('half-open reply', JSON.stringify(reply));
  server.close();
}

async function timeouts() {
  const server = net.createServer((sock) => { sock.on('data', () => {}); });
  const port = await listen(server, 0, '127.0.0.1');
  await new Promise((resolve) => {
    const c = net.connect(port, '127.0.0.1');
    c.setTimeout(30, () => {
      console.log('client: timeout fired', c.timeout, c.destroyed);
      c.destroy();
    });
    c.on('close', resolve);
  });
  server.close();
}

async function errors() {
  // A port nobody listens on (bound, then released).
  const probe = net.createServer();
  const port = await listen(probe, 0, '127.0.0.1');
  await new Promise((r) => probe.close(r));
  await new Promise((resolve) => {
    const c = net.connect(port, '127.0.0.1');
    c.on('connect', () => console.log('unexpected connect'));
    c.on('error', (e) => {
      console.log('connect error', e.code, e.syscall, e.address, e.port === port, e.errno < 0, e.message === 'connect ECONNREFUSED 127.0.0.1:' + port);
    });
    c.on('close', (hadError) => { console.log('refused socket close', hadError); resolve(); });
  });
  // The same port twice.
  const s1 = net.createServer();
  const p1 = await listen(s1, 0, '127.0.0.1');
  const s2 = net.createServer();
  try {
    await listen(s2, p1, '127.0.0.1');
    console.log('unexpected second listen');
  } catch (e) {
    console.log('listen error', e.code, e.syscall, e.address, e.port === p1, e.message === 'listen EADDRINUSE: address already in use 127.0.0.1:' + p1);
  }
  s1.close();
  // Closing a server that is not listening.
  await new Promise((resolve) => net.createServer().close((e) => { console.log('close when not listening', e.code, e.message); resolve(); }));
  // Bad ports.
  try { net.connect({ port: -1 }); } catch (e) { console.log(e.name, e.code, e.message); }
  try { net.createServer().listen(70000); } catch (e) { console.log(e.name, e.code, e.message); }
  // Writing after end.
  const s3 = net.createServer((s) => s.resume());
  const p3 = await listen(s3, 0, '127.0.0.1');
  await new Promise((resolve) => {
    const c = net.connect(p3, '127.0.0.1', () => {
      c.end();
      c.write('x', (e) => console.log('write after end callback', e && e.code));
    });
    c.on('error', (e) => console.log('write after end error', e.code));
    c.on('close', resolve);
  });
  s3.close();
}

async function manyConnections() {
  let served = 0;
  const server = net.createServer((sock) => { sock.pipe(sock); });
  const port = await listen(server, 0, '127.0.0.1');
  const one = (i) => new Promise((resolve, reject) => {
    const c = net.connect(port, '127.0.0.1', () => c.end('msg' + i));
    let d = '';
    c.on('data', (x) => { d += x; });
    c.on('error', reject);
    c.on('close', () => { served++; resolve(d); });
  });
  const replies = await Promise.all(Array.from({ length: 50 }, (_, i) => one(i)));
  assert.deepStrictEqual(replies, Array.from({ length: 50 }, (_, i) => 'msg' + i));
  const count = await new Promise((r) => server.getConnections((e, n) => r(n)));
  console.log('50 concurrent echo connections ok', served, 'open now', count);
  server.close();
}

(async () => {
  await roundTrip();
  await halfOpen();
  await timeouts();
  await errors();
  await manyConnections();
  console.log('done');
})();
