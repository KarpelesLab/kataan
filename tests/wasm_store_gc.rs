//! Lifetime of the shared WebAssembly store: instances, memories, tables,
//! globals and functions nothing can reach any more are freed by the garbage
//! collector, while every live one — and everything it reaches through
//! imports, tables and exports — stays intact; and the cost of a call does
//! not grow with the number of unrelated JS-visible memories.

use kataan::Interp;
use kataan::parser::Parser;

fn bytes_js(bin: &[u8]) -> String {
    let parts: Vec<String> = bin.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", parts.join(","))
}

/// Runs `src` with each WAT module of `mods` pre-assembled into `M0`, `M1`,
/// …; returns the completion value's display string and the interpreter.
fn run(mods: &[&str], src: &str) -> (String, Interp) {
    let mut prelude = String::new();
    for (i, m) in mods.iter().enumerate() {
        let bin = kataan::wasm_spec::wat_to_binary(m).unwrap_or_else(|e| panic!("WAT {i}: {e}"));
        prelude.push_str(&format!("const M{i} = {};\n", bytes_js(&bin)));
    }
    let full = format!("{prelude}{src}");
    let program = Parser::parse_program(&full).expect("parse");
    let mut interp = Interp::new();
    let v = interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    let s = interp.display(v);
    // Under `KATAAN_GC_VERIFY`, no freed object may have been touched.
    assert_eq!(interp.realm().gc_verify_hits(), 0, "use after free");
    (s, interp)
}

/// A module with private state of every kind: a 1-page memory, a funcref
/// table filled by an element segment, a mutable global, a data segment.
const STATEFUL: &str = r#"(module
    (memory 1)
    (table 2 funcref)
    (global $g (mut i32) (i32.const 0))
    (data (i32.const 0) "\2a")
    (elem (i32.const 0) $get $put)
    (type $t (func (result i32)))
    (func $get (result i32) (i32.add (i32.load8_u (i32.const 0)) (global.get $g)))
    (func $put (result i32) (i32.store8 (i32.const 0) (i32.const 7)) (i32.const 0))
    (func (export "bump") (param i32) (global.set $g (local.get 0)))
    (func (export "get") (result i32) (call_indirect (type $t) (i32.const 0)))
    (func (export "put") (result i32) (call_indirect (type $t) (i32.const 1))))"#;

/// Allocation churn that makes the collector run several times.
const CHURN: &str = "function churn() {
       let keep = null;
       for (let i = 0; i < 300000; i++) { keep = { i, a: [i] }; }
       return keep.i;
     }";

#[test]
fn dropped_instances_are_freed_and_live_ones_stay_intact() {
    let src = format!(
        "{CHURN}
         const mod = new WebAssembly.Module(M0);
         const kept = [];
         for (let i = 0; i < 5000; i++) {{
           const e = new WebAssembly.Instance(mod, {{}}).exports;
           e.bump(i);
           if (e.get() !== 42 + i) throw new Error('bad instance ' + i);
           if (i % 1000 === 0) kept.push([i, e]);
         }}
         churn(); churn(); churn();
         // The survivors kept their memory, table, global and data.
         kept.map(([i, e]) => {{
           const before = e.get();
           e.put();
           return before === 42 + i && e.get() === 7 + i;
         }}).every(x => x) + ':' + kept.length"
    );
    let (out, interp) = run(&[STATEFUL], &src);
    assert_eq!(out, "true:5");
    let s = interp.wasm_store_stats();
    // 5,000 instances were made; only the kept ones (plus whatever the last
    // nursery still held) may remain.
    assert!(s.instances < 1000, "{s:?}");
    assert!(s.memories < 1000, "{s:?}");
    assert!(
        s.memory_bytes < 1000 * 65536,
        "store memory not reclaimed: {s:?}"
    );
    assert!(s.slots < 5000 * 8, "store slots not reused: {s:?}");
}

