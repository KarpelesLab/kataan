// node:net (ROADMAP §4.5): TCP sockets and servers over the native
// connections of src/host/net.rs. A Socket is a Duplex whose reads are
// paced by credits (a paused socket stops the reader thread, and TCP flow
// control pushes back on the peer) and whose writes are held while the
// native queue is over its high-water mark. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var stream = lib.stream;
var Duplex = stream.Duplex;
var tick = function (f, a, b, c) { g.process.nextTick(f, a, b, c); };

// The diagnostics channels Node's net publishes to: `net.client.socket`,
// `net.server.socket` and the `net.server.listen` tracing channel. (Nothing
// can listen before node:diagnostics_channel has loaded: until then the
// registry still holds its lazy getter, and nothing is looked up.)
var channels = null;
function channel(name) {
  if (channels === null) {
    var d = Object.getOwnPropertyDescriptor(lib, "diagnostics_channel");
    if (!d || !("value" in d)) return null;
    var dc = d.value;
    channels = {};
    ["net.client.socket", "net.server.socket", "tracing:net.server.listen:asyncStart",
      "tracing:net.server.listen:asyncEnd", "tracing:net.server.listen:error"].forEach(function (n) {
      channels[n] = dc.channel(n);
    });
  }
  var ch = channels[name];
  return ch.hasSubscribers ? ch : null;
}
function publish(name, msg) {
  var ch = channel(name);
  if (ch !== null) ch.publish(msg());
}

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
function describe(v) {
  if (v === null) return "null";
  if (typeof v === "string") return "type string ('" + v + "')";
  if (typeof v === "number") return "type number (" + v + ")";
  return "type " + typeof v;
}

// ------------------------------------------------------------ addresses
var V4_PART = /^(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])$/;
function isIPv4(s) {
  if (typeof s !== "string") return false;
  var parts = s.split(".");
  if (parts.length !== 4) return false;
  for (var i = 0; i < 4; i++) if (!V4_PART.test(parts[i])) return false;
  return true;
}
var HEX_GROUP = /^[0-9a-fA-F]{1,4}$/;
function isIPv6(s) {
  if (typeof s !== "string" || s.length === 0) return false;
  var pct = s.indexOf("%");
  if (pct >= 0) {
    if (!/^[0-9a-zA-Z\-.:]+$/.test(s.slice(pct + 1))) return false;
    s = s.slice(0, pct);
  }
  var halves = s.split("::");
  if (halves.length > 2) return false;
  var head = halves[0] === "" ? [] : halves[0].split(":");
  var tail = halves.length === 2 && halves[1] !== "" ? halves[1].split(":") : [];
  // (An embedded IPv4 address may only end the address.)
  var last = halves.length === 2 ? tail : head;
  var count = 0;
  var groups = head.concat(tail);
  for (var i = 0; i < groups.length; i++) {
    var p = groups[i];
    if (last.length && p === last[last.length - 1] && i === groups.length - 1 && isIPv4(p)) { count += 2; continue; }
    if (!HEX_GROUP.test(p)) return false;
    count++;
  }
  return halves.length === 2 ? count <= 7 : count === 8;
}
function isIP(s) { return isIPv4(s) ? 4 : isIPv6(s) ? 6 : 0; }

function validatePort(port, name) {
  if (port === undefined || port === null) return 0;
  var n = typeof port === "number" ? port : typeof port === "string" && port.trim() !== "" ? Number(port) : NaN;
  if (typeof port !== "number" && typeof port !== "string" || !(n >= 0 && n <= 65535) || n % 1 !== 0) {
    throw codeError(RangeError, (name || "Port") + " should be >= 0 and < 65536. Received " + describe(port) + ".", "ERR_SOCKET_BAD_PORT");
  }
  return n;
}

