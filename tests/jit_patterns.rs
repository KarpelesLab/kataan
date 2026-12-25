//! Differential tests of the code patterns in `bench/js4` (destructuring
//! swaps, derived-class construction, accessor loops, `for…in`, `switch`):
//! each program prints what node prints, and the same under the
//! interpreter (`KATAAN_JIT=0`), the default tiering, an eager JIT, and an
//! eager JIT taking forced deoptimization exits. Every program warms its
//! fast path first, then hits the cases that must leave it (side-effecting
//! accessors, proxies, holes, prototype mutation mid-loop, …).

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
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

#[test]
fn destructuring_swap_of_members() {
    let source = r#"
        const log = [];
        function rev(a) { for (let i = 0, j = a.length - 1; i < j; i++, j--) [a[i], a[j]] = [a[j], a[i]]; }
        function swapProps(o, n) { for (let i = 0; i < n; i++) [o.x, o.y] = [o.y, o.x + i]; return o.x * 1000 + o.y; }
        const arr = [];
        for (let i = 0; i < 50; i++) arr.push(i * 3);
        let chk = 0;
        for (let r = 0; r < 300; r++) { rev(arr); chk = (chk + arr[r % 50]) | 0; chk = (chk + swapProps({ x: 1, y: 2 }, 20)) | 0; }
        log.push(chk, arr.slice(0, 4).join());
        // Accessor targets: references and stores interleave, each once.
        const t = { get k() { log.push('get k'); return 1; }, set p(v) { log.push('set p ' + v); }, set q(v) { log.push('set q ' + v); } };
        const key = (s) => { log.push('key ' + s); return s; };
        for (let i = 0; i < 2; i++) [t[key('p')], t[key('q')]] = [t.k, i];
        // A proxy target.
        const px = new Proxy({}, { set(o, k, v) { log.push('trap ' + String(k) + '=' + v); o[k] = v; return true; } });
        [px.a, px.b] = [1, 2];
        // Holes and short right-hand sides.
        const h = [1, , 3];
        [h[0], h[1], h[2]] = [h[2], h[1]];
        log.push(JSON.stringify(h), 1 in h);
        // A throwing store: the iterator would be closed (no `return` here).
        const fz = Object.freeze([1, 2]);
        try { (() => { 'use strict'; [fz[0], fz[1]] = [fz[1], fz[0]]; })(); } catch (e) { log.push(e.constructor.name); }
        // The iterator protocol made observable mid-loop.
        const proto = Object.getPrototypeOf([][Symbol.iterator]());
        const a2 = [5, 6];
        for (let i = 0; i < 6; i++) {
            if (i === 2) proto.return = function () { log.push('return'); return {}; };
            if (i === 4) { const next = proto.next; proto.next = function () { log.push('next'); return next.call(this); }; }
            [a2[0], a2[1]] = [a2[1], a2[0]];
        }
        log.push(a2.join());
        const realIter = Array.prototype[Symbol.iterator];
        Array.prototype[Symbol.iterator] = function* () { yield 'x'; yield 'y'; };
        const a3 = [0, 0];
        [a3[0], a3[1]] = [1, 2];
        Array.prototype[Symbol.iterator] = realIter;
        log.push(a3.join());
        console.log(log.join('|'));
    "#;
    let want = "27353100|0,3,6,9|get k|key p|set p 1|key q|set q 0|get k|key p|set p 1|key q|set q 1|trap a=1|trap b=2|[3,null,null]|true|TypeError|return|return|next|next|return|next|next|return|5,6|x,y\n";
    same_everywhere(source, want);
}

#[test]
fn destructuring_swap_leave_arms() {
    // Promoted swap loops whose fast version leaves for the plain copy when
    // the array iteration is patched: the protocol (its `next`, `return`,
    // a throwing target store closing the iterator, a throwing `next` and
    // `return`) runs there, with its handler, exactly once per step.
    let source = r#"
        'use strict';
        const log = [];
        // Hot swap loops (promoted, speculative) whose array iteration is patched
        // mid-run: the iterator protocol runs in the plain copy, with its handler.
        function rot(a, n) {
          let x = 1, y = 2, z = 3;
          for (let i = 0; i < n; i++) [x, y, z] = [y, z, (x + i) & 1023];
          return x * 1000000 + y * 1000 + z;
        }
        function rev(a) {
          for (let i = 0, j = a.length - 1; i < j; i++, j--) [a[i], a[j]] = [a[j], a[i]];
          return a[0] + a[a.length - 1];
        }
        const arr = [];
        for (let i = 0; i < 64; i++) arr.push(i * 3);
        let t = 0;
        for (let r = 0; r < 400; r++) { t = (t + rot(arr, 300) + rev(arr)) | 0; }
        log.push(t);
        const AIP = Object.getPrototypeOf([][Symbol.iterator]());
        const next0 = AIP.next;
        // A counting next: every step observable.
        let steps = 0;
        AIP.next = function () { steps++; return next0.call(this); };
        log.push(rot(arr, 50), rev(arr), steps);
        // A return that logs (the pattern stops early on a longer array).
        AIP.return = function () { log.push('return'); return {}; };
        function two(n) { let a = 0, b = 1; for (let i = 0; i < n; i++) [a, b] = [b, a + b, 99]; return a; }
        log.push(two(3));
        delete AIP.return;
        AIP.next = next0;
        for (let r = 0; r < 200; r++) t = (t + rot(arr, 100)) | 0;
        log.push(t);
        // A throwing target store inside the protocol: the iterator is closed
        // (return called), the error rethrown, the loop's state as it was.
        const fz = Object.freeze([1, 2]);
        function swapInto(o, n) {
          let k = 0;
          for (let i = 0; i < n; i++) { [o[0], o[1]] = [o[1], o[0] + i]; k++; }
          return k;
        }
        const ok = [0, 0];
        for (let r = 0; r < 300; r++) swapInto(ok, 20);
        AIP.return = function () { log.push('closed'); return {}; };
        AIP.next = function () { log.push('next'); return next0.call(this); };
        try { swapInto(fz, 5); } catch (e) { log.push(e.constructor.name); }
        try { swapInto(ok, 2); } catch (e) { log.push('unexpected'); }
        log.push(ok.join());
        // A next that throws mid-pattern, and a return that throws.
        AIP.next = function () { throw new RangeError('next'); };
        try { rot(arr, 3); } catch (e) { log.push(e.message); }
        AIP.next = next0;
        AIP.return = function () { throw new TypeError('ret'); };
        try { swapInto(fz, 1); } catch (e) { log.push(e.constructor.name + ' ' + (e.message === 'ret')); }
        delete AIP.return;
        log.push(rot(arr, 7), swapInto(ok, 3), ok.join());
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "88332192|395409427|189|214|return|return|return|2|-1044820096|next|closed|TypeError|next|next|closed|next|next|closed|27000,30001|next|TypeError false|7010010|3|30002,27002\n",
    );
}

#[test]
fn destructuring_swap_hoisted_check() {
    // Swap loops that write no heap state check the array iteration once
    // per entry: the iteration replaced, its `next` wrapped and a `return`
    // added between calls must each be seen by the next call's loop.
    let source = r#"
        const log = [];
        function fibPair(n) { let a = 0, b = 1; for (let i = 0; i < n; i++) [a, b] = [b, (a + b) % 1000003]; return a; }
        function rot3(n) { let x = 1, y = 2, z = 3; for (let i = 0; i < n; i++) [x, y, z] = [y, z, (x + i) & 1023]; return x * 1000000 + y * 1000 + z; }
        function pairs(n) { let p = 1, q = 2; for (let i = 0; i < n; i++) { [p, q] = [q, p]; if (i % 7 === 3) [q, p] = [p + 1, q]; } return p * 10 + q; }
        let s = 0;
        const realIter = Array.prototype[Symbol.iterator];
        const proto = Object.getPrototypeOf([][Symbol.iterator]());
        const realNext = proto.next;
        for (let r = 0; r < 400; r++) {
          if (r === 150) Array.prototype[Symbol.iterator] = function* () { log.push('gen'); yield 7; yield 8; yield 9; };
          if (r === 151) Array.prototype[Symbol.iterator] = realIter;
          if (r === 250) proto.next = function () { log.push('next'); return realNext.call(this); };
          if (r === 251) proto.next = realNext;
          if (r === 300) proto.return = function () { log.push('return'); return {}; };
          if (r === 301) delete proto.return;
          s = (s + fibPair(r < 140 ? 300 : 3) + rot3(r < 140 ? 300 : 2) + pairs(r < 140 ? 100 : 2)) | 0;
          if (r === 150 || r === 250 || r === 300) log.push(s);
        }
        log.push(s);
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "gen|gen|gen|gen|gen|gen|gen|-772411208|next|next|next|next|next|next|next|next|next|next|next|next|next|next|next|next|-472309508|return|return|return|return|return|return|return|-322258658|-25157975\n",
    );
}

