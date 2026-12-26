//! **Recompilation** of an aarch64 baseline body whose cold call sites
//! settled: the call half of the x86-64 tier's `tierup`. A body compiled
//! before one of its call sites had any callee — top-level code's later
//! loop, entered by on-stack replacement when its first loop got hot —
//! inlined nothing there, and on aarch64 it was never recompiled: the
//! site's cache (`a64_generic::Sites::calls`), which the native call
//! sequence's slow path fills, later names the callee, but the back-edge
//! poll's question (`JitProto::wants_recompile`) had no answer for an
//! aarch64 body. Now it does ([`JitProto::a64_wants_recompile`]): a call
//! site cold at compile time, in the loop being polled for, that settled
//! on one callee an inliner could use (none other than the function
//! itself), checked every [`CHECK_EVERY`] polls while the function's
//! recompilation budget (`tierup::MAX_GENERATION`) lasts. The body then
//! leaves at the loop's header and the VM compiles the function again,
//! the site's callee (`JitProto::a64_call_hints`) to inline, and goes on
//! at that header in the new code.
//!
//! A body compiled with cold call sites also polls at its native-call
//! entry, as x86-64's does (`tierup::ENTRY_POLL`): a function that only
//! compiled callers call never leaves at a back-edge for its own loop, and
//! a recursive one (`fib`) has none — compiled before its calls of itself
//! had a callee, it never inlined one ([`JitProto::a64_entry_poll`]).

use super::JitProto;
use crate::nbvm::Op;
use alloc::vec::Vec;

/// How many back-edge polls of a loop with cold call sites come between
/// two checks of them.
const CHECK_EVERY: u8 = 8;

/// A body's recompilation state (in its `a64_generic::Sites`).
pub(crate) struct TierUp {
    /// How many recompilations produced the body.
    pub(crate) generation: u8,
    /// Polls left until the next check.
    countdown: core::cell::Cell<u8>,
    /// The body's loops: (header, last pc) of each backward branch's span,
    /// one per header (its widest), by header.
    extents: Vec<(usize, usize)>,
    /// The call sites cold when the body was compiled: (body pc, index of
    /// its site in `Sites::calls`), by pc.
    cold: Vec<(usize, usize)>,
    /// The function the body is (`JitProto::note_function`; `u32::MAX`
    /// until noted), which never inlines itself.
    func: core::cell::Cell<u32>,
    /// The native-call entry's recompilation poll's countdown, which the
    /// entry counts down (in place: the body's sites never move) when the
    /// body was compiled with cold call sites (`tierup::ENTRY_POLL`), and
    /// the poll's state ([`JitProto::a64_entry_poll`]).
    entry_word: core::cell::Cell<u64>,
    entry_seen: core::cell::Cell<u32>,
    entry_round: core::cell::Cell<u8>,
}

impl TierUp {
    /// The state of a fresh body of `ops`: its loops, no cold site yet.
    pub(crate) fn for_ops(ops: &[Op]) -> Self {
        let mut extents: Vec<(usize, usize)> = Vec::new();
        for (pc, op) in ops.iter().enumerate() {
            if let Op::Jump { target } | Op::JumpIfFalse { target, .. } = *op
                && target <= pc
            {
                match extents.iter_mut().find(|e| e.0 == target) {
                    Some(e) => e.1 = e.1.max(pc),
                    None => extents.push((target, pc)),
                }
            }
        }
        extents.sort_unstable();
        Self {
            generation: 0,
            countdown: core::cell::Cell::new(1),
            extents,
            cold: Vec::new(),
            func: core::cell::Cell::new(u32::MAX),
            entry_word: core::cell::Cell::new(super::global_persist::ENTRY_FIRST),
            entry_seen: core::cell::Cell::new(0),
            entry_round: core::cell::Cell::new(0),
        }
    }

    /// The address of the native-call entry poll's countdown word.
    pub(crate) fn entry_word_addr(&self) -> u64 {
        self.entry_word.as_ptr() as u64
    }
}

/// [`TierUp`]'s native-call entry poll's waits (as x86-64's
/// `tierup::ENTRY_ROUNDS`, `ENTRY_SETTLE`): how many times they double
/// while no cold site took a callee, and how long the check that those
/// that did are still as many waits.
const ENTRY_ROUNDS: u8 = 10;
const ENTRY_SETTLE: u64 = 8;

/// The code size up to which a body whose cold call sites all took callees
/// no inliner could use (a recursive function's calls of itself) is
/// recompiled anyway, as x86-64's `tierup::ENTRY_RECOMPILE_SMALL`: its
/// recompilation has no cold sites, so no entry poll, and may inline the
/// function into itself (one level).
const ENTRY_RECOMPILE_SMALL: usize = 16 * 1024;

impl JitProto {
    /// [`JitProto::generation`] of an aarch64 body (`0` for any other).
    pub(crate) fn a64_generation(&self) -> u8 {
        self.a64.as_ref().map_or(0, |s| s.tier.generation)
    }

    /// [`JitProto::note_function`] of an aarch64 body.
    pub(crate) fn a64_note_function(&self, id: usize) {
        if let Some(s) = self.a64.as_ref() {
            s.tier.func.set(u32::try_from(id).unwrap_or(u32::MAX));
        }
    }

    /// [`JitProto::set_generation`] of an aarch64 body.
    pub(crate) fn a64_set_generation(&mut self, generation: u8) {
        if let Some(s) = self.a64.as_mut() {
            s.tier.generation = generation;
        }
    }

