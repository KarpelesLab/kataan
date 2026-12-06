// Stack traces of user code, compared line for line with Node 22's
// (`basic.cjs.expected`, recorded with `node basic.cjs`): this file's
// frames, with the directory stripped, and the built-ins' between them
// (`at Array.map (<anonymous>)`). Frames of Node's own runtime
// (`node:internal/...`) are left out.
'use strict';
const dir = __dirname;
function clean(stack) {
  if (typeof stack !== 'string') return String(stack);
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || ((l.includes(dir) || l.includes('(<anonymous>)')) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
function show(label, e) {
  console.log('--- ' + label);
  console.log(clean(e.stack));
}

function f() { return new Error('plain'); }
function g() {   return    f(); }
show('nested calls', g());

const o = { m() { return  g(); }, get acc() { return new Error('getter'); } };
show('object method', o.m());
show('getter', o.acc);
show('spaced member call', o  .  m  ());

class K {
  constructor() { this.e = new Error('ctor'); }
  static s() { return new Error('static'); }
  meth() { return new Error('method'); }
}
show('constructor', new K().e);
show('static method', K.s());
show('instance method', new K().meth());

class MyError extends Error {
  constructor(m) { super(m); this.name = 'MyError'; }
}
function failing() { throw new MyError('subclass'); }
try { failing(); } catch (e) { show('error subclass', e); }

try { null.foo; } catch (e) { show('engine TypeError', e); }
try { let q = undefined;   q.bar(); } catch (e) { show('call on undefined', e); }
try { undefinedVar; } catch (e) { show('ReferenceError', e); }
try { [1].map(function cb() { throw new TypeError('in callback'); }); } catch (e) { show('callback', e); }
try { (() => { throw new Error('arrow'); })(); } catch (e) { show('arrow IIFE', e); }
try { JSON.parse('{'); } catch (e) { e.message = 'bad JSON'; show('JSON.parse SyntaxError', e); }

function deep(n) { if (n === 0) return new Error('deep'); return deep(n - 1); }
show('stackTraceLimit 10 (default)', deep(20));
Error.stackTraceLimit = 2;
show('stackTraceLimit 2', deep(20));
Error.stackTraceLimit = 0;
show('stackTraceLimit 0', deep(5));
Error.stackTraceLimit = 10;

function rec(n) { return rec(n + 1) + 1; }
try { rec(0); } catch (e) {
  console.log('--- stack overflow');
  console.log(e.name + ': ' + e.message, e.stack.split('\n').length > 2);
}

function MyThing() {
  Error.captureStackTrace(this, MyThing);
}
function makeThing() { return new MyThing(); }
show('captureStackTrace(obj, fn)', makeThing());
const plain = {};
(function capture() { Error.captureStackTrace(plain); })();
show('captureStackTrace(obj)', plain);

const msg = new Error('first');
msg.stack;
msg.message = 'second';
show('stack fixed at first read', msg);
const frozen = Object.freeze(new Error('frozen'));
show('frozen error', frozen);
const assigned = new Error('assigned');
assigned.stack = 'custom stack';
console.log('--- assigned', assigned.stack);

Error.prepareStackTrace = (err, sites) => sites
  .filter((s) => (s.getFileName() || '').includes(dir))
  .map((s) => [s.getFunctionName(), s.getTypeName(), s.getLineNumber(), s.getColumnNumber(),
    s.isConstructor(), s.isToplevel(), s.isNative(), s.isEval()].join(','))
  .join(' | ');
function viaPrepare() { return new Error('prepared'); }
console.log('--- prepareStackTrace');
console.log(viaPrepare().stack);
console.log(new K().meth().stack);
delete Error.prepareStackTrace;

try { eval('\n  throw new Error("in eval")'); } catch (e) { console.log('--- eval'); console.log(e.stack.split('\n').length > 1); }
