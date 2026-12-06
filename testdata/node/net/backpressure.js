// Backpressure across a real TCP connection: a paused reader stops the
// flow, the writer sees `write() === false` and waits for 'drain', and
// every byte arrives once the reader resumes.
const net = require('net');

const TOTAL = 8 * 1024 * 1024;
const CHUNK = 64 * 1024;
const block = Buffer.alloc(CHUNK);
for (let i = 0; i < CHUNK; i++) block[i] = (i * 31 + (i >> 9)) & 0xff;
const lines = [];

const server = net.createServer((sock) => {
  let offset = 0, sawFalse = 0, drains = 0;
  sock.on('drain', () => { drains++; pump(); });
  function pump() {
    while (offset < TOTAL) {
      block[0] = (offset / CHUNK) & 0xff;
      const ok = sock.write(Buffer.from(block));
      offset += CHUNK;
      if (!ok) { sawFalse++; return; }
    }
    sock.end();
    sock.on('finish', () => {
      lines.push('server: wrote ' + offset + ' write() returned false ' + (sawFalse > 0) + ' drains ' + (drains > 0 && drains === sawFalse));
    });
  }
  pump();
});

server.listen(0, '127.0.0.1', () => {
  const c = net.connect(server.address().port, '127.0.0.1');
  const parts = [];
  let received = 0, paused = false;
  c.on('data', (d) => {
    parts.push(d);
    received += d.length;
    // Stall once, mid-transfer, long enough for the sender to fill up.
    if (!paused && received >= 1024 * 1024) {
      paused = true;
      c.pause();
      const at = received;
      setTimeout(() => {
        // Nothing more was delivered while paused.
        lines.push('client: paused, nothing delivered meanwhile ' + (received === at) + ' isPaused ' + c.isPaused());
        c.resume();
      }, 200);
    }
  });
  c.on('end', () => {
    const all = Buffer.concat(parts);
    let intact = all.length === TOTAL;
    for (let k = 0; intact && k < TOTAL / CHUNK; k++) {
      if (all[k * CHUNK] !== (k & 0xff) || all[k * CHUNK + 1000] !== block[1000]) intact = false;
    }
    lines.push('client: received ' + all.length + ' intact ' + intact);
    server.close(() => {
      lines.sort().forEach((l) => console.log(l));
      console.log('done');
    });
  });
});
