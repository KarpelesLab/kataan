// The messages V8 gives the common TypeErrors, RangeErrors,
// ReferenceErrors and SyntaxErrors (`messages.cjs.expected`, recorded with
// `node messages.cjs`). Each case prints `label -> Name: message`.
'use strict';
const cases = [];
function t(label, f) { cases.push([label, f]); }
const u = undefined, n = null, o = { a: {}, s: 'str', num: 1, arr: [] };
const big = 1n, sym = Symbol('s');
function fn() {}
const arrow = () => {};
class K { m() {} static s() {} }
// Calling a non-function: V8 names the callee expression.
t('call ident', () => { const x = 1; x(); });
t('call member', () => { o.nope(); });
t('call nested member', () => { o.a.nope(); });
t('call computed str', () => { o['nope'](); });
t('call computed var', () => { const k = 'zz'; o[k](); });
t('call computed num', () => { o.arr[0](); });
t('call string prop', () => { o.s(); });
t('call number prop', () => { o.num(); });
t('call this member', function () { this.q(); }.bind({}));
t('call result', () => { fn()(); });
t('call paren comma', () => { (0, o.nope)(); });
t('call undefined var', () => { u(); });
t('call null var', () => { n(); });
t('call optional', () => { o.nope?.(); o.s?.(); });
t('call in new', () => { new o.nope(); });
t('new non-ctor arrow', () => { new arrow(); });
t('new non-ctor method', () => { new K.prototype.m(); });
t('new number', () => { const x = 1; new x(); });
t('new undefined', () => { new u(); });
t('new member', () => { new o.a(); });
t('class call', () => { K(); });
t('call symbol', () => { sym(); });
t('call tagged', () => { o.nope`x`; });
t('call array method', () => { [].nope(); });
t('call Math', () => { Math.nope(); });
// Reading properties of undefined / null.
t('read undefined', () => { u.x; });
t('read null', () => { n.x; });
t('read nested', () => { o.b.c; });
t('read computed', () => { u[0]; });
t('read computed str', () => { const k = 'kk'; n[k]; });
t('read sym', () => { u[sym]; });
t('write undefined', () => { u.x = 1; });
t('write null', () => { n.x = 1; });
t('write nested', () => { o.b.c = 1; });
t('call on undefined', () => { u.x(); });
t('call on nested undefined', () => { o.b.c(); });
t('destructure undefined', () => { const { a } = u; });
t('destructure null', () => { const { a } = n; });
t('destructure empty pattern', () => { const {} = n; });
t('destructure nested', () => { const { a: { b } } = {}; });
t('destructure param', () => { (({ a }) => a)(); });
t('destructure assign', () => { let a; ({ a } = n); });
t('in on primitive', () => { 'x' in 1; });
t('in on string', () => { 'x' in 'str'; });
t('instanceof non-object', () => { o instanceof 1; });
t('instanceof non-callable', () => { o instanceof {}; });
// Iteration.
t('spread number', () => { [...1]; });
t('spread undefined', () => { [...u]; });
t('spread object', () => { [...o]; });
t('spread call arg', () => { fn(...o); });
t('for-of object', () => { for (const x of o) {} });
t('for-of undefined', () => { for (const x of u) {} });
t('array destructure number', () => { const [x] = 1; });
t('array destructure object', () => { const [x] = o; });
t('array destructure undefined', () => { const [x] = u; });
t('array destructure member', () => { const [x] = o.a; });
t('Array.from non-iterable sym', () => { Array.from({ [Symbol.iterator]: 1 }); });
t('new Map number', () => { new Map(1); });
t('new Set object', () => { new Set({}); });
t('yield* non-iterable', () => { function* g() { yield* 1; } g().next(); });
t('iterator result not object', () => { const it = { [Symbol.iterator]() { return { next() { return 1; } }; } }; for (const x of it) {} });
// Bindings.
t('const assign', () => { const c = 1; c = 2; });
t('const compound', () => { const c = 1; c += 2; });
t('const increment', () => { const c = 1; c++; });
t('tdz read', () => { x; let x = 1; });
t('tdz class', () => { new C(); class C {} });
t('tdz typeof', () => { typeof y; let y; });
t('undeclared read', () => { notDefined; });
t('undeclared assign strict', () => { notDefined2 = 1; });
t('undeclared call', () => { notDefinedFn(); });
// Ranges.
t('array length', () => { new Array(-1); });
t('array length float', () => { new Array(1.5); });
t('array length set', () => { [].length = -1; });
t('toFixed', () => { (1).toFixed(101); });
t('toPrecision', () => { (1).toPrecision(0); });
t('toString radix', () => { (1).toString(1); });
t('repeat negative', () => { 'a'.repeat(-1); });
t('repeat infinity', () => { 'a'.repeat(Infinity); });
t('normalize', () => { 'a'.normalize('x'); });
t('stack overflow', () => { function r() { r(); } r(); });
t('BigInt division by zero', () => { big / 0n; });
t('BigInt from float', () => { BigInt(1.5); });
t('BigInt from string', () => { BigInt('x'); });
t('Date toISOString', () => { new Date(NaN).toISOString(); });
t('String.fromCodePoint', () => { String.fromCodePoint(-1); });
t('typed array length', () => { new Uint8Array(-1); });
t('ArrayBuffer length', () => { new ArrayBuffer(-1); });
t('DataView offset', () => { new DataView(new ArrayBuffer(1), 2); });
t('DataView get', () => { new DataView(new ArrayBuffer(1)).getUint32(0); });
// Operators / conversions.
t('BigInt mix add', () => { big + 1; });
t('BigInt mix mul', () => { 1 * big; });
t('BigInt unary plus', () => { +big; });
t('BigInt Math', () => { Math.max(big); });
t('BigInt >>>', () => { big >>> 1n; });
t('symbol to string', () => { sym + ''; });
t('symbol template', () => { `${sym}`; });
t('symbol to number', () => { sym * 1; });
t('symbol unary minus', () => { -sym; });
t('no primitive', () => { const v = { valueOf() { return {}; }, toString() { return {}; } }; v + 1; });
t('null proto toString', () => { `${Object.create(null)}`; });
t('Symbol new', () => { new Symbol(); });
t('BigInt new', () => { new BigInt(1); });
// Builtins.
t('reduce empty', () => { [].reduce((a, b) => a); });
t('reduceRight empty', () => { [].reduceRight((a, b) => a); });
t('map non-callable', () => { [1].map(1); });
t('forEach non-callable', () => { [1].forEach(o); });
t('filter undefined', () => { [1].filter(); });
t('sort comparator', () => { [1, 2].sort(1); });
t('Object.defineProperty non-object', () => { Object.defineProperty(1, 'x', {}); });
t('Object.defineProperty frozen', () => { Object.defineProperty(Object.freeze({}), 'x', { value: 1 }); });
t('Object.create', () => { Object.create(1); });
t('Object.setPrototypeOf', () => { Object.setPrototypeOf({}, 1); });
t('setPrototypeOf cycle', () => { const a = {}; const b = Object.create(a); Object.setPrototypeOf(a, b); });
t('frozen write', () => { const f = Object.freeze({ q: 1 }); f.q = 2; });
t('frozen add', () => { const f = Object.freeze({}); f.q = 1; });
t('frozen delete', () => { const f = Object.freeze({ q: 1 }); delete f.q; });
t('frozen array push', () => { Object.freeze([]).push(1); });
t('getter-only write', () => { const g = { get x() { return 1; } }; g.x = 2; });
t('non-writable array length', () => { const a = [1]; Object.defineProperty(a, 'length', { writable: false }); a.push(2); });
t('Object.keys undefined', () => { Object.keys(u); });
t('Object.assign null', () => { Object.assign(n); });
t('bind non-callable', () => { Function.prototype.bind.call(1); });
t('apply non-object args', () => { fn.apply(null, 1); });
t('Reflect.apply', () => { Reflect.apply(1); });
t('Reflect.construct', () => { Reflect.construct(arrow, []); });
t('Reflect.get', () => { Reflect.get(1, 'x'); });
t('Proxy revoked', () => { const r = Proxy.revocable({}, {}); r.revoke(); r.proxy.x; });
t('Proxy non-object', () => { new Proxy(1, {}); });
t('Proxy without new', () => { Proxy({}, {}); });
t('Map without new', () => { Map(); });
t('Promise without new', () => { Promise(); });
t('Promise resolver', () => { new Promise(1); });
t('Map.prototype.get on object', () => { Map.prototype.get.call({}, 1); });
t('Set.prototype.add on object', () => { Set.prototype.add.call({}, 1); });
t('Date method on object', () => { Date.prototype.getTime.call({}); });
t('WeakMap key', () => { new WeakMap().set(1, 1); });
t('WeakSet value', () => { new WeakSet().add(1); });
t('WeakRef target', () => { new WeakRef(1); });
t('Symbol.prototype.toString', () => { Symbol.prototype.toString.call(1); });
t('String.prototype.trim null', () => { String.prototype.trim.call(null); });
t('Array.prototype.join null', () => { Array.prototype.join.call(null); });
t('generator running', () => { let it; function* g() { it.next(); } it = g(); it.next(); });
t('class private read', () => { class P { #x; static r(o) { return o.#x; } } P.r({}); });
t('class private write', () => { class P { #x; static w(o) { o.#x = 1; } } P.w({}); });
t('super before this', () => { class A {} class B extends A { constructor() { this.x = 1; super(); } } new B(); });
t('derived no super', () => { class A {} class B extends A { constructor() {} } new B(); });
t('super twice', () => { class A {} class B extends A { constructor() { super(); super(); } } new B(); });
t('extends non-ctor', () => { class A extends u {} });
t('extends object', () => { class A extends o {} });
t('extends bad prototype', () => { function F() {} F.prototype = 1; class A extends F {} });
t('JSON.stringify cycle', () => { const c = {}; c.c = c; JSON.stringify(c); });
t('JSON.stringify BigInt', () => { JSON.stringify(big); });
t('JSON.parse empty', () => { JSON.parse(''); });
t('JSON.parse token', () => { JSON.parse('{x}'); });
t('JSON.parse trailing', () => { JSON.parse('[1,]'); });
t('JSON.parse end', () => { JSON.parse('{"a":'); });
t('JSON.parse after', () => { JSON.parse('1 2'); });
t('JSON.parse undefined', () => { JSON.parse(undefined); });
t('JSON.parse string', () => { JSON.parse('"abc'); });
t('JSON.parse long', () => { JSON.parse('{"aaaaaaaaaaaaaaaaaaaaaaa": 1, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb": x}'); });
t('RegExp invalid', () => { new RegExp('('); });
t('RegExp flags', () => { new RegExp('a', 'zz'); });
t('RegExp range', () => { new RegExp('[b-a]'); });
t('matchAll non-global', () => { 'a'.matchAll(/a/); });
t('replaceAll non-global', () => { 'a'.replaceAll(/a/, ''); });
t('Object.fromEntries', () => { Object.fromEntries([1]); });
t('array length 2**32', () => { const a = []; a.length = 2 ** 32; });
t('decodeURIComponent', () => { decodeURIComponent('%'); });
t('encodeURIComponent', () => { encodeURIComponent('\uD800'); });
t('Atomics float', () => { Atomics.add(new Float64Array(1), 0, 1); });
// Syntax errors (through `Function`).
for (const src of [
  'let a; let a;', 'var 1x;', '({a:1', 'if (', 'a => { yield 1 }',
  '"use strict"; with (a) {}', 'const x;', 'break;', 'continue;',
  'x = 08n', '"unterminated', '`unterminated', '/unterminated', 'a ? b',
  'class { }', 'function () {}', 'super()', 'let let = 1',
  '"use strict"; var eval = 1', 'for (const x of [] ) { } ;}', '1 = 2', '++1',
  'a.b?.c = 1', 'import x from "y"', 'export default 1',
  '"use strict"; delete x', '"use strict"; 010', 'label: label: 1', 'x\\u0',
  '{', '}', ')', 'let [a] ;', 'async function f() { await }', 'function* g() { yield = 1 }',
  '#x', 'class A { #x; #x; }', 'class A { m() { this.#y } }', 'a?.b`c`',
  'new.target = 1', '1++', 'try {}', 'var a = 1 2',
]) t('syntax ' + src, () => { new Function(src); });
// `JSON.parse` errors: the position (with line and column) or the token in
// context.
for (const src of ['', ' ', '{', '[', '{x}', '{"a"}', '{"a" 1}', '{"a":1,}', '{"a":1 "b":2}',
  '[1,]', '[1 2]', '[1,,2]', '01', '-', '-a', '1.', '1e', '1e+', '"a\\x"', '"a\\u12g4"',
  '"a\u0001"', 'tru', 'trux', 'nulll', 'True', 'NaN', '[object Object]', "'a'",
  '{"a":1}\n\n  x', 'abcdefghijklmnopqrstuvwxyz', '[1,2,3,4,5,6,7,8,9,10,11,x]',
  'x123456789012345678901234567890 ', '"\u00e9" x', '\u00e9', '{"a":[1,2}', '{"a":1]', '[1',
  '{"a":1,', '"\\u12']) t('JSON.parse ' + JSON.stringify(src), () => { JSON.parse(src); });
// Arrow parameters and `await` in a `Function` body (V8 points at the
// parameter, the `await`).
for (const src of [
  'await 1', 'x = await 1', 'let x = await f()', 'for await (x of y);', '(a,a)=>1', '(1)=>1',
  '(a, ...b,) => 1', '(x, ...y = 1) => 1', '(a.b) => 1', '({a: 1}) => 1', '(a, ...[b], c) => 1',
  '(...a = 1) => 1', '(a, b c) => 1', 'function f(a,a){"use strict"}',
]) t('Function body ' + src, () => { Function(src); });
// Private members: brand checks name the class (`anonymous` for an
// unnamed one), writes and missing accessor halves name the member.
class Priv {
  #m() {} #x = 1; get #g() { return 1; } set #s(v) {} static #sm() {} static #sf = 1;
  static callM(o) { return o.#m(); } static getX(o) { return o.#x; } static setX(o) { o.#x = 2; }
  static getG(o) { return o.#g; } static writeM(o) { o.#m = 1; } static readS(o) { return o.#s; }
  static writeG(o) { o.#g = 1; } static has(o) { return #x in o; } static callSm(o) { return o.#sm(); }
  static getSf(o) { return o.#sf; }
}
const Anon = class { #m() {} static callM(o) { return o.#m(); } };
t('private method brand', () => Priv.callM({}));
t('private field read brand', () => Priv.getX({}));
t('private field write brand', () => Priv.setX({}));
t('private getter brand', () => Priv.getG({}));
t('private method write', () => Priv.writeM(new Priv()));
t('private setter-only read', () => Priv.readS(new Priv()));
t('private getter-only write', () => Priv.writeG(new Priv()));
t('private in primitive', () => Priv.has(1));
t('private in string', () => Priv.has('str'));
t('static private method brand', () => Priv.callSm({}));
t('static private field brand', () => Priv.getSf({}));
t('anonymous class brand', () => Anon.callM({}));
// `Function.prototype.call` / `apply` on no function: V8 names the call.
const fcall = Function.prototype.call;
t('call.call', () => Function.prototype.call.call(1));
t('apply.call', () => Function.prototype.apply.call(1));
t('call.apply', () => fcall.apply(2));
t('Reflect.apply call', () => Reflect.apply(fcall, 3, []));
t('bind.call', () => Function.prototype.bind.call(1));
// ... reached with no function at all (`undefined`, `null`, a primitive
// never boxed): the call that reached them, else — from a built-in — the
// receiver (`apply` in its own words).
const fapply = Function.prototype.apply, fbind = Function.prototype.bind;
t('call no this', () => { fcall(); });
// (In tail position — a strict arrow's body, a `return` — named all the
// same: a one-op body, hot code, a tag.)
t('call no this tail', () => fcall());
t('call no this return', function () { return fcall(1); });
const tailParam = (h) => h();
function tailReturn(h, x) { return h(x); }
const tailTag = (f) => f`x`;
for (let i = 0; i < 20000; i++) { tailParam(() => 1); tailReturn((x) => x, 1); }
t('tail call parameter', () => tailParam(5));
t('tail call return', () => tailReturn({}, 1));
t('tail call tag', () => tailTag(1));
t('tail call sequence', () => (0, tailParam)());
t('call.call undefined', () => { fcall.call(undefined); });
t('call.call null', () => { fcall.call(null); });
t('apply no this', () => { fapply(); });
t('bound call undefined', () => { fcall.bind()(); });
t('bound call 5', () => { fcall.bind(5)(); });
t('bound apply null', () => { fapply.bind(null)(); });
t('bound bound call', () => { const g = fcall.bind(undefined).bind(null); g(); });
t('member bound call', () => { const m = { f: fcall.bind(undefined) }; m.f(); });
t('map call', () => [1].map(Function.prototype.call));
t('forEach call', () => [1].forEach(fcall));
t('map call null', () => [1].map(fcall, null));
t('map call number', () => [1].map(fcall, 7));
t('map call string', () => [1].map(fcall, 'abc'));
t('map call boolean', () => [1].map(fcall, true));
t('map call bigint', () => [1].map(fcall, 1n));
t('map call object', () => [1].map(fcall, {}));
t('map apply', () => [1].map(Function.prototype.apply));
t('map apply null', () => [1].map(fapply, null));
t('map apply number', () => [1].map(fapply, 7));
t('map apply string', () => [1].map(fapply, 'abc'));
t('map apply symbol', () => [1].map(fapply, Symbol('q')));
t('map apply bigint', () => [1].map(fapply, 1n));
t('map apply object', () => [1].map(fapply, {}));
t('map apply class', () => [1].map(fapply, new (class Foo {})()));
t('map apply array', () => [1].map(fapply, [1, 2]));
t('map apply error', () => [1].map(fapply, new Error('e')));
t('map apply wrapper', () => [1].map(fapply, new Number(1)));
t('map apply regexp', () => [1].map(fapply, /x/));
t('map apply null proto', () => [1].map(fapply, Object.create(null)));
t('map bind', () => [1].map(fbind));
t('bind no this', () => { fbind(); });
// `await` as an arrow's parameter: in an async function it reads as an
// `await` expression (V8 stops at the token after it), in an async
// arrow's own parameters it is no identifier, an `await` expression in
// parameters is illegal.
for (const src of [
  'async function f() { (await) => 1 }', 'async function f() { (a, await) => 1 }',
  'async function f() { (await = 1) => 1 }', 'async function f() { async (await) => 1 }',
  'async (await) => 1', 'async (a, await) => 1', 'async await => 1', 'async ([await]) => 1',
  'async function f() { (x = await 1) => 1 }', 'async function f(await) {}',
  'async function f() { var await; }', 'function* g() { (yield) => 1 }',
]) t('await param ' + src, () => { Function(src); });
// BigInt: a negative exponent (V8 22's wording), a width out of range.
t('BigInt negative exponent', () => 2n ** -1n);
t('BigInt asIntN', () => BigInt.asIntN(-1, 1n));
t('eval syntax', () => { eval('1 +'); });
t('eval ReferenceError', () => { eval('zzz'); });
// `import` / `export` in a script: eval code, a function body.
for (const src of ['export { a };', 'import x from "y";', 'var a = 1; export default a;']) {
  t('eval ' + src, () => { eval(src); });
  t('Function ' + src, () => { Function(src); });
}
for (const [label, f] of cases) {
  try {
    f();
    console.log(label + ' -> (no error)');
  } catch (e) {
    console.log(label + ' -> ' + (e && e.name) + ': ' + (e && e.message));
  }
}
