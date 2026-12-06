// CommonJS TypeScript: `import x = require()` and `export =`, require of
// .ts / .cts files (with and without extension).
import path = require("node:path");
import helper = require("./helper");
const util: { twice(n: number): number } = require("./util.cts");
type Unused = typeof path;
console.log(path.basename(__filename), helper("x"), util.twice(21));
console.log(require.resolve("./helper").endsWith("helper.ts"));
