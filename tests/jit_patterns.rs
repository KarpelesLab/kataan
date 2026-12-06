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
