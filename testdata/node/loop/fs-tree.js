// Directory trees: recursive readdir (sync / callback / promise), fs.cp in
// all three forms with its options and errors, and fs.opendir's streaming
// Dir — in a temp directory removed at the end.
const fs = require('fs');
const fsp = require('fs/promises');
const path = require('path');
const os = require('os');
const { promisify } = require('util');

const base = fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-tree-'));
const p = (...xs) => path.join(base, ...xs);
const rel = (s) => s.split(base).join('<tmp>').split(path.sep).join('/');
const show = (e) => [e.name, e.code, JSON.stringify(rel(e.message))].join(' ');
const tree = (dir) => fs.readdirSync(dir, { recursive: true, withFileTypes: true })
  .map((d) => rel(path.join(d.parentPath, d.name)).slice(rel(dir).length + 1) + (d.isDirectory() ? '/' : d.isSymbolicLink() ? '@' : '=' + fs.readFileSync(path.join(d.parentPath, d.name), 'utf8')))
  .sort().join(' ');

fs.mkdirSync(p('src', 'a', 'b'), { recursive: true });
fs.mkdirSync(p('src', 'c'));
fs.writeFileSync(p('src', 'f.txt'), 'top');
fs.writeFileSync(p('src', 'a', 'g.txt'), 'mid');
fs.writeFileSync(p('src', 'a', 'b', 'h.txt'), 'deep');
fs.writeFileSync(p('src', 'c', 'skip.log'), 'log');
fs.symlinkSync('f.txt', p('src', 'link'));

