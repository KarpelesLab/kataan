//! The interpreter's heap-snapshot entry points (`ROADMAP.md` §2.3):
//! [`Interp::snapshot`] / [`Interp::restore_snapshot`], and the intrinsic
//! table that lets a snapshot name built-ins by path instead of copying them.
//!
//! The table is derived from a **pristine** interpreter: every object, function
//! and symbol reachable from its global object (and the realm's intrinsic roots
//! and the lazily-built iterator / generator prototypes) by own properties,
//! accessor functions and prototype links gets the first (breadth-first) path
//! that reaches it. A capture resolves those paths in its own realm — a handle
//! found there, of the same cell kind, is a built-in — and a restore resolves
//! them in the target. User-made globals never enter the table (a pristine
//! interpreter has none), so they are captured by value.

use super::Interp;
use crate::heap::Handle;
use crate::nanbox::NanBox;
use crate::realm::Realm;
use crate::realm::snap_access::SnapKind;
use crate::snapshot::{
    CaptureCtx, FnInfo, PathSeg, RestoreHost, SnapError, capture_with, realm_roots, resolve_path,
};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

/// The built-in iterator prototypes made on first use (`builtin_iterator_proto`).
const ITER_TAGS: [&str; 5] = [
    "Array Iterator",
    "String Iterator",
    "Map Iterator",
    "Set Iterator",
    "RegExp String Iterator",
];

/// One intrinsic: its path and its cell kind in a pristine realm.
type IntrinsicEntry = (Vec<PathSeg>, SnapKind);

/// Whether a cell of kind `k` can be a built-in referenced by path (strings
/// and bigints are values; engine-internal cells are never built-ins).
fn path_worthy(k: SnapKind) -> bool {
    !matches!(
        k,
        SnapKind::Str
            | SnapKind::BigInt
            | SnapKind::Box
            | SnapKind::Bytes
            | SnapKind::Frame
            | SnapKind::Env
            | SnapKind::TemporalData
    )
}

impl Interp {
    /// Makes the intrinsics a fresh interpreter builds only on first use, so
    /// every interpreter names the same set (capture, restore and the
    /// pristine table all call this first).
    pub(crate) fn ensure_lazy_intrinsics(&mut self) {
        let _ = self.generator_function_prototype();
        let _ = self.async_function_prototype();
        let _ = self.async_generator_function_prototype();
        let _ = self.array_buffer_proto();
        for tag in ITER_TAGS {
            let _ = self.builtin_iterator_proto(tag);
        }
        self.realm.materialize_owed_fn_protos();
    }

    /// The named roots intrinsic paths start from.
    fn intrinsic_roots(&self) -> Vec<(String, Handle)> {
        let mut roots = Vec::new();
        if let Some(g) = self.global_object() {
            roots.push((String::from("global"), g));
        }
        roots.extend(realm_roots(&self.realm));
        for (tag, h) in &self.builtin_iter_protos {
            roots.push((alloc::format!("iter:{tag}"), *h));
        }
        roots
    }

    /// Every intrinsic of this (pristine) interpreter, breadth-first.
    fn walk_intrinsics(&self) -> Vec<IntrinsicEntry> {
        let realm = &self.realm;
        let mut seen: BTreeSet<Handle> = BTreeSet::new();
        let mut out: Vec<IntrinsicEntry> = Vec::new();
        let mut queue: VecDeque<(Handle, usize)> = VecDeque::new();
        let mut visit = |h: Handle,
                         path: Vec<PathSeg>,
                         out: &mut Vec<IntrinsicEntry>,
                         queue: &mut VecDeque<(Handle, usize)>| {
            let Some(k) = realm.snap_kind(h) else { return };
            if !path_worthy(k) || !seen.insert(h) {
                return;
            }
            queue.push_back((h, out.len()));
            out.push((path, k));
        };
        for (name, h) in self.intrinsic_roots() {
            visit(h, alloc::vec![PathSeg::Root(name)], &mut out, &mut queue);
        }
        while let Some((h, idx)) = queue.pop_front() {
            let base = out[idx].0.clone();
            let mut edges: Vec<(PathSeg, Handle)> = Vec::new();
            if let Some(o) = realm.snap_props(h) {
                for k in o.all_keys() {
                    if let Some((g, s)) = o.accessor(k) {
                        if let Some(g) = g.as_handle() {
                            edges.push((PathSeg::Getter(String::from(k)), Handle::from_raw(g)));
                        }
                        if let Some(s) = s.as_handle() {
                            edges.push((PathSeg::Setter(String::from(k)), Handle::from_raw(s)));
                        }
                    } else if let Some(v) = o.get(k).and_then(NanBox::as_handle) {
                        edges.push((PathSeg::Key(String::from(k)), Handle::from_raw(v)));
                    }
                }
            }
            if let Some(p) = realm.object_proto(h) {
                edges.push((PathSeg::Proto, p));
            }
            for (seg, t) in edges {
                let mut p = base.clone();
                p.push(seg);
                visit(t, p, &mut out, &mut queue);
            }
        }
        out
    }

    /// The intrinsic table of a pristine interpreter of this build (computed
    /// once per process where `std` is available).
    fn pristine_intrinsics() -> alloc::rc::Rc<Vec<IntrinsicEntry>> {
        fn compute() -> Vec<IntrinsicEntry> {
            let mut p = Interp::new();
            p.ensure_lazy_intrinsics();
            p.walk_intrinsics()
        }
        #[cfg(feature = "std")]
        {
            std::thread_local! {
                static TABLE: alloc::rc::Rc<Vec<IntrinsicEntry>> =
                    alloc::rc::Rc::new(compute());
            }
            TABLE.with(alloc::rc::Rc::clone)
        }
        #[cfg(not(feature = "std"))]
        {
            alloc::rc::Rc::new(compute())
        }
    }

