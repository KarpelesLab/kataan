// node:tls and node:https against a local server with a test CA
// (testdata/node/net/certs: a CA and a leaf for localhost / 127.0.0.1).
const tls = require('tls');
const https = require('https');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const key = fs.readFileSync(path.join(dir, 'key.pem'));
const cert = fs.readFileSync(path.join(dir, 'cert.pem'));
const ca = fs.readFileSync(path.join(dir, 'ca-cert.pem'));

console.log('defaults', tls.DEFAULT_MIN_VERSION, tls.DEFAULT_MAX_VERSION, typeof tls.createSecureContext, typeof tls.checkServerIdentity);

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

(async () => {
  const serverLog = [];
  const server = tls.createServer({ key, cert, ALPNProtocols: ['kataan-test'] }, (s) => {
    serverLog.push('server: secureConnection encrypted=' + s.encrypted + ' alpn=' + s.alpnProtocol + ' protocol=' + s.getProtocol());
    s.setEncoding('utf8');
    let got = '';
    s.on('data', (d) => { got += d; });
    s.on('end', () => s.end('echo[' + got + ']'));
  });
  server.on('tlsClientError', (e) => serverLog.push('server: tlsClientError'));
  const port = await listen(server);

  const connect = (opts, send) => new Promise((resolve) => {
    const c = tls.connect({ port, host: '127.0.0.1', ...opts }, () => {
      const pc = c.getPeerCertificate();
      console.log('secureConnect authorized=' + c.authorized, 'protocol=' + c.getProtocol(), 'alpn=' + c.alpnProtocol, 'encrypted=' + c.encrypted);
      console.log('  peer', pc.subject.CN, '/', pc.issuer.CN, '/', pc.subjectaltname, '/', /^([0-9A-F]{2}:){31}[0-9A-F]{2}$/.test(pc.fingerprint256), Buffer.isBuffer(pc.raw));
      c.end(send);
    });
    let reply = '';
    c.setEncoding('utf8');
    c.on('data', (d) => { reply += d; });
    c.on('error', (e) => console.log('client error', e.code, e.message));
    c.on('close', () => { if (reply) console.log('  reply', reply); resolve(); });
  });

  await connect({ ca, ALPNProtocols: ['kataan-test'] }, 'ping');
  await connect({ ca, servername: 'localhost' }, 'by name');
  // Large payload both ways through the TLS records.
  await new Promise((resolve) => {
    const c = tls.connect({ port, host: '127.0.0.1', ca }, () => c.end('x'.repeat(200000)));
    let n = 0;
    c.on('data', (d) => { n += d.length; });
    c.on('close', () => { console.log('large echo', n); resolve(); });
  });
  // Verification failures.
  await connect({}, 'untrusted');
  await connect({ ca, servername: 'example.com' }, 'wrong name');
  await connect({ ca: cert }, 'leaf as ca');
  // Not checked at all.
  await connect({ rejectUnauthorized: false }, 'unchecked');

  // https: a server and requests through the https agent.
  const hs = https.createServer({ key, cert }, (req, res) => {
    let body = '';
    req.on('data', (d) => { body += d; });
    req.on('end', () => {
      res.setHeader('Content-Type', 'application/json');
      res.end(JSON.stringify({ method: req.method, url: req.url, body, secure: req.socket.encrypted === true }));
    });
  });
  const hport = await listen(hs);
  const call = (opts, body) => new Promise((resolve) => {
    const req = https.request({ host: 'localhost', port: hport, ca, ...opts }, (res) => {
      let d = '';
      res.on('data', (x) => { d += x; });
      res.on('end', () => resolve([res.statusCode, res.headers['content-type'], d, req.reusedSocket]));
    });
    req.on('error', (e) => resolve(['error', e.code]));
    req.end(body);
  });
  console.log('https GET', JSON.stringify(await call({ path: '/a?b=c' })));
  console.log('https POST', JSON.stringify(await call({ method: 'POST', path: '/post' }, 'payload')));
  console.log('https again', JSON.stringify(await call({ path: '/again' })));
  console.log('https untrusted', JSON.stringify(await call({ path: '/x', ca: undefined, agent: false })));
  await new Promise((resolve) => https.get(`https://localhost:${hport}/url`, { ca }, (res) => {
    let d = '';
    res.on('data', (x) => { d += x; });
    res.on('end', () => { console.log('https.get(url)', res.statusCode, JSON.parse(d).url); resolve(); });
  }));

  hs.close();
  server.close(() => {
    serverLog.sort().forEach((l) => console.log(l));
    console.log('done');
  });
})();
