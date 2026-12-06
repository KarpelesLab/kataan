// node:fs and node:fs/promises (ROADMAP §4.5) over the host primitives in
// src/host/fs.rs. Each operation is written once over a runner (see
// "operations" below): the Sync form runs its primitive inline, while the
// callback and promise forms run it on the event loop's I/O thread pool and
// complete on the loop thread, so timers and other JavaScript run meanwhile.
// No sandbox: like Node, fs reaches the whole filesystem.
(function (lib, h) {
"use strict";
var g = globalThis;
var Buf = g.Buffer;
var stream = lib.stream;
var defer = typeof g.setImmediate === "function" ? g.setImmediate : function (f) { g.process.nextTick(f); };

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "object") return "an instance of " + ((v.constructor && v.constructor.name) || "Object");
  if (typeof v === "function") return "function " + (v.name || "<anonymous>");
  return "type " + typeof v + " (" + (typeof v === "string" ? "'" + v + "'" : String(v)) + ")";
}
function argType(name, expected, v) {
  return codeError(TypeError, 'The "' + name + '" argument must be ' + expected + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}

// --------------------------------------------------------------- arguments
function toPath(p, name) {
  if (typeof p === "string") {
    if (p.indexOf("\u0000") >= 0) {
      throw codeError(TypeError, "The argument '" + (name || "path") + "' must be a string, Uint8Array, or URL without null bytes. Received " + JSON.stringify(p), "ERR_INVALID_ARG_VALUE");
    }
    return p;
  }
  if (p instanceof Uint8Array) return Buf.from(p).toString();
  if (p && typeof p === "object" && typeof p.href === "string" && p.protocol !== undefined) {
    if (p.protocol !== "file:") throw codeError(TypeError, "The URL must be of scheme file", "ERR_INVALID_URL_SCHEME");
    // By this platform's rules (src/host/winpath.rs): on Windows
    // `file:///C:/x` is `C:\x` and `file://host/share` a UNC path.
    return h.urlToPath(p.href);
  }
  throw argType(name || "path", "of type string or an instance of Buffer or URL", p);
}
function options(o, defaults) {
  if (o === undefined || o === null || typeof o === "function") return Object.assign({}, defaults);
  if (typeof o === "string") return Object.assign({}, defaults, { encoding: o });
  if (typeof o !== "object") throw argType("options", "one of type string or an instance of Object", o);
  return Object.assign({}, defaults, o);
}
function checkEncoding(enc) {
  if (enc === undefined || enc === null || enc === "buffer") return;
  if (!Buf.isEncoding(enc)) {
    throw codeError(TypeError, "The argument 'encoding' is invalid encoding. Received '" + enc + "'", "ERR_INVALID_ARG_VALUE");
  }
}
function isUtf8(enc) {
  return enc === "utf8" || enc === "utf-8" || (typeof enc === "string" && /^utf-?8$/i.test(enc));
}
function encodeOut(buf, enc) {
  return enc && enc !== "buffer" ? buf.toString(enc) : buf;
}
function dataBytes(data, enc, name) {
  if (typeof data === "string") return isUtf8(enc) || !enc ? data : Buf.from(data, enc);
  if (ArrayBuffer.isView(data)) {
    return data instanceof Uint8Array ? data : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  }
  throw argType(name || "data", "of type string or an instance of Buffer, TypedArray, or DataView", data);
}
function modeArg(m, def) {
  if (m === undefined || m === null) return def;
  if (typeof m === "string") return parseInt(m, 8);
  return m;
}
function isFd(v) { return typeof v === "number" && v === (v | 0) && v >= 0; }
function fdArg(fd) {
  if (typeof fd !== "number" || fd !== (fd | 0) || fd < 0) throw argType("fd", "of type number", fd);
  return fd;
}

// ------------------------------------------------------------------- Stats
var S_IFMT = 0o170000, S_IFREG = 0o100000, S_IFDIR = 0o040000, S_IFLNK = 0o120000,
  S_IFIFO = 0o010000, S_IFSOCK = 0o140000, S_IFCHR = 0o020000, S_IFBLK = 0o060000;

function Stats(a) {
  this.dev = a[0]; this.mode = a[1]; this.nlink = a[2]; this.uid = a[3]; this.gid = a[4];
  this.rdev = a[5]; this.blksize = a[6]; this.ino = a[7]; this.size = a[8]; this.blocks = a[9];
  this.atimeMs = a[10]; this.mtimeMs = a[11]; this.ctimeMs = a[12]; this.birthtimeMs = a[13];
  this.atime = new Date(a[10]); this.mtime = new Date(a[11]);
  this.ctime = new Date(a[12]); this.birthtime = new Date(a[13]);
}
function kind(mode) { return mode & S_IFMT; }
Stats.prototype.isFile = function () { return kind(this.mode) === S_IFREG; };
Stats.prototype.isDirectory = function () { return kind(this.mode) === S_IFDIR; };
Stats.prototype.isSymbolicLink = function () { return kind(this.mode) === S_IFLNK; };
Stats.prototype.isFIFO = function () { return kind(this.mode) === S_IFIFO; };
Stats.prototype.isSocket = function () { return kind(this.mode) === S_IFSOCK; };
Stats.prototype.isCharacterDevice = function () { return kind(this.mode) === S_IFCHR; };
Stats.prototype.isBlockDevice = function () { return kind(this.mode) === S_IFBLK; };

var DIRENT_TYPES = [0, S_IFREG, S_IFDIR, S_IFLNK, S_IFIFO, S_IFSOCK, S_IFCHR, S_IFBLK];
var kMode = Symbol("type");
function Dirent(name, type, parent) {
  this.name = name;
  this.parentPath = parent;
  this.path = parent;
  this[kMode] = DIRENT_TYPES[type] || 0;
}
["isFile", "isDirectory", "isSymbolicLink", "isFIFO", "isSocket", "isCharacterDevice", "isBlockDevice"].forEach(function (m) {
  Dirent.prototype[m] = function () { return Stats.prototype[m].call({ mode: this[kMode] }); };
});

// BigIntStats (`{ bigint: true }`): the same fields as BigInts, the times
// also in nanoseconds (`atimeNs`, …).
function BigIntStats(a) {
  var B = BigInt;
  this.dev = B(a[0]); this.mode = B(a[1]); this.nlink = B(a[2]); this.uid = B(a[3]); this.gid = B(a[4]);
  this.rdev = B(a[5]); this.blksize = B(a[6]); this.ino = B(a[7]); this.size = B(a[8]); this.blocks = B(a[9]);
  this.atimeMs = B(a[10]) / 1000000n; this.mtimeMs = B(a[11]) / 1000000n;
  this.ctimeMs = B(a[12]) / 1000000n; this.birthtimeMs = B(a[13]) / 1000000n;
  this.atimeNs = B(a[10]); this.mtimeNs = B(a[11]); this.ctimeNs = B(a[12]); this.birthtimeNs = B(a[13]);
  this.atime = new Date(Number(this.atimeMs)); this.mtime = new Date(Number(this.mtimeMs));
  this.ctime = new Date(Number(this.ctimeMs)); this.birthtime = new Date(Number(this.birthtimeMs));
}
["isFile", "isDirectory", "isSymbolicLink", "isFIFO", "isSocket", "isCharacterDevice", "isBlockDevice"].forEach(function (m) {
  BigIntStats.prototype[m] = function () { return Stats.prototype[m].call({ mode: Number(this.mode) }); };
});
function makeStats(a, bigint) { return bigint ? new BigIntStats(a) : new Stats(a); }

// ---------------------------------------------------------------- operations
//
// Each operation is written once over a *runner*: `run(prim, args, post)`
// performs host primitive `prim` and maps its result through `post`. The
// synchronous runner returns the result (or throws); an asynchronous runner
// runs the primitive on the event loop's I/O pool and reports to a
// completion `done(err, value)`. `run.local(f)` is for work spanning several
// primitives: run here, delivered asynchronously on a later turn.
function joinPath(dir, name) { return dir.charAt(dir.length - 1) === "/" ? dir + name : dir + "/" + name; }

var fs = {};
fs.constants = {
  F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1,
  COPYFILE_EXCL: 1, COPYFILE_FICLONE: 2, COPYFILE_FICLONE_FORCE: 4,
  S_IFMT: S_IFMT, S_IFREG: S_IFREG, S_IFDIR: S_IFDIR, S_IFCHR: S_IFCHR, S_IFBLK: S_IFBLK,
  S_IFIFO: S_IFIFO, S_IFLNK: S_IFLNK, S_IFSOCK: S_IFSOCK,
  UV_DIRENT_UNKNOWN: 0, UV_DIRENT_FILE: 1, UV_DIRENT_DIR: 2, UV_DIRENT_LINK: 3
};
Object.keys(h.oflags).forEach(function (k) { fs.constants[k] = h.oflags[k]; });
fs.F_OK = 0; fs.R_OK = 4; fs.W_OK = 2; fs.X_OK = 1;

function SYNC(name, args, post) {
  var r = h[name].apply(h, args);
  return post ? post(r) : r;
}
SYNC.local = function (f) { return f(); };
SYNC.sync = true;

function asyncRunner(done) {
  var run = function (name, args, post) {
    h.async[name].apply(h, args.concat([function (err, r) {
      if (err) { done(err); return; }
      var v = r;
      if (post) {
        try { v = post(r); } catch (e) { done(e); return; }
      }
      done(null, v);
    }]));
  };
  run.local = function (f) {
    var v, err = null;
    try { v = f(); } catch (e) { err = e; }
    defer(function () { if (err) done(err); else done(null, v); });
  };
  return run;
}

function readFd(fd) {
  var parts = [], total = 0;
  for (;;) {
    var chunk = h.read(fd, 65536, null);
    if (chunk.length === 0) break;
    parts.push(chunk);
    total += chunk.length;
  }
  return Buf.concat(parts, total);
}
// The whole rest of `fd`, read chunk by chunk on the I/O pool.
function readFdAsync(fd, done) {
  var parts = [], total = 0;
  var next = function () {
    h.async.read(fd, 65536, null, function (err, chunk) {
      if (err) { done(err); return; }
      if (chunk.length === 0) { done(null, Buf.concat(parts, total)); return; }
      parts.push(chunk);
      total += chunk.length;
      next();
    });
  };
  next();
}

var ops = {};
ops.readFile = function (run, path, opts) {
  var o = options(opts, { encoding: null, flag: "r" });
  checkEncoding(o.encoding);
  if (isFd(path)) {
    if (run.sync) return encodeOut(readFd(path), o.encoding);
    readFdAsync(path, function (err, b) { run.done(err, err ? undefined : encodeOut(b, o.encoding)); });
    return;
  }
  var p = toPath(path);
  if (isUtf8(o.encoding)) return run("readFile", [p, true]);
  return run("readFile", [p, false], function (b) { return encodeOut(b, o.encoding); });
};
function writeOp(flag) {
  return function (run, path, data, opts) {
    var o = options(opts, { encoding: "utf8", mode: 0o666, flag: flag });
    var bytes = dataBytes(data, o.encoding);
    if (isFd(path)) return run("write", [path, bytes, null], function () { return undefined; });
    return run("writeFile", [toPath(path), bytes, o.flag, modeArg(o.mode, 0o666)]);
  };
}
ops.writeFile = writeOp("w");
ops.appendFile = writeOp("a");
function statOp(follow) {
  return function (run, path, opts) {
    var o = options(opts, { throwIfNoEntry: true, bigint: false });
    return run("stat", [toPath(path), follow, o.throwIfNoEntry === false, !!o.bigint], function (a) {
      return a === undefined ? undefined : makeStats(a, o.bigint);
    });
  };
}
ops.stat = statOp(true);
ops.lstat = statOp(false);
ops.fstat = function (run, fd, opts) {
  var o = options(opts, { bigint: false });
  return run("fstat", [fdArg(fd), !!o.bigint], function (a) { return makeStats(a, o.bigint); });
};
function readdirWalk(p, o) {
  var out = [];
  var walk = function (dir, prefix) {
    var ents = h.readdir(dir, true);
    for (var i = 0; i < ents.length; i++) {
      var name = ents[i][0], type = ents[i][1];
      if (o.withFileTypes) out.push(new Dirent(name, type, dir));
      else out.push(prefix + name);
      if (o.recursive && type === 2) walk(joinPath(dir, name), prefix + name + "/");
    }
  };
  walk(p, "");
  return out;
}
ops.readdir = function (run, path, opts) {
  var o = options(opts, { encoding: "utf8", withFileTypes: false, recursive: false });
  var p = toPath(path);
  var enc = function (names) {
    return !o.withFileTypes && o.encoding === "buffer" ? names.map(function (n) { return Buf.from(n); }) : names;
  };
  if (o.recursive) return run.local(function () { return enc(readdirWalk(p, o)); });
  if (o.withFileTypes) {
    return run("readdir", [p, true], function (ents) {
      return ents.map(function (e) { return new Dirent(e[0], e[1], p); });
    });
  }
  return run("readdir", [p, false], enc);
};
ops.mkdir = function (run, path, opts) {
  var o = typeof opts === "number" || typeof opts === "string" ? { mode: opts } : options(opts, {});
  return run("mkdir", [toPath(path), !!o.recursive, modeArg(o.mode, 0o777)]);
};
ops.rmdir = function (run, path, opts) {
  var o = options(opts, {});
  return run("rmdir", [toPath(path), !!o.recursive]);
};
ops.rm = function (run, path, opts) {
  var o = options(opts, {});
  return run("rm", [toPath(path), !!o.recursive, !!o.force]);
};
ops.unlink = function (run, path) { return run("unlink", [toPath(path)]); };
ops.rename = function (run, a, b) { return run("rename", [toPath(a, "oldPath"), toPath(b, "newPath")]); };
ops.copyFile = function (run, a, b, mode) {
  return run("copyFile", [toPath(a, "src"), toPath(b, "dest"), typeof mode === "number" ? mode | 0 : 0]);
};
function cpSync(src, dest, opts) {
  var o = options(opts, { recursive: false, force: true, errorOnExist: false });
  var s = toPath(src, "src"), d = toPath(dest, "dest");
  var st = new Stats(h.stat(s, false, false));
  if (st.isDirectory()) {
    if (!o.recursive) {
      var e = new Error("Recursive option is required to copy a directory: " + s);
      e.code = "ERR_FS_EISDIR";
      throw e;
    }
    h.mkdir(d, true, 0o777);
    h.readdir(s, false).forEach(function (n) { cpSync(joinPath(s, n), joinPath(d, n), o); });
  } else if (st.isSymbolicLink()) {
    h.symlink(h.readlink(s), d);
  } else {
    if (!o.force && h.exists(d)) {
      if (o.errorOnExist) {
        var x = new Error("Target already exists: cp returned EEXIST (" + d + " already exists)");
        x.code = "ERR_FS_CP_EEXIST";
        throw x;
      }
      return;
    }
    h.copyFile(s, d, 0);
  }
}
ops.cp = function (run, src, dest, opts) {
  return run.local(function () { cpSync(src, dest, opts); });
};
ops.realpath = function (run, path, opts) {
  var o = options(opts, { encoding: "utf8" });
  return run("realpath", [toPath(path)], function (r) { return o.encoding === "buffer" ? Buf.from(r) : r; });
};
ops.access = function (run, path, mode) { return run("access", [toPath(path), mode === undefined ? 0 : mode]); };
ops.readlink = function (run, path, opts) {
  var o = options(opts, { encoding: "utf8" });
  return run("readlink", [toPath(path)], function (r) { return o.encoding === "buffer" ? Buf.from(r) : r; });
};
ops.symlink = function (run, target, path) { return run("symlink", [toPath(target, "target"), toPath(path)]); };
ops.link = function (run, a, b) { return run("link", [toPath(a, "existingPath"), toPath(b, "newPath")]); };
ops.chmod = function (run, path, mode) { return run("chmod", [toPath(path), modeArg(mode, 0o644)]); };
ops.truncate = function (run, path, len) {
  if (typeof path === "number") return run("ftruncate", [path, len || 0]);
  return run("truncate", [toPath(path), len || 0]);
};
function toSecs(t) {
  if (t instanceof Date) return t.getTime() / 1000;
  if (typeof t === "string") return Number(t);
  return t;
}
ops.utimes = function (run, path, atime, mtime) { return run("utimes", [toPath(path), toSecs(atime), toSecs(mtime)]); };
ops.mkdtemp = function (run, prefix) {
  if (typeof prefix !== "string") throw argType("prefix", "of type string", prefix);
  return run("mkdtemp", [prefix]);
};
ops.open = function (run, path, flags, mode) {
  if (typeof flags === "function") flags = undefined;
  return run("open", [toPath(path), flags === undefined || flags === null ? "r" : flags, modeArg(mode, 0o666)]);
};
ops.close = function (run, fd) { return run("close", [fdArg(fd)]); };
ops.fsync = function (run, fd) { return run("fsync", [fdArg(fd)]); };
ops.fdatasync = ops.fsync;
ops.ftruncate = function (run, fd, len) { return run("ftruncate", [fdArg(fd), len || 0]); };
// read(fd, buffer, offset, length, position) → bytes read, copied into buffer.
function readArgs(fd, buffer, offset, length, position) {
  fdArg(fd);
  if (offset !== null && typeof offset === "object") {
    position = offset.position; length = offset.length; offset = offset.offset;
  }
  offset = offset || 0;
  if (length === undefined) length = buffer.byteLength - offset;
  if (typeof position === "bigint") position = Number(position);
  return { offset: offset, length: length, position: typeof position === "number" ? position : null };
}
ops.read = function (run, fd, buffer, offset, length, position) {
  var a = readArgs(fd, buffer, offset, length, position);
  return run("read", [fd, a.length, a.position], function (chunk) {
    new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength).set(chunk, a.offset);
    return chunk.length;
  });
};
ops.write = function (run, fd, data, a, b, c) {
  fdArg(fd);
  if (typeof data === "string") {
    // write(fd, string[, position[, encoding]])
    var bytes = b && !isUtf8(b) ? Buf.from(data, b) : data;
    return run("write", [fd, bytes, typeof a === "number" ? a : null]);
  }
  var view = dataBytes(data, null, "buffer");
  var offset = a || 0;
  var length = b === undefined || b === null ? view.byteLength - offset : b;
  return run("write", [fd, view.subarray(offset, offset + length), typeof c === "number" ? c : null]);
};

