// Proper tail calls deep enough to overflow any stack that keeps their
// frames (`ptc.cjs.expected`: each line's value in closed form, as the
// interpreter prints it; Node, without proper tail calls, overflows): a
// self-recursive count a million deep, mutual recursion, a closure's, a
// method's (a tail call guard), with fewer and more arguments than
// parameters, and with spread arguments — each also from a hot caller
// whose own body is compiled, and one that throws at the bottom.
'use strict';
function count(n, acc) { if (n === 0) return acc; return count(n - 1, acc + 1); }
function isEven(n) { return n === 0 ? true : isOdd(n - 1); }
function isOdd(n) { return n === 0 ? false : isEven(n - 1); }
function sumTo(n, acc) { return n === 0 ? acc : sumTo(n - 1, acc + n); }
function fewer(n, acc, unused) { return n === 0 ? acc + (unused === undefined ? 1 : 0) : fewer(n - 1, acc + 1); }
function more(n) { return n === 0 ? arguments.length : more(n - 1, n, n, n); }
const obj = { depth(n) { return n === 0 ? 'm0' : this.depth(n - 1); } };
const close = (k) => function step(n) { return n === 0 ? k : step(n - 1); };
const step7 = close(7);
function spread(n, ...xs) { return n === 0 ? xs.length : spread(n - 1, ...xs); }
function bottom(n) { if (n === 0) throw new RangeError('bottom'); return bottom(n - 1); }
console.log('count', count(1000000, 0));
console.log('mutual', isEven(1000001), isOdd(777777));
console.log('sum', sumTo(200000, 0));
console.log('fewer', fewer(300000, 0));
console.log('more', more(300000));
console.log('method', obj.depth(300000));
console.log('closure', step7(300000));
console.log('spread', spread(100000, 1, 2, 3));
try { bottom(300000); } catch (e) { console.log('throw', e.name, e.message); }
// The same from a hot loop (its body compiled first).
let s = 0;
for (let i = 0; i < 200; i++) s += count(i * 50, 0) + (isEven(i * 31) ? 1 : 0);
console.log('hot', s);
