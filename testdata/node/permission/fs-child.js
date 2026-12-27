// Run by fs.js under `--permission`: `fs-child.js <root> <form>`.
const fs = require('fs');
const path = require('path');
const [root, form] = process.argv.slice(2);
const { uid, gid, cases } = JSON.parse(fs.readFileSync(path.join(root, 'cases.json'), 'utf8'));

function rel(s) {
  if (typeof s !== 'string') return String(s);
  if (s === root) return '.';
  return s.split(root + path.sep).join('').replace(/([\\/])c\d+(?=[\\/]|$)/g, '');
}
function show(e) {
  if (!e) return 'ok';
  if (e.code === 'ERR_ACCESS_DENIED') return 'DENIED ' + (e.permission || "''") + ' ' + (rel(e.resource) || "''");
  return e.code || String(e);
}

function call(c, i) {
  const A = path.join(root, c.a || 'RW', 'c' + i);
  const B = c.b && path.join(root, c.b, 'c' + i);
  const id = [uid, gid];
  switch (c.op) {
    case 'readFile': return ['readFile', A + '/f'];
    case 'writeFile': return ['writeFile', A + '/new', 'x'];
    case 'appendFile': return ['appendFile', A + '/f', 'x'];
    case 'stat': return ['stat', A + '/f'];
    case 'lstat': return ['lstat', A + '/lnk'];
    case 'readdir': return ['readdir', A + '/dir'];
    case 'readdirRec': return ['readdir', A + '/dir', { recursive: true }];
    case 'mkdir': return ['mkdir', A + '/nd'];
    case 'mkdirRec': return ['mkdir', A + '/nd/x/y', { recursive: true }];
    case 'rmdir': return ['rmdir', A + '/empty'];
    case 'rm': return ['rm', A + '/f'];
    case 'rmRec': return ['rm', A + '/dir', { recursive: true }];
    case 'unlink': return ['unlink', A + '/f'];
    case 'realpath': return ['realpath', A + '/lnk'];
    case 'access': return ['access', A + '/f'];
    case 'accessW': return ['access', A + '/f', fs.constants.W_OK];
    case 'exists': return ['exists', A + '/f'];
    case 'readlink': return ['readlink', A + '/lnk'];
    case 'chmod': return ['chmod', A + '/f', 0o644];
    case 'chown': return ['chown', A + '/f'].concat(id);
    case 'lchown': return ['lchown', A + '/lnk'].concat(id);
    case 'truncate': return ['truncate', A + '/f', 1];
    case 'utimes': return ['utimes', A + '/f', 1, 1];
    case 'lutimes': return ['lutimes', A + '/f', 1, 1];
    case 'mkdtemp': return ['mkdtemp', A + '/t-'];
    case 'openR': return ['open', A + '/f', 'r'];
    case 'openRplus': return ['open', A + '/f', 'r+'];
    case 'openW': return ['open', A + '/f', 'w'];
    case 'openA': return ['open', A + '/f', 'a'];
    case 'openAplus': return ['open', A + '/f', 'a+'];
    case 'openWx': return ['open', A + '/nf', 'wx'];
    case 'opendir': return ['opendir', A + '/dir'];
    case 'rename': return ['rename', A + '/f', B + '/to'];
    case 'copyFile': return ['copyFile', A + '/f', B + '/to'];
    case 'cp': return ['cp', A + '/f', B + '/to'];
    case 'cpDir': return ['cp', A + '/dir', B + '/to', { recursive: true }];
    case 'symlink': return ['symlink', A + '/f', B + '/to'];
    case 'link': return ['link', A + '/f', B + '/to'];
  }
  throw new Error('no case ' + c.op);
}

// (Handles a successful call leaves open.)
function settle(v) {
  if (v && typeof v.closeSync === 'function') v.closeSync();
  else if (v && typeof v.close === 'function') return v.close();
  else if (typeof v === 'number') fs.closeSync(v);
}

const out = [];
const todo = cases.map((c, i) => [c, i]).filter(([c]) => c.form === form);
function next() {
  const item = todo.shift();
  if (!item) { console.log(out.join('\n')); return; }
  const [c, i] = item;
  const [name, ...args] = call(c, i);
  const tag = form + ' ' + c.op + ' ' + c.a + (c.b ? ' ' + c.b : '') + ' =>';
  if (form === 'sync') {
    try {
      const v = name === 'exists' ? fs.existsSync(...args) : fs[name + 'Sync'](...args);
      out.push(tag + ' ' + (typeof v === 'boolean' ? v : 'ok'));
      settle(v);
    } catch (e) { out.push(tag + ' ' + show(e)); }
    next();
  } else if (form === 'callback') {
    try {
      if (name === 'exists') {
        fs.exists(...args, (v) => { out.push(tag + ' callback ' + v); setImmediate(next); });
        return;
      }
      fs[name](...args, (e, v) => {
        out.push(tag + ' callback ' + show(e));
        if (!e) settle(v);
        setImmediate(next);
      });
    } catch (e) { out.push(tag + ' throws ' + show(e)); setImmediate(next); }
  } else {
    let p;
    try { p = fs.promises[name](...args); } catch (e) { out.push(tag + ' throws ' + show(e)); next(); return; }
    p.then(async (v) => { out.push(tag + ' resolves'); await settle(v); next(); },
      (e) => { out.push(tag + ' rejects ' + show(e)); next(); });
  }
}

