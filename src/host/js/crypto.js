// node:crypto (ROADMAP §4.5): hashing, HMAC, KDFs, ciphers, keys,
// signatures, RSA encryption, key agreement, X.509, randomness — the Node
// API shape over the native primitives of src/host/crypto.rs (`h.crypto`),
// which compute over the pure-Rust `purecrypto` crate. `webcrypto` /
// `subtle` are the global WebCrypto object (src/host/subtle). Loaded on
// first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var C = h.crypto;
if (!C) {
  var unavailable = new Error("node:crypto is not available: kataan was built without the `crypto` feature");
  unavailable.code = "ERR_UNKNOWN_BUILTIN_MODULE";
  throw unavailable;
}
var Buf = g.Buffer;
var BP = Buf.prototype;
var stream = lib.stream;
var StringDecoder = lib.string_decoder.StringDecoder;
var U8 = Uint8Array;
var defProp = Object.defineProperty;
var kHandle = Symbol("kHandle");
var kState = Symbol("kState");

// ------------------------------------------------------------------- shape
// Node defines some of these as ES classes (non-enumerable members, a
// read-only `prototype`) and gives some functions another `length`/`name`.
function setLen(f, n) { defProp(f, "length", { value: n, configurable: true }); return f; }
function setName(f, n) { defProp(f, "name", { value: n, configurable: true }); return f; }
function classLike(Ctor) {
  [Ctor, Ctor.prototype].forEach(function (o) {
    Object.getOwnPropertyNames(o).forEach(function (k) {
      if (k === "prototype" || k === "length" || k === "name") return;
      var d = Object.getOwnPropertyDescriptor(o, k);
      if (d.enumerable && d.configurable) {
        d.enumerable = false;
        defProp(o, k, d);
      }
    });
  });
  defProp(Ctor, "prototype", { writable: false });
}
var inspectCustom = Symbol.for("nodejs.util.inspect.custom");
// `proto[inspect.custom]`: `Name { ...fields(this) }` (a class method).
function defInspect(proto, label, fields) {
  var m = {
    [inspectCustom](depth, options) {
      if (depth < 0) return this;
      var inspect = arguments[2];
      var o = fields(this);
      if (typeof inspect !== "function") return o;
      var opts = Object.assign({}, options);
      if (opts.depth !== null && opts.depth !== undefined) opts.depth = depth - 1;
      return label + " " + inspect(o, opts);
    }
  }[inspectCustom];
  defProp(proto, inspectCustom, { value: m, writable: true, configurable: true });
}
// A constructor that warns once (`code`) and otherwise is `fn` itself.
function deprecateCtor(fn, msg, code) {
  var warned = false;
  function deprecated() {
    if (!warned) {
      warned = true;
      var p = g.process;
      if (p && typeof p.emitWarning === "function") p.emitWarning(msg, "DeprecationWarning", code);
    }
    return new.target ? Reflect.construct(fn, arguments, new.target) : fn.apply(this, arguments);
  }
  Object.setPrototypeOf(deprecated, fn);
  deprecated.prototype = fn.prototype;
  return deprecated;
}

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
function argValue(name, v, reason) {
  var shown = typeof v === "string" ? "'" + v + "'" : v === undefined ? "undefined" : typeof v === "object" && v !== null ? JSON.stringify(v) : String(v);
  var kind = name.indexOf(".") >= 0 ? "property" : "argument";
  return codeError(TypeError, "The " + kind + " '" + name + "' " + (reason || "is invalid") + ". Received " + shown, "ERR_INVALID_ARG_VALUE");
}
function outOfRange(name, range, v) {
  return codeError(RangeError, 'The value of "' + name + '" is out of range. It must be ' + range + ". Received " + fmtNum(v), "ERR_OUT_OF_RANGE");
}
function invalidState(op) {
  return codeError(Error, op ? "Invalid state for operation " + op : "Invalid state", "ERR_CRYPTO_INVALID_STATE");
}

// -------------------------------------------------------------- validation
function isView(v) { return ArrayBuffer.isView(v); }
function isAnyBuf(v) {
  return isView(v) || v instanceof ArrayBuffer ||
    (typeof SharedArrayBuffer === "function" && v instanceof SharedArrayBuffer);
}
function validateString(v, name) {
  if (typeof v !== "string") throw argType(name, "of type string", v);
}
function validateFunction(v, name) {
  if (typeof v !== "function") throw argType(name, "of type function", v);
}
function validateObject(v, name) {
  if (v === null || typeof v !== "object") throw argType(name, "of type object", v);
}
function validateNumber(v, name) {
  if (typeof v !== "number") throw argType(name, "of type number", v);
}
function validateInt32(v, name, min, max) {
  if (min === undefined) min = -2147483648;
  if (max === undefined) max = 2147483647;
  if (typeof v !== "number") throw argType(name, "of type number", v);
  if (!Number.isInteger(v)) throw outOfRange(name, "an integer", v);
  if (v < min || v > max) throw outOfRange(name, ">= " + min + " && <= " + max, v);
}
function validateUint32(v, name, positive) {
  validateInt32Like(v, name, positive ? 1 : 0, 4294967295);
}
function validateInt32Like(v, name, min, max) {
  if (typeof v !== "number") throw argType(name, "of type number", v);
  if (!Number.isInteger(v)) throw outOfRange(name, "an integer", v);
  if (v < min || v > max) throw outOfRange(name, ">= " + min + " && <= " + max, v);
}
function validateBool(v, name) {
  if (typeof v !== "boolean") throw argType(name, "of type boolean", v);
}

// A Buffer viewing the same memory as a Uint8Array from the host.
function B(u8) { return Object.setPrototypeOf(u8, BP); }
// The bytes of `v` (a string in `enc`, or any buffer source) as a Uint8Array.
function bytesOf(v, enc) {
  if (typeof v === "string") return Buf.from(v, enc);
  if (isView(v)) return new U8(v.buffer, v.byteOffset, v.byteLength);
  if (isAnyBuf(v)) return new U8(v);
  return undefined;
}
// Data for update()-style calls: string (in `enc`) or a view.
function dataArg(v, enc, name) {
  if (typeof v === "string") {
    if (enc === undefined || enc === "utf8" || enc === "utf-8" || enc === null || enc === "buffer") return v;
    return Buf.from(v, enc);
  }
  if (isView(v)) return v;
  throw argType(name || "data", "of type string or an instance of Buffer, TypedArray, or DataView", v);
}
// A password / salt style argument (string, ArrayBuffer or view).
function bufArg(v, name, enc) {
  var b = bytesOf(v, enc);
  if (b === undefined) throw argType(name, "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", v);
  return b;
}
function encodeOut(b, enc) {
  b = B(b);
  if (enc === undefined || enc === null || enc === "buffer") return b;
  return b.toString(enc);
}
function later(fn) {
  var sched = g.setImmediate || function (f) { g.setTimeout(f, 0); };
  sched(fn);
}

// --------------------------------------------------------- LazyTransform
// Hash / Hmac / Cipheriv are Transform streams whose stream state is only
// built the first time a stream method touches it.
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
function LazyTransform(options) { this._options = options; }
inherit(LazyTransform, stream.Transform);
["_readableState", "_writableState"].forEach(function (prop) {
  defProp(LazyTransform.prototype, prop, {
    get: function () {
      stream.Transform.call(this, this._options);
      this._writableState.decodeStrings = false;
      return this[prop];
    },
    set: function (v) {
      defProp(this, prop, { value: v, enumerable: true, configurable: true, writable: true });
    },
    configurable: true,
    enumerable: true
  });
});

// -------------------------------------------------------------------- Hash
// The running state is native state of the object itself, which also
// tracks finalization, encodes `update()` input and `digest()` output and
// raises Node's errors. `update` / `digest` are native methods themselves
// (no JS frame around the host call), and `hashNew` also sets `_options` —
// so a short `createHash(a).update(s).digest(enc)` runs one JS constructor
// and three host calls, and makes no extra objects.
function Hash(algorithm, options) {
  if (new.target === undefined) return new Hash(algorithm, options);
  var xofLen = options !== null && typeof options === "object" ? options.outputLength : undefined;
  if (typeof algorithm === "string") {
    if (xofLen !== undefined) validateUint32(xofLen, "options.outputLength");
    if (C.hashNew(algorithm, xofLen, this, options) === null) throw new Error("Digest method not supported");
  } else if (algorithm instanceof Hash) {
    if (xofLen !== undefined) validateUint32(xofLen, "options.outputLength");
    C.hashCopy(algorithm, xofLen, this, options);
  } else {
    validateString(algorithm, "algorithm");
  }
}
inherit(Hash, LazyTransform);
Hash.prototype.copy = function copy(options) {
  return new Hash(this, options);
};
Hash.prototype.update = C.hashUpdate;
Hash.prototype.digest = C.hashDigest;
Hash.prototype._transform = function _transform(chunk, encoding, callback) {
  this.update(chunk, encoding === "buffer" ? undefined : encoding);
  callback();
};
Hash.prototype._flush = function _flush(callback) {
  this.push(this.digest());
  callback();
};

// -------------------------------------------------------------------- Hmac
function Hmac(hmac, key, options) {
  if (new.target === undefined) return new Hmac(hmac, key, options);
  validateString(hmac, "hmac");
  var enc = options && options.encoding;
  // (A string key in the default encoding goes to the host as is: UTF-8.)
  var k = typeof key === "string" && (enc === undefined || enc === null) ? key : secretBytes(key, "key", enc);
  if (C.hmacNew(hmac, k, this, options) === null) throw codeError(TypeError, "Invalid digest: " + hmac, "ERR_CRYPTO_INVALID_DIGEST");
}
inherit(Hmac, LazyTransform);
Hmac.prototype.update = Hash.prototype.update;
Hmac.prototype.digest = C.hmacDigest;
Hmac.prototype._transform = Hash.prototype._transform;
Hmac.prototype._flush = Hash.prototype._flush;

function createHash(algorithm, options) { return new Hash(algorithm, options); }
function createHmac(hmac, key, options) { return new Hmac(hmac, key, options); }

function hash(algorithm, input, outputEncoding) {
  if (typeof algorithm !== "string") validateString(algorithm, "algorithm");
  if (typeof input !== "string" && !isView(input)) {
    throw argType("input", "of type string or an instance of Buffer, TypedArray, or DataView", input);
  }
  if (outputEncoding === undefined) outputEncoding = "hex";
  else if (outputEncoding !== "hex" && outputEncoding !== "buffer") {
    validateString(outputEncoding, "outputEncoding");
    if (outputEncoding === "") outputEncoding = "utf8";
    else if (!Buf.isEncoding(outputEncoding) && outputEncoding.toLowerCase() !== "buffer") {
      throw argValue("outputEncoding", outputEncoding);
    }
  }
  var out = C.hashOnce(algorithm, input, outputEncoding);
  if (out === null) throw new Error("Digest method " + algorithm + " is not supported");
  return out;
}

