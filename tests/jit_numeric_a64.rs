//! Differential tests of the aarch64 numeric tier (`src/jit/a64_numtier.rs`:
//! loop regions whose Numbers live in FP registers, entry checks, leaves to
//! the baseline body), and of the x86-64 tier on the same programs: each
//! prints what node prints (recorded below), under the interpreter
//! (`KATAAN_JIT=0`), the default tiering, an eager JIT, an eager JIT taking
//! forced deoptimization exits, and with frequent verified collections. The
//! programs run their loops long enough to be compiled, polled and entered
//! by on-stack replacement, and then hit what must leave a region.

use std::process::Command;

fn run(source: &str, envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "-e", source])
        .envs(envs.iter().copied())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `source` prints `want` (node's output) in every tier.
fn same_everywhere(source: &str, want: &str) {
    for envs in [
        &[("KATAAN_JIT", "0")][..],
        &[][..],
        &[("KATAAN_JIT", "eager")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_DEOPT_STRESS", "1")][..],
        &[
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
        &[
            ("KATAAN_JIT", "eager"),
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// `-0`, `NaN` (made by the hardware, then a `Map` key) and the infinities through promoted registers and out of the loop.
#[test]
fn special_values() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) {
  let z = -0, nan = 0, p = 1, q = 0, inf = 0, m = 1;
  for (let i = 0; i < n; i++) {
    z = z * 1;
    nan = (inf - inf) + nan;
    p = p * 1e300;
    inf = 1 / (i - i);
    q = q - 1 / (i - n / 2);
    m = -m * 0;
  }
  const map = new Map([[nan, 'nan-key']]);
  return [Object.is(z, -0), Object.is(nan, NaN), map.get(NaN), p, inf, q, 1 / z, Object.is(m, -0), Object.is(m, 0)];
}
out(f(0), f(1), f(10), f(2000));
function g(n) { let x = 0; for (let i = 0; i < n; i++) x += Math.sqrt(-1) * 0; return [x, Object.is(x, NaN), [x].includes(NaN), new Set([x, NaN]).size]; }
out(g(5000));
function h(n) { let lo = Infinity, hi = -Infinity, neg = 0; for (let i = 0; i < n; i++) { const v = (i * 7919) % 1000 - 500; if (v < lo) lo = v; if (v > hi) hi = v; neg = neg - (v === 0 ? 0 : 1 / v); } return [lo, hi, neg.toFixed(12), 1 / (lo * 0), 1 / (hi * 0)]; }
out(h(3000));
"#;
    let want = r#"[true,false,undefined,1,0,0,-Infinity,false,false] [true,false,undefined,1e+300,Infinity,2,-Infinity,true,false] [true,true,"nan-key",Infinity,Infinity,-Infinity,-Infinity,false,true] [true,true,"nan-key",Infinity,Infinity,-Infinity,-Infinity,false,true]
[NaN,true,true,1]
[-500,499,"0.006000000000",-Infinity,Infinity]
"#;
    same_everywhere(source, want);
}

/// Sums and products leaving int32 range: doubles, with `| 0` and `>>> 0` wrapping them.
#[test]
fn int32_overflow() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) { let a = 2147483600, b = -2147483600, c = 0; for (let i = 0; i < n; i++) { a = a + 1; b = b - 1; c = c + a * a; } return [a, b, c, a | 0, b | 0, (a * 3) | 0, a >>> 0, b >>> 0]; }
out(f(10), f(100), f(5000));
function g(n) { let x = 1; for (let i = 0; i < n; i++) { x = x * 3; } return [x, x | 0, x >>> 0, ~x, x >> 1]; }
out(g(19), g(20), g(21), g(40), g(100));
function h(n) { let s = 0; for (let i = 0; i < n; i++) s = (s + i * 65599) | 0; let t = 0; for (let i = 0; i < n; i++) t = t + i * 65599; return [s, t, t | 0]; }
out(h(100000));
"#;
    let want = r#"[2147483610,-2147483610,46116858358912790000,2147483610,-2147483610,2147483534,2147483610,2147483686] [2147483700,-2147483700,461168602916480600000,-2147483596,2147483596,-2147483492,2147483700,2147483596] [2147488600,-2147488600,2.305848275921383e+22,-2147478696,2147478696,-2147468792,2147488600,2147478696]
[1162261467,1162261467,1162261467,-1162261468,581130733] [3486784401,-808182895,3486784401,808182894,-404091448] [10460353203,1870418611,1870418611,-1870418612,935209305] [12157665459056929000,689956864,689956864,-689956865,344978432] [5.153775207320113e+47,0,0,-1,0]
[-2047443632,327991720050000,-2047443632]
"#;
    same_everywhere(source, want);
}

/// The bitwise operators and shifts on negative operands, ToInt32 of values beyond 2^31, 2^53, 2^63, the infinities and NaN, and constant operands beside values of no known type.
#[test]
fn bit_ops() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) {
  let h = 0, k = 0, m = 0, u = 0, s = 0, x = 0;
  for (let i = 0; i < n; i++) {
    h = (h ^ -i) >>> 0;
    k = ~h;
    m = (-i >> 3) + m | 0;
    u = (-i >>> 28) + (u & 0xffff);
    s = ((-i) << 30) ^ s;
    x = (x + (i << 7) - (i >>> 1) + (~i & 0x55)) | 0;
  }
  return [h, k, m, u, s, x];
}
out(f(1), f(33), f(5000));
function big(n) {
  const vals = [2 ** 40 + 5, -(2 ** 35) - 3, 1e20, -1e20, Infinity, -Infinity, NaN, 2 ** 53, -(2 ** 53) + 1, 4294967295.5, -0.9, 2 ** 63, -(2 ** 63), 2 ** 31, -(2 ** 31) - 1];
  let out = [];
  for (const v of vals) {
    let a = 0, b = 0, c = 0, d = 0;
    for (let i = 0; i < n; i++) { a = v | 0; b = v >>> 0; c = (v << 1) >> 1; d = ~v ^ (v >> 31); }
    out.push([a, b, c, d].join(','));
  }
  return out.join(' ');
}
out(big(3), big(2000));
function shifts(n) { let r = 0; for (let i = 0; i < n; i++) { r = (r + ((1 << i) | 0) + (-1 >>> i) + (-256 >> i)) | 0; } return r; }
out(shifts(70), shifts(1000));
let V = 6;
function bk(n) { let r = 0; for (let i = 0; i < n; i++) { r = (r + (7 & V) + (V | 0) + (3 << V) + (V >>> 1) + (V ^ -1) + ~V) | 0; if (i === n + 1) V = true; } return r; }
out(bk(10), bk(3000));
V = 2 ** 33 + 0.5; out(bk(3000));
V = '12'; out(bk(100));
V = -1e300; out(bk(3000));
"#;
    let want = r#"[0,-1,0,0,0,85] [0,-1,-80,480,0,69797] [4294962296,4999,-1564375,9449,0,1593645320]
"5,5,5,-6 -3,4294967293,-3,-3 1661992960,1661992960,-485490688,-1661992961 -1661992960,2632974336,485490688,-1661992960 0,0,0,-1 0,0,0,-1 0,0,0,-1 0,0,0,-1 1,1,1,-2 -1,4294967295,-1,-1 0,0,0,-1 0,0,0,-1 0,0,0,-1 -2147483648,2147483648,0,-2147483648 2147483647,2147483647,-1,-2147483648" "5,5,5,-6 -3,4294967293,-3,-3 1661992960,1661992960,-485490688,-1661992961 -1661992960,2632974336,485490688,-1661992960 0,0,0,-1 0,0,0,-1 0,0,0,-1 0,0,0,-1 1,1,1,-2 -1,4294967295,-1,-1 0,0,0,-1 0,0,0,-1 0,0,0,-1 -2147483648,2147483648,0,-2147483648 2147483647,2147483647,-1,-2147483648"
-134219313 -33572334
1930 579000
3000
1228400
3000
"#;
    same_everywhere(source, want);
}

