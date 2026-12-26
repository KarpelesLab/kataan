//! Raw cell access for heap snapshots ([`crate::snapshot`]).
//!
//! A snapshot has to see — and on restore, rebuild — state that the ordinary
//! property machinery deliberately hides: a cell's exact kind, its own-property
//! record (inline, or the auxiliary object of a non-object cell) with every
//! attribute bit, a collection's tombstoned entry list and iterator epoch, a
//! bound native's target. These accessors expose exactly that, and nothing the
//! rest of the engine should be calling.

use super::Realm;
use crate::cell::{Cell, VmFrame};
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::object::Object;
use alloc::vec::Vec;

/// The kind of a heap cell, as a snapshot classifies it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapKind {
    Object,
    Str,
    Array,
    Box,
    Bytes,
    TypedArray,
    VmFunction,
    Env,
    Native,
    HostFn,
    BoundNative,
    Promise,
    Date,
    TemporalData,
    RegExp,
    Collection,
    Symbol,
    BigInt,
    Frame,
    Proxy,
}

impl SnapKind {
    /// A short, user-facing name for an error message.
    pub(crate) fn name(self) -> &'static str {
        match self {
            SnapKind::Object => "object",
            SnapKind::Str => "string",
            SnapKind::Array => "array",
            SnapKind::Box => "binding cell",
            SnapKind::Bytes => "byte store",
            SnapKind::TypedArray => "typed array",
            SnapKind::VmFunction => "closure",
            SnapKind::Env => "dynamic-scope environment (direct eval / with)",
            SnapKind::Native => "built-in function",
            SnapKind::HostFn => "host (embedder-registered) function",
            SnapKind::BoundNative => "bound built-in function",
            SnapKind::Promise => "promise",
            SnapKind::Date => "date",
            SnapKind::TemporalData => "Temporal internal record",
            SnapKind::RegExp => "regexp",
            SnapKind::Collection => "collection",
            SnapKind::Symbol => "symbol",
            SnapKind::BigInt => "bigint",
            SnapKind::Frame => "suspended frame",
            SnapKind::Proxy => "proxy",
        }
    }
}

/// A collection's raw state: `(is_set, is_weak, entries with tombstones,
/// live iterators, epoch)`.
pub(crate) type CollRaw = (bool, bool, Vec<(NanBox, NanBox)>, u32, u32);

impl Realm {
    /// The kind of the cell at `h` (`None` for a stale handle).
    pub(crate) fn snap_kind(&self, h: Handle) -> Option<SnapKind> {
        Some(match self.heap.get(h)? {
            Cell::Object(_) => SnapKind::Object,
            Cell::Str(_) => SnapKind::Str,
            Cell::Array(_) => SnapKind::Array,
            Cell::Box(_) => SnapKind::Box,
            Cell::Bytes(_) => SnapKind::Bytes,
            Cell::TypedArray { .. } => SnapKind::TypedArray,
            Cell::VmFunction { .. } => SnapKind::VmFunction,
            Cell::Env(_) => SnapKind::Env,
            Cell::Native(_) => SnapKind::Native,
            Cell::HostFn(_) => SnapKind::HostFn,
            Cell::BoundNative { .. } => SnapKind::BoundNative,
            Cell::Promise(_) => SnapKind::Promise,
            Cell::Date(_) => SnapKind::Date,
            Cell::TemporalData(_) => SnapKind::TemporalData,
            Cell::RegExp { .. } => SnapKind::RegExp,
            Cell::Collection { .. } => SnapKind::Collection,
            Cell::Symbol { .. } => SnapKind::Symbol,
            Cell::BigInt(_) => SnapKind::BigInt,
            Cell::Frame(_) => SnapKind::Frame,
            Cell::Proxy { .. } => SnapKind::Proxy,
        })
    }

