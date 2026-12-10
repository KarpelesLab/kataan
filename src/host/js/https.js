// node:https (ROADMAP §4.5): node:http's server and client over node:tls
// sockets. Loaded on first use.
(function (lib, h) {
"use strict";
var http = lib.http;
var tls = lib.tls;
var internal = http._kataan;

function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}

// ------------------------------------------------------------ Agent
var TLS_KEYS = ["ca", "cert", "key", "pfx", "passphrase", "rejectUnauthorized", "servername", "ALPNProtocols", "ciphers", "minVersion", "maxVersion", "ecdhCurve"];
function Agent(options) {
  if (!(this instanceof Agent)) return new Agent(options);
  http.Agent.call(this, options);
  this.defaultPort = 443;
  this.protocol = "https:";
  this.maxCachedSessions = this.options.maxCachedSessions !== undefined ? this.options.maxCachedSessions : 100;
  this._sessionCache = { map: new Map() };
}
inherit(Agent, http.Agent);
// A new connection resumes the last TLS session of its kind (`maxCachedSessions`
// of them are kept; a failed connection forgets its own).
Agent.prototype.createConnection = function createConnection(port, host, options) {
  // (`(options[, cb])`, as the agent calls it, or `(port, host, options[, cb])`.)
  var cb;
  if (port !== null && typeof port === "object") { options = port; cb = host; }
  else { options = Object.assign({}, options, { port: port, host: host }); cb = arguments[3]; }
  var o = Object.assign({}, options);
  if (!o.servername && o.servername !== "") o.servername = o.host;
  var self = this, name = this.getName(o);
  if (!o.session && this.maxCachedSessions > 0) o.session = this._sessionCache.map.get(name);
  var s = tls.connect(o, cb);
  s.on("session", function (session) { self._cacheSession(name, session); });
  s.once("close", function (hadError) { if (hadError) self._sessionCache.map.delete(name); });
  return s;
};
Agent.prototype._cacheSession = function (name, session) {
  if (this.maxCachedSessions <= 0) return;
  var m = this._sessionCache.map;
  m.delete(name);
  if (m.size >= this.maxCachedSessions) m.delete(m.keys().next().value);
  m.set(name, session);
};
Agent.prototype.getName = function getName(options = {}) {
  var name = http.Agent.prototype.getName.call(this, options);
  for (var i = 0; i < TLS_KEYS.length; i++) {
    var v = options && options[TLS_KEYS[i]];
    name += ":" + (v === undefined ? "" : String(v).length > 64 ? String(v).length : String(v));
  }
  return name;
};

var globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

// ------------------------------------------------------------ Server
function Server(options, listener) {
  if (!(this instanceof Server)) return new Server(options, listener);
  if (typeof options === "function") { listener = options; options = {}; }
  options = Object.assign({ allowHalfOpen: true }, options || {});
  tls.Server.call(this, options);
  internal.httpInit(this, options, listener, "secureConnection");
}
inherit(Server, tls.Server);
internal.httpServerMethods(Server.prototype, tls.Server.prototype);

function createServer(options, listener) { return new Server(options, listener); }

function request(...args) {
  var url = args[0], options = args[1], cb = args[2];
  // (`request(options, cb)`, `request(url, cb)`, `request(url, options, cb)`.)
  if (typeof url === "string" || (typeof URL === "function" && url instanceof URL)) {
    if (typeof options === "function") { cb = options; options = {}; }
    return new http.ClientRequest(url, Object.assign({ _defaultAgent: globalAgent }, options), cb);
  }
  return new http.ClientRequest(Object.assign({ _defaultAgent: globalAgent }, url), options);
}
function get(url, options, cb) {
  var req = request(url, options, cb);
  req.end();
  return req;
}

void h;
return {
  Agent: Agent,
  Server: Server,
  createServer: createServer,
  get: get,
  globalAgent: globalAgent,
  request: request
};
})
