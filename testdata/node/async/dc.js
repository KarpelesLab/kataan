// diagnostics_channel: channels and their subscribers, the Channel /
// ActiveChannel switch, a subscriber's throw reported as uncaught, stores
// (bindStore / runStores over AsyncLocalStorage) and tracing channels
// (traceSync / tracePromise / traceCallback event order).
'use strict';
const dc = require('node:diagnostics_channel');
const { AsyncLocalStorage } = require('node:async_hooks');
const ch = dc.channel('a');
console.log(ch === dc.channel('a'), ch.name, ch.hasSubscribers, ch instanceof dc.Channel, ch.constructor.name);
console.log(Object.getOwnPropertyNames(dc.Channel.prototype).sort().join());
console.log(Object.getOwnPropertyNames(dc.Channel).sort().join());
console.log(Object.keys(ch), require('util').inspect(ch));
const fn = (m, n) => console.log('got', m, n);
ch.subscribe(fn);
console.log(ch.hasSubscribers, dc.hasSubscribers('a'), Object.getPrototypeOf(ch) === dc.Channel.prototype, ch.constructor.name);
ch.publish({ x: 1 });
console.log(ch.unsubscribe(fn), ch.unsubscribe(fn), ch.hasSubscribers);
console.log(dc.subscribe('b', fn), dc.hasSubscribers('b'));
dc.channel('b').publish(2);
console.log(dc.unsubscribe('b', fn), dc.unsubscribe('b', fn), dc.unsubscribe('zz', fn));
const sym = Symbol('s');
const cs = dc.channel(sym); console.log(cs.name === sym);
try { dc.channel(5); } catch (e) { console.log(e.name, e.code, e.message); }
try { ch.subscribe(5); } catch (e) { console.log(e.name, e.code, e.message); }
// errors in subscribers
ch.subscribe(() => { throw new Error('boom'); });
ch.subscribe((m) => console.log('second', m));
process.on('uncaughtException', (e) => console.log('uncaught', e.message));
ch.publish('p');
console.log('after publish');
// bindStore
const als = new AsyncLocalStorage();
const c2 = dc.channel('c2');
c2.bindStore(als, (m) => ({ wrapped: m }));
console.log(c2.hasSubscribers);
c2.runStores('msg', function (a) { console.log('inside', als.getStore(), a, this); return 7; }, { t: 1 }, 'arg');
console.log(als.getStore(), c2.unbindStore(als), c2.unbindStore(als), c2.hasSubscribers);
// tracing channel
const tc = dc.tracingChannel('tc');
console.log(Object.keys(tc), tc.start.name, tc.hasSubscribers);
console.log(Object.getOwnPropertyNames(Object.getPrototypeOf(tc)).sort().join());
const ev = [];
const handlers = {
  start: (m) => ev.push('start ' + JSON.stringify(m)),
  end: (m) => ev.push('end ' + JSON.stringify(m)),
  asyncStart: (m) => ev.push('asyncStart ' + JSON.stringify(m)),
  asyncEnd: (m) => ev.push('asyncEnd ' + JSON.stringify(m)),
  error: (m) => ev.push('error ' + m.error.message),
};
tc.subscribe(handlers);
console.log(tc.hasSubscribers);
console.log(tc.traceSync((a, b) => a + b, { id: 1 }, null, 2, 3));
try { tc.traceSync(() => { throw new Error('sync fail'); }, { id: 2 }); } catch (e) { console.log('caught', e.message); }
tc.traceCallback((x, cb) => { setTimeout(() => cb(null, x * 2)); }, 1, { id: 3 }, null, 21, (err, r) => { ev.push('cb ' + r); });
tc.traceCallback((cb) => { setTimeout(() => cb(new Error('cb fail'))); }, 0, { id: 4 }, null, (err) => { ev.push('cb err ' + err.message); });
tc.tracePromise(async (x) => x + 1, { id: 5 }, null, 41).then((v) => ev.push('promise ' + v));
tc.tracePromise(async () => { throw new Error('p fail'); }, { id: 6 }).catch((e) => ev.push('promise err ' + e.message));
setTimeout(() => {
  console.log(ev.join('\n'));
  console.log(tc.unsubscribe(handlers), tc.hasSubscribers, tc.unsubscribe(handlers));
  const tc2 = dc.tracingChannel({ start: dc.channel('x:start'), end: dc.channel('x:end'), asyncStart: dc.channel('x:as'), asyncEnd: dc.channel('x:ae'), error: dc.channel('x:err') });
  console.log(tc2.start.name, tc2.asyncStart.name);
  try { dc.tracingChannel(5); } catch (e) { console.log(e.name, e.code, e.message); }
  console.log(tc.traceSync(() => 'nosub'), typeof tc.tracePromise(async () => 1).then);
  try { tc.traceCallback(() => {}, 0, {}, null, 5); } catch (e) { console.log(e.name, e.code, e.message); }
  console.log(dc.channel('tracing:tc:start') === tc.start, dc.channel('tracing:tc:asyncStart') === tc.asyncStart);
  storesAcrossTracing();
}, 20);

// A store bound to a tracing channel's start is current through the traced
// function and its async continuation; asyncStart's store is current in the
// callback of traceCallback.
function storesAcrossTracing() {
  const als = new AsyncLocalStorage();
  const tc = dc.tracingChannel('stores');
  tc.start.bindStore(als, (ctx) => `span:${ctx.op}`);
  tc.asyncStart.bindStore(als, (ctx) => `cb:${ctx.op}`);
  tc.subscribe({ end: (ctx) => console.log('end sees', als.getStore(), ctx.op) });
  tc.tracePromise(async () => {
    console.log('traced sync part', als.getStore());
    await null;
    console.log('traced async part', als.getStore());
  }, { op: 'p' }).then(() => {
    console.log('after tracePromise', als.getStore());
    tc.traceCallback((cb) => setTimeout(cb, 1, null, 'v'), -1, { op: 'c' }, null, (err, v) => {
      console.log('callback', als.getStore(), v);
      console.log('unbind', tc.start.unbindStore(als), tc.asyncStart.unbindStore(als));
    });
    console.log('outside', als.getStore());
  });
}
