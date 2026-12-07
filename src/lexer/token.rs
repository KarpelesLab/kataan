//! Token kinds, keywords, and the [`Token`] type produced by the [`Lexer`].
//!
//! [`Lexer`]: super::Lexer

use crate::common::Span;

/// A single lexical token: its [`TokenKind`], the source [`Span`] it covers,
/// and whether a line terminator preceded it (the signal Automatic Semicolon
/// Insertion needs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    /// What kind of token this is.
    pub kind: TokenKind,
    /// The byte range in the source this token covers.
    pub span: Span,
    /// Whether at least one line terminator (or a block comment containing
    /// one) appeared in the trivia immediately before this token.
    pub newline_before: bool,
    /// Whether this token's source text contains a Unicode escape sequence
    /// (`\uXXXX` / `\u{…}`). Only meaningful for [`TokenKind::Identifier`] and
    /// [`TokenKind::PrivateName`]: an identifier that contains an escape is
    /// never a reserved word (so `if` is the identifier `if`, not the
    /// keyword), and its name must be cooked from the raw text before use.
    pub had_escape: bool,
}

impl Token {
    /// The raw source text of this token, as **WTF-8 bytes** — program text may
    /// hold lone surrogates (from `eval` of a surrogate-bearing string), so the
    /// byte form is the lossless one.
    #[inline]
    #[must_use]
    pub fn text<'s>(&self, source: &'s [u8]) -> &'s [u8] {
        self.span.slice_bytes(source)
    }

    /// The raw source text of this token as `&str` — for the token kinds that
    /// provably cannot contain a surrogate (identifiers, numbers, keywords: a
    /// surrogate code point is not an `IdentifierPart` and not a digit). Falls
    /// back to the empty string on the impossible non-UTF-8 case rather than
    /// panicking.
    #[inline]
    #[must_use]
    pub fn ascii_text<'s>(&self, source: &'s [u8]) -> &'s str {
        crate::wtf8::as_str(self.text(source)).unwrap_or("")
    }
}

/// The lexical category of a [`Token`].
///
/// Literal tokens ([`Number`](Self::Number), [`String`](Self::String),
/// [`Regex`](Self::Regex), the template parts, …) carry no decoded value: the
/// value is recovered from the token's source [`Span`] by the parser. This
/// keeps `TokenKind` a cheap `Copy` enum and defers cooking strings/numbers to
/// the stage that needs them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TokenKind {
    // --- end of input ---
    /// End of the source text.
    Eof,

    // --- names & literals ---
    /// An identifier or a contextual keyword used as a name.
    Identifier,
    /// A reserved word; the specific keyword is carried inline.
    Keyword(Keyword),
    /// A private class member name, e.g. `#count`.
    PrivateName,
    /// A numeric literal (decimal, hex/octal/binary, float, exponent).
    Number,
    /// A `BigInt` literal (a numeric literal with the `n` suffix).
    BigInt,
    /// A string literal (single- or double-quoted), escapes not yet decoded.
    String,
    /// A regular-expression literal `/pattern/flags`.
    Regex,
    /// A template with no substitutions: `` `text` ``.
    NoSubstitutionTemplate,
    /// The head of a template up to the first `${`: `` `text${ ``.
    TemplateHead,
    /// A template part between two substitutions: `` }text${ ``.
    TemplateMiddle,
    /// The tail of a template after the last substitution: `` }text` ``.
    TemplateTail,

    // --- brackets ---
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,

    // --- punctuation ---
    /// `;`
    Semicolon,
    /// `,`
    Comma,
    /// `.`
    Dot,
    /// `...`
    DotDotDot,
    /// `:`
    Colon,
    /// `?`
    Question,
    /// `?.`
    QuestionDot,
    /// `??`
    QuestionQuestion,
    /// `=>`
    Arrow,
    /// `@` — introduces a decorator (`@dec class …`, `@dec method() {}`).
    At,

    // --- operators ---
    /// `<`
    Lt,
    /// `>`
    Gt,
    /// `<=`
    LtEq,
    /// `>=`
    GtEq,
    /// `==`
    EqEq,
    /// `!=`
    BangEq,
    /// `===`
    EqEqEq,
    /// `!==`
    BangEqEq,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `**`
    StarStar,
    /// `++`
    PlusPlus,
    /// `--`
    MinusMinus,
    /// `<<`
    Shl,
    /// `>>`
    Shr,
    /// `>>>`
    Ushr,
    /// `&`
    Amp,
    /// `|`
    Pipe,
    /// `^`
    Caret,
    /// `!`
    Bang,
    /// `~`
    Tilde,
    /// `&&`
    AmpAmp,
    /// `||`
    PipePipe,

    // --- assignment ---
    /// `=`
    Eq,
    /// `+=`
    PlusEq,
    /// `-=`
    MinusEq,
    /// `*=`
    StarEq,
    /// `/=`
    SlashEq,
    /// `%=`
    PercentEq,
    /// `**=`
    StarStarEq,
    /// `<<=`
    ShlEq,
    /// `>>=`
    ShrEq,
    /// `>>>=`
    UshrEq,
    /// `&=`
    AmpEq,
    /// `|=`
    PipeEq,
    /// `^=`
    CaretEq,
    /// `&&=`
    AmpAmpEq,
    /// `||=`
    PipePipeEq,
    /// `??=`
    QuestionQuestionEq,
}

