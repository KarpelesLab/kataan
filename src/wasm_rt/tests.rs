//! Unit tests for the WebAssembly engine (carried over from the original
//! single-file runtime; they exercise the public API).

use super::decode::Reader;
use super::num::{f64_abs, f64_max, f64_min, f64_sqrt};
use super::*;
use alloc::vec;

/// `(module (func (export "add") (param i32 i32) (result i32)
///    local.get 0 local.get 1 i32.add))`
fn module_add() -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // type section: 1 type, (i32 i32) -> (i32)
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f]);
    // function section: 1 function, type 0
    m.extend([0x03, 0x02, 0x01, 0x00]);
    // export section: 1 export "add" func 0
    m.extend([0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00]);
    // code section: 1 body: 0 locals, local.get 0, local.get 1, i32.add, end
    m.extend([
        0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
    ]);
    m
}

#[test]
fn decode_and_run_add() {
    let m = Module::decode(&module_add()).expect("decode");
    let f = m.export("add").expect("export add");
    let r = m.call(f, &[Val::I32(20), Val::I32(22)]).expect("call");
    assert_eq!(r, vec![Val::I32(42)]);
    assert_eq!(
        m.call(f, &[Val::I32(-5), Val::I32(8)]).unwrap(),
        vec![Val::I32(3)]
    );
}

#[test]
fn arithmetic_and_const() {
    // (func (export "f") (result i32) i32.const 6 i32.const 7 i32.mul)
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]); // () -> i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    // body: i32.const 6, i32.const 7, i32.mul, end
    m.extend([
        0x0a, 0x09, 0x01, 0x07, 0x00, 0x41, 0x06, 0x41, 0x07, 0x6c, 0x0b,
    ]);
    let module = Module::decode(&m).unwrap();
    let f = module.export("f").unwrap();
    assert_eq!(module.call(f, &[]).unwrap(), vec![Val::I32(42)]);
}

#[test]
fn loop_countdown_sum() {
    // A hand-assembled loop computing sum(1..=n) with a local accumulator.
    //   (func (export "sum") (param i32) (result i32) (local i32)  ;; l1 = acc
    //     block
    //       loop
    //         local.get 0      ;; n
    //         i32.eqz
    //         br_if 1          ;; if n==0, exit block
    //         local.get 1
    //         local.get 0
    //         i32.add
    //         local.set 1      ;; acc += n
    //         local.get 0
    //         i32.const 1
    //         i32.sub
    //         local.set 0      ;; n -= 1
    //         br 0             ;; repeat loop
    //       end
    //     end
    //     local.get 1)
    let body: Vec<u8> = vec![
        0x01, 0x01, 0x7f, // 1 local run: 1 x i32
        0x02, 0x40, // block (empty type)
        0x03, 0x40, // loop (empty type)
        0x20, 0x00, // local.get 0
        0x45, // i32.eqz
        0x0d, 0x01, // br_if 1 (exit block)
        0x20, 0x01, 0x20, 0x00, 0x6a, 0x21, 0x01, // acc += n
        0x20, 0x00, 0x41, 0x01, 0x6b, 0x21, 0x00, // n -= 1
        0x0c, 0x00, // br 0 (repeat loop)
        0x0b, // end loop
        0x0b, // end block
        0x20, 0x01, // local.get 1 (acc)
        0x0b, // end func
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x07, 0x01, 0x03, b's', b'u', b'm', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8); // section size: count byte + size byte + body
    m.push(0x01); // 1 body
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode loop");
    let f = module.export("sum").unwrap();
    for n in [0i32, 1, 5, 10, 100] {
        assert_eq!(
            module.call(f, &[Val::I32(n)]).unwrap(),
            vec![Val::I32(n * (n + 1) / 2)],
            "sum 1..={n}"
        );
    }
}

#[test]
fn memory_store_then_load() {
    // (memory 1)
    // (func (export "f") (param i32) (result i32)
    //   i32.const 0  local.get 0  i32.store          ;; mem[0] = arg
    //   i32.const 0  i32.load                          ;; return mem[0]
    //   i32.const 4  i32.const 99  i32.store           ;; mem[4] = 99
    //   i32.const 4  i32.load  i32.add)                ;; + mem[4]
    // memarg = align(0x02 for i32) + offset(0x00)
    let body: Vec<u8> = vec![
        0x00, // 0 local runs
        0x41, 0x00, 0x20, 0x00, 0x36, 0x02, 0x00, // i32.store mem[0]=arg
        0x41, 0x00, 0x28, 0x02, 0x00, // i32.load mem[0]
        // i32.const 99 needs 2 LEB bytes (0x63 alone is -29: sign bit set).
        0x41, 0x04, 0x41, 0xe3, 0x00, 0x36, 0x02, 0x00, // i32.store mem[4]=99
        0x41, 0x04, 0x28, 0x02, 0x00, // i32.load mem[4]
        0x6a, // i32.add
        0x0b, // end
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x05, 0x03, 0x01, 0x00, 0x01]); // memory: 1 mem, min 1 page
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode mem module");
    let f = module.export("f").unwrap();
    // f(arg) = arg + 99
    assert_eq!(module.call(f, &[Val::I32(1)]).unwrap(), vec![Val::I32(100)]);
    assert_eq!(
        module.call(f, &[Val::I32(-50)]).unwrap(),
        vec![Val::I32(49)]
    );
}

