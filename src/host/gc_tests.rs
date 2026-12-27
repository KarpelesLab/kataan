//! The host runtime's own nested runs collect garbage: a deferred group's
//! preludes (`super::lazy`), a lazily loaded `node:` module and its factory
//! (`super::nodelib`), and scripts the host runs from inside a call
//! (`super::cjs::run_source`, `super::support::run_prelude`) — while every
//! value the calls below them hold survives. Also run under
//! `KATAAN_GC_THRESHOLD=256 KATAAN_GC_VERIFY=panic`.

use crate::nanbox::NanBox;
use crate::nbexec::Interp;
use crate::parser::Parser;
use alloc::format;
use alloc::string::String;

/// A loop allocating 400k short-lived objects (20k under
/// `KATAAN_GC_VERIFY`, which keeps every swept one and checks no bound).
fn churn() -> String {
    let n = if verifying() { 20_000 } else { 400_000 };
    format!("for (var _i = 0; _i < {n}; _i++) {{ var _t = {{ k: _i }}; }}")
}

/// Whether `KATAAN_GC_VERIFY` is on (swept objects are kept: nothing
/// shrinks).
fn verifying() -> bool {
    std::env::var_os("KATAAN_GC_VERIFY").is_some()
}

fn run_on(interp: &mut Interp, src: &str) -> String {
    let program = Parser::parse_program(src).expect("parse");
    let program: &'static crate::ast::Program =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(program));
    match interp.run(program) {
        Ok(v) => interp.display(v),
        Err(e) => {
            let t = interp.exec_error_to_thrown(e, crate::nbexec::ErrorPhase::Runtime);
            panic!("{}: {}", t.name, t.message)
        }
    }
}

/// The CLI's host runtime: everything deferred that can be (`lazy::install`),
/// the CommonJS loader and its `node:` registry installed unless
/// `defer_process`; plus `gcCycles()`, the number of collections run so far
/// (a host function: calling it collects nothing).
fn cli_interp(defer_process: bool) -> Interp {
    let mut interp = Interp::new();
    let _ = super::lazy::install(&mut interp, defer_process);
    if !defer_process {
        let _ = super::cjs::install(&mut interp);
    }
    let f = interp.register_fn("gcCycles", 0, |cx, _this, _args| {
        Ok(NanBox::number(f64::from(
            cx.interp_mut().realm().gc_cycle_count(),
        )))
    });
    interp.with_ctx(|cx| {
        let g = cx.global();
        cx.set_property(g, "gcCycles", f).expect("define gcCycles");
    });
    interp
}

