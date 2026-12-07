// node:tls (ROADMAP §4.5): TLS 1.2 / 1.3 sockets and servers over the
// pure-Rust purecrypto engine (src/host/net.rs, src/host/tls.rs). A
// TLSSocket is a net.Socket whose native connection runs the handshake
// before any application data; clients verify the server against
// purecrypto's embedded CA roots (or `ca`), servers present `key` / `cert`
// (PEM) or a PKCS#12 `pfx`, and may ask for client certificates
// (`requestCert`). A TLSSocket over an existing stream (`tls.connect({
// socket })`, `new TLSSocket(socket)`) drives the engine from here instead,
// writing its records to that stream. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var net = lib.net;
var Buf = g.Buffer;
var tick = function (f, a, b) { g.process.nextTick(f, a, b); };

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
// A PEM option (string, Buffer, or an array of them) as a list of strings.
function pemList(v) {
  if (v === undefined || v === null) return null;
  var list = Array.isArray(v) ? v : [v];
  return list.map(function (x) { return typeof x === "string" ? x : Buf.from(x).toString("latin1"); });
}
function pemString(v) {
  var l = pemList(v);
  return l ? l.join("\n") : undefined;
}
// `key` may be a list of `{ pem, passphrase }` objects.
function keyString(key) {
  if (Array.isArray(key)) key = key[0] && key[0].pem !== undefined ? key[0].pem : key[0];
  else if (key && key.pem !== undefined) key = key.pem;
  return pemString(key);
}
// `pfx` may be a list of `{ buf, passphrase }` objects.
function pfxOption(pfx, passphrase) {
  if (pfx === undefined || pfx === null) return null;
  if (Array.isArray(pfx)) pfx = pfx[0];
  if (pfx && pfx.buf !== undefined) {
    if (pfx.passphrase !== undefined) passphrase = pfx.passphrase;
    pfx = pfx.buf;
  }
  return { pfx: typeof pfx === "string" ? Buf.from(pfx, "latin1") : Buf.from(pfx), passphrase: passphrase === undefined ? undefined : String(passphrase) };
}
// ALPN protocols (strings, Buffers or the wire format) as strings.
function alpnList(v) {
  if (!v) return [];
  if (Array.isArray(v)) return v.map(function (p) { return typeof p === "string" ? p : Buf.from(p).toString("latin1"); });
  var b = Buf.from(v), out = [];
  for (var i = 0; i < b.length;) { var n = b[i]; out.push(b.subarray(i + 1, i + 1 + n).toString("latin1")); i += 1 + n; }
  return out;
}
// The identity / trust options of `options` as the native side takes them.
function nativeIdentity(options) {
  var o = {};
  var p = pfxOption(options.pfx, options.passphrase);
  if (p) { o.pfx = p.pfx; o.passphrase = p.passphrase; }
  else if (options.key !== undefined && options.key !== null && options.cert !== undefined && options.cert !== null) {
    o.key = keyString(options.key);
    o.cert = pemString(options.cert);
  }
  return o;
}

// ------------------------------------------------------------ SecureContext
function SecureContext(options) {
  if (!(this instanceof SecureContext)) return new SecureContext(options);
  options = options || {};
  this._ca = pemList(options.ca);
  this._ident = nativeIdentity(options);
  this._alpn = alpnList(options.ALPNProtocols);
  this._id = null;
  this._ticketKeys = null;
  if (this._ident.pfx || this._ident.key !== undefined) {
    // (Loads the identity now, so a bad one throws here as in Node.)
    var res = h.tlsContext(Object.assign({ alpn: this._alpn, ticketKeys: options.ticketKeys }, this._ident));
    this._id = res.id;
    this._ticketKeys = res.ticketKeys;
  }
  this.context = this;
}
function createSecureContext(options) { return new SecureContext(options); }

// The native server context for `options` (a tls.Server's, or a server
// TLSSocket's): its secure context's identity, plus client certificates.
function serverContext(options, ticketKeys) {
  var sc = options.secureContext;
  var ident = sc ? sc._ident : nativeIdentity(options);
  if (!ident.pfx && ident.key === undefined) return null;
  var ca = options.ca !== undefined ? pemList(options.ca) : sc ? sc._ca : null;
  var alpn = options.ALPNProtocols !== undefined ? alpnList(options.ALPNProtocols) : sc ? sc._alpn : [];
  var o = {
    alpn: alpn,
    ca: ca,
    requestCert: !!options.requestCert,
    rejectUnauthorized: options.rejectUnauthorized !== false,
    ticketKeys: ticketKeys || options.ticketKeys || (sc ? sc._ticketKeys : undefined)
  };
  // (A secure context keeps the native contexts made from it: a STARTTLS
  // server wraps every connection under the same one.)
  var key = null;
  if (sc) {
    key = [o.requestCert, o.rejectUnauthorized, ca ? ca.join("") : "-", alpn.join(","), o.ticketKeys ? Buf.from(o.ticketKeys).toString("hex") : ""].join("|");
    if (!sc._native) sc._native = new Map();
    var hit = sc._native.get(key);
    if (hit) return hit;
  }
  var res = h.tlsContext(Object.assign(o, ident));
  if (sc) sc._native.set(key, res);
  return res;
}

