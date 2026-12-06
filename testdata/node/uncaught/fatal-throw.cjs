// No 'uncaughtException' listener: a throw from a timer prints the error on
// stderr and exits with code 1 (overriding process.exitCode); 'exit'
// listeners still run, and nothing else scheduled does.
process.exitCode = 5;
process.on('uncaughtExceptionMonitor', (e, origin) => console.log('monitor', origin, e.message));
process.on('exit', (code) => console.log('exit', code, process.exitCode));
setTimeout(() => {
  console.log('before throw');
  const e = new Error('fatal boom');
  e.code = 'E_FATAL';
  throw e;
}, 1);
setTimeout(() => console.log('never'), 10000);
