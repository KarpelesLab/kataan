// No 'unhandledRejection' listener (the default `throw` mode): a rejection
// nothing handles becomes an uncaught exception — an
// ERR_UNHANDLED_REJECTION error for a non-Error reason — which an
// 'uncaughtException' listener sees with origin 'unhandledRejection'. The
// second one has no listener left: printed, exit code 1.
process.on('exit', (code) => console.log('exit', code));
function first(e, origin) {
  console.log('caught', origin, e.code, e.name, JSON.stringify(e.message.slice(-31)));
  process.off('uncaughtException', first);
  setTimeout(() => {
    console.log('second');
    Promise.reject(new Error('second rejection'));
  }, 1);
}
process.on('uncaughtException', first);
Promise.reject('plain reason');
setTimeout(() => console.log('never'), 10000);
