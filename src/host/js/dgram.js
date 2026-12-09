// node:dgram (ROADMAP §4.5): UDP sockets over the native primitives of
// src/host/dgram.rs (std::net::UdpSocket, one receiver thread per bound
// socket). Host names go through `options.lookup` (dns.lookup by default);
// a send on an unbound socket binds it first (to the any address, port 0)
// and waits for that, as Node queues it. What std cannot do (a real UDP
// association, SO_REUSEADDR, buffer sizes, the multicast interface) is
// described in dgram.rs. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var Buf = g.Buffer;
var tick = function (f, a, b, c) { g.process.nextTick(f, a, b, c); };

var UNBOUND = 0, BINDING = 1, BOUND = 2;
var DISCONNECTED = 0, CONNECTING = 1, CONNECTED = 2;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + v.name;
  if (typeof v === "object") return v.constructor && v.constructor.name ? "an instance of " + v.constructor.name : "an instance of Object";
  if (typeof v === "string") return "type string ('" + v + "')";
  if (typeof v === "number") return "type number (" + v + ")";
  return "type " + typeof v + " (" + String(v) + ")";
}
function argType(name, expected, v) {
  return codeError(TypeError, 'The "' + name + '" argument must be ' + expected + ". Received " + describe(v), "ERR_INVALID_ARG_TYPE");
}
function badPort(v) {
  return codeError(RangeError, "Port should be > 0 and < 65536. Received " + describe(v) + ".", "ERR_SOCKET_BAD_PORT");
}
// A send / connect port: an integer in 1..65535 (as a number or a numeric
// string).
function validatePort(port) {
  var n = typeof port === "number" ? port : typeof port === "string" && port.trim() !== "" ? Number(port) : NaN;
  if ((typeof port !== "number" && typeof port !== "string") || !(n > 0 && n <= 65535) || n % 1 !== 0) throw badPort(port);
  return n;
}
function isIP(s) {
  var net = lib.net;
  return net.isIP(s);
}
function notRunning() { return codeError(Error, "Not running", "ERR_SOCKET_DGRAM_NOT_RUNNING"); }

function Socket(type, listener) {
  if (!(this instanceof Socket)) return new Socket(type, listener);
  EE.call(this);
  var opts = null;
  if (type !== null && typeof type === "object") { opts = type; type = opts.type; }
  if (type !== "udp4" && type !== "udp6") {
    throw codeError(TypeError, "Bad socket type specified. Valid types are: udp4, udp6", "ERR_SOCKET_BAD_TYPE");
  }
  var lookup = opts && opts.lookup;
  if (lookup !== undefined && lookup !== null && typeof lookup !== "function") throw argType("lookup", "of type function", lookup);
  this.type = type;
  Object.defineProperty(this, "_s", { value: {
    id: null,
    bindState: UNBOUND,
    connectState: DISCONNECTED,
    peer: null,
    queue: null,
    closed: false,
    unrefed: false,
    lookup: typeof lookup === "function" ? lookup : null,
    reuseAddr: !!(opts && opts.reuseAddr),
    ipv6Only: !!(opts && opts.ipv6Only),
    recvBufferSize: opts && opts.recvBufferSize,
    sendBufferSize: opts && opts.sendBufferSize
  }, enumerable: false });
  if (typeof listener === "function") this.on("message", listener);
  var signal = opts && opts.signal;
  if (signal) {
    var self = this;
    var onAbort = function () { if (!self._s.closed) self.close(); };
    if (signal.aborted) tick(onAbort);
    else {
      signal.addEventListener("abort", onAbort, { once: true });
      this.once("close", function () { signal.removeEventListener("abort", onAbort); });
    }
  }
}
Object.setPrototypeOf(Socket.prototype, EE.prototype);
Object.setPrototypeOf(Socket, EE);

Socket.prototype._check = function () {
  if (this._s.closed) throw notRunning();
};
Socket.prototype._v6 = function () { return this.type === "udp6"; };
Socket.prototype._family = function () { return this._v6() ? 6 : 4; };

// Resolves `address` (an IP literal as is) to `cb(err, ip)`.
Socket.prototype._resolve = function (address, cb) {
  var fam = this._family();
  if (isIP(address) === fam && !this._s.lookup) { tick(cb, null, address); return; }
  var lookup = this._s.lookup || function (host, f, done) { lib.dns.lookup(host, f, done); };
  // (A custom lookup gets the family as a number, as Node passes it.)
  lookup(address, fam, function (err, ip) {
    if (err) cb(err);
    else cb(null, Array.isArray(ip) ? ip[0].address : ip);
  });
};

