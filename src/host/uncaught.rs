//! An uncaught error, printed as Node prints it: the line it was thrown at
//! with a caret under the throw, a blank line, its stack (`Name: message`
//! and its frames), then the runtime's version line.

use crate::nanbox::NanBox;
use crate::nbexec::Interp;
use alloc::string::String;

/// `file:line`, that source line and a caret under `col` (then a blank
/// line), for the throw at `(file, line, col)`: empty when the file cannot
/// be read (a `file://` URL names its path, and is shown as is).
#[must_use]
pub fn source_context(file: &str, line: u32, col: u32) -> String {
    let path = crate::nbvm::source_map::file_path(file);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return String::new();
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

/// What [`report`] prints of an uncaught value: its stack and where it was
/// thrown ([`Interp::uncaught_parts`]).
pub type Parts = (Option<String>, Option<(String, u32, u32)>, bool);

/// The parts of the report of the uncaught `thrown`, read before anything
/// else runs (which could catch a throw and forget where this one was).
#[must_use]
pub fn parts(interp: &mut Interp, thrown: NanBox) -> Parts {
    interp.uncaught_parts(thrown)
}

/// The whole report of an uncaught value from its [`parts`] (`fallback`:
/// its text when it is no error with a stack, `Name: message`), version
/// line included.
#[must_use]
pub fn report((stack, at, mapped): Parts, fallback: &str) -> String {
    let mut text = at.map_or_else(String::new, |(f, l, c)| source_context(&f, l, c));
    // (Node's source-mapped context ends with one more blank line.)
    if mapped && !text.is_empty() {
        text.push('\n');
    }
    text.push_str(stack.as_deref().unwrap_or(fallback));
    text.push('\n');
    text.push_str(&alloc::format!("\nKataan v{}\n", crate::VERSION));
    text
}
