const { parentPort } = require('worker_threads');
process.on('exit', (c) => parentPort.postMessage('exit event ' + c));
parentPort.postMessage('argv ' + process.argv.slice(2).join(' '));
process.exit(7);
parentPort.postMessage('not reached');