#[test]
fn data_segment_and_load8() {
    // (memory 1) (data (i32.const 2) "\07\09")
    // (func (export "g") (result i32)
    //   i32.const 2 i32.load8_u  i32.const 3 i32.load8_u  i32.add)  ;; 7 + 9
    let body: Vec<u8> = vec![
        0x00, 0x41, 0x02, 0x2d, 0x00, 0x00, // i32.load8_u mem[2]
        0x41, 0x03, 0x2d, 0x00, 0x00, // i32.load8_u mem[3]
        0x6a, 0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]); // ()->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x05, 0x03, 0x01, 0x00, 0x01]); // memory min 1
    m.extend([0x07, 0x05, 0x01, 0x01, b'g', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    // data section: 1 segment, mode 0, offset (i32.const 2; end), 2 bytes 07 09
    m.extend([0x0b, 0x08, 0x01, 0x00, 0x41, 0x02, 0x0b, 0x02, 0x07, 0x09]);
    let module = Module::decode(&m).expect("decode data module");
    let g = module.export("g").unwrap();
    assert_eq!(module.call(g, &[]).unwrap(), vec![Val::I32(16)]); // 7 + 9
}

#[test]
fn mutable_global_accumulates() {
    // (global $g (mut i32) (i32.const 100))
    // (func (export "add") (param i32) (result i32)
    //   global.get 0  local.get 0  i32.add  global.set 0   ;; g += arg
    //   global.get 0)                                        ;; return g
    let body: Vec<u8> = vec![
        0x00, // 0 locals
        0x23, 0x00, 0x20, 0x00, 0x6a, 0x24, 0x00, // g = g + arg
        0x23, 0x00, // global.get 0
        0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    // global section: 1 global, i32, mutable(1), init i32.const 100, end
    m.extend([0x06, 0x07, 0x01, 0x7f, 0x01, 0x41, 0xe4, 0x00, 0x0b]);
    m.extend([0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode global module");
    let f = module.export("add").unwrap();
    // Each call starts from a fresh instance: g initialized to 100.
    assert_eq!(module.call(f, &[Val::I32(5)]).unwrap(), vec![Val::I32(105)]);
    assert_eq!(
        module.call(f, &[Val::I32(-30)]).unwrap(),
        vec![Val::I32(70)]
    );
}

#[test]
fn immutable_global_set_traps() {
    // (global i32 (i32.const 7)) immutable; func sets it -> trap.
    let body: Vec<u8> = vec![0x00, 0x41, 0x01, 0x24, 0x00, 0x41, 0x00, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x06, 0x06, 0x01, 0x7f, 0x00, 0x41, 0x07, 0x0b]); // immutable global
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    // Writing an immutable global is a validation error.
    assert_eq!(
        Module::decode(&m).err(),
        Some(WasmRtError("global is immutable"))
    );
}

#[test]
fn memory_out_of_bounds_traps() {
    // (memory 1) (func (export "h") (result i32) i32.const 100000 i32.load)
    // address 100000 is past one 64 KiB page.
    let body: Vec<u8> = vec![0x00, 0x41, 0xa0, 0x8d, 0x06, 0x28, 0x02, 0x00, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x05, 0x03, 0x01, 0x00, 0x01]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'h', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).unwrap();
    let h = module.export("h").unwrap();
    assert_eq!(
        module.call(h, &[]),
        Err(WasmRtError("out of bounds memory access"))
    );
}

#[test]
fn f64_arithmetic_and_sqrt() {
    // (func (export "f") (param f64 f64) (result f64)
    //   local.get 0  local.get 1  f64.add  f64.sqrt)   ;; sqrt(a + b)
    let body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0xa0, 0x9f, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7c, 0x7c, 0x01, 0x7c]); // (f64 f64)->f64
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode f64 module");
    let f = module.export("f").unwrap();
    // sqrt(9 + 16) = 5
    let r = module.call(f, &[Val::F64(9.0), Val::F64(16.0)]).unwrap();
    match r[..] {
        [Val::F64(v)] => assert!((v - 5.0).abs() < 1e-9, "got {v}"),
        _ => panic!("expected one f64, got {r:?}"),
    }
    // sqrt(2) ≈ 1.4142135623730951
    let r = module.call(f, &[Val::F64(2.0), Val::F64(0.0)]).unwrap();
    match r[..] {
        [Val::F64(v)] => assert!((v - core::f64::consts::SQRT_2).abs() < 1e-12, "got {v}"),
        _ => panic!("expected one f64"),
    }
}

#[test]
fn f64_const_and_compare() {
    // (func (export "lt") (param f64) (result i32)
    //   local.get 0  f64.const 3.5  f64.lt)   ;; arg < 3.5
    let mut body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x44];
    body.extend(3.5f64.to_le_bytes());
    body.extend([0x63, 0x0b]); // f64.lt, end
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7c, 0x01, 0x7f]); // (f64)->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x06, 0x01, 0x02, b'l', b't', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode compare module");
    let lt = module.export("lt").unwrap();
    assert_eq!(
        module.call(lt, &[Val::F64(2.0)]).unwrap(),
        vec![Val::I32(1)]
    );
    assert_eq!(
        module.call(lt, &[Val::F64(9.0)]).unwrap(),
        vec![Val::I32(0)]
    );
}

#[test]
fn float_helpers_match_semantics() {
    assert_eq!(f64_sqrt(144.0), 12.0);
    assert_eq!(f64_sqrt(0.0), 0.0);
    assert!(f64_sqrt(-1.0).is_nan());
    assert_eq!(f64_abs(-3.5), 3.5);
    assert_eq!(f64_min(-0.0, 0.0), -0.0);
    assert_eq!(f64_max(-0.0, 0.0), 0.0);
    assert!(f64_min(f64::NAN, 1.0).is_nan());
    assert_eq!(f64_min(2.0, 5.0), 2.0);
}

#[test]
fn call_indirect_dispatches_through_table() {
    // Two functions of type (i32,i32)->i32: add (func 0) and sub (func 1).
    // A dispatcher (func 2, type (i32,i32,i32)->i32) calls table[arg2](a,b).
    //   (table 2 funcref) (elem (i32.const 0) 0 1)
    //   func 2: local.get 0  local.get 1  local.get 2  call_indirect (type 0)
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // types: 0 = (i32 i32)->i32, 1 = (i32 i32 i32)->i32
    m.extend([
        0x01, 0x0e, 0x02, // section, size, 2 types
        0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // (i32 i32)->i32
        0x60, 0x03, 0x7f, 0x7f, 0x7f, 0x01, 0x7f, // (i32 i32 i32)->i32
    ]);
    // functions: func0:type0, func1:type0, func2:type1
    m.extend([0x03, 0x04, 0x03, 0x00, 0x00, 0x01]);
    // table: 1 table, funcref(0x70), limits min 2
    m.extend([0x04, 0x04, 0x01, 0x70, 0x00, 0x02]);
    // export "dispatch" = func 2
    m.extend([
        0x07, 0x0c, 0x01, 0x08, b'd', b'i', b's', b'p', b'a', b't', b'c', b'h', 0x00, 0x02,
    ]);
    // element segment: active table 0, offset i32.const 0, funcs [0,1]
    m.extend([0x09, 0x08, 0x01, 0x00, 0x41, 0x00, 0x0b, 0x02, 0x00, 0x01]);
    // code: 3 bodies
    let add_body = [0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b]; // a+b
    let sub_body = [0x00, 0x20, 0x00, 0x20, 0x01, 0x6b, 0x0b]; // a-b
    // dispatcher: local.get 0,1,2 ; call_indirect type 0 table 0
    let disp_body = [
        0x00, 0x20, 0x00, 0x20, 0x01, 0x20, 0x02, 0x11, 0x00, 0x00, 0x0b,
    ];
    let mut code = vec![0x0a, 0x00, 0x03]; // section id, size placeholder, 3 bodies
    for b in [&add_body[..], &sub_body[..], &disp_body[..]] {
        code.push(b.len() as u8);
        code.extend_from_slice(b);
    }
    code[1] = (code.len() - 2) as u8; // patch section size
    m.extend(code);

    let module = Module::decode(&m).expect("decode call_indirect module");
    let d = module.export("dispatch").unwrap();
    // dispatch(10, 3, 0) -> add -> 13 ; dispatch(10, 3, 1) -> sub -> 7
    assert_eq!(
        module
            .call(d, &[Val::I32(10), Val::I32(3), Val::I32(0)])
            .unwrap(),
        vec![Val::I32(13)]
    );
    assert_eq!(
        module
            .call(d, &[Val::I32(10), Val::I32(3), Val::I32(1)])
            .unwrap(),
        vec![Val::I32(7)]
    );
    // Out-of-range table index traps.
    assert_eq!(
        module.call(d, &[Val::I32(1), Val::I32(1), Val::I32(5)]),
        Err(WasmRtError("undefined element"))
    );
}

