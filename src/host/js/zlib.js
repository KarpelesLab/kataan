// node:zlib (ROADMAP §4.5): the deflate / zlib / gzip / brotli Transform
// streams, the callback / sync convenience functions, crc32 and the
// constants — Node's API shape over the native engines of src/host/zlib.rs
// (`h.zlib`), which compress with the pure-Rust `compcol` codecs. The
// compressed bytes differ from real zlib's, but each side reads the other's.
// Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var Z = h.zlib;
if (!Z) {
  var unavailable = new Error("node:zlib is not available: kataan was built without the `compression` feature");
  unavailable.code = "ERR_UNKNOWN_BUILTIN_MODULE";
  throw unavailable;
}
var Buf = g.Buffer;
var BP = Buf.prototype;
var stream = lib.stream;
var Transform = stream.Transform;
var defProp = Object.defineProperty;
var kMaxLength = 9007199254740991;

// --------------------------------------------------------------- constants
var constants = Object.create(null);
[
  ["Z_NO_FLUSH", 0], ["Z_PARTIAL_FLUSH", 1], ["Z_SYNC_FLUSH", 2], ["Z_FULL_FLUSH", 3],
  ["Z_FINISH", 4], ["Z_BLOCK", 5], ["Z_OK", 0], ["Z_STREAM_END", 1], ["Z_NEED_DICT", 2],
  ["Z_ERRNO", -1], ["Z_STREAM_ERROR", -2], ["Z_DATA_ERROR", -3], ["Z_MEM_ERROR", -4],
  ["Z_BUF_ERROR", -5], ["Z_VERSION_ERROR", -6], ["Z_NO_COMPRESSION", 0], ["Z_BEST_SPEED", 1],
  ["Z_BEST_COMPRESSION", 9], ["Z_DEFAULT_COMPRESSION", -1], ["Z_FILTERED", 1],
  ["Z_HUFFMAN_ONLY", 2], ["Z_RLE", 3], ["Z_FIXED", 4], ["Z_DEFAULT_STRATEGY", 0],
  ["ZLIB_VERNUM", 4880], ["DEFLATE", 1], ["INFLATE", 2], ["GZIP", 3], ["GUNZIP", 4],
  ["DEFLATERAW", 5], ["INFLATERAW", 6], ["UNZIP", 7], ["BROTLI_DECODE", 8],
  ["BROTLI_ENCODE", 9], ["Z_MIN_WINDOWBITS", 8], ["Z_MAX_WINDOWBITS", 15],
  ["Z_DEFAULT_WINDOWBITS", 15], ["Z_MIN_CHUNK", 64], ["Z_MAX_CHUNK", Infinity],
  ["Z_DEFAULT_CHUNK", 16384], ["Z_MIN_MEMLEVEL", 1], ["Z_MAX_MEMLEVEL", 9],
  ["Z_DEFAULT_MEMLEVEL", 8], ["Z_MIN_LEVEL", -1], ["Z_MAX_LEVEL", 9], ["Z_DEFAULT_LEVEL", -1],
  ["BROTLI_OPERATION_PROCESS", 0], ["BROTLI_OPERATION_FLUSH", 1],
  ["BROTLI_OPERATION_FINISH", 2], ["BROTLI_OPERATION_EMIT_METADATA", 3],
  ["BROTLI_PARAM_MODE", 0], ["BROTLI_MODE_GENERIC", 0], ["BROTLI_MODE_TEXT", 1],
  ["BROTLI_MODE_FONT", 2], ["BROTLI_DEFAULT_MODE", 0], ["BROTLI_PARAM_QUALITY", 1],
  ["BROTLI_MIN_QUALITY", 0], ["BROTLI_MAX_QUALITY", 11], ["BROTLI_DEFAULT_QUALITY", 11],
  ["BROTLI_PARAM_LGWIN", 2], ["BROTLI_MIN_WINDOW_BITS", 10], ["BROTLI_MAX_WINDOW_BITS", 24],
  ["BROTLI_LARGE_MAX_WINDOW_BITS", 30], ["BROTLI_DEFAULT_WINDOW", 22],
  ["BROTLI_PARAM_LGBLOCK", 3], ["BROTLI_MIN_INPUT_BLOCK_BITS", 16],
  ["BROTLI_MAX_INPUT_BLOCK_BITS", 24], ["BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING", 4],
  ["BROTLI_PARAM_SIZE_HINT", 5], ["BROTLI_PARAM_LARGE_WINDOW", 6], ["BROTLI_PARAM_NPOSTFIX", 7],
  ["BROTLI_PARAM_NDIRECT", 8], ["BROTLI_DECODER_RESULT_ERROR", 0],
  ["BROTLI_DECODER_RESULT_SUCCESS", 1], ["BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT", 2],
  ["BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT", 3],
  ["BROTLI_DECODER_PARAM_DISABLE_RING_BUFFER_REALLOCATION", 0],
  ["BROTLI_DECODER_PARAM_LARGE_WINDOW", 1], ["BROTLI_DECODER_NO_ERROR", 0],
  ["BROTLI_DECODER_SUCCESS", 1], ["BROTLI_DECODER_NEEDS_MORE_INPUT", 2],
  ["BROTLI_DECODER_NEEDS_MORE_OUTPUT", 3],
  ["BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_NIBBLE", -1],
  ["BROTLI_DECODER_ERROR_FORMAT_RESERVED", -2],
  ["BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_META_NIBBLE", -3],
  ["BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET", -4],
  ["BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_SAME", -5],
  ["BROTLI_DECODER_ERROR_FORMAT_CL_SPACE", -6],
  ["BROTLI_DECODER_ERROR_FORMAT_HUFFMAN_SPACE", -7],
  ["BROTLI_DECODER_ERROR_FORMAT_CONTEXT_MAP_REPEAT", -8],
  ["BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_1", -9],
  ["BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_2", -10],
  ["BROTLI_DECODER_ERROR_FORMAT_TRANSFORM", -11],
  ["BROTLI_DECODER_ERROR_FORMAT_DICTIONARY", -12],
  ["BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS", -13],
  ["BROTLI_DECODER_ERROR_FORMAT_PADDING_1", -14],
  ["BROTLI_DECODER_ERROR_FORMAT_PADDING_2", -15],
  ["BROTLI_DECODER_ERROR_FORMAT_DISTANCE", -16],
  ["BROTLI_DECODER_ERROR_DICTIONARY_NOT_SET", -19],
  ["BROTLI_DECODER_ERROR_INVALID_ARGUMENTS", -20],
  ["BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MODES", -21],
  ["BROTLI_DECODER_ERROR_ALLOC_TREE_GROUPS", -22],
  ["BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MAP", -25],
  ["BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_1", -26],
  ["BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_2", -27],
  ["BROTLI_DECODER_ERROR_ALLOC_BLOCK_TYPE_TREES", -30],
  ["BROTLI_DECODER_ERROR_UNREACHABLE", -31]
].forEach(function (kv) { constants[kv[0]] = kv[1]; });
var C = constants;