/// Division by zero and `%` with negative and fractional operands, a zero divisor and a `-0` result.
#[test]
fn div_mod() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) {
  let a = 0, b = 0, c = 0, d = 0, e = 0, g = 0, z = 0;
  for (let i = 0; i < n; i++) {
    a = (i - 7) % 3 + a;
    b = (7 - i) % -3 + b;
    c = (i * 2.5) % 2 + c;
    d = i / 0 + (-i) / 0;
    e = (i % 5 === 0 ? -6 : 6) % 3;
    g = (-i) % (i + 1);
    z = i % 0;
  }
  return [a, b, c, d, e, Object.is(e, -0), g, Object.is(g, -0), z];
}
out(f(0), f(1), f(7), f(5000));
function g(n) { let r = 0, s = 0; for (let i = 1; i < n; i++) { r = (r * 31 + i) % 1000003; s += (-r) % 97 + (2 ** 52 + i) % 10; } return [r, s]; }
out(g(20000));
function h(n) { let q = 0, w = 0; for (let i = -n; i < n; i++) { q += i / 4; w += (-0) % (i || 1); } return [q, w, Object.is(w, -0)]; }
out(h(3000));
"#;
    let want = r#"[0,0,0,0,0,false,0,false,0] [-1,1,0,NaN,-0,true,-0,true,NaN] [-7,7,4.5,NaN,0,false,-6,false,NaN] [4985,-4985,3750,NaN,0,false,-4999,false,NaN]
[667472,-870079]
[-750,0,false]
"#;
    same_everywhere(source, want);
}

/// Speculation failures: a loop value becoming a string or an object mid-loop, a counter turned into a string, a bound that is no Number, a carried value that starts `undefined`, and global bindings doing the same.
#[test]
fn spec_fail() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function strMid(n) { let s = 0; for (let i = 0; i < n; i++) { s += (i === 500 ? 'x' : i); } return s.length > 20 ? s.slice(0, 12) + '/' + s.length : s; }
out(strMid(100), strMid(2000));
function counterStr(n) { let c = 0; for (let i = 0; i < n; i++) { if (i === 10) i = '20'; c = c + i; } return [c, typeof c]; }
out(counterStr(15), counterStr(50));
function objMid(n) { let x = 0, k = 0; for (let i = 0; i < n; i++) { x = (i === 300) ? { valueOf() { k++; return 7; } } : x + 1; } return [x, k]; }
out(objMid(200), objMid(2000));
function paramKinds(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s; }
out(paramKinds(100), paramKinds('100'), paramKinds({ valueOf() { return 10; } }), paramKinds(null), paramKinds(undefined), paramKinds(1e4));
function laterNum(n) { let t, s = 0; for (let i = 0; i < n; i++) { if (i & 1) t = i * 2; s += t | 0; } return [s, t]; }
out(laterNum(5000));
function toggle(n) { let v = 1, w = 0; for (let i = 0; i < n; i++) { w = w + v; v = (i % 1000 === 999) ? 'abc' : (typeof v === 'string' ? 2 : v * 1); } return [w.length, String(w).slice(0, 10)]; }
out(toggle(3000));
let G = 0;
for (let i = 0; i < 3000; i++) { G = G + 1; if (i === 1500) G = 'str'; }
out(G.length, G.slice(0, 8));
let H = 0;
function setH() { for (let i = 0; i < 3000; i++) { H = H * 2 + 1; if (H > 1e6) H = 0; } return H; }
out(setH(), H);
"#;
    let want = r#"4950 "124750x50150/5504"
["4520","string"] ["45202122232425262728293031323334353637383940414243444546474849","string"]
[200,0] [1706,1]
4950 4950 45 0 0 49995000
[24990002,9998]
[2008,"1000abc222"]
1502 "str11111"
0 0
"#;
    same_everywhere(source, want);
}

/// Exceptions thrown from inside loops (a value, an `Error`, a BigInt mixed in), caught inside and outside the loop, and returns from inside it.
#[test]
fn throws() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) { let s = 0; try { for (let i = 0; i < n; i++) { s += i * 3; if (i === 777) throw s; } } catch (e) { return ['caught', e, s]; } return ['done', s]; }
out(f(100), f(5000));
function g(n) { let s = 0; for (let i = 0; i < n; i++) { try { s = (s + i) | 0; if (i % 1000 === 999) throw new Error('e' + i); } catch (e) { s += e.message.length; } } return s; }
out(g(5000));
const B = 10n;
function big(n) { let s = 0; try { for (let i = 0; i < n; i++) { s = s + (i === 2500 ? B : 1); } } catch (e) { return [e.constructor.name, s]; } return s; }
out(big(1000), big(5000));
function nested(n) { let total = 0; for (let k = 0; k < 4; k++) { try { let s = 0; for (let i = 0; i < n; i++) { s += i ^ k; if (s > 100000 * (k + 1)) throw s; } total += s; } catch (e) { total -= e; } } return total; }
out(nested(3000));
function ret(n) { for (let i = 0, s = 0; i < n; i++) { s += i * i; if (s > 123456) return [i, s]; } return 'none'; }
out(ret(10), ret(10000));
"#;
    let want = r#"["done",14850] ["caught",906759,906759]
12497524
1000 ["TypeError",2500]
-1000925
"none" [72,127020]
"#;
    same_everywhere(source, want);
}

/// Loops with calls (functions, callbacks, `Math` functions, one replaced mid-loop, a receiver swapped mid-loop).
#[test]
fn calls() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function sq(x) { return x * x; }
function f(n) { let s = 0; for (let i = 0; i < n; i++) s += sq(i) % 7; return s; }
out(f(5000));
function inner(n) { let s = 0; for (let i = 0; i < n; i++) s += i & 3; return s; }
function outer(n) { let t = 0; for (let j = 0; j < n; j++) t += inner(j) - j; return t; }
out(outer(300));
function mathy(n) { let s = 0; for (let i = 0; i < n; i++) { s += Math.sqrt(i) + Math.floor(i / 3) + Math.abs(-i) + Math.max(i, 50); } return s; }
out(mathy(4000));
function replaced(n) { let s = 0; const orig = Math.sqrt; for (let i = 0; i < n; i++) { s += Math.sqrt(i * 4); if (i === n >> 1) Math.sqrt = function (x) { return -x; }; } Math.sqrt = orig; return s; }
out(replaced(100), replaced(5000));
function cb(n, fn) { let s = 0; for (let i = 0; i < n; i++) s = fn(s, i); return s; }
out(cb(5000, (a, b) => (a + b * 3) | 0), cb(5000, (a, b) => a - b / 2));
"#;
    let want = r#"9997
22050
18830564.9785383
-14221.92839879296 -37318283.747439116
37492500 -6248750
"#;
    same_everywhere(source, want);
}

/// Deep loop nests, with `break` and `continue` inside.
#[test]
fn nests() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) {
  let s = 0;
  for (let a = 0; a < n; a++) for (let b = 0; b < n; b++) for (let c = 0; c < n; c++) for (let d = 0; d < n; d++) { s = (s + a * 1000 + b * 100 + c * 10 + d) % 1000007; }
  return s;
}
out(f(3), f(12));
function g(n) {
  let acc = 0.5;
  for (let i = 0; i < n; i++) { let row = 0; for (let j = 0; j < i; j++) { row += (i - j) / (j + 1); if (row > 1e3) break; } for (let k = n; k > i; k--) { acc = acc * 0.999 + row / k; if (k === i + 3) continue; acc -= 1e-9; } }
  return acc.toFixed(9);
}
out(g(10), g(300));
function tri(n) { let c = 0; for (let i = 0; i < n; i++) for (let j = i; j < n; j++) for (let k = j; k < n; k++) if ((i + j + k) % 3 === 0) c++; return c; }
out(tri(60));
"#;
    let want = r#"89991 706446
