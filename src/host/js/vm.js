// node:vm: `Script`, contexts (`createContext` / `isContext`, the
// `runIn*Context` functions) and `compileFunction`, over the native half
// in src/host/vm.rs. A context is a separate realm (its own built-ins)
// whose global object is the contextified object itself (see
// src/nbexec/vm_context.rs). `SourceTextModule` / `SyntheticModule` are
// not here, as in Node without `--experimental-vm-modules`. Loaded on
// first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var hv = h.vm;
var hCompile = hv.compile, hContextify = hv.contextify, hIsContext = hv.isContext, hRun = hv.run;
var hSetGlobalProxy = hv.setGlobalProxy;
var ProxyCtor = g.Proxy;
var ReflectSet = g.Reflect.set, ReflectDeleteProperty = g.Reflect.deleteProperty;
var ReflectOwnKeys = g.Reflect.ownKeys, ReflectDefineProperty = g.Reflect.defineProperty;
var ReflectGetOwnPropertyDescriptor = g.Reflect.getOwnPropertyDescriptor;
var Buf = g.Buffer;
var ArrayBufferIsView = g.ArrayBuffer.isView;
var isArray = g.Array.isArray;

var DEFAULT_FILENAME = "evalmachine.<anonymous>";
// A Script's compiled id and code live in a private field of its own (see
// `ContextifyScript`), and a context's options in its realm: no table keeps
// a Script or a context alive.
var scriptState, setScriptState;

var constants = Object.freeze(Object.create(null, {
  USE_MAIN_CONTEXT_DEFAULT_LOADER: { value: Symbol("vm_dynamic_import_main_context_default"), enumerable: true },
  DONT_CONTEXTIFY: { value: Symbol("vm_context_no_contextify"), enumerable: true }
}));

// ------------------------------------------------------------ validation
function received(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    var c = v.constructor;
    return c && c.name ? "an instance of " + c.name : h.nativeUtil ? h.nativeUtil.inspect(v, { depth: -1 }) : "an object";
  }
  var s = typeof v === "string" ? "'" + (v.length > 25 ? v.slice(0, 25) + "..." : v) + "'" :
    typeof v === "symbol" ? v.toString() : typeof v === "bigint" ? v + "n" : String(v);
  return "type " + typeof v + " (" + s + ")";
}
function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function argType(name, what, v, property) {
  return codeError(TypeError, 'The "' + name + '" ' + (property ? "property" : "argument") +
    " must be " + what + ". Received " + received(v), "ERR_INVALID_ARG_TYPE");
}
function isProperty(name) { return name.indexOf(".") !== -1; }
function validateString(v, name) {
  if (typeof v !== "string") throw argType(name, "of type string", v, isProperty(name));
}
function validateBoolean(v, name) {
  if (typeof v !== "boolean") throw argType(name, "of type boolean", v, isProperty(name));
}
function validateObject(v, name) {
  if (v === null || typeof v !== "object") throw argType(name, "of type object", v, isProperty(name));
}
function validateInt32(v, name) {
  if (typeof v !== "number") throw argType(name, "of type number", v, isProperty(name));
  if (v !== Math.floor(v)) {
    throw codeError(RangeError, 'The value of "' + name + '" is out of range. It must be an integer. Received ' + v, "ERR_OUT_OF_RANGE");
  }
  if (v < -2147483648 || v > 2147483647) {
    throw codeError(RangeError, 'The value of "' + name + '" is out of range. It must be >= -2147483648 && <= 2147483647. Received ' + v, "ERR_OUT_OF_RANGE");
  }
}
function validateTimeout(v) {
  if (v === undefined) return;
  var name = "options.timeout";
  if (typeof v !== "number") throw argType(name, "of type number", v, true);
  if (v !== Math.floor(v)) {
    throw codeError(RangeError, 'The value of "' + name + '" is out of range. It must be an integer. Received ' + v, "ERR_OUT_OF_RANGE");
  }
  if (v < 1 || v > 4294967295) {
    throw codeError(RangeError, 'The value of "' + name + '" is out of range. It must be >= 1 && <= 4294967295. Received ' + v, "ERR_OUT_OF_RANGE");
  }
}
function validateOneOf(v, name, list, shown) {
  if (list.indexOf(v) === -1) {
    throw codeError(TypeError, "The property '" + name + "' must be one of: " + shown + ". Received " +
      (typeof v === "string" ? "'" + v + "'" : String(v)), "ERR_INVALID_ARG_VALUE");
  }
}
function validateBuffer(v, name) {
  if (!ArrayBufferIsView(v)) {
    throw argType(name, "an instance of Buffer, TypedArray, or DataView", v, true);
  }
}
function contextArg(c, name) {
  if (!hIsContext(c)) {
    throw argType(name, "an vm.Context", c, isProperty(name));
  }
}

