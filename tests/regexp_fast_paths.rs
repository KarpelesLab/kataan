//! RegExp builtins over the CLI's tiers: each program prints what node
//! prints, under the interpreter (`KATAAN_JIT=0`), the default tiering, an
//! eager JIT, and with frequent verified collections. They exercise the
//! one-step paths of `exec`, `matchAll`'s iterator and `match` on pristine
//! RegExps, and the cases that must leave them: `exec`, `lastIndex`,
//! `flags` and `Symbol.species` modified by the program.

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
        &[("KATAAN_RX_PREFIX", "0")][..],
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// `exec` loops over a global and a sticky RegExp, with `lastIndex` moved
/// mid-loop and the legacy match record read after; repeated `test`s of a
/// long non-ASCII subject; openings next to `^` under `m` and a lookbehind.
#[test]
fn exec_loops_and_openings() {
    let source = r#"
const s = "word ".repeat(40) + "w\u00e9rd word";
const re = /w(or)d/g; let m, n = 0; const idx = [];
for (let k = 0; k < 3; k++) {
  re.lastIndex = 0;
  while ((m = re.exec(s))) { n += m[1].length; if (m.index === 25) re.lastIndex = 61; idx.push(m.index); }
}
console.log(n, idx.length, idx.slice(0, 8).join(','), re.lastIndex, RegExp.lastMatch, RegExp.$1);
const y = /wor/y; y.lastIndex = 5; console.log(y.exec(s).index, y.lastIndex, y.exec(s), y.lastIndex);
const t = /ab[cg]x/i; const big = "abd abe abf ".repeat(2000) + "ABGX" + "\u00e9";
let c = 0; for (let i = 0; i < 50; i++) if (t.test(big)) c++; console.log(c, big.search(t), /^ab[cg]x/m.test("zz\nabcx"), /(?<= )ab[cg]/.exec(" xabc abg").index);
"#;
    same_everywhere(
        source,
        "204 102 0,5,10,15,20,25,65,70 0 word or\n5 8 null 0\n50 24000 true 6\n",
    );
}

/// `matchAll` driven by `for-of`, spread, destructuring, `Array.from` and
/// `next()` by hand: empty matches advancing by code point under `u`, the
/// iterator results' own keys, and the non-global `TypeError`.
#[test]
fn match_all_steps() {
    let source = r#"
const s = "ab12cd34ef56gh";
const out = [];
for (let k = 0; k < 30; k++) {
  for (const m of s.matchAll(/([a-z]+)(\d*)/g)) out.push(m.index + m[1] + m[2]);
}
console.log(out.length, out.slice(0, 5).join(' '));
let k = 0; for (const x of ("word ".repeat(300)).matchAll(/(\w)\w*/g)) k += x.index & 1;
console.log(k);
console.log([..."\u{1F600}a\u{1F600}".matchAll(/(?:)/gu)].map(m => m.index).join(','));
console.log([..."abc".matchAll(/(?:)/g)].map(m => m.index).join(','));
const it = "a1b2".matchAll(/\d/g);
console.log(JSON.stringify(it.next()), Object.keys(it.next()).join(), JSON.stringify(it.next()), JSON.stringify(it.next()));
try { "aaa".matchAll(/a/); } catch (e) { console.log(e.constructor.name); }
const [p, q] = "x1y2z3".matchAll(/\d/g); console.log(p[0], q[0], Array.from("x1y2".matchAll(/[a-z]/g), m => m[0]).join(''));
"#;
    same_everywhere(
        source,
        "120 0ab12 4cd34 8ef56 12gh 0ab12\n150\n0,2,3,5\n0,1,2,3\n{\"value\":[\"1\"],\"done\":false} value,done {\"done\":true} {\"done\":true}\nTypeError\n1 2 xy\n",
    );
}

/// `RegExp.prototype.exec` replaced between two steps of a `matchAll`
/// iteration, then restored: each step calls whichever `exec` is current.
#[test]
fn match_all_sees_exec_replaced_mid_iteration() {
    let source = r#"
// RegExp.prototype.exec replaced mid-iteration.
const s = "ab12cd34ef56";
const orig = RegExp.prototype.exec;
const out = [];
for (const m of s.matchAll(/[a-z]+/g)) {
  out.push(m[0] + '@' + m.index);
  if (out.length === 1) RegExp.prototype.exec = function (str) { const r = orig.call(this, str); if (r) r[0] = r[0].toUpperCase(); return r; };
  if (out.length === 2) RegExp.prototype.exec = orig;
}
console.log(out.join(' '));
"#;
    same_everywhere(source, "ab@0 CD@4 ef@8\n");
}

