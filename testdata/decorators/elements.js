const log = [];
const k = (s) => { log.push('key ' + String(s)); return s; };
const d = (t) => { log.push('dec ' + t); return (v, c) => { log.push('apply ' + t + ' ' + String(c.name)); }; };
const sym = Symbol('S');
class A {
  @d(1) [k('a')]() {}
  @d(2) [k(sym)] = 1;
  @d(3) static accessor [k('c')] = 2;
  [k('plain')]() {}
}
console.log(log.join(' | '));
console.log(Object.getOwnPropertyNames(A.prototype).join(), typeof Object.getOwnPropertyDescriptor(A, 'c').get,
  Object.getOwnPropertyDescriptor(A, 'c').get.name, A.c);

// undecorated accessor with computed key evaluated once
let n = 0;
class B { accessor [(n++, 'x')] = 1; }
console.log(n, new B().x);

// derived class with decorated fields
const seen = [];
function rec(_, c) { return function (v) { seen.push(c.name + '=' + v + ':' + (this instanceof Q)); return v; }; }
class P { constructor() { seen.push('P'); } }
class Q extends P { @rec x = 1; @rec #y = 2; constructor() { super(); seen.push('Q'); } }
new Q();
console.log(seen.join(','));

// TDZ: element decorator referencing the class
try { class R { @R m() {} } } catch (e) { console.log('tdz', e.constructor.name); }
// class name inside method after class decorator returns replacement
let inner;
@((c) => class extends c {}) class S { static who() { return S; } }
console.log(S.who() === S, Object.getPrototypeOf(S).name);

// generator / async methods decorated
function id(v, c) { log2.push(c.kind + ':' + c.name); return v; }
const log2 = [];
class T { @id *g() { yield 1; } @id async a() { return 2; } @id static set s(v) {} @id get #pg() { return 3; } pg() { return this.#pg; } }
console.log([...new T().g()].join(), log2.join(','), new T().pg());
new T().a().then((v) => console.log('async', v));

// class expression names and context.name
const names = [];
const cn = (c, ctx) => { names.push(ctx.name); };
const X = @cn class {};
const Y = @cn class Named {};
const o = { [Symbol.iterator]: @cn class {} };
(@cn class {});
console.log(names.map(String).join(','), X.name);

// private method access object
let pmAccess;
class U { @((v, c) => { pmAccess = c.access; }) #m() { return 'pm'; } static get #sg() { return 's'; } }
const u = new U();
console.log(pmAccess.get(u).call(u), 'set' in pmAccess, pmAccess.has(u), Object.keys(pmAccess).join());

// metadata on undecorated: none
class V {}
console.log(V[Symbol.metadata], Object.getOwnPropertyDescriptor(X, Symbol.metadata).enumerable,
  Object.getOwnPropertyDescriptor(X, Symbol.metadata).writable);

// field initializer gets the instance as this; addInitializer this
class W { @((v, c) => { c.addInitializer(function () { this.added = true; }); }) f = 1; }
console.log(new W().added);
class W2 { @((v, c) => { c.addInitializer(function () { this.added = 'm'; }); }) m() {} }
console.log(new W2().added);
// decorator `this` for plain identifier
'use strict';
function thisdec() { log3.push(typeof this); }
const log3 = [];
class Z { @thisdec m() {} }
console.log(log3.join());
// context object shape
let ctxKeys;
class CK { @((v, c) => { ctxKeys = Object.keys(c).join(); }) m() {} }
let classKeys;
@((v, c) => { classKeys = Object.keys(c).join(); }) class CK2 {}
console.log(ctxKeys, '/', classKeys);
// nested decorated classes
@((c) => { c.tag = 'outer'; })
class Outer { static inner = @((c) => { c.tag = 'inner'; }) class { @((v) => v) m() {} }; }
console.log(Outer.tag, Outer.inner.tag);
