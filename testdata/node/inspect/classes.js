// Class instances, constructor names, toStringTag, functions and classes.
const util = require('util');
class Foo {}
class Bar { constructor() { this.x = 1; this.y = 'two'; } }
class Baz extends Bar { constructor() { super(); this.z = [3]; } }
console.log(new Foo());
console.log(new Bar());
console.log(new Baz());
console.log([new Foo(), new Bar()]);
console.log({ foo: new Foo(), nested: { bar: new Bar() } });
console.log(util.inspect({ a: { b: { c: new Bar() } } }));
console.log(util.inspect({ a: { b: { c: { d: new Bar() } } } }));
console.log(util.inspect(new Bar(), { depth: -1 }));
class Tagged { get [Symbol.toStringTag]() { return 'TagName'; } }
console.log(new Tagged());
class SameTag { get [Symbol.toStringTag]() { return 'SameTag'; } }
console.log(new SameTag());
const tagObj = { [Symbol.toStringTag]: 'OwnTag', a: 1 };
console.log(tagObj);
const tagHidden = { a: 1 };
Object.defineProperty(tagHidden, Symbol.toStringTag, { value: 'HiddenTag' });
console.log(tagHidden);
const npTag = Object.create(null, { [Symbol.toStringTag]: { value: 'NP' } });
console.log(npTag);
function OldStyle() { this.v = 1; }
console.log(new OldStyle());
OldStyle.prototype.method = function () {};
console.log(new OldStyle());
const anonClass = new (class {})();
console.log(anonClass);
const anonFn = new (function () {})();
console.log(anonFn);
console.log(Foo);
console.log(Bar);
console.log(Baz);
console.log(class {});
console.log(class extends Foo {});
console.log(function named() {});
console.log(function () {});
console.log(() => {});
console.log(async function af() {});
console.log(async () => {});
console.log(function* gen() {});
console.log(async function* agen() {});
const withProps = function wp() {};
withProps.prop = 1;
withProps.other = 'x';
console.log(withProps);
const clsProps = class CP {};
clsProps.staticVal = 3;
console.log(clsProps);
class WithStatic { static s = 1; static m() {} }
console.log(WithStatic);
const boundFn = function orig() {}.bind(null);
console.log(boundFn);
console.log(Math.max);
console.log(Object);
console.log([Array, Map, Promise]);
const nullProtoFn = function npf() {};
Object.setPrototypeOf(nullProtoFn, null);
console.log(nullProtoFn);
console.log(Object.setPrototypeOf(class NPC {}, null));
const renamed = function () {};
Object.defineProperty(renamed, 'name', { value: '' });
console.log(renamed);
console.log({ method() {}, async am() {}, *gm() {}, get g() { return 1; } });
console.log(Object.create(Foo.prototype));
console.log(Object.create(Array.prototype));
class Shape { constructor() { this.kind = 'shape'; } toString() { return 'S'; } }
console.log(String(new Shape()), `${new Shape()}`);
console.log(new Shape());
class Point {
  constructor(x, y) { this.x = x; this.y = y; }
  get len() { return Math.hypot(this.x, this.y); }
}
console.log(new Point(3, 4));
console.log(util.inspect(new Point(3, 4), { getters: true }));
class Priv { #secret = 1; pub = 2; }
console.log(new Priv());
console.log(Object.assign(Object.create({ constructor: { name: 'Fake' } }), { a: 1 }));
const fakeCtor = Object.create(null);
fakeCtor.constructor = Foo;
console.log(fakeCtor);
console.log(new (class Weird { constructor() { return; } })());
