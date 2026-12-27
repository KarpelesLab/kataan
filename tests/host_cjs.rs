//! CommonJS, Node-style resolution and ESM↔CJS interop (ROADMAP §4.2), driven
//! through `kataan run` over the fixture trees in `testdata/node/` (fake
//! `node_modules` packages with `exports` / `imports` maps, a CJS/ESM mix, a
//! require cycle).
#![cfg(feature = "cli")]

use std::path::PathBuf;
use std::process::Command;

/// The fixture at `rel` (`/`-separated), joined with the platform's
/// separator.
fn fixture(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("testdata");
    p.push("node");
    p.extend(rel.split('/'));
    p
}

/// Runs `kataan <mode> <fixture>` from an unrelated working directory and
/// returns (stdout, stderr, success).
fn run_mode(mode: &str, rel: &str) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([mode, fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

fn run(rel: &str) -> String {
    let (stdout, stderr, ok) = run_mode("run", rel);
    assert!(ok, "{rel} failed\nstdout:\n{stdout}\nstderr:\n{stderr}");
    stdout
}

/// The CommonJS entry exercises the whole `require` surface. Every line
/// matches Node 22, but the last two settle in the other order there (Node's
/// dynamic `import()` does file I/O off the main thread).
#[test]
fn commonjs_entry() {
    let expected = "\
builtin true function true
wrapper main.js app object true true
argv main.js
relative util 42
relative-ext true
json 42 true
dir-index index
cycle true true false
exports-require cjs
exports-node-cond node
exports-pattern a deep/b
exports-json dual
not-exported dual/private/x ERR_PACKAGE_PATH_NOT_EXPORTED
not-exported dual/cjs/index.js ERR_PACKAGE_PATH_NOT_EXPORTED
not-exported dual/nope ERR_PACKAGE_PATH_NOT_EXPORTED
legacy-main legacy other
scoped scoped 0.1.0
dir-pkg noindex
walk-up legacy-deep
imports true x cjs require
resolve lib/util.js path node:os
cache true 1 2 object true
thrower try 1
thrower try 2
require-esm 1
missing MODULE_NOT_FOUND
missing-builtin ERR_UNKNOWN_BUILTIN_MODULE
esm-only esm-only true
createRequire legacy-deep legacy
dynamic-import esm esm-default
timers ok
";
    assert_eq!(run("app/main.js"), expected);
}

/// An ES-module entry: `node:` builtins (default + named), conditional
/// exports picking `import`, named imports from CommonJS (including a
/// re-export through `...require()` and `Object.defineProperty`, which Node's
/// stricter lexer does not see), JSON with an attribute, `createRequire`,
/// `import.meta.url`, `#imports` and dynamic `import()`.
#[test]
fn esm_entry() {
    let expected = "\
esm-builtin true b.txt
esm-exports esm esm-default node
esm-cjs util 8 util default,name,twice
esm-cjs-pkg 5 2.0.0 more defined function
esm-only esm-only-default esm-only
esm-json 42 2
esm-require true cjs
esm-meta esm-main.mjs
esm-dynamic true true
";
    assert_eq!(run("app/esm-main.mjs"), expected);
}

/// A `.js` file in a `"type": "module"` package is ESM (no `module` /
/// `exports` bindings) and a `.cjs` file next to it is CommonJS.
#[test]
fn type_module_package() {
    assert_eq!(
        run("modpkg/main.js"),
        "type-module helper cjs-in-module-pkg undefined undefined\nrequire-esm helper\nrequire-cjs true\n"
    );
}

/// CommonJS and ESM share one module instance: the CJS module required
/// first is the one the ES module later imports (its state carries over).
/// A typeless `.js` file with module syntax is detected as ESM.
#[test]
fn cjs_esm_mix_shares_instances() {
    assert_eq!(run("mix/main.cjs"), "mix-cjs 1\nmix-esm 2 esm-default\n");
    assert_eq!(run("mix/syntax.js"), "detected-esm 1\n");
}

/// Leniencies beyond Node: an ESM import may omit the extension or name a
/// directory, and may import JSON without a `type` attribute.
#[test]
fn esm_import_leniencies() {
    assert_eq!(run("app/lenient.mjs"), "lenient 42 10 index\n");
}

/// Failures name the module: a syntax error in a required file, a named
/// import a CommonJS module does not provide (a link-time `SyntaxError`).
/// A CommonJS body may `return` at top level.
#[test]
fn errors_and_top_level_return() {
    let (stdout, stderr, ok) = run_mode("run", "errors/syntax.js");
    assert_eq!(stdout, "before\n");
    assert!(
        stderr.contains("SyntaxError") && stderr.contains("bad.js"),
        "stderr: {stderr}"
    );
    assert!(!ok);
    let (stdout, stderr, ok) = run_mode("run", "errors/missing-named.mjs");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("SyntaxError") && stderr.contains("nope"),
        "stderr: {stderr}"
    );
    assert!(!ok);
    assert_eq!(run("errors/early-return.cjs"), "ran\n");
}

/// `hostrun` routes module files through the same loader.
#[test]
fn hostrun_uses_the_loader() {
    let (stdout, stderr, ok) = run_mode("hostrun", "mix/main.cjs");
    assert_eq!(
        stdout, "mix-cjs 1\nmix-esm 2 esm-default\n",
        "stderr: {stderr}"
    );
    assert!(ok);
}

/// Runs `kataan run <fixture>` and returns (stdout, stderr, exit code).
fn run_code(rel: &str) -> (String, String, Option<i32>) {
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The `<fixture>.expected` output, recorded from Node 22 (`node <fixture>
/// > <fixture>.expected`); the tests compare against it without needing
/// `node` installed.
fn expected(rel: &str) -> String {
    std::fs::read_to_string(fixture(&format!("{rel}.expected")))
        .expect("expected output")
        .replace("\r\n", "\n")
}

/// `node:fs`: sync, callback and promise forms, `Stats` / `Dirent`,
/// Node-shaped errors (`code`, `errno`, `syscall`, `path`, `dest`), file
/// descriptors and file streams — in a fresh temp directory the fixture
/// removes at the end. (Symlinks, permission bits and POSIX errno values:
/// Unix only.)
#[cfg(unix)]
#[test]
fn node_fs() {
    assert_eq!(run("core/fs.js"), expected("core/fs.js"));
}

/// `Buffer` / `node:buffer` against Node 22's recorded output: every
/// encoding (lone surrogates, odd / invalid hex, forgiving base64),
/// `toString` ranges, `byteLength`, `write`, `fill`, `compare`, `indexOf`,
/// `copy`, `swap*`, the numeric accessors, `transcode`, `isUtf8` /
/// `isAscii`, and the error codes and messages.
#[test]
fn node_buffer() {
    let got = run("core/buffer.js");
    let want = expected("core/buffer.js");
    for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(g, w, "core/buffer.js line {}", i + 1);
    }
    assert_eq!(got.lines().count(), want.lines().count());
}

/// `utf16le` encode / decode against Node 22 over generated strings and
/// byte runs (the bulk ASCII / 3-byte paths, pairs, lone surrogates, odd
/// lengths, `write` cuts, slices of ropes).
#[test]
fn node_buffer_utf16() {
    assert_eq!(
        run("core/buffer_utf16.js"),
        expected("core/buffer_utf16.js")
    );
}

/// `node:events`: EventEmitter ordering, `once` / `prepend*`, `error`
/// semantics, `newListener` / `removeListener`, subclassing (class and
/// `util.inherits`), `events.once` / `events.on`, the max-listeners warning.
#[test]
fn node_events() {
    let (stdout, stderr, code) = run_code("core/events.js");
    assert_eq!(stdout, expected("core/events.js"), "stderr: {stderr}");
    assert!(
        stderr.contains(
            "MaxListenersExceededWarning: Possible EventEmitter memory leak detected. \
             2 z listeners added to [EventEmitter]."
        ),
        "stderr: {stderr}"
    );
    assert_eq!(code, Some(0));
}

/// `node:assert`: the equality family with Node's generated messages (diffs
/// included), deep equality, throws / rejects, `assert.strict`.
#[test]
fn node_assert() {
    assert_eq!(run("core/assert.js"), expected("core/assert.js"));
}

/// `node:stream`: Readable.from, pipe, Transform, pipeline (callback and
/// promise, with an async-generator stage and error propagation),
/// backpressure / `drain`, `finished`, paused-mode `read()`, destroy.
#[test]
fn node_stream() {
    assert_eq!(run("core/stream.js"), expected("core/stream.js"));
}

/// `node:stream` event timing: a chunk written through a Transform /
/// PassThrough (or pushed into a flowing Readable outside `_read`) is
/// emitted inside the `write()` / `push()` call, as in Node; `end(cb)`
/// callbacks run before `finish`.
#[test]
fn node_stream_timing() {
    assert_eq!(
        run("core/stream_timing.js"),
        expected("core/stream_timing.js")
    );
}

/// `Writable` batching: queued and corked writes handed to `_writev`
/// together (with `allBuffers`), `cork()` / `uncork()`, and the order of
/// write callbacks, 'drain', 'prefinish', 'finish', 'error' and 'close'
/// around them — recorded from Node 22.13.
#[test]
fn node_stream_writev() {
    assert_eq!(
        run("core/stream_writev.js"),
        expected("core/stream_writev.js")
    );
}

/// `process` is an EventEmitter; `stdout.write` (no newline), `exit()` runs
/// the `exit` event and ends the process with the code.
#[test]
fn node_process_exit() {
    let (stdout, stderr, code) = run_code("core/process.cjs");
    assert_eq!(stdout, expected("core/process.cjs"), "stderr: {stderr}");
    assert_eq!(code, Some(7));
}

/// The new builtins through ESM `import` (default + named, bare and
/// `node:`), shared with `require`; `child_process` sync forms;
/// `process.exitCode`.
#[cfg(unix)]
#[test]
fn node_builtins_from_esm() {
    let (stdout, stderr, code) = run_code("core/esm.mjs");
    assert_eq!(stdout, expected("core/esm.mjs"), "stderr: {stderr}");
    assert_eq!(code, Some(3));
}

/// A relative `import()` in a nested CommonJS module resolves against that
/// module; `import.meta.filename` / `dirname` / `resolve`.
#[test]
fn import_meta_and_nested_dynamic_import() {
    assert_eq!(run("meta/main.cjs"), expected("meta/main.cjs"));
}

/// A syntax error in a required file is reported as Node reports it: at its
/// own line (not the wrapper's) with a caret under the token, then V8's
/// message.
#[test]
fn cjs_syntax_error_position() {
    let (stdout, stderr, ok) = run_mode("run", "meta/syntax.cjs");
    assert_eq!(stdout, "");
    let stderr = stderr.replace("\r\n", "\n");
    assert!(
        stderr.contains(
            "bad.cjs:3\nexports.x = ;\n            ^\n\nSyntaxError: Unexpected token ';'\n"
        ),
        "stderr: {stderr}"
    );
    assert!(!ok);
}

// ------------------------------------------------------------ event loop

/// Event-loop ordering as Node makes it deterministic: nextTicks before a
/// CommonJS main module's promise jobs, the nextTick / microtask checkpoint
/// after every callback, immediates before timers inside I/O and timer
/// callbacks, intervals, `Timeout` objects, `unref`, `beforeExit`.
#[test]
fn loop_ordering_commonjs() {
    assert_eq!(run("loop/order.cjs"), expected("loop/order.cjs"));
}

/// In an ES module the body is a promise job: its reactions come before its
/// nextTicks; top-level `await` on timers and `timers/promises`.
#[test]
fn loop_ordering_esm() {
    assert_eq!(run("loop/order.mjs"), expected("loop/order.mjs"));
}

/// `node:fs` callback / promise forms run off the main thread; FileHandle,
/// file streams, `opendir`, bigint stats, `watch` / `watchFile` (in a temp
/// directory the fixture removes).
#[cfg(unix)]
#[test]
fn fs_async_forms() {
    assert_eq!(run("loop/fs-async.js"), expected("loop/fs-async.js"));
}

/// Directory trees off the main thread: recursive `readdir`, `fs.cp` (options,
/// `filter`, Node 22's sync and `SystemError` wordings) and the streaming
/// `fs.opendir` / `Dir` (symlinks in the tree: Unix only).
#[cfg(unix)]
#[test]
fn fs_trees() {
    assert_eq!(run("loop/fs-tree.js"), expected("loop/fs-tree.js"));
}

/// `child_process.spawn` streams while timers keep running; stdin, kill,
/// a missing program, `exec` / `execFile` (errors, timeout, maxBuffer,
/// promisified).
#[cfg(unix)]
#[test]
fn child_process_async() {
    assert_eq!(run("loop/child.js"), expected("loop/child.js"));
}

/// A `Transform` applies backpressure from its readable side; a pipeline
/// through a slow consumer ends in Node's event order.
#[test]
fn transform_backpressure() {
    assert_eq!(
        run("loop/backpressure.js"),
        expected("loop/backpressure.js")
    );
}

/// `AbortSignal.timeout`'s timer is unref'd, as in Node: it aborts while
/// another timer keeps the loop alive, and does not hold the process alone.
#[test]
fn abort_signal_timeout_unrefd() {
    assert_eq!(
        run("loop/abort-timeout.js"),
        expected("loop/abort-timeout.js")
    );
}

/// Timer handles are Node's `Timeout` / `Immediate` objects from the first
/// call, the same before and after the script touches `process`: their
/// shape, `util.inspect`, primitive, `clearTimeout` by object / number /
/// string, `this` in callbacks, `refresh()` of a fired timeout, the errors,
/// and `timers/promises` / `util.promisify` over them — recorded from Node
/// 22.13.
#[test]
fn timeout_objects_from_the_first_call() {
    assert_eq!(
        run("loop/timeout-objects.js"),
        expected("loop/timeout-objects.js")
    );
}

/// A script whose first statement is `setTimeout(...).unref()` (before
/// anything touched `process`) runs, and exits without waiting for it.
#[test]
fn unref_as_the_first_statement() {
    assert_eq!(run("loop/unref-first.js"), expected("loop/unref-first.js"));
}

/// The default stream `highWaterMark` (64 KiB for bytes, 16 objects), as
/// streams, fs / net / child / http / zlib streams take it, and
/// `setDefaultHighWaterMark`'s validation — recorded from Node 22.13.
#[test]
fn node_stream_default_high_water_mark() {
    assert_eq!(run("core/stream_hwm.js"), expected("core/stream_hwm.js"));
}

/// Buffer's Node-specific shape: the anonymous `*Write` methods, `FastBuffer`
/// as `Buffer[Symbol.species]`, `SlowBuffer`, and `Buffer.prototype.inspect`
/// (which `util.inspect` still formats natively) — recorded from Node 22.13.
#[test]
fn node_buffer_shape() {
    assert_eq!(
        run("core/buffer_shape.js"),
        expected("core/buffer_shape.js")
    );
}

/// The global `performance.mark` / `measure` make `PerformanceMark` /
/// `PerformanceMeasure` entries before `node:perf_hooks` is required (the
/// first call loads it) — recorded from Node 22.13.
#[test]
fn node_global_performance_entries() {
    assert_eq!(run("core/perf_mark.js"), expected("core/perf_mark.js"));
}

/// `worker_threads`: a `Worker` runs a file (CommonJS, ES module, or a
/// `file:` URL) on its own thread; `workerData` and messages arrive as
/// structured clones (shared / cyclic references, `-0`, BigInt, `Map`,
/// `Set`, typed arrays, errors); `DataCloneError`; an uncaught error is
/// `error` then `exit` 1; `process.exit` ends only the worker;
/// `terminate()` stops a busy loop.
#[test]
fn worker_threads_basics() {
    assert_eq!(run("loop/worker.js"), expected("loop/worker.js"));
}

/// Output streams while the program runs: the first line arrives before the
/// program, which waits for a line on its stdin, can finish.
#[test]
fn output_streams_before_exit() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([
            "run",
            fixture("loop/stream.cjs").to_str().expect("utf-8 path"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kataan");
    let pid = child.id();
    // A watchdog: buffered output would deadlock the read below.
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = done.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(30));
        if !flag.load(std::sync::atomic::Ordering::SeqCst) {
            #[cfg(unix)]
            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
            #[cfg(windows)]
            let _ = Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .status();
        }
    });
    let mut out = BufReader::new(child.stdout.take().expect("stdout"));
    let mut line = String::new();
    out.read_line(&mut line).expect("first line");
    assert_eq!(line, "ready\n");
    let mut stdin = child.stdin.take().expect("stdin");
    stdin.write_all(b"go\n").expect("write stdin");
    drop(stdin);
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut out, &mut rest).expect("rest");
    let status = child.wait().expect("wait");
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(rest, "got go\n");
    assert!(status.success());
}

