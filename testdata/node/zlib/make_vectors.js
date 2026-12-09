// Records vectors.json: data compressed by Node's real zlib / brotli, for
// the fixtures to decompress under kataan. Run with Node 22 from this
// directory: `node make_vectors.js > vectors.json`. Not run by the tests.
"use strict";
const zlib = require("zlib");
const inputs = require("./inputs.js");
const C = zlib.constants;

const DICT = Buffer.from("lorem ipsum dolor sit amet consectetur adipiscing elit ");
const small = ["empty", "one", "hello", "utf8", "zeros", "text"];
const specs = [
  ["gzip", {}, small.concat(["random", "mixed"])],
  ["gzip", { level: 1 }, small],
  ["gzip", { level: 9 }, small],
  ["gzip", { level: 0 }, ["hello", "text"]],
  ["gzip", { strategy: C.Z_HUFFMAN_ONLY }, ["text"]],
  ["gzip", { strategy: C.Z_RLE }, ["text", "zeros"]],
  ["gzip", { strategy: C.Z_FIXED }, ["text"]],
  ["gzip", { strategy: C.Z_FILTERED }, ["text"]],
  ["deflate", {}, small.concat(["mixed"])],
  ["deflate", { windowBits: 9 }, ["text"]],
  ["deflate", { memLevel: 1, level: 9 }, ["text"]],
  ["deflate", { dictionary: DICT }, ["hello", "text"]],
  ["deflateRaw", {}, small],
  ["deflateRaw", { windowBits: 9 }, ["text"]],
  ["deflateRaw", { dictionary: DICT }, ["text"]],
  ["brotliCompress", {}, small.concat(["mixed"])],
  ["brotliCompress", { params: { [C.BROTLI_PARAM_QUALITY]: 1 } }, ["text", "random"]],
  ["brotliCompress", { params: { [C.BROTLI_PARAM_QUALITY]: 5, [C.BROTLI_PARAM_LGWIN]: 16 } }, ["text"]],
  ["brotliCompress", { params: { [C.BROTLI_PARAM_MODE]: C.BROTLI_MODE_TEXT } }, ["utf8"]],
];

function opts(o) {
  const out = {};
  for (const k of Object.keys(o)) out[k] = k === "dictionary" ? "DICT" : o[k];
  return out;
}

const vectors = [];
for (const [fn, o, names] of specs) {
  for (const name of names) {
    vectors.push({ fn, opts: opts(o), input: name, data: zlib[fn + "Sync"](inputs[name], o).toString("base64") });
  }
}

// Two gzip members, then zero padding (as tape archives have).
const two = Buffer.concat([zlib.gzipSync(inputs.hello), zlib.gzipSync(inputs.utf8)]);
const padded = Buffer.concat([zlib.gzipSync(inputs.text), Buffer.alloc(512)]);

// A deflate stream sync-flushed after each piece, with the output so far
// at every flush point.
function flushed(Ctor, pieces, kind) {
  const z = new Ctor();
  const outs = [];
  const points = [];
  z.on("data", (c) => outs.push(c));
  return new Promise((resolve) => {
    let i = 0;
    const next = () => {
      if (i === pieces.length) {
        z.end();
        z.on("end", () => resolve({ points, all: Buffer.concat(outs).toString("base64") }));
        return;
      }
      z.write(pieces[i++]);
      z.flush(kind, () => {
        points.push(Buffer.concat(outs).length);
        next();
      });
    };
    next();
  });
}

const pieces = [inputs.hello, inputs.utf8.subarray(0, 300), inputs.text.subarray(0, 5000)];
Promise.all([
  flushed(zlib.Deflate, pieces, C.Z_SYNC_FLUSH),
  flushed(zlib.Gzip, pieces, C.Z_FULL_FLUSH),
  flushed(zlib.DeflateRaw, pieces, C.Z_SYNC_FLUSH),
]).then(([deflate, gzip, raw]) => {
  const out = {
    vectors,
    twoMembers: two.toString("base64"),
    padded: padded.toString("base64"),
    flushed: { deflate, gzip, raw },
  };
  process.stdout.write(JSON.stringify(out, null, 1) + "\n");
});
