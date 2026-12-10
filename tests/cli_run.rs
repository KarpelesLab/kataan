//! The `kataan` command-line binary, run as a child process.
#![cfg(feature = "cli")]

use std::process::Command;

/// Runs `kataan run -e <source>` and returns (stdout, stderr, success).
fn run_e(source: &str) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", "-e", source])
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

/// An uncaught exception does not swallow what the program printed before
/// it: the earlier `console.log` lines reach stdout, the error reaches
/// stderr, and the exit status is a failure (all output was dropped).
#[test]
fn uncaught_throw_keeps_earlier_output() {
    let (stdout, stderr, ok) = run_e(
        r#"console.log("before"); (function () { console.log("in f"); throw new TypeError("boom"); })();"#,
    );
    assert_eq!(stdout, "before\nin f\n");
    assert!(stderr.contains("TypeError: boom"), "stderr: {stderr}");
    assert!(!ok);
}

/// A program that completes prints its output but, as Node, never its
/// completion value — a promise's included (not `[object Promise]`).
#[test]
fn completed_program_prints_output_not_completion() {
    let (stdout, _, ok) = run_e(r#"console.log("x"); 1 + 2"#);
    assert_eq!(stdout, "x\n");
    assert!(ok);
    let (stdout, _, ok) = run_e(r#"Promise.resolve(1).then((v) => console.log("then", v))"#);
    assert_eq!(stdout, "then 1\n");
    assert!(ok);
    let dir = fixture_dir(
        "completion",
        &[(
            "p.js",
            "console.log('a');\nnew Promise((r) => setTimeout(r, 1));\n",
        )],
    );
    let (stdout, stderr, ok) = run_file("run", &dir.join("p.js"));
    assert_eq!(stdout, "a\n", "stderr: {stderr}");
    assert!(ok);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `kataan run` does not expose the Test262 host hooks: they are harness
/// plumbing (`$262_IsHTMLDDA`, `$262_agent_start`, …), not language globals.
#[test]
fn no_test262_host_hooks_in_cli() {
    let (stdout, _, ok) = run_e(
        r#"console.log(Object.getOwnPropertyNames(globalThis).filter(function (n) { return n.indexOf("262") >= 0; }).join(), typeof $262_IsHTMLDDA, typeof $262_createRealm, typeof $262_agent_start)"#,
    );
    assert!(
        stdout.starts_with(" undefined undefined undefined\n"),
        "stdout: {stdout}"
    );
    assert!(ok);
}

/// Writes `files` (name, source) into a fresh directory for one test and
/// returns its path.
fn fixture_dir(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("kataan-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create fixture dir");
    for (name, src) in files {
        std::fs::write(dir.join(name), src).expect("write fixture");
    }
    dir
}

/// Runs `kataan <mode> <path>` from an unrelated working directory and returns
/// (stdout, stderr, success).
fn run_file(mode: &str, path: &std::path::Path) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([mode, path.to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

/// A `.mjs` file runs as an ES module under both `run` and `hostrun`: static
/// imports resolve next to it, bindings are live, and top-level await works.
#[test]
fn mjs_runs_as_module_graph() {
    let dir = fixture_dir(
        "mjs",
        &[
            (
                "main.mjs",
                "import { n, bump } from './dep.mjs';\nbump();\nconst m = await import('./dep.mjs');\nconsole.log(n, m.n, typeof this, await Promise.resolve('tla'));\n",
            ),
            (
                "dep.mjs",
                "export let n = 1;\nexport function bump() { n++; }\n",
            ),
        ],
    );
    for mode in ["run", "hostrun"] {
        let (stdout, stderr, ok) = run_file(mode, &dir.join("main.mjs"));
        assert_eq!(stdout, "2 2 undefined tla\n", "{mode} stderr: {stderr}");
        assert!(ok, "{mode}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A script's dynamic `import()` resolves relative to the script file, not to
/// the process working directory.
#[test]
fn script_dynamic_import_resolves_next_to_script() {
    let dir = fixture_dir(
        "dynimport",
        &[
            (
                "main.js",
                "import('./dep.mjs').then(m => console.log('got', m.v), e => console.log('failed', String(e)));\nvoid 0;\n",
            ),
            ("dep.mjs", "export const v = 'dep';\n"),
        ],
    );
    for mode in ["run", "hostrun"] {
        let (stdout, _, ok) = run_file(mode, &dir.join("main.js"));
        assert_eq!(stdout, "got dep\n", "{mode}");
        assert!(ok, "{mode}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `hostrun` reports an uncaught error by name and message (not as a raw
/// thrown handle), and a failing module keeps the output printed before it.
#[test]
fn hostrun_uncaught_error_is_readable() {
    let dir = fixture_dir(
        "hostthrow",
        &[
            ("a.js", "console.log('before'); null.x;\n"),
            (
                "b.js",
                "setTimeout(() => { throw new RangeError('late'); }, 0);\n",
            ),
            ("c.mjs", "console.log('m'); throw new TypeError('mod');\n"),
        ],
    );
    let (stdout, stderr, ok) = run_file("hostrun", &dir.join("a.js"));
    assert_eq!(stdout, "before\n");
    // (As Node reports it: the line, a caret, the stack.)
    assert!(
        stderr.contains("a.js:1\nconsole.log('before'); null.x;\n"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("TypeError: "), "stderr: {stderr}");
    assert!(!ok);
    let (_, stderr, ok) = run_file("hostrun", &dir.join("b.js"));
    assert!(
        stderr.contains("RangeError: late\n    at "),
        "stderr: {stderr}"
    );
    assert!(!ok);
    for mode in ["run", "hostrun"] {
        let (stdout, stderr, ok) = run_file(mode, &dir.join("c.mjs"));
        assert_eq!(stdout, "m\n", "{mode}");
        assert!(stderr.contains("TypeError: mod"), "{mode} stderr: {stderr}");
        assert!(!ok, "{mode}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.js` file with module syntax (a top-level `import`/`export`, or a
/// top-level `await` / `import.meta` that only parses as a module) runs as a
/// module, as Node's syntax detection does; a `.cjs` file never does.
#[test]
fn module_syntax_in_js_file_runs_as_module() {
    let dir = fixture_dir(
        "detect",
        &[
            (
                "static.js",
                "import { v } from './dep.mjs';\nconsole.log(v, this);\n",
            ),
            (
                "tla.js",
                "const m = await import('./dep.mjs');\nconsole.log(m.v, typeof import.meta.url);\n",
            ),
            ("plain.js", "console.log(typeof this, 'import'.length);\n"),
            ("c.cjs", "import { v } from './dep.mjs';\n"),
            ("dep.mjs", "export const v = 'dep';\n"),
        ],
    );
    for mode in ["run", "hostrun"] {
        let (stdout, stderr, ok) = run_file(mode, &dir.join("static.js"));
        assert_eq!(stdout, "dep undefined\n", "{mode} stderr: {stderr}");
        assert!(ok, "{mode}");
        let (stdout, stderr, ok) = run_file(mode, &dir.join("tla.js"));
        assert_eq!(stdout, "dep string\n", "{mode} stderr: {stderr}");
        assert!(ok, "{mode}");
        let (stdout, _, ok) = run_file(mode, &dir.join("plain.js"));
        assert_eq!(stdout, "object 6\n", "{mode}");
        assert!(ok, "{mode}");
        let (_, stderr, ok) = run_file(mode, &dir.join("c.cjs"));
        assert!(stderr.contains("SyntaxError"), "{mode} stderr: {stderr}");
        assert!(!ok, "{mode}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A missing import fails the run with a readable error, and a `file:` URL
/// specifier (built from the percent-encoded `import.meta.url`) loads the
/// same module instance as the relative path.
#[test]
fn module_file_urls_and_missing_imports() {
    let dir = fixture_dir(
        "furl",
        &[
            (
                "main.mjs",
                "import * as a from './d e#.mjs';\nconst u = import.meta.url.replace(/main\\.mjs$/, 'd%20e%23.mjs');\nconst b = await import(u);\nconsole.log(a === b, b.v, import.meta.url.includes(' '));\n",
            ),
            ("d e#.mjs", "export const v = 1;\n"),
            (
                "miss.mjs",
                "import { y } from './nope.mjs';\nconsole.log(y);\n",
            ),
        ],
    );
    let (stdout, stderr, ok) = run_file("run", &dir.join("main.mjs"));
    assert_eq!(stdout, "true 1 false\n", "stderr: {stderr}");
    assert!(ok);
    let (stdout, stderr, ok) = run_file("run", &dir.join("miss.mjs"));
    assert_eq!(stdout, "");
    assert!(stderr.contains("nope.mjs"), "stderr: {stderr}");
    assert!(!ok);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The JIT's deoptimization exits (`KATAAN_JIT_DEOPT_STRESS` takes one every
/// few eligible op starts) leave a program's output exactly the
/// interpreter's: exits in the function's own code and one to three levels
/// deep in inlined callees, next to `try`/`catch`, throws out of inlined
/// bodies, layout changes, and loops re-entered after the interpreter took
/// over.
#[test]
fn forced_deopt_exits_match_the_interpreter() {
    let source = r#"
        class A { constructor(x) { if (x % 997 === 996) throw new RangeError("a" + x); this.x = x; } }
        class B extends A { constructor(x, y) { super(x); this.y = y; } }
        class C extends B { constructor(x, y, z) { super(x, y); this.z = z; } get sum() { return this.x + this.y + this.z; } }
        class T {
            constructor(id) { this.id = id; this.q = null; this.n = 0; }
            take() { const p = this.q; if (p) this.q = p.next; return p; }
            give(p) { p.next = null; if (!this.q) { this.q = p; return; } let r = this.q; while (r.next) r = r.next; r.next = p; }
            run(s) { const p = this.take(); if (!p) return; p.v = (p.v + this.id) % 101; this.n++; s.route(p, (this.id + 1) % s.ts.length); }
        }
        const s = { ts: [], routed: 0, route(p, to) { this.routed++; this.ts[to].give(p); } };
        for (let i = 0; i < 4; i++) s.ts.push(new T(i));
        for (let i = 0; i < 9; i++) s.ts[i % 4].give({ next: null, v: i });
        let acc = 0, caught = 0;
        for (let i = 0; i < 3000; i++) {
            for (let k = 0; k < s.ts.length; k++) s.ts[k].run(s);
            try { const c = new C(i, i + 1, i + 2); acc = (acc + c.sum) | 0; } catch (e) { caught += e.message.length; }
            const o = { a: i, b: 2 };
            if (i % 50 === 0) delete o.a;
            acc = (acc + (o.a | 0) + o.b) | 0;
        }
        let n = 0;
        for (const t of s.ts) n += t.n;
        console.log(acc, caught, s.routed, n);
    "#;
    let run = |envs: &[(&str, &str)]| {
        let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
            .args(["run", "-e", source])
            .envs(envs.iter().copied())
            .output()
            .expect("spawn kataan");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (want, err) = run(&[("KATAAN_JIT", "0")]);
    assert!(!want.is_empty(), "stderr: {err}");
    for envs in [
        &[("KATAAN_JIT_DEOPT_STRESS", "1")][..],
        &[("KATAAN_JIT", "eager"), ("KATAAN_JIT_DEOPT_STRESS", "1")][..],
    ] {
        let (got, err) = run(envs);
        assert_eq!(got, want, "{envs:?}: stderr: {err}");
    }
}

/// A user `@@hasInstance` that calls `Function.prototype[@@hasInstance]`
/// (OrdinaryHasInstance, which must not consult `@@hasInstance` again)
/// answers on every tier instead of overflowing the stack, hot loops
/// included.
#[test]
fn default_has_instance_from_a_user_method_on_every_tier() {
    let source = r#"
        function F() {}
        Object.defineProperty(F, Symbol.hasInstance, {
            value(v) { return Function.prototype[Symbol.hasInstance].call(this, v); }
        });
        class C { static [Symbol.hasInstance](v) { return Function.prototype[Symbol.hasInstance].call(this, v); } }
        class D extends C {}
        const bf = F.bind(null);
        let n = 0;
        for (let i = 0; i < 5000; i++) {
            const f = new F(), d = new D();
            if (f instanceof F) n++;
            if (!({} instanceof F)) n++;
            if (d instanceof C && !(new C() instanceof D)) n++;
            if (f instanceof bf) n++;
        }
        console.log(n);
    "#;
    for jit in ["0", "eager"] {
        let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
            .args(["run", "-e", source])
            .env("KATAAN_JIT", jit)
            .output()
            .expect("spawn kataan");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stdout.trim(), "20000", "KATAAN_JIT={jit}: stderr: {stderr}");
    }
}

/// A plain script (no `require` / `import`) runs with the full host runtime:
/// `fetch`, `crypto.subtle`, the web streams, `Buffer` and `process`'s Node
/// half (its `exit` event and `exitCode`), with the event loop driven.
#[test]
fn plain_script_gets_the_full_host() {
    let (stdout, stderr, ok) = run_e(
        r#"console.log(typeof fetch, typeof crypto.subtle.digest, typeof ReadableStream, typeof Buffer);
           crypto.subtle.digest("SHA-1", new TextEncoder().encode("abc")).then(function (d) {
             console.log(Buffer.from(d).toString("hex").slice(0, 8));
           });
           setTimeout(function () { process.stdout.write("later\n"); }, 1);
           process.on("exit", function (c) { console.log("exit", c); });
           process.exitCode = 2;"#,
    );
    assert_eq!(
        stdout, "function function function function\na9993e36\nlater\nexit 2\n",
        "stderr: {stderr}"
    );
    assert!(!ok, "exit code 2 is a failure");
}

/// A plain script's output streams while it runs (it is not held until
/// exit): the first line arrives while a timer still keeps it alive.
#[test]
fn plain_script_output_streams() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let mut child = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([
            "run",
            "-e",
            r#"console.log("first"); setTimeout(function () { console.log("second"); }, 3000);"#,
        ])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn kataan");
    let started = Instant::now();
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("read the first line");
    let first_after = started.elapsed();
    assert_eq!(line, "first\n");
    assert!(
        first_after < Duration::from_millis(2500),
        "first line only after {first_after:?}"
    );
    line.clear();
    out.read_line(&mut line).expect("read the second line");
    assert_eq!(line, "second\n");
    assert!(child.wait().expect("wait").success());
}

/// An unhandled rejection in a plain script that never touched `process`
/// still gets Node's default (reported, exit 1), and a script's own
/// `uncaughtException` listener sees a throw from the script body.
#[test]
fn plain_script_uncaught_and_unhandled() {
    let (stdout, stderr, ok) = run_e(r#"Promise.reject(new Error("rej")); console.log("after");"#);
    assert_eq!(stdout, "after\n");
    assert!(stderr.contains("rej"), "stderr: {stderr}");
    assert!(!ok);
    let (stdout, _, ok) = run_e(
        r#"process.on("uncaughtException", function (e) { console.log("caught", e.message); });
           setTimeout(function () { console.log("still"); }, 1);
           throw new Error("boom");"#,
    );
    assert_eq!(stdout, "caught boom\nstill\n");
    assert!(ok);
}

/// A syntax error's report names the file as Node does: a `file:` URL when
/// the file runs as an ES module (Node retries an undeclared `.js` file as
/// one when its CommonJS compile fails on module syntax, even if it fails
/// again as a module), the plain path otherwise — and module syntax in a
/// file declared CommonJS comes with Node's warning first. Exit code 1.
#[test]
fn syntax_error_reports_match_node() {
    let dir = fixture_dir(
        "synerr",
        &[
            ("esm.js", "import fs from \"fs\";\nlet x = ;\n"),
            ("meta.js", "const u = import.meta.url;\nlet x = ;\n"),
            ("late.js", "let x = ;\nimport fs from \"fs\";\n"),
            ("tla.js", "await 1;\nlet x = ;\n"),
            (
                "esm.cjs",
                "import fs from \"fs\";\nconsole.log(typeof fs);\n",
            ),
            ("plain.cjs", "let x = ;\n"),
        ],
    );
    const WARNING: &str = ") Warning: To load an ES module, set \"type\": \"module\" in the package.json or use the .mjs extension.";
    // (file, a `file:` URL, line, the report after the header line, warned)
    let cases = [
        (
            "esm.js",
            true,
            2,
            "let x = ;\n        ^\n\nSyntaxError: Unexpected token ';'\n",
            false,
        ),
        (
            "meta.js",
            true,
            2,
            "let x = ;\n        ^\n\nSyntaxError: Unexpected token ';'\n",
            false,
        ),
        (
            "late.js",
            false,
            1,
            "let x = ;\n        ^\n\nSyntaxError: Unexpected token ';'\n",
            false,
        ),
        (
            "tla.js",
            false,
            1,
            "await 1;\n^^^^^\n\nSyntaxError: await is only valid in async functions and the top level bodies of modules\n",
            false,
        ),
        (
            "esm.cjs",
            false,
            1,
            "import fs from \"fs\";\n^^^^^^\n\nSyntaxError: Cannot use import statement outside a module\n",
            true,
        ),
        (
            "plain.cjs",
            false,
            1,
            "let x = ;\n        ^\n\nSyntaxError: Unexpected token ';'\n",
            false,
        ),
    ];
    for (file, url, line, body, warned) in cases {
        let (stdout, stderr, ok) = run_file("run", &dir.join(file));
        assert_eq!(stdout, "", "{file}");
        assert!(!ok, "{file}");
        let mut lines = stderr.split_inclusive('\n');
        if warned {
            let w = lines.next().unwrap_or_default();
            assert!(
                w.starts_with("(kataan:") && w.contains(WARNING),
                "{file}: {stderr}"
            );
        }
        let head = lines.next().unwrap_or_default();
        assert_eq!(head.starts_with("file:///"), url, "{file}: {stderr}");
        assert!(
            head.ends_with(&format!("{file}:{line}\n")),
            "{file}: {stderr}"
        );
        let rest: String = lines.collect();
        assert!(rest.starts_with(body), "{file}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `-e` / `-p` source runs as `node -e` / `node -p` runs it: CommonJS code
/// as a script with `require` (resolved from the working directory),
/// `module`, `exports`, `__filename` = `[eval]`, `__dirname` = `.` and the
/// builtin modules as globals; `-p` prints the completion value at exit;
/// `--input-type=module` (or module syntax) runs it as the module `[eval1]`.
/// Each `testdata/node/inline/NAME.args` holds one argument per line; the
/// `.expected` outputs were recorded from Node 22.13 in that directory (a
/// leading `run`, kataan's command word, dropped).
#[test]
fn eval_and_print_match_node() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/node/inline");
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .expect("read testdata/node/inline")
        .filter_map(|e| {
            let p = e.ok()?.path();
            let stem = p.file_stem()?.to_string_lossy().into_owned();
            (p.extension()? == "args").then_some(stem)
        })
        .collect();
    names.sort();
    assert!(names.len() >= 10, "{names:?}");
    for name in names {
        let args = std::fs::read_to_string(dir.join(format!("{name}.args"))).expect("args");
        let args: Vec<&str> = args.lines().collect();
        let want = std::fs::read_to_string(dir.join(format!("{name}.expected"))).expect("expected");
        let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("spawn kataan");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stdout, want, "{name}: stderr: {stderr}");
        assert!(out.status.success(), "{name}: stderr: {stderr}");
    }
}

/// An uncaught throw from `-e` code is reported against `[eval]`, with the
/// line and a caret, as Node reports it; `-p` refuses module input.
#[test]
fn eval_errors_match_node() {
    for src in [
        r#"throw new Error("x")"#,
        r#"require; throw new Error("x")"#,
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
            .args(["-e", src])
            .output()
            .expect("spawn kataan");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let caret = if src.starts_with("require") { 9 } else { 0 };
        let head = format!(
            "[eval]:1\n{src}\n{}^\n\nError: x\n    at [eval]:1:",
            " ".repeat(caret)
        );
        assert!(stderr.starts_with(&head), "{src}: {stderr}");
        assert_eq!(out.status.code(), Some(1));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["--input-type=module", "-p", "1"])
        .output()
        .expect("spawn kataan");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ERR_EVAL_ESM_CANNOT_PRINT"), "{stderr}");
    assert_eq!(out.status.code(), Some(1));
}

/// As in Node, ES module code (a file or `-e` module source) has no
/// `require`, CommonJS code has its own, and no Kataan-only global
/// (`path`, `util`, a `Symbol.for` loader key) is visible.
#[test]
fn require_only_in_commonjs_and_no_extra_globals() {
    let (stdout, stderr, ok) =
        run_e(r#"import fs from "node:fs"; console.log(typeof require, typeof fs.readFileSync)"#);
    assert_eq!(stdout, "undefined function\n", "stderr: {stderr}");
    assert!(ok);
    let (stdout, _, ok) = run_e("console.log(typeof require, typeof require('node:path').join)");
    assert_eq!(stdout, "function function\n");
    assert!(ok);
    let dir = fixture_dir(
        "esm-globals",
        &[
            (
                "m.mjs",
                "console.log(typeof require, ['path', 'os', 'util', 'querystring'].map((n) => typeof globalThis[n]).join(), Object.getOwnPropertySymbols(globalThis).length);\n",
            ),
            (
                "c.cjs",
                "console.log(typeof require, typeof module, typeof globalThis.require);\n",
            ),
        ],
    );
    let (stdout, stderr, ok) = run_file("run", &dir.join("m.mjs"));
    assert_eq!(
        stdout, "undefined undefined,undefined,undefined,undefined 1\n",
        "stderr: {stderr}"
    );
    assert!(ok);
    let (stdout, stderr, ok) = run_file("run", &dir.join("c.cjs"));
    assert_eq!(stdout, "function object undefined\n", "stderr: {stderr}");
    assert!(ok);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `process` has Node's default 'warning' listener (so its event names
/// match Node's), and a warning still prints once.
#[test]
fn process_default_warning_listener() {
    let (stdout, stderr, ok) = run_e(
        "console.log(process.eventNames().join(), process.listenerCount('warning')); process.emitWarning('careful');",
    );
    assert_eq!(stdout, "newListener,removeListener,warning 1\n");
    assert_eq!(
        stderr.matches("Warning: careful").count(),
        1,
        "stderr: {stderr}"
    );
    assert!(ok);
}
