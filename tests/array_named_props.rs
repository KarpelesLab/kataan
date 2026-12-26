//! Arrays that own named properties (a RegExp match result's `index` /
//! `input` / `groups`, or any array given one) over the CLI's tiers: each
//! program prints what node prints, under the interpreter
//! (`KATAAN_JIT=0`), the default tiering, an eager JIT, and with frequent
//! verified collections. Their elements and named data properties are read
//! by the fast paths (no look at the auxiliary object for an element, a
//! cached slot for a named key); the programs also take every case that
//! must leave them: a named key deleted, redefined as an accessor or made
//! read-only, an index accessor over a hole, holes read through the
//! prototype, sparse lengths, integrity levels, `arguments` objects and
//! boxed Strings.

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

/// Match results read in hot loops (fresh ones from `exec` and
/// `matchAll`, and kept ones), then changed one by one: `index` made an
/// accessor, deleted, made read-only and written; `input` and `groups`
/// overwritten; an index made an accessor; the `d` flag's `indices`.
#[test]
fn match_results_named_and_indexed_reads() {
    let source = r#"
function rd(m) { return m.index; }
function rdi(m) { return m.input; }
function rdg(m) { return m.groups; }
function el(m, i) { return m[i]; }
const out = [];
const re = /(a)(?<n>b)?/g;
const ms = [];
for (let i = 0; i < 300; i++) { re.lastIndex = i % 2; ms.push(re.exec("xab")); }
let s = 0;
for (let i = 0; i < 300; i++) s += rd(ms[i]) + el(ms[i], 1).length;
out.push(s, rdi(ms[0]), rdg(ms[0]).n, el(ms[0], 2), el(ms[0], 3));
Object.defineProperty(ms[5], 'index', { get() { return 1000; }, configurable: true });
s = 0; for (let i = 0; i < 300; i++) s += rd(ms[i]); out.push(s);
delete ms[7].index;
s = 0; for (let i = 0; i < 300; i++) s += (rd(ms[i]) === undefined ? 1 : 0); out.push(s);
Object.defineProperty(ms[9], 'index', { value: 77, writable: false });
ms[9].index = 5;
s = 0; for (let i = 0; i < 300; i++) s += rd(ms[i]) | 0; out.push(s);
ms[11].input = "changed"; ms[12].groups = 4;
let t = ''; for (let i = 10; i < 14; i++) t += rdi(ms[i]) + ':' + typeof rdg(ms[i]) + ' '; out.push(t);
Object.defineProperty(ms[13], '1', { get() { return 'G'; } });
t = ''; for (let i = 12; i < 15; i++) t += el(ms[i], 1); out.push(t);
const big = "word ".repeat(3000);
let k = 0, l = 0;
for (const x of big.matchAll(/(\w)(\w*)/g)) { k += x.index & 1; l += x[2].length + x.input.length % 7; }
const g = /w(?<o>or)d/g; let m, n = 0, q = '';
while ((m = g.exec(big))) { n += m[1].length + m.index % 3; if (m.index < 15) q += m.groups.o + m.length; }
out.push(k, l, n, q);
const d = /(?<w>w)(o)/dg; let di = 0;
for (const x of "wowowo".matchAll(d)) di += x.indices[1][0] + x.indices.groups.w[1] + x.index;
out.push(di, JSON.stringify(Object.keys(/a/d.exec("a"))));
out.push(JSON.stringify(Object.getOwnPropertyDescriptor(ms[0], 'index')), JSON.stringify(Object.getOwnPropertyNames(ms[0])));
console.log(out.join('|'));
"#;
    same_everywhere(
        source,
        concat!(
            "600|xab|b|b||1299|1|1374|xab:object changed:object xab:number xab:object |aGa|",
            "1500|27000|9000|or2or2or2|21|[\"0\",\"index\",\"input\",\"groups\",\"indices\"]|",
            "{\"value\":1,\"writable\":true,\"enumerable\":true,\"configurable\":true}|",
            "[\"0\",\"1\",\"2\",\"length\",\"index\",\"input\",\"groups\"]\n"
        ),
    );
}

