// node:http2 stream priorities as Node 22 has them: RFC 9113 deprecates the
// RFC 7540 scheme and Node 22's nghttp2 no longer implements it, so the
// `weight` / `parent` / `exclusive` / `silent` options of `request()` and
// `stream.priority()` are validated and then ignored: no PRIORITY frame and
// no priority in HEADERS go out, received ones change nothing and raise no
// 'priority' event, and `stream.state` keeps the default weight. A
// malformed PRIORITY frame or a stream depending on itself still fails the
// session. Prints only what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const net = require("net");

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function code(fn) {
  try {
    const r = fn();
    return "ok" + (r === undefined ? "" : " (" + typeof r + ")");
  } catch (e) {
    return e.name + " " + e.code + ": " + e.message;
  }
}
function frame(type, flags, id, payload) {
  const h = Buffer.alloc(9);
  h.writeUIntBE(payload.length, 0, 3);
  h[3] = type;
  h[4] = flags;
  h.writeUInt32BE(id >>> 0, 5);
  return Buffer.concat([h, payload]);
}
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
// A priority field: dependency, exclusive bit, weight.
function prio(dep, exclusive, weight) {
  const b = Buffer.alloc(5);
  b.writeUInt32BE((dep | (exclusive ? 0x80000000 : 0)) >>> 0, 0);
  b[4] = weight - 1;
  return b;
}
const PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
const GET = Buffer.from([0x82, 0x86, 0x84, 0x01, 0x01, 0x78]);
const NAMES = ["DATA", "HEADERS", "PRIORITY", "RST_STREAM", "SETTINGS", "PUSH_PROMISE", "PING", "GOAWAY", "WINDOW_UPDATE"];
function state(s) {
  const st = s.state;
  return "weight " + st.weight + " sumDependencyWeight " + st.sumDependencyWeight;
}

async function validation() {
  console.log("--- validation");
  const server = http2.createServer();
  server.on("stream", (s) => { s.respond(); s.end(); });
  const port = await listen(server);
  const c = http2.connect("http://127.0.0.1:" + port);
  const opts = [{ weight: "x" }, { weight: 0 }, { weight: 300 }, { weight: 1.5 }, { weight: NaN }, { weight: {} },
    { parent: "x" }, { parent: -1 }, { parent: NaN }, { parent: 1.5 }, { parent: 2 ** 31 }, { parent: -(2 ** 40) },
    { exclusive: 1 }, { exclusive: "x" }, { silent: 1 }, { weight: "x", parent: "x" }, { parent: "x", exclusive: 1 },
    { exclusive: 1, silent: 1 }, { silent: 1, weight: "x" }, { weight: 1, parent: 0, exclusive: true, silent: true }];
  for (const o of opts) {
    console.log("request", JSON.stringify(o), code(() => {
      const r = c.request({}, o);
      r.on("error", () => {});
      r.resume();
      return r;
    }));
  }
  const r = c.request({});
  r.resume();
  console.log("priority while pending", code(() => r.priority({ weight: 5 })), r.pending);
  console.log("priority while pending, bad", code(() => r.priority({ weight: "5" })));
  await new Promise((resolve) => r.on("ready", resolve));
  for (const o of [undefined, null, 1, "x", [], {}, ...opts, { parent: r.id }]) {
    console.log("priority", JSON.stringify(o), code(() => r.priority(o)));
  }
  await new Promise((resolve) => r.on("close", resolve));
  console.log("priority after close", code(() => r.priority({})));
  c.close();
  await new Promise((resolve) => server.close(resolve));
}

