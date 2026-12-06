// node:worker_threads (ROADMAP §4.5): Worker runs a file in an interpreter
// on a thread of its own (src/host/worker.rs); messages cross as a
// structured clone, encoded here into a string (the wire form) and decoded on
// the other side.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
if (typeof h.workerInfo !== "function") return;
var info = h.workerInfo();
var Buf = g.Buffer;
var toStr = Object.prototype.toString;

function cloneError(v) {
  var text;
  try { text = typeof v === "symbol" ? v.toString() : String(v); } catch (e) { text = typeof v; }
  var msg = text + " could not be cloned.";
  if (typeof g.DOMException === "function") return new g.DOMException(msg, "DataCloneError");
  var err = new Error(msg);
  err.name = "DataCloneError";
  err.code = 25;
  return err;
}

var ERROR_NAMES = ["Error", "EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError"];

function bytesOf(view) {
  return Buf.from(view.buffer, view.byteOffset, view.byteLength).toString("latin1");
}

// value -> wire string. Each object becomes [tag, id, ...]; `["r", id]`
// refers back to an object seen before (shared and cyclic references).
function encode(value) {
  var seen = new Map(), next = 0;
  function enc(v) {
    switch (typeof v) {
      case "undefined": return ["u"];
      case "boolean": case "string": return v;
      case "number":
        if (v !== v) return ["n", "NaN"];
        if (v === Infinity) return ["n", "Infinity"];
        if (v === -Infinity) return ["n", "-Infinity"];
        if (v === 0 && 1 / v < 0) return ["n", "-0"];
        return v;
      case "bigint": return ["i", v.toString()];
      case "symbol": case "function": throw cloneError(v);
    }
    if (v === null) return null;
    if (seen.has(v)) return ["r", seen.get(v)];
    var id = next++;
    seen.set(v, id);
    var i, keys, props;
    if (Array.isArray(v)) {
      keys = Object.keys(v);
      props = [];
      for (i = 0; i < keys.length; i++) props.push(keys[i], enc(v[keys[i]]));
      return ["a", id, v.length, props];
    }
    var tag = toStr.call(v);
    if (tag === "[object Date]") return ["d", id, enc(v.getTime())];
    if (tag === "[object RegExp]") return ["x", id, v.source, v.flags];
    if (tag === "[object Map]") {
      var es = [];
      v.forEach(function (val, k) { es.push(enc(k), enc(val)); });
      return ["m", id, es];
    }
    if (tag === "[object Set]") {
      var ss = [];
      v.forEach(function (val) { ss.push(enc(val)); });
      return ["s", id, ss];
    }
    if (v instanceof ArrayBuffer) return ["B", id, bytesOf(new Uint8Array(v))];
    if (ArrayBuffer.isView(v)) {
      var kind = v instanceof DataView ? "DataView" : v[Symbol.toStringTag];
      return ["T", id, kind, bytesOf(v)];
    }
    if (tag === "[object Boolean]" || tag === "[object Number]" || tag === "[object String]" || tag === "[object BigInt]") {
      return ["p", id, enc(v.valueOf())];
    }
    if (v instanceof Error) {
      var name = ERROR_NAMES.indexOf(v.name) >= 0 ? v.name : "Error";
      var out = ["e", id, name, v.message === undefined ? "" : String(v.message), typeof v.stack === "string" ? v.stack : null];
      if (Object.prototype.hasOwnProperty.call(v, "cause")) out.push(enc(v.cause));
      return out;
    }
    keys = Object.keys(v);
    props = [];
    for (i = 0; i < keys.length; i++) props.push(keys[i], enc(v[keys[i]]));
    return ["o", id, props];
  }
  return JSON.stringify(enc(value));
}

function bytesFrom(s) { return new Uint8Array(Buf.from(s, "latin1")); }

