//! Parse-only microbenchmark: lexes and parses each file given on the command
//! line `N` times (default 20) and prints the best and median time per parse.
//!
//! ```text
//! cargo run --release --example parse_bench -- [-n N] [--lex] FILE...
//! ```
//!
//! `--lex` times the lexer alone (tokenizing the whole file).

use kataan::lexer::Lexer;
use kataan::parser::Parser;
use std::time::Instant;

/// The CLI's allocator, so the numbers match what `kataan run` pays.
#[cfg(feature = "pool-alloc")]
#[global_allocator]
static GLOBAL: kataan::pool_alloc::PoolAlloc = kataan::pool_alloc::PoolAlloc;

fn main() {
    let mut iters = 20usize;
    let mut lex_only = false;
    let mut files = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-n" => iters = args.next().and_then(|n| n.parse().ok()).unwrap_or(iters),
            "--lex" => lex_only = true,
            "--sizes" => {
                println!(
                    "Expr {} / Stmt {} / Token {} / Result<Expr> {}",
                    size_of::<kataan::ast::Expr>(),
                    size_of::<kataan::ast::Stmt>(),
                    size_of::<kataan::lexer::Token>(),
                    size_of::<kataan::error::Result<kataan::ast::Expr>>()
                );
                return;
            }
            _ => files.push(a),
        }
    }
    if files.is_empty() {
        eprintln!("usage: parse_bench [-n N] [--lex] FILE...");
        std::process::exit(2);
    }
    let sources: Vec<(String, String)> = files
        .iter()
        .map(|f| {
            let s = std::fs::read_to_string(f).unwrap_or_else(|e| panic!("{f}: {e}"));
            (f.clone(), s)
        })
        .collect();
    let bytes: usize = sources.iter().map(|(_, s)| s.len()).sum();
    let mut times = Vec::with_capacity(iters);
    let mut items = 0usize;
    for _ in 0..iters {
        let t = Instant::now();
        for (name, src) in &sources {
            if lex_only {
                let toks = Lexer::new(src)
                    .tokenize()
                    .unwrap_or_else(|e| panic!("{name}: {e:?}"));
                items += toks.len();
            } else {
                let prog = Parser::parse_program(src).unwrap_or_else(|e| panic!("{name}: {e:?}"));
                items += prog.body.len();
            }
        }
        times.push(t.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "{} {} bytes x{iters}: best {:.3} ms, median {:.3} ms ({} items)",
        if lex_only { "lex" } else { "parse" },
        bytes,
        times[0],
        times[times.len() / 2],
        items / iters
    );
}
