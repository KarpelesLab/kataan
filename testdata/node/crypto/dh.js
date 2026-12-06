// node:crypto key agreement over fixed private keys (deterministic):
// createECDH (P-256 per RFC 5903, other curves against Node), point
// formats and convertKey, diffieHellman() with EC and X25519 KeyObjects
// (RFC 7748), finite-field DH on the RFC 3526 groups, and primes.
'use strict';
const crypto = require('crypto');

function fmt(v) {
  if (Buffer.isBuffer(v)) return 'buf:' + v.toString('hex');
  if (v instanceof ArrayBuffer) return 'ab:' + Buffer.from(v).toString('hex');
  if (v !== null && typeof v === 'object') return JSON.stringify(v);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}

// RFC 5903 §8.1 (256-bit random ECP group).
{
  const a = crypto.createECDH('prime256v1');
  a.setPrivateKey('c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433', 'hex');
  const b = crypto.createECDH('prime256v1');
  b.setPrivateKey(Buffer.from('c6ef9c5d78ae012a011164acb397ce2088685d8f06bf9be0b283ab46476bee53', 'hex'));
  show('rfc5903 gi', () => a.getPublicKey('hex'));
  show('rfc5903 gr compressed', () => b.getPublicKey('hex', 'compressed'));
  show('rfc5903 hybrid', () => b.getPublicKey(null, 'hybrid'));
  show('rfc5903 shared', () => a.computeSecret(b.getPublicKey()).toString('hex'));
  show('rfc5903 shared other way', () => b.computeSecret(a.getPublicKey('hex', 'compressed'), 'hex', 'hex'));
  show('private back', () => a.getPrivateKey('hex'));
  show('convertKey', () => crypto.ECDH.convertKey(a.getPublicKey(), 'prime256v1', null, 'hex', 'compressed'));
  show('convertKey back', () => crypto.ECDH.convertKey(a.getPublicKey('hex', 'compressed'), 'prime256v1', 'hex', 'hex'));
  show('bad peer', () => a.computeSecret(Buffer.alloc(65, 1)));
  show('bad format', () => a.getPublicKey('hex', 'sideways'));
  show('setPublicKey', () => { const e = crypto.createECDH('prime256v1'); e.setPublicKey(b.getPublicKey()); return e.getPublicKey('hex') === b.getPublicKey('hex'); });
}
for (const curve of ['secp384r1', 'secp521r1', 'secp256k1', 'brainpoolP256r1']) {
  show('ecdh ' + curve, () => {
    const a = crypto.createECDH(curve);
    const b = crypto.createECDH(curve);
    a.setPrivateKey(crypto.createHash('sha256').update('a' + curve).digest());
    b.setPrivateKey(crypto.createHash('sha256').update('b' + curve).digest());
    const s1 = a.computeSecret(b.getPublicKey());
    return [a.getPublicKey('hex', 'compressed'), s1.toString('hex'), s1.equals(b.computeSecret(a.getPublicKey()))].join(' ');
  });
}
show('generateKeys', () => {
  const a = crypto.createECDH('prime256v1');
  const pub = a.generateKeys();
  const b = crypto.createECDH('prime256v1');
  b.generateKeys();
  return [pub.length, a.getPublicKey('base64', 'compressed').length,
    a.computeSecret(b.getPublicKey()).equals(b.computeSecret(a.getPublicKey()))].join(' ');
});
show('no keys yet', () => crypto.createECDH('prime256v1').getPublicKey());
show('no private yet', () => crypto.createECDH('prime256v1').getPrivateKey());
show('bad curve', () => crypto.createECDH('P-256'));
show('bad curve type', () => crypto.createECDH(5));
show('curves', () => ['prime256v1', 'secp384r1', 'secp521r1', 'secp256k1'].every((c) => crypto.getCurves().includes(c)));

// diffieHellman() with KeyObjects.
{
  const pk8 = (hex) => crypto.createPrivateKey({ key: Buffer.from('302e020100300506032b656e04220420' + hex, 'hex'), format: 'der', type: 'pkcs8' });
  const alice = pk8('77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a');
  const bob = pk8('5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb');
  show('x25519 alice pub', () => crypto.createPublicKey(alice).export({ format: 'jwk' }).x);
  show('x25519 shared', () => crypto.diffieHellman({ privateKey: alice, publicKey: crypto.createPublicKey(bob) }));
  show('x25519 shared rev', () => crypto.diffieHellman({ privateKey: bob, publicKey: crypto.createPublicKey(alice) }));
  const ecA = crypto.createPrivateKey({ key: { kty: 'EC', crv: 'P-256',
    x: Buffer.from('dad0b65394221cf9b051e1feca5787d098dfe637fc90b9ef945d0c3772581180', 'hex').toString('base64url'),
    y: Buffer.from('5271a0461cdb8252d61f1c456fa3e59ab1f45b33accf5f58389e0577b8990bb3', 'hex').toString('base64url'),
    d: Buffer.from('c88f01f510d9ac3f70a292daa2316de544e9aab8afe84049c62a9c57862d1433', 'hex').toString('base64url') }, format: 'jwk' });
  const ecB = crypto.generateKeyPairSync('ec', { namedCurve: 'P-256' });
  show('ec shared', () => crypto.diffieHellman({ privateKey: ecA, publicKey: ecB.publicKey })
    .equals(crypto.diffieHellman({ privateKey: ecB.privateKey, publicKey: crypto.createPublicKey(ecA) })));
  show('mismatched types', () => crypto.diffieHellman({ privateKey: ecA, publicKey: crypto.createPublicKey(bob) }));
  show('mismatched curves', () => crypto.diffieHellman({ privateKey: ecA, publicKey: crypto.generateKeyPairSync('ec', { namedCurve: 'P-384' }).publicKey }));
  show('public as private', () => crypto.diffieHellman({ privateKey: crypto.createPublicKey(alice), publicKey: crypto.createPublicKey(bob) }));
  show('no options', () => crypto.diffieHellman());
}

