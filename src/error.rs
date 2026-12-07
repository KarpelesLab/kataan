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

/// The parser's reason for `await` where a binding name is expected in an
/// async context (`async function f(await) {}`).
pub(crate) const AWAIT_BINDING: &str = "expected a binding name, found Keyword(Await)";

/// The parser's reason for `await` naming a parameter of an async arrow
/// function written outside any async function (`async (await) => 1`).
pub(crate) const ASYNC_ARROW_AWAIT_PARAM: &str =
    "`await` may not name a parameter of an async arrow function";

/// The parser's reason for a rest element followed by a comma in a pattern
/// (`[...a,] = 1`, `let {...a, b} = 1`).
pub(crate) const REST_NOT_LAST: &str = "a rest element must be the last element of a pattern";

/// The parser's reason for a rest element with an initializer in an
/// assignment pattern (`[...a = 1] = 1`).
pub(crate) const REST_INITIALIZER: &str = "a rest element may not have an initializer";

/// The parser's reason for an element of an assignment pattern that is
/// neither a reference nor a pattern (`[1] = 1`, `({a: b()} = 1)`).
pub(crate) const BAD_DESTRUCTURING_TARGET: &str =
    "a destructuring assignment target must be a reference or a pattern";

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
        if let Some((m, ..)) = v8_reframed(message, source, span.start as usize, span.end as usize)
        {
            return m;
        }
        let slice = at(span.start, span.end);
        let before = at(span.start.saturating_sub(2), span.start);
        v8_syntax_message(message, &slice, &before)
    }

    /// Where V8 points at this syntax error in `source`: the parser's span,
    /// or another one where V8 reports the error elsewhere (an `await`
    /// outside an async function at the `await`, a rest parameter's error at
    /// the parameter).
    /// (Also whether the span is V8's own — see [`node_context`].)
    fn v8_span(&self, source: &[u8]) -> Option<(usize, usize, bool)> {
        let Error::Syntax { message, span } = self else {
            return None;
        };
        Some(
            v8_reframed(message, source, span.start as usize, span.end as usize).map_or(
                (span.start as usize, span.end as usize, false),
                |(_, a, b)| (a, b, true),
            ),
        )
    }

    /// The head of Node's report of this syntax error in `source`, shifted
    /// back by `skip` bytes (a wrapper's head before the file's own text),
    /// for the file shown as `file` — see [`syntax_context`]; empty for
    /// another error.
    #[must_use]
    pub fn source_context(&self, file: &str, source: &[u8], skip: usize) -> String {
        // (The span in the text with the head, `source` without it.)
        let Some((start, end, exact)) = self.v8_span_skipped(source, skip) else {
            return String::new();
        };
        node_context(file, source, start, end, exact)
    }
}

impl Error {
    /// [`Self::v8_span`] for `source` read with a `skip`-byte head before
    /// it that the span counts (a wrapper's): rebuilt only when needed.
    fn v8_span_skipped(&self, source: &[u8], skip: usize) -> Option<(usize, usize, bool)> {
        let Error::Syntax { span, .. } = self else {
            return None;
        };
        let (a, b, exact) = if skip == 0 {
            self.v8_span(source)?
        } else {
            let mut text = alloc::vec![b' '; skip];
            text.extend_from_slice(source);
            self.v8_span(&text)
                .unwrap_or((span.start as usize, span.end as usize, false))
        };
        Some((a.saturating_sub(skip), b.saturating_sub(skip), exact))
    }
}

/// The identifier ending right before byte `at` of `src` (whitespace
/// between), as its span.
fn word_before(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let end = at.min(src.len())
        - src[..at.min(src.len())]
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_whitespace())
            .count();
    let ident = |c: &u8| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$';
    let start = end - src[..end].iter().rev().take_while(|c| ident(c)).count();
    (start < end).then_some((start, end))
}

/// Whether byte `at` of `src` sits inside the parentheses of an arrow
/// function's parameters: the innermost `(` open before it closes before an
/// `=>` (strings and comments not told apart: this only words a message).
fn in_arrow_params(src: &[u8], at: usize) -> bool {
    let at = at.min(src.len());
    let mut depth = 0usize;
    let mut open = None;
    for i in (0..at).rev() {
        match src[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' if depth == 0 => {
                open = Some(i);
                break;
            }
            b'(' | b'[' | b'{' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let Some(open) = open else {
        return false;
    };
    let mut depth = 0usize;
    for i in open..src.len() {
        match src[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    let rest = &src[i + 1..];
                    let skip = rest
                        .iter()
                        .take_while(|c| *c == &b' ' || *c == &b'\t')
                        .count();
                    return rest[skip..].starts_with(b"=>");
                }
            }
            _ => {}
        }
    }
    false
}