/// Destructuring swaps whose values and temporaries are int registers
/// (the iterator-protocol arm, run only by the plain copy, no longer pins
/// them to memory), with an integer `%`: negative dividends and `-0`
/// remainders, zero, negative and non-constant divisors, sums past 2^31,
/// and fractions part way, each switching versions mid-run.
#[test]
fn swap_int_registers_and_remainders() {
    let source = r#"
        const log = [];
        // Swap loops whose values stay in int registers, `%` among them: a
        // negative dividend (a `-0` remainder), a zero or negative divisor, a sum
        // past 2^31, a fraction part way, and a divisor that is not a constant.
        function fibPair(n, m) { let a = 0, b = 1; for (let i = 0; i < n; i++) [a, b] = [b, (a + b) % m]; return a; }
        function negPair(n, m) { let a = -7, b = 3; for (let i = 0; i < n; i++) [a, b] = [b, (a - b) % m]; return [a, b]; }
        function rot3(n, k) { let x = 1, y = 2, z = 3; for (let i = 0; i < n; i++) [x, y, z] = [y, z, (x + i * k) % 1009]; return x * 1000000 + y * 1000 + z; }
        function grow(n) { let a = 1, b = 1; for (let i = 0; i < n; i++) [a, b] = [b, a + b]; return a; }
        function mixed(n, f) { let p = 1, q = 2; for (let i = 0; i < n; i++) [p, q] = [q, (p + (i === 50 ? f : 0)) % 97]; return p + ':' + q; }
        const out = [];
        for (let r = 0; r < 200; r++) {
          const row = [
            fibPair(300, 1000003), fibPair(300, r === 120 ? 0 : 7), fibPair(300, -13),
            negPair(300, 5).join(','), negPair(301, r === 150 ? -5 : 5).map(v => Object.is(v, -0) ? '-0' : v).join(','),
            rot3(300, r === 160 ? 0.5 : 3), grow(r === 170 ? 80 : 40), mixed(100, r === 180 ? 0.25 : 1),
          ];
          if (r === 0 || r === 120 || r === 150 || r === 160 || r === 170 || r === 180 || r === 199) out.push(row.join(' '));
        }
        console.log(out.join('\n'));
        // `-0` remainders reaching the result.
        function negZero(n) { let a = -6, b = -3; for (let i = 0; i < n; i++) [a, b] = [b, a % 3]; return [a, b].map(v => Object.is(v, -0) ? '-0' : v).join(','); }
        for (let r = 0; r < 100; r++) log.push(negZero(r & 3));
        console.log(log.slice(-4).join(' '));
    "#;
    same_everywhere(
        source,
        "133235 4 5 -2,3 3,-0 155456757 165580141 2:2\n133235 NaN 5 -2,3 3,-0 155456757 165580141 2:2\n133235 4 5 -2,3 3,-0 155456757 165580141 2:2\n133235 4 5 -2,3 3,-0 363414465 165580141 2:2\n133235 4 5 -2,3 3,-0 155456757 37889062373143900 2:2\n133235 4 5 -2,3 3,-0 155456757 165580141 1.25:2\n133235 4 5 -2,3 3,-0 155456757 165580141 2:2\n-6,-3 -3,-0 -0,-0 -0,-0\n",
    );
}

#[test]
fn own_accessors_in_loops() {
    let source = r#"
        const log = [];
        const counter = { _n: 0, get n() { return this._n; }, set n(v) { this._n = v & 0xffff; } };
        const box = { v: 3 };
        Object.defineProperty(box, 'twice', { get() { return this.v * 2; }, configurable: true });
        function run(c, b, n) {
            let a = 0;
            for (let i = 0; i < n; i++) {
                c.n = c.n + 3;
                a = (a + c.n + b.twice) | 0;
                if (i === 3000) Object.defineProperty(b, 'twice', { get() { return -1; }, configurable: true });
                if (i === 3500) { delete c.n; c.n = 7; }
                if (i === 3600) Object.defineProperty(c, 'n', { get() { log.push('g'); return 1; }, set(v) { log.push('s' + v); }, configurable: true });
                if (i === 3602) Object.defineProperty(b, 'twice', { value: 5, writable: true });
            }
            return a;
        }
        log.push(run(counter, box, 3605), counter._n, box.twice);
        // The same layout, accessors in another order, one with side effects.
        function readA(o) { return o.a; }
        const mk = (k) => {
            const o = {};
            Object.defineProperty(o, k[0], { get() { return 'first:' + k[0]; } });
            Object.defineProperty(o, k[1], { get() { log.push('side'); return 'second:' + k[1]; } });
            return o;
        };
        const p = mk(['a', 'b']), q = mk(['b', 'a']);
        let s = 0;
        for (let i = 0; i < 3000; i++) s += readA(i % 1000 === 999 ? q : p).length;
        log.push(s);
        // A getter after a getter on the same receiver: one inherited, one own.
        class P { get x() { return 1; } }
        const own = new P();
        Object.defineProperty(own, 'y', { get() { return 10; } });
        const plain = new P();
        plain.y = 100;
        function both(o) { return o.x + o.y; }
        let t = 0;
        for (let i = 0; i < 3000; i++) t += both(i & 1 ? own : plain);
        log.push(t);
        // A throwing own getter, a proxy receiver.
        const bad = { get z() { throw new RangeError('z'); } };
        const good = { get z() { return 2; } };
        function readZ(o) { return o.z; }
        let z = 0;
        for (let i = 0; i < 3000; i++) { try { z += readZ(i === 2500 ? bad : good); } catch (e) { log.push(e.message); } }
        const px = new Proxy(good, { get(o, k) { log.push('trap ' + String(k)); return 40; } });
        log.push(z, readZ(px));
        console.log(log.join('|'));
    "#;
    same_everywhere(source, WANT_OWN_ACC);
}
const WANT_OWN_ACC: &str =
    "g|s4|g|g|s4|g|g|s4|g|g|s4|g|18424021|10503|5|side|side|side|21003|168000|z|trap z|5998|40\n";

