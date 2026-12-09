// Run with Node: decompresses the JSON export.js printed (path in argv[2],
// or stdin) with Node's real zlib / brotli and checks each result against
// its input. Prints one line per vector that fails, then a summary.
"use strict";
const zlib = require("zlib");
const fs = require("fs");
const inputs = require("./inputs.js");
const DICT = Buffer.from("lorem ipsum dolor sit amet consectetur adipiscing elit ");
const inverse = {
  gzip: "gunzipSync", deflate: "inflateSync", deflateRaw: "inflateRawSync", brotliCompress: "brotliDecompressSync",
};
const vectors = JSON.parse(fs.readFileSync(process.argv[2] || 0, "utf8"));
let ok = 0;
let bad = 0;
for (const v of vectors) {
  const opts = v.opts.dictionary ? { dictionary: DICT } : {};
  if (v.opts.windowBits && v.fn === "deflateRaw") opts.windowBits = v.opts.windowBits;
  try {
    const out = zlib[inverse[v.fn]](Buffer.from(v.data, "base64"), opts);
    if (out.equals(inputs[v.input])) ok++;
    else { bad++; console.log("MISMATCH", v.fn, JSON.stringify(v.opts), v.input); }
  } catch (e) {
    bad++;
    console.log("ERROR", v.fn, JSON.stringify(v.opts), v.input, e.code, e.message);
  }
}
console.log("verified " + ok + " of " + vectors.length + (bad ? ", " + bad + " failed" : ""));
