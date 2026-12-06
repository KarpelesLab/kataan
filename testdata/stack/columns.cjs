// The column V8 gives a throwing expression (`columns.cjs.expected`,
// recorded with `node columns.cjs`): a binary operator's at the operator,
// an assignment's at its `=`, a template substitution's at the
// substitution, a member's at its property, a call's at the callee's name
// (a reserved-word method's at its paren), `GetIterator` at the iterable
// and a `for-of` step at its binding, an object pattern's check at its
// first property, a class heritage's at the heritage. Each error prints its
// name (not its message, whose wording is the engine's) and its frames.
'use strict';
const dir = __dirname;
function p(e) {
  console.log(e.name + '\n' + e.stack
    .split('\n')
    .filter((l) => /^\s+at /.test(l) && (l.includes(dir) || l.includes('(<anonymous>)')) && !l.includes('node:'))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n'));
}
const u = undefined, n = null, o = {}, big = 1n, sym = Symbol('s');
try { big + 1; } catch (e) { p(e); }
try { 1   *   big; } catch (e) { p(e); }
try { 1 + 2 + big + 3; } catch (e) { p(e); }
try { (big) /* why */ - 1; } catch (e) { p(e); }
try { sym + ''; } catch (e) { p(e); }
try { `a${sym}b`; } catch (e) { p(e); }
try { `a${ o.x.y }b`; } catch (e) { p(e); }
try { u.x; } catch (e) { p(e); }
try { n[0]; } catch (e) { p(e); }
try { o.x.y.z; } catch (e) { p(e); }
try { o.nope(); } catch (e) { p(e); }
try { o.nope (1, 2); } catch (e) { p(e); }
try { o['nope'](); } catch (e) { p(e); }
try { (0, o.nope)(); } catch (e) { p(e); }
try { u(); } catch (e) { p(e); }
try { new u(); } catch (e) { p(e); }
try { o.x.y = 1; } catch (e) { p(e); }
try { u.x = 1; } catch (e) { p(e); }
try { const f = Object.freeze({}); f.q = 1; } catch (e) { p(e); }
try { 'x' in 1; } catch (e) { p(e); }
try { o instanceof 1; } catch (e) { p(e); }
try { notDefined; } catch (e) { p(e); }
try { notDefined = 1; } catch (e) { p(e); }
try { [...1]; } catch (e) { p(e); }
try { const [a] = 1; } catch (e) { p(e); }
try { const { a } = null; } catch (e) { p(e); }
try { for (const x of 1) {} } catch (e) { p(e); }
try { big ** -1n; } catch (e) { p(e); }
try { -sym; } catch (e) { p(e); }
try { +big; } catch (e) { p(e); }
try { class A extends u {} } catch (e) { p(e); }
try { class B { constructor() { this.x = 1; } } B(); } catch (e) { p(e); }
try {
  o
    .nope();
} catch (e) { p(e); }
try { Symbol() < 1; } catch (e) { p(e); }
try { 1 < big < sym; } catch (e) { p(e); }
try { 2 % big; } catch (e) { p(e); }
try { o.a.b(); } catch (e) { p(e); }
const thrower = { toString() { throw new Error('ts'); } };
try { `${thrower}`; } catch (e) { p(e); }
try { 'k' + thrower; } catch (e) { p(e); }
const it = { [Symbol.iterator]() { return { next() { throw new Error('custom next'); } }; } };
try { for (const x of it) {} } catch (e) { p(e); }
try { [...it]; } catch (e) { p(e); }
const r = { next() { return 1; }, return() { throw new Error('ret'); }, delete() { throw new Error('del'); } };
try { r.return(); } catch (e) { p(e); }
try { r.delete(); } catch (e) { p(e); }
