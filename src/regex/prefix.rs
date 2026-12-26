//! The opening of a program: for each of the first units of a match, the
//! set of units it can be (`/ab[cg]x/` opens with `a`, `b`, `[cg]`, `x`;
//! `/(?:foo|bar)\d/` with `[fb]`, `[oa]`, `[or]`, `\d`), and a scan for the
//! offsets where the subject holds all of them.
//!
//! The one-unit start filters of [`super::Regex`] look at a match's first
//! unit only, so `/ab[cg]x/` started the matcher at every `a` and let it fail
//! three units later. An opening rules those offsets out before any attempt:
//! candidates are found by testing two of its positions (the ones whose
//! units are least likely to occur in text) for a word's worth of offsets
//! at a time (eight bytes, or four UTF-16 units), and only an offset where
//! both hold has the whole opening checked.
//!
//! What a position accepts is the matcher's own predicate
//! ([`vm::single_consume_matches`]) for each atom that can consume there,
//! tabulated for Latin-1 and called on the atom itself above it, so the scan
//! cannot rule out an offset the matcher would have matched from. A probe is
//! an exact test of a position whose set is one or two units.

use super::vm::{self, Inst};
use super::{Flags, Unit};
use alloc::vec::Vec;

/// At most this many positions are tracked: enough to settle almost every
/// candidate, and a bound on the work per candidate.
const MAX_LEN: usize = 16;

/// A program longer than this is not analysed (the walk is linear in its
/// length per position).
const MAX_PROG: usize = 4096;

/// How many offsets a scan tests one by one before going a word at a time.
const HEAD: usize = 2;

/// The opening ends at a position more atoms than this can consume at (a
/// wide alternation): its set would admit nearly anything, and tabulating
/// it costs a pass over Latin-1 per atom.
const MAX_ATOMS: usize = 32;

/// What a position accepts above Latin-1.
#[derive(Clone, Copy)]
enum High {
    /// Nothing.
    None,
    /// What the atom at this program index accepts.
    One(usize),
    /// Anything (several atoms could consume there; a superset is enough).
    Any,
}

/// What one position of the opening accepts.
enum Pos {
    /// One of two code units (the same one twice for a single unit).
    Units(u16, u16),
    /// The Latin-1 units of the bitmap, and above them `high`.
    Set { latin1: [u64; 4], high: High },
}

impl Pos {
    #[inline(always)]
    fn has(&self, u: u16, prog: &[Inst], flags: Flags) -> bool {
        match *self {
            Pos::Units(x, y) => u == x || u == y,
            Pos::Set { ref latin1, high } => {
                if u < 256 {
                    latin1[usize::from(u >> 6)] & (1u64 << (u & 63)) != 0
                } else {
                    match high {
                        High::None => false,
                        High::One(pc) => vm::single_consume_matches(&prog[pc], u32::from(u), flags),
                        High::Any => true,
                    }
                }
            }
        }
    }
}

/// An exact test of a position whose set is the units `x` and `y`.
#[derive(Clone, Copy)]
struct Probe {
    at: usize,
    x: u16,
    y: u16,
}

impl Probe {
    #[inline(always)]
    fn hits(self, u: u16) -> bool {
        (u == self.x) | (u == self.y)
    }
}

/// A program's opening; see the module docs.
pub(crate) struct Prefix {
    pos: Vec<Pos>,
    /// The probe-able position whose units are rarest.
    a: Probe,
    /// The next rarest, at another position (`a` again when there is none).
    b: Probe,
    /// Whether every position is one exact unit.
    exact: bool,
}

/// Whether a program's opening is used to find candidate starts
/// (`KATAAN_RX_PREFIX=0` turns it off; read once per process).
fn enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_RX_PREFIX").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// Whether the consuming instruction `inst`, under `flags`, takes exactly one
/// code unit whenever it matches. Outside `u` mode every consume does. In `u`
/// mode a consume reads a whole code point, so only an atom that accepts no
/// astral one qualifies: a literal in the BMP (not a surrogate, and not under
/// `i`, whose `u`-mode folding is not reasoned about here), or a plain class
/// whose members all lie in the BMP.
fn one_unit(inst: &Inst, flags: Flags) -> bool {
    use super::parser::Shorthand;
    use vm::ClassMember;
    if !flags.unicode && !flags.unicode_sets {
        return true;
    }
    if flags.ignore_case {
        return false;
    }
    match inst {
        Inst::Char(c) => *c <= 0xFFFF && !(0xD800..=0xDFFF).contains(c),
        Inst::Class(class) => {
            !class.neg
                && class.members.iter().all(|m| match m {
                    ClassMember::Char(c) => *c <= 0xFFFF,
                    ClassMember::Range(_, hi) => *hi <= 0xFFFF,
                    ClassMember::Shorthand(s) => {
                        matches!(s, Shorthand::Digit | Shorthand::Word | Shorthand::Space)
                    }
                })
        }
        _ => false,
    }
}

