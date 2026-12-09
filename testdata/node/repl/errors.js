// node:repl: how errors are reported (own properties, stacks trimmed of the
// REPL's frames, thrown non-errors, syntax errors with a caret), `_` /
// `_error` assignment, top-level await declarations, and inputs that need
// more lines (comments, string continuations, open brackets).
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
  '1', 'let x = 5', '_', '2', 'var z = 3', '_', 'if (true) { 8 }', '_',
  'const e = new Error("e1"); e.code = "X"; throw e',
  'function g() { throw new TypeError("deep") }', 'g()',
  'throw "s"', 'throw {a: 1}', 'throw null',
  '{ a: 1 }', '{ let q = 1; q + 1 }', '', '.nope', '.5', '_ = 10', '1', '_', '_error = 3',
  'foo bar',
  'Symbol("s")', '[function f() {}, class K {}]', 'new Map([[1, 2]])',
  'await 1; let w = await 2; w + 1', 'w', 'const { p, r: [s] } = await { p: 1, r: [2] }', 'p + s',
  'async function af() { return 5 }', 'await af()', 'var av = await af(); av',
  '/* c', 'd */ 5', '"abc\\', 'def"', 'foo(1,', '2)', '[1,', '', '2]', 'xx.', 'length', 'if (1)', '3',
  'let n = 1; n = n +', '1', 'n', 'await new Promise(r => r(7)).then(v => {', 'return v * 2 })',
  'for (let i = 0; i < 2; i++) i', '1; 2; 3', 'var vv; vv', '(function () { return this === globalThis })()',
  'await Promise.reject(new RangeError("nope"))', '_error.name',
  '.exit',
]);
