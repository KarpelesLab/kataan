/*---
description: WASM threads - a shared WebAssembly.Memory's buffer is a SharedArrayBuffer that JS Atomics and wasm atomics share
features: [WebAssembly, SharedArrayBuffer, Atomics]
---*/
function uleb(n) { var b = []; do { var x = n & 0x7f; n >>>= 7; if (n) x |= 0x80; b.push(x); } while (n); return b; }
function sec(id, p) { return [id].concat(uleb(p.length), p); }
function str(s) { return [s.length].concat(s.split("").map(function (c) { return c.charCodeAt(0); })); }
// (import "env" "m" (memory 1 2 shared))
// (func (export "add") (param i32 i32) (result i32) (i32.atomic.rmw.add (local.get 0) (local.get 1)))
// (func (export "wait") (param i32 i32) (result i32) (memory.atomic.wait32 (local.get 0) (local.get 1) (i64.const 0)))
var bytes = new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0].concat(
  sec(1, [1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f]),
  sec(2, [1].concat(str("env"), str("m"), [2, 3, 1, 2])),
  sec(3, [2, 0, 0]),
  sec(7, [2].concat(str("add"), [0, 0], str("wait"), [0, 1])),
  sec(10, [2, 10, 0, 0x20, 0, 0x20, 1, 0xfe, 0x1e, 2, 0, 0x0b,
              12, 0, 0x20, 0, 0x20, 1, 0x42, 0, 0xfe, 0x01, 2, 0, 0x0b])));

assert.sameValue(WebAssembly.validate(bytes), true, "the threads module validates");

var mem = new WebAssembly.Memory({ initial: 1, maximum: 2, shared: true });
assert.sameValue(mem.buffer instanceof SharedArrayBuffer, true, "buffer is a SharedArrayBuffer");
assert.sameValue(Object.isFrozen(mem.buffer), true, "buffer is frozen");
assert.sameValue(mem.buffer, mem.buffer, "buffer identity is stable");
assert.throws(TypeError, function () { new WebAssembly.Memory({ initial: 1, shared: true }); },
  "a shared memory needs a maximum");

var e = new WebAssembly.Instance(new WebAssembly.Module(bytes), { env: { m: mem } }).exports;
var ta = new Int32Array(mem.buffer);
assert.sameValue(e.add(0, 5), 0, "wasm rmw.add returns the old value");
assert.sameValue(Atomics.add(ta, 0, 2), 5, "JS Atomics sees wasm's write");
assert.sameValue(e.add(0, 1), 7, "wasm sees JS's write");
assert.sameValue(e.wait(0, 0), 1, "wait: not-equal");
assert.sameValue(e.wait(0, 8), 2, "wait: timed-out (zero timeout)");
assert.throws(WebAssembly.RuntimeError, function () { e.add(2, 1); }, "unaligned atomic traps");

assert.throws(WebAssembly.LinkError, function () {
  new WebAssembly.Instance(new WebAssembly.Module(bytes),
    { env: { m: new WebAssembly.Memory({ initial: 1, maximum: 2 }) } });
}, "an unshared memory does not satisfy a shared import");

var old = mem.buffer;
assert.sameValue(mem.grow(1), 1, "grow returns the old size");
assert.notSameValue(mem.buffer, old, "grow installs a new buffer");
assert.sameValue(mem.buffer.byteLength, 131072, "the new buffer has the new length");
assert.sameValue(new Int32Array(old)[0], 8, "the old buffer is not detached");
