//! A small, in-house regular-expression engine (no foreign code).
//!
//! The pattern is parsed to an AST, compiled to a flat instruction list, and
//! executed by a backtracking virtual machine (the classic Thompson/Pike
//! "regex VM" shape — see Russ Cox, *Regular Expression Matching: the Virtual
//! Machine Approach*). Backtracking gives JavaScript's greedy/lazy and
//! capturing-group semantics directly.
//!
//! Supported today: literals, `.`, character classes `[...]` (ranges and the
//! `\d \w \s` shorthands, negation), anchors `^ $`, word boundaries `\b \B`,
//! capturing `( )`, non-capturing `(?: )` and named `(?<name> )` groups,
//! alternation `|`, the quantifiers `* + ? {n} {n,} {n,m}` (greedy and lazy),
//! backreferences `\1`, lookahead `(?= )`/`(?! )`, lookbehind `(?<= )`/`(?<! )`,
//! the Unicode property escapes `\p{…}`/`\P{…}` (under the `u` flag), and the
//! `i` (case-insensitive), `m` (multiline), `s` (dotall), and `y` (sticky) flags.
//! Positions are Unicode scalar (`char`) indices.
//!
//! Property escapes (see the `props` module) follow the ECMAScript grammar: a lone binary
//! property (`\p{Alphabetic}`, `\p{ASCII}`, …), a lone `General_Category` value
//! (`\p{Lu}`, `\p{Letter}`), or a `name=value` form for the non-binary
//! properties `General_Category`/`gc`, `Script`/`sc`, and `Script_Extensions`/
//! `scx` — with canonical names, the standard aliases, and ISO 15924 script
//! short codes. Names/values are validated exactly (an unknown one is a
//! `SyntaxError`). Matching is exact for `General_Category`, `Script`,
//! `Script_Extensions`, and the binary properties expressible from the `intl`
//! tables or a closed form; a handful of binary properties whose UCD tables this
//! crate's `intl` feature set does not include (the emoji family, the
//! `ID`/`Grapheme`/`Ideographic`/… group) are recognised as valid names but
//! match no code point. Without the `intl` feature only the categories/properties
//! expressible via `char` methods resolve. Without the `u` flag, `\p`/`\P` are an
//! Annex B IdentityEscape (the literal `p`/`P`), never a property escape.
//!
//! # Subject model
//!
//! The matching core (the `vm` module) operates on a subject of **UTF-16 code
//! units** (`&[u16]`), so positions are code-unit indices and a lone surrogate
//! is a matchable unit — this is JavaScript string semantics. The `u` (unicode)
//! flag selects code-*point* operation (a surrogate pair is one character, `.`
//! and classes span the whole astral character, `\u{…}` ranges work) while still
//! reporting code-unit indices. The new public entry points `captures_in_u16` /
//! `find_in_u16` take and return code-unit positions.
//!
//! The historical `&str` / `&[char]` entry points (`is_match`, `captures_from`,
//! `captures_in`, …) are preserved as thin **adapters**:
//! they encode the input to UTF-16, run the u16 core, and translate the returned
//! unit indices back to scalar (`char`) indices, so their observable behavior is
//! exactly as before. New callers should migrate to the u16 API.

mod compile;
#[rustfmt::skip]
mod fold_data;
mod linear;
mod parser;
mod prefix;
mod props;
mod props_data;
mod props_emoji;
mod vm;

#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec::Vec;

pub use parser::RegexError;

/// Renders a WTF-8 regex *pattern* as a `&str` the parser can consume.
///
/// The parser works over `char`s, and a lone surrogate has no `char` form — it
/// used to be flattened to U+FFFD, so `new RegExp("\uD83D\\uDC38")` (a raw lone
/// lead beside an escaped trail) matched nothing. Rewrite each *unescaped* lone
/// surrogate to the equivalent escape instead: `\uXXXX` without `u`/`v`, and the
/// braced `\u{XXXX}` with them — braced because in `u` mode the four-digit form
/// would pair up with an adjacent `\uXXXX` trail escape and silently fuse two
/// lone surrogates into one astral code point.
///
/// A surrogate directly behind an odd run of backslashes is the operand of an
/// Annex B IdentityEscape (`/\<lone>/`); rewriting it there would change what the
/// backslash escapes, so it keeps the old U+FFFD rendering.
#[must_use]
pub fn pattern_from_wtf8(bytes: &[u8], flags: &str) -> String {
    // The overwhelmingly common case: plain UTF-8, i.e. no lone surrogate at all.
    if let Some(s) = crate::wtf8::as_str(bytes) {
        return String::from(s);
    }
    let braced = flags.contains('u') || flags.contains('v');
    let mut out = String::with_capacity(bytes.len());
    let mut escaped = false;
    for cp in crate::wtf8::code_points(bytes) {
        if !escaped && (0xD800..=0xDFFF).contains(&cp) {
            out.push_str(if braced { "\\u{" } else { "\\u" });
            for shift in [12u32, 8, 4, 0] {
                let d = (cp >> shift) & 0xF;
                out.push(char::from_digit(d, 16).unwrap_or('0'));
            }
            if braced {
                out.push('}');
            }
            continue;
        }
        let ch = char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER);
        escaped = ch == '\\' && !escaped;
        out.push(ch);
    }
    out
}

/// A subject code unit as the matchers read it: a UTF-16 code unit, or a
/// byte of a subject whose bytes are all ASCII (where each byte is the code
/// unit at its index, so positions and spans are the same either way).
pub trait Unit: Copy + 'static {
    /// The width of a unit in bits (8 or 16): a 64-bit word packs
    /// `64 / BITS` of them (see [`pack`](Unit::pack)).
    const BITS: u32;
    /// The code unit.
    fn u(self) -> u16;
    /// The `64 / BITS` units of `chunk` (exactly that many) packed into a
    /// word, the first in the lowest bits.
    fn pack(chunk: &[Self]) -> u64;
    /// The index of the first unit `x` in `hay`.
    fn find(hay: &[Self], x: u16) -> Option<usize>;
    /// The subject as UTF-16 code units (borrowed when it already is).
    fn wide(units: &[Self]) -> alloc::borrow::Cow<'_, [u16]>;
}

impl Unit for u16 {
    const BITS: u32 = 16;
    #[inline(always)]
    fn u(self) -> u16 {
        self
    }
    #[inline(always)]
    fn pack(c: &[u16]) -> u64 {
        u64::from(c[0]) | u64::from(c[1]) << 16 | u64::from(c[2]) << 32 | u64::from(c[3]) << 48
    }
    #[inline]
    fn find(hay: &[u16], x: u16) -> Option<usize> {
        linear::find_unit(hay, x)
    }
    fn wide(units: &[u16]) -> alloc::borrow::Cow<'_, [u16]> {
        alloc::borrow::Cow::Borrowed(units)
    }
}

impl Unit for u8 {
    const BITS: u32 = 8;
    #[inline(always)]
    fn u(self) -> u16 {
        u16::from(self)
    }
    #[inline(always)]
    fn pack(c: &[u8]) -> u64 {
        let mut word = [0u8; 8];
        word.copy_from_slice(c);
        u64::from_le_bytes(word)
    }
    #[inline]
    fn find(hay: &[u8], x: u16) -> Option<usize> {
        linear::find_byte(hay, u8::try_from(x).ok()?)
    }
    fn wide(units: &[u8]) -> alloc::borrow::Cow<'_, [u16]> {
        alloc::borrow::Cow::Owned(units.iter().map(|&b| u16::from(b)).collect())
    }
}

