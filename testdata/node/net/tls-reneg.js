// node:tls TLS 1.2 renegotiation: client- and server-initiated
// renegotiate() (the callback, 'secure' events on both ends, data across
// it), over a TLS socket and over a wrapped stream; the server's limits
// (tls.CLIENT_RENEG_LIMIT / CLIENT_RENEG_WINDOW, ERR_TLS_SESSION_ATTACK on
// the server socket), disableRenegotiation() (ERR_TLS_RENEGOTIATION_DISABLED)
// and argument checks; renegotiate()'s requestCert / rejectUnauthorized (a
// server judging the certificate the renegotiation leaves it with by them, a
// client keeping its own checks). Each case logs both ends and prints once both are
// closed, so the output does not depend on which side's events come first.
const tls = require('tls');
const net = require('net');
const fs = require('fs');
const path = require('path');

const dir = path.join(__dirname, 'certs');
const read = (f) => fs.readFileSync(path.join(dir, f));
const key = read('key.pem');
const cert = read('cert.pem');
const ca = read('ca-cert.pem');
const clientCa = read('client-ca-cert.pem');
const clientKey = read('client-key.pem');
const clientCert = read('client-cert.pem');

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

// One connection to a TLS 1.2 server; `onServer(s, log, finish)` and
// `onClient(c, log, finish)` drive each end, `finish()` ends that side's
// part. Prints the server's log, then the client's.
function run(label, serverOpts, onServer, onClient, wrap, clientOpts) {
  return new Promise((resolve) => {
    const serverLog = [];
    const clientLog = [];
    let pending = 2;
    const done = () => {
      if (--pending) return;
      server.close();
      serverLog.forEach((l) => console.log(label, 'server:', l));
      clientLog.forEach((l) => console.log(label, 'client:', l));
      resolve();
    };
    const opts = { key, cert, maxVersion: 'TLSv1.2', ...serverOpts };
    const adopt = (s) => {
      let secure = 0;
      s.on('secure', () => serverLog.push('secure #' + ++secure + ' ' + s.getProtocol()));
      s.on('error', (e) => serverLog.push('error ' + e.code + ' ' + e.message));
      s.on('close', done);
      onServer(s, serverLog);
    };
    let server;
    if (wrap) {
      const secureContext = tls.createSecureContext(opts);
      server = net.createServer((raw) => adopt(new tls.TLSSocket(raw, { isServer: true, secureContext })));
    } else {
      // ('secure' comes before 'secureConnection': only renegotiations
      // count here.)
      server = tls.createServer(opts, adopt);
      server.on('tlsClientError', (e) => { serverLog.push('tlsClientError ' + e.code); done(); });
    }
    listen(server).then((port) => {
      const connectOpts = { servername: 'localhost', ca, ...clientOpts };
      let c;
      const start = () => {
        let secure = 0;
        c.on('secure', () => clientLog.push('secure #' + ++secure + ' ' + c.getProtocol()));
        c.on('error', (e) => clientLog.push('error ' + e.code));
        c.on('close', done);
        c.once('secureConnect', () => {
          clientLog.push('secureConnect ' + c.getProtocol() + ' ' + JSON.stringify(c.getEphemeralKeyInfo()));
          onClient(c, clientLog);
        });
      };
      if (wrap) {
        const raw = net.connect(port, '127.0.0.1', () => {
          c = tls.connect({ socket: raw, ...connectOpts });
          start();
        });
      } else {
        c = tls.connect({ port, host: '127.0.0.1', ...connectOpts });
        start();
      }
    });
  });
}

// The server echoes; the client sends a line, renegotiates once the echo is
// back, then sends another and ends with its echo.
function echoServer(s, log) {
  s.setEncoding('utf8');
  s.on('data', (d) => { log.push('data ' + JSON.stringify(d)); s.write(d.toUpperCase()); });
  s.on('end', () => { log.push('end'); s.end(); });
}
function clientRenegotiates(c, log) {
  c.setEncoding('utf8');
  c.on('data', (d) => {
    log.push('data ' + JSON.stringify(d));
    if (d !== 'BEFORE') { c.end(); return; }
    const r = c.renegotiate({}, (err) => {
      log.push('renegotiate callback ' + err + ' ' + c.getProtocol() + ' authorized ' + c.authorized + ' peer ' +
        c.getPeerCertificate().subject.CN);
      c.write('after');
    });
    log.push('renegotiate ' + r);
  });
  c.on('end', () => log.push('end'));
  c.write('before');
}

