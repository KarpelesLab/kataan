// Writable batching: `_writev` with queued and corked chunks, `cork()` /
// `uncork()`, the `allBuffers` flag, and the order of write callbacks,
// 'drain', 'prefinish', 'finish', 'error' and 'close' around them.
// Recorded from Node 22.13.
"use strict";
const { Writable, Duplex } = require("stream");

let log = [];
function show(v) {
  if (Buffer.isBuffer(v)) return "<" + v.toString() + ">";
  if (typeof v === "string") return JSON.stringify(v);
  if (v && typeof v === "object") return JSON.stringify(v);
  return String(v);
}
function entries(chunks) {
  return chunks.map((c) => show(c.chunk) + "/" + c.encoding).join(",");
}
function next() { return new Promise((r) => setImmediate(r)); }
async function settle() { for (let i = 0; i < 6; i++) await next(); }

// A writable whose _write / _writev complete on the next immediate (or
// synchronously with `sync`), logging what they receive.
function make(opts = {}) {
  const o = {
    highWaterMark: opts.hwm,
    decodeStrings: opts.decodeStrings,
    objectMode: opts.objectMode,
    write(chunk, enc, cb) {
      log.push("_write " + show(chunk) + "/" + enc);
      if (opts.fail === show(chunk)) return done(cb, new Error("bad " + chunk));
      done(cb);
    },
  };
  if (opts.writev !== false) {
    o.writev = function (chunks, cb) {
      log.push("_writev [" + entries(chunks) + "] allBuffers=" + chunks.allBuffers +
        (opts.keys ? " keys=" + Object.keys(chunks[0]).join("|") : ""));
      if (opts.fail === "writev") return done(cb, new Error("bad writev"));
      done(cb);
    };
  }
  if (opts.final) o.final = (cb) => { log.push("_final"); done(cb); };
  function done(cb, err) {
    if (opts.sync) cb(err);
    else setImmediate(() => cb(err));
  }
  const w = opts.duplex ? new Duplex(Object.assign(o, { read() {} })) : new Writable(o);
  for (const ev of ["drain", "prefinish", "finish", "close"]) w.on(ev, () => log.push("ev " + ev + " len=" + w.writableLength));
  w.on("error", (e) => log.push("ev error " + e.message));
  return w;
}
function cb(name) { return (err) => log.push("cb " + name + (err ? " " + (err.code || err.message) : "")); }
function wr(w, chunk, name, enc) {
  const r = enc ? w.write(chunk, enc, cb(name)) : w.write(chunk, cb(name));
  log.push("write " + name + " -> " + r + " len=" + w.writableLength + " corked=" + w.writableCorked);
}

