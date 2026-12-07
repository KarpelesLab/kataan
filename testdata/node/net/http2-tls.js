// node:http2 over TLS (ALPN `h2`) with the test CA in certs/: a secure
// server and client, the compatibility API, `allowHTTP1` serving an https
// (HTTP/1.1) client on the same port, a client without the CA
// (`rejectUnauthorized`), a server that only speaks HTTP/1.1, and
// `respondWithFile`. Prints only what does not depend on ports or timing.
"use strict";
const http2 = require("http2");
const https = require("https");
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
function request(client, headers, body) {
  return new Promise((resolve, reject) => {
    const req = client.request(headers);
    req.on("error", reject);
    req.on("response", (h) => collect(req).then((b) => resolve([h, b.toString()]), reject));
    if (body !== undefined) req.end(body);
  });
}

async function secure() {
  console.log("--- secure server");
  const sessions = [];
  const server = http2.createSecureServer({ key, cert, allowHTTP1: true }, (req, res) => {
    res.setHeader("content-type", "text/plain");
    res.end("v" + req.httpVersion + " " + req.method + " " + req.url + (req.stream ? " stream" : ""));
  });
  server.on("session", (s) => sessions.push(s.alpnProtocol + " " + s.encrypted));
  const port = await listen(server);

  const client = http2.connect("https://localhost:" + port, { ca });
  await new Promise((resolve) => client.once("connect", resolve));
  console.log("client", client.alpnProtocol, client.encrypted, client.socket.alpnProtocol, client.socket.authorized);
  for (const p of ["/a", "/b?x=1"]) {
    const [h, body] = await request(client, { ":path": p });
    console.log(h[":status"], h["content-type"], body);
  }
  const [h2, posted] = await request(client, { ":method": "POST", ":path": "/post" }, "data");
  console.log(h2[":status"], h2["content-type"], posted);
  await new Promise((resolve) => client.close(resolve));

  // An HTTP/1.1 client on the same server (`allowHTTP1`).
  const h1 = await new Promise((resolve, reject) => {
    https.get({ host: "127.0.0.1", port, path: "/h1", ca, servername: "localhost", agent: false }, (res) => {
      collect(res).then((b) => resolve([res.statusCode, res.headers["content-type"], b.toString()]), reject);
    }).on("error", reject);
  });
  console.log("http/1.1", h1.join(" "));

  // A client without the CA fails verification...
  const bad = http2.connect("https://localhost:" + port);
  const badClosed = new Promise((resolve) => bad.on("close", resolve));
  const err = await new Promise((resolve) => bad.on("error", resolve));
  console.log("untrusted", err.code);
  await badClosed;
  // ... unless verification is off.
  const lax = http2.connect("https://localhost:" + port, { rejectUnauthorized: false });
  const [h3, b3] = await request(lax, { ":path": "/lax" });
  console.log("lax", h3[":status"], b3);
  lax.close();
  await new Promise((resolve) => setTimeout(resolve, 50));
  await closeServer(server);
  console.log("sessions", sessions.sort().join(", "));
}

async function http1Only() {
  console.log("--- no allowHTTP1");
  const server = http2.createSecureServer({ key, cert });
  server.on("stream", (s) => { s.respond(); s.end("h2"); });
  const port = await listen(server);
  // A TLS client that offers no ALPN is the server's `unknownProtocol`.
  server.on("unknownProtocol", (socket) => {
    console.log("unknownProtocol", socket.alpnProtocol);
    socket.destroy();
  });
  const reply = await new Promise((resolve, reject) => {
    const s = tls.connect({ port, host: "127.0.0.1", ca, servername: "localhost" }, () => {
      s.write("GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    });
    let got = "";
    s.setEncoding("utf8");
    s.on("data", (d) => (got += d));
    s.on("close", () => resolve(JSON.stringify(got)));
    s.on("error", () => {});
  });
  console.log("http/1.1 client:", reply);
  await closeServer(server);
}

async function files() {
  console.log("--- respondWithFile");
  const server = http2.createSecureServer({ key, cert });
  server.on("stream", (stream, headers) => {
    const p = headers[":path"];
    if (p === "/file") {
      stream.respondWithFile(path.join(dir, "ca-cert.pem"), { "content-type": "application/x-pem-file" });
    } else if (p === "/range") {
      stream.respondWithFile(path.join(dir, "ca-cert.pem"), {}, { offset: 11, length: 16 });
    } else if (p === "/missing") {
      stream.respondWithFile(path.join(dir, "nope.pem"), {}, {
        onError: (e) => { stream.respond({ ":status": 404 }); stream.end(e.code); }
      });
    } else if (p === "/dir") {
      stream.respondWithFile(dir, {}, {
        onError: (e) => { stream.respond({ ":status": 500 }); stream.end(e.code); }
      });
    }
  });
  const port = await listen(server);
  const client = http2.connect("https://localhost:" + port, { ca });
  let [h, body] = await request(client, { ":path": "/file" });
  console.log(h[":status"], h["content-type"], h["content-length"] === String(ca.length), body === ca.toString());
  [h, body] = await request(client, { ":path": "/range" });
  console.log(h[":status"], h["content-length"], JSON.stringify(body));
  [h, body] = await request(client, { ":path": "/missing" });
  console.log(h[":status"], body);
  [h, body] = await request(client, { ":path": "/dir" });
  console.log(h[":status"], body);
  client.close();
  await closeServer(server);
}

(async () => {
  await secure();
  await http1Only();
  await files();
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
