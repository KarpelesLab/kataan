// node:readline and node:readline/promises (ROADMAP §4.5): line-oriented
// reading over any Readable — `line` events, `question`, `prompt`, async
// iteration, `close` — plus the ANSI cursor helpers. Input is processed as
// a non-terminal stream (no in-line editing, history or completion on a
// TTY). Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var StringDecoder = lib.string_decoder.StringDecoder;
var tick = function (f, a, b) { g.process.nextTick(f, a, b); };
var CSI = "\x1b[";

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
function abortError(signal) {
  var e = new Error("The operation was aborted");
  e.name = "AbortError";
  e.code = "ABORT_ERR";
  if (signal && signal.reason !== undefined) e.cause = signal.reason;
  return e;
}

// ------------------------------------------------------------ Interface
// As in Node: `InterfaceConstructor` sets an interface up, the (internal)
// `Interface` class holds its methods, and the exported `Interface` is a
// callable function over that class (with the callback `question`).
function InterfaceConstructor(input, output, completer, terminal) {
  EE.call(this);
  var opts = input;
  if (!(input && typeof input === "object" && typeof input.on !== "function")) {
    opts = { input: input, output: output, completer: completer, terminal: terminal };
  }
  opts = opts || {};
  this.input = opts.input;
  this.output = opts.output;
  this.terminal = opts.terminal !== undefined ? !!opts.terminal : !!(this.output && this.output.isTTY);
  this.crlfDelay = opts.crlfDelay === undefined ? 100 : Math.max(100, Number(opts.crlfDelay));
  this.historySize = opts.historySize === undefined ? 30 : opts.historySize;
  this.history = [];
  this.line = "";
  this.cursor = 0;
  // (`closed` stays undefined until `close()`, as in Node.)
  this.paused = false;
  this._prompt = opts.prompt === undefined ? "> " : String(opts.prompt);
  this._oldPrompt = null;
  this._questionCb = null;
  this._sawCR = false;
  this._crTime = 0;
  this._decoder = new StringDecoder("utf8");
  var self = this;
  if (opts.signal) {
    var signal = opts.signal;
    if (signal.aborted) tick(function () { self.close(); });
    else signal.addEventListener("abort", function () { self.close(); }, { once: true });
  }
  if (this.input) {
    this._onData = function (chunk) { self._normalWrite(chunk); };
    this._onEnd = function () {
      var rest = self._decoder.end();
      if (rest) self._feed(rest);
      if (self.line.length > 0) {
        var last = self.line;
        self.line = "";
        self.cursor = 0;
        self._onLine(last);
      }
      self.close();
    };
    this.input.on("data", this._onData);
    this.input.on("end", this._onEnd);
    if (typeof this.input.resume === "function") this.input.resume();
  }
}
inherit(InterfaceConstructor, EE);
class InterfaceBase extends InterfaceConstructor {}
Object.defineProperty(InterfaceBase, "name", { value: "Interface" });
var IP = InterfaceBase.prototype;
function method(name, f) {
  Object.defineProperty(IP, name, { value: f, writable: true, enumerable: false, configurable: true });
}

