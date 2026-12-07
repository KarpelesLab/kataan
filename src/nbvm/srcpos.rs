//! Source positions of compiled code, for stack traces (`Error.prototype.stack`).
//!
//! The compiler notes, as it emits a function's ops, the source offset each run
//! of ops came from: a list of `(pc, byte offset)` marks, pc ascending, where a
//! mark covers every op from its pc up to the next mark's. Once the whole
//! program is compiled, `resolve` turns the offsets of all its functions
//! into 1-based `(line, column)` pairs through an index of the source's lines
//! built in one pass (columns count UTF-16 code units, as V8's do) and encodes each function's
//! marks compactly ([`Positions::Table`]: per mark, the pc delta, the line
//! delta and the column as LEB128 varints, about three bytes a mark).
//!
//! Nothing here is on an execution path: a table is only decoded when a stack
//! trace is formatted ([`Positions::lookup`]).
//!
//! Pure, safe `alloc`-only Rust.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// A compile-time mark offset with this bit set names the first `(` at or
/// after the offset (a call whose callee is neither a name nor a named
/// member reports its argument list's `(`, which the AST does not record).
pub(crate) const SEEK_PAREN: u32 = 1 << 31;

/// The offset a `SEEK_PAREN` mark names in `source` (the mark's own offset
/// when no `(` follows within a short distance).
fn seek_paren(source: &[u8], off: u32) -> u32 {
    let start = (off & !SEEK_PAREN) as usize;
    source
        .get(start..)
        .unwrap_or(&[])
        .iter()
        .take(256)
        .position(|&b| b == b'(')
        .map_or(start, |i| start + i) as u32
}

/// A compile-time mark offset with this bit set names the operator token
/// after the offset (the end of a binary operator's or an assignment's left
/// side): the first character past whitespace, comments and `)` (the AST
/// records no operator's position; V8 places such an op at its operator).
pub(crate) const SEEK_OP: u32 = 1 << 30;

/// The offset a `SEEK_OP` mark names in `source` (the mark's own offset when
/// nothing follows within a short distance).
fn seek_op(source: &[u8], off: u32) -> u32 {
    let start = (off & !SEEK_OP) as usize;
    let mut i = start;
    let end = source.len().min(start + 4096);
    while i < end {
        match source[i] {
            b' ' | b'\t' | b'\n' | b'\r' | b')' => i += 1,
            b'/' if source.get(i + 1) == Some(&b'/') => {
                while i < end && source[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if source.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < end && !(source[i] == b'*' && source[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            // (A non-ASCII space or line terminator: NBSP, U+2028, …)
            b if b >= 0x80 => {
                let n = match b {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                match source
                    .get(i..i + n)
                    .and_then(|c| core::str::from_utf8(c).ok())
                    .and_then(|c| c.chars().next())
                {
                    Some(c) if c.is_whitespace() => i += n,
                    _ => return u32::try_from(i).unwrap_or(off & !SEEK_OP),
                }
            }
            _ => return u32::try_from(i).unwrap_or(off & !SEEK_OP),
        }
    }
    start as u32
}

/// What kind of code a function belongs to: how a stack trace names its
/// frames' locations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum OriginKind {
    /// A classic script (or code whose origin nobody named).
    #[default]
    Script = 0,
    /// An ECMAScript module.
    Module = 1,
    /// Direct or indirect `eval` code.
    Eval = 2,
    /// A `Function(…)` constructor body.
    Function = 3,
    /// A CommonJS module body (the host's wrapper function).
    CommonJs = 4,
    /// Code of the host runtime itself (its JavaScript preludes).
    Internal = 5,
    /// A classic script run as Node runs a CommonJS file's code (`kataan
    /// run file.js` without the module wrapper): its top level's frame is
    /// Node's wrapper's, `Object.<anonymous>`.
    NodeScript = 6,
}

impl OriginKind {
    /// The kind a codec byte names.
    #[must_use]
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Script,
            1 => Self::Module,
            2 => Self::Eval,
            3 => Self::Function,
            4 => Self::CommonJs,
            5 => Self::Internal,
            6 => Self::NodeScript,
            _ => return None,
        })
    }
}

/// Where a function's code came from: the name a stack trace shows for its
/// location (a path, a URL, `node:…`) and how to present its positions.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ScriptOrigin {
    /// The script's name (empty: unnamed, shown as `<anonymous>`).
    pub name: String,
    /// Lines to subtract from a recorded line: the head of a host wrapper
    /// around the code (a CommonJS body compiled as a `Function` body starts
    /// on the wrapper's third line).
    pub line_offset: u32,
    /// What kind of code it is.
    pub kind: OriginKind,
    /// Eval or `Function(…)` code: where it was compiled, as V8 names it
    /// (`eval at f (file:line:col)`), which its frames' locations lead with.
    /// Not part of the portable artifact.
    pub eval_origin: Option<String>,
}

