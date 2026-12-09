// `node:constants` (deprecated): `os.constants`' groups, `fs.constants` and
// `crypto.constants` merged into one frozen object of
// read-only properties, as Node builds it.
(function (lib) {
"use strict";
var os = globalThis[Symbol.for("kataan.cjs")].builtin("os").constants;
var out = {};
function merge(src) {
  if (!src) return;
  Object.keys(src).forEach(function (k) {
    if (Object.prototype.hasOwnProperty.call(out, k)) return;
    Object.defineProperty(out, k, { value: src[k], writable: false, enumerable: true, configurable: false });
  });
}
merge(os.dlopen);
merge(os.errno);
merge(os.priority);
merge(os.signals);
merge(lib.fs.constants);
var crypto;
// (Absent from a build without `node:crypto`'s native half.)
try { crypto = lib.crypto; } catch (e) { crypto = undefined; }
if (crypto && crypto.constants) {
  // (Node's merge predates `defaultCipherList`, which it leaves out.)
  var cc = Object.assign({}, crypto.constants);
  delete cc.defaultCipherList;
  merge(cc);
}
return Object.freeze(out);
})
