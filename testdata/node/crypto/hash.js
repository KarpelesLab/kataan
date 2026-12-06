// node:crypto hashing: FIPS 180-4 / FIPS 202 / RFC 1321 / RFC 1320-style
// known answers, incremental updates, copies, encodings, the Transform
// stream face, HMAC (RFC 2202 / RFC 4231) and the error shapes.
'use strict';
const crypto = require('crypto');
const { Readable } = require('stream');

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

const abc = 'abc';
const long = 'abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq';
for (const alg of ['md5', 'sha1', 'sha224', 'sha256', 'sha384', 'sha512', 'sha512-224', 'sha512-256',
  'sha3-224', 'sha3-256', 'sha3-384', 'sha3-512', 'ripemd160', 'blake2b512', 'blake2s256', 'sm3']) {
  show(alg + ' abc', () => crypto.createHash(alg).update(abc).digest('hex'));
  show(alg + ' 448', () => crypto.createHash(alg).update(long).digest('hex'));
  show(alg + ' empty', () => crypto.createHash(alg).digest('base64'));
}
// RFC 1321 suite.
for (const s of ['', 'a', 'message digest', 'abcdefghijklmnopqrstuvwxyz',
  '12345678901234567890123456789012345678901234567890123456789012345678901234567890']) {
  show('md5 ' + JSON.stringify(s), () => crypto.createHash('md5').update(s).digest('hex'));
}
// A million 'a's in uneven chunks.
{
  const h = crypto.createHash('sha256');
  const chunk = Buffer.alloc(9973, 'a');
  let left = 1000000;
  while (left > 0) { const n = Math.min(left, chunk.length); h.update(chunk.subarray(0, n)); left -= n; }
  show('sha256 million a', () => h.digest('hex'));
}
// Aliases and case.
for (const n of ['SHA256', 'sha-256', 'sha2-256', 'RSA-SHA256', 'sha256WithRSAEncryption', 'RSA-SHA512/256', 'rmd160', 'ssl3-md5']) {
  show('alias ' + n, () => crypto.createHash(n).update(abc).digest('hex').slice(0, 16));
}
// XOFs.
show('shake128 default', () => crypto.createHash('shake128').update('').digest('hex'));
show('shake256 default', () => crypto.createHash('shake256').update('').digest('hex'));
show('shake128 len 5', () => crypto.createHash('shake128', { outputLength: 5 }).update(abc).digest('hex'));
show('shake256 len 100', () => crypto.createHash('shake256', { outputLength: 100 }).update(abc).digest('hex'));
show('shake256 len 0', () => crypto.createHash('shake256', { outputLength: 0 }).update(abc).digest('hex'));
show('sha256 outputLength 32', () => crypto.createHash('sha256', { outputLength: 32 }).update(abc).digest('hex').length);
show('sha1 outputLength 10', () => crypto.createHash('sha1', { outputLength: 10 }));

// Input encodings, output encodings.
show('hex in', () => crypto.createHash('sha1').update('616263', 'hex').digest('hex'));
show('base64 in', () => crypto.createHash('sha1').update('YWJj', 'base64').digest('hex'));
show('latin1 in', () => crypto.createHash('sha1').update('été', 'latin1').digest('hex'));
show('utf8 in', () => crypto.createHash('sha1').update('été').digest('hex'));
show('lone surrogate', () => crypto.createHash('sha1').update('a\ud800b').digest('hex'));
show('typed array', () => crypto.createHash('sha1').update(new Uint16Array([0x6261, 0x63])).digest('hex'));
show('dataview', () => crypto.createHash('sha1').update(new DataView(new Uint8Array([120, 97, 98, 99, 120]).buffer, 1, 3)).digest('hex'));
for (const enc of ['hex', 'base64', 'base64url', 'latin1', 'binary', 'buffer', undefined]) {
  show('out ' + enc, () => crypto.createHash('md5').update(abc).digest(enc));
}

// Chunking and copy().
{
  const h = crypto.createHash('sha512');
  h.update('ab');
  const c1 = h.copy();
  h.update('c');
  c1.update('c');
  const c2 = c1.copy();
  show('copy equal', () => h.digest('hex') === c1.digest('hex'));
  show('copy after digest', () => c1.copy());
  show('copy independent', () => c2.update('d').digest('hex').slice(0, 32));
  const x = crypto.createHash('shake128', { outputLength: 4 }).update('a');
  show('xof copy keeps len', () => x.copy().digest('hex'));
  show('xof copy new len', () => x.copy({ outputLength: 8 }).digest('hex'));
}

