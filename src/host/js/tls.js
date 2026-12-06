// node:tls (ROADMAP §4.5): TLS 1.2 / 1.3 sockets and servers over the
// pure-Rust purecrypto engine (src/host/net.rs). A TLSSocket is a
// net.Socket whose native connection runs the handshake before any
// application data; clients verify the server against purecrypto's
// embedded CA roots (or `ca`), servers present `key` / `cert` (PEM).
// Loaded on first use.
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
// ALPN protocols (strings, Buffers or the wire format) as strings.
function alpnList(v) {
  if (!v) return [];
  if (Array.isArray(v)) return v.map(function (p) { return typeof p === "string" ? p : Buf.from(p).toString("latin1"); });
  var b = Buf.from(v), out = [];
  for (var i = 0; i < b.length;) { var n = b[i]; out.push(b.subarray(i + 1, i + 1 + n).toString("latin1")); i += 1 + n; }
  return out;
}

// ------------------------------------------------------------ SecureContext
function SecureContext(options) {
  if (!(this instanceof SecureContext)) return new SecureContext(options);
  options = options || {};
  this._ca = pemList(options.ca);
  this._id = null;
  var key = options.key, cert = options.cert;
  if (options.pfx) throw codeError(Error, "kataan: PFX / PKCS#12 identities are not supported; pass key and cert", "ERR_NOT_SUPPORTED");
  if (key !== undefined && cert !== undefined) {
    if (Array.isArray(key)) key = key[0] && key[0].pem !== undefined ? key[0].pem : key[0];
    else if (key && key.pem !== undefined) key = key.pem;
    this._id = h.tlsContext({ key: pemString(key), cert: pemString(cert), alpn: alpnList(options.ALPNProtocols) });
  }
  this.context = this;
}
function createSecureContext(options) { return new SecureContext(options); }

// ------------------------------------------------------------ TLSSocket
function TLSSocket(socket, options) {
  if (!(this instanceof TLSSocket)) return new TLSSocket(socket, options);
  if (socket) {
    throw codeError(Error, "kataan: wrapping an existing socket in TLS is not supported", "ERR_NOT_SUPPORTED");
  }
  options = options || {};
  net.Socket.call(this, options);
  this.encrypted = true;
  this.authorized = false;
  this.authorizationError = null;
  this.alpnProtocol = false;
  this.servername = false;
  this._isServer = !!options.isServer;
  this._info = null;
  this._secured = false;
  this._connectEvent = "secureConnect";
}
inherit(TLSSocket, net.Socket);

TLSSocket.prototype._onSecure = function (info) {
  this._info = info;
  this._secured = true;
  this.alpnProtocol = info.alpn || false;
  if (this._isServer) {
    this.servername = info.servername || false;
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
TLSSocket.prototype.getSession = function getSession() { return undefined; };
TLSSocket.prototype.getTLSTicket = function getTLSTicket() { return undefined; };
TLSSocket.prototype.isSessionReused = function isSessionReused() { return false; };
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
  if (opts.socket) throw codeError(Error, "kataan: tls.connect over an existing socket is not supported", "ERR_NOT_SUPPORTED");
  var host = opts.host || "localhost";
  var ca = opts.ca !== undefined ? pemList(opts.ca) : opts.secureContext && opts.secureContext._ca ? opts.secureContext._ca : null;
  var name = opts.servername !== undefined && opts.servername !== "" ? String(opts.servername) : host;
  var s = new TLSSocket(null, opts);
  s._tlsOptions = {
    servername: name,
    sni: net.isIP(name) ? false : name,
    rejectUnauthorized: opts.rejectUnauthorized !== false,
    ca: ca,
    alpn: alpnList(opts.ALPNProtocols)
  };
  if (cb) s.once("secureConnect", cb);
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
  this._ctx = options.secureContext || (options.key !== undefined && options.cert !== undefined ? createSecureContext(options) : null);
  if (typeof listener === "function") this.on("secureConnection", listener);
}
inherit(Server, net.Server);
Server.prototype._adopt = function (aid, local, remote) {
  var self = this;
  if (!this._ctx || this._ctx._id === null) {
    h.netDiscard(aid);
    tick(function () {
      self.emit("tlsClientError", codeError(Error, "The server has no certificate (key and cert are required)", "ERR_SSL_NO_SHARED_CIPHER"), null);
    });
    return null;
  }
  var s = new TLSSocket(null, { isServer: true, allowHalfOpen: this.allowHalfOpen });
  s._sockname = local;
  s._peername = remote;
  s._server = this;
  s.once("secure", function () { self.emit("secureConnection", s); });
  s._id = h.netStart(aid, this._ctx._id, s._onNative.bind(s));
  return s;
};
Server.prototype.setSecureContext = function setSecureContext(options) {
  this._ctx = createSecureContext(options);
};
Server.prototype.addContext = function addContext() {};
Server.prototype.getTicketKeys = function getTicketKeys() { return Buf.alloc(48); };
Server.prototype.setTicketKeys = function setTicketKeys() {};

function createServer(options, listener) { return new Server(options, listener); }

// Hostname checks happen in the handshake; this one accepts what it gets.
function checkServerIdentity() { return undefined; }

var CIPHERS = ["tls_aes_256_gcm_sha384", "tls_chacha20_poly1305_sha256", "tls_aes_128_gcm_sha256",
  "ecdhe-rsa-aes128-gcm-sha256", "ecdhe-ecdsa-aes128-gcm-sha256", "ecdhe-rsa-aes256-gcm-sha384",
  "ecdhe-ecdsa-aes256-gcm-sha384", "ecdhe-rsa-chacha20-poly1305", "ecdhe-ecdsa-chacha20-poly1305"];

return {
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
  getCiphers: function () { return CIPHERS.slice(); },
  rootCertificates: Object.freeze([])
};
})
