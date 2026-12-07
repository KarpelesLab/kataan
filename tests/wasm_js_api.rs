//! The `WebAssembly` JS API boundary, end to end: live exported/imported
//! `Global`s and `Table`s, `externref` identity and GC rooting, direct
//! wasm-to-wasm linking, re-entrant calls from imports, and the streaming
//! entry points.
//!
//! Modules are written in WAT, assembled by the engine's own encoder
//! (`kataan::wasm_spec::wat_to_binary`), and handed to the script as byte
//! arrays named in `mods` (`M0`, `M1`, …).

use kataan::Interp;
use kataan::parser::Parser;

fn bytes_js(bin: &[u8]) -> String {
    let parts: Vec<String> = bin.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", parts.join(","))
}

/// Runs `src` with each WAT module of `mods` pre-assembled into `M0`, `M1`, …
/// and returns the completion value's display string. Pending promise jobs
/// are drained, and the global `out` (if the script sets it) is returned
/// instead when present.
fn run(mods: &[&str], src: &str) -> String {
    let mut prelude = String::from("var out;\n");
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
    interp.display(v)
}

fn inst(i: usize, imports: &str) -> String {
    format!("new WebAssembly.Instance(new WebAssembly.Module(M{i}), {imports})")
}

// ---------------------------------------------------------------------------
// Globals
// ---------------------------------------------------------------------------

#[test]
fn exported_global_is_live_both_ways() {
    let m = r#"(module
        (global $g (export "g") (mut i32) (i32.const 1))
        (global $c (export "c") i64 (i64.const 7))
        (func (export "bump") (global.set $g (i32.add (global.get $g) (i32.const 10))))
        (func (export "read") (result i32) (global.get $g)))"#;
    let src = format!(
        "const e = {}.exports;
         const before = e.g.value;
         e.bump();
         const after = e.g.value;     // wasm's write is visible
         e.g.value = 100;             // JS's write is visible to wasm
         const seen = e.read();
         let threw = false;
         try {{ e.c.value = 1n; }} catch (x) {{ threw = x instanceof TypeError; }}
         [before, after, seen, e.g === e.g, typeof e.c.value, e.c.value, threw].join(',')",
        inst(0, "{}")
    );
    assert_eq!(run(&[m], &src), "1,11,100,true,bigint,7,true");
}

#[test]
fn imported_global_object_is_shared_with_js_and_instances() {
    let m = r#"(module
        (import "env" "g" (global $g (mut i32)))
        (export "g" (global $g))
        (func (export "inc") (global.set $g (i32.add (global.get $g) (i32.const 1))))
        (func (export "get") (result i32) (global.get $g)))"#;
    let src = format!(
        "const g = new WebAssembly.Global({{ value: 'i32', mutable: true }}, 5);
         const a = {a}.exports;
         const b = {b}.exports;
         a.inc(); b.inc(); g.value += 10;
         [g.value, a.get(), b.get(), a.g === g, b.g === g].join(',')",
        a = inst(0, "{ env: { g } }"),
        b = inst(0, "{ env: { g } }")
    );
    assert_eq!(run(&[m], &src), "17,17,17,true,true");
}

#[test]
fn global_import_type_rules() {
    let m = r#"(module (import "env" "g" (global (mut i32))))"#;
    let imm = r#"(module (import "env" "g" (global i64)) (func (export "f") (result i64) (global.get 0)))"#;
    let src = format!(
        "const r = [];
         try {{ {a}; r.push('no'); }} catch (x) {{ r.push(x instanceof WebAssembly.LinkError); }}
         try {{ {b}; r.push('no'); }} catch (x) {{ r.push(x instanceof WebAssembly.LinkError); }}
         r.push({c}.exports.f());
         const wrongType = new WebAssembly.Global({{ value: 'i64', mutable: true }}, 0n);
         try {{ {d}; r.push('no'); }} catch (x) {{ r.push(x instanceof WebAssembly.LinkError); }}
         r.join(',')",
        a = inst(0, "{ env: { g: 1 } }"),
        b = inst(1, "{ env: { g: 1 } }"),
        c = inst(1, "{ env: { g: 9n } }"),
        d = inst(0, "{ env: { g: wrongType } }"),
    );
    assert_eq!(run(&[m, imm], &src), "true,true,9,true");
}

#[test]
fn global_constructor_types_and_defaults() {
    let src = "const r = [];
         r.push(new WebAssembly.Global({ value: 'f32' }, 1.1).value === Math.fround(1.1));
         r.push(new WebAssembly.Global({ value: 'i32' }, 2 ** 32 + 3).value);
         r.push(new WebAssembly.Global({ value: 'i64' }).value === 0n);
         r.push(new WebAssembly.Global({ value: 'externref' }).value === undefined);
         r.push(new WebAssembly.Global({ value: 'anyfunc' }).value === null);
         const o = {};
         r.push(new WebAssembly.Global({ value: 'externref', mutable: true }, o).value === o);
         try { new WebAssembly.Global({ value: 'i64' }, 1); r.push('no'); }
         catch (x) { r.push(x instanceof TypeError); }
         try { new WebAssembly.Global({ value: 'v999' }); r.push('no'); }
         catch (x) { r.push(x instanceof TypeError); }
         r.push(new WebAssembly.Global({ value: 'i32' }) instanceof WebAssembly.Global);
         r.join(',')";
    assert_eq!(run(&[], src), "true,3,true,true,true,true,true,true,true");
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

#[test]
fn exported_table_is_live_both_ways() {
    let m = r#"(module
        (type $t (func (result i32)))
        (table $tb (export "tb") 2 10 funcref)
        (func $one (export "one") (result i32) (i32.const 1))
        (func $two (export "two") (result i32) (i32.const 2))
        (elem (i32.const 0) $one)
        (func (export "put2") (table.set $tb (i32.const 1) (ref.func $two)))
        (func (export "grow") (result i32) (table.grow $tb (ref.null func) (i32.const 3)))
        (func (export "call") (param i32) (result i32) (call_indirect (type $t) (local.get 0))))"#;
    let src = format!(
        "const e = {}.exports;
         const r = [e.tb.length, e.tb.get(0) === e.one, e.tb.get(1)];
         e.put2();
         r.push(e.tb.get(1) === e.two);        // wasm's table.set seen by JS
         r.push(e.grow(), e.tb.length);        // wasm's table.grow seen by JS
         e.tb.set(4, e.one);                   // JS's set seen by call_indirect
         r.push(e.call(4));
         r.push(e.tb.grow(1, e.two), e.tb.length, e.call(5));
         try {{ e.tb.set(0, () => 1); r.push('no'); }} catch (x) {{ r.push(x instanceof TypeError); }}
         try {{ e.tb.get(99); r.push('no'); }} catch (x) {{ r.push(x instanceof RangeError); }}
         try {{ e.tb.grow(100); r.push('no'); }} catch (x) {{ r.push(x instanceof RangeError); }}
         r.join(',')",
        inst(0, "{}")
    );
    assert_eq!(run(&[m], &src), "2,true,,true,2,5,1,5,6,2,true,true,true");
}

