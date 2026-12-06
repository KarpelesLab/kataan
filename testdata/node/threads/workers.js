// worker_threads messaging: workerData with a transferList, ports
// transferred to a worker, transfer lists both ways, BroadcastChannel across
// threads, environment data, eval workers and resourceLimits.
const { Worker, MessageChannel, BroadcastChannel, setEnvironmentData } = require('worker_threads');
const path = require('path');

const once = (em, ev) => new Promise((resolve) => em.once(ev, resolve));

async function main() {
  setEnvironmentData('shared', { from: 'main' });
  const buf = new ArrayBuffer(4);
  new Uint8Array(buf)[0] = 9;
  const w = new Worker(path.join(__dirname, 'worker', 'ports.js'), {
    workerData: { label: 'data', buf }, transferList: [buf],
  });
  console.log('workerData buffer moved', buf.byteLength);
  const hello = await once(w, 'message');
  console.log('hello', JSON.stringify(hello));

  // A port to the worker: it answers on the port.
  const { port1, port2 } = new MessageChannel();
  w.postMessage({ kind: 'port', port: port2, value: [1, 2] }, [port2]);
  const viaPort = await once(port1, 'message');
  console.log('via port', JSON.stringify(viaPort));
  const closed = once(port1, 'close');
  port1.postMessage('done');
  await closed;
  console.log('port closed by the worker');

  // Transfer lists both ways.
  const big = new Uint8Array([1, 2, 3, 4]).buffer;
  w.postMessage({ kind: 'buffer', buf: big }, [big]);
  console.log('sent buffer detached', big.byteLength);
  const back = await once(w, 'message');
  console.log('buffer back', back.sum, back.buf.byteLength);

  // A structured clone round trip through the worker.
  const shared = { s: 1 };
  const value = { m: new Map([[1, shared]]), set: new Set([shared]), d: new Date(0), e: new TypeError('te'), b: 10n, shared };
  w.postMessage({ kind: 'clone', value });
  const cb = (await once(w, 'message')).value;
  console.log('clone back', cb.m.get(1) === cb.shared, [...cb.set][0] === cb.shared, cb.d.getTime(), cb.e instanceof TypeError, cb.e.message, cb.b);
  try { w.postMessage({ f() {} }); } catch (e) { console.log('uncloneable', e.name); }

  // BroadcastChannel across threads.
  const bc = new BroadcastChannel('threads');
  const bcReply = new Promise((resolve) => { bc.onmessage = (e) => resolve(e.data); });
  bc.postMessage('ping');
  console.log('broadcast reply', JSON.stringify(await bcReply));
  bc.close();

  w.postMessage({ kind: 'bye' });
  console.log('exit', await once(w, 'exit'));
  // Posting to an exited worker is ignored.
  w.postMessage('late');

  // eval: true runs a source string; resourceLimits are reported.
  const ev = new Worker(`
    const { parentPort, workerData, resourceLimits } = require('worker_threads');
    parentPort.postMessage({ twice: workerData * 2, file: __filename, limit: resourceLimits.maxOldGenerationSizeMb, path: typeof require('path').join });
  `, { eval: true, workerData: 21, resourceLimits: { maxOldGenerationSizeMb: 64 } });
  console.log('limits', ev.resourceLimits.maxOldGenerationSizeMb, Object.keys(ev.resourceLimits).sort().join());
  console.log('eval worker', JSON.stringify(await once(ev, 'message')));
  console.log('eval exit', await once(ev, 'exit'), JSON.stringify(ev.resourceLimits));

  // An eval worker's uncaught error reaches 'error'.
  const bad = new Worker('throw new RangeError("from eval")', { eval: true });
  const err = await once(bad, 'error');
  console.log('eval error', err instanceof RangeError, err.message, await once(bad, 'exit'));
}
main();
