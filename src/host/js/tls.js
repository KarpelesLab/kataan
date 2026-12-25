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
// The passphrase of an encrypted `key`: its own, else `passphrase`.
function keyPassphrase(key, passphrase) {
  var k = Array.isArray(key) ? key[0] : key;
  if (k && typeof k === "object" && k.pem !== undefined && k.passphrase !== undefined) passphrase = k.passphrase;
  return passphrase === undefined || passphrase === null ? undefined : String(passphrase);
}
// `minVersion` / `maxVersion`, `ecdhCurve`, `ciphers` of `options`
// (validated here, the names by the native side).
var VERSIONS = ["TLSv1.3", "TLSv1.2", "TLSv1.1", "TLSv1"];
function tuneOptions(options) {
  var t = {};
  [["minVersion", "minimum"], ["maxVersion", "maximum"]].forEach(function (p) {
    var v = options[p[0]];
    if (v === undefined || v === null) return;
    if (VERSIONS.indexOf(v) < 0) throw codeError(TypeError, JSON.stringify(String(v)) + " is not a valid " + p[1] + " TLS protocol version", "ERR_TLS_INVALID_PROTOCOL_VERSION");
    t[p[0]] = v;
  });
  if (options.ecdhCurve !== undefined && options.ecdhCurve !== null) t.ecdhCurve = String(options.ecdhCurve);
  if (options.ciphers !== undefined && options.ciphers !== null) t.ciphers = String(options.ciphers);
  if (t.ecdhCurve !== undefined || t.ciphers !== undefined) h.tlsCheckTuning(t);
  return t;
}
function tuneKey(t) { return [t.minVersion, t.maxVersion, t.ecdhCurve, t.ciphers].join("|"); }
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
    o.passphrase = keyPassphrase(options.key, options.passphrase);
  }
  return o;
}

// A deprecated function's wrapper, shaped as `util.deprecate`'s: it warns
// once, then calls `fn`.
function deprecated(fn, msg, code) {
  var warned = false;
  var wrapper = {
    deprecated(...args) {
      if (!warned) {
        warned = true;
        if (g.process && typeof g.process.emitWarning === "function") g.process.emitWarning(msg, "DeprecationWarning", code);
      }
      return Reflect.apply(fn, this, args);
    }
  }.deprecated;
  Object.setPrototypeOf(wrapper, fn);
  return wrapper;
}

// ------------------------------------------------------------ SecureContext
function SecureContext(options) {
  if (!(this instanceof SecureContext)) return new SecureContext(options);
  options = options || {};
  this._ca = pemList(options.ca);
  this._ident = nativeIdentity(options);
  this._alpn = alpnList(options.ALPNProtocols);
  this._tune = tuneOptions(options);
  this._id = null;
  this._ticketKeys = null;
  if (this._ident.pfx || this._ident.key !== undefined) {
    // (Loads the identity now, so a bad one throws here as in Node.)
    var res = h.tlsContext(Object.assign({ alpn: this._alpn, ticketKeys: options.ticketKeys }, this._tune, this._ident));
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
  var tune = Object.assign({}, sc ? sc._tune : {}, tuneOptions(options));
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
    key = [o.requestCert, o.rejectUnauthorized, ca ? ca.join("") : "-", alpn.join(","), o.ticketKeys ? Buf.from(o.ticketKeys).toString("hex") : "", tuneKey(tune)].join("|");
    if (!sc._native) sc._native = new Map();
    var hit = sc._native.get(key);
    if (hit) return hit;
  }
  var res = h.tlsContext(Object.assign(o, tune, ident));
  // (The trust list, for a detailed peer certificate's issuers.)
  res.ca = ca;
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
  Object.assign(o, ident, sc ? sc._tune : {}, tuneOptions(opts));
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
  // (A server socket of its own — not a tls.Server's — refuses a client
  // without a certificate only when told to, as Node's.)
  this._rejectUnauthorized = options.isServer && socket ? !!options.rejectUnauthorized : options.rejectUnauthorized !== false;
  // Whether a server judges the client's certificate after each handshake
  // (`authorized`, `authorizationError`): only a tls.Server's sockets do,
  // as in Node; one wrapped by hand never does.
  this._judgesPeer = false;
  this._info = null;
  this._session = null;
  this._secured = false;
  this._connectEvent = "secureConnect";
  this._parent = null;
  this._wrap = null;
  this._caList = null;
  if (socket) this._wrapSocket(socket, options);
}
inherit(TLSSocket, net.Socket);