method("_normalWrite", function (chunk) {
  if (chunk === undefined || chunk === null) return;
  var s = typeof chunk === "string" ? chunk : this._decoder.write(chunk);
  this._feed(s);
});
// Splits `s` into lines (`\r\n`, `\n` or `\r`; a `\n` right after a chunk
// that ended in `\r` within `crlfDelay` ms belongs to it).
method("_feed", function (s) {
  if (s.length === 0) return;
  if (this._sawCR && s.charCodeAt(0) === 10 && Date.now() - this._crTime <= this.crlfDelay) s = s.slice(1);
  this._sawCR = false;
  var start = 0;
  for (var i = 0; i < s.length; i++) {
    var c = s.charCodeAt(i);
    if (c !== 10 && c !== 13) continue;
    var line = this.line + s.slice(start, i);
    this.line = "";
    this.cursor = 0;
    if (c === 13) {
      if (i + 1 < s.length) { if (s.charCodeAt(i + 1) === 10) i++; }
      else { this._sawCR = true; this._crTime = Date.now(); }
    }
    start = i + 1;
    this._onLine(line);
  }
  this.line += s.slice(start);
  this.cursor = this.line.length;
});
method("_onLine", function (line) {
  if (this.historySize > 0 && line.length > 0) {
    this.history.unshift(line);
    if (this.history.length > this.historySize) this.history.pop();
  }
  if (this._questionCb) {
    var cb = this._questionCb;
    this._questionCb = null;
    this.setPrompt(this._oldPrompt);
    cb(line);
  } else {
    this.emit("line", line);
  }
});
method("_writeToOutput", function (s) {
  if (this.output && typeof this.output.write === "function") this.output.write(s);
});
method("setPrompt", function setPrompt(p) { this._prompt = String(p); });
method("getPrompt", function getPrompt() { return this._prompt; });
method("prompt", function prompt(preserveCursor) {
  if (this.paused) this.resume();
  if (this.closed) throw codeError(Error, "readline was closed", "ERR_USE_AFTER_CLOSE");
  this._writeToOutput(this._prompt);
});
method("_question", function (query, options, cb) {
  if (typeof options === "function") { cb = options; options = {}; }
  options = options || {};
  if (this.closed) throw codeError(Error, "readline was closed", "ERR_USE_AFTER_CLOSE");
  if (typeof cb !== "function") return;
  var signal = options.signal;
  if (signal && signal.aborted) return;
  if (this._questionCb) { this.prompt(); return; }
  var self = this;
  if (signal) {
    var onAbort = function () {
      if (self._questionCb === wrapped) {
        self._questionCb = null;
        self.setPrompt(self._oldPrompt);
        self._writeToOutput("\r\n");
      }
    };
    signal.addEventListener("abort", onAbort, { once: true });
  }
  var wrapped = function (answer) {
    if (signal) signal.removeEventListener("abort", onAbort);
    cb(answer);
  };
  this._oldPrompt = this._prompt;
  this.setPrompt(query);
  this._questionCb = wrapped;
  this.prompt();
});
method("write", function write(data, key) {
  if (this.closed) throw codeError(Error, "readline was closed", "ERR_USE_AFTER_CLOSE");
  if (this.paused) this.resume();
  this._normalWrite(data);
});
method("pause", function pause() {
  if (this.paused) return this;
  if (this.input && typeof this.input.pause === "function") this.input.pause();
  this.paused = true;
  this.emit("pause");
  return this;
});
method("resume", function resume() {
  if (!this.paused) return this;
  if (this.input && typeof this.input.resume === "function") this.input.resume();
  this.paused = false;
  this.emit("resume");
  return this;
});
method("close", function close() {
  if (this.closed) return;
  this.pause();
  if (this.input) {
    this.input.removeListener("data", this._onData);
    this.input.removeListener("end", this._onEnd);
  }
  this.closed = true;
  this.emit("close");
});
method("getCursorPos", function getCursorPos() {
  return { rows: 0, cols: this._prompt.length + this.cursor };
});
if (Symbol.dispose) method(Symbol.dispose, function () { this.close(); });

