//! A shared `WebAssembly.Memory` crossing agents: `$262.agent.broadcast`
//! of the Memory itself (not its `buffer`) hands each worker a Memory of its
//! own over the same Shared Data Block, so wasm instances on two threads run
//! over one memory — atomics, `memory.atomic.wait`/`notify` and growth all
//! shared. `structuredClone` of a shared Memory does the same within an
//! agent; an unshared one is a `DataCloneError`.

use kataan::Interp;
use kataan::parser::Parser;

fn bytes_js(bin: &[u8]) -> String {
    let parts: Vec<String> = bin.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", parts.join(","))
}

/// Runs `src` with the Test262 host hooks and `M` bound to the module's
/// bytes (`MSRC` to the same expression as source text, for workers);
/// returns what it printed.
fn run(module: &str, src: &str) -> String {
    let bin = kataan::wasm_spec::wat_to_binary(module).expect("WAT");
    let bytes = bytes_js(&bin);
    let program = Parser::parse_program(&format!(
        "const MSRC = {:?};\nconst M = {bytes};\n{src}",
        bytes
    ))
    .expect("parse");
    let mut interp =
        Interp::new_with_limits(kataan::limits::Limits::default().with_test262_host_hooks());
    interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    String::from(interp.output())
}

const MODULE: &str = r#"(module
    (memory (import "env" "m") 1 4 shared)
    (func (export "add") (param i32 i32) (result i32)
      (i32.atomic.rmw.add (local.get 0) (local.get 1)))
    (func (export "load") (param i32) (result i32) (i32.atomic.load (local.get 0)))
    (func (export "store") (param i32 i32) (i32.atomic.store (local.get 0) (local.get 1)))
    (func (export "wait") (param i32 i32) (result i32)
      (memory.atomic.wait32 (local.get 0) (local.get 1) (i64.const -1)))
    (func (export "notify") (param i32 i32) (result i32)
      (memory.atomic.notify (local.get 0) (local.get 1)))
    (func (export "size") (result i32) (memory.size))
    (func (export "grow") (result i32) (memory.grow (i32.const 1))))"#;

#[test]
fn structured_clone_of_a_shared_memory_shares_its_bytes() {
    let printed = run(
        MODULE,
        "const mem = new WebAssembly.Memory({ initial: 1, maximum: 4, shared: true });
         const c = structuredClone(mem);
         console.log(c !== mem, c instanceof WebAssembly.Memory, c.buffer instanceof SharedArrayBuffer);
         const e = new WebAssembly.Instance(new WebAssembly.Module(M), { env: { m: c } }).exports;
         e.store(0, 41);
         console.log(new Int32Array(mem.buffer)[0]);
         e.grow();
         console.log(mem.buffer.byteLength / 65536, mem.grow(0));
         try { structuredClone(new WebAssembly.Memory({ initial: 1 })); console.log('cloned'); }
         catch (err) { console.log(err.name); }",
    );
    assert_eq!(printed, "true true true\n41\n2 2\nDataCloneError\n");
}

#[test]
fn wasm_on_two_agents_shares_one_memory() {
    let printed = run(
        MODULE,
        "function report() {
           let r;
           while ((r = $262_agent_getReport()) === null) $262_agent_sleep(1);
           return r;
         }
         const mem = new WebAssembly.Memory({ initial: 1, maximum: 4, shared: true });
         const e = new WebAssembly.Instance(new WebAssembly.Module(M), { env: { m: mem } }).exports;
         $262_agent_start(`
           const M = ${MSRC};
           $262.agent.receiveBroadcast(function (m) {
             const ok = m instanceof WebAssembly.Memory && m.buffer instanceof SharedArrayBuffer;
             const w = new WebAssembly.Instance(new WebAssembly.Module(M), { env: { m } }).exports;
             w.store(8, 1234);
             w.add(4, 1);
             $262.agent.report('worker ' + ok + ' ' + w.size());
             // Park in wasm until the main agent's wasm notify.
             $262.agent.report('woken ' + w.wait(0, 0));
           });
         `);
         $262_agent_broadcast(mem);
         console.log(report());
         console.log('main sees ' + e.load(8) + ' ' + e.load(4));
         let woke = 0;
         while ((woke = e.notify(0, 1)) === 0) $262_agent_sleep(1);
         console.log('notified ' + woke);
         console.log(report());",
    );
    assert_eq!(
        printed,
        "worker true 1\nmain sees 1234 1\nnotified 1\nwoken 0\n"
    );
}