// Everything else that takes a path.
async function extra() {
  const at = (z) => path.join(root, z, 'c' + (cases.length - 1));
  const line = (s) => console.log(s);
  const t = (label, f) => { try { const v = f(); line(label + ' ok' + (typeof v === 'boolean' ? ' ' + v : '')); return v; } catch (e) { line(label + ' ' + show(e)); } };
  // The error itself.
  try { fs.readFileSync(at('N') + '/f'); } catch (e) {
    line('error: ' + e.name + ' | ' + e.message + ' | ' + Object.keys(e).join(',') + ' | ' + (e instanceof Error));
  }
  // Paths are normalized lexically; symbolic links are followed.
  t('readFileSync R/sub/../f', () => fs.readFileSync(at('R') + '/dir/../f'));
  t('readFileSync R/../N/f', () => fs.readFileSync(at('R') + '/../../N/c' + (cases.length - 1) + '/f'));
  t('readFileSync R//dir/./g', () => fs.readFileSync(at('R') + '//dir/./g'));
  t('readFileSync RW/out (a link to N/f)', () => fs.readFileSync(at('RW') + '/out', 'utf8') === 'data');
  // A relative path is taken from the working directory.
  t('readFileSync relative R/f', () => fs.readFileSync(path.relative(process.cwd(), at('R') + '/f')));
  t('readFileSync relative N/f', () => fs.readFileSync(path.relative(process.cwd(), at('N') + '/f')));
  // Buffers and file: URLs name the same paths.
  t('readFileSync Buffer N/f', () => fs.readFileSync(Buffer.from(at('N') + '/f')));
  t('readFileSync URL R/f', () => fs.readFileSync(new URL('file://' + at('R') + '/f')));
  // File descriptors are not checked.
  const fd = fs.openSync(at('R') + '/f', 'r');
  t('fstatSync of an open fd', () => fs.fstatSync(fd).size === 4);
  t('readSync of an open fd', () => fs.readSync(fd, Buffer.alloc(4), 0, 4, 0) === 4);
  fs.closeSync(fd);
  // A relative symbolic link target is refused outright.
  t('symlinkSync relative target in RW', () => fs.symlinkSync('f', at('RW') + '/rel'));
  await new Promise((resolve) => fs.symlink('f', at('RW') + '/rel2', (e) => { line('symlink relative target callback ' + show(e)); resolve(); }));
  await fs.promises.symlink('f', at('RW') + '/rel3').then(() => line('promise symlink relative resolves'), (e) => line('promise symlink relative rejects ' + show(e)));
  // exists: the Sync form throws, the callback form says false.
  t('existsSync N/f', () => fs.existsSync(at('N') + '/f'));
  await new Promise((resolve) => fs.exists(at('N') + '/f', (v) => { line('exists N/f ' + v); resolve(); }));
  // Watchers and streams.
  t('watch N', () => fs.watch(at('N')).close());
  t('watch R', () => fs.watch(at('R')).close());
  t('watchFile N/f', () => fs.watchFile(at('N') + '/f', () => {}));
  t('watchFile R/f', () => fs.watchFile(at('R') + '/f', { persistent: false }, () => {}));
  fs.unwatchFile(at('R') + '/f');
  for (const [label, s] of [['createReadStream N/f', () => fs.createReadStream(at('N') + '/f')],
    ['createWriteStream R/x', () => fs.createWriteStream(at('R') + '/x')],
    ['createReadStream R/f', () => fs.createReadStream(at('R') + '/f')],
    ['createWriteStream W/x', () => fs.createWriteStream(at('W') + '/x')]]) {
    await new Promise((resolve) => {
      const st = s();
      st.on('error', (e) => { line(label + ' error ' + show(e)); resolve(); });
      st.on('ready', () => { line(label + ' ready'); st.destroy(); resolve(); });
    });
  }
  // Opened directories.
  t('opendirSync N/dir', () => fs.opendirSync(at('N') + '/dir'));
  await fs.promises.opendir(at('N') + '/dir').then(() => line('promises.opendir N resolves'), (e) => line('promises.opendir N rejects ' + show(e)));
  // A file as a Blob.
  t('openAsBlob N/f', () => fs.openAsBlob(at('N') + '/f'));
  // process.chdir needs to read the directory.
  t('chdir N', () => process.chdir(at('N')));
  // Writing a file does not grant reading it.
  t('writeFileSync W/f then readFileSync W/f', () => { fs.writeFileSync(at('W') + '/f', 'w'); return fs.readFileSync(at('W') + '/f'); });
}

if (form === 'extra') extra();
else next();
