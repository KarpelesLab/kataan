// A plain script — no CommonJS binding named, so `kataan run` runs it as a
// classic script — names its top level as Node does a CommonJS file's
// (`at Object.<anonymous> (file:l:c)`; `plain.js.expected`, recorded with
// `node plain.js`).
'use strict';
const file = process.argv[1];
const dir = file.slice(0, Math.max(file.lastIndexOf('/'), file.lastIndexOf('\\')));
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
function f() { return new Error('plain'); }
console.log(clean(f().stack));
console.log(clean(new Error('top').stack));
try { null.x; } catch (e) { console.log(clean(e.stack)); }
console.log(clean((() => new Error('arrow'))().stack));
console.log(clean((function () { return new Error('anon'); })().stack));
try { eval('throw new Error("eval")'); } catch (e) { console.log(clean(e.stack)); }
Error.prepareStackTrace = (e, sites) => sites
  .filter((s) => (s.getFileName() || '').includes(dir))
  .map((s) => [s.getFunctionName(), s.getTypeName(), s.getLineNumber(), s.isToplevel()].join(','))
  .join(' | ');
console.log(f().stack);
