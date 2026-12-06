//! Regression tests for divergences found by differential testing: small
//! deterministic programs whose results were compared against an independent
//! engine and the spec. Each test pins the spec-mandated result.
use super::*;
use crate::parser::Parser;

/// Runs `src` and renders the program's final value.
fn run(src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    interp.realm().to_display_string(value)
}

/// `continue` must reach the innermost enclosing *loop*, past any `switch`
/// or labeled block in between, and `continue L` must reach loop `L` even
/// when a `switch` encloses that loop (the compiler's continue-target stack
/// was not parallel to its break-target stack, so the label resolved to the
/// wrong loop, and a `continue` in a labeled block was dropped, looping
/// forever). A label chain `A: B: for` names the loop with both labels.
#[test]
fn continue_targets_past_switch_and_labeled_blocks() {
    let src = r#"
        var r = [];
        switch (1) { case 1:
            L1: for (var i = 0; i < 2; i++) {
                for (var j = 0; j < 3; j++) { r.push(i + ":" + j); if (j === 0) continue L1; r.push("x"); }
                r.push("after");
            }
        }
        function g() {
            var r = [];
            L0: for (var k = 0; k < 2; k++) {
                switch (k) { case 0: case 1:
                    for (var j = 0; j < 3; j++) { r.push(k + ":" + j); if (j === 1) continue L0; }
                    r.push("after");
                }
            }
            return r.join();
        }
        function h() {
            var r = [];
            for (var i = 0; i < 3; i++) { B: { r.push(i); if (i < 2) continue; r.push("b"); } r.push("e" + i); }
            for (var i = 0; i < 3; i++) { switch (i) { case 0: continue; case 1: r.push("one"); } r.push("e" + i); }
            return r.join();
        }
        function n() {
            var r = [];
            A: B: for (var i = 0; i < 3; i++) {
                for (var j = 0; j < 3; j++) { if (j == 1) continue A; if (i == 2) break B; r.push(i + "" + j); }
                r.push("no");
            }
            return r.join();
        }
        r.join() + "|" + g() + "|" + h() + "|" + n()
    "#;
    assert_eq!(
        run(src),
        "0:0,1:0|0:0,0:1,1:0,1:1|0,1,2,b,e2,one,e1,e2|00,10"
    );
}

/// Number→String rounding. `ToString` picks the shortest round-tripping
/// digits and, between two equally short candidates equally close to the
/// value, the even one; `toPrecision`/`toExponential` round an exact tie up
/// (and a carry adds a decade: `9.99` to 2 digits is `10`); a radix other
/// than 10 gives the shortest numeral that reads back exactly (it truncated
/// fractions to 20 digits and saturated integer parts at 2^64).
#[test]
fn number_to_string_rounding() {
    let src = r#"
        [String(2 ** -25), String(-1482983220584872.25), (2 ** -25).toExponential(),
         (2 ** -25).toPrecision(17), (8.225e18).toPrecision(3), (2.5e17).toPrecision(1),
         (9.99).toPrecision(2), (99.99).toPrecision(1), (0).toPrecision(3), (-1.5).toPrecision(1),
         (1.25).toExponential(1), (0).toExponential(2), (123.456).toPrecision(5),
         (1e-10).toString(2).length, (2 ** 70 + 2 ** 20).toString(2).slice(-21),
         (255.5).toString(16), (1e21).toString(36), (0.1).toString(3),
         (1.550650161452515e-266).toString(21).length].join(" ")
    "#;
    assert_eq!(
        run(src),
        "2.9802322387695312e-8 -1482983220584872.2 2.9802322387695312e-8 \
         2.9802322387695313e-8 8.23e+18 3e+17 10 1e+2 0.00 -2 1.3e+0 0.00e+0 123.46 \
         88 100000000000000000000 ff.8 5v1j4f4ds7a000 0.0022002200220022002200220022002201 215"
    );
}

/// IsIntegralNumber is `n % 1 == 0`. An `i64` round-trip cast saturates
/// past 2^63, so `Number.isInteger(1e20)` was false (and `Atomics.pause`
/// rejected it; RegExp `@@split`'s ToUint32(limit) truncated past 2^63).
#[test]
fn integral_number_predicates_beyond_i64() {
    let src = r#"
        var p; try { Atomics.pause(1e20); p = "ok"; } catch (e) { p = e.name; }
        [Number.isInteger(1e20), Number.isInteger(-1e300), Number.isInteger(2 ** 60),
         Number.isInteger(1.5), Number.isSafeInteger(1e20), Number.isSafeInteger(2 ** 53 - 1),
         p, "a,b,c".split(/,/, 2 ** 64 + 2 ** 12).length].join()
    "#;
    assert_eq!(run(src), "true,true,true,false,false,true,ok,3");
}

/// A strict-mode write that would add an index to a non-extensible array
/// (past its end, or into a hole) throws a TypeError; the dense element store
/// used to grow or fill it silently (only seal/freeze were caught). Sloppy
/// mode drops the write. Hot loops (JIT tiers) behave the same.
#[test]
fn strict_index_add_on_non_extensible_array_throws() {
    let src = r#"
        "use strict";
        function t(f) { try { f(); return "ok"; } catch (e) { return e.name; } }
        var r = [
            t(() => { var a = [1, 2]; Object.preventExtensions(a); a[2] = 0; }),
            t(() => { var a = [1, 2]; Object.preventExtensions(a); a[5] = 0; }),
            t(() => { var a = [1, , 3]; Object.preventExtensions(a); a[1] = 0; }),
            t(() => { var a = [1, 2]; Object.preventExtensions(a); a[0] = 9; }),
            t(() => { var a = [1, 2]; Object.preventExtensions(a); a["2"] = 0; }),
        ];
        function hot() {
            var a = [1, 2]; Object.preventExtensions(a); var c = 0;
            for (var i = 0; i < 2000; i++) { try { a[2 + (i % 3)] = i; } catch (e) { c++; } }
            return c + ":" + a.length;
        }
        var sloppy = Function("var a = [1, , 3]; Object.preventExtensions(a); a[1] = 1; a[4] = 1;"
            + " return a.length + ':' + (1 in a);")();
        r.join() + "|" + hot() + "|" + sloppy
    "#;
    assert_eq!(
        run(src),
        "TypeError,TypeError,TypeError,ok,TypeError|2000:2|3:false"
    );
}

/// Lone surrogates survive string builtins, and halves meeting at a seam
/// join into one code point. `replace`/`replaceAll` with a string pattern,
/// the host `join` (`Array.prototype.toString`), `String(v)`, `String.raw`,
/// `Error` messages and `Error.prototype.toString` went through Rust
/// `String`s and folded each lone half to U+FFFD; `padStart`/`padEnd` and
/// RegExp `@@replace` concatenated without pairing (`[...s].length` was 2).
#[test]
fn lone_surrogates_survive_string_builtins() {
    let src = r#"
        var h = "\uD800", l = "\uDC00", q = h + "x" + l;
        var hex = s => [...s].map(c => c.codePointAt(0).toString(16)).join(".");
        [q.replaceAll("b", "$&"), q.replace("x", "[$&]"), q.replaceAll("x", () => h),
         "\u{10000}".replace(l, "y"), q.replace(/x/g, "$`"), q.replace(/x/, h + "$'"),
         [q].toString(), String([h, [h]]), String.raw({raw: [h, l]}, ""), new Error(h).message,
         String(new Error(h)), h.padEnd(2, l), l.padStart(2, h)].map(hex).join(" ")
    "#;
    assert_eq!(
        run(src),
        "d800.78.dc00 d800.5b.78.5d.dc00 d800.10000 d800.79 d800.10000 d800.10000.dc00 \
         d800.78.dc00 d800.2c.d800 10000 d800 45.72.72.6f.72.3a.20.d800 10000 10000"
    );
}

/// `Array.prototype.join` pairs a lone high and a lone low surrogate meeting
/// at a seam (element/element, element/separator) into one code point.
#[test]
fn join_pairs_surrogate_halves_at_seams() {
    let src = r#"
        var h = "\uD800", l = "\uDC00";
        var hex = s => [...s].map(c => c.codePointAt(0).toString(16)).join(".");
        [[h, l].join(""), [h, l].join(h), [h + "a", l].join(h), [1, l].join(h),
         [{toString() { return l; }}].join(h), new Int8Array(2).join(h)].map(hex).join(" ")
    "#;
    assert_eq!(
        run(src),
        "10000 d800.10000 d800.61.10000 31.10000 dc00 30.d800.30"
    );
}

/// A RegExp `searchValue` whose `@@replace` is undefined is a string pattern:
/// ToString runs its (possibly user) `toString`, so `/./iyg` searches for
/// `"/./giy"` (the canonical flags order), not for its literal source text.
#[test]
fn replace_tostrings_a_regexp_pattern_without_replace() {
    let src = r#"
        var r = /./iyg, r2 = /x/g;
        Object.defineProperty(r, Symbol.replace, { value: undefined });
        Object.defineProperty(r2, Symbol.replace, { value: undefined });
        r2.toString = function () { return "Q"; };
        ["a /./giy /./iyg a".replaceAll(r, "z"), "aQb".replace(r2, "z")].join("|")
    "#;
    assert_eq!(run(src), "a z /./iyg a|azb");
}

/// The default `sort` comparator orders by UTF-16 code unit: an astral
/// character (surrogate units 0xD800..) sorts before U+E000..U+FFFF, and lone
/// surrogates keep their own order instead of all folding to U+FFFD.
#[test]
fn default_sort_orders_by_utf16_code_unit() {
    let src = r#"
        var hex = a => a.map(s => String(s).codePointAt(0).toString(16)).join(",");
        [hex(["￿", "\u{10000}"].sort()), hex(["\uDC00", "\uD800", "a"].sort()),
         hex(["￿", "\u{10000}", {toString() { return ""; }}].toSorted()),
         hex(["\uDC00", "\uD800", 1].sort())].join(" ")
    "#;
    assert_eq!(
        run(src),
        "10000,ffff 61,d800,dc00 10000,e000,ffff 31,d800,dc00"
    );
}

/// A global `let`/`const`/`class` is not a property of the global object, so
/// `globalThis.name = v` creates a separate property and leaves the binding
/// alone (the write-side mirror applied to every global binding).
#[test]
fn global_object_write_leaves_lexical_binding() {
    let src = r#"
        let w = 1; const c = 2; class K {}
        function rw() { return w; }
        for (var i = 0; i < 3; i++) rw();
        globalThis.w = 5; globalThis.c = 7; globalThis.K = 3;
        var v = 1; globalThis.v = 9;
        [w, globalThis.w, c, globalThis.c, typeof K, globalThis.K, rw(), v].join()
    "#;
    assert_eq!(run(src), "1,5,2,7,function,3,1,9");
}

/// `delete globalThis.x` of a configurable global property (an indirect-eval
/// `var`, an implicit global) also removes its binding mirror: the bare name
/// is unresolvable afterwards, in code compiled before the delete as well.
#[test]
fn delete_global_object_property_drops_binding() {
    let src = r#"
        (0, eval)("var ev = 1"); (0, eval)("var ev2 = 2");
        function rd(f) { try { return f(); } catch (e) { return e.name; } }
        function r2() { return ev2; }
        for (var i = 0; i < 5; i++) rd(r2);
        var a = delete globalThis.ev, b = Reflect.deleteProperty(globalThis, "ev2");
        var vv = 1;
        [a, b, typeof ev, rd(() => ev), rd(r2), "ev" in globalThis, delete globalThis.vv, vv].join()
    "#;
    assert_eq!(
        run(src),
        "true,true,undefined,ReferenceError,ReferenceError,false,false,1"
    );
}

/// A bare assignment to a name the global object holds as an own accessor
/// runs its setter, in sloppy code and in a function, rather than dropping
/// the write (a script with a function declaration took that path).
#[test]
fn sloppy_write_to_global_accessor_calls_setter() {
    let src = r#"
        var log = [];
        Object.defineProperty(globalThis, "acc", {
            set(v) { log.push("set" + v); }, get() { log.push("get"); return 42; },
            configurable: true });
        acc = 3;
        function wr() { acc = 4; }
        wr();
        Object.defineProperty(globalThis, "ro", { get() { return 1; }, configurable: true });
        var t = (function () { "use strict"; try { ro = 2; return "no"; } catch (e) { return e.name; } })();
        ro = 3;
        [log.join(), acc, t, ro].join("|")
    "#;
    assert_eq!(run(src), "set3,set4|42|TypeError|1");
}

/// A built-in converts only the arguments its algorithm reads: an argument
/// past `Math.abs`'s one parameter (or `Date.UTC`'s and `new Date`'s seven) is not
/// ToNumber'd, so a Symbol there is no TypeError and a `valueOf` there does
/// not run; `padStart`/`padEnd` on a string already long enough never
/// ToString the fill string.
#[test]
fn builtins_coerce_only_the_arguments_they_read() {
    let src = r#"
        var log = [], o = { valueOf() { log.push("v"); return 1; }, toString() { log.push("s"); return "-"; } };
        var s = Symbol("s");
        var r = [Math.abs(-2, s), Math.clz32(1, s), Math.pow(2, 3, s), Math.atan2(0, 1, s),
                 Math.imul(3, 4, s), Date.UTC(1970, 0, 1, 0, 0, 0, 5, s),
                 "abc".padStart(2, o), "abc".padEnd(3, o), "ab".padEnd(4, o),
                 new Date(1970, 0, 1, 0, 0, 0, 7, s).getTime()];
        r.join() + "|" + log.join() + "|" + Math.hypot(3, 4, o)
    "#;
    assert_eq!(
        run(src),
        "2,31,8,0,12,5,abc,abc,ab--,7|s|5.0990195135927845"
    );
}

/// A Proxy's internal methods are each called exactly as the algorithm says:
/// `Object.hasOwn(proxy, k)` asks its `getOwnPropertyDescriptor` trap (it
/// was false for every proxy), `Object.seal` defines `{configurable: false}`
/// per key without reading descriptors (only `freeze` reads them), and
/// `bind` asks a proxy target's `getPrototypeOf` trap for the bound
/// function's prototype.
#[test]
fn proxy_traps_for_has_own_seal_and_bind() {
    let src = r#"
        var log = [];
        function P(t) {
            return new Proxy(t, {
                getOwnPropertyDescriptor(t, k) { log.push("gopd:" + k); return Reflect.getOwnPropertyDescriptor(t, k); },
                defineProperty(t, k, d) { log.push("def:" + k); return Reflect.defineProperty(t, k, d); },
                getPrototypeOf(t) { log.push("gpo"); return Reflect.getPrototypeOf(t); },
            });
        }
        var r = [Object.hasOwn(P({ a: 1 }), "a"), Object.hasOwn(P({}), "a")];
        r.push(log.splice(0).join());
        Object.seal(P({ a: 1 }));
        r.push(log.splice(0).join());
        Object.freeze(P({ a: 1 }));
        r.push(log.splice(0).join());
        var g = P(function f(x) {}).bind(null);
        r.push(log.splice(0).join(), g.name, Object.getPrototypeOf(g) === Function.prototype);
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "true|false|gopd:a,gopd:a|def:a|gopd:a,def:a|gpo,gopd:length|bound f|true"
    );
}

/// `Array.prototype` methods over a generic array-like read what their
/// algorithm reads, in order: the callback methods read `length` once (it was
/// read twice), `at`/`with` read only the indices they name (not every index),
/// and `copyWithin` interleaves each `Has`/`Get` with its `Set` (it read the
/// whole source range first, which also matters when the ranges overlap).
#[test]
fn array_generic_methods_read_only_what_they_name() {
    let src = r#"
        var log = [];
        function P(t) {
            return new Proxy(t, {
                get(t, k, r) { log.push("get:" + String(k)); return Reflect.get(t, k, r); },
                set(t, k, v, r) { log.push("set:" + String(k)); return Reflect.set(t, k, v, r); },
                has(t, k) { log.push("has:" + String(k)); return Reflect.has(t, k); },
            });
        }
        var r = [];
        Array.prototype.forEach.call(P({ length: 1, 0: 1 }), function () {});
        r.push(log.splice(0).join());
        var n = 0;
        Array.prototype.some.call({ get length() { n++; return 0; } }, function () {});
        r.push(n);
        r.push(Array.prototype.at.call(P([1, 2, 3]), -1), log.splice(0).join());
        r.push(Array.prototype.with.call(P([1, 2]), 0, 5).join(), log.splice(0).join());
        Array.prototype.copyWithin.call(P({ length: 3, 0: "a", 1: "b", 2: "c" }), 0, 1);
        r.push(log.splice(0).filter(function (e) { return e.indexOf("set:") == 0 || e.indexOf("has:") == 0; }).join());
        var o = { length: 4, 0: "a", 1: "b", 2: "c", 3: "d" };
        Array.prototype.copyWithin.call(o, 1, 0, 3);
        r.push(Array.prototype.join.call(o, ""));
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "get:length,has:0,get:0|1|3|get:length,get:2|5,2|get:length,get:1\
         |has:1,set:0,has:2,set:1|aabc"
    );
}

/// `for-in` walks the whole prototype chain: a Proxy on it is asked through
/// its traps (`getPrototypeOf` included, so what it inherits is enumerated),
/// and an array, String or typed-array *prototype* contributes its index keys
/// (they were dropped: `for (k in Object.create([7, 8]))` enumerated nothing).
#[test]
fn for_in_walks_proxies_and_indexed_prototypes() {
    let src = r#"
        function keys(o) { var r = []; for (var k in o) r.push(k); return r.join(); }
        var proto = { inh: 1 };
        var log = [];
        var p = new Proxy({ a: 1 }, { getPrototypeOf(t) { log.push("gpo"); return proto; } });
        var a = [1, 2]; a.q = 1; var o2 = Object.create(a); o2[5] = 1;
        var s = Object.create(new String("ab")); s.x = 1;
        [keys(p), log.length > 0, keys(Object.create([7, 8])), keys(o2), keys(s),
         keys(Object.create(new Uint8Array(2))), keys(new Proxy([1, 2], {})),
         keys(Object.create(new Proxy([5], {})))].join("|")
    "#;
    assert_eq!(run(src), "a,inh|true|0,1|5,0,1,q|x,0,1|0,1|0,1|0");
}

/// An Error instance has no own `name`: engine-thrown and constructed errors
/// alike inherit it from their prototype, so reassigning
/// `TypeError.prototype.name` renames them and `getOwnPropertyNames` lists
/// only `message` (every error carried an own `name` data property).
#[test]
fn error_instances_inherit_their_name() {
    let src = r#"
        var e = new TypeError("m"), r = [];
        r.push(Object.hasOwn(e, "name"), Object.getOwnPropertyNames(e).join(), e.name, String(e));
        try { null.x; } catch (t) { r.push(Object.hasOwn(t, "name"), t.name); }
        class MyErr extends RangeError {}
        r.push(Object.hasOwn(new MyErr(), "name"), new MyErr("q").toString());
        TypeError.prototype.name = "TE";
        try { undefined.y; } catch (t) { r.push(t.name); }
        r.push(new TypeError("z").toString());
        TypeError.prototype.name = "TypeError";
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "false|message|TypeError|TypeError: m|false|TypeError|false|RangeError: q|TE|TE: z"
    );
}

/// ToInt32 / ToUint32 / ToUint16 are modular for every finite Number: a
/// magnitude past 2^63 (`1e100`, `2**64 + 20480`) wraps rather than saturating
/// (an `as i64` cast) in `Math.clz32`, `Math.imul`, DataView setters,
/// `String.fromCharCode`, the `split` limit and integer typed-array stores.
#[test]
fn integer_conversions_wrap_past_two_to_the_63() {
    let src = r#"
        // X is exactly 2^64 + 20480: its low 32 bits are 20480.
        var X = 2 ** 64 + 4096 * 5, dv = new DataView(new ArrayBuffer(4)), r = [];
        dv.setInt32(0, 1e100); r.push(dv.getInt32(0));
        dv.setUint16(0, X); r.push(dv.getUint16(0));
        dv.setInt8(0, -1e100); r.push(dv.getInt8(0));
        r.push(Math.clz32(1e100), Math.clz32(X), Math.imul(X, 5),
               String.fromCharCode(1e100, X).length, String.fromCharCode(X).charCodeAt(0),
               "a,b,c".split(",", X).length, new Int32Array([1e100])[0], new Uint16Array([X])[0]);
        r.join()
    "#;
    assert_eq!(run(src), "0,20480,0,32,17,102400,2,20480,3,0,20480");
}

/// `splice()` / `toSpliced()` with no arguments at all remove nothing (a
/// missing `start` makes the delete count 0), while a lone `start`, even an
/// explicit `undefined`, removes through the end. Both removed everything.
#[test]
fn splice_without_start_removes_nothing() {
    let src = r#"
        var a = [1, 2, 3], h = [1, , 3];
        [a.splice().length, a.length, [1, 2].toSpliced().join(), h.toSpliced().length,
         a.splice(undefined).length, a.length, [1, 2, 3].toSpliced(1).join()].join("|")
    "#;
    assert_eq!(run(src), "0|3|1,2|3|3|0|1");
}

/// `Math.hypot` does not overflow (or underflow) in its intermediate squares:
/// `hypot(1e200, 1e200)` is `1e200 * Math.SQRT2`, not Infinity, and
/// `hypot(1e-200, 1e-200)` is not 0.
#[test]
fn hypot_scales_huge_and_tiny_arguments() {
    let src = r#"
        function h(f) { return f(1e200, 1e200) + "," + f(3e-200, 4e-200) + "," + f(3, 4) + "," + f(-0) + "," + f(NaN, -Infinity); }
        h(Math.hypot) + "|" + h(function (a, b) { return Math.hypot.apply(null, arguments); })
    "#;
    assert_eq!(
        run(src),
        "1.414213562373095e+200,5e-200,5,0,Infinity|1.414213562373095e+200,5e-200,5,0,Infinity"
    );
}

/// `Object.entries` / `Object.values` on a Proxy ask its
/// `getOwnPropertyDescriptor` trap for each key even when it has no `ownKeys`
/// trap (the trapless path skipped `[[GetOwnProperty]]` altogether).
#[test]
fn entries_values_ask_gopd_without_own_keys_trap() {
    let src = r#"
        var log = [];
        var p = new Proxy({ a: 1, b: 2 }, {
            getOwnPropertyDescriptor(t, k) { log.push(k); return Reflect.getOwnPropertyDescriptor(t, k); },
        });
        var r = [JSON.stringify(Object.entries(p)), log.splice(0).join(), Object.values(p).join(), log.join()];
        r.join("|")
    "#;
    assert_eq!(run(src), r#"[["a",1],["b",2]]|a,b|1,2|a,b"#);
}

/// The `defineProperty` trap invariant judges the target's property by its
/// `[[GetOwnProperty]]` descriptor: an array index made non-configurable by
/// the trap's own `Reflect.defineProperty` is non-configurable (it read as
/// configurable, so `Object.freeze` of a proxy over an array threw).
#[test]
fn define_property_invariant_sees_array_index_attributes() {
    let src = r#"
        var t = [1, 2, 3];
        var p = new Proxy(t, { defineProperty(t, k, d) { return Reflect.defineProperty(t, k, d); } });
        Object.freeze(p);
        [Object.isFrozen(t), Object.isFrozen(p)].join()
    "#;
    assert_eq!(run(src), "true,true");
}

/// An array-index store past the dense storage cap with a *string* key
/// (`a["4294967294"] = v`, as `a[4294967294] = v` already did) is stored
/// sparsely and grows `length`; it raised a RangeError.
#[test]
fn string_keyed_array_index_past_cap_is_stored() {
    let src = r#"
        var a = [], k = "4294967294";
        a["4294967294"] = 1;
        var b = [1]; b[k] = 2;
        var c = [1]; c["100000000"] = 3;
        [a.length, b.length, b[k], c.length, Object.keys(c).join()].join()
    "#;
    assert_eq!(run(src), "4294967295,4294967295,2,100000001,0,100000000");
}

/// `JSON.stringify` of a typed array serializes its own enumerable named
/// properties after its indices, like any object (they were dropped).
#[test]
fn json_stringify_typed_array_named_properties() {
    let src = r#"
        var u = new Uint8Array([1, 2]); u.foo = 3; u["01"] = 4;
        JSON.stringify(u) + "|" + JSON.stringify({ u: u }, null, 0)
    "#;
    assert_eq!(
        run(src),
        r#"{"0":1,"1":2,"foo":3,"01":4}|{"u":{"0":1,"1":2,"foo":3,"01":4}}"#
    );
}

/// `Object.isFrozen` / `Object.isSealed` of an array run TestIntegrityLevel
/// over its descriptors: an array frozen index by index, or an empty
/// non-extensible one (sealed: its `length` is non-configurable), was
/// reported as neither.
#[test]
fn array_integrity_level_tests_its_descriptors() {
    let src = r#"
        var a = [1, 2]; Object.preventExtensions(a);
        Object.defineProperty(a, "0", { configurable: false, writable: false });
        Object.defineProperty(a, "1", { configurable: false, writable: false });
        var r = [Object.isFrozen(a), Object.isSealed(a)];
        Object.defineProperty(a, "length", { writable: false });
        r.push(Object.isFrozen(a), Object.isSealed(a));
        var c = []; Object.preventExtensions(c);
        r.push(Object.isFrozen(c), Object.isSealed(c), Object.isFrozen([]), Object.isFrozen(Object.freeze([1])));
        r.join()
    "#;
    assert_eq!(run(src), "false,true,true,true,false,true,false,true");
}

/// Each tagged-template site has its own template object, also inside arrow
/// functions: the compiler lowers an arrow body through a temporary clone,
/// so keying the site by the AST node's address let a later arrow reuse an
/// earlier one's address and receive *its* strings. A site called again
/// still gets the same object.
#[test]
fn tagged_template_sites_in_arrows_stay_distinct() {
    let src = r#"
        var tag = function (s) { return s; };
        var fs = [];
        for (var i = 0; i < 30; i++) {
            fs.push(eval("() => [tag`a" + i + "${0}b`, () => tag`c" + i + "`]"));
        }
        var ok = true;
        for (var i = 0; i < 30; i++) {
            var r = fs[i]();
            ok = ok && r[0].raw.join("|") === "a" + i + "|b" && r[1]()[0] === "c" + i;
        }
        var f = () => tag`same`;
        var g = (x) => { return String.raw`x${x}y`; };
        [ok, f() === f(), g(1), (() => tag`q`)()[0]].join()
    "#;
    assert_eq!(run(src), "true,true,x1y,q");
}

/// `String.prototype.{split,replace,replaceAll,match,search,matchAll}` do
/// `GetMethod(searchValue, @@method)` once (it ran twice), and `match` /
/// `search` / `matchAll` build their RegExp with RegExpCreate, which
/// ToStrings the argument instead of asking IsRegExp (an extra `@@match`
/// read); `concat` ToStrings each argument, so a Symbol is a TypeError.
#[test]
fn string_methods_look_up_symbol_methods_once() {
    let src = r#"
        var log = [];
        var o = { toString() { log.push("ts"); return ","; } };
        ["split", "replace", "match", "search"].forEach(function (s) {
            Object.defineProperty(o, Symbol[s], { get() { log.push(s); return undefined; }, configurable: true });
        });
        var r = [];
        "a,b".split(o); r.push(log.splice(0).join());
        "a,b".replace(o, "x"); r.push(log.splice(0).join());
        "a,b".match(o); r.push(log.splice(0).join());
        "a,b".search(o); r.push(log.splice(0).join());
        String.prototype.split.call("a,b", o); r.push(log.splice(0).join());
        var c; try { "a".concat(Symbol()); c = "no"; } catch (e) { c = e.name; }
        r.push(c, "a".concat(1, { toString() { return "z"; } }));
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "split,ts|replace,ts|match,ts|search,ts|split,ts|TypeError|a1z"
    );
}

/// `Object.freeze(arguments)` on a mapped arguments object goes through its
/// `[[DefineOwnProperty]]`: each index keeps the parameter's current value and
/// stops aliasing it (a later parameter write showed through the frozen
/// object).
#[test]
fn freezing_mapped_arguments_severs_the_alias() {
    let src = r#"
        function f(a, b) {
            a = 5;
            Object.freeze(arguments);
            a = 7; b = 8;
            arguments[0] = 9;
            return [arguments[0], arguments[1], a, b, Object.isFrozen(arguments)].join();
        }
        f(1, 2)
    "#;
    assert_eq!(run(src), "5,2,7,8,true");
}

/// Runs `src` (draining its promise jobs) and returns its `console` output.
fn out(src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    String::from(interp.output())
}