#[test]
fn store_stays_bounded_over_many_rounds() {
    // The store's high-water mark depends on the collector's schedule, not
    // on how many instances were ever made: ten times as many instances
    // leave the slot vectors no larger than a few nurseries' worth.
    let script = |n: usize| {
        format!(
            "{CHURN}
             const mod = new WebAssembly.Module(M0);
             for (let i = 0; i < {n}; i++) {{
               const e = new WebAssembly.Instance(mod, {{}}).exports;
               e.bump(i);
               if (i % 500 === 0) churn();
             }}
             churn(); churn();
             'done'"
        )
    };
    let (_, small) = run(&[STATEFUL], &script(2000));
    let (_, large) = run(&[STATEFUL], &script(20000));
    let (a, b) = (small.wasm_store_stats(), large.wasm_store_stats());
    assert!(b.slots <= a.slots * 3 + 64, "small {a:?}, large {b:?}");
    assert!(b.instances < 2000, "{b:?}");
}

#[test]
fn exported_memories_tables_globals_and_functions_are_collected() {
    let m = r#"(module
        (memory (export "mem") 1)
        (table (export "tab") 1 funcref)
        (global (export "glob") (mut i32) (i32.const 0))
        (func $f (export "f") (result i32) (i32.const 1))
        (elem (i32.const 0) $f))"#;
    let src = format!(
        "{CHURN}
         const mod = new WebAssembly.Module(M0);
         let keep;
         for (let i = 0; i < 3000; i++) {{
           const e = new WebAssembly.Instance(mod, {{}}).exports;
           new Uint8Array(e.mem.buffer)[0] = i & 255;
           e.glob.value = i;
           if (i === 1234) keep = e;
         }}
         churn(); churn(); churn();
         [new Uint8Array(keep.mem.buffer)[0], keep.glob.value, keep.tab.get(0)(), keep.f()].join(',')"
    );
    let (out, interp) = run(&[m], &src);
    assert_eq!(out, "210,1234,1,1");
    let s = interp.wasm_store_stats();
    assert!(
        s.instances < 1000 && s.memories < 1000 && s.globals < 1000 && s.tables < 1000,
        "{s:?}"
    );
}

#[test]
fn entities_reachable_only_through_wasm_survive() {
    // JS drops every handle except one exported function of `B`; `B`
    // imports `A`'s function, memory, table and global, so all of `A`'s
    // state must survive collections, and wasm-made funcref values stored in
    // a table must stay callable.
    let a = r#"(module
        (memory (export "mem") 1)
        (global (export "g") (mut i32) (i32.const 5))
        (table (export "t") 2 funcref)
        (func $seven (result i32) (i32.const 7))
        (elem (i32.const 1) $seven)
        (func (export "load") (result i32) (i32.load (i32.const 8))))"#;
    let b = r#"(module
        (import "a" "load" (func $load (result i32)))
        (import "a" "mem" (memory 1))
        (import "a" "g" (global $g (mut i32)))
        (import "a" "t" (table 2 funcref))
        (type $t (func (result i32)))
        (func (export "run") (result i32)
          (i32.store (i32.const 8) (i32.const 100))
          (global.set $g (i32.add (global.get $g) (i32.const 1)))
          (i32.add (i32.add (call $load) (global.get $g))
                   (call_indirect (type $t) (i32.const 1)))))"#;
    let src = format!(
        "{CHURN}
         const run = (function () {{
           const ea = new WebAssembly.Instance(new WebAssembly.Module(M0), {{}}).exports;
           const eb = new WebAssembly.Instance(new WebAssembly.Module(M1), {{ a: ea }}).exports;
           return eb.run;
         }})();
         churn(); churn();
         const r1 = run();
         churn();
         [r1, run()].join(',')"
    );
    let (out, _) = run(&[a, b], &src);
    assert_eq!(out, "113,114");
}