function decode(wire) {
  var refs = [];
  function dec(n) {
    if (n === null || typeof n !== "object") return n;
    var i, o;
    switch (n[0]) {
      case "u": return undefined;
      case "n": return n[1] === "-0" ? -0 : Number(n[1]);
      case "i": return BigInt(n[1]);
      case "r": return refs[n[1]];
      case "a":
        o = refs[n[1]] = new Array(n[2]);
        for (i = 0; i < n[3].length; i += 2) o[n[3][i]] = dec(n[3][i + 1]);
        return o;
      case "o":
        o = refs[n[1]] = {};
        for (i = 0; i < n[2].length; i += 2) o[n[2][i]] = dec(n[2][i + 1]);
        return o;
      case "d": return (refs[n[1]] = new Date(dec(n[2])));
      case "x": return (refs[n[1]] = new RegExp(n[2], n[3]));
      case "m":
        o = refs[n[1]] = new Map();
        for (i = 0; i < n[2].length; i += 2) { var k = dec(n[2][i]); o.set(k, dec(n[2][i + 1])); }
        return o;
      case "s":
        o = refs[n[1]] = new Set();
        for (i = 0; i < n[2].length; i++) o.add(dec(n[2][i]));
        return o;
      case "B": return (refs[n[1]] = bytesFrom(n[2]).buffer);
      case "T": {
        var b = bytesFrom(n[3]).buffer;
        var C = n[2] === "DataView" ? DataView : g[n[2]];
        if (typeof C !== "function") C = Uint8Array;
        var len = C === DataView ? b.byteLength : b.byteLength / (C.BYTES_PER_ELEMENT || 1);
        return (refs[n[1]] = C === DataView ? new DataView(b) : new C(b, 0, len));
      }
      case "p": return (refs[n[1]] = Object(dec(n[2])));
      case "e": {
        var C2 = g[n[2]];
        if (typeof C2 !== "function") C2 = Error;
        o = refs[n[1]] = new C2(n[3]);
        if (n[4] !== null) Object.defineProperty(o, "stack", { value: n[4], writable: true, configurable: true });
        else delete o.stack;
        if (n.length > 5) Object.defineProperty(o, "cause", { value: dec(n[5]), writable: true, configurable: true });
        return o;
      }
    }
    return undefined;
  }
  return dec(JSON.parse(wire));
}

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}

// ------------------------------------------------------------- the parent
function toPath(filename) {
  if (filename !== null && typeof filename === "object" && typeof filename.href === "string") {
    filename = filename.href;
  }
  if (typeof filename !== "string") {
    throw codeError(TypeError, 'The "filename" argument must be of type string or an instance of URL. Received ' + (filename === null ? "null" : typeof filename), "ERR_INVALID_ARG_TYPE");
  }
  if (filename.slice(0, 5) === "file:") {
    var cjs = g[Symbol.for("kataan.cjs")];
    return cjs.builtin("url").fileURLToPath(filename);
  }
  var path = g.path;
  if (!path.isAbsolute(filename) && !/^\.\.?[\\/]/.test(filename)) {
    throw codeError(TypeError, "The worker script or module filename must be an absolute path or a relative path starting with './' or '../'. Received \"" + filename + "\"", "ERR_WORKER_PATH");
  }
  return path.resolve(filename);
}

function envPairs(env) {
  if (env === null || typeof env !== "object") return undefined;
  return Object.keys(env).map(function (k) { return [k, String(env[k])]; });
}

