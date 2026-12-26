//! A fast matcher for *linear* patterns: a straight sequence of literals,
//! single-character sets, single-character quantifiers (`\d+`, `[a-z]*?`,
//! `x{2,5}`), capture-group boundaries and zero-width assertions — no
//! quantified group, no lookaround, no backreference — optionally with one
//! alternation (`^\s+|\s+$`, `(https?|ftp):`). Most regexes in real programs
//! have this shape (`/(\w+)@([\w.]+)/`, `/page\/(\d)9\d/`, `/\d+/g`).
//!
//! It accepts exactly what the backtracking VM ([`super::vm`]) accepts, in
//! the same preference order, but runs on flat step lists with an explicit,
//! bounded choice stack instead of one recursive call per instruction:
//!
//! * a sequence has one path through it, so every capture boundary is written
//!   again on every retry of the steps after a choice point — nothing has to
//!   be restored when backtracking;
//! * each quantifier step leaves at most one choice point, so the stack depth
//!   is bounded by the number of quantifier steps (known at compile time);
//! * an alternation `P(A|B)S` whose prefix `P` makes no choice is tried as the
//!   two sequences `PAS` and `PBS`, in that order: a depth-first search
//!   exhausts every way of matching `PAS` (all of `A`'s choices and all of
//!   `S`'s) before it first tries `B`, exactly as the VM's does;
//! * outside `u`/`v` mode every consume is one code unit, so a greedy step
//!   backs off by plain index decrement and set membership is a bit test for
//!   Latin-1 units; in `u`/`v` mode a consume reads a whole code point.
//!
//! The steps are derived from the compiled VM program, and every set's
//! membership is the VM's own predicate ([`vm::single_consume_matches`]),
//! tabulated for Latin-1 and called directly above it, so the two engines
//! cannot disagree about what a character class contains.

use super::prefix::Prefix;
use super::vm::{self, Assert, ClassMember, Inst};
use super::{Flags, Unit};
use alloc::vec::Vec;
use core::cell::Cell;

/// Membership of the code points at or above 256 in a [`Set`].
#[derive(Clone, Copy)]
enum High {
    /// No code point >= 256 is a member.
    None,
    /// Ask the VM predicate for the instruction at this program index.
    Check(usize),
    /// Every unit >= 256 may start a match (a start filter only).
    Any,
}

/// One character set: the Latin-1 bitmap plus the rule above it.
struct Set {
    latin1: [u64; 4],
    high: High,
}

impl Set {
    /// Whether code point (or, outside `u` mode, code unit) `c` is a member.
    #[inline(always)]
    fn has(&self, c: u32, prog: &[Inst], flags: Flags) -> bool {
        if c < 256 {
            return self.latin1[(c >> 6) as usize] & (1u64 << (c & 63)) != 0;
        }
        match self.high {
            High::None => false,
            High::Check(pc) => vm::single_consume_matches(&prog[pc], c, flags),
            High::Any => true,
        }
    }

    /// Whether a match whose first character is in this set may begin with
    /// code unit `u`: exact below 256; above, a `u`-mode unit may be the lead
    /// half of a pair, so anything but an empty high range is a candidate.
    #[inline(always)]
    fn may_start(&self, u: u16, prog: &[Inst], flags: Flags) -> bool {
        if u < 256 || !flags.unicode {
            return self.has(u32::from(u), prog, flags);
        }
        !matches!(self.high, High::None)
    }
}

#[derive(Clone, Copy)]
enum Step {
    /// Record the position in capture slot `n`.
    Save(usize),
    /// One exact code unit (never a surrogate in `u` mode, so the unit is a
    /// whole character there too).
    Unit(u16),
    /// One character from a set.
    One(usize),
    /// Up to `max` characters from a set (unbounded when `None`), greedy or
    /// lazy. `next_unit` is the literal the steps after it must begin with,
    /// if any, so a greedy back-off only stops where that literal is.
    Rep {
        set: usize,
        max: Option<usize>,
        greedy: bool,
        next_unit: Option<u16>,
    },
    /// A greedy [`Step::Rep`] whose following steps (captures aside) begin
    /// with a `$` that holds only at the end of the subject (no `m` flag):
    /// only taking every character up to the end can succeed, and backing
    /// off never can, so it leaves no choice point.
    RepEnd {
        set: usize,
        max: Option<usize>,
    },
    /// A zero-width assertion (an index into [`ASSERTS`]).
    Assert(u8),
    Match,
}

const ASSERTS: [Assert; 4] = [
    Assert::Start,
    Assert::End,
    Assert::WordBoundary,
    Assert::NotWordBoundary,
];

/// A linear program; see the module docs.
pub(crate) struct Linear {
    /// The sequences tried, in order, at each start position.
    branches: Vec<Vec<Step>>,
    sets: Vec<Set>,
    /// The most quantifier steps in a branch, which bounds the choice-stack
    /// depth.
    reps: usize,
    slots: usize,
    /// What a match must begin with, to skip offsets that cannot start one.
    first: First,
    /// `(A, B, x)` when the one branch opens with `A B* x` (captures aside)
    /// and the literal `x` is outside `B`; see [`Linear::find`].
    lead_run: Option<(usize, usize, u16)>,
    /// The literal every match opens with (captures aside), when the one
    /// branch begins with at least two exact units: a candidate start whose
    /// text differs is skipped without an attempt.
    lead_lit: Vec<u16>,
    /// When the one branch opens (captures aside) with an unbounded `B*`
    /// (`(None, B)`) or with `A B*` (`(Some(A), B)`), outside `u` mode: the
    /// run skip of [`Linear::find_on`].
    skip_run: Option<(Option<usize>, usize)>,
    /// The one branch as a choice-free sequence, when no quantifier of it
    /// can ever give back what it took (see [`det_steps`]): each attempt is
    /// then one pass, with no choice stack.
    det: Option<Vec<Det>>,
    /// When the one branch is a plain literal (exact units, with capture
    /// boundaries among them and nothing else): its length, and each
    /// boundary's slot and offset in it. Where the opening's scan has
    /// matched every unit of it, that is the match.
    literal: Option<(usize, Vec<(usize, usize)>)>,
}

