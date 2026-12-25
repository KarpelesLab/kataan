//! Unit tests for the spec harness and the WAT encoder.

use super::*;
use alloc::vec;

/// Builds a single-function `(i32,i32)->i32` module from a body opcode stream
/// (after `local.get 0; local.get 1`), exported as `op`.
fn binop_module(tail: &[u8]) -> Vec<u8> {
    let mut body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x01];
    body.extend_from_slice(tail);
    body.push(0x0b);
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x06, 0x01, 0x02, b'o', b'p', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    m
}

#[test]
fn spec_return_assertions() {
    // i32.add (0x6a)
    let add = binop_module(&[0x6a]);
    let n = run_assertions(
        &add,
        &[
            Assertion::Return {
                func: "op",
                args: vec![Val::I32(20), Val::I32(22)],
                expect: vec![Val::I32(42)],
            },
            Assertion::Return {
                func: "op",
                args: vec![Val::I32(-5), Val::I32(5)],
                expect: vec![Val::I32(0)],
            },
        ],
    )
    .expect("add assertions pass");
    assert_eq!(n, 2);
}

#[test]
fn spec_trap_assertion() {
    // i32.div_s (0x6d) traps on divide-by-zero.
    let div = binop_module(&[0x6d]);
    run_assertions(
        &div,
        &[
            Assertion::Return {
                func: "op",
                args: vec![Val::I32(20), Val::I32(4)],
                expect: vec![Val::I32(5)],
            },
            Assertion::Trap {
                func: "op",
                args: vec![Val::I32(1), Val::I32(0)],
            },
        ],
    )
    .expect("div assertions pass");
}

#[test]
fn spec_runner_reports_a_wrong_result() {
    let add = binop_module(&[0x6a]);
    let err = run_assertions(
        &add,
        &[Assertion::Return {
            func: "op",
            args: vec![Val::I32(1), Val::I32(1)],
            expect: vec![Val::I32(99)], // wrong on purpose
        }],
    )
    .unwrap_err();
    assert!(err.contains("expected"), "diagnostic: {err}");
}

#[test]
fn spec_runner_reports_a_missing_trap() {
    let add = binop_module(&[0x6a]);
    let err = run_assertions(
        &add,
        &[Assertion::Trap {
            func: "op",
            args: vec![Val::I32(1), Val::I32(1)],
        }],
    )
    .unwrap_err();
    assert!(err.contains("did not trap"), "diagnostic: {err}");
}

/// Formats module bytes as a `.wast` `(module binary "\NN…")` string.
fn wast_binary(bytes: &[u8]) -> String {
    let mut s = String::from("(module binary \"");
    for b in bytes {
        s.push_str(&format!("\\{b:02x}"));
    }
    s.push_str("\")");
    s
}

#[test]
fn parses_and_runs_a_wast_script() {
    let add = binop_module(&[0x6a]); // i32.add as "op"
    let div = binop_module(&[0x6d]); // i32.div_s as "op"
    // A real .wast script: two modules, each with assertions + a comment.
    let script = format!(
        ";; an addition module\n{}\n\
         (assert_return (invoke \"op\" (i32.const 20) (i32.const 22)) (i32.const 42))\n\
         (assert_return (invoke \"op\" (i32.const -5) (i32.const 5)) (i32.const 0))\n\
         ;; a division module\n{}\n\
         (assert_return (invoke \"op\" (i32.const 20) (i32.const 4)) (i32.const 5))\n\
         (assert_trap (invoke \"op\" (i32.const 1) (i32.const 0)) \"integer divide by zero\")\n\
         (assert_invalid (module binary \"\\00\\00\\00\\00\") \"bad magic\")",
        wast_binary(&add),
        wast_binary(&div),
    );
    let n = run_wast(&script).expect("wast script passes");
    assert_eq!(
        n, 5,
        "4 assert_returns/traps across two modules + 1 assert_invalid"
    );
}

#[test]
fn wast_runner_surfaces_a_failing_assertion() {
    let add = binop_module(&[0x6a]);
    let script = format!(
        "{}\n(assert_return (invoke \"op\" (i32.const 1) (i32.const 1)) (i32.const 99))",
        wast_binary(&add),
    );
    let err = run_wast(&script).unwrap_err();
    assert!(err.contains("expected"), "diagnostic: {err}");
}

#[test]
fn wast_parser_handles_strings_and_comments() {
    // The S-expression parser tokenizes nested lists, quoted byte strings with
    // \NN escapes, line and block comments.
    let exprs = sexpr::parse("(a (b \"\\01\\02\") ;; line\n (; block ;) c)").unwrap();
    assert_eq!(exprs.len(), 1);
    if let Sx::List(items, _) = &exprs[0] {
        assert_eq!(items[0], Sx::Atom(String::from("a")));
        if let Sx::List(inner, _) = &items[1] {
            assert_eq!(inner[1], Sx::Str(vec![1, 2]));
        } else {
            panic!("expected inner list");
        }
        assert_eq!(items[2], Sx::Atom(String::from("c")));
    } else {
        panic!("expected a list");
    }
}

#[test]
fn wat_memory_and_data_compile_and_run() {
    // 1-page memory with a data segment writing 0x44332211 (LE) at offset 0;
    // `load` reads it back, `rt` stores then reloads an arg.
    let src = "(module \
        (memory 1) \
        (data (i32.const 0) \"\\11\\22\\33\\44\") \
        (func (export \"load\") (result i32) (i32.load (i32.const 0))) \
        (func (export \"rt\") (param $v i32) (result i32) \
          (i32.store (i32.const 8) (local.get $v)) \
          (i32.load (i32.const 8))))";
    let bin = wat_to_binary(src).expect("compile WAT with memory + data");
    let module = crate::wasm_rt::Module::decode(&bin).expect("decode");
    let mut inst = crate::wasm_rt::Instance::new(&module).expect("instantiate");
    // The data segment little-endian bytes form 0x44332211.
    assert_eq!(
        inst.call_export("load", &[]).unwrap(),
        vec![Val::I32(0x4433_2211)]
    );
    // store/reload round-trips an arbitrary value.
    assert_eq!(
        inst.call_export("rt", &[Val::I32(-12345)]).unwrap(),
        vec![Val::I32(-12345)]
    );
}

#[test]
fn wat_call_indirect_through_table() {
    // A type, a table of 2 functions, and `dispatch(i, x)` calling table[i](x).
    let src = "(module \
        (type $unop (func (param i32) (result i32))) \
        (table 2 funcref) \
        (func $double (param $x i32) (result i32) (i32.mul (local.get $x) (i32.const 2))) \
        (func $inc (param $x i32) (result i32) (i32.add (local.get $x) (i32.const 1))) \
        (elem (i32.const 0) $double $inc) \
        (func (export \"dispatch\") (param $i i32) (param $x i32) (result i32) \
          (call_indirect (type $unop) (local.get $x) (local.get $i))))";
    let bin = wat_to_binary(src).expect("compile WAT with call_indirect");
    let module = crate::wasm_rt::Module::decode(&bin).expect("decode");
    let mut inst = crate::wasm_rt::Instance::new(&module).expect("instantiate");
    // table[0] = $double, table[1] = $inc.
    assert_eq!(
        inst.call_export("dispatch", &[Val::I32(0), Val::I32(21)])
            .unwrap(),
        vec![Val::I32(42)]
    );
    assert_eq!(
        inst.call_export("dispatch", &[Val::I32(1), Val::I32(41)])
            .unwrap(),
        vec![Val::I32(42)]
    );
}