#[test]
fn imported_table_is_shared_with_js_and_other_instances() {
    // A fills the imported table through its element segment; B calls through
    // the same table; JS sees A's functions as A's own exports.
    let a = r#"(module
        (import "env" "tb" (table 2 funcref))
        (func $f (export "f") (result i32) (i32.const 42))
        (func $g (export "g") (result i32) (i32.const 7))
        (elem (i32.const 0) $f $g))"#;
    let b = r#"(module
        (type $t (func (result i32)))
        (import "env" "tb" (table 2 funcref))
        (func (export "call") (param i32) (result i32) (call_indirect (type $t) (local.get 0))))"#;
    let src = format!(
        "const tb = new WebAssembly.Table({{ element: 'anyfunc', initial: 3 }});
         const ea = {a}.exports;
         const eb = {b}.exports;
         const r = [tb.get(0) === ea.f, eb.call(0), eb.call(1)];
         tb.set(2, ea.f);
         r.push(eb.call(2));
         let trapped = false;
         tb.set(2, null);
         try {{ eb.call(2); }} catch (x) {{ trapped = x instanceof WebAssembly.RuntimeError; }}
         r.push(trapped);
         r.join(',')",
        a = inst(0, "{ env: { tb } }"),
        b = inst(1, "{ env: { tb } }"),
    );
    assert_eq!(run(&[a, b], &src), "true,42,7,42,true");
}

#[test]
fn table_import_limits_are_checked() {
    let m = r#"(module (import "env" "tb" (table 5 funcref)))"#;
    let src = format!(
        "const tb = new WebAssembly.Table({{ element: 'anyfunc', initial: 2 }});
         try {{ {}; 'no' }} catch (x) {{ x instanceof WebAssembly.LinkError }}",
        inst(0, "{ env: { tb } }")
    );
    assert_eq!(run(&[m], &src), "true");
}

// ---------------------------------------------------------------------------
// externref
// ---------------------------------------------------------------------------

#[test]
fn externref_round_trips_with_identity() {
    let m = r#"(module
        (table $t (export "t") 4 externref)
        (global $g (export "g") (mut externref) (ref.null extern))
        (func (export "id") (param externref) (result externref) (local.get 0))
        (func (export "stash") (param i32 externref) (table.set $t (local.get 0) (local.get 1)))
        (func (export "fetch") (param i32) (result externref) (table.get $t (local.get 0)))
        (func (export "setg") (param externref) (global.set $g (local.get 0)))
        (func (export "isnull") (param externref) (result i32) (ref.is_null (local.get 0))))"#;
    let src = format!(
        "const e = {}.exports;
         const o = {{ k: 1 }}, f = function () {{}}, s = Symbol('s');
         const r = [e.id(o) === o, e.id(f) === f, e.id(s) === s, e.id('str'), e.id(3.5),
                    e.id(null) === null, e.id(undefined) === undefined,
                    e.isnull(null), e.isnull(undefined), e.isnull(0)];
         e.stash(1, o);
         r.push(e.fetch(1) === o, e.t.get(1) === o, e.t.get(0) === null);
         e.t.set(2, f);
         r.push(e.fetch(2) === f);
         e.setg(s);
         r.push(e.g.value === s);
         e.g.value = o;
         r.push(e.g.value === o);
         r.join(',')",
        inst(0, "{}")
    );
    assert_eq!(
        run(&[m], &src),
        "true,true,true,str,3.5,true,true,1,0,0,true,true,true,true,true,true"
    );
}

#[test]
fn externref_through_imports_keeps_identity() {
    let m = r#"(module
        (import "env" "make" (func $make (result externref)))
        (import "env" "check" (func $check (param externref) (result i32)))
        (func (export "run") (result i32) (call $check (call $make))))"#;
    let src = format!(
        "const o = {{}};
         {}.exports.run()",
        inst(
            0,
            "{ env: { make: () => o, check: (x) => x === o ? 1 : 0 } }"
        )
    );
    assert_eq!(run(&[m], &src), "1");
}

#[test]
fn externref_held_only_by_wasm_survives_collection() {
    // The only references to the objects are wasm's table and global; a heavy
    // allocation loop forces collections; the values must come back intact.
    let m = r#"(module
        (table $t (export "t") 2 externref)
        (global $g (export "g") (mut externref) (ref.null extern))
        (func (export "fetch") (param i32) (result externref) (table.get $t (local.get 0))))"#;
    let src = format!(
        "const e = {}.exports;
         (function () {{
           e.t.set(0, {{ tag: 'table', n: [1, 2, 3] }});
           e.g.value = {{ tag: 'global' }};
         }})();
         function churn() {{
           let keep = null;
           for (let i = 0; i < 400000; i++) {{ keep = {{ i, a: [i, i + 1] }}; }}
           return keep.i;
         }}
         churn(); churn();
         // Overwritten slots release their values for reclamation.
         for (let i = 0; i < 5000; i++) e.t.set(1, {{ i }});
         churn();
         [e.fetch(0).tag, e.fetch(0).n.join('-'), e.g.value.tag, e.t.get(1).i].join(',')",
        inst(0, "{}")
    );
    assert_eq!(run(&[m], &src), "table,1-2-3,global,4999");
}

// ---------------------------------------------------------------------------
// Linking and re-entrancy
// ---------------------------------------------------------------------------

