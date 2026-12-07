// node:tls session and certificate details: getPeerCertificate(detailed)
// (RSA and EC keys, the issuer chain up to a self-signed root),
// getCertificate, getX509Certificate / getPeerX509Certificate, getCipher /
// getProtocol / getEphemeralKeyInfo, exportKeyingMaterial (both ends derive
// the same bytes), renegotiate under TLS 1.3, a server's getSession, the
// minVersion / maxVersion / ecdhCurve / ciphers options, and encrypted PEM
// keys (PKCS#8 PBES2 and Proc-Type: 4,ENCRYPTED) with `passphrase`.
// Certificates in certs/ (gen-client-certs.sh, gen-rsa-certs.sh). Each case
// waits for both ends before printing, so the output does not depend on
// which side's events come first.
const tls = require('tls');
const net = require('net');
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const read = (f) => fs.readFileSync(path.join(dir, f));
const key = read('key.pem');
const cert = read('cert.pem');
const ca = read('ca-cert.pem');
const rsaCa = read('rsa-ca-cert.pem');
const rsaCert = read('rsa-cert.pem');
const rsaKeyPkcs8 = read('rsa-key-pkcs8-enc.pem');
const rsaKeyTrad = read('rsa-key-trad-enc.pem');
const ecKeyTrad = read('key-trad-enc.pem');
const clientCa = read('client-ca-cert.pem');
const clientKey = read('client-key.pem');
const clientCert = read('client-cert.pem');

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

// A certificate object as lines: Buffers as hex, names flattened, the
// issuer chain by depth (a self-signed root points at itself).
function dump(log, prefix, c, depth = 0) {
  const seen = [];
  for (let d = 0; c && d < 5; d++) {
    seen.push(c);
    log.push(`${prefix}[${d}] keys ${Object.keys(c).join(',')}`);
    for (const [k, v] of Object.entries(c)) {
      if (k === 'issuerCertificate') continue;
      let s;
      if (Buffer.isBuffer(v)) s = 'Buffer ' + v.toString('hex');
      else if (v && typeof v === 'object') s = (Object.getPrototypeOf(v) === null ? '[null proto] ' : '') + JSON.stringify(v);
      else s = JSON.stringify(v);
      log.push(`${prefix}[${d}] ${k} ${s}`);
    }
    const next = c.issuerCertificate;
    if (next === undefined) { log.push(`${prefix}[${d}] no issuerCertificate`); break; }
    if (seen.includes(next)) { log.push(`${prefix}[${d}] issuerCertificate is [${seen.indexOf(next)}]`); break; }
    c = next;
  }
}

// One connection; `inspect(side, socket, log)` runs on each end once secure.
// The client sends its exported keying material; the server compares it.
function session(label, serverOpts, clientOpts) {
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
    const server = tls.createServer(serverOpts, (s) => {
      common(serverLog, s);
      serverLog.push('authorized ' + s.authorized + ' ' + s.authorizationError);
      const sess = s.getSession();
      serverLog.push('getSession ' + Buffer.isBuffer(sess) + ' ' + (sess && sess.length > 0));
      const mine = s.exportKeyingMaterial(32, 'EXPERIMENTAL-kataan', Buffer.from('ctx')).toString('hex');
      let got = '';
      s.setEncoding('utf8');
      s.on('data', (d) => { got += d; });
      s.on('end', () => {
        serverLog.push('ekm matches client ' + (got === mine));
        s.end();
      });
      s.on('close', done);
    });
    server.on('tlsClientError', (e) => { serverLog.push('tlsClientError ' + e.code); done(); });
    listen(server).then((port) => {
      const c = tls.connect({ port, host: '127.0.0.1', servername: 'localhost', ...clientOpts }, () => {
        common(clientLog, c);
        const ekm = c.exportKeyingMaterial(32, 'EXPERIMENTAL-kataan', Buffer.from('ctx'));
        clientLog.push('ekm ' + Buffer.isBuffer(ekm) + ' ' + ekm.length);
        const other = c.exportKeyingMaterial(32, 'EXPERIMENTAL-other');
        clientLog.push('ekm other label differs ' + !other.equals(ekm));
        c.end(ekm.toString('hex'));
      });
      try {
        c.exportKeyingMaterial(8, 'early');
      } catch (e) {
        clientLog.push('ekm before handshake ' + e.code + ' ' + e.message);
      }
      c.on('error', (e) => clientLog.push('error ' + e.code));
      c.resume();
      c.on('close', done);
    });
  });
}

