// Unix-domain sockets: net servers and clients on a path, server.address(),
// the socket file's lifetime, errors, and HTTP over a socket path
// (createServer().listen(path) / http.request({ socketPath })), and TLS over
// one (tls.createServer().listen(path) / tls.connect({ path })).
// Unix only (tests/host_net.rs skips it on Windows).
const net = require('net');
const http = require('http');
const tls = require('tls');
const fs = require('fs');
const os = require('os');
const path = require('path');

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-unix-'));
const sock = (name) => path.join(dir, name);
const steps = [];
const step = (name, fn) => steps.push([name, fn]);

step('echo round trip', (done) => {
  const p = sock('echo.sock');
  const server = net.createServer((c) => {
    console.log('server: connection', typeof c.remoteAddress, c.remotePort);
    c.on('data', (d) => c.write('echo:' + d));
    c.on('end', () => { console.log('server: end'); c.end(); });
  });
  server.listen(p, () => {
    console.log('listening', server.address() === p, typeof server.address());
    console.log('socket file exists', fs.existsSync(p), fs.statSync(p).isSocket());
    let connectInfo = '';
    const client = net.connect(p, () => {
      // (Printed later: the server's 'connection' and the client's
      // 'connect' race.)
      connectInfo = [client.remoteAddress, client.remotePort, JSON.stringify(client.address())].join(' ');
      client.write('hello');
    });
    let got = '';
    client.on('data', (d) => {
      got += d;
      if (got === 'echo:hello') client.end();
    });
    client.on('end', () => console.log('client: end', got, '| at connect:', connectInfo));
    client.on('close', (hadError) => {
      console.log('client: close', hadError);
      server.close(() => {
        console.log('server closed; socket file exists', fs.existsSync(p));
        done();
      });
    });
  });
});

step('connect with options object and path option', (done) => {
  const p = sock('opts.sock');
  const server = net.createServer({ allowHalfOpen: true }, (c) => {
    let n = 0;
    c.on('data', (d) => { n += d.length; });
    c.on('end', () => { c.end(String(n)); });
  });
  server.listen({ path: p }, () => {
    const c = net.createConnection({ path: p });
    c.on('connect', () => {
      c.end(Buffer.alloc(100000, 1));
    });
    let reply = '';
    c.on('data', (d) => { reply += d; });
    c.on('close', () => {
      console.log('bytes counted by server', reply);
      server.close(done);
    });
  });
});

step('errors', (done) => {
  const missing = sock('missing.sock');
  const c = net.connect(missing);
  c.on('error', (e) => {
    console.log('connect error', e.code, e.syscall, e.message === 'connect ENOENT ' + missing, e.address === missing);
    const p = sock('busy.sock');
    const a = net.createServer().listen(p, () => {
      const b = net.createServer();
      b.on('error', (err) => {
        console.log('listen error', err.code, err.syscall, err.message === 'listen EADDRINUSE: address already in use ' + p);
        a.close(done);
      });
      b.listen(p);
    });
  });
});

step('many clients', (done) => {
  const p = sock('many.sock');
  let seen = 0;
  const server = net.createServer((c) => { c.end('x'); });
  server.listen(p, () => {
    for (let i = 0; i < 10; i++) {
      const c = net.connect({ path: p });
      c.resume();
      c.on('end', () => {
        if (++seen === 10) {
          console.log('all 10 clients done');
          server.close(done);
        }
      });
    }
  });
});

step('http over a socket path', (done) => {
  const p = sock('http.sock');
  const server = http.createServer((req, res) => {
    console.log('http server:', req.method, req.url, req.headers.host);
    res.setHeader('content-type', 'text/plain');
    res.end('via unix socket');
  });
  server.listen(p, () => {
    console.log('http listening', server.address() === p);
    const req = http.request({ socketPath: p, path: '/hello?x=1', method: 'POST', headers: { 'x-test': '1' } }, (res) => {
      console.log('http client:', res.statusCode, res.headers['content-type']);
      let body = '';
      res.setEncoding('utf8');
      res.on('data', (d) => { body += d; });
      res.on('end', () => {
        console.log('http body:', body);
        http.get({ socketPath: p, path: '/again' }, (res2) => {
          res2.resume();
          res2.on('end', () => {
            console.log('second request', res2.statusCode);
            server.close(done);
          });
        });
      });
    });
    req.end('payload');
  });
});

step('tls over a socket path', (done) => {
  const p = sock('tls.sock');
  const certs = path.join(__dirname, 'certs');
  const read = (f) => fs.readFileSync(path.join(certs, f));
  const server = tls.createServer({ key: read('key.pem'), cert: read('cert.pem') }, (s) => {
    s.end('secret over ' + s.getProtocol());
  });
  server.listen(p, () => {
    const c = tls.connect({ path: p, ca: read('ca-cert.pem'), servername: 'localhost' }, () => {
      console.log('tls client: secureConnect authorized=' + c.authorized);
    });
    let got = '';
    c.setEncoding('utf8');
    c.on('data', (d) => { got += d; });
    c.on('error', (e) => console.log('tls client error', e.code));
    c.on('close', () => {
      console.log('tls client:', got);
      server.close(done);
    });
  });
});

(function run(i) {
  if (i === steps.length) {
    fs.rmSync(dir, { recursive: true, force: true });
    console.log('done');
    return;
  }
  console.log('## ' + steps[i][0]);
  steps[i][1](() => run(i + 1));
})(0);