var codes = {
  Z_OK: C.Z_OK, Z_STREAM_END: C.Z_STREAM_END, Z_NEED_DICT: C.Z_NEED_DICT,
  Z_ERRNO: C.Z_ERRNO, Z_STREAM_ERROR: C.Z_STREAM_ERROR, Z_DATA_ERROR: C.Z_DATA_ERROR,
  Z_MEM_ERROR: C.Z_MEM_ERROR, Z_BUF_ERROR: C.Z_BUF_ERROR, Z_VERSION_ERROR: C.Z_VERSION_ERROR
};
Object.keys(codes).forEach(function (k) { codes[codes[k]] = k; });
Object.freeze(codes);

// ------------------------------------------------------------------ errors
function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    if (v.constructor && v.constructor.name) return "an instance of " + v.constructor.name;
    return "an instance of Object";
  }
  if (typeof v === "string") {
    var s = v.length > 28 ? v.slice(0, 25) + "..." : v;
    return "type string ('" + s + "')";
  }
  if (typeof v === "bigint") return "type bigint (" + v + "n)";
  if (typeof v === "symbol") return "type symbol (" + String(v) + ")";
  return "type " + typeof v + " (" + String(v) + ")";
}
function fmtNum(v) {
  if (typeof v !== "number" || !Number.isInteger(v) || Math.abs(v) <= 4294967296) return String(v);
  var s = String(Math.abs(v)), out = "";
  while (s.length > 3) { out = "_" + s.slice(-3) + out; s = s.slice(0, -3); }
  return (v < 0 ? "-" : "") + s + out;
}
function argType(name, expected, v) {
  var what = name.indexOf(".") >= 0 ? 'The "' + name + '" property' : 'The "' + name + '" argument';
  return codeError(TypeError, what + " must be " + expected + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}
function outOfRange(name, range, v) {
  return codeError(RangeError, 'The value of "' + name + '" is out of range. It must be ' + range + ". Received " + fmtNum(v), "ERR_OUT_OF_RANGE");
}
function zlibError(r) {
  var e = new Error(r[0]);
  e.errno = r[2];
  e.code = r[1];
  return e;
}
function tooLarge(max) {
  return codeError(RangeError, "Cannot create a Buffer larger than " + max + " bytes", "ERR_BUFFER_TOO_LARGE");
}
function bindingClosed() {
  var e = codeError(Error, "zlib binding closed\nThis is caused by either a bug in Node.js or incorrect usage of Node.js internals.\nPlease open an issue with this stack trace at https://github.com/nodejs/node/issues\n", "ERR_INTERNAL_ASSERTION");
  return e;
}

// -------------------------------------------------------------- validation
var BUFFER_TYPES = "of type string or an instance of Buffer, TypedArray, DataView, or ArrayBuffer";
function isAnyArrayBuffer(v) {
  return v instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && v instanceof SharedArrayBuffer);
}
function validateFunction(v, name) {
  if (typeof v !== "function") throw argType(name, "of type function", v);
}
// Node's checkFiniteNumber: false for undefined / NaN (use the default).
function checkFiniteNumber(n, name) {
  if (n === undefined) return false;
  if (Number.isFinite(n)) return true;
  if (Number.isNaN(n)) return false;
  if (typeof n !== "number") throw argType(name, "of type number", n);
  throw outOfRange(name, "a finite number", n);
}
function checkRange(n, name, lower, upper, def) {
  if (!checkFiniteNumber(n, name)) return def;
  if (n < lower || n > upper) throw outOfRange(name, ">= " + lower + " and <= " + upper, n);
  return n;
}
function toInput(buffer) {
  if (typeof buffer === "string") return Buf.from(buffer);
  if (ArrayBuffer.isView(buffer)) return buffer;
  if (isAnyArrayBuffer(buffer)) return Buf.from(buffer);
  throw argType("buffer", BUFFER_TYPES, buffer);
}
function asBuffer(u8) { return Object.setPrototypeOf(u8, BP); }

