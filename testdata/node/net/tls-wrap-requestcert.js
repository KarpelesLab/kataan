// A server-side TLSSocket wrapped around a plain socket
// (`new tls.TLSSocket(raw, { isServer: true, requestCert, ... })`): with no
// tls.Server behind it, Node never judges the client's certificate after the
// handshake — `authorized` stays false, `authorizationError` null, and the
// socket is not destroyed — while the certificate itself is asked for (and
// shown by getPeerCertificate) when `requestCert` is set; the handshake
// refuses a client without one only under an explicit
// `rejectUnauthorized: true`. Each case waits for both ends before printing.
// (Node's server also takes a certificate no CA it knows vouches for, with
// `authorized` false; Kataan's TLS stack refuses that handshake — not
// covered here.)
const tls = require('tls');
const net = require('net');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const read = (f) => fs.readFileSync(path.join(dir, f));
const ca = read('ca-cert.pem');
const clientCa = read('client-ca-cert.pem');
const clientKey = read('client-key.pem');
const clientCert = read('client-cert.pem');
const ctx = tls.createSecureContext({ key: read('key.pem'), cert: read('cert.pem'), ca: clientCa });

function wrapped(label, serverOpts, clientOpts) {
  return new Promise((resolve) => {
    const serverLog = [];
    const clientLog = [];
    let pending = 2;
    const done = () => {
      if (--pending) return;
      server.close();
      serverLog.forEach((l) => console.log(label, 'server:', l));
      clientLog.forEach((l) => console.log(label, 'client:', l));
      resolve();
    };
    const server = net.createServer((raw) => {
      raw.on('error', () => {});
      const t = new tls.TLSSocket(raw, { isServer: true, secureContext: ctx, ...serverOpts });
      t.on('secure', () => {
        const pc = t.getPeerCertificate();
        serverLog.push('secure authorized=' + t.authorized + ' authorizationError=' + t.authorizationError +
          ' peer=' + (pc && pc.subject ? pc.subject.CN : JSON.stringify(pc)));
      });
      let got = '';
      t.setEncoding('utf8');
      t.on('data', (d) => { got += d; });
      t.on('end', () => {
        serverLog.push('got ' + got + ' destroyed=' + t.destroyed);
        t.end('echo:' + got);
      });
      t.on('error', (e) => serverLog.push('error ' + (e.code || e.message)));
      t.on('close', done);
    });
    server.listen(0, '127.0.0.1', () => {
      const c = tls.connect({ port: server.address().port, host: '127.0.0.1', ca, servername: 'localhost', ...clientOpts }, () => {
        clientLog.push('secureConnect authorized=' + c.authorized);
        c.end('hi');
      });
      let reply = '';
      c.setEncoding('utf8');
      c.on('data', (d) => { reply += d; });
      // (A refused client sees the alert or its connection reset,
      // depending on timing.)
      c.on('error', (e) => { if (!clientOpts.quiet) clientLog.push('error ' + e.code); });
      c.on('close', () => {
        clientLog.push('reply ' + reply);
        clientLog.push('closed');
        done();
      });
    });
  });
}

(async () => {
  const asClient = { key: clientKey, cert: clientCert };
  await wrapped('no-request', {}, asClient);
  await wrapped('request-trusted', { requestCert: true }, asClient);
  await wrapped('request-none', { requestCert: true }, {});
  await wrapped('request-reject-false', { requestCert: true, rejectUnauthorized: false }, {});
  await wrapped('request-reject-none', { requestCert: true, rejectUnauthorized: true }, { quiet: true });
})();