#[test]
fn wat_start_function_runs_at_instantiation() {
    // `(start $init)` runs `$init` at instantiation, setting `$g` to 77;
    // `get` returns it without any explicit call.
    let src = "(module \
        (global $g (mut i32) (i32.const 0)) \
        (func $init (global.set $g (i32.const 77))) \
        (func (export \"get\") (result i32) (global.get $g)) \
        (start $init))";
    let bin = wat_to_binary(src).expect("compile WAT with start");
    let module = crate::wasm_rt::Module::decode(&bin).expect("decode");
    let mut inst = crate::wasm_rt::Instance::new(&module).expect("instantiate");
    assert_eq!(inst.call_export("get", &[]).unwrap(), vec![Val::I32(77)]);
}

#[test]
fn wat_globals_compile_and_run() {
    // A mutable global `$counter` (init 100) and an immutable `$base` (init 5):
    // bump(d) adds d to $counter and returns it + $base.
    let src = "(module \
        (global $counter (mut i32) (i32.const 100)) \
        (global $base i32 (i32.const 5)) \
        (func (export \"bump\") (param $d i32) (result i32) \
          (global.set $counter (i32.add (global.get $counter) (local.get $d))) \
          (i32.add (global.get $counter) (global.get $base))))";
    let bin = wat_to_binary(src).expect("compile WAT with globals");
    let module = crate::wasm_rt::Module::decode(&bin).expect("decode");
    let mut inst = crate::wasm_rt::Instance::new(&module).expect("instantiate");
    // Globals persist across calls on a persistent instance:
    // 100+10 + 5 = 115, then 110+20 + 5 = 135.
    assert_eq!(
        inst.call_export("bump", &[Val::I32(10)]).unwrap(),
        vec![Val::I32(115)]
    );
    assert_eq!(
        inst.call_export("bump", &[Val::I32(20)]).unwrap(),
        vec![Val::I32(135)]
    );
    // An unknown global name is rejected.
    assert!(
        wat_to_binary("(module (func (result i32) (global.get $nope)))").is_err(),
        "unknown $global rejected"
    );
}

#[test]
fn wat_named_identifiers_resolve() {
    // Named function, params, and a local — the canonical upstream WAT style.
    let src = "(module (func $add (export \"add\") (param $a i32) (param $b i32) (result i32) \
               (local $sum i32) \
               (local.set $sum (i32.add (local.get $a) (local.get $b))) \
               (local.get $sum)))";
    let bin = wat_to_binary(src).expect("compile named WAT");
    let r = crate::wasm_rt::Module::decode(&bin)
        .unwrap()
        .call(0, &[Val::I32(20), Val::I32(22)])
        .unwrap();
    assert_eq!(r, vec![Val::I32(42)]);
    // It compiles to the same binary as the index-based form.
    let indexed = "(module (func (export \"add\") (param i32 i32) (result i32) (local i32) \
                   (local.set 2 (i32.add (local.get 0) (local.get 1))) (local.get 2)))";
    assert_eq!(bin, wat_to_binary(indexed).unwrap(), "named ≡ indexed");
    // An unknown local name is rejected.
    assert!(
        wat_to_binary("(module (func (result i32) (local.get $nope)))").is_err(),
        "unknown $local rejected"
    );
}

#[test]
fn wat_structured_control_flow() {
    // Folded `if`: abs via (if (result i32) cond (then …) (else …)).
    let abs = "(module (func (export \"abs\") (param $x i32) (result i32) \
               (if (result i32) (i32.lt_s (local.get $x) (i32.const 0)) \
                 (then (i32.sub (i32.const 0) (local.get $x))) \
                 (else (local.get $x)))))";
    let m = crate::wasm_rt::Module::decode(&wat_to_binary(abs).expect("compile if")).unwrap();
    assert_eq!(m.call(0, &[Val::I32(-7)]).unwrap(), vec![Val::I32(7)]);
    assert_eq!(m.call(0, &[Val::I32(5)]).unwrap(), vec![Val::I32(5)]);

    // A `loop` with a *named* label `br_if $loop`: sum 1..=n.
    let sum = "(module (func (export \"sum\") (param $n i32) (result i32) \
               (local $i i32) (local $sum i32) \
               (loop $loop \
                 (local.set $i (i32.add (local.get $i) (i32.const 1))) \
                 (local.set $sum (i32.add (local.get $sum) (local.get $i))) \
                 (br_if $loop (i32.lt_s (local.get $i) (local.get $n)))) \
               (local.get $sum)))";
    let m2 = crate::wasm_rt::Module::decode(&wat_to_binary(sum).expect("compile loop")).unwrap();
    assert_eq!(m2.call(0, &[Val::I32(5)]).unwrap(), vec![Val::I32(15)]); // 1+2+3+4+5
    assert_eq!(m2.call(0, &[Val::I32(10)]).unwrap(), vec![Val::I32(55)]);
    // The named `$loop` compiles to the same binary as the numeric depth `0`.
    let numeric = sum
        .replace("loop $loop", "loop")
        .replace("br_if $loop", "br_if 0");
    assert_eq!(
        wat_to_binary(&numeric).unwrap(),
        wat_to_binary(sum).unwrap(),
        "named label ≡ numeric depth 0"
    );
    // A branch to an *outer* named block from inside a loop (depth 1) compiles.
    let outer = "(module (func (export \"f\") (result i32) \
                 (block $done (result i32) \
                   (loop $l (br $done (i32.const 7))) )))";
    assert!(wat_to_binary(outer).is_ok(), "nested named labels compile");
}

#[test]
fn wat_call_resolves_function_names() {
    // `$caller` calls `$callee` by name; the order is declaration order.
    let src = "(module \
               (func $callee (param $x i32) (result i32) (i32.mul (local.get $x) (i32.const 3))) \
               (func $caller (export \"run\") (param $x i32) (result i32) \
                 (i32.add (call $callee (local.get $x)) (local.get $x))))";
    let bin = wat_to_binary(src).expect("compile call-by-name WAT");
    // run(x) = callee(x) + x = 3x + x = 4x.
    let r = crate::wasm_rt::Module::decode(&bin)
        .unwrap()
        .call(1, &[Val::I32(10)])
        .unwrap();
    assert_eq!(r, vec![Val::I32(40)]);
    // An unknown function name is rejected.
    assert!(
        wat_to_binary("(module (func (call $nope)))").is_err(),
        "unknown $function rejected"
    );
}

#[test]
fn wat_text_module_compiles_and_runs() {
    // Folded form.
    let folded = "(module (func (export \"add\") (param i32 i32) (result i32) \
                  (i32.add (local.get 0) (local.get 1))))";
    let bin = wat_to_binary(folded).expect("compile folded WAT");
    let r = crate::wasm_rt::Module::decode(&bin)
        .unwrap()
        .call(0, &[Val::I32(20), Val::I32(22)])
        .unwrap();
    assert_eq!(r, vec![Val::I32(42)]);

    // Flat (stack) form — same function.
    let flat = "(module (func (export \"add\") (param i32 i32) (result i32) \
                local.get 0 local.get 1 i32.add))";
    let bin2 = wat_to_binary(flat).expect("compile flat WAT");
    assert_eq!(bin, bin2, "folded and flat compile to the same binary");

    // A function with a local and a const.
    let withlocal = "(module (func (export \"f\") (param i32) (result i32) (local i32) \
                     (local.set 1 (i32.mul (local.get 0) (i32.const 3))) \
                     (i32.add (local.get 1) (i32.const 1))))";
    let bin3 = wat_to_binary(withlocal).expect("compile local WAT");
    let r3 = crate::wasm_rt::Module::decode(&bin3)
        .unwrap()
        .call(0, &[Val::I32(5)])
        .unwrap();
    assert_eq!(r3, vec![Val::I32(16)]); // 5*3 + 1
}

