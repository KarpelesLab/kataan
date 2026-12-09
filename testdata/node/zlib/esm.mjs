// node:zlib as an ES module: the named exports, the default export, and
// the promisified convenience functions.
import zlib, { gzipSync, gunzipSync, constants, crc32, createGzip, Gzip, brotliCompress } from "node:zlib";
import * as ns from "zlib";
import { promisify } from "node:util";

console.log(Object.keys(ns).sort().join(","));
console.log(ns.default === zlib, gzipSync === zlib.gzipSync, constants.Z_BEST_COMPRESSION, crc32("esm"));
console.log(gunzipSync(gzipSync("from esm")).toString(), createGzip() instanceof Gzip);
const out = await promisify(brotliCompress)("awaited brotli");
console.log(zlib.brotliDecompressSync(out).toString());
