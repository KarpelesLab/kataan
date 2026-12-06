// node:crypto randomness (shapes, ranges and errors only), timingSafeEqual,
// the module's surface (exports, constants, webcrypto identity, aliases),
// and the FIPS / engine stubs.
'use strict';
const crypto = require('crypto');

function fmt(v) {
  if (v !== null && typeof v === 'object') return JSON.stringify(v);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}

show('randomBytes', () => { const b = crypto.randomBytes(32); return Buffer.isBuffer(b) + ' ' + b.length; });
show('randomBytes 0', () => crypto.randomBytes(0).length);
show('randomBytes differ', () => !crypto.randomBytes(16).equals(crypto.randomBytes(16)));
show('randomBytes -1', () => crypto.randomBytes(-1));
show('randomBytes str', () => crypto.randomBytes('1'));
show('randomBytes 1.5', () => crypto.randomBytes(1.5).length);
show('randomBytes huge', () => crypto.randomBytes(2 ** 31));
show('pseudo entropy', () => {
  // 64 KiB should hit every byte value.
  const seen = new Set(crypto.randomBytes(65536));
  return seen.size;
});
show('randomFillSync', () => {
  const b = Buffer.alloc(16);
  const r = crypto.randomFillSync(b, 4, 8);
  return [r === b, b.subarray(0, 4).toString('hex'), b.subarray(12).toString('hex'), b.subarray(4, 12).some((x) => x !== 0)].join(' ');
});
show('randomFillSync typed', () => {
  const a = new Uint32Array(4);
  crypto.randomFillSync(a, 1, 2);
  return [a[0], a[3], a[1] !== 0 || a[2] !== 0].join(' ');
});
show('randomFillSync arraybuffer', () => crypto.randomFillSync(new ArrayBuffer(8)).byteLength);
show('randomFillSync dataview', () => crypto.randomFillSync(new DataView(new ArrayBuffer(8))).byteLength);
show('randomFillSync overflow', () => crypto.randomFillSync(Buffer.alloc(4), 2, 4));
show('randomFillSync bad offset', () => crypto.randomFillSync(Buffer.alloc(4), 5));
show('randomFillSync bad buf', () => crypto.randomFillSync('abc'));
show('randomInt range', () => {
  const seen = new Set();
  for (let i = 0; i < 500; i++) seen.add(crypto.randomInt(3, 7));
  return [...seen].sort().join(',');
});
show('randomInt max only', () => { const v = crypto.randomInt(5); return v >= 0 && v < 5 && Number.isInteger(v); });
show('randomInt negative', () => { const v = crypto.randomInt(-10, -5); return v >= -10 && v < -5; });
show('randomInt bad range', () => crypto.randomInt(10, 5));
show('randomInt equal', () => crypto.randomInt(5, 5));
show('randomInt float', () => crypto.randomInt(1.5));
show('randomInt too wide', () => crypto.randomInt(2 ** 48 + 1));
show('randomInt min max wide', () => crypto.randomInt(-(2 ** 47), 2 ** 47 + 1));
show('randomUUID', () => /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()));
show('randomUUID options', () => crypto.randomUUID({ disableEntropyCache: true }).length);
show('randomUUID bad', () => crypto.randomUUID(5));
show('getRandomValues', () => { const a = new Uint8Array(8); return crypto.getRandomValues(a) === a; });
show('getRandomValues float', () => crypto.getRandomValues(new Float32Array(2)));
show('getRandomValues big', () => { try { crypto.getRandomValues(new Uint8Array(65537)); } catch (e) { return e.name; } });

show('timingSafeEqual', () => [crypto.timingSafeEqual(Buffer.from('abc'), Buffer.from('abc')),
  crypto.timingSafeEqual(Buffer.from('abc'), Buffer.from('abd')),
  crypto.timingSafeEqual(new Uint16Array([1, 2]), new Uint8Array([1, 0, 2, 0])),
  crypto.timingSafeEqual(new ArrayBuffer(3), new Uint8Array(3))].join(' '));
show('timingSafeEqual length', () => crypto.timingSafeEqual(Buffer.alloc(1), Buffer.alloc(2)));
show('timingSafeEqual type', () => crypto.timingSafeEqual('a', Buffer.alloc(1)));

// Module surface.
show('same module', () => require('node:crypto') === crypto);
show('webcrypto', () => crypto.webcrypto === globalThis.crypto);
show('subtle', () => crypto.subtle === globalThis.crypto.subtle);
show('keys', () => Object.keys(crypto).filter((k) => typeof crypto[k] === 'function').length >= 60);
show('constants', () => [crypto.constants.RSA_PKCS1_PADDING, crypto.constants.RSA_PKCS1_OAEP_PADDING, crypto.constants.RSA_PSS_SALTLEN_AUTO,
  crypto.constants.POINT_CONVERSION_COMPRESSED, crypto.constants.TLS1_3_VERSION, Object.isFrozen(crypto.constants)]);
show('createDiffieHellmanGroup alias', () => crypto.createDiffieHellmanGroup === crypto.getDiffieHellman);
show('getFips', () => crypto.getFips());
show('setFips false', () => crypto.setFips(false));
show('setEngine', () => crypto.setEngine('foo'));
show('secureHeapUsed', () => crypto.secureHeapUsed());
show('Hash instances', () => [crypto.createHash('sha1') instanceof crypto.Hash, crypto.createHmac('sha1', 'k') instanceof crypto.Hmac,
  crypto.createHash('sha1') instanceof require('stream').Transform]);
show('KeyObject classes', () => {
  const k = crypto.generateKeyPairSync('ed25519');
  return [k.publicKey instanceof crypto.KeyObject, k.publicKey.constructor.name, k.privateKey.constructor.name,
    crypto.createSecretKey(Buffer.alloc(1)).constructor.name, Object.prototype.toString.call(k.publicKey)];
});

// Async random helpers: callbacks after the synchronous code, in order.
console.log('async start');
crypto.randomBytes(8, (err, buf) => {
  console.log('randomBytes cb', err, buf.length);
  const target = Buffer.alloc(8);
  crypto.randomFill(target, 2, (err2, b2) => {
    console.log('randomFill cb', err2, b2 === target, target.readUInt16BE(0));
    crypto.randomInt(10, 20, (err3, n) => {
      console.log('randomInt cb', err3, n >= 10 && n < 20);
    });
  });
});
console.log('async end');
