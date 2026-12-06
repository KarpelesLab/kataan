const { parentPort, workerData, isMainThread, threadId } = require('worker_threads');
parentPort.postMessage({ workerData, isMainThread, threadIdIsNumber: typeof threadId === 'number' && threadId > 0 });
parentPort.on('message', (m) => {
  if (m === 'bye') parentPort.close();
  else parentPort.postMessage(m);
});
