//! Heap snapshots of *suspended* state (`ROADMAP.md` §2.3 hidden-state cells):
//! a generator mid-iteration, an async function parked on a pending `await`,
//! an async generator, an open Map iterator, typed arrays and a `DataView`
//! sharing one `ArrayBuffer` — each snapshotted in one runtime, dropped, and
//! restored into a **fresh** runtime that holds the same code, where it keeps
//! executing with exactly the results the original would have produced.

use kataan::nanbox::NanBox;
use kataan::nbexec::Interp;
use kataan::parser::Parser;
use kataan::snapshot::SnapError;

fn leak(src: &str) -> &'static kataan::ast::Program {
    Box::leak(Box::new(Parser::parse_program(src).expect("parse")))
}

fn run(i: &mut Interp, src: &str) -> NanBox {
    i.run(leak(src)).expect("run")
}

fn show(i: &mut Interp, src: &str) -> String {
    let v = run(i, src);
    i.display(v)
}

/// Runs `setup` in runtime A (its completion is the snapshot root), snapshots
/// it, then — still in A — runs `cont` against the live root (bound as
/// `snap`) to get the expected continuation. Runtime B runs `setup` too (the
/// same code, its own state), restores the snapshot, binds the restored root
/// as `snap` and runs `cont`: the two transcripts must agree.
fn resume_matches(setup: &str, cont: &[&str]) -> Vec<String> {
    let mut a = Interp::new();
    let root = run(&mut a, setup);
    let bytes = a.snapshot(&[root]).expect("snapshot");
    a.declare_global("snap", root);
    let expected: Vec<String> = cont.iter().map(|c| show(&mut a, c)).collect();
    drop(a);

    let mut b = Interp::new();
    run(&mut b, setup);
    let restored = b.restore_snapshot(&bytes).expect("restore");
    assert_eq!(restored.len(), 1);
    b.declare_global("snap", restored[0]);
    let got: Vec<String> = cont.iter().map(|c| show(&mut b, c)).collect();
    assert_eq!(got, expected, "restored runtime diverged from the original");
    got
}

#[test]
fn generator_mid_iteration_resumes_after_restore() {
    let got = resume_matches(
        "function* counter(start) {
             let total = 0;
             try {
                 for (let i = start; ; i++) {
                     const sent = yield i;
                     total += sent === undefined ? i : sent;
                 }
             } finally {
                 globalThis.cleanup = 'total=' + total;
             }
         }
         var g = counter(10);
         g.next(); g.next(); g.next(5);
         g",
        &[
            "snap.next().value",
            "snap.next(100).value",
            "JSON.stringify(snap.return(7))",
            "globalThis.cleanup",
            "JSON.stringify(snap.next())",
        ],
    );
    assert_eq!(got[0], "13");
    assert_eq!(got[3], "total=127");
}

#[test]
fn generator_delegation_and_closures_survive() {
    resume_matches(
        "function* inner() { yield 'a'; yield 'b'; return 'r'; }
         function* outer() {
             const k = 3;
             const add = x => x + k;
             const r = yield* inner();
             yield add(r.length);
             yield [...'xy'].map(add).join();
         }
         var g = outer(); g.next();
         g",
        &[
            "snap.next().value",
            "snap.next().value",
            "snap.next().value",
            "JSON.stringify(snap.next())",
        ],
    );
}

#[test]
fn async_function_parked_on_a_pending_await_resumes() {
    let got = resume_matches(
        "(() => {
             let resolveIt;
             const gate = new Promise(r => { resolveIt = r; });
             const log = [];
             async function work() {
                 log.push('start');
                 const v = await gate;
                 log.push('got ' + v);
                 const w = await Promise.resolve(v * 2);
                 log.push('w ' + w);
                 return w + 1;
             }
             const out = work();
             let result = 'pending';
             out.then(v => { result = v; });
             return { out, resolveIt, log, peek: () => result };
         })()",
        &[
            "snap.peek() + '|' + snap.log.join()",
            "snap.resolveIt(20); 'resolved'",
            "snap.peek() + '|' + snap.log.join()",
        ],
    );
    assert_eq!(got[2], "41|start,got 20,w 40");
}

