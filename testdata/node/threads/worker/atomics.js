// The worker side of threads/atomics.js. Slots of the shared Int32Array:
// 0 ready flag, 1 payload, 2 main's answer, 3 a wait the main thread wakes,
// 5 counter, 6 waitAsync slot, 7 the final wait that terminate() ends.
const { parentPort, workerData } = require('worker_threads');

if (workerData && workerData.role === 'adder') {
  const ia = new Int32Array(workerData.sab);
  for (let i = 0; i < 1000; i++) Atomics.add(ia, 5, 1);
  parentPort.postMessage('added');
} else if (workerData && workerData.role === 'sleeper') {
  const ia = new Int32Array(workerData.sab);
  parentPort.postMessage('sleeping');
  Atomics.wait(ia, 7, 0);
  parentPort.postMessage('woke up (not expected)');
} else {
  parentPort.once('message', ({ sab, mem, memory }) => {
    const ia = new Int32Array(sab);
    // Publish a payload, then raise the ready flag and wake the main thread.
    Atomics.store(ia, 1, 42);
    Atomics.store(ia, 0, 1);
    Atomics.notify(ia, 0);
    // Wait for the main thread's answer (already there or not).
    Atomics.wait(ia, 2, 0);
    const answer = Atomics.load(ia, 2);
    // Block until the main thread wakes this very wait.
    const r = Atomics.wait(ia, 3, 0);
    // A shared WebAssembly.Memory's buffer, written here, read there.
    new Uint8Array(mem)[10] = 77;
    // The WebAssembly.Memory object itself crosses too (same bytes).
    new Uint8Array(memory.buffer)[11] = memory instanceof WebAssembly.Memory ? 88 : 1;
    // Wake the main thread's waitAsync.
    Atomics.store(ia, 6, 1);
    Atomics.notify(ia, 6);
    parentPort.postMessage({ answer, wait: r });
  });
}