/// An arrow in a class field initializer sees the instance as `this` (and
/// `super`/`new.target` through it), also when it runs during the
/// initialization: the fields closure did not box its `this` for nested
/// arrows, so an immediately-called arrow read `undefined`, and `new.target`
/// in one was refused by the compiler.
#[test]
fn arrow_in_field_initializer_sees_this() {
    let src = r#"
        class A { constructor() { this.t = 1; } m() { return 'A.m:' + this.tag; } }
        class B { tag = 'b'; af = (() => this.tag)(); }
        class D extends A { tag = 'd'; af = (() => super.m())(); bf = (() => (() => this.t)())(); #p = (() => this.t + 1)(); p() { return this.#p; } }
        class N extends A { nt = (() => new.target)(); }
        var d = new D();
        [new B().af, d.af, d.bf, d.p(), new N().nt].join()
    "#;
    assert_eq!(run(src), "b,A.m:d,1,2,");
}

/// AsyncIteratorClose of a `for await` over a sync iterable awaits the
/// promise from %AsyncFromSyncIteratorPrototype%.return, even when the sync
/// iterator has no `return` (one tick) and after a sync `return()` (two: the
/// result's value is resolved first); the loop exit was synchronous.
#[test]
fn for_await_close_over_sync_iterator_awaits_the_wrapper() {
    let src = r#"
        function ticks(tag) { var i = 0; (function f() { if (i < 4) { console.log(tag + i++); Promise.resolve().then(f); } })(); }
        (async () => { for await (var x of [1, 2]) { console.log('A body'); break; } console.log('A after'); })(); ticks('A');
        (async () => { for (var i = 0; i < 12; i++) await null;
          ticks('C'); var it = { [Symbol.iterator]() { return { next() { return { value: 1, done: false }; }, return() { console.log('C ret'); return {}; } }; } };
          for await (var x of it) { console.log('C body'); break; } console.log('C after'); })();
        (async () => { for (var i = 0; i < 24; i++) await null;
          ticks('D'); try { for await (var x of [1]) { throw 'e'; } } catch (e) { console.log('D caught'); } })();
    "#;
    assert_eq!(
        out(src),
        "A0\nA1\nA body\nA2\nA after\nA3\n\
         C0\nC1\nC2\nC body\nC ret\nC3\nC after\n\
         D0\nD1\nD2\nD3\nD caught\n"
    );
}

/// `Iterator.prototype.drop` skips with IteratorStep, which reads `done`
/// but never `value` (a throwing `value` getter on a skipped result must
/// not run).
#[test]
fn iterator_drop_skips_without_reading_values() {
    let src = r#"
        var log = [];
        var src = { i: 0, next() { var k = this.i++; return { get value() { log.push('v' + k); if (k === 0) throw 'boom'; return k; }, get done() { log.push('d' + k); return k > 2; } }; } };
        var r = Iterator.from(src).drop(1).toArray();
        r.join() + '|' + log.join()
    "#;
    assert_eq!(run(src), "1,2|d0,d1,v1,d2,v2,d3");
}

/// `then` on a promise whose species is a subclass settles the subclass's
/// capability from the reaction job itself: a bridge through an internal
/// promise delayed every link of a subclass chain by one tick.
#[test]
fn subclass_promise_then_takes_no_extra_tick() {
    let src = r#"
        function ticks(n) { var i = 0; (function f() { if (i < n) { console.log('t' + i++); Promise.resolve().then(f); } })(); }
        class MP extends Promise { then(a, b) { return super.then(a, b); } }
        ticks(4); MP.resolve(2).then(v => console.log('c', v)).then(() => console.log('fin'));
    "#;
    assert_eq!(out(src), "t0\nt1\nc 2\nt2\nfin\nt3\n");
}

/// A promise's resolving functions share one `[[AlreadyResolved]]` flag:
/// after `resolve(promise)` (whose adoption is still pending) a later
/// `reject` or `resolve` of the same pair is a no-op; the fresh pair a
/// PromiseResolveThenableJob hands the thenable has a flag of its own.
#[test]
fn resolving_functions_honor_already_resolved() {
    let src = r#"
        var log = [];
        new Promise((r, j) => { r(Promise.resolve(1)); j(2); }).then(v => log.push('a' + v), e => log.push('ae' + e));
        new Promise((r, j) => { r(Promise.resolve(3)); r(4); }).then(v => log.push('b' + v));
        new Promise(r => r({ then(a, b) { a(5); b(6); a(7); throw 8; } })).then(v => log.push('c' + v), e => log.push('ce' + e));
        new Promise(r => r({ then(a, b) { throw 9; } })).then(v => log.push('d' + v), e => log.push('de' + e));
        var keep; new Promise(r => r({ then(a) { keep = a; } })).then(v => log.push('e' + v));
        Promise.resolve().then(() => { keep(10); keep(11); });
        var save; new Promise(r => { save = r; r({ then() {} }); }).then(v => log.push('never' + v));
        Promise.resolve().then(() => save(12));
        var done = Promise.resolve().then(() => 0).then(() => 0).then(() => 0).then(() => 0);
    "#;
    let program = Parser::parse_program(&alloc::format!(
        "{src}; done.then(() => {{ globalThis.R = log.join(); }});"
    ))
    .expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    let r = Parser::parse_program("R").expect("parse");
    let v = interp.run(&r).expect("exec");
    assert_eq!(interp.realm().to_display_string(v), "c5,de9,e10,a1,b3");
}

/// `queueMicrotask` throws a TypeError for a non-callable argument and calls
/// its callback with no arguments.
#[test]
fn queue_microtask_checks_and_calls_bare() {
    let src = r#"
        try { queueMicrotask(5); } catch (e) { console.log(e.constructor.name); }
        queueMicrotask(function () { console.log('args', arguments.length); });
    "#;
    assert_eq!(out(src), "TypeError\nargs 0\n");
}

/// `Array.fromAsync` over a sync iterable steps it through the
/// async-from-sync wrapper: each `next` resolves its value, then is awaited,
/// so the result settles on the spec's tick (it finished synchronously for
/// an empty array, a tick early per element otherwise).
#[test]
fn array_from_async_over_sync_iterables_keeps_spec_ticks() {
    let src = r#"
        function ticks(tag, n) { var i = 0; (function f() { if (i < n) { console.log(tag + i++); Promise.resolve().then(f); } })(); }
        ticks('a', 5); Array.fromAsync([]).then(v => console.log('A', v.length));
        Promise.resolve().then(() => 0).then(() => 0).then(() => 0).then(() => 0).then(() => 0).then(() => {
            ticks('b', 7); Array.fromAsync([1, Promise.resolve(2)]).then(v => console.log('B', v.join()));
        });
    "#;
    assert_eq!(
        out(src),
        "a0\na1\na2\na3\nA 0\na4\nb0\nb1\nb2\nb3\nb4\nb5\nb6\nB 1,2\n"
    );
}

/// When `Array.fromAsync`'s `mapfn` throws, AsyncIteratorClose awaits the
/// iterator's `return()` (a sync iterator's through the async-from-sync
/// wrapper) before the rejection; it used to close synchronously and reject at
/// once.
#[test]
fn array_from_async_close_awaits_return_before_rejecting() {
    let src = r#"
        function ticks(n) { var i = 0; (function f() { if (i < n) { console.log('t' + i++); Promise.resolve().then(f); } })(); }
        var it = { i: 0, [Symbol.iterator]() { return this; }, next() { return { value: this.i++, done: false }; }, return() { console.log('return'); return {}; } };
        ticks(8); Array.fromAsync(it, x => { if (x === 1) throw 'mf'; return x; }).catch(e => console.log('c', e));
    "#;
    assert_eq!(out(src), "t0\nt1\nt2\nt3\nt4\nt5\nreturn\nt6\nt7\nc mf\n");
}

/// A dynamic `import()` resolves its promise with the namespace (so a module
/// exporting `then` is adopted as a thenable), it does not fulfil with it.
#[cfg(all(feature = "module", feature = "std"))]
#[test]
fn dynamic_import_resolves_with_a_thenable_namespace() {
    let dir = std::env::temp_dir().join(alloc::format!(
        "kataan-difftest-dynimport-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(
        dir.join("thenable.mjs"),
        "export function then(r) { console.log('then called'); r('by-then'); } export const x = 1;\n",
    )
    .expect("write");
    let main = dir.join("main.mjs");
    std::fs::write(
        &main,
        "const t = await import('./thenable.mjs'); console.log(typeof t, t);\n",
    )
    .expect("write");
    let (output, _) = crate::nbvm::execute_module_typed(
        main.to_str().expect("utf-8 path"),
        &crate::nbexec::module::FileModuleHost,
        crate::limits::Limits::default(),
    )
    .expect("module runs");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(output, "then called\nstring by-then\n");
}

/// `Promise.withResolvers.length` is 0 (it was 1).
#[test]
fn promise_with_resolvers_length_is_zero() {
    assert_eq!(run("Promise.withResolvers.length"), "0");
}

/// `SharedArrayBuffer[Symbol.species]` exists, a getter returning `this` like
/// `ArrayBuffer`'s (it was missing).
#[test]
fn shared_array_buffer_has_species_getter() {
    let src = r#"
        var d = Object.getOwnPropertyDescriptor(SharedArrayBuffer, Symbol.species);
        class S extends SharedArrayBuffer {}
        [typeof d.get, d.set, d.configurable, d.get.name,
         SharedArrayBuffer[Symbol.species] === SharedArrayBuffer, S[Symbol.species] === S].join()
    "#;
    assert_eq!(run(src), "function,,true,get [Symbol.species],true,true");
}

/// `Object.defineProperties` / `Object.create` convert every descriptor
/// (ToPropertyDescriptor) before defining any, so a bad descriptor later in
/// the list leaves the target untouched (the earlier ones were defined); the
/// descriptors' getters still run in key order, before any define.
#[test]
fn define_properties_validates_all_descriptors_first() {
    let src = r#"
        var log = [], o = {}, r = [];
        try { Object.defineProperties(o, { a: { value: 1 }, b: { get: 5 } }); } catch (e) { r.push(e.name); }
        r.push(Object.getOwnPropertyNames(o).length);
        try { Object.defineProperties(o, { a: { value: 1 }, b: { value: 1, get: undefined } }); } catch (e) { r.push(e.name); }
        r.push(Object.getOwnPropertyNames(o).length);
        try { Object.create(null, { a: { value: 1 }, b: 5 }); } catch (e) { r.push(e.name); }
        var d = { get a() { log.push("A"); return { get value() { log.push("va"); return 1; } }; },
                  get b() { log.push("B"); return { value: 2 }; } };
        Object.defineProperty(d, "a", { enumerable: true });
        Object.defineProperty(d, "b", { enumerable: true });
        var t = Object.defineProperties({}, d);
        r.push(log.join(""), t.a + t.b);
        r.join("|")
    "#;
    assert_eq!(run(src), "TypeError|0|TypeError|0|TypeError|AvaB|3");
}

/// `Date.parse` honors the UTC offset of the `toString` format
/// (`GMT+0100` was ignored), and reads the common human forms: a month name
/// before or after the day (`Mar 1 2022`, `1 March 2022`), and slash dates
/// (`2022/03/01`, month-first `03/01/2022`), with an optional time (12-hour
/// with `AM`/`PM`) and zone. A two-digit year is in 1950..2049, and a leading
/// number past 31 is the year (`45/1/2`, `may 45 1`), as other engines read them.
#[test]
fn date_parse_reads_offsets_and_human_forms() {
    let src = r#"
        ["Thu Jan 01 1970 00:00:00 GMT+0100 (CET)", "Thu Jan 01 1970 01:30:00 GMT-02:30",
         "Mar 1 2022", "1 March 2022", "Tuesday, March 1, 2022 10:00", "2022/03/01", "03/01/2022 00:00:01",
         "Thu, 01 Jan 1970 00:00:00 GMT", "Jan 32 2020", "Foo 1 2020", "13/01/2020",
         "Jan 1, 2020 GMT", "1 Jan 2020 UTC+0100", "Jan 1 2020 GMTx",
         "5/1/49", "may 45 1", "45/1/2", "Jan 1 2000 10:00 PM", "Jan 1 2000 12:00 AM", "1 may 50",
         "13/1/2", "Jan 1 2000 13:00 PM"]
            .map(function (s) { return Date.parse(s); }).join()
    "#;
    assert_eq!(
        run(src),
        "-3600000,14400000,1646092800000,1646092800000,1646128800000,1646092800000,1646092801000,0,NaN,NaN,NaN,\
         1577836800000,1577833200000,NaN,\
         2503440000000,2377209600000,2366928000000,946764000000,946684800000,-620784000000,NaN,NaN"
    );
}

/// Default compact notation rounds to two significant digits whatever the
/// numbering system (a locale formatting with native digits, `ar-EG`, kept the
/// crate's full mantissa), carries a mantissa that rounds up to a new power of
/// ten to the next magnitude (`999999` is `1M`, not `1000K`), and reports its
/// `morePrecision` rounding in resolvedOptions.
#[cfg(feature = "intl")]
#[test]
fn intl_compact_rounding_is_numbering_system_independent() {
    let src = r#"
        var en = new Intl.NumberFormat("en", { notation: "compact" });
        var ar = new Intl.NumberFormat("ar-EG", { notation: "compact" });
        var arab = new Intl.NumberFormat("en-u-nu-arab", { notation: "compact" });
        var o = en.resolvedOptions();
        [en.format(1234567), en.format(999999), en.format(-999999), en.format(999.96),
         /^\u0661\u066b\u0662[^\u0660-\u0669]+$/.test(ar.format(1234567)),
         arab.format(12345) === "\u0661\u0662K", arab.format(999999) === "\u0661M",
         en.formatToParts(999999).map(function (p) { return p.type + ":" + p.value; }).join(" "),
         o.roundingPriority, o.minimumSignificantDigits, o.maximumSignificantDigits,
         o.minimumFractionDigits, o.maximumFractionDigits,
         new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 }).resolvedOptions().roundingPriority
        ].join()
    "#;
    assert_eq!(
        run(src),
        "1.2M,1M,-1M,1K,true,true,true,integer:1 compact:M,morePrecision,1,2,0,0,auto"
    );
}

/// A String wrapper's read-only index properties are only its *canonical*
/// indices: `"01"`, `"+1"` and `"00"` are ordinary keys, so assigning one
/// creates a property (it was dropped, and threw in strict code).
#[test]
fn string_wrapper_non_canonical_index_keys_are_writable() {
    let src = r#"
        var r = [];
        ["01", "+1", "00", "1"].forEach(function (k) {
            var s = new String("abc");
            s[k] = 7;
            var strict = (function () { "use strict"; var t = new String("abc");
                try { t[k] = 5; return t[k]; } catch (e) { return e.name; } })();
            r.push(k + ":" + s[k] + ":" + Reflect.set(new String("abc"), k, 1) + ":" + strict
                   + ":" + Object.keys(s).join("/"));
        });
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        "01:7:true:5:0/1/2/01 +1:7:true:5:0/1/2/+1 00:7:true:5:0/1/2/00 1:b:false:TypeError:0/1/2"
    );
}

/// An array whose `length` is non-writable cannot gain an index at or past
/// it (ArrayDefineOwnProperty): `a[5] = 1` and `Reflect.set` fail (strict code
/// throws) instead of growing the array, in a hot loop too. In-range writes
/// still succeed.
#[test]
fn array_with_readonly_length_does_not_grow() {
    let src = r#"
        var r = [];
        var a = [1]; Object.defineProperty(a, "length", { writable: false });
        a[5] = 1; r.push(a.length, 5 in a);
        a["1"] = 2; r.push(a.length, 1 in a);
        a[0] = 9; r.push(a[0], Reflect.set(a, 3, 1), Reflect.defineProperty(a, 4, { value: 1 }), a.length);
        (function () { "use strict"; try { a[2] = 1; r.push("nothrow"); } catch (e) { r.push(e.name); } })();
        var b = []; Object.defineProperty(b, "length", { value: 2, writable: false });
        b[1] = "x"; b[2] = "y"; r.push(b.length, b[1], 2 in b);
        function f(arr, n) { for (var i = 0; i < n; i++) arr[i] = i; return arr.length; }
        for (var k = 0; k < 500; k++) f([], 4);
        r.push(f(b, 4), 3 in b);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "1,false,1,false,9,false,false,1,TypeError,2,x,false,2,false"
    );
}

/// An anonymous class named after an object-literal key or a computed
/// instance-field key (NamedEvaluation) gets that name *before* its static
/// elements run: a `static name()` method or `static name` field replaces it
/// (it was overwritten by the key afterwards), and a static block sees it (it
/// saw `""`). Symbol and computed keys included.
#[test]
fn class_named_by_property_key_before_static_elements() {
    let src = r#"
        var s = Symbol("sym"), r = [];
        var o = { j: class { static name() {} }, ["k"]: class { static name() {} },
                  l: class { static get name() { return "g"; } }, m: class { static name = "x"; },
                  n: class { static { r.push(this.name); } }, [s]: class { static { r.push(this.name); } },
                  p: class {}, q: function () {} };
        r.push(typeof o.j.name, typeof o.k.name, o.l.name, o.m.name, o.p.name, o.q.name, o[s].name);
        class I { ["f" + 1] = class { static { r.push("blk:" + this.name); } }; [s] = class { static name() {} }; }
        var i = new I();
        r.push(i.f1.name, typeof i[s].name, Object.keys(o).join("/"));
        r.join()
    "#;
    assert_eq!(
        run(src),
        "n,[sym],function,function,g,x,p,q,[sym],blk:f1,f1,function,j/k/l/m/n/p/q"
    );
}

/// `Function.prototype.toString` on a callable Proxy renders the
/// NativeFunction form without reading `name` through the proxy's `get` trap
/// (the name comes from the innermost target's own data property).
#[test]
fn function_to_string_on_proxy_makes_no_trap_call() {
    let src = r#"
        var log = [], h = { get(t, k) { log.push(String(k)); return t[k]; } };
        var p = new Proxy(function f(a) {}, h), pp = new Proxy(p, h);
        var q = new Proxy(class C {}, h), m = new Proxy(Math.max, h);
        [Function.prototype.toString.call(p), Function.prototype.toString.call(pp),
         Function.prototype.toString.call(q),
         Function.prototype.toString.call(m), log.length].join("|")
    "#;
    assert_eq!(
        run(src),
        "function f() { [native code] }|function f() { [native code] }|function C() { [native code] }|function max() { [native code] }|0"
    );
}

/// `++`/`--` on an object whose ToPrimitive is a BigInt step a BigInt
/// (ToNumeric keeps it): the result was a Number.
#[test]
fn update_of_object_with_bigint_value_stays_bigint() {
    let src = r#"
        var o = { valueOf() { return 1n; } }, r = [];
        var x = o; x++; r.push(typeof x, x);
        x = o; --x; r.push(typeof x, x);
        x = o; var old = x++; r.push(typeof old, old);
        var w = Object(5n); w++; r.push(typeof w, w);
        var obj = { p: o }; obj.p++; var arr = [o]; arr[0]--;
        r.push(typeof obj.p, obj.p, typeof arr[0], arr[0]);
        function f() { var y = o; y++; return y; }
        r.push(typeof f());
        r.join()
    "#;
    assert_eq!(
        run(src),
        "bigint,2,bigint,0,bigint,1,bigint,6,bigint,2,bigint,0,bigint"
    );
}

/// Negative zero in scientific/engineering notation is `-0E0` (the internal
/// negative-zero stand-in leaked as `-4.941E-324`), in `formatToParts` too.
#[cfg(feature = "intl")]
#[test]
fn scientific_negative_zero_is_zero() {
    let src = r#"
        function f(o) { return new Intl.NumberFormat("en", o).format(-0); }
        [f({ notation: "scientific" }), f({ notation: "engineering" }),
         f({ notation: "scientific", minimumFractionDigits: 2 }), f({ notation: "scientific", signDisplay: "negative" }),
         new Intl.NumberFormat("en", { notation: "scientific" }).formatToParts(-0).map(function (p) { return p.type + ":" + p.value; }).join(" ")].join("|")
    "#;
    assert_eq!(
        run(src),
        "-0E0|-0E0|-0.00E0|0E0|minusSign:- integer:0 exponentSeparator:E exponentInteger:0"
    );
}

/// `Intl.PluralRules#select` takes its operands from the number *formatted*
/// under the instance's digit options (ResolvePlural): `1` with
/// `minimumFractionDigits: 1` is "1.0" (`other`), `1.4` with
/// `maximumSignificantDigits: 1` is "1" (`one`), the default three fraction
/// digits round `1.0001` to "1", and `roundingPriority` picks between the two
/// digit sets. The raw value was used.
#[cfg(feature = "intl")]
#[test]
fn plural_rules_select_uses_formatted_operands() {
    let src = r#"
        function s(loc, o, n) { return new Intl.PluralRules(loc, o).select(n); }
        [s("en", { minimumFractionDigits: 1 }, 1), s("en", { maximumSignificantDigits: 1 }, 1.4),
         s("en", { maximumFractionDigits: 0 }, 1.4), s("en", {}, 1.0001), s("en", {}, -1),
         s("ru", { minimumFractionDigits: 1 }, 2), s("ru", {}, 2),
         s("en", { type: "ordinal", minimumFractionDigits: 1 }, 2),
         s("en", { maximumSignificantDigits: 2, roundingPriority: "lessPrecision", maximumFractionDigits: 0 }, 1.4),
         s("en", { maximumSignificantDigits: 1, roundingPriority: "morePrecision", maximumFractionDigits: 1 }, 1.04),
         s("fr", { notation: "compact" }, 1500000)].join()
    "#;
    assert_eq!(run(src), "other,one,one,one,one,other,few,two,one,one,many");
}

/// A currency's default fraction digits are its ISO 4217 minor units
/// (CurrencyDigits): `BHD` has 3, so 1.005 is "BHD 1.005" (it was rounded at
/// two digits and padded, "BHD 1.010"), and resolvedOptions reports 3.
#[cfg(feature = "intl")]
#[test]
fn currency_default_digits_follow_iso_4217() {
    let src = r#"
        function f(c, v) { return new Intl.NumberFormat("en", { style: "currency", currency: c }).format(v); }
        var o = new Intl.NumberFormat("en", { style: "currency", currency: "KWD" }).resolvedOptions();
        [f("BHD", 1.005), f("BHD", 12345.6789), f("JPY", 1.5), f("CLF", 1.23456), f("USD", 1.005),
         o.minimumFractionDigits, o.maximumFractionDigits].join("|")
    "#;
    assert_eq!(
        run(src),
        "BHD\u{a0}1.005|BHD\u{a0}12,345.679|¥2|CLF\u{a0}1.2346|$1.01|3|3"
    );
}

/// A `roundingIncrement` other than 1 needs equal *resolved* fraction
/// digits: an omitted bound takes the style default, so
/// `{roundingIncrement: 5}` alone (0..3) or with only `maximumFractionDigits: 1`
/// (0..1) is a RangeError (only two explicit unequal bounds were checked).
/// Compact notation's default rounding is not fraction digits (a TypeError).
#[cfg(feature = "intl")]
#[test]
fn rounding_increment_checks_resolved_fraction_digits() {
    let src = r#"
        function t(f) { try { return f(); } catch (e) { return e.name; } }
        [t(() => new Intl.NumberFormat("en", { roundingIncrement: 5 }).format(1)),
         t(() => new Intl.NumberFormat("en", { roundingIncrement: 5, maximumFractionDigits: 1 }).format(1)),
         t(() => new Intl.PluralRules("en", { roundingIncrement: 5, maximumFractionDigits: 1 }).select(1)),
         t(() => new Intl.NumberFormat("en", { roundingIncrement: 5, maximumFractionDigits: 1, minimumFractionDigits: 1 }).format(1.02)),
         t(() => new Intl.NumberFormat("en", { roundingIncrement: 5, maximumFractionDigits: 0 }).format(12)),
         t(() => new Intl.NumberFormat("en", { notation: "compact", roundingIncrement: 5 }).format(1))].join()
    "#;
    assert_eq!(
        run(src),
        "RangeError,RangeError,RangeError,1.0,10,TypeError"
    );
}

/// `style: "percent"` rounds the *scaled* value in decimal, so a
/// `roundingIncrement` applies (`0.12` → "10%" by 5s; it was "12%"), an
/// omitted maximum is at least the minimum (`minimumFractionDigits: 1` keeps
/// "12.5%", not "13.0%"), and `stripIfInteger` sees a whole percentage.
#[cfg(feature = "intl")]
#[test]
fn percent_rounds_the_scaled_value() {
    let src = r#"
        function f(o, v) { return new Intl.NumberFormat("en", Object.assign({ style: "percent" }, o)).format(v); }
        [f({ roundingIncrement: 5 }, 0.12), f({ minimumFractionDigits: 1 }, 0.125), f({ minimumFractionDigits: 1 }, 0.0105),
         f({}, 0.125), f({ maximumFractionDigits: 2 }, 0.0105), f({ roundingIncrement: 25, maximumFractionDigits: 2, minimumFractionDigits: 2 }, 0.1235),
         f({ trailingZeroDisplay: "stripIfInteger", minimumFractionDigits: 2 }, 0.07),
         f({ trailingZeroDisplay: "stripIfInteger", minimumFractionDigits: 2 }, 0.0105),
         new Intl.NumberFormat("en", { style: "percent", roundingIncrement: 5 }).formatToParts(0.12).map(function (p) { return p.value; }).join("")].join("|")
    "#;
    assert_eq!(run(src), "10%|12.5%|1.1%|13%|1.05%|12.25%|7%|1.05%|10%");
}
/// A plain `Interp` (an embedder, `kataan run`) has none of the Test262 host
/// hooks (`$262_IsHTMLDDA`, `$262_createRealm`, `$262_agent_*`, …): they are
/// installed only when `Limits::test262_host_hooks` asks, as the conformance
/// runner does, and then also in the realms `$262_createRealm` makes.
#[test]
fn test262_host_hooks_are_opt_in() {
    let probe = r#"
        var own = Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf("262") >= 0; });
        [own.length, typeof $262_IsHTMLDDA, typeof $262_createRealm, typeof $262_evalScript,
         typeof $262_detachArrayBuffer, typeof $262_agent_start, typeof $262_AbstractModuleSource].join()
    "#;
    let program = Parser::parse_program(probe).expect("parse");
    let mut interp = Interp::new();
    let value = interp.run(&program).expect("exec");
    assert_eq!(
        interp.realm().to_display_string(value),
        "0,undefined,undefined,undefined,undefined,undefined,undefined"
    );
    let limits = crate::limits::Limits::default().with_test262_host_hooks();
    let program = Parser::parse_program(
        "var r = $262_createRealm(); [typeof $262_IsHTMLDDA, typeof r.global.$262_createRealm].join()",
    )
    .expect("parse");
    let mut interp = Interp::new_with_limits(limits);
    let value = interp.run(&program).expect("exec");
    assert_eq!(interp.realm().to_display_string(value), "function,function");
}

/// An anonymous class is named inside its own ClassDefinitionEvaluation
/// (`SetFunctionName(F, className)` precedes the elements), so its static
/// blocks and static field initializers already see `this.name`, and a static
/// `name` method overrides the name. A class used as a static field
/// initializer (which compiles as a function of its own), under a computed
/// class-field key, or as an object-literal property value was named only
/// after its static elements had run, and the late naming also clobbered a
/// static `name` method. (V8 still reports a string `name` for
/// `{ [k]: class { static name() {} } }`; the spec gives the method.)
#[test]
fn anonymous_class_is_named_before_its_static_elements() {
    let src = r#"
        var r = [];
        var k = "kk", s = Symbol("sy");
        class A {
            static C = class { static name() { return 1; } };
            static D = class { static { r.push("D:" + this.name); } };
            static E = class { static x = this.name; };
            F = class { static { r.push("F:" + this.name); } };
            static ["H"] = class { static { r.push("H:" + this.name); } };
            static #I = class { static { r.push("I:" + this.name); } };
            static [k] = class { static { r.push("A1:" + this.name); } };
            [s] = class { static { r.push("A2:" + this.name); } };
            static getI() { return A.#I.name; }
        }
        new A();
        r.push(typeof A.C.name, A.E.x, A.getI(), A.D.name, A.kk.name);
        var o = { J: class { static { r.push("J:" + this.name); } },
                  [k]: class { static { r.push("o1:" + this.name); } },
                  [s]: class { static x = this.name; },
                  n: class { static name() {} },
                  [k + 1]: class { static name() {} },
                  g: function () {}, [k + 2]: () => 0 };
        r.push(o[s].x, typeof o.n.name, typeof o.kk1.name, o.g.name, o.kk2.name, o.kk.name);
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "D:D|H:H|I:#I|A1:kk|F:F|A2:[sy]|function|E|#I|D|kk|J:J|o1:kk|[sy]|function|function|g|kk2|kk"
    );
}

/// A labelled `for (let …)` loop whose body has a closure over the loop
/// variable: the bound-names scan stopped at the label (it only looked
/// through labelled *functions*), so the captured head binding was not made
/// a cell and the compiler refused the whole program.
#[test]
fn labelled_let_loop_with_a_capturing_closure_compiles() {
    let src = r#"
        var r = [];
        l: for (let i = 0; i < 4; i++) { let f = () => i; if (i % 2) continue l; r.push(f()); }
        m: for (let j = 0; j < 4; j++) { var g = () => j; if (j == 2) break m; r.push(g()); }
        a: b: for (const k of [7, 8]) { r.push((() => k)()); }
        n: { let z = 5; r.push((() => z)()); break n; }
        r.join()
    "#;
    assert_eq!(run(src), "0,2,0,1,7,8,5");
}

/// CalendarDateUntil counts a month only while the *unregulated* date does
/// not surpass the end (ISODateSurpasses compares the day before constraining
/// it): from Jan 31, one month is Feb "31", past Feb 29, so Jan 31 → Feb 29 is
/// 29 days, not one month. The difference constrained the day first.
#[test]
fn date_until_does_not_count_a_month_the_day_overshoots() {
    let src = r#"
        var d = Temporal.PlainDate.from("2020-01-31");
        [d.until("2020-02-29", { largestUnit: "months" }), d.until("2020-03-30", { largestUnit: "months" }),
         d.until("2021-02-28", { largestUnit: "years" }), d.until("2020-03-31", { largestUnit: "months" }),
         Temporal.PlainDate.from("2020-02-29").until("2021-02-28", { largestUnit: "years" }),
         Temporal.PlainDate.from("2020-03-31").until("2020-02-29", { largestUnit: "months" }),
         Temporal.PlainDate.from("2020-03-31").since("2020-02-29", { largestUnit: "months" }),
         Temporal.PlainDate.from("2019-12-31").until("2021-03-01", { largestUnit: "months" }),
         Temporal.Duration.from("P1M").round({ smallestUnit: "day", relativeTo: "2020-01-31" }),
         Temporal.PlainDateTime.from("2020-01-31T12:00").until("2020-02-29T12:00", { largestUnit: "months" }),
         Temporal.PlainDate.from("1970-01-01").until("+275760-09-13", { largestUnit: "years" }),
         Temporal.PlainDate.from("+275760-09-13").until("-271821-04-19", { largestUnit: "years" })].join()
    "#;
    assert_eq!(
        run(src),
        "P29D,P1M30D,P1Y28D,P2M,P11M30D,-P1M,P1M,P14M1D,P29D,P29D,P273790Y8M12D,-P547581Y4M24D"
    );
}

/// The difference no longer counts Jan 31 + P1M10H as one month (it is 29
/// days 10 h), so the destination lies past the `[0, 1]`-month rounding
/// window; ComputeNudgeWindow then shifts the window one month further,
/// `[1, 2]` (tc39/proposal-temporal#3168), for both `round` and `total`.
#[test]
fn calendar_rounding_window_shifts_past_an_overshooting_day() {
    let src = r#"
        var d = new Temporal.Duration(0, 1, 0, 0, 10);
        var relativeTo = new Temporal.PlainDate(2020, 1, 31);
        var n = Temporal.Duration.from("-P1MT10H");
        [d.round({ smallestUnit: "months", roundingMode: "expand", relativeTo }),
         d.round({ smallestUnit: "months", relativeTo }),
         d.total({ unit: "months", relativeTo }),
         n.round({ smallestUnit: "months", roundingMode: "expand", relativeTo: "2020-03-31" }),
         n.total({ unit: "months", relativeTo: "2020-03-31" })].join()
    "#;
    assert_eq!(
        run(src),
        "P2M,P1M,1.0134408602150538,-P2M,-1.014367816091954"
    );
}