#[test]
fn spec_numeric_edge_cases() {
    // The fiddly numeric corners upstream iNN/fNN.wast probe: shift-count
    // masking, rotate, clz/ctz/popcnt, signed remainder, and NaN comparisons.
    let script = "(module \
        (func (export \"shl\")  (param i32 i32) (result i32) (i32.shl (local.get 0) (local.get 1))) \
        (func (export \"rotl\") (param i32 i32) (result i32) (i32.rotl (local.get 0) (local.get 1))) \
        (func (export \"clz\")  (param i32) (result i32) (i32.clz (local.get 0))) \
        (func (export \"ctz\")  (param i32) (result i32) (i32.ctz (local.get 0))) \
        (func (export \"pop\")  (param i32) (result i32) (i32.popcnt (local.get 0))) \
        (func (export \"rems\") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1))) \
        (func (export \"nanlt\")(param f64) (result i32) (f64.lt (local.get 0) (local.get 0))) \
        (func (export \"nane\") (param f64) (result i32) (f64.eq (local.get 0) (local.get 0)))) \
        (assert_return (invoke \"shl\"  (i32.const 1) (i32.const 32)) (i32.const 1)) \
        (assert_return (invoke \"shl\"  (i32.const 1) (i32.const 33)) (i32.const 2)) \
        (assert_return (invoke \"rotl\" (i32.const 0x12345678) (i32.const 4)) (i32.const 0x23456781)) \
        (assert_return (invoke \"clz\"  (i32.const 1)) (i32.const 31)) \
        (assert_return (invoke \"clz\"  (i32.const 0)) (i32.const 32)) \
        (assert_return (invoke \"ctz\"  (i32.const 0x80000000)) (i32.const 31)) \
        (assert_return (invoke \"pop\"  (i32.const 0xffffffff)) (i32.const 32)) \
        (assert_return (invoke \"rems\" (i32.const -7) (i32.const 3)) (i32.const -1)) \
        (assert_return (invoke \"nanlt\" (f64.const nan)) (i32.const 0)) \
        (assert_return (invoke \"nane\"  (f64.const nan)) (i32.const 0))";
    let n = run_wast(script).expect("numeric edge-case conformance passes");
    assert_eq!(n, 10);
}

#[test]
fn wat_float_literals_hex_inf_nan() {
    // Hex floats, inf, and nan in *module bodies* (not just assertion operands).
    let script = "(module \
        (func (export \"a\") (result f64) (f64.const 0x1.8p1)) \
        (func (export \"b\") (result f64) (f64.const 0x10)) \
        (func (export \"inf\") (result f64) (f64.const inf)) \
        (func (export \"ninf\") (result f64) (f64.const -inf)) \
        (func (export \"isnan\") (result i32) (f64.ne (f64.const nan) (f64.const nan)))) \
        (assert_return (invoke \"a\") (f64.const 3.0)) \
        (assert_return (invoke \"b\") (f64.const 16.0)) \
        (assert_return (invoke \"inf\") (f64.const inf)) \
        (assert_return (invoke \"ninf\") (f64.const -inf)) \
        (assert_return (invoke \"isnan\") (i32.const 1))";
    let n = run_wast(script).expect("hex/inf/nan float literals parse");
    assert_eq!(n, 5);
    // Direct hex-float checks.
    assert_eq!(numlit::parse_f64("0x1.8p1"), Ok(3.0f64.to_bits()));
    assert_eq!(numlit::parse_f64("0x1p-1"), Ok(0.5f64.to_bits()));
    assert_eq!(numlit::parse_f64("-0x1.0p4"), Ok((-16.0f64).to_bits()));
    assert_eq!(numlit::parse_f64("12.5"), Ok(12.5f64.to_bits()));
}

#[test]
fn wat_hex_and_underscore_int_literals() {
    // Hex (`0x…`) and `_`-separated literals — the upstream `.wast` spelling.
    let script = "(module \
        (func (export \"k\") (result i32) (i32.const 0xff)) \
        (func (export \"big\") (result i32) (i32.const 0xffff_ffff)) \
        (func (export \"sep\") (result i32) (i32.const 1_000_000)) \
        (func (export \"neg\") (result i32) (i32.const -0x80000000))) \
        (assert_return (invoke \"k\")   (i32.const 255)) \
        (assert_return (invoke \"big\") (i32.const -1)) \
        (assert_return (invoke \"sep\") (i32.const 1000000)) \
        (assert_return (invoke \"neg\") (i32.const -2147483648))";
    let n = run_wast(script).expect("hex/underscore literals parse");
    assert_eq!(n, 4);
    // Direct parser check.
    assert_eq!(numlit::parse_int("0x10", 32), Ok(16));
    assert_eq!(numlit::parse_int("-0x1", 32), Ok(0xffff_ffff));
    assert_eq!(numlit::parse_int("4_294_967_295", 32), Ok(4_294_967_295));
}

#[test]
fn spec_integer_bit_ops() {
    // Rotation and bit-counting ops on i32/i64.
    let script = "(module \
        (func (export \"rotl\") (param i32 i32) (result i32) \
          (i32.rotl (local.get 0) (local.get 1))) \
        (func (export \"rotr\") (param i32 i32) (result i32) \
          (i32.rotr (local.get 0) (local.get 1))) \
        (func (export \"popcnt\") (param i32) (result i32) (i32.popcnt (local.get 0))) \
        (func (export \"clz\") (param i32) (result i32) (i32.clz (local.get 0))) \
        (func (export \"ctz\") (param i32) (result i32) (i32.ctz (local.get 0))) \
        (func (export \"popcnt64\") (param i64) (result i64) (i64.popcnt (local.get 0)))) \
        (assert_return (invoke \"rotl\" (i32.const 1) (i32.const 4)) (i32.const 16)) \
        (assert_return (invoke \"rotl\" (i32.const -2147483648) (i32.const 1)) (i32.const 1)) \
        (assert_return (invoke \"rotr\" (i32.const 16) (i32.const 4)) (i32.const 1)) \
        (assert_return (invoke \"rotr\" (i32.const 1) (i32.const 1)) (i32.const -2147483648)) \
        (assert_return (invoke \"popcnt\" (i32.const 255)) (i32.const 8)) \
        (assert_return (invoke \"clz\" (i32.const 1)) (i32.const 31)) \
        (assert_return (invoke \"clz\" (i32.const 0)) (i32.const 32)) \
        (assert_return (invoke \"ctz\" (i32.const 8)) (i32.const 3)) \
        (assert_return (invoke \"popcnt64\" (i64.const -1)) (i64.const 64))";
    let n = run_wast(script).expect("integer bit-op conformance passes");
    assert_eq!(n, 9);
}

