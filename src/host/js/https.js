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
var TLS_KEYS = ["ca", "rejectUnauthorized", "servername", "ALPNProtocols"];
function Agent(options) {
  if (!(this instanceof Agent)) return new Agent(options);
  http.Agent.call(this, options);
  this.defaultPort = 443;
  this.protocol = "https:";
}
inherit(Agent, http.Agent);
Agent.prototype.createConnection = function createConnection(options, cb) {
  var o = Object.assign({}, options);
  if (!o.servername && o.servername !== "") o.servername = o.host;
  return tls.connect(o, cb);
};
Agent.prototype.getName = function getName(options) {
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

function request(url, options, cb) {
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
