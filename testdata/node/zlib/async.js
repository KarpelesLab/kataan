// The asynchronous forms (which run on the I/O thread pool): round trips of
// a large buffer, concurrent calls, the async context carried into their
// callbacks, maxOutputLength, a stream destroyed or reset while a write is
// in flight, brotli.
const zlib = require('zlib');
const { AsyncLocalStorage } = require('async_hooks');
const als = new AsyncLocalStorage();

const big = Buffer.alloc(4 * 1024 * 1024);
let s = 7;
for (let i = 0; i < big.length; i++) {
  s = (s * 1103515245 + 12345) >>> 0;
  big[i] = 97 + ((s >>> 16) % 20);
}

const steps = [];
function next() { const f = steps.shift(); if (f) f(); }

steps.push(() => {
  als.run('gzip-store', () => {
    zlib.gzip(big, (err, out) => {
      console.log('gzip:', err, out.length > 0 && out.length < big.length, 'store:', als.getStore());
      zlib.gunzip(out, (err2, back) => {
        console.log('gunzip:', err2, back.equals(big), 'store:', als.getStore());
        next();
      });
    });
  });
});

steps.push(() => {
  const results = [];
  let left = 8;
  for (let i = 0; i < 8; i++) {
    zlib.deflate(Buffer.alloc(100000 * (i + 1), i), (err, out) => {
      results.push([i, zlib.inflateSync(out).length]);
      if (--left === 0) {
        results.sort((a, b) => a[0] - b[0]);
        console.log('concurrent:', results.map((r) => r.join('=')).join(' '));
        next();
      }
    });
  }
});

steps.push(() => {
  zlib.inflate(zlib.deflateSync(Buffer.alloc(5000)), { maxOutputLength: 100 }, (err) => {
    console.log('maxOutputLength:', err.code, err.message);
    zlib.gunzip(Buffer.from('not gzip at all'), (err2) => {
      console.log('bad input:', err2.code, err2.errno, err2.message);
      next();
    });
  });
});

steps.push(() => {
  const g = zlib.createGzip();
  let data = 0;
  g.on('data', () => data++);
  g.on('error', (e) => console.log('destroyed stream error', e.message));
  g.on('close', () => {
    console.log('destroyed mid-write: close, data events', data);
    next();
  });
  g.write(big);
  g.destroy();
});

steps.push(() => {
  const d = zlib.createDeflateRaw();
  const chunks = [];
  d.on('data', (c) => chunks.push(c));
  d.write(big.subarray(0, 100000));
  d.reset();
  d.end('after reset');
  d.on('end', () => {
    const text = zlib.inflateRawSync(Buffer.concat(chunks), { finishFlush: zlib.constants.Z_SYNC_FLUSH }).toString();
    console.log('reset mid-write:', JSON.stringify(text.slice(-11)));
    next();
  });
});

steps.push(() => {
  const text = big.subarray(0, 300000);
  zlib.brotliCompress(text, (err, out) => {
    console.log('brotliCompress:', err, out.length < text.length);
    zlib.brotliDecompress(out, (err2, back) => {
      console.log('brotliDecompress:', err2, back.equals(text));
      const enc = zlib.createBrotliCompress();
      const parts = [];
      enc.on('data', (c) => parts.push(c));
      enc.on('end', () => {
        console.log('brotli stream:', zlib.brotliDecompressSync(Buffer.concat(parts)).equals(text));
        next();
      });
      for (let i = 0; i < text.length; i += 70000) enc.write(text.subarray(i, i + 70000));
      enc.end();
    });
  });
});

steps.push(() => {
  const order = [];
  const g = zlib.createGunzip();
  g.on('data', (c) => order.push('data ' + c.length));
  g.on('end', () => order.push('end'));
  g.on('finish', () => order.push('finish'));
  g.on('close', () => {
    order.push('close');
    console.log('stream events:', order.join(', '));
    next();
  });
  g.end(zlib.gzipSync(Buffer.alloc(40000, 'z')), () => order.push('end callback'));
});

next();
