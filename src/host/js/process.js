// `process` as Node shapes it: an EventEmitter with stdio streams, `exit`
// (with the `exit` event), `exitCode`, `emitWarning`, `hrtime`, `uptime`
// (ROADMAP §4.5).
(function (lib, h) {
"use strict";
var g = globalThis;
var proc = g.process;
var EE = lib.events;
var stream = lib.stream;
if (!proc) return;

// Make `process` an EventEmitter without replacing the object.
if (!(proc instanceof EE)) {
  var own = Object.create(EE.prototype);
  Object.setPrototypeOf(proc, own);
  EE.init.call(proc);
}

function stdioStream(fd, write) {
  var s = new stream.Writable({
    decodeStrings: false,
    write: function (chunk, enc, cb) {
      write(chunk);
      cb();
    }
  });
  s.fd = fd;
  // As in Node, `isTTY` is only present (true) on a terminal.
  if (h.isatty(fd)) s.isTTY = true;
  s._isStdio = true;
  // Writes land synchronously (as on a file or pipe in Node).
  var asyncWrite = s.write;
  s.write = function (chunk, encoding, cb) {
    if (typeof chunk === "string" || chunk instanceof Uint8Array) {
      if (typeof encoding === "function") { cb = encoding; encoding = undefined; }
      if (typeof chunk === "string" && encoding && encoding !== "utf8" && encoding !== "utf-8") {
        chunk = g.Buffer.from(chunk, encoding);
      }
      write(chunk);
      if (typeof cb === "function") g.process.nextTick(cb, null);
      return true;
    }
    return asyncWrite.call(this, chunk, encoding, cb);
  };
  s.destroySoon = s.destroy;
  s._destroy = function (err, cb) { cb(err); };
  return s;
}
var stdout, stderr, stdin;
Object.defineProperty(proc, "stdout", {
  configurable: true, enumerable: true,
  get: function () { return stdout || (stdout = stdioStream(1, h.stdout)); }
});
Object.defineProperty(proc, "stderr", {
  configurable: true, enumerable: true,
  get: function () { return stderr || (stderr = stdioStream(2, h.stderr)); }
});
Object.defineProperty(proc, "stdin", {
  configurable: true, enumerable: true,
  get: function () {
    if (stdin) return stdin;
    var reading = false;
    stdin = new stream.Readable({
      // Chunks as they arrive, read on the I/O pool.
      read: function () {
        if (reading) return;
        reading = true;
        var self = this;
        h.async.read(0, 65536, null, function (err, chunk) {
          reading = false;
          if (err) { self.destroy(err); return; }
          if (chunk.length === 0) self.push(null);
          else self.push(chunk);
        });
      }
    });
    stdin.fd = 0;
    if (h.isatty(0)) stdin.isTTY = true;
    return stdin;
  }
});

var exiting = false;
proc.exitCode = undefined;
proc.exit = function exit(code) {
  if (code !== undefined) proc.exitCode = code;
  if (!exiting) {
    exiting = true;
    proc._exiting = true;
    try { proc.emit("exit", proc.exitCode === undefined ? 0 : Number(proc.exitCode) | 0); } catch (e) { /* the exit stands */ }
  }
  h.exit(proc.exitCode === undefined ? 0 : Number(proc.exitCode) | 0);
};
proc.reallyExit = proc.exit;
proc.abort = function abort() { h.exit(134); };

proc.emitWarning = function emitWarning(warning, type, code) {
  var w = warning;
  if (typeof type === "object" && type !== null) { code = type.code; type = type.type; }
  if (typeof w === "string") {
    w = new Error(w);
    w.name = type || "Warning";
    if (code !== undefined) w.code = code;
  }
  if (w.name === "DeprecationWarning" && proc.noDeprecation) return;
  proc.nextTick(function () {
    proc.emit("warning", w);
    h.stderr("(kataan:" + proc.pid + ") " + (w.code ? "[" + w.code + "] " : "") + w.name + ": " + w.message + "\n");
  });
};

var start = typeof g.performance === "object" && g.performance.now ? g.performance.now() : Date.now();
function nowMs() { return typeof g.performance === "object" && g.performance.now ? g.performance.now() : Date.now(); }
var origin = Date.now() - nowMs();
if (typeof proc.hrtime !== "function") {
  var hrtime = function hrtime(prev) {
    var ms = origin + nowMs();
    var sec = Math.floor(ms / 1000), ns = Math.round((ms - sec * 1000) * 1e6);
    if (Array.isArray(prev)) {
      sec -= prev[0];
      ns -= prev[1];
      if (ns < 0) { sec--; ns += 1e9; }
    }
    return [sec, ns];
  };
  hrtime.bigint = function () { return BigInt(Math.round((origin + nowMs()) * 1e6)); };
  proc.hrtime = hrtime;
}
if (typeof proc.uptime !== "function") proc.uptime = function uptime() { return (nowMs() - start) / 1000; };
if (typeof proc.memoryUsage !== "function") {
  proc.memoryUsage = function memoryUsage() { return { rss: 0, heapTotal: 0, heapUsed: 0, external: 0, arrayBuffers: 0 }; };
  proc.memoryUsage.rss = function () { return 0; };
}
if (!proc.execPath) proc.execPath = proc.argv && proc.argv[0] ? proc.argv[0] : "kataan";
if (!proc.title) proc.title = "kataan";
if (!proc.execArgv) proc.execArgv = [];
if (!proc.release) proc.release = { name: "node" };
if (typeof proc.umask !== "function") proc.umask = function umask() { return 18; };
if (typeof proc.chdir !== "function") {
  proc.chdir = function chdir() {
    var e = new Error("process.chdir() is not supported");
    e.code = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
    throw e;
  };
}
// Timers hand out Timeout / Immediate objects, as Node's do: `ref()`,
// `unref()`, `hasRef()`, `refresh()`, `close()`, and the numeric id as their
// primitive value (so `clearTimeout(+t)` works too).
if (typeof g.setTimeout === "function" && typeof h.timerRef === "function") {
  var raw = {
    setTimeout: g.setTimeout, setInterval: g.setInterval, setImmediate: g.setImmediate,
    clearTimeout: g.clearTimeout, clearInterval: g.clearInterval, clearImmediate: g.clearImmediate
  };
  var Timeout = function Timeout(id, cb, ms, repeat) {
    this._idleTimeout = ms;
    this._onTimeout = cb;
    this._repeat = repeat ? ms : null;
    this._destroyed = false;
    Object.defineProperty(this, "_id", { value: id });
  };
  // `hasRef()` is the object's own flag (it outlives the timer, as in Node).
  Timeout.prototype.ref = function ref() { this._unrefed = false; h.timerRef(this._id, true); return this; };
  Timeout.prototype.unref = function unref() { this._unrefed = true; h.timerRef(this._id, false); return this; };
  Timeout.prototype.hasRef = function hasRef() { return !this._unrefed; };
  Timeout.prototype.refresh = function refresh() { h.timerRefresh(this._id); return this; };
  Timeout.prototype.close = function close() { raw.clearTimeout(this._id); this._destroyed = true; return this; };
  Timeout.prototype[Symbol.toPrimitive] = function () { return this._id; };
  if (Symbol.dispose) Timeout.prototype[Symbol.dispose] = function () { this.close(); };
  var Immediate = function Immediate(id, cb) {
    this._onImmediate = cb;
    Object.defineProperty(this, "_id", { value: id });
  };
  Immediate.prototype.ref = Timeout.prototype.ref;
  Immediate.prototype.unref = Timeout.prototype.unref;
  Immediate.prototype.hasRef = Timeout.prototype.hasRef;
  if (Symbol.dispose) Immediate.prototype[Symbol.dispose] = function () { raw.clearImmediate(this._id); };
  var idOf = function (t) {
    if (t !== null && typeof t === "object" && typeof t._id === "number") return t._id;
    if (typeof t === "string" && t !== "") return Number(t);
    return t;
  };
  g.setTimeout = function setTimeout(cb, ms) {
    var id = raw.setTimeout.apply(undefined, arguments);
    var d = Number(ms);
    return new Timeout(id, cb, d >= 1 && d <= 2147483647 ? d : 1, false);
  };
  g.setInterval = function setInterval(cb, ms) {
    var id = raw.setInterval.apply(undefined, arguments);
    var d = Number(ms);
    return new Timeout(id, cb, d >= 1 && d <= 2147483647 ? d : 1, true);
  };
  g.setImmediate = function setImmediate(cb) {
    return new Immediate(raw.setImmediate.apply(undefined, arguments), cb);
  };
  g.clearTimeout = function clearTimeout(t) { raw.clearTimeout(idOf(t)); if (t instanceof Timeout) t._destroyed = true; };
  g.clearInterval = function clearInterval(t) { raw.clearInterval(idOf(t)); if (t instanceof Timeout) t._destroyed = true; };
  g.clearImmediate = function clearImmediate(t) { raw.clearImmediate(idOf(t)); };
  // `util.promisify(setTimeout)` / `(setImmediate)` resolve after the delay.
  var custom = Symbol.for("nodejs.util.promisify.custom");
  Object.defineProperty(g.setTimeout, custom, {
    configurable: true,
    value: function (ms, value) { return new Promise(function (resolve) { g.setTimeout(resolve, ms, value); }); }
  });
  Object.defineProperty(g.setImmediate, custom, {
    configurable: true,
    value: function (value) { return new Promise(function (resolve) { g.setImmediate(resolve, value); }); }
  });
}

// `util.promisify` honours `fn[util.promisify.custom]`.
if (g.util && typeof g.util.promisify === "function" && !g.util.promisify.custom) {
  var basePromisify = g.util.promisify;
  var promisifyCustom = Symbol.for("nodejs.util.promisify.custom");
  var promisify = function promisify(original) {
    if (typeof original === "function" && typeof original[promisifyCustom] === "function") return original[promisifyCustom];
    return basePromisify(original);
  };
  promisify.custom = promisifyCustom;
  g.util.promisify = promisify;
}

// Run when the program finishes on its own (the CLI calls it).
Object.defineProperty(proc, Symbol.for("kataan.exit"), {
  value: function () {
    if (exiting) return proc.exitCode;
    exiting = true;
    proc._exiting = true;
    var code = proc.exitCode === undefined ? 0 : Number(proc.exitCode) | 0;
    proc.emit("exit", code);
    return proc.exitCode === undefined ? code : Number(proc.exitCode) | 0;
  }
});
})
