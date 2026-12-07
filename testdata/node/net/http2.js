// node:http2 over cleartext (h2c, prior knowledge): the core stream API both
// ways, request / response bodies with flow control, trailers, concurrency,
// resets and their error codes, PING / SETTINGS / GOAWAY, the
// compatibility request / response, and the module's helpers. Prints only
// what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const { constants } = http2;

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function closeServer(server) {
  return new Promise((resolve) => server.close(() => resolve()));
}
function collect(stream) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    stream.on("data", (c) => chunks.push(typeof c === "string" ? Buffer.from(c) : c));
    stream.on("end", () => resolve(Buffer.concat(chunks)));
    stream.on("error", reject);
  });
}
function code(fn) {
  try { fn(); return "no error"; } catch (e) { return e.code + ": " + e.message; }
}
function pick(h, names) {
  const o = {};
  for (const n of names) o[n] = h[n];
  return JSON.stringify(o);
}

async function helpers() {
  console.log("--- helpers");
  console.log(Object.keys(http2).sort().join(","));
  console.log(JSON.stringify(http2.getDefaultSettings()));
  console.log(Object.getPrototypeOf(http2.getDefaultSettings()));
  console.log(Object.keys(constants).length, constants.NGHTTP2_CANCEL, constants.HTTP2_HEADER_CONTENT_TYPE,
    constants.HTTP2_METHOD_VERSION_CONTROL, constants.HTTP_STATUS_TEAPOT, constants.NGHTTP2_ERR_FRAME_SIZE_ERROR);
  const packed = http2.getPackedSettings({ enablePush: false, maxFrameSize: 20000, headerTableSize: 100, maxHeaderListSize: 5 });
  console.log(packed.toString("hex"));
  console.log(JSON.stringify(http2.getUnpackedSettings(packed)));
  console.log(http2.getPackedSettings().length);
  console.log(code(() => http2.getPackedSettings({ maxFrameSize: 1 })));
  console.log(code(() => http2.getPackedSettings({ enablePush: 1 })));
  console.log(code(() => http2.getUnpackedSettings(Buffer.alloc(5))));
  console.log(String(http2.sensitiveHeaders), typeof http2.sensitiveHeaders);
}

