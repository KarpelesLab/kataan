// node:tls with the post-quantum hybrid X25519MLKEM768 named in
// `ecdhCurve` (Node 22 refuses the name; the .expected is recorded from
// Node 24, whose OpenSSL 3.5 has it): getEphemeralKeyInfo() reports
// `{ type: 'TLSGroup', name }`, and an end that does not name it falls back
// to a classic group or fails.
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
      s.on('close', done);
      s.resume();
      s.on('end', () => s.end());
    });
    server.on('tlsClientError', () => { log.push('server tlsClientError'); done(); });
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
  const pq = 'X25519MLKEM768';
  await session('both', { ecdhCurve: pq }, { ecdhCurve: pq });
  await session('both with fallback', { ecdhCurve: pq + ':X25519' }, { ecdhCurve: pq + ':X25519' });
  await session('client offers both', { ecdhCurve: 'X25519' }, { ecdhCurve: pq + ':X25519' });
  await session('server only', { ecdhCurve: pq }, { ecdhCurve: 'X25519' });
  console.log('done');
})();
