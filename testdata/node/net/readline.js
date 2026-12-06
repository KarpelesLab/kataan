// node:readline / readline/promises over in-memory streams: line splitting
// (\n, \r\n, \r, split chunks, multi-byte characters), question / prompt,
// async iteration, close; the cursor helpers' escape sequences.
const readline = require('readline');
const rlp = require('readline/promises');
const { PassThrough, Writable } = require('stream');

function sink() {
  const out = [];
  const w = new Writable({ write(c, e, cb) { out.push(c.toString()); cb(); } });
  w.text = () => out.join('');
  return w;
}

async function lines() {
  const input = new PassThrough();
  const rl = readline.createInterface({ input, crlfDelay: Infinity });
  const got = [];
  rl.on('line', (l) => got.push(l));
  const closed = new Promise((r) => rl.on('close', r));
  input.write('alpha\nbe');
  input.write('ta\r\ngamma\r');
  input.write('\ndelta\rep');
  input.write(Buffer.from([0x73, 0x69, 0x6c, 0x6f, 0x6e, 0x20, 0xe2, 0x82]));
  input.write(Buffer.from([0xac, 0x0a]));
  input.end('last line without newline');
  await closed;
  console.log('lines', JSON.stringify(got), 'closed', rl.closed);
}

async function question() {
  const input = new PassThrough();
  const output = sink();
  const rl = readline.createInterface({ input, output, terminal: false });
  rl.setPrompt('>> ');
  console.log('prompt', JSON.stringify(rl.getPrompt()));
  const answers = [];
  rl.question('Name? ', (a) => {
    answers.push(a);
    rl.question('Age? ', (b) => {
      answers.push(b);
      rl.prompt();
      rl.on('line', (l) => { answers.push('line:' + l); rl.close(); });
    });
  });
  const closed = new Promise((r) => rl.on('close', r));
  input.write('Ada\n42\nrest\n');
  await closed;
  console.log('answers', JSON.stringify(answers), 'output', JSON.stringify(output.text()), 'prompt restored', JSON.stringify(rl.getPrompt()));
  try { rl.question('again?', () => {}); } catch (e) { console.log('after close', e.code, e.message); }
}

async function iterate() {
  const input = new PassThrough();
  const rl = readline.createInterface({ input });
  setTimeout(() => { input.write('one\ntwo\n'); input.end('three\n'); }, 5);
  const got = [];
  for await (const line of rl) got.push(line);
  console.log('for await', JSON.stringify(got));

  // Breaking out closes the interface.
  const input2 = new PassThrough();
  const rl2 = readline.createInterface({ input: input2 });
  setTimeout(() => input2.write('a\nb\nc\n'), 5);
  for await (const line of rl2) { if (line === 'b') break; }
  console.log('break closes', rl2.closed);
}

async function promises() {
  const input = new PassThrough();
  const output = sink();
  const rl = rlp.createInterface({ input, output });
  setTimeout(() => input.write('blue\n'), 5);
  const color = await rl.question('Color? ');
  const ac = new AbortController();
  const pending = rl.question('Never answered? ', { signal: ac.signal }).catch((e) => e.name + ' ' + e.code);
  ac.abort();
  console.log('promises', color, await pending, JSON.stringify(output.text()));
  rl.close();
  const w = sink();
  const r = new rlp.Readline(w);
  await r.cursorTo(3).moveCursor(-1, 2).clearLine(0).clearScreenDown().commit();
  console.log('Readline.commit', JSON.stringify(w.text()));
}

function cursors() {
  const w = sink();
  readline.cursorTo(w, 4);
  readline.cursorTo(w, 1, 2);
  readline.moveCursor(w, 3, -1);
  readline.moveCursor(w, -2, 4);
  readline.clearLine(w, -1);
  readline.clearLine(w, 1);
  readline.clearLine(w, 0);
  readline.clearScreenDown(w);
  console.log('escapes', JSON.stringify(w.text()));
}

(async () => {
  await lines();
  await question();
  await iterate();
  await promises();
  cursors();
  console.log('Interface is a class', typeof readline.Interface, readline.promises.Interface === rlp.Interface);
})();
