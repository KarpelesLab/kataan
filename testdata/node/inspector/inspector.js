// node:inspector / node:inspector/promises with no inspector active (Kataan
// has no debugger protocol): url() is undefined, open() cannot start one,
// waitForDebugger() needs an active one, a Session cannot connect and
// cannot post before connecting, the inspector console is silent.
const inspector = require('inspector');
const ip = require('inspector/promises');

const show = (label, f) => {
  try { console.log(label, 'returned', f()); }
  catch (e) { console.log(label, 'threw', e.code, e.message); }
};

console.log(Object.keys(inspector).sort().join(','));
console.log(Object.keys(ip).sort().join(','));
console.log(inspector.url());
show('waitForDebugger', () => inspector.waitForDebugger());
show('close', () => inspector.close());
show('open', () => inspector.open(0));

const s = new inspector.Session();
console.log(s instanceof require('events'), typeof s.on);
show('post', () => s.post('Runtime.evaluate', { expression: '1' }, () => {}));
show('post bad method', () => s.post(1));
show('connectToMainThread', () => s.connectToMainThread());
show('connect', () => s.connect());
show('disconnect', () => s.disconnect());

console.log(Object.keys(inspector.console).sort().join(','));
inspector.console.log('not shown: no frontend');
console.log(Object.keys(inspector.Network).sort().join(','));
inspector.Network.requestWillBeSent({});

const ps = new ip.Session();
console.log(ps instanceof inspector.Session, ip.Session === inspector.Session);
ps.post('Runtime.evaluate', { expression: '1' }).then(
  () => console.log('resolved?'),
  (e) => console.log('promises post rejected', e.code, e.message)
);