"36.618512620" "3591.032211836"
12620
"#;
    same_everywhere(source, want);
}

/// Loops in generators, async functions and async generators.
#[test]
fn suspend() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function* gen(n) { let s = 0; for (let i = 0; i < n; i++) { s = (s + i * i) % 1000003; } yield s; let t = 1; for (let i = 0; i < n; i++) { t = (t * 3 + i) | 0; if (i % 1000 === 0) yield t; } return s + t; }
out([...gen(10)], [...gen(5000)]);
async function af(n) { let s = 0; for (let i = 0; i < n; i++) s += i / 2; await null; for (let i = 0; i < n; i++) s -= i & 7; await 1; return s; }
af(5000).then((v) => out('async', v));
async function* ag(n) { let x = 1.5; for (let i = 0; i < n; i++) x = x * 0.9999 + 0.01; yield x.toFixed(6); for (let i = 0; i < n; i++) x -= 1e-5; yield x.toFixed(6); }
(async () => { const vs = []; for await (const v of ag(4000)) vs.push(v); out('asyncgen', vs); })();
"#;
    let want = r#"[285,3] [42538,3,1509118919,-1240873333,481048655,-352351981]
"async" 6231250
"asyncgen" ["33.974796","33.934796"]
"#;
    same_everywhere(source, want);
}

/// Loops over the global bindings of `vm` contexts.
#[test]
fn vm_ctx() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
const vm = require('vm');
out(vm.runInNewContext('let s = 0; for (let i = 0; i < 5000; i++) s = (s + i * 7) | 0; s', {}));
const ctx = vm.createContext({ n: 3000, out: 0 });
vm.runInContext('let a = 0, b = 1.5; for (let i = 0; i < n; i++) { a = (a + i * 3) | 0; b = b * 0.999 + 0.5; } out = a + b;', ctx);
out(ctx.out.toFixed(6));
vm.runInContext('var v = 0; for (let i = 0; i < n; i++) v = v + i % 5;', ctx);
out(ctx.v);
out(vm.runInNewContext('function f(k) { let t = 0; for (let i = 0; i < k; i++) t += i * 0.5; return t; } f(4000) + f(10)', {}));
const c2 = vm.createContext({ x: 5 });
out(vm.runInContext('let y = 0; for (let i = 0; i < 2000; i++) { y = y + x; if (i === 1000) x = "s"; } [typeof y, String(y).length]', c2));
"#;
    let want = r#"87482500
"13495975.218372"
6000
3999022.5
["string",1003]
"#;
    same_everywhere(source, want);
}

/// Top-level loops over global `let` and `var` bindings (`-0`, `NaN` and `undefined` among them).
#[test]
fn globals_top() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
let a = 0, b = 1.5;
for (let i = 0; i < 100000; i++) { a = (a + i * 3) | 0; b = b * 0.999999 + 0.5; }
out(a, b.toFixed(6), Math.round(b));
var v = 0;
for (let i = 0; i < 20000; i++) v = v + (i & 3);
out(v);
let z = -0, nz = NaN;
for (let i = 0; i < 3000; i++) { z = z * 2; nz = nz + 1; }
out(Object.is(z, -0), Object.is(nz, NaN), new Map([[nz, 1]]).get(NaN));
const K = 7;
let acc = 0;
for (let i = 0; i < 5000; i++) acc = (acc + K * i) % 65536;
out(acc);
let u;
for (let i = 0; i < 3000; i++) { if (i === 5) u = 0; if (u !== undefined) u = u + i; }
out(u);
"#;
    let want = r#"2114948112 "47582.670859" 47583
30000
true true 1
57476
4498490
"#;
    same_everywhere(source, want);
}

/// Numbers and comparisons as conditions, `!`, `~`, unary `-`, `continue` and `break`, strict equality, bounds that are NaN or no Number, float accumulation, more temporaries than FP registers, and exits with temporaries live.
#[test]
fn misc() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function f(n) { let s = 0, c = 0, nb = 0, ng = 0, last; for (let i = 0; i < n; i++) { if (i % 3) s++; if (!(i & 4)) c += 2; nb += !i; ng = -ng + ~i; last = i < n - 1; } return [s, c, nb, ng, last]; }
out(f(1), f(10), f(5000));
function g(n) { let s = 0; for (let i = 0; i < n; i++) { if (i === 10) continue; s += i; if (s > 1e6) break; } return s; }
out(g(100), g(100000));
function h(n) { let x = 0, y = 0; for (let i = n; i > 0; i--) { x += i-- * 2; y = y + (i === 7 ? 100 : 1); } return [x, y]; }
out(h(1000));
function eq(n) { let c = 0; for (let i = 0; i < n; i++) { if (i === 30) c += 100; if (i * 0.5 === 7) c += 1000; if ((i & 1) === 0) c++; } return c; }
out(eq(5000));
function cmp(n, lim) { let c = 0; for (let i = 0; i < n; i++) { if (i <= lim) c++; if (i >= lim) c += 2; if (i > lim * 2) c += 4; } return c; }
out(cmp(1000, 300), cmp(1000, NaN), cmp(1000, '300'), cmp(50, undefined));
function floats(n) { let a = 0.1, b = 0.2, c = 0; for (let i = 0; i < n; i++) { c += a + b; a = a * 1.0000001; b = b / 1.0000001; } return [c, a, b]; }
out(floats(100000));
function temps(n) { let s = 0, w = 0; for (let i = 0; i < n; i++) { const a = i * 2, b = a + 1, c = b * b, d = c - a, e = d / 3, f = e + b, g = f * 0.5, h = g - c, k = h + d, m = k * k % 1000, o = m + a, p = o - b, q = p * 3, r = q % 7, t = r + c, u = t - d, v = u * 0.25, x = v + e; s += x - f + g; if (s > 1e12) { w = x + q; break; } } return [s, w]; }
out(temps(10), temps(5000));
function mixedExit(n) { let acc = 0; for (let i = 0; i < n; i++) { const t = i * 3.5; const u = t - 1; if (u > n) { return [t, u, acc]; } acc += u; } return acc; }
out(mixedExit(10), mixedExit(4000));
"#;
    let want = r#"[0,2,1,-1,false] [6,12,1,-5,false] [3333,5000,1,-2500,false]
4940 1000395
[501000,599]
3600
3297 0 3297 0
[29950.500080761543,0.10100501665850371,0.19800996684768032]
[187.49999999999727,0] [27767364531.398735,0]
[14,13,17] [4004,4003,2287142]
"#;
    same_everywhere(source, want);
}

/// A `Math.f(…)` call whose receiver register switches between `Math` and another object mid-loop.
#[test]
fn math_receiver() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function shadow(n) { let s = 0; const M = { sqrt(x) { return x + 1; } }; let m = Math; for (let i = 0; i < n; i++) { if (i === 3000) m = M; s += m.sqrt(i); } return s; }
out(shadow(6000));
function shadow2(n, k) { let s = 0; const M = { sqrt(x) { return -1; } }; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.sqrt(4); } return s; }
out(shadow2(6000, 3000), shadow2(100, 50));
function back(n, k) { let s = 0; const M = { abs(x) { return 7; } }; let m = M; for (let i = 0; i < n; i++) { if (i === k) m = Math; s += m.abs(-i); } return s; }
out(back(5000, 2500));
"#;
    let want = r#"13611016.918247659
3000 50
9391250
"#;
    same_everywhere(source, want);
}

