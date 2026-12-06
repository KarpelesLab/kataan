// A relative import() resolves against the module that wrote it.
const load = require('./sub/lib.cjs');
load()
  .then((m) => console.log('nested', m.where))
  .then(() => import('./x.mjs'))
  .then((m) => console.log('entry', m.where))
  .then(() => import('./meta.mjs'))
  .then((m) => m.show());
