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
