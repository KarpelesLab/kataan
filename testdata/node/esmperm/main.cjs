// Run with `--permission --allow-fs-read=<this file>`: the loader's reads
// are refused with Node's ERR_ACCESS_DENIED — a package's `package.json`
// (read first to resolve it), an ES module's source, for `require` and
// `import()` alike.
const path = require("path");
const show = (what, e) =>
  console.log(what, e.name, e.code, e.permission, e.resource && path.relative(__dirname, e.resource).replace(/\\/g, "/"), e.message);
for (const id of ["pkg", "./e.mjs"]) {
  try { console.log(id, require(id)); } catch (e) { show("require " + id, e); }
}
import("./e.mjs")
  .then(() => console.log("import ./e.mjs loaded"), (e) => show("import ./e.mjs", e))
  .then(() => import("pkg"))
  .then(() => console.log("import pkg loaded"), (e) => show("import pkg", e));