/// Every lazily loaded `node:` module (its script run and its factory's
/// call) loads from a function, `require`'s path, with a threshold pinned
/// below what a load allocates and the trigger already due as the load
/// starts (the caller's garbage); the caller's values, the loaded
/// modules and the registry survive. The loads collect: between the two
/// `gcCycles()` probes nothing but the load reaches a VM safepoint (a loop
/// back-edge, a run's end), so the collections counted there ran inside it — through
/// its rooted run, the factory's rooted call and the modules it loads in
/// turn. (Before, a load never collected: 0 for each.)
#[test]
fn a_lazy_node_module_load_collects() {
    for (name, ..) in super::nodelib::LAZY {
        if !super::nodelib::lazy_built(name) {
            continue;
        }
        let mut interp = cli_interp(false);
        run_on(
            &mut interp,
            "var cjs = __kataan_cjs;
             function load(n) {
               var keep = { v: 42, deep: [{ s: n }] };
               // (Garbage made with no safepoint: the trigger is due when
               // the load starts, however little the load allocates.)
               JSON.parse('[' + '{},'.repeat(99) + '{}]');
               var c0 = gcCycles();
               var m = cjs.builtin(n);
               var c1 = gcCycles();
               return [keep.v, keep.deep[0].s, m === cjs.builtin(n),
                       typeof m === 'object' || typeof m === 'function', c1 - c0].join();
             }
             0",
        );
        interp.realm_mut().pin_gc_threshold(64);
        let got = run_on(&mut interp, &format!("load({name:?})"));
        let (head, ran) = got.rsplit_once(',').expect("result");
        assert_eq!(head, format!("42,{name},true,true"), "node:{name}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "node:{name}");
        let ran: u32 = ran.parse().expect("count");
        assert!(ran > 0, "node:{name}: no collection while it loaded");
        // (Its exports work after the collections.)
        let keys = run_on(
            &mut interp,
            &format!("Object.keys(cjs.builtin({name:?})).length > 0"),
        );
        assert_eq!(keys, "true", "node:{name}");
    }
}

/// The deferred groups install from inside host calls — a global's trigger
/// getter or setter, `process`'s proxy traps — and their preludes collect
/// when that call is reached from a VM call, a member access or a bare
/// global read (`crypto`) with nothing unrooted between: at their loops'
/// back-edges, and at each run's end (a straight-line prelude: the
/// `AbortController` one, the `process` group's modules). What the calls
/// below hold survives: the caller's locals, the trap's target and
/// arguments (the proxy is off `process`'s chain by then), a setter's
/// value. `touch` triggers the install; `check` uses what it installed
/// afterwards.
#[test]
fn deferred_group_installs_collect_and_keep_what_their_callers_hold() {
    for (i, (touch, check, want)) in [
        ("globalThis.crypto", "typeof r.getRandomValues", "function"),
        ("crypto", "typeof r.subtle.digest", "function"),
        ("globalThis.Response", "typeof new r('x').text", "function"),
        (
            "globalThis.ReadableStream",
            "typeof new r().getReader",
            "function",
        ),
        (
            "globalThis.DOMException",
            "new r('m', 'AbortError').name",
            "AbortError",
        ),
        (
            "globalThis.AbortController",
            "typeof new r().signal",
            "object",
        ),
        (
            "globalThis.MessageChannel",
            "typeof new r().port1",
            "object",
        ),
        ("process.on", "typeof r", "function"),
        ("'exitCode' in process", "r", "true"),
        ("(process.exitCode = 0)", "process.exitCode", "0"),
        ("(globalThis.fetch = 7)", "globalThis.fetch", "7"),
    ]
    .iter()
    .enumerate()
    {
        let mut interp = cli_interp(true);
        run_on(
            &mut interp,
            &format!(
                "function f() {{
                   var keep = {{ v: 42, deep: [{{ s: 'k' }}] }};
                   // (Garbage made with no safepoint: the trigger is due.)
                   JSON.parse('[' + '{{}},'.repeat(99) + '{{}}]');
                   var c0 = gcCycles();
                   var r = {touch};
                   var c1 = gcCycles();
                   return [keep.v, keep.deep[0].s, {check}, c1 - c0].join();
                 }}
                 0"
            ),
        );
        interp.realm_mut().pin_gc_threshold(64);
        let got = run_on(&mut interp, "f()");
        let (head, ran) = got.rsplit_once(',').expect("result");
        assert_eq!(head, format!("42,k,{want}"), "case {i}: {touch}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "case {i}: {touch}");
        let ran: u32 = ran.parse().expect("count");
        assert!(
            ran > 0,
            "case {i}: {touch}: no collection inside the install"
        );
    }
}

/// An ES module graph `require()` evaluates from inside its host call
/// collects while it runs — its module bodies, the CommonJS module it
/// imports and the ES module that one `require()`s in turn (a nested
/// call) — and what the caller and the graph hold survives.
#[test]
fn a_required_es_module_graph_collects() {
    let dir = std::env::temp_dir().join(format!("kataan-gc-require-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let churn = churn();
    for (name, body) in [
        (
            "a.mjs",
            format!("import b from './b.cjs';\n{churn}\nexport const v = b + 1;\n"),
        ),
        (
            "b.cjs",
            format!("const c = require('./c.mjs');\n{churn}\nmodule.exports = c.w * 2;\n"),
        ),
        ("c.mjs", format!("{churn}\nexport const w = [20][0];\n")),
    ] {
        std::fs::write(dir.join(name), body).expect("write module");
    }
    let from = dir.join("x.js");
    let mut interp = cli_interp(false);
    run_on(
        &mut interp,
        &format!(
            "function f() {{
               var keep = {{ v: 42, deep: [{{ s: 'k' }}] }};
               // (Garbage made with no safepoint: the trigger is due.)
               JSON.parse('[' + '{{}},'.repeat(99) + '{{}}]');
               var r = __kataan_cjs.createRequire({from:?});
               var c0 = gcCycles();
               var ns = r('./a.mjs');
               var c1 = gcCycles();
               return [keep.v, keep.deep[0].s, ns.v, c1 - c0].join();
             }}
             0",
            from = from.to_string_lossy()
        ),
    );
    interp.realm_mut().pin_gc_threshold(64);
    let got = run_on(&mut interp, "f()");
    let _ = std::fs::remove_dir_all(&dir);
    let (head, ran) = got.rsplit_once(',').expect("result");
    assert_eq!(head, "42,k,41");
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    let ran: u32 = ran.parse().expect("count");
    assert!(ran > 0, "no collection while the graph evaluated");
}

