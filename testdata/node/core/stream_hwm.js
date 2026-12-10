const s = require("stream"), fs = require("fs"), net = require("net"), http = require("http"), zlib = require("zlib");
const cp = require("child_process"), readline = require("readline");
console.log(s.getDefaultHighWaterMark(false), s.getDefaultHighWaterMark(true));
console.log(new s.Readable().readableHighWaterMark, new s.Writable().writableHighWaterMark, new s.Readable({ objectMode: true }).readableHighWaterMark);
console.log(new s.Duplex().readableHighWaterMark, new s.Transform().writableHighWaterMark, new s.PassThrough().readableHighWaterMark);
const r = fs.createReadStream(__filename); console.log("fsR", r.readableHighWaterMark); r.destroy();
const w = fs.createWriteStream(require("os").devNull); console.log("fsW", w.writableHighWaterMark); w.destroy();
const so = new net.Socket(); console.log("sock", so.readableHighWaterMark, so.writableHighWaterMark);
console.log("out", new http.OutgoingMessage().writableHighWaterMark);
console.log("in", new http.IncomingMessage(so).readableHighWaterMark);
console.log("zlib", zlib.createGzip().readableHighWaterMark, zlib.createGzip().writableHighWaterMark);
const c = cp.spawn(process.execPath, ["-e", "0"]);
console.log("child", c.stdout.readableHighWaterMark, c.stdin.writableHighWaterMark);
c.on("exit", () => {
  s.setDefaultHighWaterMark(false, 1000);
  console.log("set", new s.Readable().readableHighWaterMark, new net.Socket().writableHighWaterMark, new http.OutgoingMessage().writableHighWaterMark);
  try { s.setDefaultHighWaterMark(false, -1); } catch (e) { console.log(e.code); }
  try { s.setDefaultHighWaterMark(false, 1.5); } catch (e) { console.log(e.code); }
  s.setDefaultHighWaterMark(false, 65536);
  console.log("back", s.getDefaultHighWaterMark(false));
  const srv = http.createServer((req, res) => {
    console.log("server res", res.writableHighWaterMark, "req", req.readableHighWaterMark);
    res.end("ok"); srv.close();
  }).listen(0, () => {
    const q = http.get({ port: srv.address().port }, (m) => { m.resume(); });
    console.log("client req", q.writableHighWaterMark);
  });
});
