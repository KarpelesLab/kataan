// node:tls key exchange: the group two ends agree on by default (OpenSSL's
// list, x25519 first, no post-quantum hybrid in Node 22) and with
// `ecdhCurve` on either end (a server preferring a group the client did
// not share a key for asks for it), as getEphemeralKeyInfo() reports it,
// under TLS 1.3 and TLS 1.2.
const tls = require('tls');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const key = fs.readFileSync(path.join(dir, 'key.pem'));
const cert = fs.readFileSync(path.join(dir, 'cert.pem'));
const ca = fs.readFileSync(path.join(dir, 'ca-cert.pem'));

function session(label, serverOpts, clientOpts) {
  return new Promise((resolve) => {
    const log = [];
    const clientLog = [];
    let pending = 2;
    const done = () => {
      if (--pending) return;
      server.close();
      log.concat(clientLog).forEach((l) => console.log(label, l));
      resolve();
    };
    const server = tls.createServer({ key, cert, ...serverOpts }, (s) => {
      log.push('server ephemeral ' + JSON.stringify(s.getEphemeralKeyInfo()));
      s.on('close', done);
      s.resume();
      s.on('end', () => s.end());
    });
    server.on('tlsClientError', (e) => { log.push('server tlsClientError'); done(); });
    server.listen(0, '127.0.0.1', () => {
      const c = tls.connect({ port: server.address().port, host: '127.0.0.1', servername: 'localhost', ca, ...clientOpts }, () => {
        clientLog.push('client ' + c.getProtocol() + ' ' + JSON.stringify(c.getEphemeralKeyInfo()));
        c.end();
      });
      c.on('error', () => clientLog.push('client error'));
      c.resume();
      c.on('close', done);
    });
  });
}

(async () => {
  console.log('DEFAULT_ECDH_CURVE', tls.DEFAULT_ECDH_CURVE);
  await session('default', {}, {});
  await session('auto', { ecdhCurve: 'auto' }, { ecdhCurve: 'auto' });
  await session('client P-256 first', {}, { ecdhCurve: 'P-256:X25519' });
  await session('client prime256v1', {}, { ecdhCurve: 'prime256v1' });
  await session('server P-384', { ecdhCurve: 'P-384' }, {});
  await session('both P-521', { ecdhCurve: 'P-521' }, { ecdhCurve: 'secp521r1' });
  await session('client ffdhe2048', {}, { ecdhCurve: 'ffdhe2048' });
  await session('server ffdhe3072', { ecdhCurve: 'ffdhe3072' }, {});
  await session('no common group', { ecdhCurve: 'P-384' }, { ecdhCurve: 'P-256' });
  await session('tls1.2 default', { maxVersion: 'TLSv1.2' }, {});
  await session('tls1.2 client P-256', { maxVersion: 'TLSv1.2' }, { ecdhCurve: 'P-256' });
  console.log('done');
})();