Socket.prototype._onNative = function (kind, a, b, c, d) {
  var s = this._s;
  if (s.closed) return;
  if (kind === "message") {
    this.emit("message", a, { address: b, family: c, port: d, size: a.length });
  } else if (kind === "error") {
    this.emit("error", a);
  }
};

Socket.prototype.bind = function bind(port, address, cb) {
  this._check();
  var s = this._s;
  if (s.bindState !== UNBOUND) throw codeError(Error, "Socket is already bound", "ERR_SOCKET_ALREADY_BOUND");
  if (typeof port === "function") { cb = port; port = 0; address = undefined; }
  else if (port !== null && typeof port === "object") {
    cb = address;
    address = port.address;
    port = port.port;
  } else if (typeof address === "function") { cb = address; address = undefined; }
  if (address !== undefined && address !== null && typeof address !== "string") throw argType("hostname", "of type string", address);
  if (typeof cb === "function") this.once("listening", cb);
  var n = Number(port);
  n = n === n ? (n | 0) & 0xffff : 0;
  var host = address || (this._v6() ? "::" : "0.0.0.0");
  s.bindState = BINDING;
  var self = this;
  this._resolve(host, function (err, ip) {
    if (s.closed) return;
    if (err) {
      s.bindState = UNBOUND;
      self.emit("error", err);
      return;
    }
    var res = h.udpBind(self._v6(), ip, n, self._onNative.bind(self));
    if (res.error) {
      s.bindState = UNBOUND;
      self._flushQueue(res.error);
      self.emit("error", res.error);
      return;
    }
    s.id = res.id;
    s.bindState = BOUND;
    if (s.unrefed) h.refSource(s.id, false);
    self.emit("listening");
    self._flushQueue(null);
  });
  return this;
};

// Runs (or fails) what waited for the bind.
Socket.prototype._flushQueue = function (err) {
  var q = this._s.queue;
  this._s.queue = null;
  if (!q) return;
  for (var i = 0; i < q.length; i++) q[i](err);
};
// Runs `f(err)` once bound, binding first when nobody has.
Socket.prototype._whenBound = function (f) {
  var s = this._s;
  if (s.bindState === BOUND) { f(null); return; }
  (s.queue || (s.queue = [])).push(f);
  if (s.bindState === UNBOUND) this.bind({ port: 0 });
};

Socket.prototype.connect = function connect(port, address, cb) {
  port = validatePort(port);
  if (typeof address === "function") { cb = address; address = undefined; }
  else if (address !== undefined && address !== null && typeof address !== "string") throw argType("address", "of type string", address);
  this._check();
  var s = this._s;
  if (s.connectState !== DISCONNECTED) throw codeError(Error, "Already connected", "ERR_SOCKET_DGRAM_IS_CONNECTED");
  s.connectState = CONNECTING;
  if (typeof cb === "function") this.once("connect", cb);
  var host = address || (this._v6() ? "::1" : "127.0.0.1");
  var self = this;
  this._whenBound(function (berr) {
    if (berr) { s.connectState = DISCONNECTED; return; }
    self._resolve(host, function (err, ip) {
      if (s.closed) return;
      if (!err) {
        err = h.udpConnect(s.id, ip, port);
      }
      if (err) {
        s.connectState = DISCONNECTED;
        // (Given to the 'connect' callback, as Node does.)
        if (self.listenerCount("connect") > 0) self.emit("connect", err);
        else self.emit("error", err);
        return;
      }
      s.connectState = CONNECTED;
      s.peer = { address: ip, family: self._v6() ? "IPv6" : "IPv4", port: port };
      self.emit("connect");
    });
  });
};

Socket.prototype.disconnect = function disconnect() {
  this._check();
  var s = this._s;
  if (s.connectState !== CONNECTED) throw codeError(Error, "Not connected", "ERR_SOCKET_DGRAM_NOT_CONNECTED");
  h.udpDisconnect(s.id);
  s.connectState = DISCONNECTED;
  s.peer = null;
};

Socket.prototype.remoteAddress = function remoteAddress() {
  this._check();
  var s = this._s;
  if (s.connectState !== CONNECTED) throw codeError(Error, "Not connected", "ERR_SOCKET_DGRAM_NOT_CONNECTED");
  return { address: s.peer.address, family: s.peer.family, port: s.peer.port };
};

// The message as one Buffer (a list is concatenated).
function toBuffer(v, list) {
  if (typeof v === "string") return Buf.from(v);
  if (Buf.isBuffer(v)) return v;
  if (ArrayBuffer.isView(v)) return Buf.from(v.buffer, v.byteOffset, v.byteLength);
  throw argType(list ? "buffer list arguments" : "buffer", "of type string or an instance of Buffer, TypedArray, or DataView", list || v);
}
function sliceBuffer(buf, offset, length) {
  buf = toBuffer(buf, false);
  offset = offset >>> 0;
  if (offset > buf.length) throw codeError(RangeError, '"offset" is outside of buffer bounds', "ERR_BUFFER_OUT_OF_BOUNDS");
  length = length === undefined ? buf.length - offset : length >>> 0;
  if (offset + length > buf.length) throw codeError(RangeError, '"length" is outside of buffer bounds', "ERR_BUFFER_OUT_OF_BOUNDS");
  return buf.subarray(offset, offset + length);
}