// ------------------------------------------------- uncaught errors, IPC

/// Runs `kataan run <fixture>` with extra environment variables and
/// returns (stdout, stderr, exit code).
fn run_env(rel: &str, env: &[(&str, &str)]) -> (String, String, Option<i32>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kataan"));
    cmd.args(["run", fixture(rel).to_str().expect("utf-8 path")])
        .current_dir(std::env::temp_dir())
        .env_remove("NODE_OPTIONS");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn kataan");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// `uncaughtException` / `uncaughtExceptionMonitor` / `unhandledRejection`
/// / `rejectionHandled` listeners see throws from the main module, timers,
/// immediates, nextTicks and microtasks and the rejections nothing handled
/// (not the ones handled within the same turn), and the program carries on
/// to exit with its `process.exitCode`.
#[test]
fn uncaught_with_listeners() {
    let (stdout, stderr, code) = run_env("uncaught/handlers.cjs", &[]);
    assert_eq!(
        stdout,
        expected("uncaught/handlers.cjs"),
        "stderr: {stderr}"
    );
    assert_eq!(code, Some(3));
}

/// Without listeners an uncaught throw or rejection is printed (name,
/// message, own properties such as `code`) and the process exits 1 after
/// its `exit` listeners; a throwing `uncaughtException` listener exits 7
/// without them; an ES module's top-level throw has origin
/// `unhandledRejection`.
#[test]
fn uncaught_fatal() {
    let (stdout, stderr, code) = run_env("uncaught/fatal-throw.cjs", &[]);
    assert_eq!(stdout, expected("uncaught/fatal-throw.cjs"));
    assert!(
        stderr.contains("Error: fatal boom") && stderr.contains("code: 'E_FATAL'"),
        "stderr: {stderr}"
    );
    assert_eq!(code, Some(1));

    let (stdout, stderr, code) = run_env("uncaught/fatal-rejection.cjs", &[]);
    assert_eq!(stdout, expected("uncaught/fatal-rejection.cjs"));
    assert!(
        stderr.contains("Error: second rejection"),
        "stderr: {stderr}"
    );
    assert_eq!(code, Some(1));

    let (stdout, stderr, code) = run_env("uncaught/handler-throws.cjs", &[]);
    assert_eq!(stdout, expected("uncaught/handler-throws.cjs"));
    assert!(stderr.contains("Error: handler failed"), "stderr: {stderr}");
    assert_eq!(code, Some(7));

    let (stdout, stderr, code) = run_env("uncaught/esm.mjs", &[]);
    assert_eq!(stdout, expected("uncaught/esm.mjs"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// `--unhandled-rejections=<mode>` (through `NODE_OPTIONS`), with and
/// without an `unhandledRejection` listener.
#[test]
fn unhandled_rejection_modes() {
    for mode in ["throw", "strict", "warn", "none", "warn-with-error-code"] {
        for listener in ["", "1"] {
            let opt = format!("--unhandled-rejections={mode}");
            let (stdout, stderr, code) = run_env(
                "uncaught/modes.cjs",
                &[("NODE_OPTIONS", &opt), ("WITH_LISTENER", listener)],
            );
            let want = expected(&format!("uncaught/modes.cjs.{mode}{listener}"));
            assert_eq!(stdout, want, "mode {mode} listener {listener:?}: {stderr}");
            let failed = mode == "warn-with-error-code" && listener.is_empty();
            assert_eq!(code, Some(i32::from(failed)), "mode {mode}");
            let warned = match mode {
                "warn" => true,
                "strict" | "warn-with-error-code" => listener.is_empty(),
                _ => false,
            };
            assert_eq!(
                stderr.contains("UnhandledPromiseRejectionWarning"),
                warned,
                "mode {mode} listener {listener:?}: {stderr}"
            );
        }
    }
}

/// `child_process.fork`: JSON messages both ways over the IPC channel,
/// `disconnect` from either side, the child's exit code, arguments, and a
/// send after the channel closed.
#[test]
fn fork_ipc() {
    let (stdout, stderr, code) = run_env("fork/parent.js", &[]);
    assert_eq!(stdout, expected("fork/parent.js"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// A paused child stdout stream stops the reads from the pipe, so the child
/// blocks until the stream resumes.
#[test]
fn child_stdout_backpressure() {
    let (stdout, stderr, code) = run_env("loop/child-pause.js", &[]);
    assert_eq!(stdout, expected("loop/child-pause.js"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

// ---------------------------------------------------------- module loading

/// `require()` of an ES module, as Node 22.12+ does it: the namespace (with
/// `__esModule` added beside a `default` export, or the `"module.exports"`
/// export), the cache entry, nesting through CommonJS, and the errors —
/// top-level `await` anywhere in the graph, an evaluation / syntax / link
/// failure, an import of the CommonJS module still loading.
#[test]
fn require_esm() {
    let (stdout, stderr, code) = run_code("esmreq/main.cjs");
    assert_eq!(stdout, expected("esmreq/main.cjs"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// `require()` from a CommonJS dependency of the ES module graph being
/// evaluated: of the entry or of a module not yet run (a cycle), of a new
/// module importing one not yet run (evaluated then), of one importing the
/// entry (a cycle).
#[test]
fn require_esm_cycles() {
    let (stdout, stderr, code) = run_code("esmreq/cycle.mjs");
    assert_eq!(stdout, expected("esmreq/cycle.mjs"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// `.wasm` ES-module imports (Node's `--experimental-wasm-modules`, on by
/// default here): imports resolved as module specifiers (an ES module, a
/// CommonJS module, another `.wasm`), the start function run at
/// evaluation, every export a named one; link and compile errors.
#[test]
fn wasm_esm_imports() {
    let (stdout, stderr, code) = run_code("wasm/main.mjs");
    assert_eq!(stdout, expected("wasm/main.mjs"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// `NODE_PATH` and the global folders (`$HOME/.node_modules`,
/// `$HOME/.node_libraries`, `$PREFIX/lib/node`) after the `node_modules`
/// walk, for `require` only; `Module.globalPaths`, `require.resolve.paths`
/// and `Module._initPaths()`.
#[test]
fn node_path_and_global_folders() {
    let dir = fixture("nodepath");
    let node_path = std::env::join_paths([dir.join("np1"), dir.join("np2")]).expect("NODE_PATH");
    let home = dir.join("home");
    let (stdout, stderr, code) = run_env(
        "nodepath/main.cjs",
        &[
            ("NODE_PATH", node_path.to_str().expect("utf-8 path")),
            ("HOME", home.to_str().expect("utf-8 path")),
            ("USERPROFILE", home.to_str().expect("utf-8 path")),
        ],
    );
    assert_eq!(stdout, expected("nodepath/main.cjs"), "stderr: {stderr}");
    assert_eq!(code, Some(0));
}

/// `--import-map=<file>` (Node has none; this is the HTML standard's import
/// map, as Deno reads one, so the expected output is written by hand): bare
/// names, `/`-ended prefixes, URL-like keys, scopes, a `node:` address,
/// blocked and unloadable entries, a prefix match that would leave its
/// address; `import.meta.resolve` uses it, `require` does not.
#[test]
fn import_map_flag() {
    let map = fixture("importmap/import-map.json");
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .arg("run")
        .arg(format!(
            "--import-map={}",
            map.to_str().expect("utf-8 path")
        ))
        .arg(fixture("importmap/main.mjs"))
        .current_dir(std::env::temp_dir())
        .output()
        .expect("spawn kataan");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected("importmap/main.mjs"),
        "stderr: {stderr}"
    );
    assert!(out.status.success(), "stderr: {stderr}");
}

/// Under the permission model (`--permission --allow-fs-read=<the main
/// file>`), the loader's refused reads are Node's `ERR_ACCESS_DENIED`
/// errors, with `permission` and `resource`: a package's `package.json`
/// (read first to resolve it) and an ES module's source, for `require` and
/// `import()` alike. Unix-only, as `tests/host_permission.rs` is: the
/// permission model is untested on Windows (ROADMAP §4.6).
#[cfg(unix)]
#[test]
fn loader_reads_under_the_permission_model() {
    let main = fixture("esmperm/main.cjs");
    let main = main.to_str().expect("utf-8 path");
    let out = Command::new(env!("CARGO_BIN_EXE_kataan"))
        .args([
            "--permission",
            &format!("--allow-fs-read={main}"),
            "run",
            main,
        ])
        .current_dir(std::env::temp_dir())
        .env_remove("NODE_OPTIONS")
        .output()
        .expect("spawn kataan");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        expected("esmperm/main.cjs"),
        "stderr: {stderr}"
    );
    assert!(out.status.success(), "stderr: {stderr}");
}