// ------------------------------------------------------------ Socket
function Socket(options) {
  if (!(this instanceof Socket)) return new Socket(options);
  options = options || {};
  Duplex.call(this, {
    allowHalfOpen: !!options.allowHalfOpen,
    readableHighWaterMark: options.readableHighWaterMark,
    writableHighWaterMark: options.writableHighWaterMark,
    signal: options.signal
  });
  this.connecting = false;
  this._bytesRead = 0;
  this.server = null;
  this._server = null;
  this._id = null;
  this._hadError = false;
  this._owed = false;
  this._held = null;
  this._finalCb = null;
  this._bytesOut = 0;
  this._timeoutMs = 0;
  this._timer = null;
  this._unrefed = false;
  this._noDelay = options.noDelay !== undefined ? !!options.noDelay : null;
  this._sockname = null;
  this._peername = null;
  this._tlsOptions = null;
  if (options.signal) {
    var self = this, signal = options.signal;
    var onAbort = function () {
      var e = new Error("The operation was aborted");
      e.name = "AbortError";
      e.code = "ABORT_ERR";
      self.destroy(e);
    };
    if (signal.aborted) tick(onAbort);
    else signal.addEventListener("abort", onAbort, { once: true });
  }
}
inherit(Socket, Duplex);

// `close` carries whether the socket closed on an error.
Socket.prototype.emit = function emit(ev) {
  if (ev === "close" && arguments.length === 1) return Duplex.prototype.emit.call(this, "close", this._hadError);
  return Duplex.prototype.emit.apply(this, arguments);
};

Socket.prototype._onNative = function (kind, a, b) {
  switch (kind) {
    case "connect":
      // (A connection a cluster primary handed on keeps the client's
      // addresses, not those of the hand-off's leg.)
      if (!this._fixedEnds) {
        this._sockname = a;
        this._peername = b;
      }
      if (this._noDelay === false) h.netNoDelay(this._id, false);
      if (this.connecting) {
        this.connecting = false;
        this._active();
        this.emit("connect");
        this.emit("ready");
      }
      break;
    case "secure":
      if (this._onSecure) this._onSecure(a);
      break;
    case "session":
      if (this._onSession) this._onSession(a);
      break;
    case "handshakestart":
      if (this._onHandshakeStart) this._onHandshakeStart();
      break;
    case "data":
      this._bytesRead += a.length;
      this._active();
      this._owed = true;
      if (this.destroyed) h.netFlow(this._id, false);
      else if (this.push(a)) this._grant();
      break;
    case "end":
      if (!this.destroyed) this.push(null);
      break;
    case "drain":
      var cb = this._held;
      this._held = null;
      if (cb) cb();
      break;
    case "finish":
      var f = this._finalCb;
      this._finalCb = null;
      if (f) f();
      break;
    case "error":
      if (this.destroyed) break;
      this.connecting = false;
      this._hadError = true;
      if (this._onPreSecureError && this._onPreSecureError(a)) break;
      this.destroy(a);
      break;
    case "close":
      if (!this.destroyed) this.destroy();
      break;
  }
};

// Lets the reader thread read its next chunk, if it waits for that.
Socket.prototype._grant = function () {
  if (this._owed && this._id !== null) {
    this._owed = false;
    h.netFlow(this._id, true);
  }
};
Socket.prototype._read = function (n) { this._grant(); };
Socket.prototype._write = function (chunk, enc, cb) {
  if (this._id === null) {
    cb(codeError(Error, "This socket is closed", "ERR_SOCKET_CLOSED"));
    return;
  }
  this._bytesOut += chunk.length;
  this._active();
  if (h.netWrite(this._id, chunk)) cb();
  else this._held = cb;
};
Socket.prototype._final = function (cb) {
  if (this._id === null) { cb(); return; }
  this._finalCb = cb;
  h.netShutdown(this._id);
};
Socket.prototype._destroy = function (err, cb) {
  this._clearTimer();
  this.connecting = false;
  if (err) this._hadError = true;
  if (this._id !== null) h.netDestroy(this._id);
  cb(err);
};

Socket.prototype._startNative = function (host, port) {
  this._id = h.netConnect(host, port, this._tlsOptions, this._onNative.bind(this));
  if (this._unrefed) h.refSource(this._id, false);
};

