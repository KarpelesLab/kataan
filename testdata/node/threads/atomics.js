// SharedArrayBuffer + Atomics across worker threads: the memory is shared,
// not copied; Atomics.wait in one thread is woken by Atomics.notify in
// another; Atomics.add from several workers; Atomics.waitAsync; terminate()
// ends a worker blocked in Atomics.wait; a shared WebAssembly.Memory's
// buffer crosses the same way.
const { Worker } = require('worker_threads');
const path = require('path');

const file = path.join(__dirname, 'worker', 'atomics.js');
const once = (em, ev) => new Promise((resolve) => em.once(ev, resolve));

async function main() {
  const sab = new SharedArrayBuffer(64);
  const ia = new Int32Array(sab);
  const mem = new WebAssembly.Memory({ initial: 1, maximum: 1, shared: true });
  console.log('wasm memory buffer shared', mem.buffer instanceof SharedArrayBuffer);

  const w = new Worker(file);
  const done = once(w, 'message');
  w.postMessage({ sab, mem: mem.buffer, memory: mem });
  // The worker raises slot 0; this blocks until it did (or sees it raised).
  Atomics.wait(ia, 0, 0);
  console.log('payload', Atomics.load(ia, 1));
  // A waitAsync that the worker's notify settles.
  const asyncWait = Atomics.waitAsync(ia, 6, 0);
  // Answer, then wake the worker's wait on slot 3 once it is parked there.
  Atomics.store(ia, 2, 7);
  Atomics.notify(ia, 2);
  let woken = 0;
  while ((woken = Atomics.notify(ia, 3, 1)) === 0) Atomics.wait(ia, 4, 0, 1);
  console.log('woke the worker', woken);
  const reply = await done;
  console.log('worker saw', reply.answer, reply.wait);
  console.log('waitAsync', asyncWait.async, await asyncWait.value);
  console.log('wasm memory written by the worker', new Uint8Array(mem.buffer)[10], new Uint8Array(mem.buffer)[11]);
  console.log('exit', await once(w, 'exit'));

  // Four workers add 1000 each to one counter.
  const adders = [];
  for (let i = 0; i < 4; i++) {
    const a = new Worker(file, { workerData: { role: 'adder', sab } });
    adders.push(once(a, 'exit'));
  }
  await Promise.all(adders);
  console.log('counter', Atomics.load(ia, 5));

  // terminate() ends a worker blocked in Atomics.wait.
  const s = new Worker(file, { workerData: { role: 'sleeper', sab } });
  const msgs = [];
  s.on('message', (m) => msgs.push(m));
  await new Promise((resolve) => s.once('message', resolve));
  console.log('terminated', await s.terminate(), msgs.join());
}
main();
