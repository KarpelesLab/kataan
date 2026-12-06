//! Static detection of a CommonJS module's **named exports** (ROADMAP §4.2),
//! so `import { a } from "./lib.cjs"` can bind `a`.
//!
//! An ES module's export names must be known before any code runs, but a
//! CommonJS module only builds `module.exports` when it executes. Like Node,
//! this scans the source for the common shapes instead of running it:
//!
//! - `exports.a = …`, `exports["a"] = …`, `module.exports.a = …`
//! - `Object.defineProperty(exports, "a", …)` (also on `module.exports`)
//! - `module.exports = { a, b: …, "c": …, d() {} }`
//! - re-exports: `module.exports = require("./x")`, `...require("./x")`
//!   inside that object literal, and the transpiler helpers
//!   `__exportStar(require("./x"), exports)` / `__export(require("./x"))`.
//!
//! Detection is best-effort: anything else is still reachable through the
//! `default` export (which is always `module.exports`).

use crate::lexer::{Lexer, Token, TokenKind};
use alloc::string::String;
use alloc::vec::Vec;

/// What a scan found.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct CjsExports {
    /// Export names, in first-seen order, without duplicates.
    pub names: Vec<String>,
    /// Specifiers of modules whose exports are re-exported.
    pub reexports: Vec<String>,
}

impl CjsExports {
    fn name(&mut self, n: String) {
        if !self.names.contains(&n) {
            self.names.push(n);
        }
    }
}

struct Scan<'a> {
    toks: Vec<Token>,
    src: &'a [u8],
}

impl Scan<'_> {
    fn kind(&self, i: usize) -> Option<TokenKind> {
        self.toks.get(i).map(|t| t.kind)
    }

    fn text(&self, i: usize) -> &[u8] {
        self.toks.get(i).map_or(&[][..], |t| t.text(self.src))
    }

    fn is_id(&self, i: usize, name: &str) -> bool {
        self.kind(i) == Some(TokenKind::Identifier) && self.text(i) == name.as_bytes()
    }

    fn is(&self, i: usize, k: TokenKind) -> bool {
        self.kind(i) == Some(k)
    }

    /// An identifier or keyword used as a property name.
    fn prop_name(&self, i: usize) -> Option<String> {
        match self.kind(i)? {
            TokenKind::Identifier | TokenKind::Keyword(_) => {
                core::str::from_utf8(self.text(i)).ok().map(String::from)
            }
            _ => None,
        }
    }

    /// A string literal's value (escape-free literals only).
    fn str_lit(&self, i: usize) -> Option<String> {
        if !self.is(i, TokenKind::String) {
            return None;
        }
        let t = self.text(i);
        let inner = t.get(1..t.len().checked_sub(1)?)?;
        if inner.contains(&b'\\') {
            return None;
        }
        core::str::from_utf8(inner).ok().map(String::from)
    }

    /// Whether token `i` is not the property part of a member access.
    fn not_member(&self, i: usize) -> bool {
        i == 0
            || !matches!(
                self.kind(i - 1),
                Some(TokenKind::Dot | TokenKind::QuestionDot)
            )
    }

    /// `require("x")` at `i`: its specifier.
    fn require_call(&self, i: usize) -> Option<String> {
        if self.is_id(i, "require")
            && self.is(i + 1, TokenKind::LParen)
            && self.is(i + 3, TokenKind::RParen)
        {
            self.str_lit(i + 2)
        } else {
            None
        }
    }

    /// `.a =` or `["a"] =` at `j`: the assigned name.
    fn member_assign(&self, j: usize) -> Option<String> {
        if self.is(j, TokenKind::Dot) && self.is(j + 2, TokenKind::Eq) {
            return self.prop_name(j + 1);
        }
        if self.is(j, TokenKind::LBracket)
            && self.is(j + 2, TokenKind::RBracket)
            && self.is(j + 3, TokenKind::Eq)
        {
            return self.str_lit(j + 1);
        }
        None
    }

    /// The token after an `exports` / `module.exports` reference at `j`, if
    /// one starts there.
    fn exports_ref(&self, j: usize) -> Option<usize> {
        if self.is_id(j, "exports") {
            Some(j + 1)
        } else if self.is_id(j, "module")
            && self.is(j + 1, TokenKind::Dot)
            && self.text(j + 2) == b"exports"
        {
            Some(j + 3)
        } else {
            None
        }
    }

    /// The top-level keys of the object literal opening at `j`.
    fn object_literal(&self, j: usize, out: &mut CjsExports) {
        let mut depth = 0u32;
        let mut want_key = true;
        let mut k = j + 1;
        while let Some(kind) = self.kind(k) {
            if depth == 0 && want_key {
                want_key = false;
                if kind == TokenKind::DotDotDot {
                    if let Some(s) = self.require_call(k + 1) {
                        out.reexports.push(s);
                    }
                } else {
                    // `get x() {}` / `async x() {}`: the name follows the modifier.
                    let at = if matches!(self.text(k), b"get" | b"set" | b"async")
                        && self
                            .prop_name(k + 1)
                            .or_else(|| self.str_lit(k + 1))
                            .is_some()
                    {
                        k + 1
                    } else {
                        k
                    };
                    let name = self.prop_name(at).or_else(|| self.str_lit(at));
                    if let Some(name) = name
                        && matches!(
                            self.kind(at + 1),
                            Some(
                                TokenKind::Comma
                                    | TokenKind::RBrace
                                    | TokenKind::Colon
                                    | TokenKind::LParen
                            )
                        )
                    {
                        out.name(name);
                    }
                }
            }
            match kind {
                TokenKind::LBrace
                | TokenKind::LBracket
                | TokenKind::LParen
                | TokenKind::TemplateHead => depth += 1,
                TokenKind::RBrace if depth == 0 => return,
                TokenKind::RBrace
                | TokenKind::RBracket
                | TokenKind::RParen
                | TokenKind::TemplateTail => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Comma if depth == 0 => want_key = true,
                TokenKind::Eof => return,
                _ => {}
            }
            k += 1;
        }
    }
}

