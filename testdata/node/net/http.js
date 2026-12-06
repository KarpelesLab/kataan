// node:http — server and client round trips: headers, bodies with a length
// or chunked (both ways), keep-alive reuse, HEAD / 204, pipelining and
// trailers on the wire, 100-continue, upgrade, errors, backpressure.
const http = require('http');
const net = require('net');

console.log('STATUS_CODES', http.STATUS_CODES[200], http.STATUS_CODES[404], http.STATUS_CODES[418]);
console.log('METHODS', http.METHODS.length, http.METHODS.includes('QUERY'), http.METHODS[0]);

const server = http.createServer((req, res) => {
  const parts = [];
  req.on('data', (d) => parts.push(d));
  req.on('end', () => {
    const body = Buffer.concat(parts).toString();
    if (req.url.startsWith('/echo')) {
      res.setHeader('Content-Type', 'text/plain');
      res.setHeader('Set-Cookie', ['a=1', 'b=2']);
      res.end(JSON.stringify({
        method: req.method, url: req.url, v: req.httpVersion, body,
        te: req.headers['transfer-encoding'] || null, cl: req.headers['content-length'] || null,
        custom: req.headers['x-custom'] || null, host: typeof req.headers.host,
        trailers: req.trailers,
      }));
    } else if (req.url === '/chunked') {
      res.writeHead(200, { 'X-Mode': 'chunked' });
      res.write('one,');
      setTimeout(() => { res.write('two,'); res.end('three'); }, 10);
    } else if (req.url === '/empty') {
      res.writeHead(204, 'Nothing');
      res.end();
    } else if (req.url === '/head') {
      res.setHeader('Content-Length', 5);
      res.end(req.method === 'HEAD' ? undefined : 'hello');
    } else if (req.url === '/headers-sent') {
      res.end('x');
      try { res.setHeader('A', 'b'); } catch (e) { errors.push(e.code + ': ' + e.message); }
    } else if (req.url === '/big') {
      let i = 0;
      const chunk = Buffer.alloc(32 * 1024, 'z');
      const go = () => {
        while (i < 128) {
          i++;
          if (!res.write(chunk)) { res.once('drain', go); return; }
        }
        res.end();
      };
      go();
    } else {
      res.statusCode = 404;
      res.statusMessage = 'Nope';
      res.end('missing ' + req.url);
    }
  });
});
const errors = [];

function listen(srv) {
  return new Promise((resolve) => srv.listen(0, '127.0.0.1', () => resolve(srv.address().port)));
}
function collect(res) {
  return new Promise((resolve) => {
    const parts = [];
    res.on('data', (d) => parts.push(d));
    res.on('end', () => resolve(Buffer.concat(parts).toString()));
  });
}
function request(opts, body, chunks) {
  return new Promise((resolve, reject) => {
    const req = http.request(opts, async (res) => {
      const text = await collect(res);
      resolve({ res, text, req });
    });
    req.on('error', reject);
    if (chunks) chunks.forEach((c) => req.write(c));
    req.end(body);
  });
}
// The raw bytes a server sends back for `text`, `Date` lines removed.
function raw(port, text) {
  return new Promise((resolve) => {
    const c = net.connect(port, '127.0.0.1', () => c.write(text));
    let d = '';
    c.setEncoding('latin1');
    c.on('data', (x) => { d += x; });
    c.on('close', () => resolve(d.replace(/Date: [^\r]*\r\n/g, 'Date: <date>\r\n')));
  });
}

