// node:crypto ciphers: NIST SP 800-38A (AES ECB/CBC/CFB/OFB/CTR), the GCM
// spec's test cases (96-bit, 64-bit and 480-bit IVs, AAD, short tags),
// RFC 8439 (ChaCha20, ChaCha20-Poly1305), PKCS#7 padding and OpenSSL's
// update() output sizes, the other block ciphers against Node's output,
// stream use, getCipherInfo / getCiphers, and the error shapes.
'use strict';
const crypto = require('crypto');
const { Readable } = require('stream');

function fmt(v) {
  if (Buffer.isBuffer(v)) return 'buf:' + v.toString('hex');
  if (v !== null && typeof v === 'object') return JSON.stringify(v);
  return String(v);
}
function show(label, f) {
  try { console.log(label, fmt(f())); }
  catch (e) { console.log(label, 'throws', e.name, e.code, e.message); }
}
const hex = (s) => Buffer.from(s.replace(/\s+/g, ''), 'hex');
function enc(name, key, iv, data, opts) {
  const c = crypto.createCipheriv(name, key, iv, opts);
  if (opts && opts.noPad) c.setAutoPadding(false);
  return Buffer.concat([c.update(data), c.final()]);
}
function dec(name, key, iv, data, opts) {
  const d = crypto.createDecipheriv(name, key, iv, opts);
  if (opts && opts.noPad) d.setAutoPadding(false);
  return Buffer.concat([d.update(data), d.final()]);
}

// SP 800-38A F.1–F.5 (AES-128 / AES-256).
const pt = hex('6bc1bee22e409f96e93d7e117393172a ae2d8a571e03ac9c9eb76fac45af8e51 30c81c46a35ce411e5fbc1191a0a52ef f69f2445df4f9b17ad2b417be66c3710');
const k128 = hex('2b7e151628aed2a6abf7158809cf4f3c');
const k192 = hex('8e73b0f7da0e6452c810f32b809079e562f8ead2522c6b7b');
const k256 = hex('603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4');
const iv = hex('000102030405060708090a0b0c0d0e0f');
const ctrIv = hex('f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff');
for (const [bits, k] of [[128, k128], [192, k192], [256, k256]]) {
  show('ecb' + bits, () => enc('aes-' + bits + '-ecb', k, null, pt, { noPad: true }));
  show('cbc' + bits, () => enc('aes-' + bits + '-cbc', k, iv, pt, { noPad: true }));
  show('cfb' + bits, () => enc('aes-' + bits + '-cfb', k, iv, pt));
  show('cfb8 ' + bits, () => enc('aes-' + bits + '-cfb8', k, iv, pt.subarray(0, 18)));
  show('ofb' + bits, () => enc('aes-' + bits + '-ofb', k, iv, pt));
  show('ctr' + bits, () => enc('aes-' + bits + '-ctr', k, ctrIv, pt));
  show('cbc' + bits + ' roundtrip', () => dec('aes-' + bits + '-cbc', k, iv, enc('aes-' + bits + '-cbc', k, iv, pt, { noPad: true }), { noPad: true }).equals(pt));
}
show('cfb decrypt', () => dec('aes-128-cfb', k128, iv, enc('aes-128-cfb', k128, iv, pt.subarray(0, 37))).equals(pt.subarray(0, 37)));
show('cfb8 decrypt', () => dec('aes-128-cfb8', k128, iv, enc('aes-128-cfb8', k128, iv, pt.subarray(0, 37))).equals(pt.subarray(0, 37)));
show('ofb decrypt', () => dec('aes-128-ofb', k128, iv, enc('aes-128-ofb', k128, iv, pt.subarray(0, 37))).equals(pt.subarray(0, 37)));
// The CTR counter carries across the whole block.
show('ctr wrap', () => enc('aes-128-ctr', k128, hex('ffffffffffffffffffffffffffffffff'), Buffer.alloc(48)));