/// A compiled regular expression.
pub struct Regex {
    /// The program for the native UTF-16 entry points, compiled per `flags`
    /// (astral literals split into surrogate units when the `u` flag is off).
    prog: Vec<vm::Inst>,
    /// A program for the legacy `&str`/`&[char]` adapters, always compiled in
    /// code-point (unicode) mode so each Unicode scalar is one atom — exactly the
    /// pre-UTF-16 behavior those adapters must preserve. Identical to `prog` when
    /// the `u` flag is set, so it is only a distinct allocation for non-`u`
    /// patterns. The adapters run it with code-point reads over the scalar
    /// subject, so an astral `char` matches `.`/a literal atomically as before.
    ///
    /// Built **lazily** on the first adapter call (RE-P2): the interpreter never
    /// uses the `&str`/`&[char]` adapters (it scans via `captures_in_u16` /
    /// `find_in_u16`), so for every real compile this second parse+compile is
    /// skipped entirely. Only the in-crate tests exercise the adapters, and they
    /// pay the cost once per `Regex`. `OnceCell` keeps `Regex` single-threaded
    /// (it lives behind an `Rc`, never shared across threads).
    scalar_prog: core::cell::OnceCell<Vec<vm::Inst>>,
    /// The original pattern source, retained so [`scalar_prog`](Self::scalar_prog)
    /// can be parsed+compiled lazily on first adapter use.
    source: alloc::string::String,
    /// For a program that is one single-character atom (see
    /// [`single_atom_scan`](Self::single_atom_scan)), the Latin-1 code units
    /// the atom accepts, by the matcher's own predicate; built on first use.
    atom_latin1: core::cell::OnceCell<[u64; 4]>,
    /// Whether every path through the program passes a `^` assertion before it
    /// can consume input or match — so a non-multiline match can only begin at
    /// one position and the scan must not retry at every offset. See
    /// [`program_is_anchored`].
    anchored: bool,
    /// The one code unit every match must begin with, when the program has one.
    /// A scan can then skip straight to the next occurrence instead of running
    /// the matcher at every offset. See [`program_first_unit`].
    first_unit: Option<u16>,
    /// The Latin-1 code units that can begin a match, when no *single* unit is
    /// required — the class-led case (`/\s+/`, `/[0-9]+/`) that `first_unit`
    /// cannot express. See [`program_start_set`].
    start_set: Option<StartSet>,
    /// The index in `prog` of the class `C` when the program starts with a
    /// greedy `C+` run that must be followed by a literal outside `C` (see
    /// [`program_lead_run`]): a failed attempt then rules out every start
    /// inside the same run.
    lead_run: Option<usize>,
    /// The index in `prog` of the atom `A` when the whole program is
    /// `A+$` (no capture group, no `m`/`u`/`v`; see [`program_tail_run`]):
    /// a match is then the maximal run of units `A` accepts that ends the
    /// subject, found by walking back from its end.
    tail_run: Option<usize>,
    /// [`tail_run`](Self::tail_run)'s atom over the Latin-1 code units, by
    /// the matcher's own predicate; built on first use.
    tail_latin1: core::cell::OnceCell<[u64; 4]>,
    /// The program as a straight step sequence, when it is one (see
    /// [`linear`]): the same matches as `prog`, without the recursive VM.
    linear: Option<linear::Linear>,
    /// The sets of units the first units of every match are in, when a
    /// scan for them rules out more offsets than the one-unit filters do
    /// (see [`prefix`]).
    prefix: Option<prefix::Prefix>,
    /// The code units a match must be preceded by, when the program begins
    /// with a positive lookbehind of a plain literal (see
    /// [`program_lookbehind_literal`]).
    lb_literal: Option<alloc::vec::Vec<u16>>,
    /// The VM program's split guards ([`vm::Guards`]), built on the first
    /// scan that runs the VM.
    guards: core::cell::OnceCell<Option<vm::Guards>>,
    /// The VM's working buffers, kept between scans (a scan that finds them
    /// in use takes fresh ones).
    vm_scratch: core::cell::RefCell<vm::Scratch>,
    /// Number of capturing groups (excluding the whole-match group 0).
    group_count: usize,
    /// `(group index, name)` pairs for named capture groups (`(?<name>…)`).
    group_names: alloc::vec::Vec<(usize, alloc::string::String)>,
    flags: Flags,
}

/// The active regex flags.
#[derive(Clone, Copy, Default)]
pub struct Flags {
    /// `i` — case-insensitive matching.
    pub ignore_case: bool,
    /// `g` — global (affects iteration by the caller, not a single match).
    pub global: bool,
    /// `m` — multiline (`^`/`$` match at line terminators).
    pub multiline: bool,
    /// `s` — dotall (`.` matches line terminators).
    pub dotall: bool,
    /// `y` — sticky: a match must begin exactly at the start position.
    pub sticky: bool,
    /// `u` — unicode: `.`/classes/quantifiers operate on code points (a surrogate
    /// pair is one character) and astral `\u{…}`/ranges are honored. Positions
    /// are still reported as code-unit indices.
    pub unicode: bool,
    /// `v` — unicodeSets: a stricter superset of `u` enabling extended character
    /// classes (set operations `&&`/`--`, nested classes, `\q{…}` string
    /// literals, properties of strings). Implies code-point (`unicode`) operation.
    pub unicode_sets: bool,
}

impl Flags {
    /// Parses a flags string (e.g. `"gi"`), erroring on unknown flags, on a
    /// repeated flag character, or on the incompatible `u`+`v` combination.
    ///
    /// Per `RegExp.prototype` flag validation (and the regex-literal early error)
    /// each flag character may appear at most once and the `u` (unicode) and `v`
    /// (unicodeSets) flags are mutually exclusive — both are Syntax Errors.
    pub fn parse(s: &str) -> Result<Flags, RegexError> {
        let mut f = Flags::default();
        // Tracks which flag characters have already been seen so a duplicate
        // (e.g. `gg`) is rejected as a Syntax Error.
        let mut seen = [false; 128];
        for c in s.chars() {
            // A flag is always an ASCII letter; an out-of-range char is an unknown
            // flag and a non-ASCII char can never be a valid flag. Index the seen
            // table only for ASCII so the bound is safe.
            let idx = c as usize;
            if idx < 128 {
                if seen[idx] {
                    return Err(RegexError::new(alloc::format!("duplicate flag `{c}`")));
                }
                seen[idx] = true;
            }
            match c {
                'i' => f.ignore_case = true,
                'g' => f.global = true,
                'm' => f.multiline = true,
                's' => f.dotall = true,
                'y' => f.sticky = true,
                'u' => f.unicode = true,
                // `v` (unicodeSets) is a superset of `u`: it turns on code-point
                // operation and additionally enables extended character classes.
                'v' => {
                    f.unicode = true;
                    f.unicode_sets = true;
                }
                'd' => {} // accepted but not yet acted on (hasIndices)
                other => return Err(RegexError::new(alloc::format!("unknown flag `{other}`"))),
            }
        }
        // `u` and `v` may not both be set: `v` is a distinct, stricter mode, not
        // an addition to `u`. (`f.unicode` is implied by `v`, so check the raw
        // presence of both letters.)
        if f.unicode_sets && s.contains('u') {
            return Err(RegexError::new(
                "the `u` and `v` flags are mutually exclusive",
            ));
        }
        Ok(f)
    }
}

/// A single match: the whole-match span plus any capture-group spans (each
/// `Some((start, end))` in `char` indices, or `None` if the group did not
/// participate). Index 0 is the whole match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Captures {
    /// The group spans; `groups[0]` is the whole match.
    pub groups: Vec<Option<(usize, usize)>>,
}

impl Captures {
    /// The whole match span.
    #[must_use]
    pub fn whole(&self) -> (usize, usize) {
        self.groups[0].expect("group 0 is always set on a successful match")
    }