#[test]
fn instance_memory_persists_and_is_host_accessible() {
    // (memory 1)
    // (func (export "store") (param i32 i32) i32.store)   ;; mem[p0] = p1
    // (func (export "load") (param i32) (result i32) local.get 0 i32.load)
    let store_body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x36, 0x02, 0x00, 0x0b];
    let load_body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x28, 0x02, 0x00, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // types: 0 = (i32 i32)->(), 1 = (i32)->i32
    m.extend([
        0x01, 0x0b, 0x02, 0x60, 0x02, 0x7f, 0x7f, 0x00, 0x60, 0x01, 0x7f, 0x01, 0x7f,
    ]);
    m.extend([0x03, 0x03, 0x02, 0x00, 0x01]); // funcs: f0:type0, f1:type1
    m.extend([0x05, 0x03, 0x01, 0x00, 0x01]); // memory min 1
    m.extend([
        0x07, 0x10, 0x02, // exports: 2
        0x05, b's', b't', b'o', b'r', b'e', 0x00, 0x00, // "store" func0
        0x04, b'l', b'o', b'a', b'd', 0x00, 0x01, // "load" func1
    ]);
    let mut code = vec![0x0a, 0x00, 0x02];
    for b in [&store_body[..], &load_body[..]] {
        code.push(b.len() as u8);
        code.extend_from_slice(b);
    }
    code[1] = (code.len() - 2) as u8;
    m.extend(code);

    let module = Module::decode(&m).expect("decode");
    let mut inst = Instance::new(&module).expect("instantiate");

    // A WASM store is visible to a later WASM load (memory persists).
    inst.call_export("store", &[Val::I32(16), Val::I32(12345)])
        .unwrap();
    assert_eq!(
        inst.call_export("load", &[Val::I32(16)]).unwrap(),
        vec![Val::I32(12345)]
    );
    // ...and visible to the host, which reads the raw little-endian bytes.
    assert_eq!(inst.read_memory(16, 4).unwrap(), &12345i32.to_le_bytes());

    // The host writes input into memory; WASM reads it back.
    inst.write_memory(32, &999i32.to_le_bytes()).unwrap();
    assert_eq!(
        inst.call_export("load", &[Val::I32(32)]).unwrap(),
        vec![Val::I32(999)]
    );
    // Out-of-bounds host writes are rejected.
    assert!(inst.write_memory(PAGE_SIZE, &[1, 2, 3, 4]).is_err());
    assert!(inst.read_memory(PAGE_SIZE, 4).is_none());
}

/// End-to-end: compile a JS numeric function to a WASM binary with the
/// `wasm` compiler, then decode and run it with this engine — the two WASM
/// halves (JS→WASM lowering and the execution engine) meeting in the middle.
#[test]
fn runs_wasm_compiled_from_js() {
    use crate::nanbox::{NanBox, Unpacked};
    for (src, name, args, expect) in [
        (
            "function add(a, b){ return a + b; }",
            "add",
            alloc::vec![3.0, 4.0],
            7.0,
        ),
        (
            "function poly(x){ return x * x - 2 * x + 1; }",
            "poly",
            alloc::vec![5.0],
            16.0,
        ),
        (
            "function avg(a, b){ return (a + b) / 2; }",
            "avg",
            alloc::vec![3.0, 10.0],
            6.5,
        ),
    ] {
        let program = crate::parser::Parser::parse_program(src).expect("parse");
        let binary = crate::wasm::compile_module_binary(&program).expect("compile to wasm");
        let module = Module::decode(&binary).expect("decode compiled wasm");
        let mut inst = Instance::new(&module).expect("instantiate");
        // Invoke through the JS-value boundary with NanBox numbers.
        let js_args: Vec<NanBox> = args.iter().map(|a| NanBox::number(*a)).collect();
        let out = inst.call_export_js(name, &js_args).expect("call");
        assert_eq!(out.len(), 1);
        match out[0].unpack() {
            Unpacked::Number(v) => assert!((v - expect).abs() < 1e-12, "{name}: {v}"),
            _ => panic!("expected a number"),
        }
    }
}

#[test]
fn js_value_marshaling_across_the_boundary() {
    use crate::nanbox::{NanBox, Unpacked};
    // Value conversions both ways.
    assert_eq!(Val::I32(42).to_nanbox().unpack(), Unpacked::Number(42.0));
    assert_eq!(Val::F64(3.5).to_nanbox().unpack(), Unpacked::Number(3.5));
    assert_eq!(
        Val::from_nanbox(NanBox::number(7.9), ValType::I32),
        Some(Val::I32(7))
    );
    assert_eq!(
        Val::from_nanbox(NanBox::number(2.5), ValType::F64),
        Some(Val::F64(2.5))
    );
    assert_eq!(
        Val::from_nanbox(NanBox::boolean(true), ValType::I32),
        Some(Val::I32(1))
    );
    // A non-numeric JS value (null) is not coercible.
    assert_eq!(Val::from_nanbox(NanBox::null(), ValType::I32), None);

    // call_export_js: a WASM (i32,i32)->i32 add, invoked with JS numbers.
    let body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).unwrap();
    let mut inst = Instance::new(&module).unwrap();
    let out = inst
        .call_export_js("add", &[NanBox::number(20.0), NanBox::number(22.0)])
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].unpack(), Unpacked::Number(42.0));
    // A non-numeric JS argument is rejected at the boundary.
    assert!(
        inst.call_export_js("add", &[NanBox::null(), NanBox::number(1.0)])
            .is_err()
    );
    // Wrong arity is rejected.
    assert!(inst.call_export_js("add", &[NanBox::number(1.0)]).is_err());
}

#[test]
fn host_function_import_is_callable_from_wasm() {
    // (import "env" "triple" (func (type 0)))           ;; func 0 (i32)->i32
    // (func (export "run") (param i32) (result i32)
    //   local.get 0 call 0  i32.const 1 i32.add)         ;; triple(p0) + 1
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // type0 (i32)->i32
    // import section: 1 import, "env"."triple", func type 0
    m.extend([
        0x02, 0x0e, 0x01, 0x03, b'e', b'n', b'v', 0x06, b't', b'r', b'i', b'p', b'l', b'e', 0x00,
        0x00,
    ]);
    // function section: 1 defined func, type 0 (this is func index 1)
    m.extend([0x03, 0x02, 0x01, 0x00]);
    // export "run" = func 1 (the defined function)
    m.extend([0x07, 0x07, 0x01, 0x03, b'r', b'u', b'n', 0x00, 0x01]);
    // code: body of func 1: local.get 0, call 0 (import), i32.const 1, i32.add, end
    let body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x10, 0x00, 0x41, 0x01, 0x6a, 0x0b];
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);

    let module = Module::decode(&m).expect("decode import module");
    assert_eq!(module.import_names(), vec![("env", "triple")]);

    // Supply the host function (here a Rust closure; in the engine it bridges
    // to a JS function): triple(x) = x * 3.
    let host: HostFunc = alloc::boxed::Box::new(|args: &[Val]| {
        let Val::I32(x) = args[0] else {
            return Err(WasmRtError("type mismatch"));
        };
        Ok(vec![Val::I32(x.wrapping_mul(3))])
    });
    let mut inst = Instance::with_imports(&module, vec![host]).expect("instantiate");
    // run(10) = triple(10) + 1 = 31.
    assert_eq!(
        inst.call_export("run", &[Val::I32(10)]).unwrap(),
        vec![Val::I32(31)]
    );
    assert_eq!(
        inst.call_export("run", &[Val::I32(-2)]).unwrap(),
        vec![Val::I32(-5)]
    );

    // A missing import binding is rejected at instantiation.
    assert!(Instance::with_imports(&module, vec![]).is_err());
}

/// Helper: a single-result `(i32,i32)->i32` module whose body is `local.get 0
/// local.get 1 <opcode bytes>`.
fn binop_i32_module(opcode: &[u8]) -> Vec<u8> {
    let mut body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x20, 0x01];
    body.extend_from_slice(opcode);
    body.push(0x0b);
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    m
}

