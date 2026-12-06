exports.done = false;
const b = require('./cycle-b');
exports.sawB = b.done;
exports.bSawA = b.sawA;
exports.done = true;
