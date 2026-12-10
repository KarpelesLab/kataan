// node:cluster (ROADMAP §4.5) over child_process.fork and its IPC channel.
// The primary forks workers (`NODE_UNIQUE_ID` names each in its
// environment); the two sides talk through internal messages
// (`{ cmd: "NODE_CLUSTER", … }`, which child_process routes to
// 'internalMessage' rather than 'message').
//
// Shared servers: a worker's net.Server#listen (TCP, not `exclusive`)
// goes through `_getServer`. The primary binds each (address, port) once
// and distributes its connections round-robin (SCHED_RR) — but by
// proxying them to a private loopback listener of the worker rather than
// passing the socket itself, which std cannot do (src/host/cluster.rs has
// the details). `schedulingPolicy` is SCHED_RR whatever is set. UDP
// sockets, Unix-domain-socket servers and `exclusive: true` listens bind
// in the worker directly (so two workers cannot share one).
// Loaded on first use (and at startup in a worker).
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var proc = g.process;
var tick = function (f, a, b, c) { proc.nextTick(f, a, b, c); };
var SCHED_NONE = 1, SCHED_RR = 2;
var kWorker = Symbol.for("kataan.clusterWorker");

function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
function internal(msg) {
  msg.cmd = "NODE_CLUSTER";
  return msg;
}

// ------------------------------------------------------------ Worker
// The primary's handle on a worker, or (in a worker) `cluster.worker`.
function Worker(options) {
  if (!(this instanceof Worker)) return new Worker(options);
  EE.call(this);
  if (options === null || typeof options !== "object") options = {};
  this.exitedAfterDisconnect = undefined;
  this.state = options.state || "none";
  this.id = options.id | 0;
  if (options.process) {
    this.process = options.process;
    var self = this;
    this.process.on("error", function (e) { self.emit("error", e); });
    this.process.on("message", function (m, handle) { self.emit("message", m, handle); });
  }
}
inherit(Worker, EE);
Worker.prototype.send = function () {
  return this.process.send.apply(this.process, arguments);
};
Worker.prototype.isDead = function () {
  return this.process.exitCode != null || this.process.signalCode != null;
};
Worker.prototype.isConnected = function () {
  return this.process.connected;
};

var cluster = new EE();
cluster.isWorker = proc.env.NODE_UNIQUE_ID !== undefined || !!lib[kWorker];
cluster.isMaster = cluster.isPrimary = !cluster.isWorker;
cluster.Worker = Worker;

if (cluster.isPrimary) setupPrimary();
else setupWorker();

