// `node:console`: the global `console`, and its `Console` class (a console
// over any pair of writable streams), as Node 22 shapes them.
(function (lib, h) {
"use strict";
var g = globalThis;
var util = g.util;
var defProp = Object.defineProperty;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}

function warn(msg) {
  if (g.process && typeof g.process.emitWarning === "function") g.process.emitWarning(msg);
}

// `console.time` durations as Node prints them: `1.234ms`, `1.234s`,
// `1:02.345 (m:ss.mmm)`, `1:02:03.456 (h:mm:ss.mmm)`.
function pad2(n) { return n < 10 ? "0" + n : String(n); }
function formatTime(ms) {
  if (ms < 1000) return Number(ms.toFixed(3)) + "ms";
  if (ms < 60000) return (ms / 1000).toFixed(3) + "s";
  var hours = Math.floor(ms / 3600000);
  var rest = ms - hours * 3600000;
  var minutes = Math.floor(rest / 60000);
  var parts = ((rest - minutes * 60000) / 1000).toFixed(3).split(".");
  var head = hours !== 0 ? hours + ":" + pad2(minutes) : String(minutes);
  return head + ":" + pad2(Number(parts[0])) + "." + parts[1] + " (" + (hours !== 0 ? "h:m" : "") + "m:ss.mmm)";
}

var consoles = new WeakSet();

function Console(options /* or stdout, stderr, ignoreErrors */) {
  if (!new.target) return Reflect.construct(Console, arguments);
  var stderr = arguments[1], ignoreErrors = arguments[2];
  if (!options || typeof options.write === "function") {
    options = { stdout: options, stderr: stderr, ignoreErrors: ignoreErrors };
  }
  var out = options.stdout;
  var err = options.stderr === undefined ? out : options.stderr;
  if (!out || typeof out.write !== "function") {
    throw codeError(TypeError, "Console expects a writable stream instance for stdout", "ERR_CONSOLE_WRITABLE_STREAM");
  }
  if (!err || typeof err.write !== "function") {
    throw codeError(TypeError, "Console expects a writable stream instance for stderr", "ERR_CONSOLE_WRITABLE_STREAM");
  }
  var indentWidth = options.groupIndentation === undefined ? 2 : options.groupIndentation;
  if (typeof indentWidth !== "number" || indentWidth !== Math.floor(indentWidth) || indentWidth < 0 || indentWidth > 1000) {
    throw codeError(RangeError, 'The value of "groupIndentation" is out of range. It must be >= 0 && <= 1000. Received ' + String(indentWidth), "ERR_OUT_OF_RANGE");
  }
  var hidden = function (k, v) { defProp(this, k, { value: v, writable: true, configurable: true, enumerable: false }); }.bind(this);
  hidden("_stdout", out);
  hidden("_stderr", err);
  hidden("_ignoreErrors", options.ignoreErrors !== false);
  hidden("_times", new Map());
  hidden("_counts", new Map());
  hidden("_indent", "");
  hidden("_indentWidth", indentWidth);
  hidden("_inspectOptions", options.inspectOptions);
  consoles.add(this);
  // Node's methods are own properties bound to the instance (so they can be
  // passed around detached).
  var self = this;
  METHODS.forEach(function (name) {
    var bound = Console.prototype[name].bind(self);
    defProp(bound, "name", { value: name, configurable: true });
    self[name] = bound;
  });
}

defProp(Console, Symbol.hasInstance, {
  value: function (v) { return v === g.console || consoles.has(v) || Function.prototype[Symbol.hasInstance].call(this, v); },
  configurable: true
});

function write(con, toErr, text) {
  var s = toErr ? con._stderr : con._stdout;
  if (con._indent) text = con._indent + text.split("\n").join("\n" + con._indent);
  text += "\n";
  if (!con._ignoreErrors) { s.write(text); return; }
  try {
    if (typeof s.listenerCount === "function" && s.listenerCount("error") === 0 && typeof s.once === "function") {
      s.once("error", function () {});
    }
    s.write(text, function () {});
  } catch (e) { /* ignored, as Node's `ignoreErrors` */ }
}

function fmt(con, args) {
  var o = con._inspectOptions;
  return o ? util.formatWithOptions.apply(null, [o].concat(args)) : util.format.apply(null, args);
}

var proto = {
  log: function log() { write(this, false, fmt(this, Array.prototype.slice.call(arguments))); },
  warn: function warn() { write(this, true, fmt(this, Array.prototype.slice.call(arguments))); },
  dir: function dir(obj, options) {
    var o = Object.assign({ customInspect: false }, this._inspectOptions, options);
    write(this, false, util.inspect(obj, o));
  },
  time: function time(label) {
    label = label === undefined ? "default" : String(label);
    if (this._times.has(label)) { warn("Label '" + label + "' already exists for console.time()"); return; }
    this._times.set(label, g.performance.now());
  },
  timeEnd: function timeEnd(label) {
    label = label === undefined ? "default" : String(label);
    var t = this._times.get(label);
    if (t === undefined) { warn("No such label '" + label + "' for console.timeEnd()"); return; }
    this._times.delete(label);
    write(this, false, label + ": " + formatTime(g.performance.now() - t));
  },
  timeLog: function timeLog(label) {
    label = label === undefined ? "default" : String(label);
    var t = this._times.get(label);
    if (t === undefined) { warn("No such label '" + label + "' for console.timeLog()"); return; }
    var rest = Array.prototype.slice.call(arguments, 1);
    var line = label + ": " + formatTime(g.performance.now() - t);
    if (rest.length) line += " " + fmt(this, rest);
    write(this, false, line);
  },
  trace: function trace() {
    var e = { name: "Trace", message: fmt(this, Array.prototype.slice.call(arguments)) };
    Error.captureStackTrace ? Error.captureStackTrace(e, trace) : (e.stack = new Error().stack);
    var stack = String(e.stack);
    if (stack.indexOf("Trace") !== 0) stack = "Trace: " + e.message + stack.slice(stack.indexOf("\n"));
    write(this, true, stack);
  },
  assert: function assert(value) {
    if (value) return;
    var rest = Array.prototype.slice.call(arguments, 1);
    if (rest.length && typeof rest[0] === "string") rest[0] = "Assertion failed: " + rest[0];
    else rest.unshift("Assertion failed");
    this.warn.apply(this, rest);
  },
  clear: function clear() {
    var s = this._stdout;
    if (s && s.isTTY && typeof s.cursorTo === "function") {
      s.cursorTo(0, 0);
      s.clearScreenDown();
    } else if (s && s.isTTY) {
      s.write("\x1b[1;1H\x1b[0J");
    }
  },
  count: function count(label) {
    label = label === undefined ? "default" : String(label);
    var n = (this._counts.get(label) || 0) + 1;
    this._counts.set(label, n);
    write(this, false, label + ": " + n);
  },
  countReset: function countReset(label) {
    label = label === undefined ? "default" : String(label);
    if (!this._counts.has(label)) { warn("Count for '" + label + "' does not exist"); return; }
    this._counts.delete(label);
  },
  group: function group() {
    if (arguments.length) this.log.apply(this, arguments);
    this._indent += " ".repeat(this._indentWidth);
  },
  groupEnd: function groupEnd() {
    this._indent = this._indent.slice(0, Math.max(0, this._indent.length - this._indentWidth));
  },
  table: function table(data, properties) {
    var t = data !== null && typeof data === "object" ? h.consoleTable(data, properties) : null;
    if (t === null) { this.log(data); return; }
    write(this, false, t);
  }
};
proto.debug = function debug() { this.log.apply(this, arguments); };
proto.info = function info() { this.log.apply(this, arguments); };
proto.dirxml = function dirxml() { this.log.apply(this, arguments); };
proto.error = function error() { this.warn.apply(this, arguments); };
proto.groupCollapsed = function groupCollapsed() { this.group.apply(this, arguments); };

var METHODS = ["log", "warn", "dir", "time", "timeEnd", "timeLog", "trace", "assert", "clear",
  "count", "countReset", "group", "groupEnd", "table", "debug", "info", "dirxml", "error", "groupCollapsed"];
METHODS.forEach(function (name) {
  defProp(Console.prototype, name, { value: proto[name], writable: true, configurable: true, enumerable: true });
});

var con = g.console;
if (con) defProp(con, "Console", { value: Console, writable: true, configurable: true, enumerable: true });
return con;
})