Socket.prototype.connect = function () {
  var args = normalizeArgs(arguments);
  var opts = args[0], cb = args[1];
  if (this.destroyed) {
    this._readableState.destroyed = this._writableState.destroyed = false;
  }
  if (opts.path !== undefined && opts.path !== null) return this._connectPath(opts, cb);
  var port = validatePort(opts.port);
  if (opts.port === undefined || opts.port === null) {
    throw codeError(TypeError, 'The "options.port" property must be one of type number or string. Received ' + describe(opts.port), "ERR_INVALID_ARG_TYPE");
  }
  var host = opts.host || "localhost";
  if (typeof opts.timeout === "number") this.setTimeout(opts.timeout);
  if (opts.noDelay !== undefined) this._noDelay = !!opts.noDelay;
  if (typeof cb === "function") this.once(this._connectEvent || "connect", cb);
  this.connecting = true;
  this._host = host;
  this._startNative(host, port);
  return this;
};

// A Unix-domain socket client (`connect(path)` / `connect({ path })`).
Socket.prototype._connectPath = function (opts, cb) {
  var p = opts.path;
  if (typeof p !== "string") {
    throw codeError(TypeError, 'The "options.path" property must be of type string. Received ' + describe(p), "ERR_INVALID_ARG_TYPE");
  }
  pipesSupported("sockets");
  if (typeof opts.timeout === "number") this.setTimeout(opts.timeout);
  if (typeof cb === "function") this.once(this._connectEvent || "connect", cb);
  this.connecting = true;
  this._pipe = true;
  this._id = h.netConnectPath(p, this._onNative.bind(this));
  if (this._unrefed) h.refSource(this._id, false);
  return this;
};

// Unix-domain sockets exist on Unix only: Windows named pipes would need OS
// bindings std does not expose.
function pipesSupported(what) {
  if (!h.netHasPipes()) {
    throw codeError(Error, "kataan: IPC (named-pipe) " + what + " are not supported on Windows", "ERR_NOT_SUPPORTED");
  }
}

