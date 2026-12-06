// Eval and `Function(…)` code: its frames lead their location with where
// it was compiled, `at eval (eval at f (file:line:col), <anonymous>:l:c)`,
// nested evals naming the outer eval's origin (`eval.cjs.expected`,
// recorded with `node eval.cjs`). Frames of Node's own runtime are left out.
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || ((l.includes(dir) || l.includes('<anonymous>')) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
function p(e) { console.log(clean(e.stack)); }
function f() { return eval('\n  new Error("in eval")'); }
p(f());
function g() { return eval('(function inner() { return new Error("nested fn"); })()'); }
p(g());
p(eval('new Error("top eval")'));
const ind = eval;
p(ind('new Error("indirect")'));
function h() { return eval('eval("new Error(\\"double\\")")'); }
p(h());
p(new Function('a', 'return new Error("fn ctor")')(1));
function k() { return new Function('return new Error("fn ctor in k")')(); }
p(k());
try { eval('null.x'); } catch (e) { p(e); }
const o = { m() { return eval('new Error("in method")'); } };
p(o.m());
p((() => eval('new Error("in arrow")'))());
for (let i = 0; i < 2; i++) p(eval('new Error("loop " + i)'));
Error.prepareStackTrace = (e, s) => s
  .filter((c) => c.isEval() || (c.getFileName() || '').includes(dir))
  .map((c) => [c.getFunctionName(), c.isEval(), clean(String(c.getEvalOrigin())), c.getLineNumber(), c.getColumnNumber()].join('|'))
  .join('\n');
console.log(f().stack);
console.log(k().stack);