/// Integers kept in general registers: hash mixing with `Math.imul` and `Math.clz32`, counters crossing the int32 bounds, carried values that start as no int32 (`0.5`, `-0`, 2^40, NaN), products past 2^53, element indices, `>>>` results, comparisons with doubles, exits and `-0` products.
#[test]
fn ints() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function hash(n) { let h = 0x811c9dc5 | 0, a = 1, b = 0; for (let i = 0; i < n; i++) { h = (h ^ (i & 0xff)) | 0; h = Math.imul(h, 16777619); h ^= h >>> 13; h = (h << 5) - h | 0; a = (a + (h & 0xffff)) | 0; b = (b + Math.clz32(h)) | 0; } return [h >>> 0, a, b, h]; }
out(hash(10), hash(5000));
function nearMax(n) { let s = 0, last = 0; for (let i = 2147483640; i < 2147483640 + n; i++) { s = (s + (i | 0)) | 0; last = i; } return [s, last, last + 1]; }
out(nearMax(5), nearMax(20));
function nearMin(n) { let c = 0; for (let i = -2147483640; i > -2147483640 - n; i--) c = (c ^ i) | 0; return c; }
out(nearMin(20));
function startsOdd(x0, n) { let x = x0, s = 0; for (let i = 0; i < n; i++) { x = (x + 3) | 0; s = (s + x) | 0; } return [x, s]; }
out(startsOdd(0.5, 1000), startsOdd(-0, 1000), startsOdd(2 ** 40, 1000), startsOdd(NaN, 10), startsOdd(7, 3000));
function wide(n) { let r = 0, q = 0; for (let i = 0; i < n; i++) { r = (r + i * 2654435761) | 0; q = (i * 123456789 * 987654321) | 0; } return [r, q]; }
out(wide(1000), wide(5000));
function idx(n) { const a = [3, 1, 4, 1, 5, 9, 2, 6]; let s = 0, k = 0; for (let i = 0; i < n; i++) { k = (k + 3) & 7; s = (s + a[k] * (k | 1)) | 0; } return [s, k]; }
out(idx(5000));
function mixed(n) { let s = 0, f = 0.5; for (let i = 0; i < n; i++) { if (i < 2.5) f += 1; if (i === 3) f *= 2; s = (s + (i & 1 ? -i : i)) | 0; if (!(i & 7)) f -= 0.125; } return [s, f]; }
out(mixed(10), mixed(4000));
function exitsInt(n) { let h = 7; for (let i = 0; i < n; i++) { h = (h * 31 + i) | 0; if (h === 0 || (h & 1023) === 77) return [i, h]; } return h; }
out(exitsInt(100000));
function ushr(n) { let u = 0, v = 0; for (let i = 0; i < n; i++) { u = (u + (-i >>> 0)) % 1000000007; v = (v ^ (i >>> 1)) | 0; } return [u, v]; }
out(ushr(4000));
function lens(n) { const a = new Array(100).fill(1); let s = 0; for (let i = 0; i < n; i++) { s = (s + a.length + (i < a.length ? a[i] : 0)) | 0; } return s; }
out(lens(3000));
function negZero(n) { let z = 0, w = 0; for (let i = 0; i < n; i++) { z = (i - i) * -1; w = ((i & 1) * -5) | 0; } return [Object.is(z, -0), w, Object.is(w, 0)]; }
out(negZero(10), negZero(1001));
"#;
    let want = r#"[3024681203,413573,2,-1270286093] [185699116,160933408,4954,185699116]
[2147483618,2147483644,2147483645] [30,2147483659,2147483660]
-4
[3000,1501500] [3000,1501500] [3000,1501500] [27,135] [9007,13525500]
[-101394068,1633615872] [-1075130980,-690487296]
[90625,0]
[-5,6.625] [-2000,-55.625]
[1000,1689863245]
[566098479,0]
300100
[true,-5,false] [true,0,true]
"#;
    same_everywhere(source, want);
}

/// Loops promoting many more values than 64 (temporaries sharing registers by their intervals), leaving mid-loop with all of them in registers.
#[test]
fn many_values() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
let G = 0.5;
function f(o, n, flip) { let s = 1, h = 7, t = 0, u = 0; for (let i = 0; i < n; i++) { t = (s * 0 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 1 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 2 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 3 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 4 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 5 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 6 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 7 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 8 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 9 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 10 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 11 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 12 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 13 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 14 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 15 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 16 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 17 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 18 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 19 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 20 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 21 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 22 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000; t = (s * 23 + i) % 1000003; u = (h ^ (t << 3)) | 0; h = (h + u) | 0; s = (s + Math.sqrt(Math.abs(t)) * o.x - G) % 1000000;  if (i === flip) o.x = 'z'; if (s > 1e300) break; } return [typeof s === 'number' ? s.toFixed(6) : s, h, typeof t === 'number' ? t.toFixed(3) : t, u]; }
out(f({ x: 1 }, 10, -1), f({ x: 1.5 }, 3000, -1));
out(f({ x: 2 }, 3000, 1500));
G = 'g'; out(f({ x: 1 }, 50, -1)); G = 0.25;
const o2 = { x: 1 }; out(f(o2, 2000, -1), o2.x);
function g(n) { let a = 0; for (let i = 0; i < n; i++) { const t0 = (a + i * 0) | 0; const v0 = t0 ^ (i >>> 0); a = (a + v0) % 999983; const t1 = (a + i * 1) | 0; const v1 = t1 ^ (i >>> 1); a = (a + v1) % 999983; const t2 = (a + i * 2) | 0; const v2 = t2 ^ (i >>> 2); a = (a + v2) % 999983; const t3 = (a + i * 3) | 0; const v3 = t3 ^ (i >>> 3); a = (a + v3) % 999983; const t4 = (a + i * 4) | 0; const v4 = t4 ^ (i >>> 4); a = (a + v4) % 999983; const t5 = (a + i * 5) | 0; const v5 = t5 ^ (i >>> 5); a = (a + v5) % 999983; const t6 = (a + i * 6) | 0; const v6 = t6 ^ (i >>> 6); a = (a + v6) % 999983; const t7 = (a + i * 7) | 0; const v7 = t7 ^ (i >>> 0); a = (a + v7) % 999983; const t8 = (a + i * 8) | 0; const v8 = t8 ^ (i >>> 1); a = (a + v8) % 999983; const t9 = (a + i * 9) | 0; const v9 = t9 ^ (i >>> 2); a = (a + v9) % 999983; const t10 = (a + i * 10) | 0; const v10 = t10 ^ (i >>> 3); a = (a + v10) % 999983; const t11 = (a + i * 11) | 0; const v11 = t11 ^ (i >>> 4); a = (a + v11) % 999983; const t12 = (a + i * 12) | 0; const v12 = t12 ^ (i >>> 5); a = (a + v12) % 999983; const t13 = (a + i * 13) | 0; const v13 = t13 ^ (i >>> 6); a = (a + v13) % 999983; const t14 = (a + i * 14) | 0; const v14 = t14 ^ (i >>> 0); a = (a + v14) % 999983; const t15 = (a + i * 15) | 0; const v15 = t15 ^ (i >>> 1); a = (a + v15) % 999983; const t16 = (a + i * 16) | 0; const v16 = t16 ^ (i >>> 2); a = (a + v16) % 999983; const t17 = (a + i * 17) | 0; const v17 = t17 ^ (i >>> 3); a = (a + v17) % 999983; const t18 = (a + i * 18) | 0; const v18 = t18 ^ (i >>> 4); a = (a + v18) % 999983; const t19 = (a + i * 19) | 0; const v19 = t19 ^ (i >>> 5); a = (a + v19) % 999983; const t20 = (a + i * 20) | 0; const v20 = t20 ^ (i >>> 6); a = (a + v20) % 999983; const t21 = (a + i * 21) | 0; const v21 = t21 ^ (i >>> 0); a = (a + v21) % 999983; const t22 = (a + i * 22) | 0; const v22 = t22 ^ (i >>> 1); a = (a + v22) % 999983; const t23 = (a + i * 23) | 0; const v23 = t23 ^ (i >>> 2); a = (a + v23) % 999983; const t24 = (a + i * 24) | 0; const v24 = t24 ^ (i >>> 3); a = (a + v24) % 999983; const t25 = (a + i * 25) | 0; const v25 = t25 ^ (i >>> 4); a = (a + v25) % 999983; const t26 = (a + i * 26) | 0; const v26 = t26 ^ (i >>> 5); a = (a + v26) % 999983; const t27 = (a + i * 27) | 0; const v27 = t27 ^ (i >>> 6); a = (a + v27) % 999983; const t28 = (a + i * 28) | 0; const v28 = t28 ^ (i >>> 0); a = (a + v28) % 999983; const t29 = (a + i * 29) | 0; const v29 = t29 ^ (i >>> 1); a = (a + v29) % 999983;  if (i === 77) a = -a; } return a; }
out(g(10), g(4000));
"#;
    let want = r#"["105545.329776",-147088256,"412780.054",2072444080] ["558727.073569",-912681648,"822410.233",1689974912]
["NaN",0,"NaN",0]
["NaN",0,"NaN",0]
["917583.031006",-1431181888,"99110.639",1432026984] 1
143334 455468
"#;
    same_everywhere(source, want);
}

