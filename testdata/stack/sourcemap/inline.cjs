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
//# sourceMappingURL=data:application/json;charset=utf-8;base64,eyJ2ZXJzaW9uIjogMywgImZpbGUiOiAiZ2VuLmNqcyIsICJzb3VyY2VSb290IjogIiIsICJzb3VyY2VzIjogWyJzcmMvb3JpZy50cyJdLCAibmFtZXMiOiBbXSwgIm1hcHBpbmdzIjogIkFBQ0EsU0FBUztJQUNQLE9BQU87QUFDVDtBQUNBLFNBQVM7RUFDTCxPQUFPLEVBQUUsUUFBUTtBQUNyQiJ9
