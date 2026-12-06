//! Deterministic mutation fuzzing of the untrusted-load paths for serialized
//! artifacts (`ROADMAP.md` §2.3): compiled bytecode (`KTBC`,
//! `bytecode::deserialize_verified`) and heap snapshots (`KSNP`,
//! `Interp::restore_snapshot`).
//!
//! A corpus of real artifacts — compiled from the conformance fixtures and
//! from programs exercising generators, async code, classes and typed arrays —
//! is mutated with a seeded PRNG (bit flips, interesting bytes, 32-bit blow-ups,
//! insertions, deletions, truncations, splices). Each mutant is offered twice:
//! as is (the checksum rejects nearly all of it — the trusted fast path's
//! guard) and **re-sealed** with a correct checksum, so the decoder and the
//! structural verifier see the corrupted payload. A mutant that loads is then
//! run (bytecode, under a watchdog) or restored and poked (snapshot). None of
//! it may panic.
//!
//! Reproducible: `KATAAN_ARTIFACT_FUZZ_SEED` picks the seed and
//! `KATAAN_ARTIFACT_FUZZ_ROUNDS` the mutants per corpus artifact (default 24).
//! A panicking input is written to `target/artifact-fuzz-crash.bin`.

use kataan::artifact::{self, ByteOrder, HEADER_LEN};
use kataan::interrupt::Interrupt;
use kataan::nbexec::Interp;
use kataan::parser::Parser;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// xorshift64* — small, fast, deterministic.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

const INTERESTING: [u8; 10] = [0x00, 0x01, 0x02, 0x04, 0x0d, 0x10, 0x7f, 0x80, 0xfe, 0xff];

/// Mutates the payload of `src` (the envelope is rebuilt by the caller).
fn mutate(rng: &mut Rng, src: &[u8], donor: &[u8]) -> Vec<u8> {
    let mut b = src.to_vec();
    for _ in 0..=rng.below(3) {
        let len = b.len();
        match rng.below(8) {
            0 if len > 0 => {
                let i = rng.below(len);
                b[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                b[i] = INTERESTING[rng.below(INTERESTING.len())];
            }
            2 if len >= 4 => {
                // A count/index field blown up (or zeroed).
                let i = rng.below(len - 3);
                let v: u32 = match rng.below(4) {
                    0 => u32::MAX,
                    1 => 0,
                    2 => 0x8000_0000,
                    _ => rng.next() as u32 & 0xffff,
                };
                b[i..i + 4].copy_from_slice(&v.to_le_bytes());
            }
            3 => {
                let i = rng.below(len + 1);
                for _ in 0..=rng.below(4) {
                    b.insert(i, rng.next() as u8);
                }
            }
            4 if len > 0 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(8));
                b.drain(i..i + n);
            }
            5 if len > 0 => b.truncate(rng.below(len)),
            6 if !donor.is_empty() && len > 0 => {
                let n = 1 + rng.below(donor.len().min(16));
                let from = rng.below(donor.len() - n + 1);
                let at = rng.below(len);
                let end = (at + n).min(len);
                b.splice(at..end, donor[from..from + n].iter().copied());
            }
            _ if len > 1 => b.swap(rng.below(len), rng.below(len)),
            _ => {}
        }
    }
    b
}

/// Re-seals a mutated payload under `magic`/`version` with a valid checksum.
fn reseal(magic: &[u8; 4], bytes: &[u8], payload: Vec<u8>) -> Vec<u8> {
    let (h, _) = artifact::peek(bytes, magic).expect("corpus artifacts are well-formed");
    artifact::seal(magic, h.order, h.version, h.flags, &payload)
}