async function main() {
  // Recursive readdir: breadth first, each level in byte order.
  console.log('sync', fs.readdirSync(p('src'), { recursive: true }).join(','));
  const ents = fs.readdirSync(p('src'), { recursive: true, withFileTypes: true });
  console.log('sync types', ents.map((d) => rel(d.parentPath) + ':' + d.name + (d.isDirectory() ? '/' : '')).join(','));
  const cbNames = await promisify(fs.readdir)(p('src'), { recursive: true });
  console.log('callback', cbNames.join(','));
  const pTypes = await fsp.readdir(p('src'), { recursive: true, withFileTypes: true });
  console.log('promise types', pTypes.map((d) => d.name + (d.isSymbolicLink() ? '@' : '')).sort().join(','));
  try { await fsp.readdir(p('nope'), { recursive: true }); } catch (e) { console.log('missing', show(e), e.syscall); }

  // cp, recursive, in the three forms.
  fs.cpSync(p('src'), p('sync'), { recursive: true });
  console.log('cpSync', tree(p('sync')));
  console.log('link kept', fs.readlinkSync(p('sync', 'link')) === p('src', 'f.txt'));
  await promisify(fs.cp)(p('src'), p('cb'), { recursive: true });
  console.log('cp callback', tree(p('cb')));
  await fsp.cp(p('src'), p('prom'), { recursive: true, verbatimSymlinks: true });
  console.log('cp promise', tree(p('prom')), fs.readlinkSync(p('prom', 'link')));
  await fsp.cp(p('src', 'f.txt'), p('new', 'deeper', 'f.txt'));
  console.log('parents made', fs.readFileSync(p('new', 'deeper', 'f.txt'), 'utf8'));
  await fsp.cp(p('src'), p('deref'), { recursive: true, dereference: true });
  console.log('dereference', fs.lstatSync(p('deref', 'link')).isSymbolicLink(), fs.readFileSync(p('deref', 'link'), 'utf8'));

  // force / errorOnExist.
  fs.writeFileSync(p('sync', 'f.txt'), 'changed');
  fs.cpSync(p('src', 'f.txt'), p('sync', 'f.txt'), { force: false });
  console.log('force false keeps', fs.readFileSync(p('sync', 'f.txt'), 'utf8'));
  fs.cpSync(p('src', 'f.txt'), p('sync', 'f.txt'));
  console.log('force overwrites', fs.readFileSync(p('sync', 'f.txt'), 'utf8'));
  try { fs.cpSync(p('src'), p('sync'), { recursive: true, force: false, errorOnExist: true }); } catch (e) { console.log('errorOnExist sync', e.name, e.code, /^Target already exists: cp returned EEXIST \(.* already exists\) /.test(e.message)); }
  try { await fsp.cp(p('src', 'f.txt'), p('sync', 'f.txt'), { force: false, errorOnExist: true }); } catch (e) { console.log('errorOnExist', show(e), e.errno > 0 ? 'pos' : 'neg', e.syscall, rel(e.path)); }

  // preserveTimestamps.
  const old = new Date('2001-02-03T04:05:06Z');
  fs.utimesSync(p('src', 'a', 'g.txt'), old, old);
  await fsp.cp(p('src', 'a', 'g.txt'), p('stamped.txt'), { preserveTimestamps: true });
  console.log('preserveTimestamps', fs.statSync(p('stamped.txt')).mtime.toISOString());

  // filter: sync, async (a promise), a rejected directory skips its subtree.
  const seen = [];
  fs.cpSync(p('src'), p('filtered'), {
    recursive: true,
    filter: (s, d) => { seen.push(rel(s)); return !s.endsWith('.log') && path.basename(s) !== 'b'; }
  });
  console.log('filter sync', tree(p('filtered')));
  console.log('filter saw', seen.sort().join(','));
  await fsp.cp(p('src'), p('afiltered'), {
    recursive: true,
    filter: async (s) => path.basename(s) !== 'a'
  });
  console.log('filter async', tree(p('afiltered')));
  try { fs.cpSync(p('src'), p('x'), { recursive: true, filter: async () => true }); } catch (e) { console.log('promise filter in sync', e.code); }
  try { await fsp.cp(p('src'), p('x'), { recursive: true, filter: () => { throw new Error('boom'); } }); } catch (e) { console.log('filter throws', e.message); }
  await fsp.cp(p('src'), p('none'), { recursive: true, filter: () => false });
  console.log('root filtered out', fs.existsSync(p('none')));

  // Errors, sync wording and SystemError wording.
  fs.writeFileSync(p('plain'), '');
  const cases = [
    ['no recursive', p('src'), p('t1')],
    ['same', p('src', 'f.txt'), p('src', 'f.txt')],
    ['into self', p('src'), p('src', 'a', 'z'), { recursive: true }],
    ['dir onto file', p('src'), p('plain'), { recursive: true }],
    ['file onto dir', p('src', 'f.txt'), p('src', 'a')],
    ['missing', p('nope'), p('t2')]
  ];
  for (const [name, s, d, o] of cases) {
    try { fs.cpSync(s, d, o); console.log(name, 'sync ok'); } catch (e) { console.log(name, 'sync', show(e)); }
    try { await fsp.cp(s, d, o); console.log(name, 'ok'); } catch (e) { console.log(name, show(e)); }
  }

  // opendir: entries a batch at a time, read / readSync / iteration / close.
  for (let i = 0; i < 5; i++) fs.writeFileSync(p('src', 'c', 'n' + i), '');
  const dir = await fsp.opendir(p('src', 'c'), { bufferSize: 2 });
  console.log('Dir', dir instanceof fs.Dir, rel(dir.path));
  const got = [];
  const first = await dir.read();
  got.push(first.name);
  got.push(dir.readSync().name);
  await new Promise((done) => dir.read((err, e) => { got.push(e.name); done(); }));
  for await (const e of dir) got.push(e.name + (e.isFile() ? '' : '?') + ':' + rel(e.parentPath));
  console.log('entries', got.length, got.map((n) => n.split(':')[0]).sort().join(','));
  console.log('parentPath', got.slice(3).every((n) => n.endsWith(':<tmp>/src/c')));
  try { dir.readSync(); } catch (e) { console.log('after iteration', e.code); }
  try { await dir.close(); } catch (e) { console.log('close twice', e.code); }
  const ds = fs.opendirSync(p('src', 'a'));
  const names = [];
  let e;
  while ((e = ds.readSync()) !== null) names.push(e.name + (e.isDirectory() ? '/' : ''));
  console.log('readSync', names.sort().join(','), ds.readSync());
  ds.closeSync();
  try { ds.closeSync(); } catch (x) { console.log('closeSync twice', x.code); }
  const cbDir = await new Promise((resolve, reject) => fs.opendir(p('src'), (err, d) => (err ? reject(err) : resolve(d))));
  const both = await Promise.all([cbDir.read(), cbDir.read(), cbDir.read()]);
  // Directory order is the OS's: check the three reads are distinct entries, not which.
  console.log('concurrent reads', both.length, new Set(both.map((d) => d.name)).size, both.every((d) => ['a', 'c', 'f.txt', 'link'].includes(d.name)));
  await cbDir.close();
  try { await fsp.opendir(p('nope')); } catch (x) { console.log('opendir missing', show(x), x.syscall); }
  try { fs.opendirSync(p('src'), { bufferSize: 0 }); } catch (x) { console.log('bufferSize', x.code); }
}

main().finally(() => {
  fs.rmSync(base, { recursive: true, force: true });
  console.log('cleaned', !fs.existsSync(base));
});
