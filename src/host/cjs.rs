//! The **CommonJS loader** and the Node-style **ESM host** (ROADMAP §4.2).
//!
//! ## CommonJS
//!
//! `require`, `module`, `exports`, `__filename`, `__dirname`, `require.cache`,
//! `require.resolve`, `require.main` and `module.createRequire` are implemented
//! by a small JavaScript prelude ([`PRELUDE`]) over leaf host primitives
//! (`resolve`, `format`, `read`, `addBuiltin`, …). The loader logic lives in JS
//! on purpose: a host function may not re-enter itself (see
//! [`Interp::register_fn`]), and loading a module runs its body, which calls
//! `require` again. The primitives never call back into JS, so nesting is
//! unbounded — but for `requireModule` (below).
//!
//! A module body is compiled with the realm's `Function` constructor as
//! `function (exports, require, module, __filename, __dirname) { … }` and called
//! with `this = module.exports`. The `Module` record is put in the cache
//! *before* the body runs, so a cycle sees the partial `exports` of the module
//! still loading, as in Node. A body that throws is evicted from the cache.
//! `.json` files are `JSON.parse`d. `require` of an ES module evaluates its
//! graph synchronously and returns its namespace, as Node 22.12+ does
//! ([`Interp::require_module`]): the one primitive that runs JS, registered
//! re-entrant ([`Interp::register_reentrant_fn`]) since that graph may
//! `require` another ES module.
//!
//! ## ESM
//!
//! [`NodeModuleHost`] is a [`ModuleHost`] that resolves with the same
//! [`Resolver`] (with the `import` condition) and serves:
//!
//! - an ES module's own text;
//! - for a CommonJS file, a generated facade module whose `default` export is
//!   `module.exports` (loaded through the shared CommonJS cache) plus the
//!   named exports [`cjs_lexer`](super::cjs_lexer) detects statically;
//! - for `node:x` / a builtin name, a facade over the builtin's object with
//!   `default` plus one named export per own enumerable key;
//! - a `.json` file imported without an attribute as a `default` export.

use super::resolve::{Format, Kind, Resolved, Resolver};
use crate::nanbox::NanBox;
use crate::nbexec::module::{MODULE_SOURCE_KEY, ModuleHost};
use crate::nbexec::{Ctx, ExecError, Interp};
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::path::{Path, PathBuf};

/// The CommonJS loader, in JavaScript. It receives the host primitives as `h`
/// and publishes its surface (what the ESM facades call) as the global
/// lexical binding `__kataan_cjs`: reachable by name from any script or
/// module, but not a property of the global object, so reflection over
/// `globalThis` does not see it.
pub const PRELUDE: &str = r#"(function (h) {
"use strict";
var g = globalThis;
var apply = g.Reflect.apply, jsonParse = g.JSON.parse;
var defProp = g.Object.defineProperty, create = g.Object.create, keys = g.Object.keys;
var TypeErr = g.TypeError, Err = g.Error;
var hResolve = h.resolve, hFormat = h.format, hRead = h.read, hAdd = h.addBuiltin, hCwd = h.cwd, hCompile = h.compile;
var hRequireModule = h.requireModule;
var cache = create(null);
// The CommonJS modules being loaded, innermost last (an ES module that
// `require()` loads may not import one: a cycle).
var loadingCjs = [];
var builtins = create(null);
// `URL.createObjectURL`'s registry.
var blobURLs = new g.Map();
var gPath = g.path, gUtil = g.util, WA = g.WebAssembly;
var mainModule;

function codeError(msg, code, Ctor) {
  var e = new (Ctor || Err)(msg);
  e.code = code;
  return e;
}
function sepIndex(p) { return Math.max(p.lastIndexOf("/"), p.lastIndexOf("\\")); }
function dirname(p) {
  var i = sepIndex(p);
  return i < 0 ? "." : i === 0 ? p.slice(0, 1) : p.slice(0, i);
}
var SEP = g.process && g.process.platform === "win32" ? "\\" : "/";
function nodeModulePaths(dir) {
  var out = [], d = dir;
  for (;;) {
    var i = sepIndex(d), base = i < 0 ? d : d.slice(i + 1);
    if (base !== "node_modules") out.push((d === "/" || d === "\\" ? "" : d.replace(/[\\/]$/, "")) + SEP + "node_modules");
    if (i <= 0) {
      if (i === 0 && d !== "/" && d !== "\\") out.push(SEP + "node_modules");
      break;
    }
    d = d.slice(0, i);
  }
  return out;
}
function stripBOM(s) { return s.charCodeAt(0) === 0xFEFF ? s.slice(1) : s; }

// (The parent is kept under a private symbol: `module.parent` is an
// accessor of the prototype, as in Node.)
var kParent = g.Symbol("kParent");
function Module(id = "", parent) {
  this.id = id;
  this.path = dirname(id);
  this.exports = {};
  defProp(this, kParent, { value: parent, writable: true, configurable: true });
  this.filename = id;
  this.loaded = false;
  this.children = [];
  this.paths = nodeModulePaths(this.path);
  if (parent) parent.children.push(this);
}
// (Assigned anonymous functions, as Node's are.)
Module.prototype.require = function (id) { return requireFrom(this, id); };
defProp(Module.prototype, "parent", { configurable: true, enumerable: false,
  get: function () { return this[kParent]; },
  set: function (v) { defProp(this, kParent, { value: v, writable: true, configurable: true }); } });
defProp(Module.prototype, "isPreloading", { configurable: true, enumerable: false,
  get: function () { return false; } });

function resolveFrom(mod, id) {
  if (typeof id !== "string") {
    throw codeError('The "id" argument must be of type string. Received ' + (id === null ? "null" : typeof id), "ERR_INVALID_ARG_TYPE", TypeErr);
  }
  if (id === "") throw codeError("The argument 'id' must be a non-empty string. Received ''", "ERR_INVALID_ARG_VALUE", TypeErr);
  return hResolve(id, mod ? mod.path : hCwd(), "require");
}
function requireFrom(mod, id) {
  if (typeof id !== "string") resolveFrom(mod, id);
  if (id === "") resolveFrom(mod, id);
  return Module._load(id, mod, false);
}
// A `_resolveFilename` result as a loader key: builtins carry `node:`.
function keyOf(filename) {
  var f = String(filename);
  if (f.slice(0, 5) === "node:") return f;
  // (A file's is an absolute path: never a builtin's name.)
  if (f in builtins || f === "module") return "node:" + f;
  return f;
}

function builtin(name) {
  var b = builtins[name];
  if (b === undefined) throw codeError("Cannot find module '" + name + "'", "MODULE_NOT_FOUND");
  return b;
}

function loadKey(key, parent, isMain) {
  if (key.slice(0, 5) === "node:") return builtin(key.slice(5));
  var cached = cache[key];
  if (cached !== undefined) {
    if (parent && parent.children.indexOf(cached) < 0) parent.children.push(cached);
    return cached.exports;
  }
  var fmt = hFormat(key);
  if (fmt === "addon") throw codeError("Cannot load native addon " + key + ": native addons are not supported", "ERR_DLOPEN_FAILED");
  var m = new Module(key, parent);
  if (isMain) { mainModule = m; m.id = "."; if (g.process) g.process.mainModule = m; }
  cache[key] = m;
  var ok = false, cjs = fmt !== "module";
  if (cjs) loadingCjs.push(key);
  try {
    evaluate(m, key, fmt);
    ok = true;
  } finally {
    if (cjs) loadingCjs.pop();
    if (!ok) {
      delete cache[key];
      if (parent) { var i = parent.children.indexOf(m); if (i >= 0) parent.children.splice(i, 1); }
    }
  }
  m.loaded = true;
  return m.exports;
}