/// How often the unit `u` turns up in typical text and source, on a rough
/// 0..=255 scale: the probes go to the positions whose units are rarest, so
/// that fewest offsets need the whole opening checked.
fn commonness(u: u16) -> u16 {
    let Ok(b) = u8::try_from(u) else {
        return 30;
    };
    match b {
        b' ' => 255,
        b'e' => 240,
        b't' => 230,
        b'a' => 225,
        b'o' | b'i' | b'n' => 215,
        b's' => 210,
        b'r' => 205,
        b'h' | b'l' => 190,
        b'd' | b'c' => 180,
        b'u' | b'\n' => 170,
        b'm' => 165,
        b'p' | b'.' | b',' => 160,
        b'f' => 155,
        b'g' | b'0'..=b'9' => 150,
        b'w' | b'y' => 145,
        b'b' => 140,
        b'"' | b'\'' | b'(' | b')' | b'=' | b';' | b':' | b'/' | b'-' | b'_' | b'\t' | b'\r' => 140,
        b'v' => 120,
        b'k' => 115,
        b'A'..=b'Z' => 110,
        b'x' => 90,
        b'j' => 80,
        b'q' | b'z' => 70,
        0x21..=0x7E => 100,
        0x80..=0xFF => 40,
        _ => 20,
    }
}

/// The position the one-unit atoms at `pcs` (all of those that can consume
/// at that offset, on any path) make together.
fn union_pos(prog: &[Inst], pcs: &[usize], flags: Flags) -> Pos {
    // Literals without `i` match their own unit alone.
    let mut exact: Vec<u16> = Vec::new();
    for &pc in pcs {
        match prog[pc] {
            Inst::Char(c) if !flags.ignore_case => {
                let Ok(u) = u16::try_from(c) else {
                    exact.clear();
                    break;
                };
                if !exact.contains(&u) {
                    exact.push(u);
                }
            }
            _ => {
                exact.clear();
                break;
            }
        }
    }
    match exact.as_slice() {
        [x] => return Pos::Units(*x, *x),
        [x, y] => return Pos::Units(*x, *y),
        _ => {}
    }
    let mut latin1 = [0u64; 4];
    let mut high = High::None;
    for &pc in pcs {
        let inst = &prog[pc];
        match *inst {
            // (Without `i` a literal's unit alone, so its bit alone.)
            Inst::Char(c) if !flags.ignore_case && c < 256 => {
                latin1[(c >> 6) as usize] |= 1u64 << (c & 63);
            }
            _ => {
                for u in 0u32..256 {
                    if vm::single_consume_matches(inst, u, flags) {
                        latin1[(u >> 6) as usize] |= 1u64 << (u & 63);
                    }
                }
            }
        }
        if !super::linear::high_is_empty(inst, flags) {
            high = match high {
                High::None => High::One(pc),
                _ => High::Any,
            };
        }
    }
    if matches!(high, High::None) {
        let mut members =
            (0u16..256).filter(|&u| latin1[usize::from(u >> 6)] & (1u64 << (u & 63)) != 0);
        let count: u32 = latin1.iter().map(|w| w.count_ones()).sum();
        if count <= 2
            && let Some(x) = members.next()
        {
            return Pos::Units(x, members.next().unwrap_or(x));
        }
    }
    Pos::Set { latin1, high }
}

