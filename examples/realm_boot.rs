//! Realm boot from a template (`ROADMAP.md` §2.3): how long a new
//! interpreter takes built afresh (`install_globals`) versus copied from this
//! thread's pristine template.
//!
//! ```text
//! cargo run --release --example realm_boot
//! ```

use kataan::nbexec::Interp;
use kataan::nbexec::realm_boot::{BootPolicy, set_thread_boot_policy, template_boots};
use std::time::{Duration, Instant};

/// The best per-iteration time of `rounds` batches of `n` boots.
fn best(n: u32, rounds: u32, keep: &mut Vec<Interp>) -> (Duration, Duration) {
    let (mut new_best, mut drop_best) = (Duration::MAX, Duration::MAX);
    for _ in 0..rounds {
        let t = Instant::now();
        for _ in 0..n {
            keep.push(Interp::new());
        }
        new_best = new_best.min(t.elapsed() / n);
        let t = Instant::now();
        keep.clear();
        drop_best = drop_best.min(t.elapsed() / n);
    }
    (new_best, drop_best)
}

fn main() {
    let (n, rounds) = (50, 8);
    let mut keep = Vec::with_capacity(n as usize);

    set_thread_boot_policy(Some(BootPolicy::Fresh));
    let (fresh_new, fresh_drop) = best(n, rounds, &mut keep);

    set_thread_boot_policy(Some(BootPolicy::Template));
    let t = Instant::now();
    drop(Interp::new()); // builds the template, then forks it
    let first = t.elapsed();
    let before = template_boots();
    let (tmpl_new, tmpl_drop) = best(n, rounds, &mut keep);
    assert_eq!(template_boots() - before, u64::from(n * rounds));

    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    println!(
        "Interp::new, built afresh:     {:.3} ms (drop {:.3} ms)",
        ms(fresh_new),
        ms(fresh_drop)
    );
    println!(
        "Interp::new, from template:    {:.3} ms (drop {:.3} ms)",
        ms(tmpl_new),
        ms(tmpl_drop)
    );
    println!("first template boot (builds):  {:.3} ms", ms(first));
    println!(
        "speedup: {:.1}x",
        fresh_new.as_secs_f64() / tmpl_new.as_secs_f64()
    );
}