#[test]
fn extended_integer_ops() {
    let run = |opcode: &[u8], a: i32, b: i32| -> Val {
        let m = binop_i32_module(opcode);
        Module::decode(&m)
            .unwrap()
            .call(0, &[Val::I32(a), Val::I32(b)])
            .unwrap()[0]
    };
    // Unsigned compare: -1 (0xFFFFFFFF) is the largest u32.
    assert_eq!(run(&[0x49], -1, 1), Val::I32(0)); // lt_u: -1 < 1 ? no (huge)
    assert_eq!(run(&[0x4b], -1, 1), Val::I32(1)); // gt_u: yes
    // div_u / rem_u.
    assert_eq!(run(&[0x6e], -2, 3), Val::I32((((-2i32) as u32) / 3) as i32)); // div_u
    assert_eq!(run(&[0x70], 17, 5), Val::I32(2)); // rem_u
    assert_eq!(run(&[0x6f], -17, 5), Val::I32(-2)); // rem_s
    // shr_u vs shr_s.
    assert_eq!(
        run(&[0x76], -8, 1),
        Val::I32((((-8i32) as u32) >> 1) as i32)
    ); // shr_u
    // rotl / rotr.
    assert_eq!(
        run(&[0x77], 0x1234_5678, 8),
        Val::I32(0x1234_5678i32.rotate_left(8))
    );
    assert_eq!(
        run(&[0x78], 0x1234_5678, 4),
        Val::I32(0x1234_5678i32.rotate_right(4))
    );

    // Unary clz/ctz/popcnt via a 1-arg module.
    let unary = |opcode: u8, x: i32| -> i32 {
        let mut body: Vec<u8> = vec![0x00, 0x20, 0x00, opcode, 0x0b];
        let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
        m.extend([0x03, 0x02, 0x01, 0x00]);
        m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
        m.push(0x0a);
        m.push((body.len() + 2) as u8);
        m.push(0x01);
        m.push(body.len() as u8);
        m.append(&mut body);
        match Module::decode(&m).unwrap().call(0, &[Val::I32(x)]).unwrap()[0] {
            Val::I32(v) => v,
            _ => panic!(),
        }
    };
    assert_eq!(unary(0x67, 1), 31); // clz(1)
    assert_eq!(unary(0x68, 8), 3); // ctz(8)
    assert_eq!(unary(0x69, 0xff), 8); // popcnt(0xff)
}

#[test]
fn i64_ops_and_conversions() {
    // (func (export "f") (param i32) (result i32)
    //   local.get 0 i64.extend_i32_s   ;; i64
    //   i64.const 1000000000000 i64.add ;; + 1e12 (needs i64)
    //   i32.wrap_i64)                    ;; back to i32 (wraps)
    let mut body: Vec<u8> = vec![0x00, 0x20, 0x00, 0xac]; // local.get0; i64.extend_i32_s
    body.push(0x42); // i64.const
    // 1000000000000 = 0xE8D4A51000; LEB128 signed:
    body.extend([0x80, 0xa0, 0x94, 0xa5, 0x8d, 0x1d]);
    body.extend([0x7c, 0xa7, 0x0b]); // i64.add; i32.wrap_i64; end
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode i64 module");
    // f(5) = wrap(5 + 1e12). 1e12 mod 2^32 = 1000000000000 & 0xFFFFFFFF.
    let expect = (5i64 + 1_000_000_000_000i64) as i32;
    assert_eq!(
        module.call(0, &[Val::I32(5)]).unwrap(),
        vec![Val::I32(expect)]
    );
}

#[test]
fn br_table_computed_branch() {
    // (func (export "sw") (param i32) (result i32)
    //   (block (block (block
    //     local.get 0
    //     br_table 0 1 2 2      ;; 0->b0, 1->b1, else->b2(default)
    //   ) ;; b0 reached → return 10
    //     i32.const 10 return)
    //   ;; b1 → return 20
    //     i32.const 20 return)
    //   ;; b2/default → return 30
    //   i32.const 30 return)
    let body: Vec<u8> = vec![
        0x00, // 0 locals
        0x02, 0x40, // block (outer, depth target for default)
        0x02, 0x40, // block
        0x02, 0x40, // block (innermost)
        0x20, 0x00, // local.get 0
        0x0e, 0x02, 0x00, 0x01, 0x02, // br_table {0,1} default 2
        0x0b, // end innermost  -> falls here for index 0
        0x41, 0x0a, 0x0f, // i32.const 10; return
        0x0b, // end middle     -> index 1
        0x41, 0x14, 0x0f, // i32.const 20; return
        0x0b, // end outer      -> default
        0x41, 0x1e, 0x0f, // i32.const 30; return
        0x0b, // end func
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x06, 0x01, 0x02, b's', b'w', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode br_table module");
    assert_eq!(module.call(0, &[Val::I32(0)]).unwrap(), vec![Val::I32(10)]);
    assert_eq!(module.call(0, &[Val::I32(1)]).unwrap(), vec![Val::I32(20)]);
    assert_eq!(module.call(0, &[Val::I32(2)]).unwrap(), vec![Val::I32(30)]); // default
    assert_eq!(module.call(0, &[Val::I32(99)]).unwrap(), vec![Val::I32(30)]); // out-of-range → default
}

#[test]
fn if_else_control_flow() {
    // (func (export "abs") (param i32) (result i32)
    //   local.get 0 i32.const 0 i32.lt_s   ;; n < 0 ?
    //   if (result i32)
    //     i32.const 0 local.get 0 i32.sub   ;; -n
    //   else
    //     local.get 0                       ;; n
    //   end)
    let body: Vec<u8> = vec![
        0x00, 0x20, 0x00, 0x41, 0x00, 0x48, // n < 0
        0x04, 0x7f, // if (result i32)
        0x41, 0x00, 0x20, 0x00, 0x6b, // then: 0 - n
        0x05, // else
        0x20, 0x00, // n
        0x0b, // end if
        0x0b, // end func
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x07, 0x01, 0x03, b'a', b'b', b's', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode if/else module");
    assert_eq!(module.call(0, &[Val::I32(-7)]).unwrap(), vec![Val::I32(7)]);
    assert_eq!(module.call(0, &[Val::I32(5)]).unwrap(), vec![Val::I32(5)]);
    assert_eq!(module.call(0, &[Val::I32(0)]).unwrap(), vec![Val::I32(0)]);

    // An `if` with no else (the then-branch only runs when true).
    // (func (export "clampneg") (param i32) (result i32)
    //   local.get 0 local.get 0 i32.const 0 i32.lt_s
    //   if  drop i32.const 0  end)   ;; if n<0 { return 0 } else keep n
    // Simpler: push n; if (n<0) replace... use a local. Keep it minimal:
    // (func (export "nz") (param i32) (result i32) (local i32)
    //   local.get 0 local.set 1
    //   local.get 0 if  i32.const 1 local.set 1  end
    //   local.get 1)
    let body2: Vec<u8> = vec![
        0x01, 0x01, 0x7f, // 1 local: i32
        0x20, 0x00, 0x21, 0x01, // l1 = arg
        0x20, 0x00, // arg (cond)
        0x04, 0x40, // if (no result)
        0x41, 0x01, 0x21, 0x01, // l1 = 1
        0x0b, // end if
        0x20, 0x01, // l1
        0x0b, // end func
    ];
    let mut m2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m2.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    m2.extend([0x03, 0x02, 0x01, 0x00]);
    m2.extend([0x07, 0x06, 0x01, 0x02, b'n', b'z', 0x00, 0x00]);
    m2.push(0x0a);
    m2.push((body2.len() + 2) as u8);
    m2.push(0x01);
    m2.push(body2.len() as u8);
    m2.extend(body2);
    let module2 = Module::decode(&m2).expect("decode if-no-else module");
    assert_eq!(module2.call(0, &[Val::I32(0)]).unwrap(), vec![Val::I32(0)]); // cond false
    assert_eq!(module2.call(0, &[Val::I32(9)]).unwrap(), vec![Val::I32(1)]); // cond true
}

#[test]
fn type_validation_rejects_ill_typed_bodies() {
    // Helper: a (i32)->i32 function with the given body bytes (no trailing end).
    let module = |tail: &[u8]| -> Vec<u8> {
        let mut body = vec![0x00]; // 0 locals
        body.extend_from_slice(tail);
        body.push(0x0b);
        let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
        m.extend([0x03, 0x02, 0x01, 0x00]);
        m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
        m.push(0x0a);
        m.push((body.len() + 2) as u8);
        m.push(0x01);
        m.push(body.len() as u8);
        m.extend(body);
        m
    };
    // Well-typed: local.get 0; i32.const 1; i32.add  → i32.
    assert!(Module::decode(&module(&[0x20, 0x00, 0x41, 0x01, 0x6a])).is_ok());
    // Type mismatch: i64.const 1; i32.add (i32.add wants i32 operands).
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0x42, 0x01, 0x6a])).is_err(),
        "i32.add on an i64 operand must be rejected"
    );
    // Wrong result type: the body leaves an f64 but the function returns i32.
    // (local.get 0; f64.convert_i32_s)
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0xb7])).is_err(),
        "returning f64 from an i32 function must be rejected"
    );
    // Stack underflow: i32.add with only one operand.
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0x6a])).is_err(),
        "i32.add with one operand must be rejected"
    );
    // 0xfc trunc_sat is type-checked: i32.trunc_sat_f32_s (0xfc 0x00) wants an
    // f32 operand, so feeding it the i32 param must be rejected.
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0xfc, 0x00])).is_err(),
        "i32.trunc_sat_f32_s on an i32 operand must be rejected"
    );
    // Well-typed trunc_sat: f32.convert then trunc_sat round-trips to i32.
    // (local.get 0; f32.convert_i32_s (0xb2); i32.trunc_sat_f32_s (0xfc 0x00))
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0xb2, 0xfc, 0x00])).is_ok(),
        "f32→i32 saturating round-trip is well-typed"
    );

    // Control-flow aware: an `if (result i32)` whose then-branch yields i64.
    // local.get 0; if (result i32) { i64.const 1 } else { i32.const 0 } end
    // The then-arm leaves an i64 where the block declares i32 → rejected.
    assert!(
        Module::decode(&module(&[
            0x20, 0x00, // local.get 0 (condition)
            0x04, 0x7f, // if (result i32)
            0x42, 0x01, // i64.const 1   <-- wrong type
            0x05, // else
            0x41, 0x00, // i32.const 0
            0x0b, // end if
        ]))
        .is_err(),
        "if-result type mismatch must be rejected"
    );

    // A well-typed block: (block (result i32) i32.const 7) is accepted.
    assert!(
        Module::decode(&module(&[0x02, 0x7f, 0x41, 0x07, 0x0b])).is_ok(),
        "well-typed block must be accepted"
    );

    // After `unreachable`, the stack is polymorphic: `unreachable i32.add` is
    // valid (the add's operands come from the polymorphic stack).
    assert!(
        Module::decode(&module(&[0x00, 0x6a])).is_ok(),
        "unreachable makes the rest of the block polymorphic"
    );

    // f32 typing: `f32.add` (0x92) on i32 operands is rejected.
    // local.get 0; local.get 0; f32.add  → wrong (operands are i32).
    assert!(
        Module::decode(&module(&[0x20, 0x00, 0x20, 0x00, 0x92])).is_err(),
        "f32.add on i32 operands must be rejected"
    );
}

