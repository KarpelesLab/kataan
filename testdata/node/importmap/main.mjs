// Run with `--import-map=import-map.json`: ES module imports go through the
// import map first (bare names, prefixes, URL-like keys, scopes), then
// Node's resolution; `require` does not use it.
import lib from "lib";
import { helper } from "lib/helper.mjs";
import fs from "fs-alias";
import old from "./old.mjs";
import scoped from "./scoped/use.mjs";
import { createRequire } from "node:module";
console.log(lib, "|", helper, "|", typeof fs.readFileSync, "|", old, "|", scoped);
console.log("meta.resolve", import.meta.resolve("lib/helper.mjs").endsWith("/vendor/lib/helper.mjs"));
for (const s of ["blocked", "not-a-url", "remote", "lib/../../main.mjs"]) {
  try { await import(s); console.log(s, "loaded"); } catch (e) { console.log(s, e instanceof Error); }
}
const require = createRequire(import.meta.url);
try { require("lib"); } catch (e) { console.log("require", e.code); }
