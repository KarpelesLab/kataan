// Transform backpressure from its readable side, and stream event timing.
const { Transform, PassThrough, Readable, Writable, pipeline } = require('stream');

let calls = 0;
const t = new Transform({
  objectMode: true,
  highWaterMark: 2,
  transform(c, enc, cb) { calls++; cb(null, c * 10); }
});
const ok = [];
for (let i = 0; i < 8; i++) ok.push(t.write(i));
console.log('write results', ok.join(','), 'transformed', calls);
setImmediate(() => {
  console.log('unread: transformed', calls, 'readable', t.readableLength, 'writable', t.writableLength);
  const got = [];
  t.on('drain', () => got.push('drain'));
  t.on('data', (d) => got.push(d));
  t.on('end', () => {
    console.log('drained', got.join(' '), 'transformed', calls);
    next();
  });
  t.end();
});

function next() {
  // A slow consumer: the producer pauses as the pipe fills.
  const events = [];
  let produced = 0;
  const src = new Readable({
    highWaterMark: 4,
    read() {
      produced++;
      if (produced > 20) this.push(null);
      else this.push(Buffer.alloc(2, produced));
    }
  });
  const pass = new PassThrough({ highWaterMark: 4 });
  let maxAhead = 0;
  const sink = new Writable({
    highWaterMark: 4,
    write(chunk, enc, cb) {
      maxAhead = Math.max(maxAhead, produced);
      setTimeout(cb, 1);
    }
  });
  pass.on('end', () => events.push('pass end'));
  sink.on('finish', () => events.push('sink finish'));
  pipeline(src, pass, sink, (err) => {
    events.push('pipeline ' + err);
    console.log(events.join(' | '));
  });
}
