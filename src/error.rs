//! The engine-level error type.
//!
//! This is the *host-facing* error returned by the public Rust API (parsing a
//! script, evaluating it, driving the runtime). It is distinct from a thrown
//! JavaScript value: a JS `throw` produces a runtime [`Value`](crate) handled
//! inside the VM, whereas [`Error`] represents an engine outcome surfaced to
//! the embedder — a syntax error with its source location, a resource limit,
//! or an internal invariant violation.

use crate::common::Span;
use alloc::boxed::Box;
use alloc::string::String;
use core::fmt;

/// A specialized [`Result`](core::result::Result) for engine operations.
pub type Result<T> = core::result::Result<T, Error>;

/// An error surfaced from the engine to the embedder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The source text was not valid ECMAScript. Carries a human-readable
    /// message and the source [`Span`] the error was detected at.
    Syntax {
        /// What was wrong (e.g. `"unterminated string literal"`).
        message: Box<str>,
        /// Where in the source the problem is.
        span: Span,
    },

    /// A configured resource limit (stack depth, heap size, instruction
    /// budget, …) was exceeded.
    ResourceLimit(&'static str),

    /// An engine invariant was violated — a bug in Kataan, not in the input.
    /// Reaching this is never the script's fault.
    Internal(&'static str),
}

impl Error {
    /// Builds a [`Error::Syntax`] from any displayable message and a span.
    pub fn syntax(message: impl Into<String>, span: Span) -> Self {
        Error::Syntax {
            message: message.into().into_boxed_str(),
            span,
        }
    }

    /// The source span this error refers to, if it is positional.
    #[must_use]
    pub fn span(&self) -> Option<Span> {
        match self {
            Error::Syntax { span, .. } => Some(*span),
            Error::ResourceLimit(_) | Error::Internal(_) => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Syntax { message, span } => {
                write!(f, "SyntaxError: {message} (at {span:?})")
            }
            Error::ResourceLimit(what) => write!(f, "resource limit exceeded: {what}"),
            Error::Internal(what) => write!(f, "internal error: {what}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

impl Error {
    /// The message of the JavaScript `SyntaxError` this error becomes for
    /// code parsed from `source` (`eval`, `Function(…)`, a module), worded
    /// as V8's where the parser's reason has a V8 counterpart (`Unexpected
    /// token '}'`, `Identifier 'a' has already been declared`, `Missing
    /// initializer in const declaration`); else the parser's own reason.
    #[must_use]
    pub fn js_message(&self, source: &[u8]) -> String {
        let Error::Syntax { message, span } = self else {
            return alloc::format!("{self}");
        };
        let at = |a: u32, b: u32| {
            source
                .get(a as usize..(b as usize).min(source.len()))
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .unwrap_or_default()
        };
        let slice = at(span.start, span.end);
        let before = at(span.start.saturating_sub(2), span.start);
        v8_syntax_message(message, &slice, &before)
    }

    /// The head of Node's report of this syntax error in `source`, shifted
    /// back by `skip` bytes (a wrapper's head before the file's own text),
    /// for the file shown as `file` — see [`syntax_context`]; empty for
    /// another error.
    #[must_use]
    pub fn source_context(&self, file: &str, source: &[u8], skip: usize) -> String {
        let Error::Syntax { span, .. } = self else {
            return String::new();
        };
        syntax_context(
            file,
            source,
            (span.start as usize).saturating_sub(skip),
            (span.end as usize).saturating_sub(skip),
        )
    }
}

/// The head of Node's report of a syntax error at bytes `start..end` of
/// `source` (the file shown as `file`): `file:line`, that line, carets under
/// the offending text on it (one per UTF-16 unit; none at the end of the
/// input), then a blank line.
#[must_use]
pub fn syntax_context(file: &str, source: &[u8], start: usize, end: usize) -> String {
    let start = start.min(source.len());
    let end = end.clamp(start, source.len());
    let line_start = source[..start]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line_no = source[..start].iter().filter(|&&b| b == b'\n').count() + 1;
    let line_end = source[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(source.len(), |i| start + i);
    let text = String::from_utf8_lossy(&source[line_start..line_end]);
    let text = text.strip_suffix('\r').unwrap_or(&text);
    // (Columns count UTF-16 units; a tab stays a tab.)
    let pad: String = String::from_utf8_lossy(&source[line_start..start])
        .encode_utf16()
        .map(|u| if u == u16::from(b'\t') { '\t' } else { ' ' })
        .collect();
    let carets = String::from_utf8_lossy(&source[start..end.min(line_end)])
        .trim_end_matches('\r')
        .encode_utf16()
        .count();
    // (An empty span inside the line still points at its character.)
    let carets = if carets == 0 && start < line_end {
        1
    } else {
        carets
    };
    let mut out = alloc::format!("{file}:{line_no}\n{text}\n");
    if carets > 0 {
        out.push_str(&pad);
        out.extend(core::iter::repeat_n('^', carets));
    }
    out.push_str("\n\n");
    out
}

/// What V8 says of an unexpected token whose source text is `tok`
/// (`Unexpected end of input`, `Unexpected number`, `Unexpected token '}'`).
fn unexpected(tok: &str) -> String {
    const KEYWORDS: &[&str] = &[
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "export",
        "extends",
        "finally",
        "for",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "new",
        "return",
        "super",
        "switch",
        "this",
        "throw",
        "try",
        "typeof",
        "var",
        "void",
        "while",
        "with",
        "null",
        "true",
        "false",
        "enum",
    ];
    let tok = tok.trim();
    match tok.chars().next() {
        None => String::from("Unexpected end of input"),
        Some('0'..='9') => String::from("Unexpected number"),
        Some('.') if tok.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => {
            String::from("Unexpected number")
        }
        Some('"' | '\'') => String::from("Unexpected string"),
        Some('`') => String::from("Unexpected template string"),
        Some(c) if (c.is_alphabetic() || c == '_' || c == '$') && !KEYWORDS.contains(&tok) => {
            alloc::format!("Unexpected identifier '{tok}'")
        }
        Some(_) => alloc::format!("Unexpected token '{tok}'"),
    }
}

/// V8's wording of the parser's syntax error `message`, reported at the
/// source text `slice` (preceded by `before`).
fn v8_syntax_message(message: &str, slice: &str, before: &str) -> String {
    let fixed = match message {
        "duplicate lexical declaration in this scope" | "duplicate private name in class body" => {
            let name: String = slice
                .chars()
                .take_while(|&c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#'))
                .collect();
            return alloc::format!("Identifier '{name}' has already been declared");
        }
        "label has already been declared" => {
            let name = slice.trim_end_matches(':');
            return alloc::format!("Label '{name}' has already been declared");
        }
        "reference to undeclared private name"
        | "a private name is only allowed as the left operand of `in`" => {
            let name = slice.rsplit('.').next().unwrap_or(slice);
            return alloc::format!("Private field '{name}' must be declared in an enclosing class");
        }
        "invalid operand for `++`/`--`" => {
            return String::from(if before.ends_with("++") || before.ends_with("--") {
                "Invalid left-hand side expression in prefix operation"
            } else {
                "Invalid left-hand side expression in postfix operation"
            });
        }
        "identifier directly after numeric literal"
        | "a BigInt literal may not have a leading zero" => "Invalid or unexpected token",
        "`with` is not allowed in strict mode" => {
            "Strict mode code may not include a with statement"
        }
        "`const` declaration must be initialized" => "Missing initializer in const declaration",
        "a destructuring declaration must be initialized" => {
            "Missing initializer in destructuring declaration"
        }
        "`break` must be inside a loop or `switch`" => "Illegal break statement",
        "`continue` must be inside a loop" => {
            "Illegal continue statement: no surrounding iteration statement"
        }
        "unterminated template literal" => "Unexpected end of input",
        "a class declaration requires a name" => "Unexpected token '{'",
        "a function declaration requires a name" => "Function statements require a function name",
        "`super()` is only valid in a derived class constructor" => {
            "'super' keyword unexpected here"
        }
        "`let` is not a valid lexical binding name" => {
            "let is disallowed as a lexically bound name"
        }
        "`eval` and `arguments` may not be bound in strict mode" => {
            "Unexpected eval or arguments in strict mode"
        }
        "invalid assignment target" => "Invalid left-hand side in assignment",
        "`import` is only allowed at the top level of a module" => {
            "Cannot use import statement outside a module"
        }
        "`export` is only allowed at the top level of a module" => "Unexpected token 'export'",
        "`delete` of an unqualified identifier is not allowed in strict mode" => {
            "Delete of an unqualified identifier in strict mode."
        }
        "legacy octal / non-octal-decimal literals are not allowed in strict mode" => {
            "Octal literals are not allowed in strict mode."
        }
        "invalid Unicode escape sequence in identifier" => "Invalid Unicode escape sequence",
        "tagged template is not allowed in an optional chain" => {
            "Invalid tagged template on optional chain"
        }
        "`try` must be followed by `catch` and/or `finally`" => {
            "Missing catch or finally after try"
        }
        m if m.starts_with("unterminated string literal") => "Invalid or unexpected token",
        m if m.starts_with("unterminated regular expression literal") => {
            "Invalid regular expression: missing /"
        }
        m if m.starts_with("unexpected token ")
            || (m.starts_with("expected ") && m.contains(", found ")) =>
        {
            return unexpected(slice);
        }
        m => m,
    };
    String::from(fixed)
}

#[cfg(test)]
mod tests {
    use super::v8_syntax_message;

    #[test]
    fn worded_as_v8() {
        for (msg, slice, before, want) in [
            ("unexpected token RBrace", "}", "", "Unexpected token '}'"),
            (
                "expected RBrace, found Eof",
                "",
                "",
                "Unexpected end of input",
            ),
            (
                "expected a semicolon or newline, found Number",
                "1",
                "",
                "Unexpected number",
            ),
            (
                "expected a semicolon or newline, found Ident",
                "x",
                "",
                "Unexpected identifier 'x'",
            ),
            (
                "duplicate lexical declaration in this scope",
                "a",
                "",
                "Identifier 'a' has already been declared",
            ),
            (
                "invalid operand for `++`/`--`",
                "1",
                "++",
                "Invalid left-hand side expression in prefix operation",
            ),
            (
                "invalid operand for `++`/`--`",
                "1",
                "",
                "Invalid left-hand side expression in postfix operation",
            ),
            ("something else", "", "", "something else"),
        ] {
            assert_eq!(v8_syntax_message(msg, slice, before), want, "{msg}");
        }
    }
}