// Async iteration over the lines (buffered from the iterator's creation).
method(Symbol.asyncIterator, {
  [Symbol.asyncIterator]() {
  var self = this;
  var queue = [], waiting = [], done = this.closed;
  var onLine = function (line) {
    if (waiting.length) waiting.shift().resolve({ value: line, done: false });
    else {
      queue.push(line);
      // (A slow consumer: stop reading until it catches up.)
      if (queue.length >= 1024) self.pause();
    }
  };
  var onClose = function () {
    done = true;
    self.removeListener("line", onLine);
    while (waiting.length) waiting.shift().resolve({ value: undefined, done: true });
  };
  this.on("line", onLine);
  this.once("close", onClose);
  var it = {
    next: function () {
      if (queue.length) {
        var v = queue.shift();
        if (queue.length < 512 && self.paused && !self.closed) self.resume();
        return Promise.resolve({ value: v, done: false });
      }
      if (done) return Promise.resolve({ value: undefined, done: true });
      return new Promise(function (resolve, reject) { waiting.push({ resolve: resolve, reject: reject }); });
    },
    return: function () {
      self.removeListener("line", onLine);
      self.removeListener("close", onClose);
      done = true;
      // (As in Node 22 the interface stays open; its input stops.)
      self.pause();
      return Promise.resolve({ value: undefined, done: true });
    }
  };
  it[Symbol.asyncIterator] = function () { return this; };
  return it;
  }
}[Symbol.asyncIterator]);
method("clearLine", function clearLine() {
  this.line = "";
  this.cursor = 0;
  if (this.output && typeof this.output.write === "function") {
    this.output.write(CSI + "1G" + CSI + "0K");
  }
});
Object.defineProperty(IP, "columns", {
  configurable: true, enumerable: false,
  get: function () { return this.output && this.output.columns ? this.output.columns : Infinity; }
});

// The exported, callable `Interface`.
function Interface(input, output, completer, terminal) {
  if (!(this instanceof Interface)) return new Interface(input, output, completer, terminal);
  InterfaceConstructor.call(this, input, output, completer, terminal);
}
Object.setPrototypeOf(Interface.prototype, IP);
Object.setPrototypeOf(Interface, InterfaceBase);
Interface.prototype.question = function question(query, options, cb) { this._question(query, options, cb); };
Interface.prototype.question[Symbol.for("nodejs.util.promisify.custom")] = function question(query, options) {
  var self = this;
  return new Promise(function (resolve, reject) {
    var signal = options && options.signal;
    if (signal && signal.aborted) { reject(abortError(signal)); return; }
    self._question(query, options, resolve);
  });
};

function createInterface(input, output, completer, terminal) {
  return new Interface(input, output, completer, terminal);
}

// ------------------------------------------------------------ cursor helpers
function finish(stream, data, cb) {
  if (!stream) {
    if (typeof cb === "function") tick(cb, null);
    return true;
  }
  return stream.write(data, cb);
}
function cursorTo(stream, x, y, cb) {
  if (typeof y === "function") { cb = y; y = undefined; }
  if (Number.isNaN(x) || Number.isNaN(y)) {
    throw codeError(TypeError, "The argument 'x' is invalid. Received NaN", "ERR_INVALID_ARG_VALUE");
  }
  if (typeof x !== "number") {
    if (typeof cb === "function") tick(cb, null);
    return true;
  }
  var data = typeof y !== "number" ? CSI + (x + 1) + "G" : CSI + (y + 1) + ";" + (x + 1) + "H";
  return finish(stream, data, cb);
}
function moveCursor(stream, dx, dy, cb) {
  var data = "";
  if (dx < 0) data += CSI + -dx + "D";
  else if (dx > 0) data += CSI + dx + "C";
  if (dy < 0) data += CSI + -dy + "A";
  else if (dy > 0) data += CSI + dy + "B";
  if (data === "") {
    if (typeof cb === "function") tick(cb, null);
    return true;
  }
  return finish(stream, data, cb);
}
function clearLine(stream, dir, cb) {
  var data = dir < 0 ? CSI + "1K" : dir > 0 ? CSI + "0K" : CSI + "2K";
  return finish(stream, data, cb);
}
function clearScreenDown(stream, cb) { return finish(stream, CSI + "0J", cb); }

