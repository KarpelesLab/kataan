// node:crypto KeyObject: PEM / DER / JWK import and export of RSA, RSA-PSS,
// EC (P-256, P-384, secp256k1), Ed25519, X25519 and secret keys (fixed
// keys from keys.json, so every export is deterministic), encrypted PKCS#8
// (PBES2) and traditional encrypted PEM, details, equality, CryptoKey
// interop and the error shapes.
'use strict';
const crypto = require('crypto');
const K = require('./keys.json');

function fmt(v) {
  if (Buffer.isBuffer(v)) return 'buf:' + v.toString('hex');
  if (v !== null && typeof v === 'object') return JSON.stringify(v, (k, x) => typeof x === 'bigint' ? x + 'n' : x);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}
const digest = (v) => crypto.createHash('sha256').update(typeof v === 'string' ? v : JSON.stringify(v)).digest('hex').slice(0, 16);

const cases = [
  ['rsa', K.rsaPrivPkcs8, ['pkcs8', 'pkcs1'], ['spki', 'pkcs1']],
  ['ec p256', K.ecSec1, ['pkcs8', 'sec1'], ['spki']],
  ['ec p384', K.ec384Pkcs8, ['pkcs8', 'sec1'], ['spki']],
  ['ec k1', K.k1Pkcs8, ['pkcs8', 'sec1'], ['spki']],
  ['ed25519', K.edPkcs8, ['pkcs8'], ['spki']],
  ['x25519', K.x1Pkcs8, ['pkcs8'], ['spki']],
  ['rsa-pss', K.pssPkcs8, ['pkcs8'], ['spki']],
  ['rsa-pss plain', K.pss2Pkcs8, ['pkcs8'], ['spki']],
];
for (const [name, pem, privTypes, pubTypes] of cases) {
  const priv = crypto.createPrivateKey(pem);
  const pub = crypto.createPublicKey(priv);
  console.log(name, priv.type, pub.type, priv.asymmetricKeyType, fmt(priv.asymmetricKeyDetails), fmt(pub.asymmetricKeyDetails));
  for (const type of privTypes) {
    show(name + ' priv pem ' + type, () => digest(priv.export({ type, format: 'pem' })));
    show(name + ' priv der ' + type, () => digest(priv.export({ type, format: 'der' }).toString('hex')));
    // Round trip through the export.
    show(name + ' priv reimport ' + type, () => crypto.createPrivateKey({ key: priv.export({ type, format: 'der' }), format: 'der', type }).equals(priv));
  }
  for (const type of pubTypes) {
    show(name + ' pub pem ' + type, () => pub.export({ type, format: 'pem' }).split('\n')[0] + ' ' + digest(pub.export({ type, format: 'pem' })));
    show(name + ' pub der ' + type, () => digest(pub.export({ type, format: 'der' }).toString('hex')));
    show(name + ' pub reimport ' + type, () => crypto.createPublicKey({ key: pub.export({ type, format: 'der' }), format: 'der', type }).equals(pub));
  }
  show(name + ' jwk priv', () => digest(priv.export({ format: 'jwk' })));
  show(name + ' jwk pub', () => pub.export({ format: 'jwk' }));
  show(name + ' jwk reimport', () => crypto.createPrivateKey({ key: priv.export({ format: 'jwk' }), format: 'jwk' }).equals(priv));
  show(name + ' jwk pub reimport', () => crypto.createPublicKey({ key: pub.export({ format: 'jwk' }), format: 'jwk' }).equals(pub));
  show(name + ' public from pem', () => crypto.createPublicKey(pem).equals(pub));
  show(name + ' equals self', () => priv.equals(crypto.createPrivateKey(pem)));
  show(name + ' priv != pub', () => priv.equals(pub));
}

