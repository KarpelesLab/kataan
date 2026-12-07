//! The `kataan` command-line tool.
//!
//! The CLI exposes each stage of the engine: `lex` tokenizes, `parse` produces
//! an AST, `eval`/`run` execute a program with the host runtime (event loop,
//! `process`, `fetch`, `crypto`, modules, streaming stdio), and `repl` starts
//! an interactive session.
//!
//! ```text
//! kataan lex   [-e] SOURCE|FILE   # print the tokens
//! kataan parse [-e] SOURCE|FILE   # dump the AST
//! kataan run   [-e] SOURCE|FILE   # evaluate (alias: eval)
//! kataan run   --cache-dir DIR FILE  # through a bytecode cache
//! kataan compile FILE -o OUT.ktbc   # a hosted script artifact (--bare)
//! kataan repl                     # interactive REPL
//! kataan strip FILE.ts            # print TypeScript with its types erased
//! kataan wasm  FILE.wasm [ARGS..] # run a WASI command module
//! kataan test [PATHS..]           # built-in test runner (node:test)
//! kataan --version
//! ```

mod ktbc;
mod test_cmd;
mod ts;
mod wasm_cmd;

use kataan::lexer::{Lexer, TokenKind};
use kataan::parser::Parser;
use std::process::ExitCode;

/// The engine's own pooling allocator (pure Rust; see `kataan::pool_alloc`).
#[cfg(feature = "pool-alloc")]
#[global_allocator]
static GLOBAL: kataan::pool_alloc::PoolAlloc = kataan::pool_alloc::PoolAlloc;

