//! Compiled scripts on the command line (ROADMAP §2.3 / §4.6):
//!
//! - `kataan compile FILE -o OUT.ktbc` writes a **hosted script artifact**
//!   (`kataan::artifact::script`): the script compiled for the hosted tier
//!   plus its global declaration lists, so `kataan run OUT.ktbc` runs the
//!   whole language — with the host runtime and event loop — exactly as
//!   `kataan run FILE` would. `--bare` writes the older bare-tier `KTBC`
//!   artifact instead (a self-contained realm, no host: the sandboxed
//!   subset); `--no-source` leaves the program text out of a hosted artifact
//!   (`Function.prototype.toString` then shows no source).
//! - `kataan run X.ktbc` loads either kind **lazily** (proto headers verified
//!   at load, each body decoded and verified on its first call).
//! - With a code cache — `--cache-dir DIR` or `KATAAN_CACHE_DIR` — `kataan run
//!   FILE` for a plain script looks its text up in a content-addressed store
//!   (`kataan::artifact::store`) under `DIR`: a hit runs the cached bytecode
//!   without parsing or compiling; a miss compiles, runs, and caches.

use kataan::artifact::script::{self, CompiledScript};
use kataan::artifact::store::{ArtifactStore, DiskTrust};
use kataan::artifact::{SharedBytes, host_tag};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::OnceLock;