// The three forms of each operation.
var promises = {};
var NOT_PROMISED = ["fstat", "close", "fsync", "fdatasync", "ftruncate", "open", "read", "write"];
var slice = Array.prototype.slice;
function named(f, name) { Object.defineProperty(f, "name", { value: name }); return f; }
function runAsync(op, args, done) {
  var run = asyncRunner(done);
  run.done = done;
  op.apply(null, [run].concat(args));
}
Object.keys(ops).forEach(function (n) {
  var op = ops[n];
  fs[n + "Sync"] = named(function () { return op.apply(null, [SYNC].concat(slice.call(arguments))); }, n + "Sync");
  fs[n] = named(function () {
    var args = slice.call(arguments);
    var cb = args.pop();
    if (typeof cb !== "function") throw argType("cb", "of type function", cb);
    runAsync(op, args, cb);
  }, n);
  if (NOT_PROMISED.indexOf(n) < 0) {
    promises[n] = named(function () {
      var args = slice.call(arguments);
      return new Promise(function (resolve, reject) {
        runAsync(op, args, function (err, v) { if (err) reject(err); else resolve(v); });
      });
    }, n);
  }
});
fs.cpSync = named(cpSync, "cpSync");
fs.realpathSync.native = fs.realpathSync;
fs.realpath.native = fs.realpath;
fs.existsSync = function existsSync(path) {
  try { return h.exists(toPath(path)); } catch (e) { return false; }
};
fs.exists = function exists(path, cb) {
  var p;
  try { p = toPath(path); } catch (e) { defer(function () { cb(false); }); return; }
  h.async.exists(p, function (err, r) { cb(!err && r); });
};
// read / write report (err, bytes, buffer).
fs.read = function read(fd, buffer, offset, length, position, cb) {
  var args = slice.call(arguments);
  cb = args.pop();
  if (typeof cb !== "function") throw argType("cb", "of type function", cb);
  if (args.length === 1) { buffer = Buf.alloc(16384); args.push(buffer); }
  if (args.length === 2 && buffer && !ArrayBuffer.isView(buffer)) {
    var o = buffer;
    buffer = o.buffer || Buf.alloc(16384);
    args = [fd, buffer, o.offset, o.length, o.position];
  }
  runAsync(ops.read, args, function (err, n) { if (err) cb(err); else cb(null, n, buffer); });
};
fs.write = function write(fd, data) {
  var args = slice.call(arguments);
  var cb = args.pop();
  if (typeof cb !== "function") throw argType("cb", "of type function", cb);
  runAsync(ops.write, args, function (err, n) { if (err) cb(err); else cb(null, n, data); });
};