// ------------------------------------------------------------ cached data
// Not V8's code cache: a tag that a Script given it back accepts (the code
// is compiled anew either way). Like V8's, it checks the source's length,
// not its text.
function cacheFor(code) {
  var b = Buf.alloc(12);
  b.write("KTVM", 0, "latin1");
  b.writeUInt32LE(1, 4);
  b.writeUInt32LE(code.length >>> 0, 8);
  return b;
}
function cacheAccepted(data, code) {
  var b = Buf.from(data.buffer, data.byteOffset, data.byteLength);
  return b.length === 12 && b.toString("latin1", 0, 4) === "KTVM" && b.readUInt32LE(4) === 1 &&
    b.readUInt32LE(8) === (code.length >>> 0);
}

function sourceMapURL(code) {
  var re = /\/[*/][#@][ \t]+sourceMappingURL=([^\s'"*]+)[ \t]*(?:\*\/)?[ \t]*$/gm;
  var m, url;
  while ((m = re.exec(code)) !== null) url = m[1];
  return url;
}

// ------------------------------------------------------------ running
function runOptions(options) {
  if (options === undefined) options = {};
  else validateObject(options, "options");
  var displayErrors = options.displayErrors;
  if (displayErrors === undefined) displayErrors = true;
  else validateBoolean(displayErrors, "options.displayErrors");
  if (options.breakOnSigint !== undefined) validateBoolean(options.breakOnSigint, "options.breakOnSigint");
  validateTimeout(options.timeout);
  return { displayErrors: displayErrors, timeout: options.timeout };
}

function runScript(script, context, o) {
  var s = scriptState(script);
  if (s === undefined) {
    throw codeError(TypeError, "Illegal invocation", "ERR_INVALID_THIS");
  }
  // (A context made with `microtaskMode: "afterEvaluate"` runs its jobs
  // after each evaluation: its realm says so.)
  return hRun(s.id, context, s.filename, s.lineSub, o.timeout, o.displayErrors, false);
}

// ------------------------------------------------------------ Script
// (Node's `Script` extends its native `ContextifyScript`, which has
// `createCachedData`.)
class ContextifyScript {
  #state;
  static {
    scriptState = function (o) {
      return o !== null && typeof o === "object" && #state in o ? o.#state : undefined;
    };
    setScriptState = function (o, s) {
      o.#state = s;
    };
  }
  createCachedData() {
    var s = scriptState(this);
    if (s === undefined) throw codeError(TypeError, "Illegal invocation", "ERR_INVALID_THIS");
    return cacheFor(s.code);
  }
  // The native runner under `Script`'s: (context or null for this one,
  // timeout, displayErrors).
  runInContext() {
    var context = arguments[0], timeout = arguments[1], displayErrors = arguments[2];
    if (context !== null && context !== undefined) contextArg(context, "contextifiedObject");
    return runScript(this, context == null ? null : context, {
      timeout: timeout === undefined || timeout < 0 ? undefined : timeout,
      displayErrors: displayErrors === undefined ? true : !!displayErrors
    });
  }
}
// (Native methods: enumerable.)
["createCachedData", "runInContext"].forEach(function (k) {
  Object.defineProperty(ContextifyScript.prototype, k, { enumerable: true });
});

class Script extends ContextifyScript {
  constructor(code, options = {}) {
    super();
    code = "" + code;
    if (typeof options === "string") options = { filename: options };
    else if (options === undefined) options = {};
    else validateObject(options, "options");
    var filename = options.filename === undefined ? DEFAULT_FILENAME : options.filename;
    var lineOffset = options.lineOffset === undefined ? 0 : options.lineOffset;
    var columnOffset = options.columnOffset === undefined ? 0 : options.columnOffset;
    var cachedData = options.cachedData;
    var produceCachedData = options.produceCachedData === undefined ? false : options.produceCachedData;
    var displayErrors = options.displayErrors === undefined ? true : options.displayErrors;
    validateString(filename, "options.filename");
    validateInt32(lineOffset, "options.lineOffset");
    validateInt32(columnOffset, "options.columnOffset");
    if (cachedData !== undefined) validateBuffer(cachedData, "options.cachedData");
    validateBoolean(produceCachedData, "options.produceCachedData");
    validateBoolean(displayErrors, "options.displayErrors");
    var id = hCompile(code, filename, lineOffset, columnOffset, displayErrors);
    setScriptState(this, {
      id: id, code: code, filename: filename,
      lineSub: lineOffset < 0 ? -lineOffset : 0
    });
    if (cachedData !== undefined) this.cachedDataRejected = !cacheAccepted(cachedData, code);
    if (produceCachedData) {
      this.cachedData = cacheFor(code);
      this.cachedDataProduced = true;
    }
    this.sourceMapURL = sourceMapURL(code);
  }

  runInThisContext(options) {
    return runScript(this, null, runOptions(options));
  }

  runInContext(contextifiedObject, options) {
    validateObject(contextifiedObject, "object");
    contextArg(contextifiedObject, "contextifiedObject");
    return runScript(this, contextifiedObject, runOptions(options));
  }

  runInNewContext(contextObject, options) {
    var context = createContext(contextObject, newContextOptions(options));
    return this.runInContext(context, options);
  }
}

function createScript(code, options) {
  return new Script(code, options);
}

// ------------------------------------------------------------ contexts
function isContext(object) {
  validateObject(object, "object");
  return hIsContext(object);
}

function createContext(contextObject = {}, options = {}) {
  if (contextObject === undefined) contextObject = {};
  if (options === undefined) options = {};
  else validateObject(options, "options");
  var name = options.name, origin = options.origin, codeGeneration = options.codeGeneration;
  var microtaskMode = options.microtaskMode;
  if (name !== undefined) validateString(name, "options.name");
  if (origin !== undefined) validateString(origin, "options.origin");
  var strings = true;
  if (codeGeneration !== undefined) {
    validateObject(codeGeneration, "options.codeGeneration");
    if (codeGeneration.strings !== undefined) {
      validateBoolean(codeGeneration.strings, "options.codeGeneration.strings");
      strings = codeGeneration.strings;
    }
    if (codeGeneration.wasm !== undefined) validateBoolean(codeGeneration.wasm, "options.codeGeneration.wasm");
  }
  validateOneOf(microtaskMode, "options.microtaskMode", ["afterEvaluate", undefined], "'afterEvaluate', undefined");
  if (contextObject === constants.DONT_CONTEXTIFY) {
    return hContextify(null, strings, microtaskMode === "afterEvaluate");
  }
  validateObject(contextObject, "object");
  if (hIsContext(contextObject)) return contextObject;
  var builtins = hContextify(contextObject, strings, microtaskMode === "afterEvaluate");
  hSetGlobalProxy(contextObject, globalProxy(contextObject, builtins));
  return contextObject;
}

// The context's `globalThis` (and global `this`): the contextified object,
// with the context's built-ins (the properties of the global object its
// realm was built with, the proxy's target) behind it, as Node's global
// proxy is.
function globalProxy(sandbox, builtins) {
  return new ProxyCtor(builtins, {
    get: function (t, k) {
      return k in sandbox ? sandbox[k] : t[k];
    },
    set: function (t, k, v) {
      return ReflectSet(sandbox, k, v);
    },
    has: function (t, k) {
      return k in sandbox || k in t;
    },
    deleteProperty: function (t, k) {
      return ReflectDeleteProperty(sandbox, k);
    },
    ownKeys: function (t) {
      var keys = ReflectOwnKeys(sandbox);
      var own = ReflectOwnKeys(t);
      for (var i = 0; i < own.length; i++) {
        if (keys.indexOf(own[i]) === -1) keys.push(own[i]);
      }
      return keys;
    },
    getOwnPropertyDescriptor: function (t, k) {
      var d = ReflectGetOwnPropertyDescriptor(sandbox, k);
      if (d === undefined) return ReflectGetOwnPropertyDescriptor(t, k);
      // (Reported non-configurable only as the target has it, as a proxy
      // must.)
      if (!d.configurable) {
        var td = ReflectGetOwnPropertyDescriptor(t, k);
        if (td === undefined || td.configurable) d.configurable = true;
      }
      return d;
    },
    defineProperty: function (t, k, d) {
      if (!ReflectDefineProperty(sandbox, k, d)) return false;
      // (A non-configurable one must be the target's too.)
      if (d.configurable === false || (d.configurable === undefined && ReflectGetOwnPropertyDescriptor(t, k) === undefined)) {
        ReflectDefineProperty(t, k, ReflectGetOwnPropertyDescriptor(sandbox, k));
      }
      return true;
    }
  });
}

// `runInNewContext`'s options naming the new context's.
function newContextOptions(options) {
  if (options === undefined || typeof options === "string") return undefined;
  validateObject(options, "options");
  return {
    name: options.contextName,
    origin: options.contextOrigin,
    codeGeneration: options.contextCodeGeneration,
    microtaskMode: options.microtaskMode
  };
}

function scriptOptions(options) {
  if (typeof options === "string") return { filename: options };
  return options;
}

function runInThisContext(code, options) {
  options = scriptOptions(options);
  return createScript(code, options).runInThisContext(options);
}

function runInContext(code, contextifiedObject, options) {
  validateObject(contextifiedObject, "object");
  contextArg(contextifiedObject, "contextifiedObject");
  options = scriptOptions(options);
  return createScript(code, options).runInContext(contextifiedObject, options);
}

function runInNewContext(code, contextObject, options) {
  options = scriptOptions(options);
  var context = createContext(contextObject, newContextOptions(options));
  return createScript(code, options).runInContext(context, options);
}

// ------------------------------------------------------------ compileFunction
function compileFunction(code, params, options = {}) {
  validateString(code, "code");
  if (params === undefined) params = [];
  else if (!isArray(params)) throw argType("params", "an instance of Array", params, false);
  for (var i = 0; i < params.length; i++) validateString(params[i], "params[" + i + "]");
  if (options === undefined) options = {};
  else validateObject(options, "options");
  var filename = options.filename === undefined ? "" : options.filename;
  var lineOffset = options.lineOffset === undefined ? 0 : options.lineOffset;
  var columnOffset = options.columnOffset === undefined ? 0 : options.columnOffset;
  var produceCachedData = options.produceCachedData === undefined ? false : options.produceCachedData;
  var parsingContext = options.parsingContext;
  var extensions = options.contextExtensions === undefined ? [] : options.contextExtensions;
  validateString(filename, "options.filename");
  validateInt32(lineOffset, "options.lineOffset");
  validateInt32(columnOffset, "options.columnOffset");
  if (options.cachedData !== undefined) validateBuffer(options.cachedData, "options.cachedData");
  validateBoolean(produceCachedData, "options.produceCachedData");
  if (parsingContext !== undefined) {
    validateObject(parsingContext, "options.parsingContext");
    contextArg(parsingContext, "options.parsingContext");
  }
  if (!isArray(extensions)) throw argType("options.contextExtensions", "an instance of Array", extensions, true);
  for (var j = 0; j < extensions.length; j++) validateObject(extensions[j], "options.contextExtensions[" + j + "]");
  // The function, inside one `with` per extension object.
  var head = "", tail = "\n})";
  if (extensions.length) {
    var names = [];
    for (var k = 0; k < extensions.length; k++) names.push("__kataan_vm_ext" + k);
    head = "(function (" + names.join(", ") + ") { with (" + names.join(") with (") + ") return ";
    tail = "\n}); })";
  }
  head += "(function (" + params.join(", ") + ") {";
  var file = filename || DEFAULT_FILENAME;
  var id = hCompile(code, file, lineOffset, columnOffset, true, head, tail);
  var fn = hRun(id, parsingContext === undefined ? null : parsingContext, file,
    lineOffset < 0 ? -lineOffset : 0, undefined, true, false);
  if (extensions.length) fn = fn.apply(undefined, extensions);
  if (options.cachedData !== undefined) fn.cachedDataRejected = !cacheAccepted(options.cachedData, code);
  if (produceCachedData) {
    fn.cachedDataProduced = true;
    fn.cachedData = cacheFor(code);
  }
  return fn;
}

// ------------------------------------------------------------ measureMemory
var warnedMeasure = false;
function measureMemory(options = {}) {
  if (options === undefined) options = {};
  else validateObject(options, "options");
  var mode = options.mode === undefined ? "summary" : options.mode;
  var execution = options.execution === undefined ? "default" : options.execution;
  validateOneOf(mode, "options.mode", ["summary", "detailed"], "'summary', 'detailed'");
  validateOneOf(execution, "options.execution", ["default", "eager"], "'default', 'eager'");
  if (!warnedMeasure) {
    warnedMeasure = true;
    if (g.process && typeof g.process.emitWarning === "function") {
      g.process.emitWarning("vm.measureMemory is an experimental feature and might change at any time", "ExperimentalWarning");
    }
  }
  // An estimate: what the process reports of its heap.
  var used = 0;
  try { used = g.process.memoryUsage().heapUsed; } catch (e) { used = 0; }
  var total = { jsMemoryEstimate: used, jsMemoryRange: [used, used] };
  var result = { total: total };
  if (mode === "detailed") {
    result.current = { jsMemoryEstimate: used, jsMemoryRange: [used, used] };
    result.other = [];
  }
  return Promise.resolve(result);
}

return {
  Script: Script,
  createContext: createContext,
  createScript: createScript,
  runInContext: runInContext,
  runInNewContext: runInNewContext,
  runInThisContext: runInThisContext,
  isContext: isContext,
  compileFunction: compileFunction,
  measureMemory: measureMemory,
  constants: constants
};
})
