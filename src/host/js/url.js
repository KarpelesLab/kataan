// `node:url`: the WHATWG `URL` / `URLSearchParams` globals, and Node's legacy
// API (`url.parse` / `format` / `resolve`, the `Url` objects they work on),
// `domainToASCII` / `domainToUnicode` and `urlToHttpOptions`. (The loader
// adds `fileURLToPath` / `pathToFileURL`, which follow this platform's path
// rules: src/host/cjs.rs.)
(function (lib, h) {
"use strict";
var g = globalThis;

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function received(v) {
  if (v === null || v === undefined) return " Received " + v;
  if (typeof v === "function") return " Received function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    var c = v.constructor;
    return " Received " + (c && c.name ? "an instance of " + c.name : "an object");
  }
  return " Received type " + typeof v + " (" + (typeof v === "string" ? "'" + v + "'" : String(v)) + ")";
}
var qs;
function querystring() { return qs || (qs = g[Symbol.for("kataan.cjs")].builtin("querystring")); }

// ------------------------------------------------------------- legacy Url
function Url() {
  this.protocol = null;
  this.slashes = null;
  this.auth = null;
  this.host = null;
  this.port = null;
  this.hostname = null;
  this.hash = null;
  this.search = null;
  this.query = null;
  this.pathname = null;
  this.path = null;
  this.href = null;
}

var SLASHED = { http: true, https: true, ftp: true, gopher: true, file: true, ws: true, wss: true };
var HOSTLESS = { javascript: true };
var PROTOCOL = /^[a-z0-9.+-]+:/i;
var PORT = /:[0-9]*$/;
// Characters escaped wherever they appear outside the host.
var AUTO_ESCAPE = { "\t": "%09", "\n": "%0A", "\r": "%0D", " ": "%20", "\"": "%22", "'": "%27",
  "<": "%3C", ">": "%3E", "\\": "%5C", "^": "%5E", "`": "%60", "{": "%7B", "|": "%7C", "}": "%7D" };
var HOST_END = ["/", "?", "#", "\\"];
// What may not appear in a hostname: the rest moves into the path.
var NON_HOST = /[^A-Za-z0-9_.+\-:\[\]\u0080-￿%]/;
var HOSTNAME_MAX = 255;

function bare(proto) { return proto ? proto.slice(0, -1).toLowerCase() : proto; }

Url.prototype.parse = function parse(url, parseQueryString, slashesDenoteHost) {
  if (typeof url !== "string") {
    throw codeError(TypeError, 'The "url" argument must be of type string.' + received(url), "ERR_INVALID_ARG_TYPE");
  }
  // Backslashes before the query or hash are slashes; surrounding spaces go.
  var rest = url.trim();
  var cut = rest.search(/[?#]/);
  var head = cut < 0 ? rest : rest.slice(0, cut);
  rest = head.replace(/\\/g, "/") + (cut < 0 ? "" : rest.slice(cut));

  // A bare path (the common case): no protocol or host to find.
  if (!slashesDenoteHost && /^\/[^\/]?[^#?\s]*(\?[^#\s]*)?$/.test(rest) && rest.slice(0, 2) !== "//") {
    var q = rest.indexOf("?");
    this.path = rest;
    this.href = rest;
    this.pathname = q < 0 ? rest : rest.slice(0, q);
    if (q >= 0) {
      this.search = rest.slice(q);
      this.query = parseQueryString ? querystring().parse(this.search.slice(1)) : this.search.slice(1);
    } else if (parseQueryString) {
      this.search = "";
      this.query = {};
    }
    return this;
  }

  var proto = PROTOCOL.exec(rest);
  var lowerProto;
  if (proto) {
    proto = proto[0];
    lowerProto = proto.toLowerCase();
    this.protocol = lowerProto;
    rest = rest.slice(proto.length);
  }

  var slashes;
  if (slashesDenoteHost || proto || /^\/\/[^@\/]+@[^@\/]+/.test(rest)) {
    slashes = rest.slice(0, 2) === "//";
    if (slashes && !(proto && HOSTLESS[bare(lowerProto)])) {
      rest = rest.slice(2);
      this.slashes = true;
    }
  }

  if (!HOSTLESS[bare(lowerProto)] && (slashes || (proto && !SLASHED[bare(lowerProto)]))) {
    // The host runs to the first of `/ ? #`; the auth is before its last `@`.
    var hostEnd = -1;
    for (var i = 0; i < HOST_END.length; i++) {
      var at = rest.indexOf(HOST_END[i]);
      if (at !== -1 && (hostEnd === -1 || at < hostEnd)) hostEnd = at;
    }
    var atSign = hostEnd === -1 ? rest.lastIndexOf("@") : rest.lastIndexOf("@", hostEnd);
    if (atSign !== -1) {
      this.auth = decodeURIComponent(rest.slice(0, atSign));
      rest = rest.slice(atSign + 1);
    }
    hostEnd = -1;
    for (i = 0; i < HOST_END.length; i++) {
      at = rest.indexOf(HOST_END[i]);
      if (at !== -1 && (hostEnd === -1 || at < hostEnd)) hostEnd = at;
    }
    if (hostEnd === -1) hostEnd = rest.length;
    this.host = rest.slice(0, hostEnd);
    rest = rest.slice(hostEnd);
    this.parseHost();
    if (typeof this.hostname !== "string") this.hostname = "";
    var hostname = this.hostname;
    var ipv6 = hostname[0] === "[" && hostname[hostname.length - 1] === "]";
    if (!ipv6) {
      // A hostname stops at its first character no host can hold.
      var bad = hostname.search(NON_HOST);
      if (bad !== -1) {
        rest = hostname.slice(bad) + rest;
        hostname = hostname.slice(0, bad);
      }
    }
    if (hostname.length > HOSTNAME_MAX) hostname = "";
    else hostname = hostname.toLowerCase();
    if (!ipv6 && /[^\x00-\x7f]/.test(hostname)) hostname = domainToASCII(hostname);
    var p = this.port ? ":" + this.port : "";
    this.hostname = hostname;
    this.host = hostname + p;
    if (ipv6) {
      this.hostname = hostname.slice(1, -1);
      if (rest[0] !== "/") rest = "/" + rest;
    }
  }

  // Escape what may not stand in a URL, except in `javascript:` ones.
  if (!HOSTLESS[bare(lowerProto)]) {
    var escaped = "";
    for (i = 0; i < rest.length; i++) {
      var c = rest[i];
      escaped += AUTO_ESCAPE[c] !== undefined ? AUTO_ESCAPE[c] : c;
    }
    rest = escaped;
  }

  var hash = rest.indexOf("#");
  if (hash !== -1) {
    this.hash = rest.slice(hash);
    rest = rest.slice(0, hash);
  }
  var qm = rest.indexOf("?");
  if (qm !== -1) {
    this.search = rest.slice(qm);
    this.query = rest.slice(qm + 1);
    if (parseQueryString) this.query = querystring().parse(this.query);
    rest = rest.slice(0, qm);
  } else if (parseQueryString) {
    this.search = "";
    this.query = {};
  }
  if (rest) this.pathname = rest;
  if (SLASHED[bare(lowerProto)] && this.hostname && !this.pathname) this.pathname = "/";
  if (this.pathname || this.search) this.path = (this.pathname || "") + (this.search || "");
  this.href = this.format();
  return this;
};

Url.prototype.parseHost = function parseHost() {
  var host = this.host;
  var port = PORT.exec(host);
  if (port) {
    port = port[0];
    if (port !== ":") this.port = port.slice(1);
    host = host.slice(0, host.length - port.length);
  }
  if (host) this.hostname = host;
};

function escapeAuth(auth) {
  return encodeURIComponent(auth).replace(/%3A/gi, ":");
}

Url.prototype.format = function format() {
  var auth = this.auth || "";
  if (auth) auth = escapeAuth(auth) + "@";
  var protocol = this.protocol || "";
  var pathname = this.pathname || "";
  var hash = this.hash || "";
  var host = "";
  var query = "";
  if (this.host) host = auth + this.host;
  else if (this.hostname) {
    host = auth + (this.hostname.indexOf(":") === -1 || this.hostname[0] === "[" ? this.hostname : "[" + this.hostname + "]");
    if (this.port) host += ":" + this.port;
  }
  if (this.query !== null && typeof this.query === "object") query = querystring().stringify(this.query);
  var search = this.search || (query && "?" + query) || "";
  if (protocol && protocol.charCodeAt(protocol.length - 1) !== 58) protocol += ":";
  pathname = pathname.replace(/[#?]/g, encodeURIComponent);
  search = search.replace(/#/g, "%23");
  if (this.slashes || ((!protocol || SLASHED[bare(protocol)]) && host !== "")) {
    host = "//" + host;
    if (pathname && pathname[0] !== "/") pathname = "/" + pathname;
  } else if (protocol.length >= 4 && protocol.slice(0, 4) === "file" && !host) {
    host = "//";
  }
  if (hash && hash[0] !== "#") hash = "#" + hash;
  if (search && search[0] !== "?") search = "?" + search;
  return protocol + host + pathname + search + hash;
};

Url.prototype.resolve = function resolve(relative) {
  return this.resolveObject(urlParse(relative, false, true)).format();
};

// RFC 3986 section 5.2.4: the path with its `.` and `..` segments applied.
function removeDots(path) {
  var out = [];
  var segs = path.split("/");
  for (var i = 0; i < segs.length; i++) {
    var s = segs[i];
    if (s === ".") { if (i === segs.length - 1) out.push(""); continue; }
    if (s === "..") {
      if (out.length > 1 || (out.length === 1 && out[0] !== "")) out.pop();
      if (i === segs.length - 1) out.push("");
      continue;
    }
    out.push(s);
  }
  var r = out.join("/");
  if (path[0] === "/" && r[0] !== "/") r = "/" + r;
  return r;
}

Url.prototype.resolveObject = function resolveObject(relative) {
  if (typeof relative === "string") relative = urlParse(relative, false, true);
  var result = new Url();
  var self = this;
  Object.keys(this).forEach(function (k) { result[k] = self[k]; });
  result.hash = relative.hash;
  if (relative.href === "") {
    result.href = result.format();
    return result;
  }
  // Another scheme (or a network-path reference): the relative URL stands.
  var relProto = relative.protocol;
  if ((relative.slashes && !relProto) || (relProto && relProto !== result.protocol)) {
    Object.keys(relative).forEach(function (k) { if (k !== "protocol" || relProto) result[k] = relative[k]; });
    if (!relProto) result.protocol = this.protocol;
    if (SLASHED[bare(result.protocol)] && result.hostname && !result.pathname) {
      result.pathname = "/";
      result.path = result.pathname + (result.search || "");
    }
    result.href = result.format();
    return result;
  }
  if (relative.pathname && relative.pathname[0] === "/") {
    result.pathname = removeDots(relative.pathname);
    result.search = relative.search;
    result.query = relative.query;
  } else if (relative.pathname) {
    var base = result.pathname || (result.host ? "/" : "");
    var dir = base.slice(0, base.lastIndexOf("/") + 1);
    var merged = dir + relative.pathname;
    result.pathname = base[0] === "/" || result.host ? removeDots(merged) : removeDots(merged).replace(/^\//, "");
    result.search = relative.search;
    result.query = relative.query;
  } else if (relative.search !== null && relative.search !== undefined) {
    result.search = relative.search;
    result.query = relative.query;
  }
  if (result.pathname === "") result.pathname = null;
  result.path = result.pathname || result.search ? (result.pathname || "") + (result.search || "") : null;
  result.href = result.format();
  return result;
};

function urlParse(url, parseQueryString, slashesDenoteHost) {
  if (url instanceof Url) return url;
  var u = new Url();
  u.parse(url, parseQueryString, slashesDenoteHost);
  return u;
}
function urlFormat(urlObject, options) {
  if (typeof urlObject === "string") urlObject = urlParse(urlObject);
  else if (urlObject === null || typeof urlObject !== "object") {
    throw codeError(TypeError, 'The "urlObject" argument must be one of type object or string.' + received(urlObject), "ERR_INVALID_ARG_TYPE");
  } else if (urlObject instanceof g.URL) {
    // The WHATWG URL, with `auth` / `fragment` / `search` / `unicode` options.
    var o = options || {};
    var u = new g.URL(urlObject.href);
    if (o.auth === false) { u.username = ""; u.password = ""; }
    if (o.fragment === false) u.hash = "";
    if (o.search === false) u.search = "";
    var out = u.href;
    if (o.unicode) out = out.replace(u.hostname, domainToUnicode(u.hostname));
    return out;
  }
  return Url.prototype.format.call(urlObject);
}
function urlResolve(source, relative) { return urlParse(source, false, true).resolve(relative); }
function urlResolveObject(source, relative) {
  if (!source) return relative;
  return urlParse(source, false, true).resolveObject(relative);
}

// RFC 3492 Punycode, for the IDNA labels of a domain.
var BASE = 36, TMIN = 1, TMAX = 26, SKEW = 38, DAMP = 700;
function adapt(delta, points, first) {
  delta = first ? Math.floor(delta / DAMP) : delta >> 1;
  delta += Math.floor(delta / points);
  var k = 0;
  for (; delta > ((BASE - TMIN) * TMAX) >> 1; k += BASE) delta = Math.floor(delta / (BASE - TMIN));
  return k + Math.floor((BASE - TMIN + 1) * delta / (delta + SKEW));
}
function digit(d) { return String.fromCharCode(d < 26 ? d + 97 : d + 22); }
function punyEncode(label) {
  var cps = Array.from(label, function (c) { return c.codePointAt(0); });
  var out = cps.filter(function (c) { return c < 128; }).map(function (c) { return String.fromCharCode(c); }).join("");
  var basic = out.length, handled = basic;
  if (basic > 0) out += "-";
  var n = 128, delta = 0, bias = 72;
  while (handled < cps.length) {
    var m = Infinity;
    cps.forEach(function (c) { if (c >= n && c < m) m = c; });
    delta += (m - n) * (handled + 1);
    n = m;
    for (var i = 0; i < cps.length; i++) {
      var c = cps[i];
      if (c < n) delta++;
      if (c !== n) continue;
      var q = delta;
      for (var k = BASE; ; k += BASE) {
        var t = k <= bias ? TMIN : k >= bias + TMAX ? TMAX : k - bias;
        if (q < t) break;
        out += digit(t + (q - t) % (BASE - t));
        q = Math.floor((q - t) / (BASE - t));
      }
      out += digit(q);
      bias = adapt(delta, handled + 1, handled === basic);
      delta = 0;
      handled++;
    }
    delta++;
    n++;
  }
  return out;
}
function punyDecode(input) {
  var out = [], i = 0, n = 128, bias = 72;
  var b = input.lastIndexOf("-");
  if (b < 0) b = 0;
  for (var j = 0; j < b; j++) out.push(input.charCodeAt(j));
  for (var at = b > 0 ? b + 1 : 0; at < input.length;) {
    var old = i, w = 1;
    for (var k = BASE; ; k += BASE) {
      if (at >= input.length) throw new RangeError("Invalid input");
      var c = input.charCodeAt(at++);
      var d = c - 48 < 10 ? c - 22 : c - 65 < 26 ? c - 65 : c - 97 < 26 ? c - 97 : BASE;
      if (d >= BASE) throw new RangeError("Invalid input");
      i += d * w;
      var t = k <= bias ? TMIN : k >= bias + TMAX ? TMAX : k - bias;
      if (d < t) break;
      w *= BASE - t;
    }
    bias = adapt(i - old, out.length + 1, old === 0);
    n += Math.floor(i / (out.length + 1));
    i %= out.length + 1;
    out.splice(i++, 0, n);
  }
  return String.fromCodePoint.apply(null, out);
}
function domainToASCII(domain) {
  var d = String(domain).normalize("NFC").toLowerCase();
  var labels = d.split(/[.。．｡]/).map(function (l) {
    return /[^\x00-\x7f]/.test(l) ? "xn--" + punyEncode(l) : l;
  });
  var ascii = labels.join(".");
  try { return new g.URL("ws://" + ascii).hostname; } catch (e) { return ""; }
}
function domainToUnicode(domain) {
  var ascii = domainToASCII(domain);
  if (ascii === "") return "";
  return ascii.split(".").map(function (label) {
    if (label.slice(0, 4) !== "xn--") return label;
    try { return punyDecode(label.slice(4)); } catch (e) { return label; }
  }).join(".");
}

function urlToHttpOptions(url) {
  var hostname = url.hostname;
  var options = {
    __proto__: null,
    protocol: url.protocol,
    hostname: hostname && hostname[0] === "[" ? hostname.slice(1, -1) : hostname,
    hash: url.hash,
    search: url.search,
    pathname: url.pathname,
    path: (url.pathname || "") + (url.search || ""),
    href: url.href
  };
  if (url.port !== "") options.port = Number(url.port);
  if (url.username || url.password) {
    options.auth = decodeURIComponent(url.username) + ":" + decodeURIComponent(url.password);
  }
  return options;
}

return {
  URL: g.URL,
  URLSearchParams: g.URLSearchParams,
  Url: Url,
  domainToASCII: domainToASCII,
  domainToUnicode: domainToUnicode,
  format: urlFormat,
  parse: urlParse,
  resolve: urlResolve,
  resolveObject: urlResolveObject,
  urlToHttpOptions: urlToHttpOptions
};
})
