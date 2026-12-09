// node:domain's synchronous surface: the module's shape, the domain stack
// (enter / exit / run), members (add / remove), bind / intercept, emitter
// 'error' routing, and the capture-callback exclusion.
'use strict';
console.log('pd before', process.domain, 'domain' in process);
process.setUncaughtExceptionCaptureCallback(() => {});
console.log('has capture', process.hasUncaughtExceptionCaptureCallback());
try { process.setUncaughtExceptionCaptureCallback(() => {}); } catch (e) { console.log(e.code, e.message); }
try { process.setUncaughtExceptionCaptureCallback(5); } catch (e) { console.log(e.code, e.message); }
try { require('domain'); } catch (e) { console.log(e.code, e.message); }
process.setUncaughtExceptionCaptureCallback(null);
console.log('has capture', process.hasUncaughtExceptionCaptureCallback());

const domain = require('domain');
const EE = require('events');
console.log(Object.keys(domain).sort().join(','), EE.usingDomains);
console.log('active', domain.active, domain._stack.length);
try { process.setUncaughtExceptionCaptureCallback(() => {}); } catch (e) { console.log(e.code, e.message); }
console.log('has capture', process.hasUncaughtExceptionCaptureCallback());

const d = domain.create();
console.log(Object.keys(d).join(','), d.members.length, d instanceof EE, d instanceof domain.Domain);
console.log(domain.createDomain === domain.create, typeof d.dispose, typeof d._errorHandler);
d.on('error', (e) => console.log('d caught', String(e), Object.keys(e).join(','),
  e.domain === d, e.domainThrown, process.domain === d, domain._stack.length));

// The stack.
const r = d.run(function (a, b) {
  console.log('in run', this === d, a, b, process.domain === d, domain.active === d, domain._stack.length);
  return a + b;
}, 2, 3);
console.log('run ret', r, process.domain, domain.active);
d.enter(); d.enter();
console.log('twice', domain._stack.length);
d.exit();
console.log('exit drops the last', domain._stack.length, process.domain === d);
d.exit();
console.log('and the first', domain._stack.length, process.domain);
d.exit();
console.log('exit when out ok');
const o = domain.create();
o.on('error', (e) => console.log('o caught', e.message));
o.enter(); d.enter();
console.log('nested', domain._stack.length, domain._stack[0] === o, process.domain === d);
o.exit();
console.log('outer exit leaves inner too', domain._stack.length, process.domain);

// Members.
let made;
d.run(() => { made = new EE(); });
console.log('made in run', made.domain === d, Object.keys(made).join(','),
  Object.getOwnPropertyDescriptor(made, 'domain').enumerable, d.members.length);
const outside = new EE();
console.log('outside', outside.domain);
d.add(outside);
console.log('added', outside.domain === d, d.members.length, d.members[0] === outside);
o.add(outside);
console.log('moved', outside.domain === o, d.members.length, o.members.length);
o.remove(outside);
console.log('removed', outside.domain, o.members.length);

// Emitters.
outside.on('x', function () { console.log('in x', process.domain === d, domain._stack.length); });
d.add(outside);
outside.emit('x');
console.log('after x', domain._stack.length, process.domain);
console.log('emit error ret', outside.emit('error', new Error('emitted')));
console.log('emit error ret', made.emit('error', new Error('made')));
o.enter();
console.log('ret', outside.emit('error', new Error('E1')), domain._stack.length, process.domain === o);
d.enter();
console.log('ret', outside.emit('error', new Error('E2')), domain._stack.length, process.domain === d);
o.exit();
const plain = { message: 'plain' };
outside.emit('error', plain);
console.log(Object.keys(plain).join(','));
outside.on('error', (e) => console.log('own listener', e.message, Object.keys(e).length));
outside.emit('error', new Error('own'));
const lone = domain.create();
const em3 = new EE();
lone.add(em3);
try { em3.emit('error', new Error('E3')); } catch (e) { console.log('threw', e.message, Object.keys(e).join(','), e.domain === lone); }

// bind / intercept.
const b = d.bind(function (a, bb) {
  console.log('bound', this && this.k, a, bb, process.domain === d);
  return 7;
});
console.log('bind ret', b.call({ k: 'K' }, 1, 2), b.domain === d, process.domain);
const ic = d.intercept(function (a, bb) {
  console.log('intercepted', a, bb, process.domain === d);
  return 8;
});
console.log('ic ret', ic(null, 1, 2));
console.log('ic ret', ic('str', 1, 2));
console.log('ic err', ic(new Error('icerr'), 1));
const e2 = new Error('icerr2');
ic(e2);
console.log(e2.domainBound !== undefined, e2.domainThrown, e2.domain === d);
console.log('end', domain._stack.length, process.domain);
