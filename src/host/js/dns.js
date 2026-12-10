// node:dns (ROADMAP §4.5): `lookup` through the system resolver (std's
// address lookup, on the I/O pool — src/host/net.rs), and the query
// functions Node runs over c-ares — `resolve*`, `reverse`, `Resolver`,
// `getServers` / `setServers` — over kataan's own stub resolver
// (src/host/dns.rs: UDP, TCP for truncated answers), with their promise
// forms. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var net = lib.net;
var tick = function (f, a, b, c) { g.process.nextTick(f, a, b, c); };
var order = "verbatim";
// (getaddrinfo hint values: glibc's on Linux, the BSD / Windows ones elsewhere.)
var LINUX = g.process.platform === "linux";
var ORDERS = ["ipv4first", "ipv6first", "verbatim"];

function typeErr(name, expected, v) {
  var got = v === null ? "null" : v === undefined ? "undefined" : "type " + typeof v + " (" + String(v) + ")";
  var e = new TypeError('The "' + name + '" argument must be ' + expected + ". Received " + got);
  e.code = "ERR_INVALID_ARG_TYPE";
  return e;
}

// The family, `all` and order of lookup options (a number or an object).
function parseOptions(options) {
  var o = { family: 0, all: false, order: order };
  if (typeof options === "number") o.family = options;
  else if (options !== null && typeof options === "object") {
    var f = options.family;
    if (f === "IPv4") f = 4;
    else if (f === "IPv6") f = 6;
    if (f !== undefined) o.family = f;
    o.all = !!options.all;
    if (options.order !== undefined) o.order = options.order;
    else if (options.verbatim === false) o.order = "ipv4first";
  }
  if (o.family !== 0 && o.family !== 4 && o.family !== 6) {
    var e = new TypeError("The property 'options.family' must be one of: 0, 4, 6. Received " + String(o.family));
    e.code = "ERR_INVALID_ARG_VALUE";
    throw e;
  }
  return o;
}

function sorted(list, ord) {
  if (ord === "verbatim") return list;
  var first = ord === "ipv4first" ? 4 : 6;
  return list.filter(function (p) { return p[1] === first; }).concat(list.filter(function (p) { return p[1] !== first; }));
}

// Calls `done(err, [[address, family], ...])`.
function resolveList(hostname, o, done) {
  if (!hostname) { tick(done, null, []); return; }
  var ip = net.isIP(hostname);
  if (ip) {
    tick(done, null, o.family === 0 || o.family === ip ? [[hostname, ip]] : []);
    return;
  }
  h.dnsLookup(hostname, o.family, function (err, list) {
    if (err) done(err);
    else done(null, sorted(list, o.order));
  });
}

function lookup(hostname, options, callback) {
  if (typeof options === "function") { callback = options; options = 0; }
  if (typeof callback !== "function") throw typeErr("callback", "of type function", callback);
  if (hostname && typeof hostname !== "string") throw typeErr("hostname", "of type string", hostname);
  var o = parseOptions(options);
  resolveList(hostname, o, function (err, list) {
    if (err) { callback(err); return; }
    if (o.all) {
      callback(null, list.map(function (p) { return { address: p[0], family: p[1] }; }));
    } else if (list.length === 0) {
      callback(null, null, o.family === 6 ? 6 : 4);
    } else {
      callback(null, list[0][0], list[0][1]);
    }
  });
  return {};
}

function setDefaultResultOrder(o) {
  if (ORDERS.indexOf(o) < 0) {
    var e = new TypeError("The argument 'order' must be one of: 'verbatim', 'ipv4first', 'ipv6first'. Received '" + String(o) + "'");
    e.code = "ERR_INVALID_ARG_VALUE";
    throw e;
  }
  order = o;
}
function getDefaultResultOrder() { return order; }

// ------------------------------------------------------------ queries