#[test]
fn spec_unreachable_traps_and_nop() {
    // `unreachable` always traps; `nop` does nothing; a guarded `unreachable`
    // only traps on the taken branch (so `nop` paths still return).
    let script = "(module \
        (func (export \"boom\") (result i32) (unreachable)) \
        (func (export \"guard\") (param i32) (result i32) \
          (nop) \
          (if (result i32) (local.get 0) \
            (then (nop) (i32.const 1)) \
            (else (unreachable))))) \
        (assert_trap (invoke \"boom\")) \
        (assert_return (invoke \"guard\" (i32.const 1)) (i32.const 1)) \
        (assert_trap (invoke \"guard\" (i32.const 0)))";
    let n = run_wast(script).expect("unreachable/nop conformance passes");
    assert_eq!(n, 3);
}

#[test]
fn spec_mutable_global_across_calls() {
    // A mutable global persists across separate exported-function calls:
    // `bump` adds to it and returns the new value, `get` reads it back.
    let script = "(module \
        (global $counter (mut i32) (i32.const 0)) \
        (func (export \"bump\") (param i32) (result i32) \
          (global.set $counter (i32.add (global.get $counter) (local.get 0))) \
          (global.get $counter)) \
        (func (export \"get\") (result i32) (global.get $counter))) \
        (assert_return (invoke \"bump\" (i32.const 5)) (i32.const 5)) \
        (assert_return (invoke \"bump\" (i32.const 3)) (i32.const 8)) \
        (assert_return (invoke \"get\") (i32.const 8)) \
        (assert_return (invoke \"bump\" (i32.const -10)) (i32.const -2))";
    let n = run_wast(script).expect("mutable global conformance passes");
    assert_eq!(n, 4);
}

#[test]
fn spec_loop_with_back_edge() {
    // A `loop` + `br_if` back-edge: sum 1..=n by counting down. Exercises a
    // branch target landing at the loop header (a backward jump).
    let script = "(module \
        (func (export \"sum\") (param $n i32) (result i32) \
          (local $acc i32) \
          (block $break \
            (loop $cont \
              (br_if $break (i32.eqz (local.get $n))) \
              (local.set $acc (i32.add (local.get $acc) (local.get $n))) \
              (local.set $n (i32.sub (local.get $n) (i32.const 1))) \
              (br $cont))) \
          (local.get $acc))) \
        (assert_return (invoke \"sum\" (i32.const 5)) (i32.const 15)) \
        (assert_return (invoke \"sum\" (i32.const 10)) (i32.const 55)) \
        (assert_return (invoke \"sum\" (i32.const 0)) (i32.const 0)) \
        (assert_return (invoke \"sum\" (i32.const 1)) (i32.const 1))";
    let n = run_wast(script).expect("loop back-edge conformance passes");
    assert_eq!(n, 4);
}

#[test]
fn spec_typed_if_and_block_results() {
    // `if (result i32) (then …) (else …)` yields a value from the taken arm; a
    // `block (result i32)` yields the value left on its stack.
    let script = "(module \
        (func (export \"absish\") (param i32) (result i32) \
          (if (result i32) (i32.lt_s (local.get 0) (i32.const 0)) \
            (then (i32.sub (i32.const 0) (local.get 0))) \
            (else (local.get 0)))) \
        (func (export \"clamp\") (param i32) (result i32) \
          (if (result i32) (i32.gt_s (local.get 0) (i32.const 100)) \
            (then (i32.const 100)) \
            (else (local.get 0)))) \
        (func (export \"blk\") (result i32) \
          (block (result i32) (i32.const 7) (i32.const 35) (i32.add)))) \
        (assert_return (invoke \"absish\" (i32.const -7)) (i32.const 7)) \
        (assert_return (invoke \"absish\" (i32.const 5)) (i32.const 5)) \
        (assert_return (invoke \"clamp\" (i32.const 250)) (i32.const 100)) \
        (assert_return (invoke \"clamp\" (i32.const 42)) (i32.const 42)) \
        (assert_return (invoke \"blk\") (i32.const 42))";
    let n = run_wast(script).expect("typed if/block conformance passes");
    assert_eq!(n, 5);
}

#[test]
fn spec_select_and_drop() {
    // `select` picks one of two values by an i32 condition; `drop` discards the
    // top of the stack.
    let script = "(module \
        (func (export \"sel\") (param i32 i32 i32) (result i32) \
          (select (local.get 0) (local.get 1) (local.get 2))) \
        (func (export \"drop2\") (param i32 i32) (result i32) \
          (local.get 0) (local.get 1) (drop))) \
        (assert_return (invoke \"sel\" (i32.const 10) (i32.const 20) (i32.const 1)) (i32.const 10)) \
        (assert_return (invoke \"sel\" (i32.const 10) (i32.const 20) (i32.const 0)) (i32.const 20)) \
        (assert_return (invoke \"sel\" (i32.const 10) (i32.const 20) (i32.const -5)) (i32.const 10)) \
        (assert_return (invoke \"drop2\" (i32.const 7) (i32.const 9)) (i32.const 7))";
    let n = run_wast(script).expect("select/drop conformance passes");
    assert_eq!(n, 4);
}

#[test]
fn spec_multi_value_results() {
    // A function returning two values (the multi-value proposal, now standard).
    let script = "(module \
        (func (export \"pair\") (result i32 i32) (i32.const 7) (i32.const 9)) \
        (func (export \"swap\") (param i32 i32) (result i32 i32) (local.get 1) (local.get 0))) \
        (assert_return (invoke \"pair\") (i32.const 7) (i32.const 9)) \
        (assert_return (invoke \"swap\" (i32.const 1) (i32.const 2)) (i32.const 2) (i32.const 1))";
    let n = run_wast(script).expect("multi-value results conformance passes");
    assert_eq!(n, 2);
}

#[test]
fn spec_f32_operations() {
    // f32 arithmetic at single precision, NaN-propagating min/max with ±0, the
    // ordered comparisons, and abs/neg/sqrt.
    let script = "(module \
        (func (export \"add\") (param f32 f32) (result f32) (f32.add (local.get 0) (local.get 1))) \
        (func (export \"div\") (param f32 f32) (result f32) (f32.div (local.get 0) (local.get 1))) \
        (func (export \"min\") (param f32 f32) (result f32) (f32.min (local.get 0) (local.get 1))) \
        (func (export \"max\") (param f32 f32) (result f32) (f32.max (local.get 0) (local.get 1))) \
        (func (export \"sqrt\") (param f32) (result f32) (f32.sqrt (local.get 0))) \
        (func (export \"lt\") (param f32 f32) (result i32) (f32.lt (local.get 0) (local.get 1))) \
        (func (export \"copysign\") (param f32 f32) (result f32) (f32.copysign (local.get 0) (local.get 1)))) \
        (assert_return (invoke \"add\" (f32.const 0.1) (f32.const 0.2)) (f32.const 0.3)) \
        (assert_return (invoke \"div\" (f32.const 1.0) (f32.const 0.0)) (f32.const inf)) \
        (assert_return (invoke \"min\" (f32.const 0.0) (f32.const -0.0)) (f32.const -0.0)) \
        (assert_return (invoke \"max\" (f32.const 0.0) (f32.const -0.0)) (f32.const 0.0)) \
        (assert_return (invoke \"min\" (f32.const nan) (f32.const 1.0)) (f32.const nan)) \
        (assert_return (invoke \"sqrt\" (f32.const 16.0)) (f32.const 4.0)) \
        (assert_return (invoke \"lt\" (f32.const nan) (f32.const nan)) (i32.const 0)) \
        (assert_return (invoke \"copysign\" (f32.const 5.0) (f32.const -1.0)) (f32.const -5.0))";
    let n = run_wast(script).expect("f32 operations conformance passes");
    assert_eq!(n, 8);
}

