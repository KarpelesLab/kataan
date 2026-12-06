//! Store lifetime: free-slot bookkeeping, reachability and reclamation.
//!
//! The store never moves an entity: an address stays valid for as long as
//! the entity lives, so a host can keep addresses in its own objects. What a
//! host does instead is tell the store which entities it still holds (its
//! *roots*); [`Store::reach`] then marks everything reachable from them
//! through the store's own edges, and [`Store::sweep`] frees the rest — the
//! slot goes on a free list and is reused by a later allocation, so the
//! store's vectors stay as large as the peak number of live entities, and
//! every freed memory, table and segment gives its storage back at once.
//!
//! The edges (the spec's store has no others):
//!
//! * a module instance holds each of its functions, tables, memories,
//!   globals, element and data segments (imported ones included);
//! * a wasm function holds its defining instance;
//! * a `funcref` held by a table, a global or an element segment holds that
//!   function, an `exnref` its exception;
//! * an exception holds its tag and the references in its payload.
//!
//! Marking is incremental ([`Reach`] keeps a work list), so a host whose own
//! liveness depends on the store's — a garbage collector tracing JS wrappers
//! that hold store addresses, while the store holds JS values as host
//! functions and `externref`s — can interleave the two to a fixpoint.

use super::exec::{FuncInst, InstData, Store};
use super::{Extern, Module, NULL_REF, ValType};
use alloc::vec::Vec;
use core::ops::Deref;

/// Free-slot bookkeeping for one kind of store entity.
#[derive(Debug, Default, Clone)]
pub(crate) struct Slots {
    /// Free slot indices, reused last-freed first.
    free: Vec<u32>,
    /// Per slot: whether it is free.
    dead: Vec<bool>,
}

impl Slots {
    /// Whether slot `i` is free.
    pub(crate) fn is_free(&self, i: usize) -> bool {
        self.dead.get(i).copied().unwrap_or(false)
    }

    fn release(&mut self, i: usize) {
        if let Some(d) = self.dead.get_mut(i)
            && !*d
        {
            *d = true;
            self.free.push(i as u32);
        }
    }

    fn live(&self) -> usize {
        self.dead.len() - self.free.len()
    }
}

/// The [`Slots`] of every entity vector of a store.
#[derive(Debug, Default, Clone)]
pub(crate) struct StoreSlots {
    pub(crate) insts: Slots,
    pub(crate) funcs: Slots,
    pub(crate) tables: Slots,
    pub(crate) mems: Slots,
    pub(crate) globals: Slots,
    pub(crate) elems: Slots,
    pub(crate) datas: Slots,
    pub(crate) tags: Slots,
    pub(crate) exns: Slots,
    pub(crate) gc_objs: Slots,
}

/// Puts `x` in a free slot of `v` (or a new one at the end); returns its index.
pub(crate) fn place<T>(v: &mut Vec<T>, s: &mut Slots, x: T) -> u32 {
    if let Some(i) = s.free.pop() {
        s.dead[i as usize] = false;
        v[i as usize] = x;
        i
    } else {
        v.push(x);
        s.dead.push(false);
        (v.len() - 1) as u32
    }
}

/// Something marking reached for the first time, reported to the host so it
/// can trace what it attached to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reached {
    /// A function, table, memory or global (whatever host object wraps it
    /// is alive too, if the host wants identity to survive).
    Entity(Extern),
    /// A host function, by its host id.
    HostFunc(u32),
    /// An `externref` token held by a table, global, element segment or
    /// exception payload.
    ExternRef(u64),
    /// An exception (whatever host object wraps it is alive too).
    Exn(u32),
    /// A GC object (struct or array), by store address.
    Obj(u32),
}

/// Kinds of a work-list item.
#[derive(Debug, Clone, Copy)]
enum Item {
    Inst(u32),
    Func(u32),
    Table(u32),
    Mem(u32),
    Global(u32),
    Elem(u32),
    Data(u32),
    Tag(u32),
    Exn(u32),
    Obj(u32),
}

