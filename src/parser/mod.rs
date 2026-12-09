//! The parser: a token stream → an AST.
//!
//! Kataan uses a hand-written recursive-descent parser with a precedence
//! ladder for binary operators (predictable performance, good diagnostics, no
//! parser-generator dependency). It covers the full ECMAScript grammar —
//! expressions, statements and declarations, functions/arrows, destructuring
//! patterns, classes, generators/async, and module `import`/`export` — split
//! across the `stmt`, `function`, `class`, and `module` submodules.
//!
//! The parser pre-tokenizes the whole input via the [`Lexer`], so it walks a
//! `Vec<Token>` with O(1) lookahead. Literal values are decoded by the `cook`
//! submodule.

mod class;
mod cook;
mod function;
mod module;
mod stmt;
mod validate;

#[cfg(test)]
mod tests;

use crate::ast::{
    Argument, ArrayElement, AssignOp, BinaryOp, Expr, Ident, LogicalOp, ObjectMember, PropertyKey,
    TemplateElement, TemplateLiteral, UnaryOp, UpdateOp,
};
use crate::common::Span;
use crate::error::{Error, Result};
use crate::lexer::{Keyword as Kw, Lexer, Token, TokenKind};
use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;

/// [`cook::identifier_name`], for `crate::legacy_reach`.
pub(crate) fn cook_identifier_name(raw: &str) -> alloc::string::String {
    cook::identifier_name(raw)
}

/// The cooked value of a string or template token's raw text (its
/// delimiters — a quote, a backtick, the `}` and `${` of a template part —
/// dropped), `None` when an escape does not decode: for
/// `crate::legacy_reach`, which only asks what words it contains.
pub(crate) fn cook_escapes(raw: &[u8]) -> Option<Vec<u8>> {
    let mut b = raw;
    if let [b'"' | b'\'' | b'`' | b'}', rest @ ..] = b {
        b = rest;
    }
    if let [rest @ .., b'$', b'{'] = b {
        b = rest;
    } else if let [rest @ .., b'"' | b'\'' | b'`'] = b {
        b = rest;
    }
    cook::decode_escapes(b, Span::new(0, 0)).ok()
}

/// Maximum recursive-descent nesting depth, in levels counted at the
/// recursion hubs. Deeply nested source (a long run of unary operators,
/// brackets, parens, or destructuring patterns) drives the parser into native
/// recursion, and an overflow `abort()`s — uncatchable by an embedder. What
/// actually bounds that recursion is native stack: each hub compares the stack
/// pointer with the parser's floor (a share of the headroom
/// [`crate::stack`] reports, see [`PARSE_STACK_SHARE`]), so a parse goes as deep
/// as the thread's stack allows in any build and fails with a recoverable
/// syntax [`Error`] past it. On the CLI's 512 MiB thread that is tens of
/// thousands of nested parens; on an undeclared thread
/// ([`crate::stack::DEFAULT_STACK_BUDGET`]) a few hundred in release.
///
/// This level cap is a backstop on top of that, far above realistic code
/// (node accepts ~1,500-3,000 nested parens): a paren costs three levels, so
/// it allows ~33,000, which bounds the passes over the tree on a huge stack.
const MAX_PARSE_DEPTH: u32 = crate::limits::DEFAULT_MAX_PARSE_DEPTH;

/// The message of the parser's nesting-limit syntax error.
pub(crate) const NESTING_TOO_DEEP: &str = "maximum parser nesting depth exceeded";

/// Of the native stack left when a parser is created, the share (out of 8)
/// the parse itself may use. The passes over the finished tree (validation,
/// compilation, drop) recurse as deep as the parse did, with frames of their
/// own, and run from about the same stack depth; they get the rest.
const PARSE_STACK_SHARE: usize = 4;

/// The native stack charged per link of a chain the parser built
/// iteratively (see [`Parser::chain_links`]), for the passes that recurse
/// down it without a stack check of their own (chiefly `Drop`; the
/// compiler's capture scan iterates along chains, and the validator and the
/// compiler check the stack themselves). Measured on a 2 MiB thread with the
/// default budget, those cost between 120 and 240 bytes a link in release;
/// the passes may use the whole budget, twice the parse's share, so charging
/// about the worst case leaves them a 2x margin. Debug builds have far larger
/// frames.
#[cfg(debug_assertions)]
const CHAIN_LINK_STACK: usize = 1024;
#[cfg(not(debug_assertions))]
const CHAIN_LINK_STACK: usize = 256;

/// The lowest stack address a parser created here may recurse to.
fn parse_stack_floor() -> usize {
    let sp = crate::stack::current_sp();
    sp.saturating_sub(crate::stack::remaining() / 8 * PARSE_STACK_SHARE)
}

/// What [`Parser::chain_start`] saves: the enclosing subtree's low-water mark.
#[derive(Clone, Copy)]
struct ChainMark {
    saved_low: usize,
}

/// A recursive-descent parser over a borrowed source string.
pub struct Parser<'src> {
    /// The program text, as **WTF-8 bytes**. `eval`/`Function` may be handed a JS
    /// string containing lone surrogates, which `str` cannot hold; keeping the
    /// raw bytes lets a literal's value (notably a regex literal's `source`)
    /// round-trip them instead of being folded to U+FFFD at the boundary.
    source: &'src [u8],
    /// The program text as `str` when it is UTF-8 (no lone surrogate): an
    /// identifier's text is sliced from it without checking it again.
    source_str: Option<&'src str>,
    tokens: Vec<Token>,
    /// For each `(` token, in order, its index and the index of its matching
    /// `)` (`u32::MAX` if none), built the first time an arrow-head lookahead scans far (see
    /// `paren_arrow_at`): rescanning every nested parenthesis to its end was
    /// quadratic in the nesting depth.
    paren_close: core::cell::OnceCell<Vec<(u32, u32)>>,
    /// Index of the current token in `tokens`. Never advances past the final
    /// [`TokenKind::Eof`].
    pos: usize,
    /// When set, the `in` keyword is not treated as a relational operator
    /// (used inside `for`-loop headers, in a later increment).
    no_in: bool,
    /// Whether the cursor is inside a generator body (enables `yield`).
    in_generator: bool,
    /// Whether the cursor is inside an async body (enables `await`).
    in_async: bool,
    /// Span of the most recently parsed *parenthesized* primary expression whose
    /// stripped value is an object or array literal — e.g. `({})` / `([a])`. The
    /// parentheses are not retained in the AST, but a `ParenthesizedExpression`
    /// wrapping an `ObjectLiteral`/`ArrayLiteral` is **not** a valid assignment
    /// target (only the bare cover `{ … } = …` reinterprets as a pattern), so the
    /// assignment parser consults this (matching on span) to reject `({}) = 1`.
    /// Cleared at the start of every primary parse so it is never stale.
    paren_obj_arr_span: Option<Span>,
    /// Span of the expression most recently produced by a *parenthesized*
    /// primary (`( expr )`), i.e. the stripped inner expression's span. The AST
    /// drops the parens, but `IsIdentifierRef` of a
    /// `CoverParenthesizedExpression` is false, so the assignment parser consults
    /// this (matching on span) to suppress NamedEvaluation for `(fn) = function(){}`.
    /// Cleared at the start of every primary parse so it is never stale.
    paren_expr_span: Option<Span>,
    /// Spans of every *parenthesized* expression whose stripped inner node is an
    /// object/array literal or an assignment — the three shapes whose
    /// `AssignmentTargetType` is `invalid` once the parens are dropped from the
    /// AST. A `DestructuringAssignmentTarget` nested in a pattern must be either
    /// a refinable object/array literal or a *simple* target, so
    /// `[(a = 5)] = […]`, `({ a: ({ b }) } = …)` and `({ a: (b = 7) } = …)` are
    /// early Syntax Errors while their unparenthesized forms are legal. Only
    /// these three shapes are recorded, so the set stays small.
    paren_invalid_target_spans: alloc::collections::BTreeSet<(u32, u32)>,
    /// Current recursive-descent nesting depth, bounded by [`MAX_PARSE_DEPTH`].
    depth: u32,
    /// The lowest native-stack address this parse may recurse to: a share
    /// ([`PARSE_STACK_SHARE`]) of the headroom [`crate::stack`] reported when
    /// the parser was created. The rest is left for the passes that walk the
    /// tree afterwards (validation, compilation, drop), whose recursion
    /// mirrors the parser's.
    stack_floor: usize,
    /// The lowest stack address the current subtree's parse reached, lowered
    /// further by the walker depth that iteratively parsed chains add (see
    /// [`Parser::chain_links`]).
    stack_low: usize,
    /// Whether the cursor is at the **module top level** — the direct statement
    /// list of a Module (a `ModuleItem` position). `import` / `export`
    /// declarations are only legal here; nested inside a block, a function body,
    /// a control-flow body, or a `switch` case they are early Syntax Errors.
    /// Set true only while [`Parser::parse_module`] parses the top list, and
    /// cleared on entry to any nested statement context.
    module_top_level: bool,
    /// Whether the goal symbol is `Module`. In module code `await` is *always*
    /// reserved — it may never be an IdentifierReference or binding name, even
    /// in a `[~Await]` sub-context such as a class field Initializer.
    module_goal: bool,
    /// Whether the cursor is in code known to be strict: a class body, or a
    /// function body or script whose directive prologue says `"use strict"`
    /// (nested functions inherit it; module code is strict too). Only
    /// error messages read it — strictness itself is the validator's.
    strict_hint: bool,
}

/// RAII guard that decrements [`Parser::depth`] when dropped, keeping the count
/// correct across the parser's many `?` early-returns. It owns the `&mut Parser`
/// borrow, so the guarded body runs against `guard.parser` and the level is
/// released on every exit path (success, error, or early return).
struct DepthGuard<'a, 'src> {
    parser: &'a mut Parser<'src>,
}

impl Drop for DepthGuard<'_, '_> {
    fn drop(&mut self) {
        self.parser.depth -= 1;
    }
}

impl<'src> Parser<'src> {
    /// Creates a parser over `source`, tokenizing it up front. Returns a
    /// lexical [`Error`] if the source does not tokenize.
    pub fn new(source: &'src str) -> Result<Self> {
        Self::with_goal(source, false)
    }

    /// Like [`Parser::new`] but for the given goal — a `module` parser lexes
    /// without the script-only Annex B HTML-like comments.
    pub fn with_goal(source: &'src str, module: bool) -> Result<Self> {
        Self::with_goal_parts(source.as_bytes(), Some(source), module)
    }

    /// Like [`Parser::with_goal`] but over **WTF-8** program-text bytes — the
    /// lossless entry point for source that came from a JS string (`eval`, the
    /// `Function` constructor), which may contain lone surrogates.
    pub fn with_goal_bytes(source: &'src [u8], module: bool) -> Result<Self> {
        Self::with_goal_parts(source, core::str::from_utf8(source).ok(), module)
    }

    /// The parser over `source`, which is `source_str` when that is given.
    fn with_goal_parts(
        source: &'src [u8],
        source_str: Option<&'src str>,
        module: bool,
    ) -> Result<Self> {
        let tokens = Lexer::with_goal_bytes(source, module).tokenize()?;
        Ok(Self {
            source,
            source_str,
            tokens,
            paren_close: core::cell::OnceCell::new(),
            pos: 0,
            no_in: false,
            in_generator: false,
            in_async: false,
            paren_obj_arr_span: None,
            paren_expr_span: None,
            paren_invalid_target_spans: alloc::collections::BTreeSet::new(),
            depth: 0,
            stack_floor: parse_stack_floor(),
            stack_low: usize::MAX,
            module_top_level: false,
            module_goal: module,
            strict_hint: false,
        })
    }

