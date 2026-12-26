// Getters and setters of hot property sites (`getters.cjs.expected`,
// recorded with `node getters.cjs`): reads and writes through accessors,
// a getter that throws (its frame named as Node names it), and an accessor
// replaced by a data property mid-loop.
'use strict';
const dir = __dirname;
function clean(stack) {
  return stack
    .split('\n')
    .filter((l) => !/^\s+at /.test(l) || (l.includes(dir) && !l.includes('node:')))
    .map((l) => l.split(dir).join('<dir>').replace(/\\/g, '/'))
    .join('\n');
}
const N = 3000;
class G {
  constructor(x) { this._x = x; }
  get x() { return this._x; }
  set x(v) { this._x = v * 2; }
  get twice() { return this.x + this.x; }
}
const g = new G(1);
function rd() {
  let s = 0;
  for (let i = 0; i < N; i++) s += g.x + g.twice;
  return s;
}
console.log(rd());
function wr() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    g.x = i;
    s += g._x;
  }
  return s;
}
console.log(wr());

const h = { n: 0, get bad() { return this.n === N - 1 ? null.q : 1; } };
function thrower() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    h.n = i;
    try {
      s += h.bad;
    } catch (e) {
      console.log(clean(e.stack));
    }
  }
  return s;
}
console.log(thrower());

class H { get v() { return 1; } }
const hs = new H();
function replaced() {
  let s = 0;
  for (let i = 0; i < N; i++) {
    if (i === 1500) Object.defineProperty(hs, 'v', { value: 10, writable: true });
    s += hs.v;
  }
  return s;
}
console.log(replaced());
