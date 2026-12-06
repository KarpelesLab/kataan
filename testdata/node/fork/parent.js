// child_process.fork: an IPC channel to a child running a module — JSON
// messages both ways, process.send / 'message' / disconnect, exit codes.
const { fork } = require('child_process');
const path = require('path');

function run(args, onChild) {
  return new Promise((resolve) => {
    const events = [];
    const child = fork(path.join(__dirname, 'child.js'), args);
    child.on('message', (m) => {
      events.push('message ' + JSON.stringify(m));
      if (onChild) onChild(child, m);
    });
    // ('disconnect' and 'exit' may come in either order: it is not printed.)
    let pending = 2;
    let code;
    const done = () => {
      if (--pending) return;
      const msgs = events.filter((e) => e.startsWith('message'));
      const rest = events.filter((e) => !e.startsWith('message')).sort();
      resolve({ child, msgs, rest, code });
    };
    child.on('disconnect', () => { events.push('disconnect'); done(); });
    child.on('exit', (c, sig) => { code = c; events.push('exit ' + c + ' ' + sig); done(); });
  });
}

async function main() {
  console.log('connected at start', typeof process.send, process.connected);

  // Echo round trips, then the parent disconnects; the child exits once its
  // channel is gone.
  let n = 0;
  const r1 = await run(['echo'], (child, m) => {
    if (m.ready) {
      console.log('child connected', child.connected);
      child.send({ n: 1, text: 'héllo', list: [1, 2, { deep: true }], nil: null });
      return;
    }
    if (++n < 3) child.send({ n: m.n + 1 }, (err) => { if (err) console.log('send err', err); });
    else child.disconnect();
  });
  r1.msgs.forEach((m) => console.log(m));
  console.log(r1.rest.join(' | '), 'connected', r1.child.connected);

  // The child sends, then exits with a code (its channel closes with it).
  const r2 = await run(['exit']);
  r2.msgs.forEach((m) => console.log(m));
  console.log(r2.rest.join(' | '));

  // Args, the child's view of the channel, and send after disconnect.
  const r3 = await run(['info', 'a b', 'c']);
  r3.msgs.forEach((m) => console.log(m));
  console.log(r3.rest.join(' | '));
  const late = r3.child.send({ late: true }, (err) => console.log('late send', err && err.code));
  console.log('late send returned', late);
}
main();
