//! The shape of a fresh realm's global object graph, pinned.
//!
//! A walk from `globalThis` records, for every object reached (four levels
//! deep, accessor functions included): its prototype (by the path it was
//! first reached at), and every own key in `[[OwnPropertyKeys]]` order with
//! its attributes and its value — `typeof`, primitives in full, objects by
//! identity. The listing is compared against `tests/global_graph.txt`, so a
//! change to how the builtins are built (the realm's install order, its
//! property tables, a template boot) that moves a key, flips an attribute,
//! or splits a shared object shows up as a diff.
//!
//! After an intended change to the builtins, regenerate the listing with
//! `KATAAN_BLESS=1 cargo test --test global_graph` and review the diff.

use kataan::nanbox::NanBox;
use kataan::nbexec::Interp;
use kataan::nbexec::realm_boot::{BootPolicy, set_thread_boot_policy};
use kataan::parser::Parser;

const WALK: &str = r#"
(() => {
  const where = new Map();
  const out = [];
  const queue = [[globalThis, 'globalThis', 0]];
  where.set(globalThis, 'globalThis');
  const show = v => {
    switch (typeof v) {
      case 'string': return JSON.stringify(v);
      case 'symbol': return 'symbol ' + String(v);
      case 'bigint': return v + 'n';
      case 'number': return Object.is(v, -0) ? '-0' : String(v);
      case 'object': case 'function':
        if (v === null) return 'null';
        return typeof v + ' ' + where.get(v);
      default: return String(v);
    }
  };
  // Records `v` as reached at `path` (if new) and queues it for its keys.
  const reach = (v, path, depth) => {
    if ((typeof v !== 'object' && typeof v !== 'function') || v === null) return;
    if (where.has(v)) return;
    where.set(v, path);
    queue.push([v, path, depth]);
  };
  // Breadth first, so an object's name is its shortest path.
  for (let i = 0; i < queue.length; i++) {
    const [o, path, depth] = queue[i];
    const proto = Object.getPrototypeOf(o);
    const keys = Reflect.ownKeys(o);
    const name = k => typeof k === 'symbol' ? '[' + k.description + ']' : k;
    if (depth < 4) {
      reach(proto, path + '.__proto__', depth + 1);
      for (const k of keys) {
        const d = Object.getOwnPropertyDescriptor(o, k);
        const p = path + '.' + name(k);
        if ('value' in d) reach(d.value, p, depth + 1);
        else {
          reach(d.get, p + '<get>', depth + 1);
          reach(d.set, p + '<set>', depth + 1);
        }
      }
    }
    out.push(path + ' ' + (typeof o) + ' proto=' + show(proto)
      + (Object.isExtensible(o) ? '' : ' non-extensible'));
    for (const k of keys) {
      const d = Object.getOwnPropertyDescriptor(o, k);
      const flags = ('value' in d ? (d.writable ? 'w' : '-') : 'a')
        + (d.enumerable ? 'e' : '-') + (d.configurable ? 'c' : '-');
      const v = 'value' in d ? show(d.value) : 'get=' + show(d.get) + ' set=' + show(d.set);
      out.push('  ' + name(k) + ' ' + flags + ' ' + v);
    }
  }
  return out.join('\n') + '\n';
})()
"#;

fn walk(policy: BootPolicy) -> String {
    set_thread_boot_policy(Some(policy));
    let program = Box::leak(Box::new(Parser::parse_program(WALK).expect("parse")));
    let mut interp = Interp::new();
    let v: NanBox = interp.run(program).expect("run");
    let s = interp.display(v);
    set_thread_boot_policy(None);
    s
}

fn golden_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/global_graph.txt")
}

fn check(got: &str) {
    let path = golden_path();
    if std::env::var_os("KATAAN_BLESS").is_some() {
        std::fs::write(&path, got).expect("write the listing");
        return;
    }
    let want = std::fs::read_to_string(&path).expect("read tests/global_graph.txt");
    if got == want {
        return;
    }
    let (g, w): (Vec<_>, Vec<_>) = (got.lines().collect(), want.lines().collect());
    let first = g
        .iter()
        .zip(&w)
        .position(|(a, b)| a != b)
        .unwrap_or(g.len().min(w.len()));
    let from = first.saturating_sub(3);
    panic!(
        "the global object graph changed at line {} (listing {} lines, pinned {}):\n\
         --- pinned\n{}\n--- now\n{}\n(KATAAN_BLESS=1 regenerates tests/global_graph.txt)",
        first + 1,
        g.len(),
        w.len(),
        w[from..(first + 4).min(w.len())].join("\n"),
        g[from..(first + 4).min(g.len())].join("\n"),
    );
}

#[test]
fn a_fresh_realm_has_the_pinned_global_graph() {
    check(&walk(BootPolicy::Fresh));
}

#[test]
fn a_template_booted_realm_has_the_pinned_global_graph() {
    if std::env::var_os("KATAAN_BLESS").is_some() {
        return;
    }
    check(&walk(BootPolicy::Template));
}