// ---------------------------------------------------------------- ZlibBase
var kFlushFlag = Symbol("kFlushFlag");
var kError = Symbol("kError");
var BROTLI_FLUSH = [0, 2, 4, 0]; // brotli operation -> native (zlib) flush

function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}

function ZlibBase(opts, mode, handle, defaults) {
  var chunkSize = C.Z_DEFAULT_CHUNK;
  var maxOutputLength = kMaxLength;
  var brotli = mode === C.BROTLI_ENCODE || mode === C.BROTLI_DECODE;
  var upper = brotli ? C.BROTLI_OPERATION_EMIT_METADATA : C.Z_BLOCK;
  var flush = defaults[0], finishFlush = defaults[1];
  if (opts) {
    chunkSize = opts.chunkSize;
    if (!checkFiniteNumber(chunkSize, "options.chunkSize")) chunkSize = C.Z_DEFAULT_CHUNK;
    else if (chunkSize < C.Z_MIN_CHUNK) throw outOfRange("options.chunkSize", ">= " + C.Z_MIN_CHUNK, chunkSize);
    flush = checkRange(opts.flush, "options.flush", 0, upper, defaults[0]);
    finishFlush = checkRange(opts.finishFlush, "options.finishFlush", 0, upper, defaults[1]);
    maxOutputLength = checkRange(opts.maxOutputLength, "options.maxOutputLength", 1, kMaxLength, kMaxLength);
  }
  var topts = { autoDestroy: true };
  if (opts && typeof opts === "object") {
    Object.keys(opts).forEach(function (k) { topts[k] = opts[k]; });
    topts.encoding = null;
    topts.objectMode = false;
    topts.writableObjectMode = false;
    topts.readableObjectMode = false;
    if (topts.autoDestroy === undefined) topts.autoDestroy = true;
  }
  Transform.call(this, topts);
  this[kError] = null;
  this.bytesWritten = 0;
  this._handle = handle;
  this._brotli = brotli;
  this._outBuffer = null;
  this._outOffset = 0;
  this._chunkSize = chunkSize;
  this._defaultFlushFlag = flush;
  this._finishFlushFlag = finishFlush;
  this._defaultFullFlushFlag = defaults[2];
  this._info = opts && opts.info;
  this._maxOutputLength = maxOutputLength;
  this.on("prefinish", flushOnPrefinish);
}
inherit(ZlibBase, Transform);

