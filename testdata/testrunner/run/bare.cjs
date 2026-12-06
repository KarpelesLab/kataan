try { require('test'); console.log('loaded'); } catch (e) { console.log(e.code); }
console.log(typeof require('node:test').describe);
