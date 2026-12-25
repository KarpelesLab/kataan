// node:http2 (ROADMAP §4.5): HTTP/2 sessions and streams over node:net
// (h2c, prior knowledge) and node:tls (ALPN `h2`) sockets. The protocol —
// framing, HPACK, flow control, the stream state machine — runs in Rust
// (src/host/http2/), driven from here: what a socket reads goes to the
// native session, what it produces is written back, and its events become
// the session / stream events of Node's API, plus the compatibility
// request / response objects. A stream's receive window is given back as
// its reader takes the data (so a paused stream stalls its sender), as
// Node does. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var stream = lib.stream;
var Duplex = stream.Duplex;
var Readable = stream.Readable;
var net = lib.net;
var Buf = g.Buffer;
var H = h.http2;
var tick = function (f, a, b, c, d, e) { g.process.nextTick(f, a, b, c, d, e); };
var later = function (f, a, b) { return g.setImmediate(f, a, b); };

function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}
function getters(proto, map) {
  Object.keys(map).forEach(function (k) {
    Object.defineProperty(proto, k, { configurable: true, enumerable: false, get: map[k] });
  });
}

// ------------------------------------------------------------ constants
var NUMBERS = "NGHTTP2_ERR_FRAME_SIZE_ERROR=-522 NGHTTP2_SESSION_SERVER=0 NGHTTP2_SESSION_CLIENT=1 " +
  "NGHTTP2_STREAM_STATE_IDLE=1 NGHTTP2_STREAM_STATE_OPEN=2 NGHTTP2_STREAM_STATE_RESERVED_LOCAL=3 " +
  "NGHTTP2_STREAM_STATE_RESERVED_REMOTE=4 NGHTTP2_STREAM_STATE_HALF_CLOSED_LOCAL=5 " +
  "NGHTTP2_STREAM_STATE_HALF_CLOSED_REMOTE=6 NGHTTP2_STREAM_STATE_CLOSED=7 NGHTTP2_FLAG_NONE=0 " +
  "NGHTTP2_FLAG_END_STREAM=1 NGHTTP2_FLAG_END_HEADERS=4 NGHTTP2_FLAG_ACK=1 NGHTTP2_FLAG_PADDED=8 " +
  "NGHTTP2_FLAG_PRIORITY=32 DEFAULT_SETTINGS_HEADER_TABLE_SIZE=4096 DEFAULT_SETTINGS_ENABLE_PUSH=1 " +
  "DEFAULT_SETTINGS_MAX_CONCURRENT_STREAMS=4294967295 DEFAULT_SETTINGS_INITIAL_WINDOW_SIZE=65535 " +
  "DEFAULT_SETTINGS_MAX_FRAME_SIZE=16384 DEFAULT_SETTINGS_MAX_HEADER_LIST_SIZE=65535 " +
  "DEFAULT_SETTINGS_ENABLE_CONNECT_PROTOCOL=0 MAX_MAX_FRAME_SIZE=16777215 MIN_MAX_FRAME_SIZE=16384 " +
  "MAX_INITIAL_WINDOW_SIZE=2147483647 NGHTTP2_SETTINGS_HEADER_TABLE_SIZE=1 NGHTTP2_SETTINGS_ENABLE_PUSH=2 " +
  "NGHTTP2_SETTINGS_MAX_CONCURRENT_STREAMS=3 NGHTTP2_SETTINGS_INITIAL_WINDOW_SIZE=4 " +
  "NGHTTP2_SETTINGS_MAX_FRAME_SIZE=5 NGHTTP2_SETTINGS_MAX_HEADER_LIST_SIZE=6 " +
  "NGHTTP2_SETTINGS_ENABLE_CONNECT_PROTOCOL=8 PADDING_STRATEGY_NONE=0 PADDING_STRATEGY_ALIGNED=1 " +
  "PADDING_STRATEGY_MAX=2 PADDING_STRATEGY_CALLBACK=1 NGHTTP2_NO_ERROR=0 NGHTTP2_PROTOCOL_ERROR=1 " +
  "NGHTTP2_INTERNAL_ERROR=2 NGHTTP2_FLOW_CONTROL_ERROR=3 NGHTTP2_SETTINGS_TIMEOUT=4 " +
  "NGHTTP2_STREAM_CLOSED=5 NGHTTP2_FRAME_SIZE_ERROR=6 NGHTTP2_REFUSED_STREAM=7 NGHTTP2_CANCEL=8 " +
  "NGHTTP2_COMPRESSION_ERROR=9 NGHTTP2_CONNECT_ERROR=10 NGHTTP2_ENHANCE_YOUR_CALM=11 " +
  "NGHTTP2_INADEQUATE_SECURITY=12 NGHTTP2_HTTP_1_1_REQUIRED=13 NGHTTP2_DEFAULT_WEIGHT=16";
// (Each `HTTP2_HEADER_<NAME>` is its value upper-cased with `-` as `_`.)
var HEADER_NAMES = ":status :method :authority :scheme :path :protocol accept-encoding " +
  "accept-language accept-ranges accept access-control-allow-credentials " +
  "access-control-allow-headers access-control-allow-methods access-control-allow-origin " +
  "access-control-expose-headers access-control-request-headers access-control-request-method " +
  "age authorization cache-control connection content-disposition content-encoding " +
  "content-length content-type cookie date etag forwarded host if-modified-since " +
  "if-none-match if-range last-modified link location range referer server set-cookie " +
  "strict-transport-security transfer-encoding te upgrade-insecure-requests upgrade " +
  "user-agent vary x-content-type-options x-frame-options keep-alive proxy-connection " +
  "x-xss-protection alt-svc content-security-policy early-data expect-ct origin purpose " +
  "timing-allow-origin x-forwarded-for priority accept-charset access-control-max-age allow " +
  "content-language content-location content-md5 content-range dnt expect expires from " +
  "if-match if-unmodified-since max-forwards prefer proxy-authenticate proxy-authorization " +
  "refresh retry-after trailer tk via warning www-authenticate http2-settings";
var METHOD_NAMES = "ACL BASELINE-CONTROL BIND CHECKIN CHECKOUT CONNECT COPY DELETE GET HEAD LABEL " +
  "LINK LOCK MERGE MKACTIVITY MKCALENDAR MKCOL MKREDIRECTREF MKWORKSPACE MOVE OPTIONS " +
  "ORDERPATCH PATCH POST PRI PROPFIND PROPPATCH PUT REBIND REPORT SEARCH TRACE UNBIND " +
  "UNCHECKOUT UNLINK UNLOCK UPDATE UPDATEREDIRECTREF VERSION-CONTROL";
var STATUS_NAMES = "CONTINUE=100 SWITCHING_PROTOCOLS=101 PROCESSING=102 EARLY_HINTS=103 OK=200 " +
  "CREATED=201 ACCEPTED=202 NON_AUTHORITATIVE_INFORMATION=203 NO_CONTENT=204 RESET_CONTENT=205 " +
  "PARTIAL_CONTENT=206 MULTI_STATUS=207 ALREADY_REPORTED=208 IM_USED=226 MULTIPLE_CHOICES=300 " +
  "MOVED_PERMANENTLY=301 FOUND=302 SEE_OTHER=303 NOT_MODIFIED=304 USE_PROXY=305 " +
  "TEMPORARY_REDIRECT=307 PERMANENT_REDIRECT=308 BAD_REQUEST=400 UNAUTHORIZED=401 " +
  "PAYMENT_REQUIRED=402 FORBIDDEN=403 NOT_FOUND=404 METHOD_NOT_ALLOWED=405 NOT_ACCEPTABLE=406 " +
  "PROXY_AUTHENTICATION_REQUIRED=407 REQUEST_TIMEOUT=408 CONFLICT=409 GONE=410 " +
  "LENGTH_REQUIRED=411 PRECONDITION_FAILED=412 PAYLOAD_TOO_LARGE=413 URI_TOO_LONG=414 " +
  "UNSUPPORTED_MEDIA_TYPE=415 RANGE_NOT_SATISFIABLE=416 EXPECTATION_FAILED=417 TEAPOT=418 " +
  "MISDIRECTED_REQUEST=421 UNPROCESSABLE_ENTITY=422 LOCKED=423 FAILED_DEPENDENCY=424 " +
  "TOO_EARLY=425 UPGRADE_REQUIRED=426 PRECONDITION_REQUIRED=428 TOO_MANY_REQUESTS=429 " +
  "REQUEST_HEADER_FIELDS_TOO_LARGE=431 UNAVAILABLE_FOR_LEGAL_REASONS=451 " +
  "INTERNAL_SERVER_ERROR=500 NOT_IMPLEMENTED=501 BAD_GATEWAY=502 SERVICE_UNAVAILABLE=503 " +
  "GATEWAY_TIMEOUT=504 HTTP_VERSION_NOT_SUPPORTED=505 VARIANT_ALSO_NEGOTIATES=506 " +
  "INSUFFICIENT_STORAGE=507 LOOP_DETECTED=508 BANDWIDTH_LIMIT_EXCEEDED=509 NOT_EXTENDED=510 " +
  "NETWORK_AUTHENTICATION_REQUIRED=511";
var constants = {};
NUMBERS.split(" ").forEach(function (p) { var i = p.indexOf("="); constants[p.slice(0, i)] = Number(p.slice(i + 1)); });
HEADER_NAMES.split(" ").forEach(function (n) { constants["HTTP2_HEADER_" + n.replace(/^:/, "").toUpperCase().replace(/-/g, "_")] = n; });
METHOD_NAMES.split(" ").forEach(function (m) { constants["HTTP2_METHOD_" + m.replace(/-/g, "_")] = m; });
STATUS_NAMES.split(" ").forEach(function (p) { var i = p.indexOf("="); constants["HTTP_STATUS_" + p.slice(0, i)] = Number(p.slice(i + 1)); });
// Node's constants are read-only; a few nghttp2 internals are also there,
// read-only and hidden from enumeration.
Object.keys(constants).forEach(function (k) {
  Object.defineProperty(constants, k, { writable: false, configurable: false });
});
("NGHTTP2_ERR_DEFERRED=-508 NGHTTP2_ERR_STREAM_ID_NOT_AVAILABLE=-509 NGHTTP2_ERR_INVALID_ARGUMENT=-501 " +
  "NGHTTP2_ERR_STREAM_CLOSED=-510 NGHTTP2_ERR_NOMEM=-901 NGHTTP2_HCAT_REQUEST=0 NGHTTP2_HCAT_RESPONSE=1 " +
  "NGHTTP2_HCAT_PUSH_RESPONSE=2 NGHTTP2_HCAT_HEADERS=3 NGHTTP2_NV_FLAG_NONE=0 NGHTTP2_NV_FLAG_NO_INDEX=1 " +
  "STREAM_OPTION_EMPTY_PAYLOAD=1 STREAM_OPTION_GET_TRAILERS=2").split(" ").forEach(function (p) {
  var i = p.indexOf("=");
  Object.defineProperty(constants, p.slice(0, i), { value: Number(p.slice(i + 1)) });
});

var NO_ERROR = 0, PROTOCOL_ERROR = 1, INTERNAL_ERROR = 2, REFUSED_STREAM = 7, CANCEL = 8;
var ERROR_NAMES = ["NGHTTP2_NO_ERROR", "NGHTTP2_PROTOCOL_ERROR", "NGHTTP2_INTERNAL_ERROR",
  "NGHTTP2_FLOW_CONTROL_ERROR", "NGHTTP2_SETTINGS_TIMEOUT", "NGHTTP2_STREAM_CLOSED",
  "NGHTTP2_FRAME_SIZE_ERROR", "NGHTTP2_REFUSED_STREAM", "NGHTTP2_CANCEL",
  "NGHTTP2_COMPRESSION_ERROR", "NGHTTP2_CONNECT_ERROR", "NGHTTP2_ENHANCE_YOUR_CALM",
  "NGHTTP2_INADEQUATE_SECURITY", "NGHTTP2_HTTP_1_1_REQUIRED"];
function errorName(code) { return ERROR_NAMES[code] || String(code); }

var sensitiveHeaders = Symbol("sensitiveHeaders");

