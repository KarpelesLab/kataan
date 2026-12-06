// An ES module graph in TypeScript: `./lib.js` resolves to lib.ts (tsc-style),
// type-only imports/exports vanish, `import.meta` works.
import { greet, type Greeting, VERSION } from "./lib.js";
import type { Shape } from "./shapes.mts";
import * as shapes from "./shapes.mts";
import def from "./lib";
export type { Greeting };
export interface Local { v: number }
const g: Greeting = greet("ts");
const s: Shape = shapes.square(3);
console.log(g, VERSION, s.area(), def);
console.log(import.meta.url.endsWith("main.mts"));
const later = await import("./lib.ts");
console.log(typeof later.greet);