function common(log, s) {
  log.push('protocol ' + s.getProtocol());
  log.push('cipher ' + JSON.stringify(s.getCipher()));
  log.push('ephemeral ' + JSON.stringify(s.getEphemeralKeyInfo()));
  dump(log, 'peer', s.getPeerCertificate(true));
  const brief = s.getPeerCertificate();
  log.push('brief keys ' + Object.keys(brief).join(',') + ' issuerCertificate ' + ('issuerCertificate' in brief));
  const own = s.getCertificate();
  log.push('own ' + (own.subject ? own.subject.CN + ' ' + own.fingerprint256 : JSON.stringify(own)));
  const x = s.getX509Certificate();
  const px = s.getPeerX509Certificate();
  log.push('x509 ' + (x instanceof crypto.X509Certificate) + ' ' + (x && x.subject.replace(/\n/g, '/')));
  log.push('peer x509 ' + (px instanceof crypto.X509Certificate) + ' ' + (px && px.subject.replace(/\n/g, '/')) +
    ' ' + (px && px.raw.equals(brief.raw)));
  for (const args of [[], [16], [16, 'x', 'ctx']]) {
    try {
      s.exportKeyingMaterial(...args);
    } catch (e) {
      log.push('ekm(' + args.length + ' args) ' + e.code + ' ' + e.message);
    }
  }
  if (s.getProtocol() === 'TLSv1.3') {
    for (const args of [[1], [{}, 1]]) {
      try {
        s.renegotiate(...args);
      } catch (e) {
        log.push('renegotiate throws ' + e.code + ' ' + e.message);
      }
    }
    const r = s.renegotiate({}, (e) => log.push('renegotiate callback ' + e.code + ' ' + e.message));
    log.push('renegotiate ' + r);
  }
}