defProp(ZlibBase.prototype, "_closed", {
  configurable: true, enumerable: true,
  get: function () { return !this._handle; }
});
// Deprecated alias of bytesWritten.
var warnedBytesRead = false;
function warnBytesRead() {
  if (warnedBytesRead || typeof process.emitWarning !== "function") return;
  warnedBytesRead = true;
  process.emitWarning("zlib.bytesRead is deprecated and will change its meaning in the future. Use zlib.bytesWritten instead.", "DeprecationWarning", "DEP0108");
}
defProp(ZlibBase.prototype, "bytesRead", {
  configurable: true, enumerable: true,
  get: function () { warnBytesRead(); return this.bytesWritten; },
  set: function (v) { warnBytesRead(); this.bytesWritten = v; }
});

ZlibBase.prototype.reset = function () {
  if (!this._handle) throw bindingClosed();
  Z.reset(this._handle);
};

ZlibBase.prototype._flush = function (cb) {
  this._processChunk(Buf.alloc(0), this._finishFlushFlag, cb);
};

// The writable side finishes at once; the finishing flush runs after, on
// 'prefinish' (so 'finish' comes before the last output and 'end', as in
// Node, now that the flush completes asynchronously).
ZlibBase.prototype._final = function (cb) { cb(); };
function flushOnPrefinish() {
  var self = this;
  if (this.destroyed) return;
  this._flush(function (err, data) {
    if (err) { self.destroy(err); return; }
    if (data !== undefined && data !== null) self.push(data);
    self.push(null);
  });
}

var flushBuffers = {};
function flushBuffer(kind) {
  var b = flushBuffers[kind];
  if (!b) {
    b = Buf.alloc(0);
    defProp(b, kFlushFlag, { value: kind });
    flushBuffers[kind] = b;
  }
  return b;
}

ZlibBase.prototype.flush = function (kind, callback) {
  if (typeof kind === "function" || (kind === undefined && !callback)) {
    callback = kind;
    kind = this._defaultFullFlushFlag;
  }
  if (this.writableFinished) {
    if (callback) process.nextTick(callback);
  } else if (this.writableEnded) {
    if (callback) this.once("end", callback);
  } else {
    this.write(flushBuffer(kind), "", callback);
  }
};

ZlibBase.prototype.close = function (callback) {
  if (callback) stream.finished(this, callback);
  this.destroy();
};

ZlibBase.prototype._destroy = function (err, callback) {
  if (this._handle) {
    Z.close(this._handle);
    this._handle = null;
  }
  callback(err);
};

ZlibBase.prototype._transform = function (chunk, encoding, cb) {
  var flag = this._defaultFlushFlag;
  if (chunk && typeof chunk[kFlushFlag] === "number") flag = chunk[kFlushFlag];
  this._processChunk(chunk, flag, cb);
};

function nativeFlush(self, flag) {
  return self._brotli ? BROTLI_FLUSH[flag] || 0 : flag;
}

