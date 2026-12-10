// `node:v8`: the V8 value serializer (`serialize` / `deserialize`,
// `Serializer` / `Deserializer` and the `Default*` subclasses) on V8's wire
// format version 15 — so bytes written by Node read back here and the other
// way round — plus the heap / code statistics and the inert snapshot,
// coverage and promise-hook surface.
//
// The heap statistics are estimates from the engine's object counts (this
// engine has no V8 heap spaces); the heap snapshot is a well-formed but
// minimal one (a single root node), since the engine has no heap profiler.
(function (lib, h) {
"use strict";
var g = globalThis;
var types = h.nativeUtil.types;
var Buffer = g.Buffer;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function received(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + v.name;
  if (typeof v === "object") return "an instance of " + (v.constructor && v.constructor.name || "Object");
  var s = typeof v === "string" ? "'" + v + "'" : String(v);
  return "type " + typeof v + " (" + s + ")";
}
function argType(name, what, v) {
  return codeError(TypeError, 'The "' + name + '" argument must be ' + what + ". Received " + received(v), "ERR_INVALID_ARG_TYPE");
}
function isView(v) { return ArrayBuffer.isView(v); }

var LATEST = 15;
var T = {
  version: 0xFF, padding: 0x00, verifyCount: 0x3F, hole: 0x2D,
  undef: 0x5F, nul: 0x30, tru: 0x54, fals: 0x46,
  int32: 0x49, uint32: 0x55, dbl: 0x4E, bigint: 0x5A,
  utf8: 0x53, oneByte: 0x22, twoByte: 0x63,
  ref: 0x5E, obj: 0x6F, objEnd: 0x7B,
  sparse: 0x61, sparseEnd: 0x40, dense: 0x41, denseEnd: 0x24,
  date: 0x44, trueObj: 0x79, falseObj: 0x78, numObj: 0x6E, bigintObj: 0x7A, strObj: 0x73,
  regexp: 0x52, map: 0x3B, mapEnd: 0x3A, set: 0x27, setEnd: 0x2C,
  ab: 0x42, rab: 0x7E, abTransfer: 0x74, view: 0x56, sab: 0x75,
  error: 0x72, host: 0x5C
};
// A view's subtag, by constructor name.
var VIEW_TAGS = {
  Int8Array: 0x62, Uint8Array: 0x42, Uint8ClampedArray: 0x43, Int16Array: 0x77, Uint16Array: 0x57,
  Int32Array: 0x64, Uint32Array: 0x44, Float32Array: 0x66, Float64Array: 0x46,
  BigInt64Array: 0x71, BigUint64Array: 0x51, DataView: 0x3F
};
var VIEW_BY_TAG = {};
Object.keys(VIEW_TAGS).forEach(function (k) { VIEW_BY_TAG[VIEW_TAGS[k]] = k; });
// `Error` subclasses by `name`, and their tags.
var ERROR_TAGS = { EvalError: 0x45, RangeError: 0x52, ReferenceError: 0x46, SyntaxError: 0x53, TypeError: 0x54, URIError: 0x55 };
var ERROR_BY_TAG = {};
Object.keys(ERROR_TAGS).forEach(function (k) { ERROR_BY_TAG[ERROR_TAGS[k]] = k; });
var E_MESSAGE = 0x6D, E_STACK = 0x73, E_CAUSE = 0x63, E_END = 0x2E;
// RegExp flags, by their bit.
var RE_FLAGS = "gimyusvd";
var RE_BITS = { g: 1, i: 2, m: 4, y: 8, u: 16, s: 32, d: 128, v: 256 };

var scratch = new DataView(new ArrayBuffer(8));
var INDEX_KEY = /^(?:0|[1-9][0-9]*)$/;
function indexKey(k) { return INDEX_KEY.test(k) && +k <= 4294967294; }
function isSmi(n) { return (n | 0) === n && !Object.is(n, -0); }

function fnText(v) {
  try { return Function.prototype.toString.call(v); } catch (e) { return "function"; }
}
// What V8 calls a value in "could not be cloned".
function describe(v) {
  if (typeof v === "symbol") return String(v);
  if (typeof v === "function") return fnText(v);
  if (types.isProxy(v)) return Array.isArray(v) ? "[object Array]" : "#<Object>";
  if (types.isMapIterator(v)) return "[object Map Iterator]";
  if (types.isSetIterator(v)) return "[object Set Iterator]";
  var name = "Object";
  try {
    var p = Object.getPrototypeOf(v);
    var c = p && Object.getOwnPropertyDescriptor(p, "constructor");
    if (c && typeof c.value === "function" && c.value.name) name = c.value.name;
  } catch (e) { /* the default */ }
  return "#<" + name + ">";
}

// ------------------------------------------------------------ Serializer

// Internal state as non-enumerable own properties.
function hide(o, fields) {
  Object.keys(fields).forEach(function (k) {
    Object.defineProperty(o, k, { value: fields[k], writable: true, configurable: true, enumerable: false });
  });
}

function Serializer() {
  if (!new.target) throw new TypeError("Class constructor Serializer cannot be invoked without 'new'");
  hide(this, {
    _bytes: new Uint8Array(64), _len: 0, _ids: new Map(), _nextId: 0, _transfers: new Map(), _viewsAsHost: false
  });
}

function grow(s, n) {
  if (s._len + n <= s._bytes.length) return;
  var cap = s._bytes.length * 2;
  while (cap < s._len + n) cap *= 2;
  var b = new Uint8Array(cap);
  b.set(s._bytes.subarray(0, s._len));
  s._bytes = b;
}
function putByte(s, b) { grow(s, 1); s._bytes[s._len++] = b; }
function putBytes(s, u8) { grow(s, u8.length); s._bytes.set(u8, s._len); s._len += u8.length; }
function putVarint(s, n) {
  // (Up to 2^53: a 64-bit varint from a double.)
  do {
    var b = n % 128;
    n = Math.floor(n / 128);
    putByte(s, n > 0 ? b | 0x80 : b);
  } while (n > 0);
}
function varintSize(n) { var k = 1; while (n >= 128) { n = Math.floor(n / 128); k++; } return k; }
function putDouble(s, d) {
  // (NaN as V8 writes it: the canonical quiet NaN, sign clear.)
  if (d !== d) { putBytes(s, [0, 0, 0, 0, 0, 0, 0xF8, 0x7F]); return; }
  scratch.setFloat64(0, d, true);
  for (var i = 0; i < 8; i++) putByte(s, scratch.getUint8(i));
}
function putString(s, str) {
  var one = true;
  for (var i = 0; i < str.length; i++) if (str.charCodeAt(i) > 0xFF) { one = false; break; }
  if (one) {
    putByte(s, T.oneByte);
    putVarint(s, str.length);
    grow(s, str.length);
    for (var j = 0; j < str.length; j++) s._bytes[s._len++] = str.charCodeAt(j);
    return;
  }
  var bytes = str.length * 2;
  // (Two-byte data starts at an even offset.)
  if ((s._len + 1 + varintSize(bytes)) & 1) putByte(s, T.padding);
  putByte(s, T.twoByte);
  putVarint(s, bytes);
  grow(s, bytes);
  for (var k = 0; k < str.length; k++) {
    var c = str.charCodeAt(k);
    s._bytes[s._len++] = c & 0xFF;
    s._bytes[s._len++] = c >> 8;
  }
}
function putBigIntBits(s, n) {
  var neg = n < 0n;
  var mag = neg ? -n : n;
  var digits = [];
  while (mag > 0n) {
    digits.push(mag & 0xFFFFFFFFFFFFFFFFn);
    mag >>= 64n;
  }
  putVarint(s, digits.length * 8 * 2 + (neg ? 1 : 0));
  digits.forEach(function (d) {
    for (var i = 0; i < 8; i++) { putByte(s, Number(d & 0xFFn)); d >>= 8n; }
  });
}

function cloneError(s, v) {
  var Ctor = s._getDataCloneError;
  return new Ctor(describe(v) + " could not be cloned.");
}

function writeKey(s, k) {
  if (indexKey(k)) {
    var n = +k;
    if (isSmi(n)) { putByte(s, T.int32); putVarint(s, ((n << 1) ^ (n >> 31)) >>> 0); } else { putByte(s, T.dbl); putDouble(s, n); }
  } else {
    putString(s, k);
  }
}

// Own enumerable string-keyed properties of `o` from `keys`, as key/value
// pairs; the number written (a property a getter removed is skipped).
function writeProps(s, o, keys) {
  var n = 0;
  for (var i = 0; i < keys.length; i++) {
    var d = Object.getOwnPropertyDescriptor(o, keys[i]);
    if (!d || !d.enumerable) continue;
    var v = o[keys[i]];
    writeKey(s, keys[i]);
    writeValue(s, v);
    n++;
  }
  return n;
}

function writeValue(s, v) {
  switch (typeof v) {
    case "undefined": putByte(s, T.undef); return;
    case "boolean": putByte(s, v ? T.tru : T.fals); return;
    case "number":
      if (isSmi(v)) { putByte(s, T.int32); putVarint(s, ((v << 1) ^ (v >> 31)) >>> 0); } else { putByte(s, T.dbl); putDouble(s, v); }
      return;
    case "bigint": putByte(s, T.bigint); putBigIntBits(s, v); return;
    case "string": putString(s, v); return;
    case "symbol":
    case "function":
      throw cloneError(s, v);
  }
  if (v === null) { putByte(s, T.nul); return; }
  // A view's buffer is written (and numbered) before the view.
  if (isView(v) && !s._viewsAsHost && !s._ids.has(v)) writeValue(s, v.buffer);
  var seen = s._ids.get(v);
  if (seen !== undefined) { putByte(s, T.ref); putVarint(s, seen); return; }
  if (types.isProxy(v)) throw cloneError(s, v);
  s._ids.set(v, s._nextId++);
  writeReceiver(s, v);
}

function writeReceiver(s, v) {
  if (Array.isArray(v)) return writeArray(s, v);
  if (types.isDate(v)) { putByte(s, T.date); putDouble(s, v.getTime()); return; }
  if (types.isRegExp(v)) {
    putByte(s, T.regexp);
    putString(s, v.source);
    var bits = 0, flags = v.flags;
    for (var i = 0; i < flags.length; i++) bits |= RE_BITS[flags[i]] || 0;
    putVarint(s, bits);
    return;
  }
  if (types.isMap(v)) {
    putByte(s, T.map);
    var entries = Array.from(Map.prototype.entries.call(v));
    entries.forEach(function (e) { writeValue(s, e[0]); writeValue(s, e[1]); });
    putByte(s, T.mapEnd);
    putVarint(s, entries.length * 2);
    return;
  }
  if (types.isSet(v)) {
    putByte(s, T.set);
    var vals = Array.from(Set.prototype.values.call(v));
    vals.forEach(function (x) { writeValue(s, x); });
    putByte(s, T.setEnd);
    putVarint(s, vals.length);
    return;
  }
  if (types.isSharedArrayBuffer(v)) {
    if (typeof s._getSharedArrayBufferId !== "function") throw cloneError(s, v);
    putByte(s, T.sab);
    putVarint(s, s._getSharedArrayBufferId(v) >>> 0);
    return;
  }
  if (types.isArrayBuffer(v)) {
    var t = s._transfers.get(v);
    if (t !== undefined) { putByte(s, T.abTransfer); putVarint(s, t); return; }
    putByte(s, T.ab);
    putVarint(s, v.byteLength);
    putBytes(s, new Uint8Array(v));
    return;
  }
  if (isView(v)) {
    if (s._viewsAsHost) {
      putByte(s, T.host);
      s._writeHostObject(v);
      return;
    }
    putByte(s, T.view);
    putByte(s, VIEW_TAGS[types.isDataView(v) ? "DataView" : Object.prototype.toString.call(v).slice(8, -1)]);
    putVarint(s, v.byteOffset);
    putVarint(s, v.byteLength);
    putVarint(s, 0);
    return;
  }
  if (types.isNumberObject(v)) { putByte(s, T.numObj); putDouble(s, Number.prototype.valueOf.call(v)); return; }
  if (types.isBooleanObject(v)) { putByte(s, Boolean.prototype.valueOf.call(v) ? T.trueObj : T.falseObj); return; }
  if (types.isStringObject(v)) { putByte(s, T.strObj); putString(s, String.prototype.valueOf.call(v)); return; }
  if (types.isBigIntObject(v)) { putByte(s, T.bigintObj); putBigIntBits(s, BigInt.prototype.valueOf.call(v)); return; }
  if (types.isNativeError(v)) return writeError(s, v);
  if (types.isSymbolObject(v) || types.isWeakMap(v) || types.isWeakSet(v) || types.isPromise(v) ||
      types.isMapIterator(v) || types.isSetIterator(v) || types.isGeneratorObject(v) ||
      types.isModuleNamespaceObject(v) || types.isArgumentsObject(v) ||
      (typeof g.WeakRef === "function" && v instanceof g.WeakRef) ||
      (typeof g.FinalizationRegistry === "function" && v instanceof g.FinalizationRegistry)) {
    throw cloneError(s, v);
  }
  putByte(s, T.obj);
  var n = writeProps(s, v, Object.keys(v));
  putByte(s, T.objEnd);
  putVarint(s, n);
}

function writeArray(s, a) {
  var len = a.length;
  var keys = Object.keys(a);
  var indices = 0;
  for (var i = 0; i < keys.length && indexKey(keys[i]); i++) indices++;
  if (indices === len) {
    putByte(s, T.dense);
    putVarint(s, len);
    for (var j = 0; j < len; j++) writeValue(s, a[j]);
    var n = writeProps(s, a, keys.slice(indices));
    putByte(s, T.denseEnd);
    putVarint(s, n);
    putVarint(s, len);
    return;
  }
  putByte(s, T.sparse);
  putVarint(s, len);
  var m = writeProps(s, a, keys);
  putByte(s, T.sparseEnd);
  putVarint(s, m);
  putVarint(s, len);
}

function writeError(s, e) {
  putByte(s, T.error);
  var name;
  try { name = String(e.name); } catch (x) { name = ""; }
  if (Object.prototype.hasOwnProperty.call(ERROR_TAGS, name)) putByte(s, ERROR_TAGS[name]);
  var md = Object.getOwnPropertyDescriptor(e, "message");
  if (md && "value" in md) { putByte(s, E_MESSAGE); putString(s, String(md.value)); }
  var stack = e.stack;
  if (typeof stack === "string") { putByte(s, E_STACK); putString(s, stack); }
  var cd = Object.getOwnPropertyDescriptor(e, "cause");
  if (cd && "value" in cd) { putByte(s, E_CAUSE); writeValue(s, cd.value); }
  putByte(s, E_END);
}

Serializer.prototype.writeHeader = function writeHeader() {
  putByte(this, T.version);
  putVarint(this, LATEST);
};
Serializer.prototype.writeValue = function writeValue_(value) {
  var mark = this._len;
  try {
    writeValue(this, value);
  } catch (e) {
    this._len = mark;
    throw e;
  }
  return true;
};
Serializer.prototype.releaseBuffer = function releaseBuffer() {
  // (A buffer of its own, not a pool slice.)
  var out = Buffer.from(this._bytes.slice(0, this._len).buffer);
  this._bytes = new Uint8Array(64);
  this._len = 0;
  return out;
};
Serializer.prototype.transferArrayBuffer = function transferArrayBuffer(id, arrayBuffer) {
  if (!types.isAnyArrayBuffer(arrayBuffer)) throw argType("arrayBuffer", "an instance of ArrayBuffer or SharedArrayBuffer", arrayBuffer);
  this._transfers.set(arrayBuffer, id >>> 0);
};
Serializer.prototype.writeUint32 = function writeUint32(value) { putVarint(this, value >>> 0); };
Serializer.prototype.writeUint64 = function writeUint64(hi, lo) {
  var big = (BigInt(hi >>> 0) << 32n) | BigInt(lo >>> 0);
  do {
    var b = Number(big & 0x7Fn);
    big >>= 7n;
    putByte(this, big > 0n ? b | 0x80 : b);
  } while (big > 0n);
};
Serializer.prototype.writeDouble = function writeDouble(value) { putDouble(this, Number(value)); };
Serializer.prototype.writeRawBytes = function writeRawBytes(source) {
  if (!isView(source)) throw codeError(TypeError, "source must be a TypedArray or a DataView", "ERR_INVALID_ARG_TYPE");
  putBytes(this, new Uint8Array(source.buffer, source.byteOffset, source.byteLength));
};
Serializer.prototype._setTreatArrayBufferViewsAsHostObjects = function _setTreatArrayBufferViewsAsHostObjects(flag) {
  this._viewsAsHost = !!flag;
};
Serializer.prototype._getDataCloneError = Error;

// ---------------------------------------------------------- Deserializer

function bad() { return new Error("Unable to deserialize cloned data."); }

function Deserializer(buffer) {
  if (!new.target) throw new TypeError("Class constructor Deserializer cannot be invoked without 'new'");
  if (!isView(buffer)) throw codeError(TypeError, "buffer must be a TypedArray or a DataView", "ERR_INVALID_ARG_TYPE");
  this.buffer = buffer;
  hide(this, {
    _u8: new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength),
    _pos: 0, _version: 0, _objects: new Map(), _nextId: 0, _transfers: new Map()
  });
}

function getByte(d) {
  if (d._pos >= d._u8.length) throw bad();
  return d._u8[d._pos++];
}
function getVarint(d) {
  var n = 0, mul = 1, b;
  do {
    b = getByte(d);
    n += (b & 0x7F) * mul;
    mul *= 128;
  } while (b & 0x80);
  return n;
}
function getBytes(d, n) {
  if (n > d._u8.length - d._pos) throw bad();
  var out = d._u8.subarray(d._pos, d._pos + n);
  d._pos += n;
  return out;
}
function getDouble(d) {
  var b = getBytes(d, 8);
  for (var i = 0; i < 8; i++) scratch.setUint8(i, b[i]);
  return scratch.getFloat64(0, true);
}
// The next tag, past padding.
function peekTag(d) {
  var p = d._pos;
  while (p < d._u8.length && d._u8[p] === T.padding) p++;
  return p < d._u8.length ? d._u8[p] : -1;
}
function readTag(d) {
  var t;
  do { t = getByte(d); } while (t === T.padding);
  return t;
}
function latin1(bytes) {
  var s = "";
  for (var i = 0; i < bytes.length; i += 8192) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 8192));
  return s;
}
function utf16(bytes) {
  if (bytes.length & 1) throw bad();
  var s = "";
  var units = [];
  for (var i = 0; i < bytes.length; i += 2) {
    units.push(bytes[i] | (bytes[i + 1] << 8));
    if (units.length === 8192) { s += String.fromCharCode.apply(null, units); units = []; }
  }
  return s + String.fromCharCode.apply(null, units);
}
function getBigIntBits(d) {
  var bits = getVarint(d);
  var n = Math.floor(bits / 2);
  var bytes = getBytes(d, n);
  var v = 0n;
  for (var i = n - 1; i >= 0; i--) v = (v << 8n) | BigInt(bytes[i]);
  return bits & 1 ? -v : v;
}
function track(d, id, v) { d._objects.set(id, v); return v; }

