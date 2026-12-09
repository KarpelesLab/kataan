// node:http2 limits: received header lists over `maxHeaderListSize` /
// `maxHeaderListPairs` (refused with ENHANCE_YOUR_CALM), header blocks over
// `maxSendHeaderBlockLength` (`frameError`), `maxSessionMemory` refusing
// new streams (about where Node does) and `maxSessionRejectedStreams`, `peerMaxConcurrentStreams` until the peer's SETTINGS,
// `paddingStrategy` (observed by a hand-written peer on a raw socket), and
// `unknownProtocolTimeout`'s validation. Prints only what does not depend
// on ports or timing.
"use strict";
const http2 = require("http2");
const net = require("net");

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function code(fn) {
  try { fn(); return "no error"; } catch (e) { return e.code + ": " + e.message; }
}

// Each request of `list` in turn on one session; one result word each.
async function probe(serverOptions, clientOptions, list) {
  const server = http2.createServer(serverOptions);
  const serverLog = [];
  server.on("stream", (stream, headers) => {
    stream.on("error", (e) => serverLog.push("server stream error " + e.code + " " + e.message));
    stream.on("frameError", (type, c, id) => serverLog.push("server frameError " + type + " " + c + " " + id));
    const extra = headers["x-resp"] ? { "x-r": "r".repeat(Number(headers["x-resp"])) } : {};
    stream.respond(Object.assign({ ":status": 200 }, extra));
    stream.end();
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port, clientOptions);
  client.on("error", () => {});
  const out = [];
  for (const [label, headers] of list) {
    if (client.closed || client.destroyed) {
      out.push(label + ":session-closed");
      continue;
    }
    out.push(await new Promise((resolve) => {
      let res = label + ":";
      const req = client.request(Object.assign({ ":authority": "localhost" }, headers));
      req.on("frameError", (type, c, id) => { res += "frameError(" + type + "," + c + "," + id + ") "; });
      req.on("response", () => { res += "ok"; });
      req.on("error", (e) => { res += e.code + "(" + req.rstCode + ")"; });
      req.on("close", () => resolve(res));
      req.resume();
    }));
  }
  console.log(out.join(" "));
  serverLog.forEach((l) => console.log(l));
  client.destroy();
  await new Promise((resolve) => server.close(resolve));
}
function pad(n) { return { "x-a": "a".repeat(n) }; }
function fields(n) {
  const h = {};
  for (let i = 0; i < n; i++) h["x-" + i] = "1";
  return h;
}

async function headerLimits() {
  console.log("--- received header lists");
  // 4 request pseudo-headers (49 octets) + x-a, 32 more per field.
  await probe({ settings: { maxHeaderListSize: 1000 } }, {}, [["791", pad(791)], ["792", pad(792)], ["500", pad(500)]]);
  // :status, date, x-r.
  await probe({}, { settings: { maxHeaderListSize: 500 } }, [["350", { "x-resp": "350" }], ["360", { "x-resp": "360" }]]);
  await probe({ maxHeaderListPairs: 10 }, {}, [["10", fields(6)], ["11", fields(7)]]);
  await probe({ maxHeaderListPairs: 2 }, {}, [["4", fields(0)], ["5", fields(1)]]);
  await probe({}, {}, [["128", fields(124)], ["129", fields(125)]]);
  await probe({}, { maxHeaderListPairs: 3 }, [["3", { "x-resp": "1" }]]);
  console.log("--- sent header blocks");
  await probe({}, { maxSendHeaderBlockLength: 200 }, [["58", Object.assign(pad(58), { "x-b": "b" })],
    ["59", Object.assign(pad(59), { "x-b": "b" })], ["after", {}]]);
  await probe({ maxSendHeaderBlockLength: 200 }, {}, [["50", { "x-resp": "50" }], ["150", { "x-resp": "150" }]]);
}

async function sessionMemory() {
  console.log("--- maxSessionMemory");
  const N = 1800;
  const server = http2.createServer({ maxSessionMemory: 1 });
  let accepted = 0;
  server.on("stream", (stream) => {
    accepted++;
    stream.on("error", () => {});
  });
  server.on("sessionError", (e) => console.log("sessionError", e.code));
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  client.on("error", (e) => console.log("client error", e.code));
  const codes = new Map();
  let refused = 0, firstRefused = -1;
  const reqs = [];
  for (let i = 0; i < N; i++) {
    const req = client.request({ ":path": "/" + i }, { endStream: false });
    req.on("error", (e) => {
      if (firstRefused < 0) firstRefused = i;
      refused++;
      const k = e.code + " " + e.message;
      codes.set(k, (codes.get(k) || 0) + 1);
    });
    reqs.push(req);
  }
  // Every stream is either refused or with the server.
  while (accepted + refused < N) await new Promise((resolve) => setTimeout(resolve, 20));
  console.log("accepted some", accepted > 1000, "but not all", accepted < N, "first refused is the first not accepted", firstRefused === accepted);
  // (Node 22 takes 1717 here: each stream and the session itself count
  // what its allocations take, which only approximately carries over.)
  console.log("about as many as Node", Math.abs(accepted - 1717) <= 17);
  for (const [k, v] of codes) console.log("refused:", k, v === N - accepted);
  reqs.forEach((r) => r.close());
  client.destroy();
  await new Promise((resolve) => server.close(resolve));
}

// Past `maxSessionRejectedStreams` refusals (Node refuses two more than
// it), the session fails: GOAWAY INTERNAL_ERROR naming the stream refused
// last.
async function rejectedStreams() {
  console.log("--- maxSessionRejectedStreams");
  const N = 2000, R = 3;
  const server = http2.createServer({ maxSessionMemory: 1, maxSessionRejectedStreams: R });
  let accepted = 0;
  server.on("stream", (stream) => {
    accepted++;
    stream.on("error", () => {});
  });
  const serverLog = [];
  const serverClosed = new Promise((resolve) => server.on("session", (s) => {
    s.on("error", (e) => serverLog.push("server session error " + e.code + " " + e.message));
    s.on("close", resolve);
  }));
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  client.on("error", (e) => console.log("client error", e.code, e.message));
  client.on("goaway", (c, last) => console.log("client goaway", c, "naming the stream refused last", last === 2 * (accepted + R + 3) - 1));
  let calm = 0, errors = 0, closed = 0;
  for (let i = 0; i < N; i++) {
    const req = client.request({ ":path": "/" + i }, { endStream: false });
    req.on("error", (e) => {
      errors++;
      if (req.rstCode === http2.constants.NGHTTP2_ENHANCE_YOUR_CALM) calm++;
    });
    req.on("close", () => closed++);
  }
  while (closed < N) await new Promise((resolve) => setTimeout(resolve, 20));
  await serverClosed;
  console.log("refused with ENHANCE_YOUR_CALM", calm, "every stream failed", errors === N);
  serverLog.forEach((l) => console.log(l));
  await new Promise((resolve) => server.close(resolve));
}

async function peerMaxConcurrent() {
  console.log("--- peerMaxConcurrentStreams");
  const server = http2.createServer({ settings: { maxConcurrentStreams: 2 } });
  const port = await listen(server);
  const a = http2.connect("http://127.0.0.1:" + port, { peerMaxConcurrentStreams: 1 });
  console.log("before connect", a.remoteSettings.maxConcurrentStreams);
  await new Promise((resolve) => a.once("remoteSettings", resolve));
  console.log("after the server's SETTINGS", a.remoteSettings.maxConcurrentStreams);
  a.close();
  const server2 = http2.createServer();
  const port2 = await listen(server2);
  const b = http2.connect("http://127.0.0.1:" + port2, { peerMaxConcurrentStreams: 1 });
  await new Promise((resolve) => b.once("remoteSettings", resolve));
  console.log("a server without the setting", b.remoteSettings.maxConcurrentStreams);
  b.close();
  await new Promise((resolve) => server.close(resolve));
  await new Promise((resolve) => server2.close(resolve));
}

// A raw client reads the frames of a response "hello" from a server with
// each padding strategy.
async function padding() {
  console.log("--- paddingStrategy");
  for (const strategy of [http2.constants.PADDING_STRATEGY_NONE, http2.constants.PADDING_STRATEGY_ALIGNED,
    http2.constants.PADDING_STRATEGY_MAX]) {
    const server = http2.createServer({ paddingStrategy: strategy });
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
      let buf = Buffer.alloc(0);
      sock.on("data", (chunk) => {
        buf = Buffer.concat([buf, chunk]);
        while (buf.length >= 9) {
          const len = buf.readUIntBE(0, 3);
          if (buf.length < 9 + len) break;
          const type = buf[3], flags = buf[4], p = buf.subarray(9, 9 + len);
          buf = buf.subarray(9 + len);
          if (type === 4 && !(flags & 1)) sock.write(Buffer.from([0, 0, 0, 4, 1, 0, 0, 0, 0]));
          const padLen = flags & 8 ? p[0] : -1;
          if (type === 1) {
            // (The block's length varies with the date header.)
            seen.push("HEADERS flags " + flags + " padded " + (padLen >= 0) + " aligned " + ((9 + len) % 8 === 0) +
              (strategy === 2 ? " pad " + padLen : ""));
          }
          if (type === 0) {
            // (Whether END_STREAM comes with the body or in a frame of its
            // own is up to the sender.)
            const body = p.subarray(padLen >= 0 ? 1 : 0, len - Math.max(padLen, 0));
            if (body.length) seen.push("DATA padded " + ((flags & 8) !== 0) + " length " + len + " pad " + padLen + " body " + body);
            if (flags & 1) resolve();
          }
        }
      });
      const h = Buffer.from([0x82, 0x86, 0x84, 0x01, 0x01, 0x78]);
      const headers = Buffer.concat([Buffer.from([0, 0, h.length, 1, 5, 0, 0, 0, 1]), h]);
      sock.write(Buffer.concat([Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"), Buffer.from([0, 0, 0, 4, 0, 0, 0, 0, 0]), headers]));
    });
    console.log("strategy " + strategy + ": " + seen.join("; "));
    sock.destroy();
    await new Promise((resolve) => server.close(resolve));
  }
  console.log(code(() => http2.createServer({ unknownProtocolTimeout: -1 })));
  console.log(code(() => http2.createServer({ unknownProtocolTimeout: "x" })));
}

(async () => {
  await headerLimits();
  await sessionMemory();
  await rejectedStreams();
  await peerMaxConcurrent();
  await padding();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