/// `matchAll` builds its matcher through `Symbol.species` (a subclass's,
/// an own `constructor`'s) with the `flags` it reads (an own `flags`), and
/// copies `lastIndex` without sharing it afterwards.
#[test]
fn match_all_honours_species_flags_and_last_index() {
    let source = r#"
// Symbol.species and flags overrides choose the matcher.
class R extends RegExp { static get [Symbol.species]() { return function (src, flags) { const r = new RegExp("\\d", flags); return r; }; } }
console.log([..."a1b2".matchAll(new R("[a-z]", "g"))].map(m => m[0]).join(''));
const re = /[a-z]/g; Object.defineProperty(re, "flags", { value: "gi" });
console.log([..."aB1c".matchAll(re)].map(m => m[0]).join(''));
const re2 = /./g; re2.lastIndex = 2; const it2 = "abcd".matchAll(re2); re2.lastIndex = 0;
console.log([...it2].map(m => m[0]).join(''), re2.lastIndex);
const re3 = /a/g; re3.constructor = { [Symbol.species]: function () { const r = /b/g; r.exec = function () { return null; }; return r; } };
console.log([..."aab".matchAll(re3)].length);
"#;
    same_everywhere(source, "12\naBc\ncd 0\n0\n");
}

/// A user `exec` returning objects with a non-string `0` (the empty-match
/// bump), an own `exec`, a non-writable and a string `lastIndex`, and
/// `match` of literal patterns (every match the same text).
#[test]
fn exec_results_from_user_code_and_literal_matches() {
    let source = r#"
// exec returning custom objects through the iterator; empty-match bump.
const orig = RegExp.prototype.exec;
let n = 0;
RegExp.prototype.exec = function (str) { if (n++ > 3) return null; this.lastIndex = 1; return { 0: { toString() { return ""; } }, index: n }; };
const got = [];
for (const m of "abc".matchAll(/z/g)) got.push(m.index);
RegExp.prototype.exec = orig;
console.log(got.join(','));
const re = /b/g; re.exec = function (s) { return orig.call(this, s); };
let m, c = 0; while ((m = re.exec("abab"))) c += m.index; console.log(c);
const ro = /a/g; Object.defineProperty(ro, "lastIndex", { writable: false, value: 0 });
try { ro.exec("aa"); console.log("no"); } catch (e) { console.log(e.constructor.name); }
const li = /a/g; li.lastIndex = "1"; console.log(li.exec("aaa").index, li.lastIndex);
console.log("aBc abc ABC".match(/abc/gi).join(), "abfabf".match(/abf/g).length, JSON.stringify("xyz".match(/q/g)));
const lit = "abd abe abf ".repeat(50).match(/abf/g); console.log(lit.length, lit[0] === lit[49], lit[3]);
console.log("w\u00e9rd w\u00e9rd".match(/w\u00e9rd/g).join('|'));
"#;
    same_everywhere(
        source,
        "1,2,3,4\n4\nTypeError\n1 2\naBc,abc,ABC 2 null\n50 true abf\nw\u{e9}rd|w\u{e9}rd\n",
    );
}

/// Under `u`, a lookbehind literal that ends the subject: the next candidate
/// is the subject's end (whose character-boundary check used to read one
/// past the subject and abort the process from compiled code).
#[test]
fn lookbehind_literal_ending_the_subject() {
    let source = r#"
console.log([..."xaa".matchAll(/(?<=a)[^a]*/gu)].map(m => m.index + ':' + m[0].length).join(' '));
console.log(JSON.stringify("1aa\uDE00gaa".replace(/(?<=a)[^a]*/gu, '<$&>')), /(?<=ab)c?/u.exec("zab").index, "ab".split(/(?<=b)/u).length);
const y = /(?<=a)x?/uy; y.lastIndex = 2; console.log(y.exec("aa").index, y.lastIndex);
"#;
    same_everywhere(source, "2:0 3:0\n\"1a<>a<\\ude00g>a<>a<>\" 3 1\n2 2\n");
}

