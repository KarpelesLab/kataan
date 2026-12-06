// node:crypto signatures and RSA encryption over the fixed keys in
// keys.json: deterministic signatures (RSA PKCS#1 v1.5, Ed25519) and
// private-key encryption compared byte for byte with Node's; randomized
// ones (PSS, ECDSA, OAEP / PKCS#1 encryption) made by Node verified /
// decrypted here, and ours round-tripped. Plus option handling and errors.
'use strict';
const crypto = require('crypto');
const K = require('./keys.json');
const { constants } = crypto;

function fmt(v) {
  if (Buffer.isBuffer(v)) return 'buf:' + v.toString('hex');
  if (v !== null && typeof v === 'object') return JSON.stringify(v);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}
const msg = Buffer.from(K.msg);
const other = Buffer.from(K.msg + '!');
const rsa = crypto.createPrivateKey(K.rsaPrivPkcs8);
const rsaPub = crypto.createPublicKey(K.rsaPubSpki);
const ec = crypto.createPrivateKey(K.ecSec1);
const ecPub = crypto.createPublicKey(ec);
const ec384 = crypto.createPrivateKey(K.ec384Pkcs8);
const k1 = crypto.createPrivateKey(K.k1Pkcs8);
const ed = crypto.createPrivateKey(K.edPkcs8);
const edPub = crypto.createPublicKey(ed);
const pss = crypto.createPrivateKey(K.pssPkcs8);
const pss2 = crypto.createPrivateKey(K.pss2Pkcs8);

// RSA PKCS#1 v1.5: deterministic.
for (const h of ['sha1', 'sha224', 'sha256', 'sha384', 'sha512', 'sha512-256', 'sha3-256', 'md5', 'ripemd160']) {
  show('rsa pkcs1 ' + h, () => crypto.createHash('sha256').update(crypto.sign(h, msg, rsa)).digest('hex'));
}
show('rsa default digest', () => crypto.sign(null, msg, rsa).equals(crypto.sign('sha256', msg, rsa)));
show('rsa verify', () => crypto.verify('sha256', msg, rsaPub, crypto.sign('sha256', msg, rsa)));
show('rsa verify other', () => crypto.verify('sha256', other, rsaPub, crypto.sign('sha256', msg, rsa)));
show('rsa verify wrong hash', () => crypto.verify('sha384', msg, rsaPub, crypto.sign('sha256', msg, rsa)));
show('rsa verify with private', () => crypto.verify('sha256', msg, rsa, crypto.sign('sha256', msg, rsa)));
show('rsa verify pem string', () => crypto.verify('sha256', msg, K.rsaPubSpki, crypto.sign('sha256', msg, K.rsaPrivPkcs8)));
show('rsa verify short sig', () => crypto.verify('sha256', msg, rsaPub, Buffer.alloc(10)));
show('rsa sign hex', () => crypto.createSign('RSA-SHA256').update(msg).sign(rsa, 'base64').slice(0, 24));

// RSA-PSS: Node's signatures verify, ours round-trip.
show('pss node sig', () => crypto.verify('sha256', msg, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: 32 }, Buffer.from(K.rsaPssSig, 'hex')));
show('pss node sig auto salt', () => crypto.verify('sha256', msg, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING }, Buffer.from(K.rsaPssSig, 'hex')));
show('pss node sig wrong salt', () => crypto.verify('sha256', msg, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: 20 }, Buffer.from(K.rsaPssSig, 'hex')));
show('pss node sig max', () => crypto.verify('sha384', msg, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: constants.RSA_PSS_SALTLEN_AUTO }, Buffer.from(K.rsaPssSigMax, 'hex')));
show('pss node sig as pkcs1', () => crypto.verify('sha256', msg, rsaPub, Buffer.from(K.rsaPssSig, 'hex')));
for (const salt of [undefined, constants.RSA_PSS_SALTLEN_DIGEST, constants.RSA_PSS_SALTLEN_MAX_SIGN, 0, 17]) {
  show('pss roundtrip salt ' + salt, () => {
    const sig = crypto.sign('sha256', msg, { key: rsa, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: salt });
    return [sig.length, crypto.verify('sha256', msg, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: salt === constants.RSA_PSS_SALTLEN_MAX_SIGN ? undefined : salt }, sig),
      crypto.verify('sha256', other, { key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING }, sig)].join(',');
  });
}
show('pss salt too big', () => crypto.sign('sha512', msg, { key: rsa, padding: constants.RSA_PKCS1_PSS_PADDING, saltLength: 300 }));
show('pss createSign', () => {
  const s = crypto.createSign('sha512').update(msg).sign({ key: rsa, padding: constants.RSA_PKCS1_PSS_PADDING });
  return crypto.createVerify('sha512').update(msg).verify({ key: rsaPub, padding: constants.RSA_PKCS1_PSS_PADDING }, s);
});
// rsa-pss keys carry their restrictions.
show('pss key node sig', () => crypto.verify('sha256', msg, crypto.createPublicKey(pss), Buffer.from(K.pssSig, 'hex')));
show('pss key roundtrip', () => crypto.verify(null, msg, crypto.createPublicKey(pss), crypto.sign(null, msg, pss)));
show('pss key wrong digest', () => crypto.sign('sha1', msg, pss));
show('pss key salt below min', () => crypto.sign('sha256', msg, { key: pss, saltLength: 10 }));
show('pss plain key', () => crypto.verify('sha384', msg, crypto.createPublicKey(pss2), crypto.sign('sha384', msg, pss2)));

