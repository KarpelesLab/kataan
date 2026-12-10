// WHATWG fetch for the kataan host runtime (ROADMAP §4.4): Headers, Request,
// Response, the Body mixin and fetch(), plus the Blob / File / FormData
// subset bodies need (each defined only when the global is absent). Bodies
// are streams from src/host/js/streams.js (byte streams, as the Fetch spec
// has them). Evaluates to a factory taking the host primitives from
// src/host/fetch.rs and the streams internals. Written against the WHATWG
// Fetch / File API specifications.
(function (start, abortTransfer, resumeTransfer, uploadChunk, dataUrl, utf8Encode, utf8Decode, streams, clone) {
  'use strict';
  var g = globalThis;
  var EMPTY = new Uint8Array(0);

  function define(name, value) {
    // (A global the script defined before a deferred install keeps its own
    // value: src/host/lazy.rs.)
    if (Object.prototype.hasOwnProperty.call(g, name)) return;
    Object.defineProperty(g, name, { value: value, writable: true, configurable: true });
  }
  function tag(cls, name) {
    Object.defineProperty(cls.prototype, Symbol.toStringTag, { value: name, configurable: true });
  }
  // WebIDL members are enumerable: the own string-keyed members of `obj`
  // but `constructor` (and a class's own `prototype` / `length` / `name`).
  function idl(obj) {
    var keys = Object.getOwnPropertyNames(obj);
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      if (k === 'constructor') continue;
      if (typeof obj === 'function' && (k === 'prototype' || k === 'length' || k === 'name')) continue;
      var d = Object.getOwnPropertyDescriptor(obj, k);
      d.enumerable = true;
      Object.defineProperty(obj, k, d);
    }
  }
  function setLength(fn, n) {
    Object.defineProperty(fn, 'length', { value: n, configurable: true });
  }
  // The pair iterators of FormData / Headers (`<Name> Iterator` objects over
  // a snapshot of the entries).
  var ITER = new WeakMap();
  var IteratorProto = Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]()));
  function pairIterator(name) {
    var proto = Object.create(IteratorProto);
    Object.defineProperty(proto, 'next', {
      value: function next() {
        var st = ITER.get(this);
        if (!st || st.proto !== proto) throw new TypeError('next method called on incompatible receiver');
        if (st.i >= st.list.length) return { value: undefined, done: true };
        var e = st.list[st.i++];
        return { value: st.kind === 0 ? [e[0], e[1]] : st.kind === 1 ? e[0] : e[1], done: false };
      }, writable: true, enumerable: true, configurable: true
    });
    Object.defineProperty(proto, Symbol.toStringTag, { value: name + ' Iterator', configurable: true });
    return function (list, kind) {
      var it = Object.create(proto);
      ITER.set(it, { proto: proto, list: list, kind: kind, i: 0 });
      return it;
    };
  }
  function iterable(cls, name, entries) {
    var make = pairIterator(name);
    var methods = {
      entries: function entries() { return make(entries_(this), 0); },
      keys: function keys() { return make(entries_(this), 1); },
      values: function values() { return make(entries_(this), 2); }
    };
    function entries_(self) { return entries(self); }
    Object.keys(methods).forEach(function (k) {
      Object.defineProperty(cls.prototype, k, { value: methods[k], writable: true, configurable: true });
    });
    Object.defineProperty(cls.prototype, Symbol.iterator,
      { value: methods.entries, writable: true, configurable: true });
  }
  function isObject(v) {
    return (typeof v === 'object' && v !== null) || typeof v === 'function';
  }
  function concat(chunks, total) {
    if (chunks.length === 1) return chunks[0];
    var out = new Uint8Array(total), off = 0;
    for (var i = 0; i < chunks.length; i++) { out.set(chunks[i], off); off += chunks[i].length; }
    return out;
  }
  function viewBytes(v) {
    // A fresh copy of a BufferSource's bytes.
    if (v instanceof ArrayBuffer) return new Uint8Array(v.slice(0));
    if (typeof SharedArrayBuffer === 'function' && v instanceof SharedArrayBuffer) {
      return new Uint8Array(v.slice(0));
    }
    return new Uint8Array(v.buffer, v.byteOffset, v.byteLength).slice();
  }
  function fetchFailed(message) {
    return new TypeError('fetch failed', { cause: new Error(message) });
  }
  // What an ERR_INVALID_ARG_TYPE message says it received.
  function received(v) {
    if (v === null || v === undefined) return String(v);
    if (typeof v === 'function') return 'function ' + v.name;
    if (typeof v === 'object') {
      var c = v.constructor;
      return c && c.name ? 'an instance of ' + c.name : 'an instance of Object';
    }
    var shown = typeof v === 'string' ? "'" + v + "'" : String(v);
    return 'type ' + typeof v + ' (' + shown + ')';
  }
  function argTypeError(message) {
    var e = new TypeError(message);
    e.code = 'ERR_INVALID_ARG_TYPE';
    return e;
  }
  // A chunk of a streamed request body as Node's fetch writes it to the
  // socket: a string as UTF-8, any view's bytes as they are; an
  // ArrayBuffer, or anything else, fails the request.
  function uploadBytes(v) {
    if (v instanceof Uint8Array) return v;
    if (typeof v === 'string') return utf8Encode(v);
    if (ArrayBuffer.isView(v)) return new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
    if (v instanceof ArrayBuffer) {
      throw argTypeError('The "chunk" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received ' + received(v));
    }
    throw argTypeError('The "string" argument must be of type string or an instance of Buffer or ArrayBuffer. Received ' + received(v));
  }

  // ---------------------------------------------------------------------
  // Streams (src/host/js/streams.js; `streams` is its internals object)
  // ---------------------------------------------------------------------
  var RS = g.ReadableStream;
  function streamDisturbed(stream) { return streams.isDisturbed(stream); }
  // A byte stream holding a copy of `bytes`, already closed.
  function streamOf(bytes) {
    var made = streams.byteStream(null, null, 0);
    if (bytes.length) made.enqueue(bytes.slice());
    made.close();
    return made.stream;
  }
  function readAll(stream) {
    var reader = stream.getReader();
    var chunks = [], total = 0;
    function step() {
      return reader.read().then(function (r) {
        if (r.done) { reader.releaseLock(); return concat(chunks, total); }
        var v = r.value;
        if (!(v instanceof Uint8Array)) {
          if (ArrayBuffer.isView(v) || v instanceof ArrayBuffer) v = viewBytes(v);
          else throw new TypeError('Received non-Uint8Array chunk');
        }
        chunks.push(v);
        total += v.length;
        return step();
      });
    }
    return step();
  }

  // ---------------------------------------------------------------------
  // Blob / File
  // ---------------------------------------------------------------------
  var BLOB = new WeakMap();
  var Blob = g.Blob;
  var ownBlob = typeof Blob !== 'function';
  if (ownBlob) {
    var normalizeType = function (t) {
      t = String(t);
      for (var i = 0; i < t.length; i++) {
        var c = t.charCodeAt(i);
        if (c < 0x20 || c > 0x7e) return '';
      }
      return t.toLowerCase();
    };
    Blob = class Blob {
      constructor(parts, options) {
        var chunks = [], total = 0;
        if (parts !== undefined) {
          if (!isObject(parts) || typeof parts[Symbol.iterator] !== 'function') {
            throw new TypeError("Failed to construct 'Blob': The provided value cannot be converted to a sequence.");
          }
          for (var p of parts) {
            var b;
            if (BLOB.has(p)) b = BLOB.get(p).bytes;
            else if (p instanceof ArrayBuffer || ArrayBuffer.isView(p)) b = viewBytes(p);
            else b = utf8Encode(String(p));
            chunks.push(b);
            total += b.length;
          }
        }
        var type = options && options.type !== undefined ? normalizeType(options.type) : '';
        BLOB.set(this, { bytes: chunks.length ? concat(chunks, total).slice() : EMPTY, type: type });
        clone.cloneTag(this, 'Blob');
      }
      get size() { return BLOB.get(this).bytes.length; }
      get type() { return BLOB.get(this).type; }
      slice(start, end, contentType) {
        var bytes = BLOB.get(this).bytes, n = bytes.length;
        var s = start === undefined ? 0 : Math.trunc(Number(start)) || 0;
        var e = end === undefined ? n : Math.trunc(Number(end)) || 0;
        s = s < 0 ? Math.max(n + s, 0) : Math.min(s, n);
        e = e < 0 ? Math.max(n + e, 0) : Math.min(e, n);
        var out = new Blob([], { type: contentType === undefined ? '' : contentType });
        BLOB.get(out).bytes = bytes.slice(s, Math.max(s, e));
        return out;
      }
      text() { return Promise.resolve(utf8Decode(BLOB.get(this).bytes)); }
      arrayBuffer() { return Promise.resolve(BLOB.get(this).bytes.slice().buffer); }
      bytes() { return Promise.resolve(BLOB.get(this).bytes.slice()); }
      stream() { return streamOf(BLOB.get(this).bytes.slice()); }
    };
    setLength(Blob, 0);
    setLength(Blob.prototype.slice, 0);
    idl(Blob.prototype);
    tag(Blob, 'Blob');
    define('Blob', Blob);
    // The structured clone of a Blob (or File: as in Node, the clone is a
    // plain Blob) is its bytes and type.
    clone.cloneRegister('Blob', function (b) {
      var st = BLOB.get(b);
      if (!st) throw new g.DOMException('Blob could not be cloned.', 'DataCloneError');
      return { bytes: st.bytes, type: st.type };
    }, function (p) {
      var out = new Blob([], { type: p.type });
      BLOB.get(out).bytes = p.bytes;
      return out;
    });
    var File = class File extends Blob {
      constructor(bits, name, options) {
        if (arguments.length < 2) {
          throw new TypeError("Failed to construct 'File': 2 arguments required.");
        }
        super(bits, options);
        var st = BLOB.get(this);
        st.name = String(name);
        st.lastModified = options && options.lastModified !== undefined
          ? Number(options.lastModified) : Date.now();
      }
      get name() { return BLOB.get(this).name; }
      get lastModified() { return BLOB.get(this).lastModified; }
    };
    setLength(File, 2);
    idl(File.prototype);
    tag(File, 'File');
    define('File', File);
  }
  var FileCtor = g.File;
  function isBlob(v) { return v instanceof Blob; }
  function blobBytes(v) {
    var st = BLOB.get(v);
    return st ? Promise.resolve(st.bytes) : v.arrayBuffer().then(function (b) { return new Uint8Array(b); });
  }

  // ---------------------------------------------------------------------
  // FormData
  // ---------------------------------------------------------------------
  var FORM = new WeakMap();
  var FormData = g.FormData;
  var ownFormData = typeof FormData !== 'function';
  if (ownFormData) {
    var entryValue = function (value, filename, argc) {
      if (isBlob(value)) {
        var name = filename !== undefined ? String(filename)
          : (value instanceof FileCtor ? value.name : 'blob');
        if (!(value instanceof FileCtor) || filename !== undefined) {
          var st = BLOB.get(value);
          var f = new FileCtor([], name, {
            type: value.type,
            lastModified: value instanceof FileCtor ? value.lastModified : undefined
          });
          if (st) BLOB.get(f).bytes = st.bytes;
          return f;
        }
        return value;
      }
      if (argc > 2) throw new TypeError("parameter 2 is not of type 'Blob'.");
      return String(value);
    };
    FormData = class FormData {
      constructor(form) {
        if (form !== undefined) throw new TypeError("FormData: a form element is not supported");
        FORM.set(this, []);
      }
      append(name, value, filename) {
        FORM.get(this).push([String(name), entryValue(value, filename, arguments.length)]);
      }
      delete(name) {
        name = String(name);
        FORM.set(this, FORM.get(this).filter(function (e) { return e[0] !== name; }));
      }
      get(name) {
        name = String(name);
        var l = FORM.get(this);
        for (var i = 0; i < l.length; i++) if (l[i][0] === name) return l[i][1];
        return null;
      }
      getAll(name) {
        name = String(name);
        return FORM.get(this).filter(function (e) { return e[0] === name; })
          .map(function (e) { return e[1]; });
      }
      has(name) { return this.get(name) !== null; }
      set(name, value, filename) {
        name = String(name);
        var v = entryValue(value, filename, arguments.length);
        var l = FORM.get(this), out = [], done = false;
        for (var i = 0; i < l.length; i++) {
          if (l[i][0] !== name) out.push(l[i]);
          else if (!done) { out.push([name, v]); done = true; }
        }
        if (!done) out.push([name, v]);
        FORM.set(this, out);
      }
      forEach(cb, thisArg) {
        var l = FORM.get(this).slice();
        for (var i = 0; i < l.length; i++) cb.call(thisArg, l[i][1], l[i][0], this);
      }
    };
    iterable(FormData, 'FormData', function (fd) {
      var l = FORM.get(fd);
      if (!l) throw new TypeError('Illegal invocation');
      return l.slice();
    });
    setLength(FormData.prototype.append, 2);
    setLength(FormData.prototype.set, 2);
    setLength(FormData.prototype.forEach, 1);
    idl(FormData.prototype);
    tag(FormData, 'FormData');
    define('FormData', FormData);
  }
  function formEntries(fd) {
    var l = FORM.get(fd);
    return l ? l.slice() : Array.from(fd.entries());
  }
  function escapeMultipartName(s) {
    return s.replace(/\r\n|\r|\n/g, '\r\n').replace(/\n/g, '%0A').replace(/\r/g, '%0D')
      .replace(/"/g, '%22');
  }
  function encodeMultipart(fd) {
    var hex = '';
    for (var i = 0; i < 24; i++) hex += Math.floor(Math.random() * 16).toString(16);
    var boundary = '----formdata-kataan-' + hex;
    var parts = [], total = 0;
    function push(b) { parts.push(b); total += b.length; }
    var entries = formEntries(fd);
    for (var j = 0; j < entries.length; j++) {
      var name = escapeMultipartName(entries[j][0]), v = entries[j][1];
      var head = '--' + boundary + '\r\nContent-Disposition: form-data; name="' + name + '"';
      if (typeof v === 'string') {
        push(utf8Encode(head + '\r\n\r\n' + v.replace(/\r\n|\r|\n/g, '\r\n') + '\r\n'));
      } else {
        push(utf8Encode(head + '; filename="' + escapeMultipartName(v.name) + '"\r\nContent-Type: ' +
          (v.type || 'application/octet-stream') + '\r\n\r\n'));
        var st = BLOB.get(v);
        push(st ? st.bytes : EMPTY);
        push(utf8Encode('\r\n'));
      }
    }
    push(utf8Encode('--' + boundary + '--\r\n'));
    return { bytes: concat(parts, total), type: 'multipart/form-data; boundary=' + boundary };
  }
  function indexOfBytes(hay, needle, from) {
    outer: for (var i = from; i <= hay.length - needle.length; i++) {
      for (var k = 0; k < needle.length; k++) if (hay[i + k] !== needle[k]) continue outer;
      return i;
    }
    return -1;
  }
  function parseMultipart(bytes, boundary) {
    var fd = new FormData();
    var delim = utf8Encode('--' + boundary);
    var pos = indexOfBytes(bytes, delim, 0);
    if (pos < 0) throw new TypeError('Failed to parse body as FormData.');
    for (;;) {
      pos += delim.length;
      if (bytes[pos] === 0x2d && bytes[pos + 1] === 0x2d) break;
      if (bytes[pos] === 0x0d) pos += 2;
      var next = indexOfBytes(bytes, delim, pos);
      if (next < 0) throw new TypeError('Failed to parse body as FormData.');
      var part = bytes.subarray(pos, next - 2);
      var sep = indexOfBytes(part, utf8Encode('\r\n\r\n'), 0);
      if (sep < 0) throw new TypeError('Failed to parse body as FormData.');
      var headText = utf8Decode(part.subarray(0, sep));
      var body = part.subarray(sep + 4);
      var name = null, filename = null, ctype = '';
      var lines = headText.split('\r\n');
      for (var i = 0; i < lines.length; i++) {
        var m = /^([^:]+):\s*(.*)$/.exec(lines[i]);
        if (!m) continue;
        var hname = m[1].toLowerCase();
        if (hname === 'content-disposition') {
          var nm = /;\s*name="([^"]*)"/i.exec(m[2]);
          var fm = /;\s*filename="([^"]*)"/i.exec(m[2]);
          if (nm) name = nm[1];
          if (fm) filename = fm[1];
        } else if (hname === 'content-type') {
          ctype = m[2];
        }
      }
      if (name === null) throw new TypeError('Failed to parse body as FormData.');
      if (filename !== null) fd.append(name, new FileCtor([body], filename, { type: ctype }));
      else fd.append(name, utf8Decode(body));
      pos = next;
    }
    return fd;
  }

  // ---------------------------------------------------------------------
  // Headers
  // ---------------------------------------------------------------------
  var HEADERS = new WeakMap();
  var TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  function headerName(n) {
    n = String(n);
    if (!TOKEN.test(n)) throw new TypeError('Headers: invalid header name "' + n + '"');
    return n.toLowerCase();
  }
  function headerValue(v) {
    v = String(v).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
    for (var i = 0; i < v.length; i++) {
      var c = v.charCodeAt(i);
      if (c === 0 || c === 0x0a || c === 0x0d || c > 0xff) {
        throw new TypeError('Headers: invalid header value "' + v + '"');
      }
    }
    return v;
  }
  function headersState(h) {
    var st = HEADERS.get(h);
    if (!st) throw new TypeError('Illegal invocation');
    return st;
  }
  function checkMutable(st) {
    if (st.guard === 'immutable') throw new TypeError('Headers are immutable');
  }
  function fillHeaders(h, init) {
    if (init === undefined || init === null) return;
    if (!isObject(init)) throw new TypeError('Headers: init must be an object');
    if (HEADERS.has(init)) {
      var l = HEADERS.get(init).list;
      for (var i = 0; i < l.length; i++) h.append(l[i][0], l[i][1]);
    } else if (typeof init[Symbol.iterator] === 'function') {
      for (var pair of init) {
        if (!isObject(pair) || typeof pair[Symbol.iterator] !== 'function') {
          throw new TypeError('Headers: each header must be a [name, value] pair');
        }
        var p = Array.from(pair);
        if (p.length !== 2) throw new TypeError('Headers: each header must be a [name, value] pair');
        h.append(p[0], p[1]);
      }
    } else {
      var keys = Reflect.ownKeys(init);
      for (var k = 0; k < keys.length; k++) {
        var key = keys[k];
        var d = Reflect.getOwnPropertyDescriptor(init, key);
        if (d && d.enumerable) {
          if (typeof key === 'symbol') throw new TypeError('Headers: invalid header name');
          h.append(key, init[key]);
        }
      }
    }
  }
  function sortedEntries(st) {
    var names = [];
    for (var i = 0; i < st.list.length; i++) {
      if (names.indexOf(st.list[i][0]) < 0) names.push(st.list[i][0]);
    }
    names.sort(function (a, b) { return a < b ? -1 : a > b ? 1 : 0; });
    var out = [];
    for (var j = 0; j < names.length; j++) {
      var n = names[j];
      if (n === 'set-cookie') {
        for (var k = 0; k < st.list.length; k++) if (st.list[k][0] === n) out.push([n, st.list[k][1]]);
      } else {
        out.push([n, getHeader(st, n)]);
      }
    }
    return out;
  }
  function getHeader(st, n) {
    var vals = [];
    for (var i = 0; i < st.list.length; i++) if (st.list[i][0] === n) vals.push(st.list[i][1]);
    return vals.length ? vals.join(', ') : null;
  }
  class Headers {
    constructor(init) {
      HEADERS.set(this, { list: [], guard: 'none' });
      fillHeaders(this, init);
    }
    append(name, value) {
      var st = headersState(this);
      var n = headerName(name), v = headerValue(value);
      checkMutable(st);
      st.list.push([n, v]);
    }
    delete(name) {
      var st = headersState(this);
      var n = headerName(name);
      checkMutable(st);
      st.list = st.list.filter(function (e) { return e[0] !== n; });
    }
    get(name) { return getHeader(headersState(this), headerName(name)); }
    getSetCookie() {
      return headersState(this).list.filter(function (e) { return e[0] === 'set-cookie'; })
        .map(function (e) { return e[1]; });
    }
    has(name) {
      var n = headerName(name);
      return headersState(this).list.some(function (e) { return e[0] === n; });
    }
    set(name, value) {
      var st = headersState(this);
      var n = headerName(name), v = headerValue(value);
      checkMutable(st);
      var out = [], done = false;
      for (var i = 0; i < st.list.length; i++) {
        if (st.list[i][0] !== n) out.push(st.list[i]);
        else if (!done) { out.push([n, v]); done = true; }
      }
      if (!done) out.push([n, v]);
      st.list = out;
    }
    forEach(cb, thisArg) {
      if (typeof cb !== 'function') throw new TypeError('Headers.forEach: callback is not a function');
      var e = sortedEntries(headersState(this));
      for (var i = 0; i < e.length; i++) cb.call(thisArg, e[i][1], e[i][0], this);
    }
  }
  iterable(Headers, 'Headers', function (h) { return sortedEntries(headersState(h)); });
  setLength(Headers, 0);
  setLength(Headers.prototype.forEach, 1);
  idl(Headers.prototype);
  tag(Headers, 'Headers');
  function makeHeaders(list, guard) {
    var h = new Headers();
    HEADERS.set(h, { list: list, guard: guard });
    return h;
  }

  // ---------------------------------------------------------------------
  // Body mixin
  // ---------------------------------------------------------------------
  var BODY = new WeakMap();
  // state: { bytes: Uint8Array|null, stream: ReadableStream|null, used, nullBody }
  function extractBody(init, keepalive) {
    void keepalive;
    if (typeof init === 'string') {
      return { bytes: utf8Encode(init), stream: null, type: 'text/plain;charset=UTF-8' };
    }
    if (g.URLSearchParams && init instanceof g.URLSearchParams) {
      return {
        bytes: utf8Encode(String(init)), stream: null,
        type: 'application/x-www-form-urlencoded;charset=UTF-8'
      };
    }
    if (isBlob(init)) {
      var st = BLOB.get(init);
      if (st) return { bytes: st.bytes, stream: null, type: init.type || null };
      return { bytes: null, stream: init.stream(), type: init.type || null };
    }
    if (init instanceof ArrayBuffer || ArrayBuffer.isView(init) ||
        (typeof SharedArrayBuffer === 'function' && init instanceof SharedArrayBuffer)) {
      return { bytes: viewBytes(init), stream: null, type: null };
    }
    if (init instanceof FormData) {
      var mp = encodeMultipart(init);
      return { bytes: mp.bytes, stream: null, type: mp.type };
    }
    if (streams.isReadableStream(init)) {
      if (init.locked || streamDisturbed(init)) {
        throw new TypeError('Response body object should not be disturbed or locked');
      }
      return { bytes: null, stream: init, type: null };
    }
    if (isObject(init) && typeof init[Symbol.asyncIterator] === 'function') {
      return { bytes: null, stream: RS.from(init), type: null };
    }
    return { bytes: utf8Encode(String(init)), stream: null, type: 'text/plain;charset=UTF-8' };
  }
  function bodyState(o) {
    var st = BODY.get(o);
    if (!st) throw new TypeError('Illegal invocation');
    return st;
  }
  function isUsed(st) {
    if (st.nullBody) return false;
    return st.stream ? streamDisturbed(st.stream) : st.used;
  }
  function getBody(st) {
    if (st.nullBody) return null;
    if (!st.stream) {
      st.stream = streamOf(st.bytes);
      st.bytes = null;
      if (st.used) streams.setDisturbed(st.stream);
    }
    return st.stream;
  }
  function consumeBytes(o) {
    var st;
    try { st = bodyState(o); } catch (e) { return Promise.reject(e); }
    if (isUsed(st) || (st.stream && st.stream.locked)) {
      return Promise.reject(new TypeError('Body is unusable: Body has already been read'));
    }
    if (st.nullBody) return Promise.resolve(EMPTY);
    if (!st.stream) {
      st.used = true;
      var b = st.bytes;
      st.bytes = EMPTY;
      return Promise.resolve(b.slice());
    }
    return readAll(st.stream).then(function (b) { return b === EMPTY ? new Uint8Array(0) : b; });
  }
  function contentType(o) {
    return HEADERS.get(BODY.get(o).headers) ? getHeader(HEADERS.get(BODY.get(o).headers), 'content-type') : null;
  }
  function mimeEssence(t) {
    return t ? t.split(';')[0].trim().toLowerCase() : '';
  }
  // (A fresh set of functions for each class that mixes it in.)
  function bodyMixin() { return {
    get body() { return getBody(bodyState(this)); },
    get bodyUsed() { return isUsed(bodyState(this)); },
    arrayBuffer: function () {
      return consumeBytes(this).then(function (b) {
        return b.byteOffset === 0 && b.byteLength === b.buffer.byteLength ? b.buffer : b.slice().buffer;
      });
    },
    bytes: function () { return consumeBytes(this); },
    text: function () { return consumeBytes(this).then(utf8Decode); },
    json: function () {
      return consumeBytes(this).then(function (b) { return JSON.parse(utf8Decode(b)); });
    },
    blob: function () {
      var t = contentType(this);
      return consumeBytes(this).then(function (b) {
        return new Blob([b], { type: t || '' });
      });
    },
    formData: function () {
      var t = contentType(this);
      return consumeBytes(this).then(function (b) {
        var essence = mimeEssence(t);
        if (essence === 'application/x-www-form-urlencoded') {
          var fd = new FormData();
          new g.URLSearchParams(utf8Decode(b)).forEach(function (v, k) { fd.append(k, v); });
          return fd;
        }
        if (essence === 'multipart/form-data') {
          var m = /;\s*boundary=("([^"]+)"|[^;]+)/i.exec(t);
          if (!m) throw new TypeError('Failed to parse body as FormData.');
          return parseMultipart(b, m[2] || m[1].trim());
        }
        throw new TypeError('Content-Type was not one of "multipart/form-data" or "application/x-www-form-urlencoded".');
      });
    }
  }; }
  function mixBody(cls) {
    var mixin = bodyMixin();
    var names = Object.getOwnPropertyNames(mixin);
    for (var i = 0; i < names.length; i++) {
      var d = Object.getOwnPropertyDescriptor(mixin, names[i]);
      d.enumerable = true;
      Object.defineProperty(cls.prototype, names[i], d);
    }
  }
  function cloneBody(st) {
    var copy = { bytes: null, stream: null, used: false, nullBody: st.nullBody, headers: null,
      streamed: st.streamed };
    if (st.nullBody) return copy;
    if (isUsed(st) || (st.stream && st.stream.locked)) {
      throw new TypeError('Body has already been consumed.');
    }
    if (st.stream) {
      var branches = st.stream.tee();
      st.stream = branches[0];
      copy.stream = branches[1];
    } else {
      copy.bytes = st.bytes;
    }
    return copy;
  }

  // ---------------------------------------------------------------------
  // Request
  // ---------------------------------------------------------------------
  var REQ = new WeakMap();
  var METHODS = ['DELETE', 'GET', 'HEAD', 'OPTIONS', 'POST', 'PUT'];
  function normalizeMethod(m) {
    m = String(m);
    if (!TOKEN.test(m)) throw new TypeError("'" + m + "' is not a valid HTTP method.");
    var up = m.toUpperCase();
    if (up === 'CONNECT' || up === 'TRACE' || up === 'TRACK') {
      throw new TypeError("'" + m + "' HTTP method is unsupported.");
    }
    return METHODS.indexOf(up) >= 0 ? up : m;
  }
  function followSignal(parent) {
    var ac = new g.AbortController();
    if (parent) {
      if (parent.aborted) ac.abort(parent.reason);
      else parent.addEventListener('abort', function () { ac.abort(parent.reason); });
    }
    return ac.signal;
  }
  // The RequestInit enums, with their values in the order Node lists them.
  var ENUMS = {
    referrerPolicy: ['', 'no-referrer', 'no-referrer-when-downgrade', 'same-origin', 'origin',
      'strict-origin', 'origin-when-cross-origin', 'strict-origin-when-cross-origin', 'unsafe-url'],
    mode: ['navigate', 'same-origin', 'no-cors', 'cors'],
    credentials: ['omit', 'same-origin', 'include'],
    cache: ['default', 'no-store', 'reload', 'no-cache', 'force-cache', 'only-if-cached'],
    redirect: ['follow', 'manual', 'error'],
    // (Node 22's fetch has no 'full': a streamed body is still sent while
    // the response is read, over HTTP/1.1.)
    duplex: ['half']
  };
  // RequestInit's string members, in the order Node converts them — all
  // before the constructor does anything else, so a bad `duplex` is
  // reported even without a body, and before a bad method.
  var INIT_STRINGS = ['method', 'referrer', 'referrerPolicy', 'mode', 'credentials', 'cache',
    'redirect', 'integrity', 'duplex'];
  function convertInit(init) {
    for (var i = 0; i < INIT_STRINGS.length; i++) {
      var k = INIT_STRINGS[i], v = init[k];
      if (v === undefined) continue;
      if (typeof v === 'symbol') {
        throw new TypeError('Request constructor: init.' + k + ' is a symbol, which cannot be converted to a DOMString.');
      }
      var allowed = ENUMS[k];
      if (allowed && allowed.indexOf(String(v)) < 0) {
        throw new TypeError('Request constructor: ' + String(v) + ' is not an accepted type. Expected one of ' +
          allowed.join(', ') + '.');
      }
    }
  }
  function enumOpt(init, key, fallback) {
    var v = init[key];
    return v === undefined ? fallback : String(v);
  }
  class Request {
    constructor(input, init) {
      if (arguments.length < 1) {
        throw new TypeError("Failed to construct 'Request': 1 argument required, but only 0 present.");
      }
      if (init === undefined || init === null) init = {};
      if (!isObject(init)) throw new TypeError('Request: init must be an object');
      convertInit(init);
      var src = REQ.get(input);
      var r = {};
      if (src) {
        r.url = src.url; r.method = src.method; r.redirect = src.redirect;
        r.mode = src.mode; r.credentials = src.credentials; r.cache = src.cache;
        r.integrity = src.integrity; r.keepalive = src.keepalive;
        r.referrer = src.referrer; r.referrerPolicy = src.referrerPolicy;
        r.parentSignal = src.signal;
      } else {
        var parsed;
        try { parsed = new g.URL(String(input)); } catch (e) {
          throw new TypeError('Failed to parse URL from ' + String(input), { cause: e });
        }
        if (parsed.username || parsed.password) {
          throw new TypeError('Request cannot be constructed from a URL that includes credentials: ' + String(input));
        }
        r.url = parsed.href; r.method = 'GET'; r.redirect = 'follow'; r.mode = 'cors';
        r.credentials = 'same-origin'; r.cache = 'default'; r.integrity = '';
        r.keepalive = false; r.referrer = 'about:client'; r.referrerPolicy = '';
        r.parentSignal = null;
      }
      if (init.method !== undefined) r.method = normalizeMethod(init.method);
      r.redirect = enumOpt(init, 'redirect', r.redirect);
      r.mode = enumOpt(init, 'mode', r.mode);
      if (r.mode === 'navigate') throw new TypeError('Request constructor: invalid request mode navigate.');
      r.credentials = enumOpt(init, 'credentials', r.credentials);
      r.cache = enumOpt(init, 'cache', r.cache);
      if (init.integrity !== undefined) r.integrity = String(init.integrity);
      if (init.keepalive !== undefined) r.keepalive = !!init.keepalive;
      if (init.referrer !== undefined) r.referrer = String(init.referrer) === '' ? '' : 'about:client';
      if (init.referrerPolicy !== undefined) r.referrerPolicy = String(init.referrerPolicy);
      if (init.signal !== undefined) {
        if (init.signal !== null && !(init.signal instanceof g.AbortSignal)) {
          throw new TypeError("Request: 'signal' must be an AbortSignal");
        }
        r.parentSignal = init.signal;
      }
      r.signal = followSignal(r.parentSignal);
      delete r.parentSignal;

      var headers = new Headers(init.headers !== undefined ? init.headers
        : (src ? BODY.get(input).headers : undefined));
      var hasBody = init.body !== undefined && init.body !== null;
      var srcBody = src && !BODY.get(input).nullBody;
      if ((hasBody || (srcBody && init.body === undefined)) &&
          (r.method === 'GET' || r.method === 'HEAD')) {
        throw new TypeError('Request with GET/HEAD method cannot have body.');
      }
      var st;
      if (hasBody) {
        var ex = extractBody(init.body, r.keepalive);
        if (ex.stream && init.duplex === undefined) {
          throw new TypeError('RequestInit: duplex option is required when sending a body.');
        }
        enumOpt(init, 'duplex', 'half');
        if (ex.type && !headers.has('content-type')) headers.append('content-type', ex.type);
        st = { bytes: ex.bytes, stream: ex.stream, used: false, nullBody: false, streamed: !!ex.stream };
      } else if (srcBody && init.body === undefined) {
        var sst = BODY.get(input);
        if (isUsed(sst) || (sst.stream && sst.stream.locked)) {
          throw new TypeError('Cannot construct a Request with a Request object that has already been used.');
        }
        // The body moves to the new request (a stream through a proxy that
        // reads the input's); the input's is now used.
        var moved = null;
        if (sst.stream) {
          var from = sst.stream.getReader();
          moved = new RS({
            pull: function (c) {
              return from.read().then(function (x) { if (x.done) c.close(); else c.enqueue(x.value); });
            },
            cancel: function (why) { return from.cancel(why); }
          }, { highWaterMark: 0 });
          streams.setDisturbed(sst.stream);
        }
        st = { bytes: sst.bytes, stream: moved, used: false, nullBody: false, streamed: sst.streamed };
        sst.used = true;
      } else {
        st = { bytes: null, stream: null, used: false, nullBody: true };
      }
      st.headers = headers;
      BODY.set(this, st);
      REQ.set(this, r);
    }
    get method() { return REQ.get(this).method; }
    get url() { return REQ.get(this).url; }
    get headers() { return bodyState(this).headers; }
    get destination() { return ''; }
    get referrer() { return REQ.get(this).referrer; }
    get referrerPolicy() { return REQ.get(this).referrerPolicy; }
    get mode() { return REQ.get(this).mode; }
    get credentials() { return REQ.get(this).credentials; }
    get cache() { return REQ.get(this).cache; }
    get redirect() { return REQ.get(this).redirect; }
    get integrity() { return REQ.get(this).integrity; }
    get keepalive() { return REQ.get(this).keepalive; }
    get isReloadNavigation() { return false; }
    get isHistoryNavigation() { return false; }
    get signal() { return REQ.get(this).signal; }
    get duplex() { return 'half'; }
    clone() {
      var st = bodyState(this);
      var copy = Object.create(Request.prototype);
      var cb = cloneBody(st);
      cb.headers = makeHeaders(HEADERS.get(st.headers).list.slice(), HEADERS.get(st.headers).guard);
      BODY.set(copy, cb);
      var r = Object.assign({}, REQ.get(this));
      r.signal = followSignal(r.signal);
      REQ.set(copy, r);
      return copy;
    }
  }
  mixBody(Request);
  setLength(Request, 1);
  idl(Request.prototype);
  tag(Request, 'Request');

  // ---------------------------------------------------------------------
  // Response
  // ---------------------------------------------------------------------
  var RESP = new WeakMap();
  var NULL_BODY = [101, 103, 204, 205, 304];
  var REDIRECT = [301, 302, 303, 307, 308];
  function initResponse(o, init, ex) {
    if (init === undefined || init === null) init = {};
    if (!isObject(init)) throw new TypeError('Response: init must be an object');
    var status = init.status === undefined ? 200 : Number(init.status);
    if (!(status >= 200 && status <= 599) || Math.trunc(status) !== status) {
      throw new RangeError('init["status"] must be in the range of 200 to 599, inclusive.');
    }
    var statusText = init.statusText === undefined ? '' : String(init.statusText);
    if (/[^\t\x20-\x7e\x80-\xff]/.test(statusText)) {
      throw new TypeError('Invalid statusText');
    }
    var headers = new Headers(init.headers);
    var st;
    if (ex) {
      if (NULL_BODY.indexOf(status) >= 0) {
        throw new TypeError('Response constructor: Invalid response status code ' + status);
      }
      if (ex.type && !headers.has('content-type')) headers.append('content-type', ex.type);
      st = { bytes: ex.bytes, stream: ex.stream, used: false, nullBody: false };
    } else {
      st = { bytes: null, stream: null, used: false, nullBody: true };
    }
    st.headers = headers;
    BODY.set(o, st);
    RESP.set(o, { type: 'default', url: '', redirected: false, status: status, statusText: statusText });
  }
  class Response {
    constructor(body, init) {
      var ex = body === undefined || body === null ? null : extractBody(body);
      initResponse(this, init, ex);
    }
    get type() { return RESP.get(this).type; }
    get url() { return RESP.get(this).url; }
    get redirected() { return RESP.get(this).redirected; }
    get status() { return RESP.get(this).status; }
    get ok() { var s = RESP.get(this).status; return s >= 200 && s <= 299; }
    get statusText() { return RESP.get(this).statusText; }
    get headers() { return bodyState(this).headers; }
    clone() {
      var st = bodyState(this);
      var copy = Object.create(Response.prototype);
      var cb = cloneBody(st);
      cb.headers = makeHeaders(HEADERS.get(st.headers).list.slice(), HEADERS.get(st.headers).guard);
      BODY.set(copy, cb);
      RESP.set(copy, Object.assign({}, RESP.get(this)));
      return copy;
    }
    static error() {
      var r = Object.create(Response.prototype);
      BODY.set(r, { bytes: null, stream: null, used: false, nullBody: true, headers: makeHeaders([], 'immutable') });
      RESP.set(r, { type: 'error', url: '', redirected: false, status: 0, statusText: '' });
      return r;
    }
    static redirect(url, status) {
      var parsed;
      try { parsed = new g.URL(String(url)); } catch (e) {
        throw new TypeError('Failed to parse URL from ' + String(url), { cause: e });
      }
      status = status === undefined ? 302 : Number(status);
      if (REDIRECT.indexOf(status) < 0) throw new RangeError('Invalid status code ' + status);
      var r = Object.create(Response.prototype);
      BODY.set(r, {
        bytes: null, stream: null, used: false, nullBody: true,
        headers: makeHeaders([['location', parsed.href]], 'immutable')
      });
      RESP.set(r, { type: 'default', url: '', redirected: false, status: status, statusText: '' });
      return r;
    }
    static json(data, init) {
      var text = JSON.stringify(data);
      if (text === undefined) throw new TypeError('Value is not JSON serializable');
      var r = Object.create(Response.prototype);
      initResponse(r, init, { bytes: utf8Encode(text), stream: null, type: 'application/json' });
      return r;
    }
  }
  mixBody(Response);
  setLength(Response, 0);
  setLength(Response.json, 1);
  setLength(Response.redirect, 1);
  idl(Response);
  idl(Response.prototype);
  tag(Response, 'Response');

  // ---------------------------------------------------------------------
  // fetch
  // ---------------------------------------------------------------------
  function networkResponse(status, statusText, list, stream, url, redirected) {
    var r = Object.create(Response.prototype);
    var nullBody = stream === null;
    BODY.set(r, {
      bytes: null, stream: stream, used: false, nullBody: nullBody,
      headers: makeHeaders(list, 'immutable')
    });
    RESP.set(r, { type: 'basic', url: url, redirected: redirected, status: status, statusText: statusText });
    return r;
  }
  function stripFragment(u) {
    var i = u.indexOf('#');
    return i < 0 ? u : u.slice(0, i);
  }
  var BODY_HEADERS = ['content-encoding', 'content-language', 'content-location', 'content-type', 'content-length'];
  var CREDENTIAL_HEADERS = ['authorization', 'proxy-authorization', 'cookie', 'host'];

  function fetch(input, init) {
    var request;
    try {
      request = new Request(input, init);
    } catch (e) {
      return Promise.reject(e);
    }
    var r = REQ.get(request);
    var signal = r.signal;
    if (signal.aborted) return Promise.reject(signal.reason);
    var url = new g.URL(r.url);
    var scheme = url.protocol;
    if (scheme === 'data:') {
      var d = dataUrl(r.url);
      if (!d) return Promise.reject(fetchFailed('invalid data: URL'));
      return Promise.resolve(networkResponse(200, 'OK', [['content-type', d[0]]],
        r.method === 'HEAD' ? null : streamOf(d[1]), stripFragment(r.url), false));
    }
    if (scheme === 'file:') return Promise.reject(fetchFailed('not implemented... yet...'));
    if (scheme !== 'http:' && scheme !== 'https:') {
      return Promise.reject(fetchFailed('unknown scheme'));
    }
    var st = BODY.get(request);
    if (!st.nullBody && st.streamed) {
      // A stream body is uploaded chunk by chunk as it is read, never buffered.
      if (isUsed(st) || (st.stream && st.stream.locked)) {
        return Promise.reject(new TypeError('Body is unusable: Body has already been read'));
      }
      var upload;
      try { upload = getBody(st).getReader(); } catch (e) { return Promise.reject(e); }
      return transfer(request, r, null, upload);
    }
    var bodyP = st.nullBody ? Promise.resolve(null) : consumeBytes(request);
    return bodyP.then(function (body) {
      return transfer(request, r, body, null);
    });
  }

  // The body stream of a network response: `pull` is called when the consumer
  // wants more (and returns a promise settled once more data arrived), `cancel`
  // when it gives up. Returns the stream and its controller.
  function responseStream(pull, cancel) {
    var made = streams.byteStream(pull, cancel, 0);
    return { stream: made.stream, controller: made };
  }

  // ---- `undici:*` diagnostics channels -----------------------------------
  //
  // Node's fetch is undici, which publishes each request's life on
  // diagnostics channels; APM tools subscribe to them. This fetch is native,
  // so it publishes the main ones itself, with objects carrying the fields
  // undici documents (not undici's own classes): `undici:request:create`
  // ({ request }, where `request.addHeader(name, value)` still adds to what
  // is sent), `undici:client:sendHeaders` ({ request, headers, socket }: the
  // request head as text, and a stand-in socket without addresses) and
  // `undici:request:bodySent` (both once the response head is in: the
  // native client reports no earlier step, so a request failing before a
  // response publishes neither), `undici:request:headers` ({ request,
  // response: { statusCode, statusText, headers } }, the headers as
  // alternating name / value Buffers), `undici:request:trailers` ({ request,
  // trailers: [] }) and `undici:request:error` ({ request, error }). Each
  // redirect hop is a request of its own, as in undici. Not published: the
  // connection-level `undici:client:beforeConnect` / `connected` /
  // `connectError` (the native client's connections are not visible here).
  // `node:diagnostics_channel` is loaded on the first network fetch.
  var dcState = null;
  function undiciChannels() {
    if (dcState !== null) return dcState;
    dcState = false;
    try {
      var cjs = typeof __kataan_cjs === 'object' ? __kataan_cjs : undefined;
      var dc = cjs && cjs.builtin('diagnostics_channel');
      if (dc && typeof dc.channel === 'function') {
        dcState = {
          create: dc.channel('undici:request:create'),
          sendHeaders: dc.channel('undici:client:sendHeaders'),
          bodySent: dc.channel('undici:request:bodySent'),
          headers: dc.channel('undici:request:headers'),
          trailers: dc.channel('undici:request:trailers'),
          error: dc.channel('undici:request:error')
        };
      }
    } catch (e) {
      dcState = false;
    }
    return dcState;
  }
  // (The headers src/host/fetch.rs sends unless the request has them.)
  var SENT_DEFAULTS = [['accept', '*/*'], ['accept-language', '*'], ['user-agent', 'kataan'],
    ['accept-encoding', 'gzip, deflate, br']];
  var IDEMPOTENT = ['GET', 'HEAD', 'OPTIONS', 'TRACE', 'PUT', 'DELETE'];
  // What `undici:*` subscribers get as `request`.
  function DiagnosticsRequest(method, url, list, body) {
    var flat = [];
    var seen = {};
    for (var i = 0; i < list.length; i++) {
      flat.push(list[i][0], list[i][1]);
      seen[list[i][0]] = true;
    }
    for (var j = 0; j < SENT_DEFAULTS.length; j++) {
      if (!seen[SENT_DEFAULTS[j][0]]) flat.push(SENT_DEFAULTS[j][0], SENT_DEFAULTS[j][1]);
    }
    this.method = method;
    this.origin = url.origin;
    this.path = url.pathname + url.search;
    this.headers = flat;
    this.body = body;
    this.completed = false;
    this.aborted = false;
    this.upgrade = null;
    this.idempotent = IDEMPOTENT.indexOf(method) >= 0;
    this.host = url.host;
    Object.defineProperty(this, 'added', { value: [], writable: true });
  }
  DiagnosticsRequest.prototype.addHeader = function addHeader(key, value) {
    var k = String(key), v = String(value);
    this.headers.push(k, v);
    if (this.added) this.added.push([k.toLowerCase(), v]);
    return this;
  };
  function headBytes(s) {
    return typeof g.Buffer === 'function' ? g.Buffer.from(s, 'latin1') : s;
  }

  function transfer(request, r, body, upload) {
    var signal = r.signal;
    if (signal.aborted) {
      if (upload) upload.cancel(signal.reason).catch(function () {});
      return Promise.reject(signal.reason);
    }
    var headers = HEADERS.get(BODY.get(request).headers).list.map(function (e) { return [e[0], e[1]]; });
    var method = r.method;
    var current = r.url;
    var hops = 0;
    var hop = 0;
    var currentId = 0;
    var finished = false;
    var response = null;
    var controller = null;
    var pullWaiter = null;
    var resolveP, rejectP;
    var promise = new Promise(function (res, rej) { resolveP = res; rejectP = rej; });
    var channels = undiciChannels();
    var hopRequest = null; // the current hop's DiagnosticsRequest, until it ends
    function publishEnd(kind, err) {
      var dr = hopRequest;
      if (dr === null) return;
      hopRequest = null;
      if (kind === 'trailers') {
        dr.completed = true;
        if (channels.trailers.hasSubscribers) channels.trailers.publish({ request: dr, trailers: [] });
      } else if (channels.error.hasSubscribers) {
        if (err === signal.reason) dr.aborted = true;
        var shown = err instanceof TypeError && err.message === 'fetch failed' && err.cause !== undefined ? err.cause : err;
        channels.error.publish({ request: dr, error: shown });
      }
    }

    function wake() {
      if (pullWaiter) { var w = pullWaiter; pullWaiter = null; w(); }
    }
    function dropUpload(reason) {
      if (upload) {
        var u = upload;
        upload = null;
        u.cancel(reason).catch(function () {});
      }
    }
    function finish() {
      finished = true;
      signal.removeEventListener('abort', onAbort);
    }
    function fail(err) {
      if (finished) return;
      if (channels) publishEnd('error', err);
      finish();
      abortTransfer(currentId);
      dropUpload(err);
      if (!response) rejectP(err);
      else if (controller) { try { controller.error(err); } catch (e) { void e; } }
      wake();
    }
    function onAbort() { fail(signal.reason); }
    signal.addEventListener('abort', onAbort);

    function issue() {
      var mine = ++hop;
      var headSeen = false;
      var id = 0;
      var onPull;
      if (upload) {
        var reader = upload;
        // (The upload goes on while the response is read: a failure once
        // the response is out ends its body, as undici's 'terminated'.)
        var uploadFailed = function (e) {
          if (mine !== hop || finished) return;
          fail(new TypeError(response ? 'terminated' : 'fetch failed', { cause: e }));
        };
        onPull = function () {
          if (mine !== hop || finished) return;
          reader.read().then(function (res) {
            if (mine !== hop || finished) return;
            if (res.done) { uploadChunk(id, null); return; }
            var bytes;
            try { bytes = uploadBytes(res.value); } catch (e) { return uploadFailed(e); }
            uploadChunk(id, bytes);
          }, function (e) {
            if (mine !== hop) return;
            upload = null;
            uploadFailed(e);
          });
        };
      }
      var sent = headers;
      var dr = null;
      if (channels) {
        hopRequest = null;
        var target = new g.URL(stripFragment(current));
        dr = new DiagnosticsRequest(method, target, headers, body);
        if (channels.create.hasSubscribers) channels.create.publish({ request: dr });
        // (Headers a subscriber added go out with this hop only.)
        if (dr.added.length) sent = headers.concat(dr.added);
        dr.added = null;
        hopRequest = dr;
      }
      id = currentId = start(method, stripFragment(current), sent, body,
        function onHead(status, statusText, list) {
          if (mine !== hop || finished || headSeen) return;
          headSeen = true;
          if (dr !== null && hopRequest === dr) {
            // (The native client tells only of the response: the request
            // head and body were sent by then.)
            if (channels.sendHeaders.hasSubscribers) {
              var text = dr.method + ' ' + dr.path + ' HTTP/1.1\r\nhost: ' + dr.host + '\r\nconnection: keep-alive\r\n';
              for (var k = 0; k < dr.headers.length; k += 2) text += dr.headers[k] + ': ' + dr.headers[k + 1] + '\r\n';
              channels.sendHeaders.publish({ request: dr, headers: text, socket: { remoteAddress: undefined, remotePort: undefined } });
            }
            if (channels.bodySent.hasSubscribers) channels.bodySent.publish({ request: dr });
            if (channels.headers.hasSubscribers) {
              var raw = [];
              for (var h = 0; h < list.length; h++) raw.push(headBytes(list[h][0]), headBytes(list[h][1]));
              channels.headers.publish({
                request: dr,
                response: { statusCode: status, headers: raw, statusText: statusText }
              });
            }
          }
          var loc = null;
          for (var i = 0; i < list.length; i++) if (list[i][0] === 'location') { loc = list[i][1]; break; }
          if (REDIRECT.indexOf(status) >= 0 && loc !== null && r.redirect !== 'manual') {
            if (r.redirect === 'error') return fail(fetchFailed('unexpected redirect'));
            if (upload && status !== 303) {
              return fail(fetchFailed('cannot follow a redirect with a streamed request body'));
            }
            var next;
            try { next = new g.URL(loc, current); } catch (e) {
              return fail(fetchFailed('invalid redirect location ' + loc));
            }
            if (next.protocol !== 'http:' && next.protocol !== 'https:') {
              return fail(fetchFailed('URL scheme must be a HTTP(S) scheme'));
            }
            if (++hops > 20) return fail(fetchFailed('redirect count exceeded'));
            if (((status === 301 || status === 302) && method === 'POST') ||
                (status === 303 && method !== 'GET' && method !== 'HEAD')) {
              method = 'GET';
              body = null;
              upload = null;
              headers = headers.filter(function (e) { return BODY_HEADERS.indexOf(e[0]) < 0; });
            }
            if (new g.URL(current).origin !== next.origin) {
              headers = headers.filter(function (e) { return CREDENTIAL_HEADERS.indexOf(e[0]) < 0; });
            }
            abortTransfer(currentId);
            if (channels) publishEnd('trailers');
            current = next.href;
            issue();
            return;
          }
          upload = null;
          var hasBody = method !== 'HEAD' && NULL_BODY.indexOf(status) < 0;
          var stream = null;
          if (hasBody) {
            var made = responseStream(function () {
              if (finished) return;
              resumeTransfer(currentId);
              return new Promise(function (res) { pullWaiter = res; });
            }, function () {
              if (!finished) { finish(); abortTransfer(currentId); }
              wake();
            });
            stream = made.stream;
            controller = made.controller;
          }
          response = networkResponse(status, statusText, list, stream, stripFragment(current), hops > 0);
          resolveP(response);
        },
        function onChunk(bytes) {
          if (mine !== hop || finished || !controller) return;
          try { controller.enqueue(bytes); } catch (e) { void e; }
          wake();
        },
        function onDone(err) {
          if (mine !== hop || finished) return;
          if (err !== undefined) return fail(fetchFailed(err));
          if (channels) publishEnd('trailers');
          finish();
          if (!response) rejectP(fetchFailed('no response'));
          else if (controller) { try { controller.close(); } catch (e) { void e; } }
          wake();
        },
        onPull);
    }
    issue();
    return promise;
  }
  Object.defineProperty(fetch, 'length', { value: 1 });

  // ---------------------------------------------------------------------
  // util.inspect: Node's inspectors for these classes. (`inspect` is the
  // function `util.inspect` passes its custom inspectors.)
  // ---------------------------------------------------------------------
  var INSPECT = Symbol.for('nodejs.util.inspect.custom');
  function setInspector(cls, method) {
    if (Object.prototype.hasOwnProperty.call(cls.prototype, INSPECT)) return;
    Object.defineProperty(cls.prototype, INSPECT, { value: method, writable: true, configurable: true });
  }
  // `Name { ...fields }` one level deeper; below depth 0, `[Name]` (what
  // Node's raw formatting prints for its instances there).
  function blobLike(self, name, fields, depth, options, inspect) {
    if (depth < 0 || typeof inspect !== 'function') {
      var shown = '[' + name + ']';
      return options && typeof options.stylize === 'function' ? options.stylize(shown, 'special') : shown;
    }
    var opts = Object.assign({}, options);
    opts.depth = options.depth == null ? null : options.depth - 1;
    return name + ' ' + inspect(fields, opts);
  }
  if (ownBlob) {
    setInspector(Blob, ({
      [INSPECT](depth, options) {
        return blobLike(this, 'Blob', { size: this.size, type: this.type }, depth, options, arguments[2]);
      }
    })[INSPECT]);
    setInspector(FileCtor, ({
      [INSPECT](depth, options) {
        var fields = { size: this.size, type: this.type, name: this.name, lastModified: this.lastModified };
        return blobLike(this, 'File', fields, depth, options, arguments[2]);
      }
    })[INSPECT]);
  }
  // (Formatted as Node's are: the entries as a plain object, options taken
  // as given — `depth` defaulting to the call's.)
  function inspectWith(options, depth, value, inspect) {
    if (options.depth == null) options.depth = depth;
    return inspect(value, options);
  }
  if (ownFormData) {
    setInspector(FormData, ({
      [INSPECT](depth, options) {
        var inspect = arguments[2];
        var byName = Object.create(null);
        FORM.get(this).forEach(function (e) {
          var k = e[0], v = e[1];
          if (!(k in byName)) byName[k] = v;
          else if (Array.isArray(byName[k])) byName[k].push(v);
          else byName[k] = [byName[k], v];
        });
        if (typeof inspect !== 'function') return 'FormData';
        var out = inspectWith(options, depth, byName, inspect);
        // (Without the null prototype's `[Object: null prototype] `.)
        return 'FormData ' + out.slice(out.indexOf(']') + 2);
      }
    })[INSPECT]);
  }
  setInspector(Headers, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      var entries = {};
      this.forEach(function (v, k) { entries[k] = v; });
      if (typeof inspect !== 'function') return 'Headers';
      return 'Headers ' + inspectWith(options, depth, entries, inspect);
    }
  })[INSPECT]);
  setInspector(Request, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      if (options.depth === null) options.depth = 2;
      var fields = {
        method: this.method, url: this.url, headers: this.headers, destination: this.destination,
        referrer: this.referrer, referrerPolicy: this.referrerPolicy, mode: this.mode,
        credentials: this.credentials, cache: this.cache, redirect: this.redirect,
        integrity: this.integrity, keepalive: this.keepalive, isReloadNavigation: this.isReloadNavigation,
        isHistoryNavigation: this.isHistoryNavigation, signal: this.signal
      };
      if (typeof inspect !== 'function') return 'Request';
      return 'Request ' + inspect(fields, options);
    }
  })[INSPECT]);
  setInspector(Response, ({
    [INSPECT](depth, options) {
      var inspect = arguments[2];
      if (options.depth === null) options.depth = 2;
      var fields = {
        status: this.status, statusText: this.statusText, headers: this.headers, body: this.body,
        bodyUsed: this.bodyUsed, ok: this.ok, redirected: this.redirected, type: this.type, url: this.url
      };
      if (typeof inspect !== 'function') return 'Response';
      return 'Response ' + inspect(fields, options);
    }
  })[INSPECT]);

  define('Headers', Headers);
  define('Request', Request);
  define('Response', Response);
  define('fetch', fetch);
  // (Unlike the classes, `fetch` is an enumerable global, as in Node.)
  if (Object.getOwnPropertyDescriptor(g, 'fetch').value === fetch) {
    Object.defineProperty(g, 'fetch', { enumerable: true });
  }
})
