// `node:v8`: the serializer's wire format against bytes recorded from
// Node 22, both ways, and the shape of the rest of the module.
'use strict';
const v8 = require('v8');
const util = require('util');

const hex = (b) => Buffer.from(b).toString('hex');
const show = (v) => util.inspect(v, { depth: 5, showHidden: false });

// --- serialize: these bytes are what Node 22 writes
const cyc = {}; cyc.self = cyc;
const shared = { s: 1 };
const errNoStack = new RangeError('r'); errNoStack.stack = undefined;
const errCause = new Error('m', { cause: [1] }); errCause.stack = 'S';
const errNamed = new Error('n'); errNamed.name = 'TypeError'; errNamed.stack = undefined;
const values = {
  undef: undefined, nul: null, t: true, f: false,
  i: 42, neg: -1, smimax: 2 ** 31 - 1, smimin: -(2 ** 31), big: 2 ** 31, dbl: 1.5, nan: NaN, negz: -0, inf: -Infinity,
  str: 'hi', latin1: 'hé', u16: '中', astral: '😀', empty: '',
  long: 'x'.repeat(200),
  bigint: 123n, nbig: -(2n ** 70n), zero: 0n, bigs: [0n, -1n, 2n ** 64n],
  arr: [1, 'a'], sparse: [1, , 3], holes: new Array(2), emptyarr: [], arrprops: Object.assign([1], { x: 2 }),
  obj: { a: 1, b: 'x' }, nested: { a: [{ b: null }] }, emptyobj: {}, nullproto: Object.assign(Object.create(null), { k: 1 }),
  intkey: { 1: 2, a: 3, 0: 1 }, bigidx: { 4294967294: 1 }, getter: { get a() { return 5; } },
  symkey: { [Symbol('s')]: 1, a: 1 },
  pad: ['a', '中'], pad2: { ab: '中' },
  cyc, ref: [shared, shared],
  date: new Date(0), date2: new Date(1700000000123), re: /ab+c/gimsuy, re2: /x/d,
  map: new Map([[1, 2], ['k', { v: 1 }]]), set: new Set(['a', 1]),
  ab: new Uint8Array([1, 2]).buffer,
  u8: new Uint8Array([1, 2, 3]), buf: Buffer.from('hi'), f64: new Float64Array([1, -2]), i16: new Int16Array([-1, 2]),
  dv: new DataView(new ArrayBuffer(2)), u8sub: new Uint8Array(new ArrayBuffer(8), 2, 3),
  b64: new BigInt64Array([1n, -1n]), clamped: new Uint8ClampedArray(1),
  numobj: new Number(3), strobj: new String('s'), boolobj: new Boolean(true), falseobj: new Boolean(false), bigobj: Object(5n),
  errNoStack, errCause, errNamed,
};
for (const [k, v] of Object.entries(values)) console.log(k, hex(v8.serialize(v)));