#[test]
fn exported_function_imports_link_directly() {
    let a = r#"(module (func (export "add") (param i32 i32) (result i32)
        (i32.add (local.get 0) (local.get 1))))"#;
    let b = r#"(module
        (import "a" "add" (func $add (param i32 i32) (result i32)))
        (export "readd" (func $add))
        (func (export "twice") (param i32) (result i32) (call $add (local.get 0) (local.get 0))))"#;
    let bad = r#"(module (import "a" "add" (func (param i32) (result i32))))"#;
    let src = format!(
        "const ea = {a}.exports;
         const eb = {b}.exports;
         const r = [eb.twice(21), eb.readd === ea.add];
         try {{ {bad}; r.push('no'); }} catch (x) {{ r.push(x instanceof WebAssembly.LinkError); }}
         r.join(',')",
        a = inst(0, "{}"),
        b = inst(1, "{ a: ea }"),
        bad = inst(2, "{ a: ea }"),
    );
    assert_eq!(run(&[a, b, bad], &src), "42,true,true");
}

#[test]
fn import_may_reenter_its_own_instance() {
    // fac(n) = n <= 1 ? 1 : n * js(n - 1), where js calls fac again — the
    // instance is re-entered from its own import at every level.
    let m = r#"(module
        (import "env" "js" (func $js (param i32) (result i32)))
        (memory (export "mem") 1)
        (global $depth (mut i32) (i32.const 0))
        (func $fac (export "fac") (param $n i32) (result i32)
          (global.set $depth (i32.add (global.get $depth) (i32.const 1)))
          ;; record the deepest level in memory[0]
          (if (i32.gt_u (global.get $depth) (i32.load (i32.const 0)))
            (then (i32.store (i32.const 0) (global.get $depth))))
          (if (result i32) (i32.le_s (local.get $n) (i32.const 1))
            (then (i32.const 1))
            (else (i32.mul (local.get $n) (call $js (i32.sub (local.get $n) (i32.const 1))))))
          (global.set $depth (i32.sub (global.get $depth) (i32.const 1)))))"#;
    let src = format!(
        "let e;
         const seen = [];
         e = {}.exports;
         const r = e.fac(10);
         [r, new Int32Array(e.mem.buffer)[0]].join(',')",
        inst(
            0,
            "{ env: { js: (n) => { seen.push(new Int32Array(e.mem.buffer)[0]); return e.fac(n); } } }"
        )
    );
    assert_eq!(run(&[m], &src), "3628800,10");
}

#[test]
fn reentrant_call_sees_and_makes_memory_and_table_changes() {
    // The import grows memory and the table through a nested export call; the
    // outer activation continues over the grown entities.
    let m = r#"(module
        (import "env" "cb" (func $cb))
        (memory (export "mem") 1)
        (table $t (export "t") 1 funcref)
        (func (export "grow") (drop (memory.grow (i32.const 1)))
          (drop (table.grow $t (ref.null func) (i32.const 2))))
        (func (export "outer") (result i32)
          (call $cb)
          (i32.store (i32.const 70000) (i32.const 5))
          (i32.add (i32.mul (memory.size) (i32.const 100)) (table.size $t))))"#;
    let src = format!(
        "let e;
         e = {}.exports;
         const r = e.outer();
         [r, new Int32Array(e.mem.buffer, 70000, 1)[0], e.t.length].join(',')",
        inst(0, "{ env: { cb: () => e.grow() } }")
    );
    assert_eq!(run(&[m], &src), "203,5,3");
}

#[test]
fn import_can_instantiate_and_throw_through_wasm() {
    let m = r#"(module
        (import "env" "cb" (func $cb (result i32)))
        (func (export "f") (result i32) (call $cb)))"#;
    let src = "const mod = new WebAssembly.Module(M0);
         let inner;
         const e = new WebAssembly.Instance(mod, { env: { cb: () => {
             inner = new WebAssembly.Instance(mod, { env: { cb: () => 5 } });
             return inner.exports.f() + 1;
         } } }).exports;
         const r = [e.f()];
         const t = new WebAssembly.Instance(mod, { env: { cb: () => { throw new Error('boom'); } } }).exports;
         try { t.f(); r.push('no'); } catch (x) { r.push(x.message); }
         r.join(',')";
    assert_eq!(run(&[m], src), "6,boom");
}

#[test]
fn unbounded_reentrant_recursion_throws_cleanly() {
    let m = r#"(module
        (import "env" "cb" (func $cb))
        (func (export "f") (call $cb)))"#;
    let src = format!(
        "let e;
         e = {}.exports;
         try {{ e.f(); 'no' }} catch (x) {{ x instanceof RangeError || x instanceof WebAssembly.RuntimeError }}",
        inst(0, "{ env: { cb: () => e.f() } }")
    );
    assert_eq!(run(&[m], &src), "true");
}

/// Runs `src` like [`run`] and returns the live heap-object count afterwards.
fn live_objects_after(mods: &[&str], src: &str) -> usize {
    let mut prelude = String::new();
    for (i, m) in mods.iter().enumerate() {
        let bin = kataan::wasm_spec::wat_to_binary(m).expect("WAT");
        prelude.push_str(&format!("const M{i} = {};\n", bytes_js(&bin)));
    }
    let program = Parser::parse_program(&format!("{prelude}{src}")).expect("parse");
    let mut interp = Interp::new();
    interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    interp.realm().object_count()
}

#[test]
fn externref_released_by_wasm_is_collectable() {
    // 20,000 objects (each with an array) parked in an externref table: if
    // wasm keeps them they survive the collections a churn loop triggers; once
    // wasm drops them (`table.fill` with null) they are reclaimed.
    let m = r#"(module
        (table $t (export "t") 20000 externref)
        (func (export "clear") (table.fill $t (i32.const 0) (ref.null extern) (i32.const 20000))))"#;
    let script = |release: bool| {
        format!(
            "const e = {}.exports;
             (function () {{
               for (let i = 0; i < 20000; i++) e.t.set(i, {{ i, a: [i] }});
             }})();
             {}
             function churn() {{
               let keep = null;
               for (let i = 0; i < 300000; i++) {{ keep = {{ i }}; }}
               return keep.i;
             }}
             churn(); churn(); churn();",
            inst(0, "{}"),
            if release { "e.clear();" } else { "" }
        )
    };
    let kept = live_objects_after(&[m], &script(false));
    let released = live_objects_after(&[m], &script(true));
    assert!(
        kept >= 40000 && released + 20000 < kept,
        "kept {kept} objects, released {released}"
    );
}

// ---------------------------------------------------------------------------
// SIMD at the boundary
// ---------------------------------------------------------------------------