/// An in-progress (incremental) reachability marking of a store; see
/// [`Store::reach`].
#[derive(Debug, Default, Clone)]
pub struct Reach {
    insts: Vec<bool>,
    funcs: Vec<bool>,
    tables: Vec<bool>,
    mems: Vec<bool>,
    globals: Vec<bool>,
    elems: Vec<bool>,
    datas: Vec<bool>,
    tags: Vec<bool>,
    exns: Vec<bool>,
    objs: Vec<bool>,
    work: Vec<Item>,
}

/// Sets bit `i` of `v`; whether it was clear (out-of-range indices are never
/// newly set).
fn set(v: &mut [bool], i: u32) -> bool {
    match v.get_mut(i as usize) {
        Some(b) if !*b => {
            *b = true;
            true
        }
        _ => false,
    }
}

impl Reach {
    /// Whether entity `e` has been marked.
    #[must_use]
    pub fn contains(&self, e: Extern) -> bool {
        let (v, i) = match e {
            Extern::Func(i) => (&self.funcs, i),
            Extern::Table(i) => (&self.tables, i),
            Extern::Memory(i) => (&self.mems, i),
            Extern::Global(i) => (&self.globals, i),
            Extern::Tag(i) => (&self.tags, i),
        };
        v.get(i as usize).copied().unwrap_or(false)
    }

    /// Whether GC object `a` has been marked.
    #[must_use]
    pub fn contains_obj(&self, a: u32) -> bool {
        self.objs.get(a as usize).copied().unwrap_or(false)
    }

    /// Whether exception `exn` has been marked.
    #[must_use]
    pub fn contains_exn(&self, exn: u32) -> bool {
        self.exns.get(exn as usize).copied().unwrap_or(false)
    }
}

/// Live-entity counts of a store (what [`Store::stats`] reports).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StoreStats {
    /// Live module instances.
    pub instances: usize,
    /// Live functions (wasm and host).
    pub funcs: usize,
    /// Live tables.
    pub tables: usize,
    /// Live memories.
    pub memories: usize,
    /// Live globals.
    pub globals: usize,
    /// Live tags.
    pub tags: usize,
    /// Live exceptions.
    pub exceptions: usize,
    /// Live GC objects (structs and arrays).
    pub objects: usize,
    /// Bytes of linear memory the store itself holds (memories a host holds
    /// — see [`Store::set_memory_external`] — are not counted).
    pub memory_bytes: usize,
    /// Allocated slots across all entity vectors, live or free.
    pub slots: usize,
}

impl<M: Deref<Target = Module>> Store<M> {
    /// Starts a reachability marking (no roots yet).
    #[must_use]
    pub fn reach(&self) -> Reach {
        Reach {
            insts: alloc::vec![false; self.instances.len()],
            funcs: alloc::vec![false; self.funcs.len()],
            tables: alloc::vec![false; self.tables.len()],
            mems: alloc::vec![false; self.mems.len()],
            globals: alloc::vec![false; self.globals.len()],
            elems: alloc::vec![false; self.elems.len()],
            datas: alloc::vec![false; self.datas.len()],
            tags: alloc::vec![false; self.tags.len()],
            exns: alloc::vec![false; self.exns.len()],
            objs: alloc::vec![false; self.gc_objs.len()],
            work: Vec::new(),
        }
    }

    /// Adds `root` to marking `r` and marks everything newly reachable from
    /// it, reporting each newly marked function/table/memory/global, host
    /// function and held `externref` to `found`.
    pub fn reach_from(&self, r: &mut Reach, root: Extern, found: &mut dyn FnMut(Reached)) {
        let item = match root {
            Extern::Func(a) => Item::Func(a),
            Extern::Table(a) => Item::Table(a),
            Extern::Memory(a) => Item::Mem(a),
            Extern::Global(a) => Item::Global(a),
            Extern::Tag(a) => Item::Tag(a),
        };
        self.mark_item(r, item, found);
        while let Some(it) = r.work.pop() {
            self.scan(r, it, found);
        }
    }