(async () => {
  // Encrypted private keys.
  for (const [what, opts] of [
    ['pkcs8 pbes2', { key: rsaKeyPkcs8, cert: rsaCert, passphrase: 'kataan' }],
    ['pkcs8 pbes2 wrong passphrase', { key: rsaKeyPkcs8, cert: rsaCert, passphrase: 'nope' }],
    ['pkcs8 pbes2 no passphrase', { key: rsaKeyPkcs8, cert: rsaCert }],
    ['traditional rsa', { key: rsaKeyTrad, cert: rsaCert, passphrase: 'kataan' }],
    ['traditional rsa wrong passphrase', { key: rsaKeyTrad, cert: rsaCert, passphrase: 'nope' }],
    ['traditional ec', { key: ecKeyTrad, cert, passphrase: 'kataan' }],
    ['traditional ec no passphrase', { key: ecKeyTrad, cert }],
    ['key list passphrase', { key: [{ pem: ecKeyTrad, passphrase: 'kataan' }], cert }],
    ['key list outer passphrase', { key: [{ pem: ecKeyTrad }], cert, passphrase: 'kataan' }],
    ['plain key with passphrase', { key, cert, passphrase: 'unused' }],
    ['bad minVersion', { minVersion: 'TLSv1.4' }],
    ['bad maxVersion', { maxVersion: 'SSLv3' }],
    ['bad ecdhCurve', { ecdhCurve: 'nope' }],
    ['bad ciphers', { ciphers: 'NOPE' }],
    ['good tuning', { minVersion: 'TLSv1.2', maxVersion: 'TLSv1.3', ecdhCurve: 'X25519:P-256', ciphers: 'ECDHE-RSA-AES128-GCM-SHA256:TLS_AES_128_GCM_SHA256' }],
  ]) {
    try {
      tls.createSecureContext(opts);
      console.log(what, 'ok');
    } catch (e) {
      console.log(what, 'throws', e.name, e.code, e.message, e.library, e.reason);
    }
  }

  // RSA server (encrypted key) asking for a client certificate, TLS 1.3.
  await session('rsa13', {
    key: rsaKeyPkcs8, passphrase: 'kataan', cert: rsaCert, requestCert: true, ca: clientCa, ecdhCurve: 'X25519',
  }, { ca: rsaCa, key: clientKey, cert: clientCert, ecdhCurve: 'X25519' });

  // EC server, TLS 1.2, a chosen suite (purecrypto picks TLS 1.2 curves
  // itself, so none is chosen); a client without a
  // certificate.
  await session('ec12', {
    key: ecKeyTrad, passphrase: 'kataan', cert, maxVersion: 'TLSv1.2',
  }, { ca, ciphers: 'ECDHE-ECDSA-AES256-GCM-SHA384' });

  // An unverified server: the chain stops at the leaf it sent.
  await session('unverified', { key, cert, ecdhCurve: 'P-384' }, { rejectUnauthorized: false, ecdhCurve: 'P-384' });

  // TLS over connected sockets on both ends (the engines on the loop
  // thread): a STARTTLS-style server TLSSocket and tls.connect({ socket }).
  await new Promise((resolve) => {
    const log = [];
    let pending = 2;
    const done = () => {
      if (--pending) return;
      server.close();
      log.forEach((l) => console.log('wrapped', l));
      resolve();
    };
    const secureContext = tls.createSecureContext({ key: rsaKeyTrad, passphrase: 'kataan', cert: rsaCert, ecdhCurve: 'X25519' });
    const server = net.createServer((raw) => {
      const s = new tls.TLSSocket(raw, { isServer: true, secureContext });
      s.on('secure', () => {
        const mine = s.exportKeyingMaterial(20, 'EXPERIMENTAL-wrap').toString('hex');
        const own = s.getCertificate();
        log.push('server own ' + own.subject.CN + ' ' + own.bits + ' x509 ' + (s.getX509Certificate() instanceof crypto.X509Certificate) +
          ' ephemeral ' + JSON.stringify(s.getEphemeralKeyInfo()) + ' session ' + Buffer.isBuffer(s.getSession()));
        let got = '';
        s.setEncoding('utf8');
        s.on('data', (d) => { got += d; });
        s.on('end', () => {
          log.push('server ekm matches client ' + (got === mine) + ' ' + mine.length);
          s.end();
        });
      });
      s.on('close', done);
    });
    listen(server).then((port) => {
      const raw = net.connect(port, '127.0.0.1', () => {
        const c = tls.connect({ socket: raw, servername: 'localhost', ca: rsaCa, ecdhCurve: 'X25519' }, () => {
          log.push('client protocol ' + c.getProtocol() + ' ephemeral ' + JSON.stringify(c.getEphemeralKeyInfo()));
          const pc = c.getPeerCertificate(true);
          log.push('client peer ' + pc.subject.CN + ' bits ' + pc.bits + ' exponent ' + pc.exponent + ' issuer ' +
            pc.issuerCertificate.subject.CN + ' root loops ' + (pc.issuerCertificate.issuerCertificate === pc.issuerCertificate));
          c.end(c.exportKeyingMaterial(20, 'EXPERIMENTAL-wrap').toString('hex'));
        });
        c.on('error', (e) => log.push('error ' + e.code));
        c.resume();
        c.on('close', done);
      });
    });
  });
  console.log('done');
})();
