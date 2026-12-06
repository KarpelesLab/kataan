// The networking modules from ES modules: named and default imports,
// top-level await over a server round trip.
import http, { createServer, STATUS_CODES, request } from 'node:http';
import { connect, isIP } from 'node:net';
import * as tls from 'node:tls';
import https from 'node:https';
import { lookup } from 'node:dns/promises';
import { createInterface } from 'node:readline/promises';
import { builtinModules, isBuiltin } from 'node:module';

console.log(typeof createServer, STATUS_CODES[201], typeof request, http.createServer === createServer);
console.log(typeof connect, isIP('::'), typeof tls.connect, typeof https.request, typeof createInterface);
console.log(JSON.stringify(await lookup('127.0.0.1')));
console.log(['net', 'http', 'https', 'tls', 'dns', 'dns/promises', 'readline', 'readline/promises'].map((m) => builtinModules.includes(m) && isBuiltin('node:' + m)).join(','));

const server = createServer((req, res) => res.end('esm ' + req.url));
await new Promise((r) => server.listen(0, '127.0.0.1', r));
const body = await new Promise((resolve) => {
  http.get({ host: '127.0.0.1', port: server.address().port, path: '/tla' }, (res) => {
    let d = '';
    res.on('data', (c) => { d += c; });
    res.on('end', () => resolve(d));
  });
});
console.log(body);
server.close();
