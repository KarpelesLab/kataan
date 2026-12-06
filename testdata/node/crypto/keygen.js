// node:crypto key generation: generateKeyPair(Sync) for every supported
// type (with and without encodings), generateKey(Sync) for secrets, the
// generated keys working, and option validation. Only shapes are printed.
'use strict';
const crypto = require('crypto');

function fmt(v) {
  if (v !== null && typeof v === 'object') return JSON.stringify(v, (k, x) => typeof x === 'bigint' ? x + 'n' : x);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}
const msg = Buffer.from('generated');
function works(pair) {
  const kind = pair.privateKey.asymmetricKeyType;
  if (kind === 'x25519') {
    const other = crypto.generateKeyPairSync('x25519');
    const a = crypto.diffieHellman({ privateKey: pair.privateKey, publicKey: other.publicKey });
    const b = crypto.diffieHellman({ privateKey: other.privateKey, publicKey: pair.publicKey });
    return a.equals(b);
  }
  const alg = kind === 'ed25519' ? null : 'sha256';
  return crypto.verify(alg, msg, pair.publicKey, crypto.sign(alg, msg, pair.privateKey));
}

const specs = [
  ['rsa', { modulusLength: 1024 }],
  ['rsa', { modulusLength: 1536, publicExponent: 3 }],
  ['rsa-pss', { modulusLength: 1024 }],
  ['rsa-pss', { modulusLength: 1024, hashAlgorithm: 'sha256' }],
  ['rsa-pss', { modulusLength: 1024, hashAlgorithm: 'sha512', mgf1HashAlgorithm: 'sha1', saltLength: 16 }],
  ['ec', { namedCurve: 'P-256' }],
  ['ec', { namedCurve: 'prime256v1' }],
  ['ec', { namedCurve: 'secp384r1' }],
  ['ec', { namedCurve: 'P-521' }],
  ['ec', { namedCurve: 'secp256k1' }],
  ['ed25519', undefined],
  ['x25519', undefined],
];
for (const [type, opts] of specs) {
  show('sync ' + type + ' ' + JSON.stringify(opts), () => {
    const pair = crypto.generateKeyPairSync(type, opts);
    return [pair.publicKey.type, pair.privateKey.type, pair.privateKey.asymmetricKeyType,
      fmt(pair.publicKey.asymmetricKeyDetails), works(pair)].join(' ');
  });
}
show('encoded pem', () => {
  const p = crypto.generateKeyPairSync('ec', {
    namedCurve: 'P-256',
    publicKeyEncoding: { type: 'spki', format: 'pem' },
    privateKeyEncoding: { type: 'sec1', format: 'pem' },
  });
  return [p.publicKey.split('\n')[0], p.privateKey.split('\n')[0], crypto.createPrivateKey(p.privateKey).asymmetricKeyType].join(' ');
});
show('encoded der + encrypted', () => {
  const p = crypto.generateKeyPairSync('rsa', {
    modulusLength: 1024,
    publicKeyEncoding: { type: 'pkcs1', format: 'der' },
    privateKeyEncoding: { type: 'pkcs8', format: 'pem', cipher: 'aes-256-cbc', passphrase: 'pw' },
  });
  return [Buffer.isBuffer(p.publicKey), p.privateKey.split('\n')[0],
    crypto.createPrivateKey({ key: p.privateKey, passphrase: 'pw' }).asymmetricKeyDetails.modulusLength].join(' ');
});
show('encoded jwk', () => {
  const p = crypto.generateKeyPairSync('ed25519', { publicKeyEncoding: { format: 'jwk' }, privateKeyEncoding: { format: 'jwk' } });
  return [p.publicKey.kty, p.publicKey.crv, typeof p.privateKey.d, p.publicKey.x === p.privateKey.x].join(' ');
});

// Option validation.
show('no modulus', () => crypto.generateKeyPairSync('rsa', {}));
show('bad modulus', () => crypto.generateKeyPairSync('rsa', { modulusLength: -1 }));
show('modulus string', () => crypto.generateKeyPairSync('rsa', { modulusLength: '1024' }));
show('small modulus', () => crypto.generateKeyPairSync('rsa', { modulusLength: 256 }).privateKey.asymmetricKeyDetails.modulusLength);
show('bad curve', () => crypto.generateKeyPairSync('ec', { namedCurve: 'nope' }));
show('no curve', () => crypto.generateKeyPairSync('ec', {}));
show('bad type', () => crypto.generateKeyPairSync('nope', {}));
show('type not string', () => crypto.generateKeyPairSync(1, {}));
show('bad pss hash', () => crypto.generateKeyPairSync('rsa-pss', { modulusLength: 1024, hashAlgorithm: 'nope' }));
show('bad encoding type', () => crypto.generateKeyPairSync('ec', { namedCurve: 'P-256', publicKeyEncoding: { type: 'pkcs8', format: 'pem' } }));
show('bad encoding format', () => crypto.generateKeyPairSync('ed25519', { privateKeyEncoding: { type: 'pkcs8', format: 'xml' } }));
show('async no callback', () => crypto.generateKeyPair('ed25519', {}));

// Secret keys.
show('aes 256', () => { const k = crypto.generateKeySync('aes', { length: 256 }); return k.type + ' ' + k.symmetricKeySize; });
show('hmac 100', () => crypto.generateKeySync('hmac', { length: 100 }).symmetricKeySize);
show('hmac 7', () => crypto.generateKeySync('hmac', { length: 7 }));
show('aes 100', () => crypto.generateKeySync('aes', { length: 100 }));
show('bad secret type', () => crypto.generateKeySync('des', { length: 64 }));
show('no options', () => crypto.generateKeySync('aes'));

// Async (each started from the previous callback: a fixed order).
console.log('async start');
crypto.generateKeyPair('rsa', { modulusLength: 1024 }, (err, pub, priv) => {
  console.log('async rsa', err, pub.type, priv.type, works({ publicKey: pub, privateKey: priv }));
  crypto.generateKeyPair('ec', { namedCurve: 'P-384', publicKeyEncoding: { type: 'spki', format: 'pem' }, privateKeyEncoding: { type: 'pkcs8', format: 'der' } }, (err2, pub2, priv2) => {
    console.log('async ec encoded', err2, typeof pub2, Buffer.isBuffer(priv2));
    crypto.generateKeyPair('ed25519', (err3, pub3, priv3) => {
      console.log('async ed25519 no options', err3, pub3.asymmetricKeyType, works({ publicKey: pub3, privateKey: priv3 }));
      crypto.generateKey('hmac', { length: 256 }, (err4, key) => {
        console.log('async hmac', err4, key.symmetricKeySize);
      });
    });
  });
});
console.log('async end');
