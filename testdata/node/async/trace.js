// node:trace_events without tracing flags: createTracing validates its
// options and records what it enables; getEnabledCategories reports the
// union.
const te = require('trace_events');
console.log(Object.keys(te), te.getEnabledCategories());
const t = te.createTracing({ categories: ['node.perf', 'v8'] });
console.log(t.enabled, t.categories, Object.keys(t), Object.getOwnPropertyNames(Object.getPrototypeOf(t)));
console.log(t.enable(), t.enabled, te.getEnabledCategories());
const t2 = te.createTracing({ categories: ['v8', 'foo'] });
t2.enable();
console.log(te.getEnabledCategories());
t.disable();
console.log(te.getEnabledCategories(), t.enabled);
t2.disable();
console.log(te.getEnabledCategories());
for (const bad of [undefined, null, 5, {}, { categories: 'x' }, { categories: [] }, { categories: [1] }]) {
  try { te.createTracing(bad); console.log('ok'); } catch (e) { console.log(e.name, e.code, e.message); }
}
console.log(require('util').inspect(t));
console.log(t.constructor.name);
