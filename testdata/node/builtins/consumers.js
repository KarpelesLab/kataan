// `node:stream/consumers` over Node streams, web streams, async and sync
// iterables, with string and byte chunks and a failing source.
'use strict';
const consumers = require('stream/consumers');
const { Readable, PassThrough } = require('stream');
const { ReadableStream } = require('stream/web');

console.log(Object.keys(consumers).sort().join(), require('node:stream/consumers') === consumers);

const enc = new TextEncoder();
// A UTF-8 character split across chunks.
const euro = enc.encode('€');
const nodeStream = () => Readable.from([Buffer.from('{"a":'), Buffer.from([0x31, 0x2c]), Buffer.from('"e":"'),
  Buffer.from(euro.subarray(0, 1)), Buffer.from(euro.subarray(1)), Buffer.from('"}')]);
const webStream = (chunks) => new ReadableStream({
  start(c) { for (const x of chunks) c.enqueue(x); c.close(); }
});
async function* gen() { yield 'ab'; yield enc.encode('cd'); yield 'é'; }

(async () => {
  console.log('text node', await consumers.text(nodeStream()));
  console.log('json node', JSON.stringify(await consumers.json(nodeStream())));
  const ab = await consumers.arrayBuffer(nodeStream());
  console.log('arrayBuffer', ab instanceof ArrayBuffer, ab.byteLength);
  const buf = await consumers.buffer(webStream([enc.encode('he'), enc.encode('llo')]));
  console.log('buffer web', Buffer.isBuffer(buf), buf.toString());
  console.log('text web', await consumers.text(webStream(['x', enc.encode('y')])));
  console.log('json web', JSON.stringify(await consumers.json(webStream([enc.encode('[1, 2'), enc.encode(', 3]')]))));
  console.log('text gen', await consumers.text(gen()));
  console.log('buffer gen', (await consumers.buffer(gen())).toString('hex'));
  const b = await consumers.blob(gen());
  console.log('blob', b instanceof Blob, b.size, await b.text());
  console.log('text array', await consumers.text(['a', 'b']));
  const pt = new PassThrough();
  setTimeout(() => { pt.write('late '); pt.end('end'); }, 5);
  console.log('text passthrough', await consumers.text(pt));
  console.log('empty', JSON.stringify(await consumers.text(Readable.from([]))), (await consumers.arrayBuffer(webStream([]))).byteLength);
  const failing = new Readable({ read() { this.destroy(new Error('boom')); } });
  try { await consumers.text(failing); } catch (e) { console.log('error', e.message); }
  try { await consumers.json(webStream(['{bad'])); } catch (e) { console.log('json error', e.name); }
})();
