// node:crypto X509Certificate over fixed certificates: a self-signed EC
// certificate with every common extension (cert.pem), an RSA root and the
// EC leaf it issued (ca.pem, leaf.pem), and the TLS test CA chain.
'use strict';
const crypto = require('crypto');
const fs = require('fs');
const path = require('path');

function fmt(v) {
  if (Buffer.isBuffer(v)) return 'buf:' + v.length;
  if (v instanceof Date) return 'date:' + v.toISOString();
  if (v !== null && typeof v === 'object') return JSON.stringify(v);
  return JSON.stringify(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}
const read = (f) => fs.readFileSync(path.join(__dirname, f));
const self = new crypto.X509Certificate(read('cert.pem'));
const ca = new crypto.X509Certificate(read('ca.pem'));
const leaf = new crypto.X509Certificate(read('leaf.pem').toString());
const testCa = new crypto.X509Certificate(read('../net/certs/ca-cert.pem'));
const testLeaf = new crypto.X509Certificate(read('../net/certs/cert.pem'));

const props = ['subject', 'issuer', 'subjectAltName', 'infoAccess', 'validFrom', 'validTo', 'validFromDate', 'validToDate',
  'serialNumber', 'fingerprint', 'fingerprint256', 'fingerprint512', 'keyUsage', 'ca', 'issuerCertificate', 'raw'];
for (const [name, c] of [['self', self], ['ca', ca], ['leaf', leaf], ['testCa', testCa], ['testLeaf', testLeaf]]) {
  for (const p of props) show(name + ' ' + p, () => c[p]);
  show(name + ' publicKey', () => [c.publicKey.type, c.publicKey.asymmetricKeyType, JSON.stringify(c.publicKey.asymmetricKeyDetails, (k, x) => typeof x === 'bigint' ? x + 'n' : x)].join(' '));
  show(name + ' toString', () => c.toString() === c.toJSON() && c.toString().startsWith('-----BEGIN CERTIFICATE-----\n'));
}
show('pem roundtrip', () => new crypto.X509Certificate(self.toString()).fingerprint256 === self.fingerprint256);
show('der input', () => new crypto.X509Certificate(self.raw).subject === self.subject);

// Host / IP / e-mail checks.
for (const h of ['example.com', 'EXAMPLE.com', 'foo.example.org', 'a.b.example.org', 'example.org', 'nope.com', 'example.com.']) {
  show('checkHost ' + h, () => self.checkHost(h));
}
show('checkHost no wildcards', () => self.checkHost('foo.example.org', { wildcards: false }));
show('checkHost subject always', () => self.checkHost('example.com', { subject: 'always' }));
show('checkHost leaf', () => [leaf.checkHost('leaf.test'), leaf.checkHost('www.leaf.test'), leaf.checkHost('x.leaf.test')]);
show('checkHost bad option', () => self.checkHost('x', { subject: 'sometimes' }));
show('checkHost bad name', () => self.checkHost(5));
for (const ip of ['127.0.0.1', '::1', '0:0:0:0:0:0:0:1', '10.0.0.1', '1.2.3.4']) {
  show('checkIP ' + ip, () => [self.checkIP(ip), leaf.checkIP(ip)]);
}
show('checkIP invalid', () => self.checkIP('not an ip'));
for (const e of ['a@example.com', 'A@EXAMPLE.COM', 'admin@example.com', 'x@example.com']) {
  show('checkEmail ' + e, () => self.checkEmail(e));
}
show('checkEmail subject always', () => self.checkEmail('admin@example.com', { subject: 'always' }));

// Issuance and keys.
show('leaf issued by ca', () => leaf.checkIssued(ca));
show('ca issued by leaf', () => ca.checkIssued(leaf));
show('self issued by self', () => self.checkIssued(self));
show('test chain issued', () => testLeaf.checkIssued(testCa));
show('verify leaf with ca key', () => leaf.verify(ca.publicKey));
show('verify leaf with own key', () => leaf.verify(leaf.publicKey));
show('verify self', () => self.verify(self.publicKey));
show('verify test leaf', () => testLeaf.verify(testCa.publicKey));
show('verify ca', () => ca.verify(ca.publicKey));
show('checkPrivateKey', () => self.checkPrivateKey(crypto.createPrivateKey(read('cert-key.pem'))));
show('checkPrivateKey other', () => leaf.checkPrivateKey(crypto.createPrivateKey(read('cert-key.pem'))));
show('test leaf key', () => testLeaf.checkPrivateKey(crypto.createPrivateKey(read('../net/certs/key.pem'))));
show('verify private key', () => self.verify(crypto.createPrivateKey(read('cert-key.pem'))));
show('checkIssued bad', () => self.checkIssued({}));

// The legacy (getPeerCertificate-style) object.
{
  const o = self.toLegacyObject();
  show('legacy keys', () => Object.keys(o));
  show('legacy subject', () => o.subject);
  show('legacy infoAccess', () => o.infoAccess);
  show('legacy misc', () => [o.subjectaltname, o.bits, o.asn1Curve, o.nistCurve, o.valid_from, o.serialNumber, o.ext_key_usage, o.ca]);
  show('legacy pubkey', () => o.pubkey.toString('hex'));
  const r = ca.toLegacyObject();
  show('legacy rsa', () => [r.bits, r.exponent, r.modulus.length, r.subject]);
}

// Construction errors.
show('garbage', () => new crypto.X509Certificate(Buffer.from('not a certificate')));
show('bad type', () => new crypto.X509Certificate(5));
show('instanceof', () => self instanceof crypto.X509Certificate);