    /// [`reach_from`](Self::reach_from) an exception.
    pub fn reach_from_exn(&self, r: &mut Reach, exn: u32, found: &mut dyn FnMut(Reached)) {
        self.mark_item(r, Item::Exn(exn), found);
        while let Some(it) = r.work.pop() {
            self.scan(r, it, found);
        }
    }

    /// [`reach_from`](Self::reach_from) a GC object.
    pub fn reach_from_obj(&self, r: &mut Reach, a: u32, found: &mut dyn FnMut(Reached)) {
        self.mark_item(r, Item::Obj(a), found);
        while let Some(it) = r.work.pop() {
            self.scan(r, it, found);
        }
    }

    /// Marks one item (pushing it for scanning when it is new).
    fn mark_item(&self, r: &mut Reach, it: Item, found: &mut dyn FnMut(Reached)) {
        let new = match it {
            Item::Inst(a) => set(&mut r.insts, a),
            Item::Func(a) => set(&mut r.funcs, a),
            Item::Table(a) => set(&mut r.tables, a),
            Item::Mem(a) => set(&mut r.mems, a),
            Item::Global(a) => set(&mut r.globals, a),
            Item::Elem(a) => set(&mut r.elems, a),
            Item::Data(a) => set(&mut r.datas, a),
            Item::Tag(a) => set(&mut r.tags, a),
            Item::Exn(a) => set(&mut r.exns, a),
            Item::Obj(a) => set(&mut r.objs, a),
        };
        if !new {
            return;
        }
        match it {
            Item::Func(a) => found(Reached::Entity(Extern::Func(a))),
            Item::Table(a) => found(Reached::Entity(Extern::Table(a))),
            Item::Mem(a) => found(Reached::Entity(Extern::Memory(a))),
            Item::Global(a) => found(Reached::Entity(Extern::Global(a))),
            Item::Tag(a) => found(Reached::Entity(Extern::Tag(a))),
            Item::Exn(a) => found(Reached::Exn(a)),
            Item::Obj(a) => found(Reached::Obj(a)),
            _ => {}
        }
        r.work.push(it);
    }