    /// Parses a complete expression (allowing the top-level comma operator) and
    /// asserts that the entire input was consumed. This is the entry point for
    /// expression-level tools such as `kataan parse -e`.
    pub fn parse_expression_entry(source: &'src str) -> Result<Expr> {
        let mut p = Parser::new(source)?;
        let expr = p.parse_expression()?;
        p.expect_eof()?;
        Ok(expr)
    }

    // --- cursor ---------------------------------------------------------

    #[inline]
    fn peek(&self) -> TokenKind {
        self.tokens[self.pos].kind
    }

    #[inline]
    fn peek_tok(&self) -> Token {
        self.tokens[self.pos]
    }

    /// The kind of the token `n` positions ahead (clamped to `Eof`).
    #[inline]
    fn nth_kind(&self, n: usize) -> TokenKind {
        self.tokens
            .get(self.pos + n)
            .map_or(TokenKind::Eof, |t| t.kind)
    }

    /// Whether the token `n` positions ahead is preceded by a line terminator.
    #[inline]
    fn nth_newline(&self, n: usize) -> bool {
        self.tokens
            .get(self.pos + n)
            .is_some_and(|t| t.newline_before)
    }

    #[inline]
    fn at(&self, kind: TokenKind) -> bool {
        self.peek() == kind
    }

    #[inline]
    fn cur_span(&self) -> Span {
        self.tokens[self.pos].span
    }

    /// The span of the token just consumed (for computing end positions).
    #[inline]
    fn prev_span(&self) -> Span {
        self.tokens[self.pos.saturating_sub(1)].span
    }

    /// Consumes and returns the current token, never advancing past `Eof`.
    #[inline]
    fn bump(&mut self) -> Token {
        let tok = self.tokens[self.pos];
        if tok.kind != TokenKind::Eof {
            self.pos += 1;
        }
        tok
    }

    /// Consumes the current token if it matches `kind`.
    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Consumes a token of the expected `kind` or reports a syntax error.
    #[inline]
    fn expect(&mut self, kind: TokenKind) -> Result<Token> {
        if self.at(kind) {
            Ok(self.bump())
        } else {
            Err(self.expected(kind))
        }
    }

    /// The error of [`Self::expect`]ing `kind` at a token of another kind.
    #[cold]
    #[inline(never)]
    fn expected(&self, kind: TokenKind) -> Error {
        self.err(format!("expected {kind:?}, found {:?}", self.peek()))
    }

    /// Asserts the input is fully consumed.
    fn expect_eof(&self) -> Result<()> {
        if self.at(TokenKind::Eof) {
            Ok(())
        } else {
            Err(self.err(format!("unexpected trailing token {:?}", self.peek())))
        }
    }

    fn err(&self, message: impl Into<alloc::string::String>) -> Error {
        Error::syntax(self.reserved_word_reason(message.into()), self.cur_span())
    }

    /// The reason for an unexpected current token (`message`, "…, found …")
    /// that is a reserved word only in strict code, there. Else `message`.
    /// (Not where a binding name or an arrow was expected: those reasons are
    /// read as they are.)
    fn reserved_word_reason(&self, message: alloc::string::String) -> alloc::string::String {
        if !message.contains(", found ")
            || message.starts_with("expected a binding name")
            || message.starts_with("expected Arrow")
        {
            return message;
        }
        let tok = self.peek_tok();
        if tok.had_escape {
            return message;
        }
        match tok.text(self.source) {
            b"implements" | b"interface" | b"let" | b"package" | b"private" | b"protected"
            | b"public" | b"static" | b"yield"
                if self.strict_hint || self.module_goal =>
            {
                "a strict-mode reserved word may not be used as an identifier".into()
            }
            _ => message,
        }
    }

    /// Whether the directive prologue starting at token `i` holds a
    /// `"use strict"` directive (unescaped: its raw text is exactly that).
    fn prologue_is_strict(&self, mut i: usize) -> bool {
        while let Some(tok) = self.tokens.get(i)
            && tok.kind == TokenKind::String
        {
            // (A directive is a whole statement: what follows ends it.)
            let next = self.tokens.get(i + 1).copied();
            let ends = next.is_none_or(|n| {
                n.newline_before
                    || matches!(
                        n.kind,
                        TokenKind::Semicolon | TokenKind::RBrace | TokenKind::Eof
                    )
            });
            if !ends {
                return false;
            }
            if matches!(tok.text(self.source), b"\"use strict\"" | b"'use strict'") {
                return true;
            }
            i += 1;
            if self
                .tokens
                .get(i)
                .is_some_and(|t| t.kind == TokenKind::Semicolon)
            {
                i += 1;
            }
        }
        false
    }

