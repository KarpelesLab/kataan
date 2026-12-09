// node:repl driven through streams, one line at a time (each sent once the
// REPL shows its prompt again): completion values through the writer,
// persistent let/const/class, multi-line input, `_` / `_error`, top-level
// await, commands and errors.
const repl = require('repl');
const { PassThrough } = require('stream');

function drive(options, lines, done) {
  const input = new PassThrough(), output = new PassThrough();
  let out = '';
  const r = repl.start(Object.assign({ input, output, prompt: '> ', terminal: false }, options));
  let i = 0;
  const prompt = typeof options.prompt === 'string' ? options.prompt : '> ';
  const next = () => {
    if (i >= lines.length) return;
    const l = lines[i++];
    out += '[' + l + ']\n';
    input.write(l + '\n');
  };
  output.on('data', d => {
    out += d;
    if (out.endsWith(prompt) || out.endsWith('... ')) setImmediate(next);
  });
  r.on('exit', () => { console.log(out); console.log('-- exit'); done && done(r); });
  return r;
}

drive({}, [
  '1 + 1',
  'let x = 5',
  'x * 2',
  'x = x + 1',
  'const o = {a: 1,',
  'b: 2}',
  'o',
  '_',
  '_ === o',
  'class A { m() { return 7 } }',
  'new A().m()',
  'function f(n) {',
  '  return n * 3',
  '}',
  'f(4)',
  'var v = 9; v',
  'throw new Error("boom")',
  '_error.message',
  'throw 42',
  '_error',
  'await Promise.resolve(42)',
  'const t = await new Promise(r => setTimeout(() => r("later"), 5))',
  't',
  '_',
  'undefined',
  'null',
  '"str"',
  '[1, "a", {b: [2]}]',
  'typeof require',
  'require("path").basename("/a/b.txt")',
  '`multi',
  'line`',
  '.break',
  '{',
  '.break',
  '1 +',
  '2',
  '.help',
  '.exit',
], () => {
  drive({ prompt: 'js$ ', ignoreUndefined: true }, [
    'undefined',
    'let y',
    '3',
    '.exit',
  ]);
});