// Padding and update() sizes.
{
  const key = Buffer.alloc(16, 7), v = Buffer.alloc(16, 9);
  const c = crypto.createCipheriv('aes-128-cbc', key, v);
  const sizes = [1, 15, 16, 17, 31, 32, 33].map((n) => c.update(Buffer.alloc(n, n)).length);
  console.log('enc update sizes', sizes.join(','), c.final().length);
  const ct = enc('aes-128-cbc', key, v, Buffer.alloc(32, 1));
  const d = crypto.createDecipheriv('aes-128-cbc', key, v);
  const dsz = [16, 16, 16].map((n, i) => d.update(ct.subarray(i * 16, i * 16 + n)).length);
  console.log('dec update sizes', dsz.join(','), d.final().length);
  for (const n of [0, 1, 15, 16, 17]) {
    show('pad ' + n, () => enc('aes-128-cbc', key, v, Buffer.alloc(n, 0x41)).length);
  }
  show('nopad partial enc', () => enc('aes-128-cbc', key, v, Buffer.alloc(15), { noPad: true }));
  show('nopad partial dec', () => dec('aes-128-cbc', key, v, Buffer.alloc(15), { noPad: true }));
  show('bad decrypt', () => dec('aes-128-cbc', key, v, Buffer.alloc(16)));
  show('wrong key', () => dec('aes-128-cbc', Buffer.alloc(16, 8), v, enc('aes-128-cbc', key, v, Buffer.from('attack at dawn'))));
  show('short final', () => dec('aes-128-cbc', key, v, Buffer.alloc(20)));
  show('nopad keeps padding', () => dec('aes-128-cbc', key, v, enc('aes-128-cbc', key, v, Buffer.from('x')), { noPad: true }));
  show('ecb text', () => enc('aes-256-ecb', Buffer.alloc(32, 1), null, 'text to encrypt').toString('base64'));
  show('ecb empty iv', () => enc('aes-128-ecb', key, Buffer.alloc(0), 'x').toString('hex'));
}

// Encodings on update()/final(), including UTF-8 split across blocks.
{
  const key = Buffer.alloc(32, 3), v = Buffer.alloc(16, 4);
  const c = crypto.createCipheriv('aes-256-cbc', key, v);
  const b64 = c.update('héllo wörld ☃ snowman', 'utf8', 'base64') + c.final('base64');
  console.log('base64 out', b64);
  const d = crypto.createDecipheriv('aes-256-cbc', key, v);
  let s = '';
  const raw = Buffer.from(b64, 'base64');
  for (let i = 0; i < raw.length; i += 5) s += d.update(raw.subarray(i, i + 5), undefined, 'utf8');
  s += d.final('utf8');
  console.log('utf8 back', s);
  const c2 = crypto.createCipheriv('aes-256-ctr', key, v);
  console.log('hex in/out', c2.update('00112233', 'hex', 'hex') + c2.final('hex'));
  const c3 = crypto.createCipheriv('aes-256-ctr', 'k'.repeat(32), 'i'.repeat(16));
  console.log('string key iv', c3.update('latin ÿ', 'latin1', 'hex'));
}