/// A step of a choice-free sequence ([`Linear::det`]).
#[derive(Clone, Copy)]
enum Det {
    /// Record the position in capture slot `n`.
    Save(usize),
    /// One exact code unit.
    Unit(u16),
    /// Between `min` and `max` units of a set (`usize::MAX`: unbounded),
    /// as many as there are.
    Run { set: usize, min: usize, max: usize },
}

/// The steps of `steps` (one branch, outside `u` mode) as a choice-free
/// sequence, when its every greedy quantifier is followed by text no unit
/// of its set can begin: a unit it gave back would then have to start what
/// follows, which no such unit can, so backing off never finds a match that
/// taking every unit missed (and when what follows can match empty, taking
/// every unit never fails). `None` for a branch with an assertion, a lazy
/// quantifier, or a quantifier whose set may meet what follows it.
fn det_steps(steps: &[Step], sets: &[Set], prog: &[Inst], flags: Flags) -> Option<Vec<Det>> {
    if flags.unicode || !det_enabled() {
        return None;
    }
    let mut out = Vec::with_capacity(steps.len());
    for st in steps {
        out.push(match *st {
            Step::Save(n) => Det::Save(n),
            Step::Unit(u) => Det::Unit(u),
            Step::One(k) => Det::Run {
                set: k,
                min: 1,
                max: 1,
            },
            Step::Rep {
                set,
                max,
                greedy: true,
                ..
            } => Det::Run {
                set,
                min: 0,
                max: max.unwrap_or(usize::MAX),
            },
            Step::Match => break,
            _ => return None,
        });
    }
    if !matches!(steps.last(), Some(Step::Match)) {
        return None;
    }
    // Every step that makes a choice (a run of variable length) against
    // the units that can begin what follows it: those of each step up to
    // and including the first that must consume.
    for (i, d) in out.iter().enumerate() {
        let Det::Run { set, min, max } = *d else {
            continue;
        };
        if min == max {
            continue;
        }
        let mine = &sets[set];
        for next in &out[i + 1..] {
            match *next {
                Det::Save(_) => {}
                Det::Unit(u) => {
                    if mine.has(u32::from(u), prog, flags) {
                        return None;
                    }
                    break;
                }
                Det::Run { set: k, min: m, .. } => {
                    let other = &sets[k];
                    if mine
                        .latin1
                        .iter()
                        .zip(&other.latin1)
                        .any(|(a, b)| a & b != 0)
                        || (!matches!(mine.high, High::None) && !matches!(other.high, High::None))
                    {
                        return None;
                    }
                    if m > 0 {
                        break;
                    }
                }
            }
        }
    }
    Some(out)
}

/// Whether [`det_steps`] may stand in for the backtracking attempt
/// (`KATAAN_RX_DET=0` never does).
fn det_enabled() -> bool {
    #[cfg(feature = "std")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("KATAAN_RX_DET").is_none_or(|v| v != "0"))
    }
    #[cfg(not(feature = "std"))]
    {
        true
    }
}

/// The unit every match begins with.
#[derive(Clone, Copy)]
enum First {
    Unit(u16),
    Set(usize),
    /// Anything, or nothing (an empty match is possible).
    Any,
}

/// The result of one attempt.
enum Outcome {
    Match,
    NoMatch,
    /// The shared step budget ran out: the whole find gives up, as the VM does.
    Abort,
}

#[derive(Clone, Copy, Default)]
struct Choice {
    /// The `Rep` step this choice belongs to.
    step: usize,
    /// The position the steps after it were last tried at.
    cur: usize,
    /// Greedy: the lowest position it may back off to. Lazy: how many more
    /// characters it may take.
    bound: usize,
}

const STACK_CHOICES: usize = 16;

/// At most this many branches (one alternation's).
const MAX_BRANCHES: usize = 16;

