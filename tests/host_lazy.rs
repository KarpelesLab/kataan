//! The CLI's deferred host install (`kataan::host::lazy`): the deferred
//! groups install on first use, from any context, and define exactly the
//! globals the triggers stand in for.

use kataan::host::lazy::{self, DEFERRED_GLOBALS, Group};
use kataan::nbexec::Interp;
use kataan::parser::Parser;

fn eval(interp: &mut Interp, src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let program: &'static kataan::ast::Program = Box::leak(Box::new(program));
    let v = interp.run(program).expect("run");
    interp.display(v)
}

fn own_keys(interp: &mut Interp) -> Vec<String> {
    interp.with_ctx(|cx| {
        let g = cx.global();
        cx.own_keys(g)
    })
}

fn added(before: &[String], after: &[String]) -> Vec<String> {
    let mut v: Vec<String> = after
        .iter()
        .filter(|k| !before.contains(k))
        .cloned()
        .collect();
    v.sort();
    v
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = names.iter().map(|s| (*s).to_string()).collect();
    v.sort();
    v
}

/// The trigger lists name exactly the globals each installer defines.
#[test]
fn deferred_lists_match_the_installers() {
    let mut i = Interp::new();
    kataan::host::web::install(&mut i);
    kataan::host::node::install(&mut i);
    kataan::host::timers::install(&mut i);
    let k0 = own_keys(&mut i);
    kataan::host::subtle::install(&mut i);
    let k1 = own_keys(&mut i);
    assert_eq!(
        added(&k0, &k1),
        sorted(DEFERRED_GLOBALS[Group::Crypto as usize])
    );
    kataan::host::fetch::install(&mut i);
    let k2 = own_keys(&mut i);
    assert_eq!(
        added(&k1, &k2),
        sorted(DEFERRED_GLOBALS[Group::Fetch as usize])
    );
    kataan::host::messaging::install(&mut i);
    let k3 = own_keys(&mut i);
    assert_eq!(
        added(&k2, &k3),
        sorted(DEFERRED_GLOBALS[Group::Messaging as usize])
    );
}

#[test]
fn groups_install_on_first_use() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    for g in [
        Group::Crypto,
        Group::Fetch,
        Group::Process,
        Group::Dom,
        Group::Abort,
        Group::Messaging,
    ] {
        assert!(!d.is_loaded(g), "{g:?} installed eagerly");
    }
    // Eager surface and `process`'s own properties do not install anything.
    assert_eq!(
        eval(
            &mut i,
            "[typeof Buffer, typeof TextEncoder, typeof setTimeout, typeof process.argv,\
              typeof process.env, 'fetch' in globalThis].join()"
        ),
        "function,function,function,object,object,true"
    );
    assert!(!d.is_loaded(Group::Fetch) && !d.is_loaded(Group::Process));
    // First use from inside a function called in a loop (the binding changes
    // under the running code).
    assert_eq!(
        eval(
            &mut i,
            "function h() { return typeof Headers; } var r = [];\
             for (var k = 0; k < 3; k++) r.push(h()); r.join()"
        ),
        "function,function,function"
    );
    // (`fetch`'s installer needs `DOMException`.)
    assert!(d.is_loaded(Group::Fetch) && d.is_loaded(Group::Dom) && !d.is_loaded(Group::Crypto));
    assert_eq!(
        eval(&mut i, "new Response('hi').status + ',' + typeof fetch"),
        "200,function"
    );
    // Assignment to a deferred global installs the group, then assigns.
    assert_eq!(
        eval(
            &mut i,
            "CryptoKey = 5; [CryptoKey, typeof crypto.subtle].join()"
        ),
        "5,object"
    );
    assert!(d.is_loaded(Group::Crypto));
    // `process`'s Node half: the first miss on `process` installs it.
    assert!(!d.is_loaded(Group::Process));
    assert_eq!(
        eval(
            &mut i,
            "[typeof process.on, typeof process.stdout.write, process.exitCode,\
              process.listenerCount('exit')].join()"
        ),
        "function,function,,0"
    );
    assert!(d.is_loaded(Group::Process));
}