var hashList;
function getHashes() { return (hashList || (hashList = C.hashes())).slice(); }
var cipherList;
function getCiphers() { return (cipherList || (cipherList = C.ciphers())).slice(); }
var curveList;
function getCurves() { return (curveList || (curveList = C.curves())).slice(); }

// ------------------------------------------------------------------ random
var MAX_RANDOM = 2147483647;
function randomBytes(size, callback) {
  if (typeof size !== "number") throw argType("size", "of type number", size);
  if (!(size >= 0 && size <= MAX_RANDOM)) throw outOfRange("size", ">= 0 && <= " + MAX_RANDOM, size);
  size = Math.floor(size);
  if (callback !== undefined) validateFunction(callback, "callback");
  var buf = C.randomBytes(size);
  if (callback === undefined) return buf;
  later(function () { callback(null, buf); });
}
function fillArgs(buf, offset, size) {
  if (!isAnyBuf(buf)) throw argType("buf", "an instance of ArrayBuffer or ArrayBufferView", buf);
  var el = buf.BYTES_PER_ELEMENT || 1;
  var len = buf.byteLength;
  if (offset === undefined) offset = 0;
  validateNumber(offset, "offset");
  offset *= el;
  if (!(offset >= 0 && offset <= len) || !Number.isInteger(offset)) throw outOfRange("offset", ">= 0 && <= " + len, offset);
  if (size === undefined) size = len - offset;
  else {
    validateNumber(size, "size");
    size *= el;
  }
  if (!(size >= 0 && size <= MAX_RANDOM) || !Number.isInteger(size)) throw outOfRange("size", ">= 0 && <= " + MAX_RANDOM, size);
  if (size + offset > len) throw outOfRange("size + offset", "<= " + len, size + offset);
  var view = isView(buf) ? new U8(buf.buffer, buf.byteOffset, buf.byteLength) : new U8(buf);
  return [view, offset, size];
}
function randomFillSync(buf, offset, size) {
  var a = fillArgs(buf, offset, size);
  if (a[2] > 0) C.randomFill(a[0], a[1], a[2]);
  return buf;
}
function randomFill(buf, offset, size, callback) {
  if (typeof offset === "function") { callback = offset; offset = undefined; size = undefined; }
  else if (typeof size === "function") { callback = size; size = undefined; }
  validateFunction(callback, "callback");
  var a = fillArgs(buf, offset, size);
  if (a[2] > 0) C.randomFill(a[0], a[1], a[2]);
  later(function () { callback(null, buf); });
}
var RAND_MAX = 0xffffffffffff;
function randomInt(min, max, callback) {
  var minNotSpecified = max === undefined || typeof max === "function";
  if (minNotSpecified) { callback = max; max = min; min = 0; }
  var isSync = callback === undefined;
  if (!isSync) validateFunction(callback, "callback");
  if (!Number.isSafeInteger(min)) throw argType("min", "a safe integer", min);
  if (!Number.isSafeInteger(max)) throw argType("max", "a safe integer", max);
  if (max <= min) {
    throw outOfRange("max", "greater than the value of \"min\" (" + min + ")", max);
  }
  var range = max - min;
  if (!(range <= RAND_MAX)) {
    if (minNotSpecified) throw outOfRange("max", "<= " + RAND_MAX, max);
    throw outOfRange("max - min", "<= " + RAND_MAX, range);
  }
  // Rejection sampling over 48-bit draws keeps the result unbiased.
  var limit = RAND_MAX - (RAND_MAX % range);
  var b = Buf.alloc(6), n;
  do {
    C.randomFill(b, 0, 6);
    n = ((b[0] * 256 + b[1]) * 256 + b[2]) * 16777216 + ((b[3] << 16) | (b[4] << 8) | b[5]);
  } while (n >= limit);
  var r = min + (n % range);
  if (isSync) return r;
  later(function () { callback(undefined, r); });
}
function randomUUID(options) {
  if (options !== undefined) validateObject(options, "options");
  if (options && options.disableEntropyCache !== undefined) validateBool(options.disableEntropyCache, "options.disableEntropyCache");
  return C.randomUUID(!(options && options.disableEntropyCache));
}
function getRandomValues(array) {
  return webcrypto().getRandomValues(array);
}

// -------------------------------------------------------------------- KDFs
function pbkdf2Args(password, salt, iterations, keylen, digest) {
  password = bufArg(password, "password");
  salt = bufArg(salt, "salt");
  validateInt32(iterations, "iterations", 1);
  validateInt32(keylen, "keylen", 0);
  validateString(digest, "digest");
  return [password, salt, iterations, keylen, digest];
}
function pbkdf2Sync(password, salt, iterations, keylen, digest) {
  var a = pbkdf2Args(password, salt, iterations, keylen, digest);
  return B(C.pbkdf2(a[0], a[1], a[2], a[3], a[4]));
}
function pbkdf2(password, salt, iterations, keylen, digest, callback) {
  if (typeof digest === "function") { callback = digest; digest = undefined; }
  var a = pbkdf2Args(password, salt, iterations, keylen, digest);
  validateFunction(callback, "callback");
  C.pbkdf2(a[0], a[1], a[2], a[3], a[4], function (err, out) {
    if (err) callback(err);
    else callback(null, B(out));
  });
}

var SCRYPT_DEFAULTS = { N: 16384, r: 8, p: 1, maxmem: 32 << 20 };
function scryptArgs(password, salt, keylen, options) {
  password = bufArg(password, "password");
  salt = bufArg(salt, "salt");
  validateInt32(keylen, "keylen", 0);
  var N = SCRYPT_DEFAULTS.N, r = SCRYPT_DEFAULTS.r, p = SCRYPT_DEFAULTS.p, maxmem = SCRYPT_DEFAULTS.maxmem;
  if (options && options !== SCRYPT_DEFAULTS) {
    var has = function (a, b) {
      if (options[a] !== undefined && options[b] !== undefined) {
        throw codeError(Error, "Invalid scrypt parameter", "ERR_CRYPTO_SCRYPT_INVALID_PARAMETER");
      }
      return options[a] !== undefined ? options[a] : options[b];
    };
    var v;
    if ((v = has("N", "cost")) !== undefined) { validateUint32(v, "N"); N = v; }
    if ((v = has("r", "blockSize")) !== undefined) { validateUint32(v, "r"); r = v; }
    if ((v = has("p", "parallelization")) !== undefined) { validateUint32(v, "p"); p = v; }
    if (options.maxmem !== undefined) {
      maxmem = options.maxmem;
      if (typeof maxmem !== "number" || !(maxmem >= 0)) throw outOfRange("maxmem", ">= 0", maxmem);
    }
  }
  if (maxmem === 0) maxmem = SCRYPT_DEFAULTS.maxmem;
  return [password, salt, N, r, p, maxmem, keylen];
}
function scryptSync(password, salt, keylen, options) {
  var a = scryptArgs(password, salt, keylen, options);
  return B(C.scrypt(a[0], a[1], a[2], a[3], a[4], a[5], a[6]));
}
function scrypt(password, salt, keylen, options, callback) {
  if (typeof options === "function") { callback = options; options = SCRYPT_DEFAULTS; }
  var a = scryptArgs(password, salt, keylen, options);
  validateFunction(callback, "callback");
  C.scrypt(a[0], a[1], a[2], a[3], a[4], a[5], a[6], function (err, out) {
    if (err) callback(err);
    else callback(null, B(out));
  });
}