impl TokenKind {
    /// Whether this token is a template part that introduces or continues a
    /// substitution context (`` `…${ `` or `` }…${ ``).
    #[must_use]
    pub fn is_template_open(self) -> bool {
        matches!(self, TokenKind::TemplateHead | TokenKind::TemplateMiddle)
    }
}

/// The ECMAScript reserved words and contextual keywords the lexer recognizes.
///
/// This includes the always-reserved words, the strict-mode-reserved words,
/// and the common contextual keywords (`async`, `await`, `let`, `of`,
/// `yield`, `static`, `get`, `set`, …). Whether a contextual keyword acts as a
/// keyword or an identifier in a given position is the parser's job; the lexer
/// classifies the spelling and lets the parser decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[allow(missing_docs)] // each variant is its own keyword; the name is the doc
pub enum Keyword {
    // Always reserved.
    Await,
    Break,
    Case,
    Catch,
    Class,
    Const,
    Continue,
    Debugger,
    Default,
    Delete,
    Do,
    Else,
    Enum,
    Export,
    Extends,
    False,
    Finally,
    For,
    Function,
    If,
    Import,
    In,
    Instanceof,
    New,
    Null,
    Return,
    Super,
    Switch,
    This,
    Throw,
    True,
    Try,
    Typeof,
    Var,
    Void,
    While,
    With,
    // Strict-mode reserved.
    Implements,
    Interface,
    Let,
    Package,
    Private,
    Protected,
    Public,
    Static,
    Yield,
    // Common contextual keywords.
    As,
    Async,
    From,
    Get,
    Of,
    Set,
    Target,
    Accessor,
}

impl Keyword {
    /// Maps a spelling to a [`Keyword`], or `None` if it is an ordinary
    /// identifier. (Not `FromStr`: a non-keyword is `None`, not an error.)
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Keyword> {
        Self::from_bytes(s.as_bytes())
    }

    /// [`Keyword::from_str`] of a spelling given as (UTF-8) bytes.
    #[must_use]
    pub fn from_bytes(s: &[u8]) -> Option<Keyword> {
        use Keyword::*;
        Some(match s {
            b"await" => Await,
            b"break" => Break,
            b"case" => Case,
            b"catch" => Catch,
            b"class" => Class,
            b"const" => Const,
            b"continue" => Continue,
            b"debugger" => Debugger,
            b"default" => Default,
            b"delete" => Delete,
            b"do" => Do,
            b"else" => Else,
            b"enum" => Enum,
            b"export" => Export,
            b"extends" => Extends,
            b"false" => False,
            b"finally" => Finally,
            b"for" => For,
            b"function" => Function,
            b"if" => If,
            b"import" => Import,
            b"in" => In,
            b"instanceof" => Instanceof,
            b"new" => New,
            b"null" => Null,
            b"return" => Return,
            b"super" => Super,
            b"switch" => Switch,
            b"this" => This,
            b"throw" => Throw,
            b"true" => True,
            b"try" => Try,
            b"typeof" => Typeof,
            b"var" => Var,
            b"void" => Void,
            b"while" => While,
            b"with" => With,
            b"implements" => Implements,
            b"interface" => Interface,
            b"let" => Let,
            b"package" => Package,
            b"private" => Private,
            b"protected" => Protected,
            b"public" => Public,
            b"static" => Static,
            b"yield" => Yield,
            b"as" => As,
            b"async" => Async,
            b"from" => From,
            b"get" => Get,
            b"of" => Of,
            b"set" => Set,
            b"target" => Target,
            b"accessor" => Accessor,
            _ => return None,
        })
    }