Socket.prototype._clearTimer = function () {
  if (this._timer) { g.clearTimeout(this._timer); this._timer = null; }
};
Socket.prototype._armTimer = function () {
  var self = this;
  this._timer = g.setTimeout(function () {
    self._timer = null;
    self.emit("timeout");
  }, this._timeoutMs);
  if (this._timer && typeof this._timer.unref === "function") this._timer.unref();
};
// Activity restarts the idle timer.
Socket.prototype._active = function () {
  if (!this._timer) return;
  if (typeof this._timer.refresh === "function") this._timer.refresh();
  else { this._clearTimer(); this._armTimer(); }
};
Socket.prototype.setTimeout = function setStreamTimeout(ms, cb) {
  if (typeof ms !== "number" || !(ms >= 0)) {
    throw codeError(RangeError, 'The value of "msecs" is out of range. It must be a non-negative finite number. Received ' + String(ms), "ERR_OUT_OF_RANGE");
  }
  this._clearTimer();
  this._timeoutMs = ms;
  this.timeout = ms;
  if (typeof cb === "function") {
    if (ms === 0) this.removeListener("timeout", cb);
    else this.once("timeout", cb);
  }
  if (ms > 0 && !this.destroyed) this._armTimer();
  return this;
};
Socket.prototype.setNoDelay = function (on) {
  on = on === undefined ? true : !!on;
  this._noDelay = on;
  if (this._id !== null && !this.connecting) h.netNoDelay(this._id, on);
  return this;
};
// (std offers no SO_KEEPALIVE setter: accepted, not applied.)
Socket.prototype.setKeepAlive = function (enable, initialDelay) { return this; };
Socket.prototype.address = function () {
  var a = this._sockname;
  return a ? { address: a.address, family: a.family, port: a.port } : {};
};
Socket.prototype.ref = function () {
  this._unrefed = false;
  if (this._id !== null) h.refSource(this._id, true);
  return this;
};
Socket.prototype.unref = function () {
  this._unrefed = true;
  if (this._id !== null) h.refSource(this._id, false);
  return this;
};
Socket.prototype.resetAndDestroy = function () { return this.destroy(); };
Socket.prototype.destroySoon = function () {
  if (this.writable) this.end();
  if (this.writableFinished) this.destroy();
  else this.once("finish", this.destroy);
};
// (Node's own stream methods, which here are the stream's.)
Socket.prototype.end = function (data, encoding, callback) { return Duplex.prototype.end.apply(this, arguments); };
Socket.prototype.pause = function () { return Duplex.prototype.pause.call(this); };
Socket.prototype.resume = function () { return Duplex.prototype.resume.call(this); };
Socket.prototype.read = function (n) { return Duplex.prototype.read.apply(this, arguments); };
// (Its address and byte counts enumerate, as Node's.)
function getter(name, fn, enumerable) {
  Object.defineProperty(Socket.prototype, name, { get: fn, configurable: true, enumerable: !!enumerable });
}
getter("remoteAddress", function () { return this._peername ? this._peername.address : undefined; }, true);
getter("remoteFamily", function () { return this._peername ? this._peername.family : undefined; }, true);
getter("remotePort", function () { return this._peername ? this._peername.port : undefined; }, true);
getter("localAddress", function () { return this._sockname ? this._sockname.address : undefined; }, true);
getter("localFamily", function () { return this._sockname ? this._sockname.family : undefined; }, true);
getter("localPort", function () { return this._sockname ? this._sockname.port : undefined; }, true);
getter("pending", function () { return this._id === null || this.connecting; });
getter("bufferSize", function () { return this._id !== null ? this.writableLength : undefined; });
getter("bytesRead", function () { return this._bytesRead; }, true);
getter("bytesWritten", function () {
  var n = this._bytesOut, q = this._writableState.queue;
  for (var i = 0; i < q.length; i++) n += typeof q[i].chunk === "string" ? globalThis.Buffer.byteLength(q[i].chunk, q[i].encoding) : q[i].chunk.length;
  return n;
}, true);
getter("readyState", function () {
  if (this.connecting) return "opening";
  if (this.readable && this.writable) return "open";
  if (this.readable) return "readOnly";
  if (this.writable) return "writeOnly";
  return "closed";
});

// (options, cb) | (port, host, cb) | (path, cb)
function normalizeArgs(args) {
  var opts = {}, cb = null;
  if (args.length === 0) return [opts, cb];
  var a0 = args[0];
  if (a0 !== null && typeof a0 === "object") opts = Object.assign({}, a0);
  else if (typeof a0 === "string" && isNaN(Number(a0))) opts.path = a0;
  else {
    opts.port = a0;
    if (args.length > 1 && typeof args[1] === "string") opts.host = args[1];
  }
  var last = args[args.length - 1];
  if (typeof last === "function") cb = last;
  return [opts, cb];
}

function connect() {
  var args = normalizeArgs(arguments);
  var opts = args[0];
  var s = new Socket(opts);
  publish("net.client.socket", function () { return { socket: s }; });
  return s.connect(opts, args[1]);
}

// ------------------------------------------------------------ Server
function Server(options, listener) {
  if (!(this instanceof Server)) return new Server(options, listener);
  EE.call(this);
  if (typeof options === "function") { listener = options; options = {}; }
  options = options || {};
  this.allowHalfOpen = !!options.allowHalfOpen;
  this.pauseOnConnect = !!options.pauseOnConnect;
  this.noDelay = options.noDelay;
  this.maxConnections = undefined;
  this._listening = false;
  this._id = null;
  this._address = null;
  this._connections = 0;
  this._native = false;
  this._closing = false;
  this._unrefed = false;
  if (typeof listener === "function") this.on("connection", listener);
}
inherit(Server, EE);
Object.defineProperty(Server.prototype, "listening", {
  configurable: true, enumerable: true,
  get: function () { return !!this._listening; }
});
// A rejected `connection` handler (with captureRejections) ends its socket.
Server.prototype[Symbol.for("nodejs.rejection")] = function (err, event, sock) {
  if (event === "connection") sock.destroy(err);
  else this.emit("error", err);
};

