//! Exception handling at the JS boundary: `WebAssembly.Tag`,
//! `WebAssembly.Exception`, `WebAssembly.JSTag`, wasm exceptions surfacing
//! in JS and JS exceptions travelling through wasm (catchable there, and
//! themselves again when they come back out). The core instructions are
//! gated by the vendored spec tests (`tests/wasm_spec_suite.rs`).

use kataan::Interp;
use kataan::parser::Parser;

fn bytes_js(bin: &[u8]) -> String {
    let parts: Vec<String> = bin.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", parts.join(","))
}

/// Runs `src` with each WAT module of `mods` pre-assembled into `M0`, `M1`,
/// …; returns the completion value's display string and the interpreter.
fn run_with(mods: &[&str], src: &str) -> (String, Interp) {
    let mut prelude = String::new();
    for (i, m) in mods.iter().enumerate() {
        let bin = kataan::wasm_spec::wat_to_binary(m).unwrap_or_else(|e| panic!("WAT {i}: {e}"));
        prelude.push_str(&format!("const M{i} = {};\n", bytes_js(&bin)));
    }
    let program = Parser::parse_program(&format!("{prelude}{src}")).expect("parse");
    let mut interp = Interp::new();
    let v = interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    (interp.display(v), interp)
}

fn run(mods: &[&str], src: &str) -> String {
    run_with(mods, src).0
}

fn inst(i: usize, imports: &str) -> String {
    format!("new WebAssembly.Instance(new WebAssembly.Module(M{i}), {imports}).exports")
}

#[test]
fn tag_and_exception_interfaces() {
    let src = "const W = WebAssembly;
         const t = new W.Tag({ parameters: ['i32', 'f64'] });
         const e = new W.Exception(t, [7, 2.5]);
         const r = [
           Object.prototype.toString.call(t), Object.prototype.toString.call(e),
           t instanceof W.Tag, e instanceof W.Exception, e instanceof Error,
           Object.getPrototypeOf(W.Exception.prototype) === Object.prototype,
           e.is(t), e.is(new W.Tag({ parameters: ['i32', 'f64'] })),
           e.getArg(t, 0), e.getArg(t, 1), W.JSTag instanceof W.Tag, W.Exception.length,
         ];
         const err = (f) => { try { f(); return 'ok'; } catch (x) { return x.constructor.name; } };
         r.push(err(() => e.getArg(t, 2)), err(() => e.getArg(new W.Tag({ parameters: [] }), 0)),
                err(() => new W.Exception(t, [1])), err(() => new W.Exception({}, [])),
                err(() => new W.Exception(W.JSTag, [1])), err(() => new W.Tag({ parameters: ['x'] })),
                err(() => W.Tag({ parameters: [] })),
                'stack' in new W.Exception(t, [1, 2], { traceStack: true }));
         r.join(',')";
    assert_eq!(
        run(&[], src),
        "[object WebAssembly.Tag],[object WebAssembly.Exception],true,true,false,true,\
         true,false,7,2.5,true,2,RangeError,TypeError,TypeError,TypeError,TypeError,TypeError,\
         TypeError,true"
    );
}

#[test]
fn wasm_exceptions_surface_as_exception_objects() {
    let m = r#"(module
        (tag $e (export "e") (param i32 i64))
        (func (export "throw") (param i32)
          (throw $e (local.get 0) (i64.const -3)))
        (func (export "trap") (unreachable)))"#;
    let src = format!(
        "const e = {};
         const r = [];
         try {{ e.throw(41); }} catch (x) {{
           r.push(x instanceof WebAssembly.Exception, x.is(e.e), x.getArg(e.e, 0),
                  typeof x.getArg(e.e, 1), x.getArg(e.e, 1));
         }}
         try {{ e.trap(); }} catch (x) {{ r.push(x instanceof WebAssembly.RuntimeError); }}
         r.join(',')",
        inst(0, "{}")
    );
    assert_eq!(run(&[m], &src), "true,true,41,bigint,-3,true");
}

#[test]
fn js_exceptions_travel_through_wasm() {
    // An import's JS exception unwinds wasm frames: `catch_all` sees it,
    // `catch $jstag` receives the thrown value as an externref, and an
    // uncaught one comes back out as the very same object.
    let m = r#"(module
        (import "env" "f" (func $f (param i32)))
        (import "env" "js" (tag $js (param externref)))
        (func (export "guarded") (param i32) (result i32)
          (block $h
            (try_table (catch_all $h) (call $f (local.get 0)))
            (return (i32.const 1)))
          (i32.const 2))
        (func (export "unguarded") (param i32) (call $f (local.get 0)))
        (func (export "payload") (param i32) (result externref)
          (block $h (result externref)
            (try_table (catch $js $h) (call $f (local.get 0)))
            (ref.null extern))))"#;
    let src = format!(
        "const boom = new Error('boom');
         const f = (n) => {{ if (n) throw boom; }};
         const e = {};
         const r = [e.guarded(0), e.guarded(1)];
         try {{ e.unguarded(1); }} catch (x) {{ r.push(x === boom); }}
         r.push(e.payload(1) === boom, e.payload(0));
         // A primitive thrown through wasm stays a primitive.
         const g = {};
         try {{ g.unguarded(1); }} catch (x) {{ r.push(x); }}
         r.join(',')",
        inst(0, "{ env: { f, js: WebAssembly.JSTag } }"),
        inst(
            0,
            "{ env: { f: () => { throw 42; }, js: WebAssembly.JSTag } }"
        )
    );
    assert_eq!(run(&[m], &src), "1,2,true,true,,42");
}

