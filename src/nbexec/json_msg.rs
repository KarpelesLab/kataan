//! The message of `JSON.parse`'s `SyntaxError`, worded as V8's: what was
//! expected (or found) at which position, `in JSON at position 7 (line 1
//! column 8)`, or the unexpected character with some of the text around it
//! (`Unexpected token ']', "[1,]" is not valid JSON`).
//!
//! The parsers report only that the text is not JSON; once one has failed,
//! [`syntax_message`] scans the text again — the grammar alone, building
//! nothing — to find the first error and describe it. Nothing here runs for
//! valid JSON.
//!
//! Pure, safe `alloc`-only Rust.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Characters of context shown on each side of an unexpected one.
const CONTEXT: usize = 10;

/// What went wrong where (a position in UTF-16 code units).
enum Fault {
    /// The text ended where a value was due.
    End,
    /// An unexpected character.
    Token(usize),
    /// A described failure at a position.
    At(&'static str, usize),
    /// Text after the value.
    Trailing(usize),
}

struct Scan<'a> {
    s: &'a [u16],
    i: usize,
}

impl Scan<'_> {
    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(0x20 | 0x09 | 0x0a | 0x0d)) {
            self.i += 1;
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.i;
        while matches!(self.peek(), Some(0x30..=0x39)) {
            self.i += 1;
        }
        self.i - start
    }

    fn literal(&mut self, word: &[u8]) -> Result<(), Fault> {
        for &b in word {
            match self.peek() {
                None => return Err(Fault::End),
                Some(c) if c == u16::from(b) => self.i += 1,
                Some(_) => return Err(Fault::Token(self.i)),
            }
        }
        Ok(())
    }

    fn string(&mut self) -> Result<(), Fault> {
        self.i += 1;
        loop {
            match self.peek() {
                None => return Err(Fault::At("Unterminated string", self.i)),
                Some(0x22) => {
                    self.i += 1;
                    return Ok(());
                }
                Some(0x5c) => {
                    self.i += 1;
                    match self.peek() {
                        None => return Err(Fault::End),
                        Some(0x22 | 0x5c | 0x2f | 0x62 | 0x66 | 0x6e | 0x72 | 0x74) => self.i += 1,
                        Some(0x75) => {
                            self.i += 1;
                            for _ in 0..4 {
                                match self.peek() {
                                    Some(c) if c < 0x80 && (c as u8).is_ascii_hexdigit() => {
                                        self.i += 1;
                                    }
                                    _ => return Err(Fault::At("Bad Unicode escape", self.i)),
                                }
                            }
                        }
                        Some(_) => return Err(Fault::At("Bad escaped character", self.i)),
                    }
                }
                Some(c) if c < 0x20 => {
                    return Err(Fault::At("Bad control character in string literal", self.i));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    fn number(&mut self) -> Result<(), Fault> {
        if self.peek() == Some(0x2d) {
            self.i += 1;
            if !matches!(self.peek(), Some(0x30..=0x39)) {
                return Err(Fault::At("No number after minus sign", self.i));
            }
        }
        if self.peek() == Some(0x30) {
            self.i += 1;
            if matches!(self.peek(), Some(0x30..=0x39)) {
                return Err(Fault::Token(self.i));
            }
        } else {
            self.digits();
        }
        if self.peek() == Some(0x2e) {
            self.i += 1;
            if self.digits() == 0 {
                return Err(Fault::At("Unterminated fractional number", self.i));
            }
        }
        if matches!(self.peek(), Some(0x65 | 0x45)) {
            self.i += 1;
            if matches!(self.peek(), Some(0x2b | 0x2d)) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return Err(Fault::At("Exponent part is missing a number", self.i));
            }
        }
        Ok(())
    }

    /// One value (iteratively: nesting is a stack of `{` / `[`).
    fn value(&mut self) -> Result<(), Fault> {
        let mut open: Vec<u16> = Vec::new();
        loop {
            // A value.
            self.ws();
            match self.peek() {
                None => return Err(Fault::End),
                Some(0x7b) => {
                    self.i += 1;
                    self.ws();
                    if self.peek() == Some(0x7d) {
                        self.i += 1;
                    } else {
                        if self.peek() != Some(0x22) {
                            return Err(Fault::At("Expected property name or '}'", self.i));
                        }
                        self.member_key()?;
                        open.push(0x7b);
                        continue;
                    }
                }
                Some(0x5b) => {
                    self.i += 1;
                    self.ws();
                    if self.peek() == Some(0x5d) {
                        self.i += 1;
                    } else {
                        open.push(0x5b);
                        continue;
                    }
                }
                Some(0x22) => self.string()?,
                Some(0x2d | 0x30..=0x39) => self.number()?,
                Some(0x74) => self.literal(b"true")?,
                Some(0x66) => self.literal(b"false")?,
                Some(0x6e) => self.literal(b"null")?,
                Some(_) => return Err(Fault::Token(self.i)),
            }
            // After a value: close what it completes.
            loop {
                let Some(&top) = open.last() else {
                    return Ok(());
                };
                self.ws();
                let (close, expected) = if top == 0x7b {
                    (0x7d, "Expected ',' or '}' after property value")
                } else {
                    (0x5d, "Expected ',' or ']' after array element")
                };
                match self.peek() {
                    Some(0x2c) => {
                        self.i += 1;
                        if top == 0x7b {
                            self.ws();
                            if self.peek() != Some(0x22) {
                                return Err(Fault::At(
                                    "Expected double-quoted property name",
                                    self.i,
                                ));
                            }
                            self.member_key()?;
                        }
                        break;
                    }
                    Some(c) if c == close => {
                        self.i += 1;
                        open.pop();
                    }
                    _ => return Err(Fault::At(expected, self.i)),
                }
            }
        }
    }

    /// A member's key and its `:` (at the key's `"`).
    fn member_key(&mut self) -> Result<(), Fault> {
        self.string()?;
        self.ws();
        if self.peek() != Some(0x3a) {
            return Err(Fault::At("Expected ':' after property name", self.i));
        }
        self.i += 1;
        Ok(())
    }
}

/// V8's message for the `SyntaxError` of `JSON.parse` over `text` (WTF-8),
/// or `None` when the text is JSON after all.
#[must_use]
pub(crate) fn syntax_message(text: &[u8]) -> Option<String> {
    let s: Vec<u16> = crate::wtf8::utf16_units(text).collect();
    let mut sc = Scan { s: &s, i: 0 };
    let fault = match sc.value() {
        Err(f) => f,
        Ok(()) => {
            sc.ws();
            if sc.i == s.len() {
                return None;
            }
            Fault::Trailing(sc.i)
        }
    };
    let place = |pos: usize| {
        let line = 1 + s[..pos].iter().filter(|&&c| c == 0x0a).count();
        let col = 1 + pos
            - s[..pos]
                .iter()
                .rposition(|&c| c == 0x0a)
                .map_or(0, |p| p + 1);
        format!("at position {pos} (line {line} column {col})")
    };
    let at = |what: &str, pos: usize| format!("{what} in JSON {}", place(pos));
    Some(match fault {
        Fault::End => String::from("Unexpected end of JSON input"),
        Fault::At(what, pos) => at(what, pos),
        Fault::Trailing(pos) => format!(
            "Unexpected non-whitespace character after JSON {}",
            place(pos)
        ),
        Fault::Token(pos) => match s[pos] {
            0x2d | 0x30..=0x39 => at("Unexpected number", pos),
            0x22 => at("Unexpected string", pos),
            c => {
                let whole = String::from_utf16_lossy(&s);
                if matches!(
                    whole.as_str(),
                    "NaN" | "Infinity" | "undefined" | "[object Object]"
                ) {
                    return Some(format!("\"{whole}\" is not valid JSON"));
                }
                let ch = String::from_utf16_lossy(&[c]);
                let n = s.len();
                if n < 2 * CONTEXT + 1 {
                    format!("Unexpected token '{ch}', \"{whole}\" is not valid JSON")
                } else if pos < CONTEXT {
                    let part = String::from_utf16_lossy(&s[..pos + CONTEXT]);
                    format!("Unexpected token '{ch}', \"{part}\"... is not valid JSON")
                } else if pos < n - CONTEXT {
                    let part = String::from_utf16_lossy(&s[pos - CONTEXT..pos + CONTEXT]);
                    format!("Unexpected token '{ch}', ...\"{part}\"... is not valid JSON")
                } else {
                    let part = String::from_utf16_lossy(&s[pos - CONTEXT..]);
                    format!("Unexpected token '{ch}', ...\"{part}\" is not valid JSON")
                }
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use super::syntax_message;

    #[test]
    fn worded_as_v8() {
        for (text, want) in [
            ("", "Unexpected end of JSON input"),
            (
                "{",
                "Expected property name or '}' in JSON at position 1 (line 1 column 2)",
            ),
            ("[", "Unexpected end of JSON input"),
            (
                "{\"a\":1,}",
                "Expected double-quoted property name in JSON at position 7 (line 1 column 8)",
            ),
            (
                "[1 2]",
                "Expected ',' or ']' after array element in JSON at position 3 (line 1 column 4)",
            ),
            ("[1,]", "Unexpected token ']', \"[1,]\" is not valid JSON"),
            (
                "01",
                "Unexpected number in JSON at position 1 (line 1 column 2)",
            ),
            (
                "1.e",
                "Unterminated fractional number in JSON at position 2 (line 1 column 3)",
            ),
            (
                "\"a\\u12g4\"",
                "Bad Unicode escape in JSON at position 6 (line 1 column 7)",
            ),
            ("trux", "Unexpected token 'x', \"trux\" is not valid JSON"),
            ("undefined", "\"undefined\" is not valid JSON"),
            (
                "{\"a\":1}\n\n  x",
                "Unexpected non-whitespace character after JSON at position 11 (line 3 column 3)",
            ),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "Unexpected token 'a', \"abcdefghij\"... is not valid JSON",
            ),
            (
                "[1,2,3,4,5,6,7,8,9,10,11,x]",
                "Unexpected token 'x', ...\"8,9,10,11,x]\" is not valid JSON",
            ),
            (
                "{\"a\":[1,2}",
                "Expected ',' or ']' after array element in JSON at position 9 (line 1 column 10)",
            ),
        ] {
            assert_eq!(
                syntax_message(text.as_bytes()).as_deref(),
                Some(want),
                "{text:?}"
            );
        }
        assert_eq!(syntax_message(b"[1, {\"a\": [true, null]}]"), None);
    }
}