// send(msg[, offset, length][, port][, address][, callback])
Socket.prototype.send = function send(buffer, offset, length, port, address, callback) {
  var s = this._s;
  var list;
  if (s.connectState === CONNECTED) {
    if (typeof length === "number") {
      list = [sliceBuffer(buffer, offset, length)];
      if (typeof port === "function") { callback = port; port = undefined; }
    } else {
      callback = offset;
    }
    if (port || address) throw codeError(Error, "Already connected", "ERR_SOCKET_DGRAM_IS_CONNECTED");
  } else {
    if (address || (port && typeof port !== "function")) {
      list = [sliceBuffer(buffer, offset, length)];
    } else {
      callback = port;
      port = offset;
      address = length;
    }
  }
  if (!list) {
    if (Array.isArray(buffer)) {
      list = [];
      for (var i = 0; i < buffer.length; i++) list.push(toBuffer(buffer[i], buffer));
    } else if (buffer === null || buffer === undefined || (typeof buffer !== "string" && !ArrayBuffer.isView(buffer))) {
      throw argType("buffer", "of type string or an instance of Buffer, TypedArray, or DataView", buffer);
    } else {
      list = [toBuffer(buffer, false)];
    }
  }
  if (s.connectState !== CONNECTED) {
    port = validatePort(port);
    if (address !== undefined && address !== null && typeof address !== "string") {
      if (typeof address === "function") { callback = address; address = undefined; }
      else throw argType("address", "of type string", address);
    }
  }
  this._check();
  var data = list.length === 1 ? list[0] : Buf.concat(list);
  var cb = typeof callback === "function" ? callback : null;
  var self = this;
  var report = function (err) {
    if (cb) cb(err, err ? undefined : data.length);
    else if (err) self.emit("error", err);
  };
  var connected = s.connectState === CONNECTED;
  var host = address || (this._v6() ? "::1" : "127.0.0.1");
  this._whenBound(function (berr) {
    if (berr) { report(berr); return; }
    if (s.closed) return;
    if (connected) { tick(report, h.udpSend(s.id, data)); return; }
    self._resolve(host, function (err, ip) {
      if (s.closed) return;
      if (err) { report(err); return; }
      var r = h.udpSend(s.id, data, ip, port);
      tick(report, r);
    });
  });
};
Socket.prototype.sendto = function sendto(buffer, offset, length, port, address, callback) {
  if (typeof offset !== "number") throw argType("offset", "of type number", offset);
  if (typeof length !== "number") throw argType("length", "of type number", length);
  if (typeof port !== "number") throw argType("port", "of type number", port);
  if (typeof address !== "string") throw argType("address", "of type string", address);
  this.send(buffer, offset, length, port, address, callback);
};

Socket.prototype.close = function close(cb) {
  this._check();
  var s = this._s;
  if (typeof cb === "function") this.once("close", cb);
  s.closed = true;
  if (s.id !== null) h.udpClose(s.id);
  s.id = null;
  s.queue = null;
  s.bindState = UNBOUND;
  s.connectState = DISCONNECTED;
  var self = this;
  tick(function () { self.emit("close"); });
  return this;
};
if (Symbol.asyncDispose) {
  Socket.prototype[Symbol.asyncDispose] = function () {
    var self = this;
    return new Promise(function (resolve) {
      if (self._s.closed) resolve();
      else self.close(function () { resolve(); });
    });
  };
}

// The `syscall EBADF` error of an operation on a socket not bound yet.
function badf(syscall) { return h.udpError("EBADF", syscall); }

Socket.prototype.address = function address() {
  this._check();
  var s = this._s;
  var a = s.id === null ? null : h.udpAddress(s.id);
  if (!a) throw badf("getsockname");
  return a;
};