#[test]
fn derived_class_construction() {
    let source = r#"
        const log = [];
        class Shape { constructor(id) { this.id = id; this.tag = 1; } area() { return 0; } }
        class Rect extends Shape { constructor(id, w, h) { super(id); this.w = w; this.h = h; } area() { return this.w * this.h; } }
        class Square extends Rect { constructor(id, s) { super(id, s, s); this.kind = 2; } }
        class Circle extends Shape { r = 0; q = this.id * 2; constructor(id, r) { super(id); this.r = r; } area() { return 3 * this.r * this.r + this.q; } }
        class Plain extends Rect {}
        class Ret extends Shape { constructor(id) { super(id); if (id % 1000 === 999) return { id: -1, tag: 0, area() { return 7; } }; } }
        class Arrow extends Shape { constructor(id) { const f = () => super(id); f(); this.z = new.target === Arrow; } area() { return this.z ? 1 : 0; } }
        class Outer extends Shape { constructor(id) { super(id); class In extends Shape { #p = 5; get p() { return this.#p; } } this.inner = new In(id).p; } area() { return this.inner; } }
        function make(i) {
            switch (i % 7) {
                case 0: return new Rect(i, i & 7, 3);
                case 1: return new Square(i, i & 15);
                case 2: return new Circle(i, i & 3);
                case 3: return new Plain(i, 2, i & 5);
                case 4: return new Ret(i);
                case 5: return new Arrow(i);
                default: return new Outer(i);
            }
        }
        let sum = 0;
        for (let i = 0; i < 7000; i++) {
            const s = make(i);
            sum = (sum + s.area() + s.tag + (s.id & 1) + Object.keys(s).length) | 0;
            if (i === 5000) Object.defineProperty(Shape.prototype, 'tag', { set(v) { log.push('tag setter'); }, get() { return 9; }, configurable: true });
            if (i === 5001) delete Shape.prototype.tag;
            if (i === 6000) Object.setPrototypeOf(Rect, class Other { constructor(id) { this.id = id * 2; this.tag = 3; } });
        }
        log.push(sum);
        // A throwing base constructor, `this` before `super()`, another new.target.
        class Bad extends Shape { constructor(id) { if (id === 77) this.x = 1; super(id); } }
        for (let i = 0; i < 100; i++) { try { new Bad(i); } catch (e) { log.push(e.constructor.name); } }
        class Thrower { constructor(x) { if (x === 50) throw new RangeError('base'); this.x = x; } }
        class Child extends Thrower { constructor(x) { super(x); this.y = x; } }
        let c = 0;
        for (let i = 0; i < 100; i++) { try { c += new Child(i).y; } catch (e) { log.push(e.message); } }
        const viaReflect = Reflect.construct(Rect, [1, 2, 3], Square);
        log.push(c, Object.getPrototypeOf(viaReflect) === Square.prototype, Object.keys(viaReflect).join());
        console.log(log.join('|'));
    "#;
    same_everywhere(source, WANT_DERIVED);
}
const WANT_DERIVED: &str = "tag setter|7142671|ReferenceError|base|4900|true|id,tag,w,h\n";

#[test]
fn forwarding_constructors_and_fields() {
    // Default derived constructors inlined at their `new` site as the body
    // they forward to; class fields with static keys defined through a
    // transition cache, on whatever object the base constructor returned.
    let source = r#"
        const log = [];
        class Base { constructor(a, b, c) { this.a = a; this.n = arguments.length; this.nt = new.target.name; this.b = b === undefined ? -1 : b; } sum() { return this.a + this.b + this.n; } }
        class F1 extends Base {}
        class F2 extends F1 {}
        class Mid extends Base { constructor(a, b) { super(a, b, 9); this.m = 1; } }
        class F3 extends Mid {}
        class WithField extends Base { f = 7; g = this.a * 2; }
        class Ret { constructor(x) { if (x === 3) return { a: 100, b: 1, n: 0, nt: 'r', sum() { return 5; } }; this.a = x; this.b = 0; this.n = 1; this.nt = 'R'; } sum() { return this.a; } }
        class FR extends Ret { q = 1; }
        let s = 0;
        for (let i = 0; i < 3000; i++) {
          const k = i % 6;
          let o;
          if (k === 0) o = new F1(i, 2);
          else if (k === 1) o = new F2(i);
          else if (k === 2) o = new F3(i, i & 3, 5, 6);
          else if (k === 3) o = new WithField(i, 1, 2, 3);
          else if (k === 4) o = new FR(i % 5);
          else o = new F1(...[i, 1, 2]);
          s = (s + o.sum() + (o.f | 0) + (o.g | 0) + (o.q | 0) + o.nt.length) | 0;
          if (i === 1500) Object.setPrototypeOf(F1, class Alt { constructor(a) { this.a = -a; this.b = 0; this.n = 0; this.nt = 'alt'; } sum() { return this.a; } });
          if (i === 2000) Object.setPrototypeOf(F1, Base);
          if (i === 2500) { const it = Array.prototype[Symbol.iterator]; Array.prototype[Symbol.iterator] = function* () { log.push('iter'); yield* []; }; o = new F2(1, 2, 3); log.push(o.n, o.a); Array.prototype[Symbol.iterator] = it; }
        }
        log.push(s);
        // A super constructor that throws, a non-extensible `this`, fields on a returned object.
        class Thr { constructor(x) { if (x === 5) throw new TypeError('no ' + x); this.x = x; } }
        class FT extends Thr {}
        let c = 0;
        for (let i = 0; i < 50; i++) { try { c += new FT(i).x; } catch (e) { log.push(e.message); } }
        class Frz { constructor(x) { return x ? Object.preventExtensions({ x }) : { x }; } }
        class FF extends Frz { y = 1; }
        for (let i = 0; i < 40; i++) { try { c += new FF(i % 20 === 19).y; } catch (e) { log.push(e.constructor.name); } }
        const g = globalThis;
        class G { constructor() { return g; } }
        class FG extends G { zzField = 3; }
        new FG();
        log.push(c, g.zzField, Object.getOwnPropertyDescriptor(g, 'zzField').enumerable);
        class Acc { constructor() { return Object.defineProperty({}, 'p', { get() { return 1; }, configurable: true }); } }
        class FA extends Acc { p = 2; }
        for (let i = 0; i < 30; i++) c += new FA().p;
        class NC { constructor() { return Object.defineProperty({}, 'p', { value: 1, configurable: false }); } }
        class FN extends NC { p = 2; }
        try { new FN(); } catch (e) { log.push(e.constructor.name); }
        class Fz { constructor() { return Object.freeze({ k: 1 }); } }
        class FZ extends Fz { k = 3; }
        try { new FZ(); } catch (e) { log.push(e.constructor.name); }
        class Ar extends Array { len = this.length; }
        const ar = new Ar(3);
        log.push(c, ar.len, ar.length, Object.keys(ar).join());
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "3|1|4394788|no 5|TypeError|TypeError|1258|3|true|TypeError|TypeError|1318|3|3|len\n",
    );
}

#[test]
fn fresh_chain_class_fields() {
    // A class field's define joins the fresh-object add chain of the
    // allocation `super(…)` made, through the field initializer's inlined
    // guard: past a setter on the prototype chain, past the inline room,
    // with initializers that see `this`, throw or freeze it, and a
    // Number-only slot that later holds a string.
    let source = r#"
        const log = [];
        class A { constructor(x) { this.x = x; this.y = 1; } }
        class B extends A { constructor(x, z) { super(x); this.z = z; } }
        class C extends B { w = 3; v = 'v'; constructor(x) { super(x, x + 1); } }
        let s = 0;
        for (let i = 0; i < 3000; i++) { const o = new C(i); s = (s + o.x + o.z + o.w + o.y + o.v.length) | 0; }
        log.push(s);
        // A setter on the prototype chain: a field defines past it.
        let hits = 0;
        Object.defineProperty(A.prototype, 'w', { set(v) { hits++; }, configurable: true });
        for (let i = 0; i < 300; i++) { const o = new C(i); s = (s + o.w) | 0; }
        log.push(s, hits, Object.getOwnPropertyDescriptor(new C(1), 'w').writable);
        // Fields past the inline room, of mixed kinds.
        class D extends A { a = 1; b = 2; c = 3; d = 'd'; e = 5; f = 6; g = 7; h = 8; k = 9; m = 10; n = 11; p = 12; q = 13; constructor(x) { super(x); } }
        let t = 0;
        for (let i = 0; i < 3000; i++) { const o = new D(i); t = (t + o.a + o.c + o.e + o.k + o.q + o.x + o.n) | 0; if (i === 2500) log.push(Object.keys(o).join()); }
        log.push(t);
        // A field whose initializer sees `this`, one that throws, one that freezes.
        let leaked = null;
        class E extends A { u = (leaked = this, 4); constructor(x) { super(x); } }
        for (let i = 0; i < 2000; i++) new E(i);
        log.push(leaked.x, leaked.u, Object.keys(leaked).join());
        let boom = false;
        class F extends A { u = 1; v = (() => { if (boom) throw new RangeError('b'); return 2; })(); constructor(x) { super(x); } }
        for (let i = 0; i < 2000; i++) new F(i);
        boom = true;
        try { new F(1); } catch (e) { log.push(e.name); }
        class G extends A { u = Object.freeze(this) && 1; constructor(x) { super(x); } }
        try { new G(1); } catch (e) { log.push(e.name); }
        // A number-only field that then gets a string.
        class H extends A { u = 1; constructor(x, u) { super(x); if (u !== undefined) this.u = u; } }
        let hs = '';
        for (let i = 0; i < 3000; i++) { const o = new H(i, i === 2999 ? 'str' : undefined); if (i % 1000 === 999) hs += o.u; }
        log.push(hs);
        // A base class with fields only, and a field holding another fresh object.
        class P { a = 1; b = { c: 2 }; d = this.a + 1; }
        let ps = 0;
        for (let i = 0; i < 3000; i++) { const o = new P(); ps = (ps + o.a + o.b.c + o.d) | 0; }
        log.push(ps);
        // A field the prototype later makes non-writable, and a key change mid-run.
        class Q extends A { u = 5; constructor(x) { super(x); } }
        let qs = 0;
        for (let i = 0; i < 3000; i++) {
          if (i === 2000) Object.defineProperty(A.prototype, 'u', { value: 9, writable: false, configurable: true });
          const o = new Q(i); qs = (qs + o.u) | 0;
        }
        log.push(qs);
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "9015000|9015900|0|true|x,y,a,b,c,d,e,f,g,h,k,m,n,p,q|4624500|1999|4|x,y,u|RangeError|TypeError|11str|15000|15000\n",
    );
}

#[test]
fn fresh_runs_through_constants() {
    // A fresh add run whose adds have constants between them (stored by
    // the run's first add), in base and derived constructors, with values
    // that make the run miss and the adds go one by one.
    let source = r#"
        const log = [];
        class R { constructor(a) { this.a = a; this.b = 1; this.c = a; this.d = 'k'; this.e = a; } }
        class S extends R { constructor(a) { super(a); this.f = 2; this.g = a; } }
        let s = 0;
        for (let i = 0; i < 4000; i++) {
          const v = i === 3000 ? 'str' : i === 3500 ? { n: 1 } : i;
          const o = i & 1 ? new R(v) : new S(v);
          s = (s + (typeof o.a === 'number' ? o.a : 7) + o.b + (o.f | 0) + o.d.length) | 0;
          if (i % 997 === 0 || i === 3000 || i === 3500) log.push(Object.keys(o).join() + ':' + String(o.c) + ':' + String(o.g));
        }
        log.push(s);
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "a,b,c,d,e,f,g:0:0|a,b,c,d,e:997:undefined|a,b,c,d,e,f,g:1994:1994|a,b,c,d,e:2991:undefined|a,b,c,d,e,f,g:str:str|a,b,c,d,e,f,g:[object Object]:[object Object]|a,b,c,d,e,f,g:3988:3988|8003514\n",
    );
}