/// Plain arrays with named properties: element and named reads in one
/// loop while the named key is rewritten, made an accessor
/// (`Object.defineProperty`), made non-enumerable and deleted; an index
/// accessor over a hole; holes read through `Array.prototype`; a sparse
/// array; frozen and non-extensible arrays; a subclass instance; an
/// inherited named key shadowed later; a site polymorphic over objects
/// and arrays; destructuring.
#[test]
fn arrays_with_named_properties() {
    let source = r#"
const out = [];
function sum(a, n) { let s = 0; for (let i = 0; i < n; i++) s += a[i % a.length] + a.foo; return s; }
const a = [1, 2, 3]; a.foo = 10;
out.push(sum(a, 500));
a.foo = 20; out.push(sum(a, 500));
Object.defineProperty(a, 'foo', { get() { return 1; }, configurable: true });
out.push(sum(a, 500));
Object.defineProperty(a, 'foo', { value: 2, writable: true, enumerable: false, configurable: true });
out.push(sum(a, 500), JSON.stringify(Object.keys(a)));
delete a.foo; out.push(String(sum(a, 30)));
const b = [1, 2, 3, 4]; b.tag = 'x'; b.foo = 1;
Object.defineProperty(b, 2, { get() { return 100; } });
out.push(sum(b, 400));
const h = [1, , 3]; h.foo = 1; Array.prototype[1] = 50;
out.push(sum(h, 300)); delete Array.prototype[1];
out.push(String(sum(h, 3)));
const sp = []; sp[1000] = 4; sp.foo = 2; let z = 0;
for (let i = 0; i < 1001; i++) z += (sp[i] | 0) + sp.foo; out.push(z, sp.length);
const f = Object.freeze(Object.assign([5, 6, 7], { foo: 1 })); out.push(sum(f, 300));
const pe = [1, 2, 3]; pe.foo = 3; Object.preventExtensions(pe); out.push(sum(pe, 300));
class A extends Array {} const sa = A.from([1, 2, 3]); sa.foo = 4; out.push(sum(sa, 300));
const pa = [1, 2, 3]; Object.setPrototypeOf(pa, Object.assign(Object.create(Array.prototype), { foo: 9 }));
out.push(sum(pa, 300)); pa.foo = 1; out.push(sum(pa, 300));
const objs = [{ foo: 1 }, Object.assign([0], { foo: 2 }), Object.assign([0, 1], { foo: 3, bar: 1 })];
let pm = 0; for (let i = 0; i < 600; i++) pm += objs[i % 3].foo; out.push(pm);
let dsum = 0; for (let i = 0; i < 200; i++) { const { foo, 1: one, length } = b; dsum += foo === undefined ? 0 : 1; dsum += one + length; }
out.push(dsum, b['tag'], b["2"]);
console.log(out.join('|'));
"#;
    same_everywhere(
        source,
        concat!(
            "5999|10999|1499|1999|[\"0\",\"1\",\"2\"]|NaN|11100|5700|NaN|2006|1001|2100|1500|",
            "1800|3300|900|1200|1400|x|100\n"
        ),
    );
}

/// The cells whose indices are not a plain array's: mapped and unmapped
/// `arguments` objects with a named property, one whose index is an
/// accessor, an array holding one; a boxed String with a named property,
/// and an array holding one.
#[test]
fn arguments_and_string_objects() {
    let source = r#"
const out = [];
function mapped(a, b) { arguments.q = 1; let r = 0; for (let i = 0; i < 300; i++) { r += arguments[0] + arguments.q; a = i & 3; } return r; }
function unmapped(a, b) { 'use strict'; arguments.q = 1; let r = 0; for (let i = 0; i < 300; i++) { r += arguments[0] + arguments.q; a = i & 3; } return r; }
function viaDefine(a) { Object.defineProperty(arguments, '0', { get() { return 7; } }); let r = 0; for (let i = 0; i < 100; i++) r += arguments[0]; return r; }
function holder() { const arr = [1, 2]; arr.args = arguments; let r = 0; for (let i = 0; i < 100; i++) r += arr[1] + arr.args[0]; return r; }
out.push(mapped(1, 2), unmapped(1, 2), viaDefine(1), holder(5));
const bs = new String("abc"); bs.k = 4; let bb = '';
for (let i = 0; i < 300; i++) bb = bs[i % 3] + bs.k + bs.length;
out.push(bb, Object.keys(bs).join());
const arr = ["p", "q"]; arr.s = new String("xy");
let w = ''; for (let i = 0; i < 300; i++) w = arr[i & 1] + arr.s[1] + arr.s.length; out.push(w);
console.log(out.join('|'));
"#;
    same_everywhere(source, "748|600|700|700|c43|0,1,2,k|qy2\n");
}

