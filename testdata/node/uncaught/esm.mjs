// An ES module's top-level throw goes to 'uncaughtException' too; awaited
// rejections are handled.
import process from 'node:process';
process.on('uncaughtException', (e, origin) => console.log('uncaught', origin, e.message));
process.on('exit', (code) => console.log('exit', code));
try {
  await Promise.reject(new Error('awaited'));
} catch (e) {
  console.log('caught', e.message);
}
setTimeout(() => console.log('timer after'), 1);
throw new Error('module top level');
