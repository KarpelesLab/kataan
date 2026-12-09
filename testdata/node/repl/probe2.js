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
  '/* c', 'd */ 5', '"abc', '"abc\\', 'def"', 'foo(1,', '2)', '[1,', '', '2]', 'x.', 'length', 'if (1)', '3',
  'let n = 1; n = n +', '1', 'n', 'await new Promise(r => r(7)).then(v => {', 'return v * 2 })',
  'for (let i = 0; i < 2; i++) i', '1; 2; 3', 'var vv; vv', '(function () { return this === globalThis })()',
  '"use strict"; this', '.exit'
]);
