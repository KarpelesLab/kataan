// The worker side of threads/workers.js.
const { parentPort, workerData, getEnvironmentData, isMainThread, threadId, BroadcastChannel } = require('worker_threads');

parentPort.postMessage({
  kind: 'hello', isMainThread, threadId: threadId > 0, env: getEnvironmentData('shared'),
  data: workerData.label, bufLen: workerData.buf.byteLength, first: new Uint8Array(workerData.buf)[0],
});

const bc = new BroadcastChannel('threads');
bc.onmessage = (e) => {
  bc.postMessage({ from: 'worker', echo: e.data });
  bc.close();
};

parentPort.on('message', (msg) => {
  if (msg.kind === 'port') {
    // A port transferred from the parent: answer on it, then close it.
    msg.port.postMessage({ kind: 'via port', got: msg.value });
    msg.port.on('message', (m) => {
      if (m === 'done') msg.port.close();
    });
  } else if (msg.kind === 'buffer') {
    const view = new Uint8Array(msg.buf);
    parentPort.postMessage({ kind: 'buffer back', sum: view.reduce((a, b) => a + b, 0), buf: msg.buf }, [msg.buf]);
  } else if (msg.kind === 'clone') {
    parentPort.postMessage({ kind: 'clone back', value: msg.value });
  } else if (msg.kind === 'bye') {
    parentPort.close();
  }
});