function readString(d, tag) {
  var n = getVarint(d);
  var b = getBytes(d, n);
  if (tag === T.oneByte) return latin1(b);
  if (tag === T.twoByte) return utf16(b);
  return new g.TextDecoder().decode(b);
}

function readValue(d) {
  var v = readInner(d);
  // An ArrayBuffer followed by a view tag is that view's buffer.
  if (types.isAnyArrayBuffer(v) && peekTag(d) === T.view) {
    readTag(d);
    v = readView(d, v);
  }
  return v;
}

function readView(d, buf) {
  var sub = getByte(d);
  var off = getVarint(d);
  var len = getVarint(d);
  if (d._version >= 14) getVarint(d);
  var name = VIEW_BY_TAG[sub];
  if (!name || off + len > buf.byteLength) throw bad();
  var id = d._nextId++;
  var view;
  if (name === "DataView") view = new DataView(buf, off, len);
  else {
    var C = g[name];
    if (len % C.BYTES_PER_ELEMENT || off % C.BYTES_PER_ELEMENT) throw bad();
    view = new C(buf, off, len / C.BYTES_PER_ELEMENT);
  }
  return track(d, id, view);
}

function readKey(d) {
  var k = readValue(d);
  if (typeof k !== "string" && typeof k !== "number") throw bad();
  return k;
}
// Key/value pairs into `o` until `end`; their number.
function readProps(d, o, end) {
  var n = 0;
  for (;;) {
    if (peekTag(d) === end) { readTag(d); return n; }
    var k = readKey(d);
    o[k] = readValue(d);
    n++;
  }
}