// Runs module `m` from `key`: through `Module._extensions` (the handler for
// its extension, else `.js`'s), as Node does.
function evaluate(m, key, fmt) {
  var exts = Module._extensions;
  var handler = fmt === "json" ? exts[".json"] : exts[extname(key)];
  if (typeof handler !== "function" || (fmt !== "json" && handler === defaultJson)) handler = exts[".js"];
  handler(m, key);
}
function extname(p) {
  var base = p.slice(sepIndex(p) + 1);
  var i = base.lastIndexOf(".");
  return i <= 0 ? "" : base.slice(i);
}
function defaultJs(module, filename) {
  if (hFormat(filename) === "module") return loadESMFromCJS(module, filename);
  module._compile(hRead(filename), filename);
}
// An ES module, as Node 22 `require()`s one: its graph evaluated now, and
// `module.exports` its namespace (src/nbexec/module/require.rs).
function loadESMFromCJS(module, filename) {
  var parent = module[kParent];
  var from = parent && parent.filename !== undefined ? String(parent.filename) : undefined;
  module.exports = hRequireModule(filename, from, loadingCjs);
}
function defaultJson(module, filename) {
  try { module.exports = jsonParse(stripBOM(hRead(filename))); }
  catch (e) { if (e && typeof e === "object") e.message = filename + ": " + e.message; throw e; }
}
function defaultNode(module, filename) {
  throw codeError("Cannot load native addon " + filename + ": native addons are not supported", "ERR_DLOPEN_FAILED");
}