    /// The own-property record of `h` as stored: an ordinary object's inline
    /// part, or a non-object cell's auxiliary object (`None` when it has none).
    /// A VM closure that still owes its `prototype` must be materialized first
    /// ([`snap_materialize`](Self::snap_materialize)).
    pub(crate) fn snap_props(&self, h: Handle) -> Option<&Object> {
        match self.heap.get(h)? {
            Cell::Object(o) => Some(o),
            _ => {
                let aux = self.aux_props.get(&h.to_raw())?;
                self.heap.get(*aux).and_then(Cell::as_object)
            }
        }
    }

    /// Makes any owed lazy state of `h` real before it is captured (a VM
    /// closure's deferred `prototype`).
    pub(crate) fn snap_materialize(&mut self, h: Handle) {
        self.materialize_fn_proto(h);
    }

    /// Whether an embedder attached opaque native state to `h` (which no
    /// snapshot can carry).
    pub(crate) fn snap_has_host_state(&self, h: Handle) -> bool {
        self.host_native_state.contains_key(&h.to_raw())
    }

    /// The object cell that holds `h`'s own properties for a restore to write
    /// into: `h` itself for an ordinary object, else its auxiliary object
    /// (made now). `None` for a cell that cannot carry properties.
    pub(crate) fn snap_props_target(&mut self, h: Handle) -> Option<Handle> {
        if matches!(self.heap.get(h)?, Cell::Object(_)) {
            return Some(h);
        }
        if !self.aux_eligible(h) {
            return None;
        }
        Some(self.aux_object(h))
    }

    /// Writes own data property `key` of the object cell `t` (from
    /// [`snap_props_target`](Self::snap_props_target)) with its attribute
    /// bits, bypassing every `[[Set]]` check (the restore rebuilds state, it
    /// does not perform assignments).
    pub(crate) fn snap_put_data(
        &mut self,
        t: Handle,
        key: &str,
        value: NanBox,
        hidden: bool,
        readonly: bool,
        nonconfig: bool,
    ) {
        let threshold = self.limits.object_dictionary_threshold;
        if let Some(o) = self.heap.get_mut(t).and_then(Cell::as_object_mut) {
            o.maybe_convert_to_dict(key, threshold);
            o.set(key, value);
            if hidden {
                o.set_hidden(key);
            }
            if readonly {
                o.set_readonly(key);
            }
            if nonconfig {
                o.set_non_configurable(key);
            }
        }
        self.write_barrier(t, value);
    }

    /// Writes own accessor property `key` of the object cell `t`, as
    /// [`snap_put_data`](Self::snap_put_data) does a data property.
    pub(crate) fn snap_put_accessor(
        &mut self,
        t: Handle,
        key: &str,
        getter: NanBox,
        setter: NanBox,
        hidden: bool,
        nonconfig: bool,
    ) {
        self.define_accessor(t, key, getter, setter);
        if let Some(o) = self.heap.get_mut(t).and_then(Cell::as_object_mut) {
            if hidden {
                o.set_hidden(key);
            }
            if nonconfig {
                o.set_non_configurable(key);
            }
        }
    }

    /// An array's raw elements (holes included) and its logical `length`
    /// when that exceeds the dense store.
    pub(crate) fn snap_array(&self, h: Handle) -> Option<(Vec<NanBox>, Option<usize>)> {
        let elems = self.heap.get(h)?.as_array()?.to_vec();
        let len = self.array_length(h).unwrap_or(elems.len());
        let sparse = (len > elems.len()).then_some(len);
        Some((elems, sparse))
    }

    /// A collection's raw state, tombstones included (so a live iterator's
    /// index cursor stays meaningful).
    pub(crate) fn snap_collection(&self, h: Handle) -> Option<CollRaw> {
        match self.heap.get(h)? {
            Cell::Collection {
                is_set,
                is_weak,
                entries,
                iters,
                epoch,
                ..
            } => Some((*is_set, *is_weak, entries.clone(), *iters, *epoch)),
            _ => None,
        }
    }

