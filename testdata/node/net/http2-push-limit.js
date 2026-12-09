// node:http2 server push against the client's SETTINGS_MAX_CONCURRENT_STREAMS:
// a server promises past the limit at once, but the response HEADERS of the
// pushed streams past it wait (their streams stay reserved) until a slot
// frees, as nghttp2 under Node does; a client refuses a promise that would
// take its streams (both ways) past its limit with ENHANCE_YOUR_CALM, as
// Node does. Raw-socket peers on either side. Prints only what does not
// depend on ports or timing.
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
const NAMES = ["DATA", "HEADERS", "PRIORITY", "RST_STREAM", "SETTINGS", "PUSH_PROMISE", "PING", "GOAWAY", "WINDOW_UPDATE"];
function describe(f) {
  let s = NAMES[f.type] + " " + f.id;
  if (f.flags & 1 && (f.type === 0 || f.type === 1)) s += " END_STREAM";
  if (f.type === 5) s += " promised " + f.payload.readUInt32BE(0);
  if (f.type === 3) s += " code " + f.payload.readUInt32BE(0);
  if (f.type === 7) s += " last " + f.payload.readUInt32BE(0) + " code " + f.payload.readUInt32BE(4);
  return s;
}
const PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
const GET = Buffer.from([0x82, 0x86, 0x84, 0x01, 0x01, 0x78]);
const PING = frame(6, 0, 0, Buffer.alloc(8));
function pushState(p) {
  const st = p.state;
  return st.state === undefined ? "closed" : "state " + st.state + " localClose " + st.localClose + " remoteClose " + st.remoteClose;
}

// The server pushes five streams on a raw client's request; the client
// allows 2 concurrent streams. `end`: each push responds and ends at once;
// else each sends one octet and stays open until the client resets the
// first.
async function serverPushes(end) {
  console.log("--- a server pushing 5 past a limit of 2, the pushes " + (end ? "ending at once" : "staying open"));
  const server = http2.createServer();
  const log = [];
  const pushes = [];
  let parent;
  server.on("session", (session) => {
    // The client pings at each step: the states then.
    session.on("ping", () => {
      log.push("at ping: " + pushes.map((p) => p.id + " " + pushState(p)).join(", "));
      if (end && parent) parent.end();
    });
  });
  server.on("stream", (stream) => {
    parent = stream;
    for (let i = 0; i < 5; i++) {
      stream.pushStream({ ":path": "/p" + i }, (err, push) => {
        if (err) { log.push("push " + i + " " + err.code); return; }
        pushes.push(push);
        log.push("push " + i + " id " + push.id + " " + pushState(push));
        push.on("error", (e) => log.push("push " + push.id + " error " + e.code));
        push.on("close", () => log.push("push " + push.id + " close " + push.rstCode));
        push.respond({ ":status": 200 });
        if (end) push.end("x");
        else push.write("x");
      });
    }
    stream.respond({ ":status": 200 });
  });
  const port = await listen(server);
  const sock = net.connect(port, "127.0.0.1");
  // (A reset after the server closes is not what is checked.)
  sock.on("error", () => {});
  const seen = [];
  const closed = new Promise((resolve) => server.once("session", (s) => s.on("close", resolve)));
  await new Promise((resolve) => {
    let data = 0;
    frames(sock, (f) => {
      if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
      if (f.type !== 4 && f.type !== 6 && f.type !== 8) seen.push(describe(f));
      if (f.type === 0 && f.id !== 1) data++;
      if (end) {
        if (data === 5 && f.type === 0) { data++; setTimeout(() => sock.write(PING), 50); }
        if (f.type === 0 && f.id === 1) resolve();
      } else if (data === 2 && f.type === 0) {
        data++;
        sock.write(PING);
      } else if (data === 3 && f.type === 6 && f.flags & 1) {
        // A slot frees: the next pushed stream's response goes out.
        data++;
        sock.write(frame(3, 0, 2, Buffer.from([0, 0, 0, 8])));
      } else if (data === 5 && f.type === 0) {
        data++;
        setTimeout(() => sock.write(PING), 50);
      } else if (data === 6 && f.type === 6 && f.flags & 1) {
        resolve();
      }
    });
    // SETTINGS_MAX_CONCURRENT_STREAMS = 2.
    sock.write(Buffer.concat([PREFACE, frame(4, 0, 0, Buffer.from([0, 3, 0, 0, 0, 2])), frame(1, 5, 1, GET)]));
  });
  sock.destroy();
  await closed;
  seen.forEach((l) => console.log("client got " + l));
  log.forEach((l) => console.log("server: " + l));
  await new Promise((resolve) => server.close(resolve));
}

