// Callees that use `arguments`, and the legacy `f.caller` / `f.arguments`
// of sloppy callees (`arguments.cjs.expected`, recorded with
// `node arguments.cjs`).
const N = 3000;
function sum() {
  let s = 0;
  for (let i = 0; i < arguments.length; i++) s += arguments[i];
  return s;
}
function viaArgs() {
  let s = 0;
  for (let i = 0; i < N; i++) s += sum(i, 1, 2);
  return s;
}
console.log(viaArgs());

function len(a, b) { return arguments.length + (b === undefined ? 10 : 0); }
function lens() {
  let s = 0;
  for (let i = 0; i < N; i++) s += len(i) + len(i, i, i);
  return s;
}
console.log(lens());

function who() { return who.caller === sloppyCaller ? 1 : 0; }
function sloppyCaller() {
  let s = 0;
  for (let i = 0; i < N; i++) s += who();
  return s;
}
console.log(sloppyCaller());

function argsOf(x) { return argsOf.arguments[0] + x; }
function viaLegacy() {
  let s = 0;
  for (let i = 0; i < N; i++) s += argsOf(i);
  return s;
}
console.log(viaLegacy());

function missing(a, b, c) { return (a | 0) + (b === undefined ? 1 : b) + (c === undefined ? 2 : c); }
function fewer() {
  let s = 0;
  for (let i = 0; i < N; i++) s += missing(i) + missing(i, 3) + missing(i, 3, 4, 5);
  return s;
}
console.log(fewer());