/// The legacy static match record (`RegExp.$1`, `lastMatch`, `lastParen`,
/// the contexts, `input` and its override) after the one-step `exec` /
/// `test` (which hand their spans to the record in place) and every other
/// matcher: global, sticky and failing matches, groups that did not
/// participate, more than nine groups, ASCII and non-ASCII subjects.
#[test]
fn legacy_statics_after_one_step_matches() {
    let source = r#"
const st = () => [RegExp.$1, RegExp.$2, RegExp.$9, RegExp.lastMatch, RegExp["$&"], RegExp.lastParen, RegExp["$+"], RegExp.leftContext, RegExp.rightContext, RegExp.input, RegExp.$_].join("|");
const out = [];
for (let i = 0; i < 30; i++) {
  const s = "ab word wxrd wo\u00e9rd " + i;
  const re = /w(o|x)(r)?d/g;
  let m, k = 0;
  while ((m = re.exec(s))) k += m[1].length;
  out.push(k, st());
  /w(or)d/.test("a word b"); out.push(st());
  /zz(q)/.test("nothing"); out.push(st());
  RegExp.input = "set" + i; out.push(st());
  /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)?/.exec("xabcdefghijy"); out.push(st());
  /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)/.exec("xabcdefghijky"); out.push(st());
  for (const x of "w1 w22 w333".matchAll(/w(\d)(\d)?/g)) out.push(x.index, st());
  "q9 q8".replace(/q(\d)/g, "_"); out.push(st());
  "u-v-w".split(/(-)/); out.push(st());
  "e\u00e9e".match(/(\u00e9)/); out.push(st());
  const y = /o(r)/y; y.lastIndex = 3; out.push(y.test("a word"), y.lastIndex, st()); y.lastIndex = 1; out.push(y.test("a word"), y.lastIndex, st());
  const g = /(o)/g; out.push(g.test("foo"), g.lastIndex, g.test("foo"), g.lastIndex, g.test("foo"), g.lastIndex, st());
}
let h = 0; const all = out.join("\n"); for (let i = 0; i < all.length; i++) h = (h * 31 + all.charCodeAt(i)) % 1000000007;
console.log(out.length, all.length, h);
console.log(out.slice(0, 30).join("\n"));
"#;
    same_everywhere(
        source,
        "870 21189 211623608\n2\nx|r||wxrd|wxrd|r|r|ab word | wo\u{e9}rd 0|ab word wxrd wo\u{e9}rd 0|ab word wxrd wo\u{e9}rd 0\nor|||word|word|or|or|a | b|a word b|a word b\nor|||word|word|or|or|a | b|a word b|a word b\nor|||word|word|or|or|a | b|set0|set0\na|b|i|abcdefghij|abcdefghij|||x|y|xabcdefghijy|xabcdefghijy\na|b|i|abcdefghijk|abcdefghijk|k|k|x|y|xabcdefghijky|xabcdefghijky\n0\n1|||w1|w1|||| w22 w333|w1 w22 w333|w1 w22 w333\n3\n2|2||w22|w22|2|2|w1 | w333|w1 w22 w333|w1 w22 w333\n7\n3|3||w33|w33|3|3|w1 w22 |3|w1 w22 w333|w1 w22 w333\n8|||q8|q8|8|8|q9 ||q9 q8|q9 q8\n-|||-|-|-|-|u-v|w|u-v-w|u-v-w\n\u{e9}|||\u{e9}|\u{e9}|\u{e9}|\u{e9}|e|e|e\u{e9}e|e\u{e9}e\ntrue\n5\nr|||or|or|r|r|a w|d|a word|a word\nfalse\n0\nr|||or|or|r|r|a w|d|a word|a word\ntrue\n2\ntrue\n3\nfalse\n0\no|||o|o|o|o|fo||foo|foo\n2\n",
    );
}

/// `matchAll` iterators stepped by `for-of` through the host's direct step
/// of a RegExp String Iterator: one given an own property, another realm's,
/// one whose prototype `next` is replaced for a loop, `exec` replaced while
/// a loop runs, a loop left by `break` and resumed by hand, and empty
/// matches under `u`.
#[test]
fn match_all_steps_by_the_host() {
    let source = r#"
const vm = require("vm");
const out = [];
const s = "a1 b22 c333 d4444";
for (let r = 0; r < 25; r++) {
  let k = "";
  for (const m of s.matchAll(/([a-z])(\d+)/g)) k += m[1] + m[2].length + m.index;
  out.push(k);
  // An iterator whose own state object gained a property: still iterates.
  const it = s.matchAll(/\d+/g); it.extra = r; let n = 0; for (const m of it) n += m[0].length; out.push(n);
  // A next of another realm's iterator, stepped here.
  const other = vm.runInNewContext("'x1y2z3'.matchAll(/[a-z](\\d)/g)");
  let o = ""; for (const m of other) o += m[1] + (m instanceof Array) + ","; out.push(o);
  // The prototype's next replaced (and restored) between loops.
  const P = Object.getPrototypeOf("".matchAll(/a/g));
  const orig = P.next;
  if (r === 7) P.next = function () { const v = orig.call(this); if (!v.done) v.value = ["<" + v.value[0] + ">"]; return v; };
  let q = ""; for (const m of "p5q6".matchAll(/\d/g)) q += m[0]; out.push(q);
  if (r === 7) P.next = orig;
  // exec swapped while a loop runs.
  const oexec = RegExp.prototype.exec;
  let t = "", i = 0;
  for (const m of "aaaa".matchAll(/a/g)) { t += m.index; if (++i === 2 && r % 2) RegExp.prototype.exec = function (x) { const v = oexec.call(this, x); if (v) v.index = 9; return v; }; }
  RegExp.prototype.exec = oexec; out.push(t);
  // break and return mid-iteration, then resume by hand.
  const it2 = "m1m2m3".matchAll(/m(\d)/g); for (const m of it2) { out.push(m[1]); break; } out.push(JSON.stringify(it2.next()));
  // Empty matches under u.
  out.push([..."\u{1F600}b".matchAll(/(?:)/gu)].map(m => m.index).join());
  out.push(RegExp.$1, RegExp.lastMatch);
}
let h = 0; const all = out.join("\n"); for (let i = 0; i < all.length; i++) h = (h * 31 + all.charCodeAt(i)) % 1000000007;
console.log(out.length, all.length, h);
console.log(out.slice(0, 13).join("\n"));
"#;
    same_everywhere(
        source,
        "250 2278 57676115\na10b23c37d412\n10\n1false,2false,3false,\n56\n0123\n1\n{\"value\":[\"m2\",\"2\"],\"done\":false}\n0,2,3\n\n\na10b23c37d412\n10\n1false,2false,3false,\n",
    );
}
