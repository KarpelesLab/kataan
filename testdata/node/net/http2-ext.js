// node:http2 extensions and guards: ALTSVC frames (`session.altsvc()`, the
// client's `altsvc` event, argument validation), ORIGIN frames over TLS
// (`session.origin()`, the `origins` server option, the client's `origin`
// event and `originSet`; ignored over h2c), `session.socket` as Node's
// guarding proxy (and the compatibility API's), and custom SETTINGS
// parameters (`customSettings`, `remoteCustomSettings`). Uses the test CA in
// certs/. Prints only what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const net = require("net");
const tls = require("tls");
const fs = require("fs");
const path = require("path");

const dir = path.join(__dirname, "certs");
const key = fs.readFileSync(path.join(dir, "key.pem"));
const cert = fs.readFileSync(path.join(dir, "cert.pem"));
const ca = fs.readFileSync(path.join(dir, "ca-cert.pem"));

function listen(server) {
  return new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));
}
function code(fn) {
  try { fn(); return "no error"; } catch (e) { return e.code + ": " + e.message; }
}
function mask(s) {
  return String(s).replace(/:\d{4,5}\b/g, ":PORT");
}
function get(client, path) {
  return new Promise((resolve) => {
    const req = client.request({ ":path": path });
    req.resume();
    req.on("close", resolve);
  });
}

