// fetch's `undici:*` diagnostics channels, as an APM tool reads them: the
// request's origin / method / path / headers (and `addHeader` reaching the
// server), the response's status and headers, the trailers, a redirect hop
// as a request of its own, and a refused connection's error. (Ports are
// masked; the connection-level `undici:client:*Connect*` channels are left
// out.)
'use strict';
const dc = require('diagnostics_channel');
const http = require('http');

let port = 0;
const mask = (s) => String(s).split(':' + port).join(':PORT');
const pairs = (list) => {
  const out = {};
  for (let i = 0; i < list.length; i += 2) out[String(list[i]).toLowerCase()] = String(list[i + 1]);
  return out;
};
const seen = new Set();
const names = ['undici:request:create', 'undici:client:sendHeaders', 'undici:request:bodySent',
  'undici:request:headers', 'undici:request:trailers', 'undici:request:error'];
for (const name of names) {
  dc.subscribe(name, (msg) => {
    const r = msg.request;
    seen.add(r);
    const h = pairs(r.headers);
    let line = name + ' ' + r.method + ' ' + mask(r.origin) + r.path +
      ' x-a=' + h['x-a'] + ' completed=' + r.completed + ' aborted=' + r.aborted;
    if (name === 'undici:request:create') {
      line += ' addHeader=' + typeof r.addHeader + ' idempotent=' + r.idempotent;
      if (r.path === '/inject') r.addHeader('x-injected', 'yes');
    }
    if (name === 'undici:client:sendHeaders') {
      line += ' head=' + JSON.stringify(mask(msg.headers.split('\r\n')[0])) +
        ' hasXa=' + /\r\nx-a: b\r\n/.test(msg.headers) + ' socket=' + typeof msg.socket;
    }
    if (msg.response) {
      const rh = pairs(msg.response.headers);
      line += ' status=' + msg.response.statusCode + ' ' + msg.response.statusText +
        ' x-test=' + rh['x-test'] + ' buffers=' + Buffer.isBuffer(msg.response.headers[0]);
    }
    if (msg.trailers) line += ' trailers=' + msg.trailers.length;
    if (msg.error) line += ' error=' + (msg.error instanceof Error);
    console.log(line);
  });
}

const srv = http.createServer((req, res) => {
  req.resume();
  req.on('end', () => {
    if (req.url === '/redir') {
      res.writeHead(302, { location: '/inject' });
      res.end('moved');
      return;
    }
    res.setHeader('x-test', 'yes');
    res.end(req.method + ' ' + req.url + ' injected=' + req.headers['x-injected']);
  });
});
srv.on('error', (e) => console.log('server error', e.code));
srv.listen(0, '127.0.0.1', async () => {
  port = srv.address().port;
  const base = 'http://127.0.0.1:' + port;
  console.log('--- POST');
  let r = await fetch(base + '/path?q=1', { method: 'POST', body: 'abc', headers: { 'x-a': 'b' } });
  console.log(r.status, await r.text());
  console.log('--- redirect');
  r = await fetch(base + '/redir', { headers: { 'x-a': 'b' } });
  console.log(r.status, r.redirected, await r.text());
  srv.close();
  // A port nothing listens on any more.
  const s2 = http.createServer();
  s2.on('error', (e) => console.log('server error', e.code));
  s2.listen(0, '127.0.0.1', () => {
    port = s2.address().port;
    s2.close(async () => {
      console.log('--- refused');
      try {
        await fetch('http://127.0.0.1:' + port + '/x');
      } catch (e) {
        console.log(e.name, e.message);
      }
      console.log('distinct requests', seen.size);
    });
  });
});
