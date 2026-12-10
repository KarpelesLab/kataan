//! **Realm templates**: the heap half of making a realm by copying a
//! pristine one (`ROADMAP.md` §5.1, see `Interp::create_realm_env`).
//!
//! A [`CellTemplate`] is what a realm's build allocated (the heap's
//! allocation mark lists it) plus the side-table entries keyed by those
//! cells. [`Realm::clone_cell_template`] copies it into fresh cells of the
//! same heap: every mutable cell is copied with [`Cell::try_clone`] and its
//! handles forwarded as a compaction's [`Relocate`] does (a handle outside
//! the template keeps its identity: a shared shape's prototype, a
//! well-known symbol, an object the build borrowed from the main realm),
//! and each side-table entry is copied under the forwarded key. The
//! immutable cells (strings, symbols, big integers) are shared: their
//! identity cannot be observed, and a symbol's must not change.
//!
//! The template's cells stay as they were built: nothing hands them out
//! (their only holders are the template itself and the clones' shared
//! immutable cells), and the interpreter roots them for as long as it keeps
//! the template.

use super::Realm;
use crate::cell::Cell;
use crate::gc::Relocate;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// A built realm's cells and their side-table entries (see the module
/// docs). Side-table keys are positions in [`CellTemplate::cells`].
pub(crate) struct CellTemplate {
    /// The cells each clone copies, in allocation order.
    cells: Vec<Handle>,
    /// The immutable cells clones share.
    shared: Vec<Handle>,
    /// The smallest slot index of `cells` and `shared`.
    lo: u32,
    /// For slot index `lo + i`: `1 +` its position in `cells`, or
    /// [`SHARED`] `|` `1 +` its position in `shared`; `0` for none.
    pos: Vec<u32>,
    /// The positions of the function cells (what `Realm::functions_since`
    /// lists of a build).
    fns: Vec<u32>,
    /// `aux_props` entries: (key position, auxiliary object).
    aux: Vec<(u32, Handle)>,
    /// `native_protos` entries.
    native_protos: Vec<(u32, Handle)>,
    /// `callable_null_protos` members.
    callable_null: Vec<u32>,
    /// `frozen_arrays`, `sealed_arrays`, `non_extensible_arrays` and
    /// `nonwritable_array_lengths` members.
    array_flags: [Vec<u32>; 4],
    /// `sparse_array_lengths` entries.
    sparse: Vec<(u32, super::SparseLen)>,
    /// `native_class_tags` entries.
    class_tags: Vec<(u32, u32)>,
    /// `fn_source` entries.
    fn_source: Vec<(u32, Rc<str>)>,
}

/// [`CellTemplate::pos`]'s mark of a shared cell.
const SHARED: u32 = 1 << 31;

impl CellTemplate {
    /// The position in `cells` of the template cell `h`, if it is one.
    #[inline]
    fn position(&self, h: Handle) -> Option<usize> {
        let i = h.index().checked_sub(self.lo)? as usize;
        let p = *self.pos.get(i)?;
        if p & SHARED != 0 {
            return None;
        }
        let p = p.checked_sub(1)? as usize;
        (self.cells[p] == h).then_some(p)
    }

    /// Whether `h` is one of the template's shared cells.
    #[inline]
    fn is_shared(&self, h: Handle) -> bool {
        let Some(i) = h.index().checked_sub(self.lo) else {
            return false;
        };
        match self.pos.get(i as usize) {
            Some(&p) if p & SHARED != 0 => self.shared[((p & !SHARED) - 1) as usize] == h,
            _ => false,
        }
    }

    /// The clone's counterpart of `h` (its own copy for a template cell,
    /// `h` itself otherwise), given the clone's cells `new`.
    #[inline]
    pub(crate) fn forward(&self, new: &[Handle], h: Handle) -> Handle {
        self.position(h).map_or(h, |p| new[p])
    }

    /// [`forward`](Self::forward) of a value.
    pub(crate) fn forward_value(&self, new: &[Handle], v: NanBox) -> NanBox {
        match v.as_handle() {
            Some(raw) => NanBox::handle(self.forward(new, Handle::from_raw(raw)).to_raw()),
            None => v,
        }
    }

    /// The function cells of a clone whose cells are `new` (raw handles).
    pub(crate) fn functions<'a>(&'a self, new: &'a [Handle]) -> impl Iterator<Item = u64> + 'a {
        self.fns.iter().map(|&p| new[p as usize].to_raw())
    }

    /// Every cell the template holds: roots while it is kept.
    pub(crate) fn roots(&self) -> impl Iterator<Item = Handle> + '_ {
        self.cells.iter().chain(self.shared.iter()).copied()
    }

    /// Whether `h` is one of the template's cells (copied or shared).
    #[cfg(test)]
    pub(crate) fn holds(&self, h: Handle) -> bool {
        self.position(h).is_some() || self.is_shared(h)
    }

    /// Whether `h` is one of the template's copied cells.
    #[cfg(test)]
    pub(crate) fn copies(&self, h: Handle) -> bool {
        self.position(h).is_some()
    }
}