/// Parses the steps of `prog[pc..end]` (to the `Match` when `end` is `None`)
/// into `out`. Stops early, returning the program index, at a `Split` that is
/// not a single-character quantifier (an alternation); returns `end` (or the
/// `Match` index) when the whole range is a sequence. `None` if anything in it
/// cannot be expressed.
fn parse_seq(
    prog: &[Inst],
    mut pc: usize,
    end: Option<usize>,
    flags: Flags,
    sets: &mut Vec<Set>,
    out: &mut Vec<Step>,
) -> Option<usize> {
    let new_set = |pc: usize, sets: &mut Vec<Set>| -> usize {
        sets.push(make_set(&prog[pc], pc, flags));
        sets.len() - 1
    };
    loop {
        if Some(pc) == end {
            return Some(pc);
        }
        match prog.get(pc)? {
            Inst::Save(s) => {
                out.push(Step::Save(*s));
                pc += 1;
            }
            Inst::Char(c)
                if !flags.ignore_case
                    && *c <= 0xFFFF
                    && !(flags.unicode && (0xD800..=0xDFFF).contains(c)) =>
            {
                out.push(Step::Unit(*c as u16));
                pc += 1;
            }
            Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. } => {
                out.push(Step::One(new_set(pc, sets)));
                pc += 1;
            }
            Inst::Assert(a) => {
                out.push(Step::Assert(match a {
                    Assert::Start => 0,
                    Assert::End => 1,
                    Assert::WordBoundary => 2,
                    Assert::NotWordBoundary => 3,
                }));
                pc += 1;
            }
            Inst::Match => {
                if end.is_some() {
                    return None;
                }
                out.push(Step::Match);
                return Some(pc);
            }
            Inst::Split(a, b) => {
                let (a, b) = (*a, *b);
                // `x*` / `x*?`: `Split; x; Jmp(split)`, continuing after it.
                if is_consume(prog.get(pc + 1))
                    && matches!(prog.get(pc + 2), Some(Inst::Jmp(t)) if *t == pc)
                    && ((a == pc + 1 && b == pc + 3) || (b == pc + 1 && a == pc + 3))
                {
                    out.push(Step::Rep {
                        set: new_set(pc + 1, sets),
                        max: None,
                        greedy: a == pc + 1,
                        next_unit: None,
                    });
                    pc += 3;
                    continue;
                }
                // `x{0,k}` (and the optional tail of `x{n,m}`): a nested
                // chain `Split(body, exit); x; Split(body, exit); x; … exit:`
                // where every split shares one exit — one choice of count.
                if let Some((count, greedy, exit)) = optional_chain(prog, pc) {
                    out.push(Step::Rep {
                        set: new_set(pc + 1, sets),
                        max: Some(count),
                        greedy,
                        next_unit: None,
                    });
                    pc = exit;
                    continue;
                }
                return Some(pc);
            }
            // Quantified groups, lookaround, backreferences, inline
            // modifiers: not a sequence.
            _ => return None,
        }
    }
}

/// Recognizes the optional chain of `x{0,count}` at `pc`, returning `(count,
/// greedy, exit)`.
fn optional_chain(prog: &[Inst], pc: usize) -> Option<(usize, bool, usize)> {
    let Some(&Inst::Split(a, b)) = prog.get(pc) else {
        return None;
    };
    let greedy = a == pc + 1;
    if !greedy && b != pc + 1 {
        return None;
    }
    let exit = if greedy { b } else { a };
    let mut q = pc;
    let mut count = 0usize;
    while q < exit {
        let Some(Inst::Split(x, y)) = prog.get(q) else {
            return None;
        };
        let (body, ex) = if greedy { (*x, *y) } else { (*y, *x) };
        if body != q + 1 || ex != exit || !is_consume(prog.get(q + 1)) {
            return None;
        }
        count += 1;
        q += 2;
    }
    (q == exit && count > 0).then_some((count, greedy, exit))
}

/// The branches `(start, stop)` and the join point of the alternation whose
/// first `Split` is at `pc`: `Split(b1, L2); b1; Jmp(end); L2: Split(b2, L3);
/// b2; Jmp(end); …; Ln: bn; end:`.
fn alternation(prog: &[Inst], pc: usize) -> Option<(Vec<(usize, usize)>, usize)> {
    let mut branches = Vec::new();
    let mut at = pc;
    let mut end = None;
    loop {
        if let Some(&Inst::Split(a, b)) = prog.get(at)
            && a == at + 1
            && b > a
            && let Some(&Inst::Jmp(e)) = prog.get(b - 1)
            && e >= b
            && end.is_none_or(|x| x == e)
        {
            end = Some(e);
            branches.push((a, b - 1));
            at = b;
            if branches.len() >= MAX_BRANCHES {
                return None;
            }
            continue;
        }
        let end = end?;
        branches.push((at, end));
        return Some((branches, end));
    }
}

impl Linear {
    /// Whether the bytes `ascii` are all ASCII (each byte its code unit) and
    /// no match can begin anywhere in them: every match begins with a unit
    /// of the start filter and none of them is there. `false` when the
    /// filter takes anything (an empty match is possible) or a byte is not
    /// ASCII.
    pub(crate) fn ascii_rejects(&self, ascii: &[u8]) -> bool {
        match self.first {
            First::Unit(u) => (u >= 0x80 || !ascii.contains(&(u as u8))) && ascii.is_ascii(),
            First::Set(k) => {
                // One pass for both questions: a byte of the set, or any
                // byte at or above 0x80 (not ASCII after all), stops it.
                let set = &self.sets[k].latin1;
                let stop = [set[0], set[1], !0, !0];
                !ascii
                    .iter()
                    .any(|&b| stop[usize::from(b >> 6)] & (1u64 << (b & 63)) != 0)
            }
            First::Any => false,
        }
    }

