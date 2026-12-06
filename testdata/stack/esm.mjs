// ES module frames are `file://` URLs (`esm.mjs.expected`, recorded with
// `node esm.mjs`); only this directory's frames are printed. A method called
// on a module namespace names its receiver `Module`, as V8 does.
import { h, Box } from './esm-lib.mjs';
const dir = new URL('.', import.meta.url).href;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || l.includes(dir))
    .map((l) => l.split(dir).join('<dir>/'))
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
