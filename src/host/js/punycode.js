// `node:punycode` (deprecated, DEP0040): Punycode (RFC 3492) and its IDNA
// label mapping, with the API of the punycode.js 2.1.0 that Node bundles.
(function () {
"use strict";
var g = globalThis;

var BASE = 36, TMIN = 1, TMAX = 26, SKEW = 38, DAMP = 700;
var INITIAL_BIAS = 72, INITIAL_N = 128, MAX_INT = 2147483647;

function fail(kind) {
  throw new RangeError(
    kind === "overflow" ? "Overflow: input needs wider integers to process"
      : kind === "not-basic" ? "Illegal input >= 0x80 (not a basic code point)"
        : "Invalid input");
}

// The code points of `s` (a lone surrogate stands for itself).
function ucs2decode(s) {
  var out = [];
  for (var i = 0; i < s.length; i++) {
    var c = s.charCodeAt(i);
    if (c >= 0xD800 && c <= 0xDBFF && i + 1 < s.length) {
      var d = s.charCodeAt(i + 1);
      if ((d & 0xFC00) === 0xDC00) {
        out.push(((c & 0x3FF) << 10) + (d & 0x3FF) + 0x10000);
        i++;
        continue;
      }
    }
    out.push(c);
  }
  return out;
}

function ucs2encode(points) {
  return String.fromCodePoint.apply(null, points);
}

// A digit's value (0..35), or BASE for a character that is none.
function digitValue(c) {
  if (c >= 0x30 && c < 0x3A) return 26 + (c - 0x30);
  if (c >= 0x41 && c < 0x5B) return c - 0x41;
  if (c >= 0x61 && c < 0x7B) return c - 0x61;
  return BASE;
}

function digitChar(d) {
  // 0..25 are a..z, 26..35 are 0..9.
  return String.fromCharCode(d < 26 ? d + 97 : d + 22);
}

function adapt(delta, numPoints, first) {
  delta = first ? Math.floor(delta / DAMP) : delta >> 1;
  delta += Math.floor(delta / numPoints);
  var k = 0;
  while (delta > ((BASE - TMIN) * TMAX) >> 1) {
    delta = Math.floor(delta / (BASE - TMIN));
    k += BASE;
  }
  return Math.floor(k + (BASE - TMIN + 1) * delta / (delta + SKEW));
}

function threshold(k, bias) {
  return k <= bias ? TMIN : k >= bias + TMAX ? TMAX : k - bias;
}

function decode(input) {
  input = String(input);
  var out = [];
  var basic = input.lastIndexOf("-");
  if (basic < 0) basic = 0;
  for (var j = 0; j < basic; j++) {
    if (input.charCodeAt(j) >= 0x80) fail("not-basic");
    out.push(input.charCodeAt(j));
  }
  var n = INITIAL_N, bias = INITIAL_BIAS, i = 0;
  for (var idx = basic > 0 ? basic + 1 : 0; idx < input.length;) {
    var oldi = i;
    for (var w = 1, k = BASE; ; k += BASE) {
      if (idx >= input.length) fail("invalid-input");
      var digit = digitValue(input.charCodeAt(idx++));
      if (digit >= BASE) fail("invalid-input");
      if (digit > Math.floor((MAX_INT - i) / w)) fail("overflow");
      i += digit * w;
      var t = threshold(k, bias);
      if (digit < t) break;
      if (w > Math.floor(MAX_INT / (BASE - t))) fail("overflow");
      w *= BASE - t;
    }
    var len = out.length + 1;
    bias = adapt(i - oldi, len, oldi === 0);
    if (Math.floor(i / len) > MAX_INT - n) fail("overflow");
    n += Math.floor(i / len);
    i %= len;
    out.splice(i++, 0, n);
  }
  return String.fromCodePoint.apply(null, out);
}

function encode(input) {
  var points = ucs2decode(String(input));
  var out = "";
  var n = INITIAL_N, delta = 0, bias = INITIAL_BIAS;
  points.forEach(function (c) { if (c < 0x80) out += String.fromCharCode(c); });
  var basic = out.length, handled = basic;
  if (basic) out += "-";
  while (handled < points.length) {
    var m = MAX_INT;
    points.forEach(function (c) { if (c >= n && c < m) m = c; });
    if (m - n > Math.floor((MAX_INT - delta) / (handled + 1))) fail("overflow");
    delta += (m - n) * (handled + 1);
    n = m;
    for (var p = 0; p < points.length; p++) {
      var c = points[p];
      if (c < n && ++delta > MAX_INT) fail("overflow");
      if (c === n) {
        var q = delta;
        for (var k = BASE; ; k += BASE) {
          var t = threshold(k, bias);
          if (q < t) break;
          out += digitChar(t + (q - t) % (BASE - t));
          q = Math.floor((q - t) / (BASE - t));
        }
        out += digitChar(q);
        bias = adapt(delta, handled + 1, handled === basic);
        delta = 0;
        handled++;
      }
    }
    delta++;
    n++;
  }
  return out;
}

// Maps each label of a domain (or of an email address's domain part).
var SEPARATORS = /[\x2E。．｡]/g;
function mapDomain(domain, fn) {
  var parts = String(domain).split("@");
  var head = "";
  if (parts.length > 1) {
    head = parts[0] + "@";
    domain = parts[1];
  } else {
    domain = parts[0];
  }
  return head + domain.replace(SEPARATORS, ".").split(".").map(fn).join(".");
}

function toASCII(domain) {
  return mapDomain(domain, function (label) {
    return /[^\0-\x7F]/.test(label) ? "xn--" + encode(label) : label;
  });
}

function toUnicode(domain) {
  return mapDomain(domain, function (label) {
    return /^xn--/.test(label) ? decode(label.slice(4).toLowerCase()) : label;
  });
}

if (g.process && typeof g.process.emitWarning === "function") {
  g.process.emitWarning("The `punycode` module is deprecated. Please use a userland alternative instead.", "DeprecationWarning", "DEP0040");
}

return {
  version: "2.1.0",
  ucs2: { decode: ucs2decode, encode: ucs2encode },
  decode: decode,
  encode: encode,
  toASCII: toASCII,
  toUnicode: toUnicode
};
})