/// A script ready to run: parsed, or compiled ahead.
pub(crate) enum Prepared {
    /// A parsed program (`Interp::run` compiles it).
    Program(&'static kataan::ast::Program),
    /// Compiled for the hosted tier (`Interp::run_compiled`).
    Compiled(CompiledScript),
}

static CACHE_FLAG: OnceLock<PathBuf> = OnceLock::new();

/// Removes a `--cache-dir DIR` / `--cache-dir=DIR` option from `args` when it
/// comes before the command or right after `run` / `eval` (so a script's own
/// arguments are never taken), recording it for [`cache_dir`].
pub(crate) fn take_cache_flag(args: &mut Vec<String>) {
    let at = match args.first().map(String::as_str) {
        Some("run" | "eval") => 1,
        _ => 0,
    };
    let Some(arg) = args.get(at) else {
        return;
    };
    let (dir, n) = if arg == "--cache-dir" {
        match args.get(at + 1) {
            Some(d) => (d.clone(), 2),
            None => return,
        }
    } else if let Some(d) = arg.strip_prefix("--cache-dir=") {
        (d.to_owned(), 1)
    } else {
        return;
    };
    args.drain(at..at + n);
    let _ = CACHE_FLAG.set(PathBuf::from(dir));
}

/// The code-cache directory: `--cache-dir`, else a non-empty
/// `KATAAN_CACHE_DIR`, else none.
pub(crate) fn cache_dir() -> Option<PathBuf> {
    if let Some(d) = CACHE_FLAG.get() {
        return Some(d.clone());
    }
    std::env::var_os("KATAAN_CACHE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The function-table length a script starts with in the CLI's runtime (what
/// `run_script` sets up): the `base` its ids are compiled against.
fn runtime_base() -> u32 {
    let mut interp = kataan::nbexec::Interp::new_with_limits(kataan::limits::Limits::default());
    let _ = kataan::host::lazy::install(&mut interp, true);
    interp.vm_table_len()
}

/// `kataan compile FILE -o OUT [--bare] [--no-source]`.
pub(crate) fn compile_cmd(args: &[&str]) -> ExitCode {
    let (mut path, mut out, mut bare, mut with_source) = (None, None, false, true);
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        match a {
            "-o" => out = it.next().copied(),
            "--bare" => bare = true,
            "--no-source" => with_source = false,
            _ if path.is_none() && !a.starts_with('-') => path = Some(a),
            _ => {
                eprintln!("kataan: compile: unexpected argument `{a}`");
                return compile_usage();
            }
        }
    }
    let (Some(path), Some(out)) = (path, out) else {
        return compile_usage();
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kataan: cannot read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let source = match crate::ts::source_for(path, &bytes) {
        Ok(s) => s,
        Err(code) => return code,
    };
    let program = match kataan::parser::Parser::parse_program(&source) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kataan: {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let artifact = if bare {
        kataan::nbvm::compile_program(&program).map(|p| kataan::bytecode::serialize(&p))
    } else {
        let base = runtime_base();
        script::compile(&program, base)
            .map(|s| script::serialize(&s, with_source.then_some(source.as_str())))
    };
    let artifact = match artifact {
        Ok(a) => a,
        Err(e) => {
            eprintln!("kataan: {path}: cannot compile to bytecode: {e:?}");
            return ExitCode::FAILURE;
        }
    };
    match std::fs::write(out, &artifact) {
        Ok(()) => {
            eprintln!("kataan: wrote {} ({} bytes)", out, artifact.len());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kataan: cannot write {out}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn compile_usage() -> ExitCode {
    eprintln!("usage: kataan compile <FILE> -o <OUT.ktbc> [--bare] [--no-source]");
    ExitCode::FAILURE
}

/// Loads the hosted script artifact `bytes` read from `path` (lazily).
pub(crate) fn load_artifact(bytes: Vec<u8>, path: &str) -> Result<Prepared, ExitCode> {
    match script::deserialize(&SharedBytes::from(bytes), None) {
        Ok(s) => Ok(Prepared::Compiled(s)),
        Err(e) => {
            eprintln!("kataan: {path}: invalid bytecode artifact: {e:?}");
            Err(ExitCode::FAILURE)
        }
    }
}

/// Loads and runs a bare-tier `KTBC` artifact (`compile --bare`): a
/// self-contained realm with no host interpreter (`ROADMAP.md` §2.0),
/// printing any `console` output and a non-empty completion value. A `.ktbc`
/// file is untrusted input: the lazy loader verifies every proto header now
/// and each body when it faults in (a body failing verification throws).
pub(crate) fn run_bare(bytes: Vec<u8>, origin: &str) -> ExitCode {
    let protos = match kataan::bytecode::deserialize_lazy(SharedBytes::from(bytes)) {
        Ok(p) => p,
        Err(kataan::bytecode::DecodeError::Unverified(e)) => {
            eprintln!("kataan: {origin}: bytecode failed verification: {e:?}");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            eprintln!("kataan: {origin}: invalid bytecode artifact: {e:?}");
            return ExitCode::FAILURE;
        }
    };
    let mut realm = kataan::realm::Realm::new();
    match kataan::nbvm::run_program_capturing(&mut realm, &protos, 0, &[]) {
        Ok((value, output)) => {
            print!("{output}");
            let completion = realm.to_display_string(value);
            if !completion.is_empty() && completion != "undefined" {
                println!("{completion}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kataan: {origin}: {e:?}");
            ExitCode::FAILURE
        }
    }
}

/// What a cache entry is filed under besides the source: this build of the
/// engine (its version and executable's size and modification time), so a
/// rebuilt `kataan` never runs another build's bytecode.
fn build_tag() -> u64 {
    let mut tag = kataan::artifact::fnv1a64(kataan::VERSION.as_bytes());
    if let Ok(meta) = std::env::current_exe().and_then(std::fs::metadata) {
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64);
        tag ^= meta.len().rotate_left(21) ^ mtime.rotate_left(43);
    }
    tag
}

/// A second, independent fingerprint of the source (length and a
/// multiply-rotate hash over 8-byte words), stored in the entry and checked on
/// a hit: a content-key collision then misses instead of running another
/// script's code.
fn fingerprint(source: &[u8]) -> [u8; 16] {
    let mut h: u64 = 0x9e37_79b9_7f4a_7c15;
    let (words, rest) = source.as_chunks::<8>();
    for w in words {
        h = (h ^ u64::from_le_bytes(*w))
            .wrapping_mul(0xff51_afd7_ed55_8ccd)
            .rotate_left(29);
    }
    for &b in rest {
        h = (h ^ u64::from(b)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&(source.len() as u64).to_le_bytes());
    out[8..].copy_from_slice(&h.to_le_bytes());
    out
}

/// The script `source` (from the file `origin`) for the runtime `interp`,
/// through the code cache in `dir`: the cached compile when there is a usable
/// one, else a fresh compile, cached for the next run. A broken or stale
/// entry (another build, another table base, a corrupt file) is replaced. A
/// cache that cannot be opened or written only costs the caching.
pub(crate) fn cached_script(
    dir: &std::path::Path,
    source: &str,
    origin: &str,
    interp: &kataan::nbexec::Interp,
) -> Result<Prepared, ExitCode> {
    let base = interp.vm_table_len();
    let key = kataan::artifact::store::content_key(source.as_bytes()) ^ build_tag();
    let fp = fingerprint(source.as_bytes());
    let mut store = ArtifactStore::open_dir(dir, DiskTrust::Checksum).ok();
    if let Some(bytes) = store.as_mut().and_then(|s| s.get(key, host_tag()))
        && bytes.get(..16) == Some(&fp[..])
    {
        // The entry is `fingerprint ++ script artifact`; its bodies are
        // decoded (and verified) lazily from the shared buffer.
        if let Ok(s) = script::deserialize_at(&bytes, 16, Some(source))
            && s.base == base
        {
            trace("hit");
            return Ok(Prepared::Compiled(s));
        }
    }
    let program = match kataan::parser::Parser::parse_program(source) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("kataan: {origin}: {e}");
            return Err(ExitCode::FAILURE);
        }
    };
    match script::compile(&program, base) {
        Ok(s) => {
            if let Some(store) = store.as_mut() {
                let mut entry = fp.to_vec();
                entry.extend_from_slice(&script::serialize(&s, None));
                store.insert(key, host_tag(), &entry);
            }
            trace("miss");
            // Run what was cached, so a hit and a miss run the same code.
            Ok(Prepared::Compiled(s))
        }
        // Not cacheable (a module, a refused construct): the ordinary path
        // reports it as `kataan run` always has.
        Err(_) => Ok(Prepared::Program(Box::leak(Box::new(program)))),
    }
}

/// `KATAAN_CACHE_TRACE=1`: report each code-cache lookup on stderr.
fn trace(what: &str) {
    if std::env::var_os("KATAAN_CACHE_TRACE").is_some_and(|v| v == "1") {
        eprintln!("kataan: code cache {what}");
    }
}