function readInner(d) {
  var tag = readTag(d);
  var id, o, n, len;
  switch (tag) {
    case T.verifyCount: getVarint(d); return readInner(d);
    case T.undef: return undefined;
    case T.nul: return null;
    case T.tru: return true;
    case T.fals: return false;
    case T.int32: n = getVarint(d); return (n % 2 ? -(n + 1) / 2 : n / 2);
    case T.uint32: return getVarint(d);
    case T.dbl: return getDouble(d);
    case T.bigint: return getBigIntBits(d);
    case T.utf8: case T.oneByte: case T.twoByte: return readString(d, tag);
    case T.ref:
      id = getVarint(d);
      if (!d._objects.has(id)) throw bad();
      return d._objects.get(id);
    case T.obj:
      o = track(d, d._nextId++, {});
      n = readProps(d, o, T.objEnd);
      if (getVarint(d) !== n) throw bad();
      return o;
    case T.dense:
      len = getVarint(d);
      o = track(d, d._nextId++, new Array(len));
      for (var i = 0; i < len; i++) {
        if (peekTag(d) === T.hole) { readTag(d); continue; }
        o[i] = readValue(d);
      }
      n = readProps(d, o, T.denseEnd);
      if (getVarint(d) !== n || getVarint(d) !== len) throw bad();
      return o;
    case T.sparse:
      len = getVarint(d);
      o = track(d, d._nextId++, new Array(len));
      n = readProps(d, o, T.sparseEnd);
      if (getVarint(d) !== n || getVarint(d) !== len) throw bad();
      return o;
    case T.date: return track(d, d._nextId++, new Date(getDouble(d)));
    case T.trueObj: return track(d, d._nextId++, Object(true));
    case T.falseObj: return track(d, d._nextId++, Object(false));
    case T.numObj: return track(d, d._nextId++, Object(getDouble(d)));
    case T.bigintObj: return track(d, d._nextId++, Object(getBigIntBits(d)));
    case T.strObj:
      id = d._nextId++;
      var st = readValue(d);
      if (typeof st !== "string") throw bad();
      return track(d, id, Object(st));
    case T.regexp:
      id = d._nextId++;
      var src = readValue(d);
      var bits = getVarint(d);
      var flags = "";
      for (var f = 0; f < RE_FLAGS.length; f++) if (bits & RE_BITS[RE_FLAGS[f]]) flags += RE_FLAGS[f];
      if (typeof src !== "string") throw bad();
      return track(d, id, new RegExp(src, flags));
    case T.map:
      o = track(d, d._nextId++, new Map());
      n = 0;
      while (peekTag(d) !== T.mapEnd) {
        var mk = readValue(d);
        Map.prototype.set.call(o, mk, readValue(d));
        n += 2;
      }
      readTag(d);
      if (getVarint(d) !== n) throw bad();
      return o;
    case T.set:
      o = track(d, d._nextId++, new Set());
      n = 0;
      while (peekTag(d) !== T.setEnd) { Set.prototype.add.call(o, readValue(d)); n++; }
      readTag(d);
      if (getVarint(d) !== n) throw bad();
      return o;
    case T.ab:
    case T.rab:
      id = d._nextId++;
      len = getVarint(d);
      if (tag === T.rab) getVarint(d);
      var ab = new ArrayBuffer(len);
      new Uint8Array(ab).set(getBytes(d, len));
      return track(d, id, ab);
    case T.abTransfer:
    case T.sab:
      id = d._nextId++;
      var tid = getVarint(d);
      if (!d._transfers.has(tid)) throw bad();
      return track(d, id, d._transfers.get(tid));
    case T.error: return readError(d);
    case T.host:
      id = d._nextId++;
      if (typeof d._readHostObject !== "function") throw bad();
      o = d._readHostObject();
      if (o === null || (typeof o !== "object" && typeof o !== "function")) throw bad();
      return track(d, id, o);
    default:
      throw bad();
  }
}