// ECDSA (DER and IEEE P1363).
show('ecdsa node der', () => crypto.verify('sha256', msg, ecPub, Buffer.from(K.ecSigDer, 'hex')));
show('ecdsa node der other', () => crypto.verify('sha256', other, ecPub, Buffer.from(K.ecSigDer, 'hex')));
show('ecdsa node p1363', () => crypto.verify('sha512', msg, { key: ecPub, dsaEncoding: 'ieee-p1363' }, Buffer.from(K.ecSigP1363, 'hex')));
show('ecdsa p1363 as der', () => crypto.verify('sha512', msg, ecPub, Buffer.from(K.ecSigP1363, 'hex')));
show('ecdsa node p384', () => crypto.verify('sha384', msg, crypto.createPublicKey(ec384), Buffer.from(K.ec384Sig, 'hex')));
show('ecdsa node secp256k1', () => crypto.verify('sha256', msg, crypto.createPublicKey(k1), Buffer.from(K.k1Sig, 'hex')));
for (const [name, key] of [['p256', ec], ['p384', ec384], ['k1', k1]]) {
  for (const h of ['sha1', 'sha256', 'sha512', 'sha3-256']) {
    show('ecdsa roundtrip ' + name + ' ' + h, () => {
      const der = crypto.sign(h, msg, key);
      const raw = crypto.sign(h, msg, { key, dsaEncoding: 'ieee-p1363' });
      const pub = crypto.createPublicKey(key);
      return [der[0] === 0x30, raw.length, crypto.verify(h, msg, pub, der),
        crypto.verify(h, msg, { key: pub, dsaEncoding: 'ieee-p1363' }, raw), crypto.verify(h, other, pub, der)].join(',');
    });
  }
}
show('ecdsa default digest', () => crypto.verify('sha256', msg, ecPub, crypto.sign(null, msg, ec)));
show('ecdsa bad encoding', () => crypto.sign('sha256', msg, { key: ec, dsaEncoding: 'nope' }));
show('ecdsa garbage sig', () => crypto.verify('sha256', msg, ecPub, Buffer.from('3006020101020101', 'hex')));

// Ed25519: deterministic (RFC 8032), no digest.
show('ed25519 sig', () => crypto.sign(null, msg, ed));
show('ed25519 verify', () => crypto.verify(null, msg, edPub, crypto.sign(null, msg, ed)));
show('ed25519 verify other', () => crypto.verify(undefined, other, edPub, crypto.sign(null, msg, ed)));
show('ed25519 digest', () => crypto.sign('sha256', msg, ed));
show('ed25519 createSign', () => crypto.createSign('sha256').update(msg).sign(ed));
show('ed25519 bad sig len', () => crypto.verify(null, msg, edPub, Buffer.alloc(63)));
{
  // RFC 8032 7.1 TEST 1 (empty message).
  const seed = Buffer.from('9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60', 'hex');
  const pkcs8 = Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), seed]);
  const key = crypto.createPrivateKey({ key: pkcs8, format: 'der', type: 'pkcs8' });
  show('rfc8032 test1', () => crypto.sign(null, Buffer.alloc(0), key));
  show('rfc8032 test1 pub', () => crypto.createPublicKey(key).export({ format: 'jwk' }).x);
}

// Streams: Sign / Verify are Writables.
{
  const s = crypto.createSign('sha256');
  s.write(msg.subarray(0, 5));
  s.end(msg.subarray(5));
  const sig = s.sign(rsa);
  const v = crypto.createVerify('sha256');
  v.update(msg.toString('hex'), 'hex');
  show('stream sign/verify', () => sig.equals(crypto.sign('sha256', msg, rsa)) + ' ' + v.verify(rsaPub, sig));
  show('verify hex sig', () => crypto.createVerify('sha256').update(msg).verify(rsaPub, sig.toString('hex'), 'hex'));
  show('sign instanceof', () => s instanceof crypto.Sign && s instanceof require('stream').Writable);
}

