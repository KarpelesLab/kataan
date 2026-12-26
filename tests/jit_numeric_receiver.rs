//! Differential tests of an inline `Math.f(x)` call whose receiver or
//! method changes while its loop runs (`src/jit/numeric.rs`: the
//! speculative regions' entry-proved calls, `MathProof`; `src/jit.rs`: the
//! per-call cached path's receiver and proof slots). Each program prints what
//! node prints (recorded below with `node -e`), under the interpreter
//! (`KATAAN_JIT=0`), the default tiering, an eager JIT, and an eager JIT
//! taking forced deoptimization exits. The loops run long enough to be
//! compiled and entered by on-stack replacement before the switch.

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
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// A local the loop writes switches the receiver between `Math` and other
/// objects (a JS method, another built-in, an inherited or copied `Math.sqrt`,
/// a `String`), back to `Math`, every 64 iterations, between an outer loop's
/// entries of the inner one, and through `this` across activations: each call
/// must use the receiver it finds.
#[test]
fn local_receiver() {
    let source = r#"
function shadow(n) { let s = 0; const M = { sqrt(x) { return x + 1; } }; let m = Math; for (let i = 0; i < n; i++) { if (i === 3000) m = M; s += m.sqrt(i); } return s; }
function shadow2(n, k) { let s = 0; const M = { sqrt(x) { return -1; } }; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.sqrt(4); } return s; }
function back(n, k) { let s = 0; const M = { abs(x) { return 7; } }; let m = M; for (let i = 0; i < n; i++) { if (i === k) m = Math; s += m.abs(-i); } return s; }
console.log(shadow(6000), shadow2(6000, 3000), shadow2(100, 50), back(5000, 2500));
function local(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.sqrt(i); } return s; }
console.log(local(6000, 3000, { sqrt(x) { return x + 1; } }), local(6000, 3000, { sqrt: Math.abs }), local(6000, 3000, Object.create(Math)), local(6000, 3000, { sqrt: Math.sqrt }), local(6000, 3000, { sqrt: String }).length);
function flip(n, M) { let s = 0; for (let i = 0; i < n; i++) { const m = (i >> 6) & 1 ? M : Math; s += m.sqrt(i); } return s; }
console.log(flip(5000, { sqrt: Math.abs }), flip(5000, { sqrt(x) { return -x; } }));
function each(n, list) { let s = 0; for (const m of list) { for (let i = 0; i < n; i++) s += m.sqrt(i); } return s; }
console.log(each(2000, [Math, { sqrt: Math.abs }, Math, Object.create(Math), { sqrt: (x) => 1 }, Math]));
function nested(n, k, M) { let s = 0; let m = Math; for (let j = 0; j < 3; j++) { for (let i = 0; i < n; i++) { if (j === 1 && i === k) m = M; if (j === 2 && i === k) m = Math; s += m.sqrt(i); } } return s; }
console.log(nested(3000, 1500, { sqrt: Math.abs }), nested(3000, 1500, { sqrt: (x) => 1 }));
function viaThis(n) { let s = 0; for (let i = 0; i < n; i++) s += this.sqrt(i); return s; }
console.log(viaThis.call(Math, 3000), viaThis.call({ sqrt: Math.abs }, 3000), viaThis.call(Math, 3000), viaThis.call({ sqrt: (x) => 1 }, 3000));
"#;
    let want = r#"13611016.918247659 3000 50 9391250
13611016.918247659 13608016.918247659 309799.73051482154 309799.73051482154 12018
6425664.540154786 -6191615.459845212
2239423.647062761
4717533.836495328 222033.83649531766
109516.91824765874 4498500 109516.91824765874 3000
"#;
    same_everywhere(source, want);
}