function readError(d) {
  var id = d._nextId++;
  var ctor = Error, message, hasMessage = false, stack, hasCause = false, cause;
  for (;;) {
    var t = readTag(d);
    if (t === E_END) break;
    if (ERROR_BY_TAG[t]) { ctor = g[ERROR_BY_TAG[t]]; continue; }
    if (t === E_MESSAGE) {
      var m = readValue(d);
      if (typeof m !== "string") throw bad();
      message = m;
      hasMessage = true;
    } else if (t === E_STACK) {
      var s = readValue(d);
      if (typeof s !== "string") throw bad();
      stack = s;
    } else if (t === E_CAUSE) {
      hasCause = true;
      cause = readValue(d);
    } else {
      throw bad();
    }
  }
  var e = hasMessage ? new ctor(message) : new ctor();
  Object.defineProperty(e, "stack", { value: stack, writable: true, configurable: true, enumerable: false });
  if (hasCause) Object.defineProperty(e, "cause", { value: cause, writable: true, configurable: true, enumerable: false });
  return track(d, id, e);
}

Deserializer.prototype.readHeader = function readHeader() {
  if (this._u8[this._pos] === T.version) {
    this._pos++;
    var v = getVarint(this);
    if (v > LATEST || v < 13) throw new Error("Unable to deserialize cloned data due to invalid or unsupported version.");
    this._version = v;
    return true;
  }
  throw new Error("Unable to deserialize cloned data due to invalid or unsupported version.");
};
Deserializer.prototype.readValue = function readValue_() { return readValue(this); };
Deserializer.prototype.getWireFormatVersion = function getWireFormatVersion() { return this._version; };
Deserializer.prototype.transferArrayBuffer = function transferArrayBuffer(id, arrayBuffer) {
  if (!types.isAnyArrayBuffer(arrayBuffer)) throw argType("arrayBuffer", "an instance of ArrayBuffer or SharedArrayBuffer", arrayBuffer);
  this._transfers.set(id >>> 0, arrayBuffer);
};
Deserializer.prototype.readUint32 = function readUint32() { return getVarint(this) >>> 0; };
Deserializer.prototype.readUint64 = function readUint64() {
  var big = 0n, shift = 0n, b;
  do {
    b = getByte(this);
    big |= BigInt(b & 0x7F) << shift;
    shift += 7n;
  } while (b & 0x80);
  return [Number((big >> 32n) & 0xFFFFFFFFn), Number(big & 0xFFFFFFFFn)];
};
Deserializer.prototype.readDouble = function readDouble() { return getDouble(this); };
Deserializer.prototype._readRawBytes = function _readRawBytes(length) {
  var at = this._pos;
  getBytes(this, length);
  return at;
};
Deserializer.prototype.readRawBytes = function readRawBytes(length) {
  var off = this._readRawBytes(length);
  return Buffer.from(this.buffer.buffer, this.buffer.byteOffset + off, length);
};

