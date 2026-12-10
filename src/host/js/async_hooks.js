// node:async_hooks (ROADMAP §4.5): AsyncLocalStorage, AsyncResource,
// createHook and the async ids. Loaded on first use.
//
// The store of every AsyncLocalStorage lives in one **context frame**: an
// immutable Map (instance -> store) that the engine carries as its async
// context (`Interp::async_context`). Every promise reaction captures the
// frame current when it is registered and its job runs with it; the host's
// timers, immediates, nextTicks and I/O callbacks capture and restore it the
// same way (src/host/timers.rs). With no store set the frame is `undefined`
// and nothing is captured at all.
//
// The async ids come from the host loop: the main program is 1, each timer,
// immediate, nextTick, I/O source and AsyncResource gets a fresh one, and
// promise jobs get theirs while a hook is enabled (0 otherwise, as in Node).
// Each resource has Node's provider type (Timeout, Immediate, TickObject,
// FSREQCALLBACK, TCPWRAP, TCPSERVERWRAP, GETADDRINFOREQWRAP, ZLIB, …) and a
// resource object: the Timeout / Immediate a timer function returned, else
// an object of the class Node's handle has (FSReqCallback, TCP, …). Hooks see the timers,
// immediates, nextTicks, I/O sources and AsyncResources of the host, and the
// promises made by `new Promise` / `then` / `catch` / `finally` (not the
// internal promises of `await` and async functions); a promise's `destroy`
// fires when it is collected (FinalizationRegistry).
//
// Once this module is loaded, `queueMicrotask` gives each callback an
// AsyncResource of type `Microtask`, as Node does (only async_hooks can tell
// the difference, so it is done from here): its `before` / `after` wrap the
// callback (also when it throws) and its `destroy` follows right after
// (Node's comes in a later batch). The promise the host queues it with is
// hidden from the hooks. Not modelled: connect and shutdown requests
// (`TCPCONNECTWRAP`, `SHUTDOWNWRAP`) are not resources of their own; their
// callbacks run in the socket's.
(function (lib, h) {
"use strict";
var g = globalThis;
var acGet = h.asyncContext, acSet = h.setAsyncContext;
var apply = Reflect.apply;
var defineProperty = Object.defineProperty;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  defineProperty(e, "code", { value: code, writable: true, configurable: true, enumerable: true });
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "anonymous");
  if (typeof v === "object") {
    var c = v.constructor;
    return c && c.name ? "an instance of " + c.name : "an instance of Object";
  }
  var shown = typeof v === "string" ? "'" + v + "'" : String(v);
  if (typeof v === "bigint") shown += "n";
  return "type " + typeof v + " (" + shown + ")";
}
function argType(name, expected, v) {
  return codeError(TypeError, "The \"" + name + "\" argument must be of type " + expected + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}
function validateFunction(fn, name) {
  if (typeof fn !== "function") throw argType(name, "function", fn);
}

// ---- context frames -----------------------------------------------------

// The frame with `key` mapped to `store` (`remove`: with `key` unmapped).
function frameWith(frame, key, store, remove) {
  if (frame === undefined) {
    if (remove) return undefined;
    var m = new Map();
    m.set(key, store);
    return m;
  }
  if (remove && !frame.has(key)) return frame;
  var next = new Map(frame);
  if (remove) next.delete(key);
  else next.set(key, store);
  return next.size === 0 ? undefined : next;
}

function runInFrame(frame, fn, thisArg, args) {
  var outer = acGet();
  acSet(frame);
  try {
    return apply(fn, thisArg, args);
  } finally {
    acSet(outer);
  }
}

// ---- async ids and resources ---------------------------------------------

var topLevelResource = {};
var scopeResource = null; // the AsyncResource whose scope is running
var lastId = 0, lastResource = null; // executionAsyncResource()'s cache
var resources = new Map(); // async id -> resource object, while a hook needs it

// The class of the resource object of each provider type (named as Node's
// handle and request classes are).
var RESOURCE_CLASSES = {
  FSREQCALLBACK: "FSReqCallback", GETADDRINFOREQWRAP: "GetAddrInfoReqWrap",
  QUERYWRAP: "QueryReqWrap", TCPWRAP: "TCP", TCPSERVERWRAP: "TCP", PIPEWRAP: "Pipe",
  PIPESERVERWRAP: "Pipe", PROCESSWRAP: "Process", FSEVENTWRAP: "FSEvent",
  STATWATCHER: "StatWatcher", ZLIB: "Zlib", Timeout: "Timeout", Immediate: "Immediate"
};
var resourceClasses = Object.create(null);
function newResource(type) {
  var name = RESOURCE_CLASSES[type];
  if (name === undefined) return {};
  var C = resourceClasses[type];
  if (C === undefined) {
    C = ({ [name]: function () {} })[name];
    resourceClasses[type] = C;
  }
  return new C();
}

function executionAsyncId() { return h.asyncIds()[0]; }
function triggerAsyncId() { return h.asyncIds()[1]; }
function executionAsyncResource() {
  if (scopeResource !== null) return scopeResource;
  var ids = h.asyncIds();
  var id = ids[0];
  if (id === 1 || id === 0) return topLevelResource;
  if (ids[3] !== undefined) return ids[3];
  var r = resources.get(id);
  if (r !== undefined) return r;
  if (id !== lastId || lastResource === null) {
    lastId = id;
    lastResource = newResource(ids[2]);
  }
  return lastResource;
}

// ---- hooks -----------------------------------------------------------------

var active = []; // enabled AsyncHook instances
var inHook = false;
var promiseIds = new WeakMap(); // promise -> [asyncId, triggerAsyncId]
var savedIds = []; // ids around the promise jobs running now
var collected = typeof FinalizationRegistry === "function"
  ? new FinalizationRegistry(function (id) { emit("destroy", id); })
  : null;

function emit(event, id, type, trigger, resource) {
  if (inHook || active.length === 0) return;
  var list = active.slice();
  inHook = true;
  try {
    for (var i = 0; i < list.length; i++) {
      var f = list[i]._fns[event];
      if (typeof f !== "function") continue;
      if (event === "init") apply(f, list[i], [id, type, trigger, resource]);
      else apply(f, list[i], [id]);
    }
  } finally {
    inHook = false;
  }
}

function wantsDestroy() {
  for (var i = 0; i < active.length; i++) {
    if (typeof active[i]._fns.destroy === "function") return true;
  }
  return false;
}

function promiseId(p, parent) {
  var ids = promiseIds.get(p);
  if (ids === undefined) {
    var trigger = parent !== undefined && promiseIds.has(parent)
      ? promiseIds.get(parent)[0]
      : h.asyncIds()[0];
    ids = [h.newAsyncId(), trigger];
    promiseIds.set(p, ids);
  }
  return ids;
}

// The dispatcher the host and the engine report to: `(event, asyncId, type,
// triggerAsyncId, resource)` from the host loop (`resource`: the Timeout /
// Immediate object, if any), `(event, promise, parent)` from the engine.
function dispatch(event, a, b, c, d) {
  if (inHook) return;
  if (queuing) {
    if (event === "init" && typeof a !== "number") hiddenPromises.add(a);
    return;
  }
  if (typeof a !== "number" && hiddenPromises.has(a)) return;
  if (typeof a === "number") {
    if (event === "init") {
      var res = d !== undefined ? d : newResource(b);
      resources.set(a, res);
      emit("init", a, b, c, res);
    } else if (event === "destroy") {
      resources.delete(a);
      emit("destroy", a);
    } else {
      emit(event, a);
    }
    return;
  }
  var ids;
  switch (event) {
    case "init":
      ids = promiseId(a, b);
      emit("init", ids[0], "PROMISE", ids[1], a);
      if (collected !== null && wantsDestroy()) collected.register(a, ids[0]);
      break;
    case "before":
      ids = promiseId(a, undefined);
      savedIds.push(h.asyncIds());
      h.setAsyncIds(ids[0], ids[1]);
      emit("before", ids[0]);
      break;
    case "after":
      ids = promiseId(a, undefined);
      emit("after", ids[0]);
      var outer = savedIds.pop();
      if (outer !== undefined) h.setAsyncIds(outer[0], outer[1]);
      break;
    case "resolve":
      ids = promiseIds.get(a);
      if (ids !== undefined) emit("promiseResolve", ids[0]);
      break;
  }
}

function refreshDispatcher() {
  h.setAsyncHook(active.length > 0 ? dispatch : undefined);
}

var HOOK_NAMES = ["init", "before", "after", "destroy", "promiseResolve"];

class AsyncHook {
  constructor(fns) {
    var own = {};
    for (var i = 0; i < HOOK_NAMES.length; i++) {
      var n = HOOK_NAMES[i];
      var f = fns[n];
      if (f !== undefined && typeof f !== "function") {
        throw codeError(TypeError, "hook." + n + " must be a function", "ERR_ASYNC_CALLBACK");
      }
      own[n] = f;
    }
    defineProperty(this, "_fns", { value: own });
  }
  enable() {
    if (active.indexOf(this) < 0) {
      active.push(this);
      refreshDispatcher();
    }
    return this;
  }
  disable() {
    var i = active.indexOf(this);
    if (i >= 0) {
      active.splice(i, 1);
      refreshDispatcher();
    }
    return this;
  }
}

function createHook(fns) {
  return new AsyncHook(fns === undefined || fns === null ? {} : fns);
}

// ---- AsyncResource ---------------------------------------------------------

class AsyncResource {
  constructor(type, opts = {}) {
    if (typeof type !== "string") throw argType("type", "string", type);
    var trigger = opts;
    var manual = false;
    if (typeof opts === "object" && opts !== null) {
      trigger = opts.triggerAsyncId;
      manual = opts.requireManualDestroy === true;
    }
    if (trigger === undefined) trigger = h.asyncIds()[0];
    if (typeof trigger !== "number" || !(trigger >= -1) || Math.floor(trigger) !== trigger) {
      throw codeError(RangeError, "Invalid triggerAsyncId value: " + String(trigger), "ERR_INVALID_ASYNC_ID");
    }
    var id = h.newAsyncId();
    defineProperty(this, "_ids", { value: [id, trigger] });
    defineProperty(this, "_frame", { value: acGet(), writable: true });
    if (active.length > 0) {
      emit("init", id, type, trigger, this);
      if (!manual && collected !== null && wantsDestroy()) collected.register(this, id);
    }
  }
  runInAsyncScope(fn, thisArg) {
    var args = [];
    for (var i = 2; i < arguments.length; i++) args.push(arguments[i]);
    var ids = this._ids;
    var outerIds = h.asyncIds();
    var outerFrame = acGet();
    var outerScope = scopeResource;
    h.setAsyncIds(ids[0], ids[1]);
    acSet(this._frame);
    scopeResource = this;
    var hooked = active.length > 0;
    try {
      if (hooked) emit("before", ids[0]);
      var r = apply(fn, thisArg, args);
      if (hooked) emit("after", ids[0]);
      return r;
    } finally {
      scopeResource = outerScope;
      acSet(outerFrame);
      h.setAsyncIds(outerIds[0], outerIds[1]);
    }
  }
  emitDestroy() {
    if (active.length > 0) emit("destroy", this._ids[0]);
    return this;
  }
  asyncId() { return this._ids[0]; }
  triggerAsyncId() { return this._ids[1]; }
  bind(fn, thisArg) {
    validateFunction(fn, "fn");
    var resource = this;
    var bound;
    if (thisArg === undefined) {
      bound = function () {
        var args = [fn, this];
        for (var i = 0; i < arguments.length; i++) args.push(arguments[i]);
        return apply(resource.runInAsyncScope, resource, args);
      };
      defineProperty(bound, "name", { value: "bound", configurable: true });
    } else {
      bound = function () {
        var args = [fn, thisArg];
        for (var i = 0; i < arguments.length; i++) args.push(arguments[i]);
        return apply(resource.runInAsyncScope, resource, args);
      };
      defineProperty(bound, "name", { value: "bound " + resource.runInAsyncScope.name, configurable: true });
    }
    defineProperty(bound, "length", { value: fn.length, configurable: true });
    defineProperty(bound, "asyncResource", {
      configurable: true,
      enumerable: true,
      get: function () { return resource; },
      set: function (v) { resource = v; }
    });
    return bound;
  }
  static bind(fn, type, thisArg) {
    validateFunction(fn, "fn");
    if (!type) type = fn.name || "bound-anonymous-fn";
    return new AsyncResource(type).bind(fn, thisArg);
  }
}

// ---- queueMicrotask --------------------------------------------------------

var queuing = false; // the host's queueMicrotask is queueing (its promises hidden)
var hiddenPromises = new WeakSet();
var baseQueueMicrotask = g.queueMicrotask;
if (typeof baseQueueMicrotask === "function") {
  var queueMicrotask = function queueMicrotask(callback) {
    if (typeof callback !== "function") return apply(baseQueueMicrotask, this, arguments);
    var resource = new AsyncResource("Microtask", { triggerAsyncId: h.asyncIds()[0], requireManualDestroy: true });
    var ids = resource._ids;
    var task = function () {
      var outerIds = h.asyncIds();
      var outerScope = scopeResource;
      h.setAsyncIds(ids[0], ids[1]);
      scopeResource = resource;
      var hooked = active.length > 0;
      try {
        if (hooked) emit("before", ids[0]);
        callback();
      } finally {
        if (hooked) {
          emit("after", ids[0]);
          emit("destroy", ids[0]);
        }
        scopeResource = outerScope;
        h.setAsyncIds(outerIds[0], outerIds[1]);
      }
    };
    queuing = true;
    try {
      return apply(baseQueueMicrotask, this, [task]);
    } finally {
      queuing = false;
    }
  };
  // (The original's name and length, and its other own properties.)
  var qmKeys = Reflect.ownKeys(baseQueueMicrotask);
  for (var qk = 0; qk < qmKeys.length; qk++) {
    var qd = Object.getOwnPropertyDescriptor(baseQueueMicrotask, qmKeys[qk]);
    if (qmKeys[qk] === "prototype" || !qd.configurable) continue;
    try { defineProperty(queueMicrotask, qmKeys[qk], qd); } catch (e) { /* kept */ }
  }
  defineProperty(queueMicrotask, "name", { value: baseQueueMicrotask.name, configurable: true });
  defineProperty(queueMicrotask, "length", { value: baseQueueMicrotask.length, configurable: true });
  var qmDesc = Object.getOwnPropertyDescriptor(g, "queueMicrotask");
  if (qmDesc && "value" in qmDesc) {
    defineProperty(g, "queueMicrotask", { value: queueMicrotask, writable: qmDesc.writable, enumerable: qmDesc.enumerable, configurable: qmDesc.configurable });
  }
}

// ---- AsyncLocalStorage -----------------------------------------------------

class AsyncLocalStorage {
  constructor() {
    defineProperty(this, "_enabled", { value: false, writable: true });
  }
  static bind(fn) {
    return AsyncResource.bind(fn);
  }
  static snapshot() {
    var frame = acGet();
    var runInAsyncScope = function (fn) {
      var args = [];
      for (var i = 1; i < arguments.length; i++) args.push(arguments[i]);
      return runInFrame(frame, fn, null, args);
    };
    return AsyncResource.bind(runInAsyncScope);
  }
  _enable() {
    this._enabled = true;
  }
  _propagate() {}
  disable() {
    this._enabled = false;
  }
  getStore() {
    if (!this._enabled) return undefined;
    var f = acGet();
    return f === undefined ? undefined : f.get(this);
  }
  enterWith(store) {
    this._enabled = true;
    acSet(frameWith(acGet(), this, store, false));
  }
  run(store, callback) {
    var args = [];
    for (var i = 2; i < arguments.length; i++) args.push(arguments[i]);
    this._enabled = true;
    var outer = acGet();
    acSet(frameWith(outer, this, store, false));
    try {
      return apply(callback, null, args);
    } finally {
      acSet(outer);
    }
  }
  exit(callback) {
    var args = [];
    for (var i = 1; i < arguments.length; i++) args.push(arguments[i]);
    if (!this._enabled) return apply(callback, null, args);
    var outer = acGet();
    acSet(frameWith(outer, this, undefined, true));
    try {
      return apply(callback, null, args);
    } finally {
      acSet(outer);
    }
  }
}

var PROVIDERS = ["NONE", "DIRHANDLE", "DNSCHANNEL", "ELDHISTOGRAM", "FILEHANDLE",
  "FILEHANDLECLOSEREQ", "BLOBREADER", "FSEVENTWRAP", "FSREQCALLBACK", "FSREQPROMISE",
  "GETADDRINFOREQWRAP", "GETNAMEINFOREQWRAP", "HEAPSNAPSHOT", "HTTP2SESSION", "HTTP2STREAM",
  "HTTP2PING", "HTTP2SETTINGS", "HTTPINCOMINGMESSAGE", "HTTPCLIENTREQUEST", "JSSTREAM",
  "JSUDPWRAP", "MESSAGEPORT", "PIPECONNECTWRAP", "PIPESERVERWRAP", "PIPEWRAP", "PROCESSWRAP",
  "PROMISE", "QUERYWRAP", "QUIC_ENDPOINT", "QUIC_LOGSTREAM", "QUIC_PACKET", "QUIC_SESSION",
  "QUIC_STREAM", "QUIC_UDP", "SHUTDOWNWRAP", "SIGNALWRAP", "STATWATCHER", "STREAMPIPE",
  "TCPCONNECTWRAP", "TCPSERVERWRAP", "TCPWRAP", "TTYWRAP", "UDPSENDWRAP", "UDPWRAP",
  "SIGINTWATCHDOG", "WORKER", "WORKERHEAPSNAPSHOT", "WRITEWRAP", "ZLIB", "CHECKPRIMEREQUEST",
  "PBKDF2REQUEST", "KEYPAIRGENREQUEST", "KEYGENREQUEST", "KEYEXPORTREQUEST", "CIPHERREQUEST",
  "DERIVEBITSREQUEST", "HASHREQUEST", "RANDOMBYTESREQUEST", "RANDOMPRIMEREQUEST",
  "SCRYPTREQUEST", "SIGNREQUEST", "TLSWRAP", "VERIFYREQUEST"];
var asyncWrapProviders = Object.create(null);
for (var p = 0; p < PROVIDERS.length; p++) asyncWrapProviders[PROVIDERS[p]] = p;
Object.freeze(asyncWrapProviders);

return {
  // (A getter, as Node's.)
  get AsyncLocalStorage() { return AsyncLocalStorage; },
  createHook: createHook,
  executionAsyncId: executionAsyncId,
  triggerAsyncId: triggerAsyncId,
  executionAsyncResource: executionAsyncResource,
  asyncWrapProviders: asyncWrapProviders,
  AsyncResource: AsyncResource
};
})