/// A receiver from a parameter, a closure binding a callee writes, an object
/// property, an array element, an inlined callee's parameter, and one that
/// becomes `undefined`, a primitive, a proxy or an object with a getter.
#[test]
fn other_receivers() {
    let source = r#"
function param(n, k, m, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.abs(i - 2000); } return s; }
console.log('param', param(6000, 3000, Math, { abs: (x) => 1 }), param(6000, 3000, Math, { abs: Math.floor }), param(6000, 3000, { abs: Math.sign }, Math));
function captured(n, k, M) { let s = 0; let m = Math; const sw = () => { m = M; }; for (let i = 0; i < n; i++) { if (i === k) sw(); s += m.sqrt(i); } return s; }
console.log('captured', captured(6000, 3000, { sqrt(x) { return 1; } }), captured(6000, 3000, { sqrt: Math.ceil }));
function capturedBig(n, k, M) { let s = 0; let m = Math; function sw(j) { let t = 0; for (let q = 0; q < 3; q++) t += q; if (j === k) m = M; return t; } for (let i = 0; i < n; i++) { s += sw(i) + m.sqrt(i); } return s; }
console.log('capturedBig', capturedBig(6000, 3000, { sqrt(x) { return 1; } }), capturedBig(6000, 3000, { sqrt: Math.round }));
function prop(n, k, M) { let s = 0; const o = { m: Math }; for (let i = 0; i < n; i++) { if (i === k) o.m = M; s += o.m.sqrt(i); } return s; }
console.log('prop', prop(6000, 3000, { sqrt(x) { return 2; } }), prop(6000, 3000, { sqrt: Math.trunc }));
function elem(n, k, M) { let s = 0; const a = [Math]; for (let i = 0; i < n; i++) { if (i === k) a[0] = M; s += a[0].sqrt(i); } return s; }
console.log('elem', elem(6000, 3000, { sqrt(x) { return 2; } }), elem(6000, 3000, { sqrt: Math.abs }));
function hyp(m, x) { return m.sqrt(x * x + 1); }
function inlined(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += hyp(m, i); } return s; }
console.log('inlined', inlined(6000, 3000, { sqrt: Math.abs }), inlined(6000, 3000, { sqrt(x) { return 0.5; } }));
function toUndef(n, k) { let s = 0; let m = Math; try { for (let i = 0; i < n; i++) { if (i === k) m = undefined; s += m.sqrt(i); } } catch (e) { return [s, e.constructor.name].join(); } return s; }
console.log('undef', toUndef(6000, 3000));
function toPrim(n, k) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = 5; s += typeof m.sqrt === 'function' ? m.sqrt(i) : -1; } return s; }
console.log('prim', toPrim(6000, 3000));
Number.prototype.sqrt = function (x) { return 2; };
function toNum(n, k) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = 5; s += m.sqrt(i); } return s; }
console.log('num', toNum(6000, 3000));
delete Number.prototype.sqrt;
function toProxy(n, k) { let s = 0, t = 0; let m = Math; const P = new Proxy(Math, { get(o, key) { t++; return key === 'sqrt' ? (x) => -x : o[key]; } }); for (let i = 0; i < n; i++) { if (i === k) m = P; s += m.sqrt(i); } return [s, t].join(); }
console.log('proxy', toProxy(6000, 3000));
function toGetter(n, k) { let s = 0, t = 0; let m = Math; const G = Object.create({ get sqrt() { t++; return Math.abs; } }); for (let i = 0; i < n; i++) { if (i === k) m = G; s += m.sqrt(i); } return [s, t].join(); }
console.log('getter', toGetter(6000, 3000));
"#;
    let want = r#"param 2503500 9999000 7497499
captured 112516.91824765874 13608016.918247659
capturedBig 130516.91824765879 13626016.918247659
prop 115516.91824765874 13608016.918247659
elem 115516.91824765874 13608016.918247659
inlined 62991002005.18269 4500005.182693009
undef 109516.91824765874,TypeError
prim 106516.91824765874
num 115516.91824765874
proxy -13388983.081752341,3000
getter 13608016.918247659,3000
"#;
    same_everywhere(source, want);
}