// --------------------------------------------- Default (Node's) flavours

// Node writes views as host objects: a type index, the byte length and the
// bytes (a `Buffer` is index 10).
var VIEW_TYPES = ["Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array", "Int32Array",
  "Uint32Array", "Float32Array", "Float64Array", "DataView", "Buffer", "BigInt64Array", "BigUint64Array"];

class DefaultSerializer extends Serializer {
  constructor() {
    super();
    this._setTreatArrayBufferViewsAsHostObjects(true);
  }
  _writeHostObject(abView) {
    var i;
    if (abView.constructor === Buffer) i = 10;
    else i = VIEW_TYPES.indexOf(types.isDataView(abView) ? "DataView" : Object.prototype.toString.call(abView).slice(8, -1));
    if (i < 0) {
      throw new this._getDataCloneError("Unserializable host object: " + h.nativeUtil.inspect(abView));
    }
    this.writeUint32(i);
    this.writeUint32(abView.byteLength);
    this.writeRawBytes(new Uint8Array(abView.buffer, abView.byteOffset, abView.byteLength));
  }
}

class DefaultDeserializer extends Deserializer {
  _readHostObject() {
    var typeIndex = this.readUint32();
    var byteLength = this.readUint32();
    var offset = this._readRawBytes(byteLength);
    var name = VIEW_TYPES[typeIndex];
    if (name === undefined) throw bad();
    var C = name === "Buffer" ? Buffer : g[name];
    var size = C.BYTES_PER_ELEMENT || 1;
    var at = this.buffer.byteOffset + offset;
    if (at % size === 0) {
      if (name === "Buffer") return Buffer.from(this.buffer.buffer, at, byteLength);
      return new C(this.buffer.buffer, at, byteLength / size);
    }
    var copy = new Uint8Array(byteLength);
    copy.set(new Uint8Array(this.buffer.buffer, at, byteLength));
    return name === "Buffer" ? Buffer.from(copy.buffer) : new C(copy.buffer, 0, byteLength / size);
  }
}

