//! Built-in calls through their direct entries, over the CLI's tiers: each
//! program prints what node prints under the interpreter (`KATAAN_JIT=0`),
//! the default tiering, an eager JIT, and with frequent verified
//! collections. They exercise the `RegExp.prototype` methods selected by
//! their cells' entry codes (`nbexec::native_entry`) from every kind of
//! caller, the method-read memo of a plain RegExp (`RegexpRead`) and what
//! must leave it: a replaced, deleted or shadowing `exec` / `test`, a
//! RegExp given own properties or another prototype, a coercion that
//! patches the prototype while `test` runs, and a site that sees other
//! receivers; the other families' methods the host dispatches by the
//! static name their entry codes give, with the brand-check messages that
//! name them; and the `Date` methods it runs from their own arms.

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
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// Every `RegExp.prototype` method called directly, through `call` /
/// `apply` / `Reflect.apply`, and as a value read off the prototype, with
/// their brand checks; their names and lengths.
#[test]
fn regexp_methods_by_entry() {
    let source = r##"
const P = RegExp.prototype, out = [];
for (let i = 0; i < 40; i++) {
  const re = /b(c)/g;
  out.push(re.exec("abcbc").index, re.test("abcbc"), re.lastIndex, String(re), re.toString());
  out.push(P.exec.call(/c/, "abc").index, P.test.apply(/z/, ["abc"]), Reflect.apply(P.exec, /b/, ["ab"])[0]);
  out.push("a1b2".match(/\d/g).join(), [..."a1b2".matchAll(/\d/g)].length, "a1b2".replace(/\d/g, "#"), "a1b2".search(/\d/), "a1b2".split(/\d/).join("|"));
  out.push(P[Symbol.match].call(/\d/g, "x1y2").join(), P[Symbol.replace].call(/y/, "xyz", "_"), P[Symbol.search].call(/z/, "xyz"), P[Symbol.split].call(/y/, "xyz").join(), [...P[Symbol.matchAll].call(/./g, "ab")].length);
  const c = /a/; c.compile("b+", "g"); out.push(c.source, c.flags, c.test("abb"));
}
console.log(out.length, out.slice(0, 22).join(" "));
for (const m of ["exec", "test", "compile", "toString"]) console.log(m, P[m].name, P[m].length);
for (const s of ["match", "matchAll", "replace", "search", "split"]) console.log(P[Symbol[s]].name, P[Symbol[s]].length);
for (const f of [() => P.exec.call({}, "a"), () => P.test.call(1, "a"), () => P.toString.call("s"), () => P.compile.call({})]) {
  try { f(); console.log("no throw"); } catch (e) { console.log(e.constructor.name); }
}
"##;
    same_everywhere(
        source,
        "840 1 true 5 /b(c)/g /b(c)/g 2 false b 1,2 2 a#b# 1 a|b| 1,2 x_z 2 x,z 2 b+ g true 1\n\
         exec exec 1\ntest test 1\ncompile compile 2\ntoString toString 0\n\
         [Symbol.match] 1\n[Symbol.matchAll] 1\n[Symbol.replace] 2\n[Symbol.search] 1\n[Symbol.split] 2\n\
         TypeError\nTypeError\nTypeError\nTypeError\n",
    );
}

/// `exec` / `test` loops whose RegExp or prototype changes mid-loop: a
/// replaced and then restored `exec` (which `test` reads), a deleted one
/// (`test` falls back to the built-in), an own `test` / `exec` given to one
/// RegExp, a prototype swapped by `setPrototypeOf`, a subclass's own
/// `exec`, and a non-writable `lastIndex`.
#[test]
fn regexp_reads_see_every_change() {
    let source = r##"
const P = RegExp.prototype, exec0 = P.exec, test0 = P.test;
const re = /o/g, out = [];
let calls = 0;
for (let i = 0; i < 200; i++) {
  re.lastIndex = 0;
  if (i === 50) P.exec = function (s) { calls++; return exec0.call(this, s); };
  if (i === 80) P.exec = exec0;
  if (i === 100) delete P.exec;
  if (i === 120) P.exec = exec0;
  if (i === 140) P.test = function () { return "patched"; };
  if (i === 160) P.test = test0;
  out.push(re.test("foo"), typeof re.exec);
}
console.log(calls, out.filter(x => x === true).length, out.filter(x => x === "patched").length, out.filter(x => x === "undefined").length);
const a = /x/, b = /x/; let own = 0;
for (let i = 0; i < 100; i++) {
  if (i === 30) a.test = () => (own++, false);
  if (i === 60) b.exec = () => (own++, null);
  if (i === 70) delete a.test;
  out.length = 0;
  for (const r of [a, b]) out.push(r.test("x"), r.exec("x") === null);
}
console.log(own, out.join());
const c = /q/; let k = 0;
for (let i = 0; i < 100; i++) {
  if (i === 40) Object.setPrototypeOf(c, { exec: RegExp.prototype.exec, test() { return 7; } });
  if (i === 70) Object.setPrototypeOf(c, RegExp.prototype);
  k += c.test("q") === true ? 1 : c.test("q") === 7 ? 10 : 100;
}
console.log(k);
class R extends RegExp { exec(s) { return s === "hit" ? super.exec("q") : null; } }
const r = new R("q"); let t = 0;
for (let i = 0; i < 100; i++) t += r.test(i & 1 ? "hit" : "q") ? 1 : 0;
console.log(t);
const g = /w/g; Object.defineProperty(g, "lastIndex", { writable: false });
for (let i = 0; i < 3; i++) { try { g.exec("w"); console.log("no throw"); } catch (e) { console.log(e.constructor.name, g.lastIndex); } }
"##;
    same_everywhere(
        source,
        "30 180 20 20\n120 true,false,false,true\n370\n50\nTypeError 0\nTypeError 0\nTypeError 0\n",
    );
}

