const log = [];
function trace(tag) {
  log.push('eval ' + tag);
  return function (value, ctx) {
    log.push('apply ' + tag + ' ' + ctx.kind + ' ' + String(ctx.name) + ' s=' + ctx.static + ' p=' + ctx.private);
    ctx.addInitializer(function () { log.push('init ' + tag); });
  };
}

@trace('c1') @trace('c2')
class C {
  @trace('m1') @trace('m2') m() { return 1; }
  @trace('sm') static sm() {}
  @trace('f') f = (log.push('field f'), 1);
  @trace('sf') static sf = (log.push('static field sf'), 2);
  @trace('acc') accessor a = 3;
  @trace('pm') #pm() {}
  @trace('g') get g() { return 1; }
  static { log.push('static block'); }
}
log.push('-- new');
new C();
console.log(log.join('\n'));

// replacement
function double(fn, ctx) { return function () { return fn.call(this) * 2; }; }
class D {
  @double m() { return 21; }
  @double get g() { return 5; }
  @double static s() { return 1; }
  @double #p() { return 4; }
  p() { return this.#p(); }
}
console.log(new D().m(), new D().g, D.s(), new D().p(), D.prototype.m.name);

// field init
function plus(n) { return (_, ctx) => (v) => v + n; }
class E { @plus(1) @plus(10) x = 100; @plus(5) static y = 1; @plus(2) #z = 3; z() { return this.#z; } }
console.log(new E().x, E.y, new E().z());

// accessor decorator
function acc({ get, set }, ctx) {
  return { get() { return get.call(this) * 10; }, set(v) { set.call(this, v + 1); }, init(v) { return v + 1000; } };
}
class F { @acc accessor a = 1; @acc static accessor #b = 2; static b() { return F.#b; } }
const f = new F();
console.log(f.a); f.a = 5; console.log(f.a, F.b());

// class replacement
function wrap(cls, ctx) { return class extends cls { extra() { return 'x'; } }; }
@wrap class G { static self() { return G; } }
console.log(new G().extra(), G.self() === G, G.name);

// metadata
function meta(k, v) { return (_, ctx) => { ctx.metadata[k] = v; }; }
@meta('a', 1) class H { @meta('b', 2) m() {} }
class I extends H { @meta('b', 3) m() {} }
console.log(H[Symbol.metadata].a, H[Symbol.metadata].b, I[Symbol.metadata].a, I[Symbol.metadata].b,
  Object.getPrototypeOf(I[Symbol.metadata]) === H[Symbol.metadata], Object.getPrototypeOf(H[Symbol.metadata]));

// access
let acc2;
class J { @((_, c) => { acc2 = c.access; }) #x = 7; static has(o) { return #x in o; } }
const j = new J();
console.log(acc2.get(j), acc2.has(j), acc2.has({}), (acc2.set(j, 9), acc2.get(j)));
try { acc2.get({}); } catch (e) { console.log(e.constructor.name); }
try { acc2.get(1); } catch (e) { console.log(e.constructor.name); }

// receiver
const ns = { tag: 'ns', dec(v, c) { log2.push(this.tag); } };
const log2 = [];
class K { @ns.dec m() {} @(ns.dec) n() {} }
console.log(log2.join(','));
// addInitializer after finish
let late;
class L { @((_, c) => { late = c.addInitializer; }) m() {} }
try { late(() => {}); } catch (e) { console.log('late', e.constructor.name); }
try { class M { @(1) m() {} } } catch (e) { console.log('noncallable', e.constructor.name); }
try { class M { @((_) => 1) m() {} } } catch (e) { console.log('badret', e.constructor.name); }
console.log(typeof Symbol.metadata, Symbol.metadata.toString());