/// Scans CommonJS `source` for its export names and re-exports. A source the
/// lexer cannot tokenize yields nothing (the module still has `default`).
#[must_use]
pub fn detect(source: &str) -> CjsExports {
    let mut out = CjsExports::default();
    // A hashbang line is only legal at the very start; the lexer handles it.
    let Ok(toks) = Lexer::new(source).tokenize() else {
        return out;
    };
    let s = Scan {
        toks,
        src: source.as_bytes(),
    };
    for i in 0..s.toks.len() {
        // `__exportStar` is often reached as a member (`tslib.__exportStar(…)`).
        if (s.is_id(i, "__exportStar") || (s.not_member(i) && s.is_id(i, "__export")))
            && s.is(i + 1, TokenKind::LParen)
            && let Some(spec) = s.require_call(i + 2)
        {
            out.reexports.push(spec);
            continue;
        }
        if !s.not_member(i) {
            continue;
        }
        if s.is_id(i, "exports") {
            if let Some(n) = s.member_assign(i + 1) {
                out.name(n);
            }
        } else if s.is_id(i, "module") && s.is(i + 1, TokenKind::Dot) && s.text(i + 2) == b"exports"
        {
            if s.is(i + 3, TokenKind::Eq) {
                if let Some(spec) = s.require_call(i + 4) {
                    out.reexports.push(spec);
                } else if s.is(i + 4, TokenKind::LBrace) {
                    s.object_literal(i + 4, &mut out);
                }
            } else if let Some(n) = s.member_assign(i + 3) {
                out.name(n);
            }
        } else if s.is_id(i, "Object")
            && s.is(i + 1, TokenKind::Dot)
            && s.is_id(i + 2, "defineProperty")
            && s.is(i + 3, TokenKind::LParen)
            && let Some(j) = s.exports_ref(i + 4)
            && s.is(j, TokenKind::Comma)
            && let Some(n) = s.str_lit(j + 1)
        {
            out.name(n);
        }
    }
    out.names.retain(|n| n != "default");
    out.reexports.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::detect;

    #[test]
    fn finds_assignment_shapes() {
        let e = detect(
            "exports.a = 1; exports['b-c'] = 2; module.exports.d = 3; foo.exports.no = 4;\n\
             Object.defineProperty(exports, 'e', { get() {} }); exports.default = 5; exports.a = 6;",
        );
        assert_eq!(e.names, ["a", "b-c", "d", "e"]);
        assert!(e.reexports.is_empty());
    }

    #[test]
    fn finds_object_literal_and_reexports() {
        let e = detect(
            "module.exports = { x, y: f(1, {z: 2}), 'q': [1,2], m() { return {n: 1}; }, get g() {}, ...require('./s') };",
        );
        assert_eq!(e.names, ["x", "y", "q", "m", "g"]);
        assert_eq!(e.reexports, ["./s"]);
        let e = detect("module.exports = require('./other');");
        assert_eq!(e.reexports, ["./other"]);
        let e = detect("tslib_1.__exportStar(require(\"./t\"), exports);");
        assert_eq!(e.reexports, ["./t"]);
    }
}