/// The other inline `Math` paths under a switching receiver: the integer
/// version's `imul` and `clz32`, `max` over three arguments, the rounding
/// family, and calls whose arguments are not guarded (`CallWithMethod`).
#[test]
fn math_kinds() {
    let source = r#"
function imulSwitch(n, k, M) { let h = 7; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; h = m.imul(h ^ i, 31) | 0; } return h; }
console.log('imul', imulSwitch(6000, 3000, { imul: (a, b) => (a + b) | 0 }), imulSwitch(6000, 3000, { imul: Math.max }));
function clzSwitch(n, k, M) { let c = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; c = (c + m.clz32(i + 1)) | 0; } return c; }
console.log('clz32', clzSwitch(6000, 3000, { clz32: (x) => 100 }), clzSwitch(6000, 3000, { clz32: Math.sign }));
function maxSwitch(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.max(i, 2500, i * 0.5); } return s; }
console.log('max', maxSwitch(6000, 3000, { max: Math.min }), maxSwitch(6000, 3000, { max: (a, b, c) => a + b + c }));
function roundSwitch(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; s += m.floor(i / 7) + m.round(i / 3) + m.ceil(i / 5) + m.trunc(-i / 9); } return s; }
console.log('round', roundSwitch(6000, 3000, { floor: Math.ceil, round: Math.floor, ceil: Math.round, trunc: Math.abs }));
const pts = []; for (let i = 0; i < 64; i++) pts.push({ x: i * 1.5 - 40 });
function gotSwitch(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) m = M; const p = pts[i & 63]; s += m.abs(p.x - 3) + m.min(p.x, 2, m.max(p.x, -5)); } return s; }
console.log('got', gotSwitch(6000, 3000, { abs: (x) => 1, min: Math.max, max: Math.min }), gotSwitch(6000, 3000, { abs: Math.sign, min: Math.min, max: Math.max }));
"#;
    let want = r#"imul -830714665 2976
clz32 364083 67083
max 14124250 35372500
round 13170932.333333334
got 102896 27414
"#;
    same_everywhere(source, want);
}

/// `Math` itself replaced mid-loop (through `globalThis`, an assignment, a
/// callee, `Reflect.set`, and back), and a global receiver switched between an
/// outer loop's entries of the inner one.
#[test]
fn math_replaced() {
    let source = r#"
const RealMath = Math;
function viaGlobalThis(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) globalThis.Math = M; s += Math.sqrt(i); } globalThis.Math = RealMath; return s; }
console.log('globalThis', viaGlobalThis(6000, 3000, { sqrt(x) { return 3; } }), viaGlobalThis(6000, 3000, { sqrt: RealMath.abs }));
function viaAssign(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) Math = M; s += Math.sqrt(i); } Math = RealMath; return s; }
console.log('assign', viaAssign(6000, 3000, { sqrt(x) { return 3; } }), viaAssign(6000, 3000, { sqrt: RealMath.abs }));
function swapMath(M) { globalThis.Math = M; }
function viaCallee(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) swapMath(M); s += Math.sqrt(i); } globalThis.Math = RealMath; return s; }
console.log('callee', viaCallee(6000, 3000, { sqrt(x) { return 3; } }), viaCallee(6000, 3000, { sqrt: RealMath.abs }));
function viaReflect(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) Reflect.set(globalThis, 'Math', M); s += Math.sqrt(i); } globalThis.Math = RealMath; return s; }
console.log('reflect', viaReflect(6000, 3000, { sqrt(x) { return 3; } }), viaReflect(6000, 3000, { sqrt: RealMath.abs }));
function restore(n, k, M) { let s = 0; globalThis.Math = M; for (let i = 0; i < n; i++) { if (i === k) globalThis.Math = RealMath; s += Math.abs(i - 1000); } globalThis.Math = RealMath; return s; }
console.log('restore', restore(6000, 3000, { abs: (x) => 0 }), restore(6000, 3000, { abs: RealMath.sign }));
var G = Math;
function outer(n, M) { let s = 0; for (let j = 0; j < 6; j++) { G = j & 1 ? M : RealMath; for (let i = 0; i < n; i++) s += G.sqrt(i); } G = RealMath; return s; }
console.log('outer', outer(2000, { sqrt: RealMath.abs }), outer(2000, { sqrt(x) { return 1; } }), outer(2000, Object.create(RealMath)));
function outer2(n, M) { let s = 0; for (let j = 0; j < 6; j++) { globalThis.G = j & 1 ? M : RealMath; for (let i = 0; i < n; i++) s += G.sqrt(i); } G = RealMath; return s; }
console.log('outer2', outer2(2000, { sqrt: RealMath.abs }), outer2(2000, { sqrt(x) { return 1; } }));
let L = Math;
function setL(v) { L = v; }
function viaLet(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) setL(M); s += L.sqrt(i); } L = RealMath; return s; }
console.log('let', viaLet(6000, 3000, { sqrt(x) { return 3; } }), viaLet(6000, 3000, { sqrt: RealMath.abs }));
"#;
    let want = r#"globalThis 118516.91824765874 13608016.918247659
