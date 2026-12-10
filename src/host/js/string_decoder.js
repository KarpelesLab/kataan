// node:string_decoder — decodes a byte stream into strings without
// splitting multi-byte characters across chunks (ROADMAP §4.5).
(function (lib, h) {
"use strict";
var Buf = globalThis.Buffer;

function normEnc(enc) {
  var e = String(enc === undefined || enc === null ? "utf8" : enc).toLowerCase();
  switch (e) {
    case "utf8": case "utf-8": return "utf8";
    case "ucs2": case "ucs-2": case "utf16le": case "utf-16le": return "utf16le";
    case "latin1": case "binary": return "latin1";
    case "base64": case "base64url": case "hex": case "ascii": return e;
    default: {
      var err = new TypeError("Unknown encoding: " + enc);
      err.code = "ERR_UNKNOWN_ENCODING";
      throw err;
    }
  }
}

// How many bytes at the end of `b` start an incomplete sequence (for the
// encoding's unit), so they are carried into the next chunk.
function incompleteTail(enc, b) {
  var n = b.length;
  if (enc === "utf8") {
    for (var back = 1; back <= 3 && back <= n; back++) {
      var c = b[n - back];
      if ((c & 0xC0) === 0x80) continue;
      var need = c >= 0xF0 ? 4 : c >= 0xE0 ? 3 : c >= 0xC0 ? 2 : 1;
      return need > back ? back : 0;
    }
    return 0;
  }
  if (enc === "utf16le") {
    var odd = n % 2;
    if (odd) return 1;
    if (n >= 2) {
      var hi = b[n - 1];
      if (hi >= 0xD8 && hi <= 0xDB) return 2;
    }
    return 0;
  }
  if (enc === "base64" || enc === "base64url") return n % 3;
  return 0;
}

function StringDecoder(encoding) {
  this.encoding = normEnc(encoding);
  this.pending = Buf.alloc(0);
}
StringDecoder.prototype.write = function write(buf) {
  if (typeof buf === "string") return buf;
  var b = this.pending.length ? Buf.concat([this.pending, Buf.from(buf)]) : Buf.from(buf);
  var keep = incompleteTail(this.encoding, b);
  this.pending = keep ? Buf.from(b.slice(b.length - keep)) : Buf.alloc(0);
  return b.slice(0, b.length - keep).toString(this.encoding);
};
StringDecoder.prototype.end = function end(buf) {
  var s = buf !== undefined ? this.write(buf) : "";
  if (this.pending.length) {
    s += this.encoding === "utf8" ? "�" : this.pending.toString(this.encoding);
    this.pending = Buf.alloc(0);
  }
  return s;
};
StringDecoder.prototype.text = function text(buf, offset) { return this.write(Buf.from(buf).slice(offset || 0)); };
// The bytes of the character being completed: how many it has in all
// (`lastTotal`), how many are still missing (`lastNeed`) and those held so
// far (`lastChar`, a 4-byte buffer).
function charTotal(d) {
  var p = d.pending;
  if (p.length === 0) return 0;
  if (d.encoding === "utf8") {
    var c = p[0];
    return c >= 0xF0 ? 4 : c >= 0xE0 ? 3 : c >= 0xC0 ? 2 : 1;
  }
  if (d.encoding === "utf16le") return p.length >= 2 ? 4 : 2;
  if (d.encoding === "base64" || d.encoding === "base64url") return 3;
  return p.length;
}
Object.defineProperties(StringDecoder.prototype, {
  lastChar: {
    configurable: true, enumerable: true,
    get: function () {
      var b = Buf.alloc(4);
      this.pending.copy(b, 0, 0, Math.min(4, this.pending.length));
      return b;
    }
  },
  lastNeed: {
    configurable: true, enumerable: true,
    get: function () { return charTotal(this) - this.pending.length; }
  },
  lastTotal: {
    configurable: true, enumerable: true,
    get: function () { return charTotal(this); }
  }
});

lib.string_decoder = { StringDecoder: StringDecoder };
})
