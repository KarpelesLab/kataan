// The permission model at the command line: the entry file needs reading
// (a refusal is an uncaught ERR_ACCESS_DENIED naming its resolved path),
// so do the modules it requires or imports (resolving one is not checked),
// and the flags are checked before anything runs.
const path = require('path');
const { spawnSync } = require('child_process');

const mods = path.join(__dirname, 'mods');
const M = (f) => path.join(mods, f);
function run(label, args, expect) {
  console.log('--- ' + label);
  const r = spawnSync(process.execPath, args, { encoding: 'utf8', cwd: mods });
  process.stdout.write(r.stdout);
  console.log('exit ' + r.status);
  for (const s of expect || []) console.log('stderr has ' + JSON.stringify(s.split(mods).join('<mods>')) + ': ' + r.stderr.includes(s));
}
run('an entry file not granted', ['--permission', '--allow-fs-read=' + M('b.js'), M('entry.js')],
  ['Access to this API has been restricted', "code: 'ERR_ACCESS_DENIED'", "permission: 'FileSystemRead'", "resource: '" + M('entry.js') + "'"]);
run('a relative entry file not granted', ['--permission', 'entry.js'], ["resource: '" + M('entry.js') + "'"]);
run('the entry granted alone', ['--permission', '--allow-fs-read=' + M('entry.js'), M('entry.js')]);
run('the entry and b.js granted', ['--permission', '--allow-fs-read=' + M('entry.js'), '--allow-fs-read=' + M('b.js'), 'entry.js']);
run('the whole directory granted', ['--permission', '--allow-fs-read=' + mods, 'entry.js']);
run('an ES module importing a file not granted', ['--permission', '--allow-fs-read=' + M('main.mjs'), M('main.mjs')],
  ['Access to this API has been restricted']);
run('an ES module and its import granted', ['--permission', '--allow-fs-read=' + M('main.mjs'), '--allow-fs-read=' + M('e.mjs'), M('main.mjs')]);
run('-e needs no grant', ['--permission', '-e', 'console.log(typeof process.permission, process.permission.has("fs.read", "x"))']);
run('a start-up warning, the program touching nothing', ['--permission', '--allow-worker', '-e', '1'],
  ['SecurityWarning: The flag --allow-worker must be used with extreme caution. It could invalidate the permission model.']);
run('--allow-fs-read without --permission', ['--allow-fs-read=' + mods, M('entry.js')],
  ['ERR_MISSING_OPTION', '--permission is required']);
run('--allow-fs-write without --permission', ['--allow-fs-write=*', '-e', '1'], ['ERR_MISSING_OPTION']);
run('--allow-fs-read= without a path', ['--permission', '--allow-fs-read=', M('entry.js')], ['--allow-fs-read= requires an argument']);
run('--no-permission after --permission', ['--permission', '--no-permission', M('entry.js')]);