/// The parameter of an arrow's list holding byte `at` when it is a rest
/// one (`...x`): the span of its target's last character.
fn rest_param_before(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut i = at.min(src.len());
    while i > 0 {
        i -= 1;
        match src[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth == 0 => return None,
            b'(' | b'[' | b'{' => depth -= 1,
            b',' if depth == 0 => return None,
            b'.' if depth == 0 && i >= 2 && &src[i - 2..=i] == b"..." => {
                let end = at
                    - src[..at]
                        .iter()
                        .rev()
                        .take_while(|c| c.is_ascii_whitespace())
                        .count();
                return (end > i + 1).then(|| (end - 1, end));
            }
            _ => {}
        }
    }
    None
}

/// The rest element of a pattern ending right before byte `at` of `src`
/// (`...x`), as its span.
fn rest_element_before(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let (_, end) = rest_param_before(src, at)?;
    let dots = src[..end].windows(3).rposition(|w| w == b"...")?;
    Some((dots, end))
}

/// V8's message and span for a syntax error the parser reports elsewhere
/// or otherwise (at bytes `start..end` of `src`, worded `message`): `await`
/// used outside an async function or as a parameter, a misplaced or
/// initialized rest parameter, an arrow parameter that is no binding, `for
/// await` outside an async function, a duplicate parameter, a call's
/// arguments left open, and the reasons V8 points at part of the parser's
/// span for ([`v8_respanned`]).
fn v8_reframed(
    message: &str,
    src: &[u8],
    start: usize,
    end: usize,
) -> Option<(String, usize, usize)> {
    let start = start.min(src.len());
    let end = end.clamp(start, src.len());
    let own = |m: &str, a: usize, b: usize| Some((String::from(m), a, b));
    if let Some(r) = v8_respanned(message, src, start, end) {
        return Some(r);
    }
    if message.starts_with("expected a semicolon or newline, found ")
        && let Some((a, b)) = word_before(src, start)
    {
        match &src[a..b] {
            b"await" => {
                return own(
                    "await is only valid in async functions and the top level bodies of modules",
                    a,
                    b,
                );
            }
            // (`if (1) let x = 1;`: `let` read as an identifier there.)
            b"let" if after_statement_head(src, a) => {
                return own(
                    "Lexical declaration cannot appear in a single-statement context",
                    a,
                    b,
                );
            }
            _ => {}
        }
    }
    if let Some(r) = escape_fault(message, src, start, end) {
        return Some(r);
    }
    if message == "unterminated template literal" {
        return own("Unexpected end of input", src.len(), src.len());
    }
    if message == "`for await (… of …)` is only valid in async functions and modules" {
        let at = src[..start].windows(5).rposition(|w| w == b"await")?;
        return own("Unexpected reserved word", at, at + 5);
    }
    if message == "duplicate parameter name not allowed here" {
        let end = start + ident_len(&src[start..]);
        return own(
            "Duplicate parameter name not allowed in this context",
            start,
            end.max(start + 1),
        );
    }
    if message == crate::error::ASYNC_ARROW_AWAIT_PARAM
        || (message == "expected Arrow, found Keyword(Await)"
            && word_before(src, start).is_some_and(|(a, b)| &src[a..b] == b"async"))
    {
        return own(
            "'await' is not a valid identifier name in an async function",
            start,
            end,
        );
    }
    if message == AWAIT_BINDING {
        if !in_arrow_params(src, start) {
            return own("Unexpected reserved word", start, end);
        }
        // (Inside an async function `(await) => 1` reads as an `await`
        // expression: V8 stops at the token after it.)
        let at = next_non_ws(src, end)?;
        return match src[at] {
            c @ (b')' | b',' | b'=' | b']' | b'}') => Some((
                alloc::format!("Unexpected token '{}'", char::from(c)),
                at,
                at + 1,
            )),
            _ => None,
        };
    }
    if message == "expected a binding name, found Keyword(Yield)" && in_arrow_params(src, start) {
        return own("Invalid destructuring assignment target", start, end);
    }
    // (A function's, a method's or an arrow's parameters: V8 points at an
    // arrow's rest target, at the token after a function's.)
    if let Some((a, b)) = rest_param_before(src, start) {
        let (a, b) = if in_arrow_params(src, start) {
            (a, b)
        } else {
            (start, end)
        };
        match message {
            "expected RParen, found Comma" => {
                return own("Rest parameter must be last formal parameter", a, b);
            }
            "expected RParen, found Eq" => {
                return own("Rest parameter may not have a default initializer", a, b);
            }
            _ => {}
        }
    }
    if message == "expected RBracket, found Comma"
        && let Some((a, b)) = rest_element_before(src, start)
    {
        return own("Rest element must be last element", a, b);
    }
    if message.starts_with("expected RParen, found ") && in_call_args(src, start) {
        // (V8 points at the token before the one it did not expect.)
        let (a, b) = prev_token(src, start)?;
        return own("missing ) after argument list", a, b);
    }
    if !in_arrow_params(src, start) {
        return None;
    }
    match message {
        "expected a binding name, found Number" => {
            own("Invalid destructuring assignment target", start, start + 1)
        }
        "expected RParen, found Dot" => {
            // (The member expression: `a.b`.)
            let (a, _) = word_before(src, start)?;
            let end = start + 1 + ident_len(&src[start + 1..]);
            own("Invalid destructuring assignment target", a, end)
        }
        _ => None,
    }
}

