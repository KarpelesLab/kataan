const rel = (s) => String(s).split(require("path").dirname(__dirname)).join(".").replace(/\\/g, "/");
const tryRequire = (what, f) => {
  try { console.log(what, Object.keys(require(f))); } catch (e) { console.log(what, e.name, e.code, rel(e.message)); }
};
console.log("during.cjs body");
// The entry, being evaluated: a cycle.
tryRequire("entry", "../cycle.mjs");
// A module of the entry's graph that has not run yet: a cycle too.
tryRequire("pending", "./pending.mjs");
// A new module importing that one: evaluated now, with it.
tryRequire("via-pending", "./via-pending.mjs");
// A new module importing the entry, being evaluated: a cycle.
tryRequire("to-entry", "./to-entry.mjs");
