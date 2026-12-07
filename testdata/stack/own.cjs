// Errors' own `stack` as V8 shapes it (`own.cjs.expected`, recorded with
// `node own.cjs`): every error carries its own `stack` accessor — the
// first own key — shared with `Error.captureStackTrace`'s, rendered on its
// first read (`Error.prepareStackTrace` then, not at construction), which
// takes any value and survives `Object.freeze`; `Error.prototype` has none.
'use strict';
const show = (l, v) => console.log(l, JSON.stringify(v));
const head = (e) => String(e.stack).split('\n')[0];
let e = new Error('a'); e.message = 'b'; show('message changed before the first read', head(e));
e = new Error('a'); e.name = 'X'; show('name changed before the first read', head(e));
e = new Error('a'); show('first read', head(e)); e.message = 'c'; show('kept after', head(e));
Error.stackTraceLimit = 0; e = new Error('z'); e.message = 'zz'; show('limit 0', e.stack);
Error.stackTraceLimit = undefined; e = new Error('u'); show('no limit', e.stack);
show('no limit keys', Object.getOwnPropertyNames(e));
try { null.x; } catch (x) { show('no limit, engine error', x.stack); }
const o0 = {}; Error.captureStackTrace(o0); show('no limit, captured', [Object.getOwnPropertyNames(o0), o0.stack]);
Error.stackTraceLimit = 10;
e = new Error('d'); show('delete', delete e.stack); show('deleted', e.stack);
show('deleted keys', Object.getOwnPropertyNames(e));
e = new Error('s'); e.stack = 5; show('assigned a number', e.stack);
show('still an accessor', Object.keys(Object.getOwnPropertyDescriptor(e, 'stack')));
e = new Error('s'); e.stack = undefined; show('assigned undefined', e.stack); show('keys', Object.keys(e));
e = new Error('s'); Object.defineProperty(e, 'stack', { value: 'D' }); show('redefined', [e.stack, Object.getOwnPropertyDescriptor(e, 'stack').writable]);
e = new Error('j'); e.code = 'X';
show('JSON', JSON.stringify(e));
show('spread', Object.keys({ ...e }));
show('assign', Object.keys(Object.assign({}, e)));
show('for-in', (() => { const r = []; for (const k in e) r.push(k); return r; })());
show('own names', Object.getOwnPropertyNames(e));
show('JSON with own names', Object.keys(JSON.parse(JSON.stringify(e, Object.getOwnPropertyNames(e)))));
show('AggregateError', Object.getOwnPropertyNames(new AggregateError([new Error('i')], 'agg', { cause: 1 })));
show('cause', Object.getOwnPropertyNames(new Error('m', { cause: 0 })));
for (const C of [TypeError, RangeError, SyntaxError, ReferenceError, EvalError, URIError]) {
  show(C.name, Object.getOwnPropertyNames(new C('m')));
}
class MyErr extends Error { constructor(m) { super(m); this.name = 'MyErr'; } }
show('subclass', Object.getOwnPropertyNames(new MyErr('q')));
show('subclass stack', head(new MyErr('q')));
try { undefinedFn(); } catch (x) { show('engine-thrown', Object.getOwnPropertyNames(x)); }
try { JSON.parse('{'); } catch (x) { show('built-in thrown', Object.getOwnPropertyNames(x)); }
try { new WebAssembly.Module(new Uint8Array([1])); } catch (x) { show('wasm', Object.getOwnPropertyNames(x)); }
show('DOMException', Object.getOwnPropertyNames(new DOMException('m', 'AbortError')));
show('DOMException stack', head(new DOMException('m', 'AbortError')));
show('DOMException cause', Object.getOwnPropertyNames(new DOMException('m', { name: 'DataCloneError', cause: 1 })));
const o = {}; Error.captureStackTrace(o); show('captureStackTrace', [Object.getOwnPropertyNames(o), head(o)]);
const o2 = { name: 'N', message: 'M' }; Error.captureStackTrace(o2); show('captured header', head(o2));
const g = Object.create(new Error('proto')); show('inherited', [head(g), Object.hasOwn(g, 'stack')]);
show('Error.prototype has stack', 'stack' in Error.prototype);
const d = Object.getOwnPropertyDescriptor(new Error('x'), 'stack');
const dc = Object.getOwnPropertyDescriptor(o, 'stack');
show('shared accessor', [d.get === dc.get, d.set === dc.set, d.enumerable, d.configurable]);
show('getter', [typeof d.get, d.get.name, d.get.length, d.set.name, d.set.length, 'prototype' in d.get]);
show('getter on a plain object', d.get.call({}));
show('getter on a primitive', d.get.call(1));
const e2 = new Error('x'); d.set.call(e2, 'SET'); show('setter called', e2.stack);
const plain = {}; d.set.call(plain, 'P'); show('setter on a plain object', Object.getOwnPropertyNames(plain));
const fz = Object.freeze(new Error('fz')); show('frozen', head(fz));
fz.stack = 'no'; show('frozen, assigned', fz.stack);
const fz2 = Object.freeze(new Error('fz2')); fz2.stack = 'early'; show('frozen, assigned first', fz2.stack);
const sc = structuredClone(new RangeError('r')); show('clone', [Object.getOwnPropertyNames(sc), head(sc)]);
const e3 = new Error('a'); e3.stack = 'custom'; show('clone of an assigned stack', structuredClone(e3).stack);
const e4 = new Error('a'); e4.stack = 5; show('clone of a non-string stack', structuredClone(e4).stack);
Error.prepareStackTrace = (err, cs) => { show('prepareStackTrace runs', cs.length > 0); return 'PREP'; };
const p = new Error('p'); show('made', 1);
show('descriptor read', typeof Object.getOwnPropertyDescriptor(p, 'stack').get);
show('first read', p.stack); show('second read', p.stack);
delete Error.prepareStackTrace;
const late = new Error('w'); Error.prepareStackTrace = () => 'LATE'; show('installed after construction', late.stack);
delete Error.prepareStackTrace;
