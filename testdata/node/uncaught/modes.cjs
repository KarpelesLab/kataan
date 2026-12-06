// Run with NODE_OPTIONS=--unhandled-rejections=<mode>: what an unhandled
// rejection does in each mode (the test runs it under several).
process.on('exit', (code) => console.log('exit', code));
if (process.env.WITH_LISTENER) {
  process.on('unhandledRejection', (r) => console.log('listener', r.message));
}
process.on('uncaughtException', (e, origin) => console.log('uncaught', origin, e.message));
Promise.reject(new Error('rejected'));
setTimeout(() => console.log('after'), 5);
