const lib = require('./lib.cjs');
console.log('mix-cjs', lib.value());
import('./esm.mjs').then((m) => console.log('mix-esm', m.fromCjs, m.default));