/// Property reads and writes, array elements and `.length` in numeric loops: shapes changing mid-loop, a property turning into a string or a getter, holes, out-of-bounds reads, frozen objects, and arrays replaced mid-loop.
#[test]
fn props() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
const bodies = [];
for (let i = 0; i < 5; i++) bodies.push({ x: i, y: i * 0.5, z: -i, vx: 0, vy: 0, vz: 0, m: 1 + i * 0.1 });
function step(dt) {
  for (let i = 0; i < bodies.length; i++) { const a = bodies[i];
    for (let j = i + 1; j < bodies.length; j++) { const b = bodies[j];
      const dx = a.x - b.x, dy = a.y - b.y, dz = a.z - b.z;
      const d2 = dx * dx + dy * dy + dz * dz + 0.01; const mag = dt / (d2 * Math.sqrt(d2));
      a.vx -= dx * b.m * mag; a.vy -= dy * b.m * mag; a.vz -= dz * b.m * mag;
      b.vx += dx * a.m * mag; b.vy += dy * a.m * mag; b.vz += dz * a.m * mag; } }
  for (const b of bodies) { b.x += dt * b.vx; b.y += dt * b.vy; b.z += dt * b.vz; }
}
for (let i = 0; i < 2000; i++) step(0.01);
out(bodies.map((b) => [b.x, b.y, b.z, b.vx, b.vy, b.vz].map((v) => v.toFixed(9)).join(',')).join(' '));
function grow(n) { const o = { a: 1, b: 2 }; let s = 0; for (let i = 0; i < n; i++) { s += o.a * o.b; if (i === n >> 1) o.c = 3; o.a = o.a + 1; } return [s, o.a, o.c, Object.keys(o).join('')]; }
out(grow(10), grow(3000));
function toStr(n) { const o = { x: 1, y: 2 }; let s = 0; for (let i = 0; i < n; i++) { s += o.x + o.y; if (i === 700) o.y = 'z'; } return [typeof s, String(s).slice(0, 16), String(s).length]; }
out(toStr(500), toStr(2000));
function getter(n) { let k = 0; const o = { x: 1 }; const g = { get x() { k++; return 2; } }; let s = 0; for (let i = 0; i < n; i++) { const p = i < n / 2 ? o : g; s += p.x * 3; } return [s, k]; }
out(getter(4000));
function holes(n) { const a = [1, , 3, 4.5, , 6]; let s = 0, u = 0; for (let i = 0; i < n; i++) { const v = a[i % 8]; if (v === undefined) u++; else s += v; } return [s, u]; }
out(holes(5000));
function oob(n) { const a = [2, 4, 6]; let s = 0; for (let i = 0; i < n; i++) { s += a[i & 3] | 0; s += a.length; } return s; }
out(oob(4000));
function frozen(n) { const o = Object.freeze({ v: 1 }); const p = { v: 1 }; let s = 0; for (let i = 0; i < n; i++) { const q = i & 1 ? o : p; q.v = q.v + 1; s += q.v; } return [s, o.v, p.v]; }
out(frozen(3000));
function replaced(n) { let arr = [1, 2, 3, 4]; const other = [10, 20, 30, 40]; let s = 0; for (let i = 0; i < n; i++) { if (i === 1000) arr = other; s += arr[i & 3] * arr.length; } return s; }
out(replaced(3000));
function typed(n) { const f = new Float64Array([0.5, 1.5, 2.5, 3.5]); const p = [0.5, 1.5, 2.5, 3.5]; let s = 0; for (let i = 0; i < n; i++) { const a = i < n / 2 ? p : f; s += a[i & 3] + a.length; } return s; }
out(typed(4000));
function lengthSet(n) { const a = [1, 2, 3, 4, 5, 6, 7, 8]; let s = 0; for (let i = 0; i < n; i++) { s += a.length * 2 + (a[3] | 0); if (i === 2000) a.length = 2; } return s; }
out(lengthSet(5000));
function inherited(n) { const proto = { k: 5 }; const o = Object.create(proto); o.own = 2; let s = 0; for (let i = 0; i < n; i++) { s += o.k * o.own; if (i === 1500) proto.k = 9; } return s; }
out(inherited(3000));
function nanProps(n) { const o = { v: 0, w: -0 }; for (let i = 0; i < n; i++) { o.v = (o.v - o.v) + (Infinity - Infinity); o.w = o.w * 1; } return [Object.is(o.v, NaN), new Map([[o.v, 'k']]).get(NaN), Object.is(o.w, -0)]; }
out(nanProps(3000));
function nullMid(n) { const obj = { x: 3 }; let s = 0; try { for (let i = 0; i < n; i++) { const o = i === 1234 ? null : obj; s += o.x; } } catch (e) { return [e.constructor.name, s]; } return s; }
out(nullMid(1000), nullMid(3000));
function sqrtArg(n) { let s = 0; const vals = [4, 9, '16', 25]; for (let i = 0; i < n; i++) s += Math.sqrt(vals[i & 3]); return s; }
out(sqrtArg(4000));
function sqrtSwap(n) { let s = 0; const orig = Math.sqrt; for (let i = 0; i < n; i++) { s += Math.sqrt(i); if (i === 1500) Math.sqrt = Math.cbrt; } Math.sqrt = orig; return s.toFixed(6); }
out(sqrtSwap(3000));
function mathMix(n) { let s = 0; for (let i = 0; i < n; i++) { const x = i - n / 2 + 0.5; s += Math.floor(x / 3) + Math.ceil(x / 7) + Math.round(x / 2) + Math.trunc(-x / 5) + Math.abs(x) + Math.max(x, 0, -x / 2) + Math.min(x, 3) + Math.imul(i, 2654435761) + Math.clz32(i); } return s; }
out(mathMix(4000));
function rounds() { const vs = [-2.5, -0.5, -0.3, -0, 0, 0.3, 0.5, 2.5, 1.4999999999999998, -1.5000000000000002, NaN, Infinity, -Infinity, 4503599627370495.5, -4503599627370495.5]; const outv = []; for (const v of vs) { let r = 0; for (let i = 0; i < 300; i++) r = Math.round(v); outv.push(Object.is(r, -0) ? '-0' : String(r)); } return outv.join(','); }
out(rounds());
const vm = require('vm');
const foreign = vm.runInNewContext('[{ x: 1.5, y: 2 }, { x: 2.5, y: 3 }]');
function crossRealm(n) { let s = 0; for (let i = 0; i < n; i++) { const o = foreign[i & 1]; s += o.x * o.y; o.y = o.y + 0.001; } return s.toFixed(6); }
out(crossRealm(3000));
"#;
    let want = r#""8.699158427,4.349579214,-8.699158427,0.084742003,0.042371002,-0.084742003 7.997471631,3.998735816,-7.997471631,0.148079384,0.074039692,-0.148079384 -1.622440094,-0.811220047,1.622440094,1.384979510,0.692489755,-1.384979510 -1.751221179,-0.875610590,1.751221179,-1.381062559,-0.690531279,1.381062559 -0.194901126,-0.097450563,0.194901126,-0.081588151,-0.040794075,0.081588151"