#[test]
fn simd_runs_inside_wasm_but_v128_never_crosses_to_js() {
    // A dot product over i32x4 lanes is fine (only i32 crosses); a v128
    // parameter/result or global is a TypeError from JS, per the JS API.
    let m = r#"(module
        (memory (export "mem") 1)
        (global $g (export "g") v128 (v128.const i32x4 1 2 3 4))
        (func (export "sum4") (param i32) (result i32)
          (local $v v128)
          (local.set $v (v128.load (local.get 0)))
          (local.set $v (i32x4.add (local.get $v) (global.get $g)))
          (i32.add
            (i32.add (i32x4.extract_lane 0 (local.get $v)) (i32x4.extract_lane 1 (local.get $v)))
            (i32.add (i32x4.extract_lane 2 (local.get $v)) (i32x4.extract_lane 3 (local.get $v)))))
        (func (export "vid") (param v128) (result v128) (local.get 0)))"#;
    let src = format!(
        "const e = {}.exports;
         new Int32Array(e.mem.buffer).set([10, 20, 30, 40]);
         const r = [e.sum4(0)];
         try {{ e.vid(0); r.push('no'); }} catch (x) {{ r.push(x instanceof TypeError); }}
         try {{ e.g.value; r.push('no'); }} catch (x) {{ r.push(x instanceof TypeError); }}
         r.join(',')",
        inst(0, "{}")
    );
    assert_eq!(run(&[m], &src), "110,true,true");
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

/// Runs `src` (whose promise reactions record into the global `out`), drains
/// the job queue, and returns `String(out)`.
fn run_async(mods: &[&str], src: &str) -> String {
    let mut prelude = String::from("var out = 'pending';\n");
    for (i, m) in mods.iter().enumerate() {
        let bin = kataan::wasm_spec::wat_to_binary(m).expect("WAT");
        prelude.push_str(&format!("const M{i} = {};\n", bytes_js(&bin)));
    }
    let program = Parser::parse_program(&format!("{prelude}{src}")).expect("parse");
    let mut interp = Interp::new();
    interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    let read = Parser::parse_program("String(out)").expect("parse");
    let v = interp.run(&read).unwrap_or_else(|e| panic!("read: {e:?}"));
    interp.display(v)
}

/// A `Response`-shaped object over `body` (the engine has no `fetch`).
const RESPONSE: &str = "function response(body, init = {}) {
    let used = false;
    return {
      status: init.status ?? 200,
      ok: (init.status ?? 200) < 300,
      get bodyUsed() { return used; },
      headers: { get: (n) => n.toLowerCase() === 'content-type'
                   ? (init.type === undefined ? 'application/wasm' : init.type) : null },
      arrayBuffer() { used = true; return Promise.resolve(body.buffer); },
    };
  }
";

#[test]
fn instantiate_streaming_from_a_response_promise() {
    let m = r#"(module
        (import "env" "k" (global i32))
        (func (export "f") (result i32) (i32.add (global.get 0) (i32.const 1))))"#;
    let src = format!(
        "{RESPONSE}
         WebAssembly.instantiateStreaming(Promise.resolve(response(M0)), {{ env: {{ k: 41 }} }})
           .then(({{ module, instance }}) => {{
             out = [module instanceof WebAssembly.Module, instance instanceof WebAssembly.Instance,
                    instance.exports.f()].join(',');
           }}, (e) => {{ out = 'rejected: ' + e; }});"
    );
    assert_eq!(run_async(&[m], &src), "true,true,42");
}

#[test]
fn compile_streaming_from_a_response() {
    let m = r#"(module (func (export "f") (result i32) (i32.const 7)))"#;
    let src = format!(
        "{RESPONSE}
         WebAssembly.compileStreaming(response(M0))
           .then((mod) => {{ out = new WebAssembly.Instance(mod).exports.f(); }},
                 (e) => {{ out = 'rejected: ' + e; }});"
    );
    assert_eq!(run_async(&[m], &src), "7");
}

#[test]
fn streaming_rejections() {
    let m = r#"(module)"#;
    let src = format!(
        "{RESPONSE}
         const r = [];
         const tag = (p) => p.then(() => 'ok', (e) => e.constructor.name);
         Promise.all([
           tag(WebAssembly.compileStreaming(response(M0, {{ type: 'text/html' }}))),
           tag(WebAssembly.compileStreaming(response(M0, {{ status: 404 }}))),
           tag(WebAssembly.compileStreaming(response(M0, {{ type: null }}))),
           tag(WebAssembly.compileStreaming(42)),
           tag(WebAssembly.compileStreaming(Promise.reject(new RangeError('net')))),
           tag(WebAssembly.compileStreaming(response(new Uint8Array([0, 97, 115, 109, 2, 0, 0, 0])))),
           tag(WebAssembly.compileStreaming(response(M0, {{ type: ' Application/WASM ' }}))),
         ]).then((v) => {{ out = v.join(','); }});"
    );
    assert_eq!(
        run_async(&[m], &src),
        "TypeError,TypeError,TypeError,TypeError,RangeError,CompileError,ok"
    );
}

// ---------------------------------------------------------------------------
// The interface objects (prototypes, brands, exports object, statics)
// ---------------------------------------------------------------------------

#[test]
fn interfaces_have_real_prototypes_and_tags() {
    let m = r#"(module
        (memory (export "mem") 1) (table (export "tab") 1 funcref)
        (global (export "g") i32 (i32.const 3)) (func (export "f")))"#;
    let src = "const W = WebAssembly;
         const mod = new W.Module(M0);
         const inst = new W.Instance(mod, {});
         const e = inst.exports;
         const objs = { Module: mod, Instance: inst, Memory: e.mem, Table: e.tab, Global: e.g };
         const r = [Object.prototype.toString.call(W), Object.keys(W).sort().join('/')];
         for (const [n, o] of Object.entries(objs)) {
           const C = W[n];
           r.push([
             Object.getPrototypeOf(o) === C.prototype,
             o instanceof C,
             C.prototype.constructor === C,
             Object.prototype.toString.call(o),
             Object.getOwnPropertyNames(o).length,
             // (`Module.prototype` inherits `%AbstractModuleSource.prototype%`.)
             Object.getPrototypeOf(C.prototype) === Object.prototype,
             C.length,
           ].join(' '));
         }
         // Accessors and methods live on the prototypes and check their receiver.
         const bufGet = Object.getOwnPropertyDescriptor(W.Memory.prototype, 'buffer').get;
         r.push(bufGet.name, bufGet.call(e.mem) === e.mem.buffer);
         try { bufGet.call({}); r.push('no'); } catch (x) { r.push(x instanceof TypeError); }
         try { W.Table.prototype.get.call(e.mem, 0); r.push('no'); } catch (x) { r.push(x instanceof TypeError); }
         r.push(W.Global.prototype.valueOf.call(e.g), W.Table.prototype.grow.length);
         try { W.Memory({ initial: 1 }); r.push('no'); } catch (x) { r.push(x instanceof TypeError); }
         r.join('|')";
    assert_eq!(
        run(&[m], src),
        "[object WebAssembly]|compile/compileStreaming/instantiate/instantiateStreaming/promising/validate|\
         true true true [object WebAssembly.Module] 0 false 1|\
         true true true [object WebAssembly.Instance] 0 true 1|\
         true true true [object WebAssembly.Memory] 0 true 1|\
         true true true [object WebAssembly.Table] 0 true 1|\
         true true true [object WebAssembly.Global] 0 true 1|\
         get buffer|true|true|true|3|1|true"
    );
}

