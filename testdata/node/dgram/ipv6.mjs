// node:dgram over IPv6 loopback, from an ES module (named exports).
// Recorded from Node 22.
import { createSocket, Socket } from "node:dgram";
import dgram from "node:dgram";
import { once } from "node:events";

console.log(typeof createSocket, Socket === dgram.Socket);
const server = createSocket("udp6");
server.on("error", (e) => console.log("unexpected error", e.code));
server.bind(0, "::1");
await once(server, "listening");
const a = server.address();
console.log("server", a.address, a.family);
const client = createSocket({ type: "udp6" });
client.on("error", (e) => console.log("unexpected error", e.code));
const msg = once(server, "message");
client.send("over v6", a.port, (err, n) => console.log("sent", err, n));
const [m, r] = await msg;
console.log("got", m.toString(), r.address, r.family, r.size);
await new Promise((res) => client.connect(a.port, () => res()));
console.log("connected", client.remoteAddress().address, client.address().address);
client.close();
server.close();
await once(server, "close");
console.log("done");
