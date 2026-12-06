const { Readable, Writable, Transform, PassThrough, Duplex, pipeline, finished } = require('stream');
const sp = require('node:stream/promises');
const out = [];
const log = (...a) => out.push(a.join(' '));

// object-mode Readable.from with data/end events
const step1 = new Promise((done) => {
const r = Readable.from([1, 2, 3]);
r.on('data', (d) => log('data', d));
r.on('end', () => log('end'));
r.on('close', () => { log('close'); done(); });
});

// a custom Readable piped into a Writable
const step2 = () => new Promise((done) => {
let i = 0;
const src = new Readable({
  read() { i++; if (i <= 3) this.push('chunk' + i); else this.push(null); }
});
const chunks = [];
const sink = new Writable({
  write(chunk, enc, cb) { chunks.push(chunk.toString()); cb(); }
});
sink.on('finish', () => log('sink finish', chunks.join(',')));
sink.on('close', done);
src.pipe(sink);
});

// Transform + pipeline
const step3 = () => new Promise((done) => {
const upper = new Transform({
  transform(chunk, enc, cb) { cb(null, chunk.toString().toUpperCase()); }
});
const collected = [];
pipeline(
  Readable.from(['a', 'b', 'c']),
  upper,
  new Writable({ write(c, e, cb) { collected.push(c.toString()); cb(); } }),
  (err) => { log('pipeline done', err === undefined ? 'undefined' : err, collected.join('')); done(upper); }
);
});

// async iteration
(async () => {
  await step1;
  await step2();
  const upper = await step3();
  const got = [];
  for await (const x of Readable.from(['x', 'y'])) got.push(x);
  log('async iter', got.join(''));
  // stream/promises pipeline with an async generator stage
  const res = [];
  await sp.pipeline(
    Readable.from([1, 2, 3]),
    async function* (source) { for await (const n of source) yield n * 10; },
    new Writable({ objectMode: true, write(c, e, cb) { res.push(c); cb(); } })
  );
  log('promises pipeline', res.join(','));
  // error propagation
  try {
    await sp.pipeline(
      Readable.from([1]),
      new Transform({ objectMode: true, transform(c, e, cb) { cb(new Error('boom')); } }),
      new Writable({ objectMode: true, write(c, e, cb) { cb(); } })
    );
  } catch (e) { log('pipeline error', e.message); }
  // PassThrough + setEncoding
  const pt = new PassThrough();
  pt.setEncoding('utf8');
  let s = '';
  pt.on('data', (d) => { s += typeof d + ':' + d + ';'; });
  pt.on('end', () => log('passthrough', s));
  pt.write(Buffer.from([0xe2, 0x82]));
  pt.write(Buffer.from([0xac]));
  pt.end('!');
  await new Promise((res) => pt.on('end', res));
  // backpressure: write returns false past the high-water mark
  const slow = new Writable({ highWaterMark: 4, write(c, e, cb) { setTimeout(cb, 1); } });
  log('write ret', slow.write('abc'), slow.write('defg'));
  slow.on('drain', () => log('drain'));
  await new Promise((res) => slow.once('drain', res));
  // finished
  const w = new Writable({ write(c, e, cb) { cb(); } });
  finished(w, (err) => log('finished cb', err));
  w.end('z');
  await new Promise((res) => setTimeout(res, 5));
  // toArray, paused-mode read()
  log('toArray', (await Readable.from([4, 5]).toArray()).join(','));
  const pr = new Readable({ read() {} });
  pr.push('ab'); pr.push('cd'); pr.push(null);
  pr.on('readable', function () { let c; while ((c = this.read()) !== null) log('read', c.toString()); });
  await new Promise((res) => pr.on('end', res));
  log('instanceof', new Duplex() instanceof Writable, new Transform() instanceof Readable, upper.readable);
  // destroy with error
  const d = new Readable({ read() {} });
  d.on('error', (e) => log('destroy error', e.message));
  d.on('close', () => log('destroy close'));
  d.destroy(new Error('gone'));
  await new Promise((res) => setTimeout(res, 5));
  // write after end
  const we = new Writable({ write(c, e, cb) { cb(); } });
  we.on('error', (e) => log('wae', e.code));
  we.end();
  we.write('x');
  await new Promise((res) => setTimeout(res, 5));
  // class syntax subclassing
  class Counter extends Readable {
    constructor() { super({ objectMode: true }); this.n = 0; }
    _read() { this.n++; this.push(this.n > 2 ? null : this.n); }
  }
  log('counter', (await new Counter().toArray()).join(','));
  console.log(out.join('\n'));
})();