function hkdfArgs(digest, ikm, salt, info, keylen) {
  validateString(digest, "digest");
  if (ikm instanceof KeyObject) {
    if (ikm.type !== "secret") throw codeError(TypeError, "Invalid key object type " + ikm.type + ", expected secret.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
    ikm = C.keySecretBytes(ikm[kHandle]);
  } else {
    var k = bytesOf(ikm);
    if (k === undefined) throw argType("ikm", "of type string or an instance of SecretKeyObject, ArrayBuffer, TypedArray, DataView, or Buffer", ikm);
    ikm = k;
  }
  salt = bufArg(salt, "salt");
  info = bufArg(info, "info");
  validateInt32(keylen, "length", 0);
  if (info.byteLength > 1024) throw outOfRange("info", "must not contain more than 1024 bytes", info.byteLength);
  return [digest, ikm, salt, info, keylen];
}
function toArrayBuffer(u8) {
  return u8.byteOffset === 0 && u8.byteLength === u8.buffer.byteLength ? u8.buffer : u8.buffer.slice(u8.byteOffset, u8.byteOffset + u8.byteLength);
}
function hkdfSync(digest, ikm, salt, info, keylen) {
  var a = hkdfArgs(digest, ikm, salt, info, keylen);
  return toArrayBuffer(C.hkdf(a[0], a[1], a[2], a[3], a[4]));
}
function hkdf(digest, ikm, salt, info, keylen, callback) {
  var a = hkdfArgs(digest, ikm, salt, info, keylen);
  validateFunction(callback, "callback");
  C.hkdf(a[0], a[1], a[2], a[3], a[4], function (err, out) {
    if (err) callback(err);
    else callback(null, toArrayBuffer(out));
  });
}

// ----------------------------------------------------------------- ciphers
var VALID_TAGS = [4, 8, 12, 13, 14, 15, 16];
function cipherKey(key, enc) {
  if (key instanceof KeyObject) {
    if (key.type !== "secret") throw codeError(TypeError, "Invalid key object type " + key.type + ", expected secret.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
    return C.keySecretBytes(key[kHandle]);
  }
  if (isCryptoKey(key)) return C.keySecretBytes(C.keyFromCryptoKey(key));
  var b = bytesOf(key, enc);
  if (b === undefined) throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, KeyObject, or CryptoKey", key);
  return b;
}
function CipherBase(cipher, key, iv, options, decrypt) {
  validateString(cipher, "cipher");
  var enc = options && options.encoding;
  var k = cipherKey(key, enc);
  var ivb = null;
  if (iv !== null && iv !== undefined) {
    ivb = bytesOf(iv, enc);
    if (ivb === undefined) throw argType("iv", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", iv);
  } else if (iv === undefined) {
    throw argType("iv", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", iv);
  }
  var tagLen = options && options.authTagLength;
  var lname = cipher.toLowerCase();
  var aead = lname.indexOf("gcm") >= 0 || lname === "chacha20-poly1305";
  if (tagLen !== undefined) {
    validateUint32(tagLen, "options.authTagLength");
    if (aead && VALID_TAGS.indexOf(tagLen) < 0) {
      throw codeError(TypeError, "Invalid authentication tag length: " + tagLen, "ERR_CRYPTO_INVALID_AUTH_TAG");
    }
  }
  var st = C.cipherNew(cipher, k, ivb, decrypt, tagLen);
  this[kState] = { h: st, decrypt: decrypt, aead: aead, tagLen: tagLen, done: false, decoder: null, decEnc: null, tagSet: false };
  LazyTransform.call(this, options);
}
function decode(s, b, enc) {
  b = B(b);
  if (enc === undefined || enc === null || enc === "buffer") return b;
  if (s.decEnc !== enc) {
    s.decoder = new StringDecoder(enc);
    s.decEnc = enc;
  }
  return s.decoder.write(b);
}
var cipherProto = {};
cipherProto.update = function update(data, inputEncoding, outputEncoding) {
  var s = this[kState];
  if (s.done) throw new Error("Trying to add data in unsupported state");
  if (typeof data === "string") data = Buf.from(data, inputEncoding);
  else if (!isView(data)) throw argType("data", "of type string or an instance of Buffer, TypedArray, or DataView", data);
  return decode(s, C.cipherUpdate(s.h, data), outputEncoding);
};
cipherProto.final = function final(outputEncoding) {
  var s = this[kState];
  if (s.done) throw invalidState();
  s.done = true;
  var out = C.cipherFinal(s.h);
  if (outputEncoding === undefined || outputEncoding === null || outputEncoding === "buffer") return B(out);
  var r = decode(s, out, outputEncoding);
  return s.decoder ? r + s.decoder.end() : r;
};
cipherProto.setAutoPadding = function setAutoPadding(ap) {
  var s = this[kState];
  if (s.done) throw invalidState("setAutoPadding");
  C.cipherSetPadding(s.h, ap === undefined ? true : !!ap);
  return this;
};
cipherProto.setAAD = function setAAD(aadbuf, options) {
  var s = this[kState];
  var b = bytesOf(aadbuf);
  if (b === undefined || typeof aadbuf === "string") throw argType("buffer", "an instance of ArrayBuffer, Buffer, TypedArray, or DataView", aadbuf);
  if (options !== undefined) validateObject(options, "options");
  if (s.done || !s.aead || !C.cipherSetAAD(s.h, b)) throw invalidState("setAAD");
  return this;
};
cipherProto._transform = function _transform(chunk, encoding, callback) {
  this.push(this.update(chunk, encoding === "buffer" ? undefined : encoding));
  callback();
};
cipherProto._flush = function _flush(callback) {
  var out;
  try { out = this.final(); } catch (e) { callback(e); return; }
  this.push(out);
  callback();
};

function Cipheriv(cipher, key, iv, options) {
  if (!(this instanceof Cipheriv)) return new Cipheriv(cipher, key, iv, options);
  CipherBase.call(this, cipher, key, iv, options, false);
}
inherit(Cipheriv, LazyTransform);
// (Cipheriv and Decipheriv share the stream methods, each holding them itself.)
Object.assign(Cipheriv.prototype, cipherProto);
Cipheriv.prototype.getAuthTag = function getAuthTag() {
  var s = this[kState];
  var t = s.done && s.aead ? C.cipherGetAuthTag(s.h) : undefined;
  if (t === undefined) throw invalidState("getAuthTag");
  return B(t);
};
function Decipheriv(cipher, key, iv, options) {
  if (!(this instanceof Decipheriv)) return new Decipheriv(cipher, key, iv, options);
  CipherBase.call(this, cipher, key, iv, options, true);
}
inherit(Decipheriv, LazyTransform);
Object.assign(Decipheriv.prototype, cipherProto);
Decipheriv.prototype.setAuthTag = function setAuthTag(tagbuf, encoding) {
  var s = this[kState];
  var b = bytesOf(tagbuf, encoding);
  if (b === undefined) throw argType("buffer", "an instance of ArrayBuffer, Buffer, TypedArray, or DataView", tagbuf);
  if (!s.aead || s.done || s.tagSet) throw invalidState("setAuthTag");
  var n = b.byteLength;
  if (VALID_TAGS.indexOf(n) < 0 || (s.tagLen !== undefined && s.tagLen !== n)) {
    throw codeError(TypeError, "Invalid authentication tag length: " + n, "ERR_CRYPTO_INVALID_AUTH_TAG");
  }
  s.tagSet = true;
  C.cipherSetAuthTag(s.h, b);
  return this;
};

function createCipheriv(cipher, key, iv, options) { return new Cipheriv(cipher, key, iv, options); }
function createDecipheriv(cipher, key, iv, options) { return new Decipheriv(cipher, key, iv, options); }

function getCipherInfo(nameOrNid, options) {
  if (typeof nameOrNid !== "string" && typeof nameOrNid !== "number") {
    throw argType("nameOrNid", "one of type string or number", nameOrNid);
  }
  var keyLength, ivLength;
  if (options !== undefined) {
    validateObject(options, "options");
    keyLength = options.keyLength;
    ivLength = options.ivLength;
    if (keyLength !== undefined) validateInt32(keyLength, "options.keyLength");
    if (ivLength !== undefined) validateInt32(ivLength, "options.ivLength");
  }
  var i = C.cipherInfo(nameOrNid);
  if (i === null) return undefined;
  var info = { mode: i[5], name: i[0], nid: i[1] };
  if (keyLength !== undefined && keyLength !== i[4]) return undefined;
  if (ivLength !== undefined && ivLength !== i[3]) {
    var flexible = i[5] === "gcm" || (i[5] === "chacha20-poly1305" && ivLength >= 1 && ivLength <= 12);
    if (!flexible || ivLength < 1) return undefined;
    i[3] = ivLength;
  }
  if (i[5] === "chacha20-poly1305") info.mode = "stream";
  if (info.mode !== "stream") info.blockSize = i[2];
  if (i[3] !== 0) info.ivLength = i[3];
  info.keyLength = i[4];
  return info;
}

// ------------------------------------------------------------------- keys
var kKeyType = Symbol("kKeyType");
function isCryptoKey(v) {
  return v !== null && typeof v === "object" && typeof g.CryptoKey === "function" && v instanceof g.CryptoKey;
}
function KeyObject(type, handle) {
  if (type !== "secret" && type !== "public" && type !== "private") {
    throw argValue("type", type);
  }
  if (handle === undefined || handle === null || typeof handle !== "object" || !handle.__kataanKey) {
    throw argType("handle", "of type object", handle);
  }
  this[kKeyType] = type;
  defProp(this, kHandle, { value: handle.__kataanKey, enumerable: false, configurable: false, writable: false });
}
// (Node's KeyObject extends an anonymous native base class.)
var NativeKeyObject = [function () {}][0];
inherit(KeyObject, NativeKeyObject);
function wrapKey(handle) {
  var info = C.keyInfo(handle);
  var Ctor = info[0] === "secret" ? SecretKeyObject : info[0] === "public" ? PublicKeyObject : PrivateKeyObject;
  return new Ctor({ __kataanKey: handle });
}
defProp(KeyObject.prototype, "type", { get: function () { return this[kKeyType]; }, configurable: true, enumerable: true });
KeyObject.from = function from(key) {
  if (!isCryptoKey(key)) throw argType("key", "an instance of CryptoKey", key);
  return wrapKey(C.keyFromCryptoKey(key));
};
KeyObject.prototype.equals = function equals(otherKeyObject) {
  if (!(otherKeyObject instanceof KeyObject)) throw argType("otherKeyObject", "an instance of KeyObject", otherKeyObject);
  return otherKeyObject.type === this.type && C.keyEquals(this[kHandle], otherKeyObject[kHandle]);
};
defProp(KeyObject.prototype, Symbol.toStringTag, { value: "KeyObject", configurable: true });

function SecretKeyObject(handle) { KeyObject.call(this, "secret", handle); }
inherit(SecretKeyObject, KeyObject);
defProp(SecretKeyObject.prototype, "symmetricKeySize", {
  get: function () { return C.keyInfo(this[kHandle])[2]; }, configurable: true, enumerable: true
});
SecretKeyObject.prototype.export = function exportKey(options) {
  if (options !== undefined) {
    validateObject(options, "options");
    var f = options.format;
    if (f === "jwk") return { kty: "oct", k: B(C.keySecretBytes(this[kHandle])).toString("base64url") };
    if (f !== undefined && f !== "buffer") throw argValue("options.format", f, "must be one of: undefined, 'buffer', 'jwk'");
  }
  return B(C.keySecretBytes(this[kHandle]));
};

function AsymmetricKeyObject(type, handle) { KeyObject.call(this, type, handle); }
inherit(AsymmetricKeyObject, KeyObject);
defProp(AsymmetricKeyObject.prototype, "asymmetricKeyType", {
  get: function () { return C.keyInfo(this[kHandle])[1]; }, configurable: true, enumerable: true
});
defProp(AsymmetricKeyObject.prototype, "asymmetricKeyDetails", {
  get: function () {
    var info = C.keyInfo(this[kHandle]);
    var d = info[2];
    if (info[1] === "rsa" || info[1] === "rsa-pss") {
      var out = { modulusLength: d[0], publicExponent: BigInt("0x" + B(d[1]).toString("hex")) };
      if (d.length > 2) { out.hashAlgorithm = d[2]; out.mgf1HashAlgorithm = d[3]; out.saltLength = d[4]; }
      return out;
    }
    if (info[1] === "ec") return { namedCurve: d[0] };
    return {};
  },
  configurable: true,
  enumerable: true
});
function exportJwk(handle, kind) {
  if (kind === "rsa-pss") throw codeError(Error, "Unsupported JWK Key Type.", "ERR_CRYPTO_JWK_UNSUPPORTED_KEY_TYPE");
  var r = C.keyExportJwk(handle);
  var c = r[2].map(function (u) { return B(u).toString("base64url"); });
  if (r[0] === "RSA") {
    var o = { kty: "RSA", n: c[0], e: c[1] };
    if (c.length > 2) { o.d = c[2]; o.p = c[3]; o.q = c[4]; o.dp = c[5]; o.dq = c[6]; o.qi = c[7]; }
    return o;
  }
  if (r[0] === "EC") {
    var e = { kty: "EC", x: c[0], y: c[1], crv: r[1] };
    if (c.length > 2) e.d = c[2];
    return e;
  }
  var p = { crv: r[1] };
  if (c.length > 1) p.d = c[1];
  p.x = c[0];
  p.kty = "OKP";
  return p;
}
function exportAsym(key, options, priv) {
  validateObject(options, "options");
  var format = options.format;
  if (format === "jwk") return exportJwk(key[kHandle], key.asymmetricKeyType);
  if (format !== "pem" && format !== "der") throw argValue("options.format", format);
  var type = options.type;
  var types = priv ? ["pkcs1", "pkcs8", "sec1"] : ["pkcs1", "spki"];
  if (types.indexOf(type) < 0) throw argValue("options.type", type);
  var kind = key.asymmetricKeyType;
  if (type === "pkcs1" && kind !== "rsa") {
    throw codeError(Error, "The selected key encoding pkcs1 can only be used for RSA keys.", "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS");
  }
  if (type === "sec1" && kind !== "ec") {
    throw codeError(Error, "The selected key encoding sec1 can only be used for EC keys.", "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS");
  }
  var cipher, pass;
  if (priv) {
    cipher = options.cipher;
    if (cipher !== undefined) {
      validateString(cipher, "options.cipher");
      pass = options.passphrase;
      if (typeof pass === "string") pass = Buf.from(pass, options.encoding || "utf8");
      else if (!isAnyBuf(pass)) throw argValue("options.passphrase", pass);
      if (format === "der" && type !== "pkcs8") {
        throw codeError(Error, "The selected key encoding " + type + " does not support encryption.", "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS");
      }
    }
  }
  var out = C.keyExport(key[kHandle], format, type, cipher, pass);
  return typeof out === "string" ? out : B(out);
}
function PublicKeyObject(handle) { AsymmetricKeyObject.call(this, "public", handle); }
inherit(PublicKeyObject, AsymmetricKeyObject);
PublicKeyObject.prototype.export = function exportKey(options) { return exportAsym(this, options, false); };
function PrivateKeyObject(handle) { AsymmetricKeyObject.call(this, "private", handle); }
inherit(PrivateKeyObject, AsymmetricKeyObject);
PrivateKeyObject.prototype.export = function exportKey(options) { return exportAsym(this, options, true); };

var JWK_RSA = ["n", "e", "d", "p", "q", "dp", "dq", "qi"];
function oneOf(v, name, list) {
  if (list.indexOf(v) < 0) {
    var shown = typeof v === "string" ? "'" + v + "'" : describe(v);
    throw codeError(TypeError, "The property '" + name + "' must be one of: " +
      list.map(function (x) { return "'" + x + "'"; }).join(", ") + ". Received " + shown, "ERR_INVALID_ARG_VALUE");
  }
}
function importJwk(jwk, isPublic) {
  validateObject(jwk, "key.key");
  var kty = jwk.kty;
  oneOf(kty, "key.kty", ["RSA", "EC", "OKP"]);
  var priv = !isPublic || jwk.d !== undefined;
  var str = function (k) {
    if (typeof jwk[k] !== "string") throw argType("key." + k, "of type string", jwk[k]);
    return Buf.from(jwk[k], "base64url");
  };
  var opt = function (k) { return priv ? str(k) : undefined; };
  var comps;
  if (kty === "RSA") {
    comps = [str("n"), str("e")];
    if (priv) JWK_RSA.slice(2).forEach(function (k) { comps.push(str(k)); });
  } else if (kty === "EC") {
    oneOf(jwk.crv, "key.crv", ["P-256", "secp256k1", "P-384", "P-521"]);
    comps = [str("x"), str("y"), opt("d")];
  } else {
    oneOf(jwk.crv, "key.crv", ["Ed25519", "Ed448", "X25519", "X448"]);
    comps = [str("x"), opt("d")];
  }
  return C.keyJwk(kty, jwk.crv, comps, !priv);
}
function passphraseOf(o) {
  var p = o.passphrase;
  if (p === undefined || p === null) return undefined;
  if (typeof p === "string") return Buf.from(p, o.encoding || "utf8");
  if (isAnyBuf(p)) return bytesOf(p);
  throw argType("key.passphrase", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", p);
}
// Parses key input (string / buffer / { key, format, type, passphrase }) to a
// native handle. `kind`: 'private' | 'public' (accepts private keys and
// certificates too, deriving the public key) | 'any' (either, as given).
function parseKeyInput(input, kind, name) {
  var data = input, format = "pem", type, pass, enc;
  if (input !== null && typeof input === "object" && !isAnyBuf(input)) {
    data = input.key;
    if (input.format !== undefined) format = input.format;
    type = input.type;
    pass = passphraseOf(input);
    enc = input.encoding;
    if (data instanceof KeyObject || isCryptoKey(data)) return keyObjectHandle(data, kind);
    if (format === "jwk") return importJwk(data, kind !== "private");
    if (format !== "pem" && format !== "der") throw argValue("options.format", format);
    if (format === "der") {
      var types = kind === "private" ? ["pkcs1", "pkcs8", "sec1"] : ["pkcs1", "spki", "pkcs8", "sec1"];
      if (types.indexOf(type) < 0) throw argValue("options.type", type);
    }
  }
  var bytes = typeof data === "string" ? Buf.from(data, enc || "utf8") : bytesOf(data);
  if (bytes === undefined) {
    throw argType(name || "key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, KeyObject, or CryptoKey", data);
  }
  if (kind === "any" && format === "pem") {
    // A private key if the PEM holds one, else the public key.
    var txt = B(new U8(bytes)).toString("latin1");
    kind = /-----BEGIN [A-Z ]*PRIVATE KEY-----/.test(txt) ? "private" : "public";
  } else if (kind === "any") {
    kind = type === "spki" || (type === "pkcs1" && pass === undefined && isPkcs1Public(bytes)) ? "public" : "private";
  }
  return C.keyImport(bytes, format, type, pass, kind === "public");
}
function isPkcs1Public(b) {
  // RSAPublicKey is SEQUENCE { INTEGER n, INTEGER e }; RSAPrivateKey starts
  // with the version INTEGER 0.
  try { return !(b[2] === 2 && b[3] === 1 && b[4] === 0) && !(b[4] === 2 && b[5] === 1 && b[6] === 0); } catch (e) { return false; }
}
function keyObjectHandle(k, kind) {
  var handle, type;
  if (isCryptoKey(k)) {
    handle = C.keyFromCryptoKey(k);
    type = C.keyInfo(handle)[0];
  } else {
    handle = k[kHandle];
    type = k.type;
  }
  if (kind === "private" && type !== "private") {
    throw codeError(TypeError, "Invalid key object type " + type + ", expected private.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  }
  if (type === "secret" && kind !== "secret") {
    throw codeError(TypeError, "Invalid key object type secret, expected " + (kind === "any" ? "private" : kind) + ".", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  }
  return handle;
}

function createSecretKey(key, encoding) {
  var b = bytesOf(key, encoding);
  if (b === undefined) throw argType("key", "an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key);
  return wrapKey(C.keySecret(b));
}
function secretBytes(key, name, enc) {
  if (key instanceof KeyObject) {
    if (key.type !== "secret") throw codeError(TypeError, "Invalid key object type " + key.type + ", expected secret.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
    return C.keySecretBytes(key[kHandle]);
  }
  if (isCryptoKey(key)) return C.keySecretBytes(C.keyFromCryptoKey(key));
  var b = bytesOf(key, enc);
  if (b === undefined) throw argType(name, "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, KeyObject, or CryptoKey", key);
  return b;
}
function createPublicKey(key) {
  if (key instanceof KeyObject) {
    if (key.type !== "private") throw codeError(TypeError, "Invalid key object type " + key.type + ", expected private.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
    return wrapKey(C.keyPublic(key[kHandle]));
  }
  if (isCryptoKey(key)) return wrapKey(C.keyPublic(C.keyFromCryptoKey(key)));
  if (key !== null && typeof key === "object" && !isAnyBuf(key) && key.key instanceof KeyObject) {
    return createPublicKey(key.key);
  }
  checkKeyInput(key, false);
  return wrapKey(parseKeyInput(key, "public"));
}
function createPrivateKey(key) {
  if (key instanceof KeyObject || (key !== null && typeof key === "object" && key.key instanceof KeyObject)) {
    throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key instanceof KeyObject ? key : key.key);
  }
  checkKeyInput(key, true);
  return wrapKey(parseKeyInput(key, "private"));
}
function checkKeyInput(key, priv) {
  var data = key !== null && typeof key === "object" && !isAnyBuf(key) ? key.key : key;
  if (key !== null && typeof key === "object" && !isAnyBuf(key) && key.format === "jwk") return;
  if (typeof data !== "string" && !isAnyBuf(data)) {
    var what = key !== null && typeof key === "object" && !isAnyBuf(key) ? "key.key" : "key";
    throw argType(what, "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", data);
  }
  void priv;
}

// ---------------------------------------------------------- key generation
function encodeGenerated(pair, options) {
  var pub = wrapKey(pair[1]), priv = wrapKey(pair[0]);
  var pe = options && options.publicKeyEncoding, se = options && options.privateKeyEncoding;
  return {
    publicKey: pe ? pub.export(pe) : pub,
    privateKey: se ? priv.export(se) : priv
  };
}
function keygenArgs(type, options) {
  validateString(type, "type");
  if (options !== undefined) validateObject(options, "options");
  var o = options || {};
  var checkEnc = function (enc, name, priv) {
    if (enc === undefined) return;
    validateObject(enc, name);
    if (enc.format !== "pem" && enc.format !== "der" && enc.format !== "jwk") throw argValue(name + ".format", enc.format);
    if (enc.format !== "jwk") {
      var types = priv ? ["pkcs1", "pkcs8", "sec1"] : ["pkcs1", "spki"];
      if (types.indexOf(enc.type) < 0) throw argValue(name + ".type", enc.type);
    }
  };
  checkEnc(o.publicKeyEncoding, "options.publicKeyEncoding", false);
  checkEnc(o.privateKeyEncoding, "options.privateKeyEncoding", true);
  switch (type) {
    case "rsa":
    case "rsa-pss": {
      validateUint32(o.modulusLength, "options.modulusLength");
      var e = o.publicExponent === undefined ? 0x10001 : o.publicExponent;
      validateUint32(e, "options.publicExponent");
      var hashName, mgf1, salt;
      if (type === "rsa-pss") {
        hashName = o.hashAlgorithm !== undefined ? o.hashAlgorithm : o.hash;
        mgf1 = o.mgf1HashAlgorithm !== undefined ? o.mgf1HashAlgorithm : o.mgf1Hash;
        if (hashName !== undefined) validateString(hashName, "options.hashAlgorithm");
        if (mgf1 !== undefined) validateString(mgf1, "options.mgf1HashAlgorithm");
        salt = o.saltLength;
        if (salt !== undefined) validateInt32(salt, "options.saltLength", 0);
      }
      return [type, o.modulusLength, e, hashName, mgf1, salt, undefined];
    }
    case "ec": {
      validateString(o.namedCurve, "options.namedCurve");
      if (o.paramEncoding !== undefined && o.paramEncoding !== "named") throw argValue("options.paramEncoding", o.paramEncoding);
      return [type, 0, 0, undefined, undefined, undefined, o.namedCurve];
    }
    case "ed25519":
    case "x25519":
      return [type, 0, 0, undefined, undefined, undefined, undefined];
    default:
      throw codeError(TypeError, "The argument 'type' must be a supported key type. Received '" + type + "'", "ERR_INVALID_ARG_VALUE");
  }
}
function generateKeyPairSync(type, options) {
  var a = keygenArgs(type, options);
  return encodeGenerated(C.keyGenerate(a[0], a[1], a[2], a[3], a[4], a[5], a[6]), options);
}
function generateKeyPair(type, options, callback) {
  if (typeof options === "function") { callback = options; options = undefined; }
  validateFunction(callback, "callback");
  var a = keygenArgs(type, options);
  C.keyGenerate(a[0], a[1], a[2], a[3], a[4], a[5], a[6], function (err, pair) {
    if (err) { callback(err); return; }
    var r;
    try { r = encodeGenerated(pair, options); } catch (e) { callback(e); return; }
    callback(null, r.publicKey, r.privateKey);
  });
}
function secretKeygenArgs(type, options) {
  validateString(type, "type");
  validateObject(options, "options");
  var length = options.length;
  if (type === "hmac") {
    validateInt32(length, "options.length", 8, 2147483647);
  } else if (type === "aes") {
    if (length !== 128 && length !== 192 && length !== 256) {
      throw codeError(TypeError, "The property 'options.length' must be one of: 128, 192, 256. Received " + describe(length).replace(/^type number \((.*)\)$/, "$1"), "ERR_INVALID_ARG_VALUE");
    }
  } else {
    throw codeError(TypeError, "The argument 'type' must be a supported key type. Received '" + type + "'", "ERR_INVALID_ARG_VALUE");
  }
  return length >>> 3;
}
function generateKeySync(type, options) {
  var n = secretKeygenArgs(type, options);
  return createSecretKey(randomBytes(n));
}
function generateKey(type, options, callback) {
  if (typeof options === "function") { callback = options; options = undefined; }
  validateFunction(callback, "callback");
  var n = secretKeygenArgs(type, options);
  var k = createSecretKey(randomBytes(n));
  later(function () { callback(null, k); });
}

// ------------------------------------------------------------- signatures
function sigOptions(key) {
  var o = key !== null && typeof key === "object" && !isAnyBuf(key) && !(key instanceof KeyObject) && !isCryptoKey(key) ? key : {};
  var padding = o.padding, salt = o.saltLength, dsa = o.dsaEncoding;
  if (padding !== undefined) validateInt32(padding, "key.padding");
  if (salt !== undefined) validateInt32(salt, "key.saltLength");
  if (dsa !== undefined && dsa !== "der" && dsa !== "ieee-p1363") throw argValue("options.dsaEncoding", dsa);
  return [padding, salt, dsa];
}
function signKeyHandle(key) {
  if (key instanceof KeyObject || isCryptoKey(key)) return keyObjectHandle(key, "private");
  return parseKeyInput(key, "private");
}
function verifyKeyHandle(key) {
  if (key instanceof KeyObject || isCryptoKey(key)) return keyObjectHandle(key, "public");
  if (key !== null && typeof key === "object" && !isAnyBuf(key) && (key.key instanceof KeyObject || isCryptoKey(key.key))) {
    return keyObjectHandle(key.key, "public");
  }
  return parseKeyInput(key, "any");
}
function checkDigest(algorithm) {
  if (algorithm === undefined || algorithm === null) return;
  validateString(algorithm, "algorithm");
  if (C.hashInfo(algorithm) === null) throw codeError(TypeError, "Invalid digest: " + algorithm, "ERR_CRYPTO_INVALID_DIGEST");
}
function signOneShot(algorithm, data, key, callback) {
  checkDigest(algorithm);
  if (callback !== undefined) validateFunction(callback, "callback");
  if (typeof data === "string") data = Buf.from(data);
  else if (!isView(data)) throw argType("data", "an instance of Buffer, TypedArray, or DataView", data);
  if (key === undefined || key === null) throw codeError(Error, "No key provided to sign", "ERR_CRYPTO_SIGN_KEY_REQUIRED");
  var o = sigOptions(key);
  var hdl = signKeyHandle(key);
  if (callback === undefined) return B(C.sign(hdl, data, algorithm, o[0], o[1], o[2]));
  C.sign(hdl, data, algorithm, o[0], o[1], o[2], function (err, sig) {
    if (err) callback(err);
    else callback(null, B(sig));
  });
}
function verifyOneShot(algorithm, data, key, signature, callback) {
  checkDigest(algorithm);
  if (callback !== undefined) validateFunction(callback, "callback");
  if (typeof data === "string") data = Buf.from(data);
  else if (!isView(data)) throw argType("data", "an instance of Buffer, TypedArray, or DataView", data);
  if (!isView(signature)) throw argType("signature", "an instance of Buffer, TypedArray, or DataView", signature);
  if (key === undefined || key === null) throw codeError(Error, "No key provided to sign", "ERR_CRYPTO_SIGN_KEY_REQUIRED");
  var o = sigOptions(key);
  var hdl = verifyKeyHandle(key);
  if (callback === undefined) return C.verify(hdl, data, signature, algorithm, o[0], o[1], o[2]);
  C.verify(hdl, data, signature, algorithm, o[0], o[1], o[2], callback);
}

function Sign(algorithm, options) {
  if (!(this instanceof Sign)) return new Sign(algorithm, options);
  validateString(algorithm, "algorithm");
  if (C.hashInfo(algorithm) === null) throw codeError(TypeError, "Invalid digest", "ERR_CRYPTO_INVALID_DIGEST");
  this[kState] = { alg: algorithm, chunks: [] };
  stream.Writable.call(this, options);
}
inherit(Sign, stream.Writable);
Sign.prototype._write = function _write(chunk, encoding, callback) {
  this.update(chunk, encoding === "buffer" ? undefined : encoding);
  callback();
};
Sign.prototype.update = function update(data, encoding) {
  if (typeof data === "string") data = Buf.from(data, encoding);
  else if (!isView(data)) throw argType("data", "of type string or an instance of Buffer, TypedArray, or DataView", data);
  this[kState].chunks.push(Buf.from(new U8(data.buffer, data.byteOffset, data.byteLength)));
  return this;
};
function sigData(s) { return Buf.concat(s.chunks); }
Sign.prototype.sign = function sign(privateKey, outputEncoding) {
  if (privateKey === undefined || privateKey === null) throw codeError(Error, "No key provided to sign", "ERR_CRYPTO_SIGN_KEY_REQUIRED");
  var o = sigOptions(privateKey);
  var hdl = signKeyHandle(privateKey);
  var kind = C.keyInfo(hdl)[1];
  if (kind === "ed25519" || kind === "x25519") throw codeError(Error, "Unsupported crypto operation", "ERR_CRYPTO_UNSUPPORTED_OPERATION");
  var s = this[kState];
  var sig = C.sign(hdl, sigData(s), s.alg, o[0], o[1], o[2]);
  return encodeOut(sig, outputEncoding);
};
function Verify(algorithm, options) {
  if (!(this instanceof Verify)) return new Verify(algorithm, options);
  validateString(algorithm, "algorithm");
  if (C.hashInfo(algorithm) === null) throw codeError(TypeError, "Invalid digest", "ERR_CRYPTO_INVALID_DIGEST");
  this[kState] = { alg: algorithm, chunks: [] };
  stream.Writable.call(this, options);
}
inherit(Verify, stream.Writable);
Verify.prototype._write = Sign.prototype._write;
Verify.prototype.update = Sign.prototype.update;
Verify.prototype.verify = function verify(object, signature, sigEncoding) {
  if (object === undefined || object === null) throw codeError(Error, "No key provided to sign", "ERR_CRYPTO_SIGN_KEY_REQUIRED");
  var sig = bytesOf(signature, sigEncoding);
  if (sig === undefined) throw argType("signature", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", signature);
  var o = sigOptions(object);
  var hdl = verifyKeyHandle(object);
  var kind = C.keyInfo(hdl)[1];
  if (kind === "ed25519" || kind === "x25519") throw codeError(Error, "Unsupported crypto operation", "ERR_CRYPTO_UNSUPPORTED_OPERATION");
  var s = this[kState];
  return C.verify(hdl, sigData(s), sig, s.alg, o[0], o[1], o[2]);
};
function createSign(algorithm, options) { return new Sign(algorithm, options); }
function createVerify(algorithm, options) { return new Verify(algorithm, options); }

// --------------------------------------------------------- RSA encryption
function rsaOp(op, defaultPadding, needPrivate) {
  return function (key, buffer) {
    var b = bytesOf(buffer);
    if (b === undefined || typeof buffer === "string") {
      if (typeof buffer === "string") b = Buf.from(buffer, key && key.encoding);
      else throw argType("buffer", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", buffer);
    }
    var o = key !== null && typeof key === "object" && !isAnyBuf(key) && !(key instanceof KeyObject) && !isCryptoKey(key) ? key : {};
    var padding = o.padding === undefined ? defaultPadding : o.padding;
    var oaepHash = o.oaepHash;
    if (oaepHash !== undefined) validateString(oaepHash, "key.oaepHash");
    var label = o.oaepLabel;
    if (label !== undefined) {
      label = bytesOf(label);
      if (label === undefined || typeof o.oaepLabel === "string") throw argType("key.oaepLabel", "an instance of ArrayBuffer, Buffer, TypedArray, or DataView", o.oaepLabel);
    }
    var hdl = needPrivate ? signKeyHandle(key) : verifyKeyHandle(key);
    return B(C.rsaCipher(op, hdl, b, padding, oaepHash, label));
  };
}
var publicEncrypt = rsaOp("publicEncrypt", 4, false);
var privateDecrypt = rsaOp("privateDecrypt", 4, true);
var privateEncrypt = rsaOp("privateEncrypt", 1, true);
var publicDecrypt = rsaOp("publicDecrypt", 1, false);

// ----------------------------------------------------------- key agreement
function diffieHellman(options) {
  validateObject(options, "options");
  var priv = options.privateKey, pub = options.publicKey;
  if (!(priv instanceof KeyObject)) throw argType("options.privateKey", "an instance of KeyObject", priv);
  if (!(pub instanceof KeyObject)) throw argType("options.publicKey", "an instance of KeyObject", pub);
  if (priv.type !== "private") throw codeError(TypeError, "Invalid key object type " + priv.type + ", expected private.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  if (pub.type !== "public" && pub.type !== "private") throw codeError(TypeError, "Invalid key object type " + pub.type + ", expected public.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  return B(C.diffieHellman(priv[kHandle], pub[kHandle]));
}

function ECDH(curve) {
  if (!(this instanceof ECDH)) return new ECDH(curve);
  validateString(curve, "curve");
  if (getCurves().indexOf(curve) < 0) throw codeError(TypeError, "Invalid EC curve name", "ERR_CRYPTO_INVALID_CURVE");
  this[kState] = { curve: curve, priv: null, pub: null };
}
function pointFormat(format) {
  if (format === undefined || format === null || format === "uncompressed") return "uncompressed";
  if (format === "compressed" || format === "hybrid") return format;
  throw codeError(TypeError, "Invalid ECDH format: " + format, "ERR_CRYPTO_ECDH_INVALID_FORMAT");
}
ECDH.prototype.generateKeys = function generateKeys(encoding, format) {
  var s = this[kState];
  var r = C.ecdhGenerate(s.curve);
  s.priv = r[0];
  s.pub = r[1];
  return this.getPublicKey(encoding, format);
};
ECDH.prototype.getPublicKey = function getPublicKey(encoding, format) {
  var s = this[kState];
  if (!s.pub) throw codeError(Error, "Failed to get ECDH public key", "ERR_CRYPTO_OPERATION_FAILED");
  var f = pointFormat(format);
  var p = f === "uncompressed" ? new U8(s.pub) : C.ecPointConvert(s.curve, s.pub, f);
  return encodeOut(p, encoding);
};
ECDH.convertKey = function convertKey(key, curve, inEnc, outEnc, format) {
  validateString(curve, "curve");
  var b = bytesOf(key, inEnc);
  if (b === undefined) throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key);
  if (getCurves().indexOf(curve) < 0) throw codeError(TypeError, "Invalid EC curve name", "ERR_CRYPTO_INVALID_CURVE");
  return encodeOut(C.ecPointConvert(curve, b, pointFormat(format)), outEnc);
};
function createECDH(curve) { return new ECDH(curve); }

// Finite-field Diffie-Hellman over a prime / generator (or a named group).
function dhState(prime, generator) {
  return { p: new U8(prime), g: new U8(generator), priv: null, pub: null, verifyError: 0 };
}
function DiffieHellman(sizeOrKey, keyEncoding, generator, genEncoding) {
  if (!(this instanceof DiffieHellman)) return new DiffieHellman(sizeOrKey, keyEncoding, generator, genEncoding);
  if (typeof sizeOrKey !== "number" && typeof sizeOrKey !== "string" && !isAnyBuf(sizeOrKey)) {
    throw argType("sizeOrKey", "of type number or string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", sizeOrKey);
  }
  if (typeof keyEncoding === "number" || isAnyBuf(keyEncoding)) {
    genEncoding = generator;
    generator = keyEncoding;
    keyEncoding = undefined;
  }
  var gen;
  if (generator === undefined) gen = new U8([2]);
  else if (typeof generator === "number") {
    validateInt32(generator, "generator");
    if (generator < 2) throw codeError(Error, "error:028000DC:Diffie-Hellman routines::bad generator", "ERR_OSSL_DH_BAD_GENERATOR");
    gen = Buf.from(generator.toString(16).padStart(2, "0").replace(/^(.(..)*)$/, "0$1"), "hex");
  } else {
    gen = bytesOf(generator, genEncoding);
    if (gen === undefined) throw argType("generator", "of type number or string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", generator);
  }
  var prime;
  if (typeof sizeOrKey === "number") {
    validateInt32(sizeOrKey, "sizeOrKey");
    if (sizeOrKey < 2) throw codeError(Error, "error:028000A0:Diffie-Hellman routines::modulus too small", "ERR_OSSL_DH_MODULUS_TOO_SMALL");
    prime = C.primeGenerate(sizeOrKey, true);
  } else {
    prime = bytesOf(sizeOrKey, keyEncoding);
  }
  this[kState] = dhState(prime, gen);
  var bad = 0;
  if (bitLength(prime) < 512) bad |= 0x80;
  if (!C.primeCheck(prime, 32)) bad |= 1;
  else if (!C.primeCheck(shiftRight1(prime), 32)) bad |= 2;
  this[kState].verifyError = bad;
  defProp(this, "verifyError", { value: bad, enumerable: true });
}
function bitLength(b) {
  for (var i = 0; i < b.length; i++) {
    if (b[i]) return (b.length - i) * 8 - Math.clz32(b[i]) + 24;
  }
  return 0;
}
function shiftRight1(b) {
  var out = new U8(b.length), carry = 0;
  for (var i = 0; i < b.length; i++) {
    out[i] = (b[i] >> 1) | carry;
    carry = (b[i] & 1) << 7;
  }
  return out;
}
DiffieHellman.prototype.generateKeys = function dhGenerateKeys(encoding) {
  var s = this[kState];
  if (!s.priv) {
    // A random exponent below p - 1, at least 2.
    var n = s.p.length;
    var x = Buf.alloc(n);
    do {
      C.randomFill(x, 0, n);
      x[0] &= 0x7f;
    } while (x.every(function (v, i) { return i === n - 1 ? v < 2 : v === 0; }));
    s.priv = x;
  }
  s.pub = C.dhCompute(s.p, s.g, s.priv);
  return encodeOut(new U8(s.pub), encoding);
};
// (ECDH shares computeSecret / getPrivateKey / setPrivateKey / setPublicKey
// with DiffieHellman: an ECDH state carries its `curve`.)
DiffieHellman.prototype.computeSecret = function dhComputeSecret(key, inputEncoding, outputEncoding) {
  var s = this[kState];
  var b = bytesOf(key, inputEncoding);
  if (b === undefined) throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key);
  if (s.curve !== undefined) {
    if (!s.priv) throw codeError(Error, "Failed to get ECDH private key", "ERR_CRYPTO_OPERATION_FAILED");
    return encodeOut(C.ecdhCompute(s.curve, s.priv, b), outputEncoding);
  }
  if (!s.priv) throw codeError(Error, "No private key - did you forget to generate one?", "ERR_CRYPTO_INVALID_STATE");
  return encodeOut(C.dhCompute(s.p, b, s.priv), outputEncoding);
};
DiffieHellman.prototype.getPrime = function dhGetPrime(encoding) { return encodeOut(new U8(this[kState].p), encoding); };
DiffieHellman.prototype.getGenerator = function dhGetGenerator(encoding) { return encodeOut(new U8(this[kState].g), encoding); };
DiffieHellman.prototype.getPublicKey = function dhGetPublicKey(encoding) {
  var s = this[kState];
  if (!s.pub) throw codeError(Error, "No public key - did you forget to generate one?", "ERR_CRYPTO_INVALID_STATE");
  return encodeOut(new U8(s.pub), encoding);
};
DiffieHellman.prototype.getPrivateKey = function dhGetPrivateKey(encoding) {
  var s = this[kState];
  if (!s.priv) {
    if (s.curve !== undefined) throw codeError(Error, "Failed to get ECDH private key", "ERR_CRYPTO_OPERATION_FAILED");
    throw codeError(Error, "No private key - did you forget to generate one?", "ERR_CRYPTO_INVALID_STATE");
  }
  return encodeOut(new U8(s.priv), encoding);
};
DiffieHellman.prototype.setPublicKey = function setPublicKey(key, encoding) {
  var b = bytesOf(key, encoding);
  if (b === undefined) throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key);
  var s = this[kState];
  s.pub = s.curve !== undefined ? C.ecPointConvert(s.curve, b, "uncompressed") : new U8(b);
  return this;
};
DiffieHellman.prototype.setPrivateKey = function setPrivateKey(key, encoding) {
  var b = bytesOf(key, encoding);
  if (b === undefined) throw argType("key", "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView", key);
  var s = this[kState];
  if (s.curve !== undefined) {
    s.pub = C.ecdhPublic(s.curve, b);
    s.priv = new U8(b);
    return this;
  }
  // (Like Node, the public key is derived by the next generateKeys().)
  s.priv = new U8(b);
  s.pub = null;
  return this;
};
ECDH.prototype.computeSecret = DiffieHellman.prototype.computeSecret;
ECDH.prototype.getPrivateKey = DiffieHellman.prototype.getPrivateKey;
ECDH.prototype.setPrivateKey = DiffieHellman.prototype.setPrivateKey;
ECDH.prototype.setPublicKey = DiffieHellman.prototype.setPublicKey;
function DiffieHellmanGroup(name) {
  if (!(this instanceof DiffieHellmanGroup)) return new DiffieHellmanGroup(name);
  validateString(name, "name");
  var grp = C.dhGroup(name);
  this[kState] = dhState(grp[0], grp[1]);
  defProp(this, "verifyError", { value: 0, enumerable: true });
}
DiffieHellmanGroup.prototype.generateKeys = DiffieHellman.prototype.generateKeys;
DiffieHellmanGroup.prototype.computeSecret = DiffieHellman.prototype.computeSecret;
DiffieHellmanGroup.prototype.getPrime = DiffieHellman.prototype.getPrime;
DiffieHellmanGroup.prototype.getGenerator = DiffieHellman.prototype.getGenerator;
DiffieHellmanGroup.prototype.getPublicKey = DiffieHellman.prototype.getPublicKey;
DiffieHellmanGroup.prototype.getPrivateKey = DiffieHellman.prototype.getPrivateKey;
function createDiffieHellman(prime, primeEncoding, generator, generatorEncoding) {
  return new DiffieHellman(prime, primeEncoding, generator, generatorEncoding);
}
function createDiffieHellmanGroup(name) { return new DiffieHellmanGroup(name); }

// ------------------------------------------------------------------ primes
function bigToBytes(n) {
  var hex = n.toString(16);
  if (hex.length % 2) hex = "0" + hex;
  return Buf.from(hex, "hex");
}
function primeCandidate(candidate) {
  if (typeof candidate === "bigint") {
    if (candidate < 0n) throw outOfRange("candidate", ">= 0", candidate);
    return bigToBytes(candidate);
  }
  var b = isAnyBuf(candidate) ? bytesOf(candidate) : undefined;
  if (b === undefined) throw argType("candidate", "of type bigint or an instance of ArrayBuffer, TypedArray, Buffer, or DataView", candidate);
  return b;
}
function primeChecks(options) {
  if (options === undefined) return 0;
  validateObject(options, "options");
  var c = options.checks === undefined ? 0 : options.checks;
  validateUint32(c, "options.checks");
  return c;
}
function checkPrimeSync(candidate, options) {
  return C.primeCheck(primeCandidate(candidate), primeChecks(options));
}
function checkPrime(candidate, options, callback) {
  if (typeof options === "function") { callback = options; options = undefined; }
  validateFunction(callback, "callback");
  C.primeCheck(primeCandidate(candidate), primeChecks(options), function (err, ok) {
    if (err) callback(err);
    else callback(undefined, ok);
  });
}
function primeArgs(size, options) {
  validateInt32(size, "size", 1);
  if (options !== undefined) validateObject(options, "options");
  var o = options || {};
  if (o.safe !== undefined) validateBool(o.safe, "options.safe");
  if (o.bigint !== undefined) validateBool(o.bigint, "options.bigint");
  if (o.add !== undefined || o.rem !== undefined) {
    throw codeError(Error, "generatePrime options.add / options.rem are not supported", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM");
  }
  return o;
}
function primeOut(u8, bigint) {
  if (bigint) return BigInt("0x" + B(u8).toString("hex"));
  return toArrayBuffer(u8);
}
function generatePrimeSync(size, options) {
  var o = primeArgs(size, options);
  return primeOut(C.primeGenerate(size, !!o.safe), o.bigint);
}
function generatePrime(size, options, callback) {
  if (typeof options === "function") { callback = options; options = undefined; }
  validateFunction(callback, "callback");
  var o = primeArgs(size, options);
  C.primeGenerate(size, !!o.safe, function (err, p) {
    if (err) callback(err);
    else callback(undefined, primeOut(p, o.bigint));
  });
}

// ------------------------------------------------------------------- X.509
var kX509 = Symbol("kX509");
function X509Certificate(buffer) {
  if (!(this instanceof X509Certificate)) {
    throw codeError(TypeError, "Class constructor X509Certificate cannot be invoked without 'new'", "ERR_CONSTRUCT_CALL_REQUIRED");
  }
  var b = typeof buffer === "string" ? Buf.from(buffer) : bytesOf(buffer);
  if (b === undefined) throw argType("buffer", "of type string or an instance of Buffer, TypedArray, or DataView", buffer);
  var der = b;
  var txt = B(new U8(b)).toString("latin1");
  if (txt.indexOf("-----BEGIN CERTIFICATE-----") >= 0) {
    var blocks = C.pemDecode(txt, "CERTIFICATE");
    if (blocks.length) der = blocks[0];
  }
  if (der === b && b[0] !== 0x30) {
    var e = new Error("error:0480006C:PEM routines::no start line");
    e.library = "PEM routines";
    e.reason = "no start line";
    e.code = "ERR_OSSL_PEM_NO_START_LINE";
    throw e;
  }
  var info = C.x509Parse(der);
  info.raw = Buf.from(new U8(der));
  this[kX509] = info;
}
var X = X509Certificate.prototype;
function x(self) { return self[kX509]; }
["subject", "subjectAltName", "issuer", "infoAccess", "validFrom", "validTo", "fingerprint", "fingerprint256", "fingerprint512", "serialNumber", "ca"].forEach(function (k) {
  defProp(X, k, { get: function () { return x(this)[k]; }, configurable: true, enumerable: true });
});
defProp(X, "issuerCertificate", { get: function () { return undefined; }, configurable: true, enumerable: true });
defProp(X, "validFromDate", { get: function () { return new Date(x(this).validFromMs); }, configurable: true, enumerable: true });
defProp(X, "validToDate", { get: function () { return new Date(x(this).validToMs); }, configurable: true, enumerable: true });
defProp(X, "keyUsage", {
  get: function () { var k = x(this).keyUsage; return k ? k.slice() : undefined; }, configurable: true, enumerable: true
});
defProp(X, "raw", { get: function () { return x(this).raw; }, configurable: true, enumerable: true });
defProp(X, "publicKey", {
  get: function () { return wrapKey(C.keyImport(x(this).spki, "der", "spki", undefined, true)); },
  configurable: true,
  enumerable: true
});
X.toString = function toString() {
  var b64 = x(this).raw.toString("base64");
  var out = "-----BEGIN CERTIFICATE-----\n";
  for (var i = 0; i < b64.length; i += 64) out += b64.slice(i, i + 64) + "\n";
  return out + "-----END CERTIFICATE-----\n";
};
X.toJSON = function toJSON() { return this.toString(); };
function hostMatches(pattern, host, wildcards) {
  pattern = pattern.toLowerCase();
  host = host.toLowerCase();
  if (pattern === host) return true;
  if (wildcards === false || pattern.slice(0, 2) !== "*.") return false;
  var dot = host.indexOf(".");
  return dot > 0 && host.slice(dot + 1) === pattern.slice(2) && pattern.slice(2).indexOf(".") > 0;
}
function checkOpts(options) {
  if (options !== undefined) validateObject(options, "options");
  var o = options || {};
  var subject = o.subject === undefined ? "default" : o.subject;
  if (subject !== "default" && subject !== "always" && subject !== "never") throw argValue("options.subject", subject);
  return { subject: subject, wildcards: o.wildcards, partial: o.partialWildcards };
}
X.checkHost = function checkHost(name, options) {
  validateString(name, "name");
  var o = checkOpts(options);
  var names = x(this).names, sawDns = false;
  for (var i = 0; i < names.length; i++) {
    if (names[i][0] !== 2) continue;
    sawDns = true;
    if (hostMatches(names[i][1], name, o.wildcards)) return names[i][1];
  }
  if (o.subject === "always" || (o.subject === "default" && !sawDns)) {
    var cns = x(this).subjectCN;
    for (var j = 0; j < cns.length; j++) if (hostMatches(cns[j], name, o.wildcards)) return cns[j];
  }
  return undefined;
};
X.checkEmail = function checkEmail(email, options) {
  validateString(email, "email");
  var o = checkOpts(options);
  var names = x(this).names, saw = false;
  // The local part compares exactly, the domain case-insensitively.
  var same = function (a) {
    var i = a.lastIndexOf("@"), j = email.lastIndexOf("@");
    return i >= 0 && j >= 0 && a.slice(0, i) === email.slice(0, j) && a.slice(i).toLowerCase() === email.slice(j).toLowerCase();
  };
  for (var i = 0; i < names.length; i++) {
    if (names[i][0] !== 1) continue;
    saw = true;
    if (same(names[i][1])) return names[i][1];
  }
  if (o.subject === "always" || (o.subject === "default" && !saw)) {
    var m = /(?:^|\n)emailAddress=([^\n]*)/.exec(x(this).subject);
    if (m && same(m[1])) return m[1];
  }
  return undefined;
};
function normIp(ip) {
  if (ip.indexOf(":") < 0) return ip;
  // Expand an IPv6 address to its eight groups (no leading zeros).
  var parts = ip.split("::");
  var head = parts[0] ? parts[0].split(":") : [];
  var tail = parts.length > 1 && parts[1] ? parts[1].split(":") : [];
  var fill = [];
  for (var i = head.length + tail.length; i < 8; i++) fill.push("0");
  return head.concat(parts.length > 1 ? fill : [], tail).map(function (p) { return parseInt(p, 16).toString(16); }).join(":");
}
X.checkIP = function checkIP(ip, options) {
  validateString(ip, "ip");
  if (!lib.net || !lib.net.isIP(ip)) throw codeError(TypeError, "Invalid IP", "ERR_INVALID_ARG_VALUE");
  var want = normIp(ip);
  var names = x(this).names;
  for (var i = 0; i < names.length; i++) {
    if (names[i][0] === 7 && normIp(names[i][1].toLowerCase()) === want) return ip;
  }
  return undefined;
};
X.checkIssued = function checkIssued(otherCert) {
  if (!(otherCert instanceof X509Certificate)) throw argType("otherCert", "an instance of X509Certificate", otherCert);
  return B(new U8(x(this).issuerRaw)).equals(B(new U8(x(otherCert).subjectRaw)));
};
X.checkPrivateKey = function checkPrivateKey(pkey) {
  if (!(pkey instanceof KeyObject)) throw argType("pkey", "an instance of KeyObject", pkey);
  if (pkey.type !== "private") throw codeError(TypeError, "Invalid key object type " + pkey.type + ", expected private.", "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE");
  return C.keyEquals(C.keyPublic(pkey[kHandle]), C.keyImport(x(this).spki, "der", "spki", undefined, true));
};
X.verify = function verify(pkey) {
  if (!(pkey instanceof KeyObject)) throw argType("pkey", "an instance of KeyObject", pkey);
  if (pkey.type !== "public") {
    throw codeError(TypeError, "The argument 'pkey' is invalid. Received " + pkey.constructor.name +
      " [KeyObject] { [Symbol(kKeyType)]: '" + pkey.type + "' }", "ERR_INVALID_ARG_VALUE");
  }
  return C.x509Verify(x(this).raw, B(C.keyExport(pkey[kHandle], "der", "spki")));
};
function nameObject(text) {
  var o = {};
  (text || "").split("\n").forEach(function (line) {
    line.split(" + ").forEach(function (part) {
      var i = part.indexOf("=");
      if (i < 0) return;
      var k = part.slice(0, i), v = part.slice(i + 1);
      if (o[k] === undefined) o[k] = v;
      else if (Array.isArray(o[k])) o[k].push(v);
      else o[k] = [o[k], v];
    });
  });
  return o;
}
X.toLegacyObject = function toLegacyObject() {
  var i = x(this);
  var o = { subject: nameObject(i.subject), issuer: nameObject(i.issuer) };
  if (i.subjectAltName !== undefined) o.subjectaltname = i.subjectAltName;
  if (i.infoAccess !== undefined) {
    o.infoAccess = {};
    i.infoAccess.split("\n").forEach(function (line) {
      var m = /^(.* - [^:]+):(.*)$/.exec(line);
      if (!m) return;
      (o.infoAccess[m[1]] || (o.infoAccess[m[1]] = [])).push(m[2]);
    });
  }
  o.ca = i.ca;
  var pk = this.publicKey;
  if (pk.asymmetricKeyType === "rsa") {
    var d = pk.asymmetricKeyDetails;
    var jwk = pk.export({ format: "jwk" });
    o.modulus = Buf.from(jwk.n, "base64url").toString("hex").toUpperCase();
    o.bits = d.modulusLength;
    o.exponent = "0x" + d.publicExponent.toString(16);
  } else if (pk.asymmetricKeyType === "ec") {
    var crv = pk.asymmetricKeyDetails.namedCurve;
    o.bits = crv === "secp384r1" ? 384 : crv === "secp521r1" ? 521 : 256;
    var jw = pk.export({ format: "jwk" });
    o.pubkey = Buf.concat([Buf.from([4]), Buf.from(jw.x, "base64url"), Buf.from(jw.y, "base64url")]);
    o.asn1Curve = crv;
    if (jw.crv.slice(0, 2) === "P-") o.nistCurve = jw.crv;
  }
  o.valid_from = i.validFrom;
  o.valid_to = i.validTo;
  o.fingerprint = i.fingerprint;
  o.fingerprint256 = i.fingerprint256;
  o.fingerprint512 = i.fingerprint512;
  if (i.keyUsage) o.ext_key_usage = i.keyUsage.slice();
  o.serialNumber = i.serialNumber;
  o.raw = i.raw;
  return o;
};
defInspect(X, "X509Certificate", function (c) {
  return {
    subject: c.subject, subjectAltName: c.subjectAltName, issuer: c.issuer, infoAccess: c.infoAccess,
    validFrom: c.validFrom, validTo: c.validTo, validFromDate: c.validFromDate, validToDate: c.validToDate,
    fingerprint: c.fingerprint, fingerprint256: c.fingerprint256, fingerprint512: c.fingerprint512,
    keyUsage: c.keyUsage, serialNumber: c.serialNumber
  };
});
classLike(X509Certificate);

// Signed public key and challenge (SPKAC) — not supported.
function Certificate() {
  if (!(this instanceof Certificate)) return new Certificate();
}
function spkacUnsupported() {
  throw codeError(Error, "SPKAC (crypto.Certificate) is not supported", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM");
}
Certificate.exportChallenge = function exportChallenge(spkac, encoding) { spkacUnsupported(); };
Certificate.exportPublicKey = function exportPublicKey(spkac, encoding) { spkacUnsupported(); };
Certificate.verifySpkac = function verifySpkac(spkac, encoding) { spkacUnsupported(); };
Certificate.prototype.exportChallenge = Certificate.exportChallenge;
Certificate.prototype.exportPublicKey = Certificate.exportPublicKey;
Certificate.prototype.verifySpkac = Certificate.verifySpkac;

// ------------------------------------------------------------- misc / FIPS
function timingSafeEqual(buf1, buf2) {
  if (!isAnyBuf(buf1)) throw codeError(TypeError, 'The "buf1" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView.', "ERR_INVALID_ARG_TYPE");
  if (!isAnyBuf(buf2)) throw codeError(TypeError, 'The "buf2" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView.', "ERR_INVALID_ARG_TYPE");
  if (buf1.byteLength !== buf2.byteLength) {
    throw codeError(RangeError, "Input buffers must have the same byte length", "ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH");
  }
  return C.timingSafeEqual(bytesOf(buf1), bytesOf(buf2));
}
function getFips() { return 0; }
function setFips(v) {
  if (v) throw codeError(Error, "Cannot set FIPS mode in a non-FIPS build.", "ERR_CRYPTO_FIPS_UNAVAILABLE");
}
function setEngine(id, flags) {
  validateString(id, "id");
  if (flags !== undefined) validateNumber(flags, "flags");
  throw codeError(Error, 'Engine "' + id + '" was not found', "ERR_CRYPTO_ENGINE_UNKNOWN");
}
function secureHeapUsed() { return { total: 0, used: 0, utilization: 0, min: 0 }; }

var CIPHER_LIST = "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA";
var constants = {
  OPENSSL_VERSION_NUMBER: 808452128,
  SSL_OP_ALL: 2147485776, SSL_OP_ALLOW_NO_DHE_KEX: 1024, SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION: 262144,
  SSL_OP_CIPHER_SERVER_PREFERENCE: 4194304, SSL_OP_CISCO_ANYCONNECT: 32768, SSL_OP_COOKIE_EXCHANGE: 8192,
  SSL_OP_CRYPTOPRO_TLSEXT_BUG: 2147483648, SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS: 2048,
  SSL_OP_LEGACY_SERVER_CONNECT: 4, SSL_OP_NO_COMPRESSION: 131072, SSL_OP_NO_ENCRYPT_THEN_MAC: 524288,
  SSL_OP_NO_QUERY_MTU: 4096, SSL_OP_NO_RENEGOTIATION: 1073741824,
  SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION: 65536, SSL_OP_NO_SSLv2: 0, SSL_OP_NO_SSLv3: 33554432,
  SSL_OP_NO_TICKET: 16384, SSL_OP_NO_TLSv1: 67108864, SSL_OP_NO_TLSv1_1: 268435456,
  SSL_OP_NO_TLSv1_2: 134217728, SSL_OP_NO_TLSv1_3: 536870912, SSL_OP_PRIORITIZE_CHACHA: 2097152,
  SSL_OP_TLS_ROLLBACK_BUG: 8388608,
  ENGINE_METHOD_RSA: 1, ENGINE_METHOD_DSA: 2, ENGINE_METHOD_DH: 4, ENGINE_METHOD_RAND: 8,
  ENGINE_METHOD_EC: 2048, ENGINE_METHOD_CIPHERS: 64, ENGINE_METHOD_DIGESTS: 128,
  ENGINE_METHOD_PKEY_METHS: 512, ENGINE_METHOD_PKEY_ASN1_METHS: 1024, ENGINE_METHOD_ALL: 65535,
  ENGINE_METHOD_NONE: 0,
  DH_CHECK_P_NOT_SAFE_PRIME: 2, DH_CHECK_P_NOT_PRIME: 1, DH_UNABLE_TO_CHECK_GENERATOR: 4,
  DH_NOT_SUITABLE_GENERATOR: 8,
  RSA_PKCS1_PADDING: 1, RSA_NO_PADDING: 3, RSA_PKCS1_OAEP_PADDING: 4, RSA_X931_PADDING: 5,
  RSA_PKCS1_PSS_PADDING: 6, RSA_PSS_SALTLEN_DIGEST: -1, RSA_PSS_SALTLEN_MAX_SIGN: -2,
  RSA_PSS_SALTLEN_AUTO: -2,
  defaultCoreCipherList: CIPHER_LIST,
  TLS1_VERSION: 769, TLS1_1_VERSION: 770, TLS1_2_VERSION: 771, TLS1_3_VERSION: 772,
  POINT_CONVERSION_COMPRESSED: 2, POINT_CONVERSION_UNCOMPRESSED: 4, POINT_CONVERSION_HYBRID: 6,
  defaultCipherList: CIPHER_LIST
};

var exports = {
  checkPrime: checkPrime,
  checkPrimeSync: checkPrimeSync,
  createCipheriv: createCipheriv,
  createDecipheriv: createDecipheriv,
  createDiffieHellman: createDiffieHellman,
  createDiffieHellmanGroup: createDiffieHellmanGroup,
  createECDH: createECDH,
  createHash: createHash,
  createHmac: createHmac,
  createPrivateKey: createPrivateKey,
  createPublicKey: createPublicKey,
  createSecretKey: createSecretKey,
  createSign: createSign,
  createVerify: createVerify,
  diffieHellman: diffieHellman,
  generatePrime: generatePrime,
  generatePrimeSync: generatePrimeSync,
  getCiphers: getCiphers,
  getCipherInfo: getCipherInfo,
  getCurves: getCurves,
  getDiffieHellman: createDiffieHellmanGroup,
  getHashes: getHashes,
  hkdf: hkdf,
  hkdfSync: hkdfSync,
  pbkdf2: pbkdf2,
  pbkdf2Sync: pbkdf2Sync,
  generateKeyPair: generateKeyPair,
  generateKeyPairSync: generateKeyPairSync,
  generateKey: generateKey,
  generateKeySync: generateKeySync,
  privateDecrypt: privateDecrypt,
  privateEncrypt: privateEncrypt,
  publicDecrypt: publicDecrypt,
  publicEncrypt: publicEncrypt,
  randomBytes: randomBytes,
  randomFill: randomFill,
  randomFillSync: randomFillSync,
  randomInt: randomInt,
  randomUUID: randomUUID,
  scrypt: scrypt,
  scryptSync: scryptSync,
  sign: signOneShot,
  setEngine: setEngine,
  timingSafeEqual: timingSafeEqual,
  getFips: getFips,
  setFips: setFips,
  verify: verifyOneShot,
  hash: hash,
  Certificate: Certificate,
  Cipher: undefined,
  Cipheriv: Cipheriv,
  Decipher: undefined,
  Decipheriv: Decipheriv,
  DiffieHellman: DiffieHellman,
  DiffieHellmanGroup: DiffieHellmanGroup,
  ECDH: ECDH,
  Hash: deprecateCtor(Hash, "crypto.Hash constructor is deprecated.", "DEP0179"),
  Hmac: deprecateCtor(Hmac, "crypto.Hmac constructor is deprecated.", "DEP0181"),
  KeyObject: KeyObject,
  Sign: Sign,
  Verify: Verify,
  X509Certificate: X509Certificate,
  secureHeapUsed: secureHeapUsed,
  constants: constants
};
defProp(exports, "constants", { writable: false, configurable: false });
// (`length` / `name` as Node reports them.)
setName(getCiphers, "");
setName(getCurves, "");
setName(getHashes, "");
setName(setLen(timingSafeEqual, 0), "");
setLen(checkPrime, 1);
setLen(checkPrimeSync, 1);
setLen(generatePrimeSync, 1);
setLen(hash, 2);
setLen(randomFillSync, 1);
setLen(scrypt, 4);
setLen(scryptSync, 3);
classLike(KeyObject);
classLike(SecretKeyObject);
classLike(PublicKeyObject);
classLike(PrivateKeyObject);
defProp(exports, "fips", { get: getFips, set: setFips, enumerable: false, configurable: false });
// `prng` / `pseudoRandomBytes` / `rng`: legacy aliases of randomBytes.
["prng", "pseudoRandomBytes", "rng"].forEach(function (k) {
  defProp(exports, k, {
    get: function () { return randomBytes; },
    set: function (v) { defProp(exports, k, { value: v, writable: true, enumerable: true, configurable: true }); },
    enumerable: false,
    configurable: true
  });
});
// `webcrypto` / `subtle` are the global WebCrypto object, read on use (it
// installs on first touch, src/host/lazy.rs). Where the global `crypto` is
// this module (`kataan -e`, as `node -e`), the Web Crypto object it shadows
// is kept under `Symbol.for("kataan.webcrypto")`.
var WEBCRYPTO = Symbol.for("kataan.webcrypto");
function webcrypto() {
  var c = g[WEBCRYPTO];
  if (c) return c;
  c = g.crypto;
  return c === exports ? g[WEBCRYPTO] : c;
}
defProp(exports, "webcrypto", { get: webcrypto, configurable: false, enumerable: true });
defProp(exports, "subtle", { get: function () { return webcrypto().subtle; }, configurable: false, enumerable: true });
defProp(exports, "getRandomValues", { get: function () { return getRandomValues; }, configurable: false, enumerable: true });
return exports;
})