impl Prefix {
    /// The opening of `prog` (compiled under `flags`), or `None` when it has
    /// no position a probe can test, or is one single unit (which the
    /// one-unit start filters already scan for).
    ///
    /// Position `k` is found by following every path from the atoms that
    /// consumed at `k - 1` (from the entry, for the first) through the
    /// instructions that consume nothing — capture saves, jumps and splits,
    /// assertions and lookaround, which can only narrow the matches — to the
    /// atoms that consume next. The opening ends at the first offset where a
    /// path can instead reach the `Match` (a match may end there), or an
    /// instruction whose effect is not followed here (a backreference, an
    /// inline-flag scope), or an atom that may take more than one unit. Up
    /// to there every match takes one unit per position, each one some
    /// atom's that the walk reached at that position, so the subject's unit
    /// at `p + k` must be in position `k`'s set for a match from `p`.
    pub(crate) fn build(prog: &[Inst], flags: Flags) -> Option<Prefix> {
        if !enabled() || prog.len() > MAX_PROG {
            return None;
        }
        let mut pos = Vec::new();
        let mut frontier = alloc::vec![0usize];
        let mut seen = alloc::vec![usize::MAX; prog.len()];
        let mut stack = Vec::new();
        let mut consumers = Vec::new();
        'walk: while pos.len() < MAX_LEN {
            let depth = pos.len();
            stack.clear();
            stack.extend_from_slice(&frontier);
            consumers.clear();
            while let Some(pc) = stack.pop() {
                let Some(inst) = prog.get(pc) else {
                    break 'walk;
                };
                if core::mem::replace(&mut seen[pc], depth) == depth {
                    continue;
                }
                match inst {
                    Inst::Save(_)
                    | Inst::Assert(_)
                    | Inst::Look { .. }
                    | Inst::LookBehind { .. }
                    | Inst::ClearCaptures { .. }
                    | Inst::Mark
                    | Inst::EmptyFail => stack.push(pc + 1),
                    Inst::Jmp(t) => stack.push(*t),
                    Inst::Split(a, b) => {
                        stack.push(*a);
                        stack.push(*b);
                    }
                    Inst::Fail => {}
                    Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. }
                        if one_unit(inst, flags) =>
                    {
                        consumers.push(pc);
                    }
                    _ => break 'walk,
                }
            }
            if consumers.is_empty() || consumers.len() > MAX_ATOMS {
                break;
            }
            pos.push(union_pos(prog, &consumers, flags));
            frontier.clear();
            frontier.extend(consumers.iter().map(|&pc| pc + 1));
        }
        let mut probes: Vec<(u16, Probe)> = pos
            .iter()
            .enumerate()
            .filter_map(|(at, p)| match *p {
                Pos::Units(x, y) => {
                    let rank = if x == y {
                        commonness(x)
                    } else {
                        commonness(x) + commonness(y)
                    };
                    Some((rank, Probe { at, x, y }))
                }
                Pos::Set { .. } => None,
            })
            .collect();
        probes.sort_by_key(|&(rank, p)| (rank, p.at));
        let (_, a) = *probes.first()?;
        let b = probes.get(1).map_or(a, |&(_, p)| p);
        if pos.len() == 1 && a.x == a.y {
            return None;
        }
        let exact = pos.iter().all(|p| matches!(*p, Pos::Units(x, y) if x == y));
        Some(Prefix { pos, a, b, exact })
    }

    /// The number of units the opening spans.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.pos.len()
    }

    /// The opening's length when every position is one exact unit — when
    /// [`find`](Self::find) has found a plain literal at the offset it
    /// returns.
    pub(crate) fn literal_len(&self) -> Option<usize> {
        self.exact.then_some(self.pos.len())
    }

    /// Whether the units from `p` on hold the whole opening (`prog` and
    /// `flags` as the prefix was built from).
    #[inline]
    fn holds<T: Unit>(&self, units: &[T], p: usize, prog: &[Inst], flags: Flags) -> bool {
        let Some(window) = units.get(p..p + self.pos.len()) else {
            return false;
        };
        window
            .iter()
            .zip(&self.pos)
            .all(|(u, pos)| pos.has(u.u(), prog, flags))
    }

    /// The first offset in `from..end` where `units` hold the whole opening
    /// (`prog` and `flags` as the prefix was built from), or `None`. No
    /// offset is skipped from which the program could match (see
    /// [`build`](Self::build)).
    ///
    /// The probes are tested a word of units at a time: XORing a packed
    /// word with a probe's unit in every lane turns each lane holding it
    /// into zero, and `(w - ONES) & !w & HIGHS` flags every zero lane (and
    /// at most some lanes above a zero one as well, which only costs a
    /// check of the whole opening there).
    pub(crate) fn find<T: Unit>(
        &self,
        units: &[T],
        from: usize,
        end: usize,
        prog: &[Inst],
        flags: Flags,
    ) -> Option<usize> {
        let n = self.pos.len();
        // One past the last offset the whole opening fits after.
        let stop = end.min(units.len().checked_sub(n)? + 1);
        let (a, b) = (self.a, self.b);
        let at = |p: usize| {
            a.hits(units[p + a.at].u())
                && b.hits(units[p + b.at].u())
                && self.holds(units, p, prog, flags)
        };
        // The next match is often a few units on (a scan resuming after a
        // match among dense ones): those offsets one by one first.
        let head = stop.min(from.saturating_add(HEAD));
        if let Some(q) = (from..head).find(|&q| at(q)) {
            return Some(q);
        }
        let mut p = head;
        let bits = T::BITS;
        let lanes = (64 / bits) as usize;
        let ones = u64::MAX / ((1u64 << bits) - 1);
        // A probe's units in every lane (twice the same for one unit); one
        // that is no unit of `T` (a byte subject's) can hold nowhere.
        let splat = |x: u16| (u64::from(x) < 1u64 << bits).then(|| ones * u64::from(x));
        let pair = |p: Probe| match (splat(p.x), splat(p.y)) {
            (Some(x), Some(y)) => Some((x, y)),
            (Some(x), None) | (None, Some(x)) => Some((x, x)),
            (None, None) => None,
        };
        let (pa, pb) = (pair(a)?, pair(b)?);
        // Whole words of offsets from `p`: the units at `p + at ..` for
        // each probe, which `stop <= units.len() - n + 1` and `at < n` keep
        // inside the subject.
        let words = stop.saturating_sub(p) / lanes;
        let mut wa = &units[p + a.at..p + a.at + words * lanes];
        let mut wb = &units[p + b.at..p + b.at + words * lanes];
        let (sa, sb) = (pa.0 == pa.1, pb.0 == pb.1);
        while let Some((k, mut hits)) = match (sa, sb) {
            (true, true) => word_hits::<T, true, true>(wa, wb, pa, pb),
            (true, false) => word_hits::<T, true, false>(wa, wb, pa, pb),
            (false, true) => word_hits::<T, false, true>(wa, wb, pa, pb),
            (false, false) => word_hits::<T, false, false>(wa, wb, pa, pb),
        } {
            let base = p + k * lanes;
            while hits != 0 {
                let q = base + (hits.trailing_zeros() / bits) as usize;
                if self.holds(units, q, prog, flags) {
                    return Some(q);
                }
                hits &= hits - 1;
            }
            p = base + lanes;
            wa = &wa[(k + 1) * lanes..];
            wb = &wb[(k + 1) * lanes..];
        }
        p += wa.len();
        (p..stop).find(|&q| at(q))
    }
}

