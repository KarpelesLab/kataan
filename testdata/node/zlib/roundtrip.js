// Round trips: data Node's real zlib / brotli compressed (vectors.json)
// decompresses to the original input, through the sync, callback and
// stream APIs; and what this runtime compresses decompresses back. Prints
// only decompressed results (compressed bytes differ between zlib
// implementations).
"use strict";
const zlib = require("zlib");
const util = require("util");
const fs = require("fs");
const path = require("path");
const inputs = require("./inputs.js");
const V = JSON.parse(fs.readFileSync(path.join(__dirname, "vectors.json"), "utf8"));
const C = zlib.constants;
const DICT = Buffer.from("lorem ipsum dolor sit amet consectetur adipiscing elit ");

const inverse = {
  gzip: "gunzip", deflate: "inflate", deflateRaw: "inflateRaw", brotliCompress: "brotliDecompress",
};
function decOpts(v) {
  return v.opts.dictionary ? { dictionary: DICT } : {};
}
function encOpts(v) {
  const o = Object.assign({}, v.opts);
  if (o.dictionary) o.dictionary = DICT;
  return o;
}
function same(a, b) { return Buffer.compare(a, b) === 0; }
function label(v) { return v.fn + " " + JSON.stringify(v.opts) + " " + v.input; }

// Sync: node's bytes decompress; ours decompress; unzip reads gzip and zlib.
for (const v of V.vectors) {
  const data = Buffer.from(v.data, "base64");
  const input = inputs[v.input];
  const out = zlib[inverse[v.fn] + "Sync"](data, decOpts(v));
  const ours = zlib[v.fn + "Sync"](input, encOpts(v));
  const back = zlib[inverse[v.fn] + "Sync"](ours, decOpts(v));
  let line = label(v) + ": " + out.length + " " + same(out, input) + " crc " + zlib.crc32(out) + " | ours " + same(back, input);
  if ((v.fn === "gzip" || v.fn === "deflate") && !v.opts.dictionary) {
    line += " | unzip " + same(zlib.unzipSync(data), input) + " " + same(zlib.unzipSync(ours), input);
  }
  console.log(line);
}

// gzip members and padding.
console.log("two members:", zlib.gunzipSync(Buffer.from(V.twoMembers, "base64")).equals(Buffer.concat([inputs.hello, inputs.utf8])));
console.log("padded:", zlib.gunzipSync(Buffer.from(V.padded, "base64")).equals(inputs.text));
console.log("our two members:", zlib.gunzipSync(Buffer.concat([zlib.gzipSync("ab"), zlib.gzipSync("cd")])).toString());

// Sync-flushed streams: every flush point decodes to the pieces so far.
const pieces = [inputs.hello, inputs.utf8.subarray(0, 300), inputs.text.subarray(0, 5000)];
for (const [k, fn] of [["deflate", "inflateSync"], ["gzip", "gunzipSync"], ["raw", "inflateRawSync"]]) {
  const f = V.flushed[k];
  const all = Buffer.from(f.all, "base64");
  const res = f.points.map((p, i) => {
    const got = zlib[fn](all.subarray(0, p), { finishFlush: C.Z_SYNC_FLUSH });
    return same(got, Buffer.concat(pieces.slice(0, i + 1)));
  });
  console.log("flushed " + k + ":", res.join(","), same(zlib[fn](all), Buffer.concat(pieces)));
}

// Our own flushes decode the same way (stream API, sync-flush each piece).
function ourFlushed(Ctor, kind, dec, done) {
  const z = new Ctor();
  const outs = [];
  z.on("data", (c) => outs.push(c));
  let i = 0;
  const res = [];
  const next = () => {
    if (i === pieces.length) {
      z.on("end", () => {
        res.push(same(zlib[dec](Buffer.concat(outs)), Buffer.concat(pieces)));
        done(res);
      });
      z.end();
      return;
    }
    z.write(pieces[i++]);
    z.flush(kind, () => {
      const got = zlib[dec](Buffer.concat(outs), { finishFlush: C.Z_SYNC_FLUSH });
      res.push(same(got, Buffer.concat(pieces.slice(0, i))));
      next();
    });
  };
  next();
}