#[test]
fn method_proofs_across_class_construction() {
    // A polymorphic method's memo way proofs in a loop of derived
    // constructions (whose super(...) and field initializers store no method
    // key in line): a constructor that replaces the method, inlined or
    // reached through a call, makes the next call see the new one.
    let source = r#"
        const log = [];
        let swap = -1;
        class Shape { constructor(id) { this.id = id; if (id === swap) Rect.prototype.area = function () { return -1; }; } area() { return 0; } }
        class Rect extends Shape { constructor(id, w) { super(id); this.w = w; } area() { return this.w * 2; } }
        class Sq extends Rect { constructor(id, s) { super(id, s); this.k = 1; } }
        class Circ extends Shape { r = 1; constructor(id) { super(id); } area() { return 3 * this.r; } }
        function run(n, at) {
          swap = at;
          let s = 0;
          for (let i = 0; i < n; i++) {
            const k = i % 3;
            const o = k === 0 ? new Rect(i, i & 7) : k === 1 ? new Sq(i, 2) : new Circ(i);
            s = (s + o.area() + o.area()) | 0;
          }
          return s;
        }
        log.push(run(3000, -1), run(3000, 1500));
        // The method replaced by a constructor reached through a call (not inlined).
        class Other extends Shape { constructor(id) { super(id); Circ.prototype.area = function () { return 7; }; } }
        let t = 0;
        for (let i = 0; i < 3000; i++) {
          const o = i % 2 ? new Circ(i) : new Rect(i, 1);
          t = (t + o.area()) | 0;
          if (i === 2000) Reflect.construct(Other, [i]);
        }
        log.push(t);
        console.log(log.join('|'));
    "#;
    same_everywhere(source, "28000|14984|5000\n");
}

#[test]
fn switch_dispatch() {
    let source = r#"
        const log = [];
        // A string switch in an inlined callee, fed non-strings too.
        function classify(w) {
            switch (w) {
                case 'let': case 'const': return 1;
                case 'if': case 'else': return 2;
                case 'while': case 'for': return 3;
                case 'function': return typeof w === 'string' ? 4 : -4;
                default: return 0;
            }
        }
        const words = ['let', 'const', 'if', 'else', 'while', 'for', 'x', 'function', 'cons' + 't', new String('if'), 1, null, undefined, NaN, { toString() { log.push('ts'); return 'if'; } }];
        let cls = 0;
        for (let i = 0; i < 6000; i++) cls += classify(words[i % words.length]);
        log.push(cls);
        // A dense integer switch in a loop that may throw: NaN, -0, strings,
        // doubles, objects with valueOf (never called by ===).
        function run(code) {
            let acc = 0, pc = 0;
            for (;;) {
                const op = code[pc++];
                switch (op) {
                    case 0: acc += 1; break;
                    case 1: acc = (acc * 3) | 0; break;
                    case 2: acc -= 2; break;
                    case 3: acc ^= 5; break;
                    case 4: acc = Math.imul(acc, 7) % 1009; break;
                    case 5: acc += 0.5; break;
                    case 6: acc = acc << 1; break;
                    case 7: return acc;
                    case 8: acc = -acc; break;
                    default: throw new RangeError('bad op ' + String(op));
                }
            }
        }
        let t = 0;
        const progs = [[0, 1, 2, 3, 4, 5, 6, 8, 7], [0, -0, 1, 7], [0, '1', 7], [0, NaN, 7], [0, 1.5, 7], [0, { valueOf() { log.push('vo'); return 1; } }, 7], [6, 6, 7]];
        for (let i = 0; i < 7000; i++) {
            const p = progs[i % 1000 === 999 ? 1 + ((i / 1000) | 0) % 6 : 0];
            try { t += run(p); } catch (e) { log.push(e.message); }
        }
        log.push(t);
        // A sparse switch on numbers, -0 and NaN keys.
        function sparse(n) {
            switch (n) { case 1: return 3; case -0: return 7; case 40: return 19; case 1e9: return 5; case 0.5: return 2; default: return n !== n ? 99 : 1; }
        }
        let sp = 0;
        const ns = [1, 0, -0, 40, 1e9, 0.5, NaN, '1', 41, Infinity];
        for (let i = 0; i < 5000; i++) sp += sparse(ns[i % ns.length]);
        log.push(sp);
        console.log(log.join('|'));
    "#;
    same_everywhere(source, WANT_SWITCH);
}
const WANT_SWITCH: &str =
    "6800|bad op 1|bad op NaN|bad op 1.5|bad op [object Object]|-391596|72500\n";

