// node:fs off the main thread: callback and promise forms, FileHandle,
// streams, opendir, bigint stats, fs.watch / watchFile — in a temp
// directory removed at the end.
const fs = require('fs');
const fsp = require('fs/promises');
const path = require('path');
const os = require('os');
const { promisify } = require('util');

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'kio-'));
const p = (n) => path.join(base, n);
const code = (e) => (e ? e.code + ' ' + e.syscall : 'ok');

async function main() {
  // Callback forms report through the loop, after the current tick.
  let sync = true;
  const written = new Promise((done) => fs.writeFile(p('a.txt'), 'alpha', (err) => {
    console.log('writeFile cb', code(err), 'async:', !sync);
    done();
  }));
  sync = false;
  await written;
  await new Promise((done) => fs.readFile(p('a.txt'), 'utf8', (err, s) => { console.log('readFile', s); done(); }));
  await new Promise((done) => fs.readFile(p('missing'), (err) => { console.log('readFile missing', code(err)); done(); }));
  await new Promise((done) => fs.stat(p('a.txt'), (err, st) => { console.log('stat', st.size, st.isFile()); done(); }));
  console.log('promisified stat', (await promisify(fs.stat)(p('a.txt'))).size);

  // Promise forms.
  await fsp.mkdir(p('d/e/f'), { recursive: true });
  for (const n of ['z', 'b', 'a']) await fsp.writeFile(p('d/' + n), n.repeat(3));
  console.log('readdir', (await fsp.readdir(p('d'))).join(','));
  console.log('readdir types', (await fsp.readdir(p('d'), { withFileTypes: true })).map((d) => d.name + (d.isDirectory() ? '/' : '')).join(','));
  console.log('readdir recursive', (await fsp.readdir(p('d'), { recursive: true })).sort().join(','));
  await fsp.appendFile(p('d/a'), '+');
  console.log('appended', await fsp.readFile(p('d/a'), 'utf8'));
  await fsp.rename(p('d/z'), p('d/y'));
  await fsp.copyFile(p('d/y'), p('d/x'));
  console.log('copy', await fsp.readFile(p('d/x'), 'utf8'));
  try { await fsp.rm(p('d')); } catch (e) { console.log('rm dir', e.code); }
  try { await fsp.access(p('nope')); } catch (e) { console.log('access', e.code, e.syscall); }
  console.log('realpath', path.basename(await fsp.realpath(p('d/../a.txt'))));

  // BigInt stats.
  const big = fs.statSync(p('a.txt'), { bigint: true });
  console.log('bigint', typeof big.size, big.size, typeof big.mtimeNs, big.isFile(), big.mtimeMs === big.mtimeNs / 1000000n);
  const big2 = await fsp.stat(p('a.txt'), { bigint: true });
  console.log('bigint promise', big2.size);

  // FileHandle.
  const fh = await fsp.open(p('fh.txt'), 'w+');
  await fh.write('hello world');
  const { bytesRead, buffer } = await fh.read(Buffer.alloc(5), 0, 5, 6);
  console.log('fh read', bytesRead, buffer.toString());
  console.log('fh stat', (await fh.stat()).size);
  await fh.truncate(5);
  await fh.close();
  console.log('fh after close', fs.readFileSync(p('fh.txt'), 'utf8'));

  // fd callback forms.
  const fd = await new Promise((done) => fs.open(p('fd.txt'), 'w+', (e, fd) => done(fd)));
  await new Promise((done) => fs.write(fd, 'abcdef', (e, n) => { console.log('fd write', n); done(); }));
  await new Promise((done) => fs.read(fd, Buffer.alloc(3), 0, 3, 2, (e, n, b) => { console.log('fd read', n, b.toString()); done(); }));
  await new Promise((done) => fs.close(fd, (e) => { console.log('fd close', code(e)); done(); }));
  await new Promise((done) => fs.close(fd, (e) => { console.log('fd close again', code(e)); done(); }));

  // Streams.
  const ws = fs.createWriteStream(p('s.txt'));
  for (let i = 0; i < 5; i++) ws.write('line ' + i + '\n');
  await new Promise((done) => ws.end('end\n', done));
  console.log('ws bytes', ws.bytesWritten);
  const chunks = [];
  await new Promise((done) => fs.createReadStream(p('s.txt'), { encoding: 'utf8', highWaterMark: 8 })
    .on('data', (c) => chunks.push(c)).on('end', done));
  console.log('rs chunks', chunks.length, chunks.join('').split('\n').length);
  const part = [];
  for await (const c of fs.createReadStream(p('s.txt'), { start: 5, end: 12 })) part.push(c);
  console.log('rs range', JSON.stringify(Buffer.concat(part).toString()));
  await new Promise((done) => fs.createReadStream(p('nope')).on('error', (e) => { console.log('rs error', e.code); done(); }));

  // opendir.
  const dir = await fsp.opendir(p('d'));
  const names = [];
  for await (const ent of dir) names.push(ent.name + (ent.isDirectory() ? '/' : ''));
  console.log('opendir', names.sort().join(','));
  const ds = fs.opendirSync(p('d'));
  let n = 0;
  while (ds.readSync()) n++;
  ds.closeSync();
  try { ds.closeSync(); } catch (e) { console.log('dir closed', n, e.code); }

  // fs.watch: a new file and a change are reported (polling; names only).
  const seen = new Set();
  const w = fs.watch(p('d'));
  const got = new Promise((done) => w.on('change', (type, name) => {
    if (name === 'w.txt') seen.add(type);
    if (seen.has('rename')) done();
  }));
  setTimeout(() => fs.writeFileSync(p('d/w.txt'), 'x'), 20);
  await got;
  w.close();
  await new Promise((done) => w.on('close', done));
  console.log('watch', [...seen].includes('rename'));

  // fs.watchFile: the listener sees the new size.
  await new Promise((done) => {
    fs.watchFile(p('a.txt'), { interval: 20 }, function listener(cur, prev) {
      console.log('watchFile', prev.size, '->', cur.size);
      fs.unwatchFile(p('a.txt'), listener);
      done();
    });
    setTimeout(() => fs.writeFileSync(p('a.txt'), 'alpha and more'), 30);
  });

  await fsp.rm(base, { recursive: true });
  console.log('cleaned', fs.existsSync(base));
}
main().catch((e) => { console.log('FAILED', e); fs.rmSync(base, { recursive: true, force: true }); });
