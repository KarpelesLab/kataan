// The permission model's path rules, through process.permission.has and
// fs reads: `*`, wildcards (everything after the first `*` is ignored),
// an existing directory granting what is under it, a missing path granting
// itself alone, relative grants and references (from the working
// directory), `..` and repeated separators (resolved lexically), symbolic
// links (followed, never resolved) and the arguments `has` accepts.
//
// Left out, where Node 22.13's answers depend on how its radix tree happens
// to share prefixes between grants: `has(scope)` without a reference for
// anything but `*` or `/` (a single directory grant answers true), a
// directory or wildcard grant next to a sibling sharing its prefix
// (`/a/x/*` with `/a/xy`, where `/a/x` itself stops matching), and the root
// directory itself under a `/` grant (granted alone, refused beside
// another grant).
const fs = require('fs');
const path = require('path');
const os = require('os');
const { spawnSync } = require('child_process');

const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-perm-')));
for (const d of ['d/sub', 'd2', 'other']) fs.mkdirSync(path.join(root, d), { recursive: true });
for (const f of ['d/f.txt', 'd/f.txtx', 'd/sub/g.txt', 'd2/h.txt', 'other/o.txt']) fs.writeFileSync(path.join(root, f), 'x');
fs.symlinkSync('../other/o.txt', path.join(root, 'd/link'));
fs.symlinkSync('../other', path.join(root, 'd/dlink'));

const child = path.join(__dirname, 'paths-child.js');
const P = (s) => path.join(root, s);
const runs = [
  ['a directory', [P('d')], ['d', 'd/', 'd/f.txt', 'd/sub/g.txt', 'd/nonexistent', 'dfoo', 'd2/h.txt', '.', 'd/link', 'd/dlink/o.txt', 'other/o.txt', 'd/../d2/h.txt', 'd/sub/../f.txt', 'd//sub/./g.txt']],
  ['a directory, trailing separator', [P('d') + '/'], ['d', 'd/f.txt', 'dfoo']],
  ['a file', [P('d/f.txt')], ['d/f.txt', 'd/f.txt/', 'd/f.txtx', 'd/f.tx', 'd', 'd/f.txt/x', 'd/f.txt/..']],
  ['a missing path', [P('nx')], ['nx', 'nx/', 'nx/a', 'nxa']],
  ['a missing path with /*', [P('nx/*')], ['nx', 'nx/', 'nx/a', 'nxa']],
  ['a prefix wildcard', [P('d*')], ['d', 'd/f.txt', 'd2/h.txt', 'dx', 'other/o.txt', '.']],
  ['a wildcard mid-path', [P('d*/h.txt')], ['d/f.txt', 'd2/h.txt', 'other/o.txt']],
  ['relative grants', ['d', './d2/h.txt'], ['d/f.txt', 'd2/h.txt', 'd2', 'other/o.txt']],
  ['the working directory', ['.'], ['', '.', './', 'd/f.txt', '..']],
  ['a link to a directory', [P('d/dlink')], ['d/dlink/o.txt', 'other/o.txt', 'd/dlink']],
  ['two grants', [P('d/sub'), P('d/f.txt')], ['d/sub/g.txt', 'd/f.txt', 'd', 'd/f.txtx']],
  ['everything', ['*'], ['/', 'd', '', 'relative/x', '@noref']],
  ['the root', ['/'], [P('other/o.txt'), 'd', '@noref']],
];
for (const [label, grants, refs] of runs) {
  console.log('--- read: ' + label);
  const flags = ['--permission', '--allow-fs-read=' + child].concat(grants.map((g) => '--allow-fs-read=' + g));
  const r = spawnSync(process.execPath, flags.concat([child, root, 'fs.read'].concat(refs)), { encoding: 'utf8', cwd: root });
  process.stdout.write(r.stdout);
  if (r.status !== 0) console.log('exit ' + r.status + '\n' + r.stderr);
}
// Write grants work the same; `fs` needs both.
console.log('--- write and fs');
{
  const flags = ['--permission', '--allow-fs-read=' + child, '--allow-fs-read=' + P('d'), '--allow-fs-write=' + P('d/sub')];
  const r = spawnSync(process.execPath, flags.concat([child, root, 'mixed']), { encoding: 'utf8', cwd: root });
  process.stdout.write(r.stdout);
  if (r.status !== 0) console.log('exit ' + r.status + '\n' + r.stderr);
}
fs.rmSync(root, { recursive: true, force: true });