fn seed() -> u64 {
    std::env::var("KATAAN_ARTIFACT_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_a7f1_ca7e_0001)
}

fn rounds() -> usize {
    std::env::var("KATAAN_ARTIFACT_FUZZ_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(24)
}

fn crash(bytes: &[u8], what: &str) -> ! {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/target/artifact-fuzz-crash.bin"
    );
    let _ = std::fs::write(path, bytes);
    panic!("{what} panicked on a mutant (written to {path})");
}

/// Programs the bare compiler lowers (the `.ktbc` path).
const BARE: &[&str] = &[
    "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); } fib(12)",
    "var s = 0; for (var i = 0; i < 50; i++) { if (i % 3) s += i; else s -= 1; } s",
    "function f(a, b) { try { if (a > b) throw a; return b - a; } catch (e) { return e * 2; } } \
     f(1, 2) + f(5, 3)",
    "var o = { a: 1, b: [1, 2, 3] }; o.c = o.b.length; JSON.stringify(o)",
    "function mk() { var n = 0; return function () { return ++n; }; } var c = mk(); c(); c()",
    "var x = 'abc'; switch (x) { case 'a': x = 1; break; case 'abc': x = 2; break; default: x = 3; } x",
];

/// Programs only the hosted compiler lowers (generators, async, classes).
const HOSTED: &[&str] = &[
    "function* g(n) { for (let i = 0; i < n; i++) { try { yield i; } finally { n--; } } } [...g(6)]",
    "async function a(x) { const y = await x; return y * 2; } a(3)",
    "class A { #p = 1; get p() { return this.#p; } } class B extends A { constructor() { super(); } } \
     new B().p",
    "async function* ag() { yield 1; yield await Promise.resolve(2); } ag()",
    "var u = new Uint8Array(new ArrayBuffer(8)); u[3] = 7; [...u].join()",
];

fn bytecode_corpus() -> Vec<Vec<u8>> {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/conformance/");
    let mut out = Vec::new();
    for src in BARE {
        let p = Parser::parse_program(src).expect("parse");
        let protos = kataan::nbvm::compile_program(&p).expect("bare compile");
        out.push(kataan::bytecode::serialize(&protos));
        out.push(kataan::bytecode::serialize_in(
            &protos,
            ByteOrder::native().swapped(),
        ));
    }
    for src in HOSTED {
        let p = Parser::parse_program(src).expect("parse");
        let mut protos = Vec::new();
        kataan::nbvm::compile_program_into(&p, true, &mut protos).expect("hosted compile");
        out.push(kataan::bytecode::serialize(&protos));
    }
    for name in ["language.js", "vm_closures.js", "vm_classes.js"] {
        let src = std::fs::read_to_string(format!("{dir}{name}")).expect("fixture");
        let p = Parser::parse_program(&src).expect("parse");
        let mut protos = Vec::new();
        kataan::nbvm::compile_program_into(&p, true, &mut protos).expect("hosted compile");
        // A named origin too, so mutants reach the debug section's origin
        // records (new, repeated) as well as its position tables.
        name_origin(&mut protos, name);
        out.push(kataan::bytecode::serialize(&protos));
    }
    out
}

/// Gives every function of `protos` the script origin `name`.
fn name_origin(protos: &mut [kataan::nbvm::FnProto], name: &str) {
    let o = std::rc::Rc::new(kataan::nbvm::srcpos::ScriptOrigin {
        name: name.to_string(),
        line_offset: 2,
        kind: kataan::nbvm::srcpos::OriginKind::CommonJs,
        ..Default::default()
    });
    for p in protos {
        p.origin = Some(o.clone());
    }
}

/// Reads every position a loaded artifact's tables hold (a mutant's must
/// answer or decline, never panic).
fn poke_positions(protos: &[kataan::nbvm::FnProto]) {
    for p in protos {
        let _ = p.positions.decode();
        for pc in 0..p.ops.len().min(4096) + 1 {
            let _ = p.positions.lookup(pc as u32);
        }
        let _ = p.origin.as_ref().map(|o| o.name.len());
    }
}

/// The debug section (VERSION 6: each record's position table and script
/// origin, after its body) survives a round trip through both loaders, and
/// real code carries positions.
#[test]
fn position_sections_round_trip() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/conformance/");
    let src = std::fs::read_to_string(format!("{dir}language.js")).expect("fixture");
    let p = Parser::parse_program(&src).expect("parse");
    let mut protos = Vec::new();
    kataan::nbvm::compile_program_into(&p, true, &mut protos).expect("hosted compile");
    name_origin(&mut protos, "language.js");
    assert!(protos.iter().any(|p| !p.positions.decode().is_empty()));
    let bytes = kataan::bytecode::serialize(&protos);
    let eager = kataan::bytecode::deserialize_verified(&bytes).expect("eager");
    let lazy =
        kataan::bytecode::deserialize_lazy(kataan::artifact::SharedBytes::from(bytes.clone()))
            .expect("lazy");
    for loaded in [&eager, &lazy] {
        assert_eq!(loaded.len(), protos.len());
        for (a, b) in protos.iter().zip(loaded.iter()) {
            assert_eq!(a.positions.decode(), b.positions.decode());
            assert_eq!(a.origin.as_deref(), b.origin.as_deref());
        }
    }
    // The other byte order too.
    let swapped = kataan::bytecode::serialize_in(&protos, ByteOrder::native().swapped());
    let back = kataan::bytecode::deserialize_verified(&swapped).expect("swapped");
    for (a, b) in protos.iter().zip(back.iter()) {
        assert_eq!(a.positions.decode(), b.positions.decode());
    }
}

/// Every artifact the compiler makes passes the verifier (no false
/// rejections of real code), in either byte order.
#[test]
fn compiled_artifacts_always_verify() {
    for a in bytecode_corpus() {
        if let Err(e) = kataan::bytecode::deserialize_verified(&a) {
            panic!("a compiled artifact failed verification: {e:?}");
        }
    }
}

