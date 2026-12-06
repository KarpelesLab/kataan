// An error made in a resumed async function or generator names that
// function at its position (`async.cjs.expected`, recorded with
// `node async.cjs`). Node also lists the async callers awaiting it
// (`at async f`), which Kataan does not reconstruct yet: those lines are
// left out of the comparison.
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:') && !/^\s+at async /.test(l)))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
async function af() { await null; throw new Error('after await'); }
async function ag() { await af(); }
function* gen() { yield 1; yield new Error('in generator'); }
const it = gen();
it.next();
console.log(clean(it.next().value.stack));
ag().catch((e) => console.log(clean(e.stack)));