// Finite-field DH (RFC 3526 group 14).
{
  const g14 = crypto.getDiffieHellman('modp14');
  // (Group objects take no private key; an explicit prime / generator does.)
  const a = crypto.createDiffieHellman(g14.getPrime(), g14.getGenerator());
  const b = crypto.createDiffieHellman(g14.getPrime('base64'), 'base64', 2);
  a.setPrivateKey(crypto.createHash('sha256').update('alice').digest());
  b.setPrivateKey(crypto.createHash('sha256').update('bob').digest('hex'), 'hex');
  show('modp14 pub before generateKeys', () => a.getPublicKey());
  a.generateKeys();
  b.generateKeys();
  show('group setPrivateKey', () => typeof g14.setPrivateKey);
  show('group class', () => g14 instanceof crypto.DiffieHellmanGroup);
  show('modp14 prime', () => crypto.createHash('sha256').update(a.getPrime()).digest('hex'));
  show('modp14 generator', () => a.getGenerator('hex'));
  show('modp14 verifyError', () => a.verifyError);
  show('modp14 pub', () => crypto.createHash('sha256').update(a.getPublicKey()).digest('hex'));
  show('modp14 shared', () => crypto.createHash('sha256').update(a.computeSecret(b.getPublicKey())).digest('hex'));
  show('modp14 agree', () => a.computeSecret(b.getPublicKey()).equals(b.computeSecret(a.getPublicKey())));
  show('modp14 generateKeys', () => {
    const x = crypto.getDiffieHellman('modp14');
    const y = crypto.getDiffieHellman('modp14');
    return x.generateKeys().length + ' ' + x.computeSecret(y.generateKeys()).equals(y.computeSecret(x.getPublicKey()));
  });
  show('modp14 bad peer', () => a.computeSecret(Buffer.from([1])));
  show('modp no keys', () => crypto.getDiffieHellman('modp15').getPublicKey());
  show('unknown group', () => crypto.getDiffieHellman('modp99'));
  const p = a.getPrime();
  show('explicit hex', () => crypto.createDiffieHellman(p.toString('hex'), 'hex', Buffer.from([2])).getGenerator('hex'));
  show('explicit verifyError', () => crypto.createDiffieHellman(Buffer.from('ffffffffffffffc5', 'hex')).verifyError);
  show('not prime verifyError', () => crypto.createDiffieHellman(Buffer.from('ffffffffffffffc7', 'hex')).verifyError);
}

// Primes.
for (const n of [2n, 3n, 4n, 97n, 561n, 7919n, 2n ** 61n - 1n, 2n ** 64n + 1n, 2n ** 127n - 1n]) {
  show('checkPrime ' + n, () => crypto.checkPrimeSync(n));
}
show('checkPrime buffer', () => crypto.checkPrimeSync(Buffer.from('7fffffff', 'hex')));
show('checkPrime checks', () => crypto.checkPrimeSync(1000003n, { checks: 10 }));
show('checkPrime bad', () => crypto.checkPrimeSync('7'));
show('generatePrime', () => {
  const p = crypto.generatePrimeSync(64, { bigint: true });
  return [p >= 2n ** 63n, p < 2n ** 64n, crypto.checkPrimeSync(p)].join(' ');
});
show('generatePrime safe', () => {
  const p = crypto.generatePrimeSync(32, { safe: true, bigint: true });
  return [p.toString(2).length, crypto.checkPrimeSync(p), crypto.checkPrimeSync((p - 1n) / 2n)].join(' ');
});
show('generatePrime buffer', () => crypto.generatePrimeSync(24) instanceof ArrayBuffer);
show('generatePrime bad', () => crypto.generatePrimeSync(0));
crypto.checkPrime(13n, (err, ok) => {
  console.log('async checkPrime', err, ok);
  crypto.generatePrime(40, { bigint: true }, (err2, p) => console.log('async generatePrime', err2, typeof p, p.toString(2).length));
});