const steps = [];
steps.push((next) => ourFlushed(zlib.Deflate, C.Z_SYNC_FLUSH, "inflateSync", (r) => { console.log("our deflate flushes:", r.join(",")); next(); }));
steps.push((next) => ourFlushed(zlib.Gzip, C.Z_FULL_FLUSH, "gunzipSync", (r) => { console.log("our gzip flushes:", r.join(",")); next(); }));
steps.push((next) => ourFlushed(zlib.DeflateRaw, C.Z_PARTIAL_FLUSH, "inflateRawSync", (r) => { console.log("our raw flushes:", r.join(",")); next(); }));

// Callback API.
steps.push((next) => {
  const v = V.vectors.find((x) => x.fn === "gzip" && x.input === "mixed");
  zlib.gunzip(Buffer.from(v.data, "base64"), (err, out) => {
    console.log("gunzip callback:", err, same(out, inputs.mixed));
    zlib.brotliCompress(inputs.text, (err2, c) => {
      zlib.brotliDecompress(c, (err3, d) => {
        console.log("brotli callback:", err2, err3, same(d, inputs.text));
        next();
      });
    });
  });
});

// util.promisify.
steps.push((next) => {
  const deflate = util.promisify(zlib.deflate);
  const inflate = util.promisify(zlib.inflate);
  deflate(inputs.utf8, { level: 9 }).then(inflate).then((out) => {
    console.log("promisify:", same(out, inputs.utf8));
    next();
  });
});

// Streams, through pipeline, in odd-sized pieces.
function feed(dst, buf, size) {
  for (let i = 0; i < buf.length; i += size) dst.write(buf.subarray(i, i + size));
  dst.end();
}
for (const [name, Enc, Dec] of [
  ["gzip", zlib.Gzip, zlib.Gunzip],
  ["deflate", zlib.Deflate, zlib.Inflate],
  ["raw", zlib.DeflateRaw, zlib.InflateRaw],
  ["brotli", zlib.BrotliCompress, zlib.BrotliDecompress],
  ["unzip", zlib.Gzip, zlib.Unzip],
]) {
  steps.push((next) => {
    const enc = new Enc();
    const dec = new Dec();
    const outs = [];
    dec.on("data", (c) => outs.push(c));
    dec.on("end", () => {
      console.log("stream " + name + ":", same(Buffer.concat(outs), inputs.mixed), "bytesWritten", enc.bytesWritten);
      next();
    });
    enc.pipe(dec);
    feed(enc, inputs.mixed, 7777);
  });
}

// Node's compressed vectors through a decompression stream, 1000 bytes at a time.
steps.push((next) => {
  const v = V.vectors.find((x) => x.fn === "brotliCompress" && x.input === "mixed");
  const data = Buffer.from(v.data, "base64");
  const dec = zlib.createBrotliDecompress();
  const outs = [];
  dec.on("data", (c) => outs.push(c));
  dec.on("end", () => {
    console.log("brotli stream of node data:", same(Buffer.concat(outs), inputs.mixed), "bytesWritten", dec.bytesWritten === data.length);
    next();
  });
  feed(dec, data, 1000);
});

steps.push((next) => {
  stream_pipeline(next);
});
function stream_pipeline(next) {
  const { pipeline, Readable, Writable } = require("stream");
  const outs = [];
  pipeline(
    Readable.from([inputs.text.subarray(0, 30000), inputs.text.subarray(30000)]),
    zlib.createDeflate({ level: 1 }),
    zlib.createInflate(),
    new Writable({ write(c, e, cb) { outs.push(c); cb(); } }),
    (err) => {
      console.log("pipeline:", err, same(Buffer.concat(outs), inputs.text));
      next();
    }
  );
}

(function run() {
  const s = steps.shift();
  if (s) s(run);
})();
