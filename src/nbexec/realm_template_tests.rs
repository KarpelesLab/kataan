//! Realms copied from a template (`realm_template`): the template stays
//! pristine and unreachable, copies are independent of each other and of
//! it, and a program that makes no realm builds none.

use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::string::String;

fn run_in(interp: &mut Interp, src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let value = interp.run(&program).expect("exec");
    interp.realm().to_display_string(value)
}

/// Whether copying is on in this process (`KATAAN_REALM_TEMPLATE`).
fn copying() -> bool {
    #[cfg(not(feature = "std"))]
    return true;
    #[cfg(feature = "std")]
    !matches!(std::env::var("KATAAN_REALM_TEMPLATE").as_deref(), Ok("0"))
}

#[test]
fn no_realm_no_template() {
    let mut interp = Interp::new();
    assert_eq!(
        run_in(&mut interp, "[1, 2].map((x) => x * 2).join()"),
        "2,4"
    );
    assert!(!interp.has_realm_template());
}

#[test]
fn copies_are_distinct_and_independent() {
    let mut interp = Interp::new();
    let out = run_in(
        &mut interp,
        "var a = new ShadowRealm(), b = new ShadowRealm();
         a.evaluate('Array.prototype.extra = 7; Object.prototype.o = 1; Math.max = () => -1');
         var c = new ShadowRealm();
         [a.evaluate('[].extra + ({}).o + Math.max(1, 2)'),
          b.evaluate('typeof [].extra + typeof ({}).o + Math.max(1, 2)'),
          c.evaluate('typeof [].extra + typeof ({}).o + Math.max(1, 2)'),
          typeof [].extra, Math.max(1, 2),
          a.evaluate('() => Array') === b.evaluate('() => Array'),
          a.evaluate('Array.isArray([]) && [] instanceof Array && Object.getPrototypeOf([]) === Array.prototype'),
          c.evaluate('class A extends Array {}; new A(3).length + new Map([[1, 2]]).get(1) + /x(y)/.exec(\"xy\")[1]'),
         ].join('|')",
    );
    assert_eq!(
        out,
        "7|undefinedundefined2|undefinedundefined2|undefined|2|false|true|5y"
    );
    assert_eq!(interp.has_realm_template(), copying());
    let leaks = interp.realm_template_leaks();
    assert!(leaks.is_empty(), "template reached from outside: {leaks:?}");
}

#[test]
fn template_survives_collections_and_stays_unreachable() {
    let mut interp = Interp::new();
    let out = run_in(
        &mut interp,
        "var first = new ShadowRealm();
         first.evaluate('Array.prototype.push = null');
         var keep = [];
         for (var i = 0; i < 200000; i++) { keep.push({ i: i }); if (keep.length > 500) keep = []; }
         var realms = [];
         for (var i = 0; i < 40; i++) {
           realms.push(new ShadowRealm());
           for (var j = 0; j < 3000; j++) keep.push([j]);
           keep = [];
         }
         var ok = 0;
         for (var r of realms) {
           if (r.evaluate('var a = []; a.push(1, 2); a.map(String).join() === \"1,2\" && typeof Intl.Collator === \"function\"')) ok++;
         }
         ok + ' ' + first.evaluate('Array.prototype.push === null')",
    );
    assert_eq!(out, "40 true");
    let leaks = interp.realm_template_leaks();
    assert!(leaks.is_empty(), "template reached from outside: {leaks:?}");
}

#[test]
fn cross_realm_identity_and_errors() {
    let mut interp = Interp::new();
    let out = run_in(
        &mut interp,
        "var r = new ShadowRealm();
         var f = r.evaluate('(x) => { try { null.x } catch (e) { return e instanceof TypeError && e.constructor === TypeError && x * 2 } }');
         var g = r.evaluate('() => Symbol.iterator === Symbol.for(\"nope\") ? 0 : typeof Symbol.iterator');
         var h = r.evaluate('() => Object.getOwnPropertyNames(globalThis).length > 50');
         [f(21), g(), h()].join()",
    );
    assert_eq!(out, "42,symbol,true");
    let leaks = interp.realm_template_leaks();
    assert!(leaks.is_empty(), "template reached from outside: {leaks:?}");
}

#[test]
fn the_leak_check_sees_a_leak() {
    if !copying() {
        return;
    }
    let mut interp = Interp::new();
    assert_eq!(run_in(&mut interp, "typeof new ShadowRealm()"), "object");
    assert!(interp.realm_template_leaks().is_empty());
    interp.leak_realm_template_for_test();
    assert!(!interp.realm_template_leaks().is_empty());
}

/// Each realm makes its `Temporal` objects with its own prototypes (they
/// were the last realm built's, everywhere, once a realm was made).
#[test]
fn temporal_prototypes_are_per_realm() {
    let mut interp = Interp::new();
    let out = run_in(
        &mut interp,
        "if (typeof Temporal === 'undefined') 'true,true'; else {
           var r = new ShadowRealm();
           var main = Object.getPrototypeOf(Temporal.PlainDate.from('2026-01-02')) === Temporal.PlainDate.prototype;
           var inner = r.evaluate('Object.getPrototypeOf(Temporal.PlainDate.from(\"2026-01-02\")) === Temporal.PlainDate.prototype');
           [main, inner].join();
         }",
    );
    assert_eq!(out, "true,true");
}