/// V8's message and span for an escape the parser rejected (worded
/// `message`) in the string or template literal — or identifier — at bytes
/// `start..end` of `src`: the first faulty escape there. A bad `\x` from
/// its `\` through four characters, a bad `\uXXXX` through six, a bad
/// `\u{…}` at its first wrong character, or from its `\` through the digit
/// past U+10FFFF; a legacy octal escape from its second character to its
/// last (an empty span for one digit); `\8` / `\9` at the `\`. (The span may
/// end past the line: Node then draws no carets.)
fn escape_fault(
    message: &str,
    src: &[u8],
    start: usize,
    end: usize,
) -> Option<(String, usize, usize)> {
    let template = message.contains("template");
    let octal = match message {
        "legacy octal / non-octal escape sequences are not allowed in strict mode"
        | "octal escape sequences are not allowed in template literals" => true,
        "invalid hexadecimal escape sequence"
        | "invalid Unicode code-point escape"
        | "invalid Unicode escape sequence"
        | "invalid escape sequence"
        | "invalid Unicode escape sequence in template literal"
        | "invalid hexadecimal escape sequence in template literal"
        | "invalid Unicode code-point escape in identifier"
        | "invalid Unicode escape sequence in identifier"
        | "invalid code point in identifier escape" => false,
        _ => return None,
    };
    let own = |m: &str, a: usize, b: usize| Some((String::from(m), a, b));
    let hex = |i: usize| src.get(i).is_some_and(u8::is_ascii_hexdigit);
    let mut i = start;
    while i < end.min(src.len()) {
        if src[i] != b'\\' {
            i += 1;
            continue;
        }
        let b = i;
        let c = *src.get(b + 1)?;
        i = b + 2;
        match c {
            b'x' if !octal => {
                if !(hex(b + 2) && hex(b + 3)) {
                    return own("Invalid hexadecimal escape sequence", b, b + 4);
                }
            }
            b'u' if !octal && src.get(b + 2) == Some(&b'{') => {
                let mut p = b + 3;
                let mut value = 0u32;
                while hex(p) {
                    let digit = char::from(src[p]).to_digit(16).unwrap_or(0);
                    value = value.saturating_mul(16).saturating_add(digit);
                    if value > 0x10_FFFF {
                        return own("Undefined Unicode code-point", b, p + 1);
                    }
                    p += 1;
                }
                if p == b + 3 || src.get(p) != Some(&b'}') {
                    return own("Invalid Unicode escape sequence", p, p + 1);
                }
                i = p + 1;
            }
            b'u' if !octal => {
                if !(2..6).all(|k| hex(b + k)) {
                    return own("Invalid Unicode escape sequence", b, b + 6);
                }
            }
            b'0'..=b'7' if octal => {
                // (`\0` alone is no octal escape.)
                if c == b'0' && !src.get(b + 2).is_some_and(u8::is_ascii_digit) {
                    continue;
                }
                let max = if c <= b'3' { 3 } else { 2 };
                let n = 1 + src[b + 2..]
                    .iter()
                    .take(max - 1)
                    .take_while(|d| (b'0'..=b'7').contains(*d))
                    .count();
                let m = if template {
                    "Octal escape sequences are not allowed in template strings."
                } else {
                    "Octal escape sequences are not allowed in strict mode."
                };
                return own(m, b + 1, b + n);
            }
            b'8' | b'9' if octal => {
                let m = if template {
                    "\\8 and \\9 are not allowed in template strings."
                } else {
                    "\\8 and \\9 are not allowed in strict mode."
                };
                return own(m, b, b + 1);
            }
            _ => {}
        }
    }
    None
}