#[test]
fn spec_i64_operations() {
    // i64 arithmetic/comparison/bitwise edge cases: wrapping, signed vs unsigned
    // division and comparison, rotate, and clz/ctz on 64-bit values.
    let script = "(module \
        (func (export \"mul\") (param i64 i64) (result i64) (i64.mul (local.get 0) (local.get 1))) \
        (func (export \"divu\") (param i64 i64) (result i64) (i64.div_u (local.get 0) (local.get 1))) \
        (func (export \"ltu\") (param i64 i64) (result i32) (i64.lt_u (local.get 0) (local.get 1))) \
        (func (export \"lts\") (param i64 i64) (result i32) (i64.lt_s (local.get 0) (local.get 1))) \
        (func (export \"rotl\") (param i64 i64) (result i64) (i64.rotl (local.get 0) (local.get 1))) \
        (func (export \"clz\") (param i64) (result i64) (i64.clz (local.get 0))) \
        (func (export \"shru\") (param i64 i64) (result i64) (i64.shr_u (local.get 0) (local.get 1)))) \
        (assert_return (invoke \"mul\" (i64.const 0x100000000) (i64.const 0x100000000)) (i64.const 0)) \
        (assert_return (invoke \"divu\" (i64.const -1) (i64.const 2)) (i64.const 0x7fffffffffffffff)) \
        (assert_return (invoke \"ltu\" (i64.const -1) (i64.const 1)) (i32.const 0)) \
        (assert_return (invoke \"lts\" (i64.const -1) (i64.const 1)) (i32.const 1)) \
        (assert_return (invoke \"rotl\" (i64.const 0x1) (i64.const 4)) (i64.const 0x10)) \
        (assert_return (invoke \"clz\" (i64.const 1)) (i64.const 63)) \
        (assert_return (invoke \"clz\" (i64.const 0)) (i64.const 64)) \
        (assert_return (invoke \"shru\" (i64.const -1) (i64.const 60)) (i64.const 0xf)) \
        (assert_trap (invoke \"divu\" (i64.const 1) (i64.const 0)))";
    let n = run_wast(script).expect("i64 operations conformance passes");
    assert_eq!(n, 9);
}

#[test]
fn spec_memory_grow_and_size() {
    // `memory.size` reports current pages; `memory.grow` returns the old size
    // (or -1 on failure) and makes the new bytes accessible.
    let script = "(module \
        (memory 1 3) \
        (func (export \"size\") (result i32) (memory.size)) \
        (func (export \"grow\") (param i32) (result i32) (memory.grow (local.get 0))) \
        (func (export \"st\") (param i32 i32) (i32.store (local.get 0) (local.get 1))) \
        (func (export \"ld\") (param i32) (result i32) (i32.load (local.get 0)))) \
        (assert_return (invoke \"size\") (i32.const 1)) \
        (assert_return (invoke \"grow\" (i32.const 1)) (i32.const 1)) \
        (assert_return (invoke \"size\") (i32.const 2)) \
        (invoke \"st\" (i32.const 65536) (i32.const 777)) \
        (assert_return (invoke \"ld\" (i32.const 65536)) (i32.const 777)) \
        (assert_return (invoke \"grow\" (i32.const 5)) (i32.const -1)) \
        (assert_return (invoke \"size\") (i32.const 2)) \
        (assert_trap (invoke \"ld\" (i32.const 200000)))";
    let n = run_wast(script).expect("memory.grow/size conformance passes");
    assert_eq!(n, 8);
}

#[test]
fn spec_reinterpret_and_promote_demote() {
    // Bit-preserving reinterpret round-trips and the f32<->f64 width changes.
    let script = "(module \
        (func (export \"f2i\") (param f32) (result i32) (i32.reinterpret_f32 (local.get 0))) \
        (func (export \"i2f\") (param i32) (result f32) (f32.reinterpret_i32 (local.get 0))) \
        (func (export \"d2i\") (param f64) (result i64) (i64.reinterpret_f64 (local.get 0))) \
        (func (export \"promote\") (param f32) (result f64) (f64.promote_f32 (local.get 0))) \
        (func (export \"demote\") (param f64) (result f32) (f32.demote_f64 (local.get 0)))) \
        (assert_return (invoke \"f2i\" (f32.const 1.0)) (i32.const 0x3f800000)) \
        (assert_return (invoke \"i2f\" (i32.const 0x40490fdb)) (f32.const 3.14159274)) \
        (assert_return (invoke \"d2i\" (f64.const 1.0)) (i64.const 0x3ff0000000000000)) \
        (assert_return (invoke \"promote\" (f32.const 1.5)) (f64.const 1.5)) \
        (assert_return (invoke \"demote\" (f64.const 1.5)) (f32.const 1.5)) \
        (assert_return (invoke \"f2i\" (f32.const nan)) (i32.const 0x7fc00000))";
    let n = run_wast(script).expect("reinterpret/promote/demote conformance passes");
    assert_eq!(n, 6);
}

#[test]
fn spec_br_table_and_nested_control() {
    // `br_table` indexes a label vector (clamping out-of-range to the default),
    // and `br`/`br_if` to an outer block/loop exit through nesting.
    let script = "(module \
        (func (export \"sw\") (param i32) (result i32) \
          (block $d (block $c (block $b (block $a \
            (br_table $a $b $c $d (local.get 0))) \
            (return (i32.const 10))) \
            (return (i32.const 20))) \
            (return (i32.const 30))) \
          (i32.const 99)) \
        (func (export \"sum\") (param i32) (result i32) \
          (local $i i32) (local $acc i32) \
          (block $break (loop $cont \
            (br_if $break (i32.ge_s (local.get $i) (local.get 0))) \
            (local.set $acc (i32.add (local.get $acc) (local.get $i))) \
            (local.set $i (i32.add (local.get $i) (i32.const 1))) \
            (br $cont))) \
          (local.get $acc))) \
        (assert_return (invoke \"sw\" (i32.const 0)) (i32.const 10)) \
        (assert_return (invoke \"sw\" (i32.const 1)) (i32.const 20)) \
        (assert_return (invoke \"sw\" (i32.const 2)) (i32.const 30)) \
        (assert_return (invoke \"sw\" (i32.const 3)) (i32.const 99)) \
        (assert_return (invoke \"sw\" (i32.const 7)) (i32.const 99)) \
        (assert_return (invoke \"sum\" (i32.const 5)) (i32.const 10)) \
        (assert_return (invoke \"sum\" (i32.const 10)) (i32.const 45))";
    let n = run_wast(script).expect("br_table + nested control conformance passes");
    assert_eq!(n, 7);
}

