// dns.resolve* / reverse / Resolver / dns.promises against the local test
// responder (tests/host_net.rs starts it and passes its port as argv[2]).
const dns = require('dns');
const port = Number(process.argv[2]);
const server = '127.0.0.1:' + port;
dns.setServers([server]);

const show = (v) => JSON.stringify(v);
const errInfo = (e) => [e.name, e.message, e.code, e.syscall, e.hostname, 'errno' in e ? String(e.errno) : 'no errno'].join(' | ');
const steps = [];
const step = (name, fn) => steps.push([name, fn]);
const cb = (label, done) => (err, res) => {
  console.log(label, err ? 'error: ' + errInfo(err) : show(res));
  done();
};

console.log('getServers', show(dns.getServers()).replace(String(port), 'PORT'));
step('resolve4', (d) => dns.resolve4('a.test', cb('resolve4', d)));
step('resolve4 ttl', (d) => dns.resolve4('a.test', { ttl: true }, cb('resolve4 ttl', d)));
step('resolve6', (d) => dns.resolve6('a.test', cb('resolve6', d)));
step('resolve6 ttl', (d) => dns.resolve6('a.test', { ttl: true }, cb('resolve6 ttl', d)));
step('resolve default', (d) => dns.resolve('a.test', cb('resolve', d)));
step('resolve A via CNAME', (d) => dns.resolve('alias.test', 'A', cb('resolve alias A', d)));
step('resolveCname', (d) => dns.resolveCname('alias.test', cb('resolveCname', d)));
step('resolveMx', (d) => dns.resolveMx('mx.test', cb('resolveMx', d)));
step('resolveTxt', (d) => dns.resolveTxt('txt.test', cb('resolveTxt', d)));
step('resolveSrv', (d) => dns.resolveSrv('srv.test', cb('resolveSrv', d)));
step('resolveNs', (d) => dns.resolveNs('ns.test', cb('resolveNs', d)));
step('resolveSoa', (d) => dns.resolveSoa('soa.test', cb('resolveSoa', d)));
step('resolveCaa', (d) => dns.resolveCaa('caa.test', cb('resolveCaa', d)));
step('resolveNaptr', (d) => dns.resolveNaptr('naptr.test', cb('resolveNaptr', d)));
step('resolvePtr', (d) => dns.resolvePtr('1.2.0.192.in-addr.arpa', cb('resolvePtr', d)));
step('resolve MX by rrtype', (d) => dns.resolve('mx.test', 'MX', cb('resolve MX', d)));
step('reverse', (d) => dns.reverse('192.0.2.1', cb('reverse', d)));
step('truncated -> tcp', (d) => dns.resolveTxt('big.test', (err, r) => {
  console.log('big.test', err ? errInfo(err) : r.length + ' records, first ' + show(r[0]));
  d();
}));
step('nxdomain', (d) => dns.resolve4('nx.test', cb('nx', d)));
step('nodata', (d) => dns.resolve4('empty.test', cb('nodata', d)));
step('nodata mx', (d) => dns.resolveMx('a.test', cb('nodata mx', d)));
step('servfail', (d) => dns.resolve4('fail.test', cb('servfail', d)));
step('refused', (d) => dns.resolveTxt('refused.test', cb('refused', d)));
step('bad rrtype', (d) => {
  try { dns.resolve('a.test', 'BOGUS', () => {}); } catch (e) { console.log('bad rrtype', e.code, e.name); }
  d();
});
step('bad hostname type', (d) => {
  try { dns.resolve4(42, () => {}); } catch (e) { console.log('bad hostname', e.code, e.name); }
  d();
});
step('reverse invalid', (d) => {
  try { dns.reverse('not-an-ip', () => {}); console.log('no throw'); } catch (e) { console.log('reverse invalid', e.code, e.message); }
  d();
});
step('Resolver timeout', (d) => {
  const r = new dns.Resolver({ timeout: 100, tries: 1 });
  r.setServers([server]);
  r.resolve4('slow.test', cb('timeout', d));
});
step('Resolver servers', (d) => {
  const r = new dns.Resolver();
  r.setServers(['127.0.0.1', '[::1]:5353', '192.0.2.53:8053']);
  console.log('resolver servers', show(r.getServers()));
  r.setServers([server]);
  r.resolveMx('mx.test', cb('resolver mx', d));
});
step('Resolver cancel', (d) => {
  const r = new dns.Resolver({ timeout: 2000, tries: 1 });
  r.setServers([server]);
  r.resolve4('slow.test', (err) => {
    console.log('cancelled', err.code, err.message);
    d();
  });
  r.cancel();
});
step('setServers validation', (d) => {
  try { dns.setServers(['not an ip']); } catch (e) { console.log('setServers', e.code, e.name); }
  try { dns.setServers('x'); } catch (e) { console.log('setServers type', e.code); }
  d();
});
step('promises', (d) => {
  const p = dns.promises;
  p.setServers([server]);
  Promise.all([
    p.resolve4('a.test'),
    p.resolveMx('mx.test'),
    p.resolve('txt.test', 'TXT'),
    p.reverse('192.0.2.1'),
    p.resolveAny('any.test'),
  ]).then((all) => {
    for (const r of all) console.log('promise', show(r));
    return p.resolve4('nx.test');
  }).catch((e) => {
    console.log('promise error', errInfo(e));
    const r = new p.Resolver();
    r.setServers([server]);
    return r.resolveSrv('srv.test');
  }).then((srv) => {
    console.log('promise Resolver', show(srv));
    d();
  });
});
step('resolveAny', (d) => dns.resolveAny('any.test', cb('resolveAny', d)));
step('constants', (d) => {
  console.log([dns.NODATA, dns.NOTFOUND, dns.SERVFAIL, dns.REFUSED, dns.TIMEOUT, dns.CANCELLED, dns.BADNAME].join(','));
  d();
});

(function run(i) {
  if (i === steps.length) return;
  steps[i][1](() => run(i + 1));
})(0);