#[test]
fn host_functions_and_externrefs_die_with_their_instance() {
    // Each instance imports a fresh closure and parks an object in an
    // externref global; once the instances are dropped, both are reclaimed
    // (the closures capture large arrays, so the heap would show it).
    let m = r#"(module
        (import "env" "f" (func $f (result i32)))
        (global $x (export "x") (mut externref) (ref.null extern))
        (func (export "call") (result i32) (call $f)))"#;
    let script = |keep: bool| {
        format!(
            "{CHURN}
             const mod = new WebAssembly.Module(M0);
             const kept = [];
             for (let i = 0; i < 2000; i++) {{
               const big = new Array(50).fill(i);
               const e = new WebAssembly.Instance(mod, {{ env: {{ f: () => big[0] }} }}).exports;
               e.x.value = {{ i, more: [i, i] }};
               if (e.call() !== i) throw new Error('bad');
               if ({keep}) kept.push(e);
             }}
             churn(); churn(); churn();
             {keep} ? kept[1999].call() + kept[1999].x.value.i : 0"
        )
    };
    let (out_keep, keep) = run(&[m], &script(true));
    let (out_drop, dropped) = run(&[m], &script(false));
    assert_eq!(out_keep, "3998");
    assert_eq!(out_drop, "0");
    let (k, d) = (keep.realm().object_count(), dropped.realm().object_count());
    assert!(d + 4000 < k, "kept {k} objects, dropped {d}");
    assert!(dropped.wasm_store_stats().funcs < 1000);
}

#[test]
fn call_cost_does_not_scale_with_unrelated_memories() {
    // Only the memories a call touches move between JS and the store, so
    // thousands of live, unrelated `WebAssembly.Memory` objects do not slow
    // down a call into an instance that uses one of its own.
    let m = r#"(module
        (memory (export "mem") 1)
        (func (export "inc") (result i32)
          (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 1)))
          (i32.load (i32.const 0))))"#;
    let script = |n_mems: usize| {
        format!(
            "const mems = [];
             for (let i = 0; i < {n_mems}; i++) mems.push(new WebAssembly.Memory({{ initial: 0 }}));
             const e = new WebAssembly.Instance(new WebAssembly.Module(M0), {{}}).exports;
             let r = 0;
             for (let i = 0; i < 20000; i++) r = e.inc();
             // The memory is still JS-visible and current.
             r + ':' + new Uint32Array(e.mem.buffer)[0] + ':' + mems.length"
        )
    };
    let time = |n: usize| {
        let t = std::time::Instant::now();
        let (out, _) = run(&[m], &script(n));
        assert_eq!(out, format!("20000:20000:{n}"));
        t.elapsed()
    };
    let base = time(0);
    let many = time(5000);
    // Making the 5,000 memories is part of `many`; the 20,000 calls would
    // add 100,000,000 memory swaps if each call touched every memory.
    assert!(
        many < base * 4 + std::time::Duration::from_millis(500),
        "base {base:?}, with 5000 memories {many:?}"
    );
}

