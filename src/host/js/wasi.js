// node:wasi (ROADMAP §2.2): the WASI class over the engine's preview1
// implementation (src/wasi/, bridged by src/host/wasi.rs). The generated
// wasiImport functions run each call against the started instance's
// memory.
(function (lib, h) {
"use strict";
if (typeof h.wasiCreate !== "function") return;
var g = globalThis;

function argType(name, what, v) {
  var e = new TypeError("The \"" + name + "\" argument must be " + what + "." +
    (v === undefined ? " Received undefined" : ""));
  e.code = "ERR_INVALID_ARG_TYPE";
  return e;
}

// The sentinel proc_exit throws through the guest to unwind it.
var kExit = { toString: function () { return "WASI proc_exit"; } };

var FUNCS = h.wasiFuncs().split(",").map(function (s) {
  var i = s.indexOf(":");
  return { name: s.slice(0, i), sig: s.slice(i + 1) };
});

function WASI(options) {
  if (!new.target) throw new TypeError("Class constructor WASI cannot be invoked without 'new'");
  if (options === undefined) options = {};
  if (options === null || typeof options !== "object") throw argType("options", "of type object", options);
  var version = options.version;
  if (typeof version !== "string") throw argType("options.version", "of type string", version);
  if (version !== "preview1" && version !== "unstable") {
    var ve = new TypeError("The property 'options.version' must be one of: 'unstable', 'preview1'. Received '" + version + "'");
    ve.code = "ERR_INVALID_ARG_VALUE";
    throw ve;
  }
  if (version === "unstable") {
    var ue = new TypeError("WASI version 'unstable' (wasi_unstable) is not supported; use 'preview1'");
    ue.code = "ERR_INVALID_ARG_VALUE";
    throw ue;
  }
  var args = options.args === undefined ? [] : options.args;
  if (!Array.isArray(args)) throw argType("options.args", "an instance of Array", args);
  var env = options.env === undefined ? {} : options.env;
  if (env === null || typeof env !== "object") throw argType("options.env", "of type object", env);
  var preopens = options.preopens === undefined ? {} : options.preopens;
  if (preopens === null || typeof preopens !== "object") throw argType("options.preopens", "of type object", preopens);
  var returnOnExit = options.returnOnExit === undefined ? true : options.returnOnExit;
  if (typeof returnOnExit !== "boolean") throw argType("options.returnOnExit", "of type boolean", returnOnExit);
  ["stdin", "stdout", "stderr"].forEach(function (k, i) {
    var v = options[k] === undefined ? i : options[k];
    if (typeof v !== "number" || (v | 0) !== v) throw argType("options." + k, "of type number", v);
  });
  var envPairs = [], pre = [];
  Object.keys(env).forEach(function (k) {
    if (env[k] !== undefined) envPairs.push(k, String(env[k]));
  });
  Object.keys(preopens).forEach(function (k) { pre.push(k, String(preopens[k])); });
  var handle = {};
  h.wasiCreate(handle, args.map(String), envPairs, pre);

  var self = this, memory = null;
  this._memory = function (m) { memory = m; };
  this._started = false;
  this._exitCode = 0;
  var imports = Object.create(null);
  FUNCS.forEach(function (f, idx) {
    var sig = f.sig;
    var fn = function () {
      var a = [handle, idx, memory ? memory.buffer : undefined];
      for (var i = 0; i < sig.length; i++) {
        var v = arguments[i];
        a.push(sig.charCodeAt(i) === 73 /* I */ ? String(BigInt.asUintN(64, BigInt(v === undefined ? 0 : v))) : v);
      }
      var r = h.wasiCall.apply(undefined, a);
      if (f.name === "proc_exit") {
        if (!returnOnExit) {
          if (g.process && typeof g.process.exit === "function") g.process.exit(r);
        }
        self._exitCode = r;
        throw kExit;
      }
      return r;
    };
    Object.defineProperty(fn, "name", { value: f.name });
    imports[f.name] = fn;
  });
  this.wasiImport = imports;
}

function checkInstance(wasi, instance) {
  if (wasi._started) {
    var e = new Error("WASI instance has already started");
    e.code = "ERR_WASI_ALREADY_STARTED";
    throw e;
  }
  var WA = g.WebAssembly;
  if (!WA || !(instance instanceof WA.Instance)) throw argType("instance", "an instance of WebAssembly.Instance", instance);
  var ex = instance.exports;
  var mem = ex.memory;
  if (!(mem instanceof WA.Memory)) throw argType("instance.exports.memory", "an instance of WebAssembly.Memory", mem);
  wasi._memory(mem);
  return ex;
}

WASI.prototype.start = function start(instance) {
  var ex = checkInstance(this, instance);
  if (typeof ex._start !== "function") throw argType("instance.exports._start", "of type function", ex._start);
  if (ex._initialize !== undefined) throw argType("instance.exports._initialize", "undefined", ex._initialize);
  this._started = true;
  try {
    ex._start();
  } catch (err) {
    if (err !== kExit) throw err;
  }
  return this._exitCode;
};

WASI.prototype.initialize = function initialize(instance) {
  var ex = checkInstance(this, instance);
  if (ex._start !== undefined) throw argType("instance.exports._start", "undefined", ex._start);
  if (ex._initialize !== undefined && typeof ex._initialize !== "function") {
    throw argType("instance.exports._initialize", "of type function", ex._initialize);
  }
  this._started = true;
  if (ex._initialize !== undefined) ex._initialize();
};

WASI.prototype.getImportObject = function getImportObject() {
  return { wasi_snapshot_preview1: this.wasiImport };
};

// (A class's shape, as Node's: `options = kEmptyObject` (no declared
// parameters), non-enumerable methods, a read-only prototype.)
Object.defineProperty(WASI, "length", { value: 0 });
["start", "initialize", "getImportObject"].forEach(function (k) {
  Object.defineProperty(WASI.prototype, k, { enumerable: false });
});
Object.defineProperty(WASI, "prototype", { writable: false });
lib.wasi = { WASI: WASI };
})