[110,11,3,"abc"] [9003000,3001,3,"abc"]
["number","1500",4] ["string","21031z1z1z1z1z1z",2602]
[18000,2000]
[9062.5,2500]
24000
[1128750,1,1501]
210000
24000
52016
41992
[true,"k",true]
3000 ["TypeError",3702]
14000
"58308.636774"
-741382565.5
"-2,-0,-0,-0,0,0,1,3,1,-2,NaN,Infinity,-Infinity,4503599627370496,-4503599627370495"
"20247.000000"
"#;
    same_everywhere(source, want);
}

/// Loop nests as one region: inner trip counts that depend on the outer loop or change mid-run (none at all, too), `break` and `continue` in the inner loop and to the outer label, `break` out of both and `return` from inside, three deep, values carried around both loops, a value turning into a string inside the inner loop and before it (the entries at the inner header check it), int32 overflow in an inner loop, an outer-loop receiver whose shape changes or loses a property, and top-level nests over global bindings (`-0` among them).
#[test]
fn nest_shapes() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function tri(n) { let s = 0; for (let i = 0; i < n; i++) { for (let j = i; j < n; j++) s += (i * 31 + j) % 7; } return s; }
out(tri(0), tri(1), tri(5), tri(400));
function shrinking(n) { let s = 0.25, m = n; for (let i = 0; i < n; i++) { for (let j = 0; j < m; j++) s = s * 0.5 + j; m = (m * 7) % 13; } return s; }
out(shrinking(3), shrinking(2000));
function boundMid(n) { let lim = 3, s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < lim; j++) s += i ^ j; if (i === n >> 1) lim = 'x'.length + 40; } return s; }
out(boundMid(10), boundMid(3000));
function brk(n) { let s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < n; j++) { if (j * j > i) break; s += j; } s -= 1; } return s; }
out(brk(20), brk(1500));
function contOuter(n) { let s = 0, c = 0; outer: for (let i = 0; i < n; i++) { for (let j = 0; j < 10; j++) { if ((i + j) % 17 === 0) continue outer; if (j % 5 === 4) continue; s += j * 0.5; } c++; } return [s, c]; }
out(contOuter(10), contOuter(3000));
function brkOuter(n) { let s = 0; outer: for (let i = 0; i < n; i++) { for (let j = 0; j < i; j++) { s += j; if (s > 4e6) break outer; } } return s; }
out(brkOuter(30), brkOuter(5000));
function retInner(n) { for (let i = 0; i < n; i++) { let t = i * 0.5; for (let j = 0; j < 100; j++) { t += j; if (i > 3000 && j === 50) return [i, j, t]; } } return -1; }
out(retInner(10), retInner(5000));
function deep(n) { let s = 0; for (let a = 0; a < n; a++) for (let b = a; b < n; b++) { let r = 0; for (let c = b; c < n; c++) { r = (r + a * b - c) | 0; if (c - b > 9) break; } s = (s + r) % 1000003; } return s; }
out(deep(4), deep(160));
function carried(n) { let acc = 1, h = 7; for (let i = 0; i < n; i++) { let row = i; for (let j = 0; j < 8; j++) { row = (row * 31 + j) | 0; h = (h ^ row) >>> 0; } acc = (acc + row) % 65521; } return [acc, h]; }
out(carried(5), carried(4000));
function becomesStr(n) { let s = 0, t = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < 10; j++) { t = t + j; } if (i === 900) t = 'z'; if (typeof t === 'string' && i === 1200) t = 0; s += t.length === undefined ? 1 : 2; } return [s, String(t).slice(0, 12)]; }
out(becomesStr(2000));
function innerStr(n) { let s = 0, k = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < 6; j++) { s = s + (i === 700 && j === 3 ? '!' : j); } if (typeof s === 'string') { k++; s = s.length; } } return [s, k]; }
out(innerStr(1500));
function overflow(n) { let s = 0; for (let i = 0; i < n; i++) { let x = 2147483600 + i; for (let j = 0; j < 4; j++) { x = x + 1; s = (s + (x | 0)) | 0; } } return s; }
out(overflow(100), overflow(3000));
const P = [{ x: 1, y: 2 }, { x: 3, y: 4 }, { x: 5, y: 6 }];
function recv(n) { let s = 0; for (let i = 0; i < n; i++) { const p = P[i % 3]; for (let j = 0; j < 4; j++) { s += (p.x === undefined ? 1 : p.x) * j + p.y; p.x = (p.x || 0) + 0.5; } if (i === 1500) P[1].z = 9; if (i === 2500) delete P[2].x; } return s; }
out(recv(3000));
function zeroTrip(n) { let s = 0, z = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < z; j++) s += j; s += i; } return s; }
out(zeroTrip(5000));
let G = 0, H = 0.5;
for (let i = 0; i < 300; i++) { for (let j = 0; j < 30; j++) { G = (G + i * j) | 0; H = H * 0.999 + j; } }
out(G, H.toFixed(6));
let gl = 0;
for (let i = 0; i < 200; i++) { for (let j = 0; j < 20; j++) { gl += j; } if (i === 150) gl = -0; }
out(gl);
function negZero(n) { let z = -0, s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < 3; j++) z = z * 1; s += 1 / z; } return [s, Object.is(z, -0)]; }
out(negZero(2000));
"#;
    let want = r#"0 0 44 240597
5.001594543457031 1.1252303126676821
3455 141655615
80 560919
[140,7] [28624,1239]
4060 4000179
-1 [3001,50,2775.5]
-12 861305
[-50553,3657390987] [20197,3397634055]
[2300,"35955"]
[11993,1]
1600 17448000
16430658
12497500
19509750 "14573.162474"
9310
[-Infinity,true]
"#;
    same_everywhere(source, want);
}

