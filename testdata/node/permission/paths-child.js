// Run by paths.js under `--permission`: `paths-child.js <root> <mode> [refs…]`.
const fs = require('fs');
const path = require('path');
const [root, mode, ...refs] = process.argv.slice(2);
const has = process.permission.has;
const shown = (r) => JSON.stringify(r.split(root).join('<root>'));
const t = (f) => { try { return String(f()); } catch (e) { return 'throws ' + e.code + (e.code === 'ERR_ACCESS_DENIED' ? ' ' + e.permission : ': ' + e.message); } };
const stat = (r) => t(() => (fs.statSync(r), 'ok'));

if (mode === 'fs.read') {
  for (const r of refs) {
    if (r === '@noref') console.log('  has(fs.read) ' + has('fs.read'));
    else console.log('  has(fs.read, ' + shown(r) + ') ' + has('fs.read', r) + ', stat ' + stat(r));
  }
} else {
  const P = (s) => path.join(root, s);
  for (const [scope, r] of [['fs.write', 'd/sub/g.txt'], ['fs.write', 'd/f.txt'], ['fs', 'd/sub/g.txt'], ['fs', 'd/f.txt'],
    ['fs.read', 'd/sub'], ['fs.write', 'd/sub']]) {
    console.log('  has(' + scope + ', ' + JSON.stringify(r) + ') ' + has(scope, P(r)));
  }
  console.log('  writeFileSync d/sub/new ' + t(() => (fs.writeFileSync(P('d/sub/new'), 'x'), 'ok')));
  console.log('  writeFileSync d/new ' + t(() => (fs.writeFileSync(P('d/new'), 'x'), 'ok')));
  console.log('  mkdirSync d/sub/x/y/z ' + t(() => fs.mkdirSync(P('d/sub/x/y/z'), { recursive: true }) !== undefined));
  for (const s of ['fs', 'fs.read', 'fs.write', 'child', 'worker', 'wasi', 'addon', 'inspector', 'net', 'foo', '', 'FS.READ']) {
    console.log('  has(' + JSON.stringify(s) + ', "/") ' + has(s, '/'));
  }
  console.log('  has(fs.read, null) ' + t(() => has('fs.read', null)));
  console.log('  has(fs.read, undefined) ' + t(() => has('fs.read', undefined)));
  console.log('  has(fs.read, Buffer d/f.txt) ' + t(() => has('fs.read', Buffer.from(P('d/f.txt')))));
  console.log('  has() ' + t(() => has()));
  console.log('  has(1) ' + t(() => has(1)));
  console.log('  has(fs.read, 1) ' + t(() => has('fs.read', 1)));
  console.log('  has(fs.read, URL) ' + t(() => has('fs.read', new URL('file:///tmp'))));
  console.log('  has(fs.read, {}) ' + t(() => has('fs.read', {})));
  const d = Object.getOwnPropertyDescriptor(process, 'permission');
  console.log('  process.permission: ' + [d.writable, d.enumerable, d.configurable].join(' ') + ' | ' +
    Object.keys(process.permission).join(',') + ' | ' + has.name + ' ' + has.length + ' | frozen ' + Object.isFrozen(process.permission));
  const hd = Object.getOwnPropertyDescriptor(process.permission, 'has');
  console.log('  has: ' + [hd.writable, hd.enumerable, hd.configurable].join(' '));
}