#[test]
fn js_made_exceptions_are_caught_by_tag_and_keep_identity() {
    let m = r#"(module
        (import "env" "t" (tag $t (param i32)))
        (import "env" "f" (func $f))
        (func (export "catch") (result i32)
          (block $h (result i32)
            (try_table (catch $t $h) (call $f))
            (i32.const -1)))
        (func (export "rethrow")
          (block $h (result exnref)
            (try_table (catch_all_ref $h) (call $f))
            (return))
          (throw_ref))
        (func (export "legacy") (result i32)
          (try (result i32)
            (do (call $f) (i32.const 0))
            (catch $t (i32.add (i32.const 100)))
            (catch_all (i32.const -2)))))"#;
    let src = format!(
        "const t = new WebAssembly.Tag({{ parameters: ['i32'] }});
         const exn = new WebAssembly.Exception(t, [9]);
         let what = exn;
         const e = {};
         const r = [e.catch()];
         try {{ e.rethrow(); }} catch (x) {{ r.push(x === exn); }}
         r.push(e.legacy());
         what = new Error('other');
         r.push(e.legacy());
         r.join(',')",
        inst(0, "{ env: { t, f: () => { throw what; } } }")
    );
    assert_eq!(run(&[m], &src), "9,true,109,-2");
}

#[test]
fn exported_tags_link_across_instances() {
    let a = r#"(module
        (tag $e (export "e") (param i32))
        (func (export "throw") (param i32) (throw $e (local.get 0))))"#;
    let b = r#"(module
        (import "a" "e" (tag $e (param i32)))
        (import "a" "throw" (func $throw (param i32)))
        (func (export "run") (param i32) (result i32)
          (block $h (result i32)
            (try_table (catch $e $h) (call $throw (local.get 0)))
            (i32.const -1))))"#;
    let src = format!(
        "const ea = {};
         const eb = {};
         const r = [eb.run(5), ea.e instanceof WebAssembly.Tag,
                    WebAssembly.Module.exports(new WebAssembly.Module(M0)).map(d => d.kind).join('/')];
         try {{ {} }} catch (x) {{ r.push(x instanceof WebAssembly.LinkError); }}
         r.join(',')",
        inst(0, "{}"),
        inst(1, "{ a: ea }"),
        inst(
            1,
            "{ a: { e: new WebAssembly.Tag({ parameters: ['f32'] }), throw: ea.throw } }"
        )
    );
    assert_eq!(run(&[a, b], &src), "5,true,tag/function,true");
}

#[test]
fn caught_exceptions_are_collected() {
    // 20,000 exceptions thrown and caught in JS: once dropped, the store
    // frees them (and the objects their payloads hold).
    let m = r#"(module
        (tag $e (export "e") (param externref))
        (func (export "throw") (param externref) (throw $e (local.get 0))))"#;
    let src = format!(
        "const e = {};
         let last;
         for (let i = 0; i < 20000; i++) {{
           try {{ e.throw({{ i }}); }} catch (x) {{ last = x; }}
         }}
         let keep = null;
         for (let i = 0; i < 300000; i++) {{ keep = {{ i }}; }}
         for (let i = 0; i < 300000; i++) {{ keep = {{ i }}; }}
         last.getArg(e.e, 0).i",
        inst(0, "{}")
    );
    let (out, interp) = run_with(&[m], &src);
    assert_eq!(out, "19999");
    let s = interp.wasm_store_stats();
    assert!(s.exceptions < 5000, "{s:?}");
}

#[test]
fn handlers_see_their_memory_after_unwinding_from_js() {
    // The import's JS runs with every memory back in its `ArrayBuffer`; the
    // handler that catches the JS exception touches its instance's memory,
    // which must be faulted back in before it runs (here, across a second
    // instance's frames too).
    let a = r#"(module
        (import "env" "f" (func $f))
        (memory (export "mem") 1)
        (func (export "run") (result i32)
          (i32.store (i32.const 0) (i32.const 5))
          (block $h
            (try_table (catch_all $h) (call $f))
            (return (i32.const -1)))
          (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 10)))
          (i32.load (i32.const 0))))"#;
    let b = r#"(module
        (import "env" "g" (func $g))
        (memory (export "mem") 1)
        (func (export "relay") (i32.store (i32.const 4) (i32.const 77)) (call $g)))"#;
    let src = format!(
        "const eb = {};
         const ea = {};
         const r = ea.run();
         [r, new Int32Array(ea.mem.buffer)[0], new Int32Array(eb.mem.buffer)[1]].join(',')",
        inst(1, "{ env: { g: () => { throw new Error('x'); } } }"),
        inst(0, "{ env: { f: eb.relay } }")
    );
    assert_eq!(run(&[a, b], &src), "15,15,77");
}