/// A compiled function's source positions.
#[derive(Clone, Debug, Default)]
pub enum Positions {
    /// None recorded (hand-built code, an artifact written without them).
    #[default]
    None,
    /// While compiling: `(pc, byte offset)` marks, pc ascending.
    Offsets(Vec<(u32, u32)>),
    /// Resolved: the encoded `(pc, line, column)` marks (see the module
    /// documentation).
    Table(Rc<[u8]>),
}

fn put_varint(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn get_varint(bytes: &[u8], at: &mut usize) -> Option<u32> {
    let mut v: u32 = 0;
    let mut shift = 0;
    loop {
        let b = *bytes.get(*at)?;
        *at += 1;
        if shift >= 32 {
            return None;
        }
        v |= u32::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
    }
}

fn zigzag(d: i64) -> u32 {
    (((d << 1) ^ (d >> 63)) & 0xffff_ffff) as u32
}

fn unzigzag(v: u32) -> i64 {
    i64::from(v >> 1) ^ -(i64::from(v & 1))
}

impl Positions {
    /// The encoded table of `marks` (`(pc, line, column)`, pc ascending).
    #[must_use]
    pub fn encode(marks: &[(u32, u32, u32)]) -> Self {
        if marks.is_empty() {
            return Self::None;
        }
        let mut out = Vec::with_capacity(marks.len() * 3);
        let (mut pc, mut line) = (0u32, 0u32);
        for &(p, l, c) in marks {
            put_varint(p.wrapping_sub(pc), &mut out);
            put_varint(zigzag(i64::from(l) - i64::from(line)), &mut out);
            put_varint(c, &mut out);
            pc = p;
            line = l;
        }
        Self::Table(Rc::from(out))
    }

    /// The `(pc, line, column)` marks of a resolved table (empty for any
    /// other, or a malformed one).
    #[must_use]
    pub fn decode(&self) -> Vec<(u32, u32, u32)> {
        let Self::Table(bytes) = self else {
            return Vec::new();
        };
        decode_bytes(bytes).unwrap_or_default()
    }

    /// The encoded bytes of a resolved table (the codec's record).
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Table(b) => b,
            _ => &[],
        }
    }

    /// The table encoded as `bytes` (the codec's record): `None` when they
    /// do not decode.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return Some(Self::None);
        }
        decode_bytes(bytes)?;
        Some(Self::Table(Rc::from(bytes)))
    }

    /// The `(line, column)` of the op at `pc`: the last mark at or before
    /// it (the first mark for a pc before every mark). `None` without a
    /// resolved table.
    #[must_use]
    pub fn lookup(&self, pc: u32) -> Option<(u32, u32)> {
        let Self::Table(bytes) = self else {
            return None;
        };
        let mut at = 0;
        let (mut p, mut line) = (0u32, 0i64);
        let mut best: Option<(u32, u32)> = None;
        while at < bytes.len() {
            p = p.wrapping_add(get_varint(bytes, &mut at)?);
            line += unzigzag(get_varint(bytes, &mut at)?);
            let col = get_varint(bytes, &mut at)?;
            if p > pc && best.is_some() {
                break;
            }
            best = Some((u32::try_from(line).ok()?, col));
            if p > pc {
                break;
            }
        }
        best
    }

    /// Renumbers the marks after ops were deleted: `map[old_pc]` is the op's
    /// new pc (a deleted op's is the next kept one's).
    pub fn remap(&mut self, map: &[usize]) {
        let to = |pc: u32| -> u32 {
            map.get(pc as usize)
                .or(map.last())
                .map_or(pc, |&n| u32::try_from(n).unwrap_or(u32::MAX))
        };
        match self {
            Self::None => {}
            Self::Offsets(marks) => {
                let mut out: Vec<(u32, u32)> = Vec::with_capacity(marks.len());
                for &(pc, off) in marks.iter() {
                    let n = to(pc);
                    match out.last_mut() {
                        Some(last) if last.0 == n => last.1 = off,
                        _ => out.push((n, off)),
                    }
                }
                *marks = out;
            }
            Self::Table(_) => {
                let mut out: Vec<(u32, u32, u32)> = Vec::new();
                for (pc, l, c) in self.decode() {
                    let n = to(pc);
                    match out.last_mut() {
                        Some(last) if last.0 == n => *last = (n, l, c),
                        _ => out.push((n, l, c)),
                    }
                }
                *self = Self::encode(&out);
            }
        }
    }
}

