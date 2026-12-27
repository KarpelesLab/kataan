// An ES module entry whose CommonJS dependency `require()`s ES modules of
// the graph being evaluated.
import "./lib/during.cjs";
import { pending } from "./lib/pending.mjs";
console.log("cycle.mjs body", pending);
export const entry = "entry";
