//! TypeScript **type stripping** (ROADMAP §4.6): TypeScript source in,
//! runnable JavaScript out, by *erasing* the type syntax — no type checking.
//!
//! The approach follows Node's "erasable syntax" model: every piece of type
//! syntax (annotations, interfaces, type aliases, `declare`d items, generics,
//! `as` / `satisfies` / non-null `!`, type-only imports and exports, access
//! modifiers, overload signatures, …) is replaced by **whitespace**, so every
//! remaining token keeps its line and column and no source map is needed. A
//! whole erased statement starts with a `;` (an empty statement) so the code
//! around it cannot fuse with what follows (`a\ninterface I {}\n(b)` must not
//! become the call `a(b)`).
//!
//! Three constructs carry *runtime* meaning and cannot simply be erased. They
//! are supported the way `tsc` (and Node's `--experimental-transform-types`)
//! emit them, by a small in-place rewrite that adds no line breaks, so line
//! numbers stay exact (columns shift only on the rewritten lines):
//!
//! - **`enum`** / **`const enum`**: an IIFE filling the enum object, with the
//!   reverse mapping for numeric members; members may refer to earlier ones.
//! - **parameter properties** (`constructor(private x: number)`): the
//!   modifiers are erased and `this.x = x;` is inserted at the start of the
//!   constructor body (after the top-level `super(…)` call in a derived
//!   class).
//! - **`namespace`** / `module` with values: an IIFE over the namespace
//!   object; exported `function` / `class` / `const` / `enum` / nested
//!   namespaces become its properties. A namespace holding only types is
//!   erased. Exported `let` / `var` (whose later writes `tsc` rewrites to
//!   property writes) are rejected.
//!
//! Also rejected with a clear error: `import x = N.y` aliases and
//! `export import`. `import x = require("m")` becomes `const x = require("m")`
//! and `export = v` becomes `module.exports = v` (CommonJS files). Angle-
//! bracket assertions (`<T>expr`) are erased (`.ts` has no JSX, so they are
//! unambiguous). Decorators are left in place for the JavaScript parser.
//!
//! The front end is a self-contained, permissive recursive-descent walker over
//! JavaScript + TypeScript syntax with its own on-demand scanner: the walker
//! knows at each point whether it expects an operand, so `/` is a regex or a
//! division and `}` closes a block or resumes a template exactly as the
//! grammar says. Ambiguities TypeScript resolves by look-ahead (`f<T>(x)` vs a
//! comparison, `(a: T) => b` vs a parenthesised expression, a conditional
//! whose branch looks like a typed arrow) are resolved the same way, by
//! speculative parsing with rollback. The walker does not validate
//! JavaScript: the output goes through the engine's own parser afterwards.
//!
//! This is original code written from the TypeScript language as documented;
//! it borrows from no other implementation.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

/// Why a TypeScript source could not be stripped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TsError {
    /// What went wrong.
    pub message: String,
    /// The byte offset in the source.
    pub offset: usize,
    /// The 1-based line of `offset`.
    pub line: usize,
    /// The 1-based column (in characters) of `offset`.
    pub column: usize,
}

impl fmt::Display for TsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

/// Erases the TypeScript syntax of `source`, returning JavaScript with every
/// remaining token at its original line (and, outside the few rewritten
/// constructs, column). See the module docs for what is supported.
///
/// # Errors
/// A [`TsError`] for source the walker cannot follow (a syntax error) or a
/// construct that is not supported.
pub fn strip_types(source: &str) -> Result<String, TsError> {
    let mut s = Stripper::new(source);
    match s.program() {
        Ok(()) => Ok(s.render()),
        Err(f) => Err(s.error_at(f)),
    }
}

/// Whether `path` names a TypeScript file this module strips (`.ts`, `.mts`,
/// `.cts`; not `.d.ts`-style declaration files, which hold no code, and not
/// `.tsx`).
#[must_use]
pub fn is_ts_path(path: &str) -> bool {
    path.ends_with(".ts") || path.ends_with(".mts") || path.ends_with(".cts")
}

// ---------------------------------------------------------------------------
// Tokens and edits
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K {
    Eof,
    /// A scan error (the message is in `Stripper::bad`).
    Bad,
    /// An identifier or keyword.
    Name,
    Private,
    Str,
    Num,
    Regex,
    /// A template with no (more) substitutions: `` `…` `` or `` }…` ``.
    Tpl,
    /// A template part ending in `${`: `` `…${ `` or `` }…${ ``.
    TplHead,
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    k: K,
    start: usize,
    end: usize,
    /// A line terminator precedes the token.
    nl: bool,
}

/// One change to the source: a blank (`text: None`) or a replacement.
struct Edit {
    start: usize,
    end: usize,
    text: Option<String>,
    /// For a blank: write `;` in place of its first character.
    semi: bool,
}

struct Fail {
    at: usize,
    msg: String,
}

type R<T> = Result<T, Fail>;

#[derive(Clone, Copy)]
struct Snap {
    pos: usize,
    tok: Tok,
    prev_end: usize,
    edits: usize,
    bad: Option<(usize, &'static str)>,
    no_ret_ann: bool,
    no_in: bool,
    no_cond: bool,
    scopes: usize,
}

/// An enum member: its name token, its initializer's span, and its end
/// (past the comma).
type EnumMember = (Tok, Option<(usize, usize)>, usize);

/// Nesting deeper than this is refused rather than risking the native stack.
const MAX_DEPTH: u32 = 4000;

struct Stripper<'a> {
    src: &'a str,
    b: &'a [u8],
    /// The scan cursor: the end of the current token.
    pos: usize,
    tok: Tok,
    prev_end: usize,
    edits: Vec<Edit>,
    bad: Option<(usize, &'static str)>,
    /// `(` positions already known not to start an arrow function's head.
    no_arrow: BTreeSet<usize>,
    depth: u32,
    /// Inside a `declare` (nothing is emitted, so nothing is rejected).
    ambient: u32,
    /// The local names of the enclosing runtime namespaces, innermost last.
    ns: Vec<String>,
    /// While re-parsing a conditional's consequent: an arrow function there
    /// may not carry a return type (`a ? (b) : c => d`).
    no_ret_ann: bool,
    /// In a `for (…;` head's initializer: `in` is not an operator.
    no_in: bool,
    /// In the `extends` clause of a conditional type, where `infer X extends
    /// C` always takes its constraint.
    no_cond: bool,
    /// The name of the function or class declaration just walked.
    last_name: Option<(usize, usize)>,
    /// Just past the `{` of the class body being walked.
    class_open: usize,
    /// The function / class / enum / namespace names declared so far in each
    /// enclosing scope, innermost last: an enum or namespace merging with one
    /// of them must not declare its name again.
    scopes: Vec<Vec<&'a str>>,
}

fn is_binop(t: &str) -> bool {
    matches!(
        t,
        "||" | "&&"
            | "??"
            | "|"
            | "^"
            | "&"
            | "=="
            | "!="
            | "==="
            | "!=="
            | "<"
            | "<="
            | ">"
            | ">="
            | ">>"
            | ">>>"
            | "<<"
            | "+"
            | "-"
            | "*"
            | "/"
            | "%"
            | "**"
    )
}

fn is_assign_op(t: &str) -> bool {
    matches!(
        t,
        "=" | "+="
            | "-="
            | "*="
            | "/="
            | "%="
            | "**="
            | "<<="
            | ">>="
            | ">>>="
            | "&="
            | "|="
            | "^="
            | "&&="
            | "||="
            | "??="
    )
}

/// Words that cannot be a `var` name (so an enum member named so gets no
/// local alias).
fn is_reserved(t: &str) -> bool {
    matches!(
        t,
        "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "new"
            | "null"
            | "return"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
            | "let"
            | "static"
            | "implements"
            | "interface"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "await"
            | "arguments"
            | "eval"
    )
}

const PUNCT3: [&str; 8] = ["...", "===", "!==", "**=", "<<=", "&&=", "||=", "??="];
const PUNCT2: [&str; 19] = [
    "=>", "==", "!=", "<=", "<<", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "**", "++", "--",
    "&&", "||", "??",
];

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c == b'\\' || c >= 0x80
}

fn is_ident_part(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c == b'\\' || c >= 0x80
}

