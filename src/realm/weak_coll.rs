//! Weak collections on the collector's side: `WeakMap` / `WeakSet` as
//! **ephemeron tables**, and what `WeakRef` and `FinalizationRegistry` build
//! on them.
//!
//! - **Ephemerons.** A weak collection (`Cell::Collection` with `is_weak`)
//!   traces none of its entries (`Trace::trace_each`): an entry's value is
//!   alive only while its key is, which the realm's collections decide in the
//!   marking's ephemeron fixpoint ([`EphemeronScan`]), and an entry whose key
//!   died is dropped before the sweep ([`WeakState::prune_find`],
//!   [`WeakState::prune_apply`]). Every weak collection is listed in
//!   [`WeakState`] (when it turns weak, when a snapshot restores one, when a
//!   subclass instance takes over its cell), and a collection drops the dead
//!   ones from the list.
//! - **Minor collections.** An old weak collection outside the remembered
//!   set holds only old keys and values (the write barrier, checked by the
//!   verification), none of which a minor collection can free or need mark;
//!   so a minor collection scans only the weak collections listed since the
//!   last collection (the young ones) and the remembered old ones — of one
//!   only appended to, only the entries appended (`Heap::remembered_from`) —
//!   with every old key presumed alive. Its cost is that of what changed, not
//!   of every weak entry alive.
//! - **`WeakRef`** keeps its target in a one-entry `WeakSet` (its
//!   `[[WeakRefTarget]]` slot, a *weak box*): empty once the target died.
//!   Creating one and a `deref()` that finds the target add it to the
//!   **kept** list ([`WeakState::kept_alive`], `AddToKeptObjects`), a root
//!   until the collecting event loop starts its next job
//!   (`ClearKeptObjects`).
//! - **`FinalizationRegistry`**: its `[[Cells]]` are a (strong) `Map` from a
//!   weak box holding the target to `[held value, token box | undefined]`:
//!   the held value is held strongly (while the registry lives), the target
//!   and token weakly. Each target box is listed with its registry
//!   ([`WeakState`]'s `fin_boxes`); a collection that empties one notes it,
//!   and afterwards ([`Realm::collect_finalizations`]) its cell is taken out
//!   and the cleanup queued ([`WeakState::fin_pending`], rooted), which the
//!   event loop runs as a job of its own.

use super::Realm;
use crate::cell::Cell;
use crate::gc::LiveSet;
use crate::heap::{Handle, Heap};
use crate::nanbox::NanBox;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// The realm's weak-collection bookkeeping (see the module docs).
#[derive(Default, Clone)]
pub(crate) struct WeakState {
    /// Every weak collection (raw handles; may list one twice, or a handle
    /// whose cell is no longer weak: filtered when used, pruned by every
    /// full collection).
    colls: Vec<u64>,
    /// How many of `colls`' first entries were listed before the last
    /// collection (so name old objects, which a minor collection cannot
    /// free).
    colls_old: usize,
    /// Each `FinalizationRegistry` target box → its registry (raw handles).
    fin_boxes: BTreeMap<u64, u64>,
    /// The `fin_boxes` keys added since the last collection (the only ones
    /// a minor collection can find dead).
    fin_boxes_fresh: Vec<u64>,
    /// The target boxes the last collection emptied, with their registry.
    emptied: Vec<(Handle, Handle)>,
    /// `[[KeptAlive]]`: the `WeakRef` targets kept until the current job
    /// ends. A root of every collection.
    kept_alive: Vec<NanBox>,
    /// How many of `kept_alive`'s first entries were kept before the last
    /// collection (so name old objects).
    kept_old: usize,
    /// The cleanups owed: `(registry, held value)`, rooted until the event
    /// loop runs them. (Each was queued after a collection, of values it
    /// found alive: old ones.)
    fin_pending: alloc::collections::VecDeque<(Handle, NanBox)>,
}

impl WeakState {
    /// The handles [`WeakState`] keeps alive: the kept list and the owed
    /// cleanups. For a `minor` collection, only what may be young: the
    /// targets kept since the last collection (the owed cleanups hold old
    /// objects only).
    pub(crate) fn roots(&self, out: &mut Vec<Handle>, minor: bool) {
        let from = if minor { self.kept_old } else { 0 };
        for v in self.kept_alive.get(from..).unwrap_or(&[]) {
            if let Some(raw) = v.as_handle() {
                out.push(Handle::from_raw(raw));
            }
        }
        if minor {
            return;
        }
        for (reg, held) in &self.fin_pending {
            out.push(*reg);
            if let Some(raw) = held.as_handle() {
                out.push(Handle::from_raw(raw));
            }
        }
    }