// What a client hands the native side: name, trust, ALPN, identity, session.
function clientOptions(opts, host) {
  var sc = opts.secureContext;
  var ca = opts.ca !== undefined ? pemList(opts.ca) : sc && sc._ca ? sc._ca : null;
  var name = opts.servername !== undefined && opts.servername !== "" ? String(opts.servername) : host;
  var o = {
    servername: name,
    sni: net.isIP(name) ? false : name,
    rejectUnauthorized: opts.rejectUnauthorized !== false,
    ca: ca,
    alpn: alpnList(opts.ALPNProtocols)
  };
  var ident = sc && (sc._ident.pfx || sc._ident.key !== undefined) && opts.key === undefined && opts.pfx === undefined ? sc._ident : nativeIdentity(opts);
  Object.assign(o, ident);
  if (opts.session) o.session = Buf.from(opts.session);
  return o;
}

// ------------------------------------------------------------ TLSSocket
function TLSSocket(socket, options) {
  if (!(this instanceof TLSSocket)) return new TLSSocket(socket, options);
  options = options || {};
  net.Socket.call(this, Object.assign({}, options, { allowHalfOpen: options.allowHalfOpen || (socket ? socket.allowHalfOpen : false) }));
  this.encrypted = true;
  this.authorized = false;
  this.authorizationError = null;
  this.alpnProtocol = false;
  this.servername = false;
  this._isServer = !!options.isServer;
  this._requestCert = !!options.requestCert;
  this._rejectUnauthorized = options.rejectUnauthorized !== false;
  this._info = null;
  this._session = null;
  this._secured = false;
  this._connectEvent = "secureConnect";
  this._parent = null;
  this._wrap = null;
  if (socket) this._wrapSocket(socket, options);
}
inherit(TLSSocket, net.Socket);

