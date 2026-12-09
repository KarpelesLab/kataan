// node:repl's API: custom eval (and Recoverable from it), writer,
// defineCommand, displayPrompt, strict mode, colors, .save / .load,
// 'exit' / 'reset', the exports, and the end of input closing the REPL.
const repl = require('repl');
const readline = require('readline');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { PassThrough } = require('stream');

// (The temporary directory's path, hidden in the output.)
let hide = null;

function drive(options, lines, setup) {
  return new Promise((resolve) => {
    const input = new PassThrough(), output = new PassThrough();
    let out = '';
    const r = repl.start(Object.assign({ input, output, prompt: '> ', terminal: false }, options));
    if (setup) setup(r);
    let i = 0;
    const prompt = typeof options.prompt === 'string' ? options.prompt : '> ';
    const next = () => {
      if (i >= lines.length) { if (options.endInput) input.end(); return; }
      const l = lines[i++];
      out += '[' + l + ']\n';
      input.write(l + '\n');
    };
    output.on('data', d => {
      out += d;
      if (out.endsWith(prompt) || out.endsWith('... ')) setImmediate(next);
    });
    r.on('exit', () => {
      // (The separator after the directory printed as on POSIX.)
      if (hide) out = out.split(hide + path.sep).join('<dir>/').split(hide).join('<dir>');
      console.log(out.replace(/\x1b/g, '<ESC>')); console.log('-- exit'); resolve(r); });
  });
}

(async () => {
  console.log(Object.keys(repl).sort().join(','));
  console.log(typeof repl.REPL_MODE_SLOPPY, typeof repl.REPL_MODE_STRICT, repl.REPL_MODE_SLOPPY.toString(), repl.REPL_MODE_STRICT.toString());
  console.log(repl.builtinModules.includes('fs'), repl.builtinModules.includes('test'), repl.builtinModules.includes('node:test'));
  const rec = new repl.Recoverable(new SyntaxError('x'));
  console.log(rec instanceof SyntaxError, rec.err.message);
  console.log(repl.writer({ a: [1, 2], s: 'x' }), repl.writer.options.showProxy);

  // A custom eval: upper-cases its input; a trailing '\' asks for more.
  const seen = [];
  await drive({
    eval(cmd, context, filename, cb) {
      seen.push([cmd, typeof context, /^REPL\d+$/.test(filename)]);
      if (/\\\n$/.test(cmd)) return cb(new repl.Recoverable(new SyntaxError('more')));
      if (cmd.startsWith('fail')) return cb(new Error('custom failure'));
      cb(null, cmd.trim().toUpperCase());
    },
    writer: (v) => '<<' + v + '>>',
  }, ['hello', 'two \\', 'lines', 'fail now', '.exit'], (r) => {
    console.log(r instanceof readline.Interface, r instanceof repl.REPLServer);
  });
  console.log(JSON.stringify(seen));

  // defineCommand / displayPrompt / commands.
  await drive({ prompt: 'cmd> ' }, ['.hi there', '.sum 1 2 3', '.help', '.exit'], (r) => {
    r.defineCommand('hi', {
      help: 'Say hello',
      action(name) {
        this.clearBufferedCommand();
        this.output.write('Hello, ' + name + '!\n');
        this.displayPrompt();
      }
    });
    r.defineCommand('sum', function (rest) {
      this.output.write(String(rest.split(' ').reduce((a, b) => a + Number(b), 0)) + '\n');
      this.displayPrompt();
    });
    console.log(Object.keys(r.commands).sort().join(','));
    try { r.defineCommand('bad', { help: 'x' }); } catch (e) { console.log(e.code); }
  });

  // Strict mode, colors, .clear's 'reset'.
  await drive({ replMode: repl.REPL_MODE_STRICT, useColors: true }, [
    'undeclaredStrict = 1', '(function () { return this })()', '[1, "s", null, undefined]', '.clear', '.exit'
  ], (r) => {
    r.on('reset', (ctx) => console.log('reset event', typeof ctx));
  });

  // .save / .load.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'kataan-repl-'));
  hide = dir;
  const saved = path.join(dir, 'session.js');
  const script = path.join(dir, 'load.js');
  fs.writeFileSync(script, 'const fromFile = 40;\nfromFile + 2\n');
  await drive({}, [
    'const a1 = 1', 'a1 + 1', '.save ' + saved, '.load ' + script, 'fromFile', '.load ' + path.join(dir, 'nope.js'), '.exit'
  ]);
  console.log(JSON.stringify(fs.readFileSync(saved, 'utf8')));
  fs.rmSync(dir, { recursive: true, force: true });
  hide = null;

  // The end of the input closes the REPL; builtin modules are globals.
  await drive({ endInput: true }, ['typeof fs.readFileSync', 'typeof path.join', 'util.inspect([1])']);
})();
