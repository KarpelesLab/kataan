//! Differential tests of compiled code's object layouts past the near spill
//! (more than `INLINE_SLOTS + SPILL_NEAR` properties: constructors, class
//! fields, literals and general adds whose values go to the far spill, its
//! rare part taken from the heap's pool), and of the call and construct
//! sequences: each program prints what node prints, under the interpreter
//! (`KATAAN_JIT=0`), the default tiering, an eager JIT, an eager JIT taking
//! forced deoptimization exits, and with frequent verified collections (the
//! pooled parts are recycled by the sweeps).

use std::process::Command;

fn run(source: &str, envs: &[(&str, &str)]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "-e", source])
        .envs(envs.iter().copied())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `source` prints `want` (node's output) in every tier.
fn same_everywhere(source: &str, want: &str) {
    for envs in [
        &[("KATAAN_JIT", "0")][..],
        &[][..],
        &[("KATAAN_JIT", "eager")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_DEOPT_STRESS", "1")][..],
        &[
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
        &[
            ("KATAAN_JIT", "eager"),
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ][..],
        &[("KATAAN_JIT_FARADD", "0")][..],
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

#[test]
fn far_spill_adds() {
    let source = r#"
        const log = [];
        function P16(a) { this.f0 = a; this.f1 = a + 1; this.f2 = a + 2; this.f3 = a + 3; this.f4 = a + 4; this.f5 = a + 5; this.f6 = a + 6; this.f7 = a + 7; this.f8 = a + 8; this.f9 = a + 9; this.f10 = a + 10; this.f11 = a + 11; this.f12 = a + 12; this.f13 = 'x' + a; this.f14 = null; this.f15 = { a }; }
        function P24(a) { this.g0 = a; this.g1 = a; this.g2 = a; this.g3 = a; this.g4 = a; this.g5 = a; this.g6 = a; this.g7 = a; this.g8 = a; this.g9 = a; this.g10 = a; this.g11 = a; this.g12 = a; this.g13 = a; this.g14 = a; this.g15 = a; this.g16 = a; this.g17 = a; this.g18 = a; this.g19 = a; this.g20 = a; this.g21 = a; this.g22 = a; this.g23 = a + 0.5; }
        class C20 { constructor(a) { this.a0 = a; this.a1 = a; this.a2 = a; this.a3 = a; this.a4 = a; this.a5 = a; this.a6 = a; this.a7 = a; this.a8 = a; this.a9 = a; this.a10 = a; this.a11 = a; this.a12 = a; this.a13 = a; this.a14 = a; this.a15 = a; this.a16 = a; this.a17 = a; this.a18 = a; this.a19 = [a]; } sum() { return this.a0 + this.a12 + this.a19[0]; } }
        class D extends C20 { x = 1; constructor(a) { super(a); this.b0 = a; this.b1 = a * 2; } }
        function lit(a) { return { k0: a, k1: a, k2: a, k3: a, k4: a, k5: a, k6: a, k7: a, k8: a, k9: a, k10: a, k11: a, k12: a, k13: a + 1, k14: a + 2, k15: String(a), k16: a, k17: a, k18: a, k19: a, k20: a, k21: a, k22: a, k23: a, k24: a, k25: a, k26: a, k27: a, k28: a, k29: -a }; }
        function grow(o, n) { for (let i = 0; i < n; i++) o['p' + i] = i; return o; }
        function addMore(o, a) { o.e0 = a; o.e1 = a; o.e2 = a; o.e3 = a; o.e4 = a; return o; }
        let chk = 0;
        let keep = [];
        for (let i = 0; i < 3000; i++) {
          const p = new P16(i);
          const q = new P24(i);
          const c = new C20(i);
          const d = new D(i);
          const l = lit(i);
          chk = (chk + p.f12 + p.f13.length + p.f15.a + q.g23 * 2 + c.sum() + d.sum() + d.b1 + d.x + l.k13 + l.k29 + l.k15.length) | 0;
          addMore(p, i); addMore(l, i);
          chk = (chk + p.e4 + l.e0) | 0;
          if (i % 500 === 0) keep.push(p, q, l, d);
          if (i === 1000) {
            // An accessor defined on one object, a delete on another, freezing a third.
            Object.defineProperty(p, 'f20', { get() { return 7; }, enumerable: true, configurable: true });
            delete q.g20;
            Object.freeze(l);
            log.push(Object.keys(p).length, p.f20, Object.keys(q).join().length, Object.isFrozen(l));
          }
        }
        const g = grow({}, 40);
        log.push(chk, JSON.stringify(keep[1]).length, Object.keys(keep[2]).join(','), keep.length);
        log.push(Object.values(g).reduce((s, v) => s + v, 0), Object.keys(g)[39], g.p39, g.p12);
        // for-in over a far object, in key order.
        let fk = '';
        for (const k in keep[0]) fk += k[1] || '';
        log.push(fk);
        // Reads of far slots after a collection-heavy phase.
        let junk = 0;
        for (let i = 0; i < 20000; i++) junk += new P24(i).g17 & 1;
        log.push(junk, keep[3].b0, keep[3].a19[0], keep[5].f13);
        console.log(log.join('|'));
    "#;
    let want = "22|7|81|true|63048780|185|k0,k1,k2,k3,k4,k5,k6,k7,k8,k9,k10,k11,k12,k13,k14,k15,k16,k17,k18,k19,k20,k21,k22,k23,k24,k25,k26,k27,k28,k29,e0,e1,e2,e3,e4|24|780|p39|39|12|012345678911111101234|10000|0|0|\n";
    same_everywhere(source, want);
}

#[test]
fn derived_construction_and_polymorphic_reads() {
    let source = r#"
        const log = [];
        class Shape { constructor(id) { this.id = id; this.tag = 1; } area() { return 0; } }
        class Rect extends Shape { constructor(id, w, h) { super(id); this.w = w; this.h = h; } area() { return this.w * this.h; } }
        class Square extends Rect { constructor(id, s) { super(id, s, s); this.kind = 2; } }
        class Circle extends Shape { r = 0; constructor(id, r) { super(id); this.r = r; } area() { return 3 * this.r * this.r; } }
        class Plain extends Rect {}
        // `this` read before super(): a ReferenceError, also once warm.
        class Early extends Shape { constructor(id, early) { if (early) this.x = 1; super(id); this.y = 2; this.z = 3; } }
        // A field initializer that is not a function value path: computed field.
        let fk = 'f';
        class Fields extends Shape { [fk + 'a'] = 1; fb = this.id + 1; constructor(id) { super(id); this.fc = this.fa + this.fb; } }
        let sum = 0;
        for (let i = 0; i < 4000; i++) {
          const k = i & 3;
          let s;
          if (k === 0) s = new Rect(i, i & 7, 3);
          else if (k === 1) s = new Square(i, i & 15);
          else if (k === 2) s = new Circle(i, i & 3);
          else s = new Plain(i, 2, i & 5);
          sum = (sum + s.area() + s.tag + (s.id & 1)) | 0;
          const e = new Early(i, false);
          sum = (sum + e.y + e.z) | 0;
          const f = new Fields(i);
          sum = (sum + f.fc) | 0;
          if (i === 3000) {
            try { new Early(i, true); } catch (err) { log.push(err.constructor.name); }
            // A getter on the prototype chain shadowed by an own data property later.
            Object.defineProperty(Shape.prototype, 'tag', { get() { return 100 + (this._t | 0); }, set(v) { this._t = v; }, configurable: true });
          }
        }
        log.push(sum, Object.keys(new Square(1, 2)).join(), Object.keys(new Circle(1, 2)).join(), Object.keys(new Fields(5)).join());
        // A redefinition of a class binding mid-loop: the polymorphic reads keep up.
        let acc = 0;
        const objs = [new Rect(1, 2, 3), new Circle(2, 3), new Square(3, 4), new Plain(4, 5, 6), { id: 9, tag: 7, area() { return 1; } }];
        for (let i = 0; i < 3000; i++) { const o = objs[i % 5]; acc = (acc + o.id + o.tag + o.area()) | 0; }
        log.push(acc);
        console.log(log.join('|'));
    "#;
    let want = "ReferenceError|8224900|id,_t,w,h,kind|id,_t,r|id,_t,fa,fb,fc|306000\n";
    same_everywhere(source, want);
}

#[test]
fn recursive_calls_through_inlined_bodies() {
    let source = r#"
        const log = [];
        function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
        log.push(fib(20));
        function even(n) { return n === 0 ? true : odd(n - 1); }
        function odd(n) { return n === 0 ? false : even(n - 1); }
        log.push(even(300), odd(301));
        // The global callee replaced mid-recursion: later calls see the new one.
        function walk(n) { if (n === 5) { const old = walk; walk = function (m) { return 1000 + old(m - 1 > 0 ? 0 : m); }; } return n <= 0 ? 0 : 1 + walk(n - 1); }
        log.push(walk(10), walk(3));
        // A throw from deep inside inlined levels, caught a few frames up.
        function thrower(n) { if (n === 0) throw new Error('bottom'); return thrower(n - 1) + 1; }
        function catcher(n) { try { return thrower(n); } catch (e) { return e.message + n; } }
        let s = '';
        for (let i = 0; i < 200; i++) s = catcher(i % 7);
        log.push(s);
        // Stack exhaustion is still a catchable RangeError.
        function deep(n) { return deep(n + 1) + 1; }
        try { deep(0); } catch (e) { log.push(e.constructor.name); }
        // Sloppy legacy reads of f.caller through compiled recursion.
        function inner() { return inner.caller === outer ? 'outer' : String(inner.caller && inner.caller.name); }
        function outer(n) { return n > 0 ? outer(n - 1) : inner(); }
        let c = '';
        for (let i = 0; i < 300; i++) c = outer(i % 4);
        log.push(c);
        console.log(log.join('|'));
    "#;
    let want = "6765|true|true|1006|1000|bottom3|RangeError|outer\n";
    same_everywhere(source, want);
}