function serialize(value) {
  var ser = new DefaultSerializer();
  ser.writeHeader();
  ser.writeValue(value);
  return ser.releaseBuffer();
}
function deserialize(buffer) {
  var der = new DefaultDeserializer(buffer);
  der.readHeader();
  return der.readValue();
}

// ------------------------------------------------------ heap statistics

var CELL = 64;
function counts() {
  var c = h.heapCounts();
  return { used: c[0] * CELL, total: Math.max(c[1], c[0]) * CELL + 1048576 };
}
var HEAP_LIMIT = 4345298944;
function getHeapStatistics() {
  var c = counts();
  return {
    total_heap_size: c.total,
    total_heap_size_executable: 262144,
    total_physical_size: c.total,
    total_available_size: HEAP_LIMIT - c.used,
    used_heap_size: c.used,
    heap_size_limit: HEAP_LIMIT,
    malloced_memory: 262144,
    peak_malloced_memory: 1048576,
    does_zap_garbage: 0,
    number_of_native_contexts: 1,
    number_of_detached_contexts: 0,
    total_global_handles_size: 8192,
    used_global_handles_size: 2112,
    external_memory: 0
  };
}
var SPACES = ["read_only_space", "new_space", "old_space", "code_space", "shared_space", "trusted_space",
  "new_large_object_space", "large_object_space", "code_large_object_space", "shared_large_object_space",
  "trusted_large_object_space"];
