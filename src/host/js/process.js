// `process` as Node shapes it: an EventEmitter with stdio streams, `exit`
// (with the `exit` event), `exitCode`, `emitWarning`, `hrtime`, `uptime`
// (ROADMAP §4.5).
(function (lib, h) {
"use strict";
var g = globalThis;
var proc = g.process;
var EE = lib.events;
// (`lib.stream` is read when a stdio stream is first made: it loads on use.)
if (!proc) return;

// Make `process` an EventEmitter without replacing the object.
if (!(proc instanceof EE)) {
  var own = Object.create(EE.prototype);
  Object.setPrototypeOf(proc, own);
  EE.init.call(proc);
}

function stdioStream(fd, write) {
  // As in Node, a terminal is a `tty.WriteStream` (with `isTTY`, `columns`,
  // `getColorDepth`, ...); anything else a plain Writable without `isTTY`.
  var s = h.isatty(fd) && lib.tty ? new lib.tty.WriteStream(fd) : new lib.stream.Writable({
    decodeStrings: false,
    write: function (chunk, enc, cb) {
      write(chunk);
      cb();
    }
  });
  s.fd = fd;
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
  // A terminal's size follows SIGWINCH (`'resize'`), as in Node. (Windows
  // has none: src/host/js/tty.js polls the console there.)
  if (s.isTTY && typeof s._refreshSize === "function" && proc.platform !== "win32" &&
      typeof h.signalMain === "function" && h.signalMain()) {
    try { proc.on("SIGWINCH", function () { s._refreshSize(); }); } catch (e) { /* no signals here */ }
  }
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
    // (A terminal is a `tty.ReadStream`, with `setRawMode`.)
    if (h.isatty(0) && lib.tty) {
      stdin = new lib.tty.ReadStream(0);
      return stdin;
    }
    var reading = false;
    stdin = new lib.stream.Readable({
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

// ----------------------------------------------------- signals and kill
// A signal's OS handler is in while `process` has listeners for it; each
// delivery emits `(name, signum)`. Only the main thread's `process` gets
// signals. The native side is src/host/signals.rs. As in Node, `process`'s
// own `newListener` / `removeListener` listeners drive it. Where the
// platform cannot deliver signals, adding a listener throws
// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` (rather than never firing).
var signalNums = typeof h.signalTable === "function" ? h.signalTable() : {};
function isSignal(type) {
  return typeof type === "string" && Object.prototype.hasOwnProperty.call(signalNums, type);
}
function errnoError(err, syscall) {
  var e = new Error(syscall + " " + err[1]);
  e.errno = err[0];
  e.code = err[1];
  e.syscall = syscall;
  return e;
}
function received(v) {
  if (v == null) return "Received " + v;
  if (typeof v === "function") return "Received function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    return v.constructor && v.constructor.name ? "Received an instance of " + v.constructor.name : "Received " + inspect(v);
  }
  var shown = typeof v === "string" ? "'" + v + "'" : inspect(v);
  if (shown.length > 28) shown = shown.slice(0, 25) + "...";
  return "Received type " + typeof v + " (" + shown + ")";
}
// (Node tracks `multipleResolves` listeners the same way, on every thread:
// these are its pair, so `process.listenerCount("newListener")` matches.)
var hasMultipleResolvesListener = false;
proc.on("newListener", (eventName) => {
  if (eventName === "multipleResolves") hasMultipleResolvesListener = true;
});
proc.on("removeListener", (eventName) => {
  if (eventName === "multipleResolves") hasMultipleResolvesListener = proc.listenerCount("multipleResolves") !== 0;
});
if (typeof h.signalStart === "function" && h.signalMain()) {
  var watching = false;
  var listening = Object.create(null);
  var onSignal = function (signum) {
    for (var name in listening) {
      if (signalNums[name] === signum) proc.emit(name, name, signum);
    }
  };
  // `newListener`: the first listener for a signal puts its handler in (a
  // failure throws, and the listener is not added).
  proc.on("newListener", function startListeningIfSignal(type) {
    if (!isSignal(type) || listening[type]) return;
    if (!watching) {
      h.signalWatch(onSignal);
      watching = true;
    }
    var err = h.signalStart(signalNums[type]);
    if (err !== 0) {
      if (err[1] === "ENOSYS") {
        var ue = new TypeError("The feature signal listeners (" + type + ") is unavailable on the current platform, which is being used to run Kataan");
        ue.code = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
        throw ue;
      }
      throw errnoError(err, "uv_signal_start");
    }
    listening[type] = true;
  });
  // `removeListener`: the last one gone takes it out.
  proc.on("removeListener", function stopListeningIfSignal(type) {
    if (!listening[type] || proc.listenerCount(type) !== 0) return;
    delete listening[type];
    // (`SIGIO` and `SIGPOLL` share a number.)
    for (var other in listening) if (signalNums[other] === signalNums[type]) return;
    h.signalStop(signalNums[type]);
  });
}
if (typeof h.processKill === "function") {
  proc.kill = function kill(pid, sig) {
    // (As Node checks: a numeric string passes.)
    if (pid != (pid | 0)) {
      var te = new TypeError('The "pid" argument must be of type number. ' + received(pid));
      te.code = "ERR_INVALID_ARG_TYPE";
      throw te;
    }
    var num;
    if (sig === (sig | 0)) num = sig;
    else {
      sig = sig || "SIGTERM";
      if (!isSignal(sig) || !signalNums[sig]) {
        var ue = new TypeError("Unknown signal: " + sig);
        ue.code = "ERR_UNKNOWN_SIGNAL";
        throw ue;
      }
      num = signalNums[sig];
    }
    var err = h.processKill(Number(pid), num);
    if (err !== 0) throw errnoError(err, "kill");
    return true;
  };
}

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

// ------------------------------------------- uncaught errors and rejections
// The event loop hands every throw nothing caught to `onUncaught`, and the
// engine's rejection tracker's events (after each nextTick / microtask
// checkpoint) to `onRejections` (src/host/timers.rs).
function inspect(v) {
  var u = g.util;
  if (u && typeof u.inspect === "function") {
    try { return u.inspect(v); } catch (e) { /* fall through */ }
  }
  try { return String(v); } catch (e2) { return Object.prototype.toString.call(v); }
}
function isErrorLike(v) {
  return v !== null && typeof v === "object" && typeof v.stack === "string" && typeof v.message === "string";
}
// `file:line`, the source line and a caret under its column, from the first
// frame of an error's stack that names a readable file.
function sourceContext(err) {
  // Where the engine saw it thrown (the throw's own line), when it did.
  if (typeof h.uncaughtSource === "function") {
    try {
      var at = h.uncaughtSource(err);
      // (`null`: a syntax error's stack that shows where it is.)
      if (at === null) return "";
      if (at) return at;
    } catch (e) { /* the stack's frames */ }
  }
  if (!isErrorLike(err)) return "";
  var lines = err.stack.split("\n");
  for (var i = 0; i < lines.length; i++) {
    var m = /(?:\(|^\s+at )((?:file:\/\/)?(?:[A-Za-z]:)?[^():]+):(\d+):(\d+)\)?\s*$/.exec(lines[i]);
    if (!m) continue;
    var file = m[1], line = Number(m[2]), col = Number(m[3]);
    if (file.indexOf("file://") === 0 && lib.url && lib.url.fileURLToPath) {
      try { file = lib.url.fileURLToPath(file); } catch (e) { continue; }
    }
    var text;
    try { text = lib.fs.readFileSync(file, "utf8"); } catch (e) { continue; }
    var src = text.split(/\r?\n/)[line - 1];
    if (src === undefined) continue;
    return file + ":" + line + "\n" + src + "\n" + " ".repeat(Math.max(0, col - 1)) + "^\n\n";
  }
  return "";
}
function versionLine() {
  var v = proc.versions && proc.versions.kataan;
  return "\nKataan" + (v ? " v" + v : "") + "\n";
}
// Prints `err` as Node prints an uncaught exception and ends the process.
// (A worker thread installs `process[kataan.onFatal]` instead, which ends
// just that worker.)
var kOnFatal = Symbol.for("kataan.onFatal");
function fatal(err, code) {
  if (typeof proc[kOnFatal] === "function") proc[kOnFatal](err, code);
  var text;
  try {
    // An error prints as its stack (`Name: message` and its frames), as
    // Node's inspect of an error does.
    text = sourceContext(err) + (isErrorLike(err) ? err.stack : inspect(err));
    // Own properties an error carries (`code`, …), as Node shows them.
    if (isErrorLike(err) && text.indexOf("\n}") < 0) {
      var extra = Object.keys(err).filter(function (k) { return k !== "stack" && k !== "message"; });
      if (extra.length) {
        text += " {\n" + extra.map(function (k) { return "  " + k + ": " + inspect(err[k]); }).join(",\n") + "\n}";
      }
    }
    text += "\n";
    if (!isErrorLike(err)) text += "(the value thrown was not an Error, so there is no stack)\n";
  } catch (e) {
    text = "Uncaught exception\n";
  }
  h.stderr(text + versionLine());
  proc.exitCode = code;
  // (A failing 'uncaughtException' listener skips the 'exit' event.)
  if (!exiting && code !== 7) {
    exiting = true;
    proc._exiting = true;
    try { proc.emit("exit", code); } catch (e) { /* the exit stands */ }
  }
  h.exit(code);
}
// `process.setUncaughtExceptionCaptureCallback(fn)`: `fn` takes every
// uncaught exception instead of the 'uncaughtException' event. `node:domain`
// installs `proc[kDomainCapture]` instead (it returns whether the active
// domain took the error), which makes the public setter throw.
var captureFn = null;
var kDomainCapture = Symbol.for("kataan.domainCapture");
proc.domain = null;
proc.setUncaughtExceptionCaptureCallback = function setUncaughtExceptionCaptureCallback(fn) {
  if (typeof proc[kDomainCapture] === "function") {
    var de = new Error("The `domain` module is in use, which is mutually exclusive with calling process.setUncaughtExceptionCaptureCallback()");
    de.code = "ERR_DOMAIN_CANNOT_SET_UNCAUGHT_EXCEPTION_CAPTURE";
    throw de;
  }
  if (fn === null) { captureFn = null; return; }
  if (typeof fn !== "function") {
    var te = new TypeError('The "fn" argument must be of type function or null. Received ' +
      (fn === undefined ? "undefined" : typeof fn === "number" ? "type number (" + fn + ")" : typeof fn === "string" ? "type string ('" + fn + "')" : "type " + typeof fn));
    te.code = "ERR_INVALID_ARG_TYPE";
    throw te;
  }
  if (captureFn !== null) {
    var ae = new Error("`process.setupUncaughtExceptionCapture()` was called while a capture callback was already active");
    ae.code = "ERR_UNCAUGHT_EXCEPTION_CAPTURE_ALREADY_SET";
    throw ae;
  }
  captureFn = fn;
};
proc.hasUncaughtExceptionCaptureCallback = function hasUncaughtExceptionCaptureCallback() {
  if (captureFn !== null) return true;
  var dc = proc[kDomainCapture];
  return typeof dc === "function" && proc.domain !== null && proc.domain !== undefined;
};
function onUncaught(err, fromPromise) {
  var origin = fromPromise ? "unhandledRejection" : "uncaughtException";
  try {
    proc.emit("uncaughtExceptionMonitor", err, origin);
  } catch (e) {
    fatal(e, 7);
  }
  if (captureFn !== null) {
    try { captureFn(err); } catch (e3) { fatal(e3, 7); }
    return;
  }
  var dcap = proc[kDomainCapture];
  if (typeof dcap === "function" && !fromPromise) {
    var took = false;
    try { took = dcap(err); } catch (e4) { fatal(e4, 7); }
    if (took) return;
  }
  if (proc.listenerCount("uncaughtException") > 0) {
    try {
      proc.emit("uncaughtException", err, origin);
    } catch (e2) {
      fatal(e2, 7);
    }
    return;
  }
  fatal(err, 1);
}
var rejectionText = "This error originated either by throwing inside of an async function without a catch block, " +
  "or by rejecting a promise which was not handled with .catch().";
function rejectionError(reason) {
  if (isErrorLike(reason)) return reason;
  var text;
  try { text = typeof reason === "symbol" ? reason.toString() : String(reason); }
  catch (x) { text = Object.prototype.toString.call(reason); }
  var e = new Error(rejectionText + " The promise rejected with the reason \"" + text + "\".");
  e.name = "UnhandledPromiseRejection";
  e.code = "ERR_UNHANDLED_REJECTION";
  return e;
}
// `--unhandled-rejections=<mode>` (from NODE_OPTIONS or execArgv), as Node
// defines the modes: throw (the default), strict, warn, none,
// warn-with-error-code.
function rejectionMode() {
  var opts = [];
  if (proc.env && typeof proc.env.NODE_OPTIONS === "string") opts = opts.concat(proc.env.NODE_OPTIONS.split(/\s+/));
  if (Array.isArray(proc.execArgv)) opts = opts.concat(proc.execArgv);
  var mode = "throw";
  for (var i = 0; i < opts.length; i++) {
    var m = /^--unhandled-rejections=(.*)$/.exec(opts[i]);
    if (m) mode = m[1];
  }
  return mode;
}
var mode;
var reported = new WeakSet();
var rejectionId = 0;
function warnRejection(reason) {
  rejectionId++;
  var w = new Error(isErrorLike(reason) ? reason.stack : inspect(reason));
  w.name = "UnhandledPromiseRejectionWarning";
  proc.emitWarning(w);
  var w2 = new Error("Unhandled promise rejection. " + rejectionText + " (rejection id: " + rejectionId + ")");
  w2.name = "UnhandledPromiseRejectionWarning";
  proc.emitWarning(w2);
}
// `node:domain` installs `proc[kDomainRejection](reason, asyncContext)`: a
// rejection left unhandled in a domain goes to the domain's 'error' (it
// returns whether the domain took it), as Node does.
var kDomainRejection = Symbol.for("kataan.domainRejection");
function unhandled(promise, reason, context) {
  if (mode === undefined) mode = rejectionMode();
  reported.add(promise);
  var dr = proc[kDomainRejection];
  if (typeof dr === "function" && dr(reason, context)) return;
  if (mode === "strict") {
    onUncaught(rejectionError(reason), true);
    if (!proc.emit("unhandledRejection", reason, promise)) warnRejection(reason);
    return;
  }
  var handled = proc.emit("unhandledRejection", reason, promise);
  if (mode === "none") return;
  if (mode === "warn") { warnRejection(reason); return; }
  if (handled) return;
  if (mode === "warn-with-error-code") {
    warnRejection(reason);
    proc.exitCode = 1;
    return;
  }
  onUncaught(rejectionError(reason), true);
}
function onRejections(events) {
  // A rejection handled later in the same checkpoint is not reported.
  var pending = [];
  for (var i = 0; i < events.length; i++) {
    var p = events[i][0];
    if (!events[i][2]) { pending.push(events[i]); continue; }
    var at = -1;
    for (var j = 0; j < pending.length; j++) if (pending[j] && pending[j][0] === p) at = j;
    if (at >= 0) pending[at] = null;
    else if (reported.has(p)) {
      reported.delete(p);
      proc.emit("rejectionHandled", p);
    }
  }
  for (var k = 0; k < pending.length; k++) if (pending[k]) unhandled(pending[k][0], pending[k][1], pending[k][3]);
}
var loopHooks = proc[Symbol.for("kataan.loopHooks")];
if (typeof loopHooks === "function") {
  loopHooks(onUncaught, onRejections);
  // A throw from a `queueMicrotask` callback is an uncaught exception (not a
  // rejection of the promise the engine queues it through).
  if (typeof g.queueMicrotask === "function") {
    var rawQueueMicrotask = g.queueMicrotask;
    g.queueMicrotask = function queueMicrotask(cb) {
      if (typeof cb !== "function") {
        var te = new TypeError('The "callback" argument must be of type function. Received ' + (cb === null ? "null" : typeof cb));
        te.code = "ERR_INVALID_ARG_TYPE";
        throw te;
      }
      rawQueueMicrotask(function () {
        try { cb(); } catch (e) { onUncaught(e, false); }
      });
    };
  }
}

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
if (!proc.execPath) proc.execPath = typeof h.execPath === "function" ? h.execPath() : (proc.argv && proc.argv[0] ? proc.argv[0] : "kataan");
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
  // (Made before the host schedules the timer, which takes it as the
  // timer's async_hooks resource: `h.nextTimerResource`; the id comes after.)
  var Timeout = function Timeout(cb, ms, repeat) {
    this._idleTimeout = ms;
    this._onTimeout = cb;
    this._repeat = repeat ? ms : null;
    this._destroyed = false;
  };
  var withId = function (t, id) {
    Object.defineProperty(t, "_id", { value: id });
    return t;
  };
  var hasResources = typeof h.nextTimerResource === "function";
  var schedule = function (rawFn, t, args) {
    if (hasResources) h.nextTimerResource(t);
    var id;
    try {
      id = rawFn.apply(undefined, args);
    } catch (e) {
      // (Scheduled, the host took it; refused, it is dropped.)
      if (hasResources) h.nextTimerResource(undefined);
      throw e;
    }
    return withId(t, id);
  };
  // `hasRef()` is the object's own flag (it outlives the timer, as in Node).
  Timeout.prototype.ref = function ref() { this._unrefed = false; h.timerRef(this._id, true); return this; };
  Timeout.prototype.unref = function unref() { this._unrefed = true; h.timerRef(this._id, false); return this; };
  Timeout.prototype.hasRef = function hasRef() { return !this._unrefed; };
  Timeout.prototype.refresh = function refresh() { h.timerRefresh(this._id); return this; };
  Timeout.prototype.close = function close() { raw.clearTimeout(this._id); this._destroyed = true; return this; };
  Timeout.prototype[Symbol.toPrimitive] = function () { return this._id; };
  if (Symbol.dispose) Timeout.prototype[Symbol.dispose] = function () { this.close(); };
  var Immediate = function Immediate(cb) {
    this._onImmediate = cb;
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
    var d = Number(ms);
    return schedule(raw.setTimeout, new Timeout(cb, d >= 1 && d <= 2147483647 ? d : 1, false), arguments);
  };
  g.setInterval = function setInterval(cb, ms) {
    var d = Number(ms);
    return schedule(raw.setInterval, new Timeout(cb, d >= 1 && d <= 2147483647 ? d : 1, true), arguments);
  };
  g.setImmediate = function setImmediate(cb) {
    return schedule(raw.setImmediate, new Immediate(cb), arguments);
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
