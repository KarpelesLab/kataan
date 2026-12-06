// Event-loop ordering that Node makes deterministic: nextTick before
// promise jobs after the main module, checkpoints after every callback,
// immediates before timers inside I/O and timer callbacks, interval
// rescheduling, Timeout objects, unref, beforeExit.
const fs = require('fs');
const log = (s) => console.log(s);

Promise.resolve().then(() => {
  log('promise 1');
  process.nextTick(() => log('tick from promise'));
}).then(() => log('promise 2'));
process.nextTick(() => {
  log('tick 1');
  Promise.resolve().then(() => log('promise from tick'));
  process.nextTick(() => log('tick from tick'));
});
queueMicrotask(() => log('microtask'));

// Timers, started once the I/O section is done.
function timers() {
  setTimeout(() => {
    log('timeout 1');
    process.nextTick(() => log('tick in timeout 1'));
    Promise.resolve().then(() => log('promise in timeout 1'));
  }, 5);
  setTimeout(() => log('timeout 2 (same delay)'), 5);
  setTimeout(() => {
    log('timeout 20');
    setTimeout(() => log('timeout from timeout'), 0);
    setImmediate(() => log('immediate from timeout'));
    // (Started here, not beside the 20 ms timeout: due 60 ms after this
    // callback ran, it follows the 1 ms timeout even if the process stalls,
    // whereas an interval started with the others would overtake it once a
    // stall made both due in the same timers phase — as in Node.)
    let n = 0;
    const iv = setInterval(() => {
      n++;
      log('interval ' + n);
      if (n === 3) clearInterval(iv);
    }, 60);
  }, 20);
}

fs.readFile(__filename, 'utf8', (err, text) => {
  log('readFile ' + (err === null) + ' ' + text.startsWith('// Event-loop'));
  setTimeout(() => { log('timeout from io'); timers(); }, 0);
  setImmediate(() => {
    log('immediate from io');
    process.nextTick(() => log('tick from immediate'));
  });
  process.nextTick(() => log('tick from io'));
});

const t = setTimeout(() => log('never: cleared through its primitive'), 1);
clearTimeout(+t);
log(typeof t + ' ' + (typeof t.ref) + ' ' + t.hasRef() + ' ' + (t.unref() === t) + ' ' + t.hasRef());
t.ref();
const u = setTimeout(() => log('never: unref keeps nothing alive'), 100000);
u.unref();
const im = setImmediate(() => log('never: cleared immediate'));
clearImmediate(im);

let before = 0;
process.on('beforeExit', (code) => {
  before++;
  log('beforeExit ' + code + ' #' + before);
  if (before === 1) setTimeout(() => log('timer from beforeExit'), 1);
});
process.on('exit', (code) => log('exit ' + code));
log('sync end');