/// With parameter expressions the body's variable environment holds only the
/// body's own `var` names, and only those that are also parameters start with
/// the parameter's value (FunctionDeclarationInstantiation step 28). A body
/// with a direct eval used to copy every parameter-scope binding into it, so
/// a body assignment to a parameter was invisible to a default's closure, and
/// a `var` declared by an eval in a default leaked its value into the body's
/// own `var` of that name.
#[test]
fn body_var_env_holds_only_body_vars_with_parameter_expressions() {
    let src = r#"
        function f1(a, b = () => a) { eval(''); a = 2; return [a, b()]; }
        function f2(a = eval('var zz = 3'), b = () => zz) { var zz; return [zz, b()]; }
        function f3(a = eval('var zz = 3'), b = () => zz) { zz = 4; return [zz, b()]; }
        function f4(a, b = () => arguments) { eval(''); arguments = 3; return typeof b(); }
        function f5(a, b = (x) => { a = x; }) { eval(''); b(7); return a; }
        function f6(a, b = () => a) { eval(''); var a = 2; return [a, b()]; }
        [f1(1), f2(), f3(), f4(1), f5(1), f6(1)].join(";")
    "#;
    assert_eq!(run(src), "2,2;,3;4,4;number;7;2,1");
}

/// An object argument that an Array method coerces (a `fromIndex`, a
/// `start`/`end`, a `join` separator, a `flat` depth) runs user code after
/// `len` was read and before any element is: the elements must then be read
/// live (`HasProperty`/`Get` up to that `len`). The dense path used a snapshot
/// taken before the coercion, so writes, deletions and truncations made by a
/// `valueOf`/`toString` were invisible.
#[test]
fn array_methods_read_elements_after_coercing_object_arguments() {
    let src = r#"
        function shrink(a, v) { return { valueOf() { a.length = 1; return v; }, toString() { a.length = 1; return v; } }; }
        function poke(a, v) { return { valueOf() { a[2] = 9; return v; }, toString() { a[2] = 9; return v; } }; }
        var r = [];
        var a;
        a = [1, 2, 3]; r.push(a.includes(undefined, shrink(a, 0)));
        a = [1, 2, 3]; r.push(a.join(shrink(a, "+")));
        a = [1, 2, 3]; r.push(JSON.stringify(a.slice(shrink(a, 0))));
        a = [1, 2, 3]; r.push(JSON.stringify(a.with(shrink(a, 0), "x")));
        a = [1, 2, 3]; r.push(String(a.at(shrink(a, 2))));
        a = [1, 2, 3]; r.push(JSON.stringify(a.splice(shrink(a, 0))));
        a = [1, 2, 3]; r.push(a.includes(9, poke(a, 0)));
        a = [1, 2, 3]; r.push(JSON.stringify(a.toSpliced(poke(a, 1))));
        a = [1, 2, 3]; r.push(JSON.stringify(a.copyWithin(poke(a, 0), 1)));
        a = [1, 2, 3]; r.push(JSON.stringify(a.flat(poke(a, 1))));
        var o = { length: 3, 0: "a", 1: "b", 2: "c" };
        r.push(Array.prototype.join.call(o, { toString() { delete o[1]; o.length = 1; return "+"; } }));
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        "true 1++ [1,null,null] [\"x\",null,null] undefined [1,null,null] true [1] [2,9,9] [1,2,9] a++c"
    );
}

/// FlattenIntoArray reads every source array live: a hole is `HasProperty`
/// through the prototype chain (an inherited index is flattened in), an
/// accessor index runs its getter, and a proxy of an array is an array
/// (IsArray). `flat` only did that for the receiver's own holes and
/// `flatMap` never did, skipping every hole or accessor slot of a nested or
/// mapped array and appending a proxy whole.
#[test]
fn flat_and_flat_map_read_nested_arrays_live() {
    let src = r#"
        var r = [];
        Array.prototype[1] = "P";
        r.push(JSON.stringify([0, , 2].flat()));
        r.push(JSON.stringify([[1, , 3]].flat()));
        r.push(JSON.stringify([1, , 3].flatMap(x => [x])));
        r.push(JSON.stringify([1].flatMap(() => [1, , 3])));
        delete Array.prototype[1];
        var g = [1, 2];
        Object.defineProperty(g, 0, { get() { return "g"; } });
        r.push(JSON.stringify([[0, g]].flat(2)));
        r.push(JSON.stringify([1].flatMap(() => g)));
        r.push(JSON.stringify([1].flatMap(() => new Proxy([1, 2], {}))));
        r.push(JSON.stringify([[1], new Proxy([3, [4]], {})].flat(2)));
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        "[0,\"P\",2] [1,\"P\",3] [1,\"P\",3] [1,\"P\",3] [0,\"g\",2] [\"g\",2] [1,2] [1,3,4]"
    );
}

/// A proxy has `[[Call]]` only if its target is callable and `[[Construct]]`
/// only if its target is a constructor (ProxyCreate step 7). A direct call
/// of a proxy over a plain object reached its `apply` trap, and `new` of a
/// proxy over a plain object or an arrow reached its `construct` trap,
/// instead of throwing a TypeError.
#[test]
fn proxy_call_and_construct_need_a_callable_or_constructor_target() {
    let src = r#"
        function k(f) { try { return String(f()); } catch (e) { return e.constructor.name; } }
        var pa = new Proxy({}, { apply() { return 1; } });
        var pc = new Proxy({}, { construct() { return {}; } });
        var pf = new Proxy(() => 1, { construct() { return {}; } });
        var pg = new Proxy(function () { return 2; }, { construct() { return { c: 3 }; } });
        [k(() => pa()), k(() => new Proxy(pa, {})()), k(() => new pc()), k(() => new pf()),
         k(() => pf()), k(() => pg()), k(() => new pg().c), typeof pa, typeof pf].join()
    "#;
    assert_eq!(
        run(src),
        "TypeError,TypeError,TypeError,TypeError,1,2,3,object,function"
    );
}

/// `typeof x` resolves the reference `x` once: inside `with (o)` that is one
/// HasBinding (`has` + `@@unscopables`), then GetValue's own `HasProperty`
/// and `Get`. The binding was resolved a second time before the read, so a
/// proxy `with` object saw its `has` trap and `@@unscopables` read twice.
#[test]
fn typeof_in_with_resolves_the_reference_once() {
    let src = r#"
        var log = [];
        var o = new Proxy({ a: 1 }, {
            has(t, k) { log.push("has:" + String(k)); return Reflect.has(t, k); },
            get(t, k, r) { log.push("get:" + String(k)); return Reflect.get(t, k, r); }
        });
        var r;
        with (o) { r = typeof a + typeof zz; }
        r + " " + log.join()
    "#;
    assert_eq!(
        run(src),
        "numberundefined has:r,has:a,get:Symbol(Symbol.unscopables),has:a,get:a,has:zz"
    );
}

/// A static class method's `[[SourceText]]` is its MethodDefinition, the
/// member text after the `static` modifier, and `Function.prototype.toString`
/// returns it. Static methods and accessors fell back to the NativeFunction
/// form because the member's span began at `static`.
#[test]
fn static_class_methods_keep_their_source_text() {
    let src = r#"
        class A {
            static m ( a ) { return a; }
            static async *g() {}
            static get q() { return 1; }
            static ['c' + 1]() {}
            static #p() {}
            static p() { return A.#p; }
            n() {}
        }
        [String(A.m), String(A.g), String(Object.getOwnPropertyDescriptor(A, "q").get),
         String(A.c1), String(A.p()), String(A.prototype.n)].join(" | ")
    "#;
    assert_eq!(
        run(src),
        "m ( a ) { return a; } | async *g() {} | get q() { return 1; } | ['c' + 1]() {} | #p() {} | n() {}"
    );
}

/// A `JSON.stringify` replacer (or `toJSON`) that returns a fresh array at
/// every level never closes a cycle, so the serialization recurses without
/// end; it now stops with a RangeError when the native stack runs out (as a
/// stack overflow would) instead of running forever with a quadratic cycle
/// check.
/// Run on a generous stack, as the CLI and the Test262 harness threads do:
/// each level re-enters the VM for the replacer.
#[test]
fn json_stringify_runaway_replacer_recursion_is_a_range_error() {
    let src = r#"
        function k(f) { try { return String(f()); } catch (e) { return e.constructor.name; } }
        function nest(n) { var a = []; for (var i = 0; i < n; i++) a = [a]; return a; }
        [k(() => JSON.stringify(1, function (key) { return [key]; })),
         k(() => JSON.stringify({ toJSON() { return { a: this }; } }.toJSON())),
         k(() => JSON.stringify({ get a() { return { a: { toJSON() { return [this]; } } }; } })),
         k(() => JSON.stringify(nest(1500)).length)].join()
    "#;
    let out = std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            crate::stack::set_thread_stack_size(64 * 1024 * 1024);
            run(src)
        })
        .expect("spawn")
        .join()
        .expect("join");
    assert_eq!(out, "RangeError,RangeError,RangeError,3002");
}

/// The descriptor object a proxy's `getOwnPropertyDescriptor` trap yields is
/// built by FromPropertyDescriptor, whose fields come in a fixed order
/// (value, writable, get, set, enumerable, configurable). It kept
/// ToPropertyDescriptor's read order (enumerable and configurable first).
#[test]
fn proxy_descriptor_fields_come_in_from_property_descriptor_order() {
    let src = r#"
        var t = Object.freeze({ a: 1 });
        var p = new Proxy(t, { getOwnPropertyDescriptor(t, k) { return Reflect.getOwnPropertyDescriptor(t, k); } });
        var q = new Proxy({}, { getOwnPropertyDescriptor() { return { configurable: true, set: undefined, get() {} }; } });
        [Object.keys(Object.getOwnPropertyDescriptor(p, "a")).join(),
         Object.keys(Reflect.getOwnPropertyDescriptor(q, "x")).join()].join(" ")
    "#;
    assert_eq!(
        run(src),
        "value,writable,enumerable,configurable get,set,enumerable,configurable"
    );
}

/// A typed array's `[[Delete]]` of a canonical numeric key fails exactly when
/// the key names an element (10.4.5.6). `Reflect.deleteProperty(ta, "0")`
/// reported true (the `delete` operator already got it right).
#[test]
fn typed_array_delete_of_an_element_fails() {
    let src = r#"
        var ta = new Uint8Array(2);
        [Reflect.deleteProperty(ta, "0"), Reflect.deleteProperty(ta, 1),
         Reflect.deleteProperty(ta, "5"), Reflect.deleteProperty(ta, "-0"),
         Reflect.deleteProperty(ta, "x")].join()
    "#;
    assert_eq!(run(src), "false,false,true,true,true");
}

/// A write that reaches a typed array on the prototype chain with a
/// canonical numeric key is that typed array's integer-indexed `[[Set]]`:
/// an out-of-bounds (or `-0`, fractional) index is a dropped write, and only
/// a valid index creates an own data property on the receiver. The VM's
/// property-add fast paths created the own property for every such key.
#[test]
fn writes_through_a_typed_array_prototype_honour_its_set() {
    let src = r#"
        var a = new Uint8Array(2);
        function keysAfter(f) { var o = Object.create(a); f(o); return Object.keys(o).join("+"); }
        var k = "5";
        [keysAfter(o => { o[5] = 1; }), keysAfter(o => { o["5"] = 1; }), keysAfter(o => { o[k] = 1; }),
         keysAfter(o => { o["-0"] = 1; }), keysAfter(o => { o[1.5] = 1; }), keysAfter(o => { o[1] = 1; }),
         keysAfter(o => { o.x = 1; }), String(a[1])].join()
    "#;
    assert_eq!(run(src), ",,,,,1,x,0");
}

/// A String wrapper on the prototype chain owns `length` and its index keys
/// (StringGetOwnProperty): `Object.create(new String("ab"))[0]` is "a" and
/// `.length` is 2, and since those properties are read-only, assigning them
/// through the child fails instead of creating own properties. The reads saw
/// `undefined` and the writes created own `length` / index properties.
#[test]
fn string_wrapper_prototype_exposes_its_length_and_indices() {
    let src = r#"
        var s = new String("ab");
        var o = Object.create(s);
        var r = [o[0], o["1"], o.length, Reflect.get(o, "0")];
        o.length = 9; o[1] = "z"; var k = "0"; o[k] = "y";
        var strict;
        try { (function () { "use strict"; Object.create(s).length = 9; })(); strict = "no error"; }
        catch (e) { strict = e.constructor.name; }
        r.concat([Object.keys(o).length, o.length, o[1], strict]).join()
    "#;
    assert_eq!(run(src), "a,b,2,a,0,2,b,TypeError");
}

/// `x instanceof Function` is OrdinaryHasInstance: a walk of `x`'s prototype
/// chain for `Function.prototype`, not a callability check. A function whose
/// prototype was set to null (or to a plain object) is no `Function`
/// instance, and an object inheriting `Function.prototype` is one.
#[test]
fn instanceof_function_walks_the_prototype_chain() {
    let src = r#"
        var f = function () {}; Object.setPrototypeOf(f, null);
        var g = function () {}; Object.setPrototypeOf(g, {});
        var o = Object.create(Function.prototype);
        class A {}
        [f instanceof Function, g instanceof Function, o instanceof Function,
         A instanceof Function, (() => 1) instanceof Function, Math.max instanceof Function,
         (function () {}).bind() instanceof Function].join()
    "#;
    assert_eq!(run(src), "false,false,true,true,true,true,true");
}

/// Global declaration instantiation creates the global object's properties
/// in the spec's order (GlobalDeclarationInstantiation and
/// EvalDeclarationInstantiation with Annex B.3.2.2 / B.3.2.3): Annex B block
/// functions first (those that are neither a top-level function nor a
/// `var`), then the top-level functions (each placed by its *last*
/// declaration), then the `var` names. The engine created the `var`s first.
#[test]
fn global_declarations_create_properties_in_spec_order() {
    let src = r#"
        var mine = /^(x|f|b|e)\d$|^pick$/;
        function pick() { return Object.getOwnPropertyNames(globalThis).filter(function (k) { return mine.test(k); }).join(); }
        var script = pick();
        var x1 = 1;
        function f1() {}
        { function b1() {} }
        var x2;
        function f2() {}
        function f1() {}
        if (true) { function b2() {} }
        { function f2() {} }
        { function x1() {} }
        var keys = Object.keys(globalThis).filter(function (k) { return mine.test(k); }).join();
        (0, eval)("var e1; function e3(){} { function e5(){} } var e2; function e4(){} function e3(){}");
        [script, keys, pick().slice(keys.length + 1)].join(" | ")
    "#;
    assert_eq!(
        run(src),
        "b1,b2,pick,f2,f1,x1,x2 | b1,b2,pick,f2,f1,x1,x2 | e5,e4,e3,e1,e2"
    );
}

/// A sloppy `eval` whose declarations are rejected (EvalDeclarationInstantiation
/// throws before creating any binding) must leave the caller's Annex B
/// block-function bookkeeping intact: a later block function at that level
/// still becomes visible in the enclosing variable scope. It was lost, so
/// the call threw "is not a function".
#[test]
fn rejected_eval_declarations_keep_annex_b_block_functions() {
    let src = r#"
        var r = [];
        try { (0, eval)("var zz; function NaN() {}"); } catch (e) { r.push(e.constructor.name, "zz" in globalThis); }
        { function blk() { return 3; } }
        r.push(blk());
        (function () {
            let q;
            { try { eval("var q;"); } catch (e) { r.push(e.constructor.name); } }
            { function inner() { return 4; } }
            r.push(inner());
        })();
        r.join()
    "#;
    assert_eq!(run(src), "TypeError,false,3,SyntaxError,4");
}

/// Annex B.3.2.2 / B.3.2.3: a block-level function that cannot var-hoist
/// simply stays block-scoped. In sloppy eval code a lexical binding of its
/// name between the eval and its variable environment (`bindingExists`; a
/// catch parameter is exempt, B.3.4) skips the hoisting, and at global scope
/// so does a name CanDeclareGlobalVar rejects; the copy into an existing
/// non-writable global (`NaN`) fails silently. The engine threw a
/// SyntaxError for the first case and a TypeError for `{ function NaN(){} }`.
#[test]
fn annex_b_block_functions_skip_instead_of_throwing() {
    let src = r#"
        var r = [];
        r.push((function () { let q = 1; eval("{ function q() {} }"); return typeof q; })());
        r.push((function () { { let q = 1; eval("{ function q() {} }"); var i = typeof q; } return i + "/" + typeof q; })());
        r.push((function () { const q = 1; eval("{ function q() {} } { function z() {} }"); return typeof q + "/" + typeof z; })());
        r.push((function () { try { throw 1; } catch (q) { eval("{ function q() {} }"); var i = typeof q; } return i + "/" + typeof q; })());
        r.push((function () { { function q() { return 1; } eval("{ function q() { return 2; } }"); var i = q(); } return i + "/" + q(); })());
        r.push((function () { eval("{ function q() {} }"); return delete q; })());
        r.push((0, eval)("{ function NaN() {} } typeof NaN"));
        { function NaN() {} }
        r.push(typeof NaN);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "number,number/undefined,number/function,number/function,1/1,true,number,number"
    );
}

/// `Array.prototype.includes` / `indexOf` on an empty array-like return
/// before ToIntegerOrInfinity(fromIndex), so its `valueOf` never runs (the
/// generic array-like path coerced it first).
#[test]
fn includes_and_index_of_skip_from_index_on_empty_array_likes() {
    let src = r#"
        var n = 0; var fi = { valueOf() { n++; return 0; } };
        var r = [Array.prototype.includes.call({ length: 0 }, 1, fi),
                 Array.prototype.indexOf.call({ length: -3 }, 1, fi),
                 Array.prototype.includes.call(function () {}, 1, fi),
                 Array.prototype.lastIndexOf.call({ length: 0 }, 1, fi)];
        r.concat(n).join()
    "#;
    assert_eq!(run(src), "false,-1,false,-1,0");
}

/// `Date.prototype.setYear` with a year far past the time-value range is
/// NaN (MakeDay / TimeClip); the engine overflowed its integer day count
/// and stored a wrapped date.
#[test]
fn set_year_out_of_range_is_nan() {
    let src = r#"
        var r = [];
        for (var y of [1e20, -1e20, Infinity, 275761, 99]) { var d = new Date(0); r.push(d.setYear(y)); }
        r.join()
    "#;
    assert_eq!(run(src), "NaN,NaN,NaN,NaN,915148800000");
}

/// EvaluateCall reads a method (its getter, a proxy `get` trap) before the
/// arguments are evaluated, and calls the method it read: an argument that
/// replaces or deletes it does not change the call. The engine read the
/// method after its arguments (`Op::CallMethod`); it now reads it first
/// whenever the arguments could tell (`Op::GetMethod` + `Op::CallWithMethod`,
/// behind an `Op::PlainPrims` guard for operators over plain values).
#[test]
fn method_call_reads_the_callee_before_its_arguments() {
    let src = r#"
        var log = [];
        function A(x) { log.push("arg" + x); return x; }
        var o = { get f() { log.push("get"); return function (x) { log.push("f" + x); }; } };
        o.f(A(1)); o["f"](A(2));
        var p = new Proxy({ g(x) { log.push("g" + x); } },
          { get(t, k) { log.push("trap"); return t[k]; } });
        p.g(A(3));
        var q = { m(x) { log.push("old" + x); } };
        q.m((q.m = function (x) { log.push("new" + x); }, 4)); q.m(5);
        var r = { m(x) { log.push("r" + x); } };
        r.m((delete r.m, 6));
        var t = { get tag() { log.push("tag"); return function (s, x) { log.push("t" + x); }; } };
        t.tag`a${A(7)}`;
        var v = { m(x) { log.push("v" + x); } };
        var w = { valueOf() { v.m = function () { log.push("vnew"); }; return 8; } };
        v.m(w + 0);
        var a = []; a.push((a.push = function () { log.push("fake"); }, 9));
        var s = 0, u = { add(x) { return x + 1; } };
        for (var i = 0; i < 50; i++) s += u.add(i * 2);
        log.join() + "|" + a.join() + "|" + s
    "#;
    assert_eq!(
        run(src),
        "get,arg1,f1,get,arg2,f2,trap,arg3,g3,old4,new5,r6,tag,arg7,t7,v8|9|2500"
    );
}

/// A quantified group iterated thousands of times still matches. The regex
/// backtracker recursed once per choice point and capture save, and past a
/// fixed recursion cap it reported a silent "no match": `/(?:ab)+c/` failed
/// on `"ab".repeat(2000) + "c"`. Choice points now live on an explicit heap
/// stack, so only lookarounds recurse.
#[test]
fn long_quantified_group_iterations_still_match() {
    let src = r#"
        var r = [];
        var s = "ab".repeat(20000) + "c";
        r.push(/(?:ab)+c/.test(s), /(ab)+c/.exec(s)[1], /^(?:ab)*c$/.test(s), /(?:a|b)+c/.test(s));
        r.push(/(?:ab)+?c/.test(s), /(?:a.)+c/.exec(s).index, /((?:ab){2})+c/.exec(s)[0].length);
        r.push(/(?:(?=a)ab)+c/.test(s), /(?:(?<=b|^)ab)+c/.test(s), /(?:(?i:AB))+c/.test(s));
        var csv = "x,".repeat(5000) + "end";
        r.push(/^(?:[^,]*,)+end$/.test(csv), csv.match(/(?:([^,]*),)+/)[1]);
        r.push(/(a+)+b/.test("a".repeat(30)));
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,ab,true,true,true,0,40001,true,true,true,true,x,false"
    );
}

/// `Array.prototype.join` reads `length` once and then `Get`s each element in
/// turn, so an element's `toString` that changes the array is seen by the
/// elements after it (and likewise each element's `toLocaleString`). The
/// engine joined a snapshot of the elements taken before any user code ran.
#[test]
fn join_reads_elements_after_user_code_live() {
    let src = r#"
        var r = [];
        var f = [{ toString() { f.length = 1; return "x"; } }, "y", "z"]; r.push(f.join());
        var g = [{ toString() { g[2] = "changed"; return "a"; } }, "b", "c"]; r.push(g.join("-"));
        var t = [{ toLocaleString() { t.length = 1; return "L"; } }, 5, 6]; r.push(t.toLocaleString());
        var u = [1, { toLocaleString() { u[2] = { toLocaleString() { return "new"; } }; return "m"; } }, 3];
        r.push(u.toLocaleString());
        var p = [{ toString() { Array.prototype[2] = "proto"; p.length = 2; p.length = 3; return "s"; } }, 1, 2];
        r.push(p.join()); delete Array.prototype[2];
        r.join("|")
    "#;
    assert_eq!(run(src), "x,,|a-b-changed|L,,|1,m,new|s,1,proto");
}

/// A join cycle through more than one array (`a = [b]; b = [a]`) renders the
/// revisited array as `""`, as a direct self-reference already did, matching
/// every web engine. Each level is a native-to-native call with no call-depth
/// guard, so the engine recursed until the native stack overflowed and the
/// process aborted.
#[test]
fn join_cycle_through_several_arrays_renders_empty() {
    let src = r#"
        var r = [];
        var a = [1]; var b = [a]; a.push(b); r.push(String(a), a.join("-"), a.toLocaleString(), String([a]));
        var n = [1, [2, [3, [4]]]]; n[1][1][1].push(n); r.push(String(n));
        var s = [1]; s.push(s); r.push(String(s), [s, s].join());
        var w = [[1, 2], [3]]; r.push(String(w), String([w, w]));
        r.join("|")
    "#;
    assert_eq!(run(src), "1,|1-|1,|1,|1,2,3,4,|1,|1,,1,|1,2,3|1,2,3,1,2,3");
}

