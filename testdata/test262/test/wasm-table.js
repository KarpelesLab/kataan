/*---
description: WebAssembly.Table constructor, length, get/set, grow, maximum
features: [WebAssembly]
---*/
assert.sameValue(typeof WebAssembly.Table, "function", "constructor exists");

// initial slots default to null; .length reflects the count.
var t = new WebAssembly.Table({ element: "anyfunc", initial: 2 });
assert.sameValue(t.length, 2, "initial length");
assert.sameValue(t.get(0), null, "slots start null");

// set stores an exported wasm function; get returns it. (A plain JS function
// is not a funcref: the JS API requires an exported function.)
assert.throws(TypeError, function () { t.set(0, function () {}); }, "plain JS function is not a funcref");
// (func (result i32) i32.const 42) exported as "f".
var f = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([
  0, 97, 115, 109, 1, 0, 0, 0,
  1, 5, 1, 0x60, 0, 1, 0x7f,
  3, 2, 1, 0,
  7, 5, 1, 1, 0x66, 0, 0,
  10, 6, 1, 4, 0, 0x41, 42, 0x0b]))).exports.f;
t.set(0, f);
assert.sameValue(t.get(0)(), 42, "stored function is callable");

// grow(delta) returns the prior length and zero-fills new slots with null.
assert.sameValue(t.grow(3), 2, "grow returns old length");
assert.sameValue(t.length, 5, "grown length");
assert.sameValue(t.get(4), null, "new slot is null");

// Out-of-bounds get/set throw RangeError.
var go = false, so = false;
try { t.get(99); } catch (e) { go = e instanceof RangeError; }
try { t.set(99, f); } catch (e) { so = e instanceof RangeError; }
assert.sameValue(go, true, "get OOB throws RangeError");
assert.sameValue(so, true, "set OOB throws RangeError");

// Growing past the declared maximum throws RangeError.
var capped = new WebAssembly.Table({ element: "anyfunc", initial: 1, maximum: 2 });
var mo = false;
try { capped.grow(5); } catch (e) { mo = e instanceof RangeError; }
assert.sameValue(mo, true, "grow past maximum throws");
assert.sameValue(capped.grow(1), 1, "grow within maximum");

// grow(delta, init) fills new slots with the init value.
var ti = new WebAssembly.Table({ element: "anyfunc", initial: 0 });
ti.grow(2, f);
assert.sameValue(ti.get(1)(), 42, "grow init value");
