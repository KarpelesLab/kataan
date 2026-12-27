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
//! kataan -e SOURCE / -p SOURCE    # as `node -e` / `node -p` (--input-type=module)
//! kataan run   --cache-dir DIR FILE  # through a bytecode cache
//! kataan --permission --allow-fs-read=DIR FILE  # Node's permission model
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
use kataan::nbexec::module::ModuleHost;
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
    // glibc gives each new thread its own malloc arena (64 MiB of address
    // space each, up to eight per core): a program with a hundred threads
    // of blocking I/O would reach the cap above through reservations alone.
    // A few shared arenas serve the C library's own small allocations (the
    // engine allocates through its own pool).
    #[cfg(target_env = "gnu")]
    {
        const M_ARENA_MAX: i32 = -8;
        unsafe extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        // SAFETY: `mallopt` takes two integers and only adjusts the
        // allocator's tuning; it runs before any thread is started.
        unsafe {
            mallopt(M_ARENA_MAX, 4);
        }
    }
}

fn main() -> ExitCode {
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    limit_address_space();
    // Signals as Node sets them up: dispositions inherited as ignored back to
    // their defaults, and buffered stdout written out before a signal's
    // default action ends the process (`kataan::host::signals`).
    kataan::host::signals::cli_startup();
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
    // (Node options may come from the environment too.)
    let node_options = std::env::var("NODE_OPTIONS").ok();
    // Node's permission model (`--permission`, `--allow-fs-read=…`).
    if let Err(code) = take_permission_flags(&mut args, node_options.as_deref()) {
        return code;
    }
    // `--cache-dir DIR` (before the command, or right after `run`/`eval`).
    ktbc::take_cache_flag(&mut args);
    take_source_maps_flag(&mut args, node_options.as_deref());
    if let Err(e) = kataan::host::cjs::take_import_map_flag(&mut args) {
        eprintln!("kataan: {e}");
        return ExitCode::FAILURE;
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    // `-e` / `-p` source (`kataan -e CODE`, `kataan run -p CODE`, ...).
    if let Some(eval) = parse_eval(&args) {
        return run_eval(&eval);
    }

    match args.as_slice() {
        // `kataan` alone on a terminal starts the REPL, as `node` does.
        [] if std::io::IsTerminal::is_terminal(&std::io::stdin()) => run_repl(),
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
        // A WASI command module (`wasm_cmd.rs`).
        ["wasm", rest @ ..] => wasm_cmd::run(rest),
        ["run", rest @ ..] if wasm_cmd::is_wasm_invocation(rest) => wasm_cmd::run(rest),
        // `run` accepts either JS source or a compiled `.ktbc` artifact (detected
        // by its `KTBC` magic).
        ["eval" | "run", path, rest @ ..] => run_file(path, rest),
        // Compile JS to a `.ktbc` bytecode artifact (Phase D′; `ktbc.rs`).
        ["compile", rest @ ..] => ktbc::compile_cmd(rest),
        // `nbrun` is a legacy alias of `run` (there is one engine).
        ["nbrun", path] if refused_entry(path).is_some() => ExitCode::FAILURE,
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
        ["hostrun", path] if refused_entry(path).is_some() => ExitCode::FAILURE,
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

/// How `--input-type` says to run `-e` / `-p` source.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputType {
    /// Not given: an ES module when the source has module syntax (Node's
    /// detection), else CommonJS.
    Detect,
    /// `--input-type=commonjs`.
    CommonJs,
    /// `--input-type=module`.
    Module,
}

/// A `-e` / `-p` invocation (see [`parse_eval`]).
struct EvalArgs<'a> {
    /// The source to run.
    source: &'a str,
    /// `-p` / `--print`: print the completion value.
    print: bool,
    input: InputType,
    /// What follows the options: `process.argv[1..]`.
    rest: &'a [&'a str],
}