    /// The canonical spelling of this keyword.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        use Keyword::*;
        match self {
            Await => "await",
            Break => "break",
            Case => "case",
            Catch => "catch",
            Class => "class",
            Const => "const",
            Continue => "continue",
            Debugger => "debugger",
            Default => "default",
            Delete => "delete",
            Do => "do",
            Else => "else",
            Enum => "enum",
            Export => "export",
            Extends => "extends",
            False => "false",
            Finally => "finally",
            For => "for",
            Function => "function",
            If => "if",
            Import => "import",
            In => "in",
            Instanceof => "instanceof",
            New => "new",
            Null => "null",
            Return => "return",
            Super => "super",
            Switch => "switch",
            This => "this",
            Throw => "throw",
            True => "true",
            Try => "try",
            Typeof => "typeof",
            Var => "var",
            Void => "void",
            While => "while",
            With => "with",
            Implements => "implements",
            Interface => "interface",
            Let => "let",
            Package => "package",
            Private => "private",
            Protected => "protected",
            Public => "public",
            Static => "static",
            Yield => "yield",
            As => "as",
            Async => "async",
            From => "from",
            Get => "get",
            Of => "of",
            Set => "set",
            Target => "target",
            Accessor => "accessor",
        }
    }

    /// Whether this is a *contextual* keyword — one that is only reserved in
    /// certain positions and is otherwise usable as an ordinary identifier
    /// (e.g. `async`, `of`, `get`, `from`). The always-reserved words and the
    /// strict-mode reserved words return `false`.
    #[must_use]
    pub fn is_contextual(self) -> bool {
        use Keyword::*;
        matches!(self, As | Async | From | Get | Of | Set | Target | Accessor)
    }

    /// Whether, when this keyword is the previous significant token, a
    /// following `/` should be read as the start of a regex literal rather
    /// than division. Keywords that can end an expression (`this`, `super`,
    /// `true`, `false`, `null`) are followed by division; keywords that
    /// introduce an expression (`return`, `typeof`, `case`, `in`, …) are
    /// followed by a regex.
    #[must_use]
    pub fn before_expression(self) -> bool {
        use Keyword::*;
        !matches!(self, This | Super | True | False | Null)
    }
}

#[cfg(test)]
mod tests {
    use super::{Keyword, TokenKind};

    #[test]
    fn keyword_roundtrip() {
        for kw in [
            Keyword::Await,
            Keyword::Function,
            Keyword::Yield,
            Keyword::Of,
        ] {
            assert_eq!(Keyword::from_str(kw.as_str()), Some(kw));
        }
        assert_eq!(Keyword::from_str("notakeyword"), None);
        assert_eq!(Keyword::from_str("Function"), None); // case-sensitive
    }

    #[test]
    fn template_open_classification() {
        assert!(TokenKind::TemplateHead.is_template_open());
        assert!(TokenKind::TemplateMiddle.is_template_open());
        assert!(!TokenKind::TemplateTail.is_template_open());
        assert!(!TokenKind::NoSubstitutionTemplate.is_template_open());
    }

    #[test]
    fn regex_after_keyword() {
        assert!(Keyword::Return.before_expression());
        assert!(Keyword::Typeof.before_expression());
        assert!(!Keyword::This.before_expression());
        assert!(!Keyword::True.before_expression());
    }
}
