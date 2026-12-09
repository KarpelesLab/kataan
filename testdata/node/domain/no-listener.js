// A throw in a domain without 'error' listeners, and no 'uncaughtException'
// listener: the usual fatal report and exit code 1, after the 'exit' event.
'use strict';
const domain = require('domain');
const d = domain.create();
process.on('exit', (c) => console.log('exit event', c, process.domain === d, domain._stack.length));
d.run(() => setTimeout(() => { throw new Error('unhandled in a domain'); }, 1));
