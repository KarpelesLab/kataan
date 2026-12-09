// node:http2 receive-side flow control: a stream's window is given back as
// its reader takes the data, so a stream nobody reads stalls its sender at
// the initial 65535-byte window (the connection window keeps moving), and
// reading resumes the transfer. Observed from a hand-written HTTP/2 peer
// on the other end (a raw socket), which reports what it could send and
// which WINDOW_UPDATEs it got, synchronised with PINGs rather than timers;
// then between two http2 endpoints with a paused download. Prints only
// what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const net = require("net");

const PREFACE = Buffer.from("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
function frame(type, flags, id, payload) {
  payload = payload || Buffer.alloc(0);
  const h = Buffer.alloc(9);
  h.writeUIntBE(payload.length, 0, 3);
  h[3] = type;
  h[4] = flags;
  h.writeUInt32BE(id, 5);
  return Buffer.concat([h, payload]);
}
// A literal header field without indexing (no Huffman coding).
function literal(name, value) {
  return Buffer.concat([Buffer.from([0, name.length]), Buffer.from(name), Buffer.from([value.length]), Buffer.from(value)]);
}
// Calls onFrame(type, flags, id, payload) for each whole frame read.
function frames(onFrame) {
  let buf = Buffer.alloc(0);
  return (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    while (buf.length >= 9) {
      const len = buf.readUIntBE(0, 3);
      if (buf.length < 9 + len) break;
      onFrame(buf[3], buf[4], buf.readUInt32BE(5) & 0x7fffffff, buf.subarray(9, 9 + len));
      buf = buf.subarray(9 + len);
    }
  };
}
const DATA = 0, HEADERS = 1, SETTINGS = 4, PING = 6, WINDOW_UPDATE = 8;
const TOTAL = 300000;

// A raw client uploads TOTAL bytes on stream 1, as fast as the windows
// allow, to a server that does not read the stream until a second request
// asks it to.
async function rawUpload() {
  console.log("--- upload to a stream nobody reads");
  const server = http2.createServer();
  let upload;
  server.on("stream", (stream, headers) => {
    if (headers[":path"] === "/upload") {
      upload = stream;
      return;
    }
    // "/resume": now read the upload.
    console.log("server: buffered", upload.readableLength, "localWindowSize", upload.state.localWindowSize);
    let got = 0;
    upload.on("data", (c) => (got += c.length));
    upload.on("end", () => {
      console.log("server: upload complete", got);
      upload.respond({ ":status": 200 }, { endStream: true });
    });
    stream.respond({ ":status": 204 }, { endStream: true });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const sock = net.connect(server.address().port, "127.0.0.1");
  // (A reset after the server closes is not what is checked.)
  sock.on("error", () => {});
  let sendWindow = 65535, connWindow = 65535, sent = 0, stalled = false;
  const streamUpdates = [];
  let connUpdates = 0;
  const send = () => {
    while (sent < TOTAL) {
      const n = Math.min(16384, sendWindow, connWindow, TOTAL - sent);
      if (n <= 0) {
        if (!stalled) {
          stalled = true;
          sock.write(frame(PING, 0, 0, Buffer.from("stalled!")));
        }
        return;
      }
      sent += n;
      sendWindow -= n;
      connWindow -= n;
      sock.write(frame(DATA, sent === TOTAL ? 1 : 0, 1, Buffer.alloc(n, 7)));
    }
  };
  await new Promise((resolve) => {
    sock.on("data", frames((type, flags, id, p) => {
      if (type === SETTINGS && !(flags & 1)) sock.write(frame(SETTINGS, 1, 0));
      if (type === WINDOW_UPDATE) {
        const n = p.readUInt32BE(0);
        if (id === 0) {
          connWindow += n;
          connUpdates++;
        } else {
          sendWindow += n;
          streamUpdates.push(n);
        }
        send();
      }
      if (type === PING && (flags & 1)) {
        console.log("client: sent before the stream window closed", sent);
        console.log("client: stream window updates while unread", streamUpdates.length ? streamUpdates.join(",") : "none");
        // A second request: the server starts reading the first.
        sock.write(frame(HEADERS, 5, 3, Buffer.concat([Buffer.from([0x82, 0x86]), literal(":path", "/resume"), literal(":authority", "x")])));
      }
      if (type === HEADERS && id === 1) {
        console.log("client: response on the upload, everything sent", sent === TOTAL, "connection window given back", connUpdates > 0);
        resolve();
      }
    }));
    sock.write(Buffer.concat([PREFACE, frame(SETTINGS, 0, 0),
      frame(HEADERS, 4, 1, Buffer.concat([Buffer.from([0x83, 0x86]), literal(":path", "/upload"), literal(":authority", "x")]))]));
    send();
  });
  sock.destroy();
  await new Promise((resolve) => server.close(resolve));
}

// A raw server sends a TOTAL-byte response to an http2 client that does
// not read it until the server PINGs.
async function rawDownload() {
  console.log("--- download nobody reads");
  let report;
  const done = new Promise((resolve) => (report = resolve));
  const server = net.createServer((sock) => {
    let sendWindow = 65535, connWindow = 65535, sent = 0, pinged = false, started = false, preface = 24;
    const streamUpdates = [];
    const send = () => {
      while (sent < TOTAL) {
        const n = Math.min(16384, sendWindow, connWindow, TOTAL - sent);
        if (n <= 0) {
          if (!pinged) {
            pinged = true;
            sock.write(frame(PING, 0, 0, Buffer.from("stalled!")));
          }
          return;
        }
        sent += n;
        sendWindow -= n;
        connWindow -= n;
        sock.write(frame(DATA, sent === TOTAL ? 1 : 0, 1, Buffer.alloc(n, 7)));
      }
    };
    const onFrames = frames((type, flags, id, p) => {
      if (type === SETTINGS && !(flags & 1)) sock.write(frame(SETTINGS, 1, 0));
      if (type === HEADERS && id === 1 && !started) {
        started = true;
        // :status 200
        sock.write(frame(HEADERS, 4, 1, Buffer.from([0x88])));
        send();
      }
      if (type === WINDOW_UPDATE) {
        const n = p.readUInt32BE(0);
        if (id === 0) connWindow += n;
        else {
          sendWindow += n;
          streamUpdates.push(n);
        }
        send();
      }
      if (type === PING && (flags & 1)) {
        console.log("server: sent before the stream window closed", sent);
        console.log("server: stream window updates while unread", streamUpdates.length ? streamUpdates.join(",") : "none");
      }
    });
    sock.on("data", (chunk) => {
      if (preface > 0) {
        const n = Math.min(preface, chunk.length);
        preface -= n;
        chunk = chunk.subarray(n);
      }
      onFrames(chunk);
    });
    sock.on("error", () => {});
    sock.on("close", () => report(sent));
    sock.write(frame(SETTINGS, 0, 0));
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const client = http2.connect("http://127.0.0.1:" + server.address().port);
  const req = client.request({ ":path": "/" });
  req.on("response", (h) => console.log("client: response", h[":status"]));
  await new Promise((resolve) => client.once("ping", resolve));
  console.log("client: buffered", req.readableLength, "localWindowSize", req.state.localWindowSize);
  let got = 0;
  req.on("data", (c) => (got += c.length));
  await new Promise((resolve) => req.on("end", resolve));
  console.log("client: got", got);
  client.close();
  console.log("server: sent in all", await done);
  await new Promise((resolve) => server.close(resolve));
}

// http2 on both ends: a 1 MiB download paused after its first chunk keeps
// the server's stream from finishing until the client resumes.
// (Written with callbacks rather than awaits throughout.)
function pausedDownload() {
  console.log("--- paused download between http2 endpoints");
  const SIZE = 1024 * 1024;
  const server = http2.createServer();
  let download;
  server.on("stream", (stream, headers) => {
    if (headers[":path"] === "/big") {
      download = stream;
      stream.respond({ ":status": 200 });
      stream.end(Buffer.alloc(SIZE, 1));
      return;
    }
    stream.respond({ ":status": 200 });
    stream.end(JSON.stringify({ finished: download.writableFinished, closed: download.closed }));
  });
  return new Promise((done) => server.listen(0, "127.0.0.1", () => {
    const client = http2.connect("http://127.0.0.1:" + server.address().port);
    const req = client.request({ ":path": "/big" });
    let got = 0;
    const status = () => {
      const r = client.request({ ":path": "/status" });
      let body = "";
      r.setEncoding("utf8");
      r.on("data", (d) => (body += d));
      r.on("end", () => {
        const st = JSON.parse(body);
        console.log("while paused: server finished", st.finished, "stream closed", st.closed, "client has it all", got + req.readableLength === SIZE);
        req.on("data", (c) => (got += c.length));
        req.on("end", () => {
          console.log("after resume: got", got);
          client.close(() => server.close(done));
        });
        req.resume();
      });
    };
    req.once("data", (c) => {
      got += c.length;
      req.pause();
      // A few round trips: whatever the window let through has arrived.
      client.ping(() => client.ping(() => client.ping(status)));
    });
  }));
}

(async () => {
  await rawUpload();
  await rawDownload();
  await pausedDownload();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
