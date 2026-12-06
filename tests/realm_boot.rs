//! Realm boot from a template (`ROADMAP.md` §2.3): an interpreter copied from
//! a pristine one must be indistinguishable from one built afresh, and fully
//! independent of the template and of its siblings.

use kataan::nanbox::NanBox;
use kataan::nbexec::Interp;
use kataan::nbexec::realm_boot::{BootPolicy, set_thread_boot_policy, template_boots};
use kataan::parser::Parser;

fn leak(src: &str) -> &'static kataan::ast::Program {
    Box::leak(Box::new(Parser::parse_program(src).expect("parse")))
}

fn show(i: &mut Interp, src: &str) -> String {
    let v: NanBox = i.run(leak(src)).expect("run");
    i.display(v)
}

/// A description of the global environment: every global's own keys,
/// attributes and value kinds, two levels deep, plus the prototype chains.
const FINGERPRINT: &str = r#"
(() => {
  const seen = new Set();
  const out = [];
  const kind = v => v === null ? 'null' : typeof v;
  function walk(o, path, depth) {
    if ((typeof o !== 'object' && typeof o !== 'function') || o === null) return;
    if (seen.has(o)) { out.push(path + ' -> seen'); return; }
    seen.add(o);
    const proto = Object.getPrototypeOf(o);
    out.push(path + ' proto=' + (proto === null ? 'null' : kind(proto)));
    for (const k of Reflect.ownKeys(o)) {
      const d = Object.getOwnPropertyDescriptor(o, k);
      const name = typeof k === 'symbol' ? '[' + k.description + ']' : k;
      const attrs = (d.writable ? 'w' : '-') + (d.enumerable ? 'e' : '-') + (d.configurable ? 'c' : '-');
      const val = 'value' in d ? kind(d.value) : 'accessor';
      out.push(path + '.' + name + ' ' + attrs + ' ' + val);
      if (depth > 0 && 'value' in d) walk(d.value, path + '.' + name, depth - 1);
    }
  }
  walk(globalThis, 'global', 2);
  return out.length + '\n' + out.join('\n');
})()
"#;

#[test]
fn a_template_booted_realm_matches_a_fresh_one() {
    set_thread_boot_policy(Some(BootPolicy::Fresh));
    let mut fresh = Interp::new();
    let want = show(&mut fresh, FINGERPRINT);
    drop(fresh);

    set_thread_boot_policy(Some(BootPolicy::Template));
    let before = template_boots();
    let mut booted = Interp::new();
    assert_eq!(template_boots(), before + 1, "the template did not fork");
    let got = show(&mut booted, FINGERPRINT);
    assert_eq!(got.lines().next(), want.lines().next());
    assert_eq!(got, want);
    set_thread_boot_policy(None);
}

#[test]
fn template_booted_realms_are_independent() {
    set_thread_boot_policy(Some(BootPolicy::Template));
    let mut a = Interp::new();
    show(
        &mut a,
        "Array.prototype.extra = 1; Object.prototype.leak = 2; var mine = 'a'; \
         Math.max = () => 'patched'; Symbol.for('shared-key'); delete JSON.stringify; \
         globalThis.made = {}",
    );
    let mut b = Interp::new();
    assert_eq!(
        show(
            &mut b,
            "[typeof [].extra, typeof ({}).leak, typeof mine, Math.max(1, 2), \
              typeof JSON.stringify, typeof made].join()"
        ),
        "undefined,undefined,undefined,2,function,undefined"
    );
    // `a` keeps its own changes.
    assert_eq!(
        show(
            &mut a,
            "[[].extra, mine, Math.max(), typeof JSON.stringify].join()"
        ),
        "1,a,patched,undefined"
    );
    // A symbol registered in one runtime is a fresh symbol in another, and
    // registries stay per runtime.
    assert_eq!(show(&mut b, "Symbol.for('x') === Symbol.for('x')"), "true");
    // Randomness is per runtime.
    let ra = show(&mut a, "Math.random()");
    let rb = show(&mut b, "Math.random()");
    assert_ne!(ra, rb);
    set_thread_boot_policy(None);
}

#[test]
fn template_booted_realms_run_real_programs() {
    set_thread_boot_policy(Some(BootPolicy::Template));
    for _ in 0..3 {
        let mut i = Interp::new();
        let got = show(
            &mut i,
            r#"
            class P { #x; constructor(x) { this.#x = x; } get x() { return this.#x; } }
            function* gen(n) { for (let i = 0; i < n; i++) yield new P(i); }
            const m = new Map();
            for (const p of gen(2000)) m.set('k' + p.x, [p.x, { v: p.x * 2 }]);
            let s = 0;
            for (const [k, [x, o]] of m) s += x + o.v;
            const re = /(\d+)-(\d+)/g;
            const dates = '1-2 3-4'.replace(re, (_, a, b) => b + a);
            const big = 2n ** 70n;
            const ta = new Float64Array([1.5, 2.5]);
            let r;
            Promise.resolve(41).then(v => { r = v + 1; });
            JSON.stringify({ s, dates, big: String(big), ta: Array.from(ta),
                             err: String(new RangeError('boom')), sym: String(Symbol.iterator) })
            "#,
        );
        assert_eq!(
            got,
            r#"{"s":5997000,"dates":"21 43","big":"1180591620717411303424","ta":[1.5,2.5],"err":"RangeError: boom","sym":"Symbol(Symbol.iterator)"}"#
        );
        assert_eq!(show(&mut i, "r"), "42");
    }
    set_thread_boot_policy(None);
}

#[test]
fn auto_boots_from_the_second_runtime_of_a_thread() {
    std::thread::spawn(|| {
        set_thread_boot_policy(Some(BootPolicy::Auto));
        let first = template_boots();
        let mut a = Interp::new();
        assert_eq!(
            template_boots(),
            first,
            "a thread's first runtime is built afresh"
        );
        let mut b = Interp::new();
        let mut c = Interp::new();
        assert_eq!(template_boots(), first + 2);
        for i in [&mut a, &mut b, &mut c] {
            assert_eq!(show(i, "[1, 2, 3].map(x => x * 2).join()"), "2,4,6");
        }
    })
    .join()
    .unwrap();
}