/// `bind` builds the bound name `"bound " + targetName` as a rope join: a
/// chain of re-binds stays linear (it copied every name, quadratic in the
/// chain length) and a lone surrogate in the target's name survives (it was
/// replaced by U+FFFD).
#[test]
fn bound_function_name_is_a_rope_join() {
    let src = r#"
        var f = function () { return 7; };
        for (var i = 0; i < 20000; i++) f = f.bind(null);
        var k = function () {}; Object.defineProperty(k, "name", { value: "a\uD800b" });
        var n = k.bind().name;
        var g = function () {}; Object.defineProperty(g, "name", { value: 42 });
        [f.name.length, f.name.slice(0, 12), n.length, n.charCodeAt(7), JSON.stringify(g.bind().name)].join()
    "#;
    assert_eq!(run(src), r#"120001,bound bound ,9,55296,"bound ""#);
}

/// `at`/`with` count from the array's real `length`, even when it lies past
/// the dense store (`a.length = 2**32 - 1`, or an index set beyond the dense
/// cap): `at(-1)` read the last *stored* element, and `with` built an array
/// of the stored elements only. `with` on such a length is now the engine's
/// "Invalid array length" RangeError rather than a short array.
#[test]
fn at_and_with_honor_a_length_past_the_dense_store() {
    let src = r#"
        function S(v) { return v === undefined ? "u" : String(v); }
        function k(f) { try { return S(f()); } catch (e) { return e.constructor.name; } }
        var L = 2 ** 32 - 1;
        function mk() { var a = [1, 2, 3]; a.length = L; return a; }
        var s = []; s[2e8] = "x";
        [k(() => mk().at(-1)), k(() => mk().at(-L)), k(() => mk().at(2)),
         k(() => { var a = mk(); a[L - 1] = "last"; return a.at(-1); }),
         k(() => mk().with(-1, 9).length), k(() => s.at(-1)), k(() => s.at(0)),
         k(() => [1, 2, 3].at(-1))].join()
    "#;
    assert_eq!(run(src), "u,1,3,last,RangeError,x,u,3");
}

/// A user String key that starts with NUL is an ordinary key: it enumerates,
/// serializes and round-trips through every key path, distinct from the
/// engine's internal `"\0…"` slots (which used to swallow `"\0a"`-style names
/// from `Object.keys`, `for-in`, `JSON.stringify` and `Reflect.ownKeys`).
#[test]
fn nul_prefixed_string_keys_are_ordinary_keys() {
    let src = r#"
        var esc = function (a) { return JSON.stringify(a); };
        var ks = ["\0a", "\0", "\0\0", "\0#x", "\0sym:1", "\0prim", "\0\v", "a\0b"];
        var o = {};
        for (var i = 0; i < ks.length; i++) o[ks[i]] = i;
        var fi = []; for (var k in o) fi.push(k);
        var lit = { "\0lit": 1, ["\0comp"]: 2 };
        var parsed = JSON.parse('{"\\u0000p":1,"\\u0000sym:2":2}');
        var d = {}; Object.defineProperty(d, "\0d", { value: 1, enumerable: true });
        var trap = [];
        var px = new Proxy({ "\0t": 1 }, { get: function (t, k) { trap.push(k); return t[k]; } });
        px["\0t"];
        var hits = ks.filter(function (k) { return k in o && o.hasOwnProperty(k) && o[k] === ks.indexOf(k); }).length;
        [esc(Object.keys(o)), esc(fi), esc(Reflect.ownKeys(o)), esc(o), esc(Object.keys(lit)),
         esc(Object.keys(parsed)), esc(Object.keys(d)), esc(trap), hits,
         esc(Object.keys(JSON.parse(JSON.stringify(o))))].join("|")
    "#;
    let keys = r#"["\u0000a","\u0000","\u0000\u0000","\u0000#x","\u0000sym:1","\u0000prim","\u0000\u000b","a\u0000b"]"#;
    let obj = r#"{"\u0000a":0,"\u0000":1,"\u0000\u0000":2,"\u0000#x":3,"\u0000sym:1":4,"\u0000prim":5,"\u0000\u000b":6,"a\u0000b":7}"#;
    let want = [
        keys,
        keys,
        keys,
        obj,
        r#"["\u0000lit","\u0000comp"]"#,
        r#"["\u0000p","\u0000sym:2"]"#,
        r#"["\u0000d"]"#,
        r#"["\u0000t"]"#,
        "8",
        keys,
    ]
    .join("|");
    assert_eq!(run(src), want);
}

/// No String key can name an internal slot: a guessed private-name storage key
/// neither reads nor overwrites `#x` nor passes its brand check, a
/// `"\0sym:<id>"` string does not alias the Symbol with that id, and a
/// `"\0prim"` / `"\0PromiseState"` own property does not make an object a
/// primitive wrapper or a promise.
#[test]
fn string_keys_cannot_forge_internal_slots() {
    let src = r#"
        class A { #x = 1; static get(o) { return o.#x; } static has(o) { return #x in o; } }
        var a = new A(), b = {};
        for (var i = 0; i < 4000; i++) {
            var k = "\0#x@v" + i.toString(16);
            a[k] = 42; a[k + "f"] = 42; b[k] = 1; b[k + "f"] = 1;
        }
        var forged;
        try { A.get(b); forged = "read"; } catch (e) { forged = e instanceof TypeError; }
        var c = {};
        for (var j = 0; j < 100; j++) c["\0sym:" + j] = function () { return { next: function () { return { done: true }; } }; };
        var iter;
        try { for (var _ of c); iter = "iterated"; } catch (e) { iter = e instanceof TypeError; }
        var w = { "\0prim": 5 };
        var n = new Number(3); n["\0prim"] = 9;
        var pr;
        try { Promise.prototype.then.call({ "\0PromiseState": 1 }); pr = "then"; } catch (e) { pr = e instanceof TypeError; }
        [A.get(a), A.has(b), forged, iter, Object.getOwnPropertySymbols(c).length,
         Object.prototype.toString.call(w), n.valueOf(), pr].join()
    "#;
    assert_eq!(run(src), "1,false,true,true,0,[object Object],3,true");
}

/// A Symbol produced by an object key's `@@toPrimitive` is still that Symbol
/// (the host's ToPropertyKey hands the VM the key *value*, not its storage
/// string), and functions named after NUL string keys keep the key's text.
#[test]
fn key_values_round_trip_symbols_and_names() {
    let src = r#"
        var s = Symbol("k");
        var o = {}; o[{ [Symbol.toPrimitive]: function () { return s; } }] = 1;
        var m = { "\0m": function () {}, get "\0g"() { return 1; }, ["\0c"]: () => 0 };
        class K { static "\0sm"() {} "\0f" = function () {}; }
        [o[s], Object.getOwnPropertySymbols(o).length, Object.keys(o).length,
         JSON.stringify([m["\0m"].name, Object.getOwnPropertyDescriptor(m, "\0g").get.name,
                         m["\0c"].name, K["\0sm"].name, new K()["\0f"].name])].join("|")
    "#;
    assert_eq!(
        run(src),
        r#"1|1|0|["\u0000m","get \u0000g","\u0000c","\u0000sm","\u0000f"]"#
    );
}

/// The `Array.prototype` built-ins on a real array whose `length` lies past
/// its dense store (`a.length = 2**32 - 1`) run their index-by-index
/// algorithms against the real `length` (they took the dense store's size,
/// so `fill(7, -1)` wrote index 2 and `slice(-2)` returned the last two
/// *stored* elements), stepping over the absent region past the dense store
/// so each still finishes at once. `delete` of an element stored past the
/// dense cap removes it (it was a silent no-op), and such an element on an
/// array *prototype* is inherited (it read as `undefined`).
#[test]
fn array_builtins_honor_a_length_past_the_dense_store() {
    let src = r#"
        var L = 2 ** 32 - 1;
        function mk() { var a = [1, 2, 3]; a.length = L; return a; }
        function K(a) { return Object.keys(a).map(function (k) { return k + "=" + a[k]; }).join(",") + "|" + a.length; }
        var r = [];
        r.push(K(mk().slice(-2)), K(mk().slice(0, 5)));
        r.push(mk().indexOf(3, -1), mk().includes(3, -2), mk().includes(undefined));
        var a = mk(); a[L - 3] = 3; r.push(a.lastIndexOf(3), a.lastIndexOf(3, -4));
        a = mk(); a.fill(7, -1); r.push(K(a));
        a = mk(); a[L - 1] = 9; a.copyWithin(0, L - 2); r.push(K(a));
        a = mk(); a[L - 1] = 9; var s = a.splice(1, 1); r.push(K(s), K(a));
        a = mk(); a[L - 2] = 5; s = a.splice(0); r.push(K(s), K(a));
        a = mk(); a[L - 2] = "r"; a.reverse(); r.push(K(a));
        a = mk(); a[L - 2] = 0; a.sort(); r.push(K(a));
        a = mk(); a[L - 1] = 4; r.push(a.shift(), K(a));
        a = mk(); a.length = L - 1; r.push(a.unshift(0), K(a));
        a = mk(); a[L - 1] = 5; var seen = []; a.forEach(function (v, i) { seen.push(i); });
        r.push(seen.join(" "), a.reduce(function (x, y) { return x + y; }));
        a = mk(); a[L - 2] = 0; r.push(delete a[L - 2], K(a));
        var p = []; p[L - 2] = "P"; var b = []; Object.setPrototypeOf(b, p);
        r.push(b[L - 2], Object.create(p)[L - 2]);
        r.join(" ; ")
    "#;
    assert_eq!(
        run(src),
        "|2 ; 0=1,1=2,2=3|5 ; -1 ; false ; true ; 4294967292 ; 2 ; \
         0=1,1=2,2=3,4294967294=7|4294967295 ; 1=9,2=3,4294967294=9|4294967295 ; \
         0=2|1 ; 0=1,1=3,4294967293=9|4294967294 ; \
         0=1,1=2,2=3,4294967293=5|4294967295 ; |0 ; \
         1=r,4294967292=3,4294967293=2,4294967294=1|4294967295 ; \
         0=0,1=1,2=2,3=3|4294967295 ; 1 ; 0=2,1=3,4294967293=4|4294967294 ; \
         4294967295 ; 0=0,1=1,2=2,3=3|4294967295 ; 0 1 2 4294967294 ; 11 ; \
         true ; 0=1,1=2,2=3|4294967295 ; P ; P"
    );
}

/// A mutator on an array whose `length` is non-writable still performs every
/// element read, move and delete its algorithm makes before the final
/// `Set(O, "length", …)` throws: `shift` moved the elements down, `pop`
/// deleted the last one, and `splice` throws even when the length would not
/// change (the dense fast paths threw up front, leaving the array untouched,
/// and `splice` with an unchanged length did not throw at all).
#[test]
fn mutators_move_elements_before_a_readonly_length_throws() {
    let src = r#"
        function show(a) { var s = []; for (var i = 0; i < a.length; i++) s.push(i in a ? a[i] : "_"); return a.length + "[" + s.join(",") + "]"; }
        function ro() { var a = [0, 1, 2, 3]; Object.defineProperty(a, "length", { writable: false }); return a; }
        var r = [];
        [function (a) { return a.shift(); }, function (a) { return a.pop(); },
         function (a) { return a.splice(1, 1); }, function (a) { return a.splice(1, 1, 8); },
         function (a) { return a.splice(0, 0); }].forEach(function (f) {
            var a = ro(), e = "ok";
            try { f(a); } catch (x) { e = x.constructor.name; }
            r.push(e + show(a));
        });
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        "TypeError4[1,2,3,_] TypeError4[0,1,2,_] TypeError4[0,2,3,_] TypeError4[0,8,2,3] TypeError4[0,1,2,3]"
    );
}

/// `Object.groupBy`/`Map.groupBy` step the iterable one value at a time: a
/// callback that throws stops the iteration and closes the iterator, rather
/// than every value having been drawn first (and the iterator left open).
#[test]
fn group_by_closes_the_iterator_when_the_callback_throws() {
    let src = r#"
        var log = [];
        function it() {
            var i = 0;
            return { [Symbol.iterator]() { return this; },
                     next() { log.push("n" + i); return i < 5 ? { value: i++, done: false } : { done: true }; },
                     return() { log.push("R"); return {}; } };
        }
        var r = [];
        [Object.groupBy, Map.groupBy].forEach(function (g) {
            log = [];
            try { g(it(), function (v) { if (v === 2) throw 0; return v; }); } catch (e) { log.push("E"); }
            r.push(log.join(""));
        });
        var a = [1, 2, 3];
        var keys = Object.keys(Object.groupBy(a, function (v) { if (a.length < 5) a.push(v * 10); return v; }));
        r.push(keys.join(), String([...Map.groupBy([-0, 0], function (v) { return v; }).keys()].map(function (k) { return 1 / k; })));
        r.join(" ")
    "#;
    assert_eq!(run(src), "n0n1n2RE n0n1n2RE 1,2,3,10,20 Infinity");
}

/// Lowering an array's `length` deletes the elements past it together with
/// their attribute overrides: an element the dense store holds keeps a
/// non-writable / non-enumerable override as a mark on its key alone, which
/// survived, so the index re-created after `length` grew back was still
/// non-writable (a strict write threw) or hidden from `Object.keys`.
#[test]
fn length_shrink_drops_the_attributes_of_deleted_elements() {
    let src = r#"
        "use strict";
        var r = [];
        var a = [0, 1, 2, 3, 4, 5]; Object.defineProperty(a, 4, { writable: false });
        a.length = 2; a.length = 6;
        try { a[4] = 9; r.push(a[4], JSON.stringify(Object.getOwnPropertyDescriptor(a, 4))); } catch (e) { r.push(e.constructor.name); }
        var b = [0, 1, 2, 3, 4, 5]; Object.defineProperty(b, 5, { enumerable: false });
        b.length = 3; b[5] = 1; r.push(Object.keys(b).join());
        var c = [0, 1, 2, 3, 4, 5]; Object.defineProperty(c, 3, { writable: false });
        c.length = 1;
        try { c.push(7, 8, 9); r.push(c.join()); } catch (e) { r.push(e.constructor.name); }
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        r#"9 {"value":9,"writable":true,"enumerable":true,"configurable":true} 0,1,2,5 0,7,8,9"#
    );
}

/// A hot `new` of a class whose constructor reads a captured binding (its
/// own class name) at script top level: the compiled construct sequence's
/// allocation helper can grow the heap, moving every cell — the
/// constructor's, whose inline captures the site had cached a pointer
/// into — so the callee then read its capture through a dangling pointer
/// (a segfault under the JIT). The cached pointer is now used only while the
/// prototype epoch (bumped by every move) is unchanged after the allocation.
#[test]
fn hot_construct_reads_captures_after_the_heap_grows() {
    let src = r#"
        class A { constructor() { this.t = A; } }
        class B extends A { constructor() { super(); this.u = B; } }
        var ok = 0;
        for (var i = 0; i < 20000; i++) { var a = new A(), b = new B(); if (a.t === A && b.u === B && b.t === A) ok++; }
        ok
    "#;
    assert_eq!(run(src), "20000");
}

/// ToPrimitive runs OrdinaryToPrimitive on every object: a RegExp, Map, Set,
/// WeakMap or Promise (objects without plain keys) was returned as-is and
/// then rendered by the engine's display form, so `re + ""` ignored a
/// replaced `RegExp.prototype.toString` and showed the source unescaped
/// (`/a/b/` for `new RegExp("a/b")`), and `new WeakMap() + ""` was
/// `"[object Map]"`.
#[test]
fn to_primitive_runs_the_methods_of_keyless_objects() {
    let src = r#"
        var r = [new RegExp("a/b") + "", new WeakMap() + "", new Set() + "", Promise.resolve() + ""];
        RegExp.prototype.toString = function () { return "RT"; };
        Map.prototype.valueOf = function () { return 42; };
        r.push(/x/ + "", new Map() + 1, `${/y/}`);
        r.join(" ")
    "#;
    assert_eq!(
        run(src),
        "/a\\/b/ [object WeakMap] [object Set] [object Promise] RT 43 RT"
    );
}

/// `parseInt` rounds a long decimal (or power-of-two radix) digit string to
/// the nearest Number once, as `Number(…)` does: the digit-by-digit
/// accumulation rounded at every step past 2^53, so
/// `parseInt("68826266662840068")` was 68826266662840070, not
/// 68826266662840060.
#[test]
fn parse_int_rounds_long_digit_strings_once() {
    let src = r#"
        var ss = ["68826266662840068", "123456789012345678", "-9007199254740993", "4246262060842220800460422"];
        var r = ss.map(function (s) { return parseInt(s) === Number(s); });
        r.push(parseInt("20000000000001", 16) === 0x20000000000001, parseInt("1" + "0".repeat(60) + "1", 2) === 2 ** 61,
               parseInt("100000000000000000000000000000000000000000000000000000001", 2) === 2 ** 56,
               parseInt("f".repeat(300), 16), parseInt("12ab", 10), parseInt("  -0x1F"), parseInt("z", 36));
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,true,true,true,true,true,true,Infinity,12,-31,35"
    );
}

/// `join`/`toString`/`toLocaleString` on an array whose `length` lies past
/// its dense store write a separator between every pair of indices below
/// the real `length`: with `","` that is past the longest string, the
/// RangeError (they joined the dense elements alone, `"1,2,3"`); with `""`
/// the elements stored past the dense cap are included (they were dropped).
#[test]
fn join_honors_a_length_past_the_dense_store() {
    let src = r#"
        var L = 2 ** 32 - 1;
        function mk(n) { var a = [1, 2, 3]; a.length = n; return a; }
        function t(f) { try { return f(); } catch (e) { return e.constructor.name; } }
        var b = mk(200000000); b[150000000] = "m"; b[199999999] = "z";
        var s = mk(L); s[L - 1] = s;
        [t(() => mk(L).join()), t(() => mk(L).toString()), t(() => mk(L).toLocaleString()),
         t(() => mk(L).join("")), t(() => b.join("")), t(() => s.join(""))].join(" ")
    "#;
    assert_eq!(run(src), "RangeError RangeError RangeError 123 123mz 123");
}

/// `map`/`filter`/`flat`/`flatMap`/`concat` on an array whose `length` lies
/// past its dense store visit the elements stored past the dense cap and
/// take the real `length` (they saw the dense elements alone: `map` gave a
/// length-3 result, `concat` dropped the tail), stepping over the absent
/// region (each case is a few ms over up to 2**32 - 1 indices). A callback
/// that adds or deletes a later index is honored; `concat`'s result past
/// 2**32 - 1 is the final `Set(A, "length")` RangeError.
#[test]
fn map_filter_flat_concat_honor_a_length_past_the_dense_store() {
    let src = r#"
        function t(f) { try { return String(f()); } catch (e) { return e.constructor.name; } }
        var a = [1, 2, 3]; a.length = 2 ** 32 - 1; a[4000000000] = 9;
        var b = [1, , 3]; b[500000000] = 7; b.length = 600000000;
        var c = [1, 2]; c.length = 1000000000;
        [t(() => a.map(x => x * 2).length), t(() => Object.keys(a.map(x => x * 2))),
         t(() => a.filter(x => x > 1)), t(() => a.flat()), t(() => a.flatMap(x => [x, x])),
         t(() => b.concat([8]).length), t(() => Object.keys(b.concat([8], b))),
         t(() => [0].concat(a)), t(() => [[1, a], b].flat(2).length),
         t(() => Object.keys(c.map((x, i) => { if (i == 0) c[900000000] = 5; return x; }))),
         t(() => { var d = [1, 2]; d[500000000] = 3; d.length = 600000000;
                   return d.filter((x, i) => { if (i == 0) delete d[500000000]; return true; }); }),
        ].join(" ")
    "#;
    assert_eq!(
        run(src),
        "4294967295 0,1,2,4000000000 2,3,9 1,2,3,9 1,1,2,2,3,3,9,9 600000001 \
         0,2,500000000,600000000,600000001,600000003,1100000001 RangeError 8 \
         0,1,900000000 1,2"
    );
}

/// `JSON.stringify` and the `JSON.parse` reviver walk are bounded by the real
/// native stack, not a nesting count: 10,000 levels serialize (they stopped
/// at 2,000 with a RangeError, and a reviver's parse with a SyntaxError),
/// with and without a replacer, an indent or a property list; a cycle deep
/// inside is still the TypeError; a reviver sees every level.
#[test]
fn json_depth_is_bounded_by_the_stack_not_a_count() {
    let src = r#"
        function k(f) { try { return String(f()); } catch (e) { return e.constructor.name; } }
        function nest(n) { var a = []; for (var i = 0; i < n; i++) a = [a]; return a; }
        function onest(n) { var a = {}; for (var i = 0; i < n; i++) a = {a: a}; return a; }
        var N = 10000, s = "[".repeat(N) + "]".repeat(N), cnt = 0;
        var c = nest(3000), inner = c;
        for (var i = 0; i < 2500; i++) inner = inner[0];
        inner.push(c);
        [k(() => JSON.stringify(nest(N)).length), k(() => JSON.stringify(onest(N)).length),
         k(() => JSON.stringify(nest(N), (k, v) => v).length),
         k(() => JSON.stringify(onest(N), ["a"]).length),
         k(() => JSON.stringify(nest(N), null, 1).length > N),
         k(() => JSON.stringify(JSON.parse(s, function (k, v) { cnt++; return v; })).length),
         cnt, k(() => JSON.stringify(c))].join()
    "#;
    let out = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            crate::stack::set_thread_stack_size(256 * 1024 * 1024);
            run(src)
        })
        .expect("spawn")
        .join()
        .expect("join");
    assert_eq!(out, "20002,60002,20002,60002,true,20000,10000,TypeError");
}

/// Deeply nested functions, arrows and classes compile in linear time (each
/// nested function rescanned its whole body for captures, every function
/// copied the source text it encloses, and an arrow-head lookahead rescanned
/// every nested parenthesis: ~10 s at 10,000 levels), with the same
/// captures: through every level, past shadowing, into direct eval, `with`,
/// a nested arrow's `arguments` and `this`.
#[test]
fn deeply_nested_functions_compile_linearly_with_the_same_captures() {
    let src = r#"
        function gen(n, leaf) {
            var s = "";
            for (var i = 0; i < n; i++) s += "function f" + i + "(a" + i + ") { var v" + i + " = a" + i + " * 2; return ";
            s += leaf;
            for (var i = 0; i < n; i++) s += "; }";
            return s;
        }
        function wrap(n, open, leaf, close) { return open.repeat(n) + leaf + close.repeat(n); }
        var n = 1000, out = [];
        var g = new Function(gen(n, "function () { return v0 + v500 + a999; }") + "; return f0;")()(1);
        for (var i = 1; i < n; i++) g = g(i + 1);
        out.push(g());
        var arrows = "";
        for (var i = 0; i < n; i++) arrows += "(x" + i + ") => ";
        var h = eval(arrows + "[x0, x499, x999].join('-')");
        for (var i = 0; i < n; i++) h = h(i);
        out.push(h);
        var e = "";
        for (var i = 0; i < 100; i++) e += "(function (b" + i + ") { return ";
        var fe = eval(e + "eval('b0 + b50 + b99')" + "; })".repeat(100));
        for (var i = 0; i < 99; i++) fe = fe(i + 1);
        out.push(fe(100));
        out.push(eval("(function () { var o = {p: 7}, q = 3; return " +
            wrap(200, "(function () { return ", "(function () { with (o) { return p + q; } })()", "; })()") + "; })()"));
        out.push(eval("(function () { return " + wrap(200, "(() => ", "arguments[1]", ")()") + "; })(5, 6)"));
        out.push(eval("({ v: 42, m() { return " + wrap(200, "(() => ", "this.v", ")()") + "; } }).m()"));
        out.push(eval("(() => { let z = 'z'; return " +
            wrap(200, "new (class { m() { return ", "z + 1", "; } })().m()") + "; })()"));
        out.push(eval("(function (x) { return ((x) => () => x)(9)(); })(1)"));
        var k = (u) => (v) => u + v;
        out.push(String(k(1)), k(1)(2));
        out.join(" | ")
    "#;
    let out = std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            crate::stack::set_thread_stack_size(256 * 1024 * 1024);
            run(src)
        })
        .expect("spawn")
        .join()
        .expect("join");
    assert_eq!(
        out,
        "2004 | 0-499-999 | 152 | 10 | 6 | 42 | z1 | 9 | (v) => u + v | 3"
    );
}

/// An `Intl` object's internal slots are invisible to scripts: no own keys
/// (`Reflect.ownKeys(new Intl.NumberFormat())` listed ten names), no `in`, no
/// `Get` (`nf.style` was `"decimal"`), and a Segments object is an ordinary
/// object inheriting `containing`/`@@iterator` (it was an array of the
/// segments with those as own properties), whose methods reject a foreign
/// receiver. The formatters still work, frozen too.
#[cfg(feature = "intl")]
#[test]
fn intl_internal_slots_are_not_properties() {
    let src = r#"
        var I = Intl, objs = [new I.Collator("en"), new I.DateTimeFormat("en"),
            new I.DisplayNames("en", { type: "region" }), new I.DurationFormat("en"),
            new I.ListFormat("en"), new I.Locale("en-US"), new I.NumberFormat("en"),
            new I.PluralRules("en"), new I.RelativeTimeFormat("en"), new I.Segmenter("en"),
            new I.Segmenter("en").segment("ab cd")];
        var keys = objs.map(o => Reflect.ownKeys(o).length).join("");
        var nf = new I.NumberFormat("en"), seg = new I.Segmenter("en").segment("ab cd");
        var proto = Object.getPrototypeOf(seg);
        function k(f) { try { return String(f()); } catch (e) { return e.constructor.name; } }
        // (An `undefined` joins as the empty string.)
        [keys, "style" in nf, nf.style, nf.numberingSystem, new I.Collator("en").usage,
         Array.isArray(seg), JSON.stringify(seg), Object.getPrototypeOf(proto) === Object.prototype,
         Reflect.ownKeys(proto).map(String).join("/"), proto.containing.name, proto[Symbol.iterator].name,
         [...seg].map(s => s.segment).join("/"), seg.containing(3).segment,
         k(() => proto.containing.call({}, 0)), k(() => proto[Symbol.iterator].call([])),
         nf.format(1234.5), Object.freeze(nf) && nf.format(5), new I.ListFormat("en").format(["a", "b"]),
         new I.DateTimeFormat("en", { timeZone: "UTC" }).format(0)].join(" ")
    "#;
    assert_eq!(
        run(src),
        "00000000000 false    false {} true \
         containing/Symbol(Symbol.iterator) containing [Symbol.iterator] a/b/ /c/d c \
         TypeError TypeError 1,234.5 5 a and b 1/1/1970"
    );
}

/// A String key holding a lone surrogate is its own key: `"\uD800"`,
/// `"\uDC00"` and `"\uFFFD"` stay three properties, and every key path (literal
/// and computed keys, JSON.parse/stringify, enumeration, Proxy traps, Symbol
/// descriptions, the global symbol registry and the function names derived
/// from keys) keeps the exact code units. Keys used to be lossy UTF-8, folding
/// every lone surrogate into U+FFFD. The encoded form cannot be forged by a
/// string that spells it.
#[test]
fn lone_surrogate_keys_keep_their_code_units() {
    let src = r#"
        var c = function (s) { var r = []; for (var i = 0; i < s.length; i++) r.push(s.charCodeAt(i).toString(16)); return r.join(" "); };
        var H = "\uD800", L = "\uDC00";
        var o = {}; o[H] = 1; o[L] = 2; o["\uFFFD"] = 3;
        var lit = { "\uD800": 4, [L + "x"]: 5 };
        var p = JSON.parse('{"\\ud800":6,"\\udc00":7}');
        var pair = {}; pair[H + L] = 8;
        var fo = { [H]: function () {}, get [L]() { return 0; } };
        var seen = [];
        var px = new Proxy({}, { get: function (t, k) { seen.push(c(k)); return 0; } });
        px[L];
        var s = Symbol(H);
        var z = {}; z["\0\x01"] = 1; z["\x01" + H] = 2; z["\0\x01" + H] = 3; z["\0\x01d800"] = 4;
        [Object.keys(o).map(c).join(), [o[H], o[L], H in o, "\uD801" in o].join(),
         Object.keys(lit).map(c).join(), [p[H], p[L]].join(), pair["\u{10000}"],
         JSON.stringify(o).length, c(fo[H].name), c(Object.getOwnPropertyDescriptor(fo, L).get.name),
         seen.join(), c(s.description), c(s.toString()), Symbol.for(H) === Symbol.for(L),
         c(Symbol.keyFor(Symbol.for(L))), Symbol("\0nodesc").description === "\0nodesc",
         Object.keys(z).map(function (k) { return c(k) + "=" + z[k]; }).join()].join("|")
    "#;
    assert_eq!(
        run(src),
        "d800,dc00,fffd|1,2,true,false|d800,dc00 78|6,7|8|29|d800|67 65 74 20 dc00|dc00|d800|\
         53 79 6d 62 6f 6c 28 d800 29|false|dc00|true|0 1=1,1 d800=2,0 1 d800=3,0 1 64 38 30 30=4"
    );
}

/// The storage-key codec for lone surrogates round-trips every UTF-16 shape
/// and stays injective against strings that spell its encoding.
#[test]
fn wtf_key_codec_round_trips() {
    let cases: [&[u16]; 9] = [
        &[0xD800],
        &[0xDC00],
        &[0x41, 0xDBFF, 0x42],
        &[0xD800, 0xDC00],
        &[0x01, 0xD800, 0x01],
        &[0x00, 0xDFFF],
        &[0x00, 0x01, 0xD800],
        &[0xDC00, 0xD800],
        &[0x61],
    ];
    let mut keys = alloc::vec::Vec::new();
    for units in cases {
        let bytes = crate::wtf8::from_utf16(units);
        let key = crate::realm::user_key_wtf8(&bytes);
        assert!(!crate::realm::is_internal_key(&key));
        let back: alloc::vec::Vec<u16> =
            crate::wtf8::utf16_units(&crate::realm::key_wtf8(&key)).collect();
        assert_eq!(back, units);
        assert!(!keys.contains(&key));
        keys.push(key);
    }
    // A well-formed string never takes the encoded form, even one that spells it.
    for s in ["\0\u{1}d800", "\u{1}d800", "\0\u{1}\u{1}d800"] {
        let key = crate::realm::user_key_wtf8(s.as_bytes());
        assert!(!crate::realm::is_wtf_key(&key));
        assert!(!keys.contains(&key));
    }
}

/// A write far past an array's dense store, or a `length` set far past it,
/// leaves the store small (the elements live sparsely) instead of allocating
/// hundreds of megabytes of holes (`a[1e8 - 1] = 1` used to allocate 800 MB),
/// and the array behaves exactly as a dense holey one: reads, enumeration
/// order, the prototype walk for an absent index, descriptors, iteration,
/// `length` lowering, and dense growth up to a sparse element.
#[test]
fn far_array_writes_stay_sparse() {
    let src = r#"
        var a = []; a[1e8 - 1] = 1;
        var b = [1, 2]; b.length = 1e8; b[1e8 - 2] = "x";
        var c = new Array(5e7); c[3] = "c";
        var F = 1200000, d = []; d[F] = "s"; d[F + 3] = "t";
        for (var i = 0; i < 10; i++) d[i] = i;
        var e = []; e[3e6] = 9; e[2e6] = 8; e.x = 1; e[1] = 7;
        Array.prototype[2500000] = "p";
        var hole = [e[2500000], 2500000 in e, e.hasOwnProperty(2500000)];
        delete Array.prototype[2500000];
        var g = []; g[2e6] = 5; var sp = [...g];
        var h = [0, 1]; h[2e6] = 2; h.length = 2;
        [a.length, a[1e8 - 1], (1e8 - 2) in a, b.length, b[1e8 - 2], b[1], c.length, c[3],
         d.length, d[F], d[F + 3], d[9], Object.keys(d).length, JSON.stringify(Object.keys(e)),
         JSON.stringify(hole), JSON.stringify(Object.getOwnPropertyDescriptor(g, 2e6)),
         sp.length, sp[2e6], h.length, h[2e6], JSON.stringify(h)].join("|")
    "#;
    assert_eq!(
        run(src),
        "100000000|1|false|100000000|x|2|50000000|c|1200004|s|t|9|12|\
         [\"1\",\"2000000\",\"3000000\",\"x\"]|[\"p\",true,false]|\
         {\"value\":5,\"writable\":true,\"enumerable\":true,\"configurable\":true}|\
         2000001|5|2||[0,1]"
    );
    // The dense stores stay small.
    let program = Parser::parse_program(
        "var a = []; a[1e8 - 1] = 1; var b = [1]; b.length = 1e8; b[1e8 - 2] = 2; [a, b]",
    )
    .expect("parse");
    let mut interp = Interp::new();
    let v = interp.run(&program).expect("exec");
    let realm = interp.realm();
    let pair = realm
        .array_elements(Handle::from_raw(v.as_handle().unwrap()))
        .unwrap()
        .to_vec();
    for x in pair {
        let h = Handle::from_raw(x.as_handle().unwrap());
        assert!(realm.array_elements(h).unwrap().len() < 16);
        assert_eq!(realm.array_length(h), Some(100_000_000));
    }
}

/// `caseFirst: "upper"` (or `-u-kf-upper`) orders an uppercase letter before
/// its lowercase form; the option was accepted and reported but the comparison
/// kept the default lowercase-first order. `numeric` and `caseFirst` are
/// relevant extension keys here, so resolvedOptions reports them by default.
#[cfg(feature = "intl")]
#[test]
fn collator_case_first_upper_orders_uppercase_first() {
    let src = r#"
        var up = new Intl.Collator("en", { caseFirst: "upper" });
        var upc = new Intl.Collator("en", { caseFirst: "upper", sensitivity: "case" });
        var lo = new Intl.Collator("en", { caseFirst: "lower" });
        var ro = new Intl.Collator("en").resolvedOptions();
        [up.compare("a", "A"), up.compare("ab", "Ab"), up.compare("aB", "ab"), up.compare("a", "B"),
         upc.compare("a", "A"), lo.compare("a", "A"),
         new Intl.Collator("en-u-kf-upper").compare("a", "A"),
         ["b", "A", "a", "B"].sort(up.compare).join(""),
         ro.numeric, ro.caseFirst].join()
    "#;
    assert_eq!(run(src), "1,1,-1,-1,1,-1,1,AaBb,false,false");
}

/// Two NumberFormat rounding paths dropped or kept the wrong digits:
/// `roundingPriority` picking the significant-digit result kept its trailing
/// zeros (ToRawPrecision cuts them down to minimumSignificantDigits), and the
/// default compact notation rendered a value below 1e-6 as `0` (its mantissa was
/// rendered at six fraction digits before the two-significant-digit re-round).
#[cfg(feature = "intl")]
#[test]
fn number_format_significant_results_keep_the_right_digits() {
    let src = r#"
        var lp = new Intl.NumberFormat("en", { roundingPriority: "lessPrecision", maximumSignificantDigits: 2, maximumFractionDigits: 3 });
        var lp2 = new Intl.NumberFormat("en", { roundingPriority: "lessPrecision", minimumSignificantDigits: 2, maximumSignificantDigits: 2, maximumFractionDigits: 3 });
        var c = new Intl.NumberFormat("en", { notation: "compact" });
        [lp.format(1.005), lp.format(1.04), lp.format(1.5), lp2.format(1),
         c.format(1e-7), c.format(1.23e-7), c.format(-5e-8), c.format(0.000123), c.format(1234)].join(" ")
    "#;
    assert_eq!(
        run(src),
        "1 1 1.5 1.0 0.0000001 0.00000012 -0.00000005 0.00012 1.2K"
    );
}

/// `Intl.DisplayNames` of a language tag looked up only its primary subtag, so
/// `en-US`, `en-GB` and `en` were all "English". The region (and script and
/// variants) now qualify the name, and `dialect` uses a CLDR dialect name when
/// the display locale has one, not the crate's English fallback.
#[cfg(feature = "intl")]
#[test]
fn display_names_language_keeps_its_region() {
    let src = r#"
        var d = new Intl.DisplayNames("en", { type: "language" });
        var s = new Intl.DisplayNames("en", { type: "language", languageDisplay: "standard" });
        var de = new Intl.DisplayNames("de", { type: "language" });
        [d.of("en"), d.of("en-GB"), d.of("es-419"), s.of("es-419"), d.of("zh-Hans-CN"),
         s.of("ca-ES-valencia"), de.of("es-419") === "Spanisch (Lateinamerika)", d.of("xx-US")].join("|")
    "#;
    assert_eq!(
        run(src),
        "English|English (United Kingdom)|Latin American Spanish|Spanish (Latin America)|\
         Chinese (Hans, China)|Catalan (Spain, valencia)|true|xx-US"
    );
}

