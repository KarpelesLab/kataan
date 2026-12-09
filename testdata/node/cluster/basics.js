// node:cluster: the primary / worker API and the events of a worker's
// life (online, messages, disconnect, exit, kill), and a worker's listen
// error. Only the primary prints (recorded from Node 22).
"use strict";
const cluster = require("cluster");
const net = require("net");

if (cluster.isPrimary) {
  const log = (...a) => console.log(...a);
  log("primary", cluster.isPrimary, cluster.isMaster, cluster.isWorker, cluster.worker);
  log("keys", Object.keys(cluster).sort().join(","));
  log("policy", cluster.schedulingPolicy === cluster.SCHED_RR, cluster.SCHED_NONE, cluster.SCHED_RR);
  log("settings before", JSON.stringify(cluster.settings));
  let setups = 0;
  cluster.on("setup", (s) => { setups++; });
  cluster.setupPrimary({ args: ["role"] });
  log("settings", Object.keys(cluster.settings).sort().join(","), cluster.settings.args, cluster.settings.exec === process.argv[1], cluster.settings.silent);
  log("Worker", typeof cluster.Worker, Object.getOwnPropertyNames(cluster.Worker.prototype).sort().join(","));

  const forks = [];
  cluster.on("fork", (w) => forks.push(w.id));
  const online = [];
  cluster.on("online", (w) => online.push(w.id));
  const fromWorkers = {};
  cluster.on("message", (w, m) => {
    (fromWorkers[w.id] = fromWorkers[w.id] || []).push(m);
  });
  const exits = {};
  cluster.on("exit", (w, code, signal) => {
    exits[w.id] = { code, signal, after: w.exitedAfterDisconnect, dead: w.isDead(), connected: w.isConnected(), state: w.state };
  });

  // 1: talks, then the primary disconnects it.
  const w1 = cluster.fork({ ROLE: "echo" });
  log("w1", w1.id, w1.state, w1.exitedAfterDisconnect, Object.keys(w1).sort().join(","), w1 instanceof cluster.Worker, cluster.workers[1] === w1);
  log("w1 process", typeof w1.process.pid, w1.isConnected(), w1.isDead());
  w1.on("online", () => w1.send({ hello: "worker" }));
  w1.on("message", (m) => {
    if (m.echo) {
      log("w1 echo", JSON.stringify(m));
      w1.disconnect();
    }
  });
  w1.on("disconnect", () => log("w1 disconnect", w1.exitedAfterDisconnect));

  // 2: disconnects itself.
  const w2 = cluster.fork({ ROLE: "self-disconnect" });
  // 3: exits with a code.
  const w3 = cluster.fork({ ROLE: "exit3" });
  // 4: stays alive; the primary kills it.
  const w4 = cluster.fork({ ROLE: "linger" });
  w4.on("message", (m) => { if (m === "ready") w4.kill(); });
  // 5: its listen fails (the port is the primary's own).
  let listenError = null;
  const blocker = net.createServer().listen(0, "127.0.0.1", () => {
    const w5 = cluster.fork({ ROLE: "listen", PORT: String(blocker.address().port) });
    w5.on("message", (m) => {
      if (m.listenError) {
        listenError = m.listenError.code + " " + m.listenError.syscall;
        blocker.close();
      }
    });
  });

  process.on("exit", () => {
    log("setups", setups, "forks", forks.join(","), "online", online.sort().join(","));
    for (const id of Object.keys(fromWorkers).sort()) log("from", id, JSON.stringify(fromWorkers[id]));
    const e = exits;
    log("w1 exit", e[1].code, e[1].signal, e[1].after, e[1].dead, e[1].connected, e[1].state);
    log("w2 exit", e[2].code, e[2].signal, e[2].after);
    log("w3 exit", e[3].code, e[3].signal, e[3].after);
    // (Whether the signal or the closed channel ends it first is a race.)
    log("w4 exit", e[4].after, e[4].state);
    log("w5 listen error", listenError);
    log("w5 exit", e[5].code, e[5].after);
    log("workers left", Object.keys(cluster.workers).length);
  });
} else {
  const w = cluster.worker;
  const role = process.env.ROLE;
  if (role === "echo") {
    process.send({
      isWorker: cluster.isWorker, isPrimary: cluster.isPrimary, id: w.id, state: w.state,
      args: process.argv.slice(2), uid: process.env.NODE_UNIQUE_ID === undefined,
      keys: Object.keys(cluster).sort().join(","), workers: cluster.workers === undefined,
      connected: w.isConnected(), dead: w.isDead(), same: w.process === process
    });
    w.on("message", (m) => w.send({ echo: m }));
  } else if (role === "self-disconnect") {
    w.on("disconnect", () => {});
    w.disconnect();
  } else if (role === "exit3") {
    process.exit(3);
  } else if (role === "linger") {
    setInterval(() => {}, 1000);
    process.send("ready");
  } else if (role === "listen") {
    const s = net.createServer();
    s.on("error", (e) => {
      process.send({ listenError: { code: e.code, syscall: e.syscall } });
      w.disconnect();
    });
    s.listen(Number(process.env.PORT), "127.0.0.1");
  }
}
