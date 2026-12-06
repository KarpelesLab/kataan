// node:dns (ROADMAP §4.5): `lookup` through the system resolver (std's
// address lookup, on the I/O pool — src/host/net.rs) and its promise form.
// The c-ares query functions (`resolve*`, `reverse`, `Resolver`) are not
// provided. Loaded on first use.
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
  getDefaultResultOrder: getDefaultResultOrder
};

return {
  ADDRCONFIG: LINUX ? 32 : 1024,
  ALL: LINUX ? 16 : 256,
  V4MAPPED: LINUX ? 8 : 2048,
  getDefaultResultOrder: getDefaultResultOrder,
  lookup: lookup,
  promises: promises,
  setDefaultResultOrder: setDefaultResultOrder
};
})