#[test]
fn validate_rejects_bad_cross_references() {
    // A valid baseline: (func (export "f") (result i32) i32.const 1).
    let valid = || -> Vec<u8> {
        let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]); // type ()->i32
        m.extend([0x03, 0x02, 0x01, 0x00]); // func0: type0
        m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]); // export f=func0
        m.extend([0x0a, 0x06, 0x01, 0x04, 0x00, 0x41, 0x01, 0x0b]); // code
        m
    };
    assert!(Module::decode(&valid()).is_ok(), "baseline must decode");

    // Export referencing a non-existent function index (5).
    let mut bad_export = valid();
    let n = bad_export.len();
    bad_export[n - 9] = 0x05; // the export's function index byte → 5
    assert!(
        Module::decode(&bad_export).is_err(),
        "bad export index rejected"
    );

    // Function section declaring 2 functions but only 1 code body.
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]);
    m.extend([0x03, 0x03, 0x02, 0x00, 0x00]); // 2 funcs, both type0
    m.extend([0x0a, 0x06, 0x01, 0x04, 0x00, 0x41, 0x01, 0x0b]); // only 1 body
    assert!(
        Module::decode(&m).is_err(),
        "function/code count mismatch rejected"
    );

    // A function declaring type index 9 (only 1 type exists).
    let mut m2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m2.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]);
    m2.extend([0x03, 0x02, 0x01, 0x09]); // func0: type9 (invalid)
    m2.extend([0x0a, 0x06, 0x01, 0x04, 0x00, 0x41, 0x01, 0x0b]);
    assert!(Module::decode(&m2).is_err(), "invalid type index rejected");

    // A body reading local 3 in a (i32)->i32 function (only local 0 exists).
    // body = local.get 3; end.
    let mut m3 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m3.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    m3.extend([0x03, 0x02, 0x01, 0x00]);
    m3.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m3.extend([0x0a, 0x06, 0x01, 0x04, 0x00, 0x20, 0x03, 0x0b]); // local.get 3
    assert!(Module::decode(&m3).is_err(), "out-of-range local rejected");

    // A body calling function 4 (only function 0 exists).
    let mut m4 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m4.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]);
    m4.extend([0x03, 0x02, 0x01, 0x00]);
    m4.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m4.extend([0x0a, 0x06, 0x01, 0x04, 0x00, 0x10, 0x04, 0x0b]); // call 4
    assert!(
        Module::decode(&m4).is_err(),
        "out-of-range call target rejected"
    );
}

#[test]
fn nop_and_unreachable() {
    // (func (export "f") (param i32) (result i32)
    //   nop local.get 0 nop i32.const 1 i32.add nop)   ;; nops are no-ops
    let body: Vec<u8> = vec![
        0x00, // 0 locals
        0x01, 0x20, 0x00, 0x01, 0x41, 0x01, 0x6a, 0x01, // nop; get0; nop; const1; add; nop
        0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x05, 0x01, 0x01, b'f', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode nop module");
    assert_eq!(module.call(0, &[Val::I32(41)]).unwrap(), vec![Val::I32(42)]);

    // (func (export "boom") (result i32) unreachable) — traps.
    let body2: Vec<u8> = vec![0x00, 0x00, 0x0b]; // 0 locals; unreachable; end
    let mut m2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m2.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]); // ()->i32
    m2.extend([0x03, 0x02, 0x01, 0x00]);
    m2.extend([0x07, 0x08, 0x01, 0x04, b'b', b'o', b'o', b'm', 0x00, 0x00]);
    m2.push(0x0a);
    m2.push((body2.len() + 2) as u8);
    m2.push(0x01);
    m2.push(body2.len() as u8);
    m2.extend(body2);
    let module2 = Module::decode(&m2).expect("decode unreachable module");
    assert!(module2.call(0, &[]).is_err(), "unreachable must trap");
}