// Async one-shots.
crypto.sign('sha256', msg, rsa, (err, sig) => {
  console.log('async sign', err, sig.equals(crypto.sign('sha256', msg, rsa)));
  crypto.verify('sha256', msg, rsaPub, sig, (err2, ok) => console.log('async verify', err2, ok));
});

// Errors.
show('sign no key', () => crypto.sign('sha256', msg));
show('sign public key', () => crypto.sign('sha256', msg, rsaPub));
show('sign secret key', () => crypto.sign('sha256', msg, crypto.createSecretKey(Buffer.alloc(16))));
show('sign bad data', () => crypto.sign('sha256', 'string', rsa));
show('sign bad digest', () => crypto.sign('nope', msg, rsa));
show('sign x25519', () => crypto.sign(null, msg, crypto.createPrivateKey(K.x1Pkcs8)));
show('createSign bad digest', () => crypto.createSign('nope'));
show('createSign garbage key', () => crypto.createSign('sha256').update('x').sign('garbage'));
show('verify bad sig type', () => crypto.verify('sha256', msg, rsaPub, 'sig'));

// RSA encryption.
show('oaep sha1 node', () => crypto.privateDecrypt(rsa, Buffer.from(K.rsaOaepSha1, 'hex')).toString());
show('oaep sha256 label node', () => crypto.privateDecrypt({ key: rsa, oaepHash: 'sha256', oaepLabel: Buffer.from('label') }, Buffer.from(K.rsaOaepSha256, 'hex')).toString());
show('oaep wrong label', () => crypto.privateDecrypt({ key: rsa, oaepHash: 'sha256', oaepLabel: Buffer.from('lab') }, Buffer.from(K.rsaOaepSha256, 'hex')));
show('oaep wrong hash', () => crypto.privateDecrypt(rsa, Buffer.from(K.rsaOaepSha256, 'hex')));
show('pkcs1 node', () => crypto.privateDecrypt({ key: rsa, padding: constants.RSA_PKCS1_PADDING }, Buffer.from(K.rsaPkcs1Ct, 'hex')).toString());
for (const h of [undefined, 'sha1', 'sha256', 'sha512']) {
  show('oaep roundtrip ' + h, () => {
    const ct = crypto.publicEncrypt({ key: rsaPub, oaepHash: h }, Buffer.from('round trip'));
    return ct.length + ' ' + crypto.privateDecrypt({ key: rsa, oaepHash: h }, ct).toString();
  });
}
show('oaep roundtrip from private', () => crypto.privateDecrypt(rsa, crypto.publicEncrypt(rsa, Buffer.from('x'))).toString());
show('pkcs1 roundtrip', () => crypto.privateDecrypt({ key: K.rsaPrivPkcs8, padding: 1 }, crypto.publicEncrypt({ key: K.rsaPubSpki, padding: 1 }, Buffer.from('pkcs1'))).toString());
show('privateEncrypt', () => crypto.createHash('sha256').update(crypto.privateEncrypt(rsa, Buffer.from('signed'))).digest('hex'));
show('publicDecrypt', () => crypto.publicDecrypt(rsaPub, crypto.privateEncrypt(rsa, Buffer.from('signed'))).toString());
show('no padding', () => {
  const m = Buffer.alloc(256, 1);
  m[0] = 0;
  const c = crypto.publicEncrypt({ key: rsaPub, padding: constants.RSA_NO_PADDING }, m);
  return crypto.privateDecrypt({ key: rsa, padding: constants.RSA_NO_PADDING }, c).equals(m);
});
show('no padding short', () => crypto.publicEncrypt({ key: rsaPub, padding: constants.RSA_NO_PADDING }, Buffer.alloc(10)));
show('oaep too long', () => crypto.publicEncrypt(rsaPub, Buffer.alloc(215)));
show('oaep max', () => crypto.publicEncrypt(rsaPub, Buffer.alloc(214)).length);
show('oaep bad ct', () => crypto.privateDecrypt(rsa, Buffer.alloc(256)));
// (Implicit rejection: a bad ciphertext decrypts to a pseudo-random message.)
show('pkcs1 bad ct', () => Buffer.isBuffer(crypto.privateDecrypt({ key: rsa, padding: 1 }, Buffer.alloc(256, 1))));
show('publicDecrypt garbage', () => crypto.publicDecrypt(rsaPub, Buffer.alloc(256, 1)));
show('privateDecrypt public key', () => crypto.privateDecrypt(rsaPub, Buffer.alloc(256)));
show('publicEncrypt ec', () => crypto.publicEncrypt(ecPub, Buffer.from('x')));
show('publicEncrypt bad padding', () => crypto.publicEncrypt({ key: rsaPub, padding: 99 }, Buffer.from('x')));
show('oaep string data', () => crypto.privateDecrypt(rsa, crypto.publicEncrypt(rsaPub, 'a string')).toString());
