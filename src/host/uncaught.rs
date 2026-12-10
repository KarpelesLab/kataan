//! An uncaught error, printed as Node prints it: the line it was thrown at
//! with a caret under the throw, a blank line, its stack (`Name: message`
//! and its frames), then the runtime's version line.

use crate::nanbox::NanBox;
use crate::nbexec::Interp;
use alloc::string::String;

/// The text of the script `[eval]` (the CLI's `-e` / `-p` source), which no
/// file holds.
static EVAL_SOURCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Records the text of `[eval]` for [`source_context`] (once per process).
pub fn set_eval_source(text: &str) {
    let _ = EVAL_SOURCE.set(String::from(text));
}

/// `file:line`, that source line and a caret under `col` (then a blank
/// line), for the throw at `(file, line, col)`: empty when the file cannot
/// be read (a `file://` URL names its path, and is shown as is). `text`:
/// the file's text when a source map carries it (`sourcesContent`), read
/// instead of the file.
#[must_use]
pub fn source_context(file: &str, line: u32, col: u32, text: Option<&str>) -> String {
    let read;
    let text = match text {
        Some(t) => t,
        None if file == "[eval]" && EVAL_SOURCE.get().is_some() => {
            EVAL_SOURCE.get().map_or("", String::as_str)
        }
        None => {
            let path = crate::nbvm::source_map::file_path(file);
            let Ok(t) = std::fs::read_to_string(&path) else {
                return String::new();
            };
            read = t;
            read.as_str()
        }
    };
    let Some(src) = text
        .split('\n')
        .nth(line.saturating_sub(1) as usize)
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
    else {
        return String::new();
    };
    // (The caret counts UTF-16 units, as the column does; a tab stays one.)
    let pad: String = src
        .encode_utf16()
        .take(col.saturating_sub(1) as usize)
        .map(|u| if u == u16::from(b'\t') { '\t' } else { ' ' })
        .collect();
    alloc::format!("{file}:{line}\n{src}\n{pad}^\n\n")
}

/// What [`report`] prints of an uncaught value: its stack, where it was
/// thrown and whether that went through a source map
/// ([`Interp::uncaught_parts`]), and the text of that source when its map
/// carries it.
pub type Parts = (
    Option<String>,
    Option<(String, u32, u32)>,
    bool,
    Option<String>,
);

/// The parts of the report of the uncaught `thrown`, read before anything
/// else runs (which could catch a throw and forget where this one was).
#[must_use]
pub fn parts(interp: &mut Interp, thrown: NanBox) -> Parts {
    let (stack, at, mapped) = interp.uncaught_parts(thrown);
    let text = at
        .as_ref()
        .filter(|_| mapped)
        .and_then(|(f, ..)| interp.source_map_content(f));
    (stack, at, mapped, text)
}

/// The `file:line`, line and caret part of the report of [`Parts`] (with
/// one more blank line after a source-mapped one, as Node's).
#[must_use]
pub fn context((_, at, mapped, text): &Parts) -> String {
    let mut out = at.as_ref().map_or_else(String::new, |(f, l, c)| {
        source_context(f, *l, *c, text.as_deref())
    });
    if *mapped && !out.is_empty() {
        out.push('\n');
    }
    out
}

/// The whole report of an uncaught value from its [`parts`] (`fallback`:
/// its text when it is no error with a stack, `Name: message`), version
/// line included.
#[must_use]
pub fn report(parts: Parts, fallback: &str) -> String {
    let mut text = context(&parts);
    text.push_str(parts.0.as_deref().unwrap_or(fallback));
    text.push('\n');
    text.push_str(&alloc::format!("\nKataan v{}\n", crate::VERSION));
    text
}