/// A hard address-space limit for the whole process, so a runaway script (or a
/// compiler blowup) fails its own allocation instead of exhausting the machine.
/// `KATAAN_MAX_MEMORY_MB` overrides the default of 8 GiB. It can never exceed a
/// limit already inherited, and child processes cannot raise it.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[allow(unsafe_code)]
fn limit_address_space() {
    const DEFAULT_MB: u64 = 8 * 1024;
    const RLIMIT_AS: i32 = 9;
    #[repr(C)]
    struct RLimit {
        cur: u64,
        max: u64,
    }
    unsafe extern "C" {
        fn getrlimit(resource: i32, rlim: *mut RLimit) -> i32;
        fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    }
    let mb = std::env::var("KATAAN_MAX_MEMORY_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_MB);
    let bytes = mb.saturating_mul(1024 * 1024);
    let mut lim = RLimit { cur: 0, max: 0 };
    // SAFETY: both calls only read or write the `RLimit` passed by pointer,
    // whose layout matches the C `struct rlimit` on 64-bit Linux.
    unsafe {
        if getrlimit(RLIMIT_AS, &mut lim) == 0 {
            let cap = bytes.min(lim.max);
            setrlimit(RLIMIT_AS, &RLimit { cur: cap, max: cap });
        }
    }
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    limit_address_space();
    // Run on a large stack so deep JS recursion is bounded by the engine's
    // call-depth guard (a thrown RangeError), not a host stack overflow.
    std::thread::Builder::new()
        .stack_size(512 * 1024 * 1024)
        .spawn(run_main)
        .expect("spawn main thread")
        .join()
        .expect("main thread")
}

fn run_main() -> ExitCode {
    kataan::stack::set_thread_stack_size(512 * 1024 * 1024);
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // `--cache-dir DIR` (before the command, or right after `run`/`eval`).
    ktbc::take_cache_flag(&mut args);
    take_source_maps_flag(&mut args);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    match args.as_slice() {
        [] | ["-h" | "--help" | "help"] => {
            print_usage();
            ExitCode::SUCCESS
        }
        ["-V" | "--version" | "version"] => {
            println!("kataan {}", kataan::VERSION);
            ExitCode::SUCCESS
        }
        ["lex", "-e", source] => run_lex(source, "<argv>"),
        ["lex", path] => match std::fs::read_to_string(path) {
            Ok(source) => run_lex(&source, path),
            Err(e) => {
                eprintln!("kataan: cannot read {path}: {e}");
                ExitCode::FAILURE
            }
        },
        ["parse", "-e", source] => run_parse(source, "<argv>"),
        ["parse", path] => match std::fs::read_to_string(path) {
            Ok(source) => run_parse(&source, path),
            Err(e) => {
                eprintln!("kataan: cannot read {path}: {e}");
                ExitCode::FAILURE
            }
        },
        ["eval" | "run", "-e", source] => run_script(source, "<argv>"),
        // A WASI command module (`wasm_cmd.rs`).
        ["wasm", rest @ ..] => wasm_cmd::run(rest),
        ["run", rest @ ..] if wasm_cmd::is_wasm_invocation(rest) => wasm_cmd::run(rest),
        // `run` accepts either JS source or a compiled `.ktbc` artifact (detected
        // by its `KTBC` magic).
        ["eval" | "run", path, rest @ ..] => run_file(path, rest),
        // Compile JS to a `.ktbc` bytecode artifact (Phase D′; `ktbc.rs`).
        ["compile", rest @ ..] => ktbc::compile_cmd(rest),
        // `nbrun` is a legacy alias of `run` (there is one engine).
        ["nbrun", "-e", source] => run_script(source, "<argv>"),
        ["nbrun", path] => match std::fs::read_to_string(path) {
            Ok(source) => match entry_kind(path, &source) {
                Entry::Script => run_script(&source, path),
                kind => run_node(path, kind, &[]),
            },
            Err(e) => {
                eprintln!("kataan: cannot read {path}: {e}");
                ExitCode::FAILURE
            }
        },
        // `hostrun` is a legacy alias of `run` (every entry runs with the
        // host runtime and its event loop).
        ["hostrun", "-e", source] => run_script(source, "<argv>"),
        ["hostrun", path] => match std::fs::read_to_string(path) {
            Ok(source) => match entry_kind(path, &source) {
                Entry::Script => run_script(&source, path),
                kind => run_node(path, kind, &[]),
            },
            Err(e) => {
                eprintln!("kataan: cannot read {path}: {e}");
                ExitCode::FAILURE
            }
        },
        ["repl"] => run_repl(),
        ["strip", path] => ts::run_strip(path),
        ["test", rest @ ..] => test_cmd::run_tests(rest),
        // `kataan file.js args…`, as `node file.js args…` (what
        // `child_process.fork` runs).
        [path, rest @ ..] if is_script_path(path) => run_file(path, rest),
        [path, ..] if path.ends_with(".wasm") && std::path::Path::new(path).is_file() => {
            wasm_cmd::run(&args)
        }
        _ => {
            eprintln!("kataan: unrecognized arguments: {}", args.join(" "));
            eprintln!("try `kataan --help`");
            ExitCode::FAILURE
        }
    }
}

/// Whether a bare first argument names a script file to run.
fn is_script_path(arg: &str) -> bool {
    const EXTS: [&str; 8] = [
        ".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".tsx", ".ktbc",
    ];
    EXTS.iter().any(|e| arg.ends_with(e)) && std::path::Path::new(arg).is_file()
}

/// `kataan run FILE [ARGS…]`: JS source or a compiled `.ktbc` artifact
/// (detected by its `KTBC` magic). `rest` becomes `process.argv[2..]`.
fn run_file(path: &str, rest: &[&str]) -> ExitCode {
    match std::fs::read(path) {
        Ok(bytes) if bytes.starts_with(b"KTBC") => ktbc::run_bare(bytes, path),
        // A hosted script artifact (`kataan compile`'s default output).
        Ok(bytes) if kataan::artifact::script::is_script_artifact(&bytes) => {
            run_script_prepared(path, rest, |_| ktbc::load_artifact(bytes, path))
        }
        // An ES module (a `.mjs` file, a `.js` file in a `"type":
        // "module"` package, or module syntax, as Node detects it) runs as
        // the entry of a Node-resolved module graph; a CommonJS file runs
        // through the CommonJS loader; anything else is a plain script —
        // unless it takes arguments or was started by `child_process.fork`
        // (it then wants `process`). A TypeScript file runs type-stripped
        // (`ts.rs`).
        Ok(bytes) => match ts::source_for(path, &bytes) {
            Ok(source) => match entry_kind(path, &source) {
                Entry::Script
                    if !ts::is_ts(path)
                        && rest.is_empty()
                        && std::env::var_os(kataan::host::IPC_ENV).is_none() =>
                {
                    run_script(&source, path)
                }
                // TypeScript is module code (CommonJS when not ESM), as in Node.
                Entry::Script => run_node(path, Entry::CommonJs, rest),
                kind => run_node(path, kind, rest),
            },
            Err(code) => code,
        },
        Err(e) => {
            eprintln!("kataan: cannot read {path}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Tokenizes `source` and prints one token per line. `origin` is shown in
/// error messages.
fn run_lex(source: &str, origin: &str) -> ExitCode {
    match Lexer::new(source).tokenize() {
        Ok(tokens) => {
            for tok in &tokens {
                if tok.kind == TokenKind::Eof {
                    println!("{:>4}..{:<4} Eof", tok.span.start, tok.span.end);
                    continue;
                }
                let nl = if tok.newline_before { " ⏎" } else { "" };
                println!(
                    "{:>4}..{:<4} {:<24} {:?}{nl}",
                    tok.span.start,
                    tok.span.end,
                    format!("{:?}", tok.kind),
                    tok.text(source.as_bytes()),
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kataan: {origin}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parses `source` as a program and prints its AST. `origin` is shown in error
/// messages.
fn run_parse(source: &str, origin: &str) -> ExitCode {
    match Parser::parse_program(source) {
        Ok(program) => {
            println!("{program:#?}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kataan: {origin}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs `source` as a plain script — global-scope semantics and a printed
/// completion value, as before modules existed — with the full host runtime
/// (`kataan::host::lazy`: the costly groups install on first use) and
/// streaming stdio, then drives the event loop to quiescence. Backs `run`,
/// `eval`, `nbrun` and `hostrun` for a file that is not a module, and their
/// `-e` forms. An uncaught throw does not un-print what ran before it.
fn run_script(source: &str, origin: &str) -> ExitCode {
    // With a code cache (`--cache-dir` / `KATAAN_CACHE_DIR`), a script file
    // runs from cached bytecode when its text was compiled before.
    if origin != "<argv>"
        && let Some(cache) = ktbc::open_cache()
    {
        return run_script_prepared(origin, &[], |interp| {
            interp.set_code_cache(Some(cache.clone()));
            ktbc::cached_script(&cache, source, origin)
        });
    }
    run_script_prepared(origin, &[], |_| match Parser::parse_program(source) {
        // Leaked: closures the script leaves behind (timers, promise
        // reactions) reference its AST until the process exits.
        Ok(p) => Ok(ktbc::Prepared::Program(Box::leak(Box::new(p)))),
        Err(e) => Err(report_syntax_error(origin, source, &e)),
    })
}

/// Prints Node's report of the script `origin`'s syntax error `e` in
/// `source` — `file:line`, the line with carets under the offending text, a
/// blank line, `SyntaxError: message` worded as V8's, the version line —
/// to stderr: exit code 1.
pub(crate) fn report_syntax_error(
    origin: &str,
    source: &str,
    e: &kataan::error::Error,
) -> ExitCode {
    let text = match e {
        kataan::error::Error::Syntax { .. } => {
            let file = if origin == "<argv>" {
                String::from("[eval]")
            } else {
                script_key(origin)
            };
            let mut out = e.source_context(&file, source.as_bytes(), 0);
            out.push_str("SyntaxError: ");
            out.push_str(&e.js_message(source.as_bytes()));
            out.push_str(&format!("\n\nKataan v{}\n", kataan::VERSION));
            out
        }
        _ => format!("kataan: {origin}: {e}\n"),
    };
    kataan::host::stdio::write_stderr(text.as_bytes());
    kataan::host::stdio::flush();
    ExitCode::FAILURE
}

/// [`run_script`] of the script `prepare` yields — parsed, or compiled ahead
/// (a hosted `.ktbc` artifact, a code-cache entry) — once the runtime is set
/// up for `origin` with `rest` as `process.argv[2..]`.
fn run_script_prepared(
    origin: &str,
    rest: &[&str],
    prepare: impl FnOnce(&mut kataan::nbexec::Interp) -> Result<ktbc::Prepared, ExitCode>,
) -> ExitCode {
    use kataan::host::stdio;
    stdio::enable_streaming();
    let mut interp = kataan::nbexec::Interp::new_with_limits(cli_limits());
    with_source_maps(&mut interp);
    let deferred = kataan::host::lazy::install(&mut interp, true);
    if origin == "<argv>" {
        kataan::host::node::set_argv(&mut interp, &["kataan"]);
    } else {
        let key = script_key(origin);
        let mut argv = vec!["kataan", key.as_str()];
        argv.extend_from_slice(rest);
        kataan::host::node::set_argv(&mut interp, &argv);
        // (Node runs a script file's code as a CommonJS module's.)
        interp.set_script_origin(&key, kataan::nbvm::srcpos::OriginKind::NodeScript);
        interp.set_script_import_base(Some(key));
    }
    let script = match prepare(&mut interp) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let rt = uncaught_report;
    kataan::host::timers::update_loop_time();
    // A throw from the script goes to `process`'s uncaught-exception
    // handling when its Node half is installed (an `uncaughtException`
    // listener); otherwise it comes straight back.
    let ran = match script {
        ktbc::Prepared::Program(program) => interp.run(program),
        ktbc::Prepared::Compiled(compiled) => interp.run_compiled(compiled),
    };
    let outcome = match ran {
        Ok(v) => Ok(interp.display(v)),
        Err(e) => kataan::host::timers::handle_uncaught(&mut interp, e, false)
            .map(|()| String::new())
            .map_err(|e| rt(&mut interp, e)),
    };
    let outcome = outcome.and_then(|completion| {
        // The loop, then `beforeExit` (whose listeners may schedule more
        // work), until both leave nothing behind. A script that never
        // touched `process`'s Node half has no listeners to run.
        let node = || deferred.is_loaded(kataan::host::lazy::Group::Process);
        loop {
            kataan::host::timers::run_event_loop(&mut interp).map_err(|e| rt(&mut interp, e))?;
            if node() {
                kataan::host::cjs::before_exit(&mut interp).map_err(|e| rt(&mut interp, e))?;
            }
            if !kataan::host::timers::is_alive() {
                break;
            }
        }
        let code = if node() {
            kataan::host::cjs::finish(&mut interp).map_err(|e| rt(&mut interp, e))?
        } else {
            0
        };
        Ok((completion, code))
    });
    // What the engine's own `console` captured (outside the host console).
    stdio::write_stdout(interp.output().as_bytes());
    let code = match outcome {
        Ok((completion, code)) => {
            if !completion.is_empty() && completion != "undefined" {
                stdio::write_stdout(format!("{completion}\n").as_bytes());
            }
            code
        }
        Err(report) => {
            stdio::write_stderr(report.as_bytes());
            1
        }
    };
    // The process ends here: let the exit reclaim the heap at once.
    stdio::flush();
    kataan::host::timers::exit_process(code);
}

/// `--enable-source-maps` (Node's flag), given before the command or right
/// after `run`/`eval`, or in `NODE_OPTIONS`: stack traces show the original
/// positions of code that names a source map (see [`with_source_maps`]).
static SOURCE_MAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Takes `--enable-source-maps` out of `args` (see [`SOURCE_MAPS`]).
fn take_source_maps_flag(args: &mut Vec<String>) {
    const FLAG: &str = "--enable-source-maps";
    let at = match args.first().map(String::as_str) {
        Some("run" | "eval") => 1,
        _ => 0,
    };
    let given = if args.get(at).is_some_and(|a| a == FLAG) {
        args.remove(at);
        true
    } else if at == 1 && args.first().is_some_and(|a| a == FLAG) {
        args.remove(0);
        true
    } else {
        std::env::var("NODE_OPTIONS").is_ok_and(|o| o.split_whitespace().any(|f| f == FLAG))
    };
    if given {
        SOURCE_MAPS.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Turns on source-mapped stack traces in `interp` when
/// `--enable-source-maps` was given.
fn with_source_maps(interp: &mut kataan::nbexec::Interp) {
    if SOURCE_MAPS.load(std::sync::atomic::Ordering::Relaxed) {
        interp.enable_source_maps(|p| std::fs::read_to_string(p).ok());
    }
}

/// The engine limits the `run`/`eval` paths use: the defaults, except the JS
/// call-depth limit, which `KATAAN_MAX_CALL_DEPTH` may set (the native-stack
/// check still applies on top of it, so a large value cannot crash the
/// process; it only lets recursion go as deep as the stack allows).
fn cli_limits() -> kataan::limits::Limits {
    let mut limits = kataan::limits::Limits::default();
    if let Some(n) = std::env::var("KATAAN_MAX_CALL_DEPTH")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        limits.max_call_depth = n;
    }
    limits
}

/// The canonical path of the script or module file at `path` (the referrer its
/// imports resolve against), or `path` itself when it cannot be canonicalised.
fn script_key(path: &str) -> String {
    // (On Windows, without the verbatim `\\?\` prefix: Node never shows it.)
    std::fs::canonicalize(path)
        .map(|p| kataan::host::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| path.to_string())
}

/// How `kataan run <FILE>` runs a source file.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// An ES module: the entry of a Node-resolved module graph.
    Module,
    /// A CommonJS module, run through the CommonJS loader.
    CommonJs,
    /// A plain script (no module features used).
    Script,
}

/// How the file at `path` runs (ROADMAP §4.2):
///
/// - CommonJS when it is a `.cjs` file;
/// - an ES module when it is a `.mjs` file, sits in a package whose
///   `package.json` says `"type": "module"`, or its text is module code
///   (Node's syntax detection: a top-level `import`/`export`, or it parses
///   only as a module — top-level `await`, `import.meta`);
/// - CommonJS when it sits in a `"type": "commonjs"` package or uses
///   `require` / `module` / `exports` / `__filename` / `__dirname`;
/// - otherwise a plain script, as before modules existed: it keeps its
///   global-scope semantics and its printed completion value.
fn entry_kind(path: &str, source: &str) -> Entry {
    if path.ends_with(".cjs") || path.ends_with(".cts") {
        return Entry::CommonJs;
    }
    let resolver = kataan::host::resolve::Resolver::new();
    let declared = resolver.declared_type(std::path::Path::new(&script_key(path)));
    if path.ends_with(".mjs")
        || path.ends_with(".mts")
        || declared.as_deref() == Some("module")
        || kataan::host::resolve::looks_like_esm(source)
    {
        return Entry::Module;
    }
    if declared.as_deref() == Some("commonjs") || uses_commonjs(source) {
        return Entry::CommonJs;
    }
    Entry::Script
}

/// Whether `source` refers to one of the CommonJS module-scope bindings.
fn uses_commonjs(source: &str) -> bool {
    const NAMES: [&str; 5] = ["require", "module", "exports", "__filename", "__dirname"];
    if !NAMES.iter().any(|n| source.contains(n)) {
        return false;
    }
    let Ok(tokens) = Lexer::new(source).tokenize() else {
        return false;
    };
    tokens.iter().any(|t| {
        t.kind == TokenKind::Identifier
            && NAMES
                .iter()
                .any(|n| t.text(source.as_bytes()) == n.as_bytes())
    })
}

/// Runs the file at `path` as a Node-style entry — an ES module graph or a
/// CommonJS main module — with the full host runtime installed (`process`,
/// `Buffer`, web globals, timers, `require` and the `node:` builtins), then
/// drives the event loop to quiescence.
fn run_node(path: &str, kind: Entry, rest: &[&str]) -> ExitCode {
    use kataan::host::stdio;
    let key = script_key(path);
    // Output streams as the program runs (as in Node), not at exit.
    stdio::enable_streaming();
    let mut interp = kataan::nbexec::Interp::new_with_limits(cli_limits());
    with_source_maps(&mut interp);
    // The code cache (`--cache-dir` / `KATAAN_CACHE_DIR`): the bundled
    // `node:` modules, and every module and CommonJS module the run loads,
    // go through it.
    if let Some(cache) = ktbc::open_cache() {
        interp.set_code_cache(Some(cache));
    }
    let _ = kataan::host::lazy::install(&mut interp, false);
    let host = kataan::host::cjs::install(&mut interp);
    let exe = std::env::current_exe()
        .map(|p| kataan::host::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| String::from("kataan"));
    let mut argv = vec![exe.as_str(), key.as_str()];
    argv.extend_from_slice(rest);
    kataan::host::node::set_argv(&mut interp, &argv);
    // A throw from the main module goes to `process`'s uncaught-exception
    // handling (`uncaughtException` listeners, else printed and exit 1).
    let uncaught = |interp: &mut kataan::nbexec::Interp, e: kataan::nbexec::ExecError, esm| {
        kataan::host::timers::handle_uncaught(interp, e, esm)
            .map_err(|e| interp.exec_error_to_thrown(e, kataan::nbexec::ErrorPhase::Runtime))
    };
    kataan::host::timers::update_loop_time();
    let outcome = if kind == Entry::Module {
        match kataan::nbvm::evaluate_module_on_value(&mut interp, &key, &host) {
            Ok(()) => Ok(()),
            Err(Ok(v)) => uncaught(&mut interp, kataan::nbexec::ExecError::Throw(v), true),
            Err(Err(t)) => Err(t),
        }
    } else {
        interp.set_script_import_base(Some(key.clone()));
        match kataan::host::cjs::run_main(&mut interp, &key) {
            Ok(_) => Ok(()),
            Err(e) => uncaught(&mut interp, e, false),
        }
    };
    // The loop, then `beforeExit` (whose listeners may schedule more work),
    // until both leave nothing behind.
    let outcome = outcome.and_then(|()| {
        loop {
            kataan::host::timers::run_event_loop(&mut interp)
                .map_err(|e| interp.exec_error_to_thrown(e, kataan::nbexec::ErrorPhase::Runtime))?;
            kataan::host::cjs::before_exit(&mut interp)
                .map_err(|e| interp.exec_error_to_thrown(e, kataan::nbexec::ErrorPhase::Runtime))?;
            if !kataan::host::timers::is_alive() {
                return Ok(());
            }
        }
    });
    // The `exit` event, and `process.exitCode`.
    let outcome = outcome.and_then(|()| {
        kataan::host::cjs::finish(&mut interp)
            .map_err(|e| interp.exec_error_to_thrown(e, kataan::nbexec::ErrorPhase::Runtime))
    });
    // What the engine's own `console.log` captured (outside the host console).
    stdio::write_stdout(interp.output().as_bytes());
    let code = match outcome {
        Ok(code) => code,
        // A module of the graph that does not parse: Node's report, with
        // where it is.
        Err(t) if t.name == "SyntaxError" && t.phase == kataan::nbexec::ErrorPhase::Parse => {
            let head = interp.take_module_syntax_context().unwrap_or_default();
            stdio::write_stderr(
                format!("{head}{}\n\nKataan v{}\n", thrown_text(&t), kataan::VERSION).as_bytes(),
            );
            1
        }
        Err(t) => {
            stdio::write_stderr(
                format!("kataan: {path}: uncaught {}\n", thrown_text(&t)).as_bytes(),
            );
            1
        }
    };
    // The process ends here: let the exit reclaim the heap at once rather
    // than freeing it object by object.
    stdio::flush();
    kataan::host::timers::exit_process(code);
}

/// `name: message` for an uncaught error (just the name when there is no
/// message).
/// What a script's uncaught error `e` prints as: Node's report (the line
/// thrown at with a caret, the stack, the version line) for a thrown value,
/// else its name and message.
fn uncaught_report(interp: &mut kataan::nbexec::Interp, e: kataan::nbexec::ExecError) -> String {
    let parts = match &e {
        kataan::nbexec::ExecError::Throw(v) => Some(kataan::host::uncaught::parts(interp, *v)),
        _ => None,
    };
    let text = thrown_text(&interp.exec_error_to_thrown(e, kataan::nbexec::ErrorPhase::Runtime));
    match parts {
        Some(p) => kataan::host::uncaught::report(p, &text),
        None => format!("Uncaught {text}\n"),
    }
}

fn thrown_text(t: &kataan::nbexec::Thrown) -> String {
    if t.message.is_empty() {
        t.name.clone()
    } else {
        format!("{}: {}", t.name, t.message)
    }
}

/// Runs a read-eval-print loop on one persistent interpreter: each line runs on
/// the hosted bytecode VM (`Interp::run`), sharing the global environment and
/// the function table with every earlier line. Each line's AST is leaked to
/// `&'static` so values the persistent interpreter keeps in its globals can
/// reference it.
fn run_repl() -> ExitCode {
    use std::io::{self, BufRead, Write};

    let mut interp: kataan::nbexec::Interp = kataan::nbexec::Interp::new();
    println!(
        "kataan {} REPL — type JavaScript, Ctrl-D to exit",
        kataan::VERSION
    );

    let stdin = io::stdin();
    let mut shown = 0usize; // bytes of `console` output already printed
    loop {
        print!("> ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(e) => {
                eprintln!("kataan: read error: {e}");
                break;
            }
        }
        if line.trim().is_empty() {
            continue;
        }
        let program = match Parser::parse_program(&line) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                continue;
            }
        };
        // Leak the AST so its `&'static` borrow outlives values kept in globals.
        let program: &'static kataan::ast::Program = Box::leak(Box::new(program));
        match interp.run(program) {
            Ok(value) => {
                // Flush any new `console` output, then the completion value.
                let out = interp.output();
                if out.len() > shown {
                    print!("{}", &out[shown..]);
                    shown = out.len();
                }
                let disp = interp.display(value);
                if !disp.is_empty() && disp != "undefined" {
                    println!("{disp}");
                }
            }
            Err(e) => eprintln!("Uncaught {e:?}"),
        }
    }
    println!();
    ExitCode::SUCCESS
}

fn print_usage() {
    println!(
        "kataan {} — a JavaScript engine in pure Rust\n\
         \n\
         USAGE:\n    \
         kataan lex <FILE>         tokenize a script file\n    \
         kataan lex -e <SOURCE>    tokenize a source string\n    \
         kataan parse <FILE>       parse a program and dump its AST\n    \
         kataan parse -e <SOURCE>  parse a source string and dump its AST\n    \
         kataan run <FILE>         run a script, an ES / CommonJS / TypeScript module, or a .ktbc file\n    \
         kataan run -e <SOURCE>    run a source string\n    \
         kataan eval <FILE>        alias for `run`\n    \
         kataan eval -e <SOURCE>   alias for `run -e`\n    \
         kataan repl               start an interactive REPL\n    \
         kataan wasm [--dir H[::G]] [--env K=V] <FILE.wasm> [ARGS..]  run a WASI program
    \
         kataan strip <FILE.ts>    print a TypeScript file with its types stripped\n    \
         kataan test [PATHS..]     run test files (node:test); see `kataan test --help`\n    \
         kataan compile <FILE> -o <OUT.ktbc> [--bare] [--no-source]  compile a script to a bytecode artifact\n    \
         kataan run --cache-dir <DIR> <FILE>  run a script through a bytecode cache (or KATAAN_CACHE_DIR)\n    \
         kataan --version          print the version\n    \
         kataan --help             show this help",
        kataan::VERSION
    );
}
