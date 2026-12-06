function greet(name) {
    return new Error('hi ' + name);
}
function boom(o) {
  return o.missing.x;
}
import { fileURLToPath } from 'node:url';
import { dirname } from 'node:path';
const dir = dirname(fileURLToPath(import.meta.url));
console.log(greet('m').stack.split('\n').filter((l) => !l.includes('node:')).map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/')).join('\n'));
//# sourceMappingURL=mod.mjs.map