/// The `-e` / `-p` options of `args`, as `node` takes them — `-e CODE`,
/// `--eval CODE`, `-p CODE`, `--print CODE`, `-pe CODE`, `-p -e CODE`,
/// `--input-type=module|commonjs` — after an optional `run` / `eval` (or the
/// legacy `nbrun` / `hostrun`) command word. `None` when `args` is no such
/// invocation. What follows the options is the script's arguments.
fn parse_eval<'a>(args: &'a [&'a str]) -> Option<EvalArgs<'a>> {
    let mut i = usize::from(matches!(
        args.first(),
        Some(&("run" | "eval" | "nbrun" | "hostrun"))
    ));
    let mut source = None;
    let mut print = false;
    let mut input = InputType::Detect;
    let mut saw_eval = false;
    while let Some(&a) = args.get(i) {
        i += 1;
        match a {
            "-e" | "--eval" => {
                saw_eval = true;
                source = Some(*args.get(i)?);
                i += 1;
            }
            "-p" | "--print" => {
                saw_eval = true;
                print = true;
                // (`-p` takes the source too, unless an option follows.)
                if let Some(&next) = args.get(i)
                    && !next.starts_with('-')
                {
                    source = Some(next);
                    i += 1;
                }
            }
            "-pe" | "-ep" => {
                saw_eval = true;
                print = true;
                source = Some(*args.get(i)?);
                i += 1;
            }
            "--" => break,
            "--input-type" => {
                input = input_type(args.get(i)?)?;
                i += 1;
            }
            _ => {
                if let Some(v) = a.strip_prefix("--input-type=") {
                    input = input_type(v)?;
                } else if let Some(v) = a.strip_prefix("--eval=") {
                    saw_eval = true;
                    source = Some(v);
                } else if let Some(v) = a.strip_prefix("--print=") {
                    saw_eval = true;
                    print = true;
                    source = Some(v);
                } else {
                    i -= 1;
                    break;
                }
            }
        }
    }
    if !saw_eval {
        return None;
    }
    Some(EvalArgs {
        source: source?,
        print,
        input,
        rest: &args[i..],
    })
}

fn input_type(v: &str) -> Option<InputType> {
    match v {
        "commonjs" => Some(InputType::CommonJs),
        "module" => Some(InputType::Module),
        _ => None,
    }
}

/// `kataan -e CODE` / `kataan -p CODE`, as `node -e` / `node -p`:
///
/// - CommonJS input runs as a script in the global scope with `require`
///   (resolving from the working directory), `module`, `exports`,
///   `__filename` (`[eval]`) and `__dirname` (`.`) defined as globals; with
///   `-p`, its completion value is printed as `console.log` prints it.
/// - ES module input (`--input-type=module`, or module syntax) runs as the
///   module `[eval1]` in the working directory; `-p` is refused there, as in
///   Node.
///
/// Source that names none of the CommonJS bindings runs without installing
/// the CommonJS loader (it would only cost startup).
fn run_eval(eval: &EvalArgs<'_>) -> ExitCode {
    let module = match eval.input {
        InputType::Module => true,
        InputType::CommonJs => false,
        InputType::Detect => kataan::host::resolve::looks_like_esm(eval.source),
    };
    if module {
        if eval.print {
            kataan::host::stdio::write_stderr(
                b"Error [ERR_EVAL_ESM_CANNOT_PRINT]: --print cannot be used with ESM input\n",
            );
            return ExitCode::FAILURE;
        }
        return run_node_with("", Entry::Module, eval.rest, Some(eval.source));
    }
    let source = eval.source;
    kataan::host::uncaught::set_eval_source(source);
    let cjs = mentions(source, &CJS_NAMES) || mentions(source, &EVAL_BUILTINS);
    run_script_prepared("<argv>", eval.rest, Some((cjs, eval.print)), |_| {
        match Parser::parse_program(source) {
            // (Leaked, as `run_script`'s.)
            Ok(p) => Ok(ktbc::Prepared::Program(Box::leak(Box::new(p)))),
            Err(e) => Err(report_syntax_error("<argv>", source, &e)),
        }
    })
}

/// The working directory's `name` entry (`[eval1]`), the key of a `-e`
/// module.
fn cwd_entry(name: &str) -> String {
    let dir = std::env::current_dir()
        .map(|p| kataan::host::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| String::from("."));
    let sep = if cfg!(windows) { '\\' } else { '/' };
    if dir.ends_with(sep) {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// The Node module host, serving `-e` module source as the module `key`.
struct EvalHost<'a> {
    inner: &'a kataan::host::cjs::NodeModuleHost,
    key: &'a str,
    source: &'a str,
}

impl ModuleHost for EvalHost<'_> {
    fn resolve(&self, specifier: &str, referrer: Option<&str>) -> Result<String, String> {
        if specifier == self.key && referrer.is_none() {
            return Ok(self.key.to_string());
        }
        self.inner.resolve(specifier, referrer)
    }
    fn load(&self, key: &str) -> Result<String, String> {
        if key == self.key {
            return Ok(self.source.to_string());
        }
        self.inner.load(key)
    }
    fn load_typed(&self, key: &str, type_attr: Option<&str>) -> Result<String, String> {
        if key == self.key {
            return Ok(self.source.to_string());
        }
        self.inner.load_typed(key, type_attr)
    }
    fn load_bytes(&self, key: &str) -> Result<Vec<u8>, String> {
        if key == self.key {
            return Ok(self.source.as_bytes().to_vec());
        }
        self.inner.load_bytes(key)
    }
    fn import_meta_paths(&self, key: &str) -> Option<(String, String)> {
        self.inner.import_meta_paths(key)
    }
    fn resolve_url(&self, specifier: &str, referrer: &str) -> Result<String, String> {
        self.inner.resolve_url(specifier, referrer)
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
    if let Some(code) = refused_entry(path) {
        return code;
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.starts_with(b"KTBC") => ktbc::run_bare(bytes, path),
        // A hosted script artifact (`kataan compile`'s default output).
        Ok(bytes) if kataan::artifact::script::is_script_artifact(&bytes) => {
            run_script_prepared(path, rest, None, |_| ktbc::load_artifact(bytes, path))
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

/// Runs `source` as a plain script — global-scope semantics, as before
/// modules existed; like Node, its completion value is not printed — with the
/// full host runtime
/// (`kataan::host::lazy`: the costly groups install on first use) and
/// streaming stdio, then drives the event loop to quiescence. Backs `run`,
/// `eval`, `nbrun` and `hostrun` for a file that is not a module (`-e` source
/// goes through [`run_eval`]). An uncaught throw does not un-print what ran before it.
fn run_script(source: &str, origin: &str) -> ExitCode {
    // With a code cache (`--cache-dir` / `KATAAN_CACHE_DIR`), a script file
    // runs from cached bytecode when its text was compiled before.
    if origin != "<argv>"
        && let Some(cache) = ktbc::open_cache()
    {
        return run_script_prepared(origin, &[], None, |interp| {
            interp.set_code_cache(Some(cache.clone()));
            ktbc::cached_script(&cache, source, origin)
        });
    }
    run_script_prepared(origin, &[], None, |_| match Parser::parse_program(source) {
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
///
/// `eval` is `Some((cjs, print))` for `-e` / `-p` source (`origin` is then
/// `<argv>` and `rest` is `process.argv[1..]`): `cjs` defines the CommonJS
/// bindings as globals ([`run_eval`]), `print` prints the completion value.
fn run_script_prepared(
    origin: &str,
    rest: &[&str],
    eval: Option<(bool, bool)>,
    prepare: impl FnOnce(&mut kataan::nbexec::Interp) -> Result<ktbc::Prepared, ExitCode>,
) -> ExitCode {
    use kataan::host::stdio;
    stdio::enable_streaming();
    let mut interp = kataan::nbexec::Interp::new_with_limits(cli_limits());
    with_source_maps(&mut interp);
    let (cjs, print) = eval.unwrap_or((false, false));
    // (The CommonJS loader needs `process`'s Node half at once.)
    let deferred = kataan::host::lazy::install(&mut interp, !cjs);
    if eval.is_some() {
        let exe = current_exe();
        let mut argv = vec![exe.as_str()];
        argv.extend_from_slice(rest);
        kataan::host::node::set_argv(&mut interp, &argv);
        if cjs {
            let _ = kataan::host::cjs::install(&mut interp);
            if let Err(e) = kataan::host::cjs::define_eval_globals(&mut interp, true) {
                let report = uncaught_report(&mut interp, e);
                stdio::write_stderr(report.as_bytes());
                return ExitCode::FAILURE;
            }
        }
        // (Its dynamic `import()`s resolve from the working directory.)
        interp.set_script_import_base(Some(cwd_entry("[eval]")));
        interp.set_script_origin("[eval]", kataan::nbvm::srcpos::OriginKind::Script);
    } else {
        let key = script_key(origin);
        let mut argv = vec!["kataan", key.as_str()];
        argv.extend_from_slice(rest);
        kataan::host::node::set_argv(&mut interp, &argv);
        // (Node runs a script file's code as a CommonJS module's.)
        interp.set_script_origin(&key, kataan::nbvm::srcpos::OriginKind::NodeScript);
        interp.set_script_import_base(Some(key));
    }
    // The permission model's start-up warnings come from `process`'s Node
    // half: with `--permission`, it goes in now.
    if kataan::host::permission::enabled() {
        use kataan::host::lazy::{Group, load_group};
        let loaded = interp.with_ctx(|cx| load_group(cx, &deferred, Group::Process));
        if let Err(e) = loaded {
            let report = uncaught_report(&mut interp, kataan::nbexec::ExecError::Throw(e));
            stdio::write_stderr(report.as_bytes());
            return ExitCode::FAILURE;
        }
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
    // (Node never prints a script's completion value, but for `-p`'s.)
    let ran = match ran {
        Ok(v) if print => print_value(&mut interp, v),
        r => r.map(|_| ()),
    };
    let outcome = match ran {
        Ok(()) => Ok(()),
        Err(e) => kataan::host::timers::handle_uncaught(&mut interp, e, false)
            .map_err(|e| rt(&mut interp, e)),
    };
    let outcome = outcome.and_then(|()| {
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
        Ok(code)
    });
    // What the engine's own `console` captured (outside the host console).
    stdio::write_stdout(interp.output().as_bytes());
    let code = match outcome {
        Ok(code) => code,
        Err(report) => {
            stdio::write_stderr(report.as_bytes());
            1
        }
    };
    // The process ends here: let the exit reclaim the heap at once.
    stdio::flush();
    kataan::host::timers::exit_process(code);
}

/// `-p`'s output: `console.log(v)` from an `exit` listener on `process`
/// (as Node prints it: after the event loop, and after the `exit`
/// listeners the script added).
fn print_value(
    interp: &mut kataan::nbexec::Interp,
    v: kataan::nanbox::NanBox,
) -> Result<(), kataan::nbexec::ExecError> {
    use kataan::nanbox::NanBox;
    // (Both kept for the life of the process.)
    let value = interp.persist(v);
    let print = interp.register_fn("print", 0, move |cx, _this, _args| {
        let g = cx.global();
        let console = cx.get(g, "console")?;
        let log = cx.get(console, "log")?;
        let v = cx.persistent(value);
        cx.call(log, console, &[v])?;
        Ok(NanBox::undefined())
    });
    let print = interp.persist(print);
    interp
        .with_ctx(|cx| {
            let g = cx.global();
            let process = cx.get(g, "process")?;
            let on = cx.get(process, "on")?;
            let exit = cx.string("exit");
            let f = cx.persistent(print);
            cx.call(on, process, &[exit, f]).map(|_| ())
        })
        .map_err(kataan::nbexec::ExecError::Throw)
}

/// This executable's path (`process.argv[0]`), without Windows' verbatim
/// prefix.
fn current_exe() -> String {
    std::env::current_exe()
        .map(|p| kataan::host::winpath::strip_verbatim(&p.to_string_lossy()))
        .unwrap_or_else(|_| String::from("kataan"))
}

/// Takes Node's permission flags (`--permission`, `--allow-fs-read=…`, …:
/// `kataan::host::permission`) out of `args` — where Node options go:
/// before the command and the script, after `run` / `eval`, among
/// `--cache-dir DIR` and `--enable-source-maps` — and from `node_options`
/// (`NODE_OPTIONS`), then sets the model up before anything runs. A usage
/// error is reported: its exit code.
fn take_permission_flags(
    args: &mut Vec<String>,
    node_options: Option<&str>,
) -> Result<(), ExitCode> {
    use kataan::host::permission::{FlagError, Flags};
    let mut flags = Flags::default();
    let mut i = 0;
    let taken = loop {
        let Some(a) = args.get(i) else { break Ok(()) };
        match flags.take(args, i) {
            Ok(0) => {}
            Ok(n) => {
                args.drain(i..i + n);
                continue;
            }
            Err(e) => break Err(e),
        }
        i += match a.as_str() {
            "run" | "eval" if i == 0 => 1,
            "--enable-source-maps" => 1,
            "--cache-dir" | "--import-map" => 2,
            a if a.starts_with("--cache-dir=") || a.starts_with("--import-map=") => 1,
            _ => break Ok(()),
        };
    };
    let applied = taken
        .and_then(|()| node_options.map_or(Ok(()), |o| flags.take_env(o)))
        .and_then(|()| flags.apply());
    applied.map_err(|e| {
        let (mut text, code) = e.report();
        if e == FlagError::MissingPermission {
            text.push_str(&format!("\nKataan v{}\n", kataan::VERSION));
        }
        kataan::host::stdio::write_stderr(text.as_bytes());
        ExitCode::from(code)
    })
}

/// With `--permission`, the exit code of an entry file `path` the model
/// does not let the program read, once its refusal is reported (Node's
/// uncaught `ERR_ACCESS_DENIED`).
fn refused_entry(path: &str) -> Option<ExitCode> {
    if !kataan::host::permission::enabled() {
        return None;
    }
    let report = kataan::host::permission::entry_refusal(&script_key(path))?;
    let text = format!("{report}\nKataan v{}\n", kataan::VERSION);
    kataan::host::stdio::write_stderr(text.as_bytes());
    kataan::host::stdio::flush();
    Some(ExitCode::FAILURE)
}

/// `--enable-source-maps` (Node's flag), given before the command or right
/// after `run`/`eval`, or in `NODE_OPTIONS`: stack traces show the original
/// positions of code that names a source map (see [`with_source_maps`]).
static SOURCE_MAPS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Takes `--enable-source-maps` out of `args`, or finds it in
/// `node_options` (`NODE_OPTIONS`; see [`SOURCE_MAPS`]).
fn take_source_maps_flag(args: &mut Vec<String>, node_options: Option<&str>) {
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
        node_options.is_some_and(|o| o.split_whitespace().any(|f| f == FLAG))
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
    /// No file: the interactive REPL ([`REPL_ENTRY`]).
    Repl,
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
///   global-scope semantics.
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

/// The CommonJS module-scope bindings.
const CJS_NAMES: [&str; 5] = ["require", "module", "exports", "__filename", "__dirname"];

/// The builtin modules `node -e` code sees as globals (see
/// `kataan::host::cjs::define_eval_globals`).
const EVAL_BUILTINS: [&str; 38] = [
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "net",
    "os",
    "path",
    "perf_hooks",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
];

/// Whether `source` refers to one of the CommonJS module-scope bindings.
fn uses_commonjs(source: &str) -> bool {
    mentions(source, &CJS_NAMES)
}

/// Whether one of `names` is an identifier in `source`.
fn mentions(source: &str, names: &[&str]) -> bool {
    if !names.iter().any(|n| source.contains(n)) {
        return false;
    }
    let Ok(tokens) = Lexer::new(source).tokenize() else {
        return false;
    };
    tokens.iter().any(|t| {
        t.kind == TokenKind::Identifier
            && names
                .iter()
                .any(|n| t.text(source.as_bytes()) == n.as_bytes())
    })
}

/// Runs the file at `path` as a Node-style entry — an ES module graph or a
/// CommonJS main module — with the full host runtime installed (`process`,
/// `Buffer`, web globals, timers, `require` and the `node:` builtins), then
/// drives the event loop to quiescence. ([`Entry::Repl`]: no file, the
/// interactive REPL.)
fn run_node(path: &str, kind: Entry, rest: &[&str]) -> ExitCode {
    run_node_with(path, kind, rest, None)
}

/// [`run_node`]; with `eval_source`, an [`Entry::Module`] entry is that
/// `-e` source, run as the module `[eval1]` of the working directory (and
/// `rest` is `process.argv[1..]`).
fn run_node_with(path: &str, kind: Entry, rest: &[&str], eval_source: Option<&str>) -> ExitCode {
    use kataan::host::stdio;
    let key = if eval_source.is_some() {
        cwd_entry("[eval1]")
    } else if kind == Entry::Repl {
        String::new()
    } else {
        script_key(path)
    };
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
    // (`-e` module source sees the builtin modules as globals too.)
    if eval_source.is_some()
        && let Err(e) = kataan::host::cjs::define_eval_globals(&mut interp, false)
    {
        stdio::write_stderr(uncaught_report(&mut interp, e).as_bytes());
        return ExitCode::FAILURE;
    }
    let exe = current_exe();
    let mut argv = vec![exe.as_str()];
    if kind != Entry::Repl && eval_source.is_none() {
        argv.push(key.as_str());
    }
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
        let evaluated = match eval_source {
            Some(source) => {
                let eval_host = EvalHost {
                    inner: &host,
                    key: &key,
                    source,
                };
                kataan::nbvm::evaluate_module_on_value(&mut interp, &key, &eval_host)
            }
            None => kataan::nbvm::evaluate_module_on_value(&mut interp, &key, &host),
        };
        match evaluated {
            Ok(()) => Ok(()),
            Err(Ok(v)) => uncaught(&mut interp, kataan::nbexec::ExecError::Throw(v), true),
            Err(Err(t)) => Err(t),
        }
    } else if kind == Entry::Repl {
        let program = match Parser::parse_program(REPL_ENTRY) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("kataan: the REPL entry failed to parse: {e}");
                return ExitCode::FAILURE;
            }
        };
        // (Leaked: what it defines outlives this frame.)
        let program: &'static kataan::ast::Program = Box::leak(Box::new(program));
        match interp.run(program) {
            Ok(_) => Ok(()),
            Err(e) => uncaught(&mut interp, e, false),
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

/// What the interactive REPL runs (as `node` with no script does): a
/// greeting, then `node:repl` on stdin / stdout in the global scope.
const REPL_ENTRY: &str = r#"process.stdout.write("Welcome to Kataan v" + process.versions.kataan + ".\nType \".help\" for more information.\n");
__kataan_cjs.createRequire(process.cwd() + "/[repl]")("repl").start({ useGlobal: true });"#;

/// `kataan repl`, and `kataan` alone on a terminal: the `node:repl` REPL
/// with the host runtime (a [`run_node`] with no entry file).
fn run_repl() -> ExitCode {
    run_node("", Entry::Repl, &[])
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
         kataan run -e <SOURCE>    run a source string (CommonJS, as `node -e`; also `kataan -e`)\n    \
         kataan -p <SOURCE>        run a source string and print its value (as `node -p`)\n    \
         kataan --input-type=module -e <SOURCE>  run a source string as an ES module\n    \
         kataan eval <FILE>        alias for `run`\n    \
         kataan eval -e <SOURCE>   alias for `run -e`\n    \
         kataan repl               start an interactive REPL\n    \
         kataan wasm [--dir H[::G]] [--env K=V] <FILE.wasm> [ARGS..]  run a WASI program
    \
         kataan strip <FILE.ts>    print a TypeScript file with its types stripped\n    \
         kataan test [PATHS..]     run test files (node:test); see `kataan test --help`\n    \
         kataan compile <FILE> -o <OUT.ktbc> [--bare] [--no-source]  compile a script to a bytecode artifact\n    \
         kataan run --cache-dir <DIR> <FILE>  run a script through a bytecode cache (or KATAAN_CACHE_DIR)\n    \
         kataan --permission [--allow-fs-read=<PATH|*>] [--allow-fs-write=<PATH|*>] [--allow-child-process]\n    \
                [--allow-worker] [--allow-wasi] [--allow-addons] <FILE>  run under Node's permission model\n    \
         kataan run --import-map=<FILE> <FILE>  resolve ES module imports through an import map\n    \
         kataan --version          print the version\n    \
         kataan --help             show this help",
        kataan::VERSION
    );
}
