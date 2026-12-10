// node:stream — Readable / Writable / Duplex / Transform / PassThrough,
// pipeline, finished (ROADMAP §4.5). A standalone, original implementation
// of the classic Node stream contract over EventEmitter.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var Buf = g.Buffer;
var tick = function (fn, a, b) { g.process.nextTick(fn, a, b); };

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function isBytes(c) { return c instanceof Uint8Array; }
function chunkLen(state, c) {
  if (state.objectMode) return 1;
  return c == null ? 0 : c.length;
}
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}

// ------------------------------------------------------------------ Stream
function Stream(opts) {
  EE.call(this, opts);
}
inherit(Stream, EE);
Stream.prototype.pipe = function (dest, opts) { return pipeImpl(this, dest, opts); };

// ---------------------------------------------------------------- Readable
function ReadableState(opts, stream, isDuplex) {
  opts = opts || {};
  this.constructed = true;
  this.objectMode = !!(opts.objectMode || (isDuplex && opts.readableObjectMode));
  var hwm = opts.readableHighWaterMark !== undefined && isDuplex ? opts.readableHighWaterMark : opts.highWaterMark;
  this.highWaterMark = hwm !== undefined ? hwm : this.objectMode ? 16 : 16384;
  this.buffer = [];
  this.length = 0;
  this.flowing = null;
  this.ended = false;
  this.endEmitted = false;
  this.reading = false;
  this.destroyed = false;
  this.closed = false;
  this.errored = null;
  this.encoding = null;
  this.decoder = null;
  this.flowScheduled = false;
  this.readableListening = false;
  this.autoDestroy = opts.autoDestroy !== false;
  this.emitClose = opts.emitClose !== false;
  this.pipes = [];
  this.dataEmitted = false;
  // Set while `_read` runs (and until the first read): a chunk pushed then
  // is buffered and delivered by the flow. Outside it, a chunk pushed into
  // an empty, flowing stream with `data` listeners is emitted at once,
  // inside `push()` — as Node delivers writes through a Transform.
  this.sync = true;
  if (opts.encoding) this.setEncoding(opts.encoding);
}
ReadableState.prototype.setEncoding = function (enc) {
  var e = String(enc).toLowerCase();
  if (e === "utf-8") e = "utf8";
  this.encoding = e;
  this.decoder = new lib.string_decoder.StringDecoder(e);
};

function Readable(opts) {
  if (!(this instanceof Readable)) return new Readable(opts);
  var isDuplex = this instanceof Duplex;
  this._readableState = new ReadableState(opts, this, isDuplex);
  if (opts) {
    if (typeof opts.read === "function") this._read = opts.read;
    if (typeof opts.destroy === "function") this._destroy = opts.destroy;
    if (typeof opts.construct === "function") this._construct = opts.construct;
  }
  Stream.call(this, opts);
  if (opts && opts.signal) attachSignal(this, opts.signal);
  if (!isDuplex && typeof this._construct === "function") startConstruct(this);
}
inherit(Readable, Stream);
var R = Readable.prototype;

