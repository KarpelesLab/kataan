// node:tls client certificates (requestCert / rejectUnauthorized / ca on the
// server, key + cert on the client), PKCS#12 identities, session
// resumption, and tls.rootCertificates. Certificates in certs/ (see
// gen-client-certs.sh): the server's test CA and leaf, a client CA and a
// client leaf it signed, and a self-signed "rogue" client certificate.
// Each case waits for both ends before printing, so the output does not
// depend on which side's events come first.
const tls = require('tls');
const https = require('https');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const read = (f) => fs.readFileSync(path.join(dir, f));
const key = read('key.pem');
const cert = read('cert.pem');
const ca = read('ca-cert.pem');
const clientCa = read('client-ca-cert.pem');
const clientKey = read('client-key.pem');
const clientCert = read('client-cert.pem');
const rogueKey = read('rogue-key.pem');
const rogueCert = read('rogue-cert.pem');
const pfx = read('server.pfx');

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

// One connection to a fresh server: resolves once the client has closed and
// the server has either served it (`secureConnection`, then its socket
// closed) or refused it (`tlsClientError`).
function mtls(label, serverOpts, clientOpts) {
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
    const server = tls.createServer({ key, cert, ...serverOpts }, (s) => {
      const pc = s.getPeerCertificate();
      serverLog.push('secureConnection authorized=' + s.authorized + ' authorizationError=' + s.authorizationError +
        ' peer=' + (pc.subject ? pc.subject.CN + ' / ' + pc.issuer.CN : JSON.stringify(pc)));
      s.on('close', done);
      s.end('hello ' + (pc.subject ? pc.subject.CN : 'anonymous'));
    });
    server.on('tlsClientError', (e) => {
      serverLog.push('tlsClientError ' + (clientOpts.quiet ? '' : e.code));
      done();
    });
    listen(server).then((port) => {
      const c = tls.connect({ port, host: '127.0.0.1', ca, ...clientOpts }, () => {
        clientLog.push('secureConnect authorized=' + c.authorized);
      });
      let reply = '';
      c.setEncoding('utf8');
      c.on('data', (d) => { reply += d; });
      // (A refused client sees its connection reset or closed, depending on
      // timing: only the TLS alert of a missing certificate is certain.)
      c.on('error', (e) => { if (!clientOpts.quiet) clientLog.push('error ' + e.code); });
      c.on('close', () => {
        if (reply) clientLog.push('reply ' + reply);
        clientLog.push('closed');
        done();
      });
    });
  });
}

(async () => {
  const roots = tls.rootCertificates;
  console.log('rootCertificates', Array.isArray(roots), roots.length > 100, Object.isFrozen(roots), roots === tls.rootCertificates,
    roots.every((p) => p.startsWith('-----BEGIN CERTIFICATE-----\n') && p.endsWith('\n-----END CERTIFICATE-----')));

  const want = { requestCert: true, ca: clientCa };
  const asClient = { key: clientKey, cert: clientCert };
  await mtls('trusted', want, asClient);
  await mtls('trusted-context', want, { secureContext: tls.createSecureContext({ key: clientKey, cert: clientCert, ca }) });
  await mtls('no-cert-allowed', { ...want, rejectUnauthorized: false }, {});
  await mtls('no-cert-refused', want, {});
  await mtls('rogue-refused', want, { key: rogueKey, cert: rogueCert, quiet: true });
  await mtls('not-requested', { ca: clientCa }, asClient);
  await mtls('pfx', { key: undefined, cert: undefined, pfx, passphrase: 'kataan' }, {});
  await mtls('pfx-list', { key: undefined, cert: undefined, pfx: [{ buf: pfx, passphrase: 'kataan' }] }, {});

  for (const [what, opts] of [
    ['wrong passphrase', { pfx, passphrase: 'nope' }],
    ['no passphrase', { pfx }],
    ['client key mismatch', { key: rogueKey, cert: clientCert }],
  ]) {
    try {
      tls.createSecureContext(opts);
      console.log(what, 'accepted');
    } catch (e) {
      console.log(what, 'throws', e.code, e.message.includes('mac verify failure') || e.message.includes('key values mismatch'));
    }
  }

  // https with a client certificate.
  const hs = https.createServer({ key, cert, requestCert: true, ca: clientCa }, (req, res) => {
    res.end(JSON.stringify({ authorized: req.socket.authorized, cn: req.socket.getPeerCertificate().subject.CN }));
  });
  const hport = await listen(hs);
  await new Promise((resolve) => {
    https.get({ host: 'localhost', port: hport, path: '/', ca, key: clientKey, cert: clientCert, agent: false }, (res) => {
      let d = '';
      res.on('data', (x) => { d += x; });
      res.on('end', () => { console.log('https mTLS', res.statusCode, d); resolve(); });
    }).on('error', (e) => { console.log('https mTLS error', e.code); resolve(); });
  });
  hs.close();

  // Session resumption: a ticket from the first connection resumes the
  // second; one that names nothing is a full handshake.
  const serverReuse = [];
  const rs = tls.createServer({ key, cert }, (s) => {
    serverReuse.push(s.isSessionReused());
    s.resume();
    s.on('end', () => s.end('bye'));
  });
  const rport = await listen(rs);
  const visit = (session, waitForTicket) => new Promise((resolve) => {
    let ticket = null;
    let secured = false;
    const c = tls.connect({ port: rport, host: '127.0.0.1', ca, servername: 'localhost', session }, () => {
      secured = true;
      const pc = c.getPeerCertificate();
      console.log('  secureConnect reused=' + c.isSessionReused(), 'authorized=' + c.authorized,
        'peer=' + (pc.subject ? pc.subject.CN : JSON.stringify(pc)), 'protocol=' + c.getProtocol());
      if (!waitForTicket || ticket) c.end();
    });
    c.once('session', (s) => {
      ticket = s;
      if (waitForTicket) {
        console.log('  session', Buffer.isBuffer(s), s.length > 0);
        if (secured) c.end();
      }
    });
    c.resume();
    c.on('error', (e) => console.log('  error', e.code));
    c.on('close', () => resolve(ticket));
  });
  console.log('first visit');
  const ticket = await visit(undefined, true);
  console.log('second visit');
  await visit(ticket, false);
  console.log('unknown session');
  await visit(Buffer.from('not a session'), false);
  console.log('server isSessionReused', JSON.stringify(serverReuse), 'ticket keys', rs.getTicketKeys().length);
  rs.close();
  console.log('done');
})();