(async () => {
  const port = await listen(server);
  const base = { host: '127.0.0.1', port };

  let r = await request({ ...base, path: '/echo', headers: { 'X-Custom': 'yes' } });
  console.log('GET', r.res.statusCode, r.res.statusMessage, r.res.httpVersion, r.res.headers['content-type'], r.res.headers['set-cookie'], r.res.headers['content-length'], r.res.headers.connection, r.res.headers['keep-alive']);
  console.log(' ', r.text);
  console.log(' raw header names', r.res.rawHeaders.filter((_, i) => i % 2 === 0).join(','));

  r = await request({ ...base, method: 'POST', path: '/echo' }, 'a body');
  console.log('POST with length', r.text);
  r = await request({ ...base, method: 'PUT', path: '/echo' }, 'c', ['a', 'b']);
  console.log('PUT chunked', r.text);

  r = await request({ ...base, path: '/chunked' });
  console.log('chunked response', r.res.headers['transfer-encoding'], r.res.headers['x-mode'], JSON.stringify(r.text));

  r = await request({ ...base, path: '/empty' });
  console.log('204', r.res.statusCode, r.res.statusMessage, JSON.stringify(r.text), r.res.headers['content-length'], r.res.headers['transfer-encoding']);
  r = await request({ ...base, method: 'HEAD', path: '/head' });
  console.log('HEAD', r.res.statusCode, r.res.headers['content-length'], JSON.stringify(r.text));
  r = await request({ ...base, path: '/nowhere' });
  console.log('404', r.res.statusCode, r.res.statusMessage, r.text);

  // Keep-alive: one socket for consecutive requests.
  const reused = [];
  const sockets = new Set();
  for (let i = 0; i < 3; i++) {
    r = await request({ ...base, path: '/echo' });
    reused.push(r.req.reusedSocket);
    sockets.add(r.res.socket);
  }
  console.log('keep-alive reused', reused.join(','), 'sockets', sockets.size);
  // agent: false asks for the connection to close.
  r = await request({ ...base, path: '/echo', agent: false });
  console.log('agent false', r.res.headers.connection);

  // Through a URL string, with http.get.
  r = await new Promise((resolve) => http.get(`http://127.0.0.1:${port}/echo?q=1`, async (res) => resolve({ res, text: await collect(res) })));
  console.log('http.get(url)', JSON.parse(r.text).url);

  // 100-continue.
  await new Promise((resolve) => {
    const req = http.request({ ...base, method: 'POST', path: '/echo', headers: { Expect: '100-continue' } }, async (res) => {
      console.log('after continue', JSON.parse(await collect(res)).body);
      resolve();
    });
    req.on('continue', () => { console.log('continue event'); req.end('sent after 100'); });
  });

  // On the wire: pipelined requests, a chunked request with trailers,
  // duplicate headers.
  console.log(JSON.stringify(await raw(port,
    'GET /head HTTP/1.1\r\nHost: x\r\n\r\n' +
    'POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nX-Custom: a\r\nX-Custom: b\r\n\r\n' +
    '3\r\nabc\r\n2;ext=1\r\nde\r\n0\r\nX-Trailer: t\r\n\r\n' +
    'GET /empty HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n')));
  console.log(JSON.stringify(await raw(port, 'GET /echo HTTP/1.0\r\n\r\n')));
  console.log(JSON.stringify(await raw(port, 'NOT HTTP\r\n\r\n')));

  // Errors.
  console.log('headers sent:', errors.length === 0 ? (await request({ ...base, path: '/headers-sent' }), errors[0]) : errors[0]);
  try { http.request({ ...base, headers: { 'Bad Name': 'x' } }); } catch (e) { console.log(e.name, e.code, e.message); }
  try { http.request({ ...base, method: 'G E T' }); } catch (e) { console.log(e.name, e.code, e.message); }
  try { new http.ServerResponse({ method: 'GET', httpVersionMajor: 1, httpVersionMinor: 1 }).writeHead(1000); } catch (e) { console.log(e.name, e.code, e.message); }

  // Response backpressure: a paused response stalls the server's writes.
  await new Promise((resolve) => {
    http.get({ ...base, path: '/big' }, (res) => {
      let n = 0, paused = false;
      res.on('data', (d) => {
        n += d.length;
        if (!paused && n > 256 * 1024) {
          paused = true;
          res.pause();
          setTimeout(() => res.resume(), 100);
        }
      });
      res.on('end', () => { console.log('big response', n, 'paused once', paused); resolve(); });
    });
  });

  // Upgrade.
  const up = http.createServer();
  up.on('upgrade', (req, socket, head) => {
    socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: echo\r\nConnection: Upgrade\r\n\r\nhello;' + head.toString());
    socket.on('data', (d) => socket.end('echo:' + d));
  });
  const upPort = await listen(up);
  await new Promise((resolve) => {
    const req = http.request({ host: '127.0.0.1', port: upPort, headers: { Connection: 'Upgrade', Upgrade: 'echo' } });
    req.on('upgrade', (res, socket, head) => {
      console.log('client upgrade', res.statusCode, res.headers.upgrade);
      // (What followed the 101 may come with it, as `head`, or after.)
      let d = head.toString();
      socket.on('data', (x) => { d += x; });
      socket.on('end', () => { console.log('upgraded stream', JSON.stringify(d)); resolve(); });
      socket.write('ping');
    });
    req.end();
  });
  up.close();

  // A refused connection.
  const probe = net.createServer();
  const freePort = await new Promise((resolve) => probe.listen(0, '127.0.0.1', () => { const p = probe.address().port; probe.close(() => resolve(p)); }));
  await new Promise((resolve) => {
    http.get({ host: '127.0.0.1', port: freePort }, () => console.log('unexpected response'))
      .on('error', (e) => { console.log('request error', e.code, e.syscall); })
      .on('close', () => { console.log('request close'); resolve(); });
  });

  // close() shuts idle keep-alive connections, so it finishes promptly.
  const t0 = Date.now();
  server.close(() => {
    console.log('server closed promptly', Date.now() - t0 < 2000);
    process.exit(0);
  });
})();