R._read = function (n) {
  throw codeError(Error, "The _read() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
};

function addChunk(stream, state, chunk, front) {
  if (state.decoder && !state.objectMode) {
    chunk = typeof chunk === "string" ? chunk : state.decoder.write(chunk);
    if (chunk === "") return;
  }
  if (state.flowing && state.length === 0 && !state.sync && !front &&
      stream.listenerCount("data") > 0) {
    state.dataEmitted = true;
    stream.emit("data", chunk);
  } else {
    state.length += chunkLen(state, chunk);
    if (front) state.buffer.unshift(chunk); else state.buffer.push(chunk);
    if (state.readableListening) emitReadableSoon(stream, state);
  }
  scheduleFlow(stream, state);
}

function readableAddChunk(stream, chunk, encoding, front) {
  var state = stream._readableState;
  if (chunk === null) {
    state.reading = false;
    if (!state.ended) {
      if (state.decoder) {
        var rest = state.decoder.end();
        if (rest) { state.buffer.push(rest); state.length += chunkLen(state, rest); }
      }
      state.ended = true;
      if (state.readableListening) emitReadableSoon(stream, state);
      scheduleFlow(stream, state);
    }
    return false;
  }
  if (!state.objectMode) {
    if (typeof chunk === "string") {
      if (!state.decoder || (encoding && encoding !== state.encoding)) chunk = Buf.from(chunk, encoding || "utf8");
    } else if (!isBytes(chunk)) {
      var err = codeError(TypeError, 'The "chunk" argument must be of type string or an instance of Buffer or Uint8Array. Received ' + (chunk === undefined ? "undefined" : typeof chunk), "ERR_INVALID_ARG_TYPE");
      stream.destroy(err);
      return false;
    } else if (!(chunk instanceof Buf)) {
      chunk = Buf.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    }
  }
  if (state.ended && !front) {
    stream.destroy(codeError(Error, "stream.push() after EOF", "ERR_STREAM_PUSH_AFTER_EOF"));
    return false;
  }
  if (state.destroyed) return false;
  state.reading = false;
  if (state.objectMode || chunkLen(state, chunk) > 0) addChunk(stream, state, chunk, front);
  return state.length < state.highWaterMark;
}

R.push = function (chunk, encoding) { return readableAddChunk(this, chunk, encoding, false); };
R.unshift = function (chunk, encoding) { return readableAddChunk(this, chunk, encoding, true); };

function maybeRead(stream, state) {
  if (state.constructed === false) return;
  if (state.reading || state.ended || state.destroyed || state.length >= state.highWaterMark) return;
  state.reading = true;
  var before = state.length;
  state.sync = true;
  try {
    stream._read(state.highWaterMark);
  } catch (e) {
    stream.destroy(e);
  }
  state.sync = false;
  // A synchronous push that delivered nothing leaves `reading` set until
  // the source pushes; an implementation that pushes synchronously clears
  // it. Keep pulling while a synchronous source makes progress.
  if (!state.reading && state.length > before && state.flowing) scheduleFlow(stream, state);
}

function scheduleFlow(stream, state) {
  if (state.flowScheduled) return;
  state.flowScheduled = true;
  tick(flowStep, stream);
}

function takeChunk(state) {
  var c = state.buffer.shift();
  state.length -= chunkLen(state, c);
  return c;
}

function flowStep(stream) {
  var state = stream._readableState;
  state.flowScheduled = false;
  if (state.destroyed) return;
  while (state.flowing && state.buffer.length > 0 && !state.destroyed) {
    var c = takeChunk(state);
    state.dataEmitted = true;
    stream.emit("data", c);
  }
  if (state.ended && state.buffer.length === 0) {
    if (state.flowing || state.readableListening) endReadable(stream, state);
    return;
  }
  if (state.flowing || state.readableListening) maybeRead(stream, state);
  else if (state.flowing === null && state.length < state.highWaterMark) maybeRead(stream, state);
}

function endReadable(stream, state) {
  if (state.endEmitted || state.errored || state.destroyed) return;
  state.endEmitted = true;
  stream.emit("end");
  var ws = stream._writableState;
  if (ws && !ws.ending && stream.allowHalfOpen === false) stream.end();
  if (state.autoDestroy && (!ws || ws.finished || ws.destroyed)) stream.destroy();
}

var readableEmitScheduled = Symbol("readableScheduled");
function emitReadableSoon(stream, state) {
  if (stream[readableEmitScheduled]) return;
  stream[readableEmitScheduled] = true;
  tick(function () {
    stream[readableEmitScheduled] = false;
    if (state.destroyed) return;
    if (state.length > 0 || state.ended) stream.emit("readable");
    if (state.ended && state.length === 0) endReadable(stream, state);
  });
}

R.read = function (n) {
  var state = this._readableState;
  if (state.buffer.length === 0) {
    if (state.ended) { tick(endReadable, this, state); return null; }
    maybeRead(this, state);
    if (state.buffer.length === 0) return null;
  }
  var out;
  if (state.objectMode) {
    out = takeChunk(state);
  } else if (n === undefined || n >= state.length) {
    if (n !== undefined && n > state.length && !state.ended) { maybeRead(this, state); return null; }
    var parts = state.buffer;
    state.buffer = [];
    state.length = 0;
    out = typeof parts[0] === "string" ? parts.join("") : parts.length === 1 ? parts[0] : Buf.concat(parts);
  } else {
    var first = state.buffer[0];
    if (first.length >= n) {
      out = first.slice(0, n);
      if (first.length === n) state.buffer.shift(); else state.buffer[0] = first.slice(n);
    } else {
      var all = typeof first === "string" ? state.buffer.join("") : Buf.concat(state.buffer);
      out = all.slice(0, n);
      state.buffer = [all.slice(n)];
    }
    state.length -= n;
  }
  if (out !== null && out !== undefined) {
    state.dataEmitted = true;
    this.emit("data", out);
  }
  if (state.ended && state.length === 0) emitReadableSoon(this, state);
  else maybeRead(this, state);
  return out;
};

R.on = function (ev, fn) {
  var r = Stream.prototype.on.call(this, ev, fn);
  var state = this._readableState;
  if (ev === "data") {
    if (state.flowing !== false && !state.readableListening) this.resume();
  } else if (ev === "readable") {
    if (!state.readableListening) {
      state.readableListening = true;
      state.flowing = false;
      if (state.length > 0 || state.ended) emitReadableSoon(this, state);
      else tick(function (s) { maybeRead(s, s._readableState); }, this);
    }
  }
  return r;
};
R.addListener = R.on;
R.removeListener = function (ev, fn) {
  var r = Stream.prototype.removeListener.call(this, ev, fn);
  if (ev === "readable" && this.listenerCount("readable") === 0) {
    this._readableState.readableListening = false;
  }
  return r;
};
R.off = R.removeListener;

R.resume = function () {
  var state = this._readableState;
  if (!state.flowing) {
    state.flowing = !state.readableListening;
    if (state.flowing) this.emit("resume");
  }
  scheduleFlow(this, state);
  return this;
};
R.pause = function () {
  var state = this._readableState;
  if (state.flowing !== false) {
    state.flowing = false;
    this.emit("pause");
  }
  return this;
};
R.isPaused = function () { return this._readableState.flowing === false; };
R.setEncoding = function (enc) {
  var state = this._readableState;
  state.setEncoding(enc);
  var buffered = state.buffer;
  state.buffer = [];
  state.length = 0;
  for (var i = 0; i < buffered.length; i++) {
    var s = typeof buffered[i] === "string" ? buffered[i] : state.decoder.write(buffered[i]);
    if (s) { state.buffer.push(s); state.length += s.length; }
  }
  return this;
};
R.unpipe = function (dest) {
  var state = this._readableState;
  var list = dest ? state.pipes.filter(function (p) { return p.dest === dest; }) : state.pipes.slice();
  for (var i = 0; i < list.length; i++) {
    list[i].cleanup();
    state.pipes.splice(state.pipes.indexOf(list[i]), 1);
    list[i].dest.emit("unpipe", this);
  }
  if (state.pipes.length === 0) this.pause();
  return this;
};
R.pipe = function (dest, opts) { return pipeImpl(this, dest, opts); };
R.wrap = function (old) {
  var self = this;
  old.on("data", function (c) { if (!self.push(c) && old.pause) old.pause(); });
  old.on("end", function () { self.push(null); });
  old.on("error", function (e) { self.destroy(e); });
  this._read = function () { if (old.resume) old.resume(); };
  return this;
};

function pipeImpl(src, dest, opts) {
  var doEnd = !opts || opts.end !== false;
  var ondata = function (chunk) {
    if (dest.write(chunk) === false && typeof src.pause === "function") {
      src.pause();
      dest.once("drain", ondrain);
    }
  };
  var ondrain = function () { if (typeof src.resume === "function") src.resume(); };
  var onend = function () { if (doEnd) dest.end(); };
  var onerror = function (err) {
    cleanup();
    if (dest.listenerCount("error") === 0) dest.emit("error", err);
  };
  var cleanup = function () {
    src.removeListener("data", ondata);
    src.removeListener("end", onend);
    dest.removeListener("drain", ondrain);
    dest.removeListener("error", onerror);
  };
  src.on("data", ondata);
  src.once("end", onend);
  dest.prependListener("error", onerror);
  if (src._readableState) src._readableState.pipes.push({ dest: dest, cleanup: cleanup });
  dest.emit("pipe", src);
  if (typeof src.resume === "function" && src._readableState && !src._readableState.flowing) src.resume();
  return dest;
}

R[Symbol.asyncIterator] = function () {
  var stream = this;
  var queue = [], waiting = null, finished = false, error = null;
  function wake() {
    if (!waiting) return;
    var w = waiting;
    waiting = null;
    if (queue.length) w.resolve({ value: queue.shift(), done: false });
    else if (error) w.reject(error);
    else if (finished) w.resolve({ value: undefined, done: true });
    else waiting = w;
  }
  stream.on("data", function (c) {
    queue.push(c);
    stream.pause();
    wake();
  });
  stream.on("end", function () { finished = true; wake(); });
  stream.on("error", function (e) { error = e; wake(); });
  stream.on("close", function () { finished = true; wake(); });
  return {
    next: function () {
      if (queue.length) return Promise.resolve({ value: queue.shift(), done: false });
      if (error) return Promise.reject(error);
      if (finished) return Promise.resolve({ value: undefined, done: true });
      return new Promise(function (resolve, reject) {
        waiting = { resolve: resolve, reject: reject };
        stream.resume();
      });
    },
    return: function () {
      finished = true;
      stream.destroy();
      return Promise.resolve({ value: undefined, done: true });
    },
    [Symbol.asyncIterator]: function () { return this; }
  };
};
R.toArray = function () {
  var out = [], it = this[Symbol.asyncIterator]();
  return new Promise(function (resolve, reject) {
    function step() {
      it.next().then(function (r) {
        if (r.done) resolve(out); else { out.push(r.value); step(); }
      }, reject);
    }
    step();
  });
};

function defineGetters(proto, map) {
  Object.keys(map).forEach(function (k) {
    Object.defineProperty(proto, k, { configurable: true, enumerable: false, get: map[k] });
  });
}
defineGetters(R, {
  readable: function () {
    var s = this._readableState;
    return !!s && !s.destroyed && !s.errored && !s.endEmitted;
  },
  readableEnded: function () { return this._readableState.endEmitted; },
  readableFlowing: function () { return this._readableState.flowing; },
  readableLength: function () { return this._readableState.length; },
  readableObjectMode: function () { return this._readableState.objectMode; },
  readableHighWaterMark: function () { return this._readableState.highWaterMark; },
  readableEncoding: function () { return this._readableState.encoding; },
  destroyed: function () {
    var s = this._readableState || this._writableState;
    return !!s && s.destroyed;
  },
  closed: function () {
    var s = this._readableState || this._writableState;
    return !!s && s.closed;
  },
  errored: function () {
    var s = this._readableState || this._writableState;
    return s ? s.errored : null;
  }
});

// Readable.from(iterable | asyncIterable | string | Buffer[, opts]).
Readable.from = function (iterable, opts) {
  if (typeof iterable === "string" || isBytes(iterable)) {
    var once = iterable;
    var r1 = new Readable(Object.assign({ objectMode: true }, opts, {
      read: function () { this.push(once); this.push(null); }
    }));
    return r1;
  }
  var it;
  if (iterable && typeof iterable[Symbol.asyncIterator] === "function") it = iterable[Symbol.asyncIterator]();
  else if (iterable && typeof iterable[Symbol.iterator] === "function") it = iterable[Symbol.iterator]();
  else throw codeError(TypeError, 'The "iterable" argument must be an instance of Iterable. Received ' + typeof iterable, "ERR_INVALID_ARG_TYPE");
  var busy = false;
  var readable = new Readable(Object.assign({ objectMode: true, highWaterMark: 1 }, opts, {
    read: function () {
      if (busy) return;
      busy = true;
      pull();
    },
    destroy: function (err, cb) {
      if (typeof it.return === "function") {
        try {
          var r = it.return();
          if (r && typeof r.then === "function") r.then(function () { cb(err); }, function (e) { cb(err || e); });
          else cb(err);
        } catch (e) { cb(err || e); }
      } else {
        cb(err);
      }
    }
  }));
  function pull() {
    var step;
    try { step = it.next(); } catch (e) { busy = false; readable.destroy(e); return; }
    Promise.resolve(step).then(function (res) {
      if (res.done) { busy = false; readable.push(null); return; }
      Promise.resolve(res.value).then(function (v) {
        if (v === null) {
          busy = false;
          readable.destroy(codeError(TypeError, "May not write null values to stream", "ERR_STREAM_NULL_VALUES"));
          return;
        }
        if (readable.push(v)) pull(); else busy = false;
      }, function (e) { busy = false; readable.destroy(e); });
    }, function (e) { busy = false; readable.destroy(e); });
  }
  return readable;
};

// ---------------------------------------------------------------- Writable
// One write is in flight at a time. Writes made meanwhile, or while the
// stream is corked, wait in `queue` as `{ chunk, encoding, callback }`; when
// the write in flight completes (before its own callback runs) they go out
// together through `_writev` if the stream has one — the array carrying
// `allBuffers` — or else one by one through `_write`. 'drain' is emitted
// before the callbacks of the write that emptied the buffer. Callbacks of
// writes completed synchronously run on the next tick, consecutive ones
// sharing a callback function in a single tick. That is Node's observable
// order (fixture `core/stream_writev.js`).
function nop() {}

function WritableState(opts, stream, isDuplex) {
  opts = opts || {};
  this.objectMode = !!(opts.objectMode || (isDuplex && opts.writableObjectMode));
  var hwm = opts.writableHighWaterMark !== undefined && isDuplex ? opts.writableHighWaterMark : opts.highWaterMark;
  this.highWaterMark = hwm !== undefined ? hwm : this.objectMode ? 16 : 16384;
  this.decodeStrings = opts.decodeStrings !== false;
  this.constructed = true;
  this.defaultEncoding = opts.defaultEncoding || "utf8";
  // Buffered writes, and whether all of them are Buffers / have no callback.
  this.queue = [];
  this.allBuffers = true;
  this.allNoop = true;
  this.length = 0;
  // The write in flight: its callback and length.
  this.writing = false;
  this.writecb = null;
  this.writelen = 0;
  // Whether `_write` / `_writev` / `_final` is still on the stack.
  this.sync = true;
  this.bufferProcessing = false;
  // The pending next-tick batch of callbacks of synchronous writes.
  this.afterWriteTick = null;
  this.corked = 0;
  this.ending = false;
  this.ended = false;
  this.finished = false;
  this.finalCalled = false;
  this.prefinished = false;
  this.needDrain = false;
  this.destroyed = false;
  this.closed = false;
  this.errored = null;
  this.autoDestroy = opts.autoDestroy !== false;
  this.emitClose = opts.emitClose !== false;
  this.pendingcb = 0;
  // `end(cb)` callbacks: run with `null` just before 'finish', or with the
  // error when the stream fails first.
  this.onFinished = [];
  this.onwrite = function (err) { onwrite(stream, err); };
}

function Writable(opts) {
  var isDuplex = this instanceof Duplex;
  if (!isDuplex && !(this instanceof Writable)) return new Writable(opts);
  this._writableState = new WritableState(opts, this, isDuplex);
  if (opts) {
    if (typeof opts.write === "function") this._write = opts.write;
    if (typeof opts.writev === "function") this._writev = opts.writev;
    if (typeof opts.final === "function") this._final = opts.final;
    if (typeof opts.destroy === "function") this._destroy = opts.destroy;
    if (typeof opts.construct === "function") this._construct = opts.construct;
  }
  if (!isDuplex) {
    Stream.call(this, opts);
    if (opts && opts.signal) attachSignal(this, opts.signal);
    if (typeof this._construct === "function") startConstruct(this);
  }
}
inherit(Writable, Stream);
var W = Writable.prototype;

W._write = function (chunk, enc, cb) {
  if (typeof this._writev === "function") this._writev([{ chunk: chunk, encoding: enc }], cb);
  else throw codeError(Error, "The _write() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
};
W._writev = null;

function destroyedError(what) {
  return codeError(Error, "Cannot call " + what + " after a stream was destroyed", "ERR_STREAM_DESTROYED");
}
function writeError(stream, err, cb) {
  tick(function () {
    if (typeof cb === "function") cb(err);
  });
  stream.destroy(err);
}
// Fails the stream with `err` (destroying it unless `autoDestroy` is off).
function errorOrDestroy(stream, err, sync) {
  var rs = stream._readableState, ws = stream._writableState;
  if ((ws && ws.destroyed) || (rs && rs.destroyed)) return;
  if ((ws && ws.autoDestroy) || (rs && rs.autoDestroy)) { stream.destroy(err); return; }
  if (!err) return;
  if (ws && !ws.errored) ws.errored = err;
  if (rs && !rs.errored) rs.errored = err;
  if (sync) tick(emitError, stream, err);
  else emitError(stream, err);
}

W.write = function (chunk, encoding, cb) {
  var state = this._writableState;
  if (typeof encoding === "function") { cb = encoding; encoding = null; }
  if (!state.objectMode) {
    if (!encoding) encoding = state.defaultEncoding;
    else if (encoding !== "buffer" && !Buf.isEncoding(encoding)) {
      throw codeError(TypeError, "Unknown encoding: " + encoding, "ERR_UNKNOWN_ENCODING");
    }
  }
  if (typeof cb !== "function") cb = nop;
  if (chunk === null) {
    var nerr = codeError(TypeError, "May not write null values to stream", "ERR_STREAM_NULL_VALUES");
    writeError(this, nerr, cb);
    return false;
  }
  if (!state.objectMode) {
    if (typeof chunk === "string") {
      if (state.decodeStrings) { chunk = Buf.from(chunk, encoding); encoding = "buffer"; }
    } else if (isBytes(chunk)) {
      if (!(chunk instanceof Buf)) chunk = Buf.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
      encoding = "buffer";
    } else {
      var terr = codeError(TypeError, 'The "chunk" argument must be of type string or an instance of Buffer or Uint8Array. Received ' + typeof chunk, "ERR_INVALID_ARG_TYPE");
      writeError(this, terr, cb);
      return false;
    }
  }
  if (state.ending) {
    writeError(this, codeError(Error, "write after end", "ERR_STREAM_WRITE_AFTER_END"), cb);
    return false;
  }
  if (state.destroyed) {
    writeError(this, destroyedError("write"), cb);
    return false;
  }
  var len = state.objectMode ? 1 : chunk.length;
  state.length += len;
  state.pendingcb++;
  if (state.writing || state.corked || state.errored || state.constructed === false) {
    state.queue.push({ chunk: chunk, encoding: encoding, callback: cb });
    if (state.allBuffers && encoding !== "buffer") state.allBuffers = false;
    if (state.allNoop && cb !== nop) state.allNoop = false;
  } else {
    doWrite(this, state, false, len, chunk, encoding, cb);
  }
  // (Measured after the write: one completed synchronously is not counted.)
  var ret = state.length < state.highWaterMark;
  if (!ret) state.needDrain = true;
  return ret && !state.errored && !state.destroyed;
};

function doWrite(stream, state, writev, len, chunk, encoding, cb) {
  state.writelen = len;
  state.writecb = cb;
  state.writing = true;
  state.sync = true;
  try {
    if (state.destroyed) state.onwrite(destroyedError("write"));
    else if (writev) stream._writev(chunk, state.onwrite);
    else stream._write(chunk, encoding, state.onwrite);
  } catch (e) {
    if (state.writecb === cb) state.onwrite(e);
    else throw e;
  }
  state.sync = false;
}

function onwrite(stream, err) {
  var state = stream._writableState;
  var cb = state.writecb;
  if (typeof cb !== "function") {
    errorOrDestroy(stream, codeError(Error, "Callback called multiple times", "ERR_MULTIPLE_CALLBACK"));
    return;
  }
  var sync = state.sync;
  state.writing = false;
  state.writecb = null;
  state.length -= state.writelen;
  state.writelen = 0;
  if (err) {
    if (!state.errored) state.errored = err;
    var rs = stream._readableState;
    if (rs && !rs.errored) rs.errored = err;
    if (sync) g.process.nextTick(onwriteError, stream, state, err, cb);
    else onwriteError(stream, state, err, cb);
    return;
  }
  if (state.queue.length) clearBuffer(stream, state);
  if (sync) {
    var batch = state.afterWriteTick;
    if (batch !== null && batch.cb === cb) batch.count++;
    else {
      state.afterWriteTick = { count: 1, cb: cb };
      tick(afterWriteTick, stream, state.afterWriteTick);
    }
  } else {
    afterWrite(stream, state, 1, cb);
  }
}

function onwriteError(stream, state, err, cb) {
  state.pendingcb--;
  cb(err);
  errorBuffer(state);
  errorOrDestroy(stream, err);
}

function afterWriteTick(stream, batch) {
  var state = stream._writableState;
  if (state.afterWriteTick === batch) state.afterWriteTick = null;
  afterWrite(stream, state, batch.count, batch.cb);
}

function afterWrite(stream, state, count, cb) {
  if (state.needDrain && state.length === 0 && !state.ending && !state.destroyed) {
    state.needDrain = false;
    stream.emit("drain");
  }
  while (count-- > 0) {
    state.pendingcb--;
    cb(null);
  }
  if (state.destroyed) errorBuffer(state);
  finishMaybe(stream, state, false);
}

function resetBuffer(state) {
  state.queue = [];
  state.allBuffers = true;
  state.allNoop = true;
}

// Fails the buffered writes and `end()` callbacks of a destroyed or
// errored stream (once nothing is in flight).
function errorBuffer(state) {
  if (state.writing) return;
  var q = state.queue;
  var fins = state.onFinished.splice(0);
  resetBuffer(state);
  for (var i = 0; i < q.length; i++) {
    state.length -= state.objectMode ? 1 : q[i].chunk.length;
    q[i].callback(state.errored || destroyedError("write"));
  }
  for (var j = 0; j < fins.length; j++) fins[j](state.errored || destroyedError("end"));
}

// Hands the buffered writes over: all at once to `_writev`, else one by
// one to `_write` for as long as each completes synchronously.
function clearBuffer(stream, state) {
  if (state.corked || state.destroyed || state.bufferProcessing || state.constructed === false) return;
  var q = state.queue;
  if (!q.length) return;
  state.bufferProcessing = true;
  if (q.length > 1 && stream._writev) {
    state.pendingcb -= q.length - 1;
    var cb = state.allNoop ? nop : function (err) {
      for (var n = 0; n < q.length; n++) q[n].callback(err);
    };
    q.allBuffers = state.allBuffers;
    resetBuffer(state);
    doWrite(stream, state, true, state.length, q, "", cb);
  } else {
    var i = 0;
    do {
      var e = q[i++];
      doWrite(stream, state, false, state.objectMode ? 1 : e.chunk.length, e.chunk, e.encoding, e.callback);
    } while (i < q.length && !state.writing);
    // (Writes queued meanwhile were appended to the same array.)
    if (state.queue === q) {
      if (i === q.length) resetBuffer(state);
      else q.splice(0, i);
    }
  }
  state.bufferProcessing = false;
}

function needFinish(state) {
  return state.ending && state.constructed !== false && !state.destroyed && state.length === 0 && !state.errored &&
    state.queue.length === 0 && !state.finished && !state.writing && !state.errorEmitted;
}

function finishMaybe(stream, state, sync) {
  if (!needFinish(state)) return;
  prefinish(stream, state);
  if (state.pendingcb !== 0) return;
  if (sync) {
    state.pendingcb++;
    tick(function () {
      if (needFinish(state)) finish(stream, state);
      else state.pendingcb--;
    });
  } else if (needFinish(state)) {
    state.pendingcb++;
    finish(stream, state);
  }
}

function prefinish(stream, state) {
  if (state.prefinished || state.finalCalled) return;
  if (typeof stream._final === "function" && !state.destroyed) {
    state.finalCalled = true;
    callFinal(stream, state);
  } else {
    state.prefinished = true;
    stream.emit("prefinish");
  }
}

function callFinal(stream, state) {
  var called = false;
  var onFinal = function (err) {
    if (called) {
      errorOrDestroy(stream, err || codeError(Error, "Callback called multiple times", "ERR_MULTIPLE_CALLBACK"));
      return;
    }
    called = true;
    state.pendingcb--;
    if (err) {
      var fins = state.onFinished.splice(0);
      for (var i = 0; i < fins.length; i++) fins[i](err);
      errorOrDestroy(stream, err, state.sync);
    } else if (needFinish(state)) {
      state.prefinished = true;
      stream.emit("prefinish");
      state.pendingcb++;
      tick(finish, stream, state);
    }
  };
  state.sync = true;
  state.pendingcb++;
  try {
    stream._final(onFinal);
  } catch (e) {
    onFinal(e);
  }
  state.sync = false;
}

function finish(stream, state) {
  state.pendingcb--;
  if (state.finished || state.destroyed || state.errored) return;
  state.finished = true;
  var cbs = state.onFinished.splice(0);
  for (var i = 0; i < cbs.length; i++) cbs[i](null);
  stream.emit("finish");
  if (state.autoDestroy) {
    var rs = stream._readableState;
    if (!rs || rs.endEmitted || rs.destroyed || stream.readable === false) stream.destroy();
  }
}

W.end = function (chunk, encoding, cb) {
  var state = this._writableState;
  if (typeof chunk === "function") { cb = chunk; chunk = null; encoding = null; }
  else if (typeof encoding === "function") { cb = encoding; encoding = null; }
  if (chunk !== null && chunk !== undefined) this.write(chunk, encoding);
  // (end() uncorks fully.)
  if (state.corked) { state.corked = 1; this.uncork(); }
  var err = null;
  if (!state.errored && !state.ending) {
    state.ending = true;
    finishMaybe(this, state, true);
    state.ended = true;
  } else if (state.finished) {
    err = codeError(Error, "Cannot call end after a stream was finished", "ERR_STREAM_ALREADY_FINISHED");
  } else if (state.destroyed) {
    err = destroyedError("end");
  }
  if (typeof cb === "function") {
    if (err || state.finished) tick(cb, err);
    else state.onFinished.push(cb);
  }
  return this;
};
W.cork = function () { this._writableState.corked++; };
W.uncork = function () {
  var state = this._writableState;
  if (state.corked) {
    state.corked--;
    if (!state.writing) clearBuffer(this, state);
  }
};
W.setDefaultEncoding = function (enc) {
  if (typeof enc === "string") enc = enc.toLowerCase();
  if (!Buf.isEncoding(enc)) throw codeError(TypeError, "Unknown encoding: " + enc, "ERR_UNKNOWN_ENCODING");
  this._writableState.defaultEncoding = enc;
  return this;
};
defineGetters(W, {
  writable: function () {
    var s = this._writableState;
    return !!s && !s.destroyed && !s.errored && !s.ending;
  },
  writableEnded: function () { return this._writableState.ending; },
  writableFinished: function () { return this._writableState.finished; },
  writableLength: function () { return this._writableState.length; },
  writableObjectMode: function () { return this._writableState.objectMode; },
  writableHighWaterMark: function () { return this._writableState.highWaterMark; },
  writableCorked: function () { return this._writableState.corked; },
  writableBuffer: function () { return this._writableState.queue.slice(); },
  writableNeedDrain: function () { return this._writableState.needDrain; },
  destroyed: function () {
    var s = this._writableState || this._readableState;
    return !!s && s.destroyed;
  },
  closed: function () {
    var s = this._writableState || this._readableState;
    return !!s && s.closed;
  },
  errored: function () {
    var s = this._writableState || this._readableState;
    return s ? s.errored : null;
  }
});

// ----------------------------------------------------------------- destroy
function destroyImpl(err, cb) {
  var rs = this._readableState, ws = this._writableState;
  var s = rs || ws;
  if (s.destroyed) {
    if (typeof cb === "function") tick(cb, err);
    return this;
  }
  if (err && typeof err === "object") {
    if (rs && !rs.errored) rs.errored = err;
    if (ws && !ws.errored) ws.errored = err;
  }
  if (rs) rs.destroyed = true;
  if (ws) ws.destroyed = true;
  var self = this;
  var finished = false;
  var after = function (e) {
    if (finished) return;
    finished = true;
    if (e && typeof cb !== "function") tick(emitError, self, e);
    if (rs) rs.closed = true;
    if (ws) ws.closed = true;
    if (typeof cb === "function") cb(e);
    if ((rs || ws).emitClose) tick(emitClose, self);
  };
  var call = function () {
    try {
      self._destroy(err || null, after);
    } catch (e) {
      after(e);
    }
  };
  // A stream still constructing is torn down once `_construct` is done.
  if (s.constructed === false) s.afterConstruct = call;
  else call();
  return this;
}

// `_construct(cb)` runs on the next tick; reads, writes, `_final` and
// `_destroy` wait for its callback.
function startConstruct(stream) {
  var rs = stream._readableState, ws = stream._writableState;
  if (rs) rs.constructed = false;
  if (ws) ws.constructed = false;
  tick(function () {
    var called = false;
    var done = function (err) {
      if (called) {
        errorOrDestroy(stream, err || codeError(Error, "Callback called multiple times", "ERR_MULTIPLE_CALLBACK"));
        return;
      }
      called = true;
      if (rs) rs.constructed = true;
      if (ws) ws.constructed = true;
      var s = rs || ws;
      var pending = s.afterConstruct;
      if (pending) {
        s.afterConstruct = null;
        if (err && typeof err === "object") {
          if (rs && !rs.errored) rs.errored = err;
          if (ws && !ws.errored) ws.errored = err;
        }
        pending();
        return;
      }
      if (err) { errorOrDestroy(stream, err, true); return; }
      if (rs) scheduleFlow(stream, rs);
      if (ws) {
        clearBuffer(stream, ws);
        finishMaybe(stream, ws, true);
      }
    };
    try {
      stream._construct(done);
    } catch (e) {
      done(e);
    }
  });
}
function emitError(stream, err) {
  var rs = stream._readableState, ws = stream._writableState;
  if ((rs && rs.errorEmitted) || (ws && ws.errorEmitted)) return;
  if (rs) rs.errorEmitted = true;
  if (ws) ws.errorEmitted = true;
  stream.emit("error", err);
}
function emitClose(stream) { stream.emit("close"); }
var defaultDestroy = function (err, cb) { cb(err); };
// (A writable side's buffered writes and `end()` callbacks fail on the next
// tick — once no write is in flight — with the stream's error, or
// ERR_STREAM_DESTROYED.)
function destroyStream(err, cb) {
  var ws = this._writableState;
  if (ws && !ws.destroyed && (ws.queue.length || ws.onFinished.length)) tick(errorBuffer, ws);
  return destroyImpl.call(this, err, cb);
}
R.destroy = destroyStream;
W.destroy = destroyStream;
R._destroy = defaultDestroy;
W._destroy = defaultDestroy;
R._undestroy = W._undestroy = function () {};

function attachSignal(stream, signal) {
  var onAbort = function () {
    var e = new Error("The operation was aborted");
    e.name = "AbortError";
    e.code = "ABORT_ERR";
    stream.destroy(e);
  };
  if (signal.aborted) tick(onAbort);
  else signal.addEventListener("abort", onAbort, { once: true });
}

// ------------------------------------------------------------------ Duplex
function Duplex(opts) {
  if (!(this instanceof Duplex)) return new Duplex(opts);
  Readable.call(this, opts);
  Writable.call(this, opts);
  this.allowHalfOpen = !opts || opts.allowHalfOpen !== false;
  if (typeof this._construct === "function") startConstruct(this);
  if (opts && opts.readable === false) { this._readableState.ended = true; this._readableState.endEmitted = true; }
  if (opts && opts.writable === false) { this._writableState.ending = true; this._writableState.finished = true; }
}
inherit(Duplex, Readable);
["write", "end", "cork", "uncork", "setDefaultEncoding", "_write", "_writev"].forEach(function (k) {
  Duplex.prototype[k] = W[k];
});
Object.getOwnPropertyNames(W).forEach(function (k) {
  var d = Object.getOwnPropertyDescriptor(W, k);
  if (d.get && !Object.getOwnPropertyDescriptor(Duplex.prototype, k) && ["destroyed", "closed", "errored"].indexOf(k) < 0) {
    Object.defineProperty(Duplex.prototype, k, d);
  }
});
// `duplex instanceof Writable` holds, as in Node.
Object.defineProperty(Writable, Symbol.hasInstance, {
  value: function (obj) {
    if (Function.prototype[Symbol.hasInstance].call(this, obj)) return true;
    if (this !== Writable) return false;
    return !!(obj && obj._writableState && obj instanceof Duplex);
  }
});

// --------------------------------------------------------------- Transform
function Transform(opts) {
  if (!(this instanceof Transform)) return new Transform(opts);
  Duplex.call(this, opts);
  this._readableState.sync = false;
  if (opts) {
    if (typeof opts.transform === "function") this._transform = opts.transform;
    if (typeof opts.flush === "function") this._flush = opts.flush;
  }
}
inherit(Transform, Duplex);
Transform.prototype._transform = function () {
  throw codeError(Error, "The _transform() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
};
// Backpressure from the readable side: while the transformed output has
// filled the readable buffer, the write's callback waits for the consumer to
// read (`_read`), so the writable side buffers and `write()` returns false.
Transform.prototype._write = function (chunk, encoding, cb) {
  var self = this, rs = this._readableState;
  this._transform(chunk, encoding, function (err, data) {
    if (err) { cb(err); return; }
    if (data !== undefined && data !== null) self.push(data);
    if (rs.ended || rs.length < rs.highWaterMark) cb();
    else self._kPendingWrite = cb;
  });
};
Transform.prototype._read = function () {
  var cb = this._kPendingWrite;
  if (cb) {
    this._kPendingWrite = null;
    cb();
  }
};
Transform.prototype._final = function (cb) {
  var self = this;
  var done = function (err, data) {
    if (err) { cb(err); return; }
    if (data !== undefined && data !== null) self.push(data);
    self.push(null);
    cb();
  };
  if (typeof this._flush === "function") this._flush(done);
  else done();
};

function PassThrough(opts) {
  if (!(this instanceof PassThrough)) return new PassThrough(opts);
  Transform.call(this, opts);
}
inherit(PassThrough, Transform);
PassThrough.prototype._transform = function (chunk, enc, cb) { cb(null, chunk); };

// ---------------------------------------------------------------- finished
function finished(stream, opts, cb) {
  if (typeof opts === "function") { cb = opts; opts = {}; }
  opts = opts || {};
  var called = false;
  var rs = stream._readableState, ws = stream._writableState;
  var wantRead = opts.readable !== false && !!rs;
  var wantWrite = opts.writable !== false && !!ws;
  var done = function (err) {
    if (called) return;
    called = true;
    cleanup();
    cb.call(stream, err);
  };
  var onEnd = function () { wantRead = false; if (!wantWrite || (ws && ws.finished)) done(); };
  var onFinish = function () { wantWrite = false; if (!wantRead || (rs && rs.endEmitted)) done(); };
  var onError = function (err) { done(err); };
  var onClose = function () {
    if ((wantRead && rs && !rs.endEmitted) || (wantWrite && ws && !ws.finished)) {
      done(codeError(Error, "Premature close", "ERR_STREAM_PREMATURE_CLOSE"));
    } else {
      done();
    }
  };
  function cleanup() {
    stream.removeListener("end", onEnd);
    stream.removeListener("finish", onFinish);
    stream.removeListener("error", onError);
    stream.removeListener("close", onClose);
  }
  stream.on("end", onEnd);
  stream.on("finish", onFinish);
  if (opts.error !== false) stream.on("error", onError);
  stream.on("close", onClose);
  var s = rs || ws;
  if (s && s.errored) tick(done, s.errored);
  else if (s && s.closed) tick(onClose);
  else if ((!wantRead || (rs && rs.endEmitted)) && (!wantWrite || (ws && ws.finished))) tick(done);
  return cleanup;
}

// ---------------------------------------------------------------- pipeline
function isStream(x) { return x && typeof x.on === "function" && (x._readableState || x._writableState || typeof x.pipe === "function"); }
function isIterable(x) {
  return x && (typeof x[Symbol.asyncIterator] === "function" || (typeof x[Symbol.iterator] === "function" && typeof x !== "string"));
}

function pipeline() {
  var steps = Array.prototype.slice.call(arguments);
  var cb = steps.pop();
  if (steps.length === 1 && Array.isArray(steps[0])) steps = steps[0];
  if (typeof cb !== "function") throw codeError(TypeError, 'The "streams[stream.length - 1]" property must be of type function', "ERR_INVALID_ARG_TYPE");
  if (steps.length < 2) throw codeError(TypeError, 'The "streams" argument must be specified', "ERR_MISSING_ARGS");
  var streams = [];
  var finalPromise = null;
  var prev = null;
  for (var i = 0; i < steps.length; i++) {
    var s = steps[i];
    var last = i === steps.length - 1;
    var fromFn = typeof s === "function";
    if (fromFn) {
      var out = i === 0 ? s() : s(prev);
      if (last && out && typeof out.then === "function" && !isIterable(out)) {
        finalPromise = out;
        prev = null;
        break;
      }
      s = out;
    }
    if (!isStream(s)) {
      if (isIterable(s)) s = Readable.from(s);
      else if (last && s && typeof s.then === "function") { finalPromise = s; break; }
      else throw codeError(TypeError, "Invalid pipeline step at index " + i, "ERR_INVALID_ARG_TYPE");
    }
    // A function stage consumed `prev` itself (as an async iterable).
    if (prev && !fromFn && isStream(prev) && streams.indexOf(prev) >= 0) prev.pipe(s);
    streams.push(s);
    prev = s;
  }
  var called = false;
  var remaining = streams.length;
  var done = function (err) {
    if (called) return;
    if (err) {
      called = true;
      streams.forEach(function (st) { if (typeof st.destroy === "function") st.destroy(); });
      cb(err);
      return;
    }
    if (--remaining <= 0 && !finalPromise) { called = true; cb(); }
  };
  streams.forEach(function (st, idx) {
    var isLast = idx === streams.length - 1;
    finished(st, { readable: !isLast || !!finalPromise, writable: idx > 0 }, done);
  });
  if (finalPromise) {
    finalPromise.then(function (v) {
      if (!called) { called = true; cb(null, v); }
    }, function (e) { done(e || new Error("pipeline step rejected")); });
  }
  return streams[streams.length - 1];
}

var promises = {
  pipeline: function () {
    var args = Array.prototype.slice.call(arguments);
    return new Promise(function (resolve, reject) {
      args.push(function (err, v) { if (err) reject(err); else resolve(v); });
      pipeline.apply(null, args);
    });
  },
  finished: function (stream, opts) {
    return new Promise(function (resolve, reject) {
      finished(stream, opts, function (err) { if (err) reject(err); else resolve(); });
    });
  }
};

function addAbortSignal(signal, stream) {
  attachSignal(stream, signal);
  return stream;
}

Stream.Stream = Stream;
Stream.Readable = Readable;
Stream.Writable = Writable;
Stream.Duplex = Duplex;
Stream.Transform = Transform;
Stream.PassThrough = PassThrough;
Stream.pipeline = pipeline;
Stream.finished = finished;
Stream.promises = promises;
Stream.addAbortSignal = addAbortSignal;
Stream.isReadable = function (s) { return !!(s && s._readableState && s.readable); };
Stream.isErrored = function (s) { return !!(s && (s._readableState || s._writableState || {}).errored); };
Stream.getDefaultHighWaterMark = function (objectMode) { return objectMode ? 16 : 16384; };
lib.stream = Stream;
lib["stream/promises"] = promises;
})
