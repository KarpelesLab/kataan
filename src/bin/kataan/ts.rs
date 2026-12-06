//! TypeScript entry points of the CLI (ROADMAP §4.6): `kataan run x.ts` runs
//! the file with its type syntax erased, and `kataan strip x.ts` prints the
//! erased text (what the engine actually runs).

use std::process::ExitCode;

/// Whether `path` is a TypeScript file the CLI handles itself.
pub(crate) fn is_ts(path: &str) -> bool {
    kataan::ts_strip::is_ts_path(path) || path.ends_with(".tsx")
}

/// The JavaScript text to run for the file at `path` whose bytes are
/// `bytes`: the text itself, or — for a TypeScript file — its stripped form.
/// On failure the error has been reported and the exit code is returned.
pub(crate) fn source_for(path: &str, bytes: &[u8]) -> Result<String, ExitCode> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    if !is_ts(path) {
        return Ok(text);
    }
    if path.ends_with(".tsx") {
        eprintln!("kataan: {path}: .tsx files (TypeScript with JSX) are not supported");
        return Err(ExitCode::FAILURE);
    }
    kataan::ts_strip::strip_types(&text).map_err(|e| {
        eprintln!("kataan: {path}:{e} (TypeScript)");
        ExitCode::FAILURE
    })
}

/// `kataan strip FILE`: prints the file's type-stripped JavaScript.
pub(crate) fn run_strip(path: &str) -> ExitCode {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("kataan: cannot read {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    match kataan::ts_strip::strip_types(&text) {
        Ok(js) => {
            print!("{js}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("kataan: {path}:{e} (TypeScript)");
            ExitCode::FAILURE
        }
    }
}
