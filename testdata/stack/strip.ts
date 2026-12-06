// Type stripping keeps every position (`strip.ts.expected`, recorded with
// `node --experimental-strip-types strip.ts`).
interface Point { x: number; y: number }
type Maker = (p: Point) => Error;
const dir: string = __dirname;
function clean(stack: string): string {
  return stack
    .split('\n')
    .filter((l: string) => !/^\s+at /.test(l) || ((l.includes(dir) || l.includes('(<anonymous>)')) && !l.includes('node:')))
    .map((l: string) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
const make: Maker = (p: Point): Error => new Error(`at ${p.x},${p.y}`);
function outer<T extends Point>(p: T): Error { return make(p as Point); }
console.log(clean(outer({ x: 1, y: 2 }).stack as string));
class Shape {
  readonly name: string;
  constructor(name: string) { this.name = name; }
  fail(): never { throw new TypeError(this.name as string); }
}
try { new Shape('square').fail(); } catch (e) { console.log(clean((e as Error).stack!)); }