// Encrypted private keys.
show('pkcs8 aes-256-cbc', () => crypto.createPrivateKey({ key: K.rsaEncPkcs8, passphrase: 'top secret' }).equals(crypto.createPrivateKey(K.rsaPrivPkcs8)));
show('pkcs8 buffer passphrase', () => crypto.createPrivateKey({ key: K.rsaEncPkcs8, passphrase: Buffer.from('top secret') }).type);
show('pkcs8 no passphrase', () => crypto.createPrivateKey(K.rsaEncPkcs8));
show('pkcs8 wrong passphrase', () => crypto.createPrivateKey({ key: K.rsaEncPkcs8, passphrase: 'nope' }));
show('pkcs8 der encrypted', () => crypto.createPrivateKey({ key: Buffer.from(K.rsaEncPkcs8Der, 'base64'), format: 'der', type: 'pkcs8', passphrase: 'der pass' }).asymmetricKeyType);
show('pkcs1 legacy pem', () => crypto.createPrivateKey({ key: K.rsaEncPkcs1, passphrase: 'legacy' }).equals(crypto.createPrivateKey(K.rsaPrivPkcs8)));
show('pkcs1 legacy no pass', () => crypto.createPrivateKey(K.rsaEncPkcs1));
show('sec1 legacy 3des', () => crypto.createPrivateKey({ key: K.ecEncSec1, passphrase: 'triple' }).equals(crypto.createPrivateKey(K.ecSec1)));
show('public from encrypted', () => crypto.createPublicKey({ key: K.rsaEncPkcs8, passphrase: 'top secret' }).type);
{
  const priv = crypto.createPrivateKey(K.ecSec1);
  for (const cipher of ['aes-128-cbc', 'aes-256-cbc', 'des-ede3-cbc']) {
    const pem = priv.export({ type: 'pkcs8', format: 'pem', cipher, passphrase: 'pw' });
    show('export pkcs8 ' + cipher, () => pem.split('\n')[0] + ' ' + crypto.createPrivateKey({ key: pem, passphrase: 'pw' }).equals(priv));
    const legacy = priv.export({ type: 'sec1', format: 'pem', cipher, passphrase: 'pw' });
    show('export sec1 ' + cipher, () => legacy.split('\n').slice(0, 2).join('|') + ' ' + crypto.createPrivateKey({ key: legacy, passphrase: 'pw' }).equals(priv));
  }
  const der = priv.export({ type: 'pkcs8', format: 'der', cipher: 'aes-192-cbc', passphrase: 'pw' });
  show('export der pkcs8 encrypted', () => crypto.createPrivateKey({ key: der, format: 'der', type: 'pkcs8', passphrase: 'pw' }).equals(priv));
  show('export der sec1 encrypted', () => priv.export({ type: 'sec1', format: 'der', cipher: 'aes-128-cbc', passphrase: 'pw' }));
  show('export bad passphrase', () => priv.export({ type: 'pkcs8', format: 'pem', cipher: 'aes-128-cbc' }));
}

// Certificates and DER inputs.
{
  const fs = require('fs');
  const cert = fs.readFileSync(__dirname + '/cert.pem');
  show('public from cert', () => crypto.createPublicKey(cert).export({ type: 'spki', format: 'pem' }).length);
  show('public from cert = key', () => crypto.createPublicKey(cert).equals(crypto.createPublicKey(fs.readFileSync(__dirname + '/cert-key.pem'))));
  show('private from cert', () => crypto.createPrivateKey(cert));
  const rsa = crypto.createPrivateKey(K.rsaPrivPkcs8);
  const pkcs1 = rsa.export({ type: 'pkcs1', format: 'der' });
  show('der pkcs1 private', () => crypto.createPrivateKey({ key: pkcs1, format: 'der', type: 'pkcs1' }).equals(rsa));
  show('der pkcs1 public', () => crypto.createPublicKey({ key: crypto.createPublicKey(rsa).export({ type: 'pkcs1', format: 'der' }), format: 'der', type: 'pkcs1' }).asymmetricKeyDetails.modulusLength);
  show('der pkcs1 private as public', () => crypto.createPublicKey({ key: pkcs1, format: 'der', type: 'pkcs1' }).type);
  show('der missing type', () => crypto.createPrivateKey({ key: pkcs1, format: 'der' }));
  show('der bad format', () => crypto.createPrivateKey({ key: pkcs1, format: 'nope' }));
  show('pem string buffer', () => crypto.createPrivateKey(Buffer.from(K.edPkcs8)).asymmetricKeyType);
  show('pem in object', () => crypto.createPrivateKey({ key: K.edPkcs8 }).asymmetricKeyType);
  show('pem public label', () => crypto.createPublicKey(K.x2Spki).asymmetricKeyType);
  show('pss spki', () => crypto.createPublicKey(K.pss2Spki).asymmetricKeyDetails);
}