// ------------------------------------------------------------------- Dir
function Dir(path, entries) {
  this.path = path;
  this._entries = entries;
  this._closed = false;
}
function dirClosed() { return codeError(Error, "Directory handle was closed", "ERR_DIR_CLOSED"); }
Dir.prototype.readSync = function () {
  if (this._closed) throw dirClosed();
  return this._entries.length ? this._entries.shift() : null;
};
Dir.prototype.read = function (cb) {
  var self = this;
  if (typeof cb === "function") {
    var r, err = null;
    try { r = self.readSync(); } catch (e) { err = e; }
    defer(function () { if (err) cb(err); else cb(null, r); });
    return;
  }
  return new Promise(function (resolve) { resolve(self.readSync()); });
};
Dir.prototype.closeSync = function () {
  if (this._closed) throw dirClosed();
  this._closed = true;
  this._entries = [];
};
Dir.prototype.close = function (cb) {
  var self = this;
  if (typeof cb === "function") {
    var err = null;
    try { self.closeSync(); } catch (e) { err = e; }
    defer(function () { cb(err); });
    return;
  }
  return new Promise(function (resolve) { self.closeSync(); resolve(); });
};
Dir.prototype.entries = function () { return this[Symbol.asyncIterator](); };
Dir.prototype[Symbol.asyncIterator] = function () {
  var self = this;
  return {
    next: function () {
      return new Promise(function (resolve) {
        var e = self.readSync();
        if (e === null) { self._closed = true; resolve({ value: undefined, done: true }); }
        else resolve({ value: e, done: false });
      });
    },
    return: function () {
      if (!self._closed) self.closeSync();
      return Promise.resolve({ value: undefined, done: true });
    },
    [Symbol.asyncIterator]: function () { return this; }
  };
};
if (Symbol.asyncDispose) Dir.prototype[Symbol.asyncDispose] = function () { return this._closed ? Promise.resolve() : this.close(); };
if (Symbol.dispose) Dir.prototype[Symbol.dispose] = function () { if (!this._closed) this.closeSync(); };
function dirEntries(p, ents) { return ents.map(function (e) { return new Dirent(e[0], e[1], p); }); }
fs.opendirSync = function opendirSync(path) {
  var p = toPath(path);
  return new Dir(p, dirEntries(p, h.readdir(p, true)));
};
fs.opendir = function opendir(path, opts, cb) {
  if (typeof opts === "function") cb = opts;
  if (typeof cb !== "function") throw argType("cb", "of type function", cb);
  var p = toPath(path);
  h.async.readdir(p, true, function (err, ents) { if (err) cb(err); else cb(null, new Dir(p, dirEntries(p, ents))); });
};
promises.opendir = function opendir(path) {
  return new Promise(function (resolve, reject) {
    var p = toPath(path);
    h.async.readdir(p, true, function (err, ents) { if (err) reject(err); else resolve(new Dir(p, dirEntries(p, ents))); });
  });
};
fs.Dir = Dir;