// Finalization and argument errors.
{
  const h = crypto.createHash('sha1');
  h.digest();
  show('digest twice', () => h.digest());
  show('update after digest', () => h.update('x'));
}
show('bad alg type', () => crypto.createHash(1));
show('unknown alg', () => crypto.createHash('nope'));
show('bad data', () => crypto.createHash('sha1').update(1));
show('bad data null', () => crypto.createHash('sha1').update(null));
show('instanceof', () => crypto.createHash('sha1') instanceof crypto.Hash);
show('call without new', () => crypto.Hash('sha1').update('a').digest('hex'));

// crypto.hash() one-shot.
show('hash()', () => crypto.hash('sha1', abc));
show('hash() base64', () => crypto.hash('sha256', Buffer.from(abc), 'base64'));
show('hash() buffer', () => crypto.hash('md5', abc, 'buffer'));
show('hash() bad', () => crypto.hash('sha1', 5));
show('hash() unknown', () => crypto.hash('nope', 'x'));

// getHashes().
{
  const list = crypto.getHashes();
  show('getHashes sorted', () => list.every((v, i) => i === 0 || list[i - 1] < v));
  show('getHashes has', () => ['md5', 'sha1', 'sha256', 'sha3-512', 'shake256', 'RSA-SHA256'].every((n) => list.includes(n)));
  show('getHashes all work', () => list.every((n) => { crypto.createHash(n).update('x').digest(); return true; }));
}

// HMAC: RFC 2202 (MD5, SHA-1) and RFC 4231 (SHA-2).
{
  const k20 = Buffer.alloc(20, 0x0b);
  show('hmac md5 tc1', () => crypto.createHmac('md5', Buffer.alloc(16, 0x0b)).update('Hi There').digest('hex'));
  show('hmac sha1 tc1', () => crypto.createHmac('sha1', k20).update('Hi There').digest('hex'));
  show('hmac sha1 tc2', () => crypto.createHmac('sha1', 'Jefe').update('what do ya want for nothing?').digest('hex'));
  for (const alg of ['sha224', 'sha256', 'sha384', 'sha512']) {
    show('hmac ' + alg + ' tc1', () => crypto.createHmac(alg, k20).update('Hi There').digest('hex'));
    show('hmac ' + alg + ' tc2', () => crypto.createHmac(alg, 'Jefe').update('what do ya want for nothing?').digest('hex'));
    show('hmac ' + alg + ' tc3', () => crypto.createHmac(alg, Buffer.alloc(20, 0xaa)).update(Buffer.alloc(50, 0xdd)).digest('hex'));
    show('hmac ' + alg + ' tc6', () => crypto.createHmac(alg, Buffer.alloc(131, 0xaa))
      .update('Test Using Larger Than Block-Size Key - Hash Key First').digest('hex'));
  }
  show('hmac sha3-256', () => crypto.createHmac('sha3-256', 'key').update('msg').digest('hex'));
  show('hmac blake2b512', () => crypto.createHmac('blake2b512', 'key').update('msg').digest('hex'));
  show('hmac keyobject', () => crypto.createHmac('sha256', crypto.createSecretKey(Buffer.from('Jefe')))
    .update('what do ya want for nothing?').digest('hex'));
  show('hmac key encoding', () => crypto.createHmac('sha256', '4a656665', { encoding: 'hex' }).update('x').digest('hex'));
  const hm = crypto.createHmac('sha256', 'k');
  hm.update('a');
  show('hmac digest', () => hm.digest('hex'));
  show('hmac digest again', () => hm.digest('hex'));
  show('hmac update after', () => hm.update('b'));
  show('hmac unknown', () => crypto.createHmac('nope', 'k'));
  show('hmac bad key', () => crypto.createHmac('sha256', 5));
  show('hmac empty key', () => crypto.createHmac('sha256', '').update('').digest('hex'));
}

// Streams: write/end then read, and piping.
{
  const h = crypto.createHash('sha256');
  h.write('ab');
  h.end('c');
  h.on('readable', function () {
    const d = h.read();
    if (d) console.log('stream read', d.toString('hex'));
  });
}
{
  const h = crypto.createHash('md5');
  h.setEncoding('hex');
  Readable.from(['a', 'b', 'c']).pipe(h).on('data', (d) => console.log('stream pipe', d));
}
{
  const m = crypto.createHmac('sha1', 'key');
  m.on('finish', () => console.log('hmac stream', m.read().toString('hex')));
  m.end('The quick brown fox jumps over the lazy dog');
}
