import { helper } from './helper.js';
import legacy from './legacy.cjs';
import { createRequire } from 'node:module';
console.log('type-module', helper, legacy.legacy, typeof module, typeof exports);
const require = createRequire(import.meta.url);
try { require('./helper.js'); } catch (e) { console.log('require-esm', e.code); }
console.log('require-cjs', require('./legacy.cjs') === legacy);
