//! `kataan wasm [OPTIONS] FILE.wasm [ARGS…]` (also `kataan run FILE.wasm`):
//! runs a WASI (`wasi_snapshot_preview1`) command module on the engine's
//! WebAssembly runtime.
//!
//! ```text
//! --dir HOST[::GUEST]   preopen host directory HOST as GUEST (default: HOST)
//! --env NAME=VALUE      set a guest environment variable
//! --env NAME            pass the host's NAME through
//! --                    end of options
//! ```
//!
//! The program sees only these: its arguments (the file name, then ARGS),
//! the given environment and the preopened directories. Its exit code is
//! the process's; a trap exits with 134. A `.wat` file is assembled first.

use std::process::ExitCode;

/// Whether `args` (what follows `run`) is a WASI invocation: wasm options,
/// then a `.wasm` / `.wat` file.
pub(crate) fn is_wasm_invocation(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "--dir" | "--env" => i += 2,
            "--" => return args.get(i + 1).is_some_and(|f| is_wasm_file(f)),
            a => return is_wasm_file(a),
        }
    }
    false
}

fn is_wasm_file(a: &str) -> bool {
    a.ends_with(".wasm") || a.ends_with(".wat")
}

#[cfg(feature = "wasi")]
fn usage() -> ExitCode {
    eprintln!(
        "usage: kataan wasm [--dir HOST[::GUEST]]... [--env NAME[=VALUE]]... FILE.wasm [ARGS...]"
    );
    ExitCode::FAILURE
}

/// Runs `kataan wasm` with the arguments after the subcommand.
pub(crate) fn run(args: &[&str]) -> ExitCode {
    #[cfg(not(feature = "wasi"))]
    {
        let _ = args;
        eprintln!("kataan: built without the `wasi` feature");
        ExitCode::FAILURE
    }
    #[cfg(feature = "wasi")]
    run_wasi(args)
}

#[cfg(feature = "wasi")]
fn run_wasi(args: &[&str]) -> ExitCode {
    use kataan::wasi::{Wasi, WasiConfig, run::default_limits, run_module};
    let mut cfg = WasiConfig::default();
    let mut i = 0;
    let file = loop {
        let Some(&a) = args.get(i) else {
            return usage();
        };
        match a {
            "-h" | "--help" => {
                let _ = usage();
                return ExitCode::SUCCESS;
            }
            "--dir" => {
                let Some(spec) = args.get(i + 1) else {
                    return usage();
                };
                let (host, guest) = spec.split_once("::").unwrap_or((spec, spec));
                cfg.preopens.push((guest.to_string(), host.into()));
                i += 2;
            }
            "--env" => {
                let Some(spec) = args.get(i + 1) else {
                    return usage();
                };
                match spec.split_once('=') {
                    Some((k, v)) => cfg.env.push((k.to_string(), v.to_string())),
                    None => {
                        if let Ok(v) = std::env::var(spec) {
                            cfg.env.push((spec.to_string(), v));
                        }
                    }
                }
                i += 2;
            }
            "--" => {
                let Some(&f) = args.get(i + 1) else {
                    return usage();
                };
                i += 2;
                break f;
            }
            a if a.starts_with("--") => {
                eprintln!("kataan wasm: unknown option {a}");
                return usage();
            }
            f => {
                i += 1;
                break f;
            }
        }
    };
    let bytes = match std::fs::read(file) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kataan: cannot read {file}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let bytes = if bytes.starts_with(b"\0asm") {
        bytes
    } else {
        let text = String::from_utf8_lossy(&bytes);
        match kataan::wasm_spec::wat_to_binary(&text) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("kataan: {file}: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    cfg.args.push(file.to_string());
    cfg.args.extend(args[i..].iter().map(|s| s.to_string()));
    let mut wasi = match Wasi::new(cfg) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("kataan: --dir {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = match run_module(&bytes, &mut wasi, default_limits()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("kataan: {file}: {e}");
            134
        }
    };
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}