function getHeapSpaceStatistics() {
  var c = counts();
  return SPACES.map(function (name) {
    var old = name === "old_space";
    return {
      space_name: name,
      space_size: old ? c.total : 0,
      space_used_size: old ? c.used : 0,
      space_available_size: old ? c.total - c.used : 0,
      physical_space_size: old ? c.total : 0
    };
  });
}
function getHeapCodeStatistics() {
  return { code_and_metadata_size: 0, bytecode_and_metadata_size: 0, external_script_source_size: 0, cpu_profiler_metadata_size: 0 };
}

// A stable tag for this engine build (FNV-1a of its version).
function cachedDataVersionTag() {
  var s = "kataan " + (g.process && g.process.version || "");
  var x = 0x811C9DC5;
  for (var i = 0; i < s.length; i++) { x ^= s.charCodeAt(i); x = Math.imul(x, 0x01000193) >>> 0; }
  return x;
}

function setFlagsFromString(flags) {
  if (typeof flags !== "string") throw argType("flags", "of type string", flags);
}

function setHeapSnapshotNearHeapLimit(limit) {
  if (typeof limit !== "number") throw argType("limit", "of type number", limit);
  if (!Number.isInteger(limit) || limit < 1 || limit > 4294967295) {
    throw codeError(RangeError, 'The value of "limit" is out of range. It must be >= 1 && <= 4294967295. Received ' + limit, "ERR_OUT_OF_RANGE");
  }
}

// A minimal heap snapshot (one synthetic root node), in V8's JSON layout.
function snapshotJson() {
  return JSON.stringify({
    snapshot: {
      meta: {
        node_fields: ["type", "name", "id", "self_size", "edge_count", "detachedness"],
        node_types: [["hidden", "array", "string", "object", "code", "closure", "regexp", "number", "native",
          "synthetic", "concatenated string", "sliced string", "symbol", "bigint", "object shape"],
        "string", "number", "number", "number", "number"],
        edge_fields: ["type", "name_or_index", "to_node"],
        edge_types: [["context", "element", "property", "internal", "hidden", "shortcut", "weak"], "string_or_number", "node"],
        trace_function_info_fields: ["function_id", "name", "script_name", "script_id", "line", "column"],
        trace_node_fields: ["id", "function_info_index", "count", "size", "children"],
        sample_fields: ["timestamp_us", "last_assigned_id"],
        location_fields: ["object_index", "script_id", "line", "column"]
      },
      node_count: 1,
      edge_count: 0,
      trace_function_count: 0
    },
    nodes: [9, 0, 1, 0, 0, 0],
    edges: [],
    trace_function_infos: [],
    trace_tree: [],
    samples: [],
    locations: [],
    strings: [""]
  });
}
var snapshotSeq = 0;
function pad(n, w) { n = String(n); while (n.length < w) n = "0" + n; return n; }
function writeHeapSnapshot(filename, options) {
  if (filename === undefined || filename === null) {
    var d = new Date();
    filename = "Heap." + d.getFullYear() + pad(d.getMonth() + 1, 2) + pad(d.getDate(), 2) + "." +
      pad(d.getHours(), 2) + pad(d.getMinutes(), 2) + pad(d.getSeconds(), 2) + "." +
      g.process.pid + "." + (lib.worker_threads ? lib.worker_threads.threadId : 0) + "." + pad(++snapshotSeq, 3) + ".heapsnapshot";
  } else if (typeof filename !== "string" && !(filename instanceof Uint8Array) && !(g.URL && filename instanceof g.URL)) {
    throw argType("path", "of type string or an instance of Buffer or URL", filename);
  }
  lib.fs.writeFileSync(filename, snapshotJson());
  return String(filename);
}
var HeapSnapshotStream;
function getHeapSnapshot(options) {
  if (!HeapSnapshotStream) {
    HeapSnapshotStream = class HeapSnapshotStream extends lib.stream.Readable {
      constructor() {
        super();
        this._json = snapshotJson();
      }
      _read() {
        if (this._json === null) { this.push(null); return; }
        var b = Buffer.from(this._json);
        this._json = null;
        this.push(b);
      }
    };
  }
  return new HeapSnapshotStream();
}

