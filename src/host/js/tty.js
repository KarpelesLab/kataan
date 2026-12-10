// `node:tty`: `isatty`, and the terminal streams `ReadStream` / `WriteStream`
// (what `process.stdin` / `process.stdout` / `process.stderr` are on a
// terminal). Only the standard streams can be terminals here; the window
// size and raw mode are native (src/host/coreprims.rs). The streams are
// `stream.Readable` / `stream.Writable`s rather than `net.Socket`s. On Unix,
// `process.stdout` / `process.stderr` listen for SIGWINCH (see
// src/host/js/process.js) and call `_refreshSize()`, which re-reads the size
// and emits `'resize'` when it changed. Windows has no SIGWINCH: there a
// console stream with `'resize'` listeners polls its size (`pollResize`).
(function (lib, h) {
"use strict";
var g = globalThis;
var stream = lib.stream;

function isatty(fd) {
  return Number.isInteger(fd) && fd >= 0 && fd <= 2147483647 && h.ttyIsatty(fd);
}

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}

function checkFd(fd) {
  if (!Number.isInteger(fd) || fd < 0 || fd > 2147483647) {
    throw codeError(RangeError, '"fd" must be a positive integer: ' + fd, "ERR_INVALID_FD");
  }
}

function initFailed() {
  var e = new Error("TTY initialization failed: uv_tty_init returned EINVAL (invalid argument)");
  Object.defineProperty(e, "name", { value: "SystemError", writable: true, configurable: true, enumerable: false });
  e.code = "ERR_TTY_INIT_FAILED";
  e.info = { errno: -22, code: "EINVAL", message: "invalid argument", syscall: "uv_tty_init" };
  e.errno = -22;
  e.syscall = "uv_tty_init";
  return e;
}

// ------------------------------------------------------------ ReadStream

function ReadStream(fd, options) {
  if (!(this instanceof ReadStream)) return new ReadStream(fd, options);
  checkFd(fd);
  if (!h.ttyIsatty(fd)) throw initFailed();
  var reading = false;
  stream.Readable.call(this, Object.assign({}, options, {
    read: function () {
      if (reading) return;
      reading = true;
      var self = this;
      h.async.read(fd, 65536, null, function (err, chunk) {
        reading = false;
        if (err) { self.destroy(err); return; }
        if (chunk.length === 0) self.push(null);
        else self.push(chunk);
      });
    }
  }));
  this.fd = fd;
  this.isRaw = false;
  this.isTTY = true;
}
Object.setPrototypeOf(ReadStream.prototype, stream.Readable.prototype);
Object.setPrototypeOf(ReadStream, stream.Readable);

ReadStream.prototype.setRawMode = function setRawMode(flag) {
  flag = !!flag;
  var errno = h.ttySetRawMode(this.fd, flag);
  if (errno !== 0) {
    var e = new Error("setRawMode EIO");
    e.errno = -errno;
    e.code = "EIO";
    e.syscall = "setRawMode";
    this.emit("error", e);
    return this;
  }
  this.isRaw = flag;
  return this;
};

// ----------------------------------------------------------- WriteStream

function writerFor(fd) {
  if (fd === 1) return h.stdout;
  if (fd === 2) return h.stderr;
  return function (chunk) { lib.fs.writeSync(fd, chunk); };
}

function WriteStream(fd) {
  if (!(this instanceof WriteStream)) return new WriteStream(fd);
  checkFd(fd);
  var out = writerFor(fd);
  stream.Writable.call(this, {
    decodeStrings: false,
    write: function (chunk, enc, cb) {
      if (typeof chunk === "string" && enc && enc !== "utf8" && enc !== "utf-8" && enc !== "buffer") {
        chunk = g.Buffer.from(chunk, enc);
      }
      out(chunk);
      cb();
    }
  });
  this.fd = fd;
  this._type = "tty";
  var size = h.ttyWindowSize(fd);
  if (size) {
    this.columns = size[0];
    this.rows = size[1];
  }
  if (g.process && g.process.platform === "win32") pollResize(this);
}

// Windows has no SIGWINCH: while a console stream has `'resize'`
// listeners, an unref'd timer re-reads the console's window size four times
// a second (`_refreshSize` emits `'resize'` when it changed). Nothing runs
// without listeners, and the timer never keeps the process alive.
function pollResize(s) {
  var timer = null;
  s.on("newListener", function (ev) {
    if (ev !== "resize" || timer !== null) return;
    timer = g.setInterval(function () { s._refreshSize(); }, 250);
    if (timer && typeof timer.unref === "function") timer.unref();
  });
  s.on("removeListener", function (ev) {
    if (ev !== "resize" || timer === null || s.listenerCount("resize") !== 0) return;
    g.clearInterval(timer);
    timer = null;
  });
}
Object.setPrototypeOf(WriteStream.prototype, stream.Writable.prototype);
Object.setPrototypeOf(WriteStream, stream.Writable);

WriteStream.prototype.isTTY = true;

var FORCE = { "": 4, "1": 4, "true": 4, "2": 8, "3": 24 };
var TERMS = {
  eterm: 4, cons25: 4, console: 4, cygwin: 4, dtterm: 4, gnome: 4, hurd: 4,
  jfbterm: 4, konsole: 4, kterm: 4, mlterm: 4, mosh: 24, putty: 4, st: 4,
  "rxvt-unicode-24bit": 24, terminator: 24
};
var TERM_PATTERNS = [/ansi/, /color/, /linux/, /^con[0-9]*x[0-9]/, /^rxvt/, /^screen/, /^xterm/, /^vt100/, /^vt220/];
var CI_256 = ["APPVEYOR", "BUILDKITE", "CIRCLECI", "DRONE", "GITEA_ACTIONS", "GITHUB_ACTIONS", "GITLAB_CI", "TRAVIS"];

// The bits of color the terminal described by `env` supports: 1, 4, 8 or
// 24, decided from the environment as Node decides it.
function getColorDepth(env) {
  if (env === undefined) env = g.process.env;
  if (env.FORCE_COLOR !== undefined) {
    var f = FORCE[env.FORCE_COLOR];
    return f === undefined ? 1 : f;
  }
  if (env.NODE_DISABLE_COLORS !== undefined || env.NO_COLOR !== undefined || env.TERM === "dumb") return 1;
  if (g.process.platform === "win32") return 24;
  if (env.TMUX) return 8;
  if (env.CI !== undefined) {
    if (CI_256.some(function (k) { return k in env; }) || env.CI_NAME === "codeship") return 8;
    return 1;
  }
  if ("TEAMCITY_VERSION" in env) return /^(9\.(0*[1-9]\d*)\.|\d{2,}\.)/.test(env.TEAMCITY_VERSION) ? 4 : 1;
  switch (env.TERM_PROGRAM) {
    case "iTerm.app":
      return !env.TERM_PROGRAM_VERSION || /^[0-2]\./.test(env.TERM_PROGRAM_VERSION) ? 8 : 24;
    case "HyperTerm":
    case "MacTerm":
      return 24;
    case "Apple_Terminal":
      return 8;
  }
  if (env.COLORTERM === "truecolor" || env.COLORTERM === "24bit") return 24;
  if (env.TERM) {
    if (/^xterm-256/.test(env.TERM)) return 8;
    var t = env.TERM.toLowerCase();
    if (TERMS[t] !== undefined) return TERMS[t];
    if (TERM_PATTERNS.some(function (re) { return re.test(t); })) return 4;
  }
  if (env.COLORTERM) return 4;
  return 1;
}
WriteStream.prototype.getColorDepth = getColorDepth;

WriteStream.prototype.hasColors = function hasColors(count, env) {
  if (env === undefined && (count === undefined || (typeof count === "object" && count !== null))) {
    env = count;
    count = 16;
  } else if (typeof count !== "number") {
    var shown = count === null ? "null" : typeof count === "object" || typeof count === "function" ? typeof count
      : "type " + typeof count + " (" + (typeof count === "string" ? "'" + count + "'" : String(count)) + ")";
    throw codeError(TypeError, 'The "count" argument must be of type number. Received ' + shown, "ERR_INVALID_ARG_TYPE");
  } else if (!Number.isInteger(count)) {
    throw codeError(RangeError, 'The value of "count" is out of range. It must be an integer. Received ' + count, "ERR_OUT_OF_RANGE");
  } else if (count < 2 || count > Number.MAX_SAFE_INTEGER) {
    throw codeError(RangeError, 'The value of "count" is out of range. It must be >= 2 && <= 9007199254740991. Received ' + count, "ERR_OUT_OF_RANGE");
  }
  return count <= Math.pow(2, getColorDepth(env));
};

WriteStream.prototype._refreshSize = function _refreshSize() {
  var size = h.ttyWindowSize(this.fd);
  if (!size) return;
  var oldCols = this.columns, oldRows = this.rows;
  this.columns = size[0];
  this.rows = size[1];
  if (oldCols !== size[0] || oldRows !== size[1]) this.emit("resize");
};

var CSI = "\x1b[";
function emit(s, text, cb) {
  return s.write(text, cb);
}
WriteStream.prototype.cursorTo = function cursorTo(x, y, cb) {
  if (typeof y === "function") { cb = y; y = undefined; }
  if (Number.isNaN(x)) throw codeError(TypeError, 'The "x" argument must be of type number. Received NaN', "ERR_INVALID_ARG_VALUE");
  if (Number.isNaN(y)) throw codeError(TypeError, 'The "y" argument must be of type number. Received NaN', "ERR_INVALID_ARG_VALUE");
  if (typeof x !== "number") { if (typeof cb === "function") g.process.nextTick(cb, null); return true; }
  return emit(this, typeof y !== "number" ? CSI + (x + 1) + "G" : CSI + (y + 1) + ";" + (x + 1) + "H", cb);
};
WriteStream.prototype.moveCursor = function moveCursor(dx, dy, cb) {
  var s = "";
  if (dx < 0) s += CSI + -dx + "D";
  else if (dx > 0) s += CSI + dx + "C";
  if (dy < 0) s += CSI + -dy + "A";
  else if (dy > 0) s += CSI + dy + "B";
  if (s === "") { if (typeof cb === "function") g.process.nextTick(cb, null); return true; }
  return emit(this, s, cb);
};
WriteStream.prototype.clearLine = function clearLine(dir, cb) {
  return emit(this, dir < 0 ? CSI + "1K" : dir > 0 ? CSI + "0K" : CSI + "2K", cb);
};
WriteStream.prototype.clearScreenDown = function clearScreenDown(cb) {
  return emit(this, CSI + "0J", cb);
};
WriteStream.prototype.getWindowSize = function getWindowSize() {
  return [this.columns, this.rows];
};

return { isatty: isatty, ReadStream: ReadStream, WriteStream: WriteStream };
})
