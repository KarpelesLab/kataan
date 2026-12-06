// Non-erasable TypeScript that kataan rewrites in place (as Node's
// --experimental-transform-types does): enums, parameter properties and
// namespaces. Expected output recorded from Node 22 with that flag.
enum Color { Red, Green = 5, Blue }
enum Mixed { A = 1, B = A * 2, C, S = "str", "quoted key" = 9 }
const enum Flags { None = 0, One = 1 << 0, Two = 1 << 1, Both = One | Two }
declare enum Ambient { X }
enum Color { Purple = 10 }
console.log(Color.Red, Color.Blue, Color[5], Color[Color.Purple]);
console.log(JSON.stringify(Mixed), Flags.Both);
console.log(typeof Ambient);

class Point {
  constructor(public x: number, protected readonly y = 2, private z?: number) {}
  sum(): number { return this.x + this.y + (this.z ?? 0); }
}
class Point3 extends Point {
  tag: string;
  constructor(x: number, public w: number) {
    console.log("before super");
    super(x, 3, 4);
    this.tag = "p3";
  }
}
const p3 = new Point3(1, 9);
console.log(new Point(1).sum(), p3.sum(), p3.w, p3.tag, Object.keys(p3).join());

namespace Geometry {
  export const unit = 1;
  const hidden = 41;
  export function answer(): number { return hidden + unit; }
  export class Vec { constructor(public dx: number) {} }
  export namespace Inner { export const depth = 2; }
  export enum Dir { Up, Down }
  export type Alias = number;
  export interface Shape { area(): number }
}
namespace Geometry {
  export const more = "merged";
}
namespace Types {
  export type T = string;
  export interface I { x: T }
}
namespace A.B.C { export const deep = "abc"; }
console.log(Geometry.unit, Geometry.answer(), new Geometry.Vec(3).dx, Geometry.Inner.depth);
console.log(Geometry.Dir.Down, Geometry.Dir[0], Geometry.more, typeof (globalThis as any).Types);
console.log(A.B.C.deep);
