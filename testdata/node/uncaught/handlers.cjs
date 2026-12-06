// process 'uncaughtException' / 'uncaughtExceptionMonitor' /
// 'unhandledRejection' / 'rejectionHandled' with listeners installed: the
// program carries on after each, and process.exitCode decides the exit.
const seen = [];
function name(e) { return e instanceof Error ? e.name + ': ' + e.message : typeof e + ' ' + String(e); }
process.on('uncaughtExceptionMonitor', (e, origin) => console.log('monitor', origin, name(e)));
process.on('uncaughtException', (e, origin) => console.log('uncaught', origin, name(e)));
process.on('unhandledRejection', (reason, p) => {
  console.log('unhandledRejection', name(reason), p instanceof Promise);
  seen.push(p);
});
process.on('rejectionHandled', (p) => console.log('rejectionHandled', seen.indexOf(p)));
process.on('exit', (code) => console.log('exit', code, process.exitCode));

// Handled within the same turn: never reported.
const quick = Promise.reject(new Error('quick'));
Promise.resolve().then(() => quick.catch(() => console.log('quick caught')));

// Reported, then handled late (in a later turn).
const late = Promise.reject(new RangeError('late'));

// An async function that throws; a rejection with a non-Error reason.
(async function boom() { throw new TypeError('async'); })();
Promise.reject(42);

// Throws from callbacks of each kind (each turn scheduled by the one
// before, so their order does not depend on timing).
setImmediate(() => {
  setTimeout(() => {
    setTimeout(() => {
      late.catch((e) => console.log('late caught', e.message));
      setTimeout(() => {
        console.log('still running');
        process.exitCode = 3;
      }, 1);
    }, 1);
    throw new Error('from timeout');
  }, 1);
  throw new Error('from immediate');
});
process.nextTick(() => { throw new Error('from nextTick'); });
queueMicrotask(() => { throw new Error('from microtask'); });

// A throw that ends the main module.
console.log('main end');
throw new Error('from main');
