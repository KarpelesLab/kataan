// The permission model over node:fs: which permission each operation needs
// on which path, in what order, and how a refusal arrives (thrown by the
// Sync form, passed to the callback or thrown from it, rejecting the
// promise). This driver builds four zones in a temporary directory, RW
// (read and write granted), R, W and N (nothing), one fresh tree per case,
// then runs fs-child.js under `--permission` once per form.
//
// Left out, where Node 22.13 does not behave as an API: the promise forms
// that crash the process with an uncatchable error (stat, readdir, access,
// rename, copyFile, link, ...), the callback form of cp (the same), and
// realpath's callback and promise forms (one checks the first path
// component, the other nothing).
const fs = require('fs');
const path = require('path');
const os = require('os');
const { spawnSync } = require('child_process');

const ZONES = ['RW', 'R', 'W', 'N'];
const ONE = ['readFile', 'writeFile', 'appendFile', 'stat', 'lstat', 'readdir', 'readdirRec',
  'mkdir', 'mkdirRec', 'rmdir', 'rm', 'rmRec', 'unlink', 'realpath', 'access', 'accessW', 'exists',
  'readlink', 'chmod', 'chown', 'lchown', 'truncate', 'utimes', 'lutimes', 'mkdtemp',
  'openR', 'openRplus', 'openW', 'openA', 'openAplus', 'openWx', 'opendir'];
const TWO = ['rename', 'copyFile', 'cp', 'cpDir', 'symlink', 'link'];
const NO_CALLBACK = ['cp', 'cpDir', 'realpath'];
const PROMISED = ['readFile', 'writeFile', 'appendFile', 'mkdir', 'mkdirRec', 'rmdir', 'rm', 'rmRec',
  'readlink', 'chmod', 'truncate', 'utimes', 'lutimes', 'openR', 'openW', 'opendir', 'symlink'];

const cases = [];
for (const op of ONE) for (const z of ZONES) cases.push({ form: 'sync', op, a: z });
for (const op of TWO) for (const a of ZONES) for (const b of ZONES) cases.push({ form: 'sync', op, a, b });
for (const op of ONE.concat(TWO)) {
  if (NO_CALLBACK.includes(op)) continue;
  if (TWO.includes(op)) {
    cases.push({ form: 'callback', op, a: 'N', b: 'RW' }, { form: 'callback', op, a: 'RW', b: 'N' });
  } else {
    cases.push({ form: 'callback', op, a: 'N' }, { form: 'callback', op, a: 'RW' });
  }
}
for (const op of PROMISED) {
  if (TWO.includes(op)) cases.push({ form: 'promise', op, a: 'N', b: 'RW' }, { form: 'promise', op, a: 'RW', b: 'N' });
  else cases.push({ form: 'promise', op, a: 'N' }, { form: 'promise', op, a: 'RW' });
}
cases.push({ form: 'extra' });

const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-perm-')));
for (const z of ZONES) fs.mkdirSync(path.join(root, z));
cases.forEach((c, i) => {
  for (const z of ZONES) {
    const d = path.join(root, z, 'c' + i);
    fs.mkdirSync(d);
    fs.writeFileSync(path.join(d, 'f'), 'data');
    fs.mkdirSync(path.join(d, 'dir'));
    fs.writeFileSync(path.join(d, 'dir', 'g'), 'g');
    fs.mkdirSync(path.join(d, 'empty'));
    fs.symlinkSync('f', path.join(d, 'lnk'));
  }
});
// (The extra case's link out of RW, to N/f.)
const last = 'c' + (cases.length - 1);
fs.symlinkSync(path.join(root, 'N', last, 'f'), path.join(root, 'RW', last, 'out'));
// (chown's ids: the files' own.)
const { uid, gid } = fs.statSync(root);
fs.writeFileSync(path.join(root, 'cases.json'), JSON.stringify({ uid, gid, cases }));

const child = path.join(__dirname, 'fs-child.js');
const flags = ['--permission', '--allow-fs-read=' + child, '--allow-fs-read=' + path.join(root, 'cases.json'),
  '--allow-fs-read=' + path.join(root, 'RW'), '--allow-fs-read=' + path.join(root, 'R'),
  '--allow-fs-write=' + path.join(root, 'RW'), '--allow-fs-write=' + path.join(root, 'W')];
for (const form of ['sync', 'callback', 'promise', 'extra']) {
  console.log('--- ' + form);
  const r = spawnSync(process.execPath, flags.concat([child, root, form]), { encoding: 'utf8', cwd: root });
  process.stdout.write(r.stdout);
  if (r.status !== 0) console.log('exit ' + r.status + '\n' + r.stderr);
}
fs.rmSync(root, { recursive: true, force: true });
