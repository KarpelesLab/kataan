// Backpressure towards a child: while the parent's stream for the child's
// stdout is paused (and full), the parent stops reading the pipe, so the
// child blocks in its write; resuming lets it finish. The child is this
// runtime itself (process.execPath) running child-pause-writer.js.
const { spawn } = require('child_process');
const path = require('path');

const TOTAL = 64 * 1024 * 64; // 4 MiB: far more than a pipe and a stream hold
const child = spawn(process.execPath, [path.join(__dirname, 'child-pause-writer.js'), String(TOTAL)], {
  stdio: ['ignore', 'pipe', 'pipe'],
});
let received = 0;
let err = '';
child.stderr.setEncoding('utf8');
child.stderr.on('data', (c) => { err += c; });
child.stdout.pause();

setTimeout(() => {
  // Whatever the machine's speed, the child cannot have written everything.
  console.log('child finished while paused:', err.includes('done'));
  console.log('buffered less than total:', child.stdout.readableLength < TOTAL);
  child.stdout.on('data', (c) => { received += c.length; });
  child.stdout.resume();
}, 500);

child.on('close', (code) => {
  console.log('received all:', received === TOTAL, 'exit', code);
  console.log('child said:', err.trim());
});