    /// Follows the edges out of one marked item.
    fn scan(&self, r: &mut Reach, it: Item, found: &mut dyn FnMut(Reached)) {
        // The references in a run of slots of reference type `ty`.
        let refs = |r: &mut Reach, ty: ValType, slots: &[u64], found: &mut dyn FnMut(Reached)| {
            let ValType::Ref(rt) = ty else { return };
            for &s in slots.iter().filter(|s| **s != NULL_REF) {
                match rt.heap.family() {
                    super::Family::Func => self.mark_item(r, Item::Func(s as u32), found),
                    super::Family::Exn => self.mark_item(r, Item::Exn(s as u32), found),
                    super::Family::Extern | super::Family::Any => {
                        if let Some(tok) = super::exec::extern_token(s, ty) {
                            found(Reached::ExternRef(tok));
                        } else if s & super::anyref::TAG == super::anyref::OBJ {
                            self.mark_item(r, Item::Obj(s as u32), found);
                        }
                    }
                }
            }
        };
        match it {
            Item::Inst(a) => {
                let Some(d) = self.instances.get(a as usize) else {
                    return;
                };
                let InstData {
                    funcs,
                    tables,
                    mems,
                    globals,
                    elems,
                    datas,
                    tags,
                    type_ids: _,
                } = d;
                for &x in tags {
                    self.mark_item(r, Item::Tag(x), found);
                }
                for &x in funcs {
                    self.mark_item(r, Item::Func(x), found);
                }
                for &x in tables {
                    self.mark_item(r, Item::Table(x), found);
                }
                for &x in mems {
                    self.mark_item(r, Item::Mem(x), found);
                }
                for &x in globals {
                    self.mark_item(r, Item::Global(x), found);
                }
                for &x in elems {
                    self.mark_item(r, Item::Elem(x), found);
                }
                for &x in datas {
                    self.mark_item(r, Item::Data(x), found);
                }
            }
            Item::Func(a) => match self.funcs.get(a as usize) {
                Some(FuncInst::Wasm { inst, .. }) => self.mark_item(r, Item::Inst(*inst), found),
                Some(FuncInst::Host { id, .. }) => found(Reached::HostFunc(*id)),
                None => {}
            },
            Item::Table(a) => {
                if let Some(t) = self.tables.get(a as usize) {
                    refs(r, t.ty, &t.elems, found);
                }
            }
            Item::Global(a) => {
                if let Some(g) = self.globals.get(a as usize) {
                    refs(r, g.ty.ty, &[g.val as u64], found);
                }
            }
            Item::Elem(a) => {
                if let Some(e) = self.elems.get(a as usize) {
                    refs(r, e.ty, &e.items, found);
                }
            }
            Item::Exn(a) => {
                let Some(e) = self.exns.get(a as usize) else {
                    return;
                };
                self.mark_item(r, Item::Tag(e.tag), found);
                if let Some(t) = self.tags.get(e.tag as usize) {
                    let mut at = 0;
                    for ty in &t.ty.params {
                        if let Some(s) = e.payload.get(at) {
                            refs(r, *ty, core::slice::from_ref(s), found);
                        }
                        at += ty.width();
                    }
                }
            }
            Item::Obj(a) => {
                let Some(o) = self.gc_objs.get(a as usize) else {
                    return;
                };
                match self.types.defs.get(o.ty as usize).map(|d| &d.comp) {
                    Some(super::CompType::Struct(fs)) => {
                        let mut at = 0;
                        for f in fs {
                            if let super::StorageType::Val(t) = f.storage {
                                if let Some(s) = o.data.get(at) {
                                    refs(r, t, core::slice::from_ref(s), found);
                                }
                                at += t.width();
                            } else {
                                at += 1;
                            }
                        }
                    }
                    Some(super::CompType::Array(f)) => {
                        if let super::StorageType::Val(t) = f.storage
                            && t.is_ref()
                        {
                            refs(r, t, &o.data, found);
                        }
                    }
                    _ => {}
                }
            }
            Item::Mem(_) | Item::Data(_) | Item::Tag(_) => {}
        }
    }