/// A cell kind a clone shares instead of copying: immutable, with no
/// observable identity of its own (a symbol's is its id, which a copy would
/// duplicate).
fn shared_kind(c: &Cell) -> bool {
    matches!(c, Cell::Str(_) | Cell::Symbol { .. } | Cell::BigInt(_))
}

/// A cell kind a clone copies: what a realm's build makes. Anything else
/// (closures, whose prototypes are keyed by function id; collections and
/// typed arrays, which carry realm records or buffers; environments; host
/// state) refuses the template.
fn copied_kind(c: &Cell) -> bool {
    matches!(
        c,
        Cell::Object(_)
            | Cell::Array(_)
            | Cell::Native(_)
            | Cell::BoundNative { .. }
            | Cell::Box(_)
            | Cell::Date(_)
            | Cell::RegExp { .. }
            | Cell::TemporalData(_)
    )
}

impl Realm {
    /// The template of what the heap allocated since `mark` (a realm's build
    /// just finished), with the side-table entries keyed by it; `None` when
    /// a sweep since `mark` no longer tells the build's cells apart, or the
    /// build made something a clone could not copy faithfully (see
    /// [`copied_kind`]), or keyed a side table no clone copies.
    pub(crate) fn cell_template_since(&self, mark: crate::heap::AllocMark) -> Option<CellTemplate> {
        let mut cells = Vec::new();
        let mut shared = Vec::new();
        let mut ok = true;
        let known = self.heap.for_each_live_since(mark, |h, c| {
            if shared_kind(c) {
                shared.push(h);
            } else if copied_kind(c) && c.try_clone().is_some() {
                cells.push(h);
            } else {
                ok = false;
            }
        });
        if !known || !ok || cells.is_empty() || self.incremental.is_some() {
            return None;
        }
        let all = || cells.iter().chain(shared.iter()).map(|h| h.index());
        let lo = all().min()?;
        let hi = all().max()?;
        let mut pos = alloc::vec![0u32; (hi - lo) as usize + 1];
        for (i, h) in cells.iter().enumerate() {
            pos[(h.index() - lo) as usize] =
                u32::try_from(i + 1).ok().filter(|p| p & SHARED == 0)?;
        }
        for (i, h) in shared.iter().enumerate() {
            pos[(h.index() - lo) as usize] =
                SHARED | u32::try_from(i + 1).ok().filter(|p| p & SHARED == 0)?;
        }
        let mut t = CellTemplate {
            cells,
            shared,
            lo,
            pos,
            fns: Vec::new(),
            aux: Vec::new(),
            native_protos: Vec::new(),
            callable_null: Vec::new(),
            array_flags: Default::default(),
            sparse: Vec::new(),
            class_tags: Vec::new(),
            fn_source: Vec::new(),
        };
        // A side-table key among the shared cells has no copy to move to.
        let shared_key = |raw: u64| t.is_shared(Handle::from_raw(raw));
        let at = |raw: u64| -> Option<u32> {
            t.position(Handle::from_raw(raw))
                .and_then(|p| u32::try_from(p).ok())
        };
        let mut refuse = false;
        let mut keyed = |raw: u64| -> Option<u32> {
            if shared_key(raw) {
                refuse = true;
            }
            at(raw)
        };
        let aux: Vec<(u32, Handle)> = self
            .aux_props
            .iter()
            .filter_map(|(k, v)| Some((keyed(*k)?, *v)))
            .collect();
        let native_protos: Vec<(u32, Handle)> = self
            .native_protos
            .iter()
            .filter_map(|(k, v)| Some((keyed(*k)?, *v)))
            .collect();
        let callable_null: Vec<u32> = self
            .callable_null_protos
            .iter()
            .filter_map(|k| keyed(*k))
            .collect();
        let array_flags = [
            &self.frozen_arrays,
            &self.sealed_arrays,
            &self.non_extensible_arrays,
            &self.nonwritable_array_lengths,
        ]
        .map(|set| set.iter().filter_map(|k| keyed(*k)).collect::<Vec<u32>>());
        let sparse: Vec<(u32, super::SparseLen)> = self
            .sparse_array_lengths
            .iter()
            .filter_map(|(k, v)| Some((keyed(*k)?, *v)))
            .collect();
        let class_tags: Vec<(u32, u32)> = self
            .native_class_tags
            .iter()
            .filter_map(|(k, v)| Some((keyed(*k)?, *v)))
            .collect();
        let fn_source: Vec<(u32, Rc<str>)> = self
            .fn_source
            .iter()
            .filter_map(|(k, v)| Some((keyed(*k)?, Rc::clone(v))))
            .collect();
        // The tables no clone copies must hold nothing of the build's.
        let in_build = |raw: u64| at(raw).is_some() || shared_key(raw);
        let uncopied = self.length_tracking_views.iter().any(|k| in_build(*k))
            || self.host_exotic.iter().any(|k| in_build(*k))
            || self.host_native_state.keys().any(|k| in_build(*k))
            || self.owed_fn_protos.iter().any(|k| in_build(*k))
            || self.typed_len_protos.iter().any(|h| in_build(h.to_raw()))
            || self.private_classes.keys().any(|k| in_build(*k))
            || self
                .fn_protos
                .values()
                .chain(self.fn_ctor.values())
                .any(|h| in_build(h.to_raw()));
        if refuse || uncopied {
            return None;
        }
        t.fns = t
            .cells
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                matches!(
                    self.heap.get(**h),
                    Some(Cell::Native(_) | Cell::BoundNative { .. })
                )
            })
            .filter_map(|(i, _)| u32::try_from(i).ok())
            .collect();
        t.aux = aux;
        t.native_protos = native_protos;
        t.callable_null = callable_null;
        t.array_flags = array_flags;
        t.sparse = sparse;
        t.class_tags = class_tags;
        t.fn_source = fn_source;
        Some(t)
    }

    /// A copy of the template `t` in fresh cells (see the module docs): the
    /// new cells, in the order of the template's, or `None` when a cell no
    /// longer copies (the cells it made then are garbage).
    pub(crate) fn clone_cell_template(&mut self, t: &CellTemplate) -> Option<Vec<Handle>> {
        if self.incremental.is_some() {
            return None;
        }
        self.reserve_for_intrinsics(t.cells.len(), t.aux.len());
        let mut new = Vec::with_capacity(t.cells.len());
        for &h in &t.cells {
            let c = self.heap.get(h)?.try_clone()?;
            new.push(self.heap.alloc(c));
        }
        // The copies are young and the template's cells never change, so
        // forwarding in place needs no write barrier.
        let fwd = |h: Handle| t.forward(&new, h);
        for &h in &new {
            if let Some(c) = self.heap.get_mut(h) {
                c.relocate(&fwd);
            }
        }
        for &(k, v) in &t.aux {
            let key = new[k as usize].to_raw();
            self.aux_props.insert(key, t.forward(&new, v));
        }
        for &(k, v) in &t.native_protos {
            let key = new[k as usize].to_raw();
            self.native_protos.insert(key, t.forward(&new, v));
            self.gc_side_log.push(key);
        }
        for &k in &t.callable_null {
            let key = new[k as usize].to_raw();
            self.callable_null_protos.insert(key);
            self.gc_side_log.push(key);
        }
        for (set, keys) in [
            &mut self.frozen_arrays,
            &mut self.sealed_arrays,
            &mut self.non_extensible_arrays,
            &mut self.nonwritable_array_lengths,
        ]
        .into_iter()
        .zip(&t.array_flags)
        {
            for &k in keys {
                let key = new[k as usize].to_raw();
                set.insert(key);
                self.gc_side_log.push(key);
            }
        }
        for &(k, v) in &t.sparse {
            let key = new[k as usize].to_raw();
            self.sparse_array_lengths.insert(key, v);
            self.gc_side_log.push(key);
        }
        for &(k, v) in &t.class_tags {
            let key = new[k as usize].to_raw();
            self.native_class_tags.insert(key, v);
            self.gc_side_log.push(key);
        }
        for (k, v) in &t.fn_source {
            let key = new[*k as usize].to_raw();
            self.fn_source.insert(key, Rc::clone(v));
            self.gc_side_log.push(key);
        }
        Some(new)
    }

    /// Whether every one of `hs` is old (has survived a collection).
    pub(crate) fn all_old(&self, hs: impl Iterator<Item = Handle>) -> bool {
        hs.into_iter()
            .all(|h| self.heap.age(h).is_some_and(|a| a >= crate::gc::OLD_AGE))
    }

    /// Calls `f` with each side-table entry's key and the handle it maps to
    /// (`aux_props`, `native_protos`): the edges outside the cells.
    #[cfg(test)]
    pub(crate) fn for_each_side_edge(&self, mut f: impl FnMut(Handle, Handle)) {
        for (k, v) in self.aux_props.iter().chain(self.native_protos.iter()) {
            f(Handle::from_raw(*k), *v);
        }
    }

    /// Calls `f` with every live cell and each handle it holds (an edge).
    /// For checks that walk the whole heap (the template's tests).
    #[cfg(test)]
    pub(crate) fn for_each_edge(&self, mut f: impl FnMut(Handle, Handle)) {
        use crate::gc::Trace;
        for h in self.heap.live_handles() {
            if let Some(c) = self.heap.peek(h) {
                c.trace(&mut |to| f(h, to));
            }
        }
    }
}