TLSSocket.prototype._onSecure = function (info) {
  this._info = info;
  this._secured = true;
  this.alpnProtocol = info.alpn || false;
  if (this._isServer) {
    this.servername = info.servername || false;
    if (this._requestCert) {
      // (A server that requires a certificate refused the handshake of a
      // client without a trusted one; the rest got here.)
      if (info.cert || (info.resumed && this._rejectUnauthorized)) this.authorized = true;
      else {
        this.authorizationError = "UNABLE_TO_GET_ISSUER_CERT";
        if (this._rejectUnauthorized) { this.destroy(); return; }
      }
    }
    this.emit("secure");
  } else {
    var verify = !this._tlsOptions || this._tlsOptions.rejectUnauthorized !== false;
    // (Without verification nothing vouches for the peer.)
    this.authorized = verify;
    if (!verify) this.authorizationError = "UNABLE_TO_VERIFY_LEAF_SIGNATURE";
    this.servername = this._tlsOptions && this._tlsOptions.sni ? this._tlsOptions.sni : false;
    this.emit("secureConnect");
  }
};
TLSSocket.prototype._onSession = function (token) {
  this._session = token;
  this.emit("session", token);
};
// A handshake failure on a server's socket goes to the server's
// `tlsClientError`, not to the socket's `error`.
TLSSocket.prototype._onPreSecureError = function (err) {
  if (this._secured || !this._isServer || !this._server) return false;
  this._server.emit("tlsClientError", err, this);
  this.destroy();
  return true;
};
var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
// OpenSSL's date form: `Nov  4 12:00:00 2026 GMT`.
function certDate(secs) {
  var d = new Date(secs * 1000);
  var day = String(d.getUTCDate());
  var p = function (n) { return n < 10 ? "0" + n : String(n); };
  return MONTHS[d.getUTCMonth()] + " " + (day.length < 2 ? " " + day : day) + " " + p(d.getUTCHours()) + ":" + p(d.getUTCMinutes()) + ":" + p(d.getUTCSeconds()) + " " + d.getUTCFullYear() + " GMT";
}
TLSSocket.prototype.getPeerCertificate = function getPeerCertificate() {
  if (!this._info || !this._info.cert) return this._info ? {} : null;
  var c = this._info.certInfo || {};
  var out = { subject: c.subject || {}, issuer: c.issuer || {} };
  if (c.subjectaltname !== undefined) out.subjectaltname = c.subjectaltname;
  if (c.valid_from !== undefined) out.valid_from = certDate(c.valid_from);
  if (c.valid_to !== undefined) out.valid_to = certDate(c.valid_to);
  if (c.fingerprint256 !== undefined) out.fingerprint256 = c.fingerprint256;
  out.raw = this._info.cert;
  return out;
};
TLSSocket.prototype.getCertificate = function getCertificate() { return this._info ? {} : null; };
TLSSocket.prototype.getProtocol = function getProtocol() { return this._info ? this._info.protocol : null; };
TLSSocket.prototype.getCipher = function getCipher() {
  if (!this._info) return null;
  var name = this._info.cipher || "unknown";
  return { name: name, standardName: name, version: this._info.protocol };
};
// (A session is an opaque token naming one this process keeps: it resumes
// within the process only.)
TLSSocket.prototype.getSession = function getSession() { return this.destroyed || !this._session ? undefined : this._session; };
TLSSocket.prototype.getTLSTicket = function getTLSTicket() { return undefined; };
TLSSocket.prototype.isSessionReused = function isSessionReused() { return !!(this._info && this._info.resumed); };
TLSSocket.prototype.setSession = function setSession(session) {
  if (this._tlsOptions) this._tlsOptions.session = Buf.from(session);
};
TLSSocket.prototype.getEphemeralKeyInfo = function getEphemeralKeyInfo() { return this._isServer ? null : {}; };
TLSSocket.prototype.getFinished = function getFinished() { return undefined; };
TLSSocket.prototype.getPeerFinished = function getPeerFinished() { return undefined; };
TLSSocket.prototype.getSharedSigalgs = function getSharedSigalgs() { return []; };
TLSSocket.prototype.setServername = function setServername() {};
TLSSocket.prototype.setMaxSendFragment = function setMaxSendFragment() { return false; };
TLSSocket.prototype.enableTrace = function enableTrace() {};
TLSSocket.prototype.renegotiate = function renegotiate(options, cb) {
  var err = codeError(Error, "TLS session renegotiation is not supported", "ERR_TLS_RENEGOTIATION_DISABLED");
  if (typeof cb === "function") tick(cb, err);
  return false;
};
TLSSocket.prototype.exportKeyingMaterial = function exportKeyingMaterial() {
  throw codeError(Error, "kataan: exportKeyingMaterial is not supported", "ERR_NOT_SUPPORTED");
};