/// `for (… of …)` steps over plain arrays in numeric loops: arrays pushed to, popped, shortened and written a string mid-loop, holes made by `delete` (and one an inherited index fills), an index getter defined mid-loop, frozen arrays, the iterated binding reassigned, `break`, `continue`, `return` and `throw` inside, strings, `Set`s, typed arrays and `arguments` (other iterators), arrays of objects, nested `for-of`s in a nest, `Array.prototype[Symbol.iterator]` replaced mid-loop, and a top-level loop.
#[test]
fn for_of() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function sum(a) { let s = 0; for (const x of a) s += x; return s; }
const big = []; for (let i = 0; i < 3000; i++) big.push(i * 0.5);
out(sum([]), sum([1, 2, 3]), sum(big), sum([0.5, -0, 2]));
function pushMid(n) { const a = [1, 2, 3]; let s = 0, k = 0; for (const x of a) { s += x; if (k++ < n) a.push(x + 1); } return [s, a.length]; }
out(pushMid(5), pushMid(3000));
function popMid() { const a = []; for (let i = 0; i < 4000; i++) a.push(i); let s = 0; for (const x of a) { s += x; if (x === 1000) a.length = 1500; if (x % 3 === 0) a.pop(); } return [s, a.length]; }
out(popMid());
function toStr() { const a = []; for (let i = 0; i < 3000; i++) a.push(i); let s = 0; for (const x of a) { s += x; if (x === 1700) a[1800] = 'q'; } return [typeof s, String(s).slice(0, 20)]; }
out(toStr());
function holeMid() { const a = []; for (let i = 0; i < 3000; i++) a.push(i); let s = 0, u = 0; for (const x of a) { if (x === undefined) u++; else s += x; if (x === 1000) delete a[1500]; if (x === 1200) a[2000] = undefined; } return [s, u]; }
out(holeMid());
function protoHole() { const a = []; for (let i = 0; i < 3000; i++) a.push(i); Array.prototype[2500] = 'p'; delete a[2500]; let s = 0, p = ''; for (const x of a) { if (typeof x === 'number') s += x; else p += x; } delete Array.prototype[2500]; return [s, p]; }
out(protoHole());
function getterMid() { const a = []; for (let i = 0; i < 3000; i++) a.push(i); let s = 0, g = 0; for (const x of a) { s += x; if (x === 900) Object.defineProperty(a, 1900, { get() { g++; return 7; } }); } return [s, g]; }
out(getterMid());
function frozen() { const a = Object.freeze(Array.from({ length: 3000 }, (_, i) => i % 7)); let s = 0; for (const x of a) s += x; return s; }
out(frozen());
function replaced() { let a = Array.from({ length: 3000 }, (_, i) => i); const b = [100, 200]; let s = 0, n = 0; for (const x of a) { s += x; n++; if (x === 1000) a = b; } return [s, n]; }
out(replaced());
function earlyExit() { const a = Array.from({ length: 5000 }, (_, i) => i); let s = 0; for (const x of a) { if (x === 3500) break; if (x % 2) continue; s += x; } return s; }
out(earlyExit());
function retIn() { const a = Array.from({ length: 5000 }, (_, i) => i * 3); for (const x of a) { if (x > 9000) return x; } return -1; }
out(retIn());
function throwIn() { const a = Array.from({ length: 5000 }, (_, i) => i); let s = 0; try { for (const x of a) { s += x; if (x === 4000) throw new Error('at ' + s); } } catch (e) { return e.message; } return s; }
out(throwIn());
function strs(n) { let s = 0; const str = 'abc'.repeat(n); for (const c of str) s += c.charCodeAt(0); return s; }
out(strs(1000));
function sets() { const st = new Set(); for (let i = 0; i < 3000; i++) st.add(i); let s = 0; for (const x of st) s += x; return s; }
out(sets());
function typed() { const t = new Float64Array(3000); for (let i = 0; i < t.length; i++) t[i] = i / 4; let s = 0; for (const x of t) s += x; return s; }
out(typed());
function args() { let s = 0; for (const x of arguments) s += x; return s; }
out(args(...Array.from({ length: 3000 }, (_, i) => i)));
function mixed() { const a = []; for (let i = 0; i < 3000; i++) a.push(i % 5 === 0 ? { v: i } : i); let s = 0; for (const x of a) s += typeof x === 'number' ? x : x.v * 2; return s; }
out(mixed());
function objs() { const a = Array.from({ length: 2000 }, (_, i) => ({ x: i, y: -i, z: i / 2 })); for (let k = 0; k < 3; k++) for (const o of a) { o.x += o.y * 0.5; o.z = o.z * 2 - o.x; } let s = 0; for (const o of a) s += o.x + o.z; return s; }
out(objs());
function nested() { const rows = Array.from({ length: 60 }, (_, i) => Array.from({ length: i % 9 }, (_, j) => i * j)); let s = 0; for (let r = 0; r < 20; r++) for (const row of rows) for (const v of row) s = (s + v) % 1000003; return s; }
out(nested());
function iterSwap() { const a = Array.from({ length: 3000 }, (_, i) => i); const saved = Array.prototype[Symbol.iterator]; let s = 0; for (const x of a) { s += x; if (x === 1500) Array.prototype[Symbol.iterator] = function* () { yield 1; }; } Array.prototype[Symbol.iterator] = saved; let t = 0; for (const x of a) t += x; return [s, t]; }
out(iterSwap());
let gs = 0;
const ga = Array.from({ length: 4000 }, (_, i) => i & 255);
for (const v of ga) gs = (gs + v * v) | 0;
out(gs);
"#;
    let want = r#"0 6 2249250 2.5
[22,8] [1507506,3003]
[944625,1375]
["string","1619100q180118021803"]
[4495000,2]
[4496000,"p"]
[4496607,1]
8994
[4498500,3000]
3060750
9003
"at 8002000"
294000
4498500
1124625
4498500
5397000
3998000
315620
[4498500,4498500]
84747760
"#;
    same_everywhere(source, want);
}

/// Calls on paths a loop does not always take (leave points): rare, every other, every third and every iteration, a call that throws (caught outside the loop and inside it), calls that change a property's type or a global binding the loop reads, delete a property or grow an array the loop reads, an arm with a loop of its own, string building, `new` and a closure call in arms, a `break` and a `return` behind a call, an arm in a nest's inner loop, calls in both arms of an `if` (no region), and a top-level loop.
#[test]
fn rare_arms() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
let calls = 0;
function note(i) { calls++; return i * 2; }
function rare(n) { let s = 0; for (let i = 0; i < n; i++) { if (i % 1000 === 999) s += note(i); s += i * 0.5; } return s; }
out(rare(10), rare(5000), calls);
function often(n, k) { let s = 0, c = 0; for (let i = 0; i < n; i++) { if (i % k === 0) c += note(i) & 1; s = (s + i * 3) | 0; } return [s, c]; }
out(often(5000, 2), often(5000, 10), often(5000, 1), often(5000, 3));
function thrower(i) { throw new Error('boom ' + i); }
function throwsOut(n) { let s = 0; try { for (let i = 0; i < n; i++) { if (i === 3333) thrower(i); s += i; } } catch (e) { return [e.message, s]; } return s; }
out(throwsOut(100), throwsOut(5000));
function throwsIn(n) { let s = 0, e = 0; for (let i = 0; i < n; i++) { try { if (i % 700 === 0) thrower(i); } catch (x) { e++; } s += i & 7; } return [s, e]; }
out(throwsIn(5000));
const o = { x: 1, y: 2 };
function mutate(k) { if (k === 1) o.x = 'str'; else if (k === 2) { delete o.y; o.z = 5; } else o.x = 1.5; }
function deopts(n) { let s = 0; for (let i = 0; i < n; i++) { if (i === 1000) mutate(1); if (i === 2000) mutate(3); if (i === 3000) mutate(2); s += o.x + (o.y === undefined ? 0 : o.y); } return [typeof s, String(s).slice(0, 24)]; }
out(deopts(500), deopts(4000));
let G = 1;
function setG(v) { G = v; }
function globalChange(n) { let s = 0; for (let i = 0; i < n; i++) { if (i === 1500) setG(0.25); if (i === 2500) setG('g'); s += G; } return [typeof s, String(s).slice(0, 20)]; }
out(globalChange(4000));
function breaks(n) { let s = 0; for (let i = 0; i < n; i++) { if (s > 1e6) { note(s); break; } s += i; } return s; }
out(breaks(10), breaks(100000));
function armLoop(n) { let s = 0; for (let i = 0; i < n; i++) { if (i % 2500 === 0) { for (let j = 0; j < 10; j++) s += note(j); } s += 1; } return s; }
out(armLoop(10000));
function both(n) { let s = 0; for (let i = 0; i < n; i++) { if (i & 1) s += note(i); else s -= note(i); } return s; }
out(both(3000));
function strArm(n) { let s = 0, log = ''; for (let i = 0; i < n; i++) { if (i % 1024 === 0) log += 'at' + i + ';'; s += i % 3; } return [s, log]; }
out(strArm(5000));
function newArm(n) { let s = 0, errs = []; for (let i = 0; i < n; i++) { if (i === 77 || i === 3500) errs.push(new RangeError('r' + i).message); s += i * i; } return [s, errs]; }
out(newArm(4000));
function nestArm(n) { let s = 0; for (let i = 0; i < n; i++) { for (let j = 0; j < 20; j++) { if (j === 19 && i % 100 === 0) s += note(i); s += j; } } return s; }
out(nestArm(2000));
function closureArm(n) { let c = 0; const bump = () => { c += 10; }; let s = 0; for (let i = 0; i < n; i++) { if (i % 999 === 0) bump(); s += i; } return [s, c]; }
out(closureArm(5000));
function arrArm(n) { const a = [1, 2, 3, 4]; let s = 0; for (let i = 0; i < n; i++) { if (i === 2000) a.push(5); if (i === 3000) a[1] = 'x'; s += a.length + (typeof a[i & 3] === 'number' ? 0 : 1); } return [s, a.length]; }
out(arrArm(4000));
function retArm(n) { for (let i = 0; i < n; i++) { if (i === n - 7) return note(i) + 0.5; } return -1; }
out(retArm(100), retArm(9000));
let gs = 0;
for (let i = 0; i < 6000; i++) { if (i % 2000 === 1999) gs += note(i); gs += i & 15; }
out(gs, calls);
"#;
    let want = r#"22.5 6278740 5
