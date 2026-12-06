// node:fs and node:fs/promises (ROADMAP §4.5) over the synchronous host
// primitives in src/host/fs.rs. The callback and promise forms run the same
// synchronous work on a later turn of the event loop (`setImmediate`), so
// their results arrive asynchronously as in Node, though the I/O itself
// blocks. No sandbox: like Node, fs reaches the whole filesystem.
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
    if (p.hostname && p.hostname !== "localhost") {
      throw codeError(TypeError, 'File URL host must be "localhost" or empty on ' + g.process.platform, "ERR_INVALID_FILE_URL_HOST");
    }
    if (/%2f/i.test(p.pathname)) throw codeError(TypeError, "File URL path must not include encoded / characters", "ERR_INVALID_FILE_URL_PATH");
    return decodeURIComponent(p.pathname);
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

// -------------------------------------------------------------- sync forms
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

fs.readFileSync = function readFileSync(path, opts) {
  var o = options(opts, { encoding: null, flag: "r" });
  checkEncoding(o.encoding);
  if (isFd(path)) return encodeOut(readFd(path), o.encoding);
  var p = toPath(path);
  if (isUtf8(o.encoding)) return h.readFile(p, true);
  return encodeOut(h.readFile(p, false), o.encoding);
};
fs.writeFileSync = function writeFileSync(path, data, opts) {
  var o = options(opts, { encoding: "utf8", mode: 0o666, flag: "w" });
  var bytes = dataBytes(data, o.encoding);
  if (isFd(path)) { h.write(path, bytes, null); return; }
  h.writeFile(toPath(path), bytes, o.flag, modeArg(o.mode, 0o666));
};
fs.appendFileSync = function appendFileSync(path, data, opts) {
  var o = options(opts, { encoding: "utf8", mode: 0o666, flag: "a" });
  var bytes = dataBytes(data, o.encoding);
  if (isFd(path)) { h.write(path, bytes, null); return; }
  h.writeFile(toPath(path), bytes, o.flag, modeArg(o.mode, 0o666));
};
fs.statSync = function statSync(path, opts) {
  var o = options(opts, { throwIfNoEntry: true });
  var a = h.stat(toPath(path), true, o.throwIfNoEntry === false);
  return a === undefined ? undefined : new Stats(a);
};
fs.lstatSync = function lstatSync(path, opts) {
  var o = options(opts, { throwIfNoEntry: true });
  var a = h.stat(toPath(path), false, o.throwIfNoEntry === false);
  return a === undefined ? undefined : new Stats(a);
};
fs.fstatSync = function fstatSync(fd) { return new Stats(h.fstat(fdArg(fd))); };
fs.readdirSync = function readdirSync(path, opts) {
  var o = options(opts, { encoding: "utf8", withFileTypes: false, recursive: false });
  var p = toPath(path);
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
  if (o.recursive || o.withFileTypes) walk(p, "");
  else out = h.readdir(p, false);
  if (!o.withFileTypes && o.encoding === "buffer") return out.map(function (n) { return Buf.from(n); });
  return out;
};
fs.mkdirSync = function mkdirSync(path, opts) {
  var o = typeof opts === "number" || typeof opts === "string" ? { mode: opts } : options(opts, {});
  return h.mkdir(toPath(path), !!o.recursive, modeArg(o.mode, 0o777));
};
fs.rmdirSync = function rmdirSync(path, opts) {
  var o = options(opts, {});
  h.rmdir(toPath(path), !!o.recursive);
};
fs.rmSync = function rmSync(path, opts) {
  var o = options(opts, {});
  h.rm(toPath(path), !!o.recursive, !!o.force);
};
fs.unlinkSync = function unlinkSync(path) { h.unlink(toPath(path)); };
fs.renameSync = function renameSync(a, b) { h.rename(toPath(a, "oldPath"), toPath(b, "newPath")); };
fs.copyFileSync = function copyFileSync(a, b, mode) { h.copyFile(toPath(a, "src"), toPath(b, "dest"), mode | 0); };
fs.cpSync = function cpSync(src, dest, opts) {
  var o = options(opts, { recursive: false, force: true, errorOnExist: false });
  var s = toPath(src, "src"), d = toPath(dest, "dest");
  var st = fs.lstatSync(s);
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
};
fs.realpathSync = function realpathSync(path, opts) {
  var o = options(opts, { encoding: "utf8" });
  var r = h.realpath(toPath(path));
  return o.encoding === "buffer" ? Buf.from(r) : r;
};
fs.realpathSync.native = fs.realpathSync;
fs.accessSync = function accessSync(path, mode) { h.access(toPath(path), mode === undefined ? 0 : mode); };
fs.existsSync = function existsSync(path) {
  try { return h.exists(toPath(path)); } catch (e) { return false; }
};
fs.readlinkSync = function readlinkSync(path, opts) {
  var o = options(opts, { encoding: "utf8" });
  var r = h.readlink(toPath(path));
  return o.encoding === "buffer" ? Buf.from(r) : r;
};
fs.symlinkSync = function symlinkSync(target, path) { h.symlink(toPath(target, "target"), toPath(path)); };
fs.linkSync = function linkSync(a, b) { h.link(toPath(a, "existingPath"), toPath(b, "newPath")); };
fs.chmodSync = function chmodSync(path, mode) { h.chmod(toPath(path), modeArg(mode, 0o644)); };
fs.truncateSync = function truncateSync(path, len) {
  if (typeof path === "number") { h.ftruncate(path, len || 0); return; }
  h.truncate(toPath(path), len || 0);
};
function toSecs(t) {
  if (t instanceof Date) return t.getTime() / 1000;
  if (typeof t === "string") return Number(t);
  return t;
}
fs.utimesSync = function utimesSync(path, atime, mtime) { h.utimes(toPath(path), toSecs(atime), toSecs(mtime)); };
fs.mkdtempSync = function mkdtempSync(prefix) {
  if (typeof prefix !== "string") throw argType("prefix", "of type string", prefix);
  return h.mkdtemp(prefix);
};
fs.openSync = function openSync(path, flags, mode) {
  return h.open(toPath(path), flags === undefined ? "r" : flags, modeArg(mode, 0o666));
};
fs.closeSync = function closeSync(fd) { h.close(fdArg(fd)); };
fs.fsyncSync = function fsyncSync(fd) { h.fsync(fdArg(fd)); };
fs.fdatasyncSync = fs.fsyncSync;
fs.ftruncateSync = function ftruncateSync(fd, len) { h.ftruncate(fdArg(fd), len || 0); };
fs.readSync = function readSync(fd, buffer, offset, length, position) {
  fdArg(fd);
  if (offset !== null && typeof offset === "object") {
    position = offset.position; length = offset.length; offset = offset.offset;
  }
  offset = offset || 0;
  if (length === undefined) length = buffer.byteLength - offset;
  if (typeof position === "bigint") position = Number(position);
  var chunk = h.read(fd, length, typeof position === "number" ? position : null);
  new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength).set(chunk, offset);
  return chunk.length;
};
fs.writeSync = function writeSync(fd, data, a, b, c) {
  fdArg(fd);
  if (typeof data === "string") {
    // writeSync(fd, string[, position[, encoding]])
    var bytes = b && !isUtf8(b) ? Buf.from(data, b) : data;
    return h.write(fd, bytes, typeof a === "number" ? a : null);
  }
  var view = dataBytes(data, null, "buffer");
  var offset = a || 0;
  var length = b === undefined ? view.byteLength - offset : b;
  return h.write(fd, view.subarray(offset, offset + length), typeof c === "number" ? c : null);
};
function unsupported(name) {
  return function () {
    throw codeError(Error, "fs." + name + "() is not supported by this runtime", "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM");
  };
}
fs.watch = unsupported("watch");
fs.watchFile = unsupported("watchFile");
fs.unwatchFile = function () {};
fs.Stats = Stats;
fs.Dirent = Dirent;