// --------------------------------------------------------------- watchers
var EE = lib.events;
// fs.watch: an FSWatcher polling the path on a host thread.
function FSWatcher() { EE.call(this); this._id = null; }
Object.setPrototypeOf(FSWatcher.prototype, EE.prototype);
Object.setPrototypeOf(FSWatcher, EE);
FSWatcher.prototype.close = function () {
  if (this._id === null) return;
  h.closeSource(this._id);
  this._id = null;
  var self = this;
  g.process.nextTick(function () { self.emit("close"); });
};
FSWatcher.prototype.ref = function () { if (this._id !== null) h.refSource(this._id, true); return this; };
FSWatcher.prototype.unref = function () { if (this._id !== null) h.refSource(this._id, false); return this; };
fs.watch = function watch(filename, opts, listener) {
  if (typeof opts === "function") { listener = opts; opts = undefined; }
  var o = options(opts, { persistent: true, recursive: false, encoding: "utf8" });
  var p = toPath(filename, "filename");
  var w = new FSWatcher();
  if (typeof listener === "function") w.on("change", listener);
  w._id = h.watch(p, !!o.recursive, 50, function (type, name) {
    w.emit("change", type, o.encoding === "buffer" ? Buf.from(name) : name);
  });
  if (o.persistent === false) h.refSource(w._id, false);
  if (o.signal) {
    if (o.signal.aborted) w.close();
    else o.signal.addEventListener("abort", function () { w.close(); });
  }
  return w;
};
// fs.watchFile: one StatWatcher per path, shared by its listeners.
var statWatchers = new Map();
function StatWatcher() { EE.call(this); this._id = null; }
Object.setPrototypeOf(StatWatcher.prototype, EE.prototype);
Object.setPrototypeOf(StatWatcher, EE);
StatWatcher.prototype.ref = FSWatcher.prototype.ref;
StatWatcher.prototype.unref = FSWatcher.prototype.unref;
StatWatcher.prototype.stop = function () {
  if (this._id === null) return;
  h.closeSource(this._id);
  this._id = null;
  var self = this;
  g.process.nextTick(function () { self.emit("stop"); });
};
var ZERO_STAT = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
fs.watchFile = function watchFile(filename, opts, listener) {
  if (typeof opts === "function") { listener = opts; opts = undefined; }
  if (typeof listener !== "function") throw argType("listener", "of type function", listener);
  var o = options(opts, { persistent: true, interval: 5007, bigint: false });
  var p = toPath(filename, "filename");
  var w = statWatchers.get(p);
  if (!w) {
    w = new StatWatcher();
    statWatchers.set(p, w);
    w._id = h.watchFile(p, o.interval, !!o.bigint, function (cur, prev) {
      w.emit("change", makeStats(cur || ZERO_STAT, o.bigint), makeStats(prev || ZERO_STAT, o.bigint));
    });
    if (o.persistent === false) h.refSource(w._id, false);
  }
  w.on("change", listener);
  return w;
};
fs.unwatchFile = function unwatchFile(filename, listener) {
  var p = toPath(filename, "filename");
  var w = statWatchers.get(p);
  if (!w) return;
  if (typeof listener === "function") w.removeListener("change", listener);
  else w.removeAllListeners("change");
  if (w.listenerCount("change") === 0) {
    w.stop();
    statWatchers.delete(p);
  }
};
fs.Stats = Stats;
fs.BigIntStats = BigIntStats;
fs.Dirent = Dirent;