var CODES = {
  NODATA: "ENODATA", FORMERR: "EFORMERR", SERVFAIL: "ESERVFAIL", NOTFOUND: "ENOTFOUND",
  NOTIMP: "ENOTIMP", REFUSED: "EREFUSED", BADQUERY: "EBADQUERY", BADNAME: "EBADNAME",
  BADFAMILY: "EBADFAMILY", BADRESP: "EBADRESP", CONNREFUSED: "ECONNREFUSED",
  TIMEOUT: "ETIMEOUT", EOF: "EOF", FILE: "EFILE", NOMEM: "ENOMEM", DESTRUCTION: "EDESTRUCTION",
  BADSTR: "EBADSTR", BADFLAGS: "EBADFLAGS", NONAME: "ENONAME", BADHINTS: "EBADHINTS",
  NOTINITIALIZED: "ENOTINITIALIZED", LOADIPHLPAPI: "ELOADIPHLPAPI",
  ADDRGETNETWORKPARAMS: "EADDRGETNETWORKPARAMS", CANCELLED: "ECANCELLED"
};

function dnsException(code, syscall, hostname) {
  var e = new Error(syscall + " " + code + (hostname ? " " + hostname : ""));
  e.errno = undefined;
  e.code = code;
  e.syscall = syscall;
  if (hostname) e.hostname = hostname;
  return e;
}