#[test]
fn spec_passive_data_init_and_drop() {
    // A passive data segment is copied into memory by `memory.init`, then
    // `data.drop` releases it so a later non-zero `memory.init` traps.
    let script = "(module \
        (memory 1) \
        (data \"\\aa\\bb\\cc\\dd\") \
        (func (export \"init\") (param i32 i32 i32) \
          (memory.init 0 (local.get 0) (local.get 1) (local.get 2))) \
        (func (export \"drop\") (data.drop 0)) \
        (func (export \"ld\") (param i32) (result i32) (i32.load8_u (local.get 0)))) \
        (invoke \"init\" (i32.const 5) (i32.const 0) (i32.const 4)) \
        (assert_return (invoke \"ld\" (i32.const 5)) (i32.const 0xaa)) \
        (assert_return (invoke \"ld\" (i32.const 8)) (i32.const 0xdd)) \
        (assert_return (invoke \"ld\" (i32.const 9)) (i32.const 0)) \
        (invoke \"drop\") \
        (assert_trap (invoke \"init\" (i32.const 0) (i32.const 0) (i32.const 1)))";
    let n = run_wast(script).expect("passive-data init/drop conformance passes");
    assert_eq!(n, 6);
}

#[test]
fn spec_bulk_memory_fill_and_copy() {
    // fill writes a byte run; copy moves a (possibly overlapping) run; both trap
    // out of bounds. `ld` reads a byte back.
    let script = "(module \
        (memory 1) \
        (func (export \"fill\") (param i32 i32 i32) \
          (memory.fill (local.get 0) (local.get 1) (local.get 2))) \
        (func (export \"copy\") (param i32 i32 i32) \
          (memory.copy (local.get 0) (local.get 1) (local.get 2))) \
        (func (export \"ld\") (param i32) (result i32) (i32.load8_u (local.get 0)))) \
        (invoke \"fill\" (i32.const 10) (i32.const 0xab) (i32.const 4)) \
        (assert_return (invoke \"ld\" (i32.const 10)) (i32.const 0xab)) \
        (assert_return (invoke \"ld\" (i32.const 13)) (i32.const 0xab)) \
        (assert_return (invoke \"ld\" (i32.const 14)) (i32.const 0)) \
        (invoke \"copy\" (i32.const 20) (i32.const 10) (i32.const 4)) \
        (assert_return (invoke \"ld\" (i32.const 22)) (i32.const 0xab)) \
        (assert_trap   (invoke \"fill\" (i32.const 65534) (i32.const 1) (i32.const 4)))";
    let n = run_wast(script).expect("bulk-memory conformance passes");
    assert_eq!(n, 7);
}

#[test]
fn spec_trunc_sat_saturates() {
    // Unlike `trunc`, `trunc_sat` never traps: NaN → 0, out-of-range → clamp.
    let script = "(module \
        (func (export \"ss\") (param f64) (result i32) (i32.trunc_sat_f64_s (local.get 0))) \
        (func (export \"su\") (param f64) (result i32) (i32.trunc_sat_f64_u (local.get 0)))) \
        (assert_return (invoke \"ss\" (f64.const 3.9)) (i32.const 3)) \
        (assert_return (invoke \"ss\" (f64.const nan)) (i32.const 0)) \
        (assert_return (invoke \"ss\" (f64.const 1e30)) (i32.const 2147483647)) \
        (assert_return (invoke \"ss\" (f64.const -1e30)) (i32.const -2147483648)) \
        (assert_return (invoke \"su\" (f64.const -1.0)) (i32.const 0)) \
        (assert_return (invoke \"su\" (f64.const 1e30)) (i32.const -1))";
    let n = run_wast(script).expect("trunc_sat conformance passes");
    assert_eq!(n, 6);
}

#[test]
fn spec_sign_extension_ops() {
    let script = "(module \
        (func (export \"e8\")  (param i32) (result i32) (i32.extend8_s (local.get 0))) \
        (func (export \"e16\") (param i32) (result i32) (i32.extend16_s (local.get 0))) \
        (func (export \"e832\")(param i64) (result i64) (i64.extend32_s (local.get 0)))) \
        (assert_return (invoke \"e8\"  (i32.const 255)) (i32.const -1)) \
        (assert_return (invoke \"e8\"  (i32.const 127)) (i32.const 127)) \
        (assert_return (invoke \"e8\"  (i32.const 128)) (i32.const -128)) \
        (assert_return (invoke \"e16\" (i32.const 65535)) (i32.const -1)) \
        (assert_return (invoke \"e16\" (i32.const 32768)) (i32.const -32768)) \
        (assert_return (invoke \"e832\"(i64.const 4294967295)) (i64.const -1))";
    let n = run_wast(script).expect("sign-extension conformance passes");
    assert_eq!(n, 6);
}

#[test]
fn spec_float_rounding_and_copysign() {
    let script = "(module \
        (func (export \"ceil\")  (param f64) (result f64) (f64.ceil (local.get 0))) \
        (func (export \"floor\") (param f64) (result f64) (f64.floor (local.get 0))) \
        (func (export \"trunc\") (param f64) (result f64) (f64.trunc (local.get 0))) \
        (func (export \"near\")  (param f64) (result f64) (f64.nearest (local.get 0))) \
        (func (export \"cs\")    (param f64) (param f64) (result f64) (f64.copysign (local.get 0) (local.get 1)))) \
        (assert_return (invoke \"ceil\"  (f64.const 2.3)) (f64.const 3)) \
        (assert_return (invoke \"floor\" (f64.const 2.7)) (f64.const 2)) \
        (assert_return (invoke \"floor\" (f64.const -2.3)) (f64.const -3)) \
        (assert_return (invoke \"trunc\" (f64.const -2.7)) (f64.const -2)) \
        (assert_return (invoke \"near\"  (f64.const 2.5)) (f64.const 2)) \
        (assert_return (invoke \"near\"  (f64.const 3.5)) (f64.const 4)) \
        (assert_return (invoke \"near\"  (f64.const -1.5)) (f64.const -2)) \
        (assert_return (invoke \"cs\"    (f64.const 3) (f64.const -1)) (f64.const -3)) \
        (assert_return (invoke \"cs\"    (f64.const -3) (f64.const 1)) (f64.const 3))";
    let n = run_wast(script).expect("rounding/copysign conformance passes");
    assert_eq!(n, 9);
}

#[test]
fn spec_convert_i64_signedness() {
    // -1 as i64 converts to -1.0 signed but 1.8446744e19 (2^64-1) unsigned.
    let script = "(module \
        (func (export \"cs\") (param i64) (result f64) (f64.convert_i64_s (local.get 0))) \
        (func (export \"cu\") (param i64) (result f64) (f64.convert_i64_u (local.get 0)))) \
        (assert_return (invoke \"cs\" (i64.const -1)) (f64.const -1)) \
        (assert_return (invoke \"cu\" (i64.const -1)) (f64.const 18446744073709551616)) \
        (assert_return (invoke \"cu\" (i64.const 0)) (f64.const 0)) \
        (assert_return (invoke \"cs\" (i64.const 1000000)) (f64.const 1000000))";
    let n = run_wast(script).expect("convert_i64 signedness passes");
    assert_eq!(n, 4);
}

#[test]
fn spec_trunc_range_traps() {
    // (No `;;` comments — `\`-continued Rust strings have no real newlines, so a
    // WAT line comment would swallow the rest of the script.)
    let script = "(module \
        (func (export \"ts\") (param f64) (result i32) (i32.trunc_f64_s (local.get 0))) \
        (func (export \"tu\") (param f64) (result i32) (i32.trunc_f64_u (local.get 0)))) \
        (assert_return (invoke \"ts\" (f64.const -3.9)) (i32.const -3)) \
        (assert_return (invoke \"ts\" (f64.const 2147483647.0)) (i32.const 2147483647)) \
        (assert_trap   (invoke \"ts\" (f64.const 2147483648.0))) \
        (assert_trap   (invoke \"ts\" (f64.const nan))) \
        (assert_return (invoke \"tu\" (f64.const 4294967295.0)) (i32.const -1)) \
        (assert_trap   (invoke \"tu\" (f64.const -1.0))) \
        (assert_trap   (invoke \"tu\" (f64.const 4294967296.0)))";
    let n = run_wast(script).expect("trunc range-trap conformance passes");
    assert_eq!(n, 7);
}