// GCM test cases 2–6 (McGrew & Viega) and AES-256 test case 16.
{
  const K = hex('feffe9928665731c6d6a8f9467308308');
  const P = hex('d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39');
  const A = hex('feedfacedeadbeeffeedfacedeadbeefabaddad2');
  const gcm = (key, ivv, aad, p, tagLen) => {
    const c = crypto.createCipheriv(key.length === 16 ? 'aes-128-gcm' : 'aes-256-gcm', key, ivv, tagLen ? { authTagLength: tagLen } : undefined);
    if (aad) c.setAAD(aad);
    const ct = Buffer.concat([c.update(p), c.final()]);
    return ct.toString('hex') + ' tag ' + c.getAuthTag().toString('hex');
  };
  show('gcm tc2', () => gcm(Buffer.alloc(16), Buffer.alloc(12), null, Buffer.alloc(16)));
  show('gcm tc3', () => gcm(K, hex('cafebabefacedbaddecaf888'), null, Buffer.concat([P, hex('b16aedf5aa0de657ba637b391aafd255')]).subarray(0, 64)));
  show('gcm tc4', () => gcm(K, hex('cafebabefacedbaddecaf888'), A, P));
  show('gcm tc5 64-bit iv', () => gcm(K, hex('cafebabefacedbad'), A, P));
  show('gcm tc6 480-bit iv', () => gcm(K, hex('9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b'), A, P));
  show('gcm tc16', () => gcm(hex('feffe9928665731c6d6a8f9467308308feffe9928665731c6d6a8f9467308308'), hex('cafebabefacedbaddecaf888'), A, P));
  show('gcm tag 8', () => gcm(K, hex('cafebabefacedbaddecaf888'), A, P, 8));
  show('gcm empty', () => gcm(K, hex('cafebabefacedbaddecaf888'), null, Buffer.alloc(0)));
  show('gcm aad only', () => gcm(K, hex('cafebabefacedbaddecaf888'), A, Buffer.alloc(0)));
  // Decryption: success, tampering, missing / wrong-length tags, chunked.
  const c = crypto.createCipheriv('aes-128-gcm', K, hex('cafebabefacedbaddecaf888'));
  c.setAAD(A);
  const ct = Buffer.concat([c.update(P), c.final()]);
  const tag = c.getAuthTag();
  const open = (ctx, t, aad, chunk) => {
    const d = crypto.createDecipheriv('aes-128-gcm', K, hex('cafebabefacedbaddecaf888'));
    if (aad) d.setAAD(aad);
    if (t) d.setAuthTag(t);
    const parts = [];
    for (let i = 0; i < ctx.length; i += chunk || ctx.length) parts.push(d.update(ctx.subarray(i, i + (chunk || ctx.length))));
    parts.push(d.final());
    return Buffer.concat(parts).equals(P);
  };
  show('gcm open', () => open(ct, tag, A));
  show('gcm open chunked', () => open(ct, tag, A, 7));
  show('gcm open short tag', () => open(ct, tag.subarray(0, 12), A));
  show('gcm tampered', () => { const x = Buffer.from(ct); x[3] ^= 1; return open(x, tag, A); });
  show('gcm wrong aad', () => open(ct, tag, Buffer.from('nope')));
  show('gcm no tag', () => open(ct, null, A));
  show('gcm tag len 5', () => open(ct, tag.subarray(0, 5), A));
  show('gcm tag twice', () => { const d = crypto.createDecipheriv('aes-128-gcm', K, Buffer.alloc(12)); d.setAuthTag(tag); d.setAuthTag(tag); });
  show('gcm tag vs option', () => crypto.createDecipheriv('aes-128-gcm', K, Buffer.alloc(12), { authTagLength: 8 }).setAuthTag(tag));
  show('gcm bad option', () => crypto.createCipheriv('aes-128-gcm', K, Buffer.alloc(12), { authTagLength: 7 }));
  show('gcm getAuthTag early', () => crypto.createCipheriv('aes-128-gcm', K, Buffer.alloc(12)).getAuthTag());
  show('gcm aad after data', () => { const x = crypto.createCipheriv('aes-128-gcm', K, Buffer.alloc(12)); x.update('a'); x.setAAD(A); });
  show('gcm empty iv', () => crypto.createCipheriv('aes-128-gcm', K, Buffer.alloc(0)));
  show('aria-128-gcm', () => gcm.call(null, K, Buffer.alloc(12), A, P).length);
  show('aria gcm', () => {
    const x = crypto.createCipheriv('aria-128-gcm', K, Buffer.alloc(12));
    x.setAAD(A);
    return Buffer.concat([x.update(P), x.final()]).toString('hex') + ' ' + x.getAuthTag().toString('hex');
  });
}

// RFC 8439 §2.4.2 (ChaCha20) and §2.8.2 (AEAD).
{
  const key = hex('000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f');
  const sunscreen = "Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";
  // OpenSSL's 16-byte IV: a 32-bit little-endian counter, then the nonce.
  show('chacha20', () => enc('chacha20', key, hex('01000000 000000000000004a00000000'), sunscreen));
  const c = crypto.createCipheriv('chacha20-poly1305', hex('808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f'),
    hex('070000004041424344454647'), { authTagLength: 16 });
  c.setAAD(hex('50515253c0c1c2c3c4c5c6c7'));
  const ct = Buffer.concat([c.update(sunscreen), c.final()]);
  console.log('chacha20-poly1305', ct.toString('hex'), c.getAuthTag().toString('hex'));
  const d = crypto.createDecipheriv('chacha20-poly1305', hex('808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f'),
    hex('070000004041424344454647'), { authTagLength: 16 });
  d.setAAD(hex('50515253c0c1c2c3c4c5c6c7'));
  d.setAuthTag(c.getAuthTag());
  console.log('chacha20-poly1305 open', Buffer.concat([d.update(ct.subarray(0, 50)), d.update(ct.subarray(50)), d.final()]).toString());
  const bad = crypto.createDecipheriv('chacha20-poly1305', Buffer.alloc(32), Buffer.alloc(12));
  bad.setAuthTag(Buffer.alloc(16));
  show('chacha20-poly1305 bad tag', () => Buffer.concat([bad.update(ct), bad.final()]));
}

// The other block ciphers (outputs recorded from Node / OpenSSL).
for (const name of ['aes-192-cbc', 'aria-128-cbc', 'aria-256-ctr', 'aria-192-ofb', 'camellia-128-cbc', 'camellia-256-cfb',
  'camellia-192-ecb', 'sm4-cbc', 'sm4-ctr', 'des-ede3-cbc', 'des-ede3', 'des-ede-cbc', 'des-ede3-cfb', 'des-ede3-ofb',
  'aes128', 'des3', 'sm4', 'camellia256', 'aes-128-cfb8', 'des-ede3-cfb8']) {
  show(name, () => {
    const info = crypto.getCipherInfo(name);
    const key = Buffer.alloc(info.keyLength, 0x5a);
    const ivv = info.ivLength ? Buffer.alloc(info.ivLength, 0xa5) : null;
    const msg = Buffer.from('The quick brown fox jumps over the lazy dog');
    const ct = enc(name, key, ivv, msg);
    return ct.toString('hex') + ' ' + dec(name, key, ivv, ct).equals(msg);
  });
}

