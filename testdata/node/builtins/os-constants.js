// `os.constants` and `node:constants`' keys, as Linux numbers them (the
// test runs on Linux only).
'use strict';
const os = require('os');
for (const [k, v] of Object.entries(os.constants)) console.log(k, JSON.stringify(v));
const c = require('constants');
const fs = require('fs');
console.log(Object.keys(c).length, Object.keys(c).sort().join());
console.log(Object.keys(fs.constants).length, Object.keys(fs.constants).sort().join());