function Worker(filename, options) {
  if (!(this instanceof Worker)) throw new TypeError("Class constructor Worker cannot be invoked without 'new'");
  EE.call(this);
  options = options || {};
  if (options.eval) {
    throw codeError(Error, "Worker { eval: true } is not supported by this runtime", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM");
  }
  var file = toPath(filename);
  var wire = encode(options.workerData);
  var self = this;
  this._exited = false;
  this._waiters = [];
  var started = h.workerStart(file, wire, (options.argv || []).map(String), envPairs(options.env), function (kind, a) {
    if (kind === "online") self.emit("online");
    else if (kind === "message") self.emit("message", decode(a));
    else if (kind === "error") self.emit("error", decode(a));
    else if (kind === "exit") {
      self._exited = true;
      self.threadId = -1;
      h.workerGone(self._id);
      var ws = self._waiters;
      self._waiters = [];
      self.emit("exit", a);
      for (var i = 0; i < ws.length; i++) ws[i](a);
    }
  });
  this._id = started.id;
  this.threadId = started.threadId;
  this.resourceLimits = {};
}
Object.setPrototypeOf(Worker.prototype, EE.prototype);
Object.setPrototypeOf(Worker, EE);
Worker.prototype.postMessage = function postMessage(value) {
  if (arguments.length === 0) throw codeError(TypeError, 'The "value" argument must be specified', "ERR_MISSING_ARGS");
  var wire = encode(value);
  if (!this._exited) h.workerPost(this._id, wire);
};
Worker.prototype.terminate = function terminate(cb) {
  var self = this;
  var p = new Promise(function (resolve) {
    if (self._exited) { resolve(undefined); return; }
    self._waiters.push(resolve);
    h.workerTerminate(self._id);
  });
  if (typeof cb === "function") p.then(function (code) { cb(null, code); });
  return p;
};
Worker.prototype.ref = function ref() { if (!this._exited) h.refSource(this._id, true); };
Worker.prototype.unref = function unref() { if (!this._exited) h.refSource(this._id, false); };

// ------------------------------------------------------------- the worker
var parentPort = null;
var workerData = info.isMain ? null : (info.data === undefined ? undefined : decode(info.data));
if (!info.isMain) {
  parentPort = new EE();
  var closed = false;
  var refed = false;
  var syncRef = function () {
    var want = !closed && parentPort.listenerCount("message") > 0 && parentPort._refable !== false;
    if (want !== refed) { refed = want; h.portRef(want); }
  };
  parentPort.on("newListener", function (ev) { if (ev === "message") g.queueMicrotask(syncRef); });
  parentPort.on("removeListener", function (ev) { if (ev === "message") g.queueMicrotask(syncRef); });
  parentPort.postMessage = function postMessage(value) {
    if (arguments.length === 0) throw codeError(TypeError, 'The "value" argument must be specified', "ERR_MISSING_ARGS");
    var wire = encode(value);
    if (!closed) h.portPost(wire);
  };
  parentPort.close = function close() {
    if (closed) return;
    closed = true;
    syncRef();
    g.process.nextTick(function () { parentPort.emit("close"); });
  };
  parentPort.start = function start() {};
  parentPort.ref = function ref() { parentPort._refable = true; syncRef(); };
  parentPort.unref = function unref() { parentPort._refable = false; syncRef(); };
  h.workerCodec(function (wire) {
    if (closed) return;
    parentPort.emit("message", decode(wire));
  }, function (err) {
    try { return encode(err); } catch (e) { return encode(String(err)); }
  });

  // `process.exit()` ends this worker, not the process.
  var proc = g.process;
  if (proc) {
    var exiting = false;
    proc.exit = function exit(code) {
      if (code !== undefined) proc.exitCode = code;
      var c = proc.exitCode === undefined ? 0 : Number(proc.exitCode) | 0;
      if (!exiting) {
        exiting = true;
        proc._exiting = true;
        try { proc.emit("exit", c); } catch (e) { /* the exit stands */ }
      }
      h.workerExit(c);
    };
    proc.reallyExit = proc.exit;
    // An uncaught error no listener handled ends this worker (the parent
    // sees 'error', then 'exit' 1), not the process.
    proc[Symbol.for("kataan.onFatal")] = function (err) { throw err; };
    if (info.env) {
      var env = {};
      for (var i = 0; i < info.env.length; i++) env[info.env[i][0]] = info.env[i][1];
      proc.env = env;
    }
  }
}

var envData = new Map();
lib.worker_threads = {
  Worker: Worker,
  isMainThread: info.isMain,
  parentPort: parentPort,
  workerData: workerData,
  threadId: info.threadId,
  resourceLimits: {},
  SHARE_ENV: Symbol.for("nodejs.worker_threads.SHARE_ENV"),
  markAsUntransferable: function () {},
  isMarkedAsUntransferable: function () { return false; },
  setEnvironmentData: function (k, v) { if (v === undefined) envData.delete(k); else envData.set(k, v); },
  getEnvironmentData: function (k) { return envData.get(k); }
};
})