// fs/promises FileHandle: each method runs its operation on the I/O pool.
function FileHandle(fd) { EE.call(this); this.fd = fd; }
Object.setPrototypeOf(FileHandle.prototype, EE.prototype);
function fhOp(op, mapArgs, mapResult) {
  return function () {
    var self = this, args = slice.call(arguments);
    return new Promise(function (resolve, reject) {
      runAsync(op, mapArgs ? mapArgs(self, args) : [self.fd].concat(args), function (err, v) {
        if (err) reject(err); else resolve(mapResult ? mapResult(v, args) : v);
      });
    });
  };
}
FileHandle.prototype.readFile = fhOp(ops.readFile);
FileHandle.prototype.writeFile = fhOp(ops.writeFile);
FileHandle.prototype.appendFile = FileHandle.prototype.writeFile;
FileHandle.prototype.read = function (buffer, offset, length, position) {
  if (buffer !== null && typeof buffer === "object" && !ArrayBuffer.isView(buffer)) {
    var o = buffer;
    buffer = o.buffer; offset = o.offset; length = o.length; position = o.position;
  }
  if (buffer === undefined) buffer = Buf.alloc(16384);
  var fd = this.fd;
  return new Promise(function (resolve, reject) {
    runAsync(ops.read, [fd, buffer, offset, length, position], function (err, n) {
      if (err) reject(err); else resolve({ bytesRead: n, buffer: buffer });
    });
  });
};
FileHandle.prototype.write = fhOp(ops.write, null, function (n, args) { return { bytesWritten: n, buffer: args[0] }; });
FileHandle.prototype.stat = fhOp(ops.fstat);
FileHandle.prototype.truncate = fhOp(ops.ftruncate);
FileHandle.prototype.sync = fhOp(ops.fsync);
FileHandle.prototype.datasync = FileHandle.prototype.sync;
FileHandle.prototype.close = function () {
  var self = this;
  if (self.fd === -1) return Promise.resolve();
  var fd = self.fd;
  self.fd = -1;
  return new Promise(function (resolve, reject) {
    runAsync(ops.close, [fd], function (err) {
      if (err) { reject(err); return; }
      self.emit("close");
      resolve();
    });
  });
};
if (Symbol.asyncDispose) FileHandle.prototype[Symbol.asyncDispose] = FileHandle.prototype.close;
promises.open = function open(path, flags, mode) {
  return new Promise(function (resolve, reject) {
    runAsync(ops.open, [path, flags, mode], function (err, fd) { if (err) reject(err); else resolve(new FileHandle(fd)); });
  });
};
promises.constants = fs.constants;
fs.promises = promises;