/// The first word of `wa`/`wb` (whole words of `64 / T::BITS` units each, as
/// long as each other) where some lane of `wa` holds one of the units `a`
/// (packed into every lane) and the same lane of `wb` one of `b`: its index
/// and those lanes' high bits, or `None`. With `SA` (`SB`) the two units of
/// `a` (`b`) are the same one, tested once.
///
/// A lane holding the probe's unit XORs to zero, and `(v - ONES) & !v &
/// HIGHS` sets the high bit of every zero lane — and maybe of some lanes
/// above one (a borrow), which only costs the caller a check there.
#[inline]
fn word_hits<T: Unit, const SA: bool, const SB: bool>(
    wa: &[T],
    wb: &[T],
    a: (u64, u64),
    b: (u64, u64),
) -> Option<(usize, u64)> {
    let lanes = (64 / T::BITS) as usize;
    let ones = u64::MAX / ((1u64 << T::BITS) - 1);
    let highs = ones << (T::BITS - 1);
    let zeros = |v: u64| v.wrapping_sub(ones) & !v;
    wa.chunks_exact(lanes)
        .zip(wb.chunks_exact(lanes))
        .position(|(ca, cb)| {
            let (x, y) = (T::pack(ca), T::pack(cb));
            let ha = if SA {
                zeros(x ^ a.0)
            } else {
                zeros(x ^ a.0) | zeros(x ^ a.1)
            };
            let hb = if SB {
                zeros(y ^ b.0)
            } else {
                zeros(y ^ b.0) | zeros(y ^ b.1)
            };
            ha & hb & highs != 0
        })
        .map(|k| {
            let (x, y) = (
                T::pack(&wa[k * lanes..(k + 1) * lanes]),
                T::pack(&wb[k * lanes..(k + 1) * lanes]),
            );
            let ha = zeros(x ^ a.0) | zeros(x ^ a.1);
            let hb = zeros(y ^ b.0) | zeros(y ^ b.1);
            (k, ha & hb & highs)
        })
}