    /// The span of capture group `i` (1-based for user groups), if it
    /// participated.
    #[must_use]
    pub fn group(&self, i: usize) -> Option<(usize, usize)> {
        self.groups.get(i).copied().flatten()
    }
}

/// Whether compiling `node` could fail where parsing it did not: a counted
/// repeat (`{n}`, `{n,m}`, which expands into copies that may outgrow the
/// program budget) or a `v`-mode class (a negated one may not contain
/// strings, which the compiler checks).
fn may_fail_compile(node: &parser::Node) -> bool {
    use parser::Node;
    match node {
        Node::ClassSet { .. } => true,
        Node::Repeat {
            inner, min, max, ..
        } => *min > 1 || max.is_some_and(|m| m > 1) || may_fail_compile(inner),
        Node::Group { inner, .. }
        | Node::Modifier { inner, .. }
        | Node::Look { inner, .. }
        | Node::LookBehind { inner, .. } => may_fail_compile(inner),
        Node::Concat(nodes) | Node::Alt(nodes) => nodes.iter().any(may_fail_compile),
        Node::Empty
        | Node::Char(_)
        | Node::Any
        | Node::Class { .. }
        | Node::Start
        | Node::End
        | Node::WordBoundary { .. }
        | Node::Backref(_)
        | Node::NamedBackref(_) => false,
    }
}

impl Regex {
    /// Checks `pattern` with `flags` as [`Regex::new`] would, failing with
    /// the same error, without building the matcher when it need not: a
    /// regular expression literal is checked when its script is parsed (an
    /// early `SyntaxError`) and compiled only when it is first evaluated.
    pub fn validate(pattern: &str, flags: &str) -> Result<(), RegexError> {
        let parsed = Flags::parse(flags)?;
        let (ast, _, group_names) = parser::parse(pattern, parsed.unicode, parsed.unicode_sets)?;
        // Without counted repeats a program grows with the pattern, a few
        // instructions a character: only a long pattern could outgrow the
        // budget.
        if may_fail_compile(&ast) || pattern.len() > crate::limits::DEFAULT_REGEX_MAX_PROG_SIZE / 8
        {
            compile::compile(&ast, &group_names, parsed.unicode)?;
        }
        Ok(())
    }

    /// Compiles `pattern` with the given `flags` string.
    pub fn new(pattern: &str, flags: &str) -> Result<Regex, RegexError> {
        let flags = Flags::parse(flags)?;
        // The native u16 program follows the `u` flag (splitting astral literals
        // in non-`u` mode). The scalar-atomic adapter program is built lazily on
        // first `&str`/`&[char]` use (RE-P2) — the interpreter never takes that
        // path, so this is the only compile that runs for real callers.
        let (ast, _, group_names) = parser::parse(pattern, flags.unicode, flags.unicode_sets)?;
        let (prog, group_count) = compile::compile(&ast, &group_names, flags.unicode)?;
        let first_unit = program_first_unit(&prog);
        let lb_literal = if flags.ignore_case {
            None
        } else {
            program_lookbehind_literal(&prog)
        };
        Ok(Regex {
            anchored: program_is_anchored(&prog),
            // The single-unit filter is a specialized equality scan, so it stays
            // the fast path; the set only covers what it cannot express.
            start_set: if first_unit.is_some() {
                None
            } else {
                program_start_set(&prog, flags)
            },
            first_unit,
            lead_run: program_lead_run(&prog, flags),
            tail_run: program_tail_run(&prog, flags),
            tail_latin1: core::cell::OnceCell::new(),
            linear: linear::Linear::build(&prog, flags, 2 * (group_count + 1)),
            prefix: prefix::Prefix::build(&prog, flags),
            prog,
            scalar_prog: core::cell::OnceCell::new(),
            atom_latin1: core::cell::OnceCell::new(),
            source: alloc::string::String::from(pattern),
            lb_literal,
            guards: core::cell::OnceCell::new(),
            vm_scratch: core::cell::RefCell::default(),
            group_count,
            group_names,
            flags,
        })
    }

    /// The scalar-atomic adapter program, compiled on first use (RE-P2).
    ///
    /// Compiled in unicode (code-point) mode so each Unicode scalar is one atom —
    /// the pre-UTF-16 behavior the `&str`/`&[char]` adapters must preserve. When
    /// the `u` flag is already set this is the same compile as `prog`; we still
    /// build a fresh copy here, but only the first adapter call pays for it.
    fn scalar_prog(&self) -> &[vm::Inst] {
        self.scalar_prog.get_or_init(|| {
            // Parse in the regex's *own* unicode mode (so a pattern accepted in
            // `new` re-parses identically — the `u`-flag syntax strictness must
            // not turn a valid non-`u` pattern into a parse error here), then
            // compile with `unicode = true` for scalar-atomic (code-point) reads,
            // which is what the `&str`/`&[char]` adapters require. The pattern
            // compiled cleanly in `new`, so this cannot fail; fall back to an
            // empty program in the impossible error case rather than panicking.
            let Ok((ast, _, gn)) =
                parser::parse(&self.source, self.flags.unicode, self.flags.unicode_sets)
            else {
                return Vec::new();
            };
            compile::compile(&ast, &gn, true)
                .map(|(sp, _)| sp)
                .unwrap_or_default()
        })
    }

    /// Whether this regex can match nowhere in the text `bytes` when every
    /// byte is ASCII (each byte its code unit): no unit a match may begin
    /// with occurs (see `linear::Linear::ascii_rejects`). `false` when that
    /// is not known (a non-ASCII byte, no linear program, or a pattern that
    /// may match the empty string or begin with anything).
    #[must_use]
    pub fn ascii_never_matches(&self, bytes: &[u8]) -> bool {
        self.linear
            .as_ref()
            .is_some_and(|lin| lin.ascii_rejects(bytes))
    }

    /// Whether this regex matches an all-ASCII subject given as its bytes
    /// (the generic entry points over [`Unit`] with `u8`) without widening
    /// it: its program is one the linear matcher runs. Otherwise a byte
    /// subject is widened to code units on every call.
    #[must_use]
    pub fn matches_bytes(&self) -> bool {
        self.linear.is_some()
    }

    /// Whether the linear matcher stands in for the VM on this regex.
    #[cfg(test)]
    pub(crate) fn is_linear(&self) -> bool {
        self.linear.is_some()
    }

    /// This regex matched by the VM only (to check the linear matcher).
    #[cfg(test)]
    pub(crate) fn without_linear(mut self) -> Self {
        self.linear = None;
        self.tail_run = None;
        self
    }

    /// This regex without its opening scan (to check the scan).
    #[cfg(test)]
    pub(crate) fn without_prefix(mut self) -> Self {
        self.prefix = None;
        self
    }

    /// The number of units of the opening the scan looks for, if any.
    #[cfg(test)]
    pub(crate) fn prefix_len(&self) -> Option<usize> {
        self.prefix.as_ref().map(prefix::Prefix::len)
    }

    /// The number of capturing groups (excluding group 0).
    #[must_use]
    pub fn group_count(&self) -> usize {
        self.group_count
    }

    /// The `(group index, name)` pairs of named capture groups (`(?<name>…)`).
    #[must_use]
    pub fn group_names(&self) -> &[(usize, alloc::string::String)] {
        &self.group_names
    }

    /// The flags this regex was compiled with.
    #[must_use]
    pub fn flags(&self) -> Flags {
        self.flags
    }

