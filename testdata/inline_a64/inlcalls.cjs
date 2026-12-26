'use strict';
// Calls an inlined body makes by the native call sequence: one callee
// inlined at two sites of a hot caller, each copy calling a function too
// big to inline (its stack and its throws naming the right copy), a
// function inlined into itself (recursion, a throw at the bottom and its
// stack), `Base.prototype.m.call(this, …)` and `new` of a class too big to
// inline from inlined methods, calls two levels down, a callee replaced
// mid-loop, collections while the callee runs, a callee reading
// `arguments`.
function big(x, k) {
  if (k === 1) {
    const e = new Error('at ' + x);
    return e.stack.split('\n').slice(1, 4).map((l) => l.trim().replace(/\(.*[\\/]/, '(')).join(' | ');
  }
  if (k === 2) throw new TypeError('bad ' + x);
  let s = 0;
  s += (x * 1) % 7; s += (x * 2) % 7; s += (x * 3) % 7; s += (x * 4) % 7; s += (x * 5) % 7;
  s += (x * 6) % 7; s += (x * 7) % 7; s += (x * 8) % 7; s += (x * 9) % 7; s += (x * 10) % 7;
  s += (x * 11) % 7; s += (x * 12) % 7; s += (x * 13) % 7; s += (x * 14) % 7; s += (x * 15) % 7;
  s += (x * 16) % 7; s += (x * 17) % 7; s += (x * 18) % 7; s += (x * 19) % 7; s += (x * 20) % 7;
  s += (x * 21) % 7; s += (x * 22) % 7; s += (x * 23) % 7; s += (x * 24) % 7; s += (x * 25) % 7;
  s += (x * 26) % 7; s += (x * 27) % 7; s += (x * 28) % 7; s += (x * 29) % 7; s += (x * 30) % 7;
  s += (x * 31) % 7; s += (x * 32) % 7; s += (x * 33) % 7; s += (x * 34) % 7; s += (x * 35) % 7;
  s += (x * 36) % 7; s += (x * 37) % 7; s += (x * 38) % 7; s += (x * 39) % 7; s += (x * 40) % 7;
  return s;
}
function f(x, k) { return big(x, k) + 0; }
function copies(n) {
  let s = 0;
  const out = [];
  for (let i = 0; i < n; i++) {
    const a = f(i, i === n - 1 ? 1 : 0);
    const b = f(i + 1, i === n - 2 ? 1 : 0);
    if (typeof a === 'string') out.push('A ' + a);
    if (typeof b === 'string') out.push('B ' + b);
    if (typeof a === 'number') s += a;
    if (typeof b === 'number') s += b;
  }
  return out.join('\n') + '\n' + s;
}
console.log(copies(3000));

function throwsThrough(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    try {
      s += f(i, i % 1000 === 999 ? 2 : 0);
      s += f(i + 2, i % 1500 === 1499 ? 2 : 0);
    } catch (e) {
      console.log(e.name, e.message, e.stack.split('\n').slice(1, 4).map((l) => l.trim().split(' ')[1]).join(' < '));
    }
  }
  return s;
}
console.log('throws', throwsThrough(3000));

function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
let fs = 0;
for (let i = 0; i < 30; i++) fs += fib(15 + (i % 3));
console.log('fib', fs, fib(22));

function down(n, depth) {
  if (n === 0) {
    if (depth === 1) throw new RangeError('bottom');
    return 1;
  }
  return down(n - 1, depth) + 1;
}
let ds = 0;
for (let i = 0; i < 2000; i++) ds += down(i % 20, 0);
try { down(12, 1); } catch (e) { console.log('down', e.message, e.stack.split('\n').slice(1, 5).map((l) => l.trim().split(' ')[1]).join(' < ')); }
console.log('down', ds);

class Base {
  constructor(v) { this.v = v; }
  get(d) {
    let s = this.v;
    s += d % 3; s += d % 5; s += d % 7; s += d % 11; s += d % 13; s += d % 17; s += d % 19;
    s += d % 23; s += d % 29; s += d % 31; s += d % 37; s += d % 41; s += d % 43; s += d % 47;
    s += d % 53; s += d % 59; s += d % 61; s += d % 67; s += d % 71; s += d % 73; s += d % 79;
    return s;
  }
}
class Derived extends Base {
  get(d) { return Base.prototype.get.call(this, d) * 2; }
  make(k) { return new Big(this.v, k); }
}
class Big {
  constructor(a, b) {
    this.a = a; this.b = b; this.c = a + b; this.d = a * b; this.e = a - b;
    this.f = a % 3; this.g = b % 5; this.h = (a + 1) % 7; this.i = (b + 1) % 11; this.j = a ^ b;
    this.k = a | b; this.l = a & b; this.m = a << 1; this.n = b << 2; this.o = a + 2 * b;
  }
}
function methods(n) {
  const o = new Derived(3);
  let s = 0;
  for (let i = 0; i < n; i++) {
    s += o.get(i);
    const b = o.make(i & 15);
    s += b.c + b.o;
  }
  return s;
}
console.log('methods', methods(4000));

function g1(x) { return f(x, 0) + f(x + 1, 0); }
function nested(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += g1(i);
  return s;
}
console.log('nested', nested(3000));

let target = function (x) { return big(x, 0); };
function call(x) { return target(x) + 1; }
function replaced(n) {
  let s = 0;
  for (let i = 0; i < n; i++) {
    if (i === 1500) target = function (x) { return -big(x, 0); };
    s += call(i);
  }
  return s;
}
console.log('replaced', replaced(3000));

function alloc(x) {
  const keep = [];
  for (let k = 0; k < 8; k++) keep.push({ k, v: [x, k] });
  return keep[x % 8].v[0] + keep.length;
}
function viaAlloc(x) { return alloc(x) * 2; }
function collected(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += viaAlloc(i) + viaAlloc(i + 1);
  return s;
}
console.log('collected', collected(6000));

function count() { let s = arguments.length; for (const a of arguments) s += a; return s; }
function viaArgs(x) { return count(x, x + 1, x + 2); }
function args(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += viaArgs(i);
  return s;
}
console.log('args', args(3000));