// getCipherInfo / getCiphers.
for (const n of ['aes-128-cbc', 'AES-256-GCM', 'aes128', 'id-aes192-GCM', 'des-ede3', 'des3', 'chacha20', 'chacha20-poly1305',
  'aes-128-cfb8', 'sm4', 'camellia128', 'nope', 419, 901, 1018]) {
  show('info ' + n, () => crypto.getCipherInfo(n));
}
show('info gcm iv 8', () => crypto.getCipherInfo('aes-128-gcm', { ivLength: 8 }));
show('info cbc iv 8', () => crypto.getCipherInfo('aes-128-cbc', { ivLength: 8 }));
show('info cbc key 16', () => crypto.getCipherInfo('aes-128-cbc', { keyLength: 16 }));
show('info cbc key 8', () => crypto.getCipherInfo('aes-128-cbc', { keyLength: 8 }));
show('info bad', () => crypto.getCipherInfo({}));
{
  const list = crypto.getCiphers();
  show('getCiphers has', () => ['aes-256-gcm', 'aes-128-ctr', 'chacha20-poly1305', 'des-ede3-cbc', 'id-aes128-GCM'].every((n) => list.includes(n)));
  show('getCiphers all info', () => list.every((n) => crypto.getCipherInfo(n) !== undefined));
}

// Argument errors.
show('short key', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(15), Buffer.alloc(16)));
show('short iv', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(15)));
show('ecb with iv', () => crypto.createCipheriv('aes-128-ecb', Buffer.alloc(16), Buffer.alloc(16)));
show('no iv', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16)));
show('unknown cipher', () => crypto.createCipheriv('aes-128-nope', Buffer.alloc(16), Buffer.alloc(16)));
show('bad key type', () => crypto.createCipheriv('aes-128-cbc', 1, Buffer.alloc(16)));
show('bad name type', () => crypto.createCipheriv(5, Buffer.alloc(16), Buffer.alloc(16)));
show('chacha iv 16', () => crypto.createCipheriv('chacha20-poly1305', Buffer.alloc(32), Buffer.alloc(16)));
show('keyobject key', () => enc('aes-128-cbc', crypto.createSecretKey(Buffer.alloc(16, 1)), Buffer.alloc(16), 'x'));
show('public keyobject key', () => crypto.createCipheriv('aes-128-cbc', crypto.generateKeyPairSync('ed25519').publicKey, Buffer.alloc(16)));
{
  const c = crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16));
  c.final();
  show('update after final', () => c.update('x'));
  show('final twice', () => c.final());
  show('padding after final', () => c.setAutoPadding(false));
  show('cbc getAuthTag', () => c.getAuthTag());
  show('cbc setAAD', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16)).setAAD(Buffer.alloc(1)));
  show('cipher setAuthTag', () => typeof crypto.createCipheriv('aes-128-gcm', Buffer.alloc(16), Buffer.alloc(12)).setAuthTag);
  show('update bad data', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16)).update(5));
  show('instanceof', () => crypto.createCipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16)) instanceof crypto.Cipheriv);
}

// Streams: write/read and pipe.
{
  const key = Buffer.alloc(16, 1), v = Buffer.alloc(16, 2);
  const c = crypto.createCipheriv('aes-128-cbc', key, v);
  const chunks = [];
  c.on('data', (d) => chunks.push(d));
  c.on('end', () => {
    const ct = Buffer.concat(chunks);
    console.log('stream ct', ct.toString('hex'));
    const d = crypto.createDecipheriv('aes-128-cbc', key, v);
    let out = '';
    d.setEncoding('utf8');
    d.on('data', (s) => { out += s; });
    d.on('end', () => console.log('stream pt', out));
    Readable.from([ct.subarray(0, 5), ct.subarray(5)]).pipe(d);
  });
  c.write('streamed ');
  c.write(Buffer.from('plain'));
  c.end('text');
}
{
  const d = crypto.createDecipheriv('aes-128-cbc', Buffer.alloc(16), Buffer.alloc(16));
  d.on('error', (e) => console.log('stream error', e.code, e.message));
  d.on('data', () => {});
  d.end(Buffer.alloc(16));
}