Server.prototype.listen = function () {
  var args = Array.prototype.slice.call(arguments);
  var cb = typeof args[args.length - 1] === "function" ? args.pop() : null;
  var opts = {};
  var a0 = args[0];
  if (a0 !== null && typeof a0 === "object") opts = a0;
  else if (typeof a0 === "string" && isNaN(Number(a0))) opts.path = a0;
  else {
    opts.port = a0;
    if (typeof args[1] === "string") opts.host = args[1];
    var bl = typeof args[1] === "number" ? args[1] : args[2];
    if (typeof bl === "number") opts.backlog = bl;
  }
  if (this.listening) {
    throw codeError(Error, "Listen method has been called more than once without closing.", "ERR_SERVER_ALREADY_LISTEN");
  }
  var self = this;
  publish("tracing:net.server.listen:asyncStart", function () { return { server: self, options: opts }; });
  if (opts.path !== undefined && opts.path !== null) return this._listenPath(String(opts.path), cb);
  var port = validatePort(opts.port, "options.port");
  if (cb) this.once("listening", cb);
  var cw = !opts.exclusive && clusterWorker();
  if (cw) return this._listenShared(cw, opts.host ? String(opts.host) : null, port);
  var res = h.netListen(opts.host ? String(opts.host) : "", port, this._onNative.bind(this));
  // (As in Node, a listen on a host name binds once the name is looked up,
  // so it reports later; one on no host binds and reports at once.)
  var later = !!opts.host;
  if (res.error) {
    var failed = function () {
      publish("tracing:net.server.listen:error", function () { return { server: self, error: res.error }; });
    };
    if (!later) failed();
    tick(function () {
      if (later) failed();
      self.emit("error", res.error);
    });
    return this;
  }
  var bound = function () {
    publish("tracing:net.server.listen:asyncEnd", function () { return { server: self }; });
  };
  if (!later) bound();
  this._id = res.id;
  this._native = true;
  this._address = { address: res.address, family: res.family, port: res.port };
  this._listening = true;
  if (this._unrefed) h.refSource(this._id, false);
  tick(function () {
    if (later) bound();
    if (self.listening) self.emit("listening");
  });
  return this;
};

// node:cluster, when this process is one of its workers.
var kClusterWorker = Symbol.for("kataan.clusterWorker");
function clusterWorker() {
  var p = g.process;
  if (!lib[kClusterWorker] && !(p && p.env && p.env.NODE_UNIQUE_ID !== undefined)) return null;
  var c = lib.cluster;
  return c && c.isWorker ? c : null;
}
// A cluster worker's listen: the primary holds the port and hands this
// server its share of the connections (src/host/js/cluster.js).
Server.prototype._listenShared = function (cw, host, port) {
  var self = this;
  this._pendingShared = true;
  var type = host && isIPv6(host) ? 6 : 4;
  cw._getServer(this, { address: host, port: port, addressType: type }, function (err, info) {
    self._pendingShared = false;
    if (err) { self.emit("error", err); return; }
    if (self._closing) {
      h.netServerClose(info.id);
      cw._release(info.key);
      return;
    }
    self._id = info.id;
    self._native = true;
    self._cluster = { worker: cw, key: info.key };
    self._address = info.address;
    self._listening = true;
    if (self._unrefed) h.refSource(self._id, false);
    self.emit("listening");
  });
  return this;
};

// A Unix-domain socket server on `p`; `address()` is then the path.
Server.prototype._listenPath = function (p, cb) {
  pipesSupported("servers");
  if (cb) this.once("listening", cb);
  var res = h.netListenPath(p, this._onNative.bind(this));
  var self = this;
  if (res.error) {
    tick(function () { self.emit("error", res.error); });
    return this;
  }
  this._id = res.id;
  this._native = true;
  this._address = p;
  this._listening = true;
  if (this._unrefed) h.refSource(this._id, false);
  tick(function () { if (self.listening) self.emit("listening"); });
  return this;
};