/// `test`'s argument is coerced before `RegExpExec` reads `exec`: a
/// `toString` that patches `RegExp.prototype.exec` is seen by that very
/// call, at a site whose earlier calls proved the built-in.
#[test]
fn test_coercion_patches_exec_first() {
    let source = r##"
const P = RegExp.prototype, exec0 = P.exec;
const re = /a/; let seen = 0, n = 0;
const arg = { toString() { P.exec = function (s) { seen++; return exec0.call(this, s); }; return "a"; } };
for (let i = 0; i < 300; i++) {
  if (i === 200) { n += re.test(arg) ? 1 : 0; P.exec = exec0; continue; }
  n += re.test(i % 3 ? "a" : "b") ? 1 : 0;
}
const f = re.test; let m = 0;
for (let i = 0; i < 100; i++) m += f.call(re, "a") ? 1 : 0;
console.log(seen, n, m);
"##;
    same_everywhere(source, "1 200 100\n");
}

/// Sites that see other receivers than a RegExp: objects with their own
/// `exec` / `test`, a RegExp from another context (whose methods are its
/// realm's), and a method of the other context called on this one's
/// RegExp.
#[test]
fn regexp_sites_with_other_receivers() {
    let source = r##"
const vm = require("vm");
const other = vm.runInNewContext("[/o/g, RegExp.prototype.exec, RegExp.prototype.test]");
const fake = { exec() { return { index: 9 }; }, test() { return "fake"; } };
const rs = [/o/g, fake, other[0]];
let s = 0, f = 0;
for (let i = 0; i < 300; i++) {
  const r = rs[i % 3];
  r.lastIndex = 0;
  const m = r.exec("foo");
  s += m ? m.index : -1;
  if (r.test("foo") === "fake") f++;
}
console.log(s, f, Object.getPrototypeOf(other[0]) === RegExp.prototype);
let t = 0, x = 0;
for (let i = 0; i < 200; i++) {
  const re = /o/;
  t += other[2].call(re, "foo") ? 1 : 0;
  x += other[1].call(re, "foo").index;
}
console.log(t, x);
"##;
    same_everywhere(source, "1100 100 false\n200 200\n");
}