// ------------------------------------------------------------ primary
function setupPrimary() {
  var ids = 0;
  var initialized = false;
  // Shared servers by key: { id, address, entries: [{ worker, port, token }], next }.
  var handles = Object.create(null);

  cluster.SCHED_NONE = SCHED_NONE;
  cluster.SCHED_RR = SCHED_RR;
  cluster.schedulingPolicy = SCHED_RR;
  cluster.settings = {};
  cluster.workers = {};

  cluster.setupPrimary = cluster.setupMaster = function (options) {
    var settings = Object.assign({
      args: proc.argv.slice(2),
      exec: proc.argv[1],
      execArgv: proc.execArgv,
      silent: false
    }, cluster.settings, options);
    cluster.settings = settings;
    if (initialized) {
      cluster.emit("setup", settings);
      return;
    }
    initialized = true;
    if (typeof settings.schedulingPolicy === "number") cluster.schedulingPolicy = settings.schedulingPolicy;
    tick(function () { cluster.emit("setup", settings); });
  };

  function removeWorker(worker) {
    delete cluster.workers[worker.id];
  }
  // Drops `worker` from every shared server, closing those left empty.
  function releaseAll(worker) {
    for (var key in handles) release(key, worker);
  }
  function release(key, worker) {
    var hd = handles[key];
    if (!hd) return;
    hd.entries = hd.entries.filter(function (e) { return e.worker !== worker; });
    if (hd.entries.length === 0) {
      delete handles[key];
      h.netServerClose(hd.id);
    }
  }
  function errorFields(e) {
    return { code: e.code, errno: e.errno, syscall: e.syscall, message: e.message, address: e.address, port: e.port };
  }
  function queryServer(worker, msg) {
    var key = msg.address + ":" + msg.port + ":" + msg.addressType;
    var hd = handles[key];
    if (!hd) {
      var res = h.netListen(msg.address || "", msg.port | 0, function (kind, aid) {
        if (kind === "close") return;
        var cur = handles[key];
        if (!cur || cur.entries.length === 0) { h.netDiscard(aid); return; }
        var e = cur.entries[cur.next++ % cur.entries.length];
        h.clusterForward(aid, e.port, e.token);
      });
      if (res.error) {
        worker.send(internal({ act: "queryReply", seq: msg.seq, error: errorFields(res.error) }));
        return;
      }
      hd = handles[key] = {
        id: res.id,
        address: { address: res.address, family: res.family, port: res.port },
        entries: [],
        next: 0
      };
    }
    hd.entries.push({ worker: worker, port: msg.privatePort, token: msg.token });
    worker.send(internal({ act: "queryReply", seq: msg.seq, key: key, address: hd.address }));
  }
  function onInternal(worker, msg) {
    if (!msg || msg.cmd !== "NODE_CLUSTER") return;
    switch (msg.act) {
      case "online":
        worker.state = "online";
        worker.emit("online");
        cluster.emit("online", worker);
        break;
      case "queryServer":
        queryServer(worker, msg);
        break;
      case "listening":
        var info = { addressType: msg.addressType, address: msg.address, port: msg.port, fd: undefined };
        worker.state = "listening";
        worker.emit("listening", info);
        cluster.emit("listening", worker, info);
        break;
      case "close":
        release(msg.key, worker);
        break;
      case "exitedAfterDisconnect":
        worker.exitedAfterDisconnect = true;
        break;
    }
  }

  cluster.fork = function (env) {
    cluster.setupPrimary();
    var settings = cluster.settings;
    var id = ++ids;
    var workerEnv = Object.assign({}, proc.env, env, { NODE_UNIQUE_ID: String(id) });
    var child = lib.child_process.fork(settings.exec, settings.args, {
      cwd: settings.cwd,
      env: workerEnv,
      execArgv: settings.execArgv,
      execPath: settings.execPath,
      serialization: settings.serialization,
      silent: settings.silent,
      stdio: settings.stdio,
      windowsHide: settings.windowsHide
    });
    var worker = new Worker({ id: id, process: child });
    child.on("internalMessage", function (msg) { onInternal(worker, msg); });
    worker.on("message", function (m, handle) { cluster.emit("message", worker, m, handle); });
    child.once("exit", function (code, signal) {
      worker.state = "dead";
      if (!worker.isConnected()) removeWorker(worker);
      releaseAll(worker);
      if (worker.exitedAfterDisconnect === undefined) worker.exitedAfterDisconnect = false;
      worker.emit("exit", code, signal);
      cluster.emit("exit", worker, code, signal);
    });
    child.once("disconnect", function () {
      if (worker.state !== "dead") worker.state = "disconnected";
      if (worker.exitedAfterDisconnect === undefined) worker.exitedAfterDisconnect = false;
      releaseAll(worker);
      if (worker.isDead()) removeWorker(worker);
      worker.emit("disconnect");
      cluster.emit("disconnect", worker);
    });
    cluster.workers[id] = worker;
    tick(function () { cluster.emit("fork", worker); });
    return worker;
  };

  Worker.prototype.disconnect = function () {
    this.exitedAfterDisconnect = true;
    if (this.isConnected()) this.send(internal({ act: "disconnect" }));
    releaseAll(this);
    return this;
  };
  Worker.prototype.kill = function () { return this.destroy.apply(this, arguments); };
  Worker.prototype.destroy = function (signal) {
    var child = this.process;
    signal = signal || "SIGTERM";
    // (The channel goes first, but not as a disconnect() would: the exit
    // does not count as after a disconnect.)
    if (this.isConnected()) {
      child.once("disconnect", function () { child.kill(signal); });
      child.disconnect();
      return;
    }
    child.kill(signal);
  };

  cluster.disconnect = function (cb) {
    var ws = Object.keys(cluster.workers).map(function (k) { return cluster.workers[k]; });
    var pending = 0;
    ws.forEach(function (w) {
      if (!w.isConnected()) return;
      pending++;
      w.once("disconnect", function () {
        if (--pending === 0 && typeof cb === "function") cb();
      });
      w.disconnect();
    });
    if (pending === 0 && typeof cb === "function") tick(cb);
  };
}