#[test]
fn interfaces_can_be_subclassed() {
    let m = r#"(module (func (export "f") (result i32) (i32.const 5)))"#;
    let src = "const W = WebAssembly;
         class Mem extends W.Memory { pages() { return this.buffer.byteLength >> 16; } }
         class Tab extends W.Table { first() { return this.get(0); } }
         class Glob extends W.Global { twice() { return this.value * 2; } }
         class Mod extends W.Module { exportNames() { return W.Module.exports(this).map(d => d.name); } }
         class Inst extends W.Instance { run() { return this.exports.f(); } }
         const mem = new Mem({ initial: 2 });
         const tab = new Tab({ element: 'anyfunc', initial: 1 });
         const g = new Glob({ value: 'i32', mutable: true }, 21);
         const mod = new Mod(M0);
         const inst = new Inst(mod);
         [mem.pages(), mem instanceof W.Memory, tab.first(), tab.length, g.twice(),
          mod.exportNames().join(), inst.run(), inst instanceof W.Instance,
          Object.getPrototypeOf(inst) === Inst.prototype].join(',')";
    assert_eq!(run(&[m], src), "2,true,,1,42,f,5,true,true");
}

#[test]
fn exports_object_is_frozen_with_a_null_prototype() {
    let m = r#"(module
        (func $a (export "a") (param i32 i64) (result i32) (local.get 0))
        (func $b (export "b"))
        (export "a2" (func $a))
        (table (export "t") 2 funcref) (elem (i32.const 0) $a $b))"#;
    let src = "const inst = new WebAssembly.Instance(new WebAssembly.Module(M0));
         const e = inst.exports;
         const r = [Object.getPrototypeOf(e) === null, Object.isFrozen(e), Object.keys(e).join('/'),
                    inst.exports === e];
         try { e.a = 1; } catch (x) {}
         r.push(typeof e.a);
         // Exported functions: name is the function index, length the arity;
         // one object per function, whichever way it is reached.
         r.push(e.a.name, e.a.length, e.b.name, e.b.length, e.a === e.a2,
                e.t.get(0) === e.a, e.t.get(1) === e.b,
                Object.getPrototypeOf(e.a) === WebAssembly.Function.prototype,
                e.a instanceof Function);
         try { new e.a(); r.push('constructed'); } catch (x) { r.push(x instanceof TypeError); }
         r.join(',')";
    assert_eq!(
        run(&[m], src),
        "true,true,a/b/a2/t,true,function,0,2,1,0,true,true,true,true,true,true"
    );
}

#[test]
fn webassembly_function_type_reflection() {
    // `new WebAssembly.Function(type, callable)` is a host function in the
    // store: it links as an import without a JS hop, goes in tables as
    // itself, and reflects its type; exported functions reflect theirs.
    let m = r#"(module
        (import "m" "f" (func $f (param i32 i32) (result i32)))
        (func (export "g") (param i32) (result i32)
          (call $f (local.get 0) (i32.const 10)))
        (export "f" (func $f)))"#;
    let src = "const F = WebAssembly.Function;
         const add = new F({parameters: ['i32', 'i32'], results: ['i32']}, (a, b) => a + b);
         const inst = new WebAssembly.Instance(new WebAssembly.Module(M0), {m: {f: add}});
         const r = [F.name, F.length, Object.getPrototypeOf(F) === Function,
                    Object.getPrototypeOf(F.prototype) === Function.prototype,
                    add(2, 3), inst.exports.g(5), inst.exports.f === add,
                    JSON.stringify(inst.exports.g.type())];
         const t = new WebAssembly.Table({element: 'anyfunc', initial: 1});
         t.set(0, add);
         r.push(t.get(0) === add);
         for (const bad of [() => F({parameters: [], results: []}, () => 0),
                            () => new F({parameters: []}, () => 0),
                            () => new F({parameters: ['x'], results: []}, () => 0),
                            () => new F({parameters: [], results: []}, {}),
                            () => new add(),
                            () => F.prototype.type.call(() => 0)]) {
           try { bad(); r.push('no throw'); } catch (x) { r.push(x instanceof TypeError); }
         }
         r.join(',')";
    assert_eq!(
        run(&[m], src),
        "Function,2,true,true,5,15,true,{\"parameters\":[\"i32\"],\"results\":[\"i32\"]},\
         true,true,true,true,true,true,true"
    );
}

#[test]
fn module_statics_and_custom_sections() {
    // Two custom sections "hi" ([1, 2, 3] and [4]) and one "other" are
    // appended to the module's bytes.
    let m = r#"(module
        (import "m" "f" (func)) (import "m" "mem" (memory 1))
        (func (export "g")) (global (export "x") i32 (i32.const 0)))"#;
    let src = "const custom = (name, payload) => [0, 1 + name.length + payload.length, name.length,
                    ...[...name].map(c => c.charCodeAt(0)), ...payload];
         const bytes = new Uint8Array([...M0, ...custom('hi', [1, 2, 3]),
                                       ...custom('other', [9]), ...custom('hi', [4])]);
         const mod = new WebAssembly.Module(bytes);
         const M = WebAssembly.Module;
         const secs = M.customSections(mod, 'hi');
         const r = [
           JSON.stringify(M.exports(mod)), JSON.stringify(M.imports(mod)),
           secs.length, secs.every(s => s instanceof ArrayBuffer),
           [...new Uint8Array(secs[0])].join(''), [...new Uint8Array(secs[1])].join(''),
           M.customSections(mod, 'none').length, M.customSections.length,
         ];
         try { M.exports({}); r.push('no'); } catch (x) { r.push(x instanceof TypeError); }
         r.join(' ')";
    assert_eq!(
        run(&[m], src),
        r#"[{"name":"g","kind":"function","type":{"parameters":[],"results":[]}},{"name":"x","kind":"global","type":{"mutable":false,"value":"i32"}}] [{"module":"m","name":"f","kind":"function","type":{"parameters":[],"results":[]}},{"module":"m","name":"mem","kind":"memory","type":{"address":"i32","minimum":1,"shared":false}}] 2 true 123 4 0 2 true"#
    );
}

