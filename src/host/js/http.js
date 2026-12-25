// node:http (ROADMAP §4.5): an original HTTP/1.1 parser and serializer over
// node:net sockets — Server / IncomingMessage / ServerResponse (keep-alive,
// pipelining, chunked bodies both ways, 100-continue, upgrade) and the
// client side (ClientRequest, Agent with a keep-alive socket pool). The
// https module reuses all of it over TLS sockets. Loaded on first use.
(function (lib, h) {
"use strict";
var g = globalThis;
var EE = lib.events;
var stream = lib.stream;
var net = lib.net;
var Buf = g.Buffer;
var tick = function (f, a, b, c) { g.process.nextTick(f, a, b, c); };
var CRLF = "\r\n";
var MAX_HEADER_SIZE = 16384;

// The diagnostics channels Node's http publishes to. (Nothing can listen
// before node:diagnostics_channel has loaded: until then the registry still
// holds its lazy getter, and nothing is looked up.)
var channels = null;
function channel(name) {
  if (channels === null) {
    var d = Object.getOwnPropertyDescriptor(lib, "diagnostics_channel");
    if (!d || !("value" in d)) return null;
    var dc = d.value;
    channels = {};
    ["http.client.request.created", "http.client.request.start", "http.client.request.error",
      "http.client.response.finish", "http.server.request.start", "http.server.response.created",
      "http.server.response.finish"].forEach(function (n) { channels[n] = dc.channel(n); });
  }
  var ch = channels[name];
  return ch.hasSubscribers ? ch : null;
}
function publish(name, msg) {
  var ch = channel(name);
  if (ch !== null) ch.publish(msg());
}
// A client request's 'error', announced on `http.client.request.error`.
function emitRequestError(req, err) {
  publish("http.client.request.error", function () { return { request: req, error: err }; });
  req.emit("error", err);
}

function codeError(Ctor, msg, code) {
  var e = new Ctor(msg);
  e.code = code;
  return e;
}
function inherit(Child, Parent) {
  Object.setPrototypeOf(Child.prototype, Parent.prototype);
  Object.setPrototypeOf(Child, Parent);
}

var STATUS_CODES = {
  100: "Continue", 101: "Switching Protocols", 102: "Processing", 103: "Early Hints",
  200: "OK", 201: "Created", 202: "Accepted", 203: "Non-Authoritative Information",
  204: "No Content", 205: "Reset Content", 206: "Partial Content", 207: "Multi-Status",
  208: "Already Reported", 226: "IM Used",
  300: "Multiple Choices", 301: "Moved Permanently", 302: "Found", 303: "See Other",
  304: "Not Modified", 305: "Use Proxy", 307: "Temporary Redirect", 308: "Permanent Redirect",
  400: "Bad Request", 401: "Unauthorized", 402: "Payment Required", 403: "Forbidden",
  404: "Not Found", 405: "Method Not Allowed", 406: "Not Acceptable",
  407: "Proxy Authentication Required", 408: "Request Timeout", 409: "Conflict", 410: "Gone",
  411: "Length Required", 412: "Precondition Failed", 413: "Payload Too Large",
  414: "URI Too Long", 415: "Unsupported Media Type", 416: "Range Not Satisfiable",
  417: "Expectation Failed", 418: "I'm a Teapot", 421: "Misdirected Request",
  422: "Unprocessable Entity", 423: "Locked", 424: "Failed Dependency", 425: "Too Early",
  426: "Upgrade Required", 428: "Precondition Required", 429: "Too Many Requests",
  431: "Request Header Fields Too Large", 451: "Unavailable For Legal Reasons",
  500: "Internal Server Error", 501: "Not Implemented", 502: "Bad Gateway",
  503: "Service Unavailable", 504: "Gateway Timeout", 505: "HTTP Version Not Supported",
  506: "Variant Also Negotiates", 507: "Insufficient Storage", 508: "Loop Detected",
  509: "Bandwidth Limit Exceeded", 510: "Not Extended", 511: "Network Authentication Required"
};
var METHODS = ["ACL", "BIND", "CHECKOUT", "CONNECT", "COPY", "DELETE", "GET", "HEAD", "LINK",
  "LOCK", "M-SEARCH", "MERGE", "MKACTIVITY", "MKCALENDAR", "MKCOL", "MOVE", "NOTIFY", "OPTIONS",
  "PATCH", "POST", "PROPFIND", "PROPPATCH", "PURGE", "PUT", "QUERY", "REBIND", "REPORT", "SEARCH",
  "SOURCE", "SUBSCRIBE", "TRACE", "UNBIND", "UNLINK", "UNLOCK", "UNSUBSCRIBE"];

// ------------------------------------------------------------ validation
var TOKEN = /^[\^_`a-zA-Z\-0-9!#$%&'*+.|~]+$/;
var BAD_VALUE = /[^\t\x20-\x7e\x80-\xff]/;
function validateHeaderName(name, label) {
  if (typeof name !== "string" || !name || !TOKEN.test(name)) {
    throw codeError(TypeError, (label || "Header name") + " must be a valid HTTP token [\"" + String(name) + "\"]", "ERR_INVALID_HTTP_TOKEN");
  }
}
// The exported validators' shape, as Node's: a rest-parameter wrapper
// carrying the bare function as `withoutStackTrace`.
function hideFrames(fn) {
  var wrappedFn = function (...args) { return Reflect.apply(fn, this, args); };
  wrappedFn.withoutStackTrace = fn;
  return wrappedFn;
}
function validateHeaderValue(name, value) {
  if (value === undefined) {
    throw codeError(TypeError, 'Invalid value "' + value + '" for header "' + name + '"', "ERR_HTTP_INVALID_HEADER_VALUE");
  }
  var vals = Array.isArray(value) ? value : [value];
  for (var i = 0; i < vals.length; i++) {
    if (BAD_VALUE.test(String(vals[i]))) {
      throw codeError(TypeError, 'Invalid character in header content ["' + name + '"]', "ERR_INVALID_CHAR");
    }
  }
}

// ------------------------------------------------------------ the parser
// Incremental HTTP/1.x message parser. `kind` is "request" or "response";
// the callbacks are set by the owner: onHead(info) (returning "skip" for a
// response without a body, "upgrade" to stop parsing), onBody(chunk),
// onDone(rawTrailers), onError(err), and onBegin() at a message's first byte.
function Parser(kind) {
  this.kind = kind;
  this.buf = null;
  this.state = "head";
  this.left = 0;
  this.trailers = [];
  this.onHead = this.onBody = this.onDone = this.onError = this.onBegin = null;
  this.failed = false;
  this.begun = false;
}
function parseError(code, msg) {
  var e = new Error("Parse Error: " + msg);
  e.code = code;
  e.reason = msg;
  return e;
}
Parser.prototype.fail = function (code, msg) {
  this.failed = true;
  this.state = "dead";
  if (this.onError) this.onError(parseError(code, msg));
};
// Scans a CRLF-terminated block of lines in `b` (a message head when
// `head`, else a trailer section) up to and including its blank line, as
// llhttp does in its strict default: every line ends in CRLF (a bare LF or a
// lone CR is a parse error). Returns the end index, -1 when more input is
// needed, or -2 after failing the parser.
Parser.prototype.scanBlock = function (b, head) {
  var start = 0, line = 0;
  for (var i = 0; i < b.length; i++) {
    var c = b[i];
    if (c === 13) {
      if (i + 1 >= b.length) return -1;
      if (b[i + 1] !== 10) { this.fail("HPE_LF_EXPECTED", "Missing expected LF after header value"); return -2; }
      if (i === start && (line > 0 || !head)) return i + 2;
      i++;
      start = i + 1;
      line++;
    } else if (c === 10) {
      if (i === start && (line > 0 || !head)) this.fail("HPE_INVALID_HEADER_TOKEN", "Invalid header field char");
      else if (head && line === 0) {
        if (this.kind === "request") this.fail("HPE_INVALID_VERSION", "Expected CRLF after version");
        else this.fail("HPE_CR_EXPECTED", "Missing expected CR after response line");
      } else this.fail("HPE_CR_EXPECTED", "Missing expected CR after header value");
      return -2;
    }
  }
  return -1;
};
// Parses header (or trailer) lines into `raw` (name, value pairs); false
// after failing the parser. No obs-fold, a token for a name, and no control
// characters but HTAB in a value (llhttp's strict rules).
Parser.prototype.headerLines = function (lines, raw) {
  for (var i = 0; i < lines.length; i++) {
    var line = lines[i];
    if (line[0] === " " || line[0] === "\t") {
      this.fail("HPE_INVALID_HEADER_TOKEN", raw.length ? "Unexpected whitespace after header value" : "Invalid header field char");
      return false;
    }
    var c = line.indexOf(":");
    if (c <= 0 || !TOKEN.test(line.slice(0, c))) { this.fail("HPE_INVALID_HEADER_TOKEN", "Invalid header token"); return false; }
    var v = line.slice(c + 1).replace(/^[ \t]+|[ \t]+$/g, "");
    if (BAD_VALUE.test(v)) { this.fail("HPE_INVALID_HEADER_TOKEN", "Invalid header value char"); return false; }
    raw.push(line.slice(0, c), v);
  }
  return true;
};
function lineEnd(b, from) {
  for (var i = from; i < b.length; i++) if (b[i] === 10) return i;
  return -1;
}
Parser.prototype.execute = function (chunk) {
  if (this.state === "dead" || this.state === "upgraded") return;
  this.buf = this.buf && this.buf.length ? Buf.concat([this.buf, chunk]) : chunk;
  while (this.buf && this.buf.length && this.state !== "dead" && this.state !== "upgraded") {
    if (!this.step()) break;
  }
};
// One parsing step; false when more input is needed.
Parser.prototype.step = function () {
  var b = this.buf, i;
  switch (this.state) {
    case "head": {
      // (Blank lines between messages are skipped.)
      while (b.length && (b[0] === 13 || b[0] === 10)) b = b.subarray(1);
      this.buf = b;
      if (!b.length) return false;
      if (!this.begun) {
        this.begun = true;
        if (this.onBegin) this.onBegin();
      }
      var end = this.scanBlock(b, true);
      if (end === -2) return false;
      if (end < 0) {
        if (b.length > MAX_HEADER_SIZE) this.fail("HPE_HEADER_OVERFLOW", "Header overflow");
        return false;
      }
      if (end > MAX_HEADER_SIZE + 4) { this.fail("HPE_HEADER_OVERFLOW", "Header overflow"); return false; }
      var text = b.subarray(0, end).toString("latin1");
      this.buf = b.subarray(end);
      this.head(text);
      return true;
    }
    case "length": {
      var n = Math.min(this.left, b.length);
      var part = b.subarray(0, n);
      this.buf = b.subarray(n);
      this.left -= n;
      if (n) this.onBody(part);
      if (this.left === 0) this.done();
      return true;
    }
    case "eof":
      this.buf = null;
      this.onBody(b);
      return false;
    case "chunk-size": {
      i = lineEnd(b, 0);
      if (i < 0) {
        if (b.length > 1024) this.fail("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
        return false;
      }
      if (i === 0 || b[i - 1] !== 13) { this.fail("HPE_CR_EXPECTED", "Missing expected CR after chunk size"); return false; }
      var line = b.subarray(0, i - 1).toString("latin1");
      if (/[\x00-\x08\x0a-\x1f\x7f]/.test(line)) { this.fail("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size"); return false; }
      var semi = line.indexOf(";");
      var hex = (semi >= 0 ? line.slice(0, semi) : line).replace(/[ \t]+$/, "");
      if (!/^[0-9a-fA-F]+$/.test(hex)) { this.fail("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size"); return false; }
      // (A size past 64 bits overflows in llhttp; here past 2^53 too.)
      var digits = hex.replace(/^0+/, "");
      this.left = digits ? parseInt(digits, 16) : 0;
      if (digits.length > 16 || this.left > Number.MAX_SAFE_INTEGER) { this.fail("HPE_INVALID_CHUNK_SIZE", "Chunk size overflow"); return false; }
      this.buf = b.subarray(i + 1);
      this.state = this.left === 0 ? "trailers" : "chunk-data";
      return true;
    }
    case "chunk-data": {
      var m = Math.min(this.left, b.length);
      var data = b.subarray(0, m);
      this.buf = b.subarray(m);
      this.left -= m;
      if (m) this.onBody(data);
      if (this.left === 0) this.state = "chunk-end";
      return true;
    }
    case "chunk-end": {
      // (Exactly CRLF: never more than one byte is held waiting for it.)
      if (b[0] === 10) { this.fail("HPE_CR_EXPECTED", "Missing expected CR after chunk data"); return false; }
      if (b[0] !== 13) { this.fail("HPE_STRICT", "Expected LF after chunk data"); return false; }
      if (b.length < 2) return false;
      if (b[1] !== 10) { this.fail("HPE_STRICT", "Expected LF after chunk data"); return false; }
      this.buf = b.subarray(2);
      this.state = "chunk-size";
      return true;
    }
    case "trailers": {
      // (The trailer section as a whole, held to the head's size limit.)
      i = this.scanBlock(b, false);
      if (i === -2) return false;
      if (i < 0 || i > MAX_HEADER_SIZE + 4) {
        if (i >= 0 || b.length > MAX_HEADER_SIZE) this.fail("HPE_HEADER_OVERFLOW", "Header overflow");
        return false;
      }
      var tl = b.subarray(0, i).toString("latin1").split("\r\n");
      tl.length -= 2;
      this.buf = b.subarray(i);
      if (!this.headerLines(tl, this.trailers)) return false;
      this.done();
      return true;
    }
  }
  return false;
};
Parser.prototype.head = function (text) {
  var lines = text.split("\r\n");
  lines.length -= 2;
  var first = lines.shift() || "";
  var info = { rawHeaders: [], major: 1, minor: 1 };
  var m;
  if (this.kind === "request") {
    m = /^([A-Z][A-Z\-]*) (\S+) HTTP\/(\d)\.(\d)$/.exec(first);
    if (!m) {
      if (!/^[A-Z\-]+ /.test(first)) this.fail("HPE_INVALID_METHOD", "Invalid method encountered");
      else this.fail("HPE_INVALID_CONSTANT", "Expected HTTP/");
      return;
    }
    info.method = m[1];
    info.url = m[2];
    info.major = +m[3];
    info.minor = +m[4];
  } else {
    m = /^HTTP\/(\d)\.(\d) (\d{3})(?: (.*))?$/.exec(first);
    if (!m) { this.fail("HPE_INVALID_CONSTANT", "Expected HTTP/"); return; }
    info.major = +m[1];
    info.minor = +m[2];
    info.statusCode = +m[3];
    info.statusMessage = m[4] || "";
  }
  var raw = info.rawHeaders;
  if (!this.headerLines(lines, raw)) return;
  // Framing.
  var te = null, cl = null, conn = "", upgrade = false;
  for (var j = 0; j < raw.length; j += 2) {
    var k = raw[j].toLowerCase(), v = raw[j + 1];
    if (k === "transfer-encoding") te = te === null ? v : te + ", " + v;
    else if (k === "content-length") {
      if (!/^\d+$/.test(v) || (cl !== null && cl !== +v)) { this.fail("HPE_UNEXPECTED_CONTENT_LENGTH", "Unexpected content-length header"); return; }
      cl = +v;
    } else if (k === "connection") conn += "," + v.toLowerCase();
    else if (k === "upgrade") upgrade = true;
  }
  if (te !== null && cl !== null) {
    this.fail("HPE_INVALID_TRANSFER_ENCODING", "Transfer-Encoding can't be present with Content-Length");
    return;
  }
  var chunked = te !== null && /(^|,)\s*chunked\s*$/i.test(te);
  var tokens = conn.split(",").map(function (s) { return s.trim(); });
  info.upgrade = upgrade && tokens.indexOf("upgrade") >= 0;
  if (info.major === 1 && info.minor >= 1) info.keepAlive = tokens.indexOf("close") < 0;
  else info.keepAlive = tokens.indexOf("keep-alive") >= 0;
  if (this.kind === "request" && info.method === "CONNECT") info.upgrade = true;
  var verdict = this.onHead(info);
  if (this.state === "dead") return;
  if (verdict === "upgrade") {
    this.state = "upgraded";
    if (this.onUpgrade) this.onUpgrade();
    return;
  }
  if (this.kind === "response" && info.statusCode >= 100 && info.statusCode < 200 && info.statusCode !== 101) {
    this.state = "head";
    this.begun = false;
    return;
  }
  this.trailers = [];
  if (verdict === "skip" || (this.kind === "response" && (info.statusCode === 204 || info.statusCode === 304))) {
    this.done();
  } else if (chunked) {
    this.state = "chunk-size";
  } else if (te !== null && this.kind === "request") {
    this.fail("HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`");
  } else if (cl !== null) {
    this.left = cl;
    this.state = "length";
    if (cl === 0) this.done();
  } else if (this.kind === "request") {
    this.done();
  } else {
    this.state = "eof";
  }
};
Parser.prototype.done = function () {
  this.state = "head";
  this.begun = false;
  var t = this.trailers;
  this.trailers = [];
  this.onDone(t);
};
// The connection ended: finishes a body delimited by the end, else fails a
// message cut short. Returns whether a message was cut short.
Parser.prototype.finish = function () {
  if (this.state === "eof") { this.state = "head"; this.onDone([]); return false; }
  if (this.state === "head" && !(this.buf && this.buf.length)) return false;
  if (this.state === "dead" || this.state === "upgraded") return false;
  return true;
};
// Bytes after an upgrade's head.
Parser.prototype.rest = function () {
  var b = this.buf || Buf.alloc(0);
  this.buf = null;
  return b;
};

// ------------------------------------------------------------ IncomingMessage
var JOIN_DISCARD = ["content-type", "content-length", "user-agent", "referer", "host",
  "authorization", "proxy-authorization", "if-modified-since", "if-unmodified-since", "from",
  "location", "max-forwards", "retry-after", "etag", "last-modified", "server", "age", "expires"];
function headersFrom(raw) {
  var out = {};
  for (var i = 0; i < raw.length; i += 2) {
    var k = raw[i].toLowerCase(), v = raw[i + 1];
    if (!Object.prototype.hasOwnProperty.call(out, k)) {
      out[k] = k === "set-cookie" ? [v] : v;
    } else if (k === "set-cookie") out[k].push(v);
    else if (JOIN_DISCARD.indexOf(k) >= 0) continue;
    else if (k === "cookie") out[k] += "; " + v;
    else out[k] += ", " + v;
  }
  return out;
}
function distinctFrom(raw) {
  var out = {};
  for (var i = 0; i < raw.length; i += 2) {
    var k = raw[i].toLowerCase();
    if (!Object.prototype.hasOwnProperty.call(out, k)) out[k] = [];
    out[k].push(raw[i + 1]);
  }
  return out;
}

function IncomingMessage(socket) {
  if (!(this instanceof IncomingMessage)) return new IncomingMessage(socket);
  stream.Readable.call(this);
  this.socket = socket;
  this.httpVersionMajor = null;
  this.httpVersionMinor = null;
  this.httpVersion = null;
  this.complete = false;
  this.rawHeaders = [];
  this.rawTrailers = [];
  this.joinDuplicateHeaders = false;
  this.aborted = false;
  this.upgrade = null;
  this.url = "";
  this.method = null;
  this.statusCode = null;
  this.statusMessage = null;
  this._headers = null;
  this._trailers = null;
  this._paused = false;
  this._dumped = false;
}
inherit(IncomingMessage, stream.Readable);
Object.defineProperty(IncomingMessage.prototype, "connection", {
  get: function () { return this.socket; }, set: function (v) { this.socket = v; }, configurable: true
});
Object.defineProperty(IncomingMessage.prototype, "headers", {
  get: function () { if (!this._headers) this._headers = headersFrom(this.rawHeaders); return this._headers; },
  set: function (v) { this._headers = v; }, configurable: true
});
Object.defineProperty(IncomingMessage.prototype, "headersDistinct", {
  get: function () { return this._headersDistinct || distinctFrom(this.rawHeaders); },
  set: function (v) { this._headersDistinct = v; }, configurable: true
});
Object.defineProperty(IncomingMessage.prototype, "trailers", {
  get: function () { if (!this._trailers) this._trailers = headersFrom(this.rawTrailers); return this._trailers; },
  set: function (v) { this._trailers = v; }, configurable: true
});
Object.defineProperty(IncomingMessage.prototype, "trailersDistinct", {
  get: function () { return this._trailersDistinct || distinctFrom(this.rawTrailers); },
  set: function (v) { this._trailersDistinct = v; }, configurable: true
});
IncomingMessage.prototype._setInfo = function (info) {
  this.httpVersionMajor = info.major;
  this.httpVersionMinor = info.minor;
  this.httpVersion = info.major + "." + info.minor;
  this.rawHeaders = info.rawHeaders;
  if (info.method !== undefined) { this.method = info.method; this.url = info.url; }
  if (info.statusCode !== undefined) { this.statusCode = info.statusCode; this.statusMessage = info.statusMessage; }
};
// Body bytes from the parser: a full buffer pauses the socket.
IncomingMessage.prototype._addBody = function (chunk) {
  if (this._dumped || this.destroyed) return;
  if (!this.push(chunk) && this.socket && !this._paused) {
    this._paused = true;
    this.socket.pause();
  }
};
IncomingMessage.prototype._read = function _read(n) {
  if (this._paused && this.socket) {
    this._paused = false;
    this.socket.resume();
  }
};
IncomingMessage.prototype._dump = function () {
  if (this._dumped) return;
  this._dumped = true;
  this.removeAllListeners("data");
  this.resume();
  if (this._paused && this.socket) { this._paused = false; this.socket.resume(); }
};
IncomingMessage.prototype.setTimeout = function setTimeout(ms, cb) {
  if (this.socket) this.socket.setTimeout(ms, cb);
  return this;
};
IncomingMessage.prototype._destroy = function _destroy(err, cb) {
  if (!this.readableEnded || !this.complete) this.aborted = true;
  if (this.socket && !this.complete && !this.socket.destroyed) this.socket.destroy(err);
  // (An aborted message errors only when someone listens for it.)
  cb(this.listenerCount("error") > 0 ? err : null);
};

// ------------------------------------------------------------ OutgoingMessage
function OutgoingMessage(options) {
  stream.call(this);
  this._out = Object.create(null);
  this._header = null;
  this._headerFlushed = false;
  this._hasBody = true;
  this._contentLength = null;
  this._last = false;
  this.chunkedEncoding = false;
  this.useChunkedEncodingByDefault = true;
  this.sendDate = false;
  this.shouldKeepAlive = true;
  this.finished = false;
  this._writableFinished = false;
  this.socket = null;
  this._pending = [];
  this._pendingBytes = 0;
  this._hwm = options && options.highWaterMark !== undefined ? options.highWaterMark : stream.getDefaultHighWaterMark(false);
  this._trailer = "";
  this._needDrain = false;
  this.strictContentLength = false;
  this.destroyed = false;
}
inherit(OutgoingMessage, stream);
Object.defineProperty(OutgoingMessage.prototype, "connection", {
  get: function () { return this.socket; }, set: function (v) { this.socket = v; }, configurable: true
});
Object.defineProperty(OutgoingMessage.prototype, "socket", {
  get: function () { return this._socket; }, set: function (v) { this._socket = v; }, configurable: true
});
Object.defineProperty(OutgoingMessage.prototype, "headersSent", { get: function () { return !!this._header; }, configurable: true, enumerable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableFinished", { get: function () { return !!this._writableFinished; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "closed", { get: function () { return !!this._closed; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "errored", { get: function () { return this._errored || null; }, configurable: true });
// An OutgoingMessage is written to, never read: piping one is an error.
OutgoingMessage.prototype.pipe = function pipe() {
  this.emit("error", codeError(Error, "Cannot pipe, not readable", "ERR_STREAM_CANNOT_PIPE"));
};
OutgoingMessage.prototype._flush = function _flush() {
  if (this.socket && this.socket.writable) this._flushPending();
};
OutgoingMessage.prototype[Symbol.for("nodejs.rejection")] = function (err, event) { this.destroy(err); };
Object.defineProperty(OutgoingMessage.prototype, "writableEnded", { get: function () { return this.finished; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writable", { get: function () { return !this.finished && !this.destroyed; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableLength", { get: function () { return this._pendingBytes + (this.socket ? this.socket.writableLength : 0); }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableHighWaterMark", { get: function () { return this.socket ? this.socket.writableHighWaterMark : this._hwm; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableNeedDrain", { get: function () { return this._needDrain; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableObjectMode", { get: function () { return false; }, configurable: true });
Object.defineProperty(OutgoingMessage.prototype, "writableCorked", { get: function () { return this.socket ? this.socket.writableCorked : 0; }, configurable: true });

OutgoingMessage.prototype.setHeader = function setHeader(name, value) {
  if (this._header) throw codeError(Error, "Cannot set headers after they are sent to the client", "ERR_HTTP_HEADERS_SENT");
  validateHeaderName(name);
  validateHeaderValue(name, value);
  this._out[name.toLowerCase()] = [name, value];
  return this;
};
OutgoingMessage.prototype.setHeaders = function setHeaders(headers) {
  var self = this;
  if (headers && typeof headers.forEach === "function") headers.forEach(function (v, k) { self.setHeader(k, v); });
  return this;
};
OutgoingMessage.prototype.appendHeader = function appendHeader(name, value) {
  if (this._header) throw codeError(Error, "Cannot append headers after they are sent to the client", "ERR_HTTP_HEADERS_SENT");
  validateHeaderName(name);
  validateHeaderValue(name, value);
  var k = name.toLowerCase(), cur = this._out[k];
  if (!cur) this._out[k] = [name, value];
  else cur[1] = [].concat(cur[1], value);
  return this;
};
OutgoingMessage.prototype.getHeader = function getHeader(name) {
  if (typeof name !== "string") throw codeError(TypeError, 'The "name" argument must be of type string. Received ' + typeof name, "ERR_INVALID_ARG_TYPE");
  var e = this._out[name.toLowerCase()];
  return e ? e[1] : undefined;
};
OutgoingMessage.prototype.getHeaders = function getHeaders() {
  var out = Object.create(null);
  for (var k in this._out) out[k] = this._out[k][1];
  return out;
};
OutgoingMessage.prototype.getHeaderNames = function getHeaderNames() { return Object.keys(this._out); };
OutgoingMessage.prototype.getRawHeaderNames = function getRawHeaderNames() {
  var self = this;
  return Object.keys(this._out).map(function (k) { return self._out[k][0]; });
};
OutgoingMessage.prototype.hasHeader = function hasHeader(name) { return !!this._out[String(name).toLowerCase()]; };
OutgoingMessage.prototype.removeHeader = function removeHeader(name) {
  if (this._header) throw codeError(Error, "Cannot remove headers after they are sent to the client", "ERR_HTTP_HEADERS_SENT");
  delete this._out[String(name).toLowerCase()];
};
OutgoingMessage.prototype.addTrailers = function addTrailers(headers) {
  var keys = Array.isArray(headers) ? null : Object.keys(headers);
  var pairs = keys ? keys.map(function (k) { return [k, headers[k]]; }) : headers;
  for (var i = 0; i < pairs.length; i++) {
    validateHeaderName(pairs[i][0], "Trailer name");
    validateHeaderValue(pairs[i][0], pairs[i][1]);
    this._trailer += pairs[i][0] + ": " + pairs[i][1] + CRLF;
  }
};

// Renders `firstLine` and the headers (the user's, in insertion order, then
// the ones framing the message).
OutgoingMessage.prototype._storeHeader = function (firstLine, extra) {
  var text = firstLine;
  var seen = { connection: false, contentLength: false, te: false, date: false, keepAlive: false, expect: false, trailer: false };
  var self = this;
  var add = function (name, value) {
    var k = name.toLowerCase();
    var vals = Array.isArray(value) ? value : [value];
    for (var i = 0; i < vals.length; i++) text += name + ": " + vals[i] + CRLF;
    if (k === "connection") {
      seen.connection = true;
      if (/(^|,)\s*close\s*(,|$)/i.test(String(value))) self._last = true;
      else self.shouldKeepAlive = true;
    } else if (k === "content-length") seen.contentLength = true;
    else if (k === "transfer-encoding") {
      seen.te = true;
      if (/(^|,)\s*chunked\s*$/i.test(String(value))) self.chunkedEncoding = true;
    } else if (k === "date") seen.date = true;
    else if (k === "keep-alive") seen.keepAlive = true;
    else if (k === "trailer") seen.trailer = true;
  };
  for (var k in this._out) add(this._out[k][0], this._out[k][1]);
  if (extra) for (var i = 0; i < extra.length; i += 2) add(extra[i], extra[i + 1]);
  if (this.sendDate && !seen.date) text += "Date: " + new Date().toUTCString() + CRLF;
  if (!seen.connection) {
    var keep = this.shouldKeepAlive && !this._last;
    if (keep) {
      text += "Connection: keep-alive" + CRLF;
      if (this._keepAliveTimeout && !seen.keepAlive) {
        text += "Keep-Alive: timeout=" + Math.floor(this._keepAliveTimeout / 1000) + (this._maxRequestsPerSocket > 0 ? ", max=" + this._maxRequestsPerSocket : "") + CRLF;
      }
    } else {
      this._last = true;
      text += "Connection: close" + CRLF;
    }
  }
  if (!seen.contentLength && !seen.te) {
    if (!this._hasBody) {
      // (No body: no framing.)
    } else if (!this.useChunkedEncodingByDefault) {
      this._last = this._isResponse ? true : this._last;
    } else if (!seen.trailer && typeof this._contentLength === "number") {
      text += "Content-Length: " + this._contentLength + CRLF;
    } else {
      text += "Transfer-Encoding: chunked" + CRLF;
      this.chunkedEncoding = true;
    }
  }
  this._header = text + CRLF;
  this._headerFlushed = false;
};

function byteLen(chunk, enc) {
  return typeof chunk === "string" ? Buf.byteLength(chunk, enc) : chunk.length;
}
function checkChunk(chunk) {
  if (typeof chunk !== "string" && !(chunk instanceof Uint8Array)) {
    throw codeError(TypeError, 'The "chunk" argument must be of type string or an instance of Buffer or Uint8Array. Received ' + (chunk === null ? "null" : typeof chunk), "ERR_INVALID_ARG_TYPE");
  }
}
// Writes `data` (after the head, once) to the socket, or keeps it until
// there is one.
OutgoingMessage.prototype._send = function (data, enc, cb) {
  if (!this._headerFlushed && this._header) {
    this._headerFlushed = true;
    if (typeof data === "string" && (!enc || enc === "utf8" || enc === "utf-8" || enc === "latin1" || enc === "ascii")) {
      data = this._header + data;
      enc = enc || "utf8";
      if (enc === "latin1" || enc === "ascii") data = Buf.from(data, "latin1");
    } else {
      data = Buf.concat([Buf.from(this._header, "latin1"), typeof data === "string" ? Buf.from(data, enc) : data]);
      enc = undefined;
    }
  }
  return this._writeRaw(data, enc, cb);
};
OutgoingMessage.prototype._writeRaw = function (data, enc, cb) {
  if (typeof enc === "function") { cb = enc; enc = undefined; }
  var s = this.socket;
  if (s && this._attached && !s.destroyed) {
    var ok = s.write(data, enc, cb);
    if (!ok) this._needDrain = true;
    return ok;
  }
  if (s && s.destroyed) {
    if (typeof cb === "function") tick(cb, codeError(Error, "Cannot call write after a stream was destroyed", "ERR_STREAM_DESTROYED"));
    return false;
  }
  this._pending.push([data, enc, cb]);
  this._pendingBytes += byteLen(data, enc);
  return this._pendingBytes < this._hwm;
};
OutgoingMessage.prototype._flushPending = function () {
  var p = this._pending, s = this.socket;
  this._pending = [];
  this._pendingBytes = 0;
  var ok = true;
  for (var i = 0; i < p.length; i++) ok = s.write(p[i][0], p[i][1], p[i][2]);
  if (!ok) this._needDrain = true;
  else if (p.length && this._needDrain) { this._needDrain = false; this.emit("drain"); }
};
OutgoingMessage.prototype._onSocketDrain = function () {
  if (this._needDrain) {
    this._needDrain = false;
    this.emit("drain");
  }
};
OutgoingMessage.prototype.write = function write(chunk, encoding, cb) {
  if (typeof encoding === "function") { cb = encoding; encoding = undefined; }
  if (this.finished) {
    var err = codeError(Error, "write after end", "ERR_STREAM_WRITE_AFTER_END");
    var self = this;
    tick(function () { if (typeof cb === "function") cb(err); self.emit("error", err); });
    return true;
  }
  if (chunk === null) throw codeError(TypeError, "May not write null values to stream", "ERR_STREAM_NULL_VALUES");
  checkChunk(chunk);
  if (!this._header) {
    if (this._isResponse && this._hasBody === false) {
      // (A HEAD response: framing still follows the body that would be.)
    }
    this._implicitHeader();
  }
  if (!this._hasBody) {
    if (typeof cb === "function") tick(cb);
    return true;
  }
  var len = byteLen(chunk, encoding);
  if (len === 0) {
    if (typeof cb === "function") tick(cb);
    return !this._needDrain;
  }
  if (this.chunkedEncoding) {
    this._send(len.toString(16) + CRLF, "latin1");
    this._send(chunk, encoding);
    return this._send(CRLF, "latin1", cb);
  }
  return this._send(chunk, encoding, cb);
};
OutgoingMessage.prototype.end = function end(chunk, encoding, cb) {
  if (typeof chunk === "function") { cb = chunk; chunk = null; encoding = null; }
  else if (typeof encoding === "function") { cb = encoding; encoding = null; }
  if (this.finished) {
    if (typeof cb === "function") {
      if (this.writableFinished) tick(cb, codeError(Error, "Cannot call end after a stream was finished", "ERR_STREAM_ALREADY_FINISHED"));
      else this.once("finish", cb);
    }
    return this;
  }
  if (chunk !== null && chunk !== undefined) checkChunk(chunk);
  if (!this._header) {
    this._contentLength = chunk ? byteLen(chunk, encoding) : 0;
    this._implicitHeader();
  }
  if (chunk) this.write(chunk, encoding);
  if (typeof cb === "function") this.once("finish", cb);
  this.finished = true;
  var self = this;
  var onFinish = function () {
    if (self._writableFinished) return;
    self._writableFinished = true;
    self.emit("finish");
  };
  if (this.chunkedEncoding && this._hasBody) this._send("0" + CRLF + this._trailer + CRLF, "latin1", onFinish);
  else this._send("", "latin1", onFinish);
  if (this._onEnd) this._onEnd();
  // (A request starts once it is ended on its socket: one still waiting for
  // its socket starts when it gets it.)
  if (this instanceof ClientRequest && this._attached) publishStart(this);
  return this;
};
OutgoingMessage.prototype.flushHeaders = function flushHeaders() {
  if (!this._header) this._implicitHeader();
  this._send("", "latin1");
};
OutgoingMessage.prototype.cork = function () { if (this.socket) this.socket.cork(); };
OutgoingMessage.prototype.uncork = function () { if (this.socket) this.socket.uncork(); };
OutgoingMessage.prototype.destroy = function destroy(err) {
  if (err && !this._errored) this._errored = err;
  if (this.destroyed) return this;
  this.destroyed = true;
  if (this.socket) this.socket.destroy(err);
  else {
    var self = this;
    this.once("socket", function (s) { s.destroy(err); });
    if (err) tick(function () { self.emit("error", err); });
  }
  return this;
};
OutgoingMessage.prototype.setTimeout = function setTimeout(ms, cb) {
  if (typeof cb === "function") this.on("timeout", cb);
  var self = this;
  var apply = function (s) {
    s.setTimeout(ms, function () { self.emit("timeout"); });
  };
  if (this.socket) apply(this.socket);
  else this.once("socket", apply);
  return this;
};

// ------------------------------------------------------------ ServerResponse
function ServerResponse(req, options) {
  if (!(this instanceof ServerResponse)) return new ServerResponse(req, options);
  OutgoingMessage.call(this, options);
  this.req = req;
  this._isResponse = true;
  this.statusCode = 200;
  this.statusMessage = undefined;
  this.sendDate = true;
  if (req.method === "HEAD") this._hasBody = false;
  if (req.httpVersionMajor < 1 || (req.httpVersionMajor === 1 && req.httpVersionMinor === 0)) {
    this.useChunkedEncodingByDefault = false;
    this.shouldKeepAlive = !!req._keepAlive;
  } else {
    this.shouldKeepAlive = req._keepAlive !== false;
  }
}
inherit(ServerResponse, OutgoingMessage);
ServerResponse.prototype.statusCode = 200;
ServerResponse.prototype.statusMessage = undefined;
ServerResponse.prototype.writeHead = function writeHead(statusCode, reason, headers) {
  if (this._header) throw codeError(Error, "Cannot write headers after they are sent to the client", "ERR_HTTP_HEADERS_SENT");
  if (typeof reason !== "string") { headers = reason; reason = undefined; }
  statusCode |= 0;
  if (statusCode < 100 || statusCode > 999) {
    throw codeError(RangeError, "Invalid status code: " + arguments[0], "ERR_HTTP_INVALID_STATUS_CODE");
  }
  this.statusCode = statusCode;
  if (reason !== undefined) this.statusMessage = reason;
  else if (!this.statusMessage) this.statusMessage = STATUS_CODES[statusCode] || "unknown";
  if (BAD_VALUE.test(String(this.statusMessage))) {
    throw codeError(TypeError, "Invalid character in statusMessage", "ERR_INVALID_CHAR");
  }
  var extra = null;
  if (headers) {
    if (Array.isArray(headers)) {
      extra = [];
      if (headers.length && Array.isArray(headers[0])) {
        for (var i = 0; i < headers.length; i++) extra.push(headers[i][0], headers[i][1]);
      } else extra = headers.slice();
      for (var j = 0; j < extra.length; j += 2) { validateHeaderName(extra[j]); validateHeaderValue(extra[j], extra[j + 1]); }
    } else {
      for (var k in headers) if (Object.prototype.hasOwnProperty.call(headers, k) && headers[k] !== undefined) this.setHeader(k, headers[k]);
    }
  }
  if (statusCode === 204 || statusCode === 304 || (statusCode >= 100 && statusCode < 200)) this._hasBody = false;
  if (this._server && this._server._closing) this.shouldKeepAlive = false;
  this._keepAliveTimeout = this._server ? this._server.keepAliveTimeout : 0;
  this._storeHeader("HTTP/1.1 " + statusCode + " " + this.statusMessage + CRLF, extra);
  return this;
};
ServerResponse.prototype._implicitHeader = function () { this.writeHead(this.statusCode); };
ServerResponse.prototype.writeContinue = function writeContinue(cb) {
  this._writeRaw("HTTP/1.1 100 Continue" + CRLF + CRLF, "latin1", cb);
};
ServerResponse.prototype.writeProcessing = function writeProcessing(cb) {
  this._writeRaw("HTTP/1.1 102 Processing" + CRLF + CRLF, "latin1", cb);
};
// An early hint's `link`: a string, or an array of them, each of the
// `<uri>; param=value` form (Node's validateLinkHeaderValue).
var LINK_VALUE = /^(?:<[^>]*>)(?:\s*;\s*[^;"\s]+(?:=(")?[^;"\s]*\1)?)*$/;
function linkHeaderValue(v) {
  var list = typeof v === "string" ? [v] : Array.isArray(v) ? v : null;
  for (var i = 0; list && i < list.length; i++) if (typeof list[i] !== "string" || !LINK_VALUE.test(list[i])) list = null;
  if (list === null) {
    var shown;
    try { shown = lib.util.inspect(v); } catch (e) { shown = String(v); }
    throw codeError(TypeError, "The argument 'hints' must be an array or string of format \"</styles.css>; rel=preload; as=style\". Received " + shown, "ERR_INVALID_ARG_VALUE");
  }
  return list.join(", ");
}
ServerResponse.prototype.writeEarlyHints = function writeEarlyHints(hints, cb) {
  var text = "HTTP/1.1 103 Early Hints" + CRLF;
  for (var k in hints) {
    var v = hints[k];
    if (k === "link") v = linkHeaderValue(v);
    validateHeaderName(k);
    validateHeaderValue(k, v);
    text += k + ": " + v + CRLF;
  }
  this._writeRaw(text + CRLF, "latin1", cb);
};
ServerResponse.prototype.assignSocket = function assignSocket(socket) {
  this.socket = socket;
  this._attached = true;
  var self = this;
  this._drainHook = function () { self._onSocketDrain(); };
  socket.on("drain", this._drainHook);
  this.emit("socket", socket);
  this._flushPending();
};
ServerResponse.prototype.writeHeader = ServerResponse.prototype.writeHead;
ServerResponse.prototype.detachSocket = function detachSocket(socket) {
  if (this._drainHook) socket.removeListener("drain", this._drainHook);
  this._attached = false;
};

// ------------------------------------------------------------ Server
function Server(options, listener) {
  if (!(this instanceof Server)) return new Server(options, listener);
  if (typeof options === "function") { listener = options; options = {}; }
  options = options || {};
  net.Server.call(this, { allowHalfOpen: true, noDelay: options.noDelay !== false });
  httpInit(this, options, listener, "connection");
}
inherit(Server, net.Server);

// Makes `server` (a net.Server or a tls.Server) serve HTTP on the sockets
// its `event` hands out.
function httpInit(server, options, listener, event) {
  server.IncomingMessage = options.IncomingMessage || IncomingMessage;
  server.ServerResponse = options.ServerResponse || ServerResponse;
  server.timeout = 0;
  server.keepAliveTimeout = msOption(options, "keepAliveTimeout", 5000);
  server.requestTimeout = msOption(options, "requestTimeout", 300000);
  server.headersTimeout = msOption(options, "headersTimeout", Math.min(60000, server.requestTimeout));
  if (server.requestTimeout > 0 && server.headersTimeout > 0 && server.headersTimeout > server.requestTimeout) {
    throw codeError(RangeError, 'The value of "headersTimeout" is out of range. It must be <= requestTimeout. Received ' + options.headersTimeout, "ERR_OUT_OF_RANGE");
  }
  server.connectionsCheckingInterval = msOption(options, "connectionsCheckingInterval", 30000);
  server.maxHeadersCount = null;
  // (Only ever set as a property: Node ignores the option.)
  server.maxRequestsPerSocket = 0;
  server._httpConns = new Set();
  // Every `connectionsCheckingInterval` the requests that are over
  // `headersTimeout` (still in their head) or `requestTimeout` get a 408.
  server._connCheck = g.setInterval(function () { checkConnections(server); }, server.connectionsCheckingInterval);
  if (server._connCheck && typeof server._connCheck.unref === "function") server._connCheck.unref();
  if (typeof listener === "function") server.on("request", listener);
  server.on(event, function (socket) { serveConnection(server, socket); });
}
function msOption(options, name, dflt) {
  var v = options[name];
  if (v === undefined) return dflt;
  if (typeof v !== "number") {
    throw codeError(TypeError, 'The "' + name + '" argument must be of type number. Received type ' + typeof v + (typeof v === "string" ? " ('" + v + "')" : " (" + String(v) + ")"), "ERR_INVALID_ARG_TYPE");
  }
  if (!Number.isInteger(v) || v < 0) {
    throw codeError(RangeError, 'The value of "' + name + '" is out of range. It must be ' + (Number.isInteger(v) ? ">= 0 && <= 9007199254740991" : "an integer") + ". Received " + String(v), "ERR_OUT_OF_RANGE");
  }
  return v;
}
var REQUEST_TIMEOUT = "HTTP/1.1 408 Request Timeout" + CRLF + "Connection: close" + CRLF + CRLF;
function monotonic() { return g.performance && typeof g.performance.now === "function" ? g.performance.now() : Date.now(); }
// (A connection is checked from its first byte, or its creation, to the
// end of the request; between keep-alive requests it is not.)
function checkConnections(server) {
  if (server.headersTimeout === 0 && server.requestTimeout === 0) return;
  var now = monotonic();
  server._httpConns.forEach(function (c) {
    if (!c.active) return;
    var age = now - c.start;
    if ((!c.headersDone && server.headersTimeout > 0 && age > server.headersTimeout) ||
        (server.requestTimeout > 0 && age > server.requestTimeout)) {
      c.active = false;
      c.timedOut();
    }
  });
}
// (Shared by http.Server and https.Server, as Node's are.)
var serverShared = {};
serverShared.closeAllConnections = function () {
  this._httpConns.forEach(function (c) { c.socket.destroy(); });
};
serverShared.closeIdleConnections = function () {
  this._httpConns.forEach(function (c) { if (c.queue.length === 0 && !c.reading) c.socket.destroy(); });
};
serverShared.setTimeout = function setTimeout(ms, cb) {
  this.timeout = ms;
  if (typeof cb === "function") this.on("timeout", cb);
  return this;
};
function httpServerMethods(proto, base) {
  proto.close = function () {
    this._closing = true;
    if (this._connCheck) { g.clearInterval(this._connCheck); this._connCheck = null; }
    this.closeIdleConnections();
    return base.close.apply(this, arguments);
  };
  proto.closeAllConnections = serverShared.closeAllConnections;
  proto.closeIdleConnections = serverShared.closeIdleConnections;
  proto.setTimeout = serverShared.setTimeout;
  if (Symbol.asyncDispose) {
    proto[Symbol.asyncDispose] = async function () {
      var self = this;
      return new Promise(function (resolve) {
        if (!self.listening) { resolve(); return; }
        self.close(function () { resolve(); });
        self.closeAllConnections();
      });
    };
  }
}
// A rejected `request` handler (with captureRejections) answers 500, or
// ends the response it had begun.
Server.prototype[Symbol.for("nodejs.rejection")] = function (err, event, ...args) {
  if (event === "request") {
    var res = args[1];
    if (res && !res.headersSent && !res.writableEnded) {
      res.getHeaderNames().forEach(function (k) { res.removeHeader(k); });
      res.statusCode = 500;
      res.end(STATUS_CODES[500]);
    } else if (res) {
      res.destroy();
    }
  } else {
    net.Server.prototype[Symbol.for("nodejs.rejection")].call(this, err, event, args[0]);
  }
};
httpServerMethods(Server.prototype, net.Server.prototype);

function serveConnection(server, socket) {
  var conn = { socket: socket, queue: [], reading: false, req: null, requests: 0, upgraded: false,
    active: true, start: monotonic(), headersDone: false, timedOut: null };
  server._httpConns.add(conn);
  var parser = new Parser("request");
  parser.onBegin = function () {
    if (conn.active) return;
    conn.active = true;
    conn.start = monotonic();
    conn.headersDone = false;
  };
  // `headersTimeout` / `requestTimeout` ran out: a 408 unless the server
  // takes it (`clientError`) or the response has begun.
  conn.timedOut = function () {
    var err = codeError(Error, "Request timeout", "ERR_HTTP_REQUEST_TIMEOUT");
    detachErrors();
    if (server.emit("clientError", err, socket)) return;
    var res = conn.queue[0];
    if (socket.writable && !(res && res.headersSent)) socket.write(REQUEST_TIMEOUT);
    socket.destroy();
  };
  // One idle timer per connection: between requests it is the keep-alive
  // timeout, during one the server's `timeout`.
  var idleMode = true;
  socket.on("timeout", function () {
    if (idleMode || !server.emit("timeout", socket)) socket.destroy();
  });
  var idle = function () {
    idleMode = true;
    socket.setTimeout(server.keepAliveTimeout > 0 ? server.keepAliveTimeout : 0);
  };
  var busy = function () {
    idleMode = false;
    socket.setTimeout(server.timeout || 0);
  };
  parser.onHead = function (info) {
    busy();
    conn.headersDone = true;
    conn.reading = true;
    conn.requests++;
    var req = new server.IncomingMessage(socket);
    req._setInfo(info);
    req._keepAlive = info.keepAlive;
    conn.req = req;
    if (info.upgrade && (info.method === "CONNECT" ? server.listenerCount("connect") : server.listenerCount("upgrade")) > 0) {
      conn.upgraded = true;
      req.upgrade = true;
      req.complete = true;
      req.push(null);
      detach();
      server._httpConns.delete(conn);
      socket.setTimeout(0);
      parser.onUpgrade = function () {
        server.emit(info.method === "CONNECT" ? "connect" : "upgrade", req, socket, parser.rest());
      };
      return "upgrade";
    }
    req.upgrade = !!info.upgrade;
    var res = new server.ServerResponse(req, { highWaterMark: socket.writableHighWaterMark });
    res._server = server;
    publish("http.server.response.created", function () { return { request: req, response: res }; });
    // (`maxRequestsPerSocket` counts HTTP/1.1 requests: the last one allowed
    // closes the connection, any more pipelined are dropped with a 503.)
    var limit = typeof server.maxRequestsPerSocket === "number" && server.maxRequestsPerSocket > 0 && info.major === 1 && info.minor === 1;
    if (limit) {
      conn.counted = (conn.counted || 0) + 1;
      res._maxRequestsPerSocket = server.maxRequestsPerSocket;
      if (conn.counted >= server.maxRequestsPerSocket) res.shouldKeepAlive = false;
    }
    if (server._closing) res.shouldKeepAlive = false;
    conn.queue.push(res);
    if (conn.queue.length === 1) res.assignSocket(socket);
    res.on("finish", function () {
      publish("http.server.response.finish", function () {
        return { request: req, response: res, socket: socket, server: server };
      });
      responseDone(res, req);
    });
    if (limit && conn.counted > server.maxRequestsPerSocket) {
      server.emit("dropRequest", req, socket);
      res.writeHead(503);
      res.end();
      return;
    }
    publish("http.server.request.start", function () {
      return { request: req, response: res, socket: socket, server: server };
    });
    var expect = req.headers.expect;
    if (expect !== undefined && info.major === 1 && info.minor >= 1) {
      if (/^100-continue$/i.test(expect)) {
        if (server.listenerCount("checkContinue") > 0) server.emit("checkContinue", req, res);
        else { res.writeContinue(); server.emit("request", req, res); }
      } else if (server.listenerCount("checkExpectation") > 0) {
        server.emit("checkExpectation", req, res);
      } else {
        res.writeHead(417);
        res.end();
      }
      return;
    }
    server.emit("request", req, res);
  };
  parser.onBody = function (chunk) { if (conn.req) conn.req._addBody(chunk); };
  parser.onDone = function (trailers) {
    var req = conn.req;
    conn.active = false;
    conn.reading = false;
    if (!req) return;
    req.rawTrailers = trailers;
    req.complete = true;
    req.push(null);
  };
  parser.onError = function (err) {
    if (server.listenerCount("clientError") > 0) {
      server.emit("clientError", err, socket);
      return;
    }
    if (socket.writable && conn.queue.length === 0) {
      socket.end("HTTP/1.1 400 Bad Request" + CRLF + "Connection: close" + CRLF + CRLF);
    }
    socket.destroy();
  };
  function responseDone(res, req) {
    if (conn.queue[0] !== res) return;
    conn.queue.shift();
    res.detachSocket(socket);
    res._closed = true;
    tick(function () { res.emit("close"); });
    // (An unread request body is discarded so the next request can come.)
    if (!req.complete || !req.readableEnded) req._dump();
    if (res._last || !res.shouldKeepAlive) {
      // (Responses already complete behind the last one still go out: the
      // 503s of requests `maxRequestsPerSocket` dropped.)
      if (conn.queue.length && conn.queue[0].writableEnded) {
        conn.queue[0].assignSocket(socket);
        return;
      }
      if (conn.queue.length) conn.queue.forEach(function (r) { r.destroy(); });
      conn.queue = [];
      socket.destroySoon();
      return;
    }
    var next = conn.queue[0];
    if (next) next.assignSocket(socket);
    else if (server._closing && !conn.reading) socket.destroySoon();
    else if (!conn.reading) idle();
  }
  var ondata = function (d) { parser.execute(d); };
  var onend = function () {
    if (parser.finish()) parser.onError(parseError("HPE_INVALID_EOF_STATE", "Invalid EOF state"));
    if (conn.queue.length === 0) socket.end();
    else conn.queue[conn.queue.length - 1].shouldKeepAlive = false;
  };
  var onclose = function () {
    server._httpConns.delete(conn);
    var req = conn.req;
    if (req && !req.complete) {
      req.aborted = true;
      req.emit("aborted");
      if (!req.destroyed) {
        req.destroy(codeError(Error, "aborted", "ECONNRESET"));
      }
    }
    conn.queue.forEach(function (r) {
      if (!r.writableFinished) r.destroyed = true;
      if (!r._closed) { r._closed = true; r.emit("close"); }
    });
    conn.queue = [];
  };
  var onerror = function (err) {
    if (server.listenerCount("clientError") > 0) server.emit("clientError", err, socket);
  };
  function detach() {
    socket.removeListener("data", ondata);
    socket.removeListener("end", onend);
    socket.removeListener("close", onclose);
    socket.removeListener("error", onerror);
  }
  // (After a timeout, later socket errors are nobody's business.)
  function detachErrors() {
    socket.removeListener("error", onerror);
    socket.on("error", function () {});
  }
  socket.on("data", ondata);
  socket.on("end", onend);
  socket.on("close", onclose);
  socket.on("error", onerror);
  // (Each finished response's req / res emit 'close' too.)
  idle();
}

function createServer(options, listener) { return new Server(options, listener); }

// ------------------------------------------------------------ Agent
function Agent(options) {
  if (!(this instanceof Agent)) return new Agent(options);
  EE.call(this);
  this.options = Object.assign(Object.create(null), { path: null }, options);
  if (this.options.noDelay === undefined) this.options.noDelay = true;
  this.defaultPort = 80;
  this.protocol = "http:";
  this.keepAlive = !!this.options.keepAlive;
  this.keepAliveMsecs = this.options.keepAliveMsecs || 1000;
  this.maxSockets = this.options.maxSockets || Infinity;
  this.maxFreeSockets = this.options.maxFreeSockets || 256;
  this.maxTotalSockets = this.options.maxTotalSockets || Infinity;
  this.scheduling = this.options.scheduling || "lifo";
  this.requests = Object.create(null);
  this.sockets = Object.create(null);
  this.freeSockets = Object.create(null);
  this.totalSocketCount = 0;
}
inherit(Agent, EE);
Agent.defaultMaxSockets = Infinity;
Agent.prototype.createConnection = net.createConnection;
// A new connection for `req`, handed to `cb(err, socket)` and counted as
// the agent's.
Agent.prototype.createSocket = function createSocket(req, options, cb) {
  var o = Object.assign({}, options, this.options);
  if (o.socketPath) o.path = o.socketPath;
  var s;
  try { s = this.createConnection(o); } catch (e) { cb(e); return; }
  if (s) this._track(this.getName(options), s);
  cb(null, s);
};
// Forgets `s` (it no longer counts, and its slot goes to a queued request).
Agent.prototype.removeSocket = function removeSocket(s, options) {
  s.emit("agentRemove");
};
Agent.prototype.getName = function getName(options = {}) {
  options = options || {};
  var name = (options.host || "localhost") + ":";
  if (options.port) name += options.port;
  name += ":";
  if (options.localAddress) name += options.localAddress;
  if (options.family === 4 || options.family === 6) name += ":" + options.family;
  if (options.socketPath) name += ":" + options.socketPath;
  return name;
};
function removeFrom(map, name, s) {
  var list = map[name];
  if (!list) return;
  var i = list.indexOf(s);
  if (i >= 0) list.splice(i, 1);
  if (list.length === 0) delete map[name];
}
Agent.prototype._track = function (name, s) {
  (this.sockets[name] || (this.sockets[name] = [])).push(s);
  this.totalSocketCount++;
  var self = this;
  var gone = function () {
    if (s._agentGone) return;
    s._agentGone = true;
    removeFrom(self.sockets, name, s);
    removeFrom(self.freeSockets, name, s);
    self.totalSocketCount--;
    // A queued request can have the freed slot.
    var q = self.requests[name];
    if (q && q.length) {
      var next = q.shift();
      if (!q.length) delete self.requests[name];
      self._newSocket(next, next._agentOptions, name);
    }
  };
  s.on("close", gone);
  s.on("agentRemove", gone);
};
Agent.prototype._newSocket = function (req, options, name) {
  var self = this;
  var o = Object.assign({}, options, this.options);
  // (`path` is the request's, cleared by the agent's options; a Unix-domain
  // socket path travels as `socketPath`.)
  if (o.socketPath) o.path = o.socketPath;
  var s = this.createConnection(o);
  if (!s) return;
  this._track(name, s);
  if (this.options.timeout) s.setTimeout(this.options.timeout);
  req.onSocket(s);
  void self;
};
Agent.prototype.addRequest = function addRequest(req, options, port, localAddress) {
  // (The legacy form: `(req, host, port, localAddress)`.)
  if (typeof options === "string") options = { host: options, port: port, localAddress: localAddress };
  options = Object.assign({}, options);
  var name = this.getName(options);
  req._agentOptions = options;
  req._agentName = name;
  var free = this.freeSockets[name];
  while (free && free.length) {
    var s = this.scheduling === "fifo" ? free.shift() : free.pop();
    if (!free.length) delete this.freeSockets[name];
    if (s.destroyed) { free = this.freeSockets[name]; continue; }
    s.removeListener("error", freeError);
    s.removeListener("timeout", freeTimeout);
    s.ref();
    s.setTimeout(this.options.timeout || 0);
    (this.sockets[name] || (this.sockets[name] = [])).push(s);
    req.reusedSocket = true;
    req.onSocket(s);
    return;
  }
  var active = this.sockets[name] ? this.sockets[name].length : 0;
  if (active < this.maxSockets && this.totalSocketCount < this.maxTotalSockets) {
    this._newSocket(req, options, name);
  } else {
    (this.requests[name] || (this.requests[name] = [])).push(req);
  }
};
function freeError() { this.destroy(); }
function freeTimeout() { this.destroy(); }
// The request on `s` is done; `reusable` when the connection may carry more.
Agent.prototype._release = function (s, name, reusable) {
  removeFrom(this.sockets, name, s);
  var q = this.requests[name];
  if (reusable && q && q.length) {
    var next = q.shift();
    if (!q.length) delete this.requests[name];
    (this.sockets[name] || (this.sockets[name] = [])).push(s);
    next.reusedSocket = true;
    next.onSocket(s);
    return;
  }
  var free = this.freeSockets[name] || [];
  if (reusable && this.keepAlive && free.length < this.maxFreeSockets && this.keepSocketAlive(s)) {
    free.push(s);
    this.freeSockets[name] = free;
    s.on("error", freeError);
    s.once("timeout", freeTimeout);
    this.emit("free", s, this._optsFor(name));
    return;
  }
  s.destroy();
};
Agent.prototype._optsFor = function () { return this.options; };
Agent.prototype.keepSocketAlive = function keepSocketAlive(s) {
  s.setKeepAlive(true, this.keepAliveMsecs);
  s.unref();
  var t = this.options.timeout || 0;
  if (t) s.setTimeout(t);
  return true;
};
Agent.prototype.reuseSocket = function reuseSocket(s, req) {
  req.reusedSocket = true;
  s.ref();
};
Agent.prototype.destroy = function destroy() {
  var self = this;
  [this.freeSockets, this.sockets].forEach(function (map) {
    Object.keys(map).forEach(function (k) {
      map[k].slice().forEach(function (s) { s.destroy(); });
    });
  });
  void self;
};

var globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

// ------------------------------------------------------------ ClientRequest
var NO_BODY_METHODS = ["GET", "HEAD", "DELETE", "OPTIONS", "TRACE", "CONNECT"];

function urlToOptions(u) {
  var o = {
    protocol: u.protocol,
    hostname: typeof u.hostname === "string" && u.hostname.charAt(0) === "[" ? u.hostname.slice(1, -1) : u.hostname,
    hash: u.hash,
    search: u.search,
    pathname: u.pathname,
    path: (u.pathname || "") + (u.search || ""),
    href: u.href
  };
  if (u.port !== "") o.port = Number(u.port);
  if (u.username || u.password) o.auth = decodeURIComponent(u.username) + ":" + decodeURIComponent(u.password);
  return o;
}

function ClientRequest(input, options, cb) {
  if (!(this instanceof ClientRequest)) return new ClientRequest(input, options, cb);
  OutgoingMessage.call(this);
  if (typeof input === "string") {
    input = urlToOptions(new URL(input));
  } else if (input && typeof URL === "function" && input instanceof URL) {
    input = urlToOptions(input);
  } else {
    cb = options;
    options = input;
    input = null;
  }
  if (typeof options === "function") { cb = options; options = null; }
  options = Object.assign({}, input || {}, options || {});
  var defaultAgent = options._defaultAgent || globalAgent;
  var agent = options.agent;
  if (agent === false) agent = new defaultAgent.constructor();
  else if (agent === null || agent === undefined) {
    if (typeof options.createConnection !== "function") agent = defaultAgent;
  }
  this.agent = agent;
  var protocol = options.protocol || defaultAgent.protocol;
  var expected = (agent && agent.protocol) || defaultAgent.protocol;
  if (protocol !== expected) {
    throw codeError(TypeError, 'Protocol "' + protocol + '" not supported. Expected "' + expected + '"', "ERR_INVALID_PROTOCOL");
  }
  var defaultPort = options.defaultPort || (agent && agent.defaultPort) || defaultAgent.defaultPort;
  var port = options.port = options.port || defaultPort;
  var host = options.host = options.hostname || options.host || "localhost";
  if (typeof host !== "string") {
    throw codeError(TypeError, 'The "options.host" property must be of type string. Received ' + typeof host, "ERR_INVALID_ARG_TYPE");
  }
  var method = options.method === undefined ? "GET" : options.method;
  if (typeof method !== "string" || !TOKEN.test(method)) {
    throw codeError(TypeError, 'Method must be a valid HTTP token ["' + String(method) + '"]', "ERR_INVALID_HTTP_TOKEN");
  }
  this.method = method = method.toUpperCase();
  var path = options.path === undefined || options.path === null ? "/" : String(options.path);
  // (Node's rule: the head is written as latin1, so anything outside
  // U+0021..U+00FF, a char whose low byte is CR or LF included, is refused.)
  if (/[^\u0021-\u00ff]/.test(path)) {
    throw codeError(TypeError, "Request path contains unescaped characters", "ERR_UNESCAPED_CHARACTERS");
  }
  this.path = path;
  this.host = host;
  this.protocol = protocol;
  this.reusedSocket = false;
  this.aborted = false;
  this.res = null;
  this.timeout = options.timeout;
  this.maxHeadersCount = null;
  this._ended = false;
  this.useChunkedEncodingByDefault = NO_BODY_METHODS.indexOf(method) < 0;
  if (agent) {
    if (!agent.keepAlive && !Number.isFinite(agent.maxSockets)) { this._last = true; this.shouldKeepAlive = false; }
    else { this._last = false; this.shouldKeepAlive = true; }
  } else {
    this._last = true;
    this.shouldKeepAlive = false;
  }
  var headers = options.headers;
  var rawList = null;
  if (Array.isArray(headers)) rawList = headers;
  else if (headers) for (var k in headers) if (Object.prototype.hasOwnProperty.call(headers, k)) this.setHeader(k, headers[k]);
  if (rawList) for (var r = 0; r < rawList.length; r += 2) this.setHeader(rawList[r], rawList[r + 1]);
  if (options.setHost !== false && !this.hasHeader("host")) {
    var hostHeader = host.indexOf(":") >= 0 && host.charAt(0) !== "[" ? "[" + host + "]" : host;
    if (+port !== +defaultPort) hostHeader += ":" + port;
    this.setHeader("Host", hostHeader);
  }
  if (options.auth && !this.hasHeader("authorization")) {
    this.setHeader("Authorization", "Basic " + Buf.from(String(options.auth)).toString("base64"));
  }
  if (typeof cb === "function") this.once("response", cb);
  // (With `Expect: 100-continue` the head goes at once: the body waits
  // for the server's go-ahead.)
  if (this.hasHeader("expect")) {
    this._implicitHeader();
    this._send("", "latin1");
  }
  var self = this;
  if (options.signal) {
    var signal = options.signal;
    var onAbort = function () {
      var e = new Error("The operation was aborted");
      e.name = "AbortError";
      e.code = "ABORT_ERR";
      self.destroy(e);
    };
    if (signal.aborted) tick(onAbort);
    else {
      signal.addEventListener("abort", onAbort, { once: true });
      this.once("close", function () { signal.removeEventListener("abort", onAbort); });
    }
  }
  if (typeof options.timeout === "number") this.setTimeout(options.timeout);
  this._options = options;
  if (agent) agent.addRequest(this, options);
  else {
    var s = options.createConnection(options);
    if (s) this.onSocket(s);
  }
  var created = this;
  publish("http.client.request.created", function () { return { request: created }; });
}
inherit(ClientRequest, OutgoingMessage);
ClientRequest.prototype.setTimeout = function setTimeout(msecs, callback) {
  return OutgoingMessage.prototype.setTimeout.call(this, msecs, callback);
};
ClientRequest.prototype.clearTimeout = function clearTimeout(cb) {
  if (typeof cb === "function") this.removeListener("timeout", cb);
  if (this.socket) this.socket.setTimeout(0);
};
ClientRequest.prototype._implicitHeader = function () {
  this._storeHeader(this.method + " " + this.path + " HTTP/1.1" + CRLF, null);
};
ClientRequest.prototype.abort = function abort() {
  if (this.aborted) return;
  this.aborted = true;
  var self = this;
  tick(function () { self.emit("abort"); });
  this.destroy();
};
ClientRequest.prototype.destroy = function destroy(err) {
  if (this.destroyed) return this;
  this.destroyed = true;
  if (this.res) this.res._dump();
  this._destroyErr = err;
  if (this.socket) this.socket.destroy(err);
  else if (!this._closed && !this._attaching) {
    // (A socket on its way reports it when it arrives: `_attach`.)
    var self = this;
    tick(function () {
      if (err) emitRequestError(self, err);
      self._emitClose();
    });
  }
  return this;
};
ClientRequest.prototype._emitClose = function () {
  if (this._closed) return;
  this._closed = true;
  this.emit("close");
};
ClientRequest.prototype.setNoDelay = function setNoDelay(v) {
  var apply = function (s) { s.setNoDelay(v); };
  if (this.socket) apply(this.socket); else this.once("socket", apply);
};
ClientRequest.prototype.setSocketKeepAlive = function setSocketKeepAlive(on, delay) {
  var apply = function (s) { s.setKeepAlive(on, delay); };
  if (this.socket) apply(this.socket); else this.once("socket", apply);
};
ClientRequest.prototype.onSocket = function onSocket(socket, err) {
  if (err) { this.destroy(err); return; }
  var self = this;
  this._attaching = true;
  tick(function () { self._attaching = false; self._attach(socket); });
};
ClientRequest.prototype._attach = function (socket) {
  var req = this;
  if (this.destroyed) {
    // (Aborted before it had a socket: the socket goes back to the agent.)
    if (this.agent && this._agentName) this.agent._release(socket, this._agentName, !socket.connecting && !socket.destroyed && this.reusedSocket);
    else socket.destroy();
    if (this._destroyErr) emitRequestError(this, this._destroyErr);
    this._emitClose();
    return;
  }
  this.socket = socket;
  this._attached = true;
  var parser = new Parser("response");
  var res = null;
  var errored = false;
  var released = false;
  var fail = function (err) {
    if (errored) return;
    errored = true;
    emitRequestError(req, err);
  };
  parser.onHead = function (info) {
    var code = info.statusCode;
    if (code >= 100 && code < 200 && code !== 101) {
      if (code === 100) req.emit("continue");
      req.emit("information", {
        statusCode: code, statusMessage: info.statusMessage,
        httpVersion: info.major + "." + info.minor, httpVersionMajor: info.major, httpVersionMinor: info.minor,
        headers: headersFrom(info.rawHeaders), rawHeaders: info.rawHeaders
      });
      return;
    }
    res = new IncomingMessage(socket);
    res._setInfo(info);
    res.req = req;
    req.res = res;
    var upgrade = code === 101 || (req.method === "CONNECT" && code >= 200 && code < 300);
    if (upgrade) {
      var ev = req.method === "CONNECT" ? "connect" : "upgrade";
      detach();
      res.upgrade = true;
      if (req.listenerCount(ev) > 0) {
        released = true;
        parser.onUpgrade = function () {
          req.emit(ev, res, socket, parser.rest());
          req._emitClose();
        };
      } else {
        socket.destroy();
      }
      return "upgrade";
    }
    res._keepAlive = info.keepAlive && req.shouldKeepAlive && !req._last;
    // Body bytes may follow in this same chunk: listeners attach first.
    publish("http.client.response.finish", function () { return { request: req, response: res }; });
    if (!req.emit("response", res)) res._dump();
    if (req.method === "HEAD") return "skip";
  };
  parser.onBody = function (chunk) { if (res) res._addBody(chunk); };
  parser.onDone = function (trailers) {
    if (!res) return;
    res.rawTrailers = trailers;
    res.complete = true;
    var keep = res._keepAlive;
    res.on("end", function () {
      tick(function () { finishCycle(keep); });
    });
    res.push(null);
  };
  parser.onError = function (err) {
    detach();
    socket.destroy();
    fail(err);
  };
  function finishCycle(keep) {
    if (released) return;
    released = true;
    detach();
    if (req.agent && req._agentName) req.agent._release(socket, req._agentName, keep && req.writableFinished && !socket.destroyed);
    else if (!keep) socket.destroySoon();
    req._emitClose();
  }
  var ondata = function (d) { parser.execute(d); };
  var onend = function () {
    if (parser.finish()) {
      if (res) {
        res.aborted = true;
        res.emit("aborted");
        res.destroy(codeError(Error, "aborted", "ECONNRESET"));
      } else fail(codeError(Error, "socket hang up", "ECONNRESET"));
    } else if (!res) {
      fail(codeError(Error, "socket hang up", "ECONNRESET"));
    }
    socket.destroy();
  };
  var onerror = function (err) {
    if (res && res.complete) return;
    if (res) {
      res.aborted = true;
      res.emit("aborted");
      res.destroy(err);
      return;
    }
    fail(err);
  };
  var onclose = function () {
    detach();
    if (!res) {
      if (!errored && !req.aborted && !req._destroyErr) fail(codeError(Error, "socket hang up", "ECONNRESET"));
      else if (req._destroyErr && !errored) fail(req._destroyErr);
    } else if (!res.complete) {
      res.aborted = true;
      res.emit("aborted");
      res.destroy(codeError(Error, "aborted", "ECONNRESET"));
    }
    req._emitClose();
  };
  var ondrain = function () { req._onSocketDrain(); };
  var ontimeout = function () { req.emit("timeout"); };
  function detach() {
    socket.removeListener("data", ondata);
    socket.removeListener("end", onend);
    socket.removeListener("error", onerror);
    socket.removeListener("close", onclose);
    socket.removeListener("drain", ondrain);
    socket.removeListener("timeout", ontimeout);
    req._attached = false;
  }
  socket.on("data", ondata);
  socket.on("end", onend);
  socket.on("error", onerror);
  socket.on("close", onclose);
  socket.on("drain", ondrain);
  if (this.listenerCount("timeout") > 0) socket.on("timeout", ontimeout);
  if (this.reusedSocket && this.agent) this.agent.reuseSocket(socket, this);
  this.emit("socket", socket);
  this._flushPending();
  if (this.finished) publishStart(this);
};
function publishStart(req) {
  if (req._started) return;
  req._started = true;
  publish("http.client.request.start", function () { return { request: req }; });
}

function request(url, options, cb) { return new ClientRequest(url, options, cb); }
function get(url, options, cb) {
  var req = request(url, options, cb);
  req.end();
  return req;
}

var api = {
  Agent: Agent,
  ClientRequest: ClientRequest,
  IncomingMessage: IncomingMessage,
  METHODS: METHODS.slice(),
  OutgoingMessage: OutgoingMessage,
  STATUS_CODES: STATUS_CODES,
  Server: Server,
  ServerResponse: ServerResponse,
  createServer: createServer,
  get: get,
  get globalAgent() { return globalAgent; },
  set globalAgent(v) { globalAgent = v; },
  get maxHeaderSize() { return MAX_HEADER_SIZE; },
  request: request,
  // (There is no parser pool to size: the value is only checked.)
  setMaxIdleHTTPParsers: function setMaxIdleHTTPParsers(max) {
    if (typeof max !== "number") {
      throw codeError(TypeError, 'The "max" argument must be of type number. Received ' + (max === undefined ? "undefined" : "type " + typeof max), "ERR_INVALID_ARG_TYPE");
    }
    if (!Number.isInteger(max) || max < 1) {
      throw codeError(RangeError, 'The value of "max" is out of range. It must be ' + (Number.isInteger(max) ? ">= 1 && <= 9007199254740991" : "an integer") + ". Received " + String(max), "ERR_OUT_OF_RANGE");
    }
  },
  validateHeaderName: hideFrames([function (name, label) { validateHeaderName(name, label); }][0]),
  validateHeaderValue: hideFrames([function (name, value) { validateHeaderValue(name, value); }][0]),
  get MessageEvent() { return g.MessageEvent; },
  get CloseEvent() { return closeEventClass(); },
  get WebSocket() { return g.WebSocket; }
};
// The WebSocket close event (Node's http exports it with its WebSocket).
var CloseEventClass = null;
function closeEventClass() {
  if (CloseEventClass) return CloseEventClass;
  var kInit = Symbol("kataan.closeEvent");
  CloseEventClass = class CloseEvent extends g.Event {
    constructor(type, eventInitDict = undefined) {
      super(type, eventInitDict);
      var d = eventInitDict || {};
      this[kInit] = { wasClean: !!d.wasClean, code: d.code === undefined ? 0 : d.code >>> 0 & 0xffff, reason: d.reason === undefined ? "" : String(d.reason) };
    }
    get wasClean() { return this[kInit].wasClean; }
    get code() { return this[kInit].code; }
    get reason() { return this[kInit].reason; }
  };
  ["wasClean", "code", "reason"].forEach(function (k) {
    Object.defineProperty(CloseEventClass.prototype, k, { enumerable: true });
  });
  Object.defineProperty(CloseEventClass.prototype, Symbol.toStringTag, { value: "CloseEvent", configurable: true });
  return CloseEventClass;
}
// (For node:https: the server set-up and its methods.)
Object.defineProperty(api, "_kataan", { value: { httpInit: httpInit, httpServerMethods: httpServerMethods } });
return api;
})
