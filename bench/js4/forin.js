// for…in enumeration (original): summing own enumerable properties of small
// records, counting keys of a dictionary-like object, and walking inherited
// enumerable keys through a prototype.
const N = typeof FI_N === 'number' ? FI_N : 800000;

const recs = [];
for (let i = 0; i < 64; i++) recs.push({ a: i, b: i * 2, c: i & 7, d: 1, e: i % 5 });
const dict = {};
for (let i = 0; i < 40; i++) dict['k' + i] = i;
const base = { p: 1, q: 2 };
const child = Object.create(base);
child.r = 3;
child.s = 4;

let sum = 0, keys = 0;
for (let n = 0; n < N; n++) {
  const o = recs[n & 63];
  for (const k in o) sum += o[k];
  if ((n & 15) === 0) for (const k in dict) { keys++; sum += dict[k]; }
  for (const k in child) sum += child[k] + k.length;
}
console.log(sum, keys);