fn decode_bytes(bytes: &[u8]) -> Option<Vec<(u32, u32, u32)>> {
    let mut out = Vec::new();
    let mut at = 0;
    let (mut p, mut line) = (0u32, 0i64);
    while at < bytes.len() {
        p = p.checked_add(get_varint(bytes, &mut at)?)?;
        line += unzigzag(get_varint(bytes, &mut at)?);
        let col = get_varint(bytes, &mut at)?;
        out.push((p, u32::try_from(line).ok()?, col));
    }
    Some(out)
}

/// The high bit of each byte of `w` (all of whose bytes are below 0x80)
/// that equals `b`, and no other bit.
const fn bytes_equal(w: u64, b: u8) -> u64 {
    const LOW7: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let x = w ^ (0x0101_0101_0101_0101 * b as u64);
    // A byte of `x` below 0x80 is nonzero iff adding 0x7f carries into its
    // high bit (no carry crosses bytes).
    !((x + LOW7) | x) & 0x8080_8080_8080_8080
}

/// One line of a [`LineIndex`].
#[derive(Clone, Copy, Debug)]
struct Line {
    /// The byte offset of its first character.
    start: u32,
    /// The byte offset of its terminator (the text's length for the last).
    end: u32,
    /// Whether it is all ASCII (a column is then a byte count).
    ascii: bool,
}

/// The lines of a source text, split at every ECMAScript line terminator
/// (`\r\n` counting once): built in one pass, eight ASCII bytes a step.
struct LineIndex<'a> {
    bytes: &'a [u8],
    lines: Vec<Line>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let n = bytes.len();
        let mut lines = Vec::with_capacity(n / 32 + 1);
        let mut cur = Line {
            start: 0,
            end: 0,
            ascii: true,
        };
        // Ends the current line at `end`; the next starts at `next`.
        let mut split = |cur: &mut Line, end: usize, next: usize| {
            cur.end = end as u32;
            lines.push(*cur);
            *cur = Line {
                start: next as u32,
                end: 0,
                ascii: true,
            };
        };
        let mut i = 0;
        while i < n {
            // Eight ASCII bytes at a time, `\n`s included (a `\r` is left to
            // the byte path, which looks past the word for its `\n`).
            if let Some(chunk) = bytes.get(i..i + 8) {
                let mut word = [0u8; 8];
                word.copy_from_slice(chunk);
                let w = u64::from_le_bytes(word);
                if w & 0x8080_8080_8080_8080 == 0 && bytes_equal(w, b'\r') == 0 {
                    let mut lf = bytes_equal(w, b'\n');
                    while lf != 0 {
                        let at = i + (lf.trailing_zeros() / 8) as usize;
                        split(&mut cur, at, at + 1);
                        lf &= lf - 1;
                    }
                    i += 8;
                    continue;
                }
            }
            match bytes[i] {
                b'\n' => split(&mut cur, i, i + 1),
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    split(&mut cur, i, i + 2);
                    i += 2;
                    continue;
                }
                b'\r' => split(&mut cur, i, i + 1),
                // U+2028, U+2029 (E2 80 A8 / A9).
                0xe2 if bytes.get(i + 1) == Some(&0x80)
                    && matches!(bytes.get(i + 2), Some(0xa8 | 0xa9)) =>
                {
                    split(&mut cur, i, i + 3);
                    i += 3;
                    continue;
                }
                b if b >= 0x80 => cur.ascii = false,
                _ => {}
            }
            i += 1;
        }
        cur.end = n as u32;
        lines.push(cur);
        Self { bytes, lines }
    }

    /// The 1-based line and 0-based UTF-16 column of byte offset `off` (an
    /// offset inside a character lands past it; one past the text, at its
    /// end). `hint` is the index of the line found last, which the next
    /// offset is usually on or near.
    fn locate(&self, off: u32, hint: &mut usize) -> (u32, u32) {
        let lines = &self.lines;
        let on = |k: usize| lines[k].start <= off && lines.get(k + 1).is_none_or(|l| l.start > off);
        let k = if on(*hint) {
            *hint
        } else if *hint + 1 < lines.len() && on(*hint + 1) {
            *hint + 1
        } else {
            lines.partition_point(|l| l.start <= off).max(1) - 1
        };
        *hint = k;
        let l = lines[k];
        let line = k as u32 + 1;
        // Inside a three-byte terminator (U+2028, U+2029): past it.
        if off > l.end && lines.get(k + 1).is_some_and(|nx| nx.start - l.end == 3) {
            return (line + 1, 0);
        }
        let to = off.min(l.end);
        if l.ascii {
            return (line, to - l.start);
        }
        let col = self.bytes[l.start as usize..to as usize]
            .iter()
            .map(|&b| match b {
                // A continuation byte: its character was counted at its lead.
                0x80..=0xbf => 0,
                // A four-byte character: a surrogate pair.
                0xf0..=0xff => 2,
                _ => 1,
            })
            .sum();
        (line, col)
    }
}