    /// Whether the pattern matches anywhere in `text`.
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        // Scalar-atomic path (legacy semantics), so an astral char is one atom.
        self.captures_from(text, 0).is_some()
    }

    /// The first match at or after `char` index `start`, with captures (in `char`
    /// indices).
    ///
    /// Collects `text` into a `Vec<char>` on every call. Callers that scan a
    /// subject repeatedly (match/matchAll/replace/split loops) must instead
    /// collect once and use [`captures_in`](Self::captures_in), or the
    /// per-match re-collection makes the whole loop O(n²) (RE-7).
    #[must_use]
    pub fn captures_from(&self, text: &str, start: usize) -> Option<Captures> {
        let chars: Vec<char> = text.chars().collect();
        self.captures_at(&chars, start)
    }

    /// The first match's whole span at or after `start` (char indices).
    #[must_use]
    pub fn find_from(&self, text: &str, start: usize) -> Option<(usize, usize)> {
        self.captures_from(text, start).map(|c| c.whole())
    }

    /// Like [`captures_from`](Self::captures_from), but over a pre-collected
    /// `&[char]` so repeated scans of one subject don't re-collect it each call
    /// (RE-7). `start` is a char offset, as are the returned capture indices.
    #[must_use]
    pub fn captures_in(&self, chars: &[char], start: usize) -> Option<Captures> {
        self.captures_at(chars, start)
    }

    /// Like [`find_from`](Self::find_from), but over a pre-collected `&[char]`
    /// (RE-7). `start` and the returned span are char offsets.
    #[must_use]
    pub fn find_in(&self, chars: &[char], start: usize) -> Option<(usize, usize)> {
        self.captures_at(chars, start).map(|c| c.whole())
    }

    // --- UTF-16 code-unit entry points (the native subject model) ---

    /// The first match at or after code-unit index `start`, with captures
    /// reported as **code-unit** spans. This is the engine's native entry point;
    /// the `&str`/`&[char]` methods are adapters over it.
    #[must_use]
    pub fn captures_in_u16<T: Unit>(&self, units: &[T], start: usize) -> Option<Captures> {
        self.scan(&self.prog, units, start, self.flags)
    }

    /// Like [`captures_in_u16`](Self::captures_in_u16) but returns only the whole
    /// match span (code-unit indices).
    #[must_use]
    pub fn find_in_u16(&self, units: &[u16], start: usize) -> Option<(usize, usize)> {
        self.captures_at_u16(units, start).map(|c| c.whole())
    }

    /// Runs the native u16 program, scanning forward from `start` (unless
    /// sticky). All positions are code-unit indices and the `u` flag drives
    /// code-point vs code-unit semantics.
    /// The first match starting at or after `start` (code-unit indices), as if
    /// the regex were not sticky: the leftmost offset from which a sticky
    /// match would succeed, found in one scan.
    ///
    /// `Err` when the step budget ran out before a match was found: one
    /// search shares one budget across every offset, where separate sticky
    /// attempts would each have had their own, so the caller must not read
    /// that as "no sticky match anywhere".
    #[allow(clippy::result_unit_err)]
    pub fn search_in_u16<T: Unit>(
        &self,
        units: &[T],
        start: usize,
    ) -> Result<Option<Captures>, ()> {
        let mut flags = self.flags;
        flags.sticky = false;
        let steps = core::cell::Cell::new(0);
        match self.scan_counted(&self.prog, units, start, flags, &steps) {
            None if steps.get() > vm::budget_for(units.len()) => Err(()),
            found => Ok(found),
        }
    }

    fn captures_at_u16(&self, units: &[u16], start: usize) -> Option<Captures> {
        self.scan(&self.prog, units, start, self.flags)
    }

    /// `&[char]` adapter: encodes the scalar subject to UTF-16, runs the
    /// scalar-atomic program ([`scalar_prog`](Self::scalar_prog)) with code-point
    /// reads so each Unicode scalar is one atom (preserving the pre-UTF-16
    /// behavior), then translates the returned code-unit indices back to `char`
    /// (scalar) indices. `start` and the returned spans are `char` offsets.
    fn captures_at(&self, chars: &[char], start: usize) -> Option<Captures> {
        // Build the UTF-16 subject plus a per-char unit offset table, so we can
        // map unit indices back to char indices. `char_to_unit[i]` is the unit
        // index where `chars[i]` begins; the final entry is the total unit len.
        let mut units: Vec<u16> = Vec::with_capacity(chars.len());
        let mut char_to_unit: Vec<usize> = Vec::with_capacity(chars.len() + 1);
        let mut buf = [0u16; 2];
        for &c in chars {
            char_to_unit.push(units.len());
            units.extend_from_slice(c.encode_utf16(&mut buf));
        }
        char_to_unit.push(units.len());
        let unit_start = *char_to_unit.get(start).unwrap_or(&units.len());

        // Run the scalar-atomic program with code-point reads (unicode = true),
        // so an astral subject char is read as one code point and matched against
        // the unsplit literal/`.`/class — exactly the legacy `&[char]` behavior.
        let mut adapter_flags = self.flags;
        adapter_flags.unicode = true;
        let caps = self.scan(self.scalar_prog(), &units, unit_start, adapter_flags)?;

        // Translate every span from unit indices back to char indices. A scalar
        // subject only ever has matches on whole-char boundaries, so each unit
        // index is the start of some char (binary search on the offset table).
        let to_char = |u: usize| -> usize {
            match char_to_unit.binary_search(&u) {
                Ok(i) => i,
                // Should not happen on a scalar subject, but stay total: round
                // down to the enclosing char.
                Err(i) => i.saturating_sub(1),
            }
        };
        let groups = caps
            .groups
            .into_iter()
            .map(|g| g.map(|(s, e)| (to_char(s), to_char(e))))
            .collect();
        Some(Captures { groups })
    }

    /// Scans `prog` forward from unit index `start` (honoring the sticky flag),
    /// sharing one step budget across all start positions (RE-8). All positions
    /// are code-unit indices. Used by both the native u16 path and the legacy
    /// adapters (which differ only in which program and flags they pass).
    fn scan<T: Unit>(
        &self,
        prog: &[vm::Inst],
        units: &[T],
        start: usize,
        flags: Flags,
    ) -> Option<Captures> {
        self.scan_counted(prog, units, start, flags, &core::cell::Cell::new(0))
    }

    /// [`scan`](Self::scan) with the caller's step counter, which ends above
    /// [`vm::budget_for`] the subject length when the find gave up.
    fn scan_counted<T: Unit>(
        &self,
        prog: &[vm::Inst],
        units: &[T],
        start: usize,
        flags: Flags,
        steps: &core::cell::Cell<u64>,
    ) -> Option<Captures> {
        let mut groups = Vec::new();
        self.scan_into(prog, units, start, flags, steps, &mut groups)
            .then_some(Captures { groups })
    }

    /// As [`captures_in_u16`](Self::captures_in_u16), but appends the match's
    /// `group_count() + 1` spans to `out` (leaving it untouched on no match)
    /// instead of allocating a [`Captures`]: for a caller that collects every
    /// match of a global scan into one buffer.
    pub fn captures_into_u16<T: Unit>(
        &self,
        units: &[T],
        start: usize,
        out: &mut Vec<Option<(usize, usize)>>,
    ) -> bool {
        self.scan_into(
            &self.prog,
            units,
            start,
            self.flags,
            &core::cell::Cell::new(0),
            out,
        )
    }

    /// Every match of a global scan from `from` (the loop of
    /// [`captures_into_u16`](Self::captures_into_u16) calls, each resuming
    /// where the last match ended) appended to `out`, for a pattern that is a
    /// single one-character atom (a literal, `.` or a class, with no capture
    /// group or assertion) under flags without `u`/`v`: then a match is
    /// exactly one code unit the atom accepts, never empty, so the scan is
    /// one pass over the units (stopping at the first miss when sticky).
    /// `false`, having appended nothing, for any other pattern.
    pub fn single_atom_scan<T: Unit>(
        &self,
        units: &[T],
        from: usize,
        out: &mut Vec<Option<(usize, usize)>>,
    ) -> bool {
        use vm::Inst;
        let flags = self.flags;
        if flags.unicode || flags.unicode_sets || self.group_count != 0 {
            return false;
        }
        let atom = match self.prog.as_slice() {
            [
                Inst::Save(0),
                atom @ (Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. }),
                Inst::Save(1),
                Inst::Match,
            ] => atom,
            _ => return false,
        };
        let latin1 = self.atom_latin1.get_or_init(|| {
            let mut set = [0u64; 4];
            for u in 0u32..256 {
                if vm::single_consume_matches(atom, u, flags) {
                    set[(u >> 6) as usize] |= 1u64 << (u & 63);
                }
            }
            set
        });
        let accepts = |u: u16| {
            if u < 256 {
                latin1[usize::from(u >> 6)] & (1u64 << (u & 63)) != 0
            } else {
                vm::single_consume_matches(atom, u32::from(u), flags)
            }
        };
        for (i, &u) in units.iter().enumerate().skip(from) {
            if accepts(u.u()) {
                out.push(Some((i, i + 1)));
            } else if flags.sticky {
                break;
            }
        }
        true
    }

    /// Every match of a global scan from `from`, appended to `out` (each
    /// match's `group_count() + 1` spans): the loop of
    /// [`captures_into_u16`](Self::captures_into_u16) calls a global
    /// `@@replace`/`@@match` collection makes, each resuming where the last
    /// match ended — past an empty one by `AdvanceStringIndex` (a whole code
    /// point under `u`/`v`) — until one fails. Each find has its own step
    /// budget, as each of those calls would. For a linear pattern the loop
    /// runs inside one matcher setup rather than one per match. `unicode` is
    /// the `fullUnicode` of the advance (from the `flags` the caller read).
    pub fn global_scan_into<T: Unit>(
        &self,
        units: &[T],
        from: usize,
        unicode: bool,
        out: &mut Vec<Option<(usize, usize)>>,
    ) {
        if self.single_atom_scan(units, from, out) {
            return;
        }
        // `A+$`: at most one match (the next find starts at the end, where a
        // non-empty match cannot).
        if let Some(span) = self.tail_run_find(units, from, self.flags) {
            out.extend(span.map(Some));
            return;
        }
        let flags = self.flags;
        let Some(lin) = &self.linear else {
            let stride = self.group_count + 1;
            let mut li = from;
            while li <= units.len() && self.captures_into_u16(units, li, out) {
                let (a, b) = out[out.len() - stride].unwrap_or_default();
                li = if a == b {
                    advance_string_index(units, b, unicode)
                } else {
                    b
                };
            }
            return;
        };
        let slots = lin.slots();
        let mut tiny = [usize::MAX; 8];
        let mut heap: Vec<usize>;
        let saves: &mut [usize] = if slots <= 8 {
            &mut tiny[..slots]
        } else {
            heap = alloc::vec![usize::MAX; slots];
            &mut heap
        };
        let budget = vm::budget_for(units.len());
        let anchored = self.anchored && !flags.multiline;
        let mut li = from;
        while li <= units.len() {
            // `scan_into`'s bounds for a find from `li`.
            let start = if flags.unicode && li < units.len() && !is_char_boundary(units, li) {
                li - 1
            } else {
                li
            };
            let last = if flags.sticky || anchored {
                start
            } else {
                units.len()
            };
            let steps = core::cell::Cell::new(0);
            if lin
                .find(
                    &self.prog,
                    units,
                    start,
                    last,
                    flags,
                    self.prefix.as_ref(),
                    saves,
                    &steps,
                    budget,
                )
                .is_none()
            {
                return;
            }
            out.extend(
                saves
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[a, b]| (a != usize::MAX && b != usize::MAX).then_some((a, b))),
            );
            let (a, b) = (saves[0], saves[1]);
            li = if a == b {
                advance_string_index(units, b, unicode)
            } else {
                b
            };
        }
    }

    /// The find of an `A+$` pattern (see [`tail_run`](Self::tail_run)) from
    /// `start` under `flags` (the ones it was compiled with but `g`/`y`,
    /// which the caller may vary): `Some(Some(span))` for the match,
    /// `Some(None)` for none, `None` when the pattern is no such one (or
    /// `KATAAN_RX_TAILRUN=0`). The leftmost match begins where the run of
    /// accepted units that ends the subject begins (or at `start`, inside
    /// it): no earlier start can reach the end through units `A` accepts.
    fn tail_run_find<T: Unit>(
        &self,
        units: &[T],
        start: usize,
        flags: Flags,
    ) -> Option<Option<(usize, usize)>> {
        let c = self.tail_run?;
        if !tail_run_enabled() || flags.multiline || flags.unicode || flags.unicode_sets {
            return None;
        }
        let atom = self.prog.get(c)?;
        let latin1 = self.tail_latin1.get_or_init(|| {
            let mut set = [0u64; 4];
            for u in 0u32..256 {
                if vm::single_consume_matches(atom, u, self.flags) {
                    set[(u >> 6) as usize] |= 1u64 << (u & 63);
                }
            }
            set
        });
        let accepts = |u: u16| {
            if u < 256 {
                latin1[usize::from(u >> 6)] & (1u64 << (u & 63)) != 0
            } else {
                vm::single_consume_matches(atom, u32::from(u), self.flags)
            }
        };
        let len = units.len();
        if start >= len {
            return Some(None);
        }
        let mut p = len;
        while p > start && accepts(units[p - 1].u()) {
            p -= 1;
        }
        if p == len || (flags.sticky && p != start) {
            return Some(None);
        }
        Some(Some((p, len)))
    }

    /// For a pattern that is a single one-character atom with no capture
    /// group under flags without `u`/`v` (see
    /// [`single_atom_scan`](Self::single_atom_scan)): whether the code unit
    /// `u` is a match on its own — so every match of a scan is exactly one
    /// such unit. `None` for any other pattern.
    #[must_use]
    pub fn single_atom_matcher(&self) -> Option<impl Fn(u16) -> bool + '_> {
        use vm::Inst;
        let flags = self.flags;
        if flags.unicode || flags.unicode_sets || self.group_count != 0 {
            return None;
        }
        let atom = match self.prog.as_slice() {
            [
                Inst::Save(0),
                atom @ (Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. }),
                Inst::Save(1),
                Inst::Match,
            ] => atom,
            _ => return None,
        };
        let latin1 = self.atom_latin1.get_or_init(|| {
            let mut set = [0u64; 4];
            for u in 0u32..256 {
                if vm::single_consume_matches(atom, u, flags) {
                    set[(u >> 6) as usize] |= 1u64 << (u & 63);
                }
            }
            set
        });
        Some(move |u: u16| {
            if u < 256 {
                latin1[usize::from(u >> 6)] & (1u64 << (u & 63)) != 0
            } else {
                vm::single_consume_matches(atom, u32::from(u), flags)
            }
        })
    }

    /// The program's opening ([`prefix`]) when `prog` is the program it was
    /// built from and `flags` read its atoms as they were built with.
    fn prefix_for(&self, prog: &[vm::Inst], flags: Flags) -> Option<&prefix::Prefix> {
        self.prefix
            .as_ref()
            .filter(|_| core::ptr::eq(prog, self.prog.as_slice()) && flags_same(flags, self.flags))
    }

    /// The scan behind [`scan_counted`](Self::scan_counted): on a match, appends
    /// its spans to `out` and returns `true`.
    fn scan_into<T: Unit>(
        &self,
        prog: &[vm::Inst],
        units: &[T],
        start: usize,
        flags: Flags,
        steps: &core::cell::Cell<u64>,
        out: &mut Vec<Option<(usize, usize)>>,
    ) -> bool {
        // A sticky match must begin exactly at `start`. So must an anchored one
        // (`^…`) when `m` is off: `^` holds only at position 0, so if `start` is 0
        // there is exactly one candidate, and if it is not, no position from
        // `start` on can match — and either way one attempt settles it. Without
        // this the scan retried every offset in the subject and let the VM reject
        // each on the leading assertion, making a guaranteed-failing anchored
        // `test()` cost O(subject length) instead of O(1).
        // In `u` mode the subject is a list of code points and matching begins
        // at "the character obtained from element `start`" (RegExpBuiltinExec):
        // a `start` inside a surrogate pair names the pair itself.
        let start = if flags.unicode && start < units.len() && !is_char_boundary(units, start) {
            start - 1
        } else {
            start
        };
        if self.tail_run.is_some()
            && core::ptr::eq(prog, self.prog.as_slice())
            && let Some(span) = self.tail_run_find(units, start, flags)
        {
            if let Some(span) = span {
                out.push(Some(span));
                return true;
            }
            return false;
        }
        let anchored = self.anchored && !flags.multiline;
        let last = if flags.sticky || anchored {
            start
        } else {
            units.len()
        };
        let budget = vm::budget_for(units.len());
        // When every match must begin with one known code unit, offsets where the
        // subject does not hold it cannot match, so skip to the next occurrence
        // rather than starting the matcher and having it fail on its first step.
        // Under `i` the unit stands for a whole case-folding class, so the filter
        // does not apply.
        let filter = if flags.ignore_case {
            None
        } else {
            self.first_unit
        };
        // The linear matcher stands in for the VM (and its start filters) on
        // the program it was built from — never the scalar adapter program —
        // under the flags it was built with.
        if let Some(lin) = &self.linear
            && core::ptr::eq(prog, self.prog.as_slice())
        {
            let slots = lin.slots();
            let mut tiny;
            let mut buf;
            let mut heap: Vec<usize>;
            let saves: &mut [usize] = if slots <= 8 {
                tiny = [usize::MAX; 8];
                &mut tiny[..slots]
            } else if slots <= 32 {
                buf = [usize::MAX; 32];
                &mut buf[..slots]
            } else {
                heap = alloc::vec![usize::MAX; slots];
                &mut heap
            };
            if lin
                .find(
                    prog,
                    units,
                    start,
                    last,
                    flags,
                    self.prefix_for(prog, flags),
                    saves,
                    steps,
                    budget,
                )
                .is_none()
            {
                return false;
            }
            out.extend(
                saves
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&[a, b]| (a != usize::MAX && b != usize::MAX).then_some((a, b))),
            );
            return true;
        }
        // The VM reads UTF-16 code units (a byte subject is only matched here
        // by a program the linear matcher does not cover, widened once).
        let units: &[u16] = &T::wide(units);
        // One set of working buffers for the whole scan (see `vm::Scratch`),
        // the regex's own unless a scan already holds them.
        let mut own;
        let mut fresh;
        let scratch: &mut vm::Scratch = match self.vm_scratch.try_borrow_mut() {
            Ok(b) => {
                own = b;
                &mut own
            }
            Err(_) => {
                fresh = vm::Scratch::default();
                &mut fresh
            }
        };
        // Guards hold for the main program under the flags it was built with.
        let guards = if core::ptr::eq(prog, self.prog.as_slice()) && flags_same(flags, self.flags) {
            self.guards
                .get_or_init(|| vm::Guards::build(&self.prog, self.flags))
                .as_ref()
        } else {
            None
        };
        // Only offsets in `s..=last` are candidate starts, so both filters below
        // search *that* range, not the rest of the subject. An anchored or sticky
        // pattern has `last == start`, and scanning megabytes for a start unit
        // that could never be used is pure waste: `/^(?:(?:a)+|(?:b)+)/` over a
        // 10 MB subject went from one O(1) attempt to a full scan per call —
        // 4000 calls, 19 ms to 13 s.
        let candidate_end = |units: &[u16]| last.saturating_add(1).min(units.len());
        let opening = self.prefix_for(prog, flags);
        let mut s = start;
        while s <= last {
            if let Some(pf) = opening {
                // Only an offset where the subject holds the whole opening
                // (and, after a lookbehind literal, ends that literal).
                let Some(k) = pf.find(units, s, candidate_end(units), prog, flags) else {
                    return false;
                };
                s = k;
                if (flags.unicode && !is_char_boundary(units, s))
                    || self
                        .lb_literal
                        .as_ref()
                        .is_some_and(|lit| s < lit.len() || units[s - lit.len()..s] != lit[..])
                {
                    s += 1;
                    continue;
                }
            } else if let Some(lit) = &self.lb_literal
                && core::ptr::eq(prog, self.prog.as_slice())
            {
                // Only a position right after the lookbehind's literal can
                // start a match: the next occurrence of the literal ending at
                // or past `s` names the next candidate.
                let n = lit.len();
                let end = candidate_end(units);
                let mut from = s.saturating_sub(n);
                let found = loop {
                    if from + n > end {
                        break None;
                    }
                    let Some(k) = linear::find_unit(&units[from..end], lit[0]) else {
                        break None;
                    };
                    let at = from + k;
                    if at + n > end {
                        break None;
                    }
                    if units[at..at + n] == lit[..] {
                        break Some(at + n);
                    }
                    from = at + 1;
                };
                let Some(next) = found else {
                    return false;
                };
                s = next;
                if s > last {
                    return false;
                }
                if flags.unicode && !is_char_boundary(units, s) {
                    s += 1;
                    continue;
                }
            } else if let Some(want) = filter {
                let end = candidate_end(units);
                if s >= end {
                    return false;
                }
                let Some(k) = linear::find_unit(&units[s..end], want) else {
                    return false;
                };
                s += k;
                // In `u` mode a match can only begin on a character boundary, so a
                // hit in the middle of a surrogate pair is not a candidate — step
                // over it and look for the next occurrence.
                if flags.unicode && !is_char_boundary(units, s) {
                    s += 1;
                    continue;
                }
            } else if let Some(set) = &self.start_set {
                // No single required unit, but a known set of possible ones (a
                // class-led pattern): skip offsets the set rules out.
                let end = candidate_end(units);
                if s >= end {
                    return false;
                }
                let Some(k) = units[s..end].iter().position(|&u| set.allows(u)) else {
                    return false;
                };
                s += k;
                if flags.unicode && !is_char_boundary(units, s) {
                    s += 1;
                    continue;
                }
            }
            if vm::run_with(
                scratch,
                prog,
                units,
                s,
                self.group_count,
                flags,
                steps,
                budget,
                guards,
                out,
            ) {
                return true;
            }
            // A failed attempt at the head of a `C+x` run (`x` outside `C`)
            // fails at every later start inside the same run too: from any of
            // them `C+` can only end where the run ends (an earlier stop would
            // need `x` inside the run), leaving the rest of the match exactly
            // as it was. Skip to the end of the run.
            if let Some(pc) = self.lead_run
                && core::ptr::eq(prog, self.prog.as_slice())
                && let Some(class) = prog.get(pc)
                && units
                    .get(s)
                    .is_some_and(|&u| vm::single_consume_matches(class, u32::from(u), flags))
            {
                s += 1;
                while units
                    .get(s)
                    .is_some_and(|&u| vm::single_consume_matches(class, u32::from(u), flags))
                {
                    s += 1;
                }
                continue;
            }
            s = advance_string_index(units, s, flags.unicode);
        }
        false
    }

    /// Replaces matches in `text` with `replacement`, honoring the `g` flag
    /// (otherwise only the first match). `$&` in the replacement inserts the
    /// whole match and `$1`..`$9` insert capture groups.
    #[must_use]
    pub fn replace(&self, text: &str, replacement: &str) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut pos = 0;
        while pos <= chars.len() {
            let Some(caps) = self.captures_at(&chars, pos) else {
                break;
            };
            let (ms, me) = caps.whole();
            out.extend(&chars[pos..ms]);
            expand_replacement(replacement, &chars, &caps, &mut out);
            if me > ms {
                pos = me;
            } else {
                // Empty match: emit one char and advance so we make progress.
                if me < chars.len() {
                    out.push(chars[me]);
                }
                pos = me + 1;
            }
            if !self.flags.global {
                break;
            }
        }
        out.extend(&chars[pos.min(chars.len())..]);
        out
    }
}

