//! Deterministic mutation fuzzing of the WebAssembly decoder, validator and
//! interpreter: every module of the vendored spec suite (valid and invalid
//! ones alike) is mutated with a seeded PRNG — bit flips, interesting bytes,
//! LEB128 blow-ups, insertions, deletions, truncations, splices — and fed to
//! `Module::decode_with_limits`. A mutant that still validates is
//! instantiated and its exported functions are called under a fuel budget.
//! None of it may panic (a malformed module is an `Err`, a bad run a trap).
//!
//! The run is reproducible: `KATAAN_WASM_FUZZ_SEED` picks the seed and
//! `KATAAN_WASM_FUZZ_ROUNDS` the mutants per corpus module (default 2). A
//! panicking input is written to `target/wasm-fuzz-crash.wasm`.

use kataan::WasmLimits;
use kataan::wasm_rt::{Module, Val};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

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

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|x| x == "wast") {
            out.push(p);
        }
    }
}

/// Every module binary of the vendored spec scripts, deduplicated.
fn corpus() -> Vec<Vec<u8>> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/wasm-spec");
    let mut files = Vec::new();
    collect(&base, &mut files);
    files.sort();
    let mut mods: Vec<Vec<u8>> = Vec::new();
    for f in files {
        let src = std::fs::read_to_string(&f).expect("read .wast");
        mods.extend(kataan::wasm_spec::script_modules(&src).expect("parse .wast"));
    }
    mods.sort();
    mods.dedup();
    mods
}

const INTERESTING: [u8; 10] = [0x00, 0x01, 0x0b, 0x40, 0x7f, 0x80, 0xff, 0xfc, 0xfd, 0x7b];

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
            2 if len > 0 => {
                let i = rng.below(len);
                b[i] = rng.next() as u8;
            }
            3 => {
                // An over-long / huge LEB128.
                let i = rng.below(len + 1);
                let n = 1 + rng.below(10);
                let leb: Vec<u8> = (0..n)
                    .map(|k| if k + 1 == n { 0x0f } else { 0xff })
                    .collect();
                b.splice(i..i, leb);
            }
            4 => {
                let i = rng.below(len + 1);
                b.insert(i, rng.next() as u8);
            }
            5 if len > 0 => {
                let i = rng.below(len);
                let n = 1 + rng.below((len - i).min(16));
                b.drain(i..i + n);
            }
            6 if len > 8 => {
                let n = 8 + rng.below(len - 8);
                b.truncate(n);
            }
            _ if !donor.is_empty() => {
                // Splice in a slice of another module.
                let s = rng.below(donor.len());
                let n = 1 + rng.below((donor.len() - s).min(32));
                let i = rng.below(len + 1);
                b.splice(i..i, donor[s..s + n].iter().copied());
            }
            _ => {}
        }
    }
    b
}

/// Decodes `bytes` and, if it validates, runs every exported function once.
fn exercise(bytes: &[u8], limits: &WasmLimits) {
    let Ok(m) = Module::decode_with_limits(bytes, limits) else {
        return;
    };
    let exports: Vec<u32> = m
        .exports()
        .iter()
        .filter(|e| e.kind == kataan::wasm_rt::ExternKind::Func)
        .map(|e| e.index)
        .collect();
    for idx in exports {
        let Some(ty) = m.func_type(idx) else { continue };
        let args: Vec<Val> = ty.params.iter().map(|t| Val::default_of(*t)).collect();
        let _ = m.call(idx, &args);
    }
}

#[test]
fn mutated_modules_never_panic() {
    let seed: u64 = std::env::var("KATAAN_WASM_FUZZ_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0x5eed_ca11_ab1e);
    let rounds: usize = std::env::var("KATAAN_WASM_FUZZ_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    // Small resource caps so a mutated size field cannot allocate gigabytes
    // and a mutated loop cannot spin forever.
    let limits = WasmLimits {
        max_call_depth: 200,
        fuel: Some(20_000),
        max_mem_pages: 4,
        max_table_elems: 10_000,
        max_locals: 10_000,
        multi_memory: true,
        gc: true,
        memory64: true,
    };
    let corpus = corpus();
    assert!(corpus.len() > 1000, "corpus too small: {}", corpus.len());
    let mut rng = Rng(seed | 1);
    let mut cases = 0usize;
    let mut valid = 0usize;
    for (k, m) in corpus.iter().enumerate() {
        let donor = &corpus[(k * 7919 + 13) % corpus.len()];
        let inputs = std::iter::once(m.clone())
            .chain((0..rounds).map(|_| mutate(&mut rng, m, donor)))
            .collect::<Vec<_>>();
        for input in inputs {
            cases += 1;
            if Module::decode_with_limits(&input, &limits).is_ok() {
                valid += 1;
            }
            let r = catch_unwind(AssertUnwindSafe(|| exercise(&input, &limits)));
            if r.is_err() {
                let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/wasm-fuzz-crash.wasm");
                let _ = std::fs::write(&out, &input);
                panic!(
                    "panic on case {cases} (corpus module {k}, seed {seed}); input saved to {}",
                    out.display()
                );
            }
        }
    }
    println!("wasm fuzz: {cases} inputs ({valid} valid), seed {seed}, {rounds} rounds");
}