// Runs one chunk through the engine; with `cb` (the stream path) on the I/O
// pool (as Node runs it on its thread pool), then pushes the output in
// `chunkSize` pieces; without it at once, returning the whole output.
ZlibBase.prototype._processChunk = function (chunk, flushFlag, cb) {
  if (typeof cb === "function") {
    if (!this._handle) { process.nextTick(cb); return; }
    var self = this;
    Z.writeAsync(this._handle, chunk, nativeFlush(this, flushFlag), Infinity, function (r) {
      // (Destroyed meanwhile: the output is dropped.)
      if (self.destroyed || !self._handle) { cb(); return; }
      if (Array.isArray(r)) {
        var err = zlibError(r);
        self[kError] = err;
        closeEngine(self);
        cb(err);
        return;
      }
      self.bytesWritten += chunk.byteLength;
      var out = asBuffer(r), n = out.length, size = self._chunkSize;
      if (n <= size) {
        if (n > 0) self.push(out);
      } else {
        for (var i = 0; i < n; i += size) self.push(out.subarray(i, Math.min(n, i + size)));
      }
      cb();
    });
    return;
  }
  return processChunkSync(this, chunk, flushFlag);
};

function processChunkSync(self, chunk, flushFlag) {
  if (!self._handle) throw bindingClosed();
  var r = Z.write(self._handle, chunk, nativeFlush(self, flushFlag), self._maxOutputLength);
  if (Array.isArray(r)) {
    closeEngine(self);
    if (r[1] === "ERR_BUFFER_TOO_LARGE") throw tooLarge(self._maxOutputLength);
    throw zlibError(r);
  }
  self.bytesWritten += chunk.byteLength;
  closeEngine(self);
  return asBuffer(r);
}

function closeEngine(self) {
  if (self._handle) {
    Z.close(self._handle);
    self._handle = null;
  }
}

// -------------------------------------------------------------------- Zlib
var zlibDefaults = [C.Z_NO_FLUSH, C.Z_FINISH, C.Z_FULL_FLUSH];

function Zlib(opts, mode) {
  var windowBits = C.Z_DEFAULT_WINDOWBITS;
  var level = C.Z_DEFAULT_COMPRESSION;
  var memLevel = C.Z_DEFAULT_MEMLEVEL;
  var strategy = C.Z_DEFAULT_STRATEGY;
  var dictionary;
  if (opts) {
    // On the decompression side windowBits 0 means "what the header says".
    if ((opts.windowBits == null || opts.windowBits === 0) &&
        (mode === C.INFLATE || mode === C.GUNZIP || mode === C.UNZIP)) {
      windowBits = 0;
    } else {
      // `{ windowBits: 8 }` is valid for deflate but not gzip.
      windowBits = checkRange(opts.windowBits, "options.windowBits",
        C.Z_MIN_WINDOWBITS + (mode === C.GZIP ? 1 : 0), C.Z_MAX_WINDOWBITS, C.Z_DEFAULT_WINDOWBITS);
    }
    level = checkRange(opts.level, "options.level", C.Z_MIN_LEVEL, C.Z_MAX_LEVEL, C.Z_DEFAULT_COMPRESSION);
    memLevel = checkRange(opts.memLevel, "options.memLevel", C.Z_MIN_MEMLEVEL, C.Z_MAX_MEMLEVEL, C.Z_DEFAULT_MEMLEVEL);
    strategy = checkRange(opts.strategy, "options.strategy", C.Z_DEFAULT_STRATEGY, C.Z_FIXED, C.Z_DEFAULT_STRATEGY);
    dictionary = opts.dictionary;
    if (dictionary !== undefined && !ArrayBuffer.isView(dictionary)) {
      if (isAnyArrayBuffer(dictionary)) dictionary = Buf.from(dictionary);
      else throw argType("options.dictionary", "an instance of Buffer, TypedArray, DataView, or ArrayBuffer", dictionary);
    }
  }
  // (gzip has no preset dictionary: zlib ignores one there.)
  if (mode === C.GZIP || mode === C.GUNZIP) dictionary = undefined;
  var handle = Z.create(mode, level, windowBits, memLevel, strategy, dictionary, 0);
  this._level = level;
  this._strategy = strategy;
  ZlibBase.call(this, opts, mode, handle, zlibDefaults);
}
inherit(Zlib, ZlibBase);

