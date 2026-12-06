// MessageChannel / MessagePort / BroadcastChannel on one thread, and the
// EventTarget / Event / MessageEvent they are built on.
const wt = require('worker_threads');
const { MessageChannel, MessagePort, BroadcastChannel, receiveMessageOnPort } = wt;
const log = (...a) => console.log(...a);

log('globals', MessageChannel === globalThis.MessageChannel, MessagePort === globalThis.MessagePort,
  BroadcastChannel === globalThis.BroadcastChannel, typeof EventTarget, typeof Event, typeof MessageEvent);

// EventTarget basics.
const et = new EventTarget();
const seen = [];
const h1 = (e) => seen.push(`h1:${e.type}:${e.target === et}:${e.eventPhase}`);
et.addEventListener('ping', h1);
et.addEventListener('ping', h1); // a duplicate is ignored
et.addEventListener('ping', () => seen.push('once'), { once: true });
et.addEventListener('ping', { handleEvent(e) { seen.push(`obj:${e.type}`); } });
log('dispatch', et.dispatchEvent(new Event('ping')), et.dispatchEvent(new Event('ping')), seen.join(' '));
et.removeEventListener('ping', h1);
const c = new Event('c', { cancelable: true });
et.addEventListener('c', (e) => { e.preventDefault(); e.stopImmediatePropagation(); });
et.addEventListener('c', () => log('not called'));
log('cancel', et.dispatchEvent(c), c.defaultPrevented, c.cancelable, c.bubbles, Event.AT_TARGET);
const ac = new AbortController();
et.addEventListener('sig', () => log('signal listener ran'), { signal: ac.signal });
ac.abort();
et.dispatchEvent(new Event('sig'));
const me = new MessageEvent('message', { data: { d: 1 }, origin: 'o', lastEventId: 'l' });
log('message event', me instanceof Event, JSON.stringify(me.data), me.origin, me.lastEventId, me.ports.length, me.source);
try { new Event(); } catch (e) { log('event needs type', e.name); }
try { new MessagePort(); } catch (e) { log('port ctor', e.name, e.message); }

// Messages, in order, to `on` and `addEventListener` listeners; close on
// both ends after what was sent.
const { port1, port2 } = new MessageChannel();
port2.on('message', (m) => {
  log('on message', JSON.stringify(m));
});
port2.addEventListener('message', (e) => log('event', e.constructor.name, e.type, JSON.stringify(e.data), e.target === port2, e.ports.length));
port1.postMessage({ a: 1 });
port1.postMessage('two');
port1.on('close', () => log('port1 close'));
port2.on('close', () => { log('port2 close'); startLate(); });

// `onmessage` starts the port.
const c2 = new MessageChannel();
c2.port2.onmessage = (e) => { log('onmessage', e.data, typeof c2.port2.onmessage); c2.port2.close(); };
c2.port1.postMessage(5);

// Messages queue until the port is started.
const c3 = new MessageChannel();
c3.port1.postMessage('queued 1');
c3.port1.postMessage('queued 2');
const startLate = () => {
  c3.port2.addEventListener('message', (e) => {
    log('late', e.data);
    if (e.data === 'queued 2') c3.port2.close();
  });
  c3.port2.start();
};

// receiveMessageOnPort, synchronously; a transfer list detaches buffers.
const c4 = new MessageChannel();
const ab = new ArrayBuffer(4);
new Uint8Array(ab)[0] = 3;
c4.port1.postMessage({ ab }, [ab]);
c4.port1.postMessage('second', { transfer: [] });
const r1 = receiveMessageOnPort(c4.port2);
log('receive', ab.byteLength, r1.message.ab.byteLength, new Uint8Array(r1.message.ab)[0],
  receiveMessageOnPort(c4.port2).message, receiveMessageOnPort(c4.port2));
try { c4.port1.postMessage(c4.port1, [c4.port1]); } catch (e) { log(e.name, e.message); }
try { c4.port1.postMessage(c4.port2); } catch (e) { log(e.name, e.message); }
try { c4.port1.postMessage(() => {}); } catch (e) { log(e.name, e.message); }
try { receiveMessageOnPort({}); } catch (e) { log('receive non-port', e.code); }
c4.port1.close();

// A port transferred through another channel keeps working, with what was
// queued on it.
const outer = new MessageChannel();
const inner = new MessageChannel();
inner.port1.postMessage('sent before the transfer');
outer.port1.postMessage({ port: inner.port2 }, [inner.port2]);
outer.port2.once('message', ({ port }) => {
  log('got port', port instanceof MessagePort, port !== inner.port2);
  port.on('message', (m) => {
    log('moved port', m);
    if (m === 'sent after') { port.close(); outer.port1.close(); setTimeout(() => port1.close(), 1); }
  });
  inner.port1.postMessage('sent after');
});
try { inner.port2.postMessage('on a detached port'); log('detached post ignored'); } catch (e) { log(e.name); }

// BroadcastChannel: every other channel of the same name, not itself.
const bc1 = new BroadcastChannel('chan');
const bc2 = new BroadcastChannel('chan');
const bc3 = new BroadcastChannel('other');
bc3.onmessage = () => log('bc3 got a message for another name');
bc1.onmessage = () => log('bc1 got its own message');
bc2.onmessage = (e) => {
  log('bc2', JSON.stringify(e.data), e.constructor.name, bc2.name);
  bc1.close(); bc2.close(); bc3.close();
  try { bc1.postMessage(1); } catch (err) { log('closed bc', err.name); }
};
bc1.postMessage({ hi: [1, 2] });

// An unref'd port with a listener does not keep the program alive.
const idle = new MessageChannel();
idle.port1.on('message', () => {});
idle.port1.unref();
log('hasRef', idle.port1.hasRef());