/// Engineering and explicit-precision compact notation round their mantissa on
/// its decimal value: a mantissa that rounds up to 1000 moves to the next
/// exponent (`999.9999` was `100E1` and `1000` instead of `1E3` and `1K`), and
/// a directional mode no longer rounds the binary expansion (`floor` of 999.4
/// was `999.399E0`).
#[cfg(feature = "intl")]
#[test]
fn number_format_mantissa_rounds_on_decimal_digits() {
    let src = r#"
        function f(o, v) { return new Intl.NumberFormat("en", o).format(v); }
        [f({ notation: "engineering" }, 999.9999), f({ notation: "engineering" }, -999999.9),
         f({ notation: "engineering", maximumSignificantDigits: 2 }, 0.99999),
         f({ notation: "engineering", roundingMode: "floor" }, 999.4),
         f({ notation: "engineering", roundingMode: "ceil" }, 999.5),
         f({ notation: "compact", maximumSignificantDigits: 2 }, 999.9999),
         f({ notation: "compact", minimumFractionDigits: 1 }, 999949),
         f({ notation: "compact", roundingMode: "floor", maximumSignificantDigits: 2 }, 1e-7),
         f({ notation: "compact" }, 1.5e-30), f({ notation: "scientific" }, 9.9999)].join(" ")
    "#;
    assert_eq!(
        run(src),
        "1E3 -1E6 1E0 999.4E0 999.5E0 1K 999.949K 0.0000001 \
         0.0000000000000000000000000000015 1E1"
    );
}

/// DateTimeFormat resolvedOptions reports the selected pattern's field widths
/// (`h:mm` resolves `minute: "2-digit"`, en-US h23 `HH` resolves
/// `hour: "2-digit"`), and `era` / `timeZoneName` alone get the default numeric
/// date fields, which resolvedOptions then reports.
#[cfg(feature = "intl")]
#[test]
fn date_time_format_resolves_pattern_widths_and_defaults() {
    let src = r#"
        function ro(o) {
            var r = new Intl.DateTimeFormat("en-US", Object.assign({ timeZone: "UTC" }, o)).resolvedOptions();
            return ["year", "month", "day", "hour", "minute", "second"].map(function (k) { return r[k] || "-"; }).join("/");
        }
        [ro({ hour: "numeric", minute: "numeric", second: "numeric" }),
         ro({ hour: "numeric", hourCycle: "h23" }), ro({ hour: "2-digit", hour12: true }),
         ro({ era: "long" }), ro({ timeZoneName: "short" }), ro({ month: "2-digit", day: "numeric" })].join(" ")
    "#;
    assert_eq!(
        run(src),
        "-/-/-/numeric/2-digit/2-digit -/-/-/2-digit/-/- -/-/-/2-digit/-/- \
         numeric/numeric/numeric/-/-/- numeric/numeric/numeric/-/-/- -/2-digit/numeric/-/-/-"
    );
}

/// `supportedLocalesOf` reported every structurally valid tag, including ones
/// the constructors do not serve (`new Intl.NumberFormat("xx-XX")` resolves to
/// the default locale); it now keeps exactly the locales a constructor resolves.
#[cfg(feature = "intl")]
#[test]
fn supported_locales_of_agrees_with_resolution() {
    let src = r#"
        var req = ["xx-XX", "zz", "qaa", "de-AT", "fr", "zh-Hant-HK", "en-US-u-nu-thai", "und", "zxx"];
        [Intl.NumberFormat.supportedLocalesOf(req).join(), Intl.Collator.supportedLocalesOf(req).join(),
         new Intl.NumberFormat("xx-XX").resolvedOptions().locale].join("|")
    "#;
    assert_eq!(
        run(src),
        "de-AT,fr,zh-Hant-HK,en-US-u-nu-thai|de-AT,fr,zh-Hant-HK,en-US-u-nu-thai|en-US"
    );
}

/// `currencySign: "accounting"` parenthesizes a negative amount exactly in the
/// locales whose CLDR accounting pattern does (nl and en-US do; es, it, pt, ru
/// and en-DE keep the minus), wherever the minus sits in the standard pattern
/// (`US$ -1,00` in nl), and format agrees with formatToParts (sv's U+2212).
#[cfg(feature = "intl")]
#[test]
fn accounting_parentheses_follow_the_locale_pattern() {
    let src = r#"
        function f(l) {
            var nf = new Intl.NumberFormat(l, { style: "currency", currency: "USD", currencySign: "accounting" });
            var s = nf.format(-1.5);
            var same = s === nf.formatToParts(-1.5).map(function (p) { return p.value; }).join("");
            return l + ":" + (s.indexOf("(") >= 0 ? "P" : "M") + (same ? "" : "!");
        }
        ["en-US", "nl", "es", "es-AR", "it", "pt", "pt-PT", "ru", "en-DE", "en-150", "ja", "sv", "tr", "tr-TR"].map(f).join(" ")
    "#;
    assert_eq!(
        run(src),
        "en-US:P nl:P es:M es-AR:P it:M pt:M pt-PT:P ru:M en-DE:M en-150:M ja:P sv:M tr:P tr-TR:M"
    );
}

/// `formatToParts` rendered three option sets differently from `format`:
/// `roundingPriority` (both digit options went to the crate), `trailingZeroDisplay:
/// "stripIfInteger"` (not applied) and default compact below 1e-6 (rendered `0`).
#[cfg(feature = "intl")]
#[test]
fn format_to_parts_agrees_with_format() {
    let src = r#"
        function j(nf, v) { return nf.formatToParts(v).map(function (p) { return p.value; }).join(""); }
        var a = new Intl.NumberFormat("en", { roundingPriority: "morePrecision", maximumSignificantDigits: 2, maximumFractionDigits: 0 });
        var b = new Intl.NumberFormat("en", { roundingPriority: "lessPrecision", maximumSignificantDigits: 2, maximumFractionDigits: 3 });
        var c = new Intl.NumberFormat("en", { trailingZeroDisplay: "stripIfInteger", minimumFractionDigits: 2 });
        var d = new Intl.NumberFormat("en", { notation: "compact" });
        [j(a, -1234.5678), j(b, 0.001234), j(b, 1e-7), j(c, 1), j(c, 1.5), j(d, 1e-7),
         a.format(-1234.5678), b.format(0.001234), b.format(1e-7), c.format(1), d.format(1e-7)].join(" ")
    "#;
    assert_eq!(
        run(src),
        "-1,235 0.001 0 1 1.50 0.0000001 -1,235 0.001 0 1 0.0000001"
    );
}

/// Compact-notation PluralRules select on the rounded compact mantissa (what
/// `format` shows): 1.000001 is "1" (`one`), and 999999.9 is 1M (French
/// `many`, as 1000000 is), not the unrounded value.
#[cfg(feature = "intl")]
#[test]
fn plural_rules_compact_selects_on_the_rounded_mantissa() {
    let src = r#"
        var en = new Intl.PluralRules("en", { notation: "compact" });
        var fr = new Intl.PluralRules("fr", { notation: "compact" });
        var en2 = new Intl.PluralRules("en", { notation: "compact", maximumSignificantDigits: 1 });
        [en.select(1.000001), en.select(1.04), fr.select(999999.9), fr.select(1e6), fr.select(1.5e6),
         en2.select(1.4), fr.select(1234)].join()
    "#;
    assert_eq!(run(src), "one,one,many,many,many,one,other");
}

/// The Locale Info getters answer with the locale's own Unicode-extension
/// keyword (or the matching constructor option) when it has one:
/// `en-u-ca-buddhist` reports `["buddhist"]`, not the default `["gregory"]`.
/// Without an `-u-hc-` keyword the hour cycle is the locale's own clock
/// (`h12` for en-US and ko, `h23` for ja and de) rather than always `h23`.
#[cfg(feature = "intl")]
#[test]
fn intl_locale_info_honors_extension_keywords() {
    let src = r#"
        function j(l) {
            return [l.getCalendars(), l.getCollations(), l.getHourCycles(), l.getNumberingSystems()]
                .map(function (a) { return a.join("+"); }).join(" ");
        }
        [j(new Intl.Locale("en-u-ca-buddhist-co-phonebk-hc-h11-nu-thai")),
         j(new Intl.Locale("en", { calendar: "japanese", collation: "emoji", hourCycle: "h24", numberingSystem: "fullwide" })),
         new Intl.Locale("en-u-ca-buddhist", { calendar: "gregory" }).getCalendars().join(),
         new Intl.Locale("en-US").getHourCycles().join(), new Intl.Locale("ja").getHourCycles().join(),
         new Intl.Locale("de").getHourCycles().join(), new Intl.Locale("ko").getHourCycles().join(),
         new Intl.Locale("ja-u-hc-h12").getHourCycles().join()].join("|")
    "#;
    assert_eq!(
        run(src),
        "buddhist phonebk h11 thai|japanese emoji h24 fullwide|gregory|h12|h23|h23|h12|h12"
    );
}

/// `style: "percent"` multiplies the mathematical value by 100 exactly: the
/// crate's `f64` ×100 turned `1e21` into `99,999,999,999,999,991,611,392%`.
/// Covers BigInt/Number operands, significant/fraction digits, a locale with
/// a spaced suffix, `toLocaleString`, `formatToParts`, and `formatRange(ToParts)`
/// (including a range that shares its `%`, and the `approximately` form). The
/// ordinary small-value path is unchanged (`1.005` is still `101%`, as in ICU).
#[cfg(feature = "intl")]
#[test]
fn intl_percent_scales_exactly() {
    let src = r#"
        function parts(nf, v) { return nf.formatToParts(v).map(function (p) { return p.type + ":" + p.value; }).join(" "); }
        function rparts(nf, a, b) { return nf.formatRangeToParts(a, b).map(function (p) { return p.type + ":" + p.value + ":" + p.source; }).join(" "); }
        function digits(lead, src) {
            var s = "integer:" + lead + src;
            for (var i = 0; i < 7; i++) s += " group:," + src + " integer:000" + src;
            return s + " percentSign:%" + src;
        }
        var p = new Intl.NumberFormat("en", { style: "percent" });
        var de = new Intl.NumberFormat("de", { style: "percent" });
        [p.format(1e21), p.format(-1.5e21), p.format(10n ** 21n), p.format(123456789012345678901n),
         new Intl.NumberFormat("en", { style: "percent", maximumSignificantDigits: 2 }).format(1.25e21),
         new Intl.NumberFormat("en", { style: "percent", minimumFractionDigits: 1, useGrouping: false }).format(1e21),
         de.format(1e21) === "100.000.000.000.000.000.000.000 %", (1e21).toLocaleString("en", { style: "percent" }),
         p.format(0.07), p.format(1.005),
         parts(p, 1e21) === digits("100", ""), parts(p, 10n ** 21n) === digits("100", ""),
         rparts(p, 1e21, 2e21) === digits("100", ":startRange") + " literal: – :shared " + digits("200", ":endRange"),
         rparts(p, 1e21, 1e21) === "approximatelySign:~:shared " + digits("100", ":shared"),
         de.formatRange(1e21, 2e21) === "100.000.000.000.000.000.000.000–200.000.000.000.000.000.000.000 %"
        ].join("|")
    "#;
    assert_eq!(
        run(src),
        "100,000,000,000,000,000,000,000%|-150,000,000,000,000,000,000,000%|\
         100,000,000,000,000,000,000,000%|12,345,678,901,234,567,890,100%|\
         130,000,000,000,000,000,000,000%|100000000000000000000000.0%|true|\
         100,000,000,000,000,000,000,000%|7%|101%|true|true|true|true|true"
    );
}

/// Under the `v` flag a `\P{…}` escape is the complement of the case-folded
/// property set within the fold-stable code points, so with `i` a character
/// matches `\P{X}` exactly when no case variant of it is in `X` (`/\P{Ll}/vi`
/// rejects both `a` and `A`). The `u`-mode order (complement first, then the
/// case-variant search) had been applied, making `\P{…}` under `vi` match
/// everything and `[^\P{…}]` match nothing.
#[test]
fn regex_v_flag_negated_property_ignore_case() {
    let src = r#"
        function bits(re) { return ["a", "A", "K", "1", "ſ"].map(function (c) { return re.test(c) ? 1 : 0; }).join(""); }
        [bits(/\P{Ll}/vi), bits(/[\P{Ll}]/vi), bits(/[^\P{Ll}]/vi), bits(/\P{Lu}/vi),
         bits(/[\P{Ll}--x]/vi), bits(/[^\P{Lowercase}]/vi), bits(/\P{Ll}/ui), bits(/[^\P{Ll}]/ui),
         bits(/\P{Ll}/v), bits(/[^\p{Ll}]/vi)].join("|")
    "#;
    assert_eq!(
        run(src),
        "00010|00010|11101|00010|00010|11101|11111|00000|01110|00010"
    );
}

/// Case-insensitive `u`/`v` class membership is "some member has the same
/// simple case fold as the input". The candidates had come from the *full*
/// upper/lowercase mappings, so `ß` (uppercase `SS`), `İ` (lowercase `i̇`) and
/// `ı` (uppercase `I`) wrongly matched ASCII and the other-case property, while
/// fold-class members those mappings miss were not tried: titlecase `ǅ` for
/// `Ǆ`/`ǆ` in `\p{Lt}`, the Kelvin sign for `k` in `\P{ASCII}`.
#[test]
fn regex_ignore_case_class_uses_simple_fold_class() {
    let src = r#"
        function bits(re) { return ["ß", "İ", "ı", "Ǆ", "ǆ", "k", "s", "K", "ẞ"].map(function (c) { return re.test(c) ? 1 : 0; }).join(""); }
        [bits(/^\p{ASCII}$/ui), bits(/^\P{ASCII}$/ui), bits(/^\p{Lt}$/ui), bits(/^\p{Ll}$/ui), bits(/^\p{Lu}$/ui),
         bits(/^[\p{Lt}]$/vi), bits(/^\p{Lu}$/vi), bits(/^[^\p{Ll}]$/ui), bits(/^[ß]$/ui), bits(/^[ẞ]$/vi)].join("|")
    "#;
    assert_eq!(
        run(src),
        "000001110|111111111|000110000|101111111|110111111|\
         000110000|110111111|010000000|100000001|100000001"
    );
}

/// `NudgeToCalendarUnit` with a `roundingIncrement`: the window is the whole
/// increment (`[trunc(n, inc), +inc]`) and the destination's progress is
/// weighed by that window's real span. The until/since paths had measured the
/// fraction within a single unit around the exact count (2016-03-17 →
/// 2016-02-01 is 1.496 of a 3-month window, so half-rounding gives 0, not −3
/// months), PlainYearMonth rounded month counts arithmetically (33 months is
/// not a tie between 32 and 34; 3½ years of unequal halves is not a tie
/// either), and the ZonedDateTime exact-boundary shortcut skipped the
/// increment snap entirely (73 weeks floored to 3 stayed 73).
#[test]
fn temporal_calendar_increment_rounding_window() {
    let src = r#"
        var T = Temporal;
        function z(s) { return T.ZonedDateTime.from(s); }
        [String(z("2016-03-17T10:00[UTC]").until(z("2016-02-01T00:49[UTC]"), { largestUnit: "years", smallestUnit: "months", roundingMode: "halfCeil", roundingIncrement: 3 })),
         String(T.PlainDateTime.from("2016-03-17T10:00").until("2016-02-01T00:49", { largestUnit: "months", smallestUnit: "months", roundingMode: "halfCeil", roundingIncrement: 3 })),
         String(T.PlainYearMonth.from("2002-01").until("1999-04", { largestUnit: "months", smallestUnit: "months", roundingMode: "halfFloor", roundingIncrement: 2 })),
         String(z("2015-07-01T07:27[America/New_York]").until(z("2016-11-23T07:27[America/New_York]"), { largestUnit: "weeks", smallestUnit: "weeks", roundingMode: "floor", roundingIncrement: 3 })),
         String(T.PlainDate.from("2005-08-30").until("2007-06-29", { largestUnit: "months", smallestUnit: "months", roundingMode: "halfExpand", roundingIncrement: 6 })),
         String(T.PlainYearMonth.from("2000-01").until("2003-07", { largestUnit: "years", smallestUnit: "years", roundingMode: "halfEven" }))
        ].join("|")
    "#;
    assert_eq!(run(src), "PT0S|PT0S|-P32M|P72W|P24M|P3Y");
}

/// `BubbleRelativeDuration` after calendar-unit rounding carries one coarser
/// unit at a time, only when the rounding expanded, and never for a week
/// smallestUnit. The until/since paths had instead re-differenced the rounded
/// end date at largestUnit, which turned rounded weeks back into days
/// (ZonedDateTime `P143M2W` came out `P143M14D`, a ceil to 5 weeks came out
/// `P1M4D`) and let a constrained month end lose a month (2005-08-30 + 18
/// months is 2007-02-28, which re-differences to 17 months).
#[test]
fn temporal_bubble_relative_duration_after_rounding() {
    let src = r#"
        var T = Temporal;
        function z(s) { return T.ZonedDateTime.from(s); }
        var a = z("2014-01-22T00:16:52[America/New_York]"), b = z("2026-01-06T16:48:52[America/New_York]"), c = z("2024-01-01T00:00[Europe/Dublin]");
        [String(a.until(b, { largestUnit: "months", smallestUnit: "week" })), String(a.until(b, { largestUnit: "years", smallestUnit: "weeks", roundingMode: "ceil" })),
         String(c.until(z("2024-01-30T12:00[Europe/Dublin]"), { largestUnit: "months", smallestUnit: "weeks", roundingMode: "ceil" })),
         String(c.until(z("2024-12-30T12:00[Europe/Dublin]"), { largestUnit: "years", smallestUnit: "days", roundingMode: "ceil" })),
         String(T.PlainDate.from("2005-08-30").since("2007-06-29", { largestUnit: "months", smallestUnit: "months", roundingMode: "trunc", roundingIncrement: 6 })),
         String(T.PlainDate.from("2005-08-30").until("2007-06-29", { largestUnit: "years", smallestUnit: "months", roundingMode: "ceil" })),
         String(T.PlainDateTime.from("2005-08-30T12:00").until("2007-06-29", { largestUnit: "years", smallestUnit: "months", roundingMode: "ceil" })),
         String(T.PlainDate.from("2023-01-31").until("2023-12-30", { largestUnit: "years", smallestUnit: "months", roundingMode: "ceil" }))
        ].join("|")
    "#;
    assert_eq!(
        run(src),
        "P143M2W|P11Y11M3W|P5W|P11M30D|-P18M|P1Y10M|P1Y10M|P11M"
    );
}

/// `DifferenceZonedDateTime` backs the end date off (up to two days forward,
/// one backward) until the start's wall time on it does not pass the end
/// instant, so a later start time-of-day does not count a day, week or month
/// not yet reached. The calendar-unit rounding path took the raw wall-date
/// difference instead: Jul 21 18:00 → Aug 21 13:06 counted a whole month
/// (then rounded to `P1M` instead of `P4W`).
#[test]
fn temporal_zoned_calendar_rounding_day_correction() {
    let src = r#"
        function z(s) { return Temporal.ZonedDateTime.from(s); }
        [String(z("2003-07-21T18:00[Australia/Lord_Howe]").until(z("2003-08-21T13:06[Australia/Lord_Howe]"), { largestUnit: "months", smallestUnit: "weeks", roundingMode: "halfCeil" })),
         String(z("2014-10-06T05:00[America/Santiago]").until(z("2007-03-06T10:50[America/Santiago]"), { largestUnit: "years", smallestUnit: "weeks", roundingMode: "halfCeil" })),
         String(z("2023-09-15T09:00[America/New_York]").until(z("2023-10-20T05:39[America/New_York]"), { largestUnit: "weeks", smallestUnit: "days", roundingMode: "halfTrunc", roundingIncrement: 5 })),
         String(z("2024-01-31T18:00[UTC]").until(z("2024-02-29T06:00[UTC]"), { largestUnit: "months", smallestUnit: "days", roundingMode: "trunc" }))
        ].join("|")
    "#;
    assert_eq!(run(src), "P4W|-P7Y6M4W|P4W5D|P28D");
}

/// A non-ISO PlainDateTime difference with a calendar largestUnit and a
/// day/time smallestUnit must round (NudgeToDayOrTimeUnit +
/// BubbleRelativeDuration) like the ISO one; it had returned the unrounded
/// difference, keeping the hours under `smallestUnit: "days"`. The Gregorian
/// results must equal the ISO ones.
#[test]
fn temporal_non_iso_plaindatetime_day_time_rounding() {
    let src = r#"
        var P = Temporal.PlainDateTime;
        function run(cal) {
            var a = P.from("2015-08-22T04:15").withCalendar(cal), b = P.from("2013-05-18T19:15").withCalendar(cal), c = P.from("2015-09-21T20:15").withCalendar(cal);
            return [String(a.until(b, { largestUnit: "years", smallestUnit: "days" })), String(a.until(b, { largestUnit: "weeks", smallestUnit: "hours", roundingIncrement: 6, roundingMode: "ceil" })),
                String(a.until(c, { largestUnit: "months", smallestUnit: "days", roundingMode: "halfExpand" })), String(a.since(c, { largestUnit: "years", smallestUnit: "minutes", roundingIncrement: 30 }))].join("|");
        }
        [run("iso8601"), run("gregory"), run("coptic")].join(" ")
    "#;
    assert_eq!(
        run(src),
        "-P2Y3M3D|-P117W6DT6H|P1M|-P30DT16H -P2Y3M3D|-P117W6DT6H|P1M|-P30DT16H \
         -P2Y3M5D|-P117W6DT6H|P1M11D|-P1M10DT16H"
    );
}

/// Under `u`/`v` with `i`, the fold classes of `s` and `k` also hold the long
/// s U+017F and the Kelvin sign U+212A, so a class range containing either
/// matches `s`/`S` (or `k`/`K`). The ASCII fast path of the range test only
/// tried the two ASCII case variants; the legacy (non-`u`) mode, whose
/// Canonicalize never maps non-ASCII onto ASCII, must still reject them.
#[test]
fn regex_unicode_ignore_case_range_reaches_long_s_and_kelvin() {
    let src = r#"
        function bits(re) { return ["s", "S", "k", "K", "ſ", "K"].map(function (c) { return re.test(c) ? 1 : 0; }).join(""); }
        [bits(/^[Ā-ſ]$/iu), bits(/^[℀-ℰ]$/iv), bits(/^[Ā-ſ]$/i),
         bits(/^[^℀-ℰ]$/iu), bits(/^[Ā-ž]$/iu)].join("|")
    "#;
    assert_eq!(run(src), "110010|001101|000010|110010|000000");
}

/// Legacy (non-`u`) `i` class ranges: a character matches when some range
/// member has the same Canonicalize (single-unit uppercase). `β` and `ϐ`
/// both uppercase to `Β`, so `[π-ϕ]` (which holds `ϐ` and `ϑ`)
/// matches `β`, `Β`, `θ` and `Θ`; the candidates had been only the input's
/// own upper/lowercase, which never reach `ϐ`/`ϑ`.
#[test]
fn regex_legacy_ignore_case_range_uses_case_class() {
    let src = r#"
        function bits(re) { return ["β", "Β", "ϐ", "θ", "Θ", "ϑ", "µ", "Μ", "ẛ", "Ṡ"].map(function (c) { return re.test(c) ? 1 : 0; }).join(""); }
        [bits(/^[π-ϕ]$/i), bits(/^[^π-ϕ]$/i), bits(/^[°-¹]$/i), bits(/^[ẛ-ẜ]$/i)].join("|")
    "#;
    assert_eq!(run(src), "1111110000|0000001111|0000001100|0000000011");
}

/// A `u`/`v`-mode backreference compares Canonicalize of each *code point*,
/// so astral case pairs (Deseret, Adlam, Old Hungarian, …) match under `i`;
/// the comparison had been unit by unit, and surrogate halves never fold.
#[test]
fn regex_unicode_ignore_case_backref_folds_astral() {
    let src = r#"
        [/^(\u{10400})\1$/iu.test("\u{10400}\u{10428}"), /^(\u{1E900}x)\1$/iv.test("\u{1E900}x\u{1E922}X"),
         /^(\u{10400})\1$/i.test("\u{10400}\u{10428}"), /(?<=\1(\u{10C80}))z/iu.test("\u{10CC0}\u{10C80}z"),
         /^(\u{10428})\1$/iu.test("\u{10428}\u{10400}"), /^(.)\1$/iu.test("𐐀"),
         /^(a\u{10400})\1$/u.test("a\u{10400}A\u{10428}")].join("|")
    "#;
    assert_eq!(run(src), "true|true|false|true|true|false|false");
}

/// An `arguments` object's `[[Prototype]]` is the realm's intrinsic
/// `%Object.prototype%` and its `@@iterator` the intrinsic
/// `%Array.prototype.values%`: rebinding the `Object` / `Array` globals (or
/// replacing `Array.prototype.values`) must not change either.
#[test]
fn arguments_object_uses_intrinsics_not_live_globals() {
    let src = r#"
        var OP = Object.prototype, AV = Array.prototype.values, r = [];
        Array.prototype.values = function () { return 'replaced'; };
        Object = { prototype: { x: 'hijacked' } };
        Array = { prototype: { values: function () { return 'bad'; } } };
        (function () {
            r.push(arguments.x, Reflect.getPrototypeOf(arguments) === OP, arguments[Symbol.iterator] === AV);
        })(1, 2);
        (function () {
            'use strict';
            r.push(arguments.x, Reflect.getPrototypeOf(arguments) === OP, [...arguments].join(''));
        })(1, 2);
        r.join()
    "#;
    assert_eq!(run(src), ",true,true,,true,12");
}

/// Objects the engine creates on its own (thrown errors, collections, dates,
/// typed arrays, generators, iterator helpers, promise results) link to the
/// realm's *intrinsic* prototypes, captured when the realm was installed: a
/// script rebinding a global (`Map = …`, `TypeError = …`, as polyfills and
/// mocks do) must not divert them.
#[test]
fn engine_created_objects_ignore_rebound_globals() {
    let src = r#"
        var gpo = Object.getPrototypeOf, r = [];
        var I = { TEP: TypeError.prototype, REP: RangeError.prototype, SEP: SyntaxError.prototype,
                  EP: Error.prototype, MP: Map.prototype, DP: Date.prototype, U8P: Uint8Array.prototype,
                  GP: Object.getPrototypeOf(function* () {}).prototype, PP: Promise.prototype,
                  NM: Map, ND: Date, NU8: Uint8Array, NE: Error, NP: Promise, NTE: TypeError,
                  IP: Object.getPrototypeOf(Object.getPrototypeOf([].values())), J: JSON };
        ['TypeError', 'RangeError', 'SyntaxError', 'Error', 'Map', 'Date', 'Uint8Array', 'Iterator', 'Promise']
            .forEach(function (n) { globalThis[n] = { prototype: { hijacked: n } }; });
        try { null.x; } catch (e) { r.push(gpo(e) === I.TEP, e instanceof I.NTE); }
        try { (1).toFixed(200); } catch (e) { r.push(gpo(e) === I.REP); }
        try { I.J.parse('{'); } catch (e) { r.push(gpo(e) === I.SEP); }
        r.push(gpo(new I.NE('m')) === I.EP);
        var m = new I.NM([[1, 2]]), s = '';
        for (var [k, v] of m) s += k + v;
        r.push(s, gpo(m) === I.MP, typeof m.entries().next);
        r.push(new I.ND(0).toISOString(), I.J.stringify({ d: new I.ND(0) }));
        var u = new I.NU8([1, 2, 3]);
        r.push(gpo(u.map(function (x) { return x * 2; })) === I.U8P, gpo(u.subarray(1)) === I.U8P);
        r.push(gpo(gpo(function* () {}())) === I.GP, [...'a1b2'.matchAll(/\d/g)].length,
               [1, 2, 3].values().map(function (x) { return x * 2; }).toArray().join(''),
               I.IP.constructor !== globalThis.Iterator);
        r.push(gpo((async function () {})()) === I.PP, gpo(I.NP.resolve(1).then()) === I.PP);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,true,true,true,true,3,true,function,1970-01-01T00:00:00.000Z,\
         {\"d\":\"1970-01-01T00:00:00.000Z\"},true,true,true,2,246,true,true,true"
    );
}

/// `instanceof` against a script function or class decides OrdinaryHasInstance
/// without the generic `[[Get]]`s when nothing on the way is observable; every
/// observable step (a user or inherited `@@hasInstance`, a getter, a proxy
/// `getPrototypeOf` trap, a non-object or lazily-built `prototype`, a bound or
/// non-constructor RHS) must still behave exactly as the general path.
#[test]
fn instanceof_script_ctor_fast_path_keeps_observable_steps() {
    let src = r#"
        function F() {} function G() {} G.prototype = Object.create(F.prototype);
        class A {} class B extends A {} class C { static [Symbol.hasInstance](x) { return x === 1; } }
        class D extends C {}
        var r = [];
        r.push(new G() instanceof F, new G() instanceof G, new F() instanceof G, new B() instanceof A, new A() instanceof B);
        r.push(1 instanceof C, 2 instanceof C, 1 instanceof D, 'x' instanceof F, null instanceof A);
        var arrow = () => 1; try { ({}) instanceof arrow; r.push('no'); } catch (e) { r.push(e.constructor.name); }
        function H() {} r.push(new H() instanceof H); H.prototype = 3;
        try { ({}) instanceof H; r.push('no'); } catch (e) { r.push(e.constructor.name); }
        function L() {}
        Object.defineProperty(L, Symbol.hasInstance, { get() { r.push('getter'); return () => true; } });
        r.push(5 instanceof L);
        var p = new Proxy({}, { getPrototypeOf() { r.push('trap'); return A.prototype; } }); r.push(p instanceof A);
        function M() {} Object.setPrototypeOf(M, { [Symbol.hasInstance]() { return 'yes'; } }); r.push(0 instanceof M);
        var bound = F.bind(null); r.push(new G() instanceof bound);
        r.push(Object.create(null) instanceof F);
        function N() {} r.push(Object.create(N.prototype) instanceof N);
        function Q2() {} r.push({} instanceof Q2, new Q2() instanceof Q2);
        r.push(F instanceof Function, A instanceof Object, [] instanceof Array);
        function P2() {} Object.defineProperty(P2, 'prototype', { value: A.prototype }); r.push(new B() instanceof P2);
        r.push(Symbol() instanceof F, 10n instanceof F);
        var gen = function* () {}; r.push(gen() instanceof gen);
        async function af() {} try { ({}) instanceof af; r.push('no'); } catch (e) { r.push(e.constructor.name); }
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,true,false,true,false,true,false,true,false,false,TypeError,true,TypeError,\
         getter,true,trap,true,true,true,false,true,false,true,true,true,true,true,false,\
         false,true,TypeError"
    );
}

