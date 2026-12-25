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
fn immutable_buffer_views_stay_immutable_after_restore() {
    let got = resume_matches(
        "var buf = new ArrayBuffer(4);
         new Uint8Array(buf)[0] = 5;
         var imm = buf.transferToImmutable();
         var view = new Uint8Array(imm);
         ({ imm, view })",
        &[
            "try { snap.view[0] = 9; } catch (e) {} snap.view[0]",
            "try { Reflect.set(snap.view, 1, 7); } catch (e) {} snap.view[1]",
        ],
    );
    assert_eq!(got[0], "5");
    assert_eq!(got[1], "0");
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

#[test]
fn global_bindings_restore_with_the_heap() {
    // Runtime A runs the program, then moves its globals on: a `var`, a
    // `let`, a `const` object mutated in place, a function, a global made
    // after the definitions, and a property put on the global object.
    let defs = "var counter = 0; let hits = 0; const cfg = { k: 1 };
                function inc() { hits++; return ++counter; }";
    let mut a = Interp::new();
    run(&mut a, defs);
    let inc = run(
        &mut a,
        "inc(); counter = 40; hits = 7; cfg.k = 9; var late = 'made later';
         globalThis.prop = [1, 2]; inc",
    );
    let bytes = a.snapshot(&[inc]).expect("snapshot");
    drop(a);

    // Runtime B holds the same code but its own (fresh) global state.
    let mut b = Interp::new();
    run(&mut b, defs);
    let restored = b.restore_snapshot(&bytes).expect("restore");
    b.declare_global("snap", restored[0]);
    // The restored closure reads the snapshot's globals, not B's.
    assert_eq!(show(&mut b, "snap()"), "41");
    assert_eq!(show(&mut b, "counter + ' ' + hits"), "41 8");
    // B's own `inc` (same code) sees them too: the globals were replaced.
    assert_eq!(show(&mut b, "inc()"), "42");
    assert_eq!(show(&mut b, "cfg.k + ' ' + late"), "9 made later");
    assert_eq!(
        show(&mut b, "prop.join() + ' ' + globalThis.prop.length"),
        "1,2 2"
    );
    // Kinds survive: `cfg` is still `const`, `late` a global-object property.
    assert_eq!(
        show(&mut b, "try { cfg = 1; 'assigned' } catch (e) { e.name }"),
        "TypeError"
    );
    assert_eq!(
        show(
            &mut b,
            "Object.getOwnPropertyNames(globalThis).includes('late')"
        ),
        "true"
    );
    // Untouched built-ins are not captured (the target keeps its own).
    assert_eq!(
        show(&mut b, "typeof Math.max + ' ' + (NaN !== NaN)"),
        "function true"
    );
}

#[test]
fn globals_restore_into_a_runtime_with_other_values() {
    let src = "let total = 5; const names = ['a', 'b'];
               var add = function (n) { return total += n; }; add";
    let mut a = Interp::new();
    let v = run(&mut a, src);
    run(&mut a, "add(100); names.push('c')");
    let bytes = a.snapshot(&[v]).expect("snapshot");
    let mut b = Interp::new();
    // The function ids must exist: compile the same code (its own state is
    // then replaced by the snapshot's).
    run(&mut b, src);
    b.restore_snapshot(&bytes).expect("restore");
    assert_eq!(show(&mut b, "add(10) + ' ' + names.join('')"), "115 abc");
}

#[test]
fn private_brands_restore_consistently() {
    let defs = "class Box { #v; constructor(v) { this.#v = v; }
                  get() { return this.#v; } static has(o) { return #v in o; } }";
    let mut a = Interp::new();
    run(&mut a, defs);
    let pair = run(&mut a, "[Box, new Box(17)]");
    let bytes = a.snapshot(&[pair]).expect("snapshot");
    let mut b = Interp::new();
    run(&mut b, defs);
    // An unrelated class minted in B before the restore.
    run(
        &mut b,
        "class Other { #v = 1; static has(o) { return #v in o; } }",
    );
    let restored = b.restore_snapshot(&bytes).expect("restore");
    b.declare_global("snap", restored[0]);
    // The restored class and instance agree on their (remapped) brand ...
    assert_eq!(show(&mut b, "snap[1].get()"), "17");
    assert_eq!(show(&mut b, "snap[0].has(snap[1])"), "true");
    // ... which is no other class's: not `Other`, not a class made after the
    // restore. (`Box` itself is the restored class now — the global was
    // captured — so B's `new Box` is the snapshot's brand.)
    assert_eq!(show(&mut b, "Other.has(snap[1])"), "false");
    assert_eq!(
        show(
            &mut b,
            "class Late { #v = 0; static has(o) { return #v in o; } }; Late.has(snap[1])"
        ),
        "false"
    );
    assert_eq!(show(&mut b, "Box === snap[0]"), "true");
}

// --- host timers (opt-in: `kataan::host::timers::snapshot_with_timers`) ---

use kataan::host::timers;

/// A runtime with the host timer layer on a virtual clock (idle waits for a
/// timer jump the clock, so the tests do not sleep).
fn timer_runtime() -> Interp {
    let mut i = Interp::new();
    timers::install(&mut i);
    timers::set_virtual_time(true);
    timers::update_loop_time();
    i
}

/// What the event loop prints from here on.
fn loop_output(i: &mut Interp) -> Vec<String> {
    let before = i.output().len();
    timers::run_event_loop(i).expect("event loop");
    i.output()[before..]
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// The code both runtimes hold (a snapshot needs the same code in its
/// target); only the source runtime calls `schedule()`. Delays are seconds
/// apart (free on the virtual clock), so the real time a debug build spends
/// running the scripts cannot reorder them.
const TIMER_DEFS: &str = "var state = { n: 0 }, iv, cancel, lazy;
     function log(tag, a, b) { state.n++; console.log(tag + ':' + a + ':' + b + ':' + state.n); }
     function schedule() {
         setTimeout(log, 3500, 'late', 1, [2, 3]);
         iv = setInterval(function (x) {
             log('iv', x, state.n);
             if (state.n >= 6) clearInterval(iv);
         }, 1000, 'X');
         setTimeout(log, 1000, 'tieA', 'a', 0);
         setTimeout(log, 1000, 'tieB', { b: 1 }.b, 0);
         cancel = setTimeout(log, 2500, 'cancelled', 0, 0);
         lazy = setTimeout(log, 500000, 'unref', 0, 0);
         return state;
     }";

const TIMER_SCHEDULE: &str = "schedule()";

#[test]
fn pending_timers_restore_and_fire_in_order() {
    // Runtime A: schedule, snapshot with the timers, then run its own loop
    // (after clearing one timer) for the expected transcript.
    let mut a = timer_runtime();
    run(&mut a, TIMER_DEFS);
    let root = run(&mut a, TIMER_SCHEDULE);
    let lazy = show(&mut a, "lazy").parse::<u64>().expect("numeric id");
    assert!(timers::set_timer_ref(lazy, false));
    let bytes = timers::snapshot_with_timers(&mut a, &[root]).expect("snapshot");
    run(&mut a, "clearTimeout(cancel)");
    let expected = loop_output(&mut a);
    drop(a);
    assert_eq!(
        expected,
        [
            "iv:X:0:1",
            "tieA:a:0:2",
            "tieB:1:0:3",
            "iv:X:3:4",
            "iv:X:4:5",
            "late:1:2,3:6",
            "iv:X:6:7",
        ]
    );

    // Runtime B: the same code, none of A's timers; the restore re-arms them
    // (ids kept, so `clearTimeout(cancel)` still cancels its timer).
    let mut b = timer_runtime();
    run(&mut b, TIMER_DEFS);
    let restored = timers::restore_with_timers(&mut b, &bytes).expect("restore");
    assert_eq!(restored.len(), 1);
    assert!(
        !timers::timer_has_ref(lazy),
        "the unref'd timer stays unref'd"
    );
    assert!(timers::is_alive());
    run(&mut b, "clearTimeout(cancel)");
    assert_eq!(loop_output(&mut b), expected);
    // Restored state is the snapshot's (the root and the `state` global).
    b.declare_global("snap", restored[0]);
    assert_eq!(show(&mut b, "snap === state && state.n"), "7");
    // New ids continue above the restored ones.
    let fresh = show(&mut b, "setTimeout(function () {}, 1)");
    assert!(fresh.parse::<u64>().unwrap() > lazy);
}

#[test]
fn timers_are_left_out_without_the_opt_in() {
    let mut a = timer_runtime();
    run(&mut a, TIMER_DEFS);
    let root = run(&mut a, TIMER_SCHEDULE);
    let plain = a.snapshot(&[root]).expect("snapshot");
    // No timers section: the envelope's flags are 0, as earlier builds wrote.
    assert_eq!(&plain[8..12], &[0, 0, 0, 0]);
    let with = timers::snapshot_with_timers(&mut a, &[root]).expect("snapshot");
    assert_ne!(&with[8..12], &[0, 0, 0, 0]);
    drop(a);

    let mut b = timer_runtime();
    run(&mut b, TIMER_DEFS);
    b.restore_snapshot(&plain).expect("restore");
    assert!(!timers::is_alive());
    assert!(loop_output(&mut b).is_empty());
    // A plain restore of a timer-bearing snapshot ignores its timers too.
    let mut c = timer_runtime();
    run(&mut c, TIMER_DEFS);
    c.restore_snapshot(&with).expect("restore");
    assert!(!timers::is_alive());
    // ... and the opt-in restore of a timer-less snapshot arms nothing.
    let mut d = timer_runtime();
    run(&mut d, TIMER_DEFS);
    timers::restore_with_timers(&mut d, &plain).expect("restore");
    assert!(!timers::is_alive());
}

#[test]
fn timer_snapshots_refuse_what_they_cannot_carry() {
    // Queued immediates / nextTicks: snapshot between loop turns.
    let mut a = timer_runtime();
    run(&mut a, TIMER_DEFS);
    let root = run(&mut a, "setImmediate(log, 'i', 0, 0); state");
    assert_eq!(
        timers::snapshot_with_timers(&mut a, &[root]),
        Err(SnapError::PendingJobs)
    );
    drop(a);
    // A captured id already pending in the target: refused before restoring.
    let mut a = timer_runtime();
    run(&mut a, TIMER_DEFS);
    let root = run(&mut a, "setTimeout(log, 10, 't', 0, 0); state");
    let bytes = timers::snapshot_with_timers(&mut a, &[root]).expect("snapshot");
    drop(a);
    let mut b = timer_runtime();
    run(&mut b, TIMER_DEFS);
    run(&mut b, "setTimeout(function () {}, 10)");
    assert_eq!(
        timers::restore_with_timers(&mut b, &bytes),
        Err(SnapError::BadValue("timer id in use"))
    );
    assert_eq!(show(&mut b, "state.n"), "0", "nothing was restored");
}
