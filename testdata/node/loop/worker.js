// worker_threads: a Worker runs a file on its own thread; messages cross as
// structured clones; errors, process.exit and terminate end a worker.
const { Worker, isMainThread, parentPort, workerData, threadId } = require('worker_threads');
const path = require('path');
const { pathToFileURL } = require('url');
const { inspect } = require('util');

const dir = path.join(__dirname, 'worker');

function once(w, ev) {
  return new Promise((resolve) => w.once(ev, resolve));
}

async function main() {
  console.log('main', isMainThread, parentPort, workerData, threadId);

  // workerData and an echo round trip of the cloneable kinds.
  const shared = { s: 1 };
  const cyc = { name: 'cyc' };
  cyc.self = cyc;
  const arr = [1, , 3];
  arr.extra = 'x';
  const data = {
    nums: [0, -0, NaN, Infinity, -Infinity, 1.5],
    big: 12345678901234567890n,
    str: 'héllo 😀',
    nil: null, undef: undefined, bool: true,
    date: new Date(0), re: /a+b/gi,
    map: new Map([[1, 'one'], ['k', { v: 2 }]]), set: new Set([1, 'two']),
    bytes: Buffer.from('hi'), f64: new Float64Array([1.5, -2]),
    ab: new Uint8Array([7, 8, 9]).buffer,
    err: new RangeError('bad range'),
    a: shared, b: shared, cyc, arr,
  };
  const w = new Worker(path.join(dir, 'echo.js'), { workerData: { hello: 'from main', n: 42 } });
  const events = [];
  w.on('online', () => events.push('online'));
  const first = await once(w, 'message');
  console.log('workerData seen by worker', JSON.stringify(first));
  w.postMessage(data);
  const back = await once(w, 'message');
  console.log('nums', back.nums.map((x) => (Object.is(x, -0) ? '-0' : String(x))).join(','));
  console.log('big', back.big, 'str', back.str === data.str, back.nil, back.undef, back.bool);
  console.log('date', back.date.toISOString(), 're', String(back.re));
  console.log('map', [...back.map.entries()].map((e) => JSON.stringify(e)).join(' '), 'set', [...back.set].join(','));
  console.log('bytes', back.bytes.constructor.name, Array.from(back.bytes).join(','));
  console.log('f64', back.f64.constructor.name, Array.from(back.f64).join(','));
  console.log('ab', back.ab instanceof ArrayBuffer, Array.from(new Uint8Array(back.ab)).join(','));
  console.log('err', back.err instanceof RangeError, back.err.message, typeof back.err.stack);
  console.log('shared ref kept', back.a === back.b, 'cycle kept', back.cyc.self === back.cyc);
  console.log('array', back.arr.length, 1 in back.arr, back.arr.extra);
  // Uncloneable values.
  for (const bad of [() => {}, Symbol('s')]) {
    try { w.postMessage(bad); } catch (e) { console.log(e.name, e.message); }
  }

  w.postMessage('bye');
  const code = await once(w, 'exit');
  console.log('events', events.join(','), 'exit', code);

  // An uncaught error: 'error' then 'exit' 1.
  const thrower = new Worker(path.join(dir, 'throw.js'));
  const err = await once(thrower, 'error');
  console.log('error event', err instanceof TypeError, err.message.includes('null'));
  console.log('exit after error', await once(thrower, 'exit'));

  // process.exit in a worker ends only the worker.
  const exiter = new Worker(path.join(dir, 'exit.js'), { argv: ['a1'] });
  const msgs = [];
  exiter.on('message', (m) => msgs.push(m));
  console.log('exit code', await once(exiter, 'exit'), msgs.join(','));

  // terminate() stops a busy worker; a file: URL works as the filename.
  const busy = new Worker(pathToFileURL(path.join(dir, 'busy.js')));
  await once(busy, 'message');
  console.log('terminate resolved', await busy.terminate());

  // An ES module worker.
  const esm = new Worker(path.join(dir, 'esm.mjs'), { workerData: [1, 2, 3] });
  console.log('esm says', await once(esm, 'message'));
  console.log('esm exit', await once(esm, 'exit'));

  try { new Worker('relative.js'); } catch (e) { console.log(e.code); }
  console.log('done');
}
main();