// `module.SourceMap`: a Source Map v3 payload, its mappings decoded.
var B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
function decodeMappings(text) {
  var out = [], line = 0, col = 0, src = 0, oLine = 0, oCol = 0, name = 0;
  var i = 0, seg = [], value = 0, shift = 0;
  function flush() {
    if (seg.length === 0) return;
    col += seg[0];
    var e = [line, col];
    if (seg.length >= 4) {
      src += seg[1]; oLine += seg[2]; oCol += seg[3];
      e.push(src, oLine, oCol);
      if (seg.length >= 5) { name += seg[4]; e.push(name); }
    }
    out.push(e);
    seg = [];
  }
  for (; i < text.length; i++) {
    var c = text.charAt(i);
    if (c === ",") { flush(); continue; }
    if (c === ";") { flush(); line++; col = 0; continue; }
    var d = B64.indexOf(c);
    if (d < 0) continue;
    value += (d & 31) << shift;
    if (d & 32) { shift += 5; continue; }
    seg.push(value & 1 ? -(value >>> 1) : value >>> 1);
    value = 0; shift = 0;
  }
  flush();
  return out;
}
class SourceMap {
  #payload;
  #lineLengths;
  #entries;
  constructor(payload, { lineLengths } = {}) {
    if (payload === null || typeof payload !== "object") {
      throw codeError('The "payload" argument must be of type object.', "ERR_INVALID_ARG_TYPE", TypeErr);
    }
    this.#payload = payload;
    this.#lineLengths = lineLengths;
    this.#entries = payload.sections ? [] : decodeMappings(String(payload.mappings || ""));
  }
  get payload() { return this.#payload; }
  get lineLengths() { return this.#lineLengths; }
  // The mapping at zero-based generated `(line, column)`: the last one at or
  // before it on that line, or `{}`.
  findEntry(lineOffset, columnOffset) {
    var best;
    var list = this.#entries;
    for (var i = 0; i < list.length; i++) {
      var e = list[i];
      if (e[0] > lineOffset) break;
      if (e[0] === lineOffset && e[1] <= columnOffset) best = e;
    }
    if (!best || best.length < 5) return {};
    var sources = this.#payload.sources || [], names = this.#payload.names || [];
    var out = {
      generatedLine: best[0], generatedColumn: best[1],
      originalSource: String((this.#payload.sourceRoot || "") + sources[best[2]]),
      originalLine: best[3], originalColumn: best[4]
    };
    if (best.length > 5) out.name = names[best[5]];
    return out;
  }
  // `findEntry` for one-based positions, in the shape of a stack frame.
  findOrigin(lineNumber, columnNumber) {
    var e = this.findEntry(lineNumber - 1, columnNumber - 1);
    if (e.originalSource === undefined) return {};
    return { name: e.name, fileName: e.originalSource, lineNumber: e.originalLine + 1, columnNumber: e.originalColumn + 1 };
  }
}

function makeRequire(mod) {
  var require = function require(id) { return requireFrom(mod, id); };
  var resolve = function resolve(request, options) {
    if (typeof request !== "string" || request === "") resolveFrom(mod, request);
    return Module._resolveFilename(request, mod, false, options);
  };
  // (A relative request is looked up in the module's directory; a bare
  // one in its `node_modules` walk, then the global folders.)
  resolve.paths = function paths(id) {
    if (id.slice(0, 5) === "node:" || id in builtins) return null;
    if (/^\.\.?(?:[\\/]|$)/.test(id)) return [mod ? mod.path : "."];
    return (mod ? mod.paths : nodeModulePaths(hCwd())).concat(modulePaths);
  };
  require.resolve = resolve;
  require.main = mainModule;
  require.extensions = Module._extensions;
  require.cache = cache;
  return require;
}

// file: URL <-> path, by this platform's rules (src/host/winpath.rs).
var hUrlToPath = h.urlToPath, hPathToUrl = h.pathToUrl;
function pathOfUrl(u) {
  var s = typeof u === "string" ? u : String(u && u.href);
  return hUrlToPath(s);
}
function fileURLToPath(u) { return pathOfUrl(u); }
function pathToFileURL(p, options) {
  var abs = gPath && gPath.resolve ? gPath.resolve(String(p)) : String(p);
  var href = hPathToUrl(abs);
  return typeof g.URL === "function" ? new g.URL(href) : href;
}

function createRequire(filename) {
  var p = filename;
  if (typeof p !== "string" || p.slice(0, 7) === "file://") p = pathOfUrl(p);
  if (p.charAt(0) !== "/" && !/^[A-Za-z]:[\\/]/.test(p) && !/^[\\/][\\/]/.test(p)) {
    throw codeError("The argument 'filename' must be a file URL object, file URL string, or absolute path string. Received " + String(filename), "ERR_INVALID_ARG_VALUE", TypeErr);
  }
  if (/[\\/]$/.test(p)) p = p + "noop.js";
  return makeRequire(new Module(p, null));
}

function addBuiltin(name, obj) {
  if (obj === undefined || obj === null) return;
  builtins[name] = obj;
  hAdd(name, keys(obj));
}
["path", "os", "util", "querystring", "process"].forEach(function (n) { addBuiltin(n, g[n]); });
// The subpaths that are objects of an eager module.
if (gPath) { addBuiltin("path/posix", gPath.posix); addBuiltin("path/win32", gPath.win32); }
if (gUtil) {
  var ut = gUtil.types;
  if (ut && !ut.isKeyObject) {
    // (By class: `node:crypto` loads only to answer for an object.)
    // (Read-only and enumerable, as Node's.)
    defProp(ut, "isKeyObject", { enumerable: true, configurable: true, value: function (v) {
      if (v === null || typeof v !== "object") return false;
      var c = lib.crypto;
      return !!(c && typeof c.KeyObject === "function" && v instanceof c.KeyObject);
    } });
    defProp(ut, "isCryptoKey", { enumerable: true, configurable: true, value: function (v) {
      if (v === null || typeof v !== "object") return false;
      var C = g.CryptoKey;
      return typeof C === "function" && v instanceof C;
    } });
    defProp(ut, "isArrayBufferView", { enumerable: true, writable: true, configurable: true, value: g.ArrayBuffer.isView });
  }
  addBuiltin("util/types", ut);
  // `sys`: `util`, with Node's runtime deprecation warning on its first load.
  defProp(builtins, "sys", { configurable: true, enumerable: true, get: function () {
    var u = builtin("util");
    defProp(builtins, "sys", { value: u, writable: true, configurable: true, enumerable: true });
    if (g.process && typeof g.process.emitWarning === "function") {
      g.process.emitWarning("sys is deprecated. Use util instead.", "DeprecationWarning", "DEP0025");
    }
    return u;
  } });
  hAdd("sys", (h.lazy && h.lazy.util) || keys(gUtil));
}
// (`Blob` is read on use: the CLI installs it on first use, `crate::host::lazy`.)
if (g.Buffer) {
  var bufMod = { Buffer: g.Buffer, atob: g.atob, btoa: g.btoa, get Blob() { return g.Blob; }, get File() { return g.File; } };
  var bx = h.bufferMod || {};
  // (Each with its attributes: `constants` is read-only.)
  keys(bx).forEach(function (k) { defProp(bufMod, k, g.Object.getOwnPropertyDescriptor(bx, k)); });
  var resolveObjectURL = function resolveObjectURL(url) {
    var blob = blobURLs.get(String(url));
    return blob;
  };
  defProp(bufMod, "resolveObjectURL", { configurable: true, enumerable: true,
    get: function () { return resolveObjectURL; },
    set: function (v) { defProp(bufMod, "resolveObjectURL", { value: v, writable: true, configurable: true, enumerable: true }); } });
  addBuiltin("buffer", bufMod);
}
var lib = h.lib || {};
keys(lib).forEach(function (n) { addBuiltin(n, lib[n]); });
// `console.Console` loads `node:console` (which defines it) on first use.
if (g.console && !("Console" in g.console) && "console" in lib) {
  defProp(g.console, "Console", { configurable: true, enumerable: true,
    get: function () { return lib.console.Console; },
    set: function (v) { defProp(g.console, "Console", { value: v, writable: true, configurable: true, enumerable: true }); } });
}
// The lazy modules (`nodelib::LAZY`) load on first use: their registry
// getter runs only when `require` / `import` reads them.
var lazy = h.lazy || {};
keys(lazy).forEach(function (n) {
  defProp(builtins, n, { configurable: true, enumerable: true, get: function () {
    var v = lib[n];
    defProp(builtins, n, { value: v, writable: true, configurable: true, enumerable: true });
    return v;
  } });
  hAdd(n, lazy[n]);
});
// `node:url` (lazy) with this platform's file: URL conversions.
if ("url" in lazy) {
  defProp(builtins, "url", { configurable: true, enumerable: true, get: function () {
    var u = lib.url;
    u.fileURLToPath = fileURLToPath;
    u.pathToFileURL = pathToFileURL;
    defProp(builtins, "url", { value: u, writable: true, configurable: true, enumerable: true });
    return u;
  } });
}
if (g.setTimeout) {
  var t = {};
  ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "setImmediate", "clearImmediate"].forEach(function (n) { if (g[n]) t[n] = g[n]; });
  var abortErr = function (signal) {
    var e = new Err("The operation was aborted");
    e.name = "AbortError";
    e.code = "ABORT_ERR";
    if (signal && signal.reason !== undefined) e.cause = signal.reason;
    return e;
  };
  var later = function (schedule, cancel, value, opts) {
    var signal = opts && opts.signal;
    return new Promise(function (resolve, reject) {
      if (signal && signal.aborted) { reject(abortErr(signal)); return; }
      var onAbort;
      var id = schedule(function () {
        if (signal) signal.removeEventListener("abort", onAbort);
        resolve(value);
      });
      if (opts && opts.ref === false && id && typeof id.unref === "function") id.unref();
      if (signal) {
        onAbort = function () { cancel(id); reject(abortErr(signal)); };
        signal.addEventListener("abort", onAbort, { once: true });
      }
    });
  };
  var tp = {
    setTimeout: function setTimeout(ms, value, opts = {}) {
      return later(function (f) { return g.setTimeout(f, ms); }, g.clearTimeout, value, opts);
    },
    setImmediate: function setImmediate(value, opts = {}) {
      var sched = g.setImmediate || function (f) { return g.setTimeout(f, 0); };
      return later(sched, g.clearImmediate || g.clearTimeout, value, opts);
    },
    // `value` every `ms` milliseconds, as an async iterator; ticks that come
    // while the consumer is busy are counted, not lost.
    setInterval: async function* setInterval(ms, value, opts = {}) {
      var signal = opts && opts.signal;
      if (signal && signal.aborted) throw abortErr(signal);
      var pending = 0, wake = null, aborted = false;
      var id = g.setInterval(function () {
        pending++;
        if (wake) { var w = wake; wake = null; w(); }
      }, ms);
      if (opts && opts.ref === false && id && typeof id.unref === "function") id.unref();
      var onAbort = function () {
        aborted = true;
        if (wake) { var w = wake; wake = null; w(); }
      };
      if (signal) signal.addEventListener("abort", onAbort, { once: true });
      try {
        for (;;) {
          if (aborted) throw abortErr(signal);
          if (pending === 0) {
            await new Promise(function (resolve) { wake = resolve; });
            continue;
          }
          pending--;
          yield value;
        }
      } finally {
        g.clearInterval(id);
        if (signal) signal.removeEventListener("abort", onAbort);
      }
    }
  };
  class Scheduler {
    wait(delay, options) { return tp.setTimeout(delay, undefined, options); }
    yield() { return tp.setImmediate(); }
  }
  tp.scheduler = new Scheduler();
  // Node's legacy timer-list API, deprecated (DEP0095, DEP0096, DEP0126,
  // DEP0127): an object gets an `_onTimeout` call once idle that long.
  var deprecateTimers = function (fn, name, code) {
    var warned = false;
    function deprecated(...args) {
      if (!warned) {
        warned = true;
        if (g.process && typeof g.process.emitWarning === "function") {
          g.process.emitWarning("timers." + name + "() is deprecated. Please use setTimeout instead.", "DeprecationWarning", code);
        }
      }
      return apply(fn, this, args);
    }
    g.Object.setPrototypeOf(deprecated, fn);
    return deprecated;
  };
  var kIdle = g.Symbol("kIdleTimer");
  var unenroll = function unenroll(item) {
    if (item && item[kIdle] !== undefined) { g.clearTimeout(item[kIdle]); item[kIdle] = undefined; }
  };
  var enroll = function enroll(item, msecs) {
    unenroll(item);
    item._idleTimeout = msecs;
  };
  var active = function active(item) {
    unenroll(item);
    if (item && item._idleTimeout >= 0) {
      item[kIdle] = g.setTimeout(function () { if (typeof item._onTimeout === "function") item._onTimeout(); }, item._idleTimeout);
    }
  };
  t.active = deprecateTimers(active, "active", "DEP0126");
  t.enroll = deprecateTimers(enroll, "enroll", "DEP0095");
  t.unenroll = deprecateTimers(unenroll, "unenroll", "DEP0096");
  defProp(t, "promises", { configurable: true, enumerable: true, get: function () { return tp; } });
  addBuiltin("timers", t);
  addBuiltin("timers/promises", tp);
}
Module.Module = Module;
Module.createRequire = createRequire;
Module._cache = cache;
Module._pathCache = create(null);
Module._extensions = create(null);
Module._extensions[".js"] = defaultJs;
Module._extensions[".json"] = defaultJson;
Module._extensions[".node"] = defaultNode;
Module._extensions[".mjs"] = loadESMFromCJS;
Module._nodeModulePaths = nodeModulePaths;
// `request` as `parent` resolves it (from `options.paths` instead, if given):
// a file's path, or a builtin's name.
function toFilename(request, k) {
  if (k.slice(0, 5) !== "node:") return k;
  return request.slice(0, 5) === "node:" ? request : k.slice(5);
}
Module._resolveFilename = function (request, parent, isMain, options) {
  if (options && options.paths) {
    var last;
    for (var i = 0; i < options.paths.length; i++) {
      try { return toFilename(request, hResolve(request, String(options.paths[i]), "require")); }
      catch (e) { last = e; }
    }
    if (last) throw last;
  }
  return toFilename(request, resolveFrom(parent && parent.path !== undefined ? parent : null, request));
};
Module._load = function (request, parent, isMain) {
  return loadKey(keyOf(Module._resolveFilename(request, parent, isMain)), parent || null, !!isMain);
};
Module.prototype._compile = function (content, filename) {
  var src = stripBOM(String(content));
  if (src.charCodeAt(0) === 35 && src.charCodeAt(1) === 33) src = "//" + src.slice(2);
  var fn = hCompile(src, filename);
  return apply(fn, this.exports, [this.exports, makeRequire(this), this, filename, dirname(filename)]);
};
Module.prototype.load = function (filename) {
  this.filename = filename;
  this.paths = nodeModulePaths(dirname(filename));
  evaluate(this, filename, hFormat(filename));
  this.loaded = true;
};
Module.runMain = function executeUserEntryPoint(main = g.process && g.process.argv[1]) {
  var key = resolveFrom(null, hResolveAbs(String(main)));
  loadKey(key, null, true);
};
function hResolveAbs(p) {
  return /^([A-Za-z]:)?[\\/]/.test(p) ? p : hCwd() + SEP + p;
}
Module.syncBuiltinESMExports = function syncBuiltinESMExports() {};
Module.findSourceMap = function findSourceMap(path) { return undefined; };
// Module customization hooks are not supported.
Module.register = function register(specifier) {
  throw codeError("The module.register() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
};
// TypeScript's type syntax erased (`mode: "strip"`; `"transform"`, which
// also rewrites enums and namespaces, is not supported).
Module.stripTypeScriptTypes = function stripTypeScriptTypes(code, options = {}) {
  if (typeof code !== "string") {
    throw codeError('The "code" argument must be of type string.', "ERR_INVALID_ARG_TYPE", TypeErr);
  }
  if (options && options.mode === "transform") {
    throw codeError("The stripTypeScriptTypes() 'transform' mode is not supported", "ERR_METHOD_NOT_IMPLEMENTED");
  }
  return h.stripTypes(code);
};
// Kataan's code cache is set when the process starts (`--cache-dir`,
// `KATAAN_CACHE_DIR`), not from a running program.
var compileCacheStatus = create(null);
["FAILED", "ENABLED", "ALREADY_ENABLED", "DISABLED"].forEach(function (n, i) {
  defProp(compileCacheStatus, n, { value: i, enumerable: true });
});
var moduleConstants = create(null);
defProp(moduleConstants, "compileCacheStatus", { value: compileCacheStatus, enumerable: true });
Module.constants = moduleConstants;
Module.enableCompileCache = function enableCompileCache(cacheDir) {
  return { status: compileCacheStatus.FAILED, message: "Kataan's code cache is configured at startup (--cache-dir)" };
};
Module.flushCompileCache = function flushCompileCache() {};
Module.getCompileCacheDir = function getCompileCacheDir() { return undefined; };
// The global folders `require` looks a package up in after the
// `node_modules` walk: `NODE_PATH`'s entries, `$HOME/.node_modules`,
// `$HOME/.node_libraries`, `$PREFIX/lib/node` (the executable in
// `$PREFIX/bin`; in `$PREFIX` on Windows) — read from the environment again
// by `Module._initPaths()`.
var modulePaths = [];
var hSetPaths = h.setPaths;
Module._initPaths = function () {
  var p = g.process, env = (p && p.env) || {}, win = SEP === "\\";
  var home = win ? env.USERPROFILE : env.HOME;
  var paths = [];
  if (gPath && p && typeof p.execPath === "string") {
    var prefix = win ? gPath.resolve(p.execPath, "..") : gPath.resolve(p.execPath, "..", "..");
    paths.push(gPath.resolve(prefix, "lib", "node"));
  }
  if (home && gPath) paths.unshift(gPath.resolve(home, ".node_modules"), gPath.resolve(home, ".node_libraries"));
  if (env.NODE_PATH) {
    paths = String(env.NODE_PATH).split(win ? ";" : ":").filter(function (e) { return e !== ""; }).concat(paths);
  }
  modulePaths = paths;
  Module.globalPaths = paths.slice();
  hSetPaths(paths);
};
Module._initPaths();
var wrapper = ["(function (exports, require, module, __filename, __dirname) { ", "\n});"];
var wrap = function wrap(script) { return wrapper[0] + script + wrapper[1]; };
defProp(Module, "wrap", { configurable: true, enumerable: false,
  get: function () { return wrap; }, set: function (v) { wrap = v; } });
defProp(Module, "wrapper", { configurable: true, enumerable: false,
  get: function () { return wrapper; }, set: function (v) { wrapper = v; } });
Module.SourceMap = SourceMap;
[
  ["_http_agent", "http", ["Agent", "globalAgent"]],
  ["_http_client", "http", ["ClientRequest"]],
  ["_http_incoming", "http", ["IncomingMessage"]],
  ["_http_outgoing", "http", ["OutgoingMessage", "validateHeaderName", "validateHeaderValue"]],
  ["_http_server", "http", ["STATUS_CODES", "Server", "ServerResponse"]],
  ["_tls_common", "tls", ["SecureContext", "createSecureContext"]],
  ["_tls_wrap", "tls", ["Server", "TLSSocket", "connect", "createServer"]],
  ["_stream_duplex", "stream", "Duplex"],
  ["_stream_passthrough", "stream", "PassThrough"],
  ["_stream_readable", "stream", "Readable"],
  ["_stream_transform", "stream", "Transform"],
  ["_stream_writable", "stream", "Writable"]
].forEach(function (a) {
  var name = a[0], from = a[1], what = a[2];
  if (!(from in builtins)) return;
  defProp(builtins, name, { configurable: true, enumerable: true, get: function () {
    var src = builtin(from), v;
    if (typeof what === "string") v = src[what];
    else { v = {}; what.forEach(function (k) { v[k] = src[k]; }); }
    defProp(builtins, name, { value: v, writable: true, configurable: true, enumerable: true });
    return v;
  } });
  hAdd(name, typeof what === "string" ? [] : what);
});
// (`node:test` is in neither: it exists only with its scheme, as in Node.)
var schemeOnly = { test: 1, "test/reporters": 1, sea: 1 };
Module.builtinModules = keys(builtins).filter(function (n) { return !schemeOnly[n]; }).concat(["module"]).sort();
Module.isBuiltin = function isBuiltin(id) {
  var n = String(id);
  if (n.slice(0, 5) === "node:") n = n.slice(5);
  else if (schemeOnly[n]) return false;
  return n === "module" || n in builtins;
};
addBuiltin("module", Module);

// (The shared host object of the bundled modules: src/host/nodelib.rs.)
var libHost = lib.host;
h.api = {
  // Runs the queued nextTicks (src/host/timers.rs's hook).
  runTicks: function () {
    var t = libHost && libHost.runTicks;
    if (!t) { var p = g.process; t = p && p[g.Symbol.for("kataan.runTicks")]; }
    if (t) t();
  },
  load: function (key) { return loadKey(key, null, false); },
  runMain: function (key) { loadKey(key, null, true); },
  // A worker's `eval: true` source, as a CommonJS main module named
  // `[worker eval]` whose `require` resolves from the working directory.
  runEval: function (src) {
    var m = new Module(hCwd() + SEP + "[worker eval]", null);
    m.id = m.filename = "[worker eval]";
    mainModule = m;
    if (g.process) g.process.mainModule = m;
    var fn = hCompile(stripBOM(String(src)), "[worker eval]");
    apply(fn, m.exports, [m.exports, makeRequire(m), m, m.filename, "."]);
    m.loaded = true;
  },
  // `kataan -e`'s globals. With `commonjs` (Node runs CommonJS `-e` code as
  // a script in the global scope with these defined), the CommonJS
  // bindings: a module `[eval]` whose `require` resolves from the working
  // directory; not the main module.
  evalGlobals: function (commonjs) {
    if (commonjs) {
      var m = new Module(hCwd() + SEP + "[eval]", null);
      m.id = "[eval]";
      var vals = { __filename: "[eval]", module: m, exports: m.exports, __dirname: ".", require: makeRequire(m) };
      keys(vals).forEach(function (k) { delete g[k]; g[k] = vals[k]; });
    }
    // The builtin modules as globals (`fs`, `child_process`, ...; `crypto`
    // is `node:crypto` there), each loaded on first use.
    var skip = { console: 1, module: 1, process: 1, sea: 1, sqlite: 1, test: 1 };
    keys(builtins).forEach(function (name) {
      if (skip[name] || name.indexOf("/") >= 0 || name.charAt(0) === "_") return;
      var loaded = false, value;
      var accessor = { configurable: true, enumerable: false,
        get: function () {
          if (!loaded) {
            // (Loading may read the global it shadows: `node:crypto` reads
            // the Web Crypto `crypto`.)
            delete g[name];
            // (`node:crypto` finds the Web Crypto object there.)
            var web = g.Symbol.for("kataan.webcrypto");
            if (name === "crypto" && !(web in g)) defProp(g, web, { value: g.crypto });
            try { value = builtin(name); loaded = true; }
            finally { defProp(g, name, accessor); }
          }
          return value;
        },
        set: function (v) {
          defProp(g, name, { value: v, writable: true, configurable: true, enumerable: true });
        } };
      try { defProp(g, name, accessor); } catch (e) { /* a non-configurable global stays */ }
    });
  },
  builtin: builtin,
  createRequire: createRequire,
  // A `.wasm` module's facade: `bytes` compiled and instantiated with
  // `imports`, its exports.
  wasm: function (bytes, imports) {
    return new WA.Instance(new WA.Module(bytes), imports).exports;
  }
};

// The global object's shape as Node's.
(function () {
  var O = g.Object, tag = g.Symbol.toStringTag, own = O.prototype.hasOwnProperty;
  defProp(g, "global", { value: g, writable: true, enumerable: true, configurable: true });
  defProp(g, tag, { value: "global", writable: false, enumerable: false, configurable: true });
  var c = g.console;
  if (c && typeof c === "object" && !own.call(c, tag)) {
    O.setPrototypeOf(c, create(O.prototype));
    defProp(c, tag, { value: "console", writable: false, enumerable: false, configurable: true });
  }
  // The timer and scheduling functions are enumerable, with Node's lengths.
  [["setTimeout", 5], ["setInterval", 5], ["setImmediate", 4], ["clearTimeout"], ["clearInterval"],
   ["clearImmediate"], ["queueMicrotask"], ["structuredClone", 2]].forEach(function (e) {
    var d = O.getOwnPropertyDescriptor(g, e[0]);
    if (!d || !d.configurable) return;
    defProp(g, e[0], { enumerable: true });
    if (e[1] !== undefined && typeof d.value === "function") {
      try { defProp(d.value, "length", { value: e[1] }); } catch (err) { /* a frozen function keeps its own */ }
    }
  });
  var U = g.URL, USP = g.URLSearchParams;
  if (typeof U === "function") {
    var statics = {
      canParse: function canParse(url, base = undefined) {
        try { new U(url, base); return true; } catch (e) { return false; }
      },
      parse: function parse(url, base = undefined) {
        try { return new U(url, base); } catch (e) { return null; }
      },
      // `blob:nodedata:` URLs for Blobs, resolved by `buffer.resolveObjectURL`.
      createObjectURL: function createObjectURL(obj) {
        if (!g.Blob || !(obj instanceof g.Blob)) {
          throw codeError('The "obj" argument must be an instance of Blob.', "ERR_INVALID_ARG_TYPE", TypeErr);
        }
        var id = "blob:nodedata:" + g.crypto.randomUUID();
        blobURLs.set(id, obj);
        return id;
      },
      revokeObjectURL: function revokeObjectURL(url) {
        if (arguments.length === 0) throw codeError('The "url" argument must be specified', "ERR_MISSING_ARGS", TypeErr);
        blobURLs.delete(String(url));
      }
    };
    keys(statics).forEach(function (k) {
      if (!own.call(U, k)) defProp(U, k, { value: statics[k], writable: true, enumerable: true, configurable: true });
    });
    var up = U.prototype;
    defProp(up, tag, { value: "URL", writable: false, enumerable: false, configurable: true });
    // (Read-only, as Node's.)
    ["origin", "searchParams"].forEach(function (k) {
      var d = O.getOwnPropertyDescriptor(up, k);
      if (d && d.get && d.set && d.configurable) defProp(up, k, { get: d.get, set: undefined });
    });
  }
  if (typeof USP === "function") {
    var sp = USP.prototype;
    defProp(sp, tag, { value: "URLSearchParams", writable: false, enumerable: false, configurable: true });
    if (!own.call(sp, "size") && typeof sp.forEach === "function") {
      defProp(sp, "size", { configurable: true, enumerable: true, get: function size() {
        var n = 0;
        sp.forEach.call(this, function () { n++; });
        return n;
      } });
    }
    if (typeof sp.entries === "function") {
      defProp(sp, g.Symbol.iterator, { value: sp.entries, writable: true, enumerable: false, configurable: true });
    }
  }
})();

// The globals only the eager install defines (`path`, `os`, `util`,
// `querystring`, and the plain-script `require` shim of src/host/node.rs)
// are not Node's: under the loader they are modules, not globals. (The
// internal modules reach them through their host object.)
["path", "os", "util", "querystring", "require"].forEach(function (n) { delete g[n]; });
})(globalThis.__kataan_cjs_host);
const __kataan_cjs = globalThis.__kataan_cjs_host.api;
delete globalThis.__kataan_cjs_host;
"#;

/// The permission model's `ERR_ACCESS_DENIED` for a read of `path` (with
/// its `code`, `permission` and `resource`), when it refuses it.
fn refusal(cx: &mut Ctx<'_>, path: &str) -> Option<NanBox> {
    super::permission::check_fs(cx, &[(super::permission::Access::Read, path)]).err()
}

/// A resolution failure as a JS `Error` carrying Node's `code`.
fn coded_error(cx: &mut Ctx<'_>, message: &str, code: &str) -> NanBox {
    let e = cx.error(message);
    let c = cx.string(code);
    cx.set(e, "code", c);
    e
}

fn str_arg(cx: &mut Ctx<'_>, args: &[NanBox], i: usize) -> Result<String, NanBox> {
    let v = args.get(i).copied().unwrap_or(NanBox::undefined());
    cx.to_string(v)
}

/// The string a resolution result is passed to JS as: `node:<name>` for a
/// builtin, else the absolute path.
fn resolved_key(r: &Resolved) -> String {
    match r {
        Resolved::Builtin(n) => alloc::format!("node:{n}"),
        Resolved::File(p) => p.to_string_lossy().into_owned(),
    }
}

/// Installs the CommonJS loader into `interp` (after the Node-compat and web
/// builtins it exposes as `node:` modules) and returns the ESM host that
/// shares its resolver and module cache. Install it once per interpreter.
///
/// # Panics
/// If the loader prelude fails to run, which is an engine bug.
pub fn install(interp: &mut Interp) -> NodeModuleHost {
    let resolver = Rc::new(Resolver::new());
    let lib = super::nodelib::install(interp);
    let h = interp.realm_mut().new_object();
    interp.realm_mut().set_property(h, "lib", lib);
    let lazy = interp.realm_mut().new_object();
    for (name, _, exports, _) in super::nodelib::LAZY {
        if !super::nodelib::lazy_built(name) {
            continue;
        }
        let arr = interp.with_ctx(|cx| {
            let names: Vec<NanBox> = exports.iter().map(|n| cx.string(n)).collect();
            cx.new_array(names)
        });
        interp.realm_mut().set_property(lazy, name, arr);
    }
    interp
        .realm_mut()
        .set_property(h, "lazy", NanBox::handle(lazy.to_raw()));
    let r = resolver.clone();
    let resolve = interp.register_fn("resolve", 3, move |cx, _t, args| {
        let spec = str_arg(cx, args, 0)?;
        let dir = str_arg(cx, args, 1)?;
        let kind = if str_arg(cx, args, 2)? == "import" {
            Kind::Import
        } else {
            Kind::Require
        };
        match r.resolve(&spec, Path::new(&dir), kind) {
            Ok(res) => Ok(cx.string(&resolved_key(&res))),
            // (A read the permission model refused: Node's error for it.)
            Err(e) => Err(e
                .resource
                .as_deref()
                .and_then(|p| refusal(cx, p))
                .unwrap_or_else(|| coded_error(cx, &e.message, e.code))),
        }
    });
    let r = resolver.clone();
    let format = interp.register_fn("format", 1, move |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(r.format_of(Path::new(&p)).as_str()))
    });
    let read = interp.register_fn("read", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        super::permission::check_fs(cx, &[(super::permission::Access::Read, &p)])?;
        // A TypeScript file is served type-stripped (ROADMAP §4.6).
        match super::resolve::read_source(Path::new(&p)) {
            Ok(s) => Ok(cx.string(&s)),
            Err(super::resolve::SourceError::Syntax(m)) => {
                let g = cx.global();
                let ctor = cx.get(g, "SyntaxError")?;
                let m = cx.string(&m);
                Err(cx.construct(ctor, &[m]).unwrap_or(m))
            }
            Err(e) => Err(coded_error(
                cx,
                &alloc::format!("cannot read {p}: {e}"),
                "ENOENT",
            )),
        }
    });
    let r = resolver.clone();
    let add = interp.register_fn("addBuiltin", 2, move |cx, _t, args| {
        let name = str_arg(cx, args, 0)?;
        let list = args.get(1).copied().unwrap_or(NanBox::undefined());
        let mut names = Vec::new();
        for i in 0..cx.array_len(list).unwrap_or(0) {
            let v = cx.array_get(list, i);
            names.push(cx.to_string(v)?);
        }
        r.add_builtin(&name, names);
        Ok(NanBox::undefined())
    });
    let r = resolver.clone();
    let set_paths = interp.register_fn("setPaths", 1, move |cx, _t, args| {
        let list = args.first().copied().unwrap_or(NanBox::undefined());
        let mut paths = Vec::new();
        for i in 0..cx.array_len(list).unwrap_or(0) {
            let v = cx.array_get(list, i);
            paths.push(PathBuf::from(cx.to_string(v)?));
        }
        r.set_global_paths(paths);
        Ok(NanBox::undefined())
    });
    // `require()` of an ES module: its graph evaluated now, from inside this
    // call — which the graph's own `require()`s re-enter.
    let require_module = interp.register_reentrant_fn("requireModule", 3, |cx, _t, args| {
        let key = str_arg(cx, args, 0)?;
        let parent = match args.get(1) {
            Some(v) if !v.is_undefined() => Some(cx.to_string(*v)?),
            _ => None,
        };
        let list = args.get(2).copied().unwrap_or(NanBox::undefined());
        let mut loading = Vec::new();
        for i in 0..cx.array_len(list).unwrap_or(0) {
            let v = cx.array_get(list, i);
            loading.push(cx.to_string(v)?);
        }
        let interp = cx.interp_mut();
        interp
            .require_module(&key, parent.as_deref(), &loading)
            .map_err(|e| interp.exec_error_value(e))
    });
    let cwd = interp.register_fn("cwd", 0, |cx, _t, _a| {
        let d = std::env::current_dir()
            .map_or_else(|_| ".".to_string(), |p| p.to_string_lossy().into_owned());
        Ok(cx.string(&d))
    });
    let compile = interp.register_fn("compile", 2, |cx, _t, args| {
        let src = str_arg(cx, args, 0)?;
        let file = str_arg(cx, args, 1)?;
        compile_wrapper(cx, &src, &file)
    });
    // `url.fileURLToPath` / `pathToFileURL` for this platform.
    let url_to_path = interp.register_fn("urlToPath", 1, |cx, _t, args| {
        let u = str_arg(cx, args, 0)?;
        match super::winpath::file_url_to_path(&u, cfg!(windows)) {
            Ok(p) => Ok(cx.string(&p)),
            Err(e) => {
                let err = cx.type_error(&e.message);
                let c = cx.string(e.code);
                cx.set(err, "code", c);
                Err(err)
            }
        }
    });
    let path_to_url = interp.register_fn("pathToUrl", 1, |cx, _t, args| {
        let p = str_arg(cx, args, 0)?;
        Ok(cx.string(&super::winpath::path_to_file_url(&p, cfg!(windows))))
    });
    // `module.stripTypeScriptTypes`.
    let strip_types = interp.register_fn("stripTypes", 1, |cx, _t, args| {
        let src = str_arg(cx, args, 0)?;
        match crate::ts_strip::strip_types(&src) {
            Ok(js) => Ok(cx.string(&js)),
            Err(e) => {
                let g = cx.global();
                let ctor = cx.get(g, "SyntaxError")?;
                let m = cx.string(&e.to_string());
                let err = cx.construct(ctor, &[m]).unwrap_or(m);
                let c = cx.string("ERR_INVALID_TYPESCRIPT_SYNTAX");
                cx.set(err, "code", c);
                Err(err)
            }
        }
    });
    for (name, f) in [
        ("stripTypes", strip_types),
        ("urlToPath", url_to_path),
        ("pathToUrl", path_to_url),
        ("compile", compile),
        ("resolve", resolve),
        ("format", format),
        ("read", read),
        ("addBuiltin", add),
        ("setPaths", set_paths),
        ("requireModule", require_module),
        ("cwd", cwd),
    ] {
        interp.realm_mut().set_property(h, name, f);
    }
    if let Some(m) = super::buffer::module_extras(interp) {
        interp.realm_mut().set_property(h, "bufferMod", m);
    }
    let g = interp.global_object().expect("global object");
    interp
        .realm_mut()
        .set_property(g, "__kataan_cjs_host", NanBox::handle(h.to_raw()));
    run_source(interp, PRELUDE, &[]).expect("the CommonJS loader prelude runs");
    if let Some(map) = IMPORT_MAP.get() {
        resolver.set_import_map(map.clone());
    }
    let host = NodeModuleHost {
        resolver,
        refused: Rc::default(),
    };
    interp.set_module_host(Rc::new(host.clone()));
    host
}

