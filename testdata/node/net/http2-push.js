// node:http2 server push: `pushStream` (PUSH_PROMISE with defaulted request
// headers, then a response on the pushed stream), `pushAllowed`, the
// client's `stream` / `push` events and the pushed body, nested pushes,
// `enablePush: false`, pushing on a closed stream, a client resetting a
// pushed stream, and the compatibility API's `createPushResponse`. Prints
// only what does not depend on ports or timing.
"use strict";
const http2 = require("http2");

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function code(fn) {
  try { fn(); return "no error"; } catch (e) { return e.code + ": " + e.message; }
}
function collect(stream) {
  return new Promise((resolve) => {
    let body = "";
    stream.setEncoding("utf8");
    stream.on("data", (d) => (body += d));
    stream.on("end", () => resolve(body));
  });
}
// The request headers with the authority's port masked.
function show(h) {
  const o = {};
  for (const k of Object.keys(h).sort()) o[k] = k === ":authority" ? h[k].replace(/:\d+$/, ":PORT") : h[k];
  return JSON.stringify(o);
}

async function basics() {
  console.log("--- push");
  const server = http2.createServer();
  const log = [];
  server.on("stream", (stream, headers) => {
    if (headers[":path"] === "/") {
      console.log("pushAllowed", stream.pushAllowed);
      console.log(code(() => stream.pushStream({ ":path": "/x" })));
      console.log(code(() => stream.pushStream({ ":path": "/x" }, "nope")));
      stream.pushStream({ ":path": "/style.css", "x-push": "1" }, (err, push, pushHeaders, flags) => {
        console.log("push callback", err, push.id, show(pushHeaders), flags, push.pushAllowed);
        console.log("pushed stream", push.constructor.name, push.headersSent, push.readable, show(push.sentHeaders));
        console.log(code(() => push.pushStream({}, () => {})));
        push.on("close", () => log.push("server pushed stream close " + push.rstCode));
        push.respond({ ":status": 200, "content-type": "text/css" });
        push.end("body { color: red }");
      });
      stream.pushStream({ ":path": "/script.js", ":method": "HEAD" }, { endStream: false }, (err, push) => {
        console.log("head push", err, push.id, push.headRequest, push.writableEnded);
        push.respond({ ":status": 200, "content-length": 5 });
      });
      stream.respond({ ":status": 200 });
      stream.end("<html>");
      stream.on("close", () => {
        log.push("after close: pushAllowed " + stream.pushAllowed + " " + code(() => stream.pushStream({}, () => {})));
      });
    }
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  const pushed = [];
  client.on("stream", (push, headers, flags) => {
    const p = new Promise((resolve) => {
      const entry = ["client stream", push.id, show(headers), flags, push.constructor.name];
      push.on("push", (h, f) => entry.push("push event " + h[":status"] + " " + h["content-type"] + " " + f));
      push.on("response", () => entry.push("response event"));
      collect(push).then((body) => entry.push("body " + JSON.stringify(body)));
      push.on("close", () => {
        entry.push("close " + push.rstCode);
        resolve(entry.join(" | "));
      });
    });
    pushed.push(p);
  });
  const req = client.request({ ":path": "/" });
  req.on("push", () => console.log("push event on the request"));
  const body = await collect(req);
  console.log("main body", body);
  await new Promise((resolve) => req.on("close", resolve));
  while (pushed.length < 2) await new Promise((resolve) => setImmediate(resolve));
  for (const line of await Promise.all(pushed)) console.log(line);
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
  log.forEach((l) => console.log(l));
}

async function disabled() {
  console.log("--- enablePush: false");
  const server = http2.createServer();
  server.on("stream", (stream) => {
    console.log("pushAllowed", stream.pushAllowed, stream.session.remoteSettings.enablePush);
    console.log(code(() => stream.pushStream({}, () => {})));
    stream.respond({ ":status": 204 }, { endStream: true });
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port, { settings: { enablePush: false } });
  const req = client.request({ ":path": "/" });
  await new Promise((resolve) => req.on("response", resolve));
  req.resume();
  await new Promise((resolve) => req.on("close", resolve));
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
}

async function cancelled() {
  console.log("--- the client resets a pushed stream");
  const server = http2.createServer();
  let pushClosed;
  const pushClosedP = new Promise((resolve) => (pushClosed = resolve));
  server.on("stream", (stream) => {
    stream.pushStream({ ":path": "/big" }, (err, push) => {
      push.on("error", (e) => console.log("server push error", e.code));
      push.on("close", () => pushClosed(push.rstCode));
      push.respond({ ":status": 200 });
      push.write(Buffer.alloc(1000));
    });
    stream.respond({ ":status": 200 });
    stream.end("main");
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  client.on("stream", (push) => {
    push.on("push", () => push.close(http2.constants.NGHTTP2_CANCEL));
    push.on("close", () => console.log("client push closed", push.rstCode));
  });
  const req = client.request({ ":path": "/" });
  console.log("main", await collect(req));
  console.log("server push closed", await pushClosedP);
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
}

async function compat() {
  console.log("--- createPushResponse");
  const server = http2.createServer((req, res) => {
    if (req.url !== "/") return;
    res.createPushResponse({ ":path": "/pushed.txt" }, (err, pushRes) => {
      console.log("createPushResponse", err, pushRes.constructor.name, pushRes.stream.id);
      pushRes.setHeader("x-pushed", "yes");
      pushRes.end("pushed via compat");
    });
    res.end("index");
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  const got = new Promise((resolve) => {
    client.on("stream", (push, headers) => {
      push.on("push", (h) => {
        collect(push).then((body) => resolve([headers[":path"], h[":status"], h["x-pushed"], body]));
      });
    });
  });
  const req = client.request({ ":path": "/" });
  console.log("index", await collect(req));
  console.log("pushed", (await got).join(" "));
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
}

(async () => {
  await basics();
  await disabled();
  await cancelled();
  await compat();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
