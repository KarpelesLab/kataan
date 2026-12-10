// Buffer's Node-specific shape: the per-encoding slice / write methods'
// names, FastBuffer as Buffer[Symbol.species], SlowBuffer, and
// Buffer.prototype.inspect (util.inspect.custom) — recorded from Node 22.13.
const util = require('util');
const { SlowBuffer } = require('buffer');

const proto = Buffer.prototype;
for (const e of ['ascii', 'latin1', 'utf8', 'ucs2', 'hex', 'base64', 'base64url']) {
  for (const kind of ['Slice', 'Write']) {
    const f = proto[e + kind];
    console.log(e + kind, JSON.stringify(f.name), f.length);
  }
}
const b = Buffer.from('hello');
console.log(b.utf8Write('HE', 0), b.latin1Write('l', 2), b.asciiWrite('L', 3), b.toString(), b.hexSlice(1, 3));

// FastBuffer
const species = Object.getOwnPropertyDescriptor(Buffer, Symbol.species);
const FB = Buffer[Symbol.species];
console.log(typeof species.get, species.set, species.enumerable, species.configurable, species.get.name, species.get.length);
console.log(FB.name, FB.length, FB === Buffer, Object.getPrototypeOf(FB) === Uint8Array, FB.prototype === proto);
const pd = Object.getOwnPropertyDescriptor(FB, 'prototype');
console.log(pd.writable, pd.enumerable, pd.configurable);
const made = new FB(3);
console.log(made, made instanceof Buffer, made.constructor === Buffer, Buffer.isBuffer(made));
console.log(new FB(new Uint8Array([1, 2, 3]).buffer, 1, 2));
try { FB(2); } catch (e) { console.log(e.constructor.name); }
const m = b.map((x) => x + 1);
console.log(m, Object.getPrototypeOf(m) === proto, b.filter((x) => x > 0x60).constructor.name);
console.log(b.subarray(1).constructor === Buffer, b.slice(1).constructor === Buffer);

// SlowBuffer
console.log(SlowBuffer.name, SlowBuffer.length, Object.getPrototypeOf(SlowBuffer) === Uint8Array);
console.log(Object.getPrototypeOf(SlowBuffer.prototype) === Uint8Array.prototype, SlowBuffer.prototype.constructor === SlowBuffer);
const spd = Object.getOwnPropertyDescriptor(SlowBuffer, 'prototype');
console.log(spd.writable, spd.enumerable, spd.configurable);
const s = SlowBuffer(4), sn = new SlowBuffer(2);
console.log(s, sn, s instanceof Buffer, s instanceof SlowBuffer, s.constructor.name);
try { SlowBuffer(-1); } catch (e) { console.log(e.code); }

// Buffer.prototype.inspect
const custom = util.inspect.custom;
const ipd = Object.getOwnPropertyDescriptor(proto, 'inspect');
console.log(typeof proto.inspect, proto.inspect.name, proto.inspect.length, proto[custom] === proto.inspect, ipd.writable, ipd.enumerable, ipd.configurable);
console.log(b.inspect(), Buffer.alloc(0).inspect(), Buffer.alloc(60, 1).inspect());
console.log(util.inspect(b), util.inspect([b, { b }]), `${util.format('%o', Buffer.from([1]))}`);
const withProp = Buffer.from('ab');
withProp.extra = 1;
console.log(util.inspect(withProp), withProp.inspect());
console.log(util.inspect(b, { colors: true }), util.inspect(b, { customInspect: false }).split('\n').length);
class Sub extends Buffer {}
const sub = Buffer.from('xy');
Object.setPrototypeOf(sub, Sub.prototype);
console.log(util.inspect(sub));
console.log(util.inspect({ nested: { deeper: { buf: Buffer.from('z') } } }, { depth: 0 }));
// A user's override takes over; restoring the built-in restores the output.
const saved = proto[custom];
proto[custom] = function () { return 'custom!'; };
console.log(util.inspect(b), [b]);
proto[custom] = saved;
console.log(util.inspect(b));

// buffer.INSPECT_MAX_BYTES is an accessor; both inspectors follow it.
const bufmod = require('buffer');
const maxd = Object.getOwnPropertyDescriptor(bufmod, 'INSPECT_MAX_BYTES');
console.log(typeof maxd.get, typeof maxd.set, maxd.enumerable, maxd.configurable, bufmod.INSPECT_MAX_BYTES);
bufmod.INSPECT_MAX_BYTES = 2;
console.log(Buffer.from('abcd'), util.inspect(Buffer.from('abc')), Buffer.from('abcd').inspect(), [Buffer.from('ab')]);
bufmod.INSPECT_MAX_BYTES = 0;
console.log(Buffer.from('ab'));
bufmod.INSPECT_MAX_BYTES = 2.5;
console.log(Buffer.from('abcd'));
for (const v of [-1, '3', NaN]) {
  try { bufmod.INSPECT_MAX_BYTES = v; } catch (e) { console.log(e.code, e.message); }
}
bufmod.INSPECT_MAX_BYTES = 50;
console.log(Buffer.alloc(51));