#[test]
fn switch_jump_tables() {
    // Dense integer switches (a compare chain, a decision tree past 20
    // keys, a case pick after a string lookup), in callees and in a hot
    // loop, fed every kind of value: `-0`, fractions, NaN, infinities,
    // strings, booleans, objects with `valueOf` (never called), BigInts,
    // symbols, values just outside the table and far outside int32.
    let source = r#"
        function small(x) {
          switch (x) {
            case 0: return 'zero';
            case 1: return 'one';
            case 2: case 3: return 'two-three';
            case 5: return 'five';
            case 1: return 'dup-one';
            case 6: return 'six';
            case -2: return 'minus-two';
            default: return 'def';
          }
        }
        function mid(x) {
          let r = 0;
          switch (x) {
            case 10: r += 1;
            case 11: r += 2; break;
            default: r += 100;
            case 12: r += 4;
            case 13: r += 8; break;
            case 14: r += 16; break;
            case 15: r += 32;
          }
          return r;
        }
        function big(x) {
          switch (x) {
            case 0: return 0; case 1: return 1; case 2: return 2; case 3: return 3; case 4: return 4;
            case 5: return 5; case 6: return 6; case 7: return 7; case 8: return 8; case 9: return 9;
            case 10: return 10; case 11: return 11; case 12: return 12; case 13: return 13; case 14: return 14;
            case 15: return 15; case 16: return 16; case 17: return 17; case 18: return 18; case 19: return 19;
            case 20: return 20; case 21: return 21; case 23: return 23; case 25: return 25; case -1: return -1;
            default: return 'd';
          }
        }
        function str(w) {
          switch (w) {
            case 'a': return 1; case 'b': return 2; case 'c': return 3; case 'd': return 4;
            case 'e': return 5; case 'f': return 6; case 'a': return 7; default: return 0;
          }
        }
        let log = 0;
        const obj = { valueOf() { log++; return 3; } };
        const vals = [0, -0, 1, 2, 3, 4, 5, 6, 7, -1, -2, -3, 1.5, 2.0000001, NaN, Infinity, -Infinity,
          '1', '3', true, false, null, undefined, obj, 1n, Symbol.iterator, 10, 11, 12, 13, 14, 15, 16,
          20, 21, 22, 23, 24, 25, 26, 2147483647, -2147483648, 4294967296, 4294967297, -4294967296];
        const out = [];
        for (let round = 0; round < 3000; round++) {
          for (let i = 0; i < vals.length; i++) {
            const v = vals[i];
            const r = String(small(v)) + ':' + mid(v) + ':' + String(big(v));
            if (round === 2999) out.push(r);
          }
          for (const w of ['a', 'b', 'c', 'd', 'e', 'f', 'g', '', 'aa']) {
            const r = str(w);
            if (round === 2999) out.push(w + '=' + r);
          }
        }
        // A switch in a hot loop (promoted region) over mixed values.
        let acc = 0;
        for (let i = 0; i < 200000; i++) {
          const v = vals[i % vals.length];
          switch (v) {
            case 0: acc += 1; break;
            case 1: acc += 2; break;
            case 2: acc += 3; break;
            case 3: acc += 5; break;
            case 4: acc += 7; break;
            case 5: acc += 11; break;
            case 6: acc += 13; break;
            default: acc += 17;
          }
          const j = i & 15;
          switch (j) {
            case 0: acc ^= 1; break;
            case 1: acc ^= 2; break;
            case 3: acc ^= 4; break;
            case 4: acc ^= 8; break;
            case 5: acc ^= 16; break;
            case 7: acc ^= 32; break;
            case 8: acc = (acc + 3) | 0; break;
            default: acc = (acc + j) | 0;
          }
        }
        console.log(out.join(' '));
        console.log(acc, log);
    "#;
    same_everywhere(source, WANT_TABLES);
}
const WANT_TABLES: &str = concat!(
    "zero:112:0 zero:112:0 one:112:1 two-three:112:2 two-three:112:3 def:112:4 five:112:5 six:112:6 def:112:7 def:112:-1 minus-two:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d def:3:10 def:2:11 def:12:12 def:8:13 def:16:14 def:32:15 def:112:16 def:112:20 def:112:21 def:112:d def:112:23 def:112:d def:112:25 def:112:d def:112:d def:112:d def:112:d def:112:d def:112:d a=1 b=2 c=3 d=4 e=5 f=6 g=0 =0 aa=0\n",
    "4178089 0\n"
);

#[test]
fn switch_dispatch_leaves() {
    // A speculative interpreter loop whose default case constructs what it
    // throws (the `new` leaves the fast version), and string switches over
    // global arrays read through copies, replaced and grown between runs.
    let source = r#"
        const log = [];
        // An interpreter loop whose default case throws a fresh error (the `new`
        // leaves the fast version), constructors with side effects and that throw.
        let made = 0;
        class BadOp extends Error { constructor(m) { super(m); made++; } }
        class Loud { constructor(x) { log.push('loud ' + x); if (x > 7) throw new RangeError('in ctor ' + x); this.x = x; } }
        function run(code, kind) {
          const st = [0, 0, 0, 0];
          let sp = 0, pc = 0, acc = 0;
          for (;;) {
            const op = code[pc++];
            switch (op) {
              case 0: st[sp++] = code[pc++]; break;
              case 1: { const b = st[--sp]; st[sp - 1] = (st[sp - 1] + b) | 0; break; }
              case 2: acc = (acc + st[sp - 1]) | 0; break;
              case 3: if (--st[sp - 1] > 0) pc = 2; break;
              case 4: return acc;
              default:
                if (kind === 1) throw new BadOp('bad ' + op);
                if (kind === 2) throw new Loud(op);
                throw new Error('op ' + op);
            }
          }
        }
        let t = 0;
        for (let r = 0; r < 3000; r++) {
          const prog = r % 500 === 499 ? [0, 50, 2, 3, 9] : [0, 40, 2, 3, 4];
          try { t = (t + run(prog, r % 3)) | 0; } catch (e) { log.push(e.constructor.name + ':' + e.message); }
        }
        log.push(t, made);
        // A string switch over a global array read through a copy, the array
        // replaced and grown mid-loop.
        let words = ['a', 'bb', 'ccc', 'a', 'zz'];
        function cls(w) { switch (w) { case 'a': return 1; case 'bb': return 2; case 'ccc': return 3; case 'dd': return 4; default: return 0; } }
        let c = 0;
        for (let i = 0; i < 20000; i++) {
          c += cls(words[i % words.length]);
          if (i === 9000) words = ['dd', 'ccc'];
          if (i === 15000) words.push(1.5, undefined, 'bb');
        }
        log.push(c);
        const lists = [['a', 'bb'], ['ccc', 'zz', 'dd', 'a'], [, 'bb', 'a'], ['dd']];
        let g = lists[0];
        let d = 0;
        for (let k = 0; k < 8; k++) {
          for (let i = 0; i < 3000; i++) d += cls(g[i % g.length]);
          g = lists[k & 3];
          if (k === 5) lists[3][1] = 'a';
        }
        log.push(d);
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "BadOp:bad 9|Error:op 9|loud 9|RangeError:in ctor 9|BadOp:bad 9|Error:op 9|loud 9|RangeError:in ctor 9|2455080|2|42597|43500\n",
    );
}