/// Resolves the byte-offset marks of `protos` (one program's functions,
/// compiled from `source`) into encoded `(line, column)` tables: lines are
/// 1-based and split at every ECMAScript line terminator (`\r\n` counting
/// once), columns are 1-based UTF-16 code unit counts.
pub(crate) fn resolve(protos: &mut [super::FnProto], source: &str) {
    let mut index: Option<LineIndex<'_>> = None;
    let mut hint = 0;
    let mut resolved: Vec<(u32, u32, u32)> = Vec::new();
    for p in protos.iter_mut() {
        let Positions::Offsets(marks) = &p.positions else {
            continue;
        };
        if marks.is_empty() {
            p.positions = Positions::None;
            continue;
        }
        let index = index.get_or_insert_with(|| LineIndex::new(source));
        resolved.clear();
        for &(pc, off) in marks {
            let off = if off & SEEK_PAREN != 0 {
                seek_paren(source.as_bytes(), off)
            } else if off & SEEK_OP != 0 {
                seek_op(source.as_bytes(), off)
            } else {
                off
            };
            let (line, col) = index.locate(off, &mut hint);
            resolved.push((pc, line, col + 1));
        }
        p.positions = Positions::encode(&resolved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_lookup_round_trip() {
        let marks = [(0, 1, 1), (3, 2, 5), (7, 1, 40), (12, 900, 3)];
        let t = Positions::encode(&marks);
        assert_eq!(t.decode(), marks.to_vec());
        assert_eq!(t.lookup(0), Some((1, 1)));
        assert_eq!(t.lookup(2), Some((1, 1)));
        assert_eq!(t.lookup(3), Some((2, 5)));
        assert_eq!(t.lookup(11), Some((1, 40)));
        assert_eq!(t.lookup(500), Some((900, 3)));
        let back = Positions::from_bytes(t.bytes()).unwrap();
        assert_eq!(back.decode(), marks.to_vec());
        assert!(Positions::from_bytes(&[0x80]).is_none());
    }

    #[test]
    fn lookup_before_first_mark() {
        let t = Positions::encode(&[(4, 3, 2), (9, 4, 1)]);
        assert_eq!(t.lookup(0), Some((3, 2)));
    }

    #[test]
    fn remap_drops_deleted_ops() {
        let mut t = Positions::encode(&[(0, 1, 1), (2, 1, 5), (4, 2, 1)]);
        // Ops 1 and 2 deleted: 0→0, 1→1, 2→1, 3→1, 4→2.
        t.remap(&[0, 1, 1, 1, 2, 3]);
        assert_eq!(t.decode(), alloc::vec![(0, 1, 1), (1, 1, 5), (2, 2, 1)]);
    }

    #[test]
    fn line_index_matches_char_walk() {
        // The reference: walk characters one at a time.
        fn walk(src: &str, off: usize) -> (u32, u32) {
            let (mut line, mut col) = (1u32, 0u32);
            for (i, ch) in src.char_indices() {
                if i >= off {
                    break;
                }
                match ch {
                    '\n' | '\u{2028}' | '\u{2029}' => {
                        line += 1;
                        col = 0;
                    }
                    '\r' if src.as_bytes().get(i + 1) != Some(&b'\n') => {
                        line += 1;
                        col = 0;
                    }
                    '\r' => {}
                    c => col += c.len_utf16() as u32,
                }
            }
            (line, col)
        }
        let src = "a\nb\nc\n\nd\n12345678\n\n\nlet a = 1;\r\nconst bb = 'caf\u{e9}';\rx\u{2028}y\u{2029}z \u{1f600} long ascii run here!\n\
                   \u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac}\u{20ac} q\r\n\r\n end";
        let boundaries: Vec<usize> = src
            .char_indices()
            .map(|(i, _)| i)
            .chain([src.len()])
            .collect();
        // Every n-th character boundary, from each of the first few, in
        // order and backwards (the hint helps, or is wrong).
        let index = LineIndex::new(src);
        for stride in 1..=20 {
            for first in 0..stride {
                let mut hint = 0;
                for &b in boundaries.iter().skip(first).step_by(stride) {
                    let at = index.locate(b as u32, &mut hint);
                    assert_eq!(at, walk(src, b), "offset {b}");
                }
                for &b in boundaries.iter().skip(first).step_by(stride).rev() {
                    let at = index.locate(b as u32, &mut hint);
                    assert_eq!(at, walk(src, b), "offset {b}");
                }
            }
        }
        // Inside a character: past it.
        let mut hint = 0;
        for b in 0..=src.len() + 2 {
            let next = boundaries
                .iter()
                .copied()
                .find(|&x| x >= b)
                .unwrap_or(src.len());
            assert_eq!(
                index.locate(b as u32, &mut hint),
                walk(src, next),
                "offset {b}"
            );
        }
        // Eight-byte steps over short lines, and a text without terminators.
        let lines = "a\nbb\nc\n\n\n12345678\nxyz";
        let index = LineIndex::new(lines);
        let mut hint = 0;
        for b in 0..=lines.len() {
            assert_eq!(
                index.locate(b as u32, &mut hint),
                walk(lines, b),
                "offset {b}"
            );
        }
        assert_eq!(LineIndex::new("").locate(0, &mut 0), (1, 0));
        assert_eq!(LineIndex::new("abc").locate(9, &mut 0), (1, 3));
    }

    #[test]
    fn compiled_functions_get_positions() {
        let src =
            "function f() { return new Error('x'); }\nfunction g() {   return    f(); }\ng();\n";
        let program = crate::parser::Parser::parse_program(src).unwrap();
        let mut tail = crate::nbvm::ProtoVec::after(0);
        crate::nbvm::compile_program_tail(&program, true, &mut tail).unwrap();
        let protos = tail.into_tail();
        let f = &protos[1];
        assert_eq!(f.name, "f");
        // `new Error` at 1:23.
        let new_pc = f
            .ops
            .iter()
            .position(|op| matches!(op, crate::nbvm::Op::Construct { .. }))
            .unwrap();
        assert_eq!(f.positions.lookup(new_pc as u32), Some((1, 23)));
        let g = &protos[2];
        let call_pc = g
            .ops
            .iter()
            .position(|op| {
                matches!(
                    op,
                    crate::nbvm::Op::Call { .. } | crate::nbvm::Op::CallValue { .. }
                )
            })
            .unwrap();
        assert_eq!(g.positions.lookup(call_pc as u32), Some((2, 28)));
    }
}
