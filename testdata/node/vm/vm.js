// node:vm — Scripts, contexts (contextified globals), compileFunction,
// options and errors. The expected output was recorded from Node 22
// (`node vm.js > vm.js.expected`).
'use strict';
const vm = require('vm');

function t(label, f) {
  try {
    console.log(label, f());
  } catch (e) {
    console.log(label, 'threw', e.name, e.code, e.message);
  }
}
// A stack without the frames of the runtime and of this file (their
// locations differ between runtimes).
function stackOf(e) {
  return e.stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || !(l.includes('node:') || l.includes(__filename)))
    .join('|');
}
function stackT(label, f) {
  try {
    f();
    console.log(label, 'no throw');
  } catch (e) {
    console.log(label, stackOf(e));
  }
}

// ------------------------------------------------------------ module shape
t('keys', () => Object.keys(vm).join());
t('modules', () => [vm.SourceTextModule, vm.SyntheticModule, vm.Module].join());
t('constants', () => [String(vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER), String(vm.constants.DONT_CONTEXTIFY), Object.keys(vm.constants).join(), Object.isFrozen(vm.constants), Object.getPrototypeOf(vm.constants)].join(' '));
t('Script.prototype', () => Object.getOwnPropertyNames(vm.Script.prototype).join());
t('createScript', () => vm.createScript('1') instanceof vm.Script);
t('measureMemory', () => vm.measureMemory() instanceof Promise);

// ------------------------------------------------------------ contextified globals
const sb = { a: 1, Array: 'shadow' };
t('createContext returns', () => vm.createContext(sb) === sb);
t('this', () => vm.runInContext('this', sb) === sb);
t('globalThis', () => vm.runInContext('typeof globalThis', sb));
vm.runInContext('var x = 2; function f() { return a + x; } y = 4; let z = 5; const w = 6; class K {} this.q = 7; delete a;', sb);
t('keys after', () => Object.keys(sb).join());
t('lexical', () => [sb.z, vm.runInContext('z + w', sb), 'K' in sb].join());
t('shadowed built-in', () => vm.runInContext('Array', sb));
t('typeof', () => vm.runInContext('typeof x + typeof a', sb));
sb.a = 10;
t('live read', () => vm.runInContext('a', sb));
t('closure', () => sb.f());
sb.x = 100;
t('outside write', () => [vm.runInContext('x', sb), sb.f()].join());
vm.runInContext('function inc() { counter++; } var counter = 0;', sb);
sb.inc();
sb.inc();
t('closure write', () => sb.counter);
t('var descriptor', () => JSON.stringify(Object.getOwnPropertyDescriptor(sb, 'x')));
t('function descriptor', () => JSON.stringify(Object.getOwnPropertyDescriptor(sb, 'f')));
t('delete outside', () => [delete sb.x, sb.x].join());
t('separate built-ins', () => vm.runInNewContext('Array') !== Array);
t('instanceof', () => vm.runInNewContext('[]') instanceof Array);
t('isArray', () => Array.isArray(vm.runInNewContext('[1,2]')));
t('sandbox values', () => vm.runInNewContext('a + b', { a: 1, b: 2 }));
t('json', () => JSON.stringify(vm.runInNewContext('({ p: [1, { q: 2 }] })')));
t('foreign proto', () => Object.getPrototypeOf(vm.runInNewContext('({})')) === Object.prototype);
t('foreign error', () => { try { vm.runInNewContext('null.x'); } catch (e) { return [e instanceof TypeError, e.name, e.constructor.name, e.message].join(); } });
t('isContext', () => [vm.isContext(sb), vm.isContext({}), vm.isContext(vm.createContext())].join());
t('createContext twice', () => { const o = vm.createContext({ v: 1 }); return vm.createContext(o) === o; });
t('no host globals', () => vm.runInNewContext('typeof setTimeout + typeof require + typeof process + typeof queueMicrotask'));
t('this keys', () => vm.runInNewContext('Object.keys(this).join()', { m: 1, n: 2 }));
t('getter', () => vm.runInNewContext('g', { get g() { return 'got'; } }));
t('setter', () => { let s; vm.runInNewContext('p = 42', { set p(v) { s = v; } }); return s; });
t('strict undeclared', () => vm.runInNewContext('"use strict"; undeclared = 1'));
t('strict declarations', () => { const o = {}; vm.runInNewContext('"use strict"; var v = 1; this.w = 2', o); return JSON.stringify(o); });
t('frozen sandbox', () => { const o = Object.freeze({ a: 1 }); vm.createContext(o); return vm.runInContext('a', o); });
t('assignments land', () => { const o = { k: 1 }; vm.runInNewContext('var j = 2; k = 3', o); return JSON.stringify(o); });
t('globalThis write', () => { const o = {}; vm.runInNewContext('globalThis.gt = 1', o); return o.gt; });
t('symbol keys', () => { const s = Symbol('s'); const o = { [s]: 1 }; vm.createContext(o); return o[s]; });
t('global proxy', () => vm.runInNewContext('[typeof globalThis.Array, typeof this.Object, globalThis.Array === Array, this === globalThis, Function("return this")() === this, (function () { return this; })() === globalThis].join()'));
t('global keys', () => vm.runInNewContext('Object.keys(globalThis).join() + "|" + Object.getOwnPropertyNames(globalThis).includes("Array")', { p1: 1, p2: 2 }));
t('defineProperty', () => { const o = {}; vm.runInNewContext('Object.defineProperty(globalThis, "dp", { value: 9, enumerable: true }); dp', o); return [o.dp, JSON.stringify(Object.getOwnPropertyDescriptor(o, 'dp'))].join(); });
t('in', () => vm.runInNewContext('["Array" in globalThis, "sbp" in globalThis, "nope" in globalThis, globalThis.hasOwnProperty("sbp")].join()', { sbp: 1 }));
t('delete via globalThis', () => { const o = { dd: 1 }; vm.runInNewContext('delete globalThis.dd', o); return 'dd' in o; });
t('global this value', () => { const c = vm.createContext({ cc: 1 }); return [vm.runInContext('this', c) === c, vm.runInContext('this.cc', c), vm.runInContext('globalThis', c) === vm.runInContext('this', c)].join(); });
t('Function this', () => vm.runInNewContext('var root = Function("return this")(); typeof root.Array + typeof root.Uint8Array + typeof root.Symbol'));
t('DONT_CONTEXTIFY', () => { const c = vm.createContext(vm.constants.DONT_CONTEXTIFY); vm.runInContext('var dv = 1', c); return [c.dv, typeof c.Array, vm.runInContext('this', c) === c, vm.isContext(c)].join(); });

