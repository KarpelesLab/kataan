//! Heap snapshots of the live `Cell` object graph (`ROADMAP.md` §2.3, the
//! D′ heap-snapshot tier).
//!
//! Where [`crate::bytecode`] persists *code* and [`crate::gc::relocate`] is the
//! generic pointer-fix-up pass, this captures an *initialized* object graph — the
//! real engine heap reachable from a set of roots — to a portable form and
//! restores it into another [`Realm`](crate::realm::Realm). References are
//! serialized by **index** (never a live handle), and restore is a two-pass
//! rebuild — allocate every cell empty, then fill in references resolved to the
//! freshly-allocated handles — which is exactly the pointer relocation a
//! snapshot reload performs, and handles cycles correctly.
//!
//! # What round-trips
//!
//! Every `Cell` variant is either captured exactly or refused with
//! [`SnapError::Unsupported`](crate::snapshot::SnapError::Unsupported) — a snapshot is never silently wrong:
//!
//! | cell | captured |
//! |---|---|
//! | `Object` | own data + accessor properties with all three attribute bits, `[[Prototype]]`, extensible / sealed / frozen; internal `\0` slots (generator state, typed-array kind, bound-function parts, private fields) included; Symbol-keyed properties re-keyed to the restored Symbol |
//! | `Str` | WTF-8 bytes (lone surrogates survive) |
//! | `Array` | elements **with holes**, a sparse `length`, auxiliary named properties, prototype and integrity |
//! | `Box` | its value (a captured binding) |
//! | `Bytes` | the bytes; a `SharedArrayBuffer` block restores as a fresh shared block |
//! | `TypedArray` | geometry plus references to the backing bytes **and** the `[[ViewedArrayBuffer]]` object, so sibling views and `DataView`s keep aliasing one buffer and `.buffer` identity holds |
//! | `VmFunction` | function id, captures, own properties (its `prototype`, statics), prototype |
//! | `Native` / `BoundNative` | built-in id (+ bound target) and own properties |
//! | `Promise` | status, value, `[[AlreadyResolved]]`, and **pending reactions** — including an `await`'s direct resumption of a suspended frame |
//! | `Date`, `RegExp` (+ `lastIndex`), `BigInt`, `Symbol` (+ its `Symbol.for` registry key) | their values |
//! | `Collection` | Map/Set/**Weak**Map/WeakSet, entries with tombstones, live-iterator count and epoch (so an open iterator resumes in place) |
//! | `Frame` | a suspended generator / async function / async generator activation: function id, pc, resume register, state, the whole register file, the handler stack, the result promise / request queue and resume reactions |
//! | `Proxy` | target, handler, revoked flag |
//! | `Env` (direct `eval` / `with` scope), `HostFn` (embedder registry index), `TemporalData`, any object carrying embedder native state | **refused** ([`SnapError::Unsupported`](crate::snapshot::SnapError::Unsupported)) |
//!
//! Built-in objects (`Object.prototype`, `%GeneratorPrototype%`, `Math.max`,
//! well-known symbols, …) are not copied: a [`CaptureCtx`](crate::snapshot::CaptureCtx) names them by an
//! **intrinsic path** ([`PathSeg`](crate::snapshot::PathSeg)) and the restore resolves the path in the
//! target realm, so a restored object's prototype *is* the target's
//! `Object.prototype` (identity, not a look-alike). `Interp::snapshot` builds
//! the full table; the realm-only [`capture`](crate::snapshot::capture) knows the realm's own intrinsic
//! prototypes.
//!
//! Beyond the cells, a snapshot carries the script's **global bindings**
//! ([`Snapshot::globals`](crate::snapshot::Snapshot::globals), KSNP v6), which `Interp::restore_snapshot` writes
//! into the target's global environment, and a restore **remaps private-name
//! brands** to fresh process-unique ids ([`restore_full`](crate::snapshot::restore_full)).
//!
//! The restore validates everything a forged artifact could abuse — every
//! reference index, every handle-typed slot's cell kind, typed-array geometry,
//! suspended frames against the target's function table (pc, registers,
//! handlers), prototype cycles — and returns [`SnapError`](crate::snapshot::SnapError) rather than
//! building a heap the VM would trip over.
//!
//! Pure, safe `alloc`-only Rust.

use crate::artifact::{self, ByteOrder};
use crate::cell::{PromiseStatus, Reaction, VmFrame};
use crate::heap::Handle;
use crate::nanbox::{NanBox, Unpacked};
use crate::realm::Realm;
use crate::realm::snap_access::SnapKind;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

/// A serialized value: a primitive, an engine-internal marker, or a reference
/// to a snapshot cell by index.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapVal {
    /// `undefined`
    Undefined,
    /// `null`
    Null,
    /// a boolean
    Bool(bool),
    /// a number
    Number(f64),
    /// a reference to cell `index` in the snapshot
    Ref(usize),
    /// an array hole / a collection tombstone (engine-internal)
    Hole,
    /// the empty completion marker (engine-internal)
    Empty,
    /// an uninitialized (TDZ) binding (engine-internal)
    Tdz,
}

/// A property key: a string storage key, or a Symbol (by cell index — its
/// storage key is re-derived from the restored Symbol's identity).
#[derive(Clone, Debug, PartialEq)]
pub enum SnapKey {
    /// a string (or engine-internal `\0`-prefixed) storage key
    Str(String),
    /// a Symbol key: the index of its `Symbol` (or intrinsic) cell
    Sym(usize),
}

/// A property's value.
#[derive(Clone, Debug, PartialEq)]
pub enum PropVal {
    /// a data property
    Data(SnapVal),
    /// an accessor property: `(getter, setter)` (`Undefined` when absent)
    Accessor(SnapVal, SnapVal),
}

/// [`SnapProp::flags`]: not enumerable.
pub const PROP_HIDDEN: u8 = 1;
/// [`SnapProp::flags`]: not writable (data properties).
pub const PROP_READONLY: u8 = 2;
/// [`SnapProp::flags`]: not configurable.
pub const PROP_NONCONFIG: u8 = 4;

/// One own property.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapProp {
    /// its key
    pub key: SnapKey,
    /// its value
    pub value: PropVal,
    /// `PROP_*` attribute bits
    pub flags: u8,
}

/// [`Ext::integrity`]: `Object.preventExtensions` applied.
pub const INTEGRITY_NON_EXTENSIBLE: u8 = 1;
/// [`Ext::integrity`]: `Object.seal` applied.
pub const INTEGRITY_SEALED: u8 = 2;
/// [`Ext::integrity`]: `Object.freeze` applied.
pub const INTEGRITY_FROZEN: u8 = 3;

/// The object part of a cell: own properties, prototype and integrity level.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Ext {
    /// own properties, in key order
    pub props: Vec<SnapProp>,
    /// the `[[Prototype]]`: `Null`, or a reference
    pub proto: Option<SnapVal>,
    /// 0 (extensible) or an `INTEGRITY_*` level
    pub integrity: u8,
}

/// One step of an intrinsic path (see [`SnapCell::Intrinsic`]).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PathSeg {
    /// a named root the restoring host knows (`"global"`, a realm intrinsic
    /// such as `"realm:Object.prototype"`, a lazily-built iterator prototype…)
    Root(String),
    /// the value of own data property `key`
    Key(String),
    /// the getter of own accessor `key`
    Getter(String),
    /// the setter of own accessor `key`
    Setter(String),
    /// the `[[Prototype]]`
    Proto,
}

/// A suspended activation (see [`VmFrame`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SnapFrame {
    /// function-table index
    pub func: u32,
    /// resumption pc
    pub pc: u32,
    /// where a resumption's value lands
    pub dst: u16,
    /// generator state
    pub state: u8,
    /// the register file
    pub regs: Vec<SnapVal>,
    /// active handlers, innermost last: `(catch pc, register)`
    pub handlers: Vec<(u32, u16)>,
    /// result promise / async-generator request queue
    pub aux: SnapVal,
    /// an async function's resume reactions
    pub resume_fns: (SnapVal, SnapVal),
    /// the function value (multi-realm runs)
    pub callee: SnapVal,
}

/// A pending promise reaction (see [`Reaction`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SnapReaction {
    /// fulfillment handler
    pub on_fulfilled: SnapVal,
    /// rejection handler
    pub on_rejected: SnapVal,
    /// the derived promise (or the frame holder of a direct `await`)
    pub result: SnapVal,
    /// a `finally` reaction
    pub finally: bool,
    /// a direct `await` resumption
    pub resume: bool,
    /// a foreign capability's `(resolve, reject)`
    pub cap: Option<(SnapVal, SnapVal)>,
}

/// A serialized heap cell.
#[derive(Clone, Debug, PartialEq)]
pub enum SnapCell {
    /// a string (WTF-8)
    Str(Vec<u8>),
    /// an array
    Array {
        /// elements, holes included
        elems: Vec<SnapVal>,
        /// a logical `length` beyond the dense elements
        sparse_len: Option<u32>,
        /// named properties, prototype, integrity
        ext: Ext,
    },
    /// a captured-binding cell
    Box(SnapVal),
    /// an ordinary object
    Object(Ext),
    /// a `Date`
    Date {
        /// milliseconds since the epoch
        ms: f64,
        /// object part
        ext: Ext,
    },
    /// a `BigInt` (base-10 digits)
    BigInt(String),
    /// a bytecode-VM closure
    VmFunction {
        /// function-table index (code identity)
        func_id: u32,
        /// captured values, in capture order
        captures: Vec<SnapVal>,
        /// object part
        ext: Ext,
    },
    /// a built-in function
    Native {
        /// built-in id
        id: u16,
        /// object part
        ext: Ext,
    },
    /// a built-in bound to a heap value (a promise's resolve/reject, …)
    BoundNative {
        /// built-in id
        id: u16,
        /// the bound value
        target: SnapVal,
        /// object part
        ext: Ext,
    },
    /// a `Map`/`Set`/`WeakMap`/`WeakSet`
    Collection {
        /// a `Set` (else a `Map`)
        is_set: bool,
        /// a weak collection
        is_weak: bool,
        /// entries in order, tombstones as `(Hole, Hole)`
        entries: Vec<(SnapVal, SnapVal)>,
        /// live iterators attached
        iters: u32,
        /// compaction epoch
        epoch: u32,
        /// object part
        ext: Ext,
    },
    /// a `Promise`
    Promise {
        /// 0 pending, 1 fulfilled, 2 rejected
        status: u8,
        /// value / reason
        value: SnapVal,
        /// `[[AlreadyResolved]]`
        already_resolved: bool,
        /// pending reactions
        reactions: Vec<SnapReaction>,
        /// object part
        ext: Ext,
    },
    /// a `Proxy`
    Proxy {
        /// the target
        target: SnapVal,
        /// the handler
        handler: SnapVal,
        /// revoked
        revoked: bool,
    },
    /// a `RegExp`
    RegExp {
        /// pattern source (WTF-8)
        source: Vec<u8>,
        /// flags
        flags: String,
        /// `lastIndex`
        last_index: usize,
        /// object part
        ext: Ext,
    },
    /// a `Symbol`
    Symbol {
        /// the description, in storage form
        description: String,
        /// its `Symbol.for` key, when registered
        registry_key: Option<String>,
    },
    /// an `ArrayBuffer`'s bytes
    Bytes {
        /// the bytes
        data: Vec<u8>,
        /// a `SharedArrayBuffer` block
        shared: bool,
        /// a growable shared block's reserved capacity in bytes (what it
        /// can grow to without moving), when above its length; else 0
        reserve: u64,
    },
    /// a typed-array view
    TypedArray {
        /// reference to the backing `Bytes` cell
        buffer: SnapVal,
        /// reference to the `[[ViewedArrayBuffer]]` object
        array_buffer: SnapVal,
        /// byte offset
        byte_offset: u32,
        /// element count
        length: u32,
        /// element kind
        kind: u8,
        /// object part
        ext: Ext,
    },
    /// a suspended activation
    Frame(Box<SnapFrame>),
    /// a built-in object, by its path from a named root
    Intrinsic(Vec<PathSeg>),
}

/// [`SnapGlobal::kind`]: a `var` / function declaration or a property of the
/// global object (a binding of the global object record).
pub const GLOBAL_VAR: u8 = 0;
/// [`SnapGlobal::kind`]: a global `let` / `class` (a lexical binding of the
/// global declarative record).
pub const GLOBAL_LET: u8 = 1;
/// [`SnapGlobal::kind`]: a global `const`.
pub const GLOBAL_CONST: u8 = 2;

/// One global binding captured with the heap (see [`Snapshot::globals`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SnapGlobal {
    /// the binding's name
    pub name: String,
    /// its value (a `Tdz` for a lexical binding not yet initialized)
    pub value: SnapVal,
    /// `GLOBAL_VAR`, `GLOBAL_LET` or `GLOBAL_CONST`
    pub kind: u8,
}

/// A captured object graph: the reachable cells (index-addressed) plus the
/// root indices.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Snapshot {
    /// All reachable cells, in discovery order; references are by index here.
    pub cells: Vec<SnapCell>,
    /// The roots, as indices into `cells` (primitive roots are dropped).
    pub roots: Vec<usize>,
    /// The script's global bindings (KSNP v6): what the global environment
    /// held when the snapshot was taken — names a pristine interpreter does
    /// not bind, or binds to something else now. `Interp::restore_snapshot`
    /// writes them into the target's global environment, so a restored closure
    /// that reads a global sees the snapshot's value, not the target's. Empty
    /// for a realm-level [`capture`] (a bare realm has no global environment).
    pub globals: Vec<SnapGlobal>,
    /// Pending host timers (`setTimeout` / `setInterval`), in firing order —
    /// present only when the host opted in
    /// (`kataan::host::timers::snapshot_with_timers`); written as an optional
    /// section behind the envelope flag [`FLAG_TIMERS`], so a snapshot without
    /// timers is byte-for-byte what earlier builds wrote and read.
    pub timers: Vec<SnapTimer>,
}

/// One pending host timer captured with the heap (see [`Snapshot::timers`]).
/// Times are *relative*: what was left of its delay when the snapshot was
/// taken, so the restore re-arms it against the target's own clock.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapTimer {
    /// The id `setTimeout` / `setInterval` returned (kept on restore, so a
    /// `clearTimeout(id)` the restored code makes still names it).
    pub id: u64,
    /// Milliseconds until it was due (`>= 0`; `0` for one already due).
    pub remaining: f64,
    /// Its (clamped) delay, for `refresh()`.
    pub delay: f64,
    /// `Some(ms)` for an interval.
    pub period: Option<f64>,
    /// Whether it keeps the event loop alive (`unref()` clears it).
    pub refed: bool,
    /// The callback.
    pub callback: SnapVal,
    /// Its extra arguments.
    pub args: Vec<SnapVal>,
}

/// A pending host timer as live values: what a host hands
/// [`capture_full`] and gets back from [`restore_full`] (fields as in
/// [`SnapTimer`]).
#[derive(Clone, Debug, PartialEq)]
pub struct HostTimer {
    /// The timer id.
    pub id: u64,
    /// Milliseconds until it is due.
    pub remaining: f64,
    /// Its (clamped) delay.
    pub delay: f64,
    /// `Some(ms)` for an interval.
    pub period: Option<f64>,
    /// Whether it keeps the loop alive.
    pub refed: bool,
    /// The callback.
    pub callback: NanBox,
    /// Its extra arguments.
    pub args: Vec<NanBox>,
}

/// The `KSNP` envelope flag of a snapshot carrying a [`Snapshot::timers`]
/// section after its globals. Older builds reject the flag (`BadHeader`:
/// re-snapshot) rather than misread the section.
pub const FLAG_TIMERS: u32 = 1;

/// Whether a timer's times are ones a restore can arm.
fn timer_times_ok(remaining: f64, delay: f64, period: Option<f64>) -> bool {
    let ok = |v: f64| v.is_finite() && v >= 0.0;
    ok(remaining) && ok(delay) && period.is_none_or(ok)
}

