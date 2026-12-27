// node:fs and node:fs/promises (ROADMAP §4.5) over the host primitives in
// src/host/fs.rs. Each operation is written once over a runner (see
// "operations" below): the Sync form runs its primitive inline, while the
// callback and promise forms run it on the event loop's I/O thread pool and
// complete on the loop thread, so timers and other JavaScript run meanwhile.
// Like Node, fs reaches the whole filesystem, unless `--permission` is on:
// the primitives then check each path (src/host/permission.rs), and the few
// operations written here alone call `permCheck`.
(function (lib, h) {
"use strict";
var g = globalThis;
// (Only with `--permission`: throws ERR_ACCESS_DENIED for a refused path.)
var permCheck = h.permission && h.permission.check;
function denied(e) { return e !== null && typeof e === "object" && e.code === "ERR_ACCESS_DENIED"; }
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
function options_(o, defaults) { return options(o, defaults); }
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

// The `is*()` predicates live on a shared base, as in Node; the Date fields
// are computed on first use from the `*Ms` numbers (and can be assigned).
function StatsBase() {}
function kind(mode) { return Number(mode) & S_IFMT; }
StatsBase.prototype.isFile = function () { return kind(this.mode) === S_IFREG; };
StatsBase.prototype.isDirectory = function () { return kind(this.mode) === S_IFDIR; };
StatsBase.prototype.isSymbolicLink = function () { return kind(this.mode) === S_IFLNK; };
StatsBase.prototype.isFIFO = function () { return kind(this.mode) === S_IFIFO; };
StatsBase.prototype.isSocket = function () { return kind(this.mode) === S_IFSOCK; };
StatsBase.prototype.isCharacterDevice = function () { return kind(this.mode) === S_IFCHR; };
StatsBase.prototype.isBlockDevice = function () { return kind(this.mode) === S_IFBLK; };
function dateFields(proto) {
  ["atime", "mtime", "ctime", "birthtime"].forEach(function (f) {
    var ms = f + "Ms";
    Object.defineProperty(proto, f, {
      configurable: true,
      enumerable: true,
      get: function () {
        var d = new Date(Number(this[ms]));
        Object.defineProperty(this, f, { value: d, writable: true, configurable: true });
        return d;
      },
      set: function (v) { Object.defineProperty(this, f, { value: v, writable: true, configurable: true }); }
    });
  });
}
function fillStats(s, dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks) {
  s.dev = dev; s.mode = mode; s.nlink = nlink; s.uid = uid; s.gid = gid;
  s.rdev = rdev; s.blksize = blksize; s.ino = ino; s.size = size; s.blocks = blocks;
}
function Stats(dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks, atimeMs, mtimeMs, ctimeMs, birthtimeMs) {
  fillStats(this, dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks);
  this.atimeMs = atimeMs; this.mtimeMs = mtimeMs; this.ctimeMs = ctimeMs; this.birthtimeMs = birthtimeMs;
}
Object.setPrototypeOf(Stats.prototype, StatsBase.prototype);
dateFields(Stats.prototype);

// BigIntStats (`{ bigint: true }`): the same fields as BigInts, the times
// also in nanoseconds (`atimeNs`, …).
function BigIntStats(dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks, atimeNs, mtimeNs, ctimeNs, birthtimeNs) {
  fillStats(this, dev, mode, nlink, uid, gid, rdev, blksize, ino, size, blocks);
  this.atimeMs = atimeNs / 1000000n; this.mtimeMs = mtimeNs / 1000000n;
  this.ctimeMs = ctimeNs / 1000000n; this.birthtimeMs = birthtimeNs / 1000000n;
  this.atimeNs = atimeNs; this.mtimeNs = mtimeNs; this.ctimeNs = ctimeNs; this.birthtimeNs = birthtimeNs;
}
Object.setPrototypeOf(BigIntStats.prototype, StatsBase.prototype);
dateFields(BigIntStats.prototype);
function makeStats(a, bigint) {
  if (bigint) {
    var b = a.map(function (x) { return BigInt(x); });
    return new BigIntStats(b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13]);
  }
  return new Stats(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7], a[8], a[9], a[10], a[11], a[12], a[13]);
}
// `fs.Stats` itself: constructing one directly is deprecated (DEP0180).
var statsWarned = false;
function deprecated() {
  if (!statsWarned) {
    statsWarned = true;
    g.process.emitWarning("fs.Stats constructor is deprecated.", "DeprecationWarning", "DEP0180");
  }
  return Reflect.construct(Stats, arguments, new.target || Stats);
}
deprecated.prototype = Stats.prototype;
Object.setPrototypeOf(deprecated, Stats);

