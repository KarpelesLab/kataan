// Erasable TypeScript syntax: everything here runs under
// `node --experimental-strip-types` (Node 22) and must print the same.
interface Point {
  readonly x: number;
  y?: number;
  [key: string]: unknown;
}
type Pair<A, B = A> = [first: A, second?: B];
type Fn = <T>(x: T) => T;
type Mapped<T> = { readonly [K in keyof T]?: T[K] extends string ? `s_${K & string}` : never };
declare const injected: string;
declare function ambient(x: number): void;
declare global {
  interface Window { kataan: true }
}
declare module "virtual" {
  export const v: number;
}

let count: number = 1;
let maybe!: string;
const p: Point = { x: 1, y: 2 };
const pair: Pair<number> = [1];
function add(a: number, b: number = 2, c?: number): number {
  return a + b + (c ?? 0);
}
console.log(add(1), add(1, 3, 4), p.x, pair.length, count);

// Overloads: the bodiless signatures disappear.
function pick(x: string): string;
function pick(x: number): number;
function pick(x: any): any {
  return x;
}
console.log(pick("s"), pick(2));

// Generics on declarations and calls versus comparisons.
function identity<T extends object | number>(v: T): T { return v; }
const a = 1, b = 2, c = 3;
console.log(identity<number>(5), a < b, b > c, a < b && c > (a), (a < b) > false);
console.log(identity<{ k: Array<Array<number>> }>({ k: [[1]] }).k[0][0]);
const shifted = 64 >> 2, ushift = -1 >>> 28, ge = a >= b;
let acc = 8;
acc >>= 1;
acc >>>= 1;
console.log(shifted, ushift, ge, acc);

// Arrow functions: generic, typed parameters, return types, async.
const id2 = <T,>(x: T): T => x;
const typed = (x: number, y?: string): string => `${x}:${y ?? "-"}`;
const objRet = (): { ok: boolean } => ({ ok: true });
const asyncArrow = async <T>(v: T): Promise<T> => v;
const pred = (x: unknown): x is string => typeof x === "string";
console.log(id2("g"), typed(1), objRet().ok, pred("s"), pred(1));
asyncArrow(7).then((v: number) => console.log("async", v));

// Conditional whose consequent looks like a typed arrow.
const cond = a ? (b) : (c);
const condArrow = a ? (x: number): number => x + 1 : null;
console.log(cond, condArrow && condArrow(1));

// as / satisfies / non-null.
const anyVal: unknown = { deep: { v: 10 } };
const deep = (anyVal as any as { deep: { v: number } }).deep.v;
const cfg = { port: 80 } satisfies Record<string, number>;
const arr: number[] | undefined = [4, 6];
console.log(deep, cfg.port, arr!.length, arr![1]!, arr!.map((n) => n / 2)[0]!);
console.log(`template ${anyVal as string === anyVal} ${arr!.length as number}`);
const half = arr![0]! / 2 / 1;
console.log(half, /x!/.test("x!"), 10 / 2 / 5);
const fnHolder: { f?: () => number } = { f: () => 9 };
console.log(fnHolder.f!(), fnHolder.f?.());

// Classes: modifiers, optional members, abstract, implements, index signatures.
abstract class Shape implements Partial<Point> {
  [prop: string]: any;
  static readonly sides: number = 0;
  protected abstract area(): number;
  public label?: string;
  private secret!: string;
  declare injected: number;
  name: string = "shape";
  describe(this: Shape): string {
    return `${this.name} ${this.area()}`;
  }
  optional?(): void;
}
class Square extends Shape implements Point {
  x = 0;
  private side: number;
  constructor(_ignored: never | undefined, side = 2) {
    super();
    this.side = side;
  }
  protected override area(): number {
    return this.side ** 2;
  }
}
class Box<T> {
  #items: T[] = [];
  add(item: T): this { this.#items.push(item); return this; }
  get size(): number { return this.#items.length; }
}
const sq = new Square(undefined);
console.log(sq.describe(), Object.keys(sq).sort().join(","), "injected" in sq);
console.log(new Box<string>().add("a").add("b").size);
const MyMap = Map;
const m = new MyMap<string, number>([["k", 1]]);
console.log(m.get("k"));

// Generic calls across lines and with template literals.
function tag<T>(s: TemplateStringsArray, ...v: T[]): string { return s.raw.join("|") + v.length; }
console.log(tag<number>`a${1}b${2}c`);
console.log(identity<
  number
>(42));

// Type-only things in expressions.
let u: typeof p.x = 5;
let k: keyof Point = "x";
console.log(u, k);
for (let i: number = 0; i < 2; i++) console.log("loop", i);
try { throw new Error("e"); } catch (e: unknown) { console.log((e as Error).message); }
label: for (const v of [1, 2] as const) { if (v > 1) break label; console.log("of", v); }