#[test]
fn async_generator_with_a_pending_request_resumes() {
    let got = resume_matches(
        "(() => {
             let release;
             const gate = new Promise(r => { release = r; });
             async function* ticks() {
                 yield 1;
                 const x = await gate;
                 yield x;
                 yield x + 1;
             }
             const it = ticks();
             const seen = [];
             it.next().then(r => seen.push(r.value));
             it.next().then(r => seen.push(r.value));
             return { it, release, seen };
         })()",
        &[
            "snap.seen.join()",
            "snap.release(7); snap.it.next().then(r => snap.seen.push(r.value)); 'go'",
            "snap.seen.join()",
        ],
    );
    assert_eq!(got[2], "1,7,8");
}

#[test]
fn open_map_iterator_and_weak_collections_resume() {
    resume_matches(
        "var key = {};
         var m = new Map([[1, 'a'], [2, 'b'], [3, 'c']]);
         var it = m.entries();
         it.next();
         m.delete(2);
         var wm = new WeakMap([[key, 'held']]);
         ({ m, it, wm, key })",
        &[
            "JSON.stringify(snap.it.next().value)",
            "snap.m.set(4, 'd'); JSON.stringify([...snap.it])",
            "snap.wm.get(snap.key) + ' ' + (snap.wm instanceof WeakMap)",
        ],
    );
}

#[test]
fn shared_array_buffer_identity_across_views() {
    let got = resume_matches(
        "var buf = new ArrayBuffer(8);
         var bytes = new Uint8Array(buf);
         var words = new Uint16Array(buf, 2, 2);
         var dv = new DataView(buf);
         var tail = bytes.subarray(4);
         bytes[2] = 1;
         ({ buf, bytes, words, dv, tail })",
        &[
            "snap.dv.setUint8(3, 2); snap.words[0]",
            "snap.tail[0] = 9; snap.bytes[4]",
            "[snap.bytes.buffer === snap.buf, snap.dv.buffer === snap.words.buffer, \
              snap.tail.buffer === snap.buf].join()",
        ],
    );
    assert_eq!(got[2], "true,true,true");
}

#[test]
fn restored_objects_link_to_the_targets_intrinsics() {
    let got = resume_matches(
        "class Pt { constructor(x) { this.x = x; } norm() { return Math.abs(this.x); } }
         var tag = Symbol('tag');
         var o = { p: new Pt(-3), list: [1, , 3], when: new Date(0), [tag]: 'sym',
                   reg: Symbol.for('shared') };
         Object.freeze(o.list);
         ({ o, tag, Pt })",
        &[
            "Object.getPrototypeOf(Object.getPrototypeOf(snap.o)) === null",
            "Object.getPrototypeOf(snap.o) === Object.prototype",
            "snap.o.p.norm() + ' ' + (snap.o.p instanceof snap.Pt)",
            "(1 in snap.o.list) + ' ' + Object.isFrozen(snap.o.list)",
            "snap.o[snap.tag] + ' ' + (snap.o.reg === Symbol.for('shared'))",
            "snap.o.when.getTime() + ' ' + (snap.o.when instanceof Date)",
            "typeof snap.o.p.norm.call",
        ],
    );
    assert_eq!(got[1], "true");
    assert_eq!(got[3], "false true");
}

#[test]
fn unsupported_cells_are_refused_not_mangled() {
    let mut a = Interp::new();
    let f = run(
        &mut a,
        "function mk() { var x = 1; eval('x = 2'); return function () { return x; }; } mk()",
    );
    match a.snapshot(&[f]) {
        Err(SnapError::Unsupported(what)) => assert!(what.contains("eval"), "{what}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let h = a.register_fn("hostFn", 0, |_, _, _| Ok(NanBox::undefined()));
    assert!(matches!(a.snapshot(&[h]), Err(SnapError::Unsupported(_))));
}

#[test]
fn a_snapshot_needs_the_same_code() {
    let mut a = Interp::new();
    let g = run(
        &mut a,
        "function* g() { yield 1; yield 2; } var it = g(); it.next(); it",
    );
    let bytes = a.snapshot(&[g]).expect("snapshot");
    // A runtime that never compiled that code cannot host the frame.
    let mut b = Interp::new();
    assert!(b.restore_snapshot(&bytes).is_err());
}
