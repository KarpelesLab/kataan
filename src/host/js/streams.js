// WHATWG Streams for the kataan host runtime (ROADMAP §4.3): ReadableStream
// (default and byte controllers, default and BYOB readers, tee, pipeTo /
// pipeThrough, async iteration, `from`), WritableStream, TransformStream, the
// queuing strategies, TextEncoderStream / TextDecoderStream and (when the host
// provides a codec) CompressionStream / DecompressionStream.
//
// Written against the WHATWG Streams Living Standard: each abstract operation
// below carries the spec's name and follows its steps, operating on internal
// records (plain objects) that the public objects map to through WeakMaps.
// Intrinsics are captured once, so a script that later patches globals
// (`Promise.prototype.then`, `ArrayBuffer.prototype.transfer`, ...) does not
// change how streams behave.
//
// Evaluates to a factory taking the host codec primitives (or null) and
// returning the internals other preludes (fetch) build on.
(function (codec) {
  'use strict';
  var g = globalThis;
  var OP = Object.prototype;
  var defineProperty = Object.defineProperty;
  var create = Object.create;
  var getPrototypeOf = Object.getPrototypeOf;
  var getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
  var ownKeys = Reflect.ownKeys;
  var apply = Reflect.apply;
  var WM = WeakMap;
  var wmGet = WeakMap.prototype.get, wmSet = WeakMap.prototype.set, wmHas = WeakMap.prototype.has;
  var $Promise = Promise;
  var promiseThen = Promise.prototype.then;
  var promiseResolve = Promise.resolve;
  var promiseReject = Promise.reject;
  var $TypeError = TypeError, $RangeError = RangeError;
  var $ArrayBuffer = ArrayBuffer;
  var abSlice = ArrayBuffer.prototype.slice;
  var abTransfer = ArrayBuffer.prototype.transfer;
  var abDetached = getOwnPropertyDescriptor(ArrayBuffer.prototype, 'detached').get;
  var abByteLength = getOwnPropertyDescriptor(ArrayBuffer.prototype, 'byteLength').get;
  var $SAB = typeof SharedArrayBuffer === 'function' ? SharedArrayBuffer : null;
  var sabByteLength = $SAB ? getOwnPropertyDescriptor($SAB.prototype, 'byteLength').get : null;
  var isView = ArrayBuffer.isView;
  var $Uint8Array = Uint8Array, $DataView = DataView;
  var TypedArray = getPrototypeOf(Uint8Array);
  var taTag = getOwnPropertyDescriptor(TypedArray.prototype, Symbol.toStringTag).get;
  var taBuffer = getOwnPropertyDescriptor(TypedArray.prototype, 'buffer').get;
  var taByteOffset = getOwnPropertyDescriptor(TypedArray.prototype, 'byteOffset').get;
  var taByteLength = getOwnPropertyDescriptor(TypedArray.prototype, 'byteLength').get;
  var taLength = getOwnPropertyDescriptor(TypedArray.prototype, 'length').get;
  var taSet = TypedArray.prototype.set;
  var dvBuffer = getOwnPropertyDescriptor(DataView.prototype, 'buffer').get;
  var dvByteOffset = getOwnPropertyDescriptor(DataView.prototype, 'byteOffset').get;
  var dvByteLength = getOwnPropertyDescriptor(DataView.prototype, 'byteLength').get;
  var TYPED = {
    Int8Array: Int8Array, Uint8Array: Uint8Array, Uint8ClampedArray: Uint8ClampedArray,
    Int16Array: Int16Array, Uint16Array: Uint16Array, Int32Array: Int32Array,
    Uint32Array: Uint32Array, Float32Array: Float32Array, Float64Array: Float64Array,
    BigInt64Array: BigInt64Array, BigUint64Array: BigUint64Array
  };
  if (typeof Float16Array === 'function') TYPED.Float16Array = Float16Array;
  var asyncIteratorSymbol = Symbol.asyncIterator, iteratorSymbol = Symbol.iterator;
  var AsyncIteratorPrototype = getPrototypeOf(getPrototypeOf(async function* () {}).prototype);
  var $queueMicrotask = typeof g.queueMicrotask === 'function' ? g.queueMicrotask : null;
  var arrayPush = Array.prototype.push;
  var $AbortController = g.AbortController, $AbortSignal = g.AbortSignal;
  var $DOMException = g.DOMException;
  var $TextEncoder = g.TextEncoder, $TextDecoder = g.TextDecoder;
  var teEncode = $TextEncoder ? $TextEncoder.prototype.encode : null;
  var tdDecode = $TextDecoder ? $TextDecoder.prototype.decode : null;

  function isObject(v) { return (typeof v === 'object' && v !== null) || typeof v === 'function'; }
  function call(f, thisArg, args) { return apply(f, thisArg, args); }
  function queueMicrotask(fn) {
    if ($queueMicrotask) $queueMicrotask(fn);
    else call(promiseThen, call(promiseResolve, $Promise, [undefined]), [fn]);
  }
  function abortController() {
    var C = $AbortController || g.AbortController;
    return new C();
  }
  function isAbortSignal(v) {
    var S = $AbortSignal || g.AbortSignal;
    // (A real instance, not merely an object inheriting its prototype:
    // the brand-checking `aborted` getter accepts it.)
    if (typeof S !== 'function' || !(v instanceof S)) return false;
    var d = Object.getOwnPropertyDescriptor(S.prototype, 'aborted');
    if (!d || typeof d.get !== 'function') return false;
    try {
      call(d.get, v, []);
      return true;
    } catch (e) {
      return false;
    }
  }

  // -------------------------------------------------------------------------
  // Promise helpers (the spec's "a new promise", "upon fulfillment", ...)
  // -------------------------------------------------------------------------
  function newDeferred() {
    var d = { promise: undefined, resolve: undefined, reject: undefined, state: 'pending' };
    d.promise = new $Promise(function (res, rej) {
      d.resolve = function (v) { if (d.state === 'pending') { d.state = 'fulfilled'; res(v); } };
      d.reject = function (e) { if (d.state === 'pending') { d.state = 'rejected'; rej(e); } };
    });
    return d;
  }
  function resolvedDeferred(v) { var d = newDeferred(); d.resolve(v); return d; }
  function rejectedDeferred(e) { var d = newDeferred(); d.reject(e); setHandled(d.promise); return d; }
  function resolvedWith(v) { return new $Promise(function (res) { res(v); }); }
  function rejectedWith(e) { return call(promiseReject, $Promise, [e]); }
  function noop() {}
  function setHandled(p) { call(promiseThen, p, [undefined, noop]); }
  function uponPromise(p, onF, onR) { setHandled(call(promiseThen, p, [onF, onR])); }
  function uponFulfillment(p, onF) { uponPromise(p, onF, undefined); }
  function uponRejection(p, onR) { uponPromise(p, undefined, onR); }
  function transformPromise(p, onF, onR) { return call(promiseThen, p, [onF, onR]); }
  // Invoke a promise-returning callback: an exception becomes a rejection.
  function promiseCall(f, thisArg, args) {
    try { return resolvedWith(call(f, thisArg, args)); } catch (e) { return rejectedWith(e); }
  }

  // -------------------------------------------------------------------------
  // WebIDL-ish conversions
  // -------------------------------------------------------------------------
  function dictionary(v, what) {
    if (v === undefined || v === null) return {};
    if (!isObject(v)) throw new $TypeError(what + ' must be an object');
    return v;
  }
  function callbackMember(dict, name, what) {
    var f = dict[name];
    if (f === undefined) return undefined;
    if (typeof f !== 'function') throw new $TypeError(what + "." + name + ' is not a function');
    return f;
  }
  function enforceRangeULL(v, what) {
    var n = +v;
    if (n !== n || n === Infinity || n === -Infinity) throw new $TypeError(what + ' is not a finite number');
    n = n < 0 ? Math.ceil(n) : Math.floor(n);
    if (n === 0) n = 0;
    if (n < 0 || n > 9007199254740991) throw new $TypeError(what + ' is out of range');
    return n;
  }
  function convertQueuingStrategy(v) {
    var d = dictionary(v, 'strategy');
    var out = {};
    var hwm = d.highWaterMark;
    if (hwm !== undefined) out.highWaterMark = +hwm;
    var size = d.size;
    if (size !== undefined) {
      if (typeof size !== 'function') throw new $TypeError('strategy.size is not a function');
      out.size = size;
    }
    return out;
  }
  function extractHighWaterMark(strategy, defaultHWM) {
    if (strategy.highWaterMark === undefined) return defaultHWM;
    var hwm = strategy.highWaterMark;
    if (hwm !== hwm || hwm < 0) throw new $RangeError('Invalid highWaterMark');
    return hwm;
  }
  function extractSizeAlgorithm(strategy) {
    var size = strategy.size;
    if (size === undefined) return function () { return 1; };
    return function (chunk) { return +call(size, undefined, [chunk]); };
  }
  function isNonNegativeNumber(v) {
    return typeof v === 'number' && v === v && v >= 0;
  }

  // Buffers.
  function isDetached(buffer) { return call(abDetached, buffer, []); }
  function transferArrayBuffer(buffer) {
    if (isDetached(buffer)) throw new $TypeError('The ArrayBuffer is detached');
    return call(abTransfer, buffer, []);
  }
  function isSharedBuffer(b) {
    if (!$SAB) return false;
    try { call(sabByteLength, b, []); return true; } catch (e) { return false; }
  }
  function isArrayBuffer(b) {
    try { call(abByteLength, b, []); return true; } catch (e) { return false; }
  }
  // A view's { buffer, byteOffset, byteLength, ctor, elementSize, length }
  // read from its internal slots (not its patchable getters).
  function viewInfo(v) {
    var tag = isView(v) ? call(taTag, v, []) : undefined;
    if (tag !== undefined) {
      var ctor = TYPED[tag];
      return {
        buffer: call(taBuffer, v, []), byteOffset: call(taByteOffset, v, []),
        byteLength: call(taByteLength, v, []), ctor: ctor, elementSize: ctor.BYTES_PER_ELEMENT,
        length: call(taLength, v, [])
      };
    }
    var buf = call(dvBuffer, v, []);
    return {
      buffer: buf, byteOffset: call(dvByteOffset, v, []), byteLength: call(dvByteLength, v, []),
      ctor: $DataView, elementSize: 1, length: undefined
    };
  }
  function convertArrayBufferView(v, what) {
    if (!isView(v)) throw new $TypeError(what + ' is not an ArrayBufferView');
    var info = viewInfo(v);
    if (isSharedBuffer(info.buffer)) throw new $TypeError(what + ' is backed by a SharedArrayBuffer');
    return info;
  }
  function copyBytes(dest, destOffset, src, srcOffset, n) {
    call(taSet, new $Uint8Array(dest, destOffset, n), [new $Uint8Array(src, srcOffset, n)]);
  }
  function cloneAsUint8Array(chunk) {
    var info = viewInfo(chunk);
    var buffer = call(abSlice, info.buffer, [info.byteOffset, info.byteOffset + info.byteLength]);
    return new $Uint8Array(buffer);
  }

  // A FIFO with O(1) shift.
  function Queue() { this.items = []; this.head = 0; }
  Queue.prototype.push = function (v) { call(arrayPush, this.items, [v]); };
  Queue.prototype.shift = function () {
    var v = this.items[this.head];
    this.items[this.head] = undefined;
    this.head++;
    if (this.head > 1024 && this.head * 2 > this.items.length) {
      this.items = this.items.slice(this.head);
      this.head = 0;
    }
    return v;
  };
  Queue.prototype.peek = function () { return this.items[this.head]; };
  Queue.prototype.size = function () { return this.items.length - this.head; };
  Queue.prototype.drain = function () {
    var out = this.items.slice(this.head);
    this.items = []; this.head = 0;
    return out;
  };

  // Queue-with-sizes (§8.1) over a container record { queue, queueTotalSize }.
  function dequeueValue(c) {
    var pair = c.queue.shift();
    c.queueTotalSize -= pair.size;
    if (c.queueTotalSize < 0) c.queueTotalSize = 0;
    return pair.value;
  }
  function enqueueValueWithSize(c, value, size) {
    if (!isNonNegativeNumber(size)) throw new $RangeError('The chunk size must be a non-negative number');
    if (size === Infinity) throw new $RangeError('The chunk size must not be Infinity');
    c.queue.push({ value: value, size: size });
    c.queueTotalSize += size;
  }
  function peekQueueValue(c) { return c.queue.peek().value; }
  function resetQueue(c) { c.queue = new Queue(); c.queueTotalSize = 0; }

  // -------------------------------------------------------------------------
  // Class plumbing: brand maps, WebIDL-shaped prototypes
  // -------------------------------------------------------------------------
  function slots() { return new WM(); }
  function getSlot(map, o) { return isObject(o) ? call(wmGet, map, [o]) : undefined; }
  function setSlot(map, o, rec) { call(wmSet, map, [o, rec]); }
  function hasSlot(map, o) { return isObject(o) && call(wmHas, map, [o]); }
  // WebIDL: members enumerable, explicit `length`s, @@toStringTag.
  function webidl(cls, name, lengths) {
    var proto = cls.prototype;
    var keys = ownKeys(proto);
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      if (k === 'constructor') continue;
      var d = getOwnPropertyDescriptor(proto, k);
      d.enumerable = true;
      defineProperty(proto, k, d);
      if (lengths && typeof k === 'string' && lengths[k] !== undefined && typeof d.value === 'function') {
        defineProperty(d.value, 'length', { value: lengths[k], configurable: true });
      }
    }
    var statics = ownKeys(cls);
    for (var j = 0; j < statics.length; j++) {
      var sk = statics[j];
      if (sk === 'prototype' || sk === 'length' || sk === 'name') continue;
      var sd = getOwnPropertyDescriptor(cls, sk);
      sd.enumerable = true;
      defineProperty(cls, sk, sd);
    }
    if (lengths && lengths.constructor !== undefined) {
      defineProperty(cls, 'length', { value: lengths.constructor, configurable: true });
    }
    defineProperty(cls, 'prototype', { writable: false });
    // (Node's TextEncoderStream / TextDecoderStream have no @@toStringTag.)
    if (name !== null) defineProperty(proto, Symbol.toStringTag, { value: name, configurable: true });
  }
  function illegal() { throw new $TypeError('Illegal constructor'); }
  function define(name, value) {
    // (A global the script defined before a deferred install keeps its own
    // value: src/host/lazy.rs.)
    if (call(OP.hasOwnProperty, g, [name])) return;
    defineProperty(g, name, { value: value, writable: true, configurable: true });
  }

  var RS_SLOTS = slots(), RDR_SLOTS = slots(), BYOBR_SLOTS = slots(), RSDC_SLOTS = slots();
  var RBSC_SLOTS = slots(), BYOBREQ_SLOTS = slots(), WS_SLOTS = slots(), WSW_SLOTS = slots();
  var WSDC_SLOTS = slots(), TS_SLOTS = slots(), TSDC_SLOTS = slots(), ITER_SLOTS = slots();

  function streamOf(o, what) {
    var s = getSlot(RS_SLOTS, o);
    if (!s) throw new $TypeError((what || 'this') + ' is not a ReadableStream');
    return s;
  }

  // =========================================================================
  // ReadableStream
  // =========================================================================
  function newStreamRecord(obj) {
    var s = {
      obj: obj, state: 'readable', reader: undefined, storedError: undefined,
      disturbed: false, controller: undefined
    };
    setSlot(RS_SLOTS, obj, s);
    return s;
  }

  class ReadableStream {
    constructor(underlyingSource, strategy) {
      var strategyDict = convertQueuingStrategy(strategy);
      if (underlyingSource === undefined) underlyingSource = null;
      else if (!isObject(underlyingSource)) throw new $TypeError('underlyingSource must be an object');
      var src = convertUnderlyingSource(underlyingSource);
      var s = newStreamRecord(this);
      if (src.type === 'bytes') {
        if (strategyDict.size !== undefined) {
          throw new $RangeError('The strategy for a byte stream cannot have a size function');
        }
        var hwm = extractHighWaterMark(strategyDict, 0);
        setUpReadableByteStreamControllerFromUnderlyingSource(s, underlyingSource, src, hwm);
      } else {
        var size = extractSizeAlgorithm(strategyDict);
        var hwm1 = extractHighWaterMark(strategyDict, 1);
        setUpReadableStreamDefaultControllerFromUnderlyingSource(s, underlyingSource, src, hwm1, size);
      }
    }
    static from(asyncIterable) { return readableStreamFromIterable(asyncIterable).obj; }
    get locked() { return isReadableStreamLocked(streamOf(this)); }
    cancel(reason) {
      var s = getSlot(RS_SLOTS, this);
      if (!s) return rejectedWith(new $TypeError('this is not a ReadableStream'));
      if (isReadableStreamLocked(s)) return rejectedWith(new $TypeError('Cannot cancel a locked ReadableStream'));
      return readableStreamCancel(s, reason);
    }
    getReader(options) {
      var s = streamOf(this);
      var o = dictionary(options, 'options');
      var mode = o.mode;
      if (mode !== undefined) {
        mode = String(mode);
        if (mode !== 'byob') throw new $TypeError("'" + mode + "' is not a valid ReadableStreamReaderMode");
        return acquireReadableStreamBYOBReader(s).obj;
      }
      return acquireReadableStreamDefaultReader(s).obj;
    }
    pipeThrough(transform, options) {
      var s = streamOf(this);
      var t = dictionary(transform, 'transform');
      var readable = t.readable;
      var rs = getSlot(RS_SLOTS, readable);
      if (!rs) throw new $TypeError('transform.readable is not a ReadableStream');
      var writable = t.writable;
      var ws = getSlot(WS_SLOTS, writable);
      if (!ws) throw new $TypeError('transform.writable is not a WritableStream');
      var o = convertPipeOptions(options);
      if (isReadableStreamLocked(s)) throw new $TypeError('Cannot pipe a locked ReadableStream');
      if (isWritableStreamLocked(ws)) throw new $TypeError('Cannot pipe to a locked WritableStream');
      var p = readableStreamPipeTo(s, ws, o.preventClose, o.preventAbort, o.preventCancel, o.signal);
      setHandled(p);
      return readable;
    }
    pipeTo(destination, options) {
      var s = getSlot(RS_SLOTS, this);
      if (!s) return rejectedWith(new $TypeError('this is not a ReadableStream'));
      var ws = getSlot(WS_SLOTS, destination);
      if (!ws) return rejectedWith(new $TypeError('destination is not a WritableStream'));
      var o;
      try { o = convertPipeOptions(options); } catch (e) { return rejectedWith(e); }
      if (isReadableStreamLocked(s)) return rejectedWith(new $TypeError('Cannot pipe a locked ReadableStream'));
      if (isWritableStreamLocked(ws)) return rejectedWith(new $TypeError('Cannot pipe to a locked WritableStream'));
      return readableStreamPipeTo(s, ws, o.preventClose, o.preventAbort, o.preventCancel, o.signal);
    }
    tee() {
      var branches = readableStreamTee(streamOf(this), false);
      return [branches[0].obj, branches[1].obj];
    }
    values(options) {
      var s = streamOf(this);
      var o = dictionary(options, 'options');
      var preventCancel = !!o.preventCancel;
      var reader = acquireReadableStreamDefaultReader(s);
      var it = create(ReadableStreamAsyncIteratorPrototype);
      setSlot(ITER_SLOTS, it, {
        reader: reader, preventCancel: preventCancel, ongoingPromise: null, isFinished: false
      });
      return it;
    }
  }
  webidl(ReadableStream, 'ReadableStream', {
    constructor: 0, cancel: 0, getReader: 0, pipeThrough: 1, pipeTo: 1, tee: 0, values: 0, from: 1
  });
  defineProperty(ReadableStream.prototype, asyncIteratorSymbol, {
    value: ReadableStream.prototype.values, writable: true, configurable: true
  });

  function convertUnderlyingSource(src) {
    var d = src === null ? {} : src;
    var out = {};
    var aacs = d.autoAllocateChunkSize;
    if (aacs !== undefined) out.autoAllocateChunkSize = enforceRangeULL(aacs, 'autoAllocateChunkSize');
    out.cancel = callbackMember(d, 'cancel', 'underlyingSource');
    out.pull = callbackMember(d, 'pull', 'underlyingSource');
    out.start = callbackMember(d, 'start', 'underlyingSource');
    var type = d.type;
    if (type !== undefined) {
      type = String(type);
      if (type !== 'bytes') throw new $TypeError("'" + type + "' is not a valid ReadableStreamType");
      out.type = type;
    }
    return out;
  }
  function convertPipeOptions(options) {
    var d = dictionary(options, 'options');
    var preventAbort = !!d.preventAbort;
    var preventCancel = !!d.preventCancel;
    var preventClose = !!d.preventClose;
    var signal = d.signal;
    if (signal !== undefined && !isAbortSignal(signal)) {
      throw new $TypeError('options.signal is not an AbortSignal');
    }
    return { preventAbort: preventAbort, preventCancel: preventCancel, preventClose: preventClose, signal: signal };
  }

  // --- async iteration (WebIDL async iterator + Streams' steps) ------------
  var ReadableStreamAsyncIteratorPrototype = create(AsyncIteratorPrototype);
  var iterMethods = {
    next: function () {
      var it = getSlot(ITER_SLOTS, this);
      if (!it) return rejectedWith(new $TypeError('next() called on an invalid iterator'));
      var nextSteps = function () {
        if (it.isFinished) return resolvedWith({ value: undefined, done: true });
        var nextPromise = iteratorGetNext(it);
        return transformPromise(nextPromise, function (r) {
          it.ongoingPromise = null;
          if (r === END_OF_ITERATION) { it.isFinished = true; return { value: undefined, done: true }; }
          return { value: r, done: false };
        }, function (reason) {
          it.ongoingPromise = null;
          it.isFinished = true;
          throw reason;
        });
      };
      it.ongoingPromise = it.ongoingPromise
        ? transformPromise(it.ongoingPromise, nextSteps, nextSteps) : nextSteps();
      return it.ongoingPromise;
    },
    return: function (value) {
      var it = getSlot(ITER_SLOTS, this);
      if (!it) return rejectedWith(new $TypeError('return() called on an invalid iterator'));
      var returnSteps = function () {
        if (it.isFinished) return resolvedWith({ value: value, done: true });
        it.isFinished = true;
        return iteratorReturn(it, value);
      };
      it.ongoingPromise = it.ongoingPromise
        ? transformPromise(it.ongoingPromise, returnSteps, returnSteps) : returnSteps();
      return transformPromise(it.ongoingPromise, function () { return { value: value, done: true }; });
    }
  };
  defineProperty(ReadableStreamAsyncIteratorPrototype, 'next',
    { value: iterMethods.next, writable: true, enumerable: true, configurable: true });
  defineProperty(ReadableStreamAsyncIteratorPrototype, 'return',
    { value: iterMethods.return, writable: true, enumerable: true, configurable: true });
  defineProperty(ReadableStreamAsyncIteratorPrototype, Symbol.toStringTag,
    { value: 'ReadableStream AsyncIterator', configurable: true });
  var END_OF_ITERATION = {};
  function iteratorGetNext(it) {
    var reader = it.reader;
    var d = newDeferred();
    readableStreamDefaultReaderRead(reader, {
      chunk: function (chunk) { d.resolve(chunk); },
      close: function () { readableStreamDefaultReaderRelease(reader); d.resolve(END_OF_ITERATION); },
      error: function (e) { readableStreamDefaultReaderRelease(reader); d.reject(e); }
    });
    return d.promise;
  }
  function iteratorReturn(it, arg) {
    var reader = it.reader;
    if (!it.preventCancel) {
      var result = readableStreamReaderGenericCancel(reader, arg);
      readableStreamDefaultReaderRelease(reader);
      return result;
    }
    readableStreamDefaultReaderRelease(reader);
    return resolvedWith(undefined);
  }

  // --- ReadableStream.from --------------------------------------------------
  function getMethod(o, key) {
    var f = o[key];
    if (f === undefined || f === null) return undefined;
    if (typeof f !== 'function') throw new $TypeError(String(key.description || key) + ' is not a function');
    return f;
  }
  // GetIterator(obj, async): { iterator, next } (a sync iterator is wrapped
  // as by CreateAsyncFromSyncIterator).
  function getAsyncIterator(obj) {
    if (!isObject(obj)) throw new $TypeError('ReadableStream.from: argument is not an async iterable');
    var method = getMethod(obj, asyncIteratorSymbol);
    if (method === undefined) {
      var syncMethod = getMethod(obj, iteratorSymbol);
      if (syncMethod === undefined) throw new $TypeError('ReadableStream.from: argument is not iterable');
      var syncIterator = call(syncMethod, obj, []);
      if (!isObject(syncIterator)) throw new $TypeError('The iterator is not an object');
      var syncNext = syncIterator.next;
      return { iterator: asyncFromSyncIterator(syncIterator, syncNext), next: asyncFromSyncNext };
    }
    var iterator = call(method, obj, []);
    if (!isObject(iterator)) throw new $TypeError('The async iterator is not an object');
    return { iterator: iterator, next: iterator.next };
  }
  function asyncFromSyncIterator(it, next) {
    var o = create(asyncFromSyncProto);
    o.syncIterator = it; o.syncNext = next;
    return o;
  }
  function closeSyncIterator(it) {
    try {
      var ret = it.return;
      if (ret !== undefined && ret !== null) call(ret, it, []);
    } catch (e) { void e; }
  }
  function continueSync(result, it, closeOnRejection) {
    if (!isObject(result)) return rejectedWith(new $TypeError('The iterator result is not an object'));
    var done, valueWrapper;
    try {
      done = !!result.done;
      var value = result.value;
      valueWrapper = call(promiseResolve, $Promise, [value]);
    } catch (e) {
      if (closeOnRejection && !done) closeSyncIterator(it);
      return rejectedWith(e);
    }
    return transformPromise(valueWrapper, function (v) { return { value: v, done: done }; },
      done || !closeOnRejection ? undefined : function (e) { closeSyncIterator(it); throw e; });
  }
  function asyncFromSyncNext() {
    var o = this, result;
    try { result = call(o.syncNext, o.syncIterator, []); } catch (e) { return rejectedWith(e); }
    return continueSync(result, o.syncIterator, true);
  }
  var asyncFromSyncProto = {
    return: function (value) {
      var it = this.syncIterator, ret;
      try { ret = getMethod(it, 'return'); } catch (e) { return rejectedWith(e); }
      if (ret === undefined) return resolvedWith({ value: value, done: true });
      var result;
      try { result = call(ret, it, [value]); } catch (e) { return rejectedWith(e); }
      return continueSync(result, it, false);
    }
  };
  function readableStreamFromIterable(asyncIterable) {
    var record = getAsyncIterator(asyncIterable);
    var s;
    var pullAlgorithm = function () {
      var nextResult;
      try { nextResult = call(record.next, record.iterator, []); } catch (e) { return rejectedWith(e); }
      return transformPromise(resolvedWith(nextResult), function (iterResult) {
        if (!isObject(iterResult)) throw new $TypeError('The promise returned by next() did not fulfil with an object');
        if (iterResult.done) readableStreamDefaultControllerClose(s.controller);
        else readableStreamDefaultControllerEnqueue(s.controller, iterResult.value);
      });
    };
    var cancelAlgorithm = function (reason) {
      var iterator = record.iterator, returnMethod, returnResult;
      try { returnMethod = getMethod(iterator, 'return'); } catch (e) { return rejectedWith(e); }
      if (returnMethod === undefined) return resolvedWith(undefined);
      try { returnResult = call(returnMethod, iterator, [reason]); } catch (e) { return rejectedWith(e); }
      return transformPromise(resolvedWith(returnResult), function (iterResult) {
        if (!isObject(iterResult)) throw new $TypeError('The promise returned by return() did not fulfil with an object');
      });
    };
    s = createReadableStream(noop, pullAlgorithm, cancelAlgorithm, 0);
    return s;
  }

  // --- readers --------------------------------------------------------------
  class ReadableStreamDefaultReader {
    constructor(stream) {
      var s = streamOf(stream, 'stream');
      var r = { obj: this, stream: undefined, closed: undefined, readRequests: null, byob: false };
      setSlot(RDR_SLOTS, this, r);
      setUpReadableStreamDefaultReader(r, s);
    }
    get closed() {
      var r = getSlot(RDR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamDefaultReader'));
      return r.closed.promise;
    }
    cancel(reason) {
      var r = getSlot(RDR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamDefaultReader'));
      if (r.stream === undefined) return rejectedWith(new $TypeError('The reader has been released'));
      return readableStreamReaderGenericCancel(r, reason);
    }
    read() {
      var r = getSlot(RDR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamDefaultReader'));
      if (r.stream === undefined) return rejectedWith(new $TypeError('The reader has been released'));
      var d = newDeferred();
      readableStreamDefaultReaderRead(r, {
        chunk: function (chunk) { d.resolve({ value: chunk, done: false }); },
        close: function () { d.resolve({ value: undefined, done: true }); },
        error: function (e) { d.reject(e); }
      });
      return d.promise;
    }
    releaseLock() {
      var r = getSlot(RDR_SLOTS, this);
      if (!r) throw new $TypeError('this is not a ReadableStreamDefaultReader');
      if (r.stream === undefined) return;
      readableStreamDefaultReaderRelease(r);
    }
  }
  webidl(ReadableStreamDefaultReader, 'ReadableStreamDefaultReader',
    { constructor: 1, cancel: 0, read: 0, releaseLock: 0 });

  class ReadableStreamBYOBReader {
    constructor(stream) {
      var s = streamOf(stream, 'stream');
      var r = { obj: this, stream: undefined, closed: undefined, readIntoRequests: null, byob: true };
      setSlot(BYOBR_SLOTS, this, r);
      setUpReadableStreamBYOBReader(r, s);
    }
    get closed() {
      var r = getSlot(BYOBR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamBYOBReader'));
      return r.closed.promise;
    }
    cancel(reason) {
      var r = getSlot(BYOBR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamBYOBReader'));
      if (r.stream === undefined) return rejectedWith(new $TypeError('The reader has been released'));
      return readableStreamReaderGenericCancel(r, reason);
    }
    read(view, options) {
      var r = getSlot(BYOBR_SLOTS, this);
      if (!r) return rejectedWith(new $TypeError('this is not a ReadableStreamBYOBReader'));
      var info, min;
      try {
        info = convertArrayBufferView(view, 'view');
        var o = dictionary(options, 'options');
        min = o.min === undefined ? 1 : enforceRangeULL(o.min, 'options.min');
      } catch (e) { return rejectedWith(e); }
      if (info.byteLength === 0) return rejectedWith(new $TypeError('view must have non-zero byteLength'));
      if (call(abByteLength, info.buffer, []) === 0) {
        return rejectedWith(new $TypeError("view's buffer must have non-zero byteLength"));
      }
      if (isDetached(info.buffer)) return rejectedWith(new $TypeError("view's buffer has been detached"));
      if (min === 0) return rejectedWith(new $TypeError('options.min must be greater than 0'));
      if (info.ctor !== $DataView) {
        if (min > info.length) return rejectedWith(new $RangeError('options.min must not exceed the view length'));
      } else if (min > info.byteLength) {
        return rejectedWith(new $RangeError('options.min must not exceed the view byteLength'));
      }
      if (r.stream === undefined) return rejectedWith(new $TypeError('The reader has been released'));
      var d = newDeferred();
      readableStreamBYOBReaderRead(r, info, min, {
        chunk: function (chunk) { d.resolve({ value: chunk, done: false }); },
        close: function (chunk) { d.resolve({ value: chunk, done: true }); },
        error: function (e) { d.reject(e); }
      });
      return d.promise;
    }
    releaseLock() {
      var r = getSlot(BYOBR_SLOTS, this);
      if (!r) throw new $TypeError('this is not a ReadableStreamBYOBReader');
      if (r.stream === undefined) return;
      readableStreamBYOBReaderRelease(r);
    }
  }
  webidl(ReadableStreamBYOBReader, 'ReadableStreamBYOBReader',
    { constructor: 1, cancel: 0, read: 1, releaseLock: 0 });

  // --- controllers ------------------------------------------------------------
  function ReadableStreamDefaultController() { illegal(); }
  ReadableStreamDefaultController.prototype = {
    constructor: ReadableStreamDefaultController,
    get desiredSize() {
      return readableStreamDefaultControllerGetDesiredSize(rsdcOf(this));
    },
    close: function close() {
      var c = rsdcOf(this);
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(c)) {
        throw new $TypeError('The stream is not in a state that permits close');
      }
      readableStreamDefaultControllerClose(c);
    },
    enqueue: function enqueue(chunk) {
      var c = rsdcOf(this);
      if (!readableStreamDefaultControllerCanCloseOrEnqueue(c)) {
        throw new $TypeError('The stream is not in a state that permits enqueue');
      }
      readableStreamDefaultControllerEnqueue(c, chunk);
    },
    error: function error(e) { readableStreamDefaultControllerError(rsdcOf(this), e); }
  };
  webidl(ReadableStreamDefaultController, 'ReadableStreamDefaultController',
    { constructor: 0, close: 0, enqueue: 0, error: 0 });
  function rsdcOf(o) {
    var c = getSlot(RSDC_SLOTS, o);
    if (!c) throw new $TypeError('this is not a ReadableStreamDefaultController');
    return c;
  }

  function ReadableByteStreamController() { illegal(); }
  ReadableByteStreamController.prototype = {
    constructor: ReadableByteStreamController,
    get byobRequest() {
      var req = readableByteStreamControllerGetBYOBRequest(rbscOf(this));
      return req === null ? null : req.obj;
    },
    get desiredSize() { return readableByteStreamControllerGetDesiredSize(rbscOf(this)); },
    close: function close() {
      var c = rbscOf(this);
      if (c.closeRequested) throw new $TypeError('The stream has already been closed');
      if (c.stream.state !== 'readable') throw new $TypeError('The stream is not readable');
      readableByteStreamControllerClose(c);
    },
    enqueue: function enqueue(chunk) {
      var c = rbscOf(this);
      var info = convertArrayBufferView(chunk, 'chunk');
      if (info.byteLength === 0) throw new $TypeError('chunk must have non-zero byteLength');
      if (call(abByteLength, info.buffer, []) === 0) throw new $TypeError("chunk's buffer must have non-zero byteLength");
      if (c.closeRequested) throw new $TypeError('The stream has already been closed');
      if (c.stream.state !== 'readable') throw new $TypeError('The stream is not readable');
      readableByteStreamControllerEnqueue(c, info);
    },
    error: function error(e) { readableByteStreamControllerError(rbscOf(this), e); }
  };
  webidl(ReadableByteStreamController, 'ReadableByteStreamController',
    { constructor: 0, close: 0, enqueue: 1, error: 0 });
  function rbscOf(o) {
    var c = getSlot(RBSC_SLOTS, o);
    if (!c) throw new $TypeError('this is not a ReadableByteStreamController');
    return c;
  }

  function ReadableStreamBYOBRequest() { illegal(); }
  ReadableStreamBYOBRequest.prototype = {
    constructor: ReadableStreamBYOBRequest,
    get view() { return byobReqOf(this).view; },
    respond: function respond(bytesWritten) {
      var req = byobReqOf(this);
      bytesWritten = enforceRangeULL(bytesWritten, 'bytesWritten');
      if (req.controller === undefined) throw new $TypeError('This BYOB request has been invalidated');
      if (isDetached(viewInfo(req.view).buffer)) throw new $TypeError("The view's buffer has been detached");
      readableByteStreamControllerRespond(req.controller, bytesWritten);
    },
    respondWithNewView: function respondWithNewView(view) {
      var req = byobReqOf(this);
      var info = convertArrayBufferView(view, 'view');
      if (req.controller === undefined) throw new $TypeError('This BYOB request has been invalidated');
      if (isDetached(info.buffer)) throw new $TypeError("The view's buffer has been detached");
      readableByteStreamControllerRespondWithNewView(req.controller, info);
    }
  };
  webidl(ReadableStreamBYOBRequest, 'ReadableStreamBYOBRequest',
    { constructor: 0, respond: 1, respondWithNewView: 1 });
  function byobReqOf(o) {
    var r = getSlot(BYOBREQ_SLOTS, o);
    if (!r) throw new $TypeError('this is not a ReadableStreamBYOBRequest');
    return r;
  }

  // --- ReadableStream abstract operations (§4.9) -----------------------------
  function acquireReadableStreamBYOBReader(s) {
    var obj = create(ReadableStreamBYOBReader.prototype);
    var r = { obj: obj, stream: undefined, closed: undefined, readIntoRequests: null, byob: true };
    setSlot(BYOBR_SLOTS, obj, r);
    setUpReadableStreamBYOBReader(r, s);
    return r;
  }
  function acquireReadableStreamDefaultReader(s) {
    var obj = create(ReadableStreamDefaultReader.prototype);
    var r = { obj: obj, stream: undefined, closed: undefined, readRequests: null, byob: false };
    setSlot(RDR_SLOTS, obj, r);
    setUpReadableStreamDefaultReader(r, s);
    return r;
  }
  function createReadableStream(startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, sizeAlgorithm) {
    if (highWaterMark === undefined) highWaterMark = 1;
    if (sizeAlgorithm === undefined) sizeAlgorithm = function () { return 1; };
    var s = newStreamRecord(create(ReadableStream.prototype));
    var c = newDefaultControllerRecord();
    setUpReadableStreamDefaultController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm,
      highWaterMark, sizeAlgorithm);
    return s;
  }
  function createReadableByteStream(startAlgorithm, pullAlgorithm, cancelAlgorithm) {
    var s = newStreamRecord(create(ReadableStream.prototype));
    var c = newByteControllerRecord();
    setUpReadableByteStreamController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm, 0, undefined);
    return s;
  }
  function isReadableStreamLocked(s) { return s.reader !== undefined; }

  function readableStreamCancel(s, reason) {
    s.disturbed = true;
    if (s.state === 'closed') return resolvedWith(undefined);
    if (s.state === 'errored') return rejectedWith(s.storedError);
    readableStreamClose(s);
    var reader = s.reader;
    if (reader !== undefined && reader.byob) {
      var reqs = reader.readIntoRequests.drain();
      for (var i = 0; i < reqs.length; i++) reqs[i].close(undefined);
    }
    var sourceCancelPromise = controllerCancelSteps(s.controller, reason);
    return transformPromise(sourceCancelPromise, noop);
  }
  function readableStreamClose(s) {
    s.state = 'closed';
    var reader = s.reader;
    if (reader === undefined) return;
    reader.closed.resolve(undefined);
    if (!reader.byob) {
      var reqs = reader.readRequests.drain();
      for (var i = 0; i < reqs.length; i++) reqs[i].close();
    }
  }
  function readableStreamError(s, e) {
    s.state = 'errored';
    s.storedError = e;
    var reader = s.reader;
    if (reader === undefined) return;
    reader.closed.reject(e);
    setHandled(reader.closed.promise);
    if (!reader.byob) readableStreamDefaultReaderErrorReadRequests(reader, e);
    else readableStreamBYOBReaderErrorReadIntoRequests(reader, e);
  }
  function readableStreamAddReadRequest(s, rr) { s.reader.readRequests.push(rr); }
  function readableStreamAddReadIntoRequest(s, rr) { s.reader.readIntoRequests.push(rr); }
  function readableStreamFulfillReadRequest(s, chunk, done) {
    var rr = s.reader.readRequests.shift();
    if (done) rr.close(); else rr.chunk(chunk);
  }
  function readableStreamFulfillReadIntoRequest(s, chunk, done) {
    var rr = s.reader.readIntoRequests.shift();
    if (done) rr.close(chunk); else rr.chunk(chunk);
  }
  function readableStreamGetNumReadRequests(s) { return s.reader.readRequests.size(); }
  function readableStreamGetNumReadIntoRequests(s) { return s.reader.readIntoRequests.size(); }
  function readableStreamHasBYOBReader(s) { return s.reader !== undefined && s.reader.byob; }
  function readableStreamHasDefaultReader(s) { return s.reader !== undefined && !s.reader.byob; }

  function controllerCancelSteps(c, reason) {
    if (c.byte) {
      readableByteStreamControllerClearPendingPullIntos(c);
      resetQueue(c);
    } else {
      resetQueue(c);
    }
    var result = c.cancelAlgorithm(reason);
    if (c.byte) readableByteStreamControllerClearAlgorithms(c);
    else readableStreamDefaultControllerClearAlgorithms(c);
    return result;
  }
  function controllerPullSteps(c, readRequest) {
    if (c.byte) readableByteStreamControllerPullSteps(c, readRequest);
    else readableStreamDefaultControllerPullSteps(c, readRequest);
  }
  function controllerReleaseSteps(c) {
    if (c.byte && c.pendingPullIntos.size() > 0) {
      var first = c.pendingPullIntos.peek();
      first.readerType = 'none';
      c.pendingPullIntos = new Queue();
      c.pendingPullIntos.push(first);
    }
  }

  // Readers (§4.9.3).
  function readableStreamReaderGenericCancel(r, reason) { return readableStreamCancel(r.stream, reason); }
  function readableStreamReaderGenericInitialize(r, s) {
    r.stream = s;
    s.reader = r;
    if (s.state === 'readable') r.closed = newDeferred();
    else if (s.state === 'closed') r.closed = resolvedDeferred(undefined);
    else r.closed = rejectedDeferred(s.storedError);
  }
  function readableStreamReaderGenericRelease(r) {
    var s = r.stream;
    var err = new $TypeError('The reader was released');
    if (s.state === 'readable') r.closed.reject(err);
    else r.closed = rejectedDeferred(err);
    setHandled(r.closed.promise);
    controllerReleaseSteps(s.controller);
    s.reader = undefined;
    r.stream = undefined;
  }
  function readableStreamBYOBReaderErrorReadIntoRequests(r, e) {
    var reqs = r.readIntoRequests.drain();
    for (var i = 0; i < reqs.length; i++) reqs[i].error(e);
  }
  function readableStreamBYOBReaderRead(r, info, min, readIntoRequest) {
    var s = r.stream;
    s.disturbed = true;
    if (s.state === 'errored') readIntoRequest.error(s.storedError);
    else readableByteStreamControllerPullInto(s.controller, info, min, readIntoRequest);
  }
  function readableStreamBYOBReaderRelease(r) {
    readableStreamReaderGenericRelease(r);
    readableStreamBYOBReaderErrorReadIntoRequests(r, new $TypeError('The reader was released'));
  }
  function readableStreamDefaultReaderErrorReadRequests(r, e) {
    var reqs = r.readRequests.drain();
    for (var i = 0; i < reqs.length; i++) reqs[i].error(e);
  }
  function readableStreamDefaultReaderRead(r, readRequest) {
    var s = r.stream;
    s.disturbed = true;
    if (s.state === 'closed') readRequest.close();
    else if (s.state === 'errored') readRequest.error(s.storedError);
    else controllerPullSteps(s.controller, readRequest);
  }
  function readableStreamDefaultReaderRelease(r) {
    readableStreamReaderGenericRelease(r);
    readableStreamDefaultReaderErrorReadRequests(r, new $TypeError('The reader was released'));
  }
  function setUpReadableStreamBYOBReader(r, s) {
    if (isReadableStreamLocked(s)) throw new $TypeError('ReadableStream is locked');
    if (!s.controller.byte) throw new $TypeError('Cannot get a BYOB reader for a stream that is not a byte stream');
    readableStreamReaderGenericInitialize(r, s);
    r.readIntoRequests = new Queue();
  }
  function setUpReadableStreamDefaultReader(r, s) {
    if (isReadableStreamLocked(s)) throw new $TypeError('ReadableStream is locked');
    readableStreamReaderGenericInitialize(r, s);
    r.readRequests = new Queue();
  }

  // Default controllers (§4.9.4).
  function newDefaultControllerRecord() {
    var obj = create(ReadableStreamDefaultController.prototype);
    var c = {
      obj: obj, byte: false, stream: undefined, queue: undefined, queueTotalSize: 0,
      started: false, closeRequested: false, pullAgain: false, pulling: false,
      strategySizeAlgorithm: undefined, strategyHWM: 0, pullAlgorithm: undefined, cancelAlgorithm: undefined
    };
    setSlot(RSDC_SLOTS, obj, c);
    return c;
  }
  function readableStreamDefaultControllerCallPullIfNeeded(c) {
    if (!readableStreamDefaultControllerShouldCallPull(c)) return;
    if (c.pulling) { c.pullAgain = true; return; }
    c.pulling = true;
    uponPromise(c.pullAlgorithm(), function () {
      c.pulling = false;
      if (c.pullAgain) {
        c.pullAgain = false;
        readableStreamDefaultControllerCallPullIfNeeded(c);
      }
    }, function (e) {
      readableStreamDefaultControllerError(c, e);
    });
  }
  function readableStreamDefaultControllerShouldCallPull(c) {
    var s = c.stream;
    if (!readableStreamDefaultControllerCanCloseOrEnqueue(c)) return false;
    if (!c.started) return false;
    if (isReadableStreamLocked(s) && readableStreamGetNumReadRequests(s) > 0) return true;
    return readableStreamDefaultControllerGetDesiredSize(c) > 0;
  }
  function readableStreamDefaultControllerClearAlgorithms(c) {
    c.pullAlgorithm = undefined;
    c.cancelAlgorithm = undefined;
    c.strategySizeAlgorithm = undefined;
  }
  function readableStreamDefaultControllerClose(c) {
    if (!readableStreamDefaultControllerCanCloseOrEnqueue(c)) return;
    c.closeRequested = true;
    if (c.queue.size() === 0) {
      readableStreamDefaultControllerClearAlgorithms(c);
      readableStreamClose(c.stream);
    }
  }
  function readableStreamDefaultControllerEnqueue(c, chunk) {
    if (!readableStreamDefaultControllerCanCloseOrEnqueue(c)) return;
    var s = c.stream;
    if (isReadableStreamLocked(s) && readableStreamGetNumReadRequests(s) > 0) {
      readableStreamFulfillReadRequest(s, chunk, false);
    } else {
      var chunkSize;
      try {
        chunkSize = c.strategySizeAlgorithm(chunk);
      } catch (e) {
        readableStreamDefaultControllerError(c, e);
        throw e;
      }
      try {
        enqueueValueWithSize(c, chunk, chunkSize);
      } catch (e) {
        readableStreamDefaultControllerError(c, e);
        throw e;
      }
    }
    readableStreamDefaultControllerCallPullIfNeeded(c);
  }
  function readableStreamDefaultControllerError(c, e) {
    var s = c.stream;
    if (s.state !== 'readable') return;
    resetQueue(c);
    readableStreamDefaultControllerClearAlgorithms(c);
    readableStreamError(s, e);
  }
  function readableStreamDefaultControllerGetDesiredSize(c) {
    var state = c.stream.state;
    if (state === 'errored') return null;
    if (state === 'closed') return 0;
    return c.strategyHWM - c.queueTotalSize;
  }
  function readableStreamDefaultControllerHasBackpressure(c) {
    return !readableStreamDefaultControllerShouldCallPull(c);
  }
  function readableStreamDefaultControllerCanCloseOrEnqueue(c) {
    return !c.closeRequested && c.stream.state === 'readable';
  }
  function readableStreamDefaultControllerPullSteps(c, readRequest) {
    var s = c.stream;
    if (c.queue.size() > 0) {
      var chunk = dequeueValue(c);
      if (c.closeRequested && c.queue.size() === 0) {
        readableStreamDefaultControllerClearAlgorithms(c);
        readableStreamClose(s);
      } else {
        readableStreamDefaultControllerCallPullIfNeeded(c);
      }
      readRequest.chunk(chunk);
    } else {
      readableStreamAddReadRequest(s, readRequest);
      readableStreamDefaultControllerCallPullIfNeeded(c);
    }
  }
  function setUpReadableStreamDefaultController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm, hwm, sizeAlgorithm) {
    c.stream = s;
    resetQueue(c);
    c.started = false; c.closeRequested = false; c.pullAgain = false; c.pulling = false;
    c.strategySizeAlgorithm = sizeAlgorithm;
    c.strategyHWM = hwm;
    c.pullAlgorithm = pullAlgorithm;
    c.cancelAlgorithm = cancelAlgorithm;
    s.controller = c;
    var startResult = startAlgorithm();
    uponPromise(resolvedWith(startResult), function () {
      c.started = true;
      readableStreamDefaultControllerCallPullIfNeeded(c);
    }, function (r) {
      readableStreamDefaultControllerError(c, r);
    });
  }
  function setUpReadableStreamDefaultControllerFromUnderlyingSource(s, source, dict, hwm, sizeAlgorithm) {
    var c = newDefaultControllerRecord();
    var start = dict.start, pull = dict.pull, cancel = dict.cancel;
    var startAlgorithm = start ? function () { return call(start, source, [c.obj]); } : noop;
    var pullAlgorithm = pull ? function () { return promiseCall(pull, source, [c.obj]); }
      : function () { return resolvedWith(undefined); };
    var cancelAlgorithm = cancel ? function (reason) { return promiseCall(cancel, source, [reason]); }
      : function () { return resolvedWith(undefined); };
    setUpReadableStreamDefaultController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm, hwm, sizeAlgorithm);
  }

  // Byte stream controllers (§4.9.5).
  function newByteControllerRecord() {
    var obj = create(ReadableByteStreamController.prototype);
    var c = {
      obj: obj, byte: true, stream: undefined, queue: undefined, queueTotalSize: 0,
      started: false, closeRequested: false, pullAgain: false, pulling: false,
      autoAllocateChunkSize: undefined, byobRequest: null, pendingPullIntos: new Queue(),
      strategyHWM: 0, pullAlgorithm: undefined, cancelAlgorithm: undefined
    };
    setSlot(RBSC_SLOTS, obj, c);
    return c;
  }
  function readableByteStreamControllerCallPullIfNeeded(c) {
    if (!readableByteStreamControllerShouldCallPull(c)) return;
    if (c.pulling) { c.pullAgain = true; return; }
    c.pulling = true;
    uponPromise(c.pullAlgorithm(), function () {
      c.pulling = false;
      if (c.pullAgain) {
        c.pullAgain = false;
        readableByteStreamControllerCallPullIfNeeded(c);
      }
    }, function (e) {
      readableByteStreamControllerError(c, e);
    });
  }
  function readableByteStreamControllerClearAlgorithms(c) {
    c.pullAlgorithm = undefined;
    c.cancelAlgorithm = undefined;
  }
  function readableByteStreamControllerClearPendingPullIntos(c) {
    readableByteStreamControllerInvalidateBYOBRequest(c);
    c.pendingPullIntos = new Queue();
  }
  function readableByteStreamControllerClose(c) {
    var s = c.stream;
    if (c.closeRequested || s.state !== 'readable') return;
    if (c.queueTotalSize > 0) { c.closeRequested = true; return; }
    if (c.pendingPullIntos.size() > 0) {
      var first = c.pendingPullIntos.peek();
      if (first.bytesFilled % first.elementSize !== 0) {
        var e = new $TypeError('Insufficient bytes to fill elements in the given buffer');
        readableByteStreamControllerError(c, e);
        throw e;
      }
    }
    readableByteStreamControllerClearAlgorithms(c);
    readableStreamClose(s);
  }
  function readableByteStreamControllerCommitPullIntoDescriptor(s, d) {
    var done = false;
    if (s.state === 'closed') done = true;
    var filledView = readableByteStreamControllerConvertPullIntoDescriptor(d);
    if (d.readerType === 'default') readableStreamFulfillReadRequest(s, filledView, done);
    else readableStreamFulfillReadIntoRequest(s, filledView, done);
  }
  function readableByteStreamControllerConvertPullIntoDescriptor(d) {
    var buffer = transferArrayBuffer(d.buffer);
    return new d.viewConstructor(buffer, d.byteOffset, d.bytesFilled / d.elementSize);
  }
  function readableByteStreamControllerEnqueue(c, info) {
    var s = c.stream;
    if (c.closeRequested || s.state !== 'readable') return;
    var buffer = info.buffer, byteOffset = info.byteOffset, byteLength = info.byteLength;
    if (isDetached(buffer)) throw new $TypeError("chunk's buffer is detached and so cannot be enqueued");
    var transferredBuffer = transferArrayBuffer(buffer);
    if (c.pendingPullIntos.size() > 0) {
      var first = c.pendingPullIntos.peek();
      if (isDetached(first.buffer)) {
        throw new $TypeError("The BYOB request's buffer has been detached and so cannot be filled with an enqueued chunk");
      }
      readableByteStreamControllerInvalidateBYOBRequest(c);
      first.buffer = transferArrayBuffer(first.buffer);
      if (first.readerType === 'none') readableByteStreamControllerEnqueueDetachedPullIntoToQueue(c, first);
    }
    if (readableStreamHasDefaultReader(s)) {
      readableByteStreamControllerProcessReadRequestsUsingQueue(c);
      if (readableStreamGetNumReadRequests(s) === 0) {
        readableByteStreamControllerEnqueueChunkToQueue(c, transferredBuffer, byteOffset, byteLength);
      } else {
        if (c.pendingPullIntos.size() > 0) readableByteStreamControllerShiftPendingPullInto(c);
        var transferredView = new $Uint8Array(transferredBuffer, byteOffset, byteLength);
        readableStreamFulfillReadRequest(s, transferredView, false);
      }
    } else if (readableStreamHasBYOBReader(s)) {
      readableByteStreamControllerEnqueueChunkToQueue(c, transferredBuffer, byteOffset, byteLength);
      var filled = readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(c);
      for (var i = 0; i < filled.length; i++) readableByteStreamControllerCommitPullIntoDescriptor(s, filled[i]);
    } else {
      readableByteStreamControllerEnqueueChunkToQueue(c, transferredBuffer, byteOffset, byteLength);
    }
    readableByteStreamControllerCallPullIfNeeded(c);
  }
  function readableByteStreamControllerEnqueueChunkToQueue(c, buffer, byteOffset, byteLength) {
    c.queue.push({ buffer: buffer, byteOffset: byteOffset, byteLength: byteLength });
    c.queueTotalSize += byteLength;
  }
  function readableByteStreamControllerEnqueueClonedChunkToQueue(c, buffer, byteOffset, byteLength) {
    var clone;
    try {
      clone = call(abSlice, buffer, [byteOffset, byteOffset + byteLength]);
    } catch (e) {
      readableByteStreamControllerError(c, e);
      throw e;
    }
    readableByteStreamControllerEnqueueChunkToQueue(c, clone, 0, byteLength);
  }
  function readableByteStreamControllerEnqueueDetachedPullIntoToQueue(c, d) {
    if (d.bytesFilled > 0) {
      readableByteStreamControllerEnqueueClonedChunkToQueue(c, d.buffer, d.byteOffset, d.bytesFilled);
    }
    readableByteStreamControllerShiftPendingPullInto(c);
  }
  function readableByteStreamControllerFillPullIntoDescriptorFromQueue(c, d) {
    var maxBytesToCopy = Math.min(c.queueTotalSize, d.byteLength - d.bytesFilled);
    var maxBytesFilled = d.bytesFilled + maxBytesToCopy;
    var totalBytesToCopyRemaining = maxBytesToCopy;
    var ready = false;
    var remainderBytes = maxBytesFilled % d.elementSize;
    var maxAlignedBytes = maxBytesFilled - remainderBytes;
    if (maxAlignedBytes >= d.minimumFill) {
      totalBytesToCopyRemaining = maxAlignedBytes - d.bytesFilled;
      ready = true;
    }
    var queue = c.queue;
    while (totalBytesToCopyRemaining > 0) {
      var head = queue.peek();
      var bytesToCopy = Math.min(totalBytesToCopyRemaining, head.byteLength);
      var destStart = d.byteOffset + d.bytesFilled;
      copyBytes(d.buffer, destStart, head.buffer, head.byteOffset, bytesToCopy);
      if (head.byteLength === bytesToCopy) queue.shift();
      else { head.byteOffset += bytesToCopy; head.byteLength -= bytesToCopy; }
      c.queueTotalSize -= bytesToCopy;
      readableByteStreamControllerFillHeadPullIntoDescriptor(c, bytesToCopy, d);
      totalBytesToCopyRemaining -= bytesToCopy;
    }
    return ready;
  }
  function readableByteStreamControllerFillReadRequestFromQueue(c, readRequest) {
    var entry = c.queue.shift();
    c.queueTotalSize -= entry.byteLength;
    readableByteStreamControllerHandleQueueDrain(c);
    var view = new $Uint8Array(entry.buffer, entry.byteOffset, entry.byteLength);
    readRequest.chunk(view);
  }
  function readableByteStreamControllerGetBYOBRequest(c) {
    if (c.byobRequest === null && c.pendingPullIntos.size() > 0) {
      var first = c.pendingPullIntos.peek();
      var view = new $Uint8Array(first.buffer, first.byteOffset + first.bytesFilled,
        first.byteLength - first.bytesFilled);
      var obj = create(ReadableStreamBYOBRequest.prototype);
      var req = { obj: obj, controller: c, view: view };
      setSlot(BYOBREQ_SLOTS, obj, req);
      c.byobRequest = req;
    }
    return c.byobRequest;
  }
  function readableByteStreamControllerGetDesiredSize(c) {
    var state = c.stream.state;
    if (state === 'errored') return null;
    if (state === 'closed') return 0;
    return c.strategyHWM - c.queueTotalSize;
  }
  function readableByteStreamControllerHandleQueueDrain(c) {
    if (c.queueTotalSize === 0 && c.closeRequested) {
      readableByteStreamControllerClearAlgorithms(c);
      readableStreamClose(c.stream);
    } else {
      readableByteStreamControllerCallPullIfNeeded(c);
    }
  }
  function readableByteStreamControllerInvalidateBYOBRequest(c) {
    if (c.byobRequest === null) return;
    c.byobRequest.controller = undefined;
    c.byobRequest.view = null;
    c.byobRequest = null;
  }
  function readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(c) {
    var filled = [];
    while (c.pendingPullIntos.size() > 0) {
      if (c.queueTotalSize === 0) break;
      var d = c.pendingPullIntos.peek();
      if (readableByteStreamControllerFillPullIntoDescriptorFromQueue(c, d)) {
        readableByteStreamControllerShiftPendingPullInto(c);
        filled.push(d);
      }
    }
    return filled;
  }
  function readableByteStreamControllerProcessReadRequestsUsingQueue(c) {
    var reader = c.stream.reader;
    while (reader.readRequests.size() > 0) {
      if (c.queueTotalSize === 0) return;
      var readRequest = reader.readRequests.shift();
      readableByteStreamControllerFillReadRequestFromQueue(c, readRequest);
    }
  }
  function readableByteStreamControllerPullInto(c, info, min, readIntoRequest) {
    var s = c.stream;
    var elementSize = info.elementSize;
    var ctor = info.ctor;
    var minimumFill = min * elementSize;
    var byteOffset = info.byteOffset, byteLength = info.byteLength;
    var buffer;
    try {
      buffer = transferArrayBuffer(info.buffer);
    } catch (e) {
      readIntoRequest.error(e);
      return;
    }
    var d = {
      buffer: buffer, bufferByteLength: call(abByteLength, buffer, []), byteOffset: byteOffset,
      byteLength: byteLength, bytesFilled: 0, minimumFill: minimumFill, elementSize: elementSize,
      viewConstructor: ctor, readerType: 'byob'
    };
    if (c.pendingPullIntos.size() > 0) {
      c.pendingPullIntos.push(d);
      readableStreamAddReadIntoRequest(s, readIntoRequest);
      return;
    }
    if (s.state === 'closed') {
      readIntoRequest.close(new ctor(d.buffer, d.byteOffset, 0));
      return;
    }
    if (c.queueTotalSize > 0) {
      if (readableByteStreamControllerFillPullIntoDescriptorFromQueue(c, d)) {
        var filledView = readableByteStreamControllerConvertPullIntoDescriptor(d);
        readableByteStreamControllerHandleQueueDrain(c);
        readIntoRequest.chunk(filledView);
        return;
      }
      if (c.closeRequested) {
        var e = new $TypeError('Insufficient bytes to fill elements in the given buffer');
        readableByteStreamControllerError(c, e);
        readIntoRequest.error(e);
        return;
      }
    }
    c.pendingPullIntos.push(d);
    readableStreamAddReadIntoRequest(s, readIntoRequest);
    readableByteStreamControllerCallPullIfNeeded(c);
  }
  function readableByteStreamControllerRespond(c, bytesWritten) {
    var first = c.pendingPullIntos.peek();
    var state = c.stream.state;
    if (state === 'closed') {
      if (bytesWritten !== 0) throw new $TypeError('bytesWritten must be 0 when calling respond() on a closed stream');
    } else {
      if (bytesWritten === 0) throw new $TypeError('bytesWritten must be greater than 0 when calling respond() on a readable stream');
      if (first.bytesFilled + bytesWritten > first.byteLength) throw new $RangeError('bytesWritten out of range');
    }
    first.buffer = transferArrayBuffer(first.buffer);
    readableByteStreamControllerRespondInternal(c, bytesWritten);
  }
  function readableByteStreamControllerRespondInClosedState(c, first) {
    if (first.readerType === 'none') readableByteStreamControllerShiftPendingPullInto(c);
    var s = c.stream;
    if (readableStreamHasBYOBReader(s)) {
      var filled = [];
      while (filled.length < readableStreamGetNumReadIntoRequests(s)) {
        filled.push(readableByteStreamControllerShiftPendingPullInto(c));
      }
      for (var i = 0; i < filled.length; i++) readableByteStreamControllerCommitPullIntoDescriptor(s, filled[i]);
    }
  }
  function readableByteStreamControllerRespondInReadableState(c, bytesWritten, d) {
    readableByteStreamControllerFillHeadPullIntoDescriptor(c, bytesWritten, d);
    var filled, i;
    if (d.readerType === 'none') {
      readableByteStreamControllerEnqueueDetachedPullIntoToQueue(c, d);
      filled = readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(c);
      for (i = 0; i < filled.length; i++) readableByteStreamControllerCommitPullIntoDescriptor(c.stream, filled[i]);
      return;
    }
    if (d.bytesFilled < d.minimumFill) return;
    readableByteStreamControllerShiftPendingPullInto(c);
    var remainderSize = d.bytesFilled % d.elementSize;
    if (remainderSize > 0) {
      var end = d.byteOffset + d.bytesFilled;
      readableByteStreamControllerEnqueueClonedChunkToQueue(c, d.buffer, end - remainderSize, remainderSize);
    }
    d.bytesFilled -= remainderSize;
    filled = readableByteStreamControllerProcessPullIntoDescriptorsUsingQueue(c);
    readableByteStreamControllerCommitPullIntoDescriptor(c.stream, d);
    for (i = 0; i < filled.length; i++) readableByteStreamControllerCommitPullIntoDescriptor(c.stream, filled[i]);
  }
  function readableByteStreamControllerRespondInternal(c, bytesWritten) {
    var first = c.pendingPullIntos.peek();
    readableByteStreamControllerInvalidateBYOBRequest(c);
    if (c.stream.state === 'closed') readableByteStreamControllerRespondInClosedState(c, first);
    else readableByteStreamControllerRespondInReadableState(c, bytesWritten, first);
    readableByteStreamControllerCallPullIfNeeded(c);
  }
  function readableByteStreamControllerRespondWithNewView(c, info) {
    var first = c.pendingPullIntos.peek();
    var state = c.stream.state;
    if (state === 'closed') {
      if (info.byteLength !== 0) throw new $TypeError("The view's length must be 0 when calling respondWithNewView() on a closed stream");
    } else if (info.byteLength === 0) {
      throw new $TypeError("The view's length must be greater than 0 when calling respondWithNewView() on a readable stream");
    }
    if (first.byteOffset + first.bytesFilled !== info.byteOffset) {
      throw new $RangeError('The region specified by view does not match byobRequest');
    }
    if (first.bufferByteLength !== call(abByteLength, info.buffer, [])) {
      throw new $RangeError('The buffer of view has different capacity than byobRequest');
    }
    if (first.bytesFilled + info.byteLength > first.byteLength) {
      throw new $RangeError('The region specified by view is larger than byobRequest');
    }
    var viewByteLength = info.byteLength;
    first.buffer = transferArrayBuffer(info.buffer);
    readableByteStreamControllerRespondInternal(c, viewByteLength);
  }
  function readableByteStreamControllerShiftPendingPullInto(c) {
    return c.pendingPullIntos.shift();
  }
  function readableByteStreamControllerShouldCallPull(c) {
    var s = c.stream;
    if (s.state !== 'readable') return false;
    if (c.closeRequested) return false;
    if (!c.started) return false;
    if (readableStreamHasDefaultReader(s) && readableStreamGetNumReadRequests(s) > 0) return true;
    if (readableStreamHasBYOBReader(s) && readableStreamGetNumReadIntoRequests(s) > 0) return true;
    return readableByteStreamControllerGetDesiredSize(c) > 0;
  }
  function readableByteStreamControllerFillHeadPullIntoDescriptor(c, size, d) {
    d.bytesFilled += size;
  }
  function readableByteStreamControllerError(c, e) {
    var s = c.stream;
    if (s.state !== 'readable') return;
    readableByteStreamControllerClearPendingPullIntos(c);
    resetQueue(c);
    readableByteStreamControllerClearAlgorithms(c);
    readableStreamError(s, e);
  }
  function readableByteStreamControllerPullSteps(c, readRequest) {
    var s = c.stream;
    if (c.queueTotalSize > 0) {
      readableByteStreamControllerFillReadRequestFromQueue(c, readRequest);
      return;
    }
    var autoAllocateChunkSize = c.autoAllocateChunkSize;
    if (autoAllocateChunkSize !== undefined) {
      var buffer;
      try { buffer = new $ArrayBuffer(autoAllocateChunkSize); } catch (e) { readRequest.error(e); return; }
      c.pendingPullIntos.push({
        buffer: buffer, bufferByteLength: autoAllocateChunkSize, byteOffset: 0,
        byteLength: autoAllocateChunkSize, bytesFilled: 0, minimumFill: 1, elementSize: 1,
        viewConstructor: $Uint8Array, readerType: 'default'
      });
    }
    readableStreamAddReadRequest(s, readRequest);
    readableByteStreamControllerCallPullIfNeeded(c);
  }
  function setUpReadableByteStreamController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm, hwm, autoAllocateChunkSize) {
    c.stream = s;
    c.pullAgain = false; c.pulling = false;
    c.byobRequest = null;
    resetQueue(c);
    c.closeRequested = false; c.started = false;
    c.strategyHWM = hwm;
    c.pullAlgorithm = pullAlgorithm;
    c.cancelAlgorithm = cancelAlgorithm;
    c.autoAllocateChunkSize = autoAllocateChunkSize;
    c.pendingPullIntos = new Queue();
    s.controller = c;
    var startResult = startAlgorithm();
    uponPromise(resolvedWith(startResult), function () {
      c.started = true;
      readableByteStreamControllerCallPullIfNeeded(c);
    }, function (r) {
      readableByteStreamControllerError(c, r);
    });
  }
  function setUpReadableByteStreamControllerFromUnderlyingSource(s, source, dict, hwm) {
    var c = newByteControllerRecord();
    var start = dict.start, pull = dict.pull, cancel = dict.cancel;
    var startAlgorithm = start ? function () { return call(start, source, [c.obj]); } : noop;
    var pullAlgorithm = pull ? function () { return promiseCall(pull, source, [c.obj]); }
      : function () { return resolvedWith(undefined); };
    var cancelAlgorithm = cancel ? function (reason) { return promiseCall(cancel, source, [reason]); }
      : function () { return resolvedWith(undefined); };
    var autoAllocateChunkSize = dict.autoAllocateChunkSize;
    if (autoAllocateChunkSize === 0) throw new $TypeError('autoAllocateChunkSize must be greater than 0');
    setUpReadableByteStreamController(s, c, startAlgorithm, pullAlgorithm, cancelAlgorithm, hwm, autoAllocateChunkSize);
  }

  // --- tee (§4.9.1) ------------------------------------------------------------
  function readableStreamTee(s, cloneForBranch2) {
    if (s.controller.byte) return readableByteStreamTee(s);
    return readableStreamDefaultTee(s, cloneForBranch2);
  }
  function readableStreamDefaultTee(s, cloneForBranch2) {
    var reader = acquireReadableStreamDefaultReader(s);
    var reading = false, readAgain = false, canceled1 = false, canceled2 = false;
    var reason1, reason2, branch1, branch2;
    var cancelPromise = newDeferred();
    function pullAlgorithm() {
      if (reading) { readAgain = true; return resolvedWith(undefined); }
      reading = true;
      readableStreamDefaultReaderRead(reader, {
        chunk: function (chunk) {
          queueMicrotask(function () {
            readAgain = false;
            var chunk1 = chunk, chunk2 = chunk;
            if (!canceled2 && cloneForBranch2) {
              try { chunk2 = g.structuredClone(chunk2); } catch (e) {
                readableStreamDefaultControllerError(branch1.controller, e);
                readableStreamDefaultControllerError(branch2.controller, e);
                cancelPromise.resolve(readableStreamCancel(s, e));
                return;
              }
            }
            if (!canceled1) readableStreamDefaultControllerEnqueue(branch1.controller, chunk1);
            if (!canceled2) readableStreamDefaultControllerEnqueue(branch2.controller, chunk2);
            reading = false;
            if (readAgain) pullAlgorithm();
          });
        },
        close: function () {
          reading = false;
          if (!canceled1) readableStreamDefaultControllerClose(branch1.controller);
          if (!canceled2) readableStreamDefaultControllerClose(branch2.controller);
          if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
        },
        error: function () { reading = false; }
      });
      return resolvedWith(undefined);
    }
    function cancel1Algorithm(reason) {
      canceled1 = true;
      reason1 = reason;
      if (canceled2) cancelPromise.resolve(readableStreamCancel(s, [reason1, reason2]));
      return cancelPromise.promise;
    }
    function cancel2Algorithm(reason) {
      canceled2 = true;
      reason2 = reason;
      if (canceled1) cancelPromise.resolve(readableStreamCancel(s, [reason1, reason2]));
      return cancelPromise.promise;
    }
    branch1 = createReadableStream(noop, pullAlgorithm, cancel1Algorithm);
    branch2 = createReadableStream(noop, pullAlgorithm, cancel2Algorithm);
    uponRejection(reader.closed.promise, function (r) {
      readableStreamDefaultControllerError(branch1.controller, r);
      readableStreamDefaultControllerError(branch2.controller, r);
      if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
    });
    return [branch1, branch2];
  }
  function readableByteStreamTee(s) {
    var reader = acquireReadableStreamDefaultReader(s);
    var reading = false, readAgainForBranch1 = false, readAgainForBranch2 = false;
    var canceled1 = false, canceled2 = false, reason1, reason2, branch1, branch2;
    var cancelPromise = newDeferred();
    function forwardReaderError(thisReader) {
      uponRejection(thisReader.closed.promise, function (r) {
        if (thisReader !== reader) return;
        readableByteStreamControllerError(branch1.controller, r);
        readableByteStreamControllerError(branch2.controller, r);
        if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
      });
    }
    function pullWithDefaultReader() {
      if (reader.byob) {
        readableStreamBYOBReaderRelease(reader);
        reader = acquireReadableStreamDefaultReader(s);
        forwardReaderError(reader);
      }
      readableStreamDefaultReaderRead(reader, {
        chunk: function (chunk) {
          queueMicrotask(function () {
            readAgainForBranch1 = false;
            readAgainForBranch2 = false;
            var chunk1 = chunk, chunk2 = chunk;
            if (!canceled1 && !canceled2) {
              try { chunk2 = cloneAsUint8Array(chunk); } catch (e) {
                readableByteStreamControllerError(branch1.controller, e);
                readableByteStreamControllerError(branch2.controller, e);
                cancelPromise.resolve(readableStreamCancel(s, e));
                return;
              }
            }
            if (!canceled1) readableByteStreamControllerEnqueue(branch1.controller, viewInfo(chunk1));
            if (!canceled2) readableByteStreamControllerEnqueue(branch2.controller, viewInfo(chunk2));
            reading = false;
            if (readAgainForBranch1) pull1Algorithm();
            else if (readAgainForBranch2) pull2Algorithm();
          });
        },
        close: function () {
          reading = false;
          if (!canceled1) readableByteStreamControllerClose(branch1.controller);
          if (!canceled2) readableByteStreamControllerClose(branch2.controller);
          if (branch1.controller.pendingPullIntos.size() > 0) readableByteStreamControllerRespond(branch1.controller, 0);
          if (branch2.controller.pendingPullIntos.size() > 0) readableByteStreamControllerRespond(branch2.controller, 0);
          if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
        },
        error: function () { reading = false; }
      });
    }
    function pullWithBYOBReader(view, forBranch2) {
      if (!reader.byob) {
        readableStreamDefaultReaderRelease(reader);
        reader = acquireReadableStreamBYOBReader(s);
        forwardReaderError(reader);
      }
      var byobBranch = forBranch2 ? branch2 : branch1;
      var otherBranch = forBranch2 ? branch1 : branch2;
      readableStreamBYOBReaderRead(reader, viewInfo(view), 1, {
        chunk: function (chunk) {
          queueMicrotask(function () {
            readAgainForBranch1 = false;
            readAgainForBranch2 = false;
            var byobCanceled = forBranch2 ? canceled2 : canceled1;
            var otherCanceled = forBranch2 ? canceled1 : canceled2;
            if (!otherCanceled) {
              var cloned;
              try { cloned = cloneAsUint8Array(chunk); } catch (e) {
                readableByteStreamControllerError(byobBranch.controller, e);
                readableByteStreamControllerError(otherBranch.controller, e);
                cancelPromise.resolve(readableStreamCancel(s, e));
                return;
              }
              if (!byobCanceled) readableByteStreamControllerRespondWithNewView(byobBranch.controller, viewInfo(chunk));
              readableByteStreamControllerEnqueue(otherBranch.controller, viewInfo(cloned));
            } else if (!byobCanceled) {
              readableByteStreamControllerRespondWithNewView(byobBranch.controller, viewInfo(chunk));
            }
            reading = false;
            if (readAgainForBranch1) pull1Algorithm();
            else if (readAgainForBranch2) pull2Algorithm();
          });
        },
        close: function (chunk) {
          reading = false;
          var byobCanceled = forBranch2 ? canceled2 : canceled1;
          var otherCanceled = forBranch2 ? canceled1 : canceled2;
          if (!byobCanceled) readableByteStreamControllerClose(byobBranch.controller);
          if (!otherCanceled) readableByteStreamControllerClose(otherBranch.controller);
          if (chunk !== undefined) {
            if (!byobCanceled) readableByteStreamControllerRespondWithNewView(byobBranch.controller, viewInfo(chunk));
            if (!otherCanceled && otherBranch.controller.pendingPullIntos.size() > 0) {
              readableByteStreamControllerRespond(otherBranch.controller, 0);
            }
          }
          if (!byobCanceled || !otherCanceled) cancelPromise.resolve(undefined);
        },
        error: function () { reading = false; }
      });
    }
    function pull1Algorithm() {
      if (reading) { readAgainForBranch1 = true; return resolvedWith(undefined); }
      reading = true;
      var req = readableByteStreamControllerGetBYOBRequest(branch1.controller);
      if (req === null) pullWithDefaultReader();
      else pullWithBYOBReader(req.view, false);
      return resolvedWith(undefined);
    }
    function pull2Algorithm() {
      if (reading) { readAgainForBranch2 = true; return resolvedWith(undefined); }
      reading = true;
      var req = readableByteStreamControllerGetBYOBRequest(branch2.controller);
      if (req === null) pullWithDefaultReader();
      else pullWithBYOBReader(req.view, true);
      return resolvedWith(undefined);
    }
    function cancel1Algorithm(reason) {
      canceled1 = true;
      reason1 = reason;
      if (canceled2) cancelPromise.resolve(readableStreamCancel(s, [reason1, reason2]));
      return cancelPromise.promise;
    }
    function cancel2Algorithm(reason) {
      canceled2 = true;
      reason2 = reason;
      if (canceled1) cancelPromise.resolve(readableStreamCancel(s, [reason1, reason2]));
      return cancelPromise.promise;
    }
    branch1 = createReadableByteStream(noop, pull1Algorithm, cancel1Algorithm);
    branch2 = createReadableByteStream(noop, pull2Algorithm, cancel2Algorithm);
    forwardReaderError(reader);
    return [branch1, branch2];
  }

  // --- pipeTo (§4.9.1 ReadableStreamPipeTo) -------------------------------------
  function readableStreamPipeTo(source, dest, preventClose, preventAbort, preventCancel, signal) {
    var reader = acquireReadableStreamDefaultReader(source);
    var writer = acquireWritableStreamDefaultWriter(dest);
    source.disturbed = true;
    var shuttingDown = false;
    var currentWrite = resolvedWith(undefined);
    var result = newDeferred();
    var abortAlgorithm;
    if (signal !== undefined) {
      abortAlgorithm = function () {
        var error = signal.reason;
        var actions = [];
        if (!preventAbort) {
          actions.push(function () {
            if (dest.state === 'writable') return writableStreamAbort(dest, error);
            return resolvedWith(undefined);
          });
        }
        if (!preventCancel) {
          actions.push(function () {
            if (source.state === 'readable') return readableStreamCancel(source, error);
            return resolvedWith(undefined);
          });
        }
        shutdownWithAction(function () {
          return $Promise.all(actions.map(function (a) { return a(); }));
        }, true, error);
      };
      if (signal.aborted) {
        abortAlgorithm();
        return result.promise;
      }
      signal.addEventListener('abort', abortAlgorithm);
    }

    function pipeLoop() {
      return new $Promise(function (resolveLoop, rejectLoop) {
        function next(done) {
          if (done) resolveLoop();
          else call(promiseThen, pipeStep(), [next, rejectLoop]);
        }
        next(false);
      });
    }
    function pipeStep() {
      if (shuttingDown) return resolvedWith(true);
      return transformPromise(writer.ready.promise, function () {
        return new $Promise(function (resolveRead, rejectRead) {
          readableStreamDefaultReaderRead(reader, {
            chunk: function (chunk) {
              // Never run the sink's write synchronously from the source's
              // enqueue() (whatwg/streams#1243).
              queueMicrotask(function () {
                currentWrite = transformPromise(writableStreamDefaultWriterWrite(writer, chunk), undefined, noop);
                resolveRead(false);
              });
            },
            close: function () { resolveRead(true); },
            error: rejectRead
          });
        });
      });
    }
    function isOrBecomesErrored(stream, promise, action) {
      if (stream.state === 'errored') action(stream.storedError);
      else uponRejection(promise, action);
    }
    function isOrBecomesClosed(stream, promise, action) {
      if (stream.state === 'closed') action();
      else uponFulfillment(promise, action);
    }
    function waitForWritesToFinish() {
      var oldCurrentWrite = currentWrite;
      return transformPromise(currentWrite, function () {
        return oldCurrentWrite !== currentWrite ? waitForWritesToFinish() : undefined;
      });
    }
    function shutdownWithAction(action, originalIsError, originalError) {
      if (shuttingDown) return;
      shuttingDown = true;
      if (dest.state === 'writable' && !writableStreamCloseQueuedOrInFlight(dest)) {
        uponFulfillment(waitForWritesToFinish(), doTheRest);
      } else {
        doTheRest();
      }
      function doTheRest() {
        uponPromise(action(), function () { finalize(originalIsError, originalError); },
          function (newError) { finalize(true, newError); });
      }
    }
    function shutdown(isError, error) {
      if (shuttingDown) return;
      shuttingDown = true;
      if (dest.state === 'writable' && !writableStreamCloseQueuedOrInFlight(dest)) {
        uponFulfillment(waitForWritesToFinish(), function () { finalize(isError, error); });
      } else {
        finalize(isError, error);
      }
    }
    function finalize(isError, error) {
      writableStreamDefaultWriterRelease(writer);
      readableStreamReaderGenericRelease(reader);
      readableStreamDefaultReaderErrorReadRequests(reader, new $TypeError('The reader was released'));
      if (signal !== undefined) signal.removeEventListener('abort', abortAlgorithm);
      if (isError) result.reject(error);
      else result.resolve(undefined);
    }

    isOrBecomesErrored(source, reader.closed.promise, function (storedError) {
      if (!preventAbort) {
        shutdownWithAction(function () { return writableStreamAbort(dest, storedError); }, true, storedError);
      } else {
        shutdown(true, storedError);
      }
    });
    isOrBecomesErrored(dest, writer.closed.promise, function (storedError) {
      if (!preventCancel) {
        shutdownWithAction(function () { return readableStreamCancel(source, storedError); }, true, storedError);
      } else {
        shutdown(true, storedError);
      }
    });
    isOrBecomesClosed(source, reader.closed.promise, function () {
      if (!preventClose) {
        shutdownWithAction(function () { return writableStreamDefaultWriterCloseWithErrorPropagation(writer); });
      } else {
        shutdown();
      }
    });
    if (writableStreamCloseQueuedOrInFlight(dest) || dest.state === 'closed') {
      var destClosed = new $TypeError('the destination writable stream closed before all data could be piped to it');
      if (!preventCancel) {
        shutdownWithAction(function () { return readableStreamCancel(source, destClosed); }, true, destClosed);
      } else {
        shutdown(true, destClosed);
      }
    }
    setHandled(pipeLoop());
    return result.promise;
  }

  // =========================================================================
  // WritableStream
  // =========================================================================
  function wsOf(o, what) {
    var s = getSlot(WS_SLOTS, o);
    if (!s) throw new $TypeError((what || 'this') + ' is not a WritableStream');
    return s;
  }
  function newWritableRecord(obj) {
    var s = {
      obj: obj, state: 'writable', storedError: undefined, writer: undefined, controller: undefined,
      inFlightWriteRequest: undefined, closeRequest: undefined, inFlightCloseRequest: undefined,
      pendingAbortRequest: undefined, writeRequests: new Queue(), backpressure: false
    };
    setSlot(WS_SLOTS, obj, s);
    return s;
  }
  class WritableStream {
    constructor(underlyingSink, strategy) {
      var strategyDict = convertQueuingStrategy(strategy);
      if (underlyingSink === undefined) underlyingSink = null;
      else if (!isObject(underlyingSink)) throw new $TypeError('underlyingSink must be an object');
      var sink = convertUnderlyingSink(underlyingSink);
      if (sink.type !== undefined) throw new $RangeError('Invalid type is specified');
      var s = newWritableRecord(this);
      var size = extractSizeAlgorithm(strategyDict);
      var hwm = extractHighWaterMark(strategyDict, 1);
      setUpWritableStreamDefaultControllerFromUnderlyingSink(s, underlyingSink, sink, hwm, size);
    }
    get locked() { return isWritableStreamLocked(wsOf(this)); }
    abort(reason) {
      var s = getSlot(WS_SLOTS, this);
      if (!s) return rejectedWith(new $TypeError('this is not a WritableStream'));
      if (isWritableStreamLocked(s)) return rejectedWith(new $TypeError('Cannot abort a locked WritableStream'));
      return writableStreamAbort(s, reason);
    }
    close() {
      var s = getSlot(WS_SLOTS, this);
      if (!s) return rejectedWith(new $TypeError('this is not a WritableStream'));
      if (isWritableStreamLocked(s)) return rejectedWith(new $TypeError('Cannot close a locked WritableStream'));
      if (writableStreamCloseQueuedOrInFlight(s)) {
        return rejectedWith(new $TypeError('Cannot close a WritableStream that is closing'));
      }
      return writableStreamClose(s);
    }
    getWriter() { return acquireWritableStreamDefaultWriter(wsOf(this)).obj; }
  }
  webidl(WritableStream, 'WritableStream', { constructor: 0, abort: 0, close: 0, getWriter: 0 });

  function convertUnderlyingSink(sink) {
    var d = sink === null ? {} : sink;
    var out = {};
    out.abort = callbackMember(d, 'abort', 'underlyingSink');
    out.close = callbackMember(d, 'close', 'underlyingSink');
    out.start = callbackMember(d, 'start', 'underlyingSink');
    out.type = d.type;
    out.write = callbackMember(d, 'write', 'underlyingSink');
    return out;
  }

  class WritableStreamDefaultWriter {
    constructor(stream) {
      var s = wsOf(stream, 'stream');
      var w = { obj: this, stream: undefined, ready: undefined, closed: undefined };
      setSlot(WSW_SLOTS, this, w);
      setUpWritableStreamDefaultWriter(w, s);
    }
    get closed() {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) return rejectedWith(new $TypeError('this is not a WritableStreamDefaultWriter'));
      return w.closed.promise;
    }
    get desiredSize() {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) throw new $TypeError('this is not a WritableStreamDefaultWriter');
      if (w.stream === undefined) throw new $TypeError('The writer has been released');
      return writableStreamDefaultWriterGetDesiredSize(w);
    }
    get ready() {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) return rejectedWith(new $TypeError('this is not a WritableStreamDefaultWriter'));
      return w.ready.promise;
    }
    abort(reason) {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) return rejectedWith(new $TypeError('this is not a WritableStreamDefaultWriter'));
      if (w.stream === undefined) return rejectedWith(new $TypeError('The writer has been released'));
      return writableStreamAbort(w.stream, reason);
    }
    close() {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) return rejectedWith(new $TypeError('this is not a WritableStreamDefaultWriter'));
      var s = w.stream;
      if (s === undefined) return rejectedWith(new $TypeError('The writer has been released'));
      if (writableStreamCloseQueuedOrInFlight(s)) {
        return rejectedWith(new $TypeError('Cannot close a WritableStream that is closing'));
      }
      return writableStreamClose(s);
    }
    releaseLock() {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) throw new $TypeError('this is not a WritableStreamDefaultWriter');
      if (w.stream === undefined) return;
      writableStreamDefaultWriterRelease(w);
    }
    write(chunk) {
      var w = getSlot(WSW_SLOTS, this);
      if (!w) return rejectedWith(new $TypeError('this is not a WritableStreamDefaultWriter'));
      if (w.stream === undefined) return rejectedWith(new $TypeError('The writer has been released'));
      return writableStreamDefaultWriterWrite(w, chunk);
    }
  }
  webidl(WritableStreamDefaultWriter, 'WritableStreamDefaultWriter',
    { constructor: 1, abort: 0, close: 0, releaseLock: 0, write: 0 });

  function WritableStreamDefaultController() { illegal(); }
  WritableStreamDefaultController.prototype = {
    constructor: WritableStreamDefaultController,
    get signal() { return wsdcOf(this).abortController.signal; },
    error: function error(e) {
      var c = wsdcOf(this);
      if (c.stream.state !== 'writable') return;
      writableStreamDefaultControllerError(c, e);
    }
  };
  webidl(WritableStreamDefaultController, 'WritableStreamDefaultController', { constructor: 0, error: 0 });
  function wsdcOf(o) {
    var c = getSlot(WSDC_SLOTS, o);
    if (!c) throw new $TypeError('this is not a WritableStreamDefaultController');
    return c;
  }

  // --- WritableStream abstract operations (§5.5) ---------------------------------
  function acquireWritableStreamDefaultWriter(s) {
    var obj = create(WritableStreamDefaultWriter.prototype);
    var w = { obj: obj, stream: undefined, ready: undefined, closed: undefined };
    setSlot(WSW_SLOTS, obj, w);
    setUpWritableStreamDefaultWriter(w, s);
    return w;
  }
  function createWritableStream(startAlgorithm, writeAlgorithm, closeAlgorithm, abortAlgorithm, hwm, sizeAlgorithm) {
    var s = newWritableRecord(create(WritableStream.prototype));
    var c = newWritableControllerRecord();
    setUpWritableStreamDefaultController(s, c, startAlgorithm, writeAlgorithm, closeAlgorithm,
      abortAlgorithm, hwm, sizeAlgorithm);
    return s;
  }
  function isWritableStreamLocked(s) { return s.writer !== undefined; }
  function writableStreamAbort(s, reason) {
    if (s.state === 'closed' || s.state === 'errored') return resolvedWith(undefined);
    s.controller.abortController.abort(reason);
    var state = s.state;
    if (state === 'closed' || state === 'errored') return resolvedWith(undefined);
    if (s.pendingAbortRequest !== undefined) return s.pendingAbortRequest.deferred.promise;
    var wasAlreadyErroring = false;
    if (state === 'erroring') {
      wasAlreadyErroring = true;
      reason = undefined;
    }
    var d = newDeferred();
    s.pendingAbortRequest = { deferred: d, reason: reason, wasAlreadyErroring: wasAlreadyErroring };
    if (!wasAlreadyErroring) writableStreamStartErroring(s, reason);
    return d.promise;
  }
  function writableStreamClose(s) {
    var state = s.state;
    if (state === 'closed' || state === 'errored') {
      return rejectedWith(new $TypeError('The stream is not in the writable state and cannot be closed'));
    }
    var d = newDeferred();
    s.closeRequest = d;
    var writer = s.writer;
    if (writer !== undefined && s.backpressure && state === 'writable') writer.ready.resolve(undefined);
    writableStreamDefaultControllerClose(s.controller);
    return d.promise;
  }
  function writableStreamAddWriteRequest(s) {
    var d = newDeferred();
    s.writeRequests.push(d);
    return d.promise;
  }
  function writableStreamDealWithRejection(s, error) {
    if (s.state === 'writable') {
      writableStreamStartErroring(s, error);
      return;
    }
    writableStreamFinishErroring(s);
  }
  function writableStreamFinishErroring(s) {
    s.state = 'errored';
    resetQueue(s.controller);
    var storedError = s.storedError;
    var reqs = s.writeRequests.drain();
    for (var i = 0; i < reqs.length; i++) reqs[i].reject(storedError);
    if (s.pendingAbortRequest === undefined) {
      writableStreamRejectCloseAndClosedPromiseIfNeeded(s);
      return;
    }
    var abortRequest = s.pendingAbortRequest;
    s.pendingAbortRequest = undefined;
    if (abortRequest.wasAlreadyErroring) {
      abortRequest.deferred.reject(storedError);
      writableStreamRejectCloseAndClosedPromiseIfNeeded(s);
      return;
    }
    var c = s.controller;
    var promise = c.abortAlgorithm(abortRequest.reason);
    writableStreamDefaultControllerClearAlgorithms(c);
    uponPromise(promise, function () {
      abortRequest.deferred.resolve(undefined);
      writableStreamRejectCloseAndClosedPromiseIfNeeded(s);
    }, function (reason) {
      abortRequest.deferred.reject(reason);
      writableStreamRejectCloseAndClosedPromiseIfNeeded(s);
    });
  }
  function writableStreamFinishInFlightClose(s) {
    s.inFlightCloseRequest.resolve(undefined);
    s.inFlightCloseRequest = undefined;
    if (s.state === 'erroring') {
      s.storedError = undefined;
      if (s.pendingAbortRequest !== undefined) {
        s.pendingAbortRequest.deferred.resolve(undefined);
        s.pendingAbortRequest = undefined;
      }
    }
    s.state = 'closed';
    var writer = s.writer;
    if (writer !== undefined) writer.closed.resolve(undefined);
  }
  function writableStreamFinishInFlightCloseWithError(s, error) {
    s.inFlightCloseRequest.reject(error);
    s.inFlightCloseRequest = undefined;
    if (s.pendingAbortRequest !== undefined) {
      s.pendingAbortRequest.deferred.reject(error);
      s.pendingAbortRequest = undefined;
    }
    writableStreamDealWithRejection(s, error);
  }
  function writableStreamFinishInFlightWrite(s) {
    s.inFlightWriteRequest.resolve(undefined);
    s.inFlightWriteRequest = undefined;
  }
  function writableStreamFinishInFlightWriteWithError(s, error) {
    s.inFlightWriteRequest.reject(error);
    s.inFlightWriteRequest = undefined;
    writableStreamDealWithRejection(s, error);
  }
  function writableStreamHasOperationMarkedInFlight(s) {
    return s.inFlightWriteRequest !== undefined || s.inFlightCloseRequest !== undefined;
  }
  function writableStreamMarkCloseRequestInFlight(s) {
    s.inFlightCloseRequest = s.closeRequest;
    s.closeRequest = undefined;
  }
  function writableStreamMarkFirstWriteRequestInFlight(s) {
    s.inFlightWriteRequest = s.writeRequests.shift();
  }
  function writableStreamRejectCloseAndClosedPromiseIfNeeded(s) {
    if (s.closeRequest !== undefined) {
      s.closeRequest.reject(s.storedError);
      s.closeRequest = undefined;
    }
    var writer = s.writer;
    if (writer !== undefined) {
      writer.closed.reject(s.storedError);
      setHandled(writer.closed.promise);
    }
  }
  function writableStreamStartErroring(s, reason) {
    var c = s.controller;
    s.state = 'erroring';
    s.storedError = reason;
    var writer = s.writer;
    if (writer !== undefined) writableStreamDefaultWriterEnsureReadyPromiseRejected(writer, reason);
    if (!writableStreamHasOperationMarkedInFlight(s) && c.started) writableStreamFinishErroring(s);
  }
  function writableStreamUpdateBackpressure(s, backpressure) {
    var writer = s.writer;
    if (writer !== undefined && backpressure !== s.backpressure) {
      if (backpressure) writer.ready = newDeferred();
      else writer.ready.resolve(undefined);
    }
    s.backpressure = backpressure;
  }
  function writableStreamCloseQueuedOrInFlight(s) {
    return s.closeRequest !== undefined || s.inFlightCloseRequest !== undefined;
  }

  // Writers (§5.5.4).
  function setUpWritableStreamDefaultWriter(w, s) {
    if (isWritableStreamLocked(s)) throw new $TypeError('WritableStream is locked');
    w.stream = s;
    s.writer = w;
    var state = s.state;
    if (state === 'writable') {
      if (!writableStreamCloseQueuedOrInFlight(s) && s.backpressure) w.ready = newDeferred();
      else w.ready = resolvedDeferred(undefined);
      w.closed = newDeferred();
    } else if (state === 'erroring') {
      w.ready = rejectedDeferred(s.storedError);
      w.closed = newDeferred();
    } else if (state === 'closed') {
      w.ready = resolvedDeferred(undefined);
      w.closed = resolvedDeferred(undefined);
    } else {
      w.ready = rejectedDeferred(s.storedError);
      w.closed = rejectedDeferred(s.storedError);
    }
  }
  function writableStreamDefaultWriterCloseWithErrorPropagation(w) {
    var s = w.stream;
    var state = s.state;
    if (writableStreamCloseQueuedOrInFlight(s) || state === 'closed') return resolvedWith(undefined);
    if (state === 'errored') return rejectedWith(s.storedError);
    return writableStreamClose(s);
  }
  function writableStreamDefaultWriterEnsureClosedPromiseRejected(w, error) {
    if (w.closed.state === 'pending') w.closed.reject(error);
    else w.closed = rejectedDeferred(error);
    setHandled(w.closed.promise);
  }
  function writableStreamDefaultWriterEnsureReadyPromiseRejected(w, error) {
    if (w.ready.state === 'pending') w.ready.reject(error);
    else w.ready = rejectedDeferred(error);
    setHandled(w.ready.promise);
  }
  function writableStreamDefaultWriterGetDesiredSize(w) {
    var s = w.stream;
    var state = s.state;
    if (state === 'errored' || state === 'erroring') return null;
    if (state === 'closed') return 0;
    return writableStreamDefaultControllerGetDesiredSize(s.controller);
  }
  function writableStreamDefaultWriterRelease(w) {
    var s = w.stream;
    var releasedError = new $TypeError('The writer was released');
    writableStreamDefaultWriterEnsureReadyPromiseRejected(w, releasedError);
    writableStreamDefaultWriterEnsureClosedPromiseRejected(w, releasedError);
    s.writer = undefined;
    w.stream = undefined;
  }
  function writableStreamDefaultWriterWrite(w, chunk) {
    var s = w.stream;
    var c = s.controller;
    var chunkSize = writableStreamDefaultControllerGetChunkSize(c, chunk);
    if (s !== w.stream) return rejectedWith(new $TypeError('The writer was released'));
    var state = s.state;
    if (state === 'errored') return rejectedWith(s.storedError);
    if (writableStreamCloseQueuedOrInFlight(s) || state === 'closed') {
      return rejectedWith(new $TypeError('The stream is closing or closed and cannot be written to'));
    }
    if (state === 'erroring') return rejectedWith(s.storedError);
    var promise = writableStreamAddWriteRequest(s);
    writableStreamDefaultControllerWrite(c, chunk, chunkSize);
    return promise;
  }

  // Controllers (§5.5.5).
  var CLOSE_SENTINEL = {};
  function newWritableControllerRecord() {
    var obj = create(WritableStreamDefaultController.prototype);
    var c = {
      obj: obj, stream: undefined, queue: undefined, queueTotalSize: 0, abortController: undefined,
      started: false, strategySizeAlgorithm: undefined, strategyHWM: 0,
      writeAlgorithm: undefined, closeAlgorithm: undefined, abortAlgorithm: undefined
    };
    setSlot(WSDC_SLOTS, obj, c);
    return c;
  }
  function setUpWritableStreamDefaultController(s, c, startAlgorithm, writeAlgorithm, closeAlgorithm, abortAlgorithm, hwm, sizeAlgorithm) {
    c.stream = s;
    s.controller = c;
    resetQueue(c);
    c.abortController = abortController();
    c.started = false;
    c.strategySizeAlgorithm = sizeAlgorithm;
    c.strategyHWM = hwm;
    c.writeAlgorithm = writeAlgorithm;
    c.closeAlgorithm = closeAlgorithm;
    c.abortAlgorithm = abortAlgorithm;
    writableStreamUpdateBackpressure(s, writableStreamDefaultControllerGetBackpressure(c));
    var startResult = startAlgorithm();
    uponPromise(resolvedWith(startResult), function () {
      c.started = true;
      writableStreamDefaultControllerAdvanceQueueIfNeeded(c);
    }, function (r) {
      c.started = true;
      writableStreamDealWithRejection(s, r);
    });
  }
  function setUpWritableStreamDefaultControllerFromUnderlyingSink(s, sink, dict, hwm, sizeAlgorithm) {
    var c = newWritableControllerRecord();
    var start = dict.start, write = dict.write, close = dict.close, abort = dict.abort;
    var startAlgorithm = start ? function () { return call(start, sink, [c.obj]); } : noop;
    var writeAlgorithm = write ? function (chunk) { return promiseCall(write, sink, [chunk, c.obj]); }
      : function () { return resolvedWith(undefined); };
    var closeAlgorithm = close ? function () { return promiseCall(close, sink, []); }
      : function () { return resolvedWith(undefined); };
    var abortAlgorithm = abort ? function (reason) { return promiseCall(abort, sink, [reason]); }
      : function () { return resolvedWith(undefined); };
    setUpWritableStreamDefaultController(s, c, startAlgorithm, writeAlgorithm, closeAlgorithm,
      abortAlgorithm, hwm, sizeAlgorithm);
  }
  function writableStreamDefaultControllerAdvanceQueueIfNeeded(c) {
    var s = c.stream;
    if (!c.started) return;
    if (s.inFlightWriteRequest !== undefined) return;
    if (s.state === 'erroring') {
      writableStreamFinishErroring(s);
      return;
    }
    if (c.queue.size() === 0) return;
    var value = peekQueueValue(c);
    if (value === CLOSE_SENTINEL) writableStreamDefaultControllerProcessClose(c);
    else writableStreamDefaultControllerProcessWrite(c, value);
  }
  function writableStreamDefaultControllerClearAlgorithms(c) {
    c.writeAlgorithm = undefined;
    c.closeAlgorithm = undefined;
    c.abortAlgorithm = undefined;
    c.strategySizeAlgorithm = undefined;
  }
  function writableStreamDefaultControllerClose(c) {
    enqueueValueWithSize(c, CLOSE_SENTINEL, 0);
    writableStreamDefaultControllerAdvanceQueueIfNeeded(c);
  }
  function writableStreamDefaultControllerError(c, error) {
    writableStreamDefaultControllerClearAlgorithms(c);
    writableStreamStartErroring(c.stream, error);
  }
  function writableStreamDefaultControllerErrorIfNeeded(c, error) {
    if (c.stream.state === 'writable') writableStreamDefaultControllerError(c, error);
  }
  function writableStreamDefaultControllerGetBackpressure(c) {
    return writableStreamDefaultControllerGetDesiredSize(c) <= 0;
  }
  function writableStreamDefaultControllerGetChunkSize(c, chunk) {
    if (c.strategySizeAlgorithm === undefined) return 1;
    try {
      return c.strategySizeAlgorithm(chunk);
    } catch (e) {
      writableStreamDefaultControllerErrorIfNeeded(c, e);
      return 1;
    }
  }
  function writableStreamDefaultControllerGetDesiredSize(c) { return c.strategyHWM - c.queueTotalSize; }
  function writableStreamDefaultControllerProcessClose(c) {
    var s = c.stream;
    writableStreamMarkCloseRequestInFlight(s);
    dequeueValue(c);
    var sinkClosePromise = c.closeAlgorithm();
    writableStreamDefaultControllerClearAlgorithms(c);
    uponPromise(sinkClosePromise, function () {
      writableStreamFinishInFlightClose(s);
    }, function (reason) {
      writableStreamFinishInFlightCloseWithError(s, reason);
    });
  }
  function writableStreamDefaultControllerProcessWrite(c, chunk) {
    var s = c.stream;
    writableStreamMarkFirstWriteRequestInFlight(s);
    var sinkWritePromise = c.writeAlgorithm(chunk);
    uponPromise(sinkWritePromise, function () {
      writableStreamFinishInFlightWrite(s);
      var state = s.state;
      dequeueValue(c);
      if (!writableStreamCloseQueuedOrInFlight(s) && state === 'writable') {
        writableStreamUpdateBackpressure(s, writableStreamDefaultControllerGetBackpressure(c));
      }
      writableStreamDefaultControllerAdvanceQueueIfNeeded(c);
    }, function (reason) {
      if (s.state === 'writable') writableStreamDefaultControllerClearAlgorithms(c);
      writableStreamFinishInFlightWriteWithError(s, reason);
    });
  }
  function writableStreamDefaultControllerWrite(c, chunk, chunkSize) {
    try {
      enqueueValueWithSize(c, chunk, chunkSize);
    } catch (e) {
      writableStreamDefaultControllerErrorIfNeeded(c, e);
      return;
    }
    var s = c.stream;
    if (!writableStreamCloseQueuedOrInFlight(s) && s.state === 'writable') {
      writableStreamUpdateBackpressure(s, writableStreamDefaultControllerGetBackpressure(c));
    }
    writableStreamDefaultControllerAdvanceQueueIfNeeded(c);
  }

  // =========================================================================
  // TransformStream
  // =========================================================================
  function tsOf(o) {
    var t = getSlot(TS_SLOTS, o);
    if (!t) throw new $TypeError('this is not a TransformStream');
    return t;
  }
  function newTransformRecord(obj) {
    var t = {
      obj: obj, readable: undefined, writable: undefined, backpressure: undefined,
      backpressureChangePromise: undefined, controller: undefined
    };
    setSlot(TS_SLOTS, obj, t);
    return t;
  }
  class TransformStream {
    constructor(transformer, writableStrategy, readableStrategy) {
      var wsDict = convertQueuingStrategy(writableStrategy);
      var rsDict = convertQueuingStrategy(readableStrategy);
      if (transformer === undefined) transformer = null;
      else if (!isObject(transformer)) throw new $TypeError('transformer must be an object');
      var dict = convertTransformer(transformer);
      if (dict.readableType !== undefined) throw new $RangeError('Invalid readableType specified');
      if (dict.writableType !== undefined) throw new $RangeError('Invalid writableType specified');
      var readableHWM = extractHighWaterMark(rsDict, 0);
      var readableSize = extractSizeAlgorithm(rsDict);
      var writableHWM = extractHighWaterMark(wsDict, 1);
      var writableSize = extractSizeAlgorithm(wsDict);
      var startPromise = newDeferred();
      var t = newTransformRecord(this);
      initializeTransformStream(t, startPromise, writableHWM, writableSize, readableHWM, readableSize);
      setUpTransformStreamDefaultControllerFromTransformer(t, transformer, dict);
      if (dict.start !== undefined) startPromise.resolve(call(dict.start, transformer, [t.controller.obj]));
      else startPromise.resolve(undefined);
    }
    get readable() { return tsOf(this).readable.obj; }
    get writable() { return tsOf(this).writable.obj; }
  }
  webidl(TransformStream, 'TransformStream', { constructor: 0 });

  function convertTransformer(tr) {
    var d = tr === null ? {} : tr;
    var out = {};
    out.cancel = callbackMember(d, 'cancel', 'transformer');
    out.flush = callbackMember(d, 'flush', 'transformer');
    out.readableType = d.readableType;
    out.start = callbackMember(d, 'start', 'transformer');
    out.transform = callbackMember(d, 'transform', 'transformer');
    out.writableType = d.writableType;
    return out;
  }

  function TransformStreamDefaultController() { illegal(); }
  TransformStreamDefaultController.prototype = {
    constructor: TransformStreamDefaultController,
    get desiredSize() {
      var c = tsdcOf(this);
      return readableStreamDefaultControllerGetDesiredSize(c.stream.readable.controller);
    },
    enqueue: function enqueue(chunk) { transformStreamDefaultControllerEnqueue(tsdcOf(this), chunk); },
    error: function error(reason) { transformStreamDefaultControllerError(tsdcOf(this), reason); },
    terminate: function terminate() { transformStreamDefaultControllerTerminate(tsdcOf(this)); }
  };
  webidl(TransformStreamDefaultController, 'TransformStreamDefaultController',
    { constructor: 0, enqueue: 0, error: 0, terminate: 0 });
  function tsdcOf(o) {
    var c = getSlot(TSDC_SLOTS, o);
    if (!c) throw new $TypeError('this is not a TransformStreamDefaultController');
    return c;
  }

  // --- TransformStream abstract operations (§6.4) --------------------------------
  function initializeTransformStream(t, startPromise, writableHWM, writableSize, readableHWM, readableSize) {
    var startAlgorithm = function () { return startPromise.promise; };
    t.writable = createWritableStream(startAlgorithm,
      function (chunk) { return transformStreamDefaultSinkWriteAlgorithm(t, chunk); },
      function () { return transformStreamDefaultSinkCloseAlgorithm(t); },
      function (reason) { return transformStreamDefaultSinkAbortAlgorithm(t, reason); },
      writableHWM, writableSize);
    t.readable = createReadableStream(startAlgorithm,
      function () { return transformStreamDefaultSourcePullAlgorithm(t); },
      function (reason) { return transformStreamDefaultSourceCancelAlgorithm(t, reason); },
      readableHWM, readableSize);
    t.backpressure = undefined;
    t.backpressureChangePromise = undefined;
    transformStreamSetBackpressure(t, true);
    t.controller = undefined;
  }
  function transformStreamError(t, e) {
    readableStreamDefaultControllerError(t.readable.controller, e);
    transformStreamErrorWritableAndUnblockWrite(t, e);
  }
  function transformStreamErrorWritableAndUnblockWrite(t, e) {
    transformStreamDefaultControllerClearAlgorithms(t.controller);
    writableStreamDefaultControllerErrorIfNeeded(t.writable.controller, e);
    transformStreamUnblockWrite(t);
  }
  function transformStreamUnblockWrite(t) {
    if (t.backpressure) transformStreamSetBackpressure(t, false);
  }
  function transformStreamSetBackpressure(t, backpressure) {
    if (t.backpressureChangePromise !== undefined) t.backpressureChangePromise.resolve(undefined);
    t.backpressureChangePromise = newDeferred();
    t.backpressure = backpressure;
  }
  function newTransformControllerRecord() {
    var obj = create(TransformStreamDefaultController.prototype);
    var c = {
      obj: obj, stream: undefined, transformAlgorithm: undefined, flushAlgorithm: undefined,
      cancelAlgorithm: undefined, finishPromise: undefined
    };
    setSlot(TSDC_SLOTS, obj, c);
    return c;
  }
  function setUpTransformStreamDefaultController(t, c, transformAlgorithm, flushAlgorithm, cancelAlgorithm) {
    c.stream = t;
    t.controller = c;
    c.transformAlgorithm = transformAlgorithm;
    c.flushAlgorithm = flushAlgorithm;
    c.cancelAlgorithm = cancelAlgorithm;
  }
  function setUpTransformStreamDefaultControllerFromTransformer(t, transformer, dict) {
    var c = newTransformControllerRecord();
    var transformAlgorithm = function (chunk) {
      try {
        transformStreamDefaultControllerEnqueue(c, chunk);
        return resolvedWith(undefined);
      } catch (e) {
        return rejectedWith(e);
      }
    };
    var flushAlgorithm = function () { return resolvedWith(undefined); };
    var cancelAlgorithm = function () { return resolvedWith(undefined); };
    var transform = dict.transform, flush = dict.flush, cancel = dict.cancel;
    if (transform) transformAlgorithm = function (chunk) { return promiseCall(transform, transformer, [chunk, c.obj]); };
    if (flush) flushAlgorithm = function () { return promiseCall(flush, transformer, [c.obj]); };
    if (cancel) cancelAlgorithm = function (reason) { return promiseCall(cancel, transformer, [reason]); };
    setUpTransformStreamDefaultController(t, c, transformAlgorithm, flushAlgorithm, cancelAlgorithm);
  }
  function transformStreamDefaultControllerClearAlgorithms(c) {
    c.transformAlgorithm = undefined;
    c.flushAlgorithm = undefined;
    c.cancelAlgorithm = undefined;
  }
  function transformStreamDefaultControllerEnqueue(c, chunk) {
    var t = c.stream;
    var rc = t.readable.controller;
    if (!readableStreamDefaultControllerCanCloseOrEnqueue(rc)) {
      throw new $TypeError('Readable side is not in a state that permits enqueue');
    }
    try {
      readableStreamDefaultControllerEnqueue(rc, chunk);
    } catch (e) {
      transformStreamErrorWritableAndUnblockWrite(t, e);
      throw t.readable.storedError;
    }
    var backpressure = readableStreamDefaultControllerHasBackpressure(rc);
    if (backpressure !== t.backpressure) transformStreamSetBackpressure(t, true);
  }
  function transformStreamDefaultControllerError(c, e) { transformStreamError(c.stream, e); }
  function transformStreamDefaultControllerPerformTransform(c, chunk) {
    var transformPromiseResult = c.transformAlgorithm(chunk);
    return transformPromise(transformPromiseResult, undefined, function (r) {
      transformStreamError(c.stream, r);
      throw r;
    });
  }
  function transformStreamDefaultControllerTerminate(c) {
    var t = c.stream;
    readableStreamDefaultControllerClose(t.readable.controller);
    transformStreamErrorWritableAndUnblockWrite(t, new $TypeError('TransformStream terminated'));
  }
  function transformStreamDefaultSinkWriteAlgorithm(t, chunk) {
    var c = t.controller;
    if (t.backpressure) {
      return transformPromise(t.backpressureChangePromise.promise, function () {
        var w = t.writable;
        if (w.state === 'erroring') throw w.storedError;
        return transformStreamDefaultControllerPerformTransform(c, chunk);
      });
    }
    return transformStreamDefaultControllerPerformTransform(c, chunk);
  }
  function transformStreamDefaultSinkAbortAlgorithm(t, reason) {
    var c = t.controller;
    if (c.finishPromise !== undefined) return c.finishPromise.promise;
    var readable = t.readable;
    c.finishPromise = newDeferred();
    var cancelPromise = c.cancelAlgorithm(reason);
    transformStreamDefaultControllerClearAlgorithms(c);
    uponPromise(cancelPromise, function () {
      if (readable.state === 'errored') c.finishPromise.reject(readable.storedError);
      else {
        readableStreamDefaultControllerError(readable.controller, reason);
        c.finishPromise.resolve(undefined);
      }
    }, function (r) {
      readableStreamDefaultControllerError(readable.controller, r);
      c.finishPromise.reject(r);
    });
    return c.finishPromise.promise;
  }
  function transformStreamDefaultSinkCloseAlgorithm(t) {
    var c = t.controller;
    if (c.finishPromise !== undefined) return c.finishPromise.promise;
    var readable = t.readable;
    c.finishPromise = newDeferred();
    var flushPromise = c.flushAlgorithm();
    transformStreamDefaultControllerClearAlgorithms(c);
    uponPromise(flushPromise, function () {
      if (readable.state === 'errored') c.finishPromise.reject(readable.storedError);
      else {
        readableStreamDefaultControllerClose(readable.controller);
        c.finishPromise.resolve(undefined);
      }
    }, function (r) {
      readableStreamDefaultControllerError(readable.controller, r);
      c.finishPromise.reject(r);
    });
    return c.finishPromise.promise;
  }
  function transformStreamDefaultSourcePullAlgorithm(t) {
    transformStreamSetBackpressure(t, false);
    return t.backpressureChangePromise.promise;
  }
  function transformStreamDefaultSourceCancelAlgorithm(t, reason) {
    var c = t.controller;
    if (c.finishPromise !== undefined) return c.finishPromise.promise;
    var writable = t.writable;
    c.finishPromise = newDeferred();
    var cancelPromise = c.cancelAlgorithm(reason);
    transformStreamDefaultControllerClearAlgorithms(c);
    uponPromise(cancelPromise, function () {
      if (writable.state === 'errored') c.finishPromise.reject(writable.storedError);
      else {
        writableStreamDefaultControllerErrorIfNeeded(writable.controller, reason);
        transformStreamUnblockWrite(t);
        c.finishPromise.resolve(undefined);
      }
    }, function (r) {
      writableStreamDefaultControllerErrorIfNeeded(writable.controller, r);
      transformStreamUnblockWrite(t);
      c.finishPromise.reject(r);
    });
    return c.finishPromise.promise;
  }
  // "Set up" a TransformStream for another specification's algorithms (§6.3).
  function setUpTransformStream(transformAlgorithm, flushAlgorithm, cancelAlgorithm) {
    var t = newTransformRecord(create(TransformStream.prototype));
    var startPromise = resolvedDeferred(undefined);
    initializeTransformStream(t, startPromise, 1, function () { return 1; }, 0, function () { return 1; });
    var c = newTransformControllerRecord();
    var wrap = function (alg) {
      return function (arg) {
        var result;
        try { result = alg ? alg(c, arg) : undefined; } catch (e) { return rejectedWith(e); }
        return resolvedWith(result);
      };
    };
    setUpTransformStreamDefaultController(t, c, wrap(transformAlgorithm), wrap(flushAlgorithm),
      wrap(cancelAlgorithm));
    return t;
  }

  // =========================================================================
  // Queuing strategies (§7)
  // =========================================================================
  var STRATEGY_SLOTS = slots();
  var byteLengthSize = ({ size(chunk) { return chunk.byteLength; } }).size;
  var countSize = ({ size() { return 1; } }).size;
  function strategyInit(init, what) {
    var d = dictionary(init, what);
    var hwm = d.highWaterMark;
    if (hwm === undefined) throw new $TypeError(what + ": missing required member 'highWaterMark'");
    return +hwm;
  }
  function strategyOf(o, kind) {
    var s = getSlot(STRATEGY_SLOTS, o);
    if (!s || s.kind !== kind) throw new $TypeError('this is not a ' + kind);
    return s;
  }
  class ByteLengthQueuingStrategy {
    constructor(init) {
      setSlot(STRATEGY_SLOTS, this, { kind: 'ByteLengthQueuingStrategy', hwm: strategyInit(init, 'init') });
    }
    get highWaterMark() { return strategyOf(this, 'ByteLengthQueuingStrategy').hwm; }
    get size() { strategyOf(this, 'ByteLengthQueuingStrategy'); return byteLengthSize; }
  }
  webidl(ByteLengthQueuingStrategy, 'ByteLengthQueuingStrategy', { constructor: 1 });
  class CountQueuingStrategy {
    constructor(init) {
      setSlot(STRATEGY_SLOTS, this, { kind: 'CountQueuingStrategy', hwm: strategyInit(init, 'init') });
    }
    get highWaterMark() { return strategyOf(this, 'CountQueuingStrategy').hwm; }
    get size() { strategyOf(this, 'CountQueuingStrategy'); return countSize; }
  }
  webidl(CountQueuingStrategy, 'CountQueuingStrategy', { constructor: 1 });

  // =========================================================================
  // Encoding streams (WHATWG Encoding §5)
  // =========================================================================
  var GENERIC_SLOTS = slots();
  function genericOf(o, kind) {
    var s = getSlot(GENERIC_SLOTS, o);
    if (!s || s.kind !== kind) throw new $TypeError('this is not a ' + kind);
    return s;
  }
  function encodeUtf8(str) { return call(teEncode, new $TextEncoder(), [str]); }

  class TextEncoderStream {
    constructor() {
      var st = { kind: 'TextEncoderStream', pendingHighSurrogate: null, transform: undefined };
      st.transform = setUpTransformStream(function (c, chunk) {
        var s = String(chunk);
        if (st.pendingHighSurrogate !== null) { s = st.pendingHighSurrogate + s; st.pendingHighSurrogate = null; }
        if (s.length) {
          var last = s.charCodeAt(s.length - 1);
          if (last >= 0xd800 && last <= 0xdbff) { st.pendingHighSurrogate = s.slice(-1); s = s.slice(0, -1); }
        }
        if (s.length) transformStreamDefaultControllerEnqueue(c, encodeUtf8(s.toWellFormed()));
      }, function (c) {
        if (st.pendingHighSurrogate !== null) {
          transformStreamDefaultControllerEnqueue(c, new $Uint8Array([0xef, 0xbf, 0xbd]));
        }
      });
      setSlot(GENERIC_SLOTS, this, st);
    }
    get encoding() { genericOf(this, 'TextEncoderStream'); return 'utf-8'; }
    get readable() { return genericOf(this, 'TextEncoderStream').transform.readable.obj; }
    get writable() { return genericOf(this, 'TextEncoderStream').transform.writable.obj; }
  }
  webidl(TextEncoderStream, null, { constructor: 0 });

  // BufferSource (shared allowed) → a Uint8Array over the same bytes.
  function bufferSourceBytes(v, allowShared) {
    if (isView(v)) {
      var info = viewInfo(v);
      if (!allowShared && isSharedBuffer(info.buffer)) throw new $TypeError('The chunk is backed by a SharedArrayBuffer');
      return new $Uint8Array(info.buffer, info.byteOffset, info.byteLength);
    }
    if (isArrayBuffer(v) || (allowShared && isSharedBuffer(v))) return new $Uint8Array(v);
    throw new $TypeError('The chunk is not an ArrayBuffer or ArrayBufferView');
  }
  // How many leading bytes of `b` (UTF-8 or UTF-16) form complete units; the
  // rest is held for the next chunk.
  function completePrefix(b, encoding) {
    var n = b.length;
    if (encoding === 'utf-8') {
      for (var k = 1; k <= 3 && k <= n; k++) {
        var byte = b[n - k];
        if ((byte & 0xc0) === 0x80) continue; // continuation
        var need = byte >= 0xf0 && byte <= 0xf4 ? 4 : byte >= 0xe0 ? 3 : byte >= 0xc2 && byte < 0xe0 ? 2 : 1;
        return need > k ? n - k : n;
      }
      return n;
    }
    var even = n - (n & 1);
    if (even >= 2) {
      var be = encoding === 'utf-16be';
      var unit = be ? (b[even - 2] << 8) | b[even - 1] : b[even - 2] | (b[even - 1] << 8);
      if (unit >= 0xd800 && unit <= 0xdbff) return even - 2;
    }
    return even;
  }
  function concatBytes(a, b) {
    if (!a || a.length === 0) return b;
    var out = new $Uint8Array(a.length + b.length);
    out.set(a, 0);
    out.set(b, a.length);
    return out;
  }
  function makeStreamingDecoder(encoding, fatal, ignoreBOM) {
    var inner = new $TextDecoder(encoding, { fatal: fatal, ignoreBOM: true });
    var pending = null, bomSeen = ignoreBOM;
    function decodeBytes(bytes) {
      if (!bomSeen && bytes.length) {
        var bom = encoding === 'utf-8' ? [0xef, 0xbb, 0xbf] : encoding === 'utf-16le' ? [0xff, 0xfe] : [0xfe, 0xff];
        bomSeen = true;
        var match = bytes.length >= bom.length;
        for (var i = 0; match && i < bom.length; i++) if (bytes[i] !== bom[i]) match = false;
        if (match) bytes = bytes.subarray(bom.length);
      }
      return bytes.length ? call(tdDecode, inner, [bytes]) : '';
    }
    return {
      push: function (chunk) {
        var bytes = concatBytes(pending, chunk.slice());
        pending = null;
        if (!bomSeen) {
          // Hold back only what may still turn out to be a BOM.
          var bom = encoding === 'utf-8' ? [0xef, 0xbb, 0xbf] : encoding === 'utf-16le' ? [0xff, 0xfe] : [0xfe, 0xff];
          if (bytes.length < bom.length) {
            var prefix = true;
            for (var i = 0; i < bytes.length; i++) if (bytes[i] !== bom[i]) prefix = false;
            if (prefix) { pending = bytes; return ''; }
          }
        }
        var cut = completePrefix(bytes, encoding);
        if (cut < bytes.length) pending = bytes.slice(cut);
        return decodeBytes(bytes.subarray(0, cut));
      },
      finish: function () {
        var bytes = pending || new $Uint8Array(0);
        pending = null;
        return decodeBytes(bytes);
      }
    };
  }
  class TextDecoderStream {
    constructor(label, options) {
      var lbl = label === undefined ? 'utf-8' : String(label);
      var o = dictionary(options, 'options');
      var fatal = !!o.fatal, ignoreBOM = !!o.ignoreBOM;
      var probe = new $TextDecoder(lbl, { fatal: fatal, ignoreBOM: ignoreBOM });
      var encoding = probe.encoding;
      var decoder = makeStreamingDecoder(encoding, fatal, ignoreBOM);
      var st = { kind: 'TextDecoderStream', encoding: encoding, fatal: fatal, ignoreBOM: ignoreBOM };
      st.transform = setUpTransformStream(function (c, chunk) {
        var s = decoder.push(bufferSourceBytes(chunk, true));
        if (s.length) transformStreamDefaultControllerEnqueue(c, s);
      }, function (c) {
        var s = decoder.finish();
        if (s.length) transformStreamDefaultControllerEnqueue(c, s);
      });
      setSlot(GENERIC_SLOTS, this, st);
    }
    get encoding() { return genericOf(this, 'TextDecoderStream').encoding; }
    get fatal() { return genericOf(this, 'TextDecoderStream').fatal; }
    get ignoreBOM() { return genericOf(this, 'TextDecoderStream').ignoreBOM; }
    get readable() { return genericOf(this, 'TextDecoderStream').transform.readable.obj; }
    get writable() { return genericOf(this, 'TextDecoderStream').transform.writable.obj; }
  }
  webidl(TextDecoderStream, null, { constructor: 0 });

  // =========================================================================
  // Compression streams (WHATWG Compression)
  // =========================================================================
  var FORMATS = ['brotli', 'deflate', 'deflate-raw', 'gzip'];
  function compressionClass(name, decompress) {
    var cls = class {
      constructor(format) {
        if (arguments.length < 1) throw new $TypeError(name + ': 1 argument required');
        format = String(format);
        if (FORMATS.indexOf(format) < 0) {
          throw new $TypeError("'" + format + "' is not a valid CompressionFormat");
        }
        var handle = codec.create(format, decompress);
        var st = { kind: name };
        st.transform = setUpTransformStream(function (c, chunk) {
          var out = codec.push(handle, bufferSourceBytes(chunk, false));
          if (out.length) transformStreamDefaultControllerEnqueue(c, out);
          // Input past the end of the compressed data errors the stream, but
          // only after what decompressed before it was enqueued.
          var err = codec.takeError(handle);
          if (err !== null) throw new $TypeError(err);
        }, function (c) {
          var out = codec.finish(handle);
          if (out.length) transformStreamDefaultControllerEnqueue(c, out);
        });
        setSlot(GENERIC_SLOTS, this, st);
      }
      get readable() { return genericOf(this, name).transform.readable.obj; }
      get writable() { return genericOf(this, name).transform.writable.obj; }
    };
    defineProperty(cls, 'name', { value: name, configurable: true });
    webidl(cls, name, { constructor: 1 });
    inspector(cls, name, GENERIC_SLOTS, function (st) {
      return { readable: st.transform.readable.obj, writable: st.transform.writable.obj };
    });
    return cls;
  }

  // =========================================================================
  // util.inspect
  // =========================================================================
  // Node's inspectors for these classes print `Name { ...fields }` one level
  // deeper, and (as Node's do) `undefined` below depth 0. `inspect` is the
  // function `util.inspect` passes its custom inspectors.
  var INSPECT = Symbol.for('nodejs.util.inspect.custom');
  var assign = Object.assign;
  function inspectAs(name, fields, depth, options, inspect) {
    if (depth < 0) return undefined;
    if (typeof inspect !== 'function') return name;
    var opts = assign({}, options);
    opts.depth = options == null || options.depth == null ? null : options.depth - 1;
    return name + ' ' + inspect(fields, opts);
  }
  function inspector(cls, name, map, fields) {
    var method = ({
      [INSPECT](depth, options) {
        var rec = getSlot(map, this);
        if (!rec) return this;
        return inspectAs(name, fields(rec), depth, options, arguments[2]);
      }
    })[INSPECT];
    defineProperty(cls.prototype, INSPECT, { value: method, writable: true, configurable: true });
  }
  // (An object printed as `name { ...fields }`.)
  function shownAs(name, fields) {
    var o = {};
    defineProperty(o, INSPECT, {
      value: function (depth, options) { return inspectAs(name, fields, depth, options, arguments[2]); }
    });
    return o;
  }
  function objOf(rec) { return rec ? rec.obj : undefined; }
  function promiseOf(d) { return d ? d.promise : undefined; }
  inspector(ReadableStream, 'ReadableStream', RS_SLOTS, function (s) {
    return { locked: isReadableStreamLocked(s), state: s.state, supportsBYOB: !!(s.controller && s.controller.byte) };
  });
  inspector(ReadableStreamDefaultReader, 'ReadableStreamDefaultReader', RDR_SLOTS, function (r) {
    return { stream: objOf(r.stream), readRequests: r.readRequests ? r.readRequests.size() : 0, close: promiseOf(r.closed) };
  });
  inspector(ReadableStreamBYOBReader, 'ReadableStreamBYOBReader', BYOBR_SLOTS, function (r) {
    return {
      stream: objOf(r.stream), requestIntoRequests: r.readIntoRequests ? r.readIntoRequests.size() : 0,
      close: promiseOf(r.closed)
    };
  });
  inspector(ReadableStreamDefaultController, 'ReadableStreamDefaultController', RSDC_SLOTS, function () { return {}; });
  inspector(ReadableByteStreamController, 'ReadableByteStreamController', RBSC_SLOTS, function () { return {}; });
  inspector(ReadableStreamBYOBRequest, 'ReadableStreamBYOBRequest', BYOBREQ_SLOTS, function (req) {
    return { view: req.view, controller: objOf(req.controller) };
  });
  inspector(WritableStream, 'WritableStream', WS_SLOTS, function (s) {
    return { locked: isWritableStreamLocked(s), state: s.state };
  });
  inspector(WritableStreamDefaultWriter, 'WritableStreamDefaultWriter', WSW_SLOTS, function (w) {
    return {
      stream: objOf(w.stream), close: promiseOf(w.closed), ready: promiseOf(w.ready),
      desiredSize: w.stream ? writableStreamDefaultWriterGetDesiredSize(w) : undefined
    };
  });
  inspector(WritableStreamDefaultController, 'WritableStreamDefaultController', WSDC_SLOTS, function (c) {
    return { stream: objOf(c.stream) };
  });
  inspector(TransformStream, 'TransformStream', TS_SLOTS, function (t) {
    return { readable: objOf(t.readable), writable: objOf(t.writable), backpressure: t.backpressure };
  });
  // (Node's shows its stream without the readable and writable sides.)
  inspector(TransformStreamDefaultController, 'TransformStreamDefaultController', TSDC_SLOTS, function (c) {
    var t = c.stream;
    return {
      stream: shownAs('TransformStream', { readable: undefined, writable: undefined, backpressure: t ? t.backpressure : undefined })
    };
  });
  inspector(ByteLengthQueuingStrategy, 'ByteLengthQueuingStrategy', STRATEGY_SLOTS, function (s) {
    return { highWaterMark: s.hwm };
  });
  inspector(CountQueuingStrategy, 'CountQueuingStrategy', STRATEGY_SLOTS, function (s) {
    return { highWaterMark: s.hwm };
  });
  inspector(TextEncoderStream, 'TextEncoderStream', GENERIC_SLOTS, function (st) {
    return { encoding: 'utf-8', readable: st.transform.readable.obj, writable: st.transform.writable.obj };
  });
  inspector(TextDecoderStream, 'TextDecoderStream', GENERIC_SLOTS, function (st) {
    return {
      encoding: st.encoding, fatal: st.fatal, ignoreBOM: st.ignoreBOM,
      readable: st.transform.readable.obj, writable: st.transform.writable.obj
    };
  });
  // Node's stream-state probes (`stream.isDisturbed` / `isErrored` /
  // `isReadable` read them).
  [['nodejs.stream.disturbed', function (s) { return s.disturbed; }],
   ['nodejs.stream.errored', function (s) { return s.state === 'errored'; }],
   ['nodejs.stream.readable', function (s) { return s.state === 'readable'; }]].forEach(function (e) {
    defineProperty(ReadableStream.prototype, Symbol.for(e[0]), {
      configurable: true, enumerable: false,
      get: function () { return e[1](streamOf(this)); }
    });
  });

  // =========================================================================
  // Globals and internals
  // =========================================================================
  define('ReadableStream', ReadableStream);
  define('ReadableStreamDefaultReader', ReadableStreamDefaultReader);
  define('ReadableStreamBYOBReader', ReadableStreamBYOBReader);
  define('ReadableStreamDefaultController', ReadableStreamDefaultController);
  define('ReadableByteStreamController', ReadableByteStreamController);
  define('ReadableStreamBYOBRequest', ReadableStreamBYOBRequest);
  define('WritableStream', WritableStream);
  define('WritableStreamDefaultWriter', WritableStreamDefaultWriter);
  define('WritableStreamDefaultController', WritableStreamDefaultController);
  define('TransformStream', TransformStream);
  define('TransformStreamDefaultController', TransformStreamDefaultController);
  define('ByteLengthQueuingStrategy', ByteLengthQueuingStrategy);
  define('CountQueuingStrategy', CountQueuingStrategy);
  if ($TextEncoder && $TextDecoder) {
    define('TextEncoderStream', TextEncoderStream);
    define('TextDecoderStream', TextDecoderStream);
  }
  if (codec) {
    define('CompressionStream', compressionClass('CompressionStream', false));
    define('DecompressionStream', compressionClass('DecompressionStream', true));
  }

  // What other host preludes (fetch) need beyond the public API.
  return {
    isReadableStream: function (v) { return hasSlot(RS_SLOTS, v); },
    isDisturbed: function (v) { var s = getSlot(RS_SLOTS, v); return s ? s.disturbed : false; },
    setDisturbed: function (v) { var s = getSlot(RS_SLOTS, v); if (s) s.disturbed = true; },
    isErrored: function (v) { var s = getSlot(RS_SLOTS, v); return s ? s.state === 'errored' : false; },
    // A byte stream (`type: 'bytes'`) over host pull/cancel algorithms:
    // returns { stream, enqueue(u8), close(), error(e), desiredSize() }.
    byteStream: function (pull, cancel, hwm) {
      var s = newStreamRecord(create(ReadableStream.prototype));
      var c = newByteControllerRecord();
      setUpReadableByteStreamController(s, c, noop,
        pull ? function () { try { return resolvedWith(pull()); } catch (e) { return rejectedWith(e); } }
          : function () { return resolvedWith(undefined); },
        cancel ? function (r) { try { return resolvedWith(cancel(r)); } catch (e) { return rejectedWith(e); } }
          : function () { return resolvedWith(undefined); },
        hwm || 0, undefined);
      return {
        stream: s.obj,
        enqueue: function (u8) {
          if (c.closeRequested || s.state !== 'readable' || u8.byteLength === 0) return;
          readableByteStreamControllerEnqueue(c, viewInfo(u8));
        },
        close: function () {
          if (c.closeRequested || s.state !== 'readable') return;
          readableByteStreamControllerClose(c);
          if (c.pendingPullIntos.size() > 0) readableByteStreamControllerRespond(c, 0);
        },
        error: function (e) { readableByteStreamControllerError(c, e); },
        desiredSize: function () { return readableByteStreamControllerGetDesiredSize(c); }
      };
    }
  };
})
