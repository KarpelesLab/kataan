// HTTP/2 abuse limits on a server: a peer that floods PINGs without ever
// reading the acknowledgements ends with a flooding error (GOAWAY
// ENHANCE_YOUR_CALM), and one that keeps opening streams and resetting
// them before an answer (the "rapid reset" attack, CVE-2023-44487) is cut
// off, while a well-behaved PING / SETTINGS exchange stays up.
"use strict";
const http2 = require("http2");
const net = require("net");

const PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
const SETTINGS = Buffer.from([0, 0, 0, 4, 0, 0, 0, 0, 0]);
const ping = (i) => { const b = Buffer.from([0, 0, 8, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]); b.writeUInt32BE(i, 13); return b; };
// A GET on stream `id` (HPACK: :method GET, :scheme http, :path /, :authority x).
const h = Buffer.from([0x82, 0x86, 0x84, 0x01, 0x01, 0x78]);
const headers = (id) => { const b = Buffer.concat([Buffer.from([0, 0, h.length, 1, 4, 0, 0, 0, 0]), h]); b.writeUInt32BE(id, 5); return b; };
const rst = (id) => { const b = Buffer.from([0, 0, 4, 3, 0, 0, 0, 0, 0, 0, 0, 0, 8]); b.writeUInt32BE(id, 5); return b; };

// The frames the server sent, reported by type (GOAWAY with its code).
function frames(log, buf) {
  while (buf.length >= 9) {
    const len = buf.readUIntBE(0, 3), type = buf[3];
    if (buf.length < 9 + len) break;
    if (type === 7) log.goaway = buf.readUInt32BE(13);
    if (type === 6) log.pings = (log.pings || 0) + 1;
    buf = buf.subarray(9 + len);
  }
  return buf;
}

async function scenario(name, drive) {
  const server = http2.createServer();
  const events = [];
  server.on("session", (s) => {
    s.on("error", (e) => events.push("session error " + e.code + " " + e.message));
    s.on("close", () => events.push("session close"));
  });
  server.on("stream", (stream) => { stream.on("error", () => {}); setTimeout(() => { if (!stream.destroyed) stream.respond({ ":status": 200 }, { endStream: true }); }, 50); });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const sock = net.connect(server.address().port, "127.0.0.1");
  sock.on("error", () => {});
  await new Promise((r) => sock.on("connect", r));
  const log = {};
  const result = await drive(sock, log);
  sock.destroy();
  await new Promise((r) => setTimeout(r, 50));
  await new Promise((r) => server.close(r));
  console.log(name + ":", result, "|", events.join("; "));
}

(async () => {
  await scenario("pings answered", (sock, log) => new Promise((resolve) => {
    // (Batches of 500, each sent once the last is acknowledged.)
    let buf = Buffer.alloc(0), sent = 0;
    const batch = () => {
      const out = [];
      for (let i = 0; i < 500; i++) out.push(ping(sent++));
      sock.write(Buffer.concat(out));
    };
    sock.on("data", (d) => {
      buf = frames(log, Buffer.concat([buf, d]));
      if (log.pings === 3000) resolve("acks " + log.pings + " goaway " + log.goaway);
      else if (log.pings === sent) batch();
    });
    sock.write(Buffer.concat([PREFACE, SETTINGS]));
    batch();
  }));

  await scenario("ping flood", (sock, log) => new Promise((resolve) => {
    // (Never read: the acknowledgements back up.)
    sock.pause();
    sock.write(Buffer.concat([PREFACE, SETTINGS]));
    let i = 0, done = false;
    sock.on("close", () => { done = true; resolve("closed by server"); });
    const pings = [];
    for (let j = 0; j < 4096; j++) pings.push(ping(j));
    const batch = Buffer.concat(pings);
    const pump = () => {
      while (!done && i < 4000000) {
        i += 4096;
        if (!sock.write(batch)) { sock.once("drain", pump); return; }
      }
      if (!done) setTimeout(() => resolve("still open after " + i + " pings"), 2000);
    };
    pump();
  }));

  await scenario("rapid reset", (sock, log) => new Promise((resolve) => {
    let buf = Buffer.alloc(0), done = false;
    sock.on("data", (d) => { buf = frames(log, Buffer.concat([buf, d])); });
    sock.on("close", () => { if (!done) { done = true; resolve("closed by server, goaway " + log.goaway); } });
    sock.write(Buffer.concat([PREFACE, SETTINGS]));
    let id = 1;
    const pump = () => {
      if (done) return;
      if (id > 20001) { done = true; resolve("still open after " + ((id - 1) / 2) + " resets"); return; }
      const out = [];
      for (let j = 0; j < 100; j++) { out.push(headers(id), rst(id)); id += 2; }
      sock.write(Buffer.concat(out));
      setImmediate(pump);
    };
    pump();
  }));
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
