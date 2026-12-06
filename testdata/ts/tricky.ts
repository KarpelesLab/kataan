// Edge cases of erasure: ASI around erased syntax, multi-line arrow return
// types, angle-bracket assertions, regex vs division, generics that are
// really comparisons, and types full of `>`, `=>` and template literals.
let a = 1
interface Gap { x: number }
;(function () { console.log("iife after interface") })()
let b: number = 2
type T1 = string
;[a, b] = [b, a]
console.log(a, b)

const multi = (x: number): Array<
  number
> => [x, x];
console.log(multi(3).join("+"));

const angle = <number>(<unknown>"5" as any) * 2;
console.log(angle);

const re = /=>|<T>/g, div = 10 / 2 / 5, v: number = 4;
console.log("a=>b<T>".replace(re, "_"), div, v! / 2);

function gt(x: number, y: number) { return x > y; }
const lt = 1, z = 2;
console.log(gt(lt, z), lt < z, (lt < z) === true, [lt < z, z > lt]);

type Fancy<T> = T extends (infer U)[] ? U : T extends () => infer R ? R : `x${T & string}`;
let fancy: Fancy<number[]> | Map<string, Set<Array<() => void>>> = 7;
console.log(fancy);

class Q<in out T> {
  static #count: number = 0;
  readonly items = new Map<string, T>();
  static make<T,>(): Q<T> { Q.#count++; return new Q<T>(); }
  static get count(): number { return Q.#count; }
}
Q.make<string>(); Q.make();
console.log(Q.count, Q.make<number>().items.size);

const obj = {
  m<T>(this: void, x: T): T { return x; },
  get g(): number { return 1; },
  async *gen(): AsyncGenerator<number> { yield 1; },
};
console.log(obj.m<string>("m"), obj.g, typeof obj.gen);

let u: unknown = "str";
if (typeof u === "string" && (u as string).length > 2) console.log("narrowed");
const tuple: readonly [a: number, b?: string, ...rest: boolean[]] = [1];
console.log(tuple.length);
let asserted = u satisfies unknown as string;
console.log(asserted.toUpperCase());
