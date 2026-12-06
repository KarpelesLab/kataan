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

function unsupported(name) {
  return function () {
    var e = new Error("child_process." + name + "() is not supported by this runtime: use " + name + "Sync()");
    e.code = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
    throw e;
  };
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
ChildProcess.prototype.kill = function kill(sig) {
  if (this.pid === undefined || this.exitCode !== null || this.signalCode !== null) return false;
  if (sig === 0) return h.childKill(this.pid, 0);
  var ok = h.childKill(this.pid, sig === undefined ? "SIGTERM" : sig);
  if (ok) this.killed = true;
  return ok;
};
ChildProcess.prototype.ref = function ref() { if (this._id !== null) h.refSource(this._id, true); };
ChildProcess.prototype.unref = function unref() { if (this._id !== null) h.refSource(this._id, false); };
ChildProcess.prototype.disconnect = function disconnect() {};
if (Symbol.dispose) ChildProcess.prototype[Symbol.dispose] = function () { if (!this.killed) this.kill(); };

function invalidArg(name, expected, v) {
  var e = new TypeError('The "' + name + '" argument must be ' + expected + ". Received " + (v === null ? "null" : typeof v));
  e.code = "ERR_INVALID_ARG_TYPE";
  return e;
}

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
  var modes = stdioModes(opts.stdio);
  var cp = new ChildProcess();
  cp.spawnfile = cmdFile;
  cp.spawnargs = [cmdFile].concat(cmdArgs);
  var outs = [null, null, null];
  if (modes[1] === "pipe") outs[1] = cp.stdout = new stream.Readable({ read: function () {} });
  if (modes[2] === "pipe") outs[2] = cp.stderr = new stream.Readable({ read: function () {} });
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
  var exited = false;
  var maybeClose = function () {
    if (!exited || open > 0) return;
    // After the streams' own 'end' / 'close'.
    g.setImmediate(function () { cp.emit("close", cp.exitCode, cp.signalCode); });
  };
  var res = h.spawnAsync(cmdFile, cmdArgs, {
    cwd: opts.cwd === undefined || opts.cwd === null ? undefined : String(opts.cwd),
    env: envPairs(opts.env),
    stdio: modes
  }, function (kind, a, b) {
    if (kind === "data") {
      var s = outs[a];
      if (s && !s.destroyed) s.push(b);
    } else if (kind === "end") {
      var t = outs[a];
      if (t && !t.destroyed) t.push(null);
      open--;
      maybeClose();
    } else if (kind === "exit") {
      exited = true;
      cp.exitCode = a;
      cp.signalCode = b;
      if (cp._id !== null) h.childEnd(cp._id);
      if (cp._timer) g.clearTimeout(cp._timer);
      cp.emit("exit", a, b);
      maybeClose();
    }
  });
  if (res.error) {
    var err = res.error;
    err.spawnargs = args;
    cp._id = null;
    g.process.nextTick(function () {
      cp.emit("error", err);
      outs.forEach(function (s) { if (s) s.push(null); });
      cp.emit("close", err.errno, null);
    });
    return cp;
  }
  cp.pid = res.pid;
  cp._id = res.id;
  g.process.nextTick(function () { cp.emit("spawn"); });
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
  fork: unsupported("fork")
};
})