#[test]
fn store_reach_and_sweep_follow_the_spec_edges() {
    use kataan::wasm_rt::{Extern, Module, Store, Val};
    use std::rc::Rc;
    // `B` imports `A`'s table; `A`'s table holds a funcref to `A`'s private
    // function; a third instance `C` is unreachable.
    let a = kataan::wasm_spec::wat_to_binary(
        r#"(module (table (export "t") 1 funcref) (memory 1)
             (func $f (result i32) (i32.const 9)) (elem (i32.const 0) $f))"#,
    )
    .unwrap();
    let b = kataan::wasm_spec::wat_to_binary(
        r#"(module (import "a" "t" (table 1 funcref)) (type $t (func (result i32)))
             (func (export "run") (result i32) (call_indirect (type $t) (i32.const 0))))"#,
    )
    .unwrap();
    let ma = Rc::new(Module::decode(&a).unwrap());
    let mb = Rc::new(Module::decode(&b).unwrap());
    let mut store: Store<Rc<Module>> = Store::new(kataan::limits::WasmLimits::default());
    let mut no_host =
        |_: usize, _: &[Val]| -> Result<Vec<Val>, kataan::wasm_rt::WasmRtError> { Ok(Vec::new()) };
    let ia = store.instantiate(ma.clone(), &[], &mut no_host).unwrap();
    let Some(Extern::Table(t)) = store.export(ia, "t") else {
        panic!("no table")
    };
    let ib = store
        .instantiate(mb, &[Extern::Table(t)], &mut no_host)
        .unwrap();
    let _ic = store.instantiate(ma.clone(), &[], &mut no_host).unwrap();
    let Some(Extern::Func(run)) = store.export(ib, "run") else {
        panic!("no run")
    };
    let before = store.stats();
    assert_eq!(before.instances, 3);
    // Root only `run`.
    let mut r = store.reach();
    store.reach_from(&mut r, Extern::Func(run), &mut |_| {});
    let freed = store.sweep(&r, &mut |_| {});
    let after = store.stats();
    // `C` (instance, function, table, memory, element segment) is gone;
    // `A` survives through `B`'s import, with its private function.
    assert_eq!(after.instances, 2, "{after:?}");
    assert_eq!(after.memories, 1, "{after:?}");
    assert_eq!(freed, 5);
    assert_eq!(after.memory_bytes, 65536);
    assert_eq!(
        store.invoke(run, &[], &mut no_host).unwrap(),
        vec![Val::I32(9)]
    );
    // A new instance reuses the freed slots.
    let slots = after.slots;
    store.instantiate(ma, &[], &mut no_host).unwrap();
    assert_eq!(store.stats().slots, slots);
}

/// Linear memories and `ArrayBuffer` backing stores are external memory the
/// allocation count does not see; their bytes schedule collections too, so
/// a loop that allocates only a few objects per iteration — each holding a
/// 64 KiB page — keeps a bounded number of them alive (here 4,000 pages,
/// 250 MiB, of which the collector keeps well under 64 MiB).
#[test]
fn external_memory_pressure_schedules_collections() {
    const ONE_PAGE: &str = r#"(module
        (memory (export "m") 1)
        (func (export "f") (result i32) (i32.load (i32.const 0))))"#;
    const PRIVATE_PAGE: &str = r#"(module
        (memory 1)
        (func (export "f") (result i32) (i32.load (i32.const 0))))"#;
    let limit = 64usize << 20;
    for (what, src) in [
        (
            "exported memories",
            "const mod = new WebAssembly.Module(M0); let s = 0;
             for (let i = 0; i < 4000; i++) s += new WebAssembly.Instance(mod, {}).exports.f();
             s",
        ),
        (
            "private memories",
            "const mod = new WebAssembly.Module(M1); let s = 0;
             for (let i = 0; i < 4000; i++) s += new WebAssembly.Instance(mod, {}).exports.f();
             s",
        ),
        (
            "WebAssembly.Memory",
            "let s = 0;
             for (let i = 0; i < 4000; i++) s += new WebAssembly.Memory({ initial: 1 }).buffer.byteLength;
             s / 65536 - 4000",
        ),
        (
            "ArrayBuffer",
            "let s = 0;
             for (let i = 0; i < 4000; i++) s += new ArrayBuffer(65536).byteLength;
             s / 65536 - 4000",
        ),
    ] {
        let (out, interp) = run(&[ONE_PAGE, PRIVATE_PAGE], src);
        assert_eq!(out, "0", "{what}");
        // (`KATAAN_GC_VERIFY` keeps what a collection frees: nothing shrinks.)
        if interp.realm().gc_verify() {
            continue;
        }
        let (live, _, budget) = interp.realm().external_memory();
        assert!(live < limit, "{what}: {live} external bytes live");
        assert!(budget < limit, "{what}: budget {budget}");
        let mems = interp.wasm_store_stats().memories;
        assert!(mems < 1100, "{what}: {mems} memories alive");
    }
}

