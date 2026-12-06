// An 'uncaughtException' listener that throws ends the process with code 7.
process.on('exit', (code) => console.log('exit', code));
process.on('uncaughtException', (e) => {
  console.log('handler', e.message);
  throw new Error('handler failed');
});
setTimeout(() => { throw new Error('first'); }, 1);