#[test]
fn for_in_enumeration() {
    let source = r#"
        const log = [];
        const base = { p: 1, q: 2 };
        const child = Object.create(base);
        child.r = 3;
        child.s = 4;
        function walk(o) { let s = 0; for (const k in o) s += o[k] * k.charCodeAt(0) + (k in o ? 1 : 0); return s; }
        let t = 0;
        for (let i = 0; i < 4000; i++) {
            t += walk(child);
            if (i === 1000) base.p = 10;
            if (i === 1500) child.p = 100;
            if (i === 1600) delete child.p;
            if (i === 2000) Object.defineProperty(base, 'q', { get() { log.push('getq'); return 5; }, enumerable: true, configurable: true });
            if (i === 2002) Object.defineProperty(base, 'q', { value: 7, enumerable: false, configurable: true });
            if (i === 2500) Object.setPrototypeOf(child, { z: 9, p: -1 });
            if (i === 3000) Object.setPrototypeOf(child, base);
            if (i === 3500) base.w = 6;
        }
        log.push(t);
        // Deletion and addition during iteration.
        const o = { a: 1, b: 2, c: 3, d: 4 };
        const seen = [];
        for (let i = 0; i < 300; i++) {
            const x = Object.create(o);
            x.e = 5; x.f = 6;
            for (const k in x) {
                if (i === 299) seen.push(k);
                if (i === 299 && k === 'e') { delete o.c; delete x.f; x.g = 7; o.h = 8; }
            }
        }
        log.push(seen.join(''));
        // A proxy prototype, a shadowing non-enumerable own key.
        const px = Object.create(new Proxy({ m: 1 }, { get(tg, k, r) { if (k === 'm') log.push('trap'); return Reflect.get(tg, k, r); } }));
        px.n = 2;
        let ps = '';
        for (let i = 0; i < 2; i++) for (const k in px) ps += k + px[k];
        const sh = Object.create({ u: 1, v: 2 });
        Object.defineProperty(sh, 'u', { value: 9, enumerable: false });
        let ss = '';
        for (let i = 0; i < 300; i++) { ss = ''; for (const k in sh) ss += k + sh[k]; }
        log.push(ps, ss);
        console.log(log.join('|'));
    "#;
    same_everywhere(source, WANT_FORIN);
}
const WANT_FORIN: &str = "getq|getq|8444636|eabd|trap|trap|n2m1n2m1|v2\n";

/// [`same_everywhere`], and under the collector's verification with
/// frequent collections (an eager JIT).
fn same_everywhere_gc(source: &str, want: &str) {
    same_everywhere(source, want);
    let (got, err) = run(
        source,
        &[
            ("KATAAN_JIT", "eager"),
            ("KATAAN_GC_VERIFY", "panic"),
            ("KATAAN_GC_THRESHOLD", "256"),
        ],
    );
    assert_eq!(got, want, "gc verify: stderr: {err}");
}

/// Recursive bodies whose only global accesses are reads outside loops
/// (each read checks the binding epoch itself, `global_persist::
/// epoch_direct_enabled`) while the bindings change under them: a new
/// value, a getter on the global object, a deleted and re-added property,
/// a `var` declared by later script text. And bodies that never read their
/// `this` (the native-call entry skips storing it).
#[test]
fn call_heavy_global_reads_and_unread_this() {
    let source = r#"
        const log = [];
        function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
        function tw(n) { return n < 1 ? base : tw(n - 1) + step; }
        var base = 1, step = 2;
        let acc = 0;
        for (let r = 0; r < 40; r++) acc = (acc + fib(12) + tw(8)) | 0;
        log.push(acc);
        // The binding's value changes: the read sees it at once.
        const realFib = fib;
        fib = function (n) { log.push('swapped ' + n); return 7; };
        log.push(realFib(3));
        fib = realFib;
        step = 5; log.push(tw(3));
        // A new global binding, then a getter on the global object.
        globalThis.extra = 1;
        function readsExtra(n) { return n < 1 ? extra : readsExtra(n - 1) + extra; }
        for (let r = 0; r < 30; r++) acc = (acc + readsExtra(5)) | 0;
        log.push(acc);
        let calls = 0;
        Object.defineProperty(globalThis, 'extra', { get() { calls++; return 10; }, configurable: true });
        log.push(readsExtra(3), calls);
        delete globalThis.extra;
        try { readsExtra(2); } catch (e) { log.push(e.constructor.name); }
        globalThis.extra = 3;
        log.push(readsExtra(2));
        // Declared by later script text (indirect eval): a new global binding.
        function later(n) { return n < 1 ? (typeof lateVar) : later(n - 1); }
        for (let r = 0; r < 30; r++) later(3);
        (0, eval)('var lateVar = 1;');
        log.push(later(3));
        // A lexical global declared by later script text shadows nothing it reads.
        function lex(n) { return n < 1 ? (typeof lateLet === 'undefined' ? 'u' : lateLet) : lex(n - 1); }
        for (let r = 0; r < 30; r++) lex(2);
        (0, eval)('globalThis.lateLet = "prop";');
        log.push(lex(2));
        // `this` the body never reads, under sloppy and strict calls.
        function noThis(n) { return n < 2 ? n : noThis(n - 1) + noThis(n - 2); }
        let t = 0;
        for (let r = 0; r < 30; r++) t += noThis.call({ k: r }, 10) + noThis.call(r, 9) + noThis(8);
        log.push(t);
        const o = { m(n) { return n < 2 ? 1 : this.m(n - 1) + o.m(n - 2); }, k(n) { return n < 2 ? 1 : o.k(n - 1) + o.k(n - 2); } };
        let u = 0;
        for (let r = 0; r < 30; r++) u += o.m(9) + o.k(9);
        log.push(u);
        console.log(log.join('|'));
    "#;
    let want = "6440|swapped 2|swapped 1|14|16|6620|40|4|ReferenceError|9|number|prop|3300|3300\n";
    same_everywhere_gc(source, want);
}

/// A polymorphic method call whose inherited method several receiver
/// layouts reach (the inlined guard's further memos per way, `call_seq::
/// InlineEmit::alt_memos`), with the method replaced, shadowed by a
/// subclass's own and by an accessor, an instance's own `area`, a receiver
/// whose prototype changed, and a throw from one way mid-loop.
#[test]
fn run_proved_method_guards() {
    // Inlined method guards proved once per run of a loop's fast version
    // whose method reads and type tests store nothing: a getter that swaps a
    // guarded method mid-run, and a type test that fails part way.
    let source = r#"
        const log = [];
        class Vec { constructor(x, y) { this.x = x; this.y = y; }
          getX() { return this.x; } getY() { return this.y; }
          dot(o) { return this.getX() * o.getX() + this.getY() * o.getY(); }
          scale(k) { return k * this.getX(); } }
        class Acc { constructor() { this.s = 0; } add(v) { this.s = (this.s + v) | 0; return this; } get() { return this.s; } }
        function run(n, acc) {
          const a = new Vec(1, 2), b = new Vec(3, 4);
          for (let i = 0; i < n; i++) { acc.add(a.dot(b) + a.scale(i & 7)); }
          return acc.get();
        }
        let total = 0;
        for (let r = 0; r < 60; r++) total = (total + run(2000, new Acc())) | 0;
        log.push(total);
        // The method lookup becomes a getter that swaps a guarded method mid-run.
        const addImpl = Acc.prototype.add;
        let calls = 0;
        const origGetX = Vec.prototype.getX;
        Object.defineProperty(Acc.prototype, 'add', {
          configurable: true,
          get() {
            calls++;
            if (calls === 700) Vec.prototype.getX = function () { return 100; };
            if (calls === 1400) Vec.prototype.getX = origGetX;
            if (calls === 2100) Vec.prototype.dot = function () { return -1; };
            return addImpl;
          },
        });
        log.push(run(3000, new Acc()), calls);
        // The loop counter not a plain primitive part way (`i & 7`'s type test).
        const big = { valueOf() { log.push('vo'); return 3; } };
        function run2(n, acc, k) {
          const a = new Vec(1, 2), b = new Vec(3, 4);
          for (let i = 0; i < n; i++) { acc.add(a.dot(b) + a.scale((i === 5 ? k : i) & 7)); }
          return acc.get();
        }
        log.push(run2(1000, new Acc(), big), run2(1000, new Acc(), 2));
        console.log(log.join('|'));
    "#;
    same_everywhere(source, "1740000|7273534|3000|vo|2498|2497\n");
}

