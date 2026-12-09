// The deterministic inputs the zlib fixtures compress (shared by
// make_vectors.js, which recorded vectors.json with Node 22, and the
// fixtures, which run under both Node and kataan).
"use strict";

function lcg(n, seed) {
  const out = Buffer.alloc(n);
  let x = seed >>> 0;
  for (let i = 0; i < n; i++) {
    x = (Math.imul(x, 1103515245) + 12345) >>> 0;
    out[i] = x >>> 24;
  }
  return out;
}

function text(n) {
  const words = ["lorem", "ipsum", "dolor", "sit", "amet", "consectetur", "adipiscing", "elit", "sed", "do", "eiusmod", "tempor"];
  const parts = [];
  let len = 0;
  for (let i = 0; len < n; i++) {
    const w = words[(i * 7 + (i >> 3)) % words.length] + (i % 13 === 0 ? "\n" : " ") + (i % 101 === 0 ? i + " " : "");
    parts.push(w);
    len += w.length;
  }
  return Buffer.from(parts.join("").slice(0, n), "latin1");
}

function mixed(n) {
  const out = Buffer.alloc(n);
  const t = text(n);
  const r = lcg(n, 7);
  for (let i = 0; i < n; i++) out[i] = (i >> 12) % 3 === 0 ? r[i] : (i >> 12) % 3 === 1 ? t[i] : (i >> 9) & 0xff;
  return out;
}

module.exports = {
  empty: Buffer.alloc(0),
  one: Buffer.from("x"),
  hello: Buffer.from("hello world"),
  utf8: Buffer.from("héllo wörld € 😀 ".repeat(40)),
  zeros: Buffer.alloc(100000),
  text: text(70000),
  random: lcg(20000, 1),
  mixed: mixed(120000),
};