// --- deserialize Node's bytes
const fromNode = {
  obj: 'ff0f6f22016149022201622201787b02',
  nested: 'ff0f6f22016141016f220162307b012400017b01',
  sparse: 'ff0f61034900490249044906400203',
  cyc: 'ff0f6f220473656c665e007b01',
  ref: 'ff0f41026f7b005e01240002',
  map: 'ff0f3b490249043a02',
  set: 'ff0f272201612c01',
  re: 'ff0f522202616203',
  date: 'ff0f440000000000000000',
  u16: 'ff0f63022d4e',
  pad: 'ff0f41022201610063022d4e240002',
  bigint: 'ff0f5a2100000000000000004000000000000000',
  u8: 'ff0f5c0103010203',
  buf: 'ff0f5c0a026869',
  f64: 'ff0f5c0808000000000000f03f',
  dv: 'ff0f5c09020000',
  ab: 'ff0f42020102',
  boxed: 'ff0f41046e000000000000084073220173797a100500000000000000240004',
  err: 'ff0f72546d2204626f6f6d73220f547970654572726f723a20626f6f6d6349022e',
  errPlain: 'ff0f726d22016d2e',
  // A plain `v8.Serializer`'s views, and a sparse array with properties.
  views: 'ff0f410242040000803f5666000400420100563f000100240002',
  // A version-13 view (no flags varint).
  v13: 'ff0d4202010256420001',
};
for (const [k, h] of Object.entries(fromNode)) {
  const v = v8.deserialize(Buffer.from(h, 'hex'));
  // (A view over the input shows where that input sits in the Buffer pool.)
  console.log(k, ArrayBuffer.isView(v) ? v.constructor.name + ' ' + v.byteLength + ' ' + hex(new Uint8Array(v.buffer, v.byteOffset, v.byteLength)) : show(v));
}
const sparseProps = v8.deserialize(Buffer.from('ff0f61034900490249044906220170220171400303', 'hex'));
console.log('sparseProps', sparseProps.length, Object.keys(sparseProps).join(), sparseProps.p);
const backCyc =v8.deserialize(Buffer.from(fromNode.cyc, 'hex'));
console.log('cyc self', backCyc.self === backCyc);
const backRef = v8.deserialize(Buffer.from(fromNode.ref, 'hex'));
console.log('ref same', backRef[0] === backRef[1]);
const backErr = v8.deserialize(Buffer.from(fromNode.err, 'hex'));
console.log('err', backErr instanceof TypeError, backErr.message, JSON.stringify(backErr.stack), backErr.cause,
  Object.getOwnPropertyDescriptor(backErr, 'message').enumerable, Object.getOwnPropertyDescriptor(backErr, 'cause').enumerable);
const inU8 = Buffer.from(fromNode.u8, 'hex');
const backU8 = v8.deserialize(inU8);
console.log('u8 view', backU8.constructor.name, backU8.buffer === inU8.buffer, backU8.byteOffset - inU8.byteOffset);
const backBuf = v8.deserialize(Buffer.from(fromNode.buf, 'hex'));
console.log('buf', Buffer.isBuffer(backBuf), backBuf.toString());

// --- round trips
const round = (v) => v8.deserialize(v8.serialize(v));
console.log(show(round({ a: [1, 2.5, 'three', null, undefined, true], m: new Map([[{ k: 1 }, new Set([1n])]]) })));
console.log(Object.is(round(-0), -0), Number.isNaN(round(NaN)), round('中éx'), round(new Date(5)).getTime());
console.log(show(round(new Float32Array([0.5, 2]))), show(round(new BigUint64Array([5n]))));

// --- errors
for (const v of [function f() {}, () => 1, Symbol('x'), new WeakMap(), new WeakSet(), Promise.resolve(),
  new Proxy({}, {}), new Proxy([], {}), new Map().keys(), new Set().values(), (function () { return arguments; })(1)]) {
  try { v8.serialize(v); console.log('no error'); } catch (e) { console.log(e.name, e.message); }
}
try { v8.serialize({ ok: 1, bad: Symbol('s') }); } catch (e) { console.log(e.name, e.message); }
for (const h of ['ff10', 'ff0f', 'ff0f99', '0f', 'ff0f6f2201617b05']) {
  try { v8.deserialize(Buffer.from(h, 'hex')); console.log('no error'); } catch (e) { console.log(h, e.name, e.message); }
}
try { v8.deserialize('x'); } catch (e) { console.log(e.name, e.code, e.message); }

// --- Serializer / Deserializer
const s = new v8.Serializer();
s.writeHeader();
s.writeValue({ a: new Uint8Array([7]) });
s.writeUint32(300);
s.writeUint64(1, 2);
s.writeDouble(1.5);
s.writeRawBytes(Buffer.from([9, 8]));
const bytes = s.releaseBuffer();
console.log(hex(bytes), bytes.length, hex(s.releaseBuffer()));
const d = new v8.Deserializer(bytes);
console.log(d.getWireFormatVersion(), d.readHeader(), d.getWireFormatVersion());
console.log(show(d.readValue()), d.readUint32(), d.readUint64(), d.readDouble(), show(d.readRawBytes(2)));
try { s.writeRawBytes(1); } catch (e) { console.log(e.name, e.code, e.message); }
try { new v8.Deserializer({}); } catch (e) { console.log(e.name, e.code, e.message); }
try { new v8.Serializer().writeValue(() => {}); } catch (e) { console.log(e.name, e.message); }