    /// Builds the linear form of `prog` (compiled with `flags`), or `None` when
    /// the program is not one.
    pub(crate) fn build(prog: &[Inst], flags: Flags, slots: usize) -> Option<Linear> {
        let mut sets: Vec<Set> = Vec::new();
        let mut prefix = Vec::new();
        let stop = parse_seq(prog, 0, None, flags, &mut sets, &mut prefix)?;
        let mut branches = Vec::new();
        if matches!(prog.get(stop), Some(Inst::Match)) {
            branches.push(prefix);
        } else {
            // An alternation. Splitting it off the prefix is only sound when
            // the prefix makes no choice of its own (see the module docs).
            if prefix.iter().any(|s| matches!(s, Step::Rep { .. })) {
                return None;
            }
            let (alts, end) = alternation(prog, stop)?;
            let mut suffix = Vec::new();
            let fin = parse_seq(prog, end, None, flags, &mut sets, &mut suffix)?;
            if !matches!(prog.get(fin), Some(Inst::Match)) {
                return None;
            }
            for (start, stop) in alts {
                let mut steps = prefix.clone();
                // The whole branch must be a sequence (no nested alternation).
                if parse_seq(prog, start, Some(stop), flags, &mut sets, &mut steps)? != stop {
                    return None;
                }
                steps.extend_from_slice(&suffix);
                branches.push(steps);
            }
        }
        let mut reps = 0usize;
        for steps in &mut branches {
            reps = reps.max(
                steps
                    .iter()
                    .filter(|s| matches!(s, Step::Rep { .. }))
                    .count(),
            );
            // The literal a greedy step's continuation must start with.
            for i in 0..steps.len() {
                if let Step::Rep { greedy: true, .. } = steps[i] {
                    let mut j = i + 1;
                    while let Some(Step::Save(_)) = steps.get(j) {
                        j += 1;
                    }
                    let lit = match steps.get(j) {
                        Some(Step::Unit(u)) => Some(*u),
                        _ => None,
                    };
                    let at_end = !flags.multiline && matches!(steps.get(j), Some(Step::Assert(1)));
                    if let Step::Rep { set, max, .. } = steps[i]
                        && at_end
                    {
                        steps[i] = Step::RepEnd { set, max };
                    } else if let Step::Rep { next_unit, .. } = &mut steps[i] {
                        *next_unit = lit;
                    }
                }
            }
        }
        let first = start_filter(&branches, &mut sets);
        let lead_run = match branches.as_slice() {
            [only] if !flags.unicode => {
                let consuming: Vec<&Step> = only
                    .iter()
                    .filter(|s| !matches!(s, Step::Save(_)))
                    .collect();
                match consuming.as_slice() {
                    [
                        Step::One(a),
                        Step::Rep {
                            set: b,
                            max: None,
                            greedy: true,
                            ..
                        },
                        Step::Unit(x),
                        ..,
                    ] if !sets[*b].has(u32::from(*x), prog, flags) => Some((*a, *b, *x)),
                    _ => None,
                }
            }
            _ => None,
        };
        let skip_run = match branches.as_slice() {
            [only] if !flags.unicode => {
                let mut consuming = only.iter().filter(|s| !matches!(s, Step::Save(_)));
                match (consuming.next(), consuming.next()) {
                    (
                        Some(Step::Rep { set, max: None, .. } | Step::RepEnd { set, max: None }),
                        _,
                    ) => Some((None, *set)),
                    (
                        Some(Step::One(a)),
                        Some(Step::Rep { set, max: None, .. } | Step::RepEnd { set, max: None }),
                    ) => Some((Some(*a), *set)),
                    _ => None,
                }
            }
            _ => None,
        };
        let lead_lit: Vec<u16> = match branches.as_slice() {
            [only] => only
                .iter()
                .filter(|s| !matches!(s, Step::Save(_)))
                .map_while(|s| match s {
                    Step::Unit(u) => Some(*u),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let det = match branches.as_slice() {
            [only] => det_steps(only, &sets, prog, flags),
            _ => None,
        };
        let literal = match branches.as_slice() {
            [only] => {
                let mut len = 0usize;
                let mut at = Vec::new();
                only.iter()
                    .try_for_each(|st| match *st {
                        Step::Save(n) => {
                            at.push((n, len));
                            Some(())
                        }
                        Step::Unit(_) => {
                            len += 1;
                            Some(())
                        }
                        Step::Match => Some(()),
                        _ => None,
                    })
                    .filter(|()| len > 0)
                    .map(|()| (len, at))
            }
            _ => None,
        };
        Some(Linear {
            det,
            literal,
            branches,
            sets,
            reps,
            slots,
            first,
            lead_run,
            lead_lit: if lead_lit.len() >= 2 {
                lead_lit
            } else {
                Vec::new()
            },
            skip_run,
        })
    }

    /// The number of capture slots an attempt writes.
    pub(crate) fn slots(&self) -> usize {
        self.slots
    }

    /// Finds the first match starting in `start..=last`, writing the raw slot
    /// positions (`usize::MAX` for an unset slot) into `saves`, which must hold
    /// [`Linear::slots`] entries. `None` means no match, including when the
    /// shared step budget runs out (the VM gives up the same way).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn find<T: Unit>(
        &self,
        prog: &[Inst],
        units: &[T],
        start: usize,
        last: usize,
        flags: Flags,
        prefix: Option<&Prefix>,
        saves: &mut [usize],
        steps_used: &Cell<u64>,
        budget: u64,
    ) -> Option<()> {
        let ctx = Run {
            prog,
            units,
            flags,
            prefix,
            steps_used,
            budget,
        };
        // A choice-free attempt takes no choice stack.
        if !flags.unicode && self.det.is_some() {
            return self.find_on::<false, T>(&ctx, start, last, saves, &mut []);
        }
        // Sized to the pattern: a typical one has a choice point or two, and
        // clearing the full stack array cost more than the attempt.
        let mut tiny;
        let mut small;
        let mut big: Vec<Choice>;
        let stack: &mut [Choice] = if self.reps <= 4 {
            tiny = [Choice::default(); 4];
            &mut tiny
        } else if self.reps <= STACK_CHOICES {
            small = [Choice::default(); STACK_CHOICES];
            &mut small
        } else {
            big = alloc::vec![Choice::default(); self.reps];
            &mut big
        };
        if flags.unicode {
            self.find_on::<true, T>(&ctx, start, last, saves, stack)
        } else {
            self.find_on::<false, T>(&ctx, start, last, saves, stack)
        }
    }

    fn find_on<const U: bool, T: Unit>(
        &self,
        ctx: &Run<'_, T>,
        start: usize,
        last: usize,
        saves: &mut [usize],
        stack: &mut [Choice],
    ) -> Option<()> {
        let (units, prog, flags) = (ctx.units, ctx.prog, ctx.flags);
        // Only offsets in `start..=last` (and inside the subject, except for
        // the empty match at its end) are candidates.
        let end = last.saturating_add(1).min(units.len());
        if !U && let Some(lead) = self.lead_run {
            return self.find_lead_run(ctx, lead, start, last, saves, stack);
        }
        let mut s = start;
        while s <= last {
            if let Some(pf) = ctx.prefix {
                s = pf.find(units, s, end, prog, flags)?;
            } else {
                match self.first {
                    First::Unit(u) => {
                        if s >= end {
                            return None;
                        }
                        s += T::find(&units[s..end], u)?;
                    }
                    First::Set(k) => {
                        if s >= end {
                            return None;
                        }
                        let set = &self.sets[k];
                        s += units[s..end]
                            .iter()
                            .position(|&x| set.may_start(x.u(), prog, flags))?;
                    }
                    First::Any => {}
                }
            }
            // In `u` mode a match can only begin on a character boundary.
            if U && !is_char_boundary(units, s) {
                s += 1;
                continue;
            }
            // An attempt here would fail within the opening literal (whose
            // units are never surrogates, so `s` is a character boundary).
            // (The prefix's scan has checked that literal and more.)
            if ctx.prefix.is_none()
                && !self.lead_lit.is_empty()
                && !starts_with_units(&units[s..], &self.lead_lit)
            {
                s += 1;
                continue;
            }
            // A plain literal the scan has matched unit for unit: the match,
            // its capture boundaries at their offsets.
            if let Some((n, at)) = &self.literal
                && ctx.prefix.and_then(Prefix::literal_len) == Some(*n)
            {
                saves.fill(usize::MAX);
                for &(slot, off) in at {
                    saves[slot] = s + off;
                }
                return Some(());
            }
            for steps in &self.branches {
                match self.run_on::<U, T>(ctx, steps, s, saves, stack) {
                    Outcome::Match => return Some(()),
                    Outcome::Abort => return None,
                    Outcome::NoMatch => {}
                }
            }
            // The attempt from `s` failed. When the pattern opens with a
            // run `B*` (after one `A`), every start inside that run fails
            // too: from a later start `p` the run can only stop somewhere
            // the run from `s` could also stop (the run's end is the same,
            // its start later), and from there on the steps see the same
            // subject at the same positions — nothing in a linear pattern
            // depends on where the match began. So skip past the run.
            s = match self.skip_run {
                Some(skip) if !U => self.skip_past_run(ctx, skip, s),
                _ => s + if U { char_len(units, s) } else { 1 },
            };
        }
        None
    }

    /// [`find_on`](Self::find_on) outside `u` mode for a pattern that opens
    /// with `A B* x` (`x` outside `B`): every match holds `x` right after its
    /// opening run, so the scan looks for the next `x` and only then for the
    /// run in front of it, instead of starting an attempt at every unit of `A`.
    ///
    /// With `q` the first `x` after the scan position `s`, a start `p` can
    /// reach `x` only if `units[p]` is in `A` and every unit strictly between
    /// `p` and `q` is in `B`: `B*` cannot stop early (the steps after it begin
    /// with `x`, which is not in `B`), and from any `p` whose run of `B` ends
    /// before `q` the unit there is not `x`. So the candidates are the units of
    /// `A` among `r - 1 ..= q - 1`, where `r..q` is the run of `B` before `q`,
    /// and the leftmost one is the only one worth an attempt: a failed attempt
    /// from it fails from every later start up to `q` too (they all see the
    /// same steps from `q` on). The candidates come in increasing order, so the
    /// first match found is the leftmost, as in [`find_on`](Self::find_on).
    fn find_lead_run<T: Unit>(
        &self,
        ctx: &Run<'_, T>,
        (a, b, x): (usize, usize, u16),
        start: usize,
        last: usize,
        saves: &mut [usize],
        stack: &mut [Choice],
    ) -> Option<()> {
        let (units, prog, flags) = (ctx.units, ctx.prog, ctx.flags);
        let (a, b) = (&self.sets[a], &self.sets[b]);
        let len = units.len();
        let mut s = start;
        while s <= last && s < len {
            // The next `x` that a start at `s` or later could reach.
            let q = s + 1 + T::find(units.get(s + 1..)?, x)?;
            let mut r = q;
            while r > s + 1 && b.has(u32::from(units[r - 1].u()), prog, flags) {
                r -= 1;
            }
            let Some(p) = (r - 1..q).find(|&p| a.has(u32::from(units[p].u()), prog, flags)) else {
                s = q;
                continue;
            };
            if p > last {
                return None;
            }
            match self.run_on::<false, T>(ctx, &self.branches[0], p, saves, stack) {
                Outcome::Match => return Some(()),
                Outcome::Abort => return None,
                Outcome::NoMatch => {}
            }
            s = q.max(p + 1);
        }
        None
    }

    /// Where [`find_on`](Self::find_on) resumes after a failed attempt at
    /// `s` for a pattern that opens with the run `(a, b)` (see
    /// [`Linear::skip_run`]): past the run of `b` the attempt began, or
    /// `s + 1` when the opening `a` did not even match.
    #[inline(never)]
    fn skip_past_run<T: Unit>(
        &self,
        ctx: &Run<'_, T>,
        (a, b): (Option<usize>, usize),
        s: usize,
    ) -> usize {
        let (units, prog, flags) = (ctx.units, ctx.prog, ctx.flags);
        let set = &self.sets[b];
        let run_from = match a {
            None => s,
            Some(a)
                if units
                    .get(s)
                    .is_some_and(|&u| self.sets[a].has(u32::from(u.u()), prog, flags)) =>
            {
                s + 1
            }
            Some(_) => return s + 1,
        };
        let mut r = run_from;
        while r < units.len() && set.has(u32::from(units[r].u()), prog, flags) {
            r += 1;
        }
        // With `A B*`, the start at the run's end is a fresh one (its unit
        // is not in `B`, but may be in `A`); with a bare `B*`, a start there
        // stops the run at once, which the run from `s` could do too.
        if a.is_none() { r + 1 } else { r.max(s + 1) }
    }

    /// One attempt of the choice-free sequence `det` ([`Linear::det`]) at
    /// `start`, outside `u` mode: [`run_on`](Self::run_on)'s outcome, each
    /// run taking every unit it can.
    #[inline]
    fn det_run<T: Unit>(
        &self,
        ctx: &Run<'_, T>,
        det: &[Det],
        start: usize,
        saves: &mut [usize],
    ) -> Outcome {
        let (units, prog, flags) = (ctx.units, ctx.prog, ctx.flags);
        for s in saves.iter_mut() {
            *s = usize::MAX;
        }
        let len = units.len();
        let mut p = start;
        let mut work: u64 = 0;
        let mut ok = true;
        for d in det {
            match *d {
                Det::Save(n) => saves[n] = p,
                Det::Unit(u) => {
                    if p < len && units[p].u() == u {
                        p += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
                Det::Run { set, min, max } => {
                    let set = &self.sets[set];
                    let lo = p;
                    let limit = if max == usize::MAX {
                        len
                    } else {
                        len.min(p.saturating_add(max))
                    };
                    while p < limit && set.has(u32::from(units[p].u()), prog, flags) {
                        p += 1;
                    }
                    work += (p - lo) as u64;
                    if p - lo < min {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            if work > 0 {
                ctx.steps_used
                    .set(ctx.steps_used.get().saturating_add(work));
            }
            return Outcome::Match;
        }
        let n = ctx.steps_used.get().saturating_add(work + 1);
        ctx.steps_used.set(n);
        if n > ctx.budget {
            Outcome::Abort
        } else {
            Outcome::NoMatch
        }
    }

    /// One attempt of `steps` at `start`.
    fn run_on<const U: bool, T: Unit>(
        &self,
        ctx: &Run<'_, T>,
        steps: &[Step],
        start: usize,
        saves: &mut [usize],
        stack: &mut [Choice],
    ) -> Outcome {
        if !U && let Some(det) = &self.det {
            return self.det_run(ctx, det, start, saves);
        }
        let (units, prog, flags) = (ctx.units, ctx.prog, ctx.flags);
        for s in saves.iter_mut() {
            *s = usize::MAX;
        }
        let len = units.len();
        let mut depth = 0usize;
        let mut i = 0usize;
        let mut p = start;
        // Work done since the last flush into the shared counter.
        let mut work: u64 = 0;
        'run: loop {
            // Advance through the steps until one fails.
            let failed = loop {
                match steps[i] {
                    Step::Save(s) => {
                        saves[s] = p;
                        i += 1;
                    }
                    Step::Unit(u) => {
                        if p < len && units[p].u() == u {
                            p += 1;
                            i += 1;
                        } else {
                            break true;
                        }
                    }
                    Step::One(k) => match read::<U, T>(units, p) {
                        Some((c, n)) if self.sets[k].has(c, prog, flags) => {
                            p = n;
                            i += 1;
                        }
                        _ => break true,
                    },
                    Step::RepEnd { set, max } => {
                        let set = &self.sets[set];
                        let lo = p;
                        if U {
                            let mut left = max.unwrap_or(usize::MAX);
                            while left > 0
                                && let Some((c, n)) = read::<true, T>(units, p)
                                && set.has(c, prog, flags)
                            {
                                p = n;
                                left -= 1;
                            }
                        } else {
                            let limit = max.map_or(len, |m| len.min(p.saturating_add(m)));
                            while p < limit && set.has(u32::from(units[p].u()), prog, flags) {
                                p += 1;
                            }
                        }
                        work += (p - lo) as u64;
                        if p != len {
                            break true;
                        }
                        i += 1;
                    }
                    Step::Rep {
                        set,
                        max,
                        greedy,
                        next_unit,
                    } => {
                        let set = &self.sets[set];
                        let lo = p;
                        if greedy {
                            if U {
                                let mut left = max.unwrap_or(usize::MAX);
                                while left > 0
                                    && let Some((c, n)) = read::<true, T>(units, p)
                                    && set.has(c, prog, flags)
                                {
                                    p = n;
                                    left -= 1;
                                }
                            } else {
                                let limit = max.map_or(len, |m| len.min(p.saturating_add(m)));
                                while p < limit && set.has(u32::from(units[p].u()), prog, flags) {
                                    p += 1;
                                }
                            }
                            work += (p - lo) as u64;
                            // Back off to where the continuation can start.
                            if let Some(c) = next_unit
                                && units.get(p).map(|v| v.u()) != Some(c)
                            {
                                match units[lo..p].iter().rposition(|&u| u.u() == c) {
                                    Some(k) => p = lo + k,
                                    None => break true,
                                }
                            }
                            stack[depth] = Choice {
                                step: i,
                                cur: p,
                                bound: lo,
                            };
                        } else {
                            stack[depth] = Choice {
                                step: i,
                                cur: p,
                                bound: max.unwrap_or(usize::MAX),
                            };
                        }
                        depth += 1;
                        i += 1;
                    }
                    Step::Assert(a) => {
                        if vm::assert_ok(&ASSERTS[usize::from(a)], units, p, flags) {
                            i += 1;
                        } else {
                            break true;
                        }
                    }
                    Step::Match => break false,
                }
            };
            if !failed {
                if work > 0 {
                    ctx.steps_used
                        .set(ctx.steps_used.get().saturating_add(work));
                }
                return Outcome::Match;
            }
            // Backtrack into the most recent choice point that has an
            // alternative left.
            loop {
                work += 1;
                if work >= 4096 {
                    let n = ctx.steps_used.get().saturating_add(work);
                    ctx.steps_used.set(n);
                    work = 0;
                    if n > ctx.budget {
                        return Outcome::Abort;
                    }
                }
                if depth == 0 {
                    let n = ctx.steps_used.get().saturating_add(work);
                    ctx.steps_used.set(n);
                    return if n > ctx.budget {
                        Outcome::Abort
                    } else {
                        Outcome::NoMatch
                    };
                }
                let ch = &mut stack[depth - 1];
                let Step::Rep {
                    set,
                    greedy,
                    next_unit,
                    ..
                } = steps[ch.step]
                else {
                    unreachable!("choice points are only pushed by Rep steps");
                };
                if greedy {
                    if ch.cur == ch.bound {
                        depth -= 1;
                        continue;
                    }
                    let np = if let Some(c) = next_unit {
                        // `c` is never a surrogate, so each occurrence starts
                        // a character of the run.
                        match units[ch.bound..ch.cur].iter().rposition(|&u| u.u() == c) {
                            Some(k) => ch.bound + k,
                            None => {
                                depth -= 1;
                                continue;
                            }
                        }
                    } else if U
                        && ch.cur >= ch.bound + 2
                        && (0xDC00..=0xDFFF).contains(&units[ch.cur - 1].u())
                        && (0xD800..=0xDBFF).contains(&units[ch.cur - 2].u())
                    {
                        ch.cur - 2
                    } else {
                        ch.cur - 1
                    };
                    ch.cur = np;
                } else {
                    if ch.bound == 0 {
                        depth -= 1;
                        continue;
                    }
                    match read::<U, T>(units, ch.cur) {
                        Some((c, n)) if self.sets[set].has(c, prog, flags) => {
                            ch.cur = n;
                            ch.bound -= 1;
                        }
                        _ => {
                            depth -= 1;
                            continue;
                        }
                    }
                }
                i = ch.step + 1;
                p = ch.cur;
                continue 'run;
            }
        }
    }
}

/// The index of the first `x` in `hay`: the same answer as
/// `hay.iter().position(|&u| u == x)`, four units per step. Each group of four
/// is packed into a word and XORed with `x` in every lane, so a matching lane
/// becomes zero; the classic "has a zero lane" test (`(w - 1s) & !w & highs`)
/// then flags the group, and the exact lane is found by plain comparison.
#[inline]
pub(super) fn find_unit(hay: &[u16], x: u16) -> Option<usize> {
    const ONES: u64 = 0x0001_0001_0001_0001;
    const HIGHS: u64 = 0x8000_8000_8000_8000;
    let pat = ONES.wrapping_mul(u64::from(x));
    let (chunks, rest) = hay.as_chunks::<4>();
    for (i, c) in chunks.iter().enumerate() {
        let w = (u64::from(c[0])
            | u64::from(c[1]) << 16
            | u64::from(c[2]) << 32
            | u64::from(c[3]) << 48)
            ^ pat;
        if w.wrapping_sub(ONES) & !w & HIGHS != 0 {
            return c.iter().position(|&u| u == x).map(|k| i * 4 + k);
        }
    }
    rest.iter()
        .position(|&u| u == x)
        .map(|k| chunks.len() * 4 + k)
}

/// `hay.iter().position(|&b| b == x)`, eight bytes per step (the
/// byte-lane form of [`find_unit`]).
#[inline]
pub(super) fn find_byte(hay: &[u8], x: u8) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let pat = ONES.wrapping_mul(u64::from(x));
    let (chunks, rest) = hay.as_chunks::<8>();
    for (i, c) in chunks.iter().enumerate() {
        let w = u64::from_le_bytes(*c) ^ pat;
        if w.wrapping_sub(ONES) & !w & HIGHS != 0 {
            return c.iter().position(|&b| b == x).map(|k| i * 8 + k);
        }
    }
    rest.iter()
        .position(|&b| b == x)
        .map(|k| chunks.len() * 8 + k)
}

/// The per-find context of [`Linear::run_on`].
struct Run<'a, T> {
    prog: &'a [Inst],
    units: &'a [T],
    flags: Flags,
    /// The program's opening, to find candidate starts by (see
    /// [`super::prefix`]); built from `prog` under `flags`.
    prefix: Option<&'a Prefix>,
    steps_used: &'a Cell<u64>,
    budget: u64,
}

/// The character at `p` and the position after it: one unit outside `u`
/// mode; in `u` mode a well-formed surrogate pair is one code point.
#[inline(always)]
fn read<const U: bool, T: Unit>(units: &[T], p: usize) -> Option<(u32, usize)> {
    let u = units.get(p)?.u();
    if U && (0xD800..=0xDBFF).contains(&u)
        && let Some(lo) = units.get(p + 1).map(|v| v.u())
        && (0xDC00..=0xDFFF).contains(&lo)
    {
        let cp = 0x10000 + ((u32::from(u) - 0xD800) << 10) + (u32::from(lo) - 0xDC00);
        return Some((cp, p + 2));
    }
    Some((u32::from(u), p + 1))
}

/// The number of units the character at `s` spans in `u` mode (1 at the end).
fn char_len<T: Unit>(units: &[T], s: usize) -> usize {
    match read::<true, T>(units, s) {
        Some((_, n)) => n - s,
        None => 1,
    }
}

fn is_char_boundary<T: Unit>(units: &[T], s: usize) -> bool {
    s == 0
        || s >= units.len()
        || !(0xDC00..=0xDFFF).contains(&units[s].u())
        || !(0xD800..=0xDBFF).contains(&units[s - 1].u())
}

/// Whether `units` begins with the code units `lit`.
#[inline]
fn starts_with_units<T: Unit>(units: &[T], lit: &[u16]) -> bool {
    units.len() >= lit.len() && units.iter().zip(lit).all(|(a, &b)| a.u() == b)
}

fn is_consume(inst: Option<&Inst>) -> bool {
    matches!(
        inst,
        Some(Inst::Char(_) | Inst::Any | Inst::Class(_) | Inst::ClassSet { .. })
    )
}

/// The start filter for `branches`: the one unit or set every match begins
/// with, the union over the branches. Captures and assertions consume
/// nothing, so a branch's first character is whatever its first consuming
/// step takes (`\b[A-Z]` begins with `[A-Z]`).
fn start_filter(branches: &[Vec<Step>], sets: &mut Vec<Set>) -> First {
    let firsts: Vec<First> = branches
        .iter()
        .map(|steps| {
            match steps
                .iter()
                .find(|s| !matches!(s, Step::Save(_) | Step::Assert(_)))
            {
                Some(Step::Unit(u)) => First::Unit(*u),
                Some(Step::One(k)) => First::Set(*k),
                _ => First::Any,
            }
        })
        .collect();
    match firsts.as_slice() {
        [one] => *one,
        _ => {
            let mut union = Set {
                latin1: [0; 4],
                high: High::None,
            };
            for f in &firsts {
                match *f {
                    First::Any => return First::Any,
                    First::Unit(u) if u < 256 => {
                        union.latin1[usize::from(u >> 6)] |= 1u64 << (u & 63);
                    }
                    First::Unit(_) => union.high = High::Any,
                    First::Set(k) => {
                        for (w, x) in union.latin1.iter_mut().zip(sets[k].latin1) {
                            *w |= x;
                        }
                        if !matches!(sets[k].high, High::None) {
                            union.high = High::Any;
                        }
                    }
                }
            }
            sets.push(union);
            First::Set(sets.len() - 1)
        }
    }
}

/// The set a single-consume instruction accepts under `flags`.
fn make_set(inst: &Inst, pc: usize, flags: Flags) -> Set {
    let mut latin1 = [0u64; 4];
    for u in 0u32..256 {
        if vm::single_consume_matches(inst, u, flags) {
            latin1[(u >> 6) as usize] |= 1u64 << (u & 63);
        }
    }
    Set {
        latin1,
        high: if high_is_empty(inst, flags) {
            High::None
        } else {
            High::Check(pc)
        },
    }
}

/// Whether provably no code point >= 256 is accepted by `inst`. Outside `u`
/// mode a case-insensitive comparison never maps a non-ASCII unit onto an
/// ASCII one, so an all-ASCII class stays all-ASCII under `i`; under `u` it
/// can (`ſ` folds to `s`, the Kelvin sign to `k`), so nothing is assumed.
pub(super) fn high_is_empty(inst: &Inst, flags: Flags) -> bool {
    if flags.ignore_case && flags.unicode {
        return false;
    }
    let ceiling = if flags.ignore_case { 128 } else { 256 };
    match inst {
        Inst::Char(c) => *c < ceiling,
        Inst::Class(class) => {
            !class.neg
                && class.members.iter().all(|m| match m {
                    ClassMember::Char(c) => *c < ceiling,
                    ClassMember::Range(_, hi) => *hi < ceiling,
                    ClassMember::Shorthand(s) => matches!(
                        s,
                        super::parser::Shorthand::Digit | super::parser::Shorthand::Word
                    ),
                })
        }
        _ => false,
    }
}