assign 118516.91824765874 13608016.918247659
callee 118516.91824765874 13608016.918247659
reflect 118516.91824765874 13608016.918247659
restore 10498500 10499499
outer 6175817.735297071 184817.7352970687 357635.4705941378
outer2 6175817.735297071 184817.7352970687
let 118516.91824765874 13608016.918247659
"#;
    same_everywhere(source, want);
}

/// `Math.sqrt` replaced mid-loop by a store, `defineProperty`, a getter,
/// `delete` and a prototype swap, and a computed-key store that replaces a
/// receiver's built-in method in place (`B[k] = f`, which no `sqrt` store in
/// the function names), on a local, alternating and global receiver.
#[test]
fn method_replaced() {
    let source = r#"
const RealMath = Math, realSqrt = Math.sqrt, realAbs = Math.abs;
function storeKey(n, k) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) Math.sqrt = (x) => -1; s += Math.sqrt(i); } Math.sqrt = realSqrt; return s; }
console.log('store', storeKey(6000, 3000));
function computedKey(n, k, key) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) Math[key] = RealMath.abs; s += Math.sqrt(i); } Math.sqrt = realSqrt; return s; }
console.log('computed', computedKey(6000, 3000, 'sqrt'), computedKey(6000, 3000, 'sq' + 'rt'));
function defined(n, k) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) Object.defineProperty(Math, 'sqrt', { value: (x) => 5, writable: true, configurable: true }); s += Math.sqrt(i); } Math.sqrt = realSqrt; return s; }
console.log('define', defined(6000, 3000));
function getter(n, k) { let s = 0, g = 0; for (let i = 0; i < n; i++) { if (i === k) Object.defineProperty(Math, 'sqrt', { get() { g++; return realSqrt; }, configurable: true }); s += Math.sqrt(i); } Object.defineProperty(Math, 'sqrt', { value: realSqrt, writable: true, configurable: true }); return [s, g]; }
console.log('getter', getter(6000, 3000).join());
function deleted(n, k) { let s = 0; Object.prototype.sqrt = (x) => 7; for (let i = 0; i < n; i++) { if (i === k) delete Math.sqrt; s += Math.sqrt(i); } Math.sqrt = realSqrt; delete Object.prototype.sqrt; return s; }
console.log('delete', deleted(6000, 3000));
function protoSwap(n, k) { let s = 0; const P = { sqrt: (x) => 9 }; const m = Object.create(Math); for (let i = 0; i < n; i++) { if (i === k) Object.setPrototypeOf(m, P); s += m.sqrt(i); } return s; }
console.log('proto', protoSwap(6000, 3000));
function shadowOwn(n, k) { let s = 0; const m = Object.create(Math); for (let i = 0; i < n; i++) { if (i === k) m.sqrt = (x) => 4; s += m.sqrt(i); } return s; }
console.log('own', shadowOwn(6000, 3000));
// Computed-key stores that replace the method in place (no literal `sqrt` store in the function).
const mk = () => ({ sqrt: realSqrt });
function hot(n, k, key, g, B) { let s = 0; let f = realSqrt; for (let i = 0; i < n; i++) { if (i === k) f = g; B[key] = f; s += B.sqrt(i); } return s; }
console.log('hot', hot(6000, 3000, 'sqrt', realAbs, mk()), hot(6000, 3000, 'sqrt', realAbs, mk()), hot(6000, 3000, 'sqrt', (x) => 1, mk()));
function alt(n, k, key, g, B) { let s = 0; let f = realSqrt; for (let i = 0; i < n; i++) { if (i === k) f = g; B[key] = f; const m = i & 1 ? B : Math; s += m.sqrt(i); } return s; }
console.log('alt', alt(6000, 3000, 'sqrt', realAbs, mk()), alt(6000, 3000, 'sqrt', realAbs, mk()), alt(6000, 3000, 'sqrt', (x) => 1, mk()));
function alt2(n, k, key, g, B, C) { let s = 0; let f = realSqrt; for (let i = 0; i < n; i++) { if (i === k) f = g; B[key] = f; const m = i & 1 ? B : C; s += m.sqrt(i); } return s; }
console.log('alt2', alt2(6000, 3000, 'sqrt', realAbs, mk(), mk()), alt2(6000, 3000, 'sqrt', realAbs, mk(), mk()));
function hotMath(n, k, key, g) { let s = 0; let f = realSqrt; for (let i = 0; i < n; i++) { if (i === k) f = g; Math[key] = f; s += Math.sqrt(i); } return s; }
const reset = () => { Math[String.fromCharCode(115, 113, 114, 116)] = realSqrt; };
console.log('hotMath', hotMath(6000, 3000, 'sqrt', realAbs)); reset();
console.log('hotMath', hotMath(6000, 3000, 'sqrt', realAbs)); reset();
globalThis.GM = mk();
function gm(n, k, key, g) { let s = 0; let f = realSqrt; for (let i = 0; i < n; i++) { if (i === k) f = g; GM[key] = f; s += GM.sqrt(i); } return s; }
console.log('gm', gm(6000, 3000, 'sqrt', realAbs)); GM = mk();
console.log('gm', gm(6000, 3000, 'sqrt', realAbs)); GM = mk();
console.log('gm', gm(6000, 3000, 'sqrt', (x) => 1)); GM = mk();
function gmOnce(n, k, key, g) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) GM[key] = g; s += GM.sqrt(i); } return s; }
console.log('gmOnce', gmOnce(6000, 3000, 'sqrt', realAbs)); GM = mk();
console.log('gmOnce', gmOnce(6000, 3000, 'sqrt', realAbs)); GM = mk();
function gmOther(n, key) { let s = 0; for (let i = 0; i < n; i++) { GM[key] = i; s += GM.sqrt(i); } return s; }
GM.other = 0;
console.log('gmOther', gmOther(6000, 'other'), gmOther(6000, 'other'), GM.other);
function gmSame(n, k, key) { let s = 0; for (let i = 0; i < n; i++) { GM[key] = i < k ? realSqrt : realAbs; s += GM.sqrt(i); } return s; }
console.log('gmSame', gmSame(6000, 3000, 'sqrt'), gmSame(6000, 7000, 'sqrt'));
"#;
    let want = r#"store 106516.91824765874