/// The import map `--import-map=<file>` named ([`take_import_map_flag`]):
/// every interpreter [`install`] sets up resolves ES module imports through
/// it.
static IMPORT_MAP: std::sync::OnceLock<super::resolve::ImportMap> = std::sync::OnceLock::new();

/// Takes `--import-map=<file>` (or `--import-map <file>`) out of `args`,
/// given among the options before the command or right after `run` /
/// `eval`, and reads that import map (the HTML standard's, as Deno takes one): the ES module
/// imports of every interpreter [`install`] sets up from then on go through
/// it. Node has no import maps; `require` does not use it.
///
/// # Errors
/// The file cannot be read, or is not an import map.
pub fn take_import_map_flag(args: &mut Vec<String>) -> Result<(), String> {
    const FLAG: &str = "--import-map";
    // (The options: the `--` arguments before the script, after `run` /
    // `eval` if that comes first.)
    let first = usize::from(matches!(
        args.first().map(String::as_str),
        Some("run" | "eval")
    ));
    let Some(at) = (first..args.len())
        .take_while(|&i| args[i].starts_with("--"))
        .find(|&i| args[i] == FLAG || args[i].starts_with("--import-map="))
    else {
        return Ok(());
    };
    let flag = args.remove(at);
    let file = match flag.strip_prefix("--import-map=") {
        Some(f) => String::from(f),
        None if at < args.len() => args.remove(at),
        None => return Err(String::from("--import-map needs a file")),
    };
    let text = std::fs::read_to_string(&file)
        .map_err(|e| alloc::format!("cannot read the import map {file}: {e}"))?;
    let abs = std::fs::canonicalize(&file)
        .map_or_else(|_| PathBuf::from(&file), super::winpath::clean_path);
    let base = super::winpath::path_to_file_url(&abs.to_string_lossy(), cfg!(windows));
    let map = super::resolve::ImportMap::parse(&text, &base)
        .map_err(|e| alloc::format!("{file}: {e}"))?;
    let _ = IMPORT_MAP.set(map);
    Ok(())
}