    /// Forwards every handle through a compaction's `forward`. (Compaction
    /// keeps ages: young survivors stay young, so the next minor collection
    /// considers everything listed.)
    pub(crate) fn relocate(&mut self, forward: &dyn Fn(Handle) -> Handle) {
        let fwd_raw = |raw: u64| forward(Handle::from_raw(raw)).to_raw();
        for raw in &mut self.colls {
            *raw = fwd_raw(*raw);
        }
        self.colls_old = 0;
        self.kept_old = 0;
        self.fin_boxes = core::mem::take(&mut self.fin_boxes)
            .into_iter()
            .map(|(b, r)| (fwd_raw(b), fwd_raw(r)))
            .collect();
        self.fin_boxes_fresh = self.fin_boxes.keys().copied().collect();
        for (b, r) in &mut self.emptied {
            *b = forward(*b);
            *r = forward(*r);
        }
        let fwd = |v: &mut NanBox| {
            if let Some(raw) = v.as_handle() {
                *v = NanBox::handle(forward(Handle::from_raw(raw)).to_raw());
            }
        };
        self.kept_alive.iter_mut().for_each(fwd);
        for (reg, held) in &mut self.fin_pending {
            *reg = forward(*reg);
            fwd(held);
        }
    }

    /// The weak collections a full collection scans: every one listed that
    /// is still weak, whole.
    pub(crate) fn scan_full(&self, heap: &Heap<Cell>) -> EphemeronScan {
        EphemeronScan::new(
            self.colls
                .iter()
                .map(|&raw| Handle::from_raw(raw))
                .filter(|&h| is_weak_coll(heap, h))
                .map(|h| (h, 0))
                .collect(),
        )
    }

    /// The weak collections a minor collection scans (see the module docs):
    /// the young ones whole, the remembered old ones from where they may have
    /// changed.
    pub(crate) fn scan_minor(&self, heap: &Heap<Cell>) -> EphemeronScan {
        let mut colls: Vec<(Handle, usize)> = Vec::new();
        for &raw in self.colls.get(self.colls_old..).unwrap_or(&[]) {
            let h = Handle::from_raw(raw);
            if heap.is_young(h) && is_weak_coll(heap, h) {
                colls.push((h, 0));
            }
        }
        for h in heap.remembered_roots() {
            if is_weak_coll(heap, h) {
                colls.push((h, heap.remembered_from_handle(h)));
            }
        }
        colls.sort_unstable();
        colls.dedup_by_key(|(h, _)| *h);
        EphemeronScan::new(colls)
    }

    /// After the marking, before the sweep: drops from the lists every weak
    /// collection and target box that died, and returns, for each live
    /// collection `scan` visited, the keys `live` does not hold, for
    /// [`prune_apply`](Self::prune_apply) to drop (the liveness view may
    /// borrow the heap). Notes every target box that loses its target.
    /// `full`: a full collection (whose unmarked objects all die; a minor
    /// one frees young objects only).
    pub(crate) fn prune_find(
        &mut self,
        heap: &Heap<Cell>,
        scan: &EphemeronScan,
        live: &dyn LiveSet,
        full: bool,
    ) -> Vec<(Handle, Vec<u64>)> {
        let mut dead: Vec<(Handle, Vec<u64>)> = Vec::new();
        for &(c, from) in &scan.colls {
            if !live.contains(&c) {
                continue;
            }
            if let Some(Cell::Collection { entries, .. }) = heap.peek(c) {
                let mut keys: Vec<u64> = entries
                    .get(from..)
                    .unwrap_or(&[])
                    .iter()
                    .filter_map(|(k, _)| k.as_handle())
                    .filter(|&raw| !live.contains(&Handle::from_raw(raw)))
                    .collect();
                if keys.is_empty() {
                    continue;
                }
                if let Some(&reg) = self.fin_boxes.get(&c.to_raw()) {
                    let reg = Handle::from_raw(reg);
                    if live.contains(&reg) {
                        self.emptied.push((c, reg));
                    }
                }
                keys.sort_unstable();
                dead.push((c, keys));
            }
        }
        let alive = |raw: &u64| live.contains(&Handle::from_raw(*raw));
        if full {
            self.colls.retain(alive);
            self.colls.sort_unstable();
            self.colls.dedup();
            self.colls
                .retain(|&raw| is_weak_coll(heap, Handle::from_raw(raw)));
            self.fin_boxes.retain(|b, _| alive(b));
        } else {
            // Only what was listed since the last collection can be young.
            let mut i = self.colls_old.min(self.colls.len());
            while i < self.colls.len() {
                if alive(&self.colls[i]) {
                    i += 1;
                } else {
                    self.colls.swap_remove(i);
                }
            }
            for b in &self.fin_boxes_fresh {
                if !alive(b) {
                    self.fin_boxes.remove(b);
                }
            }
        }
        self.fin_boxes_fresh.clear();
        // (Every survivor is old once this collection is over.)
        self.colls_old = self.colls.len();
        self.kept_old = self.kept_alive.len();
        dead
    }

