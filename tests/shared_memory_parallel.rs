//! `worker_threads` agents sharing memory run **in parallel** (ROADMAP §3.8 /
//! §4.5): a `SharedArrayBuffer`'s block is race-safe by construction (every
//! access is atomic, see `kataan::cell::SharedBlock`), so the threads do not
//! take turns. Driven through `kataan run` over scripts written to a
//! temporary directory.
//!
//! * a disjoint-slice sum over a shared `Int32Array` scales with workers;
//! * racing plain writes next to `Atomics` counters and a
//!   `compareExchange` lock keep exact totals;
//! * `Atomics.wait` / `notify` ping-pong between real threads;
//! * typed-array, `DataView` and wasm reads and writes of shared memory from
//!   hot (compiled) loops stay correct under `KATAAN_JIT=eager`.
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

static SEQ: AtomicU32 = AtomicU32::new(0);

/// Writes `src` to a fresh file and runs `kataan run` on it with `env`;
/// returns stdout, panicking on a non-zero exit.
fn run(src: &str, env: &[(&str, &str)]) -> String {
    let mut dir = std::env::temp_dir();
    dir.push(format!(
        "kataan-shm-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let file: PathBuf = dir.join("main.js");
    std::fs::write(&file, src).expect("write script");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kataan"));
    cmd.args(["run", file.to_str().expect("utf-8 path")])
        .current_dir(&dir)
        .env_remove("NODE_OPTIONS");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kataan");
    let _ = std::fs::remove_dir_all(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

/// The disjoint-slice sum: `workers` threads each sum their share of a
/// shared `Int32Array` (`reps` passes); prints `ms <elapsed> sum <total>`,
/// timing from the start signal (all workers parked on it) to the last
/// result.
fn sum_script(workers: usize, len: usize, reps: usize) -> String {
    format!(
        r#"
const {{ Worker }} = require('worker_threads');
const N = {workers}, LEN = {len}, REPS = {reps};
const sab = new SharedArrayBuffer(LEN * 4);
const ia = new Int32Array(sab);
for (let i = 0; i < LEN; i++) ia[i] = i & 1023;
const ctl = new Int32Array(new SharedArrayBuffer(8));
const src = `
const {{ workerData, parentPort }} = require('worker_threads');
const {{ sab, ctl, lo, hi, reps }} = workerData;
const ia = new Int32Array(sab), c = new Int32Array(ctl);
Atomics.add(c, 1, 1);
Atomics.notify(c, 1);
Atomics.wait(c, 0, 0);
let s = 0;
for (let r = 0; r < reps; r++) for (let i = lo; i < hi; i++) s += ia[i];
parentPort.postMessage(s);
`;
const results = [];
for (let w = 0; w < N; w++) {{
  const lo = Math.floor(LEN * w / N), hi = Math.floor(LEN * (w + 1) / N);
  const wk = new Worker(src, {{ eval: true, workerData: {{ sab, ctl: ctl.buffer, lo, hi, reps: REPS }} }});
  results.push(new Promise((res) => wk.once('message', res)));
}}
let r;
while ((r = Atomics.load(ctl, 1)) < N) Atomics.wait(ctl, 1, r, 50);
const t0 = Date.now();
Atomics.store(ctl, 0, 1);
Atomics.notify(ctl, 0);
Promise.all(results).then((parts) => {{
  const ms = Date.now() - t0;
  console.log('ms', ms, 'sum', parts.reduce((a, b) => a + b, 0));
}});
"#
    )
}

fn parse_sum_run(out: &str) -> (u64, u64) {
    let f: Vec<&str> = out.split_whitespace().collect();
    assert_eq!(f.len(), 4, "unexpected output {out:?}");
    (f[1].parse().expect("ms"), f[3].parse().expect("sum"))
}

/// The benchmark: the same total work split over 1, 2 and 4 workers. Each
/// split must give the exact sum; with at least four cores, four workers
/// must beat one by a wide margin (taking turns, they could not).
///
/// The splits are measured interleaved (1, 2, 4, 1, 2, 4, …), best of three
/// each, so a load swing during the measurement hits them alike. A speedup
/// under the bound is measured again, up to three attempts in all, the best
/// one counting: workers that take turns (a speedup near 1) fail every
/// attempt, a load spike on a busy machine does not recur three times.
#[test]
fn disjoint_slice_sum_scales_with_workers() {
    const LEN: usize = 1 << 20;
    // (A worker script's top-level loop runs compiled, ~1 ns an element:
    // enough repetitions that the split, not the start-up, is measured.)
    const REPS: usize = 120;
    const SPLITS: [usize; 3] = [1, 2, 4];
    const BOUND: f64 = 1.8;
    let expected: u64 = (0..LEN as u64).map(|i| i & 1023).sum::<u64>() * REPS as u64;
    let scripts = SPLITS.map(|workers| sum_script(workers, LEN, REPS));
    let measure = || {
        (0..3).fold([u64::MAX; 3], |best, _| {
            core::array::from_fn(|k| {
                let (ms, sum) = parse_sum_run(&run(&scripts[k], &[]));
                assert_eq!(sum, expected, "{} workers", SPLITS[k]);
                best[k].min(ms.max(1))
            })
        })
    };
    let speedup = |t: [u64; 3]| t[0] as f64 / t[2] as f64;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut times = measure();
    for _ in 1..3 {
        if cores < 4 || speedup(times) > BOUND {
            break;
        }
        let again = measure();
        if speedup(again) > speedup(times) {
            times = again;
        }
    }
    for (workers, ms) in SPLITS.iter().zip(times) {
        eprintln!("disjoint-slice sum, {workers} worker(s): {ms} ms");
    }
    if cores >= 4 {
        let speedup = speedup(times);
        assert!(
            speedup > BOUND,
            "4 workers only {speedup:.2}x faster than 1 ({times:?} ms)"
        );
    }
}

/// Racing plain writes on one region, `Atomics` counters on another and a
/// plain counter guarded by a `compareExchange` spin lock with
/// `wait`/`notify`: the atomic and locked totals are exact, and every
/// racily-written element holds a value some worker wrote (never a torn
/// mix — an aligned `Int32Array` element store is one word access).
#[test]
fn racing_plain_writes_and_atomic_counters_stay_exact() {
    let src = r#"
const { Worker } = require('worker_threads');
const N = 4, ITERS = 20000;
const sab = new SharedArrayBuffer(4 * 64);
const ia = new Int32Array(sab);
// [0] Atomics.add counter, [1] lock word, [2] plain counter under the lock,
// [3] Atomics.sub counter, [8..40) racing plain writes (Int32 and bytes).
const src = `
const { workerData, parentPort } = require('worker_threads');
const { sab, id, iters } = workerData;
const ia = new Int32Array(sab), u8 = new Uint8Array(sab);
const tag = (id + 1) * 0x01010101;
for (let i = 0; i < iters; i++) {
  Atomics.add(ia, 0, 1);
  Atomics.sub(ia, 3, 2);
  ia[8 + (i & 15)] = tag;
  u8[96 + (i & 31)] = id + 1;
  if ((i & 7) === 0) {
    while (Atomics.compareExchange(ia, 1, 0, 1) !== 0) Atomics.wait(ia, 1, 1);
    ia[2] = ia[2] + 1;
    Atomics.store(ia, 1, 0);
    Atomics.notify(ia, 1, 1);
  }
}
parentPort.postMessage('done');
`;
const done = [];
for (let id = 0; id < N; id++) {
  const w = new Worker(src, { eval: true, workerData: { sab, id, iters: ITERS } });
  done.push(new Promise((res) => w.once('message', res)));
}
Promise.all(done).then(() => {
  const tags = new Set([1, 2, 3, 4].map((k) => k * 0x01010101));
  let plainOk = true;
  for (let i = 8; i < 24; i++) plainOk = plainOk && tags.has(ia[i]);
  const u8 = new Uint8Array(sab);
  for (let i = 96; i < 128; i++) plainOk = plainOk && u8[i] >= 1 && u8[i] <= 4;
  console.log(Atomics.load(ia, 0), Atomics.load(ia, 3), ia[2], plainOk);
});
"#;
    for _ in 0..3 {
        assert_eq!(run(src, &[]).trim(), "80000 -160000 10000 true");
    }
}

/// `Atomics.wait` / `notify` between two real threads: a thousand
/// round trips, each side blocking until the other hands the turn over.
#[test]
fn wait_notify_ping_pong_across_threads() {
    let src = r#"
const { Worker } = require('worker_threads');
const ROUNDS = 1000;
const ia = new Int32Array(new SharedArrayBuffer(8));
const src = `
const { workerData } = require('worker_threads');
const ia = new Int32Array(workerData.sab);
for (let r = 0; r < workerData.rounds; r++) {
  while (Atomics.load(ia, 0) !== 1) Atomics.wait(ia, 0, 0);
  Atomics.add(ia, 1, 1);
  Atomics.store(ia, 0, 0);
  Atomics.notify(ia, 0);
}
`;
const w = new Worker(src, { eval: true, workerData: { sab: ia.buffer, rounds: ROUNDS } });
for (let r = 0; r < ROUNDS; r++) {
  Atomics.store(ia, 0, 1);
  Atomics.notify(ia, 0);
  while (Atomics.load(ia, 0) !== 0) Atomics.wait(ia, 0, 1);
}
w.on('exit', (c) => console.log('rounds', Atomics.load(ia, 1), 'exit', c));
"#;
    assert_eq!(run(src, &[]).trim(), "rounds 1000 exit 0");
}

/// A WAT module over an imported shared memory: an atomic add and a plain
/// load/store loop, run hot from several workers at once.
const WASM_MODULE: &str = r#"(module
    (memory (import "env" "m") 1 1 shared)
    (func (export "bump") (param i32 i32)
      (local i32)
      (block (loop
        (br_if 1 (i32.ge_u (local.get 2) (local.get 1)))
        (drop (i32.atomic.rmw.add (local.get 0) (i32.const 1)))
        (local.set 2 (i32.add (local.get 2) (i32.const 1)))
        (br 0))))
    (func (export "fill") (param i32 i32 i32)
      (local i32)
      (block (loop
        (br_if 1 (i32.ge_u (local.get 3) (local.get 1)))
        (i32.store (i32.add (local.get 0) (i32.shl (local.get 3) (i32.const 2))) (local.get 2))
        (local.set 3 (i32.add (local.get 3) (i32.const 1)))
        (br 0)))))"#;

/// Hot loops over shared memory — typed-array element reads and writes, a
/// `DataView`, and wasm atomics / stores over a shared `WebAssembly.Memory`
/// — from four workers at once, in every JIT mode: the totals are exact and
/// each worker's own slice holds what it wrote (compiled code must take the
/// race-safe path for a shared buffer, never a cached slice).
#[test]
fn hot_loops_over_shared_memory_stay_correct() {
    let bin = kataan::wasm_spec::wat_to_binary(WASM_MODULE).expect("WAT");
    let bytes = bin.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let src = format!(
        r#"
const {{ Worker }} = require('worker_threads');
const N = 4, PER = 4096, ROUNDS = 40;
const sab = new SharedArrayBuffer(4 * N * PER + 64);
const mem = new WebAssembly.Memory({{ initial: 1, maximum: 1, shared: true }});
const src = `
const {{ workerData, parentPort }} = require('worker_threads');
const {{ sab, mem, id, per, rounds, wasm }} = workerData;
const ia = new Int32Array(sab, 64 + 4 * id * per, per);
const dv = new DataView(sab);
const counter = new Int32Array(sab, 0, 16);
let ok = true;
for (let r = 0; r < rounds; r++) {{
  for (let i = 0; i < per; i++) ia[i] = ia[i] + 1;
  for (let i = 0; i < per; i++) ok = ok && ia[i] === r + 1;
  dv.setInt32(4 + 4 * id, dv.getInt32(4 + 4 * id, true) + 1, true);
  Atomics.add(counter, 0, 1);
}}
const inst = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array(wasm)), {{ env: {{ m: mem }} }});
inst.exports.bump(0, 10000);
inst.exports.fill(1024 + id * 4096, 1024, id + 7);
const view = new Int32Array(mem.buffer, 1024 + id * 4096, 1024);
for (let i = 0; i < 1024; i++) ok = ok && view[i] === id + 7;
parentPort.postMessage(ok);
`;
const done = [];
for (let id = 0; id < N; id++) {{
  const w = new Worker(src, {{ eval: true, workerData: {{ sab, mem, id, per: PER, rounds: ROUNDS, wasm: [{bytes}] }} }});
  done.push(new Promise((res) => w.once('message', res)));
}}
Promise.all(done).then((oks) => {{
  const counter = new Int32Array(sab, 0, 16);
  const dv = new DataView(sab);
  let dvs = [];
  for (let id = 0; id < N; id++) dvs.push(dv.getInt32(4 + 4 * id, true));
  console.log(oks.every((x) => x), Atomics.load(counter, 0), dvs.join(), new Int32Array(mem.buffer)[0]);
}});
"#
    );
    for jit in ["0", "eager", "default"] {
        let env: &[(&str, &str)] = if jit == "default" {
            &[]
        } else {
            &[("KATAAN_JIT", jit)]
        };
        assert_eq!(
            run(&src, env).trim(),
            "true 160 40,40,40,40 40000",
            "KATAAN_JIT={jit}"
        );
    }
}

/// Sanity check that parallel workers do not need to share memory to start
/// up quickly: four idle workers come and go well under a few seconds.
#[test]
fn workers_start_and_exit() {
    let t = Instant::now();
    let out = run(
        r#"
const { Worker } = require('worker_threads');
let n = 0;
for (let i = 0; i < 4; i++) new Worker('1', { eval: true }).on('exit', () => { if (++n === 4) console.log('all exited'); });
"#,
        &[],
    );
    assert_eq!(out.trim(), "all exited");
    assert!(t.elapsed().as_secs() < 20);
}

/// Runs `src` under `KATAAN_JIT=0`, `eager` and the default, expecting
/// `want` from each.
fn in_every_jit_mode(src: &str, want: &str) {
    for jit in ["0", "eager", "default"] {
        let env: &[(&str, &str)] = if jit == "default" {
            &[]
        } else {
            &[("KATAAN_JIT", jit)]
        };
        assert_eq!(run(src, env).trim(), want, "KATAAN_JIT={jit}");
    }
}

/// Compiled code reads and writes shared elements inline (plain aligned
/// accesses of the element's width): four workers write their own byte lane
/// of the same words from hot functions while they `Atomics.add` the other
/// half of each word, and read back their own lanes. No write may be lost
/// to another lane's store or to the compare-and-swap of an `Atomics` op on
/// the same word.
#[test]
fn inline_shared_stores_keep_neighbouring_lanes() {
    let src = r#"
const { Worker } = require('worker_threads');
const N = 4, WORDS = 2048, ROUNDS = 30;
const sab = new SharedArrayBuffer(8 * WORDS);
const src = `
const { workerData, parentPort } = require('worker_threads');
const { sab, id, words, rounds } = workerData;
const u8 = new Uint8Array(sab), i32 = new Int32Array(sab);
function lanes(u8, i32, r) {
  for (let w = 0; w < words; w++) {
    u8[w * 8 + id] = (r + id) & 255;
    Atomics.add(i32, w * 2 + 1, 1);
  }
}
function check(u8, r) {
  let ok = true;
  for (let w = 0; w < words; w++) ok = ok && u8[w * 8 + id] === ((r + id) & 255);
  return ok;
}
let ok = true;
for (let r = 0; r < rounds; r++) { lanes(u8, i32, r); ok = check(u8, r) && ok; }
parentPort.postMessage(ok);
`;
const done = [];
for (let id = 0; id < N; id++) {
  const w = new Worker(src, { eval: true, workerData: { sab, id, words: WORDS, rounds: ROUNDS } });
  done.push(new Promise((res) => w.once('message', res)));
}
Promise.all(done).then((oks) => {
  const u8 = new Uint8Array(sab), i32 = new Int32Array(sab);
  let lanes = true, counts = true;
  for (let w = 0; w < WORDS; w++) {
    for (let id = 0; id < N; id++) lanes = lanes && u8[w * 8 + id] === ((ROUNDS - 1 + id) & 255);
    counts = counts && i32[w * 2 + 1] === N * ROUNDS;
  }
  console.log(oks.every((x) => x), lanes, counts);
});
"#;
    in_every_jit_mode(src, "true true true");
}

/// Every element kind reads and writes the same over a shared buffer
/// (fixed-length, growable, a shared `WebAssembly.Memory`'s) as over an
/// unshared one from compiled code: conversions, clamping, wrap-around,
/// Float32 rounding, NaN, indices past the end, a view at an offset.
#[test]
fn shared_elements_match_unshared_in_compiled_code() {
    let src = r#"
const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array,
  Int32Array, Uint32Array, Float32Array, Float64Array];
const vals = [0, 1, -1, 127.5, 128, 255.5, 256, -129, 65535, 65536, -32769,
  2147483647, 2147483648, -2147483649, 4294967296, 0.1, -0.5, 1e20, NaN, Infinity, -Infinity];
function write(a, n) { for (let i = 0; i < n + 3; i++) a[i] = vals[i % vals.length] + (i / vals.length | 0); }
function read(a, n) { const out = []; for (let i = 0; i < n + 3; i++) out.push(a[i]); return out.join(); }
function sum(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i]; return String(s); }
const mem = new WebAssembly.Memory({ initial: 1, maximum: 2, shared: true });
let same = true;
for (let rep = 0; rep < 60; rep++) {
  for (const K of kinds) {
    const n = 64, bytes = K.BYTES_PER_ELEMENT * (n + 8), off = 8;
    const p = new K(new ArrayBuffer(bytes), off, n);
    const s = new K(new SharedArrayBuffer(bytes), off, n);
    const g = new K(new SharedArrayBuffer(bytes, { maxByteLength: bytes * 2 }), off, n);
    const m = new K(mem.buffer, off + rep * 1024, n);
    write(p, n); write(s, n); write(g, n); write(m, n);
    const want = read(p, n);
    if (read(s, n) !== want || read(g, n) !== want || read(m, n) !== want) same = false;
    if (sum(s) !== sum(p) || sum(m) !== sum(p)) same = false;
  }
}
console.log(same);
"#;
    in_every_jit_mode(src, "true");
}

/// A length-tracking view over a growable `SharedArrayBuffer` sees another
/// agent's growth at once (its length is the buffer's current byte length,
/// read afresh): `.length`, element reads and writes past the old end (from
/// hot compiled functions too), spreading, `subarray`, keys; a fixed-length
/// view keeps its length.
#[test]
fn length_tracking_views_see_another_agents_growth() {
    let src = r#"
const { Worker } = require('worker_threads');
const gsab = new SharedArrayBuffer(16, { maxByteLength: 64 });
const ctl = new Int32Array(new SharedArrayBuffer(8));
const track = new Int32Array(gsab);
const fixed = new Int32Array(gsab, 0, 4);
const tail = new Int32Array(gsab, 8);
function get(a, i) { return a[i]; }
function put(a, i, v) { a[i] = v; }
function len(a) { return a.length; }
function total(a) { let s = 0; for (let i = 0; i < a.length; i++) s += a[i] + 1; return s; }
for (let i = 0; i < 2000; i++) { get(track, i & 7); put(track, i & 3, 0); len(track); total(track); }
new Worker(`
const { workerData } = require('worker_threads');
const { gsab, ctl } = workerData;
gsab.grow(48);
new Int32Array(gsab)[10] = 42;
Atomics.store(new Int32Array(ctl), 0, 1);
Atomics.notify(new Int32Array(ctl), 0);
`, { eval: true, workerData: { gsab, ctl: ctl.buffer } });
Atomics.wait(ctl, 0, 0);
put(track, 11, 7);
console.log([gsab.byteLength, track.length, len(track), track[10], get(track, 10), get(track, 11),
  fixed.length, tail.length, tail[2], [...track].length, track.byteLength,
  track.subarray(9).length, Array.from(track.keys()).length, Object.keys(track).length,
  total(track)].join());
"#;
    in_every_jit_mode(src, "48,12,12,42,42,7,4,10,0,12,48,3,12,12,61");
}

/// Compiled code computes a length-tracking view's `.length` over a
/// growable `SharedArrayBuffer` from the buffer's current byte length, so a
/// hot loop that waits on it sees another agent's growth (with no call or
/// helper in the loop to refresh it), while fixed-length views over the
/// same buffer, and views over other shared buffers, keep reading their
/// own (inline) length. Every element kind, at an offset.
#[test]
fn compiled_tracking_length_follows_another_agents_growth() {
    let src = r#"
const { Worker } = require('worker_threads');
const gsab = new SharedArrayBuffer(16, { maxByteLength: 64 });
const track = new Int32Array(gsab);
const fixed = new Int32Array(gsab, 0, 2);
const other = new Int32Array(new SharedArrayBuffer(16, { maxByteLength: 64 }), 4);
const kinds = [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array,
  Int32Array, Uint32Array, Float32Array, Float64Array];
const all = kinds.map((K) => new K(gsab, 8));
function spin(a) { let n = 0; while (a.length === 4 && n < 2e9) n++; return [a.length, n < 2e9]; }
function lens(a, b, c) { let s = 0; for (let i = 0; i < 1000; i++) s += a.length + b.length + c.length; return s; }
function each(vs) { const out = []; for (const v of vs) out.push(v.length); return out.join(' '); }
for (let i = 0; i < 50; i++) { lens(track, fixed, other); each(all); }
const before = each(all);
new Worker(`
const { workerData } = require('worker_threads');
Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 30);
workerData.grow(40);
`, { eval: true, workerData: gsab });
const r = spin(track);
console.log([r.join(), lens(track, fixed, other), before, each(all)].join('|'));
"#;
    in_every_jit_mode(
        src,
        "10,true|15000|8 8 8 4 4 2 2 2 1|32 32 32 16 16 8 8 8 4",
    );
}
