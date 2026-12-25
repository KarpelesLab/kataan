// HTTP/1.1 framing and header-injection guards, as Node's (llhttp strict
// mode): bare LF / lone CR line endings, Transfer-Encoding with
// Content-Length, obs-fold, control characters in values, chunk-size
// overflow, unbounded trailers / chunk ends, on both the server and the
// client parser; request paths with chars past U+00FF, a statusMessage or
// early hints carrying CR / LF.
'use strict';
const http = require('http');
const net = require('net');

function raw(port, data, wait) {
  return new Promise((resolve) => {
    const s = net.connect(port, '127.0.0.1', () => s.write(data));
    let out = '';
    // A 200 keeps the connection open: end once its body is all here (the
    // server's replies carry Content-Length); the timer only bounds a hang.
    s.on('data', (d) => {
      out += d;
      const head = out.indexOf('\r\n\r\n');
      const m = head >= 0 && /\r\ncontent-length: *(\d+)/i.exec(out.slice(0, head));
      if (m && Buffer.byteLength(out.slice(head + 4)) >= +m[1]) s.destroy();
    });
    s.on('error', () => {});
    const t = setTimeout(() => s.destroy(), wait || 5000);
    s.on('close', () => { clearTimeout(t); resolve(out.split('\r\n')[0] + ' | ' + (out.split('\r\n\r\n')[1] || '')); });
  });
}