function queryObjects(ctor) {
  var options = arguments[1];
  if (typeof ctor !== "function") throw argType("constructor", "of type function", ctor);
  // (No heap walk here: nothing is reported.)
  return options && options.format === "summary" ? [] : 0;
}

// ------------------------------------- snapshot / coverage / promise hooks

function notBuilding() {
  return codeError(Error, "Operation cannot be invoked when not building startup snapshot", "ERR_NOT_BUILDING_SNAPSHOT");
}
var startupSnapshot = {
  addDeserializeCallback: function addDeserializeCallback(callback, data) { throw notBuilding(); },
  addSerializeCallback: function addSerializeCallback(callback, data) { throw notBuilding(); },
  setDeserializeMainFunction: function setDeserializeMainFunction(callback, data) { throw notBuilding(); },
  // (Node 22 answers its flag word, 0, rather than a boolean.)
  isBuildingSnapshot: function isBuildingSnapshot() { return 0; }
};

// Promise hooks register but never fire (the engine has no promise-hook
// callbacks); each returns its stop function, as Node's do.
function hookFn(name) {
  return function (hook) {
    if (typeof hook !== "function") throw argType(name, "of type function", hook);
    return function stop() {};
  };
}
var promiseHooks = {
  createHook: function createHook(hooks) {
    var o = hooks || {};
    [["init", "initHook"], ["before", "beforeHook"], ["after", "afterHook"], ["settled", "settledHook"]].forEach(function (p) {
      if (o[p[0]] !== undefined && typeof o[p[0]] !== "function") throw argType(p[1], "of type function", o[p[0]]);
    });
    return function stop() {};
  },
  onInit: hookFn("initHook"),
  onBefore: hookFn("beforeHook"),
  onAfter: hookFn("afterHook"),
  onSettled: hookFn("settledHook")
};

class GCProfiler {
  start() {
    if (this._start === undefined) this._start = Date.now();
  }
  stop() {
    if (this._start === undefined) return undefined;
    var r = { version: 1, startTime: this._start, statistics: [], endTime: Date.now() };
    this._start = undefined;
    return r;
  }
}

// Node's Serializer / Deserializer methods are V8 builtins: no declared
// parameters, named after their property.
[[Serializer.prototype, ["writeValue", "transferArrayBuffer", "writeUint32", "writeUint64", "writeDouble", "writeRawBytes"]],
 [Deserializer.prototype, ["readValue", "transferArrayBuffer"]]].forEach(function (e) {
  e[1].forEach(function (k) {
    var f = e[0][k];
    if (typeof f !== "function") return;
    Object.defineProperty(f, "length", { value: 0 });
    Object.defineProperty(f, "name", { value: k });
  });
});
[Serializer, Deserializer].forEach(function (C) {
  Object.defineProperty(C, "prototype", { writable: false });
});
if (typeof promiseHooks.createHook === "function") Object.defineProperty(promiseHooks.createHook, "length", { value: 0 });

return {
  cachedDataVersionTag: cachedDataVersionTag,
  getHeapSnapshot: getHeapSnapshot,
  getHeapStatistics: getHeapStatistics,
  getHeapSpaceStatistics: getHeapSpaceStatistics,
  getHeapCodeStatistics: getHeapCodeStatistics,
  setFlagsFromString: setFlagsFromString,
  Serializer: Serializer,
  Deserializer: Deserializer,
  DefaultSerializer: DefaultSerializer,
  DefaultDeserializer: DefaultDeserializer,
  deserialize: deserialize,
  takeCoverage: undefined,
  stopCoverage: undefined,
  serialize: serialize,
  writeHeapSnapshot: writeHeapSnapshot,
  promiseHooks: promiseHooks,
  queryObjects: queryObjects,
  startupSnapshot: startupSnapshot,
  setHeapSnapshotNearHeapLimit: setHeapSnapshotNearHeapLimit,
  GCProfiler: GCProfiler
};
})
