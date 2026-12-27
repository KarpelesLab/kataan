// `require` looks a bare name up in the `node_modules` walk, then in the
// global folders: `NODE_PATH`'s entries, `$HOME/.node_modules`,
// `$HOME/.node_libraries` and `$PREFIX/lib/node`. (The test runs this with
// NODE_PATH=np1:np2 and HOME=home.) An ES module `import` does not use them.
const Module = require("module");
const rel = (p) => {
  const s = String(p);
  if (/[\\/]lib[\\/]node$/.test(s) && !s.startsWith(__dirname)) return "$PREFIX/lib/node";
  return s.split(__dirname).join(".").replace(/\\/g, "/");
};
for (const id of ["fromnp1", "plainfile", "fromnp2", "fromnp2/sub", "fromhome", "fromlib", "local"]) {
  console.log(id, require(id), rel(require.resolve(id)));
}
try { require("fromnp2/private.js"); } catch (e) { console.log("not-exported", e.code); }
try { require("nowhere"); } catch (e) { console.log("nowhere", e.code); }
console.log("globalPaths", Module.globalPaths.map(rel));
console.log("paths-bare", require.resolve.paths("x").slice(-5).map(rel));
console.log("paths-relative", require.resolve.paths("./x").map(rel), require.resolve.paths("../x").map(rel));
console.log("paths-builtin", require.resolve.paths("fs"), require.resolve.paths("node:fs"));
// `Module._initPaths()` reads the environment again.
process.env.NODE_PATH = require("path").join(__dirname, "np2");
Module._initPaths();
console.log("re-init", Module.globalPaths.map(rel).slice(0, 2), rel(require.resolve("fromnp1")));
try { require("onlynp1"); } catch (e) { console.log("re-init", "onlynp1", e.code); }
import("fromnp2").then(() => console.log("esm-import found"), (e) => console.log("esm-import", e instanceof Error));
