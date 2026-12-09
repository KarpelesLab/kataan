// node:zlib errors: corrupt / truncated data (zlib's messages, codes and
// errnos), option and argument validation, maxOutputLength, dictionaries,
// and errors through the callback and stream APIs.
"use strict";
const zlib = require("zlib");
const C = zlib.constants;

function show(e) {
  return e.name + " " + JSON.stringify(e.code) + " " + e.errno + " " + JSON.stringify(e.message);
}
function t(name, f) {
  try {
    const r = f();
    console.log(name, "->", Buffer.isBuffer(r) ? "Buffer(" + r.length + ") " + JSON.stringify(r.toString("latin1").slice(0, 40)) : r);
  } catch (e) {
    console.log(name, "!!", show(e));
  }
}

const gz = zlib.gzipSync("hello world");
const df = zlib.deflateSync("hello world");
const raw = zlib.deflateRawSync("hello world");
const br = zlib.brotliCompressSync("hello world hello world");

// Corrupt and truncated input.
t("gunzip garbage", () => zlib.gunzipSync(Buffer.from("garbage data here")));
t("inflate garbage", () => zlib.inflateSync(Buffer.from("garbage data here")));
t("inflateRaw bad block type", () => zlib.inflateRawSync(Buffer.from([0xff, 0xff, 0xff, 0xff])));
t("gunzip header only", () => zlib.gunzipSync(gz.subarray(0, 10)));
t("gunzip truncated", () => zlib.gunzipSync(gz.subarray(0, gz.length - 3)));
t("gunzip truncated sync-flush", () => zlib.gunzipSync(gz.subarray(0, gz.length - 3), { finishFlush: C.Z_SYNC_FLUSH }));
t("inflate truncated", () => zlib.inflateSync(df.subarray(0, df.length - 1)));
t("inflateRaw truncated", () => zlib.inflateRawSync(raw.subarray(0, 4)));
t("brotli truncated", () => zlib.brotliDecompressSync(br.subarray(0, 5)));
t("gunzip trailing garbage", () => zlib.gunzipSync(Buffer.concat([gz, Buffer.from("xyz")])));
t("gunzip trailing zeros", () => zlib.gunzipSync(Buffer.concat([gz, Buffer.alloc(5), Buffer.from("junk")])));
t("gunzip bad second method", () => zlib.gunzipSync(Buffer.concat([gz, Buffer.from([0x1f, 0x8b, 1, 2, 3])])));
const badCrc = Buffer.from(gz); badCrc[badCrc.length - 6] ^= 1;
t("gunzip crc", () => zlib.gunzipSync(badCrc));
const badLen = Buffer.from(gz); badLen[badLen.length - 2] ^= 1;
t("gunzip length", () => zlib.gunzipSync(badLen));
const badAdler = Buffer.from(df); badAdler[badAdler.length - 1] ^= 1;
t("inflate adler", () => zlib.inflateSync(badAdler));
t("inflate header check", () => zlib.inflateSync(Buffer.from([0x79, 0x9c, 1, 2, 3])));
t("inflate method", () => zlib.inflateSync(Buffer.from([0x77, 0x85, 1, 2, 3])));
t("inflate trailing", () => zlib.inflateSync(Buffer.concat([df, Buffer.from("abc")])));
t("inflateRaw trailing", () => zlib.inflateRawSync(Buffer.concat([raw, Buffer.from("abc")])));
t("unzip garbage", () => zlib.unzipSync(Buffer.from("garbage")));
t("unzip 1f only", () => zlib.unzipSync(Buffer.from([0x1f])));
t("empty gunzip", () => zlib.gunzipSync(Buffer.alloc(0)));
t("empty inflate", () => zlib.inflateSync(Buffer.alloc(0)));
t("empty inflateRaw", () => zlib.inflateRawSync(Buffer.alloc(0)));
t("empty unzip", () => zlib.unzipSync(Buffer.alloc(0)));
t("empty brotli", () => zlib.brotliDecompressSync(Buffer.alloc(0)));
t("inflate window too small", () => zlib.inflateSync(df, { windowBits: 9 }));
t("inflate window 0", () => zlib.inflateSync(df, { windowBits: 0 }));
t("inflate small window stream", () => zlib.inflateSync(zlib.deflateSync("abc", { windowBits: 9 }), { windowBits: 10 }));

// maxOutputLength.
t("maxOutputLength gunzip", () => zlib.gunzipSync(zlib.gzipSync(Buffer.alloc(1000)), { maxOutputLength: 100 }));
t("maxOutputLength brotli", () => zlib.brotliDecompressSync(zlib.brotliCompressSync(Buffer.alloc(1000)), { maxOutputLength: 999 }));
t("maxOutputLength exact", () => zlib.inflateSync(zlib.deflateSync(Buffer.alloc(1000)), { maxOutputLength: 1000 }));
t("maxOutputLength compress", () => zlib.gzipSync(Buffer.alloc(1000), { maxOutputLength: 5 }));

// Dictionaries.
const dict = Buffer.from("hello");
const withDict = zlib.deflateSync("hello hello", { dictionary: dict });
t("dict ok", () => zlib.inflateSync(withDict, { dictionary: dict }));
t("dict missing", () => zlib.inflateSync(withDict));
t("dict wrong", () => zlib.inflateSync(withDict, { dictionary: Buffer.from("nope") }));
t("dict raw", () => zlib.inflateRawSync(zlib.deflateRawSync("hello hello", { dictionary: dict }), { dictionary: dict }));
t("dict arraybuffer", () => zlib.inflateSync(withDict, { dictionary: new Uint8Array(dict).buffer }));
t("dict gzip ignored", () => zlib.gunzipSync(zlib.gzipSync("hello", { dictionary: dict }), { dictionary: dict }));
t("dict type", () => zlib.deflateSync("hello", { dictionary: "hello" }));