// ------------------------------------------------------------ TLS over a stream
// The engine runs here: what the stream reads goes to `tlsWrapPump`, whose
// records go back to the stream; writes before the handshake wait for it.
TLSSocket.prototype._wrapSocket = function (socket, options) {
  var self = this;
  this._parent = socket;
  this._wrap = { id: null, queued: [], ending: null, paused: false, readEnded: false, started: false };
  if (this._isServer) {
    var ctx = serverContext(options);
    if (!ctx) throw codeError(Error, "A TLS server socket needs a secureContext (or key and cert)", "ERR_TLS_MISSING_IDENTITY");
    this._wrap.id = h.tlsWrapServer(ctx.id);
    if (options.server) this._server = this.server = options.server;
  }
  // (The stream's end is this socket's to handle: its own `allowHalfOpen`
  // decides whether the write side ends with it.)
  socket.allowHalfOpen = true;
  // (The records are bytes, whatever encoding the stream was read with.)
  var rs = socket._readableState;
  var enc = rs && rs.encoding;
  if (rs && rs.decoder) { rs.decoder = null; rs.encoding = null; }
  socket.on("data", function (d) { self._wrapIn(typeof d === "string" ? Buf.from(d, enc || "utf8") : d); });
  socket.on("end", function () { self._wrapEnd(); });
  socket.on("error", function (e) { if (!self.destroyed) self.destroy(e); });
  socket.on("close", function () { if (!self.destroyed) self.destroy(); });
  socket.on("timeout", function () { self.emit("timeout"); });
  if (this._isServer) this._wrapStart();
};
// Starts the handshake once the stream is connected (a client's hello).
TLSSocket.prototype._wrapStart = function () {
  var self = this, socket = this._parent;
  if (this._wrap.started) return;
  if (socket.connecting) {
    this.connecting = true;
    socket.once("connect", function () { self.connecting = false; self._wrapStart(); });
    return;
  }
  this._wrap.started = true;
  this._sockname = socket._sockname || null;
  this._peername = socket._peername || null;
  if (this._wrap.id === null) this._wrap.id = h.tlsWrapClient(this._tlsOptions);
  this._wrapIn(null);
};
TLSSocket.prototype._wrapIn = function (chunk) {
  var w = this._wrap;
  if (!w || w.id === null || this.destroyed) return;
  var r = h.tlsWrapPump(w.id, chunk);
  if (!r) return;
  if (r.out) this._parent.write(r.out);
  if (r.secure) {
    this._onSecure(r.secure);
    if (this.destroyed) return;
    var q = w.queued;
    w.queued = [];
    for (var i = 0; i < q.length; i++) this._wrapWrite(q[i][0], q[i][1]);
    if (w.ending) { var f = w.ending; w.ending = null; this._wrapFinal(f); }
  }
  if (r.data) {
    this.bytesRead += r.data.length;
    this._active();
    if (!this.push(r.data) && !w.paused) { w.paused = true; this._parent.pause(); }
  }
  if (r.session) this._onSession(r.session);
  if (r.error) { this._onNative("error", r.error); return; }
  if (r.end && !w.readEnded) { w.readEnded = true; this.push(null); }
};
TLSSocket.prototype._wrapEnd = function () {
  var w = this._wrap;
  if (!w || this.destroyed || w.readEnded) return;
  if (!this._secured) {
    this._onNative("error", codeError(Error, "Client network socket disconnected before secure TLS connection was established", "ECONNRESET"));
    return;
  }
  w.readEnded = true;
  this.push(null);
};
TLSSocket.prototype._wrapWrite = function (chunk, cb) {
  var out;
  try { out = h.tlsWrapSend(this._wrap.id, chunk); } catch (e) { cb(e); return; }
  this._bytesOut += chunk.length;
  this._active();
  if (this._parent.write(out)) cb();
  else this._parent.once("drain", function () { cb(); });
};
TLSSocket.prototype._wrapFinal = function (cb) {
  // (A `close_notify` ends the whole session for the engine, so it goes
  // out once the peer is done too; else the stream just ends.)
  var out = this._wrap.readEnded ? h.tlsWrapClose(this._wrap.id) : null;
  if (out && out.length) this._parent.end(out, function () { cb(); });
  else this._parent.end(function () { cb(); });
};
TLSSocket.prototype._read = function () {
  var w = this._wrap;
  if (!w) return net.Socket.prototype._read.call(this);
  if (w.paused) { w.paused = false; this._parent.resume(); }
};
TLSSocket.prototype._write = function (chunk, enc, cb) {
  var w = this._wrap;
  if (!w) return net.Socket.prototype._write.call(this, chunk, enc, cb);
  if (!this._secured) w.queued.push([chunk, cb]);
  else this._wrapWrite(chunk, cb);
};
TLSSocket.prototype._final = function (cb) {
  var w = this._wrap;
  if (!w) return net.Socket.prototype._final.call(this, cb);
  if (!this._secured) w.ending = cb;
  else this._wrapFinal(cb);
};
TLSSocket.prototype._destroy = function (err, cb) {
  var w = this._wrap;
  if (!w) return net.Socket.prototype._destroy.call(this, err, cb);
  this._clearTimer();
  this.connecting = false;
  if (err) this._hadError = true;
  if (w.id !== null) { h.tlsWrapFree(w.id); w.id = null; }
  if (!this._parent.destroyed) this._parent.destroy();
  cb(err);
};
Object.defineProperty(TLSSocket.prototype, "pending", {
  configurable: true,
  get: function () { return this._wrap ? !this._wrap.started || this.connecting : this._id === null || this.connecting; }
});
["setNoDelay", "setKeepAlive", "ref", "unref"].forEach(function (name) {
  var base = net.Socket.prototype[name];
  TLSSocket.prototype[name] = function () {
    if (!this._wrap) return base.apply(this, arguments);
    if (typeof this._parent[name] === "function") this._parent[name].apply(this._parent, arguments);
    return this;
  };
});

