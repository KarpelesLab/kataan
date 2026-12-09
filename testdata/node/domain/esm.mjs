// node:domain from an ES module: the named exports and the default.
import domain, { create, createDomain, Domain, active, _stack } from 'node:domain';
import { EventEmitter } from 'node:events';
console.log(typeof create, createDomain === create, Domain === domain.Domain, active, Array.isArray(_stack));
const d = create();
d.on('error', (e) => console.log('caught', e.message, e.domainThrown));
console.log(d instanceof EventEmitter, EventEmitter.usingDomains);
d.run(() => {
  setTimeout(() => {
    console.log('in timer', process.domain === d);
    throw new Error('from esm');
  }, 1);
});