/// Run-proved guards of calls nested in an inlined body (`dot`'s
/// `this.getX()` and `o.getY()` inside `acc.add(a.dot(b) + …)`): a nested
/// receiver that alternates classes, or objects one of which gets its own
/// method part way (not proved: its register varies), a throw from a nested inlined method
/// part way through a run (its frames as node reports them), nested
/// methods replaced between runs (on the prototype, on the prototype's
/// prototype, deleted) and by a getter part way through one.
#[test]
fn run_proved_nested_guards() {
    let source = r#"
        const log = [];
        class Vec { constructor(x, y) { this.x = x; this.y = y; this.w = null; }
          getX() { return this.x; } getY() { return this.y; } getW() { return this.w.v; }
          dot(o) { return this.getX() * o.getX() + this.getY() * o.getY(); }
          dota(o) { return this.getX() * o.getX() + this.getY() * o.getY(); }
          dotb(o) { return this.getX() * o.getX() + this.getY() * o.getY(); }
          dotw(o) { return this.getX() * o.getW() + this.getY() * o.getY(); }
          scale(k) { return k * this.getX(); } }
        class Vec2 extends Vec { getX() { return -this.x; } }
        class Acc { constructor() { this.s = 0; } add(v) { this.s = (this.s + v) | 0; return this; } get() { return this.s; } }
        // A nested receiver alternating between classes.
        function alt(n) {
          const a = new Vec(1, 2), bs = [new Vec(3, 4), new Vec2(5, 6)], acc = new Acc();
          for (let i = 0; i < n; i++) { acc.add(a.dota(bs[i & 1]) + a.scale(i & 7)); }
          return acc.get();
        }
        // A nested receiver alternating between objects of one class, one of
        // which gets its own method part way.
        const bs2 = [new Vec(3, 4), new Vec(5, 6)];
        function alt2(n) {
          const a = new Vec(1, 2), acc = new Acc();
          for (let i = 0; i < n; i++) { acc.add(a.dotb(bs2[i & 1]) + a.scale(i & 7)); }
          return acc.get();
        }
        // A throw from a nested inlined method part way through a run.
        function thr(n, ws) {
          const a = new Vec(1, 2), b = new Vec(3, 4), acc = new Acc();
          try {
            for (let i = 0; i < n; i++) { b.w = ws[i]; acc.add(a.dotw(b) + a.scale(i & 7)); }
          } catch (e) {
            const names = String(e.stack).split('\n').slice(1, 4).map(l => (/at (\S+)/.exec(l) || [])[1]);
            return e.constructor.name + ':' + names.join(',') + ':' + acc.get();
          }
          return acc.get();
        }
        // Nested methods changed between runs, and by a getter part way through one.
        function run(n, acc) {
          const a = new Vec(1, 2), b = new Vec(3, 4);
          for (let i = 0; i < n; i++) { acc.add(a.dot(b) + a.scale(i & 7)); }
          return acc.get();
        }
        const ws = []; for (let i = 0; i < 1000; i++) ws.push({ v: i & 3 });
        const ws2 = ws.slice(); ws2[993] = undefined;
        const origY = Vec.prototype.getY, origX = Vec.prototype.getX;
        let total = 0;
        for (let r = 0; r < 60; r++) {
          total = (total + alt(1000) + alt2(1000) + thr(1000, ws) + run(1000, new Acc())) | 0;
          if (r === 20) bs2[1].getX = function () { return 1000; };
          if (r === 30) Vec.prototype.getY = function () { return 3 * this.y; };
          if (r === 40) Object.setPrototypeOf(Vec.prototype, { getY() { return 11; } });
          if (r === 41) delete Vec.prototype.getY;
          if (r === 50) { Vec.prototype.getY = origY; Object.setPrototypeOf(Vec.prototype, Object.prototype); }
        }
        log.push(total, thr(1000, ws2));
        const addImpl = Acc.prototype.add;
        let calls = 0;
        Object.defineProperty(Acc.prototype, 'add', {
          configurable: true,
          get() {
            calls++;
            if (calls === 500) Object.defineProperty(Vec.prototype, 'getY', { configurable: true, get() { return () => 5; } });
            if (calls === 900) Object.defineProperty(Vec.prototype, 'getY', { configurable: true, writable: true, value: origY });
            if (calls === 1300) Vec.prototype.getX = function () { return 9; };
            if (calls === 1700) Vec.prototype.getX = origX;
            return addImpl;
          },
        });
        log.push(run(2000, new Acc()), calls);
        console.log(log.join('|'));
    "#;
    same_everywhere(
        source,
        "30052500|TypeError:Vec.getW,Vec.dotw,thr:12904|78200|2000\n",
    );
}

/// An inlined call's primitives test (`Op::PlainPrims`, before `a.scale(i
/// & 7)`) on a register a promoted loop keeps in an SSE or int register:
/// the loop counter starting as an object with `valueOf` or a string, in
/// a loop with a speculative version and in one that calls, and a register
/// holding values of every kind.
#[test]
fn primitives_test_of_promoted_registers() {
    let source = r#"
        const log = [];
        class V { constructor(x) { this.x = x; } scale(k) { return k * this.x; } }
        // The guarded argument's register is the loop counter, promoted.
        function f(n, k0) {
          const a = new V(2); let s = 0;
          for (let i = k0; i < n; i++) { s = (s + a.scale(i & 7)) | 0; }
          return s;
        }
        // The same in a loop that calls (no speculative version).
        function g(n, k0, out) {
          const a = new V(3); let s = 0;
          for (let i = k0; i < n; i++) { s = (s + a.scale(i & 7)) | 0; out.push(s & 1); }
          return s;
        }
        // A promoted register holding values of several kinds.
        function h(n, vals) {
          const a = new V(5); let s = 0;
          for (let i = 0; i < n; i++) { const x = i % 5 === 0 ? vals[i % vals.length] : i; s = (s + a.scale(x & 7)) | 0; }
          return s;
        }
        const obj = { valueOf() { log.push('vo'); return 6; } };
        const vals = ['3', obj, 2.5, true, null, 9n === 9n ? 4 : 0, -0, '12'];
        let t = 0;
        for (let r = 0; r < 300; r++) {
          const out = [];
          t = (t + f(500, r === 200 ? obj : r === 201 ? '5' : 0) + g(300, r === 250 ? obj : 1, out) + out.length + h(400, vals)) | 0;
        }
        console.log(t, log.length, log.slice(0, 3).join(','));
    "#;
    same_everywhere(source, "4052600 3006 vo,vo,vo\n");
}

/// Receiver tests (`RequireObjectCoercible`) a speculative loop's fast
/// versions make once, on entry, for registers no op of the loop writes:
/// an outer or inner receiver `undefined` or `null` from the start (the
/// plain copy throws node's error), and a receiver the loop writes, still
/// tested where it is used.
#[test]
fn receivers_tested_on_entry() {
    let source = r#"
        const log = [];
        class Vec { constructor(x, y) { this.x = x; this.y = y; }
          getX() { return this.x; } getY() { return this.y; }
          dot(o) { return this.getX() * o.getX() + this.getY() * o.getY(); } }
        class Acc { constructor() { this.s = 0; } add(v) { this.s = (this.s + v) | 0; return this; } }
        // Receivers no op of the loop writes: checked once per run of its fast
        // version. `undefined` or `null` from the start, or as the inner one.
        function run(n, a, b, acc) {
          for (let i = 0; i < n; i++) { acc.add(a.dot(b) + i); }
          return acc.s;
        }
        // A receiver the loop writes: checked where it is used.
        function swapper(n, vs) {
          const acc = new Acc();
          let a = vs[0];
          for (let i = 0; i < n; i++) { acc.add(a.dot(vs[1])); a = vs[i & 3]; }
          return acc.s;
        }
        function attempt(f) {
          try { return f(); } catch (e) { return e.constructor.name + ': ' + e.message; }
        }
        const v1 = new Vec(1, 2), v2 = new Vec(3, 4);
        let t = 0;
        for (let r = 0; r < 300; r++) {
          t = (t + run(500, v1, v2, new Acc())) | 0;
          if (r === 100) log.push(attempt(() => run(500, undefined, v2, new Acc())));
          if (r === 101) log.push(attempt(() => run(500, v1, null, new Acc())));
          if (r === 102) log.push(attempt(() => run(500, v1, v2, null)));
          if (r === 103) log.push(attempt(() => run(0, undefined, undefined, undefined)));
          if (r === 200) log.push(attempt(() => swapper(500, [v1, v2, v1, v2])));
          if (r === 201) log.push(attempt(() => swapper(500, [v1, v2, v1, undefined])));
        }
        log.push(t);
        console.log(log.join('\n'));
    "#;
    same_everywhere(
        source,
        concat!(
            "TypeError: Cannot read properties of undefined (reading 'dot')\n",
            "TypeError: Cannot read properties of null (reading 'getX')\n",
            "TypeError: Cannot read properties of null (reading 'add')\n",
            "TypeError: Cannot read properties of undefined (reading 's')\n",
            "8986\n",
            "TypeError: Cannot read properties of undefined (reading 'dot')\n",
            "39075000\n",
        ),
    );
}