computed 13608016.918247659 13608016.918247659
define 124516.91824765874
getter 309799.73051482154,3000
delete 130516.91824765874
proto 136516.91824765876
own 121516.91824765874
hot 13608016.918247659 13608016.918247659 112516.91824765874
alt 6959652.6521942355 6959652.6521942355 211152.65219422965
alt2 6959652.6521942355 6959652.6521942355
hotMath 13608016.918247659
hotMath 13608016.918247659
gm 13608016.918247659
gm 13608016.918247659
gm 112516.91824765874
gmOnce 13608016.918247659
gmOnce 13608016.918247659
gmOther 309799.73051482154 309799.73051482154 5999
gmSame 13608016.918247659 309799.73051482154
"#;
    same_everywhere(source, want);
}

/// Sloppy-mode aliasing without `with`: a mapped `arguments` object, a direct
/// `eval` writing the local or declaring a `var Math`, a sloppy `this`, a
/// global object alias, `var` and implicit globals, an indirect `eval`, and a
/// deleted and redefined global.
#[test]
fn sloppy_aliasing() {
    let source = r#"
const RealMath = Math;
function mapped(m, n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) arguments[0] = M; s += m.sqrt(i); } return s; }
console.log('mapped', mapped(Math, 6000, 3000, { sqrt(x) { return 1; } }), mapped(Math, 6000, 3000, { sqrt: Math.abs }));
function mappedBack(m, n, k) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) arguments[0] = Math; s += m.abs(i - 3000); } return s; }
console.log('mappedBack', mappedBack({ abs: Math.sign }, 6000, 3000));
function viaEval(n, k, M) { let s = 0; let m = Math; for (let i = 0; i < n; i++) { if (i === k) eval('m = M'); s += m.sqrt(i); } return s; }
console.log('eval', viaEval(6000, 3000, { sqrt(x) { return 1; } }), viaEval(6000, 3000, { sqrt: Math.abs }));
function evalVar(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) eval('var Math = M'); s += Math.sqrt(i); } return s; }
console.log('evalVar', evalVar(6000, 3000, { sqrt: RealMath.abs }));
function sloppyThis(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) this.Math = M; s += Math.sqrt(i); } globalThis.Math = RealMath; return s; }
console.log('this', sloppyThis(6000, 3000, { sqrt(x) { return 1; } }), sloppyThis(6000, 3000, { sqrt: RealMath.abs }));
const g = globalThis;
function alias(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) g['Ma' + 'th'] = M; s += Math.sqrt(i); } g.Math = RealMath; return s; }
console.log('alias', alias(6000, 3000, { sqrt(x) { return 1; } }), alias(6000, 3000, { sqrt: RealMath.abs }));
var V = Math;
function varGlobal(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) g.V = M; s += V.sqrt(i); } V = RealMath; return s; }
console.log('var', varGlobal(6000, 3000, { sqrt(x) { return 1; } }), varGlobal(6000, 3000, { sqrt: RealMath.abs }));
function varEval(n, k) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) (0, eval)('V = M2'); s += V.sqrt(i); } V = RealMath; return s; }
globalThis.M2 = { sqrt: RealMath.abs };
console.log('indirectEval', varEval(6000, 3000));
function implicit(n, k, M) { let s = 0; for (let i = 0; i < n; i++) { if (i === k) W = M; s += W.sqrt(i); } return s; }
globalThis.W = Math;
console.log('implicit', implicit(6000, 3000, { sqrt: RealMath.abs }));
function deleteGlobal(n, k) { let s = 0; globalThis.X = Math; for (let i = 0; i < n; i++) { if (i === k) { delete globalThis.X; globalThis.X = { sqrt: RealMath.floor }; } s += X.sqrt(i + 0.5); } return s; }
console.log('deleteGlobal', deleteGlobal(6000, 3000));
"#;
    let want = r#"mapped 112516.91824765874 13608016.918247659
mappedBack 4495500
eval 112516.91824765874 13608016.918247659
evalVar 13608016.918247659
this 112516.91824765874 13608016.918247659
alias 112516.91824765874 13608016.918247659
var 112516.91824765874 13608016.918247659
indirectEval 13608016.918247659
implicit 13608016.918247659
deleteGlobal 13608044.572009135
"#;
    same_everywhere(source, want);
}