// ------------------------------------------------------------ errors
function nodeError(Ctor, code, msg) {
  var e = new Ctor(msg);
  e.code = code;
  // (Node's errors print as `Error [CODE]: message`.)
  Object.defineProperty(e, "name", { configurable: true, writable: true, enumerable: false, value: e.name });
  return e;
}
var E = {
  INVALID_SESSION: function () { return nodeError(Error, "ERR_HTTP2_INVALID_SESSION", "The session has been destroyed"); },
  INVALID_STREAM: function () { return nodeError(Error, "ERR_HTTP2_INVALID_STREAM", "The stream has been destroyed"); },
  GOAWAY_SESSION: function () { return nodeError(Error, "ERR_HTTP2_GOAWAY_SESSION", "New streams cannot be created after receiving a GOAWAY"); },
  HEADERS_SENT: function () { return nodeError(Error, "ERR_HTTP2_HEADERS_SENT", "Response has already been initiated."); },
  HEADERS_AFTER_RESPOND: function () { return nodeError(Error, "ERR_HTTP2_HEADERS_AFTER_RESPOND", "Cannot specify additional headers after response initiated"); },
  SESSION_ERROR: function (code) { return nodeError(Error, "ERR_HTTP2_SESSION_ERROR", "Session closed with error code " + code); },
  STREAM_ERROR: function (name) { return nodeError(Error, "ERR_HTTP2_STREAM_ERROR", "Stream closed with error code " + name); },
  STREAM_CANCEL: function (cause) {
    var msg = "The pending stream has been canceled";
    if (cause) msg += " (caused by: " + cause.message + ")";
    var e = nodeError(Error, "ERR_HTTP2_STREAM_CANCEL", msg);
    if (cause) e.cause = cause;
    return e;
  },
  PING_CANCEL: function () { return nodeError(Error, "ERR_HTTP2_PING_CANCEL", "HTTP2 ping cancelled"); },
  PING_LENGTH: function () { return nodeError(RangeError, "ERR_HTTP2_PING_LENGTH", "HTTP2 ping payload must be 8 bytes"); },
  SETTINGS_CANCEL: function () { return nodeError(Error, "ERR_HTTP2_SETTINGS_CANCEL", "HTTP2 session settings canceled"); },
  INVALID_PSEUDOHEADER: function (k) { return nodeError(TypeError, "ERR_HTTP2_INVALID_PSEUDOHEADER", '"' + k + '" is an invalid pseudoheader or is used incorrectly'); },
  INVALID_CONNECTION_HEADERS: function (k) { return nodeError(TypeError, "ERR_HTTP2_INVALID_CONNECTION_HEADERS", 'HTTP/1 Connection specific headers are forbidden: "' + k + '"'); },
  HEADER_SINGLE_VALUE: function (k) { return nodeError(TypeError, "ERR_HTTP2_HEADER_SINGLE_VALUE", 'Header field "' + k + '" must only have a single value'); },
  STATUS_INVALID: function (s) { return nodeError(RangeError, "ERR_HTTP2_STATUS_INVALID", "Invalid status code: " + s); },
  STATUS_101: function () { return nodeError(Error, "ERR_HTTP2_STATUS_101", "HTTP status code 101 (Switching Protocols) is forbidden in HTTP/2"); },
  INVALID_INFO_STATUS: function (s) { return nodeError(RangeError, "ERR_HTTP2_INVALID_INFO_STATUS", "Invalid informational status code: " + s); },
  TRAILERS_ALREADY_SENT: function () { return nodeError(Error, "ERR_HTTP2_TRAILERS_ALREADY_SENT", "Trailing headers have already been sent"); },
  TRAILERS_NOT_READY: function () { return nodeError(Error, "ERR_HTTP2_TRAILERS_NOT_READY", "Trailing headers cannot be sent until after the wantTrailers event is emitted"); },
  CONNECT_AUTHORITY: function () { return nodeError(Error, "ERR_HTTP2_CONNECT_AUTHORITY", ":authority header is required for CONNECT requests"); },
  CONNECT_SCHEME: function () { return nodeError(Error, "ERR_HTTP2_CONNECT_SCHEME", "The :scheme header is forbidden for CONNECT requests"); },
  CONNECT_PATH: function () { return nodeError(Error, "ERR_HTTP2_CONNECT_PATH", "The :path header is forbidden for CONNECT requests"); },
  OUT_OF_STREAMS: function () { return nodeError(Error, "ERR_HTTP2_OUT_OF_STREAMS", "No stream ID is available because maximum stream ID has been reached"); },
  UNSUPPORTED_PROTOCOL: function (p) { return nodeError(Error, "ERR_HTTP2_UNSUPPORTED_PROTOCOL", 'protocol "' + p + '" is unsupported.'); },
  PUSH_DISABLED: function () { return nodeError(Error, "ERR_HTTP2_PUSH_DISABLED", "HTTP/2 client has disabled push streams"); },
  NESTED_PUSH: function () { return nodeError(Error, "ERR_HTTP2_NESTED_PUSH", "A push stream cannot initiate another push stream."); },
  ALTSVC_INVALID_ORIGIN: function () { return nodeError(TypeError, "ERR_HTTP2_ALTSVC_INVALID_ORIGIN", "HTTP/2 ALTSVC frames require a valid origin"); },
  ALTSVC_LENGTH: function () { return nodeError(TypeError, "ERR_HTTP2_ALTSVC_LENGTH", "HTTP/2 ALTSVC frames are limited to 16382 bytes"); },
  INVALID_ORIGIN: function () { return nodeError(TypeError, "ERR_HTTP2_INVALID_ORIGIN", "HTTP/2 ORIGIN frames require a valid origin"); },
  ORIGIN_LENGTH: function () { return nodeError(TypeError, "ERR_HTTP2_ORIGIN_LENGTH", "HTTP/2 ORIGIN frames are limited to 16382 bytes"); },
  SOCKET_UNBOUND: function () { return nodeError(Error, "ERR_HTTP2_SOCKET_UNBOUND", "The socket has been disconnected from the Http2Session"); },
  TOO_MANY_CUSTOM_SETTINGS: function () { return nodeError(Error, "ERR_HTTP2_TOO_MANY_CUSTOM_SETTINGS", "Number of custom settings exceeds MAX_ADDITIONAL_SETTINGS"); },
  SOCKET_BOUND: function () { return nodeError(Error, "ERR_HTTP2_SOCKET_BOUND", "The socket is already bound to an Http2Session"); },
  NO_SOCKET_MANIPULATION: function () { return nodeError(Error, "ERR_HTTP2_NO_SOCKET_MANIPULATION", "HTTP/2 sockets should not be directly manipulated (e.g. read and written)"); },
  SEND_FILE: function () { return nodeError(Error, "ERR_HTTP2_SEND_FILE", "Directories cannot be sent"); },
  PAYLOAD_FORBIDDEN: function (s) { return nodeError(Error, "ERR_HTTP2_PAYLOAD_FORBIDDEN", "Responses with " + s + " status must not have a payload"); },
  SOCKET_CLOSED: function () { return nodeError(Error, "ERR_SOCKET_CLOSED", "Socket is closed"); },
  WRITE_AFTER_END: function () { return nodeError(Error, "ERR_STREAM_WRITE_AFTER_END", "write after end"); },
  PROTOCOL: function (msg) { var e = nodeError(Error, "ERR_HTTP2_ERROR", msg); e.errno = -505; return e; }
};
function describe(v) {
  if (v === null) return "null";
  if (v === undefined) return "undefined";
  if (typeof v === "function") return "function " + (v.name || "<anonymous>");
  if (typeof v === "object") {
    if (Array.isArray(v)) return "an instance of Array";
    var c = v.constructor && v.constructor.name;
    return c ? "an instance of " + c : "[object Object]";
  }
  var s = typeof v === "string" ? "'" + (v.length > 28 ? v.slice(0, 25) + "..." : v) + "'" : String(v);
  return "type " + typeof v + " (" + s + ")";
}
function argType(name, expected, v) {
  return nodeError(TypeError, "ERR_INVALID_ARG_TYPE", 'The "' + name + '" argument must be ' + expected + ". Received " + describe(v));
}
// A property's type error ("The "options.x" property must be ...").
function propType(name, expected, v) {
  return nodeError(TypeError, "ERR_INVALID_ARG_TYPE", 'The "' + name + '" property must be ' + expected + ". Received " + describe(v));
}
// Priority options, checked as Node checks them (and defaulted). RFC 9113
// deprecates the RFC 7540 priority scheme, and Node 22's nghttp2 neither
// sends nor tracks priorities: the options are accepted, then ignored.
function validatePriority(o) {
  if (o.weight === undefined) o.weight = 16;
  else if (typeof o.weight !== "number") throw propType("options.weight", "of type number", o.weight);
  if (o.parent === undefined) o.parent = 0;
  else if (typeof o.parent !== "number") throw propType("options.parent", "of type number", o.parent);
  else if (!(o.parent >= 0)) {
    var p = String(o.parent);
    if (Number.isInteger(o.parent) && Math.abs(o.parent) > 4294967296) p = p.replace(/(\d)(?=(\d{3})+$)/g, "$1_");
    throw nodeError(RangeError, "ERR_OUT_OF_RANGE", 'The value of "options.parent" is out of range. It must be >= 0. Received ' + p);
  }
  if (o.exclusive === undefined) o.exclusive = false;
  else if (typeof o.exclusive !== "boolean") throw propType("options.exclusive", "of type boolean", o.exclusive);
  if (o.silent === undefined) o.silent = false;
  else if (typeof o.silent !== "boolean") throw propType("options.silent", "of type boolean", o.silent);
}
function assertObject(v, name) {
  if (v !== undefined && (v === null || typeof v !== "object" || Array.isArray(v))) {
    throw argType(name, "of type object", v);
  }
}
function settingValueError(name, v, min, max) {
  if (min === undefined) return nodeError(TypeError, "ERR_HTTP2_INVALID_SETTING_VALUE", 'Invalid value for setting "' + name + '": ' + String(v));
  var e = nodeError(RangeError, "ERR_HTTP2_INVALID_SETTING_VALUE", 'Invalid value for setting "' + name + '": ' + String(v));
  e.actual = v; e.min = min; e.max = max;
  return e;
}
var MAX_INT = 4294967295;
var MAX_CUSTOM_SETTINGS = 10;
function validateSettings(s) {
  if (s === undefined) return;
  var custom = s.customSettings;
  if (custom !== undefined && (custom === null || typeof custom !== "object" || Array.isArray(custom))) {
    throw argType("customSettings", "an instance of Number", custom);
  }
  if (custom) {
    var ids = Object.keys(custom);
    if (ids.length > MAX_CUSTOM_SETTINGS) throw E.TOO_MANY_CUSTOM_SETTINGS();
    ids.forEach(function (k) {
      var id = Number(k), v = Number(custom[k]);
      if (id < 0 || id > 0xffff) throw settingValueError("customSettings:id", id, 0, 0xffff);
      if (v < 0 || v > MAX_INT) throw settingValueError("customSettings:value", v, 0, MAX_INT);
    });
  }
  var ranges = [["headerTableSize", 0, MAX_INT], ["initialWindowSize", 0, MAX_INT], ["maxFrameSize", 16384, 16777215],
    ["maxConcurrentStreams", 0, MAX_INT], ["maxHeaderListSize", 0, MAX_INT], ["maxHeaderSize", 0, MAX_INT]];
  ranges.forEach(function (r) {
    var v = s[r[0]];
    if (v !== undefined && (typeof v !== "number" || v < r[1] || v > r[2])) throw settingValueError(r[0], v, r[1], r[2]);
  });
  ["enablePush", "enableConnectProtocol"].forEach(function (k) {
    if (s[k] !== undefined && typeof s[k] !== "boolean") throw settingValueError(k, s[k]);
  });
}
// The settings as the native side takes them (`maxHeaderSize` is an alias).
function nativeSettings(s) {
  var o = Object.assign({}, s || {});
  if (o.maxHeaderListSize === undefined && o.maxHeaderSize !== undefined) o.maxHeaderListSize = o.maxHeaderSize;
  return o;
}

// ------------------------------------------------------------ headers
var SINGLE_VALUE = new Set([":status", ":method", ":authority", ":scheme", ":path", ":protocol",
  "access-control-allow-credentials", "access-control-max-age", "access-control-request-method",
  "age", "authorization", "content-encoding", "content-language", "content-length",
  "content-location", "content-md5", "content-range", "content-type", "date", "dnt", "etag",
  "expires", "from", "host", "if-match", "if-modified-since", "if-none-match", "if-range",
  "if-unmodified-since", "last-modified", "location", "max-forwards", "proxy-authorization",
  "range", "referer", "retry-after", "tk", "upgrade-insecure-requests", "user-agent",
  "x-content-type-options"]);
