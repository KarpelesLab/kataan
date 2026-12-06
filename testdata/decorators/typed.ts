// Standard (TC39) decorators in TypeScript: the stripper leaves them for
// the engine.
function logged<T extends (...a: any[]) => any>(fn: T, ctx: ClassMethodDecoratorContext): T {
  return function (this: unknown, ...args: any[]) {
    console.log(`call ${String(ctx.name)}(${args.join(', ')})`);
    return fn.apply(this, args);
  } as T;
}
function tag(value: string) {
  return (_: unknown, ctx: ClassDecoratorContext) => { ctx.metadata.tag = value; };
}
@tag('svc')
class Service {
  private count: number = 0;
  @logged add(a: number, b: number): number { this.count++; return a + b; }
  accessor label: string = 'x';
}
const s = new Service();
console.log(s.add(2, 3), s.label, (Service as any)[Symbol.metadata].tag);
