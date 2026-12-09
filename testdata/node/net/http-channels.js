// The diagnostics channels node:http and node:net publish to, in order,
// with the shape of each message: a request ended once its socket is
// connected, one ended before (it starts when it gets its socket), one
// destroyed before it started, and the net.server.listen tracing channel
// on a listen that binds and one that fails.
const dc = require('diagnostics_channel');
const http = require('http');
const net = require('net');
const log = (...a) => console.log(...a);
let server;
const names = [
  'http.client.request.created', 'http.client.request.start', 'http.client.request.error',
  'http.client.response.finish', 'http.server.request.start', 'http.server.response.created',
  'http.server.response.finish', 'net.client.socket', 'net.server.socket',
];
const seen = {};
// (The server's side of the last connection comes whenever the server
// accepts it: not shown.)
let quiet = false;
for (const n of names) {
  dc.subscribe(n, (m, name) => {
    const parts = [];
    for (const k of Object.keys(m)) {
      const v = m[k];
      let d = v && v.constructor ? v.constructor.name : typeof v;
      if (k === 'server') d += v === server ? '(the server)' : '(another)';
      if (k === 'error') d += ': ' + v.message;
      if (k === 'request' && v instanceof http.ClientRequest) d += ' ' + v.method + ' ' + v.path;
      if (k === 'request' && v instanceof http.IncomingMessage) d += ' ' + v.method + ' ' + v.url;
      if (k === 'response' && v instanceof http.IncomingMessage) d += ' ' + v.statusCode;
      parts.push(k + '=' + d);
    }
    if (m.socket) seen[name] = m.socket;
    if (quiet && name.startsWith('net.server')) return;
    log('[' + name + ']', parts.join(' '));
  });
}
dc.tracingChannel('net.server.listen').subscribe({
  start() { log('[listen start]'); },
  end() { log('[listen end]'); },
  asyncStart(m) {
    const o = Object.assign({}, m.options);
    if (o.port) o.port = typeof o.port;
    log('[listen asyncStart]', Object.keys(m).join(','), m.server === server, JSON.stringify(o));
  },
  asyncEnd(m) { log('[listen asyncEnd]', Object.keys(m).join(','), m.server === server); },
  error(m) { log('[listen error]', Object.keys(m).join(','), m.error.code); },
});

let connected;
const connection = new Promise((resolve) => { connected = resolve; });
server = http.createServer((req, res) => {
  log('server: request', req.method, req.url);
  res.on('finish', () => log('server: response finish'));
  req.on('end', () => { log('server: request end'); res.end('ok'); });
  req.resume();
});
// (Whether the socket the server's 'connection' gets is the one published
// right after, shown at the end: when the server accepts is not ordered with
// the client's events.)
const sameSockets = [];
server.on('connection', (s) => {
  setImmediate(() => {
    if (!quiet) sameSockets.push(s === seen['net.server.socket']);
    connected();
  });
});
server.on('error', (e) => log('server error', e.code));
server.listen(0, '127.0.0.1');
log('after listen()');
server.on('listening', () => {
  log('listening');
  const port = server.address().port;
  const agent = new http.Agent({ keepAlive: false });
  const req = http.request({ port, host: '127.0.0.1', method: 'POST', path: '/posted', agent });
  log('after request()');
  req.on('error', (e) => log('client error', e.message));
  req.on('socket', (s) => {
    log('client: socket, same as published:', s === seen['net.client.socket']);
    s.on('error', () => {});
  });
  req.on('finish', () => log('client: request finish'));
  req.on('response', (res) => {
    log('client: response', res.statusCode);
    res.resume();
    res.on('end', () => log('client: response end'));
  });
  req.on('close', () => { log('client: close'); setImmediate(second, port, agent); });
  connection.then(() => {
    log('client: write');
    req.write('abc');
    log('client: end');
    req.end();
    log('client: after end');
  });
});

// Ended before its socket arrives: it starts once it has it.
function second(port, agent) {
  const req = http.get({ port, host: '127.0.0.1', path: '/got', agent }, (res) => {
    log('client: response', res.statusCode);
    res.resume();
  });
  log('client: after get()');
  req.on('error', (e) => log('client error', e.message));
  req.on('close', () => { log('client: close'); setImmediate(listens, port, agent); });
}

// A listen that fails, then one on no host (it reports at once).
function listens(port, agent) {
  const s2 = net.createServer();
  s2.on('error', (e) => {
    log('s2 error', e.code);
    const s3 = net.createServer();
    s3.on('error', (e) => log('s3 error', e.code));
    s3.listen(0, () => {
      log('s3 listening');
      s3.close(() => destroyed(port, agent));
    });
    log('after s3.listen()');
  });
  s2.listen({ port, host: '127.0.0.1', exclusive: true });
  log('after s2.listen()');
}

// Destroyed before it started.
function destroyed(port, agent) {
  quiet = true;
  const req = http.get({ port, host: '127.0.0.1', path: '/destroyed', agent });
  req.on('error', (e) => log('client: error', e.message));
  req.on('close', () => {
    log('client: close');
    server.close(() => log('closed; the connections were the sockets published:', sameSockets.join(' ')));
    server.closeAllConnections();
  });
  req.destroy(new Error('boom'));
}