// ------------------------------------------------------------ this context
globalThis.shared = 'g';
t('runInThisContext global', () => vm.runInThisContext('shared + typeof globalThis.Array'));
vm.runInThisContext('var thisVar = 5');
t('runInThisContext var', () => globalThis.thisVar);
t('no local scope', () => { const local = 1; return vm.runInThisContext('typeof local'); });
t('filename string', () => vm.runInThisContext('1', 'named.js'));

// ------------------------------------------------------------ Script
t('script reuse', () => { const s = new vm.Script('n = (typeof n === "number" ? n : 0) + 1'); const c = vm.createContext({}); s.runInContext(c); s.runInContext(c); return c.n; });
t('script runInNewContext', () => new vm.Script('v * 2').runInNewContext({ v: 21 }));
t('cached data', () => { const s = new vm.Script('1', { produceCachedData: true }); const d = s.cachedData; const s2 = new vm.Script('1', { cachedData: d }); const s3 = new vm.Script('2', { cachedData: d }); return [s.cachedDataProduced, s2.cachedDataRejected, s3.cachedDataRejected, Buffer.isBuffer(s.createCachedData())].join(); });
t('script keys', () => Object.keys(new vm.Script('1', { produceCachedData: true, cachedData: Buffer.alloc(4) })).join());
t('plain script keys', () => [Object.keys(new vm.Script('1')).join(), new vm.Script('1').cachedDataRejected].join());
t('sourceMapURL', () => new vm.Script('1\n//# sourceMappingURL=foo.js.map').sourceMapURL);
t('export', () => new vm.Script('export {a}'));
t('import', () => new vm.Script('import x from "y"'));
t('top-level return', () => vm.runInThisContext('return 1'));
t('top-level await', () => vm.runInThisContext('await 1'));

// ------------------------------------------------------------ code generation
t('eval', () => vm.runInNewContext('eval("1 + 2")'));
t('eval var', () => { const o = {}; vm.runInNewContext('eval("var ev = 3")', o); return o.ev; });
t('Function', () => vm.runInNewContext('new Function("return 4")()'));
t('strings off: eval', () => vm.runInNewContext('eval("1")', {}, { contextCodeGeneration: { strings: false } }));
t('strings off: Function', () => vm.runInNewContext('Function("return 1")()', {}, { contextCodeGeneration: { strings: false } }));
t('strings off: EvalError', () => vm.runInNewContext('try { eval("1") } catch (e) { e instanceof EvalError }', {}, { contextCodeGeneration: { strings: false } }));
t('strings off: plain code', () => vm.runInContext('1 + 1', vm.createContext({}, { codeGeneration: { strings: false } })));

// ------------------------------------------------------------ timeout
t('timeout', () => vm.runInNewContext('while (true) {}', {}, { timeout: 50 }));
t('timeout this context', () => vm.runInThisContext('for (;;) {}', { timeout: 50 }));
t('timeout in a call', () => vm.runInContext('function spin() { while (true) {} } spin()', vm.createContext({}), { timeout: 30 }));
t('after a timeout', () => vm.runInNewContext('1 + 1', {}, { timeout: 1000, breakOnSigint: true }));

