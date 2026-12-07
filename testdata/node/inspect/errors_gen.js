// Errors formatted natively (src/host/inspect_fast.rs) and the ones left to
// the JS formatter: 300 generated errors of many shapes (assigned, rendered
// and missing stacks, names and messages changed after creation, extra own
// properties, causes, AggregateErrors, symbol keys, cycles, nesting) under
// several option sets, then hand-picked cases whose reads could run code.
const util = require('util');
let seed = 4242;
function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
function pick(a) { return a[rnd(a.length)]; }
const frameSets = [
  '',
  '\n    at one (file.js:1:1)',
  '\n    at one (file.js:1:1)\n    at two (file.js:2:2)',
  '\n    at a (x.js:1:1)\n    at b (x.js:2:2)\n    at c (x.js:3:3)\n    at d (x.js:4:4)\n    at e (x.js:5:5)',
  '\n    at a (x.js:1:1)\n    at b (x.js:2:2)\n    at c (x.js:3:3)\n    at d (x.js:4:4)\n    at e (x.js:5:5)\n    at f (x.js:6:6)',
  '\n    at node:internal/foo:1:1\n    at q (/a/node_modules/pkg/i.js:1:1)',
];
const msgs = ['', 'boom', 'two words', 'line1\nline2', 'has: colon', 'Error', 'x'.repeat(90), 'ünï', 'with [brackets]', 'TypeError'];
const names = [undefined, 'Error', 'TypeError', 'CustomError', 'Weird', '', 'My Error', 'RangeError', 'X'];
const ctors = [Error, TypeError, RangeError, SyntaxError, ReferenceError, EvalError, URIError];
class MyError extends Error {}
class NamedError extends Error { constructor(m) { super(m); this.name = 'NamedError'; } }
class Tagged extends Error { get [Symbol.toStringTag]() { return 'Tg'; } }
class Tagged2 extends Error {}
Object.defineProperty(Tagged2.prototype, Symbol.toStringTag, { value: 'T2' });
const allCtors = ctors.concat([MyError, NamedError, Tagged2]);
function prim(d) {
  switch (rnd(8)) {
    case 0: return rnd(100);
    case 1: return pick(msgs);
    case 2: return null;
    case 3: return undefined;
    case 4: return { a: rnd(5), b: pick(msgs) };
    case 5: return [1, 2, pick(msgs)];
    case 6: return d < 2 ? mkErr(d + 1) : 'leaf';
    default: return true;
  }
}
function mkErr(d) {
  const C = pick(allCtors);
  const m = pick(msgs);
  let e;
  const kind = rnd(12);
  if (kind === 0) e = new AggregateError([mkErr(d + 1), mkErr(d + 1)].slice(0, rnd(3)), m);
  else if (kind === 1 && d < 2) e = new C(m, { cause: rnd(2) ? mkErr(d + 1) : prim(d + 1) });
  else e = new C(m);
  const st = rnd(10);
  if (st < 6) {
    const nm = rnd(3) === 0 ? pick(names) : (e.name);
    e.stack = (nm === undefined ? 'Error' : nm) + (m ? ': ' + m : '') + pick(frameSets);
  } else if (st === 6) {
    e.stack = pick(['', 'just text', 'Custom: x' + pick(frameSets), 'TypeError', 'my-thing-Error']);
  } else if (st === 7) {
    Object.defineProperty(e, 'stack', { value: pick([undefined, 42, null, 0, '']), configurable: true, writable: true });
  } else if (st === 8) {
    delete e.stack;
  }
  // (st === 9: the stack as rendered, with Error.stackTraceLimit = 0.)
  // (A null-prototype error with keys, cut at the depth limit, is named by
  // V8's class of it, which kataan does not keep: left out.)
  if (rnd(15) === 0 && !(e instanceof AggregateError) && !Object.hasOwn(e, 'cause')) {
    Object.setPrototypeOf(e, null);
    return e;
  }
  if (rnd(4) === 0) e.name = pick(names);
  if (rnd(5) === 0) e.message = pick(msgs);
  if (rnd(4) === 0) e.code = pick(['E_X', 'ERR_Y', 42]);
  if (rnd(6) === 0) e.info = { deep: { deeper: { deepest: [1, 2, 3] } } };
  if (rnd(8) === 0) Object.defineProperty(e, 'message', { value: pick(msgs), enumerable: true, configurable: true });
  if (rnd(10) === 0) Object.defineProperty(e, 'name', { value: pick(['Shown', 'TypeError', 'Error']), enumerable: true, configurable: true });
  if (rnd(12) === 0) e[Symbol('sym')] = 1;
  if (rnd(20) === 0) e.self = e;
  if (rnd(15) === 0) Object.defineProperty(e, 'cause', { value: prim(d + 1), enumerable: true, configurable: true });
  return e;
}
function wrap(e) {
  switch (rnd(6)) {
    case 0: return { err: e };
    case 1: return [e, 1];
    case 2: return { a: { b: { c: e } } };
    case 3: return new Map([['k', e]]);
    default: return e;
  }
}
const optsList = [undefined, { depth: 0 }, { depth: 1 }, { depth: null }, { breakLength: 40 },
  { breakLength: Infinity }, { compact: false }, { compact: 1 }, { compact: 5 }];
Error.stackTraceLimit = 0;
const out = [];
for (let i = 0; i < 300; i++) {
  const v = wrap(mkErr(0));
  const o = pick(optsList);
  let s;
  try { s = util.inspect(v, o); } catch (x) { s = 'THROW ' + x; }
  out.push('#' + i + ' ' + JSON.stringify(o) + '\n' + s);
}
console.log(out.join('\n'));
Error.stackTraceLimit = 0;
// Read through code: getters, Error.prepareStackTrace, a DOMException.
const getterName = new Error('g');
Object.defineProperty(getterName, 'name', { get() { return 'FromGetter'; } });
console.log(util.inspect(getterName));
const getterMsg = new TypeError('t');
Object.defineProperty(getterMsg, 'message', { get() { return 'computed'; }, enumerable: true });
console.log(util.inspect(getterMsg));
const lazy = new RangeError('lazy');
Error.prepareStackTrace = (e, cs) => 'PREPARED ' + e.message + ' ' + cs.length;
console.log(util.inspect(lazy), util.inspect({ in: new Error('obj') }));
delete Error.prepareStackTrace;
console.log(util.inspect(new DOMException('dom', 'AbortError')));
console.log(util.inspect(new DOMException('dom2', 'DataCloneError'), { depth: 0 }));
// Changed after creation, before the stack is first read.
const later = new Error('first');
later.message = 'second';
later.name = 'Renamed';
console.log(util.inspect(later));
const proxied = new Proxy(new Error('p'), {});
console.log(util.inspect(proxied).split('\n')[0]);
const ae = new AggregateError([new Error('one'), 'two'], 'agg', { cause: new Error('why') });
console.log(util.inspect(ae));
console.log(util.inspect([ae], { depth: 0 }), util.inspect({ ae }, { breakLength: 20 }));
