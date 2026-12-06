class B { constructor(public x: number) {} }
class D extends B {
  constructor(public y: number) {
    if (y) { super(y); }
  }
}
