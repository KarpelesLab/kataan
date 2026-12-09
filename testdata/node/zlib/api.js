// node:zlib's surface: exports, constants, codes, the legacy constant
// names, classes and their prototype chains, stream internals Node exposes
// (_handle, _level, _chunkSize, flush flags), crc32, and the stream methods
// (flush, params, reset, close, bytesWritten, info).
"use strict";
const zlib = require("zlib");
const { Transform } = require("stream");
const C = zlib.constants;

console.log("keys:", Object.keys(zlib).join(","));
console.log("constants:", JSON.stringify(Object.keys(C).map((k) => k + "=" + C[k])));
console.log("constants proto:", Object.getPrototypeOf(C), "frozen", Object.isFrozen(C));
const cd = Object.getOwnPropertyDescriptor(zlib, "constants");
console.log("constants descriptor:", cd.writable, cd.enumerable, cd.configurable);
console.log("codes:", JSON.stringify(zlib.codes), Object.isFrozen(zlib.codes));
const legacy = Object.getOwnPropertyNames(zlib).filter((k) => /^[A-Z_]+$/.test(k));
console.log("legacy:", legacy.length, legacy.join(","));
const ld = Object.getOwnPropertyDescriptor(zlib, "Z_SYNC_FLUSH");
console.log("legacy descriptor:", ld.value, ld.writable, ld.enumerable, ld.configurable);
console.log("no brotli legacy:", "BROTLI_MODE_TEXT" in zlib);

for (const name of ["Deflate", "Inflate", "Gzip", "Gunzip", "DeflateRaw", "InflateRaw", "Unzip", "BrotliCompress", "BrotliDecompress"]) {
  const Ctor = zlib[name];
  const viaNew = new Ctor();
  const viaCall = Ctor();
  const viaFactory = zlib["create" + name]();
  const parent = Object.getPrototypeOf(Ctor.prototype).constructor.name;
  const grand = Object.getPrototypeOf(Object.getPrototypeOf(Ctor.prototype)).constructor.name;
  console.log(name, Ctor.name, Ctor.length, parent, grand,
    viaNew instanceof Ctor, viaCall instanceof Ctor, viaFactory instanceof Ctor, viaNew instanceof Transform,
    typeof viaNew._handle, viaNew._closed, viaNew.bytesWritten, viaNew._chunkSize,
    viaNew._defaultFlushFlag, viaNew._finishFlushFlag, viaNew._defaultFullFlushFlag,
    viaNew._level, viaNew._strategy, typeof viaNew.params);
  viaNew.close(); viaCall.close(); viaFactory.close();
}
console.log("function lengths:", zlib.gzip.length, zlib.gzipSync.length, zlib.createGzip.length, zlib.crc32.length);
console.log("names:", zlib.gzip.name, zlib.inflateSync.name);
const custom = zlib.createDeflate({ level: 3, strategy: C.Z_RLE, chunkSize: 1024, flush: C.Z_SYNC_FLUSH, finishFlush: C.Z_FULL_FLUSH });
console.log("custom:", custom._level, custom._strategy, custom._chunkSize, custom._defaultFlushFlag, custom._finishFlushFlag);
custom.close();

// crc32.
console.log("crc32:", zlib.crc32("hello"), zlib.crc32("world", zlib.crc32("hello ")), zlib.crc32(""),
  zlib.crc32(Buffer.from([1, 2, 3])), zlib.crc32(new Uint16Array([1, 2])), zlib.crc32("héllo €"),
  zlib.crc32(Buffer.alloc(100000, 7)), zlib.crc32("abc", 4294967295));

// Sync output headers that do not depend on the compressor's choices.
const gz = zlib.gzipSync("abc");
console.log("gzip header:", gz[0], gz[1], gz[2], gz[3]);
const df = zlib.deflateSync("abc");
console.log("zlib header check:", ((df[0] << 8) | df[1]) % 31, df[0] & 15, df[0] >> 4);
console.log("zlib small window:", zlib.deflateSync("abc", { windowBits: 9 })[0] >> 4);
const dfd = zlib.deflateSync("abc", { dictionary: Buffer.from("abc") });
console.log("zlib FDICT:", (dfd[1] >> 5) & 1, dfd.readUInt32BE(2));
console.log("brotli quality:", zlib.brotliDecompressSync(zlib.brotliCompressSync("abc".repeat(1000), { params: { [C.BROTLI_PARAM_QUALITY]: 0 } })).length);
console.log("level 0 stores:", zlib.deflateRawSync(Buffer.alloc(100, 1), { level: 0 }).length);