// A raw server promises five streams on the request of a client allowing
// `max` concurrent streams, then responds on each.
async function clientRefuses(max) {
  console.log("--- a client allowing " + max + " concurrent streams, promised 5");
  const seen = [];
  const server = net.createServer((sock) => {
    let sent = false;
    sock.once("data", (chunk) => {
      sock.write(frame(4, 0, 0, Buffer.alloc(0)));
      sock.unshift(chunk.subarray(PREFACE.length));
      frames(sock, (f) => {
        if (f.type === 4 && !(f.flags & 1)) sock.write(frame(4, 1, 0, Buffer.alloc(0)));
        if (f.type === 3 || f.type === 7) seen.push(describe(f));
        if (f.type === 1 && f.id === 1 && !sent) {
          sent = true;
          const out = [];
          // GET / (http, :authority x) promised.
          const req = Buffer.from([0x82, 0x86, 0x84, 0x41, 0x01, 0x78]);
          for (let i = 0; i < 5; i++) out.push(frame(5, 4, 1, Buffer.concat([Buffer.from([0, 0, 0, 2 + 2 * i]), req])));
          out.push(frame(1, 4, 1, Buffer.from([0x88])));
          for (let i = 0; i < 5; i++) out.push(frame(1, 4, 2 + 2 * i, Buffer.from([0x88])), frame(0, 1, 2 + 2 * i, Buffer.from("x")));
          out.push(frame(0, 1, 1, Buffer.from("done")));
          sock.write(Buffer.concat(out));
        }
      });
    });
  });
  const port = await listen(server);
  const log = [];
  const c = http2.connect("http://127.0.0.1:" + port, { settings: { maxConcurrentStreams: max } });
  c.on("error", (e) => log.push("client error " + e.code));
  c.on("stream", (s, headers) => {
    log.push("pushed " + s.id + " " + headers[":path"]);
    s.on("push", () => log.push("push response on " + s.id));
    s.on("error", (e) => log.push("push " + s.id + " error " + e.code));
    s.on("close", () => log.push("push " + s.id + " close " + s.rstCode));
    s.resume();
  });
  const r = c.request({});
  r.resume();
  await new Promise((resolve) => r.on("close", resolve));
  await new Promise((resolve) => setTimeout(resolve, 50));
  c.close();
  await new Promise((resolve) => c.on("close", resolve));
  await new Promise((resolve) => server.close(resolve));
  log.forEach((l) => console.log("client: " + l));
  seen.forEach((l) => console.log("server got " + l));
}

// Both ends node:http2: the server holds back the responses the client's
// limit does not allow yet, and the client refuses the promises past it.
async function bothEnds() {
  console.log("--- node:http2 on both ends, 6 pushes past a limit of 2");
  const server = http2.createServer();
  const serverLog = [];
  let pushes = 0;
  server.on("stream", (stream) => {
    for (let i = 0; i < 6; i++) {
      stream.pushStream({ ":path": "/p" + i }, (err, push) => {
        if (err) { serverLog.push("push " + i + " " + err.code); pushes++; return; }
        push.on("close", () => { serverLog.push("push " + push.id + " close " + push.rstCode); pushes++; });
        push.respond({ ":status": 200 });
        push.end("push " + i);
      });
    }
    stream.respond({ ":status": 200 });
    stream.end("main");
  });
  const port = await listen(server);
  const c = http2.connect("http://127.0.0.1:" + port, { settings: { maxConcurrentStreams: 2 } });
  const got = [];
  c.on("stream", (s, headers) => {
    let body = "";
    s.setEncoding("utf8");
    s.on("data", (d) => { body += d; });
    s.on("end", () => got.push(s.id + " " + headers[":path"] + "=" + body));
    s.on("error", (e) => got.push(s.id + " " + headers[":path"] + " " + e.code));
  });
  const r = c.request({});
  r.resume();
  await new Promise((resolve) => r.on("close", resolve));
  while (pushes < 6) await new Promise((resolve) => setTimeout(resolve, 10));
  await new Promise((resolve) => setTimeout(resolve, 50));
  console.log("client got " + got.join(", "));
  serverLog.forEach((l) => console.log("server: " + l));
  c.close();
  await new Promise((resolve) => server.close(resolve));
}

(async () => {
  await serverPushes(false);
  await serverPushes(true);
  await clientRefuses(2);
  await clientRefuses(0);
  await bothEnds();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