// ------------------------------------------------------------ worker
function setupWorker() {
  lib[kWorker] = true;
  var id = Number(proc.env.NODE_UNIQUE_ID);
  delete proc.env.NODE_UNIQUE_ID;
  var worker = new Worker({ id: id, process: proc, state: "online" });
  cluster.worker = worker;
  var seq = 0;
  var pending = Object.create(null);
  // This worker's shared servers by key: the Server objects.
  var servers = Object.create(null);

  proc.on("internalMessage", function (msg) {
    if (!msg || msg.cmd !== "NODE_CLUSTER") return;
    if (msg.act === "queryReply") {
      var cb = pending[msg.seq];
      delete pending[msg.seq];
      if (cb) cb(msg);
    } else if (msg.act === "disconnect") {
      disconnect(true);
    }
  });
  function send(msg) {
    if (proc.connected) proc.send(internal(msg));
  }

  // The listen of a shared server (net.js): binds a private listener and
  // asks the primary for the shared port; `cb(err, info)` with the
  // listener's id and the shared address.
  cluster._getServer = function _getServer(server, options, cb) {
    var res = h.clusterWorkerListen(server._onNative.bind(server));
    if (res.error) { tick(cb, new Error(res.error)); return; }
    var n = ++seq;
    pending[n] = function (reply) {
      if (reply.error) {
        h.netServerClose(res.id);
        // (As Node's worker reports it: the primary's bind failed.)
        var f = reply.error;
        var where = options.address === null || options.address === undefined ? "null" : options.address;
        var e = new Error("bind " + f.code + " " + where + ":" + options.port);
        e.errno = f.errno;
        e.code = f.code;
        e.syscall = "bind";
        e.address = options.address === null || options.address === undefined ? null : options.address;
        e.port = options.port;
        cb(e);
        return;
      }
      servers[reply.key] = server;
      cb(null, { id: res.id, key: reply.key, address: reply.address });
      var a = reply.address;
      send({ act: "listening", addressType: a.family === "IPv6" ? 6 : 4, address: options.address || null, port: a.port });
    };
    send({
      act: "queryServer", seq: n, address: options.address, port: options.port,
      addressType: options.addressType, privatePort: res.port, token: res.token
    });
  };
  // A shared server closed (net.js).
  Object.defineProperty(cluster, "_release", { configurable: true, writable: true, value: function _release(key) {
    delete servers[key];
    send({ act: "close", key: key });
  } });
  cluster._setupWorker = function _setupWorker() {};

  // Closes the shared servers, then the channel (which ends the worker
  // once nothing else holds it).
  function disconnect(fromPrimary) {
    worker.exitedAfterDisconnect = true;
    if (!fromPrimary) send({ act: "exitedAfterDisconnect" });
    var keys = Object.keys(servers);
    var left = keys.length;
    var done = function () {
      if (proc.connected) proc.disconnect();
    };
    if (left === 0) { done(); return; }
    keys.forEach(function (k) {
      var srv = servers[k];
      srv.close(function () { if (--left === 0) done(); });
    });
  }
  Worker.prototype.disconnect = function () {
    if (this === worker) disconnect(false);
    return this;
  };
  Worker.prototype.destroy = Worker.prototype.kill = function () {
    if (this !== worker) return;
    worker.exitedAfterDisconnect = true;
    if (!proc.connected) { proc.exit(0); return; }
    proc.once("disconnect", function () { proc.exit(0); });
    disconnect(false);
  };
  proc.once("disconnect", function () {
    worker.state = "disconnected";
    worker.emit("disconnect");
    // The primary went away (or let go): the worker ends, as in Node.
    if (!worker.exitedAfterDisconnect) proc.exit(0);
  });
  send({ act: "online" });
}

return cluster;
})
