// A REPL's own vm context (Node's default, `useGlobal: false`): bindings
// and globals stay out of the main global, the main global's own non-built-in
// properties are there, `console` writes to the REPL's output, top-level
// await and errors run there too, and `.clear` replaces the context.
// `useGlobal: true` evaluates in the main global, where `.clear` only breaks.
const repl = require('repl');
const vm = require('vm');
const { PassThrough } = require('stream');

function drive(options, lines, done) {
  const input = new PassThrough(), output = new PassThrough();
  let out = '';
  const r = repl.start(Object.assign({ input, output, prompt: '> ', terminal: false }, options));
  let i = 0;
  const next = () => {
    if (i >= lines.length) { input.end(); return; }
    const l = lines[i++];
    out += '[' + l + ']\n';
    input.write(l + '\n');
  };
  output.on('data', (d) => {
    out += d;
    if (out.endsWith('> ') || out.endsWith('... ')) setImmediate(next);
  });
  r.on('reset', (ctx) => { out += '{reset: ctx is the new context: ' + (ctx === r.context) + '}\n'; });
  r.on('exit', () => { console.log(out); console.log('-- exit'); done(r); });
  return r;
}

globalThis.fromMain = 'main global property';
let first;
drive({}, [
  'let x = 1; var y = 2; z = 3; class K {}',
  'x + y + z',
  'fromMain',
  'globalThis === this && global === globalThis',
  '[typeof process, typeof Buffer, typeof setTimeout, typeof require, typeof module, typeof fs]',
  'Object.getPrototypeOf([]) === Array.prototype',
  '[] instanceof Array',
  'console.log("console in the context", 1 + 1)',
  'await Promise.resolve(40) + x',
  'const later = await new Promise((r) => setTimeout(r, 1, "awaited"))',
  'later',
  'noSuchName',
  'throw new TypeError("thrown in the context")',
  'globalThis.leak = 5',
  '_',
  '.clear',
  '[typeof x, typeof y, typeof z, typeof K, typeof later, typeof leak]',
  'let x = "declared again"; x',
  'fromMain',
], (r) => {
  first = r;
  console.log('context is the main global:', r.context === globalThis);
  console.log('isContext:', vm.isContext(r.context));
  console.log('leaked into the main global:', ['x', 'y', 'z', 'K', 'leak', 'later'].filter((n) => n in globalThis).join(',') || 'nothing');
  console.log('in the context after .clear:', r.context.x === undefined, r.context.y, r.context.leak);
  drive({ useGlobal: true }, [
    'var shared = 7',
    'fromMain',
    '.clear',
    'shared',
  ], (r2) => {
    console.log('useGlobal context is the main global:', r2.context === globalThis);
    console.log('shared in the main global:', globalThis.shared);
    console.log('two contexts differ:', first.context !== r2.context);
  });
});
