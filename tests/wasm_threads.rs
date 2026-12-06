//! The threads proposal at the JS boundary: shared `WebAssembly.Memory`
//! objects whose `buffer` is a `SharedArrayBuffer`, atomic instructions
//! agreeing with JS `Atomics` on the same bytes, and `memory.atomic.wait` /
//! `notify` interoperating with `Atomics.wait` / `notify` across
//! `$262.agent` workers (the same waiter lists, keyed by the Shared Data
//! Block). The instructions themselves are gated by the vendored spec tests
//! (`tests/wasm_spec_suite.rs`, `proposals/threads/`).

use kataan::Interp;
use kataan::parser::Parser;

fn bytes_js(bin: &[u8]) -> String {
    let parts: Vec<String> = bin.iter().map(u8::to_string).collect();
    format!("new Uint8Array([{}])", parts.join(","))
}

/// Runs `src` (with the Test262 host hooks: `$262_agent_*`) with each WAT
/// module of `mods` pre-assembled into `M0`, `M1`, …; returns the completion
/// value's display string and what the program printed.
fn run(mods: &[&str], src: &str) -> (String, String) {
    let mut prelude = String::new();
    for (i, m) in mods.iter().enumerate() {
        let bin = kataan::wasm_spec::wat_to_binary(m).unwrap_or_else(|e| panic!("WAT {i}: {e}"));
        prelude.push_str(&format!("const M{i} = {};\n", bytes_js(&bin)));
    }
    let program = Parser::parse_program(&format!("{prelude}{src}")).expect("parse");
    let mut interp =
        Interp::new_with_limits(kataan::limits::Limits::default().with_test262_host_hooks());
    let v = interp
        .run(&program)
        .unwrap_or_else(|e| panic!("run: {e:?}"));
    (interp.display(v), String::from(interp.output()))
}

/// Atomic accessors over an imported shared memory.
const ATOMICS: &str = r#"(module
    (memory (import "env" "m") 1 2 shared)
    (func (export "add") (param i32 i32) (result i32)
      (i32.atomic.rmw.add (local.get 0) (local.get 1)))
    (func (export "load") (param i32) (result i32) (i32.atomic.load (local.get 0)))
    (func (export "store") (param i32 i32) (i32.atomic.store (local.get 0) (local.get 1)))
    (func (export "cas") (param i32 i32 i32) (result i32)
      (i32.atomic.rmw.cmpxchg (local.get 0) (local.get 1) (local.get 2)))
    (func (export "xchg8") (param i32 i32) (result i32)
      (i32.atomic.rmw8.xchg_u (local.get 0) (local.get 1)))
    (func (export "wait") (param i32 i32) (result i32)
      (memory.atomic.wait32 (local.get 0) (local.get 1) (i64.const -1)))
    (func (export "waitms") (param i32 i32 i32) (result i32)
      (memory.atomic.wait32 (local.get 0) (local.get 1)
        (i64.mul (i64.extend_i32_s (local.get 2)) (i64.const 1000000))))
    (func (export "notify") (param i32 i32) (result i32)
      (memory.atomic.notify (local.get 0) (local.get 1)))
    (func (export "spin") (param i32)
      (loop (br_if 0 (i32.eqz (i32.atomic.load (local.get 0))))))
    (func (export "size") (result i32) (memory.size))
    (func (export "grow") (result i32) (memory.grow (i32.const 1))))"#;

/// A module with its own (unshared) memory: atomics work, wait traps.
const UNSHARED: &str = r#"(module
    (memory 1)
    (func (export "add") (param i32 i32) (result i32)
      (i32.atomic.rmw.add (local.get 0) (local.get 1)))
    (func (export "wait") (result i32)
      (memory.atomic.wait32 (i32.const 0) (i32.const 0) (i64.const 0)))
    (func (export "notify") (result i32)
      (memory.atomic.notify (i32.const 0) (i32.const 1))))"#;

/// A module defining and exporting a shared memory.
const EXPORTS_SHARED: &str = r#"(module
    (memory (export "m") 1 1 shared)
    (func (export "put") (i32.atomic.store (i32.const 0) (i32.const 77))))"#;

const SETUP: &str = "
    const mem = new WebAssembly.Memory({ initial: 1, maximum: 2, shared: true });
    const e = new WebAssembly.Instance(new WebAssembly.Module(M0), { env: { m: mem } }).exports;
    const ta = new Int32Array(mem.buffer);
";

#[test]
fn shared_memory_buffer_is_a_frozen_shared_array_buffer() {
    let (out, _) = run(
        &[ATOMICS, EXPORTS_SHARED],
        &format!(
            "{SETUP}
            const r = [mem.buffer instanceof SharedArrayBuffer, Object.isFrozen(mem.buffer),
                       mem.buffer.byteLength, mem.buffer === mem.buffer];
            let threw = '';
            try {{ new WebAssembly.Memory({{ initial: 1, shared: true }}); }}
            catch (err) {{ threw = err.constructor.name; }}
            r.push(threw);
            const x = new WebAssembly.Instance(new WebAssembly.Module(M1), {{}}).exports;
            x.put();
            r.push(x.m.buffer instanceof SharedArrayBuffer, new Int32Array(x.m.buffer)[0]);
            // An unshared Memory does not satisfy a shared import, nor the reverse.
            let link = '';
            try {{
              new WebAssembly.Instance(new WebAssembly.Module(M0),
                {{ env: {{ m: new WebAssembly.Memory({{ initial: 1, maximum: 2 }}) }} }});
            }} catch (err) {{ link = err.constructor.name; }}
            r.push(link);
            r.join()"
        ),
    );
    assert_eq!(
        out, "true,true,65536,true,TypeError,true,77,LinkError",
        "shared memory objects"
    );
}

