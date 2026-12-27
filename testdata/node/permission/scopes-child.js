// Run by scopes.js: `scopes-child.js <mode> <root>`.
const cp = require('child_process');
const fs = require('fs');
const path = require('path');
const [mode, root] = process.argv.slice(2);

const desc = (e) => e.code === 'ERR_ACCESS_DENIED'
  ? 'ERR_ACCESS_DENIED ' + JSON.stringify(e.permission) + ' ' + JSON.stringify(e.resource) + ' ' + JSON.stringify(e.message)
  : e.code;
const t = (label, f) => { try { f(); console.log(label + ': ok'); } catch (e) { console.log(label + ': ' + desc(e)); } };
const scopes = () => ['child', 'worker', 'wasi', 'addon', 'fs.read', 'fs.write']
  .map((s) => s + ' ' + process.permission.has(s, path.join(root, 'secret'))).join(', ');

if (mode === 'deny') {
  const { Worker } = require('worker_threads');
  const { WASI } = require('wasi');
  console.log('execArgv', process.execArgv);
  console.log('has', scopes());
  t('spawn', () => cp.spawn(process.execPath, ['-e', '1']));
  t('spawnSync', () => cp.spawnSync(process.execPath, ['-e', '1']));
  t('exec', () => cp.exec('echo hi', () => {}));
  t('execSync', () => cp.execSync('echo hi'));
  t('execFile', () => cp.execFile(process.execPath, ['-e', '1'], () => {}));
  t('execFileSync', () => cp.execFileSync(process.execPath, ['-e', '1']));
  t('fork', () => cp.fork(__filename, ['forked', root]));
  t('spawn(123), checked first', () => cp.spawn(123));
  t('new Worker', () => new Worker('1', { eval: true }));
  t('new Worker(123), checked first', () => new Worker(123));
  t('new WASI', () => new WASI({ version: 'preview1' }));
  t('new WASI bad version, checked first', () => new WASI({ version: 'bad' }));
  t('process.binding', () => process.binding('fs'));
  t('process.dlopen', () => process.dlopen({ exports: {} }, path.join(root, 'nope.node')));
  t('the entry script itself', () => fs.readFileSync(__filename));
  t('its directory', () => fs.readdirSync(__dirname));
} else if (mode === 'allow') {
  const { Worker } = require('worker_threads');
  const { WASI } = require('wasi');
  // (Not the WASI ExperimentalWarning: the model's own warnings.)
  process.on('warning', (w) => { if (w.name !== 'ExperimentalWarning') console.log('warning ' + w.name + ': ' + w.message); });
  console.log('has', scopes());
  t('new WASI', () => new WASI({ version: 'preview1' }));
  t('process.binding', () => process.binding('fs'));
  t('process.dlopen', () => process.dlopen({ exports: {} }, path.join(root, 'nope.node')));
  t('read outside the grants', () => fs.readFileSync(path.join(root, 'secret')));
  // A spawned process does not inherit the model; a forked one does.
  const r = cp.spawnSync(process.execPath, ['-e', 'console.log(typeof process.permission)'], { encoding: 'utf8' });
  console.log('spawned child: process.permission is ' + r.stdout.trim());
  setImmediate(() => {
    const c = cp.fork(__filename, ['forked', root]);
    c.on('message', (m) => console.log('forked child: ' + m));
    c.on('exit', (code) => {
      console.log('forked child exit ' + code);
      const w = new Worker(`
        const { parentPort } = require('worker_threads');
        const fs = require('fs');
        let read;
        try { fs.readFileSync(${JSON.stringify(path.join(root, 'secret'))}); read = 'ok'; } catch (e) { read = e.code + ' ' + e.permission; }
        parentPort.postMessage([typeof process.permission, process.permission.has('worker'), read, process.execArgv.length].join(' '));
      `, { eval: true });
      w.on('message', (m) => console.log('worker: ' + m));
      w.on('exit', (code) => {
        console.log('worker exit ' + code);
        // A worker's own file needs reading too. (Only the message: the
        // error a worker sends is a structured clone in Kataan, which keeps
        // no `code`.)
        const f = new Worker(path.join(root, 'w.js'));
        f.on('error', (e) => console.log('worker of a file not granted: error ' + e.message));
        f.on('exit', (c) => console.log('worker of a file not granted: exit ' + c));
      });
    });
  });
} else if (mode === 'forked') {
  let read;
  try { fs.readFileSync(path.join(root, 'secret')); read = 'ok'; } catch (e) { read = e.code + ' ' + e.permission; }
  process.send([typeof process.permission, process.permission.has('child'), read,
    JSON.stringify(process.execArgv.map((a) => a.split(__dirname).join('<dir>')))].join(' '));
  process.disconnect();
} else if (mode === 'warnings') {
  process.on('warning', (w) => console.log('warning ' + w.name + ': ' + w.message));
  console.log('has fs.read <dir>/x', process.permission.has('fs.read', path.join(__dirname, 'x')));
  console.log('has fs.read /a,/b', process.permission.has('fs.read', '/a,/b'));
  console.log('has fs.read /a', process.permission.has('fs.read', '/a'));
} else if (mode === 'flags') {
  console.log('execArgv', process.execArgv, typeof process.permission);
}
