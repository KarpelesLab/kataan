// child_process.fork with serialization: 'advanced': messages are
// structured clones (Map, Set, Date, RegExp, BigInt, typed arrays, errors,
// undefined, shared references) instead of JSON.
const { fork } = require('child_process');
const path = require('path');

const child = fork(path.join(__dirname, 'advanced-child.js'), [], { serialization: 'advanced' });
const shared = { s: 1 };
let step = 0;
child.on('message', (m) => {
  step++;
  if (step === 1) {
    console.log('ready', m.ready, typeof m.big, m.big);
    child.send({
      map: new Map([['k', [1, 2]]]), set: new Set([1, 'two']), date: new Date(86400000), re: /a|b/g,
      big: -12345678901234567890n, bytes: new Uint16Array([1, 65535]), err: new SyntaxError('syn'),
      undef: undefined, nan: NaN, a: shared, b: shared,
    });
  } else {
    const e = m.echo;
    console.log('kinds', m.kinds);
    console.log('values', JSON.stringify([...e.map]), [...e.set].join(), e.date.toISOString(), String(e.re), e.big,
      Array.from(e.bytes).join(), e.err instanceof SyntaxError, e.err.message, 'undef' in e, e.undef, e.nan, m.sharedKept);
    try { child.send({ f() {} }); } catch (err) { console.log('uncloneable', err.name); }
    child.send('bye');
  }
});
child.on('exit', (code) => console.log('child exit', code));
try {
  fork(path.join(__dirname, 'advanced-child.js'), [], { serialization: 'yaml' });
} catch (e) {
  console.log('bad serialization', e.code);
}