/// A heavy script the host runs from inside a call — through
/// `cjs::run_source` (the bundled modules' path) or `support::run_prelude`
/// (the preludes') — collects its own garbage, its caller's frame intact;
/// the never-collecting prelude path (`run_prelude_unrooted`) is the
/// contrast.
#[test]
fn a_heavy_nested_host_run_stays_bounded() {
    for how in ["source", "prelude", "unrooted"] {
        let mut interp = cli_interp(true);
        let f = interp.register_fn("nestedHost", 1, move |cx, _this, args| {
            let src = args.first().copied().unwrap_or(NanBox::undefined());
            let src = cx.to_string(src)?;
            let interp = cx.interp_mut();
            Ok(match how {
                "source" => match super::cjs::run_source(interp, &src, &[]) {
                    Ok(v) => v,
                    Err(e) => return Err(interp.exec_error_value(e)),
                },
                "prelude" => super::support::run_prelude(interp, "test", &src, &[]),
                _ => super::support::run_prelude_unrooted(interp, "test", &src),
            })
        });
        interp.with_ctx(|cx| {
            let g = cx.global();
            cx.set_property(g, "nestedHost", f).expect("define");
        });
        let out = run_on(
            &mut interp,
            &format!(
                "var CHURN = {:?};
                 function load(tag) {{
                   var keep = {{ v: 42, deep: [{{ s: tag }}] }};
                   var r = nestedHost(CHURN);
                   return [r, keep.v, keep.deep[0].s].join();
                 }}
                 load('a') + ';' + load('b')",
                format!("{} 'ran'", churn())
            ),
        );
        let peak = interp.realm().heap_high_water();
        assert_eq!(out, "ran,42,a;ran,42,b", "{how}");
        assert_eq!(interp.realm().gc_verify_hits(), 0, "{how}");
        if verifying() {
            continue;
        }
        if how == "unrooted" {
            assert!(peak > 400_000, "{how}: {peak} objects at once");
        } else {
            assert!(peak < 200_000, "{how}: {peak} objects at once");
        }
    }
}

/// The `node:vm` module, from the CLI runtime's registry.
const VM: &str = "var vm = __kataan_cjs.builtin('vm');";