#[test]
fn i64_narrow_memory_ops() {
    // (memory 1)
    // (func (export "rt") (param i64) (result i64)
    //   i32.const 0 local.get 0 i64.store32   ;; store low 32 bits at addr 0
    //   i32.const 0 i64.load32_u)             ;; reload them, zero-extended
    let body: Vec<u8> = vec![
        0x00, // 0 locals
        0x41, 0x00, 0x20, 0x00, 0x3e, 0x02,
        0x00, // i32.const 0; local.get 0; i64.store32 a=2 o=0
        0x41, 0x00, 0x35, 0x02, 0x00, // i32.const 0; i64.load32_u a=2 o=0
        0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7e, 0x01, 0x7e]); // (i64)->i64
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x05, 0x03, 0x01, 0x00, 0x01]); // memory: 1 page
    m.extend([0x07, 0x06, 0x01, 0x02, b'r', b't', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode i64 narrow mem module");
    // Storing 0x1_FFFF_FFFF and loading32_u keeps only the low 32 bits (zero-ext).
    let r = module.call(0, &[Val::I64(0x1_FFFF_FFFF)]).unwrap();
    assert_eq!(r, vec![Val::I64(0xFFFF_FFFF)]);
    // A small positive value round-trips exactly.
    assert_eq!(
        module.call(0, &[Val::I64(12345)]).unwrap(),
        vec![Val::I64(12345)]
    );
}

#[test]
fn reinterpret_and_f32_conversions() {
    // (func (export "bits") (param f64) (result i64) local.get 0 i64.reinterpret_f64)
    let body: Vec<u8> = vec![0x00, 0x20, 0x00, 0xbd, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7c, 0x01, 0x7e]); // (f64)->i64
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x08, 0x01, 0x04, b'b', b'i', b't', b's', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode reinterpret module");
    // The bit pattern of 1.0_f64 is 0x3FF0000000000000.
    let r = module.call(0, &[Val::F64(1.0)]).unwrap();
    assert_eq!(r, vec![Val::I64(0x3FF0_0000_0000_0000)]);

    // (func (export "cf") (param i32) (result f32) local.get 0 f32.convert_i32_s)
    let body2: Vec<u8> = vec![0x00, 0x20, 0x00, 0xb2, 0x0b];
    let mut m2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m2.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7d]); // (i32)->f32
    m2.extend([0x03, 0x02, 0x01, 0x00]);
    m2.extend([0x07, 0x06, 0x01, 0x02, b'c', b'f', 0x00, 0x00]);
    m2.push(0x0a);
    m2.push((body2.len() + 2) as u8);
    m2.push(0x01);
    m2.push(body2.len() as u8);
    m2.extend(body2);
    let module2 = Module::decode(&m2).expect("decode convert module");
    assert_eq!(
        module2.call(0, &[Val::I32(-42)]).unwrap(),
        vec![Val::F32(-42.0)]
    );
}

#[test]
fn select_and_conversions() {
    // (func (export "max") (param i32 i32) (result i32)
    //   local.get 0 local.get 1            ;; a, b
    //   local.get 0 local.get 1 i32.gt_s   ;; a > b
    //   select)                            ;; (a>b) ? a : b
    let body: Vec<u8> = vec![
        0x00, 0x20, 0x00, 0x20, 0x01, 0x20, 0x00, 0x20, 0x01, 0x4a, 0x1b, 0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x07, 0x07, 0x01, 0x03, b'm', b'a', b'x', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode select module");
    assert_eq!(
        module.call(0, &[Val::I32(7), Val::I32(3)]).unwrap(),
        vec![Val::I32(7)]
    );
    assert_eq!(
        module.call(0, &[Val::I32(2), Val::I32(9)]).unwrap(),
        vec![Val::I32(9)]
    );

    // (func (export "half") (param i32) (result f64)
    //   local.get 0 f64.convert_i32_s f64.const 2.0 f64.div)
    let mut body2: Vec<u8> = vec![0x00, 0x20, 0x00, 0xb7, 0x44];
    body2.extend(2.0f64.to_le_bytes());
    body2.extend([0xa3, 0x0b]); // f64.div, end
    let mut m2 = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m2.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7c]); // (i32)->f64
    m2.extend([0x03, 0x02, 0x01, 0x00]);
    m2.extend([0x07, 0x08, 0x01, 0x04, b'h', b'a', b'l', b'f', 0x00, 0x00]);
    m2.push(0x0a);
    m2.push((body2.len() + 2) as u8);
    m2.push(0x01);
    m2.push(body2.len() as u8);
    m2.extend(body2);
    let module2 = Module::decode(&m2).expect("decode convert module");
    assert_eq!(
        module2.call(0, &[Val::I32(7)]).unwrap(),
        vec![Val::F64(3.5)]
    );
}

#[test]
fn start_function_runs_at_instantiation() {
    // (global (mut i32) (i32.const 0))
    // (func $init  i32.const 111 global.set 0)     ;; func 0, the start fn
    // (func (export "get") (result i32) global.get 0)  ;; func 1
    // (start 0)
    // i32.const 111 needs 2 LEB bytes (0x6f alone is -17: sign bit set).
    let init_body: Vec<u8> = vec![0x00, 0x41, 0xef, 0x00, 0x24, 0x00, 0x0b]; // global0 = 111
    let get_body: Vec<u8> = vec![0x00, 0x23, 0x00, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // types: 0 = ()->(), 1 = ()->i32
    m.extend([0x01, 0x08, 0x02, 0x60, 0x00, 0x00, 0x60, 0x00, 0x01, 0x7f]);
    m.extend([0x03, 0x03, 0x02, 0x00, 0x01]); // func0:type0, func1:type1
    m.extend([0x06, 0x06, 0x01, 0x7f, 0x01, 0x41, 0x00, 0x0b]); // global0 = 0, mut
    m.extend([0x07, 0x07, 0x01, 0x03, b'g', b'e', b't', 0x00, 0x01]); // export "get"=func1
    m.extend([0x08, 0x01, 0x00]); // start section: func 0
    let mut code = vec![0x0a, 0x00, 0x02];
    for b in [&init_body[..], &get_body[..]] {
        code.push(b.len() as u8);
        code.extend_from_slice(b);
    }
    code[1] = (code.len() - 2) as u8;
    m.extend(code);

    let module = Module::decode(&m).expect("decode module with start");
    // `get` returns 111 immediately — the start function already ran.
    let mut inst = Instance::new(&module).expect("instantiate");
    assert_eq!(inst.call_export("get", &[]).unwrap(), vec![Val::I32(111)]);
}

#[test]
fn imported_memory_supplied_by_host() {
    // (import "env" "memory" (memory 1))
    // (func (export "get") (param i32) (result i32) local.get 0 i32.load)
    let body: Vec<u8> = vec![0x00, 0x20, 0x00, 0x28, 0x02, 0x00, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]); // (i32)->i32
    // import: "env"."memory" memory limits {min 1}
    m.extend([
        0x02, 0x0f, 0x01, 0x03, b'e', b'n', b'v', 0x06, b'm', b'e', b'm', b'o', b'r', b'y', 0x02,
        0x00, 0x01,
    ]);
    m.extend([0x03, 0x02, 0x01, 0x00]); // func 0: type 0
    m.extend([0x07, 0x07, 0x01, 0x03, b'g', b'e', b't', 0x00, 0x00]); // export "get"
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);

    let module = Module::decode(&m).expect("decode imported-memory module");
    // The host owns the memory and pre-fills it: mem[8] = 0xdead_beef_u32 LE.
    let mut host_mem = alloc::vec![0u8; PAGE_SIZE];
    host_mem[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    let mut inst =
        Instance::instantiate_full(&module, alloc::vec![], alloc::vec![], Some(host_mem))
            .expect("instantiate with imported memory");
    // The module reads the host-supplied bytes.
    assert_eq!(
        inst.call_export("get", &[Val::I32(8)]).unwrap(),
        vec![Val::I32(0x1234_5678)]
    );
    // A module importing memory must be given one.
    assert!(Instance::new(&module).is_err());
}

