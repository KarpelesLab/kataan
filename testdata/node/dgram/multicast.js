// node:dgram multicast membership on Linux (joined on the loopback
// interface; nothing is sent). Recorded from Node 22.
"use strict";
const dgram = require("dgram");
const s = dgram.createSocket({ type: "udp4", reuseAddr: true });
s.on("error", (e) => console.log("unexpected error", e.code, e.message));
const tryLog = (label, f) => {
  try { console.log(label, "ok", f()); } catch (e) { console.log(label, e.code, e.message); }
};
s.bind(0, () => {
  tryLog("add", () => s.addMembership("239.255.10.1", "127.0.0.1"));
  tryLog("drop", () => s.dropMembership("239.255.10.1", "127.0.0.1"));
  tryLog("drop again", () => s.dropMembership("239.255.10.1", "127.0.0.1"));
  tryLog("add unicast", () => s.addMembership("10.0.0.1"));
  tryLog("ssm type", () => s.addSourceSpecificMembership(5, "232.1.1.1"));
  s.close(() => console.log("closed"));
});
