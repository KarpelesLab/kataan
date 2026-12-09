// node:dgram: UDP sockets on 127.0.0.1 with ephemeral ports. Prints only
// what does not depend on ports or timing (recorded from Node 22).
"use strict";
const dgram = require("dgram");
const { once } = require("events");
const log = (...a) => console.log(...a);
const tryLog = (label, f) => {
  try { log(label, "ok", f()); } catch (e) { log(label, e.name, e.code, e.message); }
};
function sock(type) {
  const s = dgram.createSocket(type);
  s.on("error", (e) => log("unexpected error", e.code, e.message));
  return s;
}

async function main() {
  log(Object.keys(dgram).sort().join(","));

  // Argument checks before anything is bound.
  tryLog("bad type", () => dgram.createSocket("udp5"));
  tryLog("no type", () => dgram.createSocket({}));
  tryLog("bad lookup", () => dgram.createSocket({ type: "udp4", lookup: 5 }));
  const u = sock("udp4");
  log("type", u.type, u instanceof dgram.Socket, u instanceof require("events"));
  tryLog("address unbound", () => u.address());
  tryLog("setTTL unbound", () => u.setTTL(1));
  tryLog("setBroadcast unbound", () => u.setBroadcast(true));
  tryLog("remoteAddress", () => u.remoteAddress());
  tryLog("disconnect", () => u.disconnect());
  tryLog("send port 0", () => u.send("x", 0));
  tryLog("send port 70000", () => u.send("x", 70000, "127.0.0.1"));
  tryLog("send no port", () => u.send("x", () => {}));
  tryLog("send bad buffer", () => u.send(5, 1234));
  tryLog("send bad list", () => u.send([1], 1234));
  tryLog("send bad address", () => u.send("e", 1234, 5));
  tryLog("send offset", () => u.send("abc", 4, 1, 1234));
  tryLog("send length", () => u.send(Buffer.from("abc"), 1, 5, 1234));
  tryLog("connect port 0", () => u.connect(0));
  tryLog("membership", () => u.addMembership());
  tryLog("ttl type", () => u.setMulticastTTL("x"));
  tryLog("iface type", () => u.setMulticastInterface(5));
  tryLog("recv buffer", () => u.getRecvBufferSize());
  tryLog("queue", () => [u.getSendQueueSize(), u.getSendQueueCount()]);
  tryLog("ref", () => u.ref() === u && u.unref() === u);
  u.close();
  tryLog("close twice", () => u.close());
  tryLog("send closed", () => u.send("x", 1, "127.0.0.1"));
  tryLog("bind closed", () => u.bind(0));
  await once(u, "close");
  log("closed");

  // A server and its 'listening'; bind twice.
  const server = sock("udp4");
  const order = [];
  server.on("listening", () => order.push("listening event"));
  server.bind(0, "127.0.0.1", () => order.push("bind callback"));
  order.push("bind returned");
  await once(server, "listening");
  log(order.join(", "));
  const port = server.address().port;
  log("server address", server.address().address, server.address().family, typeof port);
  tryLog("bind twice", () => server.bind(0));

  // Messages and rinfo; every form of send.
  const got = [];
  server.on("message", (m, r) => {
    got.push(m.toString());
    if (got.length === 1) log("rinfo", r.address, r.family, r.size, typeof r.port);
  });
  const client = sock("udp4");
  const sent = [];
  const cb = (label) => (err, n) => sent.push(label + ":" + err + ":" + n);
  client.send("plain", port, "127.0.0.1", cb("plain"));
  await once(client, "listening");
  log("client implicit bind", client.address().address);
  client.send(Buffer.from("xxsliceyy"), 2, 5, port, "127.0.0.1", cb("slice"));
  client.send("strslice", 3, 5, port, "127.0.0.1", cb("strslice"));
  client.send(["li", Buffer.from("st"), new Uint8Array([33])], port, "127.0.0.1", cb("list"));
  client.send(new Uint16Array([0x4241]), port, "127.0.0.1", cb("typed"));
  client.send("default address", port, cb("default"));
  client.send("localhost", port, "localhost", cb("localhost"));
  client.send(Buffer.alloc(0), port, "127.0.0.1", cb("empty"));
  while (got.length < 8) await once(server, "message");
  log("got", JSON.stringify(got.sort()));
  log("sent", sent.sort().join(" "));

  // Errors: EMSGSIZE, EADDRINUSE, a lookup failure.
  await new Promise((resolve) => client.send(Buffer.alloc(70000), port, "127.0.0.1", (e) => {
    log("too big", e.code, e.syscall, e.message.replace(String(port), "PORT"), e.address, e.port === port);
    resolve();
  }));
  const busy = dgram.createSocket("udp4");
  busy.on("error", (e) => {
    log("busy", e.code, e.syscall, e.message.replace(String(port), "PORT"), e.address, e.port === port, typeof e.errno);
    busy.close();
  });
  const busyClosed = new Promise((r) => busy.on("close", r));
  busy.bind(port, "127.0.0.1");
  await busyClosed;
  // (A lookup that fails the same way everywhere, with or without DNS.)
  const lookups = [];
  const failing = (host, opts, cb) => {
    if (require("net").isIP(host)) return process.nextTick(cb, null, host, opts);
    lookups.push(host + "/" + opts);
    const e = new Error("getaddrinfo ENOTFOUND " + host);
    e.code = "ENOTFOUND";
    e.syscall = "getaddrinfo";
    e.hostname = host;
    process.nextTick(cb, e);
  };
  const looked = dgram.createSocket({ type: "udp4", lookup: failing });
  looked.on("error", (e) => log("looked error", e.code));
  looked.bind(0, "127.0.0.1");
  await once(looked, "listening");
  await new Promise((resolve) => looked.send("x", port, "nowhere.example", (e) => {
    log("lookup", e.code, e.syscall, e.hostname);
    resolve();
  }));
  looked.close();

  // Options on a bound socket.
  tryLog("setTTL", () => client.setTTL(64));
  tryLog("setTTL 300", () => client.setTTL(300));
  tryLog("setBroadcast", () => client.setBroadcast(true));
  tryLog("setMulticastTTL", () => client.setMulticastTTL(2));
  tryLog("setMulticastTTL 1000", () => client.setMulticastTTL(1000));
  tryLog("setMulticastLoopback", () => client.setMulticastLoopback(false));
  tryLog("setMulticastLoopback 1", () => client.setMulticastLoopback(1));
  tryLog("addMembership unicast", () => client.addMembership("1.2.3.4"));
  tryLog("setMulticastInterface", () => client.setMulticastInterface("127.0.0.1"));

  // Connected sockets.
  const conn = sock("udp4");
  conn.on("message", (m) => log("conn got", m.toString()));
  const events = [];
  conn.on("listening", () => events.push("listening"));
  conn.connect(port, "127.0.0.1", () => events.push("connect callback"));
  tryLog("connect while connecting", () => conn.connect(port));
  await once(conn, "connect");
  log(events.join(", "));
  const ra = conn.remoteAddress();
  log("remote", ra.address, ra.family, ra.port === port, "local", conn.address().address);
  tryLog("connect twice", () => conn.connect(port));
  tryLog("send with port", () => conn.send("x", port, "127.0.0.1"));
  tryLog("send with undefined", () => conn.send("w", undefined, undefined, () => {}));
  const replied = once(conn, "message");
  server.once("message", (m, r) => {
    log("server from conn", m.toString());
    server.send("reply " + m, r.port, r.address);
    // From another socket: the connected one drops it.
    client.send("stranger", r.port, "127.0.0.1");
  });
  await new Promise((resolve) => conn.send(Buffer.from("hello"), 1, 3, (e, n) => { log("conn sent", e, n); resolve(); }));
  await replied;
  conn.disconnect();
  tryLog("remote after disconnect", () => conn.remoteAddress());
  await new Promise((resolve) => conn.send("again", port, "127.0.0.1", (e, n) => { log("unconnected send", e, n); resolve(); }));
  await once(server, "message");

  // An unbound socket's connect binds it; a connect lookup failure goes to
  // its callback.
  const c2 = dgram.createSocket({ type: "udp4", lookup: failing });
  c2.on("error", (e) => log("c2 error", e.code));
  await new Promise((resolve) => c2.connect(port, "nowhere.example", (e) => {
    log("connect lookup", e && e.code);
    resolve();
  }));
  tryLog("connect failed remote", () => c2.remoteAddress());
  log("lookups", lookups.join(" "));
  c2.close();

  // close callbacks and order; the port is free again at once.
  const closing = [];
  client.close(() => closing.push("client"));
  conn.close(() => closing.push("conn"));
  server.close(() => closing.push("server"));
  closing.push("sync");
  await once(server, "close");
  await new Promise((r) => setImmediate(r));
  log("close order", closing.join(", "));
  const again = sock("udp4");
  again.bind(port, "127.0.0.1", () => {
    log("rebound same port", again.address().port === port);
    again.close();
  });
  await once(again, "close");

  // An AbortSignal closes the socket; unref lets the program end.
  const ac = new AbortController();
  const sig = dgram.createSocket({ type: "udp4", signal: ac.signal });
  sig.on("close", () => log("aborted socket closed"));
  sig.bind(0, "127.0.0.1", () => ac.abort());
  await once(sig, "close");

  const idle = sock("udp4");
  idle.bind(0, "127.0.0.1", () => {
    idle.unref();
    log("unref'd: the program ends");
  });
}
main().catch((e) => { log("FAILED", e); process.exitCode = 1; });