var DIRENT_TYPES = [0, S_IFREG, S_IFDIR, S_IFLNK, S_IFIFO, S_IFSOCK, S_IFCHR, S_IFBLK];
var kMode = Symbol("type");
function direntIs(d, t) { return d[kMode] === t; }
class Dirent {
  constructor(name, type, path) {
    this.name = name;
    this.parentPath = path;
    this.path = path;
    this[kMode] = DIRENT_TYPES[type] || 0;
  }
  isDirectory() { return direntIs(this, S_IFDIR); }
  isFile() { return direntIs(this, S_IFREG); }
  isBlockDevice() { return direntIs(this, S_IFBLK); }
  isCharacterDevice() { return direntIs(this, S_IFCHR); }
  isSymbolicLink() { return direntIs(this, S_IFLNK); }
  isFIFO() { return direntIs(this, S_IFIFO); }
  isSocket() { return direntIs(this, S_IFSOCK); }
}

// ---------------------------------------------------------------- operations
//
// Each operation is written once over a *runner*: `run(prim, args, post)`
// performs host primitive `prim` and maps its result through `post`. The
// synchronous runner returns the result (or throws); an asynchronous runner
// runs the primitive on the event loop's I/O pool and reports to a
// completion `done(err, value)`. `run.local(f)` is for work spanning several
// primitives: run here, delivered asynchronously on a later turn.