#[test]
fn a_module_is_decoded_once() {
    // The module keeps its decoded form: mutating the source bytes after
    // compilation changes nothing for later instantiations.
    let m = r#"(module (func (export "f") (result i32) (i32.const 7)))"#;
    let src = "const bytes = new Uint8Array(M0);
         const mod = new WebAssembly.Module(bytes);
         bytes.fill(0);
         const a = new WebAssembly.Instance(mod).exports.f();
         [a, new WebAssembly.Instance(mod).exports.f()].join(',')";
    assert_eq!(run(&[m], src), "7,7");
}

#[test]
fn memory_descriptor_and_grow_follow_webidl() {
    let src = "const W = WebAssembly;
         const err = (f) => { try { f(); return 'ok'; } catch (x) { return x.constructor.name; } };
         const mem = new W.Memory({ initial: 1, maximum: 3 });
         const b0 = mem.buffer;
         const r = [
           err(() => new W.Memory({})), err(() => new W.Memory({ initial: NaN })),
           err(() => new W.Memory({ initial: -1 })), err(() => new W.Memory({ initial: 2, maximum: 1 })),
           err(() => new W.Memory({ initial: 65537 })), err(() => new W.Memory(1)),
           err(() => new W.Memory({ initial: 1.9 })),
           mem.grow(1), b0.byteLength, mem.buffer.byteLength, mem.grow(0), mem.buffer.byteLength,
           err(() => mem.grow(2)), err(() => mem.grow(-1)),
         ];
         r.join(',')";
    assert_eq!(
        run(&[], src),
        "TypeError,TypeError,TypeError,RangeError,RangeError,TypeError,ok,1,0,131072,2,131072,RangeError,TypeError"
    );
}

// ---------------------------------------------------------------------------
// Multi-memory
// ---------------------------------------------------------------------------

#[test]
fn several_memories_per_instance_are_live_both_ways() {
    // One imported memory and two defined, exported ones; copies between
    // them, and JS writes through each buffer seen by wasm (each memory is
    // lent to the call that touches it).
    let m = r#"(module
        (memory $a (import "env" "a") 1)
        (memory $b (export "b") 1 2)
        (memory $c (export "c") 1)
        (data (memory $c) (i32.const 16) "\2a")
        (func (export "sum") (param i32) (result i32)
          (i32.add (i32.add (i32.load8_u $a (local.get 0)) (i32.load8_u $b (local.get 0)))
                   (i32.load8_u $c (local.get 0))))
        (func (export "copy") (param i32 i32)
          (memory.copy $b $c (local.get 0) (local.get 1) (i32.const 4)))
        (func (export "fill") (param i32) (memory.fill $a (local.get 0) (i32.const 9) (i32.const 2)))
        (func (export "grow_b") (result i32) (memory.grow $b (i32.const 1)))
        (func (export "sizes") (result i32)
          (i32.add (i32.mul (memory.size $b) (i32.const 10)) (memory.size $c))))"#;
    assert_eq!(
        run(
            &[m],
            &format!(
                "const a = new WebAssembly.Memory({{ initial: 1 }});
                 const e = {}.exports;
                 new Uint8Array(a.buffer)[0] = 1;
                 new Uint8Array(e.b.buffer)[0] = 20;
                 new Uint8Array(e.c.buffer)[0] = 300 & 255;
                 const r = [e.sum(0)];
                 e.copy(100, 16);
                 r.push(new Uint8Array(e.b.buffer)[100]);
                 e.fill(5);
                 r.push(new Uint8Array(a.buffer)[6]);
                 r.push(e.grow_b(), e.sizes(), e.b.buffer.byteLength);
                 r.join()",
                inst(0, "{ env: { a } }")
            )
        ),
        "65,42,9,1,21,131072"
    );
}

// ---------------------------------------------------------------------------
// GC references at the boundary
// ---------------------------------------------------------------------------

#[test]
fn gc_references_cross_the_boundary() {
    let m = r#"(module
        (type $s (struct (field i32)))
        (type $a (array (mut i8)))
        (func (export "mk") (param i32) (result (ref $s)) (struct.new $s (local.get 0)))
        (func (export "get") (param (ref $s)) (result i32) (struct.get $s 0 (local.get 0)))
        (func (export "arr") (result (ref $a)) (array.new_default $a (i32.const 4)))
        (func (export "i31") (param i32) (result i31ref) (ref.i31 (local.get 0)))
        (func (export "any") (param anyref) (result anyref) (local.get 0))
        (func (export "isI31") (param anyref) (result i32) (ref.test (ref i31) (local.get 0)))
        (func (export "ext") (param anyref) (result externref)
          (extern.convert_any (local.get 0))))"#;
    let src = format!(
        "const e = {}.exports;
         const s = e.mk(7);
         const r = [];
         r.push(e.get(s), typeof s, Object.getPrototypeOf(s), Object.isFrozen(s));
         // A struct of another type, or an array, is not a $s.
         try {{ e.get(e.arr()); r.push('no'); }} catch (x) {{ r.push(x instanceof TypeError); }}
         // i31 values are Numbers both ways; other values enter as host references.
         r.push(e.i31(-1), e.i31(0x40000000), e.isI31(5), e.isI31(2 ** 30), e.isI31('x'));
         const o = {{}};
         r.push(e.any(o) === o, e.any(s) === s, e.ext(s) === s, e.any(null));
         r.join(',')",
        inst(0, "{}")
    );
    assert_eq!(
        run(&[m], &src),
        "7,object,,true,true,-1,-1073741824,1,0,0,true,true,true,"
    );
}

