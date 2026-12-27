// `require()` of ES modules, as Node 22.12+ does it: the graph is evaluated
// synchronously and `require` returns its namespace.
const path = require("path");
const rel = (s) => String(s).split(__dirname).join(".").replace(/\\/g, "/");

const ns = require("./lib/plain.mjs");
console.log("plain", Object.prototype.toString.call(ns), Object.keys(ns), ns.a, ns.f());
console.log("same", require("./lib/plain.mjs") === ns, Object.isSealed(ns), Object.getPrototypeOf(ns));

// A `default` export without `__esModule`: the namespace gains `__esModule`.
const withDefault = require("./lib/with-default.mjs");
console.log("default", Object.keys(withDefault), withDefault.__esModule, withDefault.default(), withDefault.b);
console.log("default-tag", Object.prototype.toString.call(withDefault));
const own = require("./lib/own-esmodule.mjs");
console.log("own-esmodule", Object.keys(own), own.__esModule, own.default);

// A `"module.exports"` export is what `require` returns.
const mx = require("./lib/module-exports.mjs");
console.log("module.exports", typeof mx, mx.name, mx.extra);

// ESM -> CommonJS -> ESM, nested; a `.js` file of a `"type": "module"` package.
console.log("nested", require("./lib/nest1.mjs").value);
console.log("type-module", require("./modpkg/index.js").kind);

// The `require.cache` entry.
const entry = require.cache[require.resolve("./lib/plain.mjs")];
console.log("cache", entry.loaded, entry.exports === ns, entry.id === entry.filename, module.children.includes(entry));
console.log("extensions", Object.keys(require.extensions), require.extensions[".mjs"].name);

// Top-level `await` anywhere in the graph is refused before anything runs
// (each time).
for (const f of ["./lib/tla.mjs", "./lib/tla.mjs", "./lib/imports-tla.mjs"]) {
  try { require(f); } catch (e) { console.log("tla", f, e.name, e.code, e.message); }
}

// Errors: the evaluation's own (a second `require` of the failed module is a
// cycle error in Node 22), a syntax error, a missing export.
for (const f of ["./lib/throws.mjs", "./lib/throws.mjs", "./lib/bad-syntax.mjs", "./lib/missing-export.mjs"]) {
  try { require(f); } catch (e) { console.log("error", f, e.name, e.code, e.code ? rel(e.message) : ""); }
}
const left = Object.keys(require.cache).map((k) => path.basename(k));
console.log("evicted", left.filter((n) => /throws|tla|bad|missing/.test(n)));

// An ES module that imports a CommonJS module still loading (this one).
try { require("./lib/back.mjs"); } catch (e) { console.log("back", e.name, e.code, rel(e.message)); }

// `import()` shares the module; the `__esModule` namespace is a facade's.
import("./lib/plain.mjs").then((n) => {
  console.log("import-plain", n === ns);
  return import("./lib/with-default.mjs");
}).then((n) => console.log("import-default", n === withDefault, n.default === withDefault.default, "__esModule" in n));
