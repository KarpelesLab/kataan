// TLS over an existing stream: a STARTTLS exchange upgrading a plain
// net.Socket on both ends (`new tls.TLSSocket(socket, { isServer })` and
// `tls.connect({ socket })`), tls.connect over a socket still connecting,
// and over a Duplex that is not a socket at all (a proxy tunnel's shape).
// Each case waits for both ends before printing.
const tls = require('tls');
const net = require('net');
const { Duplex } = require('stream');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const read = (f) => fs.readFileSync(path.join(dir, f));
const ca = read('ca-cert.pem');
const ctx = tls.createSecureContext({ key: read('key.pem'), cert: read('cert.pem') });

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

// A line-based server that switches to TLS on `STARTTLS`.
function startTlsServer(serverLog, onClosed) {
  return net.createServer((sock) => {
    let buf = '';
    sock.setEncoding('utf8');
    const onData = (chunk) => {
      buf += chunk;
      if (buf !== 'STARTTLS\n') return;
      sock.removeListener('data', onData);
      sock.write('OK\n');
      const t = new tls.TLSSocket(sock, { isServer: true, secureContext: ctx });
      t.on('secure', () => serverLog.push('secure ' + t.getProtocol() + ' encrypted=' + t.encrypted));
      t.setEncoding('utf8');
      let got = '';
      t.on('data', (d) => { got += d; });
      t.on('end', () => {
        serverLog.push('got ' + got.length + ' bytes: ' + got.slice(0, 10));
        t.end('echo:' + got.slice(0, 10));
      });
      t.on('error', () => serverLog.push('tls error'));
      t.on('close', onClosed);
    };
    sock.on('data', onData);
  });
}

(async () => {
  // 1. STARTTLS.
  {
    const serverLog = [];
    const clientLog = [];
    let pending = 2;
    let finish;
    const both = new Promise((r) => { finish = r; });
    const done = () => { if (--pending === 0) finish(); };
    const server = startTlsServer(serverLog, done);
    const port = await listen(server);
    const s = net.connect(port, '127.0.0.1', () => s.write('STARTTLS\n'));
    s.setEncoding('utf8');
    s.once('data', (line) => {
      clientLog.push('plain reply ' + JSON.stringify(line));
      const c = tls.connect({ socket: s, ca, servername: 'localhost' }, () => {
        clientLog.push('secureConnect authorized=' + c.authorized + ' protocol=' + c.getProtocol() +
          ' encrypted=' + c.encrypted + ' remotePort=' + (c.remotePort === port) + ' TLSSocket=' + (c instanceof tls.TLSSocket));
        c.write('hello ');
        c.end('x'.repeat(100000));
      });
      let reply = '';
      c.setEncoding('utf8');
      c.on('data', (d) => { reply += d; });
      c.on('end', () => clientLog.push('end'));
      c.on('error', (e) => clientLog.push('error ' + e.code));
      c.on('close', () => { clientLog.push('close reply=' + reply); done(); });
    });
    await both;
    serverLog.forEach((l) => console.log('starttls server:', l));
    clientLog.forEach((l) => console.log('starttls client:', l));

    // The wrong name over an upgraded socket.
    await new Promise((resolve) => {
      const s2 = net.connect(port, '127.0.0.1', () => s2.write('STARTTLS\n'));
      s2.once('data', () => {
        const c2 = tls.connect({ socket: s2, ca, servername: 'example.com' });
        c2.on('secureConnect', () => console.log('wrong name: secureConnect'));
        c2.on('error', (e) => console.log('wrong name: error', e.code));
        c2.on('close', resolve);
      });
    });
    server.close();
  }

  // 2. tls.connect over sockets of a TLS server.
  const tlsLog = [];
  const ts = tls.createServer({ key: read('key.pem'), cert: read('cert.pem') }, (s) => {
    tlsLog.push('secureConnection');
    s.end('bye');
  });
  const tport = await listen(ts);

  // A socket still connecting: the handshake waits for it.
  await new Promise((resolve) => {
    const s = net.connect(tport, '127.0.0.1');
    const c = tls.connect({ socket: s, ca, servername: 'localhost' }, () => {
      console.log('connecting socket: secureConnect', c.authorized, c.remoteAddress, typeof c.remotePort);
    });
    let d = '';
    c.on('data', (x) => { d += x; });
    c.on('end', () => console.log('connecting socket: end', JSON.stringify(d)));
    c.on('close', resolve);
  });

  // A Duplex relaying to a socket (what a proxy tunnel hands out).
  await new Promise((resolve) => {
    const raw = net.connect(tport, '127.0.0.1');
    const tunnel = new Duplex({
      read() {},
      write(chunk, enc, cb) { if (!raw.writableEnded) raw.write(chunk); cb(); },
      final(cb) { raw.end(); cb(); },
    });
    raw.on('data', (x) => tunnel.push(x));
    raw.on('end', () => tunnel.push(null));
    const c = tls.connect({ socket: tunnel, ca, servername: 'localhost' }, () => {
      console.log('duplex: secureConnect', c.authorized, c.getProtocol());
    });
    let d = '';
    c.on('data', (x) => { d += x; });
    c.on('end', () => {
      console.log('duplex: end', JSON.stringify(d));
      c.destroy();
      raw.destroy();
    });
    c.on('error', (e) => console.log('duplex: error', e.code));
    c.on('close', resolve);
  });
  ts.close(() => {
    console.log('tls server', JSON.stringify(tlsLog));
    console.log('done');
  });
})();
