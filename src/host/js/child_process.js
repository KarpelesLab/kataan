// node:child_process — the synchronous forms (spawnSync, execSync,
// execFileSync) over one host primitive that runs a child to completion
// (ROADMAP §4.5). Unrestricted, like Node without --permission.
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

// exec / execFile: the child runs to completion (blocking), then the
// callback gets (err, stdout, stderr) on a later turn.
function deferredRun(file, args, opts, cb, text) {
  opts = Object.assign({ encoding: "utf8" }, opts);
  var ret = spawnSync(file, args, opts);
  var err = ret.error || null;
  if (!err && ret.status !== 0) {
    err = new Error("Command failed: " + text + (ret.stderr && ret.stderr.length ? "\n" + ret.stderr.toString() : ""));
    err.code = ret.status;
    err.killed = false;
    err.signal = ret.signal;
    err.cmd = text;
  }
  var run = typeof g.setImmediate === "function" ? g.setImmediate : function (f) { g.process.nextTick(f); };
  run(function () { if (typeof cb === "function") cb(err, ret.stdout, ret.stderr); });
  return { pid: ret.pid, stdout: null, stderr: null };
}
function exec(command, opts, cb) {
  if (typeof opts === "function") { cb = opts; opts = {}; }
  var sh = shellArgs(String(command), opts || {});
  return deferredRun(sh.file, sh.args, opts, cb, String(command));
}
function execFile(file, args, opts, cb) {
  if (typeof args === "function") { cb = args; args = []; opts = {}; }
  else if (!Array.isArray(args)) { cb = opts; opts = args; args = []; }
  if (typeof opts === "function") { cb = opts; opts = {}; }
  return deferredRun(file, args, opts, cb, [file].concat(args).join(" "));
}

lib.child_process = {
  spawnSync: spawnSync,
  execSync: execSync,
  execFileSync: execFileSync,
  spawn: unsupported("spawn"),
  exec: exec,
  execFile: execFile,
  fork: unsupported("fork")
};
})
