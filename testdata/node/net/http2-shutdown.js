// node:http2 shutdown when both sides close at once, with a stream open:
// close / destroy (with and without an error or a code) on the client and
// the server session in the same tick. Each side's events are printed in
// order, per side (the interleaving of the two is up to the transport):
// the first GOAWAY each side gets, the open stream
// ending with NO_ERROR or CANCEL (a destroyed session sends no RST_STREAM),
// errors, and the sessions' close. Prints only what does not depend on
// ports or timing.
"use strict";
const http2 = require("http2");

async function run(clientAction, serverAction) {
  const server = http2.createServer();
  const clientLog = [], serverLog = [];
  let serverSession, serverGoaway, clientGoaway;
  const goaways = Promise.all([new Promise((r) => (serverGoaway = r)), new Promise((r) => (clientGoaway = r))]);
  const serverClosed = new Promise((resolve) => {
    server.on("session", (s) => {
      serverSession = s;
      // (Only the first: whether a peer's last GOAWAY arrives before the
      // session is gone is up to the transport.)
      s.once("goaway", (c, last) => { serverLog.push("goaway " + c + " " + last); serverGoaway(); });
      s.on("error", (e) => serverLog.push("error " + e.code));
      s.on("close", () => { serverLog.push("close"); resolve(); });
    });
  });
  server.on("stream", (stream) => {
    stream.on("close", () => serverLog.push("stream close " + stream.rstCode));
    stream.on("error", (e) => serverLog.push("stream error " + e.code));
    stream.respond({ ":status": 200 });
    stream.write("x");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const client = http2.connect("http://127.0.0.1:" + server.address().port);
  client.once("goaway", (c, last) => { clientLog.push("goaway " + c + " " + last); clientGoaway(); });
  client.on("error", (e) => clientLog.push("error " + e.code));
  const clientClosed = new Promise((resolve) => client.on("close", () => { clientLog.push("close"); resolve(); }));
  const req = client.request({ ":path": "/" });
  req.on("close", () => clientLog.push("stream close " + req.rstCode));
  req.on("error", (e) => clientLog.push("stream error " + e.code));
  await new Promise((resolve) => req.once("data", resolve));
  const act = (session, how) => {
    if (how === "close") session.close();
    else if (how === "destroy") session.destroy();
    else if (how === "destroy(error)") session.destroy(new Error("boom"));
    else if (how === "destroy(code)") session.destroy(undefined, http2.constants.NGHTTP2_CANCEL);
  };
  act(client, clientAction);
  act(serverSession, serverAction);
  // Two closing sessions leave the stream open: whoever is still there
  // closes it once both GOAWAYs are in.
  if (clientAction === "close" && serverAction === "close") {
    await goaways;
    req.close();
  }
  await Promise.all([clientClosed, serverClosed]);
  console.log("client " + clientAction + ", server " + serverAction);
  console.log("  client: " + clientLog.join(" | "));
  console.log("  server: " + serverLog.join(" | "));
  await new Promise((resolve) => server.close(resolve));
}

(async () => {
  await run("close", "close");
  await run("destroy", "destroy");
  await run("close", "destroy");
  await run("destroy", "close");
  await run("destroy(error)", "destroy");
  await run("destroy(code)", "close");
  console.log("done");
})().catch((e) => { console.log("FAILED", e); process.exit(1); });
