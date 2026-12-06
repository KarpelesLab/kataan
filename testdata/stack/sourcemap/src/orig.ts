// The original source (types erased in gen.js).
function greet(name: string): Error {
  return new Error('hi ' + name);
}
function boom(o: any) {
    return o.missing.x;
}
