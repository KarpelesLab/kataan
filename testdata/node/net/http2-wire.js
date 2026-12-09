// node:http2 on the wire, as a hand-written peer on a raw socket sees it:
// where END_STREAM goes (folded into the last DATA frame when the stream
// ends in the turn it last wrote, as nghttp2 under Node does; an empty DATA
// frame of its own when it ends later), on server responses and client
// requests; writes queued behind one in flight, or corked, framed together
// (Node's `_writev`), and a client stream corked until it has an id; and
// the padding strategies with `selectPadding` (accepted and
// never called by Node 22, whose PADDING_STRATEGY_CALLBACK is ALIGNED).
// Prints only what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const net = require("net");

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function frame(type, flags, id, payload) {
  const h = Buffer.alloc(9);
  h.writeUIntBE(payload.length, 0, 3);
  h[3] = type;
  h[4] = flags;
  h.writeUInt32BE(id, 5);
  return Buffer.concat([h, payload]);
}
const PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
// GET / (http, :authority x), END_STREAM.
const GET = frame(1, 5, 1, Buffer.from([0x82, 0x86, 0x84, 0x01, 0x01, 0x78]));

// Frames read from `sock`, one callback each (whole frames only).
function frames(sock, onFrame) {
  let buf = Buffer.alloc(0);
  sock.on("data", (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 9) {
      const len = buf.readUIntBE(0, 3);
      if (buf.length < 9 + len) break;
      const f = { type: buf[3], flags: buf[4], id: buf.readUInt32BE(5) & 0x7fffffff, payload: buf.subarray(9, 9 + len) };
      buf = buf.subarray(9 + len);
      onFrame(f);
    }
  });
}
// "H" a HEADERS frame, "D<n>" a DATA frame with n octets, "+ES" END_STREAM.
function word(f) {
  if (f.type === 1) return "H" + (f.flags & 1 ? "+ES" : "");
  if (f.type === 0) return "D" + f.payload.length + (f.flags & 1 ? "+ES" : "");
  return null;
}

const big = "z".repeat(70000);
const responses = {
  "end(body)": (s) => { s.respond({ ":status": 200 }); s.end("hello"); },
  "write, end(body)": (s) => { s.respond({ ":status": 200 }); s.write("a"); s.end("b"); },
  "write, end()": (s) => { s.respond({ ":status": 200 }); s.write("a"); s.end(); },
  "write, end() on the next tick": (s) => { s.respond({ ":status": 200 }); s.write("a"); process.nextTick(() => s.end()); },
  "write, end() on an immediate": (s) => { s.respond({ ":status": 200 }); s.write("a"); setImmediate(() => s.end()); },
  "write, end() later": (s) => { s.respond({ ":status": 200 }); s.write("a"); setTimeout(() => s.end(), 20); },
  "write, end(body) from its callback": (s) => { s.respond({ ":status": 200 }); s.write("a", () => s.end("b")); },
  "end()": (s) => { s.respond({ ":status": 200 }); s.end(); },
  "endStream": (s) => { s.respond({ ":status": 200 }, { endStream: true }); },
  "respond, end(body) later": (s) => { s.respond({ ":status": 200 }); setTimeout(() => s.end("x"), 20); },
  "trailers": (s) => {
    s.respond({ ":status": 200 }, { waitForTrailers: true });
    s.on("wantTrailers", () => s.sendTrailers({ t: "1" }));
    s.end("body");
  },
  "trailers, no body": (s) => {
    s.respond({ ":status": 200 }, { waitForTrailers: true });
    s.on("wantTrailers", () => s.sendTrailers({ t: "1" }));
    s.end();
  },
  "past the windows": (s) => { s.respond({ ":status": 200 }); s.end(big); },
  // Writes queued behind the first go out through _writev together.
  "three writes, end()": (s) => { s.respond({ ":status": 200 }); s.write("a"); s.write("bb"); s.write("ccc"); s.end(); },
  "three writes, end(body)": (s) => { s.respond({ ":status": 200 }); s.write("a"); s.write("bb"); s.write("ccc"); s.end("dddd"); },
  "three writes, end() later": (s) => {
    s.respond({ ":status": 200 }); s.write("a"); s.write("bb"); s.write("ccc"); setTimeout(() => s.end(), 20);
  },
  "cork, three writes, uncork, end()": (s) => {
    s.respond({ ":status": 200 }); s.cork(); s.write("a"); s.write("bb"); s.write("ccc"); s.uncork(); s.end();
  },
  "cork, writes, end(body)": (s) => { s.respond({ ":status": 200 }); s.cork(); s.write("a"); s.write("bb"); s.end("ccc"); },
  "queued writes past a frame": (s) => {
    s.respond({ ":status": 200 }); s.write("a"); s.write("x".repeat(10000)); s.write("y".repeat(10000)); s.end();
  },
  "compat res.write x3, end()": (s) => null,
  "compat res.end(body)": null,
};