/// `Function.prototype[@@hasInstance]` is OrdinaryHasInstance, which never
/// looks `@@hasInstance` up again: a user method that defers to it (on a
/// function or a class) answers instead of recursing until the stack
/// overflows. A bound function is the exception — OrdinaryHasInstance on one
/// is InstanceofOperator on its target, so the target's method does run.
#[test]
fn default_has_instance_called_from_a_user_has_instance_does_not_recurse() {
    let src = r#"
        var r = [];
        function F() {}
        Object.defineProperty(F, Symbol.hasInstance, {
            value(v) { return Function.prototype[Symbol.hasInstance].call(this, v); }
        });
        r.push(new F() instanceof F, ({}) instanceof F, 1 instanceof F);
        class C { static [Symbol.hasInstance](v) { return Function.prototype[Symbol.hasInstance].call(this, v); } }
        class D extends C {}
        r.push(new C() instanceof C, new D() instanceof C, new C() instanceof D, 1 instanceof C);
        r.push(new F() instanceof F.bind(null));
        var calls = 0;
        function G() {}
        Object.defineProperty(G, Symbol.hasInstance, {
            value(v) { calls++; return Function.prototype[Symbol.hasInstance].call(this, v); }
        });
        var bound = G.bind(null);
        r.push(Function.prototype[Symbol.hasInstance].call(bound, new G()), calls);
        r.push(Function.prototype[Symbol.hasInstance].call(G, new G()), calls);
        var hot = 0;
        for (var i = 0; i < 3000; i++) if (new F() instanceof F && !({} instanceof F)) hot++;
        r.push(hot);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,false,false,true,true,false,false,true,true,1,true,1,3000"
    );
}

/// An anonymous function under a static key of an object literal is named
/// after the key (NamedEvaluation), with the same `name` descriptor, order of
/// definition, and accessor replacement as the run-time naming path.
#[test]
fn object_literal_anonymous_function_values_are_named_by_key() {
    let src = r#"
        var r = [];
        var o1 = { a: () => 1, b: function () {}, c: class {}, 'd-e': () => 2, 3: function () {}, 1.5: () => 0,
                   f: function g() {}, h: async () => 1, i: function* () {}, j: async function* () {} };
        for (var k of Object.keys(o1)) r.push(k + '=' + o1[k].name);
        var o2 = { get x() { return 1; }, x: () => 5 };
        r.push(typeof Object.getOwnPropertyDescriptor(o2, 'x').value, o2.x(), o2.x.name);
        var o3 = { x: () => 5, get x() { return 'g'; } };
        r.push(o3.x);
        var sym = Symbol('desc');
        var o4 = { [sym]: () => 1, ['comp' + 1]: function () {}, m() {}, get gg() { return 1; } };
        r.push(o4[sym].name, o4.comp1.name, o4.m.name, Object.getOwnPropertyDescriptor(o4, 'gg').get.name);
        var d = Object.getOwnPropertyDescriptor(o1.a, 'name');
        r.push(d.writable, d.enumerable, d.configurable, Object.getOwnPropertyNames(o1.a).join());
        var o5 = { c: class { static name() { return 'custom'; } } };
        r.push(typeof o5.c.name);
        var o6 = { k: 1, k: () => 1 };
        r.push(o6.k.name, Object.keys(o6).join());
        function mk() { return { get: () => 1, set: (v) => v }; }
        var a1 = mk(), a2 = mk();
        r.push(a1.get.name, a2.set.name, a1.get !== a2.get, Object.getOwnPropertyDescriptor(a1, 'get').enumerable);
        var o7 = { __proto__: function () {} };
        r.push(typeof Object.getPrototypeOf(o7), Object.getPrototypeOf(o7).name, Object.keys(o7).length);
        var o9 = { '': () => 1, ' ': function () {} };
        r.push(JSON.stringify(o9[''].name), JSON.stringify(o9[' '].name));
        var o10 = { a: (() => () => 1)() }, o11 = { a: (0, function () {}) };
        r.push(JSON.stringify(o10.a.name), JSON.stringify(o11.a.name));
        r.join('|')
    "#;
    assert_eq!(
        run(src),
        "3=3|a=a|b=b|c=c|d-e=d-e|1.5=1.5|f=g|h=h|i=i|j=j|function|5|x|g|[desc]|comp1|m|get gg|\
         false|false|true|length,name|function|k|k|get|set|true|true|function||0|\"\"|\" \"|\"\"|\"\""
    );
}

/// A captured binding read in a hot (compiled) loop: read twice per
/// iteration, it is the binding's current value even when an element getter
/// the loop runs reassigns it between the two reads, and a read before the
/// binding's initialization still throws.
#[test]
fn captured_binding_reads_in_compiled_loops() {
    let src = r#"
        function mk() {
            let arr = []; for (let i = 0; i < 5000; i++) arr.push(i);
            const other = []; for (let i = 0; i < 5000; i++) other.push(-i);
            Object.defineProperty(arr, 2500, { get() { arr = other; return 7; } });
            return function () {
                let s = 0;
                for (let i = 0; i < arr.length; i++) s = (s + arr[i] + arr[i]) | 0;
                return s;
            };
        }
        function tdz() {
            const res = [];
            function f() { let s = 0; for (let i = 0; i < 3000; i++) s += v + v; return s; }
            try { res.push(f()); } catch (e) { res.push(e.constructor.name); }
            let v = 2;
            res.push(f());
            return res.join();
        }
        for (let k = 0; k < 30; k++) tdz();
        mk()() + "|" + tdz()
    "#;
    assert_eq!(run(src), "-12497493|ReferenceError,12000");
}

/// A global `var` written from a hot (compiled) top-level loop is also a
/// property of the global object: both must see every write, whether the
/// value is a Number (an integer or a double loop), a heap object or string
/// (the global object's write barrier), and whether it comes from the loop,
/// through `globalThis`, or from a strict function.
#[test]
fn global_var_writes_from_compiled_loops_reach_the_global_object() {
    let src = r#"
        var a = 0, b = 1.5, o = null, bad = 0, gx = 0, sum = 0, sv = 0, t = 0;
        for (var i = 0; i < 30000; i++) { a = (a + i * 3) | 0; b = b * 0.999 + 0.5; }
        for (var j = 0; j < 20000; j++) {
            o = { j: j };
            if (globalThis.o !== o || globalThis.j !== j) bad++;
        }
        for (var w = 0; w < 20000; w++) {
            if (w % 3 === 0) globalThis.gx = w; else gx = -w;
            sum = (sum + gx) | 0;
        }
        function strictWrite(v) { "use strict"; sv = v; return sv; }
        for (var u = 0; u < 20000; u++) t = (t + strictWrite(u)) | 0;
        [a === globalThis.a, b === globalThis.b, globalThis.i, bad, globalThis.o.j,
         gx, globalThis.gx, sum, globalThis.sv, t].join()
    "#;
    assert_eq!(
        run(src),
        "true,true,30000,0,19999,-19999,-19999,-66663334,19999,199990000"
    );
}

/// A global `var`/function binding IS a property of the global object (the
/// global Environment Record's object record): changing that property through
/// `Object.defineProperty`/`defineProperties`, `Reflect.defineProperty` or
/// `Object.freeze` reaches the binding — a new value is read through the
/// identifier, a non-writable property rejects identifier writes (strict code
/// throws a TypeError, sloppy code drops them), and an accessor installed on a
/// configurable (eval-declared) var runs its getter/setter. The declarative
/// mirror slot used to keep its old value and stay writable. Global
/// `let`/`const` are no global-object properties and are left alone.
#[test]
fn global_var_binding_follows_global_object_property() {
    let src = r#"
        var r = [];
        var a = 1;
        Object.defineProperty(globalThis, 'a', { writable: false });
        a = 2; a++; a += 1;
        r.push(a);
        var b = 1;
        Object.defineProperty(globalThis, 'b', { value: 5 });
        r.push(b);
        var c = 1;
        Reflect.defineProperty(globalThis, 'c', { value: 6, writable: false });
        c = 7;
        r.push(c);
        Object.defineProperties(globalThis, { b: { value: 8, writable: false } });
        b = 9;
        r.push(b);
        try { (function () { 'use strict'; a = 3; })(); r.push('no throw'); } catch (e) { r.push(e.constructor.name); }
        try { (0, eval)("'use strict'; c = 3"); r.push('no throw'); } catch (e) { r.push(e.constructor.name); }
        function f() { return 'f1'; }
        Object.defineProperty(globalThis, 'f', { value: function () { return 'f2'; } });
        r.push(f());
        var w = 0;
        function bump() { w = w + 1; return w; }
        for (var i = 0; i < 500; i++) bump();
        Object.defineProperty(globalThis, 'w', { writable: false });
        for (var i = 0; i < 500; i++) bump();
        r.push(w);
        eval('var e = 1;');
        var gets = 0, store = 0;
        Object.defineProperty(globalThis, 'e', {
            get: function () { gets++; return store; },
            set: function (v) { store = v * 10; },
            configurable: true
        });
        e = 4;
        r.push(e, gets, typeof e);
        Object.defineProperty(globalThis, 'e', { value: 20, writable: false, configurable: true });
        e = 21;
        r.push(e);
        Object.defineProperty(globalThis, 'e', { writable: true });
        e = 22;
        r.push(e, globalThis.e);
        let l = 1;
        globalThis.l = 30;
        Object.defineProperty(globalThis, 'l', { value: 31, writable: false });
        l = 2;
        r.push(l, globalThis.l);
        var z = 1;
        Object.freeze(globalThis);
        z = 2;
        r.push(z, Math.max(1, 2));
        try { (function () { 'use strict'; z = 3; })(); r.push('no throw'); } catch (e) { r.push(e.constructor.name); }
        r.join()
    "#;
    assert_eq!(
        run(src),
        "1,5,6,8,TypeError,TypeError,f2,500,40,1,number,20,22,22,2,31,1,2,TypeError"
    );
}

/// Typed-array element writes of every non-BigInt kind take each Number to the
/// kind's value (`ToInt8`..`ToUint32` modular, `ToUint8Clamp` round-half-even,
/// Float32 rounding, -0 kept by the float kinds), whether the write takes the
/// in-bounds one-step path or the general one (fractions, NaN, values past
/// 2**53); and a view a resizable buffer shrank below reads `undefined` and
/// ignores writes until the buffer grows back.
#[test]
fn typed_array_element_writes_every_kind() {
    let src = r#"
        var vals = [200, -1, 300, -5, 1.5, 2.5, 2147483648, -2147483649, 1e10, -1e10, 1152921504606846977, NaN, -0, Infinity, 0.1, 65537.75];
        var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array];
        var out = [];
        for (var k = 0; k < kinds.length; k++) {
            var ta = new kinds[k](vals.length);
            for (var rep = 0; rep < 3; rep++) for (var i = 0; i < vals.length; i++) ta[i] = vals[i];
            var row = [];
            for (var i = 0; i < ta.length; i++) row.push(Object.is(ta[i], -0) ? "-0" : String(ta[i]));
            out.push(row.join(" "));
        }
        var rab = new ArrayBuffer(8, { maxByteLength: 16 });
        var fixed = new Uint16Array(rab, 0, 4), track = new Uint16Array(rab, 2);
        fixed[3] = 7; track[0] = 9;
        rab.resize(4);
        fixed[0] = 5; track[0] = 11;
        out.push([fixed[0], fixed.length, track[0], track.length, new Uint16Array(rab)[1], new Uint16Array(rab)[0]].join());
        rab.resize(16);
        out.push([fixed[0], fixed[3], track.length, track[6]].join());
        out.join("|")
    "#;
    let exp = "-56 -1 44 -5 1 2 0 -1 0 0 0 0 0 0 0 1|200 255 44 251 1 2 0 255 0 0 0 0 0 0 0 1|200 0 255 0 2 2 255 0 255 0 255 0 0 255 0 255|200 -1 300 -5 1 2 0 -1 -7168 7168 0 0 0 0 0 1|200 65535 300 65531 1 2 0 65535 58368 7168 0 0 0 0 0 1|200 -1 300 -5 1 2 -2147483648 2147483647 1410065408 -1410065408 0 0 0 0 0 65537|200 4294967295 300 4294967291 1 2 2147483648 2147483647 1410065408 2884901888 0 0 0 0 0 65537|200 -1 300 -5 1.5 2.5 2147483648 -2147483648 10000000000 -10000000000 1152921504606847000 NaN -0 Infinity 0.10000000149011612 65537.75|200 -1 300 -5 1.5 2.5 2147483648 -2147483649 10000000000 -10000000000 1152921504606847000 NaN -0 Infinity 0.1 65537.75|,0,11,1,11,0|0,0,7,0";
    assert_eq!(run(src), exp);
}

/// DataView `get*`/`set*` from a method-call site: both byte orders, every
/// non-BigInt type, modular / NaN / Infinity stores, a fractional or string
/// offset, out-of-range offsets (RangeError), a non-DataView `this`
/// (TypeError), offsets and values whose `valueOf` runs, and an own property
/// shadowing the method.
#[test]
fn dataview_accessors_from_call_sites() {
    let src = r#"
        var buf = new ArrayBuffer(16), dv = new DataView(buf, 2, 12), u8 = new Uint8Array(buf);
        var out = [];
        for (var rep = 0; rep < 3; rep++) {
            dv.setInt32(0, -2, true); dv.setUint16(4, 0x1234); dv.setInt8(6, 200); dv.setFloat32(8, 0.1, true);
            dv.setUint32(0, 1e10); dv.setInt16(4, -1.9, true); dv.setUint8(7, NaN); dv.setUint8(6, Infinity);
        }
        out.push(Array.from(u8).join(","));
        out.push([dv.getInt32(0), dv.getInt32(0, true), dv.getUint16(4), dv.getInt16(4, 1), dv.getInt8(6), dv.getUint8(7),
            dv.getFloat32(8, true), dv.getFloat32(8), dv.getFloat64(4, "yes"), dv.getUint32(1.7), dv.getInt8("3")].join(","));
        var errs = [];
        [function () { dv.getInt32(9); }, function () { dv.setFloat64(5, 1); }, function () { dv.getUint8(-1); },
         function () { dv.getUint8(12); }, function () { DataView.prototype.getInt8.call({}, 0); }].forEach(function (f) {
            try { f(); errs.push("none"); } catch (e) { errs.push(e.constructor.name); }
        });
        out.push(errs.join(","));
        var calls = 0;
        dv.setUint8(0, { valueOf: function () { calls++; return 7; } });
        out.push(dv.getUint8({ valueOf: function () { calls++; return 0; } }) + ":" + calls);
        dv.getInt32 = function () { return "own"; };
        out.push(dv.getInt32(0));
        out.join("|")
    "#;
    assert_eq!(
        run(src),
        "0,0,84,11,228,0,255,255,0,0,205,204,204,61,0,0|1410065408,14945108,65535,-1,0,0,0.10000000149011612,-429492128,5.23869003736593e-11,199491839,0|RangeError,RangeError,RangeError,RangeError,TypeError|7:2|own"
    );
}

/// DataView accesses on a view over a resizable buffer that shrinks under it
/// (TypeError while out of bounds, back in bounds after it grows), on an
/// immutable buffer (a set is a TypeError) and on a detached buffer.
#[test]
fn dataview_accessors_on_resized_immutable_detached() {
    let src = r#"
        var r = [];
        var rab = new ArrayBuffer(8, { maxByteLength: 16 });
        var fixed = new DataView(rab, 0, 8), track = new DataView(rab, 4);
        function w(dv, o, v) { try { dv.setUint8(o, v); return "ok"; } catch (e) { return e.constructor.name; } }
        function g(dv, o) { try { return dv.getUint8(o); } catch (e) { return e.constructor.name; } }
        for (var i = 0; i < 3; i++) { r.push(w(fixed, 7, 1), w(track, 3, 2)); }
        rab.resize(6);
        r.push(w(fixed, 0, 3), g(fixed, 0), w(track, 1, 4), g(track, 1), w(track, 2, 4));
        rab.resize(16);
        r.push(g(fixed, 7), g(track, 11), w(track, 11, 9), g(track, 11));
        var im = new ArrayBuffer(4);
        var imm = im.transferToImmutable ? im.transferToImmutable() : null;
        if (imm) { var idv = new DataView(imm); r.push(w(idv, 0, 1), g(idv, 0)); }
        var ab = new ArrayBuffer(4), ddv = new DataView(ab);
        r.push(w(ddv, 0, 5));
        if (ab.transfer) { ab.transfer(); r.push(w(ddv, 0, 5), g(ddv, 0)); }
        r.join(",")
    "#;
    assert_eq!(
        run(src),
        "ok,ok,ok,ok,ok,ok,TypeError,TypeError,ok,4,RangeError,0,0,ok,9,TypeError,0,ok,TypeError,TypeError"
    );
}

/// Object spread and object rest from plain objects copy exactly the own
/// enumerable properties in `[[OwnPropertyKeys]]` order (integer keys first,
/// symbols included, non-enumerable and inherited ones skipped, a getter run
/// once), and from arrays, strings, wrappers, `arguments`, proxies, frozen
/// objects and objects re-keyed by delete; the copy defines (never sets) its
/// properties.
#[test]
fn object_spread_and_rest_copy_own_enumerable() {
    let src = r#"
        var r = [];
        var s = Symbol("s");
        var base = { b: 1, a: 2, 10: "ten", 2: "two", [s]: "sym" };
        Object.defineProperty(base, "hid", { value: 3, enumerable: false });
        var o = { z: 0 };
        for (var i = 0; i < 4; i++) o = { ...o, ...base, n: i };
        r.push(JSON.stringify(o), Object.keys(o).join(), o[s], "hid" in o);
        var getterRuns = 0;
        var acc = { x: 1, get y() { getterRuns++; return "Y"; } };
        var c = { ...acc };
        r.push(JSON.stringify(c), getterRuns, Object.getOwnPropertyDescriptor(c, "y").value);
        var { a, ...rest } = base;
        r.push(a, JSON.stringify(rest), rest[s]);
        var arr = { ...[5, 6], ..."hi", ...null, ...undefined, ...7 };
        r.push(JSON.stringify(arr));
        var proto = Object.create({ inherited: 1 });
        proto.own = 2;
        r.push(JSON.stringify({ ...proto }));
        var wrap = { ...new String("ab"), ...new Number(3), ...Object(Symbol.iterator) };
        r.push(JSON.stringify(wrap));
        function f() { return { ...arguments }; }
        r.push(JSON.stringify(f(7, 8)));
        var px = new Proxy({ p: 1, q: 2 }, { ownKeys: function () { return ["q", "p"]; } });
        r.push(JSON.stringify({ ...px }));
        var frozen = Object.freeze({ k: 1 });
        var cp = { ...frozen };
        cp.k = 9;
        r.push(cp.k, Object.isFrozen(cp));
        var target = Object.defineProperty({}, "w", { set: function () { r.push("setter!"); }, configurable: true });
        r.push(JSON.stringify({ ...target, w: 1 }));
        var del = { a: 1, b: 2, c: 3 };
        delete del.b;
        del.b = 4;
        r.push(Object.keys({ ...del }).join());
        r.join("|")
    "#;
    assert_eq!(
        run(src),
        "{\"2\":\"two\",\"10\":\"ten\",\"z\":0,\"b\":1,\"a\":2,\"n\":3}|2,10,z,b,a,n|sym|false|{\"x\":1,\"y\":\"Y\"}|1|Y|2|{\"2\":\"two\",\"10\":\"ten\",\"b\":1}|sym|{\"0\":\"h\",\"1\":\"i\"}|{\"own\":2}|{\"0\":\"a\",\"1\":\"b\"}|{\"0\":7,\"1\":8}|{\"q\":2,\"p\":1}|9|false|{\"w\":1}|a,c,b"
    );
}

/// A recursive function whose activations overlap reads properties through
/// inline caches each activation warmed (or took over from another one) on
/// objects of several shapes, while some of those objects change shape
/// (delete, a new key) and one property becomes an accessor mid-walk.
#[test]
fn recursive_activations_share_inline_caches() {
    let src = r#"
        function walk(n, d) {
            if (n === null) return 0;
            var own = n.v + (n.w || 0) * 2;
            if (d % 3 === 0 && n.v > 50) { n.extra = d; delete n.w; }
            return own + walk(n.l, d + 1) * 3 % 1000003 + walk(n.r, d + 1);
        }
        function mk(d, k) {
            if (d === 0) return null;
            var o = k % 3 === 0 ? { v: k, l: null, r: null } : k % 3 === 1 ? { l: null, v: k, w: d, r: null } : { r: null, l: null, w: 1, v: k };
            o.l = mk(d - 1, k * 2 + 1);
            o.r = mk(d - 1, k * 2 + 2);
            return o;
        }
        var t = mk(9, 0), r = [];
        for (var i = 0; i < 6; i++) r.push(walk(t, i));
        Object.defineProperty(t.l, "v", { get: function () { return 1000; } });
        r.push(walk(t, 0), walk(t.l, 1));
        r.join(",")
    "#;
    assert_eq!(
        run(src),
        "1992567,1982559,1897987,1863161,1863161,1863161,1866158,1367809"
    );
}

/// Typed-array element reads, writes and `.length` in hot loops (compiled
/// inline by the machine-code tier, `jit::typed`) agree with the general
/// path for every non-BigInt kind and edge values, including a fixed-length
/// view a resizable buffer shrank out of bounds mid-loop; and `Math.imul` /
/// `Math.clz32` computed inline agree with the built-ins (checked against
/// node).
#[test]
fn typed_array_elements_and_int_math_in_compiled_loops() {
    let src = r#"
        var vals = [200, -1, 300, -5, 1.5, 2.5, 2147483648, -2147483649, 1e10, NaN, -0, Infinity, 255.5, 65537.75, 2 ** 63, -(2 ** 63)];
        var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, Float32Array, Float64Array];
        function fill(ta) { for (var i = 0; i < vals.length; i++) ta[i] = vals[i]; }
        function sum(ta) { var s = 0; for (var i = 0; i < ta.length; i++) s += ta[i] === ta[i] ? ta[i] : 1000; return s; }
        var out = [];
        for (var k = 0; k < kinds.length; k++) {
            var ta = new kinds[k](vals.length), s = 0;
            for (var rep = 0; rep < 300; rep++) { fill(ta); s = sum(ta); }
            out.push(Object.is(ta[10], -0) ? "-0" : String(ta[10]), s);
        }
        var rab = new ArrayBuffer(16, { maxByteLength: 32 }), fixed = new Uint16Array(rab, 0, 8), t = 0;
        for (var i = 0; i < 3000; i++) {
            if (i === 1000) rab.resize(8);
            if (i === 2000) rab.resize(16);
            fixed[i & 7] = i;
            t += fixed[(i + 3) & 7] === undefined ? 1 : fixed[(i + 3) & 7] + fixed.length;
        }
        var h = 0x811c9dc5 | 0, c = 0;
        for (var i = 0; i < 5000; i++) { h = Math.imul(h ^ (i & 255), 16777619); c += Math.clz32(h); }
        out.push(t, h, c, Math.imul(2 ** 63, 3), Math.imul(1e100, 7), Math.clz32(-1), Math.clz32(0.5));
        out.join()
    "#;
    assert_eq!(
        run(src),
        "0,-16,0,1264,0,1989,0,-6416,0,255728,0,1410131696,0,14295033584,-0,Infinity,-0,Infinity,2997025,-1926801507,5124,0,0,0,32"
    );
}

/// Speculative loops keep a typed-array view's facts (kind, length, element
/// address) from their entry check: a resize, a view swapped into a global
/// binding by code a slow path runs, `Math.imul` over element reads computed
/// inline, and a guarded `Math.max` / `Math.min` (the fast version without
/// its fallback arm) all agree with the built-ins (checked against node).
#[test]
fn hoisted_typed_views_and_guarded_math_in_speculative_loops() {
    let src = r#"
        var out = [];
        var rab = new ArrayBuffer(16, { maxByteLength: 64 }), track = new Uint16Array(rab);
        var keys = [];
        for (var i = 0; i < 3000; i++) keys.push(i & 7);
        keys[800] = { valueOf: function () { rab.resize(6); return 1; } };
        keys[1600] = { valueOf: function () { rab.resize(64); return 2; } };
        function scan(ta, keys) {
            var s = 0;
            for (var i = 0; i < keys.length; i++) {
                var v = ta[keys[i]];
                ta[(i + 3) & 7] = i & 127;
                s = s + ta.length + (v === undefined ? 1000 : v);
            }
            return s;
        }
        out.push(scan(track, keys), track.length);
        var TABLE = new Uint32Array(256);
        for (var n = 0; n < 256; n++) TABLE[n] = (n * 2654435761) >>> 0;
        var saved = TABLE;
        function crc(bytes, keys) {
            var c = 0;
            for (var i = 0; i < keys.length; i++) c = (TABLE[(c ^ bytes[keys[i] & 63]) & 0xff] ^ (c >>> 3)) | 0;
            return c;
        }
        var bytes = new Uint8Array(64);
        for (var i = 0; i < 64; i++) bytes[i] = (i * 37) & 255;
        var ks = [];
        for (var i = 0; i < 3000; i++) ks.push(i * 7);
        ks[1000] = { valueOf: function () { TABLE = new Int8Array(256).fill(-3); return 5; } };
        ks[2000] = { valueOf: function () { TABLE = saved; return 9; } };
        out.push(crc(bytes, ks));
        function fnv(a) { var h = 0x811c9dc5 | 0; for (var i = 0; i < a.length; i++) h = Math.imul(h ^ a[i], 16777619); return h >>> 0; }
        var mixed = new Float64Array([1, 2.5, -1, NaN, Infinity, 4294967296, -0, 1e300]);
        out.push(fnv(bytes), fnv(mixed), fnv([3, "4", null, true, undefined]));
        function relu(a, o, k) { var s = 0; for (var i = 0; i < a.length; i++) { var v = a[i] * k - 3; o[i] = Math.max(0, v); s = s + Math.min(v, k); } return s; }
        var a = new Float64Array(500), o = new Float32Array(500), r = 0;
        for (var i = 0; i < 500; i++) a[i] = (i % 13) - 2;
        for (var rep = 0; rep < 20; rep++) r += relu(a, o, rep === 10 ? "2" : (rep & 3) + 1);
        out.push(r, o[37]);
        out.join()
    "#;
    assert_eq!(
        run(src),
        "214232,8,1279939926,4247811845,1551842253,3211497087,2855,33"
    );
}

/// A typed array's `length`/`byteLength`/`byteOffset`/`buffer`, an
/// ArrayBuffer's `byteLength`, a DataView's accessors and a Map's/Set's `size`
/// are inherited built-in accessors; the engine answers them from internal
/// slots only while the read reaches that unmodified getter. An own property
/// (`Object.defineProperty(ta, "length", …)`), a shadowing prototype property,
/// or a redefined accessor (also when read through an ordinary object that
/// inherits the prototype) is an ordinary `[[Get]]`.
#[test]
fn builtin_slot_accessors_honor_redefinition() {
    let src = r#"
        function len(a) { var s = 0; for (var i = 0; i < 50; i++) s += a.length; return s / 50; }
        var r = [];
        var ta = new Uint8Array(3);
        Object.defineProperty(ta, "length", { value: 5, configurable: true });
        Object.defineProperty(ta, "byteOffset", { value: 7 });
        r.push(ta.length, len(ta), ta["len" + "gth"], ta.byteOffset);
        delete ta.length;
        r.push(ta.length, len(new Int32Array(4)));
        var TAP = Object.getPrototypeOf(Int8Array.prototype);
        var d = Object.getOwnPropertyDescriptor(TAP, "length");
        Object.defineProperty(TAP, "length", { get: function () { return 42; }, configurable: true });
        r.push(len(new Float64Array(2)));
        Object.defineProperty(TAP, "length", { value: "data", configurable: true, writable: true });
        r.push(new Int16Array(3).length, Object.create(Int16Array.prototype).length);
        Object.defineProperty(TAP, "length", d);
        Object.defineProperty(Int32Array.prototype, "length", { value: 7, configurable: true });
        r.push(len(new Int32Array(4)), len(new Uint8Array(2)));
        delete Int32Array.prototype.length;
        r.push(len(new Int32Array(4)));
        var dv = new DataView(new ArrayBuffer(8), 2);
        Object.defineProperty(DataView.prototype, "byteLength", { get: function () { return -1; }, configurable: true });
        Object.defineProperty(ArrayBuffer.prototype, "byteLength", { get: function () { return -2; }, configurable: true });
        Object.defineProperty(Map.prototype, "size", { get: function () { return -3; }, configurable: true });
        var s = new Set([1]);
        Object.defineProperty(s, "size", { value: -4 });
        r.push(dv.byteLength, dv.byteOffset, new ArrayBuffer(4).byteLength, new Map().size, s.size, new Set([1, 2]).size);
        r.join()
    "#;
    assert_eq!(run(src), "5,5,5,7,3,4,42,data,data,7,2,4,-1,2,-2,-3,-4,2");
}