    /// Drops the entries [`prune_find`](Self::prune_find) found dead.
    pub(crate) fn prune_apply(heap: &mut Heap<Cell>, dead: Vec<(Handle, Vec<u64>)>) {
        for (c, keys) in dead {
            // (Removing entries stores no reference: no barrier needed.)
            if let Some(Cell::Collection {
                entries,
                live,
                index,
                epoch,
                ..
            }) = heap.get_mut_precise(c)
            {
                // A weak collection has no iterators, so its entries (and
                // tombstones) can be compacted outright.
                entries.retain(|(k, _)| {
                    !k.is_hole()
                        && k.as_handle()
                            .is_none_or(|raw| keys.binary_search(&raw).is_err())
                });
                *live = u32::try_from(entries.len()).unwrap_or(u32::MAX);
                *index = None;
                *epoch = epoch.wrapping_add(1);
            }
        }
    }
}

/// Whether `h` is a weak collection now.
fn is_weak_coll(heap: &Heap<Cell>, h: Handle) -> bool {
    matches!(heap.peek(h), Some(Cell::Collection { is_weak: true, .. }))
}

/// One collection's walk of the weak collections in the ephemeron fixpoint:
/// each time [`expand`](Self::expand) runs, every collection it lists that
/// is alive by now contributes its entries (once), and every pending entry
/// whose key is alive by now has its value marked (once).
pub(crate) struct EphemeronScan {
    /// Each collection, with the position its entries are scanned from.
    colls: Vec<(Handle, usize)>,
    seen: Vec<bool>,
    /// `(key, value)` of the entries whose key is not alive yet.
    pending: Vec<(Handle, Handle)>,
}

impl EphemeronScan {
    fn new(colls: Vec<(Handle, usize)>) -> Self {
        let seen = alloc::vec![false; colls.len()];
        Self {
            colls,
            seen,
            pending: Vec::new(),
        }
    }

    /// The ephemeron step: pushes into `extra` the value of every entry of a
    /// live collection whose key `live` holds (never a key).
    pub(crate) fn expand(
        &mut self,
        heap: &Heap<Cell>,
        live: &dyn LiveSet,
        extra: &mut Vec<Handle>,
    ) {
        for (&(c, from), seen) in self.colls.iter().zip(self.seen.iter_mut()) {
            if *seen || !live.contains(&c) {
                continue;
            }
            *seen = true;
            if let Some(Cell::Collection {
                is_set: false,
                entries,
                ..
            }) = heap.peek(c)
            {
                for (k, v) in entries.get(from..).unwrap_or(&[]) {
                    if let (Some(k), Some(v)) = (k.as_handle(), v.as_handle()) {
                        self.pending
                            .push((Handle::from_raw(k), Handle::from_raw(v)));
                    }
                }
            }
        }
        self.pending.retain(|(k, v)| {
            if live.contains(k) {
                extra.push(*v);
                false
            } else {
                true
            }
        });
    }
}

impl Realm {
    /// Lists the weak collection `h` (see [`WeakState`]).
    pub(crate) fn note_weak_coll(&mut self, h: Handle) {
        self.weak.colls.push(h.to_raw());
    }

    /// `AddToKeptObjects(v)`.
    pub(crate) fn keep_during_job(&mut self, v: NanBox) {
        if v.as_handle().is_some() {
            self.weak.kept_alive.push(v);
        }
    }

    /// `ClearKeptObjects()`: the current job is over.
    pub(crate) fn clear_kept_objects(&mut self) {
        self.weak.kept_alive.clear();
        self.weak.kept_old = 0;
    }

    /// A one-entry `WeakSet` holding `v` (a `WeakRef`'s target, a
    /// finalization cell's target or token).
    pub(crate) fn new_weak_box(&mut self, v: NanBox) -> Handle {
        let b = self.new_collection(true);
        self.set_collection_weak(b);
        self.collection_set(b, v, v);
        b
    }

    /// What the weak box `b` still holds (`None` once it died, or for any
    /// other cell).
    pub(crate) fn weak_box_value(&self, b: Handle) -> Option<NanBox> {
        match self.heap.get(b) {
            Some(Cell::Collection {
                is_weak: true,
                entries,
                ..
            }) => entries.iter().find(|(k, _)| !k.is_hole()).map(|e| e.0),
            _ => None,
        }
    }