// A client using every priority option, seen by a raw server.
async function clientFrames() {
  console.log("--- sent by a client");
  const seen = [];
  let streams = 0;
  let both;
  const done = new Promise((resolve) => { both = resolve; });
  const server = net.createServer((sock) => {
    sock.once("data", (chunk) => {
      sock.write(frame(4, 0, 0, Buffer.alloc(0)));
      sock.unshift(chunk.subarray(PREFACE.length));
      frames(sock, (f) => {
        if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
        if (f.type === 4) return;
        seen.push(NAMES[f.type] + " " + f.id + " flags " + f.flags);
        if (f.type === 1 && ++streams === 2) {
          // The client's priority() calls come after both requests are out.
          setTimeout(() => {
            sock.write(Buffer.concat([frame(1, 5, 1, Buffer.from([0x88])), frame(1, 5, 3, Buffer.from([0x88]))]));
            both();
          }, 50);
        }
      });
    });
  });
  const port = await listen(server);
  const c = http2.connect("http://127.0.0.1:" + port);
  const a = c.request({ ":path": "/a" }, { weight: 32 });
  const b = c.request({ ":path": "/b" }, { parent: 1, weight: 100, exclusive: true });
  await new Promise((resolve) => b.on("ready", resolve));
  b.priority({ weight: 50, parent: 0, exclusive: false, silent: false });
  a.priority({ weight: 7, silent: true });
  b.priority({ parent: 1, exclusive: true });
  a.resume();
  b.resume();
  await new Promise((resolve) => setTimeout(resolve, 20));
  console.log("a", state(a), "b", state(b));
  await done;
  await Promise.all([a, b].map((s) => new Promise((resolve) => s.on("close", resolve))));
  seen.forEach((l) => console.log(l));
  c.close();
  await new Promise((resolve) => server.close(resolve));
}

// What a server makes of priorities a raw client sends: `frames` after
// the preface and SETTINGS, then a request on stream 31 to see the session
// still answer.
async function received(label, list) {
  const server = http2.createServer();
  const events = [];
  server.on("priority", () => events.push("server priority"));
  server.on("session", (session) => {
    session.on("priority", () => events.push("session priority"));
    session.on("error", (e) => events.push("session error " + e.code + " " + e.message));
  });
  server.on("stream", (stream) => {
    stream.on("priority", () => events.push("stream priority"));
    events.push("stream " + stream.id + " " + state(stream));
    stream.respond({ ":status": 200 });
    stream.end();
  });
  const port = await listen(server);
  const sock = net.connect(port, "127.0.0.1");
  // (A reset after the server closes is not what is checked.)
  sock.on("error", () => {});
  const seen = [];
  await new Promise((resolve) => {
    frames(sock, (f) => {
      if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
      if (f.type === 1) seen.push("HEADERS " + f.id);
      if (f.type === 3) seen.push("RST_STREAM " + f.id + " code " + f.payload.readUInt32BE(0));
      if (f.type === 7) {
        seen.push("GOAWAY last " + f.payload.readUInt32BE(0) + " code " + f.payload.readUInt32BE(4));
        resolve();
      }
      if (f.type === 1 && f.id === 31) resolve();
    });
    sock.write(Buffer.concat([PREFACE, frame(4, 0, 0, Buffer.alloc(0)), ...list, frame(1, 5, 31, GET)]));
  });
  // (Anything that would follow.)
  await new Promise((resolve) => setTimeout(resolve, 50));
  console.log(label + ": " + seen.join(", "));
  // (Only the session errors Node reports: a malformed frame closes the
  // session with no 'error' there.)
  events.filter((e) => !/^session error .*length/.test(e)).forEach((e) => console.log("  " + e));
  sock.destroy();
  // (Not waiting for the sessions a GOAWAY ended: Node's may never close.)
  server.close();
}

async function serverSide() {
  console.log("--- received by a server");
  await received("HEADERS with a priority", [frame(1, 0x25, 1, Buffer.concat([prio(0, true, 32), GET]))]);
  await received("PRIORITY frames", [frame(1, 0x05, 1, GET), frame(2, 0, 0, prio(1, false, 9)), frame(2, 0, 3, prio(1, true, 100)),
    frame(2, 0, 1, prio(0, false, 200)), frame(2, 0, 1, prio(1, false, 9)), frame(2, 0, 9, prio(31, true, 1))]);
  await received("PRIORITY before its stream", [frame(2, 0, 31, prio(0, false, 64))]);
  await received("PRIORITY of 4 octets", [frame(2, 0, 1, Buffer.alloc(4))]);
  await received("PRIORITY of 6 octets", [frame(2, 0, 3, Buffer.alloc(6))]);
  await received("HEADERS depending on themselves", [frame(1, 0x25, 1, Buffer.concat([prio(1, false, 16), GET]))]);
}

(async () => {
  await validation();
  await clientFrames();
  await serverSide();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