/// `AdvanceStringIndex(S, index, fullUnicode)`: the next position a match may
/// begin at after a failed attempt at `s`. With `u` set a surrogate pair is one
/// character, so the scan steps over both units and never starts inside a pair.
fn advance_string_index<T: Unit>(units: &[T], s: usize, unicode: bool) -> usize {
    if unicode
        && let Some(hi) = units.get(s).map(|v| v.u())
        && (0xD800..=0xDBFF).contains(&hi)
        && units
            .get(s + 1)
            .is_some_and(|lo| (0xDC00..=0xDFFF).contains(&lo.u()))
    {
        return s + 2;
    }
    s + 1
}

/// Whether unit index `s` is the start of a character or the end of the
/// subject — false only for the low half of a surrogate pair. Used in `u`
/// mode, where a match may not begin inside a pair.
fn is_char_boundary<T: Unit>(units: &[T], s: usize) -> bool {
    s == 0
        || s >= units.len()
        || !(0xDC00..=0xDFFF).contains(&units[s].u())
        || !(0xD800..=0xDBFF).contains(&units[s - 1].u())
}

/// Whether `prog` can only match at the position the scan starts from: every
/// path from the entry reaches a `^` assertion before it consumes input or
/// matches.
///
/// Walks the control-flow graph, following `Jmp`/`Split` and passing through the
/// zero-width bookkeeping instructions. Reaching a consuming instruction — or
/// `Match` — without having passed `Assert::Start` proves the pattern can match
/// somewhere other than the start, so the answer is `false`. Anything unhandled
/// answers `false` too, which only costs the optimization.
///
/// Deliberately conservative in three places: an `Assert::Start` *inside* a
/// lookaround does not count (the lookaround is zero-width and may be negated),
/// a revisited instruction contributes no new path (any real counterexample is
/// found on some first visit), and an inline-modifier scope gives up entirely
/// since `(?m:^)` would make the assertion match at every line start.
///
/// The result holds only when the `m` flag is off — the caller checks that.
fn program_is_anchored(prog: &[vm::Inst]) -> bool {
    use vm::{Assert, Inst};
    let mut seen = alloc::vec![false; prog.len()];
    let mut stack = alloc::vec![0usize];
    while let Some(pc) = stack.pop() {
        let Some(inst) = prog.get(pc) else {
            return false;
        };
        if core::mem::replace(&mut seen[pc], true) {
            continue;
        }
        match inst {
            // Pinned to the subject start: this path cannot match anywhere else.
            Inst::Assert(Assert::Start) => {}
            Inst::Jmp(t) => stack.push(*t),
            Inst::Split(a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            // Zero-width and position-agnostic: keep looking for the `^`.
            Inst::Save(_)
            | Inst::ClearCaptures { .. }
            | Inst::Mark
            | Inst::EmptyFail
            | Inst::Assert(Assert::End | Assert::WordBoundary | Assert::NotWordBoundary)
            | Inst::Look { .. }
            | Inst::LookBehind { .. } => stack.push(pc + 1),
            // Never matches, so this path proves nothing.
            Inst::Fail => {}
            // Consumes input, matches, or changes the meaning of `^`.
            _ => return false,
        }
    }
    true
}

/// The single code unit every match of `prog` must start with, or `None` when
/// there is no such unit.
///
/// Same walk as [`program_is_anchored`]: follow control flow to the first
/// input-consuming instruction on each path. If every path reaches the *same*
/// `Inst::Char`, that unit is required and a scan can skip offsets without it.
/// Anything else — two different literals, a class, `.`, a backreference, or a
/// reachable `Match` (the pattern matches empty) — means no single unit is
/// required.
///
/// Astral literals are excluded: in `u` mode one `Char` spans a surrogate pair,
/// and filtering on the high surrogate alone would be a different predicate than
/// the one the matcher applies. Only costs the optimization.
///
/// The result holds only when `i` is off — the caller checks that, since under
/// case folding the literal stands for a class rather than one unit.
/// The set of Latin-1 code units that can begin a match.
///
/// `first_unit` only fires when *one* literal is required, so a class-led
/// pattern (`/\s+/`) filtered nothing and started the matcher at every offset —
/// which is what made `"word ".repeat(120_000).split(/\s+/)` ~95× slower than
/// node. This covers the class case with a 256-bit map.
///
/// Only units below 256 are represented. A code unit at or above 256 may be a
/// lone surrogate, or the lead of a pair standing for an astral code point, so
/// deciding it would mean reasoning about the decode as well as the class;
/// those units are conservatively always allowed. That costs nothing on the
/// ASCII-dominated subjects this exists to speed up, and keeps the filter a
/// pure subset of what the matcher accepts.
struct StartSet {
    /// Bit `u` set iff code unit `u` can begin a match.
    latin1: [u64; 4],
}

impl StartSet {
    fn allows(&self, unit: u16) -> bool {
        // Units >= 256 are not represented and are always candidates.
        unit >= 256 || self.latin1[usize::from(unit >> 6)] & (1u64 << (unit & 63)) != 0
    }
}

/// Builds the [`StartSet`] for a program, or `None` when no useful filter
/// exists (a reachable `Match`, a backreference, or a first instruction that
/// accepts every Latin-1 unit anyway).
///
/// Walks the same CFG as [`program_first_unit`], but instead of demanding one
/// shared literal it unions the accepted units of every first-consuming
/// instruction on any path. Membership comes from
/// [`vm::single_consume_matches`] — the matcher's own predicate — so the filter
/// cannot disagree with it and skip an offset that would have matched. That
/// also means `i` needs no special case here: the folding is inside the
/// predicate, unlike the raw equality `first_unit` does.
fn program_start_set(prog: &[vm::Inst], flags: Flags) -> Option<StartSet> {
    use vm::Inst;
    let mut set = StartSet { latin1: [0; 4] };
    let mut seen = alloc::vec![false; prog.len()];
    let mut stack = alloc::vec![0usize];
    while let Some(pc) = stack.pop() {
        let inst = prog.get(pc)?;
        if core::mem::replace(&mut seen[pc], true) {
            continue;
        }
        match inst {
            Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. } => {
                for u in 0u32..256 {
                    if vm::single_consume_matches(inst, u, flags) {
                        set.latin1[(u >> 6) as usize] |= 1u64 << (u & 63);
                    }
                }
            }
            Inst::Jmp(t) => stack.push(*t),
            Inst::Split(a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            // Zero-width: whatever a match must start with is still ahead.
            Inst::Save(_)
            | Inst::ClearCaptures { .. }
            | Inst::Mark
            | Inst::EmptyFail
            | Inst::Assert(_)
            | Inst::Look { .. }
            | Inst::LookBehind { .. } => stack.push(pc + 1),
            // Never matches: contributes no path.
            Inst::Fail => {}
            // A reachable `Match` means the empty string matches anywhere, and a
            // backreference's text is not known until run time.
            _ => return None,
        }
    }
    // The filter costs a bitmap test per offset, so it only pays if it rejects
    // a worthwhile share of them. A `.`-led pattern accepts all but the line
    // terminators — technically a filter, practically pure overhead. Require it
    // to rule out at least a quarter of the Latin-1 range.
    let accepted: u32 = set.latin1.iter().map(|w| w.count_ones()).sum();
    (accepted <= 192).then_some(set)
}

/// The index of `C` when `prog` begins (past capture saves) with a greedy
/// `C+` over a plain character class — compiled as `C; Split(body, exit);
/// C; Jmp` — whose exit (past capture saves) is a literal that `C` does not
/// match. Only for programs whose outcome from a given position cannot depend
/// on where the match began: no backreference, lookaround or inline-flag
/// scope anywhere, and none of the `i`/`u`/`v` flags (so membership is a
/// plain per-unit test).
fn program_lead_run(prog: &[vm::Inst], flags: Flags) -> Option<usize> {
    use vm::Inst;
    if flags.ignore_case || flags.unicode || flags.unicode_sets {
        return None;
    }
    if prog.iter().any(|i| {
        matches!(
            i,
            Inst::Backref(_)
                | Inst::BackrefMulti(_)
                | Inst::Look { .. }
                | Inst::LookBehind { .. }
                | Inst::PushFlags(_)
                | Inst::PopFlags
        )
    }) {
        return None;
    }
    let skip_saves = |mut pc: usize| {
        while matches!(prog.get(pc), Some(Inst::Save(_))) {
            pc += 1;
        }
        pc
    };
    let c = skip_saves(0);
    if !matches!(prog.get(c), Some(Inst::Class(_))) {
        return None;
    }
    let Some(&Inst::Split(body, exit)) = prog.get(c + 1) else {
        return None;
    };
    if body != c + 2
        || !matches!(prog.get(c + 2), Some(Inst::Class(_)))
        || !matches!(prog.get(c + 3), Some(&Inst::Jmp(j)) if j == c + 1)
        || exit != c + 4
    {
        return None;
    }
    let Some(&Inst::Char(x)) = prog.get(skip_saves(exit)) else {
        return None;
    };
    // `x` must be outside `C`; the two copies of `C` are the same atom.
    let class = prog.get(c)?;
    if vm::single_consume_matches(class, x, flags)
        || vm::single_consume_matches(&prog[c + 2], x, flags)
    {
        return None;
    }
    Some(c)
}

/// Whether [`Regex::tail_run_find`] serves `A+$` patterns
/// (`KATAAN_RX_TAILRUN=0` turns it off; read once per process).
fn tail_run_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_RX_TAILRUN").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// The index of the atom `A` when `prog` is exactly `A+$` — `Save(0); A;
/// Split(body, exit); A; Jmp; Assert(End); Save(1); Match` with `A` a
/// one-unit atom (a literal, `.` or a class) — compiled under flags without
/// `m` (so `$` is the subject's end), `u` or `v` (so the atom consumes one
/// code unit, by a per-unit predicate). `None` for anything else.
fn program_tail_run(prog: &[vm::Inst], flags: Flags) -> Option<usize> {
    use vm::{Assert, Inst};
    if flags.multiline || flags.unicode || flags.unicode_sets {
        return None;
    }
    let atom = |i: &Inst| {
        matches!(
            i,
            Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. }
        )
    };
    match prog {
        [
            Inst::Save(0),
            a,
            Inst::Split(3, 5) | Inst::Split(5, 3),
            b,
            Inst::Jmp(2),
            Inst::Assert(Assert::End),
            Inst::Save(1),
            Inst::Match,
        ] if atom(a) && atom(b) => {
            // The two copies are one atom: the same acceptance everywhere.
            let same = (0u32..256).all(|u| {
                vm::single_consume_matches(a, u, flags) == vm::single_consume_matches(b, u, flags)
            });
            same.then_some(1)
        }
        _ => None,
    }
}