const cases = {
  "queued behind an async write": async () => {
    const w = make();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.end(cb("end"));
    log.push("after end");
  },
  "queued behind a sync write": async () => {
    const w = make({ sync: true });
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.end(cb("end"));
  },
  "one queued chunk goes to _write": async () => {
    const w = make();
    wr(w, "a", "a"); wr(w, "b", "b");
  },
  "cork, writes, uncork": async () => {
    const w = make();
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    log.push("uncork");
    w.uncork();
    log.push("after uncork");
  },
  "cork, uncork on the next tick": async () => {
    const w = make();
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b");
    process.nextTick(() => { log.push("uncork"); w.uncork(); });
  },
  "nested cork": async () => {
    const w = make();
    w.cork(); w.cork();
    wr(w, "a", "a"); wr(w, "b", "b");
    w.uncork();
    log.push("corked " + w.writableCorked);
    await next();
    w.uncork();
    log.push("corked " + w.writableCorked);
  },
  "uncork without cork": async () => {
    const w = make();
    w.uncork();
    log.push("corked " + w.writableCorked);
    wr(w, "a", "a");
  },
  "end() while corked": async () => {
    const w = make({ final: true });
    w.cork(); w.cork();
    wr(w, "a", "a"); wr(w, "b", "b");
    w.end("c", cb("end"));
    log.push("corked " + w.writableCorked);
  },
  "corked without _writev": async () => {
    const w = make({ writev: false });
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.uncork();
    w.end();
  },
  "corked without _writev, sync": async () => {
    const w = make({ writev: false, sync: true });
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.uncork();
    w.end();
  },
  "strings kept: allBuffers false": async () => {
    const w = make({ decodeStrings: false });
    w.cork();
    wr(w, "a", "a"); wr(w, Buffer.from("b"), "b"); wr(w, "c", "c", "latin1");
    w.uncork();
  },
  "all buffers: allBuffers true": async () => {
    const w = make({ decodeStrings: false });
    w.cork();
    wr(w, Buffer.from("a"), "a"); wr(w, new Uint8Array([98]), "b");
    w.uncork();
  },
  "decoded strings: allBuffers true": async () => {
    const w = make();
    w.cork();
    wr(w, "a", "a"); wr(w, "6263", "b", "hex");
    w.uncork();
  },
  "entry keys": async () => {
    const w = make({ keys: true });
    w.cork(); wr(w, "a", "a"); wr(w, "b", "b"); w.uncork();
    const w2 = make({ keys: true });
    w2.cork(); w2.write("a"); w2.write("b"); w2.uncork();
  },
  "objectMode": async () => {
    const w = make({ objectMode: true });
    w.cork();
    wr(w, { x: 1 }, "o1"); wr(w, "s", "o2"); wr(w, 3, "o3");
    w.uncork();
  },
  "_writev only (no _write)": async () => {
    const w = new Writable({
      writev(chunks, cb) { log.push("_writev [" + entries(chunks) + "] allBuffers=" + chunks.allBuffers); setImmediate(cb); },
    });
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.end(cb("end"));
    w.on("finish", () => log.push("ev finish"));
  },
  "drain after a batch": async () => {
    const w = make({ hwm: 3 });
    wr(w, "aa", "a"); wr(w, "bb", "b"); wr(w, "cc", "c");
  },
  "drain, sync writes": async () => {
    const w = make({ hwm: 2, sync: true });
    wr(w, "aa", "a"); wr(w, "bb", "b");
  },
  "write callbacks without a function": async () => {
    const w = make();
    w.write("a"); w.write("b"); w.write("c", cb("c")); w.write("d");
    w.end(cb("end"));
  },
  "same callback twice": async () => {
    const w = make({ sync: true });
    const f = cb("same");
    w.write("a", f); w.write("b", f); w.write("c", f);
  },
  "writev error": async () => {
    const w = make({ fail: "writev" });
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.end(cb("end"));
  },
  "write error with queued writes": async () => {
    const w = make({ fail: "<a>" });
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
  },
  "sync write error with queued writes": async () => {
    const w = make({ fail: "<a>", sync: true });
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b");
    w.uncork();
  },
  "destroy with queued writes": async () => {
    const w = make();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    w.destroy();
    log.push("destroyed");
  },
  "destroy while corked": async () => {
    const w = make();
    w.cork();
    wr(w, "a", "a"); wr(w, "b", "b");
    w.destroy(new Error("boom"));
  },
  "writableBuffer": async () => {
    const w = make();
    w.cork();
    w.write("a"); w.write("b", "latin1");
    log.push("buffer " + w.writableBuffer.map((e) => show(e.chunk) + "/" + e.encoding).join(","));
    w.uncork();
  },
  "Duplex batches too": async () => {
    const d = make({ duplex: true });
    d.cork();
    wr(d, "a", "a"); wr(d, "b", "b");
    d.uncork();
    d.end(cb("end"));
  },
  "writes from a write callback": async () => {
    const w = make();
    w.write("a", () => { log.push("cb a"); wr(w, "x", "x"); wr(w, "y", "y"); });
    wr(w, "b", "b"); wr(w, "c", "c");
  },
  "writes while a batch is in flight": async () => {
    const w = make();
    wr(w, "a", "a"); wr(w, "b", "b"); wr(w, "c", "c");
    await next();
    wr(w, "d", "d"); wr(w, "e", "e");
    await next();
    wr(w, "f", "f");
  },
  "end() with a queue and _final": async () => {
    const w = make({ final: true });
    wr(w, "a", "a"); wr(w, "b", "b");
    w.end("c", cb("end"));
  },
  "write() result at the high-water mark": async () => {
    for (const sync of [true, false]) {
      const w = make({ hwm: 2, sync });
      log.push("sync " + sync + ": " + w.write("aa") + " " + w.writableNeedDrain + " " + w.write("aaa") + " " + w.write("a"));
      await settle();
    }
    const w = make({ hwm: 2, sync: true });
    w.cork();
    log.push("corked: " + w.write("aa") + " " + w.writableNeedDrain);
    w.uncork();
  },
  "_final runs inside end()": async () => {
    const w = make({ final: true, sync: true });
    w.end(cb("end"));
    log.push("after end");
    const w2 = make({ sync: true });
    w2.end();
    log.push("after end, no _final");
  },
  "end() again": async () => {
    const w = make({ sync: true });
    w.end(cb("end1"));
    w.end(cb("end2"));
    await settle();
    w.end(cb("end3"));
    const d = make();
    d.destroy();
    d.end(cb("end after destroy"));
  },
  "encodings": async () => {
    const w = make({ objectMode: true, sync: true });
    w.write("s"); w.write("s", "bogus"); w.write("s", () => {});
    const v = make({ decodeStrings: false, sync: true });
    v.write("s");
    try { v.write("s", "bogus"); } catch (e) { log.push(e.code + " " + e.message); }
    try { v.setDefaultEncoding("nope"); } catch (e) { log.push(e.code + " " + e.message); }
    v.setDefaultEncoding("LATIN1");
    v.write("s");
  },
  "prototype": async () => {
    log.push("Writable.prototype._writev " + Writable.prototype._writev);
    log.push("own _writev " + Object.prototype.hasOwnProperty.call(new Writable({ writev() {} }), "_writev"));
  },
};

(async () => {
  for (const [name, fn] of Object.entries(cases)) {
    log = [];
    await fn();
    await settle();
    console.log("--- " + name);
    for (const l of log) console.log("  " + l);
  }
})();
