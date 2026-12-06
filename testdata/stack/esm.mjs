// ES module frames are `file://` URLs (`esm.mjs.expected`, recorded with
// `node esm.mjs`); only this directory's frames are printed. (V8 names a
// module namespace receiver `Module`, Kataan `Object`: both print as
// `Object`.)
import { h, Box } from './esm-lib.mjs';
const dir = new URL('.', import.meta.url).href;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || l.includes(dir))
    .map((l) => l.split(dir).join('<dir>/').replace('at Module.', 'at Object.'))
    .join('\n');
}
function f() { return new Error('module'); }
export function g() { return f(); }
console.log(clean(g().stack));
console.log(clean(h().stack));
console.log(clean(new Box().open().stack));
const lib = await import('./esm-lib.mjs');
console.log(clean(lib.h().stack));
try { lib.boom(); } catch (e) { console.log(clean(e.stack)); }
