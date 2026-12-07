// Errors whose prototype is null (`null_proto.cjs.expected`, recorded with
// `node null_proto.cjs`): cut at `util.inspect`'s depth limit, one is named
// by the native class that made it — V8 keeps it past the prototype — and
// a subclass's instance is an `Error`; at the top they show as
// `[Error: null prototype]`, made at the stack-depth limit or not.
'use strict';
const util = require('util');
const cut = (e) => util.inspect({ a: { b: { c: e } } });
const bare = (e) => { e.extra = 1; return e; };
class MyErr extends Error {}
class Sub extends TypeError {}
let deep;
function r() { r(); }
try { r(); } catch (e) { deep = e; }
let ref;
try { undefinedVariable; } catch (e) { ref = e; }
const cases = {
  'URIError': () => Object.setPrototypeOf(bare(new URIError('u')), null),
  'TypeError': () => Object.setPrototypeOf(bare(new TypeError('t')), null),
  'Error': () => Object.setPrototypeOf(bare(new Error('e')), null),
  'subclass of Error': () => Object.setPrototypeOf(bare(new MyErr('m')), null),
  'subclass of TypeError': () => Object.setPrototypeOf(bare(new Sub('s')), null),
  'AggregateError': () => Object.setPrototypeOf(bare(new AggregateError([], 'a')), null),
  'EvalError via __proto__': () => { const e = bare(new EvalError('v')); e.__proto__ = null; return e; },
  'SyntaxError via Reflect': () => { const e = bare(new SyntaxError('s')); Reflect.setPrototypeOf(e, null); return e; },
  'RangeError, then another prototype': () => {
    const e = bare(new RangeError('x'));
    Object.setPrototypeOf(e, {});
    return Object.setPrototypeOf(e, null);
  },
  'stack overflow': () => Object.setPrototypeOf(bare(deep), null),
  'engine ReferenceError': () => Object.setPrototypeOf(bare(ref), null),
  'Object.create(Error.prototype)': () => Object.setPrototypeOf(bare(Object.create(Error.prototype)), null),
};
for (const [label, make] of Object.entries(cases)) {
  console.log(label + ' -> ' + cut(make()));
}
// At the top level: the class is not shown, the stack's first line is.
const top = Object.setPrototypeOf(new URIError('top'), null);
console.log(util.inspect(top).split('\n')[0]);
console.log(util.inspect(top, { depth: -1 }).split('\n')[0]);
console.log(util.inspect(Object.setPrototypeOf(bare(new URIError('k')), null), { depth: -1 }));
// Made at the stack-depth limit with no prototype; a null-prototype
// object thrown there.
let atLimit;
function s() { try { s(); } catch (e) { if (!atLimit) { const d = new TypeError('deep'); Object.setPrototypeOf(d, null); atLimit = d; } } }
s();
console.log(util.inspect(atLimit).split('\n')[0]);
console.log(cut(bare(atLimit)));
let thrown;
function t() { try { t(); } catch (e) { if (!thrown) thrown = Object.create(null); throw thrown; } }
try { t(); } catch (e) { console.log(util.inspect(e), e === thrown); }