/// A program that made a `node:vm` context goes on collecting (it never did
/// again once one existed), and what crosses the context boundary survives
/// the collections: an object passed in (the sandbox and what it holds),
/// objects the context's code made and returned or stored, a function of
/// the context called later from outside, the context's global proxy
/// (`this` / `globalThis` inside), its own intrinsics and its global
/// bindings.
#[test]
fn collection_goes_on_after_vm_create_context() {
    let mut interp = cli_interp(false);
    let out = run_on(
        &mut interp,
        &format!(
            "{VM}
             var box = {{ input: {{ n: 21 }}, out: [] }};
             var ctx = vm.createContext(box);
             vm.runInContext('function double() {{ var r = {{ v: input.n * 2, a: [input] }}; out.push(r); return r; }}' +
                             'var arr = [1, 2, 3]; var self = this; let hidden = {{ s: \"lex\" }};', ctx);
             var proxy = vm.runInContext('this', ctx);
             var double = ctx.double;
             var first = double();
             var c0 = gcCycles();
             {churn}
             var second = vm.runInContext('double()', ctx);
             {churn}
             var c1 = gcCycles();
             [first.v, second.v, box.out.length, box.out[0] === first, first.a[0] === box.input,
              ctx.arr.join('-'), Object.getPrototypeOf(ctx.arr) === Array.prototype,
              vm.runInContext('self === globalThis && globalThis === this && typeof Array', ctx),
              proxy === vm.runInContext('globalThis', ctx), proxy.input.n, 'out' in proxy,
              typeof proxy.Array, vm.runInContext('hidden.s', ctx),
              vm.runInContext('Object.getPrototypeOf(arr) === Array.prototype', ctx),
              c1 > c0].join()",
            churn = churn()
        ),
    );
    assert_eq!(
        out,
        "42,42,2,true,true,1-2-3,false,function,true,21,true,function,lex,true,true"
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    if !verifying() {
        let live = interp.realm().object_count();
        assert!(live < 250_000, "{live} live objects after 800k of garbage");
    }
}

/// A loop making `node:vm` contexts (a test runner's, a template engine's)
/// stays bounded: a context nothing references any more — not its sandbox,
/// its proxy, nor any function or object of its realm's — has its realm
/// freed, where every one (its whole set of built-ins) used to stay for
/// good. The contexts kept stay usable.
#[test]
fn a_loop_making_vm_contexts_stays_bounded() {
    let n = if cfg!(debug_assertions) || verifying() {
        300
    } else {
        10_000
    };
    let mut interp = cli_interp(false);
    let out = run_on(
        &mut interp,
        &format!(
            "{VM}
             var kept = [], fns = [];
             function make(i) {{
               var c = vm.createContext({{ i: i, log: [] }});
               var r = vm.runInContext('var x = {{ v: i, w: [i] }}; log.push(x); function get() {{ return x.v; }} x', c);
               if (r.v !== i || c.log[0] !== r) throw new Error('bad context ' + i);
               if (i % 1000 === 0) kept.push(c);
               if (i % 1000 === 500) fns.push(c.get);
             }}
             for (var i = 0; i < {n}; i++) make(i);
             [kept.map(function (c) {{ return vm.runInContext('x.w[0] + log.length', c); }}).join('+'),
              fns.map(function (f) {{ return f(); }}).join('+')].join('|')"
        ),
    );
    let kept: alloc::vec::Vec<String> =
        (0..n).step_by(1000).map(|i| format!("{}", i + 1)).collect();
    let fns: alloc::vec::Vec<String> = (500..n).step_by(1000).map(|i| format!("{i}")).collect();
    assert_eq!(out, format!("{}|{}", kept.join("+"), fns.join("+")));
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    let (live, slots) = interp.realm_counts();
    let held = kept.len() + fns.len();
    assert!(live >= held, "{live} realms alive, {held} held");
    if !verifying() && n >= 10_000 {
        assert!(live < held + 200, "{live} of {n} realms alive, {held} held");
        // (Slots are reused: as many as were alive at once between two full
        // collections, whose schedule bounds them, not `n`.)
        assert!(slots < n / 2, "{slots} realm slots for {n} contexts");
        let objects = interp.realm().object_count();
        assert!(
            objects < 1_000_000,
            "{objects} live objects after {n} contexts"
        );
    }
}

/// A `WeakMap` / `WeakSet` keyed by a `node:vm` context's sandbox (or
/// holding what its code made) no longer keeps the context's realm alive:
/// the tables are ephemeron tables now, so a loop making contexts and
/// filing each in one stays bounded, the entries kept intact.
#[test]
fn a_weakmap_keyed_by_vm_sandboxes_does_not_keep_their_realms() {
    let n = if cfg!(debug_assertions) || verifying() {
        300
    } else {
        5_000
    };
    let mut interp = cli_interp(false);
    let out = run_on(
        &mut interp,
        &format!(
            "{VM}
             var byBox = new WeakMap(), fns = new WeakSet(), kept = [];
             function make(i) {{
               var box = {{ i: i }};
               var c = vm.createContext(box);
               var get = vm.runInContext('(function () {{ return i; }})', c);
               byBox.set(box, {{ get: get, ctx: c }});
               fns.add(get);
               if (i % 500 === 0) kept.push(box);
             }}
             for (var i = 0; i < {n}; i++) make(i);
             kept.map(function (b) {{
               var e = byBox.get(b);
               return fns.has(e.get) && e.ctx === b ? e.get() : -1;
             }}).join('+')"
        ),
    );
    let kept: alloc::vec::Vec<String> = (0..n).step_by(500).map(|i| format!("{i}")).collect();
    assert_eq!(out, kept.join("+"));
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    let (live, _) = interp.realm_counts();
    assert!(live >= kept.len(), "{live} realms alive");
    if !verifying() && n >= 5_000 {
        assert!(
            live < kept.len() + 200,
            "{live} of {n} realms alive: the WeakMap kept them"
        );
    }
}

/// An in-memory module host for the tests below: specifiers are keys.
struct MemModules(alloc::collections::BTreeMap<String, String>);

impl crate::nbexec::module::ModuleHost for MemModules {
    fn resolve(&self, specifier: &str, _referrer: Option<&str>) -> Result<String, String> {
        Ok(String::from(specifier))
    }
    fn load(&self, key: &str) -> Result<String, String> {
        self.0
            .get(key)
            .cloned()
            .ok_or_else(|| format!("no module {key}"))
    }
}

/// A program that made a `node:vm` context first: a dynamically imported
/// module whose top level allocates heavily still collects, and so does
/// the context's own `importValue`-free work around it.
#[test]
fn a_dynamic_import_after_vm_create_context_collects() {
    let n = if verifying() { 20_000 } else { 400_000 };
    let lib = format!(
        "const sink = [];
         export let last;
         for (let i = 0; i < {n}; i++) {{ last = {{ i: i, list: [i] }}; sink[i & 1023] = last; }}"
    );
    let mut interp = cli_interp(false);
    interp.set_module_host(alloc::rc::Rc::new(MemModules(
        [(String::from("lib.mjs"), lib)].into_iter().collect(),
    )));
    run_on(
        &mut interp,
        &format!(
            "{VM}
             var ctx = vm.createContext({{ k: 21 }});
             vm.runInContext('var twice = k * 2;', ctx);
             import('lib.mjs').then(function (ns) {{
               globalThis.result = [ctx.twice, ns.last.list[0]].join();
             }});"
        ),
    );
    let peak = interp.realm().heap_high_water();
    assert_eq!(
        run_on(&mut interp, "globalThis.result"),
        format!("42,{}", n - 1)
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    assert!(
        verifying() || peak < 250_000,
        "{peak} objects at once: the module body did not collect"
    );
}

/// The host event loop's callbacks are jobs of a collecting loop: a timer
/// churning garbage collects inside, and the `FinalizationRegistry`
/// cleanups the collections owe run from the loop (they never did: no
/// cleanup ran once the script had returned, and nothing a timer made was
/// freed before the loop ended).
#[test]
fn host_loop_callbacks_collect_and_run_cleanups() {
    let (n, hold) = if verifying() {
        (2_000, 0)
    } else {
        (40_000, 150_000)
    };
    let churn = if verifying() { 20_000 } else { 1_000_000 };
    let mut interp = cli_interp(false);
    run_on(
        &mut interp,
        &format!(
            "var cleaned = 0, kept = {{ k: 'kept' }};
             var fr = new FinalizationRegistry(function () {{ cleaned++; }});
             var targets = [];
             (function () {{
               for (var i = 0; i < {n}; i++) {{ var o = {{ i: i }}; targets.push(o); fr.register(o, i); }}
             }})();
             fr.register(kept, 'kept');
             var turns = 4;
             function turn() {{
               targets = null;
               var held = [];
               for (var i = 0; i < {hold}; i++) held.push({{ i: i }});
               var sink = [];
               for (var i = 0; i < {churn}; i++) sink[i & 1023] = {{ i: i }};
               if (--turns > 0) setTimeout(turn, 0);
               else setTimeout(function () {{ globalThis.result = [cleaned, kept.k].join(); }}, 0);
             }}
             setTimeout(turn, 0);"
        ),
    );
    super::timers::run_event_loop(&mut interp).expect("loop");
    let peak = interp.realm().heap_high_water();
    assert_eq!(
        run_on(&mut interp, "globalThis.result"),
        format!("{n},kept")
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    assert!(
        verifying() || peak < 1_000_000,
        "{peak} objects at once: the timers did not collect"
    );
}

/// Runs `setup` (which defines `cb`'s users) in the CLI's runtime with
/// `churn(v)` defined — a loop of short-lived objects returning `v` —
/// then the event loop, and checks that `globalThis.result` is `expected`
/// and that the I/O callback's churn collected inside the callback: its
/// peak stays far below what it made (the callback is called by the loop
/// as a job, `timers::JobCall`, where it used to be a nested call that
/// held everything to the end).
fn io_callback_collects(setup: &str, expected: &str) {
    let n = if verifying() { 20_000 } else { 1_000_000 };
    let mut interp = cli_interp(false);
    run_on(
        &mut interp,
        &format!(
            "var node = __kataan_cjs;
             function churn(v) {{
               var sink = [];
               for (var i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i, a: [i] }};
               return v;
             }}
             {setup}"
        ),
    );
    super::timers::run_event_loop(&mut interp).expect("loop");
    let peak = interp.realm().heap_high_water();
    assert_eq!(run_on(&mut interp, "String(globalThis.result)"), expected);
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    assert!(
        verifying() || peak < 500_000,
        "{peak} objects at once: the I/O callback did not collect"
    );
}

/// A path to read: this crate's manifest, as a JS string literal.
fn manifest_literal() -> String {
    format!("{:?}", concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
}

#[test]
fn an_fs_read_file_callback_collects() {
    io_callback_collects(
        &format!(
            "node.builtin('fs').readFile({}, function (err, data) {{
               var kept = {{ len: data.length }};
               churn(0);
               globalThis.result = [err, kept.len > 0, data.toString().indexOf('[package]') >= 0].join();
             }});",
            manifest_literal()
        ),
        ",true,true",
    );
}