// ------------------------------------------------------------ compileFunction
t('compileFunction', () => vm.compileFunction('return a + b', ['a', 'b'])(1, 2));
t('compileFunction shape', () => [vm.compileFunction('return 1').name, vm.compileFunction('return 1').length, vm.compileFunction('return a', ['a', 'b']).length].join('|'));
t('contextExtensions', () => vm.compileFunction('return x * y', ['y'], { contextExtensions: [{ x: 6 }] })(7));
t('contextExtensions this', () => vm.compileFunction('return x + this.y', [], { contextExtensions: [{ x: 1 }] }).call({ y: 2 }));
t('parsingContext', () => vm.compileFunction('return typeof Array === "function" && Array !== outerArray', ['outerArray'], { parsingContext: vm.createContext({}) })(Array));
t('parsingContext global', () => vm.compileFunction('return g', [], { parsingContext: vm.createContext({ g: 'ctxg' }) })());
t('compileFunction strict', () => vm.compileFunction('"use strict"; return this', [])());
t('compileFunction cache', () => { const f = vm.compileFunction('return 1', [], { produceCachedData: true }); return [f.cachedDataProduced, Buffer.isBuffer(f.cachedData)].join(); });
stackT('compileFunction syntax', () => vm.compileFunction('return a+', ['a'], { filename: 'cf.js' }));

// ------------------------------------------------------------ errors and stacks
stackT('runtime error', () => vm.runInThisContext('\n\nnull.x', { filename: 'bar.js' }));
stackT('line offset', () => vm.runInThisContext('\nthrow new Error("lo")', { filename: 'lo.js', lineOffset: 5 }));
stackT('column offset', () => vm.runInNewContext('null.c', {}, { filename: 'co.js', columnOffset: 4 }));
stackT('syntax error', () => new vm.Script('var a = 1;\n  let b = ;', { filename: 'syn.js', lineOffset: 3 }));
stackT('end of input', () => new vm.Script('foo(', { filename: 'eof.js' }));
stackT('export', () => new vm.Script('export {a}', { filename: 'ex.js' }));
stackT('import', () => new vm.Script('import x from "y"', { filename: 'im.js' }));
stackT('no displayErrors compile', () => new vm.Script('foo(', { displayErrors: false }));
stackT('nested frames', () => vm.runInNewContext('function inner() { throw new TypeError("deep") }\nfunction outer() { inner() }\nouter()', {}, { filename: 'nest.js' }));
stackT('default filename', () => vm.runInNewContext('undefinedFn()'));
stackT('no displayErrors', () => vm.runInNewContext('null.q', {}, { displayErrors: false, filename: 'nd.js' }));
t('thrown primitive', () => { try { vm.runInNewContext('throw "str"'); } catch (e) { return typeof e + ' ' + e; } });
t('stack in script', () => vm.runInThisContext('new Error("q").stack.split("\\n")[1]', { filename: 'q.js' }));

// ------------------------------------------------------------ validation
t('runInContext plain object', () => vm.runInContext('1', {}));
t('runInContext number', () => vm.runInContext('1', 5));
t('Script.runInContext plain', () => new vm.Script('1').runInContext({}));
t('isContext number', () => vm.isContext(5));
t('createContext number', () => vm.createContext(5));
t('microtaskMode', () => vm.createContext({}, { microtaskMode: 'bad' }));
t('codeGeneration.strings', () => vm.createContext({}, { codeGeneration: { strings: 1 } }));
t('code coerced', () => new vm.Script(5).runInThisContext());
t('filename type', () => new vm.Script('1', { filename: 5 }));
t('lineOffset type', () => new vm.Script('1', { lineOffset: 'x' }));
t('cachedData type', () => new vm.Script('1', { cachedData: 'x' }));
t('timeout range', () => vm.runInNewContext('1', {}, { timeout: -1 }));
t('timeout integer', () => vm.runInNewContext('1', {}, { timeout: 1.5 }));
t('compileFunction code', () => vm.compileFunction(5));
t('compileFunction params', () => vm.compileFunction('return a+b', ['a', 5]));
t('compileFunction params type', () => vm.compileFunction('return a+b', 'a'));
t('contextExtensions type', () => vm.compileFunction('return a', [], { contextExtensions: [5] }));
t('measureMemory mode', () => vm.measureMemory({ mode: 'x' }));
t('Script options string', () => new vm.Script('1').runInContext(vm.createContext(), 'x.js'));

// ------------------------------------------------------------ microtasks
const log = [];
globalThis.log = log;
vm.runInThisContext('Promise.resolve().then(() => log.push("this-micro"))');
log.push('after-this');
vm.runInContext('Promise.resolve().then(() => log.push("ctx-micro"))', vm.createContext({ log }));
log.push('after-ctx');
vm.runInContext('Promise.resolve().then(() => log.push("ae-micro"))', vm.createContext({ log }, { microtaskMode: 'afterEvaluate' }));
log.push('after-ae');
Promise.resolve().then(() => log.push('outer-micro'));
process.nextTick(() => log.push('tick'));
setTimeout(() => console.log('order', log.join(',')), 10);
vm.runInNewContext('(async function () { await null; return 5; })')().then((v) => console.log('async', v));
vm.runInNewContext('Promise.reject(new Error("rej"))').catch((e) => console.log('caught', e.message));