#[test]
fn spec_div_overflow_and_traps() {
    // i32.div_s(INT_MIN, -1) overflows → traps; rem_s of the same is 0 (no trap).
    let script = "(module \
        (func (export \"divs\") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1))) \
        (func (export \"rems\") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1)))) \
        (assert_trap   (invoke \"divs\" (i32.const -2147483648) (i32.const -1))) \
        (assert_return (invoke \"rems\" (i32.const -2147483648) (i32.const -1)) (i32.const 0)) \
        (assert_return (invoke \"divs\" (i32.const -2147483648) (i32.const 1)) (i32.const -2147483648)) \
        (assert_trap   (invoke \"divs\" (i32.const 1) (i32.const 0)))";
    let n = run_wast(script).expect("div overflow/trap conformance passes");
    assert_eq!(n, 4);
}

#[test]
fn spec_conformance_corpus() {
    // A spec-format `.wast` conformance corpus (WAT text modules + assertions)
    // exercising a broad slice of the engine through the harness, in the shape
    // the upstream suite uses.
    let script = "\
;; --- i32 arithmetic & comparison (cf. i32.wast) ---
(module (func (export \"add\") (param i32 i32) (result i32) (i32.add (local.get 0) (local.get 1)))
    (func (export \"sub\") (param i32 i32) (result i32) (i32.sub (local.get 0) (local.get 1)))
    (func (export \"mul\") (param i32 i32) (result i32) (i32.mul (local.get 0) (local.get 1)))
    (func (export \"divs\") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
    (func (export \"lts\") (param i32 i32) (result i32) (i32.lt_s (local.get 0) (local.get 1)))
    (func (export \"shl\") (param i32 i32) (result i32) (i32.shl (local.get 0) (local.get 1))))
(assert_return (invoke \"add\" (i32.const 1) (i32.const 1)) (i32.const 2))
(assert_return (invoke \"add\" (i32.const -1) (i32.const -1)) (i32.const -2))
(assert_return (invoke \"sub\" (i32.const 5) (i32.const 8)) (i32.const -3))
(assert_return (invoke \"mul\" (i32.const 6) (i32.const 7)) (i32.const 42))
(assert_return (invoke \"divs\" (i32.const 20) (i32.const 4)) (i32.const 5))
(assert_trap   (invoke \"divs\" (i32.const 1) (i32.const 0)))
(assert_return (invoke \"lts\" (i32.const -1) (i32.const 0)) (i32.const 1))
(assert_return (invoke \"lts\" (i32.const 0) (i32.const -1)) (i32.const 0))
(assert_return (invoke \"shl\" (i32.const 1) (i32.const 4)) (i32.const 16))
;; --- f64 arithmetic (cf. f64.wast) ---
(module (func (export \"fadd\") (param f64 f64) (result f64) (f64.add (local.get 0) (local.get 1)))
    (func (export \"fdiv\") (param f64 f64) (result f64) (f64.div (local.get 0) (local.get 1)))
    (func (export \"conv\") (param i32) (result f64) (f64.convert_i32_s (local.get 0))))
(assert_return (invoke \"fadd\" (f64.const 1.5) (f64.const 2.25)) (f64.const 3.75))
(assert_return (invoke \"fdiv\" (f64.const 7) (f64.const 2)) (f64.const 3.5))
(assert_return (invoke \"conv\" (i32.const -8)) (f64.const -8))
;; --- i64 + conversions (cf. i64.wast / conversions.wast) ---
(module (func (export \"i64add\") (param i64 i64) (result i64) (i64.add (local.get 0) (local.get 1)))
    (func (export \"ext\") (param i32) (result i64) (i64.extend_i32_s (local.get 0)))
    (func (export \"wrap\") (param i64) (result i32) (i32.wrap_i64 (local.get 0))))
(assert_return (invoke \"i64add\" (i64.const 100) (i64.const 23)) (i64.const 123))
(assert_return (invoke \"ext\" (i32.const -1)) (i64.const -1))
(assert_return (invoke \"wrap\" (i64.const 4294967297)) (i32.const 1))
;; --- malformed modules are rejected ---
(assert_invalid (module binary \"\\00\\00\\00\\00\") \"bad magic\")
(assert_invalid (module binary \"\\00\\61\\73\\6d\") \"truncated\")";
    let n = run_wast(script).expect("conformance corpus passes");
    // 9 + 3 + 3 i32/f64/i64 returns/traps + 2 invalids = 17.
    assert_eq!(n, 17, "all conformance assertions executed");
}

#[test]
fn wast_full_module_surface_conformance() {
    // A single upstream-style `.wast` exercising the whole module surface
    // together: a type + table + elem + call_indirect, a mutable global, linear
    // memory with a data segment, and control flow — driven by assertions.
    let script = "\
(module
  (type $unop (func (param i32) (result i32)))
  (table 2 funcref)
  (memory 1)
  (global $hits (mut i32) (i32.const 0))
  (data (i32.const 0) \"\\2a\\00\\00\\00\")
  (func $sq   (param $x i32) (result i32) (i32.mul (local.get $x) (local.get $x)))
  (func $negv (param $x i32) (result i32) (i32.sub (i32.const 0) (local.get $x)))
  (elem (i32.const 0) $sq $negv)
  (func (export \"apply\") (param $i i32) (param $x i32) (result i32)
(global.set $hits (i32.add (global.get $hits) (i32.const 1)))
(call_indirect (type $unop) (local.get $x) (local.get $i)))
  (func (export \"hits\")   (result i32) (global.get $hits))
  (func (export \"mem42\")  (result i32) (i32.load (i32.const 0)))
  (func (export \"clamp\")  (param $x i32) (result i32)
(if (result i32) (i32.lt_s (local.get $x) (i32.const 0))
  (then (i32.const 0)) (else (local.get $x)))))
(assert_return (invoke \"apply\" (i32.const 0) (i32.const 9))  (i32.const 81))
(assert_return (invoke \"apply\" (i32.const 1) (i32.const 9))  (i32.const -9))
(assert_return (invoke \"hits\")                               (i32.const 2))
(assert_return (invoke \"mem42\")                              (i32.const 42))
(assert_return (invoke \"clamp\" (i32.const -5))               (i32.const 0))
(assert_return (invoke \"clamp\" (i32.const 7))                (i32.const 7))";
    let n = run_wast(script).expect("full-surface conformance passes");
    assert_eq!(n, 6, "all six assertions executed");
}

#[test]
fn wast_conformance_with_control_flow() {
    // An upstream-style `.wast`: a real WAT text module with named functions,
    // loops, `if`, and inter-function calls, driven by assert_return/assert_trap
    // through the full WAT → binary → decode → validate → execute pipeline.
    let script = "\
(module
  (func $abs (export \"abs\") (param $x i32) (result i32)
(if (result i32) (i32.lt_s (local.get $x) (i32.const 0))
  (then (i32.sub (i32.const 0) (local.get $x)))
  (else (local.get $x))))
  (func $fact (export \"fact\") (param $n i32) (result i32)
(local $acc i32) (local $i i32)
(local.set $acc (i32.const 1))
(local.set $i (i32.const 1))
(block $done
  (loop $loop
    (br_if $done (i32.gt_s (local.get $i) (local.get $n)))
    (local.set $acc (i32.mul (local.get $acc) (local.get $i)))
    (local.set $i (i32.add (local.get $i) (i32.const 1)))
    (br $loop)))
(local.get $acc))
  (func $absfact (export \"absfact\") (param $x i32) (result i32)
;; fact(abs(x)) — exercises inter-function calls by name
(call $fact (call $abs (local.get $x))))
  (func $div (export \"div\") (param $a i32) (param $b i32) (result i32)
(i32.div_s (local.get $a) (local.get $b))))
(assert_return (invoke \"abs\" (i32.const -9)) (i32.const 9))
(assert_return (invoke \"abs\" (i32.const 4)) (i32.const 4))
(assert_return (invoke \"fact\" (i32.const 0)) (i32.const 1))
(assert_return (invoke \"fact\" (i32.const 5)) (i32.const 120))
(assert_return (invoke \"fact\" (i32.const 6)) (i32.const 720))
(assert_return (invoke \"absfact\" (i32.const -4)) (i32.const 24))
(assert_return (invoke \"div\" (i32.const 20) (i32.const 4)) (i32.const 5))
(assert_trap   (invoke \"div\" (i32.const 1) (i32.const 0)))";
    let n = run_wast(script).expect("control-flow .wast conformance passes");
    assert_eq!(n, 8, "all eight assertions executed");
}

#[test]
fn wast_nan_and_signed_zero_matching() {
    // A NaN-producing function: f(x) = x / x  (0/0 = NaN, n/n = 1).
    // `assert_return … (f64.const nan)` must match the NaN result, and a
    // `nan:canonical` token is accepted too. Signed-zero distinguishes by bits.
    let script = "(module \
        (func (export \"dd\") (param $x f64) (result f64) (f64.div (local.get $x) (local.get $x))) \
        (func (export \"negz\") (result f64) (f64.neg (f64.const 0.0)))) \
        (assert_return (invoke \"dd\" (f64.const 0.0)) (f64.const nan)) \
        (assert_return (invoke \"dd\" (f64.const 5.0)) (f64.const 1.0)) \
        (assert_return (invoke \"dd\" (f64.const 0.0)) (f64.const nan:canonical)) \
        (assert_return (invoke \"negz\") (f64.const -0.0))";
    let n = run_wast(script).expect("nan/signed-zero .wast passes");
    assert_eq!(n, 4);
}

#[test]
fn wast_bare_invoke_runs_in_sequence() {
    // A bare `(invoke "bump")` mutates a global between assertions; the later
    // `assert_return (invoke "get")` must observe the side effect.
    let script = "(module \
        (global $n (mut i32) (i32.const 0)) \
        (func (export \"bump\") (global.set $n (i32.add (global.get $n) (i32.const 5)))) \
        (func (export \"get\") (result i32) (global.get $n))) \
        (assert_return (invoke \"get\") (i32.const 0)) \
        (invoke \"bump\") \
        (invoke \"bump\") \
        (assert_return (invoke \"get\") (i32.const 10))";
    // 4 commands run against the one instance, in order.
    let n = run_wast(script).expect("bare-invoke sequence passes");
    assert_eq!(n, 4);
}

#[test]
fn wast_runs_a_text_module() {
    // A .wast script whose module is WAT *text* (not binary).
    let script = "(module (func (export \"sub\") (param i32 i32) (result i32) \
                  (i32.sub (local.get 0) (local.get 1))))\n\
                  (assert_return (invoke \"sub\" (i32.const 10) (i32.const 4)) (i32.const 6))\n\
                  (assert_return (invoke \"sub\" (i32.const 0) (i32.const 7)) (i32.const -7))";
    let n = run_wast(script).expect("text-module wast passes");
    assert_eq!(n, 2);
}

#[test]
fn assert_invalid_rejects_bad_modules() {
    // Bad magic.
    assert!(assert_invalid(&[0, 0, 0, 0, 1, 0, 0, 0]).is_ok());
    // Truncated.
    assert!(assert_invalid(&[0x00, 0x61]).is_ok());
    // A genuinely valid module must NOT be reported invalid.
    let add = binop_module(&[0x6a]);
    assert!(assert_invalid(&add).is_err());
}

/// A memory64 atomic access whose end overflows `u64` traps (it wrapped to
/// a small end and passed the bounds check: a panic, or a silent 0 on a
/// shared memory).
#[test]
fn memory64_atomic_end_overflow_traps() {
    for shared in ["", " shared"] {
        let script = format!(
            "(module (memory i64 1 1{shared})\n\
             (func (export \"ld\") (param i64) (result i32) (i32.atomic.load (local.get 0)))\n\
             (func (export \"ld8\") (param i64) (result i64) (i64.atomic.load (local.get 0)))\n\
             (func (export \"add\") (param i64) (result i32)\n\
               (i32.atomic.rmw.add (local.get 0) (i32.const 1)))\n\
             (func (export \"cas\") (param i64) (result i32)\n\
               (i32.atomic.rmw.cmpxchg (local.get 0) (i32.const 0) (i32.const 1)))\n\
             (func (export \"st\") (param i64) (i32.atomic.store (local.get 0) (i32.const 1)))\n\
             (func (export \"notify\") (param i64) (result i32)\n\
               (memory.atomic.notify (local.get 0) (i32.const 1)))\n\
             (func (export \"off\") (param i64) (result i32)\n\
               (i32.atomic.load offset=4 (local.get 0))))\n\
             (assert_trap (invoke \"ld\" (i64.const -4)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"ld8\" (i64.const -8)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"add\" (i64.const -4)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"cas\" (i64.const -4)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"st\" (i64.const -4)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"notify\" (i64.const -4)) \"out of bounds memory access\")\n\
             (assert_trap (invoke \"off\" (i64.const -8)) \"out of bounds memory access\")\n\
             (assert_return (invoke \"ld\" (i64.const 65532)) (i32.const 0))"
        );
        run_wast(&script).unwrap_or_else(|e| panic!("{shared}: {e}"));
    }
}

/// Hostile nesting is an error, not a native stack overflow (the encoder
/// recursed per folded level and the tree dropped recursively).
#[test]
fn deep_wat_nesting_is_an_error() {
    let deep = |n: usize, open: &str, close: &str| {
        let mut s = String::from("(module (func ");
        s.push_str(&open.repeat(n));
        s.push_str(&close.repeat(n));
        s.push_str("))");
        s
    };
    let e = wat_to_binary(&deep(1_000_000, "(block ", ")")).unwrap_err();
    assert!(e.contains("nesting too deep"), "{e}");
    let e = wat_to_binary(&"(".repeat(1_000_000)).unwrap_err();
    assert!(e.contains("nesting too deep"), "{e}");
    // Near the cap: an error or a module, never a crash.
    let _ = wat_to_binary(&deep(990, "(block ", ")"));
    // Ordinary nesting still assembles.
    assert!(wat_to_binary(&deep(60, "(block ", ")")).is_ok());
}
