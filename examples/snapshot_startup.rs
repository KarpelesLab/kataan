//! Heap-snapshot startup (`ROADMAP.md` §2.3): boot an application from a
//! snapshot of its *initialized* heap instead of re-running its initialization.
//!
//! The application is split the way a snapshot boot needs it: `DEFS` (the
//! code — cheap to compile, and it fixes the function ids) and `INIT` (the
//! expensive part: building a lookup table, a parsed config, a memoized
//! closure). A cold boot runs both; a snapshot boot runs `DEFS`, then
//! restores the heap `INIT` produced. Both must then answer the same query.
//!
//! ```text
//! cargo run --release --example snapshot_startup
//! ```

use kataan::nbexec::Interp;
use kataan::parser::Parser;
use std::time::Instant;

const DEFS: &str = "
function buildIndex(n) {
    const words = new Map();
    for (let i = 0; i < n; i++) {
        const w = 'w' + ((i * 7919) % n).toString(36);
        words.set(w, (words.get(w) || 0) + i);
    }
    return words;
}
function makeApp(index) {
    const cache = new Map();
    return {
        index,
        lookup(w) {
            if (!cache.has(w)) cache.set(w, (index.get(w) || 0) % 9973);
            return cache.get(w);
        },
    };
}
";

const INIT: &str = "makeApp(buildIndex(60000))";

const QUERY: &str = "['w0', 'w1a', 'wzz', 'w3k'].map(w => app.lookup(w)).join()";

fn leak(src: &str) -> &'static kataan::ast::Program {
    Box::leak(Box::new(Parser::parse_program(src).expect("parse")))
}

fn main() {
    let defs = leak(DEFS);
    let init = leak(INIT);
    let query = leak(QUERY);

    // The bare engine, for reference.
    let t = Instant::now();
    let _ = Interp::new();
    let engine = t.elapsed();

    // Cold boot: engine + code + initialization.
    let t = Instant::now();
    let mut cold = Interp::new();
    cold.run(defs).expect("defs");
    let app = cold.run(init).expect("init");
    let cold_boot = t.elapsed();
    cold.declare_global("app", app);
    let v = cold.run(query).expect("query");
    let want = cold.display(v);

    // Take the snapshot once (what a build step would ship).
    let t = Instant::now();
    let bytes = cold.snapshot(&[app]).expect("snapshot");
    let snap_time = t.elapsed();

    // Snapshot boot: engine + code + restore.
    let t = Instant::now();
    let mut warm = Interp::new();
    warm.run(defs).expect("defs");
    let roots = warm.restore_snapshot(&bytes).expect("restore");
    let warm_boot = t.elapsed();
    warm.declare_global("app", roots[0]);
    let v = warm.run(query).expect("query");
    let got = warm.display(v);

    assert_eq!(got, want, "the snapshot boot answers like the cold one");
    println!("engine only (Interp::new) : {engine:>10.2?}");
    println!("cold boot  (defs + init)  : {cold_boot:>10.2?}");
    println!(
        "snapshot boot (defs + restore {} KiB): {warm_boot:>10.2?}",
        bytes.len() / 1024
    );
    println!("snapshot taken in         : {snap_time:>10.2?}");
    println!("query -> {got}");
}
