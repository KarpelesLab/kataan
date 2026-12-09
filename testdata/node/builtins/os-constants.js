// `os.constants` and `node:constants`' keys, as Linux numbers them (the
// test runs on Linux only).
'use strict';
const os = require('os');
for (const [k, v] of Object.entries(os.constants)) console.log(k, JSON.stringify(v));
const c = require('constants');
const fs = require('fs');
// (Node's `fs.constants` has eight `O_*` flags kataan's `fs` lacks.)
const missing = ['O_NOCTTY', 'O_DIRECTORY', 'O_NOATIME', 'O_NOFOLLOW', 'O_SYNC', 'O_DSYNC', 'O_DIRECT', 'O_NONBLOCK'];
console.log(Object.keys(c).filter((k) => !missing.includes(k)).sort().join());
console.log(Object.keys(fs.constants).filter((k) => !missing.includes(k)).sort().join());
