// `node:util`, completed on its first load: the eager half (`inspect`,
// `format`, `inherits`, `promisify`, `types`) is native (src/host/node.rs,
// src/host/inspect.rs); this adds the rest of Node 22's surface onto the same
// object and returns it.
(function (lib, h) {
"use strict";
var g = globalThis;
var util = h.nativeUtil;
var defProp = Object.defineProperty;

function describeReceived(v) {
  if (v === null || v === undefined) return " Received " + v;
  if (typeof v === "function") return " Received function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    var c = v.constructor;
    return " Received " + (c && c.name ? "an instance of " + c.name : "an object");
  }
  var shown = typeof v === "string" ? "'" + v + "'" : String(v);
  if (shown.length > 28) shown = shown.slice(0, 25) + "...";
  return " Received type " + typeof v + " (" + shown + ")";
}
function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function argType(name, expected, v) {
  return codeError(TypeError, 'The "' + name + '" argument must be ' + expected + "." + describeReceived(v), "ERR_INVALID_ARG_TYPE");
}
function data(key, value) {
  defProp(util, key, { value: value, writable: true, enumerable: true, configurable: true });
}
// A lazily read export, as Node's getter/setter pairs.
function lazy(key, get) {
  defProp(util, key, {
    configurable: true, enumerable: true, get: get,
    set: function (v) { defProp(util, key, { value: v, writable: true, enumerable: true, configurable: true }); }
  });
}
function proc() { return g.process; }
function warn(msg, type, code) {
  var p = proc();
  if (p && typeof p.emitWarning === "function") p.emitWarning(msg, type, code);
}

// The natively loaded functions are data properties, as Node's: each a
// forwarder that loads the formatter on its first call (which then puts the
// real function in its place). Loading it now, from inside this module's
// load, is what the native accessor defers.
function forwarder(k, make) {
  var d = Object.getOwnPropertyDescriptor(util, k);
  if (!d || typeof d.get !== "function") return;
  var real;
  var load = function () { return real || (real = Reflect.apply(d.get, util, [])); };
  data(k, make(load));
}
forwarder("format", function (load) {
  return function format(...args) { return Reflect.apply(load(), this, args); };
});
forwarder("formatWithOptions", function (load) {
  return function formatWithOptions(inspectOptions, ...args) { return Reflect.apply(load(), this, [inspectOptions].concat(args)); };
});
forwarder("stripVTControlCharacters", function (load) {
  return function stripVTControlCharacters(str) { return Reflect.apply(load(), this, [str]); };
});

// ------------------------------------------------------------- deprecate
var warned = Object.create(null);
function deprecate(fn, msg, code, options) {
  if (typeof fn !== "function") throw argType("fn", "of type function", fn);
  if (code !== undefined && typeof code !== "string") throw argType("code", "of type string", code);
  var p = proc();
  if (p && p.noDeprecation === true) return fn;
  var done = false;
  function deprecated(...args) {
    var p = proc();
    if (!done && !(p && p.noDeprecation)) {
      done = true;
      if (code === undefined || !warned[code]) {
        if (code !== undefined) warned[code] = true;
        if (p && p.throwDeprecation) {
          var e = new Error(msg);
          e.name = "DeprecationWarning";
          if (code !== undefined) e.code = code;
          throw e;
        }
        warn(msg, "DeprecationWarning", code);
      }
    }
    if (new.target) return Reflect.construct(fn, args, new.target);
    return Reflect.apply(fn, this, args);
  }
  Object.setPrototypeOf(deprecated, fn);
  if (fn.prototype) deprecated.prototype = fn.prototype;
  return deprecated;
}
data("deprecate", deprecate);

// The legacy type checks, each deprecated as in Node 22.
var legacy = {
  isArray: [Array.isArray, "DEP0044", "Array.isArray()"],
  isBoolean: [function isBoolean(v) { return typeof v === "boolean"; }, "DEP0045", "typeof arg === \"boolean\""],
  isBuffer: [function isBuffer(v) { return g.Buffer ? g.Buffer.isBuffer(v) : false; }, "DEP0046", "Buffer.isBuffer()"],
  isDate: [function isDate(v) { return util.types.isDate(v); }, "DEP0047", "arg instanceof Date"],
  isError: [function isError(v) { return util.types.isNativeError(v) || v instanceof Error; }, "DEP0048", "Object.prototype.toString(arg) === \"[object Error]\" || arg instanceof Error"],
  isFunction: [function isFunction(v) { return typeof v === "function"; }, "DEP0049", "typeof arg === \"function\""],
  isNull: [function isNull(v) { return v === null; }, "DEP0050", "arg === null"],
  isNullOrUndefined: [function isNullOrUndefined(v) { return v === null || v === undefined; }, "DEP0051", "arg === null || arg === undefined"],
  isNumber: [function isNumber(v) { return typeof v === "number"; }, "DEP0052", "typeof arg === \"number\""],
  isObject: [function isObject(v) { return v !== null && typeof v === "object"; }, "DEP0053", "arg && typeof arg === \"object\""],
  isPrimitive: [function isPrimitive(v) { return v === null || (typeof v !== "object" && typeof v !== "function"); }, "DEP0054", "arg === null || (typeof arg !== \"object\" && typeof arg !== \"function\")"],
  isRegExp: [function isRegExp(v) { return util.types.isRegExp(v); }, "DEP0055", "arg instanceof RegExp"],
  isString: [function isString(v) { return typeof v === "string"; }, "DEP0056", "typeof arg === \"string\""],
  isSymbol: [function isSymbol(v) { return typeof v === "symbol"; }, "DEP0057", "typeof arg === \"symbol\""],
  isUndefined: [function isUndefined(v) { return v === undefined; }, "DEP0058", "arg === undefined"]
};
Object.keys(legacy).forEach(function (k) {
  var e = legacy[k];
  // (`isArray` keeps its own name, as Node's wrapper does.)
  var fn = k === "isArray" ? function isArray(v) { return Array.isArray(v); } : e[0];
  data(k, deprecate(fn, "The `util." + k + "` API is deprecated. Please use " + e[2] + " instead.", e[1]));
});
function pad2(n) { return n < 10 ? "0" + n : String(n); }
var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
data("log", deprecate(function log() {
  var d = new Date();
  var time = pad2(d.getHours()) + ":" + pad2(d.getMinutes()) + ":" + pad2(d.getSeconds());
  var line = d.getDate() + " " + MONTHS[d.getMonth()] + " " + time + " - " + util.format.apply(null, arguments);
  g.console.log(line);
}, "util.log is deprecated. Use a third party module instead.", "DEP0059"));

// ------------------------------------------------------------ callbackify
function callbackify(original) {
  if (typeof original !== "function") throw argType("original", "of type function", original);
  function callbackified(...args) {
    var cb = args.pop();
    if (typeof cb !== "function") throw argType("last argument", "of type function", cb);
    var self = this;
    var tick = function (f, a, b) { proc().nextTick(f, a, b); };
    Reflect.apply(original, self, args).then(function (v) { tick(cb, null, v); }, function (err) {
      if (!err) {
        var e = codeError(Error, "Promise was rejected with falsy value", "ERR_FALSY_VALUE_REJECTION");
        e.reason = err;
        err = e;
      }
      tick(cb, err);
    });
  }
  var descriptors = Object.getOwnPropertyDescriptors(original);
  if (typeof descriptors.length.value === "number") descriptors.length.value++;
  if (typeof descriptors.name.value === "string") descriptors.name.value += "Callbackified";
  delete descriptors.prototype;
  Object.defineProperties(callbackified, descriptors);
  Object.setPrototypeOf(callbackified, Object.getPrototypeOf(original));
  return callbackified;
}
data("callbackify", callbackify);

// --------------------------------------------------------------- debuglog
var debugSets;
function debugEnabled(set) {
  if (!debugSets) {
    var env = proc() && proc().env ? String(proc().env.NODE_DEBUG || "") : "";
    debugSets = env.split(/[\s,]+/).filter(Boolean).map(function (s) {
      return new RegExp("^" + s.replace(/[|\\{}()[\]^$+?.]/g, "\\$&").replace(/\*/g, ".*") + "$", "i");
    });
  }
  return debugSets.some(function (re) { return re.test(set); });
}
function debuglog(set, cb) {
  var name = String(set).toUpperCase();
  var enabled;
  function test() {
    if (enabled === undefined) enabled = debugEnabled(name);
    return enabled;
  }
  function debug(...args) {
    if (!test()) return;
    var p = proc();
    var msg = util.formatWithOptions({ colors: false }, ...args);
    if (p && p.stderr) p.stderr.write(name + " " + p.pid + ": " + msg + "\n");
  }
  defProp(debug, "enabled", { configurable: true, enumerable: true, get: test });
  if (typeof cb === "function") cb(debug);
  return debug;
}
data("debuglog", debuglog);
data("debug", debuglog);

// ------------------------------------------------------------ call sites
function getCallSites(frameCount, options) {
  if (frameCount !== null && typeof frameCount === "object") { options = frameCount; frameCount = undefined; }
  var n = frameCount === undefined ? 10 : frameCount;
  if (typeof n !== "number") throw argType("frameCount", "of type number", n);
  if (n < 1 || n > 200 || !Number.isInteger(n)) {
    throw codeError(RangeError, 'The value of "frameCount" is out of range. It must be >= 1 && <= 200. Received ' + n, "ERR_OUT_OF_RANGE");
  }
  var stack = String(new Error().stack || "").split("\n").slice(2);
  var out = [];
  for (var i = 0; i < stack.length && out.length < n; i++) {
    var line = stack[i].trim();
    if (line.slice(0, 3) !== "at ") continue;
    line = line.slice(3);
    var fn = "", loc = line;
    var m = /^(.*?) \((.*)\)$/.exec(line);
    if (m) { fn = m[1]; loc = m[2]; }
    var pos = /^(.*):(\d+):(\d+)$/.exec(loc);
    out.push({
      functionName: fn,
      scriptId: "0",
      scriptName: pos ? pos[1] : loc,
      lineNumber: pos ? Number(pos[2]) : 0,
      column: pos ? Number(pos[3]) : 0
    });
  }
  return out;
}
defProp(getCallSites, "length", { value: 0 });
data("getCallSites", getCallSites);
data("getCallSite", deprecate(getCallSites, "The `util.getCallSite` API is deprecated. Please use `util.getCallSites()` instead.", "DEP0190"));

// ------------------------------------------------------- system errors
// libuv's error names and messages; the numbers are this platform's
// (negated errno values, as libuv reports them).
var MESSAGES = {
  E2BIG: "argument list too long", EACCES: "permission denied", EADDRINUSE: "address already in use",
  EADDRNOTAVAIL: "address not available", EAFNOSUPPORT: "address family not supported",
  EAGAIN: "resource temporarily unavailable", EALREADY: "connection already in progress",
  EBADF: "bad file descriptor", EBUSY: "resource busy or locked", ECANCELED: "operation canceled",
  ECONNABORTED: "software caused connection abort", ECONNREFUSED: "connection refused",
  ECONNRESET: "connection reset by peer", EDESTADDRREQ: "destination address required",
  EEXIST: "file already exists", EFAULT: "bad address in system call argument", EFBIG: "file too large",
  EHOSTUNREACH: "host is unreachable", EINTR: "interrupted system call", EINVAL: "invalid argument",
  EIO: "i/o error", EISCONN: "socket is already connected", EISDIR: "illegal operation on a directory",
  ELOOP: "too many symbolic links encountered", EMFILE: "too many open files", EMLINK: "too many links",
  EMSGSIZE: "message too long", ENAMETOOLONG: "name too long", ENETDOWN: "network is down",
  ENETUNREACH: "network is unreachable", ENFILE: "file table overflow", ENOBUFS: "no buffer space available",
  ENODEV: "no such device", ENOENT: "no such file or directory", ENOMEM: "not enough memory",
  ENOSPC: "no space left on device", ENOSYS: "function not implemented", ENOTCONN: "socket is not connected",
  ENOTDIR: "not a directory", ENOTEMPTY: "directory not empty", ENOTSOCK: "socket operation on non-socket",
  ENOTSUP: "operation not supported on socket", ENOTTY: "inappropriate ioctl for device",
  ENXIO: "no such device or address", EOVERFLOW: "value too large for defined data type",
  EPERM: "operation not permitted", EPIPE: "broken pipe", EPROTO: "protocol error",
  EPROTONOSUPPORT: "protocol not supported", EPROTOTYPE: "protocol wrong type for socket",
  ERANGE: "result too large", EROFS: "read-only file system", ESHUTDOWN: "cannot send after transport endpoint shutdown",
  ESPIPE: "invalid seek", ESRCH: "no such process", ETIMEDOUT: "connection timed out",
  ETXTBSY: "text file is busy", EXDEV: "cross-device link not permitted", EOF: "end of file"
};
var errorMap;
function getSystemErrorMap() {
  if (errorMap) return errorMap;
  errorMap = new Map();
  var os = h.nativeOs;
  var errno = os && os.constants && os.constants.errno ? os.constants.errno : {};
  Object.keys(errno).forEach(function (name) {
    errorMap.set(-errno[name], [name, MESSAGES[name] || "unknown error"]);
  });
  errorMap.set(-4095, ["EOF", MESSAGES.EOF]);
  return errorMap;
}
function validateErrno(err) {
  if (typeof err !== "number") throw argType("err", "of type number", err);
  if (err >= 0 || !Number.isSafeInteger(err)) {
    throw codeError(RangeError, 'The value of "err" is out of range. It must be a negative integer. Received ' + err, "ERR_OUT_OF_RANGE");
  }
}
data("getSystemErrorMap", getSystemErrorMap);
data("getSystemErrorName", function getSystemErrorName(err) {
  validateErrno(err);
  var e = getSystemErrorMap().get(err);
  return e ? e[0] : "Unknown system error " + err;
});
data("getSystemErrorMessage", function getSystemErrorMessage(err) {
  validateErrno(err);
  var e = getSystemErrorMap().get(err);
  return e ? e[1] : "Unknown system error " + err;
});

// ------------------------------------------------------------- strings
data("toUSVString", function toUSVString(input) { return String(input).toWellFormed(); });
data("parseEnv", function parseEnv(content) {
  if (typeof content !== "string") throw argType("content", "of type string", content);
  void (proc() && proc().on);
  return h.parseEnv(content);
});
// Whether `stream` takes colours, as Node decides it.
function colorize(stream) {
  var p = proc();
  var env = p && p.env ? p.env : {};
  if (env.FORCE_COLOR !== undefined) return env.FORCE_COLOR !== "0" && env.FORCE_COLOR !== "false";
  if (env.NO_COLOR !== undefined || env.NODE_DISABLE_COLORS !== undefined || env.TERM === "dumb") return false;
  return !!(stream && stream.isTTY && (typeof stream.hasColors !== "function" || stream.hasColors()));
}
function styleText(format, text) {
  var options = arguments[2];
  if (typeof text !== "string") throw argType("text", "of type string", text);
  var validateStream = true, stream;
  if (options !== undefined) {
    if (options === null || typeof options !== "object") throw argType("options", "of type object", options);
    if (options.validateStream !== undefined) validateStream = !!options.validateStream;
    stream = options.stream;
  }
  var p = proc();
  if (stream === undefined && p) stream = p.stdout;
  var formats = Array.isArray(format) ? format : [format];
  var colors = util.inspect.colors;
  var left = "", right = "";
  for (var i = 0; i < formats.length; i++) {
    var f = formats[i];
    if (f === "none") continue;
    var codes = colors[f];
    if (!codes) {
      throw codeError(TypeError, 'The argument \'format\' must be one of: ' + Object.keys(colors).map(function (c) { return "'" + c + "'"; }).join(", ") + ". Received " + (typeof f === "string" ? "'" + f + "'" : String(f)), "ERR_INVALID_ARG_VALUE");
    }
    left += "\u001b[" + codes[0] + "m";
    right = "\u001b[" + codes[1] + "m" + right;
  }
  if (validateStream && !colorize(stream)) return text;
  return left + text + right;
}
data("styleText", styleText);

// ------------------------------------------------------- abort helpers
var abortedFn = async function aborted(signal, resource) {
  if (signal === null || typeof signal !== "object" || typeof signal.aborted !== "boolean") {
    throw argType("signal", "an instance of AbortSignal", signal);
  }
  if (resource === null || (typeof resource !== "object" && typeof resource !== "function")) {
    throw argType("resource", "of type object", resource);
  }
  if (signal.aborted) return;
  var ref = new WeakRef(resource);
  return new Promise(function (resolve) {
    signal.addEventListener("abort", function () { if (ref.deref() !== undefined) resolve(); }, { once: true });
  });
};
defProp(util, "aborted", { enumerable: true, configurable: true, get: function () { return abortedFn; } });
var transferableController = function transferableAbortController() { return new g.AbortController(); };
var transferableSignal = function transferableAbortSignal(signal) {
  if (signal === null || typeof signal !== "object" || typeof signal.aborted !== "boolean") {
    throw argType("signal", "an instance of AbortSignal", signal);
  }
  return signal;
};
defProp(util, "transferableAbortController", { enumerable: true, configurable: true, get: function () { return transferableController; } });
defProp(util, "transferableAbortSignal", { enumerable: true, configurable: true, get: function () { return transferableSignal; } });
lazy("TextDecoder", function () { return g.TextDecoder; });
lazy("TextEncoder", function () { return g.TextEncoder; });

// ---------------------------------------------------------------- MIME
// WHATWG MIME types (the MIME Sniffing standard's parser and serializer).
var TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
var QUOTED = /^[\t\u0020-\u007e\u0080-\u00ff]*$/;
var WS = /^[\t\n\r ]+|[\t\n\r ]+$/g;
function invalidMime(what, v) {
  return codeError(TypeError, 'The MIME syntax for a ' + what + ' in "' + v + '" is invalid', "ERR_INVALID_MIME_SYNTAX");
}
class MIMEParams {
  #map = new Map();
  delete(name) { this.#map.delete(name); }
  get(name) { var v = this.#map.get(name); return v === undefined ? null : v; }
  has(name) { return this.#map.has(name); }
  set(name, value) {
    name = String(name);
    value = String(value);
    if (!TOKEN.test(name)) throw invalidMime("parameter name", name);
    if (!QUOTED.test(value)) throw invalidMime("parameter value", value);
    this.#map.set(name, value);
  }
  *entries() { yield* this.#map.entries(); }
  *keys() { yield* this.#map.keys(); }
  *values() { yield* this.#map.values(); }
  toString() {
    var out = "";
    for (var [k, v] of this.#map) {
      var shown = v === "" || !TOKEN.test(v) ? '"' + v.replace(/(["\\])/g, "\\$1") + '"' : v;
      out += ";" + k + "=" + shown;
    }
    return out;
  }
}
Object.defineProperty(MIMEParams.prototype, Symbol.iterator, { value: MIMEParams.prototype.entries, writable: true, configurable: true });
Object.defineProperty(MIMEParams.prototype, "toJSON", { value: MIMEParams.prototype.toString, writable: true, configurable: true });
function parseParams(params, text) {
  var i = 0;
  while (i < text.length) {
    i++; // past ';'
    while (i < text.length && /[\t\n\r ]/.test(text[i])) i++;
    var start = i;
    while (i < text.length && text[i] !== ";" && text[i] !== "=") i++;
    var name = text.slice(start, i).toLowerCase();
    if (i < text.length && text[i] === ";") continue;
    i++; // past '='
    var value = "";
    if (text[i] === '"') {
      i++;
      while (i < text.length) {
        var c = text[i++];
        if (c === "\\" && i < text.length) value += text[i++];
        else if (c === '"') break;
        else value += c;
      }
      while (i < text.length && text[i] !== ";") i++;
    } else {
      start = i;
      while (i < text.length && text[i] !== ";") i++;
      value = text.slice(start, i).replace(/[\t\n\r ]+$/, "");
      if (value === "") continue;
    }
    if (name !== "" && TOKEN.test(name) && QUOTED.test(value) && !params.has(name)) params.set(name, value);
  }
}
class MIMEType {
  #type;
  #subtype;
  #params = new MIMEParams();
  constructor(string) {
    var text = String(string).replace(WS, "");
    var slash = text.indexOf("/");
    var type = slash < 0 ? text : text.slice(0, slash);
    if (slash < 0 || !TOKEN.test(type)) throw invalidMime("type", type);
    var semi = text.indexOf(";", slash);
    var subtype = (semi < 0 ? text.slice(slash + 1) : text.slice(slash + 1, semi)).replace(/[\t\n\r ]+$/, "");
    if (!TOKEN.test(subtype)) throw invalidMime("subtype", subtype);
    this.#type = type.toLowerCase();
    this.#subtype = subtype.toLowerCase();
    if (semi >= 0) parseParams(this.#params, text.slice(semi));
  }
  get type() { return this.#type; }
  set type(v) {
    v = String(v);
    if (!TOKEN.test(v)) throw invalidMime("type", v);
    this.#type = v.toLowerCase();
  }
  get subtype() { return this.#subtype; }
  set subtype(v) {
    v = String(v);
    if (!TOKEN.test(v)) throw invalidMime("subtype", v);
    this.#subtype = v.toLowerCase();
  }
  get essence() { return this.#type + "/" + this.#subtype; }
  get params() { return this.#params; }
  toString() { return this.essence + this.#params.toString(); }
}
Object.defineProperty(MIMEType.prototype, "toJSON", { value: MIMEType.prototype.toString, writable: true, configurable: true });
lazy("MIMEType", function () { return MIMEType; });
lazy("MIMEParams", function () { return MIMEParams; });

// ------------------------------------------------------------- parseArgs
function parseArgsError(Ctor, msg, code) { return codeError(Ctor, msg, code); }
function parseArgs(config = {}) {
  if (config === null || typeof config !== "object") throw argType("config", "of type object", config);
  var p = proc();
  var args = config.args !== undefined ? config.args : (p && p.argv ? p.argv.slice(2) : []);
  if (!Array.isArray(args)) throw argType("args", "an instance of Array", args);
  var strict = config.strict !== undefined ? !!config.strict : true;
  var allowPositionals = config.allowPositionals !== undefined ? !!config.allowPositionals : !strict;
  var returnTokens = !!config.tokens;
  var allowNegative = !!config.allowNegative;
  var options = config.options !== undefined ? config.options : {};
  if (options === null || typeof options !== "object") throw argType("options", "of type object", options);
  var shorts = Object.create(null);
  Object.keys(options).forEach(function (name) {
    var o = options[name];
    if (o === null || typeof o !== "object") throw argType("options." + name, "of type object", o);
    if (o.type !== "string" && o.type !== "boolean") {
      throw codeError(TypeError, "The property 'options." + name + ".type' must be one of: 'string', 'boolean'. Received " + (typeof o.type === "string" ? "'" + o.type + "'" : String(o.type)), "ERR_INVALID_ARG_VALUE");
    }
    if (o.short !== undefined) {
      if (typeof o.short !== "string") throw argType("options." + name + ".short", "of type string", o.short);
      if (o.short.length !== 1) {
        throw codeError(TypeError, "The property 'options." + name + ".short' must be a single character. Received '" + o.short + "'", "ERR_INVALID_ARG_VALUE");
      }
      shorts[o.short] = name;
    }
  });
  var tokens = [];
  var i = 0;
  while (i < args.length) {
    var arg = args[i];
    var index = i++;
    if (arg === "--") {
      tokens.push({ kind: "option-terminator", index: index });
      for (; i < args.length; i++) tokens.push({ kind: "positional", index: i, value: args[i] });
      break;
    }
    if (arg.length > 1 && arg[0] === "-" && arg[1] !== "-") {
      // Short options: `-f`, `-abc` (a group), `-ofile` (a value).
      for (var j = 1; j < arg.length; j++) {
        var ch = arg[j];
        var name = shorts[ch] !== undefined ? shorts[ch] : ch;
        var opt = options[name];
        if (opt && opt.type === "string") {
          var v = j + 1 < arg.length ? arg.slice(j + 1) : args[i];
          var inline = j + 1 < arg.length;
          if (!inline) i++;
          tokens.push({ kind: "option", name: name, rawName: "-" + ch, index: index, value: v, inlineValue: inline });
          break;
        }
        tokens.push({ kind: "option", name: name, rawName: "-" + ch, index: index, value: undefined, inlineValue: undefined });
      }
      continue;
    }
    if (arg.slice(0, 2) === "--") {
      var eq = arg.indexOf("=");
      var lname = eq < 0 ? arg.slice(2) : arg.slice(2, eq);
      var lopt = options[lname];
      if (eq >= 0) {
        tokens.push({ kind: "option", name: lname, rawName: "--" + lname, index: index, value: arg.slice(eq + 1), inlineValue: true });
      } else if (lopt && lopt.type === "string" && i < args.length) {
        tokens.push({ kind: "option", name: lname, rawName: arg, index: index, value: args[i++], inlineValue: false });
      } else {
        tokens.push({ kind: "option", name: lname, rawName: arg, index: index, value: undefined, inlineValue: undefined });
      }
      continue;
    }
    tokens.push({ kind: "positional", index: index, value: arg });
  }
  var values = Object.create(null), positionals = [];
  tokens.forEach(function (t) {
    if (t.kind === "positional") {
      if (strict && !allowPositionals) {
        throw parseArgsError(TypeError, "Unexpected argument '" + t.value + "'. This command does not take positional arguments", "ERR_PARSE_ARGS_UNEXPECTED_POSITIONAL");
      }
      positionals.push(t.value);
      return;
    }
    if (t.kind !== "option") return;
    var name = t.name, opt = options[name], value = t.value;
    if (!opt && allowNegative && name.slice(0, 3) === "no-" && options[name.slice(3)] && options[name.slice(3)].type === "boolean") {
      name = name.slice(3);
      opt = options[name];
      value = false;
    } else if (opt && opt.type === "boolean") {
      if (strict && t.inlineValue) {
        throw parseArgsError(TypeError, "Option '" + t.rawName + "' does not take an argument", "ERR_PARSE_ARGS_INVALID_OPTION_VALUE");
      }
      value = true;
    } else if (opt && opt.type === "string") {
      if (strict && value === undefined) {
        throw parseArgsError(TypeError, "Option '" + (opt.short ? "-" + opt.short + ", " : "") + "--" + name + " <value>' argument missing", "ERR_PARSE_ARGS_INVALID_OPTION_VALUE");
      }
    } else {
      if (strict) {
        var hint = t.rawName.length === 2 && t.rawName[0] === "-" ? "" : "";
        throw parseArgsError(TypeError, "Unknown option '" + t.rawName + "'" + hint + (allowPositionals ? ". To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- \"" + t.rawName + "\"" : ""), "ERR_PARSE_ARGS_UNKNOWN_OPTION");
      }
      if (value === undefined) value = true;
    }
    if (opt && opt.multiple) {
      if (values[name] === undefined) values[name] = [];
      values[name].push(value);
    } else {
      values[name] = value;
    }
  });
  Object.keys(options).forEach(function (name) {
    var d = options[name].default;
    if (d !== undefined && values[name] === undefined) values[name] = d;
  });
  var out = { values: values, positionals: positionals };
  if (returnTokens) out.tokens = tokens;
  return out;
}
lazy("parseArgs", function () { return parseArgs; });

return util;
})
