// node:http server limits: headersTimeout / requestTimeout (a 408 from the
// periodic connections check, or `clientError` when the server listens for
// it), their defaults and validation, keep-alive connections not counted
// between requests, and maxRequestsPerSocket with 'dropRequest'.
// The timeouts are short but every check only depends on their order (a
// request either finishes or is cut off long after), never on exact times.
const http = require('http');
const net = require('net');

function listen(server) {
  return new Promise((resolve) => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

// Sends `parts` (strings, with `gap` ms between them) and resolves with
// everything the server answered, `Date` headers removed, once it closes.
function raw(port, parts, gap) {
  return new Promise((resolve) => {
    let out = '';
    const s = net.connect(port, '127.0.0.1', () => {
      let i = 0;
      const next = () => {
        if (parts[i]) s.write(parts[i]);
        if (++i < parts.length) setTimeout(next, gap);
      };
      next();
    });
    s.setEncoding('latin1');
    s.on('data', (d) => { out += d; });
    s.on('error', (e) => { out += '[' + e.code + ']'; });
    s.on('close', () => resolve(out.replace(/Date: [^\r]*\r\n/g, '')));
  });
}

(async () => {
  const d = http.createServer();
  console.log('defaults', d.headersTimeout, d.requestTimeout, d.connectionsCheckingInterval, d.keepAliveTimeout, d.maxRequestsPerSocket);
  console.log('headersTimeout follows a shorter requestTimeout', http.createServer({ requestTimeout: 30000 }).headersTimeout);
  console.log('option ignored: maxRequestsPerSocket', http.createServer({ maxRequestsPerSocket: 3 }).maxRequestsPerSocket);
  for (const opts of [{ requestTimeout: 1000, headersTimeout: 2000 }, { headersTimeout: -1 }, { requestTimeout: '5' }]) {
    try {
      http.createServer(opts);
      console.log(JSON.stringify(opts), 'accepted');
    } catch (e) {
      console.log(JSON.stringify(opts), e.code, e.message);
    }
  }

  const limits = { headersTimeout: 1000, requestTimeout: 2000, connectionsCheckingInterval: 50, keepAliveTimeout: 10000 };
  const log = [];
  const s = http.createServer(limits, (req, res) => {
    log.push('request ' + req.url);
    req.on('aborted', () => log.push('aborted ' + req.url));
    req.on('error', (e) => log.push('request error ' + req.url + ' ' + e.code));
    if (req.url === '/slow-body') return;
    req.resume();
    req.on('end', () => res.end('ok ' + req.url));
  });
  const port = await listen(s);
  console.log('head never finished', JSON.stringify(await raw(port, ['GET /head HTTP/1.1\r\nHost: x\r\n'])));
  console.log('nothing sent', JSON.stringify(await raw(port, [''])));
  console.log('body never finished', JSON.stringify(await raw(port, ['POST /slow-body HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc'])));
  // An idle keep-alive connection is not a request in progress: the second
  // request, long after both limits, is served.
  console.log('idle keep-alive', JSON.stringify(await raw(port, [
    'GET /first HTTP/1.1\r\nHost: x\r\n\r\n',
    'GET /second HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n',
  ], 2500)));
  console.log('log', JSON.stringify(log));
  s.close();

  // With a `clientError` listener the server answers itself.
  const s2 = http.createServer(limits, (req, res) => res.end());
  s2.on('clientError', (err, socket) => {
    if (err.code !== 'ERR_HTTP_REQUEST_TIMEOUT') return;
    console.log('clientError', err.code, err.message, socket instanceof net.Socket);
    socket.end('HTTP/1.1 408 Too Slow\r\nConnection: close\r\n\r\n');
  });
  const port2 = await listen(s2);
  console.log('custom', JSON.stringify(await raw(port2, ['GET / HTTP/1.1\r\n'])));
  s2.close();

  // maxRequestsPerSocket: the last request allowed closes the connection,
  // pipelined ones past it get a 503 and 'dropRequest'.
  const dropped = [];
  const s3 = http.createServer((req, res) => res.end('ok ' + req.url));
  s3.maxRequestsPerSocket = 2;
  s3.on('dropRequest', (req, socket) => dropped.push(req.url + ' ' + (socket instanceof net.Socket)));
  const port3 = await listen(s3);
  const get = (p) => 'GET ' + p + ' HTTP/1.1\r\nHost: x\r\n\r\n';
  console.log('pipelined', JSON.stringify(await raw(port3, [get('/1') + get('/2') + get('/3')])));
  console.log('one by one', JSON.stringify(await raw(port3, [get('/a'), get('/b')], 100)));
  console.log('dropRequest', JSON.stringify(dropped));
  s3.close();
  console.log('done');
})();