/// Why a snapshot could not be taken, read, or restored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapError {
    /// Bad magic, byte order or version.
    BadHeader,
    /// The envelope's checksum or length does not match its payload.
    Corrupt,
    /// The buffer ended mid-record.
    Truncated,
    /// Bytes left over after the last record.
    TrailingBytes,
    /// An unknown value/cell tag.
    BadTag(u8),
    /// Non-UTF-8 string bytes.
    BadString,
    /// A function id outside the target's function table.
    BadFuncId {
        /// the offending function-table index
        func_id: u32,
        /// the bound (`func_id` must be `< count`)
        count: u32,
    },
    /// A reference to a cell index that does not exist.
    BadRef(usize),
    /// A reference of the wrong kind (a typed array whose buffer is no byte
    /// store, a reaction without a promise, …), or an out-of-range field.
    BadValue(&'static str),
    /// A suspended frame that does not fit its function (pc, registers,
    /// handlers).
    BadFrame(u32),
    /// An intrinsic path the target cannot resolve.
    UnknownIntrinsic(String),
    /// The restored prototype links form a cycle.
    ProtoCycle,
    /// A cell kind no snapshot can carry.
    Unsupported(&'static str),
    /// Work is still queued (microtasks): snapshot at quiescence.
    PendingJobs,
}

impl From<artifact::EnvelopeError> for SnapError {
    fn from(e: artifact::EnvelopeError) -> Self {
        use artifact::EnvelopeError as E;
        match e {
            E::Truncated => SnapError::Truncated,
            E::BadChecksum | E::BadLength { .. } => SnapError::Corrupt,
            E::BadMagic | E::BadOrder(_) | E::BadVersion(_) | E::BadFlags(_) => {
                SnapError::BadHeader
            }
        }
    }
}

// --- capture ---------------------------------------------------------------

/// What a capture knows beyond the heap: which handles are built-ins (named
/// by intrinsic path instead of copied) and which Symbols are registered.
#[derive(Clone, Debug, Default)]
pub struct CaptureCtx {
    /// built-in objects, by handle
    pub intrinsics: BTreeMap<Handle, Vec<PathSeg>>,
    /// `Symbol.for` registry keys, by symbol handle
    pub registered: BTreeMap<Handle, String>,
}

/// The realm-level intrinsic roots: `(root name, handle)` for each of the
/// realm's own intrinsic prototypes that is set.
#[must_use]
pub fn realm_roots(realm: &Realm) -> Vec<(String, Handle)> {
    let i = realm.intrinsics_snapshot();
    [
        ("realm:Object.prototype", i.default_object_proto),
        ("realm:Array.prototype", i.array_proto),
        ("realm:Promise.prototype", i.promise_proto),
        ("realm:Function.prototype", i.function_proto),
        ("realm:Symbol.prototype", i.symbol_proto),
        ("realm:String.prototype", i.string_proto),
        ("realm:BigInt.prototype", i.bigint_proto),
        ("realm:Number.prototype", i.number_proto),
        ("realm:Boolean.prototype", i.boolean_proto),
        ("realm:TypedArray", i.typed_array),
        ("realm:ThrowTypeError", i.throw_type_error),
    ]
    .into_iter()
    .filter_map(|(n, h)| Some((String::from(n), h?)))
    .collect()
}

impl CaptureCtx {
    /// A context naming the realm's own intrinsic prototypes (see
    /// [`realm_roots`]).
    #[must_use]
    pub fn for_realm(realm: &Realm) -> Self {
        let mut ctx = CaptureCtx::default();
        for (name, h) in realm_roots(realm) {
            ctx.intrinsics
                .entry(h)
                .or_insert_with(|| alloc::vec![PathSeg::Root(name)]);
        }
        ctx
    }
}

/// Follows `path` (its first segment must be a [`PathSeg::Root`], resolved by
/// `root`) through raw own properties and prototype links — no getter runs.
pub fn resolve_path(
    realm: &Realm,
    path: &[PathSeg],
    root: &dyn Fn(&str) -> Option<Handle>,
) -> Option<Handle> {
    let (first, rest) = path.split_first()?;
    let PathSeg::Root(name) = first else {
        return None;
    };
    let mut cur = root(name)?;
    for seg in rest {
        let next = match seg {
            PathSeg::Root(_) => return None,
            PathSeg::Proto => realm.object_proto(cur)?,
            PathSeg::Key(k) => {
                let o = realm.snap_props(cur)?;
                if o.accessor(k).is_some() {
                    return None;
                }
                Handle::from_raw(o.get(k)?.as_handle()?)
            }
            PathSeg::Getter(k) => {
                Handle::from_raw(realm.snap_props(cur)?.accessor(k)?.0.as_handle()?)
            }
            PathSeg::Setter(k) => {
                Handle::from_raw(realm.snap_props(cur)?.accessor(k)?.1.as_handle()?)
            }
        };
        cur = next;
    }
    Some(cur)
}

/// Captures the object graph reachable from `roots`, naming the realm's own
/// intrinsic prototypes by path (see [`CaptureCtx::for_realm`]).
///
/// # Errors
/// [`SnapError::Unsupported`](crate::snapshot::SnapError::Unsupported) when the graph reaches a cell no snapshot can
/// carry.
pub fn capture(realm: &mut Realm, roots: &[Handle]) -> Result<Snapshot, SnapError> {
    let ctx = CaptureCtx::for_realm(realm);
    capture_with(realm, roots, &ctx)
}

struct Cap<'a> {
    ctx: &'a CaptureCtx,
    index_of: BTreeMap<Handle, usize>,
    order: Vec<Handle>,
}