async function altsvc() {
  console.log("--- altsvc");
  const server = http2.createServer();
  const serverLog = [];
  server.on("session", (s) => {
    serverLog.push(code(() => s.altsvc('h2=":8000"', "https://example.org:8111/path")));
    serverLog.push(code(() => s.altsvc('h2=":8000"', new URL("https://example.com"))));
    serverLog.push(code(() => s.altsvc('h2=":8000"', { origin: "https://x.org" })));
    serverLog.push(code(() => s.altsvc('h2=":8000"', "foo")));
    serverLog.push(code(() => s.altsvc('h2=":8000"', 0)));
    serverLog.push(code(() => s.altsvc('h2=":8000"', 1.5)));
    serverLog.push(code(() => s.altsvc('h2=":8000"', {})));
    serverLog.push(code(() => s.altsvc('h2=":8000"', { origin: "" })));
    serverLog.push(code(() => s.altsvc(1, "https://a.org")));
    serverLog.push(code(() => s.altsvc("a\nb", "https://a.org")));
    serverLog.push(code(() => s.altsvc("x".repeat(20000), "https://a.org")));
    // (ORIGIN frames mean nothing over h2c: the client ignores them.)
    serverLog.push(code(() => s.origin("https://c.example")));
  });
  server.on("stream", (stream) => {
    stream.session.altsvc('h2=":9000"; ma=60', stream.id);
    stream.respond({ ":status": 200 });
    stream.end("ok");
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  console.log("client has altsvc()", typeof client.altsvc, "originSet", client.originSet);
  const events = [];
  client.on("altsvc", (alt, origin, id) => events.push([alt, origin, id].join(" | ")));
  client.on("origin", (o) => events.push("origin " + o));
  await get(client, "/");
  await new Promise((resolve) => client.ping(resolve));
  serverLog.forEach((l) => console.log(l));
  events.forEach((e) => console.log("altsvc event", e));
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
}

async function origin() {
  console.log("--- origin");
  const server = http2.createSecureServer({ key, cert, origins: ["https://a.example", "https://b.example:8443"] });
  const serverLog = [];
  server.on("session", (s) => {
    serverLog.push(code(() => s.origin("https://c.example", new URL("https://d.example:444/x"), { origin: "https://e.example" })));
    serverLog.push(code(() => s.origin("foo")));
    serverLog.push(code(() => s.origin(1)));
    serverLog.push(code(() => s.origin()));
    serverLog.push(code(() => s.origin("https://" + "x".repeat(20000) + ".com")));
  });
  server.on("stream", (stream) => {
    stream.respond({ ":status": stream.headers === undefined ? 200 : 200 });
    stream.end();
  });
  const port = await listen(server);
  const client = http2.connect("https://localhost:" + port, { ca });
  console.log("originSet while connecting", client.originSet);
  const events = [];
  client.on("origin", (o) => events.push(JSON.stringify(o) + " -> " + mask(JSON.stringify(client.originSet))));
  await new Promise((resolve) => client.on("connect", resolve));
  console.log("originSet on connect", mask(JSON.stringify(client.originSet)));
  await get(client, "/");
  await new Promise((resolve) => client.ping(resolve));
  serverLog.forEach((l) => console.log(l));
  events.forEach((e) => console.log("origin event", e));
  await new Promise((resolve) => client.close(resolve));
  console.log("originSet after close", client.originSet);
  await new Promise((resolve) => server.close(resolve));
}

async function socketProxy() {
  console.log("--- session.socket");
  const server = http2.createServer();
  server.on("stream", (stream) => {
    const s = stream.session.socket;
    console.log("server proxy", s === stream.session.socket, s instanceof net.Socket, typeof s.remotePort);
    stream.respond({ ":status": 200 });
    stream.end("ok");
  });
  server.on("request", (req, res) => {
    const s = req.socket;
    console.log("compat socket", s === res.socket, s === req.stream.session.socket, s === req.connection, s instanceof net.Socket,
      typeof s.remotePort, s.readable, s.destroyed);
    for (const m of ["write", "read", "pause", "resume", "end", "destroy", "emit", "on", "once", "setTimeout"]) {
      console.log(" compat", m, code(() => typeof s[m]));
    }
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port);
  const s = client.socket;
  console.log("while connecting", s instanceof net.Socket, typeof s.remotePort, Object.getPrototypeOf(s) === net.Socket.prototype);
  for (const m of ["destroy", "emit", "end", "pause", "read", "resume", "write", "setEncoding", "setKeepAlive", "setNoDelay",
    "setTimeout", "ref", "unref", "on", "address"]) {
    console.log(m, code(() => typeof s[m]));
  }
  console.log("set write", code(() => { s.write = 1; }));
  console.log("set foo", code(() => { s.foo = 1; }), client.socket.foo);
  console.log("setTimeout returns the session", code(() => { if (s.setTimeout(0) !== client) throw new Error("not the session"); }));
  console.log("in", "write" in s, "destroyed" in s);
  await new Promise((resolve) => client.on("connect", resolve));
  console.log("after connect", typeof s.remotePort, s.remoteAddress, s.remotePort === s.address().port ? "same" : "other");
  await get(client, "/");
  await new Promise((resolve) => client.close(resolve));
  console.log("after close", code(() => s.remotePort), client.socket, code(() => Object.getPrototypeOf(s)));
  await new Promise((resolve) => server.close(resolve));
}

async function customSettings() {
  console.log("--- custom settings");
  console.log(http2.getPackedSettings({ customSettings: { 100: 7 } }).toString("hex"));
  console.log(http2.getPackedSettings({ enablePush: false, customSettings: { 1000: 1, 2000: 2 } }).toString("hex"));
  console.log(JSON.stringify(http2.getUnpackedSettings(Buffer.from("0064000000070009000000010001000000ff", "hex"))));
  console.log(code(() => http2.getPackedSettings({ customSettings: 5 })));
  console.log(code(() => http2.getPackedSettings({ customSettings: { 70000: 1 } })));
  console.log(code(() => http2.getPackedSettings({ customSettings: { 7: -1 } })));
  const eleven = {};
  for (let i = 1; i <= 11; i++) eleven[1000 + i] = i;
  console.log(code(() => http2.getPackedSettings({ customSettings: eleven })));
  console.log(code(() => http2.connect("http://localhost:1", { remoteCustomSettings: 5 })));
  console.log(code(() => http2.connect("http://localhost:1", { remoteCustomSettings: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11] })));
  console.log(code(() => http2.createServer({ remoteCustomSettings: "x" })));

  const server = http2.createServer({ settings: { customSettings: { 100: 7, 200: 9 } }, remoteCustomSettings: [300, 301] });
  const serverSaw = new Promise((resolve) => {
    server.on("session", (s) => s.once("remoteSettings", (rs) => resolve(JSON.stringify(rs.customSettings))));
  });
  const port = await listen(server);
  const client = http2.connect("http://127.0.0.1:" + port, {
    settings: { customSettings: { 300: 5, 301: 9, 302: 1 } },
    remoteCustomSettings: [100, 200],
  });
  const remote = await new Promise((resolve) => client.once("remoteSettings", resolve));
  console.log("client sees", JSON.stringify(remote.customSettings));
  console.log("server sees", await serverSaw);
  if (client.pendingSettingsAck) await new Promise((resolve) => client.once("localSettings", resolve));
  console.log("client local", JSON.stringify(client.localSettings.customSettings));
  await new Promise((resolve) => client.settings({ customSettings: { 1234: 5 } }, resolve));
  console.log("client local after settings()", JSON.stringify(client.localSettings.customSettings));
  await new Promise((resolve) => client.close(resolve));
  await new Promise((resolve) => server.close(resolve));
}

(async () => {
  await altsvc();
  await origin();
  await socketProxy();
  await customSettings();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