#[test]
fn imported_global_supplied_by_host() {
    // (import "env" "base" (global i32))   ;; global 0, imported
    // (global (mut i32) (i32.const 100))    ;; global 1, defined
    // (func (export "sum") (result i32) global.get 0 global.get 1 i32.add)
    let body: Vec<u8> = vec![0x00, 0x23, 0x00, 0x23, 0x01, 0x6a, 0x0b];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f]); // type ()->i32
    // import: "env"."base" global i32 (immutable)
    m.extend([
        0x02, 0x0d, 0x01, 0x03, b'e', b'n', b'v', 0x04, b'b', b'a', b's', b'e', 0x03, 0x7f, 0x00,
    ]);
    m.extend([0x03, 0x02, 0x01, 0x00]); // func 0: type 0
    // defined global1 = 100 (mut). i32.const 100 needs 2 LEB bytes (0x64 alone
    // is -28: the 0x40 sign bit is set).
    m.extend([0x06, 0x07, 0x01, 0x7f, 0x01, 0x41, 0xe4, 0x00, 0x0b]);
    m.extend([0x07, 0x07, 0x01, 0x03, b's', b'u', b'm', 0x00, 0x00]); // export "sum"
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);

    let module = Module::decode(&m).expect("decode imported-global module");
    // Supply the imported global value; sum = base + 100.
    let mut inst = Instance::instantiate(&module, alloc::vec![], alloc::vec![Val::I32(7)])
        .expect("instantiate with imported global");
    assert_eq!(inst.call_export("sum", &[]).unwrap(), vec![Val::I32(107)]);

    // A different supplied value flows through.
    let mut inst2 =
        Instance::instantiate(&module, alloc::vec![], alloc::vec![Val::I32(-50)]).unwrap();
    assert_eq!(inst2.call_export("sum", &[]).unwrap(), vec![Val::I32(50)]);

    // Omitting the imported global value is rejected.
    assert!(Instance::new(&module).is_err());
}

#[test]
fn instance_global_accumulates_across_calls() {
    // A mutable global persists across Instance calls (unlike Module::call,
    // which resets per invocation).
    // (global (mut i32) (i32.const 0))
    // (func (export "inc") (param i32) (result i32)
    //   global.get 0 local.get 0 i32.add global.set 0 global.get 0)
    let body: Vec<u8> = vec![
        0x00, 0x23, 0x00, 0x20, 0x00, 0x6a, 0x24, 0x00, 0x23, 0x00, 0x0b,
    ];
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    m.extend([0x03, 0x02, 0x01, 0x00]);
    m.extend([0x06, 0x06, 0x01, 0x7f, 0x01, 0x41, 0x00, 0x0b]); // mutable global = 0
    m.extend([0x07, 0x07, 0x01, 0x03, b'i', b'n', b'c', 0x00, 0x00]);
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);
    let module = Module::decode(&m).expect("decode");
    let mut inst = Instance::new(&module).expect("instantiate");
    assert_eq!(
        inst.call_export("inc", &[Val::I32(5)]).unwrap(),
        vec![Val::I32(5)]
    );
    assert_eq!(
        inst.call_export("inc", &[Val::I32(10)]).unwrap(),
        vec![Val::I32(15)]
    );
    assert_eq!(
        inst.call_export("inc", &[Val::I32(100)]).unwrap(),
        vec![Val::I32(115)]
    );
    // A fresh instance starts over.
    let mut inst2 = Instance::new(&module).unwrap();
    assert_eq!(
        inst2.call_export("inc", &[Val::I32(7)]).unwrap(),
        vec![Val::I32(7)]
    );
}

#[test]
fn leb128_signed() {
    let mut r = Reader::new(&[0x7f]); // -1
    assert_eq!(r.i32().unwrap(), -1);
    let mut r = Reader::new(&[0x80, 0x7f]); // -128
    assert_eq!(r.i32().unwrap(), -128);
    let mut r = Reader::new(&[0xe5, 0x8e, 0x26]); // 624485
    assert_eq!(r.u32().unwrap(), 624_485);
}

#[test]
fn rejects_bad_magic() {
    assert!(Module::decode(&[0, 0, 0, 0, 1, 0, 0, 0]).is_err());
}

/// WASM-7: an exported `(func (export "run") (loop (br 0)))` is an infinite
/// loop; with fuel metering it must trap with "out of fuel" instead of
/// hanging.
#[test]
fn infinite_loop_traps_out_of_fuel() {
    // (module (func (export "run") (loop (br 0))))
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x04, 0x01, 0x60, 0x00, 0x00]); // type 0: () -> ()
    m.extend([0x03, 0x02, 0x01, 0x00]); // func 0: type 0
    m.extend([0x07, 0x07, 0x01, 0x03, b'r', b'u', b'n', 0x00, 0x00]); // export "run"
    // body: 0 locals, loop (blocktype 0x40) { br 0 } end, end
    let body: Vec<u8> = vec![0x00, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b];
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);

    // A small fuel budget so the loop trips quickly.
    let limits = crate::limits::WasmLimits {
        fuel: Some(1000),
        ..Default::default()
    };
    let module = Module::decode_with_limits(&m, &limits).expect("decode");
    let f = module.export("run").expect("export run");
    let err = module.call(f, &[]).expect_err("must trap, not hang");
    assert_eq!(err.0, "out of fuel");

    // With fuel disabled the same module would loop forever, so we only
    // assert the metered path here (the unbounded path is exercised by the
    // other finite tests, which run with default `Some(..)` fuel).
}