// Transfers.
const ab = new ArrayBuffer(4);
const ts = new v8.Serializer();
ts.transferArrayBuffer(7, ab);
ts.writeHeader();
ts.writeValue({ ab, v: new Uint8Array(ab, 1, 2) });
const tb = ts.releaseBuffer();
console.log(hex(tb));
const td = new v8.Deserializer(tb);
const ab2 = new ArrayBuffer(4);
td.transferArrayBuffer(7, ab2);
td.readHeader();
const tr = td.readValue();
console.log(tr.ab === ab2, tr.v.buffer === ab2, tr.v.byteOffset, tr.v.length);

// Host objects through the Default flavours, and a custom subclass.
class Custom extends v8.DefaultSerializer {
  _writeHostObject(o) { this.writeUint32(99); return super._writeHostObject(o); }
}
const cs = new Custom();
cs.writeHeader();
cs.writeValue([new Uint16Array([1, 2])]);
const cb = cs.releaseBuffer();
console.log(hex(cb));
class CustomD extends v8.DefaultDeserializer {
  _readHostObject() { console.log('tag', this.readUint32()); return super._readHostObject(); }
}
const cd = new CustomD(cb);
cd.readHeader();
console.log(show(cd.readValue()));

// --- the rest of the module
console.log(Object.keys(v8).sort().join());
console.log(Object.keys(v8.getHeapStatistics()).join());
const hs = v8.getHeapStatistics();
console.log(Object.values(hs).every((n) => typeof n === 'number' && n >= 0), hs.used_heap_size <= hs.total_heap_size,
  hs.total_heap_size < hs.heap_size_limit);
const spaces = v8.getHeapSpaceStatistics();
console.log(spaces.map((x) => x.space_name).join(), Object.keys(spaces[0]).join());
console.log(Object.keys(v8.getHeapCodeStatistics()).join());
const tag = v8.cachedDataVersionTag();
console.log(typeof tag, Number.isInteger(tag), tag === v8.cachedDataVersionTag());
console.log(v8.setFlagsFromString('--allow-natives-syntax'), v8.setHeapSnapshotNearHeapLimit(1));
try { v8.setFlagsFromString(1); } catch (e) { console.log(e.name, e.code, e.message); }
try { v8.setHeapSnapshotNearHeapLimit(0); } catch (e) { console.log(e.name, e.code, e.message); }
console.log(Object.keys(v8.startupSnapshot).join(), v8.startupSnapshot.isBuildingSnapshot());
try { v8.startupSnapshot.addSerializeCallback(() => {}); } catch (e) { console.log(e.name, e.code, e.message); }
console.log(Object.keys(v8.promiseHooks).join(), typeof v8.promiseHooks.onInit(() => {}),
  typeof v8.promiseHooks.createHook({ init() {} }));
try { v8.promiseHooks.onSettled(1); } catch (e) { console.log(e.name, e.code, e.message); }
console.log(v8.takeCoverage, v8.stopCoverage, typeof v8.queryObjects, typeof v8.writeHeapSnapshot);
const gp = new v8.GCProfiler();
console.log(gp.stop());
gp.start();
const prof = gp.stop();
console.log(Object.keys(prof).join(), prof.version, Array.isArray(prof.statistics));
const snap = v8.getHeapSnapshot();
let json = '';
snap.on('data', (c) => { json += c; });
snap.on('end', () => {
  const parsed = JSON.parse(json);
  console.log('snapshot', Object.keys(parsed.snapshot).join(), Array.isArray(parsed.nodes), Array.isArray(parsed.strings));
});