#[test]
fn gc_objects_are_collected_with_their_wrappers() {
    // A linked struct type and a table of anyref keeping one object.
    let m = r#"(module
        (type $pt (struct (field $x (mut i32)) (field $next (mut (ref null $pt)))))
        (type $arr (array (mut anyref)))
        (table $keep (export "keep") 16 anyref)
        (func (export "make") (param i32) (result (ref $pt))
          (struct.new $pt (local.get 0) (ref.null $pt)))
        (func (export "link") (param (ref $pt)) (param (ref null $pt))
          (struct.set $pt $next (local.get 0) (local.get 1)))
        (func (export "x") (param (ref $pt)) (result i32) (struct.get $pt $x (local.get 0)))
        (func (export "next") (param (ref $pt)) (result (ref null $pt))
          (struct.get $pt $next (local.get 0)))
        (func (export "box") (param anyref) (result (ref $arr))
          (array.new $arr (local.get 0) (i32.const 3)))
        (func (export "unbox") (param (ref $arr)) (result anyref)
          (array.get $arr (local.get 0) (i32.const 2))))"#;
    let src = format!(
        "{CHURN}
         const e = new WebAssembly.Instance(new WebAssembly.Module(M0), {{}}).exports;
         // A chain kept only through wasm references, from one JS root.
         let head = e.make(0);
         for (let i = 1; i < 50; i++) {{ const n = e.make(i); e.link(n, head); head = n; }}
         // One object kept only by a table, one only by an array.
         e.keep.set(0, e.make(1000));
         const boxed = e.box(e.make(2000));
         // Garbage: objects nobody keeps.
         for (let i = 0; i < 20000; i++) e.make(i);
         churn(); churn(); churn();
         let n = 0, sum = 0;
         for (let p = head; p !== null; p = e.next(p)) {{ n++; sum += e.x(p); }}
         // Identity survives while referenced.
         const same = e.keep.get(0) === e.keep.get(0);
         [n, sum, e.x(e.keep.get(0)), e.x(e.unbox(boxed)), same].join(':')"
    );
    let (out, interp) = run(&[m], &src);
    assert_eq!(out, "50:1225:1000:2000:true");
    let s = interp.wasm_store_stats();
    // 20,000+ objects were made; the chain, the kept ones and the array
    // (plus whatever the last collection had not yet seen die) remain.
    assert!(s.objects < 2000, "objects not collected: {s:?}");
}

#[test]
fn externrefs_held_only_by_gc_objects_survive_token_sweeps() {
    // An externref (and an anyref-converted host value) kept only in GC
    // struct/array fields must survive the externref token sweep that
    // thousands of transient tokens trigger.
    let m = r#"(module
        (type $s (struct (field (mut externref))))
        (type $a (array (mut externref)))
        (type $as (struct (field i32) (field anyref)))
        (func (export "box") (param externref) (result (ref $s))
          (struct.new $s (local.get 0)))
        (func (export "unbox") (param (ref $s)) (result externref)
          (struct.get $s 0 (local.get 0)))
        (func (export "abox") (param externref) (result (ref $a))
          (array.new $a (local.get 0) (i32.const 2)))
        (func (export "aunbox") (param (ref $a)) (result externref)
          (array.get $a (local.get 0) (i32.const 1)))
        (func (export "anybox") (param externref) (result (ref $as))
          (struct.new $as (i32.const 7) (any.convert_extern (local.get 0))))
        (func (export "anyunbox") (param (ref $as)) (result externref)
          (extern.convert_any (struct.get $as 1 (local.get 0))))
        (func (export "id") (param externref) (result externref) (local.get 0)))"#;
    let src = "const e = new WebAssembly.Instance(new WebAssembly.Module(M0), {}).exports;
         const s = e.box({ v: 1 });
         const a = e.abox({ v: 2 });
         const t = e.anybox({ v: 3 });
         for (let i = 0; i < 10000; i++) e.id({ i });
         [e.unbox(s).v, e.aunbox(a).v, e.anyunbox(t).v].join(':')";
    let (out, _) = run(&[m], src);
    assert_eq!(out, "1:2:3");
}