// ---------------------------------------------------------- callback forms
var SYNC_NAMES = ["readFile", "writeFile", "appendFile", "stat", "lstat", "fstat", "readdir", "mkdir", "rmdir", "rm",
  "unlink", "rename", "copyFile", "cp", "realpath", "access", "readlink", "symlink", "link", "chmod", "truncate",
  "utimes", "mkdtemp", "open", "close", "fsync", "fdatasync", "ftruncate"];

function callbackForm(name) {
  var sync = fs[name + "Sync"];
  var f = function () {
    var args = Array.prototype.slice.call(arguments);
    var cb = args.pop();
    if (typeof cb !== "function") throw argType("cb", "of type function", cb);
    var result, error = null;
    try { result = sync.apply(fs, args); } catch (e) { error = e; }
    defer(function () {
      if (error) cb(error); else cb(null, result);
    });
  };
  Object.defineProperty(f, "name", { value: name });
  return f;
}
SYNC_NAMES.forEach(function (n) { fs[n] = callbackForm(n); });
fs.realpath.native = fs.realpath;
fs.exists = function exists(path, cb) {
  var r = fs.existsSync(path);
  defer(function () { cb(r); });
};
fs.read = function read(fd, buffer, offset, length, position, cb) {
  var args = Array.prototype.slice.call(arguments);
  cb = args.pop();
  var n, error = null;
  try { n = fs.readSync.apply(fs, args); } catch (e) { error = e; }
  defer(function () { if (error) cb(error); else cb(null, n, args[1]); });
};
fs.write = function write(fd, data) {
  var args = Array.prototype.slice.call(arguments);
  var cb = args.pop();
  var n, error = null;
  try { n = fs.writeSync.apply(fs, args); } catch (e) { error = e; }
  defer(function () { if (error) cb(error); else cb(null, n, data); });
};

