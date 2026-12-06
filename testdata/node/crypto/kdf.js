// node:crypto key derivation: PBKDF2 (RFC 6070 and SHA-2 vectors), scrypt
// (RFC 7914), HKDF (RFC 5869), their async forms (callbacks after the
// current tick, in completion order) and argument / parameter errors.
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

// RFC 6070.
show('pbkdf2 sha1 c=1', () => crypto.pbkdf2Sync('password', 'salt', 1, 20, 'sha1'));
show('pbkdf2 sha1 c=2', () => crypto.pbkdf2Sync('password', 'salt', 2, 20, 'sha1'));
show('pbkdf2 sha1 c=4096', () => crypto.pbkdf2Sync('password', 'salt', 4096, 20, 'sha1'));
show('pbkdf2 sha1 long', () => crypto.pbkdf2Sync('passwordPASSWORDpassword', 'saltSALTsaltSALTsaltSALTsaltSALTsalt', 4096, 25, 'sha1'));
show('pbkdf2 sha1 nul', () => crypto.pbkdf2Sync('pass\0word', 'sa\0lt', 4096, 16, 'sha1'));
show('pbkdf2 sha256', () => crypto.pbkdf2Sync('password', 'salt', 4096, 32, 'sha256'));
show('pbkdf2 sha512', () => crypto.pbkdf2Sync('password', 'salt', 1000, 64, 'sha512'));
show('pbkdf2 SHA384 upper', () => crypto.pbkdf2Sync('password', 'salt', 10, 48, 'SHA384'));
show('pbkdf2 sha3-256', () => crypto.pbkdf2Sync('password', 'salt', 10, 40, 'sha3-256'));
show('pbkdf2 md5', () => crypto.pbkdf2Sync('password', 'salt', 10, 16, 'md5'));
show('pbkdf2 keylen 0', () => crypto.pbkdf2Sync('password', 'salt', 1, 0, 'sha1'));
show('pbkdf2 buffers', () => crypto.pbkdf2Sync(Buffer.from('password'), new Uint8Array(Buffer.from('salt')), 2, 20, 'sha1'));
show('pbkdf2 arraybuffer', () => crypto.pbkdf2Sync(new Uint8Array([112, 97, 115, 115]).buffer, 'salt', 2, 8, 'sha1'));
show('pbkdf2 bad digest', () => crypto.pbkdf2Sync('a', 'b', 1, 16, 'nope'));
show('pbkdf2 no digest', () => crypto.pbkdf2Sync('a', 'b', 1, 16));
show('pbkdf2 iterations 0', () => crypto.pbkdf2Sync('a', 'b', 0, 16, 'sha1'));
show('pbkdf2 iterations 1.5', () => crypto.pbkdf2Sync('a', 'b', 1.5, 16, 'sha1'));
show('pbkdf2 keylen -1', () => crypto.pbkdf2Sync('a', 'b', 1, -1, 'sha1'));
show('pbkdf2 keylen str', () => crypto.pbkdf2Sync('a', 'b', 1, '16', 'sha1'));
show('pbkdf2 bad password', () => crypto.pbkdf2Sync(1, 'b', 1, 16, 'sha1'));
show('pbkdf2 bad salt', () => crypto.pbkdf2Sync('a', null, 1, 16, 'sha1'));
show('pbkdf2 no callback', () => crypto.pbkdf2('a', 'b', 1, 16, 'sha1'));

// RFC 7914 §12 (the 1 GiB vector is omitted).
show('scrypt tc1', () => crypto.scryptSync('', '', 64, { N: 16, r: 1, p: 1 }));
show('scrypt tc2', () => crypto.scryptSync('password', 'NaCl', 64, { N: 1024, r: 8, p: 16 }));
show('scrypt aliases', () => crypto.scryptSync('password', 'NaCl', 16, { cost: 1024, blockSize: 8, parallelization: 16 }));
show('scrypt defaults', () => crypto.scryptSync('password', 'salt', 32));
show('scrypt N not pow2', () => crypto.scryptSync('a', 'b', 16, { N: 3 }));
show('scrypt N huge', () => crypto.scryptSync('a', 'b', 16, { N: 2 ** 20 }));
show('scrypt maxmem', () => crypto.scryptSync('a', 'b', 16, { N: 2 ** 16, maxmem: 2 ** 30 }).length);
show('scrypt both N cost', () => crypto.scryptSync('a', 'b', 16, { N: 16, cost: 16 }));
show('scrypt bad keylen', () => crypto.scryptSync('a', 'b', -1));
show('scrypt keylen 0', () => crypto.scryptSync('a', 'b', 0, { N: 16 }));

// RFC 5869 A.1–A.3.
const ikm = Buffer.alloc(22, 0x0b);
show('hkdf tc1', () => crypto.hkdfSync('sha256', ikm, Buffer.from('000102030405060708090a0b0c', 'hex'),
  Buffer.from('f0f1f2f3f4f5f6f7f8f9', 'hex'), 42));
{
  const seq = (from, n) => Buffer.from(Array.from({ length: n }, (_, i) => from + i));
  show('hkdf tc2', () => crypto.hkdfSync('sha256', seq(0, 80), seq(0x60, 80), seq(0xb0, 80), 82));
}
show('hkdf tc3', () => crypto.hkdfSync('sha256', ikm, '', '', 42));
show('hkdf sha1', () => crypto.hkdfSync('sha1', Buffer.alloc(11, 0x0b), Buffer.from('000102030405060708090a0b0c', 'hex'),
  Buffer.from('f0f1f2f3f4f5f6f7f8f9', 'hex'), 42));
show('hkdf keyobject', () => crypto.hkdfSync('sha512', crypto.createSecretKey(ikm), 'salt', 'info', 16));
show('hkdf max len', () => crypto.hkdfSync('sha256', 'k', 's', 'i', 255 * 32).byteLength);
show('hkdf too long', () => crypto.hkdfSync('sha256', 'k', 's', 'i', 255 * 32 + 1));
show('hkdf bad digest', () => crypto.hkdfSync('nope', 'k', 's', 'i', 16));
show('hkdf info 1025', () => crypto.hkdfSync('sha256', 'k', 's', Buffer.alloc(1025), 16));
show('hkdf bad ikm', () => crypto.hkdfSync('sha256', 5, 's', 'i', 16));

// Async forms: results arrive after the synchronous code (each started from
// the previous callback, so the order is fixed); errors for bad arguments
// are thrown synchronously, operation errors go to the callback.
console.log('async start');
show('pbkdf2 async bad digest', () => crypto.pbkdf2('password', 'salt', 1, 20, 'nope', (err) => console.log('never', err)));
crypto.pbkdf2('password', 'salt', 2, 20, 'sha1', (err, key) => {
  console.log('pbkdf2 cb', err, key.toString('hex'));
  crypto.scrypt('', '', 16, { N: 16, r: 1, p: 1 }, (err2, key2) => {
    console.log('scrypt cb', err2, key2.toString('hex'));
    crypto.scrypt('password', 'salt', 8, (err3, key3) => {
      console.log('scrypt default cb', err3, key3.length);
      crypto.hkdf('sha256', ikm, 'salt', 'info', 16, (err4, key4) => {
        console.log('hkdf cb', err4, key4 instanceof ArrayBuffer, Buffer.from(key4).toString('hex'));
        crypto.pbkdf2('a', 'b', 1, 0, 'sha1', (err5, key5) => console.log('pbkdf2 keylen 0 cb', err5 && err5.message, key5));
      });
    });
  });
});
console.log('async end');
