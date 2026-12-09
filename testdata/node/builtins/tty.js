// `node:tty` without a terminal (the tests run with stdio piped): `isatty`,
// the stream classes' shape, the color-depth rules that do not depend on
// the platform, and the cursor controls' escape sequences.
'use strict';
const tty = require('tty');
console.log(Object.keys(tty).sort().join(), require('node:tty') === tty);
console.log(tty.isatty(0), tty.isatty(1), tty.isatty(2), tty.isatty(-1), tty.isatty(1.5), tty.isatty('1'), tty.isatty(99));
console.log(process.stdout.isTTY, process.stderr.isTTY, process.stdout instanceof tty.WriteStream,
  typeof process.stdout.getColorDepth);
console.log(Object.keys(tty.ReadStream.prototype).join());
console.log(Object.keys(tty.WriteStream.prototype).join());
console.log(tty.ReadStream.length, tty.WriteStream.length, tty.WriteStream.prototype.isTTY);
try { new tty.WriteStream(-1); } catch (e) { console.log(e.name, e.code, e.message); }
try { new tty.ReadStream(1.5); } catch (e) { console.log(e.name, e.code, e.message); }

const P = tty.WriteStream.prototype;
const envs = [
  { FORCE_COLOR: '' }, { FORCE_COLOR: '1' }, { FORCE_COLOR: 'true' }, { FORCE_COLOR: '0' }, { FORCE_COLOR: 'false' },
  { FORCE_COLOR: '2' }, { FORCE_COLOR: '3' }, { FORCE_COLOR: '3', NO_COLOR: '1' },
  { NO_COLOR: '' }, { NODE_DISABLE_COLORS: '1', TERM: 'xterm-256color' }, { TERM: 'dumb', COLORTERM: 'truecolor' },
];
console.log(envs.map((e) => P.getColorDepth.call(null, e)).join());
console.log(P.hasColors.call(null, { FORCE_COLOR: '0' }), P.hasColors.call(null, 2, { NO_COLOR: '1' }),
  P.hasColors.call(null, 256, { FORCE_COLOR: '2' }), P.hasColors.call(null, 257, { FORCE_COLOR: '2' }),
  P.hasColors.call(null, 2 ** 24, { FORCE_COLOR: '3' }));
for (const bad of [1, 1.5, '16']) {
  try { P.hasColors.call(null, bad, {}); } catch (e) { console.log(e.name, e.code, e.message); }
}

// The cursor controls on any writable.
let out = '';
const fake = { write(s, cb) { out += s; if (cb) cb(); return true; } };
P.cursorTo.call(fake, 3);
P.cursorTo.call(fake, 3, 4);
P.moveCursor.call(fake, -2, 5);
P.moveCursor.call(fake, 2, -1);
P.moveCursor.call(fake, 0, 0);
P.clearLine.call(fake, -1);
P.clearLine.call(fake, 1);
P.clearLine.call(fake, 0);
P.clearScreenDown.call(fake);
console.log(JSON.stringify(out));
console.log(JSON.stringify(P.getWindowSize.call({ columns: 80, rows: 24 })));