/// A named-property read site over fresh arrays each given the key, over
/// one array kept (its key rewritten, deleted, then an own accessor), over
/// arrays and objects mixed, over match results' `index` / `input` /
/// `groups`, and over an array whose prototype holds the key as a getter
/// until it owns the key.
#[test]
fn named_reads_across_receivers() {
    let source = r#"
const out = [];
function rk(r) { return r.k; }
let s = 0;
for (let i = 0; i < 2000; i++) { const r = [i]; r.k = i & 7; s += rk(r) + r[0]; }
out.push(s);
const keep = [1, 2]; keep.k = 3; s = 0;
for (let i = 0; i < 2000; i++) s += rk(keep);
keep.k = 4; for (let i = 0; i < 10; i++) s += rk(keep);
delete keep.k; s += String(rk(keep)).length;
Object.defineProperty(keep, 'k', { get() { return 100; } }); s += rk(keep);
out.push(s);
const mixed = [];
for (let i = 0; i < 300; i++) {
  const r = i % 3 === 0 ? { k: 1 } : i % 3 === 1 ? Object.assign([0], { k: 2 }) : Object.assign([0, 0], { j: 0, k: 3 });
  mixed.push(r);
}
s = 0; for (let n = 0; n < 5; n++) for (let i = 0; i < 300; i++) s += rk(mixed[i]);
out.push(s);
const re = /(\d)(?<x>\d)?/g, src = "1 23 4 56 ".repeat(200); let m, t = 0, g = 0;
while ((m = re.exec(src))) { t += m.index + m.input.length; if (m.groups.x !== undefined) g += +m.groups.x; }
out.push(t, g);
const proto = Object.create(Array.prototype); Object.defineProperty(proto, 'k', { get() { return 9; } });
const inh = [1]; Object.setPrototypeOf(inh, proto); s = 0;
for (let i = 0; i < 300; i++) s += rk(inh);
inh.k = 1; s += rk(inh); Object.defineProperty(inh, 'k', { value: 2 }); s += rk(inh);
out.push(s);
console.log(out.join('|'));
"#;
    same_everywhere(source, "2006000|6149|3000|2398800|1800|2711\n");
}

/// `d`-flag results, built in one step from the layouts kept for them, on
/// both the general `RegExpBuiltinExec` (a subclass instance) and the
/// pristine RegExp's: the keys in spec order, `indices` and its `groups`
/// writable, enumerable and configurable data properties, a
/// null-prototype `groups`; and a subclass's result without `d`.
#[test]
fn indices_results_keep_spec_order_and_attributes() {
    let source = r#"
const out = [];
class R extends RegExp {}
const rs = [new R("(?<w>a)(b)?", "dg"), /(?<w>a)(b)?/dg];
for (const r of rs) {
  const src = "xab a ab".repeat(30);
  let m, s = 0, last;
  while ((m = r.exec(src))) {
    s += m.indices[0][0] + m.indices[0][1] + (m.indices[2] ? m.indices[2][1] : 0) + m.indices.groups.w[0];
    last = m;
  }
  out.push(s, JSON.stringify(Object.keys(last)), JSON.stringify(Object.keys(last.indices)),
    JSON.stringify(Object.getOwnPropertyDescriptor(last, 'indices')),
    JSON.stringify(Object.getOwnPropertyDescriptor(last.indices, 'groups')), Object.getPrototypeOf(last.indices.groups));
}
const nd = new R("a(b)", "g").exec("zab");
out.push(JSON.stringify(Object.keys(nd)), nd.index, nd.input, String(nd.groups));
console.log(out.join('|'));
"#;
    let one = concat!(
        "39750|[\"0\",\"1\",\"2\",\"index\",\"input\",\"groups\",\"indices\"]|",
        "[\"0\",\"1\",\"2\",\"groups\"]|",
        "{\"value\":[[238,240],[238,239],[239,240]],\"writable\":true,\"enumerable\":true,\"configurable\":true}|",
        "{\"value\":{\"w\":[238,239]},\"writable\":true,\"enumerable\":true,\"configurable\":true}|"
    );
    same_everywhere(
        source,
        &format!("{one}|{one}|[\"0\",\"1\",\"index\",\"input\",\"groups\"]|1|zab|undefined\n"),
    );
}