/// The CommonJS wrapper's parameters.
const WRAPPER_PARAMS: [&str; 5] = super::resolve::CJS_WRAPPER_PARAMS;

/// Compiles a CommonJS module body into its wrapper function. A syntax error
/// is a `SyntaxError` worded as V8's whose stack starts, as Node's does,
/// with where it is in the module's own text (not the wrapper's); the
/// function's dynamic `import()` resolves against `file`.
fn compile_wrapper(cx: &mut Ctx<'_>, src: &str, file: &str) -> Result<NanBox, NanBox> {
    let compiled = cx.compile_function_with_referrer(&WRAPPER_PARAMS, src, file);
    let Err(thrown) = compiled else {
        return compiled;
    };
    // Locate the failure in the module's own text: the wrapper head sits on
    // the body's first line, so offsets past it are offsets into `src`.
    let mut text = String::with_capacity(src.len() + 80);
    text.push_str("(function (");
    text.push_str(&WRAPPER_PARAMS.join(", "));
    text.push_str(") {");
    let prefix = text.len();
    text.push_str(src);
    text.push_str("\n})");
    if let Err(e) = crate::parser::Parser::parse_program(&text) {
        // (A failure in the wrapper's tail is the body's end of input.)
        let past_end = e
            .span()
            .is_some_and(|s| s.start as usize >= prefix + src.len());
        let (msg, head) = if past_end {
            let at = src.len();
            (
                String::from("Unexpected end of input"),
                crate::error::syntax_context(file, src.as_bytes(), at, at),
            )
        } else {
            (
                e.js_message(text.as_bytes()),
                e.source_context(file, src.as_bytes(), prefix),
            )
        };
        // Module syntax in a file declared CommonJS: Node's warning first
        // (written at once, as the error ends the run).
        if super::resolve::is_module_syntax_message(&msg, true) && declared_commonjs(file) {
            crate::host::stdio::write_stderr(
                alloc::format!(
                    "(kataan:{}) Warning: To load an ES module, set \"type\": \"module\" in the package.json or use the .mjs extension.\n",
                    std::process::id()
                )
                .as_bytes(),
            );
        }
        let g = cx.global();
        let ctor = cx.get(g, "SyntaxError")?;
        let m = cx.string(&msg);
        let err = cx.construct(ctor, &[m]).unwrap_or(m);
        // (Node's stack of it starts with where it is.)
        cx.interp_mut().decorate_error_stack(err, &head);
        return Err(err);
    }
    Err(thrown)
}