    /// The cooked name of an identifier (or private-name) token: its raw source
    /// text, with any `\uXXXX` / `\u{…}` escapes decoded. The common
    /// no-escape case borrows the source directly; only an escaped identifier
    /// allocates. Use this everywhere an identifier *name* is read so that, e.g.
    /// `a` and `a` denote the same binding/property.
    fn ident_name(&self, tok: Token) -> alloc::borrow::Cow<'src, str> {
        let text = self.token_str(tok);
        if tok.had_escape {
            alloc::borrow::Cow::Owned(cook::identifier_name(text))
        } else {
            alloc::borrow::Cow::Borrowed(text)
        }
    }

    /// The source text of `tok`, a token that cannot contain a surrogate
    /// (see [`Token::ascii_text`]).
    #[inline]
    fn token_str(&self, tok: Token) -> &'src str {
        match self.source_str {
            Some(s) => s
                .get(tok.span.start as usize..tok.span.end as usize)
                .unwrap_or(""),
            None => tok.ascii_text(self.source),
        }
    }

    /// The program text as the `str` a [`crate::ast::Program`] keeps (a lone
    /// surrogate becomes U+FFFD, also three bytes, so spans stay aligned).
    fn retained_source(&self) -> Box<str> {
        match self.source_str {
            Some(s) => s.into(),
            None => crate::wtf8::to_string_lossy(self.source).into(),
        }
    }

    /// Like [`Self::ident_name`], but for positions that require a
    /// non-reserved identifier (a `BindingIdentifier`, `IdentifierReference`,
    /// or `LabelIdentifier`). A reserved word written *with* a Unicode escape
    /// (e.g. `if` for `if`) tokenizes as an `Identifier`, but its
    /// `StringValue` is a reserved word, which is a Syntax Error here (an
    /// un-escaped reserved word would have tokenized as a keyword and never
    /// reached an identifier site). Contextual keywords (`async`, `let`, …) are
    /// not reserved and remain valid identifiers.
    fn checked_ident_name(&self, tok: Token) -> Result<alloc::borrow::Cow<'src, str>> {
        let name = self.ident_name(tok);
        if tok.had_escape {
            // An escaped always-reserved word is never a valid identifier.
            // `yield`/`await` are reserved only in a generator/async context
            // respectively — an un-escaped one is intercepted earlier as a
            // keyword, but an escaped one arrives here as an `Identifier`, so it
            // must be rejected under the same context rule.
            if is_always_reserved_word(&name)
                || (name == "yield" && self.in_generator)
                || (name == "await" && self.in_async)
            {
                return Err(self.err_at(
                    tok.span,
                    "an escaped reserved word may not be used as an identifier",
                ));
            }
        }
        Ok(name)
    }

    /// The cooked name of a `PrivateName` token (`#x`): the text after the `#`,
    /// with any `\u` escapes decoded.
    fn private_name(&self, tok: Token) -> Box<str> {
        let text = &self.token_str(tok)[1..]; // drop leading `#`
        if tok.had_escape {
            cook::identifier_name(text).into()
        } else {
            text.into()
        }
    }

    /// Enters one recursive-descent nesting level, returning a [`DepthGuard`]
    /// that holds the parser and releases the level when dropped. Returns a
    /// syntax [`Error`] (never a panic) when [`MAX_PARSE_DEPTH`] is exceeded.
    /// Called at the top of the parser's true recursion hubs so deeply nested
    /// input cannot overflow the native stack and `abort()`. The guarded body
    /// runs against the returned guard's `parser` field.
    fn enter_recursion(&mut self) -> Result<DepthGuard<'_, 'src>> {
        let sp = crate::stack::current_sp();
        if self.depth >= MAX_PARSE_DEPTH || sp < self.stack_floor {
            return Err(self.err(NESTING_TOO_DEEP));
        }
        if sp < self.stack_low {
            self.stack_low = sp;
        }
        self.depth += 1;
        Ok(DepthGuard { parser: self })
    }

    /// Opens the stack accounting of an iteratively parsed chain (a binary,
    /// logical, member or call chain): the subtree's low-water mark restarts
    /// here. Pair with [`Self::chain_links`].
    #[inline]
    fn chain_start(&mut self) -> ChainMark {
        let mark = ChainMark {
            saved_low: self.stack_low,
        };
        self.stack_low = crate::stack::current_sp();
        mark
    }

    /// Closes a chain of `links` links opened by [`Self::chain_start`]. The
    /// parser builds a chain in a loop, but it is a left-nested tree, and the
    /// passes over the tree recurse down it: the deepest operand sits `links`
    /// levels below the chain, on top of however deep the operands' own parse
    /// went. So the subtree's low-water mark is charged [`CHAIN_LINK_STACK`]
    /// per link, and a chain too long for the stack left is a syntax error
    /// here rather than a native stack overflow in a later pass.
    /// Fails the parse as soon as a chain being built reaches `links` links
    /// that the stack could not walk (see [`Self::chain_links`]). Checked per
    /// link, not just at the end: on an error the partial tree is dropped, and
    /// `Drop` recurses down the chain too.
    #[inline]
    fn chain_check(&self, links: usize) -> Result<()> {
        if self
            .stack_low
            .saturating_sub(links.saturating_mul(CHAIN_LINK_STACK))
            < self.stack_floor
        {
            return Err(self.err(NESTING_TOO_DEEP));
        }
        Ok(())
    }

    #[inline]
    fn chain_links(&mut self, mark: ChainMark, links: usize) -> Result<()> {
        let mut low = self.stack_low;
        if links != 0 {
            low = low.saturating_sub(links.saturating_mul(CHAIN_LINK_STACK));
            if low < self.stack_floor {
                return Err(self.err(NESTING_TOO_DEEP));
            }
        }
        self.stack_low = low.min(mark.saved_low);
        Ok(())
    }

    fn err_at(&self, span: Span, message: impl Into<alloc::string::String>) -> Error {
        Error::syntax(message, span)
    }

    // --- expressions ----------------------------------------------------

    /// `Expression : AssignmentExpression (`,` AssignmentExpression)*`
    pub(crate) fn parse_expression(&mut self) -> Result<Expr> {
        let first = self.parse_assignment()?;
        if !self.at(TokenKind::Comma) {
            return Ok(first);
        }
        self.parse_sequence_rest(first)
    }

    // A note on the `*_rest` functions below: the expression parser's nesting
    // is bounded by native stack, so the frames on the path a nested operand
    // takes (`(` → `parse_expression` → `parse_assignment` → … →
    // `parse_primary` → `(`) are the depth limit. Each of those functions
    // keeps only the common path inline and moves the rest — with its
    // temporaries — into a `#[inline(never)]` continuation, so the frame that
    // stays on the stack while an operand recurses is small.

    /// The `, …` continuation of [`Self::parse_expression`].
    #[inline(never)]
    fn parse_sequence_rest(&mut self, first: Expr) -> Result<Expr> {
        let start = first.span();
        let mut expressions = alloc::vec![first];
        while self.eat(TokenKind::Comma) {
            expressions.push(self.parse_assignment()?);
        }
        let span = start.to(self.prev_span());
        Ok(Expr::Sequence { expressions, span })
    }

    /// `AssignmentExpression` — handles arrow functions (via cover-grammar
    /// lookahead), `=`, and the compound assignments (right-associative).
    fn parse_assignment(&mut self) -> Result<Expr> {
        let guard = self.enter_recursion()?;
        guard.parser.parse_assignment_inner()
    }

    /// The body of [`Self::parse_assignment`], run inside the recursion guard.
    fn parse_assignment_inner(&mut self) -> Result<Expr> {
        // A lone name or literal that a closing token follows (an argument,
        // an element, a `return` value, a right-hand side) is its own
        // AssignmentExpression: no operator, tail or arrow can follow it, so
        // the precedence ladder down to the primary has nothing to do.
        if matches!(
            self.peek(),
            TokenKind::Identifier
                | TokenKind::Number
                | TokenKind::String
                | TokenKind::Keyword(Kw::This | Kw::Null | Kw::True | Kw::False)
        ) && matches!(
            self.nth_kind(1),
            TokenKind::Comma
                | TokenKind::RParen
                | TokenKind::Semicolon
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::Colon
                | TokenKind::Eof
        ) {
            return self.parse_primary();
        }
        if self.in_generator && self.at(TokenKind::Keyword(Kw::Yield)) {
            return self.parse_yield();
        }
        if self.at_arrow_head() {
            return self.parse_arrow();
        }
        let left = self.parse_conditional()?;
        if assign_op(self.peek()).is_none() {
            if self.at(TokenKind::Arrow) && !self.peek_tok().newline_before {
                return Err(self.malformed_arrow(&left));
            }
            return Ok(left);
        }
        self.parse_assignment_rest(left)
    }

    /// The error for an `=>` after `left`, an expression that is no arrow
    /// function's parameters (`{ a, b } => 1`), spanning from where V8 places
    /// `left` (a binary operation at its operator; an expression it does not
    /// place, at the `=>`) to the `=>`.
    #[cold]
    fn malformed_arrow(&self, left: &Expr) -> Error {
        let arrow = self.cur_span();
        let at = match left {
            Expr::Object { span, .. }
            | Expr::Array { span, .. }
            | Expr::Call { span, .. }
            | Expr::New { span, .. } => span.start,
            Expr::Binary {
                left: l, right: r, ..
            }
            | Expr::Logical {
                left: l, right: r, ..
            } => {
                let (a, b) = (l.span().end as usize, r.span().start as usize);
                self.source
                    .get(a..b)
                    .and_then(|gap| {
                        gap.iter()
                            .position(|c| !c.is_ascii_whitespace() && *c != b')')
                    })
                    .map_or(arrow.start, |i| (a + i) as u32)
            }
            _ => arrow.start,
        };
        self.err_at(
            Span::new(at, arrow.start),
            "malformed arrow function parameter list",
        )
    }

    /// The `= …` / `op= …` continuation of [`Self::parse_assignment_inner`],
    /// the cursor at the assignment operator after the target `left`.
    #[inline(never)]
    fn parse_assignment_rest(&mut self, left: Expr) -> Result<Expr> {
        let Some(op) = assign_op(self.peek()) else {
            return Ok(left);
        };
        // A parenthesized object/array literal (`({}) = …`, `([a]) = …`) is not a
        // valid assignment target: only the bare cover reinterprets as a pattern.
        // The parser strips the parens, so we match the marker span (set by
        // `parse_paren` while parsing `left`) against the target's span.
        if matches!(&left, Expr::Object { .. } | Expr::Array { .. })
            && self.paren_obj_arr_span == Some(left.span())
        {
            return Err(self.err_at(
                left.span(),
                "a parenthesized object or array literal is not a valid assignment target",
            ));
        }
        // An object/array literal on the left of `=` is refined into an
        // `AssignmentPattern`; a nested target that was written parenthesized and
        // is itself a literal or an assignment (`[(a = 5)] = […]`,
        // `({ a: ({ b }) } = …)`) has a non-simple `AssignmentTargetType`, an
        // early Syntax Error.
        if op == AssignOp::Assign
            && matches!(&left, Expr::Object { .. } | Expr::Array { .. })
            && let Some(bad) = self.find_paren_target(&left)
        {
            return Err(self.err_at(
                bad,
                "a parenthesized destructuring target must be a simple assignment target",
            ));
        }
        if !left.is_assignment_target() {
            // AnnexB web-compat: a direct `CallExpression` LHS (`f() = x`,
            // `f() += x`) is not a static SyntaxError — it parses and is a runtime
            // ReferenceError in sloppy code. The strict-mode rejection is deferred
            // to the validator (which knows the mode). Logical assignment
            // (`&&=`/`||=`/`??=`) is excluded: its target must be simple in *both*
            // modes, so a call target there stays a parse error.
            let logical = matches!(
                op,
                crate::ast::AssignOp::AndAssign
                    | crate::ast::AssignOp::OrAssign
                    | crate::ast::AssignOp::NullishAssign
            );
            if logical || !left.is_web_compat_call_target() {
                if op == AssignOp::Assign
                    && let Some((reason, at)) = validate::pattern_fault(&left)
                {
                    return Err(self.err_at(at, reason));
                }
                return Err(self.err_at(left.span(), "invalid assignment target"));
            }
        }
        // `(fn) = …` — a parenthesized target. The parens are dropped from the
        // AST, so record (by span, set by `parse_paren` while `left` was parsed)
        // that this LHS was covered: `IsIdentifierRef` is false for it, so no
        // NamedEvaluation.
        let paren_target = self.paren_expr_span == Some(left.span());
        self.bump();
        let value = self.parse_assignment()?;
        let span = left.span().to(value.span());
        Ok(Expr::Assign {
            op,
            target: Box::new(left),
            value: Box::new(value),
            paren_target,
            span,
        })
    }

    /// `ConditionalExpression : ShortCircuit (`?` AssignmentExpression `:`
    /// AssignmentExpression)?`
    #[inline(never)]
    fn parse_conditional(&mut self) -> Result<Expr> {
        let test = self.parse_short_circuit()?;
        if !self.at(TokenKind::Question) {
            return Ok(test);
        }
        self.parse_conditional_rest(test)
    }

    /// The `? … : …` continuation of [`Self::parse_conditional`].
    #[inline(never)]
    fn parse_conditional_rest(&mut self, test: Expr) -> Result<Expr> {
        self.bump();
        // The branches are AssignmentExpressions; `in` is always allowed here.
        let consequent = self.without_no_in(Self::parse_assignment)?;
        self.expect(TokenKind::Colon)?;
        let alternate = self.parse_assignment()?;
        let span = test.span().to(alternate.span());
        Ok(Expr::Conditional {
            test: Box::new(test),
            consequent: Box::new(consequent),
            alternate: Box::new(alternate),
            span,
        })
    }

    /// The short-circuit band. Per the spec grammar, this is *either* a
    /// `LogicalOR` expression (which may contain `&&` and `||`) *or* a
    /// `Coalesce` expression (`??` chained over `BitwiseOR` operands) — the two
    /// are disjoint, so `??` cannot be mixed with `&&`/`||` without
    /// parentheses. Both branches start from a single `BitwiseOR` operand and
    /// then dispatch on the operator that follows.
    fn parse_short_circuit(&mut self) -> Result<Expr> {
        let mark = self.chain_start();
        let first = self.parse_bitor()?;
        let mut links = 0usize;
        let expr = match self.peek() {
            TokenKind::QuestionQuestion => self.parse_coalesce(first, &mut links)?,
            TokenKind::AmpAmp | TokenKind::PipePipe => self.parse_logical_or(first, &mut links)?,
            _ => first,
        };
        self.chain_links(mark, links)?;
        Ok(expr)
    }

    /// A `??` chain whose operands are `BitwiseOR` expressions. A trailing
    /// `&&`/`||` is a mixing error.
    #[inline(never)]
    fn parse_coalesce(&mut self, mut left: Expr, links: &mut usize) -> Result<Expr> {
        while self.at(TokenKind::QuestionQuestion) {
            self.bump();
            let right = self.parse_bitor()?;
            left = logical(LogicalOp::Nullish, left, right);
            *links += 1;
            self.chain_check(*links)?;
        }
        if self.at(TokenKind::AmpAmp) || self.at(TokenKind::PipePipe) {
            return Err(self.err("`??` cannot be mixed with `||`/`&&` without parentheses"));
        }
        Ok(left)
    }

    /// The `&&`/`||` chain, starting from an already-parsed `BitwiseOR`
    /// operand. A trailing `??` is a mixing error.
    #[inline(never)]
    fn parse_logical_or(&mut self, first: Expr, links: &mut usize) -> Result<Expr> {
        let mut left = self.continue_logical_and(first, links)?;
        while self.at(TokenKind::PipePipe) {
            self.bump();
            let right_first = self.parse_bitor()?;
            let right = self.continue_logical_and(right_first, links)?;
            left = logical(LogicalOp::Or, left, right);
            *links += 1;
            self.chain_check(*links)?;
        }
        if self.at(TokenKind::QuestionQuestion) {
            return Err(self.err("`??` cannot be mixed with `||`/`&&` without parentheses"));
        }
        Ok(left)
    }

    /// Continues a `&&` chain over `BitwiseOR` operands, starting from an
    /// already-parsed left operand.
    fn continue_logical_and(&mut self, mut left: Expr, links: &mut usize) -> Result<Expr> {
        while self.at(TokenKind::AmpAmp) {
            self.bump();
            let right = self.parse_bitor()?;
            left = logical(LogicalOp::And, left, right);
            *links += 1;
            self.chain_check(*links)?;
        }
        Ok(left)
    }

    /// `BitwiseORExpression` — the whole left-associative binary band from `|`
    /// down to `*`/`/`/`%`, by precedence climbing over
    /// [`Self::binary_operator`]. One function for the eight precedence levels
    /// keeps a parenthesized operand's trip back to `parse_assignment` to two
    /// native frames here rather than eight (the parser's nesting depth is
    /// bounded by native stack, so frames per level are depth).
    fn parse_bitor(&mut self) -> Result<Expr> {
        self.parse_binary(1)
    }

    /// The binary operator at the cursor and its precedence (1 = `|` … 8 =
    /// `*`), or `None` when the cursor is not at one. `in` is excluded while
    /// [`Self::no_in`] is set (a `for` head).
    fn binary_operator(&self) -> Option<(BinaryOp, u8)> {
        Some(match self.peek() {
            TokenKind::Pipe => (BinaryOp::BitOr, 1),
            TokenKind::Caret => (BinaryOp::BitXor, 2),
            TokenKind::Amp => (BinaryOp::BitAnd, 3),
            TokenKind::EqEq => (BinaryOp::EqEq, 4),
            TokenKind::BangEq => (BinaryOp::NotEq, 4),
            TokenKind::EqEqEq => (BinaryOp::EqEqEq, 4),
            TokenKind::BangEqEq => (BinaryOp::NotEqEq, 4),
            TokenKind::Lt => (BinaryOp::Lt, 5),
            TokenKind::Gt => (BinaryOp::Gt, 5),
            TokenKind::LtEq => (BinaryOp::LtEq, 5),
            TokenKind::GtEq => (BinaryOp::GtEq, 5),
            TokenKind::Keyword(Kw::Instanceof) => (BinaryOp::Instanceof, 5),
            TokenKind::Keyword(Kw::In) if !self.no_in => (BinaryOp::In, 5),
            TokenKind::Shl => (BinaryOp::Shl, 6),
            TokenKind::Shr => (BinaryOp::Shr, 6),
            TokenKind::Ushr => (BinaryOp::Ushr, 6),
            TokenKind::Plus => (BinaryOp::Add, 7),
            TokenKind::Minus => (BinaryOp::Sub, 7),
            TokenKind::Star => (BinaryOp::Mul, 8),
            TokenKind::Slash => (BinaryOp::Div, 8),
            TokenKind::Percent => (BinaryOp::Mod, 8),
            _ => return None,
        })
    }

    /// A left-associative binary chain whose operators all bind at least as
    /// tightly as `min`. The right operand of an operator of precedence `p`
    /// is a chain of operators tighter than `p`, so this recursion is at most
    /// eight deep however long the chain; the chain itself is a loop (see
    /// [`Self::chain_links`] for how its depth is accounted).
    fn parse_binary(&mut self, min: u8) -> Result<Expr> {
        let mark = self.chain_start();
        let left = self.parse_exponent()?;
        match self.binary_operator() {
            Some((_, prec)) if prec >= min => self.parse_binary_rest(mark, left, min),
            _ => {
                self.chain_links(mark, 0)?;
                Ok(left)
            }
        }
    }

    /// The operator loop of [`Self::parse_binary`], the cursor at an operator
    /// of precedence at least `min` after the operand `left`.
    #[inline(never)]
    fn parse_binary_rest(&mut self, mark: ChainMark, mut left: Expr, min: u8) -> Result<Expr> {
        let mut links = 0usize;
        while let Some((op, prec)) = self.binary_operator() {
            if prec < min {
                break;
            }
            self.bump();
            let right = self.parse_binary(prec + 1)?;
            left = binary(op, left, right);
            links += 1;
            self.chain_check(links)?;
        }
        self.chain_links(mark, links)?;
        Ok(left)
    }

    /// `ExponentiationExpression` — right-associative `**`. A *unary*
    /// expression on the left (e.g. `-2 ** 2`) is a syntax error and must be
    /// parenthesized; an update expression (`++x ** 2`) is allowed.
    fn parse_exponent(&mut self) -> Result<Expr> {
        // `**` is right-recursive: `parse_exponent` calls itself for the
        // exponent (`2**2**…`). The inner `parse_unary` enters *and exits* its
        // own guard per call, so the `**` recursion itself is uncounted and can
        // overflow the native stack. Guard `parse_exponent` directly so each
        // `**` level counts toward `MAX_PARSE_DEPTH`.
        let guard = self.enter_recursion()?;
        guard.parser.parse_exponent_inner()
    }

    /// The body of [`Self::parse_exponent`], run inside the recursion guard.
    fn parse_exponent_inner(&mut self) -> Result<Expr> {
        let unary_lead = self.at_unary_operator();
        let base = self.parse_unary()?;
        if !self.at(TokenKind::StarStar) {
            return Ok(base);
        }
        self.parse_exponent_rest(base, unary_lead)
    }

    /// The `** …` continuation of [`Self::parse_exponent_inner`].
    #[inline(never)]
    fn parse_exponent_rest(&mut self, base: Expr, unary_lead: bool) -> Result<Expr> {
        if unary_lead {
            return Err(self.err_at(
                base.span(),
                "unary operator before `**` must be parenthesized",
            ));
        }
        self.bump();
        let exp = self.parse_exponent()?;
        let span = base.span().to(exp.span());
        Ok(Expr::Binary {
            op: BinaryOp::Exp,
            left: Box::new(base),
            right: Box::new(exp),
            span,
        })
    }

    /// Whether the current token begins a prefix *unary* operator (not the
    /// `++`/`--` update operators, which are permitted before `**`).
    fn at_unary_operator(&self) -> bool {
        // `UnaryExpression : AwaitExpression`, so `await a ** 0` needs the same
        // parenthesization as `-a ** 0` — but only where `await` actually starts
        // an AwaitExpression (in sloppy non-async code it is a plain identifier,
        // and `await ** 0` is a legal multiplication of that binding).
        if self.in_async && self.peek() == TokenKind::Keyword(Kw::Await) {
            return true;
        }
        matches!(
            self.peek(),
            TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Bang
                | TokenKind::Tilde
                | TokenKind::Keyword(Kw::Typeof)
                | TokenKind::Keyword(Kw::Void)
                | TokenKind::Keyword(Kw::Delete)
        )
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        // Prefix unary/update/`await` operators (`!~+-`, `typeof`/`void`/`delete`,
        // `++`/`--`, `await`) recurse straight back into `parse_unary` — and
        // `**` recurses through `parse_exponent` → `parse_unary` — *without*
        // re-entering `parse_assignment`, so this is an independent recursion hub
        // that must carry its own depth guard.
        let guard = self.enter_recursion()?;
        guard.parser.parse_unary_inner()
    }

    /// The body of [`Self::parse_unary`], run inside the recursion guard.
    fn parse_unary_inner(&mut self) -> Result<Expr> {
        let tok = self.peek_tok();
        if self.in_async && tok.kind == TokenKind::Keyword(Kw::Await) {
            self.bump();
            let argument = self.parse_unary()?;
            let span = tok.span.to(argument.span());
            return Ok(Expr::Await {
                argument: Box::new(argument),
                span,
            });
        }
        let unary = match tok.kind {
            TokenKind::Plus => Some(UnaryOp::Plus),
            TokenKind::Minus => Some(UnaryOp::Minus),
            TokenKind::Bang => Some(UnaryOp::Not),
            TokenKind::Tilde => Some(UnaryOp::BitNot),
            TokenKind::Keyword(Kw::Typeof) => Some(UnaryOp::Typeof),
            TokenKind::Keyword(Kw::Void) => Some(UnaryOp::Void),
            TokenKind::Keyword(Kw::Delete) => Some(UnaryOp::Delete),
            _ => None,
        };
        if let Some(op) = unary {
            self.bump();
            let argument = self.parse_unary()?;
            let span = tok.span.to(argument.span());
            return Ok(Expr::Unary {
                op,
                argument: Box::new(argument),
                span,
            });
        }

        if let Some(op) = update_op(tok.kind) {
            self.bump();
            let argument = self.parse_unary()?;
            let span = tok.span.to(argument.span());
            return Ok(Expr::Update {
                op,
                prefix: true,
                argument: Box::new(argument),
                span,
            });
        }

        self.parse_postfix()
    }

    /// Postfix `++` / `--`. Per ASI, a line terminator may not appear between
    /// the operand and the operator.
    fn parse_postfix(&mut self) -> Result<Expr> {
        let expr = self.parse_lhs()?;
        let tok = self.peek_tok();
        if !tok.newline_before
            && let Some(op) = update_op(tok.kind)
        {
            self.bump();
            let span = expr.span().to(tok.span);
            return Ok(Expr::Update {
                op,
                prefix: false,
                argument: Box::new(expr),
                span,
            });
        }
        Ok(expr)
    }

    // --- left-hand-side: new / call / member ----------------------------

    fn parse_lhs(&mut self) -> Result<Expr> {
        let mark = self.chain_start();
        let head = if self.at(TokenKind::Keyword(Kw::New)) {
            self.parse_new()?
        } else {
            self.parse_primary()?
        };
        self.parse_tails(mark, head, true)
    }

    /// `new Callee` / `new Callee(args)` — the callee is a member expression
    /// (no call), and the optional argument list binds to this `new`.
    fn parse_new(&mut self) -> Result<Expr> {
        // A `new` callee may itself be `new` (`new new new … Object`), and
        // `parse_new` recurses straight back into itself for each level without
        // passing through a guarded hub. Guard it so each `new` counts toward
        // `MAX_PARSE_DEPTH` and a deep chain returns a syntax error instead of
        // overflowing the native stack.
        let guard = self.enter_recursion()?;
        guard.parser.parse_new_inner()
    }

    /// The body of [`Self::parse_new`], run inside the recursion guard.
    fn parse_new_inner(&mut self) -> Result<Expr> {
        let start = self.cur_span();
        self.bump(); // `new`
        if self.at(TokenKind::Dot) {
            self.bump(); // `.`
            // The only valid meta-property here is `new.target` (`target` is a
            // contextual keyword).
            if self.at(TokenKind::Keyword(Kw::Target)) {
                self.bump();
                return Ok(Expr::NewTarget(start.to(self.prev_span())));
            }
            return Err(self.err("expected `target` after `new.`"));
        }
        // A dynamic import call — `import(...)`, `import.source(...)`,
        // `import.defer(...)` — is a `CallExpression`, which may not be the
        // callee of `new`. `import.meta` (a meta-property) is a valid member
        // expression and is allowed through.
        if self.at(TokenKind::Keyword(Kw::Import)) {
            let is_call = self.nth_kind(1) == TokenKind::LParen
                || (self.nth_kind(1) == TokenKind::Dot
                    && self.nth_kind(2) == TokenKind::Identifier
                    && matches!(
                        self.tokens
                            .get(self.pos + 2)
                            .map(|t| t.ascii_text(self.source)),
                        Some("source" | "defer")
                    )
                    && self.nth_kind(3) == TokenKind::LParen);
            if is_call {
                return Err(self.err("a dynamic import call is not a valid `new` callee"));
            }
        }
        let callee = if self.at(TokenKind::Keyword(Kw::New)) {
            self.parse_new()?
        } else {
            let mark = self.chain_start();
            let primary = self.parse_primary()?;
            self.parse_tails(mark, primary, false)?
        };
        let arguments = if self.at(TokenKind::LParen) {
            self.parse_arguments()?
        } else {
            Vec::new()
        };
        let span = start.to(self.prev_span());
        Ok(Expr::New {
            callee: Box::new(callee),
            arguments,
            span,
        })
    }

    /// Consumes the member/call/optional-chain/tagged-template tails after a
    /// primary or `new` expression. `allow_call` is false while parsing a
    /// `new` callee (so the parens bind to the `new`, not to a call).
    /// The member / call / tagged-template / optional-chain links after the
    /// head `expr`, parsed in a loop. `mark` is the [`Self::chain_start`]
    /// taken before the head was parsed, so the chain's accounting covers it.
    fn parse_tails(&mut self, mark: ChainMark, mut expr: Expr, allow_call: bool) -> Result<Expr> {
        let start = expr.span();
        let mut saw_optional = false;
        let mut links = 0usize;
        loop {
            match self.peek() {
                TokenKind::Dot => {
                    self.bump();
                    let (property, end) = self.parse_member_property()?;
                    let span = expr.span().to(end);
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property,
                        optional: false,
                        span,
                    };
                }
                TokenKind::LBracket => {
                    self.bump();
                    let index = self.without_no_in(Self::parse_expression)?;
                    let end = self.expect(TokenKind::RBracket)?.span;
                    let span = expr.span().to(end);
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property: PropertyKey::Computed(Box::new(index)),
                        optional: false,
                        span,
                    };
                }
                TokenKind::QuestionDot => {
                    // A `new` callee is a `MemberExpression`, and the grammar has
                    // no production taking an `OptionalExpression` there — so
                    // `new o?.C()` / `new o?.["C"]()` / `new C?.()` are early
                    // SyntaxErrors. Parentheses break the chain (`new (o?.C)()`
                    // is fine) because that reparses through `parse_primary`.
                    if !allow_call {
                        return Err(self.err("an optional chain is not a valid `new` callee"));
                    }
                    self.bump();
                    saw_optional = true;
                    expr = self.parse_optional_tail(expr, allow_call)?;
                }
                TokenKind::LParen if allow_call => {
                    let arguments = self.parse_arguments()?;
                    let span = expr.span().to(self.prev_span());
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        arguments,
                        optional: false,
                        span,
                    };
                }
                TokenKind::NoSubstitutionTemplate | TokenKind::TemplateHead => {
                    // A tagged template is a `MemberExpression` tail, so it binds
                    // tighter than `new` and is consumed even while parsing a `new`
                    // callee (`allow_call == false`): `new tag`\`x\`` parses as
                    // `new (tag`\`x\``)`, with any following `(...)` becoming the
                    // `new`'s arguments.
                    //
                    // A tagged template may not appear in the tail of an optional
                    // chain (`a?.b`…`` ` is a SyntaxError); parentheses break the
                    // chain and make it legal again.
                    if saw_optional {
                        return Err(self.err("tagged template is not allowed in an optional chain"));
                    }
                    let quasi = self.parse_template_literal(true)?;
                    let span = expr.span().to(quasi.span);
                    expr = Expr::TaggedTemplate {
                        tag: Box::new(expr),
                        quasi: Box::new(quasi),
                        span,
                    };
                }
                _ => {
                    // A chain containing any `?.` becomes an `OptChain` so the
                    // evaluator knows the short-circuit boundary (a nullish `?.`
                    // base skips the rest of the chain → `undefined`).
                    if saw_optional {
                        let span = start.to(expr.span());
                        expr = Expr::OptChain {
                            expr: Box::new(expr),
                            span,
                        };
                    }
                    self.chain_links(mark, links)?;
                    return Ok(expr);
                }
            }
            links += 1;
            self.chain_check(links)?;
        }
    }

    /// Parses the link after a `?.` token: `?.prop`, `?.[expr]`, or `?.(args)`.
    #[inline(never)]
    fn parse_optional_tail(&mut self, object: Expr, allow_call: bool) -> Result<Expr> {
        match self.peek() {
            TokenKind::LParen if allow_call => {
                let arguments = self.parse_arguments()?;
                let span = object.span().to(self.prev_span());
                Ok(Expr::Call {
                    callee: Box::new(object),
                    arguments,
                    optional: true,
                    span,
                })
            }
            TokenKind::LBracket => {
                self.bump();
                let index = self.without_no_in(Self::parse_expression)?;
                let end = self.expect(TokenKind::RBracket)?.span;
                let span = object.span().to(end);
                Ok(Expr::Member {
                    object: Box::new(object),
                    property: PropertyKey::Computed(Box::new(index)),
                    optional: true,
                    span,
                })
            }
            _ => {
                let (property, end) = self.parse_member_property()?;
                let span = object.span().to(end);
                Ok(Expr::Member {
                    object: Box::new(object),
                    property,
                    optional: true,
                    span,
                })
            }
        }
    }

    /// A property name after `.` (or `?.`): an `IdentifierName` (any keyword is
    /// allowed here, e.g. `obj.class`) or a private name (`obj.#x`). Returns
    /// the key and the end span.
    fn parse_member_property(&mut self) -> Result<(PropertyKey, Span)> {
        let tok = self.peek_tok();
        match tok.kind {
            TokenKind::Identifier => {
                self.bump();
                Ok((PropertyKey::Ident(self.ident_name(tok).into()), tok.span))
            }
            TokenKind::Keyword(kw) => {
                self.bump();
                Ok((PropertyKey::Ident(kw.as_str().into()), tok.span))
            }
            TokenKind::PrivateName => {
                self.bump();
                // Strip the leading `#`, then cook any escapes in the name.
                Ok((PropertyKey::Private(self.private_name(tok)), tok.span))
            }
            _ => Err(self.err(format!("expected a property name, found {:?}", tok.kind))),
        }
    }

    /// A parenthesized argument list `( … )` with optional spread arguments and
    /// trailing comma.
    fn parse_arguments(&mut self) -> Result<Vec<Argument>> {
        self.expect(TokenKind::LParen)?;
        let mut args = Vec::new();
        while !self.at(TokenKind::RParen) {
            if self.eat(TokenKind::DotDotDot) {
                args.push(Argument::Spread(self.parse_assignment()?));
            } else {
                args.push(Argument::Item(self.parse_assignment()?));
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RParen)?;
        Ok(args)
    }

    // --- decorators -----------------------------------------------------

    /// Parses a `DecoratorList` — a run of `@ Decorator` prefixes on a class or
    /// class element — returning the decorators in source order.
    pub(super) fn parse_decorators(&mut self) -> Result<Vec<crate::ast::Decorator>> {
        let mut out = Vec::new();
        while self.at(TokenKind::At) {
            out.push(self.parse_decorator()?);
        }
        Ok(out)
    }

    /// Parses a single `Decorator`:
    ///   `@ DecoratorMemberExpression`
    ///   `@ DecoratorParenthesizedExpression`  (`@ ( Expression )`)
    ///   `@ DecoratorCallExpression`           (member expr + `Arguments`)
    fn parse_decorator(&mut self) -> Result<crate::ast::Decorator> {
        let start = self.expect(TokenKind::At)?.span;
        // `@ ( Expression )` — a fully parenthesized expression.
        if self.at(TokenKind::LParen) {
            self.bump();
            let expr = self.without_no_in(Self::parse_expression)?;
            self.expect(TokenKind::RParen)?;
            return Ok(crate::ast::Decorator {
                expr,
                span: start.to(self.prev_span()),
            });
        }
        // `DecoratorMemberExpression` — an IdentifierReference followed by a
        // chain of `.IdentifierName` / `.PrivateIdentifier` (no computed `[…]`).
        // The head is an IdentifierReference: what `parse_primary` makes an
        // `Expr::Ident` of (with its contextual `yield` / `await` checks).
        let head_ok = match self.peek() {
            TokenKind::Identifier => true,
            TokenKind::Keyword(kw) => {
                kw.is_contextual()
                    || matches!(
                        kw,
                        Kw::Let
                            | Kw::Static
                            | Kw::Implements
                            | Kw::Interface
                            | Kw::Package
                            | Kw::Private
                            | Kw::Protected
                            | Kw::Public
                            | Kw::Yield
                            | Kw::Await
                    )
            }
            _ => false,
        };
        let mut expr = if head_ok {
            self.parse_primary()?
        } else {
            let other = self.peek();
            return Err(self.err(format!("expected a decorator, found {other:?}")));
        };
        if !matches!(expr, Expr::Ident(_)) {
            return Err(self.err("expected an identifier reference after `@`"));
        }
        while self.at(TokenKind::Dot) {
            self.bump();
            let tok = self.peek_tok();
            let property = match tok.kind {
                // `.IdentifierName` (any name, reserved words allowed) or
                // `.#PrivateIdentifier`.
                TokenKind::Identifier => PropertyKey::Ident(self.ident_name(tok).into()),
                TokenKind::Keyword(kw) => PropertyKey::Ident(kw.as_str().into()),
                TokenKind::PrivateName => PropertyKey::Private(self.private_name(tok)),
                other => {
                    return Err(self.err(format!("expected a property name, found {other:?}")));
                }
            };
            self.bump();
            expr = Expr::Member {
                object: Box::new(expr),
                property,
                optional: false,
                span: start.to(self.prev_span()),
            };
        }
        // An optional trailing `Arguments` makes this a `DecoratorCallExpression`.
        if self.at(TokenKind::LParen) {
            let arguments = self.parse_arguments()?;
            expr = Expr::Call {
                callee: Box::new(expr),
                arguments,
                optional: false,
                span: start.to(self.prev_span()),
            };
        }
        Ok(crate::ast::Decorator {
            expr,
            span: start.to(self.prev_span()),
        })
    }

    // --- primary --------------------------------------------------------

    fn parse_primary(&mut self) -> Result<Expr> {
        // Reset the parenthesized-object/array marker; only `parse_paren` re-sets
        // it, so it never lingers past the primary it describes.
        self.paren_obj_arr_span = None;
        self.paren_expr_span = None;
        // The nesting primaries dispatch from this small frame; the rest (whose
        // arms build literals inline, with large temporaries) are out of line.
        match self.peek() {
            TokenKind::LParen => self.parse_paren(),
            TokenKind::LBracket => self.parse_array(),
            TokenKind::LBrace => self.parse_object(),
            _ => self.parse_primary_other(),
        }
    }

    /// [`Self::parse_primary`] for every token but `(`, `[` and `{`.
    #[inline(never)]
    fn parse_primary_other(&mut self) -> Result<Expr> {
        let tok = self.peek_tok();
        match tok.kind {
            TokenKind::Number => {
                self.bump();
                let text = tok.ascii_text(self.source);
                Ok(Expr::Number {
                    value: cook::number(text),
                    span: tok.span,
                    legacy_octal: cook::is_legacy_octal_literal(text),
                })
            }
            TokenKind::BigInt => {
                self.bump();
                Ok(Expr::BigInt {
                    digits: cook::bigint(tok.ascii_text(self.source)).into(),
                    span: tok.span,
                })
            }
            TokenKind::String => {
                self.bump();
                let raw = tok.text(self.source);
                Ok(Expr::Str {
                    value: cook::string(raw, tok.span)?.into(),
                    legacy_octal: cook::string_has_legacy_octal_escape(raw),
                    span: tok.span,
                })
            }
            TokenKind::Regex => {
                self.bump();
                let (pattern, flags) = split_regex(tok.text(self.source));
                // Flags are `RegularExpressionFlags` — `IdentifierPart`s, never a
                // surrogate — so the `str` view is lossless. The *pattern* is kept
                // as bytes: it may hold a lone surrogate that `.source` must
                // reproduce exactly.
                let flags = crate::wtf8::as_str(flags).unwrap_or("");
                // The regex engine parses `&str`; a lone surrogate in the pattern
                // cannot be expressed as a `char`, so validation (and later
                // matching) sees the equivalent `\u` escape in its place (see
                // `regex::pattern_from_wtf8`) — never the `source` text reported back.
                #[cfg(feature = "regex")]
                let pattern_str = crate::regex::pattern_from_wtf8(pattern, flags);
                // A regex *literal* is validated at parse time: an invalid pattern
                // or invalid/duplicate flags is an early (parse-phase) SyntaxError,
                // per `RegExp` literal evaluation. Running the regex engine's own
                // checks here (`Regex::validate`: its parser, and its compiler
                // only where that can fail) surfaces the same diagnostics the
                // runtime `new RegExp(...)` path produces, but at the Parse
                // phase; the matcher is built when the literal runs. (Lazily
                // compiled literals would otherwise never be validated until first
                // matched.) Gated on the `regex` feature: without it there is no
                // engine to validate against and the lenient behavior is kept.
                // An unimplemented-but-valid feature (e.g. a `\p{…}` property
                // escape) is NOT a SyntaxError: defer it to runtime rather than
                // rejecting the literal at parse, so a never-matched such literal
                // keeps working. Only genuine syntax errors fail the parse.
                #[cfg(feature = "regex")]
                if let Err(e) = crate::regex::Regex::validate(&pattern_str, flags)
                    && !e.is_unsupported()
                {
                    return Err(self.err_at(tok.span, alloc::format!("{e}")));
                }
                Ok(Expr::Regex {
                    pattern: pattern.into(),
                    flags: flags.into(),
                    span: tok.span,
                })
            }
            TokenKind::NoSubstitutionTemplate | TokenKind::TemplateHead => Ok(Expr::Template(
                Box::new(self.parse_template_literal(false)?),
            )),
            TokenKind::Keyword(Kw::True) => {
                self.bump();
                Ok(Expr::Bool {
                    value: true,
                    span: tok.span,
                })
            }
            TokenKind::Keyword(Kw::False) => {
                self.bump();
                Ok(Expr::Bool {
                    value: false,
                    span: tok.span,
                })
            }
            TokenKind::Keyword(Kw::Null) => {
                self.bump();
                Ok(Expr::Null(tok.span))
            }
            TokenKind::Keyword(Kw::This) => {
                self.bump();
                Ok(Expr::This(tok.span))
            }
            TokenKind::Keyword(Kw::Super) => {
                self.bump();
                // `super` is only ever the head of a SuperProperty
                // (`super.x` / `super[e]`) or a SuperCall (`super(…)`). Anything
                // else — a bare `super`, or an optional link (`super?.x`,
                // `super?.()`), which the grammar cannot produce — is an early
                // SyntaxError.
                if !matches!(
                    self.peek(),
                    TokenKind::Dot | TokenKind::LBracket | TokenKind::LParen
                ) {
                    return Err(self.err("`super` must be followed by `.`, `[`, or `(`"));
                }
                Ok(Expr::Super(tok.span))
            }
            TokenKind::Identifier => {
                self.bump();
                Ok(Expr::Ident(Ident::new(
                    self.checked_ident_name(tok)?,
                    tok.span,
                )))
            }
            // `async function …` is a function expression. This must precede the
            // contextual-keyword arm below, which would otherwise treat `async`
            // as a plain identifier reference.
            TokenKind::Keyword(Kw::Async)
                if self.nth_kind(1) == TokenKind::Keyword(Kw::Function) && !self.nth_newline(1) =>
            {
                self.bump(); // `async`
                self.parse_function_expr(true, tok.span)
            }
            // `let` is only reserved as the leading token of a
            // `LexicalDeclaration`; everywhere else (notably in single-statement
            // position, where a declaration is not permitted) it is an ordinary
            // identifier. The statement dispatcher routes such a `let` here.
            TokenKind::Keyword(Kw::Let) => {
                self.bump();
                Ok(Expr::Ident(Ident::new(Kw::Let.as_str(), tok.span)))
            }
            TokenKind::Keyword(kw) if kw.is_contextual() => {
                self.bump();
                Ok(Expr::Ident(Ident::new(kw.as_str(), tok.span)))
            }
            // The strict-mode future-reserved words are ordinary identifier
            // references in sloppy code (mirroring `keyword_is_binding_ident`);
            // strict-mode misuse is a static-semantics error caught by the
            // validator (`is_strict_reserved_word`).
            TokenKind::Keyword(
                kw @ (Kw::Static
                | Kw::Implements
                | Kw::Interface
                | Kw::Package
                | Kw::Private
                | Kw::Protected
                | Kw::Public),
            ) => {
                self.bump();
                Ok(Expr::Ident(Ident::new(kw.as_str(), tok.span)))
            }
            // `yield` outside a generator and `await` outside an async body are
            // ordinary identifier references (in sloppy code; strict-mode misuse
            // is a static-semantics error caught by the validator). Inside a
            // generator/async body the respective keyword is intercepted earlier
            // (`parse_assignment` / `parse_unary`) and never reaches here.
            TokenKind::Keyword(Kw::Yield) if !self.in_generator => {
                self.bump();
                Ok(Expr::Ident(Ident::new(Kw::Yield.as_str(), tok.span)))
            }
            // In module code `await` is reserved everywhere, including inside a
            // `[~Await]` sub-context such as a class field Initializer.
            TokenKind::Keyword(Kw::Await) if !self.in_async && self.module_goal => Err(self
                .err_at(
                    tok.span,
                    "`await` may not be used as an identifier in module code",
                )),
            TokenKind::Keyword(Kw::Await) if !self.in_async => {
                self.bump();
                Ok(Expr::Ident(Ident::new(Kw::Await.as_str(), tok.span)))
            }
            // `import(specifier)` (dynamic import) and `import.meta` (the module
            // meta-property). Both are expression forms accepted in script *and*
            // module code. There is no first-class AST node for either, so we
            // desugar to a node the compiler already understands: a call of / member on the reference
            // `import`. That reference is unbound at runtime, so evaluation fails
            // with a `ReferenceError` — the failure moves from the parse phase to
            // the runtime phase (full dynamic-import semantics are a separate,
            // higher layer that is out of scope here).
            TokenKind::Keyword(Kw::Import) => self.parse_import_expr(tok.span),
            TokenKind::LParen => self.parse_paren(),
            TokenKind::LBracket => self.parse_array(),
            TokenKind::LBrace => self.parse_object(),
            TokenKind::Keyword(Kw::Function) => self.parse_function_expr(false, tok.span),
            TokenKind::Keyword(Kw::Class) => self.parse_class_expr(),
            // `@dec … class { … }` — a decorated class expression.
            TokenKind::At => {
                let decorators = self.parse_decorators()?;
                let mut class = self.parse_class_expr()?;
                if let Expr::Class(c) = &mut class {
                    c.decorators = decorators;
                    c.span = tok.span.to(c.span);
                }
                Ok(class)
            }
            // A bare `#x` — only valid as the left of `#x in obj` (brand check).
            TokenKind::PrivateName => {
                self.bump();
                Ok(Expr::PrivateName(self.private_name(tok), tok.span))
            }
            _ => Err(self.err(format!("unexpected token {:?}", tok.kind))),
        }
    }

    /// Parses an `import` expression: dynamic `import(specifier)` /
    /// `import(specifier, options)` or the `import.meta` meta-property (the
    /// cursor is at the `import` keyword). See the dispatch site in
    /// [`Self::parse_primary`] for why both desugar to a reference named
    /// `import` (a closed evaluator `Expr` match plus no first-class node).
    fn parse_import_expr(&mut self, import_span: Span) -> Result<Expr> {
        self.bump(); // `import`
        let import_ref = Expr::Ident(Ident::new("import", import_span));
        match self.peek() {
            TokenKind::Dot => {
                self.bump(); // `.`
                // After `import.` the valid continuations are the `import.meta`
                // meta-property, and the source-phase / deferred-import call
                // forms `import.source(...)` / `import.defer(...)` (each valid
                // only immediately before `(`). All other `import.<x>` forms are
                // a SyntaxError. `meta`/`source`/`defer` are contextual, so they
                // arrive as identifiers.
                if !self.at(TokenKind::Identifier) {
                    return Err(self.err("expected `meta` after `import.`"));
                }
                let prop = self.peek_tok();
                match prop.ascii_text(self.source) {
                    "meta" => {
                        self.bump(); // `meta`
                        Ok(Expr::Member {
                            object: Box::new(import_ref),
                            property: PropertyKey::Ident("meta".into()),
                            optional: false,
                            span: import_span.to(prop.span),
                        })
                    }
                    kind @ ("source" | "defer") if self.nth_kind(1) == TokenKind::LParen => {
                        // `import.source(specifier)` / `import.defer(specifier)` —
                        // the source-phase / deferred-import proposals. Kept as a
                        // call of the `import.<source|defer>` *member* (NOT a plain
                        // `import()` call) so the evaluator can distinguish it; these
                        // proposals are unimplemented, so it rejects with a
                        // SyntaxError rather than loading the module.
                        self.bump(); // `source` / `defer`
                        let member = Expr::Member {
                            object: Box::new(import_ref),
                            property: PropertyKey::Ident(kind.into()),
                            optional: false,
                            span: import_span.to(prop.span),
                        };
                        let arguments = self.parse_dynamic_import_args()?;
                        let span = import_span.to(self.prev_span());
                        Ok(Expr::Call {
                            callee: Box::new(member),
                            arguments,
                            optional: false,
                            span,
                        })
                    }
                    _ => Err(self.err("expected `meta` after `import.`")),
                }
            }
            // `import(specifier [, options])` — dynamic import.
            TokenKind::LParen => {
                let arguments = self.parse_dynamic_import_args()?;
                let span = import_span.to(self.prev_span());
                Ok(Expr::Call {
                    callee: Box::new(import_ref),
                    arguments,
                    optional: false,
                    span,
                })
            }
            _ => Err(self.err("expected `(` or `.meta` after `import`")),
        }
    }

    /// Parses the argument list of a dynamic import: `( AssignmentExpression
    /// (, AssignmentExpression)? ,? )` — one required specifier, an optional
    /// options argument, and an optional trailing comma. Unlike a general call
    /// argument list, a spread (`...`) argument and an empty list are Syntax
    /// Errors here (per the `ImportCall` grammar).
    fn parse_dynamic_import_args(&mut self) -> Result<Vec<Argument>> {
        self.expect(TokenKind::LParen)?;
        if self.at(TokenKind::RParen) {
            return Err(self.err("dynamic import requires a specifier argument"));
        }
        if self.at(TokenKind::DotDotDot) {
            return Err(self.err("a spread argument is not allowed in dynamic import"));
        }
        let mut args = alloc::vec![Argument::Item(self.without_no_in(Self::parse_assignment)?)];
        // Optional second (options) argument.
        if self.eat(TokenKind::Comma) && !self.at(TokenKind::RParen) {
            if self.at(TokenKind::DotDotDot) {
                return Err(self.err("a spread argument is not allowed in dynamic import"));
            }
            args.push(Argument::Item(self.without_no_in(Self::parse_assignment)?));
            self.eat(TokenKind::Comma); // optional trailing comma
        }
        self.expect(TokenKind::RParen)?;
        Ok(args)
    }

    /// `( Expression )` — no parenthesized-expression node is retained; an
    /// empty `()` is only valid as an arrow head and is rejected here.
    #[inline(never)]
    fn parse_paren(&mut self) -> Result<Expr> {
        self.expect(TokenKind::LParen)?;
        if self.at(TokenKind::RParen) {
            return Err(self.err("unexpected `)` (empty parentheses)"));
        }
        let expr = self.without_no_in(Self::parse_expression)?;
        self.expect(TokenKind::RParen)?;
        // A parenthesized object/array literal is not a valid assignment target
        // (only the bare `{ … }`/`[ … ]` cover reinterprets as a destructuring
        // pattern). Record its span so the assignment parser can reject `({}) = 1`
        // while still accepting `({ a } = x)` (where the parens wrap the whole
        // assignment, not just the object). A nested `(({}))` keeps the marker
        // because the stripped inner is still an object/array literal.
        self.paren_obj_arr_span = match &expr {
            Expr::Object { span, .. } | Expr::Array { span, .. } => Some(*span),
            _ => None,
        };
        self.paren_expr_span = Some(expr.span());
        // Remember the shapes that a *nested* destructuring target may not have
        // once the parens are stripped (see `paren_invalid_target_spans`).
        if matches!(
            &expr,
            Expr::Object { .. } | Expr::Array { .. } | Expr::Assign { .. }
        ) {
            let s = expr.span();
            self.paren_invalid_target_spans.insert((s.start, s.end));
        }
        Ok(expr)
    }

    /// Whether `e`, used as a `DestructuringAssignmentTarget`, was written
    /// parenthesized while being an object/array literal or an assignment — the
    /// early error of `sec-destructuring-assignment-static-semantics-early-errors`
    /// ("If `DestructuringAssignmentTarget` is neither an `ObjectLiteral` nor an
    /// `ArrayLiteral`, it is a Syntax Error if `AssignmentTargetType` is not
    /// simple"; a parenthesized literal or assignment is neither).
    fn is_paren_wrapped(&self, e: &Expr) -> bool {
        let s = e.span();
        matches!(
            e,
            Expr::Object { .. } | Expr::Array { .. } | Expr::Assign { .. }
        ) && self.paren_invalid_target_spans.contains(&(s.start, s.end))
    }

    /// Walks an object/array literal being reinterpreted as an
    /// `AssignmentPattern` and returns the span of the first nested target that
    /// was illegally parenthesized (see [`Self::is_paren_wrapped`]).
    fn find_paren_target(&self, e: &Expr) -> Option<Span> {
        if self.is_paren_wrapped(e) {
            return Some(e.span());
        }
        match e {
            Expr::Array { elements, .. } => elements.iter().find_map(|el| match el {
                ArrayElement::Hole => None,
                ArrayElement::Item(x) | ArrayElement::Spread(x) => self.find_paren_target(x),
            }),
            Expr::Object { members, .. } => members.iter().find_map(|m| match m {
                ObjectMember::Property { value, .. } | ObjectMember::Spread { value, .. } => {
                    self.find_paren_target(value)
                }
                ObjectMember::Accessor { .. } => None,
            }),
            // `[a = 1]`: the element's *target* is the destructuring target; the
            // initializer is an ordinary expression and is not walked.
            Expr::Assign {
                op: AssignOp::Assign,
                target,
                ..
            } => self.find_paren_target(target),
            _ => None,
        }
    }

    #[inline(never)]
    fn parse_array(&mut self) -> Result<Expr> {
        let start = self.expect(TokenKind::LBracket)?.span;
        let mut elements = Vec::new();
        // The first spread element followed by a comma. Valid in an array
        // literal, but an early error if the literal is later reinterpreted as
        // an array assignment pattern (a rest may not be followed by a comma).
        // A trailing comma is otherwise dropped, so we capture it here.
        let mut rest_not_last = None;
        while !self.at(TokenKind::RBracket) {
            if self.at(TokenKind::Comma) {
                self.bump();
                elements.push(ArrayElement::Hole);
                continue;
            }
            // An array literal's contents are `[+In]` even inside a `for` header
            // (where `no_in` is set to disambiguate `for (x in y)`): a default
            // initializer like `[ x = 'a' in {} ]` must accept `in`.
            let dots = self.cur_span();
            let is_spread = self.eat(TokenKind::DotDotDot);
            if is_spread {
                elements.push(ArrayElement::Spread(
                    self.without_no_in(Self::parse_assignment)?,
                ));
            } else {
                elements.push(ArrayElement::Item(
                    self.without_no_in(Self::parse_assignment)?,
                ));
            }
            if !self.at(TokenKind::RBracket) {
                if is_spread && rest_not_last.is_none() {
                    rest_not_last = Some(dots.to(self.prev_span()));
                }
                self.expect(TokenKind::Comma)?;
            }
        }
        let end = self.expect(TokenKind::RBracket)?.span;
        Ok(Expr::Array {
            elements,
            rest_not_last,
            span: start.to(end),
        })
    }

    #[inline(never)]
    fn parse_object(&mut self) -> Result<Expr> {
        let start = self.expect(TokenKind::LBrace)?.span;
        let mut members = Vec::new();
        // An object literal's contents are `[+In]` even inside a `for` header
        // (where `no_in` is set): a value/default like `{ x: y = 'a' in {} }` or
        // shorthand `{ x = 'a' in {} }` must accept `in`.
        // (The first spread member followed by a comma, as in `parse_array`:
        // its last token.)
        let mut rest_not_last = None;
        while !self.at(TokenKind::RBrace) {
            members.push(self.without_no_in(Self::parse_object_member)?);
            if !self.at(TokenKind::RBrace) {
                if rest_not_last.is_none()
                    && matches!(members.last(), Some(ObjectMember::Spread { .. }))
                {
                    rest_not_last = Some(self.prev_span());
                }
                self.expect(TokenKind::Comma)?;
            }
        }
        let end = self.expect(TokenKind::RBrace)?.span;
        Ok(Expr::Object {
            members,
            rest_not_last,
            span: start.to(end),
        })
    }

    #[inline(never)]
    fn parse_object_member(&mut self) -> Result<ObjectMember> {
        let start = self.cur_span();
        if self.eat(TokenKind::DotDotDot) {
            let value = self.parse_assignment()?;
            let span = start.to(value.span());
            return Ok(ObjectMember::Spread {
                value: Box::new(value),
                span,
            });
        }

        // `async method() { … }` / `async *gen() { … }` / `async [expr]() { … }`
        // (when `async` is not itself the property name).
        if self.at(TokenKind::Keyword(Kw::Async))
            && !self.nth_newline(1)
            && !self.modifier_is_name(1)
            // In an object literal, `,`/`:` after `async` mean it is the key.
            && !matches!(self.nth_kind(1), TokenKind::Comma | TokenKind::Colon)
        {
            self.bump(); // `async`
            let is_gen = self.eat(TokenKind::Star);
            let key = self.parse_class_key()?;
            let func = self.parse_method_tail(true, is_gen)?;
            return Ok(ObjectMember::Property {
                key,
                value: Box::new(Expr::Function(Box::new(func))),
                shorthand: false,
                method: true,
                span: start.to(self.prev_span()),
            });
        }

        // `*key() { … }` / `*[expr]() { … }` — a generator method.
        if self.at(TokenKind::Star) {
            self.bump();
            let key = self.parse_class_key()?;
            let func = self.parse_method_tail(false, true)?;
            return Ok(ObjectMember::Property {
                key,
                value: Box::new(Expr::Function(Box::new(func))),
                shorthand: false,
                method: true,
                span: start.to(self.prev_span()),
            });
        }

        // `get key() { … }` / `set key(v) { … }` — accessors. (When `get`/`set`
        // is directly followed by `(`, `:`, or a member terminator it is an
        // ordinary property/method *named* `get`/`set` instead.)
        if let TokenKind::Keyword(kw @ (Kw::Get | Kw::Set)) = self.peek()
            && !matches!(
                self.nth_kind(1),
                TokenKind::LParen
                    | TokenKind::Colon
                    | TokenKind::Comma
                    | TokenKind::RBrace
                    | TokenKind::Eq
            )
        {
            self.bump(); // `get` / `set`
            let key = self.parse_class_key()?;
            let func = self.parse_method_tail(false, false)?;
            return Ok(ObjectMember::Accessor {
                is_getter: kw == Kw::Get,
                key,
                value: func,
                span: start.to(self.prev_span()),
            });
        }

        // Computed key `[expr]: value` or computed method `[expr]() { … }`.
        if self.at(TokenKind::LBracket) {
            self.bump();
            let key_expr = self.without_no_in(Self::parse_assignment)?;
            self.expect(TokenKind::RBracket)?;
            // Computed method shorthand `[expr]() { … }`.
            if self.at(TokenKind::LParen) {
                let func = self.parse_method_tail(false, false)?;
                let span = start.to(self.prev_span());
                return Ok(ObjectMember::Property {
                    key: PropertyKey::Computed(Box::new(key_expr)),
                    value: Box::new(Expr::Function(Box::new(func))),
                    shorthand: false,
                    method: true,
                    span,
                });
            }
            self.expect(TokenKind::Colon)?;
            let value = self.parse_assignment()?;
            let span = start.to(value.span());
            return Ok(ObjectMember::Property {
                key: PropertyKey::Computed(Box::new(key_expr)),
                value: Box::new(value),
                shorthand: false,
                method: false,
                span,
            });
        }

        let tok = self.peek_tok();
        // A literal string/number/bigint key takes `: value` (a data property) or
        // `(…) {…}` (a method) — e.g. `{ 1n: v }` / `{ 1n() {} }`. A BigInt key is
        // ToString of its value (`1n` → `"1"`), a canonical property name.
        if matches!(
            tok.kind,
            TokenKind::String | TokenKind::Number | TokenKind::BigInt
        ) {
            self.bump();
            let key = match tok.kind {
                TokenKind::String => PropertyKey::Str(
                    cook::string_property_key(tok.text(self.source), tok.span)?.into(),
                ),
                TokenKind::BigInt => {
                    PropertyKey::Str(cook::bigint_property_key(tok.ascii_text(self.source)).into())
                }
                _ => PropertyKey::Number(cook::number(tok.ascii_text(self.source))),
            };
            // `key() { … }` — a method with a literal key.
            if self.at(TokenKind::LParen) {
                let func = self.parse_method_tail(false, false)?;
                let span = start.to(self.prev_span());
                return Ok(ObjectMember::Property {
                    key,
                    value: Box::new(Expr::Function(Box::new(func))),
                    shorthand: false,
                    method: true,
                    span,
                });
            }
            self.expect(TokenKind::Colon)?;
            let value = self.parse_assignment()?;
            let span = start.to(value.span());
            return Ok(ObjectMember::Property {
                key,
                value: Box::new(value),
                shorthand: false,
                method: false,
                span,
            });
        }

        // Identifier-name key: either `name: value` (any IdentifierName) or the
        // shorthand `{ name }` (only a real identifier reference).
        let (name, can_shorthand): (Box<str>, bool) = match tok.kind {
            TokenKind::Identifier => (self.ident_name(tok).into(), true),
            TokenKind::Keyword(kw) if self.keyword_is_binding_ident(kw) => {
                (kw.as_str().into(), true)
            }
            TokenKind::Keyword(kw) => (kw.as_str().into(), false),
            _ => return Err(self.err(format!("expected a property key, found {:?}", tok.kind))),
        };
        self.bump();

        // Method shorthand `name() { … }` (getters/setters/async/generator
        // object methods are added later).
        if self.at(TokenKind::LParen) {
            let func = self.parse_method_tail(false, false)?;
            let span = start.to(self.prev_span());
            return Ok(ObjectMember::Property {
                key: PropertyKey::Ident(name),
                value: Box::new(Expr::Function(Box::new(func))),
                shorthand: false,
                method: true,
                span,
            });
        }

        if self.eat(TokenKind::Colon) {
            let value = self.parse_assignment()?;
            let span = start.to(value.span());
            return Ok(ObjectMember::Property {
                key: PropertyKey::Ident(name),
                value: Box::new(value),
                shorthand: false,
                method: false,
                span,
            });
        }

        if !can_shorthand {
            return Err(self.err_at(
                tok.span,
                "reserved word cannot be used as a shorthand property",
            ));
        }
        // A shorthand is an `IdentifierReference`, so an escaped reserved word
        // (`{ if }`) is a Syntax Error even though it is a valid IdentifierName
        // as a key (`{ if: x }`).
        self.checked_ident_name(tok)?;
        let ident_expr = Expr::Ident(Ident::new(name.clone(), tok.span));
        // CoverInitializedName `{ name = default }` — only meaningful when the
        // object is reinterpreted as a destructuring assignment target; the
        // default lives in the property value as an assignment expression.
        if self.eat(TokenKind::Eq) {
            let default = self.parse_assignment()?;
            let span = start.to(default.span());
            return Ok(ObjectMember::Property {
                key: PropertyKey::Ident(name),
                value: Box::new(Expr::Assign {
                    op: crate::ast::AssignOp::Assign,
                    target: Box::new(ident_expr),
                    value: Box::new(default),
                    paren_target: false,
                    span,
                }),
                shorthand: true,
                method: false,
                span,
            });
        }
        // Shorthand `{ name }`.
        Ok(ObjectMember::Property {
            key: PropertyKey::Ident(name),
            value: Box::new(ident_expr),
            shorthand: true,
            method: false,
            span: tok.span,
        })
    }

    // --- templates ------------------------------------------------------

    /// Parses a template literal starting at a `NoSubstitutionTemplate` or
    /// `TemplateHead` token (the substitutions are full expressions).
    ///
    /// `tagged` selects the early-error policy for escape sequences: an
    /// *untagged* template with an invalid escape (`` `\x0` ``, `` `\u` ``,
    /// `` `\8` ``, `` `\00` ``, …) is a Syntax Error, whereas a *tagged*
    /// template tolerates such escapes (the cooked value becomes `undefined`,
    /// only the `raw` strings are observable). See
    /// `cook::validate_template_escapes`.
    fn parse_template_literal(&mut self, tagged: bool) -> Result<TemplateLiteral> {
        let start = self.cur_span();
        let mut quasis = Vec::new();
        let mut expressions = Vec::new();

        let head = self.bump();
        if head.kind == TokenKind::NoSubstitutionTemplate {
            quasis.push(self.template_element(head, TemplatePart::NoSub, tagged)?);
            return Ok(TemplateLiteral {
                quasis,
                expressions,
                span: start.to(head.span),
            });
        }
        // TemplateHead.
        quasis.push(self.template_element(head, TemplatePart::Head, tagged)?);
        loop {
            expressions.push(self.without_no_in(Self::parse_expression)?);
            let part = self.bump();
            match part.kind {
                TokenKind::TemplateMiddle => {
                    quasis.push(self.template_element(part, TemplatePart::Middle, tagged)?);
                }
                TokenKind::TemplateTail => {
                    quasis.push(self.template_element(part, TemplatePart::Tail, tagged)?);
                    return Ok(TemplateLiteral {
                        quasis,
                        expressions,
                        span: start.to(part.span),
                    });
                }
                _ => {
                    return Err(self.err_at(
                        part.span,
                        format!("expected a template continuation, found {:?}", part.kind),
                    ));
                }
            }
        }
    }

    /// Extracts the raw and cooked text of one template segment, stripping the
    /// surrounding delimiters according to which part it is.
    ///
    /// For an *untagged* template (`tagged == false`) an invalid escape in the
    /// segment is an early Syntax Error; a *tagged* template tolerates it and
    /// records `cooked: None`.
    fn template_element(
        &self,
        tok: Token,
        part: TemplatePart,
        tagged: bool,
    ) -> Result<TemplateElement> {
        let text = tok.text(self.source);
        let inner = match part {
            // `` `…` ``  and  `}…` ``  drop one delimiter each side / end.
            TemplatePart::NoSub | TemplatePart::Tail => &text[1..text.len() - 1],
            // `` `…${ ``  and  `}…${ ``  drop one leading and the trailing `${`.
            TemplatePart::Head | TemplatePart::Middle => &text[1..text.len() - 2],
        };
        // Line-terminator normalization (ECMA-262 TRV/TV): a `<CR><LF>` or a lone
        // `<CR>` in a template becomes a single `<LF>` in *both* the raw and cooked
        // values (`<LF>`/`<LS>`/`<PS>` are left as-is). So `` String.raw`\r\n` ``
        // over literal CRLF/CR source yields "\n", not the original bytes.
        let normalized;
        let inner: &[u8] = if inner.contains(&b'\r') {
            normalized = normalize_line_terminators(inner);
            &normalized
        } else {
            inner
        };
        // A segment with an escape that is not a valid TemplateEscapeSequence
        // (legacy octal, `\8`/`\9`, malformed `\x`/`\u`) has no cooked value:
        // an *untagged* template makes it an early SyntaxError, while a *tagged*
        // template tolerates it and records `cooked: None` (TV = undefined), the
        // `.raw` value staying present.
        if let Err(e) = cook::validate_template_escapes(inner, tok.span) {
            if !tagged {
                return Err(e);
            }
            return Ok(TemplateElement {
                raw: crate::wtf8::to_string_lossy(inner).into(),
                cooked: None,
                span: tok.span,
            });
        }
        let cooked = cook::decode_escapes(inner, tok.span).ok().map(Into::into);
        Ok(TemplateElement {
            raw: crate::wtf8::to_string_lossy(inner).into(),
            cooked,
            span: tok.span,
        })
    }

    // --- helpers --------------------------------------------------------

    /// Runs `f` with `no_in` cleared (e.g. inside brackets/parens, where a
    /// `for`-header's `in` restriction does not apply), restoring it after.
    fn without_no_in<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let saved = self.no_in;
        self.no_in = false;
        let r = f(self);
        self.no_in = saved;
        r
    }

    /// Runs `f` with `no_in` set, so a top-level `in` is *not* taken as a
    /// relational operator — used while parsing a `for`-loop header, where a
    /// bare `in` introduces a `for-in` loop instead.
    fn with_no_in<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let saved = self.no_in;
        self.no_in = true;
        let r = f(self);
        self.no_in = saved;
        r
    }

    /// Parses a `yield` / `yield*` expression (the caller has checked we are in
    /// a generator and the cursor is at `yield`).
    #[inline(never)]
    fn parse_yield(&mut self) -> Result<Expr> {
        let start = self.bump().span; // `yield`
        // `yield [no LineTerminator here] * AssignmentExpression` — a line
        // terminator between `yield` and `*` is a Syntax Error (it is not ASI'd
        // into `yield; *expr`).
        if self.at(TokenKind::Star) && self.nth_newline(0) {
            return Err(self.err("no line terminator is allowed between `yield` and `*`"));
        }
        let delegate = self.eat(TokenKind::Star);
        // `yield*` always takes an operand; bare `yield` takes one unless a line
        // terminator or an expression-terminating token follows.
        let argument = if delegate || self.yield_has_argument() {
            Some(Box::new(self.parse_assignment()?))
        } else {
            None
        };
        let span = start.to(self.prev_span());
        Ok(Expr::Yield {
            argument,
            delegate,
            span,
        })
    }

    /// Whether a bare `yield` is followed by an operand.
    fn yield_has_argument(&self) -> bool {
        if self.peek_tok().newline_before {
            return false;
        }
        !matches!(
            self.peek(),
            TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace
                | TokenKind::Comma
                | TokenKind::Semicolon
                | TokenKind::Colon
                // The `}` closing a template substitution comes back as the
                // continuation of the template (`` `1${ yield }3` ``), so a bare
                // `yield` ends there just as it does at a plain `}`.
                | TokenKind::TemplateMiddle
                | TokenKind::TemplateTail
                | TokenKind::Eof
        )
    }

    /// Runs `f` with the generator/async context set to the given values
    /// (used when entering a function/method body), restoring them afterward.
    pub(crate) fn in_function_context<T>(
        &mut self,
        is_generator: bool,
        is_async: bool,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let saved = (self.in_generator, self.in_async);
        self.in_generator = is_generator;
        self.in_async = is_async;
        let r = f(self);
        (self.in_generator, self.in_async) = saved;
        r
    }
}