const serverCases = [
  ['bare LF everywhere', 'GET / HTTP/1.1\nHost: x\n\n'],
  ['bare LF after request line', 'GET / HTTP/1.1\nHost: x\r\n\r\n'],
  ['bare LF after header', 'GET / HTTP/1.1\r\nHost: x\n\r\n'],
  ['bare LF ending head', 'GET / HTTP/1.1\r\nHost: x\r\n\n'],
  ['lone CR in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\rb\r\n\r\n'],
  ['TE with CL', 'POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n'],
  ['obs-fold', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\r\n b\r\n\r\n'],
  ['NUL in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\u0000b\r\n\r\n'],
  ['CTL in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\u0001b\r\n\r\n'],
  ['DEL in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\u007fb\r\n\r\n'],
  ['latin1 in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\u00e9b\r\n\r\n'],
  ['tab in value', 'GET / HTTP/1.1\r\nHost: x\r\nX-A: a\tb\r\n\r\n'],
  ['leading CRLF', '\r\nGET / HTTP/1.1\r\nHost: x\r\n\r\n'],
  ['chunk size with leading zeros', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n00000000000000001\r\na\r\n0\r\n\r\n'],
  ['chunk size overflow', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n10000000000000000\r\na\r\n0\r\n\r\n'],
  ['chunk size bare LF', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\na\r\n0\r\n\r\n'],
  ['chunk data bare LF', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\n0\r\n\r\n'],
  ['chunk end garbage', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\naxxxxxxxxxxxxxxxxxxxxxxxx'],
  ['trailers', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nX-T: 1\r\nX-U: 2\r\n\r\n'],
  ['trailer bare LF', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nX-T: 1\n\r\n'],
  ['trailers end bare LF', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\n\n'],
  ['CTL in trailer', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nX-T: a\u0001\r\n\r\n'],
  ['oversized trailers', 'POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nX-T: ' + 'a'.repeat(20000)],
];

const responseCases = [
  ['well-formed', 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nhi'],
  ['chunked with trailer', 'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nX-T: 1\r\n\r\n'],
  ['no reason phrase', 'HTTP/1.1 200\r\nContent-Length: 2\r\n\r\nhi'],
  ['bare LF everywhere', 'HTTP/1.1 200 OK\nContent-Length: 2\n\nhi'],
  ['bare LF after header', 'HTTP/1.1 200 OK\r\nContent-Length: 2\n\r\nhi'],
  ['TE with CL', 'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n'],
  ['obs-fold', 'HTTP/1.1 200 OK\r\nX-A: a\r\n b\r\nContent-Length: 2\r\n\r\nhi'],
  ['CTL in value', 'HTTP/1.1 200 OK\r\nX-A: a\u0001\r\nContent-Length: 2\r\n\r\nhi'],
  ['chunk size bare LF', 'HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\nhi\r\n0\r\n\r\n'],
];

function clientCase(name, data) {
  return new Promise((resolve) => {
    const srv = net.createServer((s) => { s.on('data', () => s.end(data)); s.on('error', () => {}); });
    srv.listen(0, '127.0.0.1', () => {
      const req = http.get({ port: srv.address().port, host: '127.0.0.1' }, (res) => {
        let b = '';
        res.on('data', (d) => { b += d; });
        res.on('end', () => {
          console.log('  ' + name + ': ok', res.statusCode, JSON.stringify(res.statusMessage), JSON.stringify(res.headers['x-a']), b, JSON.stringify(res.trailers));
          srv.close(); resolve();
        });
      });
      req.on('error', (e) => { console.log('  ' + name + ': error', e.code, e.message); srv.close(); resolve(); });
    });
  });
}

function tryIt(label, fn) {
  try { fn(); console.log('  ' + label + ': no throw'); } catch (e) { console.log('  ' + label + ':', e.name, e.code, e.message); }
}

const srv = http.createServer((req, res) => {
  if (req.url === '/status') {
    tryIt('statusMessage CRLF', () => res.writeHead(200, 'OK\r\nSet-Cookie: x=1'));
    res.statusMessage = 'Fine\nX: y';
    tryIt('statusMessage property LF', () => res.writeHead(200));
    res.statusMessage = 'Fine\u00e9';
    tryIt('statusMessage latin1', () => res.writeHead(200));
    res.end('s');
    return;
  }
  if (req.url === '/hints') {
    tryIt('hint value CRLF', () => res.writeEarlyHints({ link: '</a.css>; rel=preload', 'x-a': 'b\r\nSet-Cookie: x=1' }));
    tryIt('hint link CRLF', () => res.writeEarlyHints({ link: '</a.css>; rel=preload\r\nSet-Cookie: x=1' }));
    tryIt('hint bad name', () => res.writeEarlyHints({ link: '</a.css>; rel=preload', 'x a': 'b' }));
    res.end('h');
    return;
  }
  let n = 0;
  req.on('data', (d) => { n += d.length; });
  req.on('end', () => res.end('ok ' + n + ' ' + JSON.stringify(req.headers['x-a']) + ' ' + JSON.stringify(req.trailers)));
});
srv.on('clientError', (err, sock) => {
  console.log('  clientError', err.code, err.reason);
  sock.end('HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n');
});
srv.listen(0, '127.0.0.1', async () => {
  const port = srv.address().port;
  console.log('server parser');
  for (const [name, data] of serverCases) {
    console.log(' ' + name);
    console.log('  ->', JSON.stringify(await raw(port, data)));
  }
  console.log('client parser');
  for (const [name, data] of responseCases) await clientCase(name, data);
  console.log('outgoing request path');
  for (const p of ['/\u010d\u010aX-Injected: 1', '/a b', '/\u0100', '/caf\u00e9', '/ok?x=1']) {
    tryIt(JSON.stringify(p), () => { const r = http.request({ port, host: '127.0.0.1', path: p }); r.on('error', () => {}); r.destroy(); });
  }
  console.log('status line and early hints');
  await new Promise((r) => http.get({ port, host: '127.0.0.1', path: '/status' }, (res) => {
    console.log('  status', res.statusCode, JSON.stringify(res.statusMessage), JSON.stringify(res.headers['set-cookie']));
    res.resume(); res.on('end', r);
  }));
  await new Promise((r) => http.get({ port, host: '127.0.0.1', path: '/hints' }, (res) => {
    console.log('  hints', res.statusCode, JSON.stringify(res.headers['set-cookie']));
    res.resume(); res.on('end', r);
  }));
  srv.close();
});