// Option validation.
t("level 10", () => zlib.gzipSync("a", { level: 10 }));
t("level -2", () => zlib.gzipSync("a", { level: -2 }));
t("level string", () => zlib.gzipSync("a", { level: "1" }));
t("level null", () => zlib.gzipSync("a", { level: null }));
t("level NaN", () => zlib.gunzipSync(zlib.gzipSync("a", { level: NaN })));
t("level Infinity", () => zlib.gzipSync("a", { level: Infinity }));
t("gzip windowBits 8", () => zlib.gzipSync("a", { windowBits: 8 }));
t("deflate windowBits 8", () => zlib.inflateSync(zlib.deflateSync("aaaa", { windowBits: 8 })));
t("deflate windowBits 0", () => zlib.deflateSync("a", { windowBits: 0 }));
t("inflateRaw windowBits 0", () => zlib.inflateRawSync(raw, { windowBits: 0 }));
t("windowBits 16", () => zlib.deflateSync("a", { windowBits: 16 }));
t("memLevel 0", () => zlib.gzipSync("a", { memLevel: 0 }));
t("memLevel 10", () => zlib.gzipSync("a", { memLevel: 10 }));
t("strategy 5", () => zlib.gzipSync("a", { strategy: 5 }));
t("chunkSize 10", () => zlib.gzipSync("a", { chunkSize: 10 }));
t("chunkSize Infinity", () => zlib.gzipSync("a", { chunkSize: Infinity }));
t("chunkSize NaN", () => zlib.gunzipSync(zlib.gzipSync("a", { chunkSize: NaN })));
t("flush 6", () => zlib.deflateSync("a", { flush: 6 }));
t("finishFlush -1", () => zlib.deflateSync("a", { finishFlush: -1 }));
t("brotli flush 4", () => zlib.brotliCompressSync("a", { flush: 4 }));
t("maxOutputLength 0", () => zlib.gzipSync("a", { maxOutputLength: 0 }));
t("options number", () => zlib.gunzipSync(zlib.gzipSync("hello", 5)));
t("options null", () => zlib.gunzipSync(zlib.gzipSync("hello", null)));
t("brotli param key", () => zlib.brotliCompressSync("a", { params: { 9999: 1 } }));
t("brotli param name", () => zlib.brotliCompressSync("a", { params: { quality: 1 } }));
t("brotli param value", () => zlib.brotliCompressSync("a", { params: { 1: "x" } }));
t("brotli param bool", () => zlib.brotliDecompressSync(zlib.brotliCompressSync("ok", { params: { 1: true } })));
t("brotli decoder param", () => zlib.brotliDecompressSync(br, { params: { 5: 1 } }));
t("brotli decoder param ok", () => zlib.brotliDecompressSync(br, { params: { 1: 1 } }));
t("brotli quality 12", () => zlib.brotliDecompressSync(zlib.brotliCompressSync("ok", { params: { 1: 12 } })));

// Input validation.
t("input number", () => zlib.gzipSync(5));
t("input null", () => zlib.gzipSync(null));
t("input object", () => zlib.gzipSync({}));
t("input arraybuffer", () => zlib.gunzipSync(new Uint8Array(gz).buffer));
t("input Uint16Array", () => zlib.gunzipSync(zlib.gzipSync(new Uint16Array([0x4142, 0x4344]))));
t("input DataView", () => zlib.inflateSync(new DataView(df.buffer, df.byteOffset, df.length)));
t("callback missing", () => zlib.gzip("a"));
t("callback not function", () => zlib.gzip("a", {}, 5));

// crc32.
t("crc32 bad data", () => zlib.crc32(5));
t("crc32 arraybuffer", () => zlib.crc32(new ArrayBuffer(3)));
t("crc32 negative", () => zlib.crc32("a", -1));
t("crc32 too big", () => zlib.crc32("a", 2 ** 32));
t("crc32 float", () => zlib.crc32("a", 1.5));
t("crc32 string value", () => zlib.crc32("a", "x"));

// Async errors.
zlib.gunzip(Buffer.from("nope"), (err, res) => {
  console.log("callback error:", show(err), res);
  zlib.inflate(df.subarray(0, 5), (err2) => {
    console.log("callback truncated:", show(err2));
    zlib.gunzip(zlib.gzipSync(Buffer.alloc(500)), { maxOutputLength: 10 }, (err3) => {
      console.log("callback too large:", show(err3));
      try {
        zlib.gzip(5, () => console.log("not reached"));
      } catch (err4) {
        console.log("callback bad input:", show(err4));
      }
      zlib.gzip(null, (err5, res) => {
        console.log("callback null input:", err5, zlib.gunzipSync(res).length);
        streamError();
      });
    });
  });
});

function streamError() {
  const inf = zlib.createInflate();
  inf.on("error", (e) => {
    console.log("stream error:", show(e), "destroyed", inf.destroyed, "closed", inf._closed);
    const gun = zlib.createGunzip();
    gun.on("data", (c) => console.log("truncated stream data", c.toString()));
    gun.on("error", (e2) => {
      console.log("stream truncated:", show(e2));
      const g2 = zlib.createGzip();
      g2.destroy();
      try { g2.reset(); } catch (e3) { console.log("reset after destroy:", e3.code); }
      try { zlib.createDeflate().params(10, 0); } catch (e4) { console.log("params range:", show(e4)); }
      try { zlib.createDeflate().params(1, 7); } catch (e5) { console.log("params strategy:", show(e5)); }
    });
    gun.end(gz.subarray(0, gz.length - 4));
  });
  inf.end(Buffer.from("nope"));
}
