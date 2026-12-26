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
        }
    }
}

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
