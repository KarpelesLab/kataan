function greet(name) {
    return new Error('hi ' + name);
}
function boom(o) {
  return o.missing.x;
}
const dir = __dirname;
function clean(s) { return s.split('\n').filter((l) => !l.includes('node:')).map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/')).join('\n'); }
console.log(clean(greet('x').stack));
try { boom({}); } catch (e) { console.log(clean(e.stack)); }
//# sourceMappingURL=index.js.map