/// Whether `name` is an *always-reserved* ECMAScript keyword — one that is
/// reserved in every context (so it may never be an identifier, even spelled
/// with a Unicode escape). The strict-mode-only reserved words and the
/// contextual keywords (`async`, `let`, `yield`, `await`, …) are deliberately
/// excluded: their identifier-vs-keyword status is position/mode dependent and
/// is handled elsewhere.
fn is_always_reserved_word(name: &str) -> bool {
    matches!(
        Kw::from_str(name),
        Some(kw)
            if !kw.is_contextual()
                && !matches!(
                    kw,
                    Kw::Let
                        | Kw::Static
                        | Kw::Yield
                        | Kw::Await
                        | Kw::Implements
                        | Kw::Interface
                        | Kw::Package
                        | Kw::Private
                        | Kw::Protected
                        | Kw::Public
                )
    )
}

/// Builds an `Expr::Binary` with a span covering both operands.
fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
    let span = left.span().to(right.span());
    Expr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
        span,
    }
}

/// Builds an `Expr::Logical` with a span covering both operands.
fn logical(op: LogicalOp, left: Expr, right: Expr) -> Expr {
    let span = left.span().to(right.span());
    Expr::Logical {
        op,
        left: Box::new(left),
        right: Box::new(right),
        span,
    }
}

