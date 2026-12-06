// Errors made in hot code — compiled, its callees inlined or entered by a
// compiled call — name the same frames at the same positions as when
// interpreted (`hot.cjs.expected`, recorded with `node hot.cjs`).
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || ((l.includes(dir) || l.includes('(<anonymous>)')) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
function leaf(i) { if (i === 4999) return new Error('hot'); return null; }
function mid(i) { const e = leaf(i); return e; }
function outer(i) { const r = mid(i); return r; }
let last;
for (let i = 0; i < 5000; i++) { const e = outer(i); if (e) last = e; }
console.log(clean(last.stack));

let caught;
function thrower(i) { if (i === 2999) null.x; return i; }
function wrap(i) { const v = thrower(i); return v; }
for (let i = 0; i < 3000; i++) { try { wrap(i); } catch (e) { caught = e; } }
console.log(clean(caught.stack));

class Acc {
  constructor() { this.n = 0; }
  add(i) { this.n += i; if (i === 1999) throw new RangeError('acc'); return this; }
}
const acc = new Acc();
try { for (let i = 0; i < 2000; i++) acc.add(i); } catch (e) { console.log(clean(e.stack)); }

function down(n, stop) { if (n === 0) return stop ? new Error('down') : null; return down(n - 1, stop) || null; }
let found;
for (let i = 0; i < 3000; i++) { const e = down(4, i === 2999); if (e) found = e; }
console.log(clean(found.stack));