(async () => {
  console.log('limits', tls.CLIENT_RENEG_LIMIT, tls.CLIENT_RENEG_WINDOW);

  // Client-initiated, over TCP and over a wrapped stream.
  for (const wrap of [false, true]) {
    await run(wrap ? 'client-wrapped' : 'client', {}, (s, log) => {
      echoServer(s, log);
    }, clientRenegotiates, wrap);
  }

  // Server-initiated: the client answers the server's request while it
  // reads.
  for (const wrap of [false, true]) {
    await run(wrap ? 'server-wrapped' : 'server', {}, (s, log) => {
      s.setEncoding('utf8');
      s.on('data', (d) => {
        log.push('data ' + JSON.stringify(d));
        if (d === 'hello') {
          const r = s.renegotiate({}, (err) => {
            log.push('renegotiate callback ' + err);
            s.write('renegotiated');
          });
          log.push('renegotiate ' + r);
        }
      });
      s.on('end', () => { log.push('end'); s.end(); });
    }, (c, log) => {
      c.setEncoding('utf8');
      c.on('data', (d) => { log.push('data ' + JSON.stringify(d)); c.end(); });
      c.on('end', () => log.push('end'));
      c.write('hello');
    }, wrap);
  }

  // A client renegotiating past the server's limit: the server socket
  // emits ERR_TLS_SESSION_ATTACK (and here destroys itself).
  tls.CLIENT_RENEG_LIMIT = 2;
  for (const wrap of [false, true]) {
    await run(wrap ? 'limit-wrapped' : 'limit', {}, (s, log) => {
      s.on('error', () => s.destroy());
      s.resume();
    }, (c, log) => {
      let n = 0;
      const again = () => {
        const r = c.renegotiate({}, (err) => {
          log.push('renegotiation ' + ++n + ' ' + err);
          if (n < 5) again();
          else c.end();
        });
        if (!r) log.push('renegotiate returned ' + r);
      };
      again();
      c.on('error', () => {});
      // (The server's end comes through once the client reads.)
      c.resume();
    }, wrap);
  }

  // A window of 0 s forgets earlier renegotiations: no limit is reached.
  tls.CLIENT_RENEG_LIMIT = 1;
  tls.CLIENT_RENEG_WINDOW = 0;
  await run('window', {}, (s, log) => {
    s.on('error', () => s.destroy());
    s.resume();
    s.on('end', () => s.end());
  }, (c, log) => {
    let n = 0;
    const again = () => {
      c.renegotiate({}, (err) => {
        log.push('renegotiation ' + ++n + ' ' + err);
        if (n < 3) again();
        else c.end();
      });
    };
    again();
  });
  tls.CLIENT_RENEG_LIMIT = 3;
  tls.CLIENT_RENEG_WINDOW = 600;

  // disableRenegotiation() on the server socket: the client's next attempt
  // makes the server socket emit ERR_TLS_RENEGOTIATION_DISABLED.
  await run('disabled', {}, (s, log) => {
    s.setEncoding('utf8');
    s.on('data', (d) => {
      log.push('data ' + JSON.stringify(d));
      s.disableRenegotiation();
      s.write('ok');
    });
    s.on('error', () => s.destroy());
  }, (c, log) => {
    c.setEncoding('utf8');
    const r1 = c.renegotiate({}, (err) => {
      log.push('first renegotiation ' + err);
      c.write('now disable');
    });
    log.push('renegotiate ' + r1);
    c.on('data', (d) => {
      log.push('data ' + JSON.stringify(d));
      const r2 = c.renegotiate({}, () => log.push('second renegotiation done'));
      log.push('renegotiate again ' + r2);
    });
    c.on('error', () => {});
  });

  // Argument checks; a destroyed socket.
  await run('args', {}, (s, log) => {
    s.resume();
    s.on('end', () => s.end());
  }, (c, log) => {
    for (const args of [[], [1], [{}, 1], [null], [{}, null]]) {
      try {
        log.push('renegotiate(' + args.map((a) => JSON.stringify(a)).join(', ') + ') ' + c.renegotiate(...args));
      } catch (e) {
        log.push('throws ' + e.code + ' ' + e.message);
      }
    }
    c.end();
    c.destroy();
    log.push('destroyed renegotiate ' + c.renegotiate({}, () => log.push('callback after destroy')));
  });
  // renegotiate()'s certificate options. A server's: it judges the client
  // certificate the renegotiation leaves it with by them (and Node 22's
  // server-initiated renegotiation resumes the session, so it asks for no
  // new certificate: one asked for on demand is not there).
  const who = (s) => {
    const p = s.getPeerCertificate();
    return 'authorized ' + s.authorized + ' ' + s.authorizationError + ' peer ' +
      (p && p.subject ? p.subject.CN : p && Object.keys(p).length === 0 ? 'none' : String(p));
  };
  const serverRenegotiates = (options) => (s, log) => {
    log.push('before ' + who(s));
    s.setEncoding('utf8');
    s.on('data', (d) => {
      log.push('data ' + JSON.stringify(d));
      const r = s.renegotiate(options, (err) => {
        log.push('renegotiate callback ' + err + ' ' + who(s) + ' destroyed ' + s.destroyed);
        if (!s.destroyed) s.end('done');
      });
      log.push('renegotiate ' + JSON.stringify(options) + ' ' + r);
    });
  };
  const clientWrites = (c, log) => {
    let connects = 0;
    c.on('secureConnect', () => log.push('secureConnect #' + ++connects));
    c.setEncoding('utf8');
    c.on('data', (d) => log.push('data ' + JSON.stringify(d)));
    c.on('end', () => log.push('end'));
    c.write('hello');
  };
  const withCert = { key: clientKey, cert: clientCert };
  await run('on-demand', { ca: clientCa }, serverRenegotiates({ requestCert: true, rejectUnauthorized: false }),
    clientWrites, false, withCert);
  await run('required', { ca: clientCa }, serverRenegotiates({ requestCert: true }), clientWrites);
  await run('stop-asking', { ca: clientCa, requestCert: true }, serverRenegotiates({ requestCert: false }),
    clientWrites, false, withCert);
  await run('reject-later', { ca: clientCa, requestCert: true, rejectUnauthorized: false },
    serverRenegotiates({ rejectUnauthorized: true }), clientWrites);
  await run('keep', { ca: clientCa, requestCert: true }, serverRenegotiates({}), clientWrites, false, withCert);
  // A client's: its checks stay those it connected with.
  await run('client-options', {}, (s, log) => {
    s.resume();
    s.on('end', () => s.end());
  }, (c, log) => {
    log.push('before ' + c.authorized + ' ' + c.authorizationError);
    c.renegotiate({ rejectUnauthorized: true, requestCert: true }, (err) => {
      log.push('renegotiate callback ' + err + ' ' + c.authorized + ' ' + c.authorizationError);
      c.end();
    });
  }, false, { ca: undefined, rejectUnauthorized: false });
  console.log('done');
})();
