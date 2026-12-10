// Timer handles are Node's `Timeout` / `Immediate` objects from the very
// first call: the same before and after the script first touches `process`
// (whose Node half the CLI installs on first use). No timing values are
// printed: `_idleStart` and the async ids are masked.
function shape(t) {
  var proto = Object.getPrototypeOf(t);
  return [
    typeof t,
    t.constructor.name,
    Object.keys(t).join(),
    Object.getOwnPropertySymbols(t).map(String).join(),
    Object.getOwnPropertyNames(proto).join(),
    Object.getOwnPropertySymbols(proto).length,
  ].join(' | ');
}
function mask(s) {
  return s
    .replace(/_idleStart: \d+/g, '_idleStart: N')
    .replace(/\[Symbol\(asyncId\)\]: \d+/g, '[Symbol(asyncId)]: N');
}

// Before `process` (or `require`) is touched.
var t1 = setTimeout(function () {}, 10);
var i1 = setImmediate(function () {});
var v1 = setInterval(function () {}, 10);
var before = [shape(t1), shape(i1), shape(v1)];
console.log('before', before[0]);
console.log('before', before[1]);
console.log('interval', v1._repeat, v1._idleTimeout, t1._repeat, t1._idleTimeout);
console.log('primitive', typeof +t1, +t1 === t1[Symbol.toPrimitive](), `${t1}` === String(+t1));
console.log('refs', t1.hasRef(), t1.unref() === t1, t1.hasRef(), t1.ref() === t1, t1.hasRef());
console.log('immediate refs', i1.hasRef(), i1.unref() === i1, i1.hasRef(), i1.ref().hasRef());
console.log('lengths', setTimeout.length, setInterval.length, setImmediate.length, clearTimeout.length);
clearTimeout(t1);
clearImmediate(i1);
clearInterval(v1);
console.log('cleared', t1._destroyed, t1._idleTimeout, t1._onTimeout, t1._idlePrev, i1._destroyed, i1._onImmediate);

// After: the same shapes and the same prototypes.
var platform = process.platform;
var t2 = setTimeout(function () {}, 10);
var i2 = setImmediate(function () {});
var v2 = setInterval(function () {}, 10);
console.log('same', before[0] === shape(t2), before[1] === shape(i2), before[2] === shape(v2),
  Object.getPrototypeOf(t1) === Object.getPrototypeOf(t2),
  Object.getPrototypeOf(i1) === Object.getPrototypeOf(i2), typeof platform);
clearTimeout(t2);
clearImmediate(i2);
v2.close();
console.log('closed', v2._destroyed, v2._onTimeout);

var util = require('util');
var shown = setTimeout(function named() {}, 25, 'a', 1);
console.log(mask(util.inspect(shown)));
console.log(mask(util.inspect(setImmediate(function () {}, 'b'))));
clearTimeout(shown);
console.log(mask(util.inspect(shown)));

// Errors, as Node's.
[undefined, null, 5, 'str', {}].forEach(function (cb) {
  try { setTimeout(cb, 1); } catch (e) { console.log(e.name, e.code, e.message); }
});
try { setImmediate(); } catch (e) { console.log(e.name, e.code, e.message); }

// The rest one step after another (so no line depends on how long a step
// took).
var tp = require('timers/promises');
(async function () {
  // `clearTimeout` takes the primitive (a number or its string) once taken.
  var byNumber = setTimeout(function () { console.log('byNumber ran'); }, 5);
  clearTimeout(+byNumber);
  var byString = setTimeout(function () { console.log('byString ran'); }, 5);
  clearTimeout(String(+byString));
  var untaken = setTimeout(function () { console.log('untaken ran'); }, 5);
  clearTimeout(untaken._idleTimeout);
  clearTimeout(null);
  clearTimeout({});
  clearTimeout(undefined);
  console.log('tp', await tp.setTimeout(20, 'waited'));

  // Callbacks run with their handle as `this`, with the extra arguments.
  await new Promise(function (resolve) {
    var runs = 0;
    var self = setTimeout(function (a, b) {
      if (++runs > 1) {
        console.log('ran again', runs, this === self, self[Symbol.toPrimitive]() === +self);
        resolve();
        return;
      }
      console.log('timeout this', this === self, a, b, self._destroyed, self._timerArgs);
      setImmediate(function () {
        console.log('after fire', self._destroyed, typeof self._onTimeout, self._idleTimeout,
          self._idlePrev, self._idleNext);
        // A fired timeout runs again once refreshed.
        self.refresh();
        console.log('refreshed', self._destroyed, self._idlePrev !== null);
      });
    }, 10, 'x', 'y');
  });
  await new Promise(function (resolve) {
    var imm = setImmediate(function (x) {
      console.log('immediate this', this === imm, x);
      setImmediate(function () {
        console.log('immediate after', imm._destroyed, imm._onImmediate);
        resolve();
      });
    }, 'z');
  });

  // `timers/promises` and `util.promisify` over the same timers.
  console.log(await util.promisify(setTimeout)(5, 'promisified'));
  console.log(await util.promisify(setImmediate)('promisified immediate'));
  var ac = new AbortController();
  var aborted = tp.setTimeout(1000, null, { signal: ac.signal });
  ac.abort();
  await aborted.catch(function (e) { console.log('aborted', e.name); });
  var n = 0;
  for await (var v of tp.setInterval(2, 'tick')) {
    console.log(v, ++n);
    if (n === 2) break;
  }
  // Unref'd: these do not hold the process.
  tp.setTimeout(60000, null, { ref: false }).then(function () { console.log('never'); });
  setInterval(function () { console.log('never'); }, 60000).unref();
  console.log('done');
})();