fn program_first_unit(prog: &[vm::Inst]) -> Option<u16> {
    use vm::Inst;
    let mut seen = alloc::vec![false; prog.len()];
    let mut stack = alloc::vec![0usize];
    let mut required: Option<u16> = None;
    while let Some(pc) = stack.pop() {
        let inst = prog.get(pc)?;
        if core::mem::replace(&mut seen[pc], true) {
            continue;
        }
        match inst {
            // The first thing this path consumes. Every path must agree.
            Inst::Char(c) => {
                let unit = u16::try_from(*c).ok()?;
                match required {
                    None => required = Some(unit),
                    Some(prev) if prev == unit => {}
                    Some(_) => return None,
                }
            }
            Inst::Jmp(t) => stack.push(*t),
            Inst::Split(a, b) => {
                stack.push(*a);
                stack.push(*b);
            }
            // Zero-width: the required unit, if any, is still ahead.
            Inst::Save(_)
            | Inst::ClearCaptures { .. }
            | Inst::Mark
            | Inst::EmptyFail
            | Inst::Assert(_)
            | Inst::Look { .. }
            | Inst::LookBehind { .. } => stack.push(pc + 1),
            // Never matches: contributes no path, so no required unit either.
            Inst::Fail => {}
            _ => return None,
        }
    }
    required
}

