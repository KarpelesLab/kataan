#!/usr/bin/env kataan
'use strict';
const path = require('path');
const nodePath = require('node:path');
console.log('builtin', path === nodePath, typeof path.join, require('node:os') === require('os'));
console.log('wrapper', path.basename(__filename), path.basename(__dirname), typeof module, this === module.exports, require.main === module);
console.log('argv', path.basename(process.argv[1]));

const util = require('./lib/util');
console.log('relative', util.name, util.twice(21));
console.log('relative-ext', require('./lib/util.js') === util);
console.log('json', require('./lib/data.json').answer, require('./lib/data') === require('./lib/data.json'));
console.log('dir-index', require('./lib/dir').kind);

// cycles see the partially-filled exports of the module still loading
const a = require('./lib/cycle-a');
console.log('cycle', a.done, a.sawB, a.bSawA);

// packages
console.log('exports-require', require('dual').format);
console.log('exports-node-cond', require('dual/feature').which);
console.log('exports-pattern', require('dual/sub/a').sub, require('dual/sub/deep/b').sub);
console.log('exports-json', require('dual/package.json').name);
for (const spec of ['dual/private/x', 'dual/cjs/index.js', 'dual/nope']) {
  try { require(spec); console.log('unexpected', spec); } catch (e) { console.log('not-exported', spec, e.code); }
}
console.log('legacy-main', require('legacy').legacy, require('legacy/other').other);
console.log('scoped', require('@scope/pkg').scoped, require('@scope/pkg/package.json').version);
console.log('dir-pkg', require('noindex').noindex);
console.log('walk-up', require('./sub/deep/file').fromDeep);

// package.json "imports"
console.log('imports', require('#util') === util, require('#dep/x').dep, require('#dual').format, require('#cond').cond);

// require.resolve / require.cache
console.log('resolve', path.relative(__dirname, require.resolve('./lib/util')).split(path.sep).join('/'), require.resolve('path'), require.resolve('node:fs'.replace('fs', 'os')));
const key = require.resolve('./lib/counter');
const c1 = require('./lib/counter');
delete require.cache[key];
const c2 = require('./lib/counter');
console.log('cache', c1 !== c2, c1.n, c2.n, typeof require.cache, module.children.length > 3);

// a throwing module is evicted, so a retry re-runs it
for (let i = 0; i < 2; i++) {
  try { require('./lib/thrower'); } catch (e) { console.log('thrower', e.message); }
}

// errors
try { require('./lib/esm.mjs'); } catch (e) { console.log('require-esm', e.code); }
try { require('does-not-exist'); } catch (e) { console.log('missing', e.code); }
try { require('node:nonesuch'); } catch (e) { console.log('missing-builtin', e.code); }
try { require('esm-only'); } catch (e) { console.log('esm-only', e.code); }

// createRequire
const { createRequire } = require('module');
const r2 = createRequire(path.join(__dirname, 'sub', 'deep', 'x.js'));
console.log('createRequire', r2('./file').fromDeep, r2('legacy').legacy);

// dynamic import from CommonJS
import('dual').then(ns => console.log('dynamic-import', ns.format, ns.default.format));
setTimeout(() => console.log('timers', 'ok'), 0);
