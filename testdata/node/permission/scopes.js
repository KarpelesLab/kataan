// The permission model beyond paths: child processes, worker threads,
// WASI, native addons and process.binding are refused unless their flag
// grants them; the flags that do warn at start-up; `process.execArgv` lists
// the flags, so `fork` passes them on (and `spawn` does not); a worker
// shares the model. Each run is scopes-child.js under its own flags.
const fs = require('fs');
const path = require('path');
const os = require('os');
const { spawnSync } = require('child_process');

const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-perm-')));
fs.writeFileSync(path.join(root, 'secret'), 'x');
fs.writeFileSync(path.join(root, 'w.js'), 'console.log("the worker ran");\n');
const child = path.join(__dirname, 'scopes-child.js');
const clean = (s) => s.split(__dirname).join('<dir>').split(root).join('<root>');
function run(label, flags, mode, cwd) {
  console.log('--- ' + label);
  const r = spawnSync(process.execPath, flags.concat([child, mode, root]), { encoding: 'utf8', cwd: cwd || root });
  process.stdout.write(clean(r.stdout));
  if (r.status !== 0) console.log('exit ' + r.status + '\n' + r.stderr);
}
run('nothing granted', ['--permission', '--allow-fs-read=' + child], 'deny');
run('everything but the file system granted', ['--permission', '--allow-fs-read=' + __dirname,
  '--allow-worker', '--allow-wasi', '--allow-child-process', '--allow-addons'], 'allow');
run('a comma in a lone flag', ['--permission', '--allow-fs-read=*,/x', '--allow-fs-write=/a,/b'], 'warnings', __dirname);
run('commas with two flags', ['--permission', '--allow-fs-read=*', '--allow-fs-read=/a,/b'], 'warnings', __dirname);
run('the experimental spelling', ['--experimental-permission', '--allow-fs-read=' + child], 'flags');
run('no --permission', ['--allow-child-process', '--allow-worker'], 'flags');
fs.rmSync(root, { recursive: true, force: true });
