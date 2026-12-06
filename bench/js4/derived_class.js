// Derived-class construction (original): a three-level class hierarchy with
// super() calls, a class field, an implicit derived constructor, and a method
// call on each new instance.
const N = typeof DC_N === 'number' ? DC_N : 20000000;

class Shape {
  constructor(id) { this.id = id; this.tag = 1; }
  area() { return 0; }
}
class Rect extends Shape {
  constructor(id, w, h) { super(id); this.w = w; this.h = h; }
  area() { return this.w * this.h; }
}
class Square extends Rect {
  constructor(id, s) { super(id, s, s); this.kind = 2; }
}
class Circle extends Shape {
  r = 0;
  constructor(id, r) { super(id); this.r = r; }
  area() { return 3 * this.r * this.r; }
}
class Plain extends Rect {}

let sum = 0;
for (let i = 0; i < N; i++) {
  const k = i & 3;
  let s;
  if (k === 0) s = new Rect(i, i & 7, 3);
  else if (k === 1) s = new Square(i, i & 15);
  else if (k === 2) s = new Circle(i, i & 3);
  else s = new Plain(i, 2, i & 5);
  sum = (sum + s.area() + s.tag + (s.id & 1)) | 0;
}
console.log(sum);