/// Expands a replacement template (`$&`, `$1`..`$9`) for one match.
fn expand_replacement(template: &str, chars: &[char], caps: &Captures, out: &mut String) {
    let t: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < t.len() {
        if t[i] == '$' && i + 1 < t.len() {
            match t[i + 1] {
                '&' => {
                    let (s, e) = caps.whole();
                    out.extend(&chars[s..e]);
                    i += 2;
                    continue;
                }
                d @ '1'..='9' => {
                    let idx = d as usize - '0' as usize;
                    if let Some((s, e)) = caps.group(idx) {
                        out.extend(&chars[s..e]);
                    }
                    i += 2;
                    continue;
                }
                '$' => {
                    out.push('$');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(t[i]);
        i += 1;
    }
}

/// The literal a match must be preceded by when `prog` begins — past capture
/// saves — with a positive lookbehind whose body is a plain non-empty
/// literal of BMP non-surrogate characters (`(?<=latency=)…`): the
/// lookbehind holds at `s` exactly when the subject's units ending at `s`
/// are that literal, so no other position can start a match. Compiled in
/// reverse, the body is its characters last-first, then `Match`. (The
/// caller rules out `i`, under which a literal is a class.)
fn program_lookbehind_literal(prog: &[vm::Inst]) -> Option<alloc::vec::Vec<u16>> {
    use vm::Inst;
    let mut pc = 0;
    while matches!(prog.get(pc), Some(Inst::Save(_))) {
        pc += 1;
    }
    let Some(Inst::LookBehind {
        neg: false,
        prog: body,
    }) = prog.get(pc)
    else {
        return None;
    };
    let (Inst::Match, chars) = body.split_last()? else {
        return None;
    };
    if chars.is_empty() {
        return None;
    }
    let mut lit = alloc::vec::Vec::with_capacity(chars.len());
    for inst in chars.iter().rev() {
        let Inst::Char(c) = inst else {
            return None;
        };
        let u = u16::try_from(*c).ok()?;
        if (0xD800..0xE000).contains(&u) {
            return None;
        }
        lit.push(u);
    }
    Some(lit)
}

/// Whether a set of consuming instructions accepts the same code units under
/// `a` as under `b`: the flags [`vm::single_consume_matches`] reads agree.
fn flags_same(a: Flags, b: Flags) -> bool {
    a.ignore_case == b.ignore_case
        && a.dotall == b.dotall
        && a.unicode == b.unicode
        && a.unicode_sets == b.unicode_sets
}