var VALID_PSEUDO = new Set([":status", ":method", ":authority", ":scheme", ":path", ":protocol"]);
var TOKEN = /^[\^_`a-zA-Z\-0-9!#$%&'*+.|~]+$/;
function requestPseudo(k) { if (!VALID_PSEUDO.has(k)) throw E.INVALID_PSEUDOHEADER(k); }
function responsePseudo(k) { if (k !== ":status") throw E.INVALID_PSEUDOHEADER(k); }
function trailerPseudo(k) { throw E.INVALID_PSEUDOHEADER(k); }
function illegalConnectionHeader(name, value) {
  switch (name) {
    case "connection": case "upgrade": case "http2-settings": case "keep-alive":
    case "proxy-connection": case "transfer-encoding":
      return true;
    case "te":
      return value !== "trailers";
    default:
      return false;
  }
}
// A headers object as `[flat [name, value, ...] (pseudo-headers first),
// sensitive names]`.
function mapToHeaders(map, checkPseudo) {
  checkPseudo = checkPseudo || requestPseudo;
  var pseudo = [], regular = [], singles = new Set();
  var keys = Object.keys(map);
  var never = (map[sensitiveHeaders] || []).map(function (v) { return String(v).toLowerCase(); });
  for (var i = 0; i < keys.length; i++) {
    var key = keys[i], value = map[key];
    if (value === undefined || key === "") continue;
    key = key.toLowerCase();
    var single = SINGLE_VALUE.has(key);
    var isArray = Array.isArray(value);
    if (isArray) {
      if (value.length === 0) continue;
      if (value.length === 1) { value = String(value[0]); isArray = false; }
      else if (single) throw E.HEADER_SINGLE_VALUE(key);
    } else {
      value = String(value);
    }
    if (single) {
      if (singles.has(key)) throw E.HEADER_SINGLE_VALUE(key);
      singles.add(key);
    }
    if (key[0] === ":") {
      checkPseudo(key);
      pseudo.push(key, value);
      continue;
    }
    if (key.indexOf(" ") >= 0) throw nodeError(TypeError, "ERR_INVALID_HTTP_TOKEN", 'Header name must be a valid HTTP token ["' + key + '"]');
    if (illegalConnectionHeader(key, value)) throw E.INVALID_CONNECTION_HEADERS(key);
    if (isArray) {
      for (var j = 0; j < value.length; j++) regular.push(key, String(value[j]));
    } else {
      regular.push(key, value);
    }
  }
  return [pseudo.concat(regular), never];
}
// A received `[name, value, ...]` list as Node's headers object.
function toHeaderObject(flat, sensitive) {
  var obj = Object.create(null);
  for (var n = 0; n < flat.length; n += 2) {
    var name = flat[n], value = flat[n + 1];
    if (name === ":status") value = value | 0;
    var existing = obj[name];
    if (existing === undefined) {
      obj[name] = name === "set-cookie" ? [value] : value;
    } else if (!SINGLE_VALUE.has(name)) {
      if (name === "cookie") obj[name] = existing + "; " + value;
      else if (name === "set-cookie") existing.push(value);
      else obj[name] = existing + ", " + value;
    }
  }
  obj[sensitiveHeaders] = sensitive;
  return obj;
}
function getAuthority(headers) {
  if (headers[":authority"] !== undefined) return headers[":authority"];
  if (headers.host !== undefined) return headers.host;
}
var DAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
var MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
function utcDate() {
  var d = new Date();
  var p = function (n) { return n < 10 ? "0" + n : String(n); };
  return DAYS[d.getUTCDay()] + ", " + p(d.getUTCDate()) + " " + MONTHS[d.getUTCMonth()] + " " + d.getUTCFullYear() +
    " " + p(d.getUTCHours()) + ":" + p(d.getUTCMinutes()) + ":" + p(d.getUTCSeconds()) + " GMT";
}

// ------------------------------------------------------------ settings
function getDefaultSettings() {
  var o = Object.create(null);
  o.headerTableSize = 4096;
  o.enablePush = true;
  o.initialWindowSize = 65535;
  o.maxFrameSize = 16384;
  o.maxConcurrentStreams = 4294967295;
  o.maxHeaderSize = 65535;
  o.maxHeaderListSize = 65535;
  o.enableConnectProtocol = false;
  return o;
}
var SETTING_IDS = [["headerTableSize", 1], ["enablePush", 2], ["maxConcurrentStreams", 3],
  ["initialWindowSize", 4], ["maxFrameSize", 5], ["maxHeaderListSize", 6], ["enableConnectProtocol", 8]];
function getPackedSettings(settings) {
  assertObject(settings, "settings");
  settings = settings || {};
  validateSettings(settings);
  var s = nativeSettings(settings);
  var out = [];
  SETTING_IDS.forEach(function (p) {
    var v = s[p[0]];
    if (v === undefined) return;
    var b = Buf.alloc(6);
    b.writeUInt16BE(p[1], 0);
    b.writeUInt32BE(typeof v === "boolean" ? Number(v) : v, 2);
    out.push(b);
  });
  var custom = settings.customSettings;
  if (custom) {
    Object.keys(custom).forEach(function (k) {
      var b = Buf.alloc(6);
      b.writeUInt16BE(Number(k), 0);
      b.writeUInt32BE(Number(custom[k]), 2);
      out.push(b);
    });
  }
  return Buf.concat(out);
}
// `options.remoteCustomSettings`: an array of at most ten ids.
function validateRemoteCustom(options) {
  var rc = options.remoteCustomSettings;
  if (rc === undefined) return;
  if (!Array.isArray(rc)) {
    throw nodeError(TypeError, "ERR_INVALID_ARG_TYPE", 'The "options.remoteCustomSettings" property must be an instance of Array. Received ' + describe(rc));
  }
  options.remoteCustomSettings = rc.slice();
  if (rc.length > MAX_CUSTOM_SETTINGS) throw E.TOO_MANY_CUSTOM_SETTINGS();
}
function validateUint32(v, name) {
  if (typeof v !== "number") throw argType(name, "of type number", v);
  if (v % 1 !== 0 || v < 0 || v > MAX_INT) {
    throw nodeError(RangeError, "ERR_OUT_OF_RANGE", 'The value of "' + name + '" is out of range. It must be >= 0 && <= 4294967295. Received ' + String(v));
  }
}
function getUnpackedSettings(buf, options = undefined) {
  if (!ArrayBuffer.isView(buf) || buf.length === undefined) {
    throw argType("buf", "an instance of Buffer or TypedArray", buf);
  }
  if (buf.length % 6 !== 0) throw nodeError(RangeError, "ERR_HTTP2_INVALID_PACKED_SETTINGS_LENGTH", "Packed settings length must be a multiple of six");
  var b = Buf.from(buf.buffer, buf.byteOffset, buf.byteLength);
  var s = {};
  for (var off = 0; off < b.length; off += 6) {
    var id = b.readUInt16BE(off), v = b.readUInt32BE(off + 2);
    switch (id) {
      case 1: s.headerTableSize = v; break;
      case 2: s.enablePush = v !== 0; break;
      case 3: s.maxConcurrentStreams = v; break;
      case 4: s.initialWindowSize = v; break;
      case 5: s.maxFrameSize = v; break;
      case 6: s.maxHeaderListSize = s.maxHeaderSize = v; break;
      case 8: s.enableConnectProtocol = v !== 0; break;
      default:
        if (!s.customSettings) s.customSettings = {};
        s.customSettings[id] = v;
    }
  }
  if (options && options.validate) validateSettings(s);
  return s;
}

// ------------------------------------------------------------ Http2Session
var SERVER = 0, CLIENT = 1;
function Http2Session(type, options, socket) {
  EE.call(this);
  if (socket._h2session !== undefined) throw E.SOCKET_BOUND();
  socket._h2session = this;
  this._type = type;
  this._options = options;
  this._socket = socket;
  this._h = null;
  this._streams = new Map();
  this._pendingStreams = new Set();
  this._closed = false;
  this._destroyed = false;
  this._destroyCode = NO_ERROR;
  this._goawayCode = null;
  this._goawayLastStreamID = null;
  this._goawaySent = false;
  this._pendingAck = 0;
  this._settingsCbs = [];
  this._pings = [];
  this._encrypted = undefined;
  this._alpnProtocol = undefined;
  this._localSettings = undefined;
  this._remoteSettings = undefined;
  this._timer = null;
  this._timeoutMs = 0;
  this._pumping = false;
  this._sendScheduled = false;
  this._outBufs = [];
  this._ready = false;
  this._proxySocket = null;
  this._originSet = undefined;
  var self = this;
  this._onSocketData = function (chunk) { self._receive(chunk); };
  this._onSocketError = function (err) {
    // A reset after the peer's GOAWAY is the peer closing (macOS reports a
    // close with unread data as ECONNRESET, Linux as an end): the socket's
    // 'close', which follows, ends the open streams as at an end (CANCEL).
    if (err && err.code === "ECONNRESET" && self._goawayCode !== null) return;
    self.destroy(err);
  };
  this._onSocketClose = function () {
    var err = self.connecting ? E.SOCKET_CLOSED() : null;
    // (A stream the session already saw close keeps that close.)
    self._streams.forEach(function (s) {
      if (s._closeCode !== undefined) s._onClose(s._closeCode);
      else s.close(CANCEL);
    });
    self._pendingStreams.forEach(function (s) { s.close(CANCEL); });
    self.close();
    self._maybeDestroy(err);
  };
  socket.on("error", this._onSocketError);
  socket.on("close", this._onSocketClose);
  if (typeof socket.setNoDelay === "function") socket.setNoDelay();
  var tlsPending = socket.encrypted && !socket._secured;
  if (socket.connecting || tlsPending) {
    socket.once(tlsPending ? "secureConnect" : "connect", function () {
      try { self._setup(); } catch (e) { socket.destroy(e); }
    });
  } else {
    this._setup();
  }
}
inherit(Http2Session, EE);

// The socket is connected: the native session starts (its preface and
// SETTINGS go out) and reads begin.
Http2Session.prototype._setup = function () {
  var socket = this._socket;
  if (this._destroyed) { tick(emitConnect, this, socket); return; }
  this._ready = true;
  var settings = typeof this._options.settings === "object" && this._options.settings ? this._options.settings : {};
  var opts = Object.assign({}, this._options);
  // (At least the request pseudo-headers on a server.)
  if (typeof opts.maxHeaderListPairs === "number") opts.maxHeaderListPairs = Math.max(opts.maxHeaderListPairs, this._type === SERVER ? 4 : 1);
  this._h = H.create(this._type === SERVER, nativeSettings(settings), opts);
  this._pendingAck = 1;
  this._settingsCbs.push(null);
  if (socket.encrypted) {
    this._alpnProtocol = socket.alpnProtocol;
    this._encrypted = true;
  } else {
    this._alpnProtocol = "h2c";
    this._encrypted = false;
  }
  socket.on("data", this._onSocketData);
  if (this._type === SERVER && Array.isArray(this._options.origins)) this.origin.apply(this, this._options.origins);
  this._pump();
  tick(emitConnect, this, socket);
};
function emitConnect(session, socket) { session.emit("connect", session, socket); }

Http2Session.prototype._receive = function (chunk) {
  if (this._destroyed || !this._h) return;
  if (typeof chunk === "string") chunk = Buf.from(chunk);
  this._updateTimer();
  H.receive(this._h, chunk);
  this._pump(true);
};
// Dispatches the native session's events and collects what it produced.
// As Node (its scheduled write), the output goes to the socket on an
// immediate, in one write, after the queued data is framed there: so the
// END_STREAM of a stream ending this turn rides its last DATA frame. What
// answers input (`now`) goes at once, as Node sends after reading.
Http2Session.prototype._pump = function (now) {
  if (this._pumping || !this._h) return;
  this._pumping = true;
  try {
    var r;
    while (this._h && (r = H.take(this._h)) !== null) {
      if (r[0]) this._outBufs.push(r[0]);
      for (var i = 1; i < r.length; i++) this._onEvent(r[i]);
    }
  } finally {
    this._pumping = false;
  }
  if (now) this._flushOut();
  if (this._h && !this._sendScheduled && (this._outBufs.length > 0 || H.sendPending(this._h))) {
    this._sendScheduled = true;
    later(sessionSend, this);
  }
};
// The peer asked for an acknowledgement (a PING or SETTINGS ACK) while
// the socket still holds what we wrote earlier: a peer that keeps asking
// without reading makes the output grow without bound, so past
// MAX_BACKLOGGED_ACKS of them the session ends with ENHANCE_YOUR_CALM, as
// nghttp2's outbound-queue flood check does. True when it ended.
var MAX_BACKLOGGED_ACKS = 10000;
var FLOODED = "Flooding was detected in this HTTP/2 session, and it must be closed";
Http2Session.prototype._ackFlood = function () {
  var s = this._socket;
  if (!s || !(s.writableLength > s.writableHighWaterMark)) {
    this._backloggedAcks = 0;
    return false;
  }
  this._backloggedAcks = (this._backloggedAcks || 0) + 1;
  if (this._backloggedAcks <= MAX_BACKLOGGED_ACKS) return false;
  var err = E.PROTOCOL(FLOODED);
  err.errno = -904;
  this.destroy(err, 11);
  return true;
};
Http2Session.prototype._flushOut = function () {
  var bufs = this._outBufs;
  if (bufs.length === 0) return;
  this._outBufs = [];
  var s = this._socket;
  if (s && !s.destroyed && !s.writableEnded) s.write(bufs.length === 1 ? bufs[0] : Buf.concat(bufs));
};
function sessionSend(session) {
  session._sendScheduled = false;
  if (!session._h || session._destroyed) return;
  H.send(session._h);
  session._pump(true);
}
Http2Session.prototype._onEvent = function (ev) {
  if (this._destroyed) return;
  switch (ev[0]) {
    case 1: this._onHeaders(ev[1], ev[2], ev[3], ev[4], ev[5]); break;
    // (Data reaches the stream on later ticks, after the events of the
    // header blocks before it; a close after the script has had its turn
    // at those events.)
    case 2: {
      var st = this._streams.get(ev[1]);
      if (st && !st.destroyed) {
        // (Given back to the sender now if the stream is being read, else
        // once it is.)
        var n = ev[2].length;
        if (n > 0) {
          if (st._reading) H.consume(this._h, ev[1], n);
          else st._unconsumed += n;
        }
        tick(deliverData, st, ev[2], ev[3]);
      }
      break;
    }
    case 3: {
      var cs = this._streams.get(ev[1]);
      if (cs) {
        cs._closeCode = ev[2];
        later(deliverClose, cs, ev[2]);
      }
      break;
    }
    case 4: {
      var ds = this._streams.get(ev[1]);
      if (ds) ds._onDrain();
      break;
    }
    case 5:
      if (this._ackFlood()) return;
      this._remoteSettings = undefined;
      this.emit("remoteSettings", this.remoteSettings);
      break;
    case 6: {
      this._pendingAck--;
      this._localSettings = undefined;
      var entry = this._settingsCbs.shift();
      var settings = this.localSettings;
      if (entry && typeof entry.cb === "function") entry.cb(null, settings, Date.now() - entry.start);
      this.emit("localSettings", settings);
      break;
    }
    case 7:
      if (ev[2]) {
        var p = this._pings.shift();
        if (p) p.cb(null, nowMs() - p.start, ev[1]);
      } else {
        if (this._ackFlood()) return;
        this.emit("ping", ev[1]);
      }
      break;
    case 8:
      this._goawayCode = ev[1];
      this._goawayLastStreamID = ev[2];
      this.emit("goaway", ev[1], ev[2], ev[3]);
      if (ev[1] === NO_ERROR) this.close();
      else this.destroy(E.SESSION_ERROR(ev[1]), NO_ERROR);
      break;
    case 9: {
      this._goawaySent = true;
      var perr = E.PROTOCOL(ev[2]);
      if (ev[2] === FLOODED) perr.errno = -904;
      this.destroy(perr, ev[1]);
      break;
    }
    case 10: this._onPush(ev[1], ev[2], ev[3], ev[4]); break;
    case 11:
      this._updateTimer();
      this.emit("altsvc", ev[3], ev[2], ev[1]);
      break;
    case 12:
      this._updateTimer();
      if (this._encrypted) {
        var set = initOriginSet(this);
        for (var o = 0; o < ev[1].length; o++) set.add(ev[1][o]);
        this.emit("origin", ev[1]);
      }
      break;
    case 13: this._onFrameError(ev[1], ev[2], ev[3]); break;
  }
};
// A frame could not be sent: `frameError` on its stream (or the session),
// then the stream and the session close.
Http2Session.prototype._onFrameError = function (id, type, code) {
  var self = this;
  var s = this._streams.get(id);
  var emitter = s || this;
  tick(function () {
    if (self._destroyed) return;
    emitter.emit("frameError", type, code, id);
    later(function () {
      if (s && !s.destroyed) s.close(code);
      self.close();
    });
  });
};
// The server promised stream `id` on our stream `parent`.
Http2Session.prototype._onPush = function (parent, id, flat, sensitive) {
  this._updateTimer();
  var obj = toHeaderObject(flat, sensitive);
  if (this._closed) { H.rst(this._h, id, REFUSED_STREAM); return; }
  var s = new ClientHttp2Stream(this, id, {});
  // (Nothing is ever sent on it.)
  s._st.endSent = true;
  s.end();
  tick(emitStream, this, s, obj, 4, flat);
};
function initOriginSet(session) {
  if (session._originSet === undefined) {
    var set = session._originSet = new Set();
    var socket = session._socket;
    if (socket && socket.servername != null) {
      var o = "https://" + socket.servername;
      if (socket.remotePort != null) o += ":" + socket.remotePort;
      set.add(new URL(o).origin);
    }
  }
  return session._originSet;
}
function deliverData(s, buf, end) { if (!s.destroyed) s._onData(buf, end); }
function deliverClose(s, code) { s._onClose(code); }
function nowMs() { return g.performance && g.performance.now ? g.performance.now() : Date.now(); }

Http2Session.prototype._onHeaders = function (id, flat, end, kind, sensitive) {
  this._updateTimer();
  var obj = toHeaderObject(flat, sensitive);
  var flags = 4 | (end ? 1 : 0);
  var s = this._streams.get(id);
  if (kind === 0) {
    // A new request.
    if (this._closed) { H.rst(this._h, id, REFUSED_STREAM); return; }
    s = new ServerHttp2Stream(this, id, {}, obj);
    if (end) { s.push(null); s._st.endAfterHeaders = true; }
    if (obj[":method"] === "HEAD") { s._st.headRequest = true; s.end(); }
    tick(emitStream, this, s, obj, flags, flat);
    return;
  }
  if (!s) return;
  var event;
  if (kind === 1) event = "response";
  else if (kind === 2) event = "headers";
  else if (kind === 4) event = "push";
  else event = "trailers";
  if (obj[":status"] === 421 && this._originSet !== undefined) this._originSet.delete(s._origin);
  tick(emitOn, s, event, obj, flags, flat);
  if (end) tick(deliverData, s, Buf.alloc(0), true);
};
function emitStream(session, s, obj, flags, flat) { session.emit("stream", s, obj, flags, flat); }
function emitOn(target, event, a, b, c) { target.emit(event, a, b, c); }

getters(Http2Session.prototype, {
  encrypted: function () { return this._encrypted; },
  alpnProtocol: function () { return this._alpnProtocol; },
  originSet: function () {
    if (!this._encrypted || this._destroyed) return undefined;
    return Array.from(initOriginSet(this));
  },
  connecting: function () { return !this._ready && !this._destroyed; },
  closed: function () { return this._closed; },
  destroyed: function () { return this._destroyed; },
  // (A guard over the socket: reading or writing it would corrupt the
  // session.)
  socket: function () {
    if (this._proxySocket === null) this._proxySocket = new Proxy(this, sessionSocketHandler);
    return this._proxySocket;
  },
  type: function () { return this._type; },
  pendingSettingsAck: function () { return this._pendingAck > 0; },
  state: function () {
    if (this.connecting || this._destroyed || !this._h) return {};
    var s = H.state(this._h);
    return {
      effectiveLocalWindowSize: s.effectiveLocalWindowSize,
      effectiveRecvDataLength: s.effectiveRecvDataLength,
      nextStreamID: s.nextStreamID,
      localWindowSize: s.localWindowSize,
      lastProcStreamID: s.lastProcStreamID,
      remoteWindowSize: s.remoteWindowSize,
      outboundQueueSize: s.outboundQueueSize,
      deflateDynamicTableSize: s.deflateDynamicTableSize,
      inflateDynamicTableSize: s.inflateDynamicTableSize
    };
  },
  localSettings: function () {
    if (this._localSettings !== undefined) return this._localSettings;
    if (this._destroyed || !this._h) return {};
    return (this._localSettings = H.localSettings(this._h));
  },
  remoteSettings: function () {
    if (this._remoteSettings !== undefined) return this._remoteSettings;
    if (this._destroyed || !this._h) return {};
    return (this._remoteSettings = H.remoteSettings(this._h));
  }
});
var FORBIDDEN_SOCKET_OPS = new Set(["destroy", "emit", "end", "pause", "read", "resume", "write",
  "setEncoding", "setKeepAlive", "setNoDelay"]);
var SESSION_OWN_OPS = new Set(["setTimeout", "ref", "unref"]);
function boundSocket(session) {
  var socket = session._socket;
  if (socket === undefined) throw E.SOCKET_UNBOUND();
  return socket;
}
var sessionSocketHandler = {
  get: function (session, prop) {
    if (SESSION_OWN_OPS.has(prop)) return session[prop].bind(session);
    if (FORBIDDEN_SOCKET_OPS.has(prop)) throw E.NO_SOCKET_MANIPULATION();
    var socket = boundSocket(session);
    var v = socket[prop];
    return typeof v === "function" ? v.bind(socket) : v;
  },
  getPrototypeOf: function (session) {
    return Object.getPrototypeOf(boundSocket(session));
  },
  set: function (session, prop, value) {
    if (SESSION_OWN_OPS.has(prop)) { session[prop] = value; return true; }
    if (FORBIDDEN_SOCKET_OPS.has(prop)) throw E.NO_SOCKET_MANIPULATION();
    boundSocket(session)[prop] = value;
    return true;
  }
};
Http2Session.prototype._updateTimer = function () {
  if (this._timer && typeof this._timer.refresh === "function") this._timer.refresh();
};
Http2Session.prototype.setTimeout = function setTimeout(ms, cb) {
  setTimeoutOn(this, ms, cb);
  return this;
};
Http2Session.prototype._onTimeout = function () {
  this.emit("timeout");
};
function setTimeoutOn(obj, ms, cb) {
  if (obj.destroyed) return;
  if (obj._timer) { g.clearTimeout(obj._timer); obj._timer = null; }
  if (typeof cb === "function") obj.once("timeout", cb);
  ms = Number(ms) || 0;
  obj._timeoutMs = ms;
  if (ms > 0) {
    obj._timer = g.setTimeout(function () { obj._timer = null; obj._onTimeout(); }, ms);
    if (obj._timer && typeof obj._timer.unref === "function") obj._timer.unref();
  } else if (typeof cb === "function") {
    obj.removeListener("timeout", cb);
  }
}
Http2Session.prototype.ping = function ping(payload, cb) {
  if (this._destroyed) throw E.INVALID_SESSION();
  if (typeof payload === "function") { cb = payload; payload = undefined; }
  if (payload !== undefined && payload !== null && !ArrayBuffer.isView(payload)) {
    throw argType("payload", "an instance of Buffer, TypedArray, or DataView", payload);
  }
  if (payload && payload.length !== 8) throw E.PING_LENGTH();
  if (typeof cb !== "function") throw argType("callback", "of type function", cb);
  if (this.connecting || this._closed) {
    tick(cb, E.PING_CANCEL());
    return false;
  }
  var p = payload ? Buf.from(payload.buffer, payload.byteOffset, 8) : g.crypto && g.crypto.getRandomValues ? Buf.from(g.crypto.getRandomValues(new Uint8Array(8))) : Buf.alloc(8);
  this._pings.push({ cb: cb, start: nowMs() });
  H.ping(this._h, p);
  this._pump();
  return true;
};
Http2Session.prototype.settings = function settings(s, cb) {
  if (this._destroyed) throw E.INVALID_SESSION();
  assertObject(s, "settings");
  validateSettings(s);
  if (cb !== undefined && typeof cb !== "function") throw argType("callback", "of type function", cb);
  this._pendingAck++;
  var self = this, copy = Object.assign({}, s);
  var send = function () {
    if (self._destroyed || !self._h) return;
    self._settingsCbs.push({ cb: cb, start: Date.now() });
    H.settings(self._h, nativeSettings(copy));
    self._localSettings = undefined;
    self._pump();
  };
  if (this.connecting) this.once("connect", send);
  else send();
};
Http2Session.prototype.goaway = function goaway(code, lastStreamID, opaqueData) {
  if (this._destroyed) throw E.INVALID_SESSION();
  if (code === undefined) code = NO_ERROR;
  if (lastStreamID === undefined) lastStreamID = 0;
  if (opaqueData !== undefined && !ArrayBuffer.isView(opaqueData)) {
    throw argType("opaqueData", "an instance of Buffer, TypedArray, or DataView", opaqueData);
  }
  if (typeof code !== "number") throw argType("code", "of type number", code);
  if (typeof lastStreamID !== "number") throw argType("lastStreamID", "of type number", lastStreamID);
  var self = this;
  var send = function () {
    if (self._destroyed || !self._h) return;
    self._goawaySent = true;
    H.goaway(self._h, code, lastStreamID > 0 ? lastStreamID : -1, opaqueData ? Buf.from(opaqueData.buffer, opaqueData.byteOffset, opaqueData.byteLength) : Buf.alloc(0));
    self._pump();
  };
  if (this.connecting) this.once("connect", send);
  else send();
};
Http2Session.prototype.setLocalWindowSize = function setLocalWindowSize(size) {
  if (this._destroyed) throw E.INVALID_SESSION();
  if (typeof size !== "number" || size % 1 !== 0 || size < 0 || size > 2147483647) {
    throw nodeError(RangeError, "ERR_OUT_OF_RANGE", 'The value of "windowSize" is out of range. It must be >= 0 && <= 2147483647. Received ' + String(size));
  }
  H.setLocalWindowSize(this._h, size);
  this._pump();
};
Http2Session.prototype.setNextStreamID = function setNextStreamID() {
  if (this._destroyed) throw E.INVALID_SESSION();
};
Http2Session.prototype.close = function close(cb) {
  if (this._closed || this._destroyed) return;
  this._closed = true;
  if (typeof cb === "function") this.once("close", cb);
  this.goaway();
  this._maybeDestroy();
};
Http2Session.prototype._maybeDestroy = function (err) {
  if (err === null || err === undefined) {
    if (!this._closed || this._streams.size > 0 || this._pendingStreams.size > 0) return;
  }
  this.destroy(err);
};
Http2Session.prototype.destroy = function destroy(error, code) {
  if (this._destroyed) return;
  if (error === undefined) error = NO_ERROR;
  if (typeof error === "number") {
    code = error;
    error = code !== NO_ERROR ? E.SESSION_ERROR(code) : undefined;
  }
  if (code === undefined && error !== null && error !== undefined) code = INTERNAL_ERROR;
  this._destroyed = true;
  this._destroyCode = code || NO_ERROR;
  if (this._timer) { g.clearTimeout(this._timer); this._timer = null; }
  this.removeAllListeners("timeout");
  if (this._pendingStreams.size > 0 || this._streams.size > 0) {
    var cancel = E.STREAM_CANCEL(error);
    this._pendingStreams.forEach(function (s) { s.destroy(cancel); });
    // (A stream the peer already reset ends with its own code.)
    this._streams.forEach(function (s) {
      if (s._closeCode !== undefined && s._closeCode !== NO_ERROR) s._onClose(s._closeCode);
      else s.destroy(error);
    });
  }
  // Pending ping and settings callbacks are cancelled.
  var pings = this._pings.splice(0);
  pings.forEach(function (p) { tick(p.cb, E.PING_CANCEL()); });
  var socket = this._socket;
  if (this._h && socket && !socket.destroyed) {
    // A closing GOAWAY, even after one from close() (the streams destroyed
    // above sent no RST_STREAM: like nghttp2's terminating GOAWAY, it is
    // the last frame).
    this._goawaySent = true;
    H.goaway(this._h, this._destroyCode, -1, Buf.alloc(0));
    var r = H.take(this._h);
    if (r && r[0]) this._outBufs.push(r[0]);
  }
  this._flushOut();
  this._h = null;
  this._socket = undefined;
  this._proxySocket = undefined;
  if (socket) {
    socket.removeListener("data", this._onSocketData);
    socket._h2session = undefined;
  }
  var self = this;
  if (socket && !socket.destroyed) {
    socket.on("close", function () { emitClose(self, error); });
    if (this._closed) socket.resume();
    socket.end(function () {
      if (!self._closed) later(function () { socket.destroy(error); });
    });
  } else {
    tick(emitClose, this, error);
  }
};
function emitClose(session, error) {
  if (error) session.emit("error", error);
  session.emit("close");
}
Http2Session.prototype.ref = function ref() { if (this._socket && this._socket.ref) this._socket.ref(); };
Http2Session.prototype.unref = function unref() { if (this._socket && this._socket.unref) this._socket.unref(); };

// ------------------------------------------------------------ ServerHttp2Session
function ServerHttp2Session(options, socket, server) {
  Http2Session.call(this, SERVER, options, socket);
  this._server = server;
}
inherit(ServerHttp2Session, Http2Session);
getters(ServerHttp2Session.prototype, { server: function () { return this._server; } });
var MAX_ALTSVC = 16382;
function urlOrigin(s) {
  var u;
  try { u = new URL(s); } catch (e) {
    var err = nodeError(TypeError, "ERR_INVALID_URL", "Invalid URL");
    err.input = s;
    throw err;
  }
  return u.origin;
}
// RFC 7838's quoted-string characters.
var ALTSVC_VALUE = /^[\x09\x20-\x5b\x5d-\x7e\x80-\xff]*$/;
// Sends an ALTSVC frame: for an origin (a URL string, a URL, an object
// with an `origin`), or for a stream id.
ServerHttp2Session.prototype.altsvc = function altsvc(alt, originOrStream) {
  if (this._destroyed) throw E.INVALID_SESSION();
  var id = 0, origin;
  if (typeof originOrStream === "string") {
    origin = urlOrigin(originOrStream);
    if (origin === "null") throw E.ALTSVC_INVALID_ORIGIN();
  } else if (typeof originOrStream === "number") {
    if (originOrStream >>> 0 !== originOrStream || originOrStream === 0) {
      throw nodeError(RangeError, "ERR_OUT_OF_RANGE", 'The value of "originOrStream" is out of range. It must be > 0 && < 4294967296. Received ' + String(originOrStream));
    }
    id = originOrStream;
  } else if (originOrStream !== undefined) {
    if (originOrStream !== null && typeof originOrStream === "object") origin = originOrStream.origin;
    if (typeof origin !== "string") {
      throw argType("originOrStream", "one of type string or number or an instance of URL or Object", originOrStream);
    }
    if (origin === "null" || origin.length === 0) throw E.ALTSVC_INVALID_ORIGIN();
  }
  if (typeof alt !== "string") throw argType("alt", "of type string", alt);
  if (!ALTSVC_VALUE.test(alt)) throw nodeError(TypeError, "ERR_INVALID_CHAR", "Invalid character in alt");
  if (alt.length + (origin !== undefined ? origin.length : 0) > MAX_ALTSVC) throw E.ALTSVC_LENGTH();
  H.altsvc(this._h, id, origin || "", alt);
  this._pump();
};
// Sends an ORIGIN frame listing the origins (URL strings, URLs, objects
// with an `origin`).
ServerHttp2Session.prototype.origin = function origin() {
  if (this._destroyed) throw E.INVALID_SESSION();
  if (arguments.length === 0) return;
  var list = [], len = 0;
  for (var i = 0; i < arguments.length; i++) {
    var o = arguments[i];
    if (typeof o === "string") o = urlOrigin(o);
    else if (o !== null && o !== undefined && typeof o === "object") o = o.origin;
    if (typeof o !== "string") throw argType("origin", "of type string", o);
    if (o === "null") throw E.INVALID_ORIGIN();
    list.push(o);
    len += o.length;
  }
  if (len > MAX_ALTSVC) throw E.ORIGIN_LENGTH();
  H.origin(this._h, list);
  this._pump();
};

// ------------------------------------------------------------ ClientHttp2Session
function ClientHttp2Session(options, socket) {
  Http2Session.call(this, CLIENT, options, socket);
  this._pendingRequests = null;
  this._authority = undefined;
  this._protocol = undefined;
}
inherit(ClientHttp2Session, Http2Session);

var NO_PAYLOAD = new Set(["DELETE", "GET", "HEAD"]);
ClientHttp2Session.prototype.request = function request(headers, options) {
  if (this._destroyed) throw E.INVALID_SESSION();
  if (this._closed) throw E.GOAWAY_SESSION();
  this._updateTimer();
  if (headers !== null && headers !== undefined) {
    var keys = Object.keys(headers);
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      if (k[0] === ":") requestPseudo(k);
      else if (k && !TOKEN.test(k)) this.destroy(nodeError(TypeError, "ERR_INVALID_HTTP_TOKEN", 'Header name must be a valid HTTP token ["' + k + '"]'));
    }
  }
  assertObject(headers, "headers");
  assertObject(options, "options");
  var hs = Object.create(null);
  if (headers) {
    Object.keys(headers).forEach(function (k) { hs[k] = headers[k]; });
    if (headers[sensitiveHeaders] !== undefined) hs[sensitiveHeaders] = headers[sensitiveHeaders];
  }
  options = Object.assign({}, options);
  if (hs[":method"] === undefined) hs[":method"] = "GET";
  var connect = hs[":method"] === "CONNECT";
  if (!connect || hs[":protocol"] !== undefined) {
    if (getAuthority(hs) === undefined) hs[":authority"] = this._authority;
    if (hs[":scheme"] === undefined) hs[":scheme"] = this._protocol.slice(0, -1);
    if (hs[":path"] === undefined) hs[":path"] = "/";
  } else {
    if (hs[":authority"] === undefined) throw E.CONNECT_AUTHORITY();
    if (hs[":scheme"] !== undefined) throw E.CONNECT_SCHEME();
    if (hs[":path"] !== undefined) throw E.CONNECT_PATH();
  }
  validatePriority(options);
  if (options.endStream === undefined) options.endStream = NO_PAYLOAD.has(hs[":method"]);
  else if (typeof options.endStream !== "boolean") throw argType("options.endStream", "of type boolean", options.endStream);
  var list = mapToHeaders(hs);
  var s = new ClientHttp2Stream(this, undefined, {});
  s._sentHeaders = hs;
  s._origin = hs[":scheme"] + "://" + getAuthority(hs);
  if (options.endStream) s.end();
  if (options.waitForTrailers) s._st.hasTrailers = true;
  var signal = options.signal;
  if (signal) {
    var abort = function () {
      var e = new Error("The operation was aborted");
      e.name = "AbortError";
      e.code = "ABORT_ERR";
      if (signal.reason !== undefined) e.cause = signal.reason;
      s.destroy(e);
    };
    if (signal.aborted) abort();
    else {
      signal.addEventListener("abort", abort, { once: true });
      s.once("close", function () { signal.removeEventListener("abort", abort); });
    }
  }
  var self = this;
  var go = function () { requestOnConnect(self, s, list, options); };
  if (this.connecting) {
    if (this._pendingRequests) this._pendingRequests.push(go);
    else {
      this._pendingRequests = [go];
      this.once("connect", function () {
        var q = self._pendingRequests;
        self._pendingRequests = null;
        q.forEach(function (f) { f(); });
      });
    }
  } else {
    go();
  }
  return s;
};
function requestOnConnect(session, s, list, options) {
  if (session._destroyed || s.destroyed) return;
  if (session._closed) { s.destroy(E.GOAWAY_SESSION()); return; }
  var end = !!options.endStream && !options.waitForTrailers;
  var ret = H.request(session._h, list[0], list[1], end);
  if (typeof ret === "string") {
    if (ret === "ids") s.destroy(E.OUT_OF_STREAMS());
    else if (ret === "goaway") s.destroy(E.GOAWAY_SESSION());
    else session.destroy(E.INVALID_SESSION());
    return;
  }
  if (end) s._st.endSent = true;
  s._init(ret);
  session._pump();
}

// ------------------------------------------------------------ Http2Stream
function Http2Stream(session, options) {
  options = Object.assign({}, options, { allowHalfOpen: true, decodeStrings: false, autoDestroy: false });
  Duplex.call(this, options);
  this._session = session;
  this._id = undefined;
  session._pendingStreams.add(this);
  this._st = {
    didRead: false,
    closed: false,
    aborted: false,
    rstCode: NO_ERROR,
    headersSent: false,
    trailersReady: false,
    hasTrailers: false,
    endAfterHeaders: false,
    headRequest: false,
    endSent: false,
    finalCb: null
  };
  this._sentHeaders = undefined;
  this._sentTrailers = undefined;
  this._infoHeaders = undefined;
  this._drainCbs = [];
  this._timer = null;
  this._timeoutMs = 0;
  this._request = undefined;
  this._response = undefined;
  this._proxySocket = null;
  // Whether data is given back to the sender as it arrives; what arrived
  // while not (given back once reading starts).
  this._reading = false;
  this._unconsumed = 0;
  this._explicitRead = false;
  this.on("pause", streamOnPause);
  this.on("resume", streamOnResume);
  // Corked until it has an id, as Node's: writes made before then go out
  // together (one `_writev`, so one DATA frame) once it is ready.
  this.cork();
}
inherit(Http2Stream, Duplex);
function streamOnPause() { this._reading = false; }
function streamOnResume() { this._startReading(); }
Http2Stream.prototype._startReading = function () {
  if (this.destroyed) return;
  if (this._id === undefined) {
    if (!this._readOnReady) {
      this._readOnReady = true;
      this.once("ready", function () { this._readOnReady = false; this._startReading(); });
    }
    return;
  }
  this._reading = true;
  var n = this._unconsumed;
  var session = this._session;
  if (n > 0 && session && session._h) {
    this._unconsumed = 0;
    H.consume(session._h, this._id, n);
    session._pump();
  }
};
Http2Stream.prototype.read = function read(n) {
  this._explicitRead = true;
  return Duplex.prototype.read.call(this, n);
};

Http2Stream.prototype._init = function (id) {
  var session = this._session;
  session._pendingStreams.delete(this);
  session._streams.set(id, this);
  this._id = id;
  this.uncork();
  this.emit("ready");
};
Http2Stream.prototype._updateTimer = function () {
  if (this.destroyed) return;
  if (this._timer && typeof this._timer.refresh === "function") this._timer.refresh();
  if (this._session) this._session._updateTimer();
};
Http2Stream.prototype.setTimeout = function setTimeout(ms, cb) {
  setTimeoutOn(this, ms, cb);
  return this;
};
Http2Stream.prototype._onTimeout = function () {
  this.emit("timeout");
};
Http2Stream.prototype._onData = function (buf, end) {
  this._updateTimer();
  if (buf.length && !this.push(buf)) this._reading = false;
  if (end) this.push(null);
};
Http2Stream.prototype._onDrain = function () {
  var cbs = this._drainCbs.splice(0);
  for (var i = 0; i < cbs.length; i++) cbs[i]();
};
// The native stream closed (both sides ended, or a RST_STREAM either way).
Http2Stream.prototype._onClose = function (code) {
  if (this.destroyed) return;
  if (!this._st.closed) closeStream(this, code, false);
  var self = this;
  if (!this.readable || code !== NO_ERROR) {
    this.destroy();
  } else {
    this.on("end", function () { self._maybeDestroy(); });
    this.push(null);
    // (A server that never looked at the request body drains it.)
    if (this._session && this._session._type === SERVER && !this._st.didRead && this.readableFlowing === null) this.resume();
    else this.read(0);
  }
};
Http2Stream.prototype._maybeDestroy = function (code) {
  if (code !== undefined && code !== NO_ERROR) { this.destroy(); return; }
  if (this.writableFinished) {
    if (!this.readable && this._st.closed) { this.destroy(); return; }
    var st = this._st;
    if (st.headersSent && this._session && this._session._type === SERVER && !st.hasTrailers &&
        !st.didRead && this.readableFlowing === null) {
      later(function (s) { s.close(); }, this);
    }
  }
};
function closeStream(s, code, rst, force) {
  var st = s._st;
  st.closed = true;
  st.rstCode = code;
  s.setTimeout(0);
  s.removeAllListeners("timeout");
  var ending = s._writableState.ending;
  if (!ending) {
    if (!st.aborted) {
      st.aborted = true;
      s.emit("aborted");
    }
    s.end();
  }
  if (rst) {
    var finish = function () { finishCloseStream(s, code); };
    if (!ending || s.writableFinished || code !== NO_ERROR || force) finish();
    else s.once("finish", finish);
  }
}
function finishCloseStream(s, code) {
  var send = function () {
    var session = s._session || s._lastSession;
    // (Not while the session is being destroyed: its GOAWAY is the last
    // frame.)
    if (session && session._h && !session._destroyed && s._id !== undefined) {
      H.rst(session._h, s._id, code);
      session._pump();
    }
  };
  if (s._id === undefined) {
    s.push(null);
    s.once("ready", send);
    return;
  }
  send();
}
Http2Stream.prototype._write = function (chunk, encoding, cb) {
  var self = this;
  if (this._id === undefined) {
    this.once("ready", function () { self._write(chunk, encoding, cb); });
    return;
  }
  if (this.destroyed || !this._session || !this._session._h) return;
  this._updateTimer();
  if (!this._st.headersSent) this._proceed();
  if (typeof chunk === "string") chunk = Buf.from(chunk, encoding);
  var session = this._session;
  tick(endAfterWrite, this);
  var r = H.data(session._h, this._id, chunk, false);
  // (The callback runs once the chunk is framed, as Node's runs once it is
  // written.)
  if (r === false) this._drainCbs.push(function () { cb(); });
  session._pump();
  if (r !== false) cb();
};
// Writes buffered behind one in flight (or while corked) are handed over
// together and framed as one run of DATA, as Node's `_writev` does.
Http2Stream.prototype._writev = function (chunks, cb) {
  var parts = new Array(chunks.length);
  for (var i = 0; i < chunks.length; i++) {
    var c = chunks[i].chunk;
    parts[i] = typeof c === "string" ? Buf.from(c, chunks[i].encoding) : c;
  }
  this._write(Buf.concat(parts), "buffer", cb);
};
// As Node: when the writable side is ending with nothing more buffered, the
// stream ends right after this write, so its last DATA frame carries
// END_STREAM (not when trailers are to follow).
function endAfterWrite(s) {
  var ws = s._writableState;
  var session = s._session;
  if (s.destroyed || !ws.ending || ws.queue.length || s._st.hasTrailers || s._st.endSent) return;
  if (!session || !session._h || session._destroyed) return;
  s._st.endSent = true;
  H.data(session._h, s._id, Buf.alloc(0), true);
  session._pump();
}
Http2Stream.prototype._final = function (cb) {
  var self = this;
  if (this._id === undefined) {
    this.once("ready", function () { self._final(cb); });
    return;
  }
  var session = this._session;
  if (this.destroyed || !session || !session._h || session._destroyed) { cb(); return; }
  if (!this._st.headersSent) {
    // (A server stream ends with its response: `respond()` finishes it.)
    this._st.finalCb = cb;
    return;
  }
  if (this._st.hasTrailers) {
    this._st.trailersReady = true;
    tick(function () {
      if (self.destroyed || self._st.closed) return;
      if (!self.emit("wantTrailers")) self.sendTrailers({});
    });
    cb();
    return;
  }
  if (!this._st.endSent) {
    this._st.endSent = true;
    H.data(session._h, this._id, Buf.alloc(0), true);
    session._pump();
  }
  cb();
};
Http2Stream.prototype._read = function () {
  if (this.destroyed) { this.push(null); return; }
  var rs = this._readableState;
  if (rs.flowing === null && !rs.readableListening && !this._explicitRead) {
    // (The stream asking itself for data, not a reader: the sender waits
    // until there is one.)
    rs.reading = false;
    return;
  }
  this._st.didRead = true;
  this._startReading();
};
Http2Stream.prototype._proceed = function () {};
Http2Stream.prototype.priority = function priority(options) {
  if (this.destroyed) throw E.INVALID_STREAM();
  assertObject(options, "options");
  validatePriority(Object.assign({}, options));
  this._updateTimer();
};
Http2Stream.prototype.sendTrailers = function sendTrailers(headers) {
  if (this.destroyed || this._st.closed) throw E.INVALID_STREAM();
  if (this._sentTrailers) throw E.TRAILERS_ALREADY_SENT();
  if (!this._st.trailersReady) throw E.TRAILERS_NOT_READY();
  assertObject(headers, "headers");
  var hs = Object.assign(Object.create(null), headers);
  var list = mapToHeaders(hs, trailerPseudo);
  this._sentTrailers = hs;
  this._updateTimer();
  var self = this;
  later(function () {
    var session = self._session;
    if (self.destroyed || !session || !session._h) return;
    self._st.endSent = true;
    if (list[0].length === 0) H.data(session._h, self._id, Buf.alloc(0), true);
    else H.trailers(session._h, self._id, list[0], list[1]);
    session._pump();
  });
};
Http2Stream.prototype.close = function close(code, cb) {
  if (code === undefined) code = NO_ERROR;
  if (typeof code !== "number" || code % 1 !== 0 || code < 0 || code > MAX_INT) {
    if (typeof code !== "number") throw argType("code", "of type number", code);
    throw nodeError(RangeError, "ERR_OUT_OF_RANGE", 'The value of "code" is out of range. It must be >= 0 && <= 4294967295. Received ' + String(code));
  }
  if (cb !== undefined && typeof cb !== "function") throw argType("callback", "of type function", cb);
  if (this._st.closed) return;
  if (cb !== undefined) this.once("close", cb);
  closeStream(this, code, true);
};
Http2Stream.prototype._destroy = function (err, cb) {
  var session = this._session;
  var st = this._st;
  var sessionCode = session ? session._goawayCode || session._destroyCode : NO_ERROR;
  var code = st.closed ? st.rstCode : sessionCode;
  if (err !== null && err !== undefined) {
    if (sessionCode) code = sessionCode;
    else if (err && err.name === "AbortError") code = CANCEL;
    else code = INTERNAL_ERROR;
  }
  var hasId = this._id !== undefined;
  this._lastSession = session;
  if (!st.closed) closeStream(this, code, hasId, true);
  this.push(null);
  if (this._timer) { g.clearTimeout(this._timer); this._timer = null; }
  if (session) {
    if (hasId) session._streams.delete(this._id);
    else session._pendingStreams.delete(this);
  }
  this._drainCbs.length = 0;
  if ((err === null || err === undefined) && code !== NO_ERROR && code !== CANCEL) err = E.STREAM_ERROR(errorName(code));
  this._session = undefined;
  if (session) later(function () { session._maybeDestroy(); });
  cb(err);
};
getters(Http2Stream.prototype, {
  bufferSize: function () { return this.writableLength; },
  endAfterHeaders: function () { return this._st.endAfterHeaders; },
  sentHeaders: function () { return this._sentHeaders; },
  sentTrailers: function () { return this._sentTrailers; },
  sentInfoHeaders: function () { return this._infoHeaders; },
  pending: function () { return this._id === undefined; },
  id: function () { return this._id; },
  session: function () { return this._session; },
  headersSent: function () { return this._st.headersSent; },
  aborted: function () { return this._st.aborted; },
  headRequest: function () { return this._st.headRequest; },
  rstCode: function () { return this._st.rstCode; },
  closed: function () { return this._st.closed; },
  state: function () {
    var session = this._session;
    if (this.destroyed || this._id === undefined || !session || !session._h) return {};
    var s = H.streamState(session._h, this._id);
    if (!s) return { state: 7, weight: 16, sumDependencyWeight: 0, localClose: 1, remoteClose: 1, localWindowSize: 0 };
    return {
      state: s.state,
      weight: 16,
      sumDependencyWeight: 0,
      // (A reserved stream is closed for the side that never sends on it.)
      localClose: s.state === 4 || s.state === 5 || s.state === 7 ? 1 : 0,
      remoteClose: s.state === 3 || s.state === 6 || s.state === 7 ? 1 : 0,
      localWindowSize: s.localWindowSize
    };
  }
});

// ------------------------------------------------------------ ServerHttp2Stream
function ServerHttp2Stream(session, id, options, headers) {
  Http2Stream.call(this, session, options);
  this._init(id);
  this._protocol = headers[":scheme"];
  this._authority = getAuthority(headers);
}
inherit(ServerHttp2Stream, Http2Stream);
getters(ServerHttp2Stream.prototype, {
  pushAllowed: function () {
    var session = this._session;
    return !this.destroyed && !this._st.closed && !!session && !session._closed && !session._destroyed &&
      session.remoteSettings.enablePush === true;
  }
});
// Promises a pushed stream (PUSH_PROMISE with these request headers) and
// hands it to `callback(err, pushStream, headers, flags)` to respond on.
ServerHttp2Stream.prototype.pushStream = function pushStream(headers, options, callback) {
  if (!this.pushAllowed) throw E.PUSH_DISABLED();
  if (this._id % 2 === 0) throw E.NESTED_PUSH();
  var session = this._session;
  this._updateTimer();
  if (typeof options === "function") { callback = options; options = undefined; }
  if (typeof callback !== "function") throw argType("callback", "of type function", callback);
  assertObject(options, "options");
  options = Object.assign({}, options);
  options.endStream = !!options.endStream;
  assertObject(headers, "headers");
  var hs = Object.assign(Object.create(null), headers);
  if (hs[":method"] === undefined) hs[":method"] = "GET";
  if (getAuthority(hs) === undefined) hs[":authority"] = this._authority;
  if (hs[":scheme"] === undefined) hs[":scheme"] = this._protocol;
  if (hs[":path"] === undefined) hs[":path"] = "/";
  var headRequest = false;
  if (hs[":method"] === "HEAD") headRequest = options.endStream = true;
  var list = mapToHeaders(hs);
  var ret = H.pushPromise(session._h, this._id, list[0], list[1]);
  session._pump();
  if (typeof ret === "string") {
    var err;
    if (ret === "ids") err = E.OUT_OF_STREAMS();
    else if (ret === "disabled") err = E.PUSH_DISABLED();
    else if (ret === "goaway") err = E.GOAWAY_SESSION();
    else err = E.INVALID_STREAM();
    tick(callback, err);
    return;
  }
  var s = new ServerHttp2Stream(session, ret, options, hs);
  s._sentHeaders = hs;
  s.push(null);
  if (options.endStream) s.end();
  if (headRequest) s._st.headRequest = true;
  tick(callback, null, s, hs, 0);
};
function processHeaders(old, options) {
  assertObject(old, "headers");
  var headers = Object.create(null);
  if (old !== null && old !== undefined) {
    for (var k in old) if (Object.prototype.hasOwnProperty.call(old, k)) headers[k] = old[k];
    headers[sensitiveHeaders] = old[sensitiveHeaders];
  }
  var status = headers[":status"] = (headers[":status"] | 0) || 200;
  if (options.sendDate === undefined || options.sendDate === null || options.sendDate) {
    if (headers.date === undefined || headers.date === null) headers.date = utcDate();
  }
  if (status < 200 || status > 599) throw E.STATUS_INVALID(headers[":status"]);
  var never = headers[sensitiveHeaders];
  if (never !== undefined && !Array.isArray(never)) {
    throw nodeError(TypeError, "ERR_INVALID_ARG_VALUE", "The argument 'headers[http2.neverIndex]' is invalid. Received " + String(never));
  }
  return headers;
}
ServerHttp2Stream.prototype.respond = function respond(headers, options) {
  if (this.destroyed || this._st.closed) throw E.INVALID_STREAM();
  if (this._st.headersSent) throw E.HEADERS_SENT();
  assertObject(options, "options");
  options = Object.assign({}, options);
  this._updateTimer();
  var endStream = !!options.endStream;
  if (options.waitForTrailers) this._st.hasTrailers = true;
  headers = processHeaders(headers, options);
  var list = mapToHeaders(headers, responsePseudo);
  this._sentHeaders = headers;
  this._st.headersSent = true;
  var status = headers[":status"] | 0;
  if (status === 204 || status === 205 || status === 304 || this._st.headRequest === true) endStream = true;
  var session = this._session;
  var nativeEnd = endStream && !this._st.hasTrailers;
  H.headers(session._h, this._id, list[0], list[1], nativeEnd);
  if (nativeEnd) this._st.endSent = true;
  if (endStream) this.end();
  session._pump();
  var fin = this._st.finalCb;
  if (fin) {
    this._st.finalCb = null;
    this._final(fin);
  }
};
ServerHttp2Stream.prototype._proceed = ServerHttp2Stream.prototype.respond;
ServerHttp2Stream.prototype.additionalHeaders = function additionalHeaders(headers) {
  if (this.destroyed || this._st.closed) throw E.INVALID_STREAM();
  if (this._st.headersSent) throw E.HEADERS_AFTER_RESPOND();
  assertObject(headers, "headers");
  var hs = Object.assign(Object.create(null), headers);
  if (hs[":status"] !== null && hs[":status"] !== undefined) {
    var status = hs[":status"] |= 0;
    if (status === 101) throw E.STATUS_101();
    if (status < 100 || status >= 200) throw E.INVALID_INFO_STATUS(hs[":status"]);
  }
  this._updateTimer();
  var list = mapToHeaders(hs, responsePseudo);
  if (!this._infoHeaders) this._infoHeaders = [hs];
  else this._infoHeaders.push(hs);
  H.headers(this._session._h, this._id, list[0], list[1], false);
  this._session._pump();
};
// A file's contents as the response body (`offset` / `length` select a
// range), read asynchronously.
function respondFromFile(s, path, fd, headers, options) {
  if (s.destroyed || s._st.closed) throw E.INVALID_STREAM();
  if (s._st.headersSent) throw E.HEADERS_SENT();
  assertObject(options, "options");
  options = Object.assign({}, options);
  var fs = lib.fs;
  var offset = options.offset !== undefined ? options.offset : 0;
  var length = options.length !== undefined ? options.length : -1;
  headers = processHeaders(headers, options);
  var status = headers[":status"] | 0;
  if (status === 204 || status === 205 || status === 304) throw E.PAYLOAD_FORBIDDEN(status);
  var fail = function (err) {
    if (typeof options.onError === "function") options.onError(err);
    else s.destroy(err);
  };
  var withStat = function (err, stat) {
    if (s.destroyed) return;
    if (err) { fail(err); return; }
    if (stat.isDirectory && stat.isDirectory()) { fail(E.SEND_FILE()); return; }
    if (typeof options.statCheck === "function" && options.statCheck(stat, headers, options) === false) return;
    var size = stat.size;
    var end = length < 0 ? size : Math.min(size, offset + length);
    var len = Math.max(0, end - offset);
    if (headers["content-length"] === undefined) headers["content-length"] = len;
    var read = function (e, data) {
      if (s.destroyed) return;
      if (e) { fail(e); return; }
      s.respond(headers, { waitForTrailers: options.waitForTrailers, sendDate: false });
      s.end(data.subarray(offset, offset + len));
    };
    if (path !== null) fs.readFile(path, read);
    else {
      var buf = Buf.alloc(len);
      fs.read(fd, buf, 0, len, offset, function (e, n) { read(e, e ? null : Buf.concat([Buf.alloc(offset), buf.subarray(0, n)])); });
    }
  };
  if (path !== null) fs.stat(path, withStat);
  else fs.fstat(fd, withStat);
}
ServerHttp2Stream.prototype.respondWithFile = function respondWithFile(path, headers, options) {
  respondFromFile(this, String(path), null, headers, options);
};
ServerHttp2Stream.prototype.respondWithFD = function respondWithFD(fd, headers, options) {
  if (fd && typeof fd === "object" && typeof fd.fd === "number") fd = fd.fd;
  respondFromFile(this, null, fd, headers, options);
};

// ------------------------------------------------------------ ClientHttp2Stream
function ClientHttp2Stream(session, id, options) {
  Http2Stream.call(this, session, options);
  this._st.headersSent = true;
  if (id !== undefined) this._init(id);
  this.on("headers", function (headers) { if (headers[":status"] === 100) this.emit("continue"); });
}
inherit(ClientHttp2Stream, Http2Stream);

// ------------------------------------------------------------ compatibility API
// The compatibility API's `socket`: the stream's session socket, guarded
// (no reads or writes), with a few operations mapped onto the stream.
var STREAM_SOCKET_OPS = new Set(["on", "once", "end", "emit", "destroy"]);
var STREAM_FORBIDDEN_OPS = new Set(["write", "read", "pause", "resume"]);
function socketRef(stream) {
  var session = stream.session;
  return session !== undefined ? session._socket : stream;
}
var compatSocketHandler = {
  has: function (stream, prop) { return (prop in stream) || (prop in Object(socketRef(stream))); },
  get: function (stream, prop) {
    if (STREAM_SOCKET_OPS.has(prop)) return stream[prop].bind(stream);
    if (prop === "writable" || prop === "destroyed") return stream[prop];
    if (prop === "readable") {
      if (stream.destroyed) return false;
      var req = stream._request;
      return req ? req.readable : stream.readable;
    }
    if (prop === "setTimeout") {
      var session = stream.session;
      return session !== undefined ? session.setTimeout.bind(session) : stream.setTimeout.bind(stream);
    }
    if (STREAM_FORBIDDEN_OPS.has(prop)) throw E.NO_SOCKET_MANIPULATION();
    var ref = socketRef(stream);
    var v = ref[prop];
    return typeof v === "function" ? v.bind(ref) : v;
  },
  getPrototypeOf: function (stream) { return Object.getPrototypeOf(socketRef(stream)); },
  set: function (stream, prop, value) {
    if (STREAM_SOCKET_OPS.has(prop) || prop === "writable" || prop === "readable" || prop === "destroyed") {
      stream[prop] = value;
      return true;
    }
    if (prop === "setTimeout") {
      var session = stream.session;
      if (session !== undefined) session.setTimeout = value;
      else stream.setTimeout = value;
      return true;
    }
    if (STREAM_FORBIDDEN_OPS.has(prop)) throw E.NO_SOCKET_MANIPULATION();
    socketRef(stream)[prop] = value;
    return true;
  }
};
function compatSocket(stream) {
  if (!stream) return null;
  if (!stream._proxySocket) stream._proxySocket = new Proxy(stream, compatSocketHandler);
  return stream._proxySocket;
}

function Http2ServerRequest(stream, headers, options, rawHeaders) {
  Readable.call(this, Object.assign({ autoDestroy: false }, options));
  this._state = { closed: false, didRead: false };
  this._headers = headers;
  this._rawHeaders = rawHeaders;
  this._trailers = {};
  this._rawTrailers = [];
  this._stream = stream;
  this._aborted = false;
  stream._request = this;
  var req = this;
  stream.on("trailers", function (trailers, flags, raw) {
    Object.assign(req._trailers, trailers);
    req._rawTrailers.push.apply(req._rawTrailers, raw);
  });
  stream.on("data", function (chunk) { if (!req.push(chunk)) stream.pause(); });
  stream.on("end", function () { req.push(null); });
  stream.on("error", function () {});
  stream.on("aborted", function () {
    if (!req._state.closed) {
      req._aborted = true;
      req.emit("aborted");
    }
  });
  stream.on("close", function () {
    var st = req._state;
    st.closed = true;
    req.push(null);
    if (!st.didRead && !req._readableState.flowing) req.resume();
    stream._request = undefined;
    req.emit("close");
  });
  stream.on("timeout", function () { req.emit("timeout"); });
  this.on("pause", function () { stream.pause(); });
  this.on("resume", function () { stream.resume(); });
}
inherit(Http2ServerRequest, Readable);
Http2ServerRequest.prototype._read = function _read(nread) {
  var st = this._state;
  if (!st.closed) {
    if (!st.didRead) st.didRead = true;
    var s = this._stream;
    tick(function () { s.resume(); });
  } else {
    this.push(null);
  }
};
Http2ServerRequest.prototype.setTimeout = function setTimeout(ms, cb) {
  if (!this._state.closed) this._stream.setTimeout(ms, cb);
  return this;
};
getters(Http2ServerRequest.prototype, {
  aborted: function () { return this._aborted; },
  complete: function () { return this._aborted || this.readableEnded || this._state.closed || this._stream.destroyed; },
  stream: function () { return this._stream; },
  headers: function () { return this._headers; },
  rawHeaders: function () { return this._rawHeaders; },
  trailers: function () { return this._trailers; },
  rawTrailers: function () { return this._rawTrailers; },
  httpVersionMajor: function () { return 2; },
  httpVersionMinor: function () { return 0; },
  httpVersion: function () { return "2.0"; },
  socket: function () { return compatSocket(this._stream); },
  connection: function () { return this.socket; },
  authority: function () { return getAuthority(this._headers); },
  scheme: function () { return this._headers[":scheme"]; }
});
Object.defineProperty(Http2ServerRequest.prototype, "method", {
  configurable: true,
  get: function () { return this._headers[":method"]; },
  set: function (m) {
    if (typeof m !== "string" || m.trim() === "") throw nodeError(TypeError, "ERR_INVALID_ARG_VALUE", "The argument 'method' must be a non-empty string. Received " + String(m));
    this._headers[":method"] = m;
  }
});
Object.defineProperty(Http2ServerRequest.prototype, "url", {
  configurable: true,
  get: function () { return this._headers[":path"]; },
  set: function (u) { this._headers[":path"] = u; }
});

function Http2ServerResponse(stream, options) {
  lib.stream.Stream.call(this, options);
  this._state = { closed: false, ending: false, destroyed: false, headRequest: false, sendDate: true, statusCode: 200, statusMessage: "" };
  this._headers = Object.create(null);
  this._trailers = Object.create(null);
  this._stream = stream;
  stream._response = this;
  this.writable = true;
  this.req = stream._request;
  var res = this;
  stream.on("drain", function () { res.emit("drain"); });
  stream.on("close", onStreamCloseResponse);
  stream.on("wantTrailers", function () { stream.sendTrailers(res._trailers); });
  stream.on("timeout", function () { res.emit("timeout"); });
}
inherit(Http2ServerResponse, lib.stream.Stream);
function onStreamCloseResponse() {
  var res = this._response;
  if (res === undefined) return;
  var st = res._state;
  if (this.headRequest !== st.headRequest) return;
  st.closed = true;
  this._response = undefined;
  res.emit("finish");
  res.emit("close");
}
getters(Http2ServerResponse.prototype, {
  _header: function () { return this.headersSent; },
  writableEnded: function () { return this._state.ending; },
  finished: function () { return this._state.ending; },
  socket: function () { return compatSocket(this._stream); },
  connection: function () { return this.socket; },
  stream: function () { return this._stream; },
  headersSent: function () { return this._stream.headersSent; },
  writableCorked: function () { return this._stream.writableCorked; },
  writableHighWaterMark: function () { return this._stream.writableHighWaterMark; },
  writableFinished: function () { return this._stream.writableFinished; },
  writableLength: function () { return this._stream.writableLength; }
});
Object.defineProperty(Http2ServerResponse.prototype, "sendDate", {
  configurable: true,
  get: function () { return this._state.sendDate; },
  set: function (v) { this._state.sendDate = !!v; }
});
Object.defineProperty(Http2ServerResponse.prototype, "statusCode", {
  configurable: true,
  get: function () { return this._state.statusCode; },
  set: function (code) {
    code |= 0;
    if (code >= 100 && code < 200) throw nodeError(RangeError, "ERR_HTTP2_INFO_STATUS_NOT_ALLOWED", "Informational status codes cannot be used");
    if (code < 100 || code > 599) throw E.STATUS_INVALID(code);
    this._state.statusCode = code;
  }
});
Object.defineProperty(Http2ServerResponse.prototype, "statusMessage", {
  configurable: true,
  get: function () { return ""; },
  set: function () {}
});
function checkHeader(name, value) {
  if (typeof name !== "string") throw argType("name", "of type string", name);
  if (name[0] === ":") throw nodeError(TypeError, "ERR_HTTP2_PSEUDOHEADER_NOT_ALLOWED", "Cannot set HTTP/2 pseudo-headers");
  if (value === undefined || value === null) throw nodeError(TypeError, "ERR_HTTP2_INVALID_HEADER_VALUE", 'Invalid value "' + value + '" for header "' + name + '"');
  if (!TOKEN.test(name)) throw nodeError(TypeError, "ERR_INVALID_HTTP_TOKEN", 'Header name must be a valid HTTP token ["' + name + '"]');
}
Http2ServerResponse.prototype.setTrailer = function setTrailer(name, value) {
  checkHeader(name, value);
  this._trailers[String(name).trim().toLowerCase()] = value;
};
Http2ServerResponse.prototype.addTrailers = function addTrailers(headers) {
  var self = this;
  Object.keys(headers).forEach(function (k) { self.setTrailer(k, headers[k]); });
};
Http2ServerResponse.prototype.getHeader = function getHeader(name) {
  if (typeof name !== "string") throw argType("name", "of type string", name);
  return this._headers[name.trim().toLowerCase()];
};
Http2ServerResponse.prototype.getHeaderNames = function getHeaderNames() { return Object.keys(this._headers); };
Http2ServerResponse.prototype.getHeaders = function getHeaders() { return Object.assign(Object.create(null), this._headers); };
Http2ServerResponse.prototype.hasHeader = function hasHeader(name) {
  if (typeof name !== "string") throw argType("name", "of type string", name);
  return this._headers[name.trim().toLowerCase()] !== undefined;
};
Http2ServerResponse.prototype.removeHeader = function removeHeader(name) {
  if (typeof name !== "string") throw argType("name", "of type string", name);
  if (this._stream.headersSent) throw E.HEADERS_SENT();
  name = name.trim().toLowerCase();
  if (name === "date") { this._state.sendDate = false; return; }
  delete this._headers[name];
};
Http2ServerResponse.prototype.setHeader = function setHeader(name, value) {
  if (this._stream.headersSent) throw E.HEADERS_SENT();
  this._setHeader(name, value);
  return this;
};
Http2ServerResponse.prototype._setHeader = function (name, value) {
  name = String(name).trim().toLowerCase();
  checkHeader(name, value);
  if (illegalConnectionHeader(name, String(value))) return;
  this._headers[name] = value;
};
Http2ServerResponse.prototype.setHeaders = function setHeaders(headers) {
  var self = this;
  if (headers instanceof Map) headers.forEach(function (v, k) { self.setHeader(k, v); });
  else if (headers && typeof headers.forEach === "function") headers.forEach(function (v, k) { self.setHeader(k, v); });
  return this;
};
Http2ServerResponse.prototype.appendHeader = function appendHeader(name, value) {
  if (this._stream.headersSent) throw E.HEADERS_SENT();
  this._appendHeader(name, value);
  return this;
};
Http2ServerResponse.prototype._appendHeader = function (name, value) {
  name = String(name).trim().toLowerCase();
  checkHeader(name, value);
  if (illegalConnectionHeader(name, String(value))) return;
  var existing = this._headers[name];
  if (existing === undefined) this._headers[name] = value;
  else this._headers[name] = [].concat(existing, value);
};
Http2ServerResponse.prototype.flushHeaders = function flushHeaders() {
  if (!this._state.closed && !this._stream.headersSent) this.writeHead(this._state.statusCode);
};
Http2ServerResponse.prototype.writeHead = function writeHead(statusCode, statusMessage, headers) {
  var st = this._state;
  if (st.closed || this._stream.destroyed) return this;
  if (this._stream.headersSent) throw E.HEADERS_SENT();
  if (headers === undefined && typeof statusMessage === "object") headers = statusMessage;
  var i;
  if (Array.isArray(headers)) {
    var tuples = headers.length && Array.isArray(headers[0]);
    if (!tuples && headers.length % 2 !== 0) throw nodeError(TypeError, "ERR_INVALID_ARG_VALUE", "The argument 'headers' is invalid.");
    for (i = 0; i < headers.length; i += tuples ? 1 : 2) this.removeHeader(tuples ? headers[i][0] : headers[i]);
    for (i = 0; i < headers.length; i += tuples ? 1 : 2) {
      if (tuples) this._appendHeader(headers[i][0], headers[i][1]);
      else this._appendHeader(headers[i], headers[i + 1]);
    }
  } else if (headers && typeof headers === "object") {
    var keys = Object.keys(headers);
    for (i = 0; i < keys.length; i++) this._setHeader(keys[i], headers[keys[i]]);
  }
  this.statusCode = statusCode;
  this._beginSend();
  return this;
};
Http2ServerResponse.prototype._beginSend = function () {
  var st = this._state;
  var hs = this._headers;
  hs[":status"] = st.statusCode;
  var s = this._stream;
  if (!s.destroyed && !s.headersSent) s.respond(hs, { sendDate: st.sendDate, waitForTrailers: true });
  delete hs[":status"];
};
Http2ServerResponse.prototype.cork = function cork() { this._stream.cork(); };
Http2ServerResponse.prototype.uncork = function uncork() { this._stream.uncork(); };
Http2ServerResponse.prototype.write = function write(chunk, encoding, cb) {
  var st = this._state;
  if (typeof encoding === "function") { cb = encoding; encoding = "utf8"; }
  var err;
  if (st.ending) err = E.WRITE_AFTER_END();
  else if (st.closed) err = E.INVALID_STREAM();
  else if (st.destroyed) return false;
  if (err) {
    if (typeof cb === "function") tick(cb, err);
    this.destroy(err);
    return false;
  }
  var s = this._stream;
  if (!s.headersSent) this.writeHead(st.statusCode);
  return s.write(chunk, encoding, cb);
};
Http2ServerResponse.prototype.end = function end(chunk, encoding, cb) {
  var s = this._stream;
  var st = this._state;
  if (typeof chunk === "function") { cb = chunk; chunk = null; }
  else if (typeof encoding === "function") { cb = encoding; encoding = "utf8"; }
  if ((st.closed || st.ending) && st.headRequest === s.headRequest) {
    if (typeof cb === "function") tick(cb);
    return this;
  }
  if (chunk !== null && chunk !== undefined) this.write(chunk, encoding);
  st.headRequest = s.headRequest;
  st.ending = true;
  if (typeof cb === "function") {
    if (s.writableEnded) this.once("finish", cb);
    else s.once("finish", cb);
  }
  if (!s.headersSent) this.writeHead(st.statusCode);
  if (st.closed || s.destroyed) onStreamCloseResponse.call(s);
  else s.end();
  return this;
};
Http2ServerResponse.prototype.destroy = function destroy(err) {
  if (this._state.destroyed) return;
  this._state.destroyed = true;
  this._stream.destroy(err);
};
Http2ServerResponse.prototype.setTimeout = function setTimeout(ms, cb) {
  if (!this._state.closed) this._stream.setTimeout(ms, cb);
  return this;
};
Http2ServerResponse.prototype.createPushResponse = function createPushResponse(headers, cb) {
  if (typeof cb !== "function") throw argType("callback", "of type function", cb);
  var st = this._state;
  if (st.closed) { tick(cb, E.INVALID_STREAM()); return; }
  var Res = this.constructor;
  this._stream.pushStream(headers, {}, function (err, stream) {
    if (err) { cb(err); return; }
    cb(null, new Res(stream));
  });
};
Http2ServerResponse.prototype.writeContinue = function writeContinue() {
  var s = this._stream;
  if (s.headersSent || this._state.closed) return false;
  s.additionalHeaders({ ":status": 100 });
  return true;
};
Http2ServerResponse.prototype.writeEarlyHints = function writeEarlyHints(hints) {
  var s = this._stream;
  if (s.headersSent || this._state.closed) return false;
  var hs = Object.create(null);
  Object.keys(hints || {}).forEach(function (k) { hs[k.trim().toLowerCase()] = hints[k]; });
  hs[":status"] = 103;
  s.additionalHeaders(hs);
  return true;
};

function onServerStream(Req, Res, s, headers, flags, rawHeaders) {
  var server = this;
  var req = new Req(s, headers, undefined, rawHeaders);
  var res = new Res(s);
  if (headers[":method"] === "CONNECT") {
    if (!server.emit("connect", req, res)) {
      res.statusCode = 405;
      res.end();
    }
    return;
  }
  if (headers.expect !== undefined) {
    if (headers.expect === "100-continue") {
      if (server.listenerCount("checkContinue")) server.emit("checkContinue", req, res);
      else {
        res.writeContinue();
        server.emit("request", req, res);
      }
    } else if (server.listenerCount("checkExpectation")) {
      server.emit("checkExpectation", req, res);
    } else {
      res.statusCode = 417;
      res.end();
    }
    return;
  }
  server.emit("request", req, res);
}

// ------------------------------------------------------------ servers
function initializeOptions(options) {
  assertObject(options, "options");
  options = Object.assign({}, options);
  assertObject(options.settings, "options.settings");
  options.settings = Object.assign({}, options.settings);
  validateRemoteCustom(options);
  if (options.unknownProtocolTimeout !== undefined) validateUint32(options.unknownProtocolTimeout, "unknownProtocolTimeout");
  else options.unknownProtocolTimeout = 10000;
  options.Http2ServerRequest = options.Http2ServerRequest || Http2ServerRequest;
  options.Http2ServerResponse = options.Http2ServerResponse || Http2ServerResponse;
  return options;
}
function initializeTLSOptions(options, servername) {
  options = initializeOptions(options);
  if (!options.ALPNCallback) {
    options.ALPNProtocols = ["h2"];
    if (options.allowHTTP1 === true) options.ALPNProtocols.push("http/1.1");
  }
  if (servername !== undefined && !options.servername) options.servername = servername;
  return options;
}
// A new connection on an HTTP/2 server: a session (or, with `allowHTTP1`
// and an HTTP/1 client, node:http's handling).
function connectionListener(socket) {
  var options = this._h2options || {};
  if (socket.encrypted && (socket.alpnProtocol === false || socket.alpnProtocol === "http/1.1")) {
    if (options.allowHTTP1 === true) {
      this.emit("_http1Connection", socket);
      return;
    }
    if (!this.emit("unknownProtocol", socket)) {
      var timer = g.setTimeout(function () { if (!socket.destroyed) socket.destroy(); }, options.unknownProtocolTimeout);
      if (timer && timer.unref) timer.unref();
      socket.once("close", function () { g.clearTimeout(timer); });
      socket.end("HTTP/1.0 403 Forbidden\r\nContent-Type: text/plain\r\n\r\n" +
        "Missing ALPN Protocol, expected `h2` to be available.\n" +
        "If this is a HTTP request: The server was not configured with the `allowHTTP1` option or a listener for the `unknownProtocol` event.\n");
    }
    return;
  }
  var session = new ServerHttp2Session(options, socket, this);
  var server = this;
  session.on("stream", function (s, headers, flags, raw) { server.emit("stream", s, headers, flags, raw); });
  session.on("error", function (err) { server.emit("sessionError", err, session); });
  if (this.timeout) {
    session.setTimeout(this.timeout, function () {
      if (session.destroyed || session.closed) return;
      if (!server.emit("timeout", session)) session.destroy();
    });
  }
  this.emit("session", session);
}
function setupCompat(ev) {
  if (ev === "request") {
    this.removeListener("newListener", setupCompat);
    var o = this._h2options;
    this.on("stream", onServerStream.bind(this, o.Http2ServerRequest, o.Http2ServerResponse));
  }
}
function serverSetTimeout(ms, cb) {
  this.timeout = ms;
  if (cb !== undefined) {
    if (typeof cb !== "function") throw argType("callback", "of type function", cb);
    this.on("timeout", cb);
  }
  return this;
}
function updateSettings(settings) {
  assertObject(settings, "settings");
  validateSettings(settings);
  this._h2options.settings = Object.assign({}, this._h2options.settings, settings);
}

function Http2Server(options, listener) {
  if (typeof options === "function") { listener = options; options = {}; }
  options = initializeOptions(options);
  net.Server.call(this, options);
  this._h2options = options;
  this.timeout = 0;
  this.on("connection", connectionListener);
  this.on("newListener", setupCompat);
  if (typeof listener === "function") this.on("request", listener);
}
inherit(Http2Server, net.Server);
Http2Server.prototype.setTimeout = serverSetTimeout;
Http2Server.prototype.updateSettings = updateSettings;

function Http2SecureServer(options, listener) {
  options = initializeTLSOptions(options);
  lib.tls.Server.call(this, options);
  this._h2options = options;
  this.timeout = 0;
  this.on("secureConnection", connectionListener);
  this.on("newListener", setupCompat);
  if (options.allowHTTP1 === true) {
    // (HTTP/1 connections go to node:http's handling, whose requests are
    // this server's `request` events too.)
    lib.http._kataan.httpInit(this, Object.assign({}, options, {
      IncomingMessage: options.Http1IncomingMessage,
      ServerResponse: options.Http1ServerResponse
    }), undefined, "_http1Connection");
  }
  if (typeof listener === "function") this.on("request", listener);
  this.on("tlsClientError", function (err, socket) {
    // (node:tls has destroyed the socket already.)
    if (!this.emit("clientError", err, socket) && socket) socket.destroy();
  });
}
inherit(Http2SecureServer, lib.tls.Server);
Http2SecureServer.prototype.setTimeout = serverSetTimeout;
Http2SecureServer.prototype.updateSettings = updateSettings;
Http2SecureServer.prototype.close = function close() {
  if (this._h2options.allowHTTP1 === true && this._httpConns) {
    if (this._connCheck) { g.clearInterval(this._connCheck); this._connCheck = null; }
    lib.http.Server.prototype.closeIdleConnections.call(this);
  }
  return lib.tls.Server.prototype.close.apply(this, arguments);
};
Http2SecureServer.prototype.closeIdleConnections = function closeIdleConnections() {
  if (this._h2options.allowHTTP1 === true && this._httpConns) lib.http.Server.prototype.closeIdleConnections.call(this);
};

function createServer(options, listener) {
  if (typeof options === "function") { listener = options; options = {}; }
  return new Http2Server(options, listener);
}
function createSecureServer(options, listener) {
  return new Http2SecureServer(options, listener);
}

// ------------------------------------------------------------ connect
function connect(authority, options, listener) {
  if (typeof options === "function") { listener = options; options = undefined; }
  assertObject(options, "options");
  options = Object.assign({}, options);
  validateRemoteCustom(options);
  if (typeof authority === "string") authority = new URL(authority);
  if (authority === null || typeof authority !== "object") throw argType("authority", "of type string or an instance of Object or URL", authority);
  var protocol = authority.protocol || options.protocol || "https:";
  var port = "" + (authority.port !== "" && authority.port !== undefined ? authority.port : authority.protocol === "http:" ? 80 : 443);
  var host = "localhost";
  if (authority.hostname) {
    host = authority.hostname;
    if (host[0] === "[") host = host.slice(1, -1);
  } else if (authority.host) {
    host = authority.host;
  }
  var socket;
  if (typeof options.createConnection === "function") {
    socket = options.createConnection(authority, options);
  } else if (protocol === "http:") {
    socket = net.connect(Object.assign({ port: port, host: host }, options));
  } else if (protocol === "https:") {
    socket = lib.tls.connect(port, host, initializeTLSOptions(options, host));
  } else {
    throw E.UNSUPPORTED_PROTOCOL(protocol);
  }
  var session = new ClientHttp2Session(options, socket);
  session._authority = (options.servername || host) + ":" + port;
  session._protocol = protocol;
  if (typeof listener === "function") session.once("connect", listener);
  return session;
}
// util.promisify(http2.connect) settles on the session's connect or error.
Object.defineProperty(connect, Symbol.for("nodejs.util.promisify.custom"), {
  value: function value(authority, options) {
    return new Promise(function (resolve, reject) {
      var session = connect(authority, options, function () {
        session.removeListener("error", reject);
        resolve(session);
      });
      session.once("error", reject);
    });
  }
});

// The compatibility request / response are classes in Node: their
// prototypes are fixed and their methods do not enumerate.
[Http2ServerRequest, Http2ServerResponse].forEach(function (C) {
  Object.defineProperty(C, "prototype", { writable: false });
  Object.getOwnPropertyNames(C.prototype).forEach(function (k) {
    var d = Object.getOwnPropertyDescriptor(C.prototype, k);
    if (d.enumerable) Object.defineProperty(C.prototype, k, { enumerable: false });
  });
});

function performServerHandshake(socket, options = undefined) {
  options = initializeOptions(options || {});
  return new ServerHttp2Session(options, socket, undefined);
}

return {
  Http2ServerRequest: Http2ServerRequest,
  Http2ServerResponse: Http2ServerResponse,
  connect: connect,
  constants: constants,
  createSecureServer: createSecureServer,
  createServer: createServer,
  getDefaultSettings: getDefaultSettings,
  getPackedSettings: getPackedSettings,
  getUnpackedSettings: getUnpackedSettings,
  performServerHandshake: performServerHandshake,
  sensitiveHeaders: sensitiveHeaders
};
})