/// Whether the file `file` is CommonJS by declaration: a `.cjs`/`.cts` file,
/// or one whose package says `"type": "commonjs"`.
fn declared_commonjs(file: &str) -> bool {
    file.ends_with(".cjs")
        || file.ends_with(".cts")
        || Resolver::new().declared_type(Path::new(file)).as_deref() == Some("commonjs")
}

/// Parses and runs `source` as a script on `interp` (its AST is leaked: the
/// closures it creates outlive this call) — through the interpreter's code
/// cache when it has one (`Interp::set_code_cache`), so the bundled `node:`
/// modules are not compiled again on every run.
///
/// From inside a host call the run collects garbage when the call qualifies
/// (`Interp::run_rooted`): the caller's Rust frames then hold no heap value
/// across it but those in `keep` (or rooted otherwise: persistent handles,
/// `Ctx::holding`). Elsewhere it is the plain run.
pub(super) fn run_source(
    interp: &mut Interp,
    source: &str,
    keep: &[NanBox],
) -> Result<NanBox, ExecError> {
    // (A script name set for the run to come is kept for it.)
    let pending = interp.script_origin.take();
    interp.set_script_origin("node:internal", crate::nbvm::srcpos::OriginKind::Internal);
    let r = interp.with_rooted_run(keep, |interp, collect| {
        match interp.run_script_cached(source, collect) {
            Some(r) => r,
            None => match crate::parser::Parser::parse_program(source) {
                Ok(program) => {
                    let program = alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
                    interp.run_script(program, collect)
                }
                Err(_) => Err(ExecError::Unsupported(
                    "a host-generated script failed to parse",
                )),
            },
        }
    });
    interp.script_origin = pending;
    r
}