    /// `FinalizationRegistry.prototype.register`'s new cell, in the
    /// registry `reg`'s cells `cells` (see the module docs).
    pub(crate) fn finalization_register(
        &mut self,
        reg: Handle,
        cells: Handle,
        target: NanBox,
        held: NanBox,
        token: NanBox,
    ) {
        let target_box = self.new_weak_box(target);
        let token = match token.as_handle() {
            Some(_) => NanBox::handle(self.new_weak_box(token).to_raw()),
            None => token,
        };
        let record = self.new_array(alloc::vec![held, token]);
        self.collection_set(
            cells,
            NanBox::handle(target_box.to_raw()),
            NanBox::handle(record.to_raw()),
        );
        self.weak
            .fin_boxes
            .insert(target_box.to_raw(), reg.to_raw());
        self.weak.fin_boxes_fresh.push(target_box.to_raw());
    }

    /// `FinalizationRegistry.prototype.unregister`: drops from `cells` every
    /// cell whose token box still holds a token `same` matches; whether any.
    pub(crate) fn finalization_unregister(
        &mut self,
        cells: Handle,
        same: &dyn Fn(&Self, NanBox) -> bool,
    ) -> bool {
        let entries = self.collection_entries(cells).unwrap_or_default();
        let mut removed = false;
        for (target_box, record) in entries {
            let token = record
                .as_handle()
                .and_then(|r| self.array_elements(Handle::from_raw(r)))
                .and_then(|e| e.get(1).copied())
                .and_then(|b| b.as_handle())
                .and_then(|b| self.weak_box_value(Handle::from_raw(b)));
            if token.is_some_and(|t| same(self, t)) {
                self.collection_delete(cells, target_box);
                if let Some(raw) = target_box.as_handle() {
                    self.weak.fin_boxes.remove(&raw);
                }
                removed = true;
            }
        }
        removed
    }

    /// After a collection: takes out the cell of every target box it
    /// emptied and queues its cleanup (see the module docs).
    pub(crate) fn collect_finalizations(&mut self) {
        if self.weak.emptied.is_empty() {
            return;
        }
        for (target_box, reg) in core::mem::take(&mut self.weak.emptied) {
            self.weak.fin_boxes.remove(&target_box.to_raw());
            let Some(cells) = self
                .get_property(reg, crate::nbexec::FINREG_CELLS)
                .and_then(|c| c.as_handle())
                .map(Handle::from_raw)
            else {
                continue;
            };
            let key = NanBox::handle(target_box.to_raw());
            let Some(record) = self.collection_get(cells, key) else {
                continue;
            };
            self.collection_delete(cells, key);
            let held = record
                .as_handle()
                .and_then(|r| self.array_elements(Handle::from_raw(r)))
                .and_then(|e| e.first().copied())
                .unwrap_or(NanBox::undefined());
            self.weak.fin_pending.push_back((reg, held));
        }
    }

    /// After a snapshot restore: when `reg` is a `FinalizationRegistry`,
    /// lists the target box of each of its cells with it, as
    /// [`finalization_register`](Self::finalization_register) does for a
    /// cell registered here — the registry and its cells are heap objects a
    /// snapshot carries, but this list is not — so a collection that empties
    /// one queues its cleanup. A box already empty (its target died before
    /// the capture, its cleanup not yet queued there) has its cleanup queued
    /// now.
    pub(crate) fn relist_finalization_cells(&mut self, reg: Handle) {
        let Some(cells) = self
            .get_property(reg, crate::nbexec::FINREG_CELLS)
            .and_then(|c| c.as_handle())
            .map(Handle::from_raw)
        else {
            return;
        };
        for (target_box, _) in self.collection_entries(cells).unwrap_or_default() {
            let Some(b) = target_box.as_handle().map(Handle::from_raw) else {
                continue;
            };
            if !is_weak_coll(&self.heap, b) {
                continue;
            }
            self.weak.fin_boxes.insert(b.to_raw(), reg.to_raw());
            self.weak.fin_boxes_fresh.push(b.to_raw());
            if self.weak_box_value(b).is_none() {
                self.weak.emptied.push((b, reg));
            }
        }
        self.collect_finalizations();
    }

    /// Takes the first owed finalization cleanup (for the event loop to
    /// run): `(registry, held value)`.
    pub(crate) fn pop_finalization(&mut self) -> Option<(Handle, NanBox)> {
        self.weak.fin_pending.pop_front()
    }

    /// Whether any finalization cleanup is owed.
    pub(crate) fn finalizations_pending(&self) -> bool {
        !self.weak.fin_pending.is_empty()
    }

    /// `KATAAN_GC_VERIFY`'s extra edges for the generational check: a weak
    /// collection's entries (which `trace_each` does not report), so an old
    /// one outside the remembered set holding a young key or value is
    /// reported (a minor collection would not scan it).
    pub(crate) fn weak_verify_edges(cell: &Cell, out: &mut Vec<Handle>) {
        crate::gc::Trace::trace_weak(cell, |h| out.push(h));
    }
}