// ------------------------------------------------------------ promise forms
function promiseForm(name) {
  var sync = fs[name + "Sync"];
  var f = function () {
    var args = arguments;
    return new Promise(function (resolve, reject) {
      defer(function () {
        try { resolve(sync.apply(fs, args)); } catch (e) { reject(e); }
      });
    });
  };
  Object.defineProperty(f, "name", { value: name });
  return f;
}
var promises = {};
SYNC_NAMES.forEach(function (n) {
  if (["fstat", "close", "fsync", "fdatasync", "ftruncate", "open"].indexOf(n) < 0) promises[n] = promiseForm(n);
});
promises.constants = fs.constants;

// fs/promises FileHandle.
function FileHandle(fd) { this.fd = fd; }
function fhMethod(fn) {
  return function () {
    var self = this, args = Array.prototype.slice.call(arguments);
    return new Promise(function (resolve, reject) {
      defer(function () {
        try { resolve(fn.apply(self, args)); } catch (e) { reject(e); }
      });
    });
  };
}
FileHandle.prototype.readFile = fhMethod(function (opts) { return fs.readFileSync(this.fd, opts); });
FileHandle.prototype.writeFile = fhMethod(function (data, opts) { fs.writeFileSync(this.fd, data, opts); });
FileHandle.prototype.appendFile = FileHandle.prototype.writeFile;
FileHandle.prototype.read = fhMethod(function (buffer, offset, length, position) {
  if (buffer === undefined) buffer = Buf.alloc(16384);
  var n = fs.readSync(this.fd, buffer, offset, length, position);
  return { bytesRead: n, buffer: buffer };
});
FileHandle.prototype.write = fhMethod(function (data, a, b, c) {
  var n = fs.writeSync(this.fd, data, a, b, c);
  return { bytesWritten: n, buffer: data };
});
FileHandle.prototype.stat = fhMethod(function () { return fs.fstatSync(this.fd); });
FileHandle.prototype.truncate = fhMethod(function (len) { fs.ftruncateSync(this.fd, len); });
FileHandle.prototype.sync = fhMethod(function () { fs.fsyncSync(this.fd); });
FileHandle.prototype.datasync = FileHandle.prototype.sync;
FileHandle.prototype.close = fhMethod(function () {
  if (this.fd !== -1) { fs.closeSync(this.fd); this.fd = -1; }
});
if (Symbol.asyncDispose) FileHandle.prototype[Symbol.asyncDispose] = FileHandle.prototype.close;
promises.open = function open(path, flags, mode) {
  return promiseForm("open")(path, flags, mode).then(function (fd) { return new FileHandle(fd); });
};
fs.promises = promises;

// ----------------------------------------------------------------- streams
function ReadStream(path, opts) {
  if (!(this instanceof ReadStream)) return new ReadStream(path, opts);
  var o = options(opts, { flags: "r", highWaterMark: 65536, autoClose: true });
  stream.Readable.call(this, { highWaterMark: o.highWaterMark, encoding: o.encoding, emitClose: o.emitClose });
  this.path = o.fd === undefined || o.fd === null ? toPath(path) : undefined;
  this.fd = o.fd === undefined ? null : typeof o.fd === "object" ? o.fd.fd : o.fd;
  this.flags = o.flags;
  this.start = o.start;
  this.end = o.end === undefined ? Infinity : o.end;
  this.pos = o.start;
  this.bytesRead = 0;
  this.autoClose = o.autoClose !== false;
  this.pending = true;
  var self = this;
  if (this.fd === null) {
    defer(function () {
      try {
        self.fd = h.open(self.path, self.flags, 0o666);
      } catch (e) {
        self.destroy(e);
        return;
      }
      self.pending = false;
      self.emit("open", self.fd);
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
  var chunk;
  try {
    chunk = h.read(this.fd, want, this.pos === undefined ? null : this.pos);
  } catch (e) {
    this.destroy(e);
    return;
  }
  if (this.pos !== undefined) this.pos += chunk.length;
  this.bytesRead += chunk.length;
  if (chunk.length === 0) this.push(null);
  else this.push(chunk);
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
  if (this.fd === null) {
    try {
      this.fd = h.open(this.path, this.flags, this.mode);
    } catch (e) {
      var self = this;
      defer(function () { self.destroy(e); });
      return;
    }
    var me = this;
    defer(function () {
      me.pending = false;
      me.emit("open", me.fd);
      me.emit("ready");
    });
  }
}
Object.setPrototypeOf(WriteStream.prototype, stream.Writable.prototype);
Object.setPrototypeOf(WriteStream, stream.Writable);
WriteStream.prototype._write = function (chunk, enc, cb) {
  try {
    var n = h.write(this.fd, chunk, this.pos === undefined ? null : this.pos);
    if (this.pos !== undefined) this.pos += n;
    this.bytesWritten += n;
  } catch (e) {
    cb(e);
    return;
  }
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