// `keypress` events for each key in `stream`'s data (a basic decoder:
// printable characters, control keys, arrows and the common escapes).
var KEYS = { A: "up", B: "down", C: "right", D: "left", H: "home", F: "end" };
function emitKeypressEvents(stream) {
  if (!stream || stream._kataanKeypress) return;
  stream._kataanKeypress = true;
  var decoder = new StringDecoder("utf8");
  stream.on("data", function (chunk) {
    if (stream.listenerCount("keypress") === 0) return;
    var s = typeof chunk === "string" ? chunk : decoder.write(chunk);
    for (var i = 0; i < s.length; i++) {
      var ch = s[i], key = { sequence: ch, name: undefined, ctrl: false, meta: false, shift: false };
      var code = s.charCodeAt(i);
      if (ch === "\x1b" && s[i + 1] === "[" && i + 2 < s.length) {
        var fin = s[i + 2];
        key.sequence = s.slice(i, i + 3);
        key.name = KEYS[fin] || "undefined";
        key.code = "[" + fin;
        i += 2;
        stream.emit("keypress", undefined, key);
        continue;
      }
      if (ch === "\r") key.name = "return";
      else if (ch === "\n") key.name = "enter";
      else if (ch === "\t") key.name = "tab";
      else if (ch === "\x7f" || ch === "\b") key.name = "backspace";
      else if (ch === "\x1b") { key.name = "escape"; key.meta = true; }
      else if (ch === " ") key.name = "space";
      else if (code < 32) { key.name = String.fromCharCode(code + 96); key.ctrl = true; }
      else if (/[a-z0-9]/.test(ch)) key.name = ch;
      else if (/[A-Z]/.test(ch)) { key.name = ch.toLowerCase(); key.shift = true; }
      stream.emit("keypress", code < 32 && ch !== "\r" && ch !== "\n" && ch !== "\t" ? undefined : ch, key);
    }
  });
}

// ------------------------------------------------------------ promises
class PInterface extends InterfaceBase {
  constructor(input, output, completer, terminal) {
    super(input, output, completer, terminal);
  }
  question(query, options = undefined) {
    var self = this;
    options = options || {};
    return new Promise(function (resolve, reject) {
      var signal = options.signal;
      if (signal && signal.aborted) { reject(abortError(signal)); return; }
      if (self.closed) { reject(codeError(Error, "readline was closed", "ERR_USE_AFTER_CLOSE")); return; }
      var onAbort;
      if (signal) {
        onAbort = function () { reject(abortError(signal)); };
        signal.addEventListener("abort", onAbort, { once: true });
      }
      self._question(query, options, function (answer) {
        if (signal) signal.removeEventListener("abort", onAbort);
        resolve(answer);
      });
    });
  }
}
Object.defineProperty(PInterface, "name", { value: "Interface" });

// Readline: queued cursor actions, written on `commit()`.
class Readline {
  constructor(stream, options = undefined) {
    this._stream = stream;
    this._todo = [];
    this._auto = !!(options && options.autoCommit);
  }
  _add(data) {
    if (this._auto) this._stream.write(data);
    else this._todo.push(data);
    return this;
  }
  cursorTo(x, y = undefined) {
    return this._add(typeof y !== "number" ? CSI + (x + 1) + "G" : CSI + (y + 1) + ";" + (x + 1) + "H");
  }
  moveCursor(dx, dy) {
    var data = "";
    if (dx < 0) data += CSI + -dx + "D";
    else if (dx > 0) data += CSI + dx + "C";
    if (dy < 0) data += CSI + -dy + "A";
    else if (dy > 0) data += CSI + dy + "B";
    return data ? this._add(data) : this;
  }
  clearLine(dir) {
    return this._add(dir < 0 ? CSI + "1K" : dir > 0 ? CSI + "0K" : CSI + "2K");
  }
  clearScreenDown() { return this._add(CSI + "0J"); }
  commit() {
    var data = this._todo.join(""), stream = this._stream;
    this._todo = [];
    return new Promise(function (resolve) { if (data) stream.write(data, function () { resolve(); }); else resolve(); });
  }
  rollback() { this._todo = []; return this; }
}

var promises = {
  Interface: PInterface,
  Readline: Readline,
  createInterface: function createInterface(input, output, completer, terminal) {
    return new PInterface(input, output, completer, terminal);
  }
};

return {
  Interface: Interface,
  clearLine: clearLine,
  clearScreenDown: clearScreenDown,
  createInterface: createInterface,
  cursorTo: cursorTo,
  emitKeypressEvents: emitKeypressEvents,
  moveCursor: moveCursor,
  promises: promises
};
})