    /// Refills the collection `h` from a snapshot's raw state.
    pub(crate) fn snap_fill_collection(
        &mut self,
        h: Handle,
        weak: bool,
        new_entries: Vec<(NanBox, NanBox)>,
        new_iters: u32,
        new_epoch: u32,
    ) {
        let vals: Vec<NanBox> = new_entries.iter().flat_map(|(k, v)| [*k, *v]).collect();
        if let Some(Cell::Collection {
            is_weak,
            entries,
            live,
            iters,
            epoch,
            remaps,
            index,
            ..
        }) = self.heap.get_mut(h)
        {
            *is_weak = weak;
            *live = new_entries.iter().filter(|(k, _)| !k.is_hole()).count() as u32;
            *entries = new_entries;
            *iters = new_iters;
            *epoch = new_epoch;
            *remaps = None;
            *index = None;
        }
        for v in vals {
            self.write_barrier(h, v);
        }
        if weak {
            self.note_weak_coll(h);
        }
    }

    /// Rebinds the target of the bound native `h`.
    pub(crate) fn snap_set_bound_target(&mut self, h: Handle, new_target: Handle) {
        let code = self
            .bound_entry_at(h)
            .map_or(0, |(id, _)| self.bound_entry_of(id, new_target));
        if let Some(Cell::BoundNative { target, entry, .. }) = self.heap.get_mut(h) {
            *target = new_target;
            *entry = code;
        }
        self.write_barrier(h, NanBox::handle(new_target.to_raw()));
    }

    /// Whether the byte store at `h` is a `SharedArrayBuffer`'s data block.
    pub(crate) fn snap_bytes_shared(&self, h: Handle) -> bool {
        matches!(
            self.heap.get(h),
            Some(Cell::Bytes(
                crate::cell::ByteStore::Shared(_) | crate::cell::ByteStore::SharedFixed(..)
            ))
        )
    }

    /// The capacity a growable `SharedArrayBuffer`'s block at `h` reserved,
    /// when above its length (`None` for any other store).
    pub(crate) fn snap_shared_reserve(&self, h: Handle) -> Option<usize> {
        match self.heap.get(h) {
            Some(Cell::Bytes(crate::cell::ByteStore::Shared(b))) => {
                Some(b.capacity()).filter(|&c| c > b.len().next_multiple_of(8))
            }
            _ => None,
        }
    }

    /// A shared data block holding `data` (a restored `SharedArrayBuffer`),
    /// reserving `reserve` bytes when that is more (a growable one, which
    /// can then grow to its maximum; when the reservation fails, only
    /// `data`'s length).
    pub(crate) fn snap_new_shared_bytes(&mut self, data: &[u8], reserve: usize) -> Handle {
        let h = if reserve > data.len() {
            self.try_new_shared_bytes(data.len(), reserve)
        } else {
            None
        }
        .unwrap_or_else(|| self.new_shared_bytes(data.len()));
        if let Some(mut b) = self.bytes_at_mut(h) {
            b.write(0, data);
        }
        h
    }

    /// The suspended frame at `h`.
    pub(crate) fn snap_frame(&self, h: Handle) -> Option<&VmFrame> {
        self.vm_frame(h)
    }

    /// Stores a restored frame's values into the frame cell `h` (allocated
    /// empty in the restore's first pass).
    pub(crate) fn snap_fill_frame(&mut self, h: Handle, frame: VmFrame) {
        let vals: Vec<NanBox> = frame
            .regs
            .iter()
            .copied()
            .chain([
                frame.aux,
                frame.resume_fns.0,
                frame.resume_fns.1,
                frame.callee,
            ])
            .collect();
        if let Some(f) = self.vm_frame_mut(h) {
            *f = frame;
        }
        for v in vals {
            self.write_barrier(h, v);
        }
    }

    /// A barrier for values stored into `h` behind the realm's back (a
    /// promise's reactions written through `promise_state_mut`).
    pub(crate) fn snap_stored(&mut self, h: Handle, vals: &[NanBox]) {
        for v in vals {
            self.write_barrier(h, *v);
        }
    }

    /// The number of VM function ids this realm knows (its function table's
    /// length, as registered for `name`/`length`).
    pub(crate) fn snap_fn_count(&self) -> usize {
        self.vm_fn_meta.len()
    }
}
