// The column V8 gives each destructuring step that throws
// (`dstr.cjs.expected`, recorded with `node dstr.cjs`): a nested pattern's
// check at its first property, a step of an array pattern at its element,
// a getter run by a property read, a default's evaluation, an iterator's
// `next`, the rest, in declarations, assignments, parameters and `for-of`
// heads. Each error prints its name and its frames.
'use strict';
const dir = __dirname;
function p(e) {
  console.log(e.name + '\n' + e.stack
    .split('\n')
    .filter((l) => /^\s+at /.test(l) && l.includes(dir) && !l.includes('node:'))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n'));
}
const u = undefined, n = null;
const thrower = { get a() { throw new Error('getter'); } };
const badIter = { [Symbol.iterator]() { return { next() { throw new Error('next'); } }; } };
const noObj = { [Symbol.iterator]() { return { next() { return 1; } }; } };
function boom() { throw new Error('default'); }
try { const { a: { b } } = {}; } catch (e) { p(e); }
try { const { a, b: { c } } = { a: 1 }; } catch (e) { p(e); }
try { const [x, [y]] = [1]; } catch (e) { p(e); }
try { const [x, { y }] = [1, null]; } catch (e) { p(e); }
try { const { a } = thrower; } catch (e) { p(e); }
try { const { q, a } = thrower; } catch (e) { p(e); }
try { const { a = boom() } = {}; } catch (e) { p(e); }
try { const [x = boom()] = []; } catch (e) { p(e); }
try { const [x] = badIter; } catch (e) { p(e); }
try { const [x] = noObj; } catch (e) { p(e); }
try { const [...r] = badIter; } catch (e) { p(e); }
try { let a, b; ({ a, b: { c: b } } = { a: 1 }); } catch (e) { p(e); }
try { let x, y; [x, [y]] = [1]; } catch (e) { p(e); }
try { let a; ({ a } = thrower); } catch (e) { p(e); }
try { (({ a: { b } }) => b)({}); } catch (e) { p(e); }
try { (([x, [y]]) => y)([1]); } catch (e) { p(e); }
try { for (const { a: { b } } of [{}]) {} } catch (e) { p(e); }
try { for (const [x, [y]] of [[1]]) {} } catch (e) { p(e); }
try {
  const {
    a,
    b: {
      c,
    },
  } = { a: 1 };
} catch (e) { p(e); }
