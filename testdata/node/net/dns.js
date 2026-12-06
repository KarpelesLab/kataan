// node:dns lookup (system resolver) on names every host resolves the same
// way: IP literals and `localhost` restricted to IPv4.
const dns = require('dns');
const dnsp = require('dns/promises');

const lookup = (host, opts) => new Promise((resolve) => {
  dns.lookup(host, opts, (err, address, family) => resolve(err ? 'error ' + err.code : JSON.stringify([address, family])));
});

(async () => {
  console.log('literal v4', await lookup('127.0.0.1'));
  console.log('literal v6', await lookup('::1'));
  console.log('localhost/4', await lookup('localhost', 4));
  console.log('localhost/4 opts', await lookup('localhost', { family: 'IPv4' }));
  console.log('all', await lookup('127.0.0.1', { all: true }));
  console.log('empty', await lookup('', {}));
  console.log('promises', JSON.stringify(await dnsp.lookup('localhost', { family: 4 })));
  console.log('promises all', JSON.stringify(await dns.promises.lookup('::1', { all: true })));
  try { dns.lookup('x', { family: 5 }, () => {}); } catch (e) { console.log(e.name, e.code, e.message); }
  try { dns.lookup('x'); } catch (e) { console.log(e.name, e.code); }
  console.log('order', dns.getDefaultResultOrder());
  dns.setDefaultResultOrder('ipv4first');
  console.log('order', dns.getDefaultResultOrder(), dnsp.getDefaultResultOrder());
  try { dns.setDefaultResultOrder('nope'); } catch (e) { console.log(e.code); }
})();