// The Socket for accepted connection `aid` (tls.Server makes a TLSSocket).
Server.prototype._adopt = function (aid, local, remote) {
  var s = new Socket({ allowHalfOpen: this.allowHalfOpen });
  s._sockname = local;
  s._peername = remote;
  s._id = h.netStart(aid, null, s._onNative.bind(s));
  if (this.noDelay === false) s.setNoDelay(false);
  return s;
};

Server.prototype._onNative = function (kind, aid, local, remote) {
  if (kind === "close") {
    this._native = false;
    this._maybeClosed();
    return;
  }
  if (!this.listening || (this.maxConnections !== undefined && this._connections >= this.maxConnections)) {
    h.netDiscard(aid);
    return;
  }
  var s = this._adopt(aid, local, remote);
  if (!s) return;
  if (this._cluster) {
    s._sockname = local;
    s._peername = remote;
    s._fixedEnds = true;
  }
  var self = this;
  s.server = s._server = this;
  this._connections++;
  s.once("close", function () {
    self._connections--;
    self._maybeClosed();
  });
  if (this.pauseOnConnect) s.pause();
  this.emit("connection", s);
  publish("net.server.socket", function () { return { socket: s }; });
};

Server.prototype._maybeClosed = function () {
  if (!this._closing || this.listening || this._native || this._connections > 0) return;
  this._closing = false;
  var self = this;
  tick(function () { self.emit("close"); });
};

Server.prototype.close = function (cb) {
  if (typeof cb === "function") {
    if (!this.listening) {
      this.once("close", function () { cb(codeError(Error, "Server is not running.", "ERR_SERVER_NOT_RUNNING")); });
    } else {
      this.once("close", cb);
    }
  }
  if (this.listening && this._id !== null) h.netServerClose(this._id);
  if (this._cluster) {
    this._cluster.worker._release(this._cluster.key);
    this._cluster = null;
  }
  this._listening = false;
  this._closing = true;
  this._maybeClosed();
  return this;
};
Server.prototype.address = function () {
  if (!this.listening || !this._address) return null;
  if (typeof this._address === "string") return this._address;
  return { address: this._address.address, family: this._address.family, port: this._address.port };
};
Server.prototype.getConnections = function (cb) {
  var n = this._connections;
  if (typeof cb === "function") tick(cb, null, n);
  return this;
};
Server.prototype.ref = function () {
  this._unrefed = false;
  if (this._native) h.refSource(this._id, true);
  return this;
};
Server.prototype.unref = function () {
  this._unrefed = true;
  if (this._native) h.refSource(this._id, false);
  return this;
};
if (Symbol.asyncDispose) {
  Server.prototype[Symbol.asyncDispose] = async function () {
    var self = this;
    return new Promise(function (resolve) { if (!self.listening) resolve(); else self.close(function () { resolve(); }); });
  };
}

function createServer(options, listener) { return new Server(options, listener); }

// ------------------------------------------------------------ SocketAddress / BlockList
var kAddr = Symbol("kataan.socketAddress");
class SocketAddress {
  constructor(options = undefined) {
    options = options || {};
    var family = String(options.family || "ipv4").toLowerCase();
    this[kAddr] = {
      address: options.address !== undefined ? String(options.address) : family === "ipv6" ? "::" : "127.0.0.1",
      port: options.port !== undefined ? validatePort(options.port) : 0,
      family: family,
      flowlabel: options.flowlabel | 0
    };
  }
  get address() { return this[kAddr].address; }
  get port() { return this[kAddr].port; }
  get family() { return this[kAddr].family; }
  get flowlabel() { return this[kAddr].flowlabel; }
  toJSON() {
    var a = this[kAddr];
    return { address: a.address, port: a.port, family: a.family, flowlabel: a.flowlabel };
  }
  [Symbol.for("nodejs.util.inspect.custom")](depth, options) {
    var inspect = arguments[2];
    if (depth < 0) return this;
    return "SocketAddress " + (typeof inspect === "function" ? inspect(this.toJSON(), options) : JSON.stringify(this.toJSON()));
  }
  static isSocketAddress(value) { return value !== null && typeof value === "object" && kAddr in value; }
  // `host:port`, `[v6]:port` or a bare address; undefined when unparsable.
  static parse(input) {
    if (typeof input !== "string") throw codeError(TypeError, 'The "input" argument must be of type string. Received ' + describe(input), "ERR_INVALID_ARG_TYPE");
    var m = /^\[([^\]]+)\](?::(\d+))?$/.exec(input) || /^([^:]+)(?::(\d+))?$/.exec(input);
    var host = m ? m[1] : input;
    var fam = isIP(host);
    if (!fam) return undefined;
    try {
      return new SocketAddress({ address: host, port: m && m[2] !== undefined ? Number(m[2]) : 0, family: fam === 6 ? "ipv6" : "ipv4" });
    } catch (e) {
      return undefined;
    }
  }
}

