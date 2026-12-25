// tls.connect's `checkServerIdentity` (called with the name and the peer
// certificate once the chain verified; an Error it returns destroys the
// socket with it), and tls.checkServerIdentity over escaped
// subjectaltname entries (a quoted `"email:a\u002c DNS:b"` is one entry,
// not a DNS name: Node's CVE-2021-44532 fix).
const tls = require('tls');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const key = fs.readFileSync(path.join(dir, 'key.pem'));
const cert = fs.readFileSync(path.join(dir, 'cert.pem'));
const ca = fs.readFileSync(path.join(dir, 'ca-cert.pem'));

function check(label, host, altnames) {
  const r = tls.checkServerIdentity(host, { subject: { CN: 'ignored' }, subjectaltname: altnames });
  console.log(label, r === undefined ? 'accepted' : r.code + ' ' + r.reason);
}
check('plain DNS', 'a.example', 'DNS:a.example, DNS:b.example');
check('plain second DNS', 'b.example', 'DNS:a.example, DNS:b.example');
check('quoted email posing as DNS', 'victim.com', '"email:a@b.c\\u002c DNS:victim.com", DNS:a.example');
check('quoted URI posing as DNS', 'victim.com', 'DNS:a.example, "URI:http://x/\\u002c DNS:victim.com"');
check('quoted DNS', 'we,ird.example', '"DNS:we\\u002cird.example"');
check('IP after a quoted entry', '10.0.0.1', '"email:x\\u002c y", IP Address:10.0.0.1');
try { check('bad quoting', 'a.example', 'DNS:a.example, "email:unterminated'); } catch (e) { console.log('bad quoting', e.name, e.code, e.message); }

(async () => {
  const server = tls.createServer({ key, cert }, (s) => { s.on('error', () => {}); s.end('hi'); });
  server.on('tlsClientError', () => {});
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const port = server.address().port;
  const run = (label, opts) => new Promise((resolve) => {
    let c;
    try {
      c = tls.connect({ port, host: '127.0.0.1', ca, ...opts }, () => {
        console.log(label, 'secureConnect authorized=' + c.authorized, 'authorizationError=' + c.authorizationError);
        c.end();
      });
    } catch (e) { console.log(label, 'throws', e.name, e.code); resolve(); return; }
    c.on('error', (e) => console.log(label, 'error', e.code, e.message, 'authorized=' + c.authorized, 'authorizationError=' + c.authorizationError));
    c.resume();
    c.on('close', resolve);
  });
  await run('custom accepts', { checkServerIdentity: (h, pc) => { console.log('  called with', h, pc.subject.CN, typeof pc.raw); return undefined; } });
  await run('custom rejects', { checkServerIdentity: () => { const e = new Error('pinned key mismatch'); e.code = 'ERR_PINNED'; return e; } });
  await run('custom rejects by servername', { servername: 'localhost', checkServerIdentity: (h) => { console.log('  called with', h); return new Error('no ' + h); } });
  await run('built-in passed explicitly', { checkServerIdentity: tls.checkServerIdentity });
  await run('not a function', { checkServerIdentity: 'nope' });
  await run('unverified skips it', { rejectUnauthorized: false, ca: undefined, checkServerIdentity: () => { console.log('  called'); } });
  server.close();
})();