async function serverSide() {
  console.log("--- server responses");
  for (const name of Object.keys(responses)) {
    const server = name === "compat res.write x3, end()"
      ? http2.createServer((req, res) => { res.write("a"); res.write("bb"); res.write("ccc"); res.end(); })
      : responses[name]
        ? http2.createServer().on("stream", (s) => responses[name](s))
        : http2.createServer((req, res) => res.end("compat"));
    const port = await listen(server);
    const sock = net.connect(port, "127.0.0.1");
    // (A reset after the server closes is not what is checked.)
    sock.on("error", () => {});
    const seen = [];
    await new Promise((resolve) => {
      frames(sock, (f) => {
        if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
        const w = word(f);
        if (w && f.id === 1) seen.push(w);
        if (f.type === 0) {
          // (The windows given back at once.)
          sock.write(Buffer.concat([frame(8, 0, 0, Buffer.from([0, 0, 0xff, 0xff])), frame(8, 0, 1, Buffer.from([0, 0, 0xff, 0xff]))]));
        }
        if (f.id === 1 && f.flags & 1) resolve();
      });
      sock.write(Buffer.concat([PREFACE, frame(4, 0, 0, Buffer.alloc(0)), GET]));
    });
    console.log(name + ": " + seen.join(" "));
    sock.destroy();
    await new Promise((resolve) => server.close(resolve));
  }
}

const requests = {
  "GET": (c) => c.request({ ":path": "/" }),
  "endStream: true": (c) => c.request({ ":method": "POST" }, { endStream: true }),
  "end(body)": (c) => c.request({ ":method": "POST" }).end("body"),
  "write, end()": (c) => { const r = c.request({ ":method": "POST" }); r.write("ab"); r.end(); return r; },
  "write, end() later": (c) => { const r = c.request({ ":method": "POST" }); r.write("ab"); setTimeout(() => r.end(), 20); return r; },
  "end()": (c) => c.request({ ":method": "POST" }).end(),
  "three writes, end()": (c) => {
    const r = c.request({ ":method": "POST" }); r.write("a"); r.write("bb"); r.write("ccc"); r.end(); return r;
  },
  "cork, writes, end(body)": (c) => {
    const r = c.request({ ":method": "POST" }); r.cork(); r.write("a"); r.write("bb"); r.end("ccc"); return r;
  },
};

// A raw server answering each request once it has ended.
async function clientSide() {
  console.log("--- client requests");
  for (const name of Object.keys(requests)) {
    const seen = [];
    let done;
    const finished = new Promise((resolve) => { done = resolve; });
    const server = net.createServer((sock) => {
      let preface = false;
      let rest = Buffer.alloc(0);
      sock.once("data", function first(chunk) {
        rest = chunk.subarray(PREFACE.length);
        preface = true;
        sock.write(frame(4, 0, 0, Buffer.alloc(0)));
        sock.unshift(rest);
        frames(sock, (f) => {
          if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
          const w = word(f);
          if (w && f.id === 1) seen.push(w);
          if (f.id === 1 && f.flags & 1) {
            // :status 200, END_STREAM.
            sock.write(frame(1, 5, 1, Buffer.from([0x88])));
            done();
          }
        });
        return preface;
      });
    });
    const port = await listen(server);
    const client = http2.connect("http://127.0.0.1:" + port);
    const req = requests[name](client);
    req.resume();
    await finished;
    await new Promise((resolve) => req.on("close", resolve));
    console.log(name + ": " + seen.join(" "));
    client.destroy();
    await new Promise((resolve) => server.close(resolve));
  }
}

// The frames of a response "hello" under each strategy, `selectPadding`
// given.
async function padding() {
  console.log("--- padding");
  let calls = 0;
  const strategies = [["CALLBACK", http2.constants.PADDING_STRATEGY_CALLBACK], ["ALIGNED", http2.constants.PADDING_STRATEGY_ALIGNED],
    ["3", 3], ["-1", -1], ["2.5", 2.5], ["'2'", "2"], ["none", undefined]];
  console.log("CALLBACK is ALIGNED:", http2.constants.PADDING_STRATEGY_CALLBACK === http2.constants.PADDING_STRATEGY_ALIGNED);
  for (const [label, strategy] of strategies) {
    const server = http2.createServer({ paddingStrategy: strategy, selectPadding: () => { calls++; return 256; } });
    server.on("stream", (stream) => {
      stream.respond({ ":status": 200 });
      stream.end("hello");
    });
    const port = await listen(server);
    const sock = net.connect(port, "127.0.0.1");
    // (A reset after the server closes is not what is checked.)
    sock.on("error", () => {});
    const seen = [];
    await new Promise((resolve) => {
      frames(sock, (f) => {
        if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
        const padLen = f.flags & 8 ? f.payload[0] : -1;
        // (The header block's length varies with the date header.)
        if (f.type === 1) seen.push("HEADERS padded " + ((f.flags & 8) !== 0) + " aligned " + ((9 + f.payload.length) % 8 === 0));
        if (f.type === 0) {
          seen.push("DATA flags " + f.flags + " length " + f.payload.length + " pad " + padLen);
          if (f.flags & 1) resolve();
        }
      });
      sock.write(Buffer.concat([PREFACE, frame(4, 0, 0, Buffer.alloc(0)), GET]));
    });
    console.log("paddingStrategy " + label + ": " + seen.join("; "));
    sock.destroy();
    await new Promise((resolve) => server.close(resolve));
  }
  console.log("selectPadding calls", calls);
  for (const o of [{ selectPadding: 1 }, { selectPadding: "x" }, { paddingStrategy: "x" }, { paddingStrategy: 99 }]) {
    let r;
    try {
      http2.createServer(o).close();
      r = "accepted";
    } catch (e) {
      r = e.code;
    }
    console.log(JSON.stringify(o), r);
  }
}

(async () => {
  await serverSide();
  await clientSide();
  await padding();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