// ---------------------------------------------------------------------------
// Resizable memory buffers
// ---------------------------------------------------------------------------

#[test]
fn resizable_memory_buffer_follows_wasm_growth() {
    let m = r#"(module
        (memory (export "mem") 1 4)
        (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0)))
        (func (export "store") (param i32 i32) (i32.store8 (local.get 0) (local.get 1))))"#;
    let src = format!(
        "const e = {}.exports;
         const fixed = e.mem.buffer;
         const rab = e.mem.toResizableBuffer();
         const view = new Uint8Array(rab);          // length-tracking
         const r = [fixed.detached, rab.resizable, rab.maxByteLength, view.length];
         e.store(10, 7);
         r.push(view[10]);
         e.grow(1);                                 // wasm grows: same buffer
         r.push(e.mem.buffer === rab, rab.byteLength, view.length);
         e.mem.grow(1);                             // JS grows: same buffer
         r.push(e.mem.buffer === rab, rab.byteLength);
         rab.resize(4 * 65536);                     // resize grows the memory
         r.push(e.grow(0));
         let t = '';
         try {{ rab.transfer(); }} catch (x) {{ t = x.constructor.name; }}
         r.push(t);
         const back = e.mem.toFixedLengthBuffer();
         r.push(rab.detached, back.resizable, back.byteLength, new Uint8Array(back)[10]);
         r.join()",
        inst(0, "{}")
    );
    assert_eq!(
        run(&[m], &src),
        "true,true,262144,65536,7,true,131072,131072,true,196608,4,TypeError,true,false,262144,7"
    );
}

// ---------------------------------------------------------------------------
// JS Promise Integration
// ---------------------------------------------------------------------------

#[test]
fn jspi_suspended_activations_keep_their_values_across_collections() {
    // `hold` parks an externref and an i64 on the wasm stack across a
    // suspension; while two activations are suspended at once, collections
    // run and unrelated instances die. Each resumes with its own values,
    // and the import's multi-value result (via an iterable) arrives intact.
    let m = r#"(module
        (import "m" "wait" (func $wait (param i32) (result i32 i64)))
        (func (export "hold") (param externref i64 i32) (result externref i64 i32)
            (local $a i32) (local $b i64)
            (call $wait (local.get 2))
            (local.set $b) (local.set $a)
            (local.get 0)
            (i64.add (local.get 1) (local.get $b))
            (local.get $a)))"#;
    let src = format!(
        "const resolvers = [];
         const wait = new WebAssembly.Suspending(n => new Promise(r => resolvers.push([n, r])));
         const e = {}.exports;
         const hold = WebAssembly.promising(e.hold);
         const p1 = hold({{ tag: 'one' }}, 10n, 1);
         const p2 = hold({{ tag: 'two' }}, 20n, 2);
         function churn() {{
           let keep = null;
           for (let i = 0; i < 300000; i++) {{ keep = {{ i, a: [i] }}; }}
           for (let i = 0; i < 200; i++) new WebAssembly.Instance(new WebAssembly.Module(M1));
           return keep.i;
         }}
         churn(); churn();
         const order = resolvers.map(([n]) => n).join('');
         resolvers[1][1]([200, 2000n]);
         resolvers[0][1]((function* () {{ yield 100; yield 1000n; }})());
         Promise.all([p1, p2]).then(([a, b]) => {{
           out = [order, a[0].tag, a[1], a[2], b[0].tag, b[1], b[2]].join();
         }});",
        inst(0, "{m: {wait}}")
    );
    let other = r#"(module (memory 1) (table 4 funcref) (global (mut i32) (i32.const 0)))"#;
    assert_eq!(run_async(&[m, other], &src), "12,one,1010,100,two,2020,200");
}

// ---------------------------------------------------------------------------
// Memory64
// ---------------------------------------------------------------------------

#[test]
fn memory64_and_table64_at_the_js_boundary() {
    let m = r#"(module
        (import "js" "mem" (memory i64 1))
        (import "js" "tab" (table i64 2 funcref))
        (func $f (result i32) (i32.const 7))
        (elem (table 0) (i64.const 1) func $f)
        (func (export "store") (param i64 i32) (i32.store8 (local.get 0) (local.get 1)))
        (func (export "load") (param i64) (result i32) (i32.load8_u (local.get 0)))
        (func (export "size") (result i64) (memory.size))
        (func (export "grow") (param i64) (result i64) (memory.grow (local.get 0)))
        (func (export "call") (param i64) (result i32) (call_indirect (result i32) (local.get 0)))
        (func (export "tsize") (result i64) (table.size)))"#;
    let src = format!(
        "const mem = new WebAssembly.Memory({{address: 'i64', initial: 1n, maximum: 3n}});
         const tab = new WebAssembly.Table({{address: 'i64', element: 'anyfunc', initial: 2n}});
         const e = {}.exports;
         const r = [];
         e.store(70000n - 65536n, 9);
         r.push(new Uint8Array(mem.buffer)[70000 - 65536], e.load(4464n));
         r.push(typeof e.size(), e.size(), e.grow(1n), mem.grow(1n), e.size(), e.grow(1n));
         r.push(e.call(1n), tab.length, typeof tab.length, tab.get(1n) !== null, tab.grow(1n), e.tsize());
         const t = mem.type();
         r.push(t.address, t.minimum, t.maximum, tab.type().address);
         for (const f of [() => new WebAssembly.Memory({{address: 'i64', initial: 1}}),
                          () => new WebAssembly.Memory({{address: 'i64', initial: -1n}}),
                          () => new WebAssembly.Memory({{address: 'i65', initial: 1n}}),
                          () => mem.grow(1),
                          () => tab.get(0),
                          () => new WebAssembly.Instance(new WebAssembly.Module(M0),
                                  {{js: {{mem: new WebAssembly.Memory({{initial: 1}}), tab}}}})]) {{
             try {{ f(); r.push('ok'); }} catch (x) {{ r.push(x.constructor.name); }}
         }}
         r.join()",
        inst(0, "{js: {mem, tab}}")
    );
    assert_eq!(
        run(&[m], &src),
        "9,9,bigint,1,1,2,3,-1,7,2,bigint,true,2,3,i64,3,3,i64,\
         TypeError,TypeError,TypeError,TypeError,TypeError,LinkError"
    );
}