#[test]
fn an_fs_promises_continuation_collects() {
    io_callback_collects(
        &format!(
            "(async function () {{
               var data = await node.builtin('fs').promises.readFile({});
               churn(0);
               globalThis.result = data.toString().indexOf('[package]') >= 0;
             }})();",
            manifest_literal()
        ),
        "true",
    );
}

#[test]
fn a_zlib_callback_collects() {
    io_callback_collects(
        "var zlib = node.builtin('zlib');
         zlib.deflate(Buffer.from('collect me'), function (err, z) {
           churn(0);
           zlib.inflate(z, function (err2, back) {
             churn(0);
             globalThis.result = [err, err2, back.toString()].join();
           });
         });",
        ",,collect me",
    );
}

#[test]
fn a_dns_lookup_callback_collects() {
    io_callback_collects(
        "node.builtin('dns').lookup('localhost', function (err, address, family) {
           churn(0);
           globalThis.result = [err, typeof address, family === 4 || family === 6].join();
         });",
        ",string,true",
    );
}

#[test]
fn a_child_exit_callback_collects() {
    io_callback_collects(
        "var child = node.builtin('child_process')
               .spawn(process.execPath, ['--list', 'no_such_test_name']);
         child.on('error', function (e) { globalThis.result = 'error ' + e.message; });
         child.on('exit', function (code) {
           var kept = { code: code };
           churn(0);
           globalThis.result = typeof kept.code;
         });",
        "number",
    );
}