/// A JavaScript string literal for `s`.
#[must_use]
pub fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => out.push_str(&alloc::format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Runs the CommonJS file at `path` (canonical) as the main module
/// (`require.main === module`), on an interpreter where [`install`] ran.
///
/// # Errors
/// The module's uncaught throw (or a resolution / read failure).
pub fn run_main(interp: &mut Interp, path: &str) -> Result<NanBox, ExecError> {
    // The main module's nextTicks run before its promise reactions (which the
    // script run drains on return), as Node runs them after a CommonJS main.
    let src = alloc::format!(
        "__kataan_cjs.runMain({});\n\
         __kataan_cjs.runTicks();",
        js_string(path)
    );
    run_source(interp, &src, &[])
}

/// Runs `source` as a worker's `eval: true` main module (CommonJS, named
/// `[worker eval]`), on an interpreter where [`install`] ran.
///
/// # Errors
/// The module's uncaught throw.
pub fn run_eval_main(interp: &mut Interp, source: &str) -> Result<NanBox, ExecError> {
    let src = alloc::format!(
        "__kataan_cjs.runEval({});\n\
         __kataan_cjs.runTicks();",
        js_string(source)
    );
    run_source(interp, &src, &[])
}

/// Defines `kataan -e`'s globals, as Node does for `node -e`, on an
/// interpreter where [`install`] ran: the builtin modules (`fs`, `http`,
/// ..., each loaded on first use) and, with `commonjs`, the CommonJS
/// bindings — `require` (resolving from the working directory), `module`
/// (id `[eval]`), `exports`, `__filename` (`[eval]`) and `__dirname` (`.`).
///
/// # Errors
/// A throw from the loader (none is expected).
pub fn define_eval_globals(interp: &mut Interp, commonjs: bool) -> Result<NanBox, ExecError> {
    let src = alloc::format!("__kataan_cjs.evalGlobals({commonjs});");
    run_source(interp, &src, &[])
}

/// The Node-style [`ModuleHost`] (see the module docs). Cloning shares the
/// resolver and its caches.
#[derive(Clone)]
pub struct NodeModuleHost {
    resolver: Rc<Resolver>,
    /// The read the permission model just refused a resolution or a load:
    /// (the failure's message, the file), for its error value
    /// ([`ModuleHost::failure_value`]).
    refused: Rc<core::cell::RefCell<Option<(String, String)>>>,
}

impl NodeModuleHost {
    /// The shared resolver.
    #[must_use]
    pub fn resolver(&self) -> &Resolver {
        &self.resolver
    }

    /// The permission model's check of the loader's read of the module file
    /// `key` (the refusal noted for [`ModuleHost::failure_value`]).
    fn read_allowed(&self, key: &str) -> Result<(), String> {
        super::permission::module_read(key).inspect_err(|m| {
            *self.refused.borrow_mut() = Some((m.clone(), key.to_string()));
        })
    }

    /// What the import map (`--import-map`) maps `specifier`, imported from
    /// the module `referrer` (the working directory's for the entry), to.
    fn mapped_import(
        &self,
        specifier: &str,
        referrer: Option<&str>,
    ) -> Result<Option<String>, String> {
        if !self.resolver.has_import_map() {
            return Ok(None);
        }
        let file_url = |p: &str| super::winpath::path_to_file_url(p, cfg!(windows));
        let referrer = match referrer {
            Some(r) if Path::new(r).is_absolute() => file_url(r),
            Some(r) => String::from(r),
            None => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
                let mut url = file_url(&cwd.to_string_lossy());
                if !url.ends_with('/') {
                    url.push('/');
                }
                url
            }
        };
        let Some(url) = self.resolver.map_import(specifier, &referrer)? else {
            return Ok(None);
        };
        if url.starts_with("file:") || url.starts_with("node:") {
            Ok(Some(url))
        } else {
            Err(alloc::format!(
                "Cannot import '{specifier}': the import map maps it to {url}, and only file: and node: URLs load"
            ))
        }
    }

    /// The facade module for builtin `name`.
    fn builtin_facade(&self, name: &str) -> Result<String, String> {
        let names = self
            .resolver
            .builtin_exports(name)
            .ok_or_else(|| alloc::format!("No such built-in module: node:{name}"))?;
        let head = alloc::format!(
            "const __kataan_m = __kataan_cjs.builtin({});\n",
            js_string(name)
        );
        Ok(facade(head, &names))
    }

    /// The facade module for the CommonJS file at `path`.
    fn cjs_facade(&self, path: &Path, source: &str) -> String {
        let mut names = Vec::new();
        let mut seen = Vec::new();
        self.cjs_names(path, source, 0, &mut seen, &mut names);
        let head = alloc::format!(
            "const __kataan_m = __kataan_cjs.load({});\n",
            js_string(&path.to_string_lossy())
        );
        facade(head, &names)
    }

    /// The statically detected export names of CommonJS `source` (at `path`),
    /// following its re-exports a few levels deep.
    fn cjs_names(
        &self,
        path: &Path,
        source: &str,
        depth: u32,
        seen: &mut Vec<PathBuf>,
        out: &mut Vec<String>,
    ) {
        if depth > 8 || seen.iter().any(|p| p == path) {
            return;
        }
        seen.push(path.to_path_buf());
        let found = super::cjs_lexer::detect(source);
        for n in found.names {
            if !out.contains(&n) {
                out.push(n);
            }
        }
        let dir = path.parent().unwrap_or(Path::new("/"));
        for spec in found.reexports {
            match self.resolver.resolve(&spec, dir, Kind::Require) {
                Ok(Resolved::File(p)) if self.resolver.format_of(&p) == Format::CommonJs => {
                    if let Ok(src) = super::resolve::read_source(&p) {
                        self.cjs_names(&p, &src, depth + 1, seen, out);
                    }
                }
                Ok(Resolved::Builtin(b)) => {
                    for n in self.resolver.builtin_exports(&b).unwrap_or_default() {
                        if n != "default" && !out.contains(&n) {
                            out.push(n);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// The facade module of the WebAssembly module at `path`, as Node's
/// `--experimental-wasm-modules` has it (on by default here): each module
/// name its imports name is imported as a specifier (relative to `path`),
/// its namespace object being that import object member; the module is
/// instantiated when the facade evaluates, and every export is a named
/// export (functions, memories, tables and globals as the JS API gives them).
/// A module that does not decode gets a facade that compiles it, to throw the
/// `CompileError`.
fn wasm_facade(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| alloc::format!("cannot load module {}: {e}", path.display()))?;
    let mut src = alloc::format!(
        "import __kataan_bytes from {} with {{ type: \"bytes\" }};\n",
        js_string(&path.to_string_lossy())
    );
    let Ok(module) = crate::wasm_rt::Module::decode(&bytes) else {
        src.push_str("__kataan_cjs.wasm(__kataan_bytes, {});\n");
        return Ok(src);
    };
    let mut names: Vec<&str> = Vec::new();
    for imp in module.imports() {
        if !names.contains(&imp.module.as_str()) {
            names.push(&imp.module);
        }
    }
    let mut imports = String::from("{");
    for (i, name) in names.iter().enumerate() {
        let lit = js_string(name);
        src.push_str(&alloc::format!("import * as __kataan_i{i} from {lit};\n"));
        imports.push_str(&alloc::format!(" {lit}: __kataan_i{i},"));
    }
    imports.push_str(" }");
    src.push_str(&alloc::format!(
        "const __kataan_x = __kataan_cjs.wasm(__kataan_bytes, {imports});\n"
    ));
    for (i, e) in module.exports().iter().enumerate() {
        src.push_str(&alloc::format!(
            "const __kataan_e{i} = __kataan_x[{lit}];\nexport {{ __kataan_e{i} as {lit} }};\n",
            lit = js_string(&e.name)
        ));
    }
    Ok(src)
}

/// A facade module: `head` binds `__kataan_m`, which becomes `default`, and
/// each of `names` is exported as a snapshot of that property.
fn facade(mut head: String, names: &[String]) -> String {
    head.push_str("export default __kataan_m;\n");
    for (i, n) in names.iter().filter(|n| *n != "default").enumerate() {
        head.push_str(&alloc::format!(
            "const __kataan_e{i} = __kataan_m == null ? undefined : __kataan_m[{lit}];\nexport {{ __kataan_e{i} as {lit} }};\n",
            lit = js_string(n)
        ));
    }
    head
}

impl ModuleHost for NodeModuleHost {
    fn resolve(&self, specifier: &str, referrer: Option<&str>) -> Result<String, String> {
        if specifier == MODULE_SOURCE_KEY {
            return Ok(MODULE_SOURCE_KEY.to_string());
        }
        // An import map's entry first (a `file:` or `node:` URL).
        let mapped;
        let specifier = match self.mapped_import(specifier, referrer)? {
            Some(url) => {
                mapped = url;
                mapped.as_str()
            }
            None => specifier,
        };
        let base = match referrer {
            Some(r) if !r.starts_with("node:") => Path::new(r)
                .parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
            _ => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        self.resolver
            .resolve(specifier, &base, Kind::Import)
            .map(|r| resolved_key(&r))
            .map_err(|e| {
                if let Some(file) = e.resource {
                    *self.refused.borrow_mut() = Some((e.message.clone(), file));
                }
                e.message
            })
    }

    fn load(&self, key: &str) -> Result<String, String> {
        self.load_typed(key, None)
    }

    fn import_meta_paths(&self, key: &str) -> Option<(String, String)> {
        let p = Path::new(key);
        if !p.is_absolute() {
            return None;
        }
        let dir = p.parent().unwrap_or(p).to_string_lossy().into_owned();
        Some((key.to_string(), dir))
    }

    fn resolve_url(&self, specifier: &str, referrer: &str) -> Result<String, String> {
        let file_url = |p: &str| super::winpath::path_to_file_url(p, cfg!(windows));
        match self.resolve(specifier, Some(referrer)) {
            Ok(k) if k.starts_with("node:") => Ok(k),
            Ok(k) => Ok(file_url(&k)),
            // Like Node, a relative or absolute path that names no file still
            // resolves to its URL (only package lookups fail).
            Err(e) => {
                let rel = specifier.starts_with("./")
                    || specifier.starts_with("../")
                    || specifier == "."
                    || specifier == "..";
                if !(rel || specifier.starts_with('/') || Path::new(specifier).is_absolute()) {
                    return Err(e);
                }
                let base = Path::new(referrer)
                    .parent()
                    .map_or_else(|| "/".to_string(), |d| d.to_string_lossy().into_owned());
                let abs = if cfg!(windows) {
                    super::winpath::resolve(&[base, specifier.to_string()], "")
                } else {
                    super::node::path_resolve_from(&base, specifier)
                };
                Ok(file_url(&abs))
            }
        }
    }

    fn load_typed(&self, key: &str, type_attr: Option<&str>) -> Result<String, String> {
        if let Some(name) = key.strip_prefix("node:") {
            return self.builtin_facade(name);
        }
        self.read_allowed(key)?;
        let read = || {
            super::resolve::read_source(Path::new(key)).map_err(|e| match e {
                super::resolve::SourceError::Syntax(m) => m,
                e => alloc::format!("cannot load module {key}: {e}"),
            })
        };
        if type_attr.is_some() {
            return read();
        }
        let path = Path::new(key);
        match self.resolver.format_of(path) {
            Format::Module => read(),
            Format::CommonJs => Ok(self.cjs_facade(path, &read()?)),
            Format::Json => Ok(alloc::format!(
                "export default JSON.parse({});\n",
                js_string(read()?.trim_start_matches('\u{feff}'))
            )),
            Format::Addon => Err(alloc::format!(
                "cannot load native addon {key}: native addons are not supported"
            )),
            Format::Wasm => wasm_facade(path),
        }
    }

    fn load_bytes(&self, key: &str) -> Result<Vec<u8>, String> {
        self.read_allowed(key)?;
        std::fs::read(key).map_err(|e| alloc::format!("cannot load module {key}: {e}"))
    }

    fn failure_value(&self, interp: &mut Interp, message: &str) -> Option<NanBox> {
        let (refused, file) = self.refused.borrow_mut().take()?;
        if refused != message {
            return None;
        }
        interp.with_ctx(|cx| refusal(cx, &file))
    }
}

/// Emits `process`'s `beforeExit` event (when it has listeners) once the
/// event loop has drained; its listeners may schedule more work.
///
/// # Errors
/// What a `beforeExit` listener throws.
pub fn before_exit(interp: &mut Interp) -> Result<(), ExecError> {
    run_source(
        interp,
        "(function () { var p = globalThis.process; if (p && typeof p.emit === \"function\" && p.listenerCount && p.listenerCount(\"beforeExit\")) p.emit(\"beforeExit\", p.exitCode === undefined ? 0 : Number(p.exitCode) | 0); })()",
        &[],
    )
    .map(|_| ())
}

/// Ends a program that finished on its own: emits `process`'s `exit` event
/// and returns the exit code (`process.exitCode`, else 0).
///
/// # Errors
/// A throw from an `exit` listener.
pub fn finish(interp: &mut Interp) -> Result<i32, ExecError> {
    // (`process.js`'s hook: absent while `process`'s Node half is not in.)
    let Some(exit) = super::nodelib::host_hook(interp, "processExit") else {
        return Ok(0);
    };
    let v = interp.call_with_this(exit, NanBox::undefined(), &[])?;
    Ok(v.as_number().map_or(0, |n| n as i32))
}