var fs = {};
fs.constants = {
  F_OK: 0, R_OK: 4, W_OK: 2, X_OK: 1,
  COPYFILE_EXCL: 1, COPYFILE_FICLONE: 2, COPYFILE_FICLONE_FORCE: 4,
  S_IFMT: S_IFMT, S_IFREG: S_IFREG, S_IFDIR: S_IFDIR, S_IFCHR: S_IFCHR, S_IFBLK: S_IFBLK,
  S_IFIFO: S_IFIFO, S_IFLNK: S_IFLNK, S_IFSOCK: S_IFSOCK,
  UV_DIRENT_UNKNOWN: 0, UV_DIRENT_FILE: 1, UV_DIRENT_DIR: 2, UV_DIRENT_LINK: 3,
  UV_DIRENT_FIFO: 4, UV_DIRENT_SOCKET: 5, UV_DIRENT_CHAR: 6, UV_DIRENT_BLOCK: 7,
  UV_FS_SYMLINK_DIR: 1, UV_FS_SYMLINK_JUNCTION: 2, UV_FS_O_FILEMAP: 0,
  UV_FS_COPYFILE_EXCL: 1, UV_FS_COPYFILE_FICLONE: 2, UV_FS_COPYFILE_FICLONE_FORCE: 4,
  EXTENSIONLESS_FORMAT_JAVASCRIPT: 0, EXTENSIONLESS_FORMAT_WASM: 1,
  S_IRWXU: 448, S_IRUSR: 256, S_IWUSR: 128, S_IXUSR: 64, S_IRWXG: 56, S_IRGRP: 32,
  S_IWGRP: 16, S_IXGRP: 8, S_IRWXO: 7, S_IROTH: 4, S_IWOTH: 2, S_IXOTH: 1
};
Object.keys(h.oflags).forEach(function (k) { fs.constants[k] = h.oflags[k]; });
// (Read-only, as in Node.)
[["F_OK", 0], ["R_OK", 4], ["W_OK", 2], ["X_OK", 1]].forEach(function (kv) {
  Object.defineProperty(fs, kv[0], { value: kv[1], writable: false, enumerable: true, configurable: false });
});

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
ops.readdir = function (run, path, opts) {
  var o = options(opts, { encoding: "utf8", withFileTypes: false, recursive: false });
  var p = toPath(path);
  var enc = function (names) {
    return !o.withFileTypes && o.encoding === "buffer" ? names.map(function (n) { return Buf.from(n); }) : names;
  };
  // The whole tree in one job on the I/O pool: [name, type, parent, relative].
  if (o.recursive) {
    return run("readdirTree", [p], function (ents) {
      if (o.withFileTypes) return ents.map(function (e) { return new Dirent(e[0], e[1], e[2]); });
      return enc(ents.map(function (e) { return e[3]; }));
    });
  }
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
// cp: the copy runs as one job (src/host/fs.rs). A `filter` is JavaScript,
// so it is judged here first: the tree is listed (on the pool for the async
// forms), the filter is called per entry in walk order — awaited when it
// returns a promise — skipping what lies under a rejected directory, and the
// rejected entries go to the copy job as a skip list.
function cpArgs(s, d, o, sync, skip) {
  return [s, d, !!o.recursive, !!o.force, !!o.errorOnExist, !!o.dereference,
    !!o.preserveTimestamps, !!o.verbatimSymlinks, sync, skip];
}
function cpFilter(list, o, sync, done) {
  var skip = [], cut = [], i = 0;
  var under = function (key) {
    for (var k = 0; k < cut.length; k++) {
      if (cut[k] === "" || key === cut[k] || key.indexOf(cut[k] + "/") === 0) return true;
    }
    return false;
  };
  var decide = function (e, keep) {
    if (keep) return;
    skip.push(e[0]);
    if (e[3]) cut.push(e[0]);
  };
  var next = function () {
    while (i < list.length) {
      var e = list[i++];
      if (under(e[0])) continue;
      var r;
      try { r = o.filter(e[1], e[2]); } catch (x) { done(x); return; }
      if (r && typeof r.then === "function") {
        if (sync) {
          done(codeError(TypeError, 'Expected a boolean from the filter function, but got a promise. Use fs.promises.cp or fs.cp instead.', "ERR_INVALID_RETURN_VALUE"));
          return;
        }
        r.then(function (v) { decide(e, v); next(); }, done);
        return;
      }
      decide(e, r);
    }
    done(null, skip);
  };
  next();
}
ops.cp = function (run, src, dest, opts) {
  var o = options(opts, { recursive: false, force: true, errorOnExist: false, dereference: false,
    preserveTimestamps: false, verbatimSymlinks: false, filter: undefined });
  if (o.filter !== undefined && typeof o.filter !== "function") throw argType("options.filter", "of type function", o.filter);
  var s = toPath(src, "src"), d = toPath(dest, "dest");
  if (!o.filter) return run("cp", cpArgs(s, d, o, !!run.sync, []));
  if (run.sync) {
    var out;
    cpFilter(h.cpList(s, d, !!o.dereference), o, true, function (err, skip) {
      if (err) throw err;
      out = h.cp.apply(h, cpArgs(s, d, o, true, skip));
    });
    return out;
  }
  h.async.cpList(s, d, !!o.dereference, function (err, list) {
    if (err) { run.done(err); return; }
    cpFilter(list, o, false, function (e, skip) {
      if (e) run.done(e);
      else run("cp", cpArgs(s, d, o, false, skip));
    });
  });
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

function idArg(v, name) {
  if (typeof v !== "number" || v !== Math.floor(v)) throw argType(name, "of type number", v);
  return v;
}
ops.chown = function (run, path, uid, gid) {
  return run("chown", [toPath(path), idArg(uid, "uid"), idArg(gid, "gid"), true]);
};
ops.lchown = function (run, path, uid, gid) {
  return run("chown", [toPath(path), idArg(uid, "uid"), idArg(gid, "gid"), false]);
};
ops.fchown = function (run, fd, uid, gid) {
  return run("fchown", [fdArg(fd), idArg(uid, "uid"), idArg(gid, "gid")]);
};
ops.fchmod = function (run, fd, mode) { return run("fchmod", [fdArg(fd), modeArg(mode, 0o644)]); };
ops.futimes = function (run, fd, atime, mtime) { return run("futimes", [fdArg(fd), toSecs(atime), toSecs(mtime)]); };
// lutimes: `utimes` that does not follow a symbolic link (whose own times
// the host cannot set: ENOSYS).
ops.lutimes = function (run, path, atime, mtime) { return run("utimes", [toPath(path), toSecs(atime), toSecs(mtime), true]); };
ops.statfs = function (run, path) {
  var p = toPath(path);
  return run.local(function () {
    if (permCheck) permCheck("fs.read", p);
    throw codeError(Error, "The statfs() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
  });
};
// readv / writev: one read (write) spanning all the buffers.
function viewsArg(buffers) {
  if (!Array.isArray(buffers) || !buffers.every(function (b) { return ArrayBuffer.isView(b); })) {
    throw argType("buffers", "an instance of ArrayBufferView[]", buffers);
  }
  return buffers.map(function (b) { return new Uint8Array(b.buffer, b.byteOffset, b.byteLength); });
}
ops.readv = function (run, fd, buffers, position) {
  fdArg(fd);
  var views = viewsArg(buffers);
  var total = views.reduce(function (n, v) { return n + v.byteLength; }, 0);
  return run("read", [fd, total, typeof position === "number" ? position : null], function (chunk) {
    var at = 0;
    for (var i = 0; i < views.length && at < chunk.length; i++) {
      var part = chunk.subarray(at, at + views[i].byteLength);
      views[i].set(part);
      at += part.length;
    }
    return chunk.length;
  });
};
ops.writev = function (run, fd, buffers, position) {
  fdArg(fd);
  var data = Buf.concat(viewsArg(buffers));
  return run("write", [fd, data, typeof position === "number" ? position : null]);
};

// The three forms of each operation, with Node's `length` for the callback,
// Sync and promise forms (default and rest parameters are not counted).
var promises = {};
var LENGTHS = {
  readFile: [3, 2, 2], writeFile: [4, 3, 3], appendFile: [4, 3, 3], stat: [1, 1, 1], lstat: [1, 1, 1],
  fstat: [1, 1], readdir: [3, 2, 2], mkdir: [3, 2, 2], rmdir: [3, 2, 2], rm: [3, 2, 2], unlink: [2, 1, 1],
  rename: [3, 2, 2], copyFile: [4, 3, 3], cp: [4, 3, 3], realpath: [3, 2, 2], access: [3, 2, 1],
  readlink: [3, 2, 2], symlink: [4, 3, 3], link: [3, 2, 2], chmod: [3, 2, 2], truncate: [3, 2, 1],
  utimes: [4, 3, 3], mkdtemp: [3, 2, 2], open: [4, 3, 3], close: [1, 1], fsync: [2, 1], fdatasync: [2, 1],
  ftruncate: [1, 1], read: [6, 5], write: [6, 5], readv: [4, 3], writev: [4, 3], chown: [4, 3, 3], fchown: [4, 3], lchown: [4, 3, 3],
  fchmod: [3, 2], futimes: [4, 3], lutimes: [4, 3, 3], statfs: [1, 1, 1]
};
var NOT_PROMISED = ["fstat", "close", "fsync", "fdatasync", "ftruncate", "open", "read", "write", "fchown", "fchmod", "futimes", "readv", "writev"];
var slice = Array.prototype.slice;
function named(f, name, len) {
  Object.defineProperty(f, "name", { value: name, configurable: true });
  if (len !== undefined) Object.defineProperty(f, "length", { value: len, configurable: true });
  return f;
}
function runAsync(op, args, done) {
  var run = asyncRunner(done);
  run.done = done;
  op.apply(null, [run].concat(args));
}
Object.keys(ops).forEach(function (n) {
  var op = ops[n], len = LENGTHS[n] || [];
  fs[n + "Sync"] = named(function () { return op.apply(null, [SYNC].concat(slice.call(arguments))); }, n + "Sync", len[1]);
  fs[n] = named(function () {
    var args = slice.call(arguments);
    var cb = args.pop();
    if (typeof cb !== "function") throw argType("cb", "of type function", cb);
    runAsync(op, args, cb);
  }, n, len[0]);
  if (NOT_PROMISED.indexOf(n) < 0) {
    promises[n] = named(async function () {
      var args = slice.call(arguments);
      return await new Promise(function (resolve, reject) {
        runAsync(op, args, function (err, v) { if (err) reject(err); else resolve(v); });
      });
    }, n, len[2]);
  }
});
// `native` variants: the same operations (the OS realpath is what both use).
fs.realpathSync.native = named(function (path, options) { return fs.realpathSync(path, options); }, "", 2);
fs.realpath.native = named(function (path, options, callback) { return fs.realpath.apply(null, arguments); }, "", 3);
fs.existsSync = function existsSync(path) {
  // (A path the permission model refuses throws, as in Node.)
  try { return h.exists(toPath(path)); } catch (e) { if (denied(e)) throw e; return false; }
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
fs.write = function write(fd, buffer, offsetOrOptions, length, position, callback) {
  var data = buffer;
  var args = slice.call(arguments);
  var cb = args.pop();
  if (typeof cb !== "function") throw argType("cb", "of type function", cb);
  runAsync(ops.write, args, function (err, n) { if (err) cb(err); else cb(null, n, data); });
};
// readv / writev report (err, bytes, buffers).
["readv", "writev"].forEach(function (n) {
  fs[n] = named(function (fd, buffers, position, callback) {
    var args = slice.call(arguments);
    var cb = args.pop();
    if (typeof cb !== "function") throw argType("cb", "of type function", cb);
    runAsync(ops[n], args, function (err, bytes) { if (err) cb(err); else cb(null, bytes, buffers); });
  }, n);
});
// exists: util.promisify(fs.exists) resolves with the boolean.
Object.defineProperty(fs.exists, Symbol.for("nodejs.util.promisify.custom"), {
  value: named(function (path) {
    return new Promise(function (resolve) { fs.exists(path, resolve); });
  }, "exists"),
  writable: false, enumerable: false, configurable: true
});

// ------------------------------------------------------------------- Dir
// A directory stream (src/host/fs.rs keeps the OS handle): entries are read
// `bufferSize` at a time as they are asked for — on the I/O pool for the
// callback / promise forms, one request at a time — not all at open.
var kDirPath = Symbol("path");
function dirClosed() { return codeError(Error, "Directory handle was closed", "ERR_DIR_CLOSED"); }
class Dir {
  constructor(path, id, opts) {
    this[kDirPath] = path;
    this._id = id;
    this._buf = [];
    this._size = opts && opts.bufferSize > 0 ? opts.bufferSize | 0 : 32;
    this._ended = false;
    this._closed = false;
    this._queue = [];
    this._busy = false;
  }
  get path() { return this[kDirPath]; }
  _fill(ents) {
    var p = this[kDirPath];
    if (ents.length === 0) this._ended = true;
    for (var i = 0; i < ents.length; i++) this._buf.push(new Dirent(ents[i][0], ents[i][1], p));
  }
  readSync() {
    if (this._closed) throw dirClosed();
    if (this._buf.length === 0 && !this._ended) this._fill(h.dirRead(this._id, this._size));
    return this._buf.length ? this._buf.shift() : null;
  }
  // Runs the queued asynchronous requests in order.
  _pump() {
    var self = this;
    if (self._busy || self._queue.length === 0) return;
    var job = self._queue.shift();
    self._busy = true;
    var finish = function (err, v) {
      self._busy = false;
      job.cb(err, v);
      self._pump();
    };
    if (job.close) {
      if (self._closed) { defer(function () { finish(dirClosed()); }); return; }
      self._closed = true;
      self._buf = [];
      h.async.dirClose(self._id, function (err) { finish(err || null); });
      return;
    }
    if (self._closed) { defer(function () { finish(dirClosed()); }); return; }
    if (self._buf.length || self._ended) {
      defer(function () { finish(null, self._buf.length ? self._buf.shift() : null); });
      return;
    }
    h.async.dirRead(self._id, self._size, function (err, ents) {
      if (err) { finish(err); return; }
      self._fill(ents);
      finish(null, self._buf.length ? self._buf.shift() : null);
    });
  }
  _request(close, cb) {
    if (typeof cb === "function") {
      this._queue.push({ close: close, cb: cb });
      this._pump();
      return;
    }
    var self = this;
    return new Promise(function (resolve, reject) {
      self._queue.push({ close: close, cb: function (err, v) { if (err) reject(err); else resolve(v); } });
      self._pump();
    });
  }
  read(callback) { return this._request(false, callback); }
  closeSync() {
    if (this._closed) throw dirClosed();
    this._closed = true;
    this._buf = [];
    h.dirClose(this._id);
  }
  close(callback) { return this._request(true, callback); }
  // Reads to the end, then closes the directory (also when the loop stops early).
  async *entries() {
    try {
      for (;;) {
        var e = await this.read();
        if (e === null) break;
        yield e;
      }
    } finally {
      if (!this._closed) await this.close();
    }
  }
}
Object.defineProperty(Dir.prototype, Symbol.asyncIterator, {
  value: Dir.prototype.entries, writable: true, enumerable: false, configurable: true
});
if (Symbol.asyncDispose) {
  Object.defineProperty(Dir.prototype, Symbol.asyncDispose, {
    value: named(function () { return this._closed ? Promise.resolve() : this.close(); }, "[Symbol.asyncDispose]"),
    writable: true, configurable: true
  });
}
if (Symbol.dispose) {
  Object.defineProperty(Dir.prototype, Symbol.dispose, {
    value: named(function () { if (!this._closed) this.closeSync(); }, "[Symbol.dispose]"),
    writable: true, configurable: true
  });
}
function dirOptions(opts) {
  var o = options(opts, { encoding: "utf8", bufferSize: 32 });
  if (typeof o.bufferSize !== "number" || !(o.bufferSize >= 1) || o.bufferSize !== Math.floor(o.bufferSize)) {
    throw codeError(RangeError, 'The value of "options.bufferSize" is out of range. It must be >= 1 && <= 4294967295. Received ' + String(o.bufferSize), "ERR_OUT_OF_RANGE");
  }
  return o;
}
fs.opendirSync = function opendirSync(path, opts) {
  var p = toPath(path), o = dirOptions(opts);
  return new Dir(p, h.dirOpen(p), o);
};
fs.opendir = function opendir(path, opts, cb) {
  if (typeof opts === "function") { cb = opts; opts = undefined; }
  if (typeof cb !== "function") throw argType("cb", "of type function", cb);
  var p = toPath(path), o = dirOptions(opts);
  h.async.dirOpen(p, function (err, id) { if (err) cb(err); else cb(null, new Dir(p, id, o)); });
};
promises.opendir = function opendir(path, options, callback) {
  var opts = options;
  return new Promise(function (resolve, reject) {
    var p = toPath(path), o = dirOptions(opts);
    h.async.dirOpen(p, function (err, id) { if (err) reject(err); else resolve(new Dir(p, id, o)); });
  });
};
Object.defineProperty(promises.opendir, Symbol.for("nodejs.util.promisify.custom"), {
  value: promises.opendir, writable: false, enumerable: false, configurable: true
});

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
  // (One call per poll: `[type, name, type, name, …]`.)
  w._id = h.watch(p, !!o.recursive, 50, function (events) {
    for (var i = 0; i < events.length; i += 2) {
      var name = events[i + 1];
      w.emit("change", events[i], o.encoding === "buffer" ? Buf.from(name) : name);
    }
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
fs.Stats = deprecated;
fs.Dirent = Dirent;

// ------------------------------------------------------------------- glob
// Patterns: `*` and `?` within one path segment (not matching a leading dot),
// `**` for any number of directories, `[...]` classes and `{a,b}`
// alternatives. Results are relative to `cwd` (absolute for an absolute
// pattern), each listed once.
function expandBraces(p) {
  var m = /\{([^{}]*)\}/.exec(p);
  if (!m) return [p];
  var out = [];
  m[1].split(",").forEach(function (alt) {
    out = out.concat(expandBraces(p.slice(0, m.index) + alt + p.slice(m.index + m[0].length)));
  });
  return out;
}
function segmentRegExp(seg) {
  var re = "", i = 0;
  while (i < seg.length) {
    var c = seg[i++];
    if (c === "*") re += "[^/]*";
    else if (c === "?") re += "[^/]";
    else if (c === "[") {
      var end = seg.indexOf("]", i + 1);
      if (end < 0) { re += "\\["; continue; }
      var body = seg.slice(i, end).replace(/\\/g, "\\\\");
      if (body[0] === "!") body = "^" + body.slice(1);
      re += "[" + body + "]";
      i = end + 1;
    } else re += c.replace(/[.+^$()|{}\\\]\[]/g, "\\$&");
  }
  var dotOk = seg[0] === ".";
  return new RegExp("^" + (dotOk ? "" : "(?!\\.)") + re + "$");
}
function isMagic(seg) { return /[*?[]/.test(seg); }
function globOptions(o) {
  o = options(o, { cwd: undefined, exclude: undefined, withFileTypes: false });
  var cwd = o.cwd === undefined ? g.process.cwd() : toPath(o.cwd, "options.cwd");
  var ex = o.exclude;
  var excluded = function () { return false; };
  if (typeof ex === "function") excluded = ex;
  else if (Array.isArray(ex)) {
    var res = [];
    ex.forEach(function (p) { expandBraces(p).forEach(function (q) { res.push(q.split("/").map(segmentRegExp)); }); });
    excluded = function (rel) {
      var parts = String(rel).split("/");
      return res.some(function (segs) {
        return segs.length === parts.length && segs.every(function (r, k) { return r.test(parts[k]); });
      });
    };
  }
  return { cwd: cwd, excluded: excluded, withFileTypes: !!o.withFileTypes };
}
function joinPath(a, b) { return a === "" ? b : a === "/" ? "/" + b : a + "/" + b; }
function globWalk(patterns, o) {
  var seen = new Set(), out = [];
  var abs = function (rel) { return rel === "" ? o.cwd : rel[0] === "/" || /^[A-Za-z]:/.test(rel) ? rel : o.cwd + "/" + rel; };
  var list = function (rel) {
    try { return h.readdir(abs(rel), true); } catch (e) { if (denied(e)) throw e; return []; }
  };
  var emit = function (rel, type) {
    if (seen.has(rel)) return;
    seen.add(rel);
    if (o.withFileTypes) {
      var full = abs(rel), cut = full.lastIndexOf("/");
      var d = new Dirent(full.slice(cut + 1), type, full.slice(0, cut) || "/");
      if (o.excluded(d)) return;
      out.push(d);
    } else {
      if (o.excluded(rel)) return;
      out.push(rel);
    }
  };
  var typeOf = function (rel) {
    try {
      var m = h.stat(abs(rel), false, false, false)[1] & S_IFMT;
      return DIRENT_TYPES.indexOf(m) > 0 ? DIRENT_TYPES.indexOf(m) : 0;
    } catch (e) { if (denied(e)) throw e; return -1; }
  };
  var walk = function (rel, segs, i, type) {
    if (!o.withFileTypes && rel !== "" && o.excluded(rel)) return;
    if (i === segs.length) { emit(rel === "" ? "." : rel, type); return; }
    var seg = segs[i];
    if (seg === "**") {
      walk(rel, segs, i + 1, type);
      list(rel).forEach(function (e) {
        if (e[0][0] === ".") return;
        if (e[1] === 2) walk(joinPath(rel, e[0]), segs, i, 2);
      });
      return;
    }
    if (!isMagic(seg)) {
      var next = joinPath(rel, seg);
      var t = typeOf(next);
      if (t >= 0 && (i + 1 === segs.length || t === 2 || t === 3)) walk(next, segs, i + 1, t);
      return;
    }
    var re = segmentRegExp(seg);
    list(rel).forEach(function (e) {
      if (!re.test(e[0])) return;
      if (i + 1 < segs.length && e[1] !== 2 && e[1] !== 3) return;
      walk(joinPath(rel, e[0]), segs, i + 1, e[1]);
    });
  };
  patterns.forEach(function (pat) {
    expandBraces(String(pat).replace(/\\/g, "/")).forEach(function (p) {
      var segs = p.split("/");
      var start = "";
      if (segs[0] === "") { start = "/"; segs.shift(); }
      else if (/^[A-Za-z]:$/.test(segs[0])) { start = segs.shift() + "/"; }
      segs = segs.filter(function (x, k) { return x !== "" && !(x === "." && k > 0); });
      if (segs[0] === ".") segs.shift();
      walk(start === "/" ? "/" : start ? start.slice(0, -1) : "", segs, 0, 2);
    });
  });
  return out;
}
function globPatterns(pattern) {
  var list = Array.isArray(pattern) ? pattern : [pattern];
  list.forEach(function (p, i) {
    if (typeof p !== "string") throw argType(Array.isArray(pattern) ? "pattern[" + i + "]" : "pattern", "of type string", p);
  });
  return list;
}
var experimentalWarned = {};
function experimental(name) {
  if (experimentalWarned[name]) return;
  experimentalWarned[name] = true;
  g.process.emitWarning(name + " is an experimental feature and might change at any time", "ExperimentalWarning");
}
function globAll(pattern, options) { return globWalk(globPatterns(pattern), globOptions(options)); }
fs.globSync = function globSync(pattern, options) {
  experimental("globSync");
  return globAll(pattern, options);
};
fs.glob = function glob(pattern, options, callback) {
  experimental("glob");
  if (typeof options === "function") { callback = options; options = undefined; }
  if (typeof callback !== "function") throw argType("callback", "of type function", callback);
  var r, err = null;
  try { r = globAll(pattern, options); } catch (e) { err = e; }
  defer(function () { if (err) callback(err); else callback(null, r); });
};
promises.glob = async function* glob(pattern, options) {
  experimental("glob");
  var found = globAll(pattern, options);
  for (var i = 0; i < found.length; i++) yield found[i];
};

// openAsBlob: the file's contents as a Blob.
fs.openAsBlob = function openAsBlob(path, opts = undefined) {
  var p = toPath(path);
  if (permCheck) permCheck("fs.read", p);
  var o = options(opts, { type: "" });
  return promises.readFile(p).then(function (b) { return new g.Blob([b], { type: String(o.type) }); });
};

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
promises.open = async function open(path, flags, mode) {
  return await new Promise(function (resolve, reject) {
    runAsync(ops.open, [path, flags, mode], function (err, fd) { if (err) reject(err); else resolve(new FileHandle(fd)); });
  });
};
promises.constants = fs.constants;

// ---------// ----------------------------------------------------------------- streams
// File streams open (in `_construct`), read and write on the I/O pool.
function streamFd(o) {
  if (o.fd === undefined || o.fd === null) return null;
  return typeof o.fd === "object" ? o.fd.fd : o.fd;
}
function openStream(callback) {
  var self = this;
  if (typeof self.fd === "number") { callback(); return; }
  h.async.open(self.path, self.flags, self.mode, function (err, fd) {
    if (err) { callback(err); return; }
    self.fd = fd;
    callback();
    self.emit("open", fd);
    self.emit("ready");
  });
}
named(openStream, "_construct");
function closeStream(err, cb) {
  if (this.fd !== null && this.fd !== undefined) {
    try { h.close(this.fd); } catch (e) { err = err || e; }
    this.fd = null;
  }
  cb(err);
}
function autoCloseAccessor(proto, key) {
  Object.defineProperty(proto, "autoClose", {
    configurable: true, enumerable: false,
    get: function () { return this[key].autoDestroy; },
    set: function (v) { this[key].autoDestroy = v; }
  });
  Object.defineProperty(proto, "pending", {
    configurable: true, enumerable: false,
    get: function () { return this.fd === null; }
  });
}
// `open()` is a deprecated leftover (DEP0135): the stream opens itself.
function deprecatedOpen(code) {
  var warned = false;
  var deprecated = function () {
    if (!warned) {
      warned = true;
      g.process.emitWarning("ReadStream.prototype.open() is deprecated", "DeprecationWarning", code);
    }
  };
  Object.setPrototypeOf(deprecated, function () {});
  return named(deprecated, "deprecated");
}

function ReadStream(path, options) {
  if (!(this instanceof ReadStream)) return new ReadStream(path, options);
  var o = options_(options, { flags: "r", highWaterMark: 65536, autoClose: true });
  this.fd = streamFd(o);
  this.path = this.fd === null ? toPath(path) : undefined;
  this.flags = o.flags;
  this.mode = modeArg(o.mode, 0o666);
  this.start = o.start;
  this.end = o.end === undefined ? Infinity : o.end;
  this.pos = o.start;
  this.bytesRead = 0;
  stream.Readable.call(this, {
    highWaterMark: o.highWaterMark, encoding: o.encoding, emitClose: o.emitClose,
    autoDestroy: o.autoClose !== false, signal: o.signal
  });
}
Object.setPrototypeOf(ReadStream.prototype, stream.Readable.prototype);
Object.setPrototypeOf(ReadStream, stream.Readable);
autoCloseAccessor(ReadStream.prototype, "_readableState");
ReadStream.prototype.open = deprecatedOpen("DEP0135");
ReadStream.prototype._construct = openStream;
ReadStream.prototype._read = function (n) {
  var want = n;
  if (this.end !== Infinity) {
    var at = this.pos === undefined ? this.bytesRead + (this.start || 0) : this.pos;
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
ReadStream.prototype._destroy = function (err, cb) { closeStream.call(this, err, cb); };
ReadStream.prototype.close = function (cb) {
  if (typeof cb === "function") stream.finished(this, cb);
  this.destroy();
};

function WriteStream(path, options) {
  if (!(this instanceof WriteStream)) return new WriteStream(path, options);
  var o = options_(options, { flags: "w", encoding: "utf8", mode: 0o666, autoClose: true });
  this.fd = streamFd(o);
  this.path = this.fd === null ? toPath(path) : undefined;
  this.flags = o.flags;
  this.mode = modeArg(o.mode, 0o666);
  this.start = o.start;
  this.pos = o.start;
  this.bytesWritten = 0;
  stream.Writable.call(this, {
    highWaterMark: o.highWaterMark, defaultEncoding: o.encoding, emitClose: o.emitClose,
    autoDestroy: o.autoClose !== false, signal: o.signal
  });
}
Object.setPrototypeOf(WriteStream.prototype, stream.Writable.prototype);
Object.setPrototypeOf(WriteStream, stream.Writable);
autoCloseAccessor(WriteStream.prototype, "_writableState");
WriteStream.prototype.open = deprecatedOpen("DEP0135");
WriteStream.prototype._construct = openStream;
WriteStream.prototype._write = function (data, encoding, cb) {
  var self = this;
  var chunk = typeof data === "string" ? Buf.from(data, encoding) : data;
  var pos = this.pos === undefined ? null : this.pos;
  if (this.pos !== undefined) this.pos += chunk.length;
  h.async.write(this.fd, chunk, pos, function (err, n) {
    if (err) { cb(err); return; }
    self.bytesWritten += n;
    cb();
  });
};
WriteStream.prototype._writev = function (data, cb) {
  var parts = data.map(function (d) { return typeof d.chunk === "string" ? Buf.from(d.chunk, d.encoding) : d.chunk; });
  this._write(Buf.concat(parts), "buffer", cb);
};
WriteStream.prototype._destroy = function (err, cb) { closeStream.call(this, err, cb); };
WriteStream.prototype.close = function (cb) {
  if (typeof cb === "function") {
    if (this.closed) { g.process.nextTick(cb); return; }
    this.on("close", cb);
  }
  if (!this.autoClose) this.on("finish", this.destroy);
  this.end();
};
WriteStream.prototype.destroySoon = WriteStream.prototype.end;

fs.createReadStream = function createReadStream(path, options) { return new ReadStream(path, options); };
fs.createWriteStream = function createWriteStream(path, options) { return new WriteStream(path, options); };

// fs/promises.watch: the `fs.watch` events as an async iterator of
// `{ eventType, filename }`, ended by `options.signal`.
promises.watch = named(async function* (filename, options = undefined) {
  var o = options_(options, { persistent: true, recursive: false, encoding: "utf8" });
  if (o.signal && o.signal.aborted) throw abortError(o.signal.reason);
  var queue = [], wake = null, failed = null, closed = false;
  var w = fs.watch(filename, { persistent: o.persistent, recursive: o.recursive, encoding: o.encoding });
  w.on("change", function (eventType, name) {
    queue.push({ eventType: eventType, filename: name });
    if (wake) { var f = wake; wake = null; f(); }
  });
  var onAbort = function () {
    failed = abortError(o.signal.reason);
    if (wake) { var f = wake; wake = null; f(); }
  };
  if (o.signal) o.signal.addEventListener("abort", onAbort, { once: true });
  try {
    for (;;) {
      while (queue.length) yield queue.shift();
      if (failed) throw failed;
      if (closed) return;
      await new Promise(function (resolve) { wake = resolve; });
    }
  } finally {
    closed = true;
    if (o.signal) o.signal.removeEventListener("abort", onAbort);
    w.close();
  }
}, "_watch");
function abortError(reason) {
  var e = new Error("The operation was aborted");
  e.name = "AbortError";
  e.code = "ABORT_ERR";
  if (reason !== undefined) e.cause = reason;
  return e;
}

// Exported as Node exports them: some as (lazy, in Node) accessors.
function accessor(name, get, settable) {
  var value = get;
  var d = { configurable: true, enumerable: true, get: function () { return value; } };
  if (settable) d.set = function (v) { value = v; };
  Object.defineProperty(fs, name, d);
}
accessor("Dir", Dir, true);
accessor("opendir", fs.opendir, true);
accessor("opendirSync", fs.opendirSync, true);
accessor("ReadStream", ReadStream, true);
accessor("WriteStream", WriteStream, true);
accessor("FileReadStream", ReadStream, true);
accessor("FileWriteStream", WriteStream, true);
accessor("promises", promises, false);
Object.defineProperty(fs, "constants", { value: fs.constants, writable: false, enumerable: true, configurable: false });

lib.fs = fs;
lib["fs/promises"] = promises;
})
