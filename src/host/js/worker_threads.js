// node:worker_threads (ROADMAP §4.5): Worker runs a file (or an `eval`
// source) in an interpreter on a thread of its own (src/host/worker.rs).
// The Worker and its `parentPort` are the two ends of a MessagePort pair
// (src/host/js/messaging.js); messages are structured clones made by the
// engine (src/nbexec/structured_clone.rs), with transfer lists, shared
// memory and transferable ports.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
if (typeof h.workerInfo !== "function") return;
var info = h.workerInfo();

// The messaging internals (installing the deferred MessagePort group).
var M_CACHE;
function messaging() {
  if (!M_CACHE) M_CACHE = h.messaging();
  return M_CACHE;
}

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function received(v) {
  return v === null ? "null" : typeof v === "object" ? "an instance of " + ((v.constructor && v.constructor.name) || "Object") : "type " + typeof v + " (" + String(v) + ")";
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

var LIMIT_KEYS = ["maxYoungGenerationSizeMb", "maxOldGenerationSizeMb", "codeRangeSizeMb", "stackSizeMb"];
var LIMIT_DEFAULTS = [48, 2048, 0, 4];
function limitsOf(rl) {
  var given = {};
  if (rl === undefined) return given;
  if (rl === null || typeof rl !== "object") {
    throw codeError(TypeError, 'The "options.resourceLimits" property must be of type object. Received ' + received(rl), "ERR_INVALID_ARG_TYPE");
  }
  for (var i = 0; i < LIMIT_KEYS.length; i++) {
    var v = rl[LIMIT_KEYS[i]];
    if (typeof v === "number") given[LIMIT_KEYS[i]] = v;
  }
  return given;
}
function fullLimits(given) {
  var out = {};
  for (var i = 0; i < LIMIT_KEYS.length; i++) {
    out[LIMIT_KEYS[i]] = given[LIMIT_KEYS[i]] !== undefined ? given[LIMIT_KEYS[i]] : LIMIT_DEFAULTS[i];
  }
  return out;
}

var envData = new Map();

class Worker extends EE {
constructor(filename, options = undefined) {
  super();
  options = options || {};
  var isEval = !!options.eval;
  var spec;
  if (isEval) {
    if (typeof filename !== "string") {
      throw codeError(TypeError, 'The "filename" argument must be of type string. Received ' + received(filename), "ERR_INVALID_ARG_TYPE");
    }
    spec = filename;
  } else {
    spec = toPath(filename);
  }
  var given = limitsOf(options.resourceLimits);
  var M = messaging();
  var ids = h.portPair();
  var port = M.makePort(ids[0]);
  h.portDetach(ids[1]);
  var self = this;
  this._exited = false;
  this._waiters = [];
  this._port = port;
  // The worker's messages, re-emitted; the port itself does not keep this
  // thread alive (the worker's own source does, until it exits).
  port.addEventListener("message", function (e) { self.emit("message", e.data); });
  port.addEventListener("messageerror", function (e) { self.emit("messageerror", e.data); });
  port.unref();
  var started = h.workerStart(spec, isEval, [options.workerData, envData], options.transferList,
    (options.argv || []).map(String), envPairs(options.env), function (kind, a) {
      if (kind === "online") self.emit("online");
      else if (kind === "error") self.emit("error", a);
      else if (kind === "exit") {
        self._exited = true;
        self._threadId = -1;
        self._limits = {};
        h.workerGone(self._id);
        port.close();
        var ws = self._waiters;
        self._waiters = [];
        self.emit("exit", a);
        for (var i = 0; i < ws.length; i++) ws[i](a);
      }
    }, ids[1], given);
  this._id = started.id;
  this._threadId = started.threadId;
  this._limits = fullLimits(given);
}
postMessage(...args) {
  if (args.length === 0) throw codeError(TypeError, 'The "value" argument must be specified', "ERR_MISSING_ARGS");
  this._port.postMessage(args[0], args[1]);
}
terminate(cb) {
  var self = this;
  var p = new Promise(function (resolve) {
    if (self._exited) { resolve(undefined); return; }
    self._waiters.push(resolve);
    h.workerTerminate(self._id);
  });
  if (typeof cb === "function") p.then(function (code) { cb(null, code); });
  return p;
}
ref() { if (!this._exited) h.refSource(this._id, true); }
unref() { if (!this._exited) h.refSource(this._id, false); }
get threadId() { return this._threadId; }
get resourceLimits() { return this._limits; }
// (The worker's stdio is not piped to its parent: no streams.)
get stdin() { return null; }
get stdout() { return null; }
get stderr() { return null; }
getHeapSnapshot(options) {
  return Promise.reject(codeError(Error, "The getHeapSnapshot() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED"));
}
}

// ------------------------------------------------------------- the worker
var parentPort = null;
var workerData = null;
var resourceLimits = {};
if (!info.isMain) {
  var M = messaging();
  h.portAdopt(info.port);
  parentPort = M.makePort(info.port);
  var bundle = info.data;
  workerData = bundle ? bundle[0] : undefined;
  if (bundle && bundle[1] instanceof Map) envData = bundle[1];
  resourceLimits = fullLimits(info.limits || {});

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

function receiveMessageOnPort(port) {
  var M = messaging();
  if (!M.isPort(port)) {
    throw codeError(TypeError, 'The "port" argument must be a MessagePort instance', "ERR_INVALID_ARG_TYPE");
  }
  return M.receive(port);
}

var exportsObj = {
  Worker: Worker,
  isMainThread: info.isMain,
  parentPort: parentPort,
  workerData: workerData,
  threadId: info.threadId,
  resourceLimits: resourceLimits,
  SHARE_ENV: Symbol.for("nodejs.worker_threads.SHARE_ENV"),
  receiveMessageOnPort: receiveMessageOnPort,
  markAsUntransferable: function markAsUntransferable(obj) { h.markUntransferable(obj); },
  isMarkedAsUntransferable: function isMarkedAsUntransferable(obj) { return h.isUntransferable(obj); },
  markAsUncloneable: function markAsUncloneable(obj) {
    if ((typeof obj === "object" && obj !== null) || typeof obj === "function") {
      messaging().markUncloneable(obj);
    }
  },
  moveMessagePortToContext: function moveMessagePortToContext() {
    throw codeError(Error, "The moveMessagePortToContext() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
  },
  postMessageToThread: async function postMessageToThread(threadId, value, transferList, timeout) {
    throw codeError(Error, "The postMessageToThread() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
  },
  setEnvironmentData: function (k, v) { if (v === undefined) envData.delete(k); else envData.set(k, v); },
  getEnvironmentData: function (k) { return envData.get(k); }
};
// (Loading this module installs the deferred messaging group.)
messaging();
["MessageChannel", "MessagePort", "BroadcastChannel"].forEach(function (n) {
  exportsObj[n] = g[n];
});
lib.worker_threads = exportsObj;
})
