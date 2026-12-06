// child_process off the main thread (Unix shell commands): streaming spawn,
// stdin, exit / close, kill, exec / execFile and their errors.
const { spawn, exec, execFile } = require('child_process');
const { promisify } = require('util');

function run(cmd, args, opts) {
  return new Promise((resolve) => {
    const child = spawn(cmd, args, opts);
    const out = [];
    const err = [];
    const events = [];
    if (child.stdout) child.stdout.on('data', (c) => out.push(c));
    if (child.stderr) child.stderr.on('data', (c) => err.push(c));
    child.on('spawn', () => events.push('spawn'));
    child.on('error', (e) => events.push('error ' + e.code + ' ' + e.syscall));
    child.on('exit', (code, sig) => events.push('exit ' + code + ' ' + sig));
    child.on('close', (code, sig) => {
      events.push('close ' + code + ' ' + sig);
      resolve({ child, out: Buffer.concat(out).toString(), err: Buffer.concat(err).toString(), events });
    });
  });
}

async function main() {
  // The loop keeps running while a child works.
  let ticks = 0;
  const iv = setInterval(() => ticks++, 5);
  const r = await run('sh', ['-c', 'echo one; sleep 0.2; echo two; echo oops >&2; exit 3']);
  clearInterval(iv);
  console.log(JSON.stringify(r.out), JSON.stringify(r.err), r.events.join(' | '));
  console.log('timers ran meanwhile', ticks > 5, 'pid', typeof r.child.pid, 'exitCode', r.child.exitCode);

  // stdin
  const cat = spawn('cat');
  const got = [];
  cat.stdout.setEncoding('utf8');
  cat.stdout.on('data', (c) => got.push(c));
  cat.stdin.write('piped ');
  cat.stdin.end('input\n');
  await new Promise((done) => cat.on('close', (code) => { console.log('cat', code, JSON.stringify(got.join(''))); done(); }));

  // kill
  const sleeper = spawn('sleep', ['10']);
  await new Promise((done) => sleeper.on('spawn', done));
  console.log('kill', sleeper.kill(), sleeper.killed);
  await new Promise((done) => sleeper.on('close', (code, sig) => { console.log('killed', code, sig, sleeper.signalCode); done(); }));
  console.log('kill after exit', sleeper.kill());

  // a missing program
  const missing = await run('definitely-not-a-command-xyz', []);
  console.log('missing', missing.events.join(' | '), missing.child.pid);

  // stdio inherit / ignore, shell, env, cwd
  const inh = await run('sh', ['-c', 'echo inherited'], { stdio: ['ignore', 'inherit', 'inherit'] });
  console.log('inherit', inh.child.stdout, inh.events.join(' | '));
  const sh = await run('echo $KX_VAR; pwd', [], { shell: true, env: { KX_VAR: 'from-env', PATH: process.env.PATH }, cwd: '/' });
  console.log('shell', JSON.stringify(sh.out));

  // exec / execFile
  await new Promise((done) => exec('echo hi; echo err >&2', (e, so, se) => { console.log('exec', e, JSON.stringify(so), JSON.stringify(se)); done(); }));
  await new Promise((done) => exec('exit 4', (e, so, se) => {
    console.log('exec fail', e.code, e.killed, e.signal, e.cmd, JSON.stringify(e.message));
    done();
  }));
  await new Promise((done) => execFile('printf', ['%s-%s', 'a', 'b'], (e, so) => { console.log('execFile', e, so); done(); }));
  await new Promise((done) => execFile('definitely-not-a-command-xyz', (e) => { console.log('execFile missing', e.code, e.syscall, e.path); done(); }));
  await new Promise((done) => exec('sleep 5', { timeout: 50 }, (e) => { console.log('exec timeout', e.killed, e.signal, e.code); done(); }));
  await new Promise((done) => exec('head -c 100 /dev/zero', { maxBuffer: 10 }, (e, so) => { console.log('maxBuffer', e.code, so.length); done(); }));
  const pexec = promisify(exec);
  const res = await pexec('echo promised');
  console.log('promisified exec', JSON.stringify(res));
  try { await pexec('echo out; exit 2'); } catch (e) { console.log('promisified fail', e.code, JSON.stringify(e.stdout)); }
}
main();
