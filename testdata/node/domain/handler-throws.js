// A domain 'error' listener that throws ends the process with exit code 7
// (no outer domain takes it: the stack is empty by then), without 'exit'.
'use strict';
const domain = require('domain');
const outer = domain.create();
const inner = domain.create();
outer.on('error', (e) => console.log('outer caught', e.message));
inner.on('error', (e) => {
  console.log('inner caught', e.message, domain._stack.length);
  throw new Error('rethrown ' + e.message);
});
process.on('exit', (c) => console.log('exit event', c));
outer.run(() => {
  inner.run(() => {
    setTimeout(() => { throw new Error('deep'); }, 1);
  });
});
