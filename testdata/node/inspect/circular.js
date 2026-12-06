// Circular references (<ref *N> / [Circular *N]), proxies and custom inspectors.
const util = require('util');
const a = { name: 'a' };
a.self = a;
console.log(a);
const b = { name: 'b', list: [] };
b.list.push(b, { up: b });
console.log(b);
const arr = [1];
arr.push(arr);
console.log(arr);
const m = new Map();
m.set('me', m);
console.log(m);
const s = new Set();
s.add(s);
console.log(s);
const x = { id: 'x' };
const y = { id: 'y', x };
x.y = y;
console.log([x, y]);
const p = { q: { r: {} } };
p.q.r.p = p;
p.q.r.q = p.q;
console.log(p);
const two = { first: {}, second: {} };
two.first.loop = two.first;
two.second.loop = two.second;
console.log(two);
const outer = { inner: {} };
outer.inner.back = outer;
outer.inner.self = outer.inner;
console.log(outer);
const shared = { v: 1 };
console.log({ one: shared, two: shared });
const proxied = new Proxy({ target: true }, { get() { return 'trap'; } });
console.log(proxied);
console.log(util.inspect(proxied, { showProxy: true }));
console.log(new Proxy([1, 2], {}));
console.log(new Proxy(function pf() {}, {}));
const { proxy: revocable, revoke } = Proxy.revocable({}, {});
revoke();
console.log(revocable);
console.log(util.types.isProxy(proxied), util.types.isProxy({}));
class Custom {
  [util.inspect.custom](depth, options, inspect) {
    return 'Custom<' + depth + ',' + typeof options.stylize + ',' + (inspect === util.inspect) + '>';
  }
}
console.log(new Custom());
console.log({ nested: new Custom() });
console.log({ a: { b: { c: new Custom() } } });
console.log(util.inspect(new Custom(), { customInspect: false }));
const returnsObj = { [util.inspect.custom]() { return { replaced: [1, 2] }; } };
console.log(returnsObj);
const returnsThis = { v: 1, [util.inspect.custom]() { return this; } };
console.log(returnsThis);
const multi = { [util.inspect.custom]() { return 'line1\nline2'; } };
console.log({ deep: { multi } });
const usesInspect = {
  [util.inspect.custom](depth, opts, inspect) {
    return 'Wrapped ' + inspect({ inner: [1, 2, 3] }, opts);
  },
};
console.log(usesInspect);
const depthCheck = { [util.inspect.custom](depth) { return 'depth=' + depth; } };
console.log(util.inspect({ a: { b: depthCheck } }, { depth: 5 }));
console.log(util.inspect({ a: depthCheck }, { depth: null }));
console.log(util.inspect.custom === Symbol.for('nodejs.util.inspect.custom'));
const legacy = { inspect() { return 'legacy inspect is ignored'; } };
console.log(legacy);
const optsSeen = {
  [util.inspect.custom](depth, opts) {
    const keys = Object.keys(opts).filter((k) => k !== 'stylize').sort();
    return keys.join(',');
  },
};
console.log(optsSeen);
const stylized = { [util.inspect.custom](d, o) { return o.stylize('styled', 'special'); } };
console.log(stylized);
console.log(util.inspect(stylized, { colors: true }));
const arrCirc = [];
arrCirc.push({ arr: arrCirc });
console.log(arrCirc);
const deepCirc = { l1: { l2: { l3: {} } } };
deepCirc.l1.l2.l3.top = deepCirc;
console.log(util.inspect(deepCirc, { depth: 1 }));
console.log(util.format('%j', a));
console.log(util.format('%j', { toJSON() { return 'json!'; } }));
console.log(util.format('%j', undefined));
