// `utf16le` encode / decode over generated strings and byte runs: ASCII,
// 2-byte, 3-byte (CJK, Hangul), astral pairs, lone surrogates and odd
// lengths, in runs long and short enough to cross the block paths, plus
// `write`, `byteLength` and slices of ropes. A digest per case keeps the
// output short; the seed may be given as the first argument (for
// differential runs against Node).
let seed = +(process.argv[2] || 99);
const N = +(process.argv[3] || 300);
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
const pieces = ['a', 'hello ', 'é', 'ü', 'Ω', '日本語', 'テキスト', '한국어', '中文字',
  '\u{1F600}', '\u{10348}', '\uD800', '\uDFFF', '\uDBFF\uDBFF', '￿', 'ࠀ', '߿',
  '\u007F', '\u0080', '', 'x'.repeat(17), '漢'.repeat(9), '\0'];
function genStr() {
  let s = '';
  const n = rnd(4) === 0 ? rnd(300) : rnd(25);
  for (let i = 0; i < n; i++) {
    const p = pieces[rnd(pieces.length)];
    s += rnd(3) === 0 ? p.repeat(rnd(12) + 1) : p;
  }
  return s;
}
function digest(buf) {
  let h = 2166136261;
  for (let i = 0; i < buf.length; i++) h = Math.imul(h ^ buf[i], 16777619) >>> 0;
  return buf.length + ':' + h.toString(16);
}
function strDigest(s) {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 16777619) >>> 0;
  return s.length + ':' + h.toString(16);
}
for (let i = 0; i < N; i++) {
  const s = genStr();
  const sliced = (s + s).slice(1, 1 + s.length);
  const b = Buffer.from(s, 'utf16le');
  const out = [digest(b), digest(Buffer.from(sliced, 'ucs2')), Buffer.byteLength(s, 'utf16le')];
  // Decode whole, from an odd offset, and of random bytes.
  out.push(strDigest(b.toString('utf16le')), b.toString('utf16le') === s);
  out.push(strDigest(b.toString('utf16le', 1)), strDigest(b.subarray(0, b.length - 1).toString('ucs2')));
  const raw = Buffer.alloc(rnd(80) * 2 + rnd(2));
  for (let j = 0; j < raw.length; j++) raw[j] = rnd(4) === 0 ? 0xD8 + rnd(8) : rnd(3) === 0 ? 0 : rnd(256);
  const back = raw.toString('utf16le');
  out.push(strDigest(back), digest(Buffer.from(back, 'utf16le')));
  // `write` of whole characters only.
  const w = Buffer.alloc(rnd(40));
  out.push(w.write(s, 'utf16le'), digest(w));
  console.log(i, out.join(' '));
}
const big = '日本語のテキスト漢字한국어中文'.repeat(5000);
const bigMixed = ('hello 世界 Ünïcödé \u{1F600} ').repeat(3000);
for (const s of [big, bigMixed, big.slice(3, -3), 'a'.repeat(70000) + '\uD800']) {
  const b = Buffer.from(s, 'utf16le');
  console.log(digest(b), b.toString('utf16le') === s, strDigest(b.toString('utf16le', 3)));
}