// info.
const info = zlib.gzipSync("hi", { info: true });
console.log("info:", Object.keys(info).join(","), info.engine.constructor.name, zlib.gunzipSync(info.buffer).toString(), info.engine._closed);

// Streams.
const steps = [];

steps.push((next) => {
  const g = zlib.createGzip();
  const chunks = [];
  g.on("data", (c) => chunks.push(c));
  g.write(Buffer.alloc(1000, "a"));
  g.flush(() => {
    // A full flush makes everything so far decodable.
    const sofar = zlib.gunzipSync(Buffer.concat(chunks), { finishFlush: C.Z_SYNC_FLUSH });
    console.log("flush:", sofar.length, g.bytesWritten);
    g.end("xyz");
  });
  g.on("end", () => {
    console.log("end:", zlib.gunzipSync(Buffer.concat(chunks)).length, "bytesWritten", g.bytesWritten, "bytesRead", g.bytesRead);
  });
  g.on("close", () => { console.log("close:", g._closed, g.destroyed); next(); });
});

steps.push((next) => {
  const d = zlib.createDeflate({ level: 1 });
  const chunks = [];
  d.on("data", (c) => chunks.push(c));
  d.write(Buffer.alloc(5000, "q"));
  d.params(9, C.Z_FILTERED, (err) => {
    console.log("params:", err, d._level, d._strategy);
    d.params(9, C.Z_FILTERED, () => {
      console.log("params unchanged");
      d.end(Buffer.alloc(5000, "r"));
    });
  });
  d.on("end", () => {
    const out = zlib.inflateSync(Buffer.concat(chunks)).toString();
    console.log("params output:", out.length, out[0], out[9999]);
    next();
  });
});

steps.push((next) => {
  const d = zlib.createDeflateRaw();
  const chunks = [];
  d.on("data", (c) => chunks.push(c));
  d.write("first stream data");
  d.reset();
  d.end("second");
  d.on("end", () => {
    // After reset() the engine starts a new stream; the old data is dropped.
    console.log("reset:", zlib.inflateRawSync(Buffer.concat(chunks), { finishFlush: C.Z_SYNC_FLUSH }).toString().slice(-6));
    next();
  });
});

steps.push((next) => {
  const d = zlib.createInflate();
  d.close(() => {
    console.log("close callback:", d._closed, d.destroyed);
    next();
  });
  console.log("close sync:", d._closed, d.destroyed);
});

steps.push((next) => {
  const g = zlib.createGunzip({ chunkSize: 1024 });
  const sizes = [];
  g.on("data", (c) => sizes.push(c.length));
  g.on("end", () => {
    console.log("gunzip chunk sizes:", sizes.length, sizes[0], sizes[sizes.length - 1], sizes.reduce((a, b) => a + b, 0));
    next();
  });
  g.end(zlib.gzipSync(Buffer.alloc(40000, "q")));
});

steps.push((next) => {
  const g = zlib.createGunzip();
  const sizes = [];
  g.on("data", (c) => sizes.push(c.length));
  g.on("end", () => {
    console.log("gunzip default chunks:", sizes.join(","));
    next();
  });
  g.end(zlib.gzipSync(Buffer.alloc(40000, "q")));
});

steps.push((next) => {
  // A sync-flush stream emits decodable output on each write.
  const g = zlib.createDeflate({ flush: C.Z_SYNC_FLUSH });
  const chunks = [];
  g.on("data", (c) => chunks.push(c));
  g.write("hello", () => {
    setImmediate(() => {
      console.log("sync flush write:", zlib.inflateSync(Buffer.concat(chunks), { finishFlush: C.Z_SYNC_FLUSH }).toString());
      g.end();
      next();
    });
  });
});

steps.push((next) => {
  // Flush after end: the callback runs once the stream finished.
  const g = zlib.createGzip();
  g.resume();
  g.end("abc");
  g.flush(() => {
    console.log("flush after end:", g.writableEnded);
    next();
  });
});

steps.push((next) => {
  // A brotli stream with Unicode input through setEncoding on the decoder.
  const enc = zlib.createBrotliCompress({ params: { [C.BROTLI_PARAM_QUALITY]: 4 } });
  const dec = zlib.createBrotliDecompress();
  dec.setEncoding("utf8");
  let s = "";
  dec.on("data", (c) => { s += c; });
  dec.on("end", () => {
    console.log("brotli text:", s.length, s.slice(0, 12));
    next();
  });
  enc.pipe(dec);
  enc.end("héllo € ".repeat(500));
});

(function run() {
  const s = steps.shift();
  if (s) s(run);
})();
