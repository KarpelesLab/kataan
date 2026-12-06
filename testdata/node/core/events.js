const EventEmitter = require('events');
const { once, EventEmitter: EE2 } = require('node:events');
console.log(EventEmitter === EE2, typeof once, EventEmitter.defaultMaxListeners);
const e = new EventEmitter();
const log = [];
e.on('newListener', (n) => log.push('new:' + String(n)));
e.on('x', (a, b) => log.push('x1 ' + a + b));
e.prependListener('x', () => log.push('x0'));
e.once('x', function () { log.push('once ' + (this === e)); });
console.log(e.emit('x', 1, 2), e.emit('x', 3, 4), e.emit('nothing'));
console.log(log.join('|'));
console.log(e.listenerCount('x'), e.eventNames(), e.listeners('x').length, e.rawListeners('x').length);
const f = () => log.push('f');
e.on('y', f); e.off('y', f); console.log(e.listenerCount('y'), e.emit('y'));
e.removeAllListeners('x'); console.log(e.listenerCount('x'));
try { e.emit('error', new Error('bad')); } catch (err) { console.log('thrown', err.message); }
try { e.emit('error', 'str'); } catch (err) { console.log('thrown', err.code, err.message); }
e.on('error', (err) => console.log('handled', err.message));
e.emit('error', new Error('ok'));
class Sub extends EventEmitter { constructor() { super(); this.k = 1; } }
const s = new Sub(); s.on('a', function () { console.log('sub', this.k, this instanceof EventEmitter); }); s.emit('a');
const m = new EventEmitter(); m.setMaxListeners(1); console.log(m.getMaxListeners());
m.on('z', () => {}); m.on('z', () => {});
once(e, 'go').then((args) => console.log('once resolved', args));
e.emit('go', 7, 8);
const e2 = new EventEmitter();
once(e2, 'never').catch((err) => console.log('once rejected', err.message));
e2.emit('error', new Error('kaput'));
try { e.on('q', 5); } catch (err) { console.log(err.code); }
const r = new EventEmitter();
r.on('removeListener', (n) => console.log('removed', n));
const g = () => {}; r.on('w', g); r.removeListener('w', g);
console.log(require('util').inherits !== undefined);
function Old() { EventEmitter.call(this); }
require('util').inherits(Old, EventEmitter);
const o = new Old(); o.on('h', (v) => console.log('old', v)); o.emit('h', 9);
(async () => {
  const ee = new EventEmitter();
  setTimeout(() => { ee.emit('tick', 1); ee.emit('tick', 2); ee.emit('end'); }, 1);
  const it = EventEmitter.on(ee, 'tick');
  let n = 0;
  for await (const [v] of it) { console.log('iter', v); if (++n === 2) break; }
})();