function v4Number(a) {
  var p = a.split(".");
  return ((+p[0] << 24) >>> 0) + (+p[1] << 16) + (+p[2] << 8) + +p[3];
}
class BlockList {
  constructor() { this._rules = []; }
  static isBlockList(value) { return value instanceof BlockList; }
  addAddress(address, family = undefined) {
    this._rules.push({ kind: "address", address: String(address), family: family || (isIPv6(address) ? "ipv6" : "ipv4") });
  }
  addRange(start, end, family = undefined) {
    this._rules.push({ kind: "range", start: String(start), end: String(end), family: family || "ipv4" });
  }
  addSubnet(net, prefix, family = undefined) {
    this._rules.push({ kind: "subnet", net: String(net), prefix: prefix, family: family || (isIPv6(net) ? "ipv6" : "ipv4") });
  }
  check(address, family = undefined) {
    if (address instanceof SocketAddress) { family = address.family; address = address.address; }
    address = String(address);
    for (var i = 0; i < this._rules.length; i++) {
      var r = this._rules[i];
      if (r.kind === "address" && r.address === address) return true;
      if (!isIPv4(address)) continue;
      var n = v4Number(address);
      if (r.kind === "range" && isIPv4(r.start) && n >= v4Number(r.start) && n <= v4Number(r.end)) return true;
      if (r.kind === "subnet" && isIPv4(r.net)) {
        var bits = 32 - r.prefix;
        var mask = bits >= 32 ? 0 : (0xffffffff << bits) >>> 0;
        if (((n & mask) >>> 0) === ((v4Number(r.net) & mask) >>> 0)) return true;
      }
    }
    return false;
  }
  get rules() {
    return this._rules.map(function (r) {
      var fam = r.family === "ipv6" ? "IPv6" : "IPv4";
      if (r.kind === "address") return "Address: " + fam + " " + r.address;
      if (r.kind === "range") return "Range: " + fam + " " + r.start + "-" + r.end;
      return "Subnet: " + fam + " " + r.net + "/" + r.prefix;
    }).reverse();
  }
  [Symbol.for("nodejs.util.inspect.custom")](depth, options) {
    var inspect = arguments[2];
    if (depth < 0) return this;
    return "BlockList " + (typeof inspect === "function" ? inspect({ rules: this.rules }, options) : JSON.stringify({ rules: this.rules }));
  }
}

var autoSelect = true, autoSelectTimeout = 250;

return {
  get BlockList() { return BlockList; },
  Server: Server,
  Socket: Socket,
  get SocketAddress() { return SocketAddress; },
  Stream: Socket,
  connect: connect,
  createConnection: connect,
  createServer: createServer,
  getDefaultAutoSelectFamily: function () { return autoSelect; },
  getDefaultAutoSelectFamilyAttemptTimeout: function () { return autoSelectTimeout; },
  isIP: isIP,
  isIPv4: isIPv4,
  isIPv6: isIPv6,
  setDefaultAutoSelectFamily: function (v) { autoSelect = !!v; },
  setDefaultAutoSelectFamilyAttemptTimeout: function (v) { autoSelectTimeout = Math.max(10, v | 0); }
};
})