/// The other families' methods the host dispatches by name, called through
/// the host (directly, by `call`, and on receivers of the wrong brand,
/// whose messages name the method): `String`, `Number`, `Boolean`,
/// `BigInt`, `Date`, `Set`, `Map`, `WeakMap`, `WeakSet`, `Array`,
/// `Function`, `Promise`, `Iterator` and `DataView` methods.
#[test]
fn host_methods_by_entry_name() {
    let source = r##"const out = [];
const kind = (f) => { try { return String(f()); } catch (e) { return e.constructor.name; } };
const tryIt = (f) => { try { return String(f()); } catch (e) { return e.constructor.name + ": " + e.message; } };
for (let i = 0; i < 30; i++) {
  out.length = 0;
  out.push("a".localeCompare("b"), String.prototype.at.call("xyz", -1), String.prototype.concat.call(1, 2), "ab".codePointAt(0));
  out.push(new Date(0).toISOString(), Date.prototype.getTime.call(new Date(5)), (255).toString(16), Number.prototype.toFixed.call(1.5, 2));
  out.push(Boolean.prototype.toString.call(true), (10n).toString(2), BigInt.prototype.valueOf.call(3n));
  out.push(new Set([1, 2]).has(2), Map.prototype.get.call(new Map([[1, "m"]]), 1), new WeakSet().has({}), WeakMap.prototype.has.call(new WeakMap(), {}));
  out.push([3, 1, 2].sort().join(), Array.prototype.join.call("abc", "-"), [1, [2, [3]]].flat(2).length, Array.prototype.includes.call({ length: 1, 0: "q" }, "q"));
  out.push(Math.max.call(null, 1, 3), Function.prototype.call.call(function () { return this; }, 7) == 7, typeof Promise.prototype.then.call(Promise.resolve(1), (x) => x));
  out.push([1, 2, 3].values().map((x) => x * 2).toArray().join(), new DataView(new ArrayBuffer(4)).getInt8(0));
  out.push(tryIt(() => Set.prototype.add.call({}, 1)), tryIt(() => Map.prototype.get.call([], 1)), tryIt(() => WeakMap.prototype.set.call(1, {}, 1)), tryIt(() => WeakSet.prototype.add.call(null, {})));
  out.push(tryIt(() => Number.prototype.toString.call("x")), tryIt(() => Boolean.prototype.valueOf.call(1)), tryIt(() => BigInt.prototype.toString.call(1)), tryIt(() => String.prototype.trim.call(null)));
  out.push(tryIt(() => Date.prototype.getDay.call({})), tryIt(() => Function.prototype.bind.call(1)), kind(() => Promise.prototype.then.call(1)), kind(() => Array.prototype.map.call(null, (x) => x)));
  out.push(kind(() => DataView.prototype.getInt8.call({}, 0)), tryIt(() => String.prototype.toString.call(1)));
}
console.log(out.join("\n"));
"##;
    same_everywhere(
        source,
        "-1\nz\n12\n97\n1970-01-01T00:00:00.000Z\n5\nff\n1.50\ntrue\n1010\n3\ntrue\nm\nfalse\nfalse\n1,2,3\na-b-c\n3\ntrue\n3\ntrue\nobject\n2,4,6\n0\nTypeError: Method Set.prototype.add called on incompatible receiver #<Object>\nTypeError: Method Map.prototype.get called on incompatible receiver [object Array]\nTypeError: Method WeakMap.prototype.set called on incompatible receiver 1\nTypeError: Method WeakSet.prototype.add called on incompatible receiver null\nTypeError: Number.prototype.toString requires that 'this' be a Number\nTypeError: Boolean.prototype.valueOf requires that 'this' be a Boolean\nTypeError: BigInt.prototype.toString requires that 'this' be a BigInt\nTypeError: String.prototype.trim called on null or undefined\nTypeError: this is not a Date object.\nTypeError: Bind must be called on a function\nTypeError\nTypeError\nTypeError\nTypeError: String.prototype.toString requires that 'this' be a String\n",
    );
}

/// `Date.prototype` methods the host runs from the Date methods on (by the
/// cell's entry code, `call_date_method`): on Dates with own properties (an
/// own `name` and `message` do not make `toString` an error's, an own
/// `toISOString` is the one `JSON.stringify` reaches), invalid Dates, and
/// receivers that are no Date.
#[test]
fn date_methods_from_the_date_arms() {
    let source = r##"
const P = Date.prototype, out = [];
for (let i = 0; i < 40; i++) {
  const d = new Date(Date.UTC(2020, i % 12, 1 + i, 3, 4, 5, 6));
  out.push(d.toISOString(), d.toUTCString(), d.getUTCDay(), d.valueOf(), d.getTime(), d.toJSON(), d.getYear() - d.getFullYear());
  const e = new Date(i * 1e9); e.name = "N"; e.message = "M"; out.push(String(e.toString() === e.toString()), e.toString().length > 0, P.toISOString.call(e));
  const f = new Date(0); f.name = "Nm"; f.message = "Msg"; out.push(f.toString() === new Date(0).toString(), f.toString().includes("Nm"));
  const g = new Date(5e11); g.toISOString = () => "own"; out.push(g.toISOString(), P.toISOString.call(g), JSON.stringify({ g }));
  out.push(d.setUTCHours(i), d.toISOString(), d[Symbol.toPrimitive]("number"), P.getUTCDate.call(d), new Date(NaN).getTime(), String(new Date(NaN)));
  for (const fn of [() => P.toISOString.call({}), () => new Date(NaN).toISOString(), () => P.getTime.call(1), () => P.valueOf.call(Object.create(P))]) {
    try { fn(); out.push("no throw"); } catch (x) { out.push(x.constructor.name); }
  }
}
let h = 0; const all = out.join("\n"); for (let i = 0; i < all.length; i++) h = (h * 31 + all.charCodeAt(i)) % 1000000007;
console.log(out.length, all.length, h);
console.log(out.slice(0, 26).join(" "));
"##;
    same_everywhere(
        source,
        "1000 12661 977488864\n2020-01-01T03:04:05.006Z Wed, 01 Jan 2020 03:04:05 GMT 3 1577847845006 1577847845006 2020-01-01T03:04:05.006Z -1900 true true 1970-01-01T00:00:00.000Z true false own 1985-11-05T00:53:20.000Z {\"g\":\"own\"} 1577837045006 2020-01-01T00:04:05.006Z 1577837045006 1 NaN Invalid Date TypeError RangeError TypeError TypeError 2020-02-02T03:04:05.006Z\n",
    );
}