#[test]
fn memory_buffer_cannot_be_transferred() {
    let src = "const mem = new WebAssembly.Memory({initial: 1});
         const r = [];
         for (const f of [() => mem.buffer.transfer(),
                          () => mem.buffer.transferToFixedLength(),
                          () => structuredClone(mem.buffer, {transfer: [mem.buffer]})]) {
             try { f(); r.push('ok'); } catch (x) { r.push(x.name); }
         }
         r.push(mem.buffer.detached, mem.buffer.byteLength);
         r.join()";
    assert_eq!(
        run(&[], src),
        "TypeError,TypeError,DataCloneError,false,65536"
    );
}

#[test]
fn growable_shared_memory_buffer() {
    let m = r#"(module
        (memory (export "mem") 1 4 shared)
        (func (export "grow") (param i32) (result i32) (memory.grow (local.get 0))))"#;
    let src = format!(
        "const e = {}.exports;
         const fixed = e.mem.buffer;
         const gsab = e.mem.toResizableBuffer();
         const view = new Uint8Array(gsab);
         const r = [fixed.byteLength, gsab.growable, gsab.maxByteLength, Object.isFrozen(gsab)];
         e.grow(1);
         r.push(e.mem.buffer === gsab, gsab.byteLength, view.length, fixed.byteLength);
         gsab.grow(3 * 65536);
         r.push(e.grow(0));
         let t = '';
         try {{ gsab.grow(3 * 65536 + 1); }} catch (x) {{ t = x.constructor.name; }}
         r.push(t);
         const back = e.mem.toFixedLengthBuffer();
         r.push(back !== gsab, back.growable, back.byteLength, gsab.byteLength);
         r.join()",
        inst(0, "{}")
    );
    assert_eq!(
        run(&[m], &src),
        "65536,true,262144,true,true,131072,131072,65536,3,RangeError,true,false,196608,196608"
    );
}

#[test]
fn type_reflection_names_every_reference_type() {
    let m = r#"(module
        (type $t (func (param (ref null $t)) (result (ref $t))))
        (import "m" "g" (global $ig (mut eqref)))
        (import "m" "tag" (tag (param i31ref)))
        (func $f (export "f") (type $t) (ref.func $f))
        (table (export "t") 1 (ref null $t))
        (memory (export "mem") 1 2)
        (global (export "n") nullref (ref.null none))
        (global (export "nf") nullfuncref (ref.null nofunc))
        (global (export "rf") (ref func) (ref.func $f))
        (global (export "i") i31ref (ref.i31 (i32.const 5))))"#;
    let src = "const mod = new WebAssembly.Module(M0);
         const ex = WebAssembly.Module.exports(mod).map(d => d.name + ':' + JSON.stringify(d.type));
         const im = WebAssembly.Module.imports(mod).map(d => d.name + ':' + JSON.stringify(d.type));
         const g = new WebAssembly.Global({value: 'eqref', mutable: true}, 7);
         const tag = new WebAssembly.Tag({parameters: ['i31ref']});
         const e = new WebAssembly.Instance(mod, {m: {g, tag}}).exports;
         const names = ['funcref', 'anyfunc', 'externref', 'anyref', 'eqref', 'i31ref', 'structref',
           'arrayref', 'nullref', 'nullfuncref', 'nullexternref', '(ref null any)', '(ref  eq)']
           .map(n => new WebAssembly.Global({value: n, mutable: true}, n === '(ref  eq)' ? 1 : undefined).type().value);
         const rejected = ['(ref 0)', '(ref null 0)', 'stringref', '(ref)', '(ref null)', 'exnref', '(ref exn)']
           .filter(n => { try { new WebAssembly.Global({value: n}); return false; } catch (x) { return x instanceof TypeError; } }).length;
         let noInit = false;
         try { new WebAssembly.Table({element: '(ref func)', initial: 1}); } catch (x) { noInit = x instanceof TypeError; }
         const tbl = new WebAssembly.Table({element: '(ref func)', initial: 2}, e.f);
         const wf = new WebAssembly.Function({parameters: ['i32', 'nullexternref'], results: ['(ref null struct)']}, () => null);
         [ex.join(' '), im.join(' '), e.n.type().value, e.rf.type().value, e.i.value,
           names.join(), rejected, noInit, JSON.stringify(tbl.type()), tbl.get(1) === e.f,
           JSON.stringify(wf.type()), JSON.stringify(wf.name), wf.length].join(' | ')";
    let want = [
        concat!(
            r#"f:{"parameters":["(ref null 0)"],"results":["(ref 0)"]} "#,
            r#"t:{"address":"i32","element":"(ref null 0)","minimum":1} "#,
            r#"mem:{"address":"i32","maximum":2,"minimum":1,"shared":false} "#,
            r#"n:{"mutable":false,"value":"nullref"} "#,
            r#"nf:{"mutable":false,"value":"nullfuncref"} "#,
            r#"rf:{"mutable":false,"value":"(ref func)"} "#,
            r#"i:{"mutable":false,"value":"i31ref"}"#
        ),
        r#"g:{"mutable":true,"value":"eqref"} tag:{"parameters":["i31ref"]}"#,
        "nullref",
        "(ref func)",
        "5",
        "funcref,funcref,externref,anyref,eqref,i31ref,structref,arrayref,nullref,nullfuncref,\
         nullexternref,anyref,(ref eq)",
        "7",
        "true",
        r#"{"address":"i32","element":"(ref func)","minimum":2}"#,
        "true",
        r#"{"parameters":["i32","nullexternref"],"results":["structref"]}"#,
        r#""""#,
        "2",
    ]
    .join(" | ");
    assert_eq!(run(&[m], src), want);
}

#[test]
fn promising_returns_a_plain_builtin() {
    let m = r#"(module (func (export "add") (param i32 i32) (result i32)
        (i32.add (local.get 0) (local.get 1))))"#;
    let src = format!(
        "const e = {}.exports;
         const p = WebAssembly.promising(e.add);
         const d = Object.getOwnPropertyDescriptor(WebAssembly, 'promising');
         [p.length, JSON.stringify(p.name), Object.getPrototypeOf(p) === Function.prototype,
           p instanceof WebAssembly.Function, d.enumerable, d.writable, d.configurable,
           Object.keys(WebAssembly).join()].join()",
        inst(0, "{}")
    );
    assert_eq!(
        run(&[m], &src),
        "1,\"\",true,false,true,true,true,\
         validate,compile,instantiate,compileStreaming,instantiateStreaming,promising"
    );
}