// (port, host, options, cb) | (port, options, cb) | (options, cb)
function connect() {
  var args = Array.prototype.slice.call(arguments);
  var cb = typeof args[args.length - 1] === "function" ? args.pop() : null;
  var opts = {};
  if (args[0] !== null && typeof args[0] === "object") opts = Object.assign({}, args[0]);
  else {
    opts.port = args[0];
    if (typeof args[1] === "string") { opts.host = args[1]; if (args[2] && typeof args[2] === "object") opts = Object.assign({}, args[2], { port: args[0], host: args[1] }); }
    else if (args[1] && typeof args[1] === "object") opts = Object.assign({}, args[1], { port: args[0] });
  }
  var host = opts.host || "localhost";
  var s = new TLSSocket(null, opts);
  s._tlsOptions = clientOptions(opts, host);
  if (cb) s.once("secureConnect", cb);
  // (A Unix-domain socket client runs TLS over its own socket.)
  var socket = opts.socket || (opts.path !== undefined && opts.path !== null ? net.connect({ path: opts.path }) : null);
  if (socket) {
    s._wrapSocket(socket, {});
    s._wrapStart();
    return s;
  }
  s.connect({ port: opts.port, host: host, timeout: opts.timeout, noDelay: opts.noDelay });
  return s;
}

// ------------------------------------------------------------ Server
function Server(options, listener) {
  if (!(this instanceof Server)) return new Server(options, listener);
  if (typeof options === "function") { listener = options; options = {}; }
  options = options || {};
  net.Server.call(this, options);
  this._tlsOpts = options;
  this._ctx = serverContext(options);
  if (typeof listener === "function") this.on("secureConnection", listener);
}
inherit(Server, net.Server);
Server.prototype._adopt = function (aid, local, remote) {
  var self = this;
  if (!this._ctx) {
    h.netDiscard(aid);
    tick(function () {
      self.emit("tlsClientError", codeError(Error, "The server has no certificate (key and cert are required)", "ERR_SSL_NO_SHARED_CIPHER"), null);
    });
    return null;
  }
  var o = this._tlsOpts;
  var s = new TLSSocket(null, { isServer: true, allowHalfOpen: this.allowHalfOpen, requestCert: o.requestCert, rejectUnauthorized: o.rejectUnauthorized });
  s._sockname = local;
  s._peername = remote;
  s._server = this;
  s.once("secure", function () { self.emit("secureConnection", s); });
  s._id = h.netStart(aid, this._ctx.id, s._onNative.bind(s));
  return s;
};
Server.prototype.setSecureContext = function setSecureContext(options) {
  this._tlsOpts = Object.assign({}, this._tlsOpts, options);
  this._ctx = serverContext(this._tlsOpts, this._ctx ? this._ctx.ticketKeys : undefined);
};
Server.prototype.addContext = function addContext() {};
Server.prototype.getTicketKeys = function getTicketKeys() { return this._ctx ? Buf.from(this._ctx.ticketKeys) : Buf.alloc(48); };
Server.prototype.setTicketKeys = function setTicketKeys(keys) {
  if (!Buf.isBuffer(keys) || keys.length !== 48) throw codeError(TypeError, "Session ticket keys must be a 48-byte buffer", "ERR_INVALID_ARG_VALUE");
  if (this._ctx) this._ctx = serverContext(this._tlsOpts, Buf.from(keys));
};

function createServer(options, listener) { return new Server(options, listener); }

// Hostname checks happen in the handshake; this one accepts what it gets.
function checkServerIdentity() { return undefined; }

var CIPHERS = ["tls_aes_256_gcm_sha384", "tls_chacha20_poly1305_sha256", "tls_aes_128_gcm_sha256",
  "ecdhe-rsa-aes128-gcm-sha256", "ecdhe-ecdsa-aes128-gcm-sha256", "ecdhe-rsa-aes256-gcm-sha384",
  "ecdhe-ecdsa-aes256-gcm-sha384", "ecdhe-rsa-chacha20-poly1305", "ecdhe-ecdsa-chacha20-poly1305"];

var roots = null;
var exports = {
  CLIENT_RENEG_LIMIT: 3,
  CLIENT_RENEG_WINDOW: 600,
  DEFAULT_CIPHERS: "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384",
  DEFAULT_ECDH_CURVE: "auto",
  DEFAULT_MAX_VERSION: "TLSv1.3",
  DEFAULT_MIN_VERSION: "TLSv1.2",
  SecureContext: SecureContext,
  Server: Server,
  TLSSocket: TLSSocket,
  checkServerIdentity: checkServerIdentity,
  connect: connect,
  createSecureContext: createSecureContext,
  createServer: createServer,
  getCiphers: function () { return CIPHERS.slice(); }
};
// The embedded CA bundle (purecrypto's roots), as PEM, made on first use.
Object.defineProperty(exports, "rootCertificates", {
  enumerable: true,
  configurable: false,
  get: function () {
    if (!roots) roots = Object.freeze(h.tlsRootCertificates());
    return roots;
  }
});
return exports;
})
