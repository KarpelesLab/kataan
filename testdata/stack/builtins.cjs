// Built-ins between user frames: a callback a built-in calls, an error a
// built-in throws, a generator a built-in resumes (`at Array.map
// (<anonymous>)`, `at new Promise (<anonymous>)`, `at JSON.parse
// (<anonymous>)`, `at g.next (<anonymous>)`), as V8 shows them
// (`builtins.cjs.expected`, recorded with `node builtins.cjs`). V8 shows
// no frame for `Function.prototype.call` / `apply`, `Reflect.apply`, the
// `Error` constructors or `new Array`. Each error prints its name (not
// its message, whose wording is the engine's) and its frames: this file's
// and the built-ins'.
'use strict';
const dir = __dirname;
function show(label, e) {
  console.log('--- ' + label);
  console.log(e.name + '\n' + e.stack
    .split('\n')
    .filter((l) => /^\s+at /.test(l) && (l.includes(dir) || l.includes('(<anonymous>)')) && !l.includes('node:'))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n'));
}
function attempt(label, f) {
  try { f(); } catch (e) { show(label, e); }
}

attempt('map', () => [1].map(function cb() { throw new TypeError('in callback'); }));
attempt('forEach arrow', () => [1].forEach(() => { throw new Error('fe'); }));
attempt('nested map', () => [1].map(function outer() { return [2].map(function inner() { throw new Error('nest'); }); }));
attempt('filter some every find', () => [1].filter((x) => [x].some((y) => [y].every((z) => [z].find(() => { throw new Error('deep'); })))));
attempt('reduce', () => [1].reduce(function rd() { throw new Error('rd'); }, 0));
attempt('sort', () => [3, 1, 2].sort(() => { throw new Error('sort'); }));
attempt('flatMap', () => [1].flatMap(function fm() { throw new Error('fm'); }));
show('Promise executor', (() => { let e; new Promise(function ex() { e = new Error('np'); }); return e; })());
attempt('Promise executor throws', () => { let r; new Promise(() => { r = new Error('np2'); }); throw r; });
attempt('JSON.parse', () => JSON.parse('{'));
attempt('JSON.parse reviver', () => JSON.parse('{"a":1}', function rv() { throw new Error('reviver'); }));
attempt('JSON.stringify toJSON', () => JSON.stringify({ toJSON() { throw new Error('tojson'); } }));
attempt('String.replace', () => 'abc'.replace(/b/, () => { throw new Error('repl'); }));
attempt('Array.from', () => Array.from([1], function af() { throw new Error('af'); }));
attempt('Map.forEach', () => new Map([[1, 2]]).forEach(function mf() { throw new Error('mf'); }));
attempt('Set.forEach', () => new Set([1]).forEach(function sf() { throw new Error('sf'); }));
attempt('String()', () => String({ toString() { throw new Error('ts'); } }));
attempt('Object.keys of a proxy', () => Object.keys(new Proxy({}, { ownKeys() { throw new Error('px'); } })));
attempt('toFixed', () => (1).toFixed(200));
attempt('toFixed in map', () => [1].map(Number.prototype.toFixed.bind(1, 200)));
attempt('Object.defineProperty', () => Object.defineProperty(1, 'x', {}));
attempt('BigInt', () => BigInt(1.5));
attempt('then on a number', () => Promise.resolve().then.call(1));
attempt('map called on null', () => Array.prototype.map.call(null, () => 0));
attempt('call', () => (function fc() { throw new Error('fc'); }).call(null));
attempt('apply', () => (function fa() { throw new Error('fa'); }).apply(null, []));
attempt('Reflect.apply', () => Reflect.apply(function ra() { throw new Error('ra'); }, null, []));
attempt('new Array', () => new Array(-1));
function* g() { yield 1; throw new Error('gen'); }
attempt('generator next', () => { const it = g(); it.next(); it.next(); });
attempt('Array.from a generator', () => Array.from(g()));
attempt('new Set of a generator', () => new Set(g()));
function* h() { try { yield 1; } finally { throw new Error('fin'); } }
attempt('generator return', () => { const it = h(); it.next(); it.return(); });

// Hot: compiled callers and callbacks.
function hotMap(i) { return [i].map(function hm(x) { if (x === 2999) throw new RangeError('hot map'); return x; }); }
let hot;
for (let i = 0; i < 3000; i++) { try { hotMap(i); } catch (e) { hot = e; } }
show('hot map', hot);
function hotParse(s) { return JSON.parse(s); }
for (let i = 0; i < 3000; i++) { try { hotParse(i === 2999 ? '{' : '1'); } catch (e) { hot = e; } }
show('hot JSON.parse', hot);
function* hg(n) { yield n; if (n === 2999) throw new Error('hot gen'); }
function hotGen(i) { const it = hg(i); it.next(); return it.next(); }
for (let i = 0; i < 3000; i++) { try { hotGen(i); } catch (e) { hot = e; } }
show('hot generator', hot);