function invalidArg(name, value) {
  var e = new TypeError("The argument '" + name + "' is invalid. Received " + JSON.stringify(value).replace(/"/g, "'"));
  e.code = "ERR_INVALID_ARG_VALUE";
  return e;
}

// `[address, port]` pairs of the system's servers, read on first use.
var systemServers = null;
function defaultServers() {
  if (systemServers === null) systemServers = h.dnsSystemServers();
  return systemServers.map(function (p) { return [p[0], p[1]]; });
}

// "1.2.3.4", "1.2.3.4:53", "::1", "[::1]:53" -> [address, port]
function parseServer(s) {
  if (typeof s !== "string") throw typeErr("servers[0]", "of type string", s);
  var m, addr, port = 53;
  if ((m = /^\[([^\]]+)\](?::(\d+))?$/.exec(s))) { addr = m[1]; if (m[2]) port = Number(m[2]); }
  else if ((m = /^([^:]+):(\d+)$/.exec(s))) { addr = m[1]; port = Number(m[2]); }
  else addr = s;
  if (!net.isIP(addr) || port < 0 || port > 65535) {
    var e = new TypeError("Invalid IP address: " + s);
    e.code = "ERR_INVALID_IP_ADDRESS";
    throw e;
  }
  return [addr, port];
}

function formatServer(p) {
  if (p[1] === 53) return p[0];
  return net.isIPv6(p[0]) ? "[" + p[0] + "]:" + p[1] : p[0] + ":" + p[1];
}

// The syscall names Node's errors carry, per record type.
var SYSCALLS = {
  A: "queryA", AAAA: "queryAaaa", ANY: "queryAny", CAA: "queryCaa", CNAME: "queryCname",
  MX: "queryMx", NAPTR: "queryNaptr", NS: "queryNs", PTR: "queryPtr", SOA: "querySoa",
  SRV: "querySrv", TXT: "queryTxt"
};

function caaValue(r) {
  var o = { critical: r.critical };
  o[r.tag] = r.value;
  return o;
}

// The records of `type` among `records`, shaped as Node returns them.
function shape(type, records, ttl) {
  var out = [];
  for (var i = 0; i < records.length; i++) {
    var r = records[i];
    if (type !== "ANY" && r.type !== type) continue;
    switch (type) {
      case "A": case "AAAA":
        out.push(ttl ? { address: r.address, ttl: r.ttl } : r.address);
        break;
      case "CNAME": case "NS": case "PTR":
        out.push(r.value);
        break;
      case "MX": out.push({ exchange: r.exchange, priority: r.priority }); break;
      case "TXT": out.push(r.entries); break;
      case "SRV": out.push({ name: r.name, port: r.port, priority: r.priority, weight: r.weight }); break;
      case "CAA": out.push(caaValue(r)); break;
      case "NAPTR":
        out.push({ flags: r.flags, service: r.service, regexp: r.regexp, replacement: r.replacement,
          order: r.order, preference: r.preference });
        break;
      case "SOA":
        return { nsname: r.nsname, hostmaster: r.hostmaster, serial: r.serial, refresh: r.refresh,
          retry: r.retry, expire: r.expire, minttl: r.minttl };
      case "ANY": {
        var a = anyValue(r);
        if (a) out.push(a);
        break;
      }
    }
  }
  return out;
}

function anyValue(r) {
  switch (r.type) {
    case "A": case "AAAA": return { address: r.address, ttl: r.ttl, type: r.type };
    case "CNAME": case "NS": case "PTR": return { value: r.value, type: r.type };
    case "MX": return { exchange: r.exchange, priority: r.priority, type: "MX" };
    case "TXT": return { entries: r.entries, type: "TXT" };
    case "SRV": return { name: r.name, port: r.port, priority: r.priority, weight: r.weight, type: "SRV" };
    case "NAPTR":
      return { flags: r.flags, service: r.service, regexp: r.regexp, replacement: r.replacement,
        order: r.order, preference: r.preference, type: "NAPTR" };
    case "SOA":
      return { nsname: r.nsname, hostmaster: r.hostmaster, serial: r.serial, refresh: r.refresh,
        retry: r.retry, expire: r.expire, minttl: r.minttl, type: "SOA" };
    case "CAA": { var o = caaValue(r); o.type = "CAA"; return o; }
  }
  return null;
}

// What a resolver keeps: its servers, timeout / tries and pending queries
// (a record shared by the callback and promise default resolvers).
function resolverState(options) {
  options = options || {};
  var t = options.timeout === undefined ? -1 : options.timeout;
  if (typeof t !== "number" || t % 1 !== 0 || t < -1) {
    var e = new RangeError('The value of "options.timeout" is out of range. It must be >= -1 && <= 2147483647. Received ' + String(t));
    e.code = "ERR_OUT_OF_RANGE";
    throw e;
  }
  return { timeout: t === -1 ? 2000 : t, tries: options.tries === undefined ? 4 : options.tries, servers: null, pending: [] };
}
var kState = Symbol("kataan.dnsResolver");
// The servers / cancel half both Resolver classes share, as Node's do.
class ResolverBase {
  constructor(options = undefined) {
    this[kState] = resolverState(options);
  }
  cancel() {
    var st = this[kState];
    var list = st.pending;
    st.pending = [];
    for (var i = 0; i < list.length; i++) {
      var q = list[i];
      q.cancelled = true;
      if (q.id !== undefined) h.refSource(q.id, false);
      tick(q.callback, dnsException("ECANCELLED", q.syscall, q.name));
    }
  }
  getServers() {
    return (this[kState].servers || defaultServers()).map(formatServer);
  }
  setServers(servers) {
    if (!Array.isArray(servers)) throw typeErr("servers", "an instance of Array", servers);
    this[kState].servers = servers.map(parseServer);
  }
  // (Queries go out from the system's choice of address.)
  setLocalAddress(ipv4, ipv6) {}
}
class Resolver extends ResolverBase {
  constructor(options = undefined) {
    super(options);
  }
}

// Runs one query; `callback(err, records)` with Node's error on failure.
function runQuery(resolver, name, type, syscall, callback) {
  var st = resolver[kState];
  var q = { cancelled: false, callback: callback, syscall: syscall, name: name };
  st.pending.push(q);
  q.id = h.dnsQuery(name, type, st.servers || defaultServers(), st.timeout, st.tries, function (code, records) {
    var at = st.pending.indexOf(q);
    if (at !== -1) st.pending.splice(at, 1);
    if (q.cancelled) return;
    if (code) callback(dnsException(code, syscall, name));
    else callback(null, records);
  });
}

function checkName(name) {
  if (typeof name !== "string") throw typeErr("name", "of type string", name);
}
function checkCallback(cb) {
  if (typeof cb !== "function") throw typeErr("callback", "of type function", cb);
}

// The `resolveX(name[, options], callback)` method for record type `type`.
function resolver(type) {
  var f = function (name, callback) {
    var options;
    if (arguments.length > 2) { options = callback; callback = arguments[2]; }
    if (typeof options === "function") { callback = options; options = undefined; }
    checkName(name);
    checkCallback(callback);
    var ttl = !!(options && options.ttl);
    var syscall = SYSCALLS[type];
    runQuery(this, name, type, syscall, function (err, records) {
      if (err) { callback(err); return; }
      var out = shape(type, records, ttl);
      if (type !== "SOA" ? out.length === 0 : !out || Array.isArray(out)) {
        callback(dnsException("ENODATA", syscall, name));
        return;
      }
      callback(null, out);
    });
    return {};
  };
  Object.defineProperty(f, "name", { value: QUERY_NAME[type] });
  return f;
}

var QUERY_NAME = {
  A: "queryA", AAAA: "queryAaaa", ANY: "queryAny", CAA: "queryCaa", CNAME: "queryCname", MX: "queryMx",
  NAPTR: "queryNaptr", NS: "queryNs", PTR: "queryPtr", SOA: "querySoa", SRV: "querySrv", TXT: "queryTxt"
};
var TYPES = ["A", "AAAA", "ANY", "CAA", "CNAME", "MX", "NAPTR", "NS", "PTR", "SOA", "SRV", "TXT"];
var METHOD = {
  A: "resolve4", AAAA: "resolve6", ANY: "resolveAny", CAA: "resolveCaa", CNAME: "resolveCname",
  MX: "resolveMx", NAPTR: "resolveNaptr", NS: "resolveNs", PTR: "resolvePtr", SOA: "resolveSoa",
  SRV: "resolveSrv", TXT: "resolveTxt"
};
TYPES.forEach(function (t) { Resolver.prototype[METHOD[t]] = resolver(t); });
Resolver.prototype.resolve = function resolve(name, rrtype, callback) {
  if (typeof rrtype === "function") { callback = rrtype; rrtype = "A"; }
  else if (rrtype === undefined) rrtype = "A";
  if (typeof rrtype !== "string") throw typeErr("rrtype", "of type string", rrtype);
  if (TYPES.indexOf(rrtype) < 0) throw invalidArg("rrtype", rrtype);
  return this[METHOD[rrtype]](name, callback);
};
Resolver.prototype.reverse = function getHostByAddr(ip, callback) {
  checkCallback(callback);
  var qname = typeof ip === "string" ? h.dnsReverseName(ip) : null;
  if (qname === null) throw dnsException("EINVAL", "getHostByAddr", String(ip));
  runQuery(this, qname, "PTR", "getHostByAddr", function (err, records) {
    if (err) { err.hostname = ip; err.message = "getHostByAddr " + err.code + " " + ip; callback(err); return; }
    callback(null, shape("PTR", records, false));
  });
  return {};
};

// The module-level functions share one default resolver.
var defaultResolver = new Resolver();
function defaultResolverSetServers(servers) {
  defaultResolver.setServers(servers);
}

// --------------------------------------------------------- lookupService

// The system's hosts and services databases (getnameinfo's sources).
var ETC = g.process.platform === "win32" ? (g.process.env.SystemRoot || "C:\\Windows") + "\\System32\\drivers\\etc\\" : "/etc/";
function readEtc(name) {
  try { return lib.fs.readFileSync(ETC + name, "latin1"); } catch (e) { return ""; }
}
function hostsName(address) {
  var lines = readEtc("hosts").split(/\r?\n/);
  for (var i = 0; i < lines.length; i++) {
    var w = lines[i].replace(/#.*/, "").trim().split(/\s+/);
    if (w.length > 1 && w[0] === address) return w[1];
  }
  return null;
}
function serviceName(port) {
  var lines = readEtc("services").split(/\r?\n/);
  for (var i = 0; i < lines.length; i++) {
    var w = lines[i].replace(/#.*/, "").trim().split(/\s+/);
    if (w.length > 1 && w[1] === port + "/tcp") return w[0];
  }
  return String(port);
}

function lookupService(address, port, callback) {
  if (arguments.length !== 3) {
    var me = new TypeError('The "address", "port", and "callback" arguments must be specified');
    me.code = "ERR_MISSING_ARGS";
    throw me;
  }
  if (!net.isIP(address)) throw invalidArg("address", address);
  if (typeof port !== "number" || port % 1 !== 0 || port < 0 || port > 65535) {
    var pe = new RangeError("Port should be >= 0 and < 65536. Received " + (typeof port === "number" ? "type number (" + port + ")" : typeof port) + ".");
    pe.code = "ERR_SOCKET_BAD_PORT";
    throw pe;
  }
  checkCallback(callback);
  var svc = serviceName(port);
  var host = hostsName(address);
  if (host) { tick(callback, null, host, svc); return {}; }
  defaultResolver.reverse(address, function (err, names) {
    callback(null, !err && names.length ? names[0] : address, svc);
  });
  return {};
}

// The promise API: the same queries, settled instead of called back.
var PromiseResolver = class Resolver extends ResolverBase {
  constructor(options = undefined) {
    super(options);
  }
};
function settled(self, method, args) {
  return new Promise(function (resolve, reject) {
    args.push(function (err, v) { if (err) reject(err); else resolve(v); });
    try { method.apply(self, args); } catch (e) { reject(e); }
  });
}
TYPES.forEach(function (t) {
  var f = function (name, options) {
    return settled(this, Resolver.prototype[METHOD[t]], Array.prototype.slice.call(arguments));
  };
  Object.defineProperty(f, "name", { value: QUERY_NAME[t] });
  PromiseResolver.prototype[METHOD[t]] = f;
});
PromiseResolver.prototype.reverse = function getHostByAddr(ip, options) {
  return settled(this, Resolver.prototype.reverse, [ip]);
};
// (`resolve(name)` defaults to A; the callback form's argument shuffle
// needs the explicit type here.)
PromiseResolver.prototype.resolve = function resolve(name, rrtype) {
  return settled(this, Resolver.prototype.resolve, [name, rrtype === undefined ? "A" : rrtype]);
};
// (The promise default resolver is the callback one's twin: same servers.)
var defaultPromiseResolver = new PromiseResolver();
defaultPromiseResolver[kState] = defaultResolver[kState];

var promises = {
  lookup: function lookup(hostname, options) {
    if (hostname && typeof hostname !== "string") return Promise.reject(typeErr("hostname", "of type string", hostname));
    var o;
    try { o = parseOptions(options); } catch (e) { return Promise.reject(e); }
    return new Promise(function (resolve, reject) {
      resolveList(hostname, o, function (err, list) {
        if (err) { reject(err); return; }
        if (o.all) resolve(list.map(function (p) { return { address: p[0], family: p[1] }; }));
        else if (list.length === 0) resolve({ address: null, family: o.family === 6 ? 6 : 4 });
        else resolve({ address: list[0][0], family: list[0][1] });
      });
    });
  },
  setDefaultResultOrder: setDefaultResultOrder,
  getDefaultResultOrder: getDefaultResultOrder,
  Resolver: PromiseResolver
};
promises.lookupService = function lookupService(address, port) {
  return new Promise(function (resolve, reject) {
    try {
      api.lookupService(address, port, function (err, hostname, service) {
        if (err) reject(err); else resolve({ hostname: hostname, service: service });
      });
    } catch (e) { reject(e); }
  });
};
var QUERY_FNS = TYPES.map(function (t) { return METHOD[t]; }).concat(["resolve", "reverse", "getServers"]);
QUERY_FNS.forEach(function (n) { promises[n] = PromiseResolver.prototype[n].bind(defaultPromiseResolver); });
promises.setServers = function defaultResolverSetServers(servers) { defaultResolver.setServers(servers); };
Object.keys(CODES).forEach(function (k) { promises[k] = CODES[k]; });

var api = {
  ADDRCONFIG: LINUX ? 32 : 1024,
  ALL: LINUX ? 16 : 256,
  V4MAPPED: LINUX ? 8 : 2048,
  getDefaultResultOrder: getDefaultResultOrder,
  lookup: lookup,
  lookupService: lookupService,
  get promises() { return promises; },
  setDefaultResultOrder: setDefaultResultOrder,
  Resolver: Resolver
};
QUERY_FNS.forEach(function (n) { api[n] = Resolver.prototype[n].bind(defaultResolver); });
api.setServers = defaultResolverSetServers;
Object.keys(CODES).forEach(function (k) { api[k] = CODES[k]; });
return api;
})
