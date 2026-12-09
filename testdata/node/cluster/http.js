// node:cluster: N workers serve one HTTP port. The primary forks two
// workers that each `http.createServer().listen(0, "127.0.0.1")`; they
// share one port, and the primary's round-robin spreads the requests.
// Only the primary prints (recorded from Node 22).
"use strict";
const cluster = require("cluster");
const http = require("http");
const N = 2;

if (cluster.isPrimary) {
  const ports = new Set();
  let listening = 0;
  cluster.on("listening", (worker, address) => {
    ports.add(address.port);
    console.log("listening", typeof worker.id, address.addressType, address.address, worker.state);
    if (++listening === N) run([...ports]);
  });
  const exits = [];
  let disconnected = false;
  cluster.on("exit", (worker, code, signal) => {
    exits.push([code, signal, worker.exitedAfterDisconnect, worker.state].join(" "));
  });
  process.on("exit", () => {
    console.log("exits:", exits.join(", "));
    console.log("disconnect callback ran:", disconnected, "workers left:", Object.keys(cluster.workers).length);
  });
  for (let i = 0; i < N; i++) cluster.fork();

  const get = (port, path) => new Promise((resolve, reject) => {
    const req = http.get({ host: "127.0.0.1", port, path, agent: false }, (res) => {
      let body = "";
      res.setEncoding("utf8");
      res.on("data", (c) => (body += c));
      res.on("end", () => resolve(JSON.parse(body)));
    });
    req.on("error", reject);
  });

  async function run(ports) {
    console.log("one shared port", ports.length === 1);
    const port = ports[0];
    const seen = {};
    for (let i = 0; i < 8; i++) {
      const r = await get(port, "/" + i);
      seen[r.id] = (seen[r.id] || 0) + 1;
      if (i === 0) console.log("first", r.url, r.remote, r.localPort === port, r.isWorker);
    }
    console.log("served by", Object.keys(seen).length, "workers:", Object.values(seen).join(","));
    // Concurrent requests too.
    const all = await Promise.all(Array.from({ length: 10 }, (_, i) => get(port, "/c" + i)));
    console.log("concurrent", all.length, new Set(all.map((r) => r.id)).size);
    cluster.disconnect(() => { disconnected = true; });
  }
} else {
  http.createServer((req, res) => {
    res.end(JSON.stringify({
      id: cluster.worker.id,
      url: req.url,
      remote: req.socket.remoteAddress,
      localPort: req.socket.localPort,
      isWorker: cluster.isWorker
    }));
  }).listen(0, "127.0.0.1");
}