/// Timers hand out Node's `Timeout` / `Immediate` objects from the first
/// call, without installing `process`'s Node half (and the same objects
/// after it).
#[test]
fn timer_objects_without_the_process_group() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    eval(
        &mut i,
        "function shape(t) { return [typeof t, t.constructor.name, Object.keys(t).join(),\
           Object.getOwnPropertyNames(Object.getPrototypeOf(t)).join()].join(' | '); }",
    );
    let before = eval(
        &mut i,
        "var t = setTimeout(function () {}, 1000).unref(); var im = setImmediate(function () {});\
         [shape(t), shape(im), typeof +t, t.hasRef(), clearTimeout(+t), t._destroyed].join('\\n')",
    );
    assert_eq!(
        before,
        "object | Timeout | _idleTimeout,_idlePrev,_idleNext,_idleStart,_onTimeout,_timerArgs,\
         _repeat,_destroyed | constructor,refresh,unref,ref,hasRef,close\n\
         object | Immediate | _idleNext,_idlePrev,_onImmediate,_argv,_destroyed | \
         constructor,ref,unref,hasRef\n\
         number\nfalse\n\ntrue"
    );
    assert!(!d.is_loaded(Group::Process));
    eval(&mut i, "clearImmediate(im); process.on");
    assert!(d.is_loaded(Group::Process));
    let after = eval(
        &mut i,
        "var t2 = setTimeout(function () {}, 1000), im2 = setImmediate(function () {});\
         clearTimeout(t2); clearImmediate(im2);\
         [shape(t2) === shape(t), shape(im2) === shape(im),\
          Object.getPrototypeOf(t2) === Object.getPrototypeOf(t)].join()",
    );
    assert_eq!(after, "true,true,true");
}

#[test]
fn process_assignment_and_in_install_the_node_half() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(eval(&mut i, "process.exitCode = 4; process.exitCode"), "4");
    assert!(d.is_loaded(Group::Process));
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(eval(&mut i, "'emit' in process"), "true");
    assert!(d.is_loaded(Group::Process));
    // Not deferred when the caller asks for the core modules at once.
    let mut i = Interp::new();
    let d = lazy::install(&mut i, false);
    assert!(d.is_loaded(Group::Process));
}

/// Declarations and strict assignments of deferred names behave as for any
/// global: a `var` makes an own binding without installing anything.
#[test]
fn declarations_and_strict_assignment() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(eval(&mut i, "var Headers = 3; Headers"), "3");
    assert!(!d.is_loaded(Group::Fetch));
    assert_eq!(
        eval(
            &mut i,
            "'use strict'; crypto = 7; [crypto, typeof CryptoKey].join()"
        ),
        "7,function"
    );
    assert!(d.is_loaded(Group::Crypto));
    assert_eq!(eval(&mut i, "typeof fetch + ',' + Headers"), "function,3");
}

/// `DOMException` installs on first use, also from an aborted signal.
#[test]
fn dom_exception_on_first_use() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(
        eval(
            &mut i,
            "var c = new AbortController(); c.abort(); [c.signal.reason instanceof DOMException,\
             c.signal.reason.name, DOMException.ABORT_ERR, DOMException.URL_MISMATCH_ERR].join()"
        ),
        "true,AbortError,20,21"
    );
    assert!(d.is_loaded(Group::Dom) && d.is_loaded(Group::Abort) && !d.is_loaded(Group::Fetch));
}

/// A global the script redefined before its group installed stays its own.
#[test]
fn redefined_globals_survive_the_install() {
    let mut i = Interp::new();
    let _d = lazy::install(&mut i, true);
    assert_eq!(
        eval(
            &mut i,
            "Object.defineProperty(globalThis, 'Blob', { value: function MyBlob() {}, writable: true, configurable: true });\
             [typeof fetch, Blob.name].join()"
        ),
        "function,MyBlob"
    );
}

/// Installing the CommonJS loader and the core modules leaves the deferred
/// groups deferred (they are what a CommonJS entry's startup saves).
#[test]
fn commonjs_loader_does_not_force_the_groups() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, false);
    let _host = kataan::host::cjs::install(&mut i);
    assert!(!d.is_loaded(Group::Crypto) && !d.is_loaded(Group::Fetch));
    assert_eq!(eval(&mut i, "typeof Blob"), "function");
    assert!(d.is_loaded(Group::Fetch));
}

/// A group first used from a promise reaction and from a generator.
#[test]
fn first_use_from_jobs_and_generators() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(
        eval(
            &mut i,
            "var seen = ''; function* g() { yield typeof Blob; yield typeof crypto; }\
             var it = g(); seen += it.next().value;\
             Promise.resolve().then(function () { seen += ',' + typeof SubtleCrypto; });\
             seen"
        ),
        "function"
    );
    assert_eq!(
        eval(&mut i, "seen + ',' + it.next().value"),
        "function,function,object"
    );
    assert!(d.is_loaded(Group::Fetch) && d.is_loaded(Group::Crypto));
}

/// A group's install runs no pending promise job: the job queued before the
/// first use runs after the code that made it, as with the group installed
/// eagerly.
#[test]
fn first_use_leaves_pending_jobs_queued() {
    let mut i = Interp::new();
    let d = lazy::install(&mut i, true);
    assert_eq!(
        eval(
            &mut i,
            "var log = [];\
             Promise.resolve().then(function () { log.push('job'); });\
             log.push(typeof DOMException, typeof Blob);\
             log.join()"
        ),
        "function,function"
    );
    assert!(d.is_loaded(Group::Fetch));
    assert_eq!(eval(&mut i, "log.join()"), "function,function,job");
}
