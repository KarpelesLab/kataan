// WHATWG fetch for the kataan host runtime (ROADMAP §4.4): Headers, Request,
// Response, the Body mixin and fetch(), plus the Blob / File / FormData /
// ReadableStream subset bodies need (each defined only when the global is
// absent). Evaluates to a factory taking the host primitives from
// src/host/fetch.rs. Written against the WHATWG Fetch / Streams / File API
// specifications.
(function (start, abortTransfer, resumeTransfer, uploadChunk, dataUrl, utf8Encode, utf8Decode) {
  'use strict';
  var g = globalThis;
  var EMPTY = new Uint8Array(0);

  function define(name, value) {
    Object.defineProperty(g, name, { value: value, writable: true, configurable: true });
  }
  function tag(cls, name) {
    Object.defineProperty(cls.prototype, Symbol.toStringTag, { value: name, configurable: true });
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

  // ---------------------------------------------------------------------
  // ReadableStream (default readers; no byte streams / BYOB, no pipeTo)
  // ---------------------------------------------------------------------
  var RS = typeof g.ReadableStream === 'function' ? g.ReadableStream : null;
  var STREAM = new WeakMap();
  if (!RS) {
    var ReadableStreamDefaultController = function () {
      throw new TypeError('Illegal constructor');
    };
    var makeController = function (s) {
      var c = Object.create(ReadableStreamDefaultController.prototype);
      STREAM.set(c, s);
      return c;
    };
    ReadableStreamDefaultController.prototype = {
      constructor: ReadableStreamDefaultController,
      get desiredSize() {
        var s = STREAM.get(this);
        if (s.state === 'errored') return null;
        if (s.state === 'closed') return 0;
        return s.hwm - s.queue.length;
      },
      enqueue: function (chunk) {
        var s = STREAM.get(this);
        if (s.closeRequested || s.state !== 'readable') {
          throw new TypeError('Invalid state: Controller is already closed');
        }
        if (s.reads.length) s.reads.shift().resolve({ value: chunk, done: false });
        else s.queue.push(chunk);
        pullIfNeeded(s);
      },
      close: function () {
        var s = STREAM.get(this);
        if (s.closeRequested || s.state !== 'readable') {
          throw new TypeError('Invalid state: Controller is already closed');
        }
        s.closeRequested = true;
        if (!s.queue.length) closeStream(s);
      },
      error: function (e) {
        errorStream(STREAM.get(this), e);
      }
    };
    tag(ReadableStreamDefaultController, 'ReadableStreamDefaultController');

    var closeStream = function (s) {
      if (s.state !== 'readable') return;
      s.state = 'closed';
      var reads = s.reads; s.reads = [];
      for (var i = 0; i < reads.length; i++) reads[i].resolve({ value: undefined, done: true });
      if (s.reader) s.reader.closed.resolve(undefined);
    };
    var errorStream = function (s, e) {
      if (s.state !== 'readable') return;
      s.state = 'errored';
      s.error = e;
      s.queue = [];
      var reads = s.reads; s.reads = [];
      for (var i = 0; i < reads.length; i++) reads[i].reject(e);
      if (s.reader) s.reader.closed.reject(e);
    };
    var pullIfNeeded = function (s) {
      if (!s.started || s.state !== 'readable' || s.closeRequested || !s.pull) return;
      if (s.queue.length >= s.hwm && !s.reads.length) return;
      if (s.pulling) { s.pullAgain = true; return; }
      s.pulling = true;
      var r;
      try { r = Promise.resolve(s.pull.call(s.source, s.controller)); } catch (e) { r = Promise.reject(e); }
      r.then(function () {
        s.pulling = false;
        if (s.pullAgain) { s.pullAgain = false; pullIfNeeded(s); }
      }, function (e) { errorStream(s, e); });
    };
    var deferred = function () {
      var d = {};
      d.promise = new Promise(function (res, rej) { d.resolve = res; d.reject = rej; });
      d.promise.catch(function () {});
      return d;
    };
    var cancelStream = function (s, reason) {
      s.disturbed = true;
      if (s.state === 'closed') return Promise.resolve(undefined);
      if (s.state === 'errored') return Promise.reject(s.error);
      s.queue = [];
      closeStream(s);
      var r;
      try {
        r = s.cancel ? Promise.resolve(s.cancel.call(s.source, reason)) : Promise.resolve();
      } catch (e) { r = Promise.reject(e); }
      return r.then(function () { return undefined; });
    };

    var ReadableStreamDefaultReader = function ReadableStreamDefaultReader(stream) {
      var s = stream instanceof RS ? STREAM.get(stream) : undefined;
      if (!s) throw new TypeError('ReadableStreamDefaultReader constructor requires a ReadableStream');
      if (s.reader) throw new TypeError('ReadableStream is locked');
      var closed = deferred();
      var r = { stream: s, closed: closed };
      s.reader = r;
      STREAM.set(this, r);
      if (s.state === 'closed') closed.resolve(undefined);
      if (s.state === 'errored') closed.reject(s.error);
    };
    ReadableStreamDefaultReader.prototype = {
      constructor: ReadableStreamDefaultReader,
      get closed() { return STREAM.get(this).closed.promise; },
      read: function () {
        var r = STREAM.get(this);
        if (!r || !r.stream) return Promise.reject(new TypeError('Reader has no stream'));
        var s = r.stream;
        s.disturbed = true;
        if (s.queue.length) {
          var chunk = s.queue.shift();
          if (s.closeRequested && !s.queue.length) closeStream(s);
          else pullIfNeeded(s);
          return Promise.resolve({ value: chunk, done: false });
        }
        if (s.state === 'closed') return Promise.resolve({ value: undefined, done: true });
        if (s.state === 'errored') return Promise.reject(s.error);
        var d = deferred();
        s.reads.push(d);
        pullIfNeeded(s);
        return d.promise;
      },
      releaseLock: function () {
        var r = STREAM.get(this);
        if (!r || !r.stream) return;
        var s = r.stream;
        var err = new TypeError('Reader was released');
        var reads = s.reads; s.reads = [];
        for (var i = 0; i < reads.length; i++) reads[i].reject(err);
        if (s.state === 'readable') r.closed.reject(err);
        else { r.closed = deferred(); r.closed.reject(err); }
        s.reader = null;
        r.stream = null;
      },
      cancel: function (reason) {
        var r = STREAM.get(this);
        if (!r || !r.stream) return Promise.reject(new TypeError('Reader has no stream'));
        return cancelStream(r.stream, reason);
      }
    };
    tag(ReadableStreamDefaultReader, 'ReadableStreamDefaultReader');

    RS = class ReadableStream {
      constructor(source, strategy) {
        if (source === undefined || source === null) source = {};
        if (source.type !== undefined && String(source.type) === 'bytes') {
          throw new RangeError('ReadableStream: byte streams are not supported');
        }
        var hwm = strategy && strategy.highWaterMark !== undefined ? Number(strategy.highWaterMark) : 1;
        if (hwm !== hwm || hwm < 0) throw new RangeError('Invalid highWaterMark');
        var s = {
          state: 'readable', queue: [], reads: [], reader: null, disturbed: false,
          closeRequested: false, started: false, pulling: false, pullAgain: false,
          hwm: hwm, source: source, pull: source.pull, cancel: source.cancel, error: undefined
        };
        STREAM.set(this, s);
        s.controller = makeController(s);
        var r = source.start ? source.start.call(source, s.controller) : undefined;
        Promise.resolve(r).then(function () {
          s.started = true;
          pullIfNeeded(s);
        }, function (e) { errorStream(s, e); });
      }
      get locked() { return !!STREAM.get(this).reader; }
      cancel(reason) {
        var s = STREAM.get(this);
        if (s.reader) return Promise.reject(new TypeError('ReadableStream is locked'));
        return cancelStream(s, reason);
      }
      getReader(options) {
        if (options && options.mode !== undefined) {
          throw new RangeError('ReadableStream: BYOB readers are not supported');
        }
        return new ReadableStreamDefaultReader(this);
      }
      tee() {
        var reader = this.getReader();
        var c1, c2, canceled1 = false, canceled2 = false, reading = false, reason1, reason2;
        var cancelDone = deferred();
        function pull() {
          if (reading) return Promise.resolve();
          reading = true;
          return reader.read().then(function (r) {
            reading = false;
            if (r.done) {
              if (!canceled1) c1.close();
              if (!canceled2) c2.close();
              return;
            }
            if (!canceled1) c1.enqueue(r.value);
            if (!canceled2) c2.enqueue(r.value);
          }, function (e) { c1.error(e); c2.error(e); });
        }
        function maybeCancel() {
          if (canceled1 && canceled2) {
            reader.cancel([reason1, reason2]).then(cancelDone.resolve, cancelDone.reject);
          }
          return cancelDone.promise;
        }
        var b1 = new RS({
          start: function (c) { c1 = c; }, pull: pull,
          cancel: function (r) { canceled1 = true; reason1 = r; return maybeCancel(); }
        });
        var b2 = new RS({
          start: function (c) { c2 = c; }, pull: pull,
          cancel: function (r) { canceled2 = true; reason2 = r; return maybeCancel(); }
        });
        return [b1, b2];
      }
      async *values(options) {
        var preventCancel = !!(options && options.preventCancel);
        var reader = this.getReader();
        var finished = false;
        try {
          for (;;) {
            var r = await reader.read();
            if (r.done) { finished = true; return; }
            yield r.value;
          }
        } finally {
          if (!finished && !preventCancel) await reader.cancel();
          reader.releaseLock();
        }
      }
      static from(iterable) {
        var it;
        if (iterable != null && typeof iterable[Symbol.asyncIterator] === 'function') {
          it = iterable[Symbol.asyncIterator]();
        } else if (iterable != null && typeof iterable[Symbol.iterator] === 'function') {
          it = iterable[Symbol.iterator]();
        } else {
          throw new TypeError('ReadableStream.from requires an iterable');
        }
        return new RS({
          pull: function (c) {
            return Promise.resolve(it.next()).then(function (r) {
              if (r.done) c.close();
              else return Promise.resolve(r.value).then(function (v) { c.enqueue(v); });
            });
          },
          cancel: function (reason) {
            if (typeof it.return === 'function') return Promise.resolve(it.return(reason));
          }
        }, { highWaterMark: 0 });
      }
    };
    RS.prototype[Symbol.asyncIterator] = RS.prototype.values;
    tag(RS, 'ReadableStream');
    define('ReadableStream', RS);
    define('ReadableStreamDefaultReader', ReadableStreamDefaultReader);
    define('ReadableStreamDefaultController', ReadableStreamDefaultController);
  }
  function streamDisturbed(stream) {
    var s = STREAM.get(stream);
    return s ? s.disturbed : false;
  }
  function streamOf(bytes) {
    return new RS({
      start: function (c) {
        if (bytes.length) c.enqueue(bytes);
        c.close();
      }
    });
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
  if (typeof Blob !== 'function') {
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
    tag(Blob, 'Blob');
    define('Blob', Blob);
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
  if (typeof FormData !== 'function') {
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
      *entries() { var l = FORM.get(this).slice(); for (var i = 0; i < l.length; i++) yield [l[i][0], l[i][1]]; }
      *keys() { var l = FORM.get(this).slice(); for (var i = 0; i < l.length; i++) yield l[i][0]; }
      *values() { var l = FORM.get(this).slice(); for (var i = 0; i < l.length; i++) yield l[i][1]; }
    };
    FormData.prototype[Symbol.iterator] = FormData.prototype.entries;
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
    *entries() { var e = sortedEntries(headersState(this)); for (var i = 0; i < e.length; i++) yield e[i]; }
    *keys() { var e = sortedEntries(headersState(this)); for (var i = 0; i < e.length; i++) yield e[i][0]; }
    *values() { var e = sortedEntries(headersState(this)); for (var i = 0; i < e.length; i++) yield e[i][1]; }
  }
  Headers.prototype[Symbol.iterator] = Headers.prototype.entries;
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
    if (init instanceof RS) {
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
      if (st.used) STREAM.get(st.stream).disturbed = true;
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
  var bodyMixin = {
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
  };
  function mixBody(cls) {
    var names = Object.getOwnPropertyNames(bodyMixin);
    for (var i = 0; i < names.length; i++) {
      var d = Object.getOwnPropertyDescriptor(bodyMixin, names[i]);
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
  var ENUMS = {
    redirect: ['follow', 'error', 'manual'],
    mode: ['navigate', 'same-origin', 'no-cors', 'cors'],
    credentials: ['omit', 'same-origin', 'include'],
    cache: ['default', 'no-store', 'reload', 'no-cache', 'force-cache', 'only-if-cached'],
    duplex: ['half']
  };
  function enumOpt(init, key, fallback) {
    var v = init[key];
    if (v === undefined) return fallback;
    v = String(v);
    if (ENUMS[key].indexOf(v) < 0) {
      throw new TypeError("Request: '" + v + "' is not a valid value for '" + key + "'");
    }
    return v;
  }
  class Request {
    constructor(input, init) {
      if (arguments.length < 1) {
        throw new TypeError("Failed to construct 'Request': 1 argument required, but only 0 present.");
      }
      if (init === undefined || init === null) init = {};
      if (!isObject(init)) throw new TypeError('Request: init must be an object');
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
      if (r.mode === 'navigate') throw new TypeError("Request: mode 'navigate' is not allowed");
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
          STREAM.get(sst.stream).disturbed = true;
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
    var controller;
    var stream = new RS({
      start: function (c) { controller = c; },
      pull: pull,
      cancel: cancel
    }, { highWaterMark: 0 });
    return { stream: stream, controller: controller };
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
        onPull = function () {
          if (mine !== hop || finished) return;
          reader.read().then(function (res) {
            if (mine !== hop || finished) return;
            if (res.done) { uploadChunk(id, null); return; }
            if (!(res.value instanceof Uint8Array)) {
              fail(new TypeError('fetch failed', { cause: new TypeError('Received non-Uint8Array chunk') }));
              return;
            }
            uploadChunk(id, res.value);
          }, function (e) {
            if (mine !== hop) return;
            upload = null;
            fail(new TypeError('fetch failed', { cause: e }));
          });
        };
      }
      id = currentId = start(method, stripFragment(current), headers, body,
        function onHead(status, statusText, list) {
          if (mine !== hop || finished || headSeen) return;
          headSeen = true;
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

  define('Headers', Headers);
  define('Request', Request);
  define('Response', Response);
  define('fetch', fetch);
})
