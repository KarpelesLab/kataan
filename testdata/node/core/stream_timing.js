// Synchronous vs deferred delivery through Transform / PassThrough /
// Readable / Writable: the order of events relative to the code that
// writes, as Node 22 orders them.
const { PassThrough, Transform, Readable, Writable, Duplex, pipeline } = require('stream');
const log = [];
const say = (s) => log.push(s);
const steps = [];
function step(name, fn) { steps.push([name, fn]); }

step('passthrough data listener then write', (done) => {
  const pt = new PassThrough();
  pt.on('data', (d) => say('data ' + d));
  pt.write('a');
  say('after write a');
  setImmediate(() => {
    pt.write('b');
    say('after write b');
    pt.end('c');
    say('after end');
    pt.on('end', () => { say('end'); done(); });
  });
});

step('passthrough after first tick', (done) => {
  const pt = new PassThrough();
  pt.on('data', (d) => say('data ' + d));
  process.nextTick(() => {
    pt.write('x');
    say('after write x (nextTick)');
    Promise.resolve().then(() => {
      pt.write('y');
      say('after write y (microtask)');
      pt.on('end', () => { say('end'); done(); });
      pt.end();
      say('after end()');
    });
  });
});

step('transform sync callback', (done) => {
  const t = new Transform({
    transform(chunk, enc, cb) { say('transform ' + chunk); cb(null, String(chunk).toUpperCase()); },
    flush(cb) { say('flush'); cb(null, '!'); },
  });
  t.on('data', (d) => say('data ' + d));
  t.on('finish', () => say('finish'));
  t.on('end', () => { say('end'); done(); });
  setImmediate(() => {
    say('write 1 -> ' + t.write('one'));
    say('write 2 -> ' + t.write('two'));
    t.end();
    say('after end');
  });
});

step('transform push multiple', (done) => {
  const t = new Transform({
    transform(chunk, enc, cb) { this.push('p1:' + chunk); this.push('p2:' + chunk); say('before cb'); cb(); say('after cb'); },
  });
  t.on('data', (d) => say('data ' + d));
  t.on('end', () => { say('end'); done(); });
  setImmediate(() => { t.write('z'); say('after write'); t.end(); });
});

step('transform async callback', (done) => {
  const t = new Transform({
    transform(chunk, enc, cb) { setImmediate(() => { say('async cb ' + chunk); cb(null, chunk); }); },
  });
  t.on('data', (d) => say('data ' + d));
  t.on('end', () => { say('end'); done(); });
  setImmediate(() => {
    say('w1 ' + t.write('1'));
    say('w2 ' + t.write('2'));
    t.end();
  });
});

step('readable push while flowing', (done) => {
  const r = new Readable({ read() {} });
  r.on('data', (d) => say('data ' + d));
  r.push('early');
  say('after early push');
  setImmediate(() => {
    r.push('late');
    say('after late push');
    r.push(null);
    say('after push null');
    r.on('end', () => { say('end'); done(); });
  });
});

step('readable paused buffers', (done) => {
  const r = new Readable({ read() {} });
  r.push('a');
  r.push('b');
  r.pause();
  r.on('data', (d) => say('data ' + d));
  say('listener added while paused');
  setImmediate(() => {
    say('resume');
    r.resume();
    say('after resume');
    r.push(null);
    r.on('end', () => { say('end'); done(); });
  });
});

step('readable event', (done) => {
  const r = new Readable({ read() {} });
  r.on('readable', () => {
    let c;
    while ((c = r.read()) !== null) say('read ' + c);
  });
  setImmediate(() => {
    r.push('r1');
    say('after push r1');
    setImmediate(() => {
      r.push(null);
      r.on('end', () => { say('end'); done(); });
    });
  });
});

step('writable callbacks', (done) => {
  const w = new Writable({
    write(chunk, enc, cb) { say('_write ' + chunk); cb(); },
  });
  w.on('finish', () => { say('finish'); done(); });
  w.write('a', () => say('cb a'));
  say('after write a');
  w.write('b', () => say('cb b'));
  say('after write b');
  w.end(() => say('end cb'));
  say('after end');
});

step('writable async write', (done) => {
  const w = new Writable({
    write(chunk, enc, cb) { say('_write ' + chunk); setImmediate(cb); },
    highWaterMark: 2,
  });
  w.on('drain', () => say('drain'));
  w.on('finish', () => { say('finish'); done(); });
  say('w1 ' + w.write('aa'));
  say('w2 ' + w.write('bb'));
  w.end();
});

step('pipe passthrough chain', (done) => {
  const a = new PassThrough();
  const b = new PassThrough();
  a.pipe(b);
  b.on('data', (d) => say('b data ' + d));
  b.on('end', () => { say('b end'); done(); });
  setImmediate(() => {
    a.write('piped');
    say('after a.write');
    a.end();
    say('after a.end');
  });
});

step('duplex push in write', (done) => {
  const d = new Duplex({
    read() {},
    write(chunk, enc, cb) { this.push('echo:' + chunk); cb(); },
    final(cb) { this.push(null); cb(); },
  });
  d.on('data', (c) => say('data ' + c));
  d.on('end', () => { say('end'); done(); });
  setImmediate(() => { d.write('q'); say('after write'); d.end(); });
});

step('pipeline', (done) => {
  const src = Readable.from(['p', 'q']);
  const up = new Transform({ transform(c, e, cb) { cb(null, String(c).toUpperCase()); } });
  const sink = new Writable({ write(c, e, cb) { say('sink ' + c); cb(); } });
  pipeline(src, up, sink, (err) => { say('pipeline done ' + (err ? err.message : 'ok')); done(); });
});

step('objectMode transform', (done) => {
  const t = new Transform({ objectMode: true, transform(o, e, cb) { cb(null, { n: o.n * 2 }); } });
  t.on('data', (o) => say('obj ' + o.n));
  t.on('end', () => { say('end'); done(); });
  setImmediate(() => { t.write({ n: 1 }); t.write({ n: 2 }); say('after writes'); t.end(); });
});

(function run(i) {
  if (i === steps.length) return;
  const [name, fn] = steps[i];
  log.length = 0;
  fn(() => {
    setImmediate(() => {
      console.log('## ' + name);
      for (const l of log) console.log('  ' + l);
      run(i + 1);
    });
  });
})(0);