Zlib.prototype.params = function params(level, strategy, callback) {
  checkRange(level, "level", C.Z_MIN_LEVEL, C.Z_MAX_LEVEL);
  checkRange(strategy, "strategy", C.Z_DEFAULT_STRATEGY, C.Z_FIXED);
  if (this._level !== level || this._strategy !== strategy) {
    var self = this;
    this.flush(C.Z_SYNC_FLUSH, function () {
      if (!self._handle) throw bindingClosed();
      Z.params(self._handle, level, strategy);
      if (!self.destroyed) {
        self._level = level;
        self._strategy = strategy;
        if (callback) callback();
      }
    });
  } else if (callback) {
    process.nextTick(callback);
  }
};

function makeZlibClass(name, mode) {
  var Ctor = {
    [name]: function (opts) {
      if (!(this instanceof Ctor)) return new Ctor(opts);
      Zlib.call(this, opts, mode);
    }
  }[name];
  inherit(Ctor, Zlib);
  return Ctor;
}
var Deflate = makeZlibClass("Deflate", C.DEFLATE);
var Inflate = makeZlibClass("Inflate", C.INFLATE);
var Gzip = makeZlibClass("Gzip", C.GZIP);
var Gunzip = makeZlibClass("Gunzip", C.GUNZIP);
var DeflateRaw = makeZlibClass("DeflateRaw", C.DEFLATERAW);
var InflateRaw = makeZlibClass("InflateRaw", C.INFLATERAW);
var Unzip = makeZlibClass("Unzip", C.UNZIP);

// ------------------------------------------------------------------ Brotli
var brotliDefaults = [C.BROTLI_OPERATION_PROCESS, C.BROTLI_OPERATION_FINISH, C.BROTLI_OPERATION_FLUSH];
var kMaxBrotliParam = 8;

function Brotli(opts, mode) {
  var params = [];
  for (var i = 0; i <= kMaxBrotliParam; i++) params.push(-1);
  if (opts && opts.params) {
    Object.keys(opts.params).forEach(function (origKey) {
      var key = +origKey;
      if (Number.isNaN(key) || key < 0 || key > kMaxBrotliParam || (params[key] | 0) !== -1) {
        throw codeError(RangeError, origKey + " is not a valid Brotli parameter", "ERR_BROTLI_INVALID_PARAM");
      }
      var value = opts.params[origKey];
      if (typeof value !== "number" && typeof value !== "boolean") {
        throw argType("options.params[key]", "of type number", value);
      }
      params[key] = value;
    });
  }
  if (mode === C.BROTLI_DECODE) {
    for (var k = 2; k <= kMaxBrotliParam; k++) {
      if (params[k] !== -1) throw codeError(Error, "Initialization failed", "ERR_ZLIB_INITIALIZATION_FAILED");
    }
  }
  var q = params[C.BROTLI_PARAM_QUALITY];
  var quality = q === -1 ? C.BROTLI_DEFAULT_QUALITY : Math.max(0, Math.min(11, +q | 0));
  var handle = Z.create(mode, -1, 15, 8, 0, undefined, quality);
  ZlibBase.call(this, opts, mode, handle, brotliDefaults);
}
// (A subclass of Zlib, as in Node, though it skips Zlib's constructor.)
inherit(Brotli, Zlib);

function makeBrotliClass(name, mode) {
  var Ctor = {
    [name]: function (opts) {
      if (!(this instanceof Ctor)) return new Ctor(opts);
      Brotli.call(this, opts, mode);
    }
  }[name];
  inherit(Ctor, Brotli);
  return Ctor;
}
var BrotliCompress = makeBrotliClass("BrotliCompress", C.BROTLI_ENCODE);
var BrotliDecompress = makeBrotliClass("BrotliDecompress", C.BROTLI_DECODE);

// ------------------------------------------------- convenience functions
function zlibBufferSync(engine, buffer) {
  buffer = toInput(buffer);
  var out = engine._processChunk(buffer, engine._finishFlushFlag);
  if (engine._info) return { buffer: out, engine: engine };
  return out;
}