// ----------------------------------------------------------------- streams
// File streams open, read and write on the I/O pool.
function ReadStream(path, opts) {
  if (!(this instanceof ReadStream)) return new ReadStream(path, opts);
  var o = options(opts, { flags: "r", highWaterMark: 65536, autoClose: true });
  stream.Readable.call(this, { highWaterMark: o.highWaterMark, encoding: o.encoding, emitClose: o.emitClose });
  this.path = o.fd === undefined || o.fd === null ? toPath(path) : undefined;
  this.fd = o.fd === undefined ? null : typeof o.fd === "object" ? o.fd.fd : o.fd;
  this.flags = o.flags;
  this.mode = modeArg(o.mode, 0o666);
  this.start = o.start;
  this.end = o.end === undefined ? Infinity : o.end;
  this.pos = o.start;
  this.bytesRead = 0;
  this.autoClose = o.autoClose !== false;
  this.pending = true;
  var self = this;
  if (this.fd === null) {
    h.async.open(this.path, this.flags, this.mode, function (err, fd) {
      if (err) { self.destroy(err); return; }
      if (self.destroyed) { h.close(fd); return; }
      self.fd = fd;
      self.pending = false;
      self.emit("open", fd);
      self.emit("ready");
      if (self._wantRead) { self._wantRead = false; self._read(self.readableHighWaterMark); }
    });
  } else {
    this.pending = false;
  }
}
Object.setPrototypeOf(ReadStream.prototype, stream.Readable.prototype);
Object.setPrototypeOf(ReadStream, stream.Readable);
ReadStream.prototype._read = function (n) {
  if (this.fd === null) { this._wantRead = true; return; }
  var want = n;
  if (this.end !== Infinity) {
    var at = this.pos === undefined ? this.bytesRead : this.pos;
    want = Math.min(n, this.end - at + 1);
  }
  if (want <= 0) { this.push(null); return; }
  var self = this;
  var pos = this.pos === undefined ? null : this.pos;
  if (this.pos !== undefined) this.pos += want;
  h.async.read(this.fd, want, pos, function (err, chunk) {
    if (err) { self.destroy(err); return; }
    if (self.destroyed) return;
    if (self.pos !== undefined) self.pos -= want - chunk.length;
    self.bytesRead += chunk.length;
    if (chunk.length === 0) self.push(null);
    else self.push(chunk);
  });
};
ReadStream.prototype._destroy = function (err, cb) {
  if (this.fd !== null && this.autoClose) {
    try { h.close(this.fd); } catch (e) { err = err || e; }
    this.fd = null;
  }
  cb(err);
};
ReadStream.prototype.close = function (cb) {
  if (typeof cb === "function") this.once("close", cb);
  this.destroy();
};

