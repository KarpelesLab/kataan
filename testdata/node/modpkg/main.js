import { helper } from './helper.js';
import legacy from './legacy.cjs';
import { createRequire } from 'node:module';
console.log('type-module', helper, legacy.legacy, typeof module, typeof exports);
const require = createRequire(import.meta.url);
console.log('require-esm', require('./helper.js').helper);
console.log('require-cjs', require('./legacy.cjs') === legacy);