impl Cap<'_> {
    fn intern(&mut self, h: Handle) -> usize {
        if let Some(i) = self.index_of.get(&h) {
            return *i;
        }
        let i = self.order.len();
        self.index_of.insert(h, i);
        self.order.push(h);
        i
    }

    fn val(&mut self, v: NanBox) -> SnapVal {
        if v.is_hole() {
            return SnapVal::Hole;
        }
        if v.is_empty_completion() {
            return SnapVal::Empty;
        }
        if v.is_tdz() {
            return SnapVal::Tdz;
        }
        match v.unpack() {
            Unpacked::Undefined => SnapVal::Undefined,
            Unpacked::Null => SnapVal::Null,
            Unpacked::Bool(b) => SnapVal::Bool(b),
            Unpacked::Number(n) => SnapVal::Number(n),
            Unpacked::Handle(raw) => SnapVal::Ref(self.intern(Handle::from_raw(raw))),
        }
    }

    fn href(&mut self, h: Handle) -> SnapVal {
        SnapVal::Ref(self.intern(h))
    }

    fn key(&mut self, realm: &Realm, k: String) -> Result<SnapKey, SnapError> {
        if let Some(idstr) = k.strip_prefix(crate::shape::SYMBOL_KEY_PREFIX) {
            let sym = idstr
                .parse::<u64>()
                .ok()
                .and_then(|id| realm.symbol_for_id(id))
                .ok_or(SnapError::BadValue("symbol key without a live symbol"))?;
            return Ok(SnapKey::Sym(self.intern(sym)));
        }
        Ok(SnapKey::Str(k))
    }

    /// The object part of `h` (own properties from its inline object or
    /// auxiliary object, prototype, integrity).
    fn ext(&mut self, realm: &Realm, h: Handle) -> Result<Ext, SnapError> {
        type RawProp = (String, Result<NanBox, (NanBox, NanBox)>, u8);
        let raw: Vec<RawProp> = match realm.snap_props(h) {
            None => Vec::new(),
            Some(o) => {
                let mut keys: Vec<String> = o.all_keys().into_iter().map(String::from).collect();
                for k in o.accessor_keys() {
                    if !keys.iter().any(|x| x == k) {
                        keys.push(String::from(k));
                    }
                }
                keys.into_iter()
                    .filter_map(|k| {
                        let mut flags = 0;
                        if o.is_hidden(&k) {
                            flags |= PROP_HIDDEN;
                        }
                        if o.is_non_configurable(&k) {
                            flags |= PROP_NONCONFIG;
                        }
                        if let Some((g, s)) = o.accessor(&k) {
                            return Some((k, Err((g, s)), flags));
                        }
                        if o.is_readonly(&k) {
                            flags |= PROP_READONLY;
                        }
                        let v = o.get(&k)?;
                        Some((k, Ok(v), flags))
                    })
                    .collect()
            }
        };
        let mut props = Vec::with_capacity(raw.len());
        for (k, v, flags) in raw {
            let key = self.key(realm, k)?;
            let value = match v {
                Ok(v) => PropVal::Data(self.val(v)),
                Err((g, s)) => PropVal::Accessor(self.val(g), self.val(s)),
            };
            props.push(SnapProp { key, value, flags });
        }
        let proto = Some(match realm.object_proto(h) {
            Some(p) => self.href(p),
            None => SnapVal::Null,
        });
        let integrity = if realm.is_frozen(h) {
            INTEGRITY_FROZEN
        } else if realm.is_sealed(h) {
            INTEGRITY_SEALED
        } else if !realm.is_extensible(h) {
            INTEGRITY_NON_EXTENSIBLE
        } else {
            0
        };
        Ok(Ext {
            props,
            proto,
            integrity,
        })
    }

    fn cell(&mut self, realm: &mut Realm, h: Handle) -> Result<SnapCell, SnapError> {
        if let Some(path) = self.ctx.intrinsics.get(&h) {
            return Ok(SnapCell::Intrinsic(path.clone()));
        }
        let kind = realm
            .snap_kind(h)
            .ok_or(SnapError::Unsupported("a stale handle"))?;
        if realm.snap_has_host_state(h) {
            return Err(SnapError::Unsupported(
                "an object carrying embedder native state",
            ));
        }
        Ok(match kind {
            SnapKind::Env | SnapKind::HostFn | SnapKind::TemporalData => {
                return Err(SnapError::Unsupported(kind.name()));
            }
            SnapKind::Object => SnapCell::Object(self.ext(realm, h)?),
            SnapKind::Str => SnapCell::Str(realm.string_bytes(h).unwrap_or_default()),
            SnapKind::Array => {
                let (elems, sparse) = realm.snap_array(h).unwrap_or_default();
                let elems = elems.into_iter().map(|v| self.val(v)).collect();
                SnapCell::Array {
                    elems,
                    sparse_len: sparse.map(|n| n as u32),
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::Box => {
                SnapCell::Box(self.val(realm.box_value(h).unwrap_or(NanBox::undefined())))
            }
            SnapKind::Bytes => SnapCell::Bytes {
                data: realm
                    .bytes_at(h)
                    .map(|b| b.to_vec_all())
                    .unwrap_or_default(),
                shared: realm.snap_bytes_shared(h),
                reserve: realm.snap_shared_reserve(h).map_or(0, |n| n as u64),
            },
            SnapKind::TypedArray => {
                let buffer = realm
                    .typed_buffer(h)
                    .map_or(SnapVal::Null, |b| self.href(b));
                let array_buffer = realm
                    .typed_array_object(h)
                    .map_or(SnapVal::Null, |b| self.href(b));
                SnapCell::TypedArray {
                    buffer,
                    array_buffer,
                    byte_offset: realm.typed_byte_offset(h).unwrap_or(0) as u32,
                    length: realm.typed_len(h).unwrap_or(0) as u32,
                    kind: realm.typed_kind(h).unwrap_or(0),
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::VmFunction => {
                realm.snap_materialize(h);
                let (func_id, caps) = realm
                    .vm_function(h)
                    .map(|(f, c)| (f, c.to_vec()))
                    .unwrap_or_default();
                let captures = caps.into_iter().map(|v| self.val(v)).collect();
                SnapCell::VmFunction {
                    func_id,
                    captures,
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::Native => SnapCell::Native {
                id: realm.native_at(h).unwrap_or(0),
                ext: self.ext(realm, h)?,
            },
            SnapKind::BoundNative => {
                let (id, t) = realm
                    .bound_native_at(h)
                    .ok_or(SnapError::Unsupported("a stale handle"))?;
                SnapCell::BoundNative {
                    id,
                    target: self.href(t),
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::Promise => {
                let (status, value, already_resolved, reactions) = {
                    let s = realm
                        .promise_state(h)
                        .ok_or(SnapError::Unsupported("a stale handle"))?;
                    let status = match s.status {
                        PromiseStatus::Pending => 0u8,
                        PromiseStatus::Fulfilled => 1,
                        PromiseStatus::Rejected => 2,
                    };
                    let rs: Vec<_> = s
                        .reactions
                        .iter()
                        .map(|r| {
                            (
                                r.on_fulfilled,
                                r.on_rejected,
                                r.result,
                                r.finally,
                                r.resume,
                                r.cap,
                            )
                        })
                        .collect();
                    (status, s.value, s.already_resolved, rs)
                };
                let value = self.val(value);
                let reactions = reactions
                    .into_iter()
                    .map(|(f, r, res, finally, resume, cap)| SnapReaction {
                        on_fulfilled: self.val(f),
                        on_rejected: self.val(r),
                        result: self.href(res),
                        finally,
                        resume,
                        cap: cap.map(|(a, b)| (self.val(a), self.val(b))),
                    })
                    .collect();
                SnapCell::Promise {
                    status,
                    value,
                    already_resolved,
                    reactions,
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::Date => SnapCell::Date {
                ms: realm.date_at(h).unwrap_or(f64::NAN),
                ext: self.ext(realm, h)?,
            },
            SnapKind::RegExp => SnapCell::RegExp {
                source: realm.regexp_source_bytes(h).unwrap_or_default(),
                flags: realm.regexp_at(h).map(|(_, f)| f).unwrap_or_default(),
                last_index: realm.regex_last_index(h),
                ext: self.ext(realm, h)?,
            },
            SnapKind::Collection => {
                let (is_set, is_weak, entries, iters, epoch) = realm
                    .snap_collection(h)
                    .ok_or(SnapError::Unsupported("a stale handle"))?;
                let entries = entries
                    .into_iter()
                    .map(|(k, v)| (self.val(k), self.val(v)))
                    .collect();
                SnapCell::Collection {
                    is_set,
                    is_weak,
                    entries,
                    iters,
                    epoch,
                    ext: self.ext(realm, h)?,
                }
            }
            SnapKind::Symbol => {
                let (description, _) = realm
                    .symbol_at(h)
                    .ok_or(SnapError::Unsupported("a stale handle"))?;
                SnapCell::Symbol {
                    description,
                    registry_key: self.ctx.registered.get(&h).cloned(),
                }
            }
            SnapKind::BigInt => SnapCell::BigInt(
                realm
                    .bigint_at(h)
                    .map(|b| b.to_str_radix(10))
                    .unwrap_or_default(),
            ),
            SnapKind::Frame => {
                let f = realm
                    .snap_frame(h)
                    .ok_or(SnapError::Unsupported("a stale handle"))?;
                let (func, pc, dst, state) = (f.func, f.pc, f.dst, f.state);
                let regs = f.regs.clone();
                let handlers: Vec<(u32, u16)> =
                    f.handlers.iter().map(|(t, r)| (*t as u32, *r)).collect();
                let (aux, rf, callee) = (f.aux, f.resume_fns, f.callee);
                SnapCell::Frame(Box::new(SnapFrame {
                    func,
                    pc,
                    dst,
                    state,
                    regs: regs.into_iter().map(|v| self.val(v)).collect(),
                    handlers,
                    aux: self.val(aux),
                    resume_fns: (self.val(rf.0), self.val(rf.1)),
                    callee: self.val(callee),
                }))
            }
            SnapKind::Proxy => {
                let (t, hd) = realm
                    .proxy_at(h)
                    .ok_or(SnapError::Unsupported("a stale handle"))?;
                SnapCell::Proxy {
                    target: self.href(t),
                    handler: self.href(hd),
                    revoked: realm.proxy_revoked(h),
                }
            }
        })
    }
}

/// Captures the object graph reachable from `roots` into a [`Snapshot`],
/// naming the built-ins in `ctx` by path. Primitive roots are skipped.
///
/// # Errors
/// [`SnapError::Unsupported`](crate::snapshot::SnapError::Unsupported) when the graph reaches a cell no snapshot can
/// carry (the error names its kind).
pub fn capture_with(
    realm: &mut Realm,
    roots: &[Handle],
    ctx: &CaptureCtx,
) -> Result<Snapshot, SnapError> {
    capture_with_globals(realm, roots, &[], ctx)
}

/// [`capture_with`], also capturing the global bindings `globals`
/// (`(name, value, GLOBAL_*)`) into [`Snapshot::globals`]; their values'
/// graphs join the snapshot like the roots'.
///
/// # Errors
/// As [`capture_with`]; a global kind outside `GLOBAL_*` or a value naming a
/// dead handle is [`SnapError::BadValue`].
pub fn capture_with_globals(
    realm: &mut Realm,
    roots: &[Handle],
    globals: &[(String, NanBox, u8)],
    ctx: &CaptureCtx,
) -> Result<Snapshot, SnapError> {
    capture_full(realm, roots, globals, &[], ctx)
}

/// [`capture_with_globals`], also capturing the pending host timers `timers`
/// (in firing order) into [`Snapshot::timers`]; their callbacks' and
/// arguments' graphs join the snapshot like the roots'.
///
/// # Errors
/// As [`capture_with_globals`]; a timer whose callback or argument names a
/// dead handle, or whose times are negative or not finite, is
/// [`SnapError::BadValue`].
pub fn capture_full(
    realm: &mut Realm,
    roots: &[Handle],
    globals: &[(String, NanBox, u8)],
    timers: &[HostTimer],
    ctx: &CaptureCtx,
) -> Result<Snapshot, SnapError> {
    let mut cap = Cap {
        ctx,
        index_of: BTreeMap::new(),
        order: Vec::new(),
    };
    let mut root_indices = Vec::with_capacity(roots.len());
    for r in roots {
        if realm.snap_kind(*r).is_some() {
            root_indices.push(cap.intern(*r));
        }
    }
    let mut snap_globals = Vec::with_capacity(globals.len());
    for (name, value, kind) in globals {
        if *kind > GLOBAL_CONST {
            return Err(SnapError::BadValue("global binding kind"));
        }
        if let Some(raw) = value.as_handle()
            && realm.snap_kind(Handle::from_raw(raw)).is_none()
        {
            return Err(SnapError::BadValue("global bound to a dead handle"));
        }
        snap_globals.push(SnapGlobal {
            name: name.clone(),
            value: cap.val(*value),
            kind: *kind,
        });
    }
    let mut snap_timers = Vec::with_capacity(timers.len());
    for t in timers {
        if !timer_times_ok(t.remaining, t.delay, t.period) {
            return Err(SnapError::BadValue("timer time"));
        }
        for v in core::iter::once(&t.callback).chain(&t.args) {
            if let Some(raw) = v.as_handle()
                && realm.snap_kind(Handle::from_raw(raw)).is_none()
            {
                return Err(SnapError::BadValue("timer holds a dead handle"));
            }
        }
        snap_timers.push(SnapTimer {
            id: t.id,
            remaining: t.remaining,
            delay: t.delay,
            period: t.period,
            refed: t.refed,
            callback: cap.val(t.callback),
            args: t.args.iter().map(|a| cap.val(*a)).collect(),
        });
    }
    let mut cells = Vec::new();
    let mut pos = 0;
    while pos < cap.order.len() {
        let h = cap.order[pos];
        pos += 1;
        cells.push(cap.cell(realm, h)?);
    }
    Ok(Snapshot {
        cells,
        roots: root_indices,
        globals: snap_globals,
        timers: snap_timers,
    })
}

// --- restore ---------------------------------------------------------------

/// The shape of a function the restore checks a suspended frame against.
#[derive(Clone, Copy, Debug)]
pub struct FnInfo {
    /// registers its body uses
    pub n_regs: usize,
    /// its instruction count
    pub n_ops: usize,
}

/// What a restore needs from the runtime it restores into.
pub trait RestoreHost {
    /// The built-in at `path` in the target (`None`: unknown).
    fn intrinsic(&mut self, realm: &mut Realm, path: &[PathSeg]) -> Option<Handle>;
    /// The symbol registered under `key` in the target, made (and registered)
    /// now when absent.
    fn registered_symbol(&mut self, realm: &mut Realm, key: &str, description: &str) -> Handle;
    /// Whether `func_id` names a function of the target's table.
    fn has_function(&self, realm: &Realm, func_id: u32) -> bool;
    /// The target's function `func_id`, for checking a suspended frame
    /// (`None`: frames cannot be restored here).
    fn function(&self, func_id: u32) -> Option<FnInfo>;
}

/// The realm-only [`RestoreHost`]: resolves the realm's own intrinsic
/// prototypes ([`realm_roots`]); accepts any function id the realm registered
/// (or any, when the realm has no function table, as a bare data realm); makes
/// registered symbols fresh; refuses suspended frames (it has no function
/// table to check them against).
pub struct RealmOnly;

impl RestoreHost for RealmOnly {
    fn intrinsic(&mut self, realm: &mut Realm, path: &[PathSeg]) -> Option<Handle> {
        let roots = realm_roots(realm);
        resolve_path(realm, path, &|n| {
            roots.iter().find(|(name, _)| name == n).map(|(_, h)| *h)
        })
    }
    fn registered_symbol(&mut self, realm: &mut Realm, _key: &str, description: &str) -> Handle {
        realm.new_symbol(description)
    }
    fn has_function(&self, realm: &Realm, func_id: u32) -> bool {
        let n = realm.snap_fn_count();
        n == 0 || (func_id as usize) < n
    }
    fn function(&self, _func_id: u32) -> Option<FnInfo> {
        None
    }
}

/// Restores a [`Snapshot`] into `realm` with the realm-only host
/// ([`RealmOnly`]), returning the new root handles.
///
/// # Errors
/// [`SnapError`] for a snapshot that does not fit the realm or is malformed.
pub fn restore(realm: &mut Realm, snap: &Snapshot) -> Result<Vec<Handle>, SnapError> {
    restore_with(realm, snap, &mut RealmOnly)
}

/// Checks that every reference of `snap` names a cell that exists, and every
/// root too — the structural half of the untrusted-load verifier (the rest
/// needs the target, see [`restore_with`]).
///
/// # Errors
/// [`SnapError::BadRef`] for the first dangling reference.
pub fn verify(snap: &Snapshot) -> Result<(), SnapError> {
    let n = snap.cells.len();
    let chk = |v: &SnapVal| match v {
        SnapVal::Ref(i) if *i >= n => Err(SnapError::BadRef(*i)),
        _ => Ok(()),
    };
    let chk_ext = |e: &Ext| -> Result<(), SnapError> {
        for p in &e.props {
            if let SnapKey::Sym(i) = p.key
                && i >= n
            {
                return Err(SnapError::BadRef(i));
            }
            match &p.value {
                PropVal::Data(v) => chk(v)?,
                PropVal::Accessor(g, s) => {
                    chk(g)?;
                    chk(s)?;
                }
            }
        }
        e.proto.as_ref().map_or(Ok(()), chk)
    };
    for r in &snap.roots {
        if *r >= n {
            return Err(SnapError::BadRef(*r));
        }
    }
    for g in &snap.globals {
        if g.kind > GLOBAL_CONST {
            return Err(SnapError::BadValue("global binding kind"));
        }
        chk(&g.value)?;
    }
    for t in &snap.timers {
        if !timer_times_ok(t.remaining, t.delay, t.period) {
            return Err(SnapError::BadValue("timer time"));
        }
        chk(&t.callback)?;
        for a in &t.args {
            chk(a)?;
        }
    }
    for c in &snap.cells {
        match c {
            SnapCell::Str(_)
            | SnapCell::BigInt(_)
            | SnapCell::Symbol { .. }
            | SnapCell::Bytes { .. }
            | SnapCell::Intrinsic(_) => {}
            SnapCell::Box(v) => chk(v)?,
            SnapCell::Object(e)
            | SnapCell::Date { ext: e, .. }
            | SnapCell::Native { ext: e, .. }
            | SnapCell::RegExp { ext: e, .. } => chk_ext(e)?,
            SnapCell::Array { elems, ext, .. } => {
                elems.iter().try_for_each(chk)?;
                chk_ext(ext)?;
            }
            SnapCell::VmFunction { captures, ext, .. } => {
                captures.iter().try_for_each(chk)?;
                chk_ext(ext)?;
            }
            SnapCell::BoundNative { target, ext, .. } => {
                chk(target)?;
                chk_ext(ext)?;
            }
            SnapCell::Collection { entries, ext, .. } => {
                for (k, v) in entries {
                    chk(k)?;
                    chk(v)?;
                }
                chk_ext(ext)?;
            }
            SnapCell::Promise {
                value,
                reactions,
                ext,
                ..
            } => {
                chk(value)?;
                for r in reactions {
                    chk(&r.on_fulfilled)?;
                    chk(&r.on_rejected)?;
                    chk(&r.result)?;
                    if let Some((a, b)) = &r.cap {
                        chk(a)?;
                        chk(b)?;
                    }
                }
                chk_ext(ext)?;
            }
            SnapCell::Proxy {
                target, handler, ..
            } => {
                chk(target)?;
                chk(handler)?;
            }
            SnapCell::TypedArray {
                buffer,
                array_buffer,
                ext,
                ..
            } => {
                chk(buffer)?;
                chk(array_buffer)?;
                chk_ext(ext)?;
            }
            SnapCell::Frame(f) => {
                f.regs.iter().try_for_each(chk)?;
                chk(&f.aux)?;
                chk(&f.resume_fns.0)?;
                chk(&f.resume_fns.1)?;
                chk(&f.callee)?;
            }
        }
    }
    target_chains_acyclic(snap)
}

/// The cell a proxy's or bound built-in's `target` names, if it is a cell.
fn target_edge(cell: &SnapCell) -> Option<usize> {
    match cell {
        SnapCell::Proxy {
            target: SnapVal::Ref(t),
            ..
        }
        | SnapCell::BoundNative {
            target: SnapVal::Ref(t),
            ..
        } => Some(*t),
        _ => None,
    }
}

/// Rejects a cycle through proxy and bound-built-in `target` links (a proxy
/// that is its own target, …): a live heap cannot form one — a target exists
/// before what wraps it and is never re-pointed — but the engine walks these
/// chains to their end (`proxy_key_target`, …), so a forged one would hang
/// it. Every cell's chain is walked once (each has at most one such link).
fn target_chains_acyclic(snap: &Snapshot) -> Result<(), SnapError> {
    const UNSEEN: usize = usize::MAX;
    const DONE: usize = usize::MAX - 1;
    // Per cell: UNSEEN, DONE, or the start of the walk now passing through it.
    let mut mark = alloc::vec![UNSEEN; snap.cells.len()];
    for start in 0..snap.cells.len() {
        let mut cur = start;
        while mark[cur] == UNSEEN {
            mark[cur] = start;
            match snap.cells.get(cur).and_then(target_edge) {
                Some(t) if t < mark.len() => {
                    if mark[t] == start {
                        return Err(SnapError::BadValue("proxy or bound target cycle"));
                    }
                    cur = t;
                }
                _ => break,
            }
        }
        // Retire this walk's path.
        let mut cur = start;
        while mark[cur] == start {
            mark[cur] = DONE;
            match snap.cells.get(cur).and_then(target_edge) {
                Some(t) if t < mark.len() => cur = t,
                _ => break,
            }
        }
    }
    Ok(())
}

struct Rest<'a> {
    handles: &'a [Handle],
    brands: &'a BrandRemap,
}

impl Rest<'_> {
    fn val(&self, v: &SnapVal) -> Result<NanBox, SnapError> {
        Ok(match v {
            SnapVal::Undefined => NanBox::undefined(),
            SnapVal::Null => NanBox::null(),
            SnapVal::Bool(b) => NanBox::boolean(*b),
            SnapVal::Number(n) => NanBox::number(*n),
            SnapVal::Hole => NanBox::hole(),
            SnapVal::Empty => NanBox::empty_completion(),
            SnapVal::Tdz => NanBox::tdz(),
            SnapVal::Ref(i) => NanBox::handle(self.handle_at(*i)?.to_raw()),
        })
    }
    fn handle_at(&self, i: usize) -> Result<Handle, SnapError> {
        self.handles.get(i).copied().ok_or(SnapError::BadRef(i))
    }
    fn handle(&self, v: &SnapVal, what: &'static str) -> Result<Handle, SnapError> {
        match v {
            SnapVal::Ref(i) => self.handle_at(*i),
            _ => Err(SnapError::BadValue(what)),
        }
    }
}

/// Whether `k` may be the referent of an object-typed slot (a proxy target,
/// a prototype, a typed array's buffer object).
fn is_objectish(k: Option<SnapKind>) -> bool {
    !matches!(
        k,
        None | Some(
            SnapKind::Str
                | SnapKind::Symbol
                | SnapKind::BigInt
                | SnapKind::Box
                | SnapKind::Bytes
                | SnapKind::Frame
                | SnapKind::Env
                | SnapKind::TemporalData
        )
    )
}

/// Restores a [`Snapshot`] into `realm` through `host`, returning the new root
/// handles.
///
/// Two passes: allocate every cell empty (so references can be resolved to
/// live handles), then fill in each cell's contents — the relocation step,
/// where the serialized indices become freshly-allocated handles. Cycles are
/// handled because all targets exist before any reference is written; the
/// integrity levels (`freeze`, …) are applied last, once every property is in.
///
/// # Errors
/// [`SnapError`] for a malformed snapshot or one that does not fit the target
/// (see the module docs). Cells allocated before the error are left to the
/// collector.
pub fn restore_with(
    realm: &mut Realm,
    snap: &Snapshot,
    host: &mut dyn RestoreHost,
) -> Result<Vec<Handle>, SnapError> {
    Ok(restore_full(realm, snap, host)?.roots)
}

/// What [`restore_full`] rebuilt.
#[derive(Clone, Debug, Default)]
pub struct Restored {
    /// The restored roots, in capture order.
    pub roots: Vec<Handle>,
    /// The captured global bindings with their restored values:
    /// `(name, value, GLOBAL_*)`. The realm has no global environment, so
    /// installing them is the caller's (`Interp::restore_snapshot` does).
    pub globals: Vec<(String, NanBox, u8)>,
    /// The captured host timers with their restored callbacks and arguments,
    /// in firing order. Arming them is the host's
    /// (`kataan::host::timers::restore_with_timers` does).
    pub timers: Vec<HostTimer>,
}

/// [`restore_with`], also returning the restored values of the snapshot's
/// global bindings ([`Snapshot::globals`]).
///
/// Private names (`#x` brands, engine-internal `"\0#x@v<id>…"` strings) are
/// **remapped**: every brand id the snapshot mentions is replaced by a fresh
/// one from this process's counter, consistently across the whole snapshot,
/// so a restored brand can never collide with one this process minted (or
/// will mint) for an unrelated class.
///
/// # Errors
/// As [`restore_with`].
pub fn restore_full(
    realm: &mut Realm,
    snap: &Snapshot,
    host: &mut dyn RestoreHost,
) -> Result<Restored, SnapError> {
    verify(snap)?;
    let brands = BrandRemap::for_snapshot(snap);
    // Pass 1: a handle per cell.
    let mut handles: Vec<Handle> = Vec::with_capacity(snap.cells.len());
    for c in &snap.cells {
        let h = match c {
            SnapCell::Str(s) => match brands.bytes(s) {
                Some(renamed) => realm.new_string_wtf8(renamed),
                None => realm.new_string_wtf8(s.clone()),
            },
            SnapCell::Date { ms, .. } => realm.new_date(*ms),
            SnapCell::BigInt(s) => {
                let bi = crate::bignum::BigInt::from_str_radix(s, 10)
                    .ok_or(SnapError::BadValue("bigint digits"))?;
                realm.new_bigint(bi)
            }
            SnapCell::Array { .. } => realm.new_array(Vec::new()),
            SnapCell::Box(_) => realm.new_box(),
            SnapCell::Object(_) => realm.new_object(),
            SnapCell::VmFunction { func_id, .. } => {
                if !host.has_function(realm, *func_id) {
                    return Err(SnapError::BadFuncId {
                        func_id: *func_id,
                        count: realm.snap_fn_count() as u32,
                    });
                }
                realm.new_vm_function(*func_id, Vec::new())
            }
            SnapCell::Native { id, .. } => realm.new_native(*id),
            SnapCell::BoundNative { id, .. } => {
                // A placeholder target, rebound in pass 2.
                let d = realm.new_object();
                realm.new_bound_native(*id, d)
            }
            SnapCell::Collection { is_set, .. } => realm.new_collection(*is_set),
            SnapCell::Promise { .. } => realm.new_promise(),
            SnapCell::Proxy { .. } => {
                let d = realm.new_object();
                realm.new_proxy(d, d)
            }
            SnapCell::RegExp {
                source,
                flags,
                last_index,
                ..
            } => {
                let h = realm.new_regexp(source, flags);
                realm.set_regex_last_index(h, *last_index);
                h
            }
            SnapCell::Symbol {
                description,
                registry_key,
            } => match registry_key {
                Some(k) => host.registered_symbol(realm, k, description),
                None => realm.new_symbol(description),
            },
            SnapCell::Bytes {
                data,
                shared,
                reserve,
            } => {
                if *shared {
                    let reserve = usize::try_from(*reserve)
                        .map_err(|_| SnapError::BadValue("shared block reserve"))?;
                    realm.snap_new_shared_bytes(data, reserve)
                } else {
                    realm.new_bytes(data.clone())
                }
            }
            SnapCell::TypedArray {
                byte_offset,
                length,
                kind,
                ..
            } => {
                if usize::from(*kind) >= 12 {
                    return Err(SnapError::BadValue("typed-array kind"));
                }
                let placeholder = realm.new_bytes(Vec::new());
                realm.new_typed_array(
                    placeholder,
                    placeholder,
                    *byte_offset as usize,
                    *length as usize,
                    *kind,
                )
            }
            SnapCell::Frame(f) => {
                let info = host.function(f.func).ok_or(SnapError::BadFrame(f.func))?;
                let fits = (f.pc as usize) <= info.n_ops
                    && (f.dst as usize) < info.n_regs.max(1)
                    && f.handlers
                        .iter()
                        .all(|(t, r)| (*t as usize) <= info.n_ops && (*r as usize) < info.n_regs);
                if !fits {
                    return Err(SnapError::BadFrame(f.func));
                }
                realm.new_vm_frame(VmFrame {
                    func: f.func,
                    pc: f.pc,
                    dst: f.dst,
                    state: f.state,
                    regs: Vec::new(),
                    handlers: Vec::new(),
                    aux: NanBox::undefined(),
                    resume_fns: (NanBox::undefined(), NanBox::undefined()),
                    callee: NanBox::undefined(),
                })
            }
            SnapCell::Intrinsic(path) => {
                if path.is_empty() {
                    return Err(SnapError::BadValue("empty intrinsic path"));
                }
                host.intrinsic(realm, path)
                    .ok_or_else(|| SnapError::UnknownIntrinsic(path_text(path)))?
            }
        };
        handles.push(h);
    }

    let rs = Rest {
        handles: &handles,
        brands: &brands,
    };
    let kind_of = |realm: &Realm, v: &SnapVal| -> Option<SnapKind> {
        match v {
            SnapVal::Ref(i) => handles.get(*i).and_then(|h| realm.snap_kind(*h)),
            _ => None,
        }
    };

    // Pass 2: contents.
    for (cell, h) in snap.cells.iter().zip(&handles) {
        let h = *h;
        match cell {
            SnapCell::Str(_)
            | SnapCell::BigInt(_)
            | SnapCell::Bytes { .. }
            | SnapCell::Symbol { .. }
            | SnapCell::Intrinsic(_) => {}
            SnapCell::Box(v) => {
                realm.box_set(h, rs.val(v)?);
            }
            SnapCell::Object(ext)
            | SnapCell::Date { ext, .. }
            | SnapCell::Native { ext, .. }
            | SnapCell::RegExp { ext, .. } => {
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::Array {
                elems,
                sparse_len,
                ext,
            } => {
                let vals = elems.iter().map(|v| rs.val(v)).collect::<Result<_, _>>()?;
                realm.array_set_all(h, vals);
                if let Some(n) = sparse_len {
                    if (*n as usize) < elems.len() {
                        return Err(SnapError::BadValue("sparse length below the elements"));
                    }
                    realm.set_array_length(h, *n as usize);
                }
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::VmFunction { captures, ext, .. } => {
                let caps = captures
                    .iter()
                    .map(|v| rs.val(v))
                    .collect::<Result<_, _>>()?;
                realm.set_vm_function_captures(h, caps);
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::BoundNative { target, ext, .. } => {
                let t = rs.handle(target, "bound target")?;
                realm.snap_set_bound_target(h, t);
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::Collection {
                is_weak,
                entries,
                iters,
                epoch,
                ext,
                ..
            } => {
                let mut es = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    let (k, v) = (rs.val(k)?, rs.val(v)?);
                    if k.is_hole() != v.is_hole() {
                        return Err(SnapError::BadValue("half a collection tombstone"));
                    }
                    es.push((k, v));
                }
                realm.snap_fill_collection(h, *is_weak, es, *iters, *epoch);
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::Promise {
                status,
                value,
                already_resolved,
                reactions,
                ext,
            } => {
                let val = rs.val(value)?;
                let mut rx = Vec::with_capacity(reactions.len());
                let mut stored = alloc::vec![val];
                for r in reactions {
                    let reaction = Reaction {
                        on_fulfilled: rs.val(&r.on_fulfilled)?,
                        on_rejected: rs.val(&r.on_rejected)?,
                        result: rs.handle(&r.result, "reaction result")?,
                        finally: r.finally,
                        resume: r.resume,
                        cap: match &r.cap {
                            Some((a, b)) => Some((rs.val(a)?, rs.val(b)?)),
                            None => None,
                        },
                        // (The host's async context is not captured.)
                        ctx: NanBox::undefined(),
                    };
                    if r.resume
                        && !matches!(
                            kind_of(realm, &r.result),
                            Some(SnapKind::Frame | SnapKind::Object)
                        )
                    {
                        return Err(SnapError::BadValue("await resumption without a frame"));
                    }
                    stored.extend([
                        reaction.on_fulfilled,
                        reaction.on_rejected,
                        NanBox::handle(reaction.result.to_raw()),
                    ]);
                    if let Some((a, b)) = reaction.cap {
                        stored.extend([a, b]);
                    }
                    rx.push(reaction);
                }
                if let Some(s) = realm.promise_state_mut(h) {
                    s.status = match status {
                        0 => PromiseStatus::Pending,
                        1 => PromiseStatus::Fulfilled,
                        2 => PromiseStatus::Rejected,
                        _ => return Err(SnapError::BadValue("promise status")),
                    };
                    s.value = val;
                    s.already_resolved = *already_resolved;
                    s.reactions = rx;
                }
                realm.snap_stored(h, &stored);
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::Proxy {
                target,
                handler,
                revoked,
            } => {
                let (t, hd) = (
                    rs.handle(target, "proxy target")?,
                    rs.handle(handler, "proxy handler")?,
                );
                if !is_objectish(kind_of(realm, target)) || !is_objectish(kind_of(realm, handler)) {
                    return Err(SnapError::BadValue("proxy target/handler"));
                }
                realm.proxy_set_targets(h, t, hd);
                if *revoked {
                    realm.revoke_proxy(h);
                }
            }
            SnapCell::TypedArray {
                buffer,
                array_buffer,
                byte_offset,
                length,
                kind,
                ext,
            } => {
                let b = rs.handle(buffer, "typed-array buffer")?;
                let ab = rs.handle(array_buffer, "typed-array buffer object")?;
                if kind_of(realm, buffer) != Some(SnapKind::Bytes)
                    || !is_objectish(kind_of(realm, array_buffer))
                {
                    return Err(SnapError::BadValue("typed-array buffer"));
                }
                let need = (*length as u64) * crate::realm::typed_elem_size(*kind) as u64
                    + u64::from(*byte_offset);
                if need > realm.bytes_len(b).unwrap_or(0) as u64 {
                    return Err(SnapError::BadValue("typed-array view past its buffer"));
                }
                realm.set_typed_buffer(h, b);
                realm.set_typed_array_object(h, ab);
                fill_ext(realm, &rs, h, ext, &kind_of)?;
            }
            SnapCell::Frame(f) => {
                let info = host.function(f.func).ok_or(SnapError::BadFrame(f.func))?;
                let mut regs = f
                    .regs
                    .iter()
                    .map(|v| rs.val(v))
                    .collect::<Result<Vec<_>, _>>()?;
                // The canonical suspended register file is the body's own
                // size (a compiled body's wider file is refilled on entry).
                regs.resize(info.n_regs, NanBox::undefined());
                let frame = VmFrame {
                    func: f.func,
                    pc: f.pc,
                    dst: f.dst,
                    state: f.state,
                    regs,
                    handlers: f.handlers.iter().map(|(t, r)| (*t as usize, *r)).collect(),
                    aux: rs.val(&f.aux)?,
                    resume_fns: (rs.val(&f.resume_fns.0)?, rs.val(&f.resume_fns.1)?),
                    callee: rs.val(&f.callee)?,
                };
                realm.snap_fill_frame(h, frame);
            }
        }
    }

    // Pass 3: integrity levels, then a prototype-cycle check.
    for (cell, h) in snap.cells.iter().zip(&handles) {
        // A view's immutability is read from its buffer object's hidden slot
        // when the view is pointed at it; in pass 2 that object's properties
        // may not have been filled yet, so point it again now that they are.
        if let SnapCell::TypedArray { array_buffer, .. } = cell {
            let ab = rs.handle(array_buffer, "typed-array buffer object")?;
            realm.set_typed_array_object(*h, ab);
        }
        let ext = match cell {
            SnapCell::Object(e)
            | SnapCell::Date { ext: e, .. }
            | SnapCell::Native { ext: e, .. }
            | SnapCell::RegExp { ext: e, .. }
            | SnapCell::Array { ext: e, .. }
            | SnapCell::VmFunction { ext: e, .. }
            | SnapCell::BoundNative { ext: e, .. }
            | SnapCell::Collection { ext: e, .. }
            | SnapCell::Promise { ext: e, .. }
            | SnapCell::TypedArray { ext: e, .. } => e,
            _ => continue,
        };
        match ext.integrity {
            0 => {}
            INTEGRITY_NON_EXTENSIBLE => realm.prevent_extensions(*h),
            INTEGRITY_SEALED => realm.seal_object(*h),
            INTEGRITY_FROZEN => {
                realm.freeze_object(*h);
            }
            _ => return Err(SnapError::BadValue("integrity level")),
        }
    }
    let limit = handles.len() + 64;
    for h in &handles {
        let mut cur = realm.object_proto(*h);
        let mut steps = 0;
        while let Some(p) = cur {
            steps += 1;
            if steps > limit || p == *h {
                return Err(SnapError::ProtoCycle);
            }
            cur = realm.object_proto(p);
        }
    }
    crate::object::bump_proto_epoch();
    // Pass 4: a `FinalizationRegistry`'s cells are heap objects (a `Map` from
    // a weak box holding the target to the held value and token), but the
    // realm's list of target boxes is not: list the restored ones, so a
    // target that dies here has its cleanup run.
    for (cell, h) in snap.cells.iter().zip(&handles) {
        if matches!(cell, SnapCell::Object(_)) {
            realm.relist_finalization_cells(*h);
        }
    }

    let roots = snap
        .roots
        .iter()
        .map(|i| rs.handle_at(*i))
        .collect::<Result<Vec<_>, _>>()?;
    let globals = snap
        .globals
        .iter()
        .map(|g| Ok((g.name.clone(), rs.val(&g.value)?, g.kind)))
        .collect::<Result<Vec<_>, SnapError>>()?;
    let timers = snap
        .timers
        .iter()
        .map(|t| {
            Ok(HostTimer {
                id: t.id,
                remaining: t.remaining,
                delay: t.delay,
                period: t.period,
                refed: t.refed,
                callback: rs.val(&t.callback)?,
                args: t
                    .args
                    .iter()
                    .map(|a| rs.val(a))
                    .collect::<Result<Vec<_>, SnapError>>()?,
            })
        })
        .collect::<Result<Vec<_>, SnapError>>()?;
    Ok(Restored {
        roots,
        globals,
        timers,
    })
}

/// The private-name brand remapping of one restore (see [`restore_full`]).
struct BrandRemap {
    /// snapshot brand id → this process's fresh id
    map: BTreeMap<u64, u64>,
}

/// Splits a private-name storage string `"\0#name@v<id><rest>"` into its
/// prefix (through `@v`), brand id and the rest (kind tag, accessor suffix).
fn private_name_parts(s: &str) -> Option<(&str, u64, &str)> {
    if !s.starts_with("\0#") {
        return None;
    }
    let at = s.rfind("@v")?;
    let tail = &s[at + 2..];
    let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 20 {
        return None;
    }
    let id = tail[..digits].parse().ok()?;
    Some((&s[..at + 2], id, &tail[digits..]))
}

impl BrandRemap {
    fn for_snapshot(snap: &Snapshot) -> Self {
        let mut ids = alloc::collections::BTreeSet::new();
        let mut note = |s: &str| {
            if let Some((_, id, _)) = private_name_parts(s) {
                ids.insert(id);
            }
        };
        for c in &snap.cells {
            if let SnapCell::Str(b) = c
                && let Ok(t) = core::str::from_utf8(b)
            {
                note(t);
            }
            if let Some(e) = cell_ext(c) {
                for p in &e.props {
                    if let SnapKey::Str(k) = &p.key {
                        note(k);
                    }
                }
            }
        }
        BrandRemap {
            map: ids
                .into_iter()
                .map(|id| (id, crate::nbvm::fresh_private_name_id()))
                .collect(),
        }
    }

    /// `s` with its brand id remapped, when it is a private name.
    fn text(&self, s: &str) -> Option<String> {
        let (prefix, id, rest) = private_name_parts(s)?;
        let new = self.map.get(&id)?;
        Some(alloc::format!("{prefix}{new}{rest}"))
    }

    /// [`text`](Self::text) over WTF-8 string-cell bytes.
    fn bytes(&self, b: &[u8]) -> Option<Vec<u8>> {
        if self.map.is_empty() {
            return None;
        }
        self.text(core::str::from_utf8(b).ok()?)
            .map(String::into_bytes)
    }
}

/// The object part of a cell, if it has one.
fn cell_ext(c: &SnapCell) -> Option<&Ext> {
    match c {
        SnapCell::Object(e)
        | SnapCell::Date { ext: e, .. }
        | SnapCell::Native { ext: e, .. }
        | SnapCell::RegExp { ext: e, .. }
        | SnapCell::Array { ext: e, .. }
        | SnapCell::VmFunction { ext: e, .. }
        | SnapCell::BoundNative { ext: e, .. }
        | SnapCell::Collection { ext: e, .. }
        | SnapCell::Promise { ext: e, .. }
        | SnapCell::TypedArray { ext: e, .. } => Some(e),
        _ => None,
    }
}

/// Applies an [`Ext`] (own properties and prototype) to the restored `h`.
fn fill_ext(
    realm: &mut Realm,
    rs: &Rest<'_>,
    h: Handle,
    ext: &Ext,
    kind_of: &dyn Fn(&Realm, &SnapVal) -> Option<SnapKind>,
) -> Result<(), SnapError> {
    if !ext.props.is_empty() {
        let t = realm
            .snap_props_target(h)
            .ok_or(SnapError::BadValue("properties on a cell that holds none"))?;
        for p in &ext.props {
            let key = match &p.key {
                SnapKey::Str(s) => rs.brands.text(s).unwrap_or_else(|| s.clone()),
                SnapKey::Sym(i) => {
                    let sh = rs.handle_at(*i)?;
                    let (_, id) = realm
                        .symbol_at(sh)
                        .ok_or(SnapError::BadValue("symbol key names no symbol"))?;
                    alloc::format!("{}{id}", crate::shape::SYMBOL_KEY_PREFIX)
                }
            };
            let (hidden, nonconfig) = (p.flags & PROP_HIDDEN != 0, p.flags & PROP_NONCONFIG != 0);
            match &p.value {
                PropVal::Data(v) => {
                    let v = rs.val(v)?;
                    realm.snap_put_data(
                        t,
                        &key,
                        v,
                        hidden,
                        p.flags & PROP_READONLY != 0,
                        nonconfig,
                    );
                }
                PropVal::Accessor(g, s) => {
                    let (g, s) = (rs.val(g)?, rs.val(s)?);
                    realm.snap_put_accessor(t, &key, g, s, hidden, nonconfig);
                }
            }
        }
        // (Written straight into the auxiliary object: an array's side bits
        // learn of an index marker from it.)
        realm.refresh_array_host_indices(h);
    }
    if let Some(proto) = &ext.proto {
        let want = match proto {
            SnapVal::Null => None,
            SnapVal::Ref(_) => {
                if !is_objectish(kind_of(realm, proto)) {
                    return Err(SnapError::BadValue("prototype"));
                }
                Some(rs.handle(proto, "prototype")?)
            }
            _ => return Err(SnapError::BadValue("prototype")),
        };
        if realm.object_proto(h) != want {
            realm.set_object_proto(h, want);
        }
    }
    Ok(())
}

/// A readable rendering of an intrinsic path (for error messages).
#[must_use]
pub fn path_text(path: &[PathSeg]) -> String {
    let mut s = String::new();
    for seg in path {
        match seg {
            PathSeg::Root(r) => s.push_str(r),
            PathSeg::Key(k) => {
                s.push('.');
                s.push_str(&k.replace('\0', "\\0"));
            }
            PathSeg::Getter(k) => {
                s.push_str(".get ");
                s.push_str(k);
            }
            PathSeg::Setter(k) => {
                s.push_str(".set ");
                s.push_str(k);
            }
            PathSeg::Proto => s.push_str(".[[Prototype]]"),
        }
    }
    s
}

// --- the KSNP codec --------------------------------------------------------

/// `KSNP` — the on-disk heap-snapshot magic.
const MAGIC: &[u8; 4] = b"KSNP";
/// Format version (in the [`crate::artifact`] envelope).
///
/// | version | change |
/// |---|---|
/// | 2 | a `func_count` bound in the header (SNAP-2) |
/// | 4 | tag 5 (tree-walker AST closures) retired |
/// | 5 | the common artifact envelope (byte order, flags, length, checksum); every cell kind round-trips or is refused; property attributes, prototypes and integrity on every object-like cell; Symbol keys; holes/TDZ; suspended frames; pending reactions; weak collections; shared buffers; intrinsic paths |
/// | 6 | a **globals** section after the cells: `u32` count, then per binding its name, kind (`GLOBAL_*`) and value ([`Snapshot::globals`]) |
/// | 6 | (additive) a growable shared block's `Bytes` record: tag byte 2 where the shared flag goes, then its reserved capacity (`u64`), so a restored growable `SharedArrayBuffer` can grow to its `maxByteLength` |
/// | 6 + flag 1 | [`FLAG_TIMERS`]: a **timers** section after the globals: `u32` count, then per timer its id (`u64`), remaining ms and delay (`f64`s), period (`u8` tag + `f64`), ref'd (`u8`), callback value and argument values ([`Snapshot::timers`]); additive — written only when there are timers |
const VERSION: u16 = 6;

struct W {
    out: Vec<u8>,
    order: ByteOrder,
}

impl W {
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.out.push(u8::from(v));
    }
    fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&self.order.u16_bytes(v));
    }
    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&self.order.u32_bytes(v));
    }
    fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&self.order.u64_bytes(v));
    }
    fn f64(&mut self, v: f64) {
        self.out
            .extend_from_slice(&self.order.u64_bytes(v.to_bits()));
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.out.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn val(&mut self, v: &SnapVal) {
        match v {
            SnapVal::Undefined => self.u8(0),
            SnapVal::Null => self.u8(1),
            SnapVal::Bool(b) => {
                self.u8(2);
                self.bool(*b);
            }
            SnapVal::Number(n) => {
                self.u8(3);
                self.f64(*n);
            }
            SnapVal::Ref(i) => {
                self.u8(4);
                self.u32(*i as u32);
            }
            SnapVal::Hole => self.u8(5),
            SnapVal::Empty => self.u8(6),
            SnapVal::Tdz => self.u8(7),
        }
    }
    fn ext(&mut self, e: &Ext) {
        self.u32(e.props.len() as u32);
        for p in &e.props {
            match &p.key {
                SnapKey::Str(s) => {
                    self.u8(0);
                    self.str(s);
                }
                SnapKey::Sym(i) => {
                    self.u8(1);
                    self.u32(*i as u32);
                }
            }
            match &p.value {
                PropVal::Data(v) => {
                    self.u8(0);
                    self.val(v);
                }
                PropVal::Accessor(g, s) => {
                    self.u8(1);
                    self.val(g);
                    self.val(s);
                }
            }
            self.u8(p.flags);
        }
        match &e.proto {
            None => self.u8(0),
            Some(v) => {
                self.u8(1);
                self.val(v);
            }
        }
        self.u8(e.integrity);
    }
    fn vals(&mut self, vs: &[SnapVal]) {
        self.u32(vs.len() as u32);
        for v in vs {
            self.val(v);
        }
    }
}

/// Serializes a [`Snapshot`] to a `KSNP` artifact in this host's byte order —
/// the on-disk heap-snapshot artifact.
#[must_use]
pub fn serialize(snap: &Snapshot) -> Vec<u8> {
    serialize_in(snap, ByteOrder::native())
}

/// [`serialize`] in a chosen byte order (a cross-host artifact; the store's
/// conversion tests).
#[must_use]
pub fn serialize_in(snap: &Snapshot, order: ByteOrder) -> Vec<u8> {
    let mut w = W {
        out: Vec::new(),
        order,
    };
    w.u32(snap.roots.len() as u32);
    for r in &snap.roots {
        w.u32(*r as u32);
    }
    w.u32(snap.cells.len() as u32);
    for cell in &snap.cells {
        match cell {
            SnapCell::Str(s) => {
                w.u8(0);
                w.bytes(s);
            }
            SnapCell::Array {
                elems,
                sparse_len,
                ext,
            } => {
                w.u8(1);
                w.vals(elems);
                match sparse_len {
                    None => w.u8(0),
                    Some(n) => {
                        w.u8(1);
                        w.u32(*n);
                    }
                }
                w.ext(ext);
            }
            SnapCell::Object(ext) => {
                w.u8(2);
                w.ext(ext);
            }
            SnapCell::Date { ms, ext } => {
                w.u8(3);
                w.f64(*ms);
                w.ext(ext);
            }
            SnapCell::BigInt(d) => {
                w.u8(4);
                w.str(d);
            }
            SnapCell::Box(v) => {
                w.u8(5);
                w.val(v);
            }
            SnapCell::Collection {
                is_set,
                is_weak,
                entries,
                iters,
                epoch,
                ext,
            } => {
                w.u8(6);
                w.bool(*is_set);
                w.bool(*is_weak);
                w.u32(entries.len() as u32);
                for (k, v) in entries {
                    w.val(k);
                    w.val(v);
                }
                w.u32(*iters);
                w.u32(*epoch);
                w.ext(ext);
            }
            SnapCell::Promise {
                status,
                value,
                already_resolved,
                reactions,
                ext,
            } => {
                w.u8(7);
                w.u8(*status);
                w.val(value);
                w.bool(*already_resolved);
                w.u32(reactions.len() as u32);
                for r in reactions {
                    w.val(&r.on_fulfilled);
                    w.val(&r.on_rejected);
                    w.val(&r.result);
                    w.bool(r.finally);
                    w.bool(r.resume);
                    match &r.cap {
                        None => w.u8(0),
                        Some((a, b)) => {
                            w.u8(1);
                            w.val(a);
                            w.val(b);
                        }
                    }
                }
                w.ext(ext);
            }
            SnapCell::Proxy {
                target,
                handler,
                revoked,
            } => {
                w.u8(8);
                w.val(target);
                w.val(handler);
                w.bool(*revoked);
            }
            SnapCell::RegExp {
                source,
                flags,
                last_index,
                ext,
            } => {
                w.u8(9);
                w.bytes(source);
                w.str(flags);
                w.u32(*last_index as u32);
                w.ext(ext);
            }
            SnapCell::Symbol {
                description,
                registry_key,
            } => {
                w.u8(10);
                w.str(description);
                match registry_key {
                    None => w.u8(0),
                    Some(k) => {
                        w.u8(1);
                        w.str(k);
                    }
                }
            }
            SnapCell::Bytes {
                data,
                shared,
                reserve,
            } => {
                w.u8(11);
                w.bytes(data);
                // 0 / 1: (not) shared; 2: shared and growable, its
                // reserve after.
                if *shared && *reserve > 0 {
                    w.u8(2);
                    w.u64(*reserve);
                } else {
                    w.bool(*shared);
                }
            }
            SnapCell::TypedArray {
                buffer,
                array_buffer,
                byte_offset,
                length,
                kind,
                ext,
            } => {
                w.u8(12);
                w.val(buffer);
                w.val(array_buffer);
                w.u32(*byte_offset);
                w.u32(*length);
                w.u8(*kind);
                w.ext(ext);
            }
            SnapCell::VmFunction {
                func_id,
                captures,
                ext,
            } => {
                w.u8(13);
                w.u32(*func_id);
                w.vals(captures);
                w.ext(ext);
            }
            SnapCell::Native { id, ext } => {
                w.u8(14);
                w.u16(*id);
                w.ext(ext);
            }
            SnapCell::BoundNative { id, target, ext } => {
                w.u8(15);
                w.u16(*id);
                w.val(target);
                w.ext(ext);
            }
            SnapCell::Frame(f) => {
                w.u8(16);
                w.u32(f.func);
                w.u32(f.pc);
                w.u16(f.dst);
                w.u8(f.state);
                w.vals(&f.regs);
                w.u32(f.handlers.len() as u32);
                for (t, r) in &f.handlers {
                    w.u32(*t);
                    w.u16(*r);
                }
                w.val(&f.aux);
                w.val(&f.resume_fns.0);
                w.val(&f.resume_fns.1);
                w.val(&f.callee);
            }
            SnapCell::Intrinsic(path) => {
                w.u8(17);
                w.u32(path.len() as u32);
                for seg in path {
                    match seg {
                        PathSeg::Root(s) => {
                            w.u8(0);
                            w.str(s);
                        }
                        PathSeg::Key(s) => {
                            w.u8(1);
                            w.str(s);
                        }
                        PathSeg::Getter(s) => {
                            w.u8(2);
                            w.str(s);
                        }
                        PathSeg::Setter(s) => {
                            w.u8(3);
                            w.str(s);
                        }
                        PathSeg::Proto => w.u8(4),
                    }
                }
            }
        }
    }
    w.u32(snap.globals.len() as u32);
    for g in &snap.globals {
        w.str(&g.name);
        w.u8(g.kind);
        w.val(&g.value);
    }
    let mut flags = 0;
    if !snap.timers.is_empty() {
        flags |= FLAG_TIMERS;
        w.u32(snap.timers.len() as u32);
        for t in &snap.timers {
            w.u64(t.id);
            w.f64(t.remaining);
            w.f64(t.delay);
            match t.period {
                Some(p) => {
                    w.u8(1);
                    w.f64(p);
                }
                None => w.u8(0),
            }
            w.bool(t.refed);
            w.val(&t.callback);
            w.vals(&t.args);
        }
    }
    artifact::seal(MAGIC, order, VERSION, flags, &w.out)
}

/// A cursor that reads fields in the artifact's byte order, erroring on
/// truncation.
struct R<'a> {
    b: &'a [u8],
    p: usize,
    order: ByteOrder,
}

impl R<'_> {
    /// Bytes left unread. Caps untrusted count fields: each serialized element
    /// costs at least one byte, so a reservation can never legitimately exceed
    /// what remains (a hostile `0xFFFFFFFF` count becomes a small reservation
    /// the per-element loop then rejects with `Truncated`).
    fn remaining(&self) -> usize {
        self.b.len().saturating_sub(self.p)
    }
    fn take(&mut self, n: usize) -> Result<&[u8], SnapError> {
        let end = self.p.checked_add(n).ok_or(SnapError::Truncated)?;
        let s = self.b.get(self.p..end).ok_or(SnapError::Truncated)?;
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, SnapError> {
        Ok(self.take(1)?[0])
    }
    fn bool(&mut self) -> Result<bool, SnapError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            t => Err(SnapError::BadTag(t)),
        }
    }
    fn u16(&mut self) -> Result<u16, SnapError> {
        let o = self.order;
        let b = self.take(2)?;
        Ok(o.read_u16([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, SnapError> {
        let o = self.order;
        let b = self.take(4)?;
        Ok(o.read_u32([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, SnapError> {
        let o = self.order;
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(o.read_u64(a))
    }
    fn f64(&mut self) -> Result<f64, SnapError> {
        Ok(f64::from_bits(self.u64()?))
    }
    fn count(&mut self) -> Result<usize, SnapError> {
        Ok(self.u32()? as usize)
    }
    fn bytes(&mut self) -> Result<Vec<u8>, SnapError> {
        let n = self.count()?;
        Ok(self.take(n)?.to_vec())
    }
    fn string(&mut self) -> Result<String, SnapError> {
        String::from_utf8(self.bytes()?).map_err(|_| SnapError::BadString)
    }
    fn val(&mut self) -> Result<SnapVal, SnapError> {
        Ok(match self.u8()? {
            0 => SnapVal::Undefined,
            1 => SnapVal::Null,
            2 => SnapVal::Bool(self.bool()?),
            3 => SnapVal::Number(self.f64()?),
            4 => SnapVal::Ref(self.count()?),
            5 => SnapVal::Hole,
            6 => SnapVal::Empty,
            7 => SnapVal::Tdz,
            t => return Err(SnapError::BadTag(t)),
        })
    }
    fn vals(&mut self) -> Result<Vec<SnapVal>, SnapError> {
        let n = self.count()?;
        let mut v = Vec::with_capacity(n.min(self.remaining()));
        for _ in 0..n {
            v.push(self.val()?);
        }
        Ok(v)
    }
    fn ext(&mut self) -> Result<Ext, SnapError> {
        let n = self.count()?;
        let mut props = Vec::with_capacity(n.min(self.remaining() / 3));
        for _ in 0..n {
            let key = match self.u8()? {
                0 => SnapKey::Str(self.string()?),
                1 => SnapKey::Sym(self.count()?),
                t => return Err(SnapError::BadTag(t)),
            };
            let value = match self.u8()? {
                0 => PropVal::Data(self.val()?),
                1 => PropVal::Accessor(self.val()?, self.val()?),
                t => return Err(SnapError::BadTag(t)),
            };
            let flags = self.u8()?;
            if flags & !(PROP_HIDDEN | PROP_READONLY | PROP_NONCONFIG) != 0 {
                return Err(SnapError::BadTag(flags));
            }
            props.push(SnapProp { key, value, flags });
        }
        let proto = match self.u8()? {
            0 => None,
            1 => Some(self.val()?),
            t => return Err(SnapError::BadTag(t)),
        };
        let integrity = self.u8()?;
        if integrity > INTEGRITY_FROZEN {
            return Err(SnapError::BadTag(integrity));
        }
        Ok(Ext {
            props,
            proto,
            integrity,
        })
    }
}

/// Reloads a [`Snapshot`] from a `KSNP` artifact (either byte order), checking
/// the envelope (version, length, checksum), every record, that nothing
/// trails the last one, and that every reference names a cell
/// ([`verify`]).
///
/// # Errors
/// [`SnapError`] for a bad header, corruption, truncation, a bad tag, or a
/// dangling reference.
pub fn deserialize(bytes: &[u8]) -> Result<Snapshot, SnapError> {
    let (h, payload) = artifact::open(bytes, MAGIC, VERSION, FLAG_TIMERS)?;
    let snap = decode_payload(payload, h.order, h.flags)?;
    verify(&snap)?;
    Ok(snap)
}

/// The byte order a `KSNP` artifact was written in (envelope check only).
///
/// # Errors
/// [`SnapError`] when the envelope is not a readable `KSNP` one.
pub fn artifact_order(bytes: &[u8]) -> Result<ByteOrder, SnapError> {
    Ok(artifact::open(bytes, MAGIC, VERSION, FLAG_TIMERS)?.0.order)
}

fn decode_payload(payload: &[u8], order: ByteOrder, flags: u32) -> Result<Snapshot, SnapError> {
    let mut r = R {
        b: payload,
        p: 0,
        order,
    };
    let n_roots = r.count()?;
    let mut roots = Vec::with_capacity(n_roots.min(r.remaining() / 4));
    for _ in 0..n_roots {
        roots.push(r.count()?);
    }
    let n_cells = r.count()?;
    let mut cells = Vec::with_capacity(n_cells.min(r.remaining()));
    for _ in 0..n_cells {
        let cell = match r.u8()? {
            0 => SnapCell::Str(r.bytes()?),
            1 => {
                let elems = r.vals()?;
                let sparse_len = match r.u8()? {
                    0 => None,
                    1 => Some(r.u32()?),
                    t => return Err(SnapError::BadTag(t)),
                };
                SnapCell::Array {
                    elems,
                    sparse_len,
                    ext: r.ext()?,
                }
            }
            2 => SnapCell::Object(r.ext()?),
            3 => SnapCell::Date {
                ms: r.f64()?,
                ext: r.ext()?,
            },
            4 => SnapCell::BigInt(r.string()?),
            5 => SnapCell::Box(r.val()?),
            6 => {
                let is_set = r.bool()?;
                let is_weak = r.bool()?;
                let n = r.count()?;
                let mut entries = Vec::with_capacity(n.min(r.remaining() / 2));
                for _ in 0..n {
                    entries.push((r.val()?, r.val()?));
                }
                SnapCell::Collection {
                    is_set,
                    is_weak,
                    entries,
                    iters: r.u32()?,
                    epoch: r.u32()?,
                    ext: r.ext()?,
                }
            }
            7 => {
                let status = r.u8()?;
                if status > 2 {
                    return Err(SnapError::BadTag(status));
                }
                let value = r.val()?;
                let already_resolved = r.bool()?;
                let n = r.count()?;
                let mut reactions = Vec::with_capacity(n.min(r.remaining() / 6));
                for _ in 0..n {
                    let on_fulfilled = r.val()?;
                    let on_rejected = r.val()?;
                    let result = r.val()?;
                    let finally = r.bool()?;
                    let resume = r.bool()?;
                    let cap = match r.u8()? {
                        0 => None,
                        1 => Some((r.val()?, r.val()?)),
                        t => return Err(SnapError::BadTag(t)),
                    };
                    reactions.push(SnapReaction {
                        on_fulfilled,
                        on_rejected,
                        result,
                        finally,
                        resume,
                        cap,
                    });
                }
                SnapCell::Promise {
                    status,
                    value,
                    already_resolved,
                    reactions,
                    ext: r.ext()?,
                }
            }
            8 => SnapCell::Proxy {
                target: r.val()?,
                handler: r.val()?,
                revoked: r.bool()?,
            },
            9 => SnapCell::RegExp {
                source: r.bytes()?,
                flags: r.string()?,
                last_index: r.count()?,
                ext: r.ext()?,
            },
            10 => {
                let description = r.string()?;
                let registry_key = match r.u8()? {
                    0 => None,
                    1 => Some(r.string()?),
                    t => return Err(SnapError::BadTag(t)),
                };
                SnapCell::Symbol {
                    description,
                    registry_key,
                }
            }
            11 => {
                let data = r.bytes()?;
                let (shared, reserve) = match r.u8()? {
                    0 => (false, 0),
                    1 => (true, 0),
                    2 => (true, r.u64()?),
                    t => return Err(SnapError::BadTag(t)),
                };
                SnapCell::Bytes {
                    data,
                    shared,
                    reserve,
                }
            }
            12 => SnapCell::TypedArray {
                buffer: r.val()?,
                array_buffer: r.val()?,
                byte_offset: r.u32()?,
                length: r.u32()?,
                kind: r.u8()?,
                ext: r.ext()?,
            },
            13 => SnapCell::VmFunction {
                func_id: r.u32()?,
                captures: r.vals()?,
                ext: r.ext()?,
            },
            14 => SnapCell::Native {
                id: r.u16()?,
                ext: r.ext()?,
            },
            15 => SnapCell::BoundNative {
                id: r.u16()?,
                target: r.val()?,
                ext: r.ext()?,
            },
            16 => {
                let func = r.u32()?;
                let pc = r.u32()?;
                let dst = r.u16()?;
                let state = r.u8()?;
                let regs = r.vals()?;
                let n = r.count()?;
                let mut handlers = Vec::with_capacity(n.min(r.remaining() / 6));
                for _ in 0..n {
                    handlers.push((r.u32()?, r.u16()?));
                }
                SnapCell::Frame(Box::new(SnapFrame {
                    func,
                    pc,
                    dst,
                    state,
                    regs,
                    handlers,
                    aux: r.val()?,
                    resume_fns: (r.val()?, r.val()?),
                    callee: r.val()?,
                }))
            }
            17 => {
                let n = r.count()?;
                let mut path = Vec::with_capacity(n.min(r.remaining()));
                for _ in 0..n {
                    path.push(match r.u8()? {
                        0 => PathSeg::Root(r.string()?),
                        1 => PathSeg::Key(r.string()?),
                        2 => PathSeg::Getter(r.string()?),
                        3 => PathSeg::Setter(r.string()?),
                        4 => PathSeg::Proto,
                        t => return Err(SnapError::BadTag(t)),
                    });
                }
                SnapCell::Intrinsic(path)
            }
            t => return Err(SnapError::BadTag(t)),
        };
        cells.push(cell);
    }
    let n_globals = r.count()?;
    // Each binding is at least a 4-byte name length, a kind and a value tag.
    let mut globals = Vec::with_capacity(n_globals.min(r.remaining() / 6));
    for _ in 0..n_globals {
        let name = r.string()?;
        let kind = r.u8()?;
        if kind > GLOBAL_CONST {
            return Err(SnapError::BadTag(kind));
        }
        let value = r.val()?;
        globals.push(SnapGlobal { name, value, kind });
    }
    let mut timers = Vec::new();
    if flags & FLAG_TIMERS != 0 {
        let n = r.count()?;
        // Each timer is at least 30 bytes (id, two times, tags, a value).
        timers.reserve(n.min(r.remaining() / 30));
        for _ in 0..n {
            let id = r.u64()?;
            let remaining = r.f64()?;
            let delay = r.f64()?;
            let period = match r.u8()? {
                0 => None,
                1 => Some(r.f64()?),
                t => return Err(SnapError::BadTag(t)),
            };
            let refed = r.bool()?;
            let callback = r.val()?;
            let args = r.vals()?;
            timers.push(SnapTimer {
                id,
                remaining,
                delay,
                period,
                refed,
                callback,
                args,
            });
        }
    }
    if r.remaining() != 0 {
        return Err(SnapError::TrailingBytes);
    }
    Ok(Snapshot {
        cells,
        roots,
        globals,
        timers,
    })
}

/// Rewrites a `KSNP` artifact in this host's byte order (a no-op copy when it
/// already is) — the one-time conversion a store applies to an artifact a host
/// of the other order wrote.
///
/// # Errors
/// [`SnapError`] when `bytes` is not a valid artifact.
pub fn to_native(bytes: &[u8]) -> Result<Vec<u8>, SnapError> {
    Ok(serialize(&deserialize(bytes)?))
}

pub use store::{ArtifactStore, address_hex, content_address, host_keyed_address, host_tag};

/// Content-addressed store for serialized snapshots (`ROADMAP.md` §2.3): a
/// snapshot's bytes are keyed by a stable hash of their own content, so identical
/// snapshots deduplicate to a single entry and the key doubles as an integrity
/// tag (a fetch can re-verify the bytes still hash to the address they were asked
/// for). Pure, `alloc`-only Rust — the address is deterministic across runs and
/// runtimes (no `Date`/`Random`).
pub mod store {
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    /// The content address of `bytes`: an FNV-1a 64-bit hash. Deterministic, so
    /// the same content always maps to the same address.
    #[must_use]
    pub fn content_address(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV offset basis
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
        }
        h
    }

    /// The current host's tag: its pointer width, byte order, and architecture
    /// family. A host-native snapshot is only valid on a matching host (it would
    /// need byte-swap/width conversion otherwise), so artifacts are keyed per host.
    /// Stable for a given build target.
    #[must_use]
    pub fn host_tag() -> u32 {
        let ptr_bits = (core::mem::size_of::<usize>() as u32) & 0xff; // 32 or 64
        let little_endian = u32::from(cfg!(target_endian = "little"));
        let arch: u32 = if cfg!(target_arch = "x86_64") {
            1
        } else if cfg!(target_arch = "aarch64") {
            2
        } else if cfg!(target_arch = "x86") {
            3
        } else {
            0
        };
        (ptr_bits << 8) | (little_endian << 4) | arch
    }

    /// A **host-qualified** address: the content hash of `key_source` (e.g. a
    /// program's source) mixed with `host_tag`, so the same source keyed for two
    /// hosts that differ in byte order or pointer width resolves to *different*
    /// addresses — a host-native artifact never aliases another host's.
    #[must_use]
    pub fn host_keyed_address(key_source: &[u8], host_tag: u32) -> u64 {
        let mut h = content_address(key_source);
        for b in host_tag.to_le_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
        }
        h
    }

    /// Renders a content address as 16 lowercase hex digits (e.g. for a filename
    /// in an on-disk store).
    #[must_use]
    pub fn address_hex(addr: u64) -> String {
        let mut s = String::with_capacity(16);
        for i in (0..16).rev() {
            let nib = (addr >> (i * 4)) & 0xf;
            // `nib` is 0..=15, always a valid hex digit.
            s.push(char::from_digit(nib as u32, 16).unwrap_or('0'));
        }
        s
    }

    /// An in-memory content-addressed store of serialized snapshot artifacts.
    #[derive(Default)]
    pub struct ArtifactStore {
        objects: BTreeMap<u64, Vec<u8>>,
    }

    impl ArtifactStore {
        /// Creates an empty store.
        #[must_use]
        pub fn new() -> Self {
            Self::default()
        }

        /// Stores `bytes` under their content address and returns it. Storing the
        /// same content again is idempotent — deduplicated to one entry.
        pub fn put(&mut self, bytes: Vec<u8>) -> u64 {
            let addr = content_address(&bytes);
            self.objects.entry(addr).or_insert(bytes);
            addr
        }

        /// Fetches the bytes stored at `addr`, if present.
        #[must_use]
        pub fn get(&self, addr: u64) -> Option<&[u8]> {
            self.objects.get(&addr).map(Vec::as_slice)
        }

        /// Stores `artifact` under the host-qualified address of `key_source` (e.g.
        /// the program source) for `host_tag`, returning that address — so the same
        /// source resolves to a different artifact per host.
        pub fn put_for_host(&mut self, key_source: &[u8], host_tag: u32, artifact: Vec<u8>) -> u64 {
            let addr = host_keyed_address(key_source, host_tag);
            self.objects.entry(addr).or_insert(artifact);
            addr
        }

        /// Fetches the artifact for `key_source` on `host_tag`, if one was stored —
        /// a lookup that misses cleanly for a host the artifact wasn't built for.
        #[must_use]
        pub fn get_for_host(&self, key_source: &[u8], host_tag: u32) -> Option<&[u8]> {
            self.get(host_keyed_address(key_source, host_tag))
        }

        /// Fetches the bytes at `addr`, re-verifying they still hash to it — so a
        /// corrupted or forged entry returns `None` instead of bad data.
        #[must_use]
        pub fn get_verified(&self, addr: u64) -> Option<&[u8]> {
            let b = self.objects.get(&addr)?;
            (content_address(b) == addr).then_some(b.as_slice())
        }

        /// Whether an artifact is stored at `addr`.
        #[must_use]
        pub fn contains(&self, addr: u64) -> bool {
            self.objects.contains_key(&addr)
        }

        /// Number of distinct artifacts held.
        #[must_use]
        pub fn len(&self) -> usize {
            self.objects.len()
        }

        /// Whether the store holds no artifacts.
        #[must_use]
        pub fn is_empty(&self) -> bool {
            self.objects.is_empty()
        }
    }
}

#[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
pub use mmap::restore_file;

/// The file-backed snapshot reload path for heap snapshots: a `KSNP` artifact is
/// read into an owned buffer and deserialized, then restored.
#[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
mod mmap {
    use super::{deserialize, restore};
    use crate::heap::Handle;
    use crate::realm::Realm;
    use alloc::vec::Vec;

    /// Reloads the snapshot at `path` from disk and restores it into `realm`,
    /// returning the new root handles.
    ///
    /// Snapshots are treated as untrusted input, so the file is read into an
    /// owned `Vec<u8>` rather than memory-mapped: the deserializer copies the
    /// bytes into owned structs regardless, so zero-copy buys nothing here, and
    /// reading up front avoids the SIGBUS hazard a concurrent truncation of an
    /// active mapping would cause (a fault `catch_unwind` cannot intercept).
    ///
    /// # Errors
    /// `io::Error` on a failed open/read, or `InvalidData` wrapping the
    /// [`SnapError`](super::SnapError) if the bytes don't deserialize.
    pub fn restore_file(realm: &mut Realm, path: &str) -> std::io::Result<Vec<Handle>> {
        let bytes = std::fs::read(path)?;
        if bytes.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "empty snapshot",
            ));
        }
        let snap = deserialize(&bytes).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, alloc::format!("{e:?}"))
        })?;
        restore(realm, &snap).map_err(|e| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, alloc::format!("{e:?}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The brand id of a private-name string.
    fn brand_of(s: &str) -> u64 {
        private_name_parts(s).expect("a private name").1
    }

    #[test]
    fn private_brands_are_remapped_on_restore() {
        // A snapshot from another process carries a brand id this process has
        // not minted yet — and would, a few classes from now.
        let future = crate::nbvm::fresh_private_name_id() + 5;
        let name = alloc::format!("\0#x@v{future}f");
        let getter = alloc::format!("\0#m@v{future}a:g");
        let snap = Snapshot {
            cells: alloc::vec![
                SnapCell::Str(name.clone().into_bytes()),
                SnapCell::Object(Ext {
                    props: alloc::vec![
                        SnapProp {
                            key: SnapKey::Str(name.clone()),
                            value: PropVal::Data(SnapVal::Number(1.0)),
                            flags: PROP_HIDDEN,
                        },
                        SnapProp {
                            key: SnapKey::Str(getter.clone()),
                            value: PropVal::Data(SnapVal::Null),
                            flags: PROP_HIDDEN,
                        },
                    ],
                    ..Ext::default()
                }),
            ],
            roots: alloc::vec![0, 1],
            ..Snapshot::default()
        };
        let mut r = Realm::new();
        let roots = restore(&mut r, &snap).expect("restore");
        let renamed = r.to_display_string(NanBox::handle(roots[0].to_raw()));
        let id = brand_of(&renamed);
        assert_ne!(id, future, "the brand was not remapped");
        assert!(renamed.starts_with("\0#x@v") && renamed.ends_with('f'));
        // The object's keys (the accessor part's suffix included) follow the
        // string: one consistent remapping.
        let o = r.snap_props(roots[1]).expect("object");
        assert!(o.get(&renamed).is_some() && o.get(&name).is_none());
        assert!(o.get(&alloc::format!("\0#m@v{id}a:g")).is_some());
        // The new id is spent: nothing this process mints later reuses it.
        for _ in 0..16 {
            assert_ne!(crate::nbvm::fresh_private_name_id(), id);
        }
        // Not a private name: untouched.
        assert_eq!(private_name_parts("\0#x"), None);
        assert_eq!(private_name_parts("x@v1"), None);
    }

    #[test]
    fn round_trips_a_byte_store() {
        let mut realm = Realm::new();
        let bytes = realm.new_bytes(alloc::vec![0u8, 1, 2, 250, 255]);
        let snap = capture(&mut realm, &[bytes]).unwrap();
        // Serialize → deserialize → restore into a fresh realm.
        let bin = serialize(&snap);
        let snap2 = deserialize(&bin).expect("decode");
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &snap2).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(
            realm2.plain_bytes_at(roots[0]),
            Some(&[0u8, 1, 2, 250, 255][..])
        );
    }

    /// A growable shared block restores with the capacity it reserved, so
    /// it can still grow to its maximum; a fixed one round-trips as before.
    #[test]
    fn round_trips_a_growable_shared_block() {
        let mut realm = Realm::new();
        let grow = realm.try_new_shared_bytes(4, 64).unwrap();
        realm.bytes_at_mut(grow).unwrap().write(0, &[1, 2, 3, 4]);
        let fixed = realm.new_shared_bytes(3);
        let snap = capture(&mut realm, &[grow, fixed]).unwrap();
        let snap2 = deserialize(&serialize(&snap)).expect("decode");
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &snap2).unwrap();
        let block = |r: &Realm, h| r.shared_block_at(h).expect("a shared block");
        let g = block(&realm2, roots[0]);
        assert_eq!(g.len(), 4);
        assert_eq!(g.capacity(), 64);
        assert_eq!(g.to_vec(0, 4), Some(alloc::vec![1, 2, 3, 4]));
        assert!(g.grow(64), "grows to its maximum after a restore");
        let f = block(&realm2, roots[1]);
        assert_eq!((f.len(), f.capacity()), (3, 8));
    }

    #[test]
    fn round_trips_an_object_graph() {
        let mut realm = Realm::new();
        // Build a graph: obj { name: "root", n: 42, child: { tag: "leaf" }, list: [1, child] }
        let leaf = realm.new_object();
        let leaf_tag = NanBox::handle(realm.new_string("leaf").to_raw());
        realm.set_property(leaf, "tag", leaf_tag);

        let root = realm.new_object();
        let name = NanBox::handle(realm.new_string("root").to_raw());
        realm.set_property(root, "name", name);
        realm.set_property(root, "n", NanBox::number(42.0));
        realm.set_property(root, "child", NanBox::handle(leaf.to_raw()));
        let list = realm.new_array(alloc::vec![
            NanBox::number(1.0),
            NanBox::handle(leaf.to_raw())
        ]);
        realm.set_property(root, "list", NanBox::handle(list.to_raw()));

        // Capture, then restore into a *fresh* realm.
        let snap = capture(&mut realm, &[root]).unwrap();
        let mut realm2 = Realm::new();
        let roots2 = restore(&mut realm2, &snap).unwrap();
        assert_eq!(roots2.len(), 1);
        let r2 = roots2[0];

        // The restored graph is intact, with new handles.
        assert_eq!(
            realm2.get_property(r2, "n").unwrap().unpack(),
            Unpacked::Number(42.0)
        );
        let name2 = realm2
            .get_property(r2, "name")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(name2)).unwrap(),
            "root"
        );
        let child2 = realm2
            .get_property(r2, "child")
            .unwrap()
            .as_handle()
            .unwrap();
        let tag2 = realm2
            .get_property(Handle::from_raw(child2), "tag")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(realm2.string_value(Handle::from_raw(tag2)).unwrap(), "leaf");
        // The array's element 1 references the SAME restored child object
        // (shared structure preserved, not duplicated).
        let list2 = realm2
            .get_property(r2, "list")
            .unwrap()
            .as_handle()
            .unwrap();
        let elems = realm2.array_elements(Handle::from_raw(list2)).unwrap();
        assert_eq!(elems[0].unpack(), Unpacked::Number(1.0));
        assert_eq!(elems[1].as_handle(), Some(child2));
    }

    #[test]
    fn round_trips_a_cycle() {
        let mut realm = Realm::new();
        // a.self_ = a; a.b = b; b.back = a  (a cycle).
        let a = realm.new_object();
        let b = realm.new_object();
        realm.set_property(a, "self_", NanBox::handle(a.to_raw()));
        realm.set_property(a, "b", NanBox::handle(b.to_raw()));
        realm.set_property(b, "back", NanBox::handle(a.to_raw()));

        let snap = capture(&mut realm, &[a]).unwrap();
        let mut realm2 = Realm::new();
        let a2 = restore(&mut realm2, &snap).unwrap()[0];
        // self-reference and the 2-cycle survive under the new handles.
        assert_eq!(
            realm2.get_property(a2, "self_").unwrap().as_handle(),
            Some(a2.to_raw())
        );
        let b2 = realm2.get_property(a2, "b").unwrap().as_handle().unwrap();
        assert_eq!(
            realm2
                .get_property(Handle::from_raw(b2), "back")
                .unwrap()
                .as_handle(),
            Some(a2.to_raw())
        );
    }

    #[test]
    fn content_address_is_stable_and_distinguishing() {
        use super::store::{address_hex, content_address};
        // Deterministic: equal content → equal address; different → (almost surely)
        // different.
        assert_eq!(content_address(b"hello"), content_address(b"hello"));
        assert_ne!(content_address(b"hello"), content_address(b"hellp"));
        assert_ne!(content_address(b""), content_address(b"\0"));
        // Hex rendering is 16 lowercase digits.
        let h = address_hex(content_address(b"abc"));
        assert_eq!(h.len(), 16);
        assert!(
            h.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    fn artifact_store_dedups_and_verifies() {
        use super::store::{ArtifactStore, content_address};
        let mut store = ArtifactStore::new();
        assert!(store.is_empty());

        // Two identical artifacts collapse to one entry under the same address.
        let a1 = store.put(alloc::vec![1, 2, 3, 4]);
        let a2 = store.put(alloc::vec![1, 2, 3, 4]);
        assert_eq!(a1, a2, "identical content → same address");
        assert_eq!(store.len(), 1, "deduplicated");

        // A different artifact gets its own address.
        let b = store.put(alloc::vec![9, 9, 9]);
        assert_ne!(a1, b);
        assert_eq!(store.len(), 2);

        // Fetch by address round-trips the exact bytes.
        assert_eq!(store.get(a1), Some(&[1, 2, 3, 4][..]));
        assert!(store.contains(b));
        assert_eq!(store.get(content_address(b"absent")), None);

        // A verified fetch confirms the bytes still hash to the requested address.
        assert_eq!(store.get_verified(a1), Some(&[1, 2, 3, 4][..]));
    }

    #[test]
    fn host_keyed_addresses_separate_hosts() {
        use super::store::{ArtifactStore, host_keyed_address, host_tag};
        // The host tag is stable for this build.
        assert_eq!(host_tag(), host_tag());

        // Same source, different host tag → different address; same tag → same.
        let src = b"function f(){ return 1 }";
        let h_native = host_tag();
        let h_other = h_native ^ 0xff; // a hypothetical different host
        assert_ne!(
            host_keyed_address(src, h_native),
            host_keyed_address(src, h_other),
            "a host-native artifact never aliases another host's"
        );
        assert_eq!(
            host_keyed_address(src, h_native),
            host_keyed_address(src, h_native),
            "deterministic per (source, host)"
        );
        // Different source, same host → different address.
        assert_ne!(
            host_keyed_address(src, h_native),
            host_keyed_address(b"other source", h_native)
        );

        // The store resolves a source to a per-host artifact, and misses cleanly
        // for a host it wasn't built for.
        let mut store = ArtifactStore::new();
        let addr = store.put_for_host(src, h_native, alloc::vec![1, 2, 3]);
        assert_eq!(store.get_for_host(src, h_native), Some(&[1, 2, 3][..]));
        assert_eq!(store.get_for_host(src, h_other), None, "wrong host misses");
        assert_eq!(addr, host_keyed_address(src, h_native));
    }

    #[test]
    fn artifact_store_round_trips_a_snapshot() {
        // End-to-end: capture → serialize → store by content address → fetch →
        // deserialize → restore. The reload reproduces the object graph.
        use super::store::ArtifactStore;
        let mut realm = Realm::new();
        let obj = realm.new_object();
        realm.set_property(obj, "x", NanBox::number(7.0));
        let inner = realm.new_array(alloc::vec![NanBox::number(1.0), NanBox::number(2.0)]);
        realm.set_property(obj, "list", NanBox::handle(inner.to_raw()));

        let bytes = serialize(&capture(&mut realm, &[obj]).unwrap());
        let mut store = ArtifactStore::new();
        let addr = store.put(bytes);

        let reloaded = store.get_verified(addr).expect("stored artifact");
        let snap = deserialize(reloaded).expect("deserialize");
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &snap).unwrap();
        let o2 = roots[0];
        assert_eq!(realm2.get_property(o2, "x").unwrap().as_number(), Some(7.0));
        let list = realm2
            .get_property(o2, "list")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(realm2.array_length(Handle::from_raw(list)), Some(2));
    }

    #[test]
    fn round_trips_a_cross_kind_cycle() {
        // A cycle threading three different cell kinds: object → array → object,
        // and object → Map → object. The two-pass restore must rejoin them all to
        // the *same* restored object under fresh handles.
        let mut realm = Realm::new();
        let a = realm.new_object();
        let arr = realm.new_array(alloc::vec![NanBox::handle(a.to_raw())]); // arr[0] = a
        let map = realm.new_collection(false);
        realm.collection_set(map, NanBox::number(1.0), NanBox::handle(a.to_raw())); // map[1] = a
        realm.set_property(a, "arr", NanBox::handle(arr.to_raw()));
        realm.set_property(a, "map", NanBox::handle(map.to_raw()));

        // Through the full serialize → bytes → deserialize → restore path.
        let bytes = serialize(&capture(&mut realm, &[a]).unwrap());
        let mut realm2 = Realm::new();
        let a2 = restore(&mut realm2, &deserialize(&bytes).expect("deserialize")).unwrap()[0];

        // arr[0] and map[1] both point back to the *same* restored `a2`.
        let arr2 = Handle::from_raw(realm2.get_property(a2, "arr").unwrap().as_handle().unwrap());
        assert_eq!(
            realm2.array_elements(arr2).unwrap()[0].as_handle(),
            Some(a2.to_raw()),
            "array element rejoins the cycle"
        );
        let map2 = Handle::from_raw(realm2.get_property(a2, "map").unwrap().as_handle().unwrap());
        assert_eq!(
            realm2
                .collection_get(map2, NanBox::number(1.0))
                .unwrap()
                .as_handle(),
            Some(a2.to_raw()),
            "map value rejoins the cycle"
        );
    }

    #[test]
    fn timers_section_round_trips_behind_its_flag() {
        let snap = Snapshot {
            cells: alloc::vec![SnapCell::Str(b"cb".to_vec())],
            roots: alloc::vec![0],
            timers: alloc::vec![
                SnapTimer {
                    id: 7,
                    remaining: 12.5,
                    delay: 20.0,
                    period: Some(20.0),
                    refed: false,
                    callback: SnapVal::Ref(0),
                    args: alloc::vec![SnapVal::Number(1.0), SnapVal::Ref(0)],
                },
                SnapTimer {
                    id: u64::MAX,
                    remaining: 0.0,
                    delay: 1.0,
                    period: None,
                    refed: true,
                    callback: SnapVal::Ref(0),
                    args: Vec::new(),
                },
            ],
            ..Snapshot::default()
        };
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let bytes = serialize_in(&snap, order);
            let (h, _) = artifact::open(&bytes, MAGIC, VERSION, FLAG_TIMERS).unwrap();
            assert_eq!(h.flags, FLAG_TIMERS);
            assert_eq!(deserialize(&bytes).unwrap(), snap);
        }
        // No timers: no flag, the bytes earlier builds wrote.
        let plain = Snapshot {
            timers: Vec::new(),
            ..snap.clone()
        };
        let bytes = serialize(&plain);
        assert_eq!(artifact::peek(&bytes, MAGIC).unwrap().0.flags, 0);
        // A forged time or a dangling callback is refused.
        let mut bad = snap.clone();
        bad.timers[0].remaining = f64::NAN;
        assert_eq!(
            deserialize(&serialize(&bad)),
            Err(SnapError::BadValue("timer time"))
        );
        let mut bad = snap;
        bad.timers[1].callback = SnapVal::Ref(9);
        assert_eq!(deserialize(&serialize(&bad)), Err(SnapError::BadRef(9)));
    }

    #[test]
    fn serialize_round_trip_then_restore() {
        let mut realm = Realm::new();
        let leaf = realm.new_object();
        let tag = NanBox::handle(realm.new_string("leaf").to_raw());
        realm.set_property(leaf, "tag", tag);
        let root = realm.new_object();
        realm.set_property(root, "n", NanBox::number(7.0));
        realm.set_property(root, "flag", NanBox::boolean(true));
        realm.set_property(root, "child", NanBox::handle(leaf.to_raw()));
        let arr = realm.new_array(alloc::vec![
            NanBox::number(1.0),
            NanBox::handle(leaf.to_raw()),
            NanBox::null(),
        ]);
        realm.set_property(root, "list", NanBox::handle(arr.to_raw()));

        // capture → serialize → deserialize → the snapshot is byte-stable.
        let snap = capture(&mut realm, &[root]).unwrap();
        let bytes = serialize(&snap);
        assert_eq!(&bytes[0..4], MAGIC);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap, "snapshot round-trips losslessly");
        // Re-serializing the reloaded snapshot is byte-identical.
        assert_eq!(serialize(&reloaded), bytes);

        // ...and the reloaded snapshot restores into a fresh realm correctly.
        let mut realm2 = Realm::new();
        let r2 = restore(&mut realm2, &reloaded).unwrap()[0];
        assert_eq!(
            realm2.get_property(r2, "n").unwrap().unpack(),
            Unpacked::Number(7.0)
        );
        assert_eq!(
            realm2.get_property(r2, "flag").unwrap().unpack(),
            Unpacked::Bool(true)
        );
        let child2 = realm2
            .get_property(r2, "child")
            .unwrap()
            .as_handle()
            .unwrap();
        let list2 = realm2
            .get_property(r2, "list")
            .unwrap()
            .as_handle()
            .unwrap();
        let elems = realm2.array_elements(Handle::from_raw(list2)).unwrap();
        // The shared leaf is the same restored object in both places.
        assert_eq!(elems[1].as_handle(), Some(child2));
        assert_eq!(elems[2].unpack(), Unpacked::Null);
    }

    #[test]
    fn deserialize_rejects_garbage() {
        assert_eq!(deserialize(b"XXXX\x01\x00"), Err(SnapError::BadHeader));
        let good = serialize(&capture(&mut Realm::new(), &[]).unwrap());
        assert_eq!(
            deserialize(&good[..good.len() - 1]),
            Err(SnapError::Corrupt),
            "a payload shorter than its recorded length"
        );
        let mut flipped = good.clone();
        *flipped.last_mut().unwrap() ^= 0x40;
        assert_eq!(deserialize(&flipped), Err(SnapError::Corrupt), "checksum");
    }

    #[test]
    fn deserialize_rejects_old_version() {
        // A version-4 artifact (magic, then a little-endian `u16` version where
        // the envelope keeps its order byte) is rejected cleanly, not misread.
        let mut old = b"KSNP\x04\x00".to_vec();
        old.resize(40, 0);
        assert_eq!(deserialize(&old), Err(SnapError::BadHeader));
        // So is an envelope of another version.
        let other = artifact::seal(MAGIC, ByteOrder::native(), VERSION + 1, 0, &[0; 8]);
        assert_eq!(deserialize(&other), Err(SnapError::BadHeader));
    }

    /// A host with a fixed function table of `n` one-register functions.
    struct Table(usize);
    impl RestoreHost for Table {
        fn intrinsic(&mut self, _: &mut Realm, _: &[PathSeg]) -> Option<Handle> {
            None
        }
        fn registered_symbol(&mut self, realm: &mut Realm, _: &str, d: &str) -> Handle {
            realm.new_symbol(d)
        }
        fn has_function(&self, _: &Realm, func_id: u32) -> bool {
            (func_id as usize) < self.0
        }
        fn function(&self, func_id: u32) -> Option<FnInfo> {
            ((func_id as usize) < self.0).then_some(FnInfo {
                n_regs: 4,
                n_ops: 10,
            })
        }
    }

    #[test]
    fn restore_rejects_a_function_id_the_target_lacks() {
        let mut realm = Realm::new();
        let func = realm.new_vm_function(3, Vec::new());
        let snap = deserialize(&serialize(&capture(&mut realm, &[func]).unwrap())).unwrap();
        let mut ok = Realm::new();
        let f2 = restore_with(&mut ok, &snap, &mut Table(4)).unwrap()[0];
        assert_eq!(ok.vm_function(f2).map(|(id, _)| id), Some(3));
        let mut short = Realm::new();
        assert!(matches!(
            restore_with(&mut short, &snap, &mut Table(3)),
            Err(SnapError::BadFuncId { func_id: 3, .. })
        ));
    }

    #[test]
    fn restore_rejects_malformed_frames_and_refs() {
        let frame = |pc, dst, handlers: Vec<(u32, u16)>| Snapshot {
            cells: alloc::vec![SnapCell::Frame(Box::new(SnapFrame {
                func: 0,
                pc,
                dst,
                state: 1,
                regs: alloc::vec![SnapVal::Undefined; 4],
                handlers,
                aux: SnapVal::Undefined,
                resume_fns: (SnapVal::Undefined, SnapVal::Undefined),
                callee: SnapVal::Undefined,
            }))],
            roots: alloc::vec![0],
            ..Snapshot::default()
        };
        let mut r = Realm::new();
        assert!(restore_with(&mut r, &frame(3, 1, alloc::vec![(5, 2)]), &mut Table(1)).is_ok());
        for bad in [
            frame(11, 1, Vec::new()),
            frame(3, 4, Vec::new()),
            frame(3, 1, alloc::vec![(11, 0)]),
            frame(3, 1, alloc::vec![(1, 9)]),
        ] {
            assert_eq!(
                restore_with(&mut r, &bad, &mut Table(1)),
                Err(SnapError::BadFrame(0))
            );
        }
        // The realm-only host has no function table: frames are refused.
        assert_eq!(
            restore(&mut r, &frame(3, 1, Vec::new())),
            Err(SnapError::BadFrame(0))
        );
        let dangling = Snapshot {
            cells: alloc::vec![SnapCell::Box(SnapVal::Ref(7))],
            roots: alloc::vec![0],
            ..Snapshot::default()
        };
        assert_eq!(restore(&mut r, &dangling), Err(SnapError::BadRef(7)));
        let cycle = Snapshot {
            cells: alloc::vec![
                SnapCell::Object(Ext {
                    proto: Some(SnapVal::Ref(1)),
                    ..Ext::default()
                }),
                SnapCell::Object(Ext {
                    proto: Some(SnapVal::Ref(0)),
                    ..Ext::default()
                }),
            ],
            roots: alloc::vec![0],
            ..Snapshot::default()
        };
        assert_eq!(restore(&mut r, &cycle), Err(SnapError::ProtoCycle));
    }

    /// A forged snapshot may not close a loop through proxy / bound-built-in
    /// targets (the engine walks those chains to their end); an acyclic
    /// proxy chain still restores.
    #[test]
    fn restore_rejects_target_cycles() {
        let mut r = Realm::new();
        let proxy = |t: usize| SnapCell::Proxy {
            target: SnapVal::Ref(t),
            handler: SnapVal::Ref(2),
            revoked: false,
        };
        let snap = |cells: Vec<SnapCell>| Snapshot {
            cells,
            roots: alloc::vec![0],
            ..Snapshot::default()
        };
        let cyc: Result<(), _> = Err(SnapError::BadValue("proxy or bound target cycle"));
        // A proxy that is its own target.
        let own = snap(alloc::vec![
            proxy(0),
            SnapCell::Object(Ext::default()),
            SnapCell::Object(Ext::default())
        ]);
        assert_eq!(verify(&own), cyc);
        assert_eq!(restore(&mut r, &own).map(drop), cyc);
        // A proxy -> bound built-in -> proxy loop.
        let two = snap(alloc::vec![
            proxy(1),
            SnapCell::BoundNative {
                id: 0,
                target: SnapVal::Ref(0),
                ext: Ext::default(),
            },
            SnapCell::Object(Ext::default()),
        ]);
        assert_eq!(verify(&two), cyc);
        // A chain into a loop that does not include its start.
        let tail = snap(alloc::vec![
            proxy(1),
            proxy(3),
            SnapCell::Object(Ext::default()),
            proxy(1)
        ]);
        assert_eq!(verify(&tail), cyc);
        // proxy -> proxy -> object is fine.
        let chain = snap(alloc::vec![
            proxy(1),
            proxy(2),
            SnapCell::Object(Ext::default())
        ]);
        assert_eq!(verify(&chain), Ok(()));
        assert!(restore(&mut r, &chain).is_ok());
    }

    #[cfg(all(feature = "std", target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn mmap_reload_restores_a_snapshot() {
        let mut realm = Realm::new();
        let obj = realm.new_object();
        let name = NanBox::handle(realm.new_string("mapped").to_raw());
        realm.set_property(obj, "name", name);
        realm.set_property(obj, "n", NanBox::number(99.0));
        let arr = realm.new_array(alloc::vec![NanBox::number(1.0), NanBox::number(2.0)]);
        realm.set_property(obj, "items", NanBox::handle(arr.to_raw()));
        // Richer cells reachable from the root: a Map and a closure.
        let map = realm.new_collection(false);
        realm.collection_set(map, NanBox::number(1.0), NanBox::number(10.0));
        realm.set_property(obj, "map", NanBox::handle(map.to_raw()));
        let func = realm.new_vm_function(3, alloc::vec![NanBox::number(7.0)]);
        realm.set_property(obj, "fn", NanBox::handle(func.to_raw()));
        // The remaining cell kinds: Date, BigInt, a settled Promise, and a Proxy —
        // so the mmap reload exercises all nine reference cell kinds.
        let date = realm.new_date(1234.0);
        realm.set_property(obj, "date", NanBox::handle(date.to_raw()));
        let big = realm
            .new_bigint(crate::bignum::BigInt::from_str_radix("90071992547409930", 10).unwrap());
        realm.set_property(obj, "big", NanBox::handle(big.to_raw()));
        let prom = realm.new_promise();
        {
            let s = realm.promise_state_mut(prom).unwrap();
            s.status = crate::cell::PromiseStatus::Fulfilled;
            s.value = NanBox::number(8.0);
        }
        realm.set_property(obj, "prom", NanBox::handle(prom.to_raw()));
        let target = realm.new_object();
        realm.set_property(target, "t", NanBox::number(1.0));
        let handler = realm.new_object();
        let proxy = realm.new_proxy(target, handler);
        realm.set_property(obj, "proxy", NanBox::handle(proxy.to_raw()));

        // Serialize to a temp file, then reload it via the mmap zero-copy path.
        let bytes = serialize(&capture(&mut realm, &[obj]).unwrap());
        let path = std::format!("/tmp/kataan-snap-{}.ksnp", std::process::id());
        std::fs::write(&path, &bytes).expect("write snapshot");

        let mut realm2 = Realm::new();
        let roots = restore_file(&mut realm2, &path).expect("mmap reload");
        let _ = std::fs::remove_file(&path);

        let r2 = roots[0];
        let name2 = realm2
            .get_property(r2, "name")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(name2)),
            Some(String::from("mapped"))
        );
        assert_eq!(realm2.get_property(r2, "n"), Some(NanBox::number(99.0)));
        let items = realm2
            .get_property(r2, "items")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2
                .array_elements(Handle::from_raw(items))
                .unwrap()
                .len(),
            2
        );
        // The Map and closure came through the mmap reload too.
        let map2 = Handle::from_raw(realm2.get_property(r2, "map").unwrap().as_handle().unwrap());
        assert_eq!(
            realm2.collection_get(map2, NanBox::number(1.0)),
            Some(NanBox::number(10.0))
        );
        let fn2 = Handle::from_raw(realm2.get_property(r2, "fn").unwrap().as_handle().unwrap());
        let (fid, caps) = realm2.vm_function(fn2).expect("restored closure");
        assert_eq!(fid, 3);
        assert_eq!(caps, &[NanBox::number(7.0)]);
        // Date / BigInt / Promise / Proxy all came through the mmap reload.
        let date2 = Handle::from_raw(
            realm2
                .get_property(r2, "date")
                .unwrap()
                .as_handle()
                .unwrap(),
        );
        assert_eq!(realm2.date_at(date2), Some(1234.0));
        let big2 = Handle::from_raw(realm2.get_property(r2, "big").unwrap().as_handle().unwrap());
        assert_eq!(
            realm2.bigint_at(big2).map(|b| b.to_str_radix(10)),
            Some(String::from("90071992547409930"))
        );
        let prom2 = Handle::from_raw(
            realm2
                .get_property(r2, "prom")
                .unwrap()
                .as_handle()
                .unwrap(),
        );
        {
            let s = realm2.promise_state(prom2).unwrap();
            assert!(matches!(s.status, crate::cell::PromiseStatus::Fulfilled));
            assert_eq!(s.value, NanBox::number(8.0));
        }
        let proxy2 = Handle::from_raw(
            realm2
                .get_property(r2, "proxy")
                .unwrap()
                .as_handle()
                .unwrap(),
        );
        let (t2, _h2) = realm2.proxy_at(proxy2).expect("restored proxy");
        assert_eq!(realm2.get_property(t2, "t"), Some(NanBox::number(1.0)));

        // The mmap-reloaded heap is a valid moving-GC heap: compaction keeps it.
        let mut roots2 = [r2];
        realm2.compact(&mut roots2);
        assert_eq!(
            realm2.get_property(roots2[0], "n"),
            Some(NanBox::number(99.0))
        );
    }

    #[test]
    fn snapshots_survive_a_moving_gc_compaction() {
        // D′ atop a moving GC: a snapshot taken *after* the heap has been compacted
        // (survivors relocated, references rewritten) must still capture the graph.
        let mut realm = Realm::new();
        // Allocate garbage first so compaction has slots to reclaim/relocate.
        for i in 0..8 {
            let g = realm.new_object();
            realm.set_property(g, "junk", NanBox::number(f64::from(i)));
        }
        // The live graph: root { name:"keep", child:{ tag:"leaf" }, items:[1,2,3] }.
        let leaf = realm.new_object();
        let leaf_tag = NanBox::handle(realm.new_string("leaf").to_raw());
        realm.set_property(leaf, "tag", leaf_tag);
        let arr = realm.new_array(alloc::vec![
            NanBox::number(1.0),
            NanBox::number(2.0),
            NanBox::number(3.0),
        ]);
        let root = realm.new_object();
        let name = NanBox::handle(realm.new_string("keep").to_raw());
        realm.set_property(root, "name", name);
        realm.set_property(root, "child", NanBox::handle(leaf.to_raw()));
        realm.set_property(root, "items", NanBox::handle(arr.to_raw()));

        // Compact: only `root` is a root, so the 8 garbage objects are reclaimed and
        // the survivors relocated. `root` is rewritten in place to its new slot.
        let mut roots = [root];
        realm.compact(&mut roots);
        let root = roots[0];

        // Snapshot the post-compaction heap and restore it into a fresh realm.
        let snap = capture(&mut realm, &[root]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        let mut realm2 = Realm::new();
        let r2 = restore(&mut realm2, &reloaded).unwrap()[0];

        // The whole graph survived the relocation intact.
        let name2 = realm2
            .get_property(r2, "name")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(name2)),
            Some(String::from("keep"))
        );
        let child = realm2
            .get_property(r2, "child")
            .unwrap()
            .as_handle()
            .unwrap();
        let ctag = realm2
            .get_property(Handle::from_raw(child), "tag")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(ctag)),
            Some(String::from("leaf"))
        );
        let items = realm2
            .get_property(r2, "items")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2
                .array_elements(Handle::from_raw(items))
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn snapshots_functions_and_closures() {
        let mut realm = Realm::new();
        // A VM closure capturing a number and a heap object { tag: "cap" }.
        let cap = realm.new_object();
        let tag = NanBox::handle(realm.new_string("cap").to_raw());
        realm.set_property(cap, "tag", tag);
        let func = realm.new_vm_function(
            0xABCD,
            alloc::vec![NanBox::number(7.0), NanBox::handle(cap.to_raw())],
        );

        // capture → serialize → deserialize → restore.
        let snap = capture(&mut realm, &[func]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let f2 = restore(&mut realm2, &reloaded).unwrap()[0];

        // The function's code id and captured values survive.
        let (func_id, caps) = realm2.vm_function(f2).expect("restored function");
        assert_eq!(func_id, 0xABCD);
        assert_eq!(caps[0], NanBox::number(7.0));
        // The captured object came back too, with its property.
        let obj = caps[1].as_handle().unwrap();
        let obj_tag = realm2.get_property(Handle::from_raw(obj), "tag").unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(obj_tag.as_handle().unwrap())),
            Some(String::from("cap"))
        );
    }

    #[test]
    fn snapshots_preserve_accessor_properties() {
        let mut realm = Realm::new();
        // A getter and setter (closures over `func_id`s 11 and 12) installed as an
        // accessor property, marked non-enumerable like a class accessor.
        let getter = realm.new_vm_function(11, Vec::new());
        let setter = realm.new_vm_function(12, Vec::new());
        let obj = realm.new_object();
        realm.define_accessor(
            obj,
            "value",
            NanBox::handle(getter.to_raw()),
            NanBox::handle(setter.to_raw()),
        );
        realm.mark_hidden(obj, "value");

        let snap =
            deserialize(&serialize(&capture(&mut realm, &[obj]).unwrap())).expect("round-trip");
        let mut realm2 = Realm::new();
        let o2 = restore(&mut realm2, &snap).unwrap()[0];

        // The accessor survives as an accessor (not a data prop), non-enumerable,
        // with both functions restored to the same code identities.
        let (g2, s2) = realm2.accessor(o2, "value").expect("accessor restored");
        assert_eq!(
            realm2
                .vm_function(Handle::from_raw(g2.as_handle().unwrap()))
                .map(|(id, _)| id),
            Some(11),
            "getter restored"
        );
        assert_eq!(
            realm2
                .vm_function(Handle::from_raw(s2.as_handle().unwrap()))
                .map(|(id, _)| id),
            Some(12),
            "setter restored"
        );
        assert!(
            !realm2.property_is_enumerable(o2, "value"),
            "non-enumerable kept"
        );
        // It is an accessor, so there's no plain data slot of the same name.
        assert_eq!(
            realm2.get_property(o2, "value"),
            None,
            "no shadow data slot"
        );
    }

    #[test]
    fn snapshots_preserve_prototype_links() {
        let mut realm = Realm::new();
        // A prototype with a method-ish property, and a child created over it
        // (`Object.create(proto)` shape) carrying its own property.
        let proto = realm.new_object();
        let pv = NanBox::handle(realm.new_string("inherited").to_raw());
        realm.set_property(proto, "kind", pv);
        let child = realm.new_object_with_proto(Some(proto));
        let cv = NanBox::handle(realm.new_string("own").to_raw());
        realm.set_property(child, "self", cv);

        let snap =
            deserialize(&serialize(&capture(&mut realm, &[child]).unwrap())).expect("round-trip");
        let mut realm2 = Realm::new();
        let c2 = restore(&mut realm2, &snap).unwrap()[0];

        // The child's own property and its prototype link both survive, and the
        // inherited property resolves through the restored chain.
        let proto2 = realm2.object_proto(c2).expect("prototype link restored");
        let inherited = realm2
            .get_property(proto2, "kind")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|h| realm2.string_value(h));
        assert_eq!(
            inherited,
            Some(String::from("inherited")),
            "inherited prop via proto"
        );
        let own = realm2
            .get_property(c2, "self")
            .and_then(|v| v.as_handle())
            .map(Handle::from_raw)
            .and_then(|h| realm2.string_value(h));
        assert_eq!(own, Some(String::from("own")), "own prop kept");
    }

    #[test]
    fn snapshots_preserve_non_enumerable_and_hidden_slots() {
        let mut realm = Realm::new();
        let obj = realm.new_object();
        // An enumerable property, a non-enumerable one, and an engine-internal
        // hidden slot (the `\0`-prefixed convention used for typed-array kind,
        // bound-function targets, error stacks, …).
        let vis = NanBox::handle(realm.new_string("v").to_raw());
        realm.set_property(obj, "visible", vis);
        let hid = NanBox::handle(realm.new_string("h").to_raw());
        realm.set_property(obj, "secret", hid);
        realm.mark_hidden(obj, "secret");
        realm.set_hidden_property(obj, "\u{0}slot", NanBox::number(42.0));

        let snap =
            deserialize(&serialize(&capture(&mut realm, &[obj]).unwrap())).expect("round-trip");
        let mut realm2 = Realm::new();
        let o2 = restore(&mut realm2, &snap).unwrap()[0];

        // All three survive, with enumerability preserved.
        assert!(
            realm2.property_is_enumerable(o2, "visible"),
            "enumerable kept"
        );
        assert!(
            !realm2.property_is_enumerable(o2, "secret"),
            "non-enumerable kept"
        );
        assert_eq!(
            realm2
                .get_property(o2, "\u{0}slot")
                .and_then(|v| v.as_number()),
            Some(42.0),
            "internal hidden slot survives"
        );
        // Enumerable view shows only the visible key.
        assert_eq!(
            realm2.object_keys(o2).unwrap(),
            alloc::vec![String::from("visible")]
        );
        assert!(
            realm2.has_own(o2, "secret"),
            "non-enumerable is an own prop"
        );
    }

    #[test]
    fn snapshots_preserve_object_key_order() {
        let mut realm = Realm::new();
        // Insertion order matters for JS object enumeration; it must survive the
        // snapshot round-trip unchanged (no reordering, no dropped keys).
        let obj = realm.new_object();
        for k in ["zebra", "apple", "_mid", "Last", "n2"] {
            let v = NanBox::handle(realm.new_string(k).to_raw());
            realm.set_property(obj, k, v);
        }
        let before = realm.object_keys(obj).unwrap();

        let snap = capture(&mut realm, &[obj]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        let mut realm2 = Realm::new();
        let o2 = restore(&mut realm2, &reloaded).unwrap()[0];

        assert_eq!(
            realm2.object_keys(o2).unwrap(),
            before,
            "object key insertion order is preserved across the snapshot"
        );
    }

    #[test]
    fn snapshots_regexps() {
        let mut realm = Realm::new();
        // A RegExp with flags and an advanced lastIndex, reachable from an object.
        let re = realm.new_regexp(b"\\d+", "gi");
        realm.set_regex_last_index(re, 7);
        let obj = realm.new_object();
        realm.set_property(obj, "re", NanBox::handle(re.to_raw()));

        let snap = capture(&mut realm, &[obj]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let o2 = restore(&mut realm2, &reloaded).unwrap()[0];

        let re2 = Handle::from_raw(realm2.get_property(o2, "re").unwrap().as_handle().unwrap());
        assert_eq!(
            realm2.regexp_at(re2),
            Some((String::from("\\d+"), String::from("gi")))
        );
        assert_eq!(realm2.regex_last_index(re2), 7, "lastIndex survives");
    }

    #[test]
    fn snapshots_symbols() {
        let mut realm = Realm::new();
        // One symbol referenced from two array slots — its in-snapshot identity
        // must survive (both slots reload to the *same* restored symbol).
        let sym = realm.new_symbol("tag");
        let arr = realm.new_array(alloc::vec![
            NanBox::handle(sym.to_raw()),
            NanBox::handle(sym.to_raw()),
        ]);

        let snap = capture(&mut realm, &[arr]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let a2 = restore(&mut realm2, &reloaded).unwrap()[0];

        let e0 = realm2.get_element(a2, 0).as_handle().unwrap();
        let e1 = realm2.get_element(a2, 1).as_handle().unwrap();
        assert_eq!(e0, e1, "shared symbol identity preserved");
        assert_eq!(
            realm2.symbol_at(Handle::from_raw(e0)).map(|(d, _)| d),
            Some(String::from("tag")),
            "description round-trips"
        );
    }

    #[test]
    fn snapshots_typed_array_views_preserving_aliasing() {
        let mut realm = Realm::new();
        // A buffer with two sibling views (Uint8 + Float64) over the same bytes.
        let buf = realm.new_bytes(alloc::vec![0u8; 8]);
        let abuf = realm.new_object(); // the shared ArrayBuffer object
        let u8v = realm.new_typed_array(buf, abuf, 0, 8, 1); // Uint8
        let f64v = realm.new_typed_array(buf, abuf, 0, 1, 8); // Float64
        realm.typed_set(u8v, 0, NanBox::number(255.0));

        let snap = capture(&mut realm, &[u8v, f64v]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &reloaded).unwrap();
        let (u2, f2) = (roots[0], roots[1]);

        // Geometry round-trips.
        assert_eq!(realm2.typed_len(u2), Some(8));
        assert_eq!(realm2.typed_kind(u2), Some(1));
        assert_eq!(realm2.typed_kind(f2), Some(8));
        // Both restored views point at the *same* restored bytes cell (aliasing held).
        assert_eq!(realm2.typed_buffer(u2), realm2.typed_buffer(f2));
        // Both restored views share the *same* restored ArrayBuffer object too.
        assert_eq!(realm2.typed_array_object(u2), realm2.typed_array_object(f2));
        assert!(realm2.typed_array_object(u2).is_some());
        // The written byte survived, and the sibling sees it.
        assert_eq!(realm2.get_element(u2, 0).as_number(), Some(255.0));
        // A fresh write through one view is visible through the other.
        realm2.typed_set(u2, 1, NanBox::number(255.0));
        assert_ne!(realm2.get_element(f2, 0).as_number(), Some(0.0));
    }

    #[test]
    fn snapshots_proxies() {
        let mut realm = Realm::new();
        // A proxy over a target object { v: 7 } with a handler { tag: "h" }.
        let target = realm.new_object();
        realm.set_property(target, "v", NanBox::number(7.0));
        let handler = realm.new_object();
        let htag = NanBox::handle(realm.new_string("h").to_raw());
        realm.set_property(handler, "tag", htag);
        let proxy = realm.new_proxy(target, handler);

        let snap = capture(&mut realm, &[proxy]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let p2 = restore(&mut realm2, &reloaded).unwrap()[0];

        // The proxy's target and handler survive, with their properties.
        let (t2, h2) = realm2.proxy_at(p2).expect("restored proxy");
        assert_eq!(realm2.get_property(t2, "v"), Some(NanBox::number(7.0)));
        let tag = realm2.get_property(h2, "tag").unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(tag.as_handle().unwrap())),
            Some(String::from("h"))
        );
    }

    #[test]
    fn snapshots_settled_promises() {
        let mut realm = Realm::new();
        // A fulfilled promise (value = an object) and a rejected one (reason = 42).
        let fulfilled = realm.new_promise();
        let payload = realm.new_object();
        let tag = NanBox::handle(realm.new_string("ok").to_raw());
        realm.set_property(payload, "tag", tag);
        {
            let s = realm.promise_state_mut(fulfilled).unwrap();
            s.status = crate::cell::PromiseStatus::Fulfilled;
            s.value = NanBox::handle(payload.to_raw());
        }
        let rejected = realm.new_promise();
        {
            let s = realm.promise_state_mut(rejected).unwrap();
            s.status = crate::cell::PromiseStatus::Rejected;
            s.value = NanBox::number(42.0);
        }

        let snap = capture(&mut realm, &[fulfilled, rejected]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &reloaded).unwrap();

        // The fulfilled promise's status + object value survive.
        let s = realm2.promise_state(roots[0]).unwrap();
        assert_eq!(s.status, crate::cell::PromiseStatus::Fulfilled);
        let obj = Handle::from_raw(s.value.as_handle().unwrap());
        let tag2 = realm2.get_property(obj, "tag").unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(tag2.as_handle().unwrap())),
            Some(String::from("ok"))
        );
        // The rejected promise's reason survives.
        let s2 = realm2.promise_state(roots[1]).unwrap();
        assert_eq!(s2.status, crate::cell::PromiseStatus::Rejected);
        assert_eq!(s2.value, NanBox::number(42.0));
    }

    #[test]
    fn snapshots_maps_and_sets() {
        let mut realm = Realm::new();
        // A Map { 1 → "one", 2 → obj{tag:"two"} } and a Set { 10, 20, 30 }.
        let map = realm.new_collection(false);
        let one = NanBox::handle(realm.new_string("one").to_raw());
        realm.collection_set(map, NanBox::number(1.0), one);
        let two_obj = realm.new_object();
        let two_tag = NanBox::handle(realm.new_string("two").to_raw());
        realm.set_property(two_obj, "tag", two_tag);
        realm.collection_set(map, NanBox::number(2.0), NanBox::handle(two_obj.to_raw()));

        let set = realm.new_collection(true);
        for n in [10.0, 20.0, 30.0] {
            realm.collection_set(set, NanBox::number(n), NanBox::number(n));
        }

        // Both as roots: capture → serialize → deserialize → restore.
        let snap = capture(&mut realm, &[map, set]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let roots = restore(&mut realm2, &reloaded).unwrap();
        let (m2, s2) = (roots[0], roots[1]);

        // The Map survived: 1 → "one", and 2 → an object with tag "two".
        assert_eq!(realm2.collection_is_set(m2), Some(false));
        let v1 = realm2.collection_get(m2, NanBox::number(1.0)).unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(v1.as_handle().unwrap())),
            Some(String::from("one"))
        );
        let v2 = realm2.collection_get(m2, NanBox::number(2.0)).unwrap();
        let tag = realm2
            .get_property(Handle::from_raw(v2.as_handle().unwrap()), "tag")
            .unwrap();
        assert_eq!(
            realm2.string_value(Handle::from_raw(tag.as_handle().unwrap())),
            Some(String::from("two"))
        );

        // The Set survived with its three members.
        assert_eq!(realm2.collection_is_set(s2), Some(true));
        assert_eq!(realm2.collection_size(s2), Some(3));
        assert!(realm2.collection_has(s2, NanBox::number(20.0)));
        assert!(!realm2.collection_has(s2, NanBox::number(99.0)));
    }

    #[test]
    fn snapshots_dates_and_bigints() {
        let mut realm = Realm::new();
        // An object holding a Date and a BigInt, plus a Date root array.
        let when = realm.new_date(1_592_217_045_123.0);
        let big = realm.new_bigint(
            crate::bignum::BigInt::from_str_radix("123456789012345678901234567890", 10).unwrap(),
        );
        let obj = realm.new_object();
        realm.set_property(obj, "when", NanBox::handle(when.to_raw()));
        realm.set_property(obj, "big", NanBox::handle(big.to_raw()));

        // capture → serialize → deserialize → restore.
        let snap = capture(&mut realm, &[obj]).unwrap();
        let bytes = serialize(&snap);
        let reloaded = deserialize(&bytes).expect("deserialize");
        assert_eq!(reloaded, snap);
        let mut realm2 = Realm::new();
        let o2 = restore(&mut realm2, &reloaded).unwrap()[0];

        // The Date timestamp and BigInt digits survive.
        let when2 = realm2
            .get_property(o2, "when")
            .unwrap()
            .as_handle()
            .unwrap();
        assert_eq!(
            realm2.date_at(Handle::from_raw(when2)),
            Some(1_592_217_045_123.0)
        );
        let big2 = realm2.get_property(o2, "big").unwrap().as_handle().unwrap();
        assert_eq!(
            realm2
                .bigint_at(Handle::from_raw(big2))
                .unwrap()
                .to_str_radix(10),
            "123456789012345678901234567890"
        );
    }

    #[test]
    fn primitive_roots_are_skipped() {
        let mut realm = Realm::new();
        let snap = capture(&mut realm, &[]).unwrap();
        assert!(snap.cells.is_empty() && snap.roots.is_empty());
    }
}