[37492500,0] [37492500,0] [37492500,0] [37492500,0]
4950 ["boom 3333",5552778]
[17500,8]
["number","1500"] ["string","3000str2str2str2str2str2"]
["string","1750gggggggggggggggg"]
45 1000405
10360
3000
[4999,"at0;at1024;at2048;at3072;at4096;"]
[21325334000,["r77","r3500"]]
418000
[12497500,60]
[18250,5]
186.5 17986.5
68994 12738
"#;
    same_everywhere(source, want);
}

/// `Math.f(…)` whose method is read before its arguments (`Math.max(a.m, 0.5)`, nested calls, `imul` and `clz32` of property reads): the method replaced mid-loop, a getter argument that replaces it between the read and the call, a string argument, NaN and `-0`, `Math` through another binding, a user object with methods of the same names, and a top-level loop.
#[test]
fn math_got() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
const pts = []; for (let i = 0; i < 64; i++) pts.push({ x: i * 0.75 - 20, y: (i * 37) % 11 - 5, m: (i % 7) * 0.25 });
function clamp(n) { let s = 0; for (let k = 0; k < n; k++) { const p = pts[k & 63]; s += Math.max(p.m, 0.5) + Math.min(p.x, Math.max(p.y, -2)) + Math.abs(p.x - p.y); } return s; }
out(clamp(10), clamp(5000));
function rounds(n) { let s = 0; for (let k = 0; k < n; k++) { const p = pts[k & 63]; s += Math.round(p.x / 3) + Math.floor(p.y / 2) + Math.ceil(p.m) + Math.trunc(-p.x) + Math.sqrt(Math.abs(p.y)); } return s; }
out(rounds(5000));
function ints(n) { let h = 7; for (let k = 0; k < n; k++) { const p = pts[k & 63]; h = Math.imul(h ^ (p.y | 0), 16777619) + Math.clz32(p.x | 0) | 0; } return h; }
out(ints(5000));
function swapped(n) { const orig = Math.max; let s = 0; for (let k = 0; k < n; k++) { const p = pts[k & 63]; s += Math.max(p.m, 0.5); if (k === 2000) Math.max = (a, b) => a - b; if (k === 3000) Math.max = orig; } Math.max = orig; return s; }
out(swapped(5000));
function getterArg(n) { const orig = Math.min; let flips = 0; const o = { get g() { if (++flips === 1500) Math.min = (a, b) => 100; return 3; } }; let s = 0; for (let k = 0; k < n; k++) { s += Math.min(k & 7, 5) + (k === 1000 ? Math.min(o.g, 1) : 0); } const r = [s, Math.min(1, 2)]; Math.min = orig; return r; }
out(getterArg(4000));
function getterOnly(n) { const orig = Math.max; let calls = 0; const o = { get g() { calls++; if (calls === 1200) Math.max = () => -1; return calls & 3; } }; let s = 0; for (let k = 0; k < n; k++) s += Math.max(o.g, 1); Math.max = orig; return [s, calls]; }
out(getterOnly(3000));
function strArg(n) { let s = 0; const vals = [1.5, 2, '3', 4.25]; for (let k = 0; k < n; k++) s += Math.max(vals[k & 3], 0.5) * 2; return s; }
out(strArg(4000));
function nanArgs(n) { let s = 0, nan = 0; for (let k = 0; k < n; k++) { const v = Math.max(k % 5 === 0 ? NaN : k, -0); if (v !== v) nan++; else s += v; } return [s, nan, Object.is(Math.max(-0, 0), 0), Object.is(Math.min(0, -0), -0)]; }
out(nanArgs(4000));
const M = Math;
function otherRecv(n) { let s = 0; for (let k = 0; k < n; k++) { const p = pts[k & 63]; s += M.max(p.x, p.y) + M.min(p.m, 1); } return s; }
out(otherRecv(4000));
function fakeMath(n) { const fm = { max: (a, b) => a * b, abs: (x) => -x }; let s = 0; for (let k = 0; k < n; k++) { const p = pts[k & 63]; const m = k < n / 2 ? Math : fm; s += m.max(p.m, 2) + m.abs(p.y); } return s; }
out(fakeMath(4000));
let gs = 0;
for (let k = 0; k < 5000; k++) { const p = pts[k & 63]; gs += Math.max(p.x, p.m) - Math.min(p.y, 0); }
out(gs);
"#;
    let want = r#"5.5 45963
397.9459310679337
-46628052
3644.5
[12501,1]
[300,3000]
21500
[6400000,800,true,true]
34302.25
12447
48183.25
"#;
    same_everywhere(source, want);
}

/// Integers kept in general registers crossing int32 mid-loop (counters past 2^31 - 1 and below -2^31, a carried counter, an inner loop's, a loop entered again across the bound, shifts of a value past it, a top-level loop): the double version beneath the integer one takes over.
#[test]
fn int_overflow_double() {
    let source = r#"
const show = (v) => Array.isArray(v) ? '[' + v.map(show).join(',') + ']' : Object.is(v, -0) ? '-0' : typeof v === 'string' ? JSON.stringify(v) : String(v);
const out = (...xs) => console.log(xs.map(show).join(' '));
function cross(from, n) { let h = 0; for (let i = from; i < from + n; i++) { h = (h ^ i) | 0; h = (h + (i & 255)) | 0; } return h; }
out(cross(0, 3000), cross(2147482000, 3000), cross(-2147482000, 3000), cross(2147483600, 100));
function down(n) { let h = 1, s = 0; for (let i = -2147483000; i > -2147483000 - n; i--) { h = Math.imul(h, 31) ^ (i & 0xff); s += i % 7; } return [h, s]; }
out(down(2000));
function counter(n) { let c = 2147483640, h = 0; for (let i = 0; i < n; i++) { c++; h = (h + (c & 1023)) | 0; } return [c, h]; }
out(counter(3000));
function nested(n) { let h = 0; for (let k = 0; k < 3; k++) { for (let i = 2147483000; i < 2147483000 + n; i++) h = (h ^ (i >>> 3)) | 0; } return h; }
out(nested(1000));
function reenter(n) { let h = 0, total = 0; for (let r = 0; r < 4; r++) { const start = r === 2 ? 2147483300 : r * 1000; for (let i = start; i < start + n; i++) { h = (h + (i | 0)) | 0; total++; } } return [h, total]; }
out(reenter(800));
function bitsPast(n) { let x = 2147483000, acc = 0; for (let i = 0; i < n; i++) { x++; acc = (acc ^ (x << 1)) | 0; } return [x, acc]; }
out(bitsPast(2000));
let g = 2147483000, gh = 0;
for (let i = 0; i < 2000; i++) { g++; gh = (gh ^ (g & 0xffff)) | 0; }
out(g, gh);
"#;
    let want = r#"3000 195000 262584 2404
[779829153,-5999]
[2147486640,1500732]
0
[4200000,3200]
[2147485000,-4000]
2147485000 63536
"#;
    same_everywhere(source, want);
}