TLSSocket.prototype._onSecure = function (info) {
  if (this._secured) {
    // A renegotiation completed: the session's details may have changed
    // (a client certificate asked for on demand). A tls.Server's socket judges the
    // client's certificate as after the first handshake, under the
    // `requestCert` / `rejectUnauthorized` its renegotiate() set (as Node:
    // `authorized` is never taken back, `authorizationError` never cleared).
    this._info = info;
    if (this._judgesPeer && this._requestCert) {
      if (info.cert) this.authorized = true;
      else {
        this.authorizationError = "UNABLE_TO_GET_ISSUER_CERT";
        if (this._rejectUnauthorized) this.destroy();
      }
    }
    this.emit("secure");
    return;
  }
  this._info = info;
  this._lastHandshake = Date.now();
  this._secured = true;
  this.alpnProtocol = info.alpn || false;
  if (this._isServer) {
    this.servername = info.servername || false;
    // (A server's session names nothing a client can resume: purecrypto
    // keeps none on that side.)
    this._session = Buf.from("kataan-tls-server-session:" + (++serverSessions));
    if (this._judgesPeer && this._requestCert) {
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
    // A caller's `checkServerIdentity` judges the verified certificate too
    // (Node calls it after the chain verified, unless the session was
    // resumed): an error it returns destroys the socket with it. (The
    // default check already ran natively, as part of the handshake.)
    var check = this._checkServerIdentity;
    if (verify && typeof check === "function" && !info.resumed) {
      var idErr = check(this._tlsOptions.servername, this.getPeerCertificate(true));
      if (idErr) {
        this.authorized = false;
        this.authorizationError = idErr.code || idErr.message;
        this.destroy(idErr);
        return;
      }
    }
    this.servername = this._tlsOptions && this._tlsOptions.sni ? this._tlsOptions.sni : false;
    // (Node's `secureConnect` comes from a `secure` listener tls.connect
    // adds first: a listener added from it waits for the next `secure`.
    // It stays, so every renegotiation emits `secureConnect` again.)
    var self = this;
    this.prependListener("secure", function () { self.emit("secureConnect"); });
    this.emit("secure");
  }
};
// A server took a client's hello for a renegotiation: Node's limits
// (`tls.CLIENT_RENEG_LIMIT` handshakes within `CLIENT_RENEG_WINDOW`
// seconds of each other) and `disableRenegotiation()` make the socket
// emit an error; the handshake itself goes on unless the socket is
// destroyed.
TLSSocket.prototype._onHandshakeStart = function () {
  if (!this._isServer) return;
  var now = Date.now(), last = this._lastHandshake || now;
  this._lastHandshake = now;
  if (now - last >= exports.CLIENT_RENEG_WINDOW * 1000) this._handshakes = 1;
  else this._handshakes = (this._handshakes || 0) + 1;
  if (this._handshakes > exports.CLIENT_RENEG_LIMIT) {
    this._emitTLSError(codeError(Error, "TLS session renegotiation attack detected", "ERR_TLS_SESSION_ATTACK"));
    return;
  }
  if (this._renegDisabled) {
    this._emitTLSError(codeError(Error, "TLS session renegotiation disabled for this socket", "ERR_TLS_RENEGOTIATION_DISABLED"));
  }
};
// (As in Node, only a socket a tls.Server handed out reports these as
// `error`s.)
TLSSocket.prototype._emitTLSError = function (err) {
  if (this._controlReleased && !this.destroyed) this.emit("error", err);
};
TLSSocket.prototype.disableRenegotiation = function disableRenegotiation() {
  this._renegDisabled = true;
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
var serverSessions = 0;
// node:crypto's X509Certificate (the `net` feature implies `crypto`).
var X509 = null;
function x509Class() {
  if (X509 === null) {
    try { X509 = lib.crypto && lib.crypto.X509Certificate || false; } catch (e) { X509 = false; }
  }
  return X509;
}
function x509Of(der) {
  var C = x509Class();
  if (!C || !der) return undefined;
  try { return new C(der); } catch (e) { return undefined; }
}
// A distinguished name's text form (`C=JP\nCN=x`) as Node's object.
function nameObject(text) {
  var o = Object.create(null);
  (text || "").split("\n").forEach(function (line) {
    var i = line.indexOf("=");
    if (i < 0) return;
    var k = line.slice(0, i), v = line.slice(i + 1);
    if (o[k] === undefined) o[k] = v;
    else if (Array.isArray(o[k])) o[k].push(v);
    else o[k] = [o[k], v];
  });
  return o;
}
var NIST = { prime256v1: "P-256", secp384r1: "P-384", secp521r1: "P-521" };
var CURVE_BITS = { prime256v1: 256, secp256k1: 256, secp384r1: 384, secp521r1: 521 };
// What getPeerCertificate() shows of certificate `x`, in Node's order.
function certObject(x) {
  var o = { subject: nameObject(x.subject), issuer: nameObject(x.issuer) };
  if (x.subjectAltName !== undefined) o.subjectaltname = x.subjectAltName;
  if (x.infoAccess !== undefined) {
    var ia = Object.create(null);
    x.infoAccess.split("\n").forEach(function (line) {
      var m = /^(.*? - [^:]+):(.*)$/.exec(line);
      if (m) (ia[m[1]] || (ia[m[1]] = [])).push(m[2]);
    });
    o.infoAccess = ia;
  }
  o.ca = x.ca;
  var pk;
  try { pk = x.publicKey; } catch (e) { pk = null; }
  if (pk && pk.asymmetricKeyType === "rsa") {
    var d = pk.asymmetricKeyDetails;
    o.modulus = Buf.from(pk.export({ format: "jwk" }).n, "base64url").toString("hex").toUpperCase();
    o.bits = d.modulusLength;
    o.exponent = "0x" + d.publicExponent.toString(16);
    o.pubkey = pk.export({ format: "der", type: "spki" });
  } else if (pk && pk.asymmetricKeyType === "ec") {
    var crv = pk.asymmetricKeyDetails.namedCurve;
    var jwk = pk.export({ format: "jwk" });
    o.bits = CURVE_BITS[crv] || Buf.from(jwk.x, "base64url").length * 8;
    o.pubkey = Buf.concat([Buf.from([4]), Buf.from(jwk.x, "base64url"), Buf.from(jwk.y, "base64url")]);
    o.asn1Curve = crv;
    if (NIST[crv]) o.nistCurve = NIST[crv];
  }
  o.valid_from = x.validFrom;
  o.valid_to = x.validTo;
  o.fingerprint = x.fingerprint;
  o.fingerprint256 = x.fingerprint256;
  o.fingerprint512 = x.fingerprint512;
  if (x.keyUsage) o.ext_key_usage = x.keyUsage;
  o.serialNumber = x.serialNumber;
  o.raw = Buf.from(x.raw);
  return o;
}
var rootX509 = null;
// The certificates that may issue the peer's chain: the rest of the chain
// it sent, then this side's trust list (`ca`, else the embedded roots).
TLSSocket.prototype._issuerPool = function () {
  var pool = [];
  var chain = this._info.chain || [];
  for (var i = 1; i < chain.length; i++) { var x = x509Of(chain[i]); if (x) pool.push(x); }
  var ca = this._isServer ? this._caList : this._tlsOptions && this._tlsOptions.ca;
  if (ca) {
    ca.forEach(function (pem) {
      pem.split(/(?=-----BEGIN CERTIFICATE-----)/).forEach(function (one) {
        if (one.indexOf("-----BEGIN CERTIFICATE-----") >= 0) { var x = x509Of(one); if (x) pool.push(x); }
      });
    });
  } else {
    if (!rootX509) rootX509 = exports.rootCertificates.map(x509Of).filter(Boolean);
    pool = pool.concat(rootX509);
  }
  return pool;
};
// (As in Node, the session's details are gone with the socket.)
TLSSocket.prototype.getPeerCertificate = function (detailed) {
  if (!this._info || this.destroyed) return null;
  if (!this._info.cert) return {};
  var x = x509Of(this._info.cert);
  if (!x) return {};
  var out = certObject(x);
  if (!detailed) return out;
  // The issuers, up to a self-signed root (its own issuer, as in Node).
  var pool = this._issuerPool(), cur = out, seen = [x];
  for (;;) {
    if (x.checkIssued(x)) { cur.issuerCertificate = cur; break; }
    var next = null;
    for (var i = 0; i < pool.length && !next; i++) {
      if (seen.indexOf(pool[i]) < 0 && x.checkIssued(pool[i])) next = pool[i];
    }
    if (!next) break;
    seen.push(next);
    cur = cur.issuerCertificate = certObject(next);
    x = next;
  }
  return out;
};
TLSSocket.prototype.getCertificate = function () {
  if (!this._info) return null;
  var x = x509Of(this._info.ownCert);
  return x ? certObject(x) : {};
};
TLSSocket.prototype.getX509Certificate = function () {
  return this._info ? x509Of(this._info.ownCert) : undefined;
};
TLSSocket.prototype.getPeerX509Certificate = function (detailed) {
  return this._info ? x509Of(this._info.cert) : undefined;
};
TLSSocket.prototype.getProtocol = function socketMethodProxy() { return this._info && !this.destroyed ? this._info.protocol : null; };
TLSSocket.prototype.getCipher = function socketMethodProxy() {
  if (!this._info || this.destroyed) return null;
  var std = this._info.cipher || "unknown";
  return { name: this._info.cipherName || std, standardName: std, version: this._info.protocol };
};
// (A session is an opaque token naming one this process keeps: it resumes
// within the process only.)
TLSSocket.prototype.getSession = function socketMethodProxy() { return this.destroyed || !this._session ? undefined : this._session; };
TLSSocket.prototype.getTLSTicket = function socketMethodProxy() { return undefined; };
TLSSocket.prototype.isSessionReused = function socketMethodProxy() { return !!(this._info && this._info.resumed); };
TLSSocket.prototype.setSession = function (session) {
  if (this._tlsOptions) this._tlsOptions.session = Buf.from(session);
};
// The key exchange's ephemeral key (a client's view; servers get null).
TLSSocket.prototype.getEphemeralKeyInfo = function socketMethodProxy() {
  if (!this._info || this._isServer || this.destroyed) return null;
  return Object.assign({}, this._info.group || {});
};
TLSSocket.prototype.getFinished = function socketMethodProxy() { return undefined; };
TLSSocket.prototype.getPeerFinished = function socketMethodProxy() { return undefined; };
TLSSocket.prototype.getSharedSigalgs = function socketMethodProxy() { return []; };
TLSSocket.prototype.setServername = function (name) {};
TLSSocket.prototype.setMaxSendFragment = function setMaxSendFragment(size) { return false; };
TLSSocket.prototype.enableTrace = function socketMethodProxy() {};
// (Swapping a live server socket's identity is not supported.)
TLSSocket.prototype.setKeyCert = function (context) {
  throw codeError(Error, "The setKeyCert() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
};
function typeName(v) {
  if (v === null) return "null";
  if (typeof v === "function") return "function " + v.name;
  if (typeof v === "object") return v.constructor && v.constructor.name ? "an instance of " + v.constructor.name : typeof v;
  var shown = typeof v === "string" ? "'" + v + "'" : String(v);
  return "type " + typeof v + " (" + shown + ")";
}
function argType(name, what, v) {
  return codeError(TypeError, "The \"" + name + "\" argument must be " + what + ". Received " + (v === undefined ? "undefined" : typeName(v)), "ERR_INVALID_ARG_TYPE");
}
// TLS 1.2 renegotiation: a client sends a new hello, a server asks the
// client for one; `cb` runs on the next 'secure' (the handshake done).
// `options.requestCert` / `rejectUnauthorized` replace the socket's own, as
// in Node: a tls.Server's socket (not one wrapped by hand) judges the
// certificate the renegotiation leaves it with by
// them (`authorizationError`, destroyed when it must reject); a client's
// checks are those it connected with either way. (What the handshake asks
// for is fixed when the connection starts — purecrypto has no way to change
// it — so a server whose renegotiation asks for a certificate gets none,
// which is also what Node 22 gets when the client resumes its session, its
// default; see ROADMAP §4.5.)
TLSSocket.prototype.renegotiate = function (options, cb) {
  if (options === null || typeof options !== "object") throw argType("options", "of type object", options);
  if (cb !== undefined && typeof cb !== "function") throw argType("callback", "of type function", cb);
  if (this.destroyed) return;
  if (options.requestCert !== undefined) this._requestCert = !!options.requestCert;
  if (options.rejectUnauthorized !== undefined) this._rejectUnauthorized = !!options.rejectUnauthorized;
  var err = null;
  if (this._info && this._info.protocol === "TLSv1.3") {
    // (TLS 1.3 has no renegotiation; OpenSSL refuses it so.)
    err = codeError(Error, "error:0A00010A:SSL routines::wrong ssl version", "ERR_SSL_WRONG_SSL_VERSION");
    err.library = "SSL routines";
    err.reason = "wrong ssl version";
  } else {
    var w = this._wrap;
    try {
      var out = h.tlsRenegotiate(this._id, w ? w.id : null);
      if (out && out.length) this._parent.write(out);
    } catch (e) {
      err = e;
    }
  }
  if (err) {
    if (cb) tick(cb, err);
    return false;
  }
  if (cb) this.once("secure", function () { cb(null); });
  return true;
};
TLSSocket.prototype.exportKeyingMaterial = function (length, label, context) {
  if (typeof length !== "number") throw argType("length", "of type number", length);
  if (typeof label !== "string") throw argType("label", "of type string", label);
  if (context !== undefined && !ArrayBuffer.isView(context)) {
    throw argType("context", "an instance of Buffer, TypedArray, or DataView", context);
  }
  if (!this._secured || this.destroyed) throw codeError(Error, "TLS socket connection must be securely established", "ERR_TLS_INVALID_STATE");
  var w = this._wrap;
  return h.tlsExport(this._id, w ? w.id : null, length, label, context);
};

// ------------------------------------------------------------ TLS over a stream
// The engine runs here: what the stream reads goes to `tlsWrapPump`, whose
// records go back to the stream; writes before the handshake wait for it.
TLSSocket.prototype._wrapSocket = function (socket, options) {
  var self = this;
  this._parent = socket;
  this._wrap = { id: null, queued: [], ending: null, paused: false, readEnded: false, started: false };
  if (this._isServer) {
    var ctx = serverContext(Object.assign({}, options, { rejectUnauthorized: this._rejectUnauthorized }));
    if (!ctx) throw codeError(Error, "A TLS server socket needs a secureContext (or key and cert)", "ERR_TLS_MISSING_IDENTITY");
    this._caList = ctx.ca;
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
  if (r.handshakeStart) {
    this._onHandshakeStart();
    if (this.destroyed) return;
  }
  if (r.data) {
    this._bytesRead += r.data.length;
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
  // (The built-in check is the default, and runs natively.)
  var csi = opts.checkServerIdentity;
  if (csi === checkServerIdentity) csi = undefined;
  if (csi !== undefined && typeof csi !== "function") {
    throw codeError(TypeError, "The \"options.checkServerIdentity\" property must be of type function. Received " + typeName(csi), "ERR_INVALID_ARG_TYPE");
  }
  var s = new TLSSocket(null, opts);
  s._tlsOptions = clientOptions(opts, host);
  if (csi) s._checkServerIdentity = csi;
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
  s._judgesPeer = true;
  s._caList = this._ctx.ca;
  s.once("secure", function () { s._controlReleased = true; self.emit("secureConnection", s); });
  s._id = h.netStart(aid, this._ctx.id, s._onNative.bind(s));
  return s;
};
Server.prototype.setSecureContext = function (options) {
  this._tlsOpts = Object.assign({}, this._tlsOpts, options);
  this._ctx = serverContext(this._tlsOpts, this._ctx ? this._ctx.ticketKeys : undefined);
};
Server.prototype.addContext = function (servername, context) {};
Server.prototype.getTicketKeys = function getTicketKeys() { return this._ctx ? Buf.from(this._ctx.ticketKeys) : Buf.alloc(48); };
Server.prototype.setTicketKeys = function setTicketKeys(keys) {
  if (!Buf.isBuffer(keys) || keys.length !== 48) throw codeError(TypeError, "Session ticket keys must be a 48-byte buffer", "ERR_INVALID_ARG_VALUE");
  if (this._ctx) this._ctx = serverContext(this._tlsOpts, Buf.from(keys));
};

function createServer(options, listener) { return new Server(options, listener); }

// A rejected `secureConnection` handler (with captureRejections) ends its
// socket.
Server.prototype[Symbol.for("nodejs.rejection")] = function (err, event, sock) {
  if (event === "secureConnection") sock.destroy(err);
  else net.Server.prototype[Symbol.for("nodejs.rejection")].call(this, err, event, sock);
};
// (Deprecated in Node: the options apply as a new secure context.)
Server.prototype.setOptions = deprecated([function () { this.setSecureContext(arguments[0]); }][0],
  "Server.prototype.setOptions() is deprecated", "DEP0122");

// Whether `host` (lower-case, no trailing dot) matches the DNS name
// `pattern`, which may have a `*` in its first label (never in a label of
// its own above a public two-label name).
function hostMatches(host, pattern) {
  pattern = String(pattern).toLowerCase().replace(/\.$/, "");
  if (pattern === host) return true;
  var star = pattern.indexOf("*");
  if (star < 0) return false;
  var hl = host.split("."), pl = pattern.split(".");
  if (hl.length !== pl.length || pl.length < 3) return false;
  if (pl[0].indexOf("*") !== pl[0].lastIndexOf("*") || pattern.indexOf("*", pl[0].length) >= 0) return false;
  if (pl[0].indexOf("xn--") === 0) return false;
  for (var i = 1; i < pl.length; i++) if (pl[i] !== hl[i]) return false;
  var s = pl[0].indexOf("*"), prefix = pl[0].slice(0, s), suffix = pl[0].slice(s + 1);
  var label = hl[0];
  return label.length >= prefix.length + suffix.length && label.length > 0 &&
    label.slice(0, prefix.length) === prefix && label.slice(label.length - suffix.length) === suffix;
}
// A subjectaltname string split into its entries, an entry that had to be
// escaped (`"email:a\u002c DNS:b"`) coming as one, unescaped (Node's
// splitEscapedAltNames): such a name cannot pose as entries of its own.
var JSON_STRING = /^"(?:[^"\\\u0000-\u001f]|\\(?:["\\/bfnrt]|u[0-9a-fA-F]{4}))*"/;
function splitEscapedAltNames(altNames) {
  var result = [], current = "", offset = 0;
  while (offset !== altNames.length) {
    var nextSep = altNames.indexOf(",", offset);
    var nextQuote = altNames.indexOf('"', offset);
    if (nextQuote !== -1 && (nextSep === -1 || nextQuote < nextSep)) {
      current += altNames.substring(offset, nextQuote);
      var m = JSON_STRING.exec(altNames.substring(nextQuote));
      if (!m) throw codeError(SyntaxError, "Invalid subject alternative name string", "ERR_TLS_CERT_ALTNAME_FORMAT");
      current += JSON.parse(m[0]);
      offset = nextQuote + m[0].length;
    } else if (nextSep !== -1) {
      current += altNames.substring(offset, nextSep);
      result.push(current);
      current = "";
      offset = nextSep + 2;
    } else {
      current += altNames.substring(offset);
      offset = altNames.length;
    }
  }
  result.push(current);
  return result;
}
// The check a client makes of a server certificate's names (`cert` is
// what getPeerCertificate() gives): undefined when `hostname` is one of
// them, else the error to fail with.
function checkServerIdentity(hostname, cert) {
  var subject = cert && cert.subject;
  var alt = cert && cert.subjectaltname;
  var dns = [], ips = [];
  hostname = String(hostname);
  if (alt) {
    alt = String(alt);
    (alt.indexOf('"') >= 0 ? splitEscapedAltNames(alt) : alt.split(", ")).forEach(function (entry) {
      if (entry.indexOf("DNS:") === 0) dns.push(entry.slice(4));
      else if (entry.indexOf("IP Address:") === 0) ips.push(entry.slice(11));
    });
  }
  var reason;
  if (net.isIP(hostname)) {
    var want = hostname.toLowerCase();
    if (!ips.some(function (ip) { return ip.toLowerCase() === want; })) {
      reason = "IP: " + hostname + " is not in the cert's list: " + ips.join(", ");
    }
  } else {
    var host = hostname.toLowerCase().replace(/\.$/, "");
    if (dns.length > 0) {
      if (!dns.some(function (d) { return hostMatches(host, d); })) {
        reason = "Host: " + hostname + ". is not in the cert's altnames: " + alt;
      }
    } else if (subject && subject.CN !== undefined) {
      var cns = Array.isArray(subject.CN) ? subject.CN : [subject.CN];
      if (!cns.some(function (cn) { return hostMatches(host, cn); })) {
        reason = "Host: " + hostname + ". is not cert's CN: " + cns.join(", ");
      }
    } else {
      reason = "Cert does not contain a DNS name";
    }
  }
  if (reason === undefined) return undefined;
  var err = codeError(Error, "Hostname/IP does not match certificate's altnames: " + reason, "ERR_TLS_CERT_ALTNAME_INVALID");
  err.reason = reason;
  err.host = hostname;
  err.cert = cert;
  return err;
}

// Sets `out.ALPNProtocols` to `protocols` (a list of names, or the wire
// format already) in the wire format.
function convertALPNProtocols(protocols, out) {
  if (Array.isArray(protocols)) {
    var parts = protocols.map(function (p) {
      var b = Buf.from(String(p));
      if (b.length > 255) {
        throw codeError(RangeError, 'The byte length of the protocol at index ' + protocols.indexOf(p) + ' exceeds the maximum length. It must be <= 255. Received ' + b.length, "ERR_OUT_OF_RANGE");
      }
      return Buf.concat([Buf.from([b.length]), b]);
    });
    out.ALPNProtocols = Buf.concat(parts);
  } else if (ArrayBuffer.isView(protocols)) {
    out.ALPNProtocols = Buf.from(protocols.buffer.slice(protocols.byteOffset, protocols.byteOffset + protocols.byteLength));
  }
}

// (A secure pair over a raw stream: long deprecated, and not provided.)
var createSecurePair = deprecated(function createSecurePair() {
  throw codeError(Error, "The createSecurePair() method is not implemented", "ERR_METHOD_NOT_IMPLEMENTED");
}, "tls.createSecurePair() is deprecated. Please use tls.TLSSocket instead.", "DEP0064");
// (Node's declares four parameters.)
Object.defineProperty(SecureContext, "length", { value: 4 });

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
  convertALPNProtocols: convertALPNProtocols,
  createSecurePair: createSecurePair,
  getCiphers: null
};
exports.getCiphers = function () { return CIPHERS.slice(); };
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