/// WASM-9: a `block` whose blocktype is a multi-byte (≥ 0x80 signed-LEB)
/// *type index* must decode and run without desyncing the instruction stream.
/// Type index 64 encodes as the two bytes `0xc0 0x00`; reading it as a single
/// byte (the old bug) would leave `0x00` unconsumed and corrupt the stream.
#[test]
fn type_index_blocktype_no_desync() {
    // Unsigned LEB128, for section sizes / counts that exceed 127.
    fn uleb(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn section(id: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![id];
        uleb(body.len() as u32, &mut s);
        s.extend_from_slice(body);
        s
    }

    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    // Type section: 65 types, every one () -> i32. Type 0 is the function's
    // signature; type 64 is the block's type index — and 64 as a *signed*
    // LEB needs two bytes (`0xc0 0x00`), which is exactly the multi-byte
    // blocktype that used to desync the stream.
    let n_types: u32 = 65;
    let mut tbody = Vec::new();
    uleb(n_types, &mut tbody);
    for _ in 0..n_types {
        tbody.extend([0x60, 0x00, 0x01, 0x7f]); // () -> i32
    }
    m.extend(section(0x01, &tbody));
    m.extend(section(0x03, &[0x01, 0x00])); // func section: func 0 = type 0
    m.extend(section(0x07, &[0x01, 0x01, b'f', 0x00, 0x00])); // export "f" func 0
    // code body: 0 locals; block (type index 64 => 0xc0 0x00) { i32.const 42 }
    // end ; end. The block produces one i32 (matching type 64's result), the
    // function returns it. A desync here would misread the stream and corrupt
    // the result or trap.
    let body: Vec<u8> = vec![
        0x00, // 0 local runs
        0x02, 0xc0, 0x00, // block (blocktype = type index 64, 2-byte LEB)
        0x41, 0x2a, // i32.const 42
        0x0b, // end (block)
        0x0b, // end (function)
    ];
    let mut cbody = Vec::new();
    uleb(1, &mut cbody); // 1 function body
    uleb(body.len() as u32, &mut cbody);
    cbody.extend(body);
    m.extend(section(0x0a, &cbody));

    let module = Module::decode(&m).expect("decode type-index blocktype module");
    let f = module.export("f").expect("export f");
    assert_eq!(module.call(f, &[]).unwrap(), vec![Val::I32(42)]);
}

/// WASM-6: a custom low `max_call_depth` must trap a deep recursion earlier
/// than the default would. A self-recursive function with no base case
/// exhausts the depth budget and traps "call stack exhausted".
#[test]
fn custom_low_call_depth_traps_early() {
    // (module (func $f (export "rec") (call $f)))  -- unbounded recursion
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    m.extend([0x01, 0x04, 0x01, 0x60, 0x00, 0x00]); // type 0: () -> ()
    m.extend([0x03, 0x02, 0x01, 0x00]); // func 0: type 0
    m.extend([0x07, 0x07, 0x01, 0x03, b'r', b'e', b'c', 0x00, 0x00]); // export "rec"
    // body: 0 locals, call 0, end
    let body: Vec<u8> = vec![0x00, 0x10, 0x00, 0x0b];
    m.push(0x0a);
    m.push((body.len() + 2) as u8);
    m.push(0x01);
    m.push(body.len() as u8);
    m.extend(body);

    // A very low call-depth cap so the trap fires almost immediately; keep
    // fuel generous so the depth guard (not fuel) is what trips.
    let limits = crate::limits::WasmLimits {
        max_call_depth: 8,
        fuel: Some(10_000_000),
        ..Default::default()
    };
    let module = Module::decode_with_limits(&m, &limits).expect("decode");
    let f = module.export("rec").expect("export rec");
    let err = module.call(f, &[]).expect_err("must trap on depth");
    assert_eq!(err.0, "call stack exhausted");
}

/// JS Promise Integration at the store level: a host function suspends the
/// activation (twice, once through a tail call), each resume continues it
/// with the host call's results — or raises an exception at the call.
#[test]
fn suspend_and_resume_an_activation() {
    use crate::wasm_spec::wat_to_binary;
    let wat = r#"(module
        (import "m" "wait" (func $wait (param i32) (result i32)))
        (tag $e (export "e") (param i32))
        (func (export "f") (param i32) (result i32)
            (i32.add (call $wait (local.get 0)) (call $tail (i32.const 5))))
        (func $tail (param i32) (result i32) (return_call $wait (local.get 0)))
        (func (export "g") (result i32)
            (block $h (result i32)
                (try_table (catch $e $h) (drop (call $wait (i32.const 0))))
                (i32.const -1))))"#;
    let bin = wat_to_binary(wat).expect("WAT");
    let m = alloc::rc::Rc::new(Module::decode(&bin).expect("decode"));
    let mut store: Store<alloc::rc::Rc<Module>> = Store::new(crate::limits::WasmLimits::default());
    let wait = store.alloc_host_func(
        FuncType {
            params: vec![ValType::I32],
            results: vec![ValType::I32],
        },
        0,
    );
    let mut seen = Vec::new();
    let mut host = |_: usize, a: &[Val], _: &mut Store<alloc::rc::Rc<Module>>| {
        seen.push(a[0]);
        Err(WasmRtError(SUSPEND))
    };
    let inst = store
        .instantiate_reentrant(m, &[Extern::Func(wait)], &mut host)
        .expect("instantiate");
    let Some(Extern::Func(f)) = store.export(inst, "f") else {
        panic!("export f")
    };
    let Run::Suspended(s) = store
        .invoke_suspendable(f, &[Val::I32(7)], &mut host)
        .unwrap()
    else {
        panic!("not suspended")
    };
    assert_eq!(s.host_results(), &[ValType::I32]);
    let Run::Suspended(s) = store.resume(s, Ok(vec![Val::I32(30)]), &mut host).unwrap() else {
        panic!("not suspended at the tail call")
    };
    let Run::Done(r) = store.resume(s, Ok(vec![Val::I32(12)]), &mut host).unwrap() else {
        panic!("not done")
    };
    assert_eq!(r, vec![Val::I32(42)]);
    // An exception raised at the suspended call is caught by the handler
    // around it.
    let Some(Extern::Tag(tag)) = store.export(inst, "e") else {
        panic!("export e")
    };
    let exn = store.alloc_exception(tag, &[Val::I32(9)]).expect("exn");
    let Some(Extern::Func(g)) = store.export(inst, "g") else {
        panic!("export g")
    };
    let Run::Suspended(s) = store.invoke_suspendable(g, &[], &mut host).unwrap() else {
        panic!("not suspended")
    };
    let Run::Done(r) = store.resume(s, Err(exn), &mut host).unwrap() else {
        panic!("not done")
    };
    assert_eq!(r, vec![Val::I32(9)]);
    // A plain invocation cannot suspend.
    let e = store
        .invoke_reentrant(f, &[Val::I32(1)], &mut host)
        .unwrap_err();
    assert_eq!(e.0, "cannot suspend this activation");
    assert_eq!(
        seen,
        vec![Val::I32(7), Val::I32(5), Val::I32(0), Val::I32(1)]
    );
}

/// `n` functions `() -> ()`, each declaring `per` i32 locals in one group.
fn many_locals_module(n: u32, per: u32) -> Vec<u8> {
    fn leb(mut v: u32, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        leb(body.len() as u32, out);
        out.extend_from_slice(body);
    }
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    section(1, &[1, 0x60, 0, 0], &mut m);
    let mut funcs = Vec::new();
    leb(n, &mut funcs);
    funcs.extend(core::iter::repeat_n(0u8, n as usize));
    section(3, &funcs, &mut m);
    let mut body = vec![1];
    leb(per, &mut body);
    body.extend([0x7f, 0x0b]);
    let mut code = Vec::new();
    leb(n, &mut code);
    for _ in 0..n {
        leb(body.len() as u32, &mut code);
        code.extend_from_slice(&body);
    }
    section(10, &code, &mut m);
    m
}

/// Each function stays under the per-function locals limit, but their sum
/// is bounded module-wide (a few bytes declare 50,000 eagerly expanded
/// locals, so a ~1 MB module could otherwise ask for ~100 GB).
#[test]
fn module_wide_locals_budget() {
    assert!(Module::decode(&many_locals_module(4, 50_000)).is_ok());
    let e = Module::decode(&many_locals_module(200, 50_000)).unwrap_err();
    assert_eq!(e.0, "too many locals");
}