/// V8's message for a parser reason whose span V8 draws narrower or wider
/// than the parser's (`start..end` of `src`): the keyword of a misplaced
/// statement, the name of a misdeclared member, the parameter list of an
/// accessor, the identifier of a strict `delete`.
fn v8_respanned(
    message: &str,
    src: &[u8],
    start: usize,
    end: usize,
) -> Option<(String, usize, usize)> {
    let own = |m: &str, a: usize, b: usize| Some((String::from(m), a, b));
    let slice = &src[start..end];
    // (The first occurrence of `word` in the span, as its span.)
    let find = |word: &[u8]| {
        slice
            .windows(word.len())
            .position(|w| w == word)
            .map(|i| (start + i, start + i + word.len()))
    };
    // (The span's last identifier — or private name.)
    let last_word = || {
        let e = start
            + slice
                .iter()
                .rposition(|c| is_ident_byte(*c) || *c == b'#')?
            + 1;
        let a = e - src[start..e]
            .iter()
            .rev()
            .take_while(|c| is_ident_byte(**c) || **c == b'#')
            .count();
        Some((a, e))
    };
    match message {
        // (V8 points at a regular expression literal's opening `/`.)
        m if m.starts_with("unterminated regular expression literal")
            || (m.starts_with("invalid regular expression: ")
                && (m.contains(" flag ") || m.contains("`u` and `v`"))) =>
        {
            let text = String::from_utf8_lossy(slice);
            Some((v8_syntax_message(m, &text, ""), start, (start + 1).min(end)))
        }
        "a class declaration requires a name" | "a function declaration requires a name"
            if next_non_ws(src, start).is_none() =>
        {
            own("Unexpected end of input", src.len(), src.len())
        }
        "`return` is only valid inside a function" => own(
            "Illegal return statement",
            start,
            start + 6.min(slice.len()),
        ),
        "`new.target` is only valid inside a function" => {
            let (a, b) = find(b"target")?;
            own("new.target expression is not allowed here", a, b)
        }
        "`super` must be followed by `.`, `[`, or `(`" => {
            let (a, b) = word_before(src, start)?;
            own("'super' keyword unexpected here", a, b)
        }
        "a class may have only one constructor" => {
            let (a, b) = find(b"constructor")?;
            own("A class may only have one constructor", a, b)
        }
        "`#constructor` is not a valid private name" => {
            let (a, b) = find(b"#constructor")?;
            own("Class constructor may not be a private method", a, b)
        }
        "class `constructor` may not be an accessor, generator, or async method" => {
            let (a, b) = find(b"constructor")?;
            let head = &src[start..a];
            let m = if head.starts_with(b"get") || head.starts_with(b"set") {
                "Class constructor may not be an accessor"
            } else if head.starts_with(b"async") {
                "Class constructor may not be an async method"
            } else {
                "Class constructor may not be a generator"
            };
            own(m, a, b)
        }
        "a static class member may not be named `prototype`" => {
            let (a, b) = find(b"prototype")?;
            own(
                "Classes may not have a static property named 'prototype'",
                a,
                b,
            )
        }
        "a getter may not declare any parameters"
        | "a setter must declare exactly one (non-rest) parameter" => {
            // (The parameter list.)
            let open = start + slice.iter().position(|c| *c == b'(')?;
            let close = matching_close(src, open)?;
            let m = if message.starts_with("a getter") {
                "Getter must not have any formal parameters."
            } else {
                "Setter must have exactly one formal parameter."
            };
            own(m, open, close + 1)
        }
        "`delete` of an unqualified identifier is not allowed in strict mode" => {
            let (a, b) = last_word()?;
            own("Delete of an unqualified identifier in strict mode.", a, b)
        }
        "`delete` of a private member is not allowed" => {
            let (a, b) = last_word()?;
            own("Private fields can not be deleted", a, b)
        }
        "`with` is not allowed in strict mode" => own(
            "Strict mode code may not include a with statement",
            start,
            start + 4.min(slice.len()),
        ),
        "`import.meta` is only allowed in a module" => {
            let (a, b) = find(b"meta")?;
            own("Cannot use 'import.meta' outside a module", a, b)
        }
        "an object literal may not have more than one `__proto__` property" => {
            let (a, b) = find(b"__proto__")?;
            own(
                "Duplicate __proto__ fields are not allowed in object literals",
                a,
                b,
            )
        }
        "`const` declaration must be initialized" if slice.starts_with(b"const") => {
            // (A `for` head's declaration: its binding.)
            let a = start
                + 5
                + slice[5..]
                    .iter()
                    .take_while(|c| c.is_ascii_whitespace())
                    .count();
            own("Missing initializer in const declaration", a, end)
        }
        "a parenthesized object or array literal is not a valid assignment target" => {
            let a = start.saturating_sub(usize::from(start > 0 && src[start - 1] == b'('));
            let b = end + usize::from(src.get(end) == Some(&b')'));
            own("Invalid left-hand side in assignment", a, b)
        }
        "expected Semicolon, found Keyword(Of)" => {
            // (`for (let x = 1 of …)`: the declaration with its initializer.)
            let open = src[..start].iter().rposition(|c| *c == b'(')?;
            let decl = open
                + 1
                + src[open + 1..start]
                    .iter()
                    .take_while(|c| c.is_ascii_whitespace())
                    .count();
            let kw = ident_len(&src[decl..start]);
            if !matches!(&src[decl..decl + kw], b"let" | b"var" | b"const") {
                return None;
            }
            let a = decl
                + kw
                + src[decl + kw..start]
                    .iter()
                    .take_while(|c| c.is_ascii_whitespace())
                    .count();
            let b = start
                - src[a..start]
                    .iter()
                    .rev()
                    .take_while(|c| c.is_ascii_whitespace())
                    .count();
            own(
                "for-of loop variable declaration may not have an initializer.",
                a,
                b,
            )
        }
        "a function declaration may not appear in single-statement position" => {
            if slice.starts_with(b"async") {
                return own(
                    "Async functions can only be declared at the top level or inside a block.",
                    start,
                    start + 5,
                );
            }
            let (a, b) = find(b"function")?;
            if src.get(b) == Some(&b'*') {
                return own(
                    "Generators can only be declared at the top level or inside a block.",
                    b,
                    b + 1,
                );
            }
            // (Sloppy code allows one as an `if`'s body or a label's: there,
            // the error is strict mode's.)
            let strict =
                !in_loop_body(src, start) || src[..start].windows(10).any(|w| w == b"use strict");
            own(
                if strict {
                    "In strict mode code, functions can only be declared at top level or inside a block."
                } else {
                    "In non-strict mode code, functions can only be declared at top level, inside a block, or as the body of an if statement."
                },
                a,
                b,
            )
        }
        "a class declaration may not appear in single-statement position" => own(
            "Unexpected token 'class'",
            start,
            start + 5.min(slice.len()),
        ),
        "lexical declarations may not appear in single-statement position" => {
            let n = ident_len(slice);
            if &slice[..n] == b"let" {
                own(
                    "Lexical declaration cannot appear in a single-statement context",
                    start,
                    start + n,
                )
            } else {
                Some((
                    alloc::format!(
                        "Unexpected token '{}'",
                        String::from_utf8_lossy(&slice[..n])
                    ),
                    start,
                    start + n,
                ))
            }
        }
        "`let [` may not begin a statement in single-statement position" => own(
            "Lexical declaration cannot appear in a single-statement context",
            start,
            start + 3.min(slice.len()),
        ),
        "a BigInt literal may not have a leading zero" => {
            // (Without its `n`.)
            own(
                "Invalid or unexpected token",
                start,
                end.saturating_sub(1).max(start),
            )
        }
        m if m.starts_with("unexpected character ") => {
            // (A character past ASCII: V8's span is empty.)
            let b = if *src.get(start)? < 0x80 {
                start + 1
            } else {
                start
            };
            own("Invalid or unexpected token", start, b)
        }
        m if m.starts_with("expected a decorator, found ") => {
            let at = src[..start].iter().rposition(|c| *c == b'@')?;
            own("Invalid or unexpected token", at, at + 1)
        }
        "misplaced numeric separator `_`" => {
            let u = start + src[start..].iter().position(|c| *c == b'_')?;
            let prev = src[start..u].last().copied();
            let next = src.get(u + 1).copied();
            if next == Some(b'_') {
                own(
                    "Only one underscore is allowed as numeric separator",
                    u + 1,
                    u + 2,
                )
            } else if matches!(prev, Some(b'x' | b'X' | b'o' | b'O' | b'b' | b'B')) {
                own("Invalid or unexpected token", start, u)
            } else if &src[start..u] == b"0" {
                own(
                    "Numeric separator can not be used after leading 0.",
                    u,
                    u + 1,
                )
            } else if !next.is_some_and(|c| c.is_ascii_hexdigit()) || next == Some(b'e') {
                // (At what follows the separator; nothing at the end.)
                let a = (u + 1).min(src.len());
                own(
                    "Numeric separators are not allowed at the end of numeric literals",
                    a,
                    (a + 1).min(src.len()),
                )
            } else {
                own("Invalid or unexpected token", u, u + 1)
            }
        }
        "unary operator before `**` must be parenthesized" => {
            // (Through the `**`.)
            let op = end + src[end..].windows(2).position(|w| w == b"**")? + 2;
            own(
                "Unary operator used immediately before exponentiation expression. Parenthesis must be used to disambiguate operator precedence",
                start,
                op,
            )
        }
        "malformed arrow function parameter list" => {
            // (V8's span ends two characters before the `=>`; one ending
            // before it starts draws no carets.)
            own(
                "Malformed arrow function parameter list",
                start,
                end.saturating_sub(2),
            )
        }
        REST_INITIALIZER => {
            // (From the `...`.)
            let a = src[..start].windows(3).rposition(|w| w == b"...")?;
            own("Invalid destructuring assignment target", a, end)
        }
        BAD_DESTRUCTURING_TARGET
        | "a parenthesized destructuring target must be a simple assignment target" => {
            // (A parenthesized target: the parentheses too.)
            let (mut a, mut b) = (start, end);
            while a > 0 && src[a - 1] == b'(' && src.get(b) == Some(&b')') {
                a -= 1;
                b += 1;
            }
            own("Invalid destructuring assignment target", a, b)
        }
        "dynamic import requires a specifier argument" if start > 0 && src[start - 1] == b'(' => {
            own("import() requires a specifier", start - 1, start)
        }
        "invalid assignment target"
            if start > 0 && src[start - 1] == b'(' && src.get(end) == Some(&b')') =>
        {
            // (A parenthesized target: the parentheses too.)
            own("Invalid left-hand side in assignment", start - 1, end + 1)
        }
        "`await` is not allowed in an async function's parameter list" => {
            let (a, b) = find(b"await")?;
            own(
                "Illegal await-expression in formal parameters of async function",
                a,
                b,
            )
        }
        "missing digits in numeric literal" | "missing exponent in numeric literal" => {
            // (The whole literal so far.)
            let a = start
                - src[..start]
                    .iter()
                    .rev()
                    .take_while(|c| c.is_ascii_alphanumeric() || **c == b'.')
                    .count();
            own("Invalid or unexpected token", a, end)
        }
        _ => None,
    }
}