    /// Frees every entity marking `r` did not reach: its storage is dropped
    /// at once and its slot reused by later allocations. `freed_host` is
    /// told the host id of every freed host function. Entities allocated
    /// after `r` was started are kept. Returns how many entities were freed.
    ///
    /// Only sound while no call is executing (an activation's frames and
    /// operand stack hold addresses the marking did not see).
    pub fn sweep(&mut self, r: &Reach, freed_host: &mut dyn FnMut(u32)) -> usize {
        let mut n = 0;
        let dead = |marks: &[bool], slots: &Slots, i: usize| {
            marks.get(i).is_some_and(|m| !*m) && !slots.is_free(i)
        };
        for i in 0..self.instances.len() {
            if dead(&r.insts, &self.slots.insts, i) {
                self.instances[i] = InstData::default();
                self.modules[i] = None;
                self.slots.insts.release(i);
                n += 1;
            }
        }
        for i in 0..self.funcs.len() {
            if dead(&r.funcs, &self.slots.funcs, i) {
                if let FuncInst::Host { id, .. } = self.funcs[i] {
                    freed_host(id);
                }
                self.funcs[i] = FuncInst::Host {
                    id: u32::MAX,
                    ty: super::FuncType::default(),
                    type_id: u32::MAX,
                };
                self.slots.funcs.release(i);
                n += 1;
            }
        }
        for i in 0..self.tables.len() {
            if dead(&r.tables, &self.slots.tables, i) {
                self.tables[i].elems = Vec::new();
                self.slots.tables.release(i);
                n += 1;
            }
        }
        for i in 0..self.mems.len() {
            if dead(&r.mems, &self.slots.mems, i) {
                self.mems[i].data = Vec::new();
                self.mems[i].shared = None;
                self.mems[i].external = false;
                self.slots.mems.release(i);
                n += 1;
            }
        }
        for i in 0..self.globals.len() {
            if dead(&r.globals, &self.slots.globals, i) {
                let g = &mut self.globals[i];
                g.val = if g.ty.ty.is_ref() {
                    u128::from(NULL_REF)
                } else {
                    0
                };
                self.slots.globals.release(i);
                n += 1;
            }
        }
        for i in 0..self.elems.len() {
            if dead(&r.elems, &self.slots.elems, i) {
                self.elems[i].items = Vec::new();
                self.slots.elems.release(i);
                n += 1;
            }
        }
        for i in 0..self.datas.len() {
            if dead(&r.datas, &self.slots.datas, i) {
                self.datas[i] = Vec::new();
                self.slots.datas.release(i);
                n += 1;
            }
        }
        for i in 0..self.tags.len() {
            if dead(&r.tags, &self.slots.tags, i) {
                self.tags[i].ty = super::FuncType::default();
                self.slots.tags.release(i);
                n += 1;
            }
        }
        for i in 0..self.exns.len() {
            if dead(&r.exns, &self.slots.exns, i) {
                self.exns[i].payload = Vec::new();
                self.slots.exns.release(i);
                n += 1;
            }
        }
        for i in 0..self.gc_objs.len() {
            if dead(&r.objs, &self.slots.gc_objs, i) {
                self.gc_objs[i].data = Vec::new();
                self.slots.gc_objs.release(i);
                n += 1;
            }
        }
        n
    }

    /// Takes a slot for a module instance being built (filled in once its
    /// entities exist; a failed instantiation leaves it moduleless, to be
    /// swept).
    pub(crate) fn reserve_instance(&mut self) -> u32 {
        let i = place(
            &mut self.instances,
            &mut self.slots.insts,
            InstData::default(),
        );
        if i as usize == self.modules.len() {
            self.modules.push(None);
        } else {
            self.modules[i as usize] = None;
        }
        i
    }

    /// Live-entity counts and the bytes of memory the store holds.
    #[must_use]
    pub fn stats(&self) -> StoreStats {
        let s = &self.slots;
        StoreStats {
            instances: s.insts.live(),
            funcs: s.funcs.live(),
            tables: s.tables.live(),
            memories: s.mems.live(),
            globals: s.globals.live(),
            tags: s.tags.live(),
            exceptions: s.exns.live(),
            objects: s.gc_objs.live(),
            memory_bytes: self.mems.iter().map(super::exec::MemInst::len).sum(),
            slots: self.instances.len()
                + self.funcs.len()
                + self.tables.len()
                + self.mems.len()
                + self.globals.len()
                + self.elems.len()
                + self.datas.len()
                + self.tags.len()
                + self.exns.len()
                + self.gc_objs.len(),
        }
    }

    /// Marks memory `addr` as held by the host (`true`) or by the store.
    /// While the host holds it, the memory's bytes are not in the store:
    /// before running code of an instance that uses it (or instantiating a
    /// module that imports it) the interpreter calls the host with
    /// [`HOST_MEMORY_FAULT`](super::HOST_MEMORY_FAULT), and the host must
    /// put the bytes back ([`memory_mut`](Self::memory_mut)) and clear the
    /// mark. So a host can keep any number of memories outside the store and
    /// pay only for the ones a call actually touches.
    pub fn set_memory_external(&mut self, addr: u32, external: bool) {
        if let Some(m) = self.mems.get_mut(addr as usize) {
            m.external = external;
        }
    }

    /// Whether the host holds memory `addr` (see
    /// [`set_memory_external`](Self::set_memory_external)).
    #[must_use]
    pub fn memory_is_external(&self, addr: u32) -> bool {
        self.mems.get(addr as usize).is_some_and(|m| m.external)
    }
}