    /// [`JitProto::note_cold_calls`] of an aarch64 body: of the call sites
    /// (by the function's own pc) that had no callee feedback when it was
    /// compiled, those whose op the body makes by a native call sequence
    /// over a site of its own (`a64_generic::call_op`).
    pub(crate) fn a64_note_cold_calls(&mut self, own_pcs: &[usize]) {
        let body: Vec<usize> = own_pcs.iter().map(|&pc| self.body_pc(pc)).collect();
        let Some(ops) = self.bytecode.as_deref() else {
            return;
        };
        // (Each call op's index among them: its site's in `Sites::calls`.)
        let mut index = alloc::vec![usize::MAX; ops.len()];
        let mut k = 0;
        for (pc, op) in ops.iter().enumerate() {
            if super::a64_generic::call_op(op) {
                index[pc] = k;
                k += 1;
            }
        }
        let mut cold: Vec<(usize, usize)> = body
            .into_iter()
            .filter_map(|pc| Some((pc, *index.get(pc).filter(|&&i| i != usize::MAX)?)))
            .collect();
        cold.sort_unstable();
        cold.dedup();
        if let Some(s) = self.a64.as_mut() {
            s.tier.cold = cold;
        }
    }

    /// [`JitProto::entry_poll_addr`] of an aarch64 body (`0` for any
    /// other).
    pub(crate) fn a64_entry_poll_addr(&self) -> u64 {
        self.a64.as_ref().map_or(0, |s| s.tier.entry_word_addr())
    }

    /// [`JitProto::entry_poll`] of an aarch64 body, as x86-64's: whether
    /// function `own`'s body should be recompiled now (for its later
    /// calls), its native-call entry's countdown run out. Yes once the cold
    /// call sites that took a callee an inliner could use (`inlinable`, not
    /// the function itself) are some, and as many as at the previous poll;
    /// once every cold site took callees, none usable, a small body is
    /// recompiled once more all the same (and polls no more). While none
    /// has, each poll waits twice as long as the one before. All while the
    /// recompilation budget lasts.
    pub(crate) fn a64_entry_poll(&self, own: u32, inlinable: &dyn Fn(u64) -> bool) -> bool {
        let Some(s) = self.a64.as_deref() else {
            return false;
        };
        let t = &s.tier;
        if t.generation >= super::tierup::MAX_GENERATION {
            t.entry_word.set(u64::MAX);
            return false;
        }
        let (mut learned, mut open) = (0u32, 0u32);
        for &(_, site) in &t.cold {
            let Some(c) = s.calls.get(site) else {
                continue;
            };
            // SAFETY: the body that writes this site is suspended in its
            // entry poll's call, and no other borrow of it is live.
            #[allow(unsafe_code)]
            let c = unsafe { &*c.get() };
            let keys = || {
                c.targets
                    .iter()
                    .map(|t| t.key)
                    .filter(|&k| k != super::call_seq::CallSite::EMPTY)
            };
            let n = keys().count();
            if n == 0 {
                open += 1;
            } else if n <= crate::ic::CalleeHint::POLY_MAX
                && keys().all(|k| (k & 0xffff_ffff) as u32 != own && inlinable(k))
            {
                learned += 1;
            }
        }
        if learned > 0 && learned == t.entry_seen.get() {
            t.entry_word.set(u64::MAX);
            return true;
        }
        if learned == 0 && open == 0 {
            t.entry_word.set(u64::MAX);
            return self.code_len() <= ENTRY_RECOMPILE_SMALL;
        }
        t.entry_seen.set(learned);
        let first = super::global_persist::ENTRY_FIRST;
        let next = if learned > 0 {
            first * ENTRY_SETTLE
        } else {
            let round = t.entry_round.get().saturating_add(1).min(ENTRY_ROUNDS);
            t.entry_round.set(round);
            first << round
        };
        t.entry_word.set(next);
        false
    }

    /// [`JitProto::wants_recompile`] of an aarch64 body (see the module
    /// docs): whether a cold call site of the loop at header `header`
    /// settled on one callee, `inlinable` by its key and not the function's
    /// own.
    pub(crate) fn a64_wants_recompile(
        &self,
        header: usize,
        inlinable: &dyn Fn(u64) -> bool,
    ) -> bool {
        let Some(s) = self.a64.as_deref() else {
            return false;
        };
        let t = &s.tier;
        if t.generation >= super::tierup::MAX_GENERATION || t.cold.is_empty() {
            return false;
        }
        let Ok(i) = t.extents.binary_search_by_key(&header, |e| e.0) else {
            return false;
        };
        let (head, end) = t.extents[i];
        if !t.cold.iter().any(|&(pc, _)| (head..=end).contains(&pc)) {
            return false;
        }
        let left = t.countdown.get().saturating_sub(1);
        if left > 0 {
            t.countdown.set(left);
            return false;
        }
        t.countdown.set(CHECK_EVERY);
        let own = t.func.get();
        t.cold.iter().any(|&(pc, site)| {
            (head..=end).contains(&pc)
                && s.calls.get(site).is_some_and(|c| {
                    // SAFETY: the body that writes this site is suspended in
                    // the back-edge poll's call, and no other borrow of it
                    // is live.
                    #[allow(unsafe_code)]
                    let c = unsafe { &*c.get() };
                    let mut keys = c
                        .targets
                        .iter()
                        .map(|t| t.key)
                        .filter(|&k| k != super::call_seq::CallSite::EMPTY);
                    keys.next().is_some_and(|k| {
                        keys.next().is_none() && (k & 0xffff_ffff) as u32 != own && inlinable(k)
                    })
                })
        })
    }
}