#[test]
fn a_net_data_callback_collects() {
    io_callback_collects(
        "var net = node.builtin('net');
         var server = net.createServer(function (s) {
           s.on('error', function () {});
           s.end('payload');
         });
         server.on('error', function (e) { globalThis.result = 'server ' + e.message; });
         server.listen(0, '127.0.0.1', function () {
           var got = [];
           var c = net.connect(server.address().port, '127.0.0.1');
           c.on('error', function (e) { globalThis.result = 'client ' + e.message; });
           c.on('data', function (d) { got.push(churn(d)); });
           c.on('end', function () {
             server.close();
             globalThis.result = Buffer.concat(got).toString();
           });
         });",
        "payload",
    );
}

/// A fresh directory for a test to watch (removed by the caller), as a JS
/// string literal.
fn scratch_dir(tag: &str) -> (std::path::PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("kataan-gc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let lit = format!("{:?}", dir.to_str().expect("utf-8 path"));
    (dir, lit)
}

/// `fs.watch`: a poll's events reach the listeners through one call the
/// loop makes (the JS side emits each).
#[test]
fn an_fs_watch_listener_collects() {
    let (dir, lit) = scratch_dir("watch");
    io_callback_collects(
        &format!(
            "var fs = node.builtin('fs'), done = false, kept = {{ k: 'kept' }};
             var w = fs.watch({lit}, function (type, name) {{
               if (done) return;
               done = true;
               var seen = {{ name: name }};
               churn(0);
               w.close();
               globalThis.result = [seen.name, kept.k].join();
             }});
             w.on('error', function (e) {{ globalThis.result = 'error ' + e.message; }});
             fs.writeFileSync({lit} + '/f.txt', 'x');"
        ),
        "f.txt,kept",
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A TLS server's `'handshakestart'` (a client's renegotiation): its
/// handlers run as the loop's job, and the reply held for them is flushed
/// afterwards (the renegotiation completes).
#[test]
fn a_tls_handshakestart_handler_collects() {
    let certs = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/node/net/certs/");
    io_callback_collects(
        &format!(
            "var tls = node.builtin('tls'), fs = node.builtin('fs');
             var read = function (f) {{ return fs.readFileSync({certs:?} + f); }};
             var kept = {{ k: 'kept' }}, starts = 0;
             var server = tls.createServer({{ key: read('key.pem'), cert: read('cert.pem'), maxVersion: 'TLSv1.2' }}, function (s) {{
               s.on('error', function (e) {{ globalThis.result = 'server ' + e.message; }});
               var own = s._onHandshakeStart;
               s._onHandshakeStart = function () {{
                 starts = churn(starts + 1);
                 return own.call(this);
               }};
               s.on('data', function (d) {{ s.write(d); }});
               s.on('end', function () {{ s.end(); }});
             }});
             server.on('error', function (e) {{ globalThis.result = 'listen ' + e.message; }});
             server.listen(0, '127.0.0.1', function () {{
               var c = tls.connect({{ port: server.address().port, host: '127.0.0.1', servername: 'localhost', ca: read('ca-cert.pem') }});
               c.on('error', function (e) {{ globalThis.result = 'client ' + e.message; }});
               c.once('secureConnect', function () {{
                 c.renegotiate({{}}, function (err) {{
                   c.end();
                   server.close();
                   globalThis.result = [err, starts > 0, kept.k].join();
                 }});
               }});
             }});"
        ),
        ",true,kept",
    );
}

/// A `MessagePort`'s `'message'` and `'close'`: the hub's dispatcher is
/// called by the loop.
#[test]
fn a_message_port_listener_collects() {
    io_callback_collects(
        "var wt = node.builtin('worker_threads');
         var ch = new wt.MessageChannel(), kept = { k: 'kept' }, got = [];
         ch.port2.on('message', function (m) {
           got.push(churn(m.v));
           ch.port1.close();
         });
         ch.port2.on('close', function () {
           churn(0);
           globalThis.result = [got.join(), kept.k].join();
         });
         ch.port1.postMessage({ v: 5 });",
        "5,kept",
    );
}

/// A worker's events on its parent (`'online'`, `'exit'`) and the message
/// it posts.
#[test]
fn a_worker_event_listener_collects() {
    io_callback_collects(
        "var wt = node.builtin('worker_threads');
         var kept = { k: 'kept' }, got = [];
         var w = new wt.Worker(\"require('worker_threads').parentPort.postMessage({ v: 7 })\", { eval: true });
         w.on('error', function (e) { globalThis.result = 'error ' + e.message; });
         w.on('online', function () { got.push(churn('online')); });
         w.on('message', function (m) { got.push(churn(m.v)); });
         w.on('exit', function (code) {
           var seen = { code: code };
           churn(0);
           globalThis.result = [got.join(' '), seen.code, kept.k].join();
         });",
        "online 7,0,kept",
    );
}

/// A signal's listener (`process.on('SIGUSR2')`), the process signalling
/// itself (by name: the numbers differ by platform).
#[cfg(unix)]
#[test]
fn a_signal_listener_collects() {
    io_callback_collects(
        "var kept = { k: 'kept' };
         // (A signal's source does not keep the loop alive.)
         var alive = setInterval(function () {}, 10);
         process.on('SIGUSR2', function onSig(name) {
           var seen = { name: name };
           churn(0);
           clearInterval(alive);
           process.removeListener('SIGUSR2', onSig);
           globalThis.result = [seen.name, kept.k].join();
         });
         process.kill(process.pid, 'SIGUSR2');",
        "SIGUSR2,kept",
    );
}

/// A `dgram` socket's `'message'` and `'close'`.
#[test]
fn a_dgram_message_listener_collects() {
    io_callback_collects(
        "var dgram = node.builtin('dgram');
         var s = dgram.createSocket('udp4'), kept = { k: 'kept' }, got = [];
         s.on('error', function (e) { globalThis.result = 'error ' + e.message; });
         s.on('message', function (m) {
           got.push(churn(m.toString()));
           s.close();
         });
         s.on('close', function () {
           churn(0);
           globalThis.result = [got.join(), kept.k].join();
         });
         s.bind(0, '127.0.0.1', function () {
           s.send('ping', s.address().port, '127.0.0.1');
         });",
        "ping,kept",
    );
}

/// A cluster worker's private listener (`clusterWorkerListen`): its
/// `'connection'` (a preamble naming the proxied peer) and `'close'`
/// events. The primitives are installed on a global of their own here.
#[test]
fn a_cluster_listener_event_collects() {
    let n = if verifying() { 20_000 } else { 1_000_000 };
    let mut interp = cli_interp(false);
    interp.with_ctx(|cx| {
        let o = cx.new_object();
        let h = crate::heap::Handle::from_raw(o.as_handle().expect("an object"));
        super::net::install(cx, h);
        super::cluster::install(cx, h);
        let g = cx.global();
        cx.set_property(g, "prims", o).expect("define prims");
    });
    run_on(
        &mut interp,
        &format!(
            "var node = __kataan_cjs, net = node.builtin('net');
             function churn(v) {{
               var sink = [];
               for (var i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i, a: [i] }};
               return v;
             }}
             var kept = {{ k: 'kept' }}, got = [], c;
             var res = prims.clusterWorkerListen(function (kind, aid, local, remote) {{
               got.push(churn(kind));
               if (kind === 'connection') {{
                 got.push(remote.port, local.port);
                 c.destroy();
                 prims.netServerClose(res.id);
               }} else {{
                 globalThis.result = [got.join(' '), kept.k].join();
               }}
             }});
             if (res.error) globalThis.result = 'listen ' + res.error;
             c = net.connect(res.port, '127.0.0.1', function () {{
               c.write('KCL1 ' + res.token + ' 127.0.0.1 1001 127.0.0.1 1002\\n');
             }});
             c.on('error', function () {{}});"
        ),
    );
    super::timers::run_event_loop(&mut interp).expect("loop");
    let peak = interp.realm().heap_high_water();
    assert_eq!(
        run_on(&mut interp, "String(globalThis.result)"),
        "connection 1001 1002 close,kept"
    );
    assert_eq!(interp.realm().gc_verify_hits(), 0);
    assert!(
        verifying() || peak < 500_000,
        "{peak} objects at once: the cluster listener's callback did not collect"
    );
}

/// A worker thread starts and exchanges messages with collection on in both
/// threads. Its startup installs the host runtime straight from Rust
/// (`super::install_all`): each installer's prelude run is then the
/// outermost run of the worker's interpreter, which collects, so what an
/// installer holds across it must be rooted (a `KATAAN_GC_VERIFY=panic`
/// worker once failed in `streams::install`, whose codec object was not).
/// The worker's message handler churns, and so does the parent's.
#[test]
fn a_worker_exchanges_messages_under_collection() {
    let n = if verifying() { 5_000 } else { 200_000 };
    let mut interp = cli_interp(false);
    run_on(
        &mut interp,
        &format!(
            "var wt = __kataan_cjs.builtin('worker_threads');
             var src = \"var p = require('worker_threads').parentPort;\" +
               \"p.on('message', function (m) {{\" +
               \"  var kept = {{ m: m }}, sink = [];\" +
               \"  for (var i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};\" +
               \"  p.postMessage({{ twice: kept.m * 2 }});\" +
               \"  if (m === 3) p.close();\" +
               \"}});\";
             var w = new wt.Worker(src, {{ eval: true }});
             var got = [];
             w.on('error', function (e) {{ globalThis.result = 'error ' + e.message; }});
             w.on('message', function (v) {{
               var kept = {{ v: v.twice }}, sink = [];
               for (var i = 0; i < {n}; i++) sink[i & 1023] = {{ i: i }};
               got.push(kept.v);
             }});
             w.on('exit', function (code) {{
               if (globalThis.result === undefined) globalThis.result = got.join() + ';' + code;
             }});
             w.postMessage(1); w.postMessage(2); w.postMessage(3);"
        ),
    );
    super::timers::run_event_loop(&mut interp).expect("loop");
    assert_eq!(run_on(&mut interp, "String(globalThis.result)"), "2,4,6;0");
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}

/// A worker that does nothing starts (installing its runtime) under
/// collection and exits cleanly.
#[test]
fn a_worker_starts_under_collection() {
    let mut interp = cli_interp(false);
    run_on(
        &mut interp,
        "var wt = __kataan_cjs.builtin('worker_threads');
         var w = new wt.Worker('1', { eval: true });
         var events = [];
         w.on('online', function () { events.push('online'); });
         w.on('error', function (e) { events.push('error ' + e.message); });
         w.on('exit', function (code) { events.push('exit ' + code); });",
    );
    super::timers::run_event_loop(&mut interp).expect("loop");
    assert_eq!(run_on(&mut interp, "events.join()"), "online,exit 0");
    assert_eq!(interp.realm().gc_verify_hits(), 0);
}
