// node:vm from an ES module: its default and named exports.
import vm, { Script, createContext, runInContext, runInNewContext } from 'node:vm';
import * as ns from 'vm';

console.log(typeof vm.Script, Script === vm.Script, ns.default === vm);
console.log(Object.keys(ns).sort().join());
console.log(runInNewContext('a * 2', { a: 21 }));
const ctx = createContext({ hits: 0 });
new Script('hits++').runInContext(ctx);
runInContext('hits++', ctx);
console.log(ctx.hits);