    /// The capture context of this interpreter: its built-ins by path, and its
    /// `Symbol.for` registry.
    pub fn snapshot_ctx(&mut self) -> CaptureCtx {
        self.ensure_lazy_intrinsics();
        let table = Self::pristine_intrinsics();
        let roots = self.intrinsic_roots();
        let root = |n: &str| roots.iter().find(|(name, _)| name == n).map(|(_, h)| *h);
        let mut ctx = CaptureCtx::default();
        for (path, kind) in table.iter() {
            if let Some(h) = resolve_path(&self.realm, path, &root)
                && self.realm.snap_kind(h) == Some(*kind)
            {
                ctx.intrinsics.entry(h).or_insert_with(|| path.clone());
            }
        }
        for (key, v) in &self.symbol_registry {
            if let Some(h) = v.as_handle() {
                ctx.registered.insert(Handle::from_raw(h), key.clone());
            }
        }
        ctx
    }

    /// Captures the object graph reachable from `roots` (the heap values among
    /// them — primitives are skipped) and serializes it to a `KSNP` artifact: a
    /// D′ snapshot of live values — closures, suspended generators and async
    /// functions, pending promises with their reactions, typed arrays sharing
    /// one buffer — that can later be reloaded into another interpreter holding
    /// the same code (see [`restore_snapshot`](Self::restore_snapshot)).
    /// Built-ins are referenced, not copied.
    ///
    /// Take it at quiescence: queued promise jobs are not part of a heap
    /// snapshot.
    ///
    /// # Errors
    /// [`SnapError::PendingJobs`] while promise jobs are queued;
    /// [`SnapError::Unsupported`] when the graph reaches a cell no snapshot can
    /// carry (a direct-`eval`/`with` scope, an embedder function, …).
    pub fn snapshot(&mut self, roots: &[NanBox]) -> Result<Vec<u8>, SnapError> {
        if !self.microtasks.is_empty() {
            return Err(SnapError::PendingJobs);
        }
        let ctx = self.snapshot_ctx();
        let handles: Vec<Handle> = roots
            .iter()
            .filter_map(|v| v.as_handle().map(Handle::from_raw))
            .collect();
        let snap = capture_with(&mut self.realm, &handles, &ctx)?;
        Ok(crate::snapshot::serialize(&snap))
    }

    /// Reloads a snapshot produced by [`snapshot`](Self::snapshot) into this
    /// interpreter, returning the restored root values in the order their (heap)
    /// roots were captured. The restored objects are live: a restored closure
    /// runs with its captured state, a restored generator continues from its
    /// `yield`, a restored `await` resumes when its promise settles. The
    /// interpreter must hold the same code (it ran the same program), so the
    /// snapshot's function ids name the same functions.
    ///
    /// # Errors
    /// [`SnapError`] if `bytes` is not a valid snapshot or does not fit this
    /// interpreter (a function id or suspended frame its table lacks, an
    /// intrinsic it does not have).
    pub fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<Vec<NanBox>, SnapError> {
        let snap = crate::snapshot::deserialize(bytes)?;
        self.restore_parsed_snapshot(&snap)
    }

    /// [`restore_snapshot`](Self::restore_snapshot) of an already-decoded
    /// snapshot.
    ///
    /// # Errors
    /// As [`restore_snapshot`](Self::restore_snapshot).
    pub fn restore_parsed_snapshot(
        &mut self,
        snap: &crate::snapshot::Snapshot,
    ) -> Result<Vec<NanBox>, SnapError> {
        self.ensure_lazy_intrinsics();
        let roots = self.intrinsic_roots();
        let table = self.vm_newest_table();
        let mut host = InterpHost {
            roots,
            funcs: table
                .as_ref()
                .map(|t| t.iter().map(|p| (p.n_regs, p.ops.len())).collect())
                .unwrap_or_default(),
            registry: &mut self.symbol_registry,
            registry_keys: &mut self.symbol_registry_keys,
        };
        let handles = crate::snapshot::restore_with(&mut self.realm, snap, &mut host)?;
        Ok(handles
            .into_iter()
            .map(|h| NanBox::handle(h.to_raw()))
            .collect())
    }
}

/// The interpreter as a [`RestoreHost`].
struct InterpHost<'a> {
    roots: Vec<(String, Handle)>,
    /// `(n_regs, n_ops)` per function id.
    funcs: Vec<(usize, usize)>,
    registry: &'a mut BTreeMap<String, NanBox>,
    registry_keys: &'a mut BTreeMap<u64, String>,
}

impl RestoreHost for InterpHost<'_> {
    fn intrinsic(&mut self, realm: &mut Realm, path: &[PathSeg]) -> Option<Handle> {
        let roots = &self.roots;
        resolve_path(realm, path, &|n| {
            roots.iter().find(|(name, _)| name == n).map(|(_, h)| *h)
        })
    }

    fn registered_symbol(&mut self, realm: &mut Realm, key: &str, description: &str) -> Handle {
        if let Some(h) = self.registry.get(key).and_then(|v| v.as_handle()) {
            return Handle::from_raw(h);
        }
        let h = realm.new_symbol(description);
        let v = NanBox::handle(h.to_raw());
        self.registry.insert(String::from(key), v);
        self.registry_keys.insert(v.to_bits(), String::from(key));
        h
    }

    fn has_function(&self, _realm: &Realm, func_id: u32) -> bool {
        (func_id as usize) < self.funcs.len()
    }

    fn function(&self, func_id: u32) -> Option<FnInfo> {
        self.funcs
            .get(func_id as usize)
            .map(|&(n_regs, n_ops)| FnInfo { n_regs, n_ops })
    }
}
