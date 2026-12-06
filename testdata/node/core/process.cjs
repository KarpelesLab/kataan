// process as an EventEmitter, stdio writes, exitCode / exit().
process.stdout.write('a');
process.stdout.write(Buffer.from('b\n'));
const EventEmitter = require('events');
console.log(process instanceof EventEmitter, typeof process.hrtime(), typeof process.hrtime.bigint(), process.uptime() >= 0);
process.on('exit', (code) => console.log('exit', code, process.exitCode));
require('node:timers/promises').setTimeout(1, 'later').then((v) => {
  console.log('timer', v);
  process.exit(7);
  console.log('unreached');
});
