// `.wasm` ES-module imports (Node's `--experimental-wasm-modules`):
//
// - math.wasm imports `log` (i32) and the i32 global `base` from ./env.mjs,
//   and `twice` from ./twice.wasm; it exports `add(a, b)` = a + b + base,
//   `report(x)` = log(twice(x)), a memory `mem`, the global `answer` (42) and
//   `add` again as "not an identifier"; its start function logs 7.
// - twice.wasm exports `twice(x)` = x * 2.
// - usecjs.wasm imports `triple` from ./helper.cjs and exports it as `nine`.
// - badlink.wasm imports a function ./env.mjs does not export; bad.wasm is
//   not a module (a truncated header).
import { add, report, mem, answer } from "./math.wasm";
import * as ns from "./math.wasm";
console.log("main body");
console.log(add(1, 2), report(21));
console.log(mem instanceof WebAssembly.Memory, mem.buffer.byteLength, answer instanceof WebAssembly.Global, answer.value);
console.log(Object.keys(ns), ns["not an identifier"] === add, Object.prototype.toString.call(ns));
const dyn = await import("./twice.wasm");
console.log(dyn.twice(5), typeof dyn.default);
const c = await import("./usecjs.wasm");
console.log(c.nine(3));
for (const f of ["./badlink.wasm", "./bad.wasm"]) {
  try { await import(f); } catch (e) { console.log(f, e.name, e instanceof WebAssembly.LinkError, e instanceof WebAssembly.CompileError); }
}