#[test]
fn polymorphic_inherited_method_memos() {
    let source = r#"
        const log = [];
        class Shape { constructor(id) { this.id = id; } area() { return 1; } }
        class Rect extends Shape { constructor(id, w) { super(id); this.w = w; } area() { return this.w * 2; } }
        class Square extends Rect { constructor(id, w) { super(id, w); this.kind = 2; } }
        class Plain extends Rect {}
        class Tall extends Rect { constructor(id, w) { super(id, w); this.h = 3; this.d = 4; } }
        class Circle extends Shape { constructor(id, r) { super(id); this.r = r; } area() { return this.r * 3; } }
        function make(i) {
          switch (i % 5) {
            case 0: return new Rect(i, i & 7);
            case 1: return new Square(i, i & 3);
            case 2: return new Circle(i, i & 5);
            case 3: return new Plain(i, 2);
            default: return new Tall(i, 1);
          }
        }
        function total(n, from) { let s = 0; for (let i = from; i < from + n; i++) s = (s + make(i).area()) | 0; return s; }
        log.push(total(4000, 0));
        // The inherited method replaced on the prototype the memos read.
        const realArea = Rect.prototype.area;
        Rect.prototype.area = function () { return 100; };
        log.push(total(10, 0));
        Rect.prototype.area = realArea;
        log.push(total(10, 0));
        // One subclass gets its own method; then an accessor.
        Square.prototype.area = function () { return -1; };
        log.push(total(10, 0));
        delete Square.prototype.area;
        log.push(total(10, 0));
        let got = 0;
        Object.defineProperty(Plain.prototype, 'area', { get() { got++; return () => 1000; }, configurable: true });
        log.push(total(10, 0), got);
        delete Plain.prototype.area;
        // An instance with its own `area`, and a receiver whose prototype changes.
        const odd = new Rect(1, 1); odd.area = () => 5;
        const moved = new Square(2, 2); Object.setPrototypeOf(moved, Circle.prototype); moved.r = 7;
        let s = 0;
        for (let i = 0; i < 2000; i++) { s = (s + make(i).area()) | 0; if (i % 500 === 0) s = (s + odd.area() + moved.area()) | 0; }
        log.push(s);
        // Throwing method on one class mid-loop.
        Circle.prototype.area = function () { if (this.id === 1502) throw new Error('boom ' + this.id); return 0; };
        try { log.push(total(3000, 0)); } catch (e) { log.push(e.message); }
        console.log(log.join('|'));
    "#;
    let want = "18800|815|43|35|43|2035|2|9504|boom 1502\n";
    same_everywhere_gc(source, want);
}

/// The legacy `f.caller` across compiled activations that keep no record:
/// strict callees (entered headerless, counted only lazily, before they
/// run Rust code or push a header: `call_seq::HIDDEN_BYTE`), functions
/// inlined into themselves whose calls leave the inlined activation pending
/// (`call_seq::hl_from_inlined_enabled`), and sloppy recursion reading
/// `caller` at the bottom. A sloppy function called from a strict one sees
/// `null`, from a sloppy one that function — as the interpreter answers.
#[test]
fn legacy_caller_across_headerless_activations() {
    let source = r#"
        const log = [];
        function probe() { return probe.caller === null ? 'null' : probe.caller.name; }
        function strictRec(n) { 'use strict'; return n < 1 ? probe() : strictRec(n - 1); }
        function strictHelp(n) { 'use strict'; const a = [n].map(x => x + 1); return n < 1 ? probe() + a[0] : strictHelp(n - 1); }
        function sloppyRec(n) { return n < 1 ? probe() : sloppyRec(n - 1); }
        function viaStrict(n) { return strictRec(n); }
        function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
        function sfib(n) { 'use strict'; return n < 2 ? (n === 1 && probe() === 'null' ? 1 : 0) : sfib(n - 1) + sfib(n - 2); }
        function mixed(n) { return n < 1 ? probe() : (n & 1 ? strictMid(n - 1) : mixed(n - 1)); }
        function strictMid(n) { 'use strict'; return mixed(n); }
        function deep(n) { 'use strict'; return n < 1 ? sloppyRec(2) : deep(n - 1); }
        function selfProbe(n) { return n < 1 ? probe() + ':' + (selfProbe.caller === null ? 'null' : selfProbe.caller.name) : selfProbe(n - 1); }
        const out = new Map();
        for (let r = 0; r < 300; r++) {
          const row = [strictRec(r & 7), strictHelp(r & 3), sloppyRec(r & 7), viaStrict(r & 3),
            fib(12), sfib(10), mixed(r & 7), deep(r & 3), selfProbe(r & 3), probe()];
          const k = row.join(',');
          out.set(k, (out.get(k) || 0) + 1);
        }
        for (const [k, v] of out) log.push(k + ' x' + v);
        console.log(log.join('\n'));
    "#;
    let want = "null,null1,sloppyRec,null,144,55,mixed,sloppyRec,selfProbe:null,null x75\n\
                null,null1,sloppyRec,null,144,55,mixed,sloppyRec,selfProbe:selfProbe,null x225\n";
    same_everywhere_gc(source, want);
    for envs in [
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_LAZYHID", "0")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_HLINL", "0")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_SELFINL", "0")][..],
    ] {
        let (got, err) = run(source, envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// A store through a view over an immutable `ArrayBuffer` writes nothing (it
/// throws) on every tier: compiled code's inline element store — walked or
/// hoisted out of a loop — leaves such a view to the helper, even after the
/// same site warmed up on ordinary views.
#[test]
fn immutable_buffer_view_stores() {
    let source = r#"
        const r = [];
        const f = new Float64Array(new ArrayBuffer(64).transferToImmutable());
        const m = new Float64Array(8);
        function store(a, n) { let c = 0; for (let i = 0; i < n; i++) { try { a[i & 7] = i; } catch (e) { c++; } } return c; }
        for (let k = 0; k < 20; k++) store(m, 10000);
        r.push(store(f, 100000), f.join(), m[7]);
        function store2(a, n) { for (let i = 0; i < n; i++) a[i & 3] = i & 255; }
        const u8 = new Uint8Array(4);
        for (let k = 0; k < 20; k++) store2(u8, 10000);
        const u = new Uint8Array(new ArrayBuffer(4).transferToImmutable());
        try { store2(u, 100000); r.push('noThrow'); } catch (e) { r.push(e.constructor.name); }
        r.push(u.join());
        const i32 = new Int32Array(new ArrayBuffer(16).transferToImmutable());
        function store3(n) { let c = 0; for (let i = 0; i < n; i++) { try { i32[i & 3] = i; } catch (e) { c++; } } return c; }
        r.push(store3(200000), i32.join());
        console.log(r.join(' '));
    "#;
    same_everywhere(
        source,
        "100000 0,0,0,0,0,0,0,0 9999 TypeError 0,0,0,0 200000 0,0,0,0\n",
    );
}