async function coreApi() {
  console.log("--- core stream API");
  const server = http2.createServer();
  const log = [];
  server.on("session", (session) => {
    log.push("session " + session.type + " " + session.alpnProtocol + " " + session.encrypted);
  });
  server.on("stream", (stream, headers, flags, raw) => {
    const path = headers[":path"];
    if (path === "/hello") {
      console.log("server got", pick(headers, [":method", ":scheme", ":path", "x-dup", "cookie"]), flags,
        raw.length, stream.id, stream.headersSent, stream.pending, stream.endAfterHeaders);
      stream.respond({ ":status": 200, "content-type": "text/plain", "set-cookie": ["a=1", "b=2"], "x-multi": ["1", "2"] });
      console.log("after respond", stream.headersSent, stream.sentHeaders[":status"], typeof stream.sentHeaders.date);
      console.log(code(() => stream.respond({})));
      stream.end("hello world");
    } else if (path === "/echo") {
      stream.respond({ ":status": 201 });
      collect(stream).then((body) => {
        stream.end("got " + body.length + " bytes, sum " + body.reduce((a, b) => (a + b) % 65536, 0));
      });
    } else if (path === "/trailers") {
      stream.respond({ ":status": 200 }, { waitForTrailers: true });
      stream.on("wantTrailers", () => {
        console.log(code(() => stream.sendTrailers({ ":status": 200 })));
        stream.sendTrailers({ "x-checksum": "abc", "x-count": 3 });
      });
      stream.write("a");
      stream.write("b");
      stream.end("c");
    } else if (path === "/big") {
      stream.respond({ ":status": 200 });
      const chunk = Buffer.alloc(64 * 1024, 7);
      let n = 0;
      const pump = () => {
        while (n < 32) {
          n++;
          if (n === 32) { stream.end(chunk); return; }
          if (!stream.write(chunk)) { stream.once("drain", pump); return; }
        }
      };
      pump();
    } else if (path === "/head") {
      console.log("HEAD writableEnded", stream.writableEnded, stream.headRequest);
      stream.respond({ ":status": 200, "content-length": 10 });
    } else if (path === "/nocontent") {
      stream.respond({ ":status": 204 });
      console.log("204 ended", stream.writableEnded);
    } else if (path === "/bad") {
      console.log(code(() => stream.respond({ connection: "close" })));
      console.log(code(() => stream.respond({ ":status": 99 })));
      console.log(code(() => stream.respond({ ":method": "GET" })));
      console.log(code(() => stream.respond({ "content-type": ["a", "b"] })));
      console.log(code(() => stream.additionalHeaders({ ":status": 200 })));
      stream.additionalHeaders({ ":status": 103, link: "</x>; rel=preload" });
      stream.respond({ ":status": 404 });
      stream.end();
    } else if (path === "/reset") {
      stream.on("aborted", () => log.push("server stream aborted"));
      stream.on("error", (e) => log.push("server stream error " + e.code));
      stream.on("close", () => log.push("server stream close " + stream.rstCode));
    } else if (path === "/refuse") {
      stream.on("error", (e) => log.push("refused server side " + e.code));
      stream.close(constants.NGHTTP2_REFUSED_STREAM);
    } else if (path === "/many") {
      stream.respond({ ":status": 200 });
      stream.end(headers["x-n"]);
    }
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  await new Promise((resolve) => client.once("connect", resolve));
  console.log("client", client.type, client.alpnProtocol, client.encrypted, client.connecting, client.closed);

  // A GET with duplicate request headers.
  let req = client.request({ ":path": "/hello", "x-dup": ["1", "2"], cookie: ["a=1", "b=2"] });
  console.log("request pending", typeof req.id, req.headersSent, req.sentHeaders[":authority"] === "127.0.0.1:" + port);
  const reqClosed = new Promise((resolve) => req.on("close", resolve));
  let resp = await new Promise((resolve) => req.on("response", (h, flags) => resolve([h, flags])));
  console.log("response", pick(resp[0], [":status", "content-type", "set-cookie", "x-multi"]), resp[1]);
  console.log("date present", typeof resp[0].date);
  console.log("body", (await collect(req)).toString());
  await reqClosed;
  console.log("closed", req.closed, req.destroyed, req.rstCode);

  // A POST echoing a 300 KB body (more than the 64 KB windows).
  req = client.request({ ":method": "POST", ":path": "/echo" });
  const big = Buffer.alloc(300 * 1024);
  for (let i = 0; i < big.length; i++) big[i] = i & 255;
  req.end(big);
  resp = await new Promise((resolve) => req.on("response", resolve));
  console.log("echo status", resp[":status"], (await collect(req)).toString());

  // Trailers after a body.
  req = client.request({ ":path": "/trailers" });
  req.on("trailers", (t, flags) => console.log("trailers", pick(t, ["x-checksum", "x-count"]), flags));
  await new Promise((resolve) => req.on("response", resolve));
  console.log("trailer body", (await collect(req)).toString());

  // A 2 MB download, paused half-way.
  req = client.request({ ":path": "/big" });
  let got = 0;
  let paused = false;
  await new Promise((resolve) => {
    req.on("data", (c) => {
      got += c.length;
      if (!paused && got > 1024 * 1024) {
        paused = true;
        req.pause();
        setTimeout(() => req.resume(), 20);
      }
    });
    req.on("end", resolve);
  });
  console.log("big", got, paused);

  // HEAD and 204: no body.
  req = client.request({ ":method": "HEAD", ":path": "/head" });
  resp = await new Promise((resolve) => req.on("response", (h, f) => resolve([h, f])));
  console.log("head", resp[0][":status"], resp[0]["content-length"], resp[1], req.endAfterHeaders, (await collect(req)).length);
  req = client.request({ ":path": "/nocontent" });
  resp = await new Promise((resolve) => req.on("response", resolve));
  console.log("nocontent", resp[":status"], (await collect(req)).length);

  // Validation errors, an informational response, then a 404.
  req = client.request({ ":path": "/bad" });
  req.on("headers", (h) => console.log("informational", h[":status"], h.link));
  resp = await new Promise((resolve) => req.on("response", resolve));
  console.log("bad", resp[":status"], (await collect(req)).length);

  // The client resets a stream: the server sees `aborted` and the code.
  req = client.request({ ":method": "POST", ":path": "/reset" });
  req.write("partial");
  await new Promise((resolve) => setTimeout(resolve, 50));
  await new Promise((resolve) => {
    req.on("close", resolve);
    req.close(constants.NGHTTP2_CANCEL);
  });
  console.log("client reset", req.rstCode, req.aborted);
  await new Promise((resolve) => setTimeout(resolve, 50));

  // The server refuses a stream: the client gets ERR_HTTP2_STREAM_ERROR.
  req = client.request({ ":path": "/refuse" });
  const err = await new Promise((resolve) => {
    req.on("error", resolve);
    req.on("response", () => resolve(null));
  });
  console.log("refused", err && err.code, err && err.message, req.rstCode);

  // Request validation on the client.
  console.log(code(() => client.request({ ":foo": "x" })));
  console.log(code(() => client.request({ connection: "close" })));
  console.log(code(() => client.request({ ":method": "CONNECT" })));

  // 20 concurrent streams on one session.
  const results = await Promise.all(Array.from({ length: 20 }, (_, i) => {
    const r = client.request({ ":path": "/many", "x-n": String(i) });
    return collect(r).then((b) => b.toString());
  }));
  console.log("many", results.join(","));

  // PING with a payload, and a SETTINGS change.
  const ping = await new Promise((resolve) => {
    client.ping(Buffer.from("12345678"), (e, duration, payload) => resolve([e, typeof duration, payload.toString()]));
  });
  console.log("ping", ping[0], ping[1], ping[2]);
  console.log(code(() => client.ping(Buffer.from("123"), () => {})));
  const settings = await new Promise((resolve) => {
    client.settings({ initialWindowSize: 100000 }, (e, s) => resolve([e, s.initialWindowSize]));
    console.log("pendingSettingsAck", client.pendingSettingsAck);
  });
  console.log("settings ack", settings[0], settings[1], client.localSettings.initialWindowSize);
  console.log("remote", client.remoteSettings.maxConcurrentStreams, client.remoteSettings.enablePush);
  const state = client.state;
  console.log("state keys", Object.keys(state).join(","));
  console.log(code(() => client.settings({ maxFrameSize: 10 })));

  // Graceful close: the server sees the session's close.
  await new Promise((resolve) => client.close(resolve));
  console.log("client after close", client.closed, client.destroyed);
  console.log(code(() => client.request({})));
  await new Promise((resolve) => setTimeout(resolve, 50));
  await closeServer(server);
  log.sort().forEach((l) => console.log(l));
}

async function goaway() {
  console.log("--- goaway");
  const server = http2.createServer();
  let serverSession;
  server.on("session", (s) => (serverSession = s));
  server.on("stream", (stream) => {
    stream.session.goaway(constants.NGHTTP2_NO_ERROR, stream.id, Buffer.from("bye"));
    stream.respond({ ":status": 200 });
    stream.end("last");
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  const gone = new Promise((resolve) => client.once("goaway", (c, last, data) => resolve([c, last, data.toString()])));
  const closed = new Promise((resolve) => client.on("close", resolve));
  const req = client.request({ ":path": "/" });
  const body = await collect(req);
  const g = await gone;
  console.log("goaway", g.join(" "), body.toString());
  console.log("client closing after goaway", client.closed);
  client.destroy();
  serverSession.destroy();
  await closed;
  console.log("client closed", client.closed, client.destroyed);
  await closeServer(server);

  // A GOAWAY with an error code destroys the session with an error.
  const server2 = http2.createServer();
  let session2;
  server2.on("session", (session) => {
    session2 = session;
    session.on("error", () => {});
    setTimeout(() => session.goaway(constants.NGHTTP2_ENHANCE_YOUR_CALM), 10);
  });
  const port2 = await listen(server2);
  const client2 = http2.connect("http://127.0.0.1:" + port2);
  const e = await new Promise((resolve) => client2.on("error", resolve));
  console.log("goaway error", e.code, e.message, client2.destroyed);
  session2.destroy();
  await closeServer(server2);
}

async function compat() {
  console.log("--- compatibility API");
  const after = [];
  let resClosed;
  const resClosedP = new Promise((resolve) => (resClosed = resolve));
  const server = http2.createServer((req, res) => {
    if (req.url === "/simple") {
      res.end("hi");
      return;
    }
    console.log("req", req.method, req.url, req.httpVersion, req.authority === req.headers[":authority"], req.scheme, req.headers["x-a"]);
    console.log("rawHeaders", req.rawHeaders.filter((x, i) => i % 2 === 0 && x[0] !== ":").join(","));
    let body = "";
    req.setEncoding("utf8");
    req.on("data", (d) => (body += d));
    req.on("end", () => {
      res.setHeader("Content-Type", "application/json");
      res.setHeader("X-List", ["a", "b"]);
      console.log("getHeader", res.getHeader("content-type"), res.hasHeader("x-list"), res.getHeaderNames().join(","));
      res.removeHeader("x-list");
      console.log(code(() => res.setHeader(":status", "1")));
      res.statusCode = 202;
      console.log(code(() => { res.statusCode = 99; }));
      res.addTrailers({ "x-trailer": "t" });
      res.writeHead(202, { "x-extra": "1" });
      console.log("headersSent", res.headersSent);
      console.log(code(() => res.setHeader("x-late", "1")));
      res.write(JSON.stringify({ got: body }));
      res.end(() => after.push("res end callback"));
    });
    res.on("finish", () => after.push("res finish"));
    res.on("close", () => { after.push("res close"); resClosed(); });
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  let req = client.request({ ":path": "/simple" });
  let resp = await new Promise((resolve) => req.on("response", resolve));
  console.log("simple", resp[":status"], (await collect(req)).toString());
  req = client.request({ ":method": "PUT", ":path": "/data?q=1", "x-a": "b" });
  let compatTrailers;
  req.on("trailers", (t) => (compatTrailers = t["x-trailer"]));
  req.end("payload");
  resp = await new Promise((resolve) => req.on("response", resolve));
  console.log("compat", resp[":status"], resp["content-type"], resp["x-extra"], resp["x-list"]);
  console.log("compat body", (await collect(req)).toString());
  console.log("compat trailers", compatTrailers);
  await resClosedP;
  after.forEach((l) => console.log(l));
  client.close();
  await closeServer(server);
}

(async () => {
  await helpers();
  await coreApi();
  await goaway();
  await compat();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
