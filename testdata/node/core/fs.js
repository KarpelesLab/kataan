const fs = require('fs');
const fsp = require('node:fs/promises');
const path = require('path');
const os = require('os');
const base = fs.mkdtempSync(path.join(os.tmpdir(), 'kfs-'));
const rel = (p) => path.relative(base, p);
const err = (f) => { try { f(); return 'no error'; } catch (e) { return [e.code, (typeof e.errno === "number" && e.errno < 0 ? "neg" : e.errno), e.syscall, e.path && rel(e.path), e.dest && rel(e.dest), e.message.replace(base, '<base>').replace(base, '<base>')].join(' | '); } };
console.log(path.basename(base).startsWith('kfs-'), path.basename(base).length);
const f = path.join(base, 'a.txt');
fs.writeFileSync(f, 'hello');
fs.appendFileSync(f, ' world');
console.log(fs.readFileSync(f, 'utf8'), fs.readFileSync(f).length, fs.readFileSync(f, { encoding: 'hex' }));
console.log(Buffer.isBuffer(fs.readFileSync(f)), fs.readFileSync(f).toString('base64'));
fs.writeFileSync(path.join(base, 'bin'), Buffer.from([0, 255, 128]));
console.log([...fs.readFileSync(path.join(base, 'bin'))]);
const st = fs.statSync(f);
console.log(st.isFile(), st.isDirectory(), st.size, st.mtime instanceof Date, typeof st.mtimeMs, st.isSymbolicLink());
console.log(err(() => fs.readFileSync(path.join(base, 'nope'))));
console.log(err(() => fs.statSync(path.join(base, 'nope'))));
console.log(fs.statSync(path.join(base, 'nope'), { throwIfNoEntry: false }));
console.log(fs.existsSync(f), fs.existsSync(path.join(base, 'nope')));
console.log(fs.mkdirSync(path.join(base, 'd1/d2/d3'), { recursive: true }) === path.join(base, 'd1'));
console.log(fs.mkdirSync(path.join(base, 'd1/d2/d3'), { recursive: true }));
console.log(err(() => fs.mkdirSync(path.join(base, 'd1'))));
console.log(err(() => fs.mkdirSync(path.join(base, 'x/y'))));
fs.writeFileSync(path.join(base, 'd1/f1'), '1');
fs.writeFileSync(path.join(base, 'd1/d2/f2'), '2');
console.log(fs.readdirSync(path.join(base, 'd1')).sort());
console.log(fs.readdirSync(path.join(base, 'd1'), { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : 1).map((d) => [d.name, d.isFile(), d.isDirectory(), rel(d.parentPath)].join(':')));
console.log(fs.readdirSync(path.join(base, 'd1'), { recursive: true }).sort());
console.log(err(() => fs.readdirSync(path.join(base, 'nope'))));
console.log(err(() => fs.rmdirSync(path.join(base, 'd1'))));
console.log(err(() => fs.rmSync(path.join(base, 'd1'))));
console.log(err(() => fs.unlinkSync(path.join(base, 'nope'))));
console.log(err(() => fs.renameSync(path.join(base, 'nope'), path.join(base, 'other'))));
fs.renameSync(f, path.join(base, 'b.txt'));
console.log(fs.existsSync(f), fs.readFileSync(path.join(base, 'b.txt'), 'utf8'));
fs.copyFileSync(path.join(base, 'b.txt'), path.join(base, 'c.txt'));
console.log(err(() => fs.copyFileSync(path.join(base, 'b.txt'), path.join(base, 'c.txt'), fs.constants.COPYFILE_EXCL)));
console.log(fs.realpathSync(path.join(base, 'd1/../c.txt')) === fs.realpathSync(path.join(base, 'c.txt')));
console.log(err(() => fs.accessSync(path.join(base, 'c.txt'), fs.constants.R_OK)));
console.log(err(() => fs.accessSync(path.join(base, 'zz'))));
console.log(err(() => fs.writeFileSync(path.join(base, 'c.txt'), 'x', { flag: 'wx' })));
fs.symlinkSync(path.join(base, 'c.txt'), path.join(base, 'link'));
console.log(fs.lstatSync(path.join(base, 'link')).isSymbolicLink(), fs.statSync(path.join(base, 'link')).isFile(), rel(fs.readlinkSync(path.join(base, 'link'))));
const fd = fs.openSync(path.join(base, 'fd.txt'), 'w+');
console.log(typeof fd, fs.writeSync(fd, 'abcdef'), fs.writeSync(fd, Buffer.from('XY'), 0, 2, 1));
const buf = Buffer.alloc(6);
console.log(fs.readSync(fd, buf, 0, 6, 0), buf.toString(), fs.fstatSync(fd).size);
fs.closeSync(fd);
console.log(err(() => fs.closeSync(fd)));
console.log(err(() => fs.readFileSync(base)));
fs.rmSync(path.join(base, 'd1'), { recursive: true });
console.log(fs.existsSync(path.join(base, 'd1')));
fs.rmSync(path.join(base, 'nope'), { force: true });
console.log(err(() => fs.rmSync(path.join(base, 'nope'))));
console.log(err(() => fs.writeFileSync(path.join(base, 'w'), 42)));
console.log(err(() => fs.readFileSync(42.5)));
fs.readFile(path.join(base, 'b.txt'), 'utf8', (e, d) => {
  console.log('cb readFile', e, d);
  fs.readFile(path.join(base, 'missing'), (e2) => {
    console.log('cb error', e2.code, e2 instanceof Error);
    fs.stat(base, (e3, s) => {
      console.log('cb stat', e3, s.isDirectory());
      promisesPart();
    });
  });
});
console.log('sync end');
async function promisesPart() {
  await fsp.writeFile(path.join(base, 'p.txt'), 'promised');
  console.log('p read', await fsp.readFile(path.join(base, 'p.txt'), 'utf8'));
  await fsp.mkdir(path.join(base, 'pd/a'), { recursive: true });
  console.log('p readdir', (await fsp.readdir(base)).sort().join(','));
  try { await fsp.readFile(path.join(base, 'nada')); } catch (e) { console.log('p error', e.code, e.syscall); }
  console.log('p stat', (await fsp.stat(path.join(base, 'p.txt'))).size);
  await fsp.appendFile(path.join(base, 'p.txt'), '!');
  const fh = await fsp.open(path.join(base, 'p.txt'), 'r');
  console.log('fh', await fh.readFile('utf8'));
  await fh.close();
  try { await fsp.access(path.join(base, 'nada')); } catch (e) { console.log('p access', e.code); }
  await fsp.rm(path.join(base, 'pd'), { recursive: true, force: true });
  await fsp.unlink(path.join(base, 'p.txt'));
  await fsp.rename(path.join(base, 'c.txt'), path.join(base, 'e.txt'));
  console.log('p final', (await fsp.readdir(base)).sort().join(','));
  // streams
  const ws = fs.createWriteStream(path.join(base, 's.txt'));
  ws.write('line1\n');
  ws.end('line2\n');
  ws.on('finish', () => {
    const rs = fs.createReadStream(path.join(base, 's.txt'), { encoding: 'utf8' });
    let acc = '';
    rs.on('data', (c) => { acc += c; });
    rs.on('end', () => {
      console.log('stream', JSON.stringify(acc));
      fs.rmSync(base, { recursive: true, force: true });
      console.log('cleaned', fs.existsSync(base));
    });
  });
}