/// Annex B (B.3.2.2 / B.3.2.3): evaluating a block function declaration copies
/// its value to the `var` binding with the global Environment Record's
/// `SetMutableBinding(F, fobj, false)` — a sloppy `[[Set]]` on the global
/// object. An existing non-writable global keeps its value (configurable or
/// not, frozen global included) and an existing accessor runs its setter; the
/// copy used to overwrite the property outright.
#[test]
fn annexb_block_function_global_copy_is_a_sloppy_set() {
    let src = r#"
        var r = [];
        Object.defineProperty(globalThis, "f1", { value: 1, writable: false, configurable: false });
        r.push(eval("{ function f1() {} } typeof f1"), typeof f1);
        Object.defineProperty(globalThis, "f2", { value: 1, writable: false, configurable: true });
        (0, eval)("{ function f2() {} }");
        r.push(typeof f2);
        var log = [];
        Object.defineProperty(globalThis, "f3", { get: function () { log.push("get"); return 3; }, set: function (v) { log.push("set:" + typeof v); }, configurable: true });
        (0, eval)("{ function f3() {} }");
        r.push(typeof f3, log.join("/"));
        (0, eval)("{ function f4() {} }");
        r.push(typeof f4);
        var existing = "x";
        Object.freeze(globalThis);
        (0, eval)("{ function existing() {} }");
        r.push(typeof existing);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "number,number,number,number,set:function/get,function,string"
    );
}

/// Engine paths that need an intrinsic (`new Map` linking `%Map.prototype%`,
/// `RegExp(p)` constructing `%RegExp%`, `ToObject` reaching
/// `%BigInt.prototype%`) read the realm's captured intrinsics. Whether those
/// are this realm's was decided by comparing the writable `globalThis`
/// binding with the global object, so after `globalThis = 0` every such path
/// fell back to the live (user-replaced) global binding.
#[test]
fn intrinsics_survive_rebinding_global_this() {
    let src = r#"
        var R = RegExp, M = Map, S = Set, B = BigInt;
        globalThis = 0;
        RegExp = function FakeRegExp() { return { fake: true }; };
        Map = function FakeMap() {}; Map.prototype = { fakeMap: 1 };
        Set = function FakeSet() {}; Set.prototype = { fakeSet: 1 };
        BigInt = function FakeBigInt() {}; BigInt.prototype = { fakeBig: 1 };
        var r = [];
        var re = R("a+");
        r.push(re.fake === undefined, re instanceof R);
        var m = new M([[1, 2]]);
        r.push(Object.getPrototypeOf(m) === M.prototype, m.get(1));
        var s = new S([1]);
        r.push(Object.getPrototypeOf(s) === S.prototype, s.has(1));
        r.push(Object.getPrototypeOf(Object(1n)) === B.prototype);
        r.join()
    "#;
    assert_eq!(run(src), "true,true,true,2,true,true,true");
}

/// `RegExp(pattern)` called as a function runs step 1's `IsRegExp(pattern)`
/// (one observable `@@match` read) once: the function path used to read it
/// and then hand over to the constructor path, which read it again.
#[test]
fn regexp_call_reads_match_once() {
    let src = r#"
        function P(log, t0) { return new Proxy(t0, { get: function (t, k, r) { log.push(String(k)); return Reflect.get(t, k, r); } }); }
        var a = []; RegExp(P(a, { source: "a" }));
        var b = []; var o = P(b, { [Symbol.match]: true, source: "s", flags: "i", constructor: Object });
        var re = RegExp(o);
        var c = []; RegExp(P(c, { source: "a" }), "g");
        [a.join(), b.join(), String(re), c.join()].join("|")
    "#;
    assert_eq!(
        run(src),
        "Symbol(Symbol.match),Symbol(Symbol.toPrimitive),toString,Symbol(Symbol.toStringTag)|Symbol(Symbol.match),constructor,source,flags|/s/i|Symbol(Symbol.match),Symbol(Symbol.toPrimitive),toString,Symbol(Symbol.toStringTag)"
    );
}

/// `JSON.stringify` of a Symbol wrapper object (`Object(Symbol())`): it has no
/// `[[NumberData]]`/`[[StringData]]`/`[[BooleanData]]`/`[[BigIntData]]` slot,
/// so SerializeJSONProperty serializes it as an ordinary object (`{}` plus its
/// own enumerable properties) rather than dropping it like a symbol.
#[test]
fn json_stringify_symbol_wrapper_is_an_object() {
    let src = r#"
        var s = Object(Symbol("x")); s.extra = 5;
        [JSON.stringify([Object(Symbol())]), JSON.stringify({ a: Object(Symbol()) }), JSON.stringify(s),
         JSON.stringify([Object(true), Object("s"), Object(2)])].join("|")
    "#;
    assert_eq!(run(src), "[{}]|{\"a\":{}}|{\"extra\":5}|[true,\"s\",2]");
}