function zlibBuffer(engine, buffer, callback) {
  validateFunction(callback, "callback");
  // (As `engine.end(buffer)` would take it.)
  var input;
  if (buffer === null || buffer === undefined) input = Buf.alloc(0);
  else if (typeof buffer === "string") input = Buf.from(buffer);
  else if (ArrayBuffer.isView(buffer)) input = buffer;
  else if (isAnyArrayBuffer(buffer)) input = Buf.from(buffer);
  else throw argType("chunk", "of type string or an instance of Buffer, TypedArray, or DataView", buffer);
  // (On the I/O pool, as Node runs it on its thread pool.)
  var max = engine._maxOutputLength;
  Z.writeAsync(engine._handle, input, nativeFlush(engine, engine._finishFlushFlag), max, function (r) {
    var out, err = null;
    if (Array.isArray(r)) err = r[1] === "ERR_BUFFER_TOO_LARGE" ? tooLarge(max) : zlibError(r);
    else {
      engine.bytesWritten += input.byteLength;
      out = asBuffer(r);
    }
    closeEngine(engine);
    engine.destroy();
    if (err) callback(err);
    else if (engine._info) callback(null, { buffer: out, engine: engine });
    else callback(null, out);
  });
}

function makeFns(Ctor) {
  var asyncBufferWrapper = function asyncBufferWrapper(buffer, opts, callback) {
    if (typeof opts === "function") {
      callback = opts;
      opts = {};
    }
    validateFunction(callback, "callback");
    return zlibBuffer(new Ctor(opts), buffer, callback);
  };
  var syncBufferWrapper = function syncBufferWrapper(buffer, opts) {
    return zlibBufferSync(new Ctor(opts), buffer);
  };
  return [asyncBufferWrapper, syncBufferWrapper];
}

// ------------------------------------------------------------------- crc32
function crc32(data, value = 0) {
  if (typeof data !== "string" && !ArrayBuffer.isView(data)) {
    throw argType("data", "of type string or an instance of Buffer, TypedArray, or DataView", data);
  }
  if (typeof value !== "number") throw argType("value", "of type number", value);
  if (!Number.isInteger(value)) throw outOfRange("value", "an integer", value);
  if (value < 0 || value > 4294967295) throw outOfRange("value", ">= 0 && <= 4294967295", value);
  return Z.crc32(data, value);
}

// ----------------------------------------------------------------- exports
var classes = [
  ["Deflate", Deflate, "deflate"], ["Inflate", Inflate, "inflate"],
  ["Gzip", Gzip, "gzip"], ["Gunzip", Gunzip, "gunzip"],
  ["DeflateRaw", DeflateRaw, "deflateRaw"], ["InflateRaw", InflateRaw, "inflateRaw"],
  ["Unzip", Unzip, "unzip"], ["BrotliCompress", BrotliCompress, "brotliCompress"],
  ["BrotliDecompress", BrotliDecompress, "brotliDecompress"]
];
var zlib = { crc32: crc32 };
classes.forEach(function (c) { zlib[c[0]] = c[1]; });
[
  "deflate", "gzip", "deflateRaw", "unzip", "inflate", "gunzip", "inflateRaw",
  "brotliCompress", "brotliDecompress"
].forEach(function (fn) {
  var Ctor = classes.filter(function (c) { return c[2] === fn; })[0][1];
  var fns = makeFns(Ctor);
  zlib[fn] = fns[0];
  zlib[fn + "Sync"] = fns[1];
});
[0, 1, 4, 5, 2, 3, 6, 7, 8].forEach(function (i) {
  var c = classes[i], Ctor = c[1];
  defProp(zlib, "create" + c[0], {
    configurable: true, enumerable: true, writable: false,
    value: function value(options) { return new Ctor(options); }
  });
});
defProp(zlib, "constants", { enumerable: true, value: constants, writable: false, configurable: false });
defProp(zlib, "codes", { enumerable: true, value: codes, writable: false, configurable: false });
// The legacy top-level constant names (non-enumerable, as in Node).
Object.keys(constants).forEach(function (k) {
  if (k.indexOf("BROTLI") === 0) return;
  defProp(zlib, k, { enumerable: false, value: constants[k], writable: false });
});
return zlib;
})