/// Runs verified bytecode on the bare VM under a watchdog (a mutant may loop).
fn run_guarded(protos: &[kataan::nbvm::FnProto]) {
    let mut realm = kataan::realm::Realm::new();
    guarded(&mut realm, |realm| {
        let _ = kataan::nbvm::run_program_capturing(realm, protos, 0, &[]);
    });
}

/// Runs `f` with `realm`'s interrupt tripped by a watchdog after ~200 ms.
fn guarded<R>(
    realm: &mut kataan::realm::Realm,
    f: impl FnOnce(&mut kataan::realm::Realm) -> R,
) -> R {
    let dog = Watchdog::arm();
    realm.interrupt = Some(dog.flag.clone());
    let r = f(realm);
    realm.interrupt = None;
    r
}

/// A thread that trips `flag` ~200 ms after arming unless dropped first.
struct Watchdog {
    flag: Interrupt,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    fn arm() -> Self {
        let flag = Interrupt::new();
        let dog = flag.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done2 = done.clone();
        let thread = std::thread::spawn(move || {
            for _ in 0..40 {
                if done2.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            dog.trip();
        });
        Watchdog {
            flag,
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn mutated_bytecode_never_panics() {
    let corpus = bytecode_corpus();
    let mut rng = Rng(seed());
    let (mut loaded, mut ran, mut tried) = (0usize, 0usize, 0usize);
    let (mut lazy_loaded, mut lazy_ran) = (0usize, 0usize);
    for (ci, art) in corpus.iter().enumerate() {
        let donor = &corpus[(ci + 1) % corpus.len()][HEADER_LEN..];
        for _ in 0..rounds() {
            let payload = mutate(&mut rng, &art[HEADER_LEN..], donor);
            let resealed = reseal(b"KTBC", art, payload.clone());
            // The raw mutant: the envelope alone must turn it away cleanly.
            let mut raw = art[..HEADER_LEN].to_vec();
            raw.extend_from_slice(&payload);
            for (bytes, may_run) in [(raw, false), (resealed, true)] {
                tried += 1;
                if std::env::var_os("KATAAN_ARTIFACT_FUZZ_TRACE").is_some() {
                    let _ = std::fs::write(
                        concat!(
                            env!("CARGO_MANIFEST_DIR"),
                            "/target/artifact-fuzz-current.bin"
                        ),
                        &bytes,
                    );
                }
                let r = catch_unwind(AssertUnwindSafe(|| {
                    kataan::bytecode::deserialize_verified(&bytes)
                }));
                let Ok(r) = r else {
                    crash(&bytes, "deserialize_verified");
                };
                if let Ok(protos) = r {
                    loaded += 1;
                    if catch_unwind(AssertUnwindSafe(|| poke_positions(&protos))).is_err() {
                        crash(&bytes, "reading positions");
                    }
                    if may_run && ran < 400 {
                        ran += 1;
                        if catch_unwind(AssertUnwindSafe(|| run_guarded(&protos))).is_err() {
                            crash(&bytes, "running verified bytecode");
                        }
                    }
                }
                // The lazy loader (`FLAG_BODY_INDEX`): headers now, each body
                // decoded and verified when it first runs.
                let shared = kataan::artifact::SharedBytes::from(bytes.clone());
                let r = catch_unwind(AssertUnwindSafe(|| {
                    kataan::bytecode::deserialize_lazy(shared)
                }));
                let Ok(r) = r else {
                    crash(&bytes, "deserialize_lazy");
                };
                if let Ok(protos) = r {
                    lazy_loaded += 1;
                    if catch_unwind(AssertUnwindSafe(|| poke_positions(&protos))).is_err() {
                        crash(&bytes, "reading lazily loaded positions");
                    }
                    if may_run && lazy_ran < 400 {
                        lazy_ran += 1;
                        if catch_unwind(AssertUnwindSafe(|| run_guarded(&protos))).is_err() {
                            crash(&bytes, "running lazily loaded bytecode");
                        }
                        // Fault in whatever did not run: every body decodes or
                        // becomes a throw.
                        let all = catch_unwind(AssertUnwindSafe(|| {
                            protos.iter().map(|p| p.ops.len()).sum::<usize>()
                        }));
                        if all.is_err() {
                            crash(&bytes, "faulting in lazy bodies");
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "bytecode fuzz: {tried} mutants, {loaded} verified, {ran} run; \
         lazy: {lazy_loaded} loaded, {lazy_ran} run"
    );
}

/// Snapshot corpus: `(program, snapshot)` — the restore target runs the same
/// program first, so function ids are meaningful.
fn snapshot_corpus() -> Vec<(&'static str, Vec<u8>)> {
    const PROGRAMS: &[&str] = &[
        "function* g() { let t = 0; try { for (;;) t += yield t; } finally { t = -1; } } \
         var it = g(); it.next(); it.next(4); it",
        "(() => { let r; const p = new Promise(x => { r = x; }); \
          async function w() { const v = await p; return v + 1; } \
          return { o: w(), r }; })()",
        "(() => { const b = new ArrayBuffer(16); return { b, u: new Uint32Array(b, 4, 2), \
          d: new DataView(b), s: new Uint8Array(b).subarray(8) }; })()",
        "(() => { const k = {}; const m = new Map([[1, 2], [k, 'x']]); const it = m.keys(); \
          it.next(); return { m, it, w: new WeakSet([k]), s: Symbol('q'), \
          f: Object.freeze([1, , 3]), re: /a+/g, d: new Date(5), n: 10n }; })()",
        "(() => { class P { #x = 1; static s = 2; get x() { return this.#x; } } \
          const p = new Proxy({ a: 1 }, {}); return { P, i: new P(), p, \
          [Symbol.for('reg')]: 1 }; })()",
        // The globals section (KSNP v6): var / let / const / class bindings, a
        // global-object property, private brands to remap.
        "var counter = 3; let names = ['a']; const cfg = { k: 1 }; \
         class K { #p = 2; get p() { return this.#p; } } globalThis.extra = new K(); \
         function bump() { return ++counter + names.length + cfg.k + extra.p; } bump",
    ];
    PROGRAMS
        .iter()
        .map(|src| {
            let mut i = Interp::new();
            let p = Box::leak(Box::new(Parser::parse_program(src).expect("parse")));
            let v = i.run(p).expect("run");
            (*src, i.snapshot(&[v]).expect("snapshot"))
        })
        .collect()
}

/// Restores `bytes` into a runtime that ran `src`, then pokes the roots:
/// display them and, for an iterator, step it.
fn restore_and_poke(src: &'static str, bytes: &[u8]) -> bool {
    let mut i = Interp::new();
    let p = Box::leak(Box::new(Parser::parse_program(src).expect("parse")));
    let _ = i.run(p);
    let Ok(roots) = i.restore_snapshot(bytes) else {
        return false;
    };
    // Restored globals must be readable through ordinary code.
    let probe = Box::leak(Box::new(
        Parser::parse_program(
            "[typeof counter, typeof names, typeof cfg, typeof extra, typeof it]",
        )
        .expect("parse"),
    ));
    let _ = i.run(probe);
    // A mutated frame may resume into a loop: bound the poking.
    let dog = Watchdog::arm();
    i.realm_mut().interrupt = Some(dog.flag.clone());
    for r in roots {
        let _ = i.display(r);
        i.with_ctx(|c| {
            if let Ok(next) = c.get(r, "next")
                && c.is_callable(next)
            {
                let _ = c.call(next, r, &[]);
            }
            for k in c.own_keys(r) {
                let _ = c.get(r, &k);
            }
        });
    }
    true
}

#[test]
fn mutated_snapshots_never_panic() {
    let corpus = snapshot_corpus();
    // The unmutated corpus restores.
    for (src, bytes) in &corpus {
        assert!(
            restore_and_poke(src, bytes),
            "a real snapshot failed to restore"
        );
    }
    let mut rng = Rng(seed() ^ 0x0bad_5eed);
    let (mut restored, mut tried) = (0usize, 0usize);
    for (ci, (src, art)) in corpus.iter().enumerate() {
        let donor = &corpus[(ci + 1) % corpus.len()].1[HEADER_LEN..];
        for _ in 0..rounds() * 2 {
            let payload = mutate(&mut rng, &art[HEADER_LEN..], donor);
            let resealed = reseal(b"KSNP", art, payload.clone());
            let mut raw = art[..HEADER_LEN].to_vec();
            raw.extend_from_slice(&payload);
            for bytes in [raw, resealed] {
                tried += 1;
                if std::env::var_os("KATAAN_ARTIFACT_FUZZ_TRACE").is_some() {
                    let _ = std::fs::write(
                        concat!(
                            env!("CARGO_MANIFEST_DIR"),
                            "/target/artifact-fuzz-current.bin"
                        ),
                        &bytes,
                    );
                }
                match catch_unwind(AssertUnwindSafe(|| restore_and_poke(src, &bytes))) {
                    Ok(true) => restored += 1,
                    Ok(false) => {}
                    Err(_) => crash(&bytes, "restore_snapshot"),
                }
            }
        }
    }
    eprintln!("snapshot fuzz: {tried} mutants, {restored} restored");
}