/// A typed array's `.length` read by compiled code (`jit::typed`'s inline
/// length, and a speculative loop's hoisted view) honours what makes
/// `Realm::typed_accessor_intact` false, as the interpreter does: an own
/// `length` on the view, a getter or data property on a concrete prototype
/// or `%TypedArray%.prototype` (and the original getter put back), a
/// subclass's `get length()`, and `Object.setPrototypeOf` of a view or of a
/// concrete prototype (checked against node).
#[test]
fn typed_array_length_in_compiled_code_honours_redefinitions() {
    assert_eq!(
        run(r#"
        var ta = new Int32Array(3), s = 0, t = 0;
        function rd(a) { return a.length; }
        for (var i = 0; i < 20000; i++) { s += rd(ta); if (i === 10000) Object.defineProperty(ta, 'length', { value: 5 }); }
        var tb = new Uint8Array(4), u = 0;
        function rd2(a) { var k = 0; for (var j = 0; j < 3000; j++) k += a.length; return k; }
        u += rd2(tb); Object.defineProperty(Uint8Array.prototype, 'length', { get() { return 9; } }); u += rd2(tb);
        var tc = new Float64Array(2), w = 0;
        for (var q = 0; q < 20000; q++) { w += tc.length; if (q === 15000) Object.defineProperty(Object.getPrototypeOf(Int8Array.prototype), 'length', { get() { return 7; } }); }
        [s, u, w].join(' ')
    "#),
        "79998 39000 64995"
    );
    // Own `length` on one typed array; another stays intact. Hot + speculative loops.
    assert_eq!(
        run(r#"
        function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s += a[i]; return s; }
        function lens(a, n) { var k = 0; for (var j = 0; j < n; j++) k += a.length; return k; }
        var a = new Int16Array(8), b = new Int16Array(8);
        for (var i = 0; i < 8; i++) { a[i] = i; b[i] = 2 * i; }
        var r = [];
        for (var t = 0; t < 300; t++) r[0] = sum(a) + sum(b) + lens(a, 50);
        Object.defineProperty(a, 'length', { value: 3, configurable: true });
        for (var t = 0; t < 300; t++) r[1] = sum(a) + sum(b) + lens(a, 50) + lens(b, 50);
        Object.defineProperty(a, 'length', { get: function () { return 2; }, configurable: true });
        r[2] = sum(a) + lens(a, 10);
        delete a.length;
        for (var t = 0; t < 300; t++) r[3] = sum(a) + lens(a, 50);
        var c = new Float32Array(4); c.extra = 1;
        for (var t = 0; t < 300; t++) r[4] = lens(c, 20) + sum(c);
        Reflect.set({}, 'length', 6, c);
        r[5] = lens(c, 20) + (c.length);
        r.join(' ')
    "#),
        "484 609 21 428 80 126"
    );
    // A getter on a concrete prototype, then a data property, then deleted.
    assert_eq!(
        run(r#"
        function lens(a, n) { var k = 0; for (var j = 0; j < n; j++) k += a.length; return k; }
        function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s += a[i] | 0; return s; }
        var u = new Uint32Array(6), f = new Float64Array(6);
        for (var i = 0; i < 6; i++) { u[i] = i + 1; f[i] = i + 0.5; }
        var r = [];
        for (var t = 0; t < 400; t++) r[0] = lens(u, 40) + lens(f, 40) + sum(u);
        Object.defineProperty(Uint32Array.prototype, 'length', { get: function () { return 4; }, configurable: true });
        for (var t = 0; t < 400; t++) r[1] = lens(u, 40) + lens(f, 40) + sum(u);
        Object.defineProperty(Uint32Array.prototype, 'length', { value: 2, configurable: true });
        for (var t = 0; t < 400; t++) r[2] = lens(u, 40) + sum(u);
        delete Uint32Array.prototype.length;
        for (var t = 0; t < 400; t++) r[3] = lens(u, 40) + lens(f, 40) + sum(u);
        r.join(' ')
    "#),
        "501 410 83 501"
    );
    // %TypedArray%.prototype.length redefined (getter, then the original back).
    assert_eq!(
        run(r#"
        var TAP = Object.getPrototypeOf(Int8Array.prototype);
        var orig = Object.getOwnPropertyDescriptor(TAP, 'length');
        function lens(a, n) { var k = 0; for (var j = 0; j < n; j++) k += a.length; return k; }
        function sum(a) { var s = 0; for (var i = 0; i < a.length; i++) s += a[i]; return s; }
        var x = new Uint8ClampedArray(5); x.fill(3);
        var r = [];
        for (var t = 0; t < 400; t++) r[0] = lens(x, 40) + sum(x);
        Object.defineProperty(TAP, 'length', { get: function () { return this.byteLength * 2; }, configurable: true });
        for (var t = 0; t < 400; t++) r[1] = lens(x, 40) + sum(x);
        Object.defineProperty(TAP, 'length', orig);
        for (var t = 0; t < 400; t++) r[2] = lens(x, 40) + sum(x);
        Object.defineProperty(TAP, 'length', { get: Object.getOwnPropertyDescriptor(TAP, 'byteOffset').get, configurable: true });
        x = new Uint8Array(new ArrayBuffer(10), 3, 4);
        for (var t = 0; t < 400; t++) r[3] = lens(x, 40);
        r.join(' ')
    "#),
        "215 NaN 215 120"
    );
    // Subclasses: one with `get length()`, one plain; and one that gains it later.
    assert_eq!(
        run(r#"
        class Odd extends Int32Array { get length() { return 100; } }
        class Plain extends Int32Array {}
        class Later extends Float64Array {}
        function lens(a, n) { var k = 0; for (var j = 0; j < n; j++) k += a.length; return k; }
        function sum(a) { var s = 0; for (var i = 0; i < a.length && i < 50; i++) s += a[i] | 0; return s; }
        var p = new Plain(4), o = new Odd(4), l = new Later(3), z = new Int32Array(4);
        p.fill(1); o.fill(2); z.fill(3);
        var r = [];
        for (var t = 0; t < 300; t++) r[0] = lens(p, 30) + lens(z, 30) + sum(p) + sum(z);
        for (var t = 0; t < 300; t++) r[1] = lens(o, 30) + sum(o) + lens(p, 30);
        for (var t = 0; t < 300; t++) r[2] = lens(l, 30);
        Object.defineProperty(Later.prototype, 'length', { get: function () { return -1; } });
        for (var t = 0; t < 300; t++) r[3] = lens(l, 30) + lens(z, 30);
        var q = Reflect.construct(Uint16Array, [5], function F() {});
        for (var t = 0; t < 300; t++) r[4] = lens(q, 30);
        r.join(' ')
    "#),
        "256 3128 90 90 NaN"
    );
    // setPrototypeOf of a typed array, and of a concrete prototype.
    assert_eq!(
        run(r#"
        function lens(a, n) { var k = 0; for (var j = 0; j < n; j++) k += a.length; return k; }
        var a = new Int8Array(7), b = new Int8Array(2);
        var r = [];
        for (var t = 0; t < 300; t++) r[0] = lens(a, 30) + lens(b, 30);
        Object.setPrototypeOf(a, { length: 11 });
        for (var t = 0; t < 300; t++) r[1] = lens(a, 30) + lens(b, 30);
        var c = new Uint16Array(3);
        var mid = Object.create(Object.getPrototypeOf(Int8Array.prototype));
        Object.setPrototypeOf(c, mid);
        for (var t = 0; t < 300; t++) r[2] = lens(c, 30);
        Object.defineProperty(mid, 'length', { value: 21 });
        for (var t = 0; t < 300; t++) r[3] = lens(c, 30);
        Object.setPrototypeOf(Int16Array.prototype, { get length() { return 5; } });
        var d = new Int16Array(9);
        for (var t = 0; t < 300; t++) r[4] = lens(d, 30);
        Object.setPrototypeOf(b, null);
        for (var t = 0; t < 300; t++) r[5] = String(b.length) + lens(new Int8Array(1), 3);
        r.join(' ')
    "#),
        "270 390 90 630 150 undefined3"
    );
}

/// Speculative loops whose bodies branch inside themselves: a Number on one
/// arm and a string on the other (the join keeps only what both agree on),
/// a merged NaN check after a join one arm reaches without the merged op, a
/// property read after a write on one arm, an early `break`, a clamping
/// filter; and fractional Numbers stored into every integer typed-array kind
/// (truncation, Uint8Clamped's round half to even), checked against node.
#[test]
fn speculative_loops_with_branches_and_fractional_typed_stores() {
    let src = r#"
        var out = [];
        var strs = ["k0", "k1", "k22", "5"];
        function numFirst(n, strs) {
            var acc = 0, s = 0;
            for (var i = 0; i < n; i++) {
                var x;
                if (i % 97 !== 3) x = i * 0.5; else x = strs[i & 3];
                acc = acc + x;
                if (acc.length !== undefined) { s += acc.length; acc = i & 15; }
            }
            return acc + ":" + s;
        }
        out.push(numFirst(3000, strs));
        function cover(xs, ys, n) {
            var s = 0, k = 0;
            for (var i = 0; i < n; i++) {
                var a = xs[i % 7], b = ys[i % 5], p;
                if (i & 1) p = 1.5; else p = a * 2;
                var q = p * b;
                if (q === q) s += q; else { k++; s += (p === p ? p : 7); }
            }
            return s + ":" + k;
        }
        out.push(cover([1, "2", null, undefined, 2.5, {}, -3], [1, undefined, "x", 0.5, 2], 3000));
        function reuse(o, n) {
            var s = 0;
            for (var i = 0; i < n; i++) {
                var a = o.p;
                if (i & 1) o.p = a + 1;
                else if ((i & 7) === 2) o.p = strs[i & 3];
                var b = o.p;
                if (b.length !== undefined) { s += b.length; o.p = i & 3; } else s += b - a;
            }
            return s;
        }
        out.push(reuse({ p: 0 }, 3000));
        function find(a, x) { var i = 0; for (; i < a.length; i++) { if (a[i] === x) break; } return i; }
        var ia = new Int32Array(1000);
        for (var i = 0; i < 1000; i++) ia[i] = i * 3;
        var f = 0;
        for (var k = 0; k < 30; k++) f += find(ia, ((k * 79) % 1100) * 3);
        out.push(f);
        function clamp(src, dst, k) {
            for (var i = 0; i < src.length; i++) {
                var v = src[i] * k - 7;
                if (v > 255) v = 255; else if (v < 0) v = 0;
                dst[i] = v;
            }
            var h = 0;
            for (var i = 0; i < dst.length; i++) h = (h * 31 + dst[i]) % 1000003;
            return h;
        }
        var src = new Float64Array(600);
        for (var i = 0; i < 600; i++) src[i] = (i * 37) % 300 - 20 + (i & 3) * 0.25;
        out.push(clamp(src, new Uint8Array(600), 1.25), clamp(src, new Uint8ClampedArray(600), 1.25), clamp(src, new Int8Array(600), 0.75));
        var vals = [0.5, 1.5, 2.5, -0.5, -1.5, 254.5, 255.5, 2147483648.5, -2147483649.5, 4294967297.25, 1e19, NaN, -Infinity];
        var kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array];
        function fill(d, v) { for (var r = 0; r < 50; r++) for (var i = 0; i < v.length; i++) d[i] = v[i] * 1; }
        for (var j = 0; j < kinds.length; j++) { var d = new kinds[j](vals.length); fill(d, vals); out.push(Array.prototype.join.call(d, " ")); }
        out.join()
    "#;
    assert_eq!(
        run(src),
        concat!(
            "127130.5:221,6646.5:1457,2625,14505,563960,178256,777861,0 1 2 0 -1 -2 -1 0 -1 1 0 0 0,",
            "0 1 2 0 255 254 255 0 255 1 0 0 0,0 2 2 0 0 254 255 255 0 255 255 0 0,",
            "0 1 2 0 -1 254 255 0 -1 1 0 0 0,0 1 2 0 65535 254 255 0 65535 1 0 0 0,",
            "0 1 2 0 -1 254 255 -2147483648 2147483647 1 -1981284352 0 0,",
            "0 1 2 0 4294967295 254 255 2147483648 2147483647 1 2313682944 0 0"
        )
    );
}

/// The integer version of loops over element reads (`numeric::int32::elems`):
/// a table CRC, `>>>` results and Uint32 elements held as their bits, a
/// bit-set loop indexing through element reads, over typed arrays of
/// several kinds, plain arrays, one with a hole / a double / `-0` / a
/// string, and indices past the end (checked against node).
#[test]
fn integer_loops_over_element_reads() {
    let src = r#"
        var out = [];
        var T = new Uint32Array(256);
        for (var n = 0; n < 256; n++) { var c = n; for (var k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; T[n] = c >>> 0; }
        function crc(b) { var c = -1; for (var i = 0; i < b.length; i++) c = T[(c ^ b[i]) & 0xff] ^ (c >>> 8); return (c ^ -1) >>> 0; }
        var u8 = new Uint8Array(3000);
        for (var i = 0; i < u8.length; i++) u8[i] = (i * 31 + 7) & 255;
        var plain = Array.prototype.slice.call(u8, 0, 500), holey = plain.slice();
        delete holey[100]; holey[200] = 2.5; holey[201] = -0; holey[202] = "7";
        out.push(crc(u8), crc(plain), crc(holey), crc(new Int16Array(plain)), crc(new Float64Array(plain)));
        function mix(t, o, n) { var h = 7; for (var i = 0; i < n; i++) h = ((t[i & 63] >>> (i & 7)) ^ o[i & 7]) ^ (h << 1); return h; }
        var big = new Uint32Array(64);
        for (var i = 0; i < 64; i++) big[i] = (0x9e3779b9 * (i + 1)) >>> 0;
        out.push(mix(big, new Uint8Array(8).fill(3), 3000), mix(big, [1, 2, , 4, 5.5, 6, 7, 8], 3000), mix(Array.prototype.slice.call(big), [1, 2, 3, 4, 5, 6, 7, 8], 3000));
        function bits(rows, cols, R, C, n) { var a = 0; for (var i = 0; i < n; i++) { var j = i % 81; a = (a + (~(rows[R[j]] | cols[C[j]]) & 0x3fe)) | 0; } return a; }
        var R = new Uint8Array(81), C = new Uint8Array(81), rows = new Uint16Array(9), cols = new Uint16Array(9);
        for (var i = 0; i < 81; i++) { R[i] = (i / 9) | 0; C[i] = i % 9; }
        for (var i = 0; i < 9; i++) { rows[i] = (i * 37) & 0x3fe; cols[i] = (i * 91) & 0x3fe; }
        out.push(bits(rows, cols, R, C, 3000), bits(rows, cols, R, new Uint8Array(81).fill(12), 3000));
        out.join()
    "#;
    assert_eq!(
        run(src),
        concat!(
            "2803193529,572011418,3660864733,572011418,572011418,",
            "-56190379,-1966019550,-357528510,1706200,2623776"
        )
    );
}

/// A `+` whose string result would pass the maximum string length throws a
/// `RangeError` on every path: the generic `+` (a call's operands, an
/// object's `toString`, a property value) used the non-throwing concatenation
/// and went on with the error's text "Invalid string length" as the value.
#[test]
fn over_long_concatenation_throws_range_error() {
    let src = r#"
        var r = [];
        function h1(a, b) { return a + b; }
        function t(f) { try { var v = f(); r.push("noerr:" + typeof v); } catch (e) { r.push(e.constructor.name); } }
        t(function () { var s = "x"; for (var i = 0; i < 40; i++) s = s + s; return s; });
        t(function () { var s = "x"; for (var i = 0; i < 40; i++) s = h1(s, s); return s; });
        t(function () { var o = { x: "x" }; for (var i = 0; i < 40; i++) o.x = h1(o.x, o.x) + 1; return o.x; });
        t(function () { var s = "w", o = { toString: function () { return s; } }; for (var i = 0; i < 40; i++) s = s + o; return s; });
        r.join()
    "#;
    assert_eq!(run(src), "RangeError,RangeError,RangeError,RangeError");
}

/// A promoted loop with no speculative version (here: it calls `Math.imul`)
/// keeps its global ops' validated binding addresses between back-edge
/// polls; a call one of its generic ops made (a typed store's `valueOf`, a
/// getter) could change what they mean and the loop went on using them: a
/// global `var` made non-writable mid-loop was still written, and bindings
/// added by an indirect `eval` (which may move the binding table) were read
/// through stale addresses (`Math` came back as something else).
#[test]
fn promoted_loop_globals_revalidate_after_a_call() {
    let src = r#"
        var h = 0, x = 0, y = 0, i = 0, cnt = 0;
        var tgt = new Float64Array(16), keys = [];
        for (var q = 0; q < 3000; q++) keys.push(q & 15);
        keys[1000] = { valueOf: function () { Object.defineProperty(globalThis, "x", { writable: false }); return 3; } };
        for (i = 0; i < 3000; i++) {
            x = (x + h) | 0;
            h = Math.imul(i, 16777619);
            tgt[i & 15] = keys[i];
        }
        var r = [x];
        var o = {};
        Object.defineProperty(o, "p", { get: function () {
            cnt++;
            if (cnt === 1500) Object.defineProperty(globalThis, "y", { writable: false });
            if (cnt % 500 === 0) { var s = ""; for (var k = 0; k < 200; k++) s += "var nv" + cnt + "_" + k + " = " + k + ";"; (0, eval)(s); }
            return 1;
        } });
        function second() {
            for (var j = 0; j < 3000; j++) {
                y = (y + h + o.p) | 0;
                h = Math.imul(h ^ j, 16777619);
            }
        }
        second();
        r.push(y, h, cnt, typeof nv3000_199);
        r.join()
    "#;
    assert_eq!(run(src), "939496004,-1785025331,-711174563,3000,number");
}

/// Every string-producing builtin enforces the string length cap the way `+`
/// does: a result past `max_string_len` throws `RangeError("Invalid string
/// length")`, checked while the buffer grows (join, String.raw, replaceAll,
/// JSON.stringify, escape and encodeURIComponent used to build the whole
/// over-long string, gigabytes at the default cap). Results at or under the
/// cap are unaffected.
#[test]
fn string_builders_enforce_the_length_cap() {
    let low = crate::limits::Limits {
        max_string_len: 100,
        ..crate::limits::Limits::default()
    };
    let src = r#"
        var s = "abcdefghij", a12 = Array(12).fill(s), a9 = Array(9).fill(s);
        var sp = []; sp.length = 60;
        var cases = [
            () => a12.join(""), () => a9.join(""),
            () => [s, s, s].join(s.repeat(5)),
            () => a12.join(), () => String(a12), () => a12.toString(), () => a12.toLocaleString(),
            () => sp.join("xy"),
            () => "aaaaaaaaaaaa".replaceAll("a", s), () => "aaaaaaaaa".replaceAll("a", s),
            () => "aaaaaaaaaaaa".replace(/a/g, s), () => "aaaaaaaaaaaa".replaceAll("a", () => s),
            () => String.raw({ raw: a12 }), () => String.raw({ raw: [s, s] }, s.repeat(9)),
            () => JSON.stringify(a12), () => JSON.stringify({ a: s.repeat(5), b: s.repeat(5) }),
            () => JSON.stringify(Array(40).fill(12345)),
            () => escape("Ā".repeat(20)), () => escape("Ā".repeat(10)),
            () => encodeURIComponent("Ā".repeat(20)), () => encodeURI("Ā".repeat(10)),
            () => new Float64Array(30).fill(0.25).join(), () => new Float64Array(30).fill(0.25).toLocaleString(),
        ];
        cases.map(function (f) {
            try { return "ok" + f().length; } catch (e) { return e.name === "RangeError" && e.message === "Invalid string length" ? "R" : e.name; }
        }).join(" ")
    "#;
    let out = eval_source_on(src, low).expect("runs").1;
    assert_eq!(
        out,
        "R ok90 R R R R R R R ok90 R R R R R R R R ok60 R ok60 R R"
    );
}

/// `Array.prototype.<m>.call(typedArray)` is the generic algorithm: its
/// `LengthOfArrayLike` is `Get(O, "length")`, so an own (or inherited)
/// `length` property shadowing `%TypedArray%.prototype.length` is honored,
/// read once, and indices past the view are absent (`HasProperty` false).
/// The engine used the view's internal length for join/slice/indexOf/
/// reduce/forEach/at/flat/toReversed/toSorted and friends, and
/// `Array.prototype.concat.call(ta)` spread the view instead of wrapping it.
/// The array iterators keep the internal length, as specified.
#[test]
fn generic_array_methods_read_a_typed_arrays_length_property() {
    let src = r#"
        function mk(len) {
            var ta = new Uint8Array([1, 2, 3, 4, 5, 6]);
            Object.defineProperty(ta, "length", { value: len });
            return ta;
        }
        var A = Array.prototype, r = [];
        r.push(A.join.call(mk(3), "-"), A.join.call(mk(8), "-"), String(A.slice.call(mk(8))));
        r.push(A.slice.call(mk(2.7)).length, A.indexOf.call(mk(3), 4), A.includes.call(mk(8), undefined));
        r.push(A.reduce.call(mk(8), function (a, x) { return a + x; }, 0), A.at.call(mk(3), -1));
        r.push(String(A.flat.call(mk(2))), String(A.toReversed.call(mk(8))), String(A.toSorted.call(mk(3))));
        r.push(A.toLocaleString.call(mk(2)), A.findLast.call(mk(3), function (x) { return x < 9; }));
        r.push(Array.from(A.keys.call(mk(2))).length);
        var c = A.concat.call(new Uint8Array([1, 2]), [3]);
        r.push(c.length, c[0] instanceof Uint8Array);
        var reads = 0, t = new Int16Array([5, 6, 7, 8]);
        Object.defineProperty(t, "length", { get: function () { reads++; return 2; } });
        r.push(A.join.call(t), A.slice.call(t).length, reads, t.join("+"));
        r.join(" | ")
    "#;
    assert_eq!(
        run(src),
        "1-2-3 | 1-2-3-4-5-6-- | 1,2,3,4,5,6,, | 2 | -1 | true | 21 | 3 | 1,2 | ,,6,5,4,3,2,1 | 1,2,3 \
         | 1,2 | 3 | 6 | 2 | true | 5,6 | 2 | 2 | 5+6+7+8"
    );
}

/// The engine's own host (the `kataan run` CLI) provides `setInterval` /
/// `clearInterval` beside `setTimeout`: an interval re-fires every `delay`
/// virtual ms (at least 1) in fire-time order with the other timers, passes
/// its extra arguments each time, keeps its id, and stops when cleared, from
/// inside its own callback or from another timer (a fire-time tie goes to
/// the timer queued first, as in `hostrun`). `clearTimeout` and
/// `clearInterval` cancel either kind.
#[test]
fn set_interval_repeats_until_cleared() {
    let src = r#"
        var log = [], n = 0;
        var a = setInterval(function (tag) {
            log.push(tag + (++n));
            if (n === 4) clearInterval(a);
        }, 10, "a");
        var b = setInterval(function () { log.push("b"); }, 25);
        setTimeout(function () { log.push("t30"); }, 30);
        setTimeout(function () { clearTimeout(b); log.push("stop-b"); }, 60);
        var z = setInterval(function () { log.push("zero"); clearInterval(z); }, 0);
        var never = setInterval(function () { log.push("never"); }, 5);
        clearInterval(never);
        Promise.resolve().then(function () { log.push("micro"); });
        setTimeout(function () { console.log(log.join(" ") + " ids=" + (typeof a) + (a !== b)); }, 100);
    "#;
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    assert_eq!(
        interp.output(),
        "micro zero a1 a2 b t30 a3 a4 b stop-b ids=numbertrue\n"
    );
}

/// `[[Set]]` of an index the array does not own runs OrdinarySet's
/// prototype-chain lookup, so an inherited index setter on
/// `Array.prototype` fires (and no own property is made) for a hole that
/// `fill` writes and for an index past a sparse array's dense store (a
/// `new Array(n)` with `n` past the dense cap). Both stored the element
/// directly.
#[test]
fn hole_writes_reach_inherited_index_setters() {
    let src = r#"
        var n = 0;
        Object.defineProperty(Array.prototype, "5", { set: function () { n++; }, configurable: true });
        var a = new Array(10).fill(9);
        var r = [n, a.hasOwnProperty(5)].join();
        Object.defineProperty(Array.prototype, "1099999", { set: function () { n += 10; }, configurable: true });
        var b = new Array(1100000).fill(9);
        r += " " + [n, b.hasOwnProperty(1099999), b.hasOwnProperty(5)];
        var d = new Array(1100000); d[5] = 1; d[6] = 2;
        r += " " + [n, d.hasOwnProperty(5), d[6]];
        delete Array.prototype[5]; delete Array.prototype[1099999];
        var e = new Array(10).fill(1);
        r += " " + [e.hasOwnProperty(5), n];
        r
    "#;
    assert_eq!(run(src), "1,false 12,false,false 13,false,2 true,13");
}

/// The global object record's fast paths (`nbvm::global_obj`): reads and
/// writes of names the global scope does not bind but the global object owns
/// as plain data properties (implicit globals), in loops the JIT compiles,
/// stay exact when the property becomes an accessor, is deleted and
/// recreated, is shadowed by a global lexical an indirect `eval` declares, or
/// is made non-writable mid-loop.
#[test]
fn global_object_record_fast_paths_track_redefinitions() {
    let src = r#"
        var r = [];
        cnt = 0; acc = 0; var log = 0;
        function rd() { return cnt; }
        function wr(v) { cnt = v; }
        for (var i = 0; i < 3000; i++) {
            wr(rd() + 1);
            acc = (acc + cnt) | 0;
            if (i === 2000) {
                var store = cnt;
                Object.defineProperty(globalThis, "cnt", { get: function () { log++; return store; }, set: function (v) { store = v * 2; }, configurable: true });
            }
            if (i === 2500) { delete globalThis.cnt; cnt = -1; }
        }
        r.push(cnt, acc, log);
        sh = 1; var tot = 0;
        function rs() { return sh; }
        function ws(v) { sh = v; }
        for (var j = 0; j < 3000; j++) {
            if (j === 1500) (0, eval)("let sh = 1000;");
            if (j === 2200) Object.defineProperty(globalThis, "sh", { writable: false });
            ws(rs() + 1);
            tot = (tot + rs()) % 1000003;
        }
        r.push(sh, globalThis.sh, tot);
        r.join()
    "#;
    assert_eq!(run(src), "498,124251,1000,2201,2201,184088");
}

/// Heap values stored into global `var`s, implicit globals and `globalThis`
/// properties from compiled loops go through the write barrier (the global
/// object is old; the stored objects young).
#[test]
fn global_object_heap_stores_keep_young_values_alive() {
    let src = r#"
        var r = [];
        hv = null; var last = null, keep = [], s = 0;
        function mk(i) { hv = { i: i, next: hv && hv.i }; }
        for (var i = 0; i < 5000; i++) {
            mk(i);
            last = { i: i, h: hv };
            globalThis.gp = [i];
            if ((i & 511) === 0) keep.push(last, gp);
            s = (s + hv.i + (hv.next | 0) + last.h.i + gp[0]) % 1000003;
        }
        var t = 0;
        for (var k = 0; k < keep.length; k++) t += keep[k].i !== undefined ? keep[k].h.i : keep[k][0];
        r.push(s, t, hv.i, last.i, gp[0]);
        r.join()
    "#;
    assert_eq!(run(src), "984854,46080,4999,4999,4999");
}

/// `setTimeout` / `setInterval` validate their arguments at scheduling time:
/// a non-callable callback is a TypeError then (it used to be queued, and
/// its firing failed the whole event loop), the delay runs the full
/// `ToNumber` (an object's `valueOf`), and a delay past the 32-bit timer
/// range (`2**31`) is the minimum delay, as in Node (it used to fire last).
#[test]
fn timer_arguments_checked_at_schedule_time() {
    let src = r#"
        var log = [];
        setTimeout(function () { log.push("big"); }, 2 ** 31);
        setTimeout(function () { log.push("five"); }, 5);
        setTimeout(function () { log.push("s3"); }, "3");
        setTimeout(function () { log.push("obj4"); }, { valueOf: function () { return 4; } });
        setTimeout(function () { log.push("nan"); }, NaN);
        var errs = [];
        [undefined, "code", 5, {}].forEach(function (cb) {
            try { setTimeout(cb, 1); errs.push("no"); } catch (e) { errs.push(e instanceof TypeError); }
            try { setInterval(cb, 1); errs.push("no"); } catch (e) { errs.push(e instanceof TypeError); }
        });
        setTimeout(function () { console.log(log.join(" ") + " " + errs.join()); }, 50);
    "#;
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    assert_eq!(
        interp.output(),
        "big nan s3 obj4 five true,true,true,true,true,true,true,true\n"
    );
}

/// `structuredClone` is the HTML structured clone: RegExps, typed arrays,
/// DataViews, primitive wrappers and Errors are rebuilt (they came back as
/// empty plain objects), an array keeps its holes and extra properties,
/// getters run, a `transfer`red buffer is moved, and an uncloneable value
/// (Proxy, WeakMap, Promise, `arguments`, a function or symbol property) is a
/// DataCloneError.
#[test]
fn structured_clone_follows_the_html_algorithm() {
    let src = r#"
        var r = [];
        var re = /ab+c/gi; re.lastIndex = 2;
        var cr = structuredClone(re);
        r.push(cr instanceof RegExp, cr.source, cr.flags, cr.lastIndex);
        var ab = new ArrayBuffer(8); new Uint8Array(ab).set([1, 2, 3, 4, 5, 6, 7, 8]);
        var two = structuredClone({ a: new Uint16Array(ab, 2, 2), b: new DataView(ab, 4) });
        r.push(two.a.buffer === two.b.buffer, two.a.byteOffset, two.a.length, two.a[0], two.b.getUint8(0));
        var wr = structuredClone([new Number(4), new String("hey"), Object(5n)]);
        r.push(typeof wr[0], wr[0] + 1, wr[1].length, typeof wr[2].valueOf());
        var e = structuredClone(new TypeError("tm", { cause: { c: 1 } }));
        r.push(e instanceof TypeError, e.message, e.cause.c, Object.keys(e).length);
        var a = [1, , 3]; a.extra = "x";
        var ca = structuredClone(a);
        r.push(ca.length, 1 in ca, ca.extra);
        var cg = structuredClone({ get g() { return 7; } });
        r.push(JSON.stringify(Object.getOwnPropertyDescriptor(cg, "g")));
        var tr = new ArrayBuffer(4); new Uint8Array(tr)[0] = 9;
        var ct = structuredClone({ x: tr }, { transfer: [tr] });
        r.push(tr.byteLength, ct.x.byteLength, new Uint8Array(ct.x)[0]);
        [new Proxy({}, {}), new WeakMap(), Promise.resolve(), (function () { return arguments; })(),
         { f: function () {} }, { s: Symbol() }].forEach(function (v) {
            try { structuredClone(v); r.push("cloned"); } catch (err) { r.push(err.name); }
        });
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,ab+c,gi,0,true,2,2,1027,5,object,5,3,bigint,true,tm,1,0,3,false,x,\
         {\"value\":7,\"writable\":true,\"enumerable\":true,\"configurable\":true},0,4,9,\
         DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError,DataCloneError"
    );
}

/// The engine's `console` has `info` / `debug` (printing like `log`) and
/// `error` / `warn` (the diagnostic stream: stderr, so not in the captured
/// `console.log` output). A program calling `console.error` died with
/// "error is not a function".
#[test]
fn console_has_error_warn_info_debug() {
    let src = r#"
        console.log("a");
        console.error("to stderr", 1);
        console.warn("warned");
        console.info("i", 2);
        console.debug("d");
        console.log([console.info.name, console.error.name, typeof console.warn].join());
    "#;
    let program = Parser::parse_program(src).expect("parse");
    let mut interp = Interp::new();
    interp.run(&program).expect("exec");
    assert_eq!(interp.output(), "a\ni 2\nd\ninfo,error,function\n");
}

/// An unlabeled `break` leaves the innermost enclosing loop or `switch`, past
/// any labeled block or labeled `if` in between (ECMA-262 14.13 / 14.15: only
/// `break L` leaves the labeled statement `L`). The compiler gave a labeled
/// non-loop its own break target and an unlabeled `break` took the innermost
/// one, so `for (...) { L: { if (c) break; } }` kept looping.
#[test]
fn unlabeled_break_skips_labeled_blocks() {
    let src = r#"
        var t = [];
        for (var v of [1, 2, 3]) { L: { if (v === 2) break; t.push("in" + v); } t.push("after" + v); }
        t.push("|");
        for (var i = 0; i < 3; i++) { L: { if (i === 1) break; t.push("in" + i); } t.push("after" + i); }
        t.push("|");
        var k = 0; while (k < 3) { k++; M: { N: { if (k === 2) break; } t.push("w" + k); } }
        t.push("|");
        for (var i = 0; i < 3; i++) { L: if (i === 1) break; else t.push("e" + i); }
        t.push("|");
        for (var i = 0; i < 3; i++) { L: { if (i === 1) break L; t.push("bl" + i); } t.push("a" + i); }
        t.push("|");
        switch (1) { case 1: L: { break; } t.push("nope"); }
        function f() {
            var r = [];
            for (var i = 0; i < 3; i++) {
                L: { try { if (i === 1) break; r.push("try" + i); } finally { r.push("fin" + i); } }
            }
            return r.join(" ");
        }
        t.push(f());
        t.join(" ")
    "#;
    assert_eq!(
        run(src),
        "in1 after1 | in0 after0 | w1 | e0 | bl0 a0 a1 bl2 a2 | try0 fin0 fin1"
    );
}

/// An array index kept outside the dense elements (an accessor, a sparse
/// element) takes its ascending place among the integer keys of
/// `Object.keys` / `values` / `entries` / `for-in` (OrdinaryOwnPropertyKeys);
/// it came after the dense indices. `values`/`entries` re-check each index
/// (an earlier getter may delete a later one). And an exotic object's
/// synthesized own keys (an array's or String's `length`, a function's
/// `length`/`name`, a RegExp's `lastIndex`) shadow an enumerable inherited
/// property of the same name in `for-in` (EnumerateObjectProperties).
#[test]
fn exotic_own_keys_order_and_shadow() {
    let src = r#"
        var fin = function (o) { var r = []; for (var k in o) r.push(k); return r.join(); };
        var a = [1, 2, 3];
        Object.defineProperty(a, "0", { get: function () { return 9; }, enumerable: true, configurable: true });
        var c = [10]; c.name = "n"; c[50] = "far"; c[7] = "mid";
        var e = [0, 1, 2];
        Object.defineProperty(e, "0", { get: function () { delete e[2]; return "f"; }, enumerable: true, configurable: true });
        var p = { a: 1, length: 5, name: "p", lastIndex: 3, z: 6 };
        var arr = [1, 2]; Object.setPrototypeOf(arr, p);
        var fn = function g(x) {}; Object.setPrototypeOf(fn, p);
        var re = /x/; Object.setPrototypeOf(re, p);
        var str = new String("ab"); Object.setPrototypeOf(str, p);
        [Object.keys(a).join(), Object.values(a).join(), fin(a), Object.keys(c).join(),
         JSON.stringify(Object.entries(e)), fin(arr), fin(fn), fin(re), fin(str)].join(" ")
    "#;
    assert_eq!(
        run(src),
        "0,1,2 9,2,3 0,1,2 0,7,50,name [[\"0\",\"f\"],[\"1\",1]] 0,1,a,name,lastIndex,z \
         a,lastIndex,z a,length,name,z 0,1,a,name,lastIndex,z"
    );
}

/// A raw lone surrogate survives `JSON.parse` on the paths that go through a
/// reviver or a non-string `text`, as it did with a plain string and no reviver:
/// keys, values and `context.source` all became U+FFFD. `JSON.rawJSON` as well.
#[test]
fn json_parse_keeps_raw_lone_surrogates_with_a_reviver() {
    let src = r#"
        var esc = (s) => s.replace(/[^ -~]/g, (c) => "\\u" + c.charCodeAt(0).toString(16));
        var keep = (k, v) => v, r = [];
        r.push(esc(Object.keys(JSON.parse('{"a\ud800":"\udc00"}', keep))[0]));
        r.push(esc(JSON.parse('{"a":"\udc00"}', keep).a));
        JSON.parse('"\ud800"', (k, v, c) => { r.push(esc(c.source)); return v; });
        r.push(esc(JSON.parse(new String('"\ud800"'))));
        r.push(esc(JSON.parse({ toString() { return '"\ud800"'; } }, keep)));
        // A real private-use character keeps its identity beside a stand-in.
        r.push(esc(JSON.parse('"\u{F0000}\ud800"', keep)));
        r.push(esc(JSON.stringify({ a: JSON.rawJSON('"\ud800"') })));
        [r.join(" "), (() => { try { JSON.parse('[\ud800]', keep); } catch (e) { return e.name; } })()].join("|")
    "#;
    assert_eq!(
        run(src),
        "a\\ud800 \\udc00 \"\\ud800\" \\ud800 \\ud800 \\udb80\\udc00\\ud800 {\"a\":\"\\ud800\"}|SyntaxError"
    );
}

/// `for-in` over an ordinary object whose chain holds a proxy never fires the
/// proxy's `has` trap (the per-key liveness check was a real `key in obj`), and a
/// key deleted before its turn is skipped wherever it lived, also through a proxy.
#[test]
fn for_in_through_a_proxy_on_the_chain_does_not_ask_has() {
    let src = r#"
        var has = 0;
        var p = new Proxy({ c: 1 }, { has(t, k) { has++; return Reflect.has(t, k); } });
        var o = Object.create(p); o.own = 1;
        var r = [];
        for (var k in o) r.push(k);
        for (var k in Object.create(o)) r.push(k);
        var del = [];
        var t = { p: 1, q: 2 };
        var d = Object.create(new Proxy(t, {}));
        d.a = 1; d.b = 2; d.e = 3;
        for (var k in d) { del.push(k); if (k === "a") { delete d.b; delete t.q; } }
        var viaProxy = [], pt = { a: 1, b: 2 };
        for (var k in new Proxy(pt, {})) { viaProxy.push(k); delete pt.b; }
        [r.join(), has, del.join(), viaProxy.join()].join("|")
    "#;
    assert_eq!(run(src), "own,c,own,c|0|a,e,p|a");
}

/// A write to a global `let` is not a write to a like-named property of the
/// global object, which `globalThis.s = "prop"` can make before the binding is
/// initialized: `s = 5` also stored into the property (the `var` mirror asked
/// only whether the object owns the name), on the host's path, the VM's fast path
/// and compiled code's. A `var` still has the one location.
#[test]
fn global_let_write_leaves_like_named_property_alone() {
    let src = r#"
        globalThis.s = "prop";
        globalThis.c = "propc";
        let s = 0;
        class c {}
        var v = 1;
        var r = [];
        s = 5;
        r.push(s, globalThis.s);
        function w(n) { for (var i = 0; i < n; i++) { s = i; v = i; } }
        w(3);
        r.push(s, globalThis.s, v, globalThis.v);
        w(20000);
        r.push(s, globalThis.s, v, globalThis.v);
        for (let i = 0; i < 20000; i++) { s = s + 1; }
        r.push(s, globalThis.s);
        c = 1;
        r.push(c, globalThis.c);
        globalThis.s = "again";
        r.push(s, globalThis.s);
        r.join()
    "#;
    assert_eq!(
        run(src),
        "5,prop,2,prop,2,2,19999,prop,19999,19999,39999,prop,1,propc,39999,again"
    );
}

/// `parseInt` in a radix the spec lets approximate still names the nearest
/// Number: the digit-by-digit accumulation rounded at every step past 2^53.
#[test]
fn parse_int_rounds_once_in_every_radix() {
    let src = r#"
        function exact(s, r) {
            var v = 0n;
            for (var c of s) v = v * BigInt(r) + BigInt(parseInt(c, 36));
            return Number(v);
        }
        var cases = [["661433031661466022443", 7], ["c27813677c7592817723cb37c", 13],
            ["ro7c27losu90fm9q86oqimfdccb", 31], ["bf15hfh7310c9354f", 21], ["zzzzzzzzzzzzzzzzzzzz", 36],
            ["2".repeat(700), 3], ["z".repeat(198), 36], ["0".repeat(50) + "5enioo9i603mo759o6f9h6m0d", 25]];
        var r = cases.map(function (c) { return parseInt(c[0], c[1]) === exact(c[0], c[1]); });
        r.push(parseInt("z".repeat(199), 36), parseInt("2".repeat(1200), 3), parseInt("-" + "6".repeat(30), 7) === -exact("6".repeat(30), 7));
        r.join()
    "#;
    assert_eq!(
        run(src),
        "true,true,true,true,true,true,true,true,Infinity,Infinity,true"
    );
}

/// A default-rounded compact number past the largest suffix keeps no fraction
/// digit: its mantissa's integer digits span several parts, and the re-round
/// took that to mean the fraction it had itself asked the crate for was absent
/// (`123,456.789012T`, and `99,999,999,999.999985T` for `1e23`).
#[cfg(feature = "intl")]
#[test]
fn compact_mantissa_past_the_largest_suffix_is_rounded() {
    let src = r#"
        var nf = new Intl.NumberFormat("en", { notation: "compact" });
        var pct = new Intl.NumberFormat("en", { notation: "compact", style: "percent" });
        var neg = new Intl.NumberFormat("en", { notation: "compact", roundingMode: "ceil" });
        [nf.format(1e23), nf.format(123456789012345680), nf.format(1e15), nf.format(999999999999999900),
         pct.format(1e21), neg.format(-123456789012345680), neg.format(123456789012345680),
         new Intl.NumberFormat("en", { notation: "compact", compactDisplay: "long" }).format(1e23),
         new Intl.NumberFormat("ar-EG", { notation: "compact" }).format(123456789012345680).length > 0,
         nf.formatToParts(999999999999999900).map(function (p) { return p.type + ":" + p.value; }).join(" ")].join("|")
    "#;
    assert_eq!(
        run(src),
        "100,000,000,000T|123,457T|1000T|1,000,000T|100,000,000,000T%|-123,456T|123,457T|\
         100,000,000,000 trillion|true|\
         integer:1 group:, integer:000 group:, integer:000 compact:T"
    );
}

/// `Intl.DateTimeFormat` renders every field it was asked for, also when no CLDR
/// skeleton has the combination: `{weekday, era}` formatted as the empty string,
/// `{weekday, year}` lost the weekday, `{hour, fractionalSecondDigits}` the
/// fraction. Every subset of the fields, in a few locales.
#[cfg(feature = "intl")]
#[test]
fn date_time_format_keeps_every_requested_field() {
    let src = r#"
        var d = new Date(Date.UTC(2024, 0, 5, 13, 4, 5, 678));
        var f = { weekday: "long", era: "short", year: "numeric", month: "short", day: "numeric",
            hour: "numeric", minute: "numeric", second: "numeric", fractionalSecondDigits: 2, timeZoneName: "short" };
        var names = Object.keys(f), bad = [];
        ["en-US", "de", "ja"].forEach(function (loc) {
            for (var m = 1; m < 1 << names.length; m++) {
                var o = { timeZone: "UTC" };
                names.forEach(function (n, i) { if (m & (1 << i)) o[n] = f[n]; });
                var have = {};
                new Intl.DateTimeFormat(loc, o).formatToParts(d).forEach(function (p) { have[p.type] = 1; });
                names.forEach(function (n, i) {
                    if (m & (1 << i) && !have[n === "fractionalSecondDigits" ? "fractionalSecond" : n]) bad.push(loc + m + n);
                });
            }
        });
        function en(o) { o.timeZone = "UTC"; return new Intl.DateTimeFormat("en-US", o).format(d); }
        [bad.length, en({ weekday: "long", era: "short" }), en({ weekday: "long", year: "numeric" }),
         en({ era: "long", day: "numeric" }), en({ dayPeriod: "long", fractionalSecondDigits: 1 }),
         en({ weekday: "long", month: "long", day: "numeric" }), en({ era: "short", year: "numeric" })].join("|")
    "#;
    assert_eq!(
        run(src),
        "0|Friday AD|2024 Friday|5 Anno Domini|in the afternoon 6|Friday, January 5|2024 AD"
    );
}

/// A constructor that is a straight run of `this.k = param` stores, inlined
/// into its hot caller, makes the run's adds at once — exactly as one by
/// one: a setter later put on the prototype for the second key sees the
/// first already added (and its throw ends the construct there), a
/// non-Number value takes a Number-only slot's slow path, and a recursive
/// builder compiled before its `new` sites ran (which inlines the
/// constructor once it warms) still meets a setter added afterwards.
#[test]
fn constructor_add_runs_match_one_by_one_adds() {
    let src = r#"
        var out = [];
        class V { constructor(x, y) { this.x = x; this.y = y; } }
        function mk(n, a) { var s = 0, last; for (var i = 0; i < n; i++) { last = new V(i, a); s += last.x + last.y; } return [s, last]; }
        var r = mk(3000, 2); out.push(r[0] + ":" + Object.keys(r[1]));
        var seen = [];
        Object.defineProperty(V.prototype, "y", { configurable: true, set(v) { seen.push(Object.keys(this).join(",")); if (v === 3) throw new RangeError("y"); } });
        var caught = 0;
        for (var i = 0; i < 200; i++) { try { new V(i, i % 4); } catch (e) { caught++; } }
        out.push(caught + ":" + seen.length + ":" + seen[7]);
        delete V.prototype.y;
        r = mk(3000, "s"); out.push(r[0].length + ":" + typeof r[1].y + ":" + Object.keys(r[1]));
        class T { constructor(l, r) { this.l = l; this.r = r; } }
        function build(d) { return d === 0 ? new T(null, null) : new T(build(d - 1), build(d - 1)); }
        function count(t) { return t === undefined ? 0 : t.l === null ? 1 : 1 + count(t.l) + count(t.r); }
        var c = 0;
        for (var k = 0; k < 4; k++) c += count(build(9));
        Object.defineProperty(T.prototype, "r", { configurable: true, set(v) { c += 1000; } });
        c += count(build(3));
        out.push(c);
        out.join("|")
    "#;
    assert_eq!(run(src), "4504500:x,y|50:200:x|13891:string:x,y|4096");
}

/// A chain of derived class constructors inlined whole into a hot `new`
/// (each `super(...)` a construct site of its own) and an inlined accessor
/// pair whose guards prove their receiver behave as the calls they replace:
/// a base constructor's throw ends the construct, a second `super()`
/// throws after the parent ran, a parent swapped by `Object.setPrototypeOf`
/// is the one constructed, `new.target` is passed down (also from
/// `Reflect.construct`), and a prototype method replaced by a plain store
/// or an accessor redefined mid-loop is the one called.
#[test]
fn inlined_super_chains_and_proved_accessors_match_calls() {
    let src = r#"
        var out = [];
        class A { constructor(x) { if (x === -1) throw new RangeError("a"); this.x = x; this.t = new.target.name; } }
        class B extends A { constructor(x, y) { super(x); this.y = y; } }
        class C extends B { constructor(x, y, z) { super(x, y); this.z = z; } }
        class X { constructor(x) { this.w = x; } }
        class D extends A { constructor(x, twice) { super(x); if (twice) super(x); this.d = 1; } }
        function mk(n) { var s = 0, last; for (var i = 0; i < n; i++) { last = new C(i, 1, 2); s += last.x + last.y + last.z; } return [s, last]; }
        var r = mk(3000); out.push(r[0] + ":" + Object.keys(r[1]) + ":" + r[1].t);
        var caught = 0;
        for (var i = 0; i < 3000; i++) { try { new C(i % 700 === 3 ? -1 : i, 1, 2); } catch (e) { caught += e instanceof RangeError ? 1 : 100; } }
        out.push(caught);
        var twice = 0, made = 0;
        for (var i = 0; i < 3000; i++) { try { new D(i, i % 1000 === 9); made++; } catch (e) { twice += e instanceof ReferenceError ? 1 : 100; } }
        out.push(made + ":" + twice);
        Object.setPrototypeOf(B, X);
        r = mk(3000); out.push(r[0] + ":" + Object.keys(r[1]));
        Object.setPrototypeOf(B, A);
        var o = Reflect.construct(C, [5, 6, 7], X);
        out.push(Object.getPrototypeOf(o) === X.prototype ? "X:" + o.t : "bad");
        class P { constructor() { this._x = 0; } get x() { return this._x; } set x(v) { this._x = v; } m() { return 1; } }
        var p = new P(), s = 0;
        for (var i = 0; i < 6000; i++) {
          p.x = p.x + 1; s += p.m();
          if (i === 2000) P.prototype.m = function () { return 10; };
          if (i === 4000) Object.defineProperty(P.prototype, "x", { configurable: true, get() { return this._x + 5; }, set(v) { this._x = v; } });
        }
        out.push(p._x + ":" + s);
        out.join("|")
    "#;
    assert_eq!(
        run(src),
        "4507500:x,t,y,z:C|5|2997:3|NaN:w,y,z|X:X|15995:41991"
    );
}

/// Compiled `while (q.link) q = q.link` walks: every falsy and truthy
/// non-object end, a node of another layout, a getter and a proxy on the
/// way, the walk inside a counted loop with a double live across it; and the
/// truthiness of every kind of value read from a property.
#[test]
fn compiled_chase_walks_and_truthiness() {
    let src = r#"
        var out = [];
        class N { constructor(id, link) { this.link = link; this.id = id; } }
        function build(n, end) { var h = new N(n, end); for (var i = n - 1; i >= 0; i--) h = new N(i, h); return h; }
        function last(q) { while (q.link) q = q.link; return q; }
        var ends = [null, undefined, false, 0, "", true, "s"];
        var heads = ends.map(function (e, k) { return build(3 + k * 50, e); });
        var s = 0, t = "";
        for (var i = 0; i < 7000; i++) {
          var q = last(heads[i % 7]);
          s += typeof q === "object" ? q.id : 1000;
          if (i === 3000) heads[1].link.link.extra = 1;
          if (i === 4000) Object.defineProperty(heads[2].link, "link", { get() { s += 1; return null; } });
          if (i === 5000) heads[3].link = new Proxy(heads[3].link, {});
        }
        out.push(s);
        var acc = 0;
        function walk(h) { var x = 0.5; for (var j = 0; j < 4; j++) { var q = h; while (q.link) q = q.link; x += typeof q === "object" ? q.id : 7; } return x; }
        for (var i = 0; i < 3000; i++) acc += walk(heads[i % 7]);
        out.push(acc);
        var truth = [undefined, null, false, true, 0, NaN, 1, "", "a", 0n, 1n, {}, []];
        var boxes = truth.map(function (v) { return { v: v }; });
        var bits = 0;
        for (var i = 0; i < 3000; i++) { var b = boxes[i % 13]; if (b.v) bits += 1 << (i % 13); if (!b.v) bits += 3; }
        out.push(bits);
        out.join("|")
    "#;
    assert_eq!(run(src), "2471772|733364|1729259");
}

/// Walks whose heap layout the compiled code predicts (`jit::chase` hops and
/// receiver-cache fills of a walk register): a list in allocation order,
/// relinked in reverse and in a shuffled order, interleaved with other
/// allocations, very short lists, an array of objects in and out of order,
/// and a node changing layout part-way. Every prediction is checked, so
/// each layout gives the plain walk's answer.
#[test]
fn predicted_walks_of_every_layout() {
    let src = r#"
        var out = [];
        class N { constructor(v, n) { this.v = v; this.next = n; } }
        var seed = 7;
        function rnd(n) { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return seed % n; }
        function build(n) { var h = null; for (var i = 0; i < n; i++) h = new N(i, h); return h; }
        function nodes(h) { var a = []; for (var p = h; p; p = p.next) a.push(p); return a; }
        function relink(a) { for (var i = 0; i < a.length - 1; i++) a[i].next = a[i + 1]; a[a.length - 1].next = null; return a[0]; }
        function shuffle(a) { for (var i = a.length - 1; i > 0; i--) { var j = rnd(i + 1), t = a[i]; a[i] = a[j]; a[j] = t; } return a; }
        function tail(q) { while (q.next) q = q.next; return q; }
        function sum(q) { var s = 0; for (var p = q; p; p = p.next) s += p.v; return s; }
        function dot(a) { var s = 0; for (var i = 0; i < a.length; i++) { var o = a[i]; s += o.v * (i & 7); } return s; }
        var h = build(700), a = nodes(h);
        var lists = [h, relink(a.slice().reverse()), relink(shuffle(a.slice())), build(3), build(1)];
        var junk = [], mixed = null;
        for (var i = 0; i < 600; i++) { mixed = new N(i, mixed); if (i % 3) junk.push({ i: i }); }
        lists.push(mixed);
        var s = 0, t = 0, d = 0;
        for (var r = 0; r < 300; r++) {
          var l = lists[r % lists.length];
          s += tail(l).v; t += sum(l);
          d += dot(r & 1 ? a : shuffle(a.slice(0, 200)));
          if (r === 150) a[350].w = 1;
        }
        out.push(s, t, d, junk.length);
        out.join("|")
    "#;
    assert_eq!(run(src), "27450|23344800|190637778|400");
}

/// A method read and inlined method calls whose lookups the body proves
/// once per call-free stretch (`jit::gelim`) see the method replaced
/// between two calls of one activation: by an in-line store of the key on
/// a prototype held in a variable (a property store, a computed-key store
/// through the key memo) and by a store behind a call, on a fixed receiver
/// and across a polymorphic dispatch.
#[test]
fn proved_method_lookups_see_inline_stores_of_their_key() {
    let src = r#"
        var out = [];
        function Base() { this.n = 0; }
        Base.prototype.route = function (a, b) { this.n += a + b; return a + b; };
        function alt(a, b) { this.n += 1000; return a * b; }
        var orig = Base.prototype.route;
        function viaProto(iters) {
          function P() { Base.call(this); }
          P.prototype = Object.create(Base.prototype);
          var s = new P(), pp = P.prototype, acc = 0;
          for (var i = 0; i < iters; i++) {
            acc += s.route(i & 7, (i & 3) + 1);
            if (i > 100 && i % 7 === 0) pp.route = (i & 8) ? alt : orig;
          }
          return acc + ":" + s.n;
        }
        function viaKey(iters) {
          function P() { Base.call(this); }
          P.prototype = Object.create(Base.prototype);
          var s = new P(), pp = P.prototype, k = "route", acc = 0;
          for (var i = 0; i < iters; i++) {
            acc += s.route(i & 7, (i & 3) + 1);
            if (i > 100 && i % 7 === 0) pp[k] = (i & 8) ? alt : orig;
          }
          return acc + ":" + s.n;
        }
        function viaCall(iters) {
          function P() { Base.call(this); }
          P.prototype = Object.create(Base.prototype);
          var s = new P(), pp = P.prototype, acc = 0;
          for (var i = 0; i < iters; i++) {
            acc += s.route(i & 7, (i & 3) + 1);
            if (i > 100 && i % 7 === 0) Reflect.set(pp, "route", (i & 8) ? alt : orig);
          }
          return acc + ":" + s.n;
        }
        function A(id) { this.id = id; this.c = 0; }
        A.prototype.run = function (k) { this.c++; return this.id + k; };
        function B(id) { this.id = id; this.c = 0; }
        B.prototype.run = function (k) { this.c += 2; return this.id - k; };
        function C(id) { this.id = id; this.c = 0; }
        C.prototype.run = function (k) { this.c += 3; return k * 2; };
        function altRun(k) { return -k; }
        function poly(iters) {
          var ts = [], pa = A.prototype, origA = pa.run, acc = 0;
          for (var j = 0; j < 9; j++) ts.push(j % 3 === 0 ? new A(j) : j % 3 === 1 ? new B(j) : new C(j));
          for (var it = 0; it < iters; it++) {
            for (var i = 0; i < ts.length; i++) {
              acc += ts[i].run(i);
              if (it > 50 && it % 3 === 0 && i === 4) pa.run = (it & 4) ? altRun : origA;
            }
          }
          pa.run = origA;
          var c = 0;
          for (var j = 0; j < 9; j++) c += ts[j].c;
          return acc + ":" + c;
        }
        out.push(viaProto(3000), viaKey(3000), viaCall(3000), poly(1000));
        out.join("|")
    "#;
    assert_eq!(
        run(src),
        "23797:1458305|23797:1458305|23797:1458305|35184:16577"
    );
}