Socket.prototype._option = function (name, a, b) {
  this._check();
  var s = this._s;
  if (s.id === null) throw badf(name);
  var err = h.udpOption(s.id, name, a, b);
  if (err) throw err;
};
Socket.prototype.setBroadcast = function setBroadcast(flag) { this._option("setBroadcast", !!flag); };
Socket.prototype.setTTL = function setTTL(ttl) {
  if (typeof ttl !== "number") throw argType("ttl", "of type number", ttl);
  this._option("setTTL", ttl);
  return ttl;
};
Socket.prototype.setMulticastTTL = function setMulticastTTL(ttl) {
  if (typeof ttl !== "number") throw argType("ttl", "of type number", ttl);
  this._option("setMulticastTTL", ttl);
  return ttl;
};
Socket.prototype.setMulticastLoopback = function setMulticastLoopback(flag) {
  this._option("setMulticastLoopback", !!flag);
  return flag;
};
// (std has no IP_MULTICAST_IF setter: validated, not applied.)
Socket.prototype.setMulticastInterface = function setMulticastInterface(iface) {
  this._check();
  if (typeof iface !== "string") throw argType("interfaceAddress", "of type string", iface);
  if (this._s.id === null) throw badf("setMulticastInterface");
};
function membership(self, name, group, iface) {
  self._check();
  if (group === undefined) throw codeError(TypeError, 'The "multicastAddress" argument must be specified', "ERR_MISSING_ARGS");
  if (typeof group !== "string") throw argType("multicastAddress", "of type string", group);
  if (iface !== undefined && iface !== null && typeof iface !== "string") throw argType("interfaceAddress", "of type string", iface);
  self._option(name, group, iface);
}
Socket.prototype.addMembership = function addMembership(group, iface) { membership(this, "addMembership", group, iface); };
Socket.prototype.dropMembership = function dropMembership(group, iface) { membership(this, "dropMembership", group, iface); };
// (Source-specific multicast has no std API.)
function sourceSpecific(self, name, source, group, iface) {
  self._check();
  if (typeof source !== "string") throw argType("sourceAddress", "of type string", source);
  if (typeof group !== "string") throw argType("groupAddress", "of type string", group);
  if (iface !== undefined && iface !== null && typeof iface !== "string") throw argType("interfaceAddress", "of type string", iface);
  if (self._s.id === null) throw badf(name);
  throw h.udpError("ENOTSUP", name);
}
Socket.prototype.addSourceSpecificMembership = function addSourceSpecificMembership(source, group, iface) {
  sourceSpecific(this, "addSourceSpecificMembership", source, group, iface);
};
Socket.prototype.dropSourceSpecificMembership = function dropSourceSpecificMembership(source, group, iface) {
  sourceSpecific(this, "dropSourceSpecificMembership", source, group, iface);
};

// The buffer sizes: std can neither read nor set SO_RCVBUF / SO_SNDBUF, so
// these report what was set (or the usual default).
function bufferSize(self, which, size) {
  var s = self._s;
  var key = which + "BufferSize";
  if (s.id === null) {
    var e = codeError(Error, "Could not get or set buffer size: uv_" + which + "_buffer_size returned EBADF (bad file descriptor)", "ERR_SOCKET_BUFFER_SIZE");
    e.name = "SystemError";
    e.info = { errno: badf("x").errno, code: "EBADF", message: "bad file descriptor", syscall: "uv_" + which + "_buffer_size" };
    e.errno = e.info.errno;
    e.syscall = e.info.syscall;
    throw e;
  }
  if (size === undefined) return s[key] || 212992;
  if (typeof size !== "number" || !(size > 0) || size % 1 !== 0 || size > 0xffffffff) {
    throw codeError(TypeError, "Buffer size must be a positive integer", "ERR_SOCKET_BAD_BUFFER_SIZE");
  }
  s[key] = size;
}
Socket.prototype.getRecvBufferSize = function getRecvBufferSize() { return bufferSize(this, "recv"); };
Socket.prototype.getSendBufferSize = function getSendBufferSize() { return bufferSize(this, "send"); };
Socket.prototype.setRecvBufferSize = function setRecvBufferSize(size) { bufferSize(this, "recv", size); };
Socket.prototype.setSendBufferSize = function setSendBufferSize(size) { bufferSize(this, "send", size); };
// (Sends complete at once: nothing ever waits in a queue.)
Socket.prototype.getSendQueueSize = function getSendQueueSize() { return 0; };
Socket.prototype.getSendQueueCount = function getSendQueueCount() { return 0; };

Socket.prototype.ref = function ref() {
  var s = this._s;
  s.unrefed = false;
  if (s.id !== null) h.refSource(s.id, true);
  return this;
};
Socket.prototype.unref = function unref() {
  var s = this._s;
  s.unrefed = true;
  if (s.id !== null) h.refSource(s.id, false);
  return this;
};

function createSocket(type, listener) { return new Socket(type, listener); }

// (Node's internal handle factory, which its cluster module uses: there is
// no separate handle object here.)
function _createSocketHandle() {
  throw codeError(Error, "dgram._createSocketHandle is not supported by kataan", "ERR_NOT_SUPPORTED");
}

return {
  Socket: Socket,
  _createSocketHandle: _createSocketHandle,
  createSocket: createSocket
};
})
