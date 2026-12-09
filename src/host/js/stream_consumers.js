// `node:stream/consumers`: read a whole stream — a Node stream, a web
// `ReadableStream` or any (async) iterable — into an `ArrayBuffer`, a
// `Blob`, a `Buffer`, a string or parsed JSON.
(function () {
"use strict";
var g = globalThis;

// The chunks of `source`, in order (string chunks stay strings).
async function collect(source) {
  var chunks = [];
  var it;
  if (source && typeof source[Symbol.asyncIterator] === "function") it = source[Symbol.asyncIterator]();
  else if (source && typeof source.getReader === "function") {
    var reader = source.getReader();
    try {
      for (;;) {
        var r = await reader.read();
        if (r.done) break;
        chunks.push(r.value);
      }
    } finally {
      reader.releaseLock();
    }
    return chunks;
  } else if (source && typeof source[Symbol.iterator] === "function") it = source[Symbol.iterator]();
  else {
    var e = new TypeError('The "stream" argument must be an instance of ReadableStream, Readable, or an async iterable. Received ' + (source === null ? "null" : typeof source));
    e.code = "ERR_INVALID_ARG_TYPE";
    throw e;
  }
  for (;;) {
    var step = await it.next();
    if (step.done) break;
    chunks.push(await step.value);
  }
  return chunks;
}

var encoder;
// A chunk's bytes, as a `Blob` part would give them.
function bytesOf(c) {
  if (typeof c === "string") return (encoder || (encoder = new g.TextEncoder())).encode(c);
  if (c instanceof ArrayBuffer) return new Uint8Array(c);
  if (ArrayBuffer.isView(c)) return new Uint8Array(c.buffer, c.byteOffset, c.byteLength);
  return (encoder || (encoder = new g.TextEncoder())).encode(String(c));
}

async function arrayBuffer(stream) {
  var parts = (await collect(stream)).map(bytesOf);
  var len = 0;
  parts.forEach(function (p) { len += p.byteLength; });
  var out = new Uint8Array(len);
  var at = 0;
  parts.forEach(function (p) { out.set(p, at); at += p.byteLength; });
  return out.buffer;
}

async function blob(stream) {
  return new g.Blob(await collect(stream));
}

async function buffer(stream) {
  return g.Buffer.from(await arrayBuffer(stream));
}

async function text(stream) {
  var dec = new g.TextDecoder();
  var s = "";
  var chunks = await collect(stream);
  for (var i = 0; i < chunks.length; i++) {
    var c = chunks[i];
    s += typeof c === "string" ? c : dec.decode(bytesOf(c), { stream: true });
  }
  return s + dec.decode();
}

async function json(stream) {
  return JSON.parse(await text(stream));
}

return { arrayBuffer: arrayBuffer, blob: blob, buffer: buffer, text: text, json: json };
})