#[test]
fn wasm_atomics_and_js_atomics_share_the_bytes() {
    let (out, _) = run(
        &[ATOMICS],
        &format!(
            "{SETUP}
            const r = [];
            r.push(e.add(4, 5), Atomics.add(ta, 1, 3), e.load(4), ta[1]);
            r.push(e.cas(4, 8, 1), e.cas(4, 8, 2), Atomics.load(ta, 1));
            Atomics.store(ta, 2, 0x1234);
            r.push(e.xchg8(8, 0xff), ta[2].toString(16));
            e.store(12, -1);
            r.push(Atomics.load(ta, 3));
            r.join()"
        ),
    );
    assert_eq!(out, "0,5,8,8,8,1,1,52,12ff,-1");
}

#[test]
fn wait_and_notify_without_other_agents() {
    let (out, _) = run(
        &[ATOMICS, UNSHARED],
        &format!(
            "{SETUP}
            const r = [];
            // 1: not-equal; 2: timed-out (zero, then a real timeout nobody can
            // end early); notify wakes nobody.
            r.push(e.waitms(0, 1, 10), e.waitms(0, 0, 0), e.waitms(0, 0, 5), e.notify(0, 1));
            let trap = '';
            try {{ e.load(1); }} catch (err) {{ trap = err.constructor.name + ': ' + err.message; }}
            r.push(trap);
            const u = new WebAssembly.Instance(new WebAssembly.Module(M1), {{}}).exports;
            r.push(u.add(0, 2), u.add(0, 2), u.notify());
            try {{ u.wait(); }} catch (err) {{ r.push(err.message); }}
            r.join()"
        ),
    );
    assert_eq!(
        out,
        "1,2,2,0,RuntimeError: unaligned atomic,0,2,0,expected shared memory"
    );
}

#[test]
fn shared_memory_grows_in_place() {
    let (out, _) = run(
        &[ATOMICS],
        &format!(
            "{SETUP}
            const b0 = mem.buffer;
            ta[1] = 9;
            const r = [mem.grow(1), mem.buffer !== b0, mem.buffer.byteLength, e.size()];
            // The old buffer is not detached: it still views the same bytes.
            r.push(new Int32Array(b0)[1], new Int32Array(mem.buffer)[1]);
            // Wasm cannot grow past the maximum; JS gets a RangeError.
            r.push(e.grow());
            try {{ mem.grow(1); }} catch (err) {{ r.push(err.constructor.name); }}
            r.join()"
        ),
    );
    assert_eq!(out, "1,true,131072,2,9,9,-1,RangeError");
}

/// The main agent's side of an agent test: block until a report arrives.
const REPORT: &str = "
    function report() {
      let r;
      while ((r = $262_agent_getReport()) === null) $262_agent_sleep(1);
      return r;
    }
";

#[test]
fn wasm_notify_wakes_a_worker_parked_in_atomics_wait() {
    let (_, printed) = run(
        &[ATOMICS],
        &format!(
            "{SETUP}{REPORT}
            $262_agent_start(`
              $262.agent.receiveBroadcast(function (sab) {{
                const a = new Int32Array(sab);
                Atomics.add(a, 1, 1);
                $262.agent.report(Atomics.wait(a, 0, 0, 30000));
              }});
            `);
            $262_agent_broadcast(mem.buffer);
            while (e.load(4) !== 1) ;
            // The worker parks right after its check-in; notify until it is.
            let woke = 0;
            while ((woke = e.notify(0, 1)) === 0) $262_agent_sleep(1);
            console.log('woke ' + woke);
            console.log('report ' + report());
            console.log('again ' + e.notify(0, 1));"
        ),
    );
    assert_eq!(printed, "woke 1\nreport ok\nagain 0\n");
}

#[test]
fn wasm_wait_is_woken_by_a_worker_atomics_notify() {
    let (_, printed) = run(
        &[ATOMICS],
        &format!(
            "{SETUP}{REPORT}
            $262_agent_start(`
              $262.agent.receiveBroadcast(function (sab) {{
                const a = new Int32Array(sab);
                Atomics.add(a, 1, 1);
                let n;
                while ((n = Atomics.notify(a, 0, 1)) === 0) $262.agent.sleep(1);
                $262.agent.report('notified ' + n);
              }});
            `);
            $262_agent_broadcast(mem.buffer);
            while (e.load(4) !== 1) ;
            // Blocks in the pool (no timeout) until the worker's notify.
            console.log('wait ' + e.wait(0, 0));
            console.log(report());"
        ),
    );
    assert_eq!(printed, "wait 0\nnotified 1\n");
}

#[test]
fn a_wasm_spin_loop_lets_the_worker_run() {
    // The loop only performs atomic loads; the interpreter's periodic
    // scheduling point hands the baton over, so the worker's store lands.
    let (_, printed) = run(
        &[ATOMICS],
        &format!(
            "{SETUP}{REPORT}
            $262_agent_start(`
              $262.agent.receiveBroadcast(function (sab) {{
                $262.agent.sleep(5);
                Atomics.store(new Int32Array(sab), 2, 1);
                $262.agent.report('stored');
              }});
            `);
            $262_agent_broadcast(mem.buffer);
            e.spin(8);
            console.log('seen ' + Atomics.load(ta, 2));
            console.log(report());"
        ),
    );
    assert_eq!(printed, "seen 1\nstored\n");
}