/// Maps an assignment-operator token to its [`AssignOp`].
fn assign_op(kind: TokenKind) -> Option<AssignOp> {
    Some(match kind {
        TokenKind::Eq => AssignOp::Assign,
        TokenKind::PlusEq => AssignOp::AddAssign,
        TokenKind::MinusEq => AssignOp::SubAssign,
        TokenKind::StarEq => AssignOp::MulAssign,
        TokenKind::SlashEq => AssignOp::DivAssign,
        TokenKind::PercentEq => AssignOp::ModAssign,
        TokenKind::StarStarEq => AssignOp::ExpAssign,
        TokenKind::ShlEq => AssignOp::ShlAssign,
        TokenKind::ShrEq => AssignOp::ShrAssign,
        TokenKind::UshrEq => AssignOp::UshrAssign,
        TokenKind::AmpEq => AssignOp::BitAndAssign,
        TokenKind::PipeEq => AssignOp::BitOrAssign,
        TokenKind::CaretEq => AssignOp::BitXorAssign,
        TokenKind::AmpAmpEq => AssignOp::AndAssign,
        TokenKind::PipePipeEq => AssignOp::OrAssign,
        TokenKind::QuestionQuestionEq => AssignOp::NullishAssign,
        _ => return None,
    })
}

/// Maps `++` / `--` tokens to an [`UpdateOp`].
fn update_op(kind: TokenKind) -> Option<UpdateOp> {
    match kind {
        TokenKind::PlusPlus => Some(UpdateOp::Inc),
        TokenKind::MinusMinus => Some(UpdateOp::Dec),
        _ => None,
    }
}

/// Rewrites `<CR><LF>` and a lone `<CR>` to a single `<LF>` (ECMA-262 TRV/TV
/// line-terminator normalization in template segments). `\r` is ASCII and a
/// WTF-8 continuation byte is always ≥ 0x80, so the byte-wise scan can never
/// split a multi-byte code point.
fn normalize_line_terminators(inner: &[u8]) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == b'\r' {
            out.push(b'\n');
            i += if inner.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    out
}

/// Splits a regex token's text `/pattern/flags` into its pattern and flags.
/// The closing slash is the last `/` in the token, since flag characters never
/// include `/`.
fn split_regex(text: &[u8]) -> (&[u8], &[u8]) {
    let close = text
        .iter()
        .rposition(|b| *b == b'/')
        .unwrap_or(text.len() - 1);
    (&text[1..close], &text[close + 1..])
}

/// Which segment of a template literal a token represents (controls delimiter
/// stripping).
#[derive(Clone, Copy)]
enum TemplatePart {
    NoSub,
    Head,
    Middle,
    Tail,
}