fn is_line_term(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

impl<'a> Stripper<'a> {
    fn new(src: &'a str) -> Self {
        let b = src.as_bytes();
        let mut pos = 0;
        if b.starts_with(b"#!") {
            pos = b.iter().position(|&c| c == b'\n').unwrap_or(b.len());
        }
        let mut s = Self {
            src,
            b,
            pos,
            tok: Tok {
                k: K::Eof,
                start: 0,
                end: 0,
                nl: false,
            },
            prev_end: 0,
            edits: Vec::new(),
            bad: None,
            no_arrow: BTreeSet::new(),
            depth: 0,
            ambient: 0,
            ns: Vec::new(),
            no_ret_ann: false,
            no_in: false,
            no_cond: false,
            last_name: None,
            class_open: 0,
            scopes: alloc::vec![Vec::new()],
        };
        s.tok = s.scan();
        s
    }

    // -----------------------------------------------------------------------
    // Scanner
    // -----------------------------------------------------------------------

    /// The char at byte `i` (which must be a char boundary).
    fn char_at(&self, i: usize) -> char {
        self.src[i..].chars().next().unwrap_or('\0')
    }

    fn bad_tok(&mut self, start: usize, msg: &'static str) -> Tok {
        self.bad = Some((start, msg));
        self.pos = self.b.len();
        Tok {
            k: K::Bad,
            start,
            end: self.b.len(),
            nl: false,
        }
    }

    /// Scans the next token from `self.pos`.
    fn scan(&mut self) -> Tok {
        let b = self.b;
        let mut i = self.pos;
        let mut nl = false;
        while i < b.len() {
            match b[i] {
                b' ' | b'\t' | 0x0b | 0x0c => i += 1,
                b'\n' | b'\r' => {
                    nl = true;
                    i += 1;
                }
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                        i += 1;
                    }
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    let Some(end) = self.src[i + 2..].find("*/") else {
                        return self.bad_tok(i, "unterminated comment");
                    };
                    let body = &self.src[i + 2..i + 2 + end];
                    if body.chars().any(is_line_term) {
                        nl = true;
                    }
                    i += end + 4;
                }
                c if c >= 0x80 => {
                    let ch = self.char_at(i);
                    if ch == '\u{2028}' || ch == '\u{2029}' {
                        nl = true;
                    } else if !(ch.is_whitespace() || ch == '\u{feff}') {
                        break;
                    }
                    i += ch.len_utf8();
                }
                _ => break,
            }
        }
        let start = i;
        let tok = |k, end| Tok { k, start, end, nl };
        if i >= b.len() {
            self.pos = i;
            return tok(K::Eof, i);
        }
        let c = b[i];
        let (k, end) = if is_ident_start(c) {
            (K::Name, self.ident_end(i))
        } else if c == b'#' && b.get(i + 1).is_some_and(|&d| is_ident_start(d)) {
            (K::Private, self.ident_end(i + 1))
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
        {
            (K::Num, self.number_end(i))
        } else if c == b'"' || c == b'\'' {
            match self.string_end(i) {
                Some(e) => (K::Str, e),
                None => return self.bad_tok(i, "unterminated string literal"),
            }
        } else if c == b'`' {
            match self.template_end(i + 1) {
                Some((e, head)) => (if head { K::TplHead } else { K::Tpl }, e),
                None => return self.bad_tok(i, "unterminated template literal"),
            }
        } else {
            let rest = &self.src[i..];
            let len = if PUNCT3.iter().any(|p| rest.starts_with(p)) {
                3
            } else if (rest.starts_with("?.") && !b.get(i + 2).is_some_and(u8::is_ascii_digit))
                || PUNCT2.iter().any(|p| rest.starts_with(p))
            {
                2
            } else {
                1
            };
            (K::Punct, i + len)
        };
        self.pos = end;
        tok(k, end)
    }

    fn ident_end(&self, mut i: usize) -> usize {
        let b = self.b;
        while i < b.len() && is_ident_part(b[i]) {
            if b[i] >= 0x80 {
                let ch = self.char_at(i);
                if ch.is_whitespace() || ch == '\u{feff}' || is_line_term(ch) {
                    break;
                }
                i += ch.len_utf8();
            } else if b[i] == b'\\' {
                // `\uXXXX` / `\u{…}`
                i += 2;
                if b.get(i) == Some(&b'{') {
                    while i < b.len() && b[i] != b'}' {
                        i += 1;
                    }
                    i += 1;
                } else {
                    i += 4;
                }
                i = i.min(b.len());
            } else {
                i += 1;
            }
        }
        i
    }

    fn number_end(&self, mut i: usize) -> usize {
        let b = self.b;
        let alnum = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        if b[i] == b'0' && b.get(i + 1).is_some_and(|c| b"xXoObB".contains(c)) {
            i += 2;
            while i < b.len() && alnum(b[i]) {
                i += 1;
            }
            return i;
        }
        while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
            i += 1;
        }
        if b.get(i) == Some(&b'.') {
            i += 1;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
        }
        if b.get(i).is_some_and(|&c| c == b'e' || c == b'E') {
            let mut j = i + 1;
            if b.get(j).is_some_and(|&c| c == b'+' || c == b'-') {
                j += 1;
            }
            if b.get(j).is_some_and(u8::is_ascii_digit) {
                i = j;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
            }
        }
        if b.get(i) == Some(&b'n') {
            i += 1;
        }
        i
    }

    fn string_end(&self, i: usize) -> Option<usize> {
        let b = self.b;
        let q = b[i];
        let mut j = i + 1;
        while j < b.len() {
            match b[j] {
                c if c == q => return Some(j + 1),
                // A backslash before CRLF is one line continuation.
                b'\\' if b.get(j + 1) == Some(&b'\r') && b.get(j + 2) == Some(&b'\n') => j += 3,
                b'\\' => j += 2,
                b'\n' | b'\r' => return None,
                _ => j += 1,
            }
        }
        None
    }

    /// Scans template characters from `j` (just past `` ` `` or `}`): the end
    /// and whether it stopped at a `${`.
    fn template_end(&self, mut j: usize) -> Option<(usize, bool)> {
        let b = self.b;
        while j < b.len() {
            match b[j] {
                b'`' => return Some((j + 1, false)),
                b'\\' => j += 2,
                b'$' if b.get(j + 1) == Some(&b'{') => return Some((j + 2, true)),
                _ => j += 1,
            }
        }
        None
    }

    /// Re-scans the current `/` or `/=` token as a regular expression.
    fn rescan_regex(&mut self) {
        let b = self.b;
        let start = self.tok.start;
        let mut j = start + 1;
        let mut class = false;
        loop {
            let Some(&c) = b.get(j) else {
                self.tok = self.bad_tok(start, "unterminated regular expression");
                return;
            };
            match c {
                b'\\' => j += 2,
                b'\n' | b'\r' => {
                    self.tok = self.bad_tok(start, "unterminated regular expression");
                    return;
                }
                b'[' => {
                    class = true;
                    j += 1;
                }
                b']' => {
                    class = false;
                    j += 1;
                }
                b'/' if !class => {
                    j += 1;
                    break;
                }
                _ => j += 1,
            }
        }
        let end = self.ident_end(j);
        self.pos = end;
        self.tok = Tok {
            k: K::Regex,
            start,
            end,
            nl: self.tok.nl,
        };
    }

    /// Re-scans the current `}` as the continuation of a template literal.
    fn rescan_template(&mut self) {
        let start = self.tok.start;
        match self.template_end(start + 1) {
            Some((end, head)) => {
                self.pos = end;
                self.tok = Tok {
                    k: if head { K::TplHead } else { K::Tpl },
                    start,
                    end,
                    nl: self.tok.nl,
                };
            }
            None => self.tok = self.bad_tok(start, "unterminated template literal"),
        }
    }

    /// Joins a `>` token with the `>`s and `=` right after it (the scanner
    /// keeps `>` alone so `A<B<C>>` closes two type-argument lists).
    fn glue_gt(&mut self) {
        if !(self.tok.k == K::Punct && self.cur() == ">") {
            return;
        }
        let b = self.b;
        let mut e = self.tok.end;
        if b.get(e) == Some(&b'>') {
            e += 1;
            if b.get(e) == Some(&b'>') {
                e += 1;
            }
        }
        if b.get(e) == Some(&b'=') && b.get(e + 1) != Some(&b'>') {
            e += 1;
        }
        self.tok.end = e;
        self.pos = e;
    }

    // -----------------------------------------------------------------------
    // Token helpers
    // -----------------------------------------------------------------------

    fn text(&self, t: Tok) -> &'a str {
        &self.src[t.start..t.end]
    }

    fn cur(&self) -> &'a str {
        self.text(self.tok)
    }

    fn tis(&self, t: Tok, p: &str) -> bool {
        matches!(t.k, K::Name | K::Punct) && self.text(t) == p
    }

    fn is(&self, p: &str) -> bool {
        self.tis(self.tok, p)
    }

    fn bump(&mut self) {
        self.prev_end = self.tok.end;
        self.tok = self.scan();
    }

    fn eat(&mut self, p: &str) -> bool {
        if self.is(p) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, p: &str) -> R<()> {
        if self.eat(p) {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    fn unexpected<T>(&self) -> R<T> {
        let msg = match self.tok.k {
            K::Bad => self.bad.map_or("invalid token", |b| b.1).to_string(),
            K::Eof => "unexpected end of input".to_string(),
            _ => format!("unexpected token `{}`", self.cur()),
        };
        Err(Fail {
            at: self
                .bad
                .filter(|_| self.tok.k == K::Bad)
                .map_or(self.tok.start, |b| b.0),
            msg,
        })
    }

    fn fail<T>(&self, at: usize, msg: &str) -> R<T> {
        Err(Fail {
            at,
            msg: msg.to_string(),
        })
    }

    fn peek(&mut self) -> Tok {
        let (pos, bad) = (self.pos, self.bad);
        let t = self.scan();
        self.pos = pos;
        self.bad = bad;
        t
    }

    fn peek_is(&mut self, p: &str) -> bool {
        let t = self.peek();
        self.tis(t, p)
    }

    fn peek2(&mut self) -> (Tok, Tok) {
        let (pos, bad) = (self.pos, self.bad);
        let t1 = self.scan();
        let t2 = self.scan();
        self.pos = pos;
        self.bad = bad;
        (t1, t2)
    }

    fn snap(&self) -> Snap {
        Snap {
            pos: self.pos,
            tok: self.tok,
            prev_end: self.prev_end,
            edits: self.edits.len(),
            bad: self.bad,
            no_ret_ann: self.no_ret_ann,
            no_in: self.no_in,
            no_cond: self.no_cond,
            scopes: self.scopes.len(),
        }
    }

    fn restore(&mut self, s: Snap) {
        self.pos = s.pos;
        self.tok = s.tok;
        self.prev_end = s.prev_end;
        self.edits.truncate(s.edits);
        self.bad = s.bad;
        self.no_ret_ann = s.no_ret_ann;
        self.no_in = s.no_in;
        self.no_cond = s.no_cond;
        self.scopes.truncate(s.scopes);
    }

    fn enter(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH || crate::stack::exhausted() {
            self.depth -= 1;
            return self.fail(self.tok.start, "nesting too deep");
        }
        Ok(())
    }

    /// Records `name` as declared in the current scope; whether it already
    /// was.
    fn declare_name(&mut self, name: &'a str) -> bool {
        let scope = self.scopes.last_mut().expect("a scope");
        if scope.contains(&name) {
            return true;
        }
        scope.push(name);
        false
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    /// Whether `t` can begin an expression.
    fn starts_expr(&self, t: Tok) -> bool {
        match t.k {
            K::Name => !matches!(
                self.text(t),
                "in" | "instanceof" | "as" | "satisfies" | "of"
            ),
            K::Num | K::Str | K::Tpl | K::TplHead | K::Private | K::Regex => true,
            K::Punct => matches!(
                self.text(t),
                "(" | "["
                    | "{"
                    | "!"
                    | "~"
                    | "+"
                    | "-"
                    | "++"
                    | "--"
                    | "/"
                    | "/="
                    | "<"
                    | "@"
                    | "..."
            ),
            K::Eof | K::Bad => false,
        }
    }

    fn at_stmt_end(&self) -> bool {
        self.is(";") || self.is("}") || self.tok.k == K::Eof || self.tok.nl
    }

    // -----------------------------------------------------------------------
    // Edits
    // -----------------------------------------------------------------------

    fn blank(&mut self, start: usize, end: usize) {
        if start < end {
            self.edits.push(Edit {
                start,
                end,
                text: None,
                semi: false,
            });
        }
    }

    /// Blanks a whole statement (or class member), leaving a `;`.
    fn blank_stmt(&mut self, start: usize, end: usize) {
        if start < end {
            self.edits.push(Edit {
                start,
                end,
                text: None,
                semi: true,
            });
        }
    }

    fn replace(&mut self, start: usize, end: usize, text: String) {
        self.edits.push(Edit {
            start,
            end,
            text: Some(text),
            semi: false,
        });
    }

    fn render(&mut self) -> String {
        let mut edits = core::mem::take(&mut self.edits);
        // An insertion goes before a blank that starts at the same place.
        edits.sort_by_key(|e| (e.start, e.end != e.start));
        let src = self.src;
        let mut out = String::with_capacity(src.len() + 64);
        let mut cur = 0;
        for e in edits {
            match &e.text {
                Some(text) => {
                    if e.start < cur {
                        continue;
                    }
                    out.push_str(&src[cur..e.start]);
                    out.push_str(text);
                    out.extend(src[e.start..e.end].chars().filter(|&c| is_line_term(c)));
                    cur = e.end;
                }
                None => {
                    if e.end <= cur {
                        continue;
                    }
                    let st = e.start.max(cur);
                    out.push_str(&src[cur..st]);
                    let mut first = e.semi && st == e.start;
                    for c in src[st..e.end].chars() {
                        if is_line_term(c) {
                            out.push(c);
                        } else if first {
                            out.push(';');
                            first = false;
                        } else {
                            out.push(' ');
                        }
                    }
                    cur = e.end;
                }
            }
        }
        out.push_str(&src[cur..]);
        out
    }

    fn error_at(&self, f: Fail) -> TsError {
        let at = f.at.min(self.src.len());
        let before = &self.src[..at];
        let line = before.matches('\n').count() + 1;
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let column = before[line_start..].chars().count() + 1;
        TsError {
            message: f.msg,
            offset: at,
            line,
            column,
        }
    }

    // -----------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------

    fn program(&mut self) -> R<()> {
        while self.tok.k != K::Eof {
            self.statement()?;
        }
        Ok(())
    }

    /// Walks one statement; `true` when it leaves runtime code behind.
    fn statement(&mut self) -> R<bool> {
        self.enter()?;
        let r = self.statement_inner();
        self.depth -= 1;
        r
    }

    fn semi(&mut self) -> R<()> {
        if self.eat(";") {
            return Ok(());
        }
        if self.is("}") || self.tok.k == K::Eof {
            return Ok(());
        }
        if self.tok.nl {
            // The statement ended by ASI right after erased type syntax: make
            // the end explicit, so the next line cannot continue it.
            let end = self.prev_end;
            if self
                .edits
                .last()
                .is_some_and(|e| e.text.is_none() && e.end == end)
            {
                self.replace(end, end, ";".to_string());
            }
            return Ok(());
        }
        self.unexpected()
    }

    fn block(&mut self) -> R<()> {
        self.expect("{")?;
        self.push_scope();
        while !self.is("}") {
            if matches!(self.tok.k, K::Eof | K::Bad) {
                return self.unexpected();
            }
            self.statement()?;
        }
        self.pop_scope();
        self.bump();
        Ok(())
    }

    fn paren_expr(&mut self) -> R<()> {
        self.expect("(")?;
        self.expr()?;
        self.expect(")")
    }

    fn statement_inner(&mut self) -> R<bool> {
        let s = self.tok.start;
        match self.tok.k {
            K::Punct if self.is("{") => {
                self.block()?;
                return Ok(true);
            }
            K::Punct if self.is(";") => {
                self.bump();
                return Ok(false);
            }
            K::Punct if self.is("@") => {
                self.decorators()?;
                if self.is("export") {
                    return self.export_decl(s);
                }
                if self.is("abstract") {
                    self.blank(self.tok.start, self.tok.end);
                    self.bump();
                }
                self.class()?;
                return Ok(true);
            }
            K::Name => {
                if let Some(r) = self.keyword_statement(s)? {
                    return Ok(r);
                }
            }
            _ => {}
        }
        self.expr()?;
        self.semi()?;
        Ok(true)
    }

    /// A statement introduced by a (contextual) keyword, or `None` for an
    /// expression statement.
    fn keyword_statement(&mut self, s: usize) -> R<Option<bool>> {
        let t = self.cur();
        let p = self.peek();
        let same_line_name = !p.nl && p.k == K::Name;
        let r = match t {
            "var" | "const" => {
                if t == "const" && self.tis(p, "enum") {
                    return self.enum_decl(s, false).map(Some);
                }
                self.bump();
                self.var_list()?;
                self.semi()?;
                true
            }
            "let"
                if (p.k == K::Name && !matches!(self.text(p), "in" | "instanceof" | "as"))
                    || self.tis(p, "[")
                    || self.tis(p, "{") =>
            {
                self.bump();
                self.var_list()?;
                self.semi()?;
                true
            }
            "using" if same_line_name && !matches!(self.text(p), "in" | "of" | "as") => {
                self.bump();
                self.var_list()?;
                self.semi()?;
                true
            }
            "await"
                if self.tis(p, "using") && !p.nl && {
                    let (_, p2) = self.peek2();
                    p2.k == K::Name && !p2.nl
                } =>
            {
                self.bump();
                self.bump();
                self.var_list()?;
                self.semi()?;
                true
            }
            "function" => return self.function(s, true).map(Some),
            "async" if self.tis(p, "function") && !p.nl => {
                return self.function(s, true).map(Some);
            }
            "class" => {
                self.class()?;
                self.declare_last();
                true
            }
            "if" => {
                self.bump();
                self.paren_expr()?;
                self.statement()?;
                if self.eat("else") {
                    self.statement()?;
                }
                true
            }
            "for" => {
                self.for_stmt()?;
                true
            }
            "while" | "with" => {
                self.bump();
                self.paren_expr()?;
                self.statement()?;
                true
            }
            "do" => {
                self.bump();
                self.statement()?;
                self.expect("while")?;
                self.paren_expr()?;
                self.eat(";");
                true
            }
            "return" | "throw" => {
                self.bump();
                if !self.at_stmt_end() {
                    self.expr()?;
                }
                self.semi()?;
                true
            }
            "break" | "continue" => {
                self.bump();
                if self.tok.k == K::Name && !self.tok.nl {
                    self.bump();
                }
                self.semi()?;
                true
            }
            "debugger" => {
                self.bump();
                self.semi()?;
                true
            }
            "try" => {
                self.bump();
                self.block()?;
                if self.eat("catch") {
                    if self.eat("(") {
                        self.binding_target()?;
                        if self.is(":") {
                            self.type_ann()?;
                        }
                        self.expect(")")?;
                    }
                    self.block()?;
                }
                if self.eat("finally") {
                    self.block()?;
                }
                true
            }
            "switch" => {
                self.bump();
                self.paren_expr()?;
                self.expect("{")?;
                while !self.is("}") {
                    if self.eat("case") {
                        self.expr()?;
                        self.expect(":")?;
                    } else if self.eat("default") {
                        self.expect(":")?;
                    } else if matches!(self.tok.k, K::Eof | K::Bad) {
                        return self.unexpected();
                    } else {
                        self.statement()?;
                    }
                }
                self.bump();
                true
            }
            "import" if !(self.tis(p, "(") || self.tis(p, ".")) => {
                return self.import_decl(s).map(Some);
            }
            "export" => return self.export_decl(s).map(Some),
            "type" if same_line_name => return self.type_alias(s).map(Some),
            "interface" if same_line_name => return self.interface(s).map(Some),
            "declare" if same_line_name => return self.declare(s).map(Some),
            "abstract" if self.tis(p, "class") && !p.nl => {
                self.blank(self.tok.start, self.tok.end);
                self.bump();
                self.class()?;
                self.declare_last();
                true
            }
            "enum" if p.k == K::Name => return self.enum_decl(s, false).map(Some),
            // `global { … }` inside a `declare module`.
            "global" if self.ambient > 0 && self.tis(p, "{") => {
                self.bump();
                self.block()?;
                false
            }
            "namespace" | "module"
                if !p.nl && (p.k == K::Name || (t == "module" && p.k == K::Str)) =>
            {
                return self.namespace(s, false).map(Some);
            }
            _ if self.tis(p, ":") => {
                // A label.
                self.bump();
                self.bump();
                return self.statement().map(Some);
            }
            _ => return Ok(None),
        };
        Ok(Some(r))
    }

    fn for_stmt(&mut self) -> R<()> {
        self.bump(); // for
        self.eat("await");
        self.expect("(")?;
        if !self.is(";") {
            let p = self.peek();
            let decl = self.is("var")
                || self.is("const")
                || (self.is("let")
                    && (p.k == K::Name && !matches!(self.text(p), "in" | "of")
                        || self.tis(p, "[")
                        || self.tis(p, "{")))
                || (self.is("using") && p.k == K::Name && !matches!(self.text(p), "in" | "of"));
            let saved = self.no_in;
            self.no_in = true;
            let r = if decl {
                self.bump();
                self.var_list().map(drop)
            } else {
                self.expr()
            };
            self.no_in = saved;
            r?;
        }
        if self.eat("of") || self.eat("in") {
            self.assign()?;
        } else {
            self.expect(";")?;
            if !self.is(";") {
                self.expr()?;
            }
            self.expect(";")?;
            if !self.is(")") {
                self.expr()?;
            }
        }
        self.expect(")")?;
        self.statement()?;
        Ok(())
    }

    /// The declarators after `var` / `let` / `const`: the simple names
    /// declared (`None` for a destructuring pattern).
    fn var_list(&mut self) -> R<Vec<Option<(usize, usize)>>> {
        let mut names = Vec::new();
        loop {
            let t = self.tok;
            if t.k == K::Name {
                self.bump();
                names.push(Some((t.start, t.end)));
            } else {
                self.binding_target()?;
                names.push(None);
            }
            if self.is("!") && self.peek_is(":") {
                self.blank(self.tok.start, self.tok.end);
                self.bump();
            }
            if self.is(":") {
                self.type_ann()?;
            }
            if self.eat("=") {
                self.assign()?;
            }
            if !self.eat(",") {
                break;
            }
        }
        Ok(names)
    }

    fn binding_target(&mut self) -> R<()> {
        match self.tok.k {
            K::Name => {
                self.bump();
                Ok(())
            }
            K::Punct if self.is("[") => {
                self.bump();
                while !self.is("]") {
                    if self.eat(",") {
                        continue;
                    }
                    self.eat("...");
                    self.binding_target()?;
                    if self.eat("=") {
                        self.assign()?;
                    }
                    if !self.is("]") {
                        self.expect(",")?;
                    }
                }
                self.bump();
                Ok(())
            }
            K::Punct if self.is("{") => {
                self.bump();
                while !self.is("}") {
                    if self.eat("...") {
                        self.binding_target()?;
                    } else {
                        self.property_name()?;
                        if self.eat(":") {
                            self.binding_target()?;
                        }
                        if self.eat("=") {
                            self.assign()?;
                        }
                    }
                    if !self.eat(",") {
                        break;
                    }
                }
                self.expect("}")
            }
            _ => self.unexpected(),
        }
    }

    fn property_name(&mut self) -> R<()> {
        match self.tok.k {
            K::Name | K::Str | K::Num | K::Private => {
                self.bump();
                Ok(())
            }
            K::Punct if self.is("[") => {
                self.bump();
                self.assign()?;
                self.expect("]")
            }
            _ => self.unexpected(),
        }
    }

    /// `: Type`, erased.
    fn type_ann(&mut self) -> R<()> {
        let a = self.tok.start;
        self.bump();
        self.ty()?;
        self.blank(a, self.prev_end);
        Ok(())
    }

    /// A return-type annotation (which may be a type predicate), erased.
    fn ret_ann(&mut self) -> R<()> {
        let a = self.tok.start;
        self.bump();
        self.ret_type()?;
        self.blank(a, self.prev_end);
        Ok(())
    }

    fn type_params_opt(&mut self) -> R<()> {
        if self.is("<") {
            let a = self.tok.start;
            self.type_params()?;
            self.blank(a, self.prev_end);
        }
        Ok(())
    }

    /// A function declaration or expression from `async` / `function`. A
    /// declaration without a body (an overload signature) is erased.
    fn function(&mut self, s: usize, stmt: bool) -> R<bool> {
        self.eat("async");
        self.expect("function")?;
        self.eat("*");
        self.last_name = None;
        if self.tok.k == K::Name {
            self.last_name = Some((self.tok.start, self.tok.end));
            self.bump();
        }
        let name = self.last_name;
        self.type_params_opt()?;
        self.params(false)?;
        if self.is(":") {
            self.ret_ann()?;
        }
        if self.is("{") {
            self.body(&[], false)?;
            self.last_name = name;
            if stmt && let Some((a, b)) = name {
                self.declare_name(&self.src[a..b]);
            }
            return Ok(true);
        }
        if !stmt {
            return self.unexpected();
        }
        self.semi()?;
        self.blank_stmt(s, self.prev_end);
        Ok(false)
    }

    /// A parameter list; with `ctor`, the names of its parameter properties
    /// (whose modifiers are erased).
    fn params(&mut self, ctor: bool) -> R<Vec<(usize, usize)>> {
        self.expect("(")?;
        let mut props = Vec::new();
        while !self.is(")") {
            let s = self.tok.start;
            while self.is("@") {
                self.decorator()?;
            }
            let mut is_prop = false;
            if ctor {
                while self.tok.k == K::Name
                    && matches!(
                        self.cur(),
                        "public" | "private" | "protected" | "readonly" | "override"
                    )
                {
                    let p = self.peek();
                    if !(p.k == K::Name || self.tis(p, "{") || self.tis(p, "[")) {
                        break;
                    }
                    self.blank(self.tok.start, self.tok.end);
                    self.bump();
                    is_prop = true;
                }
            }
            if self.is("this") && {
                let p = self.peek();
                self.tis(p, ":") || self.tis(p, ",") || self.tis(p, ")")
            } {
                self.bump();
                if self.is(":") {
                    self.type_ann()?;
                }
                if self.is(",") {
                    self.bump();
                }
                self.blank(s, self.prev_end);
                continue;
            }
            self.eat("...");
            let name = self.tok;
            self.binding_target()?;
            if is_prop {
                if name.k != K::Name {
                    return self.fail(name.start, "a parameter property must be an identifier");
                }
                props.push((name.start, name.end));
            }
            if self.is("?") {
                self.blank(self.tok.start, self.tok.end);
                self.bump();
            }
            if self.is(":") {
                self.type_ann()?;
            }
            if self.eat("=") {
                self.assign()?;
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Ok(props)
    }

    /// A function body; `props` are parameter properties to assign at its
    /// start (after the top-level `super(…)` call when `derived`).
    fn body(&mut self, props: &[(usize, usize)], derived: bool) -> R<()> {
        let saved = self.no_in;
        self.no_in = false;
        let r = self.body_inner(props, derived);
        self.no_in = saved;
        r
    }

    fn body_inner(&mut self, props: &[(usize, usize)], derived: bool) -> R<()> {
        let open = self.tok.end;
        self.expect("{")?;
        self.push_scope();
        let mut at = if props.is_empty() || derived {
            None
        } else {
            Some(open)
        };
        while !self.is("}") {
            if matches!(self.tok.k, K::Eof | K::Bad) {
                return self.unexpected();
            }
            let is_super =
                !props.is_empty() && at.is_none() && self.is("super") && self.peek_is("(");
            self.statement()?;
            if is_super {
                at = Some(self.prev_end);
            }
        }
        self.pop_scope();
        self.bump();
        if !props.is_empty() && self.ambient == 0 {
            let Some(at) = at else {
                return self.fail(
                    open,
                    "parameter properties in a derived class need a top-level `super(…)` call in the constructor",
                );
            };
            let mut text = String::from(";");
            for &(a, b) in props {
                let n = &self.src[a..b];
                text.push_str(&format!("this.{n} = {n};"));
            }
            self.replace(at, at, text);
        }
        Ok(())
    }

    fn decorator(&mut self) -> R<()> {
        self.expect("@")?;
        if self.is("(") {
            self.paren_expr()?;
        } else {
            if self.tok.k != K::Name {
                return self.unexpected();
            }
            self.bump();
            while self.eat(".") {
                if !matches!(self.tok.k, K::Name | K::Private) {
                    return self.unexpected();
                }
                self.bump();
            }
            if self.is("<") {
                let a = self.tok.start;
                self.type_args()?;
                self.blank(a, self.prev_end);
            }
            if self.is("(") {
                self.args()?;
            }
        }
        Ok(())
    }

    fn decorators(&mut self) -> R<()> {
        while self.is("@") {
            self.decorator()?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Classes
    // -----------------------------------------------------------------------

    fn class(&mut self) -> R<()> {
        self.expect("class")?;
        self.last_name = None;
        if self.tok.k == K::Name && !self.is("extends") && !self.is("implements") {
            self.last_name = Some((self.tok.start, self.tok.end));
            self.bump();
        }
        let name = self.last_name;
        self.type_params_opt()?;
        let mut derived = false;
        if self.eat("extends") {
            derived = true;
            self.lhs()?;
            if self.is("<") {
                let a = self.tok.start;
                self.type_args()?;
                self.blank(a, self.prev_end);
            }
        }
        if self.is("implements") {
            let a = self.tok.start;
            self.bump();
            loop {
                self.postfix_ty()?;
                if !self.eat(",") {
                    break;
                }
            }
            self.blank(a, self.prev_end);
        }
        self.expect("{")?;
        let outer_open = self.class_open;
        self.class_open = self.prev_end;
        while !self.is("}") {
            if matches!(self.tok.k, K::Eof | K::Bad) {
                return self.unexpected();
            }
            if self.eat(";") {
                continue;
            }
            if let Err(e) = self.member(derived) {
                self.class_open = outer_open;
                return Err(e);
            }
        }
        self.class_open = outer_open;
        self.bump();
        self.last_name = name;
        Ok(())
    }

    /// Records the class just walked as declared in the current scope.
    fn declare_last(&mut self) {
        if let Some((a, b)) = self.last_name {
            self.declare_name(&self.src[a..b]);
        }
    }

    /// Whether `p` (after a modifier keyword) makes that keyword a modifier
    /// rather than the member's name.
    fn modifier_follows(&self, p: Tok) -> bool {
        match p.k {
            K::Name | K::Str | K::Num | K::Private => true,
            K::Punct => matches!(self.text(p), "[" | "{" | "*" | "#"),
            _ => false,
        }
    }

    fn member(&mut self, derived: bool) -> R<()> {
        let s = self.tok.start;
        self.decorators()?;
        let mut abstract_ = false;
        let mut declare = false;
        while self.tok.k == K::Name {
            let t = self.cur();
            if !matches!(
                t,
                "public"
                    | "private"
                    | "protected"
                    | "readonly"
                    | "override"
                    | "abstract"
                    | "declare"
                    | "static"
                    | "accessor"
                    | "async"
                    | "get"
                    | "set"
            ) {
                break;
            }
            let p = self.peek();
            if !self.modifier_follows(p) || (t == "async" && p.nl) {
                break;
            }
            if t == "static" && self.tis(p, "{") {
                self.bump();
                return self.body(&[], false);
            }
            if self.tis(p, "{") {
                break;
            }
            match t {
                "public" | "private" | "protected" | "readonly" | "override" => {
                    self.blank(self.tok.start, self.tok.end);
                }
                "abstract" => {
                    abstract_ = true;
                    self.blank(self.tok.start, self.tok.end);
                }
                "declare" => declare = true,
                _ => {}
            }
            self.bump();
        }
        self.eat("*");
        // An index signature: `[key: string]: T`.
        if self.is("[") {
            let (p1, p2) = self.peek2();
            if p1.k == K::Name && self.tis(p2, ":") {
                self.bump();
                self.bump();
                self.bump();
                self.ty()?;
                self.expect("]")?;
                self.eat("?");
                if self.eat(":") {
                    self.ty()?;
                }
                self.semi()?;
                self.blank_stmt(s, self.prev_end);
                return Ok(());
            }
        }
        let name = self.tok;
        self.property_name()?;
        let nt = self.text(name);
        let is_ctor = (name.k == K::Name && nt == "constructor")
            || (name.k == K::Str && nt.len() >= 2 && &nt[1..nt.len() - 1] == "constructor");
        if self.is("?") || self.is("!") {
            self.blank(self.tok.start, self.tok.end);
            self.bump();
        }
        if self.is("(") || self.is("<") {
            self.type_params_opt()?;
            let props = self.params(is_ctor)?;
            if self.is(":") {
                self.ret_ann()?;
            }
            if self.is("{") && !abstract_ {
                if !props.is_empty() && self.ambient == 0 {
                    // Declare the parameter properties as fields first, as
                    // `tsc` does for ES2022 classes (it fixes the key order).
                    let mut decls = String::new();
                    for &(a, b) in &props {
                        decls.push_str(&self.src[a..b]);
                        decls.push(';');
                    }
                    let at = self.class_open;
                    self.replace(at, at, decls);
                }
                return self.body(&props, derived);
            }
            // An overload signature or an abstract method.
            self.semi()?;
            self.blank_stmt(s, self.prev_end);
            return Ok(());
        }
        if self.is(":") {
            self.type_ann()?;
        }
        if self.eat("=") {
            self.assign()?;
        }
        self.semi()?;
        if declare || abstract_ {
            self.blank_stmt(s, self.prev_end);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------------

    fn expr(&mut self) -> R<()> {
        self.assign()?;
        while self.eat(",") {
            self.assign()?;
        }
        Ok(())
    }

    fn assign(&mut self) -> R<()> {
        self.enter()?;
        let r = self.assign_inner();
        self.depth -= 1;
        r
    }

    fn assign_inner(&mut self) -> R<()> {
        if self.tok.k == K::Name {
            let p = self.peek();
            if self.tis(p, "=>") && !p.nl {
                self.bump();
                self.bump();
                return self.arrow_body();
            }
            if self.is("async") && !p.nl {
                if p.k == K::Name {
                    let (_, p2) = self.peek2();
                    if self.tis(p2, "=>") {
                        self.bump();
                        self.bump();
                        self.bump();
                        return self.arrow_body();
                    }
                }
                if self.tis(p, "(") || self.tis(p, "<") {
                    let snap = self.snap();
                    self.bump();
                    if self.arrow_head() {
                        self.bump();
                        return self.arrow_body();
                    }
                    self.restore(snap);
                }
            }
            if self.is("yield") {
                self.bump();
                if !self.tok.nl && (self.is("*") || self.starts_expr(self.tok)) {
                    self.eat("*");
                    self.assign()?;
                }
                return Ok(());
            }
        }
        if (self.is("(") || self.is("<")) && self.arrow_head() {
            self.bump();
            return self.arrow_body();
        }
        self.conditional()?;
        self.glue_gt();
        if self.tok.k == K::Punct && is_assign_op(self.cur()) {
            self.bump();
            self.assign()?;
        }
        Ok(())
    }

    /// Speculatively walks an arrow function's head (`<T>(a: A): R`) up to
    /// its `=>`; on failure everything is rolled back.
    fn arrow_head(&mut self) -> bool {
        let at = self.tok.start;
        if self.no_arrow.contains(&at) {
            return false;
        }
        let snap = self.snap();
        if let Ok(true) = self.try_arrow_head() {
            return true;
        }
        self.restore(snap);
        if !self.no_ret_ann {
            self.no_arrow.insert(at);
        }
        false
    }

    fn try_arrow_head(&mut self) -> R<bool> {
        self.type_params_opt()?;
        if !self.is("(") {
            return Ok(false);
        }
        self.params(false)?;
        if !self.is(":") {
            return Ok(self.is("=>") && !self.tok.nl);
        }
        if self.no_ret_ann {
            return Ok(false);
        }
        let a = self.tok.start;
        self.ret_ann()?;
        if !(self.is("=>") && !self.tok.nl) {
            return Ok(false);
        }
        if self.src[a..self.tok.start].contains(is_line_term) {
            // Erasing a return type that spans lines would leave a line break
            // before `=>`, which JavaScript forbids: the arrow moves up to
            // where the type began.
            let b = self.prev_end;
            if self
                .edits
                .last()
                .is_some_and(|e| e.text.is_none() && e.start == a && e.end == b)
            {
                self.edits.pop();
            }
            self.replace(a, a + 1, "=>".to_string());
            self.blank(a + 1, b);
            self.blank(self.tok.start, self.tok.end);
        }
        Ok(true)
    }

    fn arrow_body(&mut self) -> R<()> {
        if self.is("{") {
            let saved = self.no_ret_ann;
            self.no_ret_ann = false;
            let r = self.body(&[], false);
            self.no_ret_ann = saved;
            r
        } else {
            self.assign()
        }
    }

    fn conditional(&mut self) -> R<()> {
        self.binary()?;
        if self.is("?") {
            self.bump();
            let snap = self.snap();
            let saved = self.no_ret_ann;
            self.no_ret_ann = false;
            let first = self.assign();
            if first.is_err() || !self.is(":") {
                self.restore(snap);
                self.no_ret_ann = true;
                self.assign()?;
            }
            self.no_ret_ann = saved;
            self.expect(":")?;
            self.assign()?;
        }
        Ok(())
    }

    fn binary(&mut self) -> R<()> {
        self.unary()?;
        loop {
            self.glue_gt();
            if (self.tok.k == K::Punct && is_binop(self.cur()))
                || (self.is("in") && !self.no_in)
                || self.is("instanceof")
            {
                self.bump();
                self.unary()?;
                continue;
            }
            if (self.is("as") || self.is("satisfies")) && !self.tok.nl {
                let a = self.tok.start;
                self.bump();
                if self.is("const") {
                    self.bump();
                } else {
                    self.ty()?;
                }
                self.blank(a, self.prev_end);
                continue;
            }
            return Ok(());
        }
    }

    fn unary(&mut self) -> R<()> {
        self.enter()?;
        let r = self.unary_inner();
        self.depth -= 1;
        r
    }

    fn unary_inner(&mut self) -> R<()> {
        if (self.tok.k == K::Punct && matches!(self.cur(), "!" | "~" | "+" | "-" | "++" | "--"))
            || (self.tok.k == K::Name && matches!(self.cur(), "typeof" | "void" | "delete"))
        {
            self.bump();
            return self.unary();
        }
        if self.is("await") {
            let p = self.peek();
            if self.starts_expr(p) && !(p.nl && self.tis(p, "(")) {
                self.bump();
                return self.unary();
            }
        }
        if self.is("<") {
            // `<T>expr`, a type assertion (a generic arrow was tried first).
            let a = self.tok.start;
            self.bump();
            self.ty()?;
            self.expect(">")?;
            self.blank(a, self.prev_end);
            return self.unary();
        }
        self.lhs()?;
        if (self.is("++") || self.is("--")) && !self.tok.nl {
            self.bump();
        }
        Ok(())
    }

    fn lhs(&mut self) -> R<()> {
        self.primary()?;
        self.call_tail(true)
    }

    fn call_tail(&mut self, calls: bool) -> R<()> {
        loop {
            if self.is(".") {
                self.bump();
                if !matches!(self.tok.k, K::Name | K::Private) {
                    return self.unexpected();
                }
                self.bump();
            } else if self.is("?.") {
                self.bump();
                if self.is("<") {
                    let a = self.tok.start;
                    self.type_args()?;
                    self.blank(a, self.prev_end);
                }
                if self.is("(") {
                    self.args()?;
                } else if self.is("[") {
                    self.bump();
                    self.expr()?;
                    self.expect("]")?;
                } else if matches!(self.tok.k, K::Name | K::Private) {
                    self.bump();
                } else {
                    return self.unexpected();
                }
            } else if self.is("[") {
                self.bump();
                self.expr()?;
                self.expect("]")?;
            } else if calls && self.is("(") {
                self.args()?;
            } else if matches!(self.tok.k, K::Tpl | K::TplHead) {
                self.template(false)?;
            } else if self.is("!") && !self.tok.nl {
                // A non-null assertion.
                self.blank(self.tok.start, self.tok.end);
                self.bump();
            } else if self.is("<") && self.type_args_in_expr() {
                continue;
            } else {
                return Ok(());
            }
        }
    }

    /// Speculatively walks `<…>` after an expression as type arguments
    /// (`f<T>(x)`, `new C<T>`, `g<T>` instantiation), keeping them only when
    /// the token after them makes that reading the TypeScript one.
    fn type_args_in_expr(&mut self) -> bool {
        let snap = self.snap();
        let a = self.tok.start;
        if self.type_args().is_err() {
            self.restore(snap);
            return false;
        }
        let t = self.tok;
        let ok = if self.is("(") || matches!(t.k, K::Tpl | K::TplHead) {
            true
        } else if self.is("<") || self.is(">") || self.is("+") || self.is("-") {
            false
        } else {
            t.nl || (t.k == K::Punct && is_binop(self.cur())) || !self.starts_expr(t)
        };
        if !ok {
            self.restore(snap);
            return false;
        }
        self.blank(a, self.prev_end);
        true
    }

    fn args(&mut self) -> R<()> {
        self.expect("(")?;
        while !self.is(")") {
            self.eat("...");
            self.assign()?;
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")
    }

    fn template(&mut self, ty: bool) -> R<()> {
        while self.tok.k == K::TplHead {
            self.bump();
            if ty {
                self.ty()?;
            } else {
                self.expr()?;
            }
            if !self.is("}") {
                return self.unexpected();
            }
            self.rescan_template();
        }
        if self.tok.k != K::Tpl {
            return self.unexpected();
        }
        self.bump();
        Ok(())
    }

    fn primary(&mut self) -> R<()> {
        let s = self.tok.start;
        match self.tok.k {
            K::Num | K::Str | K::Private | K::Regex => {
                self.bump();
                Ok(())
            }
            K::Tpl | K::TplHead => self.template(false),
            K::Name => match self.cur() {
                "function" => self.function(s, false).map(drop),
                "async"
                    if {
                        let p = self.peek();
                        self.tis(p, "function") && !p.nl
                    } =>
                {
                    self.function(s, false).map(drop)
                }
                "class" => self.class(),
                "new" => self.new_expr(),
                _ => {
                    self.bump();
                    Ok(())
                }
            },
            K::Punct => match self.cur() {
                "(" => {
                    self.bump();
                    let saved = (self.no_ret_ann, self.no_in);
                    self.no_ret_ann = false;
                    self.no_in = false;
                    let r = self.expr();
                    (self.no_ret_ann, self.no_in) = saved;
                    r?;
                    self.expect(")")
                }
                "[" => {
                    self.bump();
                    while !self.is("]") {
                        if self.eat(",") {
                            continue;
                        }
                        self.eat("...");
                        self.assign()?;
                        if !self.is("]") {
                            self.expect(",")?;
                        }
                    }
                    self.bump();
                    Ok(())
                }
                "{" => self.object_lit(),
                "/" | "/=" => {
                    self.rescan_regex();
                    if self.tok.k == K::Bad {
                        return self.unexpected();
                    }
                    self.bump();
                    Ok(())
                }
                "@" => {
                    self.decorators()?;
                    self.class()
                }
                _ => self.unexpected(),
            },
            _ => self.unexpected(),
        }
    }

    fn new_expr(&mut self) -> R<()> {
        self.bump(); // new
        if self.eat(".") {
            if self.tok.k != K::Name {
                return self.unexpected();
            }
            self.bump();
            return Ok(());
        }
        if self.is("new") {
            self.new_expr()?;
        } else {
            self.primary()?;
        }
        self.call_tail(false)?;
        if self.is("<") {
            let snap = self.snap();
            let a = self.tok.start;
            if self.type_args().is_ok() {
                self.blank(a, self.prev_end);
            } else {
                self.restore(snap);
            }
        }
        if self.is("(") {
            self.args()?;
        }
        Ok(())
    }

    fn object_lit(&mut self) -> R<()> {
        self.expect("{")?;
        while !self.is("}") {
            if self.eat("...") {
                self.assign()?;
            } else {
                while self.tok.k == K::Name && matches!(self.cur(), "get" | "set" | "async") {
                    let p = self.peek();
                    let prefix = matches!(p.k, K::Name | K::Str | K::Num | K::Private)
                        || self.tis(p, "[")
                        || self.tis(p, "*");
                    if !prefix || (self.is("async") && p.nl) {
                        break;
                    }
                    self.bump();
                }
                self.eat("*");
                self.property_name()?;
                if self.is("(") || self.is("<") {
                    self.type_params_opt()?;
                    self.params(false)?;
                    if self.is(":") {
                        self.ret_ann()?;
                    }
                    self.body(&[], false)?;
                } else if self.eat(":") || self.eat("=") {
                    self.assign()?;
                }
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect("}")
    }

    // -----------------------------------------------------------------------
    // Types (walked, never emitted: every caller blanks what they span)
    // -----------------------------------------------------------------------

    fn ty(&mut self) -> R<()> {
        self.ty_ctx(false)
    }

    fn ty_no_cond(&mut self) -> R<()> {
        self.ty_ctx(true)
    }

    fn ty_ctx(&mut self, no_cond: bool) -> R<()> {
        self.enter()?;
        let saved = self.no_cond;
        self.no_cond = no_cond;
        let r = self.ty_inner(!no_cond);
        self.no_cond = saved;
        self.depth -= 1;
        r
    }

    fn ty_inner(&mut self, cond: bool) -> R<()> {
        if self.is("<") {
            self.type_params()?;
            self.params(false)?;
            self.expect("=>")?;
            return self.ret_type();
        }
        if self.is("new") || (self.is("abstract") && self.peek_is("new")) {
            if self.is("abstract") {
                self.bump();
            }
            self.bump();
            if self.is("<") {
                self.type_params()?;
            }
            self.params(false)?;
            self.expect("=>")?;
            return self.ret_type();
        }
        if self.is("(") {
            let snap = self.snap();
            if self.params(false).is_ok() && self.is("=>") {
                self.bump();
                return self.ret_type();
            }
            self.restore(snap);
        }
        self.union_ty()?;
        if cond && self.is("extends") && !self.tok.nl {
            self.bump();
            self.ty_no_cond()?;
            self.expect("?")?;
            self.ty()?;
            self.expect(":")?;
            self.ty()?;
        }
        Ok(())
    }

    /// A return type: a type or a type predicate (`x is T`, `asserts x`).
    fn ret_type(&mut self) -> R<()> {
        if self.is("asserts") {
            let p = self.peek();
            if p.k == K::Name && !p.nl {
                self.bump();
                self.bump();
                if self.eat("is") {
                    self.ty()?;
                }
                return Ok(());
            }
        }
        if self.tok.k == K::Name {
            let p = self.peek();
            if self.tis(p, "is") && !p.nl {
                self.bump();
                self.bump();
                return self.ty();
            }
        }
        self.ty()
    }

    fn union_ty(&mut self) -> R<()> {
        self.eat("|");
        self.inter_ty()?;
        while self.eat("|") {
            self.inter_ty()?;
        }
        Ok(())
    }

    fn inter_ty(&mut self) -> R<()> {
        self.eat("&");
        self.op_ty()?;
        while self.eat("&") {
            self.op_ty()?;
        }
        Ok(())
    }

    fn type_can_start(&self, t: Tok) -> bool {
        match t.k {
            K::Name | K::Str | K::Num | K::Tpl | K::TplHead => true,
            K::Punct => matches!(self.text(t), "(" | "[" | "{" | "<" | "-"),
            _ => false,
        }
    }

    fn op_ty(&mut self) -> R<()> {
        if self.tok.k == K::Name {
            match self.cur() {
                "keyof" | "unique" | "readonly" => {
                    let p = self.peek();
                    if self.type_can_start(p) {
                        self.bump();
                        return self.op_ty();
                    }
                }
                "infer" => {
                    let p = self.peek();
                    if p.k == K::Name {
                        self.bump();
                        self.bump();
                        if self.is("extends") {
                            if self.no_cond {
                                self.bump();
                                return self.ty_no_cond();
                            }
                            let snap = self.snap();
                            self.bump();
                            if self.ty_no_cond().is_ok() && !self.is("?") {
                                return Ok(());
                            }
                            self.restore(snap);
                        }
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        self.postfix_ty()
    }

    fn postfix_ty(&mut self) -> R<()> {
        self.primary_ty()?;
        while self.is("[") && !self.tok.nl {
            self.bump();
            if !self.eat("]") {
                self.ty()?;
                self.expect("]")?;
            }
        }
        Ok(())
    }

    fn entity(&mut self) -> R<()> {
        if self.tok.k != K::Name {
            return self.unexpected();
        }
        self.bump();
        while self.is(".") {
            self.bump();
            if !matches!(self.tok.k, K::Name | K::Private) {
                return self.unexpected();
            }
            self.bump();
        }
        Ok(())
    }

    fn import_ty(&mut self) -> R<()> {
        self.bump(); // import
        self.expect("(")?;
        self.ty()?;
        if self.eat(",") && !self.is(")") {
            self.object_lit()?;
            self.eat(",");
        }
        self.expect(")")?;
        while self.eat(".") {
            if self.tok.k != K::Name {
                return self.unexpected();
            }
            self.bump();
        }
        if self.is("<") && !self.tok.nl {
            self.type_args()?;
        }
        Ok(())
    }

    fn primary_ty(&mut self) -> R<()> {
        match self.tok.k {
            K::Str | K::Num => {
                self.bump();
                Ok(())
            }
            K::Tpl | K::TplHead => self.template(true),
            K::Name => {
                match self.cur() {
                    "typeof" => {
                        self.bump();
                        if self.is("import") {
                            return self.import_ty();
                        }
                        self.entity()?;
                    }
                    "import" => return self.import_ty(),
                    _ => self.entity()?,
                }
                if self.is("<") && !self.tok.nl {
                    self.type_args()?;
                }
                Ok(())
            }
            K::Punct => match self.cur() {
                "(" => {
                    self.bump();
                    self.ty()?;
                    self.expect(")")
                }
                "[" => self.tuple_ty(),
                "{" => self.object_ty(),
                "-" => {
                    self.bump();
                    if self.tok.k != K::Num {
                        return self.unexpected();
                    }
                    self.bump();
                    Ok(())
                }
                "*" => {
                    self.bump();
                    Ok(())
                }
                _ => self.unexpected(),
            },
            _ => self.unexpected(),
        }
    }

    fn tuple_ty(&mut self) -> R<()> {
        self.bump(); // [
        while !self.is("]") {
            self.eat("...");
            if self.tok.k == K::Name {
                let (p1, p2) = self.peek2();
                if self.tis(p1, ":") || (self.tis(p1, "?") && self.tis(p2, ":")) {
                    self.bump();
                    self.eat("?");
                    self.bump();
                }
            }
            self.ty()?;
            self.eat("?");
            if !self.eat(",") {
                break;
            }
        }
        self.expect("]")
    }

    fn object_ty(&mut self) -> R<()> {
        self.expect("{")?;
        while !self.is("}") {
            if matches!(self.tok.k, K::Eof | K::Bad) {
                return self.unexpected();
            }
            self.ty_member()?;
            if !(self.eat(";") || self.eat(",")) && !self.is("}") && !self.tok.nl {
                return self.unexpected();
            }
        }
        self.bump();
        Ok(())
    }

    fn sig_rest(&mut self) -> R<()> {
        if self.is("<") {
            self.type_params()?;
        }
        self.params(false)?;
        if self.eat(":") {
            self.ret_type()?;
        }
        Ok(())
    }

    fn ty_member(&mut self) -> R<()> {
        if self.is("+") || self.is("-") {
            self.bump();
        }
        if self.is("readonly") {
            let p = self.peek();
            if !matches!(self.text(p), "(" | ":" | "?" | "<" | "," | ";" | "}") {
                self.bump();
            }
        }
        if self.is("(") || self.is("<") {
            return self.sig_rest();
        }
        if self.is("new") {
            let p = self.peek();
            if self.tis(p, "(") || self.tis(p, "<") {
                self.bump();
                return self.sig_rest();
            }
        }
        if self.is("get") || self.is("set") {
            let p = self.peek();
            if matches!(p.k, K::Name | K::Str | K::Num | K::Private) || self.tis(p, "[") {
                self.bump();
            }
        }
        if self.is("[") {
            let (p1, p2) = self.peek2();
            if p1.k == K::Name && (self.tis(p2, ":") || self.tis(p2, "in")) {
                let mapped = self.tis(p2, "in");
                self.bump();
                self.bump();
                self.bump();
                self.ty()?;
                if mapped && self.eat("as") {
                    self.ty()?;
                }
                self.expect("]")?;
                if self.is("+") || self.is("-") {
                    self.bump();
                }
                self.eat("?");
                if self.eat(":") {
                    self.ty()?;
                }
                return Ok(());
            }
        }
        self.property_name()?;
        self.eat("?");
        if self.is("(") || self.is("<") {
            return self.sig_rest();
        }
        if self.eat(":") {
            self.ty()?;
        }
        Ok(())
    }

    fn type_params(&mut self) -> R<()> {
        self.expect("<")?;
        while !self.is(">") {
            while matches!(self.cur(), "const" | "in" | "out") && self.peek().k == K::Name {
                self.bump();
            }
            if self.tok.k != K::Name {
                return self.unexpected();
            }
            self.bump();
            if self.eat("extends") {
                self.ty()?;
            }
            if self.eat("=") {
                self.ty()?;
            }
            if !self.eat(",") {
                break;
            }
        }
        self.expect(">")
    }

    fn type_args(&mut self) -> R<()> {
        self.expect("<")?;
        loop {
            self.ty()?;
            if !self.eat(",") || self.is(">") {
                break;
            }
        }
        self.expect(">")
    }

    // -----------------------------------------------------------------------
    // TypeScript declarations
    // -----------------------------------------------------------------------

    fn type_alias(&mut self, s: usize) -> R<bool> {
        self.bump(); // type
        self.bump(); // name
        if self.is("<") {
            self.type_params()?;
        }
        self.expect("=")?;
        self.ty()?;
        self.semi()?;
        self.blank_stmt(s, self.prev_end);
        Ok(false)
    }

    fn interface(&mut self, s: usize) -> R<bool> {
        self.bump(); // interface
        if self.tok.k != K::Name {
            return self.unexpected();
        }
        self.bump();
        if self.is("<") {
            self.type_params()?;
        }
        if self.eat("extends") {
            loop {
                self.postfix_ty()?;
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.object_ty()?;
        self.blank_stmt(s, self.prev_end);
        Ok(false)
    }

    fn declare(&mut self, s: usize) -> R<bool> {
        let saved = self.edits.len();
        self.ambient += 1;
        self.bump(); // declare
        let r = if self.is("global") {
            self.bump();
            self.block().map(drop)
        } else {
            self.statement().map(drop)
        };
        self.ambient -= 1;
        r?;
        self.edits.truncate(saved);
        self.blank_stmt(s, self.prev_end);
        Ok(false)
    }

    fn enum_decl(&mut self, s: usize, exported: bool) -> R<bool> {
        self.eat("const");
        self.expect("enum")?;
        let name = self.tok;
        if name.k != K::Name {
            return self.unexpected();
        }
        self.bump();
        self.expect("{")?;
        let head_end = self.prev_end;
        // (name token, initializer span, end incl. the comma)
        let mut members: Vec<EnumMember> = Vec::new();
        while !self.is("}") {
            let m = self.tok;
            if !matches!(m.k, K::Name | K::Str) {
                return self.unexpected();
            }
            self.bump();
            let mut init = None;
            if self.eat("=") {
                let a = self.tok.start;
                self.assign()?;
                init = Some((a, self.prev_end));
            }
            let mut end = self.prev_end;
            if self.eat(",") {
                end = self.prev_end;
            } else if !self.is("}") {
                return self.unexpected();
            }
            members.push((m, init, end));
        }
        let close = self.tok;
        self.bump();
        if self.ambient > 0 {
            return Ok(false);
        }
        let n = self.text(name);
        let decl = if self.declare_name(n) {
            String::new()
        } else if exported && self.ns.is_empty() {
            format!("export var {n}; ")
        } else {
            format!("var {n}; ")
        };
        self.replace(s, head_end, format!("{decl}(function ({n}) {{ var __kt_v;"));
        for (i, &(m, init, end)) in members.iter().enumerate() {
            let mt = self.text(m);
            let key = if m.k == K::Str {
                mt.to_string()
            } else {
                format!("\"{mt}\"")
            };
            let local = if m.k == K::Name && !is_reserved(mt) {
                format!(" var {mt} = __kt_v;")
            } else {
                String::new()
            };
            let tail = format!(
                ";{local} {n}[{key}] = __kt_v; if (typeof __kt_v !== \"string\") {n}[__kt_v] = {key};"
            );
            match init {
                Some((a, b)) => {
                    self.replace(m.start, a, "__kt_v = (".to_string());
                    self.replace(b, end, format!("){tail}"));
                }
                None => {
                    let v = if i == 0 { "0" } else { "__kt_v + 1" };
                    self.replace(m.start, end, format!("__kt_v = {v}{tail}"));
                }
            }
        }
        let closing = self.closing(n, exported);
        self.replace(close.start, close.end, closing);
        Ok(true)
    }

    /// The end of a namespace / enum IIFE for `n`: it fills the existing
    /// object (declaration merging) or a new one — a property of the
    /// enclosing namespace when exported from one.
    fn closing(&self, n: &str, exported: bool) -> String {
        match self.ns.last() {
            Some(q) if exported => format!("}})({n} = {q}.{n} || ({q}.{n} = {{}}));"),
            _ => format!("}})({n} || ({n} = {{}}));"),
        }
    }

    fn namespace(&mut self, s: usize, exported: bool) -> R<bool> {
        let saved = self.edits.len();
        self.bump(); // namespace / module
        if self.tok.k == K::Str {
            // `declare module "m" { … }` (only meaningful as a declaration).
            self.bump();
            self.ambient += 1;
            let r = if self.is("{") {
                self.block()
            } else {
                self.semi()
            };
            self.ambient -= 1;
            r?;
            self.edits.truncate(saved);
            self.blank_stmt(s, self.prev_end);
            return Ok(false);
        }
        let mut names = Vec::new();
        loop {
            if self.tok.k != K::Name {
                return self.unexpected();
            }
            names.push(self.text(self.tok));
            self.bump();
            if !self.eat(".") {
                break;
            }
        }
        if self.ambient > 0 && !self.is("{") {
            self.semi()?;
            return Ok(false);
        }
        let open_end = self.tok.end;
        self.expect("{")?;
        let depth = self.ns.len();
        // Exports inside go to the innermost name.
        let inner = names.last().copied().unwrap_or_default();
        self.ns.push(inner.to_string());
        self.push_scope();
        let mut runtime = false;
        let walked = (|| {
            while !self.is("}") {
                if matches!(self.tok.k, K::Eof | K::Bad) {
                    return self.unexpected();
                }
                runtime |= self.statement()?;
            }
            Ok(())
        })();
        self.ns.truncate(depth);
        walked?;
        self.pop_scope();
        let close = self.tok;
        self.bump();
        if !runtime || self.ambient > 0 {
            self.edits.truncate(saved);
            self.blank_stmt(s, self.prev_end);
            return Ok(false);
        }
        // `namespace A.B.C {` → nested IIFEs, each filling a property of
        // its parent.
        let mut head = String::new();
        let mut tail = String::new();
        let merged = self.declare_name(names[0]);
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                head.push_str(&format!("let {n}; "));
            } else if merged {
                // Merging with a function, class, enum or namespace declared
                // before: the binding exists.
            } else if exported && self.ns.is_empty() {
                head.push_str(&format!("export var {n}; "));
            } else {
                head.push_str(&format!("var {n}; "));
            }
            head.push_str(&format!("(function ({n}) {{ "));
        }
        for (i, n) in names.iter().enumerate().rev() {
            if i > 0 {
                let q = names[i - 1];
                tail.push_str(&format!("}})({n} = {q}.{n} || ({q}.{n} = {{}})); "));
            } else {
                tail.push_str(&self.closing(n, exported));
            }
        }
        self.replace(s, open_end, head);
        self.replace(close.start, close.end, tail);
        Ok(true)
    }

    fn import_attrs(&mut self) -> R<()> {
        if (self.is("with") || self.is("assert")) && !self.tok.nl {
            self.bump();
            self.object_lit()?;
        }
        Ok(())
    }

    /// Whether the current `type` begins a type-only import/export specifier.
    fn type_specifier(&mut self) -> bool {
        if !self.is("type") {
            return false;
        }
        let (p1, p2) = self.peek2();
        if !matches!(p1.k, K::Name | K::Str) {
            return false;
        }
        if self.tis(p1, "as") {
            return self.tis(p2, "as") || self.tis(p2, ",") || self.tis(p2, "}");
        }
        true
    }

    /// `{ a, type B, c as d }`, erasing the type-only specifiers.
    fn specifiers(&mut self) -> R<()> {
        self.expect("{")?;
        while !self.is("}") {
            let a = self.tok.start;
            let type_only = self.type_specifier();
            if type_only {
                self.bump();
            }
            if !matches!(self.tok.k, K::Name | K::Str) {
                return self.unexpected();
            }
            self.bump();
            if self.eat("as") {
                if !matches!(self.tok.k, K::Name | K::Str) {
                    return self.unexpected();
                }
                self.bump();
            }
            let more = self.eat(",");
            if type_only {
                self.blank(a, self.prev_end);
            }
            if !more {
                break;
            }
        }
        self.expect("}")
    }

    fn import_decl(&mut self, s: usize) -> R<bool> {
        self.bump(); // import
        let p = self.peek();
        if self.is("type")
            && ((p.k == K::Name && !self.tis(p, "from")) || self.tis(p, "{") || self.tis(p, "*"))
        {
            self.bump();
            if self.tok.k == K::Name && self.peek_is("=") {
                self.bump();
                self.bump();
                self.assign()?;
                self.semi()?;
            } else {
                self.import_clause()?;
            }
            self.blank_stmt(s, self.prev_end);
            return Ok(false);
        }
        if self.tok.k == K::Name && self.tis(p, "=") {
            self.bump();
            self.bump();
            if self.is("require") && self.peek_is("(") {
                self.replace(s, s + "import".len(), "const".to_string());
                self.bump();
                self.args()?;
                self.semi()?;
                return Ok(true);
            }
            if self.ambient > 0 {
                self.entity()?;
                self.semi()?;
                return Ok(false);
            }
            return self.fail(
                s,
                "`import x = N.y` aliases are not supported; use `const x = N.y`",
            );
        }
        if self.tok.k == K::Str {
            self.bump();
            self.import_attrs()?;
            self.semi()?;
            return Ok(true);
        }
        self.import_clause()?;
        Ok(true)
    }

    fn import_clause(&mut self) -> R<()> {
        let mut need_more = true;
        if self.tok.k == K::Name {
            self.bump();
            need_more = self.eat(",");
        }
        if need_more {
            if self.eat("*") {
                self.expect("as")?;
                self.bump();
            } else if self.is("{") {
                self.specifiers()?;
            }
        }
        self.expect("from")?;
        if self.tok.k != K::Str {
            return self.unexpected();
        }
        self.bump();
        self.import_attrs()?;
        self.semi()
    }

    /// `export { … } [from "m"]` / `export * [as x] from "m"`.
    fn export_clause(&mut self) -> R<()> {
        if self.eat("*") {
            if self.eat("as") {
                if !matches!(self.tok.k, K::Name | K::Str) {
                    return self.unexpected();
                }
                self.bump();
            }
            self.expect("from")?;
        } else {
            self.specifiers()?;
            if !self.eat("from") {
                return self.semi();
            }
        }
        if self.tok.k != K::Str {
            return self.unexpected();
        }
        self.bump();
        self.import_attrs()?;
        self.semi()
    }

    fn export_decl(&mut self, s: usize) -> R<bool> {
        let kw_end = self.tok.end;
        self.bump(); // export
        let p = self.peek();
        if self.is("type") && (self.tis(p, "{") || self.tis(p, "*")) {
            self.bump();
            self.export_clause()?;
            self.blank_stmt(s, self.prev_end);
            return Ok(false);
        }
        if self.is("type") && p.k == K::Name && !p.nl {
            return self.type_alias(s);
        }
        if self.is("interface") {
            return self.interface(s);
        }
        if self.is("declare") {
            return self.declare(s);
        }
        if self.is("enum") || (self.is("const") && self.tis(p, "enum")) {
            return self.enum_decl(s, true);
        }
        if (self.is("namespace") || self.is("module")) && !p.nl && matches!(p.k, K::Name | K::Str) {
            return self.namespace(s, true);
        }
        if self.is("as") && self.tis(p, "namespace") {
            self.bump();
            self.bump();
            self.bump();
            self.semi()?;
            self.blank_stmt(s, self.prev_end);
            return Ok(false);
        }
        if self.is("import") {
            if self.ambient > 0 {
                self.bump();
                self.bump();
                self.expect("=")?;
                self.assign()?;
                self.semi()?;
                return Ok(false);
            }
            return self.fail(s, "`export import` aliases are not supported");
        }
        if self.is("=") {
            if self.ambient > 0 {
                self.bump();
                self.assign()?;
                self.semi()?;
                return Ok(false);
            }
            if !self.ns.is_empty() {
                return self.fail(s, "`export =` is not allowed in a namespace");
            }
            self.replace(s, self.tok.end, "module.exports =".to_string());
            self.bump();
            self.assign()?;
            self.semi()?;
            return Ok(true);
        }
        if !self.ns.is_empty() && self.ambient == 0 {
            return self.ns_export(s, kw_end);
        }
        if self.eat("default") {
            if self.is("interface") {
                return self.interface(s);
            }
            if self.is("abstract") && self.peek_is("class") {
                self.blank(self.tok.start, self.tok.end);
                self.bump();
            }
            if self.is("@") {
                self.decorators()?;
            }
            if self.is("class") {
                self.class()?;
                return Ok(true);
            }
            if self.is("function") || (self.is("async") && self.peek_is("function")) {
                return self.function(s, true);
            }
            self.assign()?;
            self.semi()?;
            return Ok(true);
        }
        if self.is("{") || self.is("*") {
            self.export_clause()?;
            return Ok(true);
        }
        if self.is("function") || (self.is("async") && self.tis(p, "function")) {
            return self.function(s, true);
        }
        if self.is("abstract") && self.tis(p, "class") {
            self.blank(self.tok.start, self.tok.end);
            self.bump();
        }
        if self.is("@") {
            self.decorators()?;
        }
        self.statement()
    }

    /// `export …` inside a runtime namespace: the declaration stays (without
    /// `export`) and its names become properties of the namespace object.
    fn ns_export(&mut self, s: usize, kw_end: usize) -> R<bool> {
        let q = self.ns.last().cloned().unwrap_or_default();
        let p = self.peek();
        if self.is("let") || self.is("var") {
            return self.fail(
                s,
                "exported `let`/`var` in a namespace is not supported; use `const` or a function",
            );
        }
        let names: Vec<(usize, usize)> = if self.is("const") {
            self.blank(s, kw_end);
            self.bump();
            let list = self.var_list()?;
            self.semi()?;
            let mut out = Vec::new();
            for n in list {
                match n {
                    Some(span) => out.push(span),
                    None => {
                        return self
                            .fail(s, "exported destructuring in a namespace is not supported");
                    }
                }
            }
            out
        } else if self.is("function") || (self.is("async") && self.tis(p, "function")) {
            self.blank(s, kw_end);
            let st = self.tok.start;
            if !self.function(st, true)? {
                return Ok(false);
            }
            self.last_name.into_iter().collect()
        } else if self.is("class") || (self.is("abstract") && self.tis(p, "class")) || self.is("@")
        {
            self.blank(s, kw_end);
            if self.is("@") {
                self.decorators()?;
            }
            if self.is("abstract") {
                self.blank(self.tok.start, self.tok.end);
                self.bump();
            }
            self.class()?;
            self.declare_last();
            self.last_name.into_iter().collect()
        } else {
            return self.fail(s, "this kind of export is not supported in a namespace");
        };
        let mut text = String::from(";");
        for (a, b) in names {
            let n = &self.src[a..b];
            text.push_str(&format!(" {q}.{n} = {n};"));
        }
        let end = self.prev_end;
        self.replace(end, end, text);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::strip_types;
    use alloc::string::String;

    fn strip(s: &str) -> String {
        match strip_types(s) {
            Ok(o) => o,
            Err(e) => panic!("{e} in {s:?}"),
        }
    }

    #[test]
    fn erases_annotations_in_place() {
        let src = "let x: number = 1;\nfunction f(a: string, b?: T<U>): void {}\n";
        let out = strip(src);
        assert_eq!(out.len(), src.len());
        assert_eq!(
            out,
            "let x         = 1;\nfunction f(a        , b       )       {}\n"
        );
    }

    #[test]
    fn generics_vs_comparisons() {
        assert_eq!(strip("f<T>(x); a < b > c;"), "f   (x); a < b > c;");
        assert_eq!(strip("if (a < b) c(d > e);"), "if (a < b) c(d > e);");
        assert_eq!(strip("x = a < b && c > (d);"), "x = a < b && c > (d);");
        assert_eq!(strip("y = m<Map<K, V>>();"), "y = m           ();");
        assert_eq!(
            strip("z = a >>= 1, b >>> 2 >= c;"),
            "z = a >>= 1, b >>> 2 >= c;"
        );
    }

    #[test]
    fn statements_become_empty() {
        assert_eq!(strip("a\ninterface I {}\n(b)"), "a\n;             \n(b)");
        assert_eq!(strip("type T = 1;"), ";          ");
    }

    #[test]
    fn regex_and_division() {
        assert_eq!(strip("x = a! / 2 / b;"), "x = a  / 2 / b;");
        assert_eq!(
            strip("x = /a/g.test(s as string);"),
            "x = /a/g.test(s          );"
        );
        assert_eq!(
            strip("`a${b as T}c${`d${e!}`}`"),
            "`a${b     }c${`d${e }`}`"
        );
    }

    #[test]
    fn multiline_arrow_return_type_keeps_the_arrow_on_its_line() {
        let out = strip("f = (a: A): B<\n  C\n> => a;");
        assert_eq!(out, "f = (a   )=>   \n   \n     a;");
    }

    #[test]
    fn namespace_merging_with_function() {
        let out = strip("function f() {}\nnamespace f { export const x = 1; }");
        assert!(out.contains("\n(function (f) {"), "{out}");
    }

    #[test]
    fn enums_and_param_props() {
        let out = strip("enum E { A, B = A + 2 }");
        assert!(out.starts_with("var E; (function (E) {"), "{out}");
        let out = strip("class C { constructor(private x: number) {} }");
        assert!(out.contains("{;this.x = x;}"), "{out}");
    }
}
