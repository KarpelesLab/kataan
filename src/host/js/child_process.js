// node:child_process (ROADMAP §4.5): the synchronous forms (spawnSync,
// execSync, execFileSync) over a host primitive that runs a child to
// completion, and spawn / exec / execFile, whose children run alongside the
// program. Unrestricted, like Node without --permission.
(function (lib, h) {
"use strict";
var g = globalThis;
var Buf = g.Buffer;

function shellArgs(cmd, opts) {
  var shell = typeof opts.shell === "string" ? opts.shell : "/bin/sh";
  if (g.process.platform === "win32") {
    return { file: typeof opts.shell === "string" ? opts.shell : "cmd.exe", args: ["/d", "/s", "/c", cmd] };
  }
  return { file: shell, args: ["-c", cmd] };
}
function stdioModes(stdio) {
  if (typeof stdio === "string") return [stdio, stdio, stdio];
  var out = ["pipe", "pipe", "pipe"];
  if (Array.isArray(stdio)) {
    for (var i = 0; i < 3; i++) {
      var s = stdio[i];
      if (s === "inherit" || s === "ignore" || s === "pipe") out[i] = s;
      else if (s === 0 || s === 1 || s === 2) out[i] = "inherit";
      else if (s === null || s === undefined) out[i] = "pipe";
    }
  }
  return out;
}
function envPairs(env) {
  if (!env) return undefined;
  return Object.keys(env).filter(function (k) { return env[k] !== undefined; }).map(function (k) { return [k, String(env[k])]; });
}
function decode(buf, enc) {
  return enc && enc !== "buffer" ? buf.toString(enc) : buf;
}

function spawnSync(file, args, opts) {
  if (!Array.isArray(args)) { opts = args; args = []; }
  opts = Object.assign({}, opts);
  if (typeof file !== "string" || file.length === 0) {
    var te = new TypeError('The "file" argument must be of type string. Received ' + typeof file);
    te.code = "ERR_INVALID_ARG_TYPE";
    throw te;
  }
  var cmdFile = file, cmdArgs = args.map(String);
  if (opts.shell) {
    var sh = shellArgs([file].concat(cmdArgs).join(" "), opts);
    cmdFile = sh.file; cmdArgs = sh.args;
  }
  var res;
  var spawnargs = [file].concat(args.map(String));
  try {
    res = h.spawn(cmdFile, cmdArgs, {
      cwd: opts.cwd === undefined ? undefined : String(opts.cwd),
      env: envPairs(opts.env),
      input: opts.input,
      stdio: stdioModes(opts.stdio)
    });
  } catch (e) {
    // (`--permission` refusing it throws, as in Node.)
    if (e && e.code === "ERR_ACCESS_DENIED") throw e;
    e.path = file;
    e.spawnargs = spawnargs.slice(1);
    return { pid: 0, output: null, stdout: null, stderr: null, status: null, signal: null, error: e };
  }
  var enc = opts.encoding;
  var out = {
    pid: res.pid,
    output: [null, decode(res.stdout, enc), decode(res.stderr, enc)],
    stdout: decode(res.stdout, enc),
    stderr: decode(res.stderr, enc),
    status: res.status,
    signal: res.signal
  };
  return out;
}

function checkResult(ret, cmdText, opts) {
  if (ret.error) throw ret.error;
  // A child's stderr goes to ours unless it was captured on purpose.
  var modes = stdioModes(opts.stdio);
  if (modes[2] === "pipe" && !opts.stdio && ret.stderr && ret.stderr.length) {
    h.stderr(typeof ret.stderr === "string" ? ret.stderr : ret.stderr);
  }
  if (ret.status !== 0) {
    var msg = "Command failed: " + cmdText;
    if (ret.stderr && ret.stderr.length) msg += "\n" + ret.stderr.toString();
    var err = new Error(msg);
    err.status = ret.status;
    err.signal = ret.signal;
    err.output = ret.output;
    err.pid = ret.pid;
    err.stdout = ret.stdout;
    err.stderr = ret.stderr;
    throw err;
  }
  return ret.stdout;
}

function execSync(command, opts) {
  opts = Object.assign({}, opts);
  var sh = shellArgs(String(command), opts);
  var ret = spawnSync(sh.file, sh.args, Object.assign({}, opts, { shell: false }));
  return checkResult(ret, String(command), opts);
}

function execFileSync(file, args, opts) {
  if (!Array.isArray(args)) { opts = args; args = []; }
  opts = Object.assign({}, opts);
  var ret = spawnSync(file, args, opts);
  return checkResult(ret, [file].concat(args).join(" "), opts);
}

// ------------------------------------------------------------------ spawn
// A child runs alongside the program: its output arrives through the event
// loop as it is produced (src/host/child.rs).
var EE = lib.events;
var stream = lib.stream;

function ChildProcess() {
  EE.call(this);
  this.pid = undefined;
  this.exitCode = null;
  this.signalCode = null;
  this.killed = false;
  this.connected = false;
  this.stdin = null;
  this.stdout = null;
  this.stderr = null;
  this.stdio = [null, null, null];
  this.spawnfile = undefined;
  this.spawnargs = [];
  this._id = null;
}
Object.setPrototypeOf(ChildProcess.prototype, EE.prototype);
Object.setPrototypeOf(ChildProcess, EE);
// A signal name, or a number some signal has; else ERR_UNKNOWN_SIGNAL.
function validSignal(sig) {
  var table = typeof h.signalTable === "function" ? h.signalTable() : null;
  if (table) {
    if (typeof sig === "number" && sig === (sig | 0)) {
      for (var k in table) if (table[k] === sig) return sig;
    } else if (typeof sig === "string" && Object.prototype.hasOwnProperty.call(table, sig.toUpperCase())) {
      return sig.toUpperCase();
    }
  } else if (sig !== undefined) {
    return sig;
  }
  var e = new TypeError("Unknown signal: " + String(sig));
  e.code = "ERR_UNKNOWN_SIGNAL";
  throw e;
}
ChildProcess.prototype.kill = function (sig) {
  var signal = sig === 0 ? 0 : validSignal(sig === undefined ? "SIGTERM" : sig);
  if (this.pid === undefined || this.exitCode !== null || this.signalCode !== null) return false;
  var err = h.childKill(this.pid, signal);
  if (err === 0) {
    this.killed = true;
    return true;
  }
  if (err[1] === "ESRCH") return false; // already gone
  var ke = new Error("kill " + err[1]);
  ke.errno = err[0];
  ke.code = err[1];
  ke.syscall = "kill";
  if (err[1] === "EINVAL" || err[1] === "ENOSYS") throw ke;
  this.emit("error", ke);
  return false;
};
ChildProcess.prototype.ref = function () { if (this._id !== null) h.refSource(this._id, true); };
ChildProcess.prototype.unref = function () { if (this._id !== null) h.refSource(this._id, false); };
ChildProcess.prototype.disconnect = function disconnect() {
  if (!this.connected) {
    this.emit("error", ipcError("ERR_IPC_DISCONNECTED", "IPC channel is already disconnected"));
    return;
  }
  this.connected = false;
  if (this._id !== null) h.ipcClose(this._id);
  var self = this;
  g.process.nextTick(function () { self._ipcGone(); });
};
ChildProcess.prototype.send = function send(message, handle, options, callback) {
  if (typeof handle === "function") { callback = handle; handle = undefined; }
  else if (typeof options === "function") { callback = options; options = undefined; }
  if (!this._hadIpc) throw ipcError("ERR_IPC_CHANNEL_CLOSED", "Channel closed");
  return ipcSend(this, this._id, message, callback);
};
// The channel is gone (our disconnect(), or the other side's): once.
ChildProcess.prototype._ipcGone = function () {
  if (!this._ipc) return;
  this._ipc = false;
  this.connected = false;
  this.channel = undefined;
  this.emit("disconnect");
};
if (Symbol.dispose) ChildProcess.prototype[Symbol.dispose] = function () { if (!this.killed) this.kill(); };

function ipcError(code, msg) {
  var e = new Error(msg);
  e.code = code;
  return e;
}
// Sends `message` over IPC channel `id` as one line: JSON ('json'
// serialization), or the engine's structured clone in base64 ('advanced',
// src/host/child.rs); errors go to `callback` or the emitter's 'error'.
function ipcSend(emitter, id, message, callback) {
  if (message === undefined) {
    var me = new TypeError('The "message" argument must be specified');
    me.code = "ERR_MISSING_ARGS";
    throw me;
  }
  var fail = function (e) {
    if (typeof callback === "function") g.process.nextTick(callback, e);
    else g.process.nextTick(function () { emitter.emit("error", e); });
    return false;
  };
  if (!emitter.connected) return fail(ipcError("ERR_IPC_CHANNEL_CLOSED", "Channel closed"));
  var text;
  if (emitter._ipcAdvanced) {
    // (As v8.serialize does, an uncloneable value is a plain Error.)
    try { text = h.ipcPack(message); } catch (e) {
      if (e && e.name === "DataCloneError") throw new Error(e.message);
      throw e;
    }
  }
  else {
    text = JSON.stringify(message);
    if (text === undefined) text = "null";
  }
  if (!h.ipcSend(id, text)) return fail(ipcError("ERR_IPC_CHANNEL_CLOSED", "Channel closed"));
  if (typeof callback === "function") g.process.nextTick(callback, null);
  return true;
}
function ipcMessage(emitter, text) {
  var msg;
  if (emitter._ipcAdvanced) msg = h.ipcUnpack(text);
  else {
    try { msg = JSON.parse(text); } catch (e) { return; }
  }
  // (Node's own protocol messages — node:cluster's — are not the program's.)
  if (msg !== null && typeof msg === "object" && typeof msg.cmd === "string" && msg.cmd.slice(0, 5) === "NODE_") {
    emitter.emit("internalMessage", msg, undefined);
    return;
  }
  emitter.emit("message", msg, undefined);
}

function invalidArg(name, expected, v) {
  var e = new TypeError('The "' + name + '" argument must be ' + expected + ". Received " + (v === null ? "null" : typeof v));
  e.code = "ERR_INVALID_ARG_TYPE";
  return e;
}

// Starts the process `options` describe (`file`, `args` with its argv[0],
// `cwd`, `envPairs` as `NAME=value` strings, `stdio`): 0, or the error's
// number (the error itself is emitted).
ChildProcess.prototype.spawn = function (options) {
  if (options === null || typeof options !== "object") throw invalidArg("options", "of type object", options);
  if (typeof options.file !== "string") throw invalidArg("options.file", "of type string", options.file);
  var cp = this;
  var cmdFile = options.file;
  var all = Array.isArray(options.args) ? options.args.map(String) : [cmdFile];
  var cmdArgs = all.slice(1);
  var modes = stdioModes(options.stdio);
  cp.spawnfile = cmdFile;
  cp.spawnargs = [cmdFile].concat(cmdArgs);
  var outs = [null, null, null];
  // Each pipe's reader waits for a credit after every chunk: granted at once
  // while the stream takes more, else when it next asks to read — so a
  // paused stream stops the reads and the child blocks on a full pipe.
  var owed = [false, false, false];
  var grant = function (fd) {
    if (owed[fd] && cp._id !== null) {
      owed[fd] = false;
      h.childFlow(cp._id, fd, true);
    }
  };
  var reader = function (fd) {
    var r = new stream.Readable({ read: function () { grant(fd); } });
    r.on("close", function () { if (cp._id !== null) h.childFlow(cp._id, fd, false); });
    return r;
  };
  if (modes[1] === "pipe") outs[1] = cp.stdout = reader(1);
  if (modes[2] === "pipe") outs[2] = cp.stderr = reader(2);
  if (modes[0] === "pipe") {
    cp.stdin = new stream.Writable({
      write: function (chunk, enc, cb) {
        if (cp._id !== null) h.childWrite(cp._id, chunk);
        cb();
      },
      final: function (cb) {
        if (cp._id !== null) h.childEnd(cp._id);
        cb();
      }
    });
    cp.stdin.on("error", function () {});
  }
  cp.stdio = [cp.stdin, cp.stdout, cp.stderr];
  var open = (outs[1] ? 1 : 0) + (outs[2] ? 1 : 0);
  var exited = false, closed = false, heldExit = false;
  var maybeClose = function () {
    if (!exited || open > 0 || cp._ipc || closed) return;
    closed = true;
    // After the streams' own 'end' / 'close'.
    g.setImmediate(function () { cp.emit("close", cp.exitCode, cp.signalCode); });
  };
  var res = h.spawnAsync(cmdFile, cmdArgs, {
    cwd: options.cwd === undefined || options.cwd === null ? undefined : String(options.cwd),
    env: options.envPairs ? options.envPairs.map(function (kv) {
      var i = String(kv).indexOf("=");
      return i < 0 ? [String(kv), ""] : [String(kv).slice(0, i), String(kv).slice(i + 1)];
    }) : envPairs(options.env),
    stdio: modes,
    ipc: !!options._ipc,
    ipcSerialization: options._ipcSerialization
  }, function (kind, a, b) {
    if (kind === "data") {
      var s = outs[a];
      owed[a] = true;
      if (s && !s.destroyed) {
        if (s.push(b)) grant(a);
      } else {
        h.childFlow(cp._id, a, false);
      }
    } else if (kind === "end") {
      var t = outs[a];
      if (t && !t.destroyed) t.push(null);
      h.childFlow(cp._id, a, false);
      open--;
      maybeClose();
    } else if (kind === "message") {
      ipcMessage(cp, a);
    } else if (kind === "disconnect") {
      cp._ipcGone();
      // (An exit held for the channel: its messages came first.)
      if (heldExit) { heldExit = false; cp.emit("exit", cp.exitCode, cp.signalCode); }
      maybeClose();
    } else if (kind === "exit") {
      exited = true;
      cp.exitCode = a;
      cp.signalCode = b;
      if (cp._id !== null) h.childEnd(cp._id);
      if (cp._timer) g.clearTimeout(cp._timer);
      // The process's end and its IPC channel are read on different
      // threads: while the channel is open, 'exit' waits for its end (which
      // the child's exit brings), so every message the child sent before
      // exiting is dispatched first, as in Node.
      if (cp._ipc) heldExit = true;
      else cp.emit("exit", a, b);
      maybeClose();
    }
  });
  if (res.error) {
    var err = res.error;
    err.spawnargs = cmdArgs;
    cp._id = null;
    g.process.nextTick(function () {
      cp.emit("error", err);
      outs.forEach(function (s) { if (s) s.push(null); });
      cp.emit("close", err.errno, null);
    });
    return typeof err.errno === "number" && err.errno !== 0 ? err.errno : -1;
  }
  cp.pid = res.pid;
  cp._id = res.id;
  if (options._ipc) {
    cp._ipcAdvanced = options._ipcSerialization === "advanced";
    cp._ipc = true;
    cp._hadIpc = true;
    cp.connected = true;
    cp.channel = { ref: function () {}, unref: function () {} };
  }
  g.process.nextTick(function () { cp.emit("spawn"); });
  return 0;
};

function spawn(file, args, opts) {
  if (!Array.isArray(args)) { opts = args; args = []; }
  opts = Object.assign({}, opts);
  if (typeof file !== "string" || file.length === 0) throw invalidArg("file", "of type string", file);
  args = (args || []).map(String);
  var cmdFile = file, cmdArgs = args;
  if (opts.shell) {
    var sh = shellArgs([file].concat(args).join(" "), opts);
    cmdFile = sh.file; cmdArgs = sh.args;
  }
  var cp = new ChildProcess();
  var failed = cp.spawn({
    file: cmdFile, args: [cmdFile].concat(cmdArgs), cwd: opts.cwd, env: opts.env, stdio: opts.stdio,
    _ipc: opts._ipc, _ipcSerialization: opts._ipcSerialization
  });
  if (failed !== 0) return cp;
  if (opts.timeout > 0) {
    cp._timer = g.setTimeout(function () { cp.kill(opts.killSignal || "SIGTERM"); }, opts.timeout);
  }
  if (opts.signal) {
    var onAbort = function () {
      if (cp.kill(opts.killSignal || "SIGTERM")) {
        var ae = new Error("The operation was aborted");
        ae.name = "AbortError";
        ae.code = "ABORT_ERR";
        ae.cause = opts.signal.reason;
        cp.emit("error", ae);
      }
    };
    if (opts.signal.aborted) g.process.nextTick(onAbort);
    else opts.signal.addEventListener("abort", onAbort);
  }
  return cp;
}

// exec / execFile: spawn, collect the output, report (err, stdout, stderr).
function execFile(file, args, opts, cb) {
  if (typeof args === "function") { cb = args; args = []; opts = {}; }
  else if (!Array.isArray(args)) {
    if (typeof opts === "function") cb = opts;
    opts = args;
    args = [];
  }
  if (typeof opts === "function") { cb = opts; opts = {}; }
  opts = Object.assign({ encoding: "utf8", timeout: 0, maxBuffer: 1024 * 1024, killSignal: "SIGTERM" }, opts);
  var text = opts._cmd !== undefined ? opts._cmd : [file].concat(args || []).join(" ");
  var child = spawn(file, args || [], {
    cwd: opts.cwd, env: opts.env, shell: opts.shell, signal: opts.signal,
    timeout: opts.timeout, killSignal: opts.killSignal
  });
  var out = [], err = [], sizes = [0, 0], failure = null, finished = false;
  var collect = function (which, list) {
    return function (chunk) {
      var had = sizes[which];
      sizes[which] += chunk.length;
      if (sizes[which] > opts.maxBuffer) {
        // What fits is kept, as Node keeps it.
        if (had < opts.maxBuffer) list.push(chunk.subarray(0, opts.maxBuffer - had));
        if (!failure) {
          failure = new RangeError((which ? "stderr" : "stdout") + " maxBuffer length exceeded");
          failure.code = "ERR_CHILD_PROCESS_STDIO_MAXBUFFER";
          child.kill(opts.killSignal);
        }
        return;
      }
      list.push(chunk);
    };
  };
  if (child.stdout) child.stdout.on("data", collect(0, out));
  if (child.stderr) child.stderr.on("data", collect(1, err));
  var done = function (e, code, signal) {
    if (finished) return;
    finished = true;
    var so = decode(Buf.concat(out), opts.encoding);
    var se = decode(Buf.concat(err), opts.encoding);
    if (!e && failure) e = failure;
    if (!e && (code !== 0 || signal !== null)) {
      e = new Error("Command failed: " + text + "\n" + se);
      e.code = code;
      e.killed = child.killed;
      e.signal = signal;
    }
    if (e) {
      e.cmd = text;
      if (e.killed === undefined) e.killed = child.killed;
      if (e.signal === undefined) e.signal = signal === undefined ? null : signal;
    }
    if (typeof cb === "function") cb(e || null, so, se);
  };
  child.on("error", function (e) { done(e); });
  child.on("close", function (code, signal) { done(null, code, signal); });
  return child;
}
// fork: a kataan child running `modulePath`, with an IPC channel
// (src/host/child.rs: a local socket named in KATAAN_IPC).
function fork(modulePath, args = [], opts) {
  if (typeof modulePath !== "string" && !(modulePath instanceof URL)) throw invalidArg("modulePath", "of type string or an instance of URL", modulePath);
  if (modulePath instanceof URL) modulePath = lib.url && lib.url.fileURLToPath ? lib.url.fileURLToPath(modulePath) : decodeURIComponent(modulePath.pathname);
  if (!Array.isArray(args)) {
    if (args !== undefined && args !== null && typeof args !== "object") throw invalidArg("args", "an instance of Array", args);
    opts = args;
    args = [];
  }
  opts = Object.assign({}, opts);
  var stdio = opts.stdio;
  if (stdio === undefined) stdio = opts.silent ? ["pipe", "pipe", "pipe"] : ["inherit", "inherit", "inherit"];
  else if (typeof stdio === "string") stdio = [stdio, stdio, stdio];
  else stdio = stdio.filter(function (m) { return m !== "ipc"; });
  // Our own executable runs the module with `run`; another one (`node`)
  // is given the module directly — it gets no channel it understands.
  var serialization = opts.serialization === undefined ? "json" : opts.serialization;
  if (serialization !== "json" && serialization !== "advanced") {
    var se = new TypeError("The property 'options.serialization' must be one of: 'json', 'advanced'. Received " + (typeof serialization === "string" ? "'" + serialization + "'" : String(serialization)));
    se.code = "ERR_INVALID_ARG_VALUE";
    throw se;
  }
  var execPath = opts.execPath || g.process.execPath;
  var execArgv = opts.execArgv || g.process.execArgv || [];
  var argv = execArgv.concat(opts.execPath ? [] : ["run"], [modulePath], args.map(String));
  return spawn(execPath, argv, {
    cwd: opts.cwd, env: opts.env, signal: opts.signal, timeout: opts.timeout,
    killSignal: opts.killSignal, stdio: stdio, _ipc: true, _ipcSerialization: serialization
  });
}

function exec(command, opts, cb) {
  if (typeof opts === "function") { cb = opts; opts = {}; }
  opts = Object.assign({}, opts);
  var sh = shellArgs(String(command), opts);
  return execFile(sh.file, sh.args, Object.assign({}, opts, { shell: false, _cmd: String(command) }), cb);
}
function promised(f) {
  return function () {
    var args = Array.prototype.slice.call(arguments);
    var child;
    var p = new Promise(function (resolve, reject) {
      child = f.apply(null, args.concat([function (err, stdout, stderr) {
        if (err) { err.stdout = stdout; err.stderr = stderr; reject(err); }
        else resolve({ stdout: stdout, stderr: stderr });
      }]));
    });
    p.child = child;
    return p;
  };
}
var custom = Symbol.for("nodejs.util.promisify.custom");
Object.defineProperty(exec, custom, { value: promised(exec), configurable: true });
Object.defineProperty(execFile, custom, { value: promised(execFile), configurable: true });

lib.child_process = {
  ChildProcess: ChildProcess,
  spawn: spawn,
  spawnSync: spawnSync,
  exec: exec,
  execFile: execFile,
  execSync: execSync,
  execFileSync: execFileSync,
  fork: fork
};

// In a child `fork` started: `process.send`, `process.connected`,
// `process.disconnect()`, and its 'message' / 'disconnect' events. The
// channel keeps the program alive while `process` has 'message' listeners.
(function () {
  var proc = g.process;
  if (!proc || typeof h.ipcOpen !== "function") return;
  var id = h.ipcOpen(function (kind, text) {
    if (kind === "message") ipcMessage(proc, text);
    else if (kind === "disconnect") gone();
  });
  if (id === null || id === undefined) return;
  if (proc.env) {
    Object.defineProperty(proc, "_ipcAdvanced", { value: proc.env.KATAAN_IPC_SERIALIZATION === "advanced", configurable: true, writable: true });
    delete proc.env.KATAAN_IPC;
    delete proc.env.KATAAN_IPC_SERIALIZATION;
  }
  var open = true;
  var refed = false;
  var sync = function () {
    var want = open && proc.listenerCount("message") > 0;
    if (want !== refed) { refed = want; h.refSource(id, want); }
  };
  var gone = function () {
    if (!open) return;
    open = false;
    proc.connected = false;
    proc.channel = undefined;
    sync();
    proc.emit("disconnect");
  };
  var closing = false;
  proc.connected = true;
  proc.channel = {
    ref: function () { if (open && !refed) { refed = true; h.refSource(id, true); } },
    unref: function () { if (refed) { refed = false; h.refSource(id, false); } }
  };
  proc.send = function send(message, handle, options, callback) {
    if (typeof handle === "function") { callback = handle; handle = undefined; }
    else if (typeof options === "function") { callback = options; options = undefined; }
    return ipcSend(proc, id, message, callback);
  };
  proc.disconnect = function disconnect() {
    if (!open || closing) {
      proc.emit("error", ipcError("ERR_IPC_DISCONNECTED", "IPC channel is already disconnected"));
      return;
    }
    closing = true;
    proc.connected = false;
    h.ipcClose(id);
    g.process.nextTick(gone);
  };
  // A cluster worker sets node:cluster up before its program runs on.
  if (proc.env && proc.env.NODE_UNIQUE_ID !== undefined) {
    g.process.nextTick(function () { void lib.cluster; });
  }
  proc.on("newListener", function (ev) { if (ev === "message") g.process.nextTick(sync); });
  proc.on("removeListener", function (ev) { if (ev === "message") sync(); });
})();
})