// Secret keys.
{
  const s = crypto.createSecretKey(Buffer.from('0123456789abcdef'));
  console.log('secret', s.type, s.symmetricKeySize, s.asymmetricKeyType, s.export().toString(), fmt(s.export({ format: 'jwk' })));
  show('secret encoding', () => crypto.createSecretKey('00ff', 'hex').export());
  show('secret equals', () => s.equals(crypto.createSecretKey(Buffer.from('0123456789abcdef'))) + ' ' + s.equals(crypto.createSecretKey(Buffer.from('0123456789abcdeF'))));
  show('secret jwk import', () => crypto.createSecretKey(Buffer.from('YWJj', 'base64')).export({ format: 'jwk' }));
  show('secret export bad', () => s.export({ format: 'pem' }));
  show('secret bad', () => crypto.createSecretKey(5));
  show('secret instanceof', () => s instanceof crypto.KeyObject);
  show('secret vs public', () => s.equals(crypto.createPublicKey(K.x2Spki)));
}

// Export errors.
{
  const rsa = crypto.createPrivateKey(K.rsaPrivPkcs8);
  const ec = crypto.createPrivateKey(K.ecSec1);
  show('export no options', () => rsa.export());
  show('export no type', () => rsa.export({ format: 'pem' }));
  show('export spki private', () => rsa.export({ format: 'pem', type: 'spki' }));
  show('export pkcs1 ec', () => ec.export({ format: 'pem', type: 'pkcs1' }));
  show('export sec1 rsa', () => rsa.export({ format: 'pem', type: 'sec1' }));
  show('export bad format', () => rsa.export({ format: 'xx', type: 'pkcs8' }));
  show('export der pkcs1 cipher', () => rsa.export({ format: 'der', type: 'pkcs1', cipher: 'aes-128-cbc', passphrase: 'x' }));
  show('export pss jwk', () => crypto.createPrivateKey(K.pss2Pkcs8).export({ format: 'jwk' }));
  show('export pss pkcs1', () => crypto.createPrivateKey(K.pss2Pkcs8).export({ format: 'pem', type: 'pkcs1' }));
}

// Import errors.
show('garbage private', () => crypto.createPrivateKey('garbage'));
show('garbage public', () => crypto.createPublicKey('garbage'));
show('empty der', () => crypto.createPrivateKey({ key: Buffer.from('3000', 'hex'), format: 'der', type: 'pkcs8' }).type);
show('public as private', () => crypto.createPrivateKey(K.x2Spki));
show('keyobject to createPrivateKey', () => crypto.createPrivateKey(crypto.createPublicKey(K.x2Spki)));
show('public keyobject to createPublicKey', () => crypto.createPublicKey(crypto.createPublicKey(K.x2Spki)));
show('bad key type', () => crypto.createPrivateKey(5));
show('bad jwk', () => crypto.createPrivateKey({ key: { kty: 'nope' }, format: 'jwk' }));
show('jwk ec bad crv', () => crypto.createPublicKey({ key: { kty: 'EC', crv: 'P-999', x: 'AA', y: 'AA' }, format: 'jwk' }));
show('jwk okp no d', () => crypto.createPrivateKey({ key: crypto.createPublicKey(K.x2Spki).export({ format: 'jwk' }), format: 'jwk' }));
show('KeyObject.from bad', () => crypto.KeyObject.from({}));
show('KeyObject new', () => new crypto.KeyObject('secret', {}));

// CryptoKey interop.
(async () => {
  const subtle = crypto.webcrypto.subtle;
  const ck = await subtle.importKey('raw', Buffer.from('0123456789abcdef'), { name: 'HMAC', hash: 'SHA-256' }, true, ['sign']);
  const ko = crypto.KeyObject.from(ck);
  console.log('from CryptoKey', ko.type, ko.symmetricKeySize, ko.export().toString());
  console.log('hmac with CryptoKey', crypto.createHmac('sha256', ck).update('x').digest('hex'));
  const pair = await subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-384' }, true, ['sign', 'verify']);
  const kpriv = crypto.KeyObject.from(pair.privateKey);
  const kpub = crypto.KeyObject.from(pair.publicKey);
  console.log('from CryptoKey pair', kpriv.type, kpub.type, fmt(kpub.asymmetricKeyDetails));
  const sig = crypto.sign('sha384', Buffer.from('m'), kpriv);
  console.log('cross verify', await subtle.verify({ name: 'ECDSA', hash: 'SHA-384' }, pair.publicKey,
    Buffer.from(sig.length === 96 ? sig : crypto.sign('sha384', Buffer.from('m'), { key: kpriv, dsaEncoding: 'ieee-p1363' })), Buffer.from('m')));
  console.log('spki equal', kpub.export({ type: 'spki', format: 'der' }).equals(Buffer.from(await subtle.exportKey('spki', pair.publicKey))));
})();
