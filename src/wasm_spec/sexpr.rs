//! The WebAssembly text format's lexical layer: tokens grouped into
//! S-expressions (lists, atoms, strings), with nested block comments, the
//! string escape set and the token-boundary rules of the spec grammar.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// An S-expression node.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Sx {
    /// A parenthesized list, with the 1-based source line of its `(`.
    List(Vec<Sx>, u32),
    /// A bare token: keyword, identifier (`$…`) or number.
    Atom(String),
    /// A (decoded) string literal.
    Str(Vec<u8>),
}

impl Sx {
    pub(crate) fn atom(&self) -> Option<&str> {
        match self {
            Sx::Atom(a) => Some(a),
            _ => None,
        }
    }

    pub(crate) fn list(&self) -> Option<&[Sx]> {
        match self {
            Sx::List(l, _) => Some(l),
            _ => None,
        }
    }

    /// The head keyword of a list (`(head …)`).
    pub(crate) fn head(&self) -> Option<&str> {
        self.list().and_then(|l| l.first()).and_then(Sx::atom)
    }

    pub(crate) fn line(&self) -> u32 {
        match self {
            Sx::List(_, l) => *l,
            _ => 0,
        }
    }
}

/// The deepest list nesting [`parse`] accepts. Everything over the tree
/// recurses (the WAT encoder's folded instructions, and dropping the tree
/// itself), so a bound keeps hostile input off the native stack's end; the
/// spec suite nests at most a few dozen deep.
pub(crate) const MAX_DEPTH: usize = 1000;

fn is_idchar(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'<'
                | b'='
                | b'>'
                | b'?'
                | b'@'
                | b'\\'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Parses source text into its top-level S-expressions.
pub(crate) fn parse(src: &str) -> Result<Vec<Sx>, String> {
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1u32;
    let mut stack: Vec<(Vec<Sx>, u32)> = Vec::new();
    let mut top: Vec<Sx> = Vec::new();
    // Whether the previous token was an atom or string that must be followed
    // by a separator (whitespace, paren, comment).
    let mut need_sep = false;
    while i < b.len() {
        let c = b[i];
        match c {
            b' ' | b'\t' | b'\r' => {
                i += 1;
                need_sep = false;
            }
            b'\n' => {
                i += 1;
                line += 1;
                need_sep = false;
            }
            b';' if b.get(i + 1) == Some(&b';') => {
                while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
                need_sep = false;
            }
            b'(' if b.get(i + 1) == Some(&b';') => {
                let mut depth = 1;
                i += 2;
                while depth > 0 {
                    if i + 1 >= b.len() {
                        return Err(String::from("unclosed comment"));
                    }
                    if b[i] == b'(' && b[i + 1] == b';' {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b';' && b[i + 1] == b')' {
                        depth -= 1;
                        i += 2;
                    } else {
                        if b[i] == b'\n' {
                            line += 1;
                        }
                        i += 1;
                    }
                }
                need_sep = false;
            }
            b'(' => {
                if stack.len() >= MAX_DEPTH {
                    return Err(String::from("nesting too deep"));
                }
                stack.push((Vec::new(), line));
                i += 1;
                need_sep = false;
            }
            b')' => {
                let (list, l) = stack.pop().ok_or("unexpected token ')'")?;
                let node = Sx::List(list, l);
                match stack.last_mut() {
                    Some((p, _)) => p.push(node),
                    None => top.push(node),
                }
                i += 1;
                need_sep = false;
            }
            b'"' => {
                if need_sep {
                    return Err(String::from("unknown operator"));
                }
                let (bytes, next) = string(b, i)?;
                i = next;
                push(&mut stack, &mut top, Sx::Str(bytes));
                need_sep = true;
            }
            _ if is_idchar(c) => {
                if need_sep {
                    return Err(String::from("unknown operator"));
                }
                let start = i;
                while i < b.len() && is_idchar(b[i]) {
                    i += 1;
                }
                let atom = core::str::from_utf8(&b[start..i]).map_err(|_| "malformed UTF-8")?;
                push(&mut stack, &mut top, Sx::Atom(String::from(atom)));
                need_sep = true;
            }
            _ => return Err(format!("unexpected character {:?}", c as char)),
        }
    }
    if !stack.is_empty() {
        return Err(String::from("unclosed parenthesis"));
    }
    Ok(top)
}

fn push(stack: &mut [(Vec<Sx>, u32)], top: &mut Vec<Sx>, node: Sx) {
    match stack.last_mut() {
        Some((p, _)) => p.push(node),
        None => top.push(node),
    }
}

fn hexval(c: u8) -> Option<u32> {
    (c as char).to_digit(16)
}

/// Decodes a string literal starting at the opening quote; returns its bytes
/// and the index past the closing quote.
fn string(b: &[u8], start: usize) -> Result<(Vec<u8>, usize), String> {
    let mut out = Vec::new();
    let mut i = start + 1;
    while i < b.len() {
        let c = b[i];
        match c {
            b'"' => return Ok((out, i + 1)),
            b'\\' => {
                let e = *b.get(i + 1).ok_or("unterminated string")?;
                i += 2;
                match e {
                    b't' => out.push(b'\t'),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'\'' => out.push(b'\''),
                    b'u' => {
                        if b.get(i) != Some(&b'{') {
                            return Err(String::from("malformed escape"));
                        }
                        i += 1;
                        let mut v: u32 = 0;
                        let mut digits = 0;
                        let mut last_us = true;
                        while i < b.len() && b[i] != b'}' {
                            if b[i] == b'_' {
                                if last_us {
                                    return Err(String::from("malformed escape"));
                                }
                                last_us = true;
                            } else {
                                let d = hexval(b[i]).ok_or("malformed escape")?;
                                v = v
                                    .checked_mul(16)
                                    .and_then(|x| x.checked_add(d))
                                    .ok_or("malformed escape")?;
                                digits += 1;
                                last_us = false;
                            }
                            i += 1;
                        }
                        if digits == 0 || last_us || i >= b.len() {
                            return Err(String::from("malformed escape"));
                        }
                        i += 1; // '}'
                        let ch = char::from_u32(v).ok_or("malformed escape")?;
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    h => {
                        let hi = hexval(h).ok_or("malformed escape")?;
                        let lo = hexval(*b.get(i).ok_or("unterminated string")?)
                            .ok_or("malformed escape")?;
                        out.push((hi * 16 + lo) as u8);
                        i += 1;
                    }
                }
            }
            0..=0x1f | 0x7f => return Err(String::from("malformed string")),
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    Err(String::from("unterminated string"))
}
