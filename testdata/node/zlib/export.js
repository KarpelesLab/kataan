// Prints, as JSON, what this runtime compresses for each input and option
// set, for verify.js to decompress with Node's real zlib / brotli (the
// kataan -> Node direction of the round trip; tests/host_node_zlib.rs runs
// it when `node` is installed).
"use strict";
const zlib = require("zlib");
const inputs = require("./inputs.js");
const C = zlib.constants;
const DICT = Buffer.from("lorem ipsum dolor sit amet consectetur adipiscing elit ");

const specs = [
  ["gzip", {}], ["gzip", { level: 1 }], ["gzip", { level: 9 }], ["gzip", { level: 0 }],
  ["gzip", { strategy: C.Z_HUFFMAN_ONLY }], ["gzip", { strategy: C.Z_RLE }],
  ["gzip", { strategy: C.Z_FIXED }], ["gzip", { strategy: C.Z_FILTERED }],
  ["gzip", { memLevel: 1 }],
  ["deflate", {}], ["deflate", { windowBits: 9 }], ["deflate", { windowBits: 8, level: 9 }],
  ["deflate", { dictionary: "DICT" }],
  ["deflateRaw", {}], ["deflateRaw", { windowBits: 10 }], ["deflateRaw", { dictionary: "DICT" }],
  ["brotliCompress", {}], ["brotliCompress", { params: { [C.BROTLI_PARAM_QUALITY]: 0 } }],
  ["brotliCompress", { params: { [C.BROTLI_PARAM_QUALITY]: 5 } }],
];
const out = [];
for (const [fn, o] of specs) {
  const opts = Object.assign({}, o);
  if (opts.dictionary) opts.dictionary = DICT;
  for (const name of Object.keys(inputs)) {
    out.push({ fn, opts: o, input: name, data: zlib[fn + "Sync"](inputs[name], opts).toString("base64") });
  }
}

// Streams: sync flushes between writes, and many small writes.
function streamed(Ctor, flush, pieces) {
  const z = new Ctor();
  const chunks = [];
  z.on("data", (c) => chunks.push(c));
  return new Promise((resolve) => {
    z.on("end", () => resolve(Buffer.concat(chunks).toString("base64")));
    let i = 0;
    const next = () => {
      if (i === pieces.length) { z.end(); return; }
      z.write(pieces[i++]);
      if (flush === null) next();
      else z.flush(flush, next);
    };
    next();
  });
}
const pieces = [];
for (let i = 0; i < inputs.mixed.length; i += 9000) pieces.push(inputs.mixed.subarray(i, i + 9000));
Promise.all([
  streamed(zlib.Gzip, C.Z_SYNC_FLUSH, pieces),
  streamed(zlib.Deflate, C.Z_FULL_FLUSH, pieces),
  streamed(zlib.DeflateRaw, C.Z_PARTIAL_FLUSH, pieces),
  streamed(zlib.DeflateRaw, C.Z_BLOCK, pieces),
  streamed(zlib.Gzip, null, pieces),
  streamed(zlib.BrotliCompress, null, pieces),
]).then((s) => {
  const names = ["gzip", "deflate", "deflateRaw", "deflateRaw", "gzip", "brotliCompress"];
  s.forEach((data, i) => out.push({ fn: names[i], opts: { stream: i }, input: "mixed", data }));
  process.stdout.write(JSON.stringify(out) + "\n");
});
