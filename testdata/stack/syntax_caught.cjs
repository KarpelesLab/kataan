// A syntax error in a required module, caught: its stack starts with where
// it is in that module's text (file:line, the line, carets), then
// `SyntaxError: <message>`, then the frames of the code that required it.
// Node's own loader frames (`node:internal/...`, version-specific) and
// kataan's are left out, as in the other fixtures. (Node's nine loader
// frames count against the default limit of ten: no limit here.)
'use strict';
Error.stackTraceLimit = Infinity;
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
function load(name) {
  return require(name);
}
function outer() {
  return load('./uncaught/syntax_dep.cjs');
}
try {
  outer();
} catch (e) {
  console.log(e.name, e instanceof SyntaxError);
  console.log(clean(e.stack));
}
// (A second require of it fails again, from its new caller.)
try {
  require('./uncaught/syntax_dep.cjs');
} catch (e) {
  console.log(clean(e.stack));
}