function WriteStream(path, opts) {
  if (!(this instanceof WriteStream)) return new WriteStream(path, opts);
  var o = options(opts, { flags: "w", encoding: "utf8", mode: 0o666, autoClose: true });
  stream.Writable.call(this, { highWaterMark: o.highWaterMark, defaultEncoding: o.encoding, emitClose: o.emitClose });
  this.path = o.fd === undefined || o.fd === null ? toPath(path) : undefined;
  this.flags = o.flags;
  this.mode = modeArg(o.mode, 0o666);
  this.fd = o.fd === undefined ? null : typeof o.fd === "object" ? o.fd.fd : o.fd;
  this.pos = o.start;
  this.bytesWritten = 0;
  this.autoClose = o.autoClose !== false;
  this.pending = this.fd === null;
  this._onOpen = [];
  if (this.fd === null) {
    var self = this;
    h.async.open(this.path, this.flags, this.mode, function (err, fd) {
      if (err) { self.destroy(err); return; }
      if (self.destroyed) { h.close(fd); return; }
      self.fd = fd;
      self.pending = false;
      self.emit("open", fd);
      self.emit("ready");
      var waiting = self._onOpen;
      self._onOpen = [];
      waiting.forEach(function (f) { f(); });
    });
  }
}
Object.setPrototypeOf(WriteStream.prototype, stream.Writable.prototype);
Object.setPrototypeOf(WriteStream, stream.Writable);
WriteStream.prototype._write = function (chunk, enc, cb) {
  var self = this;
  if (this.fd === null) {
    this._onOpen.push(function () { self._write(chunk, enc, cb); });
    return;
  }
  var pos = this.pos === undefined ? null : this.pos;
  if (this.pos !== undefined) this.pos += chunk.length;
  h.async.write(this.fd, chunk, pos, function (err, n) {
    if (err) { cb(err); return; }
    self.bytesWritten += n;
    cb();
  });
};
WriteStream.prototype._final = function (cb) {
  if (this.fd === null && !this.destroyed) { this._onOpen.push(cb); return; }
  cb();
};
WriteStream.prototype._destroy = ReadStream.prototype._destroy;
WriteStream.prototype.close = function (cb) {
  if (typeof cb === "function") this.once("close", cb);
  if (!this.writableEnded) this.end(); else this.destroy();
};
WriteStream.prototype.destroySoon = WriteStream.prototype.end;

fs.ReadStream = ReadStream;
fs.WriteStream = WriteStream;
fs.createReadStream = function createReadStream(path, opts) { return new ReadStream(path, opts); };
fs.createWriteStream = function createWriteStream(path, opts) { return new WriteStream(path, opts); };

lib.fs = fs;
lib["fs/promises"] = promises;
})