/// The length of the identifier (ASCII) `s` begins with.
fn ident_len(s: &[u8]) -> usize {
    s.iter().take_while(|c| is_ident_byte(**c)).count()
}

/// Whether `c` may be part of an (ASCII) identifier.
fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// The first byte at or after `at` of `src` that is no whitespace.
fn next_non_ws(src: &[u8], at: usize) -> Option<usize> {
    let at = at.min(src.len());
    src[at..]
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .map(|i| at + i)
}

/// The byte of `src` closing the bracket opened at byte `open`.
fn matching_close(src: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in src.iter().enumerate().skip(open) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The token ending right before byte `at` of `src` (whitespace between):
/// a string literal, an identifier or number, else one punctuator.
fn prev_token(src: &[u8], at: usize) -> Option<(usize, usize)> {
    let at = at.min(src.len());
    let end = at
        - src[..at]
            .iter()
            .rev()
            .take_while(|c| c.is_ascii_whitespace())
            .count();
    let last = *src[..end].last()?;
    if matches!(last, b'"' | b'\'' | b'`') {
        let open = src[..end - 1].iter().rposition(|c| *c == last)?;
        return Some((open, end));
    }
    if let Some(w) = word_before(src, end) {
        return Some(w);
    }
    Some((end - 1, end))
}

/// The innermost `(` of `src` open before byte `at`.
fn open_paren_before(src: &[u8], at: usize) -> Option<usize> {
    let mut depth = 0usize;
    for i in (0..at.min(src.len())).rev() {
        match src[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' if depth == 0 => return Some(i),
            b'[' | b'{' if depth == 0 => return None,
            b'(' | b'[' | b'{' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Whether byte `at` of `src` sits in the arguments of a call (`f(1 2)`):
/// the innermost open `(` follows a callee — an identifier other than a
/// keyword heading a statement, a `)` or a `]` — and is no function's
/// parameter list.
fn in_call_args(src: &[u8], at: usize) -> bool {
    let Some(open) = open_paren_before(src, at) else {
        return false;
    };
    if in_arrow_params(src, at) {
        return false;
    }
    let Some(&before) = src[..open].iter().rev().find(|c| !c.is_ascii_whitespace()) else {
        return false;
    };
    if matches!(before, b')' | b']') {
        return true;
    }
    let Some((a, b)) = word_before(src, open) else {
        return false;
    };
    if matches!(
        &src[a..b],
        b"if"
            | b"while"
            | b"for"
            | b"switch"
            | b"catch"
            | b"with"
            | b"function"
            | b"return"
            | b"typeof"
            | b"void"
            | b"delete"
            | b"await"
            | b"yield"
            | b"in"
            | b"of"
            | b"case"
            | b"else"
            | b"do"
    ) {
        return false;
    }
    // (`function f(`, `get x(`, `*m(`: parameters.)
    let prior = word_before(src, a).map(|(x, y)| &src[x..y]);
    let prior_c = src[..a].iter().rev().find(|c| !c.is_ascii_whitespace());
    !matches!(
        prior,
        Some(b"function" | b"get" | b"set" | b"async" | b"static")
    ) && prior_c != Some(&b'*')
}

/// Whether byte `at` of `src` (a statement's start) sits right after the
/// head of a statement whose body is one statement: an `if (…)`, a loop's
/// `(…)`, `else`, `do`.
fn after_statement_head(src: &[u8], at: usize) -> bool {
    let Some(i) = src[..at.min(src.len())]
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
    else {
        return false;
    };
    if src[i] == b')' {
        return true;
    }
    matches!(
        word_before(src, i + 1).map(|(a, b)| &src[a..b]),
        Some(b"else" | b"do")
    )
}

/// Whether the statement at byte `at` of `src` is a loop's body (`while
/// (…)`, `for (…)`, `do`), not an `if`'s or a label's.
fn in_loop_body(src: &[u8], at: usize) -> bool {
    let Some(i) = src[..at.min(src.len())]
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
    else {
        return false;
    };
    match src[i] {
        b')' => {
            // (The `(` matching it, and the keyword before.)
            let mut depth = 0usize;
            for j in (0..=i).rev() {
                match src[j] {
                    b')' => depth += 1,
                    b'(' => {
                        depth -= 1;
                        if depth == 0 {
                            return matches!(
                                word_before(src, j).map(|(a, b)| &src[a..b]),
                                Some(b"while" | b"for")
                            );
                        }
                    }
                    _ => {}
                }
            }
            false
        }
        _ => matches!(
            word_before(src, i + 1).map(|(a, b)| &src[a..b]),
            Some(b"do")
        ),
    }
}

/// The head of Node's report of a syntax error at bytes `start..end` of
/// `source` (the file shown as `file`): `file:line`, that line, carets under
/// the offending text on it (one per UTF-16 unit; none at the end of the
/// input), then a blank line.
#[must_use]
pub fn syntax_context(file: &str, source: &[u8], start: usize, end: usize) -> String {
    node_context(file, source, start, end, false)
}

/// [`syntax_context`]; with `exact`, `start..end` is V8's own span, drawn
/// as Node draws it: none past the end of its line, an empty one as the
/// indent alone. (Else an empty span inside the line shows one caret, and
/// one running past the line is cut there.)
fn node_context(file: &str, source: &[u8], start: usize, end: usize, exact: bool) -> String {
    // (Node draws nothing for a span ending before it starts.)
    let backwards = exact && end < start;
    let start = start.min(source.len());
    let past = end;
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
    let carets = if carets == 0 && start < line_end && !exact {
        1
    } else {
        carets
    };
    let mut out = alloc::format!("{file}:{line_no}\n{text}\n");
    if !(exact && past > line_end) && !backwards && (carets > 0 || exact) {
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
        // (No token of the language: decorators are not V8's.)
        Some('@') => String::from("Invalid or unexpected token"),
        // (V8's `await` is always a token of its own.)
        Some(_) if tok == "await" => String::from("Unexpected reserved word"),
        Some(c) if (c.is_alphabetic() || c == '_' || c == '$') && !KEYWORDS.contains(&tok) => {
            alloc::format!("Unexpected identifier '{tok}'")
        }
        Some(_) => alloc::format!("Unexpected token '{tok}'"),
    }
}

/// V8's message for the regular expression literal `literal` the parser
/// rejected with `reason`: `Invalid regular expression flags`, or the
/// pattern and the reason as the `RegExp` constructor words them.
fn regexp_message(reason: &str, literal: &str) -> String {
    if reason.contains(" flag ") || reason.contains("`u` and `v`") {
        return String::from("Invalid regular expression flags");
    }
    let Some((pat, flags)) = literal.strip_prefix('/').and_then(|l| l.rsplit_once('/')) else {
        return String::from(reason);
    };
    #[cfg(feature = "regex")]
    {
        crate::nbexec::regexp_syntax_message(pat, flags)
    }
    #[cfg(not(feature = "regex"))]
    {
        alloc::format!("Invalid regular expression: /{pat}/{flags}")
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
        "a lexical declaration conflicts with a `var` of the same name"
        | "a `catch` body may not lexically redeclare the catch parameter"
        | "a `catch` binding list may not contain a duplicate name" => {
            let n = ident_len(slice.as_bytes());
            return alloc::format!("Identifier '{}' has already been declared", &slice[..n]);
        }
        "undefined continue label" | "undefined break label" => {
            return alloc::format!("Undefined label '{slice}'");
        }
        "`const` declaration must be initialized" if slice.starts_with(['{', '[']) => {
            "Missing initializer in destructuring declaration"
        }
        "legacy octal / non-octal-decimal literals are not allowed in strict mode"
            if slice.contains(['8', '9']) =>
        {
            "Decimals with leading zeros are not allowed in strict mode."
        }
        "legacy octal / non-octal escape sequences are not allowed in strict mode" => {
            if slice.contains("\\8") || slice.contains("\\9") {
                "\\8 and \\9 are not allowed in strict mode."
            } else {
                "Octal escape sequences are not allowed in strict mode."
            }
        }
        "octal escape sequences are not allowed in template literals" => {
            "Octal escape sequences are not allowed in template strings."
        }
        "a strict-mode reserved word may not be bound in strict mode"
        | "a strict-mode reserved word may not be used as an identifier" => {
            "Unexpected strict mode reserved word"
        }
        "`eval` and `arguments` may not be assigned in strict mode" => {
            "Unexpected eval or arguments in strict mode"
        }
        "`super` is only valid inside a method or a derived class constructor" => {
            "'super' keyword unexpected here"
        }
        "a `\"use strict\"` directive is not allowed in a function with a non-simple parameter list" => {
            "Illegal 'use strict' directive in function with non-simple parameter list"
        }
        "`await` is not allowed in an async function's parameter list" => {
            "Illegal await-expression in formal parameters of async function"
        }
        "`yield` is not allowed in a generator's parameter list" => {
            "Yield expression not allowed in formal parameter"
        }
        "`??` cannot be mixed with `||`/`&&` without parentheses"
        | "expected `target` after `new.`" => {
            return unexpected(slice);
        }
        "unary operator before `**` must be parenthesized" => {
            "Unary operator used immediately before exponentiation expression. Parenthesis must be used to disambiguate operator precedence"
        }
        "multiple `default` clauses in switch" => {
            "More than one default clause in switch statement"
        }
        "dynamic import requires a specifier argument" => "import() requires a specifier",
        "a dynamic import call is not a valid `new` callee" => "Cannot use new with import",
        "invalid left-hand side in for-in/of (not an assignment target)" => {
            "Invalid left-hand side in for-loop"
        }
        REST_NOT_LAST => "Rest element must be last element",
        "no line terminator is allowed before `=>`" => "Unexpected token '=>'",
        "`import`/`export` may only appear at the top level of a module" => {
            if slice.starts_with("import") {
                "Cannot use import statement outside a module"
            } else {
                "Unexpected token 'export'"
            }
        }
        "export of an undeclared identifier" => {
            let n = ident_len(slice.as_bytes());
            return alloc::format!("Export '{}' is not defined in module", &slice[..n]);
        }
        "invalid target for compound assignment" => "Invalid left-hand side in assignment",
        "a shorthand property with an initializer (`{ a = … }`) is only valid as a destructuring assignment target" => {
            "Invalid shorthand property initializer"
        }
        BAD_DESTRUCTURING_TARGET | REST_INITIALIZER => "Invalid destructuring assignment target",
        "invalid hexadecimal escape sequence" => "Invalid hexadecimal escape sequence",
        "invalid Unicode escape sequence"
        | "invalid Unicode code-point escape"
        | "invalid Unicode escape sequence in template literal" => {
            "Invalid Unicode escape sequence"
        }
        "invalid escape sequence" => {
            // (A code point escape past U+10FFFF, else a bad hex digit.)
            let digits = slice
                .split_once("\\u{")
                .and_then(|(_, r)| r.split_once('}'))
                .map(|(d, _)| d);
            if digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|c| c.is_ascii_hexdigit())) {
                "Undefined Unicode code-point"
            } else {
                "Invalid Unicode escape sequence"
            }
        }
        "unterminated block comment"
        | "expected a Unicode escape in identifier"
        | "expected an identifier after `#`"
        | "identifier directly after numeric literal"
        | "a BigInt literal may not have a leading zero"
        | "escape sequence is not a valid identifier start"
        | "escape sequence is not a valid identifier part" => "Invalid or unexpected token",
        m if m.starts_with("unexpected character ") => "Invalid or unexpected token",
        m if m.starts_with("invalid regular expression: ") => return regexp_message(m, slice),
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
                "export of an undeclared identifier",
                "b",
                "",
                "Export 'b' is not defined in module",
            ),
            (
                "`import`/`export` may only appear at the top level of a module",
                "import",
                "",
                "Cannot use import statement outside a module",
            ),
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
            ("undefined break label", "bar", "", "Undefined label 'bar'"),
            (
                "a lexical declaration conflicts with a `var` of the same name",
                "x",
                "",
                "Identifier 'x' has already been declared",
            ),
            (
                "invalid regular expression: duplicate flag `g`",
                "/a/gg",
                "",
                "Invalid regular expression flags",
            ),
            (
                "invalid escape sequence",
                "\"\\u{110000}\"",
                "",
                "Undefined Unicode code-point",
            ),
            ("something else", "", "", "something else"),
        ] {
            assert_eq!(v8_syntax_message(msg, slice, before), want, "{msg}");
        }
    }

    /// Reasons V8 gives at another place than the parser's.
    #[test]
    fn reframed_as_v8() {
        for (src, want, at) in [
            ("f(1 2)", "missing ) after argument list", (2, 3)),
            (
                "async function f() { (await) => 1 }",
                "Unexpected token ')'",
                (27, 28),
            ),
            (
                "async (await) => 1",
                "'await' is not a valid identifier name in an async function",
                (7, 12),
            ),
            (
                "function f(...a, b) {}",
                "Rest parameter must be last formal parameter",
                (15, 16),
            ),
            (
                "if (1) let x = 1;",
                "Lexical declaration cannot appear in a single-statement context",
                (7, 10),
            ),
            ("return 1;", "Illegal return statement", (0, 6)),
        ] {
            let e = crate::parser::Parser::parse_program(src).expect_err(src);
            assert_eq!(e.js_message(src.as_bytes()), want, "{src}");
            assert_eq!(
                e.v8_span(src.as_bytes()).map(|(a, b, _)| (a, b)),
                Some(at),
                "{src}"
            );
        }
    }
}
