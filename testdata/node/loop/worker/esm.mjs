import { parentPort, workerData } from 'node:worker_threads';
parentPort.postMessage(workerData.map((x) => x * 2).join('+'));
